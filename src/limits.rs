//! 资源预算只读取一次。嵌入式调用不会修改宿主进程的亲和性或地址空间上限。
use std::sync::atomic::{AtomicI32, Ordering};
use std::{env, fs, path::Path, sync::OnceLock};

const MIB: usize = 1 << 20;
static CONFIG: OnceLock<Result<Limits, String>> = OnceLock::new();
static FORCED: AtomicI32 = AtomicI32::new(0);

#[derive(Clone, Debug)]
struct Limits {
    cores: usize,
    bytes: usize,
    #[cfg(nvidia)]
    group_bounded: bool,
}

#[derive(Debug, Default)]
struct Cgroup {
    cpu: Option<usize>,
    ram: Option<usize>,
}

fn lower(bound: &mut Option<usize>, n: usize) {
    *bound = Some(bound.unwrap_or(usize::MAX).min(n));
}

fn group_limits(root: &Path, membership: &str) -> Cgroup {
    let mut found = Cgroup::default();
    let Some(path) = membership.lines().find_map(|l| l.strip_prefix("0::/")) else {
        return found;
    };
    let mut current = root.to_path_buf();
    // 容器可能只能看见命名空间根目录。绝不沿 .. 走出 cgroup 挂载点。
    for part in path.split('/') {
        if matches!(part, "." | "..") {
            return Cgroup::default();
        }
        current.push(part);
    }
    while current.starts_with(root) {
        if let Ok(cpu) = fs::read_to_string(current.join("cpu.max")) {
            let mut fields = cpu.split_whitespace();
            let quota = fields.next().and_then(|s| s.parse::<usize>().ok());
            let period = fields.next().and_then(|s| s.parse::<usize>().ok());
            if let (Some(q), Some(p)) = (quota, period)
                && p > 0
                && q > 0
            {
                lower(&mut found.cpu, q.div_ceil(p));
            }
        }
        if let Ok(mem) = fs::read_to_string(current.join("memory.max"))
            && let Ok(n) = mem.trim().parse()
        {
            lower(&mut found.ram, n);
        }
        if current == root || !current.pop() {
            break;
        }
    }
    found
}

fn setting(key: &str, default: usize, min: usize, max: usize) -> Result<usize, String> {
    match env::var_os(key) {
        None => Ok(default),
        Some(s) => s
            .to_str()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| format!("{key} 必须是 {min} 到 {max} 之间的整数")),
    }
}

fn config() -> Result<&'static Limits, &'static str> {
    CONFIG
        .get_or_init(|| {
            let cores = setting("FFMPEG_RS_CPU_CORES", 2, 1, 1024)?;
            let bytes = setting("FFMPEG_RS_MEMORY_MB", 1024, 32, usize::MAX / MIB)? * MIB;
            let strict = setting("FFMPEG_RS_REQUIRE_CGROUP", 0, 0, 1)? == 1;
            let membership = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
            let cg = group_limits(Path::new("/sys/fs/cgroup"), &membership);
            let bounded = cg.cpu.is_some_and(|n| n <= cores) && cg.ram.is_some_and(|n| n <= bytes);
            if strict && !bounded {
                return Err(
                    "需要 cgroup v2 的 cpu.max 和 memory.max，且两者均不得高于配置上限".to_owned(),
                );
            }
            let bytes = bytes.min(cg.ram.unwrap_or(usize::MAX));
            if bytes < 32 * MIB {
                return Err("可用内存预算不足 32 MiB".to_owned());
            }
            Ok(Limits {
                cores: cores.min(cg.cpu.unwrap_or(cores)),
                bytes,
                #[cfg(nvidia)]
                group_bounded: bounded,
            })
        })
        .as_ref()
        .map_err(String::as_str)
}

pub(crate) fn memory_bytes() -> usize {
    config().map_or(0, |limits| limits.bytes)
}

#[unsafe(no_mangle)]
pub extern "C" fn av_cpu_count() -> i32 {
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    let cap = config().map_or(1, |l| l.cores).min(available);
    let forced = FORCED.load(Ordering::Relaxed);
    if forced > 0 {
        forced.min(cap as i32)
    } else {
        cap as i32
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn av_cpu_force_count(n: i32) {
    FORCED.store(n, Ordering::Relaxed);
}

// 从 Linux 为新进程调度的 CPU 起向后选取，绕过掩码里的空洞。
// 每个任务都从最小 CPU 编号开始会让并发转码挤到同一核。
#[cfg(any(target_os = "linux", test))]
fn allowed_cores(
    current: usize,
    max: usize,
    limit: usize,
    allowed: impl Fn(usize) -> bool,
) -> impl Iterator<Item = usize> {
    let first = if current < max { current } else { 0 };
    (first..max)
        .chain(0..first)
        .filter(move |&id| allowed(id))
        .take(limit)
}

/// 同一个 Linux 网络命名空间内的单核 CLI 优先错开运行。只占用本地抽象名称，
/// 不收发消息，不创建文件。被强杀时内核也会释放名称。沙箱禁用 Unix 套接字、
/// 或所有核都被占用时退回原调度结果，始终不扩大调用方允许的 CPU 集合。
#[cfg(target_os = "linux")]
fn preferred_core(cpus: &rustix::thread::CpuSet, limit: usize) -> usize {
    use std::io::ErrorKind;
    use std::os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixDatagram},
    };
    static SLOT: OnceLock<(usize, UnixDatagram)> = OnceLock::new();
    let current = rustix::thread::sched_getcpu();
    if limit != 1 {
        return current;
    }
    if let Some((id, _)) = SLOT.get() {
        return *id;
    }
    for id in allowed_cores(
        current,
        rustix::thread::CpuSet::MAX_CPU,
        cpus.count() as usize,
        |id| cpus.is_set(id),
    ) {
        let slot = SocketAddr::from_abstract_name(format!("ffmpeg-rs.cpu.{id}"))
            .and_then(|addr| UnixDatagram::bind_addr(&addr));
        match slot {
            Ok(socket) => return SLOT.get_or_init(|| (id, socket)).0,
            Err(e) if e.kind() == ErrorKind::AddrInUse => continue,
            Err(_) => break,
        }
    }
    current
}

/// 只在 CLI 启动、创建任何工作线程之前调用，后续线程继承该限制。
pub fn initialize() -> Result<(), String> {
    let limits = config()?;
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
        use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};
        let cpus = sched_getaffinity(None).map_err(|e| format!("无法读取 CPU 集合 {e}"))?;
        if cpus.count() as usize > limits.cores {
            let mut subset = CpuSet::new();
            for id in allowed_cores(
                preferred_core(&cpus, limits.cores),
                CpuSet::MAX_CPU,
                limits.cores,
                |id| cpus.is_set(id),
            ) {
                subset.set(id);
            }
            sched_setaffinity(None, &subset).map_err(|e| format!("CPU 限制失败 {e}"))?;
        }
        // CUDA 预留大量虚拟地址。只有管理员明确开启且整组硬限制合格时，才保留原地址空间上限。
        #[cfg(nvidia)]
        if setting("FFMPEG_RS_GPU", 0, 0, 1)? == 1 {
            if !limits.group_bounded {
                return Err("GPU 模式必须设置 cgroup v2 的 CPU 和内存硬限制".to_owned());
            }
            return Ok(());
        }
        // RLIMIT_AS 限制所有内存映射，包括线程栈。绝不放宽已有软硬限制。
        let old = getrlimit(Resource::As);
        let max = Some(old.current.unwrap_or(u64::MAX).min(limits.bytes as u64));
        setrlimit(
            Resource::As,
            Rlimit {
                current: max,
                maximum: max,
            },
        )
        .map_err(|e| format!("地址空间限制失败 {e}"))?;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = limits;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn affinity_keeps_the_scheduled_cpu_and_respects_sparse_masks() {
        let select = |start, n| {
            allowed_cores(start, 10, n, |id| [2, 5, 9].contains(&id)).collect::<Vec<_>>()
        };
        assert_eq!(select(5, 1), [5]);
        assert_eq!(select(9, 2), [9, 2]);
        assert_eq!(select(6, 1), [9]);
        assert_eq!(select(11, 4), [2, 5, 9]);
    }
    #[test]
    fn nested_quotas() {
        let path = env::temp_dir().join(format!("ffmpeg-rs-group-{}", std::process::id()));
        let leaf = path.join("job");
        fs::create_dir_all(&leaf).unwrap();
        fs::write(path.join("cpu.max"), "150000 100000\n").unwrap();
        fs::write(path.join("memory.max"), "max\n").unwrap();
        fs::write(leaf.join("cpu.max"), "max 100000\n").unwrap();
        fs::write(leaf.join("memory.max"), "12345\n").unwrap();
        let cg = group_limits(&path, "0::/job\n");
        assert_eq!(cg.cpu, Some(2));
        assert_eq!(cg.ram, Some(12345));
        assert!(group_limits(&path, "0::/../bad").cpu.is_none());
        fs::remove_dir_all(path).unwrap();
    }
}

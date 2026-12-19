//! 运行时命令按输入时基调度。仅替换对应节点，不重置其他滤镜的时间状态。
use super::*;
use crate::filtergraph::{Operation, geometry};
use rff_filter::FilterChain;
const UNSUPPORTED: i32 = if cfg!(target_os = "macos") { -78 } else { -38 };
pub(super) struct Command {
    target: String,
    name: String,
    value: String,
    flags: i32,
    time: f64,
}

unsafe fn process(
    g: &mut RawGraph,
    ctx: *mut Context,
    key: &str,
    arg: &str,
    response: &mut String,
) -> Fallible<()> {
    // SAFETY: 命令只作用于图中已注册节点，连线和管线由当前调用独占。
    unsafe {
        let c = ctx.as_mut().ok_or(EINVAL)?;
        let kind = (*c.filter).kind;
        match (kind, key) {
            (_, "ping") => {
                response.push_str(&format!("pong from:{kind} {}\n", c.title.to_string_lossy()));
                return Ok(());
            }
            ("volume", "volume") => {
                c.gain = frames::audio::gain(arg)?;
                c.spec = Some(format!("volume={arg}"));
                return Ok(());
            }
            ("amix", "weights" | "normalize") => {
                let mix = g.audio_mix.as_mut().ok_or(EINVAL)?;
                if mix.amix_ctx != ctx {
                    return Err(EINVAL);
                }
                mix.amix.update_command(key, arg)?;
                c.options.insert(key.to_owned(), arg.to_owned());
                return Ok(());
            }
            ("overlay" | "crop", "x" | "y") => {}
            _ => return Err(UNSUPPORTED),
        }
        if arg.is_empty() || arg.len() > 4096 || arg.contains([':', ',', ';', '=']) {
            return Err(EINVAL);
        }
        let in_link = c.incoming[0].as_ref().ok_or(EINVAL)?;
        let size = (in_link.w as u32, in_link.h as u32);
        let step = g
            .pipeline
            .as_mut()
            .and_then(|p| p.steps.get_mut(c.stage))
            .ok_or(EINVAL)?;
        let args = c
            .spec
            .as_deref()
            .and_then(|s| s.split_once('='))
            .map_or("", |(_, v)| v);
        let mut fields = std::collections::BTreeMap::new();
        for (i, pair) in args.split(':').filter(|v| !v.is_empty()).enumerate() {
            let (k, v) = if let Some(pair) = pair.split_once('=') {
                pair
            } else {
                (*parse::segment::keys(kind).get(i).ok_or(EINVAL)?, pair)
            };
            fields.insert(k, v);
        }
        fields.insert(key, arg);
        let args = fields
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(":");
        if kind == "overlay" {
            let over = c.incoming[1].as_ref().ok_or(EINVAL)?;
            let (x, y) = geometry::overlay(&args, size, (over.w as u32, over.h as u32))
                .map_err(|_| EINVAL)?;
            let Operation::Overlay(_, _, range) = step.op else {
                return Err(EINVAL);
            };
            step.op = Operation::Overlay(x, y, range)
        } else {
            let spec = geometry::normalize(kind, &args, size).map_err(|_| EINVAL)?;
            let chain = FilterChain::parse(&spec).map_err(|_| EINVAL)?;
            step.op = Operation::Filter(chain)
        }
        c.spec = Some(format!("{kind}={args}"));
        c.options.insert(key.to_owned(), arg.to_owned());
        Ok(())
    }
}
unsafe fn dispatch(g: &mut RawGraph, cmd: &Command, response: &mut String) -> Fallible<()> {
    let mut result = Err(UNSUPPORTED);
    // SAFETY: 指令只替换节点内部状态，不会改动上下文表。
    unsafe {
        for i in 0..g.contexts.len() {
            let ctx = g.contexts[i];
            let c = &*ctx;
            if cmd.target == "all"
                || cmd.target == (*c.filter).kind
                || c.title.as_bytes() == cmd.target.as_bytes()
            {
                result = process(g, ctx, &cmd.name, &cmd.value, response);
                if result != Err(UNSUPPORTED) && (result.is_err() || cmd.flags & 1 != 0) {
                    break;
                }
            }
        }
    }
    result
}
unsafe fn reply(out: *mut c_char, len: i32, response: &str) {
    if out.is_null() || len <= 0 {
        return;
    }
    let n = response.len().min(len as usize - 1);
    // SAFETY: 输出缓冲区按调用方给出的长度截断，末尾保留零字节。
    unsafe {
        ptr::copy_nonoverlapping(response.as_ptr(), out.cast(), n);
        out.add(n).write(0)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_process_command(
    ctx: *mut Context,
    cmd: *const c_char,
    arg: *const c_char,
    out: *mut c_char,
    len: i32,
    _flags: i32,
) -> i32 {
    // SAFETY: 在上下文所属的独占图上同步执行，参数仅在本次调用期间借用。
    status(|| unsafe {
        let graph = ctx.as_ref().ok_or(EINVAL)?.graph.as_mut().ok_or(EINVAL)?;
        let mut answer = String::new();
        let result = process(graph, ctx, text(cmd)?, text(arg)?, &mut answer);
        reply(out, len, &answer);
        result
    })
}
unsafe fn command(
    target: *const c_char,
    name: *const c_char,
    arg: *const c_char,
    flags: i32,
    time: f64,
) -> Fallible<Command> {
    // SAFETY: 将调用者传入的临时 C 字符串复制到有界命令对象。
    unsafe {
        let target = text(target)?;
        let name = text(name)?;
        let value = text(arg)?;
        if target.is_empty()
            || name.is_empty()
            || target.len() + name.len() + value.len() > 4096
            || !time.is_finite()
        {
            return Err(EINVAL);
        }
        Ok(Command {
            target: target.into(),
            name: name.into(),
            value: value.into(),
            flags,
            time,
        })
    }
}
#[unsafe(no_mangle)]
pub(in crate::filtergraph::ffi) unsafe extern "C" fn avfilter_graph_send_command(
    graph: *mut RawGraph,
    target: *const c_char,
    cmd: *const c_char,
    arg: *const c_char,
    out: *mut c_char,
    len: i32,
    flags: i32,
) -> i32 {
    // SAFETY: 图只在调用期间借用，输出按指定长度写入。
    status(|| unsafe {
        let g = graph.as_mut().ok_or(UNSUPPORTED)?;
        let cmd = command(target, cmd, arg, flags, 0.)?;
        let mut answer = String::new();
        let result = dispatch(g, &cmd, &mut answer);
        reply(out, len, &answer);
        result
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_queue_command(
    graph: *mut RawGraph,
    target: *const c_char,
    cmd: *const c_char,
    arg: *const c_char,
    flags: i32,
    time: f64,
) -> i32 {
    // SAFETY: 复制所有参数后按时间稳定插入。队列上限避免外部命令无限积压。
    status(|| unsafe {
        let g = graph.as_mut().ok_or(EINVAL)?;
        if g.commands.len() >= 256 {
            return Err(ENOMEM);
        }
        let cmd = command(target, cmd, arg, flags, time)?;
        let i = g.commands.partition_point(|item| item.time <= time);
        g.commands.try_reserve(1).map_err(|_| ENOMEM)?;
        g.commands.insert(i, cmd);
        Ok(())
    })
}
pub(super) unsafe fn run(g: &mut RawGraph, pts: i64) {
    if pts == i64::MIN || g.commands.is_empty() {
        return;
    }
    // SAFETY: 已配置的图持有有效源端，取出命令后再更新节点。
    unsafe {
        let tb = (*g.source).params.tb;
        let now = pts as f64 * f64::from(tb.num) / f64::from(tb.den);
        while g.commands.front().is_some_and(|cmd| cmd.time <= now) {
            if let Some(cmd) = g.commands.pop_front() {
                let _ = dispatch(g, &cmd, &mut String::new());
            }
        }
    }
}

//! 输入选项按文件隔离。先检查协议，再按实际探测到的封装和流头执行限制。
use std::{io, path::Path};

#[path = "../rust/access/src/port.rs"]
pub(crate) mod port;

pub(crate) fn matches(name: &str, list: &str) -> bool {
    port::av_match_list(Some(name.as_bytes()), Some(list.as_bytes()), b',' as _) != 0
}

pub(crate) fn aliases(fmt: &str) -> &str {
    match fmt {
        "mov" | "mp4" | "m4a" | "3gp" | "3g2" | "mj2" | "isomp4" => "mov,mp4,m4a,3gp,3g2,mj2",
        "matroska" | "webm" | "mkv" => "matroska,webm",
        "wave" => "wav",
        "jpeg" => "jpeg_pipe",
        "png" => "png_pipe",
        "webp" => "webp_pipe",
        _ => fmt,
    }
}

pub(crate) fn protocol(path: &Path) -> &str {
    let label = path.to_str().unwrap_or_default();
    if rff_io::is_pipe(label) {
        return "pipe";
    }
    // Unix 路径可能包含非 UTF-8 字节，只解码冒号之前的 ASCII 协议名。
    let bytes = path.as_os_str().as_encoded_bytes();
    if let Some(i) = bytes.iter().position(|&b| b == b':')
        && i != 0
        && bytes[..i]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(b))
        && let Ok(scheme) = std::str::from_utf8(&bytes[..i])
    {
        return scheme;
    }
    "file"
}

pub(crate) fn is_playlist(path: &Path) -> bool {
    // 与 source::open 保持一致，只有网络 URL 需要去掉查询参数和片段。
    let label = path.to_str().unwrap_or_default();
    if rff_io::is_url(label) || rff_io::is_udp(label) {
        return label
            .split(['?', '#'])
            .next()
            .is_some_and(|s| s.ends_with(".m3u8"));
    }
    label
        .strip_prefix("file:")
        .map_or(path, Path::new)
        .extension()
        .is_some_and(|s| s == "m3u8")
}

/// 未被 source::open 识别的 URL 会落入普通文件分支，必须在打开前拒绝。
/// AVIO 层支持直接 TCP，其连接走独立实现，不使用这个检查。
pub(crate) fn check_source(path: &Path) -> io::Result<()> {
    let label = path.to_str().unwrap_or_default();
    if protocol(path) == "file"
        || rff_io::is_pipe(label)
        || rff_io::is_url(label)
        || rff_io::is_udp(label)
    {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(22))
    }
}

pub(crate) fn check_protocol(
    path: &Path,
    allow: Option<&str>,
    deny: Option<&str>,
) -> io::Result<()> {
    let scheme = protocol(path);
    if allow.is_some_and(|s| !matches(scheme, s)) || deny.is_some_and(|s| matches(scheme, s)) {
        return Err(io::Error::from_raw_os_error(22));
    }
    // 网络后端不能逐跳拦截重定向和嵌套请求，显式设置协议限制时拒绝走这条路径。
    if (allow.is_some() || deny.is_some())
        && (!matches!(scheme, "file" | "pipe" | "udp" | "tcp")
            || (scheme == "udp" && is_playlist(path)))
    {
        return Err(io::Error::from_raw_os_error(22));
    }
    Ok(())
}

pub(crate) const DEFAULT_MAX_STREAMS: i32 = 1000;

/// 没有自定义常量组的 AV_OPT_TYPE_INT。选项可用原版内建常量参与表达式，
/// 先按浮点值检查范围，再将中点舍入到偶数。
pub(crate) fn option_i32(value: &str, default: i64, min: f64, max: f64) -> Result<i32, i32> {
    let n = if let Ok(n) = value.parse::<f64>() {
        n
    } else {
        crate::eval::Formula::compile(value, &["default", "max", "min", "none", "all"])?
            .evaluate(&[default as f64, max, min, 0., -1.])?
    };
    if !(min..=max).contains(&n) {
        return Err(-34);
    }
    i32::try_from(n.round_ties_even() as i64).map_err(|_| -34)
}

pub(crate) fn max_streams(value: &str) -> Result<i32, i32> {
    option_i32(
        value,
        i64::from(DEFAULT_MAX_STREAMS),
        0.,
        f64::from(i32::MAX),
    )
}

#[derive(Clone, Default)]
pub(crate) struct Input {
    allow: Option<String>,
    deny: Option<String>,
    formats: Option<String>,
    streams: Option<usize>,
    pixels: Option<u64>,
    pub alloc: Option<usize>,
}

pub(crate) fn integer(value: &str) -> Result<i64, String> {
    if let Ok(n) = value.parse() {
        return Ok(n);
    }
    let n = crate::eval::value(value).map_err(|_| format!("参数不是有效数值 {value}"))?;
    if n.fract() != 0. || n < i64::MIN as f64 || n >= -(i64::MIN as f64) {
        return Err(format!("整数参数越界 {value}"));
    }
    Ok(n as i64)
}

impl Input {
    pub fn accepts(key: &str) -> bool {
        matches!(
            key,
            "-protocol_whitelist"
                | "-protocol_blacklist"
                | "-format_whitelist"
                | "-max_streams"
                | "-max_pixels"
                | "-max_alloc"
        )
    }

    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        let invalid = || format!("无效的 {key} 参数 {value}");
        match key {
            "-protocol_whitelist" => self.allow = Some(value.into()),
            "-protocol_blacklist" => self.deny = Some(value.into()),
            "-format_whitelist" => self.formats = Some(value.into()),
            "-max_streams" => {
                self.streams = Some(max_streams(value).map_err(|_| invalid())? as usize)
            }
            "-max_pixels" => self.pixels = Some(integer(value)?.try_into().map_err(|_| invalid())?),
            "-max_alloc" => self.alloc = Some(value.parse().map_err(|_| invalid())?),
            _ => return Err(invalid()),
        }
        Ok(())
    }

    pub fn start(&self, path: &Path, forced: Option<&str>) -> io::Result<()> {
        // 预留普通 AVIO 的最小读缓冲，后续各媒体块仍需独立检查。
        self.allocation(32768)?;
        if forced != Some("lavfi") {
            check_protocol(path, self.allow.as_deref(), self.deny.as_deref())?;
            check_source(path)?;
            if is_playlist(path) {
                self.format("hls")?;
            }
        }
        if let Some(fmt) = forced {
            self.format(fmt)?;
        }
        Ok(())
    }

    pub fn format(&self, fmt: &str) -> io::Result<()> {
        if self
            .formats
            .as_deref()
            .is_some_and(|list| !matches(aliases(fmt), list))
        {
            return Err(io::Error::from_raw_os_error(22));
        }
        Ok(())
    }

    pub fn has_pixel_limit(&self) -> bool {
        self.pixels.is_some()
    }

    pub fn pipe_only(&self) -> bool {
        self.allow.as_deref() == Some("pipe")
    }

    pub fn restricted_format(&self) -> bool {
        self.formats.is_some()
    }

    pub fn allocation(&self, size: usize) -> io::Result<()> {
        if self.alloc.is_some_and(|n| size > n) {
            return Err(io::Error::from_raw_os_error(12));
        }
        Ok(())
    }

    pub fn stream_cap(&self) -> usize {
        self.streams
            .unwrap_or(DEFAULT_MAX_STREAMS as usize)
            .min(DEFAULT_MAX_STREAMS as usize)
    }

    pub fn count(&self, count: usize) -> io::Result<()> {
        if self.streams.is_some_and(|n| count > n) {
            return Err(io::Error::from_raw_os_error(12));
        }
        Ok(())
    }

    pub fn dimensions(&self, width: u32, height: u32) -> io::Result<()> {
        let area = u64::from(width) * u64::from(height);
        if self.pixels.is_some_and(|n| area > n) {
            return Err(io::Error::from_raw_os_error(22));
        }
        Ok(())
    }

    pub fn header(&self, streams: &[rff_format::Stream]) -> io::Result<()> {
        self.count(streams.len())?;
        for s in streams {
            self.dimensions(s.width, s.height)?;
            self.allocation(s.extradata.len())?;
        }
        Ok(())
    }
}

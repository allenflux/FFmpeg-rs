//! 文件名模板、URL 分解以及小块输出的包诊断。
use super::*;
use std::fmt::Write;

fn render(path: &[u8], n: i32, flags: i32, dst: &mut [u8]) -> i32 {
    let mut used = 0usize;
    let mut copy = |bytes: &[u8]| {
        let remaining = dst.len().saturating_sub(used + 1);
        let available = remaining.min(bytes.len());
        if available > 0 {
            dst[used..used + available].copy_from_slice(&bytes[..available])
        }
        used = used.saturating_add(bytes.len());
    };
    let mut i = 0;
    let mut found = false;
    let mut good = true;
    while i < path.len() {
        let byte = path[i];
        i += 1;
        if byte != b'%' {
            copy(&[byte]);
            continue;
        }
        let mut width = 0;
        while let Some(b) = path.get(i).filter(|v| v.is_ascii_digit()) {
            width = width * 10 + usize::from(*b - b'0');
            i += 1;
            if width > 1 << 20 {
                good = false;
                break;
            }
        }
        if !good {
            break;
        }
        match path.get(i) {
            Some(b'%') => copy(b"%"),
            Some(b'd') if !found || flags & 1 != 0 => {
                found = true;
                let digits = n.unsigned_abs().to_string();
                if n < 0 {
                    copy(b"-")
                }
                let mut padding = width.saturating_sub(digits.len());
                while padding > 0 {
                    let count = padding.min(128);
                    copy(&[b'0'; 128][..count]);
                    padding -= count
                }
                copy(digits.as_bytes());
            }
            _ => {
                good = false;
                break;
            }
        }
        i += 1;
    }
    if !dst.is_empty() {
        dst[used.min(dst.len() - 1)] = 0
    }
    if found && good && (flags & 2 != 0 || used < dst.len()) {
        0
    } else {
        -1
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_filename_number_test(path: *const c_char) -> i32 {
    if path.is_null() {
        return 0;
    }
    // SAFETY: 模板零终止，计数模式不写目标缓冲。
    i32::from(render(unsafe { CStr::from_ptr(path) }.to_bytes(), 1, 2, &mut []) == 0)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_get_frame_filename2(
    buf: *mut u8,
    size: i32,
    path: *const c_char,
    n: i32,
    flags: i32,
) -> i32 {
    if path.is_null() || buf.is_null() || size <= 0 {
        return -1;
    }
    // SAFETY: 输入模板零终止，输出及结尾零限于 size 个字节。
    unsafe {
        render(
            CStr::from_ptr(path).to_bytes(),
            n,
            flags,
            std::slice::from_raw_parts_mut(buf, size as usize),
        )
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_get_frame_filename(
    buf: *mut u8,
    size: i32,
    path: *const c_char,
    n: i32,
) -> i32 {
    // SAFETY: 旧接口使用禁止多重格式符的默认标志。
    unsafe { av_get_frame_filename2(buf, size, path, n, 0) }
}

struct Url<'a> {
    proto: &'a [u8],
    auth: &'a [u8],
    host: &'a [u8],
    port: i32,
    path: &'a [u8],
}
fn split(url: &[u8]) -> Url<'_> {
    let mut result = Url {
        proto: &[],
        auth: &[],
        host: &[],
        port: -1,
        path: url,
    };
    let Some(i) = url.iter().position(|&b| b == b':') else {
        return result;
    };
    result.proto = &url[..i];
    let mut rest = &url[i + 1..];
    for _ in 0..2 {
        rest = rest.strip_prefix(b"/").unwrap_or(rest)
    }
    let path = rest
        .iter()
        .position(|b| b"/?#".contains(b))
        .unwrap_or(rest.len());
    result.path = &rest[path..];
    rest = &rest[..path];
    if let Some(i) = rest.iter().rposition(|&b| b == b'@') {
        result.auth = &rest[..i];
        rest = &rest[i + 1..]
    }
    let port = if rest.starts_with(b"[")
        && let Some(end) = rest.iter().position(|&b| b == b']')
    {
        result.host = &rest[1..end];
        rest[end + 1..].strip_prefix(b":")
    } else if let Some(i) = rest.iter().position(|&b| b == b':') {
        result.host = &rest[..i];
        Some(&rest[i + 1..])
    } else {
        result.host = rest;
        None
    };
    if let Some(port) = port {
        result.port = port
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .fold(0i32, |v, b| {
                v.saturating_mul(10).saturating_add(i32::from(*b - b'0'))
            })
    }
    result
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_url_split(
    proto: *mut u8,
    np: i32,
    auth: *mut u8,
    na: i32,
    host: *mut u8,
    nh: i32,
    port: *mut i32,
    path: *mut u8,
    nf: i32,
    url: *const c_char,
) {
    // SAFETY: 每个非空输出分别按指定容量写入并零终止，输入 URL 在本次调用期间有效。
    unsafe {
        let s = split(if url.is_null() {
            &[]
        } else {
            CStr::from_ptr(url).to_bytes()
        });
        for (dst, size, bytes) in [
            (proto, np, s.proto),
            (auth, na, s.auth),
            (host, nh, s.host),
            (path, nf, s.path),
        ] {
            if !dst.is_null() && size > 0 {
                let n = bytes.len().min(size as usize - 1);
                ptr::copy(bytes.as_ptr(), dst, n);
                dst.add(n).write(0)
            }
        }
        if !port.is_null() {
            *port = s.port
        }
    }
}

// 仅适配上层已经打开的 FILE*。操作系统 stdio 负责该句柄的锁和缓冲，
// 媒体解析、格式化以及字节布局均在 Rust 内完成，不依赖 FFmpeg 运行库。
unsafe extern "C" {
    fn fwrite(data: *const u8, size: usize, count: usize, file: *mut c_void) -> usize;
}
enum Destination {
    File(*mut c_void),
    Log(*mut c_void, i32),
}
impl Destination {
    fn line(&self, s: &str) {
        // SAFETY: C 文件或日志对象由调用方保持有效，写入期间 s 的缓冲区不会变动。
        unsafe {
            match *self {
                Self::File(p) => {
                    if !p.is_null() {
                        fwrite(s.as_ptr(), 1, s.len(), p);
                    }
                }
                Self::Log(ctx, level) => {
                    if let Ok(s) = CString::new(s) {
                        crate::utility::log::av_log(ctx, level, c"%s".as_ptr(), s.as_ptr());
                    }
                }
            }
        }
    }
    unsafe fn hex(&self, buf: *const u8, n: i32) {
        if buf.is_null() || n <= 0 {
            return;
        }
        // SAFETY: 调用者提供 n 字节可读区域，每次只格式化 16 字节。
        let bytes = unsafe { std::slice::from_raw_parts(buf, n as usize) };
        let mut s = String::with_capacity(80);
        for (i, chunk) in bytes.chunks(16).enumerate() {
            s.clear();
            let _ = write!(s, "{:08x} ", i * 16);
            for b in chunk {
                let _ = write!(s, " {b:02x}");
            }
            for _ in chunk.len()..16 {
                s.push_str("   ")
            }
            s.push(' ');
            for &b in chunk {
                s.push(if (32..=126).contains(&b) {
                    b as char
                } else {
                    '.'
                })
            }
            s.push('\n');
            self.line(&s)
        }
    }
    unsafe fn packet(&self, p: *const Packet, body: i32, stream: *const AvStream) {
        // SAFETY: 包和流在本次诊断期间可读，时间基只用于显示。
        unsafe {
            let (Some(pkt), Some(st)) = (p.as_ref(), stream.as_ref()) else {
                return;
            };
            let unit = f64::from(st.time_base.num) / f64::from(st.time_base.den);
            let t = |v: i64| {
                if v == NOPTS {
                    "N/A".into()
                } else {
                    format!("{:.3}", v as f64 * unit)
                }
            };
            self.line(&format!(
                "stream #{}:\n  keyframe={}\n  duration={:.3}\n  dts={}  pts={}\n  size={}\n",
                pkt.stream_index,
                pkt.flags & 1,
                pkt.duration as f64 * unit,
                t(pkt.dts),
                t(pkt.pts),
                pkt.size
            ));
            if body != 0 {
                self.hex(pkt.data, pkt.size)
            }
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hex_dump(file: *mut c_void, buf: *const u8, n: i32) {
    // SAFETY: 文件指针和输入数据在调用期间有效。
    unsafe { Destination::File(file).hex(buf, n) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hex_dump_log(ctx: *mut c_void, level: i32, buf: *const u8, n: i32) {
    // SAFETY: 日志参数沿用原有回调契约。
    unsafe { Destination::Log(ctx, level).hex(buf, n) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_pkt_dump2(
    file: *mut c_void,
    p: *const Packet,
    body: i32,
    stream: *const AvStream,
) {
    // SAFETY: 调用方持有有效的包、流和文件。
    unsafe { Destination::File(file).packet(p, body, stream) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_pkt_dump_log2(
    ctx: *mut c_void,
    level: i32,
    p: *const Packet,
    body: i32,
    stream: *const AvStream,
) {
    // SAFETY: 只读取输入数据，不持有其引用。
    unsafe { Destination::Log(ctx, level).packet(p, body, stream) }
}

// 参数集分别来自 MP4 的 avcC/hvcC 或 TS 的 Annex B，SDP 中均以裸 NAL 传输。
fn parameter_sets(b: &[u8], hevc: bool) -> Result<String, i32> {
    if b.is_empty() {
        return Ok(String::new());
    }
    let mut sets = [String::new(), String::new(), String::new()];
    let mut profile = None;
    let mut push = |nal: &[u8]| {
        let Some(&first) = nal.first() else { return };
        let idx = match (hevc, if hevc { first >> 1 & 63 } else { first & 31 }) {
            (true, 32) => 0,
            (true, 33) => 1,
            (true, 34) => 2,
            (false, 7 | 8) => 0,
            _ => return,
        };
        if !hevc && first & 31 == 7 && nal.len() >= 4 {
            profile = Some([nal[1], nal[2], nal[3]])
        }
        let mut out = vec![0; 4 * nal.len().div_ceil(3)];
        crate::hashes::base64(nal, &mut out);
        if !sets[idx].is_empty() {
            sets[idx].push(',')
        }
        sets[idx].push_str(&String::from_utf8_lossy(&out))
    };
    if b[0] == 1 {
        let mut pos = if hevc { 23 } else { 5 };
        let arrays = if hevc { *b.get(22).ok_or(INVALID)? } else { 2 };
        for i in 0..arrays {
            let count = if hevc {
                let v = b.get(pos..pos + 3).ok_or(INVALID)?;
                pos += 3;
                usize::from(u16::from_be_bytes([v[1], v[2]]))
            } else {
                pos += 1;
                usize::from(*b.get(pos - 1).ok_or(INVALID)? & if i == 0 { 31 } else { 255 })
            };
            for _ in 0..count {
                let len = b.get(pos..pos + 2).ok_or(INVALID)?;
                let n = usize::from(u16::from_be_bytes([len[0], len[1]]));
                pos += 2;
                push(b.get(pos..pos + n).ok_or(INVALID)?);
                pos += n
            }
        }
    } else {
        let mut start = 0;
        for end in b
            .windows(3)
            .enumerate()
            .filter_map(|(i, v)| (v == [0, 0, 1]).then_some(i))
            .chain([b.len()])
        {
            if start != 0 && end > start {
                let mut nal = &b[start..end];
                while let Some(n) = nal.strip_suffix(&[0]) {
                    nal = n
                }
                push(nal)
            }
            start = end + 3;
        }
    }
    if hevc {
        let mut fields = Vec::new();
        for (key, val) in ["vps", "sps", "pps"].into_iter().zip(sets) {
            if !val.is_empty() {
                fields.push(format!("sprop-{key}={val}"))
            }
        }
        if fields.is_empty() {
            return Err(INVALID);
        }
        Ok(fields.join("; "))
    } else {
        let [a, b, c] = profile.ok_or(INVALID)?;
        Ok(format!(
            "; sprop-parameter-sets={}; profile-level-id={a:02X}{b:02X}{c:02X}",
            sets[0]
        ))
    }
}
fn media_sdp(
    out: &mut String,
    par: &Parameters,
    dynamic: i32,
    port: i32,
    address: &str,
) -> Result<(), i32> {
    if !(0..=65536).contains(&par.extradata_size)
        || par.extradata_size > 0 && par.extradata.is_null()
    {
        return Err(INVALID);
    }
    let extra = if par.extradata_size == 0 {
        &[]
    } else {
        // SAFETY: 流持有完整 codecpar，按已检查长度读取附加数据。
        unsafe { std::slice::from_raw_parts(par.extradata, par.extradata_size as usize) }
    };
    let rate = par.sample_rate;
    let ch = par.ch_layout.nb_channels;
    let id = par.codec_id;
    let kind = match par.codec_type {
        0 => "video",
        1 => "audio",
        _ => return Err(ENOSYS),
    };
    let pt = match id {
        1 | 2 => 32,
        7 => 26,
        86016 | 86017 => 14,
        65542 if rate == 8000 && ch == 1 => 0,
        65543 if rate == 8000 && ch == 1 => 8,
        65537 if rate == 44100 && (1..=2).contains(&ch) => 12 - ch,
        _ => dynamic,
    };
    if pt > 127 || port > 65535 {
        return Err(EINVAL);
    }
    let _ = write!(out, "m={kind} {port} RTP/AVP {pt}\r\n{address}");
    if par.bit_rate > 0 {
        let _ = write!(out, "b=AS:{}\r\n", par.bit_rate / 1000);
    }
    if par.framerate.num > 0 && par.framerate.den > 0 {
        let _ = write!(
            out,
            "a=framerate:{}\r\n",
            f64::from(par.framerate.num) / f64::from(par.framerate.den)
        );
    }
    if pt < 96 {
        return Ok(());
    }
    let mut fmt = String::new();
    let rtp = match id {
        27 => {
            fmt = format!("packetization-mode=1{}", parameter_sets(extra, false)?);
            "H264/90000".into()
        }
        172 => {
            fmt = parameter_sets(extra, true)?;
            "H265/90000".into()
        }
        139 => "VP8/90000".into(),
        166 => "VP9/90000".into(),
        86076 => {
            if ch == 2 {
                fmt = "sprop-stereo=1".into()
            }
            "opus/48000/2".into()
        }
        86018 => {
            if extra.is_empty() {
                return Err(INVALID);
            }
            fmt="profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3; config=".into();
            for byte in extra {
                let _ = write!(fmt, "{byte:02X}");
            }
            format!("MPEG4-GENERIC/{rate}/{ch}")
        }
        65537 => format!("L16/{rate}/{ch}"),
        65542 => format!("PCMU/{rate}/{ch}"),
        65543 => format!("PCMA/{rate}/{ch}"),
        86019 => format!("ac3/{rate}/{ch}"),
        _ => return Err(ENOSYS),
    };
    let _ = write!(out, "a=rtpmap:{pt} {rtp}\r\n");
    if !fmt.is_empty() {
        let _ = write!(out, "a=fmtp:{pt} {fmt}\r\n");
    }
    Ok(())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_sdp_create(
    files: *const *mut Context,
    count: i32,
    buf: *mut u8,
    size: i32,
) -> i32 {
    if files.is_null() || !(1..=128).contains(&count) || buf.is_null() || size <= 0 {
        return EINVAL;
    }
    let mut out = String::new();
    let mut index = 0;
    // SAFETY: 每个输入上下文持有对应数量的流和附加数据；输出保留至少一个终止符字节。
    unsafe {
        *buf = 0;
        for i in 0..count as usize {
            let Some(c) = (*files.add(i)).as_ref() else {
                return EINVAL;
            };
            let url = split(if c.url.is_null() {
                &[]
            } else {
                CStr::from_ptr(c.url).to_bytes()
            });
            if url.host.len() > 255 || url.host.iter().any(|b| b.is_ascii_control()) {
                return EINVAL;
            }
            let host = String::from_utf8_lossy(url.host);
            let ipv6 = host.contains(':');
            let family = if ipv6 { "IP6" } else { "IP4" };
            let mut address = String::new();
            if !host.is_empty() {
                let _ = write!(address, "c=IN {family} {host}");
                if host
                    .parse::<std::net::Ipv4Addr>()
                    .is_ok_and(|ip| ip.is_multicast())
                {
                    let ttl = url
                        .path
                        .split(|&b| b == b'?' || b == b'&')
                        .find_map(|p| {
                            std::str::from_utf8(p.strip_prefix(b"ttl=")?)
                                .ok()?
                                .parse::<u8>()
                                .ok()
                        })
                        .unwrap_or(5);
                    let _ = write!(address, "/{ttl}");
                }
                address.push_str("\r\n");
            }
            if i == 0 {
                let entry = av_dict_get(c.metadata, c"title".as_ptr(), null(), 0);
                let title = if entry.is_null() {
                    b"No Name".as_slice()
                } else {
                    CStr::from_ptr((*entry).value).to_bytes()
                };
                if title.len() > 16384 || title.iter().any(|b| matches!(*b, 10 | 13)) {
                    return EINVAL;
                }
                let src = if ipv6 && count == 1 {
                    "IP6 ::1"
                } else {
                    "IP4 127.0.0.1"
                };
                let _ = write!(
                    out,
                    "v=0\r\no=- 0 0 IN {src}\r\ns={}\r\n",
                    String::from_utf8_lossy(title)
                );
                if count == 1 {
                    out.push_str(&address);
                    address.clear()
                }
                out.push_str("t=0 0\r\na=tool:libavformat 63.21.102\r\n");
            }
            if c.nb_streams > 128 || c.nb_streams != 0 && c.streams.is_null() {
                return EINVAL;
            }
            for j in 0..c.nb_streams as usize {
                let Some(par) = (*c.streams.add(j))
                    .as_ref()
                    .and_then(|s| s.codecpar.as_ref())
                else {
                    return EINVAL;
                };
                let port = if url.port > 0 {
                    url.port.saturating_add(2 * j as i32)
                } else {
                    0
                };
                if let Err(err) = media_sdp(&mut out, par, 96 + index, port, &address) {
                    return err;
                }
                if port == 0 {
                    let _ = write!(out, "a=control:streamid={}\r\n", i + j);
                }
                if out.len() > (1 << 20) {
                    return ENOMEM;
                }
                index += 1;
            }
        }
        let len = out.len().min(size as usize - 1);
        ptr::copy_nonoverlapping(out.as_ptr(), buf, len);
        *buf.add(len) = 0;
        if len < out.len() {
            return -28;
        }
    }
    0
}

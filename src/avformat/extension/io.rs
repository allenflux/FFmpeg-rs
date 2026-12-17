//! 补充 AVIO 文本、包、探测与协议能力。无定位回调的探测前缀保留在上下文中重放。
use super::*;
use crate::{
    bprint::{Print, append},
    dict::{Dict, av_dict_get, av_dict_set},
};
use std::{
    ffi::VaList,
    net::{SocketAddr, TcpListener, TcpStream},
    ptr::null,
    time::Duration,
};

#[unsafe(no_mangle)]
unsafe extern "C" fn avio_vprintf(p: *mut Avio, fmt: *const c_char, args: VaList<'_>) -> i32 {
    if p.is_null() || fmt.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用方的格式串及可变参数与 C 原型一致，临时字节串在写入期间有效。
    unsafe {
        let data = crate::utility::log::body(fmt, args);
        let Ok(n) = i32::try_from(data.len()) else {
            return ENOMEM;
        };
        avio_write(p, data.as_ptr(), n);
        if (*p).error < 0 { (*p).error } else { n }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_printf(p: *mut Avio, fmt: *const c_char, args: ...) -> i32 {
    // SAFETY: 转交本次调用的正确参数列表，不跨越可变参数的生命周期。
    unsafe { avio_vprintf(p, fmt, args) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_print_string_array(p: *mut Avio, strings: *const *const c_char) {
    if p.is_null() || strings.is_null() {
        return;
    }
    // SAFETY: 调用者按约定提供以空指针结尾的字符串指针数组。
    unsafe {
        for i in 0..65536 {
            let s = *strings.add(i);
            if s.is_null() {
                return;
            }
            let value = CStr::from_ptr(s).to_bytes();
            let Ok(n) = i32::try_from(value.len()) else {
                (*p).error = ENOMEM;
                return;
            };
            avio_write(p, value.as_ptr(), n);
            if (*p).error < 0 {
                return;
            }
        }
        (*p).error = EINVAL;
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_read_to_bprint(p: *mut Avio, out: *mut Print, mut max: usize) -> i32 {
    if out.is_null() {
        return EINVAL;
    }
    let mut buf = [0; 1024];
    // SAFETY: AVIO 每次仅写入栈上数组的有效范围，目标打印缓冲在整个循环期间有效。
    unsafe {
        while max > 0 {
            let n = avio_read(p, buf.as_mut_ptr(), max.min(buf.len()) as i32);
            if n == EOF {
                return 0;
            }
            if n <= 0 {
                return n;
            }
            append(out, &buf[..n as usize]);
            if (*out).len >= (*out).size {
                return ENOMEM;
            }
            max -= n as usize;
        }
    }
    0
}
unsafe fn put16(p: *mut Avio, text: *const c_char, be: bool) -> i32 {
    if text.is_null() {
        return EINVAL;
    }
    // SAFETY: 文本零终止，写入时不保留文本或栈缓冲的引用。
    unsafe {
        let Some(io) = p.as_mut() else { return EINVAL };
        let Ok(s) = CStr::from_ptr(text).to_str() else {
            return EINVAL;
        };
        let mut n = 0i32;
        for ch in s.encode_utf16().chain(Some(0)) {
            if let Err(err) = io.write_all(&if be {
                ch.to_be_bytes()
            } else {
                ch.to_le_bytes()
            }) {
                io.error = io_error(err);
                return io.error;
            }
            let Some(next) = n.checked_add(2) else {
                return EINVAL;
            };
            n = next;
        }
        n
    }
}
unsafe fn get16(p: *mut Avio, max: i32, out: *mut u8, cap: i32, be: bool) -> i32 {
    if cap <= 0 || out.is_null() {
        return EINVAL;
    }
    // SAFETY: 目标区域容量为 cap 字节，保留最后一个字节作为结束符。
    unsafe {
        let Some(io) = p.as_mut() else { return EINVAL };
        let mut read = 0;
        let units = std::iter::from_fn(|| {
            if read >= max.saturating_sub(1) {
                return None;
            }
            let mut b = [0; 2];
            read += 2;
            io.read_exact(&mut b).ok()?;
            let word = if be {
                u16::from_be_bytes(b)
            } else {
                u16::from_le_bytes(b)
            };
            (word != 0).then_some(word)
        })
        .fuse();
        let mut written = 0;
        for ch in char::decode_utf16(units) {
            let Ok(ch) = ch else { break };
            let mut bytes = [0; 4];
            for &v in ch.encode_utf8(&mut bytes).as_bytes() {
                if written + 1 < cap as usize {
                    *out.add(written) = v;
                    written += 1
                }
            }
        }
        *out.add(written) = 0;
        read
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_get_str16le(p: *mut Avio, max: i32, out: *mut u8, cap: i32) -> i32 {
    // SAFETY: 调用者提供 cap 字节输出区，读入不超过 max 字节。
    unsafe { get16(p, max, out, cap, false) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_get_str16be(p: *mut Avio, max: i32, out: *mut u8, cap: i32) -> i32 {
    // SAFETY: 与小端入口共享边界检查。
    unsafe { get16(p, max, out, cap, true) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_put_str16le(p: *mut Avio, text: *const c_char) -> i32 {
    // SAFETY: 文本参数为调用者传入的零终止串。
    unsafe { put16(p, text, false) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_put_str16be(p: *mut Avio, text: *const c_char) -> i32 {
    // SAFETY: 与小端入口共享输入约束。
    unsafe { put16(p, text, true) }
}
#[unsafe(no_mangle)]
pub(in crate::avformat) unsafe extern "C" fn avio_pause(p: *mut Avio, pause: i32) -> i32 {
    // SAFETY: 调用方保证提供的暂停回调与 opaque 在调用期间有效。
    unsafe {
        let Some(io) = p.as_mut() else { return EINVAL };
        io.pause.map_or(ENOSYS, |f| f(io.opaque, pause))
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_seek_time(p: *mut Avio, stream: i32, ts: i64, flags: i32) -> i64 {
    // SAFETY: 时间定位回调与不可见参数由同一调用者维护。
    unsafe {
        let Some(io) = p.as_mut() else {
            return EINVAL.into();
        };
        let Some(seek) = io.read_seek else {
            return ENOSYS.into();
        };
        let ret = seek(io.opaque, stream, ts, flags);
        if ret >= 0 {
            io.eof = 0;
            io.reset_input();
            if let Some(pos) = io.seek {
                let n = pos(io.opaque, 0, 1);
                if n >= 0 {
                    io.pos = n
                } else if n != i64::from(ENOSYS) {
                    return n;
                }
            }
        }
        ret
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_write_marker(p: *mut Avio, ts: i64, kind: i32) {
    // SAFETY: 刷新后更新下一个数据块的标记，回调在 Avio::write 中消费。
    unsafe {
        let Some(io) = p.as_mut() else { return };
        if kind == 5 {
            if io.used() >= io.min_packet_size.max(0) as usize
                && let Err(e) = io.flush()
            {
                io.error = io_error(e);
            }
            return;
        }
        if io.write_type.is_none() {
            return;
        }
        let kind = if kind == 2 && io.ignore != 0 { 3 } else { kind };
        // 连续的头尾标记合并。普通数据只有在离开头尾区段时才需要刷新。
        if (kind == 3 && !matches!(io.marker.0, 0 | 4))
            || (matches!(kind, 0 | 4) && kind == io.marker.0)
        {
            return;
        }
        if let Err(e) = io.flush() {
            io.error = io_error(e);
            return;
        }
        io.marker = (kind, ts);
    }
}

unsafe fn append_packet(io: *mut Avio, p: *mut Packet, n: i32) -> i32 {
    if n < 0 || p.is_null() || io.is_null() {
        return EINVAL;
    }
    if n as usize > crate::limits::memory_bytes() / 8 {
        return ENOMEM;
    }
    // SAFETY: 新增空间已由包分配器补零，短读后收缩有效长度并重新补足末尾填充。
    unsafe {
        let start = (*p).size;
        if start < 0 || start as usize + n as usize > crate::limits::memory_bytes() / 4 {
            return ENOMEM;
        }
        if n == 0 {
            return 0;
        }
        let ret = decoder::packet::av_grow_packet(p, n);
        if ret < 0 {
            return ret;
        }
        let got = avio_read(io, (*p).data.add(start as usize), n);
        if got < n {
            (*p).size = start + got.max(0);
            (*p).data.add((*p).size as usize).write_bytes(0, PADDING);
            (*p).flags |= 2;
            if (*p).size == 0 {
                av_packet_unref(p)
            }
        }
        got
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_get_packet(io: *mut Avio, p: *mut Packet, n: i32) -> i32 {
    if p.is_null() || io.is_null() {
        return EINVAL;
    }
    // SAFETY: 输出包必须未持有其他资源，写入初始空包后再填充数据。
    unsafe {
        p.write(Packet {
            pos: (*io).tell(),
            ..Packet::blank()
        });
        append_packet(io, p, n)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_append_packet(io: *mut Avio, p: *mut Packet, n: i32) -> i32 {
    // SAFETY: 已有包由调用者独占，空包走首次分配路径。
    unsafe {
        if p.is_null() || (*p).size == 0 {
            av_get_packet(io, p, n)
        } else {
            append_packet(io, p, n)
        }
    }
}

#[repr(C)]
struct Probe {
    filename: *const c_char,
    buf: *const u8,
    len: i32,
    mime: *const c_char,
}
fn identify(bytes: &[u8], name: &[u8], mime: &[u8]) -> (*const InputFormat, i32) {
    let reg = crate::media::formats();
    let magic = reg.probe(bytes);
    // 仅用解复用器公布的扩展名和 MIME 类型打分，不能直接复用封装器的输出提示。
    let extension = name
        .iter()
        .rposition(|&b| b == b'.')
        .map_or(&[][..], |i| &name[i + 1..]);
    let ext = |list: &[u8]| {
        list.split(|&x| x == b',')
            .any(|s| s.eq_ignore_ascii_case(extension))
    };
    let hinted = if ext(b"mov,mp4,m4a,3gp,3g2,mj2,psp,m4v,m4b,ism,ismv,isma,f4v,avif,heic,heif") {
        Some("mp4")
    } else if ext(b"mp2,mp3,m2a,mpa") {
        Some("mp3")
    } else if ext(b"mkv,mk3d,mka,mks,webm") {
        Some("matroska")
    } else if ext(b"flac") {
        Some("flac")
    } else {
        None
    };
    let typed = if mime.eq_ignore_ascii_case(b"audio/mpeg") {
        Some("mp3")
    } else if [
        b"audio/webm".as_slice(),
        b"audio/x-matroska",
        b"video/webm",
        b"video/x-matroska",
    ]
    .iter()
    .any(|s| s.eq_ignore_ascii_case(mime))
    {
        Some("matroska")
    } else {
        None
    };
    let detected = magic.map(|f| match f.name {
        "mov" => "mp4",
        "webm" => "matroska",
        n => n,
    });
    let Some(name) = detected.or(typed).or(hinted) else {
        return (null(), 0);
    };
    let Ok(key) = CString::new(name) else {
        return (null(), 0);
    };
    // SAFETY: 查找使用本地零终止名称，返回静态描述。
    let p = unsafe { output::av_find_input_format(key.as_ptr()) };
    if p.is_null() {
        return (null(), 0);
    }
    let base = if detected.is_some() {
        match name {
            "mp3" => 51,
            "mpegts" => 50,
            "wav" => 99,
            _ => 100,
        }
    } else {
        i32::from(hinted == Some(name))
    };
    let score = (base + 30 * i32::from(typed == Some(name))).min(100);
    (p, score)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_probe_input_format3(
    pd: *const Probe,
    opened: i32,
    score: *mut i32,
) -> *const InputFormat {
    // SAFETY: 探测区域按调用者声明长度读取，两个可选提示字符串零终止。
    unsafe {
        if !score.is_null() {
            *score = 0
        }
        let Some(d) = pd.as_ref() else { return null() };
        if opened == 0 || d.len < 0 || d.len > 0 && d.buf.is_null() {
            return null();
        }
        let bytes = if d.len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(d.buf, (d.len as usize).min(1 << 20))
        };
        let get = |p: *const c_char| {
            if p.is_null() {
                &[][..]
            } else {
                CStr::from_ptr(p).to_bytes()
            }
        };
        let (f, n) = identify(bytes, get(d.filename), get(d.mime));
        if !score.is_null() {
            *score = n
        }
        f
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_probe_input_format2(
    pd: *const Probe,
    opened: i32,
    score: *mut i32,
) -> *const InputFormat {
    // SAFETY: score 同时作为调用方传入的最低分和成功时的输出位置。
    unsafe {
        let mut n = 0;
        let p = av_probe_input_format3(pd, opened, &mut n);
        if score.is_null() {
            return p;
        }
        if n <= *score {
            return null();
        }
        *score = n;
        p
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_probe_input_format(pd: *const Probe, opened: i32) -> *const InputFormat {
    // SAFETY: 探测过程不保存调用者的数据。
    unsafe { av_probe_input_format3(pd, opened, null_mut()) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_probe_input_buffer2(
    p: *mut Avio,
    fmt: *mut *const InputFormat,
    url: *const c_char,
    _log: *mut c_void,
    offset: u32,
    max: u32,
) -> i32 {
    if fmt.is_null() || max != 0 && max < 2048 {
        return EINVAL;
    }
    let limit = (if max == 0 { 1 << 20 } else { max as usize })
        .min(crate::limits::memory_bytes() / 64)
        .min(1 << 20);
    if offset as usize >= limit {
        return EINVAL;
    }
    // SAFETY: 上下文由调用者独占，探测完成后还原读位置或缓存无法回退的回调输入。
    unsafe {
        let Some(io) = p.as_mut() else { return EINVAL };
        let start = io.tell();
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(limit).is_err() || io.replay.try_reserve(limit).is_err() {
            return ENOMEM;
        }
        let mut outcome = INVALID;
        while bytes.len() < limit {
            let old = bytes.len();
            let end = (old * 2).max(2048).min(limit);
            bytes.resize(end, 0);
            let mut n = old;
            while n < end {
                match io.read(&mut bytes[n..]) {
                    Ok(0) => break,
                    Ok(k) => n += k,
                    Err(e) => {
                        outcome = io_error(e);
                        break;
                    }
                }
            }
            bytes.truncate(n);
            if n > offset as usize {
                let d = Probe {
                    filename: url,
                    buf: bytes.as_ptr().add(offset as usize),
                    len: n as i32 - offset as i32,
                    mime: null(),
                };
                let mut score = 0;
                let result = av_probe_input_format3(&d, 1, &mut score);
                if !result.is_null() && (score > 25 || n == limit || n < end) {
                    *fmt = result;
                    outcome = score;
                    break;
                }
            }
            if n < end {
                break;
            }
        }
        if io.seekable == 0 || io.seek(SeekFrom::Start(start.max(0) as u64)).is_err() {
            io.replay.truncate(io.replay_left);
            io.replay.extend(bytes.into_iter().rev());
            io.replay_left = io.replay.len();
        }
        io.eof = 0;
        outcome
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_probe_input_buffer(
    p: *mut Avio,
    fmt: *mut *const InputFormat,
    url: *const c_char,
    log: *mut c_void,
    offset: u32,
    max: u32,
) -> i32 {
    // SAFETY: 旧版接口忽略探测分数，保留错误码。
    unsafe { av_probe_input_buffer2(p, fmt, url, log, offset, max).min(0) }
}

const PROTOCOLS: [&CStr; 5] = [c"file", c"tcp", c"http", c"https", c"udp"];
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_enum_protocols(state: *mut *mut c_void, output: i32) -> *const c_char {
    // SAFETY: 迭代器值只保存协议下标，绝不当成内存地址解引用。
    let Some(slot) = (unsafe { state.as_mut() }) else {
        return null();
    };
    let i = slot.addr();
    if i >= PROTOCOLS.len() || output != 0 && i > 1 {
        return null();
    }
    *slot = ptr::without_provenance_mut(i + 1);
    PROTOCOLS[i].as_ptr()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_find_protocol_name(url: *const c_char) -> *const c_char {
    if url.is_null() {
        return null();
    }
    // SAFETY: url 以零结尾，返回值指向静态表。
    let text = unsafe { CStr::from_ptr(url) }.to_bytes();
    let Some(i) = text.iter().position(|b| *b == b':') else {
        return c"file".as_ptr();
    };
    if text[..i].contains(&b'/') {
        return c"file".as_ptr();
    }
    PROTOCOLS
        .iter()
        .find(|s| s.to_bytes() == &text[..i])
        .map_or(null(), |s| s.as_ptr())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_protocol_get_class(name: *const c_char) -> *const c_void {
    if name.is_null() {
        return null();
    }
    // SAFETY: 用户指定的协议名为零终止字符串。
    let name = unsafe { CStr::from_ptr(name) };
    extension::protocol_class(name)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_check(url: *const c_char, flags: i32) -> i32 {
    if url.is_null() || flags & 3 == 0 {
        return EINVAL;
    }
    // SAFETY: 只检查本地文件权限，不创建或截断文件。
    let text = unsafe { CStr::from_ptr(url) }.to_bytes();
    if text.windows(3).any(|s| s == b"://") {
        return ENOSYS;
    }
    use std::os::unix::ffi::OsStrExt;
    let path = Path::new(std::ffi::OsStr::from_bytes(
        text.strip_prefix(b"file:").unwrap_or(text),
    ));
    let meta = match path.metadata() {
        Ok(m) => m,
        Err(e) => return io_error(e),
    };
    if !meta.is_file() {
        return ENOSYS;
    }
    let mut avail = 0;
    if flags & 1 != 0 && File::open(path).is_ok() {
        avail |= 1
    }
    if flags & 2 != 0 && File::options().write(true).open(path).is_ok() {
        avail |= 2
    }
    avail
}

fn connected(stream: TcpStream, write: bool) -> Result<*mut Avio, i32> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(io_error)?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(io_error)?;
    let p = Avio::make(Storage::Socket(stream), write);
    // SAFETY: 新分配的 TCP 上下文尚未交给调用者。
    unsafe { (*p).seekable = 0 }
    Ok(p)
}
pub(super) unsafe fn network(
    pp: *mut *mut Avio,
    url: *const c_char,
    flags: i32,
    opts: *mut *mut c_void,
) -> i32 {
    if !crate::source::network_enabled() {
        return ENOSYS;
    }
    if pp.is_null() || url.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用方提供独占输出槽与可选的字典指针，成功创建后才公开新句柄。
    unsafe {
        *pp = null_mut();
        let Ok(text) = CStr::from_ptr(url).to_str() else {
            return EINVAL;
        };
        let write = flags & 2 != 0;
        if let Some(addr) = text.strip_prefix("tcp://") {
            let (address, query) = addr.split_once('?').unwrap_or((addr, ""));
            let Ok(address) = address.parse::<SocketAddr>() else {
                return EINVAL;
            };
            let dict = opts.cast::<*mut Dict>();
            let entry = if dict.is_null() {
                null_mut()
            } else {
                av_dict_get(*dict, c"listen".as_ptr(), null(), 0)
            };
            let listen = if entry.is_null() {
                query.split('&').any(|s| s == "listen=2")
            } else {
                CStr::from_ptr((*entry).value).to_bytes() == b"2"
            };
            let handle = if listen {
                // 非阻塞 accept 将空闲监听权交还调用方，避免工作线程无限等待。
                let server = match TcpListener::bind(address) {
                    Ok(s) => s,
                    Err(e) => return io_error(e),
                };
                if let Err(e) = server.set_nonblocking(true) {
                    return io_error(e);
                }
                let io = Avio::make(Storage::Listener(server), write);
                (*io).seekable = 0;
                io
            } else {
                let sock = match TcpStream::connect_timeout(&address, Duration::from_secs(10)) {
                    Ok(s) => s,
                    Err(e) => return io_error(e),
                };
                match connected(sock, write) {
                    Ok(io) => io,
                    Err(e) => return e,
                }
            };
            if !entry.is_null() {
                av_dict_set(dict, c"listen".as_ptr(), null(), 0);
            }
            *pp = handle;
            0
        } else if !write
            && ["http://", "https://", "udp://"]
                .iter()
                .any(|scheme| text.starts_with(scheme))
        {
            match crate::source::open(Path::new(text)) {
                Ok(f) => {
                    *pp = Avio::make(Storage::File(f), false);
                    0
                }
                Err(_) => -5,
            }
        } else {
            ENOSYS
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_accept(p: *mut Avio, out: *mut *mut Avio) -> i32 {
    // SAFETY: 监听器和输出句柄分别独占，失败时不返回未初始化的客户端。
    unsafe {
        let (Some(io), Some(slot)) = (p.as_mut(), out.as_mut()) else {
            return EINVAL;
        };
        if matches!(io.storage, Storage::File(_)) {
            return -9; // AVERROR(EBADF)，普通文件没有监听操作，保留原输出槽。
        }
        *slot = null_mut();
        let Storage::Listener(server) = &io.storage else {
            return ENOSYS;
        };
        let socket = match server.accept() {
            Ok((s, _)) => s,
            Err(e) => return io_error(e),
        };
        if let Err(e) = socket.set_nonblocking(false) {
            return io_error(e);
        }
        match connected(socket, io.write_flag != 0) {
            Ok(s) => {
                *slot = s;
                0
            }
            Err(e) => e,
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_handshake(p: *mut Avio) -> i32 {
    // SAFETY: 已接收的 TCP 客户端无需二次握手，检查套接字错误和连接状态。
    let Some(io) = (unsafe { p.as_ref() }) else {
        return EINVAL;
    };
    if matches!(io.storage, Storage::File(_)) {
        // 本地文件打开后即可直接读写，不需要额外握手。
        return 0;
    }
    let Storage::Socket(s) = &io.storage else {
        return ENOSYS;
    };
    match s.take_error() {
        Ok(None) => s.peer_addr().map_or_else(io_error, |_| 0),
        Ok(Some(e)) | Err(e) => io_error(e),
    }
}

//! 同步文件、动态内存和调用方回调共用 AVIO 入口。回调和缓冲区由上层持有。
//! 使用回调时，上层应在解除输入/输出上下文之后释放 AVIOContext。
mod buffer;
#[path = "extension/io.rs"]
pub(super) mod extra;
use super::*;
use std::io::{Cursor, Write};

type ReadFn = unsafe extern "C" fn(*mut c_void, *mut u8, i32) -> i32;
type WriteFn = unsafe extern "C" fn(*mut c_void, *const u8, i32) -> i32;
type SeekFn = unsafe extern "C" fn(*mut c_void, i64, i32) -> i64;
enum Storage {
    File(File),
    Memory(Cursor<Vec<u8>>),
    Callback,
    Socket(std::net::TcpStream),
    Listener(std::net::TcpListener),
}

#[repr(C)]
pub(super) struct Avio {
    class: *const c_void,
    buffer: *mut u8,
    buffer_size: i32,
    ptr: *mut u8,
    end: *mut u8,
    opaque: *mut c_void,
    read_packet: Option<ReadFn>,
    write_packet: Option<WriteFn>,
    seek: Option<SeekFn>,
    pos: i64,
    eof: i32,
    error: i32,
    write_flag: i32,
    max_packet_size: i32,
    min_packet_size: i32,
    checksum: usize,
    checksum_ptr: *mut u8,
    update: *const c_void,
    pause: Option<unsafe extern "C" fn(*mut c_void, i32) -> i32>,
    read_seek: Option<unsafe extern "C" fn(*mut c_void, i32, i64, i32) -> i64>,
    seekable: i32,
    direct: i32,
    pub(super) protocols: access::Protocols,
    write_type: Option<unsafe extern "C" fn(*mut c_void, *const u8, i32, i32, i64) -> i32>,
    ignore: i32,
    ptr_max: *mut u8,
    read_bytes: i64,
    written_bytes: i64,
    storage: Storage,
    replay: Vec<u8>,
    replay_left: usize,
    owned: Vec<u8>,
    output_size: i64,
    marker: (i32, i64),
}
const _: () = {
    assert!(std::mem::offset_of!(Avio, protocols) == 152);
    assert!(std::mem::offset_of!(Avio, storage) == 208);
};
impl Avio {
    fn make(storage: Storage, write: bool) -> *mut Self {
        // SAFETY: 仅清零含标量、裸指针和可空回调的公开前缀，私有枚举单独初始化。
        unsafe {
            let mut io = Box::<Self>::new_uninit();
            let p = io.as_mut_ptr();
            p.cast::<u8>().write_bytes(0, 208);
            let cap = match storage {
                Storage::Memory(_) => 1024,
                Storage::File(_) => 32768,
                _ => 0,
            };
            let mut bytes = Vec::new();
            if cap > 0 && bytes.try_reserve_exact(cap).is_ok() {
                bytes.resize(cap, 0);
                (*p).buffer = bytes.as_mut_ptr();
                (*p).buffer_size = cap as i32;
                (*p).ptr = (*p).buffer;
                (*p).end = (*p).buffer.add(if write { cap } else { 0 });
                (*p).ptr_max = (*p).buffer;
            }
            ptr::addr_of_mut!((*p).owned).write(bytes);
            ptr::addr_of_mut!((*p).output_size).write(0);
            ptr::addr_of_mut!((*p).storage).write(storage);
            ptr::addr_of_mut!((*p).replay).write(Vec::new());
            (*p).replay_left = 0;
            ptr::addr_of_mut!((*p).marker).write((3, NOPTS));
            (*p).write_flag = i32::from(write);
            (*p).seekable = 1;
            Box::into_raw(io.assume_init())
        }
    }
    fn size(&mut self) -> io::Result<u64> {
        match &self.storage {
            Storage::File(f) => Ok(f.metadata()?.len()),
            Storage::Socket(_) | Storage::Listener(_) => Err(io::ErrorKind::Unsupported.into()),
            Storage::Memory(c) => Ok(c.get_ref().len() as u64),
            Storage::Callback => {
                let seek = self
                    .seek
                    .ok_or_else(|| io::Error::from_raw_os_error(-ENOSYS))?;
                // SAFETY: 用户注册的函数与 opaque 在上下文有效期内均有效。
                let len = unsafe { seek(self.opaque, 0, 0x10000) };
                if len >= 0 {
                    return Ok(len as u64);
                }
                // SAFETY: 回调支持 AVSEEK_SIZE 时优先使用，退回到最后一个字节并恢复物理位置。
                unsafe {
                    let end = seek(self.opaque, -1, 2);
                    if end < 0 {
                        return Err(io::Error::from_raw_os_error(
                            end.saturating_neg().min(i32::MAX as i64) as i32,
                        ));
                    }
                    seek(self.opaque, self.pos, 0);
                    Ok(end as u64 + 1)
                }
            }
        }
    }
    fn fail(&mut self, code: i32) -> io::Error {
        self.error = code;
        io::Error::from_raw_os_error(code.saturating_neg())
    }
}
impl Avio {
    fn read_direct(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.write_flag != 0 && !matches!(self.storage, Storage::Socket(_)) {
            return Err(self.fail(EINVAL));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let n = match &mut self.storage {
            Storage::File(f) => f.read(buf)?,
            Storage::Socket(s) => s.read(buf)?,
            Storage::Listener(_) => return Err(io::ErrorKind::Unsupported.into()),
            Storage::Memory(c) => c.read(buf)?,
            Storage::Callback => {
                let Some(read) = self.read_packet else {
                    return Err(self.fail(EINVAL));
                };
                let len = buf.len().min(i32::MAX as usize) as i32;
                // SAFETY: 目标区长度为 len，回调只在这次调用期间写入。
                match unsafe { read(self.opaque, buf.as_mut_ptr(), len) } {
                    EOF => 0,
                    n if n < 0 => return Err(self.fail(n)),
                    n if n > len => return Err(self.fail(INVALID)),
                    n => n as usize,
                }
            }
        };
        self.pos = self.pos.saturating_add(n as i64);
        self.read_bytes = self.read_bytes.saturating_add(n as i64);
        self.eof = i32::from(n == 0);
        Ok(n)
    }
}
impl Avio {
    fn write_direct(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.write_flag == 0 && !matches!(self.storage, Storage::Socket(_)) {
            return Err(self.fail(EINVAL));
        }
        let n = match &mut self.storage {
            Storage::File(f) => f.write(buf)?,
            Storage::Socket(s) => s.write(buf)?,
            Storage::Listener(_) => return Err(io::ErrorKind::Unsupported.into()),
            Storage::Memory(c) => {
                let end = c.position().saturating_add(buf.len() as u64);
                if end > (crate::limits::memory_bytes() / 4).min(i32::MAX as usize) as u64 {
                    return Err(self.fail(ENOMEM));
                }
                let v = c.get_mut();
                v.try_reserve((end as usize).saturating_sub(v.len()))
                    .map_err(|_| io::ErrorKind::OutOfMemory)?;
                c.write(buf)?
            }
            Storage::Callback => {
                let len = buf.len().min(i32::MAX as usize) as i32;
                // SAFETY: 回调仅临时读取源切片，长度不超过 i32 上限。
                match unsafe {
                    if let Some(typed) = self.write_type {
                        let (kind, ts) = self.marker;
                        self.marker = (if matches!(kind, 1 | 2) { 3 } else { kind }, NOPTS);
                        typed(self.opaque, buf.as_ptr(), len, kind, ts)
                    } else if let Some(write) = self.write_packet {
                        write(self.opaque, buf.as_ptr(), len)
                    } else {
                        0
                    }
                } {
                    // write_packet 的非负返回值表示整块写入成功。失败仍推进逻辑位置，
                    // 但不再增加 bytes_written，也不能再次调用下游回调写出同一块。
                    n if n < 0 => {
                        self.error = n;
                        self.pos = self.pos.saturating_add(i64::from(len));
                        return Ok(len as usize);
                    }
                    _ => len as usize,
                }
            }
        };
        self.pos = self.pos.saturating_add(n as i64);
        self.written_bytes = self.written_bytes.saturating_add(n as i64);
        self.output_size = self.output_size.max(self.pos);
        Ok(n)
    }
    fn seek_direct(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match &mut self.storage {
            Storage::File(f) => f.seek(to)?,
            Storage::Socket(_) | Storage::Listener(_) => {
                return Err(io::ErrorKind::Unsupported.into());
            }
            Storage::Memory(c) => c.seek(to)?,
            Storage::Callback => {
                let (off, kind) = match to {
                    SeekFrom::Start(n) => (
                        i64::try_from(n).map_err(|_| io::ErrorKind::InvalidInput)?,
                        0,
                    ),
                    SeekFrom::Current(0) => return Ok(self.pos as u64),
                    SeekFrom::Current(n) => (n, 1),
                    SeekFrom::End(n) => (n, 2),
                };
                let seek = self
                    .seek
                    .ok_or_else(|| io::Error::from_raw_os_error(-ENOSYS))?;
                // SAFETY: 回调和不透明参数由同一调用者传入。
                let pos = unsafe { seek(self.opaque, off, kind) };
                if pos < 0 {
                    return Err(io::Error::from_raw_os_error(
                        pos.saturating_neg().min(i32::MAX as i64) as i32,
                    ));
                }
                pos as u64
            }
        };
        self.pos = pos.try_into().map_err(|_| io::ErrorKind::InvalidInput)?;
        self.eof = 0;
        Ok(pos)
    }
}

// 只在同步的解封装或封装调用内借用 AVIO，上层在此期间不得并发操作或释放它。
pub(super) struct Access(*mut Avio);
// SAFETY: 管线独占使用，AVIO 回调的线程约束由安装回调的调用者保证。
unsafe impl Send for Access {}
impl Access {
    pub(super) unsafe fn new(p: *mut c_void) -> Result<Self, i32> {
        if p.is_null() {
            return Err(EINVAL);
        }
        Ok(Self(p.cast()))
    }
    fn io(&mut self) -> &mut Avio {
        // SAFETY: new 要求指针在管线借用期间始终有效且独占。
        unsafe { &mut *self.0 }
    }
    pub(super) fn can_seek(&mut self) -> bool {
        self.io().seekable & 1 != 0
    }
    pub(super) fn input(mut self) -> Result<(rff_format::SeekInput, u64), i32> {
        if self.io().seekable != 0 {
            let len = self.io().size().map_err(io_error)?;
            return Ok((Box::new(self), len));
        }
        // 无 seek 的回调只能有界缓存，不能任由流式输入耗尽整个地址空间。
        let cap = (crate::limits::memory_bytes() / 8) as u64;
        let mut buf = Vec::new();
        self.take(cap + 1).read_to_end(&mut buf).map_err(io_error)?;
        if buf.len() as u64 > cap {
            return Err(ENOMEM);
        }
        let len = buf.len() as u64;
        Ok((Box::new(Cursor::new(buf)), len))
    }
}
impl Read for Access {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.io().read(b)
    }
}
impl Write for Access {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.io().write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.io().flush()
    }
}
impl Seek for Access {
    fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
        self.io().seek(p)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avio_alloc_context(
    buffer: *mut u8,
    size: i32,
    write: i32,
    opaque: *mut c_void,
    read: Option<ReadFn>,
    send: Option<WriteFn>,
    seek: Option<SeekFn>,
) -> *mut Avio {
    if size < 0 || (size > 0 && buffer.is_null()) {
        return null_mut();
    }
    let p = Avio::make(Storage::Callback, write != 0);
    // SAFETY: 新建上下文由当前函数独占，buffer 至少有 size 个字节。
    unsafe {
        let s = &mut *p;
        s.buffer = buffer;
        s.buffer_size = size;
        s.ptr = buffer;
        s.ptr_max = buffer;
        if write == 0 && read.is_none() {
            s.pos = size.into();
        }
        s.end = if (write != 0 || read.is_none()) && size > 0 {
            buffer.add(size as usize)
        } else {
            buffer
        };
        s.opaque = opaque;
        s.read_packet = read;
        s.write_packet = send;
        s.seek = seek;
        s.seekable = i32::from(seek.is_some());
    }
    p
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avio_context_free(pp: *mut *mut Avio) {
    if !pp.is_null() {
        // SAFETY: 只释放本模块创建的对象，用户提供的 buffer 仍由用户管理。
        unsafe {
            let p = pp.replace(null_mut());
            if !p.is_null() {
                drop(Box::from_raw(p))
            }
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_open(pp: *mut *mut Avio, url: *const c_char, flags: i32) -> i32 {
    // SAFETY: 与 avio_open2 相同，仅省略回调与选项字典。
    unsafe { avio_open2(pp, url, flags, ptr::null(), null_mut()) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avio_open2(
    pp: *mut *mut Avio,
    url: *const c_char,
    flags: i32,
    int_cb: *const c_void,
    opts: *mut *mut c_void,
) -> i32 {
    use std::os::unix::ffi::OsStrExt;
    if pp.is_null() {
        return EINVAL;
    }
    // SAFETY: 输出槽位由调用方独占，任何失败路径均保持为空。
    unsafe { *pp = null_mut() };
    if url.is_null() || flags & 3 == 0 {
        return EINVAL;
    }
    if !int_cb.is_null() {
        // SAFETY: 首字段为中断函数指针。本地同步文件无法保证可中断，拒绝静默忽略。
        if unsafe { !int_cb.cast::<*const c_void>().read().is_null() } {
            return ENOSYS;
        }
    }
    // SAFETY: 路径以零结尾，在打开操作结束前有效。
    let name = unsafe { CStr::from_ptr(url) }.to_bytes();
    let path = Path::new(std::ffi::OsStr::from_bytes(name));
    let proto = crate::access::protocol(path);
    if !access::known(path) {
        return access::NO_PROTOCOL;
    }
    let mut lists = access::Protocols::default();
    // SAFETY: 调用方在打开期间独占字典，协议检查失败也已消费识别的选项。
    // URL 也可能借用原字典里的字符串，保留原字典至打开结束。
    let _original = unsafe {
        match lists.apply(None, opts) {
            Ok(remaining) => remaining.commit(opts),
            Err(e) => return e,
        }
    };
    if let Err(e) = lists.check(path) {
        return e;
    }
    if proto == "pipe" {
        return ENOSYS;
    }
    let write = flags & 2 != 0;
    let handle = if proto == "file" {
        let file = name.strip_prefix(b"file:").unwrap_or(name);
        let file = Path::new(std::ffi::OsStr::from_bytes(file));
        if let Ok(meta) = file.metadata()
            && !meta.is_file()
        {
            return ENOSYS;
        }
        match File::options()
            .read(flags & 1 != 0)
            .write(write)
            .create(write)
            .truncate(write)
            .open(file)
        {
            Ok(f) => Avio::make(Storage::File(f), write),
            Err(e) => return io_error(e),
        }
    } else {
        let mut handle = null_mut();
        // SAFETY: 网络入口仅在成功时交还一个由本模块创建的独占句柄。
        let ret = unsafe { extra::network(&mut handle, url, flags, opts) };
        if ret < 0 {
            return ret;
        }
        handle
    };
    // SAFETY: 成功创建的句柄在发布给调用方前由此函数独占。
    unsafe {
        (*handle).protocols = lists;
        (*handle).direct = flags & 0x8000;
        *pp = handle;
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_close(p: *mut Avio) -> i32 {
    if p.is_null() {
        return 0;
    }
    // SAFETY: 调用方归还本库分配的句柄所有权。
    let mut io = unsafe { Box::from_raw(p) };
    io.flush().map_or_else(io_error, |_| 0)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_closep(pp: *mut *mut Avio) -> i32 {
    if pp.is_null() {
        return EINVAL;
    }
    // SAFETY: 独占槽位，关闭前先清空，允许重复关闭。
    unsafe { avio_close(pp.replace(null_mut())) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_open_dyn_buf(pp: *mut *mut Avio) -> i32 {
    if pp.is_null() {
        return EINVAL;
    }
    // SAFETY: 输出参数有一个指针的可写空间。
    unsafe { *pp = Avio::make(Storage::Memory(Cursor::new(Vec::new())), true) }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_get_dyn_buf(p: *mut Avio, out: *mut *mut u8) -> i32 {
    if out.is_null() {
        return EINVAL;
    }
    // SAFETY: 借出的地址在再次写入或关闭前有效。
    unsafe {
        *out = null_mut();
        let Some(io) = p.as_mut() else {
            return 0;
        };
        if matches!(&io.storage, Storage::Memory(c) if c.get_ref().is_empty()) && io.error >= 0 {
            *out = io.buffer;
            return io.filled() as i32;
        }
        if let Err(e) = io.flush() {
            return io_error(e);
        }
        let Storage::Memory(c) = &mut io.storage else {
            return EINVAL;
        };
        if !c.get_ref().is_empty() {
            *out = c.get_mut().as_mut_ptr()
        }
        c.get_ref().len() as i32
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_close_dyn_buf(p: *mut Avio, out: *mut *mut u8) -> i32 {
    if out.is_null() {
        return EINVAL;
    }
    // SAFETY: 关闭时把所有权转给调用方，末尾额外提供解码器所需的零填充。
    unsafe {
        *out = null_mut();
        if p.is_null() {
            return 0;
        }
        let mut io = Box::from_raw(p);
        if let Err(e) = io.flush() {
            return io_error(e);
        }
        let Storage::Memory(c) = &io.storage else {
            return EINVAL;
        };
        if io.error < 0 {
            return io.error;
        }
        let v = c.get_ref();
        let dst = av_mallocz(v.len() + PADDING).cast::<u8>();
        if dst.is_null() {
            return ENOMEM;
        }
        ptr::copy_nonoverlapping(v.as_ptr(), dst, v.len());
        *out = dst;
        v.len() as i32
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_seek(p: *mut Avio, offset: i64, whence: i32) -> i64 {
    // SAFETY: 非空指针指向打开的独占上下文。
    let Some(s) = (unsafe { p.as_mut() }) else {
        return EINVAL.into();
    };
    if whence & 0x10000 != 0 {
        // 显式 AVSEEK_SIZE 要直接返回底层结果，只有 avio_size 会尝试退回 SEEK_END。
        if matches!(s.storage, Storage::Callback) {
            let Some(seek) = s.seek else {
                return ENOSYS.into();
            };
            // SAFETY: 用户注册的函数与 opaque 在上下文有效期内均有效。
            return unsafe { seek(s.opaque, offset, 0x10000) };
        }
        return s
            .size()
            .map_or_else(|e| i64::from(io_error(e)), |n| n as i64);
    }
    let at = match whence & !0x20000 {
        0 => offset,
        1 if offset == 0 => return s.tell(),
        1 => match s.tell().checked_add(offset) {
            Some(v) => v,
            None => return EINVAL.into(),
        },
        _ => return EINVAL.into(),
    };
    s.reposition(at, true)
        .map_or_else(|e| i64::from(io_error(e)), |n| n as i64)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_skip(p: *mut Avio, offset: i64) -> i64 {
    // SAFETY: 转交已打开的上下文。
    unsafe { avio_seek(p, offset, 1) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_size(p: *mut Avio) -> i64 {
    // SAFETY: 查询独占上下文，已提交的输出长度不包括仍留在缓冲区中的字节。
    let Some(s) = (unsafe { p.as_mut() }) else {
        return EINVAL.into();
    };
    if s.output_size > 0 {
        return s.output_size;
    }
    s.size()
        .map_or_else(|e| i64::from(io_error(e)), |n| n as i64)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_feof(p: *mut Avio) -> i32 {
    // SAFETY: EOF 查询允许重新尝试一次读取，例如正在增长的文件。
    let Some(s) = (unsafe { p.as_mut() }) else {
        return 0;
    };
    if s.eof != 0 {
        s.eof = 0;
        if let Err(e) = s.refill() {
            s.error = io_error(e);
            s.eof = 1;
        }
    }
    s.eof
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_flush(p: *mut Avio) {
    // SAFETY: 调用期间独占输出。
    if let Some(s) = unsafe { p.as_mut() }
        && let Err(e) = s.flush()
    {
        s.error = io_error(e)
    }
}
unsafe fn read(p: *mut Avio, b: *mut u8, n: i32, partial: bool) -> i32 {
    if p.is_null() || n < 0 || b.is_null() && n != 0 {
        return EINVAL;
    }
    if n == 0 {
        // SAFETY: 空读不访问 b，仍需报告当前的错误或 EOF 状态。
        unsafe {
            return if (*p).error < 0 {
                (*p).error
            } else if avio_feof(p) != 0 {
                EOF
            } else {
                0
            };
        }
    }
    // SAFETY: 调用者保证 b 有 n 个可写字节且不与上下文相交。
    let (s, buf) = unsafe { (&mut *p, std::slice::from_raw_parts_mut(b, n as usize)) };
    let mut got = 0;
    while got < buf.len() {
        match s.read_some(&mut buf[got..], partial) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) => {
                s.error = io_error(e);
                s.eof = 1;
                break;
            }
        }
        if partial {
            break;
        }
    }
    if got > 0 {
        got as i32
    } else if s.error < 0 {
        s.error
    } else {
        // SAFETY: p 仍为调用方独占的有效上下文，不再使用前面的可变借用。
        let end = unsafe { avio_feof(p) };
        if end != 0 { EOF } else { 0 }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_read(p: *mut Avio, b: *mut u8, n: i32) -> i32 {
    // SAFETY: 与内部读函数共享输出区约束。
    unsafe { read(p, b, n, false) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_read_partial(p: *mut Avio, b: *mut u8, n: i32) -> i32 {
    // SAFETY: 与内部读函数共享输出区约束。
    unsafe { read(p, b, n, true) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_write(p: *mut Avio, b: *const u8, n: i32) {
    // SAFETY: 调用方独占上下文且提供至少 n 个可读字节。
    unsafe {
        let Some(s) = p.as_mut() else { return };
        if n < 0 || b.is_null() && n > 0 {
            s.error = EINVAL;
            return;
        }
        if n > 0
            && s.error >= 0
            && let Err(e) = s.write_all(std::slice::from_raw_parts(b, n as usize))
        {
            s.error = io_error(e)
        }
    }
}
macro_rules! number {
    ($read:ident,$write:ident,$t:ty,$n:literal,$be:expr) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $read(p: *mut Avio) -> $t {
            let mut bytes = [0u8; size_of::<$t>()];
            let off = if $be { bytes.len() - $n } else { 0 };
            // SAFETY: 临时数组至少包含要读取的固定宽度。
            unsafe { avio_read(p, bytes.as_mut_ptr().add(off), $n) };
            if $be {
                <$t>::from_be_bytes(bytes)
            } else {
                <$t>::from_le_bytes(bytes)
            }
        }
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $write(p: *mut Avio, v: $t) {
            let bytes = if $be {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            };
            let off = if $be { bytes.len() - $n } else { 0 };
            // SAFETY: 临时数组保持有效直到同步写入完成。
            unsafe { avio_write(p, bytes.as_ptr().add(off), $n) };
        }
    };
}
number!(avio_r8, avio_w8, i32, 1, false);
number!(avio_rl16, avio_wl16, u32, 2, false);
number!(avio_rl24, avio_wl24, u32, 3, false);
number!(avio_rl32, avio_wl32, u32, 4, false);
number!(avio_rl64, avio_wl64, u64, 8, false);
number!(avio_rb16, avio_wb16, u32, 2, true);
number!(avio_rb24, avio_wb24, u32, 3, true);
number!(avio_rb32, avio_wb32, u32, 4, true);
number!(avio_rb64, avio_wb64, u64, 8, true);

impl Avio {
    pub(super) fn file(file: File) -> Box<Self> {
        // SAFETY: make 返回 Box::into_raw 的新对象，此处立即恢复所有权。
        unsafe { Box::from_raw(Self::make(Storage::File(file), false)) }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avio_put_str(s: *mut Avio, text: *const c_char) -> i32 {
    // SAFETY: 有效 C 字符串包含结尾零，空指针对应单个零字节。
    let bytes = if text.is_null() {
        &[0][..]
    } else {
        // SAFETY: 非空指针指向以零结尾的文本。
        unsafe { CStr::from_ptr(text) }.to_bytes_with_nul()
    };
    let Ok(n) = i32::try_from(bytes.len()) else {
        return EINVAL;
    };
    // SAFETY: 字符串在写入完成前保持可读。
    unsafe { avio_write(s, bytes.as_ptr(), n) };
    n
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_get_str(s: *mut Avio, max: i32, out: *mut c_char, size: i32) -> i32 {
    if s.is_null() || max < 0 || out.is_null() || size <= 0 {
        return EINVAL;
    }
    let mut read = 0;
    // SAFETY: 上层提供 size 字节的目标区，最多写 size-1 个内容字节和结尾零。
    unsafe {
        while read < max {
            let b = avio_r8(s);
            read += 1;
            if b == 0 {
                *out.add((read - 1).min(size - 1) as usize) = 0;
                return read;
            }
            if read < size {
                *out.add(read as usize - 1) = b as c_char
            }
        }
        *out.add(read.min(size - 1) as usize) = 0;
    }
    read
}

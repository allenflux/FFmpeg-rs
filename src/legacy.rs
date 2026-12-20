//! Unix 文件描述符和共享映射沿用系统 ABI，媒体算法及文件名处理均在 Rust 内完成。
mod dsp;
pub(crate) mod fonts;
mod lzo;
mod tree;
#[cfg(unix)]
mod files {
    use crate::avutil::{av_free, av_malloc};
    use rustix::{
        fs::{Mode, OFlags, fstat, ftruncate, open},
        mm::{MapFlags, ProtFlags, mmap, munmap},
    };
    use std::{
        ffi::{CStr, c_char, c_void},
        os::fd::{AsRawFd, BorrowedFd, IntoRawFd},
        ptr::{self, null_mut},
    };
    #[unsafe(no_mangle)]
    unsafe extern "C" fn av_file_map_shared(fd: i32, size: usize, out: *mut *mut c_void) -> i32 {
        if out.is_null() {
            return -22;
        }
        // SAFETY: 返回地址前由调用者保持 fd 打开。共享映射的同步责任与原接口一致。
        unsafe {
            *out = null_mut();
            if size == 0 || size > isize::MAX as usize {
                return -22;
            }
            if fd < 0 {
                return -9;
            }
            if size > crate::limits::memory_bytes() {
                return -12;
            }
            let file = BorrowedFd::borrow_raw(fd);
            let stat = match fstat(file) {
                Ok(s) => s,
                Err(e) => return -e.raw_os_error(),
            };
            if stat.st_size < size as i64
                && let Err(e) = ftruncate(file, size as u64)
            {
                return -e.raw_os_error();
            }
            match mmap(
                null_mut(),
                size,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                file,
                0,
            ) {
                Ok(p) => {
                    *out = p;
                    0
                }
                Err(e) => -e.raw_os_error(),
            }
        }
    }
    #[unsafe(no_mangle)]
    unsafe extern "C" fn av_file_unmap_shared(p: *mut c_void, size: usize) {
        // SAFETY: 调用方保证范围来自上面的共享映射且没有其他访问者。
        unsafe {
            if !p.is_null() && size != 0 {
                let _ = munmap(p, size);
            }
        }
    }
    #[unsafe(no_mangle)]
    unsafe extern "C" fn avpriv_open(path: *const c_char, flags: i32, mut args: ...) -> i32 {
        if path.is_null() {
            errno::set_errno(errno::Errno(22));
            return -1;
        }
        let flags = OFlags::from_bits_retain(flags as _) | OFlags::CLOEXEC;
        // SAFETY: 仅在 O_CREAT 时由调用方传入第三个 mode 参数。
        unsafe {
            let mode = if flags.contains(OFlags::CREATE) {
                Mode::from_bits_truncate(args.next_arg::<u32>() as _)
            } else {
                Mode::empty()
            };
            match open(CStr::from_ptr(path), flags, mode) {
                Ok(fd) => fd.into_raw_fd(),
                Err(e) => {
                    errno::set_errno(errno::Errno(e.raw_os_error()));
                    -1
                }
            }
        }
    }
    // FILE 是宿主运行时的不透明类型，只由宿主的 fdopen 创建，所有权交给上层 fclose。
    unsafe extern "C" {
        fn fdopen(fd: i32, mode: *const c_char) -> *mut c_void;
    }
    #[unsafe(no_mangle)]
    unsafe extern "C" fn avpriv_fopen_utf8(
        path: *const c_char,
        mode: *const c_char,
    ) -> *mut c_void {
        if path.is_null() || mode.is_null() {
            return null_mut();
        }
        // SAFETY: 两个 C 字符串在调用内有效，成功时才移交文件描述符。
        unsafe {
            let m = CStr::from_ptr(mode).to_bytes();
            let Some((&first, tail)) = m.split_first() else {
                errno::set_errno(errno::Errno(22));
                return null_mut();
            };
            if !matches!(first, b'r' | b'w' | b'a')
                || tail.iter().any(|c| !matches!(c, b'+' | b'b'))
            {
                errno::set_errno(errno::Errno(22));
                return null_mut();
            }
            let mut flags = if tail.contains(&b'+') {
                OFlags::RDWR
            } else if first == b'r' {
                OFlags::RDONLY
            } else {
                OFlags::WRONLY
            };
            if first != b'r' {
                flags |= OFlags::CREATE
                    | if first == b'w' {
                        OFlags::TRUNC
                    } else {
                        OFlags::APPEND
                    }
            }
            let fd = match open(
                CStr::from_ptr(path),
                flags | OFlags::CLOEXEC,
                Mode::from_bits_truncate(0o666),
            ) {
                Ok(fd) => fd,
                Err(e) => {
                    errno::set_errno(errno::Errno(e.raw_os_error()));
                    return null_mut();
                }
            };
            let p = fdopen(fd.as_raw_fd(), mode);
            if !p.is_null() {
                let _ = fd.into_raw_fd();
            }
            p
        }
    }
    #[unsafe(no_mangle)]
    unsafe extern "C" fn avpriv_tempfile(
        prefix: *const c_char,
        out: *mut *mut c_char,
        _offset: i32,
        _ctx: *mut c_void,
    ) -> i32 {
        if prefix.is_null() || out.is_null() {
            return -22;
        }
        // SAFETY: 文件名由 av_malloc 分配，成功后交给上层，失败时不留下句柄或路径。
        unsafe {
            *out = null_mut();
            let name = CStr::from_ptr(prefix).to_bytes();
            if name.len() > 249 || name.contains(&b'/') {
                return -22;
            }
            let n = name.len() + 12;
            let p = av_malloc(n).cast::<u8>();
            if p.is_null() {
                return -12;
            }
            ptr::copy_nonoverlapping(b"/tmp/".as_ptr(), p, 5);
            ptr::copy_nonoverlapping(name.as_ptr(), p.add(5), name.len());
            *p.add(n - 1) = 0;
            let mut error = -17;
            for _ in 0..32 {
                let mut suffix = [0; 6];
                if getrandom::fill(&mut suffix).is_err() {
                    error = -5;
                    break;
                }
                for (i, x) in suffix.into_iter().enumerate() {
                    *p.add(5 + name.len() + i) =
                        b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
                            [x as usize % 62]
                }
                match open(
                    CStr::from_ptr(p.cast()),
                    OFlags::CLOEXEC | OFlags::RDWR | OFlags::CREATE | OFlags::EXCL,
                    Mode::from_bits_truncate(0o600),
                ) {
                    Ok(fd) => {
                        *out = p.cast();
                        return fd.into_raw_fd();
                    }
                    Err(e) => {
                        error = -e.raw_os_error();
                        if error != -17 {
                            break;
                        }
                    }
                }
            }
            av_free(p.cast());
            error
        }
    }
}

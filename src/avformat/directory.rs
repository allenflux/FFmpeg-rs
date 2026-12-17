//! 本地文件映射与逐项目录读取。映射采用由本库分配的快照，文件被截断后不会触发总线错误。
use super::*;
use std::os::unix::{
    ffi::OsStrExt,
    fs::{FileTypeExt, MetadataExt},
};
use std::{ffi::OsStr, fs};
fn local(name: &CStr) -> &Path {
    let bytes = name.to_bytes();
    Path::new(OsStr::from_bytes(
        bytes.strip_prefix(b"file:").unwrap_or(bytes),
    ))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_file_map(
    name: *const c_char,
    out: *mut *mut u8,
    size: *mut usize,
    _offset: i32,
    _log: *mut c_void,
) -> i32 {
    if out.is_null() || size.is_null() || name.is_null() {
        return EINVAL;
    }
    // SAFETY: 两个槽位可写，名称在本次调用期间保持有效。
    let path = unsafe {
        *out = null_mut();
        *size = 0;
        local(CStr::from_ptr(name))
    };
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(e) => return io_error(e),
    };
    let len = match f.metadata() {
        Ok(m) if m.is_file() => m.len(),
        Ok(_) => return EINVAL,
        Err(e) => return io_error(e),
    };
    if len == 0 {
        return 0;
    }
    if len > crate::limits::memory_bytes() as u64 / 4 {
        return ENOMEM;
    }
    let n = len as usize;
    let data = av_mallocz(n).cast::<u8>();
    if data.is_null() {
        return ENOMEM;
    }
    // SAFETY: 成功时 data 独占 n 字节；失败不转移所有权。
    unsafe {
        if let Err(e) = f.read_exact(std::slice::from_raw_parts_mut(data, n)) {
            av_free(data.cast());
            return io_error(e);
        }
        *out = data;
        *size = n;
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_file_unmap(data: *mut u8, _size: usize) {
    // SAFETY: 必须与本库 av_file_map 返回的指针对应，且只释放一次。
    unsafe { av_free(data.cast()) }
}

#[repr(C)]
struct Entry {
    name: *mut c_char,
    kind: i32,
    utf8: i32,
    size: i64,
    modified: i64,
    accessed: i64,
    changed: i64,
    uid: i64,
    gid: i64,
    mode: i64,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Interrupt {
    callback: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    opaque: *mut c_void,
}
struct Directory {
    iter: fs::ReadDir,
    interrupt: Option<Interrupt>,
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_open_dir2(
    out: *mut *mut Directory,
    url: *const c_char,
    cb: *const Interrupt,
    _opts: *mut *mut c_void,
) -> i32 {
    if out.is_null() || url.is_null() {
        return EINVAL;
    }
    // SAFETY: 复制外部的中断回调，不借用调用方的结构体。
    unsafe {
        *out = null_mut();
        match fs::read_dir(local(CStr::from_ptr(url))) {
            Ok(iter) => {
                *out = Box::into_raw(Box::new(Directory {
                    iter,
                    interrupt: cb.as_ref().copied(),
                }));
                0
            }
            Err(e) => io_error(e),
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_open_dir(
    out: *mut *mut Directory,
    url: *const c_char,
    opts: *mut *mut c_void,
) -> i32 {
    // SAFETY: 与 avio_open_dir2 共用输出槽位与路径契约。
    unsafe { avio_open_dir2(out, url, ptr::null(), opts) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_read_dir(p: *mut Directory, out: *mut *mut Entry) -> i32 {
    if p.is_null() || out.is_null() {
        return EINVAL;
    }
    // SAFETY: 目录是未关闭的独占句柄，回调及其参数在目录关闭前有效。
    let dir = unsafe {
        *out = null_mut();
        &mut *p
    };
    if let Some(Interrupt {
        callback: Some(cb),
        opaque,
    }) = dir.interrupt
    {
        // SAFETY: 按调用方约定同步调用一次中断检测。
        if unsafe { cb(opaque) } != 0 {
            return -i32::from_le_bytes(*b"EXIT");
        }
    }
    let entry = match dir.iter.next() {
        None => return 0,
        Some(Err(e)) => return io_error(e),
        Some(Ok(e)) => e,
    };
    let m = match entry.metadata() {
        Ok(m) => m,
        Err(e) => return io_error(e),
    };
    let ty = m.file_type();
    let kind = if ty.is_file() {
        7
    } else if ty.is_dir() {
        3
    } else if ty.is_symlink() {
        5
    } else if ty.is_block_device() {
        1
    } else if ty.is_char_device() {
        2
    } else if ty.is_fifo() {
        4
    } else if ty.is_socket() {
        6
    } else {
        0
    };
    let micros = |sec: i64, ns: i64| sec.saturating_mul(1_000_000).saturating_add(ns / 1000);
    let Ok(name) = CString::new(entry.file_name().as_bytes()) else {
        return EINVAL;
    };
    let item = Entry {
        name: name.into_raw(),
        kind,
        utf8: 0,
        size: m.size() as i64,
        modified: micros(m.mtime(), m.mtime_nsec()),
        accessed: micros(m.atime(), m.atime_nsec()),
        changed: micros(m.ctime(), m.ctime_nsec()),
        uid: m.uid().into(),
        gid: m.gid().into(),
        mode: (m.mode() & 0o7777).into(),
    };
    // SAFETY: 目录项单独分配，调用者在目录关闭后仍可读取。
    unsafe { *out = Box::into_raw(Box::new(item)) };
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_free_directory_entry(slot: *mut *mut Entry) {
    // SAFETY: 目录项和名称均来自 avio_read_dir，替换后不再保留原指针。
    unsafe {
        if let Some(slot) = slot.as_mut()
            && !slot.is_null()
        {
            let entry = Box::from_raw(std::mem::replace(slot, null_mut()));
            drop(CString::from_raw(entry.name));
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avio_close_dir(slot: *mut *mut Directory) -> i32 {
    // SAFETY: 仅接收本模块打开的目录句柄，置空后重复关闭也不会二次释放。
    unsafe {
        if let Some(slot) = slot.as_mut()
            && !slot.is_null()
        {
            drop(Box::from_raw(std::mem::replace(slot, null_mut())));
        }
    }
    0
}

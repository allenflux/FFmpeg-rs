//! AVBPrint 的固定 1024 字节 ABI。保留未截断的逻辑长度，允许上层先计数再分配。
use crate::{
    avutil::{av_free, av_malloc, av_memdup, av_realloc},
    utility::log::text,
};
use std::{
    ffi::{CStr, VaList, c_char},
    ptr::{self, null_mut},
};
#[repr(C)]
pub(crate) struct Print {
    pub(crate) data: *mut u8,
    pub(crate) len: u32,
    pub(crate) size: u32,
    max: u32,
    inline: [u8; 1004],
}
const _: () = assert!(size_of::<Print>() == 1024);
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_bprint_init(p: *mut Print, initial: u32, max: u32) {
    if p.is_null() {
        return;
    }
    let max = if max == 1 { 1004 } else { max };
    // SAFETY: 调用者提供完整可写的 AVBPrint，内联区地址在终结前保持固定。
    unsafe {
        p.write(Print {
            data: ptr::addr_of_mut!((*p).inline).cast(),
            len: 0,
            size: max.min(1004),
            max,
            inline: [0; 1004],
        });
        if initial > (*p).size {
            reserve(p, initial - 1);
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bprint_init_for_buffer(p: *mut Print, data: *mut u8, size: u32) {
    // SAFETY: 调用者保证外部缓冲区的生命周期，标志只在未使用的内联区内写入。
    unsafe {
        av_bprint_init(p, 0, 0);
        if !p.is_null() && !data.is_null() && size > 0 {
            (*p).data = data;
            (*p).size = size;
            (*p).max = size;
            (*p).inline[0] = 1;
            *data = 0;
        }
    }
}
unsafe fn reserve(p: *mut Print, n: u32) -> u32 {
    // SAFETY: 仅增长未截断的自有缓冲区，保留旧指针直到扩容成功。
    unsafe {
        if (*p).data.is_null() {
            return 0;
        }
        let len = (*p).len;
        let size = (*p).size;
        let max = (*p).max;
        let room = size.saturating_sub(len);
        if room > 0 && n >= room && size < max {
            let cap = size
                .saturating_mul(2)
                .max(len.saturating_add(n).saturating_add(1))
                .min(max);
            let old = (*p).data;
            let local = old == ptr::addr_of_mut!((*p).inline).cast();
            let new = if local {
                av_malloc(cap as usize)
            } else {
                av_realloc(old.cast(), cap as usize)
            }
            .cast::<u8>();
            if !new.is_null() {
                if local {
                    ptr::copy_nonoverlapping(old, new, len as usize + 1);
                    (*p).inline[0] = 0;
                }
                (*p).data = new;
                (*p).size = cap;
            }
        }
        (*p).size.saturating_sub(len)
    }
}
unsafe fn extend(p: *mut Print, n: u32, write: impl FnOnce(*mut u8, usize)) {
    if p.is_null() {
        return;
    }
    // SAFETY: 实际写入量受剩余空间限制，最后一个字节留给结束符。
    unsafe {
        let room = reserve(p, n);
        if room > 0 {
            let dst = (*p).data.add((*p).len as usize);
            let amount = n.min(room - 1) as usize;
            write(dst, amount);
            *dst.add(amount) = 0;
        }
        (*p).len = (*p).len.saturating_add(n).min(u32::MAX - 5);
    }
}
pub(crate) unsafe fn append(p: *mut Print, data: &[u8]) {
    // SAFETY: 源切片在调用期间有效，目标由 extend 检查长度。
    unsafe {
        extend(p, data.len().min(u32::MAX as usize) as u32, |dst, n| {
            ptr::copy(data.as_ptr(), dst, n)
        })
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bprint_append_data(p: *mut Print, src: *const u8, n: u32) {
    if p.is_null() || src.is_null() {
        return;
    }
    // SAFETY: 外部源由调用方保证可读。追加自身内容时只能保留相对位置，
    // 因为扩容可能移动原缓冲区。重叠区按 memmove 语义复制。
    unsafe {
        let offset = src
            .addr()
            .checked_sub((*p).data.addr())
            .filter(|&i| i < (*p).size as usize);
        if offset.is_some_and(|i| n as usize > (*p).size as usize - i) {
            return;
        }
        extend(p, n, |dst, m| {
            let source = offset.map_or(src, |i| (*p).data.add(i));
            ptr::copy(source, dst, m);
        })
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bprint_chars(p: *mut Print, c: c_char, n: u32) {
    // SAFETY: extend 检查目标空间。
    unsafe { extend(p, n, |dst, m| ptr::write_bytes(dst, c as u8, m)) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_vbprintf(p: *mut Print, fmt: *const c_char, args: VaList<'_>) {
    if p.is_null() {
        return;
    }
    // SAFETY: 实参由调用者按格式串提供，先完整消费参数，防止扩容后引用旧字符串。
    unsafe {
        let before = (*p).len;
        let cap = (*p).max.saturating_sub(before).saturating_sub(1) as usize;
        let (data, logical) = text(fmt, args, cap);
        if logical == 0 || logical > i32::MAX as usize {
            return;
        }
        append(p, &data);
        (*p).len = before.saturating_add(logical as u32).min(u32::MAX - 5);
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bprintf(p: *mut Print, fmt: *const c_char, args: ...) {
    // SAFETY: 直接转发当前栈帧的参数表。
    unsafe { av_vbprintf(p, fmt, args) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bprint_clear(p: *mut Print) {
    // SAFETY: 已初始化的对象总有可写的首字节。
    unsafe {
        if !p.is_null() && (*p).len != 0 && !(*p).data.is_null() {
            (*p).len = 0;
            *(*p).data = 0;
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bprint_get_buffer(
    p: *mut Print,
    n: u32,
    out: *mut *mut u8,
    actual: *mut u32,
) {
    if p.is_null() || out.is_null() || actual.is_null() {
        return;
    }
    // SAFETY: 扩容后才导出指针，截断时没有可写空间。
    unsafe {
        let mut room = (*p).size.saturating_sub((*p).len);
        if n > room {
            room = reserve(p, n);
        }
        *actual = room;
        *out = if room == 0 {
            null_mut()
        } else {
            (*p).data.add((*p).len as usize)
        };
    }
}
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_bprint_finalize(p: *mut Print, out: *mut *mut c_char) -> i32 {
    if p.is_null() {
        return -22;
    }
    // SAFETY: 堆分配的内存只移交一次，内联和调用者提供的存储始终复制。
    unsafe {
        if (*p).data.is_null() {
            if !out.is_null() {
                *out = null_mut();
            }
            return -22;
        }
        let real = (*p).len.saturating_add(1).min((*p).size);
        (*p).size = real;
        let data = (*p).data;
        if data != ptr::addr_of_mut!((*p).inline).cast() && (*p).inline[0] == 0 {
            (*p).data = null_mut();
            if out.is_null() {
                av_free(data.cast());
            } else {
                let s = av_realloc(data.cast(), real as usize);
                *out = if s.is_null() { data.cast() } else { s.cast() };
            }
        } else if !out.is_null() {
            *out = av_memdup(data.cast(), real as usize).cast();
            if (*out).is_null() {
                return -12;
            }
        }
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bprint_escape(
    p: *mut Print,
    src: *const c_char,
    special: *const c_char,
    mode: i32,
    flags: i32,
) {
    if p.is_null() || src.is_null() {
        return;
    }
    // SAFETY: 两个字符串由上层提供，以零结尾。指向目标缓冲区的字符串需要先
    // 复制，防止扩容后访问已释放的旧指针，也避免把本次追加的内容再次转义。
    unsafe {
        let old = (*p).data;
        let len = (*p).size.min((*p).len.saturating_add(1)) as usize;
        let offset = |s: *const c_char| s.addr().checked_sub(old.addr()).filter(|&i| i < len);
        let (a, b) = (offset(src), offset(special));
        if a.is_some() || b.is_some() {
            let owned = av_memdup(old.cast(), len).cast::<c_char>();
            if owned.is_null() {
                (*p).len = (*p).size.max((*p).len);
                return;
            }
            let source = a.map_or(src, |i| owned.add(i));
            let chars = b.map_or(special, |i| owned.add(i));
            av_bprint_escape(p, source, chars, mode, flags);
            av_free(owned.cast());
            return;
        }
        let input = CStr::from_ptr(src).to_bytes();
        let specials = if special.is_null() {
            &[][..]
        } else {
            CStr::from_ptr(special).to_bytes()
        };
        if mode == 2 {
            append(p, b"'")
        }
        for (i, &b) in input.iter().enumerate() {
            let one = [b];
            let part: &[u8] = match (mode, b) {
                (2, b'\'') => b"'\\''",
                (2, _) => &one,
                (3, b'&') => b"&amp;",
                (3, b'<') => b"&lt;",
                (3, b'>') => b"&gt;",
                (3, b'\'') if flags & 4 != 0 => b"&apos;",
                (3, b'"') if flags & 8 != 0 => b"&quot;",
                (3, _) => &one,
                (4, b'"') => b"\\\"",
                (4, b'\\') => b"\\\\",
                (4, 8) => b"\\b",
                (4, 12) => b"\\f",
                (4, b'\n') => b"\\n",
                (4, b'\r') => b"\\r",
                (4, b'\t') => b"\\t",
                (4, 0..32) => {
                    append(p, format!("\\u{b:04x}").as_bytes());
                    continue;
                }
                (4, _) => &one,
                _ => {
                    if specials.contains(&b)
                        || flags & 2 == 0
                            && (b"'\\".contains(&b)
                                || b" \t\r\n".contains(&b)
                                    && (flags & 1 != 0 || i == 0 || i + 1 == input.len()))
                    {
                        append(p, b"\\");
                    }
                    &one
                }
            };
            append(p, part)
        }
        if mode == 2 {
            append(p, b"'")
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_escape(
    out: *mut *mut c_char,
    src: *const c_char,
    special: *const c_char,
    mode: i32,
    flags: i32,
) -> i32 {
    if out.is_null() || src.is_null() {
        return -22;
    }
    let mut p = std::mem::MaybeUninit::uninit();
    let p = p.as_mut_ptr();
    // SAFETY: 对象在栈上就地初始化，离开前释放或转交底层字符串。
    unsafe {
        av_bprint_init(p, 1, i32::MAX as u32);
        av_bprint_escape(p, src, special, mode, flags);
        if (*p).len >= (*p).size || (*p).len > i32::MAX as u32 {
            av_bprint_finalize(p, null_mut());
            return -12;
        }
        let rc = av_bprint_finalize(p, out);
        if rc < 0 { rc } else { (*p).len as i32 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::avutil::{av_max_alloc, isolated};
    use std::mem::MaybeUninit;

    #[test]
    fn external_finalize_copies_and_never_releases_stack() {
        isolated(|| {
            let mut local = MaybeUninit::<Print>::uninit();
            let p = local.as_mut_ptr();
            let mut bytes = [0x5au8; 8];
            let mut result = null_mut();
            // SAFETY: 传入独立的栈存储和有效的可写范围。结果单独分配并仅释放一次。
            unsafe {
                av_bprint_init_for_buffer(p, bytes.as_mut_ptr().add(1), 6);
                append(p, b"abcdefgh");
                assert_eq!((*p).len, 8);
                assert_eq!(av_bprint_finalize(p, &mut result), 0);
                assert_ne!(result.cast(), bytes.as_mut_ptr().add(1));
                assert_eq!(CStr::from_ptr(result), c"abcde");
                av_free(result.cast());
                assert_eq!(&bytes, b"Zabcde\0Z");
                av_bprint_init_for_buffer(p, bytes.as_mut_ptr(), 8);
                assert_eq!(av_bprint_finalize(p, null_mut()), 0);
            }
        });
    }

    #[test]
    fn append_and_escape_own_storage_across_reallocation() {
        isolated(|| {
            let mut local = MaybeUninit::<Print>::uninit();
            let p = local.as_mut_ptr();
            // SAFETY: 输入指向已初始化的同一个缓冲区。调用后重新读取地址，禁止继续用旧指针。
            unsafe {
                av_bprint_init(p, 0, u32::MAX);
                av_bprint_chars(p, b'&' as c_char, 1003);
                av_bprint_append_data(p, (*p).data, 1003);
                av_bprint_append_data(p, (*p).data.add(1), 2005);
                assert_eq!((*p).len, 4011);
                av_bprint_escape(p, (*p).data.cast(), ptr::null(), 3, 0);
                let data = CStr::from_ptr((*p).data.cast()).to_bytes();
                assert_eq!(data.len(), 4011 * 6);
                assert!(
                    data[4011..]
                        .as_chunks::<5>()
                        .0
                        .iter()
                        .all(|s| s == b"&amp;")
                );
                assert_eq!(av_bprint_finalize(p, null_mut()), 0);
                av_bprint_clear(p);
            }
        });
    }

    #[test]
    fn truncated_growth_keeps_bytes_and_can_be_cleared() {
        isolated(|| {
            let mut local = MaybeUninit::<Print>::uninit();
            let p = local.as_mut_ptr();
            // SAFETY: 限制测试在隔离环境中执行，扩容失败时原来的内联存储始终有效。
            unsafe {
                av_bprint_init(p, 0, u32::MAX);
                av_max_alloc(512);
                av_bprint_chars(p, b'x' as c_char, 5000);
                assert_eq!((*p).len, 5000);
                assert_eq!(CStr::from_ptr((*p).data.cast()).to_bytes().len(), 1003);
                av_bprint_clear(p);
                append(p, b"ok");
                assert_eq!(CStr::from_ptr((*p).data.cast()), c"ok");
                assert_eq!(av_bprint_finalize(p, null_mut()), 0);
            }
        });
    }
}

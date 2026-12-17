// SPDX-License-Identifier: LGPL-2.1-or-later
// 原实现 libavutil/dict.c，Copyright (c) 2009 Michael Niedermayer
//! AVDictionary 的 C 接口。字符串按字节处理，保留非 UTF-8 元数据。
//! 同一字典的修改与释放必须由调用方串行化。修改之后需要重新获取条目指针。

use crate::avutil::{av_calloc, av_free, av_mallocz, av_realloc, av_realloc_array, av_strdup};
use crate::strings::token;
use std::ffi::{CStr, c_char, c_int};
use std::ptr::{self, null, null_mut};

const MATCH_CASE: c_int = 1;
const IGNORE_SUFFIX: c_int = 2;
const TAKE_KEY: c_int = 4;
const TAKE_VALUE: c_int = 8;
const DONT_OVERWRITE: c_int = 16;
const APPEND: c_int = 32;
const MULTIKEY: c_int = 64;
const DEDUP: c_int = 128;
const ENOMEM: c_int = -12;
const EINVAL: c_int = -22;
const SPACE: &[u8] = b" \n\t\r";

#[repr(C)]
pub(crate) struct Entry {
    pub key: *mut c_char,
    pub value: *mut c_char,
}

impl Drop for Entry {
    fn drop(&mut self) {
        // SAFETY: 条目独占两个字符串，包括失败时已接管的部分，空指针允许释放。
        unsafe {
            av_free(self.key.cast());
            av_free(self.value.cast());
        }
    }
}

#[repr(C)]
pub(crate) struct Dict {
    count: c_int,
    entries: *mut Entry,
    duplicates: c_int,
}

impl Dict {
    fn entries(&self) -> &[Entry] {
        if self.count == 0 {
            return &[];
        }
        // SAFETY: 只有已完整写入的条目才计数，借用期间数组不会扩容。
        unsafe { std::slice::from_raw_parts(self.entries, self.count as usize) }
    }

    fn position_after(&self, prev: *const Entry) -> Option<usize> {
        if prev.is_null() {
            return Some(0);
        }
        // 先检查地址范围，不解引用调用方传回的旧指针。
        let delta = prev.addr().checked_sub(self.entries.addr())?;
        let index = delta / size_of::<Entry>();
        (delta.is_multiple_of(size_of::<Entry>()) && index < self.count as usize)
            .then_some(index + 1)
    }
}

fn matches(entry: &Entry, key: &[u8], flags: c_int) -> bool {
    // SAFETY: 字典内所有已提交的键都由条目持有并以零结尾。
    let candidate = unsafe { CStr::from_ptr(entry.key) }.to_bytes();
    if flags & IGNORE_SUFFIX == 0 && candidate.len() != key.len() {
        return false;
    }
    candidate.get(..key.len()).is_some_and(|prefix| {
        if flags & MATCH_CASE != 0 {
            prefix == key
        } else {
            prefix.eq_ignore_ascii_case(key)
        }
    })
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_dict_count(m: *const Dict) -> c_int {
    // SAFETY: m 为空或指向调用期间仍然有效的字典。
    unsafe { m.as_ref() }.map_or(0, |d| d.count)
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_dict_iterate(
    m: *const Dict,
    prev: *const Entry,
) -> *const Entry {
    // SAFETY: 调用方在本次迭代期间不修改或释放字典。
    let Some(dict) = (unsafe { m.as_ref() }) else {
        return null();
    };
    dict.position_after(prev)
        .and_then(|i| dict.entries().get(i))
        .map_or(null(), ptr::from_ref)
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_dict_get(
    m: *const Dict,
    key: *const c_char,
    prev: *const Entry,
    flags: c_int,
) -> *mut Entry {
    // SAFETY: 调用方提供的字典为空或有效，键为空或以零结尾。
    let Some(dict) = (unsafe { m.as_ref() }) else {
        return null_mut();
    };
    let Some(start) = dict.position_after(prev) else {
        return null_mut();
    };
    if key.is_null() {
        return null_mut();
    }
    // SAFETY: 已检查空指针，键在本次查找期间有效。
    let key = unsafe { CStr::from_ptr(key) }.to_bytes();
    dict.entries()[start..]
        .iter()
        .find(|e| matches(e, key, flags))
        .map_or(null_mut(), |e| ptr::from_ref(e).cast_mut())
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_dict_free(pm: *mut *mut Dict) {
    // SAFETY: 独占指针变量，先置空，随后逐项销毁并释放两层数组。
    unsafe {
        if pm.is_null() || (*pm).is_null() {
            return;
        }
        let dict = pm.replace(null_mut());
        let entries = (*dict).entries;
        for i in 0..(*dict).count as usize {
            ptr::drop_in_place(entries.add(i));
        }
        av_free(entries.cast());
        av_free(dict.cast());
    }
}

// 把旧值和新增内容拼在一起。扩容失败时旧条目保持不变。
fn join_value(old: &mut Entry, new: &mut Entry) -> Result<(), c_int> {
    // SAFETY: 两个条目分别拥有独立的非空值。成功时旧指针失效，及时清空避免重复释放。
    unsafe {
        let prefix = CStr::from_ptr(old.value).to_bytes().len();
        let suffix = CStr::from_ptr(new.value).to_bytes_with_nul();
        let size = prefix.checked_add(suffix.len()).ok_or(ENOMEM)?;
        let merged = av_realloc(old.value.cast(), size).cast::<u8>();
        if merged.is_null() {
            return Err(ENOMEM);
        }
        old.value = null_mut();
        ptr::copy_nonoverlapping(suffix.as_ptr(), merged.add(prefix), suffix.len());
        av_free(new.value.cast());
        new.value = merged.cast();
    }
    Ok(())
}

fn update(dict: &mut Dict, mut item: Entry, flags: c_int) -> Result<(), c_int> {
    // SAFETY: 插入前已检查键，值可为空以表示删除。
    let key = unsafe { CStr::from_ptr(item.key) }.to_bytes();
    let found = if flags & MULTIKEY == 0 {
        dict.entries().iter().position(|e| matches(e, key, flags))
    } else {
        if flags & DEDUP != 0 && !item.value.is_null() {
            // 去重时严格区分值的大小写。
            let duplicate = dict.entries().iter().any(|e| {
                // SAFETY: 已提交的条目拥有有效值，待插入的值也已经检查。
                matches(e, key, flags)
                    && unsafe { CStr::from_ptr(e.value) == CStr::from_ptr(item.value) }
            });
            if duplicate {
                return Ok(());
            }
        }
        None
    };

    if let Some(index) = found {
        if flags & DONT_OVERWRITE != 0 {
            return Ok(());
        }
        // SAFETY: 命中的位置和末尾条目都属于有效区，互换后只释放移出的条目。
        unsafe {
            let matched = dict.entries.add(index);
            if flags & APPEND != 0 && !item.value.is_null() {
                join_value(&mut *matched, &mut item)?;
            }
            dict.count -= 1;
            let last = dict.entries.add(dict.count as usize);
            ptr::swap(matched, last);
            ptr::drop_in_place(last);
        }
    } else if !item.value.is_null() {
        let count = dict.count.checked_add(1).ok_or(ENOMEM)?;
        // SAFETY: 数组由本项目分配器维护，扩容失败时不改变指针或已提交条目。
        let base =
            unsafe { av_realloc_array(dict.entries.cast(), count as usize, size_of::<Entry>()) };
        if base.is_null() {
            return Err(ENOMEM);
        }
        dict.entries = base.cast();
    }

    if !item.value.is_null() {
        // SAFETY: 末尾槽位由扩容或移除旧项得到，尚未初始化，写入时移交所有权。
        unsafe { dict.entries.add(dict.count as usize).write(item) };
        dict.count += 1;
        if flags & (MATCH_CASE | IGNORE_SUFFIX | MULTIKEY) != 0 {
            dict.duplicates = 1;
        }
    }
    Ok(())
}

/// TAKE_KEY / TAKE_VALUE 表示接管用 av_malloc 系列分配的独立字符串，出错时也释放。
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_dict_set(
    pm: *mut *mut Dict,
    key: *const c_char,
    value: *const c_char,
    flags: c_int,
) -> c_int {
    // SAFETY: 未移交的指针只在复制期间借用。先完成复制，以允许从同一字典取值后更新。
    let item = unsafe {
        Entry {
            key: if flags & TAKE_KEY != 0 {
                key.cast_mut()
            } else {
                av_strdup(key)
            },
            value: if flags & TAKE_VALUE != 0 && (key != value || flags & TAKE_KEY == 0) {
                value.cast_mut()
            } else {
                av_strdup(value)
            },
        }
    };
    if pm.is_null() || key.is_null() {
        return EINVAL;
    }
    if item.key.is_null() || (!value.is_null() && item.value.is_null()) {
        return ENOMEM;
    }
    // SAFETY: pm 是调用方独占的指针变量。全零字典表示空数组，最后一项删除时销毁。
    unsafe {
        if (*pm).is_null() {
            *pm = av_mallocz(size_of::<Dict>()).cast();
            if (*pm).is_null() {
                return ENOMEM;
            }
        }
        let result = update(&mut **pm, item, flags);
        if (**pm).count == 0 {
            av_dict_free(pm);
        }
        result.err().unwrap_or(0)
    }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_dict_set_int(
    pm: *mut *mut Dict,
    key: *const c_char,
    value: i64,
    flags: c_int,
) -> c_int {
    // i64 最多 19 位数字、一个符号和一个结束零字节。
    let mut buf = [0u8; 21];
    let mut i = buf.len() - 1;
    let mut magnitude = value.unsigned_abs();
    loop {
        i -= 1;
        buf[i] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if value < 0 {
        i -= 1;
        buf[i] = b'-';
    }
    // SAFETY: 临时值在栈上，必须强制复制，键的所有权仍由 flags 决定。
    unsafe { av_dict_set(pm, key, buf[i..].as_ptr().cast(), flags & !TAKE_VALUE) }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_dict_copy(
    dst: *mut *mut Dict,
    src: *const Dict,
    flags: c_int,
) -> c_int {
    if dst.is_null() {
        return EINVAL;
    }
    // SAFETY: 源字典在复制期间有效，目的变量独占。自复制不能在遍历中重分配源数组。
    let Some(src) = (unsafe { src.as_ref() }) else {
        return 0;
    };
    // SAFETY: dst 非空且指向已初始化的字典指针变量。
    let base = unsafe { dst.read() };
    if ptr::eq(base, src) {
        return 0;
    }
    // 无重复键且目标为空时按原实现一次分配，避免每插一项就扫描整个数组。
    if base.is_null() && src.duplicates == 0 && flags & IGNORE_SUFFIX == 0 {
        let mut copy = av_mallocz(size_of::<Dict>()).cast::<Dict>();
        if copy.is_null() {
            return ENOMEM;
        }
        // SAFETY: 源条目只读。只计入已写入的元素，失败时回滚所有已接管的字符串。
        unsafe {
            (*copy).entries = av_calloc(src.count as usize, size_of::<Entry>()).cast();
            if (*copy).entries.is_null() {
                av_dict_free(&mut copy);
                return ENOMEM;
            }
            for (i, entry) in src.entries().iter().enumerate() {
                let item = Entry {
                    key: av_strdup(entry.key),
                    value: av_strdup(entry.value),
                };
                if item.key.is_null() || item.value.is_null() {
                    av_dict_free(&mut copy);
                    return ENOMEM;
                }
                (*copy).entries.add(i).write(item);
                (*copy).count += 1;
            }
            dst.write(copy);
        }
        return 0;
    }
    for entry in src.entries() {
        // SAFETY: 复制不得接管源字典的键和值，两个字典必须能独立释放。
        let result = unsafe {
            av_dict_set(
                dst,
                entry.key,
                entry.value,
                flags & !(TAKE_KEY | TAKE_VALUE),
            )
        };
        if result < 0 {
            return result;
        }
    }
    0
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_dict_parse_string(
    pm: *mut *mut Dict,
    text: *const c_char,
    keys: *const c_char,
    pairs: *const c_char,
    flags: c_int,
) -> c_int {
    if text.is_null() {
        return 0;
    }
    if pm.is_null() || keys.is_null() || pairs.is_null() {
        return EINVAL;
    }
    // SAFETY: 分隔符和输入均为调用方借出的有效 C 字符串。
    let (input, keys, pairs) = unsafe {
        (
            CStr::from_ptr(text).to_bytes(),
            CStr::from_ptr(keys).to_bytes(),
            CStr::from_ptr(pairs).to_bytes(),
        )
    };
    if input.is_empty() {
        return 0;
    }
    // 解析自己的字典字段时，第一次更新就可能释放仍在读取的旧值。
    // 只有传入指针落在字典字符串中才需要连同分隔符一起备份。
    // SAFETY: 此处只读调用方提供的字典，尚未开始修改。
    let alias = unsafe { (*pm).as_ref() }.is_some_and(|d| {
        d.entries().iter().any(|e| {
            [e.key, e.value].iter().any(|&start| {
                // SAFETY: 已提交的条目均为独立的零结尾字符串。
                let len = unsafe { CStr::from_ptr(start) }.to_bytes_with_nul().len();
                [input, keys, pairs]
                    .iter()
                    .any(|s| s.as_ptr().addr().wrapping_sub(start.addr()) < len)
            })
        })
    });
    let Some(temp_size) = input.len().checked_add(2) else {
        return ENOMEM;
    };
    let size = if alias {
        let Some(n) = [input, keys, pairs]
            .iter()
            .try_fold(temp_size, |n, s| n.checked_add(s.len()))
        else {
            return ENOMEM;
        };
        n
    } else {
        temp_size
    };
    let raw = av_mallocz(size).cast::<u8>();
    if raw.is_null() {
        return ENOMEM;
    }
    // SAFETY: 刚分配了 size 字节的全零独占缓冲区。
    let (buf, backup) =
        unsafe { std::slice::from_raw_parts_mut(raw, size) }.split_at_mut(temp_size);
    let (mut input, keys, pairs) = if alias {
        let (t, rest) = backup.split_at_mut(input.len());
        let (k, p) = rest.split_at_mut(keys.len());
        t.copy_from_slice(input);
        k.copy_from_slice(keys);
        p.copy_from_slice(pairs);
        (&*t, &*k, &*p)
    } else {
        (input, keys, pairs)
    };
    let mut result = 0;
    while !input.is_empty() {
        let n = token(&mut input, keys, buf);
        if n == 0 || input.is_empty() {
            result = EINVAL;
            break;
        }
        input = &input[1..];
        let (key, value) = buf.split_at_mut(n + 1);
        if token(&mut input, pairs, value) == 0 {
            result = EINVAL;
            break;
        }
        // SAFETY: 两个字段均由 token 补零。临时区需要复用，不允许转移所有权。
        result = unsafe {
            av_dict_set(
                pm,
                key.as_ptr().cast(),
                value.as_ptr().cast(),
                flags & !(TAKE_KEY | TAKE_VALUE),
            )
        };
        if result < 0 || input.is_empty() {
            break;
        }
        input = &input[1..];
    }
    // SAFETY: 临时区未被字典接管，从这里开始不再借用。
    unsafe { av_free(raw.cast()) };
    result
}

fn render(entries: &[Entry], key_sep: u8, pair_sep: u8, mut emit: impl FnMut(u8)) {
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            emit(pair_sep);
        }
        for (is_value, text) in [(false, entry.key), (true, entry.value)] {
            if is_value {
                emit(key_sep);
            }
            // SAFETY: 只读遍历已提交的非空字段。
            let bytes = unsafe { CStr::from_ptr(text) }.to_bytes();
            for (i, &b) in bytes.iter().enumerate() {
                if b == key_sep
                    || b == pair_sep
                    || matches!(b, b'\\' | b'\'')
                    || ((i == 0 || i + 1 == bytes.len()) && SPACE.contains(&b))
                {
                    emit(b'\\');
                }
                emit(b);
            }
        }
    }
    emit(0);
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_dict_get_string(
    m: *const Dict,
    out: *mut *mut c_char,
    key_sep: c_char,
    pair_sep: c_char,
) -> c_int {
    let (key_sep, pair_sep) = (key_sep as u8, pair_sep as u8);
    if out.is_null()
        || key_sep == pair_sep
        || [key_sep, pair_sep].iter().any(|&s| s == 0 || s == b'\\')
    {
        return EINVAL;
    }
    // SAFETY: 调用期间字典保持只读。两次遍历产生完全相同的字节序列。
    let entries = unsafe { m.as_ref() }.map_or(&[][..], Dict::entries);
    let mut size = 0usize;
    render(entries, key_sep, pair_sep, |_| {
        size = size.saturating_add(1)
    });
    let raw = av_mallocz(size).cast::<u8>();
    // SAFETY: 调用方独占输出指针，分配失败时写回 NULL。
    unsafe { out.write(raw.cast()) };
    if raw.is_null() {
        return ENOMEM;
    }
    // SAFETY: 缓冲区已清零，长度包含末尾零字节。
    let buf = unsafe { std::slice::from_raw_parts_mut(raw, size) };
    let mut i = 0;
    render(entries, key_sep, pair_sep, |b| {
        buf[i] = b;
        i += 1;
    });
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::avutil::{av_max_alloc, isolated};

    #[test]
    fn flags_iteration_and_replacement_order() {
        isolated(|| {
            let mut m = null_mut();
            // SAFETY: 字符串是有效的 C 字面量，修改后重新查询条目指针。
            unsafe {
                assert_eq!(
                    av_dict_set(&mut m, c"Title".as_ptr(), c"One".as_ptr(), 0),
                    0
                );
                assert_eq!(
                    av_dict_set(&mut m, c"Artist".as_ptr(), c"Two".as_ptr(), 0),
                    0
                );
                assert_eq!(
                    av_dict_set(&mut m, c"title".as_ptr(), c"X".as_ptr(), DONT_OVERWRITE),
                    0
                );
                assert!(av_dict_get(m, c"title".as_ptr(), null(), MATCH_CASE).is_null());
                let found = av_dict_get(m, c"ti".as_ptr(), null(), IGNORE_SUFFIX);
                assert!(!found.is_null());
                assert_eq!(CStr::from_ptr((*found).value), c"One");
                assert_eq!(av_dict_set(&mut m, (*found).key, (*found).value, APPEND), 0);
                let first = av_dict_iterate(m, null());
                assert_eq!(CStr::from_ptr((*first).key), c"Artist");
                let second = av_dict_iterate(m, first);
                assert_eq!(CStr::from_ptr((*second).value), c"OneOne");
                assert!(av_dict_iterate(m, second).is_null());
                assert_eq!(av_dict_set(&mut m, c"artist".as_ptr(), null(), 0), 0);
                assert_eq!(av_dict_set(&mut m, c"title".as_ptr(), null(), 0), 0);
                assert!(m.is_null());
                av_dict_free(&mut m);
            }
        });
    }

    #[test]
    fn multikey_dedup_and_owned_strings() {
        isolated(|| {
            let (mut m, mut copy) = (null_mut(), null_mut());
            // SAFETY: 移交给接口的字符串用 av_strdup 创建，之后只通过有效条目借用。
            unsafe {
                let flags = MULTIKEY | DEDUP | TAKE_KEY | TAKE_VALUE;
                for text in [c"foo", c"foo", c"FOO"] {
                    let key = av_strdup(c"entry".as_ptr());
                    let value = av_strdup(text.as_ptr());
                    assert_eq!(av_dict_set(&mut m, key, value, flags), 0);
                }
                assert_eq!(av_dict_count(m), 2);
                assert_eq!(av_dict_copy(&mut copy, m, flags), 0);
                av_dict_free(&mut m);
                assert_eq!(av_dict_count(copy), 2);
                let first = av_dict_get(copy, c"ENTRY".as_ptr(), null(), 0);
                let second = av_dict_get(copy, c"entry".as_ptr(), first, 0);
                assert_eq!(CStr::from_ptr((*first).value), c"foo");
                assert_eq!(CStr::from_ptr((*second).value), c"FOO");
                av_dict_free(&mut copy);
                assert_eq!(
                    av_dict_set(&mut m, null(), av_strdup(c"bad".as_ptr()), TAKE_VALUE),
                    EINVAL
                );
                assert!(m.is_null());
            }
        });
    }

    #[test]
    fn integer_and_copy_failure_rollback() {
        isolated(|| {
            let (mut m, mut copy) = (null_mut(), null_mut());
            // SAFETY: 字典独占，整数的临时字符串不由字典直接接管。
            unsafe {
                let key = av_strdup(c"n".as_ptr());
                assert_eq!(
                    av_dict_set_int(&mut m, key, i64::MIN, TAKE_KEY | TAKE_VALUE),
                    0
                );
                let entry = av_dict_iterate(m, null());
                assert_eq!((*entry).key, key);
                assert_eq!(CStr::from_ptr((*entry).value), c"-9223372036854775808");
                assert_eq!(
                    av_dict_set(
                        &mut m,
                        c"x".as_ptr(),
                        c"abcdefghijklmnopqrstuvwxyz".as_ptr(),
                        0
                    ),
                    0
                );
                assert_eq!(av_dict_copy(&mut copy, m, 0), 0);
                assert_eq!(av_dict_count(copy), 2);
                av_dict_free(&mut copy);
                av_max_alloc(25);
                assert_eq!(av_dict_copy(&mut copy, m, 0), ENOMEM);
                assert!(copy.is_null());
                assert_eq!(
                    av_dict_set(&mut m, c"x".as_ptr(), c"!".as_ptr(), APPEND),
                    ENOMEM
                );
                let old = av_dict_get(m, c"x".as_ptr(), null(), 0);
                assert_eq!(CStr::from_ptr((*old).value), c"abcdefghijklmnopqrstuvwxyz");
                av_dict_free(&mut m);
            }
        });
    }

    #[test]
    fn parse_replacing_own_source() {
        isolated(|| {
            let mut d = null_mut();
            // SAFETY: 字典独占。更新前取到的输入字段只交给解析器一次。
            unsafe {
                assert_eq!(
                    av_dict_set(&mut d, c"line".as_ptr(), c"line=new,x=2".as_ptr(), 0),
                    0
                );
                let entry = av_dict_iterate(d, null());
                assert_eq!(
                    av_dict_parse_string(&mut d, (*entry).value, c"=".as_ptr(), c",".as_ptr(), 0),
                    0
                );
                let next = av_dict_get(d, c"x".as_ptr(), null(), 0);
                assert!(!next.is_null());
                assert_eq!(CStr::from_ptr((*next).value), c"2");
                av_dict_free(&mut d);
            }
        });
    }

    #[test]
    fn parse_and_escape_preserve_partial_results() {
        isolated(|| {
            let (mut m, mut copy) = (null_mut(), null_mut());
            let mut text = null_mut();
            // SAFETY: 分隔符与原文在解析期间有效，导出的文本最终交还给 av_free。
            unsafe {
                let ret = av_dict_parse_string(
                    &mut m,
                    c"a=' b,c ',k\\=k=x\\'y,bad".as_ptr(),
                    c"=".as_ptr(),
                    c",".as_ptr(),
                    TAKE_KEY | TAKE_VALUE,
                );
                assert_eq!(ret, EINVAL);
                assert_eq!(av_dict_count(m), 2);
                assert_eq!(av_dict_get_string(m, &mut text, 0, 0), EINVAL);
                assert_eq!(av_dict_get_string(m, &mut text, 61, 44), 0);
                assert_eq!(CStr::from_ptr(text), c"a=\\ b\\,c\\ ,k\\=k=x\\'y");
                assert_eq!(
                    av_dict_parse_string(&mut copy, text, c"=".as_ptr(), c",".as_ptr(), 0),
                    0
                );
                av_free(text.cast());
                let entry = av_dict_get(copy, c"a".as_ptr(), null(), 0);
                assert_eq!(CStr::from_ptr((*entry).value), c" b,c ");
                let entry = av_dict_get(copy, c"k=k".as_ptr(), null(), 0);
                assert_eq!(CStr::from_ptr((*entry).value), c"x'y");
                av_dict_free(&mut copy);
                av_dict_free(&mut m);
            }
        });
    }
}

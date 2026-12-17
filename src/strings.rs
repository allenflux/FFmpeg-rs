//! FFmpeg 字符串接口逐字节处理，文件名和元数据不要求是有效 UTF-8。
use crate::{
    avutil::{av_malloc, av_mallocz, av_realloc, av_strdup},
    utility::log::text,
};
use std::{
    ffi::{CStr, c_char},
    ptr::{self, null_mut},
};
type Str = *const c_char;
type Out = *mut c_char;
unsafe fn bytes<'a>(p: Str) -> &'a [u8] {
    if p.is_null() {
        return &[];
    }
    // SAFETY: 调用者提供有效的零结尾字符串，本次调用以外不保留引用。
    unsafe { CStr::from_ptr(p).to_bytes() }
}
unsafe fn copy(dst: Out, n: usize, s: &[u8]) -> usize {
    if n != 0 && !dst.is_null() {
        let k = s.len().min(n - 1);
        // SAFETY: 只写入 n 字节以内，包含结束符。
        unsafe {
            ptr::copy(s.as_ptr(), dst.cast(), k);
            *dst.add(k) = 0
        }
    }
    s.len()
}
fn join(parts: &[&[u8]]) -> Out {
    let Some(n) = parts
        .iter()
        .try_fold(1usize, |sum, x| sum.checked_add(x.len()))
    else {
        return null_mut();
    };
    let dst = av_malloc(n).cast::<u8>();
    if dst.is_null() {
        return null_mut();
    }
    let mut pos = 0;
    // SAFETY: 新分配区与输入分离，总长度已检查。
    unsafe {
        for s in parts {
            ptr::copy_nonoverlapping(s.as_ptr(), dst.add(pos), s.len());
            pos += s.len()
        }
        *dst.add(pos) = 0
    }
    dst.cast()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_strlcpy(dst: Out, src: Str, n: usize) -> usize {
    // SAFETY: 源串有效，目标至少可写 n 字节。
    unsafe { copy(dst, n, bytes(src)) }
}
unsafe fn cat(dst: Out, n: usize, s: &[u8]) -> usize {
    // SAFETY: 接口要求 dst 预先以零结尾，旧长度不足 n 才追加。
    unsafe {
        let len = bytes(dst).len();
        if len < n && !dst.is_null() {
            copy(dst.add(len), n - len, s);
        }
        len.saturating_add(s.len())
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_strlcat(dst: Out, src: Str, n: usize) -> usize {
    // SAFETY: 追加范围由目标容量限制。
    unsafe { cat(dst, n, bytes(src)) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_strlcatf(dst: Out, n: usize, fmt: Str, args: ...) -> usize {
    // SAFETY: 变参类型由格式串约定，格式化后再追加。
    unsafe {
        let len = bytes(dst).len();
        let room = n.saturating_sub(len);
        let (data, logical) = text(fmt, args, room.saturating_sub(1));
        if room > 0 && !dst.is_null() {
            copy(dst.add(len), room, &data);
        }
        len.saturating_add(logical)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_asprintf(fmt: Str, args: ...) -> Out {
    // SAFETY: 本次调用中消费参数表，返回可由 av_free 释放的独立副本。
    let (data, logical) = unsafe { text(fmt, args, i32::MAX as usize) };
    if data.len() == logical {
        join(&[&data])
    } else {
        null_mut()
    }
}
unsafe fn prefix(s: Str, p: Str, out: *mut Str, fold: bool) -> i32 {
    if s.is_null() || p.is_null() {
        return 0;
    }
    // SAFETY: 最多读取前缀长度，遇到输入字符串结束立即停止。
    unsafe {
        let b = bytes(p);
        for (i, &v) in b.iter().enumerate() {
            let x = *s.add(i) as u8;
            if x != v && !(fold && v.eq_ignore_ascii_case(&x)) {
                return 0;
            }
        }
        if !out.is_null() {
            *out = s.add(b.len())
        }
    }
    1
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_strstart(s: Str, p: Str, out: *mut Str) -> i32 {
    // SAFETY: 返回的指针借用输入字符串。
    unsafe { prefix(s, p, out, false) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_stristart(s: Str, p: Str, out: *mut Str) -> i32 {
    // SAFETY: 返回的指针借用输入字符串。
    unsafe { prefix(s, p, out, true) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_strncasecmp(a: Str, b: Str, n: usize) -> i32 {
    if a.is_null() || b.is_null() {
        return i32::from(b.is_null()) - i32::from(a.is_null());
    }
    // SAFETY: 两个输入各自至少有 n 字节或以零结尾。
    unsafe {
        for i in 0..n {
            let x = (*a.add(i) as u8).to_ascii_lowercase();
            let y = (*b.add(i) as u8).to_ascii_lowercase();
            if x == 0 || x != y {
                return x as i32 - y as i32;
            }
        }
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_strcasecmp(a: Str, b: Str) -> i32 {
    // SAFETY: 不限长度时仍在任一输入的首个零字节处返回。
    unsafe { av_strncasecmp(a, b, usize::MAX) }
}
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        Some(0)
    } else {
        hay.windows(needle.len())
            .position(|s| s.eq_ignore_ascii_case(needle))
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_stristr(hay: Str, needle: Str) -> Out {
    // SAFETY: 匹配成功返回原输入中的地址。
    unsafe {
        find(bytes(hay), bytes(needle)).map_or(null_mut(), |i| hay.wrapping_add(i).cast_mut())
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_strnstr(hay: Str, needle: Str, n: usize) -> Out {
    if hay.is_null() || n > isize::MAX as usize {
        return null_mut();
    }
    // SAFETY: hay 是指定长度的原始数据，可以含有零字节。
    unsafe {
        let s = bytes(needle);
        if s.is_empty() {
            return hay.cast_mut();
        }
        std::slice::from_raw_parts(hay.cast::<u8>(), n)
            .windows(s.len())
            .position(|x| x == s)
            .map_or(null_mut(), |i| hay.add(i).cast_mut())
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_strireplace(src: Str, from: Str, to: Str) -> Out {
    if src.is_null() || from.is_null() || to.is_null() {
        return null_mut();
    }
    // SAFETY: 两遍扫描，先核算替换后的总长度，再写入独立分配区。
    unsafe {
        let (s, f, t) = (bytes(src), bytes(from), bytes(to));
        if f.is_empty() {
            return av_strdup(src);
        }
        let mut rest = s;
        let mut n = s.len() + 1;
        while let Some(i) = find(rest, f) {
            let Some(next) = (n - f.len()).checked_add(t.len()) else {
                return null_mut();
            };
            n = next;
            rest = &rest[i + f.len()..];
        }
        let dst = av_malloc(n).cast::<u8>();
        if dst.is_null() {
            return null_mut();
        }
        let mut pos = 0;
        rest = s;
        while let Some(i) = find(rest, f) {
            ptr::copy_nonoverlapping(rest.as_ptr(), dst.add(pos), i);
            pos += i;
            ptr::copy_nonoverlapping(t.as_ptr(), dst.add(pos), t.len());
            pos += t.len();
            rest = &rest[i + f.len()..]
        }
        copy(dst.add(pos).cast(), n - pos, rest);
        dst.cast()
    }
}
// 与 av_get_token 一致，反斜线保护下一个字节，单引号保护一段原文。
// 只移除未受保护的首尾空白。输出缓冲区至少比剩余输入多一个字节。
pub(crate) fn token(input: &mut &[u8], separators: &[u8], out: &mut [u8]) -> usize {
    const SPACE: &[u8] = b" \n\t\r";
    let mut n = 0;
    let mut keep = 0;
    while input.first().is_some_and(|b| SPACE.contains(b)) {
        *input = &input[1..];
    }
    while let Some((&b, rest)) = input.split_first() {
        if separators.contains(&b) {
            break;
        }
        *input = rest;
        match b {
            b'\\' if !rest.is_empty() => {
                out[n] = rest[0];
                n += 1;
                *input = &rest[1..];
                keep = n;
            }
            b'\'' => {
                while let Some((&quoted, rest)) = input.split_first() {
                    *input = rest;
                    if quoted == b'\'' {
                        keep = n;
                        break;
                    }
                    out[n] = quoted;
                    n += 1;
                }
            }
            _ => {
                out[n] = b;
                n += 1;
            }
        }
    }
    while n > keep && SPACE.contains(&out[n - 1]) {
        n -= 1;
    }
    out[n] = 0;
    n
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_get_token(slot: *mut Str, term: Str) -> Out {
    // SAFETY: slot 由调用方独占，原输入和分隔符在本次调用期间以零结尾。
    unsafe {
        if slot.is_null() || (*slot).is_null() {
            return null_mut();
        }
        let mut input = bytes(*slot);
        let capacity = input.len() + 1;
        let out = av_mallocz(capacity).cast::<u8>();
        if out.is_null() {
            return null_mut();
        }
        let buffer = std::slice::from_raw_parts_mut(out, capacity);
        let len = token(&mut input, bytes(term), buffer);
        *slot = input.as_ptr().cast();
        // 令小字段只保留实际使用的空间。缩容失败也不丢失已经解析好的内容。
        if len + 1 < capacity {
            let small = av_realloc(out.cast(), len + 1);
            if !small.is_null() {
                return small.cast();
            }
        }
        out.cast()
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_strtok(s: Out, delim: Str, save: *mut Out) -> Out {
    if save.is_null() {
        return null_mut();
    }
    // SAFETY: 只将可写输入中的分隔符替换为零，保存下次扫描的起点。
    unsafe {
        let mut p = if s.is_null() { *save } else { s };
        if p.is_null() {
            return null_mut();
        }
        let d = bytes(delim);
        while *p != 0 && d.contains(&(*p as u8)) {
            p = p.add(1)
        }
        if *p == 0 {
            *save = null_mut();
            return null_mut();
        }
        let start = p;
        while *p != 0 && !d.contains(&(*p as u8)) {
            p = p.add(1)
        }
        *save = if *p == 0 {
            null_mut()
        } else {
            *p = 0;
            p.add(1)
        };
        start
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_basename(path: Str) -> Str {
    // SAFETY: 空输入使用静态常量，其余借用原始路径。
    unsafe {
        let s = bytes(path);
        if s.is_empty() {
            return c".".as_ptr();
        }
        path.add(s.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1))
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_dirname(path: Out) -> Str {
    // SAFETY: 在原路径最后一个斜杠的位置截断。
    unsafe {
        if let Some(i) = bytes(path).iter().rposition(|&b| b == b'/') {
            *path.add(i) = 0;
            path
        } else {
            c".".as_ptr()
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_append_path_component(path: Str, extra: Str) -> Out {
    if path.is_null() && extra.is_null() {
        return null_mut();
    }
    // SAFETY: 两段路径均为只读，连接结果交由上层释放。
    let (p, e) = unsafe { (bytes(path), bytes(extra)) };
    match (p.last(), e.first()) {
        (Some(b'/'), Some(b'/')) => join(&[p, &e[1..]]),
        (Some(b'/'), _) | (_, Some(b'/')) | (None, _) | (_, None) => join(&[p, e]),
        _ => join(&[p, b"/", e]),
    }
}
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_match_name(name: Str, names: Str) -> i32 {
    if name.is_null() || names.is_null() {
        return 0;
    }
    // SAFETY: 在原输入上按逗号切片，不保留任何指针。
    let (s, list) = unsafe { (bytes(name), bytes(names)) };
    let mut rest = list;
    while !rest.is_empty() {
        let end = rest.iter().position(|&b| b == b',').unwrap_or(rest.len());
        let neg = rest.starts_with(b"-");
        let key = &rest[usize::from(neg)..];
        let size = end - usize::from(neg);
        // 原接口按两者中较长的一方比较，名称本身也可含逗号。末尾分隔符不产生新项。
        if (size == 3 && key.starts_with(b"ALL"))
            || (size <= s.len()
                && key
                    .get(..s.len())
                    .is_some_and(|v| s.eq_ignore_ascii_case(v)))
        {
            return i32::from(!neg);
        }
        rest = rest.get(end + 1..).unwrap_or_default();
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_match_list(name: Str, list: Str, sep: c_char) -> i32 {
    // SAFETY: 在调用方提供的两个零结尾列表上进行区分大小写的匹配。
    let (a, b) = unsafe { (bytes(name), bytes(list)) };
    // 原循环从下标 1 开始检查分隔符，首字符也是分隔符时必须继续比较下一段。
    fn fields(mut s: &[u8], sep: u8) -> impl Iterator<Item = &[u8]> {
        std::iter::from_fn(move || {
            if s.is_empty() {
                return None;
            }
            let n = s[1..]
                .iter()
                .position(|&x| x == sep)
                .map_or(s.len(), |n| n + 1);
            let field = &s[..n];
            s = if s[0] == sep {
                &s[1..]
            } else {
                s.get(n + 1..).unwrap_or_default()
            };
            Some(field)
        })
    }
    i32::from(fields(a, sep as u8).any(|x| fields(b, sep as u8).any(|y| x == y)))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_find_info_tag(out: Out, size: i32, tag: Str, info: Str) -> i32 {
    if size <= 0 || out.is_null() {
        return 0;
    }
    // SAFETY: 每个查询参数按目标长度截断，保留终止符。
    unsafe {
        let (t, s) = (bytes(tag), bytes(info));
        let s = s.strip_prefix(b"?").unwrap_or(s);
        for field in s.split(|&x| x == b'&') {
            let mut it = field.splitn(2, |&x| x == b'=');
            let k = it.next().unwrap_or_default();
            let v = it.next().unwrap_or_default();
            let n = v.len().min(size as usize - 1);
            for (i, &b) in v[..n].iter().enumerate() {
                *out.add(i) = if b == b'+' { b' ' } else { b } as c_char
            }
            *out.add(n) = 0;
            if t == &k[..k.len().min(127)] {
                return 1;
            }
        }
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_fourcc_make_string(out: Out, tag: u32) -> Out {
    let mut s = String::new();
    for b in tag.to_le_bytes() {
        if b.is_ascii_alphanumeric() || b". -_".contains(&b) {
            s.push(b as char)
        } else {
            s.push_str(&format!("[{b}]"))
        }
    }
    // SAFETY: 原接口保证 32 字节输出区，最坏情况占 21 字节。
    unsafe {
        copy(out, 32, s.as_bytes());
    }
    out
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_utf8_decode(
    out: *mut i32,
    slot: *mut *const u8,
    end: *const u8,
    flags: u32,
) -> i32 {
    const BAD: i32 = if cfg!(target_os = "macos") { -92 } else { -84 };
    if slot.is_null() || out.is_null() {
        return -22;
    }
    // SAFETY: 每读一个字节都检查 end。错误续字节仅消耗首字节。
    unsafe {
        let mut p = *slot;
        if p >= end || p.is_null() {
            return 0;
        }
        let first = *p;
        p = p.add(1);
        *slot = p;
        let n = first.leading_ones() as usize;
        if n == 1 || n > 6 {
            return BAD;
        }
        let tail = n.saturating_sub(1);
        let mut x = if n == 0 { first } else { first & (127 >> n) } as u32;
        for _ in 0..tail {
            if p >= end || *p & 192 != 128 {
                return BAD;
            }
            x = x << 6 | (*p & 63) as u32;
            p = p.add(1)
        }
        *slot = p;
        if x < [0, 128, 2048, 65536, 2097152, 67108864][tail] {
            return BAD;
        }
        *out = x as i32;
        if x > 0x10ffff && flags & 1 == 0
            || x < 32 && !matches!(x, 9 | 10 | 13) && flags & 8 != 0
            || (0xd800..=0xdfff).contains(&x) && flags & 4 == 0
            || matches!(x, 65534 | 65535) && flags & 2 == 0
        {
            BAD
        } else {
            0
        }
    }
}
unsafe fn parse_uuid(s: &[u8], dst: *mut u8) -> i32 {
    if s.len() != 36 || dst.is_null() {
        return -22;
    }
    let mut id = [0u8; 16];
    let mut pos = 0;
    let mut written = 0;
    for (i, x) in id.iter_mut().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            pos += 1
        }
        let digit = |b: u8| (b as char).to_digit(16).map(|x| x as u8);
        let (Some(hi), Some(lo)) = (digit(s[pos]), digit(s[pos + 1])) else {
            break;
        };
        *x = hi << 4 | lo;
        written += 1;
        pos += 2;
    }
    // SAFETY: 目标为 16 字节 AVUUID。原版遇到无效字符时保留完整解析的字节，
    // 当前半字节和后续未解析部分都不能覆盖。
    unsafe { ptr::copy_nonoverlapping(id.as_ptr(), dst, written) };
    if written == id.len() { 0 } else { -22 }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_uuid_parse_range(p: Str, end: Str, dst: *mut u8) -> i32 {
    if p.is_null() || p.wrapping_add(36) != end {
        return -22;
    }
    // SAFETY: 长度已验证，无需输入以零结尾。
    unsafe { parse_uuid(std::slice::from_raw_parts(p.cast(), 36), dst) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_uuid_parse(p: Str, dst: *mut u8) -> i32 {
    // SAFETY: 输入字符串在本次调用期间有效。
    unsafe { parse_uuid(bytes(p), dst) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_uuid_urn_parse(p: Str, dst: *mut u8) -> i32 {
    // SAFETY: 先检查统一资源名称的前缀。
    unsafe {
        let s = bytes(p);
        if s.len() < 9 || !s[..9].eq_ignore_ascii_case(b"urn:uuid:") {
            return -22;
        }
        parse_uuid(&s[9..], dst)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_uuid_unparse(p: *const u8, dst: Out) {
    if p.is_null() || dst.is_null() {
        return;
    }
    let mut out = [0; 37];
    let mut pos = 0;
    let hex = b"0123456789abcdef";
    // SAFETY: 源为 16 字节 UUID，目标按原 API 至少 37 字节。
    unsafe {
        for i in 0..16 {
            if matches!(i, 4 | 6 | 8 | 10) {
                out[pos] = b'-';
                pos += 1
            }
            let b = *p.add(i);
            out[pos] = hex[(b >> 4) as usize];
            out[pos + 1] = hex[(b & 15) as usize];
            pos += 2;
        }
        ptr::copy_nonoverlapping(out.as_ptr(), dst.cast(), 37)
    }
}

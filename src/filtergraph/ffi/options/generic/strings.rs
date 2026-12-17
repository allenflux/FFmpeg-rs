//! 选项串的引号、反斜线转义及简写键。输入按 C API 保留未消耗的分隔符。
use super::*;
fn token(s: &str, seps: &str) -> (String, usize) {
    let s0 = s.trim_start();
    let mut end = s.len() - s0.len();
    let mut chars = s0.chars();
    let mut value = String::new();
    let mut keep = 0;
    let mut quote = false;
    while let Some(ch) = chars.next() {
        if !quote && seps.contains(ch) {
            break;
        }
        end += ch.len_utf8();
        if ch == '\'' {
            quote = !quote;
            continue;
        }
        if !quote
            && ch == '\\'
            && let Some(next) = chars.next()
        {
            end += next.len_utf8();
            value.push(next);
            keep = value.len();
            continue;
        }
        value.push(ch);
        if quote || !ch.is_whitespace() {
            keep = value.len()
        }
    }
    value.truncate(keep);
    (value, end)
}
fn pair<'a>(
    s: &'a str,
    keys: &str,
    seps: &str,
    implicit: bool,
) -> Fallible<(Option<&'a str>, String, usize)> {
    let mut key = None;
    let mut start = 0;
    if let Some((i, ch)) = s
        .char_indices()
        .find(|(_, c)| keys.contains(*c) || seps.contains(*c))
        && keys.contains(ch)
    {
        let name = s[..i].trim();
        if !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_./-".contains(&c))
        {
            key = Some(name);
            start = i + ch.len_utf8()
        }
    }
    if key.is_none() && !implicit {
        return Err(EINVAL);
    }
    let (value, used) = token(&s[start..], seps);
    Ok((key, value, start + used))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_get_key_value(
    input: *mut *const c_char,
    keys: *const c_char,
    seps: *const c_char,
    flags: u32,
    key: *mut *mut c_char,
    value: *mut *mut c_char,
) -> i32 {
    // SAFETY: 只在两个返回字符串均分配成功后才更新输入游标和输出槽。
    status(|| unsafe {
        if input.is_null() || (*input).is_null() || key.is_null() || value.is_null() || key == value
        {
            return Err(EINVAL);
        }
        let (k, v, n) = pair(text(*input)?, text(keys)?, text(seps)?, flags & 1 != 0)?;
        let k = k.map(duplicate).transpose()?.unwrap_or(null_mut());
        let v = duplicate(&v).inspect_err(|_| av_free(k.cast()))?;
        *key = k;
        *value = v;
        *input = (*input).add(n);
        Ok(())
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_from_string(
    obj: *mut c_void,
    opts: *const c_char,
    shorthand: *const *const c_char,
    keys: *const c_char,
    seps: *const c_char,
) -> i32 {
    let mut count = 0;
    // SAFETY: 简写表按约定以空指针结束，出现显式键后不再读取该表。
    let code = status(|| unsafe {
        let mut s = text(opts)?;
        let keys = text(keys)?;
        let seps = text(seps)?;
        let mut short = shorthand;
        while !s.is_empty() {
            let implicit = !short.is_null() && !(*short).is_null();
            let (k, v, n) = pair(s, keys, seps, implicit)?;
            let key = if let Some(key) = k {
                short = null();
                key
            } else {
                let key = text(*short)?;
                short = short.add(1);
                key
            };
            let k = CString::new(key).map_err(|_| EINVAL)?;
            let v = CString::new(v).map_err(|_| EINVAL)?;
            checked(av_opt_set(obj, k.as_ptr(), v.as_ptr(), 1))?;
            count += 1;
            s = &s[n..];
            if let Some(ch) = s.chars().next() {
                s = &s[ch.len_utf8()..]
            }
        }
        Ok(())
    });
    if code < 0 { code } else { count }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_set_options_string(
    obj: *mut c_void,
    opts: *const c_char,
    keys: *const c_char,
    seps: *const c_char,
) -> i32 {
    // SAFETY: 键值均显式提供，不读取简写表。
    unsafe { av_opt_set_from_string(obj, opts, null(), keys, seps) }
}
fn escape(out: &mut String, s: &str, key: char, pair: char) {
    for (i, c) in s.char_indices() {
        if c == key
            || c == pair
            || c == '\\'
            || c == '\''
            || ((i == 0 || i + c.len_utf8() == s.len()) && c.is_whitespace())
        {
            out.push('\\')
        }
        out.push(c)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_serialize(
    obj: *mut c_void,
    required: i32,
    flags: i32,
    out: *mut *mut c_char,
    key: c_char,
    sep: c_char,
) -> i32 {
    // SAFETY: 遍历只读描述符并复制各字段，最终字符串交由调用者使用 av_free 释放。
    status(|| unsafe {
        if out.is_null() {
            return Err(EINVAL);
        }
        *out = null_mut();
        if key == sep || [key, sep].iter().any(|&c| c == 0 || c as u8 == b'\\') {
            return Err(EINVAL);
        }
        let key = key as u8 as char;
        let sep = sep as u8 as char;
        let mut s = String::new();
        for current in objects(obj, i32::from(flags & 4 != 0)) {
            for d in descriptors(current) {
                let d = &*d;
                let matches = if flags & 2 != 0 {
                    d.flags == required
                } else {
                    d.flags & required == required
                };
                if d.kind == 11
                    || matches == (flags & 8 != 0)
                    || (flags & 1 != 0 && av_opt_is_set_to_default(current, d) == 1)
                {
                    continue;
                }
                let value = if let Ok(p) = d.address(current) {
                    d.read(p)?
                } else {
                    continue;
                };
                if !s.is_empty() {
                    s.push(sep)
                }
                escape(&mut s, text(d.name)?, key, sep);
                s.push(key);
                escape(&mut s, &value, key, sep);
                if s.len() > 1 << 24 {
                    return Err(ENOMEM);
                }
            }
        }
        *out = duplicate(&s)?;
        Ok(())
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_show2(
    obj: *mut c_void,
    log: *mut c_void,
    required: i32,
    reject: i32,
) -> i32 {
    // SAFETY: 日志格式保持固定，只将外部字符串作为值传递给已有的日志回调。
    status(|| unsafe {
        let c = class(obj).ok_or(EINVAL)?;
        let mut lines = format!("{} AVOptions:\n", text(c.name)?);
        for item in descriptors(obj) {
            let d = &*item;
            if (required != 0 && d.flags & required == 0) || d.flags & reject != 0 {
                continue;
            }
            lines.push_str(&format!("  -{:<18} {}\n", text(d.name)?, text(d.help)?));
            if lines.len() > 1 << 20 {
                return Err(ENOMEM);
            }
        }
        let s = CString::new(lines).map_err(|_| EINVAL)?;
        crate::utility::log::av_log(log, 32, c"%s".as_ptr(), s.as_ptr());
        Ok(())
    })
}

//! 选项串的引号、反斜线转义及简写键。输入按 C API 保留未消耗的分隔符。
use super::*;

const WHITESPACES: &[u8] = b" \n\t\r";

fn is_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b'.')
}

fn take_token(input: &mut &[u8], seps: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; input.len() + 1];
    let len = crate::strings::token(input, seps, &mut buf);
    buf.truncate(len);
    buf
}

fn get_key<'a>(input: &mut &'a [u8], delims: &[u8]) -> Option<&'a [u8]> {
    let mut rest = *input;
    while rest.first().is_some_and(|b| WHITESPACES.contains(b)) {
        rest = &rest[1..];
    }
    let key_len = rest.iter().take_while(|&&b| is_key_char(b)).count();
    let key = &rest[..key_len];
    rest = &rest[key_len..];
    while rest.first().is_some_and(|b| WHITESPACES.contains(b)) {
        rest = &rest[1..];
    }
    let (&sep, tail) = rest.split_first()?;
    if !delims.contains(&sep) {
        return None;
    }
    *input = tail;
    Some(key)
}

unsafe fn duplicate_bytes(bytes: &[u8]) -> Fallible<*mut c_char> {
    let out = av_mallocz(bytes.len() + 1).cast::<u8>();
    if out.is_null() {
        return Err(ENOMEM);
    }
    // SAFETY: out 至少有 bytes.len() + 1 字节且已清零，复制后自动以 NUL 结尾。
    unsafe {
        if !bytes.is_empty() {
            ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
        }
    }
    Ok(out.cast())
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
        if input.is_null()
            || (*input).is_null()
            || keys.is_null()
            || seps.is_null()
            || key.is_null()
            || value.is_null()
            || key == value
        {
            return Err(EINVAL);
        }
        let orig = CStr::from_ptr(*input).to_bytes();
        let keys_b = CStr::from_ptr(keys).to_bytes();
        let seps_b = CStr::from_ptr(seps).to_bytes();
        let mut rest = orig;
        let parsed_key = get_key(&mut rest, keys_b);
        if parsed_key.is_none() && flags & 1 == 0 {
            return Err(EINVAL);
        }
        let val = take_token(&mut rest, seps_b);
        let consumed = orig.len() - rest.len();
        let k = match parsed_key {
            Some(kb) => duplicate_bytes(kb)?,
            None => null_mut(),
        };
        let v = duplicate_bytes(&val).inspect_err(|_| av_free(k.cast()))?;
        *key = k;
        *value = v;
        *input = (*input).add(consumed);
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
    if opts.is_null() {
        return 0;
    }
    let mut count = 0;
    // SAFETY: 简写表按约定以空指针结束，出现显式键后不再读取该表。
    let code = status(|| unsafe {
        let mut cursor = opts;
        let mut short = shorthand;
        while *cursor != 0 {
            let implicit = u32::from(!short.is_null() && !(*short).is_null());
            let mut parsed_key = null_mut();
            let mut value = null_mut();
            let ret = av_opt_get_key_value(
                &mut cursor,
                keys,
                seps,
                implicit,
                &mut parsed_key,
                &mut value,
            );
            if ret < 0 {
                if ret == EINVAL {
                    av_log(
                        obj,
                        LOG_ERROR,
                        c"No option name near '%s'\n".as_ptr(),
                        cursor,
                    );
                } else {
                    let mut errbuf = [0 as c_char; 64];
                    crate::compat::av_strerror(ret, errbuf.as_mut_ptr(), errbuf.len());
                    av_log(
                        obj,
                        LOG_ERROR,
                        c"Unable to parse '%s': %s\n".as_ptr(),
                        cursor,
                        errbuf.as_ptr(),
                    );
                }
                return Err(ret);
            }
            if *cursor != 0 {
                cursor = cursor.add(1);
            }
            let key = if !parsed_key.is_null() {
                short = null();
                parsed_key.cast_const()
            } else {
                let k = *short;
                short = short.add(1);
                k
            };
            av_log(
                obj,
                LOG_DEBUG,
                c"Setting '%s' to value '%s'\n".as_ptr(),
                key,
                value,
            );
            let ret = av_opt_set(obj, key, value, 0);
            if ret < 0 {
                if ret == NOT_FOUND {
                    av_log(obj, LOG_ERROR, c"Option '%s' not found\n".as_ptr(), key);
                }
                av_free(value.cast());
                av_free(parsed_key.cast());
                return Err(ret);
            }
            av_free(value.cast());
            av_free(parsed_key.cast());
            count += 1;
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
    if opts.is_null() {
        return 0;
    }
    let mut count = 0;
    // SAFETY: 遵循上游 parse_key_value_pair：先按 key_val_sep 取键，再按 pairs_sep 取值并记录日志。
    let code = status(|| unsafe {
        if keys.is_null() || seps.is_null() {
            return Err(EINVAL);
        }
        let keys_b = CStr::from_ptr(keys).to_bytes();
        let seps_b = CStr::from_ptr(seps).to_bytes();
        let mut rest = CStr::from_ptr(opts).to_bytes();
        while !rest.is_empty() {
            let key_bytes = take_token(&mut rest, keys_b);
            let key_c = duplicate_bytes(&key_bytes)?;
            let has_sep = rest.first().is_some_and(|b| keys_b.contains(b));
            if key_bytes.is_empty() || !has_sep {
                av_log(
                    obj,
                    LOG_ERROR,
                    c"Missing key or no key/value separator found after key '%s'\n".as_ptr(),
                    key_c,
                );
                av_free(key_c.cast());
                return Err(EINVAL);
            }
            rest = &rest[1..];
            let val_bytes = take_token(&mut rest, seps_b);
            let val_c = duplicate_bytes(&val_bytes).inspect_err(|_| av_free(key_c.cast()))?;
            av_log(
                obj,
                LOG_DEBUG,
                c"Setting entry with key '%s' to value '%s'\n".as_ptr(),
                key_c,
                val_c,
            );
            let ret = av_opt_set(obj, key_c, val_c, 1);
            if ret == NOT_FOUND {
                av_log(obj, LOG_ERROR, c"Key '%s' not found.\n".as_ptr(), key_c);
            }
            av_free(key_c.cast());
            av_free(val_c.cast());
            checked(ret)?;
            count += 1;
            if !rest.is_empty() {
                rest = &rest[1..];
            }
        }
        Ok(())
    });
    if code < 0 { code } else { count }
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

fn type_name(kind: i32) -> Option<&'static CStr> {
    Some(match kind {
        1 => c"<flags>",
        2 => c"<int>",
        3 => c"<int64>",
        4 => c"<double>",
        5 => c"<float>",
        6 => c"<string>",
        7 => c"<rational>",
        8 => c"<binary>",
        9 => c"<dictionary>",
        10 => c"<uint64>",
        12 => c"<image_size>",
        13 => c"<pix_fmt>",
        14 => c"<sample_fmt>",
        15 => c"<video_rate>",
        16 => c"<duration>",
        17 => c"<color>",
        18 => c"<boolean>",
        19 => c"<channel_layout>",
        20 => c"<unsigned>",
        _ => return None,
    })
}

unsafe fn log_int_value(log: *mut c_void, value: i64) {
    // SAFETY: 静态常量和格式化字符串均以 NUL 结尾。
    unsafe {
        if value == i64::from(i32::MAX) {
            av_log(log, LOG_INFO, c"INT_MAX".as_ptr());
        } else if value == i64::from(i32::MIN) {
            av_log(log, LOG_INFO, c"INT_MIN".as_ptr());
        } else if value == i64::from(u32::MAX) {
            av_log(log, LOG_INFO, c"UINT32_MAX".as_ptr());
        } else if value == i64::MAX {
            av_log(log, LOG_INFO, c"I64_MAX".as_ptr());
        } else if value == i64::MIN {
            av_log(log, LOG_INFO, c"I64_MIN".as_ptr());
        } else if let Ok(s) = CString::new(value.to_string()) {
            av_log(log, LOG_INFO, c"%s".as_ptr(), s.as_ptr());
        }
    }
}

unsafe fn log_value(log: *mut c_void, d: f64) {
    // SAFETY: 静态标签或 double 参数与格式串严格匹配。
    unsafe {
        if d == f64::from(i32::MAX) {
            av_log(log, LOG_INFO, c"INT_MAX".as_ptr());
        } else if d == f64::from(i32::MIN) {
            av_log(log, LOG_INFO, c"INT_MIN".as_ptr());
        } else if d == f64::from(u32::MAX) {
            av_log(log, LOG_INFO, c"UINT32_MAX".as_ptr());
        } else if d == i64::MAX as f64 {
            av_log(log, LOG_INFO, c"I64_MAX".as_ptr());
        } else if d == i64::MIN as f64 {
            av_log(log, LOG_INFO, c"I64_MIN".as_ptr());
        } else if d == f64::from(f32::MAX) {
            av_log(log, LOG_INFO, c"FLT_MAX".as_ptr());
        } else if d == f64::from(f32::MIN_POSITIVE) {
            av_log(log, LOG_INFO, c"FLT_MIN".as_ptr());
        } else if d == -f64::from(f32::MAX) {
            av_log(log, LOG_INFO, c"-FLT_MAX".as_ptr());
        } else if d == -f64::from(f32::MIN_POSITIVE) {
            av_log(log, LOG_INFO, c"-FLT_MIN".as_ptr());
        } else if d == f64::MAX {
            av_log(log, LOG_INFO, c"DBL_MAX".as_ptr());
        } else if d == f64::MIN_POSITIVE {
            av_log(log, LOG_INFO, c"DBL_MIN".as_ptr());
        } else if d == -f64::MAX {
            av_log(log, LOG_INFO, c"-DBL_MAX".as_ptr());
        } else if d == -f64::MIN_POSITIVE {
            av_log(log, LOG_INFO, c"-DBL_MIN".as_ptr());
        } else {
            av_log(log, LOG_INFO, c"%g".as_ptr(), d);
        }
    }
}

unsafe fn opt_const_name(obj: *const c_void, unit: *const c_char, value: i64) -> *const c_char {
    if unit.is_null() {
        return null();
    }
    // SAFETY: unit 和对象描述符表在调用期间有效。
    unsafe {
        let target = CStr::from_ptr(unit);
        for item in descriptors(obj) {
            let opt = &*item;
            if opt.kind == 11
                && !opt.unit.is_null()
                && CStr::from_ptr(opt.unit) == target
                && opt.value.number == value
            {
                return opt.name;
            }
        }
    }
    null()
}

unsafe fn opt_flags_string(obj: *const c_void, unit: *const c_char, value: i64) -> Option<CString> {
    if unit.is_null() {
        return None;
    }
    let mut joined = String::new();
    // SAFETY: unit 和对象描述符表在调用期间有效。
    unsafe {
        let target = CStr::from_ptr(unit);
        for item in descriptors(obj) {
            let opt = &*item;
            if opt.kind == 11
                && !opt.unit.is_null()
                && CStr::from_ptr(opt.unit) == target
                && (opt.value.number & value) != 0
                && let Ok(name) = text(opt.name)
            {
                if !joined.is_empty() {
                    joined.push('+');
                }
                joined.push_str(name);
            }
        }
    }
    (!joined.is_empty())
        .then(|| CString::new(joined).ok())
        .flatten()
}

unsafe fn log_type(log: *mut c_void, d: &Descriptor, parent_type: i32) {
    let base = d.base_kind();
    let parent_base = parent_type & !ARRAY;
    // SAFETY: 描述符为常量时读取 i64 默认值，其余类型使用静态类型名称。
    unsafe {
        if d.kind == 11 && matches!(parent_base, 2 | 3) {
            if let Ok(s) = CString::new(format!("{:<12} ", d.value.number)) {
                av_log(log, LOG_INFO, c"%s".as_ptr(), s.as_ptr());
            }
        } else if let Some(name) = type_name(base) {
            if d.kind & ARRAY != 0 {
                av_log(log, LOG_INFO, c"[%-10s]".as_ptr(), name.as_ptr());
            } else {
                av_log(log, LOG_INFO, c"%-12s ".as_ptr(), name.as_ptr());
            }
        } else {
            av_log(log, LOG_INFO, c"%-12s ".as_ptr(), c"".as_ptr());
        }
    }
}

unsafe fn log_default(obj: *const c_void, log: *mut c_void, d: &Descriptor) {
    if matches!(d.kind, 11 | 8) {
        return;
    }
    // SAFETY: 按 AVOption.type 读取对应的默认值成员。
    unsafe {
        if matches!(d.kind, 6 | 9 | 12 | 15 | 17 | 19) && d.value.string.is_null() {
            return;
        }
        if d.kind & ARRAY != 0 {
            if let Some(arr) = d.value.array.as_ref()
                && !arr.initial.is_null()
            {
                av_log(log, LOG_INFO, c" (default %s)".as_ptr(), arr.initial);
            }
            return;
        }
        av_log(log, LOG_INFO, c" (default ".as_ptr());
        match d.kind {
            18 => {
                let s = if d.value.number < 0 {
                    c"auto"
                } else if d.value.number != 0 {
                    c"true"
                } else {
                    c"false"
                };
                av_log(log, LOG_INFO, c"%s".as_ptr(), s.as_ptr());
            }
            1 => {
                if let Some(flags) = opt_flags_string(obj, d.unit, d.value.number) {
                    av_log(log, LOG_INFO, c"%s".as_ptr(), flags.as_ptr());
                } else if let Ok(s) = CString::new(format!("{:X}", d.value.number as u64)) {
                    av_log(log, LOG_INFO, c"%s".as_ptr(), s.as_ptr());
                }
            }
            16 => {
                if let Ok(s) = CString::new(format_duration(d.value.number)) {
                    av_log(log, LOG_INFO, c"%s".as_ptr(), s.as_ptr());
                }
            }
            2 | 3 | 10 | 20 => {
                let name = opt_const_name(obj, d.unit, d.value.number);
                if !name.is_null() {
                    av_log(log, LOG_INFO, c"%s".as_ptr(), name);
                } else {
                    log_int_value(log, d.value.number);
                }
            }
            4 | 5 => log_value(log, d.value.real),
            7 => {
                let q = crate::utility::av_d2q(d.value.real, i32::MAX);
                av_log(log, LOG_INFO, c"%d/%d".as_ptr(), q.num, q.den);
            }
            13 => {
                let name = av_get_pix_fmt_name(d.value.number as i32);
                let shown = if name.is_null() {
                    c"none".as_ptr()
                } else {
                    name
                };
                av_log(log, LOG_INFO, c"%s".as_ptr(), shown);
            }
            14 => {
                let name = av_get_sample_fmt_name(d.value.number as i32);
                let shown = if name.is_null() {
                    c"none".as_ptr()
                } else {
                    name
                };
                av_log(log, LOG_INFO, c"%s".as_ptr(), shown);
            }
            6 | 9 | 12 | 15 | 17 | 19 => {
                av_log(log, LOG_INFO, c"\"%s\"".as_ptr(), d.value.string);
            }
            _ => {}
        }
        av_log(log, LOG_INFO, c")".as_ptr());
    }
}

unsafe fn opt_list(
    obj: *mut c_void,
    log: *mut c_void,
    unit: Option<&CStr>,
    required: i32,
    reject: i32,
    parent_type: i32,
) {
    // SAFETY: 遵循上游 opt_list 两层遍历，仅在 unit 为 None 时向第二层递归。
    unsafe {
        for item in descriptors(obj) {
            let d = &*item;
            if (d.flags & required) == 0 || (d.flags & reject) != 0 {
                continue;
            }
            match unit {
                None if d.kind == 11 => continue,
                Some(_) if d.kind != 11 => continue,
                Some(u) if d.unit.is_null() || CStr::from_ptr(d.unit) != u => continue,
                Some(_) => av_log(log, LOG_INFO, c"     %-15s ".as_ptr(), d.name),
                None => {
                    let prefix = if d.flags & FLAG_FILTERING != 0 {
                        c" "
                    } else {
                        c"-"
                    };
                    av_log(
                        log,
                        LOG_INFO,
                        c"  %s%-17s ".as_ptr(),
                        prefix.as_ptr(),
                        d.name,
                    );
                }
            }
            log_type(log, d, parent_type);
            let mut flags_buf = [b'.'; 12];
            flags_buf[11] = 0;
            let bits = [
                (FLAG_ENCODING, b'E'),
                (FLAG_DECODING, b'D'),
                (FLAG_FILTERING, b'F'),
                (FLAG_VIDEO, b'V'),
                (FLAG_AUDIO, b'A'),
                (FLAG_SUBTITLE, b'S'),
                (FLAG_EXPORT, b'X'),
                (FLAG_READONLY, b'R'),
                (FLAG_BSF, b'B'),
                (FLAG_RUNTIME, b'T'),
                (FLAG_DEPRECATED, b'P'),
            ];
            for (idx, (mask, ch)) in bits.into_iter().enumerate() {
                if d.flags & mask != 0 {
                    flags_buf[idx] = ch;
                }
            }
            av_log(
                log,
                LOG_INFO,
                c"%s".as_ptr(),
                flags_buf.as_ptr().cast::<c_char>(),
            );
            if !d.help.is_null() {
                av_log(log, LOG_INFO, c" %s".as_ptr(), d.help);
            }
            let mut ranges = null_mut();
            if av_opt_query_ranges(&mut ranges, obj, d.name, 2) >= 0 && !ranges.is_null() {
                if matches!(d.kind, 2 | 3 | 4 | 5 | 7 | 10 | 20) {
                    let r = &*ranges;
                    for i in 0..r.count.max(0) as usize {
                        let rg = &**r.entries.add(i);
                        av_log(log, LOG_INFO, c" (from ".as_ptr());
                        log_value(log, rg.min);
                        av_log(log, LOG_INFO, c" to ".as_ptr());
                        log_value(log, rg.max);
                        av_log(log, LOG_INFO, c")".as_ptr());
                    }
                }
                av_opt_freep_ranges(&mut ranges);
            }
            log_default(obj, log, d);
            av_log(log, LOG_INFO, c"\n".as_ptr());
            if unit.is_none() && d.kind != 11 && !d.unit.is_null() {
                opt_list(
                    obj,
                    log,
                    Some(CStr::from_ptr(d.unit)),
                    required,
                    reject,
                    d.kind,
                );
            }
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_show2(
    obj: *mut c_void,
    log: *mut c_void,
    required: i32,
    reject: i32,
) -> i32 {
    // SAFETY: 遵循上游：obj 为空返回 -1，否则按类表输出 AVOptions。
    unsafe {
        let Some(c) = class(obj) else {
            return -1;
        };
        av_log(log, LOG_INFO, c"%s AVOptions:\n".as_ptr(), c.name);
        opt_list(obj, log, None, required, reject, -1);
        0
    }
}

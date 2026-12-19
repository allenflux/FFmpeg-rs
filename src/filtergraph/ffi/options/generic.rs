//! AVClass/AVOption 的通用选项访问。调用者保证对象首字段为 AVClass 指针，
//! 描述表以空名称结束，各 offset 指向对象内相应类型的字段，和原 C 接口一致。
//! 写入前检查偏移、数值范围、只读标志。指针字段先构造新值再释放旧值。
use super::*;
use crate::avformat::ChannelLayout;
use crate::convert::{
    image::{COUNT as PIX_FMT_COUNT, av_get_pix_fmt, av_get_pix_fmt_name},
    layout::*,
    sample::{COUNT as SAMPLE_FMT_COUNT, av_get_sample_fmt, av_get_sample_fmt_name},
};
use crate::dict::{av_dict_copy, av_dict_free, av_dict_get_string, av_dict_parse_string};
use crate::utility::log::av_log;
use std::ptr::null;
mod arrays;
mod strings;
const ARRAY: i32 = 1 << 16;
const RANGE: i32 = -34;
const MAX_OPTIONS: usize = 4096;
const FLAG_ENCODING: i32 = 1 << 0;
const FLAG_DECODING: i32 = 1 << 1;
const FLAG_AUDIO: i32 = 1 << 3;
const FLAG_VIDEO: i32 = 1 << 4;
const FLAG_SUBTITLE: i32 = 1 << 5;
const FLAG_EXPORT: i32 = 1 << 6;
const FLAG_READONLY: i32 = 1 << 7;
const FLAG_BSF: i32 = 1 << 8;
const FLAG_RUNTIME: i32 = 1 << 15;
const FLAG_FILTERING: i32 = 1 << 16;
const FLAG_DEPRECATED: i32 = 1 << 17;
const FLAG_CHILD_CONSTS: i32 = 1 << 18;
const LOG_ERROR: i32 = 16;
const LOG_WARNING: i32 = 24;
const LOG_INFO: i32 = 32;
const LOG_DEBUG: i32 = 48;
#[repr(C)]
struct ClassDef {
    name: *const c_char,
    item: *const c_void,
    options: *const Descriptor,
    version: i32,
    log_offset: i32,
    parent_offset: i32,
    category: i32,
    get_category: *const c_void,
    query: Option<unsafe extern "C" fn(*mut *mut Ranges, *mut c_void, *const c_char, i32) -> i32>,
    child: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void>,
    iterate: Option<unsafe extern "C" fn(*mut *mut c_void) -> *const ClassDef>,
    state_offset: i32,
}
#[repr(C)]
#[derive(Clone, Copy)]
union DefaultValue {
    number: i64,
    real: f64,
    string: *const c_char,
    array: *const ArrayDef,
}
#[repr(C)]
struct ArrayDef {
    initial: *const c_char,
    min: u32,
    max: u32,
    sep: c_char,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Descriptor {
    name: *const c_char,
    help: *const c_char,
    offset: i32,
    kind: i32,
    value: DefaultValue,
    min: f64,
    max: f64,
    flags: i32,
    unit: *const c_char,
}
#[repr(C)]
struct Ranges {
    entries: *mut *mut Range,
    count: i32,
    components: i32,
}
#[repr(C)]
struct Range {
    text: *mut c_char,
    min: f64,
    max: f64,
    cmin: f64,
    cmax: f64,
    is_range: i32,
}

fn checked(n: i32) -> Fallible<()> {
    if n < 0 { Err(n) } else { Ok(()) }
}
fn duplicate(s: &str) -> Fallible<*mut c_char> {
    let s = CString::new(s).map_err(|_| EINVAL)?;
    // SAFETY: 在临时 C 字符串析构前完整复制，返回值可由 av_free 释放。
    let p = unsafe { av_strdup(s.as_ptr()) };
    if p.is_null() { Err(ENOMEM) } else { Ok(p) }
}
unsafe fn class<'a>(obj: *const c_void) -> Option<&'a ClassDef> {
    if obj.is_null() || !obj.cast::<*const ClassDef>().is_aligned() {
        return None;
    }
    // SAFETY: 调用者传入本库的类对象，或遵循 AVClass 声明的对象/模拟对象。
    unsafe { obj.cast::<*const ClassDef>().read_unaligned().as_ref() }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_child_next(obj: *mut c_void, prev: *mut c_void) -> *mut c_void {
    // SAFETY: 回调由调用者提供的类持有，prev 由同一对象上一次迭代返回。
    unsafe {
        class(obj)
            .and_then(|c| c.child)
            .map_or(null_mut(), |f| f(obj, prev))
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_child_class_iterate(
    parent: *const ClassDef,
    iter: *mut *mut c_void,
) -> *const ClassDef {
    if iter.is_null() {
        return null();
    }
    // SAFETY: 迭代槽由调用方持有，按类的回调约定原样传递。
    unsafe {
        parent
            .as_ref()
            .and_then(|c| c.iterate)
            .map_or(null(), |f| f(iter))
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_next(obj: *const c_void, prev: *const Descriptor) -> *const Descriptor {
    // SAFETY: 描述表为调用者提供的有效、空名称结尾数组。先校验游标再前进一项。
    unsafe {
        let Some(c) = class(obj) else { return null() };
        let first = c.options;
        if first.is_null() {
            return null();
        }
        let p = if prev.is_null() {
            first
        } else {
            let delta = prev.addr().wrapping_sub(first.addr());
            if !delta.is_multiple_of(size_of::<Descriptor>())
                || delta >= MAX_OPTIONS * size_of::<Descriptor>()
            {
                return null();
            }
            prev.add(1)
        };
        if (*p).name.is_null() { null() } else { p }
    }
}
unsafe fn descriptors(obj: *const c_void) -> Vec<*const Descriptor> {
    let mut list = vec![];
    let mut p = null();
    for _ in 0..MAX_OPTIONS {
        // SAFETY: 每次只传入同一对象的上次返回值，遇到哨兵立即停止。
        p = unsafe { av_opt_next(obj, p) };
        if p.is_null() {
            break;
        }
        list.push(p);
    }
    list
}
unsafe fn objects(obj: *mut c_void, flags: i32) -> Vec<*mut c_void> {
    if obj.is_null() {
        return vec![];
    }
    let mut all = vec![obj];
    if flags & 3 != 1 {
        return all;
    }
    for i in 0..64 {
        if i >= all.len() {
            break;
        }
        let mut prev = null_mut();
        while all.len() < 64 {
            // SAFETY: 同一对象的迭代使用同一个原始游标，循环子对象只访问一次。
            prev = unsafe { av_opt_child_next(all[i], prev) };
            if prev.is_null() || all.contains(&prev) {
                break;
            }
            all.push(prev)
        }
    }
    all.reverse();
    all
}
// 依照回调顺序深度优先查找。类图可能有环，另对深度和回调次数设置上界。
struct Search<'a> {
    name: &'a CStr,
    unit: Option<&'a CStr>,
    required: i32,
    flags: i32,
    path: [usize; 64],
    budget: usize,
    owner: Option<*mut c_void>,
}
impl Search<'_> {
    unsafe fn find(&mut self, obj: *mut c_void, depth: usize) -> Option<*const Descriptor> {
        // SAFETY: 对象和类由调用方保持有效，模拟对象只读首个类指针，递归返回前子类指针始终在栈上。
        unsafe {
            let c = class(obj)?;
            let fake = self.flags & 2 != 0;
            let id = if fake {
                ptr::from_ref(c).addr()
            } else {
                obj.addr()
            };
            if depth >= self.path.len() || self.path[..depth].contains(&id) {
                return None;
            }
            self.path[depth] = id;
            if self.flags & 1 != 0 {
                let mut cursor = null_mut();
                while self.budget > 0 {
                    self.budget -= 1;
                    let child;
                    let next = if fake {
                        child = av_opt_child_class_iterate(c, &mut cursor);
                        if child.is_null() {
                            break;
                        }
                        ptr::from_ref(&child).cast_mut().cast()
                    } else {
                        cursor = av_opt_child_next(obj, cursor);
                        if cursor.is_null() {
                            break;
                        }
                        cursor
                    };
                    if let Some(found) = self.find(next, depth + 1) {
                        return Some(found);
                    }
                }
            }
            for p in descriptors(obj) {
                let d = &*p;
                if d.flags & self.required == self.required
                    && CStr::from_ptr(d.name) == self.name
                    && match self.unit {
                        None => d.kind != 11,
                        Some(unit) => {
                            d.kind == 11 && !d.unit.is_null() && CStr::from_ptr(d.unit) == unit
                        }
                    }
                {
                    // 递归查找子类时原版不向下传递输出槽，直接查找模拟对象才将它置空。
                    if !fake {
                        self.owner = Some(obj);
                    } else if depth == 0 {
                        self.owner = Some(null_mut());
                    }
                    return Some(p);
                }
            }
            None
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_find2(
    obj: *mut c_void,
    name: *const c_char,
    unit: *const c_char,
    required: i32,
    flags: i32,
    target: *mut *mut c_void,
) -> *const Descriptor {
    if name.is_null() {
        return null();
    }
    // SAFETY: 名称、可选单位和对象树在当前调用有效，模拟对象不回传可写地址。
    unsafe {
        let mut search = Search {
            name: CStr::from_ptr(name),
            unit: (!unit.is_null()).then(|| CStr::from_ptr(unit)),
            required,
            flags,
            path: [0; 64],
            budget: MAX_OPTIONS,
            owner: None,
        };
        let option = search.find(obj, 0).unwrap_or(null());
        if !target.is_null()
            && let Some(owner) = search.owner
        {
            *target = owner;
        }
        option
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_find(
    obj: *mut c_void,
    name: *const c_char,
    unit: *const c_char,
    required: i32,
    flags: i32,
) -> *const Descriptor {
    // SAFETY: 只查询描述符，不取得或修改目标对象。
    unsafe { av_opt_find2(obj, name, unit, required, flags, null_mut()) }
}
unsafe fn locate<'a>(
    obj: *mut c_void,
    name: *const c_char,
    flags: i32,
    write: bool,
) -> Fallible<(&'a Descriptor, *mut c_void, *mut u8)> {
    let mut target = null_mut();
    // SAFETY: 找到的描述符指向目标对象所属的只读类表，offset 按该类声明解释。
    unsafe {
        let d = av_opt_find2(obj, name, null(), 0, flags, &mut target)
            .as_ref()
            .ok_or(NOT_FOUND)?;
        if target.is_null() && flags & 2 == 0 {
            return Err(NOT_FOUND);
        }
        if write && d.flags & FLAG_READONLY != 0 {
            return Err(EINVAL);
        }
        if target.is_null() {
            return Ok((d, target, null_mut()));
        }
        Ok((d, target, d.address(target)?))
    }
}
fn double_to_rational(d: f64) -> Ratio {
    let mut q = crate::utility::av_d2q(d, 1 << 24);
    if (q.num == 0 || q.den == 0) && d != 0.0 {
        q = crate::utility::av_d2q(d, i32::MAX);
    }
    Ratio {
        num: q.num,
        den: q.den,
    }
}
fn format_duration(mut d: i64) -> String {
    let mut out = String::new();
    if d < 0 && d != i64::MIN {
        out.push('-');
        d = -d;
    }
    if d == i64::MAX {
        out.push_str("INT64_MAX");
    } else if d == i64::MIN {
        out.push_str("INT64_MIN");
    } else {
        let mut body = if d > 3600 * 1_000_000 {
            format!(
                "{}:{:02}:{:02}.{:06}",
                d / 3_600_000_000,
                (d / 60_000_000) % 60,
                (d / 1_000_000) % 60,
                d % 1_000_000
            )
        } else if d > 60 * 1_000_000 {
            format!(
                "{}:{:02}.{:06}",
                d / 60_000_000,
                (d / 1_000_000) % 60,
                d % 1_000_000
            )
        } else {
            format!("{}.{:06}", d / 1_000_000, d % 1_000_000)
        };
        while body.ends_with('0') {
            body.pop();
        }
        if body.ends_with('.') {
            body.pop();
        }
        out.push_str(&body);
    }
    out
}
const C_SPACE: [char; 6] = [' ', '\t', '\n', '\r', '\x0b', '\x0c'];
fn parse_c_int(s: &str) -> Option<(i32, &str)> {
    let s = s.trim_start_matches(C_SPACE);
    let mut i = usize::from(s.starts_with(['+', '-']));
    let start = i;
    while s.as_bytes().get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    if i == start {
        return None;
    }
    let val = s[..i].parse::<i32>().ok()?;
    Some((val, &s[i..]))
}
fn parse_c_int_ratio(s: &str) -> Option<(i32, i32)> {
    let (num, rest) = parse_c_int(s)?;
    let rest = rest.strip_prefix([':', '/'])?;
    let (den, tail) = parse_c_int(rest)?;
    tail.is_empty().then_some((num, den))
}
fn parse_c_strtol(s: &str) -> Option<i64> {
    let s = s.trim_start_matches(C_SPACE);
    let (neg, s) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    if s.is_empty() {
        return None;
    }
    let (radix, digits) = if let Some(r) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        (16, r)
    } else if s.starts_with('0') && s.len() > 1 {
        (8, &s[1..])
    } else {
        (10, s)
    };
    if digits.is_empty() {
        return None;
    }
    let mag = u64::from_str_radix(digits, radix).ok()?;
    if neg {
        if mag == (i64::MAX as u64) + 1 {
            Some(i64::MIN)
        } else {
            i64::try_from(mag).ok().map(|v| -v)
        }
    } else {
        i64::try_from(mag).ok()
    }
}
fn parse_bool(s: &str) -> Option<i32> {
    if s == "auto" {
        return Some(-1);
    }
    if matches!(
        s.to_ascii_lowercase().as_str(),
        "true" | "y" | "yes" | "enable" | "enabled" | "on"
    ) {
        return Some(1);
    }
    if matches!(
        s.to_ascii_lowercase().as_str(),
        "false" | "n" | "no" | "disable" | "disabled" | "off"
    ) {
        return Some(0);
    }
    let (n, tail) = parse_c_int(s)?;
    tail.is_empty().then_some(n)
}
unsafe fn set_decimal_integer(d: &Descriptor, kind: i32, s: &str, p: *mut u8) -> bool {
    let s = s.trim_start_matches(C_SPACE);
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    if !rest.as_bytes().first().is_some_and(u8::is_ascii_digit) || (neg && kind == 10) {
        return false;
    }
    let mut u = 0u64;
    let mut i = 0usize;
    let bytes = rest.as_bytes();
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        let digit = u64::from(bytes[i] - b'0');
        if u > (u64::MAX - digit) / 10 {
            return false;
        }
        u = u * 10 + digit;
        i += 1;
    }
    let tail = rest[i..].trim_start_matches(C_SPACE);
    if !tail.is_empty() || (kind == 3 && u > (i64::MAX as u64) + u64::from(neg)) {
        return false;
    }
    const TWO64: f64 = 18446744073709551616.0;
    let (min, max) = if neg {
        (-d.max, -d.min)
    } else {
        (d.min, d.max)
    };
    if (min > 0.0 && (min >= TWO64 || u < min.ceil() as u64))
        || max < 0.0
        || (max < TWO64 && u > max as u64)
    {
        return false;
    }
    if !p.is_null() {
        let stored = if neg { u.wrapping_neg() } else { u };
        // SAFETY: 调用方保证 p 对 INT64/UINT64 指向 8 字节可写字段。
        unsafe { p.cast::<u64>().write_unaligned(stored) };
    }
    true
}
unsafe fn log_parse_error(
    logctx: *mut c_void,
    name: *const c_char,
    val: &str,
    kind_desc: Option<&CStr>,
) {
    let Ok(val_c) = CString::new(val) else {
        return;
    };
    // SAFETY: name 来自只读 AVOption 描述符，val_c 和 kind_desc 均为有效 C 字符串。
    unsafe {
        if let Some(desc) = kind_desc {
            av_log(
                logctx,
                LOG_ERROR,
                c"Unable to parse \"%s\" option value \"%s\" as %s\n".as_ptr(),
                name,
                val_c.as_ptr(),
                desc.as_ptr(),
            );
        } else {
            av_log(
                logctx,
                LOG_ERROR,
                c"Unable to parse \"%s\" option value \"%s\"\n".as_ptr(),
                name,
                val_c.as_ptr(),
            );
        }
    }
}
impl Descriptor {
    fn address(&self, obj: *mut c_void) -> Fallible<*mut u8> {
        if obj.is_null() || self.kind == 11 || !(8..=1 << 24).contains(&self.offset) {
            return Err(EINVAL);
        }
        let p = obj.cast::<u8>().wrapping_add(self.offset as usize);
        if p.addr() <= obj.addr()
            || p.addr().checked_add(24).is_none()
            || ((self.kind & ARRAY != 0 || matches!(self.kind, 6 | 8 | 9 | 19))
                && !p.cast::<*mut c_void>().is_aligned())
        {
            return Err(EINVAL);
        }
        Ok(p)
    }
    fn size(&self) -> Fallible<usize> {
        match self.kind {
            1 | 2 | 5 | 13 | 14 | 17 | 18 | 20 => Ok(4),
            3 | 4 | 6 | 7 | 9 | 10 | 12 | 15 | 16 => Ok(8),
            19 => Ok(size_of::<ChannelLayout>()),
            _ => Err(EINVAL),
        }
    }
    fn base_kind(&self) -> i32 {
        self.kind & !ARRAY
    }
    unsafe fn default_numval(&self) -> f64 {
        // SAFETY: 联合体的活动字段由 AVOption.type 唯一确定。
        unsafe {
            if matches!(self.base_kind(), 1 | 2 | 3 | 10 | 11 | 20) {
                self.value.number as f64
            } else {
                self.value.real
            }
        }
    }
    unsafe fn write_number(
        &self,
        obj: *mut c_void,
        p: *mut u8,
        num: f64,
        den: i32,
        intnum: i64,
        ignore_range: bool,
    ) -> Fallible<()> {
        let kind = self.base_kind();
        let logctx = if p.is_null() { null_mut() } else { obj };
        let den_f = f64::from(den);
        let prod = num * (intnum as f64);
        if !ignore_range
            && kind != 1
            && (den == 0 || prod.is_nan() || self.max * den_f < prod || self.min * den_f > prod)
        {
            let shown = if den != 0 {
                prod / den_f
            } else if num != 0.0 && intnum != 0 {
                f64::INFINITY
            } else {
                f64::NAN
            };
            // SAFETY: 格式串与实参类型 (double, const char*, double, double) 一一对应。
            unsafe {
                av_log(
                    obj,
                    LOG_ERROR,
                    c"Value %f for parameter '%s' out of range [%g - %g]\n".as_ptr(),
                    shown,
                    self.name,
                    self.min,
                    self.max,
                );
            }
            return Err(RANGE);
        }
        if !ignore_range && kind == 1 {
            let v = prod / den_f;
            let invalid = !v.is_finite()
                || v < -1.5
                || v > f64::from(u32::MAX) + 0.5
                || (((v * 256.0).round_ties_even() as i64) & 255) != 0;
            if invalid {
                // SAFETY: 格式串与实参类型 (double, const char*) 一一对应。
                unsafe {
                    av_log(
                        logctx,
                        LOG_ERROR,
                        c"Value %f for parameter '%s' is not a valid set of 32bit integer flags\n"
                            .as_ptr(),
                        v,
                        self.name,
                    );
                }
                return Err(RANGE);
            }
        }
        if p.is_null() {
            return Ok(());
        }
        // SAFETY: p 指向描述符对应类型的字段首地址，调用方保证可写。
        unsafe {
            match kind {
                1 | 2 | 13 | 14 | 18 | 20 => {
                    let v = ((num / den_f).round_ties_even() as i64).wrapping_mul(intnum) as i32;
                    p.cast::<i32>().write_unaligned(v);
                }
                3 | 16 => {
                    let d = num / den_f;
                    let v = if intnum == 1 && d == i64::MAX as f64 {
                        i64::MAX
                    } else {
                        (d.round_ties_even() as i64).wrapping_mul(intnum)
                    };
                    p.cast::<i64>().write_unaligned(v);
                }
                10 => {
                    const TWO63: f64 = 9223372036854775808.0;
                    const TWO64: f64 = 18446744073709551616.0;
                    let d = num / den_f;
                    let v = if intnum == 1 && d == TWO64 {
                        u64::MAX
                    } else if d > TWO63 {
                        ((d - TWO63).round_ties_even() as i64 as u64)
                            .wrapping_add(1u64 << 63)
                            .wrapping_mul(intnum as u64)
                    } else {
                        (d.round_ties_even() as i64).wrapping_mul(intnum) as u64
                    };
                    p.cast::<u64>().write_unaligned(v);
                }
                5 => p.cast::<f32>().write_unaligned((prod / den_f) as f32),
                4 => p.cast::<f64>().write_unaligned(prod / den_f),
                7 | 15 => {
                    let q = if f64::from(num as i32) == num {
                        Ratio {
                            num: (num as i64).wrapping_mul(intnum) as i32,
                            den,
                        }
                    } else {
                        double_to_rational(prod / den_f)
                    };
                    p.cast::<Ratio>().write_unaligned(q);
                }
                _ => return Err(EINVAL),
            }
        }
        Ok(())
    }
    unsafe fn check_range(&self, obj: *mut c_void, from: *const u8) -> Fallible<()> {
        let kind = self.base_kind();
        if kind == 1 {
            return Ok(());
        }
        // SAFETY: from 指向对应数值类型字段。
        let (num, den, intnum) = unsafe {
            match kind {
                2 | 13 | 14 | 18 => (1.0, 1, i64::from(from.cast::<i32>().read_unaligned())),
                20 => (1.0, 1, i64::from(from.cast::<u32>().read_unaligned())),
                3 | 16 => (1.0, 1, from.cast::<i64>().read_unaligned()),
                10 => (from.cast::<u64>().read_unaligned() as f64, 1, 1),
                4 => (from.cast::<f64>().read_unaligned(), 1, 1),
                5 => (f64::from(from.cast::<f32>().read_unaligned()), 1, 1),
                7 | 15 => {
                    let q = from.cast::<Ratio>().read_unaligned();
                    (1.0, q.den, i64::from(q.num))
                }
                _ => return Ok(()),
            }
        };
        // SAFETY: 只做范围检查不写入目标。
        unsafe { self.write_number(obj, null_mut(), num, den, intnum, false) }
    }
    unsafe fn set_string_number(
        &self,
        obj: *mut c_void,
        target: *mut c_void,
        p: *mut u8,
        mut val: &str,
    ) -> Fallible<()> {
        let kind = self.base_kind();
        let logctx = if p.is_null() { null_mut() } else { obj };
        if matches!(kind, 7 | 15)
            && let Some((num, den)) = parse_c_int_ratio(val)
        {
            // SAFETY: p 指向有理数字段，与上游一致失败时再回退到表达式求值。
            if unsafe { self.write_number(obj, p, 1.0, den, i64::from(num), false) }.is_ok() {
                return Ok(());
            }
        }
        loop {
            let mut cmd = 0u8;
            let (token, rest) = if kind == 1 {
                if let Some(r) = val.strip_prefix('+') {
                    cmd = b'+';
                    val = r;
                } else if let Some(r) = val.strip_prefix('-') {
                    cmd = b'-';
                    val = r;
                }
                let end = val.find(['+', '-']).unwrap_or(val.len());
                (&val[..end], &val[end..])
            } else {
                (val, "")
            };
            let search_flags = i32::from(self.flags & FLAG_CHILD_CONSTS != 0);
            // SAFETY: target 为目标对象，unit/token 在当前调用期间有效。
            let named = unsafe {
                CString::new(token).ok().and_then(|c| {
                    av_opt_find(target, c.as_ptr(), self.unit, 0, search_flags)
                        .as_ref()
                        .filter(|o| o.kind == 11)
                })
            };
            let mut d = if let Some(o_named) = named {
                if o_named.flags & FLAG_DEPRECATED != 0 {
                    // SAFETY: o_named.name 和 help 为只读 C 字符串。
                    unsafe {
                        av_log(
                            logctx,
                            LOG_WARNING,
                            c"The \"%s\" option is deprecated: %s\n".as_ptr(),
                            o_named.name,
                            o_named.help,
                        );
                    }
                }
                // SAFETY: 命名常量读取 default_val.i64。
                unsafe { o_named.default_numval() }
            } else {
                // SAFETY: 仅 INT64/UINT64 的纯十进制字面量直接按无损整数范围校验写入。
                if matches!(kind, 3 | 10) && unsafe { set_decimal_integer(self, kind, val, p) } {
                    return Ok(());
                }
                let mut names: Vec<&str> = Vec::new();
                let mut values: Vec<f64> = Vec::new();
                if !self.unit.is_null() {
                    // SAFETY: 遍历同一 unit 下的 AV_OPT_TYPE_CONST 常量。
                    unsafe {
                        let unit = CStr::from_ptr(self.unit);
                        for item in descriptors(target) {
                            let o = &*item;
                            if o.kind == 11 && !o.unit.is_null() && CStr::from_ptr(o.unit) == unit {
                                if names.len() + 6 >= 64 {
                                    break;
                                }
                                if let Ok(n) = text(o.name) {
                                    names.push(n);
                                    values.push(o.default_numval());
                                }
                            }
                        }
                    }
                }
                // SAFETY: 读取当前选项默认数值。
                let def = unsafe { self.default_numval() };
                names.extend_from_slice(&["default", "max", "min", "none", "all"]);
                values.extend_from_slice(&[def, self.max, self.min, 0.0, -1.0]);
                // SAFETY: names 与 values 等长，obj 为日志上下文。
                match unsafe { crate::eval::eval_logged(token, &names, &values, 0, obj) } {
                    Ok(v) => v,
                    Err(e) => {
                        // SAFETY: 记录原版解析失败消息。
                        unsafe { log_parse_error(logctx, self.name, val, None) };
                        return Err(e);
                    }
                }
            };
            if kind == 1 && !p.is_null() {
                let mut operand = 0u32;
                if cmd != 0 {
                    // SAFETY: 先验证操作数为合法 32 位整数标志，失败不修改原字段。
                    unsafe {
                        self.write_number(obj, ptr::from_mut(&mut operand).cast(), d, 1, 1, false)?;
                    }
                    // SAFETY: p 指向 FLAGS 的 32 位无符号整型字段。
                    let current = unsafe { p.cast::<u32>().read_unaligned() };
                    d = if cmd == b'+' {
                        f64::from(current | operand)
                    } else {
                        f64::from(current & !operand)
                    };
                }
            }
            // SAFETY: 将最终数值校验并写入字段 p。
            unsafe { self.write_number(obj, p, d, 1, 1, false)? };
            if kind != 1 || rest.is_empty() {
                return Ok(());
            }
            val = rest;
        }
    }
    unsafe fn set_string_fmt(
        &self,
        obj: *mut c_void,
        p: *mut u8,
        s: Option<&str>,
        fmt_nb: usize,
        desc: &CStr,
    ) -> Fallible<()> {
        let logctx = if p.is_null() { null_mut() } else { obj };
        let kind = self.base_kind();
        let fmt = match s {
            None | Some("none") => -1,
            Some(val) => {
                let by_name = CString::new(val).ok().map_or(-1, |c| {
                    // SAFETY: c 为有效 C 字符串。
                    unsafe {
                        if kind == 13 {
                            av_get_pix_fmt(c.as_ptr())
                        } else {
                            av_get_sample_fmt(c.as_ptr())
                        }
                    }
                });
                if by_name != -1 {
                    by_name
                } else if let Some(n) = parse_c_strtol(val)
                    && (n as u64) < fmt_nb as u64
                {
                    n as i32
                } else {
                    // SAFETY: 输出原版格式解析失败日志。
                    unsafe { log_parse_error(logctx, self.name, val, Some(desc)) };
                    return Err(EINVAL);
                }
            }
        };
        let mut min = self.min.max(-1.0) as i32;
        let mut max = self.max.min((fmt_nb - 1) as f64) as i32;
        if min == 0 && max == 0 {
            min = -1;
            max = (fmt_nb - 1) as i32;
        }
        if fmt < min || fmt > max {
            // SAFETY: 实参类型与格式串完全对应。
            unsafe {
                av_log(
                    logctx,
                    LOG_ERROR,
                    c"Value %d for parameter '%s' out of %s format range [%d - %d]\n".as_ptr(),
                    fmt,
                    self.name,
                    desc.as_ptr(),
                    min,
                    max,
                );
            }
            return Err(RANGE);
        }
        if !p.is_null() {
            // SAFETY: p 指向 4 字节枚举字段。
            unsafe { p.cast::<i32>().write_unaligned(fmt) };
        }
        Ok(())
    }
    unsafe fn write(
        &self,
        obj: *mut c_void,
        target: *mut c_void,
        p: *mut u8,
        s: &str,
    ) -> Fallible<()> {
        let logctx = if p.is_null() { null_mut() } else { obj };
        // SAFETY: p 是该描述符对应字段的首地址，调用方保证字段大小、生命周期和独占写入。
        unsafe {
            match self.kind {
                k if k & ARRAY != 0 => arrays::parse(self, obj, target, p, s)?,
                6 => {
                    if !p.is_null() {
                        let value = duplicate(s)?;
                        let old = p.cast::<*mut c_char>().replace(value);
                        av_free(old.cast());
                    }
                }
                7 => self.set_string_number(obj, target, p, s)?,
                15 => {
                    let rate = match crate::eval::video_rate_logged(s, true) {
                        Ok(rate) => rate,
                        Err(e) => {
                            log_parse_error(logctx, self.name, s, Some(c"video rate"));
                            return Err(e);
                        }
                    };
                    self.write_number(obj, p, 1.0, rate.den, i64::from(rate.num), false)?;
                }
                8 => {
                    if !p.is_null() {
                        self.clear(p);
                    }
                    if s.is_empty() {
                        return Ok(());
                    }
                    if !s.len().is_multiple_of(2) || !s.is_ascii() {
                        return Err(EINVAL);
                    }
                    let data = (0..s.len())
                        .step_by(2)
                        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| EINVAL))
                        .collect::<Fallible<Vec<_>>>()?;
                    if !p.is_null() {
                        binary(p, &data)?;
                    }
                }
                9 => {
                    let mut copy = null_mut();
                    let value = CString::new(s).map_err(|_| EINVAL)?;
                    let ret = av_dict_parse_string(
                        &mut copy,
                        value.as_ptr(),
                        c"=".as_ptr(),
                        c":".as_ptr(),
                        0,
                    );
                    if ret < 0 {
                        av_dict_free(&mut copy);
                        return Err(ret);
                    }
                    if p.is_null() {
                        av_dict_free(&mut copy);
                    } else {
                        av_dict_free(p.cast());
                        p.cast::<*mut Dict>().write(copy);
                    }
                }
                12 => {
                    let (w, h) = if s == "none" {
                        (0, 0)
                    } else if let Some(size) = crate::avformat::video_size(s) {
                        size
                    } else {
                        log_parse_error(logctx, self.name, s, Some(c"image size"));
                        return Err(EINVAL);
                    };
                    if !p.is_null() {
                        p.cast::<[i32; 2]>().write_unaligned([w, h]);
                    }
                }
                13 => self.set_string_fmt(obj, p, Some(s), PIX_FMT_COUNT, c"pixel format")?,
                14 => self.set_string_fmt(obj, p, Some(s), SAMPLE_FMT_COUNT, c"sample format")?,
                16 => {
                    let usecs = match crate::eval::duration(s) {
                        Ok(v) => v,
                        Err(e) => {
                            log_parse_error(logctx, self.name, s, Some(c"duration"));
                            return Err(e);
                        }
                    };
                    if (usecs as f64) < self.min || (usecs as f64) > self.max {
                        av_log(
                            logctx,
                            LOG_ERROR,
                            c"Value %f for parameter '%s' out of range [%g - %g]\n".as_ptr(),
                            usecs as f64 / 1_000_000.0,
                            self.name,
                            self.min / 1_000_000.0,
                            self.max / 1_000_000.0,
                        );
                        return Err(RANGE);
                    }
                    if !p.is_null() {
                        p.cast::<i64>().write_unaligned(usecs);
                    }
                }
                17 => {
                    let Some(value) = crate::convert::parse_color(s) else {
                        log_parse_error(logctx, self.name, s, Some(c"color"));
                        return Err(EINVAL);
                    };
                    if !p.is_null() {
                        p.cast::<[u8; 4]>().write_unaligned(value);
                    }
                }
                18 => {
                    let Some(n) = parse_bool(s)
                        .filter(|&v| f64::from(v) >= self.min && f64::from(v) <= self.max)
                    else {
                        log_parse_error(logctx, self.name, s, Some(c"boolean"));
                        return Err(EINVAL);
                    };
                    if !p.is_null() {
                        p.cast::<i32>().write_unaligned(n);
                    }
                }
                19 => {
                    let mut layout: ChannelLayout = std::mem::zeroed();
                    let value = CString::new(s).map_err(|_| EINVAL)?;
                    let ret = av_channel_layout_from_string(&mut layout, value.as_ptr());
                    if ret < 0 {
                        av_channel_layout_uninit(&mut layout);
                        log_parse_error(logctx, self.name, s, Some(c"channel layout"));
                        return Err(EINVAL);
                    }
                    if p.is_null() {
                        av_channel_layout_uninit(&mut layout);
                    } else {
                        av_channel_layout_uninit(p.cast());
                        p.cast::<ChannelLayout>().write(layout);
                    }
                }
                1 | 2 | 3 | 4 | 5 | 10 | 20 => self.set_string_number(obj, target, p, s)?,
                _ => return Err(EINVAL),
            }
            Ok(())
        }
    }
    unsafe fn read(&self, p: *const u8) -> Fallible<String> {
        // SAFETY: 描述符保证只读对应类型的字段。所有字符串均在原值释放前复制。
        unsafe {
            Ok(match self.kind {
                k if k & ARRAY != 0 => arrays::format(self, p)?,
                1 => format!("0x{:08X}", p.cast::<u32>().read_unaligned()),
                2 => p.cast::<i32>().read_unaligned().to_string(),
                13 | 14 => {
                    let format = p.cast::<i32>().read_unaligned();
                    let name = if self.kind == 13 {
                        crate::convert::image::av_get_pix_fmt_name(format)
                    } else {
                        av_get_sample_fmt_name(format)
                    };
                    if name.is_null() {
                        "none".into()
                    } else {
                        text(name)?.to_owned()
                    }
                }
                18 => match p.cast::<i32>().read_unaligned() {
                    0 => "false",
                    1 => "true",
                    _ => "auto",
                }
                .into(),
                3 => p.cast::<i64>().read_unaligned().to_string(),
                16 => format_duration(p.cast::<i64>().read_unaligned()),
                10 => p.cast::<u64>().read_unaligned().to_string(),
                20 => p.cast::<u32>().read_unaligned().to_string(),
                4 => format!("{:.6}", p.cast::<f64>().read_unaligned()),
                5 => format!("{:.6}", p.cast::<f32>().read_unaligned()),
                6 => text(p.cast::<*const c_char>().read_unaligned())?.to_owned(),
                7 | 15 => {
                    let q = p.cast::<Ratio>().read_unaligned();
                    format!("{}/{}", q.num, q.den)
                }
                8 => {
                    let len = p.add(8).cast::<i32>().read_unaligned();
                    let data = p.cast::<*const u8>().read_unaligned();
                    if !(0..=1 << 24).contains(&len) || (len > 0 && data.is_null()) {
                        return Err(EINVAL);
                    }
                    (0..len as usize)
                        .map(|i| format!("{:02X}", *data.add(i)))
                        .collect()
                }
                9 => {
                    let mut value = null_mut();
                    checked(av_dict_get_string(
                        *p.cast::<*const Dict>(),
                        &mut value,
                        61,
                        58,
                    ))?;
                    let s = text(value).map(str::to_owned);
                    av_free(value.cast());
                    s?
                }
                12 => {
                    let [w, h] = p.cast::<[i32; 2]>().read_unaligned();
                    format!("{w}x{h}")
                }
                17 => format!(
                    "0x{:08x}",
                    u32::from_be_bytes(p.cast::<[u8; 4]>().read_unaligned())
                ),
                19 => {
                    let mut b = [0; 1024];
                    let n = av_channel_layout_describe(p.cast(), b.as_mut_ptr(), b.len());
                    if n < 0 || n as usize > b.len() {
                        return Err(EINVAL);
                    }
                    text(b.as_ptr())?.to_owned()
                }
                _ => return Err(EINVAL),
            })
        }
    }
    unsafe fn clear(&self, p: *mut u8) {
        // SAFETY: 仅对当前类型拥有的引用执行析构，清空槽位确保多次释放安全。
        unsafe {
            match self.kind {
                k if k & ARRAY != 0 => arrays::free(self, p),
                6 | 8 => {
                    av_free(p.cast::<*mut c_void>().replace(null_mut()));
                    if self.kind == 8 {
                        p.add(8).cast::<i32>().write_unaligned(0)
                    }
                }
                9 => av_dict_free(p.cast()),
                19 => av_channel_layout_uninit(p.cast()),
                _ => {}
            }
        }
    }
}
pub(super) unsafe fn set(
    obj: *mut c_void,
    name: *const c_char,
    value: &str,
    flags: i32,
) -> Fallible<()> {
    // SAFETY: 查找成功后按描述符解释字段，调用者独占对象。
    unsafe {
        let (d, target, p) = locate(obj, name, flags, true)?;
        d.write(obj, target, p, value)
    }
}
pub(super) unsafe fn set_number(
    obj: *mut c_void,
    name: *const c_char,
    num: f64,
    den: i32,
    intnum: i64,
    flags: i32,
    require_type: i32,
) -> Fallible<()> {
    // SAFETY: 查找到目标描述符后按数值写入，必要时校验精确类型。
    unsafe {
        let (d, _, p) = locate(obj, name, flags, true)?;
        if require_type != 0 && d.kind != require_type {
            return Err(EINVAL);
        }
        d.write_number(obj, p, num, den, intnum, false)
    }
}
pub(super) unsafe fn set_image_size(
    obj: *mut c_void,
    name: *const c_char,
    w: i32,
    h: i32,
    flags: i32,
) -> Fallible<()> {
    // SAFETY: 校验目标字段类型为 IMAGE_SIZE 后直接写入宽高。
    unsafe {
        let (d, _, p) = locate(obj, name, flags, true)?;
        if d.kind != 12 {
            return Err(EINVAL);
        }
        if w < 0 || h < 0 {
            let logctx = if p.is_null() { null_mut() } else { obj };
            av_log(
                logctx,
                LOG_ERROR,
                c"Invalid negative size value %dx%d for size '%s'\n".as_ptr(),
                w,
                h,
                d.name,
            );
            return Err(EINVAL);
        }
        if !p.is_null() {
            p.cast::<[i32; 2]>().write_unaligned([w, h]);
        }
        Ok(())
    }
}
pub(crate) unsafe fn set_format(
    obj: *mut c_void,
    name: *const c_char,
    fmt: i32,
    flags: i32,
    kind: i32,
) -> Fallible<()> {
    let (fmt_nb, desc) = if kind == 13 {
        (PIX_FMT_COUNT, c"pixel")
    } else {
        (SAMPLE_FMT_COUNT, c"sample")
    };
    // SAFETY: 确认类型匹配后直接核对格式范围并写入枚举值。
    unsafe {
        let (d, _, p) = locate(obj, name, flags, true)?;
        if d.kind != kind {
            return Err(EINVAL);
        }
        let min = d.min.max(-1.0) as i32;
        let max = d.max.min((fmt_nb - 1) as f64) as i32;
        if fmt < min || fmt > max {
            let logctx = if p.is_null() { null_mut() } else { obj };
            av_log(
                logctx,
                LOG_ERROR,
                c"Value %d for parameter '%s' out of %s format range [%d - %d]\n".as_ptr(),
                fmt,
                name,
                desc.as_ptr(),
                min,
                max,
            );
            return Err(RANGE);
        }
        if !p.is_null() {
            p.cast::<i32>().write_unaligned(fmt);
        }
        Ok(())
    }
}
pub(crate) unsafe fn get_sample_fmt(
    obj: *const c_void,
    name: *const c_char,
    flags: i32,
) -> Fallible<i32> {
    // SAFETY: 校验目标类型为 SAMPLE_FMT 后读取枚举值。
    unsafe {
        let (d, _, p) = locate(obj.cast_mut(), name, flags, false)?;
        if d.kind != 14 || p.is_null() {
            return Err(EINVAL);
        }
        Ok(p.cast::<i32>().read_unaligned())
    }
}
pub(crate) unsafe fn set_chlayout(
    obj: *mut c_void,
    name: *const c_char,
    layout: *const ChannelLayout,
    flags: i32,
) -> Fallible<()> {
    // SAFETY: 校验目标字段为 CHLAYOUT，再通过 av_channel_layout_copy 深复制。
    unsafe {
        let (d, _, p) = locate(obj, name, flags, true)?;
        if d.kind != 19 || layout.is_null() {
            return Err(EINVAL);
        }
        if !p.is_null() {
            checked(av_channel_layout_copy(p.cast(), layout))?;
        }
        Ok(())
    }
}
pub(crate) unsafe fn get_chlayout(
    obj: *const c_void,
    name: *const c_char,
    flags: i32,
    out: *mut ChannelLayout,
) -> Fallible<()> {
    // SAFETY: 校验目标字段为 CHLAYOUT，复制到调用者提供的布局结构。
    unsafe {
        let (d, _, p) = locate(obj.cast_mut(), name, flags, false)?;
        if d.kind != 19 || p.is_null() || out.is_null() {
            return Err(EINVAL);
        }
        checked(av_channel_layout_copy(out, p.cast()))
    }
}
pub(super) unsafe fn get(obj: *const c_void, name: *const c_char, flags: i32) -> Fallible<String> {
    // SAFETY: 查询只读字段，不保存对象和名称指针。
    unsafe {
        let (d, _, p) = locate(obj.cast_mut(), name, flags, false)?;
        if p.is_null() {
            return Err(NOT_FOUND);
        }
        d.read(p)
    }
}
unsafe fn binary(p: *mut u8, bytes: &[u8]) -> Fallible<()> {
    if bytes.len() > crate::limits::memory_bytes() / 8 || bytes.len() > i32::MAX as usize {
        return Err(ENOMEM);
    }
    let new = if bytes.is_empty() {
        null_mut()
    } else {
        av_mallocz(bytes.len())
    };
    if new.is_null() && !bytes.is_empty() {
        return Err(ENOMEM);
    }
    // SAFETY: 字段为指针紧跟 int 字节数。复制完毕后才丢弃原有分配。
    unsafe {
        if !bytes.is_empty() {
            ptr::copy_nonoverlapping(bytes.as_ptr(), new.cast(), bytes.len())
        }
        av_free(p.cast::<*mut c_void>().replace(new));
        p.add(8).cast::<i32>().write_unaligned(bytes.len() as i32)
    }
    Ok(())
}
pub(super) unsafe fn set_binary(
    obj: *mut c_void,
    name: *const c_char,
    value: *const u8,
    size: i32,
    flags: i32,
) -> Fallible<()> {
    // SAFETY: 仅在用户提供非负长度和有效二进制输入时读取对应字节。
    unsafe {
        let (d, _, p) = locate(obj, name, flags, true)?;
        if d.kind != 8 || size < 0 || (size > 0 && value.is_null()) {
            return Err(EINVAL);
        }
        if p.is_null() {
            return Ok(());
        }
        binary(
            p,
            if size == 0 {
                &[]
            } else {
                std::slice::from_raw_parts(value, size as usize)
            },
        )
    }
}

// 保留字段原值，避免大整数经浮点中转精度丢失，也避免将格式名称重新解析为枚举。
pub(super) enum Number {
    Integer(i64),
    Float(f64),
    Rational(Ratio),
    Pixel(i32),
}
impl Number {
    pub(super) fn integer(self) -> i64 {
        match self {
            Self::Integer(v) => v,
            other => other.real() as i64,
        }
    }
    pub(super) fn real(self) -> f64 {
        match self {
            Self::Integer(v) => v as f64,
            Self::Float(v) => v,
            Self::Rational(q) => f64::from(q.num) / f64::from(q.den),
            Self::Pixel(v) => f64::from(v),
        }
    }
    pub(super) fn rational(self) -> Ratio {
        match self {
            Self::Rational(q) => q,
            Self::Integer(v) if i32::try_from(v).is_ok() => Ratio {
                num: v as i32,
                den: 1,
            },
            other => {
                let value = other.real();
                let mut q = crate::utility::av_d2q(value, 1 << 24);
                if (q.num == 0 || q.den == 0) && value != 0.0 {
                    q = crate::utility::av_d2q(value, i32::MAX);
                }
                Ratio {
                    num: q.num,
                    den: q.den,
                }
            }
        }
    }
}
pub(super) unsafe fn numeric(
    obj: *const c_void,
    name: *const c_char,
    flags: i32,
) -> Fallible<Number> {
    // SAFETY: 只按查找得到的描述符类型读取字段，未支持的类型不解引用。
    unsafe {
        let (d, _, p) = locate(obj.cast_mut(), name, flags, false)?;
        if p.is_null() {
            return Err(NOT_FOUND);
        }
        Ok(match d.kind {
            1 | 20 => Number::Integer(i64::from(p.cast::<u32>().read_unaligned())),
            2 | 14 | 18 => Number::Integer(i64::from(p.cast::<i32>().read_unaligned())),
            3 | 10 | 16 => Number::Integer(p.cast::<i64>().read_unaligned()),
            4 => Number::Float(p.cast::<f64>().read_unaligned()),
            5 => Number::Float(f64::from(p.cast::<f32>().read_unaligned())),
            7 => Number::Rational(p.cast::<Ratio>().read_unaligned()),
            13 => Number::Pixel(p.cast::<i32>().read_unaligned()),
            // 9.1 的 get_video_rate 沿用 get_q 的数值读取路径，不接受 VIDEO_RATE 字段。
            _ => return Err(EINVAL),
        })
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_defaults2(obj: *mut c_void, mask: i32, flags: i32) {
    // SAFETY: 原接口要求动态字段初始为空或持有可由 av_free 释放的值。
    unsafe {
        for d in descriptors(obj) {
            let d = &*d;
            if d.flags & mask != flags || d.flags & FLAG_READONLY != 0 {
                continue;
            }
            let Ok(p) = d.address(obj) else { continue };
            if d.kind & ARRAY != 0 {
                if let Some(arr) = d.value.array.as_ref()
                    && !arr.initial.is_null()
                    && let Ok(s) = text(arr.initial)
                {
                    let _ = arrays::parse(d, obj, obj, p, s);
                }
                continue;
            }
            match d.kind {
                11 => {}
                1 | 2 | 3 | 10 | 13 | 14 | 16 | 18 | 20 => {
                    let _ = d.write_number(obj, p, 1.0, 1, d.value.number, true);
                }
                4 | 5 => {
                    let _ = d.write_number(obj, p, d.value.real, 1, 1, true);
                }
                7 => {
                    let q = crate::utility::av_d2q(d.value.real, i32::MAX);
                    let _ = d.write_number(obj, p, 1.0, q.den, i64::from(q.num), true);
                }
                6 | 8 | 9 | 19 => {
                    if d.value.string.is_null() {
                        d.clear(p);
                    } else if let Ok(s) = text(d.value.string) {
                        let _ = d.write(obj, obj, p, s);
                    }
                }
                12 => {
                    if d.value.string.is_null() {
                        p.cast::<[i32; 2]>().write_unaligned([0, 0]);
                    } else if let Ok(s) = text(d.value.string) {
                        let _ = d.write(obj, obj, p, s);
                    }
                }
                15 => {
                    if !d.value.string.is_null()
                        && let Ok(s) = text(d.value.string)
                        && let Ok(rate) = crate::eval::video_rate(s)
                    {
                        p.cast::<Ratio>().write_unaligned(Ratio {
                            num: rate.num,
                            den: rate.den,
                        });
                    }
                }
                17 => {
                    if !d.value.string.is_null()
                        && let Ok(s) = text(d.value.string)
                    {
                        let _ = d.write(obj, obj, p, s);
                    }
                }
                _ => {}
            }
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_defaults(obj: *mut c_void) {
    // SAFETY: 对同一个独占对象初始化所有可写默认值。
    unsafe { av_opt_set_defaults2(obj, 0, 0) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_free(obj: *mut c_void) {
    // SAFETY: 仅销毁对象所拥有的动态字段，宿主对象由外部调用者管理。
    unsafe {
        for d in descriptors(obj) {
            if let Ok(p) = (*d).address(obj) {
                (*d).clear(p)
            }
        }
    }
}

// 调用方可以先 av_memdup 整个对象，再调用 av_opt_copy。此时两个对象的动态字段
// 暂时共用一份分配，所有权仍属于源对象。必须先解除所有别名，再进行任何可能失败的
// 分配，否则中途返回后释放目标对象会误释放尚未复制的源字段。
unsafe fn detach_alias(d: &Descriptor, to: *mut u8, from: *const u8) {
    // SAFETY: 两个地址均按同一 AVOption 的偏移和字段类型取得。只清除目标的借用，
    // 不解引用或释放字段指向的数据。数组和二进制字段的计数紧随指针。
    unsafe {
        if d.kind == 19 {
            let source = &*from.cast::<ChannelLayout>();
            let target = &mut *to.cast::<ChannelLayout>();
            if source.order == 2 && target.order == 2 && source.mask == target.mask {
                *target = std::mem::zeroed();
            }
        } else if (d.kind & ARRAY != 0 || matches!(d.kind, 6 | 8 | 9))
            && *from.cast::<*mut c_void>() == *to.cast::<*mut c_void>()
        {
            to.cast::<*mut c_void>().write(null_mut());
            if d.kind & ARRAY != 0 || d.kind == 8 {
                to.add(size_of::<*mut c_void>())
                    .cast::<u32>()
                    .write_unaligned(0);
            }
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_copy(dst: *mut c_void, src: *const c_void) -> i32 {
    // SAFETY: 同类对象共享布局，src 只读，dst 独占。动态字段执行深复制。
    status(|| unsafe {
        let c = class(src).ok_or(EINVAL)?;
        if !ptr::eq(c, class(dst).ok_or(EINVAL)?) {
            return Err(EINVAL);
        }
        if ptr::eq(dst, src) {
            return Ok(());
        }
        let fields = descriptors(src);
        for &item in &fields {
            let d = &*item;
            if let (Ok(from), Ok(to)) = (d.address(src.cast_mut()), d.address(dst)) {
                detach_alias(d, to, from);
            }
        }
        for item in fields {
            let d = &*item;
            if d.kind == 11 {
                continue;
            }
            let from = d.address(src.cast_mut())?;
            let to = d.address(dst)?;
            if d.kind & ARRAY != 0 {
                arrays::copy(d, dst, to, from)?
            } else if d.kind == 9 {
                copy_dict(to.cast(), *from.cast::<*mut Dict>())?
            } else if d.kind == 19 {
                checked(av_channel_layout_copy(to.cast(), from.cast()))?
            } else if d.kind == 6 {
                // C 字符串不一定是 UTF-8，直接保留原始字节。
                let source = *from.cast::<*mut c_char>();
                if source.is_null() {
                    d.clear(to);
                } else {
                    let copy = av_strdup(source);
                    if copy.is_null() {
                        return Err(ENOMEM);
                    }
                    av_free(to.cast::<*mut c_char>().replace(copy).cast());
                }
            } else if d.kind == 8 {
                let source = *from.cast::<*mut u8>();
                let len = from
                    .add(size_of::<*mut u8>())
                    .cast::<i32>()
                    .read_unaligned();
                if len < 0 || (len != 0 && source.is_null()) {
                    return Err(EINVAL);
                }
                if len as usize > crate::limits::memory_bytes() / 8 {
                    return Err(ENOMEM);
                }
                let bytes = if len == 0 {
                    &[]
                } else {
                    std::slice::from_raw_parts(source, len as usize)
                };
                binary(to, bytes)?;
            } else {
                ptr::copy_nonoverlapping(from, to, d.size()?)
            }
        }
        Ok(())
    })
}
unsafe fn copy_dict(out: *mut *mut Dict, input: *const Dict) -> Fallible<()> {
    let mut tmp = null_mut();
    // SAFETY: 构造私有副本，失败时保留原字典，成功后原子替换指针。
    unsafe {
        let n = av_dict_copy(&mut tmp, input, 0);
        if n < 0 {
            av_dict_free(&mut tmp);
            return Err(n);
        }
        av_dict_free(out);
        *out = tmp
    }
    Ok(())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_dict_val(
    obj: *mut c_void,
    name: *const c_char,
    value: *const Dict,
    flags: i32,
) -> i32 {
    // SAFETY: 已确认字段为 AVDictionary* 后才提交字典副本。
    status(|| unsafe {
        let (d, _, p) = locate(obj, name, flags, true)?;
        if d.kind != 9 {
            return Err(EINVAL);
        }
        if p.is_null() {
            return Ok(());
        }
        copy_dict(p.cast(), value)
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_get_dict_val(
    obj: *mut c_void,
    name: *const c_char,
    flags: i32,
    out: *mut *mut Dict,
) -> i32 {
    // SAFETY: 调用者提供有效的字典输出槽。
    status(|| unsafe {
        let (d, _, p) = locate(obj, name, flags, false)?;
        if d.kind != 9 || p.is_null() || out.is_null() {
            return Err(EINVAL);
        }
        copy_dict(out, *p.cast::<*mut Dict>())
    })
}
#[unsafe(no_mangle)]
pub(in crate::filtergraph::ffi) unsafe extern "C" fn av_opt_set_dict2(
    obj: *mut c_void,
    dict: *mut *mut Dict,
    flags: i32,
) -> i32 {
    // SAFETY: 遍历期间不修改原字典。只移除已经成功设置的键，未知键交还调用方。
    status(|| unsafe {
        if dict.is_null() {
            return Ok(());
        }
        let mut consumed = Vec::new();
        let mut prev = null();
        while let Some(item) = av_dict_iterate(*dict, prev).as_ref() {
            match av_opt_set(obj, item.key, item.value, flags) {
                NOT_FOUND => {}
                0 => consumed.push(CStr::from_ptr(item.key).to_owned()),
                e => return Err(e),
            }
            prev = item
        }
        for key in consumed {
            checked(av_dict_set(dict, key.as_ptr(), null(), 1))?
        }
        Ok(())
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_dict(obj: *mut c_void, dict: *mut *mut Dict) -> i32 {
    // SAFETY: 默认不搜索子对象，其他参数遵循 av_opt_set_dict2。
    unsafe { av_opt_set_dict2(obj, dict, 0) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_flag_is_set(
    obj: *mut c_void,
    name: *const c_char,
    flag: *const c_char,
) -> i32 {
    // SAFETY: 标志值通过同一 unit 下的命名常量获得，不解引用未匹配字段。
    unsafe {
        let Ok((d, _, p)) = locate(obj, name, 1, false) else {
            return 0;
        };
        if d.kind != 1 || d.unit.is_null() || p.is_null() {
            return 0;
        }
        let Some(bit) = av_opt_find(obj, flag, d.unit, 0, 1).as_ref() else {
            return 0;
        };
        i32::from(p.cast::<i32>().read_unaligned() & bit.value.number as i32 != 0)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_is_set_to_default(obj: *mut c_void, d: *const Descriptor) -> i32 {
    // SAFETY: 检查描述符属于该对象，按 AVOptionType 直接比较原字段与默认值。
    unsafe {
        if d.is_null() || !descriptors(obj).contains(&d) {
            return EINVAL;
        }
        let d = &*d;
        if d.kind == 11 {
            return 1;
        }
        let Ok(p) = d.address(obj) else { return EINVAL };
        if d.kind & ARRAY != 0 {
            let def = d.value.array.as_ref().map_or(null(), |a| a.initial);
            let Ok((_, _, count)) = arrays::count_and_format(d, p) else {
                return EINVAL;
            };
            return if def.is_null() {
                i32::from(count == 0)
            } else if count == 0 {
                0
            } else {
                match (arrays::format(d, p), text(def)) {
                    (Ok(val), Ok(expected)) => i32::from(val == expected),
                    _ => EINVAL,
                }
            };
        }
        match d.kind {
            1 | 20 => i32::from(i64::from(p.cast::<u32>().read_unaligned()) == d.value.number),
            2 | 13 | 14 | 18 => {
                i32::from(i64::from(p.cast::<i32>().read_unaligned()) == d.value.number)
            }
            3 | 10 | 16 => i32::from(p.cast::<i64>().read_unaligned() == d.value.number),
            4 => {
                let v = p.cast::<f64>().read_unaligned();
                i32::from(v == d.value.real || (v.is_nan() && d.value.real.is_nan()))
            }
            5 => {
                let v = p.cast::<f32>().read_unaligned();
                let exp = d.value.real as f32;
                i32::from(v == exp || (v.is_nan() && exp.is_nan()))
            }
            7 => {
                let v = p.cast::<Ratio>().read_unaligned();
                let q = crate::utility::av_d2q(d.value.real, i32::MAX);
                let eq = (v.den == 0 && q.den == 0)
                    || (v.den != 0
                        && q.den != 0
                        && i64::from(v.num) * i64::from(q.den)
                            == i64::from(q.num) * i64::from(v.den));
                i32::from(eq)
            }
            6 => {
                let cur = *p.cast::<*const c_char>();
                if cur == d.value.string {
                    1
                } else if cur.is_null() || d.value.string.is_null() {
                    0
                } else {
                    i32::from(CStr::from_ptr(cur) == CStr::from_ptr(d.value.string))
                }
            }
            8 => {
                let len = p.add(8).cast::<i32>().read_unaligned();
                let data = p.cast::<*const u8>().read_unaligned();
                let def = text(d.value.string).unwrap_or("");
                if len == 0 && def.is_empty() {
                    return 1;
                }
                if len <= 0 || data.is_null() || def.is_empty() || len as usize != def.len() / 2 {
                    return 0;
                }
                let Ok(cur) = d.read(p) else { return EINVAL };
                i32::from(cur.eq_ignore_ascii_case(def))
            }
            9 => {
                let mut tmp: *mut Dict = null_mut();
                if !d.value.string.is_null() {
                    let ret = av_dict_parse_string(
                        &mut tmp,
                        d.value.string,
                        c"=".as_ptr(),
                        c":".as_ptr(),
                        0,
                    );
                    if ret < 0 {
                        av_dict_free(&mut tmp);
                        return ret;
                    }
                }
                let cur = *p.cast::<*const Dict>();
                let mut e1 = null();
                let mut e2 = null();
                let equal = loop {
                    e1 = av_dict_iterate(tmp, e1);
                    e2 = av_dict_iterate(cur, e2);
                    match (e1.as_ref(), e2.as_ref()) {
                        (None, None) => break true,
                        (Some(a), Some(b))
                            if CStr::from_ptr(a.key) == CStr::from_ptr(b.key)
                                && CStr::from_ptr(a.value) == CStr::from_ptr(b.value) => {}
                        _ => break false,
                    }
                };
                av_dict_free(&mut tmp);
                i32::from(equal)
            }
            12 => {
                let [cw, ch] = p.cast::<[i32; 2]>().read_unaligned();
                let (w, h) = if d.value.string.is_null() {
                    (0, 0)
                } else {
                    let Ok(s) = text(d.value.string) else {
                        return EINVAL;
                    };
                    if s == "none" {
                        (0, 0)
                    } else if let Some(size) = crate::avformat::video_size(s) {
                        size
                    } else {
                        return EINVAL;
                    }
                };
                i32::from(cw == w && ch == h)
            }
            15 => {
                let cur = p.cast::<Ratio>().read_unaligned();
                let exp = if d.value.string.is_null() {
                    Ratio { num: 0, den: 0 }
                } else {
                    let Ok(s) = text(d.value.string) else {
                        return EINVAL;
                    };
                    let Ok(r) = crate::eval::video_rate(s) else {
                        return EINVAL;
                    };
                    Ratio {
                        num: r.num,
                        den: r.den,
                    }
                };
                let eq = (cur.den == 0 && exp.den == 0 && cur.num == exp.num)
                    || (cur.den != 0
                        && exp.den != 0
                        && i64::from(cur.num) * i64::from(exp.den)
                            == i64::from(exp.num) * i64::from(cur.den));
                i32::from(eq)
            }
            17 => {
                let exp = if d.value.string.is_null() {
                    [0u8; 4]
                } else if let Ok(s) = text(d.value.string)
                    && let Some(c) = crate::convert::parse_color(s)
                {
                    c
                } else {
                    return EINVAL;
                };
                i32::from(p.cast::<[u8; 4]>().read_unaligned() == exp)
            }
            19 => {
                let mut exp: ChannelLayout = std::mem::zeroed();
                if !d.value.string.is_null() {
                    let ret = av_channel_layout_from_string(&mut exp, d.value.string);
                    if ret < 0 {
                        av_channel_layout_uninit(&mut exp);
                        return ret;
                    }
                }
                let eq = av_channel_layout_compare(p.cast(), &exp) == 0;
                av_channel_layout_uninit(&mut exp);
                i32::from(eq)
            }
            _ => EINVAL,
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_is_set_to_default_by_name(
    obj: *mut c_void,
    name: *const c_char,
    flags: i32,
) -> i32 {
    // SAFETY: 描述符和目标对象从同一次树搜索取得。
    unsafe {
        let mut target = null_mut();
        let d = av_opt_find2(obj, name, null(), 0, flags, &mut target);
        if d.is_null() {
            NOT_FOUND
        } else {
            av_opt_is_set_to_default(target, d)
        }
    }
}
macro_rules! eval {
    ($name:ident,$kind:literal,$ty:ty) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $name(
            obj: *mut c_void,
            d: *const Descriptor,
            value: *const c_char,
            out: *mut $ty,
        ) -> i32 {
            // SAFETY: 先在同类型临时数值上求值，失败时不改写调用者输出。
            status(|| unsafe {
                let d = d.as_ref().ok_or(EINVAL)?;
                if d.kind != $kind || out.is_null() || value.is_null() {
                    return Err(EINVAL);
                }
                let mut tmp: $ty = std::mem::zeroed();
                let s = text(value)?;
                if $kind == 1 && s.starts_with(['+', '-']) {
                    tmp = out.read_unaligned()
                }
                d.set_string_number(obj, obj, ptr::from_mut(&mut tmp).cast(), s)?;
                out.write_unaligned(tmp);
                Ok(())
            })
        }
    };
}
eval!(av_opt_eval_int, 2, i32);
eval!(av_opt_eval_int64, 3, i64);
eval!(av_opt_eval_uint, 20, u32);
eval!(av_opt_eval_flags, 1, i32);
eval!(av_opt_eval_double, 4, f64);
eval!(av_opt_eval_float, 5, f32);
eval!(av_opt_eval_q, 7, Ratio);

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_freep_ranges(slot: *mut *mut Ranges) {
    // SAFETY: ranges 及各子元素由 av_malloc 系列分配，数量按原接口为分量数乘区间数。
    unsafe {
        if slot.is_null() || (*slot).is_null() {
            return;
        }
        let r = &mut **slot;
        if !r.entries.is_null() {
            let count = r.count.checked_mul(r.components).unwrap_or(0);
            for i in 0..count {
                let p = *r.entries.add(i as usize);
                if !p.is_null() {
                    av_free((*p).text.cast());
                    av_free(p.cast())
                }
            }
            av_free(r.entries.cast())
        }
        av_free((*slot).cast());
        *slot = null_mut()
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_query_ranges_default(
    out: *mut *mut Ranges,
    obj: *mut c_void,
    key: *const c_char,
    flags: i32,
) -> i32 {
    // SAFETY: 先验证字段，再分别分配区间表、指针数组、区间本身。任一失败均回收已有内存。
    unsafe {
        if out.is_null() {
            return EINVAL;
        }
        *out = null_mut();
        let Some(d) = av_opt_find(obj, key, null(), 0, flags).as_ref() else {
            return ENOMEM;
        };
        let high = i32::MAX as f64;
        let (min, max, cmin, cmax) = match d.kind {
            6 => (-1., high, 0., 0x10ffff as f64),
            7 => (d.min, d.max, i32::MIN as f64, high),
            12 => (0., (i32::MAX / 8) as f64, 0., (i32::MAX / 1024) as f64),
            15 => (1., high, 1., high),
            2..=5 | 10 | 13 | 14 | 16..=18 | 20 => (d.min, d.max, 0., 0.),
            _ => return if cfg!(target_os = "macos") { -78 } else { -38 },
        };
        let r = av_mallocz(size_of::<Ranges>()).cast::<Ranges>();
        let table = av_mallocz(size_of::<*mut Range>()).cast::<*mut Range>();
        let p = av_mallocz(size_of::<Range>()).cast::<Range>();
        if r.is_null() || table.is_null() || p.is_null() {
            av_free(r.cast());
            av_free(table.cast());
            av_free(p.cast());
            return ENOMEM;
        }
        *p = Range {
            text: null_mut(),
            min,
            max,
            cmin,
            cmax,
            is_range: 1,
        };
        *table = p;
        *r = Ranges {
            entries: table,
            count: 1,
            components: 1,
        };
        *out = r;
        1
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_query_ranges(
    out: *mut *mut Ranges,
    obj: *mut c_void,
    key: *const c_char,
    flags: i32,
) -> i32 {
    // SAFETY: 类提供回调时由其填充区间，否则按静态描述表返回默认区间。
    unsafe {
        if out.is_null() {
            return EINVAL;
        }
        let Some(f) = class(obj).and_then(|c| c.query) else {
            return av_opt_query_ranges_default(out, obj, key, flags);
        };
        let n = f(out, obj, key, flags);
        if n <= 0 || (*out).is_null() {
            return n;
        }
        (*(*out)).components = if flags & 4096 != 0 { n } else { 1 };
        (*(*out)).components
    }
}

// 空字符串与空指针的区别属于 AV_OPT_ALLOW_NULL 协议，仅处理可空的动态字段。
pub(super) unsafe fn nullable(
    obj: *const c_void,
    name: *const c_char,
    flags: i32,
    clear: bool,
) -> Fallible<bool> {
    // SAFETY: 查找成功且按描述符类型处理空值清空或判空。
    unsafe {
        let (d, _, p) = locate(obj.cast_mut(), name, flags, clear)?;
        if clear {
            match d.kind {
                k if k & ARRAY != 0 => {
                    if let Some(arr) = d.value.array.as_ref()
                        && arr.min > 0
                    {
                        return Err(EINVAL);
                    }
                    if !p.is_null() {
                        d.clear(p);
                    }
                    return Ok(true);
                }
                6 | 8 | 9 | 19 => {
                    if !p.is_null() {
                        d.clear(p);
                    }
                    return Ok(true);
                }
                12 => {
                    if !p.is_null() {
                        p.cast::<[i32; 2]>().write_unaligned([0, 0]);
                    }
                    return Ok(true);
                }
                13 => {
                    d.set_string_fmt(obj.cast_mut(), p, None, PIX_FMT_COUNT, c"pixel format")?;
                    return Ok(true);
                }
                14 => {
                    d.set_string_fmt(obj.cast_mut(), p, None, SAMPLE_FMT_COUNT, c"sample format")?;
                    return Ok(true);
                }
                16 => {
                    if 0.0 < d.min || 0.0 > d.max {
                        return Err(RANGE);
                    }
                    if !p.is_null() {
                        p.cast::<i64>().write_unaligned(0);
                    }
                    return Ok(true);
                }
                17 | 18 => return Ok(true),
                _ => return Err(EINVAL),
            }
        }
        if p.is_null() || (!matches!(d.kind, 6 | 8 | 9) && d.kind & ARRAY == 0) {
            return Err(EINVAL);
        }
        Ok(p.cast::<*const c_void>().read_unaligned().is_null())
    }
}

#[cfg(test)]
mod copy_tests {
    use super::*;
    use crate::avutil::{av_max_alloc, av_memdup, isolated};
    use std::mem::offset_of;

    #[repr(C)]
    struct Values {
        class: *const ClassDef,
        name: *mut c_char,
        bytes: *mut u8,
        byte_count: i32,
        dict: *mut Dict,
        layout: ChannelLayout,
        array: *mut *mut c_char,
        count: u32,
    }

    fn field(name: &'static CStr, offset: usize, kind: i32) -> Descriptor {
        Descriptor {
            name: name.as_ptr(),
            help: null(),
            offset: offset as i32,
            kind,
            value: DefaultValue { number: 0 },
            min: 0.,
            max: 0.,
            flags: 0,
            unit: null(),
        }
    }

    fn exercise_copy(fail: bool) {
        isolated(|| {
            // SAFETY: 自建表由空名称结尾，所有偏移均由同一个 repr(C) 结构计算。
            // 测试先做与 C 调用方相同的浅复制，生命周期内只对两个独占对象各释放一次。
            unsafe {
                let options = [
                    field(c"name", offset_of!(Values, name), 6),
                    field(c"bytes", offset_of!(Values, bytes), 8),
                    field(c"dict", offset_of!(Values, dict), 9),
                    field(c"layout", offset_of!(Values, layout), 19),
                    field(c"array", offset_of!(Values, array), ARRAY | 6),
                    std::mem::zeroed(),
                ];
                let mut class: ClassDef = std::mem::zeroed();
                class.options = options.as_ptr();
                let mut source: Values = std::mem::zeroed();
                source.class = &class;
                source.name = av_strdup(c"\xffname".as_ptr());
                assert!(!source.name.is_null());
                let src = ptr::from_mut(&mut source).cast::<c_void>();
                binary(options[1].address(src).unwrap(), &[0, 1, 0, 255]).unwrap();
                assert_eq!(
                    av_dict_set(&mut source.dict, c"k".as_ptr(), c"v".as_ptr(), 0),
                    0
                );
                assert_eq!(
                    av_channel_layout_from_string(&mut source.layout, c"FL@Left+FR@Right".as_ptr()),
                    0
                );
                options[4]
                    .write(src, src, options[4].address(src).unwrap(), "one,two")
                    .unwrap();
                let mem = av_memdup(src, size_of::<Values>());
                assert!(!mem.is_null());
                if fail {
                    av_max_alloc(1)
                }
                let result = av_opt_copy(mem, src);
                let copy = &*mem.cast::<Values>();
                if fail {
                    assert_eq!(result, ENOMEM);
                    assert!(
                        copy.name.is_null()
                            && copy.bytes.is_null()
                            && copy.dict.is_null()
                            && copy.array.is_null()
                    );
                    assert_eq!((copy.byte_count, copy.count, copy.layout.mask), (0, 0, 0));
                    av_opt_free(mem);
                    assert_eq!(CStr::from_ptr(source.name), c"\xffname");
                    assert_eq!(CStr::from_ptr(*source.array.add(1)), c"two");
                    av_opt_free(src);
                } else {
                    assert_eq!(result, 0);
                    assert_ne!(copy.name, source.name);
                    assert_ne!(copy.bytes, source.bytes);
                    assert_ne!(copy.dict, source.dict);
                    assert_ne!(copy.layout.mask, source.layout.mask);
                    assert_ne!(copy.array, source.array);
                    assert_ne!(*copy.array, *source.array);
                    av_opt_free(src);
                    assert_eq!(CStr::from_ptr(copy.name), c"\xffname");
                    assert_eq!(
                        std::slice::from_raw_parts(copy.bytes, copy.byte_count as usize),
                        [0, 1, 0, 255]
                    );
                    assert_eq!(CStr::from_ptr(*copy.array.add(1)), c"two");
                    assert_eq!(av_channel_layout_check(&copy.layout), 1);
                    assert_eq!(
                        options[2].read(options[2].address(mem).unwrap()).unwrap(),
                        "k=v"
                    );
                    av_opt_free(mem);
                }
                av_free(mem);
            }
        });
    }

    #[test]
    fn memdup_fields_are_independent_after_copy() {
        exercise_copy(false)
    }
    #[test]
    fn memdup_copy_failure_detaches_later_fields() {
        exercise_copy(true)
    }

    #[test]
    fn native_mask_matching_map_address_is_not_an_alias() {
        isolated(|| {
            // SAFETY: 仅目标对象持有自定义映射。源对象的掩码故意与该地址数值相同，
            // 但原生布局没有指针所有权，复制时需要照常释放目标的旧映射。
            unsafe {
                let options = [
                    field(c"layout", offset_of!(Values, layout), 19),
                    std::mem::zeroed(),
                ];
                let mut class: ClassDef = std::mem::zeroed();
                class.options = options.as_ptr();
                let mut src: Values = std::mem::zeroed();
                let mut dst: Values = std::mem::zeroed();
                src.class = &class;
                dst.class = &class;
                assert_eq!(
                    av_channel_layout_from_string(&mut dst.layout, c"FL@Left+FR@Right".as_ptr()),
                    0
                );
                src.layout.order = 1;
                src.layout.mask = dst.layout.mask;
                src.layout.nb_channels = src.layout.mask.count_ones() as i32;
                assert_eq!(
                    av_opt_copy(ptr::from_mut(&mut dst).cast(), ptr::from_ref(&src).cast()),
                    0
                );
                assert_eq!(av_channel_layout_compare(&src.layout, &dst.layout), 0);
                av_opt_free(ptr::from_mut(&mut dst).cast());
                av_opt_free(ptr::from_mut(&mut src).cast());
            }
        });
    }

    #[test]
    fn generic_options_cover_pixel_duration_size_int64_and_typed_accessors() {
        #[repr(C)]
        struct Full {
            class: *const ClassDef,
            pix: i32,
            sample: i32,
            dur: i64,
            w: i32,
            h: i32,
            big: i64,
            ubig: u64,
            layout: ChannelLayout,
        }
        isolated(|| {
            // SAFETY: 自建 AVClass 与 repr(C) 结构体偏移一一对应，测试结束前释放全部资源。
            unsafe {
                let options = [
                    Descriptor {
                        name: c"pix".as_ptr(),
                        help: c"pixel".as_ptr(),
                        offset: offset_of!(Full, pix) as i32,
                        kind: 13,
                        value: DefaultValue { number: -1 },
                        min: -1.0,
                        max: f64::from(i32::MAX),
                        flags: FLAG_ENCODING,
                        unit: null(),
                    },
                    Descriptor {
                        name: c"sample".as_ptr(),
                        help: c"sample".as_ptr(),
                        offset: offset_of!(Full, sample) as i32,
                        kind: 14,
                        value: DefaultValue { number: 1 },
                        min: -1.0,
                        max: f64::from(i32::MAX),
                        flags: FLAG_ENCODING,
                        unit: null(),
                    },
                    Descriptor {
                        name: c"dur".as_ptr(),
                        help: c"duration".as_ptr(),
                        offset: offset_of!(Full, dur) as i32,
                        kind: 16,
                        value: DefaultValue { number: 1000 },
                        min: 0.0,
                        max: i64::MAX as f64,
                        flags: FLAG_ENCODING,
                        unit: null(),
                    },
                    Descriptor {
                        name: c"size".as_ptr(),
                        help: c"size".as_ptr(),
                        offset: offset_of!(Full, w) as i32,
                        kind: 12,
                        value: DefaultValue {
                            string: c"pal".as_ptr(),
                        },
                        min: 0.0,
                        max: 0.0,
                        flags: FLAG_ENCODING,
                        unit: null(),
                    },
                    Descriptor {
                        name: c"big".as_ptr(),
                        help: c"big".as_ptr(),
                        offset: offset_of!(Full, big) as i32,
                        kind: 3,
                        value: DefaultValue { number: 0 },
                        min: i64::MIN as f64,
                        max: 9007199254740992.0,
                        flags: FLAG_ENCODING,
                        unit: null(),
                    },
                    Descriptor {
                        name: c"ubig".as_ptr(),
                        help: c"ubig".as_ptr(),
                        offset: offset_of!(Full, ubig) as i32,
                        kind: 10,
                        value: DefaultValue { number: 0 },
                        min: 0.0,
                        max: u64::MAX as f64,
                        flags: FLAG_ENCODING,
                        unit: null(),
                    },
                    Descriptor {
                        name: c"cl".as_ptr(),
                        help: c"layout".as_ptr(),
                        offset: offset_of!(Full, layout) as i32,
                        kind: 19,
                        value: DefaultValue {
                            string: c"stereo".as_ptr(),
                        },
                        min: 0.0,
                        max: 0.0,
                        flags: FLAG_ENCODING,
                        unit: null(),
                    },
                    std::mem::zeroed(),
                ];
                let mut class: ClassDef = std::mem::zeroed();
                class.name = c"Full".as_ptr();
                class.options = options.as_ptr();
                let mut obj: Full = std::mem::zeroed();
                obj.class = &class;
                let ptr = ptr::from_mut(&mut obj).cast::<c_void>();

                av_opt_set_defaults(ptr);
                assert_eq!((obj.dur, obj.w, obj.h, obj.sample), (1000, 720, 576, 1));
                assert_eq!(get(ptr, c"dur".as_ptr(), 0).unwrap(), "0.001");
                assert_eq!(av_opt_is_set_to_default(ptr, &options[2]), 1);

                // 非 swscale 像素格式（0bgr）与时分秒时长、命名尺寸均应可往返读写。
                assert_eq!(av_opt_set(ptr, c"pix".as_ptr(), c"0bgr".as_ptr(), 0), 0);
                assert_eq!(get(ptr, c"pix".as_ptr(), 0).unwrap(), "0bgr");
                assert_eq!(av_opt_set_pixel_fmt(ptr, c"pix".as_ptr(), -1, 0), 0);
                assert_eq!(obj.pix, -1);

                assert_eq!(
                    av_opt_set(ptr, c"dur".as_ptr(), c"1:23:45.67".as_ptr(), 0),
                    0
                );
                assert_eq!(obj.dur, 5_025_670_000);
                assert_eq!(get(ptr, c"dur".as_ptr(), 0).unwrap(), "1:23:45.67");
                assert_eq!(av_opt_set_int(ptr, c"dur".as_ptr(), 2500, 0), 0);
                assert_eq!(obj.dur, 2500);

                assert_eq!(av_opt_set(ptr, c"size".as_ptr(), c"hd480".as_ptr(), 0), 0);
                assert_eq!((obj.w, obj.h), (852, 480));
                assert_eq!(av_opt_set_image_size(ptr, c"size".as_ptr(), 0, 0, 0), 0);
                assert_eq!((obj.w, obj.h), (0, 0));

                // 64 位整数字面量在双精度端点与溢出边界应遵循上游截断语义。
                assert_eq!(
                    av_opt_set(ptr, c"big".as_ptr(), c"9007199254740993".as_ptr(), 0),
                    0
                );
                assert_eq!(obj.big, 9_007_199_254_740_992);
                assert_eq!(
                    av_opt_set(ptr, c"ubig".as_ptr(), c"18446744073709551616".as_ptr(), 0),
                    0
                );
                assert_eq!(obj.ubig, u64::MAX);

                // 通用对象的采样格式与声道布局专用读写接口不应只限于 SwrContext。
                assert_eq!(set_format(ptr, c"sample".as_ptr(), 8, 0, 14), Ok(()));
                assert_eq!(get_sample_fmt(ptr, c"sample".as_ptr(), 0), Ok(8));
                let mut custom: ChannelLayout = std::mem::zeroed();
                assert_eq!(
                    av_channel_layout_from_string(&mut custom, c"FL@L+FR@R".as_ptr()),
                    0
                );
                assert_eq!(set_chlayout(ptr, c"cl".as_ptr(), &custom, 0), Ok(()));
                let mut readback: ChannelLayout = std::mem::zeroed();
                assert_eq!(get_chlayout(ptr, c"cl".as_ptr(), 0, &mut readback), Ok(()));
                assert_eq!(av_channel_layout_compare(&custom, &readback), 0);
                av_channel_layout_uninit(&mut custom);
                av_channel_layout_uninit(&mut readback);
                av_opt_free(ptr);
            }
        });
    }
}

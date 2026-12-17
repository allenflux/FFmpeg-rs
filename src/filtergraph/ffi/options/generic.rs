//! AVClass/AVOption 的通用选项访问。调用者保证对象首字段为 AVClass 指针，
//! 描述表以空名称结束，各 offset 指向对象内相应类型的字段，和原 C 接口一致。
//! 写入前检查偏移、数值范围、只读标志。指针字段先构造新值再释放旧值。
use super::*;
use crate::avformat::ChannelLayout;
use crate::convert::{layout::*, sample::av_get_sample_fmt_name};
use crate::dict::{av_dict_copy, av_dict_free, av_dict_get_string, av_dict_parse_string};
use std::ptr::null;
mod arrays;
mod strings;
const ARRAY: i32 = 1 << 16;
const RANGE: i32 = -34;
const MAX_OPTIONS: usize = 4096;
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
) -> Fallible<(&'a Descriptor, *mut u8)> {
    let mut target = null_mut();
    // SAFETY: 找到的描述符指向目标对象所属的只读类表，offset 按该类声明解释。
    unsafe {
        let d = av_opt_find2(obj, name, null(), 0, flags, &mut target)
            .as_ref()
            .ok_or(NOT_FOUND)?;
        if write && d.flags & 128 != 0 {
            return Err(EINVAL);
        }
        Ok((d, d.address(target)?))
    }
}
fn ratio_value(s: &str) -> Fallible<Ratio> {
    if let Some((a, b)) = s.split_once(['/', ':']) {
        let num = a.parse().map_err(|_| EINVAL)?;
        let den = b.parse().map_err(|_| EINVAL)?;
        return Ok(Ratio { num, den });
    }
    let q = crate::eval::ratio(s, i32::MAX)?;
    Ok(Ratio {
        num: q.num,
        den: q.den,
    })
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
    unsafe fn initial(&self) -> Fallible<String> {
        // SAFETY: 联合体的活动字段由 AVOption.type 唯一确定。
        unsafe {
            Ok(match self.kind {
                k if k & ARRAY != 0 => {
                    text(self.value.array.as_ref().map_or(null(), |a| a.initial))?.to_owned()
                }
                4 | 5 | 7 => self.value.real.to_string(),
                6 | 8 | 9 | 12 | 15 | 17 | 19 => text(self.value.string)?.to_owned(),
                10 => (self.value.number as u64).to_string(),
                _ => self.value.number.to_string(),
            })
        }
    }
    unsafe fn number(&self, obj: *mut c_void, s: &str) -> Fallible<f64> {
        let s = s.trim();
        let n = match s {
            "min" => self.min,
            "max" => self.max,
            "true" | "yes" | "on" if self.kind == 18 => 1.0,
            "false" | "no" | "off" if self.kind == 18 => 0.0,
            "auto" if self.kind == 18 => -1.0,
            "none" if self.kind == 1 => 0.0,
            "none" if matches!(self.kind, 13 | 14) => -1.0,
            "all" if self.kind == 1 => u32::MAX as f64,
            // SAFETY: 默认值从当前选项的活动联合体字段读取。
            "default" => unsafe { self.initial()? }.parse().map_err(|_| EINVAL)?,
            _ if s.starts_with("0x") => {
                u64::from_str_radix(&s[2..], 16).map_err(|_| EINVAL)? as f64
            }
            _ => {
                if let Ok(v) = s.parse::<f64>() {
                    v
                } else if self.kind == 13 {
                    pixel(s)? as f64
                } else if self.kind == 14 {
                    // SAFETY: 已知音频采样格式的名称是本库的静态字符串。
                    (0..12)
                        .find(|&i| unsafe { text(av_get_sample_fmt_name(i)) == Ok(s) })
                        .ok_or(EINVAL)? as f64
                } else if !self.unit.is_null() {
                    let name = CString::new(s).map_err(|_| EINVAL)?;
                    // SAFETY: 名称和 unit 在当前调用有效，常量描述符以 i64 保存默认值。
                    unsafe {
                        av_opt_find(obj, name.as_ptr(), self.unit, 0, 0)
                            .as_ref()
                            .ok_or(EINVAL)?
                            .value
                            .number as f64
                    }
                } else {
                    crate::eval::value(s)?
                }
            }
        };
        if !n.is_finite() || (self.kind != 1 && (n < self.min || n > self.max)) {
            return Err(RANGE);
        }
        Ok(n)
    }
    unsafe fn write(&self, obj: *mut c_void, p: *mut u8, s: &str) -> Fallible<()> {
        // SAFETY: p 是该描述符对应字段的首地址，调用方保证字段大小、生命周期和独占写入。
        unsafe {
            match self.kind {
                k if k & ARRAY != 0 => arrays::parse(self, obj, p, s)?,
                6 => {
                    let value = duplicate(s)?;
                    let old = p.cast::<*mut c_char>().replace(value);
                    av_free(old.cast())
                }
                7 | 15 => {
                    let q = if self.kind == 15 {
                        let rate = crate::eval::video_rate(s)?;
                        Ratio {
                            num: rate.num,
                            den: rate.den,
                        }
                    } else {
                        ratio_value(s)?
                    };
                    if q.den == 0 && (q.num != 0 || self.kind == 15) {
                        return Err(EINVAL);
                    }
                    if q.den != 0 {
                        self.number(obj, &(f64::from(q.num) / f64::from(q.den)).to_string())?;
                    }
                    p.cast::<Ratio>().write_unaligned(q)
                }
                8 => {
                    if !s.len().is_multiple_of(2) || !s.is_ascii() {
                        return Err(EINVAL);
                    }
                    let data = (0..s.len())
                        .step_by(2)
                        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| EINVAL))
                        .collect::<Fallible<Vec<_>>>()?;
                    binary(p, &data)?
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
                    av_dict_free(p.cast());
                    p.cast::<*mut Dict>().write(copy)
                }
                12 => {
                    let (w, h) = if s.is_empty() || s == "none" {
                        (0, 0)
                    } else {
                        let (a, b) = s.split_once('x').ok_or(EINVAL)?;
                        (
                            a.parse::<i32>().map_err(|_| EINVAL)?,
                            b.parse::<i32>().map_err(|_| EINVAL)?,
                        )
                    };
                    if w < 0 || h < 0 {
                        return Err(EINVAL);
                    }
                    p.cast::<[i32; 2]>().write_unaligned([w, h])
                }
                17 => {
                    let value = if s.is_empty() {
                        [0u8; 4]
                    } else {
                        crate::convert::parse_color(s).ok_or(EINVAL)?
                    };
                    p.cast::<[u8; 4]>().write_unaligned(value)
                }
                19 => {
                    let mut layout: ChannelLayout = std::mem::zeroed();
                    if !s.is_empty() {
                        let value = CString::new(s).map_err(|_| EINVAL)?;
                        checked(av_channel_layout_from_string(&mut layout, value.as_ptr()))?
                    }
                    av_channel_layout_uninit(p.cast());
                    p.cast::<ChannelLayout>().write(layout)
                }
                1 => {
                    let mut value = if s.starts_with(['+', '-']) {
                        p.cast::<u32>().read_unaligned()
                    } else {
                        0
                    };
                    let mut rest = s;
                    if rest.is_empty() {
                        return Err(EINVAL);
                    }
                    while !rest.is_empty() {
                        let remove = rest.starts_with('-');
                        if rest.starts_with(['+', '-']) {
                            rest = &rest[1..]
                        }
                        let end = rest.find(['+', '-', '|']).unwrap_or(rest.len());
                        let num = self.number(obj, &rest[..end])?;
                        if num < 0. || num > f64::from(u32::MAX) || num.fract() != 0. {
                            return Err(RANGE);
                        }
                        if remove {
                            value &= !(num as u32)
                        } else {
                            value |= num as u32
                        }
                        rest = rest[end..].strip_prefix('|').unwrap_or(&rest[end..])
                    }
                    p.cast::<u32>().write_unaligned(value)
                }
                2 if self.unit.is_null() => {
                    // 无枚举组的 AV_OPT_TYPE_INT 复用命令行和输入字典的范围与舍入规则。
                    let n = crate::access::option_i32(s, self.value.number, self.min, self.max)?;
                    p.cast::<i32>().write_unaligned(n)
                }
                2 | 3 | 4 | 5 | 10 | 13 | 14 | 16 | 18 | 20 => {
                    let n = self.number(obj, s)?;
                    match self.kind {
                        3 | 16 => p
                            .cast::<i64>()
                            .write_unaligned(s.parse().unwrap_or_else(|_| n.round() as i64)),
                        10 if n >= 0. => p
                            .cast::<u64>()
                            .write_unaligned(s.parse().unwrap_or_else(|_| n.round() as u64)),
                        10 => return Err(RANGE),
                        4 => p.cast::<f64>().write_unaligned(n),
                        5 => p.cast::<f32>().write_unaligned(n as f32),
                        20 => p
                            .cast::<u32>()
                            .write_unaligned(u32::try_from(n.round() as i64).map_err(|_| RANGE)?),
                        _ => p
                            .cast::<i32>()
                            .write_unaligned(i32::try_from(n.round() as i64).map_err(|_| RANGE)?),
                    }
                }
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
                3 | 16 => p.cast::<i64>().read_unaligned().to_string(),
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
        let (d, p) = locate(obj, name, flags, true)?;
        d.write(obj, p, value)
    }
}
pub(super) unsafe fn get(obj: *const c_void, name: *const c_char, flags: i32) -> Fallible<String> {
    // SAFETY: 查询只读字段，不保存对象和名称指针。
    unsafe {
        let (d, p) = locate(obj.cast_mut(), name, flags, false)?;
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
        let (d, p) = locate(obj, name, flags, true)?;
        if d.kind != 8 || size < 0 || (size > 0 && value.is_null()) {
            return Err(EINVAL);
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
        let (d, p) = locate(obj.cast_mut(), name, flags, false)?;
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
            if d.flags & mask != flags || d.flags & 128 != 0 {
                continue;
            }
            if let Ok(p) = d.address(obj)
                && let Ok(s) = d.initial()
            {
                if matches!(d.kind, 6 | 8 | 9 | 19) && d.value.string.is_null() {
                    d.clear(p)
                } else {
                    let _ = d.write(obj, p, &s);
                }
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
        let (d, p) = locate(obj, name, flags, true)?;
        if d.kind != 9 {
            return Err(EINVAL);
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
        let (d, p) = locate(obj, name, flags, false)?;
        if d.kind != 9 || out.is_null() {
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
        let Ok((d, p)) = locate(obj, name, 1, false) else {
            return 0;
        };
        if d.kind != 1 || d.unit.is_null() {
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
    // SAFETY: 检查描述符属于该对象，再用对齐的临时字段按同一套规则解析默认值。
    unsafe {
        if d.is_null() || !descriptors(obj).contains(&d) {
            return EINVAL;
        }
        let d = &*d;
        let Ok(p) = d.address(obj) else { return EINVAL };
        let Ok(initial) = d.initial() else {
            return EINVAL;
        };
        if d.kind == 6 && d.value.string.is_null() {
            return i32::from((*p.cast::<*const c_char>()).is_null());
        }
        let mut tmp = [0u64; 3];
        let q = tmp.as_mut_ptr().cast();
        if let Err(e) = d.write(obj, q, &initial) {
            return e;
        }
        let result = match d.kind {
            4 => *p.cast::<f64>() == *q.cast::<f64>(),
            5 => *p.cast::<f32>() == *q.cast::<f32>(),
            _ => d.read(p) == d.read(q),
        };
        d.clear(q);
        i32::from(result)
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
                d.write(obj, ptr::from_mut(&mut tmp).cast(), s)?;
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
    // SAFETY: 查找成功且描述符为指针类型后才能读取或销毁字段。
    unsafe {
        let (d, p) = locate(obj.cast_mut(), name, flags, clear)?;
        if !matches!(d.kind, 6 | 8 | 9) && d.kind & ARRAY == 0 {
            return Err(EINVAL);
        }
        if clear {
            d.clear(p)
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
                    .write(src, options[4].address(src).unwrap(), "one,two")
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
}

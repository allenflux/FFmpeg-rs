//! AVOption 数组按「数据指针 + unsigned 数量」存放。更新先验证完整新数组，
//! 只有所有元素都完成转换才释放旧值，以免内存不足时留下半条配置。
use super::*;

const LIMIT: usize = 1 << 20;
unsafe fn info(d: &Descriptor, p: *const u8) -> Fallible<(Descriptor, *mut u8, usize)> {
    if d.kind & ARRAY == 0 {
        return Err(EINVAL);
    }
    let elem = Descriptor {
        kind: d.kind & !ARRAY,
        value: DefaultValue { number: 0 },
        ..*d
    };
    let stride = elem.size()?;
    // SAFETY: 父描述符标记为数组，按 C 接口在指针后读取元素计数。
    unsafe {
        let n = p.add(8).cast::<u32>().read_unaligned() as usize;
        let data = p.cast::<*mut u8>().read_unaligned();
        if n > LIMIT
            || data.addr().checked_add(n.saturating_mul(stride)).is_none()
            || n * stride > crate::limits::memory_bytes() / 4
            || (n != 0 && data.is_null())
        {
            return Err(EINVAL);
        }
        Ok((elem, data, n))
    }
}
unsafe fn separator(d: &Descriptor) -> char {
    // SAFETY: 只有数组类型才把默认值联合体解释成数组说明。
    unsafe {
        d.value
            .array
            .as_ref()
            .map_or(',', |v| if v.sep == 0 { ',' } else { v.sep as u8 as char })
    }
}
pub(super) unsafe fn free(d: &Descriptor, p: *mut u8) {
    // SAFETY: 对象中数组独占所有动态元素，逐一销毁后置空。
    unsafe {
        if let Ok((elem, data, n)) = info(d, p)
            && let Ok(stride) = elem.size()
        {
            for i in 0..n {
                elem.clear(data.add(i * stride))
            }
            av_free(data.cast());
            p.cast::<*mut u8>().write_unaligned(null_mut());
            p.add(8).cast::<u32>().write_unaligned(0)
        }
    }
}
unsafe fn replace(
    d: &Descriptor,
    p: *mut u8,
    n: usize,
    mut fill: impl FnMut(usize, &Descriptor, *mut u8) -> Fallible<()>,
) -> Fallible<()> {
    // SAFETY: 新数组由本函数持有，错误时逐元素回收，成功时向宿主字段转移所有权。
    unsafe {
        let (elem, _, _) = info(d, p)?;
        if n > LIMIT {
            return Err(ENOMEM);
        }
        if let Some(a) = d.value.array.as_ref()
            && (n < a.min as usize || (a.max != 0 && n > a.max as usize))
        {
            return Err(EINVAL);
        }
        let stride = elem.size()?;
        if n * stride > crate::limits::memory_bytes() / 4 {
            return Err(ENOMEM);
        }
        let data = if n == 0 {
            null_mut()
        } else {
            av_mallocz(n * stride).cast::<u8>()
        };
        if n > 0 && data.is_null() {
            return Err(ENOMEM);
        }
        for i in 0..n {
            if let Err(e) = fill(i, &elem, data.add(i * stride)) {
                for j in 0..=i {
                    elem.clear(data.add(j * stride))
                }
                av_free(data.cast());
                return Err(e);
            }
        }
        free(d, p);
        p.cast::<*mut u8>().write_unaligned(data);
        p.add(8).cast::<u32>().write_unaligned(n as u32);
        Ok(())
    }
}
pub(super) unsafe fn count_and_format(
    d: &Descriptor,
    p: *const u8,
) -> Fallible<(Descriptor, *mut u8, usize)> {
    // SAFETY: 委托 info 校验数组布局与元素数量。
    unsafe { info(d, p) }
}
pub(super) unsafe fn parse(
    d: &Descriptor,
    obj: *mut c_void,
    target: *mut c_void,
    p: *mut u8,
    s: &str,
) -> Fallible<()> {
    // SAFETY: 解析前只读取数组分隔符，每项经过对应类型的写入校验。
    unsafe {
        let sep = separator(d);
        let mut fields = vec![];
        let mut field = String::new();
        let mut escape = false;
        for c in s.chars() {
            if escape {
                field.push(c);
                escape = false
            } else if c == '\\' {
                escape = true
            } else if c == sep {
                fields.push(std::mem::take(&mut field))
            } else {
                field.push(c)
            }
        }
        if escape {
            return Err(EINVAL);
        }
        if !s.is_empty() {
            fields.push(field)
        }
        if p.is_null() {
            let elem = Descriptor {
                kind: d.kind & !ARRAY,
                value: DefaultValue { number: 0 },
                ..*d
            };
            for field in &fields {
                elem.write(obj, target, null_mut(), field)?;
            }
            return Ok(());
        }
        replace(d, p, fields.len(), |i, elem, q| {
            elem.write(obj, target, q, &fields[i])
        })
    }
}
pub(super) unsafe fn format(d: &Descriptor, p: *const u8) -> Fallible<String> {
    // SAFETY: info 核验类型和元素数量，所有索引均在原数组内。
    unsafe {
        let (elem, data, n) = info(d, p)?;
        let stride = elem.size()?;
        let sep = separator(d);
        let mut s = String::new();
        for i in 0..n {
            if i > 0 {
                s.push(sep)
            }
            for c in elem.read(data.add(i * stride))?.chars() {
                if c == sep || c == '\\' {
                    s.push('\\')
                }
                s.push(c)
            }
            if s.len() > 1 << 24 {
                return Err(ENOMEM);
            }
        }
        Ok(s)
    }
}
unsafe fn convert(
    obj: *mut c_void,
    out: &Descriptor,
    to: *mut u8,
    input: &Descriptor,
    from: *const u8,
) -> Fallible<()> {
    // SAFETY: 调用方提供初始化的原值和清零的目标，指针类型走深复制。
    unsafe {
        if input.kind == out.kind && !matches!(out.kind, 6 | 9 | 19) {
            if matches!(input.kind, 2..=5 | 10 | 13 | 14 | 16 | 18 | 20) {
                out.check_range(obj, from)?;
            }
            ptr::copy_nonoverlapping(from, to, out.size()?);
            Ok(())
        } else {
            out.write(obj, obj, to, &input.read(from)?)
        }
    }
}
pub(super) unsafe fn copy(
    d: &Descriptor,
    obj: *mut c_void,
    to: *mut u8,
    from: *const u8,
) -> Fallible<()> {
    // SAFETY: 新旧数组均按同一描述符声明，旧数组只读。
    unsafe {
        let (elem, data, n) = info(d, from)?;
        let stride = elem.size()?;
        replace(d, to, n, |i, _, p| {
            convert(obj, &elem, p, &elem, data.add(i * stride))
        })
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_get_array_size(
    obj: *mut c_void,
    key: *const c_char,
    flags: i32,
    out: *mut u32,
) -> i32 {
    // SAFETY: 校验字段是数组后才读取计数，out 是调用者分配的 unsigned。
    status(|| unsafe {
        if out.is_null() {
            return Err(EINVAL);
        }
        let (d, _, p) = locate(obj, key, flags, false)?;
        if p.is_null() {
            return Err(NOT_FOUND);
        }
        *out = info(d, p)?.2 as u32;
        Ok(())
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_array(
    obj: *mut c_void,
    key: *const c_char,
    flags: i32,
    start: u32,
    count: u32,
    kind: i32,
    value: *const c_void,
) -> i32 {
    // SAFETY: 调用方保证输入数组包含 count 个 kind 类型的元素，目标先完成边界和预算检查。
    status(|| unsafe {
        let (d, _, p) = locate(obj, key, flags, true)?;
        if p.is_null() {
            return Err(EINVAL);
        }
        let (elem, data, n) = info(d, p)?;
        let stride = elem.size()?;
        let start = start as usize;
        let count = count as usize;
        if start > n || count > LIMIT || kind & ARRAY != 0 {
            return Err(EINVAL);
        }
        let input = Descriptor { kind, ..elem };
        let remove = if value.is_null() {
            count
        } else if flags & 8 != 0 {
            count.min(n - start)
        } else {
            0
        };
        if remove > n - start {
            return Err(EINVAL);
        }
        let add = if value.is_null() { 0 } else { count };
        replace(d, p, n - remove + add, |i, _, dst| {
            if (start..start + add).contains(&i) {
                convert(
                    obj,
                    &elem,
                    dst,
                    &input,
                    value.cast::<u8>().add((i - start) * input.size()?),
                )
            } else {
                let index = if i < start { i } else { i + remove - add };
                convert(obj, &elem, dst, &elem, data.add(index * stride))
            }
        })
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_get_array(
    obj: *mut c_void,
    key: *const c_char,
    flags: i32,
    start: u32,
    count: u32,
    kind: i32,
    out: *mut c_void,
) -> i32 {
    // SAFETY: 调用方按 out_type 分配输出数组，转换失败只清理已经写入的元素。
    status(|| unsafe {
        let (d, _, p) = locate(obj, key, flags, false)?;
        if p.is_null() {
            return Err(NOT_FOUND);
        }
        let (elem, data, n) = info(d, p)?;
        let stride = elem.size()?;
        let start = start as usize;
        let count = count as usize;
        if start > n || count > n - start || (count > 0 && out.is_null()) {
            return Err(EINVAL);
        }
        let target = Descriptor {
            kind,
            min: -f64::MAX,
            max: f64::MAX,
            ..elem
        };
        let size = target.size()?;
        if count == 0 {
            return Ok(());
        }
        let bytes = count.checked_mul(size).ok_or(ENOMEM)?;
        let end = out.addr().checked_add(bytes).ok_or(EINVAL)?;
        let source_end = data.addr().checked_add(n * stride).ok_or(EINVAL)?;
        if out.addr() < source_end && end > data.addr() {
            return Err(EINVAL);
        }
        if bytes > crate::limits::memory_bytes() / 4 {
            return Err(ENOMEM);
        }
        // 所有元素转换成功后才提交，防止失败时输出出现部分写入或悬空字符串。
        let tmp = av_mallocz(bytes).cast::<u8>();
        if tmp.is_null() {
            return Err(ENOMEM);
        }
        for i in 0..count {
            let dst = tmp.add(i * size);
            if let Err(e) = convert(obj, &target, dst, &elem, data.add((start + i) * stride)) {
                for j in 0..=i {
                    target.clear(tmp.add(j * size))
                }
                av_free(tmp.cast());
                return Err(e);
            }
        }
        ptr::copy_nonoverlapping(tmp, out.cast(), bytes);
        av_free(tmp.cast());
        Ok(())
    })
}

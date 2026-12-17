//! av_sscanf 按字节工作，数字不受区域设置影响。调用者按格式提供正确类型的
//! 可写指针和足够的缓冲区。扫描失败时不碰后续目标，也不从可变参数中多取值。
use super::*;
use std::ffi::VaList;

fn integer(input: &[u8], mut radix: u32) -> Option<(u64, usize)> {
    let neg = input.first() == Some(&b'-');
    let mut i = usize::from(matches!(input.first(), Some(b'+' | b'-')));
    if (radix == 0 || radix == 16)
        && input[i..]
            .get(..2)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"0x"))
    {
        radix = 16;
        i += 2
    } else if radix == 0 {
        radix = if input.get(i) == Some(&b'0') { 8 } else { 10 }
    }
    let start = i;
    let mut n = 0u64;
    let mut overflow = false;
    while let Some(digit) = input.get(i).and_then(|&b| (b as char).to_digit(radix)) {
        if let Some(next) = n
            .checked_mul(radix.into())
            .and_then(|n| n.checked_add(digit.into()))
        {
            n = next
        } else {
            overflow = true
        }
        i += 1
    }
    if i == start {
        return None;
    }
    Some((
        if overflow {
            u64::MAX
        } else if neg {
            n.wrapping_neg()
        } else {
            n
        },
        i,
    ))
}

// 十六进制浮点数按最终目标精度舍入一次，避免经由 f64 后再转 f32 的双重舍入。
fn hex(input: &[u8], single: bool) -> Option<(f64, usize)> {
    let neg = input.first() == Some(&b'-');
    let mut i = usize::from(matches!(input.first(), Some(b'+' | b'-')));
    if !input[i..].get(..2)?.eq_ignore_ascii_case(b"0x") {
        return None;
    }
    i += 2;
    let mut point = false;
    let mut any = false;
    let mut sticky = false;
    let mut signif = 0u128;
    let mut shift = 0i64;
    while let Some(&c) = input.get(i) {
        if c == b'.' && !point {
            point = true;
            i += 1;
            continue;
        }
        let Some(digit) = (c as char).to_digit(16) else {
            break;
        };
        any = true;
        i += 1;
        if point {
            shift -= 4
        }
        if signif.leading_zeros() >= 4 {
            signif = signif * 16 + digit as u128
        } else {
            sticky |= digit != 0;
            shift += 4
        }
    }
    if !any {
        return None;
    }
    if matches!(input.get(i), Some(b'p' | b'P')) {
        i += 1;
        let negative = input.get(i) == Some(&b'-');
        if matches!(input.get(i), Some(b'+' | b'-')) {
            i += 1
        }
        let start = i;
        let mut e = 0i64;
        while let Some(&c) = input.get(i).filter(|b| b.is_ascii_digit()) {
            e = (e * 10 + i64::from(c - b'0')).min(1 << 20);
            i += 1;
        }
        if start == i {
            return None;
        }
        shift += if negative { -e } else { e }
    }
    let (frac, bias) = if single { (23, 127) } else { (52, 1023) };
    let mut exponent = 127 - signif.leading_zeros() as i64 + shift;
    let mut inexact = sticky;
    let value = if signif == 0 || exponent < -bias - frac {
        0.
    } else if exponent > bias {
        f64::INFINITY
    } else {
        exponent = exponent.max(1 - bias);
        let discard = exponent - frac - shift;
        let digits = if discard <= 0 {
            signif << (-discard)
        } else if discard > 128 {
            0
        } else {
            let half = 1u128 << (discard - 1);
            inexact |= signif & (half | (half - 1)) != 0;
            let high = signif.checked_shr(discard as u32).unwrap_or(0);
            let increment =
                signif & half != 0 && ((signif & (half - 1)) != 0 || sticky || high & 1 != 0);
            high + u128::from(increment)
        };
        let bits = (((exponent + bias - 1) as u64) << frac) + digits as u64;
        if single {
            f32::from_bits(bits as u32) as f64
        } else {
            f64::from_bits(bits)
        }
    };
    if signif != 0
        && (value == 0. || value.is_infinite() || (value < normal_min(single) && inexact))
    {
        range_error();
    }
    Some((if neg { -value } else { value }, i))
}
fn normal_min(single: bool) -> f64 {
    if single {
        f64::from(f32::MIN_POSITIVE)
    } else {
        f64::MIN_POSITIVE
    }
}

fn range_error() {
    // 只改当前线程的 errno。精确的次正规数不触发 ERANGE。
    #[cfg(unix)]
    errno::set_errno(errno::Errno(rustix::io::Errno::RANGE.raw_os_error()));
}

// 仅在遇到次正规数时比较十进制有效数位。二进制浮点最小单位是
// 2^-1074，展开到 1074 位小数就可精确表示，分配量与输入长度无关。
fn exact_decimal(input: &str, value: f64) -> bool {
    fn digits(s: &str) -> impl Iterator<Item = u8> + '_ {
        s.trim_end_matches(['0', '.'])
            .bytes()
            .filter(u8::is_ascii_digit)
            .skip_while(|&c| c == b'0')
    }
    let mantissa = input.split(['e', 'E']).next().unwrap_or_default();
    let exact = format!("{value:.1074}");
    digits(mantissa).eq(digits(&exact))
}

fn floating(input: &[u8], single: bool) -> Option<(f64, usize)> {
    if let Some(n) = hex(input, single) {
        return Some(n);
    }
    let n = input.iter().take_while(|c| c.is_ascii()).count();
    let s = std::str::from_utf8(&input[..n]).ok()?;
    let (v, n) = number::decimal(s)?;
    if matches!(input.get(n), Some(b'e' | b'E')) {
        return None;
    }
    let value = if single {
        f64::from(s[..n].parse::<f32>().ok()?)
    } else {
        v
    };
    let literal = &s[..n];
    if (value.is_infinite()
        && !literal
            .as_bytes()
            .iter()
            .any(|c| c.eq_ignore_ascii_case(&b'i')))
        || (value.abs() < normal_min(single) && !exact_decimal(literal, value))
    {
        range_error();
    }
    Some((value, n))
}
fn scanset(fmt: &[u8], i: &mut usize) -> Option<[bool; 256]> {
    let inverse = fmt.get(*i) == Some(&b'^');
    *i += usize::from(inverse);
    let mut mask = [inverse; 256];
    let start = *i;
    while let Some(&c) = fmt.get(*i) {
        if c == b']' && *i > start {
            *i += 1;
            return Some(mask);
        }
        if c == b'-'
            && *i != start
            && let Some(&end) = fmt.get(*i + 1)
            && end != b']'
        {
            for byte in fmt[*i - 1]..=end {
                mask[byte as usize] = !inverse
            }
        } else {
            mask[c as usize] = !inverse
        }
        *i += 1
    }
    None
}
unsafe fn store(p: *mut c_void, size: usize, n: u64) {
    if p.is_null() {
        return;
    }
    // SAFETY: 按修饰符选择实际字段宽度，不要求外部输出缓冲区比声明更大。
    unsafe {
        match size {
            1 => p.cast::<u8>().write(n as u8),
            2 => p.cast::<u16>().write_unaligned(n as u16),
            8 => p.cast::<u64>().write_unaligned(n),
            _ => p.cast::<u32>().write_unaligned(n as u32),
        }
    }
}
unsafe fn scan(input: &[u8], fmt: &[u8], args: &mut VaList<'_>) -> i32 {
    let mut i = 0;
    let mut pos = 0;
    let mut count = 0;
    let mut slots = vec![];
    let mut next = 0;
    let failure = |n| if n == 0 { -1 } else { n };
    while i < fmt.len() {
        let byte = fmt[i];
        i += 1;
        if byte.is_ascii_whitespace() {
            while input.get(pos).is_some_and(u8::is_ascii_whitespace) {
                pos += 1
            }
            continue;
        }
        if byte != b'%' || fmt.get(i) == Some(&b'%') {
            if byte == b'%' {
                i += 1;
                while input.get(pos).is_some_and(u8::is_ascii_whitespace) {
                    pos += 1
                }
            }
            if pos == input.len() {
                return failure(count);
            }
            if input[pos] != byte {
                return count;
            }
            pos += 1;
            continue;
        }
        let suppress = fmt.get(i) == Some(&b'*');
        i += usize::from(suppress);
        let index = if !suppress
            && fmt.get(i).is_some_and(u8::is_ascii_digit)
            && fmt.get(i + 1) == Some(&b'$')
        {
            if fmt[i] == b'0' {
                return failure(count);
            }
            i += 2;
            usize::from(fmt[i - 2] - b'1')
        } else {
            let n = next;
            next += usize::from(!suppress);
            n
        };
        let mut width = 0usize;
        while fmt.get(i).is_some_and(u8::is_ascii_digit) {
            width = width
                .saturating_mul(10)
                .saturating_add(usize::from(fmt[i] - b'0'));
            i += 1
        }
        let mut size = 4;
        match fmt.get(i) {
            Some(b'h') => {
                i += 1;
                size = 2;
                if fmt.get(i) == Some(&b'h') {
                    size = 1;
                    i += 1
                }
            }
            Some(b'l') => {
                i += 1;
                size = 8;
                if fmt.get(i) == Some(&b'l') {
                    i += 1
                }
            }
            Some(b'j' | b'z' | b't' | b'L') => {
                size = 8;
                i += 1
            }
            _ => {}
        }
        let Some(&kind) = fmt.get(i) else {
            return failure(count);
        };
        i += 1;
        if !b"cs[diouxXpnaAeEfFgG".contains(&kind) {
            return failure(count);
        }
        let mask = if kind == b'[' {
            let Some(mask) = scanset(fmt, &mut i) else {
                return failure(count);
            };
            Some(mask)
        } else {
            None
        };
        let target = if suppress {
            ptr::null_mut()
        } else {
            while slots.len() <= index {
                // SAFETY: 每个未屏蔽的转换参数都是与格式对应的可写 C 指针。
                slots.push(unsafe { args.next_arg::<*mut c_void>() })
            }
            slots[index]
        };
        if kind == b'n' {
            // SAFETY: 当前扫描位置按格式指定的整数宽度写回，不计入成功项数。
            unsafe { store(target, size, pos as u64) }
            continue;
        }
        if !matches!(kind, b'c' | b'[') {
            while input.get(pos).is_some_and(u8::is_ascii_whitespace) {
                pos += 1
            }
        }
        if pos == input.len() {
            return failure(count);
        }
        if width == 0 {
            width = if kind == b'c' { 1 } else { input.len() - pos }
        }
        let data = &input[pos..pos + width.min(input.len() - pos)];
        let used = match kind {
            b'c' | b's' | b'[' => {
                let n = data
                    .iter()
                    .take_while(|&&c| match &mask {
                        Some(mask) => mask[c as usize],
                        None => kind == b'c' || !c.is_ascii_whitespace(),
                    })
                    .count();
                if n == 0 || (kind == b'c' && n != width) {
                    return count;
                }
                if !target.is_null() {
                    // SAFETY: 调用者按宽度预留足够空间；字符转换不额外写入结尾零字节。
                    unsafe {
                        if size == 8 {
                            for (j, &byte) in data[..n].iter().enumerate() {
                                target.cast::<u32>().add(j).write_unaligned(byte as u32)
                            }
                            if kind != b'c' {
                                target.cast::<u32>().add(n).write_unaligned(0)
                            }
                        } else {
                            ptr::copy(data.as_ptr(), target.cast(), n);
                            if kind != b'c' {
                                target.cast::<u8>().add(n).write(0)
                            }
                        }
                    }
                }
                n
            }
            b'd' | b'i' | b'o' | b'u' | b'x' | b'X' | b'p' => {
                let radix = match kind {
                    b'x' | b'X' | b'p' => 16,
                    b'o' => 8,
                    b'i' => 0,
                    _ => 10,
                };
                let Some((v, n)) = integer(data, radix) else {
                    return count;
                };
                // SAFETY: %p 要求指针宽度，其余数值按整型修饰符写入。
                unsafe {
                    store(
                        target,
                        if kind == b'p' {
                            size_of::<usize>()
                        } else {
                            size
                        },
                        v,
                    )
                }
                n
            }
            _ => {
                if !matches!(size, 4 | 8) {
                    return failure(count);
                }
                let Some((v, n)) = floating(data, size == 4) else {
                    return count;
                };
                if !target.is_null() {
                    // SAFETY: %f 接收 float*，%lf 接收 double*。
                    unsafe {
                        if size == 4 {
                            target.cast::<f32>().write_unaligned(v as f32)
                        } else {
                            target.cast::<f64>().write_unaligned(v)
                        }
                    }
                }
                n
            }
        };
        pos += used;
        if !target.is_null() {
            count += 1
        }
    }
    count
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_sscanf(input: *const c_char, format: *const c_char, mut args: ...) -> i32 {
    if input.is_null() || format.is_null() {
        return -1;
    }
    // SAFETY: 调用方提供以零结尾的两段字符串，及与格式匹配的可写目标。
    unsafe {
        let data = CStr::from_ptr(input).to_bytes();
        let format = CStr::from_ptr(format).to_bytes();
        if data.len() > 1 << 24 || format.len() > 65536 {
            return -1;
        }
        scan(data, format, &mut args)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn scan_preserves_errno_for_exact_subnormals() {
        let previous = errno::errno();
        for (value, single, range) in [
            ("0x1p-1074", false, false),
            ("-0x1p-1075", false, true),
            ("0x1.8p-1074", false, true),
            ("0x1.ffffffp127", true, true),
            ("0x1p-149", true, false),
            ("0x1p-150", true, true),
            ("-0.000e-325", false, false),
            ("1e-9999", false, true),
            ("1e500", false, true),
            ("infinity", false, false),
            ("1.2e-41", true, true),
            ("2.2250738585072013e-308", false, false),
        ] {
            errno::set_errno(errno::Errno(7));
            let (_, n) = floating(value.as_bytes(), single).unwrap();
            assert_eq!(n, value.len());
            assert_eq!(errno::errno().0, if range { 34 } else { 7 }, "{value}");
        }
        errno::set_errno(previous);
    }
}

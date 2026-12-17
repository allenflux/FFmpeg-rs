//! 不依赖进程 locale 的数字扫描，返回消耗的字节数以支持 av_strtod 的尾指针。
use super::*;

pub(super) fn decimal(s: &str) -> Option<(f64, usize)> {
    let input = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let mut n = s.len() - input.len();
    let b = s.as_bytes();
    let negative = b.get(n) == Some(&b'-');
    if matches!(b.get(n), Some(b'+' | b'-')) {
        n += 1
    }
    let sign = if negative { -1. } else { 1. };
    for (name, v) in [
        ("infinity", f64::INFINITY),
        ("inf", f64::INFINITY),
        ("nan", f64::NAN),
    ] {
        if b[n..]
            .get(..name.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(name.as_bytes()))
        {
            return Some((sign * v, n + name.len()));
        }
    }
    if b[n..].starts_with(b"0x") || b[n..].starts_with(b"0X") {
        let mut v = 0u64;
        let mut i = n + 2;
        while let Some(d) = b.get(i).and_then(|&c| (c as char).to_digit(16)) {
            v = v.saturating_mul(16).saturating_add(d.into());
            i += 1
        }
        if i > n + 2 {
            return Some((sign * v as f64, i));
        }
    }
    let start = n;
    while b.get(n).is_some_and(u8::is_ascii_digit) {
        n += 1
    }
    let mut digits = n - start;
    if b.get(n) == Some(&b'.') {
        n += 1;
        let start = n;
        while b.get(n).is_some_and(u8::is_ascii_digit) {
            n += 1
        }
        digits += n - start
    }
    if digits == 0 {
        return None;
    }
    if matches!(b.get(n), Some(b'e' | b'E')) {
        let exponent = n;
        n += 1;
        if matches!(b.get(n), Some(b'+' | b'-')) {
            n += 1
        }
        let start = n;
        while b.get(n).is_some_and(u8::is_ascii_digit) {
            n += 1
        }
        if n == start {
            n = exponent
        }
    }
    let value = s[..n].trim_start().parse().ok()?;
    Some((value, n))
}
pub(super) fn number(s: &str) -> Option<(f64, usize)> {
    let (mut v, mut n) = decimal(s)?;
    let b = s.as_bytes();
    if b[n..].starts_with(b"dB") {
        v = 10f64.powf(v / 20.);
        n += 2;
    } else if let Some(&ch) = b.get(n) {
        let e = match ch {
            b'y' => -24,
            b'z' => -21,
            b'a' => -18,
            b'f' => -15,
            b'p' => -12,
            b'n' => -9,
            b'u' => -6,
            b'm' => -3,
            b'c' => -2,
            b'd' => -1,
            b'h' => 2,
            b'k' | b'K' => 3,
            b'M' => 6,
            b'G' => 9,
            b'T' => 12,
            b'P' => 15,
            b'E' => 18,
            b'Z' => 21,
            b'Y' => 24,
            _ => 0,
        };
        if e != 0 {
            n += 1;
            if b.get(n) == Some(&b'i') {
                n += 1;
                v *= match e {
                    -2 => 0.009843133202303695,
                    -1 => 0.09921256574801246,
                    2 => 101.59366732596479,
                    _ => 2f64.powi(10 * e / 3),
                }
            } else {
                v *= 10f64.powi(e)
            }
        }
    }
    if b.get(n) == Some(&b'B') {
        v *= 8.;
        n += 1
    }
    Some((v, n))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_strtod(s: *const c_char, tail: *mut *mut c_char) -> f64 {
    // SAFETY: 尾指针只在原字符串内部移动。解析失败时原样返回输入指针。
    unsafe {
        let (v, n) = text(s).ok().and_then(number).unwrap_or((0., 0));
        if !tail.is_null() {
            *tail = s.wrapping_add(n).cast_mut()
        }
        v
    }
}

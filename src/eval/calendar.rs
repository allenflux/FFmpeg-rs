//! 按微秒解析时长和日期，不经过浮点时间戳。
//! 未显式指定时区时读取本地 TZif 数据库，不修改进程环境和全局时区。
use super::*;
use std::time::{SystemTime, UNIX_EPOCH};
mod format;
mod zone;
const RANGE: i32 = -34;
const SECOND: i64 = 1_000_000;
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

// Linux 和 Darwin 64 位平台公开的 struct tm 前缀和时区扩展。
#[derive(Default, Clone, Copy)]
#[repr(C)]
struct Tm {
    sec: i32,
    min: i32,
    hour: i32,
    day: i32,
    month: i32,
    year: i32,
    weekday: i32,
    yearday: i32,
    isdst: i32,
    offset: i64,
    zone: *const c_char,
}
impl Tm {
    fn timestamp(&self) -> i64 {
        let mut year = i64::from(self.year) + 1900;
        let mut month = i64::from(self.month) + 1;
        if month < 3 {
            month += 12;
            year -= 1
        }
        let days = i64::from(self.day) + (153 * month - 457) / 5 + 365 * year + year / 4
            - year / 100
            + year / 400
            - 719469;
        days * 86400 + i64::from(self.hour) * 3600 + i64::from(self.min) * 60 + i64::from(self.sec)
    }
    fn parse(s: &str, format: &str) -> Option<(Self, usize, u8)> {
        let mut time = Self::default();
        let mut i = 0;
        let mut mask = 0u8;
        let bytes = s.as_bytes();
        let mut fmt = format.bytes();
        while let Some(c) = fmt.next() {
            if c != b'%' {
                if c.is_ascii_whitespace() {
                    while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
                        i += 1
                    }
                } else if bytes.get(i) == Some(&c) {
                    i += 1
                } else {
                    return None;
                }
                continue;
            }
            let mut number = |digits: usize, min: i32, max: i32| {
                let mut value = 0;
                let start = i;
                while i - start < digits && bytes.get(i).is_some_and(u8::is_ascii_digit) {
                    value = value * 10 + i32::from(bytes[i] - b'0');
                    i += 1
                }
                (i > start && (min..=max).contains(&value)).then_some(value)
            };
            match fmt.next()? {
                b'S' => {
                    time.sec = number(2, 0, 59)?;
                    mask |= 1
                }
                b'M' => {
                    time.min = number(2, 0, 59)?;
                    mask |= 2
                }
                b'H' => {
                    time.hour = number(2, 0, 23)?;
                    mask |= 4
                }
                b'J' => {
                    time.hour = number(4, 0, 9999)?;
                    mask |= 4
                }
                b'd' => {
                    time.day = number(2, 1, 31)?;
                    mask |= 8
                }
                b'm' => {
                    time.month = number(2, 1, 12)? - 1;
                    mask |= 16
                }
                b'Y' => {
                    time.year = number(4, 0, 9999)? - 1900;
                    mask |= 32
                }
                b'b' | b'B' | b'h' => {
                    let part = bytes.get(i..i + 3)?;
                    let month = MONTHS
                        .iter()
                        .position(|m| part.eq_ignore_ascii_case(&m.as_bytes()[..3]))?;
                    let full = MONTHS[month].as_bytes();
                    i += if bytes[i..]
                        .get(..full.len())
                        .is_some_and(|p| p.eq_ignore_ascii_case(full))
                    {
                        full.len()
                    } else {
                        3
                    };
                    time.month = month as i32;
                    mask |= 16
                }
                b'T' => {
                    let (clock, n, _) = Self::parse(s.get(i..)?, "%H:%M:%S")?;
                    time.hour = clock.hour;
                    time.min = clock.min;
                    time.sec = clock.sec;
                    mask |= 7;
                    i += n;
                }
                b'%' if bytes.get(i) == Some(&b'%') => i += 1,
                _ => return None,
            }
        }
        Some((time, i, mask))
    }
    fn clock(&self) -> i64 {
        i64::from(self.hour) * 3600 + i64::from(self.min) * 60 + i64::from(self.sec)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_small_strptime(
    input: *const c_char,
    fmt: *const c_char,
    out: *mut Tm,
) -> *mut c_char {
    if out.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: 只写解析到的字段，不读取或覆盖外部 struct tm 中尚未初始化的其他字段。
    unsafe {
        let (Ok(s), Ok(f)) = (text(input), text(fmt)) else {
            return ptr::null_mut();
        };
        let Some((t, n, mask)) = Tm::parse(s, f) else {
            return ptr::null_mut();
        };
        if mask & 1 != 0 {
            (*out).sec = t.sec
        }
        if mask & 2 != 0 {
            (*out).min = t.min
        }
        if mask & 4 != 0 {
            (*out).hour = t.hour
        }
        if mask & 8 != 0 {
            (*out).day = t.day
        }
        if mask & 16 != 0 {
            (*out).month = t.month
        }
        if mask & 32 != 0 {
            (*out).year = t.year
        }
        input.add(n).cast_mut()
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_timegm(tm: *const Tm) -> i64 {
    if tm.is_null() {
        return -1;
    }
    // SAFETY: 调用方保证日期和时分秒字段可读，忽略时区及其他扩展字段。
    unsafe {
        Tm {
            year: (*tm).year,
            month: (*tm).month,
            day: (*tm).day,
            hour: (*tm).hour,
            min: (*tm).min,
            sec: (*tm).sec,
            ..Tm::default()
        }
        .timestamp()
    }
}
fn fraction(s: &str) -> (i64, &str) {
    let Some(s) = s.strip_prefix('.') else {
        return (0, s);
    };
    let mut micros = 0;
    let mut step = 100000;
    let mut n = 0;
    for digit in s.bytes().take_while(u8::is_ascii_digit) {
        micros += i64::from(digit - b'0') * step;
        step /= 10;
        n += 1;
    }
    (micros, &s[n..])
}
pub(crate) fn duration(input: &str) -> Fallible<i64> {
    let neg = input.starts_with('-');
    let s = input.strip_prefix('-').unwrap_or(input);
    let (seconds, rest) =
        if let Some((clock, n, _)) = Tm::parse(s, "%J:%M:%S").or_else(|| Tm::parse(s, "%M:%S")) {
            (clock.clock(), &s[n..])
        } else {
            let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
            let skip = usize::from(s.starts_with(['+', '-']));
            let n = s[skip..].bytes().take_while(u8::is_ascii_digit).count() + skip;
            if n == skip {
                return Err(EINVAL);
            }
            (s[..n].parse::<i64>().map_err(|_| RANGE)?, &s[n..])
        };
    let (fraction, suffix) = fraction(rest);
    let units = match suffix {
        "" | "s" => SECOND,
        "ms" => 1000,
        "us" => 1,
        _ => return Err(EINVAL),
    };
    let value = seconds
        .checked_mul(units)
        .and_then(|n| n.checked_add(fraction / (SECOND / units)))
        .ok_or(RANGE)?;
    if neg {
        value.checked_neg().ok_or(RANGE)
    } else {
        Ok(value)
    }
}
fn timestamp(s: &str) -> Fallible<i64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| RANGE)?
        .as_micros() as i64;
    if s.eq_ignore_ascii_case("now") {
        return Ok(now);
    }
    let date = Tm::parse(s, "%Y - %m - %d").or_else(|| Tm::parse(s, "%Y%m%d"));
    let time = &s[date.map_or(0, |(_, i, _)| i)..];
    let time = time
        .strip_prefix(['T', 't'])
        .unwrap_or_else(|| time.trim_start());
    let (t, i, _) = Tm::parse(time, "%H:%M:%S")
        .or_else(|| Tm::parse(time, "%H%M%S"))
        .ok_or(EINVAL)?;
    let (us, suffix) = fraction(&time[i..]);
    let zone = if matches!(suffix, "Z" | "z") {
        Some(0)
    } else if date.is_some() && suffix.starts_with(['+', '-']) {
        let s = &suffix[1..];
        let (offset, _, _) = ["%H:%M", "%H%M", "%H"]
            .into_iter()
            .find_map(|fmt| Tm::parse(s, fmt).filter(|(_, n, _)| *n == s.len()))
            .ok_or(EINVAL)?;
        Some(if suffix.starts_with('+') {
            offset.clock()
        } else {
            -offset.clock()
        })
    } else if suffix.is_empty() {
        None
    } else {
        return Err(EINVAL);
    };
    let local = if let Some((d, _, _)) = date {
        d.timestamp() + t.clock()
    } else {
        let now = now / SECOND;
        let offset = zone.unwrap_or_else(|| zone::offset(now, false));
        (now + offset).div_euclid(86400) * 86400 + t.clock()
    };
    let seconds = local - zone.unwrap_or_else(|| zone::offset(local, true));
    seconds
        .checked_mul(SECOND)
        .and_then(|n| n.checked_add(us))
        .ok_or(RANGE)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_parse_time(out: *mut i64, input: *const c_char, is_duration: i32) -> i32 {
    if out.is_null() {
        return EINVAL;
    }
    // SAFETY: 目标指针由调用方提供，失败按原接口保留 INT64_MIN。
    unsafe {
        *out = i64::MIN;
        let value = text(input).and_then(if is_duration != 0 {
            duration
        } else {
            timestamp
        });
        match value {
            Ok(n) => {
                *out = n;
                0
            }
            Err(e) => e,
        }
    }
}

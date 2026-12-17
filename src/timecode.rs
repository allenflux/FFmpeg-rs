//! AVTimecode 的时间码分解、丢帧校正和 SMPTE 二进制十进制转换。
use crate::{AVRational as Q, tc_math};
use std::ffi::{CStr, c_char, c_void};

#[repr(C)]
struct Timecode {
    start: i32,
    flags: u32,
    rate: Q,
    fps: u32,
}
fn fps(q: Q) -> i32 {
    if q.den == 0 || q.num == 0 {
        -1
    } else {
        ((q.num as i64 + q.den as i64 / 2) / q.den as i64) as i32
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_timecode_check_frame_rate(q: Q) -> i32 {
    if matches!(fps(q), 24 | 25 | 30 | 48 | 50 | 60 | 100 | 120 | 150) {
        0
    } else {
        -1
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_timecode_adjust_ntsc_framenum2(n: i32, fps: i32) -> i32 {
    tc_math::av_timecode_adjust_ntsc_framenum2(n, fps)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_timecode_init(
    t: *mut Timecode,
    rate: Q,
    flags: u32,
    start: i32,
    log: *mut c_void,
) -> i32 {
    if t.is_null() {
        return -22;
    }
    let fps = fps(rate);
    // SAFETY: 上层传入完整可写的 AVTimecode。
    unsafe {
        t.write(Timecode {
            start,
            flags,
            rate,
            fps: fps as u32,
        })
    }
    // SAFETY: 日志上下文由调用方提供，整数参数对应格式串中的两个分量。
    unsafe {
        if fps <= 0 {
            crate::utility::log::av_log(
                log,
                16,
                c"Valid timecode frame rate must be specified. Minimum value is 1\n".as_ptr(),
            );
            return -22;
        }
        if flags & 1 != 0 && fps % 30 != 0 {
            crate::utility::log::av_log(
                log,
                16,
                c"Drop frame is only allowed with multiples of 30000/1001 FPS\n".as_ptr(),
            );
            return -22;
        }
        if av_timecode_check_frame_rate(rate) < 0 {
            crate::utility::log::av_log(
                log,
                24,
                c"Using non-standard frame rate %d/%d\n".as_ptr(),
                rate.num,
                rate.den,
            );
        }
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_timecode_init_from_components(
    t: *mut Timecode,
    rate: Q,
    flags: u32,
    h: i32,
    m: i32,
    s: i32,
    f: i32,
    log: *mut c_void,
) -> i32 {
    // SAFETY: 共用初始化函数，校验后才写入起点。
    unsafe {
        let ret = av_timecode_init(t, rate, flags, 0, log);
        if ret < 0 {
            return ret;
        }
        let min = h as i64 * 60 + m as i64;
        let sec = min * 60 + s as i64;
        if i32::try_from(sec).is_err() {
            return -22;
        }
        let fps = (*t).fps as i64;
        let start = sec * fps + f as i64;
        if i32::try_from(start).is_err() {
            return -22;
        }
        (*t).start = if flags & 1 == 0 {
            start
        } else {
            start - fps / 30 * 2 * (min - min / 10)
        } as i32;
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_timecode_init_from_string(
    t: *mut Timecode,
    rate: Q,
    input: *const c_char,
    log: *mut c_void,
) -> i32 {
    if input.is_null() {
        return -22;
    }
    // SAFETY: 字符串以零结尾，解析过程只读。
    let mut text = unsafe { CStr::from_ptr(input) }.to_bytes();
    let invalid = || {
        // SAFETY: 错误消息不需要额外参数，日志上下文在当前调用中有效。
        unsafe {
            crate::utility::log::av_log(
                log,
                16,
                c"Unable to parse timecode, syntax: hh:mm:ss[:;.]ff\n".as_ptr(),
            );
        }
        -1094995529
    };
    let mut num = [0; 4];
    let mut flags = 0;
    for (i, d) in num.iter_mut().enumerate() {
        while text.first().is_some_and(u8::is_ascii_whitespace) {
            text = &text[1..]
        }
        let sign = usize::from(matches!(text.first(), Some(b'+' | b'-')));
        let n = sign
            + text[sign..]
                .iter()
                .take_while(|c| c.is_ascii_digit())
                .count();
        let Some(v) = std::str::from_utf8(&text[..n])
            .ok()
            .and_then(|s| s.parse().ok())
        else {
            return invalid();
        };
        *d = v;
        if i < 3 {
            let Some((&sep, rest)) = text[n..].split_first() else {
                return invalid();
            };
            if sep != b':' {
                if i != 2 {
                    return invalid();
                }
                flags = 1
            }
            text = rest;
        }
    }
    let [h, m, s, f] = num;
    // SAFETY: 输出指针和日志上下文均由调用者提供。
    unsafe { av_timecode_init_from_components(t, rate, flags, h, m, s, f, log) }
}
fn fast(q: Q) -> bool {
    q.num as f64 / q.den as f64 > 30.
}
fn field(q: Q) -> u32 {
    if q.num as i64 == q.den as i64 * 50 {
        7
    } else {
        23
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_timecode_get_smpte(rate: Q, drop: u32, h: i32, m: i32, s: i32, mut f: i32) -> u32 {
    let mut v = drop << 30;
    if fast(rate) {
        if f % 2 == 1 {
            v |= 1 << field(rate)
        }
        f /= 2
    }
    let bcd = |x: i32| ((x / 10) as u32) << 4 | (x % 10) as u32;
    v | bcd(h % 24) | bcd(m.clamp(0, 59)) << 8 | bcd(s.clamp(0, 59)) << 16 | bcd(f % 40) << 24
}
impl Timecode {
    fn frame(&self, n: i32) -> i64 {
        let sum = self.start as i64 + n as i64;
        if self.flags & 1 != 0 {
            av_timecode_adjust_ntsc_framenum2(sum as i32, self.fps as i32) as i64
        } else {
            sum
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_timecode_get_smpte_from_framenum(t: *const Timecode, n: i32) -> u32 {
    // SAFETY: 时间码由调用方初始化，只读访问。
    let Some(t) = (unsafe { t.as_ref() }) else {
        return 0;
    };
    if t.fps == 0 {
        return 0;
    }
    let n = t.frame(n) as i32;
    let s = n as i64 / t.fps as i64;
    av_timecode_get_smpte(
        t.rate,
        t.flags & 1,
        (s / 3600 % 24) as i32,
        (s / 60 % 60) as i32,
        (n as u32 / t.fps % 60) as i32,
        (n as u32 % t.fps) as i32,
    )
}
unsafe fn write(dst: *mut c_char, text: String) -> *mut c_char {
    let n = text.len().min(22);
    // SAFETY: AV_TIMECODE_STR_SIZE 为 23，末字节预留给零。
    unsafe {
        if !dst.is_null() {
            std::ptr::copy_nonoverlapping(text.as_ptr(), dst.cast(), n);
            *dst.add(n) = 0;
        }
    }
    dst
}
fn sep(drop: bool) -> char {
    if drop { ';' } else { ':' }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_timecode_make_string(
    t: *const Timecode,
    dst: *mut c_char,
    n: i32,
) -> *mut c_char {
    // SAFETY: 时间码由调用方初始化，只读访问。
    let Some(t) = (unsafe { t.as_ref() }) else {
        return std::ptr::null_mut();
    };
    if t.fps == 0 {
        return std::ptr::null_mut();
    }
    let n = t.frame(n);
    let neg = if n < 0 && t.flags & 4 != 0 { "-" } else { "" };
    let sec = n.abs() / t.fps as i64;
    let mut h = sec / 3600;
    if t.flags & 2 != 0 {
        h %= 24
    }
    let w = (t.fps - 1).max(1).ilog10().min(4) as usize + 1;
    // SAFETY: 调用者提供标准时间码输出数组。
    unsafe {
        write(
            dst,
            format!(
                "{neg}{h:02}:{:02}:{:02}{}{:0w$}",
                sec / 60 % 60,
                sec % 60,
                sep(t.flags & 1 != 0),
                n.abs() % t.fps as i64
            ),
        )
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_timecode_make_smpte_tc_string2(
    dst: *mut c_char,
    q: Q,
    v: u32,
    no_drop: i32,
    skip: i32,
) -> *mut c_char {
    let dec = |x: u32| {
        if x & 15 > 9 {
            0
        } else {
            x / 16 * 10 + (x & 15)
        }
    };
    let mut f = dec(v >> 24 & 63);
    if fast(q) {
        f *= 2;
        if skip == 0 {
            f += v >> field(q) & 1
        }
    }
    // SAFETY: 调用者提供标准时间码输出数组。
    unsafe {
        write(
            dst,
            format!(
                "{:02}:{:02}:{:02}{}{:02}",
                dec(v & 63),
                dec(v >> 8 & 127),
                dec(v >> 16 & 127),
                sep(v >> 30 & 1 != 0 && no_drop == 0),
                f
            ),
        )
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_timecode_make_smpte_tc_string(
    dst: *mut c_char,
    v: u32,
    no_drop: i32,
) -> *mut c_char {
    // SAFETY: 转发同一输出数组。
    unsafe { av_timecode_make_smpte_tc_string2(dst, Q { num: 30, den: 1 }, v, no_drop, 1) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_timecode_make_mpeg_tc_string(dst: *mut c_char, v: u32) -> *mut c_char {
    // SAFETY: 调用者提供标准时间码输出数组。
    unsafe {
        write(
            dst,
            format!(
                "{:02}:{:02}:{:02}{}{:02}",
                v >> 19 & 31,
                v >> 13 & 63,
                v >> 6 & 63,
                sep(v >> 24 & 1 != 0),
                v & 63
            ),
        )
    }
}

#[cfg(test)]
#[test]
fn recorded_timecodes() {
    // 同时核对实际 ABI 入口和 rust-anything 从原版录下的结果。
    let mut count = 0;
    for line in include_str!("../rust/timecode/cases.jsonl").lines() {
        let case: serde_json::Value = serde_json::from_str(line).unwrap();
        let read = |i: usize| case["args"][i].as_i64().unwrap() as i32;
        assert_eq!(case["fn"], "av_timecode_adjust_ntsc_framenum2");
        assert_eq!(
            av_timecode_adjust_ntsc_framenum2(read(0), read(1)),
            case["ok"].as_i64().unwrap() as i32,
            "{line}"
        );
        count += 1;
    }
    assert_eq!(count, 154);
}

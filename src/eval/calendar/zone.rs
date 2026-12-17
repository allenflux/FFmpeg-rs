//! 只读取系统时区数据库中的常规文件。解析 TZif v1/v2/v3/v4 的时间切换表，
//! 不调用宿主 libc 的 mktime，也不向服务进程安装新的全局时区。
use std::{io::Read, path::PathBuf};
fn word(data: &[u8], offset: usize) -> Option<usize> {
    Some(u32::from_be_bytes(data.get(offset..offset + 4)?.try_into().ok()?) as usize)
}
fn zone(data: &[u8], seconds: i64, local: bool) -> Option<i64> {
    let mut pos = 0;
    for width in [4usize, 8] {
        let header = data.get(pos..pos + 44)?;
        if !header.starts_with(b"TZif") {
            return None;
        }
        let utc = word(header, 20)?;
        let std = word(header, 24)?;
        let leap = word(header, 28)?;
        let times = word(header, 32)?;
        let types = word(header, 36)?;
        let chars = word(header, 40)?;
        if times > 1 << 17 || types > 256 || types == 0 {
            return None;
        }
        pos += 44;
        if width == 4 && header[4] != 0 {
            pos += times * 5 + types * 6 + chars + leap * 8 + std + utc;
            continue;
        }
        let index = pos + width * times;
        let records = index + times;
        let read_offset = |n: usize| -> Option<i64> {
            if n >= types {
                return None;
            }
            let n = records + n * 6;
            let offset = i32::from_be_bytes(data.get(n..n + 4)?.try_into().ok()?);
            (offset.unsigned_abs() <= 86400).then_some(i64::from(offset))
        };
        let mut offset = read_offset(0)?;
        for i in 0..times {
            let j = pos + i * width;
            let at = if width == 4 {
                i64::from(i32::from_be_bytes(data.get(j..j + 4)?.try_into().ok()?))
            } else {
                i64::from_be_bytes(data.get(j..j + 8)?.try_into().ok()?)
            };
            if seconds - if local { offset } else { 0 } < at {
                break;
            }
            offset = read_offset(usize::from(*data.get(index + i)?))?;
        }
        return Some(offset);
    }
    None
}
fn fixed(tz: &str) -> Option<i64> {
    if matches!(tz, "" | "UTC" | "GMT" | "UCT" | "Z") {
        return Some(0);
    }
    let clock = tz.strip_prefix("UTC").or_else(|| tz.strip_prefix("GMT"))?;
    let sign = if clock.starts_with('-') { 1 } else { -1 };
    let mut parts = clock.trim_start_matches(['+', '-']).split(':');
    let h = parts.next()?.parse::<u8>().ok()?;
    let m = parts.next().unwrap_or("0").parse::<u8>().ok()?;
    if h > 24 || m > 59 {
        return None;
    }
    Some(sign * (i64::from(h) * 3600 + i64::from(m) * 60))
}
pub(super) fn offset(seconds: i64, local: bool) -> i64 {
    let path = if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim_start_matches(':');
        if let Some(offset) = fixed(tz) {
            return offset;
        }
        let tz = tz.strip_prefix("/usr/share/zoneinfo/").unwrap_or(tz);
        if tz.len() > 255
            || tz.starts_with('/')
            || tz.split('/').any(|s| s.is_empty() || s.starts_with('.'))
        {
            return 0;
        }
        PathBuf::from("/usr/share/zoneinfo").join(tz)
    } else {
        PathBuf::from("/etc/localtime")
    };
    if !path.is_file() {
        return 0;
    }
    let mut data = vec![];
    if let Ok(file) = std::fs::File::open(path)
        && file.take(1 << 20).read_to_end(&mut data).is_ok()
    {
        return zone(&data, seconds, local).unwrap_or(0);
    }
    0
}

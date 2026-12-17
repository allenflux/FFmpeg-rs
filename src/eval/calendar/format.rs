//! strftime 的 C 语言环境格式。由 AVBPrint 统一负责截断和记录理论长度。
use super::*;
const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
impl Tm {
    fn iso(&self) -> (i64, i64) {
        let year = i64::from(self.year) + 1900;
        let day = i64::from(self.yearday) + 1;
        let iso_day = if self.weekday == 0 { 7 } else { self.weekday };
        let mut thursday = day + 4 - i64::from(iso_day);
        let days = |y: i64| {
            if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) {
                366
            } else {
                365
            }
        };
        let y = if thursday <= 0 {
            thursday += days(year - 1);
            year - 1
        } else if thursday > days(year) {
            thursday -= days(year);
            year + 1
        } else {
            year
        };
        (y, (thursday - 1) / 7 + 1)
    }
    fn field(&self, c: char) -> String {
        let month = MONTHS.get(self.month as usize).copied().unwrap_or("???");
        let day = DAYS.get(self.weekday as usize).copied().unwrap_or("???");
        let year = i64::from(self.year) + 1900;
        let m = i64::from(self.month) + 1;
        let y = year.rem_euclid(100);
        let d = self.day;
        let h = self.hour;
        let hour = (i64::from(h) + 11).rem_euclid(12) + 1;
        let min = self.min;
        let s = self.sec;
        let suffix = if h < 12 { "AM" } else { "PM" };
        let w = i64::from(self.weekday);
        let yd = i64::from(self.yearday);
        match c {
            'a' => day[..3].into(),
            'A' => day.into(),
            'b' | 'h' => month[..3].into(),
            'B' => month.into(),
            'c' => format!(
                "{} {} {d:2} {h:02}:{min:02}:{s:02} {year:04}",
                &day[..3],
                &month[..3]
            ),
            'C' => format!("{:02}", year.div_euclid(100)),
            'd' => format!("{d:02}"),
            'e' => format!("{d:2}"),
            'D' | 'x' => format!("{m:02}/{d:02}/{y:02}"),
            'F' => format!("{year:04}-{m:02}-{d:02}"),
            'g' => format!("{:02}", self.iso().0.rem_euclid(100)),
            'G' => format!("{:04}", self.iso().0),
            'H' => format!("{h:02}"),
            'I' => format!("{hour:02}"),
            'j' => format!("{:03}", yd + 1),
            'k' => format!("{h:2}"),
            'l' => format!("{hour:2}"),
            'm' => format!("{m:02}"),
            'M' => format!("{min:02}"),
            'n' => "\n".into(),
            'p' => suffix.to_owned(),
            'P' => suffix.to_ascii_lowercase(),
            'r' => format!("{hour:02}:{min:02}:{s:02} {suffix}"),
            'R' => format!("{h:02}:{min:02}"),
            's' => self.timestamp().saturating_sub(self.offset).to_string(),
            'S' => format!("{s:02}"),
            't' => "\t".into(),
            'T' | 'X' => format!("{h:02}:{min:02}:{s:02}"),
            'u' => {
                if w == 0 {
                    "7".into()
                } else {
                    w.to_string()
                }
            }
            'U' => format!("{:02}", (yd + 7 - w) / 7),
            'V' => format!("{:02}", self.iso().1),
            'w' => w.to_string(),
            'W' => format!("{:02}", (yd + 7 - (w + 6) % 7) / 7),
            'y' => format!("{y:02}"),
            'Y' => format!("{year:04}"),
            'z' if self.isdst < 0 => String::new(),
            'z' => {
                let minutes = self.offset.unsigned_abs() / 60;
                format!(
                    "{}{:02}{:02}",
                    if self.offset < 0 { '-' } else { '+' },
                    minutes / 60,
                    minutes % 60
                )
            }
            'Z' if self.isdst < 0 => String::new(),
            'Z' if self.zone.is_null() => {
                if self.offset == 0 {
                    "UTC".into()
                } else {
                    String::new()
                }
            }
            'Z' => {
                // SAFETY: tm_zone 由调用方提供且在格式化期间为有效的 C 字符串。
                unsafe { text(self.zone).unwrap_or("").to_owned() }
            }
            '%' => "%".into(),
            _ => format!("%{c}"),
        }
    }
    fn render(&self, s: &str) -> Fallible<String> {
        let mut chars = s.chars().peekable();
        let mut output = String::new();
        while let Some(c) = chars.next() {
            if c != '%' {
                output.push(c);
                continue;
            }
            let mut capital = false;
            let mut pad = None;
            let mut width = 0;
            while let Some(&flag) = chars.peek() {
                match flag {
                    '^' => capital = true,
                    '_' | '0' | '-' => pad = Some(flag),
                    'E' | 'O' => {}
                    '1'..='9' => {
                        while let Some(d) = chars.peek().and_then(|c| c.to_digit(10)) {
                            chars.next();
                            width = width * 10 + d as usize;
                            if width > 4096 {
                                return Err(EINVAL);
                            }
                        }
                        continue;
                    }
                    _ => break,
                }
                chars.next();
            }
            let Some(key) = chars.next() else {
                output.push('%');
                break;
            };
            let mut item = self.field(key);
            if capital {
                item.make_ascii_uppercase()
            }
            let digits = item.len();
            if pad.is_some() || width > 0 {
                let value = item.trim_start_matches(['0', ' ']);
                let value = if value.is_empty() && !item.is_empty() {
                    "0"
                } else {
                    value
                };
                let n = if width == 0 { digits } else { width };
                if pad != Some('-') {
                    output.extend(std::iter::repeat_n(
                        if pad == Some('_') { ' ' } else { '0' },
                        n.saturating_sub(value.len()),
                    ))
                }
                output.push_str(value)
            } else {
                output.push_str(&item)
            }
            if output.len() > 1 << 20 {
                return Err(ENOMEM);
            }
        }
        Ok(output)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bprint_strftime(
    out: *mut crate::bprint::Print,
    fmt: *const c_char,
    tm: *const Tm,
) {
    // SAFETY: 传入完整有效的 struct tm 和 AVBPrint。append 在临时字符串析构前复制字节。
    unsafe {
        if out.is_null() {
            return;
        }
        if let Some(t) = tm.as_ref()
            && let Ok(value) = text(fmt).and_then(|s| t.render(s))
        {
            crate::bprint::append(out, value.as_bytes())
        }
    }
}

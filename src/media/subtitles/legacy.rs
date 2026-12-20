// SPDX-License-Identifier: LGPL-2.1-or-later
//! SAMI、RealText 与 JACOsub 文档按同步标记或脚本指令切分。
use super::{Document, Event, Result, formats::clock, markup};

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    for field in tag.split_ascii_whitespace() {
        if let Some((k, v)) = field.split_once('=')
            && k.eq_ignore_ascii_case(name)
        {
            return Some(v.trim_end_matches('/').trim_matches(['"', '\'']));
        }
    }
    None
}

fn collapsed(mut text: &str, strip: bool) -> String {
    let mut out = String::new();
    let mut space = strip;
    while let Some(ch) = text.chars().next() {
        text = &text[ch.len_utf8()..];
        if ch == '<'
            && let Some(end) = text.as_bytes().iter().take(512).position(|&b| b == b'>')
        {
            let (tag, tail) = (&text[..end], &text[end + 1..]);
            if matches!(tag.to_ascii_lowercase().as_str(), "br" | "br/" | "br /") {
                out.push_str("\\N");
                text = tail;
                continue;
            }
            if strip {
                text = tail;
                continue;
            }
        }
        if ch.is_ascii_whitespace() {
            if !space {
                out.push(' ');
            }
            space = true;
        } else {
            out.push(ch);
            space = false;
        }
    }
    out
}

pub(super) fn smil(doc: &mut Document, text: &str) -> Result<()> {
    let lower = text.to_ascii_lowercase();
    if doc.source == "realtext" {
        let mut duration = 60000;
        let mut first = 0;
        let mut start = 0;
        let mut end = 0;
        // 畸形嵌套标签不可让相邻时间标记的字节区间发生反向重叠。
        let mut consumed = 0;
        for (i, _) in lower.match_indices('<') {
            if i < consumed {
                return Err("RealText 标签嵌套错误".into());
            }
            let Some((tag, _)) = text[i + 1..].split_once('>') else {
                break;
            };
            consumed = i + tag.len() + 2;
            let name = tag.split_ascii_whitespace().next().unwrap_or("");
            if name.eq_ignore_ascii_case("window") {
                duration = attribute(tag, "duration")
                    .and_then(|s| clock(s, 10))
                    .unwrap_or(duration);
                first = i + tag.len() + 2;
            } else if name.eq_ignore_ascii_case("time") {
                let body = collapsed(&text[first..i], true);
                if !body.is_empty() {
                    doc.add(start, Some(end), &body)?;
                }
                first = i + tag.len() + 2;
                start = attribute(tag, "begin")
                    .and_then(|s| clock(s, 10))
                    .unwrap_or(0);
                end = attribute(tag, "end")
                    .and_then(|s| clock(s, 10))
                    .unwrap_or(start + duration);
            }
        }
        let body = collapsed(&text[first..], true);
        if !body.is_empty() {
            doc.add(start, Some(end), &body)?;
        }
        return Ok(());
    }
    let mut source = String::new();
    let mut marks = lower.match_indices("<sync").map(|(i, _)| i).peekable();
    while let Some(i) = marks.next() {
        let next = marks.peek().copied().unwrap_or(text.len());
        let Some((tag, body)) = text[i..next].split_once('>') else {
            continue;
        };
        let start = attribute(tag, "start")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let folded = body.to_ascii_lowercase();
        let mut paragraphs = folded
            .match_indices("<p")
            .filter(|(i, _)| {
                folded
                    .as_bytes()
                    .get(i + 2)
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
            })
            .map(|(i, _)| i)
            .peekable();
        let mut content = String::new();
        let mut empty = false;
        while let Some(index) = paragraphs.next() {
            let end = paragraphs.peek().copied().unwrap_or(body.len());
            let Some((attrs, inner)) = body[index..end].split_once('>') else {
                break;
            };
            let raw = inner.trim_start();
            if raw.starts_with("&nbsp;") {
                empty = true;
                break;
            }
            if attribute(attrs, "id").is_some_and(|id| id.eq_ignore_ascii_case("source")) {
                source = markup::html(&collapsed(raw, false), false);
            } else {
                if !content.is_empty() {
                    content.push_str("\\N");
                }
                content.push_str(&collapsed(raw, false));
            }
        }
        // 清屏事件也参与下一条开始时间的计算，输出前再丢弃。
        let payload = if empty {
            String::new()
        } else {
            let mut body = markup::html(&content, false);
            if !source.is_empty() {
                body = format!("{{\\i1}}{source}{{\\i0}}\\N{body}");
            }
            body
        };
        doc.add(start, None, &payload)?;
    }
    Ok(())
}

fn jaco_time(s: &str, rate: i64) -> Option<i64> {
    let sign = if s.starts_with('-') { -1 } else { 1 };
    let s = s.trim_start_matches(['+', '-']);
    let ticks = if let Some(count) = s.strip_prefix('@') {
        count.parse::<i64>().ok()?
    } else {
        let (main, tail) = s.split_once('.').unwrap_or((s, "0"));
        (clock(main, 1)? / 1000)
            .checked_mul(rate)?
            .checked_add(tail.parse().ok()?)?
    };
    ticks
        .checked_mul(sign * 1000)?
        .checked_div(rate)
        .filter(|t| t.unsigned_abs() <= 1_000_000_000_000)
}

fn jaco_text(raw: &str) -> String {
    let mut text = raw.trim_start();
    let mut out = String::new();
    if let Some((directives, body)) = text.split_once(char::is_whitespace)
        && directives.starts_with(|c: char| c.is_ascii_alphabetic())
    {
        let upper = directives.to_ascii_uppercase();
        let vertical = if upper.contains("VT") {
            6
        } else if upper.contains("VM") {
            3
        } else {
            0
        };
        let horizontal = if upper.contains("JL") {
            1
        } else if upper.contains("JR") {
            3
        } else {
            2
        };
        if ["VT", "VM", "VB", "JL", "JR", "JC"]
            .iter()
            .any(|s| upper.contains(s))
        {
            out.push_str(&format!("{{\\an{}}}", vertical + horizontal));
        }
        text = body.trim_start();
    }
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let Some(next) = chars.next() else {
                break;
            };
            match next {
                'n' => out.push_str("\\N"),
                'N' => out.push_str("{\\r}"),
                'i' | 'I' | 'b' | 'B' | 'u' | 'U' => out.push_str(&format!(
                    "{{\\{}{}}}",
                    next.to_ascii_lowercase(),
                    u8::from(next.is_ascii_uppercase())
                )),
                other => out.push(other),
            }
        } else if ch == '~' {
            out.push_str("\\h");
        } else {
            out.push(ch);
        }
    }
    out
}

pub(super) fn jacosub(doc: &mut Document, text: &str) -> Result<()> {
    let mut rate = 30;
    let mut shift = 0;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(' ') else {
            continue;
        };
        match key.to_ascii_uppercase().as_str() {
            "#TIMERES" | "#T" => {
                rate = value.trim().parse::<i64>()?;
                if !(1..=100000).contains(&rate) {
                    return Err("无效的 JACOsub 时间分辨率".into());
                }
                doc.header.push_str(&format!("#T {rate}\n"));
            }
            "#SHIFT" | "#S" => {
                shift = jaco_time(value.trim(), rate).ok_or("无效的 JACOsub 时间偏移")?;
                doc.header.push_str(&format!("#S {}\n", value.trim()));
            }
            _ => {}
        }
    }
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let Some((first, rest)) = line.trim_start().split_once(char::is_whitespace) else {
            continue;
        };
        let Some((last, body)) = rest.trim_start().split_once(char::is_whitespace) else {
            continue;
        };
        let (Some(start), Some(end)) = (jaco_time(first, rate), jaco_time(last, rate)) else {
            continue;
        };
        let mut raw = String::from(line);
        let mut content = String::from(body);
        while content.ends_with('\\')
            && let Some(extra) = lines.next()
        {
            raw.push('\n');
            raw.push_str(extra);
            content.pop();
            content.push_str(extra.trim_start());
        }
        raw.push('\n');
        doc.push(Event {
            start: start + shift,
            duration: Some(end - start),
            body: jaco_text(&content),
            fields: raw,
            layer: 0,
        })?;
    }
    Ok(())
}

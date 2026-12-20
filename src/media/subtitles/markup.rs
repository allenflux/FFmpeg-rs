// SPDX-License-Identifier: LGPL-2.1-or-later
//! 文本字幕样式到 ASS 覆盖码的转换，参考 FFmpeg libavcodec/htmlsubtitles.c、microdvddec.c。
use super::{Document, Event};
use std::fmt::Write;

#[derive(Default, Clone)]
pub(super) struct Font {
    pub name: String,
    pub size: u32,
    pub color: Option<u32>,
}

fn rgb_color(s: &str) -> Option<u32> {
    let [r, g, b, _] = crate::convert::parse_color(s.strip_prefix('#').unwrap_or(s))?;
    Some(u32::from_le_bytes([r, g, b, 0]))
}

fn font(out: &mut String, stack: &mut Vec<Font>, close: bool, mut attrs: &str) {
    if close {
        if let Some(old) = stack.pop() {
            let new = stack.last().cloned().unwrap_or_default();
            if old.size != 0 && old.size != new.size {
                if new.size == 0 {
                    out.push_str("{\\fs}");
                } else {
                    let _ = write!(out, "{{\\fs{}}}", new.size);
                }
            }
            if old.color.is_some() && old.color != new.color {
                if let Some(c) = new.color {
                    let _ = write!(out, "{{\\c&H{c:X}&}}");
                } else {
                    out.push_str("{\\c}");
                }
            }
            if !old.name.is_empty() && old.name != new.name {
                let _ = write!(out, "{{\\fn{}}}", new.name);
            }
        }
    } else if stack.len() < 15 {
        let mut state = stack.last().cloned().unwrap_or_default();
        while let Some((name, tail)) = attrs.trim_start().split_once('=') {
            let (val, rest) = if let Some(quoted) = tail.strip_prefix('"') {
                quoted.split_once('"').unwrap_or((quoted, ""))
            } else {
                tail.split_once(' ').unwrap_or((tail, ""))
            };
            match name.to_ascii_lowercase().as_str() {
                "size" => {
                    if let Ok(n) = val.trim_end_matches(|c: char| !c.is_ascii_digit()).parse() {
                        state.size = n;
                        let _ = write!(out, "{{\\fs{n}}}");
                    }
                }
                "face" => {
                    state.name = val.into();
                    let _ = write!(out, "{{\\fn{val}}}");
                }
                "color" => {
                    if let Some(c) = rgb_color(val) {
                        state.color = Some(c);
                        let _ = write!(out, "{{\\c&H{c:X}&}}");
                    }
                }
                _ => {}
            }
            attrs = rest;
        }
        stack.push(state);
    }
}

pub(super) fn html(mut text: &str, vtt: bool) -> String {
    let mut out = String::new();
    let mut fonts = Vec::new();
    let mut leading = true;
    let mut aligned = 0;
    let mut missing = false;
    while let Some(ch) = text.chars().next() {
        text = &text[ch.len_utf8()..];
        match ch {
            '\n' => {
                if !vtt {
                    if leading {
                        break;
                    }
                    while out.ends_with(' ') {
                        out.pop();
                    }
                }
                out.push_str("\\N");
                leading = true;
                continue;
            }
            ' ' if leading && !vtt => continue,
            '{' if !vtt => {
                if text.starts_with("\\an")
                    && text.as_bytes().get(3).is_some_and(u8::is_ascii_digit)
                    && text.as_bytes().get(4) == Some(&b'}')
                {
                    aligned += 1;
                }
                let micro = text.as_bytes().get(1) == Some(&b':')
                    && b"CcFfoPSsYy".contains(&text.as_bytes()[0]);
                if !missing && ((aligned != 1 && text.starts_with('\\')) || micro) {
                    if let Some((_, tail)) = text.split_once('}') {
                        text = tail;
                        continue;
                    }
                    missing = true;
                }
                out.push(ch);
            }
            '{' if vtt => out.push_str("\\{{}"),
            '<' => {
                let mut likely = true;
                while text.starts_with('<') {
                    out.push('<');
                    text = &text[1..];
                    likely = false;
                }
                let close = text.starts_with('/');
                let body = text.strip_prefix('/').unwrap_or(text);
                let end = body
                    .as_bytes()
                    .iter()
                    .take(128)
                    .position(|&b| b == b'<' || b == b'>');
                if let Some(i) = end
                    && body.as_bytes()[i] == b'>'
                {
                    let raw = &body[..i];
                    let (tag, attributes) = raw
                        .trim_start()
                        .split_once(' ')
                        .unwrap_or((raw.trim_start(), ""));
                    let tag = tag.to_ascii_lowercase();
                    likely = (likely || close)
                        && !raw.starts_with(' ')
                        && tag
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'/'));
                    match tag.as_str() {
                        "i" | "b" | "u" => {
                            let _ = write!(out, "{{\\{tag}{}}}", u8::from(!close));
                        }
                        "s" if !vtt => {
                            let _ = write!(out, "{{\\s{}}}", u8::from(!close));
                        }
                        "font" if !vtt => font(&mut out, &mut fonts, close, attributes),
                        "br" | "br/" if !vtt => out.push_str("\\N"),
                        _ if !likely && !vtt => {
                            out.push('<');
                            leading = false;
                            continue;
                        }
                        _ => {}
                    }
                    text = &body[i + 1..];
                } else {
                    out.push(ch);
                }
            }
            '&' if vtt => {
                let entities = [
                    ("amp;", "&"),
                    ("gt;", ">"),
                    ("lt;", "<"),
                    ("lrm;", "\u{200e}"),
                    ("rlm;", "\u{200f}"),
                    ("nbsp;", "\\h"),
                ];
                if let Some((code, val)) = entities.iter().find(|(code, _)| text.starts_with(code))
                {
                    out.push_str(val);
                    text = &text[code.len()..];
                } else {
                    out.push('&');
                }
            }
            _ => out.push(ch),
        }
        leading = false;
    }
    if !vtt {
        while out.ends_with("\\N") {
            out.truncate(out.len() - 2);
        }
        while out.ends_with(' ') {
            out.pop();
        }
    }
    out
}

fn micro_tags(mut raw: &str) -> (Vec<(char, &str)>, &str) {
    let mut tags = Vec::new();
    while let Some((tag, rest)) = raw.strip_prefix('{').and_then(|s| s.split_once('}')) {
        let Some((name, value)) = tag.split_once(':') else {
            break;
        };
        if name.len() != 1 {
            break;
        }
        tags.push((name.as_bytes()[0] as char, value));
        raw = rest;
    }
    (tags, raw)
}

pub(super) fn micro_font(header: &str) -> Font {
    let mut font = Font::default();
    let Some(styles) = header.strip_prefix("{DEFAULT}{}") else {
        return font;
    };
    for (name, value) in micro_tags(styles).0 {
        match name.to_ascii_lowercase() {
            'f' => font.name = value.into(),
            's' => font.size = value.parse().unwrap_or(0),
            'c' => font.color = u32::from_str_radix(value.trim_start_matches('$'), 16).ok(),
            _ => {}
        }
    }
    font
}

fn micro(raw: &str) -> String {
    let mut out = String::new();
    let mut lines = raw.split('|').peekable();
    while let Some(line) = lines.next() {
        let (mut tags, text) = micro_tags(line);
        tags.sort_by_key(|(c, _)| "yYcCfFsSpo".find(*c));
        let mut close = Vec::new();
        for (name, value) in tags {
            match name {
                'Y' | 'y' => {
                    for style in "ibus".chars().filter(|&c| value.contains(c)) {
                        let _ = write!(out, "{{\\{style}1}}");
                        if name == 'y' {
                            close.push(format!("{{\\{style}0}}"));
                        }
                    }
                }
                'c' | 'C' => {
                    if let Ok(c) = u32::from_str_radix(value.trim_start_matches('$'), 16) {
                        let _ = write!(out, "{{\\c&H{c:06X}&}}");
                        if name == 'c' {
                            close.push("{\\c}".into());
                        }
                    }
                }
                'f' | 'F' | 's' | 'S' => {
                    let tag = if name.eq_ignore_ascii_case(&'f') {
                        "fn"
                    } else {
                        "fs"
                    };
                    let _ = write!(out, "{{\\{tag}{value}}}");
                    if name.is_ascii_lowercase() {
                        close.push(format!("{{\\{tag}}}"));
                    }
                }
                'o' => {
                    let _ = write!(out, "{{\\pos({value})}}");
                }
                'P' if value == "0" => out.push_str("{\\an8}"),
                _ => {}
            }
        }
        out.push_str(text);
        if lines.peek().is_some() {
            for end in close.iter().rev() {
                out.push_str(end);
            }
            out.push_str("\\N");
        }
    }
    out
}

pub(super) fn ass(doc: &Document, event: &Event) -> String {
    let body = &event.body;
    match doc.source {
        "srt" => format!("{}{}", event.fields, html(body, false)),
        "webvtt" => html(body, true),
        "sami" => body.to_owned(),
        "microdvd" => micro(body),
        "mpl2" => {
            let mut out = String::new();
            let mut parts = body.split('|').peekable();
            while let Some(mut part) = parts.next() {
                let mut styled = false;
                while let Some(mark) = part.chars().next() {
                    let tag = match mark {
                        '/' => 'i',
                        '\\' => 'b',
                        '_' => 'u',
                        _ => break,
                    };
                    let _ = write!(out, "{{\\{tag}1}}");
                    part = &part[1..];
                    styled = true;
                }
                out.push_str(part);
                if parts.peek().is_some() {
                    if styled {
                        out.push_str("{\\r}");
                    }
                    out.push_str("\\N");
                }
            }
            out
        }
        "stl" | "vplayer" | "pjs" | "subviewer1" => body.replace('|', "\\N"),
        "subviewer" => body.replace("[br]", "\\N").replace('\n', "\\N"),
        "ass" | "realtext" | "jacosub" => body.to_owned(),
        _ => body.replace('\n', "\\N"),
    }
}

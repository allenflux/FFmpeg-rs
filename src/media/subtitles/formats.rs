// SPDX-License-Identifier: LGPL-2.1-or-later
//! 文本字幕解封装，按原容器记录时间单位，避免从帧号反复换算导致漂移。
use super::{Document, Event, Job, Result, extension};

pub(super) fn identify(job: &Job, text: &str) -> Result<&'static str> {
    let ext = extension(&job.input);
    let requested = job.input_fmt.as_deref().unwrap_or(&ext);
    let start = text.trim_start();
    let kind = match requested {
        "srt" | "sub" if start.starts_with('{') => "microdvd",
        "sub" if start.starts_with("[INFORMATION]") => "subviewer",
        "sub" if start.starts_with("[TITLE]") => "subviewer1",
        "sub" if text.lines().any(|l| l.starts_with("FORMAT=")) => "mpsub",
        "txt" if start.starts_with('[') => "mpl2",
        "txt" | "vplayer" => "vplayer",
        "srt" => "srt",
        "vtt" | "webvtt" => "webvtt",
        "ass" | "ssa" => "ass",
        "aqt" | "aqtitle" => "aqtitle",
        "mpsub" => "mpsub",
        "mpl2" => "mpl2",
        "microdvd" => "microdvd",
        "pjs" => "pjs",
        "stl" => "stl",
        "subviewer" => "subviewer",
        "subviewer1" => "subviewer1",
        "rt" | "realtext" => "realtext",
        "lrc" => "lrc",
        "smi" | "sami" => "sami",
        "jss" | "jacosub" => "jacosub",
        _ => return Err("未识别的文本字幕格式".into()),
    };
    Ok(kind)
}

pub(super) fn clock(s: &str, unit: i64) -> Option<i64> {
    let (main, fraction) = s.trim().split_once(['.', ',']).unwrap_or((s.trim(), "0"));
    let mut total = 0i64;
    for part in main.split(':') {
        total = total
            .checked_mul(60)?
            .checked_add(part.parse::<i64>().ok()?)?;
    }
    let result = total
        .checked_mul(1000)?
        .checked_add(fraction.parse::<i64>().ok()?.checked_mul(unit)?)?;
    (result.unsigned_abs() <= 1_000_000_000_000).then_some(result)
}

fn fields(line: &str, open: char, close: char) -> Option<(&str, &str, &str)> {
    let (a, tail) = line.strip_prefix(open)?.split_once(close)?;
    let (b, payload) = tail.strip_prefix(open)?.split_once(close)?;
    Some((a, b, payload))
}

fn line_event(doc: &mut Document, line: &str) -> Result<()> {
    match doc.source {
        "mpl2" => {
            if let Some((a, b, payload)) = fields(line, '[', ']') {
                doc.tick = 100.;
                doc.add(a.parse()?, b.parse().ok(), payload.trim_start())?;
            }
        }
        "microdvd" => {
            if let Some((a, b, payload)) = fields(line, '{', '}') {
                if a == "DEFAULT" {
                    doc.header = line.into();
                } else if let Ok(start) = a.parse::<i64>() {
                    let fps = payload
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<f64>().ok());
                    if start <= 1
                        && let Some(fps) = fps.filter(|x| *x > 3. && *x < 100.)
                    {
                        doc.tick = 1000. / fps;
                    } else if !payload.is_empty() {
                        doc.add(start, b.parse().ok(), payload)?;
                    }
                }
            }
        }
        "pjs" | "stl" => {
            let mut parts = line.splitn(3, ',').map(str::trim);
            if let (Some(a), Some(b), Some(payload)) = (parts.next(), parts.next(), parts.next()) {
                if doc.source == "pjs" {
                    doc.tick = 100.;
                    doc.add(a.parse()?, Some(b.parse()?), payload.trim_matches('"'))?;
                } else {
                    let parse = |s: &str| {
                        let (base, cs) = s.rsplit_once(':')?;
                        clock(&format!("{base}.{cs}"), 10)
                    };
                    if let (Some(start), Some(end)) = (parse(a), parse(b)) {
                        doc.add(start, Some(end), payload)?;
                    }
                }
            }
        }
        "vplayer" => {
            if let Some((h, tail)) = line.split_once(':')
                && let Some((m, rest)) = tail.split_once(':')
                && let Some((s, body)) = rest.split_once([' ', ':', '='])
                && let Some(start) = clock(&format!("{h}:{m}:{s}"), 10)
            {
                doc.add(start, None, body)?;
            }
        }
        "lrc" => {
            let mut times = Vec::new();
            let mut rest = line;
            while let Some((head, tail)) = rest.strip_prefix('[').and_then(|s| s.split_once(']')) {
                let raw = head.trim_start_matches(['+', '-']);
                if let Some((_, frac)) = raw.split_once('.')
                    && let Some(ms) = clock(raw, if frac.len() == 3 { 1 } else { 10 })
                {
                    times.push(if head.starts_with('-') { -ms } else { ms });
                } else if head.contains(':') {
                    doc.header.push_str(&format!("[{head}]\n"));
                }
                rest = tail;
            }
            for ts in times {
                doc.add(ts, None, rest)?;
            }
        }
        "ass" => {
            if let Some(line) = line.strip_prefix("Dialogue:") {
                let mut split = line.trim_start().splitn(4, ',');
                let layer = split.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                if let (Some(start), Some(end), Some(fields)) = (
                    split.next().and_then(|s| clock(s, 10)),
                    split.next().and_then(|s| clock(s, 10)),
                    split.next(),
                ) {
                    let mut parts = fields.splitn(7, ',');
                    let prefix = parts.by_ref().take(6).collect::<Vec<_>>().join(",");
                    if let Some(body) = parts.next() {
                        doc.push(Event {
                            start,
                            duration: Some(end - start),
                            body: body.into(),
                            layer,
                            fields: prefix,
                        })?;
                    }
                }
            } else if doc.events.is_empty() && !(line.is_empty() && doc.header.contains("[Events]"))
            {
                doc.header.push_str(line);
                doc.header.push('\n');
            } else {
                doc.trailer.push_str(line);
                doc.trailer.push('\n');
            }
        }
        _ => return Err("该字幕解封装格式尚未支持".into()),
    }
    Ok(())
}

fn subtitles(doc: &mut Document, text: &str) -> Result<()> {
    let vtt = doc.source == "webvtt";
    if vtt {
        for block in text.split("\n\n") {
            let mut lines = block.trim_matches('\n').lines();
            let Some(first) = lines.next() else {
                continue;
            };
            if first.starts_with("NOTE") || first.starts_with("WEBVTT") {
                continue;
            }
            let timing = if first.contains("-->") {
                first
            } else {
                lines.next().unwrap_or_default()
            };
            if let Some((a, b)) = timing.split_once("-->")
                && let Some(start) = clock(a, 1)
                && let Some(end) = b.split_whitespace().next().and_then(|x| clock(x, 1))
            {
                let mut body = String::new();
                for line in lines {
                    if !body.is_empty() {
                        body.push('\n');
                    }
                    body.push_str(line);
                }
                if !body.is_empty() {
                    doc.add(start, Some(end), &body)?;
                }
            }
        }
        return Ok(());
    }
    let mut current = None;
    let mut position = String::new();
    let mut payload = String::new();
    let mut number = "";
    // 连续空行不能决定 SRT 事件是否结束。先缓存开头为数字的一行，等下一行确认其用途。
    for line in text.lines().filter(|s| !s.is_empty()) {
        if let Some((a, b)) = line.split_once("-->")
            && let Some(start) = clock(a, 1)
            && let Some(end) = b.split_whitespace().next().and_then(|s| clock(s, 1))
        {
            if let Some((s, e)) = current {
                if payload.is_empty() && !number.trim().chars().all(|ch| ch.is_ascii_digit()) {
                    payload.push_str(number);
                }
                if !payload.is_empty() {
                    doc.add(s, Some(e), payload.trim_end_matches('\n'))?;
                    if let Some(event) = doc.events.last_mut() {
                        event.fields = std::mem::take(&mut position);
                    }
                }
            }
            payload.clear();
            number = "";
            current = Some((start, end));
            position.clear();
            // SubRip 的定位框以 DVD 的 720×480 为基准，缩放到 ASS 的 384×288。
            let mut fields = b.split_whitespace().skip(1);
            let mut take = |key: &str| {
                fields
                    .next()?
                    .strip_prefix(key)?
                    .parse::<i32>()
                    .ok()
                    .filter(|n| *n >= 0)
                    .map(i64::from)
            };
            if let (Some(x1), Some(x2), Some(y1), Some(y2)) =
                (take("X1:"), take("X2:"), take("Y1:"), take("Y2:"))
            {
                let (align, x, y) = if x2 >= x1 && y2 >= y1 && (x1 != x2 || y1 != y2) {
                    (5, (x1 + x2) / 2, (y1 + y2) / 2)
                } else {
                    (1, x1, y1)
                };
                position = format!(
                    "{{\\an{align}}}{{\\pos({},{})}}",
                    x * 384 / 720,
                    y * 288 / 480
                );
            }
            continue;
        }
        if current.is_none() {
            continue;
        }
        if !number.is_empty() {
            payload.push_str(number);
            payload.push('\n');
            number = "";
        }
        if line
            .trim_start()
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_digit)
        {
            number = line;
        } else {
            payload.push_str(line);
            payload.push('\n');
        }
    }
    if let Some((start, end)) = current {
        payload.push_str(number);
        if !payload.is_empty() {
            doc.add(start, Some(end), payload.trim_end_matches('\n'))?;
            if let Some(event) = doc.events.last_mut() {
                event.fields = position;
            }
        }
    }
    Ok(())
}

fn blocks(doc: &mut Document, text: &str) -> Result<()> {
    let mut cursor = 0.;
    let mut scale = 1000.;
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let (start, end) = if doc.source == "mpsub" {
            if let Some(fmt) = line.strip_prefix("FORMAT=") {
                if let Some(rate) = fmt
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|x| *x > 0. && x.is_finite())
                {
                    scale = 1000. / rate;
                }
                continue;
            }
            let mut parts = line.split_whitespace();
            let (Some(wait), Some(span)) = (
                parts.next().and_then(|s| s.parse::<f64>().ok()),
                parts.next().and_then(|s| s.parse::<f64>().ok()),
            ) else {
                continue;
            };
            let start = cursor + wait * scale;
            cursor = start + span * scale;
            (start.round() as i64, cursor.round() as i64)
        } else {
            let Some((a, b)) = line.split_once(',') else {
                continue;
            };
            let (Some(start), Some(end)) = (clock(a, 10), clock(b, 10)) else {
                continue;
            };
            (start, end)
        };
        let mut body = String::new();
        while let Some(&item) = lines.peek() {
            if item.is_empty()
                || (doc.source == "subviewer" && item.starts_with('[') && !item.starts_with("[br]"))
            {
                break;
            }
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(item);
            lines.next();
        }
        if !body.is_empty() {
            doc.add(start, Some(end), &body)?;
        }
    }
    Ok(())
}

fn numbered(doc: &mut Document, text: &str) -> Result<()> {
    let mut delay = 0;
    let mut prev = None;
    let mut lines = text.lines();
    let mut body = String::new();
    while let Some(line) = lines.next() {
        if line == "[DELAY]" && doc.source == "subviewer1" {
            delay = lines
                .next()
                .and_then(|n| n.parse::<i32>().ok())
                .map_or(0, |n| i64::from(n) * 1000);
            continue;
        }
        let time = if doc.source == "aqtitle" {
            line.strip_prefix("-->>")
                .and_then(|n| n.trim().parse::<i64>().ok())
        } else {
            line.strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .and_then(|s| clock(s, 1))
                .map(|t| t + delay)
        };
        if let Some(t) = time {
            if let Some(start) = prev
                && !body.is_empty()
            {
                doc.add(start, Some(t), &body)?;
            }
            prev = Some(t);
            body.clear();
        } else if prev.is_some()
            && !line.is_empty()
            && (doc.source == "aqtitle" || body.is_empty())
            && !line.starts_with("********")
        {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(line);
        }
    }
    if let Some(start) = prev
        && !body.is_empty()
    {
        doc.add(start, None, &body)?;
    }
    Ok(())
}

pub(super) fn parse(job: &Job, doc: &mut Document, text: &str) -> Result<()> {
    let rate = job.text_sub.rate;
    if rate.is_some() && !matches!(doc.source, "aqtitle" | "microdvd") {
        return Err("-subfps 仅用于帧制字幕".into());
    }
    match doc.source {
        "aqtitle" | "subviewer1" => {
            if doc.source == "aqtitle" {
                doc.tick = 1000. / rate.unwrap_or(25.);
            }
            numbered(doc, text)?;
        }
        "mpsub" | "subviewer" => blocks(doc, text)?,
        "realtext" | "sami" => super::legacy::smil(doc, text)?,
        "jacosub" => super::legacy::jacosub(doc, text)?,
        "srt" | "webvtt" => subtitles(doc, text)?,
        _ => {
            if doc.source == "microdvd" {
                doc.tick = 1000. / rate.unwrap_or(23.976);
            }
            for line in text.lines() {
                line_event(doc, line)?;
            }
        }
    }
    Ok(())
}

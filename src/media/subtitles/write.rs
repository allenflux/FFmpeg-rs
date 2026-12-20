// SPDX-License-Identifier: LGPL-2.1-or-later
//! 各字幕容器分别处理舍入、换行、样式、时间偏移与逐事件输出。
use super::{
    Document, Job, Result, extension, markup,
    scc::{Counted, render},
};
use std::fmt::Write as _;
use std::io::{BufWriter, Write};

#[derive(PartialEq, Eq, Clone, Copy)]
enum Format {
    Ass,
    Subrip,
    Text,
    SrtCopy,
    WebVtt,
    Lrc,
    MicroDvd,
    Ttml,
}

fn timestamp(t: i64, full: bool) -> String {
    let mut text = render::srt_time(t).replace(',', ".");
    if !full && text.starts_with("00:") {
        text.drain(..3);
    }
    text
}

fn close_tags(out: &mut String, stack: &mut Vec<char>, first: usize) {
    for tag in stack.drain(first..).rev() {
        if tag == 'f' {
            out.push_str("</font>");
        } else {
            let _ = write!(out, "</{tag}>");
        }
    }
}

fn convert(mut text: &str, fmt: Format, start: i64, end: i64) -> String {
    let mut out = String::new();
    let mut stack = Vec::new();
    let mut next = start;
    let mut aligned = false;
    // 遇到没有闭合的覆盖码后不再从每一个左花括号扫描到事件末尾。
    let last_close = text.rfind('}').map_or(0, |n| text.len() - n);
    while let Some(ch) = text.chars().next() {
        text = &text[ch.len_utf8()..];
        if ch == '{'
            && text.starts_with('\\')
            && last_close > 0
            && text.len() >= last_close
            && let Some((codes, tail)) = text.split_once('}')
        {
            text = tail;
            for code in codes.split('\\').skip(1) {
                if fmt == Format::WebVtt && code.starts_with(['k', 'K']) {
                    let value = code[1..].trim_start_matches(['f', 'o']);
                    if let Ok(cs) = value.parse::<u32>() {
                        if next > start && next < end {
                            let _ = write!(out, "<{}>", timestamp(next, false));
                        }
                        next += i64::from(cs) * 10;
                    }
                }
                if !matches!(fmt, Format::WebVtt | Format::Subrip) {
                    continue;
                }
                let Some(tag) = code.chars().next() else {
                    continue;
                };
                if ("biu".contains(tag) || (tag == 's' && fmt == Format::Subrip))
                    && matches!(&code[1..], "0" | "1")
                {
                    if code.ends_with('1') {
                        let _ = write!(out, "<{tag}>");
                        stack.push(tag);
                    } else if let Some(i) = stack.iter().rposition(|&item| item == tag) {
                        close_tags(&mut out, &mut stack, i);
                    }
                } else if fmt == Format::Subrip {
                    if !aligned && code.starts_with("an") {
                        let _ = write!(out, "{{\\{code}}}");
                        aligned = true;
                    } else if let Some((attr, param)) = code
                        .strip_prefix("fn")
                        .map(|s| ("face", s))
                        .or_else(|| code.strip_prefix("fs").map(|s| ("size", s)))
                        .or_else(|| code.strip_prefix('c').map(|s| ("color", s)))
                    {
                        if param.is_empty() {
                            if let Some(i) = stack.iter().rposition(|&item| item == 'f') {
                                close_tags(&mut out, &mut stack, i);
                            }
                        } else {
                            if attr == "color" {
                                let Ok(bgr) = u32::from_str_radix(
                                    param.trim_start_matches("&H").trim_end_matches('&'),
                                    16,
                                ) else {
                                    continue;
                                };
                                let rgb = bgr.swap_bytes() >> 8;
                                let _ = write!(out, "<font color=\"#{rgb:06x}\">");
                            } else {
                                let _ = write!(out, "<font {attr}=\"{param}\">");
                            }
                            stack.push('f');
                        }
                    }
                }
            }
        } else if ch == '\\' && text.starts_with(['N', 'n']) {
            out.push_str(if fmt == Format::Ttml { "<br/>" } else { "\n" });
            text = &text[1..];
        } else if fmt == Format::Ttml {
            match ch {
                '&' => out.push_str("&amp;"),
                '>' => out.push_str("&gt;"),
                '<' => out.push_str("&lt;"),
                _ => out.push(ch),
            }
        } else {
            out.push(ch);
        }
    }
    if fmt == Format::WebVtt && next > start && next < end {
        let _ = write!(out, "<{}>", timestamp(next, false));
    }
    close_tags(&mut out, &mut stack, 0);
    out
}

fn lrc_time(ms: i64, precision: u8) -> String {
    let t = if precision == 3 {
        ms
    } else {
        render::centis(ms)
    };
    let unit = if precision == 3 { 1000 } else { 100 };
    let sign = if t < 0 { "-" } else { "" };
    let t = t.abs();
    format!(
        "{sign}{:02}:{:02}.{:0width$}",
        t / unit / 60,
        t / unit % 60,
        t % unit,
        width = precision as usize
    )
}

const TTML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<tt
  xmlns="http://www.w3.org/ns/ttml"
  xmlns:ttm="http://www.w3.org/ns/ttml#metadata"
  xmlns:tts="http://www.w3.org/ns/ttml#styling"
  xmlns:ttp="http://www.w3.org/ns/ttml#parameter"
  ttp:cellResolution="384 288"
  xml:lang="">
  <head>
    <layout>
      <region xml:id="Default"
        tts:origin="3% 0%"
        tts:extent="97% 97%"
        tts:displayAlign="after"
        tts:textAlign="center"
        tts:fontSize="16c"
        tts:fontFamily="Arial"
        tts:overflow="visible" />
    </layout>
  </head>
  <body>
    <div>"#;

pub(super) fn document(job: &Job, doc: &Document, out: &mut dyn Write) -> Result<()> {
    let mut out = Counted {
        out: BufWriter::new(out),
        size: 0,
    };
    let ext = extension(&job.output);
    let fmt = match (
        job.output_fmt.as_deref().unwrap_or(&ext),
        job.subtitle.as_deref(),
    ) {
        (fmt @ ("jacosub" | "jss" | "framecrc"), Some("copy")) if doc.source == "jacosub" => {
            return super::remux::jaco(job, doc, &mut out, fmt == "framecrc");
        }
        ("ass" | "ssa", None | Some("ass" | "ssa")) => Format::Ass,
        ("ass" | "ssa", Some("copy")) if doc.source == "ass" => Format::Ass,
        ("vtt" | "webvtt", None | Some("webvtt")) => Format::WebVtt,
        ("lrc", None | Some("subrip" | "srt")) if doc.source == "lrc" => Format::Lrc,
        ("srt", Some("copy")) if doc.source == "srt" => Format::SrtCopy,
        ("srt", Some("text")) => Format::Text,
        ("srt", None | Some("subrip" | "srt")) => Format::Subrip,
        ("sub" | "microdvd", Some("copy")) if doc.source == "microdvd" => Format::MicroDvd,
        ("ttml", None | Some("ttml")) if doc.source == "srt" => Format::Ttml,
        _ => return Err("不支持该字幕编码及封装组合".into()),
    };
    // MicroDVD 流复制时没有输出平均帧率，原版保留输入时间基并报告诊断。
    if fmt == Format::MicroDvd && !job.text_sub.suppress_errors {
        let _ = writeln!(
            std::io::stderr().lock(),
            "Ignoring attempt to set invalid timebase 0/0 for st:0"
        );
    }
    match fmt {
        Format::Ass if doc.source == "ass" => out.write_all(doc.header.as_bytes())?,
        Format::Ass => {
            let font = markup::micro_font(&doc.header);
            let name = if font.name.is_empty() {
                "Arial"
            } else {
                &font.name
            };
            render::header(
                &mut out,
                job.scc.bitexact,
                name,
                if font.size == 0 { 16 } else { font.size },
                font.color.unwrap_or(0xffffff),
                1,
            )?;
        }
        Format::WebVtt => writeln!(out, "WEBVTT")?,
        Format::MicroDvd if !doc.header.is_empty() => writeln!(out, "{}", doc.header)?,
        Format::Lrc => writeln!(out, "{}", doc.header)?,
        Format::Ttml => writeln!(out, "{TTML}")?,
        _ => {}
    }
    let mut index = 0;
    let scale = |ticks: i64| -> Result<i64> {
        let t = ticks as f64 * doc.tick;
        if !t.is_finite() || t.abs() > 1e15 {
            return Err("字幕时间超出范围".into());
        }
        Ok(t.round() as i64)
    };
    let marked = if doc.header.contains("Format: Marked,") {
        "Marked="
    } else {
        ""
    };
    for event in &doc.events {
        if job.file_size.is_some_and(|max| out.size >= max) {
            break;
        }
        let absolute = scale(event.start)? + job.text_sub.offset.unwrap_or(0);
        let start = absolute - (job.start * 1000.).round() as i64;
        if (job.output_seek || job.input_seek) && start < 0
            || job
                .end
                .is_some_and(|end| absolute >= (end * 1000.).round() as i64)
        {
            continue;
        }
        let duration = event
            .duration
            .map(scale)
            .transpose()?
            .unwrap_or(i64::from(u32::MAX));
        let end = start + duration;
        index += 1;
        match fmt {
            Format::Ass => {
                let layer = event.layer;
                let fields = if doc.source == "ass" {
                    &event.fields
                } else {
                    "Default,,0,0,0,"
                };
                let begin = ((event.start as f64 * doc.tick
                    + job.text_sub.offset.unwrap_or(0) as f64
                    - job.start * 1000.)
                    / 10.)
                    .round() as i64;
                let end = render::ass_time(begin + render::centis(duration));
                let first = render::ass_time(begin);
                let text = markup::ass(doc, event);
                writeln!(
                    out,
                    "Dialogue: {marked}{layer},{first},{end},{fields},{text}"
                )?;
            }
            Format::Lrc => {
                let stamp = lrc_time(start, job.text_sub.precision.unwrap_or(2));
                writeln!(out, "[{stamp}]{}", event.body)?;
            }
            Format::MicroDvd => {
                let first = (start as f64 / doc.tick).round() as i64;
                let last = event
                    .duration
                    .map(|d| (first + d).to_string())
                    .unwrap_or_default();
                writeln!(out, "{{{first}}}{{{last}}}{}", event.body)?;
            }
            Format::WebVtt => {
                let body = convert(&markup::ass(doc, event), fmt, start, end);
                writeln!(
                    out,
                    "\n{} --> {}\n{body}",
                    timestamp(start, false),
                    timestamp(end, false)
                )?;
            }
            Format::Ttml => {
                let body = convert(&markup::ass(doc, event), fmt, start, end);
                writeln!(
                    out,
                    "      <p\n        begin=\"{}\"\n        end=\"{}\"><span region=\"Default\">{body}</span></p>",
                    timestamp(start, true),
                    timestamp(end, true)
                )?;
            }
            _ => {
                let text = if fmt == Format::SrtCopy {
                    event.body.clone()
                } else {
                    convert(&markup::ass(doc, event), fmt, start, end)
                };
                writeln!(
                    out,
                    "{index}\n{} --> {}\n{text}\n",
                    render::srt_time(start),
                    render::srt_time(end)
                )?;
            }
        }
    }
    if fmt == Format::Ttml {
        writeln!(out, "    </div>\n  </body>\n</tt>")?;
    }
    if fmt == Format::Ass && doc.source == "ass" {
        out.write_all(doc.trailer.as_bytes())?;
    }
    out.flush()?;
    Ok(())
}

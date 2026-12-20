// SPDX-License-Identifier: LGPL-2.1-or-later
//! 单文件文本字幕转码。帧制字幕保持原始帧号，输出阶段分别换算起点和时长。
//! 参考 FFmpeg libavformat/subtitles.c 及各文本字幕解封装器。
mod formats;
mod legacy;
mod markup;
mod remux;
mod write;

use super::{Job, Result, checksum::Md5Writer, extension, limits, scc};
use std::io::Read;

#[derive(Default, Clone)]
pub(crate) struct Options {
    encoding: Option<String>,
    rate: Option<f64>,
    offset: Option<i64>,
    pub precision: Option<u8>,
    pub suppress_errors: bool,
}

impl Options {
    pub(super) fn explicit(&self) -> bool {
        self.rate.is_some()
            || self.encoding.is_some()
            || self.offset.is_some()
            || self.precision.is_some()
    }
    pub fn for_next_output(&self) -> Self {
        Self {
            precision: None,
            ..self.clone()
        }
    }
    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        match key {
            "-sub_charenc" => self.encoding = Some(value.to_ascii_lowercase()),
            "-subfps" => {
                let (n, d) = crate::options::frame_rate(value)?;
                self.rate = Some(f64::from(n) / f64::from(d));
            }
            "-itsoffset" => {
                let time = crate::options::seconds(value.trim_start_matches('-'))?;
                self.offset = Some(
                    (1000. * time.copysign(if value.starts_with('-') { -1. } else { 1. })).round()
                        as i64,
                );
            }
            "-precision" if matches!(value, "2" | "3") => self.precision = Some(value.parse()?),
            _ => return Err("无效的字幕选项".into()),
        }
        Ok(())
    }

    fn decode(&self, bytes: Vec<u8>) -> Result<String> {
        // Windows-1250 / 1251 按单字节映射；未定义字节必须报错，避免静默替换。
        let name = self.encoding.as_deref().unwrap_or("utf-8");
        let table = match name {
            "windows-1250" | "cp1250" => {
                "€�‚�„…†‡�‰Š‹ŚŤŽŹ�‘’“”•–—�™š›śťžź\u{a0}ˇ˘Ł¤Ą¦§¨©Ş«¬\u{ad}®Ż°±˛ł´µ¶·¸ąş»Ľ˝ľżŔÁÂĂÄĹĆÇČÉĘËĚÍÎĎĐŃŇÓÔŐÖ×ŘŮÚŰÜÝŢßŕáâăäĺćçčéęëěíîďđńňóôőö÷řůúűüýţ˙"
            }
            "windows-1251" | "cp1251" => {
                "ЂЃ‚ѓ„…†‡€‰Љ‹ЊЌЋЏђ‘’“”•–—�™љ›њќћџ\u{a0}ЎўЈ¤Ґ¦§Ё©Є«¬\u{ad}®Ї°±Ііґµ¶·ё№є»јЅѕїАБВГДЕЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯабвгдежзийклмнопрстуфхцчшщъыьэюя"
            }
            "utf-8" | "utf8" => {
                if bytes.starts_with(&[255, 254]) || bytes.starts_with(&[254, 255]) {
                    if !bytes.len().is_multiple_of(2) {
                        return Err("UTF-16 字幕不完整".into());
                    }
                    let units = bytes[2..].as_chunks::<2>().0.iter().map(|p| {
                        if bytes[0] == 255 {
                            u16::from_le_bytes([p[0], p[1]])
                        } else {
                            u16::from_be_bytes([p[0], p[1]])
                        }
                    });
                    return Ok(
                        char::decode_utf16(units).collect::<std::result::Result<String, _>>()?
                    );
                }
                return Ok(String::from_utf8(bytes)?);
            }
            _ => return Err("不支持该字幕字符集".into()),
        };
        let map: Vec<char> = table.chars().collect();
        let mut out = String::with_capacity(bytes.len());
        for b in bytes {
            let ch = if b < 128 {
                b as char
            } else {
                map[(b - 128) as usize]
            };
            if ch == '�' {
                return Err("字幕字符集包含未定义字节".into());
            }
            out.push(ch);
        }
        Ok(out)
    }
}

#[derive(Default)]
struct Event {
    start: i64,
    duration: Option<i64>,
    body: String,
    // ASS 文档需保留独立图层及样式、人物、边距等事件字段。
    layer: i32,
    fields: String,
}

#[derive(Default)]
struct Document {
    events: Vec<Event>,
    header: String,
    trailer: String,
    bytes: usize,
    budget: usize,
    tick: f64,
    source: &'static str,
}

impl Document {
    fn push(&mut self, event: Event) -> Result<()> {
        // 同一行可能展开为多个时间点，预算按实际展开后的总量计算。
        self.bytes = self
            .bytes
            .saturating_add(event.body.len() + event.fields.len() + 2 * size_of::<Event>());
        if self.bytes > self.budget {
            return Err("文本字幕索引超过内存预算".into());
        }
        if event.start.unsigned_abs() > 1_000_000_000_000
            || event
                .duration
                .is_some_and(|d| d.unsigned_abs() > 1_000_000_000_000)
        {
            return Err("字幕时间戳越界".into());
        }
        self.events.push(event);
        Ok(())
    }
    fn add(&mut self, start: i64, end: Option<i64>, text: &str) -> Result<()> {
        self.push(Event {
            start,
            duration: end.and_then(|t| t.checked_sub(start)).filter(|&d| d >= 0),
            body: text.into(),
            ..Event::default()
        })
    }
    fn finalize(&mut self) {
        if !matches!(self.source, "ass" | "ssa") {
            self.events.sort_by_key(|event| event.start);
        }
        for i in 1..self.events.len() {
            if self.events[i - 1].duration.is_none() {
                self.events[i - 1].duration = Some(self.events[i].start - self.events[i - 1].start);
            }
        }
        self.events.dedup_by(|a, b| {
            a.start == b.start
                && a.duration == b.duration
                && a.body == b.body
                && a.fields == b.fields
                && a.layer == b.layer
        });
    }
}

pub(super) fn detect(job: &Job) -> Result<bool> {
    let out = extension(&job.output);
    let fmt = job.output_fmt.as_deref().unwrap_or(&out);
    let input = extension(&job.input);
    let src = job.input_fmt.as_deref().unwrap_or(&input);
    let opts = &job.text_sub;
    let explicit = opts.explicit();
    if opts.precision.is_some() && fmt != "lrc" {
        return Err("-precision 仅用于 LRC 字幕输出".into());
    }
    if (src == "sup" && matches!(fmt, "framecrc" | "sup"))
        || matches!(src, "jss" | "jacosub") && matches!(fmt, "jss" | "jacosub" | "framecrc")
    {
        if explicit {
            return Err("该参数不适用于字幕重封装".into());
        }
        return Ok(true);
    }
    if !explicit
        && job.subtitle.as_deref() == Some("copy")
        && matches!(src, "vtt" | "webvtt")
        && matches!(fmt, "vtt" | "webvtt")
    {
        return Ok(false);
    }
    let enabled = matches!(
        fmt,
        "ass" | "ssa" | "srt" | "vtt" | "webvtt" | "lrc" | "microdvd" | "sub" | "ttml"
    ) && matches!(
        src,
        "aqt"
            | "aqtitle"
            | "sub"
            | "mpl2"
            | "txt"
            | "mpsub"
            | "microdvd"
            | "pjs"
            | "stl"
            | "vplayer"
            | "realtext"
            | "rt"
            | "subviewer"
            | "subviewer1"
            | "ass"
            | "ssa"
            | "srt"
            | "webvtt"
            | "vtt"
            | "lrc"
            | "smi"
            | "sami"
            | "jss"
            | "jacosub"
    );
    if explicit && !enabled {
        return Err("该字幕参数需要独立文本字幕输入及输出".into());
    }
    Ok(enabled)
}

pub(super) fn execute(job: &Job, md5: Option<Md5Writer>) -> Result<()> {
    if job.extra_input.is_some()
        || job.no_subtitles
        || job.complex.is_some()
        || job.audio_graph.is_some()
        || job.generic_bsf.is_some()
        || job.progress.is_some()
        || job.safe.is_some()
        || job.input_max_size.is_some()
        || job.maps.len() > 1
        || job
            .maps
            .iter()
            .any(|m| !matches!(m.trim_end_matches('?'), "0" | "0:0" | "0:s" | "0:s:0"))
    {
        return Err("文本字幕输出需要单个字幕流".into());
    }
    job.access.count(1)?;
    if job.input_fmt.as_deref().unwrap_or(&extension(&job.input)) == "sup" {
        return scc::output(job, md5, |out| remux::sup(job, out));
    }
    let file = crate::source::open(&job.input)?;
    let size = usize::try_from(file.metadata()?.len())?;
    let budget = (limits::memory_bytes() / 16)
        .min(64 << 20)
        .min(job.access.alloc.unwrap_or(usize::MAX));
    if size > budget / 4 {
        return Err("文本字幕文件超过内存预算".into());
    }
    job.access.allocation(size)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size)?;
    file.take(size as u64).read_to_end(&mut bytes)?;
    let raw = job.text_sub.decode(bytes)?;
    let text = raw
        .trim_start_matches('\u{feff}')
        .replace("\r\r\n", "\n")
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    if text.lines().any(|s| s.len() > (1 << 16)) || text.contains('\0') {
        return Err("文本字幕行无效或过长".into());
    }
    let src = formats::identify(job, &text)?;
    job.access.format(src)?;
    let mut doc = Document {
        budget,
        source: src,
        tick: 1.,
        ..Document::default()
    };
    formats::parse(job, &mut doc, &text)?;
    doc.finalize();
    if doc.source == "sami" {
        doc.events.retain(|event| !event.body.is_empty());
    }
    if doc.events.is_empty() {
        return Err("没有有效的字幕事件".into());
    }
    scc::output(job, md5, |out| write::document(job, &doc, out))
}

// SPDX-License-Identifier: LGPL-2.1-or-later
//! Scenarist SCC 解封装、CEA-608 双屏字幕解码和 ASS/SRT 输出。
//! 时间统一使用毫秒，只有 ASS 封装时转换为百分之一秒。
mod decoder;
mod packets;
pub(super) mod render;
mod screen;

use super::{Job, Result, Staging, checksum::Md5Writer, extension, limits};
use std::io::{self, Read, Write};
use std::path::Path;

const NOPTS: i64 = i64::MIN;

#[derive(Clone)]
pub(crate) struct Options {
    pub bitexact: bool,
    enabled: bool,
    real_time: bool,
    latency: i64,
    field: i8,
    channel: u8,
    bsf: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            bitexact: false,
            enabled: false,
            real_time: false,
            latency: 200,
            field: -1,
            channel: 1,
            bsf: None,
        }
    }
}

impl Options {
    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        self.enabled = true;
        match key {
            "-real_time" => {
                self.real_time = match value {
                    "1" | "true" | "yes" | "on" => true,
                    "0" | "false" | "no" | "off" => false,
                    _ => return Err("无效的实时字幕开关".into()),
                }
            }
            "-real_time_latency_msec" => self.latency = value.parse()?,
            "-data_field" => {
                self.field = match value {
                    "auto" => -1,
                    "first" => 0,
                    "second" => 1,
                    _ => value.parse()?,
                }
            }
            "-data_channel" => self.channel = value.parse()?,
            "-bsf:s" => self.bsf = Some(value.to_owned()),
            _ => return Err("不支持的字幕解码选项".into()),
        }
        if !(0..=500).contains(&self.latency)
            || !(-1..=1).contains(&self.field)
            || !(1..=2).contains(&self.channel)
        {
            return Err("CEA-608 解码参数越界".into());
        }
        Ok(())
    }
}

pub(super) fn detect(job: &Job) -> Result<bool> {
    let detected = if let Some(fmt) = &job.input_fmt {
        fmt == "scc"
    } else if extension(&job.input) == "scc" {
        true
    } else if (job.scc.enabled
        || matches!(
            job.output_fmt
                .clone()
                .unwrap_or_else(|| extension(&job.output))
                .as_str(),
            "ass" | "srt" | "scc"
        ))
        && job.input.is_file()
    {
        let mut prefix = [0; 256];
        let len = std::fs::File::open(&job.input)?.read(&mut prefix)?;
        packets::has_header(packets::normalize(&mut prefix[..len]))
    } else {
        false
    };
    if detected && job.text_sub.explicit() {
        return Err("该文本字幕参数不适用于 SCC".into());
    }
    if !detected && job.scc.enabled {
        return Err("字幕解码参数需要 SCC 输入".into());
    }
    Ok(detected)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Ass,
    Srt,
    Copy,
    Rcwt,
}

pub(super) fn execute(job: &Job, md5: Option<Md5Writer>) -> Result<()> {
    job.access.format("scc")?;
    job.access.count(1)?;
    if job.no_subtitles
        || job.extra_input.is_some()
        || job.complex.is_some()
        || job.audio_graph.is_some()
        || job.generic_bsf.is_some()
        || job.safe.is_some()
        || job.input_max_size.is_some()
        || job.progress.is_some()
        || job.maps.len() > 1
        || job
            .maps
            .iter()
            .any(|m| !matches!(m.trim_end_matches('?'), "0" | "0:0" | "0:s" | "0:s:0"))
    {
        return Err("SCC 输出需要单个字幕流".into());
    }
    let ext = extension(&job.output);
    let fmt = match (
        job.output_fmt.as_deref().unwrap_or(&ext),
        job.subtitle.as_deref(),
    ) {
        ("ass", None | Some("ass" | "ssa")) => Format::Ass,
        ("srt", None | Some("srt" | "subrip")) => Format::Srt,
        ("scc", Some("copy")) => Format::Copy,
        ("rcwt" | "bin", Some("copy")) => Format::Rcwt,
        _ => return Err("SCC 支持转为 ASS、SRT 或通过 -c:s copy 复制至 SCC".into()),
    };
    let queue = packets::Queue::read(job)?;
    let mut filter = packets::SetTs::parse(job.scc.bsf.as_deref())?;
    output(job, md5, |out| convert(job, fmt, &queue, &mut filter, out))
}

pub(super) fn output(
    job: &Job,
    md5: Option<Md5Writer>,
    write: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    let run = |out: &mut dyn Write| -> Result<()> {
        if let Some(mut digest) = md5 {
            write(&mut digest)?;
            digest.finish(out)
        } else {
            write(out)
        }
    };
    if job.output == Path::new("-") || job.output == Path::new("pipe:1") {
        run(&mut io::stdout().lock())
    } else {
        let (staging, mut file) = Staging::open(job)?;
        run(&mut file)?;
        staging.publish(job, file)
    }
}

pub(super) struct Counted<'a> {
    pub out: io::BufWriter<&'a mut dyn Write>,
    pub size: u64,
}
impl Write for Counted<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.out.write(bytes)?;
        self.size = self.size.saturating_add(n as u64);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

fn convert(
    job: &Job,
    fmt: Format,
    queue: &packets::Queue,
    filter: &mut packets::SetTs,
    out: &mut dyn Write,
) -> Result<()> {
    let mut sink = Counted {
        out: io::BufWriter::new(out),
        size: 0,
    };
    let mut decoder = decoder::Decoder::new(&job.scc);
    let mut rcwt = packets::Rcwt::default();
    let mut copy = packets::CopyWriter::default();
    match fmt {
        Format::Ass => render::header(&mut sink, job.scc.bitexact, "Monospace", 16, 0xffffff, 3)?,
        Format::Copy => writeln!(sink, "Scenarist_SCC V1.0")?,
        Format::Rcwt => sink.write_all(&[0xcc, 0xcc, 0xed, 0xff, 0, 0x60, 0, 1, 0, 0, 0])?,
        Format::Srt => {}
    }
    let offset = (job.start * 1000.).round() as i64;
    let end = job.end.map(|t| (t * 1000.).round() as i64 - offset);
    let skip = if job.input_seek {
        queue.seek(offset)
    } else {
        0
    };
    let mut index = 0;
    let mut emit = |out: &mut dyn Write, event: decoder::Event| -> Result<()> {
        if job.output_seek && event.start < 0 || end.is_some_and(|t| event.start >= t) {
            return Ok(());
        }
        index += 1;
        if fmt == Format::Ass {
            render::ass(out, &event)?;
        } else {
            render::srt(out, &event, index)?;
        }
        Ok(())
    };
    let exceeded = |size| job.file_size.is_some_and(|limit| size >= limit);
    for (n, p) in queue.packets[skip..].iter().enumerate() {
        if exceeded(sink.size) {
            break;
        }
        let time = filter.apply(n, p, offset)?;
        if matches!(fmt, Format::Copy | Format::Rcwt) {
            if time >= 0 && end.is_none_or(|t| time < t) {
                if fmt == Format::Rcwt {
                    rcwt.packet(job, &mut sink, time, queue.pairs(p))?;
                } else {
                    copy.packet(&mut sink, time, queue.pairs(p))?;
                }
            }
        } else if let Some(event) = decoder.packet(time, queue.pairs(p)) {
            emit(&mut sink, event)?;
        }
    }
    rcwt.flush(&mut sink)?;
    if !matches!(fmt, Format::Copy | Format::Rcwt)
        && !exceeded(sink.size)
        && let Some(event) = decoder.finish()
    {
        emit(&mut sink, event)?;
    }
    sink.flush()?;
    Ok(())
}

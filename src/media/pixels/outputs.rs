// SPDX-License-Identifier: LGPL-2.1-or-later
//! 并列的无标签合成源各自输出一个流。只保留每路下一个待输出的帧，
//! 时间戳相同时按滤镜图中的先后顺序写包。
use super::*;
struct Output {
    source: Box<dyn Demuxer>,
    stream: Stream,
    pending: Option<Packet>,
    finished: bool,
}
struct Joined(Vec<Output>);
pub(super) fn open(job: &mut Job, fmt: &str) -> Result<(Box<dyn Demuxer>, bool)> {
    if !job.video_filter.is_empty() || checksum::Kind::parse(fmt).is_none() {
        return Err("多路独立信号目前需要直接输出校验格式".into());
    }
    let spec = std::mem::take(&mut job.input);
    let original = job.output_pixel_format.clone();
    let mut sources = Vec::new();
    let mut total = 0usize;
    for (i, branch) in spec
        .to_str()
        .ok_or("无效的信号源")?
        .split(';')
        .map(str::trim)
        .enumerate()
    {
        if i >= 8 || !signal(branch) {
            return Err("多路信号源无效或超过 8 路".into());
        }
        job.input = branch.into();
        job.output_pixel_format = original.clone();
        let (mut source, _) = super::open(job, fmt)?;
        let mut stream = source.read_header()?.pop().ok_or("信号源没有输出流")?;
        stream.index = i;
        let format = Format::parse(job.output_pixel_format.as_deref().ok_or("无输出像素格式")?)?;
        let bytes = format.bytes((stream.width as usize, stream.height as usize))?;
        total = total.checked_add(bytes).ok_or("并列输出尺寸溢出")?;
        if total > crate::limits::memory_bytes() / 16 {
            return Err("并列输出超过内存预算".into());
        }
        sources.push(Output {
            source,
            stream,
            pending: None,
            finished: false,
        });
    }
    job.input = spec;
    if job.maps.is_empty() {
        job.maps.push("0:v".into());
    }
    Ok((Box::new(Joined(sources)), false))
}
impl Demuxer for Joined {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(self.0.iter().map(|v| v.stream.clone()).collect())
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        for src in &mut self.0 {
            if !src.finished && src.pending.is_none() {
                match src.source.read_packet() {
                    Ok(mut p) => {
                        p.stream_index = src.stream.index;
                        src.pending = Some(p);
                    }
                    Err(Error::Eof) => src.finished = true,
                    Err(e) => return Err(e),
                }
            }
        }
        self.0
            .iter_mut()
            .filter(|s| s.pending.is_some())
            .min_by(|a, b| {
                let pts = |s: &Output| {
                    i128::from(s.pending.as_ref().and_then(|p| p.pts).unwrap_or_default())
                        * i128::from(s.stream.time_base.num)
                };
                (pts(a) * i128::from(b.stream.time_base.den))
                    .cmp(&(pts(b) * i128::from(a.stream.time_base.den)))
            })
            .and_then(|s| s.pending.take())
            .ok_or(Error::Eof)
    }
}

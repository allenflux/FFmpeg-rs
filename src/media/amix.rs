//! 命令行多路音频 `-filter_complex amix` 执行路径，复用 `libavfilter` 的 `AudioMixGraph`。
use super::*;
use crate::filtergraph::{AudioMixGraph, MixPull};
use rff_codec::{CodecParams, CodecRegistry, Decoder};
use rff_core::{AudioFrame, Frame, Rational, SampleFormat};
use std::collections::VecDeque;
use std::io::Write;

pub(super) struct AudioSource {
    demux: Box<dyn Demuxer>,
    decoder: Box<dyn Decoder>,
    stream_index: usize,
    pub(super) rate: u32,
    pub(super) channels: u16,
    pub(super) format: SampleFormat,
    sample_width: usize,
    skip_samples: u64,
    pub(super) chunk_samples: Option<usize>,
    pending: VecDeque<u8>,
    eof_demux: bool,
    eof_dec: bool,
    pts: i64,
}

fn bytes_per_sample(fmt: SampleFormat) -> Result<usize> {
    match fmt {
        SampleFormat::U8 => Ok(1),
        SampleFormat::S16 => Ok(2),
        SampleFormat::S32 | SampleFormat::F32 => Ok(4),
        SampleFormat::F64 => Ok(8),
        _ => Err("amix 输入不支持该音频采样格式".into()),
    }
}

fn pack_interleaved(frame: &AudioFrame) -> Result<Vec<u8>> {
    let width = bytes_per_sample(frame.format)?;
    let channels = usize::from(frame.channels);
    let total = frame
        .samples
        .checked_mul(channels)
        .and_then(|n| n.checked_mul(width))
        .ok_or("音频帧字节数溢出")?;
    if frame.planes.len() == 1 {
        let data = frame
            .planes
            .first()
            .and_then(|p| p.get(..total))
            .ok_or("音频帧数据不完整")?;
        return Ok(data.to_vec());
    }
    if frame.planes.len() < channels {
        return Err("平面音频通道数不足".into());
    }
    let mut out = Vec::with_capacity(total);
    for s in 0..frame.samples {
        let off = s * width;
        for plane in frame.planes.iter().take(channels) {
            let slice = plane.get(off..off + width).ok_or("平面音频数据截断")?;
            out.extend_from_slice(slice);
        }
    }
    Ok(out)
}

impl AudioSource {
    pub(super) fn open(
        reg: &FormatRegistry,
        codecs: &CodecRegistry,
        input_job: &Job,
        start: f64,
        max_size: Option<usize>,
    ) -> Result<Self> {
        let (mut demux, _) = super::input(reg, input_job)?;
        let streams = demux.read_header()?;
        input_job.access.header(&streams)?;
        let stream = streams
            .iter()
            .find(|s| s.media_type == MediaType::Audio)
            .ok_or("amix 输入缺少音频流")?
            .clone();
        let mut discard = vec![true; streams.len()];
        discard[stream.index] = false;
        demux.set_discard(&discard);

        let mut decoder = codecs.find_decoder(stream.codec_id)?;
        decoder.configure(&CodecParams {
            codec_id: stream.codec_id,
            sample_rate: stream.sample_rate,
            channels: stream.channels,
            sample_format: stream.sample_format,
            extradata: stream.extradata.clone(),
            ..Default::default()
        })?;
        let format = match (stream.codec_id, stream.sample_format) {
            (CodecId::Pcm, Some(fmt)) => fmt,
            (CodecId::Pcm, None) => SampleFormat::S16,
            _ => SampleFormat::F32,
        };
        let rate = stream.sample_rate;
        let channels = stream.channels;
        if rate == 0 || channels == 0 {
            return Err("amix 输入采样率或声道数无效".into());
        }
        let sample_width = bytes_per_sample(format)?;
        let block_align = usize::from(channels) * sample_width;
        let chunk_samples = max_size.map(|m| (m / block_align).max(1));
        let skip_samples = if start > 0.0 {
            (start * f64::from(rate)).round() as u64
        } else {
            0
        };
        // 若解码器不是 PCM，尝试探测首个帧以确定精确采样格式。
        let mut pending = VecDeque::new();
        let mut eof_demux = false;
        let mut eof_dec = false;
        let mut actual_format = format;
        let mut actual_width = sample_width;
        let mut remaining_skip = skip_samples;
        if stream.codec_id != CodecId::Pcm {
            let mut got_format = false;
            while !got_format && !eof_dec {
                match decoder.receive_frame() {
                    Ok(Frame::Audio(af)) => {
                        actual_format = af.format;
                        actual_width = bytes_per_sample(actual_format)?;
                        let bytes = pack_interleaved(&af)?;
                        push_skipping(
                            &mut pending,
                            &bytes,
                            usize::from(channels) * actual_width,
                            &mut remaining_skip,
                        );
                        got_format = true;
                    }
                    Ok(_) => {}
                    Err(Error::Again) => {
                        if !feed_next_packet(
                            &mut *demux,
                            &mut *decoder,
                            stream.index,
                            &mut eof_demux,
                        )? {
                            eof_dec = true;
                        }
                    }
                    Err(Error::Eof) => eof_dec = true,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let actual_block = usize::from(channels) * actual_width;
        let chunk_samples = max_size
            .map(|m| (m / actual_block).max(1))
            .or(chunk_samples);
        Ok(Self {
            demux,
            decoder,
            stream_index: stream.index,
            rate,
            channels,
            format: actual_format,
            sample_width: actual_width,
            skip_samples: remaining_skip,
            chunk_samples,
            pending,
            eof_demux,
            eof_dec,
            pts: 0,
        })
    }

    pub(super) fn next_frame(&mut self) -> Result<Option<AudioFrame>> {
        let block = usize::from(self.channels) * self.sample_width;
        let target_bytes = self.chunk_samples.map(|s| s * block);
        loop {
            let ready = match target_bytes {
                Some(t) => self.pending.len() >= t || (self.eof_dec && !self.pending.is_empty()),
                None => !self.pending.is_empty(),
            };
            if ready {
                let take = match target_bytes {
                    Some(t) => t.min(self.pending.len()),
                    None => self.pending.len(),
                };
                let take = (take / block) * block;
                if take == 0 {
                    if self.eof_dec {
                        return Ok(None);
                    }
                } else {
                    let samples = take / block;
                    let mut buf = Vec::with_capacity(take);
                    for _ in 0..take {
                        if let Some(b) = self.pending.pop_front() {
                            buf.push(b);
                        }
                    }
                    let pts = self.pts;
                    self.pts = self.pts.saturating_add(samples as i64);
                    return Ok(Some(AudioFrame {
                        sample_rate: self.rate,
                        channels: self.channels,
                        format: self.format,
                        pts: Some(pts),
                        planes: vec![buf],
                        samples,
                    }));
                }
            }
            if self.eof_dec {
                return Ok(None);
            }
            match self.decoder.receive_frame() {
                Ok(Frame::Audio(af)) => {
                    if af.format != self.format
                        || af.sample_rate != self.rate
                        || af.channels != self.channels
                    {
                        return Err("amix 输入音频流参数中途变化".into());
                    }
                    let bytes = pack_interleaved(&af)?;
                    push_skipping(&mut self.pending, &bytes, block, &mut self.skip_samples);
                }
                Ok(_) => {}
                Err(Error::Again) => {
                    if !feed_next_packet(
                        &mut *self.demux,
                        &mut *self.decoder,
                        self.stream_index,
                        &mut self.eof_demux,
                    )? {
                        self.eof_dec = true;
                    }
                }
                Err(Error::Eof) => self.eof_dec = true,
                Err(e) => return Err(e.into()),
            }
        }
    }
}

fn push_skipping(pending: &mut VecDeque<u8>, bytes: &[u8], block: usize, skip_samples: &mut u64) {
    let total_samples = (bytes.len() / block) as u64;
    if *skip_samples >= total_samples {
        *skip_samples -= total_samples;
        return;
    }
    let offset = (*skip_samples as usize) * block;
    *skip_samples = 0;
    pending.extend(&bytes[offset..]);
}

fn feed_next_packet(
    demux: &mut dyn Demuxer,
    decoder: &mut dyn Decoder,
    stream_index: usize,
    eof_demux: &mut bool,
) -> Result<bool> {
    if *eof_demux {
        decoder.flush();
        return Ok(false);
    }
    loop {
        match demux.read_packet() {
            Ok(pkt) => {
                if pkt.stream_index != stream_index {
                    continue;
                }
                decoder.send_packet(&pkt)?;
                return Ok(true);
            }
            Err(Error::Eof) => {
                *eof_demux = true;
                decoder.flush();
                return Ok(true);
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn encode_pcm_output(frame: &AudioFrame, fmt: &str) -> Result<Vec<u8>> {
    let raw = frame.planes.first().ok_or("空混音输出帧")?;
    if fmt == "f32le" && frame.format == SampleFormat::F32 {
        return Ok(raw.clone());
    }
    // 支持输出 s16le / wav (s16le) 等常见 PCM 格式。
    if matches!(fmt, "s16le" | "wav") && frame.format == SampleFormat::F32 {
        let mut out = Vec::with_capacity(raw.len() / 2);
        for &chunk in raw.as_chunks::<4>().0 {
            let v = f32::from_le_bytes(chunk);
            let scaled = (f64::from(v) * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
            out.extend_from_slice(&scaled.to_le_bytes());
        }
        return Ok(out);
    }
    Err(format!("amix 命令行输出暂不支持格式 {fmt}").into())
}

pub(super) fn run(job: Job, fmt: &str) -> Result<()> {
    let spec = job
        .audio_mix
        .as_deref()
        .ok_or("缺少 amix 滤镜描述")?
        .to_owned();
    let expected = AudioMixGraph::parse_inputs(&spec)?;
    let total_inputs = 1 + job.more_inputs.len();
    if total_inputs < expected {
        return Err(format!("amix 需要 {expected} 路输入，实际提供 {total_inputs} 路").into());
    }
    let reg = formats();
    let mut codecs = CodecRegistry::new();
    crate::audio::register(&mut codecs);

    let mut sources = Vec::with_capacity(expected);
    let mut descs = Vec::with_capacity(expected);

    // 输入 0
    let mut job0 = Job::for_input(&job.input);
    job0.access = job.access.clone();
    job0.input_fmt = job.input_fmt.clone();
    job0.raw = job.raw;
    let start0 = if job.input_seek { job.start } else { 0.0 };
    let src0 = AudioSource::open(&reg, &codecs, &job0, start0, job.input_max_size)?;
    descs.push((
        src0.rate,
        src0.channels,
        src0.format,
        Rational::new(1, src0.rate as i32),
    ));
    sources.push(src0);

    // 输入 1..expected
    for extra in job.more_inputs.iter().take(expected - 1) {
        let mut in_job = Job::for_input(&extra.path);
        in_job.access = extra.access.clone();
        in_job.access.start(&extra.path, None)?;
        let src = AudioSource::open(&reg, &codecs, &in_job, extra.start, extra.max_size)?;
        descs.push((
            src.rate,
            src.channels,
            src.format,
            Rational::new(1, src.rate as i32),
        ));
        sources.push(src);
    }

    let guess_max = job
        .aopts
        .get("guess_layout_max")
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(i32::MAX);
    let mut graph = AudioMixGraph::new(&spec, &descs, job.no_auto_convert, guess_max)?;

    let label = job.output.to_str().unwrap_or("");
    let pipe = rff_io::is_pipe(label);
    let staging = if !pipe && fmt != "null" {
        Some(staging::Staging::open(&job)?)
    } else {
        None
    };

    let mut out_stream = Stream::new(0, CodecId::Pcm);
    out_stream.media_type = MediaType::Audio;
    out_stream.sample_rate = graph.rate;
    out_stream.channels = graph.channels;
    out_stream.time_base = graph.time_base;
    if fmt == "f32le" {
        out_stream.sample_format = Some(SampleFormat::F32);
        out_stream.codec_string = Some("pcm_f32le".into());
    } else {
        out_stream.sample_format = Some(SampleFormat::S16);
        out_stream.codec_string = Some("pcm_s16le".into());
    }

    let mut writer: Box<dyn Write> = if fmt == "null" {
        Box::new(std::io::sink())
    } else if pipe {
        Box::new(std::io::stdout().lock())
    } else if let Some((_, ref file)) = staging {
        Box::new(file.try_clone()?)
    } else {
        return Err("无法创建输出文件".into());
    };

    let wave_file = fmt == "wav" && staging.is_some();
    if fmt == "wav" {
        mux::wave_header(&mut writer, &out_stream, job.bitexact, wave_file)?;
    }

    let mut written_bytes = 0u64;
    let mut written_samples = 0u64;
    let max_samples = job.end.map(|end| {
        let out_start = if job.output_seek { job.start } else { 0.0 };
        ((end - out_start).max(0.0) * f64::from(graph.rate)).round() as u64
    });

    loop {
        match graph.pull()? {
            MixPull::Frame(frame) => {
                let mut frame = frame;
                if let Some(limit) = max_samples {
                    if written_samples >= limit {
                        break;
                    }
                    let keep = (limit - written_samples).min(frame.samples as u64) as usize;
                    if keep < frame.samples {
                        let width = bytes_per_sample(frame.format)?;
                        let keep_bytes = keep * usize::from(frame.channels) * width;
                        frame.planes[0].truncate(keep_bytes);
                        frame.samples = keep;
                    }
                }
                let data = encode_pcm_output(&frame, fmt)?;
                if let Some(limit) = job.file_size
                    && written_bytes.saturating_add(data.len() as u64) > limit
                {
                    break;
                }
                writer.write_all(&data)?;
                written_bytes = written_bytes.saturating_add(data.len() as u64);
                written_samples = written_samples.saturating_add(frame.samples as u64);
            }
            MixPull::NeedInput(idx) => {
                let next = sources[idx].next_frame()?;
                graph.push(idx, next)?;
            }
            MixPull::Eof => break,
        }
    }
    writer.flush()?;
    drop(writer);

    if let Some((out, file)) = staging {
        if wave_file {
            mux::finish_wave(&file, &out_stream, job.bitexact)?;
        }
        out.publish(&job, file)?;
    }
    Ok(())
}

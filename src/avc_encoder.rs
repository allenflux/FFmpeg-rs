//! 带码率或显式参考帧限制的 H.264 软件编码。所有时间戳由视频通道提供。
//! 只启用 I/P 帧，编码顺序和显示顺序相同。前瞻队列独立于复用器的包队列。
use crate::{limits, media::Result as MediaResult, options::Job};
use rff_core::{Dictionary, Error, Frame, Packet, PixelFormat, Result, VideoFrame};
use rff_format::Stream;
use rusty_h264_common::{Profile, YuvFrame, nal::find_start_code};
use rusty_h264_encoder::{Encoder, EncoderConfig, Preset};
use std::collections::VecDeque;

#[derive(Default)]
pub(crate) struct Parameters {
    refs: Option<u32>,
    ahead: Option<u32>,
}

impl Parameters {
    pub fn parse(text: &str) -> Option<Self> {
        let mut params = Self::default();
        for arg in text.split(':') {
            let (key, value) = arg.split_once('=')?;
            match key {
                "ref" => params.refs = Some(value.parse().ok().filter(|n| (1..=16).contains(n))?),
                "rc-lookahead" => params.ahead = Some(value.parse().ok().filter(|n| *n <= 250)?),
                // 保留原始显示时间戳，禁止在编码器里再进行一轮恒定帧率转换。
                "force-cfr" if matches!(value, "0" | "false") => {}
                _ => return None,
            }
        }
        Some(params)
    }

    pub fn apply(&self, cfg: &mut EncoderConfig) {
        if let Some(n) = self.refs {
            cfg.num_ref_frames = n;
        }
        if let Some(n) = self.ahead {
            cfg.lookahead = n;
            cfg.mbtree = n > 0;
        }
    }
}

fn frame_rate(job: &Job, s: &Stream) -> f32 {
    let ratio = job
        .fps
        .map(|(n, d)| f64::from(n) / f64::from(d))
        .or_else(|| Some(s.nb_frames? as f64 / (s.duration? as f64 * s.time_base.as_f64())))
        .or_else(|| job.input_period.map(|t| 1. / t.as_f64()))
        .or_else(|| (s.time_base.as_f64() >= 1. / 240.).then(|| 1. / s.time_base.as_f64()));
    ratio.filter(|f| (0.1..=600.).contains(f)).unwrap_or(30.) as f32
}

pub(crate) fn open(job: &Job, s: &Stream) -> MediaResult<Box<dyn rff_codec::Encoder>> {
    let opts = &job.vopts;
    let mut cfg = match opts.get("profile") {
        Some("baseline" | "constrained_baseline") => EncoderConfig::baseline(0, 0),
        Some("main") => {
            let mut c = EncoderConfig::new(0, 0);
            c.profile = Profile::Main;
            c.transform_8x8 = false;
            c
        }
        None | Some("high") => EncoderConfig::new(0, 0),
        _ => return Err("不支持该 H.264 档次".into()),
    };
    cfg.preset = match opts.get("preset") {
        None | Some("ultrafast" | "superfast" | "veryfast" | "faster" | "fast") => Preset::Fast,
        Some("medium" | "balanced") => Preset::Balanced,
        Some("slow" | "slower" | "veryslow" | "placebo" | "quality") => Preset::Quality,
        _ => return Err("不支持该 H.264 编码预设".into()),
    };
    if let Some(g) = opts.get("g") {
        cfg.gop_size = g.parse::<u32>()?.max(1);
        cfg.min_keyint = cfg.gop_size;
    }
    if let Some(q) = opts.get("crf").or_else(|| opts.get("qp")) {
        cfg.qp = q
            .parse::<u8>()
            .ok()
            .filter(|q| *q <= 51)
            .ok_or("H.264 量化值必须在 0..51")?;
    } else if let Some(b) = opts.get_bitrate("b") {
        cfg.bitrate = b.try_into()?;
    }
    cfg.framerate = frame_rate(job, s);
    cfg.bframes = 0;
    if opts.get("tune") == Some("zerolatency") {
        cfg.lookahead = 0;
        cfg.mbtree = false;
    }
    if let Some(text) = opts.get("x264-params") {
        Parameters::parse(text)
            .ok_or("不支持或无效的 -x264-params")?
            .apply(&mut cfg);
    }
    Ok(Box::new(Software {
        cfg,
        encoder: None,
        timing: VecDeque::new(),
        ready: VecDeque::new(),
        failure: None,
        done: false,
        alloc: job.access.alloc,
    }))
}

struct Software {
    cfg: EncoderConfig,
    encoder: Option<Encoder>,
    timing: VecDeque<Option<i64>>,
    ready: VecDeque<Packet>,
    failure: Option<Error>,
    done: bool,
    alloc: Option<usize>,
}

fn plane(v: &VideoFrame, i: usize, width: usize, height: usize) -> Result<Vec<u8>> {
    let bad = || Error::invalid("H.264 输入平面尺寸或行跨度无效");
    let stride = *v.strides.get(i).filter(|s| **s >= width).ok_or_else(bad)?;
    let p = v.planes.get(i).ok_or_else(bad)?;
    let mut data = Vec::new();
    data.try_reserve_exact(width.checked_mul(height).ok_or_else(bad)?)
        .map_err(|_| bad())?;
    for row in p.chunks(stride).take(height) {
        data.extend_from_slice(row.get(..width).ok_or_else(bad)?);
    }
    if data.len() != width * height {
        return Err(bad());
    }
    Ok(data)
}

impl Software {
    // 后端每帧只写一个切片。前瞻排空时可能一次返回多帧，参数集应归入随后的关键帧。
    fn emit(&mut self, data: &[u8]) -> Result<()> {
        let mut pos = 0;
        let mut start = 0;
        let mut key = None;
        while let Some(p) = find_start_code(data, pos) {
            pos = p + 3;
            let kind = data
                .get(pos)
                .ok_or_else(|| Error::invalid("编码器输出不完整"))?
                & 31;
            if let Some(idr) = key.take() {
                let at = p - usize::from(p > 0 && data[p - 1] == 0);
                self.packet(&data[start..at], idr)?;
                start = at;
            }
            if matches!(kind, 1 | 5) {
                key = Some(kind == 5);
            }
        }
        if let Some(idr) = key {
            self.packet(&data[start..], idr)?;
        } else if !data.is_empty() {
            return Err(Error::invalid("H.264 编码器输出缺少图像"));
        }
        Ok(())
    }
    fn packet(&mut self, bytes: &[u8], key: bool) -> Result<()> {
        let pts = self
            .timing
            .pop_front()
            .ok_or_else(|| Error::invalid("编码器多返回了视频帧"))?;
        let mut p = Packet::from_data(0, bytes.to_vec());
        p.pts = pts;
        p.dts = pts;
        p.flags.keyframe = key;
        self.ready.push_back(p);
        Ok(())
    }
}

impl rff_codec::Encoder for Software {
    fn configure(&mut self, _: &Dictionary) -> Result<()> {
        Ok(())
    }
    fn send_frame(&mut self, frame: &Frame) -> Result<()> {
        let Frame::Video(v) = frame else {
            return Err(Error::invalid("需要视频帧"));
        };
        let (w, h) = (v.width as usize, v.height as usize);
        if self.done || w == 0 || h == 0 || (w | h) & 1 != 0 || v.format != PixelFormat::Yuv420p {
            return Err(Error::invalid("H.264 编码需要正偶数尺寸的 yuv420p 帧"));
        }
        if self.encoder.is_none() {
            self.cfg.width = w;
            self.cfg.height = h;
            if self.cfg.bitrate > 0 {
                // 码控器只在起始 QP 上下 18 以内调节。低码率、高帧率输入若仍从 26
                // 起步就到不了 QP 51，实际码率会长期高于目标。按每像素预算估计初值。
                let bpp =
                    self.cfg.bitrate as f64 / (f64::from(self.cfg.framerate) * w as f64 * h as f64);
                self.cfg.qp = (26.0 + 6.0 * (0.15 / bpp).log2()).round().clamp(22., 36.) as u8;
            }
            if self.cfg.memory_estimate().total > limits::memory_bytes() / 2
                || self.alloc.is_some_and(|n| w.saturating_mul(h) > n)
            {
                return Err(Error::invalid("H.264 参考帧或前瞻超过内存预算"));
            }
            self.encoder = Some(
                Encoder::new(self.cfg.clone())
                    .map_err(|e| Error::invalid(format!("H.264 参数错误 {e:?}")))?,
            );
        }
        if (w, h) != (self.cfg.width, self.cfg.height)
            || self.timing.len() > self.cfg.lookahead as usize
        {
            return Err(Error::invalid("H.264 帧尺寸改变或前瞻超限"));
        }
        let input = YuvFrame {
            width: w,
            height: h,
            y: plane(v, 0, w, h)?,
            u: plane(v, 1, w / 2, h / 2)?,
            v: plane(v, 2, w / 2, h / 2)?,
        };
        let enc = self
            .encoder
            .as_mut()
            .ok_or_else(|| Error::invalid("H.264 编码器未初始化"))?;
        let data = enc
            .try_encode(&input)
            .map_err(|e| Error::invalid(format!("H.264 编码失败 {e:?}")))?;
        self.timing.push_back(v.pts);
        self.emit(&data)
    }
    fn receive_packet(&mut self) -> Result<Packet> {
        if let Some(e) = self.failure.take() {
            return Err(e);
        }
        self.ready
            .pop_front()
            .ok_or(if self.done { Error::Eof } else { Error::Again })
    }
    fn flush(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        if let Some(enc) = &mut self.encoder {
            let data = enc.flush();
            self.failure = self.emit(&data).err();
            if !self.timing.is_empty() && self.failure.is_none() {
                self.failure = Some(Error::invalid("H.264 编码器排空时丢帧"));
            }
        }
    }
}

//! 带码率或显式参考帧限制的 H.264 软件编码。所有时间戳由视频通道提供。
//! 只启用 I/P 帧，编码顺序和显示顺序相同。前瞻队列独立于复用器的包队列。
use crate::{limits, media::Result as MediaResult, options::Job};
use rff_core::{Dictionary, Error, Frame, Packet, PixelFormat, Result, VideoFrame};
use rff_format::Stream;
use rusty_h264_common::{Profile, YuvFrame, YuvPlanes, nal::find_start_code};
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

// 在确定输出尺寸和帧率之后调用。码控器只能在初始 QP 上下 18 以内调节。
// 显式 QP / CRF 不参与平均码率控制。
pub(crate) fn configure_abr(cfg: &mut EncoderConfig) {
    if cfg.bitrate == 0 {
        return;
    }
    let bits_per_frame = f64::from(cfg.bitrate) / f64::from(cfg.framerate);
    let bpp = bits_per_frame / (cfg.width as f64 * cfg.height as f64);
    cfg.qp = (26.0 + 6.0 * (0.15 / bpp).log2()).round().clamp(22., 36.) as u8;

    // 每个 16×16 宏块只有约十位甚至更少时，单靠提高 QP 仍可能用完预算。
    // 细化亚像素运动预测，允许编码器在预测误差足够小时选择 P_SKIP。
    // 比较的是误差平方和与 λ 的乘积阈值，因此按预算倒数的平方调节，
    // 并限制最大容差。跳过的是宏块残差，画面、时间戳和分辨率都保留。
    let bits_per_mb =
        bits_per_frame / (cfg.width.div_ceil(16) as f64 * cfg.height.div_ceil(16) as f64);
    if bits_per_mb < 10.0 {
        cfg.tune_subpel = true;
        cfg.tune_lme_hi = Some(0.35);
        cfg.tune_rd_skip = true;
        cfg.tune_rd_skip_min_free = Some(0);
        cfg.tune_rd_skip_fast_t = Some((48.0 / bits_per_mb).powi(2).min(512.0));
    }
}

// 首帧分块抽样，比较亮度的水平和垂直二阶差分。两方向同时起伏才计入，
// 避免把清晰的横竖边缘或平滑渐变当成随机颗粒。不分配缩略图，也不改输入像素。
fn grainy(input: &YuvPlanes<'_>) -> bool {
    let (w, h, stride) = (input.width, input.height, input.stride_y);
    if w < 16 || h < 16 || !input.is_valid() {
        return false;
    }
    let mut rough = 0usize;
    let mut count = 0usize;
    // 块内错开取样，规律网格会反复出现同一个差分值，不能按随机噪声处理。
    let mut bins = [0usize; 64];
    for row in 0..h / 16 {
        for col in 0..w / 16 {
            let y = row * 16 + 2 + (col * 7 + row * 3) % 12;
            let x = col * 16 + 2 + (row * 5 + col) % 12;
            let i = y * stride + x;
            let center = 2 * i16::from(input.y[i]);
            let change =
                |step| (center - i16::from(input.y[i - step]) - i16::from(input.y[i + step])).abs();
            let (dx, dy) = (change(1), change(stride));
            if dx >= 8 && dy >= 8 {
                bins[dx.min(63) as usize] += 1;
                rough += 1;
            }
            count += 1;
        }
    }
    rough * 5 > count && bins.iter().all(|&n| n * 2 < rough)
}

fn tune_grain(cfg: &mut EncoderConfig, input: &YuvPlanes<'_>) {
    // 仅用于大画幅、单参考、无前瞻的高速 ABR。显式 QP/CRF 和低码率沿用原设置。
    let pixels = cfg.width as f64 * cfg.height as f64;
    if cfg.bitrate == 0
        || pixels < 4_194_304.0
        || !matches!(cfg.preset, Preset::Fast)
        || !cfg.cabac
        || cfg.num_ref_frames != 1
        || cfg.lookahead != 0
        || f64::from(cfg.bitrate) < 0.30 * pixels * f64::from(cfg.framerate)
        || !grainy(input)
    {
        return;
    }
    // 未校准的头两帧容易提前消耗整段预算，迫使随后几帧急剧提高 QP。
    // 缩小变换块，降低对不可预测纹理的运动惩罚，平缓帧间质量波动。
    cfg.qp = 33;
    cfg.transform_8x8 = false;
    cfg.aq_strength = 0.5;
    cfg.cabac_lambda_scale = 0.25;
    cfg.tune_lme_hi = Some(0.25);
    // 高噪声快速模式使用周期性关键帧，省去场景切换检测保留的整帧副本。
    // 不改变调用方的 GOP 长度、参考帧数及输出帧数。
    cfg.scenecut = 0;
}

fn config(job: &Job, s: &Stream) -> MediaResult<EncoderConfig> {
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
    Ok(cfg)
}

// 仅用于无缩放的转码。输入尺寸经 SPS 复核后才会按此配置分配内存。
// 编码器的模型不含调用方的紧密 YUV 副本，并且存在约 25% 的估算误差。
pub(crate) fn working_set(job: &Job, s: &Stream) -> MediaResult<u64> {
    let mut cfg = config(job, s)?;
    if s.width == 0 || s.height == 0 || s.width > 16384 || s.height > 16384 {
        return Err("H.264 编码尺寸无效".into());
    }
    cfg.width = s.width as usize;
    cfg.height = s.height as usize;
    configure_abr(&mut cfg);
    let estimate = cfg.memory_estimate().total as u64;
    Ok(estimate + estimate.div_ceil(4) + u64::from(s.width) * u64::from(s.height) * 3 / 2)
}

pub(crate) fn open(job: &Job, s: &Stream) -> MediaResult<Box<dyn rff_codec::Encoder>> {
    let mut cfg = config(job, s)?;
    // 索引给出的总包数是原尺寸单路 AVC 转码的帧数上界。第一处允许场景切换的
    // 位置在片尾之后时，不需要为检测切换保留整张上一帧。内存预检仍用完整配置。
    if s.codec_id == rff_core::CodecId::H264
        && job.xerror
        && job.fps.is_none()
        && job.complex.is_none()
        && job.video_filter.is_empty()
        && s.nb_frames
            .is_some_and(|count| count > 0 && count <= u64::from(cfg.min_keyint))
    {
        cfg.scenecut = 0;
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
    fn emit(&mut self, data: Vec<u8>) -> Result<()> {
        let mut pos = 0;
        let mut start = 0;
        let mut key = None;
        while let Some(p) = find_start_code(&data, pos) {
            pos = p + 3;
            let kind = data
                .get(pos)
                .ok_or_else(|| Error::invalid("编码器输出不完整"))?
                & 31;
            if let Some(idr) = key.take() {
                let at = p - usize::from(p > 0 && data[p - 1] == 0);
                self.packet(data[start..at].to_vec(), idr)?;
                start = at;
            }
            if matches!(kind, 1 | 5) {
                key = Some(kind == 5);
            }
        }
        if let Some(idr) = key {
            // 常规单帧直接移交缓冲，只有排空多帧时才分割内存。
            self.packet(
                if start == 0 {
                    data
                } else {
                    data[start..].to_vec()
                },
                idr,
            )?;
        } else if !data.is_empty() {
            return Err(Error::invalid("H.264 编码器输出缺少图像"));
        }
        Ok(())
    }
    fn packet(&mut self, bytes: Vec<u8>, key: bool) -> Result<()> {
        let pts = self
            .timing
            .pop_front()
            .ok_or_else(|| Error::invalid("编码器多返回了视频帧"))?;
        let mut p = Packet::from_data(0, bytes);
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
            configure_abr(&mut self.cfg);
            if self.cfg.memory_estimate().total > limits::memory_bytes() / 2
                || self.alloc.is_some_and(|n| w.saturating_mul(h) > n)
            {
                return Err(Error::invalid("H.264 参考帧或前瞻超过内存预算"));
            }
        }
        if (w, h) != (self.cfg.width, self.cfg.height)
            || self.timing.len() > self.cfg.lookahead as usize
        {
            return Err(Error::invalid("H.264 帧尺寸改变或前瞻超限"));
        }
        // 紧密平面可直接借用；有填充或两个色度跨度不同则继续逐行校验并拷贝。
        let owned;
        let input = if let ([y, u, vp, ..], [sy, su, sv, ..]) =
            (v.planes.as_slice(), v.strides.as_slice())
            && (*sy, *su, *sv) == (w, w / 2, w / 2)
            && let Some(planes) =
                YuvPlanes::new(w, h, y, u, vp, w, w / 2).filter(YuvPlanes::is_valid)
        {
            planes
        } else {
            owned = YuvFrame {
                width: w,
                height: h,
                y: plane(v, 0, w, h)?,
                u: plane(v, 1, w / 2, h / 2)?,
                v: plane(v, 2, w / 2, h / 2)?,
            };
            owned.as_planes()
        };
        if self.encoder.is_none() {
            tune_grain(&mut self.cfg, &input);
            self.encoder = Some(
                Encoder::new(self.cfg.clone())
                    .map_err(|e| Error::invalid(format!("H.264 参数错误 {e:?}")))?,
            );
        }
        let enc = self
            .encoder
            .as_mut()
            .ok_or_else(|| Error::invalid("H.264 编码器未初始化"))?;
        let data = enc
            .encode_planes(&input)
            .map_err(|e| Error::invalid(format!("H.264 编码失败 {e:?}")))?;
        self.timing.push_back(v.pts);
        self.emit(data)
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
            self.failure = self.emit(data).err();
            if !self.timing.is_empty() && self.failure.is_none() {
                self.failure = Some(Error::invalid("H.264 编码器排空时丢帧"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(i: usize) -> u8 {
        let word = (i as u32).wrapping_mul(0x9135e9ab);
        let mixed = (word ^ (word >> 13)).wrapping_mul(0x586447b5);
        120 + (mixed >> 27) as u8
    }

    #[test]
    fn grain_detection_respects_stride_and_preserves_edges() {
        let mut y = vec![127; 80 * 64];
        let uv = vec![128; 32 * 32];
        // 编码器只接受紧密平面。与实际送帧一致，先按跨度拷贝再做检测。
        let noisy = |y: &[u8]| {
            let padded = YuvPlanes::new(64, 64, y, &uv, &uv, 80, 32).unwrap();
            assert!(!grainy(&padded));
            grainy(&padded.to_frame().as_planes())
        };
        assert!(!noisy(&y));
        for row in y.as_chunks_mut::<80>().0 {
            row[8..32].fill(240);
            row[64..].fill(0);
        }
        assert!(!noisy(&y));
        for (i, p) in y.iter_mut().enumerate() {
            *p = if (i / 80 + i % 80) % 2 == 0 { 120 } else { 140 };
        }
        assert!(!noisy(&y));
        for (i, p) in y.iter_mut().enumerate() {
            *p = noise(i);
        }
        assert!(noisy(&y));
    }

    #[test]
    fn grain_tuning_needs_high_rate_fast_single_reference_abr() {
        let (w, h) = (2048, 2048);
        let y: Vec<_> = (0..w * h).map(noise).collect();
        let uv = vec![128; w * h / 4];
        let planes = YuvPlanes::new(w, h, &y, &uv, &uv, w, w / 2).unwrap();
        let mut c = EncoderConfig::new(w, h);
        c.preset = Preset::Fast;
        c.framerate = 24.;
        c.qp = 22;
        c.lookahead = 0;
        c.num_ref_frames = 1;
        c.cabac = true;
        for (rate, refs, lookahead) in [
            (0, 1, 0),
            (1_000_000, 1, 0),
            (50_000_000, 2, 0),
            (50_000_000, 1, 4),
        ] {
            let mut unchanged = c.clone();
            unchanged.bitrate = rate;
            unchanged.num_ref_frames = refs;
            unchanged.lookahead = lookahead;
            tune_grain(&mut unchanged, &planes);
            assert_eq!(unchanged.qp, 22);
        }
        c.bitrate = 50_000_000;
        tune_grain(&mut c, &planes);
        assert_eq!(c.qp, 33);
        assert!(!c.transform_8x8);
        assert_eq!(c.scenecut, 0);
    }
}

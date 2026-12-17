//! 视频通道按包送入解码器，取完当前可用帧再读取下一包，避免无界帧队列。
use crate::filtergraph::{Graph, Pipeline};
use crate::{limits, media::Result, options::Job};
use rff_codec::{CodecParams, CodecRegistry, Decoder, Encoder};
use rff_core::{CodecId, Error, Frame, Packet, PixelFormat, Rational};
use rff_format::Stream;
mod annexb;
pub(crate) mod avc;
mod dual;
pub(crate) mod vp9;

pub(crate) fn register_images(registry: &mut CodecRegistry) {
    rff_codec_png::register(registry);
    rff_codec_jpeg::register(registry);
    rff_codec_gif::register(registry);
    rff_codec_webp::register(registry);
}

pub(crate) fn register(registry: &mut CodecRegistry) {
    rff_codec_h264::register(registry);
    rff_codec_hevc::register(registry);
    rff_codec_rawvideo::register(registry);
    register_images(registry);
    rff_codec_vp9::register(registry);
    rff_codec_avif::register(registry);
}

pub struct Video {
    packed: Option<rff_filter::FilterChain>,
    decoder: Box<dyn Decoder>,
    h264: bool,
    hevc: bool,
    encoder: Box<dyn Encoder>,
    // VP9 后端只接收像素，输出顺序号，不能直接当作容器时间戳。
    vp9_pts: Option<std::collections::VecDeque<i64>>,
    filters: Pipeline,
    dual: Option<Box<dual::Dual>>,
    pub pending: bool,
    raw_planes: Option<vp9::Raw>,
    vp9_guard: Option<vp9::Guard>,
    trim: Option<vp9::Trim>,
    fps_pending: Option<rff_core::VideoFrame>,
    tb: Rational,
    input_tb: Rational,
    fps: Option<(i32, i32)>,
    start: i64,
    end: Option<i64>,
    frame_duration: i64,
    frames: u64,
    limit: u64,
    index: usize,
    pub done: bool,
}

pub(crate) fn check_size((w, h): (u32, u32)) -> Result<()> {
    // 留出参考帧、编码器运动估计、滤镜临时帧和容器索引的空间。
    if w == 0
        || h == 0
        || w > 16384
        || h > 16384
        || u64::from(w) * u64::from(h) * 64 > limits::memory_bytes() as u64
    {
        return Err(format!("分辨率 {w}x{h} 无效或超出内存预算").into());
    }
    Ok(())
}

fn validate_h264(data: &[u8]) -> Result<()> {
    crate::avformat::decoder::check_annexb(data)
        .map_err(|e| format!("H.264 参数不支持、损坏或超出预算（{e}）"))?;
    Ok(())
}

// 裸流软件解码器在送包时校验 SPS 和切片，其他解码器沿用外部校验。
fn validated_externally(input: &Stream, job: &Job) -> Option<CodecId> {
    if input.codec_string.as_deref() == Some("Annex B")
        && (input.codec_id == CodecId::Hevc
            || matches!(job.hwaccel.as_deref(), None | Some("none")))
    {
        None
    } else {
        Some(input.codec_id)
    }
}

fn open_decoder(
    input: &Stream,
    job: &Job,
    registry: &CodecRegistry,
    avc: Option<avc::Avc>,
    raw: bool,
) -> Result<Box<dyn Decoder>> {
    let h264 = input.codec_id == CodecId::H264;
    let hevc = input.codec_id == CodecId::Hevc;
    if let Some(decoder) = avc
        && matches!(job.hwaccel.as_deref(), None | Some("none" | "auto"))
    {
        return Ok(Box::new(decoder.output_8bit(!raw)));
    }
    check_size((input.width, input.height))?;
    if h264
        && input.codec_string.as_deref() == Some("Annex B")
        && matches!(job.hwaccel.as_deref(), None | Some("none"))
    {
        return Ok(Box::new(avc::Avc::new(input)?.output_8bit(!raw)));
    }
    if hevc && !input.extradata.is_empty() {
        if input.extradata[0] == 1 {
            let cfg = rff_format::hvc::parse_hvcc(&input.extradata).ok_or("HEVC 配置无效")?;
            crate::avformat::decoder::check_hevc(&cfg.headers_annexb)
                .map_err(|_| "HEVC 参数超出限制")?;
        } else {
            crate::avformat::decoder::check_hevc(&input.extradata)
                .map_err(|_| "HEVC 参数超出限制")?;
        }
    }
    if h264 && !input.extradata.is_empty() {
        if input.extradata[0] == 1 {
            let avcc = rff_format::avc::parse_avcc(&input.extradata).ok_or("无效 avcC 数据")?;
            if !avcc.headers_annexb.is_empty() {
                validate_h264(&avcc.headers_annexb)?;
            }
        } else {
            validate_h264(&input.extradata)?;
        }
    }
    let device = job.hw_device.as_deref().unwrap_or("0").parse::<u16>()? as i32;
    let mut decoder = match job.hwaccel.as_deref() {
        Some("cuda" | "nvdec" | "cuvid") => crate::gpu::decoder(input.codec_id, device)?,
        Some("auto") => crate::gpu::decoder(input.codec_id, device)
            .or_else(|_| registry.find_decoder(input.codec_id))?,
        None | Some("none") => registry.find_decoder(input.codec_id)?,
        Some(other) => return Err(format!("不支持硬件解码方式 {other}").into()),
    };
    decoder.configure(&CodecParams {
        codec_id: input.codec_id,
        width: input.width,
        height: input.height,
        pixel_format: input.pixel_format,
        extradata: input.extradata.clone(),
        ..Default::default()
    })?;
    if input.codec_string.as_deref() == Some("Annex B") {
        let hevc_format = if hevc {
            let fmt = input.pixel_format.ok_or("HEVC 缺少颜色格式")?;
            if !matches!(fmt, PixelFormat::Yuv420p | PixelFormat::Yuv420p10)
                && !matches!(job.hwaccel.as_deref(), None | Some("none"))
            {
                return Err("HEVC 范围扩展仅支持软件解码".into());
            }
            Some(fmt)
        } else {
            None
        };
        return Ok(Box::new(annexb::DisplayClock::new(
            decoder,
            hevc_format,
            (input.width, input.height),
        )));
    }
    Ok(decoder)
}

fn validate_packet(h264: bool, hevc: bool, p: &Packet) -> Result<()> {
    if p.data.len() > limits::memory_bytes() / 8 {
        return Err("视频单包超过内存预算".into());
    }
    if h264 {
        validate_h264(&p.data)?;
    }
    if hevc {
        crate::avformat::decoder::check_hevc(&p.data).map_err(|_| "HEVC 参数超出限制")?;
    }
    Ok(())
}

impl Video {
    pub fn new(
        input: &Stream,
        index: usize,
        codec: CodecId,
        job: &Job,
        raw: bool,
    ) -> Result<(Self, Stream)> {
        let nvenc = matches!(job.video.as_deref(), Some("h264_nvenc" | "hevc_nvenc"));
        let software = !nvenc
            && codec == CodecId::H264
            && (job.vopts.get("x264-params").is_some()
                || job.vopts.get("tune").is_some()
                || (job.vopts.get("b").is_some()
                    && input.color_range != rff_core::ColorRange::Full));
        let direct = software
            && input.codec_id == CodecId::H264
            && job.xerror
            && matches!(job.hwaccel.as_deref(), None | Some("auto" | "none"))
            && job.complex.is_none()
            && job.video_filter.is_empty()
            && job.sws_flags.is_none()
            && job.fps.is_none();
        let encoder_bytes = direct
            .then(|| crate::avc_encoder::working_set(job, input))
            .transpose()?;
        let avc = avc::Avc::transcode(input, job.xerror, encoder_bytes)?;
        let internal =
            avc.is_some() && matches!(job.hwaccel.as_deref(), None | Some("auto" | "none"));
        let source_format = avc
            .as_ref()
            .map(avc::Avc::format)
            .or(input.pixel_format)
            .unwrap_or(PixelFormat::Yuv420p);
        let raw_planes = vp9::Raw::new(
            input,
            codec,
            job,
            raw,
            internal && source_format == PixelFormat::Yuv420p10,
        )?;
        let mut registry = CodecRegistry::new();
        register(&mut registry);
        let decoder = open_decoder(input, job, &registry, avc, raw_planes.is_some())?;
        let device = job.hw_device.as_deref().unwrap_or("0").parse::<u16>()? as i32;
        let mut encoder = if nvenc {
            let fps = job
                .fps
                .map(|(a, b)| (a as u32, b as u32))
                .or_else(|| {
                    let rate = input.nb_frames? as f64
                        / (input.duration? as f64 * input.time_base.as_f64());
                    (rate.is_finite() && rate > 0. && rate <= 600.)
                        .then_some(((rate * 1000.).round() as u32, 1000))
                })
                .unwrap_or((30, 1));
            crate::gpu::encoder(codec, device, &job.vopts, fps)?
        } else if software {
            crate::avc_encoder::open(job, input)?
        } else {
            registry.find_encoder(codec)?
        };
        encoder.configure(&job.vopts)?;
        encoder.set_color_range(input.color_range);
        let resize;
        let spec = if job.sws_flags.as_deref() == Some("bitexact")
            && raw_planes.is_some()
            && job.video_filter.is_empty()
        {
            "null"
        } else if let Some(flags) = &job.sws_flags {
            if job.complex.is_some()
                || !job.video_filter.starts_with("scale=")
                || job.video_filter.contains([',', ';'])
                || job.video_filter.contains("flags=")
                || !flags
                    .split('+')
                    .all(|v| matches!(v, "bitexact" | "bicubic" | "bilinear" | "neighbor"))
            {
                return Err("-sws_flags 只支持单个 scale 的缩放选项".into());
            }
            resize = format!("{}:flags={flags}", job.video_filter);
            &resize
        } else if job.video_filter.is_empty() {
            "null"
        } else {
            &job.video_filter
        };
        let simple;
        let graph = if let Some(graph) = &job.complex {
            graph
        } else {
            simple = Graph::parse(spec, "0:v")?;
            &simple
        };
        let (dual, filters, tb, aspect) = if graph.image {
            let (dual, filters) = dual::Dual::open(input, graph, job, &registry, codec, internal)?;
            let (tb, aspect) = (dual.output_tb, dual.aspect);
            (Some(Box::new(dual)), filters, tb, aspect)
        } else if direct && internal && source_format == PixelFormat::Yuv420p {
            // 解码器逐包复查 SPS。无需额外的缩放或格式转换缓冲。
            (
                None,
                Pipeline::passthrough((input.width, input.height)),
                input.time_base,
                input.pixel_aspect,
            )
        } else {
            let filters = Pipeline::compile(
                graph,
                (input.width, input.height),
                if source_format == PixelFormat::Yuv420p10
                    && input.codec_id == CodecId::H264
                    && raw_planes.is_none()
                {
                    PixelFormat::Yuv420p
                } else {
                    source_format
                },
                input,
                true,
                None,
                input.time_base.as_f64(),
            )?;
            let aspect = filters.aspect(
                graph,
                input.pixel_aspect.or_else(|| {
                    input
                        .codec_string
                        .as_deref()
                        .is_some_and(|s| s.starts_with("V_"))
                        .then_some((1, 1))
                }),
            );
            (None, filters, input.time_base, aspect)
        };
        let (w, h) = filters.size;
        if raw_planes.is_none() && (w | h) & 1 != 0 {
            return Err("yuv420p 输出宽高必须为偶数".into());
        }
        let mut output = Stream::new(index, codec);
        output.media_type = input.media_type;
        output.width = w;
        output.height = h;
        let packed = if matches!(codec, CodecId::Png | CodecId::Webp | CodecId::Gif) {
            Some(rff_filter::FilterChain::parse("format=rgb24")?)
        } else {
            None
        };
        output.pixel_format = Some(if packed.is_some() {
            PixelFormat::Rgb24
        } else if raw_planes.is_some() {
            source_format
        } else {
            PixelFormat::Yuv420p
        });
        output.color_range = input.color_range;
        output.color = input.color;
        output.display_matrix = input.display_matrix;
        // Matroska 未指定 DisplayWidth/Height 时默认等于像素尺寸。
        output.pixel_aspect = aspect.or_else(|| {
            input
                .codec_string
                .as_deref()
                .is_some_and(|name| name.starts_with("V_"))
                .then_some((1, 1))
        });
        output.time_base = match job.fps {
            Some((n, d)) if codec == CodecId::RawVideo => Rational::new(d, n),
            Some((n, _)) => Rational::new(1, n),
            None => tb,
        };
        let ticks = |t: f64| (t / tb.as_f64()).round() as i64;
        let frame_duration = match (input.duration, input.nb_frames) {
            (Some(d), Some(n)) if n > 0 => (d as f64 / n as f64).round() as i64,
            _ => 1,
        }
        .max(1);
        Ok((
            Self {
                decoder,
                h264: !internal && validated_externally(input, job) == Some(CodecId::H264),
                hevc: validated_externally(input, job) == Some(CodecId::Hevc),
                dual,
                pending: false,
                raw_planes,
                vp9_guard: (input.codec_id == CodecId::Vp9).then(vp9::Guard::default),
                trim: job.video_trim,
                fps_pending: None,
                encoder,
                vp9_pts: (codec == CodecId::Vp9).then(std::collections::VecDeque::new),
                filters,
                packed,
                tb: output.time_base,
                input_tb: tb,
                fps: job.fps,
                start: ticks(job.start),
                end: job.end.map(ticks),
                index,
                frame_duration,
                frames: 0,
                limit: job.max_frames.unwrap_or(u64::MAX),
                done: false,
            },
            output,
        ))
    }

    fn drain(&mut self, out: &mut Vec<Packet>) -> Result<()> {
        loop {
            match self.encoder.receive_packet() {
                Ok(mut p) => {
                    if let Some(queue) = &mut self.vp9_pts {
                        p.pts = Some(queue.pop_front().ok_or("VP9 编码器返回的包超过输入帧数")?);
                        p.dts = p.pts;
                    }
                    p.stream_index = self.index;
                    p.time_base = self.tb;
                    if let Some((_, d)) = self.fps {
                        p.duration = i64::from(d / self.tb.num);
                    } else if p.duration <= 0 {
                        p.duration = self.frame_duration;
                    }
                    out.push(p);
                }
                Err(Error::Eof | Error::Again) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub fn process(&mut self, packet: Option<&Packet>) -> Result<Vec<Packet>> {
        if let Some(p) = packet {
            if self.done {
                return Ok(vec![]);
            }
            if let Some(trim) = self.trim {
                let t = p.pts.ok_or("trim 需要输入显示时间戳")?;
                if t >= trim.end {
                    self.done = true;
                    return Ok(vec![]);
                }
                if t < trim.start && !trim.preroll {
                    return Ok(vec![]);
                }
            }
            if self.dual.is_none() && p.duration > 0 {
                self.frame_duration = p.duration;
            }
            validate_packet(self.h264, self.hevc, p)?;
            if let Some(guard) = &mut self.vp9_guard {
                guard.check(&p.data)?;
            }
            self.decoder.send_packet(p)?;
        } else {
            self.decoder.flush();
        }
        self.resume(packet.is_none())
    }

    pub fn resume(&mut self, flushing: bool) -> Result<Vec<Packet>> {
        let mut out = vec![];
        self.pending = false;
        while !self.done {
            let (mut frame, front) = if let Some(dual) = &mut self.dual {
                match dual.next(&mut *self.decoder, flushing)? {
                    dual::Event::Again => break,
                    dual::Event::Eof => {
                        self.done = true;
                        break;
                    }
                    dual::Event::Pair(base, front, duration) => {
                        self.frame_duration = duration;
                        (base, front)
                    }
                }
            } else {
                (
                    match self.decoder.receive_frame() {
                        Ok(Frame::Video(v)) => v,
                        Ok(_) => return Err("视频解码器返回了非视频帧".into()),
                        Err(Error::Again | Error::Eof) => break,
                        Err(e) => return Err(e.into()),
                    },
                    None,
                )
            };
            let timestamp = frame.pts.ok_or("视频缺少显示时间戳")?;
            if timestamp < self.start || self.trim.is_some_and(|trim| timestamp < trim.start) {
                continue;
            }
            if self.end.is_some_and(|end| timestamp >= end) || self.frames >= self.limit {
                self.done = true;
                break;
            }
            frame.pts = Some(
                timestamp
                    .checked_sub(self.start)
                    .ok_or("视频起始时间戳溢出")?,
            );
            if let Some(raw) = &mut self.raw_planes {
                out.push(raw.packet(frame, self.index, self.tb, self.frame_duration)?);
                self.frames += 1;
                self.done = self.frames >= self.limit;
                if !self.done {
                    self.pending = true;
                    return Ok(out);
                }
                break;
            }
            let rendered = if self.dual.is_some() {
                self.filters.join(frame, front)?
            } else {
                self.filters.apply(frame)?
            };
            if let Some(rendered) = rendered {
                if self.dual.is_some() && self.fps.is_some() {
                    // 两路帧率不同，只有看到下一帧才能确定当前画面的结束时间。
                    let pts = rendered.pts.ok_or("合成帧缺少时间戳")?;
                    if let Some(last) = self.fps_pending.replace(rendered) {
                        self.frame_duration = pts
                            .checked_sub(last.pts.ok_or("合成帧缺少时间戳")?)
                            .ok_or("合成帧间隔溢出")?;
                        self.encode_filtered(last, &mut out)?;
                    }
                } else {
                    self.encode_filtered(rendered, &mut out)?;
                }
            }
            self.done = self.frames >= self.limit;
            if self.dual.is_some() && !out.is_empty() && !self.done {
                self.pending = true;
                return Ok(out);
            }
        }
        if (flushing || self.done)
            && self.frames < self.limit
            && let Some(frame) = self.filters.flush()?
        {
            self.encode_filtered(frame, &mut out)?;
        }
        if (flushing || self.done)
            && self.frames < self.limit
            && let Some(last) = self.fps_pending.take()
            && let Some(dual) = &self.dual
        {
            self.frame_duration = dual.tail_duration;
            self.encode_filtered(last, &mut out)?;
        }
        if flushing {
            self.encoder.flush();
            self.drain(&mut out)?;
            if self.vp9_pts.as_ref().is_some_and(|q| !q.is_empty()) {
                return Err("VP9 排空后仍有未写入的帧".into());
            }
        }
        Ok(out)
    }

    fn encode_filtered(
        &mut self,
        mut rendered: rff_core::VideoFrame,
        out: &mut Vec<Packet>,
    ) -> Result<()> {
        let timestamp = rendered.pts.ok_or("滤镜输出缺失显示时间戳")?;
        // 用有理数计算显示区间，避免 30000/1001 这类帧率随片长累积误差。
        let mut until = self.frames + 1;
        if let Some((n, d)) = self.fps {
            let end = timestamp.saturating_add(self.frame_duration).min(
                self.end
                    .map_or(i64::MAX, |end| end.saturating_sub(self.start)),
            );
            let slot = |tick: i64| {
                crate::av_rescale_rnd(
                    tick,
                    i64::from(self.input_tb.num) * i64::from(n),
                    i64::from(self.input_tb.den) * i64::from(d),
                    if self.dual.is_some() { 5 } else { 3 },
                )
            };
            let first = slot(timestamp);
            let last = slot(end);
            if first < 0 || last < first || last - first > 600 {
                return Err("无法安全转换异常的帧间隔".into());
            }
            self.frames = self.frames.max(first as u64);
            until = (last as u64).min(self.limit);
            if self.frames >= until {
                return Ok(());
            }
        }
        if let Some(filter) = self.packed.as_mut() {
            rendered = filter.apply(rendered)?
        }
        let mut filtered = Frame::Video(rendered);
        while self.frames < until {
            if let (Some((_, d)), Frame::Video(v)) = (self.fps, &mut filtered) {
                v.pts = Some(
                    (self.frames as i64)
                        .checked_mul(i64::from(d / self.tb.num))
                        .ok_or("时间戳溢出")?,
                );
            }
            if let Some(queue) = &mut self.vp9_pts
                && let Frame::Video(v) = &filtered
            {
                if queue.len() >= 64 {
                    return Err("VP9 时间戳队列超过帧数上限".into());
                }
                queue.push_back(v.pts.ok_or("缺少 VP9 时间戳")?);
            }
            self.encoder.send_frame(&filtered)?;
            self.frames += 1;
            self.drain(out)?;
            if out.iter().map(|p| p.data.len()).sum::<usize>() > limits::memory_bytes() / 8 {
                return Err("帧率转换缓冲超过内存预算".into());
            }
        }

        Ok(())
    }
}

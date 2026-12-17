//! 双路帧同步。每路最多持有一帧当前画面和一帧前瞻；按需读取副路，
//! 主路 EOF 之后依然逐帧输出较长的副路，不缓存完整视频。
use super::*;
use crate::filtergraph::SyncOptions;
use rff_core::{MediaType, VideoFrame};
use rff_format::Demuxer;
use std::rc::Rc;

pub(super) enum Event {
    Again,
    Eof,
    Pair(VideoFrame, Option<Rc<VideoFrame>>, i64),
}

enum Source {
    Still(Option<VideoFrame>),
    Video {
        demux: Box<dyn Demuxer>,
        decoder: Box<dyn Decoder>,
        index: usize,
        codec: Option<CodecId>,
        vp9_guard: Option<vp9::Guard>,
        flushing: bool,
    },
}

impl Source {
    fn read(&mut self) -> Result<Option<VideoFrame>> {
        let Self::Video {
            demux,
            decoder,
            index,
            codec,
            vp9_guard,
            flushing,
        } = self
        else {
            let Self::Still(frame) = self else {
                unreachable!()
            };
            return Ok(frame.take());
        };
        loop {
            match decoder.receive_frame() {
                Ok(Frame::Video(frame)) => return Ok(Some(frame)),
                Ok(_) => return Err("副路解码器返回了非视频帧".into()),
                Err(Error::Again | Error::Eof) if *flushing => return Ok(None),
                Err(Error::Again | Error::Eof) => {}
                Err(e) => return Err(e.into()),
            }
            match demux.read_packet() {
                Ok(p) if p.stream_index == *index => {
                    validate_packet(
                        *codec == Some(CodecId::H264),
                        *codec == Some(CodecId::Hevc),
                        &p,
                    )?;
                    if let Some(guard) = vp9_guard {
                        guard.check(&p.data)?;
                    }
                    decoder.send_packet(&p)?;
                }
                Ok(_) => continue,
                Err(Error::Eof) => {
                    decoder.flush();
                    *flushing = true;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

struct Branch {
    filter: Pipeline,
    tb: Rational,
    current: Option<Rc<VideoFrame>>,
    next: Option<VideoFrame>,
    ended: bool,
}

impl Branch {
    fn compile(graph: &Graph, stream: &Stream, alpha: bool) -> Result<Self> {
        let format = if alpha {
            PixelFormat::Rgba
        } else {
            stream.pixel_format.unwrap_or(PixelFormat::Yuv420p)
        };
        let filter = Pipeline::compile(
            graph,
            (stream.width, stream.height),
            format,
            stream,
            !alpha,
            None,
            stream.time_base.as_f64(),
        )?;
        Ok(Self {
            filter,
            tb: stream.time_base,
            current: None,
            next: None,
            ended: false,
        })
    }

    fn pts(&self) -> Option<i64> {
        self.current.as_ref()?.pts
    }
    fn next_pts(&self) -> Option<i64> {
        self.next.as_ref()?.pts
    }

    fn push(&mut self, frame: Option<VideoFrame>, clock: Rational) -> Result<()> {
        let rendered = match frame {
            Some(frame) => self.filter.apply(frame)?,
            None => {
                self.ended = true;
                self.filter.flush()?
            }
        };
        if let Some(mut frame) = rendered {
            let pts = rescale(frame.pts.ok_or("视频输入缺少显示时间戳")?, self.tb, clock)?;
            if self.pts().is_some_and(|prev| prev > pts) {
                return Err("合成输入时间戳倒退".into());
            }
            frame.pts = Some(pts);
            self.next = Some(frame);
        }
        Ok(())
    }
}

pub(super) struct Dual {
    source: Source,
    inputs: [Branch; 2],
    opts: SyncOptions,
    clock: Rational,
    pub output_tb: Rational,
    pub aspect: Option<(u32, u32)>,
    duration: i64,
    pub tail_duration: i64,
}

// 与 FFmpeg 的帧同步时间基一致，最小公倍数过大时改用微秒。
fn common(a: Rational, b: Rational) -> Rational {
    let (ad, bd) = (i64::from(a.den), i64::from(b.den));
    let den = ad / crate::av_gcd(ad, bd) * bd;
    if den >= 500_000 {
        Rational::new(1, 1_000_000)
    } else {
        Rational::new(
            crate::av_gcd(i64::from(a.num), i64::from(b.num)) as i32,
            den as i32,
        )
    }
}

fn rescale(pts: i64, from: Rational, to: Rational) -> Result<i64> {
    let v = crate::av_rescale_rnd(
        pts,
        i64::from(from.num) * i64::from(to.den),
        i64::from(from.den) * i64::from(to.num),
        5,
    );
    if matches!(v, i64::MIN | i64::MAX) {
        return Err("双路合成时间戳溢出".into());
    }
    Ok(v)
}

fn cadence(stream: &Stream) -> Rational {
    if let (Some(d), Some(n)) = (stream.duration, stream.nb_frames)
        && d > 0
        && n > 0
        && u64::try_from(d).is_ok_and(|d| d % n == 0)
    {
        let q = crate::utility::reduce(
            i128::from(d) * i128::from(stream.time_base.num),
            i128::from(n) * i128::from(stream.time_base.den),
            i64::from(i32::MAX),
        )
        .0;
        if q.num > 0 && q.den > 0 {
            return Rational::new(q.num, q.den);
        }
    }
    stream.time_base
}

impl Dual {
    pub fn open(
        input: &Stream,
        graph: &Graph,
        job: &Job,
        registry: &CodecRegistry,
        codec: CodecId,
        primary_avc: bool,
    ) -> Result<(Self, Pipeline)> {
        let path = job
            .extra_input
            .as_deref()
            .ok_or("滤镜图引用了缺失的第二个输入")?;
        let (graphs, join, opts) = graph.branches()?;
        let (mut demux, _) = crate::media::input(&crate::media::formats(), &job.second(path))?;
        let tracks = demux.read_header()?;
        job.second_access.header(&tracks)?;
        if tracks.len() > 1024 || tracks.iter().enumerate().any(|(i, s)| s.index != i) {
            return Err("第二个输入的轨道数量或编号无效".into());
        }
        let second = if job.video_filter.contains("[1:0]") {
            tracks.first().filter(|s| s.media_type == MediaType::Video)
        } else {
            tracks.iter().find(|s| s.media_type == MediaType::Video)
        }
        .ok_or("第二个输入没有匹配的视频轨道")?;
        check_size((second.width, second.height))?;
        if second.time_base.num <= 0 || second.time_base.den <= 0 {
            return Err("第二路视频时间基无效".into());
        }
        demux.set_discard(
            &tracks
                .iter()
                .map(|s| s.index != second.index)
                .collect::<Vec<_>>(),
        );
        let streams = [input, second];
        let m = opts.main;
        let f = 1 - m;
        let alpha = opts.overlay
            && m == 0
            && matches!(
                second.codec_id,
                CodecId::Png | CodecId::Jpeg | CodecId::Webp | CodecId::Gif
            );
        let inputs = [
            Branch::compile(&graphs[0], input, false)?,
            Branch::compile(&graphs[1], second, alpha)?,
        ];
        let clock = if opts.pass {
            streams[m].time_base
        } else {
            common(input.time_base, second.time_base)
        };
        let rate = cadence(streams[m]);
        let fixed = opts.overlay || rate == cadence(streams[f]);
        let output_tb = if codec == CodecId::RawVideo && fixed {
            rate
        } else if opts.overlay {
            streams[m].time_base
        } else {
            clock
        };
        let duration = if fixed {
            rescale(1, rate, output_tb)?.max(1)
        } else {
            1
        };
        let filter = Pipeline::compile(
            &join,
            inputs[m].filter.size,
            PixelFormat::Yuv420p,
            streams[m],
            true,
            Some((
                inputs[f].filter.size,
                if alpha {
                    PixelFormat::Rgba
                } else {
                    PixelFormat::Yuv420p
                },
            )),
            output_tb.as_f64(),
        )?;
        let aspect = filter.aspect(
            &join,
            inputs[m].filter.aspect(&graphs[m], streams[m].pixel_aspect),
        );
        // 同时预留两套解码器、前瞻帧、合成帧和编码端的空间。
        let area = |(w, h): (u32, u32)| u64::from(w) * u64::from(h);
        let avc = avc::Avc::container(second, job.xerror)?;
        let internal =
            avc.is_some() && matches!(job.hwaccel.as_deref(), None | Some("auto" | "none"));
        let budget = streams
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let reserve =
                    if s.codec_string.as_deref() == Some("Annex B") || [primary_avc, internal][i] {
                        128
                    } else {
                        32
                    };
                area((s.width, s.height)) * reserve
            })
            .sum::<u64>()
            + inputs.iter().map(|s| area(s.filter.size) * 8).sum::<u64>()
            + area(filter.size) * 24;
        if budget > limits::memory_bytes() as u64 {
            return Err("双路合成超出内存预算".into());
        }
        let source = if alpha {
            let mut image = crate::media::load_overlay(path, &mut *demux, second)?;
            image.pts = Some(0);
            Source::Still(Some(image))
        } else {
            Source::Video {
                decoder: open_decoder(second, job, registry, avc, false)?,
                demux,
                index: second.index,
                codec: if internal {
                    None
                } else {
                    validated_externally(second, job)
                },
                vp9_guard: (second.codec_id == CodecId::Vp9).then(vp9::Guard::default),
                flushing: false,
            }
        };
        Ok((
            Self {
                source,
                inputs,
                opts,
                clock,
                output_tb,
                aspect,
                duration,
                // 变帧率拼接的 fps 滤镜以最后一帧的 PTS 作为 EOF 边界。
                tail_duration: if fixed { duration } else { 0 },
            },
            filter,
        ))
    }

    pub fn next(&mut self, primary: &mut dyn Decoder, flushing: bool) -> Result<Event> {
        let m = self.opts.main;
        let f = 1 - m;
        loop {
            for i in [m, f] {
                let branch = &mut self.inputs[i];
                while branch.next.is_none() && !branch.ended {
                    let frame = if i == 1 {
                        self.source.read()?
                    } else {
                        match primary.receive_frame() {
                            Ok(Frame::Video(v)) => Some(v),
                            Ok(_) => return Err("主路解码器返回了非视频帧".into()),
                            Err(Error::Again | Error::Eof) if flushing => None,
                            Err(Error::Again | Error::Eof) => return Ok(Event::Again),
                            Err(e) => return Err(e.into()),
                        }
                    };
                    branch.push(frame, self.clock)?;
                }
                if branch.next.is_none()
                    && ((self.opts.overlay && i == m)
                        || (branch.current.is_none() && !self.opts.overlay))
                {
                    return Ok(Event::Eof);
                }
            }

            let Some(pts) = self.inputs.iter().filter_map(Branch::next_pts).min() else {
                return Ok(Event::Eof);
            };
            let emit = !self.opts.overlay || self.inputs[m].next_pts() == Some(pts);
            for (i, branch) in self.inputs.iter_mut().enumerate() {
                // 上游的 EOF 在最后一个 PTS 后一个同步时钟刻度生效。
                if branch.next.is_none() && branch.pts().is_some_and(|p| p < pts) {
                    if self.opts.shortest {
                        return Ok(Event::Eof);
                    }
                    if self.opts.pass && i == f {
                        branch.current = None;
                    }
                }
                let nearest = self.opts.nearest
                    && i == f
                    && branch
                        .next_pts()
                        .zip(branch.pts())
                        .is_some_and(|(next, cur)| next.abs_diff(pts) < pts.abs_diff(cur));
                if branch.next_pts() == Some(pts) || nearest {
                    branch.current = branch.next.take().map(Rc::new);
                }
            }
            if !emit || (!self.opts.overlay && self.inputs[f].current.is_none()) {
                continue;
            }
            let Some(base) = self.inputs[m].current.as_deref() else {
                continue;
            };
            let mut base = base.clone();
            base.pts = Some(rescale(pts, self.clock, self.output_tb)?);
            return Ok(Event::Pair(
                base,
                self.inputs[f].current.clone(),
                self.duration,
            ));
        }
    }
}

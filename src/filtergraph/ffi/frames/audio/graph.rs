//! 给 Rust 调用者的安全包装。与 C 接口共用节点初始化、格式协商、时钟和尾部排空。
//! 仅在图边界把 RFF 的交错数据转入或转出由 AVFrame 持有的平面。
use super::*;
use rff_core::{AudioFrame, Rational, SampleFormat};

pub(crate) struct AudioGraph {
    graph: Box<RawGraph>,
    input: Params,
    output: Params,
    pub(crate) rate: u32,
    pub(crate) channels: u16,
    pub(crate) time_base: Rational,
    pub(crate) format: SampleFormat,
}

fn message(code: i32) -> String {
    match code {
        ENOMEM | AGAIN => "音频滤镜工作区超过内存预算".into(),
        EOF => "音频滤镜已排空".into(),
        _ => format!("音频滤镜参数、格式或数据无效，错误码 {code}"),
    }
}

unsafe fn node(graph: *mut RawGraph, kind: &str, args: &str) -> Fallible<*mut Context> {
    let filter = FILTERS
        .iter()
        .find(|f| f.kind == kind && (f.inputs == AUDIO.as_ptr() || f.outputs == AUDIO.as_ptr()))
        .ok_or(EINVAL)?;
    // SAFETY: 图由当前构造函数独占，分配的每个上下文最终随图回收。
    unsafe {
        let c = super::super::super::allocate(graph, filter, kind)?;
        init(c, args)?;
        Ok(c)
    }
}

impl AudioGraph {
    // acrossfade 只需要在归一化位置求增益，曲线选择和计算与 afade 共用。
    pub(crate) fn fade_curve(name: &str) -> Result<impl Fn(f64) -> f64 + use<>, String> {
        if name.contains([':', '=']) {
            return Err("无效的淡入淡出曲线".into());
        }
        let curve = effects::Fade::parse(&format!("c={name}"), 44100).map_err(message)?;
        Ok(move |x| curve.gain(x))
    }

    pub(crate) fn trim_has_end(args: &str, rate: i32) -> bool {
        time::Trim::parse(args, rate).is_ok_and(|trim| trim.has_end())
    }

    pub(crate) fn new(
        spec: &str,
        rate: u32,
        channels: u16,
        format: SampleFormat,
        time_base: Rational,
        no_auto: bool,
        guess_max: i32,
    ) -> Result<Self, String> {
        let name = match format {
            SampleFormat::S16 => "s16",
            SampleFormat::S32 => "s32",
            SampleFormat::F32 => "flt",
            _ => return Err("音频滤镜仅接受交错 S16、S32 或 F32".into()),
        };
        if !(1..=32).contains(&channels)
            || !(1..=768000).contains(&rate)
            || time_base.num <= 0
            || time_base.den <= 0
            || spec.len() > 65536
        {
            return Err(message(EINVAL));
        }
        let layout = if i32::from(channels) > guess_max {
            format!("channel_layout={channels}C")
        } else {
            format!("channels={channels}")
        };
        let args = format!(
            "sample_rate={rate}:{layout}:sample_fmt={name}:time_base={}/{}",
            time_base.num, time_base.den
        );
        let mut graph = Box::<RawGraph>::default();
        graph.no_auto_convert = no_auto;
        let ptr = ptr::from_mut(&mut *graph);
        // SAFETY: Box 保证图地址不随包装对象移动，连线只在建图时修改。
        let (input, output) = unsafe {
            let src = node(ptr, "abuffer", &args).map_err(message)?;
            let mut prev = src;
            if !spec.trim().is_empty() {
                for token in crate::filtergraph::split(spec).map_err(|e| e.to_string())? {
                    let token = token.trim();
                    let (kind, args) = token.split_once('=').unwrap_or((token, ""));
                    if matches!(kind, "abuffer" | "abuffersink") {
                        return Err(message(EINVAL));
                    }
                    let next =
                        node(ptr, kind, args).map_err(|n| format!("{kind} {}", message(n)))?;
                    connect(prev, 0, next, 0).map_err(message)?;
                    prev = next;
                }
            }
            let sink = node(ptr, "abuffersink", "").map_err(message)?;
            connect(prev, 0, sink, 0).map_err(message)?;
            linear(&mut graph, src, sink, true).map_err(message)?;
            ((*src).params, (*sink).params)
        };
        let format = match av_get_packed_sample_fmt(output.format) {
            1 => SampleFormat::S16,
            2 => SampleFormat::S32,
            3 => SampleFormat::F32,
            4 => SampleFormat::F64,
            _ => return Err("音频滤镜输出需要 16/32 位整数或单、双精度浮点".into()),
        };
        Ok(Self {
            graph,
            input,
            output,
            rate: output.sample_rate as u32,
            channels: output.ch_layout.nb_channels as u16,
            time_base: Rational::new(output.tb.num, output.tb.den),
            format,
        })
    }

    pub(crate) fn layout_name(&self) -> Option<String> {
        let mut buf = [0; 512];
        // SAFETY: 图仅包含标准或未指定的布局，输出缓冲区在整个调用期间有效。
        unsafe {
            let n = av_channel_layout_describe(&self.output.ch_layout, buf.as_mut_ptr(), buf.len());
            if n < 0 || n as usize >= buf.len() {
                return None;
            }
            text(buf.as_ptr()).ok().map(str::to_owned)
        }
    }
    pub(crate) fn silence_reports(&mut self) {
        self.graph.audio_plan.silence_reports();
    }
    pub(crate) fn ended(&self) -> bool {
        self.graph.eof || self.graph.audio_plan.ended
    }

    pub(crate) fn process(&mut self, frame: Option<AudioFrame>) -> Result<Vec<AudioFrame>, String> {
        self.convert(frame).map_err(message)
    }

    fn convert(&mut self, input: Option<AudioFrame>) -> Fallible<Vec<AudioFrame>> {
        let mut results = Vec::new();
        let mut total = 0usize;
        // SAFETY: 创建的 AVFrame 均为当前函数或滤镜图独占。外部缓冲只在长度检查后复制。
        unsafe {
            if let Some(f) = input {
                if self.ended() {
                    return Err(EOF);
                }
                if self.input.sample_rate as u32 != f.sample_rate
                    || self.input.ch_layout.nb_channels != i32::from(f.channels)
                    || !matches!(
                        (self.input.format, f.format),
                        (1, SampleFormat::S16) | (2, SampleFormat::S32) | (3, SampleFormat::F32)
                    )
                {
                    return Err(EINVAL);
                }
                if f.samples == 0 {
                    return Ok(results);
                }
                let n = i32::try_from(f.samples).map_err(|_| EINVAL)?;
                let size = sample_bytes(self.input, n)?;
                let data = f.planes.first().and_then(|p| p.get(..size)).ok_or(EINVAL)?;
                let empty = OwnedFrame::new(Reservation::default())?;
                let frame = allocate(self.input, n, empty.ptr, true)?;
                ptr::copy_nonoverlapping(data.as_ptr(), (*frame.ptr).data[0], size);
                (*frame.ptr).pts = f.pts.unwrap_or(i64::MIN);
                (*frame.ptr).duration = ticks(self.input, n);
                if let Some(result) = self.graph.audio_plan.process(frame)? {
                    results.push(self.pack(result, &mut total)?);
                }
            } else {
                self.graph.eof = true;
            }
            while let Some(result) = self.graph.audio_plan.pull(self.graph.eof)? {
                results.try_reserve(1).map_err(|_| ENOMEM)?;
                results.push(self.pack(result, &mut total)?);
            }
        }
        Ok(results)
    }

    fn pack(&self, owner: OwnedFrame, total: &mut usize) -> Fallible<AudioFrame> {
        // SAFETY: 这里只读取由图分配且未交给外部调用方的帧，协商参数保证平面数量与长度。
        unsafe {
            let f = &*owner.ptr;
            let size = sample_bytes(self.output, f.nb_samples)?;
            *total = total.checked_add(size.saturating_add(128)).ok_or(ENOMEM)?;
            if *total > crate::limits::memory_bytes() / 4 {
                return Err(ENOMEM);
            }
            let mut data = Vec::new();
            data.try_reserve_exact(size).map_err(|_| ENOMEM)?;
            if av_sample_fmt_is_planar(f.format) == 0 {
                data.extend_from_slice(std::slice::from_raw_parts(f.data[0], size));
            } else {
                let width = av_get_bytes_per_sample(f.format) as usize;
                for i in 0..f.nb_samples as usize {
                    for &plane in &f.data[..self.output.ch_layout.nb_channels as usize] {
                        data.extend_from_slice(std::slice::from_raw_parts(
                            plane.add(i * width),
                            width,
                        ));
                    }
                }
            }
            Ok(AudioFrame {
                sample_rate: self.rate,
                channels: self.channels,
                format: self.format,
                pts: (f.pts != i64::MIN).then_some(f.pts),
                planes: vec![data],
                samples: f.nb_samples as usize,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(spec: &str, rate: i32) -> AudioGraph {
        AudioGraph::new(
            spec,
            rate as u32,
            2,
            SampleFormat::S16,
            Rational::new(1, rate),
            false,
            i32::MAX,
        )
        .expect("音频图应可配置")
    }
    fn pcm(rate: u32, start: usize, samples: usize) -> AudioFrame {
        let data = (start..start + samples)
            .flat_map(|n| [n as i16, -(n as i16)])
            .flat_map(i16::to_ne_bytes)
            .collect();
        AudioFrame {
            sample_rate: rate,
            channels: 2,
            format: SampleFormat::S16,
            samples,
            planes: vec![data],
            pts: Some(start as i64),
        }
    }

    fn samples(frames: &[AudioFrame]) -> Vec<i16> {
        frames
            .iter()
            .flat_map(|f| {
                f.planes[0]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|v| i16::from_ne_bytes([v[0], v[1]]))
            })
            .collect()
    }

    #[test]
    fn selected_frames_keep_original_pts_and_use_new_rate() {
        crate::avutil::isolated(|| {
            let mut g = graph(
                r"aselect=eq(n\,1),asetrate=r=22050,afade=t=out:ss=2:ns=4",
                44100,
            );
            assert_eq!(g.rate, 22050);
            assert_eq!(g.time_base, Rational::new(1, 22050));
            assert!(g.process(Some(pcm(44100, 0, 2))).unwrap().is_empty());
            let out = g.process(Some(pcm(44100, 2, 5))).unwrap();
            assert_eq!(out[0].pts, Some(2));
            assert_eq!(samples(&out), [2, -2, 2, -2, 2, -2, 1, -1, 0, 0]);
            assert!(g.process(None).unwrap().is_empty());
        });
    }

    #[test]
    fn common_delay_keeps_original_packet_boundaries() {
        crate::avutil::isolated(|| {
            let mut g = graph("adelay=2050S:all=1,aformat=s16", 44100);
            let out = g.process(Some(pcm(44100, 0, 4))).unwrap();
            assert_eq!(
                out.iter()
                    .map(|f| (f.pts.unwrap(), f.samples))
                    .collect::<Vec<_>>(),
                [(0, 2048), (2048, 2), (2050, 4)]
            );
            assert!(samples(&out[..2]).iter().all(|&x| x == 0));
            assert_eq!(samples(&out[2..]), [0, 0, 1, -1, 2, -2, 3, -3]);
            assert!(g.process(None).unwrap().is_empty());
        });
    }
    #[test]
    fn huge_discarded_pad_stops_before_generating_frames() {
        crate::avutil::isolated(|| {
            let mut g = graph(
                "apad=packet_size=1:pad_len=9223372036854775807,aselect=0",
                44100,
            );
            assert!(g.process(None).is_err());
        });
    }
    #[test]
    fn pad_and_delay_drains_pass_through_downstream_filters() {
        crate::avutil::isolated(|| {
            let mut g = graph(
                "adelay=3S|0S,apad=pad_len=2:packet_size=1,pan=mono|c0=c0-c1,aformat=s16",
                44100,
            );
            let mut out = g.process(Some(pcm(44100, 1, 2))).unwrap();
            out.extend(g.process(Some(pcm(44100, 3, 2))).unwrap());
            out.extend(g.process(None).unwrap());
            assert_eq!(
                out.iter().map(|f| f.pts.unwrap()).collect::<Vec<_>>(),
                [1, 3, 5, 8, 9]
            );
            assert_eq!(samples(&out), [1, 2, 3, 5, 2, 3, 4, 0, 0]);
            assert!(g.process(None).unwrap().is_empty());
        });
    }

    #[test]
    fn pan_packed_planar_and_unknown_layout() {
        crate::avutil::isolated(|| {
            for prefix in ["", "aformat=s16p,"] {
                let mut g = graph(&format!("{prefix}pan=2C|c0=c1|c1<c0+c1,aformat=s16"), 44100);
                assert_eq!(g.layout_name().as_deref(), Some("2 channels"));
                let out = g.process(Some(pcm(44100, 32766, 2))).unwrap();
                assert_eq!(samples(&out), [-32766, 0, -32767, 0]);
            }
        });
    }

    #[test]
    fn effects_reject_invalid_layouts_coefficients_and_unbounded_tails() {
        crate::avutil::isolated(|| {
            for spec in [
                "pan=mono|c0=FL+c1",
                "pan=stereo|c0=c0+c0",
                "pan=stereo|c2=c0",
                "pan=mono|c0=NaN*c1",
                "pan=mono|c0=UNK",
                "afade=ss=9223372036854775807",
                "afade=ns=0",
                "asetrate=r=0",
                "apad=packet_size=1",
                "apad=pad_len=5:whole_len=3",
                "aecho=delays=4|5:decays=0.1",
                "adelay=18446744073709551615S",
            ] {
                assert!(
                    AudioGraph::new(
                        spec,
                        44100,
                        2,
                        SampleFormat::S16,
                        Rational::new(1, 44100),
                        false,
                        i32::MAX
                    )
                    .is_err(),
                    "{spec}"
                );
            }
        });
    }

    #[test]
    fn trim_interleaved_and_planar() {
        crate::avutil::isolated(|| {
            // 与 FATE 相同的时钟和输入帧长。逐个采样点检查前后边界及声道顺序。
            for (spec, first, last) in [
                ("atrim=start=0.1:duration=0.01", 4410, 4851),
                (
                    "atrim=start=0.05:start_sample=1025:end=0.1:end_sample=4411",
                    1025,
                    4411,
                ),
                ("atrim=start_sample=26:end_sample=80", 26, 80),
                ("atrim=0.1:0.2", 4410, 8820),
            ] {
                let mut graph = graph(&format!("{spec},aformat=s16p"), 44100);
                let mut position = first;
                for start in (0..16384).step_by(4096) {
                    if graph.ended() {
                        break;
                    }
                    for output in graph.process(Some(pcm(44100, start, 4096))).unwrap() {
                        assert_eq!(output.pts, Some(position as i64));
                        assert_eq!(output.planes, pcm(44100, position, output.samples).planes);
                        position += output.samples;
                    }
                }
                assert_eq!(position, last);
                assert!(graph.ended());
                assert!(graph.process(None).unwrap().is_empty());
            }
        });
    }

    #[test]
    fn resample_tail_and_timestamps() {
        crate::avutil::isolated(|| {
            let mut graph = graph("aresample=44100", 48000);
            let mut pts = 0;
            for start in (0..1920).step_by(480) {
                for output in graph.process(Some(pcm(48000, start, 480))).unwrap() {
                    assert_eq!(output.pts, Some(pts));
                    pts += output.samples as i64;
                }
            }
            let tail = graph.process(None).unwrap();
            assert_eq!(tail.len(), 1);
            assert_eq!((tail[0].pts, tail[0].samples), (Some(1748), 16));
            assert!(graph.process(None).unwrap().is_empty());
        });
    }

    #[test]
    fn first_pts_and_drift() {
        crate::avutil::isolated(|| {
            let mut graph = graph(
                r"asetpts=PTS+S+S*floor(ld(1)/4)+st(1\,ld(1)+1)*0,atrim=end=2,aresample=async=300:first_pts=0",
                1000,
            );
            let mut lengths = Vec::new();
            let mut pts = 0;
            for start in (0..2000).step_by(100) {
                if graph.ended() {
                    break;
                }
                for output in graph.process(Some(pcm(1000, start, 100))).unwrap() {
                    assert_eq!(output.pts, Some(pts));
                    pts += output.samples as i64;
                    lengths.push(output.samples);
                }
            }
            assert!(graph.process(None).unwrap().is_empty());
            assert_eq!(pts, 1947);
            assert_eq!(
                lengths,
                [
                    132, 68, 100, 100, 100, 93, 110, 108, 108, 149, 136, 98, 98, 98, 110, 108, 107,
                    106, 18
                ]
            );
        });
    }

    #[test]
    fn invalid_audio_size_does_not_consume_next_frame() {
        crate::avutil::isolated(|| {
            let mut graph = graph("asetnsamples=7:p=0", 1000);
            let mut bad = pcm(1000, 0, 1);
            bad.samples = usize::MAX;
            assert!(graph.process(Some(bad)).is_err());
            assert!(graph.process(Some(pcm(1000, 0, 6))).unwrap().is_empty());
            assert_eq!(graph.process(None).unwrap()[0].samples, 6);
            let mut huge = self::graph("asetnsamples=2147483647", 1000);
            assert!(huge.process(Some(pcm(1000, 0, 1))).is_err());
        });
    }

    #[test]
    fn stalled_sink_recovers_without_losing_samples() {
        crate::avutil::isolated(|| {
            let mut audio = graph("asetnsamples=1", 1000);
            let output = OwnedFrame::new(Reservation::default()).unwrap();
            // SAFETY: 输入和输出为测试独占，图只在当前线程访问。提交时保留输入引用。
            unsafe {
                let input = allocate(audio.input, 128, output.ptr, true).unwrap();
                (*input.ptr).pts = 0;
                let samples = pcm(1000, 0, 128);
                let data = &samples.planes[0];
                ptr::copy_nonoverlapping(data.as_ptr(), (*input.ptr).data[0], data.len());
                let g = &mut *audio.graph;
                submit(g, input.ptr, 8).unwrap();
                assert_eq!(read(g, output.ptr, 65, 0), Err(ENOMEM));
                assert_eq!(g.queue.len(), 64);
                for pos in [0, 64] {
                    read(g, output.ptr, 64, 0).unwrap();
                    let out = &*output.ptr;
                    assert_eq!((out.pts, out.nb_samples), (pos as i64, 64));
                    assert_eq!(
                        std::slice::from_raw_parts(out.data[0], 256),
                        &data[pos * 4..pos * 4 + 256]
                    );
                    av_frame_unref(output.ptr);
                }
                assert_eq!(read(g, output.ptr, 1, 0), Err(AGAIN));
                g.eof = true;
                assert_eq!(read(g, output.ptr, 1, 0), Err(EOF));
            }
        });
    }
}

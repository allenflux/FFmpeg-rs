//! 备用解复用器已经校验并展开样本表。只读取索引，不移动读包游标，也不解码帧。
use super::*;
use rff_format::SampleIndex;

#[derive(Default)]
pub(super) struct Timing {
    pub start: Option<i64>,
    pub duration: Option<i64>,
    pub frames: Option<u64>,
    pub layer_bytes: Option<u64>,
    pub padding: u64,
    pub bit_rate: Option<String>,
    pub nominal: Option<String>,
    pub average: Option<String>,
}

impl Timing {
    pub fn read(
        stream: &Stream,
        index: &dyn SampleIndex,
        track: Option<&mp4::Track>,
    ) -> Option<Self> {
        let i = stream.index;
        let count = index.raw_sample_count(i);
        let tb = stream.time_base;
        let base = TimeBase::try_new(tb.num.try_into().ok()?, tb.den.try_into().ok()?)?;
        let first = index.raw_sample_info(i, 0)?;
        let mut ticks = 0i64;
        let mut bytes = 0u64;
        let mut constant = true;
        let mut gcd = 0;
        // 原版按未经编辑的样本计算平均帧率和码率。最后一帧可能被截短，
        // 不能因此改变恒定帧率视频的标称帧率。
        for n in 0..count {
            let sample = index.raw_sample_info(i, n)?;
            ticks = ticks.checked_add(sample.duration)?;
            bytes = bytes.checked_add(u64::from(sample.size))?;
            if n + 1 < count && sample.duration > 0 {
                constant &= sample.duration == first.duration;
                gcd = crate::av_gcd(gcd, sample.duration);
            }
        }
        // 分片里的包数参与平均帧率计算，但 ffprobe 只把静态样本数写入 nb_frames。
        let fragmented = track.is_some_and(|t| t.fragment_frames > 0);
        let mut result = Self {
            layer_bytes: track.and_then(|t| t.layer_bytes),
            frames: if fragmented {
                track?.count.map(u64::from)
            } else {
                Some(count)
            },
            duration: Some(ticks).filter(|&n| n > 0).or(stream.duration),
            start: index.sample_info(i, 0).map(|s| s.pts),
            ..Self::default()
        };
        if ticks > 0 {
            let bits = i128::from(bytes) * 8 * i128::from(tb.den);
            let units = i128::from(ticks) * i128::from(tb.num);
            // 普通 MOV 采用整数截断，分片 MOV 则通过 av_rescale 就近取整。
            let rate = (bits + if fragmented { units / 2 } else { 0 }) / units;
            result.bit_rate = (rate > 0).then(|| rate.to_string());
            if stream.media_type == MediaType::Video {
                result.average = frame_rate(count.try_into().ok()?, base, ticks as u64);
                let step = if constant { first.duration } else { gcd };
                let threshold = (i64::from(tb.den) / (500 * i64::from(tb.num))).max(1);
                if step > 0 && (constant || step > threshold) {
                    result.nominal = frame_rate(1, base, step as u64);
                }
            }
        }
        // elst 的时长以电影时基表示。空编辑只推迟起点，有效编辑才贡献播放时长。
        let edits = index.edit_list(i);
        if !edits.is_empty()
            && let Some(scale) = index.movie_timescale().filter(|&s| s > 0)
        {
            let convert =
                |v| crate::av_rescale(v, i64::from(tb.den), i64::from(scale) * i64::from(tb.num));
            let delay = edits
                .iter()
                .take_while(|e| e.media_time == -1)
                .try_fold(0i64, |a, e| a.checked_add(e.segment_duration))?;
            let length = edits
                .iter()
                .try_fold(0i64, |a, e| a.checked_add(e.segment_duration))?;
            let start = convert(delay);
            let duration = convert(length.checked_sub(delay)?);
            if start >= 0 {
                result.start = Some(start);
            }
            if duration > 0 {
                result.duration = Some(result.duration.map_or(duration, |v| v.min(duration)));
            }
        }
        if stream.codec_id == CodecId::Aac
            && let (Some(start), Some(sample)) = (result.start, index.sample_info(i, 0))
        {
            // 预卷等于解复用器实际保留的首包到播放起点之间的采样数。
            let gap = start.saturating_sub(sample.pts).max(0);
            result.padding = crate::av_rescale(
                gap,
                i64::from(tb.num) * i64::from(stream.sample_rate),
                i64::from(tb.den),
            )
            .max(0) as u64;
        }
        Some(result)
    }
}

// 与原版一样，先把每条轨道的起点和时长分别舍入到微秒，再计算整部电影的跨度。
// 只取最长轨道的时长会漏掉后开始的音频尾段，选择单轨输出也不应改变全片时长。
pub(super) fn span(streams: &[Stream], timings: &[Option<Timing>]) -> (Option<f64>, Option<f64>) {
    let mut start = i64::MAX;
    let mut end = i64::MIN;
    let mut duration = 0;
    for (s, timing) in streams.iter().zip(timings) {
        let t = timing.as_ref();
        let micros = |ticks| {
            crate::av_rescale(
                ticks,
                1_000_000 * i64::from(s.time_base.num),
                i64::from(s.time_base.den),
            )
        };
        let pts = t.and_then(|t| t.start).map(micros);
        if let Some(v) = pts {
            start = start.min(v);
        }
        if let Some(ticks) = t.and_then(|t| t.duration).or(s.duration) {
            let length = micros(ticks);
            duration = duration.max(length);
            if let Some(v) = pts.and_then(|p| p.checked_add(length)) {
                end = end.max(v);
            }
        }
    }
    duration = duration.max(end.checked_sub(start).unwrap_or_default());
    (
        (start != i64::MAX).then_some(start as f64 / 1e6),
        (duration > 0).then_some(duration as f64 / 1e6),
    )
}

// 与 mov_estimate_video_delay 一样，按解码顺序逐个插入显示时间戳。
// 只保留最大的 16 项，超过此窗口的时间戳不会再影响重排深度。
fn reorder_depth(points: impl Iterator<Item = Option<i64>>) -> Option<usize> {
    let mut recent = [i64::MIN; 16];
    let mut depth = 0;
    for pts in points {
        let pts = pts?;
        let pos = recent.partition_point(|&p| p <= pts);
        depth = depth.max(recent.len() - pos);
        if pos == 0 {
            break;
        }
        recent.copy_within(1..pos, 0);
        recent[pos - 1] = pts;
    }
    Some(depth)
}

pub(super) fn video_delay(stream: &Stream, index: &dyn SampleIndex) -> Option<usize> {
    if stream.codec_id == CodecId::Hevc
        && stream.extradata.len() <= 1 << 20
        && let Some(config) = rff_format::hvc::parse_hvcc(&stream.extradata)
        && let Some(nal) = rff_format::hvc::find_nal_annexb(&config.headers_annexb, 33)
        && (2..=65536).contains(&nal.len())
    {
        let rbsp = rusty_h265::nal::unescape(&nal[2..]);
        if let Ok(Ok(sps)) = std::panic::catch_unwind(|| rusty_h265::ps::parse_sps(&rbsp.data)) {
            return Some(
                sps.ordering
                    .get(usize::from(sps.max_sub_layers_minus1))?
                    .max_num_reorder_pics as usize,
            );
        }
    }
    let i = stream.index;
    reorder_depth((0..index.sample_count(i)).map(|n| index.sample_info(i, n).map(|v| v.pts)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rff_core::Rational;
    use rff_format::SampleInfo;

    struct Samples(&'static [i64]);

    impl SampleIndex for Samples {
        fn sample_count(&self, _: usize) -> u64 {
            self.0.len() as u64
        }

        fn sample_info(&self, _: usize, n: u64) -> Option<SampleInfo> {
            Some(SampleInfo {
                offset: 0,
                size: 500,
                pts: 0,
                dts: 0,
                duration: *self.0.get(n as usize)?,
                sync: true,
            })
        }

        fn read_sample(&mut self, _: usize, _: u64) -> rff_core::Result<Packet> {
            panic!("探测帧率不应读取媒体载荷")
        }

        fn sync_at_or_before(&self, _: usize, _: i64) -> Option<u64> {
            None
        }
    }

    #[test]
    fn reorder_tracks_presentation_depth_and_limits_history() {
        let depth = |pts: &[i64]| reorder_depth(pts.iter().copied().map(Some));
        assert_eq!(depth(&[0, 1, 1, 2]), Some(0));
        assert_eq!(depth(&[0, 4, 1, 2, 3]), Some(1));
        assert_eq!(depth(&[0, 4, 2, 1, 3]), Some(2));
        assert_eq!(reorder_depth((0..1000).rev().map(Some)), Some(16));
        assert_eq!(reorder_depth([Some(1), None].into_iter()), None);
    }

    #[test]
    fn fractional_rate_with_short_last_frame() {
        let mut s = Stream::new(0, CodecId::Hevc);
        s.time_base = Rational::new(1, 30_000);
        let t = Timing::read(&s, &Samples(&[1001, 1001, 998]), None).unwrap();
        assert_eq!(t.nominal.as_deref(), Some("30000/1001"));
        assert_eq!(t.average.as_deref(), Some("30/1"));
        assert_eq!(t.bit_rate.as_deref(), Some("120000"));
        assert!(Timing::read(&s, &Samples(&[i64::MAX, 1]), None).is_none());
    }

    #[test]
    fn format_span_includes_delayed_audio() {
        let mut video = Stream::new(0, CodecId::Hevc);
        video.time_base = Rational::new(1, 15360);
        let mut audio = Stream::new(1, CodecId::Aac);
        audio.time_base = Rational::new(1, 48000);
        let timing = |start, duration| {
            Some(Timing {
                start: Some(start),
                duration: Some(duration),
                ..Timing::default()
            })
        };
        let clocks = [timing(0, 46080), timing(8544, 145408)];
        assert_eq!(span(&[video, audio], &clocks), (Some(0.), Some(3.207333)));
    }
}

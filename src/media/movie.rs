//! MP4 的复制剪切。输入侧定位允许保留关键帧预卷，输出侧只能从达到解码起点的同步样本开始。
mod single;
use super::*;
use rff_core::Rational;
use rff_format::{EditEntry, SampleIndex};
pub(super) use single::omit_empty;

/// 与 movenc 的默认电影时间刻度保持一致。不同轨道用分母的最小公倍数，
/// 避免默认毫秒时间基把每条音轨的尾部都截短一小段。
pub(super) fn timescale(streams: impl Iterator<Item = Rational>) -> i64 {
    let mut scale = 1i64;
    for tb in streams {
        let den = i64::from(tb.den);
        if den <= 0 {
            return 1000;
        }
        scale = scale / crate::av_gcd(scale, den) * den;
        if scale >= i64::from(i32::MAX) {
            return 1000;
        }
    }
    scale.max(1000)
}

/// 原版用微秒比较解码时间戳。先找出舍入到微秒后达到目标的最小非负时间戳，
/// 各包不再用浮点数反复舍入。时间偏移本身仍需按最近的轨道刻度换算。
pub(super) fn threshold(time: f64, tb: Rational) -> i64 {
    let micros = (time * 1_000_000.).round() as i64;
    if micros <= 0 || tb.num <= 0 || tb.den <= 0 {
        return 0;
    }
    let n = (i128::from(micros) * 2 - 1) * i128::from(tb.den);
    let d = 2_000_000 * i128::from(tb.num);
    i64::try_from((n + d - 1) / d).unwrap_or(i64::MAX)
}

/// 有索引时只查表，不读取样本。区间内没有关键帧时不能把起点之前的视频放进输出。
/// 需要在写头前去掉空轨道，否则有效音轨也会随空视频轨一起报错。
pub(super) fn intersects(index: &dyn SampleIndex, stream: &Stream, job: &Job) -> bool {
    let id = stream.index;
    let tb = stream.time_base;
    if tb.num <= 0 || tb.den <= 0 || index.edit_list(id).len() > 1 {
        return true;
    }
    let from = threshold(job.start, tb);
    let end = job.end.map_or(i64::MAX, |e| threshold(e, tb));
    let mut lo = 0;
    let mut hi = index.sample_count(id);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let Some(sample) = index.sample_info(id, mid) else {
            return true;
        };
        if sample.dts < from {
            lo = mid + 1
        } else {
            hi = mid
        }
    }
    for i in lo..index.sample_count(id) {
        let Some(s) = index.sample_info(id, i) else {
            return true;
        };
        if s.dts >= end {
            return false;
        }
        if stream.media_type != MediaType::Video || s.sync {
            return true;
        }
    }
    false
}

/// 仅处理与轨道采样钟一致的 AAC-LC。对 SBR 或显式频率扩展不猜测帧长。
pub(super) fn frame_length(s: &Stream) -> Option<i64> {
    if s.codec_id != CodecId::Aac
        || s.sample_rate == 0
        || s.time_base != Rational::new(1, s.sample_rate as i32)
    {
        return None;
    }
    let [a, b, ..] = s.extradata.as_slice() else {
        return None;
    };
    if a >> 3 != 2 || ((a & 7) << 1 | (b >> 7)) == 15 {
        return None;
    }
    Some(if b & 4 == 0 { 1024 } else { 960 })
}

/// stts 保存编码帧长，elst 保存真正播放的区间。原版可把尾部补零量
/// 放在 Skip Samples 侧数据里，内部音频解码和再次封装都需要还原这一差值。
pub(super) fn tail(index: &dyn SampleIndex, s: &Stream) -> Option<(i64, i64)> {
    let frame = frame_length(s)?;
    let i = s.index;
    let last = index.sample_info(i, index.sample_count(i).checked_sub(1)?)?;
    let scale = i128::from(index.movie_timescale()?.max(1));
    let edits = index.edit_list(i);
    let duration = match edits {
        [a] if a.media_time >= 0 && a.media_rate == 65536 => a.segment_duration,
        [a, b] if a.media_time == -1 && b.media_time >= 0 && b.media_rate == 65536 => {
            a.segment_duration.checked_add(b.segment_duration)?
        }
        _ => return None,
    };
    let end = i64::try_from((i128::from(duration) * i128::from(s.sample_rate) + scale / 2) / scale)
        .ok()?;
    let valid = end.checked_sub(last.pts)?;
    (valid > 0 && valid < frame && valid < last.duration).then_some((last.pts, valid))
}

// 带 B 帧的变帧率 MP4，stts 表示解码间隔。按 -fs 截断时，最后一个包
// 没有下一包的 DTS 可参考，它的展示时长仍应取源文件中相邻 PTS 的差值。
// 与 mov.c 一样，固定时长、重复 PTS 或不可用的索引保留原包时长。
pub(super) fn presentation(
    index: &dyn SampleIndex,
    stream: usize,
    remaining: &mut usize,
    job: &Job,
) -> Option<Vec<i64>> {
    let n = index.sample_count(stream);
    let count = usize::try_from(n).ok()?;
    let bytes = count.checked_mul(size_of::<i64>())?;
    let available = remaining.checked_sub(bytes)?;
    job.access.allocation(bytes).ok()?;
    let first = index.sample_info(stream, 0)?;
    let mut reordered = first.pts != first.dts;
    let mut variable = false;
    for i in 1..n {
        let sample = index.sample_info(stream, i)?;
        reordered |= sample.pts != sample.dts;
        variable |= sample.duration != first.duration;
        if reordered && variable {
            break;
        }
    }
    if !reordered || !variable {
        return None;
    }
    let mut times = Vec::new();
    times.try_reserve_exact(count).ok()?;
    for i in 0..n {
        times.push(index.sample_info(stream, i)?.pts);
    }
    times.sort_unstable();
    if times
        .windows(2)
        .any(|w| !(1..=u64::from(u32::MAX)).contains(&w[1].abs_diff(w[0])))
    {
        return None;
    }
    *remaining = available;
    Some(times)
}

#[derive(Default)]
pub(super) struct Edit {
    first: Option<(i64, i64)>,
    last: i64,
    frame_length: Option<i64>,
    padded: bool,
    preserve_gap: bool,
    single_keyframe: bool,
}
impl Edit {
    pub(super) fn new(s: &Stream, preserve_gap: bool) -> Option<Self> {
        let frame_length = frame_length(s);
        (preserve_gap || frame_length.is_some() || s.media_type == MediaType::Video).then_some(
            Self {
                frame_length,
                preserve_gap,
                ..Self::default()
            },
        )
    }
    pub(super) fn observe(&mut self, p: &mut Packet) {
        let Some(pts) = p.pts else { return };
        self.single_keyframe = self.first.is_none() && p.flags.keyframe;
        self.first.get_or_insert((pts, p.dts.unwrap_or(pts)));
        self.last = self.last.max(pts.saturating_add(p.duration.max(0)));
        self.padded = false;
        if let Some(frame) = self.frame_length
            && (1..frame).contains(&p.duration)
        {
            // 声音内容由原包完整保留，媒体时间按整帧递进，实际播放时长单独写入编辑表。
            p.duration = frame;
            self.padded = true;
        }
    }
    pub(super) fn finish(&self, s: &Stream, file: &File) -> Result<()> {
        if self.single_keyframe
            && s.media_type == MediaType::Video
            && let Some((pts, dts)) = self.first
            && pts > dts
        {
            single::write(file, s.index, u32::try_from(pts.saturating_sub(dts))?)?;
        }
        Ok(())
    }
    pub(super) fn apply(&self, s: &Stream, movie_scale: i64, mux: &mut dyn Muxer) -> Result<()> {
        let Some((pts, dts)) = self.first else {
            return Ok(());
        };
        let single = self.single_keyframe && s.media_type == MediaType::Video && pts > dts;
        let preroll = self.last == 0 && pts < 0;
        if dts > pts || !(single || self.padded || preroll || self.preserve_gap && pts > 0) {
            return Ok(());
        }
        // 各轨不能都减去最早的正 PTS。输出侧指定了 -ss 时，首个关键帧和
        // 首个完整音频包与剪切点之间的间隙也属于播放时间轴。
        let tb = s.time_base;
        let mul = i128::from(tb.num) * i128::from(movie_scale);
        let den = i128::from(tb.den);
        let delay = if self.preserve_gap {
            i64::try_from(i128::from(pts.max(0)) * mul / den)?
        } else {
            0
        };
        // 只复制了输入定位点之前的预卷包时，保留解码偏移。展示区间取有限的
        // 预卷长度，避免把负时长转为无符号数后膨胀成数千秒。
        let length = if preroll {
            dts.saturating_neg()
        } else {
            self.last.saturating_sub(pts.max(0))
        };
        let duration = i64::try_from((i128::from(length) * mul + den - 1) / den)?;
        let edits = [
            EditEntry {
                segment_duration: delay,
                media_time: -1,
                media_rate: 65536,
            },
            EditEntry {
                segment_duration: duration,
                media_time: pts.max(0).saturating_sub(dts),
                media_rate: 65536,
            },
        ];
        if !mux.set_edit_list(s.index, &edits[usize::from(delay == 0)..]) {
            return Err("封装器不支持剪切起始偏移".into());
        }
        Ok(())
    }
}

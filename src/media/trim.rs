//! 复制压缩流时的逐包裁剪。视频在时间轴上裁剪，音频保留原时间戳和包内容，
//! 用首尾需要跳过的每声道样本数描述落在包内的边界。
use super::{Job, Packet, Result, Stream};
use crate::eval::Formula;
use rff_core::{MediaType, Rational};

#[derive(Default, Clone, Copy)]
enum Axis {
    #[default]
    Pts,
    Dts,
    Packet,
    Output,
}
#[derive(Default)]
struct Bound {
    value: Option<i64>,
    axis: Axis,
    relative: bool,
    milli: bool,
    duration: bool,
}
impl Bound {
    fn kind(&mut self, name: &str, end: bool) -> Result<()> {
        self.duration = end && matches!(name, "dur_ts" | "dur_t_msec" | "5" | "6");
        self.milli = matches!(name, "msec_pt" | "msec_dt" | "dur_t_msec" | "3" | "4" | "6");
        self.axis = match name {
            "pts" | "msec_pt" | "0" | "3" => Axis::Pts,
            "dts" | "msec_dt" | "1" | "4" => Axis::Dts,
            "pkt_index" | "2" => Axis::Packet,
            _ if self.duration => Axis::Pts,
            _ => return Err("无效的 trim 时间轴".into()),
        };
        Ok(())
    }
    fn init(&mut self, tb: Rational, end: bool) -> Result<()> {
        self.relative |= self.duration;
        if self.relative && end && matches!(self.axis, Axis::Packet) {
            self.axis = Axis::Output;
        }
        if let Some(v) = self.value.as_mut() {
            if self.duration && *v < 0 {
                return Err("trim 持续时间不能为负".into());
            }
            if self.milli {
                *v = crate::av_rescale(*v, i64::from(tb.den), 1000 * i64::from(tb.num));
                if *v == i64::MIN {
                    return Err("trim 毫秒换算溢出".into());
                }
            }
        }
        Ok(())
    }
    fn delta(&mut self, p: &Packet, idx: [i64; 2], anchor: i64) -> Result<Option<i64>> {
        let Some(value) = &mut self.value else {
            return Ok(Some(0));
        };
        let t = match self.axis {
            Axis::Pts => p.pts,
            Axis::Dts => p.dts,
            Axis::Packet => Some(idx[0]),
            Axis::Output => Some(idx[1]),
        };
        let Some(t) = t else { return Ok(None) };
        if self.relative {
            let offset = if matches!(self.axis, Axis::Pts | Axis::Dts) {
                anchor
            } else {
                0
            };
            *value = t
                .checked_add(offset)
                .and_then(|x| x.checked_add(*value))
                .ok_or("trim 相对边界溢出")?;
            self.relative = false;
        }
        Ok(Some(value.saturating_sub(t)))
    }
}
struct Trim {
    start: Bound,
    end: Bound,
    index: [i64; 2],
    cut: bool,
    carry: u32,
    preroll: Option<usize>,
    before_start: bool,
    ended: bool,
}
fn boolean(s: &str) -> Result<bool> {
    match s {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err("无效的 trim 布尔值".into()),
    }
}
impl Trim {
    fn new(opts: &str, tb: Rational) -> Result<Self> {
        let mut start = Bound::default();
        let mut end = Bound::default();
        let mut cut = true;
        let mut preroll = false;
        let mut limit = 300;
        for (i, part) in opts.split(':').filter(|p| !p.is_empty()).enumerate() {
            let (k, v) = part.split_once('=').unwrap_or((
                [
                    "start",
                    "start_type",
                    "start_rel",
                    "end",
                    "end_type",
                    "end_rel",
                    "trim_packets",
                ]
                .get(i)
                .copied()
                .unwrap_or(""),
                part,
            ));
            match k {
                "start" => start.value = Some(v.parse()?),
                "end" => end.value = Some(v.parse()?),
                "start_type" => start.kind(v, false)?,
                "end_type" => end.kind(v, true)?,
                "start_rel" => start.relative = boolean(v)?,
                "end_rel" => end.relative = boolean(v)?,
                "trim_packets" => cut = boolean(v)?,
                "preroll" => preroll = boolean(v)?,
                "preroll_size" => {
                    limit = v.parse::<usize>()?;
                    if !(1..=i32::MAX as usize).contains(&limit) {
                        return Err("无效的预卷包数".into());
                    }
                }
                _ => return Err(format!("不支持的 trim 选项 {k}").into()),
            }
        }
        if start.value.is_none() && end.value.is_none() {
            return Err("trim 需要至少一个起止边界".into());
        }
        start.init(tb, false)?;
        end.init(tb, true)?;
        Ok(Self {
            preroll: (preroll && start.value.is_some()).then_some(limit),
            before_start: false,
            ended: false,
            start,
            end,
            cut,
            index: [0, 0],
            carry: 0,
        })
    }
    fn apply(&mut self, p: &mut Packet, rate: u32, span: i64, skip: &mut [u32; 2]) -> Result<bool> {
        let idx = self.index;
        self.index[0] = idx[0].checked_add(1).ok_or("trim 包序号溢出")?;
        let span = if rate > 0 { span } else { p.duration.max(0) };
        let head = self.start.delta(p, idx, 0)?;
        let mut keep = head.is_some();
        let mut head = head.unwrap_or(0).max(0);
        if head != 0
            && (!self.cut || head >= span || matches!(self.start.axis, Axis::Packet | Axis::Output))
        {
            keep = false;
            head = 0;
        }
        self.before_start = !keep;
        let audio = self.cut && rate != 0;
        let num = i64::from(p.time_base.num) * i64::from(rate);
        let den = i64::from(p.time_base.den);
        let samples = |v| -> Result<u32> { Ok(crate::av_rescale(v, num, den).try_into()?) };
        let mut trimming = head != 0;
        let mut count = 0;
        if audio {
            count = samples(span)?;
            if skip[0] == 0 {
                skip[0] = self.carry;
            }
            skip[0] = skip[0].max(samples(head)?);
            if !keep || (trimming && count != 0 && skip[0] >= count) {
                if skip[0] > 0 && count == 0 {
                    return Err("音频包缺少样本数".into());
                }
                self.carry = skip[0].saturating_sub(count);
                return Ok(false);
            }
            head = crate::av_rescale(i64::from(skip[0]), den, num);
        }
        if !keep {
            return Ok(false);
        }
        let mut tail = 0;
        if self.end.value.is_some() {
            let delta = self.end.delta(p, idx, head)?.unwrap_or(0);
            // PTS 可能重排，用单调的 DTS 判断是否已越过窗口。
            let clock = match self.end.axis {
                Axis::Dts | Axis::Pts => p.dts,
                Axis::Packet => Some(idx[0]),
                Axis::Output => Some(idx[1]),
            };
            self.ended =
                !self.end.relative && clock.zip(self.end.value).is_some_and(|(v, end)| v >= end);
            if self.ended || delta <= 0 {
                if audio {
                    self.carry = skip[0].saturating_sub(count);
                }
                return Ok(false);
            }
            if self.cut && matches!(self.end.axis, Axis::Pts | Axis::Dts) {
                tail = span.saturating_sub(delta).max(0);
            }
        }
        if audio {
            trimming |= tail > 0;
            skip[1] = skip[1].max(samples(tail)?);
            self.carry = 0;
            if trimming && count != 0 && skip[0] >= count.saturating_sub(skip[1]) {
                return Ok(false);
            }
        } else if head > 0 || tail > 0 {
            if head >= span - tail {
                return Ok(false);
            }
            for t in [&mut p.pts, &mut p.dts].into_iter().flatten() {
                *t = t.checked_add(head).ok_or("trim 时间戳溢出")?;
            }
            p.duration = span - head - tail;
        }
        self.index[1] = idx[1] + 1;
        Ok(true)
    }
}

struct SetTs {
    expr: [Option<Formula>; 4],
    n: u64,
    first: [Option<i64>; 2],
}
impl SetTs {
    fn new(opts: &str) -> Result<Self> {
        let mut expr = std::array::from_fn(|_| None);
        for (i, part) in opts.split(':').enumerate() {
            let (k, v) = part
                .split_once('=')
                .unwrap_or((if i == 0 { "ts" } else { "" }, part));
            let j = match k {
                "ts" => 0,
                "pts" => 1,
                "dts" => 2,
                "duration" => 3,
                _ => return Err("不支持的 setts 参数".into()),
            };
            expr[j] = Some(
                Formula::compile(
                    &v.replace("\\,", ","),
                    &[
                        "N", "TS", "PTS", "DTS", "DURATION", "STARTPTS", "STARTDTS", "TB",
                        "TB_OUT", "NOPTS",
                    ],
                )
                .map_err(|_| "setts 表达式错误")?,
            );
        }
        Ok(Self {
            expr,
            n: 0,
            first: [None, None],
        })
    }
    fn apply(&mut self, p: &mut Packet) -> Result<()> {
        let pts = p.pts.unwrap_or(i64::MIN);
        let dts = p.dts.unwrap_or(i64::MIN);
        self.first[0] = self.first[0].or(p.pts);
        self.first[1] = self.first[1].or(p.dts);
        let [first, decode] = self.first.map(|v| v.unwrap_or(i64::MIN));
        let tb = p.time_base.as_f64();
        let mut values = [
            self.n as f64,
            0.,
            pts as f64,
            dts as f64,
            p.duration as f64,
            first as f64,
            decode as f64,
            tb,
            tb,
            i64::MIN as f64,
        ];
        self.n += 1;
        // 通用 ts 表达式按 DTS 只求值一次。分别指定 pts、dts 时 TS 指该字段。
        let mut eval = |i: usize, ts: i64, default: i64| -> Result<i64> {
            let Some(f) = self.expr[i].as_mut() else {
                return Ok(default);
            };
            values[1] = ts as f64;
            let v = f.evaluate(&values).map_err(|_| "setts 计算失败")?;
            if v < i64::MIN as f64 || v >= -(i64::MIN as f64) {
                return Err("setts 时间戳溢出".into());
            }
            Ok(v.round_ties_even() as i64)
        };
        let both = eval(0, dts, dts)?;
        p.duration = eval(3, dts, p.duration)?;
        let pts = eval(1, pts, both)?;
        let dts = eval(2, dts, both)?;
        p.pts = (pts != i64::MIN).then_some(pts);
        p.dts = (dts != i64::MIN).then_some(dts);
        Ok(())
    }
}
enum Step {
    Trim(Trim),
    Set(Box<SetTs>),
}
pub(super) struct Chain {
    opus_passthrough: bool,
    steps: Vec<Step>,
    rate: u32,
    checksum: bool,
    priming: u32,
    padding: Option<(i64, u32)>,
    held: Option<Box<Preroll>>,
}
pub(crate) fn handles(spec: &str) -> bool {
    spec == "trim" || spec.starts_with("trim=") || spec.starts_with("setts=")
}
impl Chain {
    pub(super) fn new(
        job: &Job,
        s: &Stream,
        copy: bool,
        fmt: &str,
        gapless: Option<(u32, u32, u64)>,
    ) -> Result<Option<Self>> {
        let spec = match s.media_type {
            MediaType::Audio => job.audio_bsf.as_deref(),
            MediaType::Video => job.video_bsf.as_deref(),
            _ => return Ok(None),
        }
        .or(job.generic_bsf.as_deref());
        let Some(spec) = spec.filter(|v| handles(v)) else {
            return Ok(None);
        };
        if !copy || spec.len() > 8192 {
            return Err("时间戳位流滤镜只支持流复制和有限长度表达式".into());
        }
        let mut steps = Vec::new();
        let mut begin = 0;
        for end in spec
            .match_indices(',')
            .filter(|(i, _)| !spec[..*i].ends_with('\\'))
            .map(|p| p.0)
            .chain([spec.len()])
        {
            let part = &spec[begin..end];
            begin = end + 1;
            if steps.len() >= 32 {
                return Err("位流滤镜过多".into());
            }
            steps.push(if let Some(opts) = part.strip_prefix("setts=") {
                Step::Set(Box::new(SetTs::new(opts)?))
            } else if part == "trim" || part.starts_with("trim=") {
                Step::Trim(Trim::new(
                    part.strip_prefix("trim=").unwrap_or(""),
                    s.time_base,
                )?)
            } else {
                return Err("不支持的位流滤镜链".into());
            });
        }
        let rate = if s.media_type == MediaType::Audio {
            if s.sample_rate == 0 || s.time_base.num <= 0 || s.time_base.den <= 0 {
                return Err("音频裁剪缺少采样率".into());
            }
            s.sample_rate
        } else {
            0
        };
        let mut priming = 0;
        let mut padding = None;
        if let Some((delay, tail, valid)) = gapless {
            priming = delay;
            if tail > 0
                && valid > 0
                && let Some(sample) = valid
                    .checked_add(u64::from(delay))
                    .and_then(|v| i64::try_from(v).ok())
            {
                padding = Some((sample, tail));
            }
        } else if s.codec_id == rff_core::CodecId::Opus
            && s.extradata.starts_with(b"OpusHead")
            && s.extradata.len() >= 12
        {
            priming = u32::from(u16::from_le_bytes([s.extradata[10], s.extradata[11]]));
        }
        let mut held = None;
        for (i, step) in steps.iter().enumerate() {
            if let Step::Trim(t) = step
                && let Some(limit) = t.preroll
                && s.media_type == MediaType::Video
            {
                if i + 1 != steps.len() || fmt != "framecrc" {
                    return Err("视频预卷需要可传递丢弃标志的输出和末级 trim".into());
                }
                held = Some(Box::new(Preroll {
                    limit,
                    ..Preroll::default()
                }));
            }
        }
        Ok(Some(Self {
            // 原有 pre-skip 已在 OpusHead 中，纯 setts 不应再次把它写成包内裁剪。
            opus_passthrough: s.codec_id == rff_core::CodecId::Opus
                && matches!(fmt, "mp4" | "mov" | "ogg" | "matroska" | "webm")
                && steps.iter().all(|step| matches!(step, Step::Set(_))),
            held,
            padding,
            priming,
            steps,
            rate,
            checksum: fmt == "framecrc",
        }))
    }
    pub(super) fn apply(&mut self, p: &mut Packet) -> Result<bool> {
        let mut skip = [std::mem::take(&mut self.priming), p.discard_padding];
        // setts 可将包后的时间空隙也写进 duration，实际可裁剪的音频仍只占解码样本的跨度。
        let span = p.duration.max(0);
        if let (Some((end, tail)), Some(pts)) = (self.padding, p.pts) {
            let sample = |v| {
                crate::av_rescale(
                    v,
                    i64::from(p.time_base.num) * i64::from(self.rate),
                    i64::from(p.time_base.den),
                )
            };
            let used = sample(pts.saturating_add(span)).saturating_sub(end);
            if used > 0 && sample(pts) < end {
                skip[1] = skip[1].max(used.min(i64::from(tail)) as u32);
            }
        }
        for step in &mut self.steps {
            match step {
                Step::Trim(t) => {
                    let keep = t.apply(p, self.rate, span, &mut skip)?;
                    if t.preroll.is_some()
                        && let Some(pr) = &mut self.held
                    {
                        if p.flags.keyframe {
                            pr.reset();
                        }
                        if t.before_start {
                            pr.hold(p)?;
                        }
                    }
                    if !keep {
                        return Ok(false);
                    }
                }
                Step::Set(f) => f.apply(p)?,
            }
        }
        // 复制音频时没有图像重排，按 DTS 复原输出 PTS。缺失的时长沿用原始解码跨度。
        if self.rate != 0 {
            p.pts = p.dts.or(p.pts);
            p.dts = p.dts.or(p.pts);
            if p.duration <= 0 {
                p.duration = span;
            }
        }
        if skip != [0, 0] && !self.opus_passthrough {
            if !self.checksum {
                return Err("该输出暂不支持压缩音频包内样本裁剪".into());
            }
            // 只在送入校验封装器前生成内部附加数据，不能让私有标识进入实际文件。
            set_skip(p, skip);
        }
        Ok(true)
    }
}
impl Chain {
    pub(super) fn ended(&self) -> bool {
        self.steps
            .iter()
            .any(|step| matches!(step,Step::Trim(t) if t.ended))
    }
    pub(super) fn take_preroll(&mut self) -> Vec<Packet> {
        if let Some(pr) = &mut self.held {
            pr.bytes = 0;
            std::mem::take(&mut pr.packets)
        } else {
            Vec::new()
        }
    }
}
pub(crate) const SKIP: u64 = u64::MAX;

pub(crate) fn set_skip(p: &mut Packet, skip: [u32; 2]) {
    let mut data = vec![0; 10];
    data[..4].copy_from_slice(&skip[0].to_le_bytes());
    data[4..8].copy_from_slice(&skip[1].to_le_bytes());
    // 解复用可能已有 Skip Samples，按位流滤镜计算的最终裁剪值原位更新。
    if let Some(entry) = p.additions.iter_mut().find(|entry| entry.id == SKIP) {
        entry.data = data;
    } else {
        p.additions
            .push(rff_core::BlockAdditional { id: SKIP, data });
    }
}
pub(super) const DISCARD: u64 = u64::MAX - 1;

#[derive(Default)]
struct Preroll {
    limit: usize,
    bytes: usize,
    full: bool,
    packets: Vec<Packet>,
}
impl Preroll {
    fn reset(&mut self) {
        self.bytes = 0;
        self.packets.clear();
        self.full = false;
    }
    fn hold(&mut self, p: &mut Packet) -> Result<()> {
        if self.full {
            return Ok(());
        }
        let cost = p.data.capacity()
            + std::mem::size_of::<Packet>() * 2
            + p.additions
                .iter()
                .map(|a| a.data.capacity() + std::mem::size_of::<rff_core::BlockAdditional>())
                .sum::<usize>();
        if self.packets.len() >= self.limit
            || self.bytes.saturating_add(cost) > crate::limits::memory_bytes() / 16
        {
            // 不能从组中间开始解码。溢出时舍弃整个预卷组，下一关键帧再恢复。
            self.reset();
            self.full = true;
            return Ok(());
        }
        self.packets.try_reserve(1)?;
        self.bytes += cost;
        p.additions.push(rff_core::BlockAdditional {
            id: DISCARD,
            data: Vec::new(),
        });
        self.packets.push(std::mem::take(p));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn packet(pts: i64, dts: i64) -> Packet {
        let mut p = Packet::from_data(0, vec![1, 2, 3]);
        p.pts = Some(pts);
        p.dts = Some(dts);
        p.duration = 60;
        p.time_base = Rational::new(1, 600);
        p
    }

    #[test]
    fn video_range_and_relative_bound() {
        let mut p = packet(240, 30);
        let mut f = Trim::new(
            "start=50:start_type=msec_pt:start_rel=1:end=20:end_type=dur_ts",
            p.time_base,
        )
        .unwrap();
        assert!(f.apply(&mut p, 0, 0, &mut [0; 2]).unwrap());
        assert_eq!((p.pts, p.dts, p.duration), (Some(270), Some(60), 20));
        assert_eq!(p.data, [1, 2, 3]);
        assert!(Trim::new("", p.time_base).is_err());
        assert!(Trim::new("end=-1:end_type=dur_ts", p.time_base).is_err());
    }

    #[test]
    fn audio_intersection_and_start_skip() {
        let mut p = packet(0, 0);
        let mut f = Trim::new("start=15:end=45", p.time_base).unwrap();
        let mut skip = [1210, 0];
        assert!(f.apply(&mut p, 48000, 60, &mut skip).unwrap());
        assert_eq!(skip, [1210, 1200]);
        assert_eq!(p.duration, 60);
        let mut g = Trim::new("end=12", p.time_base).unwrap();
        assert!(!g.apply(&mut p, 48000, 60, &mut skip).unwrap());
    }

    #[test]
    fn reordered_pts_does_not_finish_early() {
        let mut f = Trim::new("end=140", Rational::new(1, 600)).unwrap();
        assert!(!f.apply(&mut packet(180, 0), 0, 0, &mut [0; 2]).unwrap());
        assert!(!f.ended);
        assert!(f.apply(&mut packet(60, 60), 0, 0, &mut [0; 2]).unwrap());
        assert!(!f.apply(&mut packet(180, 180), 0, 0, &mut [0; 2]).unwrap());
        assert!(f.ended);
        let mut p = packet(120, 60);
        SetTs::new("ts=TS+5:duration=TS+1")
            .unwrap()
            .apply(&mut p)
            .unwrap();
        assert_eq!((p.pts, p.dts, p.duration), (Some(65), Some(65), 61));
    }
}

//! atrim 的时间边界使用采样点计数，显示时间戳仍使用连线的时基。
//! 先将各个约束换算到同一单位，避免每帧分别换算秒数产生累积误差。
use super::*;
use crate::eval::Formula;

pub(super) fn rescale(pts: i64, src: Ratio, dst: Ratio) -> i64 {
    if pts == i64::MIN {
        return pts;
    }
    crate::av_rescale(
        pts,
        i64::from(src.num) * i64::from(dst.den),
        i64::from(src.den) * i64::from(dst.num),
    )
}

#[derive(Default)]
pub(super) struct Trim {
    start_sample: Option<i64>,
    end_sample: Option<i64>,
    start_pts: Option<i64>,
    end_pts: Option<i64>,
    duration: i64,
    first: Option<i64>,
    next: i64,
    consumed: i64,
}

pub(super) enum Decision {
    Drop,
    End,
    Keep,
}

impl Trim {
    // 仅提供起点或显式 duration=0 时，裁剪不会终止无限输入。
    pub(super) fn has_end(&self) -> bool {
        self.end_sample.is_some() || self.end_pts.is_some() || self.duration > 0
    }

    pub(super) fn parse(args: &str, rate: i32) -> Fallible<Self> {
        let mut trim = Self::default();
        let mut start = None;
        let mut end = None;
        options("atrim", args, |key, value| {
            let samples = || value.parse::<i64>().map_err(|_| EINVAL);
            let clock = || {
                crate::eval::duration(value)
                    .map(|t| crate::av_rescale(t, i64::from(rate), 1_000_000))
            };
            match key {
                "start" | "starti" => start = Some(clock()?),
                "end" | "endi" => end = Some(clock()?),
                "duration" | "durationi" => {
                    trim.duration = clock()?;
                    if trim.duration < 0 {
                        return Err(EINVAL);
                    }
                }
                "start_pts" => trim.start_pts = Some(samples()?),
                "end_pts" => trim.end_pts = Some(samples()?),
                "start_sample" => {
                    let n = samples()?;
                    if n < -1 {
                        return Err(EINVAL);
                    }
                    trim.start_sample = (n >= 0).then_some(n);
                }
                "end_sample" => {
                    let n = samples()?;
                    if n < 0 {
                        return Err(EINVAL);
                    }
                    trim.end_sample = (n != i64::MAX).then_some(n);
                }
                _ => return Err(EINVAL),
            }
            Ok(())
        })?;
        trim.start_pts = trim.start_pts.into_iter().chain(start).min();
        trim.end_pts = trim.end_pts.into_iter().chain(end).max();
        Ok(trim)
    }

    pub(super) unsafe fn apply(&mut self, frame: &mut AvFrame, p: Params) -> Fallible<Decision> {
        let count = i64::from(frame.nb_samples);
        let offset = self.consumed;
        let pts = if frame.pts == i64::MIN {
            self.next
        } else {
            rescale(
                frame.pts,
                p.tb,
                Ratio {
                    num: 1,
                    den: p.sample_rate,
                },
            )
        };
        self.next = pts.saturating_add(count);
        self.consumed = offset.saturating_add(count);
        // 同时设置多个开始或结束条件时，原版会尽量保留可通过任意条件的样本。
        let start = [
            self.start_sample.map(|s| s.saturating_sub(offset)),
            self.start_pts.map(|s| s.saturating_sub(pts)),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(0);
        if start >= count {
            return Ok(Decision::Drop);
        }
        let first = *self.first.get_or_insert(pts.saturating_add(start));
        let end = [
            self.end_sample.map(|s| s.saturating_sub(offset)),
            self.end_pts.map(|s| s.saturating_sub(pts)),
            (self.duration > 0).then(|| first.saturating_add(self.duration).saturating_sub(pts)),
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(count);
        if end <= 0 {
            return Ok(Decision::End);
        }
        let start = start.max(0) as i32;
        let keep = (end.min(count) as i32) - start;
        if keep <= 0 {
            return Ok(Decision::Drop);
        }
        if start > 0 {
            let planar = av_sample_fmt_is_planar(frame.format) != 0;
            let channels = frame.ch_layout.nb_channels as usize;
            let step =
                av_get_bytes_per_sample(frame.format) as usize * if planar { 1 } else { channels };
            for &plane in &frame.data[..if planar { channels } else { 1 }] {
                // SAFETY: 图独占该帧，各平面已按输入长度分配。区间可重叠，使用 memmove 语义。
                unsafe {
                    ptr::copy(
                        plane.add(start as usize * step),
                        plane,
                        keep as usize * step,
                    )
                };
            }
            if frame.pts != i64::MIN {
                frame.pts = frame.pts.saturating_add(ticks(p, start));
            }
        }
        frame.nb_samples = keep;
        Ok(Decision::Keep)
    }
}

fn expression<'a>(args: &'a str, default: &'a str) -> &'a str {
    if args.is_empty() {
        default
    } else {
        args.strip_prefix("expr=")
            .unwrap_or(args)
            .trim_matches('\'')
    }
}
pub(super) fn timebase(args: &str, p: Params) -> Fallible<Ratio> {
    let expr = expression(args.strip_prefix("tb=").unwrap_or(args), "intb");
    let mut formula = Formula::compile(&expr.replace("\\,", ","), &["AVTB", "intb", "sr"])?;
    let n = formula.evaluate(&[
        1e-6,
        p.tb.num as f64 / p.tb.den as f64,
        p.sample_rate as f64,
    ])?;
    let q = crate::utility::av_d2q(n, i32::MAX);
    if q.num <= 0 || q.den <= 0 {
        return Err(EINVAL);
    }
    Ok(Ratio {
        num: q.num,
        den: q.den,
    })
}

pub(super) struct Timestamps {
    expr: Formula,
    count: i64,
    first: f64,
    prev_in: f64,
    prev_out: f64,
}
impl Timestamps {
    pub(super) fn parse(args: &str) -> Fallible<Self> {
        let expr = Formula::compile(
            &expression(args, "PTS").replace("\\,", ","),
            &[
                "PTS",
                "TB",
                "T",
                "STARTPTS",
                "STARTT",
                "N",
                "S",
                "NB_SAMPLES",
                "NB_CONSUMED_SAMPLES",
                "SR",
                "SAMPLE_RATE",
                "PREV_INPTS",
                "PREV_INT",
                "PREV_OUTPTS",
                "PREV_OUTT",
                "T_CHANGE",
            ],
        )?;
        Ok(Self {
            expr,
            count: 0,
            first: f64::NAN,
            prev_in: f64::NAN,
            prev_out: f64::NAN,
        })
    }
    pub(super) fn apply(&mut self, frame: &mut AvFrame, p: Params) {
        let tb = p.tb.num as f64 / p.tb.den as f64;
        let n = self.count as f64;
        let samples = frame.nb_samples as f64;
        let rate = frame.sample_rate as f64;
        let pts = if frame.pts == i64::MIN {
            f64::NAN
        } else {
            frame.pts as f64
        };
        if self.first.is_nan() {
            self.first = pts
        }
        let vars = [
            pts,
            tb,
            pts * tb,
            self.first,
            self.first * tb,
            n,
            samples,
            samples,
            n,
            rate,
            rate,
            self.prev_in,
            self.prev_in * tb,
            self.prev_out,
            self.prev_out * tb,
            self.first * tb,
        ];
        // N 为当前帧以前已经通过的采样点数。缺失时间戳传播为 NAN，输出对应 AV_NOPTS_VALUE。
        let value = self.expr.evaluate(&vars).ok();
        frame.pts = value.map_or(i64::MIN, |v| v as i64);
        self.prev_in = pts;
        self.prev_out = if frame.pts == i64::MIN {
            f64::NAN
        } else {
            frame.pts as f64
        };
        self.count = self.count.saturating_add(i64::from(frame.nb_samples));
    }
}

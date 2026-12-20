//! 音频滤镜时间参数统一换算为输入采样点，避免在帧边界重复取整。
use super::*;
use crate::eval::Formula;
use std::f64::consts::{FRAC_1_PI, FRAC_2_PI, PI};

fn samples(value: &str, rate: i32) -> Fallible<i64> {
    let us = crate::eval::duration(value)?;
    let n = crate::av_rescale(us, i64::from(rate), 1_000_000);
    (us >= 0 && n >= 0).then_some(n).ok_or(EINVAL)
}

pub(super) fn rate(args: &str) -> Fallible<i32> {
    let mut rate = 44100;
    options("asetrate", args, |key, value| {
        if !matches!(key, "sample_rate" | "r") {
            return Err(EINVAL);
        }
        rate = value.parse().map_err(|_| EINVAL)?;
        (1..=768000).contains(&rate).then_some(()).ok_or(EINVAL)
    })?;
    Ok(rate)
}

pub(super) struct Select {
    expr: Formula,
    vars: [f64; 16],
}
impl Select {
    pub(super) fn parse(args: &str) -> Fallible<Self> {
        let mut expr = "1".to_owned();
        options("aselect", args, |key, value| match key {
            "expr" | "e" => {
                expr = value.trim_matches('\'').replace("\\,", ",");
                Ok(())
            }
            "outputs" | "n" if value == "1" => Ok(()),
            _ => Err(EINVAL),
        })?;
        let expr = Formula::compile(
            &expr,
            &[
                "TB",
                "pts",
                "t",
                "start_pts",
                "start_t",
                "prev_pts",
                "prev_t",
                "prev_selected_pts",
                "prev_selected_t",
                "n",
                "selected_n",
                "samples_n",
                "consumed_samples_n",
                "sample_rate",
                "prev_selected_n",
                "key",
            ],
        )?;
        let mut vars = [f64::NAN; 16];
        vars[9..11].fill(0.);
        Ok(Self { expr, vars })
    }
    pub(super) fn keep(&mut self, frame: &AvFrame, p: Params) -> Fallible<bool> {
        let v = &mut self.vars;
        v[0] = p.tb.num as f64 / p.tb.den as f64;
        v[1] = if frame.pts == i64::MIN {
            f64::NAN
        } else {
            frame.pts as f64
        };
        v[2] = v[1] * v[0];
        if v[3].is_nan() {
            v[3] = v[1];
            v[4] = v[2];
        }
        v[11] = frame.nb_samples as f64;
        v[13] = p.sample_rate as f64;
        v[15] = f64::from(frame.flags & 2 != 0);
        let keep = self.expr.evaluate(v)? != 0.;
        v[5] = v[1];
        v[6] = v[2];
        v[9] += 1.;
        if keep {
            v[7] = v[1];
            v[8] = v[2];
            v[10] += 1.;
            v[12] += v[11];
            v[14] = v[9] - 1.;
        }
        Ok(keep)
    }
}

pub(super) struct Fade {
    out: bool,
    start: i64,
    length: i64,
    curve: &'static str,
    silence: f64,
    unity: f64,
}
const CURVES: &[&str] = &[
    "nofade", "tri", "qsin", "esin", "hsin", "log", "ipar", "qua", "cub", "squ", "cbr", "par",
    "exp", "iqsin", "ihsin", "dese", "desi", "losi", "sinc", "isinc", "quat", "quatr", "qsin2",
    "hsin2",
];
impl Fade {
    pub(super) fn parse(args: &str, rate: i32) -> Fallible<Self> {
        let mut f = Self {
            out: false,
            start: 0,
            length: 44100,
            curve: "tri",
            silence: 0.,
            unity: 1.,
        };
        let (mut start, mut duration) = (0, 0);
        options("afade", args, |key, value| {
            let gain = || {
                value
                    .parse::<f64>()
                    .ok()
                    .filter(|n| (0.0..=1.0).contains(n))
                    .ok_or(EINVAL)
            };
            match key {
                "type" | "t" => {
                    f.out = match value {
                        "in" | "0" => false,
                        "out" | "1" => true,
                        _ => return Err(EINVAL),
                    }
                }
                "start_sample" | "ss" => f.start = value.parse().map_err(|_| EINVAL)?,
                "nb_samples" | "ns" => f.length = value.parse().map_err(|_| EINVAL)?,
                "start_time" | "st" => start = samples(value, rate)?,
                "duration" | "d" => duration = samples(value, rate)?,
                "curve" | "c" => {
                    f.curve = CURVES
                        .iter()
                        .copied()
                        .find(|&s| s == value)
                        .or_else(|| {
                            value
                                .parse::<i32>()
                                .ok()?
                                .checked_add(1)
                                .and_then(|n| CURVES.get(n as usize).copied())
                        })
                        .ok_or(EINVAL)?
                }
                "silence" => f.silence = gain()?,
                "unity" => f.unity = gain()?,
                _ => return Err(EINVAL),
            }
            Ok(())
        })?;
        if f.start < 0 || f.length <= 0 {
            return Err(EINVAL);
        }
        if start > 0 {
            f.start = start
        }
        if duration > 0 {
            f.length = duration
        }
        f.start.checked_add(f.length).ok_or(EINVAL)?;
        Ok(f)
    }

    pub(super) fn gain(&self, x: f64) -> f64 {
        let cube = |x: f64| x * x * x;
        let y = match self.curve {
            "nofade" => 1.,
            "qsin" => (x * PI / 2.).sin(),
            "iqsin" => FRAC_2_PI * x.asin(),
            "esin" => 1. - (PI / 4. * (cube(2. * x - 1.) + 1.)).cos(),
            "hsin" => (1. - (x * PI).cos()) / 2.,
            "ihsin" => FRAC_1_PI * (1. - 2. * x).acos(),
            "log" => (1. + 0.2 * x.log10()).clamp(0., 1.),
            "ipar" => 1. - (1. - x) * (1. - x),
            "qua" => x * x,
            "cub" => cube(x),
            "squ" => x.sqrt(),
            "cbr" => x.cbrt(),
            "par" => 1. - (1. - x).sqrt(),
            "exp" => (-11.512925464970227 * (1. - x)).exp(),
            "dese" => {
                if x <= 0.5 {
                    (2. * x).cbrt() / 2.
                } else {
                    1. - (2. * (1. - x)).cbrt() / 2.
                }
            }
            "desi" => {
                if x <= 0.5 {
                    cube(2. * x) / 2.
                } else {
                    1. - cube(2. * (1. - x)) / 2.
                }
            }
            "losi" => {
                let a = 1. / (1. - 0.787) - 1.;
                let logistic = |t: f64| 1. / (1. + t.exp());
                let b = logistic(a);
                (logistic(-(x - 0.5) * a * 2.) - b) / (logistic(-a) - b)
            }
            "sinc" if x < 1. => {
                let t = PI * (1. - x);
                t.sin() / t
            }
            "isinc" if x > 0. => {
                let t = PI * x;
                1. - t.sin() / t
            }
            "quat" => x * x * x * x,
            "quatr" => x.powf(0.25),
            "qsin2" => (x * PI / 2.).sin().powi(2),
            "hsin2" => ((1. - (x * PI).cos()) / 2.).powi(2),
            _ => x,
        };
        self.silence + (self.unity - self.silence) * y
    }

    pub(super) unsafe fn apply(&self, frame: &mut AvFrame, p: Params) -> Fallible<()> {
        let cur = time::rescale(
            frame.pts,
            p.tb,
            Ratio {
                num: 1,
                den: p.sample_rate,
            },
        );
        let end = self.start + self.length;
        let before = cur.saturating_add(i64::from(frame.nb_samples)) < self.start;
        let after = end < cur;
        let fixed = if before || after {
            Some(if before == self.out {
                self.unity
            } else {
                self.silence
            })
        } else {
            None
        };
        if fixed == Some(1.) {
            return Ok(());
        }
        let planar = av_sample_fmt_is_planar(frame.format) != 0;
        let channels = frame.ch_layout.nb_channels as usize;
        let stride = if planar { 1 } else { channels };
        let planes = if planar { channels } else { 1 };
        let count = frame.nb_samples as usize;
        // SAFETY: 当前帧由计划独占，分配时已核对采样格式、平面数量及每个平面的样本容量。
        unsafe {
            for &data in &frame.data[..planes] {
                macro_rules! scale {
                    ($ty:ty) => {
                        for (i, chunk) in
                            std::slice::from_raw_parts_mut(data.cast::<$ty>(), count * stride)
                                .chunks_exact_mut(stride)
                                .enumerate()
                        {
                            let gain = fixed.unwrap_or_else(|| {
                                let pos = cur.saturating_add(i as i64);
                                let n = if self.out {
                                    end.saturating_sub(pos)
                                } else {
                                    pos.saturating_sub(self.start)
                                };
                                self.gain((n as f64 / self.length as f64).clamp(0., 1.))
                            });
                            for v in chunk {
                                *v = (*v as f64 * gain) as $ty;
                            }
                        }
                    };
                }
                match av_get_packed_sample_fmt(frame.format) {
                    1 => scale!(i16),
                    2 => scale!(i32),
                    3 => scale!(f32),
                    4 => scale!(f64),
                    _ => return Err(EINVAL),
                }
            }
        }
        Ok(())
    }
}

pub(super) struct Pad {
    packet: i32,
    left: i64,
    whole: bool,
    next: i64,
}
impl Pad {
    pub(super) fn lead(count: i32) -> Self {
        Self {
            next: 0,
            ..Self::tail(i64::from(count))
        }
    }
    pub(super) fn tail(left: i64) -> Self {
        Self {
            packet: 2048,
            left,
            whole: false,
            next: i64::MIN,
        }
    }

    pub(super) fn parse(args: &str, rate: i32) -> Fallible<Self> {
        let mut packet = 4096;
        let (mut add, mut total, mut pad_dur, mut whole_dur) = (-1, -1, -1, -1);
        options("apad", args, |key, value| {
            let len = || value.parse::<i64>().ok().filter(|&n| n >= -1).ok_or(EINVAL);
            match key {
                "packet_size" => packet = value.parse().map_err(|_| EINVAL)?,
                "pad_len" => add = len()?,
                "whole_len" => total = len()?,
                "pad_dur" => pad_dur = samples(value, rate)?,
                "whole_dur" => whole_dur = samples(value, rate)?,
                _ => return Err(EINVAL),
            }
            Ok(())
        })?;
        if pad_dur >= 0 {
            add = pad_dur
        }
        if whole_dur >= 0 {
            total = whole_dur
        }
        // 批量输出只接受有限的补齐量，防止 EOF 时生成无界静音。
        if packet <= 0 || (total >= 0) == (add >= 0) {
            return Err(EINVAL);
        }
        Ok(Self {
            packet,
            left: total.max(add),
            whole: total >= 0,
            next: i64::MIN,
        })
    }
    pub(super) fn observe(&mut self, f: &AvFrame, p: Params) {
        if self.whole {
            self.left = (self.left - i64::from(f.nb_samples)).max(0)
        }
        if f.pts != i64::MIN {
            self.next = f.pts.saturating_add(ticks(p, f.nb_samples))
        }
    }
    pub(super) fn count(&self) -> i32 {
        self.left.min(i64::from(self.packet)) as i32
    }
    pub(super) fn check_tail(&self, p: Params) -> Fallible<()> {
        // 下游可能直接丢弃静音，导致单次读取循环生成所有尾帧。
        // 即使没有任何帧入队，也要在开始前检查总样本数和分包开销。
        let n = usize::try_from(self.left).map_err(|_| ENOMEM)?;
        let packets = n.div_ceil(self.packet as usize);
        let stride = p.ch_layout.nb_channels as usize * av_get_bytes_per_sample(p.format) as usize;
        let size = n
            .saturating_mul(stride)
            .saturating_add(packets.saturating_mul(128));
        if size > crate::limits::memory_bytes() / 4 {
            return Err(ENOMEM);
        }
        Ok(())
    }
    pub(super) unsafe fn fill(&mut self, f: &mut AvFrame, p: Params) -> Fallible<()> {
        // SAFETY: 输出帧按本次静音块实际样本数分配，完整覆盖所有声道。
        unsafe {
            checked(av_samples_set_silence(
                f.extended_data,
                0,
                f.nb_samples,
                f.ch_layout.nb_channels,
                f.format,
            ))?
        }
        f.pts = self.next;
        if self.next != i64::MIN {
            self.next = self.next.saturating_add(ticks(p, f.nb_samples))
        }
        self.left -= i64::from(f.nb_samples);
        Ok(())
    }
}

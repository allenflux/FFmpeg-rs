// SPDX-License-Identifier: LGPL-2.1-or-later
//! 固定帧率信号源的时间轴。按 vf_fps.c 的时间基、起点和 EOF 规则选帧，
//! 利用输入时间戳的单调性反查帧号，无须为整个片段建表或生成将被丢弃的帧。
use super::*;
use crate::{AVRational, av_rescale_q_rnd, options::frame_rate};
type Rate = (i32, i32);
const MICROS: AVRational = AVRational {
    num: 1,
    den: 1_000_000,
};
fn base((den, num): Rate) -> AVRational {
    AVRational { num, den }
}

pub(super) struct Cadence {
    pub source: Rate,
    pub rate: Rate,
    pub length: i64,
    pub first: i64,
    frames: i64,
    tb: AVRational,
    shift: i64,
    constant: bool,
    input_origin: i64,
    output_origin: i64,
    mode: i32,
}

impl Cadence {
    pub fn parse(
        source: Rate,
        duration: Option<f64>,
        job: &Job,
        filters: &mut std::iter::Peekable<std::str::Split<'_, char>>,
    ) -> Result<Self> {
        let mut tb = base(source);
        let mut shift = 0;
        let mut constant = false;
        let mut mode = 5;
        let mut start = None;
        let mut pass = false;
        let mut rate = None;
        // 只有紧随其后的 fps 才需要反查源帧号。独立的时间轴表达式由逐帧阶段求值。
        let mut ahead = filters.clone();
        if ahead.peek().is_some_and(|f| f.starts_with("settb=")) {
            ahead.next();
        }
        if ahead.peek().is_some_and(|f| f.starts_with("setpts=")) {
            ahead.next();
        }
        let resample = ahead
            .peek()
            .is_some_and(|f| *f == "fps" || f.starts_with("fps="));
        if resample && let Some(opts) = filters.peek().and_then(|f| f.strip_prefix("settb=")) {
            let s = opts.strip_prefix("expr=").unwrap_or(opts);
            let (a, b) = s.split_once('/').unwrap_or((s, "1"));
            tb = AVRational {
                num: a.parse()?,
                den: b.parse()?,
            };
            if tb.num <= 0 || tb.den <= 0 || tb.den as i64 > 1_000_000_000 * tb.num as i64 {
                return Err("测试信号的时间基超出范围".into());
            }
            filters.next();
        }
        if resample && let Some(opts) = filters.peek().and_then(|f| f.strip_prefix("setpts=")) {
            let expr = opts.strip_suffix(":strip_fps=1").unwrap_or(opts);
            match expr {
                "PTS" | "PTS-STARTPTS" => (),
                "0" => constant = true,
                _ => {
                    shift = i64::from(
                        expr.strip_prefix("PTS")
                            .ok_or("不支持的时间戳表达式")?
                            .parse::<i32>()?,
                    )
                }
            }
            filters.next();
        }
        if let Some(opts) = filters.peek().and_then(|f| {
            if *f == "fps" {
                Some("25")
            } else {
                f.strip_prefix("fps=")
            }
        }) {
            for (idx, field) in opts.split(':').enumerate() {
                let (key, v) = field.split_once('=').unwrap_or(("", field));
                match (key, idx) {
                    ("fps", _) | ("", 0) => {
                        rate = Some(if v == "source_fps" {
                            source
                        } else {
                            frame_rate(v)?
                        })
                    }
                    ("round", _) => {
                        mode = match v {
                            "zero" => 0,
                            "inf" => 1,
                            "down" => 2,
                            "up" => 3,
                            "near" => 5,
                            _ => return Err("无效的 fps 舍入模式".into()),
                        }
                    }
                    ("start_time", _) => {
                        let t = v.parse::<f64>()?;
                        if !t.is_finite() || t.abs() > i32::MAX as f64 {
                            return Err("无效的 fps 起点".into());
                        }
                        start = Some((t * 1e6) as i64);
                    }
                    ("eof_action", _) => {
                        pass = match v {
                            "pass" => true,
                            "round" => false,
                            _ => return Err("无效的 fps 尾帧选项".into()),
                        }
                    }
                    _ => return Err("不支持的 fps 参数".into()),
                }
            }
            rate = Some(rate.unwrap_or((25, 1)));
            filters.next();
        }
        if rate.is_none() && (shift != 0 || constant || tb.num != source.1 || tb.den != source.0) {
            return Err("测试信号调整时间基或时间戳后需要 fps".into());
        }
        let rate = rate.unwrap_or(source);
        let duration = duration.or(job.end).or_else(|| {
            job.max_frames
                .map(|n| job.start + (n as f64 + 1.) * rate.1 as f64 / rate.0 as f64)
        });
        let seconds = duration.ok_or("测试信号源需要指定时长或帧数")?;
        let frames = (seconds * source.0 as f64 / source.1 as f64).ceil() as i64;
        if frames > i32::MAX as i64 {
            return Err("测试信号时长过大".into());
        }
        let input_origin = av_rescale_q_rnd(start.unwrap_or(0), MICROS, tb, mode);
        let output_origin = av_rescale_q_rnd(start.unwrap_or(0), MICROS, base(rate), mode);
        let mut c = Self {
            source,
            rate,
            length: 0,
            first: output_origin,
            frames,
            tb,
            shift,
            constant,
            input_origin,
            output_origin,
            mode,
        };
        if frames > 0 {
            if start.is_none() {
                c.first = c.map(0)?;
            }
            let eof = c.input(frames)?;
            let end = av_rescale_q_rnd(eof, tb, base(rate), if pass { 3 } else { mode });
            let last = c.input(frames - 1)?;
            let trimmed = start.is_some() && last < input_origin && eof <= input_origin;
            c.length = end.checked_sub(c.first).ok_or("测试信号帧数溢出")?.max(0);
            // 极短输入可能在舍入后恰好结束于首个输出刻度。起点之前已结束的帧不能补回。
            if !trimmed && c.first == end && c.map(frames - 1)? == c.first {
                c.length = 1;
            }
            if end == i64::MIN || c.length > i32::MAX as i64 {
                return Err("测试信号输出时间戳超出范围".into());
            }
        }
        Ok(c)
    }
    fn input(&self, index: i64) -> Result<i64> {
        if self.constant {
            return Ok(0);
        }
        let t = av_rescale_q_rnd(index, base(self.source), self.tb, 5);
        if t == i64::MIN {
            return Err("输入时间戳超出范围".into());
        }
        t.checked_add(self.shift)
            .ok_or_else(|| "输入时间戳溢出".into())
    }
    fn map(&self, index: i64) -> Result<i64> {
        let pts = self
            .input(index)?
            .checked_sub(self.input_origin)
            .ok_or("输入时间戳溢出")?;
        let value = av_rescale_q_rnd(pts, self.tb, base(self.rate), self.mode);
        if value == i64::MIN {
            return Err("输出时间戳超出范围".into());
        }
        value
            .checked_add(self.output_origin)
            .ok_or_else(|| "输出时间戳溢出".into())
    }
    pub fn index(&self, pts: i64) -> Result<i64> {
        // 选择最后一个映射时间不晚于目标的帧。首帧之前的区间用首帧补齐。
        let (mut lo, mut hi) = (0, self.frames);
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if self.map(mid)? <= pts {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }
}

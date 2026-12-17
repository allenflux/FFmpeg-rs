// SPDX-License-Identifier: LGPL-2.1-or-later
//! aemphasis 与 agate 参考 FFmpeg af_aemphasis.c、af_agate.c 与 hermite.h。
//! Copyright (C) 2001-2010 Krzysztof Foltman, Markus Schmidt, Thor Harald Johansen, Damien Zammit and others
//! tremolo 参考 FFmpeg af_tremolo.c，Copyright (c) 2015 Kyle Swanson。
use super::*;
use std::f64::consts::TAU;

struct Biquad {
    a: [f64; 3],
    b: [f64; 2],
}

impl Biquad {
    fn step(&self, x: f64, history: &mut [f64; 2]) -> f64 {
        let [x1, x2] = *history;
        let w = x - x1 * self.b[0] - x2 * self.b[1];
        *history = [w, x1];
        w * self.a[0] + x1 * self.a[1] + x2 * self.a[2]
    }

    fn new(a: [f64; 3], b: [f64; 3]) -> Self {
        let factor = b[0].recip();
        Self {
            a: a.map(|n| n * factor),
            b: [b[1] * factor, b[2] * factor],
        }
    }

    fn lowpass(sr: f64) -> Self {
        let omega = TAU * (0.45 * sr).min(21000.) / sr;
        let alpha = omega.sin() / (2. * 0.707);
        let c = omega.cos();
        let inv = (1. + alpha).recip();
        let a = inv * (1. - c) * 0.5;
        Self {
            a: [a, a + a, a],
            b: [-2. * c * inv, (1. - alpha) * inv],
        }
    }

    fn shelf(sr: f64, us50: bool, production: bool) -> Self {
        let tau = if us50 { 0.000050 } else { 0.000075 };
        let f = (TAU * tau).recip();
        let nyq = sr * 0.5;
        let gain = (1. + nyq * nyq / (f * f)).sqrt();
        let cutoff = ((gain - 1.) * f * f).sqrt();
        let q = (sr / if us50 { 4750. } else { 3269. } + 19.5).powf(-0.25);
        let a = if production { gain } else { gain.recip() }.sqrt();
        let omega = cutoff * TAU / sr;
        let c = omega.cos();
        let tmp = 2. * a.sqrt() * (omega.sin() / (2. * q));
        let plus = a + 1.;
        let minus = a - 1.;
        Self::new(
            [
                a * (plus + minus * c + tmp),
                -2. * a * (minus + plus * c),
                a * (plus + minus * c - tmp),
            ],
            [
                plus - minus * c + tmp,
                2. * (minus - plus * c),
                plus - minus * c - tmp,
            ],
        )
    }

    fn curve(sr: f64, kind: usize, production: bool) -> Self {
        let time = |tau: f64| (TAU * tau).recip();
        let [i, j, k] = match kind {
            0 => [100., 500., 1590.],
            1 => [70., 500., 2500.],
            2 => [50., 353., 3180.],
            3 => [0.003180, 0.000318, 0.000075].map(time),
            4 => [0.000050, 0.000015, 0.0000001].map(time),
            _ => {
                let tau = if kind == 5 { 0.000050 } else { 0.000075 };
                [tau, tau / 20., tau / 50.].map(time)
            }
        }
        .map(|v| v * TAU);
        let t = 1. / sr;
        let a = [2. * t + j * t * t, 2. * j * t * t, -2. * t + j * t * t];
        let b = [
            4. + 2. * i * t + 2. * k * t + i * k * t * t,
            -8. + 2. * i * k * t * t,
            4. - 2. * i * t - 2. * k * t + i * k * t * t,
        ];
        let mut c = if production {
            Self::new(b, a)
        } else {
            Self::new(a, b)
        };
        // 与上游相同，用 1 kHz 处的频率响应归一化。
        let omega = 1000. * (TAU / sr);
        let (r, s) = (omega.cos(), -omega.sin());
        let magnitude =
            |[a, b, c]: [f64; 3]| (a + b * r + c * (r * r - s * s)).hypot(b * s + 2. * c * r * s);
        let gain = (magnitude(c.a) / magnitude([1., c.b[0], c.b[1]])).recip();
        c.a = c.a.map(|a| a * gain);
        c
    }
}

pub(in super::super) struct Emphasis {
    curve: Biquad,
    low: Option<Biquad>,
    history: [[[f64; 2]; 2]; 8],
    input: f64,
    output: f64,
}

impl Emphasis {
    pub(super) fn parse(args: &str, sr: f64) -> Fallible<Box<Self>> {
        let mut input = 1.;
        let mut output = 1.;
        let mut production = false;
        let mut kind = 4;
        options("aemphasis", args, |key, v| {
            match key {
                "level_in" => input = ranged(v, 0., 64.)?,
                "level_out" => output = ranged(v, 0., 64.)?,
                "mode" => {
                    production = match v {
                        "reproduction" | "0" => false,
                        "production" | "1" => true,
                        _ => return Err(EINVAL),
                    }
                }
                "type" => {
                    kind = [
                        "col", "emi", "bsi", "riaa", "cd", "50fm", "75fm", "50kf", "75kf",
                    ]
                    .iter()
                    .position(|s| *s == v)
                    .or_else(|| v.parse::<usize>().ok().filter(|x| *x < 9))
                    .ok_or(EINVAL)?
                }
                _ => return Err(EINVAL),
            }
            Ok(())
        })?;
        let (curve, low) = if kind >= 7 {
            (Biquad::shelf(sr, kind == 7, production), None)
        } else {
            (
                Biquad::curve(sr, kind, production),
                Some(Biquad::lowpass(sr)),
            )
        };
        Ok(Box::new(Self {
            input,
            output,
            curve,
            low,
            history: Default::default(),
        }))
    }

    pub(super) fn process(&mut self, channel: usize, data: &mut [f64]) {
        let [hist, lp] = &mut self.history[channel];
        for x in data {
            let mut v = *x * self.input;
            if let Some(low) = &self.low {
                v = low.step(v, lp);
            }
            *x = self.curve.step(v, hist) * self.output;
        }
    }
}

pub(in super::super) struct Tremolo {
    frequency: f64,
    rate: f64,
    offset: f64,
    period: usize,
    phase: usize,
}

impl Tremolo {
    pub(super) fn parse(args: &str, rate: f64) -> Fallible<Self> {
        let (mut frequency, mut depth) = (5., 0.5);
        options("tremolo", args, |key, v| {
            match key {
                "f" => frequency = ranged(v, 0.1, 20000.)?,
                "d" => depth = ranged(v, 0., 1.)?,
                _ => return Err(EINVAL),
            }
            Ok(())
        })?;
        Ok(Self {
            frequency,
            rate,
            offset: 1. - depth / 2.,
            period: (rate / frequency + 0.5).round_ties_even().max(1.) as usize,
            phase: 0,
        })
    }

    pub(super) fn process(&mut self, frame: &mut [f64]) {
        // 按原版取整的周期计算包络，不为超低频分配与周期成比例的查找表。
        let t = self.frequency * self.phase as f64 / self.rate;
        let factor = (TAU * ((t + 0.25) % 1.)).sin() * (1. - self.offset) + self.offset;
        self.phase = (self.phase + 1) % self.period;
        for x in frame {
            *x *= factor;
        }
    }
}

pub(in super::super) struct Gate {
    input: f64,
    up: bool,
    range: f64,
    threshold: f64,
    ratio: f64,
    attack: f64,
    release: f64,
    makeup: f64,
    start: f64,
    stop: f64,
    rms: bool,
    maximum: bool,
    slope: f64,
}

impl Gate {
    pub(super) fn parse(args: &str, rate: f64) -> Fallible<Self> {
        let mut s = Self {
            input: 1.,
            up: false,
            range: 0.06125,
            threshold: 0.125,
            ratio: 2.,
            attack: 20.,
            release: 250.,
            makeup: 1.,
            start: 0.,
            stop: 0.,
            rms: true,
            maximum: false,
            slope: 0.,
        };
        let mut knee = 2.828427125;
        options("agate", args, |key, v| {
            match key {
                "level_in" => s.input = ranged(v, 0.015625, 64.)?,
                "mode" => {
                    s.up = match v {
                        "downward" | "0" => false,
                        "upward" | "1" => true,
                        _ => return Err(EINVAL),
                    }
                }
                "range" => s.range = ranged(v, 0., 1.)?,
                "threshold" => s.threshold = ranged(v, 0., 1.)?,
                "ratio" => s.ratio = ranged(v, 1., 9000.)?,
                "attack" => s.attack = ranged(v, 0.01, 9000.)?,
                "release" => s.release = ranged(v, 0.01, 9000.)?,
                "makeup" => s.makeup = ranged(v, 1., 64.)?,
                "knee" => knee = ranged(v, 1., 8.)?,
                "detection" => {
                    s.rms = match v {
                        "peak" | "0" => false,
                        "rms" | "1" => true,
                        _ => return Err(EINVAL),
                    }
                }
                "link" => {
                    s.maximum = match v {
                        "average" | "0" => false,
                        "maximum" | "1" => true,
                        _ => return Err(EINVAL),
                    }
                }
                // 单输入 agate 复用 sidechaingate 的选项，检测信号取自原始输入。
                "level_sc" => {
                    ranged(v, 0.015625, 64.)?;
                }
                _ => return Err(EINVAL),
            }
            Ok(())
        })?;
        if s.rms {
            s.threshold *= s.threshold;
        }
        s.start = s.threshold / knee.sqrt();
        s.stop = s.threshold * knee.sqrt();
        s.threshold = s.threshold.ln();
        s.attack = (s.attack * rate / 4000.).recip().min(1.);
        s.release = (s.release * rate / 4000.).recip().min(1.);
        Ok(s)
    }

    fn gain(&self) -> f64 {
        let (from, to) = if self.up {
            (self.stop, self.start)
        } else {
            (self.start, self.stop)
        };
        if self.slope <= 0.
            || if self.up {
                self.slope <= to
            } else {
                self.slope >= to
            }
        {
            return 1.;
        }
        let x = self.slope.ln();
        let line = |x: f64| (x - self.threshold) * self.ratio + self.threshold;
        let value = if self.slope > self.start && self.slope < self.stop {
            // 过渡区用三次 Hermite 插值连续连接门限两侧的斜率。
            let a = from.ln();
            let b = to.ln();
            let width = b - a;
            let t = (x - a) / width;
            let u = t * t;
            let p = line(a);
            let m = self.ratio * width;
            let c2 = -3. * p - 2. * m + 3. * b - width;
            let c3 = 2. * p + m - 2. * b + width;
            c3 * (u * t) + c2 * u + m * t + p
        } else {
            line(x)
        };
        self.range.max((value - x).exp())
    }

    pub(super) fn process(&mut self, frame: &mut [f64]) {
        let levels = frame.iter().map(|x| (x * self.input).abs());
        let mut level = if self.maximum {
            levels.fold(0., f64::max)
        } else {
            levels.sum::<f64>() / frame.len() as f64
        };
        if self.rms {
            level *= level;
        }
        self.slope += (level - self.slope)
            * if level > self.slope {
                self.attack
            } else {
                self.release
            };
        let factor = self.input * self.gain() * self.makeup;
        for x in frame {
            *x *= factor;
        }
    }
}

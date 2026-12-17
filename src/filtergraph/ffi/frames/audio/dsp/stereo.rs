// SPDX-License-Identifier: LGPL-2.1-or-later
//! 参考 FFmpeg af_stereotools.c。
//! Copyright (C) 2001-2010 Krzysztof Foltman, Markus Schmidt, Thor Harald Johansen
use super::*;

pub(in super::super) struct Stereo {
    input: f64,
    output: f64,
    balance_in: [f64; 2],
    balance_out: [f64; 2],
    soft: Option<(f64, f64)>,
    signs: [f64; 2],
    mode: usize,
    side: f64,
    middle: f64,
    sbal: [f64; 2],
    mpan: [f64; 2],
    base: f64,
    phase: (f64, f64),
    delay: Vec<f64>,
    index: usize,
    delayed: usize,
}

fn balance(b: f64, mode: usize) -> [f64; 2] {
    let [l, r] = [1. - b.max(0.), 1. + b.min(0.)];
    match mode {
        1 => [1. + (l - r), 1. - (l - r)],
        2 if b < 0. => [r.max(0.5).recip(), r.max(0.5)],
        2 => [l.max(0.5), l.max(0.5).recip()],
        _ => [l, r],
    }
}

fn mode(v: &str, names: &[&str]) -> Fallible<usize> {
    names
        .iter()
        .position(|s| *s == v)
        .or_else(|| v.parse::<usize>().ok().filter(|&x| x < names.len()))
        .ok_or(EINVAL)
}

impl Stereo {
    pub(super) fn parse(args: &str, sr: f64) -> Fallible<Box<Self>> {
        let mut s = Self {
            input: 1.,
            output: 1.,
            balance_in: [1.; 2],
            balance_out: [1.; 2],
            soft: None,
            signs: [1.; 2],
            mode: 0,
            side: 1.,
            middle: 1.,
            sbal: [1.; 2],
            mpan: [1.; 2],
            base: 0.,
            phase: (0., 1.),
            delay: Vec::new(),
            index: 0,
            delayed: 0,
        };
        let mut bin = 0.;
        let mut bout = 0.;
        let mut imode = 0;
        let mut omode = 0;
        let mut soft = false;
        let mut shape: f64 = 1.;
        let mut mute = [false; 2];
        let mut phase = [false; 2];
        let mut delay: f64 = 0.;
        let modes = ["balance", "amplitude", "power"];
        options("stereotools", args, |k, v| {
            match k {
                "level_in" => s.input = ranged(v, 0.015625, 64.)?,
                "level_out" => s.output = ranged(v, 0.015625, 64.)?,
                "balance_in" => bin = ranged(v, -1., 1.)?,
                "balance_out" => bout = ranged(v, -1., 1.)?,
                "bmode_in" => imode = mode(v, &modes)?,
                "bmode_out" => omode = mode(v, &modes)?,
                "softclip" => soft = plan::boolean(v)?,
                "mutel" => mute[0] = plan::boolean(v)?,
                "muter" => mute[1] = plan::boolean(v)?,
                "phasel" => phase[0] = plan::boolean(v)?,
                "phaser" => phase[1] = plan::boolean(v)?,
                "mode" => {
                    s.mode = mode(
                        v,
                        &[
                            "lr>lr", "lr>ms", "ms>lr", "lr>ll", "lr>rr", "lr>l+r", "lr>rl",
                            "ms>ll", "ms>rr", "ms>rl", "lr>l-r",
                        ],
                    )?
                }
                "slev" => s.side = ranged(v, 0.015625, 64.)?,
                "mlev" => s.middle = ranged(v, 0.015625, 64.)?,
                "sbal" | "mpan" => {
                    let pan = 1. + ranged(v, -1., 1.)?;
                    let gains = [(2. - pan).min(1.), pan.min(1.)];
                    if k == "sbal" {
                        s.sbal = gains;
                    } else {
                        s.mpan = gains;
                    }
                }
                "base" => s.base = ranged(v, -1., 1.)?,
                "delay" => delay = ranged(v, -20., 20.)?,
                "sclevel" => shape = ranged(v, 1., 100.)?,
                "phase" => s.phase = (ranged(v, 0., 360.)? / 180. * std::f64::consts::PI).sin_cos(),
                _ => return Err(EINVAL),
            }
            Ok(())
        })?;
        if s.base < 0. {
            s.base *= 0.5;
        }
        if soft {
            s.soft = Some((shape, shape.atan().recip()));
        }
        s.balance_in = balance(bin, imode);
        s.balance_out = balance(bout, omode);
        s.signs = std::array::from_fn(|i| {
            if mute[i] {
                0.
            } else if phase[i] {
                -1.
            } else {
                1.
            }
        });
        s.delayed = usize::from(delay > 0.);
        // 上游用交错缓冲区中的偶数偏移。只保留实际延迟声道需要的历史样本。
        let n = (sr * (delay.abs() / 1000.)) as usize / 2;
        s.delay.try_reserve_exact(n).map_err(|_| ENOMEM)?;
        s.delay.resize(n, 0.);
        Ok(Box::new(s))
    }

    pub(super) fn process(&mut self, pair: &mut [f64; 2]) {
        let [l, r] = std::array::from_fn(|i| {
            let x = pair[i] * self.input * self.balance_in[i];
            self.soft
                .map_or(x, |(shape, scale)| scale * (x * shape).atan())
        });
        let mix = |mid: f64, side: f64| {
            [
                mid * self.middle * self.mpan[0] + side * self.side * self.sbal[0],
                mid * self.middle * self.mpan[1] - side * self.side * self.sbal[1],
            ]
        };
        let values = match self.mode {
            1 => {
                let (a, b) = (l * self.sbal[0], r * self.sbal[1]);
                [0.5 * (a + b) * self.middle, 0.5 * (a - b) * self.side]
            }
            2 => mix(l, r),
            3 => [l, l],
            4 => [r, r],
            5 => [(l + r) * 0.5; 2],
            6 => mix((r + l) * 0.5, (r - l) * 0.5),
            7 => [mix(l, r)[0]; 2],
            8 => [mix(l, r)[1]; 2],
            9 => {
                let [a, b] = mix(l, r);
                [b, a]
            }
            10 => [(l - r) * 0.5; 2],
            _ => mix((l + r) * 0.5, (l - r) * 0.5),
        };
        let mut signal = [values[0] * self.signs[0], values[1] * self.signs[1]];
        if !self.delay.is_empty() {
            std::mem::swap(&mut signal[self.delayed], &mut self.delay[self.index]);
            self.index = (self.index + 1) % self.delay.len();
        }
        let [l, r] = signal;
        let a = l + self.base * l - self.base * r;
        let b = r + self.base * r - self.base * l;
        let (sin, cos) = self.phase;
        *pair = [
            (a * cos - b * sin) * self.balance_out[0] * self.output,
            (a * sin + b * cos) * self.balance_out[1] * self.output,
        ];
    }
}

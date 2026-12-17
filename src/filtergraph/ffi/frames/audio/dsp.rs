// SPDX-License-Identifier: LGPL-2.1-or-later
//! 在连线格式协商阶段确定数据类型，滤镜运行期间跨帧保存各声道的独立历史。
use super::*;
mod analog;
mod stereo;

pub(super) enum Dsp {
    Crystal {
        intensity: f32,
        clip: bool,
        prev: Box<[f64; 32]>,
    },
    Stereo {
        mult: f32,
        clip: bool,
    },
    Shift {
        shift: f64,
        limiter: f64,
    },
    StereoTools(Box<stereo::Stereo>),
    Earwax(Box<History>),
    Emphasis(Box<analog::Emphasis>),
    Gate(analog::Gate),
    Tremolo(analog::Tremolo),
}
pub(super) fn format(kind: &str, input: i32) -> i32 {
    match kind {
        "crystalizer" => match input {
            3 | 4 | 8 | 9 => input,
            _ if av_sample_fmt_is_planar(input) != 0 => 8,
            _ => 3,
        },
        "extrastereo" => 3,
        "earwax" => 6,
        "dcshift" => 7,
        "aemphasis" => 9,
        "tremolo" | "agate" | "stereotools" => 4,
        "aecho" | "adelay" => match av_get_packed_sample_fmt(input) {
            0 if kind == "adelay" => 5,
            v @ 1..=4 => v + 5,
            _ => 8,
        },
        _ => input,
    }
}
fn ranged(value: &str, lo: f64, hi: f64) -> Fallible<f64> {
    value
        .parse()
        .ok()
        .filter(|x| (lo..=hi).contains(x))
        .ok_or(EINVAL)
}
impl Dsp {
    pub(super) fn parse(kind: &str, args: &str, rate: i32) -> Fallible<Self> {
        let sr = f64::from(rate);
        let mut effect = match kind {
            "crystalizer" => Self::Crystal {
                intensity: 2.,
                clip: true,
                prev: Box::new([0.; 32]),
            },
            "extrastereo" => Self::Stereo {
                mult: 2.5,
                clip: true,
            },
            "dcshift" => Self::Shift {
                shift: 0.,
                limiter: 0.,
            },
            "stereotools" => return stereo::Stereo::parse(args, sr).map(Self::StereoTools),
            "aemphasis" => return analog::Emphasis::parse(args, sr).map(Self::Emphasis),
            "agate" => return analog::Gate::parse(args, sr).map(Self::Gate),
            "tremolo" => return analog::Tremolo::parse(args, sr).map(Self::Tremolo),
            "earwax" if args.is_empty() => Self::Earwax(Box::default()),
            _ => return Err(EINVAL),
        };
        options(kind, args, |key, value| {
            match (&mut effect, key) {
                (Self::Crystal { intensity, .. }, "i") => {
                    *intensity = ranged(value, -10., 10.)? as f32
                }
                (Self::Stereo { mult, .. }, "m") => *mult = ranged(value, -10., 10.)? as f32,
                (Self::Crystal { clip, .. } | Self::Stereo { clip, .. }, "c") => {
                    *clip = plan::boolean(value)?
                }
                (Self::Shift { shift, .. }, "shift") => *shift = ranged(value, -1., 1.)?,
                (Self::Shift { limiter, .. }, "limitergain") => *limiter = ranged(value, 0., 1.)?,
                _ => return Err(EINVAL),
            }
            Ok(())
        })?;
        Ok(effect)
    }
    pub(super) unsafe fn apply(&mut self, f: &mut AvFrame) -> Fallible<()> {
        let n = f.nb_samples as usize;
        let ch = f.ch_layout.nb_channels as usize;
        // SAFETY: 当前帧已由图按协商类型分配，输入通过独立平面或单个交错平面存储。
        unsafe {
            match self {
                Self::Crystal {
                    intensity,
                    clip,
                    prev,
                } => {
                    let planar = av_sample_fmt_is_planar(f.format) != 0;
                    macro_rules! enhance {
                        ($t:ty) => {
                            for (c, history) in prev[..ch].iter_mut().enumerate() {
                                let ptr = f.data[if planar { c } else { 0 }].cast::<$t>();
                                let mut last = *history as $t;
                                let mult = *intensity as $t;
                                let scale = 1. / (1. - mult);
                                for i in 0..n {
                                    let sample = &mut *ptr.add(if planar { i } else { i * ch + c });
                                    let current = *sample;
                                    let out = if mult < 0. {
                                        last = (current - last * mult) * scale;
                                        last
                                    } else {
                                        let out = current + (current - last) * mult;
                                        last = current;
                                        out
                                    };
                                    *sample = if *clip { out.clamp(-1., 1.) } else { out };
                                }
                                *history = last as f64;
                            }
                        };
                    }
                    match av_get_packed_sample_fmt(f.format) {
                        3 => enhance!(f32),
                        4 => enhance!(f64),
                        _ => return Err(EINVAL),
                    }
                }
                Self::Stereo { mult, clip } if ch == 2 && f.format == 3 => {
                    let samples = std::slice::from_raw_parts_mut(f.data[0].cast::<f32>(), n * 2);
                    for pair in samples.as_chunks_mut::<2>().0 {
                        let mid = (pair[0] + pair[1]) * 0.5;
                        for v in pair {
                            let y = mid + *mult * (*v - mid);
                            *v = if *clip { y.clamp(-1., 1.) } else { y }
                        }
                    }
                }
                Self::Shift { shift, limiter } if f.format == 7 => {
                    let max = i32::MAX as f64;
                    let threshold = max * (1. - (shift.abs() - *limiter));
                    for &data in &f.data[..ch] {
                        for v in std::slice::from_raw_parts_mut(data.cast::<i32>(), n) {
                            let x = *v as f64;
                            let y = if *limiter == 0. {
                                *shift * (max + 1.) + x
                            } else if x > threshold && *shift > 0. {
                                (x - threshold) * *limiter / (max - threshold) + threshold + *shift
                            } else if x < -threshold && *shift < 0. {
                                (x + threshold) * *limiter / (max - threshold) - threshold + *shift
                            } else {
                                *shift * max + x
                            };
                            *v = y as i32;
                        }
                    }
                }
                Self::Emphasis(emphasis) if f.format == 9 && ch <= 8 => {
                    for (c, plane) in f.data[..ch].iter().enumerate() {
                        let samples = std::slice::from_raw_parts_mut(plane.cast::<f64>(), n);
                        emphasis.process(c, samples);
                    }
                }
                Self::Gate(gate) if f.format == 4 && ch > 0 => {
                    let data = std::slice::from_raw_parts_mut(f.data[0].cast::<f64>(), n * ch);
                    for frame in data.chunks_exact_mut(ch) {
                        gate.process(frame);
                    }
                }
                Self::Tremolo(tremolo) if f.format == 4 && ch > 0 => {
                    let data = std::slice::from_raw_parts_mut(f.data[0].cast::<f64>(), n * ch);
                    for frame in data.chunks_exact_mut(ch) {
                        tremolo.process(frame);
                    }
                }
                Self::StereoTools(stereo) if f.format == 4 && ch == 2 => {
                    let data = std::slice::from_raw_parts_mut(f.data[0].cast::<f64>(), n * ch);
                    for pair in data.as_chunks_mut::<2>().0 {
                        stereo.process(pair);
                    }
                }
                Self::Earwax(history) if f.format == 6 && ch == 2 => {
                    let left = std::slice::from_raw_parts_mut(f.data[0].cast::<i16>(), n);
                    let right = std::slice::from_raw_parts_mut(f.data[1].cast::<i16>(), n);
                    for (l, r) in left.iter_mut().zip(right) {
                        [*l, *r] = history.next([*l, *r]);
                    }
                }
                _ => return Err(EINVAL),
            }
        }
        Ok(())
    }
}

// 下列耳机卷积系数源自 FFmpeg af_earwax。
// Copyright (c) 2011 Mina Nagy Zaki
// Copyright (c) 2000 Edward Beingessner And Sundry Contributors.
// This source code is freely redistributable and may be used for any purpose.
// This copyright notice must be maintained.  Edward Beingessner And Sundry
// Contributors are not responsible for the consequences of using this software.
const NEAR: [i32; 32] = [
    4, 4, -1, 3, -2, -5, 9, 6, -4, -5, -2, -7, 6, 30, 12, -11, -3, -20, 2, 1, -14, 15, 6, 15, -14,
    -7, -4, 6, 6, 0, 0, 4,
];
const FAR: [i32; 32] = [
    -6, -11, -5, 3, 5, 0, 1, 3, -1, -3, -5, 1, -7, -29, -3, 4, 7, 23, 0, -6, -5, -18, 7, -10, 22,
    -2, 9, -12, -6, -11, -5, 0,
];

#[derive(Default)]
pub(super) struct History {
    ring: [[i16; 2]; 32],
    head: usize,
}
impl History {
    fn next(&mut self, pair: [i16; 2]) -> [i16; 2] {
        let mut cross = [0i32; 2];
        let mut direct = [0i32; 2];
        for i in 0..32 {
            let x = self.ring[(self.head + i) & 31];
            for c in 0..2 {
                cross[c] += NEAR[i] * i32::from(x[1 - c]);
                direct[c] += FAR[i] * i32::from(x[c]);
            }
        }
        self.ring[self.head] = pair;
        self.head = (self.head + 1) & 31;
        let scale = |x: i32| (x >> 7).clamp(-32768, 32767) as i16;
        std::array::from_fn(|i| scale(cross[i]).saturating_add(scale(direct[i])))
    }
}

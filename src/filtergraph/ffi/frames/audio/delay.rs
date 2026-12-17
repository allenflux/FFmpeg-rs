// SPDX-License-Identifier: LGPL-2.1-or-later
//! adelay 与 aecho 在初始化后仅用固定大小的循环缓冲区。尾音沿后续滤镜排空。
use super::*;

enum Mode {
    Channels(Vec<usize>),
    Echo {
        input: f64,
        output: f64,
        taps: Vec<(usize, f32)>,
    },
}
pub(super) struct Delay {
    mode: Mode,
    ring: Vec<f64>,
    pos: usize,
    width: usize,
    pub(super) lead: i32,
    _reserved: Reservation,
}

fn delay(value: &str, rate: i32) -> Fallible<usize> {
    if let Some(count) = value.strip_suffix('S') {
        return count.parse().map_err(|_| EINVAL);
    }
    let (v, divisor) = value.strip_suffix('s').map_or((value, 1000.), |v| (v, 1.));
    let n = v.parse::<f64>().map_err(|_| EINVAL)? * f64::from(rate) / divisor;
    if !(0.0..=i32::MAX as f64).contains(&n) {
        return Err(EINVAL);
    }
    Ok(n as usize)
}
fn gain(value: &str) -> Fallible<f32> {
    value
        .parse::<f32>()
        .ok()
        .filter(|v| (0.0..=1.0).contains(v))
        .ok_or(EINVAL)
}
impl Delay {
    pub(super) fn parse(kind: &str, args: &str, rate: i32, channels: usize) -> Fallible<Self> {
        let mut input = 0.6f32;
        let mut output = 0.3f32;
        let mut times = if kind == "aecho" { "1000" } else { "0" }.to_owned();
        let mut gains = "0.5".to_owned();
        let mut all = false;
        options(kind, args, |key, value| {
            match (kind, key) {
                ("aecho", "in_gain") => input = gain(value)?,
                ("aecho", "out_gain") => output = gain(value)?,
                ("aecho", "decays") => gains = value.to_owned(),
                (_, "delays") => times = value.to_owned(),
                ("adelay", "all") => all = plan::boolean(value)?,
                _ => return Err(EINVAL),
            }
            Ok(())
        })?;
        let mut lead = 0;
        let (mode, width) = if kind == "aecho" {
            let mut taps = Vec::new();
            let mut gains = gains.split('|');
            for time in times.split('|') {
                if taps.len() >= 1024 {
                    return Err(EINVAL);
                }
                let ms = time.parse::<f32>().map_err(|_| EINVAL)?;
                let g = gain(gains.next().ok_or(EINVAL)?)?;
                if !(ms > 0. && ms <= 90000. && g > 0.) {
                    return Err(EINVAL);
                }
                let n = (f64::from(ms * rate as f32) / 1000.) as usize;
                taps.push((n, g));
            }
            let width = taps.iter().map(|t| t.0).max().ok_or(EINVAL)?;
            if width == 0 || gains.next().is_some() {
                return Err(EINVAL);
            }
            (
                Mode::Echo {
                    input: input.into(),
                    output: output.into(),
                    taps,
                },
                width,
            )
        } else {
            let mut times = times
                .split('|')
                .map(|s| delay(s, rate))
                .collect::<Fallible<Vec<_>>>()?;
            if let Some(&last) = times.last()
                && channels > 0
            {
                times.resize(channels, if all { last } else { 0 });
            }
            // 各声道共同的延迟可直接输出静音帧，只为剩余差值分配历史样本。
            let minimum = times.iter().copied().min().ok_or(EINVAL)?;
            lead = i32::try_from(minimum).map_err(|_| EINVAL)?;
            for value in &mut times {
                *value -= minimum;
            }
            let width = times.iter().copied().max().ok_or(EINVAL)?;
            (Mode::Channels(times), width)
        };
        // 选项验证时尚未接线，跳过内存预留，配置时按实际采样率和声道数检查。
        let count = width.checked_mul(channels).ok_or(ENOMEM)?;
        let bytes = count.checked_mul(size_of::<f64>()).ok_or(ENOMEM)?;
        let reserved = if bytes == 0 {
            Reservation::default()
        } else {
            // SAFETY: 仅为历史样本申请预算，未传入字典或附加数据。
            unsafe { Reservation::acquire(bytes, ptr::null(), ptr::null_mut(), 0)? }
        };
        let mut ring = Vec::new();
        ring.try_reserve_exact(count).map_err(|_| ENOMEM)?;
        ring.resize(count, 0.);
        Ok(Self {
            mode,
            ring,
            pos: 0,
            width,
            lead,
            _reserved: reserved,
        })
    }

    pub(super) fn samples(&self) -> i64 {
        self.width as i64
    }

    pub(super) unsafe fn apply(&mut self, f: &mut AvFrame) -> Fallible<()> {
        if self.width == 0 {
            return Ok(());
        }
        let width = self.width;
        let n = f.nb_samples as usize;
        let ch = f.ch_layout.nb_channels as usize;
        if self.ring.len() != ch * width {
            return Err(EINVAL);
        }
        // SAFETY: 图配置限定为平面采样，帧和各声道历史区均为本次调用独占。
        unsafe {
            for (c, history) in self.ring.chunks_exact_mut(width).enumerate() {
                let mut pos = self.pos;
                macro_rules! filter {
                    ($t:ty,$offset:expr,$lo:expr,$hi:expr) => {
                        for value in std::slice::from_raw_parts_mut(f.data[c].cast::<$t>(), n) {
                            let current = *value as f64 - $offset;
                            let read = |d: usize| history[(pos + width - d) % width];
                            let sample = match &self.mode {
                                Mode::Channels(delays) => {
                                    if delays[c] == 0 {
                                        current
                                    } else {
                                        read(delays[c])
                                    }
                                }
                                Mode::Echo {
                                    input,
                                    output,
                                    taps,
                                } => {
                                    let mut sum = current * input;
                                    for &(delay, weight) in taps {
                                        sum += if f.format == 9 {
                                            read(delay) * f64::from(weight)
                                        } else {
                                            f64::from(read(delay) as f32 * weight)
                                        };
                                    }
                                    (sum * output).clamp($lo, $hi)
                                }
                            };
                            *value = (sample + $offset) as $t;
                            history[pos] = current;
                            pos = (pos + 1) % width;
                        }
                    };
                }
                match f.format {
                    5 => filter!(u8, 128., -128., 127.),
                    6 => filter!(i16, 0., -32768., 32767.),
                    7 => filter!(i32, 0., i32::MIN as f64, i32::MAX as f64),
                    8 => filter!(f32, 0., -1., 1.),
                    9 => filter!(f64, 0., -1., 1.),
                    _ => return Err(EINVAL),
                }
            }
        }
        self.pos = (self.pos + n) % width;
        Ok(())
    }
}

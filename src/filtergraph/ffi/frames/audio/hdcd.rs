// SPDX-License-Identifier: BSD-3-Clause
//! HDCD 解码和分析。扫描窗口、控制码计时器和增益状态跨输入帧保留。
/*
 *  Copyright (C) 2010, Chris Moeller,
 *  All rights reserved.
 *  Optimizations by Gumboot
 *  Additional work by Burt P.
 *  Original code reverse engineered from HDCD decoder library by Christopher Key,
 *  which was likely reverse engineered from Windows Media Player.
 *
 *  Redistribution and use in source and binary forms, with or without modification,
 *  are permitted provided that the following conditions are met:
 *    1. Redistributions of source code must retain the above copyright
 *       notice, this list of conditions and the following disclaimer.
 *    2. Redistributions in binary form must reproduce the above copyright
 *       notice, this list of conditions and the following disclaimer in the
 *       documentation and/or other materials provided with the distribution.
 *    3. The names of its contributors may not be used to endorse or promote
 *       products derived from this software without specific prior written
 *       permission.
 *  THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
 *  "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
 *  LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
 *  A PARTICULAR PURPOSE ARE DISCLAIMED.  IN NO EVENT SHALL THE COPYRIGHT OWNER OR
 *  CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
 *  EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO,
 *  PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
 *  PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
 *  LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
 *  NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
 *  SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
 */

use super::*;
mod tables;
use tables::{AHEAD, GAIN, LEVEL, PEAK};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Off,
    Gain,
    Peak,
    Timer,
    Mismatch,
}

pub(super) struct Config {
    pub(super) disable_auto: bool,
    linked: bool,
    timeout_ms: usize,
    force_peak: bool,
    mode: Mode,
    bits: u32,
}

impl Config {
    pub(super) fn parse(args: &str) -> Fallible<Self> {
        let mut s = Self {
            disable_auto: true,
            linked: true,
            timeout_ms: 2000,
            force_peak: false,
            mode: Mode::Off,
            bits: 16,
        };
        options("hdcd", args, |k, v| {
            match k {
                "disable_autoconvert" => s.disable_auto = plan::boolean(v)?,
                "process_stereo" => s.linked = plan::boolean(v)?,
                "force_pe" => s.force_peak = plan::boolean(v)?,
                "cdt_ms" => {
                    s.timeout_ms = v
                        .parse()
                        .ok()
                        .filter(|n| (100..=60000).contains(n))
                        .ok_or(EINVAL)?
                }
                "bits_per_sample" => {
                    s.bits = v
                        .parse()
                        .ok()
                        .filter(|n| (16..=24).contains(n))
                        .ok_or(EINVAL)?
                }
                "analyze_mode" => {
                    s.mode = match v {
                        "0" | "off" => Mode::Off,
                        "1" | "lle" => Mode::Gain,
                        "2" | "pe" => Mode::Peak,
                        "3" | "cdt" => Mode::Timer,
                        "4" | "tgm" => Mode::Mismatch,
                        _ => return Err(EINVAL),
                    }
                }
                _ => return Err(EINVAL),
            }
            Ok(())
        })?;
        Ok(s)
    }
}

struct Channel {
    history: u64,
    ahead: usize,
    argument: bool,
    control: u8,
    timer: usize,
    gain: usize,
    phase: usize,
    valid: u64,
    errors: u64,
    peaks: u64,
    transient: bool,
    max_gain: u8,
}

impl Default for Channel {
    fn default() -> Self {
        Self {
            history: 0,
            ahead: 32,
            argument: false,
            control: 0,
            timer: 0,
            gain: 0,
            phase: 0,
            valid: 0,
            errors: 0,
            peaks: 0,
            transient: false,
            max_gain: 0,
        }
    }
}

impl Channel {
    fn feed(&mut self, sample: i32) -> bool {
        self.history = (self.history << 1) | (sample & 1) as u64;
        self.ahead -= 1;
        if self.ahead != 0 {
            return false;
        }
        let word = (self.history ^ (self.history >> 5) ^ (self.history >> 23)) as u32;
        let mut found = false;
        if self.argument {
            self.argument = false;
            let byte = word as u8;
            let value = if word & 0x0fa00500 == 0x0fa00500 {
                // A 包保留三位必须为零，低三位是整分贝增益。
                (byte & 0xc8 == 0).then_some(byte.wrapping_add(byte & 7))
            } else {
                // B 包附带控制字的按位反码。
                let code = (word >> 8) as u8;
                (word >> 16 == 0xa006 && code == !byte).then_some(code)
            };
            if let Some(code) = value {
                self.control = code;
                self.valid += 1;
                self.peaks += u64::from(code & 16 != 0);
                self.transient |= code & 32 != 0;
                self.max_gain = self.max_gain.max(code & 15);
                found = true;
            } else {
                self.errors += 1;
            }
        }
        self.ahead = match word {
            0x7e0fa005 | 0x7e0fa006 => {
                self.argument = true;
                (word as usize & 3) * 8
            }
            0 => 31,
            _ => AHEAD[word as u8 as usize],
        };
        found
    }

    fn prepare(&mut self, sample: i32, rate: usize) -> i32 {
        // 分析模式用 300 Hz 音调替代源音频，保留控制位和过峰指示位。
        let phase = (628318530718.0 / 100000000000.0) * self.phase as f64 * 300. / rate as f64;
        let tone = (phase.sin() * 0.1 * 32767.) as i32;
        self.phase = (self.phase + 1) % (rate / 300 + 1);
        (tone & !3) | (sample & 1) | (i32::from(sample.abs() >= LEVEL) << 1)
    }

    fn envelope(
        &mut self,
        samples: &mut [i32],
        stride: usize,
        target: usize,
        peak: bool,
        mismatch: bool,
        cfg: &Config,
    ) {
        let threshold = (1 << (cfg.bits - 1)) - (0x8000 - LEVEL);
        for x in samples.iter_mut().step_by(stride) {
            // 增加衰减每步 1/256 dB，解除衰减每步 8/256 dB。
            if self.gain < target {
                self.gain += 1;
            } else {
                self.gain = self.gain.saturating_sub(8).max(target);
            }
            if cfg.mode == Mode::Off {
                let value = if peak && x.abs() >= threshold {
                    let magnitude = PEAK[(x.abs() - threshold) as usize];
                    if *x < 0 {
                        magnitude.wrapping_neg()
                    } else {
                        magnitude
                    }
                } else {
                    *x << (31 - cfg.bits)
                };
                *x = ((i64::from(value) * GAIN[self.gain]) >> 23) as i32;
            } else {
                let level = match cfg.mode {
                    Mode::Gain => self.gain * 18 * 1024 / (15 << 7),
                    Mode::Peak if peak && *x & 2 != 0 => 18 * 1024,
                    Mode::Timer if self.timer != 0 => 18 * 1024,
                    Mode::Mismatch if mismatch => 18 * 1024,
                    _ => 0,
                };
                *x = (i64::from(*x << 15) * (1024 + level as i64) / 1024) as i32;
            }
        }
        if self.gain > target && self.gain - target < 8 {
            self.gain = target;
        }
    }
}

pub(super) struct Hdcd {
    config: Config,
    channels: usize,
    rate: usize,
    state: [Channel; 2],
    target: usize,
    detected: bool,
    pub(super) quiet: bool,
}

impl Hdcd {
    pub(super) fn new(args: &str, p: Params) -> Fallible<Box<Self>> {
        let mut config = Config::parse(args)?;
        let channels = p.ch_layout.nb_channels as usize;
        if !(1..=2).contains(&channels)
            || !matches!(
                p.sample_rate,
                44100 | 48000 | 88200 | 96000 | 176400 | 192000
            )
        {
            return Err(EINVAL);
        }
        match av_get_packed_sample_fmt(p.format) {
            1 => config.bits = 16,
            2 => (),
            _ => return Err(EINVAL),
        }
        config.linked &= channels == 2;
        Ok(Box::new(Self {
            config,
            channels,
            rate: p.sample_rate as usize,
            state: Default::default(),
            target: 0,
            detected: false,
            quiet: false,
        }))
    }

    fn scan(&mut self, samples: &[i32], mut count: usize, first: usize, n: usize) -> usize {
        let states = &mut self.state[first..first + n];
        for ch in states.iter_mut() {
            if ch.timer > 0 {
                if ch.timer <= count {
                    count = ch.timer;
                    ch.control = 0;
                }
                ch.timer -= count;
            }
        }
        // 双声道联动时按交错对前进。独立模式沿用原版扫描器的单样本步长，
        // 包络仍按实际声道的步长写回。
        for (pos, frame) in samples.chunks_exact(n).take(count).enumerate() {
            let mut changed = false;
            for (ch, x) in states.iter_mut().zip(frame) {
                if ch.feed(*x) {
                    ch.timer = self.rate * self.config.timeout_ms / 1000;
                    changed = true;
                }
            }
            if changed {
                return pos + 1;
            }
        }
        count
    }

    fn process(&mut self, samples: &mut [i32], first: usize, n: usize) {
        let stride = self.channels;
        let count = samples.len() / stride;
        if self.config.mode != Mode::Off {
            for frame in samples.chunks_exact_mut(stride) {
                for ch in first..first + n {
                    frame[ch] = self.state[ch].prepare(frame[ch], self.rate);
                }
            }
        }
        let mut start = 0;
        let mut read = 0;
        while start < count {
            let control = self.state[first].control;
            let mismatch = n == 2 && (control ^ self.state[1].control) & 15 != 0;
            if !mismatch {
                self.target = usize::from(control & 15) << 7;
            }
            let peak = self
                .state
                .each_ref()
                .map(|s| self.config.force_peak || s.control & 16 != 0);
            // 控制字的最后一位所在样本就要应用新值，因此保留一个样本交给下一段。
            let end = if read < count {
                read += self.scan(&samples[read * stride + first..], count - read, first, n);
                read - 1
            } else {
                count
            };
            for ch in first..first + n {
                let part = &mut samples[start * stride..end * stride];
                self.state[ch].envelope(
                    part.get_mut(ch..).unwrap_or_default(),
                    stride,
                    self.target,
                    peak[ch],
                    mismatch,
                    &self.config,
                );
            }
            start = end;
        }
    }

    pub(super) unsafe fn apply(&mut self, input: &AvFrame, output: &mut AvFrame) -> Fallible<()> {
        if input.nb_samples <= 0 || input.nb_samples > output.nb_samples {
            return Err(EINVAL);
        }
        output.nb_samples = input.nb_samples;
        output.pts = input.pts;
        output.duration = input.duration;
        let planar = av_sample_fmt_is_planar(input.format) != 0;
        let narrow = av_get_packed_sample_fmt(input.format) == 1;
        // SAFETY: 计划已验证每个平面的容量和采样格式，输出帧按相同的样本数独立分配。
        let data = unsafe {
            std::slice::from_raw_parts_mut(
                output.data[0].cast::<i32>(),
                input.nb_samples as usize * self.channels,
            )
        };
        for (i, x) in data.iter_mut().enumerate() {
            let (plane, pos) = if planar {
                (i % self.channels, i / self.channels)
            } else {
                (0, i)
            };
            // SAFETY: planar 每个声道有 nb_samples 个元素，交错平面与输出等长。
            *x = unsafe {
                if narrow {
                    i32::from(input.data[plane].cast::<i16>().add(pos).read_unaligned())
                } else {
                    input.data[plane].cast::<i32>().add(pos).read_unaligned()
                        >> (32 - self.config.bits)
                }
            };
        }
        if self.config.linked {
            self.process(data, 0, 2);
        } else {
            for c in 0..self.channels {
                self.process(data, c, 1);
            }
        }
        self.detected |= self.state[..self.channels].iter().all(|s| s.timer != 0);
        Ok(())
    }
}

impl Drop for Hdcd {
    fn drop(&mut self) {
        if self.quiet {
            return;
        }
        let message = if self.detected {
            let peak = if self.state.iter().any(|s| s.peaks > 0 && s.peaks < s.valid) {
                "enabled intermittently"
            } else if self.state.iter().any(|s| s.peaks != 0) {
                "enabled permanently"
            } else {
                "never enabled"
            };
            let gain = self.state[0].max_gain.max(self.state[1].max_gain);
            let gain = -0.5 * f32::from(gain) + 0.;
            let transient = if self.state.iter().any(|s| s.transient) {
                "detected"
            } else {
                "not detected"
            };
            let errors = self.state[0].errors + self.state[1].errors;
            let hint = if errors != 0 { " (try -v verbose)" } else { "" };
            format!(
                "HDCD detected: yes, peak_extend: {peak}, max_gain_adj: {gain:.1} dB, transient_filter: {transient}, detectable errors: {errors}{hint}\n"
            )
        } else {
            "HDCD detected: no\n".to_owned()
        };
        if let Ok(s) = CString::new(message) {
            // SAFETY: 字符串在调用期间有效，格式串固定，日志接口允许空上下文。
            unsafe { crate::utility::log::av_log(ptr::null_mut(), 32, c"%s".as_ptr(), s.as_ptr()) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn emit(bits: u64, n: usize) -> Channel {
        let mut state = Channel::default();
        let mut history = 0_u64;
        for shift in (0..n).rev() {
            let bit = ((bits >> shift) ^ (history >> 4) ^ (history >> 22)) & 1;
            history = (history << 1) | bit;
            state.feed(bit as i32);
        }
        state
    }

    #[test]
    fn validates_control_bits_before_updating_gain() {
        let a = emit(0x7e0fa00513, 40);
        assert_eq!((a.control, a.valid, a.errors), (0x16, 1, 0));
        let b = emit(0x7e0fa00617e8, 48);
        assert_eq!((b.control, b.valid, b.errors), (0x17, 1, 0));
        let invalid = emit(0x7e0fa00617e9, 48);
        assert_eq!((invalid.control, invalid.valid, invalid.errors), (0, 0, 1));
    }

    #[test]
    fn peak_table_handles_signed_min_and_the_transition() {
        let cfg = Config::parse("force_pe=1:cdt_ms=100").unwrap();
        let mut ch = Channel::default();
        let mut x = [-32768, -LEVEL, 0, LEVEL - 1, LEVEL];
        ch.envelope(&mut x, 1, 0, true, false, &cfg);
        assert_eq!(x, [i32::MIN, -0x2cc08300, 0, (LEVEL - 1) << 15, 0x2cc08300]);
        assert!(Config::parse("cdt_ms=99").is_err());
        assert!(Config::parse("bits_per_sample=25").is_err());
        assert!(Config::parse("analyze_mode=5").is_err());
    }
}

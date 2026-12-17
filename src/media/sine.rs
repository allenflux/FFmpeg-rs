// SPDX-License-Identifier: LGPL-2.1-or-later
//! 以原版 asrc_sine 的整数相位和四分之一周期查找表生成单声道音频。
use super::*;
use rff_core::{Rational, SampleFormat};
use std::sync::OnceLock;

fn table() -> &'static [i16] {
    static TABLE: OnceLock<Vec<i16>> = OnceLock::new();
    TABLE.get_or_init(|| {
        const Q: usize = 8192;
        let mut v = vec![0_i16; 4 * Q];
        v[Q] = 4095 << 3;
        let norm = (v[Q] as u64).pow(2) << 32;
        for k in (1..=13).rev() {
            let step = 1 << k;
            let mut scale = 1_u64 << 16;
            for i in (0..Q / 2).step_by(step) {
                let a = v[i] as u64 + v[i + step] as u64;
                let b = v[Q - i] as u64 + v[Q - i - step] as u64;
                let length = a * a + b * b;
                loop {
                    let next = (scale + norm / (scale * length)).div_ceil(2);
                    if scale == next {
                        break;
                    }
                    scale = next;
                }
                let middle = i + step / 2;
                v[middle] = ((a * scale + 32767) >> 16) as i16;
                v[Q - middle] = ((b * scale + 32768) >> 16) as i16;
            }
        }
        for x in &mut v[..=Q] {
            *x = (*x + 4) >> 3;
        }
        for i in 0..Q {
            v[2 * Q - i] = v[i];
        }
        for i in 0..2 * Q {
            v[i + 2 * Q] = -v[i];
        }
        v
    })
}

struct Phase {
    pos: u32,
    step: u32,
    error: i64,
    remainder: i64,
    denominator: i64,
}
impl Phase {
    fn new(hz: f64, rate: u32) -> Result<Self> {
        if !hz.is_finite() || hz < 0. {
            return Err("无效的正弦频率".into());
        }
        let hz = hz % f64::from(rate);
        let max = i32::MAX / rate as i32;
        let den = crate::utility::av_d2q(hz.fract(), max).den.clamp(1, max);
        let denominator = i64::from(den) * i64::from(rate);
        let value = hz * 4294967296. / f64::from(rate);
        let rem = (value.fract() * denominator as f64).round() as i64;
        Ok(Self {
            pos: 0,
            step: (value as u32).wrapping_add((rem / denominator) as u32),
            remainder: rem % denominator,
            denominator,
            error: -(denominator + 1) / 2,
        })
    }
    fn next(&mut self, table: &[i16]) -> i16 {
        let sample = table[(self.pos >> 17) as usize];
        self.error += self.remainder;
        self.pos = self.pos.wrapping_add(self.step);
        if self.error >= 0 {
            self.error -= self.denominator;
            self.pos = self.pos.wrapping_add(1);
        }
        sample
    }
}

struct Source {
    stream: Stream,
    pos: i64,
    block: i64,
    signal: Phase,
    beep: Option<Phase>,
    max: i64,
}
impl Demuxer for Source {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        let left = self.stream.duration.unwrap_or(self.max) - self.pos;
        if left <= 0 {
            return Err(if self.stream.duration.is_some() {
                Error::Eof
            } else {
                Error::invalid("无限音频源未在保护上限内结束")
            });
        }
        let count = self.block.min(left);
        let mut data = Vec::with_capacity(count as usize * 2);
        let table = table();
        let rate = i64::from(self.stream.sample_rate);
        for i in 0..count {
            let mut sample = self.signal.next(table);
            if let Some(beep) = &mut self.beep
                && (self.pos + i) % rate < rate / 25
            {
                sample += beep.next(table) * 2;
            }
            data.extend_from_slice(&sample.to_le_bytes());
        }
        let mut p = Packet::from_data(0, data);
        p.pts = Some(self.pos);
        p.dts = p.pts;
        p.duration = count;
        p.time_base = self.stream.time_base;
        p.flags.keyframe = true;
        self.pos += count;
        Ok(p)
    }
}

pub(super) fn open(job: &mut Job) -> Result<(Box<dyn Demuxer>, bool)> {
    let spec = job
        .input
        .to_str()
        .filter(|s| s.len() <= 65536)
        .ok_or("无效的信号源参数")?;
    let parts = crate::filtergraph::split(spec)?;
    let (name, args) = parts[0].split_once('=').unwrap_or((parts[0], ""));
    if name != "sine" || job.extra_input.is_some() {
        return Err("lavfi 输入暂只支持单路 sine".into());
    }
    let mut hz = 440.;
    let mut beep = 0.;
    let mut rate = 44100;
    let mut duration = 0;
    let mut block = 1024;
    for (i, item) in args.split(':').enumerate() {
        if item.is_empty() {
            continue;
        }
        let (key, value) = item.split_once('=').unwrap_or((
            ["f", "b", "r", "d", "samples_per_frame"]
                .get(i)
                .copied()
                .unwrap_or(""),
            item,
        ));
        match key {
            "frequency" | "f" => hz = value.parse()?,
            "beep_factor" | "b" => beep = value.parse()?,
            "sample_rate" | "r" => rate = value.parse::<u32>()?,
            "duration" | "d" => {
                duration = crate::eval::duration(value).map_err(|_| "无效的音频时长")?
            }
            "samples_per_frame" => block = value.parse::<i64>()?,
            _ => return Err(format!("不支持的 sine 参数 {key}").into()),
        }
    }
    if !(1..=384000).contains(&rate) || !(1..=65536).contains(&block) || duration < 0 || beep < 0. {
        return Err("音频源采样率、帧长度或时长无效".into());
    }
    let mut chain = parts[1..].join(",");
    if let Some(after) = job.aopts.get("af") {
        if !chain.is_empty() {
            chain.push(',');
        }
        chain.push_str(after);
    }
    if duration == 0
        && job.end.is_none()
        && job.audio_frames.is_none()
        && !crate::filtergraph::split(&chain)?.iter().any(|node| {
            node.strip_prefix("atrim=")
                .is_some_and(|args| crate::filtergraph::AudioGraph::trim_has_end(args, rate as i32))
        })
    {
        return Err("持续音频源需要指定时长、音频帧数或裁剪终点".into());
    }
    if !chain.is_empty() {
        job.aopts.set("af", &chain);
    }
    let mut s = Stream::new(0, CodecId::Pcm);
    s.channels = 1;
    s.sample_rate = rate;
    s.sample_format = Some(SampleFormat::S16);
    s.time_base = Rational::new(1, rate as i32);
    if duration > 0 {
        let n = crate::av_rescale(duration, i64::from(rate), 1000000);
        if n <= 0 {
            return Err("信号时长超出表示范围".into());
        }
        s.duration = Some(n);
    }
    // 有界输入按指定长度生成。由下游截断的无限源另设保护上限，避免恒定 PTS 持续运行。
    let max = (i64::from(rate) * 86400).min(block * 1_000_000);
    Ok((
        Box::new(Source {
            stream: s,
            pos: 0,
            block,
            signal: Phase::new(hz, rate)?,
            beep: if beep > 0. {
                Some(Phase::new(hz * beep, rate)?)
            } else {
                None
            },
            max,
        }),
        false,
    ))
}

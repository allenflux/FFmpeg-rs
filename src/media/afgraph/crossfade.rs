//! 交叉淡化只保留前一路的尾窗和下一路的头窗，直通部分保留原有帧边界。
//! 参考 libavfilter/af_afade.c 的短音轨规则，中间轨道需给后一次淡出预留一半。
use super::*;
use crate::filtergraph::AudioGraph;
use std::collections::VecDeque;

pub(super) struct Transition {
    inputs: Vec<usize>,
    window: usize,
    overlap: bool,
    outgoing: Box<dyn Fn(f64) -> f64>,
    incoming: Box<dyn Fn(f64) -> f64>,
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Vec<u8>>,
    bytes: usize,
}

impl Queue {
    fn read(&mut self, src: &mut AudioSource) -> Result<bool> {
        let Some(mut frame) = src.next_frame()? else {
            return Ok(false);
        };
        let data = frame.planes.swap_remove(0);
        self.bytes += data.len();
        self.frames.push_back(data);
        Ok(true)
    }

    fn take(&mut self, bytes: usize) -> Result<Vec<u8>> {
        let mut result = Vec::new();
        result.try_reserve_exact(bytes)?;
        while result.len() < bytes {
            let mut frame = self.frames.pop_front().ok_or("淡化缓冲长度不一致")?;
            let need = bytes - result.len();
            if need < frame.len() {
                self.frames.push_front(frame.split_off(need));
            }
            result.extend_from_slice(&frame);
        }
        self.bytes -= bytes;
        Ok(result)
    }
}

impl Transition {
    pub(super) fn new(text: &str, rate: u32, buses: &[Bus]) -> Result<Self> {
        let aliases = text
            .replace("inputs=", "n=")
            .replace("nb_samples=", "ns=")
            .replace("duration=", "d=")
            .replace("overlap=", "o=")
            .replace("curve1=", "c1=")
            .replace("curve2=", "c2=");
        let opt = options(&aliases, &["n", "ns", "d", "o", "c1", "c2"])?;
        let count = opt[0].unwrap_or("2").parse::<usize>()?;
        if count != buses.len()
            || count == 0
            || buses.iter().any(|bus| {
                !bus.iter()
                    .map(|r| r.channel)
                    .eq(buses[0].iter().map(|r| r.channel))
            })
        {
            return Err("交叉淡化的输入数量或布局不匹配".into());
        }
        let mut samples = opt[1].unwrap_or("44100").parse::<usize>()?;
        if let Some(t) = opt[2] {
            let us = crate::eval::duration(t).map_err(|_| "无效的交叉淡化时长")?;
            if !(0..=60_000_000).contains(&us) {
                return Err("交叉淡化时长越界".into());
            }
            if us > 0 {
                samples = crate::av_rescale(us, i64::from(rate), 1_000_000) as usize;
            }
        }
        let window = samples
            .checked_mul(2 * buses[0].len())
            .filter(|&bytes| bytes > 0 && bytes <= limits::memory_bytes() / 32)
            .ok_or("交叉淡化时间窗过长或无效")?;
        let overlap = match opt[3].unwrap_or("1") {
            "1" | "true" => true,
            "0" | "false" => false,
            _ => return Err("无效的交叉淡化模式".into()),
        };
        Ok(Self {
            inputs: buses.iter().map(|bus| bus[0].input).collect(),
            window,
            overlap,
            outgoing: Box::new(AudioGraph::fade_curve(opt[4].unwrap_or("tri"))?),
            incoming: Box::new(AudioGraph::fade_curve(opt[5].unwrap_or("tri"))?),
        })
    }

    fn fade(&self, stride: usize, first: &[u8], second: &[u8]) -> Vec<u8> {
        let len = first.len().max(second.len());
        let mut data = Vec::with_capacity(len);
        let n = len / stride;
        let read = |bytes: &[u8], i: usize| {
            if bytes.is_empty() {
                0.
            } else {
                f64::from(i16::from_le_bytes([bytes[i], bytes[i + 1]]))
            }
        };
        for sample in 0..n {
            let left = (self.outgoing)((n - 1 - sample) as f64 / n as f64);
            let right = (self.incoming)(sample as f64 / n as f64);
            for offset in (0..stride).step_by(2) {
                let i = sample * stride + offset;
                let value = (read(first, i) * left + read(second, i) * right) as i32;
                data.extend_from_slice(&(value as i16).to_le_bytes());
            }
        }
        data
    }

    pub(super) fn pump(
        &self,
        sources: &mut [AudioSource],
        out: &mut file_size::Output,
        job: &Job,
    ) -> Result<()> {
        let rate = sources[0].rate;
        let stride = usize::from(sources[0].channels) * 2;
        let mut pts = 0i64;
        let mut count = 0u64;
        let begin = if job.output_seek {
            (job.start * f64::from(rate)).round() as i64
        } else {
            0
        };
        let stop = job.end.map_or(i64::MAX, |end| {
            ((end - if job.input_seek { job.start } else { 0. }) * f64::from(rate)).round() as i64
        });
        let mut send = |mut data: Vec<u8>| -> Result<bool> {
            if out.full() || job.audio_frames.is_some_and(|n| count >= n) || pts >= stop {
                return Ok(false);
            }
            let start = pts;
            pts += (data.len() / stride) as i64;
            if pts <= begin || data.is_empty() {
                return Ok(true);
            }
            if pts > stop {
                data.truncate((stop - start) as usize * stride);
            }
            if start < begin {
                data.drain(..(begin - start) as usize * stride);
            }
            let mut packet = Packet::from_data(0, data);
            packet.pts = Some((start - begin).max(0));
            packet.dts = packet.pts;
            packet.duration = (packet.data.len() / stride) as i64;
            packet.time_base = Rational::new(1, rate as i32);
            packet.flags.keyframe = true;
            out.write_packet(packet)?;
            count += 1;
            Ok(true)
        };

        let mut tail = Queue::default();
        for (idx, &id) in self.inputs.iter().enumerate() {
            let reserve = if idx + 1 == self.inputs.len() {
                0
            } else {
                self.window
            };
            loop {
                while tail
                    .frames
                    .front()
                    .is_some_and(|f| tail.bytes >= f.len() + reserve)
                {
                    let frame = tail.frames.pop_front().ok_or("交叉淡化缺少输入帧")?;
                    tail.bytes -= frame.len();
                    if !send(frame)? {
                        return Ok(());
                    }
                }
                if !tail.read(&mut sources[id])? {
                    break;
                }
            }
            if tail.bytes > reserve && !send(tail.take(tail.bytes - reserve)?)? {
                break;
            }
            if reserve == 0 {
                break;
            }
            let next = &mut sources[self.inputs[idx + 1]];
            let middle = idx + 2 < self.inputs.len();
            let needed = if middle { reserve * 2 } else { reserve };
            let mut head = Queue::default();
            while head.bytes < needed && head.read(next)? {}
            let available = if middle && head.bytes < needed {
                (head.bytes / stride / 2) * stride
            } else {
                head.bytes.min(reserve)
            };
            if self.overlap {
                let n = available.min(tail.bytes);
                if tail.bytes > n && !send(tail.take(tail.bytes - n)?)? {
                    break;
                }
                if n > 0 && !send(self.fade(stride, &tail.take(n)?, &head.take(n)?))? {
                    break;
                }
            } else {
                if tail.bytes > 0 && !send(self.fade(stride, &tail.take(tail.bytes)?, &[]))? {
                    break;
                }
                if available > 0 && !send(self.fade(stride, &[], &head.take(available)?))? {
                    break;
                }
            }
            tail = head;
        }
        Ok(())
    }
}

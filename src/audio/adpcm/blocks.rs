// SPDX-License-Identifier: LGPL-2.1-or-later
//! 块式 ADPCM 解码。参考 FFmpeg libavcodec/adpcm.c。
use super::*;

fn invalid() -> Error {
    Error::invalid("ADPCM 码字或块边界无效")
}

impl Adpcm {
    // AFC 每声道单独储存。九个字节还原十六个采样，前两个采样的预测值跨包保留。
    pub(super) fn afc(&mut self, data: &[u8], pcm: &mut Vec<u8>) -> AvResult<()> {
        const COEFFICIENTS: [(i32, i32); 16] = [
            (0, 0),
            (2048, 0),
            (0, 2048),
            (1024, 1024),
            (4096, -2048),
            (3584, -1536),
            (3072, -1024),
            (4608, -2560),
            (4200, -2248),
            (4800, -2300),
            (5120, -3072),
            (2048, -2048),
            (1024, -1024),
            (-1024, 1024),
            (-1024, 0),
            (-2048, 0),
        ];
        let ch = usize::from(self.channels);
        if !data.len().is_multiple_of(9 * ch) {
            return Err(invalid());
        }
        let plane = data.len() / ch;
        for group in 0..plane / 9 {
            for t in 0..16 {
                for (c, st) in self.state.iter_mut().take(ch).enumerate() {
                    let start = c * plane + group * 9;
                    let head = data[start];
                    let (a, b) = COEFFICIENTS[(head & 15) as usize];
                    let code = (data[start + 1 + t / 2] >> (4 - 4 * (t & 1))) & 15;
                    let delta = (i32::from(code ^ 8) - 8) << (head >> 4);
                    let sample =
                        (((st.predictor * a + st.previous * b) >> 11) + delta).clamp(-32768, 32767);
                    st.previous = st.predictor;
                    st.predictor = sample;
                    pcm.extend_from_slice(&(sample as i16).to_le_bytes());
                }
            }
        }
        Ok(())
    }

    // DTK 使用低六位保存预测精度，输出 PCM 时才截位。
    pub(super) fn dtk(&mut self, data: &[u8], pcm: &mut Vec<u8>) -> AvResult<()> {
        let (blocks, rest) = data.as_chunks::<32>();
        if !rest.is_empty() || self.channels != 2 {
            return Err(invalid());
        }
        for block in blocks {
            for &byte in &block[4..] {
                for (c, st) in self.state.iter_mut().enumerate() {
                    let head = block[c];
                    let (a, b) = match head >> 4 {
                        1 => (60, 0),
                        2 => (115, -52),
                        3 => (98, -55),
                        _ => (0, 0),
                    };
                    let prediction =
                        ((st.predictor * a + st.previous * b + 32) >> 6).clamp(-2097152, 2097151);
                    let code = (byte >> (4 * c)) & 15;
                    let diff = ((i32::from(code ^ 8) - 8) << 12) >> (head & 15);
                    st.previous = st.predictor;
                    st.predictor = prediction + (diff << 6);
                    let sample = (st.predictor >> 6).clamp(-32768, 32767) as i16;
                    pcm.extend_from_slice(&sample.to_le_bytes());
                }
            }
        }
        Ok(())
    }
    pub(super) fn creative(&mut self, data: &[u8], pcm: &mut Vec<u8>) -> AvResult<()> {
        if self.channels != 1 {
            return Err(invalid());
        }
        let data = if self.first {
            // 首个字节是无符号原始采样，不参与之后的预测。
            pcm.extend_from_slice(&((i16::from(data[0]) - 128) * 128).to_le_bytes());
            &data[1..]
        } else {
            data
        };
        let s = &mut self.state[0];
        for &v in data {
            let mut remaining = 8;
            while remaining > 0 {
                let width = match self.codec {
                    Codec::Sb2 => 2,
                    Codec::Sb3 => 3.min(remaining),
                    _ => 4,
                };
                remaining -= width;
                let sign = 1 << (width - 1);
                let code = i32::from(v >> remaining);
                let level = code & (sign - 1);
                let shift = if self.codec == Codec::Sb2 { 2 } else { 0 };
                let d = level << (7 + s.step + shift);
                s.predictor =
                    (s.predictor + if code & sign == 0 { d } else { -d }).clamp(-16384, 16256);
                if level >= 2 * width - 3 {
                    s.step = (s.step + 1).min(3);
                } else if level == 0 {
                    s.step = (s.step - 1).max(0);
                }
                pcm.extend_from_slice(&(s.predictor as i16).to_le_bytes());
            }
        }
        Ok(())
    }

    pub(super) fn argo(&mut self, data: &[u8], pcm: &mut Vec<u8>) -> AvResult<()> {
        let channels = self.channels as usize;
        let stride = 17 * channels;
        if !data.len().is_multiple_of(stride) {
            return Err(invalid());
        }
        for block in data.chunks_exact(stride) {
            for t in 0..32 {
                for (ch, bytes) in block.as_chunks::<17>().0.iter().enumerate() {
                    let control = bytes[0];
                    let n = (bytes[1 + t / 2] >> (4 - 4 * (t & 1))) & 15;
                    let signed = (i32::from(n) ^ 8) - 8;
                    let s = &mut self.state[ch];
                    let prediction = if control & 4 != 0 {
                        2 * s.predictor - s.previous
                    } else {
                        s.predictor
                    };
                    s.previous = s.predictor;
                    s.predictor = (prediction + (signed << (control >> 4))).clamp(-32768, 32767);
                    pcm.extend_from_slice(&(s.predictor as i16).to_le_bytes());
                }
            }
        }
        Ok(())
    }

    pub(super) fn wave(&mut self, data: &[u8], pcm: &mut Vec<u8>) -> AvResult<()> {
        let ch = self.channels as usize;
        let (headers, bytes) = data.split_at_checked(4 * ch).ok_or_else(invalid)?;
        let citrix = self.codec == Codec::Citrix;
        let bits = self.bits;
        if !(2..=5).contains(&bits)
            || citrix != (bits == 2)
            || bytes.is_empty()
            || (citrix && ch == 2 && !bytes.len().is_multiple_of(8))
        {
            return Err(invalid());
        }
        for (i, h) in headers.as_chunks::<4>().0.iter().enumerate() {
            let s = &mut self.state[i];
            let pred = i16::from_le_bytes([h[0], h[1]]);
            s.predictor = i32::from(pred);
            if citrix {
                s.index = usize::from(h[2]);
                if s.index > 88 {
                    return Err(invalid());
                }
                pcm.extend_from_slice(&pred.to_le_bytes());
            } else {
                s.step = i32::from(i16::from_le_bytes([h[2], h[3]]));
            }
        }
        let samples = bytes.len() * 8 / (bits * ch);
        for t in 0..samples {
            for (i, s) in self.state.iter_mut().take(ch).enumerate() {
                // Citrix 双声道每 4 字节切换一次声道。Sanyo 将变长码字按低位在前紧密排列。
                let b = if citrix && ch == 2 {
                    (t / 16 * 32 + i * 16 + t % 16) * 2
                } else {
                    (t * ch + i) * bits
                };
                let word =
                    u16::from_le_bytes([bytes[b / 8], bytes.get(b / 8 + 1).copied().unwrap_or(0)]);
                let value = i32::from((word >> (b % 8)) & ((1 << bits) - 1));
                let add = if citrix {
                    let step = STEP[s.index];
                    s.index = (s.index as i32 + if value & 1 != 0 { 1 } else { -1 }).clamp(0, 88)
                        as usize;
                    let diff = (step >> 1) + (value & 1) * step;
                    if value & 2 != 0 { -diff } else { diff }
                } else {
                    s.sanyo(bits, value)
                };
                s.predictor = (s.predictor + add).clamp(-32768, 32767);
                pcm.extend_from_slice(&(s.predictor as i16).to_le_bytes());
            }
        }
        Ok(())
    }
}

impl Channel {
    fn sanyo(&mut self, bits: usize, value: i32) -> i32 {
        let sign = 1 << (bits - 1);
        let signed = (value ^ sign) - sign;
        let mag = signed.abs();
        let k = self.step;
        let (add, next, max) = match bits {
            3 => {
                let (d, new) = match mag {
                    0 => (0, (3 * k) >> 2),
                    1 => (k, (4 * k - (k >> 1)) >> 2),
                    2 => (2 * k, ((k >> 1) + 2 * k) >> 1),
                    3 => (4 * k - (k >> 1), 2 * k),
                    _ => ((11 * k) >> 1, 3 * k),
                };
                (d, new, 7281)
            }
            4 => {
                let (d, new) = match mag {
                    0 | 1 => (mag * k, (3 * k) >> 2),
                    2..=4 => (mag * k, k),
                    5 => ((11 * k) >> 1, k + (k >> 2)),
                    6 => ((15 * k) >> 1, 2 * k),
                    7 => (
                        ((if signed < 0 { 19 } else { 21 }) * k) >> 1,
                        (k >> 1) + 2 * k,
                    ),
                    _ => ((25 * k) >> 1, 5 * k),
                };
                (d, new, 2621)
            }
            _ => {
                let new = match mag {
                    0 => k + (k >> 2) - (k >> 1),
                    1..=3 => k + (k >> 3) - (k >> 2),
                    4 | 5 => k + (k >> 4) - (k >> 3),
                    6 => k,
                    7 => k + (k >> 3),
                    8 => k + (k >> 2),
                    9 => k + (k >> 1),
                    10 => 2 * k - (k >> 3),
                    11 => 2 * k + (k >> 3),
                    12 => 2 * k + (k >> 1) - (k >> 3),
                    13 => 3 * k - (k >> 2),
                    14 => 3 * k,
                    _ => (7 * k) >> 1,
                };
                (mag * k, new, 1024)
            }
        };
        self.step = next.clamp(1, max);
        if signed < 0 { -add } else { add }
    }
}

impl Adpcm {
    pub(super) fn ima_block(&mut self, data: &[u8], pcm: &mut Vec<u8>) -> AvResult<()> {
        let ch = usize::from(self.channels);
        let rad = self.codec == Codec::Rad;
        let (head, bytes) = data.split_at_checked(4 * ch).ok_or_else(invalid)?;
        if bytes.is_empty() || rad && !bytes.len().is_multiple_of(ch) {
            return Err(invalid());
        }
        for (s, h) in self.state.iter_mut().zip(head.as_chunks::<4>().0) {
            let off = if rad { 2 } else { 0 };
            s.predictor = i32::from(i16::from_le_bytes([h[off], h[off + 1]]));
            s.index = usize::from(u16::from_le_bytes([h[2 - off], h[3 - off]]));
            if s.index >= STEP.len() {
                return Err(invalid());
            }
        }
        for t in 0..bytes.len() * 2 / ch {
            for (i, s) in self.state.iter_mut().take(ch).enumerate() {
                let nibble = if !rad && ch == 2 {
                    (bytes[t] >> (4 - 4 * i)) & 15
                } else {
                    (bytes[t / 2 * ch + i] >> (4 * (t & 1))) & 15
                };
                pcm.extend_from_slice(&s.expand(self.codec, nibble).to_le_bytes());
            }
        }
        Ok(())
    }

    pub(super) fn maxis(&mut self, data: &[u8], pcm: &mut Vec<u8>) -> AvResult<()> {
        const COEFFICIENTS: [i32; 20] = [
            0, 240, 460, 392, 0, 0, -208, -220, 0, 1, 3, 4, 7, 8, 10, 11, 0, -1, -3, -4,
        ];
        let ch = usize::from(self.channels);
        if data.len() != 15 * ch {
            return Err(invalid());
        }
        let (headers, bytes) = data.split_at(ch);
        for t in 0..28 {
            for (i, s) in self.state.iter_mut().take(ch).enumerate() {
                let code = (bytes[t / 2 * ch + i] >> (4 - 4 * (t & 1))) & 15;
                let index = usize::from(headers[i] >> 4);
                let value = ((i32::from(code) ^ 8) - 8) << (20 - (headers[i] & 15));
                let sample = (value
                    + s.predictor * COEFFICIENTS[index]
                    + s.previous * COEFFICIENTS[index + 4]
                    + 128)
                    >> 8;
                s.previous = s.predictor;
                s.predictor = sample.clamp(-32768, 32767);
                pcm.extend_from_slice(&(s.predictor as i16).to_le_bytes());
            }
        }
        Ok(())
    }
}

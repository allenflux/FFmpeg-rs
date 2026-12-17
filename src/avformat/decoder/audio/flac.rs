// SPDX-License-Identifier: LGPL-2.1-or-later
//! FLAC 的公开按帧接口。每次发送只产生一个裸帧，STREAMINFO 放入 extradata。
//! 只编码交错 S16，按声道选择常量或原样子帧，保持可预测的内存和 CPU 开销。
use super::*;
use crate::hashes::{crc, table};
use rusty_flac::{FrameDecoder, StreamInfo};

const RATES: [u32; 12] = [
    0, 88200, 176400, 192000, 8000, 16000, 22050, 24000, 32000, 44100, 48000, 96000,
];

pub(super) struct Encoder {
    pub(super) block: usize,
    index: u32,
    code: u8,
    extra: Vec<u8>,
}

impl Encoder {
    pub(super) fn new(c: &mut CodecContext) -> Result<Self, i32> {
        let rate = c.sample_rate as u32;
        let (code, extra) = if let Some(i) = RATES.iter().position(|&r| r == rate) {
            (i as u8, vec![])
        } else if rate.is_multiple_of(1000) && rate <= 255000 {
            (12, vec![(rate / 1000) as u8])
        } else if let Ok(r) = u16::try_from(rate) {
            (13, r.to_be_bytes().to_vec())
        } else if rate.is_multiple_of(10) && rate <= 655350 {
            (14, ((rate / 10) as u16).to_be_bytes().to_vec())
        } else {
            return Err(EINVAL);
        };
        // 原版默认压缩等级以 105 毫秒为目标，向下选择标准块长。
        let block = match c.frame_size {
            0 => [
                256, 512, 576, 1024, 1152, 2048, 2304, 4096, 4608, 8192, 16384, 32768,
            ]
            .into_iter()
            .rev()
            .find(|&n| n <= rate * 105 / 1000)
            .unwrap_or(192) as usize,
            n @ 16..=65535 => n as usize,
            _ => return Err(EINVAL),
        };
        let mut info = [0u8; 34];
        info[..2].copy_from_slice(&(block as u16).to_be_bytes());
        info[2..4].copy_from_slice(&(block as u16).to_be_bytes());
        let packed =
            (u64::from(rate) << 44) | ((c.ch_layout.nb_channels as u64 - 1) << 41) | (15 << 36);
        info[10..18].copy_from_slice(&packed.to_be_bytes());
        let data = av_mallocz(info.len() + PADDING).cast::<u8>();
        if data.is_null() {
            return Err(ENOMEM);
        }
        // SAFETY: 新缓冲区足以容纳配置和零填充。旧地址由本上下文独占。
        unsafe {
            ptr::copy_nonoverlapping(info.as_ptr(), data, info.len());
            av_free(c.extradata.cast());
        }
        c.extradata = data;
        c.extradata_size = 34;
        c.frame_size = block as i32;
        c.bits_per_raw_sample = 16;
        Ok(Self {
            block,
            code,
            extra,
            index: 0,
        })
    }

    pub(super) fn packet(
        &mut self,
        data: &[u8],
        n: usize,
        channels: usize,
    ) -> Result<Vec<u8>, i32> {
        if self.index >= 1 << 31
            || !(1..=self.block).contains(&n)
            || !(1..=8).contains(&channels)
            || data.len() != n * channels * 2
        {
            return Err(EINVAL);
        }
        let mut out = Vec::new();
        out.try_reserve_exact(data.len() + 32).map_err(|_| ENOMEM)?;
        out.extend_from_slice(&[
            0xff,
            0xf8,
            0x70 | self.code,
            ((channels as u8 - 1) << 4) | 8,
        ]);
        // 固定块模式的帧序号按 FLAC 扩展 UTF-8 表示，不经过 Unicode 标量转换。
        let i = self.index;
        if i < 128 {
            out.push(i as u8);
        } else {
            let len = (32 - i.leading_zeros() - 2) / 5;
            out.push((0xff << (7 - len)) | ((i >> (6 * len)) as u8));
            for part in (0..len).rev() {
                out.push(0x80 | ((i >> (6 * part)) as u8 & 63));
            }
        }
        out.extend_from_slice(&((n - 1) as u16).to_be_bytes());
        out.extend_from_slice(&self.extra);
        out.push(crc(table(0).ok_or(INVALID)?, 0, &out) as u8);
        for k in 0..channels {
            let samples = data
                .chunks_exact(channels * 2)
                .map(|row| i16::from_ne_bytes([row[2 * k], row[2 * k + 1]]));
            let first = samples.clone().next().ok_or(EINVAL)?;
            if samples.clone().all(|x| x == first) {
                out.push(0);
                out.extend_from_slice(&first.to_be_bytes());
            } else {
                out.push(2);
                for value in samples {
                    out.extend_from_slice(&value.to_be_bytes());
                }
            }
        }
        let sum = crc(table(1).ok_or(INVALID)?, 0, &out) as u16;
        out.extend_from_slice(&sum.to_le_bytes());
        self.index += 1;
        Ok(out)
    }
}

// 裸帧可以没有 STREAMINFO。前置检查头部，CRC 和子帧交给同一 Rust 解码器处理。
pub(super) fn decode(data: &[u8], default_rate: i32, pts: i64) -> Result<Decoded, i32> {
    if data.len() < 8 || data[0] != 0xff || data[1] & 0xfe != 0xf8 {
        return Err(INVALID);
    }
    let channels = match data[3] >> 4 {
        v @ 0..=7 => v + 1,
        8..=10 => 2,
        _ => return Err(INVALID),
    };
    let depth = match (data[3] >> 1) & 7 {
        1 => 8,
        2 => 12,
        4 => 16,
        _ => return Err(ENOSYS),
    };
    let number = match data[4].leading_ones() {
        0 => 1,
        n @ 2..=7 => n as usize,
        _ => return Err(INVALID),
    };
    let offset = 4
        + number
        + match data[2] >> 4 {
            6 => 1,
            7 => 2,
            _ => 0,
        };
    let rate = match data[2] & 15 {
        0 => default_rate as u32,
        n @ 1..=11 => RATES[n as usize],
        12 => u32::from(*data.get(offset).ok_or(INVALID)?) * 1000,
        n @ 13..=14 => {
            let r = data.get(offset..offset + 2).ok_or(INVALID)?;
            u32::from(u16::from_be_bytes([r[0], r[1]])) * if n == 13 { 1 } else { 10 }
        }
        _ => return Err(INVALID),
    };
    if !(1..=655350).contains(&rate) {
        return Err(INVALID);
    }
    let info = StreamInfo {
        min_block_size: 16,
        max_block_size: 65535,
        min_frame_size: 0,
        max_frame_size: 0,
        sample_rate: rate,
        channels: u32::from(channels),
        bits_per_sample: depth,
        total_samples: 0,
        md5: [0; 16],
    };
    let mut decoder = FrameDecoder::new(info).map_err(|_| INVALID)?;
    let mut pcm: Vec<i16> = Vec::new();
    let (samples, used) = decoder
        .decode_frame_interleaved(data, &mut pcm)
        .map_err(|_| INVALID)?;
    if used != data.len()
        || !(1..=65535).contains(&samples)
        || pcm.len() != samples * channels as usize
    {
        return Err(INVALID);
    }
    Ok(Decoded {
        samples,
        rate: rate as i32,
        channels: i32::from(channels),
        format: 1,
        pts,
        bytes: pcm.into_iter().flat_map(i16::to_ne_bytes).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_number_boundaries_and_corrupt_packets() {
        let mut enc = Encoder {
            block: 16,
            index: 0,
            code: 13,
            extra: 11025_u16.to_be_bytes().to_vec(),
        };
        let pcm: Vec<_> = (0..16i16)
            .flat_map(|v| (v * 1000 - 8000).to_ne_bytes())
            .collect();
        for number in [
            0,
            127,
            128,
            2047,
            2048,
            65535,
            65536,
            1 << 21,
            1 << 26,
            i32::MAX as u32,
        ] {
            enc.index = number;
            let mut packet = enc.packet(&pcm, 16, 1).unwrap();
            let frame = decode(&packet, 0, 33).unwrap();
            assert_eq!((frame.rate, frame.samples, frame.pts), (11025, 16, 33));
            assert_eq!(frame.bytes, pcm);
            for end in 0..packet.len() {
                assert!(decode(&packet[..end], 0, 0).is_err());
            }
            packet[6] ^= 1;
            assert!(decode(&packet, 0, 0).is_err());
        }
        assert!(enc.packet(&pcm, 16, 1).is_err());
        enc.index = 0;
        assert!(enc.packet(&pcm, 17, 1).is_err());
        assert!(enc.packet(&pcm, 16, 0).is_err());
    }
}

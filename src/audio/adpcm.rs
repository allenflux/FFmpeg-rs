// SPDX-License-Identifier: LGPL-2.1-or-later
//! ADPCM 状态按解码器实例保留，平面和交错码字在写入 PCM 时统一交错。
//! 依据 FFmpeg libavcodec/adpcm.c、adpcm_data.c，Copyright (c) 2001-2003 The FFmpeg project，
//! 相关变体由 Zane van Iperen 等人实现。
use super::*;
use rff_core::Result as AvResult;

mod blocks;
mod input;
pub(crate) use input::{detect, open};

#[derive(Clone, Copy, PartialEq)]
enum Codec {
    Cunning,
    Alp,
    Apm,
    Apc,
    Ssi,
    Iss,
    Rad,
    Maxis,
    Sb2,
    Sb3,
    Sb4,
    Argo,
    Oki,
    Ct,
    Afc,
    Dtk,
    Citrix,
    Sanyo,
}

impl Codec {
    fn name(self) -> &'static str {
        match self {
            Self::Cunning => "adpcm_ima_cunning",
            Self::Alp => "adpcm_ima_alp",
            Self::Apm => "adpcm_ima_apm",
            Self::Apc => "adpcm_ima_apc",
            Self::Ssi => "adpcm_ima_ssi",
            Self::Iss => "adpcm_ima_iss",
            Self::Rad => "adpcm_ima_rad",
            Self::Maxis => "adpcm_ea_maxis_xa",
            Self::Sb2 => "adpcm_sbpro_2",
            Self::Sb3 => "adpcm_sbpro_3",
            Self::Sb4 => "adpcm_sbpro_4",
            Self::Argo => "adpcm_argo",
            Self::Oki => "adpcm_ima_oki",
            Self::Afc => "adpcm_afc",
            Self::Dtk => "adpcm_dtk",
            Self::Ct => "adpcm_ct",
            Self::Citrix => "adpcm_ima_citrix",
            Self::Sanyo => "adpcm_sanyo",
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Channel {
    predictor: i32,
    index: usize,
    step: i32,
    previous: i32,
}

const STEP: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];
const CUNNING: [i32; 61] = [
    1, 1, 1, 1, 2, 2, 3, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 32, 40, 48, 56, 64, 80, 96,
    112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 640, 768, 896, 1024, 1280, 1536, 1792, 2048,
    2560, 3072, 3584, 4096, 5120, 6144, 7168, 8192, 10240, 12288, 14336, 16384, 20480, 24576,
    28672, 0,
];

impl Channel {
    fn expand(&mut self, codec: Codec, code: u8) -> i16 {
        if codec == Codec::Ct {
            let amp = i32::from(code & 7);
            let d = ((2 * amp + 1) * self.step) >> 3;
            self.predictor = (((self.predictor * 254) >> 8) + if code & 8 == 0 { d } else { -d })
                .clamp(-32768, 32767);
            self.step = (([230, 230, 230, 230, 307, 409, 512, 614][amp as usize] * self.step) >> 8)
                .clamp(511, 32767);
            return self.predictor as i16;
        }
        if codec == Codec::Oki {
            let amp = i32::from(code & 7);
            // OKI 的步长从标准表第 8 项开始，首项从 16 起，末项为 1552。
            let step = STEP[self.index + 8];
            self.index = (self.index as i32 + [-1, -1, -1, -1, 2, 4, 6, 8][amp as usize])
                .clamp(0, 48) as usize;
            let d = ((2 * amp + 1) * step) >> 3;
            self.predictor =
                (self.predictor + if code & 8 == 0 { d } else { -d }).clamp(-2048, 2047);
            return (self.predictor * 16) as i16;
        }
        let delta = if codec == Codec::Cunning {
            let signed = (i32::from(code) ^ 8) - 8;
            let step = CUNNING[self.index];
            let change = [-1, -1, -1, -1, 1, 2, 3, 4, -1][signed.unsigned_abs() as usize];
            self.index = (self.index as i32 + change).clamp(0, 60) as usize;
            step * signed
        } else {
            let level = i32::from(code & 7);
            let step = STEP[self.index];
            let change = [-1, -1, -1, -1, 2, 4, 6, 8][level as usize];
            self.index = (self.index as i32 + change).clamp(0, 88) as usize;
            let amount = match codec {
                Codec::Alp => (level * step) >> 2,
                Codec::Apc | Codec::Iss | Codec::Rad => ((level * 2 + 1) * step) >> 3,
                // QuickTime 风格的逐项右移不能合并为一次乘法，低位截断不同。
                _ => {
                    (step >> 3)
                        + (level & 1) * (step >> 2)
                        + ((level >> 1) & 1) * (step >> 1)
                        + (level >> 2) * step
                }
            };
            if code & 8 != 0 { -amount } else { amount }
        };
        self.predictor = (self.predictor + delta).clamp(-32768, 32767);
        self.predictor as i16
    }
}

struct Adpcm {
    codec: Codec,
    channels: u16,
    rate: u32,
    state: [Channel; 2],
    pending: Option<AudioFrame>,
    first: bool,
    bits: usize,
}

pub(super) fn decoder(stream: &Stream) -> Result<Option<Box<dyn Decoder>>, String> {
    if stream.codec_id != CodecId::None {
        return Ok(None);
    }
    let Some(codec) = [
        Codec::Cunning,
        Codec::Alp,
        Codec::Apm,
        Codec::Apc,
        Codec::Ssi,
        Codec::Iss,
        Codec::Rad,
        Codec::Maxis,
        Codec::Sb2,
        Codec::Sb3,
        Codec::Sb4,
        Codec::Argo,
        Codec::Oki,
        Codec::Afc,
        Codec::Dtk,
        Codec::Ct,
        Codec::Sanyo,
        Codec::Citrix,
    ]
    .into_iter()
    .find(|c| Some(c.name()) == stream.codec_string.as_deref()) else {
        return Ok(None);
    };
    if !(1..=2).contains(&stream.channels) {
        return Err("ADPCM 声道数无效".into());
    }
    let mut state = [Channel::default(); 2];
    let param = |offset: usize| -> Result<i32, String> {
        let b = stream
            .extradata
            .get(offset..offset + 4)
            .ok_or("ADPCM 初始状态缺失")?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    for (i, s) in state.iter_mut().enumerate() {
        match codec {
            Codec::Apm => {
                let offset = if i == 0 { 16 } else { 4 };
                s.predictor = param(offset)?.clamp(-262144, 262143);
                s.index = param(offset + 4)?.clamp(0, 88) as usize;
            }
            Codec::Ct => s.step = 511,
            Codec::Apc => s.predictor = param(i * 4)?.clamp(-262144, 262143),
            _ => {}
        }
    }
    Ok(Some(Box::new(Adpcm {
        codec,
        channels: stream.channels,
        rate: stream.sample_rate,
        state,
        pending: None,
        first: true,
        bits: usize::from(stream.extradata.first().copied().unwrap_or(0)),
    })))
}

impl Decoder for Adpcm {
    fn send_packet(&mut self, packet: &Packet) -> AvResult<()> {
        if self.pending.is_some() {
            return Err(Error::Again);
        }
        let channels = usize::from(self.channels);
        let data = &packet.data;
        if data.is_empty()
            || data.len() > (crate::limits::memory_bytes() / 128).min(65536)
            || matches!(self.codec, Codec::Cunning | Codec::Apm | Codec::Alp)
                && !data.len().is_multiple_of(channels)
        {
            return Err(Error::invalid("ADPCM 包大小或声道对齐无效"));
        }
        let mut pcm = Vec::new();
        pcm.try_reserve_exact(data.len() * 8)
            .map_err(|_| Error::invalid("无法分配 ADPCM 解码帧"))?;
        match self.codec {
            Codec::Sb2 | Codec::Sb3 | Codec::Sb4 => self.creative(data, &mut pcm)?,
            Codec::Afc => self.afc(data, &mut pcm)?,
            Codec::Dtk => self.dtk(data, &mut pcm)?,
            Codec::Argo => self.argo(data, &mut pcm)?,
            Codec::Iss | Codec::Rad => self.ima_block(data, &mut pcm)?,
            Codec::Maxis => self.maxis(data, &mut pcm)?,
            Codec::Sanyo | Codec::Citrix => self.wave(data, &mut pcm)?,
            _ => {
                let samples = data.len() * 2 / channels;

                for t in 0..samples {
                    for ch in 0..channels {
                        let (pos, shift) = match self.codec {
                            Codec::Cunning => ((ch * samples + t) / 2, (t & 1) * 4),
                            Codec::Alp | Codec::Apm => ((t / 2) * channels + ch, 4 - (t & 1) * 4),
                            _ => {
                                let i = t * channels + ch;
                                (i / 2, 4 - (i & 1) * 4)
                            }
                        };
                        let value = self.state[ch].expand(self.codec, (data[pos] >> shift) & 15);
                        pcm.extend_from_slice(&value.to_le_bytes());
                    }
                }
            }
        }
        let samples = pcm.len() / (channels * 2);
        self.first = false;
        self.pending = Some(AudioFrame {
            sample_rate: self.rate,
            channels: self.channels,
            format: SampleFormat::S16,
            samples,
            planes: vec![pcm],
            pts: packet.pts,
        });
        Ok(())
    }
    fn receive_frame(&mut self) -> AvResult<Frame> {
        self.pending.take().map(Frame::Audio).ok_or(Error::Again)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(codec: Codec, channels: u16, bits: u8, packets: &[&[u8]]) -> AvResult<Vec<i16>> {
        let mut s = Stream::new(0, CodecId::None);
        s.codec_string = Some(codec.name().into());
        s.channels = channels;
        s.sample_rate = 8000;
        s.extradata = vec![bits];
        let mut decoder = decoder(&s).unwrap().unwrap();
        let mut samples = Vec::new();
        for data in packets {
            let pkt = Packet::from_data(0, data.to_vec());
            decoder.send_packet(&pkt)?;
            let Frame::Audio(frame) = decoder.receive_frame()? else {
                panic!("期望音频帧")
            };
            assert_eq!(
                frame.planes[0].len(),
                frame.samples * usize::from(channels) * 2
            );
            samples.extend(
                frame.planes[0]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(i16::from_le_bytes),
            );
        }
        Ok(samples)
    }

    #[test]
    fn independent_channels_and_packet_continuity() {
        let combined = decode(Codec::Cunning, 2, 4, &[&[0x21, 0x12, 0xfe, 0x00]]).unwrap();
        assert_eq!(combined, [1, -2, 3, -3, 5, -3, 6, -3]);
        assert_eq!(
            decode(Codec::Cunning, 2, 4, &[&[0x21, 0xfe], &[0x12, 0]]).unwrap(),
            combined
        );
        for codec in [
            Codec::Sb2,
            Codec::Sb3,
            Codec::Sb4,
            Codec::Ssi,
            Codec::Ct,
            Codec::Oki,
            Codec::Alp,
        ] {
            let joined = decode(codec, 1, 4, &[&[0x81, 0x73, 0xab, 0x5f]]).unwrap();
            assert_eq!(
                joined,
                decode(codec, 1, 4, &[&[0x81, 0x73], &[0xab, 0x5f]]).unwrap()
            );
        }
    }

    #[test]
    fn gamecube_predictors_carry_between_complete_blocks() {
        for (codec, channels, size) in [(Codec::Dtk, 2, 32), (Codec::Afc, 1, 9)] {
            let mut block = vec![0x76; size];
            block[..2].fill(0x21);
            let two = block.repeat(2);
            assert_eq!(
                decode(codec, channels, 4, &[&block, &block]).unwrap(),
                decode(codec, channels, 4, &[&two]).unwrap()
            );
            for n in 0..size {
                assert!(decode(codec, channels, 4, &[&block[..n]]).is_err());
            }
        }
    }

    #[test]
    fn block_boundaries_and_invalid_predictor_indexes() {
        for codec in [
            Codec::Argo,
            Codec::Maxis,
            Codec::Sanyo,
            Codec::Citrix,
            Codec::Rad,
            Codec::Iss,
        ] {
            assert!(decode(codec, 2, 4, &[&[1, 2, 3]]).is_err());
        }
        assert!(decode(Codec::Citrix, 1, 2, &[&[0, 0, 89, 0, 1]]).is_err());
        assert!(decode(Codec::Rad, 1, 4, &[&[0xff, 0xff, 0, 0, 1]]).is_err());
        assert!(decode(Codec::Iss, 1, 4, &[&[0, 0, 0xff, 0xff, 1]]).is_err());
        assert!(decode(Codec::Cunning, 2, 4, &[&[1, 2, 3]]).is_err());
        assert!(decode(Codec::Sb4, 1, 4, &[&[]]).is_err());
    }

    #[test]
    fn short_and_inconsistent_headers() {
        let mut b=*b"RIFF\xff\xff\xff\xffWAVEfmt \xff\xff\xff\xff\x17\0\x01\0\x11\x2b\0\0\x88\x15\0\0\x01\0\x04\0";
        for n in 0..=b.len() {
            assert_eq!(detect(None, &b[..n]), None);
        }
        b[16..20].copy_from_slice(&16u32.to_le_bytes());
        assert_eq!(detect(None, &b), Some("wav"));
        assert_eq!(detect(Some("mp4"), &b), None);
        assert_eq!(detect(Some("apc"), b"KVAG"), None);
    }
}

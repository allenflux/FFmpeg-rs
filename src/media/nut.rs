// SPDX-License-Identifier: LGPL-2.1-or-later
//! NUT v3 单轨裸视频或 PCM 输出。按 libavformat/nutenc.c 的帧码规则生成包头，
//! 逐包写出图像，只保留同步点位置和时间戳，支持不可寻址的管道和摘要协议。
use super::*;
pub(super) mod pcm;
use crate::convert::pixels::Format;
use crate::hashes::{crc, table};
use rff_core::Result as AvResult;

const MAIN: u64 = 0x4e4d7a561f5f04ad;
const STREAM: u64 = 0x4e5311405bf2f9db;
const INFO: u64 = 0x4e49ab68b596ba78;
const SYNC: u64 = 0x4e4be4adeeca4569;
const INDEX: u64 = 0x4e58dd672f23e64e;
const MAX_DISTANCE: u64 = 32767;
const KEY: u64 = 1;
const PTS: u64 = 8;
const SIZE: u64 = 32;
const CHECKSUM: u64 = 64;
const CODED: u64 = 4096;
const INVALID: u64 = 8192;

fn vlen(n: u64) -> u32 {
    (64 - n.leading_zeros()).div_ceil(7).max(1)
}
fn put(b: &mut Vec<u8>, n: u64) {
    for shift in (1..vlen(n)).rev() {
        b.push(128 | (n >> (7 * shift)) as u8);
    }
    b.push((n & 127) as u8);
}
fn fields(b: &mut Vec<u8>, values: &[u64]) {
    for &value in values {
        put(b, value);
    }
}
fn string(b: &mut Vec<u8>, text: &[u8]) {
    put(b, text.len() as u64);
    b.extend_from_slice(text);
}
fn entry(b: &mut Vec<u8>, name: &str, value: &str) {
    string(b, name.as_bytes());
    put(b, 2); // 有符号数 -1 表示 UTF-8 字符串。
    string(b, value.as_bytes());
}

// 每条记录只写与上一条不同的字段。保留 0、255 和 'N'，为普通帧分配 249 个余数码。
fn frame_codes(b: &mut Vec<u8>, step: u64, audio: Option<usize>) {
    let invalid = [INVALID, 6, 0, 0, 0, 0, 0, 1];
    fields(b, &invalid);
    fields(b, &[CODED, 2, 1, 1]);
    fields(b, &[SIZE | PTS, 1, 0]);
    fields(b, &[KEY | SIZE | PTS, 0]);
    if let Some(align) = audio {
        // 音频预留四个帧码，分别预测零或一个采样点的时间增量和两种块大小。
        for delta in [0, 1] {
            fields(b, &[KEY, 4, delta, align as u64 + 2, 0, align as u64]);
        }
        fields(b, &[KEY | SIZE, 2, 1, 246]);
    } else {
        fields(b, &[KEY | SIZE, 1, 2 * step - 1]);
        fields(b, &[SIZE, 2, 2 * step - 1, 249]);
    }
    fields(b, &invalid);
    // NUT 的公共前缀表，与帧数据本身无关。
    let prefixes: [&[u8]; 6] = [
        &[0, 0, 1],
        &[0, 0, 1, 182],
        &[255, 250],
        &[255, 251],
        &[255, 252],
        &[255, 253],
    ];
    put(b, prefixes.len() as u64);
    for prefix in prefixes {
        string(b, prefix);
    }
}

#[derive(Clone, Copy)]
enum Track {
    Video(Format),
    Audio(pcm::Spec),
}

pub(super) struct Writer {
    writer: rff_format::Output,
    crc: &'static [u32],
    track: Track,
    exact: bool,
    metadata: Vec<(String, String)>,
    frame_bytes: usize,
    pos: u64,
    step: u64,
    shift: u8,
    last: u64,
    index: Vec<(u64, u64)>,
}

impl Writer {
    pub fn new(writer: rff_format::Output, job: &Job) -> Result<Self> {
        let track = if let Some(spec) = job.audio.as_deref().and_then(pcm::Spec::parse) {
            Track::Audio(spec)
        } else {
            Track::Video(Format::parse(
                job.output_pixel_format
                    .as_deref()
                    .ok_or("NUT 需要指定裸视频像素格式")?,
            )?)
        };
        Ok(Self {
            writer,
            crc: table(3).ok_or("无法初始化 NUT 校验表")?,
            track,
            exact: job.bitexact,
            metadata: job
                .metadata
                .iter()
                .filter(|(k, _)| !k.eq_ignore_ascii_case("encoder"))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
            frame_bytes: 0,
            pos: 0,
            step: 1,
            shift: 14,
            last: 0,
            index: vec![],
        })
    }
    fn global_info(&mut self) -> AvResult<()> {
        let mut info = vec![0, 0, 0, 0];
        put(
            &mut info,
            self.metadata.len() as u64 + u64::from(!self.exact),
        );
        for (key, value) in &self.metadata {
            entry(&mut info, key, value);
        }
        if !self.exact {
            entry(&mut info, "encoder", "Lavf63.21.102");
        }
        self.block(INFO, &info)
    }
    fn write(&mut self, data: &[u8]) -> AvResult<()> {
        self.writer.write_all(data)?;
        self.pos += data.len() as u64;
        Ok(())
    }
    fn block(&mut self, code: u64, body: &[u8]) -> AvResult<()> {
        let size = body.len() as u64 + 4;
        let mut prefix = code.to_be_bytes().to_vec();
        put(&mut prefix, size);
        if size > 4096 {
            prefix.extend_from_slice(&crc(self.crc, 0, &prefix).to_le_bytes());
        }
        self.write(&prefix)?;
        self.write(body)?;
        self.write(&crc(self.crc, 0, body).to_le_bytes())
    }
}
impl Muxer for Writer {
    fn write_header(&mut self, streams: &[Stream]) -> AvResult<()> {
        let [s] = streams else {
            return Err(Error::unsupported("NUT 暂时只支持单轨输出"));
        };
        let fmt = match self.track {
            Track::Video(fmt) => fmt,
            Track::Audio(spec) => {
                if s.codec_id != CodecId::Pcm
                    || s.channels == 0
                    || s.sample_rate == 0
                    || s.sample_format != Some(spec.format())
                {
                    return Err(Error::invalid("NUT PCM 输出格式或采样参数不匹配"));
                }
                self.frame_bytes = usize::from(s.channels) * spec.width();
                self.shift = if s.sample_rate <= 1000 { 7 } else { 14 };
                let rate = u64::from(s.sample_rate);
                let mut body = Vec::new();
                fields(&mut body, &[3, 1, MAX_DISTANCE, 1, 1, rate]);
                frame_codes(&mut body, 1, Some(self.frame_bytes));
                let mut data = vec![0, 1, 4];
                data.extend_from_slice(&spec.tag);
                fields(
                    &mut data,
                    &[
                        0,
                        u64::from(self.shift),
                        rate,
                        0,
                        0,
                        0,
                        rate,
                        1,
                        u64::from(s.channels),
                    ],
                );
                let mut info = vec![1, 0, 0, 0, 1];
                let version = if self.exact { "Lavc" } else { "Lavc63.31.101" };
                entry(&mut info, "encoder", &format!("{version} {}", spec.name()));
                self.write(b"nut/multimedia container\0")?;
                self.block(MAIN, &body)?;
                self.block(STREAM, &data)?;
                self.global_info()?;
                return self.block(INFO, &info);
            }
        };
        if s.codec_id != CodecId::RawVideo || s.time_base.num <= 0 || s.time_base.den <= 0 {
            return Err(Error::unsupported("NUT 需要裸视频及有效的帧周期"));
        }
        self.frame_bytes = fmt
            .bytes((s.width as usize, s.height as usize))
            .map_err(|_| Error::invalid("无效的裸视频尺寸"))?;
        let (mut num, mut den) = (s.time_base.num as u64, s.time_base.den as u64);
        for factor in [2, 3, 5, 7, 9, 11, 13] {
            while den / num < 48000 && num.is_multiple_of(factor) {
                num /= factor;
                self.step *= factor;
            }
        }
        while den / num < 48000 && den < 1 << 24 {
            den *= 2;
            self.step *= 2;
        }
        if self.step > i16::MAX as u64 {
            return Err(Error::unsupported("NUT 帧周期超出帧码范围"));
        }
        self.shift = if 1000 * num >= den { 7 } else { 14 };
        self.write(b"nut/multimedia container\0")?;
        let mut body = vec![];
        fields(&mut body, &[3, 1, MAX_DISTANCE, 1, num, den]);
        frame_codes(&mut body, self.step, None);
        self.block(MAIN, &body)?;

        let mut video = vec![0, 0, 4];
        // 无专用标签时沿用原版 ff_nut_video_tags 中第一个裸视频标签。
        let tag = fmt.codec_tag();
        video.extend_from_slice(&if tag == 0 {
            *b"RGB\x0f"
        } else {
            tag.to_le_bytes()
        });
        let (aw, ah) = s
            .pixel_aspect
            .filter(|&(a, b)| a > 0 && b > 0)
            .unwrap_or((0, 0));
        fields(
            &mut video,
            &[
                0,
                self.shift as u64,
                (den / num).max(1),
                0,
                0,
                0,
                s.width as u64,
                s.height as u64,
                aw as u64,
                ah as u64,
                0,
            ],
        );
        self.block(STREAM, &video)?;
        self.global_info()?;
        let mut stream = vec![1, 0, 0, 0, 2];
        entry(
            &mut stream,
            "encoder",
            if self.exact {
                "Lavc rawvideo"
            } else {
                "Lavc63.31.101 rawvideo"
            },
        );
        entry(
            &mut stream,
            "r_frame_rate",
            &format!("{}/{}", s.time_base.den, s.time_base.num),
        );
        self.block(INFO, &stream)
    }

    fn write_packet(&mut self, p: &Packet) -> AvResult<()> {
        if p.stream_index != 0
            || !p.flags.keyframe
            || self.frame_bytes == 0
            || match self.track {
                Track::Video(_) => p.data.len() != self.frame_bytes,
                Track::Audio(_) => {
                    p.data.is_empty() || !p.data.len().is_multiple_of(self.frame_bytes)
                }
            }
            || p.pts != p.dts
        {
            return Err(Error::invalid("NUT 帧大小、顺序或关键帧标记无效"));
        }
        let pts = p
            .pts
            .and_then(|v| u64::try_from(v).ok())
            .and_then(|v| v.checked_mul(self.step))
            .filter(|&v| v <= i64::MAX as u64 && (self.index.is_empty() || v > self.last))
            .ok_or_else(|| Error::invalid("无效的 NUT 时间戳"))?;
        let size = p.data.len() as u64;
        let previous = self.index.last().map(|v| v.0);
        let sync = previous.is_none_or(|pos| self.pos - pos + size + 30 >= MAX_DISTANCE);
        if sync {
            // 同步点记录位置和时间。写尾索引时还需临时编码一份，限制两份总预算。
            if self.index.len() >= limits::memory_bytes() / 64 / 64 {
                return Err(Error::invalid("NUT 同步点索引超出内存预算"));
            }
            let mut body = vec![];
            fields(
                &mut body,
                &[pts, previous.map_or(0, |v| (self.pos - v) >> 4)],
            );
            self.index.push((self.pos, pts));
            self.block(SYNC, &body)?;
            self.last = pts;
        }
        let delta = pts - self.last;
        let period = 1u64 << self.shift;
        let coded = if delta <= period / 2 {
            pts % period
        } else {
            pts + period
        };
        let mut header = vec![];
        if size > 2 * MAX_DISTANCE {
            // 大帧需要保护帧头，只有转义码允许附加 CRC。
            header.push(1);
            put(&mut header, KEY | SIZE | CHECKSUM | PTS);
            put(&mut header, coded);
            put(&mut header, size);
            header.extend_from_slice(&crc(self.crc, 0, &header).to_le_bytes());
        } else if matches!(self.track, Track::Audio(_))
            && size == self.frame_bytes as u64
            && delta <= 1
        {
            header.push(4 + 2 * delta as u8);
        } else if matches!(self.track, Track::Video(_)) && delta == self.step {
            header.push(4);
            put(&mut header, size);
        } else {
            header.push(3);
            put(&mut header, coded);
            put(&mut header, size);
        }
        self.write(&header)?;
        match self.track {
            Track::Video(_) => self.write(&p.data)?,
            Track::Audio(spec) => self.write(&spec.convert(&p.data, self.frame_bytes, true)?)?,
        }
        self.last = pts;
        Ok(())
    }

    fn write_trailer(&mut self) -> AvResult<()> {
        if !self.index.is_empty() {
            let n = self.index.len();
            let mut body = vec![];
            fields(&mut body, &[self.last, n as u64]);
            let mut previous = 0;
            for &(pos, _) in &self.index {
                put(&mut body, (pos >> 4) - previous);
                previous = pos >> 4;
            }
            // 第一个同步点没有前导关键帧。其余点各包含前一个区间的第一帧。
            if n == 1 {
                put(&mut body, 3);
            } else {
                put(&mut body, 5);
                let mut previous = 0;
                for (i, &(_, pts)) in self.index[..n - 1].iter().enumerate() {
                    if i == 1 {
                        put(&mut body, if n == 3 { 1 } else { 3 + 4 * (n as u64 - 2) });
                    }
                    put(&mut body, pts + 1 - previous);
                    previous = pts + 1;
                }
            }
            let size = body.len() as u64 + 12;
            let total = 8 + vlen(size) as u64 + 4 * u64::from(size > 4096) + size;
            body.extend_from_slice(&total.to_be_bytes());
            self.block(INDEX, &body)?;
        }
        self.writer.flush()?;
        Ok(())
    }
}

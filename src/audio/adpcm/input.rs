// SPDX-License-Identifier: LGPL-2.1-or-later
//! 音效容器的有界读包，依据 FFmpeg libavformat/pp_bnk.c、alp.c、apm.c、kvag.c、apc.c。
//! Copyright (c) 2020 Zane van Iperen，2007 Anssi Hannula。
//! 分块读取参考 iss.c、rsd.c、xa.c、argo_asf.c、voc_packet.c、astdec.c、adp.c 和 wavdec.c，
//! Copyright (c) 2008 Jaikrishnan Menon、Robert Marston，2013 James Almer 等。
use super::Codec;
use crate::{media::Result, options::Job};
use rff_core::{CodecId, Error, MediaType, Packet, Rational, Result as AvResult, SampleFormat};
use rff_format::{Demuxer, Stream};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
};

fn word(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}
fn short(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

// DTK 没有魔数。除了每个块重复的头，至少要求两次预测参数发生变化，
// 避免把纯零 PCM 或文件对齐填充当作 ADP。
fn adp_probe(b: &[u8]) -> bool {
    let mut changes = 0;
    let mut last = 0;
    for block in b.chunks(32).filter(|p| p.len() >= 4) {
        if block[..2] != block[2..4] {
            return false;
        }
        if block[0] != last {
            changes += 1;
        }
        last = block[0];
    }
    changes > 1
}

pub(crate) fn detect(force: Option<&str>, b: &[u8]) -> Option<&'static str> {
    let fmt = if b.len() >= 64 && b.starts_with(b"STRM") && b[8..12] == [0, 0, 0, 16] {
        "ast"
    } else if b.starts_with(b"IMA_ADPCM_Sound ") {
        "iss"
    } else if b.len() >= 20
        && b.starts_with(b"RSD")
        && (b'2'..=b'6').contains(&b[3])
        && &b[4..8] == b"RADP"
    {
        "rsd"
    } else if b.len() >= 24
        && matches!(&b[..4], b"XA\0\0" | b"XAI\0" | b"XAJ\0")
        && (4..=32).contains(&short(b, 22))
    {
        "xa"
    } else if b.len() >= 24
        && b.starts_with(b"ASF\0")
        && matches!((short(b, 4), short(b, 6)), (1, 1 | 2) | (2, 1))
    {
        "argo_asf"
    } else if b.len() >= 26 && b.starts_with(b"Creative Voice File\x1a") {
        "voc"
    } else if b.len() >= 36
        && b.starts_with(b"RIFF")
        && &b[8..12] == b"WAVE"
        && wave_fmt(b).is_some_and(|h| matches!(short(h, 0), 0x17 | 0x200 | 0x125 | 0x400))
    {
        "wav"
    } else if b.starts_with(b"KVAG") {
        "kvag"
    } else if b.starts_with(b"CRYO_APC") {
        "apc"
    } else if b.len() >= 14 && b.starts_with(b"ALP ") && &b[8..14] == b"ADPCM\0" {
        "alp"
    } else if b.len() >= 100
        && short(b, 0) == 0x2000
        && &b[20..24] == b"vs12"
        && &b[96..100] == b"DATA"
    {
        "apm"
    } else if b.len() >= 40
        && (force == Some("pp_bnk") || matches!(word(b, 4), 5512 | 11025 | 22050 | 44100))
        && word(b, 4) == word(b, 28)
        && word(b, 8) == 1
        && word(b, 12) > 0
        && word(b, 16) <= 3
    {
        "pp_bnk"
    } else if b.len() >= 32 && (force == Some("adp") || adp_probe(b)) {
        "adp"
    } else {
        return None;
    };
    force.is_none_or(|name| name == fmt).then_some(fmt)
}

struct Track {
    offset: u64,
    declared: u64,
    available: u64,
    read: u64,
}

struct Reader {
    file: File,
    tracks: Vec<Track>,
    music: bool,
    streams: Vec<Stream>,
    next: usize,
    block: usize,
}

// 相邻两个等长的音乐轨道是独立存储的左右声道，其他轨道各自构成一条音频流。
// 音效库可能只有最后一段数据或最后一个头不完整，不能按声明长度一次性读取。
fn bank(file: &mut File, b: &[u8], len: u64) -> Result<(Vec<Track>, bool)> {
    let count = word(b, 12);
    if count == 0 || count > i32::MAX as u32 || word(b, 8) != 1 {
        return Err("音效库文件头无效".into());
    }
    let mut start = 20u64;
    let mut tracks = Vec::new();
    for _ in 0..count {
        if len.saturating_sub(start) < 20 {
            break;
        }
        if tracks.len() >= 1024 {
            return Err("音效库轨道过多".into());
        }
        file.seek(SeekFrom::Start(start))?;
        let mut h = [0; 20];
        file.read_exact(&mut h)?;
        if word(&h, 8) != word(b, 4) || word(&h, 12) != 1 || word(&h, 16) != 1 {
            return Err("音效库轨道参数无效".into());
        }
        start += 20;
        let declared = u64::from(word(&h, 4));
        tracks.push(Track {
            offset: start,
            declared,
            available: declared.min(len - start),
            read: 0,
        });
        start += declared;
    }
    if tracks.is_empty() {
        return Err("音效库没有完整的轨道头".into());
    }
    let music =
        word(b, 16) & 2 != 0 && tracks.len() == 2 && tracks[0].declared == tracks[1].declared;
    Ok((tracks, music))
}

pub(crate) fn open(mut file: File, job: &Job, fmt: &str, b: &[u8]) -> Result<Box<dyn Demuxer>> {
    if detect(Some(fmt), b).is_none() {
        return Err("音频格式与文件头不匹配".into());
    }
    let len = file.metadata()?.len();
    if matches!(
        fmt,
        "adp" | "ast" | "argo_asf" | "wav" | "voc" | "iss" | "rsd" | "xa"
    ) {
        return framed(file, job, fmt, b, len);
    }
    let mut extra = &[][..];
    let (codec, rate, mut channels, start) = match fmt {
        "pp_bnk" => (Codec::Cunning, word(b, 4), 1, 0),
        "kvag" if b.len() >= 14 => (Codec::Ssi, word(b, 8), 1 + u16::from(short(b, 12) != 0), 14),
        "apc" if b.len() >= 32 => {
            extra = &b[20..28];
            (Codec::Apc, word(b, 16), 1 + u16::from(word(b, 28) != 0), 32)
        }
        "apm" if word(b, 16) == 80 && short(b, 14) == 4 && word(b, 40) == 0 => {
            extra = &b[40..68];
            (Codec::Apm, word(b, 4), short(b, 2), 100)
        }
        "alp" if b.len() >= 16 => {
            let rate = match word(b, 4) {
                8 => 22050,
                12 if b.len() >= 20 && word(b, 16) <= 44100 => word(b, 16),
                _ => return Err("ALP 采样率或头尺寸无效".into()),
            };
            (
                Codec::Alp,
                rate,
                u16::from(b[15]),
                8 + u64::from(word(b, 4)),
            )
        }
        _ => return Err("无法解析 ADPCM 文件头".into()),
    };
    if !(1..=2).contains(&channels) || !(1..=768000).contains(&rate) || len < start {
        return Err("ADPCM 流参数无效".into());
    }
    let (tracks, music) = if codec == Codec::Cunning {
        bank(&mut file, b, len)?
    } else {
        (
            vec![Track {
                offset: start,
                declared: len - start,
                available: len - start,
                read: 0,
            }],
            false,
        )
    };
    if music {
        channels = 2;
    }
    let count = if music { 1 } else { tracks.len() };
    job.access.count(count)?;
    let mut streams = Vec::new();
    for (i, t) in tracks.iter().take(count).enumerate() {
        let mut s = Stream::new(i, CodecId::None);
        s.codec_string = Some(codec.name().to_owned());
        s.media_type = MediaType::Audio;
        s.sample_format = Some(SampleFormat::S16);
        s.time_base = Rational::new(1, rate as i32);
        s.sample_rate = rate;
        s.channels = channels;
        s.extradata = extra.to_vec();
        let samples = if music {
            t.available * 2
        } else {
            t.available.saturating_mul(2) / u64::from(channels)
        };
        s.duration = Some(samples.try_into()?);
        if samples == 0 {
            s.nb_frames = Some(0);
        }
        streams.push(s);
    }
    let block = 4096
        .min(job.access.alloc.unwrap_or(usize::MAX).saturating_sub(64) / if music { 2 } else { 1 })
        & !1;
    if block == 0 {
        return Err("ADPCM 包超出分配上限".into());
    }
    Ok(Box::new(Reader {
        file,
        tracks,
        music,
        streams,
        next: 0,
        block,
    }))
}

impl Demuxer for Reader {
    fn read_header(&mut self) -> AvResult<Vec<Stream>> {
        Ok(self.streams.clone())
    }
    fn read_packet(&mut self) -> AvResult<Packet> {
        for _ in 0..self.streams.len() {
            let idx = self.next;
            self.next = (idx + 1) % self.streams.len();
            let t = &self.tracks[idx];
            if t.read >= t.available {
                continue;
            }
            let size = (t.available - t.read).min(self.block as u64) as usize;
            let streams = if self.music { 2 } else { 1 };
            let pts = t.read;
            let mut data = vec![0; size * streams];
            for i in 0..streams {
                let track = &mut self.tracks[idx + i];
                if track.available - track.read < size as u64 {
                    return Err(Error::Eof);
                }
                self.file.seek(SeekFrom::Start(track.offset + track.read))?;
                self.file.read_exact(&mut data[i * size..(i + 1) * size])?;
                track.read += size as u64;
            }
            let stream = &self.streams[idx];
            let mul = if self.music || stream.channels == 1 {
                2
            } else {
                1
            };
            let mut packet = Packet::from_data(idx, data);
            packet.time_base = stream.time_base;
            packet.flags.keyframe = true;
            packet.pts = Some(pts as i64 * mul);
            packet.dts = packet.pts;
            packet.duration = size as i64 * mul;
            return Ok(packet);
        }
        Err(Error::Eof)
    }
}

// 按块跳过可能很大的 WAV 元数据，不将未经验证的长度用于分配。
fn wave_fmt(b: &[u8]) -> Option<&[u8]> {
    let mut at = 12usize;
    while let Some(h) = b.get(at..)?.get(..8) {
        let len = word(h, 4) as usize;
        at += 8;
        if &h[..4] == b"fmt " {
            return b.get(at..)?.get(..len).filter(|fmt| fmt.len() >= 16);
        }
        at = at.checked_add(len)?.checked_add(len & 1)?;
    }
    None
}

struct Framed {
    file: File,
    stream: Stream,
    codec: Codec,
    remaining: u64,
    block: usize,
    frames: usize,
    pts: i64,
    voc: bool,
}

fn framed(mut file: File, job: &Job, fmt: &str, b: &[u8], len: u64) -> Result<Box<dyn Demuxer>> {
    let mut extra = Vec::new();
    let (codec, rate, ch, start, declared, block, frames) = match fmt {
        "adp" => (Codec::Dtk, 48000, 2, 0, len, 1024, 896),
        "ast" => (
            Codec::Afc,
            word(b, 16).swap_bytes(),
            short(b, 12).swap_bytes(),
            64,
            len - 64,
            1,
            1,
        ),
        "iss" => {
            // 文件编号后常有一个零字节和空格，其他字段由单空格分隔。
            let mut rest = b;
            let mut fields = [&[][..]; 10];
            for token in &mut fields {
                let end = rest
                    .iter()
                    .position(|v| matches!(*v, 0 | 32))
                    .ok_or("ISS 字段缺失")?;
                *token = &rest[..end];
                rest = rest
                    .get(end + 1 + usize::from(rest[end] == 0)..)
                    .ok_or("ISS 字段截断")?;
            }
            let read = |i: usize| -> Result<i32> { Ok(std::str::from_utf8(fields[i])?.parse()?) };
            let block = usize::try_from(read(1)?)?;
            let ch = 1 + u16::from(read(4)? != 0);
            let divisor = read(6)?.max(1) as u32;
            if !(4 * usize::from(ch) + 1..=65536).contains(&block) {
                return Err("ISS 包尺寸无效".into());
            }
            (
                Codec::Iss,
                44100 / divisor,
                ch,
                (b.len() - rest.len()) as u64,
                len,
                block,
                block * 2 / usize::from(ch) - 8,
            )
        }
        "rsd" => {
            let ch = u16::try_from(word(b, 8))?;
            (
                Codec::Rad,
                word(b, 16),
                ch,
                2048,
                len,
                20 * usize::from(ch),
                32,
            )
        }
        "xa" => {
            let ch = short(b, 10);
            let block = 15 * usize::from(ch);
            let advertised = u64::from(word(b, 4));
            (
                Codec::Maxis,
                word(b, 12),
                ch,
                24,
                advertised.next_multiple_of(block.max(1) as u64),
                block,
                28,
            )
        }
        "argo_asf" => {
            let at = u64::from(word(b, 12));
            if at < 24 || word(b, 8) != 1 {
                return Err("不支持的 Argo ASF 数据块".into());
            }
            file.seek(SeekFrom::Start(at))?;
            let mut h = [0; 20];
            file.read_exact(&mut h)?;
            let flags = word(&h, 16);
            if word(&h, 4) != 32 || !matches!(flags, 13 | 15) {
                return Err("Argo ASF 图块无效".into());
            }
            let ch = 1 + u16::from(flags & 2 != 0);
            let align = 17 * usize::from(ch);
            let rate = if short(b, 4) == 1 && short(b, 6) == 1 {
                22050
            } else {
                u32::from(short(&h, 12))
            };
            (
                Codec::Argo,
                rate,
                ch,
                at + 20,
                u64::from(word(&h, 0)) * align as u64,
                32 * align,
                1024,
            )
        }
        "voc" => {
            let at = u64::from(short(b, 20));
            if at < 26 || short(b, 22).wrapping_add(short(b, 24)) != 0x1233 {
                return Err("VOC 版本或校验码错误".into());
            }
            file.seek(SeekFrom::Start(at))?;
            let mut h = [0; 6];
            file.read_exact(&mut h)?;
            let size = word(&h, 0) >> 8;
            if h[0] != 1 || size < 3 {
                return Err("VOC 缺少首段声音".into());
            }
            let (codec, spp) = match h[5] {
                1 => (Codec::Sb4, 2),
                2 => (Codec::Sb3, 3),
                3 => (Codec::Sb2, 4),
                _ => return Err("VOC 压缩类型未支持".into()),
            };
            let rate = 1000000 / (256 - u32::from(h[4]));
            (
                codec,
                rate,
                1,
                at + 6,
                u64::from(size - 2),
                2048,
                2048 * spp,
            )
        }
        "wav" => {
            let h = wave_fmt(b).ok_or("没有 WAV 格式块")?;
            let ch = short(h, 2);
            let rate = word(h, 4);
            let align = usize::from(short(h, 12));
            let bits = usize::from(short(h, 14));
            if !(1..=2).contains(&ch) || align == 0 {
                return Err("WAV 声道或对齐长度无效".into());
            }
            let n = usize::from(ch);
            let (codec, block, frames) = match short(h, 0) {
                0x17 | 0x200 if bits == 4 => {
                    let codec = if short(h, 0) == 0x17 {
                        Codec::Oki
                    } else {
                        Codec::Ct
                    };
                    let block = (1usize << ((rate / 10).max(1).ilog2())).clamp(1, 4096) * n / 2;
                    (codec, block, block * 2 / n)
                }
                0x125 if (3..=5).contains(&bits) && h.len() >= 20 && align > 4 * n => {
                    let count = usize::from(short(h, 18));
                    if short(h, 16) != 2 || count != (align - 4 * n) * 8 / (bits * n) {
                        return Err("Sanyo WAV 样本数不符".into());
                    }
                    extra.push(bits as u8);
                    (Codec::Sanyo, align, count)
                }
                0x400
                    if bits == 2
                        && align > 4 * n
                        && align.is_multiple_of(n)
                        && (n == 1 || align.is_multiple_of(8)) =>
                {
                    extra.push(bits as u8);
                    (Codec::Citrix, align, 1 + (align / n - 4) * 4)
                }
                _ => return Err("ADPCM WAV 参数无效".into()),
            };
            let mut pos = 12u64;
            let mut data = None;
            for _ in 0..65536 {
                file.seek(SeekFrom::Start(pos))?;
                let mut hdr = [0; 8];
                file.read_exact(&mut hdr)?;
                let bytes = u64::from(word(&hdr, 4));
                pos += 8;
                if &hdr[..4] == b"data" {
                    data = Some((pos, bytes));
                    break;
                }
                pos += bytes + (bytes & 1);
            }
            let (at, size) = data.ok_or("缺少 WAV 数据块")?;
            (codec, rate, ch, at, size, block, frames)
        }
        _ => return Err("无效的 ADPCM 容器".into()),
    };
    if !(1..=2).contains(&ch)
        || block == 0
        || frames == 0
        || start > len
        || !(1..=768000).contains(&rate)
    {
        return Err("ADPCM 块参数无效".into());
    }
    job.access.allocation(block + 64)?;
    let bytes = declared.min(len - start);
    let mut stream = Stream::new(0, CodecId::None);
    stream.codec_string = Some(codec.name().to_owned());
    stream.media_type = MediaType::Audio;
    stream.sample_format = Some(SampleFormat::S16);
    stream.sample_rate = rate;
    stream.channels = ch;
    stream.time_base = Rational::new(1, rate as i32);
    stream.extradata = extra;
    let voc = fmt == "voc";
    if codec == Codec::Afc {
        stream.duration = Some(i64::from(word(b, 20).swap_bytes()));
    } else if !voc {
        stream.duration = Some(i64::try_from(
            u128::from(bytes) * frames as u128 / block as u128,
        )?);
    }
    file.seek(SeekFrom::Start(start))?;
    Ok(Box::new(Framed {
        file,
        stream,
        codec,
        remaining: bytes,
        block: if codec == Codec::Afc {
            job.access
                .alloc
                .unwrap_or(usize::MAX)
                .saturating_sub(64)
                .min(65536)
        } else {
            block
        },
        frames,
        pts: 0,
        voc,
    }))
}

impl Demuxer for Framed {
    fn read_header(&mut self) -> AvResult<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> AvResult<Packet> {
        if self.remaining == 0 && self.voc {
            let mut h = [0; 4];
            if self.file.read(&mut h[..1])? == 0 || h[0] == 0 {
                return Err(Error::Eof);
            }
            self.file.read_exact(&mut h[1..])?;
            if h[0] != 2 || word(&h, 0) >> 8 == 0 {
                return Err(Error::invalid("不支持的 VOC 续块"));
            }
            self.remaining = u64::from(word(&h, 0) >> 8);
        }
        if self.remaining == 0 {
            return Err(Error::Eof);
        }
        let size = if self.codec == Codec::Afc {
            if self.remaining < 32 {
                return Err(Error::invalid("AST 块头截断"));
            }
            let mut h = [0u8; 32];
            self.file.read_exact(&mut h)?;
            self.remaining -= 32;
            let size = u64::from(word(&h, 4).swap_bytes()) * u64::from(self.stream.channels);
            if &h[..4] != b"BLCK" || size == 0 || size > self.block as u64 || size > self.remaining
            {
                return Err(Error::invalid("AST 数据块大小或类型无效"));
            }
            size as usize
        } else {
            self.remaining.min(self.block as u64) as usize
        };
        if (matches!(
            self.codec,
            Codec::Sanyo | Codec::Citrix | Codec::Iss | Codec::Rad | Codec::Maxis
        ) && size != self.block)
            || (self.codec == Codec::Argo && !size.is_multiple_of(self.block / 32))
        {
            return Err(Error::invalid("ADPCM 数据块截断"));
        }
        let mut data = vec![0; size];
        self.file.read_exact(&mut data)?;
        self.remaining -= size as u64;
        let mut p = Packet::from_data(0, data);
        p.flags.keyframe = true;
        p.pts = Some(self.pts);
        p.dts = p.pts;
        p.time_base = self.stream.time_base;
        p.duration = (size as u64 * self.frames as u64 / self.block as u64) as i64;
        if self.codec == Codec::Afc {
            p.duration = size as i64 / (9 * i64::from(self.stream.channels)) * 16;
        }
        if self.pts == 0 && self.voc {
            p.duration -= self.frames as i64 / self.block as i64 - 1;
        }
        self.pts = self
            .pts
            .checked_add(p.duration)
            .ok_or_else(|| Error::invalid("ADPCM 时间戳溢出"))?;
        Ok(p)
    }
}

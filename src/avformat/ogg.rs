// SPDX-License-Identifier: LGPL-2.1-or-later
//! Ogg 的包位置指向包起始页。支持单轨及链式 Ogg（Opus、FLAC、Vorbis）的解复用、
//! VorbisComment 元数据热更新与封装写出。Opus 的 granule 和预卷量始终使用 48 kHz 采样时基。
use super::*;
use crate::hashes::{crc, table};
use crate::probe::opus_samples;
use rff_core::{Dictionary, Packet as AudioPacket, Rational, Result as MediaResult};
use rff_format::{Muxer, Output};
use std::collections::{VecDeque, hash_map::RandomState};
use std::hash::BuildHasher;
use std::io::{Read as IoRead, Seek as IoSeek, Write};

const HZ: i64 = 48000;
pub(crate) const STRINGS: u64 = u64::MAX - 2;
pub(crate) const EXTRA: u64 = u64::MAX - 3;
pub(super) const PREROLL: i32 = 3840;
const MAX_SEGMENTS: usize = 255;

fn crc_table() -> MediaResult<&'static [u32; 1024]> {
    table(3).ok_or_else(|| Error::invalid("缺少 Ogg CRC 表"))
}

pub(super) fn skip(head: &[u8]) -> Option<u16> {
    if head.len() < 19 || !head.starts_with(b"OpusHead") || head[8] >= 16 || head[9] == 0 {
        return None;
    }
    Some(u16::from_le_bytes([head[10], head[11]]))
}

fn normalize_vorbis_key(key: &str) -> String {
    if key.eq_ignore_ascii_case("ALBUMARTIST") {
        "album_artist".to_owned()
    } else if key.eq_ignore_ascii_case("TRACKNUMBER") {
        "track".to_owned()
    } else if key.eq_ignore_ascii_case("DISCNUMBER") {
        "disc".to_owned()
    } else if key.eq_ignore_ascii_case("DESCRIPTION") {
        "comment".to_owned()
    } else {
        key.to_owned()
    }
}

fn parse_vorbis_comments(data: &[u8]) -> Option<Vec<(String, String)>> {
    if data.len() < 8 {
        return None;
    }
    let vendor_len = u32::from_le_bytes(data[..4].try_into().ok()?) as usize;
    let rest = data.get(4usize.checked_add(vendor_len)?..)?;
    if rest.len() < 4 {
        return None;
    }
    let count = u32::from_le_bytes(rest[..4].try_into().ok()?) as usize;
    let mut cursor = &rest[4..];
    let mut out: Vec<(String, String)> = Vec::new();
    for _ in 0..count.min(4096) {
        if cursor.len() < 4 {
            break;
        }
        let len = u32::from_le_bytes(cursor[..4].try_into().ok()?) as usize;
        let Some(entry) = cursor.get(4..4usize.checked_add(len)?) else {
            break;
        };
        cursor = &cursor[4 + len..];
        let Some(eq) = entry.iter().position(|&b| b == b'=') else {
            continue;
        };
        let key_bytes = &entry[..eq];
        let val_bytes = &entry[eq + 1..];
        if key_bytes.is_empty() || val_bytes.is_empty() {
            continue;
        }
        let Ok(key_raw) = std::str::from_utf8(key_bytes) else {
            continue;
        };
        let Ok(val) = std::str::from_utf8(val_bytes) else {
            continue;
        };
        if key_raw.eq_ignore_ascii_case("METADATA_BLOCK_PICTURE") {
            continue;
        }
        let key = normalize_vorbis_key(key_raw);
        if let Some((_, existing)) = out.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(&key)) {
            existing.push(';');
            existing.push_str(val);
        } else {
            out.push((key, val.to_owned()));
        }
    }
    Some(out)
}

fn encode_vorbis_comments(
    vendor: &[u8],
    comments: &[(String, String)],
    limit: usize,
    out: &mut Vec<u8>,
) -> MediaResult<()> {
    out.extend((vendor.len() as u32).to_le_bytes());
    out.extend_from_slice(vendor);
    out.extend((comments.len() as u32).to_le_bytes());
    for (key, value) in comments {
        let len = key.len().saturating_add(1).saturating_add(value.len());
        if out.len().saturating_add(4).saturating_add(len) >= limit {
            return Err(Error::invalid("VorbisComment 过长"));
        }
        out.extend((len as u32).to_le_bytes());
        out.extend_from_slice(key.as_bytes());
        out.push(b'=');
        out.extend_from_slice(value.as_bytes());
    }
    Ok(())
}

fn parse_ogg_flac_head(pkt: &[u8]) -> Option<(Vec<u8>, u32, u16)> {
    if pkt.len() < 51 || !pkt.starts_with(b"\x7fFLAC") || pkt[5] != 1 || &pkt[9..13] != b"fLaC" {
        return None;
    }
    let hdr = u32::from_be_bytes(pkt[13..17].try_into().ok()?);
    if (hdr & 0x7fff_ffff) != 34 {
        return None;
    }
    let info = &pkt[17..51];
    let rate =
        (u32::from(info[10]) << 12) | (u32::from(info[11]) << 4) | (u32::from(info[12]) >> 4);
    let channels = u16::from((info[12] >> 1) & 7) + 1;
    if rate == 0 || !(1..=8).contains(&channels) {
        return None;
    }
    Some((info.to_vec(), rate, channels))
}

fn flac_streaminfo(extra: &[u8]) -> Option<&[u8]> {
    if extra.len() == 34 {
        return Some(extra);
    }
    let mut rest = extra.strip_prefix(b"fLaC")?;
    while rest.len() >= 4 {
        let (hdr, body) = rest.split_at(4);
        let len = ((hdr[1] as usize) << 16) | ((hdr[2] as usize) << 8) | hdr[3] as usize;
        if hdr[0] & 0x7f == 0 && len >= 34 && body.len() >= 34 {
            return Some(&body[..34]);
        }
        if hdr[0] & 0x80 != 0 || body.len() < len {
            return None;
        }
        rest = &body[len..];
    }
    None
}

fn flac_samples(data: &[u8]) -> Option<i64> {
    if data.len() < 6 || data[0] != 0xff || (data[1] & 0xfc) != 0xf8 {
        return None;
    }
    let bs_code = data[2] >> 4;
    let lead = data[4].leading_ones() as usize;
    let utf8_len = match lead {
        0 => 1,
        2..=7 => lead,
        _ => return None,
    };
    let pos = 4 + utf8_len;
    let blocksize = match bs_code {
        1 => 192,
        2..=5 => 576 << (bs_code - 2),
        6 => usize::from(*data.get(pos)?) + 1,
        7 => usize::from(u16::from_be_bytes([*data.get(pos)?, *data.get(pos + 1)?])) + 1,
        8..=15 => 256 << (bs_code - 8),
        _ => return None,
    };
    Some(blocksize as i64)
}

fn parse_vorbis_id(pkt: &[u8]) -> Option<(u32, u16, i64)> {
    if pkt.len() != 30 || !pkt.starts_with(b"\x01vorbis") {
        return None;
    }
    if u32::from_le_bytes(pkt[7..11].try_into().ok()?) != 0 {
        return None;
    }
    let channels = u16::from(pkt[11]);
    let rate = u32::from_le_bytes(pkt[12..16].try_into().ok()?);
    let bit_rate = i64::from(u32::from_le_bytes(pkt[20..24].try_into().ok()?));
    let bs0 = pkt[28] & 15;
    let bs1 = pkt[28] >> 4;
    if !(1..=8).contains(&channels)
        || rate == 0
        || bs0 > bs1
        || !(6..=13).contains(&bs0)
        || bs1 > 13
    {
        return None;
    }
    if pkt[29] & 1 == 0 {
        return None;
    }
    Some((rate, channels, bit_rate))
}

fn strip_vorbis_comment(comment_pkt: &[u8]) -> Vec<u8> {
    if comment_pkt.len() >= 16 && comment_pkt.starts_with(b"\x03vorbis") {
        let vendor_len =
            u32::from_le_bytes(comment_pkt[7..11].try_into().unwrap_or([0; 4])) as usize;
        let new_len = 7usize
            .saturating_add(4)
            .saturating_add(vendor_len)
            .saturating_add(4)
            .saturating_add(1);
        if new_len >= 16 && new_len <= comment_pkt.len() {
            let mut stripped = Vec::with_capacity(new_len);
            stripped.extend_from_slice(&comment_pkt[..11 + vendor_len]);
            stripped.extend_from_slice(&0u32.to_le_bytes());
            stripped.push(1);
            return stripped;
        }
    }
    comment_pkt.to_vec()
}

pub(crate) use decoder::headers::{VorbisParser, pack_vorbis_xiph};

pub(crate) fn unpack_vorbis_headers(extra: &[u8]) -> Option<[&[u8]; 3]> {
    if extra.first() == Some(&2) {
        return decoder::headers::unpack_vorbis_xiph(extra);
    }
    let mut parts = Vec::with_capacity(3);
    let mut i = 0;
    while i + 4 <= extra.len() && parts.len() < 3 {
        let len = u32::from_le_bytes(extra[i..i + 4].try_into().ok()?) as usize;
        i += 4;
        let end = i.checked_add(len)?;
        parts.push(extra.get(i..end)?);
        i = end;
    }
    parts.try_into().ok()
}

// Ogg 解复用的 Xiph 头和 Matroska 编码器所需的逐段小端长度头格式不同。
pub(crate) fn vorbis_packed(extra: &[u8]) -> Option<Vec<u8>> {
    let parts = decoder::headers::unpack_vorbis_xiph(extra)?;
    let mut packed = Vec::new();
    packed
        .try_reserve_exact(extra.len().checked_add(12)?)
        .ok()?;
    for part in parts {
        packed.extend_from_slice(&u32::try_from(part.len()).ok()?.to_le_bytes());
        packed.extend_from_slice(part);
    }
    Some(packed)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum OggCodec {
    Opus,
    Flac,
    Vorbis,
}

#[derive(Clone)]
pub(crate) struct LinkInfo {
    pub(crate) first_packet_index: u64,
    pub(crate) extradata: Vec<u8>,
    pub(crate) comments: Vec<(String, String)>,
    pub(crate) pre_skip: i32,
}

#[derive(Clone)]
pub(crate) struct LinkSchedule {
    links: Vec<LinkInfo>,
}

impl LinkSchedule {
    fn link_at(&self, index: usize) -> Option<&LinkInfo> {
        self.links.get(index)
    }
}

// 一次只缓存一页。等下一包到达再发出已满的页，确保最后一页带有 EOS。
pub(crate) fn opus_delay(stream: &Stream) -> i64 {
    let delay = (u128::from(stream.codec_delay_ns) * 48_000 + 500_000_000) / 1_000_000_000;
    (delay as i64).max(i64::from(skip(&stream.extradata).unwrap_or_default()))
}

pub(crate) struct Writer {
    out: Output,
    comments: Dictionary,
    ordered_comments: Vec<(String, String)>,
    keep_metadata: bool,
    chain: Option<LinkSchedule>,
    next_link: usize,
    packet_index: u64,
    codec: OggCodec,
    sample_rate: i64,
    extradata: Vec<u8>,
    vorbis: Option<decoder::headers::VorbisParser>,
    vorbis_primed: bool,
    exact: bool,
    serial: Option<u32>,
    seq: u32,
    duration_us: i64,
    skip_samples: i64,
    preroll: i64,
    pending: bool,
    offset_seconds: f64,
    offset: i64,
    granule: i64,
    first: i64,
    lacing: Vec<u8>,
    payload: Vec<u8>,
}

impl Writer {
    pub(crate) fn new(out: Output, job: &crate::options::Job, metadata: &Dictionary) -> Self {
        let keep_metadata = job.map_metadata != Some(false);
        Self {
            out,
            exact: job.bitexact,
            serial: job.serial_offset,
            duration_us: job.page_duration.unwrap_or(1_000_000),
            skip_samples: if job.input_seek {
                (job.start * 48_000.).round() as i64
            } else {
                0
            },
            preroll: (job.start_preroll.unwrap_or(0.4) * 48_000.).round() as i64,
            pending: false,
            offset_seconds: job.output_ts_offset.unwrap_or_default(),
            offset: 0,
            comments: if keep_metadata {
                metadata.clone()
            } else {
                Dictionary::new()
            },
            ordered_comments: Vec::new(),
            keep_metadata,
            chain: None,
            next_link: 1,
            packet_index: 0,
            codec: OggCodec::Opus,
            sample_rate: HZ,
            extradata: Vec::new(),
            vorbis: None,
            vorbis_primed: false,
            seq: 0,
            granule: 0,
            first: 0,
            lacing: Vec::new(),
            payload: Vec::new(),
        }
    }

    pub(crate) fn with_chain(mut self, chain: Option<LinkSchedule>) -> Self {
        if let Some(first) = chain.as_ref().and_then(|c| c.link_at(0))
            && self.keep_metadata
            && !first.comments.is_empty()
        {
            // 与 ffmpeg_mux_init 的默认元数据映射一致，源容器的品牌和版本
            // 不属于目标音轨。显式指定的新标签仍由 set_metadata 处理。
            self.comments = Dictionary::new();
            self.ordered_comments = first
                .comments
                .iter()
                .filter(|(key, _)| {
                    !["major_brand", "minor_version", "compatible_brands"]
                        .iter()
                        .any(|name| key.eq_ignore_ascii_case(name))
                })
                .cloned()
                .collect();
        }
        self.chain = chain;
        self
    }

    fn effective_comments(&self) -> Vec<(String, String)> {
        if !self.ordered_comments.is_empty() || !self.keep_metadata {
            return self.ordered_comments.clone();
        }
        self.comments
            .iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    fn append(&mut self, data: &[u8]) -> MediaResult<()> {
        // 长度为 255 的整数倍时也需要 0 段来标识包尾。
        if self.lacing.len() + data.len() / 255 >= MAX_SEGMENTS {
            return Err(Error::invalid("Ogg 包超过单页容量"));
        }
        self.lacing
            .extend(std::iter::repeat_n(255, data.len() / 255));
        self.lacing.push((data.len() % 255) as u8);
        self.payload.extend_from_slice(data);
        Ok(())
    }

    fn append_packet_spanning(&mut self, mut data: &[u8], header_granule: bool) -> MediaResult<()> {
        if self.lacing.len() + data.len() / 255 < MAX_SEGMENTS {
            return self.append(data);
        }
        let mut continued = false;
        loop {
            let avail = MAX_SEGMENTS - self.lacing.len();
            if avail == 0 {
                let flags = u8::from(continued);
                let saved = self.granule;
                if header_granule {
                    self.granule = 0;
                } else {
                    self.granule = -1;
                }
                self.page(flags)?;
                self.granule = saved;
                continued = true;
                continue;
            }
            let max_bytes = avail * 255;
            if data.len() < max_bytes {
                self.lacing
                    .extend(std::iter::repeat_n(255, data.len() / 255));
                self.lacing.push((data.len() % 255) as u8);
                self.payload.extend_from_slice(data);
                if continued {
                    // 续页在调用者下次写出时带续页标记，这里直接刷出以保持页头一致。
                    let saved = self.granule;
                    if header_granule {
                        self.granule = 0;
                    }
                    self.page(1)?;
                    self.granule = saved;
                }
                return Ok(());
            }
            self.lacing.extend(std::iter::repeat_n(255, avail));
            self.payload.extend_from_slice(&data[..max_bytes]);
            data = &data[max_bytes..];
            let saved = self.granule;
            self.granule = if header_granule { 0 } else { -1 };
            self.page(u8::from(continued))?;
            self.granule = saved;
            continued = true;
        }
    }

    fn page(&mut self, flags: u8) -> MediaResult<()> {
        let mut h = Vec::with_capacity(27 + self.lacing.len());
        h.extend_from_slice(b"OggS");
        h.extend([0, flags]);
        h.extend(self.granule.to_le_bytes());
        h.extend(self.serial.unwrap_or_default().to_le_bytes());
        h.extend(self.seq.to_le_bytes());
        h.extend([0; 4]);
        h.push(self.lacing.len() as u8);
        h.extend_from_slice(&self.lacing);
        let tab = crc_table()?;
        let sum = crc(tab, crc(tab, 0, &h), &self.payload);
        h[22..26].copy_from_slice(&sum.to_be_bytes());
        self.out.write_all(&h)?;
        self.out.write_all(&self.payload)?;
        self.seq = self.seq.wrapping_add(1);
        self.payload.clear();
        self.lacing.clear();
        if self.granule >= 0 {
            self.first = self.granule;
        }
        Ok(())
    }

    fn write_link_headers(&mut self, initial: bool) -> MediaResult<()> {
        let vendor: &[u8] = if self.exact { b"ffmpeg" } else { b"FFmpeg-rs" };
        let comments = self.effective_comments();
        self.granule = 0;
        self.first = 0;
        self.seq = 0;
        self.vorbis_primed = false;
        match self.codec {
            OggCodec::Opus => {
                let head = self.extradata.clone();
                if skip(&head).is_none() || self.sample_rate != HZ {
                    return Err(Error::invalid("Opus 头或时基无效"));
                }
                let mut tags = b"OpusTags".to_vec();
                encode_vorbis_comments(vendor, &comments, 65020, &mut tags)?;
                if initial {
                    if !self.exact {
                        self.serial = Some(RandomState::new().hash_one(&head) as u32);
                    } else if self.serial.is_none() {
                        let tab = crc_table()?;
                        self.serial = Some(crc(tab, crc(tab, 0, &head), &tags));
                    }
                }
                self.append(&head)?;
                self.page(2)?;
                self.append(&tags)?;
                self.page(0)
            }
            OggCodec::Flac => {
                let info = flac_streaminfo(&self.extradata)
                    .ok_or_else(|| Error::invalid("FLAC STREAMINFO 无效"))?
                    .to_vec();
                let mut bos = Vec::with_capacity(51);
                bos.extend_from_slice(b"\x7fFLAC");
                bos.extend_from_slice(&[1, 0, 0, 1]);
                bos.extend_from_slice(b"fLaC");
                bos.extend_from_slice(&34u32.to_be_bytes());
                bos.extend_from_slice(&info);
                let mut comment_body = Vec::new();
                encode_vorbis_comments(
                    vendor,
                    &comments,
                    crate::limits::memory_bytes() / 16,
                    &mut comment_body,
                )?;
                let body_len = comment_body.len();
                if body_len > 0x00ff_ffff {
                    return Err(Error::invalid("FLAC VorbisComment 过长"));
                }
                let mut block = Vec::with_capacity(4 + body_len);
                block.push(0x84);
                block.push(((body_len >> 16) & 0xff) as u8);
                block.push(((body_len >> 8) & 0xff) as u8);
                block.push((body_len & 0xff) as u8);
                block.extend_from_slice(&comment_body);
                if initial {
                    if !self.exact {
                        self.serial = Some(RandomState::new().hash_one(&bos) as u32);
                    } else if self.serial.is_none() {
                        let tab = crc_table()?;
                        self.serial = Some(crc(tab, crc(tab, 0, &bos), &block));
                    }
                }
                self.append(&bos)?;
                self.page(2)?;
                self.append_packet_spanning(&block, true)?;
                if !self.lacing.is_empty() {
                    self.page(0)?;
                }
                Ok(())
            }
            OggCodec::Vorbis => {
                let [id, _old_comment, setup] = unpack_vorbis_headers(&self.extradata)
                    .ok_or_else(|| Error::invalid("Vorbis 头信息无效"))?;
                let id = id.to_vec();
                let setup = setup.to_vec();
                let mut comment = b"\x03vorbis".to_vec();
                encode_vorbis_comments(
                    vendor,
                    &comments,
                    crate::limits::memory_bytes() / 16,
                    &mut comment,
                )?;
                comment.push(1);
                let xiph = decoder::headers::pack_vorbis_xiph([
                    &id,
                    &strip_vorbis_comment(&comment),
                    &setup,
                ])
                .ok_or_else(|| Error::invalid("Vorbis 头封装失败"))?;
                let mut parser = decoder::headers::VorbisParser::parse(&xiph)
                    .ok_or_else(|| Error::invalid("Vorbis 模式表解析失败"))?;
                parser.reset();
                self.vorbis = Some(parser);
                if initial {
                    if !self.exact {
                        self.serial = Some(RandomState::new().hash_one(&id) as u32);
                    } else if self.serial.is_none() {
                        let tab = crc_table()?;
                        self.serial = Some(crc(tab, crc(tab, 0, &id), &comment));
                    }
                }
                self.append(&id)?;
                self.page(2)?;
                self.append_packet_spanning(&comment, true)?;
                self.append_packet_spanning(&setup, true)?;
                if !self.lacing.is_empty() {
                    self.page(0)?;
                }
                Ok(())
            }
        }
    }
}

impl Muxer for Writer {
    fn set_metadata(&mut self, metadata: &Dictionary) {
        if !self.keep_metadata {
            return;
        }
        for (key, value) in metadata.iter() {
            if !self.ordered_comments.is_empty() {
                if let Some((_, old)) = self
                    .ordered_comments
                    .iter_mut()
                    .find(|(k, _)| k.eq_ignore_ascii_case(key))
                {
                    value.clone_into(old);
                } else {
                    self.ordered_comments
                        .push((key.to_owned(), value.to_owned()));
                }
            }
            self.comments.set(key, value);
        }
    }
    fn write_header(&mut self, streams: &[Stream]) -> MediaResult<()> {
        let [s] = streams else {
            return Err(Error::invalid("只支持单路 Ogg 音频轨"));
        };
        self.codec = match s.codec_id {
            CodecId::Opus => OggCodec::Opus,
            CodecId::Flac => OggCodec::Flac,
            CodecId::Vorbis => OggCodec::Vorbis,
            _ => return Err(Error::invalid("当前 Ogg 封装仅支持 Opus/FLAC/Vorbis")),
        };
        self.sample_rate = i64::from(s.sample_rate);
        if self.sample_rate <= 0 {
            return Err(Error::invalid("Ogg 采样率无效"));
        }
        self.offset = (self.offset_seconds * self.sample_rate as f64).round() as i64;
        if self.offset < 0 && self.codec != OggCodec::Vorbis {
            return Err(Error::invalid("负偏移仅支持 Vorbis 首个重叠窗"));
        }
        self.extradata = s.extradata.clone();
        if self.codec == OggCodec::Opus {
            let delay = opus_delay(s);
            if self.skip_samples > 0 || delay > i64::from(u16::MAX) {
                self.skip_samples = self.skip_samples.saturating_add(delay);
                self.preroll = self.preroll.max(delay);
                self.pending = true;
                return Ok(());
            }
        }
        self.write_link_headers(true)?;
        if self.codec == OggCodec::Flac {
            self.granule = self.offset;
            self.first = self.offset;
        }
        Ok(())
    }
    fn write_packet(&mut self, packet: &AudioPacket) -> MediaResult<()> {
        if self.pending {
            // 与 ogg_start_link 一致，丢掉仍能覆盖预卷的整包。只剩预卷后再写头，
            // 不依赖容器时间基的舍入，也无需把被跳过的音频存入内存。
            let n = opus_samples(&packet.data).ok_or_else(|| Error::invalid("无效的 Opus 包"))?;
            let remain = self.skip_samples - n;
            if remain >= 0 && (remain >= self.preroll || self.skip_samples > i64::from(u16::MAX)) {
                self.skip_samples = remain;
                return Ok(());
            }
            let trim =
                u16::try_from(self.skip_samples).map_err(|_| Error::invalid("Opus 预卷越界"))?;
            self.extradata
                .get_mut(10..12)
                .ok_or_else(|| Error::invalid("缺少 OpusHead"))?
                .copy_from_slice(&trim.to_le_bytes());
            self.pending = false;
            self.write_link_headers(true)?;
        }
        if let Some(next) = self
            .chain
            .as_ref()
            .and_then(|c| c.link_at(self.next_link))
            .filter(|link| link.first_packet_index == self.packet_index)
            .cloned()
        {
            if !self.lacing.is_empty() {
                self.page(4)?;
            }
            if self.keep_metadata {
                self.ordered_comments = next.comments;
            }
            if !next.extradata.is_empty() {
                self.extradata = next.extradata;
            }
            self.serial = Some(self.serial.unwrap_or(0).wrapping_add(1));
            self.next_link += 1;
            self.write_link_headers(false)?;
        }
        self.packet_index = self.packet_index.saturating_add(1);
        // 只有一包时，单页不能同时存起点偏移和末尾裁剪，优先保留裁剪。
        // 有第二包后才平移首个 granule，并把首包单独写成非终止页。
        if self.packet_index == 2
            && self.offset > 0
            && self.next_link == 1
            && self.codec == OggCodec::Opus
        {
            self.granule = self
                .granule
                .checked_add(self.offset)
                .ok_or_else(|| Error::invalid("Opus 时间戳溢出"))?;
            if !self.lacing.is_empty() {
                self.page(0)?;
            }
        }

        let duration = match self.codec {
            OggCodec::Opus => {
                opus_samples(&packet.data).ok_or_else(|| Error::invalid("无效的 Opus 包"))?
            }
            OggCodec::Flac => {
                flac_samples(&packet.data).ok_or_else(|| Error::invalid("无效的 FLAC 包"))?
            }
            OggCodec::Vorbis => {
                let parser = self
                    .vorbis
                    .as_mut()
                    .ok_or_else(|| Error::invalid("Vorbis 解析器未初始化"))?;
                let d = i64::from(
                    parser
                        .frame_duration(&packet.data)
                        .ok_or_else(|| Error::invalid("无效的 Vorbis 包"))?,
                );
                if !self.vorbis_primed {
                    self.vorbis_primed = true;
                    0
                } else {
                    d
                }
            }
        };
        if !self.lacing.is_empty()
            && (self.lacing.len() + packet.data.len() / 255 >= MAX_SEGMENTS
                || (self.duration_us > 0
                    && (self.granule - self.first) * 1_000_000 / self.sample_rate
                        >= self.duration_us))
        {
            self.page(0)?;
        }
        self.append_packet_spanning(&packet.data, false)?;
        let mut effective = duration.saturating_sub(i64::from(packet.discard_padding));
        if self.codec == OggCodec::Opus
            && packet.duration > 0
            && packet.time_base == Rational::new(1, 48000)
        {
            // 同一段尾部填充有时同时反映在 duration 和 discard_padding，不能重复扣除。
            effective = effective.min(packet.duration);
        }
        if self.packet_index == 2 && self.codec == OggCodec::Vorbis && self.next_link == 1 {
            // Vorbis I A.2 允许在首个有效重叠窗内起播。先平移首个有效包的结束位置。
            effective = effective
                .checked_add(self.offset)
                .ok_or_else(|| Error::invalid("Vorbis 偏移越界"))?;
        }
        let end = self
            .granule
            .checked_add(effective)
            .filter(|&g| g >= self.granule)
            .ok_or_else(|| Error::invalid("Ogg 页时间戳无效"))?;
        self.granule = packet
            .end_position
            .filter(|&g| {
                self.offset == 0 && packet.flags.end_of_stream && (self.granule..=end).contains(&g)
            })
            .unwrap_or(end);
        Ok(())
    }
    fn write_trailer(&mut self) -> MediaResult<()> {
        if self.pending {
            return Err(Error::invalid("Opus 定位超出有效音频范围"));
        }
        if !self.lacing.is_empty() {
            self.page(4)?;
        }
        self.out.flush()?;
        Ok(())
    }
}

struct Page {
    first_duration: i64,
    offset: u64,
    granule: i64,
    pts: i64,
    serial: u32,
    link: usize,
    first: bool,
    last: bool,
}

pub(crate) struct Layout {
    codec: OggCodec,
    sample_rate: u32,
    channels: u16,
    bit_rate: i64,
    links: Vec<LinkInfo>,
    pages: Vec<Page>,
}

fn split_raw_packets<'a>(lacing: &[u8], data: &'a [u8]) -> Option<Vec<&'a [u8]>> {
    let mut out = Vec::new();
    let (mut pos, mut end) = (0, 0);
    for &size in lacing {
        end += size as usize;
        if size < 255 {
            out.push(data.get(pos..end)?);
            pos = end;
        }
    }
    (pos == data.len()).then_some(out)
}

fn detect_ogg_codec(head: &[u8]) -> Option<OggCodec> {
    if head.len() < 36 || !head.starts_with(b"OggS\0") || head[26] == 0 {
        return None;
    }
    let body = head.get(27 + head[26] as usize..)?;
    if body.starts_with(b"OpusHead") {
        Some(OggCodec::Opus)
    } else if body.starts_with(b"\x7fFLAC") {
        Some(OggCodec::Flac)
    } else if body.starts_with(b"\x01vorbis") {
        Some(OggCodec::Vorbis)
    } else {
        None
    }
}

// 限制索引内存和扫描读量。跨页包、多轨和大型输入继续由通用流式解复用器读取。
impl Layout {
    pub(crate) fn scan<R: IoRead + IoSeek>(
        file: &mut R,
        len: u64,
        head: &[u8],
    ) -> Result<Option<Self>, i32> {
        let Some(codec) = detect_ogg_codec(head) else {
            return Ok(None);
        };
        if len > (crate::limits::memory_bytes() / 16).min(64 << 20) as u64 {
            return Ok(None);
        }
        let layout = Self::scan_pages(file, len, codec, None);
        file.rewind().map_err(io_error)?;
        layout
    }

    /// 探测只选中 Vorbis 音轨时允许跳过不同序列号的视频页，仍使用源文件偏移。
    pub(crate) fn scan_vorbis<R: IoRead + IoSeek>(
        file: &mut R,
        len: u64,
        mut head: &[u8],
    ) -> Result<Option<Self>, i32> {
        if len > (crate::limits::memory_bytes() / 16).min(64 << 20) as u64 {
            return Ok(None);
        }
        if detect_ogg_codec(head) == Some(OggCodec::Vorbis) {
            return Self::scan(file, len, head);
        }
        while head.starts_with(b"OggS\0") && head.len() >= 27 && head[5] & 2 != 0 {
            if detect_ogg_codec(head) == Some(OggCodec::Vorbis) {
                let id = u32::from_le_bytes(head[14..18].try_into().map_err(|_| INVALID)?);
                let layout = Self::scan_pages(file, len, OggCodec::Vorbis, Some(id));
                file.rewind().map_err(io_error)?;
                return layout;
            }
            let end = 27 + usize::from(head[26]);
            let Some(sizes) = head.get(27..end) else {
                break;
            };
            let len = sizes.iter().map(|&n| usize::from(n)).sum::<usize>();
            let Some(next) = head.get(end + len..) else {
                break;
            };
            head = next;
        }
        Ok(None)
    }

    pub(crate) fn chain_schedule(&self) -> LinkSchedule {
        LinkSchedule {
            links: self.links.clone(),
        }
    }

    fn scan_pages<R: IoRead>(
        file: &mut R,
        len: u64,
        codec: OggCodec,
        selected: Option<u32>,
    ) -> Result<Option<Self>, i32> {
        let mut offset = 0u64;
        let mut pages = Vec::<Page>::new();
        let mut zero_from = 0usize;
        let mut links: Vec<LinkInfo> = Vec::new();
        let mut sample_rate = 0u32;
        let mut channels = 0u16;
        let mut bit_rate = 0i64;
        let mut total_packets = 0u64;
        let max_pages = (crate::limits::memory_bytes() / 128 / size_of::<Page>()).min(262144);
        let mut bytes = Vec::new();

        // 当前逻辑链路状态。
        let mut in_link = false;
        let mut in_data = false;
        let mut serial = 0u32;
        let mut previous = 0i64;
        let mut link_first_data = true;
        let mut cur_extra = Vec::new();
        let mut cur_comments = Vec::new();
        let mut cur_pre_skip = 0i32;
        let mut opus_need_tags = false;
        let mut vorbis_id = Vec::new();
        let mut vorbis_comment = Vec::new();
        let mut vorbis_setup = Vec::new();
        let mut vorbis_parser: Option<decoder::headers::VorbisParser> = None;

        while offset < len {
            if pages.len() >= max_pages || len - offset < 27 {
                return Ok(None);
            }
            bytes.resize(27, 0);
            file.read_exact(&mut bytes).map_err(io_error)?;
            let flags = bytes[5];
            let id = u32::from_le_bytes(bytes[14..18].try_into().map_err(|_| INVALID)?);
            let n = bytes[26] as usize;
            let bos = flags & 2 != 0;
            let eos = flags & 4 != 0;
            if let Some(selected) = selected
                && selected != id
            {
                if !bytes.starts_with(b"OggS\0") || 27 + n as u64 > len - offset {
                    return Ok(None);
                }
                bytes.resize(27 + n, 0);
                file.read_exact(&mut bytes[27..]).map_err(io_error)?;
                let size = bytes[27..].iter().map(|&n| usize::from(n)).sum::<usize>();
                if (27 + n + size) as u64 > len - offset {
                    return Ok(None);
                }
                bytes.resize(size, 0);
                file.read_exact(&mut bytes).map_err(io_error)?;
                offset += (27 + n + size) as u64;
                continue;
            }
            if !bytes.starts_with(b"OggS\0") || n == 0 || flags & 1 != 0 || bos == in_link {
                return Ok(None);
            }
            if bos {
                serial = id;
                zero_from = pages.len();
                in_link = true;
                in_data = false;
                previous = 0;
                link_first_data = true;
                cur_extra.clear();
                cur_comments.clear();
                cur_pre_skip = 0;
                opus_need_tags = false;
                vorbis_id.clear();
                vorbis_comment.clear();
                vorbis_setup.clear();
                vorbis_parser = None;
            } else if serial != id {
                return Ok(None);
            }
            if (27 + n) as u64 > len - offset {
                return Ok(None);
            }
            bytes.resize(27 + n, 0);
            file.read_exact(&mut bytes[27..]).map_err(io_error)?;
            let body = bytes[27..].iter().map(|&v| usize::from(v)).sum::<usize>();
            if bytes.last() == Some(&255) || (27 + n + body) as u64 > len - offset {
                return Ok(None);
            }
            bytes.resize(27 + n + body, 0);
            file.read_exact(&mut bytes[27 + n..]).map_err(io_error)?;
            let sum = u32::from_be_bytes(bytes[22..26].try_into().map_err(|_| INVALID)?);
            bytes[22..26].fill(0);
            if crc(crc_table().map_err(media_error)?, 0, &bytes) != sum {
                return Ok(None);
            }
            let lacing = &bytes[27..27 + n];
            let data = &bytes[27 + n..];
            let granule = i64::from_le_bytes(bytes[6..14].try_into().map_err(|_| INVALID)?);
            let Some(pkts) = split_raw_packets(lacing, data) else {
                return Ok(None);
            };
            if pkts.is_empty() {
                return Ok(None);
            }

            if !in_data {
                match codec {
                    OggCodec::Opus => {
                        if bos {
                            let [pkt] = pkts.as_slice() else {
                                return Ok(None);
                            };
                            if pkt.len() != 19 || pkt.get(18) != Some(&0) {
                                return Ok(None);
                            }
                            let Some(sk) = skip(pkt) else {
                                return Ok(None);
                            };
                            let ch = u16::from(pkt[9]);
                            if channels != 0 && channels != ch {
                                return Ok(None);
                            }
                            sample_rate = HZ as u32;
                            channels = ch;
                            cur_pre_skip = i32::from(sk);
                            cur_extra = pkt.to_vec();
                            opus_need_tags = true;
                        } else if opus_need_tags {
                            let [pkt] = pkts.as_slice() else {
                                return Ok(None);
                            };
                            let Some(body) = pkt.strip_prefix(b"OpusTags") else {
                                return Ok(None);
                            };
                            cur_comments = parse_vorbis_comments(body).unwrap_or_default();
                            opus_need_tags = false;
                            in_data = true;
                        } else {
                            return Ok(None);
                        }
                    }
                    OggCodec::Flac => {
                        if bos {
                            let [pkt] = pkts.as_slice() else {
                                return Ok(None);
                            };
                            let Some((info, rate, ch)) = parse_ogg_flac_head(pkt) else {
                                return Ok(None);
                            };
                            if (sample_rate != 0 && sample_rate != rate)
                                || (channels != 0 && channels != ch)
                            {
                                return Ok(None);
                            }
                            sample_rate = rate;
                            channels = ch;
                            cur_extra = info;
                        } else if pkts[0].first() == Some(&0xff) {
                            in_data = true;
                        } else {
                            for pkt in &pkts {
                                if pkt.first() == Some(&0xff) {
                                    return Ok(None);
                                }
                                if let Some(&b) = pkt.first()
                                    && (b & 0x7f) == 4
                                    && pkt.len() >= 4
                                    && let Some(c) = parse_vorbis_comments(&pkt[4..])
                                {
                                    cur_comments = c;
                                }
                            }
                        }
                    }
                    OggCodec::Vorbis => {
                        if bos {
                            let [pkt] = pkts.as_slice() else {
                                return Ok(None);
                            };
                            let Some((rate, ch, br)) = parse_vorbis_id(pkt) else {
                                return Ok(None);
                            };
                            if (sample_rate != 0 && sample_rate != rate)
                                || (channels != 0 && channels != ch)
                            {
                                return Ok(None);
                            }
                            sample_rate = rate;
                            channels = ch;
                            bit_rate = br;
                            vorbis_id = pkt.to_vec();
                        } else {
                            for pkt in &pkts {
                                match pkt.first() {
                                    Some(&3) if pkt.starts_with(b"\x03vorbis") => {
                                        if pkt.len() > 8
                                            && let Some(c) =
                                                parse_vorbis_comments(&pkt[7..pkt.len() - 1])
                                        {
                                            cur_comments = c;
                                        }
                                        vorbis_comment = strip_vorbis_comment(pkt);
                                    }
                                    Some(&5) if pkt.starts_with(b"\x05vorbis") => {
                                        vorbis_setup = pkt.to_vec();
                                    }
                                    _ => return Ok(None),
                                }
                            }
                            if !vorbis_id.is_empty()
                                && !vorbis_comment.is_empty()
                                && !vorbis_setup.is_empty()
                            {
                                let Some(xiph) = decoder::headers::pack_vorbis_xiph([
                                    &vorbis_id,
                                    &vorbis_comment,
                                    &vorbis_setup,
                                ]) else {
                                    return Ok(None);
                                };
                                let Some(mut parser) = decoder::headers::VorbisParser::parse(&xiph)
                                else {
                                    return Ok(None);
                                };
                                parser.reset();
                                cur_extra = xiph;
                                vorbis_parser = Some(parser);
                                in_data = true;
                            }
                        }
                    }
                }
            }

            // 注意：FLAC 在检测到首包以 0xff 开头时当页就进入数据阶段。
            if in_data
                && (!bos
                    && !(codec == OggCodec::Opus && pkts[0].starts_with(b"OpusTags"))
                    && !(codec == OggCodec::Vorbis && pkts[0].first().is_some_and(|&b| b & 1 != 0)))
            {
                if granule < 0 || granule < previous {
                    return Ok(None);
                }
                if link_first_data {
                    links.push(LinkInfo {
                        first_packet_index: total_packets,
                        extradata: cur_extra.clone(),
                        comments: cur_comments.clone(),
                        pre_skip: cur_pre_skip,
                    });
                }
                let link_idx = links.len() - 1;
                let mut first_duration = 0;
                let page_pts = match codec {
                    OggCodec::Opus => {
                        let mut samples = 0i64;
                        for p in &pkts {
                            let Some(d) = opus_samples(p) else {
                                return Ok(None);
                            };
                            samples = samples.saturating_add(d);
                        }
                        if link_first_data && !eos {
                            previous = granule.saturating_sub(samples).max(0);
                        }
                        previous - i64::from(cur_pre_skip)
                    }
                    OggCodec::Flac => {
                        let mut samples = 0i64;
                        for p in &pkts {
                            let Some(d) = flac_samples(p) else {
                                return Ok(None);
                            };
                            samples = samples.saturating_add(d);
                        }
                        if link_first_data && !eos {
                            previous = granule.saturating_sub(samples).max(0);
                        }
                        previous
                    }
                    OggCodec::Vorbis => {
                        let Some(parser) = vorbis_parser.as_mut() else {
                            return Ok(None);
                        };
                        let mut durs = Vec::with_capacity(pkts.len());
                        for p in &pkts {
                            let Some(d) = parser.frame_duration(p) else {
                                return Ok(None);
                            };
                            durs.push(i64::from(d));
                        }
                        first_duration = durs[0];
                        if granule == 0 {
                            // 无有效 granule 的开头页由第一份可靠时间戳反向推算。
                            // 只有一个预热包的 EOS 页不产生采样，时间戳为零。
                            if eos {
                                0
                            } else {
                                -durs.iter().copied().sum::<i64>()
                            }
                        } else if previous == 0 && !link_first_data {
                            let mut pts: i64 = 0;
                            for page in pages[zero_from..].iter_mut().rev() {
                                pts = pts.saturating_add(page.pts);
                                page.pts = pts;
                            }
                            0
                        } else if link_first_data {
                            let ts_offset = durs[0];
                            let total_dur: i64 = durs.iter().copied().sum();
                            if !eos && granule > 0 {
                                let first_pts = granule - total_dur;
                                let trim = -first_pts - ts_offset;
                                let overlap = durs.get(1).copied().unwrap_or(0);
                                if trim > 0 && trim <= overlap {
                                    first_pts
                                } else {
                                    previous - ts_offset
                                }
                            } else {
                                previous - ts_offset
                            }
                        } else {
                            previous
                        }
                    }
                };
                pages.try_reserve(1).map_err(|_| ENOMEM)?;
                pages.push(Page {
                    first_duration,
                    offset,
                    granule,
                    pts: page_pts,
                    serial,
                    link: link_idx,
                    first: link_first_data,
                    last: eos,
                });
                previous = granule;
                link_first_data = false;
                total_packets = total_packets.saturating_add(pkts.len() as u64);
            }

            if eos {
                in_link = false;
                in_data = false;
            }
            offset += bytes.len() as u64;
        }
        Ok((!pages.is_empty() && !links.is_empty()).then_some(Self {
            codec,
            sample_rate,
            channels,
            bit_rate,
            links,
            pages,
        }))
    }
}

struct PacketMeta {
    offset: i64,
    skip: i32,
    meta_link: Option<usize>,
    side_meta_link: Option<usize>,
    new_extradata_link: Option<usize>,
}

struct QueuedPacket {
    packet: AudioPacket,
    meta: PacketMeta,
}

pub(crate) struct Reader<R: IoRead + IoSeek> {
    file: R,
    layout: Layout,
    queue: VecDeque<QueuedPacket>,
    last_meta: Option<PacketMeta>,
    next: usize,
    chain_pts: Option<i64>,
    prev_granule: i64,
    seek_skip: i32,
    vorbis_parser: Option<decoder::headers::VorbisParser>,
    initial_meta: Dictionary,
    checksum: bool,
}

fn fill_dict(slot: &mut *mut c_void, comments: &[(String, String)]) -> Result<(), i32> {
    let mut dict: *mut crate::dict::Dict = (*slot).cast();
    for (k, v) in comments {
        let ck = CString::new(k.as_str()).map_err(|_| INVALID)?;
        let cv = CString::new(v.as_str()).map_err(|_| INVALID)?;
        // SAFETY: 键与值均为有效 C 字符串，字典指针归流独占管理。
        let status = unsafe { crate::dict::av_dict_set(&mut dict, ck.as_ptr(), cv.as_ptr(), 0) };
        if status < 0 {
            *slot = dict.cast();
            return Err(status);
        }
    }
    *slot = dict.cast();
    Ok(())
}

impl<R: IoRead + IoSeek> Reader<R> {
    pub(crate) fn new(file: R, layout: Layout) -> Self {
        let mut initial_meta = Dictionary::new();
        if let Some(first) = layout.links.first() {
            for (k, v) in &first.comments {
                initial_meta.set(k, v);
            }
        }
        Self {
            file,
            layout,
            queue: VecDeque::new(),
            last_meta: None,
            next: 0,
            chain_pts: None,
            prev_granule: 0,
            seek_skip: 0,
            vorbis_parser: None,
            initial_meta,
            checksum: false,
        }
    }

    pub(crate) fn for_framecrc(mut self, enabled: bool) -> Self {
        self.checksum = enabled;
        self
    }
    pub(crate) fn packet_position(&self) -> Option<u64> {
        u64::try_from(self.last_meta.as_ref()?.offset).ok()
    }
    pub(crate) fn packet_headers(&self) -> Option<(&LinkInfo, bool)> {
        let meta = self.last_meta.as_ref()?;
        Some((
            &self.layout.links[meta.side_meta_link?],
            meta.new_extradata_link.is_some(),
        ))
    }
    pub(crate) fn current_link(&self) -> Option<&LinkInfo> {
        let page = self.layout.pages.get(self.next.checked_sub(1)?)?;
        self.layout.links.get(page.link)
    }
    pub(super) fn configure(&self, t: &mut Track) -> Result<(), i32> {
        let first_link = &self.layout.links[0];
        if !first_link.comments.is_empty() {
            fill_dict(&mut t.stream.metadata, &first_link.comments)?;
            t.stream.event_flags |= 1;
        }
        match self.layout.codec {
            OggCodec::Opus => {
                t.params.initial_padding = first_link.pre_skip;
                t.params.seek_preroll = PREROLL;
                t.stream.start_time = self.layout.pages[0].pts + i64::from(first_link.pre_skip);
            }
            OggCodec::Flac => {
                t.stream.start_time = self.layout.pages[0].pts;
            }
            OggCodec::Vorbis => {
                t.params.bit_rate = self.layout.bit_rate;
                t.stream.start_time = 0;
            }
        }
        Ok(())
    }

    pub(crate) fn seek(&mut self, min: i64, mut ts: i64, max: i64, byte: bool, preroll: bool) {
        let pages = &self.layout.pages;
        if byte {
            self.next = pages.partition_point(|p| p.offset < ts.max(0) as u64);
        } else {
            if min > max {
                ts = max;
            }
            // 定位仅在当前逻辑链路内进行。时间倒退的下一段不应抢占当前段的落点。
            let current = self.next.saturating_sub(1);
            let first = pages[..=current].iter().rposition(|p| p.first).unwrap_or(0);
            let count = pages[first..]
                .iter()
                .position(|p| p.last)
                .map_or(pages.len() - first, |n| n + 1);
            let link = &pages[first..first + count];
            let pre_skip = self.layout.links[link[0].link].pre_skip;
            let after = link.partition_point(|p| p.pts <= ts);
            let before = after.saturating_sub(1);
            let fits = |page: &Page| (min..=max).contains(&page.pts);
            let index = if !fits(&link[before]) && link.get(after).is_some_and(fits) {
                after
            } else {
                before
            };
            self.next = first + index;
            if ts <= link[0].pts + i64::from(pre_skip) && link[index].pts <= ts {
                self.next = first;
            }
        }
        self.seek_skip = if preroll && !byte && self.layout.codec == OggCodec::Opus {
            PREROLL
        } else {
            0
        };
        self.chain_pts = None;
        self.prev_granule = 0;
        self.vorbis_parser = None;
        self.queue.clear();
        self.last_meta = None;
    }

    fn fill(&mut self) -> MediaResult<()> {
        let page = self.layout.pages.get(self.next).ok_or(Error::Eof)?;
        let link = &self.layout.links[page.link];
        self.file.seek(SeekFrom::Start(page.offset))?;
        let mut header = [0; 27];
        self.file.read_exact(&mut header)?;
        let n = header[26] as usize;
        let mut lacing = [0; 255];
        self.file.read_exact(&mut lacing[..n])?;
        let mut data = vec![0; lacing[..n].iter().map(|&v| v as usize).sum()];
        self.file.read_exact(&mut data)?;
        let tab = crc_table()?;
        let sum = [header[22], header[23], header[24], header[25]];
        header[22..26].fill(0);
        let check = crc(tab, crc(tab, crc(tab, 0, &header), &lacing[..n]), &data);
        if sum != check.to_be_bytes() || header[14..18] != page.serial.to_le_bytes() {
            return Err(Error::invalid("Ogg 页已损坏或在定位后发生变化"));
        }
        let pkts =
            split_raw_packets(&lacing[..n], &data).ok_or_else(|| Error::invalid("Ogg 包无效"))?;
        if pkts.is_empty() {
            return Err(Error::invalid("Ogg 空页"));
        }
        if page.first {
            self.prev_granule = 0;
            if self.layout.codec == OggCodec::Vorbis {
                let mut parser = decoder::headers::VorbisParser::parse(&link.extradata)
                    .ok_or_else(|| Error::invalid("Vorbis 头信息无效"))?;
                parser.reset();
                self.vorbis_parser = Some(parser);
            }
        } else if self.layout.codec == OggCodec::Vorbis && self.vorbis_parser.is_none() {
            let mut parser = decoder::headers::VorbisParser::parse(&link.extradata)
                .ok_or_else(|| Error::invalid("Vorbis 头信息无效"))?;
            parser.reset();
            self.vorbis_parser = Some(parser);
        }

        let chained_sequential = page.link > 0 && self.chain_pts.is_some();
        let mut pts = if chained_sequential {
            self.chain_pts.unwrap_or(page.pts)
        } else {
            page.pts
        };
        let mut local_pts = page.pts;
        let mut eos_vorbis_samples = 0i64;

        let seek_skip = std::mem::take(&mut self.seek_skip);
        let first_skip = if page.first {
            if self.layout.codec == OggCodec::Opus {
                link.pre_skip
            } else {
                0
            }
        } else {
            seek_skip
        };

        let tb = Rational::new(1, self.layout.sample_rate as i32);
        let mut queue = VecDeque::with_capacity(pkts.len());
        for (idx, raw) in pkts.iter().enumerate() {
            let duration = match self.layout.codec {
                OggCodec::Opus => opus_samples(raw).ok_or_else(|| Error::invalid("Opus 包无效"))?,
                OggCodec::Flac => flac_samples(raw).ok_or_else(|| Error::invalid("FLAC 包无效"))?,
                OggCodec::Vorbis => {
                    let parser = self
                        .vorbis_parser
                        .as_mut()
                        .ok_or_else(|| Error::invalid("Vorbis 解析器缺失"))?;
                    let calculated = i64::from(
                        parser
                            .frame_duration(raw)
                            .ok_or_else(|| Error::invalid("Vorbis 包无效"))?,
                    );
                    // 跳转后首包仍需上页的重叠窗。沿用顺序建索引时的时长，同时更新解析器的下一窗。
                    if idx == 0 {
                        page.first_duration
                    } else {
                        calculated
                    }
                }
            };
            if self.layout.codec == OggCodec::Vorbis && !(page.first && idx == 0) {
                eos_vorbis_samples = eos_vorbis_samples.saturating_add(duration);
            }
            let mut packet = AudioPacket::from_data(0, raw.to_vec());
            packet.pts = Some(pts);
            packet.dts = packet.pts;
            packet.duration = duration;
            packet.flags.keyframe = true;
            packet.time_base = tb;
            pts = pts.saturating_add(duration);
            local_pts = local_pts.saturating_add(duration);

            let is_link_start = page.first && idx == 0;
            let meta_link = (is_link_start && page.link > 0).then_some(page.link);
            let side_meta_link = if is_link_start
                && (page.link > 0
                    || (self.layout.codec == OggCodec::Vorbis && !link.comments.is_empty()))
            {
                Some(page.link)
            } else {
                None
            };
            let new_extradata_link = (is_link_start && page.link > 0).then_some(page.link);

            queue.push_back(QueuedPacket {
                packet,
                meta: PacketMeta {
                    offset: page.offset as i64,
                    skip: if idx == 0 { first_skip } else { 0 },
                    meta_link,
                    side_meta_link,
                    new_extradata_link,
                },
            });
        }

        let last = &mut queue
            .back_mut()
            .ok_or_else(|| Error::invalid("Ogg 空页"))?
            .packet;
        last.end_position = Some(page.granule);
        if page.last {
            last.flags.end_of_stream = true;
            match self.layout.codec {
                OggCodec::Opus => {
                    let discard = local_pts
                        .saturating_sub(page.granule - i64::from(link.pre_skip))
                        .clamp(0, last.duration);
                    last.duration -= discard;
                    last.discard_padding = discard as u32;
                }
                OggCodec::Vorbis => {
                    let discard = eos_vorbis_samples
                        .saturating_sub(page.granule.saturating_sub(self.prev_granule))
                        .clamp(0, last.duration);
                    last.discard_padding = discard as u32;
                }
                OggCodec::Flac => {}
            }
        }
        let end_pts = last.pts.unwrap_or(0).saturating_add(last.duration);
        self.chain_pts = Some(end_pts);
        if !page.last {
            self.prev_granule = page.granule;
        }
        self.queue = queue;
        self.next += 1;
        Ok(())
    }

    pub(super) fn decorate(
        &mut self,
        t: &mut Track,
        pkt: &mut Packet,
        raw: &AudioPacket,
    ) -> Result<(), i32> {
        let Some(meta) = self.last_meta.take() else {
            return Ok(());
        };
        pkt.pos = meta.offset;
        if raw.flags.end_of_stream {
            pkt.flags |= 32;
        }
        decoder::packet::skip_samples(pkt, meta.skip, raw.discard_padding as i32)?;
        if let Some(link_idx) = meta.meta_link {
            let comments = &self.layout.links[link_idx].comments;
            // SAFETY: 流元数据字典归当前轨道独占，替换前先释放旧字典。
            unsafe {
                crate::dict::av_dict_free((&raw mut t.stream.metadata).cast());
            }
            if !comments.is_empty() {
                fill_dict(&mut t.stream.metadata, comments)?;
                t.stream.event_flags |= 1;
            }
        }
        if let Some(link_idx) = meta.side_meta_link {
            decoder::packet::add_strings_metadata(pkt, &self.layout.links[link_idx].comments)?;
        }
        if let Some(link_idx) = meta.new_extradata_link {
            decoder::packet::add_new_extradata(pkt, &self.layout.links[link_idx].extradata)?;
        }
        Ok(())
    }
}

impl<R: IoRead + IoSeek + Send> Demuxer for Reader<R> {
    fn read_header(&mut self) -> MediaResult<Vec<Stream>> {
        let codec_id = match self.layout.codec {
            OggCodec::Opus => CodecId::Opus,
            OggCodec::Flac => CodecId::Flac,
            OggCodec::Vorbis => CodecId::Vorbis,
        };
        let mut s = Stream::new(0, codec_id);
        s.sample_rate = self.layout.sample_rate;
        s.channels = self.layout.channels;
        s.time_base = Rational::new(1, self.layout.sample_rate as i32);
        s.duration = self.layout.pages.iter().find(|p| p.last).map(|p| p.granule);
        s.extradata = self.layout.links[0].extradata.clone();
        Ok(vec![s])
    }
    fn metadata(&self) -> Option<&Dictionary> {
        (!self.initial_meta.is_empty()).then_some(&self.initial_meta)
    }
    fn read_packet(&mut self) -> MediaResult<AudioPacket> {
        if self.queue.is_empty() {
            self.fill()?;
        }
        let mut item = self.queue.pop_front().ok_or(Error::Eof)?;
        // 原版 framecrc 对包上的附带数据按插入顺序分别求校验值。只在校验输出时
        // 生成这些临时字节，不能把它们写成 Matroska 的 BlockAdditional。
        if self.checksum {
            use rff_core::BlockAdditional;
            let packet = &mut item.packet;
            packet.flags.end_of_stream &= self.layout.codec == OggCodec::Opus;
            if self.layout.codec == OggCodec::Opus {
                let origin = self.layout.pages[0].pts + i64::from(self.layout.links[0].pre_skip);
                packet.pts = packet.pts.map(|pts| pts.saturating_sub(origin));
                packet.dts = packet.pts;
            }
            if item.meta.skip != 0 || packet.discard_padding != 0 {
                let mut data = vec![0; 10];
                data[..4].copy_from_slice(&item.meta.skip.to_le_bytes());
                data[4..8].copy_from_slice(&packet.discard_padding.to_le_bytes());
                packet.additions.push(BlockAdditional {
                    id: crate::media::trim::SKIP,
                    data,
                });
            }
            if let Some(i) = item.meta.side_meta_link {
                let mut data = Vec::new();
                for (k, v) in &self.layout.links[i].comments {
                    data.extend(k.bytes());
                    data.push(0);
                    data.extend(v.bytes());
                    data.push(0);
                }
                if !data.is_empty() {
                    packet.additions.push(BlockAdditional { id: STRINGS, data });
                }
            }
            if let Some(i) = item.meta.new_extradata_link {
                packet.additions.push(BlockAdditional {
                    id: EXTRA,
                    data: self.layout.links[i].extradata.clone(),
                });
            }
        }
        self.last_meta = Some(item.meta);
        Ok(item.packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor};
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Bytes(Arc<Mutex<Vec<u8>>>);
    impl Write for Bytes {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    fn output() -> Vec<u8> {
        let sink = Bytes::default();
        let job = crate::options::Job::parse(
            &[
                "-i",
                "in.caf",
                "-c",
                "copy",
                "-page_duration",
                "40000",
                "-fflags",
                "+bitexact",
                "-f",
                "ogg",
                "pipe:1",
            ]
            .map(Into::into),
        )
        .unwrap()
        .remove(0);
        let mut writer = Writer::new(Box::new(sink.clone()), &job, &Dictionary::new());
        let mut track = Stream::new(0, CodecId::Opus);
        track.sample_rate = 48000;
        track.channels = 2;
        track.extradata = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".to_vec();
        writer.write_header(&[track]).unwrap();
        for i in 0..5 {
            let mut data = vec![i; 255];
            data[0] = 0xf8;
            let mut packet = AudioPacket::from_data(0, data);
            if i == 4 {
                packet.discard_padding = 120;
            }
            writer.write_packet(&packet).unwrap();
        }
        writer.write_trailer().unwrap();
        sink.0.lock().unwrap().clone()
    }
    fn source(data: &[u8]) -> LimitedFile {
        LimitedFile {
            file: Box::new(Cursor::new(data.to_vec())),
            remaining: Arc::new(AtomicUsize::new(1 << 20)),
        }
    }

    #[test]
    fn opus_shift_preserves_tail_once_and_forces_a_start_page() {
        for count in [1, 2] {
            let sink = Bytes::default();
            let mut job = crate::options::Job::default();
            job.output_ts_offset = Some(0.5);
            let mut writer = Writer::new(Box::new(sink.clone()), &job, &Dictionary::new());
            let mut track = Stream::new(0, CodecId::Opus);
            track.sample_rate = 48000;
            track.channels = 2;
            track.extradata = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".to_vec();
            writer.write_header(&[track]).unwrap();
            for i in 0..count {
                let mut packet = AudioPacket::from_data(0, vec![0xf8, 0xff, 0xfe]);
                packet.time_base = Rational::new(1, 48000);
                if i + 1 == count {
                    packet.duration = 792;
                    packet.discard_padding = 168;
                }
                writer.write_packet(&packet).unwrap();
            }
            writer.write_trailer().unwrap();
            let data = sink.0.lock().unwrap();
            let mut file = source(&data);
            let layout = Layout::scan(&mut file, data.len() as u64, &data)
                .unwrap()
                .unwrap();
            assert_eq!(layout.pages.len(), count);
            let mut reader = Reader::new(file, layout);
            let mut last = reader.read_packet().unwrap();
            assert_eq!(last.pts, Some(if count == 1 { -312 } else { 23688 }));
            if count == 2 {
                last = reader.read_packet().unwrap();
            }
            assert_eq!((last.duration, last.discard_padding), (792, 168));
        }
    }

    #[test]
    fn bounded_opus_seek_and_eos_padding() {
        let data = output();
        let mut file = source(&data);
        let layout = Layout::scan(&mut file, data.len() as u64, &data)
            .unwrap()
            .unwrap();
        assert_eq!(layout.pages.len(), 3);
        let last = layout.pages.last().unwrap().offset;
        let mut reader = Reader::new(file, layout);
        let first = reader.read_packet().unwrap();
        assert_eq!(first.pts, Some(-312));
        assert_eq!(first.data.len(), 255);
        assert_eq!(reader.last_meta.as_ref().unwrap().skip, 312);
        // 下限排除了第一页，第二页在范围内，旧页的待交付包应被清空。
        reader.seek(0, 1000, 2000, false, true);
        let second = reader.read_packet().unwrap();
        assert_eq!(reader.last_meta.as_ref().unwrap().skip, 3840);
        assert_eq!((second.pts, second.data[1]), (Some(1608), 2));
        reader.seek(0, last as i64, i64::MAX, true, false);
        let final_packet = reader.read_packet().unwrap();
        assert!(final_packet.flags.end_of_stream);
        assert_eq!(final_packet.duration, 840);
        assert_eq!(final_packet.discard_padding, 120);
        assert_eq!(final_packet.end_position, Some(4680));
        assert!(matches!(reader.read_packet(), Err(Error::Eof)));
    }
    #[test]
    fn crc_or_truncation_prevents_building_an_invalid_index() {
        let mut data = output();
        for len in [1, 28, data.len() - 1] {
            let mut file = source(&data[..len]);
            assert!(
                Layout::scan(&mut file, len as u64, &data[..len])
                    .unwrap()
                    .is_none()
            );
        }
        *data.last_mut().unwrap() ^= 1;
        let mut file = source(&data);
        assert!(
            Layout::scan(&mut file, data.len() as u64, &data)
                .unwrap()
                .is_none()
        );
        assert_eq!(file.stream_position().unwrap(), 0);
    }

    #[test]
    fn vorbis_comment_and_flac_blocksize_parsing() {
        let mut buf = Vec::new();
        let entries = vec![
            ("encoder".to_owned(), "Lavc".to_owned()),
            ("title".to_owned(), "First".to_owned()),
            ("TITLE".to_owned(), "Extra".to_owned()),
        ];
        encode_vorbis_comments(b"Lavf", &entries, 4096, &mut buf).unwrap();
        let parsed = parse_vorbis_comments(&buf).unwrap();
        assert_eq!(
            parsed,
            vec![
                ("encoder".to_owned(), "Lavc".to_owned()),
                ("title".to_owned(), "First;Extra".to_owned()),
            ]
        );
        // 固定块长 4608 (code 5) 与 16 位显式块长 4212 (code 7, 0x1073 + 1)。
        assert_eq!(
            flac_samples(&[0xff, 0xf8, 0x59, 0x08, 0x00, 0x00]),
            Some(4608)
        );
        assert_eq!(
            flac_samples(&[0xff, 0xf8, 0x79, 0x08, 0x01, 0x10, 0x73, 0x00]),
            Some(4212)
        );
        assert_eq!(flac_samples(&[0xff, 0xf8, 0x09, 0x08, 0x00, 0x00]), None);
    }

    #[test]
    fn chained_opus_writer_and_reader_preserve_links_and_timestamps() {
        let head = b"OpusHead\x01\x01\x38\x01\x80\xbb\x00\x00\x00\x00\x00".to_vec();
        let chain = LinkSchedule {
            links: vec![
                LinkInfo {
                    first_packet_index: 0,
                    extradata: head.clone(),
                    comments: vec![("title".to_owned(), "First".to_owned())],
                    pre_skip: 312,
                },
                LinkInfo {
                    first_packet_index: 2,
                    extradata: head.clone(),
                    comments: vec![("title".to_owned(), "Second".to_owned())],
                    pre_skip: 312,
                },
            ],
        };
        let sink = Bytes::default();
        let job = crate::options::Job::parse(
            &[
                "-i",
                "in.ogg",
                "-c",
                "copy",
                "-fflags",
                "+bitexact",
                "-f",
                "ogg",
                "pipe:1",
            ]
            .map(Into::into),
        )
        .unwrap()
        .remove(0);
        let mut writer =
            Writer::new(Box::new(sink.clone()), &job, &Dictionary::new()).with_chain(Some(chain));
        let mut track = Stream::new(0, CodecId::Opus);
        track.sample_rate = 48000;
        track.channels = 1;
        track.extradata = head;
        writer.write_header(&[track]).unwrap();
        for idx in 0..4u8 {
            let mut p = AudioPacket::from_data(0, vec![0xf8, idx, idx + 1]);
            if idx == 1 || idx == 3 {
                p.flags.end_of_stream = true;
                p.discard_padding = 120;
            }
            writer.write_packet(&p).unwrap();
        }
        writer.write_trailer().unwrap();
        let data = sink.0.lock().unwrap().clone();
        let mut file = source(&data);
        let layout = Layout::scan(&mut file, data.len() as u64, &data)
            .unwrap()
            .unwrap();
        assert_eq!(layout.links.len(), 2);
        assert_eq!(layout.links[0].comments[0].1, "First");
        assert_eq!(layout.links[1].comments[0].1, "Second");
        let mut reader = Reader::new(file, layout);
        let p0 = reader.read_packet().unwrap();
        let p1 = reader.read_packet().unwrap();
        let p2 = reader.read_packet().unwrap();
        let p3 = reader.read_packet().unwrap();
        assert_eq!((p0.pts, p1.pts), (Some(-312), Some(648)));
        // 链路 1 末包有效时长 960 - 120 = 840，链路 2 从 648 + 840 = 1488 连续递增。
        assert_eq!((p2.pts, p3.pts), (Some(1488), Some(2448)));
        assert_eq!(reader.last_meta.as_ref().unwrap().meta_link, None);
        assert!(matches!(reader.read_packet(), Err(Error::Eof)));
    }
}

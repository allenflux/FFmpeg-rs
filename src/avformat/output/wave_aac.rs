// SPDX-License-Identifier: LGPL-2.1-or-later
//! 单轨 AAC 的 RIFF/WAVE 写入，字段布局对应 FFmpeg 的 wavenc.c 与 riffenc.c。
//! 除文件头外仅保留长度和时间范围，音频包立即交给 AVIO，不缓存整段音频。
use super::*;
use std::io::Write;

pub(super) struct Writer {
    io: avio::Access,
    seekable: bool,
    bitexact: bool,
    header: Vec<u8>,
    start: u64,
    fact: usize,
    data_size: u32,
    span: Option<(i64, i64, i64)>,
    frame_size: i64,
    metadata_error: bool,
}

fn append_u16(data: &mut Vec<u8>, n: u16) {
    data.extend_from_slice(&n.to_le_bytes());
}

fn append_u32(data: &mut Vec<u8>, n: u32) {
    data.extend_from_slice(&n.to_le_bytes());
}

impl Writer {
    pub(super) fn new(
        mut io: avio::Access,
        st: &mut AvStream,
        src: &Stream,
        flags: i32,
    ) -> Result<Self, i32> {
        // SAFETY: 写头期间编码参数属于当前流，额外数据已在 translate 里复制并验证长度。
        let p = unsafe { st.codecpar.as_mut() }.ok_or(EINVAL)?;
        let channels = u16::try_from(p.ch_layout.nb_channels).map_err(|_| EINVAL)?;
        if p.codec_type != 1
            || !(1..=64).contains(&channels)
            || p.sample_rate <= 0
            || p.bit_rate < 0
        {
            return Err(EINVAL);
        }
        let tag = match p.codec_tag {
            0 | 0xff if !src.extradata.is_empty() => 0xff,
            0x1610 => 0x1610,
            _ => return Err(ENOSYS),
        };
        let bps = match p.bits_per_coded_sample {
            0 => 16,
            n => u16::try_from(n).map_err(|_| EINVAL)?,
        };
        let rate = u32::try_from(p.bit_rate / 8).map_err(|_| EINVAL)?;
        let native = p.ch_layout.order == 1;
        let mask = if native { p.ch_layout.mask } else { 0 };
        let extended =
            (native && !matches!((channels, mask), (1, 4) | (2, 3))) || p.sample_rate > 48000;
        let suffix = if extended {
            22
        } else if tag == 0x1610 {
            12
        } else {
            0
        };
        let cb = u16::try_from(src.extradata.len() + suffix).map_err(|_| EINVAL)?;
        let fmt_len = (18 + u32::from(cb)).next_multiple_of(2);
        let mut h = Vec::new();
        h.try_reserve_exact(fmt_len as usize + 40)
            .map_err(|_| ENOMEM)?;
        h.extend_from_slice(b"RIFF");
        append_u32(&mut h, u32::MAX);
        h.extend_from_slice(b"WAVEfmt ");
        append_u32(&mut h, fmt_len);
        append_u16(&mut h, if extended { 0xfffe } else { tag });
        append_u16(&mut h, channels);
        append_u32(&mut h, p.sample_rate as u32);
        append_u32(&mut h, rate);
        append_u16(&mut h, 768 * channels);
        append_u16(&mut h, bps);
        append_u16(&mut h, cb);
        if extended {
            append_u16(&mut h, bps);
            append_u32(&mut h, if mask < 0x40000 { mask as u32 } else { 0 });
            for word in [u32::from(tag), 0x00100000, 0xaa000080, 0x719b3800] {
                append_u32(&mut h, word);
            }
        } else if tag == 0x1610 {
            // HEAACWAVEFORMAT 中，配置区为空时才使用 ADTS 有头包。
            append_u16(&mut h, u16::from(src.extradata.is_empty()));
            append_u16(&mut h, 0xfe);
            h.extend_from_slice(&[0; 8]);
        }
        h.extend_from_slice(&src.extradata);
        if h.len() & 1 != 0 {
            h.push(0);
        }
        let seekable = io.can_seek();
        let mut fact = 0;
        if seekable {
            h.extend_from_slice(b"fact");
            append_u32(&mut h, 4);
            fact = h.len();
            append_u32(&mut h, 0);
        }
        p.codec_tag = tag.into();
        st.time_base = Ratio {
            num: 1,
            den: p.sample_rate,
        };
        st.pts_wrap_bits = 64;
        Ok(Self {
            io,
            seekable,
            bitexact: flags & 0x400 != 0,
            header: h,
            start: 0,
            fact,
            data_size: 0,
            span: None,
            frame_size: i64::from(p.frame_size.max(0)),
            metadata_error: false,
        })
    }

    fn info(&mut self, tags: &Dictionary) -> Result<(), ()> {
        let h = &mut self.header;
        let start = h.len();
        h.try_reserve(20).map_err(|_| ())?;
        h.extend_from_slice(b"LIST\0\0\0\0INFO");
        for (id, key) in [
            ("IART", "artist"),
            ("ICMT", "comment"),
            ("ICOP", "copyright"),
            ("ICRD", "date"),
            ("IGNR", "genre"),
            ("ILNG", "language"),
            ("INAM", "title"),
            ("IPRD", "album"),
            ("IPRT", "track"),
            ("ISFT", "encoder"),
            ("ISMP", "timecode"),
            ("ITCH", "encoded_by"),
        ] {
            let value = if id == "ISFT" && !self.bitexact {
                // 目标 libavformat 63.21.102 的缺省软件标识。
                "Lavf63.21.102"
            } else {
                tags.get(id).or_else(|| tags.get(key)).unwrap_or("")
            };
            if value.is_empty() {
                continue;
            }
            let len = value.len().checked_add(1).ok_or(())?;
            if h.len().saturating_add(len) > (crate::limits::memory_bytes() / 64).min(1 << 24) {
                return Err(());
            }
            h.try_reserve(len + 17).map_err(|_| ())?;
            h.extend_from_slice(id.as_bytes());
            append_u32(h, len as u32);
            h.extend_from_slice(value.as_bytes());
            h.push(0);
            if len & 1 != 0 {
                h.push(0);
            }
        }
        if h.len() == start + 12 {
            h.truncate(start);
        } else {
            let size = (h.len() - start - 8) as u32;
            h[start + 4..start + 8].copy_from_slice(&size.to_le_bytes());
        }
        Ok(())
    }
}

impl Muxer for Writer {
    fn set_metadata(&mut self, metadata: &Dictionary) {
        self.metadata_error = self.info(metadata).is_err();
    }
    fn write_header(&mut self, _: &[Stream]) -> rff_core::Result<()> {
        if self.metadata_error {
            return Err(io::Error::from(io::ErrorKind::OutOfMemory).into());
        }
        self.start = self.io.stream_position()?;
        self.header.extend_from_slice(b"data");
        append_u32(&mut self.header, u32::MAX);
        self.io.write_all(&self.header)?;
        Ok(())
    }
    fn write_packet(&mut self, packet: &rff_core::Packet) -> rff_core::Result<()> {
        // 不把超出 RIFF 32 位长度的包写进文件，避免回填长度截断。
        let next = u64::from(self.data_size) + packet.data.len() as u64;
        if next + (next & 1) + self.header.len() as u64 - 8 > u64::from(u32::MAX) {
            return Err(io::Error::from_raw_os_error(27).into());
        }
        self.io.write_all(&packet.data)?;
        self.data_size = next as u32;
        let duration = if packet.duration > 0 {
            packet.duration
        } else {
            self.frame_size
        };
        let pts = packet
            .pts
            .or(packet.dts)
            .unwrap_or_else(|| self.span.map_or(0, |(_, last, d)| last.saturating_add(d)));
        let (first, last, _) = self.span.unwrap_or((pts, pts, 0));
        self.span = Some((first.min(pts), last.max(pts), duration));
        Ok(())
    }
    fn write_trailer(&mut self) -> rff_core::Result<()> {
        if self.seekable {
            if self.data_size & 1 != 0 {
                self.io.write_all(&[0])?;
            }
            let end = self.io.stream_position()?;
            let file_len = self.header.len() as u64
                + u64::from(self.data_size)
                + u64::from(self.data_size & 1);
            if self.start.checked_add(file_len) != Some(end) {
                return Err(Error::invalid("WAV 输出位置已改变"));
            }
            // 只回填三个长度字段，不覆盖音频数据。空轨在基准版本中写入 1。
            let samples = self.span.map_or(1, |(first, last, d)| {
                i128::from(last) - i128::from(first) + i128::from(d)
            });
            let count = u32::try_from(samples).map_err(|_| Error::invalid("WAV 采样数溢出"))?;
            for (at, value) in [
                (4, (file_len - 8) as u32),
                (self.fact, count),
                (self.header.len() - 4, self.data_size),
            ] {
                self.io.seek(SeekFrom::Start(self.start + at as u64))?;
                self.io.write_all(&value.to_le_bytes())?;
            }
            self.io.seek(SeekFrom::Start(end))?;
        }
        self.io.flush()?;
        Ok(())
    }
}

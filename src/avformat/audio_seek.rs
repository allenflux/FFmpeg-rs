// SPDX-License-Identifier: LGPL-2.1-or-later
//! 统一将时间基转换到解码采样数，区分首部填充和定位所需的解码预卷。
use super::*;
use crate::options::Job;

pub(super) static AAC: rff_format::Format = rff_format::Format {
    name: "aac",
    long_name: "raw ADTS AAC (Advanced Audio Coding)",
    extensions: &["aac", "adts"],
    demuxer: None,
    muxer: None,
    muxer_path: None,
    probe: None,
    mux_caps: rff_format::MuxCaps::NONE,
};

pub(crate) fn adts_offset(head: &[u8]) -> Option<u64> {
    let pos = crate::probe::id3_len(head)?;
    let h = rff_codec_aac::rusty_aac::parse_adts(head.get(pos..)?).ok()?;
    (h.frame_length > h.header_len).then_some(pos as u64)
}

pub(crate) fn parse(text: &str, old: i32) -> Result<i32, &'static str> {
    seek::parse(text, old).map_err(|_| "无效的 seek_flags")
}

#[derive(Default)]
pub(crate) struct Timing {
    origin: u32,
    frame: u32,
    pages: Vec<(i64, u64)>,
    pub format: Option<&'static str>,
    pub sbr: bool,
}

impl Timing {
    pub(crate) fn init(
        &mut self,
        fmt: &str,
        file: &mut File,
        head: &[u8],
        len: u64,
    ) -> io::Result<()> {
        self.format = match fmt {
            "mov" | "mp4" => {
                self.origin = crate::probe::itunes_delay(file, len).unwrap_or(0);
                file.rewind()?;
                Some("mov")
            }
            "mp3" => {
                self.origin = crate::probe::mp3_padding(head).unwrap_or(0);
                Some("mp3")
            }
            "ogg" => {
                self.pages = crate::probe::ogg_pages(file, len)?;
                file.rewind()?;
                Some("ogg")
            }
            "caf" => {
                if let Some(frame) = head.get(40..44) {
                    self.frame = u32::from_be_bytes(
                        frame.try_into().map_err(|_| io::ErrorKind::InvalidData)?,
                    );
                }
                if head.get(28..32) == Some(b"aac ") {
                    let (mut reader, _) =
                        crate::probe::CafReader::open(file.try_clone()?, head, len)?;
                    if let Ok(streams) = reader.read_header() {
                        let s = &streams[0];
                        self.origin = (s.codec_delay_ns as f64 * f64::from(s.sample_rate) / 1e9)
                            .round() as u32;
                    }
                    file.rewind()?;
                }
                Some("caf")
            }
            _ => None,
        };
        Ok(())
    }

    pub(crate) fn adjust(
        &self,
        job: &Job,
        stream: &Stream,
        window: &mut (f64, Option<f64>),
    ) -> crate::media::Result<i64> {
        if !job.input_seek || (job.seek_flags == 0 && !job.noaccurate_seek) {
            return Ok(0);
        }
        let rate = i64::from(stream.sample_rate);
        if rate == 0 {
            return Err("定位需要有效采样率".into());
        }
        let hz = rate as f64;
        if matches!(self.format, Some("mov" | "mp3" | "caf"))
            && self.origin != 0
            && window.0 == job.start
        {
            let delay = f64::from(self.origin) / hz;
            window.0 += delay;
            window.1 = window.1.map(|n| n + delay);
        }
        if !job.noaccurate_seek {
            return Ok(0);
        }
        let first = (window.0 * hz).round() as i64;
        let skip = (first - (job.start * hz).round() as i64).max(0);
        let use_preroll = job.seek_flags & seek::PREROLL != 0;
        let start = if self.format == Some("ogg") && stream.codec_id == CodecId::Opus {
            let delay = ogg::skip(&stream.extradata).ok_or("无效的 Opus 头")?;
            let preroll = if use_preroll {
                i64::from(ogg::PREROLL)
            } else {
                0
            };
            let target = first
                .saturating_sub(preroll)
                .saturating_add(i64::from(delay));
            let page = self.pages.partition_point(|&(end, _)| end <= target);
            // 第一页已由解码器扣掉 pre-skip；后续页从上一页 granule 处起算。
            if page == 0 {
                0
            } else {
                self.pages[page - 1]
                    .0
                    .saturating_sub(i64::from(delay))
                    .saturating_add(preroll)
            }
        } else {
            let (frame, preroll) =
                match stream.codec_id {
                    CodecId::Aac if matches!(self.format, Some("mov" | "aac" | "caf")) => {
                        if self.sbr { (2048, 4096) } else { (1024, 1024) }
                    }
                    CodecId::Mp3 => (
                        if rate >= 32000 { 1152 } else { 576 },
                        i64::from(crate::probe::mp3_preroll(
                            stream.sample_rate,
                            stream.channels == 1,
                        )),
                    ),
                    CodecId::Opus if self.format == Some("caf") && self.frame != 0 => {
                        (i64::from(self.frame), 0)
                    }
                    _ => return Err("当前解码路径不支持该格式的非精确定位".into()),
                };
            let preroll = if use_preroll { preroll } else { 0 };
            // 预卷目标不可早于可播放起点。CAF 的索引从首个压缩包开始，起点可落在包内。
            let target = first.saturating_sub(preroll).max(skip);
            if target <= skip && self.format != Some("caf") && self.format != Some("aac") {
                skip
            } else {
                (target / frame * frame).saturating_add(preroll).max(skip)
            }
        };
        let duration = window.1.map(|end| end - window.0);
        window.0 = start as f64 / hz;
        window.1 = duration.map(|d| window.0 + d);
        Ok(start - first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn seek_flags_support_relative_updates_and_reject_unknown_bits_by_name() {
        assert_eq!(parse("any+preroll", 0), Ok(20));
        assert_eq!(parse("-any", 20), Ok(16));
        assert_eq!(parse("+any", 16), Ok(20));
        assert_eq!(parse("0", 20), Ok(0));
        for bad in ["", "unknown", "preroll+", "any--any"] {
            assert!(parse(bad, 0).is_err());
        }
    }

    #[test]
    fn failed_adts_seek_keeps_the_current_frame_and_byte_position() {
        // AAC-LC 单声道静音帧。包头声明总长度 11 字节。
        let frame = [
            0xff, 0xf1, 0x4c, 0x40, 0x01, 0x7f, 0xfc, 0x01, 0x18, 0x20, 0x07,
        ];
        let mut data = vec![0; 13];
        for _ in 0..3 {
            data.extend(frame);
        }
        let (mut reader, _) =
            crate::probe::AdtsReader::open(std::io::Cursor::new(data), 13).unwrap();
        let first = reader.read_packet().unwrap();
        assert_eq!(reader.pos, 13);
        assert!(!reader.seek_packet(i64::MAX, false).unwrap());
        assert_eq!(reader.read_packet().unwrap().pts, Some(first.duration));
        assert_eq!(reader.pos, 24);
        assert!(reader.seek_packet(first.duration - 1, true).unwrap());
        assert_eq!(reader.read_packet().unwrap().pts, Some(0));
        assert_eq!(reader.pos, 13);
    }
}

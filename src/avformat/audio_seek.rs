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

/// 对齐 libavformat/demux.c 的 end_trim_padding。Opus 解码始终用 48 kHz，
/// 而 MOV 的 stts 可以使用毫秒。完整的 2.5 ms 包记成 2 个刻度时不应裁剪。
pub(crate) fn opus_tail(tb: rff_core::Rational, valid: i64, samples: i64) -> u32 {
    if tb.num <= 0 || tb.den <= 0 || valid <= 0 || !(1..=5760).contains(&samples) {
        return 0;
    }
    let scale = i64::from(tb.num) * 48000;
    let den = i64::from(tb.den);
    if scale > den && samples * den / scale <= valid {
        return 0;
    }
    let used = (i128::from(valid) * i128::from(scale) + i128::from(den / 2)) / i128::from(den);
    (i128::from(samples) - used).max(0) as u32
}

#[derive(Default)]
pub(crate) struct Timing {
    pub(crate) mkv_time_base: Option<rff_core::Rational>,
    pub(crate) mp3_tags: Vec<(String, String)>,
    origin: u32,
    trim: Option<(u32, u32, u64)>,
    aac_track: Option<usize>,
    edit_end: Option<f64>,
    landing: Option<(Option<usize>, f64)>,
    laces: std::collections::BTreeMap<usize, (u64, Option<crate::probe::Lace>)>,
    frame: u32,
    pages: Vec<(i64, u64)>,
    pub format: Option<&'static str>,
    pub sbr: bool,
}

impl Timing {
    pub(crate) fn copy_padding(&self, index: usize) -> Option<(u32, u32, u64)> {
        self.trim.filter(|_| self.aac_track == Some(index))
    }
    pub(crate) fn init_mp4(
        &mut self,
        file: &mut (impl std::io::Read + std::io::Seek),
        len: u64,
    ) -> io::Result<()> {
        self.trim = crate::probe::itunes_trim(file, len);
        self.format = Some("mov");
        file.rewind()
    }

    pub(crate) fn init(
        &mut self,
        fmt: &str,
        file: &mut File,
        head: &[u8],
        len: u64,
    ) -> io::Result<()> {
        self.format = match fmt {
            "mov" | "mp4" => {
                return self.init_mp4(file, len);
            }
            // 只有定位才需要扫描块索引。较大的文件保留原本的顺序读包路径。
            "matroska" | "webm" if len <= (crate::limits::memory_bytes() / 8) as u64 => {
                Some("matroska")
            }
            "flv" => Some("flv"),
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

    // iTunes 只描述首条 AAC 轨。已有编辑列表时，解复用器已将预卷映射为负时间戳。
    pub(crate) fn select_aac(&mut self, streams: &[Stream], index: &dyn rff_format::SampleIndex) {
        if let Some(s) = streams.iter().find(|s| s.codec_id == CodecId::Aac) {
            self.sbr = s.time_base.num == 1
                && s.time_base.den > 0
                && s.sample_rate == 2 * s.time_base.den as u32;
            match index.edit_list(s.index) {
                [] => self.aac_track = Some(s.index),
                [edit]
                    if self.sbr
                        && edit.media_time > 0
                        && edit.media_rate == 65536
                        && edit.segment_duration > 0 =>
                {
                    if let Some(scale) = index.movie_timescale().filter(|v| *v > 0) {
                        self.aac_track = Some(s.index);
                        self.trim = None;
                        self.edit_end = Some(edit.segment_duration as f64 / f64::from(scale));
                    }
                }
                _ => {}
            }
        }
    }
    // Matroska 多帧块的位置由整个块的时长计算。沿用 ffprobe 对相邻帧的
    // 索引判断，避免分摊单个时间刻度时逐帧丢失余数。
    pub(crate) fn correct_mkv(
        &mut self,
        stream: &Stream,
        index: &dyn rff_format::SampleIndex,
        packet: &mut rff_core::Packet,
    ) {
        let (position, lace) = self.laces.entry(stream.index).or_default();
        crate::probe::Lace::correct(lace, index, stream, *position, packet);
        *position = position.saturating_add(1);
    }

    // 输入端 -ss 在选择输出轨道之前定位。视频输入从同步包开始，
    // 纯音频则取目标之前的最后一个音频包。保留实际包时间而非毫秒取整后的帧长。
    pub(crate) fn locate_mkv(
        &mut self,
        streams: &[Stream],
        index: &dyn rff_format::SampleIndex,
        start: f64,
    ) {
        let Some(a) = streams
            .iter()
            .find(|s| matches!(s.codec_id, CodecId::Aac | CodecId::Opus))
        else {
            return;
        };
        let primary = streams
            .iter()
            .find(|s| s.media_type == MediaType::Video)
            .unwrap_or(a);
        let tick = primary.time_base.as_f64();
        let Some(key) = index
            .sync_at_or_before(primary.index, (start / tick).round() as i64)
            .and_then(|n| index.sample_info(primary.index, n))
        else {
            return;
        };
        let mut at = key.pts as f64 * tick;
        if primary.index != a.index {
            let tb = a.time_base.as_f64();
            let mut low = 0;
            let mut high = index.sample_count(a.index);
            while low < high {
                let mid = low + (high - low) / 2;
                let Some(frame) = index.sample_info(a.index, mid) else {
                    return;
                };
                if frame.pts as f64 * tb < at {
                    low = mid + 1;
                } else {
                    high = mid;
                }
            }
            let Some(frame) = index.sample_info(a.index, low) else {
                return;
            };
            at = frame.pts as f64 * tb;
        }
        self.landing = Some((Some(a.index), at.max(0.)));
    }
    // FLV 的时间戳以毫秒为单位。跳过每个标签的媒体载荷，只读标签头、
    // 视频帧类型和 AAC 包类型。遇到新关键帧时重置候选音频位置。
    pub(crate) fn locate_flv(
        &mut self,
        file: &mut File,
        head: &[u8],
        len: u64,
        start: f64,
    ) -> io::Result<()> {
        let Some(offset) = head.get(5..9).and_then(|s| s.try_into().ok()) else {
            return Ok(());
        };
        let mut pos = u64::from(u32::from_be_bytes(offset)) + 4;
        let video = head[4] & 1 != 0;
        let target = (start * 1000.).round() as u32;
        let mut audio = None;
        let mut h = [0; 13];
        while pos + 13 <= len {
            file.seek(SeekFrom::Start(pos))?;
            file.read_exact(&mut h)?;
            let size = u32::from_be_bytes([0, h[1], h[2], h[3]]);
            let ts = u32::from_be_bytes([h[7], h[4], h[5], h[6]]);
            pos += 15 + u64::from(size);
            if pos > len {
                break;
            }
            if h[0] == 9 && size >= 2 && h[11] >> 4 == 1 && (h[11] & 15 != 7 || h[12] == 1) {
                if ts > target {
                    break;
                }
                audio = None;
            }
            if h[0] == 8 && size >= 2 && (h[11] >> 4 != 10 || h[12] == 1) {
                if !video && ts > target {
                    break;
                }
                if !video || audio.is_none() {
                    audio = Some(ts);
                }
                if video && ts > target {
                    break;
                }
            }
        }
        file.rewind()?;
        self.landing = audio.map(|ts| (None, f64::from(ts) / 1000.));
        Ok(())
    }

    pub(crate) fn adjust(
        &self,
        job: &Job,
        stream: &Stream,
        window: &mut (f64, Option<f64>),
    ) -> crate::media::Result<i64> {
        if self.aac_track == Some(stream.index)
            && stream.codec_id == CodecId::Aac
            && let Some((delay, padding, samples)) = self.trim
            && stream.time_base.num > 0
            && stream.time_base.den > 0
        {
            let tb = stream.time_base.as_f64();
            let delay = f64::from(delay) * tb;
            window.0 += delay;
            window.1 = window.1.map(|end| end + delay);
            if padding > 0
                && let Some(duration) = stream.duration
                && duration > i64::from(padding)
                && (duration as u64) > samples
            {
                let end = (duration - i64::from(padding)) as f64 * tb;
                window.1 = Some(window.1.map_or(end, |t| t.min(end)));
            }
        }
        if self.aac_track == Some(stream.index)
            && self.sbr
            && (self.trim.is_some_and(|t| t.0 > 0) || self.edit_end.is_some())
        {
            // 按轨道时间基剪去预卷后，还需要补偿双采样率滤波器的延迟。
            if let Some(end) = self.edit_end {
                window.1 = Some(window.1.map_or(end, |t| t.min(end)));
            }
            let delay = crate::audio::SBR_DELAY as f64 / f64::from(stream.sample_rate);
            window.0 += delay;
            window.1 = window.1.map(|end| end + delay);
        }
        if !job.input_seek || (job.seek_flags == 0 && !job.noaccurate_seek) {
            return Ok(0);
        }
        let rate = i64::from(stream.sample_rate);
        if rate == 0 {
            return Err("定位需要有效采样率".into());
        }
        let hz = rate as f64;
        if matches!(self.format, Some("mp3" | "caf")) && self.origin != 0 && window.0 == job.start {
            let delay = f64::from(self.origin) / hz;
            window.0 += delay;
            window.1 = window.1.map(|n| n + delay);
        }
        if self.aac_track == Some(stream.index) && self.sbr {
            // 输入端定位先落到容器时间基，再进入扩展后的采样时钟。
            let tb = stream.time_base.as_f64();
            let delta = (job.start / tb).round() * tb - job.start;
            window.0 += delta;
            window.1 = window.1.map(|end| end + delta);
        }
        if !job.noaccurate_seek {
            return Ok(0);
        }
        if let Some((track, at)) = self.landing
            && track.is_none_or(|id| id == stream.index)
            && matches!(stream.codec_id, CodecId::Aac | CodecId::Opus)
        {
            window.1 = window.1.map(|end| end - window.0 + at);
            window.0 = at;
            return Ok(((at - job.start) * hz).round() as i64);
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
    fn coarse_opus_timestamps_preserve_full_packets() {
        use rff_core::Rational;
        let ms = Rational::new(1, 1000);
        assert_eq!(opus_tail(ms, 2, 120), 0);
        assert_eq!(opus_tail(ms, 1, 120), 72);
        assert_eq!(opus_tail(Rational::new(1, 32000), 639, 960), 1);
        assert_eq!(opus_tail(Rational::new(1, 48000), 622, 960), 338);
        assert_eq!(opus_tail(ms, i64::MAX, 960), 0);
    }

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

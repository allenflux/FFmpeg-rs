//! 静态 DASH。每轨最多暂存一个分片，每个分片的最后一包等下一包 DTS 到达再定长。
//! 尾包优先使用自身的 duration，以免把不足 1024 个采样点的 AAC 结尾拉长。
mod init;
use super::*;
use rff_core::Result;
use rff_format::nal::{self, NalSampleWriter, Stored};
use rff_format_mp4::fmp4::{FragSample, media_segment_with_offsets};
use std::fmt::Write as _;

pub(super) struct Dash {
    dir: PathBuf,
    seconds: f64,
    tracks: Vec<Track>,
    limit: usize,
}
impl Dash {
    pub(super) fn new(dir: PathBuf, seconds: f64) -> Self {
        // 为 fMP4 封装时的临时副本、各路编解码器和输入队列保留空间。
        Self {
            dir,
            seconds,
            tracks: Vec::new(),
            limit: (limits::memory_bytes() / 12).min(256 << 20),
        }
    }
}
struct Track {
    id: u32,
    stream: Stream,
    nal: Option<NalSampleWriter>,
    config: Vec<u8>,
    scale: u32,
    target: u64,
    // 以首包 DTS 为解码零点，首个可见的 PTS 为展示零点。两者相差编辑表延迟。
    origin: i64,
    segment_start: i128,
    video_cut: Option<i128>,
    edit: u64,
    last_dts: i64,
    last_duration: u32,
    base: u64,
    span: u64,
    shown: u64,
    samples: Vec<FragSample>,
    offsets: Vec<i64>,
    buffered: usize,
    peak: u32,
    timeline: Vec<u64>,
}
impl Track {
    fn new(stream: &Stream, seconds: f64) -> Result<Self> {
        let tb = stream.time_base;
        if tb.num <= 0 || tb.den <= 0 || stream.extradata.len() > 65536 {
            return Err(Error::invalid("DASH 时间基无效或初始化数据过长"));
        }
        let (nal, config, scale) = match stream.codec_id {
            CodecId::H264 => {
                if !(1..=65535).contains(&stream.width) || !(1..=65535).contains(&stream.height) {
                    return Err(Error::invalid("DASH 画面尺寸无效"));
                }
                let config = nal::record_with_4byte_lengths(&stream.extradata, false)
                    .or_else(|| avc::avcc_record_from_extradata(&stream.extradata))
                    .unwrap_or_default();
                (
                    Some(NalSampleWriter::new(&stream.extradata, false)),
                    config,
                    tb.den as u32,
                )
            }
            CodecId::Aac => {
                if stream.sample_rate == 0 || stream.channels == 0 {
                    return Err(Error::invalid("DASH 缺少 AAC 采样率或声道数"));
                }
                let config = if stream.extradata.is_empty() {
                    rff_format::aac::audio_specific_config(stream.sample_rate, stream.channels)
                } else {
                    stream.extradata.clone()
                };
                (None, config, stream.sample_rate)
            }
            _ => return Err(Error::unsupported("DASH 当前支持 H.264 与 AAC")),
        };
        Ok(Self {
            id: stream.index as u32,
            stream: stream.clone(),
            nal,
            config,
            scale,
            target: (seconds * f64::from(scale)).ceil().max(1.) as u64,
            origin: 0,
            segment_start: 0,
            video_cut: None,
            edit: 0,
            last_dts: 0,
            last_duration: 0,
            base: 0,
            span: 0,
            shown: 0,
            samples: vec![],
            offsets: vec![],
            buffered: 0,
            peak: 0,
            timeline: vec![],
        })
    }
    fn video(&self) -> bool {
        self.nal.is_some()
    }
    fn ticks(&self, t: i64) -> Result<i64> {
        let tb = self.stream.time_base;
        let v = i128::from(t) * i128::from(tb.num) * i128::from(self.scale);
        let d = i128::from(tb.den);
        i64::try_from((v + v.signum() * (d / 2)) / d).map_err(|_| Error::invalid("DASH 时间戳溢出"))
    }
    fn packet(&mut self, p: &Packet, dir: &Path, available: usize) -> Result<()> {
        if p.data.is_empty() {
            return Err(Error::invalid("DASH 不接受空包"));
        }
        let dts = self.ticks(
            p.dts
                .or(p.pts)
                .ok_or_else(|| Error::invalid("DASH 缺少时间戳"))?,
        )?;
        let pts = match p.pts {
            Some(t) => self.ticks(t)?,
            None => dts,
        };
        let offset = pts.saturating_sub(dts);
        if i32::try_from(offset).is_err() {
            return Err(Error::invalid("DASH 显示时间偏移超出范围"));
        }
        let key = !self.video() || p.flags.keyframe;
        if self.samples.is_empty() {
            self.origin = dts;
            self.segment_start = i128::from(pts);
            self.edit = pts.max(0).saturating_sub(dts).max(0) as u64;
        } else {
            let delta = u32::try_from(dts.saturating_sub(self.last_dts))
                .ok()
                .filter(|&n| n > 0)
                .ok_or_else(|| Error::invalid("DASH 需要严格递增的解码时间戳"))?;
            self.last_duration = delta;
            self.finish_sample(delta)?;
            // SegmentTimeline 以每个实际分片的开始为基准。首片包含负 PTS 的预热包，
            // 因此 AAC 第一段的可播放时长可能比目标时长短一帧。
            let due = i128::from(pts) - self.segment_start >= i128::from(self.target);
            let sync = self.video_cut.is_some_and(|at| i128::from(dts) >= at);
            if key && (due || sync) && self.shown > self.span {
                self.flush(dir)?;
                self.video_cut = None;
                self.segment_start =
                    i128::from(self.origin) + i128::from(self.edit) + i128::from(self.shown);
            }
        }
        // Annex B 转换为四字节长度前缀，原本就是 AVCC 的数据按已有长度字段校验。
        let needed = p.data.len().saturating_add(256);
        if self.buffered.saturating_add(needed) > available {
            return Err(Error::invalid(
                "DASH 当前分片超过内存预算，请缩短分片或关键帧间隔",
            ));
        }
        let data = if let Some(writer) = &mut self.nal {
            let mut bytes = Vec::new();
            match writer.write(&p.data, &mut bytes).map_err(Error::invalid)? {
                Stored::Verbatim => p.data.clone(),
                Stored::Converted { params } => {
                    if self.config.is_empty()
                        && let (Some(sps), Some(pps)) = (params.sps, params.pps)
                    {
                        if sps.len() > 32760 || pps.len() > 32760 {
                            return Err(Error::invalid("DASH 参数集过大"));
                        }
                        self.config = avc::build_avcc_record(sps, pps);
                    }
                    bytes
                }
            }
        } else {
            p.data.clone()
        };
        if data.is_empty() {
            return Err(Error::invalid("DASH 缺少媒体样本"));
        }
        self.buffered = self
            .buffered
            .saturating_add(data.capacity().saturating_add(256));
        if self.buffered > available {
            return Err(Error::invalid("DASH 分片超过内存预算"));
        }
        let duration = if p.duration > 0 {
            u32::try_from(self.ticks(p.duration)?)
                .map_err(|_| Error::invalid("DASH 单帧时长过大"))?
        } else {
            0
        };
        self.last_dts = dts;
        self.samples.push(FragSample {
            data,
            keyframe: key,
            duration,
        });
        self.offsets.push(offset);
        Ok(())
    }
    fn finish_sample(&mut self, duration: u32) -> Result<()> {
        let Some(last) = self.samples.last_mut() else {
            return Err(Error::invalid("DASH 音视频轨没有样本"));
        };
        last.duration = duration;
        let end = i128::from(self.last_dts) - i128::from(self.origin)
            + i128::from(self.offsets.last().copied().unwrap_or_default())
            + i128::from(duration)
            - i128::from(self.edit);
        self.shown = self
            .shown
            .max(u64::try_from(end.max(0)).map_err(|_| Error::invalid("DASH 展示时长溢出"))?);
        Ok(())
    }
    fn flush(&mut self, dir: &Path) -> Result<()> {
        if self.timeline.len() >= 16384 {
            return Err(Error::invalid("DASH 分片数量超限"));
        }
        let elapsed = self
            .shown
            .checked_sub(self.span)
            .filter(|&d| d > 0)
            .ok_or_else(|| Error::invalid("DASH 分片没有可展示样本"))?;
        let sequence = self.timeline.len() as u32 + 1;
        let offsets = self
            .offsets
            .iter()
            .any(|&n| n != 0)
            .then_some(self.offsets.as_slice());
        let bytes =
            media_segment_with_offsets(sequence, self.id + 1, self.base, &self.samples, offsets);
        self.peak = self
            .peak
            .max((bytes.len() as f64 * 8. * f64::from(self.scale) / elapsed as f64).ceil() as u32);
        let index = init::prefix(self, bytes.len(), elapsed)?;
        let mut file =
            File::create(dir.join(format!("chunk-stream{}-{sequence:05}.m4s", self.id)))?;
        file.write_all(&index)?;
        file.write_all(&bytes)?;
        let step = self
            .samples
            .iter()
            .map(|s| u64::from(s.duration))
            .sum::<u64>();
        self.base = self
            .base
            .checked_add(step)
            .ok_or_else(|| Error::invalid("DASH 时间轴溢出"))?;
        self.timeline.push(elapsed);
        self.span = self.shown;
        // 大分片不能让每条轨道都长期保留峰值容量，归还后再开放这部分内存预算。
        self.samples = Vec::new();
        self.offsets = Vec::new();
        self.buffered = 0;
        Ok(())
    }
    fn finish(&mut self, dir: &Path, xml: &mut String) -> Result<()> {
        let duration = self.samples.last().map_or(0, |s| s.duration);
        let last = if duration != 0 {
            duration
        } else if self.last_duration != 0 {
            self.last_duration
        } else if self.video() {
            (self.scale / 25).max(1)
        } else {
            1024
        };
        self.finish_sample(last)?;
        // MPD 采用实际可听长度，而 fMP4 的 trun 保存完整的 AAC 编码帧时长。
        if let Some(frame) = crate::media::movie::frame_length(&self.stream)
            && i64::from(last) < frame
            && let Some(sample) = self.samples.last_mut()
        {
            sample.duration = frame as u32;
        }
        self.flush(dir)?;
        let id = self.id;
        let s = &self.stream;
        let (kind, codec, params) = if self.video() {
            let Some([1, a, b, c, ..]) = self.config.get(..) else {
                return Err(Error::invalid("DASH 缺少 H.264 参数集"));
            };
            (
                "video",
                format!("avc1.{a:02X}{b:02X}{c:02X}"),
                format!("width=\"{}\" height=\"{}\"", s.width, s.height),
            )
        } else {
            if self.config.len() < 2 {
                return Err(Error::invalid("DASH 缺少 AAC 初始化数据"));
            }
            (
                "audio",
                format!("mp4a.40.{}", self.config[0] >> 3),
                format!("audioSamplingRate=\"{}\"", s.sample_rate),
            )
        };
        fs::write(
            dir.join(format!("init-stream{id}.m4s")),
            init::segment(self, self.peak),
        )?;
        let _ = writeln!(
            xml,
            "    <AdaptationSet mimeType=\"{kind}/mp4\" segmentAlignment=\"true\">"
        );
        let _ = writeln!(
            xml,
            "      <Representation id=\"{id}\" codecs=\"{codec}\" bandwidth=\"{}\" {params}>",
            self.peak
        );
        let _ = writeln!(
            xml,
            "        <SegmentTemplate timescale=\"{}\" initialization=\"init-stream{id}.m4s\" media=\"chunk-stream{id}-$Number%05d$.m4s\" startNumber=\"1\">",
            self.scale
        );
        xml.push_str("          <SegmentTimeline>\n");
        // 对等长连续分片使用重复次数，限制长视频的清单大小。
        let mut start = 0;
        let mut index = 0;
        while index < self.timeline.len() {
            let n = self.timeline[index];
            let run = self.timeline[index..]
                .iter()
                .take_while(|&&value| value == n)
                .count();
            if run > 1 {
                let _ = writeln!(
                    xml,
                    "            <S t=\"{start}\" d=\"{n}\" r=\"{}\"/>",
                    run - 1
                );
            } else {
                let _ = writeln!(xml, "            <S t=\"{start}\" d=\"{n}\"/>");
            }
            start += n * run as u64;
            index += run;
        }
        xml.push_str("          </SegmentTimeline>\n        </SegmentTemplate>\n      </Representation>\n    </AdaptationSet>\n");
        Ok(())
    }
}
impl Muxer for Dash {
    fn write_header(&mut self, streams: &[Stream]) -> Result<()> {
        if !(1..=32).contains(&streams.len()) || !self.seconds.is_finite() || self.seconds <= 0. {
            return Err(Error::invalid("DASH 分片时长或轨道数无效"));
        }
        for (i, s) in streams.iter().enumerate() {
            if i != s.index {
                return Err(Error::invalid("DASH 输出轨道编号不连续"));
            }
            self.tracks.push(Track::new(s, self.seconds)?);
        }
        Ok(())
    }
    fn write_packet(&mut self, p: &Packet) -> Result<()> {
        let others = self
            .tracks
            .iter()
            .filter(|s| s.id as usize != p.stream_index)
            .map(|s| s.buffered)
            .sum::<usize>();
        let track = self
            .tracks
            .get_mut(p.stream_index)
            .ok_or_else(|| Error::invalid("DASH 轨道不存在"))?;
        let previous = track.timeline.len();
        track.packet(p, &self.dir, self.limit.saturating_sub(others))?;
        if track.video() && track.timeline.len() > previous {
            // 视频关键帧也触发尚未切分的音轨。等首个达到边界的音频包到达时再切，
            // 这样能用相邻 DTS 准确得到上一包的时长，也不会重复冲刷多路音轨。
            let dts = i128::from(track.last_dts);
            let scale = i128::from(track.scale);
            for audio in self
                .tracks
                .iter_mut()
                .filter(|s| !s.video() && !s.samples.is_empty() && s.timeline.len() <= previous)
            {
                let at = dts * i128::from(audio.scale);
                let tick = -((-at).div_euclid(scale));
                audio.video_cut = Some(audio.video_cut.unwrap_or(tick).min(tick));
            }
        }
        Ok(())
    }
    fn write_trailer(&mut self) -> Result<()> {
        let mut parts = String::new();
        let mut duration = 0f64;
        for track in &mut self.tracks {
            track.finish(&self.dir, &mut parts)?;
            duration = duration.max(track.shown as f64 / f64::from(track.scale));
            if parts.len() > 1_040_000 {
                return Err(Error::invalid("DASH 清单过长"));
            }
        }
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" profiles=\"urn:mpeg:dash:profile:isoff-main:2011\" type=\"static\" mediaPresentationDuration=\"PT{duration:.6}S\" minBufferTime=\"PT1.0S\">\n  <Period start=\"PT0S\">\n{parts}  </Period>\n</MPD>\n"
        );
        fs::write(self.dir.join("index.mpd"), xml)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn audio() -> Stream {
        let mut stream = Stream::new(0, CodecId::Aac);
        stream.time_base = Rational::new(1, 48000);
        stream.sample_rate = 48000;
        stream.channels = 1;
        stream
    }
    fn packet(pts: i64, duration: i64) -> Packet {
        let mut p = Packet::from_data(0, vec![1, 2, 3]);
        p.pts = Some(pts);
        p.dts = p.pts;
        p.duration = duration;
        p
    }
    #[test]
    fn aac_priming_and_short_final_sample() {
        let mut t = Track::new(&audio(), 1.).unwrap();
        for (pts, len) in [(-1024, 1024), (0, 1024), (1024, 640)] {
            t.packet(&packet(pts, len), Path::new("."), 4096).unwrap();
        }
        t.finish_sample(t.samples.last().unwrap().duration).unwrap();
        assert_eq!(t.edit, 1024);
        assert_eq!(t.shown, 1664);
        assert_eq!(t.samples[2].duration, 640);
    }
    #[test]
    fn rejects_over_budget_and_out_of_order_packets() {
        let mut t = Track::new(&audio(), 1.).unwrap();
        assert!(t.packet(&packet(-1024, 1024), Path::new("."), 64).is_err());
        assert!(t.samples.is_empty());
        t.packet(&packet(0, 960), Path::new("."), 4096).unwrap();
        assert!(t.packet(&packet(0, 960), Path::new("."), 4096).is_err());
        assert_eq!(t.samples.len(), 1);
    }
}

//! MP4 使用采样表做随机定位并校验包尺寸，其他可流式读取的容器按需顺序读包。
//! 逐包处理后只保留索引游标、一个 WAV 数据块和少量解码重排序信息。
use super::*;
use crate::index::Cursor;
use rff_format::Demuxer;
use std::io::{BufReader, SeekFrom};

pub(super) struct Source {
    pub size: u64,
    pub preroll: Vec<u64>,
    pub padding: Vec<u64>,
    pub(super) ogg: Option<crate::avformat::ogg::Reader<File>>,
    opus_pts: Option<i64>,
    opus_pages: Vec<(i64, u64)>,
    pub flv: Option<flv::Metadata>,
    pub ebml: Vec<u8>,
    pub programs: Vec<transport::Program>,
    pub pids: Vec<u16>,
    adts: Option<transport::Adts>,
    pub ts: Option<transport::Timeline>,
    trim: Option<(f64, f64)>,
    pub fmt: &'static str,
    pub streams: Vec<Stream>,
    pub selected: Vec<usize>,
    pub demux: Box<dyn Demuxer>,
    cursor: Option<Cursor>,
    raw_nals: bool,
    // Matroska 索引记录的是 PTS，含 B 帧的素材需按容器块位置交错读取。
    blocks: BTreeSet<(u64, usize)>,
    video_order: Vec<Vec<i64>>,
    laces: Vec<Option<Lace>>,
    block_file: Option<File>,
    clocks: Vec<crate::media::webm::packets::Clock>,
    y4m_pos: Option<u64>,
    position: Vec<u64>,
    mov_timing: Vec<crate::avformat::MovTiming>,
    wav: Option<Wave>,
    mp3_offset: Option<u64>,
}
// Matroska 中同一块多帧必须分摊整个块舍入后的时间长度，不能逐帧截断。
pub(crate) struct Lace {
    first: u64,
    count: u64,
    start: i64,
    duration: i64,
}
impl Lace {
    pub(crate) fn correct(
        state: &mut Option<Self>,
        index: &dyn rff_format::SampleIndex,
        s: &Stream,
        n: u64,
        packet: &mut Packet,
    ) {
        if state
            .as_ref()
            .is_none_or(|l| n < l.first || n - l.first >= l.count)
        {
            *state = Self::read(index, s.index, n, s);
        }
        if let Some(lace) = state {
            lace.apply(n, packet);
        }
    }

    fn read(index: &dyn rff_format::SampleIndex, i: usize, n: u64, s: &Stream) -> Option<Self> {
        let first = index.sample_info(i, n)?;
        let mut end = first.offset.checked_add(u64::from(first.size))?;
        let mut count = 1u64;
        while count < 256 {
            let Some(next) = index.sample_info(i, n.checked_add(count)?) else {
                break;
            };
            if end != next.offset {
                break;
            }
            end = end.checked_add(u64::from(next.size))?;
            count += 1;
        }
        let duration =
            (count as f64 * 1024. / f64::from(s.sample_rate) / s.time_base.as_f64()).round() as i64;
        (count > 1).then_some(Self {
            first: n,
            count,
            start: first.pts,
            duration,
        })
    }
    fn apply(&self, n: u64, packet: &mut Packet) {
        let tick =
            |k: u64| (i128::from(self.duration) * i128::from(k) / i128::from(self.count)) as i64;
        let index = n - self.first;
        let t = tick(index);
        packet.pts = Some(self.start.saturating_add(t));
        packet.dts = packet.pts;
        packet.duration = tick(index + 1) - t;
    }
}

struct Wave {
    pos: u64,
    stride: usize,
    block: usize,
    pending: Option<(Packet, usize)>,
}

impl Wave {
    fn probe(file: &mut File) -> io::Result<Option<(u64, usize)>> {
        let len = file.metadata()?.len();
        let mut offset = 12u64;
        let mut stride = 0usize;
        for _ in 0..4096 {
            if offset.saturating_add(8) > len {
                break;
            }
            file.seek(SeekFrom::Start(offset))?;
            let mut head = [0; 8];
            file.read_exact(&mut head)?;
            let size = u64::from(u32::from_le_bytes([head[4], head[5], head[6], head[7]]));
            offset += 8;
            match &head[..4] {
                b"fmt " if size >= 16 => {
                    let mut data = [0; 16];
                    file.read_exact(&mut data)?;
                    stride = u16::from_le_bytes([data[12], data[13]]) as usize;
                }
                b"data" if stride > 0 => return Ok(Some((offset, stride))),
                _ => {}
            }
            offset = offset.saturating_add(size + (size & 1));
        }
        Ok(None)
    }

    fn next(&mut self, demux: &mut dyn Demuxer) -> rff_core::Result<(Packet, Option<u64>, usize)> {
        if self.pending.is_none() {
            self.pending = Some((demux.read_packet()?, 0));
        }
        let Some((src, offset)) = &mut self.pending else {
            return Err(Error::Eof);
        };
        let frames = usize::try_from(src.duration)
            .ok()
            .filter(|&n| n > 0 && n <= src.data.len() && src.data.len() % n == 0)
            .ok_or_else(|| Error::invalid("WAV 包大小无效"))?;
        let n = self.block.min(frames - *offset);
        let step = src.data.len() / frames;
        let data = src.data[*offset * step..(*offset + n) * step].to_vec();
        let mut pkt = Packet::from_data(0, data);
        pkt.pts = src.pts.map(|v| v.saturating_add(*offset as i64));
        pkt.dts = pkt.pts;
        pkt.duration = n as i64;
        let size = n * self.stride;
        let pos = self.pos;
        self.pos = self.pos.saturating_add(size as u64);
        *offset += n;
        if *offset == frames {
            self.pending = None;
        }
        Ok((pkt, Some(pos), size))
    }
}

fn mp3_start(data: &[u8]) -> Option<u64> {
    let mut offset = 0usize;
    if data.starts_with(b"ID3") {
        offset = 10
            + data
                .get(6..10)?
                .iter()
                .fold(0usize, |n, b| n * 128 + usize::from(*b & 127));
    }
    let frame = data.get(offset..)?;
    let first = frame.get(..4)?.try_into().ok()?;
    let header = rff_codec_mp3::rusty_mp3::header::FrameHeader::parse(first).ok()?;
    let tag = 4 + 2 * usize::from(header.crc_protected) + header.side_info_len();
    if matches!(frame.get(tag..tag + 4), Some(b"Xing" | b"Info")) {
        offset += header.frame_size();
    }
    Some(offset as u64)
}

impl Source {
    pub fn open(opts: &Options, mut file: File) -> io::Result<Self> {
        let path = Path::new(&opts.input);
        file.rewind()?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(invalid("逐包探测需要可读取的普通文件"));
        }
        let mut head = [0; 8192];
        let n = file.read(&mut head)?;
        let reg = crate::media::formats();
        let adts_offset = audio_timing::id3_len(&head[..n]).unwrap_or(0);
        let detected_adts = head[..n]
            .get(adts_offset..)
            .is_some_and(|d| rff_codec_aac::rusty_aac::parse_adts(d).is_ok());
        let fmt = opts
            .forced
            .or(detected_adts.then_some("aac"))
            .or_else(|| {
                reg.probe(&head[transport::sync(&head[..n])..n])
                    .or_else(|| {
                        path.extension()
                            .and_then(|e| e.to_str())
                            .and_then(|e| reg.by_extension(&e.to_ascii_lowercase()))
                    })
                    .map(|f| f.name)
            })
            .ok_or_else(|| invalid("无法识别逐包探测的容器"))?;
        if matches!(fmt, "mp4" | "mov") {
            crate::avformat::check_mp4_budget(&mut file, &opts.access)?;
        } else if !opts.raw_format()
            && !matches!(
                fmt,
                "matroska" | "webm" | "mp3" | "wav" | "yuv4mpegpipe" | "flv" | "aac"
            )
            && metadata.len() > (crate::limits::memory_bytes() / 8) as u64
        {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "容器超出安全缓冲预算",
            ));
        }
        let mut ebml = Vec::new();
        let matroska = matches!(fmt, "matroska" | "webm");
        let block_file = (matroska && (opts.packet.enabled() || opts.frame.enabled()))
            .then(|| file.try_clone())
            .transpose()?;
        if matches!(fmt, "matroska" | "webm")
            && (opts.chapter.enabled() || opts.stream.side.enabled())
        {
            let cap = (crate::limits::memory_bytes() / 1024)
                .min(65536)
                .min(opts.access.alloc.unwrap_or(usize::MAX));
            file.rewind()?;
            (&mut file).take(cap as u64).read_to_end(&mut ebml)?;
        }
        let flv = if fmt == "flv" {
            Some(flv::Metadata::read(&mut file, metadata.len())?)
        } else {
            None
        };
        let wave = if fmt == "wav" {
            Wave::probe(&mut file)?
        } else {
            None
        };
        let (programs, pids) = if fmt == "mpegts" {
            transport::programs(&mut file)?
        } else {
            (Vec::new(), Vec::new())
        };
        let ts = if fmt == "mpegts"
            && (opts.packet.enabled()
                || opts.frame.enabled()
                || opts.count_packets
                || opts.count_frames)
        {
            Some(transport::Timeline::read(&mut file)?)
        } else {
            None
        };
        let trim = if fmt == "mp3" {
            file.rewind()?;
            crate::audio::gapless(&mut file)
        } else {
            None
        };
        // 复用 libavformat 的 Ogg 页索引，定位后从该页重新建立重叠窗。
        let mut ogg = if fmt == "ogg" {
            file.rewind()?;
            if let Ok(Some(layout)) =
                crate::avformat::ogg::Layout::scan_vorbis(&mut file, metadata.len(), &head[..n])
            {
                Some(crate::avformat::ogg::Reader::new(file.try_clone()?, layout))
            } else {
                None
            }
        } else {
            None
        };
        let opus_pages = if fmt == "ogg"
            && head[..n].get(28..36) == Some(b"OpusHead")
            && (opts.packet.enabled() || opts.frame.enabled() || !opts.intervals.is_empty())
        {
            audio_timing::ogg_pages(&mut file, metadata.len())?
        } else {
            Vec::new()
        };
        let opus_origin = audio_timing::opus_origin(&mut file, &opus_pages)?;
        let mut mp3_offset = if opts.raw_format() {
            Some(0)
        } else if fmt == "aac" {
            Some(adts_offset as u64)
        } else if fmt == "mp3" {
            mp3_start(&head[..n])
        } else {
            None
        };
        file.rewind()?;
        let mut adts_sbr = false;
        let mut demux: Box<dyn Demuxer> = if opts.raw_format() {
            let mut job = crate::options::Job::default();
            job.raw = opts.raw;
            crate::media::raw::open(file, &job, fmt).map_err(invalid)?.0
        } else if fmt == "mpegts"
            && pids.len() == 1
            && let Some((pid, channels)) = programs.iter().find_map(|p| p.opus)
        {
            Box::new(transport::OpusTs::new(file, pid, channels))
        } else if fmt == "mpegts" && !programs.is_empty() {
            reg.open_demuxer(fmt, Box::new(transport::replay(file, &programs)?))
                .map_err(invalid)?
        } else if fmt == "caf"
            && n >= 52
            && head.starts_with(b"caff")
            && head.get(8..12) == Some(b"desc")
            && ((matches!(&head[28..32], b"aac " | b"opus") && head[36..40] == [0; 4])
                || matches!(&head[28..32], b"ima4" | b"ilbc" | b"lpcm"))
        {
            let (reader, offset) = audio_timing::CafReader::open(file, &head[..n], metadata.len())?;
            mp3_offset = Some(offset);
            Box::new(reader)
        } else if fmt == "aac" {
            let (reader, sbr) = audio_timing::AdtsReader::open(file, adts_offset as u64)?;
            adts_sbr = sbr;
            Box::new(reader)
        } else {
            reg.open_demuxer_seekable(fmt, Box::new(BufReader::new(file)))
                .map_err(invalid)?
        };
        let mut streams = demux.read_header().map_err(invalid)?;
        let mut y4m_pos = None;
        if fmt == "yuv4mpegpipe"
            && let Some(eol) = head[..n].iter().position(|&b| b == 10)
        {
            let text = String::from_utf8_lossy(&head[..eol]);
            if let Some(stream) = streams.first_mut()
                && let Some((a, b)) = text
                    .split_whitespace()
                    .find_map(|word| word.strip_prefix('A')?.split_once(':'))
                && let (Ok(x), Ok(y)) = (a.parse(), b.parse())
            {
                stream.pixel_aspect = Some((x, y));
            }
            if head.get(eol + 1..eol + 7) == Some(b"FRAME\n") {
                y4m_pos = Some((eol + 7) as u64);
            }
        }
        for s in &mut streams {
            if let Some(metadata) = &flv {
                metadata.enrich(s);
            }
            vui::enrich(s, if fmt == "mpegts" { &head[..n] } else { &[] });
        }
        if fmt == "avi" {
            avi_lengths(&head[..n], &mut streams)
        }
        let video_order = vec![Vec::new(); streams.len()];
        if streams.is_empty()
            || streams.len() > 1024
            || streams.len() > crate::limits::memory_bytes() / 65536
        {
            return Err(invalid("探测轨道数超出预算"));
        }
        let mut ordinal = 0;
        let mut clocks = Vec::new();
        if matroska {
            let base = crate::media::webm::packets::time_base(&head[..n]);
            for s in &mut streams {
                clocks.push(crate::media::webm::packets::Clock::new(
                    s,
                    base,
                    !opts.frame.enabled() && !opts.count_frames,
                ));
            }
        }
        let mut selected = Vec::new();
        let mut discarded = Vec::new();
        for (i, stream) in streams.iter().enumerate() {
            if stream.index != i
                || stream.time_base.num <= 0
                || stream.time_base.den <= 0
                || stream.extradata.len() > crate::limits::memory_bytes() / 16
            {
                return Err(invalid("轨道索引或时间基无效"));
            }
            let keep = transport::matches(
                &programs,
                &pids,
                i,
                &opts.select,
                &stream.media_type.to_string(),
                &mut ordinal,
            );
            if keep {
                selected.push(i);
            }
            discarded.push(!keep);
        }
        if selected.len() != 1 || streams[selected[0]].codec_id != CodecId::Vorbis {
            ogg = None;
        }
        demux.set_discard(&discarded);
        let wav = wave.map(|(pos, stride)| {
            // FFmpeg 按每秒约十包向下取 2 的幂。RFF 每包最多 4096 帧。
            let samples = (streams[0].sample_rate / 10).clamp(1, 4096);
            Wave {
                pos,
                stride,
                block: 1usize << samples.ilog2(),
                pending: None,
            }
        });
        let trim = trim.or_else(|| {
            if fmt != "mp3" {
                return None;
            }
            let (skip, samples) = id3::itunes(&head[..n])?;
            let rate = f64::from(streams.first()?.sample_rate);
            (rate > 0.).then_some((skip as f64 / rate, samples as f64 / rate))
        });
        let mut padding = Vec::with_capacity(streams.len());
        let mut preroll = Vec::with_capacity(streams.len());
        for s in &mut streams {
            let mut delay = audio_timing::padding(s);
            if matroska && s.codec_id == CodecId::Opus && s.sample_rate > 0 {
                // Matroska 的 CodecDelay 按轨道采样率表示，OpusHead 始终按 48 kHz。
                delay = if s.codec_delay_ns != 0 {
                    ((u128::from(s.codec_delay_ns) * u128::from(s.sample_rate) + 500_000_000)
                        / 1_000_000_000)
                        .min(u128::from(u32::MAX)) as u64
                } else {
                    (delay * u64::from(s.sample_rate) + 24000) / 48000
                };
            }
            if s.codec_id == CodecId::Opus
                && matches!(fmt, "mov" | "mp4")
                && let Some(index) = demux.sample_index()
                && index.edit_list(s.index).is_empty()
                && let Some(last) = index.sample_count(s.index).checked_sub(1)
                && let Some(item) = index.sample_info(s.index, last)
                && let Some(end) = item.pts.checked_add(item.duration)
                && end > 0
            {
                // 无编辑列表时使用轨道样本表，避免文件头以更粗的全局时间基截断末包。
                s.duration = Some(end);
            }
            // CAF 的预卷量是 32 位，OpusHead 的 16 位字段只能记录其饱和值。
            if fmt == "caf" && s.codec_id == CodecId::Opus {
                delay = delay.max(
                    ((u128::from(s.codec_delay_ns) * u128::from(s.sample_rate) + 500_000_000)
                        / 1_000_000_000) as u64,
                );
            }
            if fmt == "mp3" && delay == 0 && trim.is_none() {
                delay = u64::from(audio_timing::mp3_padding(&head[..n]).unwrap_or(0));
            }
            let mut sbr = adts_sbr;
            if s.codec_id == CodecId::Aac
                && let Some(rate) =
                    rff_format::aac::asc_sbr_rate(&s.extradata).filter(|&v| v > 0 && v <= 192000)
            {
                s.sample_rate = rate;
                sbr = true;
            }
            if s.codec_id == CodecId::Aac
                && (opts.preroll
                    || opts.stream.entries.contains("sample_rate")
                    || opts.stream.entries.contains("seek_preroll"))
                && !sbr
                && s.sample_rate <= 24000
                && selected.contains(&s.index)
                && let Some(index) = demux.sample_index()
            {
                let track = s.index;
                let frames = (0..3).map_while(|j| {
                    let item = index.sample_info(track, j)?;
                    if item.size as usize > 65536 {
                        return None;
                    }
                    index.read_sample(track, j).ok().map(|p| p.data)
                });
                sbr = audio_timing::detect_sbr(s, frames);
            }
            if s.codec_id == CodecId::Aac
                && matches!(fmt, "mov" | "mp4")
                && let Some(index) = demux.sample_index()
                && let Some(first) = index.sample_info(s.index, 0)
                && first.pts < 0
            {
                // AAC 预卷按最终采样率换算。跳过的样本数可跨越多个压缩包。
                delay = crate::av_rescale(
                    first.pts.saturating_neg(),
                    i64::from(s.sample_rate) * i64::from(s.time_base.num),
                    i64::from(s.time_base.den),
                )
                .max(0) as u64;
            }
            padding.push(delay);
            preroll.push(audio_timing::preroll(s, fmt, sbr));
        }
        let opus_pts = if fmt == "ogg" && streams.len() == 1 && streams[0].codec_id == CodecId::Opus
        {
            Some(opus_origin.saturating_sub(padding[0] as i64))
        } else {
            None
        };
        let mut mov_timing = Vec::new();
        if matches!(fmt, "mov" | "mp4")
            && (opts.packet.enabled() || opts.frame.enabled() || opts.count_frames)
            && let Some(index) = demux.sample_index()
        {
            mov_timing.resize_with(streams.len(), Default::default);
            for &i in &selected {
                let s = &streams[i];
                if s.media_type == MediaType::Video {
                    let tb = crate::avformat::Ratio {
                        num: s.time_base.num,
                        den: s.time_base.den,
                    };
                    mov_timing[i] = crate::avformat::MovTiming::read(index, i, tb);
                }
            }
        }
        // 探测压缩包需要容器原始字节，解码时才需要 Annex B 及 PCM 字节序转换。
        let raw_nals = fmt == "flv"
            || (opts.show_data || opts.data_hash.is_some())
                && (!opts.frame.enabled() && !opts.count_frames
                    || streams.iter().all(|s| s.codec_id != CodecId::Pcm))
                && demux.set_raw_samples(true);
        let position = vec![0; streams.len()];
        Ok(Self {
            size: metadata.len(),
            padding,
            preroll,
            ogg,
            opus_pts,
            opus_pages,
            flv,
            ebml,
            programs,
            pids,
            adts: None,
            ts,
            trim,
            fmt,
            streams,
            selected,
            demux,
            cursor: None,
            raw_nals,
            blocks: BTreeSet::new(),
            laces: (0..video_order.len()).map(|_| None).collect(),
            block_file,
            clocks,
            video_order,
            y4m_pos,
            position,
            mov_timing,
            wav,
            mp3_offset,
        })
    }

    pub fn locate(&mut self, start: Option<f64>) -> io::Result<Option<f64>> {
        if start.is_none() && self.cursor.is_some() {
            return Ok(None);
        }
        if let Some(reader) = &mut self.ogg {
            if let Some(seconds) = start {
                let ticks = (seconds * f64::from(self.streams[self.selected[0]].sample_rate))
                    .round() as i64;
                reader.seek(i64::MIN, ticks, ticks, false, false);
            }
            return Ok(None);
        }
        let has_chapters = !self.demux.chapters().is_empty();
        let Some(index) = self.demux.sample_index() else {
            if let Some(t) = start
                && self.opus_pts.is_some()
                && !self.opus_pages.is_empty()
            {
                let target = (t * 48000.).round() as i64 + self.padding[0] as i64;
                let page = self.opus_pages.partition_point(|&(end, _)| end <= target);
                if page == 0 {
                    return Ok(None);
                }
                if page < self.opus_pages.len() {
                    return Ok(Some(
                        (self.opus_pages[page - 1].0 - self.padding[0] as i64) as f64 / 48000.,
                    ));
                }
            }
            if self.fmt == "caf"
                && let Some(duration) = self.streams[0].duration
                && duration > 0
            {
                return Ok(start
                    .map(|t| t.min((duration - 1) as f64 * self.streams[0].time_base.as_f64())));
            }
            return Ok(start);
        };
        let mut anchor = start;
        if let Some(start) = start
            && let Some(&primary) = self
                .selected
                .iter()
                .find(|&&i| self.streams[i].media_type == MediaType::Video)
        {
            let tb = self.streams[primary].time_base.as_f64();
            let tick = (start / tb).round() as i64;
            let sample = index.sync_at_or_before(primary, tick).unwrap_or(0);
            if let Some(info) = index.sample_info(primary, sample) {
                // 其余音轨要从视频关键帧的解码时刻开始，避免 B 帧使音轨少取一段。
                anchor = Some(info.dts as f64 * tb);
            }
        }
        let mut tracks = Vec::new();
        self.blocks.clear();
        self.laces.fill_with(|| None);
        for clock in &mut self.clocks {
            clock.reset();
        }
        for order in &mut self.video_order {
            order.clear();
        }
        for &i in &self.selected {
            let stream = &self.streams[i];
            let tb = stream.time_base;
            let ts = if stream.media_type == MediaType::Video {
                start
            } else {
                anchor
            };
            self.position[i] = ts
                .and_then(|t| index.sync_at_or_before(i, (t / tb.as_f64()).round() as i64))
                .unwrap_or(0);
            if stream.codec_tag == Some(*b"text") && has_chapters {
                continue;
            }
            if matches!(self.fmt, "matroska" | "webm") {
                if let Some(mut sample) = index.sample_info(i, self.position[i]) {
                    // 同一个 Matroska 块内的多帧载荷连续，seek 只能落到块起点。
                    for _ in 0..255 {
                        let Some(prev) = self.position[i]
                            .checked_sub(1)
                            .and_then(|n| index.sample_info(i, n))
                        else {
                            break;
                        };
                        if prev.offset.checked_add(u64::from(prev.size)) != Some(sample.offset) {
                            break;
                        }
                        self.position[i] -= 1;
                        sample = prev;
                    }
                    self.blocks.insert((sample.offset, i));
                }
            } else {
                tracks.push((i, self.position[i], tb.num, tb.den));
            }
        }
        self.cursor = Some(Cursor::new(index, tracks).map_err(invalid)?);
        Ok(None)
    }

    // -show_packets 与 -show_frames 可同时启用。先对原始包计算摘要，
    // 随后才把长度前缀转换成解码器使用的 Annex B 开始码。
    pub fn prepare_decode(&self, packet: &mut Packet) -> io::Result<()> {
        if !self.raw_nals {
            return Ok(());
        }
        let stream = &self.streams[packet.stream_index];
        let cfg = match stream.codec_id {
            CodecId::H264 => rff_format::avc::parse_avcc(&stream.extradata),
            CodecId::Hevc => rff_format::hvc::parse_hvcc(&stream.extradata),
            _ => None,
        };
        if let Some(cfg) = cfg {
            // 长度字段最小一字节，转换后单元总长度最多为原来的四倍。
            let cap = packet
                .data
                .len()
                .saturating_mul(4)
                .saturating_add(cfg.headers_annexb.len());
            if cap > crate::limits::memory_bytes() / 4 {
                return Err(invalid("Annex B 包超过探测预算"));
            }
            let mut data = Vec::new();
            if packet.flags.keyframe {
                data.extend_from_slice(&cfg.headers_annexb);
            }
            rff_format::avc::avcc_to_annexb(&packet.data, cfg.nal_len, &mut data);
            packet.data = data;
        }
        Ok(())
    }

    pub fn next(&mut self) -> io::Result<Option<(Packet, Info)>> {
        let limit = crate::limits::memory_bytes() / 16;
        loop {
            let read = if let Some(reader) = &mut self.ogg {
                reader.read_packet().map(|mut packet| {
                    packet.stream_index = self.selected[0];
                    let size = packet.data.len();
                    (packet, reader.packet_position(), size)
                })
            } else if let Some(adts) = &mut self.adts {
                let i = adts.packet.stream_index;
                let packet = adts.next(self.streams[i].time_base).map_err(invalid)?;
                if adts.offset == adts.packet.data.len() {
                    self.adts = None;
                }
                let size = packet.data.len();
                let pos = self.ts.as_mut().and_then(|t| t.adts_pos.take());
                Ok((packet, pos, size))
            } else if let Some((offset, i)) = self.blocks.pop_first() {
                let index = self
                    .demux
                    .sample_index()
                    .ok_or_else(|| invalid("Matroska 索引不可用"))?;
                let n = self.position[i];
                let entry = index
                    .sample_info(i, n)
                    .ok_or_else(|| invalid("缺少 Matroska 包索引"))?;
                if entry.size as usize > limit {
                    return Err(invalid("Matroska 包超出预算"));
                }
                let mut packet = index.read_sample(i, n).map_err(invalid)?;
                self.position[i] = n.saturating_add(1);
                if self.streams[i].codec_id == CodecId::Aac && self.streams[i].sample_rate > 0 {
                    Lace::correct(&mut self.laces[i], index, &self.streams[i], n, &mut packet);
                }
                let next = index.sample_info(i, self.position[i]);
                let laced = next.as_ref().is_some_and(|next| {
                    offset.checked_add(u64::from(entry.size)) == Some(next.offset)
                });
                let position =
                    self.clocks[i].position(self.block_file.as_ref(), offset, entry.size, laced);
                self.clocks[i].packet(&self.streams[i], &mut packet);
                if let Some(next) = next {
                    self.blocks.insert((next.offset, i));
                }
                if self.streams[i].media_type == MediaType::Video
                    && packet.dts.is_none()
                    && let Some(pts) = packet.pts
                {
                    let order = &mut self.video_order[i];
                    let reordered = (1..=12)
                        .filter_map(|x| index.sample_info(i, n.saturating_add(x)))
                        .any(|next| next.pts < pts);
                    if n == 0 && reordered
                        || !order.is_empty()
                        || n == 0
                            && (1..=12).any(|x| {
                                index
                                    .sample_info(i, x)
                                    .zip(index.sample_info(i, x + 1))
                                    .is_some_and(|(a, b)| a.pts > b.pts)
                            })
                    {
                        order.push(pts);
                        order.sort_unstable();
                        if order.len() > 2 {
                            packet.dts = Some(order.remove(0));
                        }
                    } else {
                        packet.dts = Some(pts);
                    }
                }
                Ok((packet, position, entry.size as usize))
            } else if let Some(cursor) = &mut self.cursor {
                let index = self
                    .demux
                    .sample_index()
                    .ok_or_else(|| invalid("容器索引不可用"))?;
                cursor.read(index).and_then(|packet| {
                    let i = packet.stream_index;
                    let pos = self
                        .position
                        .get_mut(i)
                        .ok_or_else(|| Error::invalid("包索引无效"))?;
                    let item = index
                        .sample_info(i, *pos)
                        .ok_or_else(|| Error::invalid("缺少包描述"))?;
                    *pos = pos.saturating_add(1);
                    Ok((packet, Some(item.offset), item.size as usize))
                })
            } else if let Some(ts) = &mut self.ts {
                ts.next(self.demux.as_mut(), &self.streams).map(|packet| {
                    let size = packet.data.len();
                    let pos = ts.position(packet.stream_index, self.pids.get(packet.stream_index));
                    (packet, pos, size)
                })
            } else if let Some(wave) = &mut self.wav {
                wave.next(self.demux.as_mut())
            } else {
                self.demux.read_packet().map(|pkt| {
                    let n = pkt.data.len();
                    let pos = self.mp3_offset;
                    self.mp3_offset = pos.and_then(|p| p.checked_add(n as u64));
                    (pkt, pos, n)
                })
            };
            let (mut packet, mut offset, size) = match read {
                Ok(v) => v,
                Err(Error::Eof) => return Ok(None),
                Err(e) => return Err(invalid(e)),
            };
            if packet.data.len() > limit || size > limit {
                return Err(io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "探测包超过内存预算",
                ));
            }
            let i = packet.stream_index;
            let stream = self
                .streams
                .get(i)
                .ok_or_else(|| invalid("解复用器返回非法包索引"))?;
            if self.selected.binary_search(&i).is_err() {
                continue;
            }
            if self.fmt == "mpegts"
                && stream.codec_id == CodecId::Aac
                && packet.duration == 0
                && packet.data.first() == Some(&0xff)
            {
                if let Some(ts) = &mut self.ts {
                    ts.adts_pos = offset;
                }
                self.adts = Some(transport::Adts {
                    packet,
                    offset: 0,
                    samples: 0,
                });
                continue;
            }
            if self.fmt == "yuv4mpegpipe" {
                packet.duration = 1;
                offset = self.y4m_pos;
                self.y4m_pos = offset.and_then(|p| p.checked_add(size as u64 + 6));
            }
            if stream.codec_id == CodecId::Opus
                && let Some(samples) = audio_timing::opus_samples(&packet.data)
            {
                let ticks = (samples as f64 / 48000. / stream.time_base.as_f64()).round() as i64;
                if packet.duration == 0 {
                    packet.duration = ticks;
                }
                if matches!(self.fmt, "mp4" | "mov") && stream.nb_frames == Some(self.position[i]) {
                    packet.discard_padding = crate::avformat::audio_seek::opus_tail(
                        stream.time_base,
                        packet.duration,
                        samples,
                    );
                }
                if let Some(pts) = &mut self.opus_pts {
                    packet.pts = Some(*pts);
                    packet.dts = packet.pts;
                    let granule = pts.saturating_add(self.padding[i] as i64);
                    let page = self.opus_pages.partition_point(|&(end, _)| end <= granule);
                    offset = self.opus_pages.get(page).map(|&(_, pos)| pos);
                    if page + 1 == self.opus_pages.len() {
                        packet.duration = packet.duration.min(self.opus_pages[page].0 - granule);
                        packet.discard_padding =
                            u32::try_from(ticks.saturating_sub(packet.duration))
                                .unwrap_or_default();
                    }
                    *pts = pts.saturating_add(ticks);
                }
            }
            if matches!(self.fmt, "matroska" | "webm" | "flv")
                && stream.codec_id == CodecId::Aac
                && stream.sample_rate > 0
                && packet.duration == 0
            {
                packet.duration =
                    (1024. / stream.sample_rate as f64 / stream.time_base.as_f64()) as i64;
            }
            if stream.codec_id == CodecId::Mp3 && packet.duration == 0 {
                packet.duration = if stream.sample_rate >= 32000 {
                    1152
                } else {
                    576
                };
            }
            if stream.media_type == MediaType::Audio || stream.codec_id == CodecId::RawVideo {
                packet.dts = packet.dts.or(packet.pts);
                packet.flags.keyframe = true;
            }
            if self.fmt == "flv"
                && stream.codec_id == CodecId::H264
                && packet
                    .pts
                    .zip(packet.dts)
                    .is_some_and(|(p, d)| p.saturating_sub(d) >= 0x800000)
            {
                packet.pts = packet.pts.map(|p| p.saturating_sub(0x1000000));
            }
            packet.time_base = stream.time_base;
            let mut info = Info::new(&packet, stream, offset, size);
            info.vorbis_window = self.ogg.is_some() && stream.codec_id == CodecId::Vorbis;
            if let Some(timing) = self.mov_timing.get(i) {
                info.discard |= info.pts.is_some_and(|t| timing.discard(t));
                if let Some(d) = timing.duration(self.position[i].saturating_sub(1)) {
                    info.duration = d;
                }
            }
            if self.fmt == "caf" {
                info.discard = false;
                info.skip = 0;
            }
            if matches!(self.fmt, "mp4" | "mov")
                && stream.codec_id == CodecId::Aac
                && self.padding[i] > 0
            {
                // Skip Samples 只附在第一个包上。后续预卷包仍保留丢弃标记。
                info.skip = 0;
                info.discard = packet
                    .pts
                    .is_some_and(|t| t.saturating_add(packet.duration) <= 0);
            }
            info.stream_id = self.ts.as_ref().and_then(|ts| ts.ids.get(&i).copied());
            if matches!(self.fmt, "mp4" | "mov")
                && stream.codec_id == CodecId::Aac
                && stream.time_base.den == stream.sample_rate as i32
                && stream.time_base.num == 1
                && stream.nb_frames == Some(self.position[i])
            {
                let frame =
                    audio_timing::AacConfig::parse(&stream.extradata).map_or(1024, |v| v.frame());
                if info.duration > 0 {
                    info.padding = frame.saturating_sub(info.duration as u64);
                }
            }
            if let Some((skip, length)) = self.trim
                && let Some(ts) = packet.pts
            {
                let rate = f64::from(stream.sample_rate);
                let start = (skip * rate).round() as i64;
                let end = ((skip + length) * rate).round() as i64;
                info.skip = start.saturating_sub(ts).clamp(0, packet.duration.max(0)) as u64;
                info.padding = ts
                    .saturating_add(packet.duration)
                    .saturating_sub(end)
                    .clamp(0, packet.duration.max(0)) as u64;
            }
            return Ok(Some((packet, info)));
        }
    }
}

// AVI 时间基由 dwScale/dwRate 指定，dwLength 已按该时间基计数。
// 只看前置 hdrl/strl 的流头，不在压缩数据里搜索标签。
pub(super) fn avi_lengths(mut data: &[u8], streams: &mut [Stream]) {
    fn children(mut data: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
        std::iter::from_fn(move || {
            let tag = data.get(..4)?;
            let n = u32::from_le_bytes(data.get(4..8)?.try_into().ok()?) as usize;
            let rest = &data[8..];
            let part = &rest[..rest.len().min(n)];
            data = rest.get(n + n % 2..).unwrap_or_default();
            Some((tag, part))
        })
    }
    if !data.starts_with(b"RIFF") || data.get(8..12) != Some(b"AVI ") {
        return;
    }
    data = &data[12..];
    let Some((_, list)) = children(data).find(|(tag, d)| *tag == b"LIST" && d.starts_with(b"hdrl"))
    else {
        return;
    };
    for ((_, track), s) in children(&list[4..])
        .filter(|(tag, d)| *tag == b"LIST" && d.starts_with(b"strl"))
        .zip(streams)
    {
        if let Some((_, h)) =
            children(&track[4..]).find(|(tag, d)| *tag == b"strh" && d.len() >= 36)
        {
            let n = u32::from_le_bytes([h[32], h[33], h[34], h[35]]);
            if n != 0 && n != u32::MAX {
                s.duration = Some(n.into());
                if s.media_type == MediaType::Video {
                    s.nb_frames = Some(n.into())
                }
            }
        }
    }
}

//! 高级探测使用独立的顺序读包器，直接向输出端提交一条记录。
//! 不把全部包、帧或 JSON 数组留在内存里，只有明确需要解码时才实例化解码器。
use super::*;
mod lavfi;

#[derive(Clone, Copy, Default)]
pub(super) struct Interval {
    start: Option<f64>,
    relative: bool,
    end: Option<f64>,
    duration: bool,
    packets: Option<u64>,
}

fn seconds(text: &str) -> Result<f64, String> {
    let invalid = || format!("无效的探测时间 {text}");
    let (value, factor) = if let Some(v) = text.strip_suffix("ms") {
        (v, 0.001)
    } else if let Some(v) = text.strip_suffix("us") {
        (v, 0.000001)
    } else {
        (text.strip_suffix('s').unwrap_or(text), 1.)
    };
    let neg = value.starts_with('-');
    let mut result = 0.;
    for (i, unit) in value.trim_start_matches('-').split(':').enumerate() {
        let n = unit.parse::<f64>().map_err(|_| invalid())?;
        if i >= 3 || !n.is_finite() || n < 0. || i > 0 && n >= 60. {
            return Err(invalid());
        }
        result = result * 60. + n;
    }
    if result > i64::MAX as f64 / 1e6 {
        return Err(invalid());
    }
    Ok(result * factor * if neg { -1. } else { 1. })
}

impl Interval {
    pub(super) fn parse(text: &str) -> Result<Vec<Self>, String> {
        let mut result = Vec::new();
        for part in text.split(',') {
            if part.is_empty() || result.len() >= 256 {
                return Err("探测区间为空或数量超出限制".into());
            }
            let (start, end) = part.split_once('%').unwrap_or((part, ""));
            let mut interval = Self::default();
            if !start.is_empty() {
                interval.relative = start.starts_with('+');
                interval.start = Some(seconds(start.strip_prefix('+').unwrap_or(start))?);
            }
            if let Some(n) = end.strip_prefix("+#") {
                interval.packets = Some(n.parse().map_err(|_| format!("无效的区间包数 {n}"))?);
            } else if !end.is_empty() {
                interval.duration = end.starts_with('+');
                interval.end = Some(seconds(end.strip_prefix('+').unwrap_or(end))?);
            }
            result.push(interval);
        }
        Ok(result)
    }
}

mod audio_timing;
pub(super) use audio_timing::itunes_padding;
pub(crate) use audio_timing::{
    AdtsReader, CafReader, id3_len, mp3_padding, mp3_preroll, ogg_pages, opus_samples,
};
mod details;
pub(super) use details::{display, range_fallback};
mod flv;
mod frame;
mod headers;
mod input;
mod raw;
mod sdp;
mod signature;
pub(super) mod transport;
mod vui;
use frame::{Info, Reader};
pub(crate) use input::Lace;
use input::Source;
use rff_core::{CodecId, Error, MediaType, Packet};
use rff_format::Stream;

fn invalid(e: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

#[derive(Clone, Copy, Default)]
struct Counts {
    packets: u64,
    frames: u64,
}

// JSON 的大数组保持打开，逐个事件序列化。普通文本、CSV 和 compact 复用与元数据相同的输出逻辑。
struct Events<'a, W> {
    opts: &'a Options,
    out: &'a mut W,
    array: Option<&'static str>,
    first: bool,
    serial: u64,
    sequence: u64,
    flat_ordinals: [u64; 2],
    pending: BTreeMap<(u64, u64), (&'static str, Row)>,
    window: usize,
}

impl<'a, W: Write> Events<'a, W> {
    fn new(opts: &'a Options, out: &'a mut W) -> io::Result<Self> {
        let array = if matches!(opts.output.style, Style::Json) {
            match (opts.packet.enabled(), opts.frame.enabled()) {
                (true, true) => Some("packets_and_frames"),
                (true, false) => Some("packets"),
                (false, true) => Some("frames"),
                _ => None,
            }
        } else {
            None
        };
        if let Some(key) = array {
            write!(out, "{{\"{key}\":[")?;
        }
        Ok(Self {
            opts,
            out,
            array,
            first: true,
            serial: 0,
            sequence: 0,
            flat_ordinals: [0; 2],
            pending: BTreeMap::new(),
            window: if opts.frame.enabled() {
                (crate::limits::memory_bytes() / 131072).min(256)
            } else {
                0
            },
        })
    }
    // 不同解码器的内部重排深度不同，输出顺序按对应的解码时刻合并。
    // 窗口最多包含 256 条已过滤字段的记录，不缓存压缩包或解码平面。
    fn emit(&mut self, serial: u64, name: &'static str, row: Row) -> io::Result<()> {
        if self.window == 0 {
            return self.write_row(name, row);
        }
        self.sequence = self.sequence.saturating_add(1);
        self.pending.insert((serial, self.sequence), (name, row));
        self.drain(self.window)
    }
    fn drain(&mut self, keep: usize) -> io::Result<()> {
        while self.pending.len() > keep {
            if let Some((_, (name, row))) = self.pending.pop_first() {
                self.write_row(name, row)?;
            }
        }
        Ok(())
    }
    fn write_row(&mut self, name: &'static str, mut row: Row) -> io::Result<()> {
        if matches!(self.opts.output.style, Style::Flat) {
            let n = &mut self.flat_ordinals[usize::from(name == "frame")];
            let prefix = self.opts.output.flat_prefix(
                name,
                *n,
                self.opts.packet.enabled() && self.opts.frame.enabled(),
            );
            *n = n.saturating_add(1);
            return row.write_flat(self.out, &prefix, &self.opts.output);
        }
        let Some(key) = self.array else {
            return row.write(self.out, name, &self.opts.output);
        };
        if !self.first {
            self.out.write_all(b",")?;
        }
        self.first = false;
        if !self.opts.output.compact {
            self.out.write_all(b"\n  ")?;
        }
        if key == "packets_and_frames" {
            row.add("type", name);
        }
        serde_json::to_writer(&mut *self.out, &row.into_json())?;
        Ok(())
    }
    fn finish(mut self, report: Report) -> io::Result<()> {
        self.drain(0)?;
        if self.array.is_none() {
            return report.write(self.opts, self.out);
        }
        self.out.write_all(b"]")?;
        for (key, value) in report.json(self.opts) {
            write!(self.out, ",\"{key}\":")?;
            serde_json::to_writer(&mut *self.out, &value)?;
        }
        self.out.write_all(b"}\n")
    }
}

// 每个包独立计算摘要，不保留上一个包的状态，也不需要构造十六进制转储。
fn data_hash(initial: &crate::hashes::DigestState, data: &[u8]) -> String {
    let mut state = initial.clone();
    state.update(data);
    format!("{}:{}", state.name(), state.hex())
}

// 每行 16 字节，十六进制部分按两个字节成组，右栏只输出可打印的 ASCII。
fn dump(data: &[u8], opts: &Options) -> io::Result<String> {
    use std::fmt::Write;
    let max = (crate::limits::memory_bytes() / 16).min(opts.access.alloc.unwrap_or(usize::MAX));
    let size = data.len().div_ceil(16).saturating_mul(68).saturating_add(1);
    if size > max {
        return Err(io::Error::new(
            io::ErrorKind::OutOfMemory,
            "十六进制输出超过探测预算",
        ));
    }
    let mut out = String::with_capacity(size);
    out.push('\n');
    for (i, line) in data.chunks(16).enumerate() {
        let _ = write!(out, "{:08x}:", i * 16);
        for j in 0..16 {
            if j % 2 == 0 {
                out.push(' ');
            }
            if let Some(b) = line.get(j) {
                let _ = write!(out, "{b:02x}");
            } else {
                out.push_str("  ");
            }
        }
        out.push_str("  ");
        out.extend(line.iter().map(|&v| {
            if (32..127).contains(&v) {
                v as char
            } else {
                '.'
            }
        }));
        out.push('\n');
    }
    Ok(out)
}

fn side(row: &mut Row, fields: &Fields, opts: &Options, mut value: Value) {
    if let Some(object) = value.as_object_mut() {
        let typ = object.get("side_data_type").cloned();
        object.retain(|k, _| fields.contains(k));
        if object.is_empty() && !matches!(opts.output.style, Style::Json) {
            return;
        }
        if matches!(opts.output.style, Style::Compact)
            && let Some(typ) = typ
        {
            object.insert("__type".into(), typ);
        }
    }
    if let Some((_, Value::Array(list))) =
        row.0.iter_mut().find(|(name, _)| *name == "side_data_list")
    {
        list.push(value);
    } else {
        row.add("side_data_list", Value::Array(vec![value]));
    }
}

fn scan(
    source: &mut Source,
    events: &mut Events<impl Write>,
    counts: &mut [Counts],
    interval: Interval,
    last: &mut Option<f64>,
) -> io::Result<()> {
    let opts = events.opts;
    let decode = opts.count_frames || opts.frame.enabled();
    let selected = &source.selected;
    if selected.is_empty() || interval.packets == Some(0) {
        return Ok(());
    }
    let mut readers = (0..source.streams.len())
        .map(|_| None)
        .collect::<Vec<Option<Reader>>>();
    if decode {
        let mut available = crate::limits::memory_bytes();
        for &i in selected {
            let s = &source.streams[i];
            if !matches!(s.media_type, MediaType::Video | MediaType::Audio) {
                continue;
            }
            // 多轨探测共享解码预算，避免每条轨道都按整个进程的上限创建参考帧。
            let cost = if s.media_type == MediaType::Video {
                (s.width as usize)
                    .saturating_mul(s.height as usize)
                    .saturating_mul(64)
                    .max(1 << 20)
            } else {
                1 << 20
            };
            available = available
                .checked_sub(cost)
                .ok_or_else(|| io::Error::new(io::ErrorKind::OutOfMemory, "多轨解码超过预算"))?;
            readers[i] = Some(Reader::new(s)?);
        }
    }
    let mut start = interval.start;
    if interval.relative {
        start =
            Some(last.ok_or_else(|| invalid("首个区间不支持相对起始位置"))? + start.unwrap_or(0.));
    }
    if opts.preroll {
        // 先向上舍入到微秒，再从目标时间减去所选音轨需要的最大预卷量。
        let micros = selected
            .iter()
            .map(|&i| {
                let rate = source.streams[i].sample_rate.max(1);
                (source.preroll[i] * 1_000_000).div_ceil(u64::from(rate))
            })
            .max()
            .unwrap_or_default();
        start = start.map(|t| (t - micros as f64 / 1_000_000.).max(0.));
    }
    let mut skip = source.locate(start)?;
    let mut first_packet = vec![true; source.streams.len()];
    let mut discard = vec![0; source.streams.len()];
    let mut end = if interval.duration {
        None
    } else {
        interval.end
    };
    let mut remaining = interval.packets.unwrap_or(u64::MAX);
    while remaining != 0 {
        let Some((mut packet, mut info)) = source.next()? else {
            break;
        };
        let i = packet.stream_index;
        let s = &source.streams[i];
        if let Some(t) = info
            .pts
            .or(info.dts)
            .map(|v| v as f64 * s.time_base.as_f64())
        {
            let before = if opts.preroll && s.media_type == MediaType::Audio && info.duration > 0 {
                skip.is_some_and(|start| t + info.duration as f64 * s.time_base.as_f64() <= start)
            } else {
                skip.is_some_and(|start| t < start)
            };
            if before {
                continue;
            }
            skip = None;
            if interval.duration && end.is_none() {
                end = interval.end.map(|n| t + n);
            }
            if end.is_some_and(|end| t >= end) {
                break;
            }
            *last = Some(t);
        }
        if first_packet[i] {
            first_packet[i] = false;
            let at_start = info.pts.is_some_and(|t| t <= 0);
            if opts.preroll && start.is_some_and(|t| t > 0.) && !at_start {
                info.skip = source.preroll[i];
            } else if (at_start || start.is_none_or(|t| t <= 0.)) && info.skip == 0 {
                // MOV 的 dOps 描述编码延迟。实际应跳过的样本由编辑列表产生的负时间戳决定。
                info.skip = if matches!(source.fmt, "mp4" | "mov") && s.codec_id == CodecId::Opus {
                    crate::av_rescale(
                        info.pts.unwrap_or(0).min(0).saturating_neg(),
                        i64::from(s.time_base.num) * 48000,
                        i64::from(s.time_base.den),
                    )
                    .max(0) as u64
                } else {
                    source.padding[i]
                };
            }
            discard[i] = info.skip;
        }
        remaining -= 1;
        events.serial = events.serial.saturating_add(1);
        info.serial = events.serial;
        if opts.count_packets || opts.packet.enabled() {
            counts[i].packets = counts[i].packets.saturating_add(1);
        }
        if opts.packet.enabled() {
            let mut row = info.packet(s, opts, &packet.data)?;
            if let Some((link, extra)) = source.ogg.as_ref().and_then(|r| r.packet_headers()) {
                let comments = &link.comments;
                for (k, v) in comments {
                    if opts.packet.tags.contains(k) {
                        add_tag(&mut row, k, v, opts);
                    }
                }
                if !comments.is_empty() {
                    side(
                        &mut row,
                        &opts.packet.side,
                        opts,
                        json!({"side_data_type":"Strings Metadata"}),
                    );
                }
                if extra {
                    side(
                        &mut row,
                        &opts.packet.side,
                        opts,
                        json!({"side_data_type":"New Extradata"}),
                    );
                }
            }
            events.emit(info.serial, "packet", row)?;
        }
        if let Some(dec) = &mut readers[i] {
            if discard[i] > 0 && s.media_type == MediaType::Audio {
                let n = (info.duration as f64 * s.time_base.as_f64() * f64::from(s.sample_rate))
                    .round() as u64;
                info.skip = discard[i].min(n);
                discard[i] = discard[i].saturating_sub(n);
            }
            source.prepare_decode(&mut packet)?;
            dec.submit(s, Some((&packet, info)), events, &mut counts[i])?;
        }
    }
    events.serial = events.serial.saturating_add(1);
    for (i, reader) in readers.iter_mut().enumerate() {
        if let Some(dec) = reader {
            dec.submit(&source.streams[i], None, events, &mut counts[i])?;
        }
    }
    Ok(())
}

pub(super) fn process(opts: &Options, out: &mut impl Write) -> io::Result<i32> {
    if opts.forced == Some("lavfi") {
        return lavfi::process(opts, out);
    }
    // 管道和网络源已经由 source::open 执行了一次有界暂存。后续只复用同一个文件。
    let path = Path::new(&opts.input);
    opts.access.start(path, opts.forced)?;
    let mut file = crate::source::open(path).map_err(|e| match e.downcast::<io::Error>() {
        Ok(e) => *e,
        Err(e) => io::Error::other(e.to_string()),
    })?;
    if opts.no_parse {
        if opts.forced != Some("aac") {
            return Err(invalid("noparse 当前需要显式指定 ADTS AAC 输入"));
        }
        return audio_timing::no_parse(file, opts, out);
    }
    if opts.forced == Some("sdp") {
        sdp::inspect(file, opts)?.write(opts, out)?;
        return Ok(0);
    }
    if let Some(report) = signature::inspect(&mut file, opts)? {
        report.write(opts, out)?;
        return Ok(0);
    }
    if headers::enabled(opts)
        && let Some(codec) = headers::detect(&mut file, opts)?
    {
        return headers::elementary(file, codec, opts, out);
    }
    // 必须在两条探测路径分流之前验证，不得经由备用读取器绕过白名单。
    if opts.access.restricted_format() && opts.forced.is_none() {
        let mut head = [0; 16384];
        let n = file.read(&mut head)?;
        file.rewind()?;
        let reg = crate::media::formats();
        let fmt = reg
            .probe(&head[transport::sync(&head[..n])..n])
            .ok_or_else(|| io::Error::from_raw_os_error(22))?;
        opts.access.format(fmt.name)?;
    }
    let packets =
        opts.packet.enabled() || opts.frame.enabled() || opts.count_frames || opts.count_packets;
    let details = opts.chapter.enabled() || opts.program.enabled() || opts.program_stream.enabled();
    // 备用读取器也需要静态样本表与分片的区分，保留已校验的盒子摘要。
    let mut movie = mp4::Index::default();
    let original = if opts.raw_format() {
        Err(invalid("裸输入没有容器头"))
    } else {
        inspect(opts, file.try_clone()?, &mut movie)
    };
    if movie.partial {
        original?.write(opts, out)?;
        return Ok(0);
    }
    // 普通探测器只取容器摘要。CAF 的尾裁剪和非 48 kHz 时基的 Opus
    // 还需要样本表，即使调用方只请求时长也要走同一套计算。
    let precise_audio = if opts.stream.enabled() || opts.format.entries.contains("duration") {
        let mut magic = [0; 4];
        file.rewind()?;
        (file.read(&mut magic)? == 4 && &magic == b"caff")
            || movie.tracks.values().any(|t| t.codec == Some(*b"Opus"))
    } else {
        false
    };
    let wants_audio = precise_audio
        || opts.stream.entries.contains("profile")
        || opts.stream.entries.contains("initial_padding")
        || opts.stream.entries.contains("seek_preroll")
        || opts.stream.entries.contains("sample_rate");
    let wants_colors = opts.stream.side.enabled()
        || [
            "mime_codec_string",
            "has_b_frames",
            "color_range",
            "color_space",
            "color_transfer",
            "color_primaries",
            "sample_aspect_ratio",
            "display_aspect_ratio",
        ]
        .iter()
        .any(|key| opts.stream.entries.contains(key));
    if opts.forced.is_none()
        && !opts.show_data
        && opts.data_hash.is_none()
        && !wants_audio
        && !packets
        && !details
        && !wants_colors
        && original.is_ok()
    {
        original?.write(opts, out)?;
        return Ok(0);
    }
    if original.as_ref().is_err_and(|e| {
        e.kind() == io::ErrorKind::OutOfMemory || matches!(e.raw_os_error(), Some(12 | 22))
    }) {
        return original.map(|_| 0);
    }
    let mut source = match Source::open(opts, file) {
        Ok(s) => s,
        Err(e) if opts.forced.is_some() => return Err(e),
        Err(e) if packets || details || original.is_err() => {
            return Err(original.err().unwrap_or(e));
        }
        Err(_) => {
            original?.write(opts, out)?;
            return Ok(0);
        }
    };
    opts.access.header(&source.streams)?;
    for stream in &mut source.streams {
        if let Some(track) = movie.by_stream(stream)
            && stream.media_type == MediaType::Video
        {
            stream.display_matrix = track.matrix;
        }
    }
    let mut report = if opts.raw_format() {
        raw::report(&source, opts)
    } else {
        match original {
            Ok(report) => report,
            Err(_) => {
                let mut report = details::fallback(&mut source, opts, &movie);
                movie.groups(opts, &mut report)?;
                report
            }
        }
    };
    if headers::enabled(opts)
        && let [i] = source.selected.as_slice()
        && matches!(source.streams[*i].codec_id, CodecId::H264 | CodecId::Hevc)
    {
        return headers::container(source, opts, out);
    }
    let mut counts = vec![Counts::default(); source.streams.len()];
    details::metadata(&mut source, opts, &mut report, &movie)?;
    let mut events = Events::new(opts, out)?;
    let mut status = 0;
    if packets {
        let mut last = None;
        let default = [Interval::default()];
        let intervals = if opts.intervals.is_empty() {
            &default[..]
        } else {
            &opts.intervals
        };
        for &interval in intervals {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                scan(&mut source, &mut events, &mut counts, interval, &mut last)
            }))
            .unwrap_or_else(|_| Err(invalid("解码器异常终止")));
            if let Err(err) = result {
                if err.kind() == io::ErrorKind::BrokenPipe {
                    return Err(err);
                }
                if !opts.quiet {
                    let _ = writeln!(io::stderr(), "ffprobe: {err}");
                }
                if opts.error {
                    let mut row = Row::default();
                    row.add(
                        "code",
                        if err.kind() == io::ErrorKind::OutOfMemory {
                            -12
                        } else {
                            -1094995529
                        },
                    );
                    row.add("string", err.to_string());
                    report.error = Some(row);
                }
                status = 1;
                break;
            }
        }
    }
    if let Some(link) = source.ogg.as_ref().and_then(|r| r.current_link())
        && link.first_packet_index > 0
        && let Some(row) = report.streams.first_mut()
    {
        row.0.retain(|(k, _)| *k != "tags");
        for (k, v) in &link.comments {
            if opts.stream.tags.contains(k) {
                add_tag(row, k, v, opts);
            }
        }
    }
    if let Some(ts) = &source.ts {
        transport::complete(&source, ts, opts, &mut report)?;
    }
    for (&i, row) in source.selected.iter().zip(&mut report.streams) {
        let stat = counts[i];
        let section = &opts.stream.entries;
        let mut pos = row
            .0
            .iter()
            .position(|(key, _)| {
                matches!(
                    *key,
                    "extradata"
                        | "extradata_size"
                        | "extradata_hash"
                        | "disposition"
                        | "tags"
                        | "side_data_list"
                )
            })
            .unwrap_or(row.0.len());
        for (key, n) in [
            ("nb_read_frames", stat.frames),
            ("nb_read_packets", stat.packets),
        ] {
            if section.contains(key) {
                row.0.insert(
                    pos,
                    (
                        key,
                        if n == 0 {
                            Value::Null
                        } else {
                            Value::String(n.to_string())
                        },
                    ),
                );
                pos += 1;
            }
        }
    }
    events.finish(report)?;
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn intervals_validate_units_and_limit_requests() {
        let ranges = Interval::parse("01:02.5%+250ms,+2%+#5,90%").unwrap();
        assert_eq!(ranges[0].start, Some(62.5));
        assert_eq!(ranges[0].end, Some(0.25));
        assert!(ranges[0].duration && ranges[1].relative);
        assert_eq!(ranges[1].packets, Some(5));
        assert_eq!(ranges[2].end, None);
        for invalid in ["", "%+#-1", "NaN%", "1:60%+1", "%+inf", "1%,"] {
            assert!(Interval::parse(invalid).is_err());
        }
    }
    #[test]
    fn bounded_events_keep_interleaved_json_valid() {
        let mut opts = Options::default();
        opts.entries("frame=pts:packet=pts").unwrap();
        opts.output = Output::parse("json=compact=1").unwrap();
        let mut out = Vec::new();
        let mut events = Events::new(&opts, &mut out).unwrap();
        for i in 0..2048 {
            let mut row = Row::default();
            row.add("pts", i);
            events
                .emit(i, if i % 2 == 0 { "packet" } else { "frame" }, row)
                .unwrap();
            assert!(events.pending.len() <= 256);
        }
        events.finish(Report::default()).unwrap();
        let json: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            json["packets_and_frames"][2047],
            json!({"pts":2047,"type":"frame"})
        );
    }
}

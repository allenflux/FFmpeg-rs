//! 只有容器明确给出的色彩、显示矩阵和 HDR 数据才作为元数据输出。
//! 普通的文件信息仍由已有的容器探测器负责，以下逻辑也为更多 RFF 容器提供回退。
mod mov;
mod spatial;
use super::*;
use rff_core::ColorRange;
use std::fmt::Write as _;

fn color_name(id: u16, kind: &str) -> Option<&'static str> {
    match (kind, id) {
        ("color_space", 0) => Some("gbr"),
        (_, 1) => Some("bt709"),
        (_, 4) => Some(if kind == "color_space" {
            "fcc"
        } else if kind == "color_transfer" {
            "gamma22"
        } else {
            "bt470m"
        }),
        (_, 5) => Some(if kind == "color_transfer" {
            "gamma28"
        } else {
            "bt470bg"
        }),
        (_, 6) => Some("smpte170m"),
        (_, 7) => Some("smpte240m"),
        ("color_space", 8) => Some("ycgco"),
        ("color_transfer", 8) => Some("linear"),
        ("color_space", 9) => Some("bt2020nc"),
        ("color_space", 10) => Some("bt2020c"),
        ("color_primaries", 9) => Some("bt2020"),
        ("color_primaries", 11) => Some("smpte431"),
        ("color_primaries", 12) => Some("smpte432"),
        ("color_transfer", 13) => Some("iec61966-2-1"),
        ("color_transfer", 14) => Some("bt2020-10"),
        ("color_transfer", 15) => Some("bt2020-12"),
        ("color_transfer", 16) => Some("smpte2084"),
        ("color_transfer", 18) => Some("arib-std-b67"),
        _ => None,
    }
}

pub(super) fn colors(row: &mut Row, s: &Stream) {
    let range = match s.color_range {
        ColorRange::Limited => Some("tv"),
        ColorRange::Full => Some("pc"),
        _ => None,
    };
    row.add("color_range", range);
    for (key, id) in [
        ("color_space", s.color.matrix),
        ("color_transfer", s.color.transfer),
        ("color_primaries", s.color.primaries),
    ] {
        row.add(key, color_name(id, key));
    }
}

// 旋转与缩放可同时存在。分别归一化两列，再按逆时针为正计算角度。
fn matrix_info(m: [i32; 9]) -> (Option<(u32, u32)>, Option<i32>) {
    let (a, b, c, d) = (
        f64::from(m[0]),
        f64::from(m[1]),
        f64::from(m[3]),
        f64::from(m[4]),
    );
    let (x, y) = (a.hypot(c), b.hypot(d));
    if x == 0. || y == 0. {
        return (None, None);
    }
    let scale = if x > 1. && y > 1. && x < 16777216. && y < 16777216. && (x / y - 1.).abs() > 0.01 {
        let q = crate::utility::av_d2q(x / y, i32::MAX);
        Some((q.num as u32, q.den as u32))
    } else {
        None
    };
    (
        scale,
        Some((-(b / y).atan2(a / x).to_degrees()).round() as i32),
    )
}

pub(in crate::probe) fn display(row: &mut Row, s: &Stream, opts: &Options) {
    let mut fields = Row::default();
    let (aspect, angle) = s.display_matrix.map(matrix_info).unwrap_or_default();
    if let Some((num, den)) = aspect.or(s.pixel_aspect).filter(|&(n, d)| n > 0 && d > 0) {
        fields.add("sample_aspect_ratio", format!("{num}:{den}"));
        let (w, h) = (
            u64::from(s.width) * u64::from(num),
            u64::from(s.height) * u64::from(den),
        );
        if w > 0 && h > 0 {
            let (mut a, mut b) = (w, h);
            while b != 0 {
                (a, b) = (b, a % b);
            }
            fields.add("display_aspect_ratio", format!("{}:{}", w / a, h / a));
        }
    }
    colors(&mut fields, s);
    let mut pos = row
        .0
        .iter()
        .position(|(key, _)| {
            matches!(
                *key,
                "is_avc" | "id" | "r_frame_rate" | "time_base" | "tags"
            )
        })
        .unwrap_or(row.0.len());
    for (name, value) in fields.0 {
        if opts.stream.entries.contains(name) && !row.0.iter().any(|(n, _)| *n == name) {
            row.0.insert(pos, (name, value));
            pos += 1;
        }
    }
    if !opts.stream.side.enabled() {
        return;
    }
    let mut push = |value| side(row, &opts.stream.side, opts, value);
    if let Some(matrix) = s.display_matrix {
        let mut text = String::new();
        for (i, v) in matrix.as_chunks::<3>().0.iter().enumerate() {
            let _ = write!(text, "\n{i:08x}: {:12}{:12}{:12}", v[0], v[1], v[2]);
        }
        text.push('\n');
        let mut datum = json!({"side_data_type":"Display Matrix","displaymatrix":text});
        if let Some(degrees) = angle {
            datum["rotation"] = json!(degrees);
        }
        push(datum);
    }
    if let Some(m) = s.mastering_display {
        let mut v = json!({"side_data_type":"Mastering display metadata"});
        for (name, (x, y)) in [
            ("red", m.red),
            ("green", m.green),
            ("blue", m.blue),
            ("white_point", m.white_point),
        ] {
            v[format!("{name}_x")] = Value::String(format!("{x}/50000"));
            v[format!("{name}_y")] = Value::String(format!("{y}/50000"));
        }
        v["min_luminance"] = Value::String(format!("{}/10000", m.min_luminance));
        v["max_luminance"] = Value::String(format!("{}/10000", m.max_luminance));
        push(v);
    }
    if let Some(light) = s.content_light {
        push(
            json!({"side_data_type":"Content light level metadata","max_content":light.max_cll,"max_average":light.max_fall}),
        );
    }
}

fn stream(s: &Stream, section: &Section, timing: Option<&mov::Timing>) -> Row {
    let mut row = Row::default();
    row.add("index", s.index);
    let codec = match s.codec_tag.as_ref() {
        Some(b"ilbc") => "ilbc",
        Some(b"ima4") => "adpcm_ima_qt",
        Some(b"lpcm") => s
            .codec_string
            .as_deref()
            .unwrap_or_else(|| s.codec_id.name()),
        _ => s.codec_id.name(),
    };
    row.add("codec_name", codec);
    if timing.is_some() {
        match s.codec_id {
            CodecId::Hevc if s.extradata.len() >= 23 && s.extradata[0] == 1 => {
                let profile = match s.extradata[1] & 31 {
                    1 => Some("Main"),
                    2 => Some("Main 10"),
                    3 => Some("Main Still Picture"),
                    4 => Some("Rext"),
                    _ => None,
                };
                row.add("profile", profile);
                row.add("level", s.extradata[12]);
            }
            CodecId::Aac if !s.extradata.is_empty() => {
                // AudioSpecificConfig 头五位为对象类型。
                let profile = match s.extradata[0] >> 3 {
                    1 => Some("Main"),
                    2 => Some("LC"),
                    3 => Some("SSR"),
                    4 => Some("LTP"),
                    5 => Some("HE-AAC"),
                    29 => Some("HE-AACv2"),
                    _ => None,
                };
                row.add("profile", profile);
                row.add("level", -99);
            }
            _ => {}
        }
    }
    row.add("codec_type", s.media_type.to_string());
    if timing.is_some()
        && let Some(tag) = s.codec_tag
    {
        row.add(
            "codec_tag_string",
            String::from_utf8_lossy(&tag).into_owned(),
        );
        row.add("codec_tag", format!("0x{:04x}", u32::from_le_bytes(tag)));
    }
    if s.media_type == MediaType::Video {
        row.add("width", s.width);
        row.add("height", s.height);
        let mut pixels = s.pixel_format.map(|p| p.name().to_owned());
        if timing.is_some() && section.entries.contains("pix_fmt") && pixels.is_none() {
            let config = match s.codec_id {
                CodecId::Hevc => rff_format::hvc::parse_hvcc(&s.extradata),
                CodecId::H264 => rff_format::avc::parse_avcc(&s.extradata),
                _ => None,
            };
            pixels = config.and_then(|c| {
                crate::probe::transport::pixels(s.codec_id.name(), &c.headers_annexb)
            });
        }
        row.add("pix_fmt", pixels);
    }
    if s.media_type == MediaType::Audio {
        let aac = timing.is_some() && s.codec_id == CodecId::Aac;
        row.add(
            "sample_fmt",
            s.sample_format.map(|p| p.name()).or(aac.then_some("fltp")),
        );
        row.add("sample_rate", s.sample_rate.to_string());
        row.add("channels", s.channels);
        if aac {
            row.add(
                "channel_layout",
                match s.channels {
                    1 => Some("mono"),
                    2 => Some("stereo"),
                    6 => Some("5.1"),
                    8 => Some("7.1"),
                    _ => None,
                },
            );
            row.add("bits_per_sample", 0);
        }
        row.add("initial_padding", timing.map_or(0, |t| t.padding));
        row.add("seek_preroll", 0);
    }
    let mut flags = Map::new();
    if let Some(t) = timing {
        let average = t.average.as_deref().unwrap_or("0/0");
        row.add("r_frame_rate", t.nominal.as_deref().unwrap_or(average));
        row.add("avg_frame_rate", average);
        for (name, enabled) in [
            ("default", s.disposition.enabled.unwrap_or(true)),
            ("forced", s.disposition.forced),
            ("original", s.disposition.original),
            ("comment", s.disposition.commentary),
            ("hearing_impaired", s.disposition.hearing_impaired),
            ("visual_impaired", s.disposition.visual_impaired),
            ("attached_pic", false),
            ("multilayer", t.layer_bytes.is_some()),
        ] {
            if section.disposition.contains(name) {
                flags.insert(name.into(), json!(u8::from(enabled)));
            }
        }
    }
    let seconds = |d: i64| format!("{:.6}", d as f64 * s.time_base.as_f64());
    row.add("time_base", s.time_base.to_string());
    if let Some(t) = timing {
        row.add("start_pts", t.start);
        row.add("start_time", t.start.map(seconds));
    }
    let duration = timing.and_then(|t| t.duration).or(s.duration);
    row.add("duration_ts", duration);
    row.add("duration", duration.map(seconds));
    if let Some(t) = timing {
        row.add("bit_rate", t.bit_rate.as_deref());
    }
    let count = timing.map_or(s.nb_frames, |t| t.frames);
    row.add("nb_frames", count.map(|n| n.to_string()));
    if !s.extradata.is_empty() {
        row.add(
            "extradata_size",
            s.extradata.len() as u64 + timing.and_then(|t| t.layer_bytes).unwrap_or_default(),
        );
    }
    let mut tags = Map::new();
    if section.tags.contains("language")
        && let Some(lang) = &s.language
    {
        tags.insert("language".into(), json!(lang));
    }
    row.finish(section, tags, flags);
    row
}

// Symphonia does not cover all MOV codecs, notably HEVC. Use the same
// seekable demuxer and timing logic as the ordinary file fallback.
pub(in crate::probe) fn range_fallback(
    opts: &Options,
    mut file: crate::media::remote::Remote,
    fmt: &str,
    movie: &mp4::Index,
) -> io::Result<Report> {
    let size = file.len();
    let flv = (fmt == "flv")
        .then(|| flv::Metadata::read(&mut file, size))
        .transpose()?;
    let avi = (fmt == "avi").then(|| file.header().to_vec());
    file.rewind()?;
    let mut demux = crate::media::formats()
        .open_demuxer_seekable(fmt, Box::new(file))
        .map_err(invalid)?;
    let mut streams = demux.read_header().map_err(invalid)?;
    for stream in &mut streams {
        vui::enrich(stream, &[]);
    }
    opts.access.header(&streams)?;
    if let Some(data) = &avi {
        input::avi_lengths(data, &mut streams);
    }
    let mut ordinal = 0;
    let mut selected = Vec::new();
    for (i, s) in streams.iter_mut().enumerate() {
        if s.index != i || s.time_base.num <= 0 || s.time_base.den <= 0 {
            return Err(invalid("轨道索引或时间基无效"));
        }
        if let Some(metadata) = &flv {
            metadata.enrich(s);
        }
        if opts.select.matches(&s.media_type.to_string(), &mut ordinal) {
            selected.push(i);
        }
    }
    let mut report = describe(
        Header {
            size,
            streams: &streams,
            selected: &selected,
            demux: &mut *demux,
            programs: 0,
            fmt,
            flv: flv.as_ref(),
        },
        opts,
        movie,
    );
    for (&i, row) in selected.iter().zip(&mut report.streams) {
        let s = &streams[i];
        if s.media_type != MediaType::Video {
            continue;
        }
        let rate = if avi.is_some() {
            Some(format!("{}/{}", s.time_base.den, s.time_base.num))
        } else {
            flv.as_ref().and_then(|m| m.fps).map(|fps| {
                let q = crate::utility::av_d2q(fps, 1_000_000);
                format!("{}/{}", q.num, q.den)
            })
        };
        if let Some(rate) = rate {
            for key in ["avg_frame_rate", "r_frame_rate"] {
                if opts.stream.entries.contains(key) {
                    row.add(key, rate.as_str());
                }
            }
        }
    }
    Ok(report)
}

struct Header<'a> {
    size: u64,
    fmt: &'a str,
    streams: &'a [Stream],
    selected: &'a [usize],
    programs: usize,
    flv: Option<&'a flv::Metadata>,
    demux: &'a mut dyn rff_format::Demuxer,
}

pub(super) fn fallback(source: &mut Source, opts: &Options, movie: &mp4::Index) -> Report {
    describe(
        Header {
            size: source.size,
            fmt: source.fmt,
            streams: &source.streams,
            selected: &source.selected,
            programs: source.programs.len(),
            flv: source.flv.as_ref(),
            demux: &mut *source.demux,
        },
        opts,
        movie,
    )
}

fn describe(source: Header<'_>, opts: &Options, movie: &mp4::Index) -> Report {
    let mp4 = matches!(source.fmt, "mp4" | "mov");
    let index = mp4.then(|| source.demux.sample_index()).flatten();
    let timings: Vec<_> = source
        .streams
        .iter()
        .map(|s| mov::Timing::read(s, index.as_deref()?, movie.by_stream(s)))
        .collect();
    let mut format = Row::default();
    format.add("filename", opts.filename());
    format.add("nb_streams", source.streams.len());
    format.add("nb_programs", source.programs);
    format.add("nb_stream_groups", 0);
    let duration = if mp4 {
        format.add("format_name", "mov,mp4,m4a,3gp,3g2,mj2");
        format.add("format_long_name", "QuickTime / MOV");
        let (start, duration) = mov::span(source.streams, &timings);
        format.add("start_time", start.map(|v| format!("{v:.6}")));
        duration
    } else {
        format.add("format_name", source.fmt);
        source
            .streams
            .iter()
            .filter_map(|s| Some(s.duration? as f64 * s.time_base.as_f64()))
            .reduce(f64::max)
            .or_else(|| source.flv?.duration)
    };
    if let Some(flv) = source.flv {
        format.add("format_long_name", "FLV (Flash Video)");
        format.add(
            "start_time",
            flv.audio
                .into_iter()
                .chain(flv.video)
                .min()
                .map(|v| format!("{:.6}", v as f64 / 1000.)),
        );
    }
    format.add("duration", duration.map(|v| format!("{v:.6}")));
    format.add("size", source.size.to_string());
    format.add("bit_rate", duration.and_then(|d| rate(source.size, d)));
    let mut tags = Map::new();
    if let Some(dict) = source.demux.metadata() {
        for (key, value) in dict.iter() {
            if opts.format.tags.contains(key) {
                tags.insert(key.to_owned(), value.into());
            }
        }
    }
    format.finish(&opts.format, tags, Map::new());
    let mut report = Report {
        format: Some(format),
        ..Default::default()
    };
    if opts.stream.enabled() {
        report.streams = source
            .selected
            .iter()
            .map(|&i| stream(&source.streams[i], &opts.stream, timings[i].as_ref()))
            .collect();
    }
    report
}

pub(super) fn metadata(
    source: &mut Source,
    opts: &Options,
    report: &mut Report,
    movie: &mp4::Index,
) -> io::Result<()> {
    let mut budget = (crate::limits::memory_bytes() / 32).min(16 << 20);
    let exact_duration = |s: &Stream| {
        (source.fmt == "caf" && matches!(s.codec_tag.as_ref(), Some(b"ima4" | b"ilbc" | b"lpcm")))
            || (s.codec_id == CodecId::Opus && matches!(source.fmt, "mov" | "mp4"))
    };
    if let [s] = source.streams.as_slice()
        && exact_duration(s)
        && let Some(duration) = s.duration
        && let Some(row) = &mut report.format
    {
        let seconds = duration as f64 * s.time_base.as_f64();
        for (k, v) in &mut row.0 {
            if *k == "duration" {
                *v = json!(format!("{seconds:.6}"));
            }
        }
    }
    if opts.chapter.enabled() && report.chapters.is_empty() {
        let hidden = spatial::hidden_chapters(&source.ebml);
        for c in source.demux.chapters() {
            if hidden.contains(&c.id) {
                continue;
            }
            let mut row = Row::default();
            row.add("id", c.id);
            row.add("time_base", c.time_base.to_string());
            let tb = c.time_base.as_f64();
            if !tb.is_finite() || tb <= 0. {
                return Err(invalid("章节时间基无效"));
            }
            row.add("start", c.start);
            row.add("start_time", format!("{:.6}", c.start as f64 * tb));
            row.add("end", c.end);
            row.add("end_time", format!("{:.6}", c.end as f64 * tb));
            let mut tags = Map::new();
            budget = budget
                .checked_sub(1024)
                .ok_or_else(|| invalid("章节数量超过预算"))?;
            for (k, v) in c.metadata.iter() {
                if opts.chapter.tags.contains(k) {
                    budget = budget
                        .checked_sub(k.len() + v.len() + 128)
                        .ok_or_else(|| invalid("章节标签超过预算"))?;
                    tags.insert(k.to_owned(), v.into());
                }
            }
            row.finish(&opts.chapter, tags, Map::new());
            report.chapters.push(row);
        }
    }
    for (&i, row) in source.selected.iter().zip(&mut report.streams) {
        let s = &source.streams[i];
        if opts.show_data && opts.stream.entries.contains("extradata") {
            let text = dump(&s.extradata, opts)?;
            budget = budget
                .checked_sub(text.len())
                .ok_or_else(|| invalid("流附加数据超过预算"))?;
            let pos = row
                .0
                .iter()
                .position(|(key, _)| {
                    matches!(
                        *key,
                        "extradata_size" | "tags" | "side_data_list" | "disposition"
                    )
                })
                .unwrap_or(row.0.len());
            row.0.insert(pos, ("extradata", json!(text)));
        }
        if let Some(initial) = &opts.data_hash
            && opts.stream.entries.contains("extradata_hash")
            && !s.extradata.is_empty()
        {
            let pos = row
                .0
                .iter()
                .position(|(key, _)| matches!(*key, "tags" | "side_data_list" | "disposition"))
                .unwrap_or(row.0.len());
            row.0.insert(
                pos,
                ("extradata_hash", json!(data_hash(initial, &s.extradata))),
            );
        }
        let want_mime = opts.stream.entries.contains("mime_codec_string");
        let want_delay = s.media_type == MediaType::Video
            && matches!(source.fmt, "mp4" | "mov")
            && opts.stream.entries.contains("has_b_frames");
        if want_mime || want_delay {
            let mut pos = row
                .0
                .iter()
                .take_while(|(k, _)| {
                    matches!(
                        *k,
                        "index"
                            | "codec_name"
                            | "codec_long_name"
                            | "profile"
                            | "level"
                            | "codec_type"
                            | "codec_tag_string"
                            | "codec_tag"
                    )
                })
                .count();
            if want_mime && let Some(mime) = crate::avformat::stream_mime(s) {
                row.0.insert(pos, ("mime_codec_string", json!(mime)));
                pos += 1;
            }
            if want_delay
                && let Some(index) = source.demux.sample_index()
                && let Some(delay) = mov::video_delay(s, index)
            {
                pos += row.0[pos..]
                    .iter()
                    .take_while(|(k, _)| {
                        matches!(*k, "width" | "height" | "coded_width" | "coded_height")
                    })
                    .count();
                row.0.insert(pos, ("has_b_frames", json!(delay)));
            }
        }
        if let Some(flv) = &source.flv {
            let ts = if source.streams[i].media_type == MediaType::Video {
                flv.video
            } else {
                flv.audio
            };
            let mut pos = row
                .0
                .iter()
                .position(|(k, _)| matches!(*k, "duration" | "duration_ts" | "nb_frames"))
                .unwrap_or(row.0.len());
            for (key, val) in [
                ("start_pts", json!(ts)),
                (
                    "start_time",
                    json!(ts.map(|v| format!("{:.6}", v as f64 / 1000.))),
                ),
            ] {
                if opts.stream.entries.contains(key) {
                    row.0.insert(pos, (key, val));
                    pos += 1;
                }
            }
        }
        if source.streams[i].media_type == MediaType::Audio {
            let s = &source.streams[i];
            let fixed_caf =
                source.fmt == "caf" && matches!(s.codec_tag.as_ref(), Some(b"ima4" | b"ilbc"));
            let timed = exact_duration(s);
            for (key, value) in &mut row.0 {
                match *key {
                    "codec_name" if fixed_caf => {
                        *value = json!(if s.codec_id == CodecId::AdpcmImaQt {
                            "adpcm_ima_qt"
                        } else {
                            "ilbc"
                        })
                    }
                    "duration_ts" if timed && s.duration.is_some() => *value = json!(s.duration),
                    "duration" if timed && s.duration.is_some() => {
                        *value = json!(
                            s.duration
                                .map(|ticks| format!("{:.6}", ticks as f64 * s.time_base.as_f64()))
                        );
                    }
                    "nb_frames" if fixed_caf => *value = json!(s.nb_frames.map(|n| n.to_string())),
                    "profile" if s.codec_id == CodecId::Aac => {
                        if let Some(name) = audio_timing::AacConfig::parse(&s.extradata)
                            .and_then(|cfg| cfg.profile(source.preroll[i] == 4096))
                        {
                            *value = json!(name);
                        }
                    }
                    "initial_padding" if source.padding[i] != 0 => {
                        *value = json!(source.padding[i])
                    }
                    "seek_preroll" => *value = json!(source.preroll[i]),
                    "sample_rate" if s.codec_id == CodecId::Aac && source.preroll[i] == 4096 => {
                        *value = json!(s.sample_rate.to_string())
                    }
                    "channels" if s.codec_id == CodecId::Aac && source.preroll[i] == 4096 => {
                        *value = json!(s.channels)
                    }
                    _ => {}
                }
            }
        }
        if source.streams[i].media_type == MediaType::Video && !opts.raw_format() {
            display(row, &source.streams[i], opts);
            if opts.stream.side.enabled() {
                for datum in spatial::mkv(&source.ebml, s) {
                    side(row, &opts.stream.side, opts, datum);
                }
            }
            if opts.stream.side.enabled()
                && let Some(track) = movie.by_stream(s)
            {
                for (tag, data) in &track.side_data {
                    if let Some(datum) = spatial::datum(tag, data, s) {
                        side(row, &opts.stream.side, opts, datum);
                    }
                }
            }
        }
    }
    if !opts.program.enabled() && !opts.program_stream.enabled() {
        return Ok(());
    }
    for p in &source.programs {
        let mut row = Row::default();
        row.add("program_id", p.id);
        row.add("program_num", p.id);
        row.add("nb_streams", p.pids.len());
        row.add("pmt_pid", p.pmt);
        row.add("pcr_pid", p.pcr);
        let mut tags = Map::new();
        if let Some((name, provider)) = &p.service {
            if opts.program.tags.contains("service_name") {
                tags.insert("service_name".into(), name.as_str().into());
            }
            if opts.program.tags.contains("service_provider") {
                tags.insert("service_provider".into(), provider.as_str().into());
            }
        }
        row.finish(&opts.program, tags, Map::new());
        let mut streams = Vec::new();
        for &i in &source.selected {
            if opts.program_stream.enabled()
                && let Some(&pid) = source.pids.get(i)
                && p.pids.contains(&pid)
            {
                let mut member = stream(&source.streams[i], &opts.program_stream, None);
                if opts.program_stream.entries.contains("id") {
                    member.add("id", format!("0x{pid:x}"));
                }
                p.adjust_codec(pid, &mut member);
                streams.push(member);
            }
        }
        report.programs.push((row, streams));
    }
    Ok(())
}

//! 只有容器明确给出的色彩、显示矩阵和 HDR 数据才作为元数据输出。
//! 普通的文件信息仍由已有的容器探测器负责，以下逻辑也为更多 RFF 容器提供回退。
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
        ("color_primaries", s.color.primaries),
        ("color_transfer", s.color.transfer),
    ] {
        row.add(key, color_name(id, key));
    }
}

fn display(row: &mut Row, s: &Stream, opts: &Options) {
    let mut fields = Row::default();
    if let Some((num, den)) = s.pixel_aspect.filter(|&(n, d)| n > 0 && d > 0) {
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
        // ffprobe 的正方向为逆时针，RFF 的 rotation 为顺时针。
        let angle = s.rotation().map(|x| {
            if x > 180. {
                (360. - x).round() as i32
            } else {
                -x.round() as i32
            }
        });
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

fn stream(s: &Stream, section: &Section) -> Row {
    let mut row = Row::default();
    row.add("index", s.index);
    row.add("codec_name", s.codec_id.name());
    row.add("codec_type", s.media_type.to_string());
    if s.media_type == MediaType::Video {
        row.add("width", s.width);
        row.add("height", s.height);
        row.add("pix_fmt", s.pixel_format.map(|p| p.name()));
    }
    if s.media_type == MediaType::Audio {
        row.add("sample_fmt", s.sample_format.map(|p| p.name()));
        row.add("sample_rate", s.sample_rate.to_string());
        row.add("channels", s.channels);
        row.add("initial_padding", 0);
        row.add("seek_preroll", 0);
    }
    row.add("time_base", s.time_base.to_string());
    row.add("duration_ts", s.duration);
    row.add(
        "duration",
        s.duration
            .map(|d| format!("{:.6}", d as f64 * s.time_base.as_f64())),
    );
    row.add("nb_frames", s.nb_frames.map(|n| n.to_string()));
    let mut tags = Map::new();
    if section.tags.contains("language")
        && let Some(lang) = &s.language
    {
        tags.insert("language".into(), json!(lang));
    }
    row.finish(section, tags, Map::new());
    row
}

pub(super) fn fallback(source: &Source, opts: &Options) -> Report {
    let mut format = Row::default();
    format.add("filename", opts.filename());
    format.add("nb_streams", source.streams.len());
    format.add("nb_programs", source.programs.len());
    format.add("nb_stream_groups", 0);
    format.add("format_name", source.fmt);
    if let Some(flv) = &source.flv {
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
    let duration = source
        .streams
        .iter()
        .filter_map(|s| Some(s.duration? as f64 * s.time_base.as_f64()))
        .reduce(f64::max)
        .or_else(|| source.flv.as_ref()?.duration);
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
            .map(|&i| stream(&source.streams[i], &opts.stream))
            .collect();
    }
    report
}

pub(super) fn metadata(source: &Source, opts: &Options, report: &mut Report) -> io::Result<()> {
    let mut budget = (crate::limits::memory_bytes() / 32).min(16 << 20);
    if opts.chapter.enabled() {
        for c in source.demux.chapters() {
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
            for (key, value) in &mut row.0 {
                match *key {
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
            if let Some(&pid) = source.pids.get(i)
                && p.pids.contains(&pid)
            {
                let mut member = stream(&source.streams[i], &opts.program_stream);
                if opts.program_stream.entries.contains("id") {
                    member.add("id", format!("0x{pid:x}"));
                }
                streams.push(member.into_json());
            }
        }
        row.add("streams", streams);
        report.programs.push(row);
    }
    Ok(())
}

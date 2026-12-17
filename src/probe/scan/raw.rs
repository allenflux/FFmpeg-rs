//! 裸流没有容器索引，所有时长和码率都由用户指定的像素或采样布局推算。
use super::*;

pub(super) fn report(source: &Source, opts: &Options) -> Report {
    let s = &source.streams[0];
    let video = s.codec_id == CodecId::RawVideo;
    let (long, sample, bits) = match source.fmt {
        "s16le" => ("PCM signed 16-bit little-endian", "s16", 16),
        "s24le" => ("PCM signed 24-bit little-endian", "s32", 24),
        "s32le" => ("PCM signed 32-bit little-endian", "s32", 32),
        "f32le" => ("PCM 32-bit floating point little-endian", "flt", 32),
        "f64le" => ("PCM 64-bit floating point little-endian", "dbl", 64),
        "u8" => ("PCM unsigned 8-bit", "u8", 8),
        _ => ("raw video", "", 0),
    };
    let seconds = s.duration.unwrap_or_default() as f64 * s.time_base.as_f64();
    let duration = format!("{seconds:.6}");
    let mut format = Row::default();
    format.add("filename", opts.filename());
    format.add("nb_streams", 1);
    format.add("nb_programs", 0);
    format.add("nb_stream_groups", 0);
    format.add("format_name", source.fmt);
    format.add("format_long_name", long);
    format.add("start_time", video.then_some("0.000000"));
    format.add("duration", duration.as_str());
    format.add("size", source.size.to_string());
    format.add("bit_rate", rate(source.size, (seconds * 1e6).round() / 1e6));
    format.add("probe_score", 0);
    format.finish(&opts.format, Map::new(), Map::new());
    let mut result = Report {
        format: Some(format),
        ..Default::default()
    };
    if !opts.stream.enabled() || source.selected.is_empty() {
        return result;
    }
    let mut row = Row::default();
    row.add("index", 0);
    row.add(
        "codec_name",
        if video {
            "rawvideo".into()
        } else {
            format!("pcm_{}", source.fmt)
        },
    );
    row.add("codec_long_name", long);
    if !matches!(opts.output.style, Style::Json) {
        row.add("profile", "unknown");
    }
    row.add("level", -99);
    row.add("codec_type", s.media_type.to_string());
    let pixel = s.pixel_format.map(|p| p.name()).unwrap_or("");
    let tag = match pixel {
        "yuv420p" => *b"I420",
        "yuv422p" => *b"Y42B",
        "yuv444p" => *b"444P",
        "rgb24" => *b"RGB\x18",
        "rgba" => *b"RGBA",
        "gray" => *b"Y800",
        p if p.starts_with("yuv") && p.ends_with("le") => [
            b'Y',
            b'3',
            if p.starts_with("yuv420") {
                11
            } else if p.starts_with("yuv422") {
                10
            } else {
                0
            },
            if p.ends_with("10le") { 10 } else { 12 },
        ],
        _ => [0; 4],
    };
    row.add(
        "codec_tag_string",
        tag.into_iter()
            .map(|x| {
                if x.is_ascii_graphic() {
                    (x as char).to_string()
                } else {
                    format!("[{x}]")
                }
            })
            .collect::<String>(),
    );
    row.add("codec_tag", format!("0x{:04x}", u32::from_le_bytes(tag)));
    if video {
        row.add("width", s.width);
        row.add("height", s.height);
        row.add("coded_width", s.width);
        row.add("coded_height", s.height);
        row.add("has_b_frames", 0);
        row.add("sample_aspect_ratio", Value::Null);
        row.add("display_aspect_ratio", Value::Null);
        row.add("pix_fmt", pixel);
        if !matches!(opts.output.style, Style::Json) {
            for k in [
                "color_range",
                "color_space",
                "color_transfer",
                "color_primaries",
            ] {
                row.add(k, "unknown");
            }
            row.add("chroma_location", "unspecified");
            row.add("field_order", "unknown");
        }
    } else {
        row.add("sample_fmt", sample);
        row.add("sample_rate", s.sample_rate.to_string());
        row.add("channels", s.channels);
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
        row.add("bits_per_sample", bits);
        row.add("initial_padding", 0);
        row.add("seek_preroll", 0);
    }
    row.add("id", Value::Null);
    row.add(
        "r_frame_rate",
        if video {
            format!("{}/{}", s.time_base.den, s.time_base.num)
        } else {
            "0/0".into()
        },
    );
    row.add("avg_frame_rate", "0/0");
    row.add(
        "time_base",
        format!("{}/{}", s.time_base.num, s.time_base.den),
    );
    row.add("start_pts", video.then_some(0));
    row.add("start_time", video.then_some("0.000000"));
    row.add("duration_ts", s.duration);
    row.add("duration", duration);
    // 原版按包尺寸和轨道时间基四舍五入标称码率，容器码率则按微秒总时长向下取整。
    let bits_per_tick = u128::from(source.size) * 8 / s.duration.unwrap_or(1).max(1) as u128;
    let denominator = s.time_base.num as u128;
    let bps = (bits_per_tick * s.time_base.den as u128 + denominator / 2) / denominator;
    row.add("bit_rate", bps.to_string());
    row.add("max_bit_rate", Value::Null);
    row.add(
        "bits_per_raw_sample",
        (sample == "s32").then(|| bits.to_string()),
    );
    row.add("nb_frames", Value::Null);
    let mut disposition = Map::new();
    for key in [
        "default",
        "dub",
        "original",
        "comment",
        "lyrics",
        "karaoke",
        "forced",
        "hearing_impaired",
        "visual_impaired",
        "clean_effects",
        "attached_pic",
        "timed_thumbnails",
        "non_diegetic",
        "captions",
        "descriptions",
        "metadata",
        "dependent",
        "still_image",
        "multilayer",
    ] {
        if opts.stream.disposition.contains(key) {
            disposition.insert(key.into(), json!(0));
        }
    }
    row.finish(&opts.stream, Map::new(), disposition);
    result.streams.push(row);
    result
}

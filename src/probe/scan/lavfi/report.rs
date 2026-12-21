// SPDX-License-Identifier: LGPL-2.1-or-later
//! wrapped_avframe 在探测端只报告封装头的大小。像素和动态标签不计入包头。
use super::*;
const PACKET_BYTES: usize = std::mem::size_of::<crate::avformat::decoder::AvFrame>();

fn put_times(row: &mut Row, f: &Sample, tb: Rational, decoded: bool) {
    let text = format!("{:.6}", seconds_at(f.pts, tb));
    row.add("pts", f.pts);
    row.add("pts_time", text.clone());
    if decoded {
        row.add("pkt_dts", f.pts);
        row.add("pkt_dts_time", text.clone());
        row.add("best_effort_timestamp", f.pts);
        row.add("best_effort_timestamp_time", text);
    } else {
        row.add("dts", f.pts);
        row.add("dts_time", text);
    }
    row.add("duration", f.duration);
    row.add(
        "duration_time",
        format!("{:.6}", seconds_at(f.duration, tb)),
    );
}
pub(super) fn packet(layout: &Layout, f: &Sample, opts: &Options) -> Row {
    let mut row = Row::default();
    row.add("codec_type", "video");
    row.add("stream_index", f.n);
    put_times(&mut row, f, layout.tb, false);
    row.add("size", PACKET_BYTES.to_string());
    row.add("pos", Value::Null);
    row.add("flags", "___");
    row.finish(&opts.packet, Map::new(), Map::new());
    row
}
pub(super) fn frame(layout: &Layout, f: &Sample, opts: &Options) -> Row {
    let mut row = Row::default();
    row.add("media_type", "video");
    row.add("stream_index", f.n);
    row.add("key_frame", 1);
    put_times(&mut row, f, layout.tb, true);
    row.add("pkt_pos", Value::Null);
    row.add("pkt_size", PACKET_BYTES.to_string());
    row.add("width", layout.size.0);
    row.add("height", layout.size.1);
    for k in ["crop_top", "crop_bottom", "crop_left", "crop_right"] {
        row.add(k, 0);
    }
    row.add("pix_fmt", layout.fmt.name());
    row.add("sample_aspect_ratio", "1:1");
    row.add("pict_type", "I");
    for k in [
        "interlaced_frame",
        "top_field_first",
        "lossless",
        "repeat_pict",
    ] {
        row.add(k, 0);
    }
    for k in [
        "color_range",
        "color_space",
        "color_primaries",
        "color_transfer",
    ] {
        row.add(k, Value::Null);
    }
    row.add("chroma_location", layout.chroma.clone());
    row.add("alpha_mode", "unspecified");
    row.finish(&opts.frame, Map::new(), Map::new());
    if opts.frame.tags.enabled() {
        // wrapped_avframe 的字典经解包覆盖同名条目，旧值由末尾元素补位。
        // 按该顺序迭代，再应用 show_entries 选择器，避免排序改变 compact 输出。
        let mut tags = f.tags.clone();
        let n = tags.len();
        if n > 2 {
            tags[..n - 1].rotate_right(1);
        }
        let mut map = Map::new();
        for (k, v) in tags {
            if opts.frame.tags.contains(&k) {
                map.insert(k, Value::String(v));
                if !matches!(opts.output.style, Style::Json) {
                    row.add("tags", std::mem::take(&mut map));
                }
            }
        }
        if !map.is_empty() {
            row.add("tags", map);
        }
    }
    if f.roi && opts.frame.side.enabled() {
        side(
            &mut row,
            &opts.frame.side,
            opts,
            json!({"side_data_type":"Regions Of Interest"}),
        );
    }
    row
}
pub(super) fn finish(opts: &Options, layout: &Layout, selected: &[bool], counts: &[u64]) -> Report {
    let mut report = Report::default();
    let (w, h) = layout.size;
    let (mut x, mut y) = (w, h);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    if opts.stream.enabled() {
        for (i, &n) in counts.iter().enumerate() {
            if !selected[i] {
                continue;
            }
            let mut row = Row::default();
            row.add("index", i);
            row.add("codec_name", "wrapped_avframe");
            if !opts.bitexact {
                row.add("codec_long_name", "AVFrame to AVPacket passthrough");
            }
            row.add("profile", "unknown");
            row.add("level", -99);
            row.add("codec_type", "video");
            row.add("codec_tag_string", "[0][0][0][0]");
            row.add("codec_tag", "0x0000");
            row.add("width", w);
            row.add("height", h);
            row.add("coded_width", w);
            row.add("coded_height", h);
            row.add("has_b_frames", 0);
            row.add("sample_aspect_ratio", "1:1");
            row.add("display_aspect_ratio", format!("{}:{}", w / x, h / x));
            row.add("pix_fmt", layout.fmt.name());
            for k in [
                "color_range",
                "color_space",
                "color_transfer",
                "color_primaries",
            ] {
                row.add(k, Value::Null);
            }
            row.add("chroma_location", layout.chroma.clone());
            row.add("field_order", "unknown");
            row.add("refs", 1);
            row.add("id", Value::Null);
            let rate = format!("{}/{}", layout.rate.num, layout.rate.den);
            row.add("r_frame_rate", rate.clone());
            row.add("avg_frame_rate", rate);
            row.add("time_base", format!("{}/{}", layout.tb.num, layout.tb.den));
            row.add("start_pts", 0);
            row.add("start_time", "0.000000");
            for k in [
                "duration_ts",
                "duration",
                "bit_rate",
                "max_bit_rate",
                "bits_per_raw_sample",
                "nb_frames",
            ] {
                row.add(k, Value::Null);
            }
            row.add(
                "nb_read_frames",
                if opts.count_frames || opts.frame.enabled() {
                    json!(n.to_string())
                } else {
                    Value::Null
                },
            );
            row.add(
                "nb_read_packets",
                if opts.count_packets || opts.packet.enabled() {
                    json!(n.to_string())
                } else {
                    Value::Null
                },
            );
            let mut disp = Map::new();
            for k in DISPOSITIONS {
                if opts.stream.disposition.contains(k) {
                    disp.insert(k.to_owned(), json!(0));
                }
            }
            row.finish(&opts.stream, Map::new(), disp);
            report.streams.push(row);
        }
    }
    if opts.format.enabled() {
        let mut row = Row::default();
        row.add(
            "filename",
            opts.print_filename
                .as_ref()
                .unwrap_or(&opts.input)
                .to_string_lossy()
                .into_owned(),
        );
        row.add("nb_streams", counts.len());
        row.add("nb_programs", 0);
        row.add("nb_stream_groups", 0);
        row.add("format_name", "lavfi");
        if !opts.bitexact {
            row.add("format_long_name", "Libavfilter virtual input device");
        }
        row.add("start_time", "0.000000");
        for k in ["duration", "size", "bit_rate"] {
            row.add(k, Value::Null);
        }
        row.add("probe_score", 25);
        row.finish(&opts.format, Map::new(), Map::new());
        report.format = Some(row);
    }
    report
}

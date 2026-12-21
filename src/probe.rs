//! 纯 Rust 的 ffprobe 命令入口。普通查询只读容器描述，只有请求帧信息或帧计数时才解码。

mod ape;
mod chapters;
mod id3;
mod mp4;
mod scan;
mod transport;
pub(crate) use scan::{
    AdtsReader, CafReader, Lace, id3_len, mp3_padding, mp3_preroll, ogg_pages, opus_samples,
};

pub(crate) fn itunes_delay(file: &mut (impl Read + Seek), len: u64) -> Option<u32> {
    let index = mp4::Index::read(file, len).ok()?;
    let value = index.tags.get("iTunSMPB")?;
    scan::itunes_padding(value.as_bytes())
}

// iTunSMPB 的三个长度都使用文件内样本表的时钟，HE-AAC 输出采样率可能翻倍。
pub(crate) fn itunes_trim(file: &mut (impl Read + Seek), len: u64) -> Option<(u32, u32, u64)> {
    let index = mp4::Index::read(file, len).ok()?;
    let mut values = index.tags.get("iTunSMPB")?.split_ascii_whitespace();
    u32::from_str_radix(values.next()?, 16).ok()?;
    let delay = u32::from_str_radix(values.next()?, 16).ok()?;
    let padding = u32::from_str_radix(values.next()?, 16).ok()?;
    let samples = u64::from_str_radix(values.next()?, 16).ok()?;
    Some((if delay < 16384 { delay } else { 0 }, padding, samples))
}

use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::Path;
use symphonia::core::{
    codecs::{CodecParameters, audio, video},
    common::Limit,
    formats::{Track, TrackFlags, probe::Hint},
    io::{MediaSource, MediaSourceStream},
    meta::{MetadataOptions, RawValue, StandardTag},
    units::TimeBase,
};

#[derive(Clone, Default)]
struct Fields {
    all: bool,
    names: BTreeSet<String>,
}

impl Fields {
    fn add(&mut self, fields: Option<&str>) {
        if let Some(fields) = fields {
            self.names.extend(
                fields
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            );
        } else {
            self.all = true;
        }
    }

    fn contains(&self, key: &str) -> bool {
        self.all || self.names.contains(key)
    }

    fn enabled(&self) -> bool {
        self.all || !self.names.is_empty()
    }
}

#[derive(Clone, Default)]
struct Section {
    entries: Fields,
    tags: Fields,
    disposition: Fields,
    side: Fields,
}

impl Section {
    fn enabled(&self) -> bool {
        self.entries.enabled()
            || self.tags.enabled()
            || self.disposition.enabled()
            || self.side.enabled()
    }

    fn show_all(&mut self) {
        self.entries.all = true;
        self.tags.all = true;
        self.disposition.all = true;
        self.side.all = true;
    }
}

#[derive(Default)]
struct Selection {
    program: Option<u16>,
    kind: Option<&'static str>,
    index: Option<usize>,
}

impl Selection {
    fn parse(s: &str) -> Result<Self, String> {
        let (program, s) = if let Some(spec) = s.strip_prefix("p:") {
            let (id, tail) = spec.split_once(':').unwrap_or((spec, ""));
            let number = match id.strip_prefix("0x") {
                Some(hex) => u16::from_str_radix(hex, 16),
                None => id.parse(),
            }
            .map_err(|_| format!("无效的节目选择器 {s}"))?;
            if tail.is_empty() {
                return Ok(Self {
                    program: Some(number),
                    ..Default::default()
                });
            }
            (Some(number), tail)
        } else {
            (None, s)
        };
        let (kind, index) = s.split_once(':').map_or((s, None), |(k, i)| (k, Some(i)));
        let (kind, index) = match kind {
            "a" => (Some("audio"), index),
            "v" | "V" => (Some("video"), index),
            "s" => (Some("subtitle"), index),
            "d" => (Some("data"), index),
            _ => (None, Some(s)),
        };
        let index = index
            .map(str::parse)
            .transpose()
            .map_err(|_| format!("无效的流选择器 {s}"))?;
        Ok(Self {
            program,
            kind,
            index,
        })
    }

    // v:0 是第一个视频流，0 是整个文件中序号为零的流。
    fn matches(&self, kind: &str, ordinal: &mut usize) -> bool {
        self.program.is_none() && self.matches_member(kind, ordinal)
    }

    // 指定节目时，仅在属于该节目的流中计算媒体类型序号。
    fn matches_member(&self, kind: &str, ordinal: &mut usize) -> bool {
        if self.kind.is_some_and(|requested| kind != requested) {
            return false;
        }
        let selected = self.index.is_none_or(|index| index == *ordinal);
        *ordinal += 1;
        selected
    }
}

#[derive(Default)]
enum Style {
    Flat,
    #[default]
    Default,
    Json,
    Csv,
    Compact,
}

#[derive(Default)]
struct Output {
    style: Style,
    no_keys: bool,
    no_wrappers: bool,
    compact: bool,
    separator: char,
}

fn boolean(value: &str) -> Result<bool, String> {
    match value {
        "0" | "false" | "no" => Ok(false),
        "1" | "true" | "yes" => Ok(true),
        _ => Err(format!("无效的布尔值 {value}")),
    }
}

impl Output {
    fn parse(spec: &str) -> Result<Self, String> {
        let (name, options) = spec.split_once('=').unwrap_or((spec, ""));
        let mut out = Self::default();
        out.style = match name {
            "default" => Style::Default,
            "json" => Style::Json,
            "flat" => {
                out.separator = '.';
                Style::Flat
            }
            "csv" => {
                out.separator = ',';
                out.no_keys = true;
                Style::Csv
            }
            "compact" => {
                out.separator = '|';
                Style::Compact
            }
            _ => return Err(format!("不支持的输出格式 {name}")),
        };
        for option in options.split(':').filter(|s| !s.is_empty()) {
            let (key, value) = option
                .split_once('=')
                .ok_or_else(|| format!("无效的输出选项 {option}"))?;
            match (&out.style, key) {
                (Style::Flat, "h" | "hierarchical") => out.no_wrappers = !boolean(value)?,
                (Style::Flat, "s" | "sep_char") if value.len() == 1 => {
                    out.separator = value.as_bytes()[0] as char
                }
                (Style::Default, "nw" | "noprint_wrappers") => out.no_wrappers = boolean(value)?,
                (Style::Default | Style::Csv | Style::Compact, "nokey" | "nk") => {
                    out.no_keys = boolean(value)?
                }
                (Style::Csv | Style::Compact, "print_section" | "p") => {
                    out.no_wrappers = !boolean(value)?
                }
                (Style::Csv | Style::Compact, "item_sep" | "s") if value.len() == 1 => {
                    out.separator = value.as_bytes()[0] as char
                }
                (Style::Json, "compact" | "c") => out.compact = boolean(value)?,
                _ => return Err(format!("不支持的输出选项 {option}")),
            }
        }
        Ok(out)
    }
}

#[derive(Default)]
struct Options {
    access: crate::access::Input,
    input: OsString,
    print_filename: Option<OsString>,
    forced: Option<&'static str>,
    raw: crate::options::RawInput,
    preroll: bool,
    custom_io: bool,
    show_data: bool,
    bitexact: bool,
    no_parse: bool,
    buffered: bool,
    packet_tags_explicit: bool,
    packet_side_explicit: bool,
    skip_pred: bool,
    skip_idct: bool,
    data_hash: Option<crate::hashes::DigestState>,
    probe_size: Option<usize>,
    analyze_duration: Option<u64>,
    format: Section,
    stream: Section,
    packet: Section,
    frame: Section,
    chapter: Section,
    program: Section,
    program_explicit: bool,
    program_stream: Section,
    group: Section,
    group_explicit: bool,
    group_stream: Section,
    count_packets: bool,
    count_frames: bool,
    intervals: Vec<scan::Interval>,
    select: Selection,
    output: Output,
    error: bool,
    quiet: bool,
}

impl Options {
    fn filename(&self) -> String {
        match &self.print_filename {
            Some(name) => name.to_string_lossy().into_owned(),
            None if self.input == "-" => "pipe:".into(),
            None => self.input.to_string_lossy().into_owned(),
        }
    }
    fn raw_format(&self) -> bool {
        matches!(
            self.forced,
            Some("rawvideo" | "s16le" | "s24le" | "s32le" | "f32le" | "f64le" | "u8")
        )
    }

    fn entries(&mut self, entries: &str) -> Result<(), String> {
        for section in entries.split(':') {
            let (name, fields) = section
                .split_once('=')
                .map_or((section, None), |(n, f)| (n, Some(f)));
            match name {
                "stream" if fields.is_none() => self.stream.show_all(),
                "format" if fields.is_none() => self.format.show_all(),
                "packet" if fields.is_none() => self.packet.show_all(),
                "frame" if fields.is_none() => self.frame.show_all(),
                "chapter" if fields.is_none() => self.chapter.show_all(),
                "stream_group" if fields.is_none() => self.group.show_all(),
                "stream_group" => {
                    self.group_explicit = true;
                    self.group.entries.add(fields);
                }
                "stream_group_tags" => self.group.tags.add(fields),
                "stream_group_disposition" => self.group.disposition.add(fields),
                "stream_group_components" if fields == Some("") => {}
                "stream_group_stream" if fields.is_none() => self.group_stream.show_all(),
                "stream_group_stream" => self.group_stream.entries.add(fields),
                "stream_group_stream_tags" => self.group_stream.tags.add(fields),
                "stream_group_stream_disposition" => self.group_stream.disposition.add(fields),
                "stream_group_stream_side_data" => self.group_stream.side.add(fields),
                "program" if fields.is_none() => self.program.show_all(),
                "program_stream" if fields.is_none() => self.program_stream.show_all(),
                "packet" => self.packet.entries.add(fields),
                "frame" => self.frame.entries.add(fields),
                "chapter" => self.chapter.entries.add(fields),
                "program" => {
                    self.program_explicit = true;
                    self.program.entries.add(fields)
                }
                "program_stream_tags" => self.program_stream.tags.add(fields),
                "program_stream_disposition" => self.program_stream.disposition.add(fields),
                "program_stream" => self.program_stream.entries.add(fields),
                "chapter_tags" => self.chapter.tags.add(fields),
                "program_tags" => self.program.tags.add(fields),
                "packet_tags" => {
                    self.packet_tags_explicit = true;
                    self.packet.tags.add(fields);
                }
                "frame_tags" => self.frame.tags.add(fields),
                "stream_side_data" | "stream_side_data_list" => self.stream.side.add(fields),
                "packet_side_data" | "packet_side_data_list" => {
                    self.packet_side_explicit = true;
                    self.packet.side.add(fields);
                }
                "frame_side_data" | "frame_side_data_list" => self.frame.side.add(fields),
                "stream" => self.stream.entries.add(fields),
                "format" => self.format.entries.add(fields),
                "stream_tags" => self.stream.tags.add(fields),
                "format_tags" => self.format.tags.add(fields),
                "stream_disposition" => self.stream.disposition.add(fields),
                "error" => self.error = true,
                _ => return Err(format!("不支持的输出段 {name}")),
            }
        }
        Ok(())
    }

    fn parse(args: &[OsString]) -> Result<Self, String> {
        let mut opts = Self::default();
        let mut requested = BTreeSet::new();
        let mut iter = args.iter();
        let mut positional = false;
        while let Some(arg) = iter.next() {
            let name = arg.to_string_lossy();
            if !positional && name == "--" {
                positional = true;
                continue;
            }
            let mut next = || iter.next().ok_or_else(|| format!("选项 {name} 缺少参数"));
            if positional || !name.starts_with('-') || name == "-" || name == "-i" {
                if !opts.input.is_empty() {
                    return Err("只能指定一个输入文件".into());
                }
                opts.input = if !positional && name == "-i" {
                    next()?.clone()
                } else {
                    arg.clone()
                };
                continue;
            }
            match name.as_ref() {
                key if crate::access::Input::accepts(key) => {
                    opts.access.set(key, &next()?.to_string_lossy())?
                }
                "-hide_banner" => {}
                "-print_filename" => opts.print_filename = Some(next()?.clone()),
                "-f" => {
                    let fmt = next()?.to_string_lossy();
                    opts.forced = Some(match fmt.as_ref() {
                        "mov" | "mp4" | "m4a" | "3gp" | "3g2" | "mj2" => "mp4",
                        "webm" => "matroska",
                        _ => [
                            "rawvideo",
                            "s16le",
                            "s24le",
                            "s32le",
                            "f32le",
                            "f64le",
                            "u8",
                            "aac",
                            "matroska",
                            "mp3",
                            "wav",
                            "flac",
                            "ogg",
                            "avi",
                            "flv",
                            "mpegts",
                            "sdp",
                            "caf",
                            "yuv4mpegpipe",
                            "lavfi",
                        ]
                        .into_iter()
                        .find(|&known| known == fmt)
                        .ok_or_else(|| format!("不支持的输入格式 {fmt}"))?,
                    });
                }
                "-sample_rate" | "-ar" => {
                    opts.raw.rate = Some(
                        next()?
                            .to_string_lossy()
                            .parse()
                            .map_err(|_| "无效的采样率")?,
                    )
                }
                "-channels" | "-ac" => {
                    opts.raw.channels = Some(
                        next()?
                            .to_string_lossy()
                            .parse()
                            .map_err(|_| "无效的声道数")?,
                    )
                }
                "-ch_layout" | "-channel_layout" => {
                    opts.raw.channels = Some(match next()?.to_string_lossy().as_ref() {
                        "mono" => 1,
                        "stereo" => 2,
                        "5.1" => 6,
                        "7.1" => 8,
                        _ => return Err("不支持的声道布局".into()),
                    })
                }
                "-video_size" | "-s" => {
                    let (w, h) = crate::avformat::video_size(&next()?.to_string_lossy())
                        .ok_or("无效的视频尺寸")?;
                    opts.raw.size = Some((w as u32, h as u32));
                }
                "-pixel_format" | "-pix_fmt" => {
                    opts.raw.format = Some(
                        rff_core::PixelFormat::from_name(&next()?.to_string_lossy())
                            .ok_or("无效的像素格式")?,
                    )
                }
                "-framerate" | "-r" => {
                    let fps = crate::eval::video_rate(&next()?.to_string_lossy())
                        .map_err(|_| "无效的帧率")?;
                    if fps.num <= 0 || fps.den <= 0 {
                        return Err("帧率必须大于零".into());
                    }
                    let d = crate::av_gcd(i64::from(fps.num), i64::from(fps.den)) as i32;
                    opts.raw.fps = Some((fps.num / d, fps.den / d));
                }
                "-sdp_flags" => {
                    if !matches!(next()?.to_str(), Some("custom_io" | "+custom_io")) {
                        return Err("只支持 SDP custom_io 模式".into());
                    }
                    opts.custom_io = true;
                }
                "-probesize" => {
                    opts.probe_size = Some(
                        next()?
                            .to_string_lossy()
                            .parse::<usize>()
                            .ok()
                            .filter(|&n| n >= 32)
                            .ok_or("无效的探测字节数")?,
                    )
                }
                "-analyzeduration" => {
                    opts.analyze_duration = Some(
                        next()?
                            .to_string_lossy()
                            .parse::<u64>()
                            .map_err(|_| "无效的探测时长")?,
                    )
                }
                "-seek_flags" => {
                    opts.preroll = match next()?.to_string_lossy().as_ref() {
                        "preroll" | "+preroll" | "16" | "0x10" => true,
                        "-preroll" | "0" => false,
                        _ => return Err("无效的 seek_flags".into()),
                    }
                }
                // 本实现没有原版构建字符串和按线程改变的探测结果，线程数仍受预算限制。
                "-bitexact" => opts.bitexact = true,
                "-fflags" => {
                    opts.no_parse = match next()?.to_string_lossy().as_ref() {
                        "+noparse" | "noparse" => true,
                        "-noparse" | "0" => false,
                        _ => return Err("暂不支持该输入格式标志".into()),
                    };
                }
                "-skip_pred" | "-skip_idct" => {
                    let all = match next()?.to_string_lossy().as_ref() {
                        "all" | "48" => true,
                        "default" | "none" | "0" | "-16" => false,
                        _ => return Err(format!("{name} 不支持该跳过策略")),
                    };
                    if name == "-skip_pred" {
                        opts.skip_pred = all;
                    } else {
                        opts.skip_idct = all;
                    }
                }
                "-show_data" => opts.show_data = true,
                "-show_data_hash" => {
                    let alg = next()?;
                    let name = alg.to_string_lossy();
                    opts.data_hash = Some(
                        crate::hashes::DigestState::new(&name)
                            .ok_or_else(|| format!("未知的摘要算法 {name}"))?,
                    );
                }
                "-threads" => {
                    let n = next()?
                        .to_string_lossy()
                        .parse::<u32>()
                        .map_err(|_| "无效的线程数")?;
                    if n > 0 {
                        crate::limits::av_cpu_force_count(n.min(i32::MAX as u32) as i32);
                    }
                }
                "-loglevel" | "-v" => {
                    opts.quiet = matches!(next()?.to_string_lossy().as_ref(), "quiet" | "-8")
                }
                "-show_streams"
                | "-show_format"
                | "-show_packets"
                | "-show_frames"
                | "-show_chapters"
                | "-show_programs"
                | "-show_stream_groups" => {
                    requested.insert(name.into_owned());
                }
                "-count_packets" => opts.count_packets = true,
                "-count_frames" => opts.count_frames = true,
                "-seekable" => {
                    opts.buffered = match next()?.to_string_lossy().as_ref() {
                        "0" => true,
                        "1" | "-1" => false,
                        _ => return Err("无效的可定位标志".into()),
                    };
                }
                "-read_intervals" => {
                    opts.intervals = scan::Interval::parse(&next()?.to_string_lossy())?
                }
                "-show_error" => opts.error = true,
                "-show_entries" => opts.entries(&next()?.to_string_lossy())?,
                "-select_streams" => opts.select = Selection::parse(&next()?.to_string_lossy())?,
                "-of" | "-print_format" | "-output_format" => {
                    opts.output = Output::parse(&next()?.to_string_lossy())?
                }
                _ => return Err(format!("不支持的 ffprobe 选项 {name}")),
            }
        }
        if opts.custom_io != (opts.forced == Some("sdp"))
            || (opts.analyze_duration.is_some() || opts.probe_size.is_some()) && !opts.custom_io
        {
            return Err("SDP 元数据探测需要同时指定 -f sdp 和 -sdp_flags custom_io".into());
        }
        if opts.input.is_empty() {
            return Err("未指定输入文件".into());
        }
        if (opts.raw.rate.is_some() || opts.raw.channels.is_some())
            && (!opts.raw_format() || opts.forced == Some("rawvideo"))
        {
            return Err("采样率和声道配置需要显式指定裸 PCM 输入格式".into());
        }
        if (opts.raw.size.is_some() || opts.raw.format.is_some() || opts.raw.fps.is_some())
            && opts.forced != Some("rawvideo")
        {
            return Err("像素格式、尺寸和帧率需要显式指定裸视频输入格式".into());
        }
        // -show_entries 对指定段的字段选择优先于 -show_*，且与两者的前后顺序无关。
        if requested.contains("-show_stream_groups") {
            if !opts.group_explicit && !opts.group.enabled() {
                opts.group.show_all();
            }
            if !opts.group_stream.enabled() && opts.stream.enabled() {
                opts.group_stream = opts.stream.clone();
            }
        }
        if opts.group.entries.all && !opts.group_stream.enabled() {
            opts.group_stream.show_all();
        }
        if requested.contains("-show_programs") && !opts.program_stream.enabled() {
            if opts.stream.enabled() {
                opts.program_stream = opts.stream.clone();
            } else {
                opts.program_stream.show_all();
            }
        }
        for (flag, section) in [
            ("-show_streams", &mut opts.stream),
            ("-show_format", &mut opts.format),
            ("-show_packets", &mut opts.packet),
            ("-show_frames", &mut opts.frame),
            ("-show_chapters", &mut opts.chapter),
            ("-show_programs", &mut opts.program),
        ] {
            if requested.contains(flag)
                && !section.enabled()
                && !(flag == "-show_programs" && opts.program_explicit)
            {
                section.show_all();
            }
        }
        if opts.program.entries.all && !opts.program_stream.enabled() {
            opts.program_stream.show_all();
        }
        if requested.contains("-show_streams") {
            if !opts.stream.disposition.enabled() {
                opts.stream.disposition.all = true;
            }
            if !opts.stream.tags.enabled() {
                opts.stream.tags.all = true;
            }
        }
        if requested.contains("-show_packets") {
            if !opts.packet_tags_explicit {
                opts.packet.tags.all = true;
            }
            if !opts.packet_side_explicit {
                opts.packet.side.all = true;
            }
        }
        if requested.contains("-show_format") && !opts.format.tags.enabled() {
            opts.format.tags.all = true;
        }
        if requested.contains("-show_frames") && !opts.frame.side.enabled() {
            opts.frame.side.all = true;
        }
        Ok(opts)
    }
}

// 默认文本、紧凑文本和 CSV 都按 ffprobe 的字段顺序输出，不能用排序后的对象代替。
const SIDE_ORDER: &[&str] = &[
    "side_data_type",
    "skip_samples",
    "discard_padding",
    "skip_reason",
    "discard_reason",
    "id",
    "displaymatrix",
    "rotation",
    "max_content",
    "max_average",
    "ambient_illuminance",
    "ambient_light_x",
    "ambient_light_y",
    "dv_version_major",
    "dv_version_minor",
    "dv_profile",
    "dv_level",
    "rpu_present_flag",
    "el_present_flag",
    "bl_present_flag",
    "dv_bl_signal_compatibility_id",
    "dv_md_compression",
    "type",
    "inverted",
    "view",
    "primary_eye",
    "baseline",
    "horizontal_disparity_adjustment",
    "horizontal_field_of_view",
    "projection",
    "bound_left",
    "bound_top",
    "bound_right",
    "bound_bottom",
    "padding",
    "yaw",
    "pitch",
    "roll",
];

mod flat;
#[derive(Default)]
struct Row(Vec<(&'static str, Value)>);

impl Row {
    fn add(&mut self, key: &'static str, value: impl Into<Value>) {
        self.0.push((key, value.into()));
    }

    fn finish(
        &mut self,
        section: &Section,
        tags: Map<String, Value>,
        disposition: Map<String, Value>,
    ) {
        self.0.retain(|(key, _)| section.entries.contains(key));
        if !disposition.is_empty() {
            self.add("disposition", disposition);
        }
        if !tags.is_empty() {
            self.add("tags", tags);
        }
    }

    fn into_json(self) -> Value {
        Value::Object(
            self.0
                .into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.into(), v))
                .collect(),
        )
    }

    fn write(&self, out: &mut impl Write, name: &str, fmt: &Output) -> io::Result<()> {
        self.write_members(out, name, fmt, &[])
    }

    fn write_members(
        &self,
        out: &mut impl Write,
        name: &str,
        fmt: &Output,
        members: &[Row],
    ) -> io::Result<()> {
        let plain = matches!(fmt.style, Style::Default);
        if !fmt.no_wrappers {
            if plain {
                writeln!(out, "[{}]", name.to_ascii_uppercase())?;
            } else {
                write!(out, "{name}")?;
            }
        }
        let mut first = fmt.no_wrappers;
        let mut emit = |prefix: &str, key: &str, value: &Value| -> io::Result<()> {
            if !plain && !first {
                write!(out, "{}", fmt.separator)?;
            }
            first = false;
            if !fmt.no_keys && !key.is_empty() {
                write!(out, "{prefix}{key}=")?;
            }
            let text = match value {
                Value::String(s) => s.clone(),
                Value::Null
                    if matches!(
                        key,
                        "color_space" | "color_transfer" | "color_primaries" | "color_range"
                    ) =>
                {
                    "unknown".into()
                }
                Value::Null => "N/A".into(),
                _ => value.to_string(),
            };
            match fmt.style {
                Style::Csv if text.contains([fmt.separator, '"', '\r', '\n']) => {
                    write!(out, "\"{}\"", text.replace('"', "\"\""))
                }
                Style::Compact => write!(
                    out,
                    "{}",
                    text.replace('\\', "\\\\")
                        .replace('\n', "\\n")
                        .replace('\r', "\\r")
                        .replace(fmt.separator, &format!("\\{}", fmt.separator))
                ),
                Style::Default => writeln!(out, "{text}"),
                _ => write!(out, "{text}"),
            }
        };
        for (key, value) in &self.0 {
            if *key == "side_data_list"
                && let Value::Array(list) = value
            {
                for data in list {
                    let Some(o) = data.as_object() else { continue };
                    if plain && !fmt.no_wrappers {
                        emit("", "", &json!("[SIDE_DATA]"))?;
                    }
                    let prefix = if let Some(typ) = o.get("__type").and_then(Value::as_str) {
                        format!("side_datum/{}:", typ.to_ascii_lowercase().replace(' ', "_"))
                    } else {
                        String::new()
                    };
                    let order = SIDE_ORDER;
                    for &k in order {
                        if let Some(v) = o.get(k) {
                            emit(&prefix, k, v)?;
                        }
                    }
                    for (k, v) in o {
                        if k != "__type" && !order.contains(&k.as_str()) {
                            emit(&prefix, k, v)?;
                        }
                    }
                    if plain && !fmt.no_wrappers {
                        emit("", "", &json!("[/SIDE_DATA]"))?;
                    }
                }
            } else if let Value::Object(nested) = value {
                let prefix = match (*key, plain) {
                    ("tags", true) => "TAG:",
                    ("tags", false) => "tag:",
                    (_, true) => "DISPOSITION:",
                    (_, false) => "disposition:",
                };
                if *key == "disposition" {
                    for k in DISPOSITIONS {
                        if let Some(v) = nested.get(k) {
                            emit(prefix, k, v)?;
                        }
                    }
                } else {
                    for (k, v) in nested {
                        emit(prefix, k, v)?;
                    }
                }
            } else {
                emit("", key, value)?;
            }
        }
        if !plain {
            writeln!(out)?;
        }
        for member in members {
            member.write(out, "stream", fmt)?;
        }
        if plain && !fmt.no_wrappers {
            writeln!(out, "[/{}]", name.to_ascii_uppercase())?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Report {
    streams: Vec<Row>,
    programs: Vec<(Row, Vec<Row>)>,
    groups: Vec<(Row, Vec<Row>)>,
    chapters: Vec<Row>,
    format: Option<Row>,
    error: Option<Row>,
}

impl Report {
    fn json(self, opts: &Options) -> Map<String, Value> {
        let mut root = Map::new();
        let ok = self.format.is_some();
        let nested = |rows: Vec<(Row, Vec<Row>)>, section: &Section| -> Vec<Row> {
            rows.into_iter()
                .map(|(mut row, members)| {
                    if section.enabled() {
                        row.add(
                            "streams",
                            Value::Array(members.into_iter().map(Row::into_json).collect()),
                        );
                    }
                    row
                })
                .collect()
        };
        for (name, enabled, rows) in [
            (
                "programs",
                opts.program.enabled() || opts.program_stream.enabled(),
                nested(self.programs, &opts.program_stream),
            ),
            (
                "stream_groups",
                opts.group.enabled() || opts.group_stream.enabled(),
                nested(self.groups, &opts.group_stream),
            ),
            ("streams", opts.stream.enabled(), self.streams),
            ("chapters", opts.chapter.enabled(), self.chapters),
        ] {
            if ok && enabled {
                root.insert(
                    name.into(),
                    Value::Array(rows.into_iter().map(Row::into_json).collect()),
                );
            }
        }
        if let Some(row) = self.format.filter(|_| opts.format.enabled()) {
            root.insert("format".into(), row.into_json());
        }
        if let Some(row) = self.error {
            root.insert("error".into(), row.into_json());
        }
        root
    }

    fn write(self, opts: &Options, out: &mut impl Write) -> io::Result<()> {
        let fmt = &opts.output;
        if matches!(fmt.style, Style::Flat) {
            return self.write_flat(opts, out);
        }
        if matches!(fmt.style, Style::Json) {
            let root = self.json(opts);
            if fmt.compact {
                serde_json::to_writer(&mut *out, &root)?;
            } else {
                serde_json::to_writer_pretty(&mut *out, &root)?;
            }
            return writeln!(out);
        }
        for (row, members) in self.programs {
            row.write_members(out, "program", fmt, &members)?;
        }
        for (row, members) in self.groups {
            row.write_members(out, "stream_group", fmt, &members)?;
        }
        for row in self.streams.into_iter().filter(|_| opts.stream.enabled()) {
            row.write(out, "stream", fmt)?;
        }
        for row in self.chapters {
            row.write(out, "chapter", fmt)?;
        }
        if let Some(row) = self.format.filter(|_| opts.format.enabled()) {
            row.write(out, "format", fmt)?;
        }
        if let Some(row) = self.error {
            row.write(out, "error", fmt)?;
        }
        Ok(())
    }
}

fn codec_names(codec: Option<&CodecParameters>) -> (&'static str, &'static str, &'static str) {
    use audio::well_known::*;
    use video::well_known::*;
    match codec {
        Some(CodecParameters::Audio(a)) => {
            let (short, long) = match a.codec {
                CODEC_ID_PCM_U8 => ("pcm_u8", "PCM unsigned 8-bit"),
                CODEC_ID_PCM_S16LE => ("pcm_s16le", "PCM signed 16-bit little-endian"),
                CODEC_ID_PCM_S16BE => ("pcm_s16be", "PCM signed 16-bit big-endian"),
                CODEC_ID_PCM_S24LE => ("pcm_s24le", "PCM signed 24-bit little-endian"),
                CODEC_ID_PCM_S24BE => ("pcm_s24be", "PCM signed 24-bit big-endian"),
                CODEC_ID_PCM_S32LE => ("pcm_s32le", "PCM signed 32-bit little-endian"),
                CODEC_ID_PCM_F32LE => ("pcm_f32le", "PCM 32-bit floating point little-endian"),
                CODEC_ID_PCM_F64LE => ("pcm_f64le", "PCM 64-bit floating point little-endian"),
                CODEC_ID_PCM_MULAW => ("pcm_mulaw", "PCM mu-law"),
                CODEC_ID_PCM_ALAW => ("pcm_alaw", "PCM A-law"),
                CODEC_ID_MP3 => ("mp3", "MP3 (MPEG audio layer 3)"),
                CODEC_ID_MP2 => ("mp2", "MP2 (MPEG audio layer 2)"),
                CODEC_ID_FLAC => ("flac", "FLAC (Free Lossless Audio Codec)"),
                CODEC_ID_AAC => ("aac", "AAC (Advanced Audio Coding)"),
                CODEC_ID_ALAC => ("alac", "ALAC (Apple Lossless Audio Codec)"),
                CODEC_ID_OPUS => ("opus", "Opus (Opus Interactive Audio Codec)"),
                CODEC_ID_VORBIS => ("vorbis", "Vorbis"),
                CODEC_ID_AC3 => ("ac3", "ATSC A/52A (AC-3)"),
                CODEC_ID_EAC3 => ("eac3", "ATSC A/52B (AC-3, E-AC-3)"),
                _ => ("unknown", "unknown"),
            };
            ("audio", short, long)
        }
        Some(CodecParameters::Video(v)) => {
            let (short, long) = match v.codec {
                CODEC_ID_H264 => ("h264", "H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10"),
                CODEC_ID_HEVC => ("hevc", "H.265 / HEVC (High Efficiency Video Coding)"),
                CODEC_ID_AV1 => ("av1", "Alliance for Open Media AV1"),
                CODEC_ID_VP9 => ("vp9", "Google VP9"),
                CODEC_ID_VP8 => ("vp8", "On2 VP8"),
                CODEC_ID_MPEG4 => ("mpeg4", "MPEG-4 part 2"),
                CODEC_ID_MPEG2 => ("mpeg2video", "MPEG-2 video"),
                CODEC_ID_MJPEG => ("mjpeg", "Motion JPEG"),
                _ => ("unknown", "unknown"),
            };
            ("video", short, long)
        }
        Some(CodecParameters::Subtitle(_)) => ("subtitle", "unknown", "unknown"),
        _ => ("unknown", "unknown", "unknown"),
    }
}

// 按 AV_DISPOSITION 位号输出，不能使用 JSON 键的字母顺序。
const DISPOSITIONS: [&str; 19] = [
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
];

fn disposition(track: &Track, mp4: Option<&mp4::Track>, fields: &Fields) -> Map<String, Value> {
    let mut values = Map::new();
    for (name, flag) in [
        ("default", TrackFlags::DEFAULT),
        ("forced", TrackFlags::FORCED),
        ("original", TrackFlags::ORIGINAL_LANGUAGE),
        ("comment", TrackFlags::COMMENTARY),
        ("hearing_impaired", TrackFlags::HEARING_IMPAIRED),
        ("visual_impaired", TrackFlags::VISUALLY_IMPAIRED),
        ("descriptions", TrackFlags::TEXT_DESCRIPTIONS),
    ] {
        if fields.contains(name) {
            let enabled =
                track.flags.contains(flag) || name == "default" && mp4.is_some_and(|t| t.enabled);
            values.insert(name.into(), Value::from(u8::from(enabled)));
        }
    }
    // 这里仅枚举普通音视频轨，封面元数据没有当作视频轨输出。
    if fields.contains("attached_pic") {
        values.insert("attached_pic".into(), Value::from(0));
    }
    if fields.contains("multilayer")
        && let Some(entry) = mp4
    {
        values.insert(
            "multilayer".into(),
            Value::from(u8::from(entry.layer_bytes.is_some())),
        );
    }
    for name in DISPOSITIONS {
        if fields.contains(name) {
            values.entry(name).or_insert(json!(0));
        }
    }
    values
}

fn frame_rate(count: u32, base: TimeBase, duration: u64) -> Option<String> {
    let a = u128::from(count) * u128::from(base.denom.get());
    let b = u128::from(duration) * u128::from(base.numer.get());
    if a == 0 || b == 0 {
        return None;
    }
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    Some(format!("{}/{}", a / x, b / x))
}

fn rate(bytes: u64, seconds: f64) -> Option<String> {
    (seconds > 0.0).then(|| ((bytes as f64 * 8.0 / seconds) as u64).to_string())
}

fn audio_fields(
    row: &mut Row,
    codec: &str,
    audio: &audio::AudioCodecParameters,
    wav: bool,
    delay: u64,
) -> Option<String> {
    let channels = audio.channels.as_ref().map(|c| c.count());
    // G.711 的 A 律与 μ 律在文件里每采样占一个字节，解码后才展开为 S16。
    let bits = if matches!(codec, "pcm_alaw" | "pcm_mulaw") {
        8
    } else {
        audio.bits_per_sample.unwrap_or(0)
    };
    let sample_fmt = match codec {
        "pcm_u8" => "u8",
        "pcm_f32le" => "flt",
        "pcm_f64le" => "dbl",
        "aac" | "mp3" | "vorbis" => "fltp",
        "opus" | "ac3" | "eac3" => "fltp",
        "alac" if bits > 16 => "s32p",
        "alac" => "s16p",
        _ if bits > 16 => "s32",
        _ if bits > 0 => "s16",
        _ => "unknown",
    };
    row.add("sample_fmt", sample_fmt);
    row.add("sample_rate", audio.sample_rate.map(|r| r.to_string()));
    row.add("channels", channels);
    let layout = match (wav, channels) {
        (false, Some(1)) => Some("mono"),
        (false, Some(2)) => Some("stereo"),
        (false, Some(6)) => Some("5.1"),
        (false, Some(8)) => Some("7.1"),
        _ => None,
    };
    row.add("channel_layout", layout);
    let pcm = codec.starts_with("pcm_");
    row.add("bits_per_sample", if pcm { bits } else { 0 });
    row.add("initial_padding", delay);
    row.add(
        "seek_preroll",
        match codec {
            "aac" => 1024,
            "mp3" => scan::mp3_preroll(audio.sample_rate.unwrap_or(0), channels == Some(1)),
            _ => 0,
        },
    );
    if !pcm || bits == 0 {
        return None;
    }
    let bps = u128::from(audio.sample_rate?) * u128::from(bits) * channels? as u128;
    Some(bps.to_string())
}

// 单独保存演示时钟，保证容器时长和单流时长使用相同的舍入规则。
struct Clock {
    base: Option<TimeBase>,
    start: Option<i64>,
    ticks: Option<u64>,
}

impl Clock {
    fn read(track: &Track, mp4: Option<&mp4::Track>, format: &str) -> Self {
        let mut base = track.time_base;
        let mut ticks = track.duration.map(|d| d.get());
        let mut start = (format != "wave").then_some(track.start_ts.get());
        // Vorbis 的首包用于建立重叠窗，不是编码器的初始填充。
        if format == "ogg" && codec_names(track.codec_params.as_ref()).1 == "vorbis" {
            start = Some(track.start_ts.get().max(0));
        }
        if let (Some(tb), Some(entry)) = (base, mp4) {
            if let Some(raw) = entry.media_ticks.filter(|_| entry.priming.is_none()) {
                ticks = Some(raw);
            } else if entry.fragment_ticks > 0 {
                ticks = Some(entry.fragment_ticks);
                start = i64::try_from(entry.fragment_start.unwrap_or(0)).ok();
            } else if let Some(length) = entry.duration {
                // 轨道时基常比电影时基精细。先将编辑列表时长换算到轨道时基，
                // 再与真实样本时长取较小值，避免非整毫秒帧率出现舍入偏差。
                let limit =
                    (length * f64::from(tb.denom.get()) / f64::from(tb.numer.get())).round() as u64;
                ticks = Some(ticks.map_or(limit, |n| n.min(limit)));
            }
        }
        if format == "mp3"
            && let Some(tb) = base
        {
            // MP3 的统一时基能精确表示 MPEG 音频的所有标准采样率。
            let scale = 14_112_000u64 * u64::from(tb.numer.get()) / u64::from(tb.denom.get());
            start = i64::try_from(u64::from(track.delay.unwrap_or(0)).saturating_mul(scale)).ok();
            ticks = ticks.and_then(|n| n.checked_mul(scale));
            base = TimeBase::try_from_recip(14_112_000);
        }
        Self { base, start, ticks }
    }

    fn duration(&self) -> Option<f64> {
        let base = self.base?;
        Some(self.ticks? as f64 * f64::from(base.numer.get()) / f64::from(base.denom.get()))
    }

    fn start_seconds(&self) -> Option<f64> {
        let base = self.base?;
        Some(self.start? as f64 * f64::from(base.numer.get()) / f64::from(base.denom.get()))
    }
}

fn track_names(
    track: &Track,
    mp4: Option<&mp4::Track>,
) -> (&'static str, &'static str, &'static str) {
    match mp4.and_then(|t| t.codec).as_ref() {
        Some(b"dvc " | b"dvcp" | b"dvpp" | b"dv5n" | b"dv5p") => {
            ("video", "dvvideo", "DV (Digital Video)")
        }
        Some(b"av01") => ("video", "av1", "Alliance for Open Media AV1"),
        Some(b"tmcd") => ("data", "unknown", "unknown"),
        Some(b"it35") => ("data", "itut_t35", "ITU-T T.35"),
        Some(b"text") if track.codec_params.is_none() => ("data", "bin_data", "binary data"),
        _ => codec_names(track.codec_params.as_ref()),
    }
}

fn stream_row(
    index: usize,
    track: &Track,
    mp4: Option<&mp4::Track>,
    format: &str,
    opts: &Options,
    first_packet: Option<(i64, u64)>,
    period: Option<rff_core::Rational>,
) -> Row {
    let section = &opts.stream;
    let (kind, name, long) = track_names(track, mp4);
    let mut row = Row::default();
    row.add("index", index);
    row.add("codec_name", name);
    if !opts.bitexact {
        row.add("codec_long_name", long);
    }
    let profile = match track.codec_params.as_ref() {
        Some(CodecParameters::Video(video)) => video.profile.map(|p| p.get()),
        Some(CodecParameters::Audio(audio)) => audio.profile.map(|p| p.get()),
        _ => None,
    };
    let profile_name = match (name, profile) {
        ("h264", Some(66)) => Some("Baseline"),
        ("h264", Some(77)) | ("hevc", Some(1)) => Some("Main"),
        ("h264", Some(100)) => Some("High"),
        ("h264", Some(110)) => Some("High 10"),
        ("hevc", Some(2)) => Some("Main 10"),
        ("aac", Some(1)) => Some("LC"),
        _ => None,
    };
    // 没有可用访问单元时，AAC 对象类型不足以证明解码器实际采用的配置。
    let empty_aac =
        name == "aac" && mp4.is_some_and(|t| t.media_ticks.is_some() && t.count.is_none());
    if opts.bitexact {
        row.add("profile", profile.map_or(json!("unknown"), |v| json!(v)));
    } else {
        row.add(
            "profile",
            if empty_aac {
                Some("unknown")
            } else {
                profile_name
            },
        );
    }
    if empty_aac || kind == "audio" {
        row.add("level", -99);
    }
    if let Some(CodecParameters::Video(video)) = &track.codec_params {
        row.add("level", video.level);
    }
    row.add("codec_type", kind);
    let tag = mp4.and_then(|t| t.codec).unwrap_or_else(|| {
        let code: u32 = match (format, name) {
            ("wave", "pcm_f32le" | "pcm_f64le") => 3,
            ("wave", "pcm_alaw") => 6,
            ("wave", "pcm_mulaw") => 7,
            ("wave", n) if n.starts_with("pcm_") => 1,
            _ => 0,
        };
        code.to_le_bytes()
    });
    row.add(
        "codec_tag_string",
        tag.iter()
            .map(|&b| {
                if b.is_ascii_graphic() || b == b' ' {
                    (b as char).to_string()
                } else {
                    format!("[{b}]")
                }
            })
            .collect::<String>(),
    );
    row.add("codec_tag", format!("0x{:04x}", u32::from_le_bytes(tag)));
    let mut bit_rate = None;
    let mut extra_size = None;
    match track.codec_params.as_ref() {
        Some(CodecParameters::Video(video)) => {
            let config = video.extra_data.first().and_then(|extra| {
                extra_size = Some(extra.data.len());
                match name {
                    "h264" => rff_format::avc::parse_avcc(&extra.data),
                    "hevc" => rff_format::hvc::parse_hvcc(&extra.data),
                    _ => None,
                }
            });
            row.add("width", video.width);
            row.add("height", video.height);
            if let Some(config) = config {
                let mut pixels = transport::pixels(name, &config.headers_annexb);
                if name == "hevc"
                    && mp4.is_some_and(|t| t.media_ticks.is_some())
                    && let Some(nal) = rff_format::hvc::find_nal_annexb(&config.headers_annexb, 33)
                    && (2..=65536).contains(&nal.len())
                {
                    // 配置记录中的级别可能已过期，以编码序列参数为准。
                    let rbsp = rusty_h265::nal::unescape(&nal[2..]);
                    if let Ok(Ok(sps)) =
                        std::panic::catch_unwind(|| rusty_h265::ps::parse_sps(&rbsp.data))
                    {
                        if let Some((_, value)) = row.0.iter_mut().find(|(k, _)| *k == "level") {
                            *value = json!(sps.ptl.level_idc);
                        }
                        if sps.vui.is_some_and(|v| v.video_full_range_flag)
                            && pixels.as_deref() == Some("yuv420p")
                        {
                            pixels = Some("yuvj420p".into());
                        }
                    }
                }
                row.add("pix_fmt", pixels);
                if name == "h264" {
                    row.add("is_avc", "true");
                    row.add("nal_length_size", config.nal_len.to_string());
                }
            }
        }
        Some(CodecParameters::Audio(audio)) => {
            let delay = mp4
                .and_then(|m| m.priming)
                .unwrap_or_else(|| u64::from(track.delay.unwrap_or(0)));
            let delay = if format == "ogg" && name == "vorbis" {
                0
            } else {
                delay
            };
            bit_rate = audio_fields(&mut row, name, audio, format == "wave", delay);
            extra_size = audio.extra_data.as_ref().map(|x| x.len());
        }
        _ => {}
    }
    row.add("id", mp4.map(|_| format!("0x{:x}", track.id)));
    let mut clock = Clock::read(track, mp4, format);
    if let Some((pts, _)) = first_packet {
        clock.start = Some(pts);
    }
    let base = clock.base;
    let ticks = clock.ticks;
    let seconds = clock.duration();
    if let (Some(bytes), Some(tb), Some(duration)) =
        (mp4.and_then(|t| t.bytes), base, track.duration)
    {
        bit_rate = tb
            .calc_duration(duration)
            .and_then(|d| rate(bytes, d.as_secs_f64()));
    }
    if let Some(t) = mp4
        && let (Some(bytes), Some(d), Some(tb)) = (t.bytes, t.media_ticks, base)
    {
        bit_rate = rate(
            bytes,
            d as f64 * f64::from(tb.numer.get()) / f64::from(tb.denom.get()),
        );
    }
    let count = mp4.and_then(|t| t.count);
    let fps = if kind == "video" {
        count
            .or_else(|| mp4.map(|entry| entry.fragment_frames))
            .zip(base)
            .zip(ticks)
            .and_then(|((n, tb), d)| frame_rate(n, tb, d))
            .or_else(|| period.map(|r| format!("{}/{}", r.den, r.num)))
            .or_else(|| first_packet.and_then(|(_, dur)| frame_rate(1, base?, dur)))
    } else {
        None
    }
    .unwrap_or_else(|| "0/0".into());
    let nominal = mp4
        .and_then(|t| t.nominal)
        .and_then(|(n, d)| frame_rate(n, base?, d))
        .filter(|_| kind == "video");
    row.add("r_frame_rate", nominal.as_deref().unwrap_or(fps.as_str()));
    row.add("avg_frame_rate", fps);
    row.add(
        "time_base",
        base.map(|tb| format!("{}/{}", tb.numer, tb.denom)),
    );
    row.add("start_pts", clock.start);
    row.add(
        "start_time",
        clock.start_seconds().map(|s| format!("{s:.6}")),
    );
    row.add("duration_ts", ticks);
    row.add("duration", seconds.map(|s| format!("{s:.6}")));
    row.add("bit_rate", bit_rate);
    row.add("max_bit_rate", Value::Null);
    row.add("bits_per_raw_sample", Value::Null);
    row.add("nb_frames", count.map(|n| n.to_string()));
    if let Some(size) = extra_size
        .or_else(|| mp4?.extra_size.map(|n| n as usize))
        .filter(|&n| n > 0)
    {
        row.add(
            "extradata_size",
            size as u64 + mp4.and_then(|t| t.layer_bytes).unwrap_or_default(),
        );
    }
    let mut tags = Map::new();
    if section.tags.contains("language") && (track.language.is_some() || mp4.is_some()) {
        tags.insert(
            "language".into(),
            json!(track.language.as_deref().unwrap_or("und")),
        );
    }
    if section.tags.contains("handler_name")
        && let Some(handler) = mp4.and_then(|t| t.handler.as_ref())
    {
        tags.insert("handler_name".into(), json!(handler));
    }
    row.finish(section, tags, disposition(track, mp4, &section.disposition));
    row
}

// 探测只限制实际读取的总字节数。seek 跳过媒体载荷不计费，也不恢复预算，
// 避免伪造标签长度或重复跳转使探测任务无限制读入数据。
struct ProbeSource {
    buffered: bool,
    inner: Box<dyn MediaSource>,
    remaining: usize,
}

impl Read for ProbeSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = buf.len().min(self.remaining);
        if count == 0 && !buf.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "超出探测读取预算",
            ));
        }
        let n = self.inner.read(&mut buf[..count])?;
        self.remaining -= n;
        Ok(n)
    }
}

impl Seek for ProbeSource {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

impl MediaSource for ProbeSource {
    fn is_seekable(&self) -> bool {
        !self.buffered && self.inner.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.inner.byte_len()
    }
}

fn add_tag(row: &mut Row, k: &str, v: &str, opts: &Options) {
    if matches!(opts.output.style, Style::Json)
        && let Some((_, Value::Object(tags))) = row.0.iter_mut().find(|t| t.0 == "tags")
    {
        tags.entry(k).or_insert(json!(v));
    } else {
        row.add("tags", json!({(k):v}));
    }
}

// The worker requests only stream metadata, without packets, frames or tag payloads.
fn range_probe(opts: &Options) -> io::Result<i32> {
    use crate::media::remote;
    let path = Path::new(&opts.input);
    opts.access.start(path, opts.forced)?;
    if opts.forced.is_some()
        || !matches!(opts.output.style, Style::Json)
        || opts.packet.enabled()
        || opts.frame.enabled()
        || opts.show_data
        || opts.count_packets
        || opts.count_frames
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let registry = crate::media::formats();
    let (mut file, fmt) = remote::Remote::open(path, &opts.access, &registry)?;
    let len = file.len();
    let mut index = mp4::Index::default();
    let mut periods = Vec::new();
    let report = if matches!(fmt.name, "mpegts" | "yuv4mpegpipe") {
        transport::inspect(&mut file, len, opts, &registry, fmt)?
    } else {
        if matches!(fmt.name, "mp4" | "mov") {
            crate::avformat::check_mp4_header_budget(&mut file, len, &opts.access)?;
            index = mp4::Index::read(&mut file, len)?;
            file.rewind()?;
        } else if matches!(fmt.name, "matroska" | "webm") {
            periods = crate::media::webm::periods(file.header());
        }
        match inspect_source(opts, Box::new(file.clone()), Some(len), &index, &periods) {
            Ok(report) => report,
            Err(e)
                if e.kind() == io::ErrorKind::InvalidData
                    && matches!(fmt.name, "mov" | "mp4" | "flv" | "avi") =>
            {
                scan::range_fallback(opts, file, fmt.name, &index)?
            }
            Err(e) => return Err(e),
        }
    };
    let mut data = [0u8; 16384];
    let mut output = &mut data[..];
    report.write(opts, &mut output)?;
    let used = 16384 - output.len();
    remote::json(&data[..used])?;
    Ok(0)
}

fn inspect(opts: &Options, mut file: File, index: &mut mp4::Index) -> io::Result<Report> {
    let len = file.metadata()?.len();
    let mut periods = Vec::new();
    let mut head = [0u8; 8192];
    let n = len.min(head.len() as u64) as usize;
    file.rewind()?;
    file.read_exact(&mut head[..n])?;
    file.rewind()?;
    let registry = crate::media::formats();
    let alignment = scan::transport::sync(&head[..n]);
    if let Some(fmt) = registry.probe(&head[alignment..n]) {
        match fmt.name {
            "mpegts" | "yuv4mpegpipe" => {
                return transport::inspect(&mut file, len, opts, &registry, fmt);
            }
            "matroska" | "webm" => {
                // Matroska 时间基常为毫秒，首包舍入成 33 ms 后已经丢失了真实帧率。
                let mut prefix = [0; 16384];
                let n = file.read(&mut prefix)?;
                periods = crate::media::webm::periods(&prefix[..n]);
                file.rewind()?;
            }
            "mp4" | "mov" => {
                *index = match crate::avformat::check_mp4_budget(&mut file, &opts.access) {
                    Ok(()) => mp4::Index::read(&mut file, len)?,
                    Err(e)
                        if e.kind() == io::ErrorKind::InvalidData
                            && !(opts.packet.enabled()
                                || opts.frame.enabled()
                                || opts.count_packets
                                || opts.count_frames
                                || opts.chapter.enabled()
                                || opts.program.enabled()
                                || opts.program_stream.enabled()) =>
                    {
                        let end = mp4::header_end(&mut file, len)?;
                        crate::avformat::check_mp4_header_budget(&mut file, end, &opts.access)?;
                        mp4::Index::read_header(&mut file, end)?
                    }
                    Err(e) => return Err(e),
                };
                file.rewind()?;
            }
            _ => {}
        }
    }
    let piped = matches!(opts.input.to_str(), Some("-" | "pipe:0" | "pipe:"));
    let wave = if opts.chapter.enabled() && head.starts_with(b"RIFF") && &head[8..12] == b"WAVE" {
        chapters::wave(&mut file, len, opts)?
    } else {
        Vec::new()
    };
    let ape = if head.starts_with(b"wvpk") {
        ape::read(&mut file, len, opts)?
    } else {
        None
    };
    let private = id3::private(&mut file, &head[..n], opts)?;
    let mut report = inspect_source(
        opts,
        Box::new(file),
        (!piped).then_some(len),
        index,
        &periods,
    )?;
    if head.starts_with(b"ID3") || head.first() == Some(&0xff) {
        id3::mp3(&head[..n], &mut report, opts, len);
    }
    index.groups(opts, &mut report)?;
    if !wave.is_empty() {
        report.chapters = wave;
    }
    if let Some(row) = &mut report.format {
        if ape.is_some() {
            row.0.retain(|(key, _)| *key != "tags");
        }
        for (key, value) in ape.into_iter().flatten().chain(private) {
            add_tag(row, &key, &value, opts);
        }
    }
    Ok(report)
}

fn inspect_source(
    opts: &Options,
    source: Box<dyn MediaSource>,
    size: Option<u64>,
    index: &mp4::Index,
    periods: &[Option<rff_core::Rational>],
) -> io::Result<Report> {
    let path = Path::new(&opts.input);
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        hint.with_extension(ext);
    }
    // 探测不展示封面，给标签、轨道输出和容器索引留出独立预算。
    let budget = (crate::limits::memory_bytes() / 16).min(16 << 20);
    let metadata = MetadataOptions::default()
        .limit_tag_bytes(Limit::Maximum(budget / 4))
        .limit_visual_bytes(Limit::Maximum(0));
    let source = ProbeSource {
        buffered: opts.buffered,
        inner: source,
        remaining: (crate::limits::memory_bytes() / 8).min(128 << 20),
    };
    let stream = MediaSourceStream::new(Box::new(source), Default::default());
    let mut reader = symphonia::default::get_probe()
        .probe(&hint, stream, Default::default(), metadata)
        .map_err(|err| {
            if let symphonia::core::errors::Error::IoError(err) = err
                && err.kind() == io::ErrorKind::OutOfMemory
            {
                return err;
            }
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid data found when processing input",
            )
        })?;
    opts.access.count(reader.tracks().len())?;
    for track in reader.tracks() {
        if let Some(CodecParameters::Video(v)) = &track.codec_params {
            opts.access.dimensions(
                v.width.unwrap_or_default().into(),
                v.height.unwrap_or_default().into(),
            )?;
        }
    }
    if reader.tracks().len() > budget / 8192 {
        return Err(io::Error::new(
            io::ErrorKind::OutOfMemory,
            "流数量超出探测内存预算",
        ));
    }
    let mut report = Report::default();
    let format = reader.format_info().short_name;
    if opts.stream.enabled() {
        // MKV 的流头不含起始时间戳，按需读取各轨第一个压缩包，无需解码。
        let mut first = BTreeMap::new();
        if format == "matroska"
            && ["start_pts", "start_time", "avg_frame_rate", "r_frame_rate"]
                .iter()
                .any(|k| opts.stream.entries.contains(k))
        {
            let mut left = budget.min(4 << 20);
            for _ in 0..64 {
                let Ok(Some(pkt)) = reader.next_packet() else {
                    break;
                };
                first
                    .entry(pkt.track_id)
                    .or_insert((pkt.pts.get(), pkt.dur.get()));
                left = left.saturating_sub(pkt.data.len());
                if first.len() == reader.tracks().len() || left == 0 {
                    break;
                }
            }
        }
        let mut ordinal = 0;
        for (i, track) in reader.tracks().iter().enumerate() {
            let (kind, _, _) = track_names(track, index.tracks.get(&track.id));
            if opts.select.matches(kind, &mut ordinal) {
                let mut row = stream_row(
                    i,
                    track,
                    index.tracks.get(&track.id),
                    format,
                    opts,
                    first.get(&track.id).copied(),
                    periods.get(i).copied().flatten(),
                );
                // 缺尾文件不允许用逐包器补元数据，直接复用完整轨道头内的显示矩阵。
                if index.partial
                    && let Some(matrix) = index.tracks.get(&track.id).and_then(|t| t.matrix)
                    && let Some(CodecParameters::Video(v)) = &track.codec_params
                {
                    let mut s = rff_format::Stream::new(i, rff_core::CodecId::None);
                    s.width = v.width.unwrap_or_default().into();
                    s.height = v.height.unwrap_or_default().into();
                    s.display_matrix = Some(matrix);
                    scan::display(&mut row, &s, opts);
                }
                report.streams.push(row);
            }
        }
    }
    let (name, long) = match format {
        "wave" => ("wav", "WAV / WAVE (Waveform Audio)"),
        "isomp4" => ("mov,mp4,m4a,3gp,3g2,mj2", "QuickTime / MOV"),
        "matroska" => ("matroska,webm", "Matroska / WebM"),
        "flac" => ("flac", "raw FLAC"),
        "mp3" => ("mp3", "MP2/3 (MPEG audio layer 2/3)"),
        _ => (format, reader.format_info().long_name),
    };
    let info = reader.media_info();
    let duration = info
        .duration
        .zip(info.time_base)
        .and_then(|(d, tb)| tb.calc_duration(d))
        .map(|d| d.as_secs_f64());
    if opts.chapter.enabled()
        && format == "ogg"
        && let Some(group) = reader.chapters()
    {
        report.chapters = chapters::vorbis(group, duration.unwrap_or(0.), opts)?;
    }
    let start = info
        .time_base
        .filter(|_| format != "wave")
        .and_then(|tb| tb.calc_time(info.start_ts));
    let mut start = start.map(|s| s.as_secs_f64());
    let mut duration = duration;
    if format == "ogg"
        && reader
            .tracks()
            .iter()
            .any(|track| codec_names(track.codec_params.as_ref()).1 == "vorbis")
    {
        start = start.map(|t| t.max(0.));
        duration = duration.map(|t| (t * 1_000_000.).round() / 1_000_000.);
    }
    if format == "isomp4" || format == "mp3" {
        let clocks = reader
            .tracks()
            .iter()
            .map(|t| Clock::read(t, index.tracks.get(&t.id), format));
        start = clocks
            .clone()
            .filter_map(|t| t.start_seconds())
            .reduce(f64::min)
            .or(start);
        duration = clocks
            .filter_map(|t| t.duration())
            .filter(|d| *d > 0.0)
            .reduce(f64::max)
            .or(duration);
    }
    let mut row = Row::default();
    row.add("filename", opts.filename());
    row.add("nb_streams", reader.tracks().len());
    row.add("nb_programs", 0);
    row.add("nb_stream_groups", 0);
    row.add("format_name", name);
    if !opts.bitexact {
        row.add("format_long_name", long);
    }
    row.add("start_time", start.map(|s| format!("{s:.6}")));
    row.add("duration", duration.map(|s| format!("{s:.6}")));
    row.add("size", size.map(|s| s.to_string()));
    row.add(
        "bit_rate",
        size.zip(duration)
            .and_then(|(bytes, secs)| rate(bytes, secs)),
    );
    if format == "ogg" {
        row.add("probe_score", if opts.forced.is_some() { 0 } else { 100 });
    }
    let mut tags = Map::new();
    for (k, v) in &index.tags {
        if opts.format.tags.contains(k) {
            tags.insert(k.clone(), Value::String(v.clone()));
        }
    }
    if (opts.format.tags.enabled() || format == "ogg" && opts.stream.tags.enabled())
        && let Some(metadata) = reader.metadata().skip_to_latest()
    {
        let mut remaining = budget / 4;
        for tag in &metadata.media.tags {
            if format == "ogg" {
                if let RawValue::String(value) = &tag.raw.value
                    && opts.stream.tags.contains(&tag.raw.key)
                    && let Some(row) = report.streams.first_mut()
                    && let Some(rest) = remaining.checked_sub(tag.raw.key.len() + value.len() + 64)
                {
                    add_tag(row, &tag.raw.key, value.as_ref(), opts);
                    remaining = rest;
                }
                continue;
            }
            let key = match &tag.std {
                Some(StandardTag::Encoder(_)) => "encoder",
                Some(StandardTag::TrackTitle(_)) => "title",
                Some(StandardTag::Artist(_)) => "artist",
                Some(StandardTag::Album(_)) => "album",
                Some(StandardTag::Genre(_)) => "genre",
                Some(StandardTag::Comment(_)) => "comment",
                _ => &tag.raw.key,
            };
            if let RawValue::String(value) = &tag.raw.value
                && opts.format.tags.contains(key)
                && let Some(rest) = remaining.checked_sub(key.len() + value.len() + 64)
            {
                tags.insert(key.to_string(), Value::String(value.as_ref().clone()));
                remaining = rest;
            }
        }
    }
    row.finish(&opts.format, tags, Map::new());
    report.format = Some(row);
    Ok(report)
}

pub fn run(args: &[OsString]) -> i32 {
    if args
        .iter()
        .take_while(|v| *v != "-i")
        .any(|v| v.to_str().is_some_and(crate::media::listing))
    {
        return 0;
    }
    let opts = match Options::parse(args) {
        Ok(opts) => opts,
        Err(err) => {
            let _ = writeln!(io::stderr(), "ffprobe: {err}");
            return 1;
        }
    };
    let mut out = io::BufWriter::new(io::stdout().lock());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::avutil::with_alloc_limit(opts.access.alloc, || {
            if crate::media::remote::enabled() {
                range_probe(&opts)
            } else {
                scan::process(&opts, &mut out)
            }
        })
    }))
    .unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "容器或解码器异常终止",
        ))
    });
    let (report, status) = match result {
        Ok(status) => return if out.flush().is_err() { 1 } else { status },
        Err(err) => {
            let mut report = Report::default();
            let message = err.to_string();
            let text = message.split(" (os error ").next().unwrap_or(&message);
            if !opts.quiet {
                let _ = writeln!(io::stderr(), "{}: {text}", opts.input.to_string_lossy());
            }
            if crate::media::remote::enabled() {
                return 1;
            }
            if opts.error {
                // 与 AVERROR(ENOMEM)、AVERROR_INVALIDDATA 的取值保持一致。
                let code = match err.kind() {
                    io::ErrorKind::OutOfMemory => -12,
                    _ => err
                        .raw_os_error()
                        .map(i32::saturating_neg)
                        .unwrap_or(-1_094_995_529),
                };
                let mut row = Row::default();
                row.add("code", code);
                row.add("string", text);
                report.error = Some(row);
            }
            (report, 1)
        }
    };
    if report
        .write(&opts, &mut out)
        .and_then(|()| out.flush())
        .is_err()
    {
        1
    } else {
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn options(args: &str) -> Result<Options, String> {
        Options::parse(
            &args
                .split_whitespace()
                .map(OsString::from)
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn explicit_input_formats_validate_related_options() {
        let opts=options("-f rawvideo -video_size 5x3 -framerate 30000/1001 -pixel_format yuv420p -print_filename view.raw original.raw").unwrap();
        assert_eq!(opts.raw.size, Some((5, 3)));
        assert_eq!(opts.raw.fps, Some((30000, 1001)));
        assert_eq!(opts.input, "original.raw");
        assert_eq!(opts.filename(), "view.raw");
        for bad in [
            "-f rawvideo -ar 48000 in.raw",
            "-f wav -video_size 1x1 x.wav",
            "-f bogus x.raw",
            "-seek_flags junk x.mp3",
            "-f rawvideo -framerate 0 x.raw",
        ] {
            assert!(options(bad).is_err());
        }
    }

    #[test]
    fn odd_planar_input_reports_packet_offsets_and_exact_ticks() {
        let mut opts=options("-f rawvideo -video_size 5x3 -framerate 30000/1001 -of compact -show_entries packet=pts,duration,pos,size:stream=codec_name,r_frame_rate,nb_read_packets -count_packets in.raw").unwrap();
        let path = std::env::temp_dir().join(format!("ffprobe-odd-{}.raw", std::process::id()));
        let mut file = File::create_new(&path).unwrap();
        // 5×3 的 4:2:0 平面长度为 15 + 6 + 6。
        file.write_all(&[0; 54]).unwrap();
        drop(file);
        opts.input = path.clone().into_os_string();
        let mut out = Vec::new();
        let result = scan::process(&opts, &mut out);
        std::fs::remove_file(path).unwrap();
        assert_eq!(result.unwrap(), 0);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "packet|pts=0|duration=1|size=27|pos=0\npacket|pts=1|duration=1|size=27|pos=27\nstream|codec_name=rawvideo|r_frame_rate=30000/1001|nb_read_packets=2\n"
        );
    }

    fn wave(opts: &Options) -> String {
        // 一个 8 kHz 单声道、16 位、恰好 1 秒的 PCM 文件。
        let mut data = b"RIFF".to_vec();
        data.extend(16036u32.to_le_bytes());
        data.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        data.extend(8000u32.to_le_bytes());
        data.extend(16000u32.to_le_bytes());
        data.extend(b"\x02\0\x10\0data");
        data.extend(16000u32.to_le_bytes());
        data.resize(16044, 0);
        let src = Box::new(Cursor::new(data));
        let mut out = Vec::new();
        inspect_source(opts, src, Some(16044), &mp4::Index::default(), &[])
            .unwrap()
            .write(opts, &mut out)
            .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn seeking_does_not_reset_probe_budget() {
        let mut source = ProbeSource {
            buffered: false,
            inner: Box::new(Cursor::new([0; 32])),
            remaining: 8,
        };
        source.read_exact(&mut [0; 8]).unwrap();
        source.rewind().unwrap();
        let err = source.read_exact(&mut [0; 1]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::OutOfMemory);
    }

    #[test]
    fn duration_only() {
        let opts = options("-v error -show_entries format=duration -of default=noprint_wrappers=1:nokey=1 audio.wav").unwrap();
        assert_eq!(wave(&opts), "1.000000\n");
    }

    #[test]
    fn json_types_and_filter() {
        let opts = options("-show_entries stream=codec_name,sample_rate,channels:format=size -select_streams a:0 -print_format json -i x.wav").unwrap();
        let data: Value = serde_json::from_str(&wave(&opts)).unwrap();
        assert_eq!(
            data,
            json!({"format":{"size":"16044"}, "streams":[{"codec_name":"pcm_s16le","sample_rate":"8000","channels":1}]})
        );
        let opts = options("-show_streams -select_streams v:0 -of json x.wav").unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&wave(&opts)).unwrap(),
            json!({"streams":[]})
        );
    }

    #[test]
    fn csv_preserves_native_field_order() {
        let opts =
            options("-show_entries stream=channels,sample_rate -of csv=p=0:s=x x.wav").unwrap();
        assert_eq!(wave(&opts), "8000x1\n");
        let opts = options("-show_entries format=filename -of csv=p=0 a,b.wav").unwrap();
        assert_eq!(wave(&opts), "\"a,b.wav\"\n");
    }

    #[test]
    fn bad_arguments_return_errors() {
        for args in [
            "",
            "-v",
            "-show_entries unknown=x x.wav",
            "-select_streams v:x x.wav",
            "-of bogus x.wav",
            "x.wav y.wav",
        ] {
            assert!(options(args).is_err(), "{args}");
        }
    }

    #[test]
    fn mp4_scan_checks_nested_sizes() {
        let mut bytes =
            Cursor::new(b"\0\0\0\x10ftypisom\0\0\0\0\0\0\0\x10moov\xff\xff\xff\xfftrak");
        assert!(mp4::Index::read(&mut bytes, 32).is_err());
        let tb = TimeBase::try_from_recip(30_000).unwrap();
        assert_eq!(frame_rate(30, tb, 30_030).as_deref(), Some("30000/1001"));
        assert_eq!(frame_rate(30, tb, 0), None);
    }
}

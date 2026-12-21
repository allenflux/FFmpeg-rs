//! 只接受有实现的参数。不能忽略未知选项，否则可能把用户要剪出的片段写成整部影片。
use crate::media::Result;
use rff_core::{Dictionary, MediaType};
use rff_format::Stream;
use std::{ffi::OsString, path::PathBuf};

#[derive(Clone, Copy, Default)]
pub(crate) struct RawInput {
    pub size: Option<(u32, u32)>,
    pub layout: Option<crate::convert::pixels::Format>,
    pub strides: Option<[usize; 4]>,
    pub pgmyuv: bool,
    pub fps: Option<(i32, i32)>,
    pub format: Option<rff_core::PixelFormat>,
    pub rate: Option<u32>,
    pub channels: Option<u16>,
}

#[derive(Clone)]
pub(crate) struct ExtraInput {
    pub path: PathBuf,
    pub access: crate::access::Input,
    pub start: f64,
    pub max_size: Option<usize>,
}

#[derive(Default)]
pub(crate) struct Job {
    pub input: PathBuf,
    pub access: crate::access::Input,
    pub second_access: crate::access::Input,
    pub input_max_size: Option<usize>,
    pub more_inputs: Vec<ExtraInput>,
    pub audio_mix: Option<String>,
    pub audio_graph: Option<String>,
    pub input_layouts: Vec<Option<String>>,
    pub input_period: Option<rff_core::Rational>,
    pub file_size: Option<u64>,
    pub xerror: bool,
    pub extra_input: Option<PathBuf>,
    pub output: PathBuf,
    pub input_fmt: Option<String>,
    pub exr_layer: Option<String>,
    pub raw: RawInput,
    pub output_fmt: Option<String>,
    pub bitexact: bool,
    pub page_duration: Option<i64>,
    pub output_ts_offset: Option<f64>,
    pub start_preroll: Option<f64>,
    pub serial_offset: Option<u32>,
    pub pixel_opts: bool,
    pub chroma_center: bool,
    pub lossless_prediction: Option<String>,
    pub lossless_slices: Option<usize>,
    pub video_threads: Option<usize>,
    pub dct_opts: bool,
    copy_ts: bool,
    pub hash: Option<String>,
    pub format_version: Option<u8>,
    pub no_auto_convert: bool,
    pub video: Option<String>,
    pub audio: Option<String>,
    pub audio_decoder: Option<rff_core::CodecId>,
    pub id3: crate::media::id3::Settings,
    pub vopts: Dictionary,
    pub aopts: Dictionary,
    pub metadata: Dictionary,
    pub video_filter: String,
    pub output_pixel_format: Option<String>,
    pub sws_flags: Option<String>,
    pub video_trim: Option<crate::video::vp9::Trim>,
    pub video_bsf: Option<String>,
    pub audio_bsf: Option<String>,
    pub generic_bsf: Option<String>,
    pub complex: Option<crate::filtergraph::Graph>,
    pub hwaccel: Option<String>,
    pub hw_device: Option<String>,
    pub rate: Option<u32>,
    pub channels: Option<u16>,
    pub max_frames: Option<u64>,
    pub audio_frames: Option<u64>,
    pub fps: Option<(i32, i32)>,
    pub start: f64,
    pub input_seek: bool,
    pub seek_flags: i32,
    pub noaccurate_seek: bool,
    // 显式输出侧 -ss 0 也要排除负 DTS 的预卷包，与未指定 -ss 不同。
    pub output_seek: bool,
    pub end: Option<f64>,
    pub overwrite: bool,
    pub faststart: bool,
    pub quiet: bool,
    pub maps: Vec<String>,
    no_video: bool,
    pub no_audio: bool,
    pub no_subtitles: bool,
    pub subtitle: Option<String>,
    pub scc: crate::media::scc::Options,
    pub text_sub: crate::media::subtitles::Options,
    pub shortest: bool,
    pub safe: Option<bool>,
    pub progress: Option<u8>,
    pub hls_time: Option<f64>,
    pub seg_duration: Option<f64>,
    pub map_metadata: Option<bool>,
    pub map_chapters: Option<bool>,
}

pub(crate) fn seconds(text: &str) -> Result<f64> {
    let mut result = 0.0;
    let (number, scale) = if let Some(v) = text.strip_suffix("ms") {
        (v, 0.001)
    } else if let Some(v) = text.strip_suffix("us") {
        (v, 0.000001)
    } else {
        (text.trim_end_matches('s'), 1.0)
    };
    for (i, part) in number.split(':').enumerate() {
        let n = part.parse::<f64>()?;
        if i >= 3 || !n.is_finite() || n < 0.0 || (i != 0 && n >= 60.0) {
            return Err(format!("时间参数无效 {text}").into());
        }
        result = result * 60.0 + n;
    }
    if result * scale > i32::MAX as f64 {
        return Err("时间过大".into());
    }
    Ok(result * scale)
}

pub(crate) fn frame_rate(s: &str) -> Result<(i32, i32)> {
    let rate = crate::eval::video_rate(s).map_err(|_| "无效的帧率")?;
    let (a, b) = (rate.num, rate.den);
    if a <= 0 || b <= 0 || (a as f64 / b as f64) > 240.0 || a > 1 << 28 {
        return Err("帧率必须大于 0 且不超过 240".into());
    }
    let gcd = crate::av_gcd(i64::from(a), i64::from(b)) as i32;
    Ok((a / gcd, b / gcd))
}

impl Job {
    // 序列的每一帧使用相同的访问限制和解码选项，不继承上次解码改写的输出状态。
    pub(crate) fn picture(&self, input: PathBuf) -> Self {
        Self {
            input,
            input_fmt: Some("image2".into()),
            access: self.access.clone(),
            output_pixel_format: self.output_pixel_format.clone(),
            raw: self.raw,
            exr_layer: self.exr_layer.clone(),
            video: self.video.clone(),
            video_filter: self.video_filter.clone(),
            input_max_size: self.input_max_size,
            ..Self::default()
        }
    }

    pub fn for_input(path: &std::path::Path) -> Self {
        Self {
            input: path.to_owned(),
            ..Default::default()
        }
    }
    pub fn second(&self, path: &std::path::Path) -> Self {
        Self {
            access: self.second_access.clone(),
            ..Self::for_input(path)
        }
    }
    pub fn parse(args: &[OsString]) -> Result<Vec<Self>> {
        let mut jobs = Vec::new();
        let mut last_output = false;
        let mut job = Job::default();
        let mut it = args.iter();
        let mut duration = None;
        let mut overwrite = false;
        let mut never_overwrite = false;
        let mut pending = crate::access::Input::default();
        let mut has_pending = false;
        let mut pending_ss: Option<f64> = None;
        let mut pending_layout = None;
        let mut pending_max_size: Option<usize> = None;
        let mut xerror = false;
        let mut max_alloc = None;
        while let Some(arg) = it.next() {
            let prev_output = last_output;
            last_output = false;
            let Some(key) = arg.to_str().filter(|v| v.starts_with('-') && *v != "-") else {
                if has_pending || pending_max_size.is_some() || pending_layout.is_some() {
                    return Err("输入限制必须放在相应的 -i 前".into());
                }
                if let Some(t) = pending_ss.take() {
                    job.input_seek = false;
                    job.output_seek = true;
                    job.aopts.set("input_seek", "0");
                    job.start = t;
                }
                job.output = arg.into();
                let next = Self {
                    input: job.input.clone(),
                    access: job.access.clone(),
                    second_access: job.second_access.clone(),
                    input_max_size: job.input_max_size,
                    more_inputs: job.more_inputs.clone(),
                    audio_mix: job.audio_mix.clone(),
                    audio_graph: job.audio_graph.clone(),
                    input_layouts: job.input_layouts.clone(),
                    extra_input: job.extra_input.clone(),
                    input_fmt: job.input_fmt.clone(),
                    audio_decoder: job.audio_decoder,
                    scc: job.scc.clone(),
                    text_sub: job.text_sub.for_next_output(),
                    video_trim: job.video_trim,
                    raw: job.raw,
                    safe: job.safe,
                    quiet: job.quiet,
                    no_auto_convert: job.no_auto_convert,
                    overwrite: job.overwrite,
                    input_seek: job.input_seek,
                    seek_flags: job.seek_flags,
                    noaccurate_seek: job.noaccurate_seek,
                    hwaccel: job.hwaccel.clone(),
                    hw_device: job.hw_device.clone(),
                    start: if job.input_seek { job.start } else { 0. },
                    ..Self::default()
                };
                job.validate(duration.take(), never_overwrite)?;
                if jobs.len() >= 16 {
                    return Err("单任务输出不能超过 16 个".into());
                }
                jobs.push(job);
                job = next;
                last_output = true;
                continue;
            };
            let mut next = || it.next().ok_or_else(|| format!("缺少 {key} 的值"));
            let mut value = || next()?.to_str().ok_or_else(|| format!("无效的 {key} 参数"));
            if key == "-i" {
                job.input_layouts.push(pending_layout.take());
            }
            match key {
                "-channel_layout" | "-ch_layout" => pending_layout = Some(value()?.into()),
                "-i" if job.input.as_os_str().is_empty() => {
                    // -bitexact 属于紧随其后的文件，输入端设置不应隐藏输出的软件标识。
                    job.scc.bitexact = job.bitexact;
                    job.bitexact = false;
                    job.input = next()?.into();
                    job.access = std::mem::take(&mut pending);
                    job.input_max_size = pending_max_size.take();
                    if let Some(t) = pending_ss.take() {
                        job.input_seek = true;
                        job.output_seek = false;
                        job.aopts.set("input_seek", "1");
                        job.start = t;
                    }
                    has_pending = false;
                }
                "-i" if job.extra_input.is_none() => {
                    job.bitexact = false;
                    let path: PathBuf = next()?.into();
                    let access = std::mem::take(&mut pending);
                    job.extra_input = Some(path.clone());
                    job.second_access = access.clone();
                    job.more_inputs.push(ExtraInput {
                        path,
                        access,
                        start: pending_ss.take().unwrap_or(0.0),
                        max_size: pending_max_size.take(),
                    });
                    has_pending = false;
                }
                "-i" if 1 + job.more_inputs.len() < 16 => {
                    job.bitexact = false;
                    let path: PathBuf = next()?.into();
                    let access = std::mem::take(&mut pending);
                    job.more_inputs.push(ExtraInput {
                        path,
                        access,
                        start: pending_ss.take().unwrap_or(0.0),
                        max_size: pending_max_size.take(),
                    });
                    has_pending = false;
                }
                "-max_size" => {
                    let n = value()?.parse::<usize>()?;
                    if !(1..=(1 << 22)).contains(&n) {
                        return Err("无效的 -max_size 参数".into());
                    }
                    pending_max_size = Some(n);
                }
                "-xerror" | "-noxerror" => xerror = key == "-xerror",
                "-fs" => {
                    let raw = value()?;
                    let bytes = raw
                        .parse::<i64>()
                        .ok()
                        .or_else(|| {
                            let n = crate::eval::literal(raw)?;
                            (n.fract() == 0. && n >= i64::MIN as f64 && n < -(i64::MIN as f64))
                                .then_some(n as i64)
                        })
                        .ok_or(crate::media::CliFailure(-22, "无效的 -fs 输出大小"))?;
                    job.file_size = Some(bytes.max(0) as u64);
                }
                "-max_alloc" => max_alloc = Some(value()?.parse::<usize>()?),
                _ if crate::access::Input::accepts(key) => {
                    has_pending = true;
                    pending.set(key, value()?)?;
                }
                // 视频通道保留显示矩阵，默认直接沿用输入时间基和每帧时间戳。
                "-noautorotate" if job.input.as_os_str().is_empty() => {}
                "-fps_mode" | "-fps_mode:v"
                    if job
                        .input
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("avi")) =>
                {
                    match value()? {
                        "passthrough" | "vfr" | "auto" => {}
                        "cfr" => job.vopts.set("fps_mode", "cfr"),
                        _ => return Err("不支持此 AVI 帧率同步模式".into()),
                    }
                }
                "-vsync" | "-fps_mode" | "-fps_mode:v"
                    if matches!(value()?, "0" | "passthrough") => {}
                "-enc_time_base:v" | "-enc_time_base" if matches!(value()?, "-1" | "demux") => {}
                "-tune" if value()? == "zerolatency" => job.vopts.set("tune", "zerolatency"),
                "-x264-params" => job.vopts.set("x264-params", value()?),
                "-i" => return Err("当前最多支持两个输入".into()),
                "-hide_banner" | "-nostdin" | "-nostats" | "-dn" => {}
                "-copyts" => job.copy_ts = true,
                "-bitexact" => job.bitexact = true,
                "-flags" | "-fflags" if matches!(value()?, "+bitexact" | "bitexact") => {
                    job.bitexact = true
                }
                // 裸图像编解码与纯流复制不做离散余弦变换，其他编解码路径仍需各自验证。
                "-idct" if value()? == "simple" => job.dct_opts = true,
                "-dct" if value()? == "fastint" => job.dct_opts = true,
                "-color_range" if matches!(value()?, "mpeg" | "tv" | "limited") => {
                    job.pixel_opts = true
                }
                "-strict" | "-vstrict"
                    if matches!(value()?, "-1" | "unofficial" | "-2" | "experimental") =>
                {
                    job.vopts.set("strict", "unofficial")
                }
                "-dither_type" => job.vopts.set("dither_type", value()?),
                "-discard:v" if job.input.as_os_str().is_empty() && value()? == "nokey" => {
                    job.vopts.set("discard", "nokey")
                }
                "-slices" | "-slices:v" => job.lossless_slices = Some(value()?.parse()?),
                "-pred" | "-pred:v" => job.lossless_prediction = Some(value()?.to_owned()),
                "-chroma_sample_location" if value()? == "center" => job.chroma_center = true,
                "-hash" => job.hash = Some(value()?.into()),
                "-format_version" => {
                    let v = value()?.parse::<u8>()?;
                    if !matches!(v, 1 | 2) {
                        return Err("校验输出版本必须为 1 或 2".into());
                    }
                    job.format_version = Some(v);
                }
                "-auto_conversion_filters" => job.no_auto_convert = false,
                "-noauto_conversion_filters" => job.no_auto_convert = true,
                // 和 libavutil 共享可选的像素转换分派，禁用后走标量路径。
                "-cpuflags" => crate::number::av_force_cpu_flags(match value()? {
                    "all" => -1,
                    "0" => 0,
                    _ => return Err("不支持的 CPU 标志".into()),
                }),
                "-thread_type" if matches!(value()?, "frame+slice" | "slice+frame" | "slice") => {}
                "-sn" => job.no_subtitles = true,
                "-subfps" | "-sub_charenc" | "-itsoffset" if job.input.as_os_str().is_empty() => {
                    job.text_sub.set(key, value()?)?
                }
                "-precision" if !job.input.as_os_str().is_empty() => {
                    job.text_sub.set(key, value()?)?
                }
                "-data_field"
                | "-data_channel"
                | "-real_time"
                | "-real_time_latency_msec"
                | "-bsf:s"
                    if job.input.as_os_str().is_empty() =>
                {
                    job.scc.set(key, value()?)?
                }
                "-c:s" | "-scodec" | "-codec:s" => job.subtitle = Some(value()?.into()),
                "-safe" => {
                    job.safe = Some(match value()? {
                        "0" => false,
                        "1" => true,
                        _ => return Err("-safe 只接受 0 或 1".into()),
                    })
                }
                "-shortest" => job.shortest = true,
                "-progress" => {
                    job.progress = Some(match value()? {
                        "pipe:1" | "-" => 1,
                        "pipe:2" => 2,
                        _ => return Err("进度信息仅支持 pipe:1 或 pipe:2".into()),
                    })
                }
                "-hls_time" | "-seg_duration" => {
                    let d = seconds(value()?)?;
                    if !(0.5..=86400.).contains(&d) {
                        return Err("无效的分片时间".into());
                    }
                    if key == "-seg_duration" {
                        job.seg_duration = Some(d)
                    } else {
                        job.hls_time = Some(d)
                    }
                }
                "-map_metadata" | "-map_chapters" => {
                    let enabled = match value()? {
                        "0" => true,
                        "-1" => false,
                        _ => return Err("仅支持从输入 0 复制元数据或用 -1 禁用".into()),
                    };
                    if key == "-map_metadata" {
                        job.map_metadata = Some(enabled)
                    } else {
                        job.map_chapters = Some(enabled)
                    }
                }
                "-y" => {
                    overwrite = true;
                    job.overwrite = true;
                    for done in &mut jobs {
                        done.overwrite = true;
                    }
                    last_output = prev_output;
                }
                "-n" => {
                    never_overwrite = true;
                    last_output = prev_output;
                }
                "-v" | "-loglevel" => {
                    let level = value()?;
                    job.text_sub.suppress_errors = matches!(level, "quiet" | "panic" | "fatal");
                    job.quiet = matches!(level, "quiet" | "error" | "fatal" | "panic" | "warning")
                }
                "-layer" if job.input.as_os_str().is_empty() => {
                    job.exr_layer = Some(value()?.into())
                }
                "-f" if job.input.as_os_str().is_empty() => job.input_fmt = Some(value()?.into()),
                "-f" => job.output_fmt = Some(value()?.into()),
                "-seek_flags" if job.input.as_os_str().is_empty() => {
                    job.seek_flags = crate::avformat::audio_seek::parse(value()?, job.seek_flags)?;
                }
                "-noaccurate_seek" | "-accurate_seek" if job.input.as_os_str().is_empty() => {
                    job.noaccurate_seek = key == "-noaccurate_seek";
                }
                "-ss" => {
                    pending_ss = Some(seconds(value()?)?);
                }
                "-t" => duration = Some(seconds(value()?)?),
                "-to" => job.end = Some(seconds(value()?)?),
                "-map" => job.maps.push(value()?.into()),
                "-vn" => job.no_video = true,
                "-an" => job.no_audio = true,
                "-c" | "-codec" => {
                    let codec = value()?;
                    if job.input.as_os_str().is_empty()
                        && let Some(id) = mpeg_decoder(codec)
                    {
                        job.audio_decoder = Some(id);
                    } else if matches!(
                        codec,
                        "rawvideo"
                            | "yuv4"
                            | "y41p"
                            | "v210"
                            | "r210"
                            | "utvideo"
                            | "ffvhuff"
                            | "huffyuv"
                    ) || (job.input_fmt.as_deref() == Some("rawvideo")
                        && codec != "copy"
                        && !codec.starts_with("pcm_"))
                    {
                        // 裸视频输入只有一条视频轨。和原版一样，按最后一个匹配的 -c 或 -c:v 选编码器。

                        job.video = Some(codec.into());
                    } else if !matches!(codec, "copy" | "flac") && !codec.starts_with("pcm_") {
                        return Err("请用 -c:v 或 -c:a 指定编码器".into());
                    } else {
                        job.video = Some(codec.into());
                        job.subtitle = Some(codec.into());
                        job.audio = Some(codec.into());
                    }
                }
                "-c:v" | "-vcodec" | "-codec:v" | "-c:v:0" => {
                    let codec = value()?;
                    if job.input.as_os_str().is_empty() && codec == "pgmyuv" {
                        job.raw.pgmyuv = true;
                    } else {
                        job.video = Some(codec.into());
                    }
                }
                "-c:a" | "-acodec" | "-codec:a" | "-c:a:0" => {
                    let codec = value()?;
                    if job.input.as_os_str().is_empty()
                        && let Some(id) = mpeg_decoder(codec)
                    {
                        job.audio_decoder = Some(id);
                    } else {
                        job.audio = Some(codec.into());
                    }
                }
                "-b:v" | "-b:a" | "-ab" => {
                    let opts = if key == "-b:v" {
                        &mut job.vopts
                    } else {
                        &mut job.aopts
                    };
                    opts.set("b", value()?);
                    if opts
                        .get_bitrate("b")
                        .is_none_or(|n| n <= 0 || n > i32::MAX as i64)
                    {
                        return Err("码率无效".into());
                    }
                }
                "-profile:v" => job.vopts.set("profile", value()?),
                "-crf" | "-qp" | "-g" | "-cq" | "-preset" => job.vopts.set(&key[1..], value()?),
                "-r" | "-r:v" | "-framerate" if job.input.as_os_str().is_empty() => {
                    job.raw.fps = Some(frame_rate(value()?)?);
                }
                "-r" | "-r:v" => job.fps = Some(frame_rate(value()?)?),
                "-hwaccel" => job.hwaccel = Some(value()?.into()),
                "-hwaccel_device" | "-gpu" => job.hw_device = Some(value()?.into()),
                "-filter_complex"
                | "-lavfi"
                | "-filter_complex_script"
                | "-/filter_complex"
                | "-/lavfi" => {
                    if !job.video_filter.is_empty() {
                        return Err("不能重复指定滤镜图或与 -vf 同用".into());
                    }
                    let spec = if matches!(
                        key,
                        "-filter_complex_script" | "-/filter_complex" | "-/lavfi"
                    ) {
                        filter_script(PathBuf::from(next()?))?
                    } else {
                        value()?.to_owned()
                    };
                    if job.raw.pgmyuv && crate::media::pixels::views::accepts(&spec) {
                        // 双输入各自的 -c:v pgmyuv 属于输入解码器，不能误当作输出编码器。
                        if job.extra_input.is_some() && job.video.as_deref() == Some("pgmyuv") {
                            job.video = None;
                        }
                        job.video_filter = spec;
                        continue;
                    }
                    if let Some(chain) = crate::media::afgraph::single_output(&spec)? {
                        job.aopts.set("af", &chain);
                        continue;
                    }
                    if crate::media::afgraph::accepts(&spec) {
                        if job.audio_graph.is_some() {
                            return Err("不能重复指定音频滤镜图".into());
                        }
                        job.audio_graph = Some(spec);
                        continue;
                    }
                    if job.input.as_os_str().is_empty() && crate::media::pixels::signal(&spec) {
                        job.input = spec.into();
                        job.input_fmt = Some("lavfi".into());
                        continue;
                    }
                    if let Some(amix) = parse_amix_complex(&spec)? {
                        if job.audio_mix.is_some() {
                            return Err("不能重复指定滤镜图或与 -vf 同用".into());
                        }
                        job.audio_mix = Some(amix);
                        continue;
                    }
                    let spec = if job.extra_input.is_some()
                        && matches!(
                            spec.split(['=', ',', '[']).next(),
                            Some("overlay" | "hstack" | "vstack" | "xstack")
                        ) {
                        format!("[0:v][1:v]{spec}")
                    } else {
                        spec
                    };
                    let mut graph = crate::filtergraph::Graph::parse(&spec, "0:v")?;
                    if let Some(fps) = graph.take_frame_rate()? {
                        job.fps = Some(frame_rate(&fps)?);
                    }
                    job.video_filter = spec;
                    job.complex = Some(graph);
                }
                "-vf" | "-filter:v" | "-/vf" | "-/filter" | "-/filter:v" => {
                    if job.complex.is_some() {
                        return Err("-vf 与 -filter_complex 不能同时使用".into());
                    }
                    let script;
                    let filters = if key.starts_with("-/") {
                        script = filter_script(PathBuf::from(next()?))?;
                        script.trim()
                    } else {
                        value()?
                    };
                    if job.input_fmt.as_deref() == Some("lavfi")
                        && matches!(
                            job.input.to_string_lossy().split(['=', ',']).next(),
                            Some("testsrc2" | "nullsrc")
                        )
                    {
                        // 合成源可以先选帧再绘制，保留 fps 的起点、舍入和尾帧选项。
                        job.video_filter = filters.to_owned();
                        continue;
                    }
                    let mut chain = Vec::new();
                    for token in crate::filtergraph::split(filters)? {
                        if let Some(f) = token.trim().strip_prefix("fps=") {
                            job.fps = Some(frame_rate(f.strip_prefix("fps=").unwrap_or(f))?);
                        } else {
                            chain.push(token);
                        }
                    }
                    if chain.len() > 64 {
                        return Err("滤镜链过长".into());
                    }
                    job.video_filter = chain.join(",");
                }
                "-s" | "-s:v" | "-video_size" if job.input.as_os_str().is_empty() => {
                    let (w, h) = crate::avformat::video_size(value()?)
                        .ok_or(crate::media::CliFailure(-22, "无效的裸视频尺寸"))?;
                    job.raw.size = Some((w as u32, h as u32));
                }
                "-stride" if job.input.as_os_str().is_empty() => {
                    let mut lines = [0; 4];
                    for (i, part) in value()?.split(',').enumerate() {
                        let stride = part.parse::<i32>()?;
                        if i >= 4 || stride <= 0 {
                            return Err("裸图像行跨度必须是各平面的正整数".into());
                        }
                        lines[i] = stride as usize;
                    }
                    job.raw.strides = Some(lines);
                }
                "-pix_fmt" | "-pixel_format" if job.input.as_os_str().is_empty() => {
                    let name = value()?;
                    job.raw.format = rff_core::PixelFormat::from_name(name);
                    job.raw.layout = crate::convert::pixels::Format::parse(name).ok();
                    if job.raw.format.is_none() && job.raw.layout.is_none() {
                        return Err(crate::media::CliFailure(-22, "不支持的裸视频像素格式").into());
                    }
                }
                "-bsf:v" if job.input.as_os_str().is_empty() => {
                    job.video_trim = Some(crate::video::vp9::Trim::parse(value()?)?);
                }
                "-bsf:v" => job.video_bsf = Some(value()?.to_owned()),
                "-bsf:a" => job.audio_bsf = Some(value()?.to_owned()),
                "-bsf" => job.generic_bsf = Some(value()?.to_owned()),
                "-sws_flags" => {
                    let flags = value()?;
                    if flags.starts_with('+')
                        && let Some(old) = &mut job.sws_flags
                    {
                        old.push_str(flags);
                    } else {
                        job.sws_flags = Some(flags.to_owned());
                    }
                }
                "-s" | "-s:v" if job.complex.is_none() => {
                    job.video_filter = format!("scale={}", value()?.replace('x', ":"))
                }
                "-pix_fmt" | "-pix_fmt:v" => {
                    let fmt = match value()? {
                        "yuv422p10" => "yuv422p10le",
                        "rgb32" if cfg!(target_endian = "little") => "bgra",
                        name => name,
                    };
                    if !matches!(
                        fmt,
                        "yuv420p"
                            | "yuv422p"
                            | "yuv440p"
                            | "yuv444p"
                            | "yuv420p10le"
                            | "yuv422p10le"
                            | "yuv440p10le"
                            | "yuv444p10le"
                            | "yuv420p12le"
                            | "yuv422p12le"
                            | "yuv440p12le"
                            | "yuv444p12le"
                    ) {
                        crate::convert::pixels::Format::parse(fmt)
                            .map_err(|_| crate::media::CliFailure(-22, "无效的输出像素格式"))?;
                        job.pixel_opts = true;
                    }
                    job.output_pixel_format = Some(fmt.to_owned());
                }
                "-compression" | "-qscale" => job.vopts.set(&key[1..], value()?),
                "-frames" | "-frames:v" | "-vframes" => job.max_frames = Some(value()?.parse()?),
                "-frames:a" | "-aframes" => job.audio_frames = Some(value()?.parse()?),
                "-ar" | "-sample_rate" if job.input.as_os_str().is_empty() => {
                    job.raw.rate = Some(value()?.parse()?)
                }
                "-ac" | "-channels" if job.input.as_os_str().is_empty() => {
                    job.raw.channels = Some(value()?.parse()?)
                }
                "-ar" => job.rate = Some(value()?.parse()?),
                "-ac" => job.channels = Some(value()?.parse()?),
                "-guess_layout_max" | "-guess_layout_max:a" => {
                    let v = value()?;
                    v.parse::<i32>()
                        .ok()
                        .filter(|n| *n >= 0)
                        .ok_or("无效的最大推断声道数")?;
                    job.aopts.set("guess_layout_max", v)
                }
                "-af" | "-filter:a" => {
                    let spec = value()?;
                    if let Some(chain) = crate::media::afgraph::single_output(spec)? {
                        job.aopts.set("af", &chain);
                    } else if crate::media::afgraph::accepts(spec)
                        && spec.starts_with("channelmap=")
                    {
                        job.audio_graph = Some(spec.into());
                    } else {
                        job.aopts.set("af", spec);
                    }
                }
                "-start_preroll" => {
                    let t = value()?;
                    job.start_preroll = if t == "-1us" { None } else { Some(seconds(t)?) };
                }
                "-output_ts_offset" => {
                    let text = value()?;
                    job.output_ts_offset = Some(match text.strip_prefix('-') {
                        Some(magnitude) => -seconds(magnitude)?,
                        None => seconds(text)?,
                    });
                }
                "-page_duration" => {
                    job.page_duration = Some(
                        value()?
                            .parse::<i64>()
                            .ok()
                            .filter(|n| *n >= 0)
                            .ok_or("分页时长不能为负数")?,
                    )
                }
                "-serial_offset" => {
                    let value = value()?.parse::<i32>()?;
                    job.serial_offset = match value {
                        -1 => None,
                        _ => Some(u32::try_from(value)?),
                    };
                }
                "-movflags" if matches!(value()?, "+faststart" | "faststart") => {
                    job.faststart = true
                }
                "-metadata" => {
                    let (k, v) = value()?.split_once('=').ok_or("元数据必须写成 key=value")?;
                    if job.metadata.get(k).is_none() {
                        job.id3.order.push(k.to_owned());
                    }
                    job.metadata.set(k, v);
                }
                "-keep_metadata" => job.id3.keep("", value()?)?,
                key if key.starts_with("-keep_metadata:") => job.id3.keep(&key[15..], value()?)?,
                "-id3v2_version" => {
                    job.id3.version = Some(match value()? {
                        "0" => 0,
                        "3" => 3,
                        "4" => 4,
                        _ => return Err("ID3v2 版本仅支持 0、3、4".into()),
                    });
                }
                "-metadata_header_padding" => {
                    job.id3.padding = Some(value()?.parse::<i32>()?.max(10) as usize);
                }
                "-write_xing" if matches!(value()?, "0" | "false") => job.id3.no_xing = true,
                "-compression_level" | "-compression_level:a" => {
                    let level = value()?.parse::<u8>()?;
                    if level > 8 {
                        return Err("FLAC 压缩级别仅支持 0 到 8".into());
                    }
                    job.aopts.set("compression_level", level.to_string());
                }
                // 编解码按流同步驱动，显式线程数也不能突破管理员设置的上限。
                "-threads"
                | "-threads:v"
                | "-threads:a"
                | "-filter_threads"
                | "-filter_complex_threads"
                | "-cpucount" => {
                    let n: u32 = value()?.parse()?;
                    if matches!(key, "-threads" | "-threads:v") && !job.input.as_os_str().is_empty()
                    {
                        // 部分无损编码器依据请求的线程数划分码流；实际执行仍受全局 CPU 上限约束。
                        job.video_threads = Some(n as usize);
                    }
                    if n > 0 {
                        crate::limits::av_cpu_force_count(n.min(i32::MAX as u32) as i32);
                    }
                }
                _ => return Err(format!("暂不支持该选项或取值 {key}").into()),
            }
        }
        if !last_output {
            return Err("请在输出选项后提供目标路径".into());
        }
        if overwrite && never_overwrite {
            return Err("-y 和 -n 不能同时指定".into());
        }
        for done in &mut jobs {
            if overwrite {
                done.overwrite = true;
            }
        }
        if jobs.len() > 1
            && jobs.iter().any(|j| {
                std::iter::once(&j.input)
                    .chain(j.extra_input.iter())
                    .any(|p| !p.is_file())
            })
        {
            return Err("多输出当前要求可重复读取的本地文件".into());
        }
        for job in &mut jobs {
            job.xerror = xerror;
            job.access.alloc = max_alloc;
            job.second_access.alloc = max_alloc;
            for extra in &mut job.more_inputs {
                extra.access.alloc = max_alloc;
            }
        }
        Ok(jobs)
    }
    fn validate(&mut self, duration: Option<f64>, never_overwrite: bool) -> Result<()> {
        let job = self;
        if job.audio_graph.is_none()
            && (job.input_layouts.iter().any(Option::is_some)
                || (job.more_inputs.len() > 1 && job.audio_mix.is_none()))
        {
            return Err("该输入布局或输入数量需要音频滤镜图".into());
        }
        if (job.raw.rate.is_some() || job.raw.channels.is_some())
            && !matches!(
                job.input_fmt.as_deref(),
                Some("s16le" | "s24le" | "s32le" | "f32le" | "f64le" | "u8")
            )
        {
            return Err("输入采样率或声道参数需要指定裸 PCM 格式".into());
        }
        if (job.vopts.get("strict").is_some() || job.vopts.get("dither_type").is_some())
            && job.video.as_deref() != Some("cljr")
        {
            return Err("该编码器尚未实现这些标准兼容性或抖动选项".into());
        }
        if (job.lossless_prediction.is_some()
            && !matches!(
                job.video.as_deref(),
                Some("utvideo" | "huffyuv" | "ffvhuff" | "magicyuv")
            ))
            || (job.lossless_slices.is_some()
                && !matches!(job.video.as_deref(), Some("utvideo" | "magicyuv")))
        {
            return Err("当前编码器不支持此预测或分片选项".into());
        }
        if (job.raw.size.is_some()
            || job.raw.format.is_some()
            || job.raw.layout.is_some()
            || job.raw.strides.is_some())
            && job.input_fmt.as_deref() != Some("rawvideo")
            && !(job.raw.size.is_none()
                && job.raw.strides.is_none()
                && crate::media::sequence::reading(job))
        {
            return Err("裸视频参数需要在输入侧指定 -f rawvideo".into());
        }
        if job.input.as_os_str().is_empty() || job.output.as_os_str().is_empty() {
            return Err("用法：ffmpeg [-ss 时间] -i 输入文件 [选项] 输出文件".into());
        }
        if (job.vopts.get("x264-params").is_some() || job.vopts.get("tune").is_some())
            && !matches!(
                job.video.as_deref(),
                None | Some("libx264" | "h264" | "avc")
            )
        {
            return Err("该输出编码器不支持所请求的 H.264 参数".into());
        }
        if job.copy_ts
            && !(job.start == 0.
                && job.audio.as_deref() == Some("copy")
                && job.output_fmt.as_deref() == Some("ogg"))
            && !(job.start == 0.
                && job.audio.as_deref() == Some("copy")
                && job
                    .audio_bsf
                    .as_deref()
                    .is_some_and(crate::media::trim::handles))
            && job.input_fmt.as_deref() != Some("lavfi")
            && !(job.subtitle.as_deref() == Some("copy")
                && (job.input_fmt.as_deref() == Some("sup")
                    || job.input_fmt.is_none()
                        && job
                            .input
                            .extension()
                            .is_some_and(|s| s.eq_ignore_ascii_case("sup"))))
        {
            return Err("-copyts 当前只支持合成输入或未定位的音频位流裁剪".into());
        }
        if never_overwrite && job.overwrite {
            return Err("-y 与 -n 不能同时出现".into());
        }
        if let Some(d) = duration {
            job.end = Some(job.start + d);
        }
        if job.end.is_some_and(|end| end <= job.start) {
            return Err("结束时间必须大于开始时间".into());
        }
        if job.rate.is_some_and(|n| !(1..=384000).contains(&n))
            || job.channels.is_some_and(|n| !(1..=8).contains(&n))
        {
            return Err("采样率或声道数超出支持范围".into());
        }
        Ok(())
    }

    pub fn selected(&self, streams: &[Stream], audio_only: bool) -> Result<Vec<usize>> {
        let mut chosen = vec![];
        let indexes = |media| {
            streams
                .iter()
                .enumerate()
                .filter(move |(_, s)| s.media_type == media)
                .map(|(i, _)| i)
        };
        let mut maps = self.maps.clone();
        let mut graph_source = None;
        if let Some(graph) = &self.complex {
            if self.no_video || audio_only {
                return Err("视频滤镜图缺少输出视频流".into());
            }
            let index = match graph.input.as_str() {
                "0:v" => indexes(MediaType::Video).next(),
                input if input.starts_with("0:v:") => {
                    indexes(MediaType::Video).nth(input[4..].parse()?)
                }
                input => input
                    .strip_prefix("0:")
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|&i| {
                        streams
                            .get(i)
                            .is_some_and(|s| s.media_type == MediaType::Video)
                    }),
            }
            .ok_or("没有找到滤镜输入视频流")?;
            graph_source = Some(index);
            if let Some(label) = &graph.output {
                let target = format!("[{label}]");
                let mut mapped = false;
                for entry in &mut maps {
                    if entry == &target {
                        *entry = format!("0:{index}");
                        mapped = true;
                    }
                }
                if !mapped {
                    return Err(format!("滤镜输出 {target} 必须用 -map 连接").into());
                }
            } else {
                chosen.push(index);
            }
        }
        if maps.is_empty() {
            if graph_source.is_none()
                && !audio_only
                && let Some(i) = indexes(MediaType::Video).max_by_key(|&i| {
                    (
                        u64::from(streams[i].width) * u64::from(streams[i].height),
                        std::cmp::Reverse(i),
                    )
                })
            {
                chosen.push(i);
            }
            if let Some(i) = indexes(MediaType::Audio)
                .max_by_key(|&i| (streams[i].channels, std::cmp::Reverse(i)))
            {
                chosen.push(i);
            }
        }
        for spec in &maps {
            let before = chosen.len();
            let map = spec.trim_end_matches('?');
            match map {
                "0" => chosen.extend(0..streams.len()),
                "0:v" | "0:V" => chosen.extend(indexes(MediaType::Video)),
                "0:s" => chosen.extend(indexes(MediaType::Subtitle)),
                "0:a" => chosen.extend(indexes(MediaType::Audio)),
                _ => {
                    let parts = map.strip_prefix("0:").ok_or("仅支持输入文件 0")?;
                    let index = match parts.split_once(':') {
                        Some(("v" | "V", i)) => indexes(MediaType::Video).nth(i.parse()?),
                        Some(("s", i)) => indexes(MediaType::Subtitle).nth(i.parse()?),
                        Some(("a", i)) => indexes(MediaType::Audio).nth(i.parse()?),
                        None => Some(parts.parse::<usize>()?).filter(|&i| i < streams.len()),
                        _ => return Err(format!("不支持的流选择 {spec}").into()),
                    };
                    chosen.extend(index);
                }
            }
            if chosen.len() == before && !spec.ends_with('?') {
                return Err(format!("找不到流 {spec}").into());
            }
        }
        chosen.retain(|&i| match streams[i].media_type {
            MediaType::Video => !self.no_video,
            MediaType::Audio => !self.no_audio,
            MediaType::Subtitle => !self.no_subtitles,
            _ => false,
        });
        if graph_source.is_some()
            && chosen
                .iter()
                .filter(|&&i| streams[i].media_type == MediaType::Video)
                .count()
                != 1
        {
            return Err("当前只支持一个滤镜视频输出".into());
        }
        if chosen.is_empty() {
            return Err("没有选中可输出的音视频流".into());
        }
        Ok(chosen)
    }
}

// 文件形式的简单和复杂滤镜图共用读取上限，超长图必须明确失败，不能截断执行。
fn filter_script(path: PathBuf) -> Result<String> {
    use std::io::Read;
    if !path.is_file() {
        return Err("滤镜脚本必须是普通文件".into());
    }
    let mut spec = String::new();
    std::fs::File::open(path)?
        .take(65537)
        .read_to_string(&mut spec)?;
    if spec.len() > 65536 {
        return Err("滤镜脚本超过 64 KiB".into());
    }
    Ok(spec)
}

fn parse_amix_complex(spec: &str) -> Result<Option<String>> {
    let mut rest = spec.trim();
    while let Some(after) = rest.strip_prefix('[') {
        let Some((_, tail)) = after.split_once(']') else {
            return Ok(None);
        };
        rest = tail.trim_start();
    }
    let core = rest.split_once('[').map_or(rest, |(head, _)| head).trim();
    if core == "amix" || core.starts_with("amix=") {
        let _ = crate::filtergraph::AudioMixGraph::parse_inputs(core)?;
        return Ok(Some(core.to_owned()));
    }
    Ok(None)
}

// -i 之前选择解码器，不能把它当作下一个输出文件的编码器。当前 MPEG 音频解码用浮点实现。
fn mpeg_decoder(name: &str) -> Option<rff_core::CodecId> {
    use rff_core::CodecId;
    match name {
        "mp1float" => Some(CodecId::Mp1),
        "mp2float" => Some(CodecId::Mp2),
        "mp3float" => Some(CodecId::Mp3),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decoder_is_scoped_to_input() {
        let args = [
            "-c:a",
            "mp3float",
            "-i",
            "Cargo.toml",
            "-c",
            "flac",
            "a.flac",
            "b.wav",
        ]
        .map(OsString::from);
        let jobs = Job::parse(&args).unwrap();
        assert!(
            jobs.iter()
                .all(|job| job.audio_decoder == Some(rff_core::CodecId::Mp3))
        );
        assert_eq!(jobs[0].audio.as_deref(), Some("flac"));
        assert!(jobs[1].audio.is_none());
    }

    #[test]
    fn time_units() {
        assert_eq!(seconds("01:02:03.25").unwrap(), 3723.25);
        assert_eq!(seconds("250ms").unwrap(), 0.25);
        for t in ["NaN", "-1", "inf", "00:60", "", "1:2:3:4"] {
            assert!(seconds(t).is_err());
        }
    }

    #[test]
    fn global_overwrite_and_bsf_and_dct_options() {
        let os = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        let jobs = Job::parse(&os(&[
            "-i",
            "in.bit",
            "-c",
            "copy",
            "-idct",
            "simple",
            "-dct",
            "fastint",
            "-bsf:a",
            "aac_adtstoasc",
            "-bsf",
            "hevc_mp4toannexb",
            "out.mov",
            "-y",
        ]))
        .unwrap();
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].overwrite);
        assert!(jobs[0].dct_opts);
        assert!(!jobs[0].pixel_opts);
        assert_eq!(jobs[0].audio_bsf.as_deref(), Some("aac_adtstoasc"));
        assert_eq!(jobs[0].generic_bsf.as_deref(), Some("hevc_mp4toannexb"));

        // -y 与 -n 即使一个位于输出路径之后也不能同时出现。
        assert!(Job::parse(&os(&["-y", "-i", "in.mp4", "out.mp4", "-n"])).is_err());
    }

    #[test]
    fn amix_multi_input_per_input_seek_and_max_size() {
        let os = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        let jobs = Job::parse(&os(&[
            "-auto_conversion_filters",
            "-filter_complex",
            "amix=inputs=3:dropout_transition=0.5",
            "-max_size",
            "4096",
            "-i",
            "a.wav",
            "-ss",
            "2",
            "-max_size",
            "4096",
            "-i",
            "b.wav",
            "-ss",
            "4",
            "-max_size",
            "4096",
            "-i",
            "c.wav",
            "-f",
            "f32le",
            "-",
        ]))
        .unwrap();
        assert_eq!(jobs.len(), 1);
        let job = &jobs[0];
        assert_eq!(
            job.audio_mix.as_deref(),
            Some("amix=inputs=3:dropout_transition=0.5")
        );
        assert_eq!(job.input_max_size, Some(4096));
        assert_eq!(job.start, 0.0);
        assert!(!job.output_seek);
        assert_eq!(job.more_inputs.len(), 2);
        assert_eq!(job.more_inputs[0].start, 2.0);
        assert_eq!(job.more_inputs[0].max_size, Some(4096));
        assert_eq!(job.more_inputs[1].start, 4.0);
        assert_eq!(job.more_inputs[1].max_size, Some(4096));
    }
}

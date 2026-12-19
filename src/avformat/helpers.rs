//! 原版示例依赖的时间格式化、帧率推断和诊断函数。
use super::*;

#[unsafe(no_mangle)]
unsafe extern "C" fn av_ts_make_time_string2(buf: *mut c_char, ts: i64, tb: Ratio) -> *mut c_char {
    if buf.is_null() {
        return buf;
    }
    let time = if ts == NOPTS {
        "NOPTS".to_owned()
    } else {
        let v = f64::from(tb.num) / f64::from(tb.den) * ts as f64;
        let scale = v.abs().log10().floor();
        let prec = if scale.is_finite() && scale < 0. {
            (5. - scale) as usize
        } else {
            6
        };
        let text = format!("{v:.prec$}").to_ascii_lowercase();
        text[..text.len().min(31)]
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    };
    // SAFETY: 公开头文件约定 buf 至少有 AV_TS_MAX_STRING_SIZE 即 32 字节。
    unsafe {
        ptr::copy_nonoverlapping(time.as_ptr().cast(), buf, time.len());
        *buf.add(time.len()) = 0;
    }
    buf
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_guess_frame_rate(
    _ctx: *mut Context,
    st: *mut AvStream,
    _frame: *mut c_void,
) -> Ratio {
    let zero = Ratio { num: 0, den: 1 };
    // SAFETY: 调用期间 st 指向存活的公开流对象。
    let Some(s) = (unsafe { st.as_ref() }) else {
        return zero;
    };
    let a = s.avg_frame_rate;
    let r = s.r_frame_rate;
    if a.num > 0
        && a.den > 0
        && (r.num <= 0
            || r.den <= 0
            || (i64::from(a.num) < 70 * i64::from(a.den)
                && i64::from(r.num) > 210 * i64::from(r.den)))
    {
        a
    } else if r.num > 0 && r.den > 0 {
        r
    } else {
        zero
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_guess_sample_aspect_ratio(
    _ctx: *mut Context,
    st: *mut AvStream,
    frame: *const decoder::AvFrame,
) -> Ratio {
    let normalized = |q: Ratio| {
        let mut out = ZERO;
        // SAFETY: 两个可写字段独立，原分子分母按值传递。
        unsafe {
            crate::utility::av_reduce(
                &mut out.num,
                &mut out.den,
                q.num.into(),
                q.den.into(),
                i32::MAX.into(),
            );
        }
        if out.num > 0 && out.den > 0 {
            out
        } else {
            ZERO
        }
    };
    // SAFETY: st、codecpar 和帧在调用期间可读。
    unsafe {
        let stream = st.as_ref();
        if let Some(q) = stream.map(|s| normalized(s.sample_aspect_ratio))
            && q.num > 0
        {
            return q;
        }
        // 已解码帧显式声明比例未知时保持未知，仅在没有帧时退回编码参数。
        frame
            .as_ref()
            .map(|f| f.sample_aspect_ratio)
            .or_else(|| {
                stream
                    .and_then(|s| s.codecpar.as_ref())
                    .map(|p| p.sample_aspect_ratio)
            })
            .map_or(ZERO, normalized)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_dump_format(
    ctx: *mut Context,
    index: i32,
    url: *const c_char,
    output: i32,
) {
    // SAFETY: 传入的上下文和各流按 libavformat 契约存活到调用结束。
    unsafe {
        let Some(c) = ctx.as_ref() else { return };
        let path = if url.is_null() {
            c""
        } else {
            CStr::from_ptr(url)
        };
        let mut report = if output != 0 {
            format!("Output #{index}, to '{path:?}':\n")
        } else {
            let fmt = c
                .iformat
                .as_ref()
                .filter(|v| !v.name.is_null())
                .map_or(c"?", |v| CStr::from_ptr(v.name));
            format!(
                "Input #{index}, {}, from '{}':\n",
                fmt.to_string_lossy(),
                path.to_string_lossy()
            )
        };
        if c.duration != NOPTS && c.duration >= 0 {
            let sec = c.duration / 1_000_000;
            report.push_str(&format!(
                "  Duration: {:02}:{:02}:{:02}.{:02}, bitrate: {} kb/s\n",
                sec / 3600,
                (sec / 60) % 60,
                sec % 60,
                c.duration / 10000 % 100,
                c.bit_rate / 1000
            ));
        }
        if !c.streams.is_null() {
            for i in 0..c.nb_streams.min(4096) as usize {
                let Some(s) = (*c.streams.add(i)).as_ref() else {
                    continue;
                };
                let Some(p) = s.codecpar.as_ref() else {
                    continue;
                };
                let name = CStr::from_ptr(avcodec_get_name(p.codec_id)).to_string_lossy();
                let desc = match p.codec_type {
                    0 => format!("Video: {name}, {}x{}", p.width, p.height),
                    1 => format!(
                        "Audio: {name}, {} Hz, {} channels",
                        p.sample_rate, p.ch_layout.nb_channels
                    ),
                    _ => format!("Codec: {name}"),
                };
                report.push_str(&format!("  Stream #{index}:{i}: {desc}\n"));
            }
        }
        if let Ok(text) = CString::new(report) {
            crate::utility::log::av_log(null_mut(), 32, c"%s".as_ptr(), text.as_ptr());
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_parse_video_size(
    width: *mut i32,
    height: *mut i32,
    text: *const c_char,
) -> i32 {
    if text.is_null() || width.is_null() || height.is_null() {
        return EINVAL;
    }
    // SAFETY: 名称以零结尾且在调用期间只读。
    let Ok(s) = unsafe { CStr::from_ptr(text) }.to_str() else {
        return EINVAL;
    };
    let Some((w, h)) = video_size(s) else {
        return EINVAL;
    };
    // SAFETY: 两个输出槽位已检查非空，调用者保证可写。
    unsafe {
        *width = w;
        *height = h;
    }
    0
}

pub(crate) fn video_size(s: &str) -> Option<(i32, i32)> {
    let (w, h) = match s {
        "ntsc" => (720, 480),
        "pal" => (720, 576),
        "qntsc" | "film" | "ntsc-film" => (352, 240),
        "qpal" | "cif" => (352, 288),
        "sntsc" | "vga" => (640, 480),
        "spal" => (768, 576),
        "sqcif" => (128, 96),
        "qcif" => (176, 144),
        "4cif" => (704, 576),
        "16cif" => (1408, 1152),
        "qqvga" => (160, 120),
        "qvga" => (320, 240),
        "svga" => (800, 600),
        "xga" => (1024, 768),
        "uxga" => (1600, 1200),
        "qxga" => (2048, 1536),
        "sxga" => (1280, 1024),
        "qsxga" => (2560, 2048),
        "hsxga" => (5120, 4096),
        "wvga" | "hd480" => (852, 480),
        "wxga" => (1366, 768),
        "wsxga" => (1600, 1024),
        "wuxga" => (1920, 1200),
        "woxga" => (2560, 1600),
        "wqhd" | "quadhd" => (2560, 1440),
        "wqsxga" => (3200, 2048),
        "wquxga" => (3840, 2400),
        "whsxga" => (6400, 4096),
        "whuxga" => (7680, 4800),
        "cga" => (320, 200),
        "ega" => (640, 350),
        "hd720" => (1280, 720),
        "hd1080" => (1920, 1080),
        "2k" | "2kdci" | "2kfull" => (2048, 1080),
        "2kflat" => (1998, 1080),
        "2kscope" => (2048, 858),
        "4k" | "4kdci" | "4kfull" => (4096, 2160),
        "4kflat" => (3996, 2160),
        "4kscope" => (4096, 1716),
        "nhd" => (640, 360),
        "hqvga" => (240, 160),
        "wqvga" => (400, 240),
        "fwqvga" => (432, 240),
        "hvga" => (480, 320),
        "qhd" => (960, 540),
        "uhd2160" => (3840, 2160),
        "uhd4320" => (7680, 4320),
        _ => {
            let (a, b) = s.split_once(['x', 'X', ':'])?;
            let (Ok(w), Ok(h)) = (a.parse(), b.parse()) else {
                return None;
            };
            (w, h)
        }
    };
    if w <= 0 || h <= 0 {
        return None;
    }
    Some((w, h))
}

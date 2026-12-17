// SPDX-License-Identifier: LGPL-2.1-or-later
//! 文本字幕的 C 接口。以 ASS 事件行为中间表示，保留换行和常用字形标记。
//! 不解析位图字幕与私有扩展样式，每个包和单次编码的输出长度均受限。
use super::*;
const TEXT: i32 = 94210;
const SUBRIP: i32 = 94225;
const WEBVTT: i32 = 94226;
const ASS: i32 = 94230;
const fn codec(id: i32, name: &'static CStr, desc: &'static CStr) -> Codec {
    Codec {
        name: name.as_ptr(),
        long_name: desc.as_ptr(),
        media_type: 3,
        id,
        capabilities: 0,
        max_lowres: 0,
        skip_frame_fill_param: false,
        priv_class: ptr::null(),
        profiles: ptr::null(),
        wrapper_name: ptr::null(),
    }
}
const fn formats() -> [Codec; 4] {
    [
        codec(TEXT, c"text", c"Plain UTF-8 text"),
        codec(SUBRIP, c"subrip", c"SubRip subtitle"),
        codec(WEBVTT, c"webvtt", c"WebVTT subtitle"),
        codec(ASS, c"ass", c"ASS subtitle"),
    ]
}
static CODECS: [[Codec; 4]; 2] = [formats(), formats()];
pub(super) fn entries() -> impl Iterator<Item = *const c_void> {
    CODECS.iter().flatten().map(|x| ptr::from_ref(x).cast())
}
pub(super) fn identify(p: *const c_void) -> Option<(bool, i32)> {
    for (i, row) in CODECS.iter().enumerate() {
        if let Some(c) = row.iter().find(|c| ptr::from_ref(*c).cast::<c_void>() == p) {
            return Some((i != 0, c.id));
        }
    }
    None
}
pub(super) fn by_id(id: i32, encode: bool) -> *const c_void {
    CODECS[usize::from(encode)]
        .iter()
        .find(|c| c.id == id)
        .map_or(ptr::null(), |x| ptr::from_ref(x).cast())
}
pub(super) fn by_name(name: &CStr, encode: bool) -> *const c_void {
    match name.to_bytes() {
        b"text" => by_id(TEXT, encode),
        b"subrip" | b"srt" => by_id(SUBRIP, encode),
        b"webvtt" => by_id(WEBVTT, encode),
        b"ass" => by_id(ASS, encode),
        _ => ptr::null(),
    }
}
#[repr(C)]
#[derive(Default)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    colors: i32,
    data: [*mut u8; 4],
    linesize: [i32; 4],
    flags: i32,
    kind: i32,
    text: *mut c_char,
    ass: *mut c_char,
}
#[repr(C)]
#[derive(Default)]
struct Subtitle {
    format: u16,
    start: u32,
    end: u32,
    count: u32,
    rects: *mut *mut Rect,
    pts: i64,
}
const HEADER:&[u8]=b"[Script Info]\r\nScriptType: v4.00+\r\nPlayResX: 384\r\nPlayResY: 288\r\n\r\n[V4+ Styles]\r\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\r\nStyle: Default,Arial,16,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1\r\n\r\n[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n";
fn max_text() -> usize {
    (crate::limits::memory_bytes() / 32).min(1 << 20)
}
fn copy_string(s: &[u8]) -> Result<*mut u8, i32> {
    let p = av_mallocz(s.len() + 64).cast::<u8>();
    if p.is_null() {
        return Err(ENOMEM);
    }
    // SAFETY: 目标为独立分配，末尾至少 64 个零字节。
    unsafe { ptr::copy_nonoverlapping(s.as_ptr(), p, s.len()) }
    Ok(p)
}
pub(super) fn open(c: &mut CodecContext, codec: *const c_void, encoding: bool, id: i32) -> i32 {
    if c.subtitle_open {
        return 0;
    }
    if c.extradata_size < 0
        || c.extradata_size as usize > max_text()
        || c.subtitle_header_size < 0
        || c.subtitle_header_size as usize > max_text()
    {
        return EINVAL;
    }
    if !encoding && c.subtitle_header.is_null() {
        let bytes = if id == ASS && c.extradata_size > 0 {
            if c.extradata.is_null() {
                return EINVAL;
            }
            // SAFETY: 头数据由调用者持有并已校验长度。
            unsafe { std::slice::from_raw_parts(c.extradata, c.extradata_size as usize) }
        } else {
            HEADER
        };
        c.subtitle_header = match copy_string(bytes) {
            Ok(p) => p,
            Err(e) => return e,
        };
        c.subtitle_header_size = bytes.len() as i32;
    } else if encoding && id == ASS && c.extradata.is_null() {
        let bytes = if c.subtitle_header_size > 0 {
            if c.subtitle_header.is_null() {
                return EINVAL;
            }
            // SAFETY: 字幕头大小已验证，只在创建独立副本时借用。
            unsafe {
                std::slice::from_raw_parts(c.subtitle_header, c.subtitle_header_size as usize)
            }
        } else {
            HEADER
        };
        c.extradata = match copy_string(bytes) {
            Ok(p) => p,
            Err(e) => return e,
        };
        c.extradata_size = bytes.len() as i32;
    }
    c.codec = codec;
    c.codec_id = id;
    c.codec_descriptor = catalog::descriptor(id);
    c.codec_type = 3;
    c.subtitle_open = true;
    0
}
fn clock(v: i64, tb: Ratio, scale: i128) -> Option<i64> {
    if v == NOPTS || tb.num <= 0 || tb.den <= 0 {
        return None;
    }
    let t = rescale(
        v.checked_abs()?,
        i128::from(tb.num) * scale,
        i128::from(tb.den),
    )?;
    Some(if v < 0 { -t } else { t })
}
fn event(input: &str, c: &CodecContext) -> Result<String, i32> {
    let input = input.trim_end_matches(['\r', '\n']);
    if c.codec_id == ASS {
        if input.splitn(9, ',').count() != 9 {
            return Err(INVALID);
        }
        return Ok(input.to_owned());
    }
    let mut out = format!("{},0,Default,,0,0,0,,", c.frame_num);
    let mut rest = input;
    while !rest.is_empty() {
        let mut tag = false;
        if c.codec_id != TEXT && rest.starts_with('<') {
            for (a, b) in [
                ("<b>", r"{\b1}"),
                ("</b>", r"{\b0}"),
                ("<i>", r"{\i1}"),
                ("</i>", r"{\i0}"),
                ("<u>", r"{\u1}"),
                ("</u>", r"{\u0}"),
                ("<br>", r"\N"),
                ("<br/>", r"\N"),
            ] {
                if let Some(s) = rest.strip_prefix(a) {
                    out.push_str(b);
                    rest = s;
                    tag = true;
                    break;
                }
            }
        }
        if tag {
            continue;
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        rest = &rest[ch.len_utf8()..];
        match ch {
            '\n' => out.push_str(r"\N"),
            '\r' => (),
            '{' => out.push_str(r"\{"),
            '}' => out.push_str(r"\}"),
            _ => out.push(ch),
        }
    }
    Ok(out)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_decode_subtitle2(
    ctx: *mut CodecContext,
    sub: *mut Subtitle,
    got: *mut i32,
    pkt: *const Packet,
) -> i32 {
    if sub.is_null() || got.is_null() {
        return EINVAL;
    }
    // SAFETY: 输出可以是未初始化的栈结构，使用 write，不读取其旧值。
    unsafe {
        *got = 0;
        sub.write(Subtitle {
            pts: NOPTS,
            ..Default::default()
        });
    }
    // SAFETY: 上下文由本库创建且调用期间独占，包由调用者持有。
    let (Some(c), Some(p)) = (unsafe { (ctx.as_mut(), pkt.as_ref()) }) else {
        return EINVAL;
    };
    if !c.subtitle_open
        || identify(c.codec) != Some((false, c.codec_id))
        || p.size < 0
        || p.size as usize > max_text()
    {
        return EINVAL;
    }
    if p.size == 0 {
        return 0;
    }
    if p.data.is_null() || crate::gpu::is_surface(p.data) {
        return EINVAL;
    }
    // SAFETY: 只借用已验证长度的主机包，输出使用独立副本。
    let bytes = unsafe { std::slice::from_raw_parts(p.data, p.size as usize) };
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    if bytes.contains(&0) {
        return INVALID;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return INVALID;
    };
    if text.is_empty() {
        return p.size;
    }
    let ass = match event(text, c).and_then(|line| copy_string(line.as_bytes())) {
        Ok(p) => p.cast(),
        Err(e) => return e,
    };
    let rect = av_mallocz(size_of::<Rect>()).cast::<Rect>();
    let rects = av_mallocz(size_of::<*mut Rect>()).cast::<*mut Rect>();
    // SAFETY: 失败时撤销全部临时分配；完整结构一次性交付，所有权移交调用方。
    unsafe {
        if rect.is_null() || rects.is_null() {
            av_free(ass);
            av_free(rect.cast());
            av_free(rects.cast());
            return ENOMEM;
        }
        rect.write(Rect {
            kind: 3,
            ass: ass.cast(),
            ..Default::default()
        });
        rects.write(rect);
        sub.write(Subtitle {
            format: 1,
            start: 0,
            end: clock(p.duration, c.pkt_timebase, 1000)
                .unwrap_or(0)
                .clamp(0, u32::MAX as i64) as u32,
            count: 1,
            rects,
            pts: clock(p.pts, c.pkt_timebase, 1_000_000).unwrap_or(NOPTS),
        });
        *got = 1;
    }
    c.frame_num = c.frame_num.saturating_add(1);
    p.size
}
fn render(ass: &str, id: i32) -> Result<String, i32> {
    if id == ASS {
        return Ok(ass.to_owned());
    }
    let mut text = ass.splitn(9, ',').nth(8).ok_or(INVALID)?;
    let mut out = String::new();
    while let Some(ch) = text.chars().next() {
        text = &text[ch.len_utf8()..];
        if ch == '{'
            && text.starts_with('\\')
            && let Some((tag, rest)) = text.split_once('}')
        {
            if id != TEXT {
                out.push_str(match tag {
                    r"\b1" => "<b>",
                    r"\b0" => "</b>",
                    r"\i1" => "<i>",
                    r"\i0" => "</i>",
                    r"\u1" => "<u>",
                    r"\u0" => "</u>",
                    _ => "",
                });
            }
            text = rest;
        } else if ch == '\\'
            && let Some(next) = text.chars().next()
        {
            match next {
                'N' | 'n' => out.push('\n'),
                'h' => out.push(' '),
                '{' | '}' | '\\' => out.push(next),
                _ => {
                    out.push(ch);
                    continue;
                }
            }
            text = &text[next.len_utf8()..];
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_encode_subtitle(
    ctx: *mut CodecContext,
    dst: *mut u8,
    len: i32,
    sub: *const Subtitle,
) -> i32 {
    // SAFETY: 调用者提供本库上下文、完整字幕结构和可写目标。
    let (Some(c), Some(s)) = (unsafe { (ctx.as_mut(), sub.as_ref()) }) else {
        return EINVAL;
    };
    if !c.subtitle_open
        || identify(c.codec) != Some((true, c.codec_id))
        || len < 1
        || dst.is_null()
        || s.count > 4096
        || s.start != 0
    {
        return EINVAL;
    }
    if s.count == 0 {
        return 0;
    }
    if s.rects.is_null() {
        return EINVAL;
    }
    let mut out = String::new();
    // SAFETY: 矩形指针数组和 C 字符串仅借用到转换结束，先完整检查再写目标。
    unsafe {
        for &p in std::slice::from_raw_parts(s.rects, s.count as usize) {
            let Some(rect) = p.as_ref() else {
                return EINVAL;
            };
            if rect.kind != 3 || rect.ass.is_null() {
                return ENOSYS;
            }
            let Ok(ass) = CStr::from_ptr(rect.ass).to_str() else {
                return INVALID;
            };
            if ass.len() > max_text() {
                return ENOMEM;
            }
            let text = match render(ass, c.codec_id) {
                Ok(t) => t,
                Err(e) => return e,
            };
            if !out.is_empty() {
                out.push('\n');
            }
            if out.len() + text.len() > max_text() || out.len() + text.len() > len as usize {
                return EINVAL;
            }
            out.push_str(&text);
        }
        ptr::copy_nonoverlapping(out.as_ptr(), dst, out.len());
        if out.len() < len as usize {
            *dst.add(out.len()) = 0;
        }
    }
    c.frame_num = c.frame_num.saturating_add(1);
    out.len() as i32
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avsubtitle_free(p: *mut Subtitle) {
    // SAFETY: 只接收本库分配或按原 API 约定分配的字幕，所有指针都是独立的 av_malloc 分配。
    unsafe {
        let Some(s) = p.as_mut() else {
            return;
        };
        if !s.rects.is_null() {
            for i in 0..s.count as usize {
                let ptr = *s.rects.add(i);
                if let Some(r) = ptr.as_ref() {
                    for data in r.data {
                        av_free(data.cast());
                    }
                    av_free(r.text.cast());
                    av_free(r.ass.cast());
                    av_free(ptr.cast());
                }
            }
            av_free(s.rects.cast());
        }
        *s = Subtitle::default();
    }
}

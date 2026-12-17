//! 按原版流选择器的顺序逐级缩小候选集，末尾数字是筛选后的序号。
use super::*;
const DISPOSITIONS: &[(u32, &CStr)] = &[
    (0, c"default"),
    (1, c"dub"),
    (2, c"original"),
    (3, c"comment"),
    (4, c"lyrics"),
    (5, c"karaoke"),
    (6, c"forced"),
    (7, c"hearing_impaired"),
    (8, c"visual_impaired"),
    (9, c"clean_effects"),
    (10, c"attached_pic"),
    (11, c"timed_thumbnails"),
    (12, c"non_diegetic"),
    (16, c"captions"),
    (17, c"descriptions"),
    (18, c"metadata"),
    (19, c"dependent"),
    (20, c"still_image"),
    (21, c"multilayer"),
];
fn flag(name: &[u8]) -> Option<i32> {
    DISPOSITIONS
        .iter()
        .find(|e| e.1.to_bytes() == name)
        .map(|e| 1 << e.0)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_disposition_from_string(name: *const c_char) -> i32 {
    if name.is_null() {
        return EINVAL;
    }
    // SAFETY: 名称零终止，查询时只借用。
    flag(unsafe { CStr::from_ptr(name) }.to_bytes()).unwrap_or(EINVAL)
}
#[unsafe(no_mangle)]
extern "C" fn av_disposition_to_string(bits: i32) -> *const c_char {
    if bits <= 0 {
        return null();
    }
    DISPOSITIONS
        .iter()
        .find(|e| e.0 == bits.trailing_zeros())
        .map_or(null(), |e| e.1.as_ptr())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_find_default_stream_index(p: *const Context) -> i32 {
    // SAFETY: 视频尺寸、音频采样率和丢弃策略在只读查询期内可访问。
    unsafe {
        let Some(c) = p.as_ref() else { return -1 };
        c.streams()
            .iter()
            .enumerate()
            .filter_map(|(i, &v)| {
                let stream = v.as_ref()?;
                let params = stream.codecpar.as_ref()?;
                let mut score = 200 * i32::from(stream.discard != 48);
                match params.codec_type {
                    0 => {
                        score += 25 + 50 * i32::from(params.width != 0 && params.height != 0)
                            - 400 * i32::from(stream.disposition & 1024 != 0)
                    }
                    1 if params.sample_rate != 0 => score += 50,
                    _ => {}
                }
                Some((score, std::cmp::Reverse(i)))
            })
            .max()
            .map_or(-1, |(_, idx)| idx.0 as i32)
    }
}
fn number(text: &str) -> Result<i64, i32> {
    if let Some(n) = text.strip_prefix("0x") {
        i64::from_str_radix(n, 16).map_err(|_| EINVAL)
    } else {
        text.parse().map_err(|_| EINVAL)
    }
}
unsafe fn matches(c: &Context, st: *const AvStream, text: &str) -> Result<bool, i32> {
    let mut part = text;
    let mut streams = c.streams().to_vec();
    // SAFETY: 所有候选流从同一个已打开的上下文取出，本次查询期间节目和元数据不变。
    unsafe {
        while !part.is_empty() {
            let (key, tail) = part.split_once(':').unwrap_or((part, ""));
            part = tail;
            match key {
                "v" | "V" | "a" | "s" | "d" | "t" => {
                    let kind = match key {
                        "v" | "V" => 0,
                        "a" => 1,
                        "d" => 2,
                        "s" => 3,
                        _ => 4,
                    };
                    streams.retain(|&p| {
                        (*(*p).codecpar).codec_type == kind
                            && (key != "V"
                                || (*p).disposition & ((1 << 10) | (1 << 11) | (1 << 20)) == 0)
                    });
                }
                "p" | "g" | "disp" => {
                    let (arg, remaining) = part.split_once(':').unwrap_or((part, ""));
                    part = remaining;
                    if key == "p" {
                        let id = number(arg)?;
                        let Some(&prog) = c.programs().iter().find(|&&p| i64::from((*p).id) == id)
                        else {
                            return Ok(false);
                        };
                        streams = (*prog)
                            .indices()
                            .iter()
                            .filter_map(|&i| c.streams().get(i as usize).copied())
                            .filter(|p| streams.contains(p))
                            .collect();
                    } else if key == "g" {
                        let id = number(arg.trim_start_matches('#'))?;
                        let group = (0..c.nb_stream_groups as usize)
                            .map(|i| *c.stream_groups.cast::<*mut programs::Group>().add(i))
                            .find(|&g| {
                                if arg.starts_with('#') {
                                    (*g).id == id
                                } else {
                                    i64::from((*g).index) == id
                                }
                            });
                        let Some(g) = group else { return Ok(false) };
                        let members = if (*g).count == 0 {
                            &[][..]
                        } else {
                            std::slice::from_raw_parts((*g).streams, (*g).count as usize)
                        };
                        streams.retain(|p| members.contains(p));
                    } else {
                        let mut bits = 0;
                        for tag in arg.split('+') {
                            bits |= flag(tag.as_bytes()).ok_or(EINVAL)?
                        }
                        streams.retain(|&p| (*p).disposition & bits == bits)
                    }
                }
                "m" => {
                    let (key, val) = part
                        .split_once(':')
                        .map_or((part, None), |(k, v)| (k, Some(v)));
                    let name = CString::new(key).map_err(|_| EINVAL)?;
                    streams.retain(|&p| {
                        let entry = av_dict_get((*p).metadata.cast(), name.as_ptr(), null(), 0);
                        !entry.is_null()
                            && val.is_none_or(|v| {
                                CStr::from_ptr((*entry).value).to_bytes() == v.as_bytes()
                            })
                    });
                    break;
                }
                "u" => {
                    streams.retain(|&p| {
                        let a = &*(*p).codecpar;
                        a.codec_id != 0
                            && match a.codec_type {
                                0 => a.width > 0 && a.height > 0 && a.format >= 0,
                                1 => {
                                    a.sample_rate > 0
                                        && a.ch_layout.nb_channels > 0
                                        && a.format >= 0
                                }
                                -1 => false,
                                _ => true,
                            }
                    });
                }
                "i" => {
                    let id = number(part)?;
                    streams.retain(|&p| i64::from((*p).id) == id);
                    break;
                }
                v if v.starts_with('#') => {
                    let id = number(&v[1..])?;
                    streams.retain(|&p| i64::from((*p).id) == id);
                }
                _ => {
                    if !part.is_empty() {
                        return Err(EINVAL);
                    }
                    let i = number(key)?;
                    return Ok(streams.get(i as usize).is_some_and(|&p| ptr::eq(p, st)));
                }
            }
        }
    }
    Ok(streams.iter().any(|&p| ptr::eq(p, st)))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_match_stream_specifier(
    p: *const Context,
    s: *const AvStream,
    spec: *const c_char,
) -> i32 {
    if p.is_null() || s.is_null() || spec.is_null() {
        return EINVAL;
    }
    // SAFETY: 查询不持有上下文之外的流，调用方提供零终止规格串。
    unsafe {
        let Ok(text) = CStr::from_ptr(spec).to_str() else {
            return EINVAL;
        };
        if text.len() > 4096 {
            return EINVAL;
        }
        matches(&*p, s, text).map_or_else(|e| e, i32::from)
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later
//! 颜色枚举、颜色名和 RGB 数值表依据 FFmpeg 9.1.git 的 pixdesc.c、parseutils.c。
use super::*;
static COLOR_RANGE: &[(i32, &CStr)] = &[(0, c"unknown"), (1, c"tv"), (2, c"pc")];
#[unsafe(no_mangle)]
extern "C" fn av_color_range_name(id: i32) -> *const c_char {
    COLOR_RANGE
        .iter()
        .find(|(i, _)| *i == id)
        .map_or(null(), |(_, s)| s.as_ptr())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_color_range_from_name(name: *const c_char) -> i32 {
    if name.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用者提供以零结尾的名称，比较时不保留引用。
    let name = unsafe { CStr::from_ptr(name) };
    COLOR_RANGE
        .iter()
        .find(|(_, s)| *s == name)
        .map_or(EINVAL, |(i, _)| *i)
}
static COLOR_PRIMARIES: &[(i32, &CStr)] = &[
    (0, c"reserved"),
    (1, c"bt709"),
    (2, c"unknown"),
    (3, c"reserved"),
    (4, c"bt470m"),
    (5, c"bt470bg"),
    (6, c"smpte170m"),
    (7, c"smpte240m"),
    (8, c"film"),
    (9, c"bt2020"),
    (10, c"smpte428"),
    (11, c"smpte431"),
    (12, c"smpte432"),
    (22, c"ebu3213"),
    (256, c"vgamut"),
];
#[unsafe(no_mangle)]
extern "C" fn av_color_primaries_name(id: i32) -> *const c_char {
    COLOR_PRIMARIES
        .iter()
        .find(|(i, _)| *i == id)
        .map_or(null(), |(_, s)| s.as_ptr())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_color_primaries_from_name(name: *const c_char) -> i32 {
    if name.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用者提供以零结尾的名称，比较时不保留引用。
    let name = unsafe { CStr::from_ptr(name) };
    COLOR_PRIMARIES
        .iter()
        .find(|(_, s)| *s == name)
        .map_or(EINVAL, |(i, _)| *i)
}
static COLOR_TRANSFER: &[(i32, &CStr)] = &[
    (0, c"reserved"),
    (1, c"bt709"),
    (2, c"unknown"),
    (3, c"reserved"),
    (4, c"bt470m"),
    (5, c"bt470bg"),
    (6, c"smpte170m"),
    (7, c"smpte240m"),
    (8, c"linear"),
    (9, c"log100"),
    (10, c"log316"),
    (11, c"iec61966-2-4"),
    (12, c"bt1361e"),
    (13, c"iec61966-2-1"),
    (14, c"bt2020-10"),
    (15, c"bt2020-12"),
    (16, c"smpte2084"),
    (17, c"smpte428"),
    (18, c"arib-std-b67"),
    (256, c"vlog"),
];
#[unsafe(no_mangle)]
extern "C" fn av_color_transfer_name(id: i32) -> *const c_char {
    COLOR_TRANSFER
        .iter()
        .find(|(i, _)| *i == id)
        .map_or(null(), |(_, s)| s.as_ptr())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_color_transfer_from_name(name: *const c_char) -> i32 {
    if name.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用者提供以零结尾的名称，比较时不保留引用。
    let name = unsafe { CStr::from_ptr(name) };
    COLOR_TRANSFER
        .iter()
        .find(|(_, s)| *s == name)
        .map_or(EINVAL, |(i, _)| *i)
}
static COLOR_SPACE: &[(i32, &CStr)] = &[
    (0, c"gbr"),
    (1, c"bt709"),
    (2, c"unknown"),
    (3, c"reserved"),
    (4, c"fcc"),
    (5, c"bt470bg"),
    (6, c"smpte170m"),
    (7, c"smpte240m"),
    (8, c"ycgco"),
    (9, c"bt2020nc"),
    (10, c"bt2020c"),
    (11, c"smpte2085"),
    (12, c"chroma-derived-nc"),
    (13, c"chroma-derived-c"),
    (14, c"ictcp"),
    (15, c"ipt-c2"),
    (16, c"ycgco-re"),
    (17, c"ycgco-ro"),
];
#[unsafe(no_mangle)]
extern "C" fn av_color_space_name(id: i32) -> *const c_char {
    COLOR_SPACE
        .iter()
        .find(|(i, _)| *i == id)
        .map_or(null(), |(_, s)| s.as_ptr())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_color_space_from_name(name: *const c_char) -> i32 {
    if name.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用者提供以零结尾的名称，比较时不保留引用。
    let name = unsafe { CStr::from_ptr(name) };
    COLOR_SPACE
        .iter()
        .find(|(_, s)| *s == name)
        .map_or(EINVAL, |(i, _)| *i)
}
static CHROMA_LOCATION: &[(i32, &CStr)] = &[
    (0, c"unspecified"),
    (1, c"left"),
    (2, c"center"),
    (3, c"topleft"),
    (4, c"top"),
    (5, c"bottomleft"),
    (6, c"bottom"),
];
#[unsafe(no_mangle)]
extern "C" fn av_chroma_location_name(id: i32) -> *const c_char {
    CHROMA_LOCATION
        .iter()
        .find(|(i, _)| *i == id)
        .map_or(null(), |(_, s)| s.as_ptr())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_chroma_location_from_name(name: *const c_char) -> i32 {
    if name.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用者提供以零结尾的名称，比较时不保留引用。
    let name = unsafe { CStr::from_ptr(name) };
    CHROMA_LOCATION
        .iter()
        .find(|(_, s)| *s == name)
        .map_or(EINVAL, |(i, _)| *i)
}
static ALPHA_MODE: &[(i32, &CStr)] =
    &[(0, c"unspecified"), (1, c"premultiplied"), (2, c"straight")];
#[unsafe(no_mangle)]
extern "C" fn av_alpha_mode_name(id: i32) -> *const c_char {
    ALPHA_MODE
        .iter()
        .find(|(i, _)| *i == id)
        .map_or(null(), |(_, s)| s.as_ptr())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_alpha_mode_from_name(name: *const c_char) -> i32 {
    if name.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用者提供以零结尾的名称，比较时不保留引用。
    let name = unsafe { CStr::from_ptr(name) };
    ALPHA_MODE
        .iter()
        .find(|(_, s)| *s == name)
        .map_or(EINVAL, |(i, _)| *i)
}
static COLORS: &[(&CStr, [u8; 3])] = &[
    (c"AliceBlue", [0xF0, 0xF8, 0xFF]),
    (c"AntiqueWhite", [0xFA, 0xEB, 0xD7]),
    (c"Aqua", [0x00, 0xFF, 0xFF]),
    (c"Aquamarine", [0x7F, 0xFF, 0xD4]),
    (c"Azure", [0xF0, 0xFF, 0xFF]),
    (c"Beige", [0xF5, 0xF5, 0xDC]),
    (c"Bisque", [0xFF, 0xE4, 0xC4]),
    (c"Black", [0x00, 0x00, 0x00]),
    (c"BlanchedAlmond", [0xFF, 0xEB, 0xCD]),
    (c"Blue", [0x00, 0x00, 0xFF]),
    (c"BlueViolet", [0x8A, 0x2B, 0xE2]),
    (c"Brown", [0xA5, 0x2A, 0x2A]),
    (c"BurlyWood", [0xDE, 0xB8, 0x87]),
    (c"CadetBlue", [0x5F, 0x9E, 0xA0]),
    (c"Chartreuse", [0x7F, 0xFF, 0x00]),
    (c"Chocolate", [0xD2, 0x69, 0x1E]),
    (c"Coral", [0xFF, 0x7F, 0x50]),
    (c"CornflowerBlue", [0x64, 0x95, 0xED]),
    (c"Cornsilk", [0xFF, 0xF8, 0xDC]),
    (c"Crimson", [0xDC, 0x14, 0x3C]),
    (c"Cyan", [0x00, 0xFF, 0xFF]),
    (c"DarkBlue", [0x00, 0x00, 0x8B]),
    (c"DarkCyan", [0x00, 0x8B, 0x8B]),
    (c"DarkGoldenRod", [0xB8, 0x86, 0x0B]),
    (c"DarkGray", [0xA9, 0xA9, 0xA9]),
    (c"DarkGreen", [0x00, 0x64, 0x00]),
    (c"DarkKhaki", [0xBD, 0xB7, 0x6B]),
    (c"DarkMagenta", [0x8B, 0x00, 0x8B]),
    (c"DarkOliveGreen", [0x55, 0x6B, 0x2F]),
    (c"Darkorange", [0xFF, 0x8C, 0x00]),
    (c"DarkOrchid", [0x99, 0x32, 0xCC]),
    (c"DarkRed", [0x8B, 0x00, 0x00]),
    (c"DarkSalmon", [0xE9, 0x96, 0x7A]),
    (c"DarkSeaGreen", [0x8F, 0xBC, 0x8F]),
    (c"DarkSlateBlue", [0x48, 0x3D, 0x8B]),
    (c"DarkSlateGray", [0x2F, 0x4F, 0x4F]),
    (c"DarkTurquoise", [0x00, 0xCE, 0xD1]),
    (c"DarkViolet", [0x94, 0x00, 0xD3]),
    (c"DeepPink", [0xFF, 0x14, 0x93]),
    (c"DeepSkyBlue", [0x00, 0xBF, 0xFF]),
    (c"DimGray", [0x69, 0x69, 0x69]),
    (c"DodgerBlue", [0x1E, 0x90, 0xFF]),
    (c"FireBrick", [0xB2, 0x22, 0x22]),
    (c"FloralWhite", [0xFF, 0xFA, 0xF0]),
    (c"ForestGreen", [0x22, 0x8B, 0x22]),
    (c"Fuchsia", [0xFF, 0x00, 0xFF]),
    (c"Gainsboro", [0xDC, 0xDC, 0xDC]),
    (c"GhostWhite", [0xF8, 0xF8, 0xFF]),
    (c"Gold", [0xFF, 0xD7, 0x00]),
    (c"GoldenRod", [0xDA, 0xA5, 0x20]),
    (c"Gray", [0x80, 0x80, 0x80]),
    (c"Green", [0x00, 0x80, 0x00]),
    (c"GreenYellow", [0xAD, 0xFF, 0x2F]),
    (c"HoneyDew", [0xF0, 0xFF, 0xF0]),
    (c"HotPink", [0xFF, 0x69, 0xB4]),
    (c"IndianRed", [0xCD, 0x5C, 0x5C]),
    (c"Indigo", [0x4B, 0x00, 0x82]),
    (c"Ivory", [0xFF, 0xFF, 0xF0]),
    (c"Khaki", [0xF0, 0xE6, 0x8C]),
    (c"Lavender", [0xE6, 0xE6, 0xFA]),
    (c"LavenderBlush", [0xFF, 0xF0, 0xF5]),
    (c"LawnGreen", [0x7C, 0xFC, 0x00]),
    (c"LemonChiffon", [0xFF, 0xFA, 0xCD]),
    (c"LightBlue", [0xAD, 0xD8, 0xE6]),
    (c"LightCoral", [0xF0, 0x80, 0x80]),
    (c"LightCyan", [0xE0, 0xFF, 0xFF]),
    (c"LightGoldenRodYellow", [0xFA, 0xFA, 0xD2]),
    (c"LightGreen", [0x90, 0xEE, 0x90]),
    (c"LightGrey", [0xD3, 0xD3, 0xD3]),
    (c"LightPink", [0xFF, 0xB6, 0xC1]),
    (c"LightSalmon", [0xFF, 0xA0, 0x7A]),
    (c"LightSeaGreen", [0x20, 0xB2, 0xAA]),
    (c"LightSkyBlue", [0x87, 0xCE, 0xFA]),
    (c"LightSlateGray", [0x77, 0x88, 0x99]),
    (c"LightSteelBlue", [0xB0, 0xC4, 0xDE]),
    (c"LightYellow", [0xFF, 0xFF, 0xE0]),
    (c"Lime", [0x00, 0xFF, 0x00]),
    (c"LimeGreen", [0x32, 0xCD, 0x32]),
    (c"Linen", [0xFA, 0xF0, 0xE6]),
    (c"Magenta", [0xFF, 0x00, 0xFF]),
    (c"Maroon", [0x80, 0x00, 0x00]),
    (c"MediumAquaMarine", [0x66, 0xCD, 0xAA]),
    (c"MediumBlue", [0x00, 0x00, 0xCD]),
    (c"MediumOrchid", [0xBA, 0x55, 0xD3]),
    (c"MediumPurple", [0x93, 0x70, 0xD8]),
    (c"MediumSeaGreen", [0x3C, 0xB3, 0x71]),
    (c"MediumSlateBlue", [0x7B, 0x68, 0xEE]),
    (c"MediumSpringGreen", [0x00, 0xFA, 0x9A]),
    (c"MediumTurquoise", [0x48, 0xD1, 0xCC]),
    (c"MediumVioletRed", [0xC7, 0x15, 0x85]),
    (c"MidnightBlue", [0x19, 0x19, 0x70]),
    (c"MintCream", [0xF5, 0xFF, 0xFA]),
    (c"MistyRose", [0xFF, 0xE4, 0xE1]),
    (c"Moccasin", [0xFF, 0xE4, 0xB5]),
    (c"NavajoWhite", [0xFF, 0xDE, 0xAD]),
    (c"Navy", [0x00, 0x00, 0x80]),
    (c"OldLace", [0xFD, 0xF5, 0xE6]),
    (c"Olive", [0x80, 0x80, 0x00]),
    (c"OliveDrab", [0x6B, 0x8E, 0x23]),
    (c"Orange", [0xFF, 0xA5, 0x00]),
    (c"OrangeRed", [0xFF, 0x45, 0x00]),
    (c"Orchid", [0xDA, 0x70, 0xD6]),
    (c"PaleGoldenRod", [0xEE, 0xE8, 0xAA]),
    (c"PaleGreen", [0x98, 0xFB, 0x98]),
    (c"PaleTurquoise", [0xAF, 0xEE, 0xEE]),
    (c"PaleVioletRed", [0xD8, 0x70, 0x93]),
    (c"PapayaWhip", [0xFF, 0xEF, 0xD5]),
    (c"PeachPuff", [0xFF, 0xDA, 0xB9]),
    (c"Peru", [0xCD, 0x85, 0x3F]),
    (c"Pink", [0xFF, 0xC0, 0xCB]),
    (c"Plum", [0xDD, 0xA0, 0xDD]),
    (c"PowderBlue", [0xB0, 0xE0, 0xE6]),
    (c"Purple", [0x80, 0x00, 0x80]),
    (c"Red", [0xFF, 0x00, 0x00]),
    (c"RosyBrown", [0xBC, 0x8F, 0x8F]),
    (c"RoyalBlue", [0x41, 0x69, 0xE1]),
    (c"SaddleBrown", [0x8B, 0x45, 0x13]),
    (c"Salmon", [0xFA, 0x80, 0x72]),
    (c"SandyBrown", [0xF4, 0xA4, 0x60]),
    (c"SeaGreen", [0x2E, 0x8B, 0x57]),
    (c"SeaShell", [0xFF, 0xF5, 0xEE]),
    (c"Sienna", [0xA0, 0x52, 0x2D]),
    (c"Silver", [0xC0, 0xC0, 0xC0]),
    (c"SkyBlue", [0x87, 0xCE, 0xEB]),
    (c"SlateBlue", [0x6A, 0x5A, 0xCD]),
    (c"SlateGray", [0x70, 0x80, 0x90]),
    (c"Snow", [0xFF, 0xFA, 0xFA]),
    (c"SpringGreen", [0x00, 0xFF, 0x7F]),
    (c"SteelBlue", [0x46, 0x82, 0xB4]),
    (c"Tan", [0xD2, 0xB4, 0x8C]),
    (c"Teal", [0x00, 0x80, 0x80]),
    (c"Thistle", [0xD8, 0xBF, 0xD8]),
    (c"Tomato", [0xFF, 0x63, 0x47]),
    (c"Turquoise", [0x40, 0xE0, 0xD0]),
    (c"Violet", [0xEE, 0x82, 0xEE]),
    (c"Wheat", [0xF5, 0xDE, 0xB3]),
    (c"White", [0xFF, 0xFF, 0xFF]),
    (c"WhiteSmoke", [0xF5, 0xF5, 0xF5]),
    (c"Yellow", [0xFF, 0xFF, 0x00]),
    (c"YellowGreen", [0x9A, 0xCD, 0x32]),
];

const POS: [(i32, i32); 6] = [(0, 128), (128, 128), (0, 0), (128, 0), (0, 256), (128, 256)];
#[unsafe(no_mangle)]
unsafe extern "C" fn av_chroma_location_enum_to_pos(x: *mut i32, y: *mut i32, id: i32) -> i32 {
    let Some(&(a, b)) = POS.get(id.wrapping_sub(1) as usize) else {
        return EINVAL;
    };
    if x.is_null() || y.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用者提供两个可写整数位置。
    unsafe {
        x.write(a);
        y.write(b);
    }
    0
}
#[unsafe(no_mangle)]
extern "C" fn av_chroma_location_pos_to_enum(x: i32, y: i32) -> i32 {
    POS.iter()
        .position(|&p| p == (x, y))
        .map_or(0, |i| i as i32 + 1)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_get_known_color_name(i: i32, rgb: *mut *const u8) -> *const c_char {
    let Some((name, color)) = COLORS.get(i as usize) else {
        return null();
    };
    if !rgb.is_null() {
        // SAFETY: 可选输出槽接收静态表中三个字节的只读指针。
        unsafe { rgb.write(color.as_ptr()) }
    }
    name.as_ptr()
}
pub(crate) fn parse_color(value: &str) -> Option<[u8; 4]> {
    let (main, alpha) = value
        .split_once('@')
        .map_or((value, None), |(a, b)| (a, Some(b)));
    let hex = main.strip_prefix('#').or_else(|| main.strip_prefix("0x"));
    let mut result = if main.eq_ignore_ascii_case("random") || main.eq_ignore_ascii_case("bikeshed")
    {
        use std::hash::BuildHasher;
        (std::collections::hash_map::RandomState::new().hash_one(main) as u32).to_be_bytes()
    } else if hex.is_some() || main.bytes().all(|b| b.is_ascii_hexdigit()) {
        let code = hex.unwrap_or(main);
        let number = u32::from_str_radix(code, 16).ok()?;
        match code.len() {
            6 => (number << 8 | 255).to_be_bytes(),
            8 => number.to_be_bytes(),
            _ => return None,
        }
    } else {
        let [r, g, b] = COLORS
            .iter()
            .find(|(k, _)| k.to_bytes().eq_ignore_ascii_case(main.as_bytes()))?
            .1;
        [r, g, b, 255]
    };
    if let Some(a) = alpha {
        result[3] = if let Some(code) = a.strip_prefix("0x") {
            u8::from_str_radix(code, 16).ok()?
        } else {
            (a.parse::<f64>().ok().filter(|f| (0.0..=1.0).contains(f))? * 255.) as u8
        }
    }
    Some(result)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_parse_color(
    out: *mut u8,
    s: *const c_char,
    len: i32,
    _ctx: *mut c_void,
) -> i32 {
    if out.is_null() || s.is_null() {
        return EINVAL;
    }
    let mut n = 0;
    // SAFETY: 调用者提供 len 个可读字节或零结尾字符串，输出为四字节 RGBA。
    unsafe {
        let max = if len < 0 { 128 } else { len.min(128) as usize };
        while n < max && *s.add(n) != 0 {
            n += 1
        }
        if n >= 128 {
            return EINVAL;
        }
        let text = std::str::from_utf8(std::slice::from_raw_parts(s.cast(), n));
        let Some(rgba) = text.ok().and_then(parse_color) else {
            return EINVAL;
        };
        out.cast::<[u8; 4]>().write(rgba);
    }
    0
}
type Sad = unsafe extern "C" fn(*const u8, isize, *const u8, isize) -> i32;
unsafe extern "C" fn sad<const N: usize>(a: *const u8, sa: isize, b: *const u8, sb: isize) -> i32 {
    let mut sum = 0;
    if a.is_null() || b.is_null() {
        return EINVAL;
    }
    for y in 0..N {
        // SAFETY: 输入块大小由函数指针所对应的边长决定，行距允许为负。
        unsafe {
            let a = a.offset(sa.wrapping_mul(y as isize));
            let b = b.offset(sb.wrapping_mul(y as isize));
            for x in 0..N {
                sum += i32::from((*a.add(x)).abs_diff(*b.add(x)))
            }
        }
    }
    sum
}
#[unsafe(no_mangle)]
extern "C" fn av_pixelutils_get_sad_fn(
    w: i32,
    h: i32,
    _aligned: i32,
    _ctx: *mut c_void,
) -> Option<Sad> {
    if w != h {
        return None;
    }
    match w {
        1 => Some(sad::<2>),
        2 => Some(sad::<4>),
        3 => Some(sad::<8>),
        4 => Some(sad::<16>),
        5 => Some(sad::<32>),
        _ => None,
    }
}

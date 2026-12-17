// SPDX-License-Identifier: LGPL-2.1-or-later
//! DTS 核心层、TAK 音轨信息和 FITS 元数据。
use super::bitstream::Bits;
use super::*;
use crate::dict::{Dict, av_dict_set};

#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_dca_convert_bitstream(
    src: *const u8,
    n: i32,
    dst: *mut u8,
    capacity: i32,
) -> i32 {
    if src.is_null() || dst.is_null() || n < 4 || capacity < 0 {
        return INVALID;
    }
    let size = n.min(capacity) as usize;
    // SAFETY: 首四个字节位于原输入内。按完整字处理，末尾奇数字节补零，不依赖额外内存。
    unsafe {
        let marker = u32::from_be_bytes(src.cast::<[u8; 4]>().read());
        match marker {
            0x7ffe8001 | 0x64582025 => {
                ptr::copy(src, dst, size);
                size as i32
            }
            0xfe7f0180 | 0x1fffe800 | 0xff1f00e8 => {
                let width = if marker == 0xfe7f0180 { 16 } else { 14 };
                let target = if width == 16 {
                    size
                } else {
                    (size.div_ceil(2) * 14).div_ceil(8)
                };
                if target > capacity as usize {
                    return INVALID;
                }
                let (mut count, mut value, mut out) = (0, 0u32, 0usize);
                for i in (0..size).step_by(2) {
                    let word = [*src.add(i), if i + 1 < size { *src.add(i + 1) } else { 0 }];
                    let v = if marker == 0x1fffe800 {
                        u16::from_be_bytes(word)
                    } else {
                        u16::from_le_bytes(word)
                    };
                    value = value << width | (u32::from(v) & ((1 << width) - 1));
                    count += width;
                    while count >= 8 && out < target {
                        count -= 8;
                        *dst.add(out) = (value >> count) as u8;
                        out += 1;
                    }
                }
                if out < target {
                    *dst.add(out) = (value << (8 - count)) as u8;
                }
                target as i32
            }
            _ => INVALID,
        }
    }
}
#[repr(C)]
struct Dca {
    normal: u8,
    deficit: u8,
    crc: u8,
    blocks: u8,
    frame: u16,
    mode: u8,
    sr: u8,
    br: u8,
    flags: [u8; 16],
}
fn dca(mut b: Bits<'_>) -> Result<Dca, i32> {
    if b.read(32)? != 0x7ffe8001 {
        return Err(INVALID);
    }
    let normal = b.read(1)? as u8;
    let deficit = b.read(5)? as u8 + 1;
    let crc = b.read(1)? as u8;
    let blocks = b.read(7)? as u8 + 1;
    let frame = b.read(14)? as u16 + 1;
    let mode = b.read(6)? as u8;
    let sr = b.read(4)? as u8;
    let br = b.read(5)? as u8;
    if deficit != 32
        || !blocks.is_multiple_of(8)
        || frame < 96
        || mode >= 10
        || matches!(sr, 0 | 4 | 5 | 9 | 10)
        || b.flag()?
    {
        return Err(INVALID);
    }
    let mut flags = [0; 16];
    for (i, n) in [1, 1, 1, 1, 3, 1, 1, 2, 1, 1, 4, 2, 3, 1, 1, 4]
        .into_iter()
        .enumerate()
    {
        if i == 9 && crc != 0 {
            b.read(16)?;
        }
        flags[i] = b.read(n)? as u8;
    }
    if flags[7] == 3 || matches!(flags[12], 4 | 7) {
        return Err(INVALID);
    }
    Ok(Dca {
        normal,
        deficit,
        crc,
        blocks,
        frame,
        mode,
        sr,
        br,
        flags,
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_dca_parse_core_frame_header(
    p: *mut Dca,
    src: *const u8,
    n: i32,
) -> i32 {
    if p.is_null() || src.is_null() || n < 0 {
        return INVALID;
    }
    // SAFETY: 输入长度由调用方保证，目标为完整的 DCACoreFrameHeader。
    unsafe {
        match dca(Bits {
            data: std::slice::from_raw_parts(src, n as usize),
            pos: 0,
        }) {
            Ok(h) => {
                p.write(h);
                0
            }
            Err(e) => e,
        }
    }
}

#[repr(C)]
struct Tak {
    flags: i32,
    codec: i32,
    kind: i32,
    rate: i32,
    channels: i32,
    bps: i32,
    frame: i32,
    frame_samples: i32,
    last: i32,
    mask: u64,
    samples: i64,
}
fn tak(data: &[u8]) -> Result<Tak, i32> {
    let mut pos = 0;
    let mut read = |n: usize| -> Result<i64, i32> {
        if pos + n > data.len() * 8 {
            return Err(INVALID);
        }
        let mut v = 0;
        for i in 0..n {
            v |= i64::from(data[(pos + i) / 8] >> ((pos + i) % 8) & 1) << i;
        }
        pos += n;
        Ok(v)
    };
    let codec = read(6)? as i32;
    read(4)?;
    let frame_type = read(4)? as usize;
    let samples = read(35)?;
    let kind = read(3)? as i32;
    let rate = read(18)? as i32 + 6000;
    let bps = read(5)? as i32 + 8;
    let channels = read(4)? as i32 + 1;
    let mut mask = 0;
    if read(1)? != 0 {
        read(5)?;
        if read(1)? != 0 {
            for _ in 0..channels {
                let index = read(6)?;
                if (1..=18).contains(&index) {
                    mask |= 1 << (index - 1);
                }
            }
        }
    }
    let q = *[3, 4, 6, 8, 4096, 8192, 16384, 512, 1024, 2048]
        .get(frame_type)
        .ok_or(INVALID)?;
    let frame_samples = if frame_type < 4 { (rate * q) >> 5 } else { q };
    if frame_samples > 16384 || frame_samples > rate / 4 {
        return Err(INVALID);
    }
    Ok(Tak {
        flags: 0,
        codec,
        kind,
        rate,
        channels,
        bps,
        frame: 0,
        frame_samples,
        last: 0,
        mask,
        samples,
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_tak_parse_streaminfo(p: *mut Tak, src: *const u8, n: i32) -> i32 {
    if p.is_null() || src.is_null() || n <= 0 {
        return INVALID;
    }
    // SAFETY: 仅写流信息字段，避免覆盖帧头解析器独立维护的标志、帧号和末帧长度。
    unsafe {
        match tak(std::slice::from_raw_parts(src, n as usize)) {
            Ok(h) => {
                (*p).codec = h.codec;
                (*p).kind = h.kind;
                (*p).rate = h.rate;
                (*p).channels = h.channels;
                (*p).bps = h.bps;
                (*p).frame_samples = h.frame_samples;
                (*p).mask = h.mask;
                (*p).samples = h.samples;
                0
            }
            Err(e) => e,
        }
    }
}
#[repr(C)]
struct Fits {
    state: i32,
    index: u32,
    bits: i32,
    blank: i64,
    has_blank: i32,
    naxis: i32,
    axis: [i32; 999],
    pcount: i32,
    gcount: i32,
    groups: i32,
    rgb: i32,
    image: i32,
    scale: f64,
    zero: f64,
    has_min: i32,
    min: f64,
    has_max: i32,
    max: f64,
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_fits_header_init(p: *mut Fits, state: i32) -> i32 {
    if p.is_null() {
        return EINVAL;
    }
    // SAFETY: 仅含数值字段，清零后设置 FITS 的默认缩放和分组。
    unsafe {
        p.write_bytes(0, 1);
        (*p).state = state;
        (*p).scale = 1.;
        (*p).gcount = 1;
    }
    0
}
impl Fits {
    fn parse(&mut self, k: &str, v: &str) -> Result<i32, i32> {
        let num = || v.parse::<i32>().map_err(|_| INVALID);
        match self.state {
            0 if k == "SIMPLE" && matches!(v, "T" | "F") => {
                self.state = 2;
                return Ok(0);
            }
            1 if k == "XTENSION" => {
                self.image = i32::from(v == "'IMAGE   '");
                self.state = 2;
                return Ok(0);
            }
            2 if k == "BITPIX" => {
                let n = num()?;
                if !matches!(n, 8 | 16 | 32 | -32 | 64 | -64) {
                    return Err(INVALID);
                }
                self.bits = n;
                self.state = 3;
            }
            3 if k == "NAXIS" => {
                let n = num()?;
                if !(0..=999).contains(&n) {
                    return Err(INVALID);
                }
                self.naxis = n;
                self.state = if n == 0 { 7 } else { 4 };
            }
            4 if self.index < 999 && k == format!("NAXIS{}", self.index + 1) => {
                self.axis[self.index as usize] = num()?;
                self.index += 1;
                if self.index as i32 == self.naxis {
                    self.state = 7;
                }
            }
            7 => match k {
                "END" => return Ok(1),
                "BLANK" => {
                    if let Ok(val) = v.parse() {
                        self.blank = val;
                        self.has_blank = 1;
                    }
                }
                "CTYPE3" if v.starts_with("'RGB") => self.rgb = 1,
                "BSCALE" => {
                    if let Ok(val) = v.parse::<f64>() {
                        if !val.is_finite() || val <= 0. {
                            return Err(INVALID);
                        }
                        self.scale = val;
                    }
                }
                "BZERO" => {
                    if let Ok(val) = v.parse() {
                        self.zero = val;
                    }
                }
                "DATAMIN" => {
                    if let Ok(val) = v.parse() {
                        self.min = val;
                        self.has_min = 1;
                    }
                }
                "DATAMAX" => {
                    if let Ok(val) = v.parse() {
                        self.max = val;
                        self.has_max = 1;
                    }
                }
                "GROUPS" => self.groups = i32::from(v == "T"),
                "GCOUNT" | "PCOUNT" => {
                    let n = num()?;
                    if n < 0 {
                        return Err(INVALID);
                    }
                    if k == "GCOUNT" {
                        self.gcount = n;
                    } else {
                        self.pcount = n;
                    }
                }
                _ => (),
            },
            _ => return Err(INVALID),
        }
        Ok(2)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_fits_header_parse_line(
    _log: *mut c_void,
    p: *mut Fits,
    line: *const [u8; 80],
    metadata: *mut *mut *mut Dict,
) -> i32 {
    // SAFETY: 每张 FITS 卡片恰好 80 字节，目标结构已由初始化函数建立。
    let (Some(h), Some(bytes)) = (unsafe { (p.as_mut(), line.as_ref()) }) else {
        return EINVAL;
    };
    if !bytes.is_ascii() {
        return INVALID;
    }
    let Ok(s) = std::str::from_utf8(bytes) else {
        return INVALID;
    };
    let k = s[..8].split([' ', '\0']).next().unwrap_or_default();
    let rest = if bytes[8] == b'=' {
        s[10..].trim_start()
    } else {
        ""
    };
    let v = match rest.as_bytes().first() {
        Some(b'\'') => &rest[..rest[1..].find('\'').map_or(rest.len(), |i| i + 2)],
        Some(b'(') => &rest[..rest[1..].find(')').map_or(rest.len(), |i| i + 2)],
        _ => rest.split([' ', '/', '\0']).next().unwrap_or_default(),
    };
    match h.parse(k, v) {
        Ok(2) if !metadata.is_null() => {
            let (Ok(key), Ok(value)) = (CString::new(k), CString::new(v)) else {
                return INVALID;
            };
            // SAFETY: 非空指针指向调用方的字典槽，键值均由字典函数复制。
            unsafe { av_dict_set(*metadata, key.as_ptr(), value.as_ptr(), 0) }
        }
        Ok(2) => 0,
        Ok(status) => status,
        Err(e) => e,
    }
}

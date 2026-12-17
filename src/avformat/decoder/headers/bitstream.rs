// SPDX-License-Identifier: LGPL-2.1-or-later
//! 对固定格式的音视频元数据按位取值，所有输入都先验证可用位数。
use super::*;
include!("../dirac_data.rs");
#[derive(Clone, Copy)]
pub(super) struct Bits<'a> {
    pub(super) data: &'a [u8],
    pub(super) pos: usize,
}
impl Bits<'_> {
    fn peek(self, n: usize) -> Result<u32, i32> {
        if n > 32 || self.pos + n > self.data.len() * 8 {
            return Err(INVALID);
        }
        let mut v = 0;
        for i in self.pos..self.pos + n {
            v = v << 1 | u32::from(self.data[i / 8] >> (7 - i % 8) & 1);
        }
        Ok(v)
    }
    pub(super) fn read(&mut self, n: usize) -> Result<u32, i32> {
        let v = self.peek(n)?;
        self.pos += n;
        Ok(v)
    }
    pub(super) fn flag(&mut self) -> Result<bool, i32> {
        Ok(self.read(1)? != 0)
    }
    fn interleaved(&mut self) -> Result<u32, i32> {
        let mut v = 1u32;
        while !self.flag()? {
            v = v.checked_mul(2).ok_or(INVALID)? | self.read(1)?;
        }
        Ok(v - 1)
    }
    fn ratio(&mut self) -> Result<Ratio, i32> {
        Ok(Ratio {
            num: self.interleaved()? as i32,
            den: self.interleaved()? as i32,
        })
    }
}
#[repr(C)]
struct Dirac {
    w: u32,
    h: u32,
    chroma: u8,
    interlaced: u8,
    top: u8,
    fps: u8,
    aspect: u8,
    clean: [u16; 4],
    range: u8,
    spec: u8,
    profile: i32,
    level: i32,
    rate: Ratio,
    sar: Ratio,
    pix: i32,
    color_range: i32,
    primaries: i32,
    trc: i32,
    space: i32,
    version: [i32; 2],
    depth: i32,
}
fn dirac(mut b: Bits<'_>) -> Result<Dirac, i32> {
    let version = [b.interleaved()? as i32, b.interleaved()? as i32];
    let profile = b.interleaved()? as i32;
    let level = b.interleaved()? as i32;
    let mut v = *PRESETS.get(b.interleaved()? as usize).ok_or(INVALID)?;
    if b.flag()? {
        v[0] = b.interleaved()?;
        v[1] = b.interleaved()?;
    }
    if b.flag()? {
        v[2] = b.interleaved()?;
    }
    if b.flag()? {
        v[3] = b.interleaved()?;
    }
    if v[2] > 2 || v[3] > 1 || (v[2] != 0 && v[0] % 2 != 0) || (v[2] == 2 && v[1] % 2 != 0) {
        return Err(INVALID);
    }
    if b.flag()? {
        v[5] = b.interleaved()?;
    }
    let rate = if v[5] == 0 {
        b.ratio()?
    } else {
        let &(num, den) = [
            (0, 0),
            (24000, 1001),
            (24, 1),
            (25, 1),
            (30000, 1001),
            (30, 1),
            (50, 1),
            (60000, 1001),
            (60, 1),
            (15000, 1001),
            (25, 2),
        ]
        .get(v[5] as usize)
        .ok_or(INVALID)?;
        Ratio { num, den }
    };
    if b.flag()? {
        v[6] = b.interleaved()?;
    }
    let sar = if v[6] == 0 {
        b.ratio()?
    } else {
        let &(num, den) = [
            (0, 0),
            (1, 1),
            (10, 11),
            (12, 11),
            (40, 33),
            (16, 11),
            (4, 3),
        ]
        .get(v[6] as usize)
        .ok_or(INVALID)?;
        Ratio { num, den }
    };
    if b.flag()? {
        for item in &mut v[7..11] {
            *item = b.interleaved()?;
        }
    }
    if b.flag()? {
        v[11] = b.interleaved()?;
    }
    if !(1..=4).contains(&v[11]) {
        return Err(INVALID);
    }
    let range = v[11].max(2);
    let custom_color = b.flag()?;
    if custom_color {
        v[12] = b.interleaved()?;
    }
    let &(mut primaries, mut space, trc) = [(1, 1, 1), (6, 5, 1), (5, 5, 1), (1, 1, 1), (1, 1, 2)]
        .get(v[12] as usize)
        .ok_or(INVALID)?;
    // 颜色覆盖字段仅出现在显式指定自定义色彩时，由上层传入的预设值不再读位。
    if v[12] == 0 && custom_color {
        if b.flag()? {
            primaries = [1, 6, 5]
                .get(b.interleaved()? as usize)
                .copied()
                .unwrap_or(primaries);
        }
        if b.flag()? {
            space = [1, 5]
                .get(b.interleaved()? as usize)
                .copied()
                .unwrap_or(space);
        }
        if b.flag()? {
            b.interleaved()?;
        }
    }
    if b.interleaved()? != 0 {
        return Err(INVALID);
    }
    Ok(Dirac {
        w: v[0],
        h: v[1],
        chroma: v[2] as u8,
        interlaced: v[3] as u8,
        top: v[4] as u8,
        fps: v[5] as u8,
        aspect: v[6] as u8,
        clean: std::array::from_fn(|i| v[7 + i] as u16),
        range: range as u8,
        spec: v[12] as u8,
        profile,
        level,
        rate,
        sar,
        pix: PIX[v[2] as usize][range as usize - 2],
        color_range: if v[11] == 1 { 2 } else { 1 },
        primaries,
        trc,
        space,
        version,
        depth: 4 + 2 * range as i32,
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_dirac_parse_sequence_header(
    slot: *mut *mut Dirac,
    src: *const u8,
    n: usize,
    _log: *mut c_void,
) -> i32 {
    if slot.is_null() || src.is_null() || n > i32::MAX as usize {
        return EINVAL;
    }
    // SAFETY: 输入借用至解析结束，只有成功时才交付完整分配。
    unsafe {
        match dirac(Bits {
            data: std::slice::from_raw_parts(src, n),
            pos: 0,
        }) {
            Ok(h) => {
                let p = av_mallocz(size_of::<Dirac>()).cast::<Dirac>();
                if p.is_null() {
                    return ENOMEM;
                }
                p.write(h);
                slot.write(p);
                0
            }
            Err(e) => e,
        }
    }
}

const KBPS: [[i32; 15]; 5] = [
    [
        0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
    ],
    [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
    ],
    [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ],
    [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
    ],
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
];
fn mpeg(h: u32) -> Option<[i32; 16]> {
    let field = |pos: u32, mask: u32| ((h >> pos) & mask) as i32;
    let v = field(19, 3);
    let layer = 4 - field(17, 3);
    let idx = field(10, 3);
    let rate = field(12, 15);
    if h >> 21 != 2047 || v == 1 || layer == 4 || idx == 3 || rate == 15 {
        return None;
    }
    let shift = match v {
        3 => 0,
        2 => 1,
        _ => 2,
    };
    let sr = [44100, 48000, 32000][idx as usize] >> shift;
    let lsf = i32::from(shift != 0);
    let bitrate = KBPS[if lsf == 0 {
        layer as usize - 1
    } else if layer == 1 {
        3
    } else {
        4
    }][rate as usize]
        * 1000;
    let pad = field(9, 1);
    let mode = field(6, 3);
    let size = match layer {
        _ if rate == 0 => 0,
        1 => (12 * bitrate / sr + pad) * 4,
        2 => 144 * bitrate / sr + pad,
        _ => 144 * bitrate / (sr << lsf) + pad,
    };
    Some([
        size,
        field(16, 1) ^ 1,
        layer,
        sr,
        idx + 3 * shift,
        bitrate,
        if mode == 3 { 1 } else { 2 },
        mode,
        field(4, 3),
        lsf,
        field(3, 1),
        field(2, 1),
        field(0, 3),
        rate,
        pad,
        field(8, 1),
    ])
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_mpegaudio_decode_header(p: *mut i32, h: u32) -> i32 {
    if p.is_null() {
        return EINVAL;
    }
    let Some(values) = mpeg(h) else { return -1 };
    // SAFETY: 旧版 MPADecodeHeader 只有十个 int，不能覆盖后续私有数据。
    unsafe {
        ptr::copy_nonoverlapping(values.as_ptr(), p, 10);
    }
    i32::from(values[0] == 0)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_mpegaudio_decode_header2(slot: *mut *mut [i32; 16], h: u32) -> i32 {
    if slot.is_null() {
        return EINVAL;
    }
    let Some(values) = mpeg(h) else { return -1 };
    // SAFETY: 新版结构有十六个连续 int，内存由本库分配或复用之前的完整对象。
    unsafe {
        if (*slot).is_null() {
            *slot = av_mallocz(64).cast();
        }
        if (*slot).is_null() {
            return ENOMEM;
        }
        (*slot).write(values);
    }
    i32::from(values[0] == 0)
}
pub(in crate::avformat::decoder) fn aac_info(data: &[u8], p: &mut Parameters) {
    if data.len() > 1 << 20 {
        return;
    }
    let Ok((a, _)) = config(Bits { data, pos: 0 }, true) else {
        return;
    };
    if a[2] <= 0 || a[12] <= 0 {
        return;
    }
    p.format = 8;
    p.profile = if a[10] == 1 {
        28
    } else if a[4] == 1 {
        4
    } else {
        a[0] - 1
    };
    let extension = a[4] == 1 && a[7] > a[2];
    p.sample_rate = if extension { a[7] } else { a[2] };
    p.frame_size = a[12] << u32::from(extension && a[0] != 39);
    if (1..=8).contains(&a[9]) {
        p.ch_layout = audio::layout(if a[10] == 1 { 2 } else { a[9] }, true);
    }
}

fn object(b: &mut Bits<'_>) -> Result<i32, i32> {
    let value = b.read(5)?;
    Ok(if value == 31 { 32 + b.read(6)? } else { value } as i32)
}
fn rate(b: &mut Bits<'_>) -> Result<(i32, i32), i32> {
    let index = b.read(4)?;
    let hz = if index == 15 {
        b.read(24)? as i32
    } else {
        [
            96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
            7350, 0, 0,
        ][index as usize]
    };
    Ok((index as i32, hz))
}
fn config(mut b: Bits<'_>, sync: bool) -> Result<([i32; 13], i32), i32> {
    let mut a = [0; 13];
    a[0] = object(&mut b)?;
    (a[1], a[2]) = rate(&mut b)?;
    a[3] = b.read(4)? as i32;
    a[9] = *[0, 1, 2, 3, 4, 5, 6, 8, 0, 0, 0, 7, 8, 24, 8]
        .get(a[3] as usize)
        .ok_or(INVALID)?;
    a[4] = -1;
    a[10] = -1;
    if a[0] == 5 || a[0] == 29 && (b.peek(3)? & 3 == 0 || b.peek(9)? & 63 != 0) {
        if a[0] == 29 {
            a[10] = 1;
        }
        a[4] = 1;
        a[5] = 5;
        (a[6], a[7]) = rate(&mut b)?;
        a[0] = object(&mut b)?;
        if a[0] == 22 {
            a[8] = b.read(4)? as i32;
        }
    }
    let mut specific = b.pos;
    match a[0] {
        1..=4 | 17 | 23 | 39 => {
            a[11] = b.read(1)? as i32;
            a[12] = (1024 - 64 * a[11]) >> i32::from(a[0] >= 23);
            if a[0] == 39 {
                b.read(3)?;
                a[4] = b.read(1)? as i32;
                if a[4] != 0 {
                    let scale = b.read(1)?;
                    a[5] = 5;
                    a[7] = a[2] << scale;
                    a[12] <<= scale;
                }
            }
        }
        36 => {
            b.read(5)?;
            if b.peek(24)? != 0x414c53 {
                b.read(24)?;
            }
            specific = b.pos;
            if b.read(32)? != 0x414c5300 {
                return Err(INVALID);
            }
            a[2] = b.read(32)? as i32;
            if a[2] <= 0 {
                return Err(INVALID);
            }
            b.read(32)?;
            a[3] = 0;
            a[9] = b.read(16)? as i32 + 1;
        }
        42 => {
            if b.read(5)? == 31 {
                b.read(24)?;
            }
            let idx = b.read(3)?;
            a[11] = i32::from(matches!(idx, 0 | 2));
            a[12] = [768, 1024, 2048, 2048, 4096, 1024, 1024, 1024][idx as usize];
        }
        _ => (),
    }
    if sync && a[5] != 5 && a[0] != 39 {
        while b.pos + 15 < b.data.len() * 8 {
            if b.peek(11)? != 0x2b7 {
                b.pos += 1;
                continue;
            }
            b.read(11)?;
            a[5] = object(&mut b)?;
            if a[5] == 5 {
                a[4] = b.read(1)? as i32;
                if a[4] == 1 {
                    (a[6], a[7]) = rate(&mut b)?;
                    if a[7] == a[2] {
                        a[4] = -1;
                    }
                }
            }
            if b.pos + 11 < b.data.len() * 8 && b.read(11)? == 0x548 {
                a[10] = b.read(1)? as i32;
            }
            break;
        }
    }
    if a[4] == 0 || a[10] == -1 && a[0] != 2 || a[9] > 1 {
        a[10] = 0;
    }
    Ok((a, specific as i32))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_mpeg4audio_get_config2(
    p: *mut [i32; 13],
    data: *const u8,
    n: i32,
    sync: i32,
    _log: *mut c_void,
) -> i32 {
    if p.is_null() || data.is_null() || n <= 0 || n > 1 << 20 {
        return INVALID;
    }
    // SAFETY: MPEG4AudioConfig 是连续十三个 int，完整解析后再写入。
    unsafe {
        match config(
            Bits {
                data: std::slice::from_raw_parts(data, n as usize),
                pos: 0,
            },
            sync != 0,
        ) {
            Ok((cfg, idx)) => {
                p.write(cfg);
                idx
            }
            Err(e) => e,
        }
    }
}

// SPS 的 VUI 中可以直接指定输出重排帧数，缺省时引用图像缓冲取决于级别和宏块网格。
impl Bits<'_> {
    fn ue(&mut self) -> Result<u32, i32> {
        let mut zero = 0;
        while !self.flag()? {
            zero += 1;
            if zero > 31 {
                return Err(INVALID);
            }
        }
        Ok((1u32 << zero) - 1 + self.read(zero)?)
    }
    fn scaling(&mut self, n: usize) -> Result<(), i32> {
        let (mut last, mut next) = (8i64, 8i64);
        for _ in 0..n {
            if next != 0 {
                let code = i64::from(self.ue()?);
                let delta = if code & 1 != 0 {
                    (code + 1) / 2
                } else {
                    -code / 2
                };
                next = (last + delta).rem_euclid(256);
            }
            if next != 0 {
                last = next;
            }
        }
        Ok(())
    }
    fn hrd(&mut self) -> Result<(), i32> {
        let n = self.ue()?;
        if n > 31 {
            return Err(INVALID);
        }
        self.read(8)?;
        for _ in 0..=n {
            self.ue()?;
            self.ue()?;
            self.flag()?;
        }
        self.read(20)?;
        Ok(())
    }
    fn vui(&mut self, p: &mut Parameters) -> Result<Option<i32>, i32> {
        if self.flag()? {
            let idc = self.read(8)? as usize;
            let aspect = if idc == 255 {
                Some((self.read(16)? as i32, self.read(16)? as i32))
            } else {
                [
                    (0, 1),
                    (1, 1),
                    (12, 11),
                    (10, 11),
                    (16, 11),
                    (40, 33),
                    (24, 11),
                    (20, 11),
                    (32, 11),
                    (80, 33),
                    (18, 11),
                    (15, 11),
                    (64, 33),
                    (160, 99),
                    (4, 3),
                    (3, 2),
                    (2, 1),
                ]
                .get(idc)
                .copied()
            };
            if let Some((num, den)) = aspect
                && num > 0
                && den > 0
            {
                p.sample_aspect_ratio = Ratio { num, den };
            }
        }
        if self.flag()? {
            self.flag()?;
        }
        if self.flag()? {
            self.read(3)?;
            p.color_range = 1 + self.read(1)? as i32;
            if self.flag()? {
                p.color_primaries = self.read(8)? as i32;
                p.color_trc = self.read(8)? as i32;
                p.color_space = self.read(8)? as i32;
            }
        }
        if self.flag()? {
            let loc = self.ue()?;
            if loc <= 5 {
                p.chroma_location = loc as i32 + 1;
            }
            self.ue()?;
        }
        if self.flag()? {
            let tick = self.read(32)?;
            let scale = self.read(32)?;
            self.flag()?;
            if tick > 0 && scale > 0 {
                p.framerate =
                    average_rate(scale.into(), i64::from(tick) * 2, Ratio { num: 1, den: 1 });
            }
        }
        let nal = self.flag()?;
        if nal {
            self.hrd()?;
        }
        let vcl = self.flag()?;
        if vcl {
            self.hrd()?;
        }
        if nal || vcl {
            self.flag()?;
        }
        self.flag()?;
        if self.flag()? {
            self.flag()?;
            for _ in 0..4 {
                self.ue()?;
            }
            return Ok(Some(self.ue()?.min(16) as i32));
        }
        Ok(None)
    }
    fn reorder(&mut self, p: &mut Parameters) -> Result<i32, i32> {
        let profile = self.read(8)?;
        let constraints = self.read(8)?;
        let level = self.read(8)?;
        p.profile = profile as i32;
        if profile == 66 && constraints & 64 != 0 {
            p.profile |= 1 << 9;
        }
        if matches!(profile, 110 | 122 | 244) && constraints & 16 != 0 {
            p.profile |= 1 << 11;
        }
        p.level = level as i32;
        p.bits_per_raw_sample = 8;
        let mut chroma = 1;
        self.ue()?;
        if matches!(
            profile,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135 | 144
        ) {
            chroma = self.ue()?;
            if chroma == 3 {
                self.flag()?;
            }
            let depth = self.ue()?;
            if depth > 8 {
                return Err(INVALID);
            }
            p.bits_per_raw_sample = 8 + depth as i32;
            self.ue()?;
            self.flag()?;
            if self.flag()? {
                for i in 0..if chroma == 3 { 12 } else { 8 } {
                    if self.flag()? {
                        self.scaling(if i < 6 { 16 } else { 64 })?;
                    }
                }
            }
        }
        self.ue()?;
        match self.ue()? {
            0 => {
                self.ue()?;
            }
            1 => {
                self.flag()?;
                self.ue()?;
                self.ue()?;
                let n = self.ue()?;
                if n > 255 {
                    return Err(INVALID);
                }
                for _ in 0..n {
                    self.ue()?;
                }
            }
            2 => (),
            _ => return Err(INVALID),
        }
        p.format = match (chroma, p.bits_per_raw_sample) {
            (0, 8) => 8,
            (1, 8) => 0,
            (2, 8) => 4,
            (3, 8) => 5,
            (1, 10) => 62,
            (2, 10) => 64,
            (3, 10) => 68,
            (1, 12) => 123,
            (2, 12) => 127,
            (3, 12) => 131,
            _ => -1,
        };
        if chroma == 1 {
            p.chroma_location = 1;
        }
        let refs = self.ue()?;
        self.flag()?;
        let w = u64::from(self.ue()?) + 1;
        let mut h = u64::from(self.ue()?) + 1;
        if !self.flag()? {
            h *= 2;
            self.flag()?;
        } else {
            p.field_order = 1;
        }
        self.flag()?;
        if self.flag()? {
            for _ in 0..4 {
                self.ue()?;
            }
        }
        if self.flag()?
            && let Some(n) = self.vui(p)?
        {
            p.video_delay = n;
            return Ok(n);
        }
        if refs == 0 {
            return Ok(0);
        }
        let blocks = match level {
            10 => 396,
            11 => 900,
            12 | 13 | 20 => 2376,
            21 => 4752,
            22 | 30 => 8100,
            31 => 18000,
            32 => 20480,
            40 | 41 => 32768,
            42 => 34816,
            50 => 110400,
            51 | 52 => 184320,
            _ => return Ok(15),
        };
        Ok((blocks / w.checked_mul(h).ok_or(INVALID)?).min(15) as i32)
    }
}
pub(in crate::avformat::decoder) fn reorder(data: &[u8]) -> Option<i32> {
    avc_info(data, &mut Parameters::empty())
}
pub(in crate::avformat::decoder) fn avc_info(data: &[u8], p: &mut Parameters) -> Option<i32> {
    let nal = avc::split_annexb(data)
        .into_iter()
        .rev()
        .find(|v| v.first().is_some_and(|x| x & 31 == 7))?;
    if !(2..=65535).contains(&nal.len()) {
        return None;
    }
    let mut rbsp = Vec::new();
    rbsp.try_reserve_exact(nal.len()).ok()?;
    let mut zeros = 0;
    for &b in &nal[1..] {
        if zeros == 2 && b == 3 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    Bits {
        data: &rbsp,
        pos: 0,
    }
    .reorder(p)
    .ok()
}

// slice_type 与 FFmpeg 的 AVPictureType 编号不同。仅读取首宏块地址和切片类型。
pub(in crate::avformat::decoder) fn slice_type(nal: &[u8]) -> Option<i32> {
    let mut b = Bits {
        data: nal.get(1..)?,
        pos: 0,
    };
    b.ue().ok()?;
    let n = b.ue().ok()?;
    (n < 10).then(|| [2, 3, 1, 6, 7][(n % 5) as usize])
}

#[derive(Default)]
pub(in crate::avformat::decoder) struct Recovery {
    pub(in crate::avformat::decoder) frame_bits: u32,
    target: Option<u32>,
    recovered: bool,
}
impl Recovery {
    pub(in crate::avformat::decoder) fn status(&self) -> i32 {
        if self.recovered {
            1
        } else if self.target.is_some() {
            0
        } else {
            -1
        }
    }
    pub(in crate::avformat::decoder) fn slice(&mut self, nal: &[u8], distance: Option<u32>) {
        if nal[0] & 31 == 5 {
            self.recovered = true;
            self.target = None;
            return;
        }
        if self.recovered
            || (distance.is_none() && self.target.is_none())
            || !(4..=16).contains(&self.frame_bits)
        {
            return;
        }
        // 只需前三个指数哥伦布码及 frame_num，最多取头部 64 字节。
        let mut bytes = [0u8; 64];
        let mut n = 0;
        let mut zeros = 0;
        for &v in nal[1..].iter().take(64) {
            if zeros == 2 && v == 3 {
                zeros = 0;
                continue;
            }
            bytes[n] = v;
            n += 1;
            zeros = if v == 0 { zeros + 1 } else { 0 };
        }
        let mut b = Bits {
            data: &bytes[..n],
            pos: 0,
        };
        for _ in 0..3 {
            if b.ue().is_err() {
                return;
            }
        }
        let Ok(frame) = b.read(self.frame_bits as usize) else {
            return;
        };
        let mask = (1u32 << self.frame_bits) - 1;
        if let Some(cnt) = distance
            && self
                .target
                .is_none_or(|prev| prev.wrapping_sub(frame) & mask > cnt)
        {
            self.target = Some(frame.wrapping_add(cnt) & mask);
        }
        if nal[0] & 96 != 0 && self.target == Some(frame) {
            self.recovered = true;
            self.target = None;
        }
    }
}
pub(in crate::avformat::decoder) fn recovery_point(nal: &[u8]) -> Option<u32> {
    if nal.len() > 65535 {
        return None;
    }
    let mut data = Vec::new();
    data.try_reserve_exact(nal.len()).ok()?;
    let mut zeros = 0;
    for &b in &nal[1..] {
        if zeros == 2 && b == 3 {
            zeros = 0;
            continue;
        }
        data.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    let mut pos = 0;
    while pos < data.len() {
        let mut field = || -> Option<usize> {
            let mut value = 0;
            loop {
                let byte = *data.get(pos)?;
                pos += 1;
                value += usize::from(byte);
                if byte != 255 {
                    return Some(value);
                }
            }
        };
        let kind = field()?;
        let size = field()?;
        let payload = data.get(pos..pos + size)?;
        if kind == 6 {
            return Bits {
                data: payload,
                pos: 0,
            }
            .ue()
            .ok();
        }
        pos += size;
    }
    None
}

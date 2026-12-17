// SPDX-License-Identifier: LGPL-2.1-or-later
//! 两类动态 HDR 的 ITU-T T.35 负载。字段的读写顺序共用一个实现。
//! 所有计数在用作数组下标前校验，不预读输入尾部，也不写入不完整的输出。
use super::*;

#[repr(C)]
#[derive(Clone, Copy)]
struct Percent {
    percentage: u8,
    value: Ratio,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Window {
    corners: [Ratio; 4],
    center: [u16; 2],
    angle: u8,
    axes: [u16; 3],
    overlap: i32,
    max: [Ratio; 3],
    average: Ratio,
    count: u8,
    points: [Percent; 15],
    bright: Ratio,
    tone: u8,
    knee: [Ratio; 2],
    num_anchors: u8,
    anchors: [Ratio; 15],
    saturation: u8,
    weight: Ratio,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Peak {
    flag: u8,
    rows: u8,
    cols: u8,
    grid: [[Ratio; 25]; 25],
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Plus {
    country: u8,
    version: u8,
    windows: u8,
    params: [Window; 3],
    luminance: Ratio,
    target: Peak,
    master: Peak,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct App5 {
    version: u8,
    minimum: u8,
    custom: u8,
    adaptive: u8,
    white: u16,
    headroom: u16,
    reference: u8,
    count: u8,
    chromatic: u8,
    common_mixing: u8,
    common_curve: u8,
    chromaticities: [u16; 8],
    headrooms: [u16; 4],
    mixing: [u8; 4],
    has_coeff: [[u8; 6]; 4],
    coeff: [[u16; 6]; 4],
    points: [u8; 4],
    pchip: [u8; 4],
    x: [[u16; 32]; 4],
    y: [[u16; 32]; 4],
    theta: [[u16; 32]; 4],
}
const _: () = {
    assert!(size_of::<Plus>() == 11304);
    assert!(size_of::<Window>() == 428);
    assert!(size_of::<App5>() == 890);
};

const PLUS_MAX: usize = 907;
const SMALL: i32 = -i32::from_le_bytes(*b"BUFS");
struct Bits<'a> {
    input: Option<&'a [u8]>,
    out: [u8; PLUS_MAX],
    offset: usize,
    counting: bool,
}
impl Bits<'_> {
    fn transfer(&mut self, mut value: u32, n: usize) -> Result<u32, i32> {
        if let Some(src) = self.input {
            if self.offset + n > src.len() * 8 {
                return Err(INVALID);
            }
            value = 0;
            for i in self.offset..self.offset + n {
                value = value << 1 | u32::from((src[i / 8] >> (7 - i % 8)) & 1);
            }
        } else {
            if self.offset + n > self.out.len() * 8 || value >> n != 0 {
                return Err(EINVAL);
            }
            for k in 0..n {
                let i = self.offset + k;
                self.out[i / 8] |= (((value >> (n - 1 - k)) & 1) as u8) << (7 - i % 8);
            }
        }
        self.offset += n;
        Ok(value)
    }
    fn field(&mut self, v: &mut u8, n: usize) -> Result<(), i32> {
        *v = self.transfer(u32::from(*v), n)? as u8;
        Ok(())
    }
    fn reserved(&mut self, n: usize) -> Result<(), i32> {
        if self.transfer(0, n)? != 0 {
            return Err(INVALID);
        }
        Ok(())
    }
    fn word(&mut self, v: &mut u16) -> Result<(), i32> {
        *v = self.transfer(u32::from(*v), 16)? as u16;
        Ok(())
    }
    fn words(&mut self, v: &mut [u16]) -> Result<(), i32> {
        for word in v {
            self.word(word)?;
        }
        Ok(())
    }
    fn rational(&mut self, r: &mut Ratio, n: usize, den: i32) -> Result<(), i32> {
        if self.input.is_some() {
            *r = Ratio {
                num: self.transfer(0, n)? as i32,
                den,
            };
        } else {
            let v = if self.counting {
                0
            } else {
                let v = (i64::from(r.num) * i64::from(den))
                    .checked_div(i64::from(r.den))
                    .ok_or(EINVAL)?;
                u32::try_from(v).map_err(|_| EINVAL)?
            };
            self.transfer(v, n)?;
        }
        Ok(())
    }
    fn peak(&mut self, peak: &mut Peak) -> Result<(), i32> {
        self.field(&mut peak.flag, 1)?;
        if peak.flag == 0 {
            return Ok(());
        }
        self.field(&mut peak.rows, 5)?;
        self.field(&mut peak.cols, 5)?;
        if peak.rows > 25 || peak.cols > 25 {
            return Err(if self.input.is_some() {
                INVALID
            } else {
                EINVAL
            });
        }
        if self.input.is_some() && (peak.rows < 2 || peak.cols < 2) {
            return Err(INVALID);
        }
        for row in &mut peak.grid[..peak.rows as usize] {
            for value in &mut row[..peak.cols as usize] {
                self.rational(value, 4, 15)?;
            }
        }
        Ok(())
    }
}
trait Payload: Copy {
    fn transfer(&mut self, b: &mut Bits<'_>) -> Result<(), i32>;
}
impl Payload for Plus {
    fn transfer(&mut self, b: &mut Bits<'_>) -> Result<(), i32> {
        if b.input.is_none() {
            self.version = 1;
        }
        b.field(&mut self.version, 8)?;
        b.field(&mut self.windows, 2)?;
        if self.windows == 0 && b.input.is_some() {
            return Err(INVALID);
        }
        let windows = &mut self.params[..self.windows as usize];
        for w in windows.iter_mut().skip(1) {
            for v in &mut w.corners {
                b.rational(v, 16, 1)?;
            }
            b.words(&mut w.center)?;
            b.field(&mut w.angle, 8)?;
            b.words(&mut w.axes)?;
            w.overlap = b.transfer(w.overlap as u32, 1)? as i32;
        }
        b.rational(&mut self.luminance, 27, 1)?;
        b.peak(&mut self.target)?;
        for w in windows.iter_mut() {
            for v in &mut w.max {
                b.rational(v, 17, 100000)?;
            }
            b.rational(&mut w.average, 17, 100000)?;
            b.field(&mut w.count, 4)?;
            for point in &mut w.points[..w.count as usize] {
                b.field(&mut point.percentage, 7)?;
                b.rational(&mut point.value, 17, 100000)?;
            }
            b.rational(&mut w.bright, 10, 1000)?;
        }
        b.peak(&mut self.master)?;
        for w in windows {
            b.field(&mut w.tone, 1)?;
            if w.tone != 0 {
                for v in &mut w.knee {
                    b.rational(v, 12, 4095)?;
                }
                b.field(&mut w.num_anchors, 4)?;
                for v in &mut w.anchors[..w.num_anchors as usize] {
                    b.rational(v, 10, 1023)?;
                }
            }
            b.field(&mut w.saturation, 1)?;
            if w.saturation != 0 {
                b.rational(&mut w.weight, 6, 8)?;
            }
        }
        Ok(())
    }
}
impl Payload for App5 {
    fn transfer(&mut self, b: &mut Bits<'_>) -> Result<(), i32> {
        if b.input.is_none() && (self.version >= 8 || self.minimum >= 3) {
            return Err(INVALID);
        }
        b.field(&mut self.version, 3)?;
        b.field(&mut self.minimum, 3)?;
        b.reserved(2)?;
        b.field(&mut self.custom, 1)?;
        b.field(&mut self.adaptive, 1)?;
        b.reserved(6)?;
        if self.custom != 0 {
            b.word(&mut self.white)?;
        }
        if self.adaptive == 0 {
            return Ok(());
        }
        b.word(&mut self.headroom)?;
        b.field(&mut self.reference, 1)?;
        if self.reference != 0 {
            return b.reserved(7);
        }
        if self.count > 4 {
            return Err(INVALID);
        }
        b.field(&mut self.count, 3)?;
        if self.count > 4 {
            return Err(INVALID);
        }
        b.field(&mut self.chromatic, 2)?;
        b.field(&mut self.common_mixing, 1)?;
        b.field(&mut self.common_curve, 1)?;
        if self.chromatic == 3 {
            b.words(&mut self.chromaticities)?;
        }
        for i in 0..self.count as usize {
            b.word(&mut self.headrooms[i])?;
            if i == 0 || self.common_mixing == 0 {
                b.field(&mut self.mixing[i], 2)?;
                if self.mixing[i] == 3 {
                    for f in &mut self.has_coeff[i] {
                        b.field(f, 1)?;
                    }
                    for (j, v) in self.coeff[i].iter_mut().enumerate() {
                        if self.has_coeff[i][j] != 0 {
                            b.word(v)?;
                        }
                    }
                } else {
                    b.reserved(6)?;
                }
            } else {
                self.mixing[i] = self.mixing[0];
                self.has_coeff[i] = self.has_coeff[0];
                self.coeff[i] = self.coeff[0];
            }
            if i == 0 || self.common_curve == 0 {
                if self.points[i] > 31 {
                    return Err(INVALID);
                }
                b.field(&mut self.points[i], 5)?;
                b.field(&mut self.pchip[i], 1)?;
                b.reserved(2)?;
                b.words(&mut self.x[i][..=self.points[i] as usize])?;
            } else {
                self.points[i] = self.points[0];
                self.pchip[i] = self.pchip[0];
                self.x[i] = self.x[0];
            }
            b.words(&mut self.y[i][..=self.points[i] as usize])?;
            if self.pchip[i] == 0 {
                b.words(&mut self.theta[i][..=self.points[i] as usize])?;
            }
        }
        Ok(())
    }
}

unsafe fn parse<T: Payload>(out: *mut T, p: *const u8, n: usize, plus: bool) -> i32 {
    if out.is_null() || p.is_null() || n > i32::MAX as usize {
        return EINVAL;
    }
    if n > crate::limits::memory_bytes() / 8 {
        return ENOMEM;
    }
    // SAFETY: 两种负载结构都只含整数和固定数组。调用方在解码期间持有完整输入。
    let (src, mut result) = unsafe { (std::slice::from_raw_parts(p, n), std::mem::zeroed::<T>()) };
    if plus && n > PLUS_MAX && src[PLUS_MAX..].iter().any(|&b| b != 0) {
        return INVALID;
    }
    let mut bits = Bits {
        input: Some(src),
        out: [0; PLUS_MAX],
        offset: 0,
        counting: false,
    };
    if let Err(e) = result.transfer(&mut bits) {
        return e;
    }
    let skip = usize::from(plus);
    // SAFETY: 仅复制完整解析后的类型。HDR10+ 的国家码不属于此负载，保留原首字节。
    unsafe {
        ptr::copy_nonoverlapping(
            ptr::from_ref(&result).cast::<u8>().add(skip),
            out.cast::<u8>().add(skip),
            size_of::<T>() - skip,
        );
    }
    0
}
unsafe fn write<T: Payload>(input: *const T, dst: *mut *mut u8, len: *mut usize) -> i32 {
    // SAFETY: 输入是有效的公开元数据，非空目标槽指向调用方的缓冲指针。
    unsafe {
        if input.is_null() || (len.is_null() && (dst.is_null() || !(*dst).is_null())) {
            return EINVAL;
        }
        let mut item = input.read();
        let mut bits = Bits {
            input: None,
            out: [0; PLUS_MAX],
            offset: 0,
            counting: dst.is_null(),
        };
        if let Err(e) = item.transfer(&mut bits) {
            return e;
        }
        let n = bits.offset.div_ceil(8);
        if !dst.is_null() {
            if (*dst).is_null() {
                *dst = av_mallocz(n).cast();
                if (*dst).is_null() {
                    return ENOMEM;
                }
            } else if *len < n {
                return SMALL;
            }
            ptr::copy_nonoverlapping(bits.out.as_ptr(), *dst, n);
        }
        if !len.is_null() {
            len.write(n);
        }
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_dynamic_hdr_plus_from_t35(out: *mut Plus, p: *const u8, n: usize) -> i32 {
    // SAFETY: 沿用公开函数的有效输入与可写输出契约。
    unsafe { parse(out, p, n, true) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_dynamic_hdr_plus_to_t35(
    p: *const Plus,
    dst: *mut *mut u8,
    n: *mut usize,
) -> i32 {
    // SAFETY: 输出缓冲大小由 n 给出；空缓冲由本库按需分配。
    unsafe { write(p, dst, n) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_dynamic_hdr_smpte2094_app5_from_t35(
    out: *mut App5,
    p: *const u8,
    n: usize,
) -> i32 {
    // SAFETY: 根据同一函数的原始输入输出契约处理 App5。
    unsafe { parse(out, p, n, false) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_dynamic_hdr_smpte2094_app5_to_t35(
    p: *const App5,
    dst: *mut *mut u8,
    n: *mut usize,
) -> i32 {
    // SAFETY: 保留容量查询、写入调用方缓冲和自动分配三种调用模式。
    unsafe { write(p, dst, n) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn truncated_dynamic_payload_does_not_commit_partial_fields() {
        // 多窗口、椭圆、分位数、色调曲线、饱和度由原始 9.1.git 版本编码。
        let data = [
            0x1, 0x80, 0x0, 0x0, 0x0, 0x0, 0x96, 0x0, 0x96, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0,
            0x0, 0x0, 0x0, 0x0, 0x0, 0xf, 0xa2, 0x21, 0x0, 0x89, 0x49, 0x3e, 0x24, 0x9f, 0x12,
            0x4f, 0x89, 0x27, 0xc0, 0xda, 0xab, 0x33, 0x19, 0x12, 0x4f, 0x89, 0x27, 0xc4, 0x93,
            0xe2, 0x49, 0xf0, 0x36, 0xaa, 0xcc, 0xc6, 0x42, 0xff, 0xef, 0xfe, 0x2f, 0xfd, 0xb,
            0xff, 0xbf, 0xf8, 0xbf, 0xf4, 0x0,
        ];
        // SAFETY: 结构体全部字段为整数，输入为完整的栈数组，目标在本测试中独占。
        unsafe {
            let mut plus: Plus = std::mem::zeroed();
            plus.country = 181;
            plus.version = 4;
            for n in 0..data.len() {
                assert!(av_dynamic_hdr_plus_from_t35(&mut plus, data.as_ptr(), n) < 0);
                assert_eq!(plus.version, 4);
            }
            assert_eq!(
                av_dynamic_hdr_plus_from_t35(&mut plus, data.as_ptr(), data.len()),
                0
            );
            assert_eq!((plus.country, plus.version, plus.windows), (181, 1, 2));
            let mut dest = [0u8; 66];
            let mut n = dest.len();
            assert_eq!(
                av_dynamic_hdr_plus_to_t35(&plus, &mut dest.as_mut_ptr(), &mut n),
                0
            );
            assert_eq!(dest, data);
            plus.params[1].num_anchors = 16;
            assert_eq!(
                av_dynamic_hdr_plus_to_t35(&plus, &mut dest.as_mut_ptr(), &mut n),
                EINVAL
            );
        }
    }
}

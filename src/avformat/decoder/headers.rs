// SPDX-License-Identifier: LGPL-2.1-or-later
//! 解析 AAC、AC-3、E-AC-3 和 Vorbis 的包头。只有完整的合法头才会提交输出。
use super::*;
mod ac3;
mod bitstream;
pub(super) use bitstream::{Recovery, aac_info, avc_info, recovery_point, reorder, slice_type};
mod extra;

#[repr(C)]
struct Adts {
    rate: u32,
    samples: u32,
    bitrate: u32,
    no_crc: u8,
    object: u8,
    index: u8,
    channels: u8,
    frames: u8,
    length: u32,
}

fn adts(h: &[u8]) -> Result<Adts, i32> {
    if h[0] != 0xff || h[1] >> 4 != 15 {
        return Err(-0x1030c0a);
    }
    let index = (h[2] >> 2) & 15;
    let Some(&rate) = [
        96000u32, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ]
    .get(index as usize) else {
        return Err(-0x3030c0a);
    };
    let length = (u32::from(h[3] & 3) << 11) | (u32::from(h[4]) << 3) | u32::from(h[5] >> 5);
    if length < 7 {
        return Err(-0x4030c0a);
    }
    let frames = (h[6] & 3) + 1;
    let samples = u32::from(frames) * 1024;
    Ok(Adts {
        rate,
        samples,
        bitrate: length.wrapping_mul(8 * rate) / samples,
        no_crc: h[1] & 1,
        object: (h[2] >> 6) + 1,
        index,
        channels: (h[2] & 1) << 2 | h[3] >> 6,
        frames,
        length,
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_adts_header_parse(
    data: *const u8,
    samples: *mut u32,
    frames: *mut u8,
) -> i32 {
    if data.is_null() || samples.is_null() || frames.is_null() {
        return EINVAL;
    }
    // SAFETY: 本接口要求调用方提供至少七字节，输出只写入两个标量。
    unsafe {
        match adts(std::slice::from_raw_parts(data, 7)) {
            Ok(h) => {
                *samples = h.samples;
                *frames = h.frames;
                0
            }
            Err(e) => e,
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_adts_header_parse(
    slot: *mut *mut Adts,
    data: *const u8,
    n: usize,
) -> i32 {
    if data.is_null() || slot.is_null() || n < 7 {
        return INVALID;
    }
    // SAFETY: 已验证长度。提供已分配的结构时就地更新，否则新建结构归调用方所有。
    unsafe {
        match adts(std::slice::from_raw_parts(data, 7)) {
            Ok(h) => {
                if (*slot).is_null() {
                    *slot = av_mallocz(size_of::<Adts>()).cast();
                }
                if (*slot).is_null() {
                    return ENOMEM;
                }
                (*slot).write(h);
                0
            }
            Err(e) => e,
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_find_start_code(
    mut p: *const u8,
    end: *const u8,
    state: *mut u32,
) -> *const u8 {
    if p.is_null() || end.is_null() || state.is_null() {
        return end;
    }
    // SAFETY: 调用者保证 [p,end) 属于同一个缓冲区，扫描不预取末尾外的字节。
    unsafe {
        while p < end {
            *state = (*state << 8) | u32::from(*p);
            p = p.add(1);
            if *state >> 8 == 1 {
                break;
            }
        }
    }
    p
}

// 兼容旧式大端长度前缀与 Matroska 使用的 Xiph lacing 两种分包方式。
fn xiph(data: &[u8], first: i32) -> Result<[&[u8]; 3], i32> {
    let mut result = [&[][..]; 3];
    let mut pos = 0;
    if data.len() >= 6 && i32::from(u16::from_be_bytes([data[0], data[1]])) == first {
        for out in &mut result {
            let bytes = data.get(pos..pos + 2).ok_or(INVALID)?;
            let size = usize::from(u16::from_be_bytes([bytes[0], bytes[1]]));
            pos += 2;
            *out = data.get(pos..pos + size).ok_or(INVALID)?;
            pos += size;
        }
    } else if data.len() >= 3 && data[0] == 2 {
        pos = 1;
        let mut lens = [0usize; 2];
        for len in &mut lens {
            loop {
                let b = *data.get(pos).ok_or(INVALID)?;
                pos += 1;
                *len += usize::from(b);
                if *len > data.len() {
                    return Err(INVALID);
                }
                if b != 255 {
                    break;
                }
            }
        }
        for (out, n) in result.iter_mut().zip(lens) {
            *out = data.get(pos..pos + n).ok_or(INVALID)?;
            pos += n;
        }
        result[2] = &data[pos..];
    } else {
        return Err(-1);
    }
    Ok(result)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_split_xiph_headers(
    p: *const u8,
    n: i32,
    first: i32,
    starts: *mut *const u8,
    lens: *mut i32,
) -> i32 {
    if p.is_null() || n < 0 || starts.is_null() || lens.is_null() {
        return EINVAL;
    }
    // SAFETY: 输入长度由调用方提供，两个输出数组各有三个元素，结果借用原输入。
    unsafe {
        match xiph(std::slice::from_raw_parts(p, n as usize), first) {
            Ok(parts) => {
                for (i, part) in parts.iter().enumerate() {
                    *starts.add(i) = part.as_ptr();
                    *lens.add(i) = part.len() as i32;
                }
                0
            }
            Err(e) => e,
        }
    }
}

pub(crate) fn unpack_vorbis_xiph(data: &[u8]) -> Option<[&[u8]; 3]> {
    xiph(data, 30).ok()
}

pub(crate) fn pack_vorbis_xiph(headers: [&[u8]; 3]) -> Option<Vec<u8>> {
    let total = 1usize
        .checked_add(headers[0].len() / 255 + 1)?
        .checked_add(headers[1].len() / 255 + 1)?
        .checked_add(headers[0].len())?
        .checked_add(headers[1].len())?
        .checked_add(headers[2].len())?;
    if total > crate::limits::memory_bytes() / 16 {
        return None;
    }
    let mut out = Vec::new();
    out.try_reserve_exact(total).ok()?;
    out.push(2);
    for h in &headers[..2] {
        let mut rem = h.len();
        while rem >= 255 {
            out.push(255);
            rem -= 255;
        }
        out.push(rem as u8);
    }
    for h in headers {
        out.extend_from_slice(h);
    }
    Some(out)
}

#[derive(Clone)]
pub(crate) struct VorbisParser(Vorbis);

impl VorbisParser {
    pub(crate) fn parse(xiph_extradata: &[u8]) -> Option<Self> {
        vorbis(xiph_extradata).map(Self)
    }

    pub(crate) fn reset(&mut self) {
        self.0.prev = self.0.blocks[0];
    }

    pub(crate) fn frame_duration(&mut self, data: &[u8]) -> Option<i32> {
        let &b = data.first()?;
        if b & 1 != 0 {
            return None;
        }
        let s = &mut self.0;
        let mode = usize::from((b >> 1) & s.mask);
        if mode >= s.count {
            return None;
        }
        let long = s.modes[mode];
        let prev = if long == 1 {
            s.blocks[usize::from(b & ((s.mask + 1) << 1) != 0)]
        } else {
            s.prev
        };
        s.prev = s.blocks[long];
        Some((s.prev + prev) / 4)
    }
}

#[derive(Clone)]
struct Vorbis {
    blocks: [i32; 2],
    prev: i32,
    modes: [usize; 64],
    count: usize,
    mask: u8,
}
fn vorbis(data: &[u8]) -> Option<Vorbis> {
    let [id, _, setup] = xiph(data, 30).ok()?;
    if id.len() < 30
        || !id.starts_with(b"\x01vorbis")
        || id[29] & 1 == 0
        || !setup.starts_with(b"\x05vorbis")
    {
        return None;
    }
    let blocks = [1 << (id[28] & 15), 1 << (id[28] >> 4)];
    // 从末尾的 framing 位倒推 mode 记录，每项包含 mapping、transform、window、blockflag。
    // 不复制或反转整个 setup 包，始终只保留最多 64 个模式。
    let bit = |idx: usize| (setup[idx / 8] >> (idx % 8)) & 1;
    let bits = |i: usize, n: usize| {
        (i..i + n)
            .rev()
            .fold(0u32, |v, j| (v << 1) | u32::from(bit(j)))
    };
    let mut end = (97..setup.len() * 8).rev().find(|&i| bit(i) == 1)?;
    let mut reverse = [0usize; 64];
    let mut count = 0usize;
    for (i, flag) in reverse.iter_mut().enumerate() {
        if end < 97 || bits(end - 8, 8) > 63 || bits(end - 40, 32) != 0 {
            break;
        }
        end -= 41;
        *flag = usize::from(bit(end));
        if bits(end - 6, 6) as usize == i {
            count = i + 1;
        }
    }
    if count == 0 {
        return None;
    }
    reverse[..count].reverse();
    Some(Vorbis {
        blocks,
        prev: blocks[reverse[0]],
        modes: reverse,
        count,
        mask: (count.next_power_of_two() - 1) as u8,
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_vorbis_parse_init(p: *const u8, n: i32) -> *mut Vorbis {
    if p.is_null() || n <= 0 || n as usize > crate::limits::memory_bytes() / 8 {
        return null_mut();
    }
    // SAFETY: 输入长度受限，只在返回前借用；输出包含纯数值，无外部指针。
    unsafe {
        let Some(state) = vorbis(std::slice::from_raw_parts(p, n as usize)) else {
            return null_mut();
        };
        let out = av_mallocz(size_of::<Vorbis>()).cast::<Vorbis>();
        if !out.is_null() {
            out.write(state);
        }
        out
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_vorbis_parse_frame_flags(
    ctx: *mut Vorbis,
    p: *const u8,
    n: i32,
    flags: *mut i32,
) -> i32 {
    if n <= 0 {
        return 0;
    }
    // SAFETY: 上下文由本模块独占分配，非空包只需读取首字节，可选输出按位更新。
    unsafe {
        let (Some(s), Some(&b)) = (ctx.as_mut(), p.as_ref()) else {
            return EINVAL;
        };
        if b & 1 != 0 {
            let Some(f) = flags.as_mut() else {
                return INVALID;
            };
            *f |= match b {
                1 => 1,
                3 => 2,
                5 => 4,
                _ => 0,
            };
            return 0;
        }
        let mode = usize::from((b >> 1) & s.mask);
        if mode >= s.count {
            return INVALID;
        }
        let long = s.modes[mode];
        let prev = if long == 1 {
            s.blocks[usize::from(b & ((s.mask + 1) << 1) != 0)]
        } else {
            s.prev
        };
        s.prev = s.blocks[long];
        (s.prev + prev) / 4
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_vorbis_parse_frame(ctx: *mut Vorbis, p: *const u8, n: i32) -> i32 {
    // SAFETY: 与带标志位版本共享输入契约，空标志指针表示拒绝头部包。
    unsafe { av_vorbis_parse_frame_flags(ctx, p, n, null_mut()) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_vorbis_parse_reset(ctx: *mut Vorbis) {
    // SAFETY: 调用者独占有效的解析器状态。
    if let Some(s) = unsafe { ctx.as_mut() } {
        s.prev = s.blocks[0];
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_vorbis_parse_free(slot: *mut *mut Vorbis) {
    // SAFETY: 该状态仅含数值字段，释放时清空调用方指针。
    if let Some(p) = unsafe { slot.as_mut() } {
        // SAFETY: 对应初始化函数中的 av_mallocz 分配。
        unsafe {
            av_free((*p).cast());
        }
        *p = null_mut();
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later
//! SMPTE 436M 的 ANC 行封装，291M 的 8 位辅助数据和 CTA-708 字幕提取。
//! 协议字段为大端，所有包长校验必须在构造切片或移动迭代器之前完成。
use super::*;

const SMALL: i32 = -i32::from_le_bytes(*b"BUFS");
const PATCH: i32 = -i32::from_le_bytes(*b"PAWE");
const CAP: usize = 348;

#[repr(C)]
struct Anc {
    did: u8,
    sdid: u8,
    count: u8,
    data: [u8; 255],
    checksum: u8,
}
#[repr(C)]
struct Coded {
    line: u16,
    wrapping: i32,
    coding: i32,
    count: u16,
    len: u32,
    data: [u8; CAP],
}
#[repr(C)]
struct Iter {
    left: u16,
    bytes: i32,
    data: *const u8,
}

#[unsafe(no_mangle)]
extern "C" fn av_smpte_436m_coded_anc_payload_size(coding: i32, count: u16) -> i32 {
    if count > 259 {
        return INVALID;
    }
    let n = i32::from(count);
    match coding {
        4..=6 | 10..=12 => (n + 3) & !3,
        7..=9 => 4 * ((n + 2) / 3),
        _ => INVALID,
    }
}

impl Coded {
    fn valid(&self) -> bool {
        let needed = av_smpte_436m_coded_anc_payload_size(self.coding, self.count);
        matches!(self.wrapping,1..=4|17..=20)
            && needed >= 0
            && (needed as u32..=CAP as u32).contains(&self.len)
    }
    fn write(&self, out: &mut [u8]) {
        out[..2].copy_from_slice(&self.line.to_be_bytes());
        out[2] = self.wrapping as u8;
        out[3] = self.coding as u8;
        out[4..6].copy_from_slice(&self.count.to_be_bytes());
        out[6..10].copy_from_slice(&self.len.to_be_bytes());
        out[10..14].copy_from_slice(&1u32.to_be_bytes());
        out[14..].copy_from_slice(&self.data[..self.len as usize]);
    }
    fn read(data: &[u8]) -> Result<Self, i32> {
        let (h, payload) = data.split_at_checked(14).ok_or(INVALID)?;
        let len = u32::from_be_bytes([h[6], h[7], h[8], h[9]]);
        if len as usize > CAP || len as usize > payload.len() || h[10..] != [0, 0, 0, 1] {
            return Err(INVALID);
        }
        let mut entry = Self {
            line: u16::from_be_bytes([h[0], h[1]]),
            wrapping: h[2].into(),
            coding: h[3].into(),
            count: u16::from_be_bytes([h[4], h[5]]),
            len,
            data: [0; CAP],
        };
        if !entry.valid() {
            return Err(INVALID);
        }
        entry.data[..len as usize].copy_from_slice(&payload[..len as usize]);
        Ok(entry)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_smpte_436m_coded_anc_validate(anc: *const Coded) -> i32 {
    // SAFETY: 非空输入指向调用者持有的完整辅助数据结构。
    if unsafe { anc.as_ref() }.is_some_and(Coded::valid) {
        0
    } else {
        INVALID
    }
}

unsafe fn entries<'a>(p: *const Coded, count: i32) -> Result<&'a [Coded], i32> {
    if count == 0 {
        return Ok(&[]);
    }
    if p.is_null() || !(1..=65535).contains(&count) {
        return Err(INVALID);
    }
    // SAFETY: 调用者提供 count 个可读结构，返回切片仅在本次编码中借用。
    let data = unsafe { std::slice::from_raw_parts(p, count as usize) };
    if data.iter().any(|a| a.len as usize > CAP) {
        return Err(INVALID);
    }
    Ok(data)
}
fn encode_lines(lines: &[Coded], out: &mut [u8]) {
    let mut pos = 0;
    for e in lines {
        let end = pos + 14 + e.len as usize;
        e.write(&mut out[pos..end]);
        pos = end;
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_smpte_436m_anc_encode(
    out: *mut u8,
    size: i32,
    count: i32,
    p: *const Coded,
) -> i32 {
    if size < 0 {
        return INVALID;
    }
    // SAFETY: 先验证输入条目数与每行长度，空输出只计算容量。
    unsafe {
        let Ok(data) = entries(p, count) else {
            return INVALID;
        };
        let n = 2 + data.iter().map(|e| 14 + e.len as usize).sum::<usize>();
        if !out.is_null() {
            if n > size as usize {
                return SMALL;
            }
            let out = std::slice::from_raw_parts_mut(out, n);
            out[..2].copy_from_slice(&(count as u16).to_be_bytes());
            encode_lines(data, &mut out[2..]);
        }
        n as i32
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_smpte_436m_anc_append(
    pkt: *mut Packet,
    count: i32,
    p: *const Coded,
) -> i32 {
    // SAFETY: 输入结构和目标包不重叠，扩容成功前不修改原包。
    unsafe {
        let Some(packet) = pkt.as_mut() else {
            return EINVAL;
        };
        let Ok(data) = entries(p, count) else {
            return INVALID;
        };
        let n = data.iter().map(|e| 14 + e.len as usize).sum::<usize>();
        if device_buffer(packet.buf) {
            return ENOSYS;
        }
        let (old, pos) = match packet.size {
            0 => (0, 2),
            2.. if !packet.data.is_null() => (
                i32::from(u16::from_be_bytes([*packet.data, *packet.data.add(1)])),
                packet.size as usize,
            ),
            _ => return INVALID,
        };
        if old + count > 65535 {
            return INVALID;
        }
        let status = packet::av_grow_packet(packet, (pos + n - packet.size as usize) as i32);
        if status < 0 {
            return status;
        }
        let out = std::slice::from_raw_parts_mut(packet.data, pos + n);
        out[..2].copy_from_slice(&((old + count) as u16).to_be_bytes());
        encode_lines(data, &mut out[pos..]);
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_smpte_436m_anc_iter_init(
    iter: *mut Iter,
    data: *const u8,
    len: i32,
) -> i32 {
    if len < 2 || iter.is_null() || data.is_null() {
        return INVALID;
    }
    // SAFETY: 已检查至少有两个计数字节，迭代器只借用输入。
    unsafe {
        let left = u16::from_be_bytes([*data, *data.add(1)]);
        if i32::from(left) > len - 2 {
            return INVALID;
        }
        iter.write(Iter {
            left,
            bytes: len - 2,
            data: data.add(2),
        });
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_smpte_436m_anc_iter_next(iter: *mut Iter, out: *mut Coded) -> i32 {
    // SAFETY: 调用者保证原输入仍有效，成功时按已校验的完整长度前移，损坏时终止迭代。
    unsafe {
        let Some(i) = iter.as_mut() else {
            return EINVAL;
        };
        if i.left == 0 {
            return EOF;
        }
        if i.bytes < 0 || i.data.is_null() || out.is_null() {
            return EINVAL;
        }
        let Ok(item) = Coded::read(std::slice::from_raw_parts(i.data, i.bytes as usize)) else {
            i.left = 0;
            return INVALID;
        };
        let n = 14 + item.len as usize;
        i.left -= 1;
        i.bytes -= n as i32;
        i.data = i.data.add(n);
        out.write(item);
        0
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_smpte_291m_anc_8bit_fill_checksum(p: *mut Anc) {
    // SAFETY: 数据计数为 8 位，始终小于等于数组容量。
    if let Some(a) = unsafe { p.as_mut() } {
        let head = a.did.wrapping_add(a.sdid).wrapping_add(a.count);
        a.checksum = a.data[..a.count as usize]
            .iter()
            .copied()
            .fold(head, u8::wrapping_add);
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_smpte_291m_anc_8bit_get_sample_count(
    p: *const Anc,
    coding: i32,
    _log: *mut c_void,
) -> i32 {
    // SAFETY: 调用者提供有效的 ANC 数据。
    let Some(a) = (unsafe { p.as_ref() }) else {
        return EINVAL;
    };
    match coding {
        4..=6 | 10..=12 => 3 + i32::from(a.count),
        7..=9 => PATCH,
        _ => INVALID,
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_smpte_291m_anc_8bit_encode(
    out: *mut Coded,
    line: u16,
    wrapping: i32,
    coding: i32,
    p: *const Anc,
    log: *mut c_void,
) -> i32 {
    if out.is_null() {
        return EINVAL;
    }
    // SAFETY: 所有长度均由 8 位计数推导，目标为调用方可写的完整结构。
    unsafe {
        let n = av_smpte_291m_anc_8bit_get_sample_count(p, coding, log);
        if n < 0 {
            return n;
        }
        let a = &*p;
        let mut data = [0; CAP];
        data[..3].copy_from_slice(&[a.did, a.sdid, a.count]);
        data[3..n as usize].copy_from_slice(&a.data[..a.count as usize]);
        out.write(Coded {
            line,
            wrapping,
            coding,
            count: n as u16,
            len: ((n + 3) & !3) as u32,
            data,
        });
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_smpte_291m_anc_8bit_decode(
    out: *mut Anc,
    coding: i32,
    count: u16,
    p: *const u8,
    _log: *mut c_void,
) -> i32 {
    if matches!(coding, 7..=9) {
        return PATCH;
    }
    if !matches!(coding,4..=6|10..=12) || count < 3 || out.is_null() || p.is_null() {
        return INVALID;
    }
    // SAFETY: 先读取三个首字节，检查长度后才拷贝后续有效载荷。
    unsafe {
        let bytes = std::slice::from_raw_parts(p, count as usize);
        let len = bytes[2] as usize;
        if len + 3 > bytes.len() {
            return INVALID;
        }
        let mut data = [0; 255];
        data[..len].copy_from_slice(&bytes[3..3 + len]);
        out.write(Anc {
            did: bytes[0],
            sdid: bytes[1],
            count: bytes[2],
            data,
            checksum: 0,
        });
        av_smpte_291m_anc_8bit_fill_checksum(out);
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_smpte_291m_anc_8bit_extract_cta_708(
    p: *const Anc,
    out: *mut u8,
    _log: *mut c_void,
) -> i32 {
    // SAFETY: 输入结构由调用方持有，有效字节由 8 位计数指定。
    let Some(a) = (unsafe { p.as_ref() }) else {
        return EINVAL;
    };
    if (a.did, a.sdid) != (0x61, 1) {
        return AGAIN;
    }
    let data = &a.data[..a.count as usize];
    if !data.starts_with(&[0x96, 0x69]) {
        return INVALID;
    }
    let index = if data.get(7) == Some(&0x71) { 12 } else { 7 };
    if data.get(index) != Some(&0x72) {
        return AGAIN;
    }
    let Some(&n) = data.get(index + 1) else {
        return INVALID;
    };
    let n = usize::from(n & 31);
    let Some(payload) = data.get(index + 2..index + 2 + 3 * n) else {
        return INVALID;
    };
    if !out.is_null() {
        // SAFETY: 调用方先以空输出查询数量或提供足够的三字节字幕组空间。
        unsafe { ptr::copy_nonoverlapping(payload.as_ptr(), out, payload.len()) }
    }
    n as i32
}

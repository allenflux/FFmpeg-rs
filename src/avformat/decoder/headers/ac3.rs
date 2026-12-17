// SPDX-License-Identifier: LGPL-2.1-or-later
//! AC-3 和 E-AC-3 的同步及比特流信息。只读头字段，解码音频块仍由各自后端处理。
use super::bitstream::Bits;
use super::*;

#[repr(C)]
#[derive(Default)]
struct Ac3 {
    sync: u16,
    crc: u16,
    sr_code: u8,
    bsid: u8,
    mode: u8,
    channel_mode: u8,
    lfe: u8,
    frame_type: u8,
    substream: i32,
    center: i32,
    surround: i32,
    has_map: u8,
    map: u16,
    blocks: i32,
    dolby: i32,
    shift: u8,
    rate: u16,
    bitrate: u32,
    channels: u8,
    size: u16,
    layout: u64,
    code: i8,
    dialog: [i8; 2],
    compression: [u8; 2],
    dynamic: [u8; 2],
    center_ltrt: u8,
    surround_ltrt: u8,
    headphones: u8,
    surround_ex: u8,
    lfe_mix: u8,
    lfe_level: u8,
    downmix: u8,
    extension: u8,
    complexity: u8,
}
impl Bits<'_> {
    fn take(&mut self, n: usize) -> Result<u8, i32> {
        self.read(n).map(|v| v as u8)
    }
    fn skip_if(&mut self, n: usize) -> Result<(), i32> {
        if self.flag()? {
            self.read(n)?;
        }
        Ok(())
    }
}
impl Ac3 {
    fn programs(&self) -> usize {
        if self.channel_mode == 0 { 2 } else { 1 }
    }
    fn volume(&mut self, b: &mut Bits<'_>, extra: bool) -> Result<(), i32> {
        for i in 0..self.programs() {
            self.dialog[i] = -(b.read(5)? as i8);
            self.compression[i] = b.take(1)?;
            if self.compression[i] != 0 {
                self.dynamic[i] = b.take(8)?;
            }
            if extra {
                b.skip_if(8)?;
                b.skip_if(7)?;
            }
        }
        Ok(())
    }
    fn additional(&mut self, b: &mut Bits<'_>, enhanced: bool) -> Result<(), i32> {
        if b.flag()? {
            let n = b.read(6)? + 1;
            let first = b.take(8)?;
            if enhanced {
                self.extension = first & 1;
            }
            if self.extension != 0 {
                self.complexity = b.take(8)?;
            }
            let rest = n.saturating_sub(1 + u32::from(self.extension));
            b.pos += rest as usize * 8;
            if b.pos > b.data.len() * 8 {
                return Err(INVALID);
            }
        }
        Ok(())
    }
    fn normal(&mut self, b: &mut Bits<'_>) -> Result<(), i32> {
        self.crc = b.read(16)? as u16;
        self.sr_code = b.take(2)?;
        let code = b.take(6)?;
        self.code = (code >> 1) as i8;
        let kbps = *[
            32u32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576,
            640,
        ]
        .get(self.code as usize)
        .ok_or(INVALID)?;
        self.size = match self.sr_code {
            0 => kbps * 4,
            1 => 2 * (kbps * 320 / 147 + u32::from(code & 1)),
            2 => kbps * 6,
            _ => return Err(INVALID),
        } as u16;
        self.frame_type = 2;
        self.shift = self.bsid.saturating_sub(8);
        self.rate = [48000u16, 44100, 32000][self.sr_code as usize] >> self.shift;
        self.bitrate = (kbps * 1000) >> self.shift;
        b.read(5)?;
        self.mode = b.take(3)?;
        self.channel_mode = b.take(3)?;
        if self.channel_mode == 2 {
            self.dolby = b.read(2)? as i32;
        } else {
            if self.channel_mode & 1 != 0 && self.channel_mode != 1 {
                self.center = [4, 5, 6, 5][b.read(2)? as usize];
            }
            if self.channel_mode & 4 != 0 {
                self.surround = [4, 6, 7, 6][b.read(2)? as usize];
            }
        }
        self.lfe = b.take(1)?;
        self.volume(b, true)?;
        b.read(2)?;
        if self.bsid == 6 {
            if b.flag()? {
                self.downmix = b.take(2)?;
                self.center_ltrt = b.take(3)?;
                self.surround_ltrt = b.take(3)?.max(3);
                self.center = b.read(3)? as i32;
                self.surround = b.read(3)?.max(3) as i32;
            }
            if b.flag()? {
                self.surround_ex = b.take(2)?;
                self.headphones = b.take(2)?;
                b.read(10)?;
            }
        } else {
            b.skip_if(14)?;
            b.skip_if(14)?;
        }
        self.additional(b, false)
    }
    fn mixing(&mut self, b: &mut Bits<'_>) -> Result<(), i32> {
        if self.channel_mode > 2 {
            self.downmix = b.take(2)?;
            if self.channel_mode & 1 != 0 {
                self.center_ltrt = b.take(3)?;
                self.center = b.read(3)? as i32;
            }
            if self.channel_mode & 4 != 0 {
                self.surround_ltrt = b.take(3)?.max(3);
                self.surround = b.read(3)?.max(3) as i32;
            }
        }
        if self.lfe != 0 {
            self.lfe_mix = b.take(1)?;
            if self.lfe_mix != 0 {
                self.lfe_level = b.take(5)?;
            }
        }
        if self.frame_type == 0 {
            for _ in 0..=self.programs() {
                b.skip_if(6)?;
            }
            match b.read(2)? {
                1 => {
                    b.read(5)?;
                }
                2 => {
                    b.read(12)?;
                }
                3 => {
                    let n = b.read(5)?;
                    b.pos += (n as usize + 2) * 8;
                }
                _ => (),
            }
            if self.channel_mode < 2 {
                for _ in 0..self.programs() {
                    b.skip_if(14)?;
                }
            }
            if b.flag()? {
                for _ in 0..self.blocks {
                    if self.blocks == 1 || b.flag()? {
                        b.read(5)?;
                    }
                }
            }
        }
        Ok(())
    }
    fn enhanced(&mut self, b: &mut Bits<'_>) -> Result<(), i32> {
        self.frame_type = b.take(2)?;
        self.substream = b.read(3)? as i32;
        self.size = (b.read(11)? as u16 + 1) * 2;
        if self.frame_type == 3 || self.substream != 0 || self.size < 7 {
            return Err(INVALID);
        }
        self.sr_code = b.take(2)?;
        let index = b.read(2)? as usize;
        self.rate = if self.sr_code == 3 {
            self.shift = 1;
            *[24000, 22050, 16000].get(index).ok_or(INVALID)?
        } else {
            self.blocks = [1, 2, 3, 6][index];
            [48000, 44100, 32000][self.sr_code as usize]
        };
        self.channel_mode = b.take(3)?;
        self.lfe = b.take(1)?;
        self.bitrate = u32::from(self.size) * 8 * u32::from(self.rate) / (self.blocks as u32 * 256);
        b.read(5)?;
        self.volume(b, false)?;
        if self.frame_type == 1 {
            self.has_map = b.take(1)?;
            if self.has_map != 0 {
                self.map = b.read(16)? as u16;
                // 有六种声道位置表示一对声道，同时计入声道总数。
                if self.map.count_ones() + (self.map & 0x0674).count_ones() > 16 {
                    return Err(INVALID);
                }
            }
        }
        if b.flag()? {
            self.mixing(b)?;
        }
        if b.flag()? {
            self.mode = b.take(3)?;
            b.read(2)?;
            if self.channel_mode == 2 {
                self.dolby = b.read(2)? as i32;
                self.headphones = b.take(2)?;
            }
            if self.channel_mode >= 6 {
                self.surround_ex = b.take(2)?;
            }
            for _ in 0..self.programs() {
                b.skip_if(8)?;
            }
            if self.sr_code != 3 {
                b.read(1)?;
            }
        }
        if self.frame_type == 0 && self.blocks != 6 {
            b.read(1)?;
        }
        if self.frame_type == 2 && (self.blocks == 6 || b.flag()?) {
            b.read(6)?;
        }
        self.additional(b, true)
    }
}
fn parse(data: &[u8]) -> Result<(Ac3, i32), i32> {
    if data.len() < 7 || !data.starts_with(&[11, 119]) {
        return Err(INVALID);
    }
    // 9.1 解析器允许以七字节最小头查询。仅复制固定长度的可选字段区，并显式补零。
    let mut tail = [0u8; 256];
    let n = tail.len().min(data.len());
    tail[..n].copy_from_slice(&data[..n]);
    let mut b = Bits {
        data: &tail,
        pos: 16,
    };
    let mut h = Ac3 {
        sync: 0xb77,
        bsid: data[5] >> 3,
        blocks: 6,
        code: -1,
        center: 5,
        surround: 6,
        ..Default::default()
    };
    match h.bsid {
        0..=10 => h.normal(&mut b)?,
        11..=16 => h.enhanced(&mut b)?,
        _ => return Err(INVALID),
    }
    h.layout =
        [3, 4, 3, 7, 259, 263, 1539, 1543][h.channel_mode as usize] | (u64::from(h.lfe) << 3);
    h.channels = h.layout.count_ones() as u8;
    Ok((h, b.pos as i32))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_ac3_parse_header(slot: *mut *mut Ac3, p: *const u8, n: usize) -> i32 {
    if slot.is_null() || p.is_null() || n > i32::MAX as usize {
        return EINVAL;
    }
    // SAFETY: 旧指针为空时分配一次，后续调用原地更新；错误时外层分配归调用者释放。
    unsafe {
        if (*slot).is_null() {
            *slot = av_mallocz(size_of::<Ac3>()).cast();
        }
        if (*slot).is_null() {
            return ENOMEM;
        }
        match parse(std::slice::from_raw_parts(p, n)) {
            Ok((h, bits)) => {
                (*slot).write(h);
                bits
            }
            Err(e) => e,
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_ac3_parse_header(
    p: *const u8,
    n: usize,
    id: *mut u8,
    size: *mut u16,
) -> i32 {
    if p.is_null() || id.is_null() || size.is_null() {
        return INVALID;
    }
    // SAFETY: 与原公有解析器一样只读取前 32 字节，两个标量输出在校验后写入。
    unsafe {
        match parse(std::slice::from_raw_parts(p, n.min(32))) {
            Ok((h, _)) => {
                id.write(h.bsid);
                size.write(h.size);
                0
            }
            Err(e) => e,
        }
    }
}

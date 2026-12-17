//! 容器缺少像素宽高比或色彩描述时，读取 H.264 SPS 中的 VUI。
//! 不按码流声明的长度分配内存，异常、未知或截断字段保持未指定。
use rff_core::{CodecId, ColorRange};
use rff_format::{Stream, avc};

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}
impl Bits<'_> {
    fn read(&mut self, n: usize) -> Option<u32> {
        if n > 32 {
            return None;
        }
        let mut value = 0u32;
        for _ in 0..n {
            let bit = (*self.data.get(self.pos / 8)? >> (7 - self.pos % 8)) & 1;
            self.pos += 1;
            value = (value << 1) | u32::from(bit);
        }
        Some(value)
    }
    fn flag(&mut self) -> Option<bool> {
        Some(self.read(1)? != 0)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 30 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.read(zeros)?)
    }
    fn scaling(&mut self, n: usize) -> Option<()> {
        let mut previous = 8i64;
        let mut next = previous;
        for _ in 0..n {
            if next != 0 {
                let v = i64::from(self.ue()?);
                let delta = if v & 1 == 0 { -v / 2 } else { (v + 1) / 2 };
                next = (previous + delta).rem_euclid(256);
                if next != 0 {
                    previous = next;
                }
            }
        }
        Some(())
    }
    fn skip_header(&mut self) -> Option<()> {
        let profile = self.read(8)?;
        self.read(16)?;
        self.ue()?;
        if matches!(
            profile,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
        ) {
            let chroma = self.ue()?;
            if chroma > 3 {
                return None;
            }
            if chroma == 3 {
                self.flag()?;
            }
            self.ue()?;
            self.ue()?;
            self.flag()?;
            if self.flag()? {
                let count = if chroma == 3 { 12 } else { 8 };
                for i in 0..count {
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
                let count = self.ue()?;
                if count > 255 {
                    return None;
                }
                for _ in 0..count {
                    self.ue()?;
                }
            }
            2 => {}
            _ => return None,
        }
        self.ue()?;
        self.flag()?;
        self.ue()?;
        self.ue()?;
        if !self.flag()? {
            self.flag()?;
        }
        self.flag()?;
        if self.flag()? {
            for _ in 0..4 {
                self.ue()?;
            }
        }
        self.flag()?.then_some(())
    }
}

fn parse(s: &mut Stream, nal: &[u8]) -> Option<()> {
    if nal.len() > 4096 || nal.first()? & 31 != 7 {
        return None;
    }
    let mut rbsp = [0u8; 4096];
    let mut count = 0usize;
    let mut zeros = 0;
    for &b in &nal[1..] {
        if b == 3 && zeros >= 2 {
            zeros = 0;
            continue;
        }
        rbsp[count] = b;
        count += 1;
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    let mut bits = Bits {
        data: &rbsp[..count],
        pos: 0,
    };
    bits.skip_header()?;
    if bits.flag()? {
        const SAR: [(u32, u32); 17] = [
            (0, 0),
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
        ];
        let id = bits.read(8)? as usize;
        let ratio = if id == 255 {
            (bits.read(16)?, bits.read(16)?)
        } else {
            *SAR.get(id)?
        };
        if s.pixel_aspect.is_none() && ratio.0 > 0 && ratio.1 > 0 {
            s.pixel_aspect = Some(ratio);
        }
    }
    if bits.flag()? {
        bits.flag()?;
    }
    if bits.flag()? {
        bits.read(3)?;
        let full = bits.flag()?;
        if s.color_range == ColorRange::Unspecified {
            s.color_range = if full {
                ColorRange::Full
            } else {
                ColorRange::Limited
            };
        }
        if bits.flag()? {
            let (p, t, m) = (
                bits.read(8)? as u16,
                bits.read(8)? as u16,
                bits.read(8)? as u16,
            );
            if s.color.primaries == 2 {
                s.color.primaries = p;
            }
            if s.color.transfer == 2 {
                s.color.transfer = t;
            }
            if s.color.matrix == 2 {
                s.color.matrix = m;
            }
        }
    }
    Some(())
}

pub(super) fn enrich(stream: &mut Stream, header: &[u8]) {
    if stream.codec_id != CodecId::H264 || stream.extradata.len() > 1 << 20 {
        return;
    }
    let avcc = if stream.extradata.first() == Some(&1) {
        avc::parse_avcc(&stream.extradata)
    } else {
        None
    };
    let data = avcc
        .as_ref()
        .map_or(stream.extradata.as_slice(), |c| c.headers_annexb.as_slice());
    let Some(nal) = avc::find_sps_annexb(data).or_else(|| avc::find_sps_annexb(header)) else {
        return;
    };
    if nal.len() > 4096 {
        return;
    }
    let nal = nal.to_owned();
    if (stream.width == 0 || stream.height == 0)
        && let Some((w, h)) = avc::sps_dimensions(&nal)
    {
        stream.width = w;
        stream.height = h;
    }
    let _ = parse(stream, &nal);
}

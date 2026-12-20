//! 低位优先的零游程、截断二进制残差和混合码率控制。
//! 参考 FFmpeg libavcodec/wavpack.c、wavpack.h（LGPL-2.1-or-later）。
use std::sync::LazyLock;

pub(super) struct Bits<'a> {
    pub buf: &'a [u8],
    pub pos: usize,
}
impl Bits<'_> {
    pub fn read(&mut self, n: u32) -> Option<u32> {
        if n > 32 || self.pos + n as usize > self.buf.len() * 8 {
            return None;
        }
        let start = self.pos / 8;
        let off = self.pos & 7;
        self.pos += n as usize;
        let src = self.buf.get(start..)?;
        let mut bytes = [0; 8];
        let take = src.len().min(bytes.len());
        bytes[..take].copy_from_slice(&src[..take]);
        Some(((u64::from_le_bytes(bytes) >> off) & ((1u64 << n) - 1)) as u32)
    }
    fn unary(&mut self) -> Option<u32> {
        for n in 0..=32 {
            if self.read(1)? == 0 {
                return Some(n);
            }
        }
        None
    }
    fn extended(&mut self) -> Option<u32> {
        match self.unary()? {
            v @ 0..=1 => Some(v),
            n @ 2..=31 => Some((1 << (n - 1)) | self.read(n - 1)?),
            _ => None,
        }
    }
    fn tail(&mut self, range: u32) -> Option<u32> {
        if range == 0 {
            return Some(0);
        }
        let n = range.ilog2();
        let cut = ((2u64 << n) - 1 - u64::from(range)) as u32;
        let low = self.read(n)?;
        if low < cut {
            Some(low)
        } else {
            Some(2 * low - cut + self.read(1)?)
        }
    }
}

// 以八位小数生成量化表。每个块和声道共用，逐样本更新只查表。
pub(super) fn exp(v: i32) -> Option<i32> {
    static EXP: LazyLock<[i32; 256]> =
        LazyLock::new(|| std::array::from_fn(|i| ((i as f64 / 256.).exp2() * 256.).round() as i32));
    let a = v.unsigned_abs();
    let m = EXP[(a & 255) as usize];
    let n = a >> 8;
    let x = match n {
        0..=9 => m >> (9 - n),
        10..=31 => m << (n - 9),
        _ => return None,
    };
    Some(if v < 0 { -x } else { x })
}
fn log(v: u32) -> i32 {
    static LOG: LazyLock<[i32; 256]> = LazyLock::new(|| {
        std::array::from_fn(|i| ((1. + i as f64 / 256.).log2() * 256.).round() as i32)
    });
    if v == 0 {
        return 0;
    }
    let v = v.saturating_add(v >> 9);
    let bits = 32 - v.leading_zeros();
    (bits as i32 * 256) + LOG[((v << v.leading_zeros()) >> 23 & 255) as usize]
}

#[derive(Default)]
pub(super) struct Channel {
    pub med: [u32; 3],
    pub level: i32,
    pub rate: u32,
    pub delta: i32,
    limit: u32,
}
impl Channel {
    fn decay(&self) -> i32 {
        self.level.saturating_add(128) >> 8
    }
    fn interval(&mut self, group: u32) -> Option<(u32, u32)> {
        let mut base = 0u32;
        for (index, median) in self.med.iter_mut().enumerate() {
            let width = (*median >> 4) + 1;
            let divisor = 128 >> index;
            if group == index as u32 {
                *median = median.checked_sub((median.checked_add(divisor - 2)? / divisor) * 2)?;
                return Some((base, width - 1));
            }
            *median = median.checked_add((median.checked_add(divisor)? / divisor) * 5)?;
            if index == 2 {
                return Some((base.checked_add(width.checked_mul(group - 2)?)?, width - 1));
            }
            base = base.checked_add(width)?;
        }
        None
    }
}
#[derive(Default)]
pub(super) struct Entropy {
    pub ch: [Channel; 2],
    pub count: usize,
    pub hybrid: bool,
    pub bitrate: bool,
    pub(super) zeroes: u32,
    pub(super) carry: Option<bool>,
}
impl Entropy {
    fn limits(&mut self) -> Option<()> {
        let mut rates = [0; 2];
        for (r, c) in rates.iter_mut().zip(&mut self.ch[..self.count]) {
            c.rate = c.rate.checked_add_signed(c.delta)?;
            *r = (c.rate >> 16) as i32;
        }
        if self.count == 2 && self.bitrate {
            let balance = ((self.ch[1].decay() - self.ch[0].decay() + rates[1] + 1) >> 1)
                .clamp(-rates[0], rates[0]);
            rates = [rates[0] - balance, rates[0] + balance];
        }
        for (r, c) in rates.into_iter().zip(&mut self.ch[..self.count]) {
            c.limit = exp(if self.bitrate {
                (c.decay() - r + 256).max(0)
            } else {
                r
            })? as u32;
        }
        Some(())
    }
    pub fn value(&mut self, b: &mut Bits<'_>, i: usize) -> Option<i32> {
        if self.carry.is_none() && self.ch.iter().all(|c| c.med[0] < 2) {
            if self.zeroes > 0 {
                self.zeroes -= 1;
            } else {
                self.zeroes = b.extended()?;
                if self.zeroes > 0 {
                    for c in &mut self.ch {
                        c.med = [0; 3];
                    }
                }
            }
            if self.zeroes > 0 {
                self.ch[i].level -= self.ch[i].decay();
                return Some(0);
            }
        }
        let group = match self.carry.take() {
            Some(false) => 0,
            carry => {
                let mut t = b.unary()?;
                if t > 16 {
                    return None;
                }
                if t == 16 {
                    t += b.extended()?;
                }
                self.carry = Some(t & 1 != 0);
                (t >> 1) + u32::from(carry.is_some())
            }
        };
        if self.hybrid && i == 0 {
            self.limits()?;
        }
        let c = &mut self.ch[i];
        let (mut base, mut add) = c.interval(group)?;
        if c.limit == 0 {
            base = base.checked_add(b.tail(add)?)?;
        } else {
            while add > c.limit {
                let step = add.div_ceil(2);
                if b.read(1)? != 0 {
                    base = base.checked_add(step)?;
                    add -= step;
                } else {
                    add = step - 1;
                }
            }
            base = base.checked_add(add.div_ceil(2))?;
        }
        if self.bitrate {
            c.level = c.level.checked_add(log(base) - c.decay())?;
        }
        let sample = i32::try_from(base).ok()?;
        Some(if b.read(1)? == 0 { sample } else { !sample })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_entropy() {
        let mut b = Bits {
            buf: &[0xff; 5],
            pos: 0,
        };
        assert_eq!(b.unary(), None);
        assert_eq!(b.read(8), None);
        assert_eq!(exp(-256), Some(-1));
        assert_eq!(exp(i16::MIN as i32), None);
        for n in 0..30 {
            assert_eq!(exp(log(1 << n)), Some(1 << n));
        }
    }
}

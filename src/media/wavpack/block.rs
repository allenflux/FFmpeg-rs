//! 一个 WavPack 块最多保存一对声道。先恢复预测残差，再还原联合立体声与低位。
use super::entropy::{Bits, Entropy, exp};

#[derive(Default)]
struct Pass {
    term: i32,
    delta: i32,
    weights: [i32; 2],
    history: [[i32; 8]; 2],
}
impl Pass {
    fn update(&mut self, i: usize, x: i32, y: i32, narrow: bool) -> i32 {
        let w = &mut self.weights[i];
        let prod = i64::from(*w) * i64::from(x) + 512;
        let correction = if narrow {
            (prod as i32) >> 10
        } else {
            (prod >> 10) as i32
        };
        if y != 0 && x != 0 {
            *w += if (x ^ y) < 0 { -self.delta } else { self.delta };
            if self.term < 0 {
                *w = (*w).clamp(-1024, 1024);
            }
        }
        y.wrapping_add(correction)
    }
    fn restore(&mut self, pair: &mut [i32; 2], n: usize, pos: usize, narrow: bool) {
        if self.term > 0 {
            for (i, s) in pair.iter_mut().take(n).enumerate() {
                let h = &mut self.history[i];
                let (x, dst) = if self.term > 8 {
                    let last = h[0];
                    let prev = std::mem::replace(&mut h[1], last);
                    (
                        if self.term == 17 {
                            last.wrapping_mul(2).wrapping_sub(prev)
                        } else {
                            last.wrapping_mul(3).wrapping_sub(prev) >> 1
                        },
                        0,
                    )
                } else {
                    (h[pos], (pos + self.term as usize) & 7)
                };
                *s = self.update(i, x, *s, narrow);
                self.history[i][dst] = *s;
            }
        } else {
            let a = usize::from(self.term != -1);
            let b = 1 - a;
            pair[a] = self.update(a, self.history[a][0], pair[a], narrow);
            let x = if self.term == -3 {
                std::mem::replace(&mut self.history[b][0], pair[a])
            } else {
                pair[a]
            };
            pair[b] = self.update(b, x, pair[b], narrow);
            self.history[a][0] = pair[b];
        }
    }
}

fn word(buf: &mut &[u8]) -> Option<i32> {
    let (data, rest) = buf.split_first_chunk::<2>()?;
    *buf = rest;
    Some(i16::from_le_bytes(*data) as i32)
}
#[derive(Default)]
struct Format<'a> {
    integer: [u8; 4],
    float: Option<[u8; 4]>,
    extra_crc: Option<u32>,
    check: u32,
    wide: bool,
    extra: Option<Bits<'a>>,
    post: u32,
    clip: Option<i32>,
}

impl Format<'_> {
    fn float(&mut self, v: i32, params: [u8; 4]) -> Option<i32> {
        let [mode, shift, max, _] = params;
        let mut sign = 0;
        let mut exponent = 0;
        let mut fraction = 0;
        if v != 0 {
            let s = v.checked_shl(shift.into())?;
            sign = u32::from(s < 0);
            fraction = s.unsigned_abs();
            exponent = u32::from(max);
            if fraction >= 0x1000000 {
                exponent = 255;
                fraction = 0;
                if let Some(b) = &mut self.extra
                    && b.read(1)? != 0
                {
                    fraction = b.read(23)?;
                }
            } else if exponent != 0 {
                let mut n = 23 - fraction.checked_ilog2()?;
                if n >= exponent {
                    exponent -= 1;
                    n = exponent;
                }
                exponent -= n;
                fraction <<= n;
                if n != 0 {
                    if mode & 1 != 0 {
                        fraction |= (1 << n) - 1;
                    } else if let Some(b) = &mut self.extra {
                        if mode & 2 != 0 && b.read(1)? != 0 {
                            fraction |= (1 << n) - 1;
                        } else if mode & 4 != 0 {
                            fraction |= b.read(n)?;
                        }
                    }
                }
            }
        } else if mode & 8 != 0
            && let Some(b) = &mut self.extra
        {
            if b.read(1)? != 0 {
                fraction = b.read(23)?;
                if max >= 25 {
                    exponent = b.read(8)?;
                }
                sign = b.read(1)?;
            } else if mode & 16 != 0 {
                sign = b.read(1)?;
            }
        }
        fraction &= 0x7fffff;
        self.check = self
            .check
            .wrapping_mul(27)
            .wrapping_add(fraction * 9 + exponent * 3 + sign);
        Some(((sign << 31) | (exponent << 23) | (fraction & 0x7fffff)) as i32)
    }
    fn sample(&mut self, mut s: i32) -> Option<i32> {
        if let Some(params) = self.float {
            return self.float(s, params);
        }
        let [extra, zeroes, ones, dups] = self.integer;
        if extra != 0 {
            s = s.checked_shl(extra.into())?;
            if let Some(b) = &mut self.extra {
                s |= b.read(extra.into())? as i32;
                self.check = self
                    .check
                    .wrapping_mul(9)
                    .wrapping_add((s as u32 & 65535) * 3 + ((s as u32) >> 16));
            }
        }
        let (mut shift, bit) = if dups != 0 {
            (dups, s & 1)
        } else if ones != 0 {
            (ones, 1)
        } else {
            (zeroes, 0)
        };
        let mut post = self.post;
        let mut clip = self.clip;
        if let Some(max) = &mut clip
            && self.wide
            && post < 8
            && shift > 8
        {
            post += 8;
            shift -= 8;
            *max >>= 8;
        }
        s = s
            .wrapping_add(bit)
            .checked_shl(shift.into())?
            .wrapping_sub(bit);
        if let Some(max) = clip {
            s = s.clamp(!max, max);
        }
        s.checked_shl(post)
    }
}

pub(super) struct Block {
    pub rate: u32,
    pub channels: usize,
    pub width: usize,
    pub float: bool,
    pub pcm: Vec<u8>,
}
pub(super) fn decode(
    mut buf: &[u8],
    flags: u32,
    samples: usize,
    crc: u32,
    strict: bool,
) -> Option<Block> {
    let channels = if flags & 4 != 0 { 1 } else { 2 };
    let n = if flags & 0x40000000 != 0 { 1 } else { channels };
    let mut rate = [
        6000, 8000, 9600, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200,
        96000, 192000, 0,
    ][((flags >> 23) & 15) as usize];
    let depth = ((flags & 3) + 1) * 8;
    let float = flags & 128 != 0;
    let narrow = !float && depth <= 16;
    let width = if narrow { 2 } else { 4 };
    let mut entropy = Entropy {
        count: n,
        hybrid: flags & 8 != 0,
        bitrate: flags & 512 != 0,
        ..Entropy::default()
    };
    let mut format = Format {
        wide: width == 4,
        check: u32::MAX,
        post: width as u32 * 8 - depth + ((flags >> 13) & 31),
        clip: entropy.hybrid.then_some(((1i64 << (depth - 1)) - 1) as i32),
        ..Format::default()
    };
    let mut passes = Vec::<Pass>::new();
    let mut stream = None;
    let mut seen = 0;
    while !buf.is_empty() {
        let id = *buf.split_off_first()?;
        let mut size = *buf.split_off_first()? as usize;
        if id & 128 != 0 {
            size |= usize::from(word(&mut buf)? as u16) << 8;
        }
        let mut d = buf
            .split_off(..2 * size)?
            .get(..(2 * size).checked_sub(usize::from(id & 64 != 0))?)?;
        let id = id & 63;
        if (2..=10).contains(&id) {
            if seen & (1 << id) != 0 {
                return None;
            }
            seen |= 1 << id;
        }
        match id {
            2 => {
                if d.len() > 16 {
                    return None;
                }
                for &v in d {
                    let term = (v & 31) as i32 - 5;
                    if !(matches!(term, 1..=8 | 17 | 18) || (n == 2 && (-3..=-1).contains(&term))) {
                        return None;
                    }
                    passes.push(Pass {
                        term,
                        delta: (v >> 5).into(),
                        ..Pass::default()
                    });
                }
            }
            3 => {
                if d.len() > passes.len() * n || !d.len().is_multiple_of(n) {
                    return None;
                }
                for (p, c) in passes.iter_mut().zip(d.chunks_exact(n)) {
                    for (w, &v) in p.weights.iter_mut().zip(c) {
                        let z = (v as i8 as i32) * 8;
                        *w = if z > 0 { z + ((z + 64) >> 7) } else { z };
                    }
                }
            }
            4 => {
                for p in &mut passes {
                    if d.is_empty() {
                        break;
                    }
                    if p.term > 8 {
                        for h in &mut p.history[..n] {
                            h[0] = exp(word(&mut d)?)?;
                            h[1] = exp(word(&mut d)?)?;
                        }
                    } else {
                        for j in 0..p.term.max(1) as usize {
                            for h in &mut p.history[..n] {
                                h[j] = exp(word(&mut d)?)?;
                            }
                        }
                    }
                }
                if !d.is_empty() {
                    return None;
                }
            }
            5 => {
                if d.len() != 6 * n {
                    return None;
                }
                for c in &mut entropy.ch[..n] {
                    for m in &mut c.med {
                        *m = exp(word(&mut d)?)?.try_into().ok()?;
                    }
                }
            }
            6 => {
                if entropy.bitrate {
                    for c in &mut entropy.ch[..n] {
                        c.level = exp(word(&mut d)?)?;
                        if c.level < 0 {
                            return None;
                        }
                    }
                }
                for c in &mut entropy.ch[..n] {
                    c.rate = (word(&mut d)? as u32) << 16;
                }
                if !d.is_empty() {
                    for c in &mut entropy.ch[..n] {
                        c.delta = exp(word(&mut d)?)?;
                    }
                }
                if !d.is_empty() {
                    return None;
                }
            }
            8 => format.float = Some(d.try_into().ok()?),
            9 => format.integer = d.try_into().ok()?,
            10 => stream = Some(Bits { buf: d, pos: 0 }),
            12 => {
                format.extra_crc = Some(super::le(d.get(..4)?));
                format.extra = Some(Bits {
                    buf: d.get(4..)?,
                    pos: 0,
                })
            }
            0x27 if d.len() == 3 => rate = u32::from_le_bytes([d[0], d[1], d[2], 0]),
            0x0e => return None,
            _ => {}
        }
    }
    if !(1..=384000).contains(&rate)
        || seen & 60 != 60
        || (entropy.hybrid && seen & 64 == 0)
        || float != format.float.is_some()
    {
        return None;
    }
    let mut bits = stream?;
    let mut pcm = Vec::new();
    pcm.try_reserve_exact(samples * channels * width).ok()?;
    let mut check = u32::MAX;
    for pos in 0..samples {
        let mut pair = [0; 2];
        for (i, v) in pair[..n].iter_mut().enumerate() {
            *v = entropy.value(&mut bits, i)?;
        }
        for p in passes.iter_mut().rev() {
            p.restore(&mut pair, n, pos & 7, narrow);
        }
        if narrow
            && pair[0]
                .unsigned_abs()
                .saturating_add(pair[1].unsigned_abs())
                > 1 << 19
        {
            return None;
        }
        if n == 2 && flags & 16 != 0 {
            pair[1] = pair[1].wrapping_sub(pair[0] >> 1);
            pair[0] = pair[0].wrapping_add(pair[1]);
        }
        for v in &pair[..n] {
            check = check.wrapping_mul(3).wrapping_add(*v as u32);
            let bytes = format.sample(*v)?.to_le_bytes();
            pcm.extend_from_slice(&bytes[..width]);
            if n != channels {
                pcm.extend_from_slice(&bytes[..width]);
            }
        }
    }
    if strict && (check != crc || format.extra_crc.is_some_and(|v| v != format.check)) {
        return None;
    }
    Some(Block {
        rate,
        channels,
        width,
        float,
        pcm,
    })
}

// SPDX-License-Identifier: LGPL-2.1-or-later
//! VC-1 起始码流解析。跨包扫描只需回看至多三个字节。
use super::*;

pub(super) fn end(prev: &[u8], input: &[u8], started: &mut bool) -> Option<usize> {
    let mut word = u32::MAX;
    for &b in &prev[prev.len().saturating_sub(3)..] {
        word = (word << 8) | u32::from(b);
    }
    for (i, &b) in input.iter().enumerate() {
        word = (word << 8) | u32::from(b);
        if word >> 8 != 1 {
            continue;
        }
        if *started && !matches!(b, 0x0a..=0x0c) {
            return Some(prev.len() + i + 1 - 4);
        }
        *started |= matches!(b, 0x0d | 0x0c);
    }
    None
}

#[derive(Default)]
pub(super) struct State {
    initialized: bool,
    advanced: bool,
    broadcast: bool,
    interlaced: bool,
    tfcntr: bool,
    psf: bool,
    buckets: usize,
    rangered: bool,
    finterp: bool,
    max_width: i32,
    max_height: i32,
}
struct Bits<'a>(&'a [u8], usize);
impl Bits<'_> {
    fn take(&mut self, n: usize) -> Option<i32> {
        let mut out = 0;
        for _ in 0..n {
            out = out << 1 | i32::from((self.0.get(self.1 / 8)? >> (7 - self.1 % 8)) & 1);
            self.1 += 1;
        }
        Some(out)
    }
}
impl State {
    fn header(
        &mut self,
        s: &mut Context,
        c: &mut CodecContext,
        code: u8,
        mut r: Bits,
    ) -> Option<()> {
        match code {
            15 => {
                self.advanced = r.take(2)? == 3;
                self.buckets = 0;
                if !self.advanced {
                    // Simple/Main 只需要范围缩减、最大 B 帧数和插值标志来定位图像类型。
                    s.format = 0;
                    r.take(22)?;
                    self.rangered = r.take(1)? != 0;
                    c.max_b_frames = r.take(3)?;
                    r.take(2)?;
                    self.finterp = r.take(1)? != 0;
                    return Some(());
                }
                r.take(3)?;
                s.format = if r.take(2)? == 1 { 0 } else { -1 };
                r.take(9)?;
                self.max_width = (r.take(12)? + 1) * 2;
                self.max_height = (r.take(12)? + 1) * 2;
                self.broadcast = r.take(1)? != 0;
                self.interlaced = r.take(1)? != 0;
                self.tfcntr = r.take(1)? != 0;
                r.take(2)?;
                self.psf = r.take(1)? != 0;
                c.max_b_frames = 7;
                if r.take(1)? != 0 {
                    // 显示尺寸和编码尺寸分开，实际编码尺寸由入口点指定。
                    r.take(28)?;
                    if r.take(1)? != 0 {
                        let ar = r.take(4)?;
                        let (num, den) = match ar {
                            1..=13 => [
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
                            ][ar as usize - 1],
                            15 => (1 + r.take(8)?, 1 + r.take(8)?),
                            _ => (0, 1),
                        };
                        c.sample_aspect_ratio = Ratio { num, den };
                    }
                    if r.take(1)? != 0 {
                        if r.take(1)? != 0 {
                            c.framerate = Ratio {
                                num: r.take(16)? + 1,
                                den: 32,
                            };
                        } else {
                            let nr = r.take(8)?;
                            let dr = r.take(4)?;
                            if (1..=7).contains(&nr) && (1..=2).contains(&dr) {
                                c.framerate = Ratio {
                                    num: [24, 25, 30, 50, 60, 48, 72][nr as usize - 1] * 1000,
                                    den: 999 + dr,
                                };
                            }
                        }
                    }
                    if r.take(1)? != 0 {
                        r.take(24)?;
                    }
                }
                if r.take(1)? != 0 {
                    self.buckets = r.take(5)? as usize;
                }
            }
            14 if self.advanced => {
                r.take(13)?;
                // HRD 每个缓冲区的充满度各占一字节。
                for _ in 0..self.buckets {
                    r.take(8)?;
                }
                let (w, h) = if r.take(1)? != 0 {
                    ((r.take(12)? + 1) * 2, (r.take(12)? + 1) * 2)
                } else {
                    (self.max_width, self.max_height)
                };
                c.width = w;
                c.height = h;
                c.coded_width = w;
                c.coded_height = h;
            }
            13 if !self.advanced => {
                r.take(2 + usize::from(self.finterp) + usize::from(self.rangered))?;
                s.pict_type = if r.take(1)? != 0 {
                    2
                } else if c.max_b_frames != 0 && r.take(1)? == 0 {
                    3
                } else {
                    1
                };
                s.field_order = 1;
                s.repeat_pict = 0;
            }
            13 => {
                let fields = self.interlaced && r.take(1)? != 0 && r.take(1)? != 0;
                s.pict_type = if fields {
                    match r.take(3)? {
                        0 | 1 => 1,
                        2 | 3 => 2,
                        _ => 3,
                    }
                } else {
                    // P、B、I、BI、跳过的 P 帧。BI 对外显示为 B 帧。
                    let mut ones = 0;
                    while ones < 4 && r.take(1)? != 0 {
                        ones += 1;
                    }
                    [2, 3, 1, 3, 2][ones]
                };
                if self.tfcntr {
                    r.take(8)?;
                }
                s.field_order = 1;
                s.repeat_pict = if !self.broadcast {
                    0
                } else if self.interlaced && !self.psf {
                    s.field_order = if r.take(1)? != 0 { 2 } else { 3 };
                    1 + r.take(1)?
                } else {
                    1 + 2 * r.take(2)?
                };
            }
            _ => {}
        }
        Some(())
    }
    fn scan(&mut self, s: &mut Context, c: &mut CodecContext, buf: &[u8]) {
        let mut starts = buf
            .windows(4)
            .enumerate()
            .filter(|(_, w)| w[..3] == [0, 0, 1])
            .peekable();
        while let Some((at, w)) = starts.next() {
            if !matches!(w[3], 13..=15) {
                continue;
            }
            let stop = starts.peek().map_or(buf.len(), |v| v.0);
            let Some(payload) = buf.get(at + 4..stop) else {
                continue;
            };
            // 只对帧头前缀去除防竞争字节，避免复制后续宏块。
            let mut bytes = [0u8; 150];
            let mut len = 0;
            for (i, &b) in payload.iter().enumerate() {
                if i >= 2 && b == 3 && payload[i - 2..i] == [0, 0] {
                    continue;
                }
                bytes[len] = b;
                len += 1;
                if len == bytes.len() {
                    break;
                }
            }
            self.header(s, c, w[3], Bits(&bytes[..len], 0));
            if w[3] == 13 && s.flags & COMPLETE != 0 {
                break;
            }
        }
    }
    pub(super) fn observe(
        &mut self,
        s: &mut Context,
        c: &mut CodecContext,
        unit: &[u8],
    ) -> Result<(), i32> {
        if !self.initialized && c.extradata_size >= 16 && !c.extradata.is_null() {
            let n = extra_size(c.extradata_size)?;
            // SAFETY: 调用者在解析期间保留上下文内指定长度的序列配置。
            let cfg = unsafe { std::slice::from_raw_parts(c.extradata, n) };
            self.scan(s, c, cfg);
        }
        self.initialized = true;
        self.scan(s, c, unit);
        if c.width > 0 && c.height > 0 {
            s.width = c.width;
            s.height = c.height;
            s.coded_width = c.coded_width.saturating_add(15) & !15;
            s.coded_height = c.coded_height.saturating_add(15) & !15;
        }
        Ok(())
    }
}

#[test]
fn vc1_start_code_across_all_splits() {
    // 转义的前缀、场、切片均不应提前切开帧。
    let bytes = [
        0, 0, 1, 13, 0, 0, 3, 1, 13, 0, 0, 1, 12, 0, 0, 1, 11, 0, 0, 1, 13,
    ];
    for split in 0..bytes.len() {
        let mut started = false;
        assert_eq!(end(&[], &bytes[..split], &mut started), None);
        assert_eq!(
            end(&bytes[..split], &bytes[split..], &mut started),
            Some(17)
        );
    }
}

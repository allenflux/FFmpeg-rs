// SPDX-License-Identifier: LGPL-2.1-or-later
//! 依次读入相邻的两帧，按实际时间戳插值。所有位置先放到两个时间基的
//! 公分母上，避免 30000/1001 一类帧率在长视频中累计浮点误差。
use super::*;

pub(super) struct Interpolation {
    pub rate: (i32, i32),
    start: u8,
    end: u8,
    scene: f64,
    detect: bool,
    depth: i32,
    previous: f64,
    score: Option<f64>,
    a: Option<Packet>,
    b: Option<Packet>,
    origin: i64,
    index: i64,
    delta: i128,
    eof: bool,
}
fn sample(p: &[u8]) -> u16 {
    u16::from_le_bytes([p[0], p[1]])
}
impl Interpolation {
    pub fn parse(opts: &str, fmt: Format) -> Result<Self> {
        let depth = fmt.depth();
        let name = fmt.name();
        if !name.starts_with("yuv")
            || !name.contains('p')
            || name.starts_with("yuva")
            || name.ends_with("be")
            || !matches!(depth, 8 | 9 | 10 | 12)
        {
            return Err("帧率插值只支持 8、9、10、12 位平面 YUV".into());
        }
        let mut i = Self {
            rate: (50, 1),
            start: 15,
            end: 240,
            scene: 8.2,
            detect: true,
            depth,
            previous: 0.0,
            score: None,
            a: None,
            b: None,
            origin: 0,
            index: 0,
            delta: 0,
            eof: false,
        };
        for (key, v) in fields(
            opts,
            &["fps", "interp_start", "interp_end", "scene", "flags"],
        ) {
            match key {
                "fps" => i.rate = crate::options::frame_rate(v)?,
                "interp_start" => i.start = v.parse()?,
                "interp_end" => i.end = v.parse()?,
                "scene" => i.scene = v.parse()?,
                "flags" => {
                    i.detect = match v {
                        "1" | "scd" | "+scd" | "scene_change_detect" => true,
                        "0" | "-scd" | "none" => false,
                        _ => return Err("无效的场景检测标志".into()),
                    }
                }
                _ => return Err("无效的帧率插值参数".into()),
            }
        }
        if !(0.0..=100.0).contains(&i.scene) || i.rate.0 <= 0 || i.rate.1 <= 0 {
            return Err("帧率或场景阈值无效".into());
        }
        Ok(i)
    }
    pub fn next(
        &mut self,
        source: &mut dyn Demuxer,
        layout: &Layout,
        tb: Rational,
    ) -> PacketResult<Packet> {
        loop {
            let Some(b) = self.b.as_ref() else {
                let p = source.read_packet()?;
                if p.data.len() != layout.total {
                    return Err(Error::invalid("帧率插值输入尺寸发生变化"));
                }
                self.origin = p.pts.ok_or_else(|| Error::invalid("缺少帧时间戳"))?;
                self.b = Some(p);
                continue;
            };
            let input = b.time_base;
            if input.den <= 0 || input.num <= 0 {
                return Err(Error::invalid("帧率插值时间基无效"));
            }
            let scale = i128::from(input.num) * i128::from(tb.den);
            let elapsed = i128::from(self.index) * i128::from(tb.num) * i128::from(input.den);
            let last = b.pts.unwrap_or(self.origin);
            let past = elapsed - (i128::from(last) - i128::from(self.origin)) * scale;
            if past >= 0 && !self.eof {
                match source.read_packet() {
                    Ok(p) => {
                        if p.data.len() != layout.total || p.time_base != input {
                            return Err(Error::invalid("帧率插值输入布局发生变化"));
                        }
                        let next = p.pts.ok_or_else(|| Error::invalid("插值帧缺少时间戳"))?;
                        if next == last {
                            continue;
                        }
                        self.delta = (i128::from(next) - i128::from(last)) * scale;
                        self.a = self.b.replace(p);
                        self.score = None;
                        if next < last {
                            self.a = None;
                            self.origin = next;
                            self.index = 0;
                        }
                        continue;
                    }
                    Err(Error::Eof) => self.eof = true,
                    Err(e) => return Err(e),
                }
            }
            if self.eof
                && (if self.a.is_some() {
                    past >= self.delta
                } else {
                    self.index > 0
                })
            {
                return Err(Error::Eof);
            }
            let mut p = if let Some(a) = &self.a {
                let max = if self.depth == 8 { 128u32 } else { 32768 };
                let fraction = |unit: u32| {
                    (((self.delta + past) * i128::from(unit) + self.delta / 2) / self.delta) as u32
                };
                let weight = fraction(max);
                let pos = fraction(256);
                if weight >= max || pos > u32::from(self.end) {
                    b.clone()
                } else if weight == 0 || pos < u32::from(self.start) {
                    a.clone()
                } else {
                    // 同一对输入帧可对应多个输出点。只更新一次场景检测历史。
                    let score = if self.detect {
                        *self.score.get_or_insert_with(|| {
                            let len = layout.sizes[0];
                            let (x, y) = (&a.data[..len], &b.data[..len]);
                            let (sad, n): (u64, usize) = if self.depth == 8 {
                                (
                                    x.iter()
                                        .zip(y)
                                        .map(|(&v, &w)| u64::from(v.abs_diff(w)))
                                        .sum(),
                                    len,
                                )
                            } else {
                                (
                                    x.as_chunks::<2>()
                                        .0
                                        .iter()
                                        .zip(y.as_chunks::<2>().0.iter())
                                        .map(|(v, w)| u64::from(sample(v).abs_diff(sample(w))))
                                        .sum(),
                                    len / 2,
                                )
                            };
                            let d = sad as f64 * 100.0 / n as f64 / (1 << self.depth) as f64;
                            let s = d.min((d - self.previous).abs());
                            self.previous = d;
                            f64::from(s as f32)
                        })
                    } else {
                        0.0
                    };
                    if score >= self.scene {
                        if weight > max / 2 {
                            b.clone()
                        } else {
                            a.clone()
                        }
                    } else {
                        let mut out = a.clone();
                        let mix =
                            |v: u32, w: u32| (v * (max - weight) + w * weight + max / 2) / max;
                        if self.depth == 8 {
                            for (v, &w) in out.data.iter_mut().zip(&b.data) {
                                *v = mix(u32::from(*v), u32::from(w)) as u8;
                            }
                        } else {
                            for (v, w) in out
                                .data
                                .as_chunks_mut::<2>()
                                .0
                                .iter_mut()
                                .zip(b.data.as_chunks::<2>().0.iter())
                            {
                                let value = mix(u32::from(sample(v)), u32::from(sample(w))) as u16;
                                v.copy_from_slice(&value.to_le_bytes());
                            }
                        }
                        out
                    }
                }
            } else {
                b.clone()
            };
            let pts = rescale(self.origin, input, tb).saturating_add(self.index);
            stamp(&mut p, pts, tb);
            p.duration = 1;
            self.index = self
                .index
                .checked_add(1)
                .ok_or_else(|| Error::invalid("插值序号溢出"))?;
            return Ok(p);
        }
    }
}

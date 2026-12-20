// SPDX-License-Identifier: LGPL-2.1-or-later
//! 静态直方图与时序直方图。时序模式只保留一张独立历史画布。
use super::*;

pub(super) struct Histogram {
    display: Display,
    components: u8,
    level: usize,
    scale: usize,
    pub width: usize,
    pub temporal: bool,
    pub slide: Slide,
    log: bool,
    envelope: bool,
    color: [u16; 4],
    fg: [[u16; 4]; 4],
    bg: [[u16; 4]; 4],
    frame: Option<Image>,
    pos: usize,
}

// BT.709 限幅矩阵。与上游一样先量化系数，再合并舍入及色度偏移。
fn envelope_color(rgb: bool, color: [u8; 4]) -> [u16; 4] {
    if rgb {
        return color.map(u16::from);
    }
    let [r, g, b, a] = color.map(i32::from);
    let y = |v: f64| (v * 219. * 1024. / 255.).round() as i32;
    let c = |v: f64| (v * 224. * 1024. / 255.).round() as i32;
    [
        (16 + ((y(0.2126) * r + y(0.7152) * g + y(0.0722) * b + 512) >> 10)) as u16,
        (128 + ((-c(0.11457) * r - c(0.38543) * g + c(0.5) * b + 511) >> 10)) as u16,
        (128 + ((c(0.5) * r - c(0.45415) * g - c(0.04585) * b + 511) >> 10)) as u16,
        a as u16,
    ]
}

impl Histogram {
    pub(super) fn parse(
        opts: &str,
        fmt: Format,
        size: Size,
        dst: Format,
        temporal: bool,
    ) -> Result<(Self, Size)> {
        let rgb = fmt.rgb();
        let mut s = Self {
            display: Display::Stack,
            components: 7,
            level: 200,
            scale: 12,
            width: if temporal { size.0 } else { 1 << fmt.depth() },
            temporal,
            slide: Slide::Replace,
            log: false,
            envelope: false,
            color: envelope_color(rgb, [255, 215, 0, 255]),
            fg: [[0; 4]; 4],
            bg: [[0; 4]; 4],
            frame: None,
            pos: 0,
        };
        let (mut color, mut fg, mut bg) = (0, 0.7f32, if temporal { 0.9f32 } else { 0.5f32 });
        let positions: &[&str] = if temporal {
            &["width", "d", "m", "c"]
        } else {
            &["level_height", "scale_height", "d", "m", "c"]
        };
        for (k, v) in fields(opts, positions) {
            match k {
                "level_height" if !temporal => s.level = v.parse()?,
                "scale_height" if !temporal => s.scale = v.parse()?,
                "display_mode" | "d" => {
                    s.display = [Display::Overlay, Display::Parade, Display::Stack]
                        [choice(v, &["overlay", "parade", "stack"])?]
                }
                "components" | "c" => s.components = v.parse()?,
                "levels_mode" | "m" => s.log = choice(v, &["linear", "logarithmic"])? == 1,
                "colors_mode" | "l" if !temporal => {
                    color = choice(
                        v,
                        &[
                            "whiteonblack",
                            "blackonwhite",
                            "whiteongray",
                            "blackongray",
                            "coloronblack",
                            "coloronwhite",
                            "colorongray",
                            "blackoncolor",
                            "whiteoncolor",
                            "grayoncolor",
                        ],
                    )?
                }
                "fgopacity" | "f" if !temporal => fg = fraction(v)?,
                "bgopacity" | "b" => bg = fraction(v)?,
                "width" | "w" if temporal => {
                    let n = v.parse()?;
                    if n > 8192 {
                        return Err("时序直方图宽度超限".into());
                    }
                    s.width = if n == 0 { size.0 } else { n };
                }
                "slide" if temporal => s.slide = Slide::parse(v)?,
                "envelope" | "e" if temporal => s.envelope = boolean(v)?,
                "ecolor" | "ec" if temporal => {
                    s.color =
                        envelope_color(rgb, crate::convert::parse_color(v).ok_or("无效包络颜色")?)
                }
                _ => return Err(format!("不支持的直方图参数 {k}").into()),
            }
        }
        if !(50..=2048).contains(&s.level) || s.scale > 40 || !(1..=15).contains(&s.components) {
            return Err("直方图参数越界".into());
        }
        let channels = if temporal || s.display == Display::Overlay {
            fmt.0.count.min(dst.0.count)
        } else {
            fmt.0.count
        };
        s.components &= (1 << channels) - 1;
        let n = (s.components.count_ones() as usize).max(1);
        let w = s.width * if s.display == Display::Parade { n } else { 1 };
        let h = if temporal {
            1 << fmt.depth()
        } else {
            s.level + s.scale
        } * if s.display == Display::Stack { n } else { 1 };
        let black = if rgb {
            [0, 0, 0, 255]
        } else {
            [0, 127, 127, 255]
        };
        let white = if rgb { [255; 4] } else { [255, 127, 127, 255] };
        let gray = [127, 127, 127, 255];
        if s.display == Display::Overlay {
            color = 0;
        }
        for p in 0..4 {
            let mut ink = if rgb {
                [0, 0, 0, 255]
            } else {
                [127, 127, 127, 255]
            };
            ink[p] = if !rgb && p == 0 && matches!(color, 5 | 8 | 9) {
                0
            } else {
                255
            };
            s.fg[p] = match color {
                1 | 3 | 7 => black,
                4..=6 if p < 3 => ink,
                9 => gray,
                _ => white,
            };
            s.bg[p] = match color {
                1 | 5 => white,
                2 | 3 | 6 => gray,
                7..=9 if p < 3 => ink,
                _ => black,
            };
            s.fg[p][3] = (fg * 255.) as u16;
            s.bg[p][3] = (bg * 255.) as u16;
        }
        Ok((s, (w, h)))
    }

    pub(super) fn draw(&mut self, input: Image, fmt: Format, size: Size) -> Result<Image> {
        let bins = 1usize << fmt.depth();
        let mult = (bins / 256) as u16;
        let rgb = fmt.rgb();
        let physical = |i: usize| fmt.0.comp[i].plane as usize;
        let mut dst = match self.frame.take() {
            Some(img) => img,
            None => canvas(fmt, size, self.bg[0].map(|v| v * mult))?,
        };
        let (w, _) = size;
        let mut counts = vec![0usize; bins];
        let height = if self.temporal {
            bins
        } else {
            self.level + self.scale
        };
        for (n, k) in (0..4)
            .filter(|i| self.components & (1 << i) != 0)
            .enumerate()
        {
            let plane = input.fmt.0.comp[k].plane as usize;
            let ox = if self.display == Display::Parade {
                self.width * n
            } else {
                0
            };
            let oy = if self.display == Display::Stack {
                height * n
            } else {
                0
            };
            counts.fill(0);
            for &v in &input.planes[k] {
                counts[v as usize] += 1;
            }
            let top = counts.iter().copied().max().unwrap_or(1).max(1);
            let log = |v: usize| ((v + 1) as f64).log2() / ((top + 1) as f64).log2();
            if self.temporal {
                if matches!(self.slide, Slide::Scroll | Slide::Rscroll) {
                    let right = self.slide == Slide::Rscroll;
                    self.pos = if right { 0 } else { self.width - 1 };
                    for row in dst.planes[k].chunks_exact_mut(w) {
                        if right {
                            row.copy_within(..w - 1, 1);
                        } else {
                            row.copy_within(1.., 0);
                        }
                    }
                }
                let mut edge = (bins - 1, 0);
                let base = if !rgb && (plane == 1 || plane == 2) {
                    bins / 2
                } else {
                    0
                };
                let delta = bins - 1 - base;
                for (y, &v) in counts.iter().rev().enumerate() {
                    if v > 0 {
                        edge.0 = edge.0.min(y);
                        edge.1 = edge.1.max(y);
                    }
                    let level = if self.log {
                        (delta as f64 * log(v)).round_ties_even() as usize
                    } else {
                        ((delta * v) as f32 / top as f32).round_ties_even() as usize
                    };
                    dst.planes[k][(oy + y) * w + ox + self.pos] = (base + level) as u16;
                }
                if self.envelope {
                    for y in [edge.0, edge.1] {
                        for c in 0..3 {
                            dst.planes[c][(oy + y) * w + ox + self.pos] =
                                self.color[physical(c)] * mult;
                        }
                    }
                }
            } else {
                for (x, &v) in counts.iter().enumerate() {
                    let top_y = if self.log {
                        (self.level as f64 * (1. - log(v))).round_ties_even() as usize
                    } else {
                        self.level - (self.level * v).div_ceil(top)
                    };
                    for (c, data) in dst.planes.iter_mut().take(fmt.0.count as usize).enumerate() {
                        let chan = physical(c);
                        let mid = if rgb { 0 } else { 127 * mult };
                        if self.display == Display::Overlay {
                            if chan == plane {
                                for y in top_y..self.level {
                                    data[(oy + y) * w + ox + x] = (bins - 1) as u16;
                                }
                            }
                        } else {
                            for y in 0..self.level {
                                data[(oy + y) * w + ox + x] = if y < top_y {
                                    self.bg[plane][chan]
                                } else {
                                    self.fg[plane][chan]
                                } * mult;
                            }
                        }
                        for y in self.level..height {
                            data[(oy + y) * w + ox + x] =
                                if plane == chan { x as u16 } else { mid };
                        }
                    }
                }
            }
        }
        if self.temporal {
            self.pos = (self.pos + 1) % self.width;
            if self.pos != 0 || !matches!(self.slide, Slide::Frame | Slide::Picture) {
                self.frame = Some(dst.clone());
            }
        }
        Ok(dst)
    }
}

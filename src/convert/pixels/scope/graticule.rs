// SPDX-License-Identifier: LGPL-2.1-or-later
//! 数字波形标尺。横排和竖排共用刻度，行模式下字形按顺时针转九十度。
use super::*;
impl Wave {
    pub(super) fn ruler(&self, out: &mut Image, length: usize) {
        if self.grid == 0 {
            return;
        }
        let bins = 1usize << out.fmt.depth();
        let mult = bins / 256;
        let font = crate::legacy::fonts::cga_font();
        let (width, height) = out.size;
        for (n, c) in (0..4).filter(|&p| self.planes & (1 << p) != 0).enumerate() {
            if self.display == Display::Overlay && n > 0 {
                break;
            }
            let start = if self.display == Display::Parade {
                length * n
            } else {
                0
            };
            let off = if self.display == Display::Stack {
                bins * n
            } else {
                0
            };
            let marks = match c {
                0 => [16 * mult, 128 * mult, 235 * mult],
                3 => [0, bins / 2, bins - 1],
                _ => [16 * mult, 128 * mult, 240 * mult],
            };
            let coord = |m| off + if self.mirror { bins - 1 - m } else { m };
            let step = (self.grid_flags & 2) + 1;
            for (p, plane) in out
                .planes
                .iter_mut()
                .take(out.fmt.0.count as usize)
                .enumerate()
            {
                let foreground = if self.grid == 3 || p == 0 || p == 3 || (p == 2 && self.grid == 2)
                {
                    (255 * mult) as f32
                } else {
                    0.
                };
                let draw = |dst: &mut u16| {
                    let old = f32::from(*dst);
                    let target = if self.grid == 3 {
                        foreground - old
                    } else {
                        foreground
                    };
                    *dst = (target * self.opacity + old * (1. - self.opacity)) as u16;
                };
                for m in marks {
                    let v = coord(m);
                    for t in (start..start + length).step_by(step) {
                        let j = if self.column {
                            v * width + t
                        } else {
                            t * width + v
                        };
                        draw(&mut plane[j]);
                    }
                }
                if self.grid_flags & 1 == 0 {
                    continue;
                }
                for m in marks {
                    let label = m.to_string();
                    let pos = coord(m).checked_sub(10).unwrap_or(4);
                    if !self.column && start + label.len() * 10 > height {
                        continue;
                    }
                    for (i, v) in label.bytes().enumerate() {
                        for r in 0..8 {
                            let bits = font[8 * v as usize + r];
                            for b in 0..8 {
                                if bits & (128 >> b) == 0 {
                                    continue;
                                }
                                let (x, y) = if self.column {
                                    (start + 2 + i * 8 + b, pos + r)
                                } else {
                                    (pos + 7 - r, start + 2 + i * 10 + b)
                                };
                                if x < width && y < height {
                                    draw(&mut plane[y * width + x]);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

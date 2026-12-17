// SPDX-License-Identifier: LGPL-2.1-or-later
//! fillborders 逐分量原地填边。色度平面尺寸向上取整，边宽按采样倍率向下取整。
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Smear,
    Mirror,
    Fixed,
    Reflect,
    Wrap,
    Fade,
    Margins,
}

#[derive(Clone, Copy)]
pub(crate) struct FillBorders {
    edges: [usize; 4],
    mode: Mode,
    rgba: [u8; 4],
}

impl FillBorders {
    pub fn parse(options: &str) -> Result<Self> {
        let mut filter = Self {
            edges: [0; 4],
            mode: Mode::Smear,
            rgba: [0, 0, 0, 255],
        };
        let names = ["left", "right", "top", "bottom", "mode", "color"];
        let mut positional = names.iter();
        for arg in options.split(':').filter(|s| !s.is_empty()) {
            let (key, value) = if let Some(pair) = arg.split_once('=') {
                positional = [].iter();
                pair
            } else {
                (*positional.next().ok_or("fillborders 参数位置错误")?, arg)
            };
            match key {
                "mode" => {
                    filter.mode = match value {
                        "smear" | "0" => Mode::Smear,
                        "mirror" | "1" => Mode::Mirror,
                        "fixed" | "2" => Mode::Fixed,
                        "reflect" | "3" => Mode::Reflect,
                        "wrap" | "4" => Mode::Wrap,
                        "fade" | "5" => Mode::Fade,
                        "margins" | "6" => Mode::Margins,
                        _ => return Err("未知的 fillborders 模式".into()),
                    }
                }
                "color" => {
                    filter.rgba =
                        crate::convert::parse_color(value).ok_or("fillborders 颜色无效")?
                }
                _ => {
                    let i = names[..4]
                        .iter()
                        .position(|&n| n == key)
                        .ok_or("未知的 fillborders 参数")?;
                    filter.edges[i] = value.parse::<i32>()?.try_into()?;
                }
            }
        }
        Ok(filter)
    }

    fn colors(self, rgb: bool, depth: i32) -> [u16; 4] {
        let [r, g, b, a] = self.rgba.map(i32::from);
        // 对齐 RGB_TO_*_CCIR 的十位定点系数以及色度的向下舍入偏置。
        let c = if rgb {
            [r, g, b, a]
        } else {
            [
                16 + ((263 * r + 516 * g + 100 * b + 512) >> 10),
                128 + ((-152 * r - 298 * g + 450 * b + 511) >> 10),
                128 + ((450 * r - 377 * g - 73 * b + 511) >> 10),
                a,
            ]
        };
        c.map(|x| (x as u16) << (depth - 8))
    }
}

impl Image {
    pub fn fill_borders(mut self, filter: FillBorders) -> Result<Self> {
        let fmt = self.fmt;
        let depth = fmt.0.comp[0].depth;
        if !(8..=16).contains(&depth) || fmt.0.planes() != fmt.0.count as usize || fmt.0.count == 2
        {
            return Err("fillborders 需要整数平面图像".into());
        }
        let colors = filter.colors(fmt.rgb(), depth);
        for (i, &fill) in colors.iter().enumerate().take(fmt.0.count as usize) {
            let (w, h) = fmt.dims(self.size, i);
            let [mut l, mut r, mut t, mut b] = filter.edges;
            if i == 1 || i == 2 {
                l >>= fmt.0.sx;
                r >>= fmt.0.sx;
                t >>= fmt.0.sy;
                b >>= fmt.0.sy;
            }
            let plane = &mut self.planes[i];
            let extra = usize::from(filter.mode == Mode::Reflect);
            if w == 0
                || h == 0
                || w.checked_mul(h) != Some(plane.len())
                || 2 * l.max(r) + extra > w
                || 2 * t.max(b) + extra > h
            {
                return Err("fillborders 边宽超出图像允许的范围".into());
            }
            if filter.mode == Mode::Fade {
                // 先纵向、再横向插值，四角需混合两次；两个乘积分别做整数除法。
                let fade = |v: u16, pos: usize, size: usize| {
                    let pos = pos as u64;
                    let size = size as u64;
                    ((((u64::from(fill) << depth) * pos / size)
                        + ((u64::from(v) << depth) * (size - pos) / size))
                        >> depth) as u16
                };
                for (y, row) in plane.chunks_exact_mut(w).enumerate() {
                    if y < t || y >= h - b {
                        let (pos, size) = if y < t { (t - y, t) } else { (y - (h - b), b) };
                        for v in row.iter_mut() {
                            *v = fade(*v, pos, size);
                        }
                    }
                    for (x, v) in row[..l].iter_mut().enumerate() {
                        *v = fade(*v, l - x, l);
                    }
                    for (x, v) in row[w - r..].iter_mut().enumerate() {
                        *v = fade(*v, x, r);
                    }
                }
                continue;
            }
            let source = |p: usize, n: usize, lo: usize, hi: usize| {
                if p < lo {
                    match filter.mode {
                        Mode::Mirror => 2 * lo - 1 - p,
                        Mode::Reflect => 2 * lo - p,
                        Mode::Wrap => n - hi - lo + p,
                        _ => lo,
                    }
                } else {
                    match filter.mode {
                        Mode::Mirror => 2 * (n - hi) - 1 - p,
                        Mode::Reflect => 2 * (n - hi) - 2 - p,
                        Mode::Wrap => lo + (p - (n - hi)),
                        _ => n - hi - 1,
                    }
                }
            };
            for row in plane[t * w..(h - b) * w].chunks_exact_mut(w) {
                for x in (0..l).chain(w - r..w) {
                    row[x] = if filter.mode == Mode::Fixed {
                        fill
                    } else {
                        row[source(x, w, l, r)]
                    };
                }
            }
            if filter.mode == Mode::Margins {
                // 上下两侧从内向外递推，首列和末八列直接复制。
                for y in (0..t).rev().chain(h - b..h) {
                    let prior = if y < t { y + 1 } else { y - 1 };
                    let start = prior * w;
                    plane.copy_within(start..start + w, y * w);
                    for x in 1..w.saturating_sub(8) {
                        let j = start + x;
                        let sum = 3 * u32::from(plane[j - 1])
                            + 2 * u32::from(plane[j])
                            + 3 * u32::from(plane[j + 1]);
                        plane[y * w + x] = ((sum + 4) >> 3) as u16;
                    }
                }
            } else {
                for y in (0..t).chain(h - b..h) {
                    if filter.mode == Mode::Fixed {
                        plane[y * w..(y + 1) * w].fill(fill);
                    } else {
                        let start = source(y, h, t, b) * w;
                        plane.copy_within(start..start + w, y * w);
                    }
                }
            }
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn horizontal_modes_and_half_width() -> Result<()> {
        let fmt = Format::parse("gray")?;
        let src = |opts: &str| {
            Image::read(fmt, (8, 1), &[0, 1, 2, 3, 4, 5, 6, 7])?
                .fill_borders(FillBorders::parse(opts)?)
        };
        for (mode, expected) in [
            ("smear", [2, 2, 2, 3, 4, 5, 5, 5]),
            ("mirror", [3, 2, 2, 3, 4, 5, 5, 4]),
            ("reflect", [4, 3, 2, 3, 4, 5, 4, 3]),
            ("wrap", [4, 5, 2, 3, 4, 5, 2, 3]),
            ("fixed", [16, 16, 2, 3, 4, 5, 16, 16]),
            ("fade", [16, 8, 2, 3, 4, 5, 6, 11]),
            ("margins", [2, 2, 2, 3, 4, 5, 5, 5]),
        ] {
            assert_eq!(src(&format!("2:2:0:0:{mode}"))?.pack()?, expected, "{mode}");
        }
        assert!(src("left=4:mode=reflect").is_err());
        assert!(src("left=4:mode=mirror").is_ok());
        for opts in ["-1", "mode=7", "top=1", "bad=3", "right=2147483647"] {
            assert!(src(opts).is_err());
        }
        Ok(())
    }

    #[test]
    fn fixed_chroma_uses_truncated_edges_and_ceil_dimensions() -> Result<()> {
        let fmt = Format::parse("yuv420p10le")?;
        let image = Image::read(fmt, (9, 7), &vec![0; fmt.bytes((9, 7))?])?
            .fill_borders(FillBorders::parse("left=3:top=1:color=red:mode=fixed")?)?;
        assert_eq!(image.planes[0][0], 81 << 2);
        assert_eq!(image.planes[0][12], 0);
        for (i, fill) in [(1, 90 << 2), (2, 240 << 2)] {
            assert_eq!(image.planes[i].len(), 20);
            for row in image.planes[i].as_chunks::<5>().0 {
                assert_eq!(*row, [fill, 0, 0, 0, 0]);
            }
        }
        Ok(())
    }
}

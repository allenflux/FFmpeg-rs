// SPDX-License-Identifier: LGPL-2.1-or-later
//! PAL、SMPTE 测试卡及全色域信号源。色度边界按 vsrc_testsrc.c 对齐。
//! 常量为标准测试卡的 8 位视频范围分量。
use super::*;
type Color = [u16; 3];
const fn gray(y: u16) -> Color {
    [y, 128, 128]
}
const WHITE: Color = gray(235);
const BLACK: Color = gray(16);
const I: Color = [57, 156, 97];
const Q: Color = [44, 171, 147];
const LOW: [Color; 7] = [
    gray(180),
    [162, 44, 142],
    [131, 156, 44],
    [112, 72, 58],
    [84, 184, 198],
    [65, 100, 212],
    [35, 212, 114],
];
const HIGH: [Color; 7] = [
    WHITE,
    [210, 16, 146],
    [170, 166, 16],
    [145, 54, 34],
    [106, 202, 222],
    [81, 90, 240],
    [41, 240, 110],
];
const HD: [Color; 7] = [
    gray(180),
    [168, 44, 136],
    [145, 147, 44],
    [133, 63, 52],
    [63, 193, 204],
    [51, 109, 212],
    [28, 212, 120],
];

impl Image {
    pub fn chart(kind: &str, fmt: Format, size: Size) -> Result<Self> {
        let mut img = Image::canvas(fmt, size, [0, 0, 0, 255])?;
        let (w, h) = size;
        let (sx, sy) = (1usize << fmt.0.sx, 1usize << fmt.0.sy);
        let ax = |n: usize| n.next_multiple_of(sx);
        let ay = |n: usize| n.next_multiple_of(sy);
        let mut bar = |x: usize, y: usize, width: usize, height: usize, pixel: Color| {
            let x = x.min(w - 1);
            let y = y.min(h - 1);
            for (p, c) in pixel.iter().enumerate() {
                let (px, py) = if p == 0 { (1, 1) } else { (sx, sy) };
                let start = x / px;
                let end = start + width.min(w - x).div_ceil(px);
                let stride = w.div_ceil(px);
                for row in img.planes[p]
                    .chunks_exact_mut(stride)
                    .skip(y / py)
                    .take(height.min(h - y).div_ceil(py).max(1))
                {
                    row[start..end].fill(*c);
                }
            }
        };
        match kind {
            "pal75bars" | "pal100bars" => {
                let a = ax(w.div_ceil(8));
                for i in 0..7 {
                    bar(
                        i * a,
                        0,
                        a,
                        h,
                        if kind == "pal75bars" && i != 0 {
                            LOW[i]
                        } else {
                            HIGH[i]
                        },
                    );
                }
                bar(7 * a, 0, a, h, BLACK);
            }
            "smptebars" => {
                let a = ax(w.div_ceil(7));
                let b = ay(h * 2 / 3);
                let c = ay((h * 3 / 4).saturating_sub(b));
                for i in 0..7 {
                    bar(i * a, 0, a, b, LOW[i]);
                    bar(
                        i * a,
                        b,
                        a,
                        c,
                        if i % 2 == 0 { LOW[6 - i] } else { gray(19) },
                    );
                }
                let y = b + c;
                let mut x = 0;
                for color in [I, WHITE, Q] {
                    let len = ax(a * 5 / 4);
                    bar(x, y, len, h, color);
                    x += len;
                }
                let len = ax((5 * a).saturating_sub(x));
                bar(x, y, len, h, BLACK);
                x += len;
                for color in [gray(7), BLACK, gray(24)] {
                    let len = ax(a / 3);
                    bar(x, y, len, h, color);
                    x += len;
                }
                bar(x, y, w.saturating_sub(x), h, BLACK);
            }
            "smptehdbars" => {
                let d = ax(w / 8);
                let a = ax(w.div_ceil(4) * 3 / 7);
                let edge = d + 7 * a;
                let mut y = ay(h * 7 / 12);
                bar(0, 0, d, y, gray(104));
                for (i, &col) in HD.iter().enumerate() {
                    bar(d + i * a, 0, a, y, col);
                }
                bar(edge, 0, w.saturating_sub(edge), y, gray(104));
                let line = ay(h / 12);
                bar(0, y, d, line, [188, 154, 16]);
                bar(d, y, a, line, I);
                bar(d + a, y, 6 * a, line, HD[0]);
                bar(edge, y, w.saturating_sub(edge), line, [32, 240, 118]);
                y += line;
                bar(0, y, d, line, [219, 16, 138]);
                bar(d, y, a, line, Q);
                for k in (0..6 * a).step_by(sx) {
                    bar(d + a + k, y, sx, line, gray((k * 255 / (6 * a)) as u16));
                }
                bar(edge, y, w.saturating_sub(edge), line, [63, 102, 240]);
                y += line;
                bar(0, y, d, h, gray(49));
                let mut x = d;
                for (len, col) in [(a * 3 / 2, BLACK), (2 * a, WHITE), (a * 5 / 6, BLACK)] {
                    bar(x, y, ax(len), h, col);
                    x += ax(len);
                }
                for col in [gray(12), BLACK, gray(20), BLACK, gray(25)] {
                    bar(x, y, ax(a / 3), h, col);
                    x += ax(a / 3);
                }
                bar(x, y, edge.saturating_sub(x), h, BLACK);
                bar(edge, y, w.saturating_sub(edge), h, gray(49));
            }
            _ => return Err("未知的彩条测试源".into()),
        }
        Ok(img)
    }

    // 全色域每个组合只出现一次。直接生成连续字节，避免额外保留三张 u16 平面。
    pub fn all_colors(rgb: bool) -> Result<Vec<u8>> {
        let count = 4096 * 4096;
        let mut raw = Vec::new();
        raw.try_reserve_exact(count * 3)
            .map_err(|_| "全色域画面超出内存预算")?;
        raw.resize(count * 3, 0);
        if rgb {
            for (i, pixel) in raw.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let (x, y) = (i % 4096, i / 4096);
                pixel.copy_from_slice(&[x as u8, y as u8, ((x >> 8) | ((y >> 8) << 4)) as u8]);
            }
        } else {
            let (y, uv) = raw.split_at_mut(count);
            let (u, v) = uv.split_at_mut(count);
            for i in 0..count {
                let (x, row) = (i % 4096, i / 4096);
                let offset = x.min(4095 - x);
                y[i] = (offset / 8) as u8;
                u[i] = ((row % 16) + (offset % 8) * 16 + (x / 2048) * 128) as u8;
                v[i] = (row / 16) as u8;
            }
        }
        Ok(raw)
    }
}

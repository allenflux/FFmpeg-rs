// SPDX-License-Identifier: LGPL-2.1-or-later
//! testsrc2 的 YUV420P、全分辨率平面与灰度路径。参考 FFmpeg vsrc_testsrc.c、drawutils.c。
//! 所有位置都按帧号和有理数时间基直接计算，跳帧时也无需缓存历史画面。

#[derive(Clone, Copy)]
struct Layout {
    sx: usize,
    sy: usize,
    depth: u32,
    gray: bool,
    rgb: bool,
    alpha: bool,
}

impl Layout {
    fn color(self, rgb: u32) -> [u16; 3] {
        // SMPTE 170M，按 drawutils 的顺序先归一化，再压缩到 MPEG 视频范围。

        let [_, r, g, b] = rgb.to_be_bytes().map(|v| f64::from(v) / 255.);
        let (kr, kg, kb) = (0.299, 0.587, 0.114);
        let u = 0.5 / (kb - 1.);
        let v = 0.5 / (kr - 1.);
        let y = kr * r + kg * g + kb * b;
        let cb = u * kr * r + u * kg * g + 0.5 * b;
        let cr = 0.5 * r + v * kg * g + v * kb * b;
        let max = ((1 << self.depth) - 1) as f64;
        if self.rgb {
            return [g, b, r].map(|x| (x * max + 0.5) as u16);
        }
        if self.gray {
            return [(y * max + 0.5) as u16, 0, 0];
        }
        let limited =
            |x: f64, span: f64, base: f64| ((x * (span / 255.) + base / 255.) * max + 0.5) as u16;
        [
            limited(y, 219., 16.),
            limited(cb, 224., 128.),
            limited(cr, 224., 128.),
        ]
    }
}
fn gradient(i: usize) -> u32 {
    let up = i as u32 & 255;
    let down = 255 - up;
    match i >> 8 {
        0 => 0xff0000 | (up << 8),
        1 => 0x00ff00 | (down << 16),
        2 => 0x00ff00 | up,
        3 => 0x0000ff | (down << 8),
        4 => 0x0000ff | (up << 16),
        _ => 0xff0000 | down,
    }
}

trait Sample: Copy + Default + Into<u32> {
    const SHIFT: u32;
    const BIAS: u32;
    const MASK: u32;
    const CAPTION: u32;
    fn from_word(x: u16) -> Self;
}
impl Sample for u8 {
    const SHIFT: u32 = 24;
    const BIAS: u32 = 0x01010101;
    const MASK: u32 = 0x10203;
    const CAPTION: u32 = 0x10203 * 192 + 2;
    fn from_word(x: u16) -> Self {
        x as u8
    }
}
impl Sample for u16 {
    const SHIFT: u32 = 16;
    const BIAS: u32 = 0x10001;
    const MASK: u32 = 256;
    const CAPTION: u32 = 0x101 * 192 + 2;
    fn from_word(x: u16) -> Self {
        x
    }
}

struct Frame<P> {
    w: usize,
    h: usize,
    layout: Layout,
    data: Vec<P>,
}
fn blend<P: Sample>(pixel: &mut P, color: P, alpha: u32) {
    *pixel = P::from_word(
        (((P::BIAS - alpha) * (*pixel).into() + alpha * color.into()) >> P::SHIFT) as u16,
    );
}
impl<P: Sample> Frame<P> {
    fn planes(&mut self, rgb: u32, mut visit: impl FnMut(&mut [P], usize, usize, usize, P)) {
        let color = self.layout.color(rgb).map(P::from_word);
        let n = self.w * self.h;
        let (sx, sy) = (self.layout.sx, self.layout.sy);
        let (luma, chroma) = self.data.split_at_mut(n);
        visit(luma, self.w, 1, 1, color[0]);
        if !self.layout.gray {
            let (u, v) = chroma.split_at_mut(n / (sx * sy));
            visit(u, self.w / sx, sx, sy, color[1]);
            visit(v, self.w / sx, sx, sy, color[2]);
        }
    }
    // 实色矩形均对齐到色度采样边界。
    fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, color: u32) {
        let end_x = self.w.min(x + w);
        let end_y = self.h.min(y + h);
        if x >= end_x || y >= end_y {
            return;
        }
        self.planes(color, |plane, stride, sx, sy, c| {
            for row in y / sy..end_y / sy {
                let p = row * stride;
                plane[p + x / sx..p + end_x / sx].fill(c);
            }
        });
    }

    // 对未对齐的蒙版，色度像素取对应 2x2 区域的平均覆盖率，外侧补透明。
    fn mask(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        color: u32,
        coverage: impl Fn(usize, usize) -> u8,
    ) {
        let end_x = self.w.min(x + w);
        let end_y = self.h.min(y + h);
        if x >= end_x || y >= end_y {
            return;
        }
        self.planes(color, |plane, stride, sx, sy, c| {
            for row in y / sy..end_y.div_ceil(sy) {
                for col in x / sx..end_x.div_ceil(sx) {
                    let mut sum = 0u32;
                    for j in y.max(row * sy)..end_y.min((row + 1) * sy) {
                        for i in x.max(col * sx)..end_x.min((col + 1) * sx) {
                            sum += u32::from(coverage(i - x, j - y));
                        }
                    }
                    blend(
                        &mut plane[row * stride + col],
                        c,
                        (sum / (sx * sy) as u32) * P::MASK,
                    );
                }
            }
        });
    }

    fn caption(&mut self, ms: usize, index: i64) {
        let (w, h) = (self.w.min(102), self.h.min(38));
        self.planes(0, |plane, stride, sx, sy, c| {
            for row in 2 / sy..h / sy {
                for col in 2 / sx..w / sx {
                    blend(&mut plane[row * stride + col], c, P::CAPTION);
                }
            }
        });
        let color = 0xff8000;
        let time = format!(
            "{:02}:{:02}:{:02}.{:03}",
            ms / 3600000,
            ms / 60000 % 60,
            ms / 1000 % 60,
            ms % 1000
        );
        for (y, text) in [(4, time), (20, format!("{index:12}"))] {
            for (i, ch) in text.bytes().enumerate() {
                let glyph = match ch {
                    b'0'..=b'9' => &GLYPHS[usize::from(ch - b'0')],
                    b'.' => &GLYPHS[10],
                    b':' => &GLYPHS[11],
                    _ => continue,
                };
                self.mask(4 + i * 8, y, 8, 16, color, |col, row| {
                    if glyph[row] & (128 >> col) == 0 {
                        0
                    } else {
                        255
                    }
                });
            }
        }
    }

    fn checker(&mut self, mut seed: u32) {
        let xmin = (5 * self.w + 4) / 8;
        let xmax = (7 * self.w + 4) / 8;
        let ymin = (5 * self.h + 4) / 8;
        let ymax = (7 * self.h + 4) / 8;
        let color = 0x00ff80;
        for y in (ymin..ymax.saturating_sub(15)).step_by(16) {
            for x in (xmin..xmax.saturating_sub(15)).step_by(16) {
                if (x ^ y) & 16 != 0 {
                    continue;
                }
                let mut alpha = [0; 256];
                for byte in &mut alpha {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    *byte = (seed >> 24) as u8;
                }
                self.mask(x, y, 16, 16, color, |i, j| alpha[j * 16 + i]);
            }
        }
    }
}

fn bounce(v: usize, length: usize) -> usize {
    let phase = v % (2 * length);
    phase.min(2 * length - phase)
}

fn layout(name: &str) -> Option<Layout> {
    let rgb = name.starts_with("gbrp")
        || name.starts_with("gbrap")
        || matches!(
            name,
            "rgb24" | "bgr24" | "rgba" | "bgra" | "rgb48le" | "bgr48le" | "rgba64le" | "bgra64le"
        );
    let gray = name.starts_with("gray");
    let alpha = name.starts_with("yuva")
        || name.starts_with("gbrap")
        || matches!(name, "rgba" | "bgra" | "rgba64le" | "bgra64le");
    let level = name
        .strip_prefix("gray")
        .or_else(|| name.strip_prefix("yuv444p"))
        .or_else(|| name.strip_prefix("yuva444p"))
        .or_else(|| name.strip_prefix("yuv422p"))
        .or_else(|| name.strip_prefix("yuva422p"))
        .or_else(|| name.strip_prefix("yuv420p"))
        .or_else(|| name.strip_prefix("yuva420p"))
        .or_else(|| name.strip_prefix("gbrap"))
        .or_else(|| name.strip_prefix("gbrp"))
        .or_else(|| rgb.then_some(""))?;
    let depth = if rgb && matches!(name, "rgb48le" | "bgr48le" | "rgba64le" | "bgra64le") {
        16
    } else if level.is_empty() {
        8
    } else {
        level.strip_suffix("le")?.parse::<u32>().ok()?
    };
    if !matches!(depth, 8..=16) {
        return None;
    }
    Some(Layout {
        sx: if name.contains("422") || name.contains("420") {
            2
        } else {
            1
        },
        sy: if name.contains("420") { 2 } else { 1 },
        depth,
        gray,
        rgb,
        alpha,
    })
}
pub(super) fn direct(name: &str, size: (usize, usize)) -> Option<(usize, usize)> {
    let fmt = layout(name)?;
    Some((size.0 & !(fmt.sx - 1), size.1 & !(fmt.sy - 1)))
}
pub(super) fn render_as(name: &str, size: (usize, usize), fps: (i32, i32), index: i64) -> Vec<u8> {
    let Some(fmt) = layout(name) else {
        return render(size, fps, index);
    };
    let mut data = if fmt.depth == 8 {
        draw::<u8>(size, fps, index, fmt)
    } else {
        draw::<u16>(size, fps, index, fmt)
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect()
    };
    if matches!(
        name,
        "rgb24" | "bgr24" | "rgba" | "bgra" | "rgb48le" | "bgr48le" | "rgba64le" | "bgra64le"
    ) && !data.is_empty()
    {
        let n = data.len() / 3;
        let bytes = if fmt.depth == 8 { 1 } else { 2 };
        let mut packed = Vec::new();
        if packed
            .try_reserve_exact(n * if fmt.alpha { 4 } else { 3 })
            .is_err()
        {
            return vec![];
        }
        let order = if name.starts_with('b') {
            [1, 0, 2]
        } else {
            [2, 0, 1]
        };
        for i in (0..n).step_by(bytes) {
            for c in order {
                let off = c * n + i;
                packed.extend_from_slice(&data[off..off + bytes]);
            }
            if fmt.alpha {
                packed.extend_from_slice(&[255; 2][..bytes]);
            }
        }
        return packed;
    }
    if fmt.alpha && !data.is_empty() {
        let len = size.0 * size.1 * if fmt.depth == 8 { 1 } else { 2 };
        if data.try_reserve_exact(len).is_err() {
            return Vec::new();
        }
        if fmt.depth == 8 {
            data.resize(data.len() + len, 255);
        } else {
            let a = (((1u32 << fmt.depth) - 1) as u16).to_le_bytes();
            for _ in 0..len / 2 {
                data.extend_from_slice(&a);
            }
        }
    }
    data
}
pub(super) fn render(size: (usize, usize), fps: (i32, i32), index: i64) -> Vec<u8> {
    draw(
        size,
        fps,
        index,
        Layout {
            sx: 2,
            sy: 2,
            depth: 8,
            gray: false,
            rgb: false,
            alpha: false,
        },
    )
}
fn draw<P: Sample>(
    (w, h): (usize, usize),
    (num, den): (i32, i32),
    index: i64,
    layout: Layout,
) -> Vec<P> {
    let align = layout.sx - 1;
    let valign = layout.sy - 1;
    let up_y = |y: usize| (y + valign) & !valign;
    let even_up = |x: usize| (x + align) & !align;
    if w == 0
        || h == 0
        || w & align != 0 || h&valign!=0
        || num <= 0
        || den <= 0
        || index < 0
        // 对齐 av_image_check_size 的最坏行跨度和安全边界。
        || w.max(h) > i32::MAX as usize
        || (8 * w as u128 + 1024) * (h as u128 + 128) >= i32::MAX as u128
    {
        return Vec::new();
    }
    let Some(n) = w.checked_mul(h).map(|p| {
        if layout.gray {
            p
        } else {
            p + 2 * (p / (layout.sx * layout.sy))
        }
    }) else {
        return Vec::new();
    };
    let mut data = Vec::new();
    if n > crate::limits::memory_bytes() / 4 / std::mem::size_of::<P>()
        || data.try_reserve_exact(n).is_err()
    {
        return data;
    }
    data.resize(n, P::default());
    let mut f = Frame { w, h, layout, data };
    // av_rescale_q 正时戳按最近值取整，中点向上，避免分数帧率累积误差。
    let ticks = |units: usize, period: usize| {
        let a = index as u128 * den as u128 * units as u128;
        let b = num as u128 * period as u128;
        ((a + b / 2) / b) as usize
    };
    let mut x = 0;
    for (i, rgb) in [0xff0000, 0x00ff00, 0xffff00, 0x0000ff, 0xff00ff, 0x00ffff]
        .into_iter()
        .enumerate()
    {
        let end = even_up(((i + 1) * w + 3) / 6);
        f.fill(x, 0, end - x, h, rgb);
        x = end;
    }
    if h >= 64 {
        let y0 = ticks(h - 16, 2) as u32;
        let g0 = ticks(128, 1) as u32;
        for x in (0..w).step_by(layout.sx) {
            let g = g0.wrapping_add(((x * 1536 + w / 2) / w) as u32) % 1536;
            let row = ((x as u64 * (h / 2) as u64 + (w / 2) as u64) / w as u64) as u32;
            let y = up_y(bounce(y0.wrapping_add(row) as usize, h - 16));
            f.fill(x, y, layout.sx, 16, gradient(g as usize));
        }
    }
    if w.min(h) >= 64 {
        // 三根指针依次沿方形边框行走，方向向量的负数中点同样远离零。
        let l = (w.min(h) - 32) / 2;
        let steps = 4.max(l / 32);
        for c in 0..3 {
            let color = 0xbbbbbb ^ (0xff << (8 * c));
            let pos = ticks(4 * l, 64 >> (2 * c)) % (4 * l);
            let (dx, dy) = match pos / l {
                0 => (pos, 0),
                1 => (l, pos - l),
                2 => (3 * l - pos, l),
                _ => (0, 4 * l - pos),
            };
            for i in 1..=steps {
                let point = |center: usize, v: usize, align: usize| {
                    let delta = v as i64 - (l / 2) as i64;
                    let dist = (delta.abs() * i as i64 + (steps / 2) as i64) / steps as i64;
                    (center as i64 + delta.signum() * dist) as usize & !align
                };
                f.fill(
                    point(w / 4 + w / 2, dx, align),
                    point(h / 4, dy, valign),
                    8,
                    8,
                    color,
                );
            }
        }
        let l = (w.min(h) - 16) / 4;
        let t = ticks(8 * l, 4) % (8 * l);
        let size = 4 + bounce(t, l);
        let step = t / (2 * l);
        let (xc, yc) = (w / 4, h / 4 + h / 2);
        let mut bar = |dx: usize, dy: usize| {
            let x = (xc - dx) & !align;
            let y = (yc - dy) & !valign;
            f.fill(x, y, even_up(xc + dx) - x, up_y(yc + dy) - y, 0x808080);
        };
        if matches!(step, 0 | 2) {
            bar(size, 8);
        }
        if matches!(step, 1 | 2) {
            bar(8, size);
        }
        if step == 3 {
            bar(size, size);
        }
    }
    f.checker(index as u32);
    if w.min(h) >= 16 {
        let x = bounce(ticks(55 * (w - 8), 233), w - 8) & !align;
        let y = bounce(ticks(89 * (h - 8), 233), h - 8) & !valign;
        f.fill(x, y, 8, 8, 0x8000ff);
    }
    f.caption(ticks(1000, 1) % 86400000, index);
    f.data
}

// 仅取 FFmpeg libavutil/xga_font_data.c 的 VGA 16 点阵中数字、句点和冒号。
#[rustfmt::skip]
const GLYPHS: [[u8;16];12] = [
    [0x00, 0x00, 0x3c, 0x66, 0xc3, 0xc3, 0xdb, 0xdb, 0xc3, 0xc3, 0x66, 0x3c, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x18, 0x38, 0x78, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x7e, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x7c, 0xc6, 0x06, 0x0c, 0x18, 0x30, 0x60, 0xc0, 0xc6, 0xfe, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x7c, 0xc6, 0x06, 0x06, 0x3c, 0x06, 0x06, 0x06, 0xc6, 0x7c, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x0c, 0x1c, 0x3c, 0x6c, 0xcc, 0xfe, 0x0c, 0x0c, 0x0c, 0x1e, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0xfe, 0xc0, 0xc0, 0xc0, 0xfc, 0x06, 0x06, 0x06, 0xc6, 0x7c, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x38, 0x60, 0xc0, 0xc0, 0xfc, 0xc6, 0xc6, 0xc6, 0xc6, 0x7c, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0xfe, 0xc6, 0x06, 0x06, 0x0c, 0x18, 0x30, 0x30, 0x30, 0x30, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x7c, 0xc6, 0xc6, 0xc6, 0x7c, 0xc6, 0xc6, 0xc6, 0xc6, 0x7c, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x7c, 0xc6, 0xc6, 0xc6, 0x7e, 0x06, 0x06, 0x06, 0x0c, 0x78, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00, 0x00, 0x00, 0x00, 0x00],
];

#[cfg(test)]
mod tests {
    use super::*;
    use md5::{Digest, Md5};

    #[test]
    fn reference_yuv420p() {
        // 原版 testsrc2 解出的单帧原始像素，包含窄画面裁剪及色度块边缘混合。
        for (size, fps, index, hash) in [
            ((320, 240), (25, 1), 0, "20de6d12114fba1eed04e5a66f45d9fe"),
            (
                (320, 240),
                (30000, 1001),
                29,
                "e6b9de5e0c74f8b58e22d7e44c880be0",
            ),
            ((16, 16), (3, 1), 2, "e5e45126fd644821651d1e48ba24a3f4"),
            ((74, 94), (7, 1), 21, "7bf59e0b38f840f929a7354e98e40ee8"),
            ((2, 2), (3, 1), 1, "7a76c382e3cbae39f84f3d4cbca86746"),
        ] {
            let frame = render(size, fps, index);
            assert_eq!(format!("{:x}", Md5::digest(frame)), hash);
        }
    }

    #[test]
    fn odd_full_resolution_formats() {
        // 来自原版 testsrc2=s=65x49:r=1:d=1 直接协商格式的像素摘要。
        for (name, expected) in [
            ("gray", "1582f4c465fe30e8bf72472994f3bf11"),
            ("yuva444p", "29700fcb58f5deb60c5e3f42d35414be"),
            ("yuv444p10le", "4121ff7846297db30d5a3556ecc66150"),
            ("rgb24", "610fcacc8631eb1a830dddf434c4884e"),
            ("gbrp", "d07169973b6520293673334c05f97b86"),
        ] {
            let pixels = super::render_as(name, (65, 49), (1, 1), 0);
            assert_eq!(format!("{:x}", Md5::digest(pixels)), expected, "{name}");
        }
    }

    #[test]
    fn subsampled_alpha_is_full_resolution() {
        for (name, expected) in [
            ("yuva420p", "762d0dfcd387bfafaea9db283d73d2e9"),
            ("yuva422p10le", "83bf7b116c2e97cea8150effa140e5d5"),
        ] {
            let frame = super::render_as(name, (64, 48), (1, 1), 0);
            assert_eq!(format!("{:x}", Md5::digest(frame)), expected);
        }
    }
    #[test]
    fn invalid_and_extreme_inputs() {
        for size in [
            (0, 8),
            (8, 0),
            (3, 4),
            (4, 3),
            (usize::MAX - 1, 4),
            (2, usize::MAX - 1),
            (65536, 65536),
        ] {
            assert!(render(size, (25, 1), 0).is_empty());
        }
        assert!(render((4, 4), (0, 1), 2).is_empty());
        assert!(render((4, 4), (1, -1), 2).is_empty());
        assert!(render((4, 4), (25, 1), -1).is_empty());
        assert_eq!(
            render((66, 66), (1, i32::MAX), i64::MAX).len(),
            66 * 66 * 3 / 2
        );
    }
}

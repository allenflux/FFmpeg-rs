// SPDX-License-Identifier: LGPL-2.1-or-later
//! 对齐 FFmpeg 9.1.git libswscale/utils.c 的 initFilter 及 8 位平面缩放。
//! 水平系数为 Q14，垂直系数为 Q12。只缓存垂直核跨度内的水平结果。
use super::{PixelFormat, Result, Size, VideoFrame, limits};

#[derive(Clone, Copy)]
enum Method {
    Bicubic,
    Bilinear,
    Point,
}

const ONE: i64 = 1 << 30;
const C: i64 = (3 << 24) / 5;

impl Method {
    fn weight(self, d: i64) -> i64 {
        match self {
            Self::Point => 1 << 54,
            Self::Bilinear => (ONE - d).max(0) << 24,
            Self::Bicubic if d >= 2 * ONE => 0,
            Self::Bicubic => {
                // B=0、C=0.6。先截断平方，再由平方计算立方。
                let square = (d * d) >> 30;
                let cube = (square * d) >> 30;
                if d < ONE {
                    ((12 << 24) - 6 * C) * cube + (6 * C - (18 << 24)) * square + (6 << 54)
                } else {
                    6 * C * (-cube + 5 * square - 8 * d + 4 * ONE)
                }
            }
        }
    }
}

struct Tap {
    start: usize,
    weights: Box<[i16]>,
}

struct Axis {
    taps: Vec<Tap>,
    span: usize,
}

impl Axis {
    fn new(
        src: usize,
        dst: usize,
        method: Method,
        horizontal: bool,
        left: bool,
        exact_weights: bool,
    ) -> Result<Self> {
        let step = (((src as i64) << 16) + dst as i64 / 2) / dst as i64;
        let exact = (step - 65536).abs() < 10;
        let factor = match method {
            Method::Bicubic => 4,
            Method::Bilinear => 2,
            Method::Point => 0,
        };
        let count = if exact {
            1
        } else {
            (1 + if src <= dst {
                factor
            } else {
                (factor * src).div_ceil(dst)
            })
            .min(src.saturating_sub(2))
            .max(1)
        };
        if count > 256 {
            return Err("缩放比过大，请分阶段缩放".into());
        }
        let shift = (src / dst).checked_ilog2().unwrap_or(0).min(8);
        let unit = 1i64 << (54 - shift);
        let mut raw = Vec::with_capacity(dst);
        let mut required = 1;
        let mut next = i64::MAX;
        for i in (0..dst).rev() {
            let center = 2 * i as i64 * step
                + if left {
                    (step >> 1) - 32768
                } else {
                    step - 65536
                };
            let mut first = if exact {
                i as i64
            } else if factor == 0 {
                (center + 65536) >> 17
            } else {
                (center - ((count as i64 - 2) << 16)) / (1 << 17)
            };
            let mut weights = Vec::with_capacity(count);
            for j in 0..count {
                let mut d = (((first + j as i64) << 17) - center).abs() << 13;
                if src > dst {
                    d = d * dst as i64 / src as i64;
                }
                weights.push(if exact {
                    unit
                } else {
                    method.weight(d) / (1 << shift)
                });
            }
            // 去除总权重小于 0.002 的端点，保证采样窗口起点不向后倒退。
            let mut cut = 0;
            let mut left = 0;
            for &v in &weights {
                cut += v.abs();
                if cut > unit / 500 || first >= next {
                    break;
                }
                left += 1;
                first += 1;
            }
            next = first;
            weights.drain(..left);
            cut = 0;
            for (j, v) in weights.iter().enumerate().rev() {
                cut += v.abs();
                if cut > unit / 500 {
                    required = required.max(j + 1);
                    break;
                }
            }
            raw.push((first, weights));
        }
        let flags = crate::number::av_get_cpu_flags();
        let simd = (cfg!(target_arch = "aarch64") && flags & (1 << 5) != 0)
            || (cfg!(target_arch = "x86_64") && flags & 1 != 0);
        let align = if !simd || exact_weights {
            1
        } else if horizontal {
            4
        } else if required == 1 {
            1
        } else {
            2
        };
        let span = required.next_multiple_of(align).min(src);
        let scale = if horizontal { 1 << 14 } else { 1 << 12 };
        let mut taps = Vec::with_capacity(dst);
        for (first, weights) in raw.into_iter().rev() {
            let start = first.clamp(0, src as i64 - 1) as usize;
            let mut folded = vec![0i64; span.min(src - start)];
            for (j, v) in weights.into_iter().take(span).enumerate() {
                let pixel = (first + j as i64).clamp(0, src as i64 - 1) as usize;
                folded[pixel - start] += v;
            }
            let norm = ((folded.iter().sum::<i64>() + scale / 2) / scale).max(1);
            let mut error = 0;
            let mut fixed = Vec::with_capacity(folded.len());
            for weight in folded {
                let v = weight + error;
                let coeff = (v + v.signum() * (norm / 2)) / norm;
                fixed.push(i16::try_from(coeff).map_err(|_| "缩放权重量化溢出")?);
                error = v - coeff * norm;
            }
            while fixed.last() == Some(&0) {
                fixed.pop();
            }
            taps.push(Tap {
                start,
                weights: fixed.into_boxed_slice(),
            });
        }
        Ok(Self { taps, span })
    }

    fn bytes(&self) -> usize {
        self.taps.len() * size_of::<Tap>()
            + self
                .taps
                .iter()
                .map(|t| std::mem::size_of_val(&*t.weights))
                .sum::<usize>()
    }
}

struct Plane {
    x: Axis,
    y: Axis,
    src: (usize, usize),
}

impl Plane {
    fn new(
        (iw, ih): Size,
        (ow, oh): Size,
        method: Method,
        left: bool,
        exact_weights: bool,
    ) -> Result<Self> {
        let x = Axis::new(iw as usize, ow as usize, method, true, left, exact_weights)?;
        let y = Axis::new(
            ih as usize,
            oh as usize,
            method,
            false,
            false,
            exact_weights,
        )?;
        Ok(Self {
            x,
            y,
            src: (iw as usize, ih as usize),
        })
    }

    fn bytes(&self) -> usize {
        self.x.bytes() + self.y.bytes() + self.x.taps.len() * self.y.span * size_of::<i16>()
    }

    fn apply(&self, src: &[u8], stride: usize) -> Result<Vec<u8>> {
        if stride < self.src.0
            || stride
                .checked_mul(self.src.1)
                .is_none_or(|len| len > src.len())
        {
            return Err("缩放输入平面或步长无效".into());
        }
        let width = self.x.taps.len();
        let mut dst = Vec::with_capacity(width * self.y.taps.len());
        let mut rows = vec![0i16; width * self.y.span];
        let mut indices = vec![usize::MAX; self.y.span];
        let mut values = vec![0i32; width];
        for vertical in &self.y.taps {
            values.fill(64 << 12);
            for (j, &weight) in vertical.weights.iter().enumerate() {
                if weight == 0 {
                    continue;
                }
                let y = vertical.start + j;
                let slot = y % self.y.span;
                let row = &mut rows[slot * width..(slot + 1) * width];
                if indices[slot] != y {
                    let source = &src[y * stride..][..self.src.0];
                    for (value, tap) in row.iter_mut().zip(&self.x.taps) {
                        let sum = source[tap.start..]
                            .iter()
                            .zip(&tap.weights)
                            .map(|(&v, &w)| i32::from(v) * i32::from(w))
                            .sum::<i32>();
                        *value = (sum >> 7).clamp(-32768, 32767) as i16;
                    }
                    indices[slot] = y;
                }
                for (sum, &v) in values.iter_mut().zip(row.iter()) {
                    *sum += i32::from(v) * i32::from(weight);
                }
            }
            dst.extend(values.iter().map(|v| (v >> 19).clamp(0, 255) as u8));
        }
        Ok(dst)
    }
}

pub(super) struct Scale {
    luma: Plane,
    chroma: Plane,
    fmt: PixelFormat,
    dest: Size,
    flags: String,
    left: bool,
}

impl Scale {
    pub(super) fn new(
        src: Size,
        dst: Size,
        fmt: PixelFormat,
        flags: &str,
        left: bool,
    ) -> Result<Self> {
        super::frame_bytes(dst)?;
        let exact_weights = flags.split('+').any(|s| s == "bitexact");
        let mut algos = flags.split('+').filter(|&s| s != "bitexact");
        let algorithm = algos.next().unwrap_or("bicubic");
        if algos.next().is_some() {
            return Err("不能指定多个缩放算法".into());
        }
        let method = match algorithm {
            "bilinear" => Method::Bilinear,
            "bicubic" => Method::Bicubic,
            "neighbor" => Method::Point,
            _ => return Err(format!("不支持的缩放算法 {flags}").into()),
        };
        let sub = |(w, h): Size| match fmt {
            PixelFormat::Yuv420p => (w.div_ceil(2), h.div_ceil(2)),
            PixelFormat::Yuv422p => (w.div_ceil(2), h),
            _ => (w, h),
        };
        let luma = Plane::new(src, dst, method, false, exact_weights)?;
        let chroma = Plane::new(
            sub(src),
            sub(dst),
            method,
            left && fmt != PixelFormat::Yuv444p,
            exact_weights,
        )?;
        let scale = Self {
            luma,
            chroma,
            fmt,
            dest: dst,
            left,
            flags: flags.to_owned(),
        };
        if scale.bytes() > limits::memory_bytes() / 8 {
            return Err("缩放滤镜超出内存预算".into());
        }
        Ok(scale)
    }
    pub(super) fn reconfigure(&mut self, src: Size) -> Result<()> {
        super::frame_bytes(src)?;
        *self = Self::new(src, self.dest, self.fmt, &self.flags, self.left)?;
        Ok(())
    }
    pub(super) fn bytes(&self) -> usize {
        self.luma.bytes() + self.chroma.bytes()
    }
    pub(super) fn apply(&self, frame: &VideoFrame) -> Result<VideoFrame> {
        if frame.format != self.fmt || frame.planes.len() < 3 || frame.strides.len() < 3 {
            return Err("缩放需要三个 8 位 YUV 平面".into());
        }
        let mut planes = vec![];
        let mut strides = vec![];
        for (i, plane) in [&self.luma, &self.chroma, &self.chroma].iter().enumerate() {
            planes.push(plane.apply(&frame.planes[i], frame.strides[i])?);
            strides.push(plane.x.taps.len());
        }
        Ok(VideoFrame {
            width: self.dest.0,
            height: self.dest.1,
            format: self.fmt,
            planes,
            strides,
            pts: frame.pts,
        })
    }
}

/// 高位深平面沿用同一组定点核。水平结果使用 15 或 19 位小数精度，
/// 仅缓存当前垂直核覆盖的行，末级量化前不截断到目标位深。
pub(crate) fn resample(
    src: &[u16],
    (w, h): (usize, usize),
    (ow, oh): (usize, usize),
    depth: i32,
    out_depth: i32,
    dither: Option<usize>,
    range: Option<(bool, bool)>,
) -> Result<Vec<u16>> {
    let bits = if out_depth > 14 { 19 } else { 15 };
    let shift = bits + 12 - out_depth;
    fixed_scale(
        src,
        (w, h),
        (ow, oh),
        depth,
        bits,
        range.map(|(full, chroma)| Range::new(out_depth, bits, full, chroma)),
        |v, i, j| {
            let bias = if let Some(offset) = dither.filter(|_| out_depth == 8) {
                i64::from(crate::convert::pixels::dither(i + offset, j)) << 12
            } else {
                1 << (shift - 1)
            };
            ((v + bias) >> shift).clamp(0, (1 << out_depth) - 1) as u16
        },
    )
}

/// 打包的 YA16 与 YAF32 使用 yuv2ya16_X 的偏置。亮度先右移，再加 8。
pub(crate) fn ya_luma(
    src: &[u16],
    input: (usize, usize),
    output: (usize, usize),
    depth: i32,
    full: bool,
) -> Result<Vec<u16>> {
    fixed_scale(
        src,
        input,
        output,
        depth,
        19,
        (!full).then(|| Range::new(16, 19, true, false)),
        |v, _, _| ((v >> 15) + 8).clamp(0, 65535) as u16,
    )
}

/// RGB 输出在乘矩阵前保留 17 位亮度和有符号色差，避免重复取整。
pub(crate) fn matrix_plane(
    src: &[u16],
    input: (usize, usize),
    output: (usize, usize),
    depth: i32,
    wide: bool,
    lookup: bool,
) -> Result<Vec<i32>> {
    fixed_scale(
        src,
        input,
        output,
        depth,
        if wide { 19 } else { 15 },
        None,
        |v, _, _| {
            if wide {
                (v >> 14) as i32
            } else if lookup {
                (v >> 10) as i32
            } else {
                ((v + 512) >> 10) as i32
            }
        },
    )
}

/// 按 libswscale/swscale.c 的 solve_range_convert 计算定点斜率。
/// 亮度以白点为锚，色度以中性灰为锚。转换发生在水平、垂直两次滤波之间。
struct Range {
    coefficient: i64,
    offset: i64,
    shift: i32,
}
impl Range {
    fn new(depth: i32, bits: i32, full: bool, chroma: bool) -> Self {
        let max = (1i64 << depth) - 1;
        let top = (if chroma { 240 } else { 235 }) << (depth - 8);
        let width = top - (16 << (depth - 8));
        let (a, b, r, t) = if full {
            (width, max, top, max)
        } else {
            (max, width, max, top)
        };
        let (r, t) = if chroma {
            (1i64 << (depth - 1), 1i64 << (depth - 1))
        } else {
            (r, t)
        };
        let shift = bits - 1;
        let extra = bits - depth;
        let coefficient = (((b << (shift + extra)) / a) + (1 << extra) - 1) >> extra;
        let offset = (t << (shift + extra)) - (r << extra) * coefficient + (1 << (shift - 1));
        Self {
            coefficient,
            offset,
            shift,
        }
    }
    fn apply(&self, x: i64) -> i64 {
        ((x * self.coefficient + self.offset) >> self.shift).min((1 << (self.shift + 1)) - 1)
    }
}
fn fixed_scale<T>(
    src: &[u16],
    (w, h): (usize, usize),
    (ow, oh): (usize, usize),
    depth: i32,
    bits: i32,
    range: Option<Range>,
    store: impl Fn(i64, usize, usize) -> T,
) -> Result<Vec<T>> {
    if src.len() != w * h || w.min(h).min(ow).min(oh) == 0 {
        return Err("色度平面尺寸无效".into());
    }
    let x = Axis::new(w, ow, Method::Bicubic, true, false, true)?;
    let y = Axis::new(h, oh, Method::Bicubic, false, false, true)?;
    let mut rows = vec![0i32; ow * y.span];
    let mut index = vec![usize::MAX; y.span];
    let mut dst = Vec::with_capacity(ow * oh);
    let mut acc = vec![0i64; ow];
    for (j, tap) in y.taps.iter().enumerate() {
        acc.fill(0);
        for (k, &weight) in tap.weights.iter().enumerate() {
            if weight == 0 {
                continue;
            }
            let r = tap.start + k;
            let pos = r % y.span;
            let row = &mut rows[pos * ow..][..ow];
            if index[pos] != r {
                let from = &src[r * w..][..w];
                for (v, t) in row.iter_mut().zip(&x.taps) {
                    let sum = from[t.start..]
                        .iter()
                        .zip(&t.weights)
                        .map(|(&a, &b)| i64::from(a) * i64::from(b))
                        .sum::<i64>();
                    *v = (sum >> (depth + 14 - bits)).clamp(-(1 << bits), (1 << bits) - 1) as i32;
                }
                if let Some(ref range) = range {
                    for sample in row.iter_mut() {
                        *sample = range.apply(*sample as i64) as i32;
                    }
                }
                index[pos] = r;
            }
            for (v, &sample) in acc.iter_mut().zip(row.iter()) {
                *v += i64::from(sample) * i64::from(weight);
            }
        }
        for (i, &v) in acc.iter().enumerate() {
            dst.push(store(v, i, j));
        }
    }
    Ok(dst)
}

//! 使用直通 Alpha 读取 RGBA 图片。缩放时先乘 Alpha，避免透明区域的颜色渗入可见边缘。
use super::{ColorRange, PixelFormat, Result, Size, VideoFrame};

fn rgba(v: &VideoFrame) -> Result<(&[u8], usize)> {
    let stride = *v.strides.first().ok_or("缺少 RGBA 行宽")?;
    let plane = v.planes.first().ok_or("缺少 RGBA 像素")?;
    if v.format != PixelFormat::Rgba
        || v.width == 0
        || v.height == 0
        || stride < 4 * v.width as usize
        || stride
            .checked_mul(v.height as usize)
            .is_none_or(|len| len > plane.len())
    {
        return Err("RGBA 图像尺寸与平面长度不匹配".into());
    }
    Ok((plane, stride))
}

pub(super) fn scale(v: &VideoFrame, (w, h): Size) -> Result<VideoFrame> {
    let (src, stride) = rgba(v)?;
    let row = 4 * w as usize;
    let mut data = vec![0; row * h as usize];
    // 权重保留八位小数，在像素中心采样。
    let index = |p: u32, src: u32, dst: u32| {
        let p = (((2 * p + 1) as u64 * src as u64 * 128) / dst as u64).saturating_sub(128);
        let i = (p >> 8) as usize;
        (i, (i + 1).min(src as usize - 1), p & 255)
    };
    for y in 0..h {
        let (a, b, dy) = index(y, v.height, h);
        for x in 0..w {
            let (i, j, dx) = index(x, v.width, w);
            let mut acc = [0u64; 4];
            for (xx, yy, k) in [
                (i, a, (256 - dx) * (256 - dy)),
                (j, a, dx * (256 - dy)),
                (i, b, (256 - dx) * dy),
                (j, b, dx * dy),
            ] {
                let pos = yy * stride + 4 * xx;
                let alpha = src[pos + 3] as u64 * k;
                acc[3] += alpha;
                for n in 0..3 {
                    acc[n] += src[pos + n] as u64 * alpha
                }
            }
            let dest = y as usize * row + 4 * x as usize;
            if let Some(alpha) = std::num::NonZeroU64::new(acc[3]) {
                for n in 0..3 {
                    data[dest + n] = ((acc[n] + acc[3] / 2) / alpha) as u8
                }
                data[dest + 3] = ((acc[3] + 32768) / 65536) as u8;
            }
        }
    }
    Ok(VideoFrame {
        width: w,
        height: h,
        format: PixelFormat::Rgba,
        strides: vec![row],
        planes: vec![data],
        pts: v.pts,
    })
}

pub(super) fn rgb_to_yuv(pixel: &[u8], full: bool) -> [u32; 3] {
    let (r, g, b) = (pixel[0] as i32, pixel[1] as i32, pixel[2] as i32);
    let yuv = if full {
        [
            77 * r + 150 * g + 29 * b,
            128 * 256 - 43 * r - 85 * g + 128 * b,
            128 * 256 + 128 * r - 107 * g - 21 * b,
        ]
    } else {
        [
            16 * 256 + 66 * r + 129 * g + 25 * b,
            128 * 256 - 38 * r - 74 * g + 112 * b,
            128 * 256 + 112 * r - 94 * g - 18 * b,
        ]
    };
    yuv.map(|c| ((c + 128) >> 8).clamp(0, 255) as u32)
}

pub(super) fn composite(
    mut base: VideoFrame,
    over: &VideoFrame,
    x: i32,
    y: i32,
    range: ColorRange,
) -> Result<VideoFrame> {
    if over.format != PixelFormat::Rgba && x >= 0 && y >= 0 {
        return Ok(rff_filter::overlay(base, over, x as u32, y as u32)?);
    }
    if base.format != PixelFormat::Yuv420p {
        return Err("RGBA 或负坐标叠加需要 YUV420P 主视频".into());
    }
    let (x, y) = (x & !1, y & !1);
    let (sx, sy) = (
        x.saturating_neg().max(0) as usize,
        y.saturating_neg().max(0) as usize,
    );
    let (x, y) = (x.max(0) as usize, y.max(0) as usize);
    let width = (base.width as usize)
        .saturating_sub(x)
        .min((over.width as usize).saturating_sub(sx));
    let height = (base.height as usize)
        .saturating_sub(y)
        .min((over.height as usize).saturating_sub(sy));
    if width == 0 || height == 0 {
        return Ok(base);
    }
    if over.format == PixelFormat::Yuv420p {
        for i in 0..3 {
            let div = if i == 0 { 1 } else { 2 };
            let w = width.div_ceil(div);
            for row in 0..height.div_ceil(div) {
                let from = (sy / div + row) * over.strides[i] + sx / div;
                let to = (y / div + row) * base.strides[i] + x / div;
                base.planes[i][to..to + w].copy_from_slice(&over.planes[i][from..from + w]);
            }
        }
        return Ok(base);
    }
    let (src, stride) = rgba(over)?;
    // 色度平面每 2×2 像素取一次加权平均，水印边界之外按完全透明处理。
    for row in (0..height).step_by(2) {
        for col in (0..width).step_by(2) {
            let mut chroma = [0; 2];
            let mut coverage = 0;
            for j in row..(row + 2).min(height) {
                for i in col..(col + 2).min(width) {
                    let pos = (sy + j) * stride + 4 * (sx + i);
                    let alpha = src[pos + 3] as u32;
                    if alpha == 0 {
                        continue;
                    }
                    let [l, u, v] = rgb_to_yuv(&src[pos..], range == ColorRange::Full);
                    let off = (y + j) * base.strides[0] + x + i;
                    let pixel = &mut base.planes[0][off];
                    *pixel = ((l * alpha + *pixel as u32 * (255 - alpha) + 127) / 255) as u8;
                    coverage += alpha;
                    chroma[0] += u * alpha;
                    chroma[1] += v * alpha;
                }
            }
            for (k, weighted) in chroma.into_iter().enumerate() {
                let off = (y + row) / 2 * base.strides[k + 1] + (x + col) / 2;
                let pixel = &mut base.planes[k + 1][off];
                *pixel = ((weighted + *pixel as u32 * (1020 - coverage) + 510) / 1020) as u8;
            }
        }
    }
    Ok(base)
}

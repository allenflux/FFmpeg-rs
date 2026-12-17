//! 8 位平面 YUV 的图像滤镜。所有位置、尺寸和查表值都在图配置时计算。
//! 逐帧仅修改实际像素，不改写行尾填充，不按模糊半径重复扫描整张图。
use super::*;
use crate::convert::parse_color;

fn color(s: &str, range: ColorRange) -> Result<[u8; 4]> {
    let rgba = parse_color(s).ok_or_else(|| format!("不支持的颜色 {s}"))?;
    let [y, u, v] = watermark::rgb_to_yuv(&rgba, range == ColorRange::Full);
    Ok([y as u8, u as u8, v as u8, rgba[3]])
}
fn shifts(fmt: PixelFormat, plane: usize) -> Result<(usize, usize)> {
    match (fmt, plane) {
        (PixelFormat::Yuv420p, 1 | 2) => Ok((1, 1)),
        (PixelFormat::Yuv422p, 1 | 2) => Ok((1, 0)),
        (PixelFormat::Yuv420p | PixelFormat::Yuv422p | PixelFormat::Yuv444p, _) => Ok((0, 0)),
        _ => Err("图像滤镜需要平面 YUV420P、YUV422P 或 YUV444P".into()),
    }
}
fn plane(frame: &VideoFrame, index: usize) -> Result<(usize, usize, usize)> {
    let (x, y) = shifts(frame.format, index)?;
    let w = (frame.width as usize).div_ceil(1 << x);
    let h = (frame.height as usize).div_ceil(1 << y);
    let stride = *frame.strides.get(index).ok_or("缺少行宽")?;
    let len = frame.planes.get(index).ok_or("缺少 YUV 平面")?.len();
    if stride < w || stride.checked_mul(h).is_none_or(|n| n > len) {
        return Err("YUV 平面大小不符".into());
    }
    Ok((w, h, stride))
}
pub(super) fn stack_count(args: &str) -> Result<usize> {
    let mut count = None;
    let mut grid = None;
    for part in args.split(':').filter(|s| !s.is_empty()) {
        let (key, value) = part.split_once('=').unwrap_or(("inputs", part));
        match key {
            "inputs" => count = Some(value.parse::<usize>()?),
            "grid" => {
                let (w, h) = value.split_once('x').ok_or("grid 应为 列数x行数")?;
                grid = Some(
                    w.parse::<usize>()?
                        .checked_mul(h.parse()?)
                        .ok_or("grid 尺寸过大")?,
                )
            }
            "layout" | "fill" => {}
            "shortest" if matches!(value, "0" | "1") => {}
            _ => return Err(format!("未知 xstack 参数 {key}").into()),
        }
    }
    if count.zip(grid).is_some_and(|(a, b)| a != b) {
        return Err("xstack 输入数量与网格不匹配".into());
    }
    let n = count.or(grid).unwrap_or(2);
    if !(2..=MAX_INPUTS).contains(&n) {
        return Err("xstack 需要 2 到 16 个输入".into());
    }
    Ok(n)
}
pub(super) struct Stack {
    pub size: Size,
    positions: Vec<Size>,
    background: [u8; 4],
    format: PixelFormat,
}
impl Stack {
    pub fn new(args: &str, inputs: &[(Size, PixelFormat)], range: ColorRange) -> Result<Self> {
        let format = inputs[0].1;
        let (sx, sy) = shifts(format, 1)?;
        if inputs.iter().any(|(_, f)| *f != format) {
            return Err("xstack 要求输入像素格式一致".into());
        }
        let mut grid = None;
        let mut layout = None;
        let mut background = color("black", range)?;
        for part in args.split(':') {
            let Some((key, value)) = part.split_once('=') else {
                continue;
            };
            match key {
                "layout" => layout = Some(value.trim_matches('\'')),
                "grid" => {
                    grid = Some(
                        value
                            .split_once('x')
                            .ok_or("无效网格")?
                            .0
                            .parse::<usize>()?,
                    )
                }
                "fill" if value != "none" => background = color(value, range)?,
                _ => {}
            }
        }
        let mut positions = vec![];
        if let Some(columns) = grid {
            if layout.is_some() || columns == 0 || columns > inputs.len() {
                return Err("无效的 xstack 网格或重复指定布局".into());
            }
            let mut total_h = 0;
            let mut full_width = None;
            for row in inputs.chunks(columns) {
                let mut x = 0;
                for &((w, h), _) in row {
                    if h != row[0].0.1 {
                        return Err("xstack 同一行内的图像高度应相同".into());
                    }
                    positions.push((x, total_h));
                    x += w;
                }
                if full_width.replace(x).is_some_and(|w| w != x) {
                    return Err("xstack 各行总宽度应相同".into());
                }
                total_h += row[0].0.1
            }
        } else {
            let layout = layout
                .or((inputs.len() == 2).then_some("0_0|w0_0"))
                .ok_or("多路 xstack 需要 layout 或 grid")?;
            let axis = |expr: &str| -> Result<u32> {
                let mut pos = 0u32;
                for term in expr.split('+') {
                    let n = if term.starts_with(['w', 'h']) {
                        let size = inputs
                            .get(term[1..].parse::<usize>()?)
                            .ok_or("xstack 引用了未知输入")?
                            .0;
                        if term.starts_with('w') {
                            size.0
                        } else {
                            size.1
                        }
                    } else {
                        term.parse()?
                    };
                    pos = pos
                        .checked_add(n)
                        .filter(|&n| n <= 16384)
                        .ok_or("xstack 坐标过大")?
                }
                Ok(pos)
            };
            for part in layout.split('|') {
                let (x, y) = part.split_once('_').ok_or("xstack 位置必须为 x_y")?;
                positions.push((axis(x)?, axis(y)?))
            }
        }
        if positions.len() != inputs.len() {
            return Err("xstack 布局项与输入数量不一致".into());
        }
        let mut size = (0, 0);
        for (&(x, y), &((w, h), _)) in positions.iter().zip(inputs) {
            if !x.is_multiple_of(1 << sx) || !y.is_multiple_of(1 << sy) {
                return Err("xstack 坐标未与色度采样对齐".into());
            }
            size.0 = size.0.max(x + w);
            size.1 = size.1.max(y + h)
        }
        frame_bytes(size)?;
        Ok(Self {
            size,
            positions,
            background,
            format,
        })
    }
    pub fn apply(&self, frames: impl Iterator<Item = Rc<VideoFrame>>) -> Result<VideoFrame> {
        let (width, height) = self.size;
        let mut strides = vec![];
        let mut planes = vec![];
        for i in 0..3 {
            let (x, y) = shifts(self.format, i)?;
            let stride = (width as usize).div_ceil(1 << x);
            let rows = (height as usize).div_ceil(1 << y);
            strides.push(stride);
            planes.push(vec![self.background[i]; stride * rows])
        }
        let mut pts = None;
        for (n, (v, &(x, y))) in frames.zip(&self.positions).enumerate() {
            if n == 0 {
                pts = v.pts
            }
            for i in 0..3 {
                let (w, h, stride) = plane(&v, i)?;
                let (sx, sy) = shifts(v.format, i)?;
                let (left, top) = (x as usize >> sx, y as usize >> sy);
                if left + w > strides[i] || (top + h) * strides[i] > planes[i].len() {
                    return Err("xstack 实际输入超出配置".into());
                }
                for row in 0..h {
                    let dst = (top + row) * strides[i] + left;
                    planes[i][dst..dst + w]
                        .copy_from_slice(&v.planes[i][row * stride..row * stride + w]);
                }
            }
        }
        Ok(VideoFrame {
            width,
            height,
            format: self.format,
            strides,
            planes,
            pts,
        })
    }
}
enum Effect {
    Box {
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        t: usize,
        color: [u8; 4],
    },
    Equalize(Box<[[u8; 256]; 3]>),
    Blur([(usize, usize); 2]),
    RemoveGrain(grain::Grain),
}
pub(super) struct PixelEffect {
    operation: Effect,
    enable: Option<temporal::Timing>,
}
impl PixelEffect {
    pub fn new(
        name: &str,
        args: &str,
        (iw, ih): Size,
        format: PixelFormat,
        range: ColorRange,
        tb: f64,
    ) -> Result<Self> {
        let (sx, sy) = shifts(format, 1)?;
        let mut enable = None;
        let mut parts = vec![];
        for part in args.split(':').filter(|s| !s.is_empty()) {
            if let Some(expr) = part.strip_prefix("enable=") {
                enable = Some(temporal::Timing::new(expr, tb, true)?);
                continue;
            }
            let part = if let Some((k, v)) = part.split_once('=') {
                let key = match k {
                    "c" => "color",
                    "t" => "thickness",
                    "lr" => "luma_radius",
                    "lp" => "luma_power",
                    "cr" => "chroma_radius",
                    "cp" => "chroma_power",
                    _ => k,
                };
                format!("{key}={v}")
            } else {
                part.to_owned()
            };
            parts.push(part)
        }
        let args = parts.join(":");
        let vars = [
            ("iw", iw as i64),
            ("ih", ih as i64),
            ("in_w", iw as i64),
            ("in_h", ih as i64),
        ];
        let operation = match name {
            "drawbox" => {
                let [x, y, w, h, c, t] = geometry::parameters(
                    &args,
                    ["x", "y", "w", "h", "color", "thickness"],
                    ["0", "0", "iw", "ih", "black", "3"],
                )?;
                let num =
                    |a: &str| -> Result<usize> { Ok(usize::try_from(geometry::eval(a, &vars)?)?) };
                let (x, y, w, h) = (num(x)?, num(y)?, num(w)?, num(h)?);
                let t = if t == "fill" { usize::MAX } else { num(t)? };
                Effect::Box {
                    x,
                    y,
                    w: if w == 0 { iw as usize } else { w },
                    h: if h == 0 { ih as usize } else { h },
                    t,
                    color: color(c, range)?,
                }
            }
            "eq" => {
                let [contrast, brightness, saturation, gamma] = geometry::parameters(
                    &args,
                    ["contrast", "brightness", "saturation", "gamma"],
                    ["1", "0", "1", "1"],
                )?;
                let (contrast, brightness, saturation, gamma) = (
                    contrast.parse::<f64>()?,
                    brightness.parse::<f64>()?,
                    saturation.parse::<f64>()?,
                    gamma.parse::<f64>()?,
                );
                if !(-1000.0..=1000.).contains(&contrast)
                    || !(-1.0..=1.).contains(&brightness)
                    || !(0.0..=3.).contains(&saturation)
                    || !(0.1..=10.).contains(&gamma)
                {
                    return Err("eq 参数超出范围".into());
                }
                let mut lut = Box::new([[0; 256]; 3]);
                for (i, table) in lut.iter_mut().enumerate() {
                    let (c, b, g) = if i == 0 {
                        (contrast, brightness, gamma)
                    } else {
                        (saturation, 0., 1.)
                    };
                    for (n, entry) in table.iter_mut().enumerate() {
                        let value = (n as f64 / 255. - 0.5) * c + 0.5 + b;
                        *entry = (value.max(0.).powf(1. / g) * 256.) as u8
                    }
                }
                Effect::Equalize(lut)
            }
            "removegrain" => Effect::RemoveGrain(grain::Grain::parse(&args)?),
            "boxblur" => {
                let [lr, lp, cr, cp] = geometry::parameters(
                    &args,
                    ["luma_radius", "luma_power", "chroma_radius", "chroma_power"],
                    ["2", "2", "", ""],
                )?;
                let lr = lr.parse::<usize>()?;
                let lp = lp.parse::<usize>()?;
                let cr = if cr.is_empty() { lr } else { cr.parse()? };
                let cp = if cp.is_empty() { lp } else { cp.parse()? };
                if lp > 16
                    || cp > 16
                    || lr > iw.min(ih) as usize / 2
                    || cr > (iw >> sx).min(ih >> sy) as usize / 2
                {
                    return Err("boxblur 半径或次数超过限制".into());
                }
                Effect::Blur([(lr, lp), (cr, cp)])
            }
            _ => return Err("未知图像滤镜".into()),
        };
        Ok(Self { operation, enable })
    }
    pub fn apply(&mut self, mut frame: Rc<VideoFrame>) -> Result<Rc<VideoFrame>> {
        if let Some(enable) = &mut self.enable
            && enable.apply(frame.clone())?.is_none()
        {
            return Ok(frame);
        }
        let v = Rc::make_mut(&mut frame);
        for i in 0..3 {
            let (width, height, stride) = plane(v, i)?;
            let (sx, sy) = shifts(v.format, i)?;
            let data = &mut v.planes[i];
            match &self.operation {
                &Effect::Box {
                    x,
                    y,
                    w,
                    h,
                    t,
                    color,
                } => {
                    let a = u32::from(color[3]);
                    let target = u32::from(color[i]);
                    let left = x >> sx;
                    let top = y >> sy;
                    let right = (x + w).div_ceil(1 << sx).min(width);
                    let bottom = (y + h).div_ceil(1 << sy).min(height);
                    for row in top..bottom {
                        for col in left..right {
                            let xx = (col << sx).saturating_sub(x);
                            let yy = (row << sy).saturating_sub(y);
                            if xx < t
                                || yy < t
                                || xx >= w.saturating_sub(t)
                                || yy >= h.saturating_sub(t)
                            {
                                let p = &mut data[row * stride + col];
                                *p = ((u32::from(*p) * (255 - a) + target * a) / 255) as u8
                            }
                        }
                    }
                }
                Effect::Equalize(lut) => {
                    for row in data.chunks_exact_mut(stride).take(height) {
                        for p in &mut row[..width] {
                            *p = lut[i][*p as usize]
                        }
                    }
                }
                Effect::RemoveGrain(grain) => grain.plane(i, data, width, height, stride)?,
                Effect::Blur(values) => {
                    let (radius, count) = values[usize::from(i != 0)];
                    if radius == 0 || count == 0 {
                        continue;
                    }
                    let mut scratch = vec![0; width.max(height)];
                    for row in data.chunks_exact_mut(stride).take(height) {
                        blur_line(row, 1, &mut scratch[..width], radius, count)
                    }
                    for x in 0..width {
                        blur_line(
                            &mut data[x..],
                            stride,
                            &mut scratch[..height],
                            radius,
                            count,
                        )
                    }
                }
            }
        }
        Ok(frame)
    }
}
fn blur_line(data: &mut [u8], stride: usize, tmp: &mut [u8], radius: usize, count: usize) {
    // 采用对称边界和滑动窗口，同一行列的额外空间与长度成正比。
    let n = tmp.len();
    let size = (radius * 2 + 1) as u32;
    let index = |i: usize| {
        if i < radius {
            radius - 1 - i
        } else if i - radius >= n {
            2 * n + radius - 1 - i
        } else {
            i - radius
        }
    };
    for _ in 0..count {
        let mut sum = (0..2 * radius)
            .map(|i| u32::from(data[index(i) * stride]))
            .sum::<u32>();
        for (i, v) in tmp.iter_mut().enumerate() {
            sum += u32::from(data[index(i + 2 * radius) * stride]);
            *v = ((sum + radius as u32) / size) as u8;
            sum -= u32::from(data[index(i) * stride]);
        }
        for (i, &v) in tmp.iter().enumerate() {
            data[i * stride] = v
        }
    }
}

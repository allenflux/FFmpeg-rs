// SPDX-License-Identifier: LGPL-2.1-or-later
//! drawbox 和 drawgrid。分量顺序由 Image 统一为 RGB(A) 或 YUV(A)，
//! 网格的负偏移、子采样色度的重复混合与 vf_drawbox 保持一致。
use super::*;
use crate::eval::Formula;

pub(crate) struct Paint {
    grid: bool,
    rect: [i32; 5],
    color: [u16; 4],
    invert: bool,
    replace: bool,
    enable: Option<Formula>,
}
fn ccir([r, g, b, a]: [u8; 4]) -> [u16; 4] {
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    // colorspace.h 中 10 位定点的 BT.601 视频范围系数。色度在半整数处向下舍入。
    [
        16 + ((263 * r + 516 * g + 100 * b + 512) >> 10) as u16,
        (128 + ((-152 * r - 298 * g + 450 * b + 511) >> 10)) as u16,
        (128 + ((450 * r - 377 * g - 73 * b + 511) >> 10)) as u16,
        u16::from(a),
    ]
}
impl Paint {
    pub fn parse(grid: bool, opts: &str, fmt: Format, (w, h): Size) -> Result<Self> {
        if fmt.0.count < 3 || fmt.depth() != 8 || fmt.float() {
            return Err("绘框需要 8 位彩色像素".into());
        }
        let mut expr = ["0", "0", "0", "0", if grid { "1" } else { "3" }];
        let mut color = "black";
        let mut replace = false;
        let mut enable = None;
        for (key, v) in scope::fields(opts, &["x", "y", "w", "h", "c", "t", "replace"]) {
            match key {
                "x" => expr[0] = v,
                "y" => expr[1] = v,
                "width" | "w" => expr[2] = v,
                "height" | "h" => expr[3] = v,
                "thickness" | "t" => expr[4] = v,
                "color" | "c" => color = v,
                "replace" => replace = scope::boolean(v)?,
                "enable" => {
                    enable = Some(
                        Formula::compile(v, &["n", "t", "w", "h"])
                            .map_err(|_| "无效的绘框启用条件")?,
                    )
                }
                _ => return Err(format!("无效的绘框选项 {key}").into()),
            }
        }
        let iw = w as f64;
        let ih = h as f64;
        let vars = [
            "x", "y", "w", "h", "t", "dar", "sar", "iw", "ih", "in_w", "in_h", "hsub", "vsub",
            "fill",
        ];
        let mut values = [f64::NAN; 14];
        values[5..13].copy_from_slice(&[
            iw / ih,
            1.,
            iw,
            ih,
            iw,
            ih,
            f64::from(fmt.0.sx),
            f64::from(fmt.0.sy),
        ]);
        let mut formulas = expr
            .iter()
            .map(|s| Formula::compile(s, &vars).map_err(|_| "绘框表达式无效"))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        // 坐标与尺寸可以相互引用，上游在第六次计算后检查最终取值。
        for _ in 0..6 {
            for (i, e) in formulas.iter_mut().enumerate() {
                values[13] = match i {
                    0 => iw,
                    1 => ih,
                    2 => iw - values[0].trunc(),
                    3 => ih - values[1].trunc(),
                    _ => f64::from(i32::MAX),
                };
                values[i] = e.evaluate(&values).map_err(|_| "绘框表达式求值失败")?;
            }
        }
        let mut rect = [0; 5];
        for (i, v) in rect.iter_mut().enumerate() {
            let max = if i == 4 { i32::MAX } else { i32::MAX / 4 };
            if !values[i].is_finite() || values[i].abs() > f64::from(max) {
                return Err("绘框坐标、尺寸或线宽越界".into());
            }
            *v = values[i] as i32;
        }
        if rect[2] <= 0 {
            rect[2] = w.try_into()?;
        }
        if rect[3] <= 0 {
            rect[3] = h.try_into()?;
        }
        let invert = color == "invert";
        let rgba = if invert {
            [0; 4]
        } else {
            crate::convert::parse_color(color).ok_or("无效的绘框颜色")?
        };
        Ok(Self {
            grid,
            rect,
            color: if fmt.rgb() {
                rgba.map(u16::from)
            } else {
                ccir(rgba)
            },
            invert,
            replace: replace && fmt.0.count == 4,
            enable,
        })
    }
    pub fn run(&mut self, mut image: Image, n: i64, time: f64) -> Result<Image> {
        let (w, h) = image.size;
        if let Some(f) = &mut self.enable
            && f.evaluate(&[n as f64, time, w as f64, h as f64])
                .map_err(|_| "绘框启用条件求值失败")?
                == 0.
        {
            return Ok(image);
        }
        let [x0, y0, bw, bh, t] = self.rect;
        let rgb = image.fmt.rgb();
        let (sx, sy) = (image.fmt.0.sx, image.fmt.0.sy);
        let stride = image.fmt.dims(image.size, 1).0;
        let alpha = f64::from(self.color[3]) / 255.;
        let alpha_f = f32::from(self.color[3]) / 255.;
        for y in 0..h {
            let dy = y as i32 - y0;
            if !self.grid && !(0..bh).contains(&dy) {
                continue;
            }
            for x in 0..w {
                let dx = x as i32 - x0;
                if self.grid {
                    if dx.rem_euclid(bw) >= t && dy.rem_euclid(bh) >= t {
                        continue;
                    }
                } else if !(0..bw).contains(&dx)
                    || dx.min(bw - 1 - dx).min(dy).min(bh - 1 - dy) >= t
                {
                    continue;
                }
                let i = y * w + x;
                if self.invert {
                    for p in &mut image.planes[..if rgb { 3 } else { 1 }] {
                        p[i] = 255 - p[i];
                    }
                    continue;
                }
                let j = (y >> sy) * stride + (x >> sx);
                for (k, p) in image
                    .planes
                    .iter_mut()
                    .take(if self.replace { 4 } else { 3 })
                    .enumerate()
                {
                    let v = &mut p[if k == 1 || k == 2 { j } else { i }];
                    *v = if self.replace {
                        self.color[k]
                    } else if rgb {
                        ((1. - alpha_f) * f32::from(*v) + alpha_f * f32::from(self.color[k])) as u16
                    } else {
                        ((1. - alpha) * f64::from(*v) + alpha * f64::from(self.color[k])) as u16
                    };
                }
            }
        }
        Ok(image)
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later
//! 逐平面计算 geq 的坐标表达式。复用 libavutil 接口背后的表达式解析器。
use super::*;
use crate::eval::Formula;

pub(crate) struct Geq(Vec<Formula>);

impl Geq {
    pub fn parse(spec: &str, fmt: Format) -> Result<Self> {
        if fmt.float() || fmt.0.planes() != fmt.0.count as usize || fmt.depth() < 8 {
            return Err("geq 需要整数平面格式".into());
        }
        let mut channels = [None; 4];
        for field in spec.split(':') {
            let (name, value) = field.split_once('=').ok_or("geq 需要平面名和表达式")?;
            let i = match (name, fmt.rgb()) {
                ("r" | "red", true) | ("lum" | "lum_expr", false) => 0,
                ("g" | "green", true) | ("cb" | "cb_expr", false) => 1,
                ("b" | "blue", true) | ("cr" | "cr_expr", false) => 2,
                ("a" | "alpha_expr", _) => 3,
                _ => return Err("geq 平面名与像素格式不匹配".into()),
            };
            channels[i] = Some(value);
        }
        if !fmt.rgb() {
            channels[1] = channels[1].or(channels[2]).or(channels[0]);
            channels[2] = channels[2].or(channels[1]);
        }
        let mut planes = Vec::new();
        for (i, expr) in channels.into_iter().take(fmt.0.count as usize).enumerate() {
            let default_alpha = ((1u32 << fmt.depth()) - 1).to_string();
            let expr = if i == 3 {
                expr.unwrap_or(&default_alpha)
            } else {
                expr.ok_or("缺少 geq 分量表达式")?
            };
            planes.push(
                Formula::compile(expr, &["X", "Y", "W", "H", "N", "SW", "SH", "T"])
                    .map_err(|_| "geq 表达式无效或包含未实现的函数")?,
            );
        }
        Ok(Self(planes))
    }
}

impl Image {
    pub fn geq(mut self, filter: &mut Geq, index: i64, time: f64) -> Result<Self> {
        let mask = ((1u32 << self.fmt.depth()) - 1) as u16;
        for (i, expr) in filter.0.iter_mut().enumerate() {
            let (w, h) = self.fmt.dims(self.size, i);
            let mut variables = [
                0.,
                0.,
                w as f64,
                h as f64,
                index as f64,
                w as f64 / self.size.0 as f64,
                h as f64 / self.size.1 as f64,
                time,
            ];
            for (y, row) in self.planes[i].chunks_exact_mut(w).enumerate() {
                variables[1] = y as f64;
                for (x, sample) in row.iter_mut().enumerate() {
                    variables[0] = x as f64;
                    let v = expr
                        .evaluate(&variables)
                        .map_err(|_| "geq 表达式求值失败")?;
                    *sample = (v as i64 as u16) & mask;
                }
            }
        }
        Ok(self)
    }
}

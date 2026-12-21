// SPDX-License-Identifier: LGPL-2.1-or-later
//! 基于元数据绘图。参考 f_drawgraph.c，每个输入帧只滚动一次。
//! 画布独立保留，已经传给下游的帧不引用下一帧的可写像素。
use super::*;
use crate::eval::Formula;

pub(crate) struct Metadata {
    key: String,
    value: Option<String>,
    mode: usize,
    enabled: Option<Formula>,
}
impl Metadata {
    /// 按启用条件更新本帧的键值。复用已有解析器，避免探测与绘图的条件不一致。
    pub fn apply(
        &mut self,
        tags: &mut Vec<(String, String)>,
        n: i64,
        t: f64,
        (w, h): Size,
    ) -> Result<()> {
        if let Some(expr) = &mut self.enabled
            && expr
                .evaluate(&[n as f64, t, w as f64, h as f64])
                .map_err(|_| "元数据表达式无效")?
                .abs()
                < 0.5
        {
            return Ok(());
        }
        let pos = tags
            .iter()
            .position(|(k, _)| k.eq_ignore_ascii_case(&self.key));
        match (self.mode, pos) {
            (3, _) if self.key.is_empty() => tags.clear(),
            (3, Some(i)) => {
                tags.swap_remove(i);
            }
            (1, None) | (2, Some(_)) => {
                if let Some(i) = pos {
                    tags.swap_remove(i);
                }
                if let Some(v) = &self.value {
                    tags.push((self.key.clone(), v.clone()));
                }
            }
            _ => (),
        }
        Ok(())
    }

    pub fn parse(opts: &str) -> Result<Self> {
        let mut key = String::new();
        let mut value = None;
        let mut mode = 0;
        let mut enabled = None;
        for (k, v) in fields(opts, &["mode", "key", "value"]) {
            let v = v.trim_matches('\'');
            match k {
                "key" => key = v.into(),
                "value" => value = Some(v.to_string()),
                "mode" => mode = choice(v, &["select", "add", "modify", "delete"])?,
                "enable" => {
                    enabled = Some(
                        Formula::compile(v, &["n", "t", "w", "h"])
                            .map_err(|_| "无效的 metadata 时间表达式")?,
                    )
                }
                _ => return Err(format!("不支持的 metadata 参数 {k}").into()),
            }
        }
        if mode == 0
            || (mode != 3 && (key.is_empty() || value.is_none()))
            || (mode == 3 && value.is_some())
        {
            return Err("此路径只接受添加、修改和按键移除元数据".into());
        }
        Ok(Self {
            key,
            value,
            mode,
            enabled,
        })
    }
}

pub(crate) struct DrawGraph {
    keys: [String; 4],
    fg: [Formula; 4],
    bg: [u16; 4],
    min: f32,
    max: f32,
    mode: usize,
    slide: Slide,
    pub size: Size,
    pub rate: (i32, i32),
    meta: Vec<Metadata>,
    canvas: Option<Image>,
    previous: [Option<usize>; 4],
    pos: usize,
}
fn color(expr: &str) -> Result<Formula> {
    Formula::compile(expr, &["MAX", "MIN", "VAL"]).map_err(|_| "无效的前景色表达式".into())
}
impl DrawGraph {
    pub fn parse(opts: &str, meta: Vec<Metadata>) -> Result<Self> {
        let mut g = Self {
            keys: Default::default(),
            fg: [
                color("0xffff0000")?,
                color("0xff00ff00")?,
                color("0xffff00ff")?,
                color("0xffffff00")?,
            ],
            bg: [255; 4],
            min: -1.,
            max: 1.,
            mode: 2,
            slide: Slide::Frame,
            size: (900, 256),
            rate: (25, 1),
            meta,
            canvas: None,
            previous: [None; 4],
            pos: 0,
        };
        for (k, v) in fields(
            opts,
            &[
                "m1", "fg1", "m2", "fg2", "m3", "fg3", "m4", "fg4", "bg", "min", "max", "mode",
                "slide", "size", "rate",
            ],
        ) {
            let v = v.trim_matches('\'');
            match k {
                "m1" | "m2" | "m3" | "m4" => g.keys[(k.as_bytes()[1] - b'1') as usize] = v.into(),
                "fg1" | "fg2" | "fg3" | "fg4" => {
                    g.fg[(k.as_bytes()[2] - b'1') as usize] = color(v)?
                }
                "bg" => {
                    g.bg = crate::convert::parse_color(v)
                        .ok_or("非法背景色")?
                        .map(u16::from)
                }
                "min" => g.min = v.parse()?,
                "max" => g.max = v.parse()?,
                "mode" => g.mode = choice(v, &["bar", "dot", "line"])?,
                "slide" => g.slide = Slide::parse(v)?,
                "size" | "s" => {
                    let (w, h) = crate::avformat::video_size(v).ok_or("无效的图表尺寸")?;
                    g.size = (w.try_into()?, h.try_into()?);
                }
                "rate" | "r" => g.rate = crate::options::frame_rate(v)?,
                _ => return Err(format!("不支持的 drawgraph 参数 {k}").into()),
            }
        }
        if g.slide == Slide::Picture || !(g.max - g.min).is_finite() || g.min >= g.max {
            return Err("不支持此绘图模式或数值范围".into());
        }
        check_size(Format::parse("rgba")?, g.size)?;
        Ok(g)
    }
    pub fn run(&mut self, input: Image, n: i64, t: f64) -> Result<Image> {
        let mut values: [Option<f32>; 4] = [None; 4];
        let mut present = [false; 4];
        for op in &mut self.meta {
            if let Some(enable) = &mut op.enabled {
                let v = enable
                    .evaluate(&[n as f64, t, input.size.0 as f64, input.size.1 as f64])
                    .map_err(|_| "元数据表达式计算失败")?;
                if v.abs() < 0.5 {
                    continue;
                }
            }
            for (i, key) in self.keys.iter().enumerate() {
                if !op.key.is_empty() && !key.eq_ignore_ascii_case(&op.key) {
                    continue;
                }
                if op.mode == 1 && present[i] || op.mode == 2 && !present[i] {
                    continue;
                }
                present[i] = op.mode != 3;
                values[i] = op
                    .value
                    .as_ref()
                    .and_then(|s| s.parse::<f32>().ok())
                    .filter(|v| v.is_finite());
            }
        }
        let mut img = match self.canvas.take() {
            Some(img) => img,
            None => canvas(Format::parse("rgba")?, self.size, self.bg)?,
        };
        let (w, h) = self.size;
        let mut fresh = true;
        for (i, val) in values.into_iter().enumerate() {
            let Some(val) = val else { continue };
            let v = val.clamp(self.min, self.max);
            let bits = self.fg[i]
                .evaluate(&[self.max as f64, self.min as f64, v as f64])
                .map_err(|_| "图表前景色计算失败")?;
            let ink = (bits as i64 as u32).to_le_bytes().map(u16::from);
            if fresh && (self.pos >= w || self.slide == Slide::Rscroll) {
                match self.slide {
                    Slide::Frame | Slide::Replace => {
                        self.pos = 0;
                        if self.slide == Slide::Frame {
                            for (p, b) in img.planes.iter_mut().zip(self.bg) {
                                p.fill(b);
                            }
                        }
                    }
                    Slide::Scroll | Slide::Rscroll => {
                        let right = self.slide == Slide::Rscroll;
                        self.pos = if right { 0 } else { w - 1 };
                        for plane in &mut img.planes {
                            for row in plane.chunks_exact_mut(w) {
                                if right {
                                    row.copy_within(..w - 1, 1);
                                } else {
                                    row.copy_within(1.., 0);
                                }
                            }
                        }
                    }
                    Slide::Picture => return Err("未实现单图模式".into()),
                }
            }
            let x = self.pos;
            let y = ((h - 1) as f32 * (1. - ((v - self.min) / (self.max - self.min)))) as usize;
            let point =
                |img: &Image, row: usize| std::array::from_fn(|p| img.planes[p][row * w + x]);
            let paint = |img: &mut Image, row: usize, color: [u16; 4]| {
                for (plane, v) in img.planes.iter_mut().zip(color) {
                    plane[row * w + x] = v;
                }
            };
            if fresh && self.slide != Slide::Frame {
                for row in 0..h {
                    paint(&mut img, row, self.bg);
                }
            }
            match self.mode {
                0 => {
                    let old = point(&img, y);
                    for row in y..h {
                        let stop = (old != self.bg && point(&img, row) != old)
                            || point(&img, (row + 1).min(h - 1)) != old;
                        paint(&mut img, row, ink);
                        if stop {
                            break;
                        }
                    }
                }
                1 => paint(&mut img, y, ink),
                _ => {
                    let prev = self.previous[i].replace(y).unwrap_or(y);
                    for row in prev.min(y)..=prev.max(y) {
                        paint(&mut img, row, ink);
                    }
                }
            }
            fresh = false;
        }
        self.pos = self.pos.saturating_add(1);
        self.canvas = Some(img.clone());
        Ok(img)
    }
}

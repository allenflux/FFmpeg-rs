//! 在配置阶段计算静态尺寸和位置，避免每帧解析表达式。与 libavutil 使用同一有界表达式求值器。
use super::{Result, Size};

pub(super) fn eval(s: &str, vars: &[(&str, i64)]) -> Result<i64> {
    let s = s.trim().trim_matches(char::from(39)).replace("\\,", ",");
    let names = vars.iter().map(|v| v.0).collect::<Vec<_>>();
    let values = vars.iter().map(|v| v.1 as f64).collect::<Vec<_>>();
    let n = crate::eval::Formula::compile(&s, &names)
        .and_then(|mut e| e.evaluate(&values))
        .map_err(|_| format!("无效的滤镜计算式 {s}"))?;
    if !(-2.0..=16384.).contains(&n) {
        return Err(format!("无效的滤镜尺寸或位置 {s}").into());
    }
    Ok(n as i64)
}

pub(super) fn parameters<'a, const N: usize>(
    args: &'a str,
    names: [&str; N],
    mut values: [&'a str; N],
) -> Result<[&'a str; N]> {
    if args.is_empty() {
        return Ok(values);
    }
    for (i, part) in args.split(':').enumerate() {
        if let Some((key, value)) = part.split_once('=') {
            let key = match key {
                "width" | "out_w" => "w",
                "height" | "out_h" => "h",
                _ => key,
            };
            let k = names
                .iter()
                .position(|&n| n == key)
                .ok_or_else(|| format!("未知滤镜参数 {key}"))?;
            values[k] = value;
        } else {
            *values.get_mut(i).ok_or("滤镜参数太多")? = part;
        }
    }
    Ok(values)
}

pub(super) fn overlay(args: &str, (w, h): Size, (ow, oh): Size) -> Result<Size> {
    let [x, y] = parameters(args, ["x", "y"], ["0", "0"])?;
    let vars = [
        ("W", w as i64),
        ("H", h as i64),
        ("w", ow as i64),
        ("h", oh as i64),
        ("main_w", w as i64),
        ("main_h", h as i64),
        ("overlay_w", ow as i64),
        ("overlay_h", oh as i64),
    ];
    Ok((
        u32::try_from(eval(x, &vars)?)?,
        u32::try_from(eval(y, &vars)?)?,
    ))
}

pub(super) fn normalize(name: &str, args: &str, (iw, ih): Size) -> Result<String> {
    let vars = [
        ("iw", iw as i64),
        ("ih", ih as i64),
        ("in_w", iw as i64),
        ("in_h", ih as i64),
    ];
    match name {
        "null" if args.is_empty() => Ok(String::new()),
        "scale" => {
            let [w, h, flags] = parameters(args, ["w", "h", "flags"], ["iw", "ih", "bicubic"])?;
            if !flags.split('+').all(|s| {
                matches!(
                    s,
                    "bilinear" | "fast_bilinear" | "bicubic" | "neighbor" | "bitexact"
                )
            }) {
                return Err("当前仅支持双线性、双三次与最近邻缩放".into());
            }
            let mut w = eval(w, &vars)?;
            let mut h = eval(h, &vars)?;
            if w == 0 {
                w = iw as i64
            }
            if h == 0 {
                h = ih as i64
            }
            Ok(format!("scale={}:{}", w.max(-1), h.max(-1)))
        }
        "crop" | "pad" => {
            let defaults = if name == "crop" {
                ["iw", "ih", "(iw-ow)/2", "(ih-oh)/2"]
            } else {
                ["iw", "ih", "0", "0"]
            };
            let [w, h, x, y] = parameters(args, ["w", "h", "x", "y"], defaults)?;
            let (w, h) = (eval(w, &vars)?, eval(h, &vars)?);
            let mut ext = vars.to_vec();
            ext.extend([("ow", w), ("oh", h), ("out_w", w), ("out_h", h)]);
            let (x, y) = (eval(x, &ext)?, eval(y, &ext)?);
            if w <= 0 || h <= 0 || x < 0 || y < 0 {
                return Err("滤镜尺寸或位置越界".into());
            }
            let (iw, ih) = (iw as i64, ih as i64);
            if (name == "crop" && (x + w > iw || y + h > ih))
                || (name == "pad" && (x + iw > w || y + ih > h))
            {
                return Err("裁剪或填充区域越界".into());
            }
            Ok(format!("{name}={w}:{h}:{x}:{y}"))
        }
        "format" => Ok(format!(
            "format={}",
            args.strip_prefix("pix_fmts=").unwrap_or(args)
        )),
        "transpose" => Ok(format!(
            "transpose={}",
            args.strip_prefix("dir=").unwrap_or(args)
        )),
        "setrange" => Ok(format!(
            "setrange={}",
            args.strip_prefix("range=").unwrap_or(args)
        )),
        _ if args.is_empty() => Ok(name.to_owned()),
        _ => Err(format!("不支持的 {name} 参数 {args}").into()),
    }
}

// 叠加位置支持负坐标，超出画面的部分由合成器裁掉。表达式在配置时编译，
// 每帧只更新 t、n 等变量；enable 的帧号从 0 开始，overlay 位置的帧号从 1 开始。
pub(super) struct Position {
    x: crate::eval::Formula,
    y: crate::eval::Formula,
    enable: Option<crate::eval::Formula>,
    vars: [f64; 14],
    tb: f64,
    count: u64,
    fixed: Option<(i32, i32)>,
}

impl Position {
    pub fn new(args: &str, (w, h): Size, (ow, oh): Size, tb: f64) -> Result<Self> {
        let [x, y, enable, mode] =
            parameters(args, ["x", "y", "enable", "eval"], ["0", "0", "", "frame"])?;
        let parse = |s: &str, names: &[&str]| {
            crate::eval::Formula::compile(&s.trim_matches('\'').replace("\\,", ","), names)
                .map_err(|_| format!("无效的 overlay 参数 {s}"))
        };
        let names = [
            "W",
            "H",
            "w",
            "h",
            "main_w",
            "main_h",
            "overlay_w",
            "overlay_h",
            "hsub",
            "vsub",
            "n",
            "t",
            "x",
            "y",
        ];
        let mut position = Self {
            x: parse(x, &names)?,
            y: parse(y, &names)?,
            enable: (!enable.is_empty())
                .then(|| parse(enable, &["n", "t", "w", "h"]))
                .transpose()?,
            vars: [
                w as f64,
                h as f64,
                ow as f64,
                oh as f64,
                w as f64,
                h as f64,
                ow as f64,
                oh as f64,
                2.,
                2.,
                0.,
                f64::NAN,
                0.,
                0.,
            ],
            tb,
            count: 0,
            fixed: None,
        };
        match mode {
            "init" => position.fixed = Some(position.eval()?),
            "frame" => {}
            _ => return Err("overlay 的 eval 只能是 init 或 frame".into()),
        }
        Ok(position)
    }

    fn eval(&mut self) -> Result<(i32, i32)> {
        // 允许 x 引用 y，按原版的 x → y → x 顺序求值。
        self.vars[12] = self
            .x
            .evaluate(&self.vars)
            .map_err(|_| "overlay 横坐标运算无效")?;
        self.vars[13] = self
            .y
            .evaluate(&self.vars)
            .map_err(|_| "overlay 纵坐标运算无效")?;
        self.vars[12] = self
            .x
            .evaluate(&self.vars)
            .map_err(|_| "overlay 横坐标运算无效")?;
        Ok((self.vars[12] as i32 & !1, self.vars[13] as i32 & !1))
    }

    pub fn skip(&mut self) {
        self.count = self.count.saturating_add(1);
    }

    pub fn at(&mut self, pts: i64) -> Result<Option<(i32, i32)>> {
        let t = pts as f64 * self.tb;
        let n = self.count;
        self.skip();
        if let Some(enable) = &mut self.enable
            && enable
                .evaluate(&[n as f64, t, self.vars[0], self.vars[1]])
                .map_err(|_| "overlay 启用条件运算无效")?
                == 0.
        {
            return Ok(None);
        }
        self.vars[10] = self.count as f64;
        self.vars[11] = t;
        match self.fixed {
            Some(p) => Ok(Some(p)),
            None => self.eval().map(Some),
        }
    }
}

//! 在配置阶段计算静态尺寸和位置，避免每帧解析表达式。只支持整数四则运算。
use super::{Result, Size};

struct Expr<'a> {
    rest: &'a str,
    vars: &'a [(&'a str, i64)],
}

impl Expr<'_> {
    fn read(&mut self, min: u8, depth: u8) -> Result<i64> {
        if depth > 16 {
            return Err("滤镜表达式嵌套过深".into());
        }
        self.rest = self.rest.trim_start();
        let mut left = if let Some(s) = self.rest.strip_prefix('(') {
            self.rest = s;
            let n = self.read(0, depth + 1)?;
            self.rest = self
                .rest
                .trim_start()
                .strip_prefix(')')
                .ok_or("滤镜表达式括号不匹配")?;
            n
        } else if let Some(s) = self.rest.strip_prefix('-') {
            self.rest = s;
            self.read(3, depth + 1)?
                .checked_neg()
                .ok_or("位置计算溢出")?
        } else {
            let n = self
                .rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count();
            let (name, rest) = self.rest.split_at(n);
            self.rest = rest;
            self.vars
                .iter()
                .find(|(k, _)| *k == name)
                .map(|p| p.1)
                .or_else(|| name.parse().ok())
                .ok_or_else(|| format!("不支持的滤镜表达式 {name}"))?
        };
        loop {
            self.rest = self.rest.trim_start();
            let op = self.rest.as_bytes().first().copied();
            let prec = match op {
                Some(b'+' | b'-') => 1,
                Some(b'*' | b'/') => 2,
                _ => break,
            };
            if prec < min {
                break;
            }
            self.rest = &self.rest[1..];
            let rhs = self.read(prec + 1, depth + 1)?;
            left = match op {
                Some(b'+') => left.checked_add(rhs),
                Some(b'-') => left.checked_sub(rhs),
                Some(b'*') => left.checked_mul(rhs),
                _ => left.checked_div(rhs),
            }
            .ok_or("滤镜表达式除零或溢出")?;
        }
        Ok(left)
    }
}

fn eval(s: &str, vars: &[(&str, i64)]) -> Result<i64> {
    let mut expr = Expr {
        rest: s.trim().trim_matches('\''),
        vars,
    };
    let n = expr.read(0, 0)?;
    if !expr.rest.trim().is_empty() || !(-2..=16384).contains(&n) {
        return Err(format!("无效的滤镜尺寸或位置 {s}").into());
    }
    Ok(n)
}

fn parameters<'a, const N: usize>(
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
            let [w, h, flags] = parameters(args, ["w", "h", "flags"], ["iw", "ih", "bilinear"])?;
            if !matches!(flags, "bilinear" | "fast_bilinear") {
                return Err("当前仅支持双线性缩放".into());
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
        "setrange" => Ok(format!("setrange={args}")),
        _ if args.is_empty() => Ok(name.to_owned()),
        _ => Err(format!("不支持的 {name} 参数 {args}").into()),
    }
}

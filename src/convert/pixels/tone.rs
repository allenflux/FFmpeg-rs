// SPDX-License-Identifier: LGPL-2.1-or-later
//! 按逻辑色彩分量处理，独立于打包顺序和内存中实际的平面序号。
use super::*;
mod curves;
mod neighborhood;
use neighborhood::Neighborhood;

pub(crate) enum Tone {
    Curves([Vec<u16>; 3]),
    Levels([[f64; 4]; 4]),
    Spatial(Neighborhood),
}
fn options<'a>(args: &'a str, keys: &'a [&'a str]) -> impl Iterator<Item = (&'a str, &'a str)> {
    args.split(':')
        .enumerate()
        .filter(|(_, v)| !v.is_empty())
        .map(move |(i, v)| {
            let (k, v) = v
                .split_once('=')
                .unwrap_or((keys.get(i).copied().unwrap_or(""), v));
            (k, v.trim_matches('\''))
        })
}
impl Tone {
    pub(crate) fn accepts(name: &str) -> bool {
        matches!(
            name,
            "curves" | "colorlevels" | "median" | "colorcorrect" | "deblock" | "deband" | "gblur"
        )
    }
    pub(crate) fn parse(name: &str, args: &str, fmt: Format) -> Result<Self> {
        if fmt.float() || fmt.depth() < 8 || fmt.depth() > 16 {
            return Err("该滤镜要求 8 至 16 位整数分量".into());
        }
        match name {
            "curves" if fmt.rgb() => Ok(Self::Curves(curves::parse(args, fmt.depth())?)),
            "colorlevels" if fmt.rgb() => {
                let mut levels = [[0.0, 1.0, 0.0, 1.0]; 4];
                for (k, v) in options(
                    args,
                    &[
                        "rimin", "gimin", "bimin", "aimin", "rimax", "gimax", "bimax", "aimax",
                        "romin", "gomin", "bomin", "aomin", "romax", "gomax", "bomax", "aomax",
                    ],
                ) {
                    if k == "preserve" && matches!(v, "0" | "none") {
                        continue;
                    }
                    let mut key = k.chars();
                    let c = key
                        .next()
                        .and_then(|v| "rgba".find(v))
                        .ok_or("无效的色阶分量")?;
                    let index = match key.as_str() {
                        "imin" => 0,
                        "imax" => 1,
                        "omin" => 2,
                        "omax" => 3,
                        _ => return Err("无效的色阶选项".into()),
                    };
                    let val = v.parse::<f64>()?;
                    if !(if index < 2 { -1.0 } else { 0.0 }..=1.0).contains(&val) {
                        return Err("色阶参数越界".into());
                    }
                    levels[c][index] = val;
                }
                Ok(Self::Levels(levels))
            }
            _ => Neighborhood::parse(name, args, fmt).map(Self::Spatial),
        }
    }
}
impl Image {
    pub fn tone(mut self, tone: &Tone) -> Result<Self> {
        let max = (1i32 << self.fmt.depth()) - 1;
        if max < 65535 && self.planes.iter().flatten().any(|&v| i32::from(v) > max) {
            return Err("像素分量超过格式位深".into());
        }
        match tone {
            Tone::Curves(tables) => {
                for (plane, lut) in self.planes.iter_mut().zip(tables) {
                    for v in plane {
                        *v = lut[usize::from(*v)];
                    }
                }
            }
            Tone::Spatial(spatial) => spatial.apply(&mut self)?,
            Tone::Levels(levels) => {
                for (plane, r) in self.planes.iter_mut().zip(levels) {
                    if plane.is_empty() {
                        continue;
                    }
                    let [mut low, mut high, start, end] =
                        r.map(|v| (v * f64::from(max)).round_ties_even() as i32);
                    if low < 0 {
                        low = i32::from(*plane.iter().min().ok_or("色阶没有数据")?);
                    }
                    if high < 0 {
                        high = i32::from(*plane.iter().max().ok_or("色阶没有数据")?);
                    }
                    let gain = (f64::from(end - start) / f64::from(high - low)) as f32;
                    for v in plane {
                        let out = ((i32::from(*v) - low) as f32 * gain + start as f32) as i32;
                        *v = out.clamp(0, max) as u16;
                    }
                }
            }
        }
        Ok(self)
    }
}

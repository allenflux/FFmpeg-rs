// SPDX-License-Identifier: LGPL-2.1-or-later
//! 直接从拆开的像素分量计算滤镜统计数据，不依赖解码器的行填充和主机端序。
//! 每个分析器保留自己的历史帧，探测结束后随滤镜链释放。
use super::scope::{boolean, fields};
use super::*;
mod photo;
mod signal;
pub(crate) use photo::Photo;

pub(crate) type Tags = Vec<(String, String)>;
pub(crate) enum Analysis {
    Bbox(u16),
    Noise(u8),
    Entropy(bool),
    Black {
        pixel: f64,
        ratio: f64,
        alpha: bool,
        active: bool,
    },
    Corr,
    Signal {
        flags: u8,
        previous: Option<Box<Image>>,
    },
    Scene {
        threshold: f64,
        pass: bool,
        previous: Option<Box<Image>>,
        distance: f64,
    },
}
fn fraction(s: &str) -> Result<f64> {
    let v = s.parse()?;
    if !(0.0..=1.0).contains(&v) {
        return Err("比例参数越界".into());
    }
    Ok(v)
}
fn timestamp(t: f64) -> String {
    let s = format!("{t:.6}");
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}
fn fixed(x: f64) -> String {
    format!("{x:.6}")
}
impl Analysis {
    pub fn parse(name: &str, opts: &str) -> Result<Self> {
        Ok(match name {
            "bbox" => {
                let n = if opts.is_empty() {
                    16
                } else {
                    opts.strip_prefix("min_val=").unwrap_or(opts).parse()?
                };
                Self::Bbox(n)
            }
            "bitplanenoise" => {
                let mut bit = 1;
                for (k, v) in fields(opts, &["bitplane", "filter"]) {
                    match k {
                        "bitplane" => bit = v.parse()?,
                        "filter" if !boolean(v)? => (),
                        _ => return Err("不支持的位平面选项".into()),
                    }
                }
                if !(1..=16).contains(&bit) {
                    return Err("位平面应在 1 到 16 之间".into());
                }
                Self::Noise(bit)
            }
            "entropy" => Self::Entropy(match opts.strip_prefix("mode=").unwrap_or(opts) {
                "" | "0" | "normal" => false,
                "1" | "diff" => true,
                _ => return Err("无效的熵统计模式".into()),
            }),
            "blackdetect" => {
                let (mut pixel, mut ratio, mut alpha) = (0.10, 0.98, false);
                for (k, v) in fields(opts, &["d", "pic_th", "pix_th", "alpha"]) {
                    match k {
                        "d" | "black_min_duration" => {
                            crate::options::seconds(v)?;
                        } // 最小时长只影响日志。
                        "pix_th" | "pixel_black_th" => pixel = fraction(v)?,
                        "pic_th" | "picture_black_ratio_th" => ratio = fraction(v)?,
                        "alpha" => alpha = boolean(v)?,
                        _ => return Err("未知的黑场检测选项".into()),
                    }
                }
                Self::Black {
                    pixel,
                    ratio,
                    alpha,
                    active: false,
                }
            }
            "scdet" => {
                let (mut threshold, mut pass) = (10., false);
                for (k, v) in fields(opts, &["threshold", "sc_pass"]) {
                    match k {
                        "threshold" | "t" => threshold = v.parse()?,
                        "sc_pass" | "s" => pass = boolean(v)?,
                        _ => return Err("未知的场景切换选项".into()),
                    }
                }
                if !(0.0..=100.0).contains(&threshold) {
                    return Err("场景阈值越界".into());
                }
                Self::Scene {
                    threshold,
                    pass,
                    previous: None,
                    distance: 0.,
                }
            }
            "signalstats" => Self::Signal {
                flags: signal::flags(opts)?,
                previous: None,
            },
            "corr" if opts.is_empty() => Self::Corr,
            _ => return Err(format!("不支持的视频分析滤镜 {name}").into()),
        })
    }
    pub fn retains_frame(&self) -> bool {
        matches!(self, Self::Signal { .. } | Self::Scene { .. })
    }
    pub fn run(
        &mut self,
        img: &Image,
        reference: Option<&Image>,
        t: f64,
        tags: &mut Tags,
    ) -> Result<bool> {
        let fmt = img.fmt;
        let (w, h) = img.size;
        let depth = fmt.depth();
        let bins = 1usize << depth;
        if fmt.float() || fmt.0.count as usize != fmt.0.planes() {
            return Err("像素统计要求整数平面格式".into());
        }
        let logical = |p: usize| if fmt.rgb() { [1, 2, 0, 3][p] } else { p };
        let names = if fmt.rgb() { b"RGBA" } else { b"YUVA" };
        match self {
            Self::Bbox(min) => {
                if fmt.rgb() {
                    return Err("包围盒要求亮度平面".into());
                }
                let (mut x1, mut x2, mut y1, mut y2) = (w, 0, h, 0);
                for (y, row) in img.planes[0].chunks_exact(w).enumerate() {
                    if let Some(x) = row.iter().position(|v| v > min) {
                        x1 = x1.min(x);
                        x2 = x2.max(row.iter().rposition(|v| v > min).unwrap_or(x));
                        y1 = y1.min(y);
                        y2 = y;
                    }
                }
                if x1 < w {
                    for (k, v) in [
                        ("x1", x1),
                        ("x2", x2),
                        ("y1", y1),
                        ("y2", y2),
                        ("w", x2 + 1 - x1),
                        ("h", y2 + 1 - y1),
                    ] {
                        tags.push((format!("lavfi.bbox.{k}"), v.to_string()));
                    }
                }
            }
            Self::Noise(bit) => {
                let mask = 1u16 << (*bit - 1);
                for p in 0..fmt.0.count as usize {
                    let plane = logical(p);
                    let (w, h) = fmt.dims(img.size, plane);
                    let data = &img.planes[plane];
                    let mut same = 0usize;
                    // 边缘用同侧的斜下邻点，末行反向取上一行。
                    for y in 0..h {
                        let row = y * w;
                        let adj = if y + 1 < h {
                            row + w
                        } else {
                            row.saturating_sub(w)
                        };
                        for x in 0..w {
                            let (a, b) = if x == 0 {
                                (row + 1.min(w - 1), adj + 1.min(w - 1))
                            } else if x + 1 == w {
                                (row + x - 1, adj + x - 1)
                            } else {
                                (row + x - 1, row + x + 1)
                            };
                            let pixel = data[row + x] & mask;
                            let score = usize::from(data[a] & mask == pixel)
                                + usize::from(data[b] & mask == pixel)
                                + usize::from(data[adj + x] & mask == pixel);
                            same += usize::from(score >= 2);
                        }
                    }
                    let freq = f64::from(same as f32 / data.len() as f32);
                    tags.push((
                        format!("lavfi.bitplanenoise.{p}.{bit}"),
                        fixed(1. - 2. * (freq - 0.5).abs()),
                    ));
                }
            }
            Self::Entropy(diff) => {
                let mode = if *diff { "diff" } else { "normal" };
                let mut hist = vec![0usize; bins];
                for p in 0..fmt.0.count as usize {
                    hist.fill(0);
                    let data = &img.planes[logical(p)];
                    for &v in data {
                        hist[v as usize] += 1;
                    }
                    let mut entropy = 0f32;
                    for (i, &v) in hist.iter().enumerate() {
                        let n = if *diff {
                            v.abs_diff(hist[i.saturating_sub(1)])
                        } else {
                            v
                        };
                        if n != 0 {
                            let probability = f64::from(n as f32 / data.len() as f32);
                            entropy =
                                (f64::from(entropy) - probability.log2() * probability) as f32;
                        }
                    }
                    let name = names[fmt.0.comp[p].plane as usize] as char;
                    let entropy = f64::from(entropy);
                    tags.push((
                        format!("lavfi.entropy.entropy.{mode}.{name}"),
                        fixed(entropy),
                    ));
                    tags.push((
                        format!("lavfi.entropy.normalized_entropy.{mode}.{name}"),
                        fixed(entropy / f64::from(depth)),
                    ));
                }
            }
            Self::Black {
                pixel,
                ratio,
                alpha,
                active,
            } => {
                if (*alpha && fmt.0.count != 4) || fmt.rgb() {
                    return Err("黑场检测要求亮度或指定透明平面".into());
                }
                let full = *alpha || fmt.full();
                let cutoff = if full {
                    *pixel * (bins - 1) as f64
                } else {
                    (16. + *pixel * 219.) * (bins / 256) as f64
                } as u16;
                let data = &img.planes[if *alpha { 3 } else { 0 }];
                let black = data.iter().filter(|&&v| v <= cutoff).count() as f64
                    / data.len() as f64
                    >= *ratio;
                if *active != black {
                    let edge = if black { "start" } else { "end" };
                    tags.push((format!("lavfi.black_{edge}"), timestamp(t)));
                    *active = black;
                }
            }
            Self::Corr => {
                let other = reference.ok_or("相关性检测需要两路输入")?;
                if other.size != img.size || other.fmt.name() != fmt.name() {
                    return Err("相关性检测要求两路同格式同尺寸".into());
                }
                let mut avg = 0.;
                for (c, &name) in names.iter().take(fmt.0.count as usize).enumerate() {
                    let a = &img.planes[c];
                    let b = &other.planes[c];
                    let mean = |data: &[u16]| {
                        data.iter().map(|&v| f64::from(v)).sum::<f64>() / data.len() as f64
                    };
                    let (ma, mb) = (mean(a), mean(b));
                    let (mut ab, mut aa, mut bb) = (0., 0., 0.);
                    for (&u, &v) in a.iter().zip(b) {
                        let (x, y) = (f64::from(u) - ma, f64::from(v) - mb);
                        ab += x * y;
                        aa += x * x;
                        bb += y * y;
                    }
                    let score = if aa == 0. || bb == 0. {
                        f64::from(aa == bb)
                    } else {
                        (ab / (aa * bb).sqrt()).clamp(-1., 1.)
                    };
                    tags.push((format!("lavfi.corr.corr.{}", name as char), fixed(score)));
                    avg += score;
                }
                tags.push((
                    "lavfi.corr.corr_avg".into(),
                    fixed(avg / f64::from(fmt.0.count)),
                ));
            }
            Self::Signal { flags, previous } => {
                signal::analyze(img, previous.as_deref().unwrap_or(img), *flags, tags)?;
                *previous = Some(Box::new(img.clone()));
            }
            Self::Scene {
                threshold,
                pass,
                previous,
                distance,
            } => {
                let mut mafd = 0.;
                if let Some(prev) = previous {
                    let mut sad = 0u64;
                    let mut cnt = 0usize;
                    for i in 0..if fmt.rgb() { 3 } else { 1 } {
                        for (a, b) in img.planes[i].iter().zip(&prev.planes[i]) {
                            sad += u64::from(a.abs_diff(*b));
                        }
                        cnt += img.planes[i].len();
                    }
                    mafd = sad as f64 * 100. / (cnt as f64 * bins as f64);
                }
                let score = mafd.min((mafd - *distance).abs()).min(100.);
                *distance = mafd;
                *previous = Some(Box::new(img.clone()));
                tags.push(("lavfi.scd.mafd".into(), format!("{mafd:.3}")));
                tags.push(("lavfi.scd.score".into(), format!("{score:.3}")));
                if score >= *threshold {
                    tags.push(("lavfi.scd.time".into(), timestamp(t)));
                } else if *pass {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

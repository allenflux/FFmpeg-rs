// SPDX-License-Identifier: LGPL-2.1-or-later
//! PGMYUV 的同步空间滤镜图。分支按标签连接，先检查格式和所有中间图像的
//! 总预算，再逐帧执行。队列只保留本次输出及帧序模式的下一只眼。
use super::*;
use crate::convert::pixels::Pack;
use std::collections::HashMap;

pub(crate) fn accepts(spec: &str) -> bool {
    spec.split([',', ';', ']']).any(|token| {
        matches!(
            token.trim().split(['=', '[', ' ']).next(),
            Some(
                "framepack"
                    | "hstack"
                    | "vstack"
                    | "mergeplanes"
                    | "overlay"
                    | "alphamerge"
                    | "alphaextract"
            )
        )
    })
}
type Layout = (Format, Size);
enum Op {
    Unary(Vec<Step>),
    Extract,
    Merge,
    Map(u32),
    Pack(Pack),
    Overlay(i32, i32),
}
struct Node {
    implicit_scale: bool,
    passthrough: bool,
    a: usize,
    b: Option<usize>,
    op: Op,
    fmt: Format,
}
struct Plan {
    nodes: Vec<Node>,
    output: usize,
    layout: Layout,
    alternate: bool,
}
fn reference(links: &mut HashMap<String, usize>, k: &str) -> Result<usize> {
    let key = k
        .strip_suffix(":v:0")
        .or_else(|| k.strip_suffix(":v"))
        .unwrap_or(k);
    links
        .remove(key)
        .ok_or_else(|| format!("未知或重复使用的图像标签 {k}").into())
}
fn overlay(opts: &str, base: Format, (w, h): Size, (fw, fh): Size) -> Result<(Format, i32, i32)> {
    let (mut x, mut y, mut mode) = ("0", "0", "yuv420");
    for (i, p) in opts.split(':').filter(|p| !p.is_empty()).enumerate() {
        let (k, v) = p
            .split_once('=')
            .unwrap_or((["x", "y"].get(i).copied().unwrap_or(""), p));
        match k {
            "x" => x = v,
            "y" => y = v,
            "format" => mode = v,
            _ => return Err("不支持的叠加选项".into()),
        }
    }
    let fmt = Format::parse(match mode {
        "rgb" => "rgb24",
        "gbrp" => "gbrp",
        "yuv420" => "yuv420p",
        "yuv422" if base.name() != "yuv422p" => "yuva422p",
        "yuv422" => "yuv422p",
        "yuv444" if base.name() != "yuv444p" => "yuva444p",
        "yuv444" => "yuv444p",
        "yuv420p10" => "yuv420p10le",
        "yuv422p10" => "yuv422p10le",
        "yuv444p10" => "yuv444p10le",
        _ => return Err("不支持的叠加格式".into()),
    })?;
    let calc = |expr: &str| -> Result<i32> {
        let n = crate::eval::Formula::compile(
            expr,
            &[
                "W",
                "H",
                "w",
                "h",
                "main_w",
                "main_h",
                "overlay_w",
                "overlay_h",
            ],
        )
        .and_then(|mut f| f.evaluate(&[w, h, fw, fh, w, h, fw, fh].map(|v| v as f64)))
        .map_err(|_| "叠加坐标表达式无效")?;
        if !n.is_finite() || n.abs() > i32::MAX as f64 {
            return Err("叠加坐标越界".into());
        }
        Ok(n as i32)
    };
    Ok((fmt, calc(x)?, calc(y)?))
}
impl Plan {
    fn parse(spec: &str, mut layouts: Vec<Layout>) -> Result<Self> {
        let mut links: HashMap<_, _> = (0..layouts.len()).map(|i| (i.to_string(), i)).collect();
        let mut nodes: Vec<Node> = Vec::new();
        let mut output = None;
        let mut alternate = false;
        let inputs = layouts.len();
        let mut budget = crate::limits::memory_bytes() / 4;
        for (fmt, size) in &layouts {
            budget = budget
                .checked_sub(fmt.bytes(*size)? * 2)
                .ok_or("输入超出内存预算")?;
        }
        for segment in spec.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(sw) = segment.strip_prefix("sws_flags=") {
                flags(sw)?;
                continue;
            }
            let mut body = segment;
            let mut wires = Vec::new();
            while let Some(s) = body.strip_prefix('[') {
                let (k, rest) = s.split_once(']').ok_or("输入标签缺少右括号")?;
                wires.push(reference(&mut links, k)?);
                body = rest.trim();
            }
            let (ops, labels) = body.split_once('[').unwrap_or((body, ""));
            let tokens = crate::filtergraph::split(ops.trim())?;
            let mut cursor = 0;
            while cursor < tokens.len() {
                if nodes.len() >= 32 || alternate {
                    return Err("立体图过长，或在帧序排列后继续使用了其他滤镜".into());
                }
                let token = tokens[cursor].trim();
                cursor += 1;
                let (name, args) = token.split_once('=').unwrap_or((token, ""));
                let arity = if matches!(
                    name,
                    "framepack" | "hstack" | "vstack" | "alphamerge" | "overlay"
                ) {
                    2
                } else {
                    1
                };
                while wires.len() < arity {
                    let i = (0..inputs)
                        .find(|i| links.contains_key(&i.to_string()))
                        .ok_or("未连接的立体图输入")?;
                    wires.push(reference(&mut links, &i.to_string())?);
                }
                if wires.len() != arity {
                    return Err("滤镜输入数量不匹配".into());
                }
                let a = wires[0];
                let b = wires.get(1).copied();
                if name == "split" && matches!(args, "" | "2" | "outputs=2") {
                    wires.push(a);
                    continue;
                }
                let (fmt, size) = layouts[a];
                let other = || b.map(|i| layouts[i]).ok_or("缺少第二路图像");
                let mut implicit_scale = name == "scale";
                let (op, new_fmt, dims) = match name {
                    "framepack" | "hstack" | "vstack" => {
                        let (fmt2, sz) = other()?;
                        if fmt.name() != fmt2.name() {
                            return Err("两路图像格式不一致".into());
                        }
                        let pack = Pack::parse(name, args)?;
                        alternate = pack == Pack::Frames;
                        (Op::Pack(pack), fmt, pack.size(fmt, size, sz)?)
                    }
                    "overlay" => {
                        let (format, x, y) = overlay(args, fmt, size, other()?.1)?;
                        // 未指定格式的 scale 直接协商叠加平面的格式，避免先缩放
                        // 再插值色度。不能越过显式 format 或复用的分支。
                        let mut wire = b.ok_or("叠加缺少前景")?;
                        while wire >= inputs && wire != a && !links.values().any(|&i| i == wire) {
                            let node = &mut nodes[wire - inputs];
                            if node.implicit_scale {
                                if let Op::Unary(steps) = &mut node.op
                                    && let [Step::Scale(target, dims, _, _)] = steps.as_mut_slice()
                                {
                                    budget = budget
                                        .checked_sub(format.bytes(*dims)? * 2)
                                        .ok_or("叠加前景超过内存预算")?;
                                    *target = format;
                                }
                                break;
                            }
                            if !node.passthrough {
                                break;
                            }
                            wire = node.a;
                        }
                        (Op::Overlay(x, y), format, size)
                    }
                    "mergeplanes" => {
                        let mut f = "yuva444p";
                        let mut map = 0;
                        for (i, v) in args.split(':').enumerate() {
                            let (k, v) = v.split_once('=').unwrap_or((
                                ["mapping", "format"].get(i).copied().unwrap_or(""),
                                v,
                            ));
                            match k {
                                "mapping" => {
                                    map = if let Some(x) = v.strip_prefix("0x") {
                                        u32::from_str_radix(x, 16)?
                                    } else {
                                        v.parse()?
                                    }
                                }
                                "format" => f = v,
                                _ => return Err("无效的平面映射参数".into()),
                            }
                        }
                        (Op::Map(map), Format::parse(f)?, size)
                    }
                    "alphaextract" if args.is_empty() => {
                        (Op::Extract, Format::parse("gray")?, size)
                    }
                    "alphamerge" if args.is_empty() => {
                        let fmt = Format::parse(match fmt.name() {
                            "yuv420p" | "yuva420p" => "yuva420p",
                            "yuv422p" | "yuva422p" => "yuva422p",
                            "yuv444p" | "yuva444p" => "yuva444p",
                            "gbrp" | "gbrap" => "gbrap",
                            "rgb24" | "rgba" => "rgba",
                            "bgr24" | "bgra" => "bgra",
                            _ => return Err("不支持此透明度合并格式".into()),
                        })?;
                        (Op::Merge, fmt, size)
                    }
                    _ => {
                        let mut text = token.to_owned();
                        if name == "scale"
                            && cursor < tokens.len()
                            && tokens[cursor].trim().starts_with("format=")
                        {
                            implicit_scale = false;
                            text.push(',');
                            text.push_str(tokens[cursor].trim());
                            cursor += 1;
                        }
                        let mut steps = Vec::new();
                        let (fmt, dims) = chain(&text, fmt, size, &mut steps)?;
                        if steps.iter().any(|s| {
                            matches!(
                                s,
                                Step::Temporal(_)
                                    | Step::Window(_)
                                    | Step::Scope(_)
                                    | Step::DrawGraph(_)
                                    | Step::Reverse
                            )
                        }) {
                            return Err("立体图内不支持此时域操作".into());
                        }
                        (Op::Unary(steps), fmt, dims)
                    }
                };
                budget = budget
                    .checked_sub(new_fmt.bytes(dims)? * 2)
                    .ok_or("立体图超过内存预算")?;
                wires.clear();
                wires.push(layouts.len());
                layouts.push((new_fmt, dims));
                nodes.push(Node {
                    implicit_scale,
                    passthrough: matches!(name, "pad" | "hflip" | "vflip" | "null"),
                    a,
                    b,
                    op,
                    fmt: new_fmt,
                });
            }
            if labels.is_empty() {
                if wires.len() != 1 || output.replace(wires[0]).is_some() {
                    return Err("只支持一路无标签输出".into());
                }
            } else {
                let keys = labels
                    .trim()
                    .strip_suffix(']')
                    .ok_or("输出标签缺少右括号")?
                    .split("][")
                    .collect::<Vec<_>>();
                if keys.len() != wires.len() {
                    return Err("输出标签数量错误".into());
                }
                for (k, i) in keys.into_iter().zip(wires) {
                    if k.is_empty() || links.insert(k.to_string(), i).is_some() {
                        return Err("无效的输出标签".into());
                    }
                }
            }
        }
        let output = output.ok_or("立体图没有默认输出")?;
        if links.values().any(|v| *v >= inputs) {
            return Err("存在未消费的图像分支".into());
        }
        Ok(Self {
            nodes,
            output,
            layout: layouts[output],
            alternate,
        })
    }
    fn render(&mut self, mut images: Vec<Image>, n: i64, t: f64) -> Result<(Image, Option<Image>)> {
        for node in &mut self.nodes {
            let left = images[node.a].clone();
            let right = || node.b.map(|i| images[i].clone()).ok_or("缺少图像");
            let image = match &mut node.op {
                Op::Unary(ops) => execute(left, ops, n, t)?,
                Op::Merge => left.alpha_merge(right()?, node.fmt)?,
                Op::Map(map) => left.remap(node.fmt, *map)?,
                Op::Extract => left.alpha_plane()?,
                Op::Overlay(x, y) => left.composite(right()?, node.fmt, *x, *y)?,
                Op::Pack(Pack::Frames) => return Ok((left, Some(right()?))),
                Op::Pack(mode) => mode.join(left, right()?)?,
            };
            images.push(image);
        }
        Ok((images.swap_remove(self.output), None))
    }
}
struct Views {
    inputs: Vec<(Box<dyn Demuxer>, Size)>,
    stream: Stream,
    plan: Plan,
    dst: Format,
    pts: i64,
    next: Option<Vec<u8>>,
}
impl Views {
    fn data(&mut self) -> Result<Option<Vec<u8>>> {
        if let Some(raw) = self.next.take() {
            return Ok(Some(raw));
        }
        let mut images = Vec::new();
        for (reader, size) in &mut self.inputs {
            match reader.read_packet() {
                Ok(p) => images.push(Image::read(Format::parse("yuv420p")?, *size, &p.data)?),
                Err(Error::Eof) => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        }
        let tb = self.stream.time_base;
        let t = self.pts as f64 * f64::from(tb.num) / f64::from(tb.den);
        let (a, b) = self.plan.render(images, self.pts, t)?;
        let pack = |img: Image| img.scale(self.dst, self.plan.layout.1, true, true)?.pack();
        self.next = b.map(pack).transpose()?;
        Ok(Some(pack(a)?))
    }
}
impl Demuxer for Views {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        let data = self
            .data()
            .map_err(|e| Error::invalid(e.to_string()))?
            .ok_or(Error::Eof)?;
        let mut p = Packet::from_data(0, data);
        p.pts = Some(self.pts);
        p.dts = p.pts;
        p.time_base = self.stream.time_base;
        p.duration = 1;
        p.flags.keyframe = true;
        self.pts += 1;
        Ok(p)
    }
}
pub(super) fn open(job: &mut Job) -> Result<(Box<dyn Demuxer>, bool)> {
    if job.more_inputs.len() > 1 || job.fps.is_some() || job.complex.is_some() {
        return Err("立体图只支持同步双路输入".into());
    }
    let mut sources = vec![(job.input.clone(), job.access.clone())];
    if let Some(path) = job.extra_input.take() {
        if job.more_inputs.iter().any(|v| v.start != 0.) {
            return Err("立体图不支持单路时间偏移".into());
        }
        job.second_access.start(&path, Some("image2"))?;
        sources.push((path, job.second_access.clone()));
        job.more_inputs.clear();
    }
    let mut layouts = Vec::new();
    let mut inputs = Vec::new();
    let mut stream = None;
    for (path, access) in sources {
        let mut src = Job::for_input(&path);
        src.access = access;
        src.raw.pgmyuv = true;
        src.raw.fps = job.raw.fps;
        let (mut reader, _) = super::open(&mut src, "rawvideo")?;
        let s = reader.read_header()?.pop().ok_or("缺少图片输入流")?;
        let size = (s.width as usize, s.height as usize);
        layouts.push((Format::parse("yuv420p")?, size));
        inputs.push((reader, size));
        stream = Some(s);
    }
    let plan = Plan::parse(&job.video_filter, layouts)?;
    let mut stream = stream.ok_or("立体图输入为空")?;
    let (fmt, size) = plan.layout;
    let dst = job
        .output_pixel_format
        .as_deref()
        .map(Format::parse)
        .transpose()?
        .unwrap_or(fmt);
    stream.width = size.0.try_into()?;
    stream.height = size.1.try_into()?;
    job.access.dimensions(stream.width, stream.height)?;
    job.access.allocation(dst.bytes(size)?)?;
    stream.pixel_format = rff_core::PixelFormat::from_name(dst.name());
    if plan.alternate {
        let tb = stream.time_base;
        stream.time_base = if tb.num % 2 == 0 {
            Rational::new(tb.num / 2, tb.den)
        } else {
            Rational::new(tb.num, tb.den.checked_mul(2).ok_or("帧率溢出")?)
        };
    }
    job.video_filter.clear();
    job.video = Some("copy".into());
    job.output_pixel_format = Some(dst.name().into());
    Ok((
        Box::new(Views {
            inputs,
            stream,
            plan,
            dst,
            pts: 0,
            next: None,
        }),
        false,
    ))
}

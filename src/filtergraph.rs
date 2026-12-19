//! 一到两路视频源和单输出的滤镜图。命令行与 libavfilter 共享连线、尺寸校验和逐帧执行。
//! 显式 split 的各分支引用同一帧，只有实际需要修改时才复制像素。

use crate::{limits, media::Result};
use rff_core::{ColorRange, PixelFormat, VideoFrame};
use rff_filter::FilterChain;
use std::{collections::BTreeMap, rc::Rc};

mod ffi;
pub(crate) use ffi::{
    AudioGraph, AudioMixGraph, MixPull, generic_get_chlayout, generic_get_sample_fmt,
    generic_set_chlayout, generic_set_format, names,
};
mod dual;
pub(crate) use dual::SyncOptions;
mod effects;
mod geometry;
pub(crate) mod grain;
pub(crate) mod scale;
mod temporal;
pub(crate) use temporal::split;
mod watermark;

pub(crate) const MAX_NODES: usize = 64;
const MAX_INPUTS: usize = 16;

pub(crate) struct Graph {
    pub input: String,
    pub output: Option<String>,
    pub image: bool,
    nodes: Vec<Node>,
    sink: usize,
    uses: Vec<usize>,
}

struct Node {
    filter: String,
    inputs: Vec<usize>,
    outputs: Vec<usize>,
}

fn label(text: &mut &str) -> Result<String> {
    let (label, rest) = text
        .strip_prefix('[')
        .and_then(|s| s.split_once(']'))
        .ok_or("滤镜标签未闭合")?;
    if label.is_empty() || label.contains(['[', ',', ';']) || label.len() > 128 {
        return Err("滤镜标签无效或过长".into());
    }
    *text = rest.trim_start();
    Ok(label.to_owned())
}

#[derive(Debug)]
struct UnknownFilter(String);

impl std::fmt::Display for UnknownFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "不支持的视频滤镜 {}", self.0)
    }
}
impl std::error::Error for UnknownFilter {}

fn arity(name: &str, args: &str) -> Result<(usize, usize)> {
    let count = |key: &str| -> Result<usize> {
        let s = args.strip_prefix(key).unwrap_or(args);
        let n = if s.is_empty() { 2 } else { s.parse()? };
        if !(2..=MAX_INPUTS).contains(&n) {
            return Err("滤镜分支数必须在 2 到 16 之间".into());
        }
        Ok(n)
    };
    Ok(match name {
        "split" => (1, count("outputs=")?),
        "xstack" => (effects::stack_count(args)?, 1),
        "drawbox" | "eq" | "boxblur" | "removegrain" => (1, 1),
        "overlay" => (2, 1),
        "hstack" | "vstack" => (dual::stack_inputs(args)?, 1),
        "afade" | "asetrate" | "aselect" | "apad" | "pan" | "crystalizer" | "extrastereo"
        | "dcshift" | "earwax" | "adelay" | "aecho" | "atrim" | "asetpts" | "asetnsamples"
        | "asettb" | "aresample" | "aformat" => (1, 1),
        "anull" | "volume" | "null" | "scale" | "crop" | "pad" | "hflip" | "vflip"
        | "transpose" | "format" | "negate" | "gray" | "grayscale" | "setrange" | "fade"
        | "setpts" | "select" | "fps" | "thumbnail" => (1, 1),
        _ => return Err(UnknownFilter(name.to_owned()).into()),
    })
}

impl Graph {
    // 帧率转换由封装通道按输出时基统一执行，不允许只给一个分支变速。
    pub fn take_frame_rate(&mut self) -> Result<Option<String>> {
        let mut fps = None;
        for node in &mut self.nodes {
            if let Some(value) = node.filter.strip_prefix("fps=") {
                if node.outputs != [self.sink] || fps.is_some() {
                    return Err("复杂图只能在最终输出指定一次 fps".into());
                }
                fps = Some(value.strip_prefix("fps=").unwrap_or(value).to_owned());
                node.filter = "null".into();
            }
        }
        Ok(fps)
    }
    pub fn parse(spec: &str, source: &str) -> Result<Self> {
        if spec.len() > 65536 {
            return Err("滤镜描述过长".into());
        }
        let mut nodes = Vec::new();
        let mut labels = BTreeMap::new();
        let image = source == "0:v"
            && ["[1:v]", "[1:v:0]", "[1:0]"]
                .iter()
                .any(|l| spec.contains(l));
        let mut uses = vec![0usize; 1 + usize::from(image)];
        let mut sink = None;
        let mut input = source.to_owned();
        for chain in spec.split(';') {
            let mut previous = None;
            for token in temporal::split(chain)? {
                if nodes.len() >= MAX_NODES {
                    return Err("滤镜数量超出限制".into());
                }
                let mut rest = token.trim();
                let mut inputs = vec![];
                if let Some(slot) = previous.take() {
                    inputs.push(slot);
                }
                while rest.starts_with('[') {
                    let key = label(&mut rest)?;
                    if uses[0] == 0 && source == "0:v" && key.starts_with("0:") {
                        input.clone_from(&key);
                    }
                    inputs.push(if key == input {
                        0
                    } else if image && matches!(key.as_str(), "1:v" | "1:v:0" | "1:0") {
                        1
                    } else {
                        *labels
                            .get(&key)
                            .ok_or_else(|| format!("找不到滤镜输入 [{key}]，请先定义上游节点"))?
                    });
                }
                if inputs.is_empty() {
                    inputs.push(0);
                }
                let filter = rest.split_once('[').map_or(rest, |(f, _)| f);
                rest = &rest[filter.len()..];
                let filter = filter.trim();
                let (name, args) = filter.split_once('=').unwrap_or((filter, ""));
                let (n_in, n_out) = arity(name, args)?;
                if inputs.len() != n_in {
                    return Err(format!("{name} 需要 {n_in} 个输入").into());
                }
                for &slot in &inputs {
                    uses[slot] += 1;
                    if slot != 0 && uses[slot] > 1 {
                        return Err("同一滤镜输出不能重复使用，请用 split 分流".into());
                    }
                }
                let mut outputs = Vec::with_capacity(n_out);
                for i in 0..n_out {
                    let slot = uses.len();
                    uses.push(0);
                    outputs.push(slot);
                    if rest.starts_with('[') {
                        let key = label(&mut rest)?;
                        if key == input || labels.insert(key.clone(), slot).is_some() {
                            return Err(format!("重复定义滤镜标签 [{key}]").into());
                        }
                    } else if i + 1 == n_out {
                        previous = Some(slot);
                    } else {
                        return Err("split 输出需要标签".into());
                    }
                }
                if !rest.trim().is_empty() {
                    return Err("滤镜输出标签与端口不匹配".into());
                }
                nodes.push(Node {
                    filter: filter.to_owned(),
                    inputs,
                    outputs,
                });
            }
            if let Some(slot) = previous
                && sink.replace(slot).is_some()
            {
                return Err("当前只支持一个视频输出".into());
            }
        }
        let mut output = None;
        for (key, slot) in labels {
            if uses[slot] == 0 {
                if sink.replace(slot).is_some() {
                    return Err("存在未连接的滤镜分支".into());
                }
                output = Some(key);
            }
        }
        let sink = sink.ok_or("找不到滤镜输出")?;
        if uses[0] == 0 || (image && uses[1] != 1) {
            return Err("滤镜图缺少视频输入或重复使用了副路".into());
        }
        Ok(Self {
            input,
            output,
            image,
            nodes,
            sink,
            uses,
        })
    }
}

type Size = (u32, u32);

enum Operation {
    Filter(FilterChain),
    Pixel(effects::PixelEffect),
    Layout(effects::Stack),
    Fade(temporal::Fade),
    Timing(temporal::Timing),
    Thumbnail(temporal::Thumbnail),
    Split,
    Overlay(u32, u32, ColorRange),
    Motion(Box<geometry::Position>, ColorRange),
    ScaleRgba(Size),
    Scale(Box<scale::Scale>),
    Stack { pad: FilterChain, horizontal: bool },
}

struct Step {
    inputs: Vec<usize>,
    outputs: Vec<usize>,
    op: Operation,
}

pub(crate) struct Pipeline {
    steps: Vec<Step>,
    uses: Vec<usize>,
    sink: usize,
    pub size: Size,
    dimensions: Vec<(Size, PixelFormat)>,
}

fn frame_bytes(size: Size) -> Result<usize> {
    crate::video::check_size(size)?;
    Ok(size.0 as usize * size.1 as usize * 4)
}

// MPEG-2 和常见 AVC/HEVC 的色度样本在左侧，JPEG 在中心。
// 像素格式本身无法区分这两种位置，因此也保留输入的颜色信息。
pub(crate) struct Sampling {
    range: ColorRange,
    left: bool,
}
impl From<ColorRange> for Sampling {
    fn from(range: ColorRange) -> Self {
        Self { range, left: false }
    }
}
impl From<&rff_format::Stream> for Sampling {
    fn from(s: &rff_format::Stream) -> Self {
        Self {
            range: s.color_range,
            left: matches!(
                s.codec_id,
                rff_core::CodecId::H264 | rff_core::CodecId::Hevc
            ) || s.codec_string.as_deref() == Some("C420mpeg2"),
        }
    }
}

impl Pipeline {
    // 仅供已按 SPS 联合核算编解码内存的原尺寸 4:2:0 转码使用。
    pub(crate) fn passthrough(size: Size) -> Self {
        Self {
            steps: vec![],
            uses: vec![1],
            sink: 0,
            size,
            dimensions: vec![(size, PixelFormat::Yuv420p)],
        }
    }

    pub fn compile(
        graph: &Graph,
        size: Size,
        format: PixelFormat,
        sampling: impl Into<Sampling>,
        force_yuv: bool,
        second: Option<(Size, PixelFormat)>,
        tb: f64,
    ) -> Result<Self> {
        let Sampling { range, left } = sampling.into();
        let mut steps = vec![];
        let linear = !graph.image
            && graph
                .nodes
                .iter()
                .all(|n| n.inputs.len() == 1 && n.outputs.len() == 1);
        let mut sampling = false;
        let mut dimensions = vec![(size, format)];
        let mut live = frame_bytes(size)?;
        if graph.image != second.is_some() {
            return Err("滤镜图与输入路数不符".into());
        }
        if let Some((dims, format)) = second {
            live += frame_bytes(dims)?;
            dimensions.push((dims, format));
        }
        let mut uses = graph.uses.clone();
        let mut remaining = uses.clone();
        for node in &graph.nodes {
            let inputs = node
                .inputs
                .iter()
                .map(|&i| dimensions[i])
                .collect::<Vec<_>>();
            let (first, mut fmt) = inputs[0];
            let (name, args) = node.filter.split_once('=').unwrap_or((&node.filter, ""));
            let (op, dims) = match name {
                "split" => (Operation::Split, first),
                "drawbox" | "eq" | "boxblur" | "removegrain" => (
                    Operation::Pixel(effects::PixelEffect::new(
                        name, args, first, fmt, range, tb,
                    )?),
                    first,
                ),
                "xstack" => {
                    let stack = effects::Stack::new(args, &inputs, range)?;
                    let dims = stack.size;
                    (Operation::Layout(stack), dims)
                }
                "fade" => (
                    Operation::Fade(temporal::Fade::new(args, tb, range, fmt)?),
                    first,
                ),
                "select" if !linear => {
                    return Err("select 仅支持单链，不能使多个分支失去同步".into());
                }
                "setpts" | "select" => (
                    Operation::Timing(temporal::Timing::new(args, tb, name == "select")?),
                    first,
                ),
                "thumbnail" => {
                    if sampling || !linear || !force_yuv {
                        return Err("thumbnail 仅限 CLI 单链且只能指定一次".into());
                    }
                    sampling = true;
                    (
                        Operation::Thumbnail(temporal::Thumbnail::new(args, first, fmt)?),
                        first,
                    )
                }
                "overlay" => {
                    if inputs[1].1 != fmt
                        && !(fmt == PixelFormat::Yuv420p && inputs[1].1 == PixelFormat::Rgba)
                    {
                        return Err("overlay 需要相同的像素格式".into());
                    }
                    if graph.image && node.inputs == [0, 1] {
                        let pos = geometry::Position::new(args, first, inputs[1].0, tb)?;
                        (Operation::Motion(Box::new(pos), range), first)
                    } else {
                        let (x, y) = geometry::overlay(args, first, inputs[1].0)?;
                        (Operation::Overlay(x, y, range), first)
                    }
                }
                "hstack" | "vstack" => {
                    let horizontal = name == "hstack";
                    let mut size = (0u32, 0u32);
                    for &((w, h), pixel) in &inputs {
                        if pixel != fmt
                            || (horizontal && h != first.1)
                            || (!horizontal && w != first.0)
                        {
                            return Err("拼接的像素格式以及非拼接方向的尺寸必须一致".into());
                        }
                        if horizontal {
                            size.0 += w;
                            size.1 = h;
                        } else {
                            size.1 += h;
                            size.0 = w;
                        }
                    }
                    frame_bytes(size)?;
                    let pad = FilterChain::parse(&format!("pad={}:{}:0:0", size.0, size.1))?;
                    (Operation::Stack { pad, horizontal }, size)
                }
                _ => {
                    let spec = geometry::normalize(name, args, first)?;
                    if name == "format" {
                        fmt = PixelFormat::from_name(
                            spec.trim_start_matches("format=")
                                .split(':')
                                .next()
                                .unwrap_or(""),
                        )
                        .ok_or("不支持的像素格式")?;
                    }
                    let mut chain = FilterChain::parse(&spec)?;
                    chain.set_source_color_range(range);
                    let dims = chain.output_dims(first.0, first.1);
                    if name == "scale"
                        && matches!(
                            fmt,
                            PixelFormat::Yuv420p | PixelFormat::Yuv422p | PixelFormat::Yuv444p
                        )
                        && (first != dims || args.contains("flags="))
                        && !args.contains("fast_bilinear")
                    {
                        let [_, _, flags] = geometry::parameters(
                            args,
                            ["w", "h", "flags"],
                            ["iw", "ih", "bicubic"],
                        )?;
                        let scale = scale::Scale::new(first, dims, fmt, flags, left)?;
                        live = live.checked_add(scale.bytes()).ok_or("缩放内存计算溢出")?;
                        (Operation::Scale(Box::new(scale)), dims)
                    } else if name == "scale" && fmt == PixelFormat::Rgba {
                        (Operation::ScaleRgba(dims), dims)
                    } else {
                        (Operation::Filter(chain), dims)
                    }
                }
            };
            let bytes = frame_bytes(dims)?;
            // 按仍然活跃的边累计峰值，为编解码、封装以及临时转换另留空间。
            for _ in &node.outputs {
                live = live.checked_add(bytes).ok_or("滤镜内存计算溢出")?;
                dimensions.push((dims, fmt));
            }
            if live > limits::memory_bytes() / 3 {
                return Err("并行滤镜分支超出内存预算".into());
            }
            for &slot in &node.inputs {
                remaining[slot] -= 1;
                if remaining[slot] == 0 {
                    live -= frame_bytes(dimensions[slot].0)?;
                }
            }
            steps.push(Step {
                inputs: node.inputs.clone(),
                outputs: node.outputs.clone(),
                op,
            });
        }
        let (size, _) = dimensions[graph.sink];
        let mut sink = graph.sink;
        if force_yuv {
            let mut chain = FilterChain::parse("format=yuv420p")?;
            chain.set_source_color_range(range);
            uses[sink] += 1;
            let dest = uses.len();
            uses.push(0);
            steps.push(Step {
                inputs: vec![sink],
                outputs: vec![dest],
                op: Operation::Filter(chain),
            });
            sink = dest;
        }
        Ok(Self {
            steps,
            uses,
            sink,
            size,
            dimensions,
        })
    }

    pub fn apply(&mut self, frame: VideoFrame) -> Result<Option<VideoFrame>> {
        if self.dimensions[0].0 != (frame.width, frame.height) {
            // VP9 允许码流内改变分辨率。只有独占输入的首个缩放节点能在
            // 不改变下游尺寸的情况下重配；先按新尺寸检查预算。
            if self.uses[0] != 1 {
                return Err("分支图输入尺寸变化".into());
            }
            let Some(Step {
                op: Operation::Scale(scale),
                ..
            }) = self.steps.first_mut()
            else {
                return Err("视频尺寸在滤镜配置后改变".into());
            };
            let src = (frame.width, frame.height);
            scale.reconfigure(src)?;
            self.dimensions[0].0 = src;
        }
        // 4:4:0 视频在部分解码后端被标为 4:4:4，不能将半高色度平面传给全高转换器。
        if matches!(
            frame.format,
            PixelFormat::Yuv444p | PixelFormat::Yuv444p10 | PixelFormat::Yuv444p12
        ) && (0..3).any(|i| {
            frame
                .strides
                .get(i)
                .zip(frame.planes.get(i))
                .is_none_or(|(&stride, p)| {
                    stride < frame.width as usize * frame.format.bytes_per_sample()
                        || stride
                            .checked_mul(frame.height as usize)
                            .is_none_or(|n| n > p.len())
                })
        }) {
            return Err("当前滤镜不能处理 4:4:0 或长度不足的视频平面".into());
        }
        self.run(0, 0, Rc::new(frame), None)
    }

    pub fn flush(&mut self) -> Result<Option<VideoFrame>> {
        for (i, step) in self.steps.iter_mut().enumerate() {
            if let Operation::Thumbnail(sampler) = &mut step.op {
                let Some(frame) = sampler.flush() else {
                    return Ok(None);
                };
                let slot = step.outputs[0];
                return self.run(i + 1, slot, frame, None);
            }
        }
        Ok(None)
    }

    fn run(
        &mut self,
        start: usize,
        slot: usize,
        frame: Rc<VideoFrame>,
        second: Option<Rc<VideoFrame>>,
    ) -> Result<Option<VideoFrame>> {
        let mut uses = self.uses.clone();
        let mut frames = vec![None; uses.len()];
        frames[slot] = Some(frame);
        if let Some(picture) = second {
            frames[1] = Some(picture);
        }
        for step in &mut self.steps[start..] {
            let mut input = step
                .inputs
                .iter()
                .map(|&slot| {
                    uses[slot] -= 1;
                    if uses[slot] == 0 {
                        frames[slot].take()
                    } else {
                        frames[slot].clone()
                    }
                })
                .collect::<Option<Vec<_>>>()
                .ok_or("滤镜缺少输入帧")?
                .into_iter();
            let first = input.next().ok_or("滤镜没有输入")?;
            let out = match &mut step.op {
                Operation::Filter(chain) => Rc::new(chain.apply(Rc::unwrap_or_clone(first))?),
                Operation::Split => first,
                Operation::Pixel(f) => f.apply(first)?,
                Operation::Layout(stack) => {
                    Rc::new(stack.apply(std::iter::once(first).chain(input))?)
                }
                Operation::Fade(f) => f.apply(first)?,
                Operation::Timing(t) => match t.apply(first)? {
                    Some(v) => v,
                    None => return Ok(None),
                },
                Operation::Thumbnail(t) => match t.push(first)? {
                    Some(v) => v,
                    None => return Ok(None),
                },
                Operation::Scale(scale) => Rc::new(scale.apply(&first)?),
                Operation::ScaleRgba(size) => Rc::new(watermark::scale(&first, *size)?),
                Operation::Motion(pos, range) => {
                    match pos.at(first.pts.ok_or("overlay 缺少时间戳")?)? {
                        Some((x, y)) => {
                            let over = input.next().ok_or("overlay 缺少前景")?;
                            Rc::new(watermark::composite(
                                Rc::unwrap_or_clone(first),
                                &over,
                                x,
                                y,
                                *range,
                            )?)
                        }
                        None => first,
                    }
                }
                Operation::Overlay(x, y, range) => {
                    let over = input.next().ok_or("overlay 缺少前景")?;
                    Rc::new(watermark::composite(
                        Rc::unwrap_or_clone(first),
                        &over,
                        *x as i32,
                        *y as i32,
                        *range,
                    )?)
                }
                Operation::Stack { pad, horizontal } => {
                    let (mut x, mut y) = if *horizontal {
                        (first.width, 0)
                    } else {
                        (0, first.height)
                    };
                    let mut canvas = pad.apply(Rc::unwrap_or_clone(first))?;
                    for part in input {
                        canvas = rff_filter::overlay(canvas, &part, x, y)?;
                        if *horizontal {
                            x += part.width
                        } else {
                            y += part.height
                        }
                    }
                    Rc::new(canvas)
                }
            };
            for &slot in &step.outputs {
                frames[slot] = Some(out.clone());
            }
        }
        frames[self.sink]
            .take()
            .map(|f| Some(Rc::unwrap_or_clone(f)))
            .ok_or_else(|| "滤镜没有产生输出帧".into())
    }
}

//! 图在两路视频第一次汇合处分开。上游的 select、setpts 等按各自的输入帧
//! 执行一次，合成后再应用下游滤镜，重复上一帧不会重复推进上游计数器。
use super::*;

#[derive(Default)]
pub(crate) struct SyncOptions {
    pub main: usize,
    pub overlay: bool,
    pub shortest: bool,
    pub pass: bool,
    pub nearest: bool,
}

fn boolean(s: &str) -> Result<bool> {
    match s {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => Err(format!("无效布尔参数 {s}").into()),
    }
}

pub(super) fn stack_inputs(args: &str) -> Result<usize> {
    let mut count = 2;
    for (i, value) in args.split(':').filter(|v| !v.is_empty()).enumerate() {
        let (key, val) = value
            .split_once('=')
            .unwrap_or((if i == 0 { "inputs" } else { "shortest" }, value));
        match key {
            "inputs" => count = val.parse()?,
            "shortest" if i < 2 => {
                boolean(val)?;
            }
            _ => return Err(format!("未知拼接参数 {key}").into()),
        }
    }
    if !(2..=MAX_INPUTS).contains(&count) {
        return Err("拼接输入必须为 2 到 16 路".into());
    }
    Ok(count)
}

impl SyncOptions {
    fn parse(&mut self, spec: &str) -> Result<String> {
        let (name, args) = spec.split_once('=').unwrap_or((spec, ""));
        self.overlay = name == "overlay";
        let mut output = vec![];
        let mut action = "repeat";
        let mut repeat = true;
        for (i, opt) in args.split(':').enumerate() {
            let key = match name {
                "overlay" => [
                    "x",
                    "y",
                    "eof_action",
                    "eval",
                    "shortest",
                    "format",
                    "repeatlast",
                ]
                .get(i)
                .copied()
                .unwrap_or(""),
                "hstack" | "vstack" if i == 1 => "shortest",
                _ => "",
            };
            let (key, val) = opt.split_once('=').unwrap_or((key, opt));
            match key {
                "shortest" => self.shortest = boolean(val)?,
                "repeatlast" if self.overlay => repeat = boolean(val)?,
                "eof_action" if self.overlay => action = val,
                "eval" if self.overlay && matches!(val, "frame" | "init") => output.push(opt),
                "format" if self.overlay && matches!(val, "yuv420" | "auto") => {}
                "ts_sync_mode" if self.overlay => {
                    self.nearest = match val {
                        "nearest" | "1" => true,
                        "default" | "0" => false,
                        _ => return Err("无效的 overlay 时间戳同步方式".into()),
                    }
                }
                _ if !opt.is_empty() => output.push(opt),
                _ => {}
            }
        }
        match action {
            "repeat" | "0" => {}
            "endall" | "1" => self.shortest = repeat,
            "pass" | "2" => repeat = false,
            _ => return Err("无效的 overlay 结束模式".into()),
        }
        self.pass = !repeat;
        Ok(if output.is_empty() {
            name.to_owned()
        } else {
            format!("{name}={}", output.join(":"))
        })
    }
}

impl Graph {
    fn group(sources: usize) -> Self {
        Self {
            input: String::new(),
            output: None,
            image: sources == 2,
            nodes: vec![],
            sink: 0,
            uses: vec![0; sources],
        }
    }

    pub(crate) fn branches(&self) -> Result<([Self; 2], Self, SyncOptions)> {
        let mut groups = [Self::group(1), Self::group(1), Self::group(2)];
        let mut sync = SyncOptions::default();
        // 原图端口 -> 分图编号、分图端口。按解析顺序处理，保留 split 共享关系。
        let mut slots = vec![(0, 0), (1, 0)];
        for node in &self.nodes {
            let (group, _) = slots[node.inputs[0]];
            let cross = node.inputs.iter().any(|&s| slots[s].0 != group);
            let (group, inputs, filter) = if cross {
                if !groups[2].nodes.is_empty() || node.inputs.len() != 2 {
                    return Err("双路图只支持一次两路视频汇合".into());
                }
                for &s in &node.inputs {
                    let (source, slot) = slots[s];
                    groups[source].sink = slot;
                }
                sync.main = group;
                (2, vec![0, 1], sync.parse(&node.filter)?)
            } else {
                (
                    group,
                    node.inputs.iter().map(|&s| slots[s].1).collect(),
                    node.filter.clone(),
                )
            };
            let graph = &mut groups[group];
            for &s in &inputs {
                graph.uses[s] += 1;
            }
            let outputs = node
                .outputs
                .iter()
                .map(|_| {
                    let slot = graph.uses.len();
                    slots.push((group, slot));
                    graph.uses.push(0);
                    slot
                })
                .collect();
            graph.nodes.push(Node {
                filter,
                inputs,
                outputs,
            });
        }
        let (group, sink) = slots[self.sink];
        if group != 2 {
            return Err("两路视频必须连接到同一输出".into());
        }
        let [a, b, mut join] = groups;
        join.sink = sink;
        Ok(([a, b], join, sync))
    }
}

impl Pipeline {
    pub(crate) fn join(
        &mut self,
        base: VideoFrame,
        front: Option<Rc<VideoFrame>>,
    ) -> Result<Option<VideoFrame>> {
        for (i, frame) in std::iter::once(&base).chain(front.as_deref()).enumerate() {
            if self.dimensions[i] != ((frame.width, frame.height), frame.format) {
                return Err("合成输入尺寸或像素格式变化".into());
            }
        }
        if front.is_none() {
            // 前景尚未开始，或选择了 eof_action=pass。只旁路首个 overlay。
            let step = self.steps.first_mut().ok_or("缺少双路滤镜")?;
            let Operation::Motion(pos, _) = &mut step.op else {
                return Err("拼接缺少输入".into());
            };
            pos.skip();
            let slot = step.outputs[0];
            self.run(1, slot, Rc::new(base), None)
        } else {
            self.run(0, 0, Rc::new(base), front)
        }
    }
}

impl Pipeline {
    // scale 保持画面显示比例，transpose 交换横纵轴。裁剪和拼接继承第一输入的像素比例。
    pub(crate) fn aspect(&self, graph: &Graph, input: Option<Size>) -> Option<Size> {
        let mut ratios = vec![input; 1 + usize::from(graph.image)];
        for node in &graph.nodes {
            let slot = node.inputs[0];
            let mut sar = ratios[slot];
            let kind = node.filter.split('=').next();
            if kind == Some("scale") && sar.is_some() {
                let (iw, ih) = self.dimensions[slot].0;
                let (ow, oh) = self.dimensions[node.outputs[0]].0;
                let (a, b) = sar.unwrap_or((1, 1));
                let q = crate::utility::reduce(
                    i128::from(a) * i128::from(iw) * i128::from(oh),
                    i128::from(b) * i128::from(ih) * i128::from(ow),
                    i64::from(i32::MAX),
                )
                .0;
                sar = (q.num > 0 && q.den > 0).then_some((q.num as u32, q.den as u32));
            } else if kind == Some("transpose") {
                sar = sar.map(|(a, b)| (b, a));
            }
            ratios.extend(std::iter::repeat_n(sar, node.outputs.len()));
        }
        ratios[graph.sink]
    }
}

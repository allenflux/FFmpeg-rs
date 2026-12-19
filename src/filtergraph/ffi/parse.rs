//! 先解析端口，再将手工连接和字符串连接的节点统一拓扑排序。未闭合的图无法送帧。
use super::*;
pub(super) mod segment;
use std::collections::BTreeMap;

#[repr(C)]
pub(in crate::filtergraph::ffi) struct InOut {
    name: *mut c_char,
    ctx: *mut Context,
    pad: i32,
    next: *mut InOut,
}

#[unsafe(no_mangle)]
extern "C" fn avfilter_inout_alloc() -> *mut InOut {
    av_mallocz(size_of::<InOut>()).cast()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_inout_free(slot: *mut *mut InOut) {
    // SAFETY: 链表及各名称都由 av_malloc 系列分配，调用方交还整条链的所有权。
    unsafe {
        let Some(slot) = slot.as_mut() else { return };
        while !slot.is_null() {
            let p = *slot;
            *slot = (*p).next;
            av_free((*p).name.cast());
            av_free(p.cast());
        }
    }
}

struct Open(*mut InOut);
impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: 尚未发布的端口链由该守卫独占。
        unsafe { avfilter_inout_free(&mut self.0) }
    }
}

type Port = (*mut Context, u32);

impl Open {
    fn new(label: Option<&str>, (ctx, pad): Port) -> Fallible<Self> {
        let p = Self(avfilter_inout_alloc());
        if p.0.is_null() {
            return Err(ENOMEM);
        }
        // SAFETY: 刚分配的节点仅由本地守卫持有。后续分配失败时一并回收。
        unsafe {
            if let Some(s) = label {
                let name = CString::new(s).map_err(|_| EINVAL)?;
                (*p.0).name = av_strdup(name.as_ptr());
                if (*p.0).name.is_null() {
                    return Err(ENOMEM);
                }
            }
            (*p.0).ctx = ctx;
            (*p.0).pad = pad as i32;
        }
        Ok(p)
    }
    unsafe fn publish(mut self, slot: *mut *mut InOut) {
        if !slot.is_null() {
            // SAFETY: 输出槽由调用方独占，先释放已接入图中的旧端口描述。
            unsafe {
                avfilter_inout_free(slot);
                *slot = std::mem::replace(&mut self.0, null_mut())
            }
        }
    }
}

unsafe fn endpoint(
    list: *mut *mut InOut,
    graph: *mut RawGraph,
    label: &str,
) -> Fallible<Option<Port>> {
    // SAFETY: 用户提供的端口必须指向同一个图上的有效上下文。
    unsafe {
        if list.is_null() || (*list).is_null() {
            return Ok(None);
        }
        let p = &**list;
        if !p.next.is_null()
            || p.ctx.is_null()
            || !(*graph).contexts.contains(&p.ctx)
            || (*p.ctx).graph != graph
            || p.pad < 0
            || text(p.name)? != label
        {
            return Err(EINVAL);
        }
        Ok(Some((p.ctx, p.pad as u32)))
    }
}

unsafe fn parse(
    graph: *mut RawGraph,
    s: &str,
    inputs: *mut *mut InOut,
    outputs: *mut *mut InOut,
    defaults: bool,
) -> Fallible<()> {
    if graph.is_null() || (!inputs.is_null() && inputs == outputs) {
        return Err(EINVAL);
    }
    // 含实例化名称、显式源/接收端节点、amix 或多端口链表时走分段解析，完整支持多路图。
    // SAFETY: 仅判断调用方传入的指针槽是否包含多节点链表，不修改外部对象。
    let multi_inout = unsafe {
        (!inputs.is_null() && !(*inputs).is_null() && !(*(*inputs)).next.is_null())
            || (!outputs.is_null() && !(*outputs).is_null() && !(*(*outputs)).next.is_null())
    };
    let use_segment = multi_inout
        || s.contains('@')
        || s.contains("abuffer")
        || s.contains("abuffersink")
        || s.contains("amix")
        || (inputs.is_null() && outputs.is_null());
    if use_segment {
        // SAFETY: 图和端口槽已校验，分段解析失败时由外层统一回滚。
        return unsafe { segment::parse_graph(graph, s, inputs, outputs, defaults) };
    }
    let label = s
        .trim_start()
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .map(|(s, _)| s);
    let plan = Graph::parse(s, label.unwrap_or("in")).map_err(|e| {
        if e.is::<crate::filtergraph::UnknownFilter>() {
            -i32::from_le_bytes(*b"\xf8FIL")
        } else {
            EINVAL
        }
    })?;
    if plan.uses[0] != 1 {
        return Err(EINVAL);
    }
    let out = plan.output.as_deref().unwrap_or("out");
    // SAFETY: 解析过程中所有新节点及连线均归图管理，失败时由外层逐一撤销。
    unsafe {
        let source = endpoint(outputs, graph, &plan.input)?;
        let sink = endpoint(inputs, graph, out)?;
        let mut ports = vec![(null_mut(), 0); plan.uses.len()];
        let mut inlet = Open(null_mut());
        let mut outlet = Open(null_mut());
        for (i, node) in plan.nodes.iter().enumerate() {
            let (kind, args) = node.filter.split_once('=').unwrap_or((&node.filter, ""));
            let f = FILTERS.iter().find(|f| f.kind == kind).ok_or(EINVAL)?;
            let c = allocate(graph, f, &format!("Parsed_{kind}_{i}"))?;
            init(c, args)?;
            for (j, &from) in node.inputs.iter().enumerate() {
                let src = if from == 0 { source } else { Some(ports[from]) };
                if let Some((up, pad)) = src {
                    connect(up, pad, c, j as u32)?;
                } else {
                    inlet = Open::new(
                        if defaults { Some(&plan.input) } else { label },
                        (c, j as u32),
                    )?;
                }
            }
            for (j, &to) in node.outputs.iter().enumerate() {
                ports[to] = (c, j as u32)
            }
        }
        let (last, pad) = ports[plan.sink];
        if let Some((down, index)) = sink {
            connect(last, pad, down, index)?;
        } else {
            outlet = Open::new(
                if defaults {
                    Some(out)
                } else {
                    plan.output.as_deref()
                },
                (last, pad),
            )?;
        }
        inlet.publish(inputs);
        outlet.publish(outputs);
        Ok(())
    }
}

unsafe fn append(
    graph: *mut RawGraph,
    filters: *const c_char,
    inputs: *mut *mut InOut,
    outputs: *mut *mut InOut,
    defaults: bool,
) -> i32 {
    if graph.is_null() {
        return EINVAL;
    }
    // SAFETY: 图和端口在解析期间保持有效。9.1 的 parse_ptr 遇错会释放
    // 整张图上的节点，但原有 AVFilterInOut 链表仍由调用者释放。
    unsafe {
        let before = ((*graph).contexts.len(), (*graph).links.len());
        let ret = status(|| parse(graph, text(filters)?, inputs, outputs, defaults));
        if ret < 0 {
            if defaults || ret == -i32::from_le_bytes(*b"\xf8FIL") {
                (*graph).clear_session();
                (*graph).rollback(0, 0);
            } else {
                (*graph).rollback(before.0, before.1)
            }
        }
        ret
    }
}

#[unsafe(no_mangle)]
pub(in crate::filtergraph::ffi) unsafe extern "C" fn avfilter_graph_parse_ptr(
    graph: *mut RawGraph,
    filters: *const c_char,
    inputs: *mut *mut InOut,
    outputs: *mut *mut InOut,
    _log: *mut c_void,
) -> i32 {
    // SAFETY: 原有端口及链表描述符由调用者交由解析函数更新。
    unsafe { append(graph, filters, inputs, outputs, true) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_parse2(
    graph: *mut RawGraph,
    filters: *const c_char,
    inputs: *mut *mut InOut,
    outputs: *mut *mut InOut,
) -> i32 {
    if inputs.is_null() || outputs.is_null() {
        return EINVAL;
    }
    // SAFETY: 两个输出槽均有效。parse2 只写入新链，不读取原有未初始化值。
    unsafe {
        *inputs = null_mut();
        *outputs = null_mut();
        append(graph, filters, inputs, outputs, false)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_parse(
    graph: *mut RawGraph,
    filters: *const c_char,
    mut inputs: *mut InOut,
    mut outputs: *mut InOut,
    _log: *mut c_void,
) -> i32 {
    // SAFETY: 按原接口接管端口描述符，剩余描述符在函数返回前释放。
    unsafe {
        let ret = append(graph, filters, &mut inputs, &mut outputs, true);
        avfilter_inout_free(&mut inputs);
        avfilter_inout_free(&mut outputs);
        ret
    }
}

unsafe fn configure(g: &mut RawGraph) -> Fallible<()> {
    if !g.source.is_null() {
        return Err(EINVAL);
    }
    let mut srcs = Vec::new();
    let mut dst = None;
    let mut pending = Vec::new();
    // SAFETY: 所有节点都由本图创建。连线经过 connect 检查，一条边只对应一个输入和输出。
    unsafe {
        for &p in &g.contexts {
            let c = &*p;
            if c.spec.is_none()
                || c.incoming[..c.n_in as usize]
                    .iter()
                    .chain(&c.outgoing[..c.n_out as usize])
                    .any(|p| p.is_null())
            {
                return Err(EINVAL);
            }
            match (*c.filter).kind {
                "buffer" | "abuffer" => srcs.push(p),
                "buffersink" | "abuffersink" if dst.is_none() => dst = Some(p),
                "buffersink" | "abuffersink" => return Err(EINVAL),
                _ => pending.push(p),
            }
        }
        let sink = dst.ok_or(EINVAL)?;
        if srcs.is_empty() {
            return Err(EINVAL);
        }
        let audio = (*(*srcs[0]).filter).kind == "abuffer";
        if srcs
            .iter()
            .any(|&s| ((*(*s).filter).kind == "abuffer") != audio)
            || audio != ((*(*sink).filter).kind == "abuffersink")
        {
            return Err(EINVAL);
        }
        if audio {
            // 初始化后还可能经 parameters_set 更改采样率、声道数或时基。
            for &s in &srcs {
                let mut params = (*s).params;
                frames::audio::parse(&mut params, "")?;
                (*s).params = params;
            }
            let has_amix = pending.iter().any(|&p| (*(*p).filter).kind == "amix");
            if srcs.len() == 1 && !has_amix {
                return frames::audio::linear(g, srcs[0], sink, true);
            }
            return frames::audio::amix::configure(g, &srcs, sink);
        }
        if srcs.len() != 1 {
            return Err(EINVAL);
        }
        let source = srcs[0];
        let params = (*source).params;
        let format = params.validate()?;
        if params.format == 117 {
            return frames::audio::linear(g, source, sink, audio);
        }
        // 空读时同一上游节点的请求会合并。分支在不同滤镜中分别激活时，
        // 源端能观察到多次失败。堆叠滤镜重新创建输出帧，时长初始值为 0。
        g.requests = 1;
        g.branch_peak = 1;
        for &ctx in &pending {
            let c = &*ctx;
            let kind = (*c.filter).kind;
            if kind == "split" {
                g.branch_peak = g.branch_peak.max(c.n_out as usize);
            }
            if matches!(kind, "hstack" | "vstack" | "xstack" | "overlay") {
                g.stack |= kind != "overlay";
                let mut sources = std::collections::BTreeSet::new();
                for &link in &c.incoming[..c.n_in as usize] {
                    sources.insert((*link).src);
                }
                let requests = if kind == "overlay" {
                    c.n_in
                } else {
                    sources.len() as u32
                };
                g.requests = g.requests.max(requests);
            }
        }
        let mut slots = BTreeMap::from([((*source).outgoing[0], 0usize)]);
        let mut nodes = Vec::new();
        while !pending.is_empty() {
            // 若无就绪节点，剩余分支中存在环路，立即报错，避免配置阶段死循环。
            let index = pending
                .iter()
                .position(|&p| {
                    let c = &*p;
                    c.incoming[..c.n_in as usize]
                        .iter()
                        .all(|p| slots.contains_key(p))
                })
                .ok_or(EINVAL)?;
            let c = &mut *pending.remove(index);
            c.stage = nodes.len();
            let inputs = c.incoming[..c.n_in as usize]
                .iter()
                .map(|p| slots[p])
                .collect();
            let outputs = c.outgoing[..c.n_out as usize]
                .iter()
                .map(|&p| {
                    let i = slots.len();
                    slots.insert(p, i);
                    i
                })
                .collect();
            nodes.push(Node {
                filter: c.spec.clone().ok_or(EINVAL)?,
                inputs,
                outputs,
            });
        }
        let last = *slots.get(&(*sink).incoming[0]).ok_or(EINVAL)?;
        let requested = (*sink).params.format;
        let mut uses = vec![1; slots.len()];
        let mut final_slot = last;
        // 接收端约束由末尾转换完成，灰度只需要最终亮度平面。
        if requested >= 0 {
            let target = if requested == 8 { 0 } else { requested };
            let fmt = PIXELS.iter().find(|(id, _)| *id == target).ok_or(EINVAL)?.1;
            final_slot = uses.len();
            uses.push(0);
            nodes.push(Node {
                filter: format!("format={}", fmt.name()),
                inputs: vec![last],
                outputs: vec![final_slot],
            });
        }
        uses[final_slot] = 0;
        let graph = Graph {
            input: "in".into(),
            output: None,
            image: false,
            nodes,
            uses,
            sink: final_slot,
        };
        let range = match params.color_range {
            1 => ColorRange::Limited,
            2 => ColorRange::Full,
            _ => ColorRange::Unspecified,
        };
        let pipeline = Pipeline::compile(
            &graph,
            (params.w as u32, params.h as u32),
            format,
            range,
            false,
            None,
            params.tb.num as f64 / params.tb.den as f64,
        )
        .map_err(|_| EINVAL)?;
        if g.no_auto_convert
            && requested >= 0
            && pixel_id(pipeline.dimensions[last].1)? != requested
        {
            return Err(EINVAL);
        }
        // 自动插入的灰度转换只接受原版 swscale 协商支持的 YUV 矩阵。
        if requested == 8 && params.format == 0 && g.contexts.len() == 2 {
            match params.colorspace {
                0..=2 | 4..=7 | 9 => {}
                3 => return Err(EINVAL),
                _ => return Err(-rustix::io::Errno::NOSYS.raw_os_error()),
            }
        }
        // 缩放保持显示宽高比，旋转交换像素宽高比，其余节点沿用主输入比例。
        let mut aspects = vec![params.sar; pipeline.dimensions.len()];
        for node in &graph.nodes {
            let input = node.inputs[0];
            let mut sar = aspects[input];
            if sar.num > 0 && node.filter.starts_with("scale=") {
                let (w, h) = pipeline.dimensions[input].0;
                let (ow, oh) = pipeline.dimensions[node.outputs[0]].0;
                let num = i64::from(sar.num) * i64::from(w) * i64::from(oh);
                let den = i64::from(sar.den) * i64::from(h) * i64::from(ow);
                let factor = crate::av_gcd(num, den);
                sar = Ratio {
                    num: i32::try_from(num / factor).map_err(|_| EINVAL)?,
                    den: i32::try_from(den / factor).map_err(|_| EINVAL)?,
                };
            } else if sar.num > 0 && node.filter.starts_with("transpose") {
                sar = Ratio {
                    num: sar.den,
                    den: sar.num,
                };
            }
            for &slot in &node.outputs {
                aspects[slot] = sar
            }
        }
        for (p, slot) in slots {
            let ((w, h), fmt) = pipeline.dimensions[slot];
            let link = &mut *p;
            link.w = w as i32;
            link.h = h as i32;
            link.format = if slot == last && requested >= 0 {
                requested
            } else {
                pixel_id(fmt)?
            };
            link.tb = params.tb;
            link.side_data = params.side_data;
            link.nb_side_data = params.nb_side_data;
            link.sar = aspects[slot];
            if link.format == 8 {
                // 灰度输出协商为全范围，链接不携带色度位置及彩色矩阵。
                link.colorspace = 2;
                link.color_range = 2;
                link.alpha_mode = 0;
                link.chroma_location = 0;
            } else {
                link.colorspace = params.colorspace;
                link.color_range = params.color_range;
                link.alpha_mode = params.alpha_mode;
                link.chroma_location = params.chroma_location;
            }
        }
        g.pipeline = Some(pipeline);
        g.source = source;
        g.sink = sink;
        Ok(())
    }
}

#[unsafe(no_mangle)]
pub(in crate::filtergraph::ffi) unsafe extern "C" fn avfilter_graph_config(
    graph: *mut RawGraph,
    _log: *mut c_void,
) -> i32 {
    // SAFETY: 图由调用者独占，节点和连线在整个配置过程中不会被外部释放。
    status(|| unsafe { configure(graph.as_mut().ok_or(EINVAL)?) })
}

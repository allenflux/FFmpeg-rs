//! 图分段构建。解析阶段只持有标签、选项和待创建的滤镜名称。
//! C 侧可逐阶段修改名称、字典和标签，图只接管已经创建的上下文。
use super::*;
use crate::dict::{Dict, av_dict_free, av_dict_set};
use crate::filtergraph::{label, temporal};

#[repr(C)]
struct Label {
    name: *mut c_char,
}
#[repr(C)]
#[derive(Default)]
struct Pending {
    context: *mut Context,
    name: *mut c_char,
    instance: *mut c_char,
    opts: *mut Dict,
    inputs: *mut *mut Label,
    n_in: u32,
    outputs: *mut *mut Label,
    n_out: u32,
    left: Pads,
    right: Pads,
}
#[derive(Default)]
struct Pads {
    labels: Vec<Label>,
    indices: Vec<*mut Label>,
}
#[repr(C)]
#[derive(Default)]
struct Chain {
    filters: *mut *mut Pending,
    count: usize,
    data: Vec<Pending>,
    indices: Vec<*mut Pending>,
}
#[repr(C)]
#[derive(Default)]
struct Segment {
    graph: *mut RawGraph,
    chains: *mut *mut Chain,
    count: usize,
    scale: *mut c_char,
    data: Vec<Chain>,
    indices: Vec<*mut Chain>,
}
impl Drop for Label {
    fn drop(&mut self) {
        // SAFETY: 标签字符串由 av_strdup 或调用者按相同约定分配。
        unsafe { av_free(self.name.cast()) }
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        // SAFETY: 已创建的上下文归图持有，只释放尚未转交的字符串和选项。
        unsafe {
            av_free(self.name.cast());
            av_free(self.instance.cast());
            av_dict_free(&mut self.opts)
        }
    }
}
impl Drop for Segment {
    fn drop(&mut self) {
        // SAFETY: 调用者可按接口约定替换缩放选项，交还时为空或 av_malloc 分配。
        unsafe { av_free(self.scale.cast()) }
    }
}
fn duplicate(s: &str) -> Fallible<*mut c_char> {
    let s = CString::new(s).map_err(|_| EINVAL)?;
    // SAFETY: 临时输入字符串存活至复制结束。
    let p = unsafe { av_strdup(s.as_ptr()) };
    if p.is_null() { Err(ENOMEM) } else { Ok(p) }
}
fn table<T>(data: &mut [T], indices: &mut Vec<*mut T>) -> *mut *mut T {
    indices.extend(data.iter_mut().map(ptr::from_mut));
    if indices.is_empty() {
        null_mut()
    } else {
        indices.as_mut_ptr()
    }
}
impl Pads {
    fn parse(&mut self, s: &mut &str) -> Fallible<*mut *mut Label> {
        while s.starts_with('[') {
            if self.labels.len() == MAX_INPUTS {
                return Err(EINVAL);
            }
            self.labels.push(Label {
                name: duplicate(&label(s).map_err(|_| EINVAL)?)?,
            })
        }
        Ok(table(&mut self.labels, &mut self.indices))
    }
    unsafe fn name(&self, i: usize) -> Fallible<Option<&str>> {
        if let Some(p) = self.labels.get(i)
            && !p.name.is_null()
        {
            // SAFETY: 标签数组由分段持有，字符串可由调用者在本阶段前替换。
            return unsafe { text(p.name).map(Some) };
        }
        Ok(None)
    }
}
pub(in crate::filtergraph::ffi) fn keys(kind: &str) -> &'static [&'static str] {
    match kind {
        "scale" => &["w", "h", "flags"],
        "crop" | "pad" => &["w", "h", "x", "y", "color"],
        "overlay" => &["x", "y"],
        "hstack" | "vstack" | "xstack" => &["inputs"],
        "removegrain" => &["m0", "m1", "m2", "m3"],
        "boxblur" => &["luma_radius", "luma_power", "chroma_radius", "chroma_power"],
        "split" => &["outputs"],
        "format" => &["pix_fmts"],
        "transpose" => &["dir"],
        "setpts" | "select" | "asetpts" | "asettb" => &["expr"],
        "atrim" => &[
            "start",
            "end",
            "start_pts",
            "end_pts",
            "duration",
            "start_sample",
            "end_sample",
        ],
        "afade" => &[
            "type",
            "start_sample",
            "nb_samples",
            "start_time",
            "duration",
            "curve",
            "silence",
            "unity",
        ],
        "asetrate" => &["sample_rate"],
        "aselect" => &["expr", "outputs"],
        "apad" => &[
            "packet_size",
            "pad_len",
            "whole_len",
            "pad_dur",
            "whole_dur",
        ],
        "pan" => &["args"],
        "crystalizer" => &["i", "c"],
        "extrastereo" => &["m", "c"],
        "dcshift" => &["shift", "limitergain"],
        "earwax" => &[],
        "adelay" => &["delays", "all"],
        "aemphasis" => &["level_in", "level_out", "mode", "type"],
        "agate" => &[
            "level_in",
            "mode",
            "range",
            "threshold",
            "ratio",
            "attack",
            "release",
            "makeup",
            "knee",
            "detection",
            "link",
            "level_sc",
        ],
        "stereotools" => &[
            "level_in",
            "level_out",
            "balance_in",
            "balance_out",
            "softclip",
            "mutel",
            "muter",
            "phasel",
            "phaser",
            "mode",
            "slev",
            "sbal",
            "mlev",
            "mpan",
            "base",
            "delay",
            "sclevel",
            "phase",
            "bmode_in",
            "bmode_out",
        ],
        "tremolo" => &["f", "d"],
        "hdcd" => &[
            "disable_autoconvert",
            "process_stereo",
            "cdt_ms",
            "force_pe",
            "analyze_mode",
            "bits_per_sample",
        ],
        "aecho" => &["in_gain", "out_gain", "delays", "decays"],
        "asetnsamples" => &["nb_out_samples", "pad"],
        "aresample" => &["sample_rate"],
        "aformat" => &["sample_fmts", "sample_rates", "channel_layouts"],
        "setrange" => &["range"],
        "fade" => &["type", "start_frame", "nb_frames"],
        "volume" => &["volume"],
        "thumbnail" => &["n"],
        "eq" => &["contrast", "brightness", "saturation", "gamma"],
        "drawbox" => &["x", "y", "w", "h", "color", "thickness"],
        _ => &[],
    }
}
impl Pending {
    fn parse(s: &str) -> Fallible<Self> {
        let mut f = Self::default();
        let mut rest = s.trim();
        f.inputs = f.left.parse(&mut rest)?;
        f.n_in = f.left.labels.len() as u32;
        let n = rest.find('[').unwrap_or(rest.len());
        let token = rest[..n].trim();
        rest = &rest[n..];
        f.outputs = f.right.parse(&mut rest)?;
        f.n_out = f.right.labels.len() as u32;
        if !rest.is_empty() {
            return Err(EINVAL);
        }
        let (id, args) = token.split_once('=').unwrap_or((token, ""));
        let (kind, instance) = id.split_once('@').unwrap_or((id, ""));
        if kind.is_empty() || kind.len() > 128 || instance.len() > 128 {
            return Err(EINVAL);
        }
        f.name = duplicate(kind)?;
        if !instance.is_empty() {
            f.instance = duplicate(instance)?;
        }
        if !args.is_empty() {
            for (i, part) in args.split(':').enumerate() {
                let (key, value) = if kind == "pan" {
                    ("args", part.strip_prefix("args=").unwrap_or(part))
                } else if let Some(pair) = part.split_once('=') {
                    pair
                } else {
                    (*keys(kind).get(i).ok_or(EINVAL)?, part)
                };
                let k = CString::new(key).map_err(|_| EINVAL)?;
                let v = CString::new(value).map_err(|_| EINVAL)?;
                // SAFETY: 字典在 pending 析构前由其独占，键值在本次调用时复制。
                let code = unsafe { av_dict_set(&mut f.opts, k.as_ptr(), v.as_ptr(), 0) };
                if code < 0 {
                    return Err(code);
                }
            }
        }
        Ok(f)
    }
    fn ready(&self) -> Fallible<bool> {
        if !self.name.is_null() {
            Err(EINVAL)
        } else {
            Ok(!self.context.is_null())
        }
    }
}
impl Segment {
    fn filters(&mut self) -> impl Iterator<Item = &mut Pending> {
        self.data.iter_mut().flat_map(|c| c.data.iter_mut())
    }
    unsafe fn create(&mut self) -> Fallible<()> {
        if !self.scale.is_null() {
            return Err(EINVAL);
        }
        let graph = self.graph;
        // SAFETY: 本阶段只创建仍保留名称的节点，并在转交图后清空名称。
        unsafe {
            for (i, f) in self.filters().enumerate() {
                if f.name.is_null() {
                    continue;
                }
                if !f.context.is_null() {
                    return Err(EINVAL);
                }
                let kind = text(f.name)?;
                let filter = FILTERS
                    .iter()
                    .find(|x| x.kind == kind)
                    .ok_or(-i32::from_le_bytes(*b"\xf8FIL"))?;
                let name = if f.instance.is_null() {
                    format!("Parsed_{kind}_{i}")
                } else {
                    format!("{kind}@{}", text(f.instance)?)
                };
                f.context = allocate(graph, filter, &name)?;
                av_free(std::mem::replace(&mut f.name, null_mut()).cast());
                av_free(std::mem::replace(&mut f.instance, null_mut()).cast());
            }
        }
        Ok(())
    }
    unsafe fn apply_opts(&mut self) -> Fallible<()> {
        let mut remaining = false;
        // SAFETY: 所有上下文归同一图管理，选项字典由本分段持有并允许修改。
        unsafe {
            for f in self.filters() {
                if !f.ready()? || f.opts.is_null() {
                    continue;
                }
                let code = options::apply_dict(f.context.cast(), &mut f.opts, 1);
                if code < 0 {
                    return Err(code);
                }
                remaining |= !f.opts.is_null()
            }
        }
        if remaining {
            Err(options::NOT_FOUND)
        } else {
            Ok(())
        }
    }
    unsafe fn initialize(&mut self) -> Fallible<()> {
        // SAFETY: 同一上下文只初始化一次，已初始化和禁用的节点保持不变。
        unsafe {
            for f in self.filters() {
                if f.ready()? && (*f.context).spec.is_none() {
                    init(f.context, "")?
                }
            }
        }
        Ok(())
    }
    unsafe fn link(&self, inputs: *mut *mut InOut, outputs: *mut *mut InOut) -> Fallible<()> {
        if inputs.is_null() || outputs.is_null() || inputs == outputs {
            return Err(EINVAL);
        }
        // SAFETY: 先收集未连接端口，匹配标签与相邻链，最终发布两个独立的未连接端口链表。
        unsafe {
            *inputs = null_mut();
            *outputs = null_mut();
            let mut left = Vec::new();
            let mut right = Vec::new();
            for chain in &self.data {
                let mut previous: Vec<Port> = vec![];
                for f in &chain.data {
                    if !f.ready()? {
                        continue;
                    }
                    let c = &*f.context;
                    if c.spec.is_none() || f.n_in > c.n_in || f.n_out > c.n_out {
                        return Err(EINVAL);
                    }
                    for i in 0..c.n_in {
                        if !c.incoming[i as usize].is_null() {
                            continue;
                        }
                        let name = f.left.name(i as usize)?;
                        if name.is_none() && !previous.is_empty() {
                            let (src, index) = previous.remove(0);
                            connect(src, index, f.context, i)?;
                        } else {
                            left.push((name, (f.context, i)))
                        }
                    }
                    right.extend(previous.drain(..).map(|p| (None, p)));
                    for i in 0..c.n_out {
                        if !c.outgoing[i as usize].is_null() {
                            continue;
                        }
                        let name = f.right.name(i as usize)?;
                        if name.is_some() {
                            right.push((name, (f.context, i)))
                        } else {
                            previous.push((f.context, i))
                        }
                    }
                }
                right.extend(previous.into_iter().map(|p| (None, p)));
            }
            let mut inlet = Open(null_mut());
            let mut outlet = Open(null_mut());
            for (name, (src, pad)) in right.into_iter().rev() {
                if name.is_some()
                    && let Some(i) = left.iter().position(|(k, _)| *k == name)
                {
                    let (_, (dst, index)) = left.remove(i);
                    connect(src, pad, dst, index)?;
                } else {
                    let mut node = Open::new(name, (src, pad))?;
                    (*node.0).next = outlet.0;
                    outlet.0 = std::mem::replace(&mut node.0, null_mut())
                }
            }
            for (name, p) in left.into_iter().rev() {
                let mut node = Open::new(name, p)?;
                (*node.0).next = inlet.0;
                inlet.0 = std::mem::replace(&mut node.0, null_mut())
            }
            inlet.publish(inputs);
            outlet.publish(outputs);
            Ok(())
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_segment_parse(
    graph: *mut RawGraph,
    s: *const c_char,
    flags: i32,
    out: *mut *mut Segment,
) -> i32 {
    // SAFETY: 构造期间完全使用局部所有权，成功后仅向调用方发布一次分段指针。
    status(|| unsafe {
        if out.is_null() {
            return Err(EINVAL);
        }
        *out = null_mut();
        if graph.is_null() || flags != 0 {
            return Err(EINVAL);
        }
        let mut segment = Box::<Segment>::default();
        segment.graph = graph;
        let mut total = 0;
        let mut s = text(s)?.trim();
        if let Some(rest) = s.strip_prefix("sws_flags=") {
            let (value, rest) = rest.split_once(';').ok_or(EINVAL)?;
            segment.scale = duplicate(&format!("flags={value}"))?;
            s = rest
        }
        for part in s.trim_end_matches(';').split(';') {
            let mut chain = Chain::default();
            for filter in temporal::split(part).map_err(|_| EINVAL)? {
                total += 1;
                if total > MAX_NODES {
                    return Err(EINVAL);
                }
                chain.data.push(Pending::parse(filter)?)
            }
            chain.count = chain.data.len();
            chain.filters = table(&mut chain.data, &mut chain.indices);
            segment.data.push(chain)
        }
        segment.count = segment.data.len();
        segment.chains = table(&mut segment.data, &mut segment.indices);
        *out = Box::into_raw(segment);
        Ok(())
    })
}
macro_rules! phase {
    ($name:ident,$method:ident) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $name(s: *mut Segment, flags: i32) -> i32 {
            if flags != 0 {
                return EINVAL;
            }
            // SAFETY: 调用者独占分段及所属图，已完成的步骤可以重复调用。
            status(|| unsafe { s.as_mut().ok_or(EINVAL)?.$method() })
        }
    };
}
phase!(avfilter_graph_segment_create_filters, create);
phase!(avfilter_graph_segment_apply_opts, apply_opts);
phase!(avfilter_graph_segment_init, initialize);
#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_segment_link(
    s: *mut Segment,
    flags: i32,
    inputs: *mut *mut InOut,
    outputs: *mut *mut InOut,
) -> i32 {
    if flags != 0 {
        return EINVAL;
    }
    // SAFETY: 失败时销毁本步新建的连线，不影响既有图与已初始化的上下文。
    status(|| unsafe {
        let s = s.as_ref().ok_or(EINVAL)?;
        let before = ((*s.graph).contexts.len(), (*s.graph).links.len());
        s.link(inputs, outputs)
            .inspect_err(|_| (*s.graph).rollback(before.0, before.1))
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_segment_apply(
    s: *mut Segment,
    flags: i32,
    inputs: *mut *mut InOut,
    outputs: *mut *mut InOut,
) -> i32 {
    // SAFETY: 顺序执行各阶段，失败立即返回，分段仍然归调用方。
    unsafe {
        for phase in [
            avfilter_graph_segment_create_filters,
            avfilter_graph_segment_apply_opts,
            avfilter_graph_segment_init,
        ] {
            let n = phase(s, flags);
            if n < 0 {
                return n;
            }
        }
        avfilter_graph_segment_link(s, flags, inputs, outputs)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_segment_free(slot: *mut *mut Segment) {
    // SAFETY: 仅收回本模块分配的分段，图和图拥有的节点保持有效。
    unsafe {
        if !slot.is_null() && !(*slot).is_null() {
            drop(Box::from_raw(std::mem::replace(&mut *slot, null_mut())))
        }
    }
}

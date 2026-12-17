// SPDX-License-Identifier: LGPL-2.1-or-later
//! 码流过滤图。每个节点至多一路输入和一路输出，允许多条独立链。
//! 初始化时验证全图无环且所有端口连通。运行时按需克隆包，在队列满时同步返回背压。
use super::*;
use crate::dict::{Dict, av_dict_get, av_dict_set};

const MAX_NODES: usize = 128;
const NO_OPTION: i32 = -i32::from_le_bytes(*b"\xf8OPT");
#[repr(C)]
struct Graph {
    class: *const catalog::Class,
    filters: *mut *mut Node,
    count: u32,
    max_packets: u32,
    ready: bool,
    queued: usize,
    bytes: usize,
}

#[repr(C)]
struct Node {
    class: *const catalog::Class,
    filter: *const Filter,
    name: *mut c_char,
    input_pads: *mut Pad,
    inputs: *mut *mut Link,
    nb_inputs: u32,
    output_pads: *mut Pad,
    outputs: *mut *mut Link,
    nb_outputs: u32,
    priv_data: *mut c_void,
    graph: *mut Graph,
    // 自此为内部结构。端口和链路放在最终对象上，不随外部节点表的扩容移动。
    input: *mut Link,
    output: *mut Link,
    edge: Link,
    pad: Pad,
    tb: Ratio,
    params: *mut Parameters,
    initialized: bool,
    source: *mut Node,
    sink: *mut Node,
    eof: bool,
    failures: u32,
    bsf: *mut Bsf,
    queue: VecDeque<Packet>,
}
#[repr(C)]
struct Link {
    src: *mut Node,
    dst: *mut Node,
}
#[repr(C)]
struct Pad {
    name: *const c_char,
    ids: *const i32,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::offset_of!(Node, input) == 88);
    assert!(std::mem::offset_of!(Graph, ready) == 24);
};
unsafe extern "C" fn graph_name(_: *const c_void) -> *const c_char {
    c"AVBitStreamFilterGraph".as_ptr()
}
unsafe extern "C" fn node_name(p: *const c_void) -> *const c_char {
    // SAFETY: 日志回调参数为空或由过滤图持有，名称与节点同寿命。
    unsafe {
        p.cast::<Node>()
            .as_ref()
            .map_or(c"AVBitStreamFilterContext".as_ptr(), |s| {
                if s.name.is_null() {
                    (*s.filter).name
                } else {
                    s.name
                }
            })
    }
}
static GRAPH: catalog::Class = catalog::class(c"AVBitStreamFilterGraph", graph_name, 8);
static NODE: catalog::Class = catalog::class(c"AVBitStreamFilterContext", node_name, 8);

impl Node {
    fn source_node(&self) -> bool {
        ptr::eq(self.filter, &FILTERS[4])
    }
    fn sink_node(&self) -> bool {
        ptr::eq(self.filter, &FILTERS[5])
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_bsf_graph_alloc() -> *mut Graph {
    let p = av_mallocz(size_of::<Graph>()).cast::<Graph>();
    if !p.is_null() {
        // SAFETY: 全零值是未连接的有效图，初始化首字段为日志类。
        unsafe { (*p).class = &GRAPH }
    }
    p
}

unsafe fn destroy(p: *mut Node) {
    // SAFETY: 图唯一持有节点，不跟随指向其他节点的链路，不会产生递归释放。
    unsafe {
        if let Some(n) = p.as_mut() {
            for mut packet in n.queue.drain(..) {
                av_packet_unref(&mut packet)
            }
            avcodec_parameters_free(&mut n.params);
            av_bsf_free(&mut n.bsf);
            av_free(n.name.cast());
            ptr::drop_in_place(p);
            av_free(p.cast());
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_graph_free(slot: *mut *mut Graph) {
    if slot.is_null() {
        return;
    }
    // SAFETY: 先从调用者移除图，再释放其所有节点和节点表。
    unsafe {
        let p = slot.replace(null_mut());
        if let Some(g) = p.as_mut() {
            for i in 0..g.count as usize {
                destroy(*g.filters.add(i))
            }
            av_free(g.filters.cast());
            av_free(p.cast());
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_graph_get_filter(
    graph: *const Graph,
    name: *const c_char,
) -> *mut Node {
    if name.is_null() || graph.is_null() {
        return null_mut();
    }
    // SAFETY: 名称和图在查找期间有效。返回的是图持有的借用指针。
    unsafe {
        let g = &*graph;
        let key = CStr::from_ptr(name);
        for i in 0..g.count as usize {
            let n = *g.filters.add(i);
            if !(*n).name.is_null() && CStr::from_ptr((*n).name) == key {
                return n;
            }
        }
    }
    null_mut()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_graph_alloc_filter(
    slot: *mut *mut Node,
    filter: *const Filter,
    name: *const c_char,
    graph: *mut Graph,
) -> i32 {
    // SAFETY: 图在构造期间独占，只有所有嵌套字段分配成功后才把节点加入图中。
    unsafe {
        let Some(g) = graph.as_mut() else {
            return EINVAL;
        };
        if g.ready || !FILTERS.iter().any(|f| ptr::eq(f, filter)) {
            return EINVAL;
        }
        if g.count as usize >= MAX_NODES {
            return ENOMEM;
        }
        let p = av_mallocz(size_of::<Node>()).cast::<Node>();
        if p.is_null() {
            return ENOMEM;
        }
        ptr::addr_of_mut!((*p).queue).write(VecDeque::new());
        let n = &mut *p;
        n.class = &NODE;
        n.filter = filter;
        n.graph = graph;
        n.params = avcodec_parameters_alloc();
        if !name.is_null() {
            n.name = crate::avutil::av_strdup(name)
        }
        if n.params.is_null() || !name.is_null() && n.name.is_null() {
            destroy(p);
            return ENOMEM;
        }
        n.pad = Pad {
            name: c"default".as_ptr(),
            ids: (*filter).ids,
        };
        if !n.source_node() {
            n.nb_inputs = 1;
            n.input_pads = &raw mut n.pad;
            n.inputs = &raw mut n.input;
        }
        if !n.sink_node() {
            n.nb_outputs = 1;
            n.output_pads = &raw mut n.pad;
            n.outputs = &raw mut n.output;
        }
        if !n.source_node() && !n.sink_node() {
            let status = av_bsf_alloc(filter, &mut n.bsf);
            if status < 0 {
                destroy(p);
                return status;
            }
        }
        let next = crate::avutil::av_realloc_array(
            g.filters.cast(),
            g.count as usize + 1,
            size_of::<*mut Node>(),
        )
        .cast::<*mut Node>();
        if next.is_null() {
            destroy(p);
            return ENOMEM;
        }
        g.filters = next;
        *next.add(g.count as usize) = p;
        g.count += 1;
        if !slot.is_null() {
            slot.write(p)
        }
        0
    }
}
fn ratio(value: &[u8]) -> Option<Ratio> {
    let text = std::str::from_utf8(value).ok()?;
    let (a, b) = text.split_once('/').unwrap_or((text, "1"));
    let num = a.parse::<i32>().ok()?;
    let den = b.parse::<i32>().ok()?;
    (num > 0 && den > 0).then_some(Ratio { num, den })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_init_str(p: *mut Node, args: *const c_char) -> i32 {
    // SAFETY: 节点由调用方独占，选项为可选的零结尾字符串。
    unsafe {
        let Some(n) = p.as_mut() else { return EINVAL };
        if n.initialized {
            return EINVAL;
        }
        let bytes = if args.is_null() {
            &[][..]
        } else {
            CStr::from_ptr(args).to_bytes()
        };
        if n.source_node() {
            let Some(tb) = ratio(bytes.strip_prefix(b"time_base=").unwrap_or(bytes)) else {
                return EINVAL;
            };
            n.tb = tb;
        } else if !bytes.is_empty() {
            return NO_OPTION;
        }
        n.initialized = true;
        0
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_init_dict(p: *mut Node, dict: *mut *mut Dict) -> i32 {
    // SAFETY: 成功后只从调用方的字典移除已消费的项，其他选项保持不变。
    unsafe {
        if p.is_null() {
            return EINVAL;
        }
        if !(*p).source_node() {
            return av_bsf_init_str(p, ptr::null());
        }
        if dict.is_null() {
            return EINVAL;
        }
        let key = c"time_base".as_ptr();
        let entry = av_dict_get(*dict, key, ptr::null(), 0);
        if entry.is_null() {
            return EINVAL;
        }
        let ret = av_bsf_init_str(p, (*entry).value);
        if ret == 0 {
            av_dict_set(dict, key, ptr::null(), 0);
        }
        ret
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_graph_create_filter(
    slot: *mut *mut Node,
    filter: *const Filter,
    name: *const c_char,
    dict: *mut *mut Dict,
    g: *mut Graph,
) -> i32 {
    // SAFETY: 失败时回滚刚添加的最后一个节点，不影响原有链路。
    unsafe {
        let mut p = null_mut();
        let status = av_bsf_graph_alloc_filter(&mut p, filter, name, g);
        if status < 0 {
            return status;
        }
        let ret = av_bsf_init_dict(p, dict);
        if ret < 0 {
            (*g).count -= 1;
            destroy(p);
            p = null_mut()
        }
        if !slot.is_null() {
            slot.write(p)
        }
        ret
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_pad_get_name(p: *const Pad, index: i32) -> *const c_char {
    if p.is_null() || index != 0 {
        return ptr::null();
    }
    // SAFETY: 本实现每个方向至多有一个合法端口。
    unsafe { (*p).name }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_pad_get_codec_ids(p: *const Pad, index: i32) -> *const i32 {
    if p.is_null() || index != 0 {
        return ptr::null();
    }
    // SAFETY: 端口借用静态格式限制表，空值表示无限制。
    unsafe { (*p).ids }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_link(src: *mut Node, sp: u32, dst: *mut Node, dp: u32) -> i32 {
    if src == dst || src.is_null() || dst.is_null() {
        return EINVAL;
    }
    // SAFETY: 互不相同的节点由同一张图独占，链接不涉及额外分配。
    unsafe {
        let (a, b) = (&mut *src, &mut *dst);
        if !a.initialized
            || !b.initialized
            || a.graph != b.graph
            || sp >= a.nb_outputs
            || dp >= b.nb_inputs
            || !a.output.is_null()
            || !b.input.is_null()
        {
            return EINVAL;
        }
        if !a.pad.ids.is_null() && !b.pad.ids.is_null() && *a.pad.ids != *b.pad.ids {
            return EINVAL;
        }
        a.edge = Link { src, dst };
        a.output = &raw mut a.edge;
        b.input = a.output;
        0
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_source_parameters_set(p: *mut Node, params: *const Parameters) -> i32 {
    // SAFETY: 复制所有流参数，调用方在成功后即可释放原对象。
    unsafe {
        let Some(n) = p.as_mut() else { return EINVAL };
        if !n.source_node() || (*n.graph).ready {
            return EINVAL;
        }
        params::avcodec_parameters_copy(n.params, params)
    }
}
unsafe fn configure(g: &mut Graph) -> Result<(), i32> {
    if g.ready || g.count == 0 || g.count as usize > MAX_NODES {
        return Err(EINVAL);
    }
    // SAFETY: 节点表由当前图独占，逐条链从源到汇遍历，总步数最多为图的节点数。
    unsafe {
        let nodes = std::slice::from_raw_parts(g.filters, g.count as usize);
        for &p in nodes {
            let n = &*p;
            if !n.initialized
                || n.nb_inputs > 0 && n.input.is_null()
                || n.nb_outputs > 0 && n.output.is_null()
            {
                return Err(EINVAL);
            }
        }
        let mut count = 0;
        for &source in nodes {
            if !(*source).source_node() {
                continue;
            }
            let mut prev = source;
            count += 1;
            loop {
                let p = (*(*prev).output).dst;
                count += 1;
                if count > nodes.len() {
                    return Err(EINVAL);
                }
                let n = &mut *p;
                n.source = source;
                n.tb = (*prev).tb;
                if n.sink_node() {
                    params_copy(n.params, (*prev).params)?;
                    (*source).sink = p;
                    break;
                }
                let b = &mut *n.bsf;
                params_copy(b.input, (*prev).params)?;
                b.tb_in = n.tb;
                b.ready = false;
                b.init()?;
                params_copy(n.params, b.output)?;
                n.tb = b.tb_out;
                prev = p;
            }
        }
        if count != nodes.len() {
            return Err(EINVAL);
        }
        g.ready = true;
    }
    Ok(())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_graph_config(graph: *mut Graph, _log: *mut c_void) -> i32 {
    // SAFETY: 图在配置期间不可并发修改。
    unsafe { graph.as_mut() }
        .ok_or(EINVAL)
        .and_then(|g| {
            // SAFETY: 非空且由本库分配的图，内部对象由图持有。
            unsafe { configure(g) }
        })
        .err()
        .unwrap_or(0)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_source_get_status(p: *const Node) -> i32 {
    // SAFETY: 只查询由图持有的输入节点状态。
    let Some(n) = (unsafe { p.as_ref() }) else {
        return EINVAL;
    };
    if !n.source_node() {
        EINVAL
    } else if n.eof {
        // 9.1.git 的这个查询使用 AVERROR(EOF) 即 1，读取端仍返回 AVERROR_EOF。
        1
    } else {
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_source_close(p: *mut Node, _pts: i64, flags: u32) -> i32 {
    // SAFETY: 所有已提交的包均已入队，队尾即为 EOF，关闭后不可再写。
    unsafe {
        let Some(n) = p.as_mut() else { return EINVAL };
        if !n.source_node() || !(*n.graph).ready || flags & !3 != 0 {
            return EINVAL;
        }
        n.eof = true;
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_source_add_packet(p: *mut Node, pkt: *mut Packet, flags: i32) -> i32 {
    // SAFETY: 先引用源包，所有转换成功后才移交数据，错误时调用方保留原包。
    unsafe {
        if pkt.is_null() || ((*pkt).data.is_null() && (*pkt).side_data_elems == 0) {
            return av_bsf_source_close(p, NOPTS, flags as u32);
        }
        let Some(n) = p.as_mut() else { return EINVAL };
        if !n.source_node() || !(*n.graph).ready || flags & !3 != 0 || (*pkt).size < 0 {
            return EINVAL;
        }
        if n.eof {
            return EOF;
        }
        if device_buffer((*pkt).buf) {
            return ENOSYS;
        }
        let graph = &mut *n.graph;
        let limit = crate::limits::memory_bytes() / 8;
        let max = if graph.max_packets == 0 {
            4096
        } else {
            graph.max_packets.min(4096) as usize
        };
        if graph.queued >= max {
            return AGAIN;
        }
        if (*pkt).size as usize > limit.saturating_sub(graph.bytes) {
            return ENOMEM;
        }
        let sink = &mut *n.sink;
        if sink.queue.try_reserve(1).is_err() {
            return ENOMEM;
        }
        let mut out = Packet::blank();
        let status = av_packet_ref(&mut out, pkt);
        if status < 0 {
            return status;
        }
        let mut cur = (*n.output).dst;
        while cur != n.sink {
            if let Err(code) = (*(*cur).bsf).apply(&mut out) {
                av_packet_unref(&mut out);
                return code;
            }
            cur = (*(*cur).output).dst;
        }
        if out.size as usize > limit.saturating_sub(graph.bytes) {
            av_packet_unref(&mut out);
            return ENOMEM;
        }
        graph.bytes += out.size as usize;
        graph.queued += 1;
        sink.queue.push_back(out);
        n.failures = 0;
        if flags & 2 == 0 {
            av_packet_unref(pkt)
        }
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_sink_get_packet(p: *mut Node, pkt: *mut Packet, flags: i32) -> i32 {
    // SAFETY: 调用方提供空包。窥视只新增引用，常规读取移交队首包。
    unsafe {
        let Some(n) = p.as_mut() else { return EINVAL };
        if !n.sink_node() || !(*n.graph).ready || flags & !3 != 0 || pkt.is_null() {
            return EINVAL;
        }
        if let Some(front) = n.queue.front() {
            if flags & 1 != 0 {
                return av_packet_ref(pkt, front);
            }
            let Some(out) = n.queue.pop_front() else {
                return AGAIN;
            };
            (*n.graph).bytes -= out.size as usize;
            (*n.graph).queued -= 1;
            pkt.write(out);
            return 0;
        }
        let src = &mut *n.source;
        if src.eof {
            return EOF;
        }
        if flags & 2 == 0 {
            src.failures = src.failures.saturating_add(1)
        }
        AGAIN
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_graph_source_needs_input(p: *const Graph) -> i32 {
    // SAFETY: 仅在已完成配置的图中遍历输入节点，按请求次数和添加顺序排序。
    unsafe {
        let Some(g) = p.as_ref() else { return EINVAL };
        if !g.ready {
            return EINVAL;
        }
        let mut best = EOF;
        let mut requests = 0;
        let mut index = 0;
        for i in 0..g.count as usize {
            let n = &**g.filters.add(i);
            if n.source_node() {
                if !n.eof && (best == EOF || n.failures > requests) {
                    best = index;
                    requests = n.failures
                }
                index += 1;
            }
        }
        best
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_sink_get_parameters(p: *const Node) -> *const Parameters {
    // SAFETY: 返回由图持有的只读参数，不转移所有权。
    unsafe {
        p.as_ref()
            .filter(|n| n.sink_node() && (*n.graph).ready)
            .map_or(ptr::null(), |n| n.params)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_sink_get_time_base(p: *const Node) -> Ratio {
    // SAFETY: 已配置的汇节点持有上游时间基的值副本。
    unsafe {
        p.as_ref()
            .filter(|n| n.sink_node() && (*n.graph).ready)
            .map_or(ZERO, |n| n.tb)
    }
}

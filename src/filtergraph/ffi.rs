// SPDX-License-Identifier: LGPL-2.1-or-later
//! FFmpeg 9.1.git 的视频滤镜 ABI。图独占上下文和连线，调用方串行操作同一图。
//! C 可见的结构前缀按原头文件排列，Rust 状态仅追加在尾部。

use super::{Graph, MAX_INPUTS, MAX_NODES, Node, Pipeline, arity};
use crate::avformat::{
    ChannelLayout, Ratio, av_buffer_ref, av_buffer_unref,
    decoder::{
        AvFrame, av_frame_alloc, av_frame_free, av_frame_move_ref, av_frame_ref, av_frame_unref,
    },
};
use crate::avutil::{av_free, av_mallocz, av_strdup};
use rff_core::{ColorRange, PixelFormat};
use std::{
    collections::VecDeque,
    ffi::{CStr, CString, c_char, c_void},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::{self, null_mut},
};

mod commands;
mod frames;
pub(crate) use frames::audio::{AudioGraph, AudioMixGraph, MixPull};
const EMPTY_LAYOUT: ChannelLayout = ChannelLayout {
    order: 0,
    nb_channels: 0,
    mask: 0,
    opaque: null_mut(),
};
mod options;
pub(crate) use options::{
    generic_get_chlayout, generic_get_sample_fmt, generic_set_chlayout, generic_set_format,
};
mod parse;

const EINVAL: i32 = -22;
const ENOMEM: i32 = -12;
const EOF: i32 = -i32::from_le_bytes(*b"EOF ");
const ZERO: Ratio = Ratio { num: 0, den: 1 };
type Fallible<T> = std::result::Result<T, i32>;

fn status(f: impl FnOnce() -> Fallible<()>) -> i32 {
    catch_unwind(AssertUnwindSafe(f))
        .unwrap_or(Err(EINVAL))
        .err()
        .unwrap_or(0)
}

unsafe fn text<'a>(p: *const c_char) -> Fallible<&'a str> {
    if p.is_null() {
        return Ok("");
    }
    // SAFETY: 外部参数必须是生存期覆盖当前调用的 NUL 结尾字符串。
    let s = unsafe { CStr::from_ptr(p) };
    if s.to_bytes().len() > 65536 {
        return Err(EINVAL);
    }
    s.to_str().map_err(|_| EINVAL)
}

#[repr(C)]
struct Pad {
    name: *const c_char,
}
// SAFETY: 静态表只指向程序常量字符串，一经初始化不再写入。
unsafe impl Sync for Pad {}
static PADS: [Pad; MAX_INPUTS] = [const {
    Pad {
        name: c"default".as_ptr(),
    }
}; MAX_INPUTS];
static AUDIO: [Pad; MAX_INPUTS] = [const {
    Pad {
        name: c"default".as_ptr(),
    }
}; MAX_INPUTS];
static AMIX_PADS: [Pad; MAX_INPUTS] = [
    Pad {
        name: c"input0".as_ptr(),
    },
    Pad {
        name: c"input1".as_ptr(),
    },
    Pad {
        name: c"input2".as_ptr(),
    },
    Pad {
        name: c"input3".as_ptr(),
    },
    Pad {
        name: c"input4".as_ptr(),
    },
    Pad {
        name: c"input5".as_ptr(),
    },
    Pad {
        name: c"input6".as_ptr(),
    },
    Pad {
        name: c"input7".as_ptr(),
    },
    Pad {
        name: c"input8".as_ptr(),
    },
    Pad {
        name: c"input9".as_ptr(),
    },
    Pad {
        name: c"input10".as_ptr(),
    },
    Pad {
        name: c"input11".as_ptr(),
    },
    Pad {
        name: c"input12".as_ptr(),
    },
    Pad {
        name: c"input13".as_ptr(),
    },
    Pad {
        name: c"input14".as_ptr(),
    },
    Pad {
        name: c"input15".as_ptr(),
    },
];
fn is_audio_pads(pads: *const Pad) -> bool {
    pads == AUDIO.as_ptr() || pads == AMIX_PADS.as_ptr()
}
static OVERLAY: [Pad; 2] = [
    Pad {
        name: c"main".as_ptr(),
    },
    Pad {
        name: c"overlay".as_ptr(),
    },
];

#[repr(C)]
struct Filter {
    name: *const c_char,
    description: *const c_char,
    inputs: *const Pad,
    outputs: *const Pad,
    priv_class: *const c_void,
    flags: i32,
    kind: &'static str,
    n_in: u32,
    n_out: u32,
}
// SAFETY: 所有指针指向上面的静态只读表或字符串。
unsafe impl Sync for Filter {}

macro_rules! filter {
    ($name:literal,$desc:literal,$ni:literal,$no:literal,$flags:literal) => {
        Filter {
            name: concat!($name, "\0").as_ptr().cast(),
            description: concat!($desc, "\0").as_ptr().cast(),
            inputs: if $ni == 0 {
                ptr::null()
            } else if $ni == 2 {
                OVERLAY.as_ptr()
            } else {
                PADS.as_ptr()
            },
            outputs: if $no == 0 { ptr::null() } else { PADS.as_ptr() },
            priv_class: ptr::null(),
            flags: $flags,
            kind: $name,
            n_in: $ni,
            n_out: $no,
        }
    };
}

pub(crate) fn names() -> impl Iterator<Item = (&'static str, bool)> {
    FILTERS.iter().map(|f| {
        (
            f.kind,
            f.inputs == AUDIO.as_ptr() || f.outputs == AUDIO.as_ptr(),
        )
    })
}
static FILTERS: &[Filter] = &[
    Filter {
        outputs: AUDIO.as_ptr(),
        ..filter!("abuffer", "Buffer audio frames.", 0, 1, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        ..filter!("abuffersink", "Retrieve audio frames.", 1, 0, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("afade", "Fade in/out input audio.", 1, 1, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!(
            "asetrate",
            "Change the sample rate without altering the data.",
            1,
            1,
            8
        )
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("aselect", "Select audio frames to pass in output.", 1, 1, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("apad", "Pad audio with silence.", 1, 1, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!(
            "pan",
            "Remix channels with coefficients (panning).",
            1,
            1,
            0
        )
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!(
            "crystalizer",
            "Simple audio noise sharpening filter.",
            1,
            1,
            0
        )
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!(
            "extrastereo",
            "Increase difference between stereo audio channels.",
            1,
            1,
            0
        )
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("dcshift", "Apply a DC shift to the audio.", 1, 1, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("earwax", "Widen the stereo image.", 1, 1, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("adelay", "Delay one or more audio channels.", 1, 1, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("aecho", "Add echoing to the audio.", 1, 1, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("aemphasis", "Audio emphasis.", 1, 1, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("agate", "Audio gate.", 1, 1, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("tremolo", "Apply tremolo effect.", 1, 1, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("stereotools", "Apply various stereo tools.", 1, 1, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!(
            "hdcd",
            "Apply High Definition Compatible Digital decoding.",
            1,
            1,
            0
        )
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("anull", "Pass audio unchanged.", 1, 1, 8)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("volume", "Adjust audio volume.", 1, 1, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!(
            "atrim",
            "Pick one continuous section from the input, drop the rest.",
            1,
            1,
            8
        )
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("asetpts", "Set PTS for the output audio frame.", 1, 1, 8)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!(
            "asetnsamples",
            "Set the number of samples for each output audio frames.",
            1,
            1,
            0x20000
        )
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("asettb", "Set timebase for the audio output link.", 1, 1, 8)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!("aresample", "Resample audio data.", 1, 1, 0)
    },
    Filter {
        inputs: AUDIO.as_ptr(),
        outputs: AUDIO.as_ptr(),
        ..filter!(
            "aformat",
            "Convert the input audio to one of the specified formats.",
            1,
            1,
            8
        )
    },
    Filter {
        outputs: AUDIO.as_ptr(),
        ..filter!("amix", "Audio mixing.", 0, 1, 1)
    },
    filter!("buffer", "Buffer video frames.", 0, 1, 0),
    filter!("buffersink", "Buffer video frames for retrieval.", 1, 0, 0),
    filter!("null", "Pass the source unchanged.", 1, 1, 8),
    filter!("setpts", "Set presentation timestamps.", 1, 1, 8),
    filter!("select", "Select video frames.", 1, 1, 8),
    filter!("fade", "Fade to or from black.", 1, 1, 0),
    filter!("split", "Pass on the input to multiple outputs.", 1, 0, 2),
    filter!(
        "overlay",
        "Overlay a video source on top of the input.",
        2,
        1,
        0
    ),
    filter!("xstack", "Stack video inputs with a layout.", 0, 1, 1),
    filter!(
        "eq",
        "Adjust contrast, brightness, saturation and gamma.",
        1,
        1,
        0
    ),
    filter!("drawbox", "Draw a colored box on the input.", 1, 1, 0),
    filter!("boxblur", "Blur the input.", 1, 1, 0),
    filter!("removegrain", "Remove grain.", 1, 1, 0),
    filter!("hstack", "Stack video inputs horizontally.", 0, 1, 1),
    filter!("vstack", "Stack video inputs vertically.", 0, 1, 1),
    filter!("crop", "Crop the input video.", 1, 1, 0),
    filter!("pad", "Pad the input video.", 1, 1, 0),
    filter!("scale", "Scale the input video.", 1, 1, 0),
    filter!("format", "Convert video pixel format.", 1, 1, 0),
    filter!("hflip", "Flip the input video horizontally.", 1, 1, 0),
    filter!("vflip", "Flip the input video vertically.", 1, 1, 0),
    filter!("transpose", "Transpose the input video.", 1, 1, 0),
    filter!("negate", "Negate the input video.", 1, 1, 0),
    filter!("setrange", "Set the video color range.", 1, 1, 0),
];

#[unsafe(no_mangle)]
extern "C" fn avfilter_version() -> u32 {
    (12 << 16) | (13 << 8) | 100
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_get_by_name(name: *const c_char) -> *const Filter {
    // SAFETY: 名称为空或指向调用期间有效的 C 字符串。
    let Ok(name) = (unsafe { text(name) }) else {
        return ptr::null();
    };
    FILTERS
        .iter()
        .find(|f| f.kind == name)
        .map_or(ptr::null(), ptr::from_ref)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_filter_iterate(opaque: *mut *mut c_void) -> *const Filter {
    // SAFETY: 迭代游标是调用者独占的指针槽，只编码整数索引，不解引用其值。
    let Some(slot) = (unsafe { opaque.as_mut() }) else {
        return ptr::null();
    };
    let i = *slot as usize;
    let Some(f) = FILTERS.get(i) else {
        return ptr::null();
    };
    *slot = (i + 1) as *mut c_void;
    f
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_filter_pad_count(filter: *const Filter, out: i32) -> u32 {
    // SAFETY: 调用者传入本库查询得到的静态滤镜定义。
    let Some(f) = (unsafe { filter.as_ref() }) else {
        return 0;
    };
    if out == 0 { f.n_in } else { f.n_out }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_pad_get_name(pads: *const Pad, i: i32) -> *const c_char {
    if pads.is_null() || !(0..MAX_INPUTS as i32).contains(&i) {
        return ptr::null();
    }
    if pads == OVERLAY.as_ptr() && i > 1 {
        return ptr::null();
    }
    // SAFETY: 传入本库的端口表，索引已校验。
    unsafe { (*pads.add(i as usize)).name }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_pad_get_type(pads: *const Pad, i: i32) -> i32 {
    // SAFETY: 复用端口名称查询对索引和端口表的检查。
    if unsafe { avfilter_pad_get_name(pads, i) }.is_null() {
        -1
    } else {
        i32::from(is_audio_pads(pads))
    }
}

#[repr(C)]
struct Context {
    class: *const c_void,
    filter: *const Filter,
    name: *mut c_char,
    input_pads: *const Pad,
    inputs: *mut *mut Link,
    n_in: u32,
    output_pads: *const Pad,
    outputs: *mut *mut Link,
    n_out: u32,
    priv_data: *mut c_void,
    graph: *mut RawGraph,
    thread_type: i32,
    nb_threads: i32,
    enable_str: *mut c_char,
    is_disabled: i32,
    hw_device_ctx: *mut c_void,
    extra_hw_frames: i32,
    title: CString,
    spec: Option<String>,
    params: Params,
    side_owner: Option<frames::OwnedFrame>,
    gain: f64,
    samples: i32,
    stage: usize,
    options: std::collections::BTreeMap<String, String>,
    incoming: [*mut Link; MAX_INPUTS],
    outgoing: [*mut Link; MAX_INPUTS],
}

#[repr(C)]
struct Link {
    src: *mut Context,
    srcpad: *const Pad,
    dst: *mut Context,
    dstpad: *const Pad,
    media: i32,
    format: i32,
    w: i32,
    h: i32,
    sar: Ratio,
    colorspace: i32,
    color_range: i32,
    sample_rate: i32,
    ch_layout: ChannelLayout,
    tb: Ratio,
    side_data: *mut c_void,
    nb_side_data: i32,
    alpha_mode: i32,
    chroma_location: i32,
    incfg: [usize; 7],
    outcfg: [usize; 7],
}

#[repr(C)]
#[derive(Default)]
struct RawGraph {
    class: *const c_void,
    filters: *mut *mut Context,
    nb_filters: u32,
    scale_sws_opts: *mut c_char,
    thread_type: i32,
    nb_threads: i32,
    opaque: *mut c_void,
    execute: *mut c_void,
    aresample_swr_opts: *mut c_char,
    max_buffered_frames: u32,
    no_auto_convert: bool,
    contexts: Vec<*mut Context>,
    links: Vec<*mut Link>,
    pipeline: Option<Pipeline>,
    commands: VecDeque<commands::Command>,
    audio: bool,
    audio_plan: frames::audio::Plan,
    audio_mix: Option<Box<frames::audio::amix::MixGraph>>,
    audio_offset: i32,
    audio_peek: Option<frames::OwnedFrame>,
    source: *mut Context,
    sink: *mut Context,
    queue: VecDeque<frames::OwnedFrame>,
    eof: bool,
    failed: u32,
    limits: [Option<u32>; 5],
    peeked: bool,
    ready: usize,
    requests: u32,
    stack: bool,
    branch_peak: usize,
}

impl RawGraph {
    // 接收端预览的帧已从连线队列取出，后续读取仍应获得同一引用。
    fn queued(&self) -> usize {
        self.queue.len().saturating_sub(usize::from(self.peeked))
    }

    fn queue_limit(&self) -> usize {
        let n = self.limits[usize::from(self.audio)].unwrap_or(self.max_buffered_frames);
        if n == 0 { usize::MAX } else { n as usize }
    }

    fn clear_session(&mut self) {
        for &link in &self.links {
            // SAFETY: 这些链接都由图独占。源端可能即将释放，在此撤销下游借用。
            unsafe {
                (*link).side_data = null_mut();
                (*link).nb_side_data = 0;
            }
        }
        self.pipeline = None;
        self.queue.clear();
        self.commands.clear();
        self.audio = false;
        self.audio_plan = Default::default();
        self.audio_mix = None;
        self.audio_offset = 0;
        self.audio_peek = None;
        self.source = null_mut();
        self.sink = null_mut();
        self.eof = false;
        self.failed = 0;
        self.ready = 0;
        self.peeked = false;
        self.requests = 1;
        self.stack = false;
        self.branch_peak = 1;
    }

    fn refresh(&mut self) {
        self.nb_filters = self.contexts.len() as u32;
        self.filters = if self.contexts.is_empty() {
            null_mut()
        } else {
            self.contexts.as_mut_ptr()
        };
    }

    fn rollback(&mut self, contexts: usize, links: usize) {
        // SAFETY: 图独占每个 Box。先解除关联再销毁节点，解析失败时保留原来的上下文。
        unsafe {
            for p in self.links.drain(links..) {
                let link = Box::from_raw(p);
                for slot in &mut (*link.src).outgoing {
                    if *slot == p {
                        *slot = null_mut()
                    }
                }
                for slot in &mut (*link.dst).incoming {
                    if *slot == p {
                        *slot = null_mut()
                    }
                }
            }
            for p in self.contexts.drain(contexts..) {
                drop(Box::from_raw(p))
            }
        }
        self.refresh();
    }
}
impl Drop for RawGraph {
    fn drop(&mut self) {
        self.rollback(0, 0)
    }
}

#[unsafe(no_mangle)]
extern "C" fn avfilter_graph_alloc() -> *mut RawGraph {
    Box::into_raw(Box::new(RawGraph::default()))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_free(slot: *mut *mut RawGraph) {
    // SAFETY: 必须由本库分配，同一图上没有并发操作。
    unsafe {
        if let Some(p) = slot.as_mut()
            && !p.is_null()
        {
            drop(Box::from_raw(std::mem::replace(p, null_mut())));
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_set_max_buffered_frames(
    graph: *mut RawGraph,
    media: i32,
    n: u32,
) -> i32 {
    // SAFETY: 调用者独占有效的图，该调用仅更新缓存上限。
    let Some(g) = (unsafe { graph.as_mut() }) else {
        return EINVAL;
    };
    if !(0..5).contains(&media) {
        return EINVAL;
    }
    if n != 0 && media == i32::from(g.audio) && g.queued() > n as usize {
        return EINVAL;
    }
    g.limits[media as usize] = Some(n);
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_get_filter(
    graph: *const RawGraph,
    name: *const c_char,
) -> *mut Context {
    // SAFETY: 图拥有各个节点，查找期间不会释放。
    unsafe {
        let (Some(g), Ok(name)) = (graph.as_ref(), text(name)) else {
            return null_mut();
        };
        g.contexts
            .iter()
            .copied()
            .find(|&p| (*p).title.as_bytes() == name.as_bytes())
            .unwrap_or(null_mut())
    }
}

unsafe fn allocate(
    graph: *mut RawGraph,
    filter: *const Filter,
    name: &str,
) -> Fallible<*mut Context> {
    // SAFETY: 分配期间图由调用者独占，新增节点所有权归图。
    let g = unsafe { graph.as_mut() }.ok_or(EINVAL)?;
    let f = FILTERS.iter().find(|&p| ptr::eq(p, filter)).ok_or(EINVAL)?;
    if !g.source.is_null() || g.contexts.len() >= MAX_NODES + 2 {
        return Err(EINVAL);
    }
    let title = CString::new(name).map_err(|_| EINVAL)?;
    let mut c = Box::new(Context {
        class: ptr::from_ref(&CLASS).cast(),
        filter,
        name: title.as_ptr().cast_mut(),
        input_pads: f.inputs,
        inputs: null_mut(),
        n_in: f.n_in,
        output_pads: f.outputs,
        outputs: null_mut(),
        n_out: f.n_out,
        priv_data: null_mut(),
        graph,
        thread_type: 0,
        nb_threads: 1,
        enable_str: null_mut(),
        is_disabled: 0,
        hw_device_ctx: null_mut(),
        extra_hw_frames: -1,
        title,
        spec: None,
        params: Params::default(),
        side_owner: None,
        gain: 1.,
        samples: 0,
        stage: usize::MAX,
        options: Default::default(),
        incoming: [null_mut(); MAX_INPUTS],
        outgoing: [null_mut(); MAX_INPUTS],
    });
    c.inputs = c.incoming.as_mut_ptr();
    c.outputs = c.outgoing.as_mut_ptr();
    let p = Box::into_raw(c);
    options::track(p);
    g.contexts.push(p);
    g.refresh();
    Ok(p)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_alloc_filter(
    graph: *mut RawGraph,
    filter: *const Filter,
    name: *const c_char,
) -> *mut Context {
    // SAFETY: 名称在调用期间有效，分配函数校验滤镜定义后复制名称。
    unsafe {
        text(name)
            .and_then(|name| allocate(graph, filter, name))
            .unwrap_or(null_mut())
    }
}

unsafe fn init(p: *mut Context, args: &str) -> Fallible<()> {
    // SAFETY: 调用者提供尚未初始化的独占上下文。
    let c = unsafe { p.as_mut() }.ok_or(EINVAL)?;
    if c.spec.is_some() {
        return Err(EINVAL);
    }
    // SAFETY: 上下文的定义必定来自分配时校验过的静态表。
    let kind = unsafe { (*c.filter).kind };
    let merged = options::merge(c, args)?;
    let args = merged.as_str();
    match kind {
        "abuffer" => frames::audio::parse(&mut c.params, args)?,
        "abuffersink" | "anull" => {
            if !args.is_empty() {
                return Err(EINVAL);
            }
        }
        "volume" => c.gain = frames::audio::gain(args)?,
        "afade" | "asetrate" | "aselect" | "apad" | "pan" | "crystalizer" | "extrastereo"
        | "dcshift" | "earwax" | "adelay" | "aecho" | "aemphasis" | "agate" | "tremolo"
        | "stereotools" | "hdcd" | "atrim" | "asetpts" | "asetnsamples" | "asettb"
        | "aresample" | "aformat" => frames::audio::validate(kind, args)?,
        "amix" => {
            let cfg = frames::audio::amix::Config::parse(args)?;
            c.n_in = cfg.inputs as u32;
            c.input_pads = AMIX_PADS.as_ptr();
        }
        "buffer" => {
            c.params.parse(args)?;
            c.params.validate()?;
        }
        "buffersink" => {
            if !args.is_empty() {
                let value = args
                    .strip_prefix("pixel_formats=")
                    .or_else(|| args.strip_prefix("pix_fmts="))
                    .ok_or(EINVAL)?;
                c.params.format = options::pixel(value)?;
            }
        }
        _ => {
            let (n_in, n_out) = arity(kind, args).map_err(|_| EINVAL)?;
            c.n_in = n_in as u32;
            c.n_out = n_out as u32;
            if c.input_pads.is_null() {
                c.input_pads = PADS.as_ptr()
            }
            if c.output_pads.is_null() {
                c.output_pads = PADS.as_ptr()
            }
        }
    }
    c.spec = Some(if args.is_empty() {
        kind.to_owned()
    } else {
        format!("{kind}={args}")
    });
    Ok(())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_init_str(ctx: *mut Context, args: *const c_char) -> i32 {
    // SAFETY: 上下文独占，参数字符串仅在初始化期间借用。
    status(|| unsafe { init(ctx, text(args)?) })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_create_filter(
    out: *mut *mut Context,
    filter: *const Filter,
    name: *const c_char,
    args: *const c_char,
    _opaque: *mut c_void,
    graph: *mut RawGraph,
) -> i32 {
    // SAFETY: 输出槽可写，图由调用者独占，失败时撤销本次分配。
    status(|| unsafe {
        let out = out.as_mut().ok_or(EINVAL)?;
        *out = null_mut();
        let p = allocate(graph, filter, text(name)?)?;
        if let Err(e) = text(args).and_then(|s| init(p, s)) {
            let g = &mut *graph;
            g.rollback(g.contexts.len() - 1, g.links.len());
            return Err(e);
        }
        *out = p;
        Ok(())
    })
}

unsafe fn connect(src: *mut Context, from: u32, dst: *mut Context, to: u32) -> Fallible<()> {
    if src == dst {
        return Err(EINVAL);
    }
    // SAFETY: 两个不同上下文均由同一图持有，只允许在配置前建立连线。
    unsafe {
        let a = src.as_mut().ok_or(EINVAL)?;
        let b = dst.as_mut().ok_or(EINVAL)?;
        if is_audio_pads(a.output_pads) != is_audio_pads(b.input_pads)
            || a.graph != b.graph
            || from >= a.n_out
            || to >= b.n_in
            || a.spec.is_none()
            || b.spec.is_none()
        {
            return Err(EINVAL);
        }
        let g = &mut *a.graph;
        let left = &mut a.outgoing[from as usize];
        let right = &mut b.incoming[to as usize];
        if !g.source.is_null() || !left.is_null() || !right.is_null() {
            return Err(EINVAL);
        }
        // Link 是纯 C 布局，未协商的格式和颜色空间有独立的缺省值。
        let mut link = Box::new(std::mem::zeroed::<Link>());
        link.src = src;
        link.dst = dst;
        link.srcpad = a.output_pads.add(from as usize);
        link.dstpad = b.input_pads.add(to as usize);
        link.format = -1;
        link.media = i32::from(is_audio_pads(a.output_pads));
        link.colorspace = 2;
        let p = Box::into_raw(link);
        *left = p;
        *right = p;
        g.links.push(p);
        Ok(())
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_link(
    src: *mut Context,
    from: u32,
    dst: *mut Context,
    to: u32,
) -> i32 {
    // SAFETY: 调用者保证两端仍然有效，connect 会核对所属图和端口下标。
    status(|| unsafe { connect(src, from, dst, to) })
}

// AVBufferSrcParameters 在 C 侧由 av_mallocz 分配，内部指针只在设置参数时借用。
#[repr(C)]
#[derive(Clone, Copy)]
struct Params {
    format: i32,
    tb: Ratio,
    w: i32,
    h: i32,
    sar: Ratio,
    fps: Ratio,
    hardware: *mut c_void,
    sample_rate: i32,
    ch_layout: ChannelLayout,
    colorspace: i32,
    color_range: i32,
    side_data: *mut c_void,
    nb_side_data: i32,
    alpha_mode: i32,
    chroma_location: i32,
}
impl Default for Params {
    fn default() -> Self {
        Self {
            format: -1,
            tb: ZERO,
            w: 0,
            h: 0,
            sar: ZERO,
            fps: ZERO,
            hardware: null_mut(),
            sample_rate: 0,
            ch_layout: EMPTY_LAYOUT,
            colorspace: 2,
            color_range: 0,
            side_data: null_mut(),
            nb_side_data: 0,
            alpha_mode: 0,
            chroma_location: 0,
        }
    }
}

const PIXELS: &[(i32, PixelFormat)] = &[
    (0, PixelFormat::Yuv420p),
    (2, PixelFormat::Rgb24),
    (4, PixelFormat::Yuv422p),
    (5, PixelFormat::Yuv444p),
    (26, PixelFormat::Rgba),
];
fn pixel_id(f: PixelFormat) -> Fallible<i32> {
    PIXELS
        .iter()
        .find(|(_, p)| *p == f)
        .map(|(n, _)| *n)
        .ok_or(EINVAL)
}

fn ratio(s: &str) -> Fallible<Ratio> {
    let (n, d) = s.split_once('/').unwrap_or((s, "1"));
    let num = n.parse().map_err(|_| EINVAL)?;
    let den = d.parse().map_err(|_| EINVAL)?;
    if num < 0 || den <= 0 {
        return Err(EINVAL);
    }
    Ok(Ratio { num, den })
}

impl Params {
    fn parse(&mut self, args: &str) -> Fallible<()> {
        if args.is_empty() {
            return Ok(());
        }
        for part in args.split(':') {
            let (key, v) = part.split_once('=').ok_or(EINVAL)?;
            match key {
                "video_size" | "s" => {
                    let (w, h) = v.split_once('x').ok_or(EINVAL)?;
                    self.w = w.parse().map_err(|_| EINVAL)?;
                    self.h = h.parse().map_err(|_| EINVAL)?;
                }
                "width" | "w" => self.w = v.parse().map_err(|_| EINVAL)?,
                "height" | "h" => self.h = v.parse().map_err(|_| EINVAL)?,
                "pix_fmt" => {
                    self.format = match v.parse() {
                        Ok(i) => i,
                        Err(_) => pixel_id(PixelFormat::from_name(v).ok_or(EINVAL)?)?,
                    }
                }
                "time_base" => self.tb = ratio(v)?,
                "pixel_aspect" | "sar" => self.sar = ratio(v)?,
                "frame_rate" => self.fps = ratio(v)?,
                "colorspace" => {
                    self.colorspace = match v {
                        "bt709" => 1,
                        "bt470bg" => 5,
                        "smpte170m" => 6,
                        _ => v.parse().map_err(|_| EINVAL)?,
                    }
                }
                "range" => {
                    self.color_range = match v {
                        "tv" | "limited" => 1,
                        "pc" | "full" => 2,
                        _ => v.parse().map_err(|_| EINVAL)?,
                    }
                }
                _ => return Err(EINVAL),
            }
        }
        Ok(())
    }
    fn validate(&self) -> Fallible<PixelFormat> {
        if self.tb.num <= 0
            || self.tb.den <= 0
            || self.sar.num < 0
            || self.sar.den <= 0
            || self.fps.num < 0
            || self.fps.den <= 0
            || !(0..=2).contains(&self.color_range)
        {
            return Err(EINVAL);
        }
        crate::video::check_size((self.w as u32, self.h as u32)).map_err(|_| EINVAL)?;
        if self.format == 117 {
            // SAFETY: 持有独立的 AVBuffer 引用。仅允许与已初始化 CUDA 池尺寸一致的源。
            if !unsafe { crate::gpu::valid_pool(self.hardware.cast(), self.w, self.h) } {
                return Err(EINVAL);
            }
            return Ok(PixelFormat::Yuv420p);
        }
        if !self.hardware.is_null() {
            return Err(EINVAL);
        }
        PIXELS
            .iter()
            .find(|(n, _)| *n == self.format)
            .map(|(_, p)| *p)
            .ok_or(EINVAL)
    }
}

#[unsafe(no_mangle)]
extern "C" fn av_buffersrc_parameters_alloc() -> *mut Params {
    let p = av_mallocz(size_of::<Params>()).cast::<Params>();
    if !p.is_null() {
        // SAFETY: 刚分配的非空内存大小与 Params 一致且满足对齐要求。
        unsafe { p.write(Params::default()) }
    }
    p
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffersrc_parameters_set(ctx: *mut Context, param: *const Params) -> i32 {
    // SAFETY: 参数结构在本次调用期间有效，仅复制纯值字段，不接管调用者的指针。
    status(|| unsafe {
        let c = ctx.as_mut().ok_or(EINVAL)?;
        let p = param.as_ref().ok_or(EINVAL)?;
        if !matches!((*c.filter).kind, "buffer" | "abuffer")
            || !(*c.graph).source.is_null()
            || (!p.hardware.is_null() && p.format != 117)
            || p.ch_layout.order > 1
        {
            return Err(EINVAL);
        }
        let owner = frames::copy_side_data(p)?;
        let s = &mut c.params;
        if !p.hardware.is_null() {
            if (*c.filter).kind != "buffer" || !crate::gpu::valid_pool(p.hardware.cast(), p.w, p.h)
            {
                return Err(EINVAL);
            }
            let reference = av_buffer_ref(p.hardware.cast());
            if reference.is_null() {
                return Err(ENOMEM);
            }
            av_buffer_unref((&raw mut s.hardware).cast());
            s.hardware = reference.cast();
        }
        if let Some(data) = owner {
            s.side_data = (*data.ptr).side_data.cast();
            s.nb_side_data = (*data.ptr).nb_side_data;
            c.side_owner = Some(data)
        }
        if p.sample_rate > 0 {
            s.sample_rate = p.sample_rate
        }
        if p.ch_layout.nb_channels > 0 {
            s.ch_layout = p.ch_layout
        }
        if p.w > 0 {
            s.w = p.w
        }
        if p.h > 0 {
            s.h = p.h
        }
        if p.format >= 0 {
            s.format = p.format
        }
        if p.tb.num > 0 {
            s.tb = p.tb
        }
        if p.fps.num > 0 {
            s.fps = p.fps
        }
        if p.sar.num > 0 {
            s.sar = p.sar
        }
        s.colorspace = p.colorspace;
        s.color_range = p.color_range;
        s.alpha_mode = p.alpha_mode;
        s.chroma_location = p.chroma_location;
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_free(p: *mut Context) {
    // SAFETY: 解除与该节点相关的所有边后，其他节点不再持有即将释放的指针。
    unsafe {
        if p.is_null() {
            return;
        }
        let g = &mut *(*p).graph;
        let Some(i) = g.contexts.iter().position(|&c| c == p) else {
            return;
        };
        g.clear_session();
        g.links.retain(|&link| {
            if (*link).src != p && (*link).dst != p {
                return true;
            }
            let l = Box::from_raw(link);
            for slot in &mut (*l.src).outgoing {
                if *slot == link {
                    *slot = null_mut()
                }
            }
            for slot in &mut (*l.dst).incoming {
                if *slot == link {
                    *slot = null_mut()
                }
            }
            false
        });
        drop(Box::from_raw(g.contexts.remove(i)));
        g.refresh()
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_dump(
    graph: *const RawGraph,
    _options: *const c_char,
) -> *mut c_char {
    use std::fmt::Write;
    // SAFETY: 名称来自图持有的 CString。返回的字符串独立分配，供调用者 av_free。
    unsafe {
        let Some(g) = graph.as_ref() else {
            return null_mut();
        };
        let mut s = String::new();
        for &c in &g.contexts {
            let c = &*c;
            let _ = writeln!(s, "{} ({})", c.title.to_string_lossy(), (*c.filter).kind);
            for &link in &c.outgoing {
                if let Some(l) = link.as_ref() {
                    let _ = writeln!(
                        s,
                        "  {}x{} [{}] -> {}",
                        l.w,
                        l.h,
                        l.format,
                        (*l.dst).title.to_string_lossy()
                    );
                }
            }
            if s.len() > 65536 {
                return null_mut();
            }
        }
        CString::new(s).map_or(null_mut(), |s| av_strdup(s.as_ptr()))
    }
}

// AVClass 的私有选项和子对象由 options 模块直接维护，不公开内部 Rust 对象。
#[repr(C)]
struct Class {
    name: *const c_char,
    item_name: unsafe extern "C" fn(*const Context) -> *const c_char,
    options: *const c_void,
    version: i32,
    log_level_offset: i32,
    parent_offset: i32,
    category: i32,
    methods: [*const c_void; 4],
    state_offset: i32,
}
// SAFETY: 静态结构只含常量和不修改共享状态的函数。
unsafe impl Sync for Class {}
unsafe extern "C" fn item_name(ctx: *const Context) -> *const c_char {
    // SAFETY: 滤镜名称由上下文持有，在该对象释放前有效。
    unsafe { ctx.as_ref().map_or(CLASS.name, |c| c.name) }
}
static CLASS: Class = Class {
    name: c"AVFilter".as_ptr(),
    item_name,
    options: ptr::null(),
    version: (61 << 16) | (22 << 8) | 100,
    log_level_offset: 0,
    parent_offset: 0,
    category: 7,
    methods: [ptr::null(); 4],
    state_offset: 0,
};
#[unsafe(no_mangle)]
extern "C" fn avfilter_get_class() -> *const Class {
    &CLASS
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_set_auto_convert(graph: *mut RawGraph, flags: u32) {
    // SAFETY: 调用者独占图，配置前可调整格式协商策略。
    if let Some(g) = unsafe { graph.as_mut() } {
        g.no_auto_convert = flags != 0
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_insert_filter(
    link: *mut Link,
    filter: *mut Context,
    input: u32,
    output: u32,
) -> i32 {
    // 保留原连线作为新滤镜的输入，先接通下游。失败时恢复原来的目标端口。
    // SAFETY: 原连线及插入节点在调用期间有效，需在同一未配置的图中独占修改。
    status(|| unsafe {
        if filter.is_null() || link.is_null() || filter == (*link).src || filter == (*link).dst {
            return Err(EINVAL);
        }
        let dst = (*link).dst;
        if (*filter).graph != (*dst).graph
            || input >= (*filter).n_in
            || output >= (*filter).n_out
            || !(*filter).incoming[input as usize].is_null()
        {
            return Err(EINVAL);
        }
        let i = (*dst)
            .incoming
            .iter()
            .position(|&p| p == link)
            .ok_or(EINVAL)?;
        (*dst).incoming[i] = null_mut();
        if let Err(e) = connect(filter, output, dst, i as u32) {
            (*dst).incoming[i] = link;
            return Err(e);
        }
        (*link).dst = filter;
        (*link).dstpad = (*filter).input_pads.add(input as usize);
        (*filter).incoming[input as usize] = link;
        Ok(())
    })
}

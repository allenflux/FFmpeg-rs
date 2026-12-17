// SPDX-License-Identifier: LGPL-2.1-or-later
//! AVFormatContext 公开前缀之后的扩展状态。只有本库分配的上下文、流和程序可用于这些接口。
use super::*;
use crate::{
    avutil::av_realloc_array,
    dict::{Dict, av_dict_copy, av_dict_free, av_dict_get, av_dict_set},
};
use std::ptr::null;
pub(super) mod device;
mod dv;
mod index;
mod programs;
mod spec;
mod tags;
pub(crate) use tags::stream_mime;
mod text;
mod transport;
pub(super) use index::StreamState;
pub(super) use index::load_index;
pub(super) use programs::Program;
pub(super) use tags::for_name as codec_tags;
#[repr(C)]
struct Class {
    name: *const c_char,
    item: Option<unsafe extern "C" fn(*const *const Class) -> *const c_char>,
    options: *const c_void,
    version: i32,
    log: i32,
    parent: i32,
    category: i32,
    methods: [*const c_void; 4],
    state: i32,
}
// SAFETY: 类对象只引用静态名称和不可变函数地址。
unsafe impl Sync for Class {}
unsafe extern "C" fn item(p: *const *const Class) -> *const c_char {
    // SAFETY: 类对象首字段为调用者持有的 AVClass 指针。
    unsafe {
        p.as_ref()
            .and_then(|&v| v.as_ref())
            .map_or(null(), |c| c.name)
    }
}
const fn class(name: &'static CStr, category: i32) -> Class {
    Class {
        name: name.as_ptr(),
        item: Some(item),
        options: null(),
        version: (61 << 16) | (22 << 8) | 100,
        log: 0,
        parent: 0,
        category,
        methods: [null(); 4],
        state: 0,
    }
}
static FORMAT: Class = Class {
    options: access::OPTIONS.as_ptr().cast(),
    ..class(c"AVFormatContext", 3)
};
static STREAM: Class = class(c"AVStream", 0);
static GROUP: Class = class(c"AVStreamGroup", 0);
#[unsafe(no_mangle)]
pub(super) extern "C" fn avformat_get_class() -> *const c_void {
    ptr::from_ref(&FORMAT).cast()
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn av_stream_get_class() -> *const c_void {
    ptr::from_ref(&STREAM).cast()
}
#[unsafe(no_mangle)]
extern "C" fn av_stream_group_get_class() -> *const c_void {
    ptr::from_ref(&GROUP).cast()
}

#[derive(Default)]
pub(super) struct Extras {
    pub(super) standalone: Vec<*mut AvStream>,
    pub(super) pictures: std::collections::VecDeque<Packet>,
}
impl Drop for Extras {
    fn drop(&mut self) {
        // SAFETY: 无封装器的独立流仅由本对象持有，队列中包各有其自己的引用。
        unsafe {
            for p in self.standalone.drain(..) {
                let mut s = Box::from_raw(p);
                decoder::avcodec_parameters_free(&mut s.codecpar);
                av_dict_free(ptr::addr_of_mut!(s.metadata).cast());
                av_packet_unref(&mut s.attached_pic);
            }
            for mut pic in self.pictures.drain(..) {
                av_packet_unref(&mut pic)
            }
        }
    }
}
impl Context {
    fn streams(&self) -> &[*mut AvStream] {
        if self.streams.is_null() || self.nb_streams == 0 {
            return &[];
        }
        // SAFETY: 所有流指针表在上下文内分配，长度与公开数量同步。
        unsafe { std::slice::from_raw_parts(self.streams, self.nb_streams as usize) }
    }
    fn programs(&self) -> &[*mut Program] {
        if self.programs.is_null() || self.nb_programs == 0 {
            return &[];
        }
        // SAFETY: 节目表与计数由 av_new_program 在同一上下文内维护。
        unsafe { std::slice::from_raw_parts(self.programs, self.nb_programs as usize) }
    }
}
pub(super) unsafe fn release(s: &mut Context) {
    // SAFETY: 上下文即将销毁，独占所有附属结构，先释放输入轨道的可选字典和图像引用。
    unsafe {
        if let Some(input) = s.input.as_mut() {
            for t in &mut input.tracks {
                av_dict_free(ptr::addr_of_mut!(t.stream.metadata).cast());
                av_packet_unref(&mut t.stream.attached_pic);
            }
        }
        programs::release(s);
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_queue_attached_pictures(p: *mut Context) -> i32 {
    // SAFETY: 复制包引用后再入队，原始附图仍归流持有。
    unsafe {
        let Some(c) = p.as_mut() else { return EINVAL };
        for idx in 0..c.nb_streams as usize {
            let s = &*(*c.streams.add(idx));
            if s.disposition & 1024 == 0 || s.discard >= 48 {
                continue;
            }
            if s.attached_pic.size <= 0 {
                return INVALID;
            }
            let q = &mut c.extra.pictures;
            if q.len() >= 256 || q.try_reserve(1).is_err() {
                return ENOMEM;
            }
            let mut pkt = Packet::blank();
            let ret = av_packet_ref(&mut pkt, &s.attached_pic);
            if ret < 0 {
                return ret;
            }
            q.push_back(pkt)
        }
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_flush(p: *mut Context) -> i32 {
    // SAFETY: 清空所有待读包并重置解析器，保留已定位的文件位置。
    unsafe {
        let Some(c) = p.as_mut() else { return EINVAL };
        if let Some(input) = c.input.as_mut() {
            input.clear_packets();
        }
        for mut pkt in c.extra.pictures.drain(..) {
            av_packet_unref(&mut pkt)
        }
        for &s in c.streams() {
            if let Some(state) = (*s).aux.as_mut() {
                state.flush()
            }
        }
    }
    0
}
pub(super) fn protocol_class(name: &CStr) -> *const c_void {
    static CLASSES: [Class; 5] = [
        class(c"file", 1),
        class(c"tcp", 1),
        class(c"http", 1),
        class(c"https", 1),
        class(c"udp", 1),
    ];
    // SAFETY: 所有协议类名称均为静态零终止字符串。
    CLASSES
        .iter()
        .find(|v| unsafe { CStr::from_ptr(v.name) } == name)
        .map_or(null(), |c| ptr::from_ref(c).cast())
}

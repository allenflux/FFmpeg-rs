// SPDX-License-Identifier: LGPL-2.1-or-later
//! IAMF 参数、音频元素和混音呈现。对象布局及选项表由 9.1.git 原头对照。
//! 子块随参数目录连续分配，层和混音成员则独立分配并由所在父对象统一释放。
use super::*;
use crate::dict::{Dict, av_dict_free};

#[repr(C)]
struct Array {
    initial: *const c_char,
    min: u32,
    max: u32,
    sep: c_char,
}
#[repr(C)]
union Value {
    num: i64,
    array: &'static Array,
}
#[repr(C)]
struct Opt {
    name: *const c_char,
    help: *const c_char,
    offset: i32,
    kind: i32,
    default: Value,
    min: f64,
    max: f64,
    flags: i32,
    unit: *const c_char,
}
// SAFETY: 选项与其指向的字符串或默认数组均为静态只读数据。
unsafe impl Sync for Opt {}
const EMPTY: Opt = Opt {
    name: ptr::null(),
    help: ptr::null(),
    offset: 0,
    kind: 0,
    default: Value { num: 0 },
    min: 0.,
    max: 0.,
    flags: 0,
    unit: ptr::null(),
};
include!("iamf_data.rs");

type Child = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
type Iterate = unsafe extern "C" fn(*mut *mut c_void) -> *const Class;
#[repr(C)]
struct Class {
    name: *const c_char,
    item: unsafe extern "C" fn(*const *const Class) -> *const c_char,
    opts: *const Opt,
    version: i32,
    log: i32,
    parent: i32,
    category: i32,
    callbacks: [*const c_void; 2],
    child: Option<Child>,
    iterate: Option<Iterate>,
    state: i32,
}
// SAFETY: 所有类表和函数地址均在编译时固定。
unsafe impl Sync for Class {}
unsafe extern "C" fn item(p: *const *const Class) -> *const c_char {
    // SAFETY: 传入对象首字段是有效的 AVClass 指针。
    unsafe {
        p.as_ref()
            .and_then(|x| x.as_ref())
            .map_or(ptr::null(), |c| c.name)
    }
}
const fn class(
    name: &'static CStr,
    opts: &'static [Opt],
    child: Option<Child>,
    iterate: Option<Iterate>,
) -> Class {
    Class {
        name: name.as_ptr(),
        item,
        opts: opts.as_ptr(),
        version: (61 << 16) | (22 << 8) | 100,
        log: 0,
        parent: 0,
        category: 0,
        callbacks: [ptr::null(); 2],
        child,
        iterate,
        state: 0,
    }
}
static PARAM: Class = class(c"AVIAMFParamDefinition", PARAM_OPTS, None, Some(param_iter));
static GAIN: Class = class(c"AVIAMFMixGain", GAIN_OPTS, None, None);
static DEMIX: Class = class(c"AVIAMFDemixingInfo", DEMIX_OPTS, None, None);
static RECON: Class = class(c"AVIAMFReconGain", RECON_OPTS, None, None);
static AUDIO: Class = class(c"AVIAMFAudioElement", AUDIO_OPTS, None, Some(audio_iter));
static LAYER: Class = class(c"AVIAMFLayer", LAYER_OPTS, None, None);
static PRESENT: Class = class(
    c"AVIAMFMixPresentation",
    PRESENT_OPTS,
    None,
    Some(present_iter),
);
static MIX: Class = class(c"AVIAMFSubmix", MIX_OPTS, Some(mix_child), Some(mix_iter));
static ELEMENT: Class = class(
    c"AVIAMFSubmixElement",
    ELEMENT_OPTS,
    Some(element_child),
    Some(element_iter),
);
static LAYOUT: Class = class(c"AVIAMFSubmixLayout", LAYOUT_OPTS, None, None);

macro_rules! classes{
    ($name:ident,$($class:ident),+)=>{
        unsafe extern "C" fn $name(p:*mut *mut c_void)->*const Class{
            // SAFETY: 迭代器借用调用者指针槽，只存下标，不解引用下标值。
            let Some(slot)=(unsafe{p.as_mut()})else{return ptr::null()};
            let i=slot.addr();
            let Some(&c)=[$(&$class),+].get(i)else{return ptr::null()};
            *slot=ptr::without_provenance_mut(i+1);
            c
        }
    };
}
classes!(param_iter, GAIN, DEMIX, RECON);
classes!(audio_iter, LAYER);
classes!(present_iter, MIX);
classes!(mix_iter, ELEMENT, LAYOUT, PARAM);
classes!(element_iter, PARAM);

#[repr(C)]
struct Param {
    class: *const Class,
    offset: usize,
    stride: usize,
    n: u32,
    kind: i32,
    id: u32,
    rate: u32,
    duration: u32,
    constant: u32,
}
#[repr(C)]
struct Layer {
    class: *const Class,
    layout: ChannelLayout,
    flags: u32,
    gain_flags: u32,
    gain: Ratio,
    mode: i32,
    matrix: *mut Ratio,
    count: u32,
}
#[repr(C)]
pub(in crate::avformat) struct Audio {
    class: *const Class,
    layers: *mut *mut Layer,
    n: u32,
    demix: *mut Param,
    recon: *mut Param,
    kind: i32,
    default_w: u32,
}
#[repr(C)]
struct Element {
    class: *const Class,
    id: u32,
    config: *mut Param,
    gain: Ratio,
    mode: i32,
    annotations: *mut Dict,
}
#[repr(C)]
struct Layout {
    class: *const Class,
    kind: i32,
    sound: ChannelLayout,
    levels: [Ratio; 5],
}
#[repr(C)]
struct Mix {
    class: *const Class,
    elements: *mut *mut Element,
    n: u32,
    layouts: *mut *mut Layout,
    n_layouts: u32,
    output: *mut Param,
    gain: Ratio,
}
#[repr(C)]
pub(in crate::avformat) struct Presentation {
    class: *const Class,
    mixes: *mut *mut Mix,
    n: u32,
    annotations: *mut Dict,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<Param>() == 48 && size_of::<Layer>() == 72 && size_of::<Audio>() == 48);
    assert!(
        size_of::<Mix>() == 56
            && size_of::<Element>() == 48
            && size_of::<Layout>() == 80
            && size_of::<Presentation>() == 32
    );
    assert!(size_of::<Opt>() == 64 && size_of::<Class>() == 80);
};
unsafe extern "C" fn mix_child(p: *mut c_void, prev: *mut c_void) -> *mut c_void {
    if !prev.is_null() {
        return null_mut();
    }
    // SAFETY: 方法仅注册在混音对象上，返回其持有的配置。
    unsafe { p.cast::<Mix>().as_ref() }.map_or(null_mut(), |m| m.output.cast())
}
unsafe extern "C" fn element_child(p: *mut c_void, prev: *mut c_void) -> *mut c_void {
    if !prev.is_null() {
        return null_mut();
    }
    // SAFETY: 方法仅注册在混音元素上，返回其持有的配置。
    unsafe { p.cast::<Element>().as_ref() }.map_or(null_mut(), |m| m.config.cast())
}
#[unsafe(no_mangle)]
extern "C" fn av_iamf_audio_element_get_class() -> *const Class {
    &AUDIO
}
#[unsafe(no_mangle)]
extern "C" fn av_iamf_mix_presentation_get_class() -> *const Class {
    &PRESENT
}
#[unsafe(no_mangle)]
extern "C" fn av_iamf_param_definition_get_class() -> *const Class {
    &PARAM
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_iamf_param_definition_alloc(
    kind: i32,
    n: u32,
    len: *mut usize,
) -> *mut Param {
    let (class, stride) = match kind {
        0 => (&GAIN, 48),
        1 => (&DEMIX, 16),
        2 => (&RECON, 88),
        _ => return null_mut(),
    };
    let offset = size_of::<Param>();
    let Some(size) = (n as usize)
        .checked_mul(stride)
        .and_then(|v| v.checked_add(offset))
    else {
        return null_mut();
    };
    if size > crate::limits::memory_bytes() / 8 {
        return null_mut();
    }
    let ptr = av_mallocz(size).cast::<Param>();
    if ptr.is_null() {
        return ptr;
    }
    // SAFETY: 容量含头和 n 个完整子块，步长为对应类型的对齐后大小。
    unsafe {
        (*ptr).class = &PARAM;
        (*ptr).offset = offset;
        (*ptr).stride = stride;
        (*ptr).n = n;
        (*ptr).kind = kind;
        for i in 0..n as usize {
            ptr.cast::<u8>()
                .add(offset + i * stride)
                .cast::<*const Class>()
                .write(class);
        }
        if !len.is_null() {
            len.write(size);
        }
    }
    ptr
}
#[unsafe(no_mangle)]
pub(in crate::avformat) extern "C" fn av_iamf_audio_element_alloc() -> *mut Audio {
    let p = av_mallocz(size_of::<Audio>()).cast::<Audio>();
    // SAFETY: 音频元素所有其他默认字段均为零。
    if let Some(a) = unsafe { p.as_mut() } {
        a.class = &AUDIO;
    }
    p
}
#[unsafe(no_mangle)]
pub(in crate::avformat) extern "C" fn av_iamf_mix_presentation_alloc() -> *mut Presentation {
    let p = av_mallocz(size_of::<Presentation>()).cast::<Presentation>();
    // SAFETY: 混音对象所有其他默认字段均为零。
    if let Some(a) = unsafe { p.as_mut() } {
        a.class = &PRESENT;
    }
    p
}
unsafe fn append<T>(slot: &mut *mut *mut T, n: &mut u32) -> *mut T {
    if *n >= 65535 {
        return null_mut();
    }
    let element = av_mallocz(size_of::<T>()).cast::<T>();
    if element.is_null() {
        return null_mut();
    }
    // SAFETY: slot 独占已有指针数组，扩容失败时不更新旧指针和计数。
    unsafe {
        let p =
            crate::avutil::av_realloc_array((*slot).cast(), *n as usize + 1, size_of::<*mut T>())
                .cast::<*mut T>();
        if p.is_null() {
            av_free(element.cast());
            return null_mut();
        }
        p.add(*n as usize).write(element);
        *slot = p;
        *n += 1;
    }
    element
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_iamf_audio_element_add_layer(p: *mut Audio) -> *mut Layer {
    // SAFETY: 父对象由本库分配，层的全零初始值有效。
    unsafe {
        let Some(a) = p.as_mut() else {
            return null_mut();
        };
        let ptr = append(&mut a.layers, &mut a.n);
        if let Some(l) = ptr.as_mut() {
            l.class = &LAYER;
            l.gain = ZERO;
        }
        ptr
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_iamf_mix_presentation_add_submix(p: *mut Presentation) -> *mut Mix {
    // SAFETY: 新成员在添加时归呈现对象所有。
    unsafe {
        let Some(a) = p.as_mut() else {
            return null_mut();
        };
        let ptr = append(&mut a.mixes, &mut a.n);
        if let Some(l) = ptr.as_mut() {
            l.class = &MIX;
            l.gain = ZERO;
        }
        ptr
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_iamf_submix_add_element(p: *mut Mix) -> *mut Element {
    // SAFETY: 子混音独占元素数组，成功后新元素归父对象所有。
    unsafe {
        let Some(a) = p.as_mut() else {
            return null_mut();
        };
        let ptr = append(&mut a.elements, &mut a.n);
        if let Some(l) = ptr.as_mut() {
            l.class = &ELEMENT;
            l.gain = ZERO;
        }
        ptr
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_iamf_submix_add_layout(p: *mut Mix) -> *mut Layout {
    // SAFETY: 新布局采用默认扬声器类型，响度字段是分母为一的有理数。
    unsafe {
        let Some(a) = p.as_mut() else {
            return null_mut();
        };
        let ptr = append(&mut a.layouts, &mut a.n_layouts);
        if let Some(l) = ptr.as_mut() {
            l.class = &LAYOUT;
            l.kind = 2;
            l.levels = [ZERO; 5];
        }
        ptr
    }
}
unsafe fn destroy<T>(p: *mut *mut T, n: u32, mut inner: impl FnMut(&mut T)) {
    if p.is_null() {
        return;
    }
    // SAFETY: 父对象移交数组及每个成员的唯一所有权，先释放嵌套字段再回收对象。
    unsafe {
        for i in 0..n as usize {
            let item = *p.add(i);
            if let Some(child) = item.as_mut() {
                inner(child);
                av_free(item.cast());
            }
        }
        av_free(p.cast());
    }
}
#[unsafe(no_mangle)]
pub(in crate::avformat) unsafe extern "C" fn av_iamf_audio_element_free(slot: *mut *mut Audio) {
    if slot.is_null() {
        return;
    }
    // SAFETY: 指针槽在释放前清空，配置、布局、矩阵由父对象独占。
    unsafe {
        let p = slot.replace(null_mut());
        let Some(a) = p.as_mut() else {
            return;
        };
        destroy(a.layers, a.n, |l| {
            crate::convert::layout::av_channel_layout_uninit(&mut l.layout);
            av_free(l.matrix.cast());
        });
        av_free(a.demix.cast());
        av_free(a.recon.cast());
        av_free(p.cast());
    }
}
#[unsafe(no_mangle)]
pub(in crate::avformat) unsafe extern "C" fn av_iamf_mix_presentation_free(
    slot: *mut *mut Presentation,
) {
    if slot.is_null() {
        return;
    }
    // SAFETY: 所有层级均由添加函数建立，嵌套的字典与配置不在不同成员之间共享。
    unsafe {
        let p = slot.replace(null_mut());
        let Some(a) = p.as_mut() else {
            return;
        };
        destroy(a.mixes, a.n, |m| {
            destroy(m.elements, m.n, |e| {
                av_dict_free(&mut e.annotations);
                av_free(e.config.cast());
            });
            destroy(m.layouts, m.n_layouts, |l| {
                crate::convert::layout::av_channel_layout_uninit(&mut l.sound)
            });
            av_free(m.output.cast());
        });
        av_dict_free(&mut a.annotations);
        av_free(p.cast());
    }
}

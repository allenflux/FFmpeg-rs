// SPDX-License-Identifier: LGPL-2.1-or-later
//! AVFrameSideData 数组的所有权归帧或调用方所有，条目各自持有独立的缓冲引用和字典。
use super::*;
use crate::dict::{Dict, av_dict_copy, av_dict_free};

#[repr(C)]
pub(super) struct Entry {
    pub(super) kind: i32,
    pub(super) data: *mut u8,
    pub(super) size: usize,
    pub(super) metadata: *mut Dict,
    pub(super) buf: *mut BufferRef,
}
type Array = *mut *mut c_void;
const UNIQUE: u32 = 1;
const REPLACE: u32 = 2;
const NEW_REF: u32 = 4;
const LIMIT: i32 = 1024;

#[repr(C)]
struct Descriptor {
    name: *const c_char,
    props: u32,
}
// SAFETY: 类型描述符和所有名称都为静态只读数据。
unsafe impl Sync for Descriptor {}
const fn desc(name: &'static CStr, props: u32) -> Descriptor {
    Descriptor {
        name: name.as_ptr(),
        props,
    }
}
// 枚举序号取自 9.1 的 AVFrameSideDataType。属性从低位起分别表示全局、多实例、尺寸、颜色和声道依赖。
static TYPES: [Descriptor; 39] = [
    desc(c"AVPanScan", 4),
    desc(c"ATSC A53 Part 4 Closed Captions", 0),
    desc(c"Stereo 3D", 1),
    desc(c"AVMatrixEncoding", 16),
    desc(c"Metadata relevant to a downmix procedure", 16),
    desc(c"AVReplayGain", 1),
    desc(c"3x3 displaymatrix", 1),
    desc(c"Active format description", 0),
    desc(c"Motion vectors", 4),
    desc(c"Skip samples", 0),
    desc(c"Audio service type", 1),
    desc(c"Mastering display metadata", 9),
    desc(c"GOP timecode", 0),
    desc(c"Spherical Mapping", 5),
    desc(c"Content light level metadata", 9),
    desc(c"ICC profile", 9),
    desc(c"SMPTE 12-1 timecode", 0),
    desc(c"HDR Dynamic Metadata SMPTE2094-40 (HDR10+)", 8),
    desc(c"Regions Of Interest", 4),
    desc(c"Video encoding parameters", 0),
    desc(c"H.26[45] User Data Unregistered SEI message", 2),
    desc(c"Film grain parameters", 0),
    desc(c"Bounding boxes for object detection and classification", 4),
    desc(c"Dolby Vision RPU Data", 8),
    desc(c"Dolby Vision Metadata", 8),
    desc(c"HDR Dynamic Metadata CUVA 005.1 2021 (Vivid)", 8),
    desc(c"Ambient viewing environment", 1),
    desc(c"Encoding video hint", 4),
    desc(c"LCEVC NAL data", 4),
    desc(c"View ID", 0),
    desc(c"3D Reference Displays Information", 1),
    desc(c"EXIF metadata", 1),
    desc(c"HDR Dynamic Metadata SMPTE2094-50", 8),
    desc(c"IAMF Mix Gain Parameter Data", 0),
    desc(c"IAMF Demixing Info Parameter Data", 16),
    desc(c"IAMF Recon Gain Info Parameter Data", 0),
    desc(c"RAW camera color parameters", 9),
    desc(c"Downmix Matrix", 16),
    desc(c"Gain map parameters", 9),
];
#[unsafe(no_mangle)]
extern "C" fn av_frame_side_data_desc(kind: i32) -> *const Descriptor {
    TYPES.get(kind as usize).map_or(ptr::null(), ptr::from_ref)
}
#[unsafe(no_mangle)]
extern "C" fn av_frame_side_data_name(kind: i32) -> *const c_char {
    TYPES.get(kind as usize).map_or(ptr::null(), |t| t.name)
}

unsafe fn release(p: *mut Entry) {
    // SAFETY: 释放时独占条目，条目持有的引用与其他条目的引用独立。
    unsafe {
        if let Some(e) = p.as_mut() {
            av_dict_free(&mut e.metadata);
            av_buffer_unref(&mut e.buf);
            av_free(p.cast());
        }
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn av_frame_side_data_free(slot: *mut Array, n: *mut i32) {
    if slot.is_null() || n.is_null() {
        return;
    }
    // SAFETY: 先断开数组与持有者的关系，再释放每个条目和数组本身。
    unsafe {
        let data = slot.replace(null_mut());
        let count = n.replace(0);
        if !data.is_null() {
            for i in 0..count {
                release((*data.add(i as usize)).cast())
            }
            av_free(data.cast());
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_frame_side_data_get_c(data: Array, n: i32, kind: i32) -> *mut Entry {
    if data.is_null() {
        return null_mut();
    }
    // SAFETY: 外部数组包含 n 个有效条目，返回的条目仅在数组未改变时可借用。
    unsafe {
        for i in 0..n {
            let p = (*data.add(i as usize)).cast::<Entry>();
            if !p.is_null() && (*p).kind == kind {
                return p;
            }
        }
    }
    null_mut()
}

unsafe fn remove_where(slot: *mut Array, n: *mut i32, filter: impl Fn(i32) -> bool) {
    // SAFETY: 逆序遍历并用尾项补位，丢弃的指针只释放一次，不移动仍然有效的条目。
    unsafe {
        if slot.is_null() || n.is_null() || (*slot).is_null() {
            return;
        }
        for i in (0..*n).rev() {
            let cell = (*slot).add(i as usize);
            let p = (*cell).cast::<Entry>();
            if filter((*p).kind) {
                *n -= 1;
                *cell = *(*slot).add(*n as usize);
                release(p);
            }
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_frame_side_data_remove(slot: *mut Array, n: *mut i32, kind: i32) {
    // SAFETY: 调用方独占帧附加数据数组及计数。
    unsafe { remove_where(slot, n, |id| id == kind) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_frame_side_data_remove_by_props(slot: *mut Array, n: *mut i32, props: u32) {
    // SAFETY: 只移除满足属性掩码的条目。
    unsafe {
        remove_where(slot, n, |id| {
            TYPES.get(id as usize).is_some_and(|t| t.props & props != 0)
        })
    }
}

unsafe fn insert(
    slot: *mut Array,
    n: *mut i32,
    value: Entry,
    flags: Option<u32>,
) -> Result<*mut Entry, i32> {
    // SAFETY: 成功才接管 value 所含的缓冲和字典。扩容失败时原数组仍有效。
    unsafe {
        if slot.is_null() || n.is_null() || *n < 0 || (*n != 0 && (*slot).is_null()) {
            return Err(EINVAL);
        }
        if let Some(flags) = flags {
            if flags & UNIQUE != 0 {
                av_frame_side_data_remove(slot, n, value.kind);
            }
            if !TYPES
                .get(value.kind as usize)
                .is_some_and(|t| t.props & 2 != 0)
            {
                let item = av_frame_side_data_get_c(*slot, *n, value.kind);
                if !item.is_null() {
                    if flags & REPLACE == 0 {
                        return Err(-17);
                    }
                    av_dict_free(&mut (*item).metadata);
                    av_buffer_unref(&mut (*item).buf);
                    item.write(value);
                    return Ok(item);
                }
            }
        }
        if *n >= LIMIT {
            return Err(ENOMEM);
        }
        let p = av_mallocz(size_of::<Entry>()).cast::<Entry>();
        if p.is_null() {
            return Err(ENOMEM);
        }
        let next = crate::avutil::av_realloc_array(
            (*slot).cast(),
            *n as usize + 1,
            size_of::<*mut c_void>(),
        )
        .cast::<*mut c_void>();
        if next.is_null() {
            av_free(p.cast());
            return Err(ENOMEM);
        }
        p.write(value);
        *slot = next;
        *next.add(*n as usize) = p.cast();
        *n += 1;
        Ok(p)
    }
}

unsafe fn attach(
    slot: *mut Array,
    n: *mut i32,
    kind: i32,
    buf: *mut BufferRef,
    flags: Option<u32>,
) -> *mut Entry {
    // SAFETY: 输入缓冲在整个调用期间有效，成功时将这一份引用交给数组。
    unsafe {
        if buf.is_null() {
            return null_mut();
        }
        let value = Entry {
            kind,
            data: (*buf).data,
            size: (*buf).size,
            metadata: null_mut(),
            buf,
        };
        insert(slot, n, value, flags).unwrap_or(null_mut())
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_frame_side_data_add(
    slot: *mut Array,
    n: *mut i32,
    kind: i32,
    buf: *mut *mut BufferRef,
    flags: u32,
) -> *mut Entry {
    // SAFETY: 按 NEW_REF 决定仅新增引用或在成功后将调用方的引用置空。
    unsafe {
        if buf.is_null() {
            return null_mut();
        }
        let keep = flags & NEW_REF != 0;
        let mut b = if keep { av_buffer_ref(*buf) } else { *buf };
        let p = attach(slot, n, kind, b, Some(flags));
        if keep && p.is_null() {
            av_buffer_unref(&mut b)
        } else if !keep && !p.is_null() {
            *buf = null_mut()
        }
        p
    }
}
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn av_frame_side_data_new(
    slot: *mut Array,
    n: *mut i32,
    kind: i32,
    size: usize,
    flags: u32,
) -> *mut Entry {
    let mut buf = av_buffer_alloc(size);
    // SAFETY: 临时引用未被接管时由本函数释放。
    unsafe {
        let p = attach(slot, n, kind, buf, Some(flags));
        if p.is_null() {
            av_buffer_unref(&mut buf)
        }
        p
    }
}

unsafe fn duplicate(
    slot: *mut Array,
    n: *mut i32,
    src: *const Entry,
    deep: bool,
    flags: Option<u32>,
) -> Result<(), i32> {
    // SAFETY: 先独立持有元数据与缓冲，之后才能替换同一数组中可能与来源相同的条目。
    unsafe {
        let Some(s) = src.as_ref() else {
            return Err(EINVAL);
        };
        if deep && device_buffer(s.buf) {
            return Err(ENOSYS);
        }
        if s.size > 0
            && (s.data.is_null()
                || s.buf
                    .as_ref()
                    .is_some_and(|b| !b.covers(s.data.addr(), s.size))
                || (deep && crate::gpu::is_surface(s.data)))
        {
            return Err(EINVAL);
        }
        let mut buf = if deep {
            av_buffer_alloc(s.size)
        } else {
            av_buffer_ref(s.buf)
        };
        if buf.is_null() {
            return Err(ENOMEM);
        }
        let data = if deep {
            if s.size > 0 {
                ptr::copy_nonoverlapping(s.data, (*buf).data, s.size)
            }
            (*buf).data
        } else {
            s.data
        };
        let mut meta = null_mut();
        let status = av_dict_copy(&mut meta, s.metadata, 0);
        let result = if status < 0 {
            Err(status)
        } else {
            insert(
                slot,
                n,
                Entry {
                    kind: s.kind,
                    data,
                    size: s.size,
                    metadata: meta,
                    buf,
                },
                flags,
            )
            .map(|_| ())
        };
        if result.is_err() {
            av_dict_free(&mut meta);
            av_buffer_unref(&mut buf);
        }
        result
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_frame_side_data_clone(
    slot: *mut Array,
    n: *mut i32,
    src: *const Entry,
    flags: u32,
) -> i32 {
    // SAFETY: 有效源条目只增加对缓冲的引用，元数据保持独立。
    unsafe {
        duplicate(slot, n, src, false, Some(flags))
            .err()
            .unwrap_or(0)
    }
}

pub(super) unsafe fn copy(dst: &mut AvFrame, src: &AvFrame, deep: bool) -> Result<(), i32> {
    if !(0..=LIMIT).contains(&src.nb_side_data) || src.nb_side_data > 0 && src.side_data.is_null() {
        return Err(EINVAL);
    }
    let before = dst.nb_side_data;
    // SAFETY: 目标和来源互不重叠，复制失败只撤销新增的那些条目。
    unsafe {
        for i in 0..src.nb_side_data {
            let item = (*src.side_data.add(i as usize)).cast::<Entry>();
            // PANSCAN 使用原始画面坐标，跨尺寸复制属性时必须丢弃。
            if (src.width != dst.width || src.height != dst.height)
                && item.as_ref().is_some_and(|s| s.kind == 0)
            {
                continue;
            }
            if let Err(code) =
                duplicate(&mut dst.side_data, &mut dst.nb_side_data, item, deep, None)
            {
                while dst.nb_side_data > before {
                    dst.nb_side_data -= 1;
                    release((*dst.side_data.add(dst.nb_side_data as usize)).cast());
                }
                return Err(code);
            }
        }
    }
    Ok(())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_frame_new_side_data_from_buf(
    frame: *mut AvFrame,
    kind: i32,
    buf: *mut BufferRef,
) -> *mut Entry {
    // SAFETY: 帧独占，成功时吸收调用方提供的缓冲引用。旧版帧接口允许同类型多个条目。
    unsafe {
        let Some(f) = frame.as_mut() else {
            return null_mut();
        };
        attach(&mut f.side_data, &mut f.nb_side_data, kind, buf, None)
    }
}
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn av_frame_new_side_data(
    frame: *mut AvFrame,
    kind: i32,
    size: usize,
) -> *mut Entry {
    let mut buf = av_buffer_alloc(size);
    // SAFETY: 新分配缓冲的引用在失败时由本函数释放。
    unsafe {
        let p = av_frame_new_side_data_from_buf(frame, kind, buf);
        if p.is_null() {
            av_buffer_unref(&mut buf)
        }
        p
    }
}
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn av_frame_get_side_data(
    frame: *const AvFrame,
    kind: i32,
) -> *mut Entry {
    // SAFETY: 返回值借自调用方持有的原始帧。
    unsafe {
        let Some(f) = frame.as_ref() else {
            return null_mut();
        };
        av_frame_side_data_get_c(f.side_data, f.nb_side_data, kind)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_frame_remove_side_data(frame: *mut AvFrame, kind: i32) {
    // SAFETY: 非空帧独占所有条目和数组。
    unsafe {
        if let Some(f) = frame.as_mut() {
            av_frame_side_data_remove(&mut f.side_data, &mut f.nb_side_data, kind)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frames_share_buffers_but_property_copy_is_independent() {
        crate::avutil::isolated(|| {
            // SAFETY: 测试帧及条目由本库独立分配，按所有权释放。
            unsafe {
                let mut f = av_frame_alloc();
                (*f).width = 17;
                (*f).height = 19;
                (*f).format = 0;
                assert_eq!(av_frame_get_buffer(f, 0), 0);
                let side = av_frame_new_side_data(f, 20, 16);
                assert!(!side.is_null());
                *(*side).data = 99;
                let mut copy = av_frame_alloc();
                assert_eq!(av_frame_copy_props(copy, f), 0);
                let cloned = av_frame_get_side_data(copy, 20);
                assert!(!cloned.is_null());
                assert_ne!((*cloned).data, (*side).data);
                assert_eq!(*(*cloned).data, 99);
                let mut other = av_frame_alloc();
                assert_eq!(av_frame_ref(other, f), 0);
                av_frame_free(&mut f);
                assert_eq!(*(*av_frame_get_side_data(other, 20)).data, 99);
                av_frame_remove_side_data(other, 20);
                assert_eq!((*other).nb_side_data, 0);
                av_frame_free(&mut other);
                av_frame_free(&mut copy);
            }
        });
    }
}

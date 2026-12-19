// SPDX-License-Identifier: LGPL-2.1-or-later
//! 包和缓冲区的写时复制。先取得新分配，再释放旧引用，避免失败时丢失原数据。
use super::*;

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn av_buffer_replace(
    slot: *mut *mut BufferRef,
    src: *const BufferRef,
) -> i32 {
    if slot.is_null() {
        return EINVAL;
    }
    // SAFETY: 目标独占，源即使与目标共享数据，也会在释放旧引用前增加计数。
    unsafe {
        if ptr::eq(*slot, src) {
            return 0;
        }
        if let (Some(dst), Some(src)) = ((*slot).as_mut(), src.as_ref())
            && dst.buffer == src.buffer
        {
            dst.data = src.data;
            dst.size = src.size;
            return 0;
        }
        let next = av_buffer_ref(src);
        if !src.is_null() && next.is_null() {
            return ENOMEM;
        }
        av_buffer_unref(slot);
        slot.write(next);
    }
    0
}

// 保持原 AVBufferRef 地址。先交换内容，再释放旧数据，以便释放回调看到已更新的引用。
unsafe fn copy_buffer(slot: *mut *mut BufferRef, size: usize, force: bool) -> i32 {
    if slot.is_null() {
        return EINVAL;
    }
    // SAFETY: 旧引用有效，新缓冲与旧缓冲独立且最多复制两者较小的长度。
    unsafe {
        if device_buffer(*slot) {
            return ENOSYS;
        }
        if let Some(old) = (*slot).as_ref() {
            if !old.covers(old.data.addr(), old.size) {
                return EINVAL;
            }
            if !force && old.size == size {
                return 0;
            }
        }
        let mut next = av_buffer_allocz(size);
        if next.is_null() {
            return ENOMEM;
        }
        if let Some(old) = (*slot).as_ref() {
            let n = old.size.min(size);
            if n != 0 {
                ptr::copy_nonoverlapping(old.data, (*next).data, n);
            }
        }
        if (*slot).is_null() {
            slot.write(next);
        } else {
            ptr::swap(*slot, next);
            av_buffer_unref(&mut next);
        }
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffer_realloc(slot: *mut *mut BufferRef, size: usize) -> i32 {
    // SAFETY: 调用方独占引用槽，等长操作不改变引用关系。
    unsafe { copy_buffer(slot, size, false) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffer_make_writable(slot: *mut *mut BufferRef) -> i32 {
    // SAFETY: 调用方独占引用槽；只读或共享数据需要复制。
    unsafe {
        if slot.is_null() || (*slot).is_null() {
            return EINVAL;
        }
        if device_buffer(*slot) {
            return ENOSYS;
        }
        if av_buffer_is_writable(*slot) != 0 {
            return 0;
        }
        copy_buffer(slot, (**slot).size, true)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_from_data(pkt: *mut Packet, data: *mut u8, size: i32) -> i32 {
    if pkt.is_null() || data.is_null() || !(0..i32::MAX - PADDING as i32).contains(&size) {
        return EINVAL;
    }
    // SAFETY: 源数据由本库分配且末尾另有规定的零填充；仅在成功时接管。
    unsafe {
        let buf = av_buffer_create(data, size as usize + PADDING, None, null_mut(), 0);
        if buf.is_null() {
            return ENOMEM;
        }
        // 只接管数据区，保留上层已经写好的时间戳、流号、附加信息及 opaque_ref。
        (*pkt).buf = buf;
        (*pkt).data = data;
        (*pkt).size = size;
    }
    0
}

unsafe fn resize(p: &mut Packet, size: i32) -> i32 {
    // SAFETY: 包在调用期间独占有效的缓冲引用，显存不可通过通用包接口复制。
    if unsafe { device_buffer(p.buf) } || crate::gpu::is_surface(p.data) {
        return ENOSYS;
    }
    if !(0..i32::MAX - PADDING as i32).contains(&size)
        || p.size < 0
        || (p.size > 0 && p.data.is_null())
    {
        return EINVAL;
    }
    if p.size > 0
        // SAFETY: 非空引用在复制前一直由当前包持有。
        && unsafe {
            p.buf
                .as_ref()
                .is_some_and(|b| !b.covers(p.data.addr(), p.size as usize))
        }
    {
        return EINVAL;
    }
    let next = av_buffer_allocz(size as usize + PADDING);
    if next.is_null() {
        return ENOMEM;
    }
    // SAFETY: 上方确保了可读数据的长度有效，重分配后强制保留解码填充。
    unsafe {
        if p.size != 0 {
            ptr::copy_nonoverlapping(p.data, (*next).data, p.size.min(size) as usize);
        }
        av_buffer_unref(&mut p.buf);
        p.buf = next;
        p.data = (*next).data;
        p.size = size;
    }
    0
}

#[unsafe(no_mangle)]
pub(in crate::avformat) unsafe extern "C" fn av_grow_packet(pkt: *mut Packet, amount: i32) -> i32 {
    // SAFETY: 调用者独占包，已有数据在复制期间可读。
    unsafe {
        let Some(p) = pkt.as_mut() else { return EINVAL };
        if !(0..=i32::MAX - PADDING as i32).contains(&p.size) {
            return EINVAL;
        }
        if amount < 0 || amount > i32::MAX - PADDING as i32 - p.size {
            return ENOMEM;
        }
        let len = p.size + amount;
        let Some(buffer) = p.buf.as_ref() else {
            return resize(p, len);
        };
        if device_buffer(p.buf) {
            return ENOSYS;
        }
        let base = if p.data.is_null() && p.size == 0 {
            buffer.data
        } else {
            p.data
        };
        if !buffer.covers(base.addr(), p.size as usize) {
            return EINVAL;
        }
        let offset = base.addr() - buffer.data.addr();
        let needed = len as usize + PADDING;
        if offset > i32::MAX as usize - needed {
            return ENOMEM;
        }
        let shared = av_buffer_is_writable(p.buf) == 0;
        if shared || needed + offset > buffer.size {
            // 按原版预留 1/16 空间，减少反复小幅扩容。包可能来自已跳过头部的切片。
            let mut capacity = needed + offset;
            if capacity < i32::MAX as usize - needed / 16 {
                capacity += needed / 16;
            }
            let code = copy_buffer(&mut p.buf, capacity, shared);
            if code < 0 {
                return code;
            }
        }
        p.data = (*p.buf).data.add(offset);
        p.size = len;
        ptr::write_bytes(p.data.add(len as usize), 0, PADDING);
        0
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_shrink_packet(pkt: *mut Packet, size: i32) {
    // SAFETY: 调用者保证包具有解码填充及写权限。共享引用优先独立复制以保护其他读者。
    unsafe {
        let Some(p) = pkt.as_mut() else { return };
        if size < 0
            || size >= p.size
            || p.data.is_null()
            || device_buffer(p.buf)
            || crate::gpu::is_surface(p.data)
        {
            return;
        }
        if let Some(b) = p.buf.as_ref()
            && (av_buffer_is_writable(p.buf) == 0
                || !b.covers(p.data.addr(), size as usize + PADDING))
        {
            resize(p, size);
            return;
        }
        p.size = size;
        ptr::write_bytes(p.data.add(size as usize), 0, PADDING);
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn av_packet_make_refcounted(pkt: *mut Packet) -> i32 {
    // SAFETY: 调用者独占包，未引用的数据由调用者提供并在复制期间有效。
    unsafe {
        let Some(p) = pkt.as_mut() else { return EINVAL };
        if !p.buf.is_null() {
            return 0;
        }
        resize(p, p.size)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_make_writable(pkt: *mut Packet) -> i32 {
    // SAFETY: 只有引用计数为一且非只读的缓冲允许原地写入。
    unsafe {
        let Some(p) = pkt.as_mut() else { return EINVAL };
        if device_buffer(p.buf) {
            return ENOSYS;
        }
        if av_buffer_is_writable(p.buf) != 0 {
            return 0;
        }
        resize(p, p.size)
    }
}

#[unsafe(no_mangle)]
pub(in crate::avformat) unsafe extern "C" fn av_packet_copy_props(
    dst: *mut Packet,
    src: *const Packet,
) -> i32 {
    if ptr::eq(dst, src) {
        return EINVAL;
    }
    // SAFETY: 两个包互相独立，目标原持有的数据和缓冲引用不变。
    unsafe {
        let (Some(d), Some(s)) = (dst.as_mut(), src.as_ref()) else {
            return EINVAL;
        };
        let (mut side, mut count) = match copy_side(s.side_data, s.side_data_elems) {
            Ok(pair) => pair,
            Err(code) => return code,
        };
        let status = av_buffer_replace(&mut d.opaque_ref, s.opaque_ref);
        if status < 0 {
            av_packet_side_data_free(&mut side, &mut count);
            return status;
        }
        av_packet_free_side_data(d);
        d.side_data = side;
        d.side_data_elems = count;
        d.pts = s.pts;
        d.dts = s.dts;
        d.duration = s.duration;
        d.time_base = s.time_base;
        d.flags = s.flags;
        d.pos = s.pos;
        d.opaque = s.opaque;
        d.stream_index = s.stream_index;
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_rescale_ts(pkt: *mut Packet, src: Ratio, dst: Ratio) {
    // SAFETY: 只写调用者持有的包，不改动可能共享的数据区。
    let Some(p) = (unsafe { pkt.as_mut() }) else {
        return;
    };
    if src.num <= 0 || src.den <= 0 || dst.num <= 0 || dst.den <= 0 {
        return;
    }
    let scale = |ts| {
        crate::av_rescale(
            ts,
            i64::from(src.num) * i64::from(dst.den),
            i64::from(src.den) * i64::from(dst.num),
        )
    };
    if p.pts != NOPTS {
        p.pts = scale(p.pts);
    }
    if p.dts != NOPTS {
        p.dts = scale(p.dts);
    }
    if p.duration > 0 {
        p.duration = scale(p.duration);
    }
}

#[repr(C)]
pub(super) struct Side {
    pub(super) data: *mut u8,
    pub(super) size: usize,
    pub(super) kind: i32,
}

// 单个包最多容纳 AV_PKT_DATA_NB 项。独立的流侧数组未受此枚举值约束。
const PACKET_SIDE_MAX: i32 = 44;
const SIDE_ARRAY_MAX: i32 = 4096;

#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_side_data_get(
    items: *const Side,
    count: i32,
    kind: i32,
) -> *const Side {
    if items.is_null() || !(0..=SIDE_ARRAY_MAX).contains(&count) {
        return ptr::null();
    }
    // SAFETY: 只遍历输入数组的有效条目，返回对原条目的借用。
    unsafe {
        for i in 0..count {
            let entry = items.add(i as usize);
            if (*entry).kind == kind {
                return entry;
            }
        }
    }
    ptr::null()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_side_data_add(
    slot: *mut *mut c_void,
    count: *mut i32,
    kind: i32,
    data: *mut u8,
    size: usize,
    flags: i32,
) -> *mut Side {
    if slot.is_null() || count.is_null() || (size > 0 && data.is_null()) || flags != 0 {
        return null_mut();
    }
    // SAFETY: 原数组由本库分配，扩容失败不接管 data，同种类型已有项原地替换。
    unsafe {
        if !(0..=SIDE_ARRAY_MAX).contains(&*count) || (*count > 0 && (*slot).is_null()) {
            return null_mut();
        }
        let mut entry = av_packet_side_data_get((*slot).cast(), *count, kind).cast_mut();
        if entry.is_null() {
            if *count == SIDE_ARRAY_MAX {
                return null_mut();
            }
            let next =
                crate::avutil::av_realloc_array(*slot, *count as usize + 1, size_of::<Side>());
            if next.is_null() {
                return null_mut();
            }
            *slot = next;
            entry = next.cast::<Side>().add(*count as usize);
            *count += 1;
        } else if (*entry).data != data {
            av_free((*entry).data.cast());
        }
        entry.write(Side { data, size, kind });
        entry
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn av_packet_side_data_new(
    slot: *mut *mut c_void,
    count: *mut i32,
    kind: i32,
    size: usize,
    flags: i32,
) -> *mut Side {
    let Some(n) = size.checked_add(PADDING) else {
        return null_mut();
    };
    let data = av_mallocz(n).cast::<u8>();
    if data.is_null() {
        return null_mut();
    }
    // SAFETY: 新内存带零填充，若未加入目标数组，释放责任仍在本函数。
    unsafe {
        let entry = av_packet_side_data_add(slot, count, kind, data, size, flags);
        if entry.is_null() {
            av_free(data.cast());
        }
        entry
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn av_packet_side_data_remove(
    items: *mut Side,
    count: *mut i32,
    kind: i32,
) {
    if count.is_null() {
        return;
    }
    // SAFETY: 数组可写，找到条目后把末项移入空位，缩小计数避免重复释放。
    unsafe {
        let entry = av_packet_side_data_get(items, *count, kind).cast_mut();
        if !entry.is_null() {
            av_free((*entry).data.cast());
            *count -= 1;
            ptr::copy(items.add(*count as usize), entry, 1);
        }
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn av_packet_side_data_free(slot: *mut *mut c_void, count: *mut i32) {
    if slot.is_null() || count.is_null() {
        return;
    }
    // SAFETY: 每个条目及数组由本库独立分配，释放前将持有者置空。
    unsafe {
        let entries = slot.replace(null_mut()).cast::<Side>();
        let len = count.replace(0);
        if !entries.is_null() {
            for i in 0..len {
                av_free((*entries.add(i as usize)).data.cast());
            }
            av_free(entries.cast());
        }
    }
}

pub(super) unsafe fn copy_side(src: *const c_void, count: i32) -> Result<(*mut c_void, i32), i32> {
    if !(0..=SIDE_ARRAY_MAX).contains(&count) || (count != 0 && src.is_null()) {
        return Err(EINVAL);
    }
    let (mut out, mut n) = (null_mut(), 0);
    // SAFETY: 源及其所有嵌套数据在调用期间有效，新数组不会别名源数组。
    unsafe {
        for i in 0..count {
            let s = &*src.cast::<Side>().add(i as usize);
            if s.size > 0 && (s.data.is_null() || crate::gpu::is_surface(s.data)) {
                av_packet_side_data_free(&mut out, &mut n);
                return Err(EINVAL);
            }
            let d = av_packet_side_data_new(&mut out, &mut n, s.kind, s.size, 0);
            if d.is_null() {
                av_packet_side_data_free(&mut out, &mut n);
                return Err(ENOMEM);
            }
            if s.size != 0 {
                ptr::copy_nonoverlapping(s.data, (*d).data, s.size);
            }
        }
    }
    Ok((out, n))
}

#[unsafe(no_mangle)]
pub(in crate::avformat) unsafe extern "C" fn av_packet_free_side_data(pkt: *mut Packet) {
    // SAFETY: 包由调用方独占，不影响主数据引用。
    unsafe {
        if let Some(p) = pkt.as_mut() {
            av_packet_side_data_free(&mut p.side_data, &mut p.side_data_elems);
        }
    }
}

// 解复用器和编码器使用同一种 10 字节 AV_PKT_DATA_SKIP_SAMPLES。
// 首尾计数为小端，两个原因码为零。分配失败时主包也必须清空。
pub(in crate::avformat) fn skip_samples(
    pkt: &mut Packet,
    skip: i32,
    discard: i32,
) -> Result<(), i32> {
    if skip == 0 && discard == 0 {
        return Ok(());
    }
    // SAFETY: 仅用于库内刚分配的输出包，新增条目由包持有且可独占写入。
    unsafe {
        let dst = av_packet_new_side_data(pkt, 11, 10);
        if dst.is_null() {
            av_packet_unref(pkt);
            return Err(ENOMEM);
        }
        let side = std::slice::from_raw_parts_mut(dst, 10);
        side[..4].copy_from_slice(&skip.to_le_bytes());
        side[4..8].copy_from_slice(&discard.to_le_bytes());
        side[8..].fill(0);
    }
    Ok(())
}

pub(in crate::avformat) fn add_strings_metadata(
    pkt: &mut Packet,
    comments: &[(String, String)],
) -> Result<(), i32> {
    let limit = crate::limits::memory_bytes() / 16;
    let mut packed = Vec::new();
    for (k, v) in comments {
        if k.is_empty() || k.as_bytes().contains(&0) || v.as_bytes().contains(&0) {
            return Err(INVALID);
        }
        let need = k.len().saturating_add(v.len()).saturating_add(2);
        if packed.len().saturating_add(need) > limit {
            return Err(ENOMEM);
        }
        packed.try_reserve(need).map_err(|_| ENOMEM)?;
        packed.extend_from_slice(k.as_bytes());
        packed.push(0);
        packed.extend_from_slice(v.as_bytes());
        packed.push(0);
    }
    // SAFETY: 仅用于库内刚分配的输出包，新增 AV_PKT_DATA_STRINGS_METADATA(13) 条目由包持有。
    unsafe {
        let dst = av_packet_new_side_data(pkt, 13, packed.len());
        if dst.is_null() {
            av_packet_unref(pkt);
            return Err(ENOMEM);
        }
        if !packed.is_empty() {
            ptr::copy_nonoverlapping(packed.as_ptr(), dst, packed.len());
        }
    }
    Ok(())
}

pub(in crate::avformat) fn add_new_extradata(pkt: &mut Packet, extra: &[u8]) -> Result<(), i32> {
    if extra.is_empty() {
        return Ok(());
    }
    if extra.len() > crate::limits::memory_bytes() / 16 {
        return Err(ENOMEM);
    }
    // SAFETY: 仅用于库内刚分配的输出包，新增 AV_PKT_DATA_NEW_EXTRADATA(1) 条目由包持有。
    unsafe {
        let dst = av_packet_new_side_data(pkt, 1, extra.len());
        if dst.is_null() {
            av_packet_unref(pkt);
            return Err(ENOMEM);
        }
        ptr::copy_nonoverlapping(extra.as_ptr(), dst, extra.len());
    }
    Ok(())
}

#[unsafe(no_mangle)]
pub(in crate::avformat) unsafe extern "C" fn av_packet_new_side_data(
    pkt: *mut Packet,
    kind: i32,
    size: usize,
) -> *mut u8 {
    // SAFETY: 包由调用方独占，返回的数据由成功添加的条目持有。
    unsafe {
        let Some(p) = pkt.as_mut() else {
            return null_mut();
        };
        if !(0..=PACKET_SIDE_MAX).contains(&p.side_data_elems)
            || (p.side_data_elems == PACKET_SIDE_MAX
                && av_packet_side_data_get(p.side_data.cast(), p.side_data_elems, kind).is_null())
        {
            return null_mut();
        }
        av_packet_side_data_new(&mut p.side_data, &mut p.side_data_elems, kind, size, 0)
            .as_ref()
            .map_or(null_mut(), |s| s.data)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_add_side_data(
    pkt: *mut Packet,
    kind: i32,
    data: *mut u8,
    size: usize,
) -> i32 {
    // SAFETY: 由本库创建的数据块在成功时转交包持有，失败后仍由原调用方管理。
    unsafe {
        let Some(p) = pkt.as_mut() else { return EINVAL };
        if !(0..=PACKET_SIDE_MAX).contains(&p.side_data_elems)
            || (p.side_data_elems == PACKET_SIDE_MAX
                && av_packet_side_data_get(p.side_data.cast(), p.side_data_elems, kind).is_null())
        {
            return -34; // AVERROR(ERANGE)
        }
        if av_packet_side_data_add(
            &mut p.side_data,
            &mut p.side_data_elems,
            kind,
            data,
            size,
            0,
        )
        .is_null()
        {
            ENOMEM
        } else {
            0
        }
    }
}

#[unsafe(no_mangle)]
pub(in crate::avformat) unsafe extern "C" fn av_packet_get_side_data(
    pkt: *const Packet,
    kind: i32,
    size: *mut usize,
) -> *mut u8 {
    // SAFETY: 借用包内有效的附加数据，长度变量非空时可写。
    unsafe {
        let Some(p) = pkt.as_ref() else {
            return null_mut();
        };
        let s = av_packet_side_data_get(p.side_data.cast(), p.side_data_elems, kind).as_ref();
        if !size.is_null() {
            size.write(s.map_or(0, |v| v.size));
        }
        s.map_or(null_mut(), |v| v.data)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_shrink_side_data(pkt: *mut Packet, kind: i32, size: usize) -> i32 {
    // SAFETY: 包及附加数据独占可写，仅收缩长度。
    unsafe {
        let Some(p) = pkt.as_mut() else { return EINVAL };
        let Some(s) = av_packet_side_data_get(p.side_data.cast(), p.side_data_elems, kind)
            .cast_mut()
            .as_mut()
        else {
            return -2;
        };
        if s.size < size {
            return ENOMEM;
        }
        s.size = size;
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_init_packet(p: *mut Packet) {
    if p.is_null() {
        return;
    }
    // SAFETY: 旧版初始化器必须保留 data 和 size 的字节，包括未初始化存储，不能将它们读作有效值。
    unsafe {
        let base = p.cast::<u8>();
        let blank = Packet::blank();
        let n = std::mem::offset_of!(Packet, data);
        let tail = std::mem::offset_of!(Packet, stream_index);
        let src = ptr::from_ref(&blank).cast::<u8>();
        ptr::copy_nonoverlapping(src, base, n);
        ptr::copy_nonoverlapping(src.add(tail), base.add(tail), size_of::<Packet>() - tail);
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_packet_pack_dictionary(
    dict: *const crate::dict::Dict,
    size: *mut usize,
) -> *mut u8 {
    if size.is_null() {
        return null_mut();
    }
    // SAFETY: 调用方在两次只读迭代中保持字典有效，先计长再分配，保留所有非 UTF-8 字节。
    unsafe {
        *size = 0;
        if dict.is_null() {
            return null_mut();
        }
        let mut out: *mut u8 = null_mut();
        for pass in 0..2 {
            let mut total = 0usize;
            let mut entry = ptr::null();
            loop {
                entry = crate::dict::av_dict_iterate(dict, entry);
                if entry.is_null() {
                    break;
                }
                for text in [(*entry).key, (*entry).value] {
                    let bytes = CStr::from_ptr(text).to_bytes_with_nul();
                    let Some(next) = total.checked_add(bytes.len()) else {
                        return null_mut();
                    };
                    if pass == 1 {
                        ptr::copy_nonoverlapping(bytes.as_ptr(), out.add(total), bytes.len())
                    }
                    total = next;
                }
            }
            if pass == 0 {
                out = av_mallocz(total).cast();
                if out.is_null() {
                    return out;
                }
                *size = total;
            }
        }
        out
    }
}
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn av_packet_unpack_dictionary(
    data: *const u8,
    size: usize,
    dict: *mut *mut crate::dict::Dict,
) -> i32 {
    if dict.is_null() || data.is_null() || size == 0 {
        return 0;
    }
    if size > crate::limits::memory_bytes() / 16 {
        return ENOMEM;
    }
    // SAFETY: 读取长度由调用方提供，在截取出完整的零结尾键、值后才传给字典接口。
    unsafe {
        let mut bytes = std::slice::from_raw_parts(data, size);
        let mut count = 0;
        while !bytes.is_empty() {
            let Ok(key) = CStr::from_bytes_until_nul(bytes) else {
                return INVALID;
            };
            if key.is_empty() {
                return INVALID;
            }
            bytes = &bytes[key.count_bytes() + 1..];
            let Ok(value) = CStr::from_bytes_until_nul(bytes) else {
                return INVALID;
            };
            bytes = &bytes[value.count_bytes() + 1..];
            count += 1;
            if count > 4096 {
                return ENOMEM;
            }
            let status = crate::dict::av_dict_set(dict, key.as_ptr(), value.as_ptr(), 0);
            if status < 0 {
                return status;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_packet_slice_and_failed_grow_preserve_original() {
        crate::avutil::isolated(|| {
            // SAFETY: 原始数据均由本库分配，畸形偏移只用于检查拒绝路径。
            unsafe {
                let mut p = Packet::blank();
                assert_eq!(av_new_packet(&mut p, 16), 0);
                *p.data = 41;
                let original = p.data;
                let buffer = p.buf;
                let mut snapshot = av_packet_clone(&p);
                assert!(!snapshot.is_null());
                p.data = original.add(79);
                assert_eq!(av_grow_packet(&mut p, 2), EINVAL);
                assert_eq!(av_packet_make_writable(&mut p), EINVAL);
                av_shrink_packet(&mut p, 8);
                assert_eq!(p.size, 16);
                p.data = original;
                crate::avutil::av_max_alloc(1);
                assert_eq!(av_grow_packet(&mut p, 3), ENOMEM);
                assert_eq!(av_packet_make_writable(&mut p), ENOMEM);
                crate::avutil::av_max_alloc(i32::MAX as usize);
                assert_eq!((p.data, p.buf, p.size), (original, buffer, 16));
                assert_eq!(av_buffer_get_ref_count(buffer), 2);
                assert_eq!(av_grow_packet(&mut p, 3), 0);
                assert_ne!(p.data, original);
                assert_eq!(*p.data, 41);
                assert_eq!(*(*snapshot).data, 41);
                assert!(
                    std::slice::from_raw_parts(p.data.add(19), PADDING)
                        .iter()
                        .all(|&v| v == 0)
                );
                av_packet_free(&mut snapshot);
                av_packet_unref(&mut p);
            }
        });
    }
    #[test]
    fn invalid_side_capacity_is_rejected_without_taking_data() {
        crate::avutil::isolated(|| {
            // SAFETY: 故意提供不一致的数组长度和空指针，必须在读取条目前返回错误。
            unsafe {
                let mut p = Packet::blank();
                let mut count = 1;
                p.side_data_elems = i32::MAX;
                let data = av_mallocz(PADDING + 1).cast::<u8>();
                assert_eq!(av_packet_add_side_data(&mut p, 1, data, 1), -34);
                assert!(
                    av_packet_side_data_add(&mut p.side_data, &mut count, 1, data, 1, 0).is_null()
                );
                assert!(p.side_data.is_null());
                assert!(copy_side(ptr::null(), i32::MAX).is_err());
                av_free(data.cast());
                p.side_data_elems = 0;
                av_packet_unref(&mut p);
            }
        });
    }
}

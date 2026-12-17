//! 所有滤镜图共享一个排队预算，图级帧数上限不能代替字节上限。
//! 在复制帧之前计入平面、边带数据和字典。出队、回滚和销毁都归还额度。
use super::*;
use crate::dict::{Dict, av_dict_count, av_dict_iterate};
use std::sync::atomic::{AtomicUsize, Ordering};

static QUEUED: AtomicUsize = AtomicUsize::new(0);

// 只读取 FFmpeg 9.1 AVFrameSideData 的公开字段，不取得指针所有权。
#[repr(C)]
struct SideData {
    kind: i32,
    data: *mut u8,
    size: usize,
    metadata: *mut Dict,
    buf: *mut crate::avformat::BufferRef,
}

unsafe fn metadata(dict: *const Dict) -> Fallible<usize> {
    let mut total = 0usize;
    // SAFETY: 字典由调用者持有，遍历期间所有条目和字符串均有效。
    unsafe {
        if !(0..=4096).contains(&av_dict_count(dict)) {
            return Err(ENOMEM);
        }
        let mut p = av_dict_iterate(dict, ptr::null());
        while let Some(item) = p.as_ref() {
            if item.key.is_null() || item.value.is_null() {
                return Err(EINVAL);
            }
            let key = CStr::from_ptr(item.key).to_bytes().len();
            let value = CStr::from_ptr(item.value).to_bytes().len();
            total = total
                .saturating_add(192)
                .saturating_add(key)
                .saturating_add(value);
            p = av_dict_iterate(dict, p);
        }
    }
    Ok(total)
}

#[derive(Default)]
pub(super) struct Reservation(usize);
impl Reservation {
    pub(super) unsafe fn acquire(
        payload: usize,
        dict: *const Dict,
        side: *mut *mut c_void,
        count: i32,
    ) -> Fallible<Self> {
        if !(0..=1024).contains(&count) || (count > 0 && side.is_null()) {
            return Err(EINVAL);
        }
        let limit = crate::limits::memory_bytes() / 4;
        let mut bytes = payload.saturating_add(2048);
        // SAFETY: 调用方传入存活的 AVFrame 或 AVBufferSrcParameters 的公开字段。
        // 复制前先确认引用包含所声明的边带区间，并阻止误读注册的显存。
        unsafe {
            bytes = bytes.saturating_add(metadata(dict)?);
            for i in 0..count as usize {
                let entry = (*side.add(i)).cast::<SideData>().as_ref().ok_or(EINVAL)?;
                if entry.size > 0 {
                    if entry.data.is_null() || crate::gpu::is_surface(entry.data) {
                        return Err(EINVAL);
                    }
                    if let Some(b) = entry.buf.as_ref()
                        && (b.data.is_null()
                            || crate::gpu::is_surface(b.data)
                            || entry
                                .data
                                .addr()
                                .checked_sub(b.data.addr())
                                .and_then(|n| n.checked_add(entry.size))
                                .is_none_or(|n| n > b.size))
                    {
                        return Err(EINVAL);
                    }
                }
                bytes = bytes
                    .saturating_add(384)
                    .saturating_add(entry.size)
                    .saturating_add(metadata(entry.metadata)?);
                if bytes > limit {
                    return Err(ENOMEM);
                }
            }
        }
        if bytes > limit {
            return Err(ENOMEM);
        }
        QUEUED
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|&total| total <= limit)
            })
            .map_err(|_| AGAIN)?;
        Ok(Self(bytes))
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        if self.0 > 0 {
            QUEUED.fetch_sub(self.0, Ordering::AcqRel);
        }
    }
}

// 引用计数帧必须能在至少一个 AVBufferRef 中完整容纳平面，包括负行步幅。
// 外部非引用计数帧由上层保证实际容量，这里仍校验行跨度、溢出与可见地址。
pub(super) unsafe fn plane(
    input: &AvFrame,
    data: *mut u8,
    stride: i32,
    width: usize,
    rows: usize,
) -> Fallible<()> {
    let pitch = stride.unsigned_abs() as usize;
    if data.is_null() || crate::gpu::is_surface(data) || width == 0 || pitch < width || rows == 0 {
        return Err(EINVAL);
    }
    let gap = (rows - 1).checked_mul(pitch).ok_or(EINVAL)?;
    let size = gap.checked_add(width).ok_or(EINVAL)?;
    let start = if stride < 0 {
        data.addr().checked_sub(gap).ok_or(EINVAL)?
    } else {
        data.addr()
    };
    if size > crate::limits::memory_bytes() || start.checked_add(size).is_none() {
        return Err(EINVAL);
    }
    if input.buf[0].is_null() {
        return Ok(());
    }
    for &ptr in &input.buf {
        // SAFETY: 调用方在提交期间持有所有非空缓冲引用，只读取它的公开区间。
        if let Some(b) = unsafe { ptr.as_ref() }
            && !b.data.is_null()
            && !crate::gpu::is_surface(b.data)
            && start
                .checked_sub(b.data.addr())
                .and_then(|n| n.checked_add(size))
                .is_some_and(|n| n <= b.size)
        {
            return Ok(());
        }
    }
    Err(EINVAL)
}

pub(super) unsafe fn video(input: &AvFrame) -> Fallible<()> {
    let (w, h) = (input.width as usize, input.height as usize);
    // SAFETY: 图已协商为下列软件格式之一，平面和引用在提交期间均存活。
    unsafe {
        match input.format {
            0 | 4 | 5 => {
                plane(input, input.data[0], input.linesize[0], w, h)?;
                let width = if input.format == 5 { w } else { w.div_ceil(2) };
                let rows = if input.format == 0 { h.div_ceil(2) } else { h };
                for i in 1..=2 {
                    plane(input, input.data[i], input.linesize[i], width, rows)?;
                }
                Ok(())
            }
            2 | 26 => plane(
                input,
                input.data[0],
                input.linesize[0],
                w * if input.format == 2 { 3 } else { 4 },
                h,
            ),
            _ => Err(EINVAL),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_extents_and_reservation_release() {
        crate::avutil::isolated(check_extents);
    }

    fn check_extents() {
        let frame = OwnedFrame::new(Reservation::default()).unwrap();
        let reserve = |bytes| {
            // SAFETY: 仅计入指定的载荷长度，没有字典或附加数据。
            unsafe { Reservation::acquire(bytes, ptr::null(), null_mut(), 0) }
        };
        let cap = crate::limits::memory_bytes() / 4;
        assert_eq!(reserve(usize::MAX).err(), Some(ENOMEM));
        let guard = reserve(cap * 3 / 4).unwrap();
        assert_eq!(reserve(cap * 3 / 4).err(), Some(AGAIN));
        drop(guard);
        assert!(reserve(cap * 3 / 4).is_ok());
        // SAFETY: 帧由本测试独占，检查过程只读取区间，不访问损坏的平面内容。
        unsafe {
            let f = frame.ptr.as_mut().unwrap();
            f.width = 8;
            f.height = 4;
            f.format = 0;
            assert_eq!(crate::avformat::decoder::av_frame_get_buffer(f, 0), 0);
            assert_eq!(video(f), Ok(()));
            f.linesize[0] = -64;
            assert_eq!(video(f), Err(EINVAL));
            f.data[0] = f.data[0].add(192);
            assert_eq!(video(f), Ok(()));
            f.linesize[0] = i32::MAX;
            assert_eq!(video(f), Err(EINVAL));
            let mut side = SideData {
                kind: 0,
                data: f.data[0],
                size: (*f.buf[0]).size,
                metadata: null_mut(),
                buf: f.buf[0],
            };
            let mut entry = ptr::from_mut(&mut side).cast::<c_void>();
            assert_eq!(
                Reservation::acquire(0, ptr::null(), &mut entry, 1).err(),
                Some(EINVAL)
            );
        }
        drop(frame);
    }
}

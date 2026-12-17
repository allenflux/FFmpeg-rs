// SPDX-License-Identifier: LGPL-2.1-or-later
//! 交错音频共用一个平面。平面音频每声道一个独立缓冲，前八个引用嵌在
//! AVFrame，其余引用由 extended_buf 持有。extended_data 包含全部平面地址。
use super::*;
use crate::convert::{
    layout::{av_channel_layout_check, av_channel_layout_compare},
    sample::*,
};

const MAX_CHANNELS: usize = 64;

impl AvFrame {
    pub(in crate::avformat::decoder) unsafe fn extra_refs(&self) -> Result<&[*mut BufferRef], i32> {
        if self.nb_extended_buf == 0 {
            return Ok(&[]);
        }
        if self.extended_buf.is_null()
            || !(1..=(MAX_CHANNELS - 8) as i32).contains(&self.nb_extended_buf)
        {
            return Err(EINVAL);
        }
        // SAFETY: 调用者保证扩展数组在持有帧引用期间有效。
        Ok(unsafe { std::slice::from_raw_parts(self.extended_buf, self.nb_extended_buf as usize) })
    }

    pub(in crate::avformat::decoder) unsafe fn unref_extra(&mut self) {
        // SAFETY: 引用及扩展数组归该帧独占，不释放内嵌平面表。
        unsafe {
            if !self.extended_buf.is_null() {
                for i in 0..self.nb_extended_buf.max(0) as usize {
                    av_buffer_unref(self.extended_buf.add(i));
                }
                av_free(self.extended_buf.cast());
            }
            if self.extended_data != self.data.as_mut_ptr() {
                av_free(self.extended_data.cast());
            }
            self.extended_buf = null_mut();
            self.nb_extended_buf = 0;
            self.extended_data = self.data.as_mut_ptr();
        }
    }

    fn extra_tables(&mut self, count: usize, planes: usize) -> Result<(), i32> {
        if count > MAX_CHANNELS - 8 || planes > MAX_CHANNELS {
            return Err(EINVAL);
        }
        if count > 0 {
            self.extended_buf = crate::avutil::av_calloc(count, size_of::<*mut BufferRef>()).cast();
            if self.extended_buf.is_null() {
                return Err(ENOMEM);
            }
            self.nb_extended_buf = count as i32;
        }
        if planes > 0 {
            self.extended_data = crate::avutil::av_calloc(planes, size_of::<*mut u8>()).cast();
            if self.extended_data.is_null() {
                // SAFETY: 已建立的扩展引用全为空，分配失败时立即释放。
                unsafe { self.unref_extra() };
                return Err(ENOMEM);
            }
        }
        Ok(())
    }

    pub(super) fn plane_count(&self) -> Result<usize, i32> {
        if self.nb_samples == 0 {
            return Ok(4);
        }
        if self.nb_samples < 0
            || !(1..=MAX_CHANNELS as i32).contains(&self.ch_layout.nb_channels)
            || av_get_bytes_per_sample(self.format) == 0
        {
            return Err(EINVAL);
        }
        Ok(if av_sample_fmt_is_planar(self.format) != 0 {
            self.ch_layout.nb_channels as usize
        } else {
            1
        })
    }

    pub(super) unsafe fn ref_extra(&mut self, src: &AvFrame) -> Result<(), i32> {
        // SAFETY: 临时目标为空，任何部分成功的分配都在失败时由 av_frame_unref 统一清理。
        unsafe {
            let refs = src.extra_refs()?;
            let planes = if ptr::eq(src.extended_data, src.data.as_ptr()) {
                if src.nb_samples > 0 && src.plane_count()? > 8 {
                    return Err(EINVAL);
                }
                0
            } else {
                if src.extended_data.is_null() || src.nb_samples <= 0 {
                    return Err(EINVAL);
                }
                src.plane_count()?
            };
            self.extra_tables(refs.len(), planes)?;
            for (i, &buf) in refs.iter().enumerate() {
                if buf.is_null() {
                    return Err(EINVAL);
                }
                let b = av_buffer_ref(buf);
                if b.is_null() {
                    return Err(ENOMEM);
                }
                self.extended_buf.add(i).write(b);
            }
            if planes > 0 {
                ptr::copy_nonoverlapping(src.extended_data, self.extended_data, planes);
            }
        }
        Ok(())
    }

    pub(super) fn allocate_audio(&mut self, align: i32) -> Result<(), i32> {
        if self.nb_samples <= 0 || self.hardware() || align < 0 {
            return Err(EINVAL);
        }
        let planes = self.plane_count()?;
        // SAFETY: 声道表属于当前已初始化帧。样本长度通过类型及每平面有效字节计算。
        unsafe {
            if av_channel_layout_check(&self.ch_layout) == 0 {
                return Err(EINVAL);
            }
            let mut stride = 0;
            let n = av_samples_get_buffer_size(
                &mut stride,
                self.ch_layout.nb_channels,
                self.nb_samples,
                self.format,
                if self.linesize[0] == 0 { align } else { 1 },
            );
            if n < 0 {
                return Err(n);
            }
            if self.linesize[0] != 0 {
                if self.linesize[0] < stride {
                    return Err(EINVAL);
                }
                stride = self.linesize[0];
            }
            let padding = if align == 0 {
                DEFAULT_ALIGN
            } else {
                align as usize
            };
            let size = stride as usize + padding;
            if size
                .checked_mul(planes)
                .is_none_or(|bytes| bytes > crate::limits::memory_bytes() / 2)
            {
                return Err(ENOMEM);
            }
            self.extended_data = self.data.as_mut_ptr();
            self.extra_tables(
                planes.saturating_sub(8),
                if planes > 8 { planes } else { 0 },
            )?;
            for i in 0..planes {
                let buf = av_buffer_allocz(size);
                if buf.is_null() {
                    for item in &mut self.buf {
                        av_buffer_unref(item);
                    }
                    self.unref_extra();
                    self.data.fill(null_mut());
                    return Err(ENOMEM);
                }
                let offset = (*buf).data.align_offset(padding);
                let data = (*buf).data.add(offset);
                if i < 8 {
                    self.buf[i] = buf;
                    self.data[i] = data;
                } else {
                    self.extended_buf.add(i - 8).write(buf);
                }
                self.extended_data.add(i).write(data);
            }
            self.linesize[0] = stride;
        }
        Ok(())
    }
}

pub(super) unsafe fn copy_audio(d: &mut AvFrame, s: &AvFrame) -> Result<(), i32> {
    // SAFETY: 检查了扩展表长度及各平面范围，拷贝前先完成全部验证。
    unsafe {
        if d.nb_samples <= 0
            || d.nb_samples != s.nb_samples
            || av_channel_layout_check(&d.ch_layout) == 0
            || av_channel_layout_compare(&d.ch_layout, &s.ch_layout) != 0
        {
            return Err(EINVAL);
        }
        let count = d.plane_count()?;
        let total = av_samples_get_buffer_size(
            null_mut(),
            d.ch_layout.nb_channels,
            d.nb_samples,
            d.format,
            1,
        );
        if total < 0 {
            return Err(total);
        }
        let bytes = total as usize / count;
        for frame in [&*d, s] {
            if frame.extended_data.is_null()
                || (count > 8 && ptr::eq(frame.extended_data, frame.data.as_ptr()))
            {
                return Err(EINVAL);
            }
            for i in 0..count {
                let data = *frame.extended_data.add(i);
                if !frame.covers(data, bytes)? {
                    return Err(EINVAL);
                }
            }
        }
        let code = av_samples_copy(
            d.extended_data,
            s.extended_data.cast(),
            0,
            0,
            d.nb_samples,
            d.ch_layout.nb_channels,
            d.format,
        );
        if code < 0 { Err(code) } else { Ok(()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copy_on_write_retains_extended_planes_and_rolls_back_oom() {
        crate::avutil::isolated(|| {
            // SAFETY: 通过帧接口完整建立 12 个平面。改变分配上限模拟中途失败。
            unsafe {
                let mut first = av_frame_alloc();
                let f = &mut *first;
                f.nb_samples = 37;
                f.format = 8;
                f.sample_rate = 48000;
                crate::convert::layout::av_channel_layout_default(&mut f.ch_layout, 12);
                assert_eq!(av_frame_get_buffer(f, 0), 0);
                assert_eq!(f.nb_extended_buf, 4);
                let original = *f.extended_data.add(11);
                *original = 143;
                let mut other = av_frame_clone(first);
                assert!(!other.is_null());
                assert_eq!(
                    av_buffer_get_ref_count(av_frame_get_plane_buffer(other, 11)),
                    2
                );
                assert!(av_frame_get_plane_buffer(first, 12).is_null());
                crate::avutil::av_max_alloc(1);
                assert_eq!(av_frame_make_writable(other), ENOMEM);
                crate::avutil::av_max_alloc(i32::MAX as usize);
                assert_eq!(*(*other).extended_data.add(11), original);
                assert_eq!(av_frame_make_writable(other), 0);
                assert_ne!(*(*other).extended_data.add(11), original);
                av_frame_free(&mut first);
                assert_eq!(**(*other).extended_data.add(11), 143);
                av_frame_free(&mut other);
            }
        });
    }
    #[test]
    fn audio_limits_reject_short_stride_and_unbounded_channels() {
        crate::avutil::isolated(|| {
            // SAFETY: 仅提供无数据的空帧。所有错误都应在分配前发现。
            unsafe {
                let mut frame = av_frame_alloc();
                let f = &mut *frame;
                f.nb_samples = 120;
                f.format = 8;
                f.ch_layout.nb_channels = i32::MAX;
                assert_eq!(av_frame_get_buffer(frame, 0), EINVAL);
                f.ch_layout.nb_channels = 2;
                f.linesize[0] = 16;
                assert_eq!(av_frame_get_buffer(frame, 0), EINVAL);
                f.linesize[0] = 0;
                f.nb_samples = i32::MAX;
                assert!(av_frame_get_buffer(frame, 0) < 0);
                assert!(f.extended_buf.is_null() && f.buf[0].is_null());
                av_frame_free(&mut frame);
            }
        });
    }
}

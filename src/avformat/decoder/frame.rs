// SPDX-License-Identifier: LGPL-2.1-or-later
//! 按行处理视频，负步幅代表自底向上的图像。音频支持交错和最多八个独立平面。
use super::*;

const PIXELS: [(i32, PixelFormat); 11] = [
    (0, PixelFormat::Yuv420p),
    (2, PixelFormat::Rgb24),
    (4, PixelFormat::Yuv422p),
    (5, PixelFormat::Yuv444p),
    (26, PixelFormat::Rgba),
    (62, PixelFormat::Yuv420p10),
    (64, PixelFormat::Yuv422p10),
    (68, PixelFormat::Yuv444p10),
    (123, PixelFormat::Yuv420p12),
    (127, PixelFormat::Yuv422p12),
    (131, PixelFormat::Yuv444p12),
];

#[derive(Clone, Copy, Default)]
struct Plane {
    bytes: usize,
    rows: usize,
}

impl Plane {
    fn new(bytes: usize, rows: usize) -> Self {
        Self { bytes, rows }
    }
}

impl AvFrame {
    fn planes(&self) -> Result<[Plane; 8], i32> {
        if self.hardware() {
            return Err(ENOSYS);
        }
        let mut out = [Plane::default(); 8];
        if self.width > 0 && self.height > 0 {
            let (w, h) = (self.width as usize, self.height as usize);
            check_size(w as u32, h as u32)?;
            match self.format {
                0 | 4 | 5 | 12 | 13 | 14 | 62 | 64 | 68 | 123 | 127 | 131 => {
                    let n = if self.format >= 62 { 2 } else { 1 };
                    let sw = if matches!(self.format, 5 | 14 | 68 | 131) {
                        1
                    } else {
                        2
                    };
                    let sh = if matches!(self.format, 0 | 12 | 62 | 123) {
                        2
                    } else {
                        1
                    };
                    out[0] = Plane::new(w * n, h);
                    out[1] = Plane::new(w.div_ceil(sw) * n, h.div_ceil(sh));
                    out[2] = out[1];
                }
                2 | 3 => out[0] = Plane::new(3 * w, h),
                8 => out[0] = Plane::new(w, h),
                23 | 24 => {
                    out[0] = Plane::new(w, h);
                    out[1] = Plane::new(w.div_ceil(2) * 2, h.div_ceil(2));
                }
                25..=28 => out[0] = Plane::new(4 * w, h),
                1 | 15 => out[0] = Plane::new(4 * w.div_ceil(2), h),
                _ => return Err(ENOSYS),
            }
        } else if self.nb_samples > 0 && self.ch_layout.nb_channels > 0 {
            let channels = self.ch_layout.nb_channels as usize;
            let (n, planar) = match self.format {
                0..=4 => ([1usize, 2, 4, 4, 8][self.format as usize], false),
                5..=9 => ([1usize, 2, 4, 4, 8][self.format as usize - 5], true),
                10 => (8, false),
                11 => (8, true),
                _ => return Err(ENOSYS),
            };
            if channels > 64 || (planar && channels > 8) || !matches!(self.ch_layout.order, 0 | 1) {
                return Err(ENOSYS);
            }
            let len = (self.nb_samples as usize).checked_mul(n).ok_or(ENOMEM)?;
            if planar {
                out[..channels].fill(Plane::new(len, 1));
            } else {
                out[0] = Plane::new(len.checked_mul(channels).ok_or(ENOMEM)?, 1);
            }
        } else {
            return Err(EINVAL);
        }
        Ok(out)
    }

    pub(super) fn allocate(&mut self, align: i32) -> Result<(), i32> {
        if self.buf.iter().any(|p| !p.is_null()) {
            return Err(EINVAL);
        }
        let align = if align <= 0 { 64 } else { align as usize };
        if !align.is_power_of_two() || align > 64 {
            return Err(EINVAL);
        }
        let shapes = self.planes()?;
        let mut strides = [0; 8];
        let mut offsets = [0; 8];
        let mut size = 0usize;
        for (i, plane) in shapes.iter().enumerate().take_while(|(_, p)| p.bytes > 0) {
            let stride = plane.bytes.checked_next_multiple_of(align).ok_or(ENOMEM)?;
            strides[i] = i32::try_from(stride).map_err(|_| ENOMEM)?;
            offsets[i] = size;
            size = stride
                .checked_mul(plane.rows)
                .and_then(|n| n.checked_add(size))
                .and_then(|n| n.checked_add(PADDING))
                .and_then(|n| n.checked_next_multiple_of(64))
                .ok_or(ENOMEM)?;
        }
        if size > crate::limits::memory_bytes() / 2 {
            return Err(ENOMEM);
        }
        let owner = av_buffer_allocz(size);
        if owner.is_null() {
            return Err(ENOMEM);
        }
        self.buf[0] = owner;
        self.data = [null_mut(); 8];
        for (i, &offset) in offsets
            .iter()
            .enumerate()
            .take_while(|(i, _)| strides[*i] > 0)
        {
            // SAFETY: 计算偏移和总长度时已逐项检查溢出和对齐，平面都位于同一分配内。
            self.data[i] = unsafe { (*owner).data.add(offset) };
        }
        if self.width <= 0 {
            strides[1..].fill(0);
        }
        self.linesize = strides;
        self.extended_data = self.data.as_mut_ptr();
        Ok(())
    }

    fn stride(&self, i: usize, shape: Plane) -> Result<isize, i32> {
        let stride = self.linesize[if self.width > 0 { i } else { 0 }] as isize;
        if self.data[i].is_null() || stride.unsigned_abs() < shape.bytes {
            return Err(EINVAL);
        }
        Ok(stride)
    }

    pub(crate) fn fill(&mut self, v: VideoFrame) -> Result<(), i32> {
        check_size(v.width, v.height)?;
        self.width = v.width as i32;
        self.height = v.height as i32;
        self.format = PIXELS.iter().find(|(_, f)| *f == v.format).ok_or(ENOSYS)?.0;
        let shapes = self.planes()?;
        for (i, p) in shapes.iter().enumerate().take_while(|(_, p)| p.bytes > 0) {
            let stride = *v.strides.get(i).ok_or(INVALID)?;
            if stride < p.bytes
                || stride.checked_mul(p.rows) != Some(v.planes.get(i).ok_or(INVALID)?.len())
            {
                return Err(INVALID);
            }
        }
        self.allocate(0)?;
        for (i, p) in shapes.iter().enumerate().take_while(|(_, p)| p.bytes > 0) {
            for row in 0..p.rows {
                // SAFETY: 每一行都已校验输入长度，输出缓冲区由上面的平面布局创建。
                unsafe {
                    ptr::copy_nonoverlapping(
                        v.planes[i].as_ptr().add(row * v.strides[i]),
                        self.data[i].add(row * self.linesize[i] as usize),
                        p.bytes,
                    );
                }
            }
        }
        self.pts = v.pts.unwrap_or(NOPTS);
        self.best_effort_timestamp = self.pts;
        Ok(())
    }

    /// 调用方保证所有平面在本次调用中可按声明的步幅和几何尺寸读取。
    pub(crate) unsafe fn to_video(&self) -> Result<VideoFrame, i32> {
        if self.width <= 0 || self.height <= 0 {
            return Err(EINVAL);
        }
        // SAFETY: 输入帧在调用过程中持有所有相关的缓冲引用。
        unsafe { self.require_host() }?;
        let format = PIXELS
            .iter()
            .find(|(n, _)| *n == self.format)
            .ok_or(ENOSYS)?
            .1;
        let mut planes = Vec::new();
        let mut strides = Vec::new();
        for (i, p) in self
            .planes()?
            .into_iter()
            .enumerate()
            .take_while(|(_, p)| p.bytes > 0)
        {
            let stride = self.stride(i, p)?;
            let mut plane = Vec::new();
            plane
                .try_reserve_exact(p.bytes * p.rows)
                .map_err(|_| ENOMEM)?;
            for row in 0..p.rows {
                // SAFETY: 调用方提供有效的平面；负步幅的首指针已指向末行。
                let slice = unsafe {
                    std::slice::from_raw_parts(self.data[i].offset(row as isize * stride), p.bytes)
                };
                plane.extend_from_slice(slice);
            }
            planes.push(plane);
            strides.push(p.bytes);
        }
        Ok(VideoFrame {
            width: self.width as u32,
            height: self.height as u32,
            format,
            planes,
            strides,
            pts: (self.pts != NOPTS).then_some(self.pts),
        })
    }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_frame_get_buffer(frame: *mut AvFrame, align: i32) -> i32 {
    // SAFETY: 非空指针是独占的已初始化帧，申请新缓冲前调用方已释放旧缓冲。
    let Some(f) = (unsafe { frame.as_mut() }) else {
        return EINVAL;
    };
    f.allocate(align).err().unwrap_or(0)
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_frame_move_ref(dst: *mut AvFrame, src: *mut AvFrame) {
    if src.is_null() || dst.is_null() || src == dst {
        return;
    }
    // SAFETY: 两个有效的独占帧不重叠，目标已清空，必须修正内嵌平面表的自指针。
    unsafe {
        let local = (*src).extended_data == (*src).data.as_mut_ptr();
        ptr::copy_nonoverlapping(src, dst, 1);
        if local {
            (*dst).extended_data = (*dst).data.as_mut_ptr();
        }
        (*src).reset();
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_frame_is_writable(p: *const AvFrame) -> i32 {
    // SAFETY: 调用方持有帧和全部有效引用，所有平面必须同时可写。
    unsafe {
        let Some(f) = p.as_ref() else { return 0 };
        i32::from(
            !f.buf[0].is_null()
                && f.buf
                    .iter()
                    .all(|&b| b.is_null() || av_buffer_is_writable(b) != 0),
        )
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_frame_get_plane_buffer(p: *const AvFrame, plane: i32) -> *mut BufferRef {
    // SAFETY: 返回借用引用，仅在原帧未解除引用期间有效。判断地址区间不读取像素。
    unsafe {
        let Some(f) = p.as_ref() else {
            return null_mut();
        };
        let Some(&data) = f.data.get(plane as usize) else {
            return null_mut();
        };
        for &buf in &f.buf {
            if let Some(b) = buf.as_ref()
                && data.addr().wrapping_sub(b.data.addr()) < b.size
            {
                return buf;
            }
        }
    }
    null_mut()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_frame_copy(dst: *mut AvFrame, src: *const AvFrame) -> i32 {
    if ptr::eq(dst, src) {
        return EINVAL;
    }
    // SAFETY: 调用方保证源可读、目标可写，使用可重叠复制以支持共享平面。
    unsafe {
        let (Some(d), Some(s)) = (dst.as_mut(), src.as_ref()) else {
            return EINVAL;
        };
        if d.require_host().is_err() || s.require_host().is_err() {
            return ENOSYS;
        }
        if d.format != s.format
            || d.width != s.width
            || d.height != s.height
            || d.nb_samples != s.nb_samples
            || d.ch_layout.nb_channels != s.ch_layout.nb_channels
        {
            return EINVAL;
        }
        let shapes = match s.planes() {
            Ok(p) => p,
            Err(e) => return e,
        };
        for (i, p) in shapes
            .into_iter()
            .enumerate()
            .take_while(|(_, p)| p.bytes > 0)
        {
            let (Ok(a), Ok(b)) = (s.stride(i, p), d.stride(i, p)) else {
                return EINVAL;
            };
            for row in 0..p.rows as isize {
                ptr::copy(
                    s.data[i].offset(row * a),
                    d.data[i].offset(row * b),
                    p.bytes,
                );
            }
        }
    }
    0
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_frame_copy_props(dst: *mut AvFrame, src: *const AvFrame) -> i32 {
    // SAFETY: 独占目标，复制帧位置信息和附加数据的独立副本。
    unsafe { copy_props(dst, src, true) }
}

unsafe fn copy_props(dst: *mut AvFrame, src: *const AvFrame, deep: bool) -> i32 {
    if ptr::eq(dst, src) {
        return EINVAL;
    }
    // SAFETY: 对元数据和独立引用执行深复制或增加引用，不共享需要单独释放的指针。
    unsafe {
        let (Some(d), Some(s)) = (dst.as_mut(), src.as_ref()) else {
            return EINVAL;
        };
        let mut metadata = null_mut();
        let result = crate::dict::av_dict_copy(&mut metadata, s.metadata.cast(), 0);
        if result < 0 {
            crate::dict::av_dict_free(&mut metadata);
            return result;
        }
        let mut opaque = av_buffer_ref(s.opaque_ref);
        if !s.opaque_ref.is_null() && opaque.is_null() {
            crate::dict::av_dict_free(&mut metadata);
            return ENOMEM;
        }
        if let Err(code) = frame_side::copy(d, s, deep) {
            crate::dict::av_dict_free(&mut metadata);
            av_buffer_unref(&mut opaque);
            return code;
        }
        crate::dict::av_dict_free((&raw mut d.metadata).cast());
        d.metadata = metadata.cast();
        av_buffer_unref(&mut d.opaque_ref);
        d.opaque_ref = opaque;
        d.pict_type = s.pict_type;
        d.pts = s.pts;
        d.pkt_dts = s.pkt_dts;
        d.time_base = s.time_base;
        d.duration = s.duration;
        d.best_effort_timestamp = s.best_effort_timestamp;
        d.quality = s.quality;
        d.flags = s.flags;
        d.decode_error_flags = s.decode_error_flags;
        d.repeat_pict = s.repeat_pict;
        d.sample_rate = s.sample_rate;
        d.sample_aspect_ratio = s.sample_aspect_ratio;
        d.opaque = s.opaque;
        d.crop = s.crop;
        d.color_range = s.color_range;
        d.color_primaries = s.color_primaries;
        d.color_trc = s.color_trc;
        d.colorspace = s.colorspace;
        d.chroma_location = s.chroma_location;
        d.alpha_mode = s.alpha_mode;
    }
    0
}

// 临时帧持有所需的新引用或新数据，失败时原帧不变。
unsafe fn duplicate(dst: *mut AvFrame, src: *const AvFrame, deep: bool) -> i32 {
    if dst.is_null() || src.is_null() {
        return EINVAL;
    }
    // SAFETY: 两个指针可相同，此时仅在临时帧复制完成后才更改原帧。
    unsafe {
        let s = &*src;
        // CUDA 帧的平面指针指向显存，只能转移或增加引用，不能在 CPU 上逐行复制。
        let hardware = s.hardware();
        if hardware && s.hw_frames_ctx.is_null() {
            return EINVAL;
        }
        if !hardware && s.require_host().is_err() {
            return ENOSYS;
        }
        if s.nb_extended_buf != 0 || (hardware && (deep || s.format != 117 || s.buf[0].is_null())) {
            return ENOSYS;
        }
        let mut tmp = av_frame_alloc();
        if tmp.is_null() {
            return ENOMEM;
        }
        let d = &mut *tmp;
        d.width = s.width;
        d.height = s.height;
        d.format = s.format;
        d.nb_samples = s.nb_samples;
        let mut ret =
            crate::convert::layout::av_channel_layout_copy(&mut d.ch_layout, &s.ch_layout);
        if ret == 0 {
            ret = copy_props(d, src, deep);
        }
        if ret == 0 && (deep || s.buf[0].is_null()) {
            ret = av_frame_get_buffer(d, 0);
            if ret == 0 {
                ret = av_frame_copy(d, src);
            }
        } else if ret == 0 {
            if hardware {
                d.hw_frames_ctx = av_buffer_ref(s.hw_frames_ctx);
                if d.hw_frames_ctx.is_null() {
                    ret = ENOMEM;
                }
            }
            d.data = s.data;
            d.linesize = s.linesize;
            for (b, &orig) in d.buf.iter_mut().zip(s.buf.iter()) {
                if !orig.is_null() {
                    *b = av_buffer_ref(orig);
                    if b.is_null() {
                        ret = ENOMEM;
                        break;
                    }
                }
            }
        }
        if ret == 0 {
            av_frame_unref(dst);
            av_frame_move_ref(dst, tmp);
        }
        av_frame_free(&mut tmp);
        ret
    }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_frame_ref(dst: *mut AvFrame, src: *const AvFrame) -> i32 {
    if ptr::eq(dst, src) {
        return EINVAL;
    }
    // SAFETY: 源帧有效，目标为调用者独占的空帧。
    unsafe { duplicate(dst, src, false) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_frame_replace(dst: *mut AvFrame, src: *const AvFrame) -> i32 {
    if dst.is_null() || src.is_null() {
        return EINVAL;
    }
    // SAFETY: 源为空时释放目标，否则临时帧建立成功后才更新目标。
    unsafe {
        if (*src).data[0].is_null() && (*src).buf[0].is_null() {
            av_frame_unref(dst);
            return 0;
        }
        duplicate(dst, src, false)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_frame_clone(src: *const AvFrame) -> *mut AvFrame {
    let mut dst = av_frame_alloc();
    // SAFETY: 新分配空帧，获取引用失败时连同对象一起释放。
    unsafe {
        if av_frame_ref(dst, src) < 0 {
            av_frame_free(&mut dst);
        }
    }
    dst
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_frame_make_writable(frame: *mut AvFrame) -> i32 {
    // SAFETY: 调用方独占帧本身，底层数据有多个持有者时复制全部平面。
    unsafe {
        if av_frame_is_writable(frame) != 0 {
            return 0;
        }
        duplicate(frame, frame, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cuda_reference_never_reads_host_pixels() {
        crate::avutil::isolated(|| {
            // SAFETY: 使用不可解引用的占位地址验证拒绝路径，只允许触碰两个独立的主机缓冲引用。
            unsafe {
                let mut gpu = av_frame_alloc();
                (*gpu).width = 16;
                (*gpu).height = 16;
                (*gpu).format = 117;
                (*gpu).buf[0] = av_buffer_allocz(1);
                (*gpu).hw_frames_ctx = av_buffer_allocz(1);
                (*gpu).data[0] = ptr::dangling_mut();
                (*gpu).linesize[0] = 16;
                let mut copy = av_frame_clone(gpu);
                assert!(!copy.is_null());
                assert_eq!(av_buffer_get_ref_count((*gpu).hw_frames_ctx), 2);
                assert_eq!(av_buffer_get_ref_count((*gpu).buf[0]), 2);
                assert_eq!(av_frame_make_writable(copy), ENOSYS);
                assert_eq!(avcodec_receive_frame(null_mut(), copy), EINVAL);
                assert_eq!(av_buffer_get_ref_count((*gpu).buf[0]), 2);
                // 仅随意修改像素格式不应绕过设备上下文检查。
                (*copy).format = 8;
                (*gpu).format = 8;
                assert_eq!(av_frame_copy(gpu, copy), ENOSYS);
                assert!(matches!((*copy).to_video(), Err(ENOSYS)));
                av_frame_free(&mut gpu);
                assert_eq!(av_buffer_get_ref_count((*copy).hw_frames_ctx), 1);
                av_frame_free(&mut copy);
            }
        });
    }
    #[test]
    fn readonly_copy_failure_preserves_shared_pixels() {
        crate::avutil::isolated(|| {
            // SAFETY: 两个独占帧共享同一像素缓冲，在本测试结束前解除全部引用。
            unsafe {
                let mut a = av_frame_alloc();
                (*a).format = 0;
                (*a).width = 15;
                (*a).height = 11;
                assert_eq!(av_frame_get_buffer(a, 32), 0);
                *(*a).data[0] = 77;
                let mut b = av_frame_clone(a);
                assert!(!b.is_null());
                assert_eq!(av_frame_is_writable(a), 0);
                crate::avutil::av_max_alloc(1);
                assert_eq!(av_frame_make_writable(b), ENOMEM);
                assert_eq!((*a).data[0], (*b).data[0]);
                crate::avutil::av_max_alloc(usize::MAX);
                assert_eq!(av_frame_make_writable(b), 0);
                *(*b).data[0] = 100;
                assert_eq!(*(*a).data[0], 77);
                av_frame_free(&mut a);
                av_frame_free(&mut b);
            }
        });
    }
}

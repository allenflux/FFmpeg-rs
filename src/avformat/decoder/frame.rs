// SPDX-License-Identifier: LGPL-2.1-or-later
//! 按行处理视频，负步幅代表自底向上的图像。音频的独立平面由 planar 管理。
mod planar;
use super::*;
use crate::convert::image;

// FFmpeg 的 x86-64 SIMD 分配通常按 64 字节对齐，其余平台按 32 字节对齐。
const DEFAULT_ALIGN: usize = if cfg!(target_arch = "x86_64") { 64 } else { 32 };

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

#[derive(Clone, Copy)]
struct Plane {
    bytes: usize,
    rows: usize,
    fixed: bool,
}

// 使用和 av_image_fill_arrays 相同的格式目录，包含按位打包和半平面格式。
// 数据平面不一定有行步幅，例如 PAL8 的第二块是 256 个 32 位调色板条目。
fn video_lines(format: i32, width: i32) -> Result<[i32; 4], i32> {
    let mut lines = [0; 4];
    // SAFETY: 接口恰好写入四个连续的 i32，不保留指针。
    let ret = unsafe { image::av_image_fill_linesizes(lines.as_mut_ptr(), format, width) };
    if ret < 0 {
        return Err(ret);
    }
    Ok(lines)
}

fn video_sizes(format: i32, height: i32, lines: [i32; 4]) -> Result<[usize; 4], i32> {
    let lines = lines.map(|n| n as isize);
    let mut bytes = [0; 4];
    // SAFETY: 两个数组分别提供四个可读步幅和四个可写平面长度。
    let ret = unsafe {
        image::av_image_fill_plane_sizes(bytes.as_mut_ptr(), format, height, lines.as_ptr())
    };
    if ret < 0 {
        return Err(ret);
    }
    Ok(bytes)
}

impl AvFrame {
    fn planes(&self) -> Result<[Plane; 4], i32> {
        if self.hardware() {
            return Err(ENOSYS);
        }
        if self.width <= 0 || self.height <= 0 {
            return Err(EINVAL);
        }
        check_size(self.width as u32, self.height as u32)?;
        let lines = video_lines(self.format, self.width)?;
        let sizes = video_sizes(self.format, self.height, lines)?;
        Ok(std::array::from_fn(|i| {
            let stride = lines[i] as usize;
            if stride == 0 {
                Plane {
                    bytes: sizes[i],
                    rows: usize::from(sizes[i] > 0),
                    fixed: true,
                }
            } else {
                Plane {
                    bytes: stride,
                    rows: sizes[i] / stride,
                    fixed: false,
                }
            }
        }))
    }

    fn video_strides(&self, align: usize) -> Result<[i32; 4], i32> {
        let mut lines = video_lines(self.format, self.width)?;
        if self.linesize[0] != 0 {
            for (n, &supplied) in lines.iter_mut().zip(&self.linesize) {
                if supplied < *n {
                    return Err(EINVAL);
                }
                *n = supplied;
            }
            return Ok(lines);
        }
        // 与 ff_frame_get_video_buffer 相同，先找满足首平面对齐的最小宽度。
        // 对 RGB24、RGB48 等格式，直接向上取整每行字节数会得出不同的步幅。
        let mut unit = 1;
        while !(lines[0] as usize).is_multiple_of(align) && unit < align {
            unit *= 2;
            let width = (self.width as usize).next_multiple_of(unit);
            lines = video_lines(self.format, i32::try_from(width).map_err(|_| ENOMEM)?)?;
        }
        for n in &mut lines {
            *n = i32::try_from(
                (*n as usize)
                    .checked_next_multiple_of(align)
                    .ok_or(ENOMEM)?,
            )
            .map_err(|_| ENOMEM)?;
        }
        Ok(lines)
    }

    pub(super) fn allocate(&mut self, align: i32) -> Result<(), i32> {
        if self.buf.iter().any(|p| !p.is_null())
            || !self.extended_buf.is_null()
            || (!self.extended_data.is_null() && self.extended_data != self.data.as_mut_ptr())
            || self.format < 0
        {
            return Err(EINVAL);
        }
        if align > 0 && (!(align as usize).is_power_of_two() || align > 4096) {
            return Err(EINVAL);
        }
        if self.width <= 0 || self.height <= 0 {
            return self.allocate_audio(align);
        }
        let align = if align <= 0 {
            DEFAULT_ALIGN
        } else {
            align as usize
        };
        if self.hardware() {
            return Err(ENOSYS);
        }
        check_size(self.width as u32, self.height as u32)?;
        let strides = self.video_strides(align)?;
        let padded = (self.height as usize).next_multiple_of(32);
        let sizes = video_sizes(self.format, padded as i32, strides)?;
        let padding = DEFAULT_ALIGN.max(align);
        let mut size = 4 * (padding + align);
        for n in sizes {
            size = size.checked_add(n).ok_or(ENOMEM)?;
        }
        if size > crate::limits::memory_bytes() / 2 || size > i32::MAX as usize {
            return Err(ENOMEM);
        }
        let owner = av_buffer_allocz(size);
        if owner.is_null() {
            return Err(ENOMEM);
        }
        self.buf[0] = owner;
        self.data = [null_mut(); 8];
        self.linesize = [0; 8];
        self.linesize[..4].copy_from_slice(&strides);
        // SAFETY: 分配总量包含各平面实际字节、四段间隔和四段对齐余量。
        // 以对齐后的首地址计算平面偏移，单独对齐各地址不会越过分配尾部。
        unsafe {
            let ptr = (*owner).data;
            let base = ptr.add(ptr.align_offset(align));
            let mut offset = 0;
            for (i, n) in sizes.into_iter().enumerate() {
                if n != 0 {
                    let start = base.add(offset + i * padding);
                    self.data[i] = start.add(start.align_offset(align));
                }
                offset += n;
            }
        }
        self.extended_data = self.data.as_mut_ptr();
        Ok(())
    }

    unsafe fn covers(&self, data: *mut u8, bytes: usize) -> Result<bool, i32> {
        if data.is_null() || crate::gpu::is_surface(data) || bytes > crate::limits::memory_bytes() {
            return Ok(false);
        }
        // 非引用帧由调用方保证缓冲容量。只要有引用，完整平面必须位于其中一个引用内部。
        if self.buf[0].is_null() {
            return Ok(true);
        }
        // SAFETY: 当前帧持有所检查的缓冲引用，不解引用像素地址。
        unsafe {
            for &p in self.buf.iter().chain(self.extra_refs()?) {
                if let Some(buf) = p.as_ref()
                    && buf.covers(data.addr(), bytes)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    unsafe fn stride(&self, i: usize, shape: Plane) -> Result<isize, i32> {
        let stride = if shape.fixed {
            0
        } else {
            self.linesize[i] as isize
        };
        if shape.rows == 0
            || self.data[i].is_null()
            || (!shape.fixed && stride.unsigned_abs() < shape.bytes)
        {
            return Err(EINVAL);
        }
        let gap = stride
            .unsigned_abs()
            .checked_mul(shape.rows - 1)
            .ok_or(EINVAL)?;
        let bytes = gap.checked_add(shape.bytes).ok_or(EINVAL)?;
        let start = if stride < 0 {
            self.data[i].wrapping_sub(gap)
        } else {
            self.data[i]
        };
        // SAFETY: 调用方持有整个帧和引用，在逐行读取之前先校验平面总跨度。
        if !unsafe { self.covers(start, bytes)? } {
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
            // SAFETY: 帧及平面引用在整个转换期间有效。
            let stride = unsafe { self.stride(i, p)? };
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
                    .all(|&b| b.is_null() || av_buffer_is_writable(b) != 0)
                && f.extra_refs()
                    .is_ok_and(|refs| refs.iter().all(|&b| av_buffer_is_writable(b) != 0)),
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
        let Ok(count) = f.plane_count() else {
            return null_mut();
        };
        if plane as usize >= count
            || f.extended_data.is_null()
            || (count > 8 && ptr::eq(f.extended_data, f.data.as_ptr()))
        {
            return null_mut();
        }
        let data = *f.extended_data.add(plane as usize);
        if data.is_null() {
            return null_mut();
        }
        for &buf in f.buf.iter().chain(f.extra_refs().unwrap_or(&[])) {
            if let Some(b) = buf.as_ref()
                && b.covers(data.addr(), 1)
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
        if d.format != s.format || d.format < 0 {
            return EINVAL;
        }
        if d.width <= 0 || d.height <= 0 {
            return planar::copy_audio(d, s).err().unwrap_or(0);
        }
        if s.width <= 0 || s.height <= 0 || d.width < s.width || d.height < s.height {
            return EINVAL;
        }
        let shapes = match s.planes() {
            Ok(p) => p,
            Err(e) => return e,
        };
        // 所有平面（包括调色板）都通过范围检查后才开始写入目标。
        let mut strides = [(0, 0); 4];
        for (i, p) in shapes
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, p)| p.bytes > 0)
        {
            let (Ok(a), Ok(b)) = (s.stride(i, p), d.stride(i, p)) else {
                return EINVAL;
            };
            strides[i] = (a, b);
        }
        for (i, p) in shapes.into_iter().enumerate().filter(|(_, p)| p.bytes > 0) {
            let (a, b) = strides[i];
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
        // 先合并到独立字典。源键覆盖同名目标键，保留目标的其他键。
        let mut result = crate::dict::av_dict_copy(&mut metadata, d.metadata.cast(), 0);
        if result >= 0 {
            result = crate::dict::av_dict_copy(&mut metadata, s.metadata.cast(), 0);
        }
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
        queues::pools::av_refstruct_replace(&mut d.private_ref, s.private_ref);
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
        if hardware && (deep || s.format != 117 || s.buf[0].is_null()) {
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
            if ret == 0 {
                ret = d.ref_extra(s).err().unwrap_or(0);
            }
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
    if dst.is_null() || src.is_null() || ptr::eq(dst, src) {
        return EINVAL;
    }
    // SAFETY: 允许仅有属性、尚无数据的源帧。失败时目标回到空帧状态。
    unsafe {
        let s = &*src;
        let code = (|| -> Result<(), i32> {
            let checked = |code: i32| if code < 0 { Err(code) } else { Ok(()) };
            if s.buf[0].is_null() {
                av_frame_unref(dst);
                if s.data[..4].iter().any(|p| !p.is_null()) {
                    return checked(duplicate(dst, src, false));
                }
            }
            if s.hardware() && (s.format != 117 || s.hw_frames_ctx.is_null()) {
                return Err(ENOSYS);
            }
            if !s.hardware() {
                s.require_host()?;
            }
            let d = &mut *dst;
            d.width = s.width;
            d.height = s.height;
            d.format = s.format;
            d.nb_samples = s.nb_samples;
            checked(crate::convert::layout::av_channel_layout_copy(
                &mut d.ch_layout,
                &s.ch_layout,
            ))?;
            frame_side::av_frame_side_data_free(&mut d.side_data, &mut d.nb_side_data);
            crate::dict::av_dict_free((&raw mut d.metadata).cast());
            checked(copy_props(d, s, false))?;
            // 连续替换已经共享的引用时只同步切片地址，不再创建新的 AVBufferRef。
            for (slot, &buf) in d.buf.iter_mut().zip(&s.buf) {
                checked(packet::av_buffer_replace(slot, buf))?;
            }
            checked(packet::av_buffer_replace(
                &mut d.hw_frames_ctx,
                s.hw_frames_ctx,
            ))?;
            d.unref_extra();
            d.ref_extra(s)?;
            d.linesize = s.linesize;
            d.data = s.data;
            Ok(())
        })()
        .err()
        .unwrap_or(0);
        if code < 0 {
            av_frame_unref(dst);
        }
        code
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
    fn palette_is_a_fixed_size_plane_and_detaches_on_write() {
        crate::avutil::isolated(|| {
            // SAFETY: 本测试独占两个帧头，指针取自分配成功的帧，调色板覆盖 1024 字节。
            unsafe {
                let mut a = av_frame_alloc();
                assert!(!a.is_null());
                (*a).format = image::av_get_pix_fmt(c"pal8".as_ptr());
                (*a).width = 64;
                (*a).height = 48;
                assert_eq!(av_frame_get_buffer(a, 0), 0);
                let palette = (*a).data[1];
                assert_eq!((*a).linesize[0], 64);
                assert_eq!((*a).linesize[1], 0);
                assert!(!palette.is_null());
                assert_eq!(
                    palette.addr() - (*a).data[0].addr(),
                    64 * 64 + DEFAULT_ALIGN
                );
                assert_eq!(av_frame_get_plane_buffer(a, 1), (*a).buf[0]);
                assert_eq!((*(*a).buf[0]).size, 64 * 64 + 1024 + 8 * DEFAULT_ALIGN);
                *(*a).data[0] = 7;
                *palette.add(1023) = 42;

                let mut b = av_frame_clone(a);
                assert!(!b.is_null());
                assert_eq!((*b).data[1], palette);
                assert_eq!(av_frame_make_writable(b), 0);
                assert_ne!((*b).data[1], palette);
                assert_eq!(*(*b).data[1].add(1023), 42);
                *(*b).data[0] = 13;
                *(*b).data[1].add(1023) = 66;
                assert_eq!(*palette.add(1023), 42);

                // 调色板即使只缺一个字节也应拒绝复制，不能先写入索引平面。
                let owner = &*(*a).buf[0];
                (*a).data[1] = owner.data.add(owner.size - 1023);
                assert_eq!(av_frame_copy(b, a), EINVAL);
                assert_eq!(*(*b).data[0], 13);
                (*a).data[1] = palette;
                assert_eq!(av_frame_copy(b, a), 0);
                assert_eq!(*(*b).data[0], 7);
                assert_eq!(*(*b).data[1].add(1023), 42);
                av_frame_free(&mut b);
                av_frame_free(&mut a);
            }
        });
    }

    #[test]
    fn odd_video_planes_use_component_geometry() {
        crate::avutil::isolated(|| {
            for (name, bytes, rows) in [
                (c"monow", [3, 0, 0, 0], [9, 0, 0, 0]),
                (c"monob", [3, 0, 0, 0], [9, 0, 0, 0]),
                (c"yuv410p", [17, 5, 5, 0], [9, 3, 3, 0]),
                (c"nv24", [17, 34, 0, 0], [9, 9, 0, 0]),
                (c"p010le", [34, 36, 0, 0], [9, 5, 0, 0]),
                (c"yuva420p10be", [34, 18, 18, 34], [9, 5, 5, 9]),
                (c"rgb48be", [102, 0, 0, 0], [9, 0, 0, 0]),
            ] {
                // SAFETY: 使用静态格式名称和测试独占的有效帧，释放前检查各平面引用。
                unsafe {
                    let mut f = av_frame_alloc();
                    assert!(!f.is_null());
                    (*f).width = 17;
                    (*f).height = 9;
                    (*f).format = image::av_get_pix_fmt(name.as_ptr());
                    assert_eq!(av_frame_get_buffer(f, 1), 0);
                    let shapes = (*f).planes().unwrap();
                    assert_eq!(shapes.map(|p| p.bytes), bytes);
                    assert_eq!(shapes.map(|p| p.rows), rows);
                    for (i, p) in shapes.into_iter().enumerate() {
                        assert_eq!((*f).linesize[i] as usize, p.bytes);
                        if p.rows > 0 {
                            assert_eq!((*f).stride(i, p).unwrap() as usize, p.bytes);
                            assert_eq!(av_frame_get_plane_buffer(f, i as i32), (*f).buf[0]);
                        } else {
                            assert!((*f).data[i].is_null());
                        }
                    }
                    av_frame_free(&mut f);
                }
            }
        });
    }

    #[test]
    fn explicit_video_stride_is_checked_before_allocating() {
        crate::avutil::isolated(|| {
            // SAFETY: 测试独占一个空帧，分配失败后不读取任何像素。
            unsafe {
                let mut f = av_frame_alloc();
                assert!(!f.is_null());
                (*f).width = 17;
                (*f).height = 9;
                (*f).format = image::av_get_pix_fmt(c"nv12".as_ptr());
                (*f).linesize[0] = 32;
                (*f).linesize[1] = 17;
                assert_eq!(av_frame_get_buffer(f, 32), EINVAL);
                assert!((*f).buf[0].is_null());
                (*f).linesize[1] = 18;
                assert_eq!(av_frame_get_buffer(f, 32), 0);
                assert_eq!((*f).linesize[1], 18);
                av_frame_free(&mut f);
            }
        });
    }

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

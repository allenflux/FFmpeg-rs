// SPDX-License-Identifier: LGPL-2.1-or-later
//! FFmpeg 9.1.git 像素格式目录、软件平面布局及图像操作。
//! 描述表同时驱动尺寸检查、平面布局、色彩填充和缩放，避免各接口对奇数尺寸解释不同。
use super::*;

mod catalog;
use catalog::FORMATS;
pub(crate) const COUNT: usize = FORMATS.len();
const PAL: u64 = 1 << 1;
const BITSTREAM: u64 = 1 << 2;
const HW: u64 = 1 << 3;
pub(super) const RGB: u64 = 1 << 5;
const ALPHA: u64 = 1 << 7;

#[derive(Clone, Copy)]
#[repr(C)]
pub(super) struct Component {
    pub plane: i32,
    pub step: i32,
    pub offset: i32,
    pub(super) shift: i32,
    pub(super) depth: i32,
}

#[repr(C)]
pub(super) struct Descriptor {
    name: *const c_char,
    pub count: u8,
    pub sx: u8,
    pub sy: u8,
    pub flags: u64,
    pub comp: [Component; 4],
    alias: *const c_char,
}
// SAFETY: FORMAT 中的指针只有静态只读 C 字符串和空指针。
unsafe impl Sync for Descriptor {}

const fn component([plane, step, offset, shift, depth]: [i32; 5]) -> Component {
    Component {
        plane,
        step,
        offset,
        shift,
        depth,
    }
}

const fn entry(
    name: *const c_char,
    count: u8,
    sx: u8,
    sy: u8,
    flags: u64,
    c: [[i32; 5]; 4],
    alias: *const c_char,
) -> Descriptor {
    Descriptor {
        name,
        count,
        sx,
        sy,
        flags,
        comp: [
            component(c[0]),
            component(c[1]),
            component(c[2]),
            component(c[3]),
        ],
        alias,
    }
}

pub(super) fn format_info(id: i32) -> Option<&'static Descriptor> {
    FORMATS.get(id as usize)
}

/// 缩放、颜色填充和逐像素读写仍需显式支持。查询描述和复制平面不代表支持转换。
pub(super) fn descriptor(id: i32) -> Option<&'static Descriptor> {
    if matches!(id,0|2..=8|12..=14|23..=28|31..=33|71|111) {
        format_info(id)
    } else {
        None
    }
}
fn known(p: *const Descriptor) -> Option<&'static Descriptor> {
    FORMATS.iter().find(|d| ptr::eq(*d, p))
}
pub(super) fn ceil(value: i32, shift: u8) -> i32 {
    (value >> shift) + i32::from(value & ((1 << shift) - 1) != 0)
}
impl Descriptor {
    pub fn planes(&self) -> usize {
        self.comp[..self.count as usize]
            .iter()
            .map(|c| c.plane as usize + 1)
            .max()
            .unwrap_or(0)
    }
    fn steps(&self) -> ([i32; 4], [i32; 4]) {
        let mut steps = [0; 4];
        let mut idx = [0; 4];
        for (i, c) in self.comp.iter().enumerate() {
            let p = c.plane as usize;
            if c.step > steps[p] {
                steps[p] = c.step;
                idx[p] = i as i32;
            }
        }
        (steps, idx)
    }
    pub fn height(&self, h: i32, p: usize) -> i32 {
        if matches!(p, 1 | 2) {
            ceil(h, self.sy)
        } else {
            h
        }
    }
    pub fn lines(&self, w: i32, unit: i32) -> Option<[i32; 4]> {
        if w < 0 || self.flags & HW != 0 {
            return None;
        }
        let (mut steps, index) = self.steps();
        for (p, s) in steps.iter_mut().enumerate() {
            let width = if matches!(index[p], 1 | 2) {
                ceil(w, self.sx)
            } else {
                w
            };
            let n = s.checked_mul(width)?;
            *s = align(
                if self.flags & BITSTREAM != 0 {
                    ceil(n, 3)
                } else {
                    n
                },
                unit,
            )?;
        }
        Some(steps)
    }
    pub(super) fn sizes(&self, h: i32, lines: [isize; 4]) -> Option<[usize; 4]> {
        if h <= 0 || self.flags & HW != 0 {
            return None;
        }
        let mut sizes = [0; 4];
        for p in 0..self.planes() {
            sizes[p] = usize::try_from(lines[p])
                .ok()?
                .checked_mul(self.height(h, p) as usize)?;
        }
        if self.flags & PAL != 0 {
            sizes[1] = 1024;
        }
        Some(sizes)
    }
    fn bits(&self) -> i32 {
        let shift = self.sx + self.sy;
        self.comp[..self.count as usize]
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if matches!(i, 1 | 2) {
                    c.depth
                } else {
                    c.depth << shift
                }
            })
            .sum::<i32>()
            >> shift
    }
    fn padded_bits(&self) -> i32 {
        let shift = self.sx + self.sy;
        let mut steps = [0; 4];
        for (i, c) in self.comp[..self.count as usize].iter().enumerate() {
            steps[c.plane as usize] = if matches!(i, 1 | 2) {
                c.step
            } else {
                c.step << shift
            };
        }
        let unit = if self.flags & BITSTREAM != 0 { 1 } else { 8 };
        (steps.iter().sum::<i32>() * unit) >> shift
    }
    pub(super) fn name(&self) -> &CStr {
        // SAFETY: 名称来自上面的静态 C 字符串常量。
        unsafe { CStr::from_ptr(self.name) }
    }
}

#[unsafe(no_mangle)]
extern "C" fn av_pix_fmt_desc_get(fmt: i32) -> *const Descriptor {
    format_info(fmt).map_or(null(), ptr::from_ref)
}
#[unsafe(no_mangle)]
extern "C" fn av_pix_fmt_desc_get_id(desc: *const Descriptor) -> i32 {
    FORMATS
        .iter()
        .position(|d| ptr::eq(d, desc))
        .map_or(-1, |id| id as i32)
}
#[unsafe(no_mangle)]
extern "C" fn av_pix_fmt_desc_next(prev: *const Descriptor) -> *const Descriptor {
    let i = if prev.is_null() {
        0
    } else if let Some(i) = FORMATS.iter().position(|d| ptr::eq(d, prev)) {
        i + 1
    } else {
        return null();
    };
    FORMATS.get(i).map_or(null(), ptr::from_ref)
}
#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_get_pix_fmt_name(fmt: i32) -> *const c_char {
    format_info(fmt).map_or(null(), |d| d.name)
}
fn named(name: &[u8]) -> Option<usize> {
    FORMATS.iter().position(|d| {
        if d.name().to_bytes() == name {
            return true;
        }
        if d.alias.is_null() {
            return false;
        }
        // SAFETY: 别名来自只读描述符表，并以零结尾。
        unsafe { CStr::from_ptr(d.alias) }
            .to_bytes()
            .split(|&c| c == b',')
            .any(|s| s.eq_ignore_ascii_case(name))
    })
}
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_get_pix_fmt(name: *const c_char) -> i32 {
    if name.is_null() {
        return -1;
    }
    // SAFETY: 非空名称由调用方保证以零结尾。
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    let little = cfg!(target_endian = "little");
    let name = match name {
        b"rgb32" => {
            if little {
                &b"bgra"[..]
            } else {
                &b"argb"[..]
            }
        }
        b"bgr32" => {
            if little {
                &b"rgba"[..]
            } else {
                &b"abgr"[..]
            }
        }
        _ => name,
    };
    named(name)
        .or_else(|| {
            if name.len() > 29 {
                return None;
            }
            let mut buf = [0; 31];
            let n = name.len();
            buf[..n].copy_from_slice(name);
            buf[n..n + 2].copy_from_slice(if little { b"le" } else { b"be" });
            named(&buf[..n + 2])
        })
        .map_or(-1, |i| i as i32)
}
#[unsafe(no_mangle)]
extern "C" fn av_get_bits_per_pixel(d: *const Descriptor) -> i32 {
    known(d).map_or(0, Descriptor::bits)
}
#[unsafe(no_mangle)]
extern "C" fn av_get_padded_bits_per_pixel(d: *const Descriptor) -> i32 {
    known(d).map_or(0, Descriptor::padded_bits)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_get_pix_fmt_string(buf: *mut c_char, size: i32, fmt: i32) -> *mut c_char {
    let text = if fmt < 0 {
        "name nb_components nb_bits".to_owned()
    } else if let Some(d) = format_info(fmt) {
        format!(
            "{:<11} {:7} {:10}",
            d.name().to_string_lossy(),
            d.count,
            d.bits()
        )
    } else {
        return buf;
    };
    // SAFETY: 缓冲区大小由调用方给出。
    unsafe {
        print(buf, size.max(0) as usize, &text);
    }
    buf
}

#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_pix_fmt_count_planes(fmt: i32) -> i32 {
    format_info(fmt).map_or(EINVAL, |d| d.planes() as i32)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_pix_fmt_get_chroma_sub_sample(fmt: i32, sx: *mut i32, sy: *mut i32) -> i32 {
    let Some(d) = format_info(fmt) else {
        return if cfg!(target_os = "macos") { -78 } else { -38 };
    };
    if sx.is_null() || sy.is_null() {
        return EINVAL;
    }
    // SAFETY: 两个输出各自指向一个可写整数。
    unsafe {
        sx.write(d.sx.into());
        sy.write(d.sy.into());
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_image_fill_max_pixsteps(
    steps: *mut i32,
    idx: *mut i32,
    desc: *const Descriptor,
) {
    let Some(d) = known(desc) else {
        return;
    };
    let (s, i) = d.steps();
    // SAFETY: 两个非空输出都可容纳四个整数。
    unsafe {
        if !steps.is_null() {
            ptr::copy_nonoverlapping(s.as_ptr(), steps, 4);
        }
        if !idx.is_null() {
            ptr::copy_nonoverlapping(i.as_ptr(), idx, 4);
        }
    }
}

#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_image_get_linesize(fmt: i32, w: i32, plane: i32) -> i32 {
    format_info(fmt)
        .and_then(|d| d.lines(w, 1))
        .and_then(|lines| lines.get(plane as usize).copied())
        .unwrap_or(EINVAL)
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_image_fill_linesizes(lines: *mut i32, fmt: i32, w: i32) -> i32 {
    if lines.is_null() {
        return EINVAL;
    }
    let result = format_info(fmt).and_then(|d| d.lines(w, 1));
    // SAFETY: 头文件约定输出包含四个行距，失败时清零。
    unsafe {
        lines.cast::<[i32; 4]>().write(result.unwrap_or_default());
    }
    if result.is_some() { 0 } else { EINVAL }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_image_fill_plane_sizes(
    sizes: *mut usize,
    fmt: i32,
    h: i32,
    lines: *const isize,
) -> i32 {
    if sizes.is_null() || lines.is_null() {
        return EINVAL;
    }
    // SAFETY: 头文件约定行距与尺寸数组均含四个条目。
    unsafe {
        let result = format_info(fmt).and_then(|d| d.sizes(h, lines.cast::<[isize; 4]>().read()));
        sizes.cast::<[usize; 4]>().write(result.unwrap_or_default());
        if result.is_some() { 0 } else { EINVAL }
    }
}

/// 回调需要能按 AVClass 找到日志级别偏移和父上下文。
#[repr(C)]
struct ImageLog {
    class: *const Class,
    offset: i32,
    parent: *mut c_void,
}
extern "C" fn image_name(_: *const c_void) -> *const c_char {
    c"IMGUTILS".as_ptr()
}
static IMAGE_CLASS: Class = Class {
    log: std::mem::offset_of!(ImageLog, offset) as i32,
    parent: std::mem::offset_of!(ImageLog, parent) as i32,
    ..class(c"IMGUTILS", 0, image_name)
};

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_image_check_size2(
    w: u32,
    h: u32,
    max: i64,
    fmt: i32,
    offset: i32,
    parent: *mut c_void,
) -> i32 {
    let mut info = ImageLog {
        class: &IMAGE_CLASS,
        offset,
        parent,
    };
    let ctx = ptr::from_mut(&mut info).cast();
    let step = av_image_get_linesize(fmt, w as i32, 0);
    let stride = if step <= 0 {
        8 * i64::from(w)
    } else {
        i64::from(step)
    } + 1024;
    if w == 0
        || h == 0
        || w > i32::MAX as u32
        || h > i32::MAX as u32
        || stride >= i64::from(i32::MAX)
        || stride * (i64::from(h) + 128) >= i64::from(i32::MAX)
    {
        // SAFETY: 日志和调用方提供的可选父上下文在回调期间有效，格式对应两个无符号数。
        unsafe {
            crate::utility::log::av_log(ctx, 16, c"Picture size %ux%u is invalid\n".as_ptr(), w, h);
        }
        return EINVAL;
    }
    if i64::from(w) * i64::from(h) > max {
        // SAFETY: 同上，最后一个参数按有符号 64 位整数传递。
        unsafe {
            crate::utility::log::av_log(ctx, 16,
                c"Picture size %ux%u exceeds specified max pixel count %lld, see the documentation if you wish to increase it\n".as_ptr(), w, h, max);
        }
        return EINVAL;
    }
    0
}
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_image_check_size(
    w: u32,
    h: u32,
    log: i32,
    ctx: *mut c_void,
) -> i32 {
    // SAFETY: 原样传递调用方保证有效的可选父上下文。
    unsafe { av_image_check_size2(w, h, i64::MAX, -1, log, ctx) }
}
#[unsafe(no_mangle)]
extern "C" fn av_image_check_sar(w: u32, h: u32, r: crate::AVRational) -> i32 {
    if r.num < 0 || r.den <= 0 {
        return EINVAL;
    }
    if r.num == 0 || r.num == r.den {
        return 0;
    }
    let fits = if r.num < r.den {
        i64::from(w) * i64::from(r.num) >= i64::from(r.den)
    } else {
        i64::from(h) * i64::from(r.den) >= i64::from(r.num)
    };
    if fits { 0 } else { EINVAL }
}

struct Layout {
    lines: [i32; 4],
    sizes: [usize; 4],
    total: i32,
}
impl Layout {
    fn new(fmt: i32, w: i32, h: i32, unit: i32) -> Option<Self> {
        // SAFETY: 这里不使用父上下文。
        if unsafe { av_image_check_size(w as u32, h as u32, 0, null_mut()) } < 0 {
            return None;
        }
        Self::from_lines(fmt, h, format_info(fmt)?.lines(w, unit)?)
    }
    fn from_lines(fmt: i32, h: i32, lines: [i32; 4]) -> Option<Self> {
        let sizes = format_info(fmt)?.sizes(h, lines.map(|v| v as isize))?;
        let total = sizes.iter().try_fold(0i32, |sum, &value| {
            sum.checked_add(i32::try_from(value).ok()?)
        })?;
        Some(Self {
            lines,
            sizes,
            total,
        })
    }
    fn pointers(&self, buf: *mut u8) -> [*mut u8; 4] {
        let mut offset = 0;
        self.sizes.map(|size| {
            let p = if buf.is_null() || size == 0 {
                null_mut()
            } else {
                buf.wrapping_add(offset)
            };
            offset += size;
            p
        })
    }
    unsafe fn export(&self, data: *mut *mut u8, lines: *mut i32, buf: *mut u8) -> i32 {
        // SAFETY: 调用方为 data 和非空 lines 各提供四个条目。
        unsafe {
            data.cast::<[*mut u8; 4]>().write(self.pointers(buf));
            if !lines.is_null() {
                lines.cast::<[i32; 4]>().write(self.lines);
            }
        }
        self.total
    }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_image_fill_pointers(
    data: *mut *mut u8,
    fmt: i32,
    h: i32,
    buf: *mut u8,
    lines: *const i32,
) -> i32 {
    if data.is_null() || lines.is_null() {
        return EINVAL;
    }
    // SAFETY: 输入行距和输出指针各含四个条目。
    unsafe {
        let Some(layout) = Layout::from_lines(fmt, h, lines.cast::<[i32; 4]>().read()) else {
            return EINVAL;
        };
        layout.export(data, null_mut(), buf)
    }
}

#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_image_get_buffer_size(fmt: i32, w: i32, h: i32, unit: i32) -> i32 {
    Layout::new(fmt, w, h, unit).map_or(EINVAL, |l| l.total)
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_image_fill_arrays(
    data: *mut *mut u8,
    lines: *mut i32,
    buf: *const u8,
    fmt: i32,
    w: i32,
    h: i32,
    unit: i32,
) -> i32 {
    if data.is_null() || lines.is_null() {
        return EINVAL;
    }
    let Some(layout) = Layout::new(fmt, w, h, unit) else {
        return EINVAL;
    };
    // SAFETY: 调用方提供两个四元素数组，空 buf 时只计算尺寸和行距。
    unsafe { layout.export(data, lines, buf.cast_mut()) }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_image_alloc(
    data: *mut *mut u8,
    lines: *mut i32,
    w: i32,
    h: i32,
    fmt: i32,
    unit: i32,
) -> i32 {
    if data.is_null() || lines.is_null() {
        return EINVAL;
    }
    // 原接口在大对齐时先按 8 像素取整，再分别按字节对齐每个平面。
    let w = if unit > 7 {
        align(w, 8).unwrap_or(0)
    } else {
        w
    };
    let Some(layout) = Layout::new(fmt, w, h, unit) else {
        return EINVAL;
    };
    if format_info(fmt).is_some_and(|d| d.flags & PAL != 0) && unit < 4 {
        return EINVAL;
    }
    let buf = av_mallocz(layout.total as usize + unit as usize);
    if buf.is_null() {
        return ENOMEM;
    }
    // SAFETY: 两个数组各含四个条目，缓冲区所有权交给 data[0]。
    unsafe { layout.export(data, lines, buf.cast()) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_image_copy_plane_uc_from(
    dst: *mut u8,
    ds: isize,
    src: *const u8,
    ss: isize,
    width: isize,
    h: i32,
) {
    if src.is_null()
        || dst.is_null()
        || width <= 0
        || h <= 0
        || ss.unsigned_abs() < width as usize
        || ds.unsigned_abs() < width as usize
        || ss.checked_mul((h - 1) as isize).is_none()
        || ds.checked_mul((h - 1) as isize).is_none()
    {
        return;
    }
    for row in 0..h as isize {
        // SAFETY: 负行距的传入地址位于逻辑首行。两平面的有效范围由调用方保证。
        unsafe {
            ptr::copy(src.offset(row * ss), dst.offset(row * ds), width as usize);
        }
    }
}
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_image_copy_plane(
    dst: *mut u8,
    ds: i32,
    src: *const u8,
    ss: i32,
    width: i32,
    h: i32,
) {
    // SAFETY: 参数与宽行距版本一致，只扩展整数类型。
    unsafe {
        av_image_copy_plane_uc_from(dst, ds as isize, src, ss as isize, width as isize, h);
    }
}

unsafe fn copy<T: Copy + Into<i64>>(
    dst: *const *mut u8,
    ds: *const T,
    src: *const *const u8,
    ss: *const T,
    fmt: i32,
    w: i32,
    h: i32,
) -> bool {
    let Some(d) = format_info(fmt) else {
        return false;
    };
    let Some(widths) = d.lines(w, 1) else {
        return false;
    };
    if dst.is_null() || src.is_null() || ds.is_null() || ss.is_null() || h <= 0 {
        return false;
    }
    // SAFETY: 只读取格式对应的平面。行距有符号，调用方保证每个平面有足够行。
    unsafe {
        for (p, &width) in widths.iter().enumerate().take(d.planes()) {
            let s = (*ss.add(p)).into() as isize;
            let t = (*ds.add(p)).into() as isize;
            if s.unsigned_abs() < width as usize
                || t.unsigned_abs() < width as usize
                || (*src.add(p)).is_null()
                || (*dst.add(p)).is_null()
            {
                return false;
            }
            av_image_copy_plane_uc_from(
                *dst.add(p),
                t,
                *src.add(p),
                s,
                width as isize,
                d.height(h, p),
            );
        }
        if d.flags & PAL != 0 {
            let palette = *src.add(1);
            let out = *dst.add(1);
            if palette.is_null() || out.is_null() {
                return false;
            }
            ptr::copy(palette, out, 1024);
        }
    }
    true
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_image_copy(
    dst: *const *mut u8,
    ds: *const i32,
    src: *const *const u8,
    ss: *const i32,
    fmt: i32,
    w: i32,
    h: i32,
) {
    // SAFETY: 两个平面表及行距由调用方按格式提供。
    unsafe {
        copy(dst, ds, src, ss, fmt, w, h);
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_image_copy_uc_from(
    dst: *const *mut u8,
    ds: *const isize,
    src: *const *const u8,
    ss: *const isize,
    fmt: i32,
    w: i32,
    h: i32,
) {
    // SAFETY: ptrdiff_t 与相同位宽的有符号整数具有相同表示。
    #[cfg(target_pointer_width = "64")]
    unsafe {
        copy(dst, ds.cast::<i64>(), src, ss.cast::<i64>(), fmt, w, h);
    }
    #[cfg(target_pointer_width = "32")]
    // SAFETY: 32 位平台的 ptrdiff_t 与 i32 的表示相同。
    unsafe {
        copy(dst, ds.cast::<i32>(), src, ss.cast::<i32>(), fmt, w, h);
    }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_image_copy_to_buffer(
    dst: *mut u8,
    size: i32,
    src: *const *const u8,
    ss: *const i32,
    fmt: i32,
    w: i32,
    h: i32,
    unit: i32,
) -> i32 {
    let Some(layout) = Layout::new(fmt, w, h, unit) else {
        return EINVAL;
    };
    if dst.is_null() || size < layout.total {
        return EINVAL;
    }
    let planes = layout.pointers(dst);
    // SAFETY: 连续目标已校验容量，输入各平面由调用方提供。
    if unsafe { copy(planes.as_ptr(), layout.lines.as_ptr(), src, ss, fmt, w, h) } {
        layout.total
    } else {
        EINVAL
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_image_fill_color(
    dst: *const *mut u8,
    lines: *const isize,
    fmt: i32,
    colors: *const u32,
    w: i32,
    h: i32,
    _flags: i32,
) -> i32 {
    let Some(d) = descriptor(fmt) else {
        return EINVAL;
    };
    if dst.is_null() {
        return 0;
    }
    if colors.is_null() || lines.is_null() || w <= 0 || h <= 0 {
        return EINVAL;
    }
    let Some(widths) = d.lines(w, 1) else {
        return EINVAL;
    };
    // SAFETY: 每个分量按描述符给出的平面、偏移及步长定位，只在有效行宽内写入。
    unsafe {
        for (i, c) in d.comp.iter().enumerate().take(d.count as usize) {
            let p = c.plane as usize;
            let line = *lines.add(p);
            let data = *dst.add(p);
            let rows = d.height(h, p) as isize;
            if data.is_null()
                || line.unsigned_abs() < widths[p] as usize
                || line.checked_mul(rows - 1).is_none()
            {
                return EINVAL;
            }
            let value = *colors.add(i) as u8;
            for y in 0..rows {
                let row = data.offset(y * line);
                for x in (c.offset as usize..widths[p] as usize).step_by(c.step as usize) {
                    row.add(x).write(value);
                }
            }
        }
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_image_fill_black(
    dst: *const *mut u8,
    lines: *const isize,
    fmt: i32,
    range: i32,
    w: i32,
    h: i32,
) -> i32 {
    let Some(d) = descriptor(fmt) else {
        return EINVAL;
    };
    let color = if d.flags & RGB != 0 {
        [0, 0, 0, 255]
    } else {
        [if range == 2 { 0 } else { 16 }, 128, 128, 255]
    };
    // SAFETY: 使用四个分量的局部颜色表，其余参数与调用方传入的一致。
    unsafe { av_image_fill_color(dst, lines, fmt, color.as_ptr(), w, h, 0) }
}

// 与原版 8 位格式的打分规则一致。完全相同的格式优先，然后按色度、色彩空间及透明度的损失排序。
fn format_score(dst: i32, src: i32, mask: i32) -> (i32, i32) {
    let (Some(d), Some(s)) = (descriptor(dst), descriptor(src)) else {
        return (-4, -4);
    };
    if dst == src {
        return (i32::MAX, 0);
    }
    let mut score = i32::MAX - 1;
    let mut loss = 0;
    for (to, from) in [(d.sx, s.sx), (d.sy, s.sy)] {
        if to > from && mask & 1 != 0 {
            loss |= 1;
            score -= 256 << to;
        }
        if to < from && mask & 64 != 0 {
            loss |= 64;
            score -= 1 << (from - to);
        }
    }
    if (d.sx, d.sy) == (1, 1) {
        if (s.sx, s.sy) == (0, 0) && mask & 1 != 0 {
            score += 512;
        }
        if (s.sx, s.sy) == (2, 2) && mask & 64 != 0 {
            score += 4;
        }
    }
    let color = |id: i32, desc: &Descriptor| {
        if desc.flags & RGB != 0 {
            1
        } else if id == 8 {
            2
        } else if matches!(id, 12..=14 | 32) {
            3
        } else {
            0
        }
    };
    let (dc, sc) = (color(dst, d), color(src, s));
    if mask & 4 != 0 && dc != sc && !matches!((dc, sc), (1, 2) | (3, 0 | 2)) {
        loss |= 4;
        score -= i32::from(d.count.min(s.count)) * 512;
    }
    if dst == 8 && mask & 32 != 0 {
        loss |= 32;
        score -= 131072;
    }
    if s.flags & ALPHA != 0 && d.flags & ALPHA == 0 && mask & 8 != 0 {
        loss |= 8;
        score -= 65536;
    }
    (score, loss)
}
#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_get_pix_fmt_loss(dst: i32, src: i32, alpha: i32) -> i32 {
    format_score(dst, src, if alpha == 0 { !8 } else { !0 }).1
}
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_find_best_pix_fmt_of_2(
    a: i32,
    b: i32,
    src: i32,
    alpha: i32,
    loss: *mut i32,
) -> i32 {
    // SAFETY: 非空的 loss 是调用方提供的可读写整数。
    let mask = !unsafe { loss.as_ref().copied() }.unwrap_or(0) & if alpha == 0 { !8 } else { !0 };
    let rank = |id| {
        descriptor(id).map(|d| {
            (
                format_score(id, src, mask).0,
                -d.bits(),
                -i32::from(d.count),
            )
        })
    };
    let best = if descriptor(a).is_none() || rank(b) > rank(a) {
        b
    } else {
        a
    };
    // SAFETY: 输出仅覆盖一个可选的整数位置。
    if let Some(out) = unsafe { loss.as_mut() } {
        *out = av_get_pix_fmt_loss(best, src, alpha)
    }
    best
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_read_image_line2(
    dst: *mut u8,
    data: *const *const u8,
    strides: *const i32,
    desc: *const Descriptor,
    x: i32,
    y: i32,
    c: i32,
    w: i32,
    pal: i32,
    size: i32,
) {
    let Some(d) = descriptor(av_pix_fmt_desc_get_id(desc)) else {
        return;
    };
    if dst.is_null()
        || data.is_null()
        || strides.is_null()
        || x < 0
        || y < 0
        || w <= 0
        || !(0..d.count as i32).contains(&c)
        || !matches!(size, 2 | 4)
    {
        return;
    }
    let part = d.comp[c as usize];
    let p = part.plane as usize;
    // SAFETY: 描述符只引用已登记的 8 位平面，调用方提供可读的一行及 w 个元素的目标空间。
    unsafe {
        let base = *data.add(p);
        if base.is_null() || pal != 0 && (*data.add(1)).is_null() {
            return;
        }
        let addr = base.offset(
            y as isize * *strides.add(p) as isize
                + x as isize * part.step as isize
                + part.offset as isize,
        );
        for i in 0..w as usize {
            let mut value = *addr.add(i * part.step as usize);
            if pal != 0 {
                value = *(*data.add(1)).add(4 * value as usize + c as usize);
            }
            if size == 4 {
                dst.cast::<u32>().add(i).write_unaligned(value.into());
            } else {
                dst.cast::<u16>().add(i).write_unaligned(value.into());
            }
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_read_image_line(
    dst: *mut u8,
    data: *const *const u8,
    strides: *const i32,
    desc: *const Descriptor,
    x: i32,
    y: i32,
    c: i32,
    w: i32,
    pal: i32,
) {
    // SAFETY: 旧版接口的输出固定为每元素两个字节。
    unsafe { av_read_image_line2(dst, data, strides, desc, x, y, c, w, pal, 2) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_write_image_line2(
    src: *const u8,
    data: *const *mut u8,
    strides: *const i32,
    desc: *const Descriptor,
    x: i32,
    y: i32,
    c: i32,
    w: i32,
    size: i32,
) {
    let Some(d) = descriptor(av_pix_fmt_desc_get_id(desc)) else {
        return;
    };
    if src.is_null()
        || data.is_null()
        || strides.is_null()
        || x < 0
        || y < 0
        || w <= 0
        || !(0..d.count as i32).contains(&c)
        || !matches!(size, 2 | 4)
    {
        return;
    }
    let part = d.comp[c as usize];
    let p = part.plane as usize;
    // SAFETY: 输入有 w 个 16 或 32 位元素，调用方提供对应的可写图像行。
    unsafe {
        let base = *data.add(p);
        if base.is_null() {
            return;
        }
        let addr = base.offset(
            y as isize * *strides.add(p) as isize
                + x as isize * part.step as isize
                + part.offset as isize,
        );
        for i in 0..w as usize {
            let v = if size == 4 {
                src.cast::<u32>().add(i).read_unaligned() as u8
            } else {
                src.cast::<u16>().add(i).read_unaligned() as u8
            };
            *addr.add(i * part.step as usize) |= v;
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_write_image_line(
    src: *const u8,
    data: *const *mut u8,
    strides: *const i32,
    desc: *const Descriptor,
    x: i32,
    y: i32,
    c: i32,
    w: i32,
) {
    // SAFETY: 旧版接口的输入固定为每元素两个字节。
    unsafe { av_write_image_line2(src, data, strides, desc, x, y, c, w, 2) }
}

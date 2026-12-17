// SPDX-License-Identifier: LGPL-2.1-or-later
//! FFmpeg 9.1.git 常用 8 位软件像素格式及图像操作。
//! 描述表同时驱动尺寸检查、平面布局、色彩填充和缩放，避免各接口对奇数尺寸解释不同。
use super::*;

const PLANAR: u64 = 1 << 4;
pub(super) const RGB: u64 = 1 << 5;
const ALPHA: u64 = 1 << 7;

#[derive(Clone, Copy)]
#[repr(C)]
pub(super) struct Component {
    pub plane: i32,
    pub step: i32,
    pub offset: i32,
    shift: i32,
    depth: i32,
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

const fn c(plane: i32, step: i32, offset: i32) -> Component {
    Component {
        plane,
        step,
        offset,
        shift: 0,
        depth: if step == 0 { 0 } else { 8 },
    }
}
const Z: Component = c(0, 0, 0);
const fn packed(name: &CStr, n: i32, order: [i32; 4]) -> Descriptor {
    Descriptor {
        name: name.as_ptr(),
        count: n as u8,
        sx: 0,
        sy: 0,
        flags: RGB | if n == 4 { ALPHA } else { 0 },
        comp: [
            c(0, n, order[0]),
            c(0, n, order[1]),
            c(0, n, order[2]),
            if n == 4 { c(0, n, order[3]) } else { Z },
        ],
        alias: null(),
    }
}
const fn yuv(name: &CStr, sx: u8, sy: u8, alpha: bool) -> Descriptor {
    Descriptor {
        name: name.as_ptr(),
        count: if alpha { 4 } else { 3 },
        sx,
        sy,
        flags: PLANAR | if alpha { ALPHA } else { 0 },
        comp: [
            c(0, 1, 0),
            c(1, 1, 0),
            c(2, 1, 0),
            if alpha { c(3, 1, 0) } else { Z },
        ],
        alias: null(),
    }
}
const fn nv(name: &CStr, uv: i32) -> Descriptor {
    Descriptor {
        name: name.as_ptr(),
        count: 3,
        sx: 1,
        sy: 1,
        flags: PLANAR,
        comp: [c(0, 1, 0), c(1, 2, uv), c(1, 2, 1 - uv), Z],
        alias: null(),
    }
}
const fn gbr(name: &CStr, alpha: bool) -> Descriptor {
    Descriptor {
        name: name.as_ptr(),
        count: if alpha { 4 } else { 3 },
        sx: 0,
        sy: 0,
        flags: PLANAR | RGB | if alpha { ALPHA } else { 0 },
        comp: [
            c(2, 1, 0),
            c(0, 1, 0),
            c(1, 1, 0),
            if alpha { c(3, 1, 0) } else { Z },
        ],
        alias: null(),
    }
}

static FORMATS: &[(i32, Descriptor)] = &[
    (0, yuv(c"yuv420p", 1, 1, false)),
    (2, packed(c"rgb24", 3, [0, 1, 2, 0])),
    (3, packed(c"bgr24", 3, [2, 1, 0, 0])),
    (4, yuv(c"yuv422p", 1, 0, false)),
    (5, yuv(c"yuv444p", 0, 0, false)),
    (6, yuv(c"yuv410p", 2, 2, false)),
    (7, yuv(c"yuv411p", 2, 0, false)),
    (
        8,
        Descriptor {
            name: c"gray".as_ptr(),
            count: 1,
            sx: 0,
            sy: 0,
            flags: 0,
            comp: [c(0, 1, 0), Z, Z, Z],
            alias: c"gray8,y8".as_ptr(),
        },
    ),
    (12, yuv(c"yuvj420p", 1, 1, false)),
    (13, yuv(c"yuvj422p", 1, 0, false)),
    (14, yuv(c"yuvj444p", 0, 0, false)),
    (23, nv(c"nv12", 0)),
    (24, nv(c"nv21", 1)),
    (25, packed(c"argb", 4, [1, 2, 3, 0])),
    (26, packed(c"rgba", 4, [0, 1, 2, 3])),
    (27, packed(c"abgr", 4, [3, 2, 1, 0])),
    (28, packed(c"bgra", 4, [2, 1, 0, 3])),
    (31, yuv(c"yuv440p", 0, 1, false)),
    (32, yuv(c"yuvj440p", 0, 1, false)),
    (33, yuv(c"yuva420p", 1, 1, true)),
    (71, gbr(c"gbrp", false)),
    (111, gbr(c"gbrap", true)),
];

pub(super) fn descriptor(id: i32) -> Option<&'static Descriptor> {
    FORMATS
        .iter()
        .find_map(|(fmt, d)| (*fmt == id).then_some(d))
}
fn known(p: *const Descriptor) -> Option<&'static Descriptor> {
    FORMATS.iter().find_map(|(_, d)| ptr::eq(d, p).then_some(d))
}
pub(super) fn ceil(value: i32, shift: u8) -> i32 {
    (value >> shift) + i32::from(value & ((1 << shift) - 1) != 0)
}
impl Descriptor {
    pub fn planes(&self) -> usize {
        self.comp.iter().map(|c| c.plane).max().unwrap_or(0) as usize + 1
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
        if w < 0 {
            return None;
        }
        let (mut steps, _) = self.steps();
        for (p, s) in steps.iter_mut().enumerate() {
            let width = if matches!(p, 1 | 2) {
                ceil(w, self.sx)
            } else {
                w
            };
            *s = align(s.checked_mul(width)?, unit)?;
        }
        Some(steps)
    }
    fn sizes(&self, h: i32, lines: [isize; 4]) -> Option<[usize; 4]> {
        if h <= 0 {
            return None;
        }
        let mut sizes = [0; 4];
        for p in 0..self.planes() {
            sizes[p] = usize::try_from(lines[p])
                .ok()?
                .checked_mul(self.height(h, p) as usize)?;
        }
        Some(sizes)
    }
    fn bits(&self) -> i32 {
        let count = self.count as i32;
        if count < 3 {
            8
        } else {
            (count - 2) * 8 + (16 >> (self.sx + self.sy))
        }
    }
    fn name(&self) -> &CStr {
        // SAFETY: 名称来自上面的静态 C 字符串常量。
        unsafe { CStr::from_ptr(self.name) }
    }
}

#[unsafe(no_mangle)]
extern "C" fn av_pix_fmt_desc_get(fmt: i32) -> *const Descriptor {
    descriptor(fmt).map_or(null(), ptr::from_ref)
}
#[unsafe(no_mangle)]
extern "C" fn av_pix_fmt_desc_get_id(desc: *const Descriptor) -> i32 {
    FORMATS
        .iter()
        .find(|(_, d)| ptr::eq(d, desc))
        .map_or(-1, |(id, _)| *id)
}
#[unsafe(no_mangle)]
extern "C" fn av_pix_fmt_desc_next(prev: *const Descriptor) -> *const Descriptor {
    let i = if prev.is_null() {
        0
    } else if let Some(i) = FORMATS.iter().position(|(_, d)| ptr::eq(d, prev)) {
        i + 1
    } else {
        return null();
    };
    FORMATS.get(i).map_or(null(), |(_, d)| ptr::from_ref(d))
}

#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_get_pix_fmt_name(fmt: i32) -> *const c_char {
    descriptor(fmt).map_or(null(), |d| d.name)
}
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_get_pix_fmt(name: *const c_char) -> i32 {
    if name.is_null() {
        return -1;
    }
    // SAFETY: 非空名称由调用方保证以零结尾。
    let name = unsafe { CStr::from_ptr(name) };
    match name.to_bytes() {
        b"gray8" | b"y8" => 8,
        b"rgb32" => {
            if cfg!(target_endian = "little") {
                28
            } else {
                25
            }
        }
        b"bgr32" => {
            if cfg!(target_endian = "little") {
                26
            } else {
                27
            }
        }
        b"rgb32_1" => {
            if cfg!(target_endian = "little") {
                27
            } else {
                26
            }
        }
        b"bgr32_1" => {
            if cfg!(target_endian = "little") {
                25
            } else {
                28
            }
        }
        _ => FORMATS
            .iter()
            .find(|(_, d)| d.name() == name)
            .map_or(-1, |(id, _)| *id),
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_get_bits_per_pixel(d: *const Descriptor) -> i32 {
    known(d).map_or(0, Descriptor::bits)
}
#[unsafe(no_mangle)]
extern "C" fn av_get_padded_bits_per_pixel(d: *const Descriptor) -> i32 {
    av_get_bits_per_pixel(d)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_get_pix_fmt_string(buf: *mut c_char, size: i32, fmt: i32) -> *mut c_char {
    let text = if fmt < 0 {
        "name nb_components nb_bits".to_owned()
    } else if let Some(d) = descriptor(fmt) {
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
    descriptor(fmt).map_or(EINVAL, |d| d.planes() as i32)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_pix_fmt_get_chroma_sub_sample(fmt: i32, sx: *mut i32, sy: *mut i32) -> i32 {
    let Some(d) = descriptor(fmt) else {
        return EINVAL;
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
    descriptor(fmt)
        .and_then(|d| d.lines(w, 1))
        .and_then(|lines| lines.get(plane as usize).copied())
        .unwrap_or(EINVAL)
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_image_fill_linesizes(lines: *mut i32, fmt: i32, w: i32) -> i32 {
    if lines.is_null() {
        return EINVAL;
    }
    let result = descriptor(fmt).and_then(|d| d.lines(w, 1));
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
        let result = descriptor(fmt).and_then(|d| d.sizes(h, lines.cast::<[isize; 4]>().read()));
        sizes.cast::<[usize; 4]>().write(result.unwrap_or_default());
        if result.is_some() { 0 } else { EINVAL }
    }
}

#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_image_check_size2(
    w: u32,
    h: u32,
    max: i64,
    fmt: i32,
    _log: i32,
    _ctx: *mut c_void,
) -> i32 {
    if w == 0
        || h == 0
        || w > i32::MAX as u32
        || h > i32::MAX as u32
        || i64::from(w) * i64::from(h) > max
    {
        return EINVAL;
    }
    let step = av_image_get_linesize(fmt, w as i32, 0);
    let stride = if step <= 0 {
        8 * i64::from(w)
    } else {
        i64::from(step)
    } + 1024;
    if stride >= i64::from(i32::MAX) || stride * (i64::from(h) + 128) >= i64::from(i32::MAX) {
        EINVAL
    } else {
        0
    }
}
#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_image_check_size(w: u32, h: u32, log: i32, ctx: *mut c_void) -> i32 {
    av_image_check_size2(w, h, i64::MAX, -1, log, ctx)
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
        if av_image_check_size(w as u32, h as u32, 0, null_mut()) < 0 {
            return None;
        }
        Self::from_lines(fmt, h, descriptor(fmt)?.lines(w, unit)?)
    }
    fn from_lines(fmt: i32, h: i32, lines: [i32; 4]) -> Option<Self> {
        let sizes = descriptor(fmt)?.sizes(h, lines.map(|v| v as isize))?;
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
    let Some(d) = descriptor(fmt) else {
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

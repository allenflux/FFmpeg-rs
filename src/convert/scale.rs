// SPDX-License-Identifier: LGPL-2.1-or-later
//! 8 位软件图像缩放。整帧只读写调用方提供的平面，分片输入最多暂存一帧。
//! 颜色变换以 BT.601 为缺省值，支持通过原系数接口选择 BT.709 和 BT.2020 等矩阵。
use super::{image::*, *};
use crate::avformat::decoder::{AvFrame, av_frame_get_buffer};

pub(crate) mod gray;

const DEFAULT: f64 = 123456.;
const BT601: [i32; 4] = [104597, 132201, 25675, 53279];
const BT709: [i32; 4] = [117489, 138438, 13975, 34925];
const BT2020: [i32; 4] = [110013, 140363, 12277, 42626];
const FCC: [i32; 4] = [104448, 132798, 24759, 53109];
const SMPTE: [i32; 4] = [117579, 136230, 16907, 35559];

fn matrix(space: i32) -> &'static [i32; 4] {
    match space {
        1 => &BT709,
        4 => &FCC,
        7 => &SMPTE,
        9 | 10 => &BT2020,
        _ => &BT601,
    }
}
#[unsafe(no_mangle)]
extern "C" fn sws_getCoefficients(space: i32) -> *const i32 {
    matrix(space).as_ptr()
}

#[unsafe(no_mangle)]
extern "C" fn sws_test_format(fmt: i32, _out: i32) -> i32 {
    i32::from(descriptor(fmt).is_some())
}
#[unsafe(no_mangle)]
extern "C" fn sws_isSupportedInput(fmt: i32) -> i32 {
    sws_test_format(fmt, 0)
}
#[unsafe(no_mangle)]
extern "C" fn sws_isSupportedOutput(fmt: i32) -> i32 {
    sws_test_format(fmt, 1)
}
#[unsafe(no_mangle)]
extern "C" fn sws_isSupportedEndiannessConversion(_fmt: i32) -> i32 {
    0
}
#[unsafe(no_mangle)]
extern "C" fn sws_test_hw_format(fmt: i32) -> i32 {
    i32::from(fmt == -1)
}
#[unsafe(no_mangle)]
extern "C" fn sws_test_colorspace(space: i32, _out: i32) -> i32 {
    i32::from(matches!(space,0..=2|4..=7|9))
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SwsOptions {
    class: *const c_void,
    opaque: *mut c_void,
    flags: u32,
    params: [f64; 2],
    threads: i32,
    dither: i32,
    alpha_blend: i32,
    gamma: i32,
    sw: i32,
    sh: i32,
    dw: i32,
    dh: i32,
    sf: i32,
    df: i32,
    src_range: i32,
    dst_range: i32,
    src_v_chr_pos: i32,
    src_h_chr_pos: i32,
    dst_v_chr_pos: i32,
    dst_h_chr_pos: i32,
    intent: i32,
    scaler: i32,
    scaler_sub: i32,
    backends: i32,
}
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<SwsOptions>() == 120);
    assert!(std::mem::offset_of!(SwsOptions, sw) == 56);
    assert!(std::mem::offset_of!(SwsOptions, backends) == 116);
};

impl Default for SwsOptions {
    fn default() -> Self {
        Self {
            class: sws_get_class().cast(),
            opaque: null_mut(),
            flags: 4,
            params: [DEFAULT; 2],
            threads: 1,
            dither: 1,
            alpha_blend: 0,
            gamma: 0,
            sw: 16,
            sh: 16,
            dw: 16,
            dh: 16,
            sf: 0,
            df: 0,
            src_range: 0,
            dst_range: 0,
            src_v_chr_pos: -513,
            src_h_chr_pos: -513,
            dst_v_chr_pos: -513,
            dst_h_chr_pos: -513,
            intent: 0,
            scaler: 0,
            scaler_sub: 0,
            backends: 0,
        }
    }
}

impl SwsOptions {
    fn mode(self) -> i32 {
        if self.scaler != 0 {
            return self.scaler;
        }
        match self.flags & 0x7ff {
            1 | 2 => 1,
            0 | 4 | 64 => 2,
            16 => 3,
            32 => 4,
            512 => 7,
            _ => -1,
        }
    }
    fn chroma(self) -> i32 {
        if self.scaler_sub != 0 {
            self.scaler_sub
        } else if self.flags & 64 != 0 {
            1
        } else {
            self.mode()
        }
    }
    fn valid(self) -> bool {
        self.gamma == 0
            && self.alpha_blend == 0
            && self.threads >= 0
            && matches!(self.mode(), 1..=4 | 7)
            && matches!(self.chroma(), 1..=4 | 7)
            && self.flags & (1 << 19) == 0
            && self.params.iter().all(|x| x.is_finite())
            && descriptor(self.sf).is_some()
            && descriptor(self.df).is_some()
            && av_image_get_buffer_size(self.sf, self.sw, self.sh, 1) > 0
            && av_image_get_buffer_size(self.df, self.dw, self.dh, 1) > 0
    }
    fn shape(self) -> [i32; 6] {
        [self.sw, self.sh, self.sf, self.dw, self.dh, self.df]
    }
}

// 公开字段始终位于起始位置，私有缓冲区随上下文释放。
#[repr(C)]
struct Sws {
    opt: SwsOptions,
    initialized: bool,
    input: [i32; 4],
    output: [i32; 4],
    stage: Option<Stage>,
    slices: Option<Slices>,
}
struct Stage {
    shape: [i32; 6],
    data: [*mut u8; 4],
    lines: [i32; 4],
    bottom_up: bool,
    edge: i32,
}
impl Drop for Stage {
    fn drop(&mut self) {
        // SAFETY: 暂存区由 av_image_alloc 创建，首指针拥有整块内存。
        unsafe {
            av_free(self.data[0].cast());
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn sws_alloc_context() -> *mut Sws {
    let p = av_malloc(size_of::<Sws>()).cast::<Sws>();
    if !p.is_null() {
        // SAFETY: 新分配且对齐的缓冲区完整初始化后才交给调用方。
        unsafe {
            p.write(Sws {
                opt: SwsOptions::default(),
                initialized: false,
                input: BT601,
                output: BT601,
                stage: None,
                slices: None,
            });
            let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
            if active.try_reserve(1).is_err() {
                ptr::drop_in_place(p);
                av_free(p.cast());
                return null_mut();
            }
            active.insert(p.addr());
        }
    }
    p
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_freeContext(p: *mut Sws) {
    if !p.is_null() {
        // SAFETY: 指针来自 sws_alloc_context，调用方交回其独占所有权。
        unsafe {
            ACTIVE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&p.addr());
            ptr::drop_in_place(p);
            av_free(p.cast());
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_free_context(slot: *mut *mut Sws) {
    if !slot.is_null() {
        // SAFETY: slot 指向可写的上下文指针，先清空再释放。
        unsafe {
            sws_freeContext(slot.replace(null_mut()));
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_init_context(p: *mut Sws, sf: *mut c_void, df: *mut c_void) -> i32 {
    // SAFETY: 初始化期间调用方独占上下文。
    let Some(s) = (unsafe { p.as_mut() }) else {
        return EINVAL;
    };
    s.stage = None;
    s.opt.src_range |= full_range(s.opt.sf);
    s.opt.dst_range |= full_range(s.opt.df);
    s.initialized = sf.is_null() && df.is_null() && s.opt.valid();
    if s.initialized { 0 } else { EINVAL }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn sws_getCachedContext(
    old: *mut Sws,
    sw: i32,
    sh: i32,
    sf: i32,
    dw: i32,
    dh: i32,
    df: i32,
    flags: i32,
    src_filter: *mut c_void,
    dst_filter: *mut c_void,
    params: *const f64,
) -> *mut Sws {
    // SAFETY: 参数表若非空则有两个 double。旧上下文由该调用接管，失败也会释放。
    unsafe {
        let params = if params.is_null() {
            [DEFAULT; 2]
        } else {
            params.cast::<[f64; 2]>().read()
        };
        let opt = SwsOptions {
            sw,
            sh,
            sf,
            dw,
            dh,
            df,
            flags: flags as u32,
            src_range: full_range(sf),
            dst_range: full_range(df),
            params,
            ..Default::default()
        };
        if src_filter.is_null()
            && dst_filter.is_null()
            && old.as_ref().is_some_and(|s| {
                s.initialized
                    && s.opt.shape() == opt.shape()
                    && s.opt.flags == opt.flags
                    && s.opt.params == params
            })
        {
            return old;
        }
        sws_freeContext(old);
        if !src_filter.is_null() || !dst_filter.is_null() || !opt.valid() {
            return null_mut();
        }
        let p = sws_alloc_context();
        if let Some(s) = p.as_mut() {
            s.opt = opt;
            s.initialized = true;
        }
        p
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn sws_getContext(
    sw: i32,
    sh: i32,
    sf: i32,
    dw: i32,
    dh: i32,
    df: i32,
    flags: i32,
    src_filter: *mut c_void,
    dst_filter: *mut c_void,
    params: *const f64,
) -> *mut Sws {
    // SAFETY: 无旧上下文，外部参数与缓存版本约定一致。
    unsafe {
        sws_getCachedContext(
            null_mut(),
            sw,
            sh,
            sf,
            dw,
            dh,
            df,
            flags,
            src_filter,
            dst_filter,
            params,
        )
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn sws_setColorspaceDetails(
    p: *mut Sws,
    src: *const i32,
    sr: i32,
    dst: *const i32,
    dr: i32,
    brightness: i32,
    contrast: i32,
    saturation: i32,
) -> i32 {
    if p.is_null()
        || src.is_null()
        || dst.is_null()
        || brightness != 0
        || contrast != 65536
        || saturation != 65536
    {
        return EINVAL;
    }
    // SAFETY: 每个系数表含四个整数，可以使用先前从同一上下文取出的表。
    let (input, output) = unsafe { (src.cast::<[i32; 4]>().read(), dst.cast::<[i32; 4]>().read()) };
    if ![input, output]
        .iter()
        .all(|m| matches!(*m, BT601 | BT709 | FCC | SMPTE | BT2020))
    {
        return EINVAL;
    }
    // SAFETY: 调用者保证上下文独占，矩阵通过复制保存。
    unsafe {
        (*p).input = input;
        (*p).output = output;
        (*p).opt.src_range = sr;
        (*p).opt.dst_range = dr;
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_getColorspaceDetails(
    p: *mut Sws,
    src: *mut *mut i32,
    sr: *mut i32,
    dst: *mut *mut i32,
    dr: *mut i32,
    brightness: *mut i32,
    contrast: *mut i32,
    saturation: *mut i32,
) -> i32 {
    if p.is_null()
        || src.is_null()
        || sr.is_null()
        || dst.is_null()
        || dr.is_null()
        || brightness.is_null()
        || contrast.is_null()
        || saturation.is_null()
    {
        return EINVAL;
    }
    // SAFETY: 输出参数均可写，返回的表由上下文持有，不能单独释放。
    unsafe {
        src.write((*p).input.as_mut_ptr());
        dst.write((*p).output.as_mut_ptr());
        sr.write((*p).opt.src_range);
        dr.write((*p).opt.dst_range);
        brightness.write(0);
        contrast.write(65536);
        saturation.write(65536);
    }
    0
}

// 三个颜色分量统一按 RGB 或 Y、Cb、Cr 排列，存储次序由像素描述符决定。
#[derive(Clone, Copy)]
struct Color {
    full: bool,
    kr: f64,
    kb: f64,
}

impl Color {
    fn new(fmt: i32, range: i32, coeff: [i32; 4]) -> Self {
        let (kr, kb) = match coeff {
            BT709 => (0.2126, 0.0722),
            FCC => (0.30, 0.11),
            SMPTE => (0.212, 0.087),
            BT2020 => (0.2627, 0.0593),
            _ => (0.299, 0.114),
        };
        Self {
            full: range != 0 || matches!(fmt, 8 | 12..=14 | 32),
            kr,
            kb,
        }
    }
    fn decode(self, [y, u, v]: [f64; 3]) -> [f64; 3] {
        let (y, s) = if self.full {
            (y, 1.)
        } else {
            ((y - 16.) * 255. / 219., 255. / 224.)
        };
        let r = y + (v - 128.) * s * 2. * (1. - self.kr);
        let b = y + (u - 128.) * s * 2. * (1. - self.kb);
        let g = (y - r * self.kr - b * self.kb) / (1. - self.kr - self.kb);
        [r, g, b]
    }
    fn encode(self, [r, g, b]: [f64; 3]) -> [f64; 3] {
        let y = r * self.kr + b * self.kb + g * (1. - self.kr - self.kb);
        let u = (b - y) / (2. * (1. - self.kb));
        let v = (r - y) / (2. * (1. - self.kr));
        if self.full {
            [y, u + 128., v + 128.]
        } else {
            [
                16. + y * 219. / 255.,
                128. + u * 224. / 255.,
                128. + v * 224. / 255.,
            ]
        }
    }
}

// 引用计数帧必须能在至少一个 AVBufferRef 中完整容纳平面，包括负行步幅。
// 外部非引用计数帧由上层保证实际容量，这里仍校验行跨度、溢出与可见地址。
pub(crate) unsafe fn frame_plane(
    input: &AvFrame,
    data: *mut u8,
    stride: i32,
    width: usize,
    rows: usize,
) -> Result<std::ops::Range<usize>, i32> {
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
        return Ok(start..start + size);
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
            return Ok(start..start + size);
        }
    }
    Err(EINVAL)
}

struct Surface {
    desc: &'static Descriptor,
    w: i32,
    h: i32,
    data: [*mut u8; 4],
    stride: [i32; 4],
}

impl Surface {
    unsafe fn new(
        fmt: i32,
        w: i32,
        h: i32,
        data: *const *const u8,
        lines: *const i32,
    ) -> Option<Self> {
        if data.is_null() || lines.is_null() || w <= 0 || h <= 0 {
            return None;
        }
        let d = descriptor(fmt)?;
        let widths = d.lines(w, 1)?;
        let mut out = Self {
            desc: d,
            w,
            h,
            data: [null_mut(); 4],
            stride: [0; 4],
        };
        for (p, &width) in widths.iter().enumerate().take(d.planes()) {
            // SAFETY: 仅访问该格式实际使用的平面表和行距条目，调用方保证对应内存有效。
            let (base, line) = unsafe { (*data.add(p), *lines.add(p)) };
            if base.is_null()
                || line.unsigned_abs() < width as u32
                || (line as isize)
                    .checked_mul((d.height(h, p) - 1) as isize)
                    .is_none()
            {
                return None;
            }
            out.data[p] = base.cast_mut();
            out.stride[p] = line;
        }
        Some(out)
    }
    fn rgb(&self) -> bool {
        self.desc.flags & RGB != 0
    }
    fn shape(&self, ch: usize) -> (i32, i32) {
        if matches!(ch, 1 | 2) {
            (ceil(self.w, self.desc.sx), ceil(self.h, self.desc.sy))
        } else {
            (self.w, self.h)
        }
    }
    #[inline]
    fn address(&self, ch: usize, x: i32, y: i32) -> *mut u8 {
        let c = self.desc.comp[ch];
        let p = c.plane as usize;
        self.data[p]
            .wrapping_offset(y as isize * self.stride[p] as isize)
            .wrapping_add((x * c.step + c.offset) as usize)
    }
    #[inline]
    fn read(&self, ch: usize, x: i32, y: i32) -> f64 {
        // SAFETY: 仅由 sample 在分量范围内读取，构造时验证了行距及非空平面。
        f64::from(unsafe { self.address(ch, x, y).read() })
    }
    #[inline]
    fn write(&self, ch: usize, x: i32, y: i32, value: f64) {
        // SAFETY: 仅用于外部提供的可写目标平面，循环界限按对应分量的尺寸计算。
        unsafe {
            self.address(ch, x, y).write(value.round() as u8);
        }
    }

    fn sample(&self, k: Kernel, ch: usize, x: i32, y: i32, w: i32, h: i32) -> f64 {
        if ch >= self.desc.count as usize {
            return if ch == 3 { 255. } else { 128. };
        }
        let (sw, sh) = self.shape(ch);
        if sw == w && sh == h {
            return self.read(ch, x, y);
        }
        let rx = sw as f64 / w as f64;
        let ry = sh as f64 / h as f64;
        let px = (x as f64 + 0.5) * rx;
        let py = (y as f64 + 0.5) * ry;
        let clamp = |xx: i32, yy: i32| self.read(ch, xx.clamp(0, sw - 1), yy.clamp(0, sh - 1));
        if k.mode == 3 {
            return clamp(px as i32, py as i32);
        }
        if k.mode == 4 && (rx > 1. || ry > 1.) {
            // 面积平均按源像素和目标投影的实际交叠长度加权，支持非整数缩小。
            let x0 = x as f64 * rx;
            let x1 = x0 + rx;
            let y0 = y as f64 * ry;
            let y1 = y0 + ry;
            let mut sum = 0.;
            for j in y0 as i32..y1.ceil() as i32 {
                let dy = y1.min(j as f64 + 1.) - y0.max(j as f64);
                for i in x0 as i32..x1.ceil() as i32 {
                    let dx = x1.min(i as f64 + 1.) - x0.max(i as f64);
                    sum += clamp(i, j) * dx * dy;
                }
            }
            return sum / (rx * ry);
        }
        let fx = px - 0.5;
        let fy = py - 0.5;
        let left = fx.floor() as i32;
        let top = fy.floor() as i32;
        if k.mode == 1 || k.mode == 4 {
            let dx = fx - left as f64;
            let dy = fy - top as f64;
            let a = clamp(left, top) * (1. - dx) + clamp(left + 1, top) * dx;
            let b = clamp(left, top + 1) * (1. - dx) + clamp(left + 1, top + 1) * dx;
            return a * (1. - dy) + b * dy;
        }
        let radius = if k.mode == 7 { k.radius() } else { 2 };
        let mut sum = 0.;
        let mut norm = 0.;
        for j in top - radius + 1..=top + radius {
            let ky = k.weight(fy - j as f64);
            for i in left - radius + 1..=left + radius {
                let coeff = ky * k.weight(fx - i as f64);
                sum += coeff * clamp(i, j);
                norm += coeff;
            }
        }
        if norm.abs() > 1e-12 {
            sum / norm
        } else {
            clamp(left, top)
        }
    }
}

#[derive(Clone, Copy)]
struct Kernel {
    mode: i32,
    params: [f64; 2],
}
impl Kernel {
    fn radius(self) -> i32 {
        if self.params[0] == DEFAULT {
            3
        } else {
            (self.params[0].round() as i32).clamp(1, 8)
        }
    }
    fn weight(self, t: f64) -> f64 {
        let t = t.abs();
        if self.mode == 7 {
            if t < 1e-12 {
                return 1.;
            }
            let a = self.radius() as f64;
            if t >= a {
                return 0.;
            }
            let u = std::f64::consts::PI * t;
            return a * u.sin() * (u / a).sin() / (u * u);
        }
        // Mitchell-Netravali 双三次核，参数顺序对应 sws_getContext 中的 B、C。
        let b = if self.params[0] == DEFAULT {
            0.
        } else {
            self.params[0]
        };
        let c = if self.params[1] == DEFAULT {
            0.6
        } else {
            self.params[1]
        };
        if t < 1. {
            ((12. - 9. * b - 6. * c) * t * t * t
                + (-18. + 12. * b + 6. * c) * t * t
                + (6. - 2. * b))
                / 6.
        } else if t < 2. {
            ((-b - 6. * c) * t * t * t
                + (6. * b + 30. * c) * t * t
                + (-12. * b - 48. * c) * t
                + 8. * b
                + 24. * c)
                / 6.
        } else {
            0.
        }
    }
}

fn render(src: &Surface, dst: &Surface, o: SwsOptions, input: [i32; 4], output: [i32; 4]) {
    render_rows(src, dst, o, input, output, 0..dst.h)
}
fn render_rows(
    src: &Surface,
    dst: &Surface,
    o: SwsOptions,
    input: [i32; 4],
    output: [i32; 4],
    rows: std::ops::Range<i32>,
) {
    let main = Kernel {
        mode: o.mode(),
        params: o.params,
    };
    let chroma = Kernel {
        mode: o.chroma(),
        params: o.params,
    };
    let from = Color::new(o.sf, o.src_range, input);
    let to = Color::new(o.df, o.dst_range, output);
    let direct = src.rgb() == dst.rgb() && (src.rgb() || input == output);
    let (w, h) = (dst.w, dst.h);
    if direct {
        // 直接按分量重排或缩放，尤其避免 YUV 转 NV12 再转回时经过 RGB 造成截幅。
        for ch in 0..dst.desc.count as usize {
            let (cw, chh) = dst.shape(ch);
            let sub = !dst.rgb() && matches!(ch, 1 | 2);
            let k = if sub { chroma } else { main };
            let sy = if sub { dst.desc.sy } else { 0 };
            for y in (rows.start >> sy)..ceil(rows.end, sy) {
                for x in 0..cw {
                    let mut value = src.sample(k, ch, x, y, cw, chh);
                    if !dst.rgb() && ch != 3 && from.full != to.full {
                        let base = if sub { 128. } else { 0. };
                        let limited = if sub { 128. } else { 16. };
                        let span = if sub { 224. } else { 219. };
                        value = if to.full {
                            base + (value - limited) * 255. / span
                        } else {
                            limited + (value - base) * span / 255.
                        };
                    }
                    dst.write(ch, x, y, value);
                }
            }
        }
        return;
    }
    // 以一个目标色度块为单位计算，奇数边界只平均实际存在的像素。
    let bw = 1 << dst.desc.sx;
    let bh = 1 << dst.desc.sy;
    for row in rows.step_by(bh as usize) {
        for col in (0..w).step_by(bw as usize) {
            let mut us = 0.;
            let mut vs = 0.;
            let mut count = 0.;
            for y in row..(row + bh).min(h) {
                for x in col..(col + bw).min(w) {
                    let k = if src.rgb() { main } else { chroma };
                    let raw = [
                        src.sample(main, 0, x, y, w, h),
                        src.sample(k, 1, x, y, w, h),
                        src.sample(k, 2, x, y, w, h),
                    ];
                    let rgb = if src.rgb() { raw } else { from.decode(raw) };
                    let values = if dst.rgb() { rgb } else { to.encode(rgb) };
                    dst.write(0, x, y, values[0]);
                    us += values[1];
                    vs += values[2];
                    count += 1.;
                    if dst.desc.count == 4 {
                        dst.write(3, x, y, src.sample(main, 3, x, y, w, h));
                    }
                }
            }
            if dst.desc.count >= 3 {
                dst.write(1, col / bw, row / bh, us / count);
                dst.write(2, col / bw, row / bh, vs / count);
            }
        }
    }
}

impl Sws {
    unsafe fn add_slice(&mut self, src: &Surface, y: i32) -> Result<Option<Surface>, i32> {
        let o = self.opt;
        let end = y + src.h;
        let sy = src.desc.sy;
        if y % (1 << sy) != 0 || (end != o.sh && end % (1 << sy) != 0) {
            return Err(EINVAL);
        }
        if self.stage.is_none() {
            if y != 0 && end != o.sh {
                return Err(EINVAL);
            }
            let mut stage = Stage {
                shape: o.shape(),
                data: [null_mut(); 4],
                lines: [0; 4],
                bottom_up: y != 0,
                edge: if y == 0 { 0 } else { o.sh },
            };
            // SAFETY: 两个数组均在暂存对象内，失败或完成时通过 Drop 回收所有权。
            let code = unsafe {
                av_image_alloc(
                    stage.data.as_mut_ptr(),
                    stage.lines.as_mut_ptr(),
                    o.sw,
                    o.sh,
                    o.sf,
                    1,
                )
            };
            if code < 0 {
                return Err(code);
            }
            self.stage = Some(stage);
        }
        let stage = self.stage.as_mut().ok_or(EINVAL)?;
        if stage.shape != o.shape() || stage.edge != if stage.bottom_up { end } else { y } {
            self.stage = None;
            return Err(EINVAL);
        }
        let mut data = stage.data;
        for (p, d) in data.iter_mut().enumerate().take(src.desc.planes()) {
            let start = if matches!(p, 1 | 2) { y >> sy } else { y };
            *d = d.wrapping_add(start as usize * stage.lines[p] as usize);
        }
        // SAFETY: 已验证片段连续、范围和色度对齐，目标平面来自同形状的整帧分配。
        unsafe {
            av_image_copy(
                data.as_ptr(),
                stage.lines.as_ptr(),
                src.data.as_ptr().cast(),
                src.stride.as_ptr(),
                o.sf,
                o.sw,
                src.h,
            );
        }
        stage.edge = if stage.bottom_up { y } else { end };
        if stage.edge != 0 && stage.edge != o.sh {
            return Ok(None);
        }
        Ok(Some(Surface {
            desc: src.desc,
            w: o.sw,
            h: o.sh,
            data: stage.data,
            stride: stage.lines,
        }))
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn sws_scale(
    p: *mut Sws,
    src: *const *const u8,
    ss: *const i32,
    y: i32,
    h: i32,
    dst: *const *mut u8,
    ds: *const i32,
) -> i32 {
    // SAFETY: 原始上下文在调用期间独占，初始化后调用方不得更改平面规格。
    let Some(s) = (unsafe { p.as_mut() }) else {
        return EINVAL;
    };
    let o = s.opt;
    if !s.initialized || !o.valid() || h < 0 || h > o.sh || y < 0 || y > o.sh - h {
        return EINVAL;
    }
    if h == 0 {
        return 0;
    }
    // SAFETY: 两组平面和对应行距由调用方提供，输入指向当前片段，目标指向完整帧。
    let (Some(src), Some(dst)) = (unsafe {
        (
            Surface::new(o.sf, o.sw, h, src, ss),
            Surface::new(o.df, o.dw, o.dh, dst.cast(), ds),
        )
    }) else {
        return EINVAL;
    };
    if h == o.sh {
        s.stage = None;
        render(&src, &dst, o, s.input, s.output);
    } else {
        // SAFETY: 输入片段的生命周期覆盖本次复制，暂存对象保持到 render 返回。
        match unsafe { s.add_slice(&src, y) } {
            Err(e) => return e,
            Ok(None) => return 0,
            Ok(Some(full)) => render(&full, &dst, o, s.input, s.output),
        }
        s.stage = None;
    }
    o.dh
}

fn full_range(fmt: i32) -> i32 {
    i32::from(
        descriptor(fmt).is_some_and(|d| d.flags & RGB != 0) || matches!(fmt, 8 | 12..=14 | 32),
    )
}

#[derive(PartialEq)]
struct FrameColor {
    range: i32,
    space: i32,
    primaries: i32,
    transfer: i32,
    location: i32,
}

impl FrameColor {
    // 无色度子采样时忽略采样位置。RGB 与灰度帧不采纳无关的 YUV 矩阵。
    fn read(f: &AvFrame) -> Option<Self> {
        let d = descriptor(f.format)?;
        let gray = d.count < 3;
        Some(Self {
            range: if full_range(f.format) != 0 {
                2
            } else {
                f.color_range
            },
            space: if d.flags & RGB != 0 {
                0
            } else if gray {
                2
            } else {
                f.colorspace
            },
            primaries: if gray { 2 } else { f.color_primaries },
            transfer: f.color_trc,
            location: if d.sx == 0 && d.sy == 0 {
                0
            } else {
                f.chroma_location
            },
        })
    }
    fn valid(&self, out: i32) -> bool {
        sws_test_colorspace(self.space, out) != 0
            && sws_test_primaries(self.primaries, out) != 0
            && sws_test_transfer(self.transfer, out) != 0
            && (0..=2).contains(&self.range)
            && (0..=6).contains(&self.location)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn sws_test_frame(frame: *const AvFrame, out: i32) -> i32 {
    // SAFETY: 仅在当前调用中读取帧的描述字段。
    let Some(f) = (unsafe { frame.as_ref() }) else {
        return 0;
    };
    i32::from(
        f.width > 0
            && f.height > i32::from(f.flags & 8 != 0)
            && FrameColor::read(f).is_some_and(|c| c.valid(out)),
    )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn sws_is_noop(dst: *const AvFrame, src: *const AvFrame) -> i32 {
    // SAFETY: 帧头在查询期间只读。
    let (Some(a), Some(b)) = (unsafe { (src.as_ref(), dst.as_ref()) }) else {
        return 0;
    };
    let (Some(mut src), Some(mut dst)) = (FrameColor::read(a), FrameColor::read(b)) else {
        return 0;
    };
    // 只有一端明确指定色度位置时，另一端沿用该位置。
    if src.location == 0 {
        src.location = dst.location
    }
    if dst.location == 0 {
        dst.location = src.location
    }
    i32::from(
        a.width == b.width
            && a.height == b.height
            && a.format == b.format
            && (a.flags ^ b.flags) & 8 == 0
            && src == dst,
    )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn sws_frame_setup(p: *mut Sws, dst: *const AvFrame, src: *const AvFrame) -> i32 {
    // SAFETY: 调用方保证上下文独占且两帧头在读取期间有效。
    let (Some(s), Some(a), Some(b)) = (unsafe { (p.as_mut(), src.as_ref(), dst.as_ref()) }) else {
        return EINVAL;
    };
    let mut o = s.opt;
    o.sw = a.width;
    o.sh = a.height;
    o.sf = a.format;
    o.dw = b.width;
    o.dh = b.height;
    o.df = b.format;
    if !o.valid() || s.initialized && s.opt.shape() != o.shape() {
        return EINVAL;
    }
    if !s.initialized {
        let (Some(input), Some(output)) = (FrameColor::read(a), FrameColor::read(b)) else {
            return EINVAL;
        };
        if !input.valid(0) || !output.valid(1) {
            return EINVAL;
        }
        o.src_range = i32::from(input.range == 2);
        o.dst_range = i32::from(output.range == 2);
        s.input = *matrix(input.space);
        s.output = *matrix(output.space);
        s.opt = o;
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn sws_scale_frame(p: *mut Sws, dst: *mut AvFrame, src: *const AvFrame) -> i32 {
    // SAFETY: setup 验证帧头和上下文非空，外部保证目标帧可写。分配的平面由帧持有。
    unsafe {
        let code = sws_frame_setup(p, dst, src);
        if code < 0 {
            return code;
        }
        if (*src).data[0].is_null() {
            return 0;
        }
        if ptr::eq(src, dst) {
            return 0;
        }
        if (*dst).data[0].is_null() {
            let code = av_frame_get_buffer(dst, 0);
            if code < 0 {
                return code;
            }
        }
        let s = &*p;
        let o = s.opt;
        // 动态上下文按输入帧的元数据进行等尺寸自动转换。显式配置的
        // 旧接口仍使用自己的颜色系数、色度位置和缩放算法。
        if !s.initialized
            && o.sf == 0
            && o.df == 8
            && o.sw == o.dw
            && o.sh == o.dh
            && matches!(o.flags, 0 | 4)
            && o.mode() == 2
            && o.chroma() == 2
            && o.params == [DEFAULT; 2]
            && o.src_v_chr_pos == -513
            && o.src_h_chr_pos == -513
            && ((*src).flags | (*dst).flags) & 8 == 0
        {
            let src = &*src;
            return gray::convert(
                src,
                &mut *dst,
                src.colorspace,
                src.color_range != 2,
                src.chroma_location,
            )
            .map_or_else(|e| e, |()| 0);
        }
        let Some(a) = Surface::new(
            o.sf,
            o.sw,
            o.sh,
            (*src).data.as_ptr().cast(),
            (*src).linesize.as_ptr(),
        ) else {
            return EINVAL;
        };
        let Some(b) = Surface::new(
            o.df,
            o.dw,
            o.dh,
            (*dst).data.as_ptr().cast(),
            (*dst).linesize.as_ptr(),
        ) else {
            return EINVAL;
        };
        render(&a, &b, o, s.input, s.output);
    }
    0
}

use crate::avformat::decoder::{av_frame_alloc, av_frame_free, av_frame_ref, av_frame_unref};
use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
};
static ACTIVE: LazyLock<Mutex<HashSet<usize>>> = LazyLock::new(Default::default);

#[unsafe(no_mangle)]
extern "C" fn sws_test_primaries(id: i32, _out: i32) -> i32 {
    i32::from(matches!(id, 1 | 2 | 4..=22 | 256))
}
#[unsafe(no_mangle)]
extern "C" fn sws_test_transfer(id: i32, _out: i32) -> i32 {
    i32::from(matches!(id,1|2|4..=8|11..=18))
}

// 切片接口要求保留帧引用。使用行标记支持乱序通知，各片段不得重叠。
struct Slices {
    src: *mut AvFrame,
    dst: *mut AvFrame,
    rows: Vec<bool>,
    pending: usize,
    shape: [i32; 6],
}
impl Drop for Slices {
    fn drop(&mut self) {
        // SAFETY: 两个帧头只由本对象持有，缓冲区引用计数随帧头归还。
        unsafe {
            av_frame_free(&mut self.src);
            av_frame_free(&mut self.dst)
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_frame_start(p: *mut Sws, dst: *mut AvFrame, src: *const AvFrame) -> i32 {
    // SAFETY: 对上下文和目标帧有独占访问权，源帧在本次调用期间只读。
    unsafe {
        let Some(s) = p.as_mut() else { return EINVAL };
        let o = s.opt;
        if !s.initialized
            || !o.valid()
            || s.slices.is_some()
            || src.is_null()
            || dst.is_null()
            || ptr::eq(src, dst)
            || ((*src).width, (*src).height, (*src).format) != (o.sw, o.sh, o.sf)
        {
            return EINVAL;
        }
        let mut set = Slices {
            src: av_frame_alloc(),
            dst: av_frame_alloc(),
            rows: vec![],
            pending: o.sh as usize,
            shape: o.shape(),
        };
        if set.src.is_null()
            || set.dst.is_null()
            || set.pending > crate::limits::memory_bytes() / 128
            || set.rows.try_reserve_exact(set.pending).is_err()
        {
            return ENOMEM;
        }
        set.rows.resize(set.pending, false);
        let ret = av_frame_ref(set.src, src);
        if ret < 0 {
            return ret;
        }
        let allocate = (*dst).buf[0].is_null();
        if allocate {
            (*dst).width = o.dw;
            (*dst).height = o.dh;
            (*dst).format = o.df;
            let ret = av_frame_get_buffer(dst, 0);
            if ret < 0 {
                return ret;
            }
        } else if ((*dst).width, (*dst).height, (*dst).format) != (o.dw, o.dh, o.df) {
            return EINVAL;
        }
        let ret = av_frame_ref(set.dst, dst);
        if ret < 0 {
            if allocate {
                av_frame_unref(dst)
            }
            return ret;
        }
        s.slices = Some(set);
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_frame_end(p: *mut Sws) {
    // SAFETY: 释放上下文持有的帧引用，调用方自己的引用不受影响。
    if let Some(s) = unsafe { p.as_mut() } {
        s.slices = None
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_send_slice(p: *mut Sws, start: u32, height: u32) -> i32 {
    // SAFETY: 当前上下文由调用方独占，所有行索引均经切片边界检查。
    let Some(set) = unsafe { p.as_mut() }.and_then(|s| s.slices.as_mut()) else {
        return EINVAL;
    };
    let Some(rows) = set
        .rows
        .get_mut(start as usize..start.saturating_add(height) as usize)
    else {
        return EINVAL;
    };
    if rows.is_empty() || rows.contains(&true) {
        return EINVAL;
    }
    set.pending -= rows.len();
    rows.fill(true);
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_receive_slice_alignment(p: *const Sws) -> u32 {
    // SAFETY: 仅读取当前上下文的目标格式。
    unsafe { p.as_ref() }
        .and_then(|s| descriptor(s.opt.df))
        .map_or(0, |d| 1 << d.sy)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_receive_slice(p: *mut Sws, start: u32, height: u32) -> i32 {
    // SAFETY: 上下文持有已验证尺寸的输入和输出帧引用，渲染期间不释放。
    unsafe {
        let align = sws_receive_slice_alignment(p);
        let Some(s) = p.as_ref() else { return EINVAL };
        let Some(set) = s.slices.as_ref() else {
            return EINVAL;
        };
        let o = s.opt;
        if set.pending != 0 {
            return if cfg!(target_os = "macos") { -35 } else { -11 };
        }
        let end = start.saturating_add(height);
        if !o.valid()
            || o.shape() != set.shape
            || align == 0
            || height == 0
            || end > o.dh as u32
            || !start.is_multiple_of(align)
            || (end != o.dh as u32 && !height.is_multiple_of(align))
        {
            return EINVAL;
        }
        let (src, dst) = (&*set.src, &*set.dst);
        let Some(a) = Surface::new(
            o.sf,
            o.sw,
            o.sh,
            src.data.as_ptr().cast(),
            src.linesize.as_ptr(),
        ) else {
            return EINVAL;
        };
        let Some(b) = Surface::new(
            o.df,
            o.dw,
            o.dh,
            dst.data.as_ptr().cast(),
            dst.linesize.as_ptr(),
        ) else {
            return EINVAL;
        };
        render_rows(&a, &b, o, s.input, s.output, start as i32..end as i32);
        height as i32
    }
}

pub(super) unsafe fn option(
    obj: *mut c_void,
    name: *const c_char,
    value: Option<&str>,
) -> Result<String, i32> {
    let active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    if !active.contains(&obj.addr()) {
        return Err(-i32::from_le_bytes(*b"\xf8OPT"));
    }
    if name.is_null() {
        return Err(EINVAL);
    }
    // SAFETY: 仅解引用已注册的对象，调用方串行修改且名称零终止。
    unsafe {
        let s = &mut *obj.cast::<Sws>();
        if value.is_some() && (s.slices.is_some() || s.stage.is_some()) {
            return Err(EINVAL);
        }
        let o = &mut s.opt;
        let key = CStr::from_ptr(name).to_bytes();
        if matches!(key, b"flags" | b"sws_flags") {
            if let Some(v) = value {
                o.flags = match v {
                    "fast_bilinear" => 1,
                    "bilinear" => 2,
                    "bicubic" => 4,
                    "neighbor" | "point" => 16,
                    "area" => 32,
                    "lanczos" => 512,
                    _ => v.parse().map_err(|_| EINVAL)?,
                }
            }
            return Ok(o.flags.to_string());
        }
        let target = match key {
            b"srcw" => &mut o.sw,
            b"srch" => &mut o.sh,
            b"dstw" => &mut o.dw,
            b"dsth" => &mut o.dh,
            b"src_format" => &mut o.sf,
            b"dst_format" => &mut o.df,
            b"src_range" => &mut o.src_range,
            b"dst_range" => &mut o.dst_range,
            b"threads" => &mut o.threads,
            b"gamma" => &mut o.gamma,
            _ => return Err(-i32::from_le_bytes(*b"\xf8OPT")),
        };
        let pixel = key.ends_with(b"_format");
        if let Some(v) = value {
            let new = if pixel {
                let id = v.parse().unwrap_or_else(|_| {
                    std::ffi::CString::new(v).map_or(-1, |s| av_get_pix_fmt(s.as_ptr()))
                });
                descriptor(id).ok_or(EINVAL)?;
                id
            } else {
                v.parse().map_err(|_| EINVAL)?
            };
            *target = new;
        }
        if pixel {
            let p = av_get_pix_fmt_name(*target);
            if p.is_null() {
                return Err(EINVAL);
            }
            Ok(CStr::from_ptr(p).to_string_lossy().into_owned())
        } else {
            Ok(target.to_string())
        }
    }
}

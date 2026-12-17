// SPDX-License-Identifier: LGPL-2.1-or-later
//! 8 位软件图像缩放。整帧只读写调用方提供的平面，分片输入最多暂存一帧。
//! 颜色变换以 BT.601 为缺省值，支持通过原系数接口选择 BT.709 和 BT.2020 等矩阵。
use super::{image::*, *};
use crate::avformat::decoder::{AvFrame, av_frame_get_buffer};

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
extern "C" fn sws_test_hw_format(_fmt: i32) -> i32 {
    0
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
            class: null(),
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
            });
        }
    }
    p
}
#[unsafe(no_mangle)]
unsafe extern "C" fn sws_freeContext(p: *mut Sws) {
    if !p.is_null() {
        // SAFETY: 指针来自 sws_alloc_context，调用方交回其独占所有权。
        unsafe {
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
            for y in 0..chh {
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
    for row in (0..h).step_by(bh as usize) {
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

#[unsafe(no_mangle)]
unsafe extern "C" fn sws_test_frame(frame: *const AvFrame, out: i32) -> i32 {
    // SAFETY: 仅在当前调用中读取帧的描述字段。
    unsafe { frame.as_ref() }.map_or(0, |f| {
        sws_test_format(f.format, out) & sws_test_colorspace(f.colorspace, out)
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn sws_is_noop(dst: *const AvFrame, src: *const AvFrame) -> i32 {
    // SAFETY: 帧头在查询期间只读。
    let (Some(a), Some(b)) = (unsafe { (src.as_ref(), dst.as_ref()) }) else {
        return 0;
    };
    i32::from(
        a.width == b.width
            && a.height == b.height
            && a.format == b.format
            && a.colorspace == b.colorspace
            && a.color_range == b.color_range
            && a.color_trc == b.color_trc
            && a.color_primaries == b.color_primaries,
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
        if sws_test_colorspace(a.colorspace, 0) == 0 || sws_test_colorspace(b.colorspace, 1) == 0 {
            return EINVAL;
        }
        o.src_range = i32::from(a.color_range == 2);
        o.dst_range = i32::from(b.color_range == 2);
        s.input = *matrix(a.colorspace);
        s.output = *matrix(b.colorspace);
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

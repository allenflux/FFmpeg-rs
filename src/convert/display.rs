// SPDX-License-Identifier: LGPL-2.1-or-later
//! 显示矩阵、全景投影及帧裁剪。地址偏移只适用于已登记的主机平面。
use super::*;
use crate::avformat::decoder::AvFrame;

#[unsafe(no_mangle)]
extern "C" fn av_get_picture_type_char(id: i32) -> c_char {
    b"?IPBSipb".get(id as usize).copied().unwrap_or(b'?') as c_char
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_display_rotation_get(matrix: *const [i32; 9]) -> f64 {
    // SAFETY: 显示矩阵包含九个连续的 32 位有符号整数。
    let Some(m) = (unsafe { matrix.as_ref() }) else {
        return f64::NAN;
    };
    let (a, b, c, d) = (
        f64::from(m[0]),
        f64::from(m[1]),
        f64::from(m[3]),
        f64::from(m[4]),
    );
    let (sx, sy) = (a.hypot(c), b.hypot(d));
    if sx == 0. || sy == 0. {
        return f64::NAN;
    }
    -(b / sy).atan2(a / sx).to_degrees()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_display_rotation_set(matrix: *mut [i32; 9], angle: f64) {
    let (s, c) = (-angle).to_radians().sin_cos();
    let (s, c) = ((65536. * s) as i32, (65536. * c) as i32);
    // SAFETY: 调用者提供完整的可写矩阵。
    if let Some(m) = unsafe { matrix.as_mut() } {
        *m = [c, -s, 0, s, c, 0, 0, 0, 1 << 30]
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_display_matrix_flip(matrix: *mut [i32; 9], horizontal: i32, vertical: i32) {
    // SAFETY: 只原地修改显示矩阵的前两列。
    if let Some(m) = unsafe { matrix.as_mut() } {
        for row in m.as_chunks_mut::<3>().0 {
            if horizontal != 0 {
                row[0] = row[0].wrapping_neg()
            }
            if vertical != 0 {
                row[1] = row[1].wrapping_neg()
            }
        }
    }
}

const PROJECTIONS: [&CStr; 7] = [
    c"equirectangular",
    c"cubemap",
    c"tiled equirectangular",
    c"half equirectangular",
    c"rectilinear",
    c"fisheye",
    c"parametric immersive",
];
#[repr(C)]
struct Sphere {
    projection: i32,
    angles: [i32; 3],
    bounds: [u32; 4],
    padding: u32,
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_spherical_alloc(size: *mut usize) -> *mut Sphere {
    let n = size_of::<Sphere>();
    let p = av_mallocz(n).cast::<Sphere>();
    // SAFETY: 分配成功的结构已清零，可选输出指针指向一个可写的 size_t。
    unsafe {
        if !p.is_null() {
            (*p).projection = 4
        }
        if !size.is_null() {
            size.write(if p.is_null() { 0 } else { n })
        }
    }
    p
}
#[unsafe(no_mangle)]
extern "C" fn av_spherical_projection_name(id: i32) -> *const c_char {
    PROJECTIONS
        .get(id as usize)
        .copied()
        .unwrap_or(c"unknown")
        .as_ptr()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_spherical_from_name(name: *const c_char) -> i32 {
    if name.is_null() {
        return -1;
    }
    // SAFETY: 名称为零终止字符串，不保留引用。
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    PROJECTIONS
        .iter()
        .position(|s| name.starts_with(s.to_bytes()))
        .map_or(-1, |i| i as i32)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_spherical_tile_bounds(
    map: *const Sphere,
    w: usize,
    h: usize,
    left: *mut usize,
    top: *mut usize,
    right: *mut usize,
    bottom: *mut usize,
) {
    // SAFETY: 本次调用期间投影数据只读。
    let Some(m) = (unsafe { map.as_ref() }) else {
        return;
    };
    let axis = |n: usize, a: u32, b: u32| {
        let unit = u128::from(u32::MAX);
        let Some(den) = u32::MAX
            .checked_sub(a)
            .and_then(|v| v.checked_sub(b))
            .filter(|&v| v != 0)
        else {
            return (0, 0);
        };
        let full = (n as u128 * unit / u128::from(den)).min(usize::MAX as u128) as usize;
        let front = (full as u128 * u128::from(a)).div_ceil(unit) as usize;
        (front, full.saturating_sub(n).saturating_sub(front))
    };
    let (l, r) = axis(w, m.bounds[0], m.bounds[2]);
    let (t, b) = axis(h, m.bounds[1], m.bounds[3]);
    for (p, value) in [(left, l), (top, t), (right, r), (bottom, b)] {
        // SAFETY: 各输出地址分别接收一个像素坐标。
        if let Some(v) = unsafe { p.as_mut() } {
            *v = value
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_frame_apply_cropping(frame: *mut AvFrame, flags: i32) -> i32 {
    // SAFETY: 帧头在本次调用期间可独占修改，外部平面由帧的缓冲区引用保持有效。
    let Some(f) = (unsafe { frame.as_mut() }) else {
        return EINVAL;
    };
    if f.width <= 0 || f.height <= 0 {
        return EINVAL;
    }
    let [top, bottom, mut left, right] = f.crop;
    if top.saturating_add(bottom) >= f.height as usize
        || left.saturating_add(right) >= f.width as usize
    {
        return -34;
    }
    let Some(desc) = image::format_info(f.format) else {
        return -i32::from_le_bytes(*b"BUG!");
    };
    // 硬件帧和位流格式只允许修改右侧与底部。调色板没有图像分量，
    // 因此不参与下面按分量计算的偏移，保留 data[1] 的原地址。
    if !f.hw_frames_ctx.is_null() || desc.flags & ((1 << 2) | (1 << 3)) != 0 {
        f.width -= right as i32;
        f.height -= bottom as i32;
        f.crop = [top, 0, left, 0];
        return 0;
    }
    let mut offsets = [0isize; 4];
    let offset = |p: usize, l: usize| {
        let component = desc.comp.iter().find(|c| c.plane == p as i32)?;
        let (sx, sy) = if matches!(p, 1 | 2) {
            (desc.sx, desc.sy)
        } else {
            (0, 0)
        };
        let y = ((top >> sy) as isize).checked_mul(f.linesize[p] as isize)?;
        let x = ((l >> sx) as isize).checked_mul(component.step as isize)?;
        y.checked_add(x)
    };
    let planes = desc.planes();
    for (p, v) in offsets.iter_mut().enumerate().take(planes) {
        if f.data[p].is_null() {
            continue;
        }
        let Some(n) = offset(p, left) else {
            return EINVAL;
        };
        *v = n
    }
    let bits = offsets
        .iter()
        .map(|v| v.trailing_zeros())
        .min()
        .unwrap_or(0);
    if flags & 1 == 0 && left != 0 && bits < 5 {
        left &= usize::MAX
            .checked_shl(5 + left.trailing_zeros() - bits)
            .unwrap_or(0);
        for (p, v) in offsets.iter_mut().enumerate().take(planes) {
            let Some(n) = offset(p, left) else {
                return EINVAL;
            };
            *v = n;
        }
    }
    for (p, n) in offsets.into_iter().enumerate().take(planes) {
        if !f.data[p].is_null() {
            f.data[p] = f.data[p].wrapping_offset(n)
        }
    }
    f.width -= (left + right) as i32;
    f.height -= (top + bottom) as i32;
    f.crop = [0; 4];
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_set_systematic_pal2(pal: *mut u32, id: i32) -> i32 {
    if pal.is_null() {
        return EINVAL;
    }
    for i in 0..256u32 {
        let (r, g, b) = match id {
            20 => ((i >> 5) * 36, ((i >> 2) & 7) * 36, (i & 3) * 85),
            17 => ((i & 7) * 36, ((i >> 3) & 7) * 36, (i >> 6) * 85),
            22 => ((i >> 3) * 255, ((i >> 1) & 3) * 85, (i & 1) * 255),
            19 => ((i & 1) * 255, ((i >> 1) & 3) * 85, (i >> 3) * 255),
            8 => (i, i, i),
            _ => return EINVAL,
        };
        let value = 0xff000000u32
            .wrapping_add(r << 16)
            .wrapping_add(g << 8)
            .wrapping_add(b);
        // SAFETY: 调色板具有 256 个可写的 32 位颜色条目。
        unsafe { pal.add(i as usize).write(value) }
    }
    0
}
// 来自目标版本 AVPixelFormat 的大小端枚举配对，未配对的格式返回 AV_PIX_FMT_NONE。
#[unsafe(no_mangle)]
extern "C" fn av_pix_fmt_swap_endianness(id: i32) -> i32 {
    const PAIRS: &[(i32, i32)] = &[
        (29, 30),
        (34, 35),
        (36, 37),
        (38, 39),
        (40, 41),
        (42, 43),
        (45, 46),
        (47, 48),
        (49, 50),
        (52, 53),
        (54, 55),
        (57, 58),
        (59, 60),
        (61, 62),
        (63, 64),
        (65, 66),
        (67, 68),
        (69, 70),
        (72, 73),
        (74, 75),
        (76, 77),
        (80, 81),
        (82, 83),
        (84, 85),
        (86, 87),
        (88, 89),
        (90, 91),
        (92, 93),
        (94, 95),
        (96, 97),
        (99, 100),
        (102, 103),
        (104, 105),
        (106, 107),
        (109, 110),
        (112, 113),
        (122, 123),
        (124, 125),
        (126, 127),
        (128, 129),
        (130, 131),
        (132, 133),
        (134, 135),
        (136, 137),
        (143, 144),
        (145, 146),
        (147, 148),
        (149, 150),
        (151, 152),
        (153, 154),
        (155, 156),
        (158, 159),
        (160, 161),
        (162, 163),
        (165, 166),
        (167, 168),
        (169, 170),
        (172, 173),
        (174, 175),
        (176, 177),
        (180, 181),
        (182, 183),
        (184, 185),
        (186, 187),
        (191, 192),
        (193, 194),
        (195, 196),
        (197, 198),
        (199, 200),
        (201, 202),
        (203, 204),
        (206, 207),
        (209, 210),
        (211, 212),
        (213, 214),
        (215, 216),
        (217, 218),
        (219, 220),
        (221, 222),
        (223, 224),
        (225, 226),
        (231, 232),
        (233, 234),
        (235, 236),
        (237, 238),
        (239, 240),
        (241, 242),
        (243, 244),
        (245, 246),
        (247, 248),
        (250, 251),
        (252, 253),
        (254, 255),
        (256, 257),
        (258, 259),
        (260, 261),
        (262, 263),
        (264, 265),
        (268, 269),
    ];
    for &(a, b) in PAIRS {
        if a == id {
            return b;
        }
        if b == id {
            return a;
        }
    }
    -1
}

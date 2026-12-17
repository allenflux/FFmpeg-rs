// SPDX-License-Identifier: LGPL-2.1-or-later
//! 常用原生声道布局的混音表。只写实际输入输出行列，不触碰调用者在行末保留的空间。
use super::*;
use std::f64::consts::{FRAC_1_SQRT_2 as Q, SQRT_2};
pub(super) type Matrix = [[f64; 8]; 8];
fn positions(mut mask: u64) -> [u32; 8] {
    let mut ids = [0; 8];
    for id in &mut ids {
        if mask == 0 {
            break;
        }
        *id = mask.trailing_zeros();
        mask &= mask - 1
    }
    ids
}
pub(super) fn build(a: Format, b: Format, levels: [f64; 5], mode: i32) -> Result<Matrix, i32> {
    let [center, surround, lfe, peak, volume] = levels;
    if peak <= 0. || levels.iter().any(|v| !v.is_finite()) || !(0..=2).contains(&mode) {
        return Err(EINVAL);
    }
    let (src, dst) = (a.mask, b.mask);
    let mut m = [[0.; 8]; 8];
    if src != dst {
        for mask in [src, dst] {
            if mask & 7 == 0
                || mask & !0x73f != 0
                || [3, 48, 1536]
                    .iter()
                    .any(|&pair| (mask & pair).count_ones() == 1)
            {
                return Err(EINVAL);
            }
        }
    }
    let inputs = positions(src);
    let outputs = positions(dst);
    let stereo = dst & 3 == 3;
    for (r, &to) in outputs[..b.channels].iter().enumerate() {
        for (j, &from) in inputs[..a.channels].iter().enumerate() {
            let present = dst & (1 << from) != 0;
            m[r][j] = if src == dst {
                f64::from(r == j)
            } else if present {
                if from == 2 && to == 2 && !stereo && src & 3 == 3 {
                    center * SQRT_2
                } else {
                    f64::from(to == from)
                }
            } else {
                match (from, to) {
                    (0 | 1, 2) => Q,
                    (2, 0 | 1) => {
                        if src & 3 != 0 {
                            center
                        } else {
                            Q
                        }
                    }
                    (3, 2) => lfe,
                    (3, 0 | 1) if dst & 4 == 0 => lfe * Q,
                    (4 | 5, 9 | 10) if from + 5 == to => {
                        if src & 1536 != 0 {
                            Q
                        } else {
                            1.
                        }
                    }
                    (9 | 10, 4 | 5) if from == to + 5 => {
                        if src & 48 != 0 {
                            Q
                        } else {
                            1.
                        }
                    }
                    (4 | 5 | 9 | 10, 8) if dst & 1584 == 0 => Q,
                    (4 | 5 | 9 | 10, 2) if !stereo && dst & 1840 == 0 => surround * Q,
                    (4 | 5 | 9 | 10, 0 | 1) if dst & 1840 == 0 => {
                        let same = to == u32::from(matches!(from, 5 | 10));
                        let sign = if to == 0 { -1. } else { 1. };
                        surround
                            * match mode {
                                1 => sign * Q,
                                2 => sign * if same { (1.5f64).sqrt() } else { Q },
                                _ => f64::from(same),
                            }
                    }
                    (8, 4 | 5) => Q,
                    (8, 9 | 10) if dst & 48 == 0 => Q,
                    (8, 0 | 1) if dst & 1584 == 0 => surround * Q,
                    (8, 2) if !stereo && dst & 1584 == 0 => surround * Q,
                    _ => 0.,
                }
            };
        }
    }
    let norm = m
        .iter()
        .map(|r| r.iter().map(|v| v.abs()).sum())
        .fold(0.0, f64::max);
    let gain = if volume < 0. {
        peak / (-volume)
    } else {
        volume * peak / norm.max(peak)
    };
    for x in m.iter_mut().flatten() {
        *x *= gain;
        if !x.is_finite() {
            return Err(EINVAL);
        }
    }
    Ok(m)
}
pub(super) fn default_mix(a: Format, b: Format) -> Result<Matrix, i32> {
    let peak = if matches!(b.packed(), 3 | 4) { 1e9 } else { 1. };
    build(a, b, [Q, Q, 0., peak, 1.], 0)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn swr_build_matrix2(
    input: *const ChannelLayout,
    output: *const ChannelLayout,
    c: f64,
    s: f64,
    lfe: f64,
    peak: f64,
    volume: f64,
    out: *mut f64,
    stride: isize,
    mode: i32,
    _ctx: *mut c_void,
) -> i32 {
    // SAFETY: 两个布局在调用期间可读，调用方提供 stride 指定的行距和输出声道数对应的存储。
    unsafe {
        let get = |p: *const ChannelLayout| p.as_ref().and_then(|v| Format::new(v, 3, 48000));
        let (Some(a), Some(b)) = (get(input), get(output)) else {
            return EINVAL;
        };
        if out.is_null() || stride < a.channels as isize || stride > i32::MAX as isize {
            return EINVAL;
        }
        let Ok(m) = build(a, b, [c, s, lfe, peak, volume], mode) else {
            return EINVAL;
        };
        for (i, row) in m.iter().take(b.channels).enumerate() {
            ptr::copy_nonoverlapping(row.as_ptr(), out.add(i * stride as usize), a.channels)
        }
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn swr_set_matrix(p: *mut Swr, m: *const f64, stride: i32) -> i32 {
    // SAFETY: 上下文独占，系数按输入列、输出行立即复制，不保留外部指针。
    unsafe {
        let Some(s) = p.as_mut() else { return EINVAL };
        if s.ready
            || m.is_null()
            || s.input.channels == 0
            || s.output.channels == 0
            || stride < s.input.channels as i32
        {
            return EINVAL;
        }
        let mut result = [[0.; 8]; 8];
        for (i, row) in result.iter_mut().take(s.output.channels).enumerate() {
            ptr::copy_nonoverlapping(
                m.add(i * stride as usize),
                row.as_mut_ptr(),
                s.input.channels,
            );
            if row.iter().any(|x| !x.is_finite()) {
                return EINVAL;
            }
        }
        s.custom = Some(result);
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn swr_set_channel_mapping(p: *mut Swr, map: *const i32) -> i32 {
    // SAFETY: 映射表有输入声道数个元素，负一表示将该声道静音。
    unsafe {
        let Some(s) = p.as_mut() else { return EINVAL };
        if s.ready || s.input.channels == 0 {
            return EINVAL;
        }
        if map.is_null() {
            s.mapping = None;
            return 0;
        }
        let mut data = [-1; 8];
        ptr::copy_nonoverlapping(map, data.as_mut_ptr(), s.input.channels);
        if data.iter().any(|&v| v < -1 || v >= s.input.channels as i32) {
            return EINVAL;
        }
        s.mapping = Some(data);
    }
    0
}

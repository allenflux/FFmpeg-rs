// SPDX-License-Identifier: LGPL-2.1-or-later
//! 与 FFmpeg 9.1.git libavutil/csp.c 对齐的亮度系数、色度坐标与光电转换。
//! 各结构在 C 中只含连续的 AVRational，保持白点在前、RGB 三原色在后的顺序。
use super::*;
use crate::AVRational as Q;
const fn values<const N: usize>(a: [i32; N]) -> [Q; N] {
    let mut out = [Q {
        num: 0,
        den: 100000,
    }; N];
    let mut i = 0;
    while i < N {
        out[i].num = a[i];
        i += 1
    }
    out
}
static LUMA: &[(i32, [Q; 3])] = &[
    (0, values([100000, 100000, 100000])),
    (1, values([21260, 71520, 7220])),
    (4, values([30000, 59000, 11000])),
    (5, values([29900, 58700, 11400])),
    (6, values([29900, 58700, 11400])),
    (7, values([21200, 70100, 8700])),
    (8, values([25000, 50000, 25000])),
    (9, values([26270, 67800, 5930])),
    (10, values([26270, 67800, 5930])),
];
const fn xyz() -> [Q; 8] {
    let mut v = values([0, 0, 100000, 0, 0, 100000, 0, 0]);
    v[0] = Q { num: 1, den: 3 };
    v[1] = v[0];
    v
}
static GAMUT: &[(i32, [Q; 8])] = &[
    (
        1,
        values([31270, 32900, 64000, 33000, 30000, 60000, 15000, 6000]),
    ),
    (
        4,
        values([31000, 31600, 67000, 33000, 21000, 71000, 14000, 8000]),
    ),
    (
        5,
        values([31270, 32900, 64000, 33000, 29000, 60000, 15000, 6000]),
    ),
    (
        6,
        values([31270, 32900, 63000, 34000, 31000, 59500, 15500, 7000]),
    ),
    (
        7,
        values([31270, 32900, 63000, 34000, 31000, 59500, 15500, 7000]),
    ),
    (
        8,
        values([31000, 31600, 68100, 31900, 24300, 69200, 14500, 4900]),
    ),
    (
        9,
        values([31270, 32900, 70800, 29200, 17000, 79700, 13100, 4600]),
    ),
    (10, xyz()),
    (
        11,
        values([31400, 35100, 68000, 32000, 26500, 69000, 15000, 6000]),
    ),
    (
        12,
        values([31270, 32900, 68000, 32000, 26500, 69000, 15000, 6000]),
    ),
    (
        22,
        values([31270, 32900, 63000, 34000, 29500, 60500, 15500, 7700]),
    ),
    (
        256,
        values([31270, 32900, 73000, 28000, 16500, 84000, 10000, -2999]),
    ),
];
#[unsafe(no_mangle)]
extern "C" fn av_csp_luma_coeffs_from_avcsp(id: i32) -> *const [Q; 3] {
    LUMA.iter().find(|e| e.0 == id).map_or(null(), |e| &e.1)
}
#[unsafe(no_mangle)]
extern "C" fn av_csp_primaries_desc_from_id(id: i32) -> *const [Q; 8] {
    GAMUT.iter().find(|e| e.0 == id).map_or(null(), |e| &e.1)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_csp_primaries_id_from_desc(desc: *const [Q; 8]) -> i32 {
    // SAFETY: 调用方传入包含八个有理数的有效色彩描述结构。
    let Some(v) = (unsafe { desc.as_ref() }) else {
        return 2;
    };
    let ratio = |q: &Q| f64::from(q.num) / f64::from(q.den);
    GAMUT
        .iter()
        .find(|(id, p)| {
            *id < 256
                && p.iter()
                    .zip(v)
                    .map(|(a, b)| (ratio(a) - ratio(b)).abs())
                    .sum::<f64>()
                    < 0.001
        })
        .map_or(2, |e| e.0)
}
#[unsafe(no_mangle)]
extern "C" fn av_csp_approximate_trc_gamma(id: i32) -> f64 {
    match id {
        1 | 6 | 7 | 12 | 14 | 15 => 1.961,
        4 | 13 | 256 => 2.2,
        5 => 2.8,
        8 => 1.,
        17 => 2.6,
        _ => 0.,
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_csp_approximate_eotf_gamma(id: i32) -> f64 {
    match id {
        1 | 6 | 7 | 12 | 14 | 15 => 2.2,
        _ => av_csp_approximate_trc_gamma(id),
    }
}
type Trc = extern "C" fn(f64) -> f64;
fn curve(id: i32, inv: bool, mut x: f64) -> f64 {
    if x < 0. && !matches!(id, 8 | 9 | 10 | 11 | 12 | 256) {
        return 0.;
    }
    match id {
        4 | 5 => {
            let gamma = av_csp_approximate_trc_gamma(id);
            x.powf(if inv { gamma } else { 1. / gamma })
        }
        8 => x,
        9 | 10 => {
            let (cut, k) = if id == 9 {
                (0.01, 2.)
            } else {
                (0.00316227766, 2.5)
            };
            if inv {
                if x < 0. {
                    cut
                } else {
                    10f64.powf(k * (x - 1.))
                }
            } else if x < cut {
                0.
            } else {
                1. + x.log10() / k
            }
        }
        16 => {
            let (a, b, c, m, n) = (
                3424. / 4096.,
                2413. / 128.,
                2392. / 128.,
                2523. / 32.,
                2610. / 16384.,
            );
            if inv {
                let p = x.powf(1. / m);
                10000. * ((p - a).max(0.) / (b - c * p)).powf(1. / n)
            } else {
                let p = (x / 10000.).powf(n);
                ((a + b * p) / (1. + c * p)).powf(m)
            }
        }
        17 => {
            if inv {
                52.37 / 48. * x.powf(2.6)
            } else {
                (48. / 52.37 * x).powf(1. / 2.6)
            }
        }
        18 => {
            let (a, b, c) = (0.17883277, 0.28466892, 0.55991073);
            if inv {
                if x <= 0.5 {
                    x * x / 3.
                } else {
                    (((x - c) / a).exp() + b) / 12.
                }
            } else if x <= 1. / 12. {
                (3. * x).sqrt()
            } else {
                a * (12. * x - b).ln() + c
            }
        }
        256 => {
            if inv {
                if x < 0.181 {
                    (x - 0.125) / 5.6
                } else {
                    10f64.powf((x - 0.598206) / 0.241514) - 0.00873
                }
            } else if x < 0.01 {
                5.6 * x + 0.125
            } else {
                0.241514 * (x + 0.00873).log10() + 0.598206
            }
        }
        _ => {
            let (a, b, s, g) = match id {
                7 => (1.1115, 0.0228, 4., 0.45),
                13 => (1.055, 0.0031308, 12.92, 1. / 2.4),
                _ => (1.099296826809442, 0.018053968510807, 4.5, 0.45),
            };
            let sign = if x < 0. && id == 11 {
                -1.
            } else if x < 0. && id == 12 {
                -4.
            } else {
                1.
            };
            x *= sign;
            let result = if inv {
                if x < b * s {
                    x / s
                } else {
                    ((x + a - 1.) / a).powf(1. / g)
                }
            } else if x < b {
                s * x
            } else {
                a * x.powf(g) - (a - 1.)
            };
            result / sign
        }
    }
}
extern "C" fn trc<const ID: i32, const INV: bool>(x: f64) -> f64 {
    curve(ID, INV, x)
}
fn transfer<const INV: bool>(id: i32) -> Option<Trc> {
    Some(match id {
        1 | 6 | 14 | 15 => trc::<1, INV>,
        4 => trc::<4, INV>,
        5 => trc::<5, INV>,
        7 => trc::<7, INV>,
        8 => trc::<8, INV>,
        9 => trc::<9, INV>,
        10 => trc::<10, INV>,
        11 => trc::<11, INV>,
        12 => trc::<12, INV>,
        13 => trc::<13, INV>,
        16 => trc::<16, INV>,
        17 => trc::<17, INV>,
        18 => trc::<18, INV>,
        256 => trc::<256, INV>,
        _ => return None,
    })
}
#[unsafe(no_mangle)]
extern "C" fn av_csp_trc_func_from_id(id: i32) -> Option<Trc> {
    transfer::<false>(id)
}
#[unsafe(no_mangle)]
extern "C" fn av_csp_trc_func_inv_from_id(id: i32) -> Option<Trc> {
    transfer::<true>(id)
}
type Eotf = unsafe extern "C" fn(f64, f64, *mut [f64; 3]);
unsafe extern "C" fn display<const ID: i32, const INV: bool>(
    white: f64,
    black: f64,
    p: *mut [f64; 3],
) {
    // SAFETY: 显示变换原地读写三个双精度颜色分量。
    let Some(v) = (unsafe { p.as_mut() }) else {
        return;
    };
    if ID == 18 {
        let gamma = (1.2 + 0.42 * (white / 1000.).log10()).max(1.);
        let beta = (3. * (black / white).powf(1. / gamma)).sqrt();
        let luma = |v: &[f64; 3]| 0.2627 * v[0] + 0.678 * v[1] + 0.0593 * v[2];
        if INV {
            let l = luma(v);
            let gain = if l > 0. {
                (l / white).powf((1. - gamma) / gamma) / white
            } else {
                0.
            };
            for x in v {
                *x = (curve(ID, false, *x * gain) - beta) / (1. - beta)
            }
        } else {
            for x in &mut *v {
                *x = curve(ID, true, (1. - beta) * *x + beta)
            }
            let gain = white * luma(v).max(0.).powf(gamma - 1.);
            for x in v {
                *x *= gain
            }
        }
        return;
    }
    for x in v {
        *x = if ID == 1 {
            let low = black.powf(1. / 2.4);
            let range = white.powf(1. / 2.4) - low;
            if INV {
                if *x < 0. {
                    0.
                } else {
                    (x.powf(1. / 2.4) - low) / range
                }
            } else {
                (range * *x + low).max(0.).powf(2.4)
            }
        } else if ID == 16 {
            curve(ID, !INV, *x)
        } else if INV {
            curve(ID, false, (*x - black) / (white - black))
        } else {
            (white - black) * curve(ID, true, *x) + black
        };
    }
}
fn eotf<const INV: bool>(id: i32) -> Option<Eotf> {
    Some(match id {
        1 | 6 | 7 | 11 | 12 | 14 | 15 => display::<1, INV>,
        4 => display::<4, INV>,
        5 => display::<5, INV>,
        8 => display::<8, INV>,
        13 => display::<13, INV>,
        16 => display::<16, INV>,
        17 => display::<17, INV>,
        18 => display::<18, INV>,
        _ => return None,
    })
}
#[unsafe(no_mangle)]
extern "C" fn av_csp_itu_eotf(id: i32) -> Option<Eotf> {
    eotf::<false>(id)
}
#[unsafe(no_mangle)]
extern "C" fn av_csp_itu_eotf_inv(id: i32) -> Option<Eotf> {
    eotf::<true>(id)
}

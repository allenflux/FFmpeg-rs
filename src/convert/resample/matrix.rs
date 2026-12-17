// SPDX-License-Identifier: LGPL-2.1-or-later
//! 用声道编号选择下混路径，矩阵的行列始终按调用者指定的物理顺序排列。
//! 既支持滤镜内的小矩阵，也支持 swr_build_matrix2 的 64 个自定义槽位。
//! 混音规则依据 FFmpeg libswresample/rematrix.c，原作者 Michael Niedermayer。
use super::*;
use crate::convert::layout::{av_channel_layout_channel_from_index, av_channel_layout_check};
use std::f64::consts::{FRAC_1_SQRT_2 as Q, SQRT_2};
pub(super) type Matrix = [[f64; 8]; 8];

type Pair = [usize; 2];
const FRONT: Pair = [0, 1];
const CENTER: usize = 2;
const LFE: usize = 3;
const BACK: Pair = [4, 5];
const FRONT_MID: Pair = [6, 7];
const BACK_CENTER: usize = 8;
const SIDE: Pair = [9, 10];
const TOP_CENTER: usize = 11;
const TOP_FRONT: Pair = [12, 14];
const TOP_FRONT_CENTER: usize = 13;
const TOP_BACK: Pair = [15, 17];
const TOP_BACK_CENTER: usize = 16;
const DOWNMIX: Pair = [29, 30];
const LFE2: usize = 35;
const TOP_SIDE: Pair = [36, 37];
const BOTTOM_CENTER: usize = 38;
const BOTTOM_FRONT: Pair = [39, 40];
const UNUSED: i32 = 0x200;

struct Channels {
    slots: [Option<usize>; 64],
    mask: u64,
    count: usize,
}
impl Channels {
    fn new(count: usize, mut id: impl FnMut(usize) -> i32) -> Result<Self, i32> {
        if !(1..=64).contains(&count) {
            return Err(EINVAL);
        }
        let mut slots = [None; 64];
        let mut mask = 0u64;
        let mut used = 0;
        let mut last = 0;
        for i in 0..count {
            let ch = id(i);
            if ch == UNUSED {
                continue;
            }
            let ch = usize::try_from(ch).ok().filter(|v| *v < 64).ok_or(EINVAL)?;
            slots[ch].get_or_insert(i);
            mask |= 1u64 << ch;
            last = i;
            used += 1;
        }
        // 只有一个有效声道时按中置处理，未使用的声道仍占原来的位置。
        if used == 1 {
            slots.fill(None);
            slots[CENTER] = Some(last);
            mask = 1 << CENTER;
        }
        Ok(Self { slots, mask, count })
    }
    fn native(format: Format) -> Result<Self, i32> {
        let mut mask = format.mask;
        Self::new(format.channels, |_| {
            let id = mask.trailing_zeros();
            mask &= mask.wrapping_sub(1);
            id as i32
        })
    }
    unsafe fn from_layout(layout: *const ChannelLayout) -> Result<Self, i32> {
        // SAFETY: 调用者保证布局和自定义映射可读，先核对声道数和映射合法性。
        unsafe {
            let l = layout.as_ref().ok_or(EINVAL)?;
            if !(1..=64).contains(&l.nb_channels) || av_channel_layout_check(l) == 0 {
                return Err(EINVAL);
            }
            if l.nb_channels == 1 {
                return Self::new(1, |_| CENTER as i32);
            }
            if !matches!(l.order, 1 | 2) {
                return Err(EINVAL);
            }
            Self::new(l.nb_channels as usize, |i| {
                av_channel_layout_channel_from_index(l, i as u32)
            })
        }
    }
    fn clean_downmix(&mut self, other: &Self) {
        let mask = (1 << DOWNMIX[0]) | (1 << DOWNMIX[1]);
        if self.mask == mask && other.mask & mask == 0 {
            self.mask = 3;
            for (i, j) in FRONT.into_iter().zip(DOWNMIX) {
                self.slots[i] = self.slots[j].take();
            }
        }
    }
    fn has(&self, id: usize) -> bool {
        self.slots[id].is_some()
    }
    fn pair(&self, p: Pair) -> bool {
        self.has(p[0])
    }
    fn symmetric(&self) -> bool {
        self.mask & 7 != 0
            && [
                FRONT,
                BACK,
                FRONT_MID,
                SIDE,
                TOP_FRONT,
                TOP_BACK,
                TOP_SIDE,
                BOTTOM_FRONT,
            ]
            .into_iter()
            .all(|[l, r]| self.has(l) == self.has(r))
    }
}

struct Mixer<const N: usize> {
    src: Channels,
    dst: Channels,
    coeff: [[f64; N]; N],
    center: f64,
    surround: f64,
    mode: i32,
}
impl<const N: usize> Mixer<N> {
    fn set(&mut self, from: usize, to: usize, gain: f64) {
        if let (Some(i), Some(o)) = (self.src.slots[from], self.dst.slots[to]) {
            self.coeff[o][i] = gain;
        }
    }
    fn split(&mut self, from: usize, to: Pair, gain: f64) {
        for id in to {
            self.set(from, id, gain)
        }
    }
    fn merge(&mut self, from: Pair, to: usize, gain: f64) {
        for id in from {
            self.set(id, to, gain)
        }
    }
    fn route(&mut self, from: Pair, to: Pair, gain: f64) {
        for (a, b) in from.into_iter().zip(to) {
            self.set(a, b, gain)
        }
    }
    fn missing(&self, id: usize) -> bool {
        self.src.has(id) && !self.dst.has(id)
    }
    fn missing_pair(&self, pair: Pair) -> bool {
        self.missing(pair[0])
    }

    // 水平层按后置、侧置、中置的可用性选择去向。杜比模式保留反相声道。
    fn horizontal(&mut self, lfe: f64) {
        if self.missing(CENTER) {
            self.split(
                CENTER,
                FRONT,
                if self.src.pair(FRONT) { self.center } else { Q },
            );
        }
        if self.missing_pair(FRONT) {
            self.merge(FRONT, CENTER, Q);
            self.set(CENTER, CENTER, self.center * SQRT_2);
        }
        if self.missing(BACK_CENTER) {
            if self.dst.pair(BACK) {
                self.split(BACK_CENTER, BACK, Q)
            } else if self.dst.pair(SIDE) {
                self.split(BACK_CENTER, SIDE, Q)
            } else if self.dst.pair(FRONT) {
                if matches!(self.mode, 1 | 2) {
                    let gain = if self.missing_pair(BACK) || self.missing_pair(SIDE) {
                        self.surround * Q
                    } else {
                        self.surround
                    };
                    self.set(BACK_CENTER, FRONT[0], -gain);
                    self.set(BACK_CENTER, FRONT[1], gain);
                } else {
                    self.split(BACK_CENTER, FRONT, self.surround * Q)
                }
            } else {
                self.set(BACK_CENTER, CENTER, self.surround * Q)
            }
        }
        for (from, to) in [(BACK, SIDE), (SIDE, BACK)] {
            if !self.missing_pair(from) {
                continue;
            }
            if self.dst.has(BACK_CENTER) && (from == BACK || !self.dst.pair(BACK)) {
                self.merge(from, BACK_CENTER, Q)
            } else if self.dst.pair(to) {
                self.route(from, to, if self.src.pair(to) { Q } else { 1. })
            } else if self.dst.pair(FRONT) {
                if matches!(self.mode, 1 | 2) {
                    let same = if self.mode == 2 { 1.5f64.sqrt() } else { Q };
                    for (i, channel) in from.into_iter().enumerate() {
                        self.set(
                            channel,
                            FRONT[0],
                            -self.surround * if i == 0 { same } else { Q },
                        );
                        self.set(
                            channel,
                            FRONT[1],
                            self.surround * if i == 1 { same } else { Q },
                        );
                    }
                } else {
                    self.route(from, FRONT, self.surround)
                }
            } else {
                self.merge(from, CENTER, self.surround * Q)
            }
        }
        if self.missing_pair(FRONT_MID) {
            if self.dst.pair(FRONT) {
                self.route(FRONT_MID, FRONT, 1.)
            } else {
                self.merge(FRONT_MID, CENTER, Q)
            }
        }
        for id in [LFE, LFE2] {
            if !self.missing(id) {
                continue;
            }
            if id == LFE2 && self.dst.has(LFE) {
                self.set(id, LFE, Q)
            } else if self.dst.has(CENTER) {
                self.set(id, CENTER, lfe)
            } else {
                self.split(id, FRONT, lfe * Q)
            }
        }
    }

    // 前方上层和下层首先向同层中置折叠，再向正前方声道折叠。
    fn vertical_front(&mut self) {
        for (pair, mid) in [(TOP_FRONT, TOP_FRONT_CENTER), (BOTTOM_FRONT, BOTTOM_CENTER)] {
            if self.missing_pair(pair) {
                if self.dst.has(mid) {
                    self.merge(pair, mid, Q);
                    self.set(mid, mid, self.center * SQRT_2);
                } else if self.dst.pair(FRONT) {
                    self.route(pair, FRONT, 1.)
                } else {
                    self.merge(pair, CENTER, Q)
                }
            }
            if self.missing(mid) {
                if mid == TOP_FRONT_CENTER && self.dst.pair(TOP_FRONT) {
                    self.split(mid, TOP_FRONT, Q)
                } else if self.dst.has(CENTER) {
                    self.set(mid, CENTER, 1.)
                } else {
                    self.split(mid, FRONT, self.center)
                }
            }
        }
    }

    fn vertical_back(&mut self) {
        if self.missing_pair(TOP_BACK) {
            if self.dst.has(TOP_BACK_CENTER) {
                self.merge(TOP_BACK, TOP_BACK_CENTER, Q)
            } else if self.dst.pair(TOP_FRONT) {
                self.route(TOP_BACK, TOP_FRONT, Q)
            } else if self.dst.pair(BACK) {
                self.route(TOP_BACK, BACK, 1.)
            } else if self.dst.pair(SIDE) {
                self.route(TOP_BACK, SIDE, 1.)
            } else if self.dst.pair(FRONT) {
                self.route(TOP_BACK, FRONT, self.surround)
            } else {
                self.merge(TOP_BACK, CENTER, self.surround * Q)
            }
        }
        if self.missing(TOP_BACK_CENTER) {
            if let Some(pair) = [TOP_BACK, BACK, SIDE]
                .into_iter()
                .find(|&p| self.dst.pair(p))
            {
                self.split(TOP_BACK_CENTER, pair, Q)
            } else if self.dst.pair(FRONT) {
                self.split(TOP_BACK_CENTER, FRONT, 0.5)
            } else {
                self.set(TOP_BACK_CENTER, CENTER, 0.5)
            }
        }
    }

    // 顶部侧声道及正上方声道按可用扬声器数量分配能量。
    fn overhead(&mut self) {
        let front = self.dst.pair(TOP_FRONT);
        let rear = [BACK, SIDE].into_iter().find(|&p| self.dst.pair(p));
        let third = (1f64 / 3.).sqrt();
        if self.missing_pair(TOP_SIDE) {
            if front && self.dst.has(TOP_BACK_CENTER) {
                self.route(TOP_SIDE, TOP_FRONT, (2f64 / 3.).sqrt());
                self.merge(TOP_SIDE, TOP_BACK_CENTER, third);
            } else if front
                && let Some(pair) = [TOP_BACK, BACK, SIDE]
                    .into_iter()
                    .find(|&p| self.dst.pair(p))
            {
                self.route(TOP_SIDE, TOP_FRONT, Q);
                self.route(TOP_SIDE, pair, Q);
            } else if self.dst.pair(SIDE) {
                self.route(TOP_SIDE, SIDE, 1.)
            } else if self.dst.pair(FRONT) {
                self.route(TOP_SIDE, FRONT, self.surround);
                self.route(TOP_SIDE, BACK, Q);
            } else {
                self.merge(TOP_SIDE, CENTER, self.surround * Q)
            }
        }
        if self.missing(TOP_CENTER) {
            if front && self.dst.pair(TOP_BACK) {
                self.split(TOP_CENTER, TOP_FRONT, 0.5);
                self.split(TOP_CENTER, TOP_BACK, 0.5);
            } else if front && self.dst.has(TOP_BACK_CENTER) {
                self.split(TOP_CENTER, TOP_FRONT, third);
                self.set(TOP_CENTER, TOP_BACK_CENTER, third);
            } else if front && let Some(pair) = rear {
                self.split(TOP_CENTER, TOP_FRONT, 0.5);
                self.split(TOP_CENTER, pair, 0.5);
            } else if self.dst.pair(FRONT) {
                self.split(TOP_CENTER, FRONT, 0.5);
                if let Some(pair) = rear {
                    self.split(TOP_CENTER, pair, 0.5)
                }
            } else {
                self.set(TOP_CENTER, CENTER, 0.5)
            }
        }
    }

    fn build(
        mut src: Channels,
        mut dst: Channels,
        levels: [f64; 5],
        mode: i32,
    ) -> Result<[[f64; N]; N], i32> {
        let [center, surround, lfe, peak, volume] = levels;
        if src.count > N
            || dst.count > N
            || peak <= 0.
            || levels.iter().any(|v| !v.is_finite())
            || !(0..=6).contains(&mode)
        {
            return Err(EINVAL);
        }
        dst.clean_downmix(&src);
        src.clean_downmix(&dst);
        let mixed = src.mask != dst.mask;
        if mixed && (!src.symmetric() || !dst.symmetric()) {
            return Err(EINVAL);
        }
        let mut m = Self {
            src,
            dst,
            coeff: [[0.; N]; N],
            center,
            surround,
            mode,
        };
        for i in 0..64 {
            m.set(i, i, 1.)
        }
        if mixed {
            m.horizontal(lfe);
            m.vertical_front();
            m.vertical_back();
            m.overhead();
        }
        let norm = m.coeff[..m.dst.count]
            .iter()
            .map(|row| {
                m.src
                    .slots
                    .iter()
                    .flatten()
                    .map(|&i| row[i].abs())
                    .sum::<f64>()
            })
            .fold(0., f64::max);
        let divisor = if volume < 0. {
            -volume / peak
        } else if norm > peak {
            norm / peak
        } else {
            1.
        };
        if !divisor.is_finite() || divisor == 0. {
            return Err(EINVAL);
        }
        for row in &mut m.coeff[..m.dst.count] {
            for value in &mut row[..m.src.count] {
                *value /= divisor;
                if volume > 0. {
                    *value *= volume
                }
                if !value.is_finite() {
                    return Err(EINVAL);
                }
            }
        }
        Ok(m.coeff)
    }
}

pub(super) fn default_mix(a: Format, b: Format) -> Result<Matrix, i32> {
    let peak = if matches!(b.packed(), 3 | 4) { 1e9 } else { 1. };
    Mixer::build(
        Channels::native(a)?,
        Channels::native(b)?,
        [Q, Q, 0., peak, 1.],
        0,
    )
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
        let (Ok(a), Ok(b)) = (Channels::from_layout(input), Channels::from_layout(output)) else {
            return EINVAL;
        };
        let (rows, cols) = (b.count, a.count);
        if out.is_null()
            || stride < cols as isize
            || stride > i32::MAX as isize
            || (stride as usize)
                .checked_mul(rows)
                .is_none_or(|n| n > isize::MAX as usize / size_of::<f64>())
        {
            return EINVAL;
        }
        let Ok(m) = Mixer::<64>::build(a, b, [c, s, lfe, peak, volume], mode) else {
            return EINVAL;
        };
        for (i, row) in m.iter().take(rows).enumerate() {
            ptr::copy_nonoverlapping(row.as_ptr(), out.add(i * stride as usize), cols)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_unused_slots_and_padding_on_reorder() {
        crate::avutil::isolated(|| {
            use crate::convert::layout::{av_channel_layout_from_string, av_channel_layout_uninit};
            let mut a = Format::default().layout();
            let mut b = Format::default().layout();
            let mut out = [99.; 12];
            // SAFETY: 两个独占布局使用静态名称初始化，矩阵包含三行且每行预留一个保护元素。
            unsafe {
                assert_eq!(
                    av_channel_layout_from_string(&mut a, c"FR+UNSD+FL".as_ptr()),
                    0
                );
                assert_eq!(
                    av_channel_layout_from_string(&mut b, c"UNSD+FL+FR".as_ptr()),
                    0
                );
                assert_eq!(
                    swr_build_matrix2(
                        &a,
                        &b,
                        Q,
                        Q,
                        0.,
                        1.,
                        0.5,
                        out.as_mut_ptr(),
                        4,
                        0,
                        null_mut()
                    ),
                    0
                );
                assert_eq!(out, [0., 0., 0., 99., 0., 0., 0.5, 99., 0.5, 0., 0., 99.]);
                out.fill(51.);
                assert_eq!(
                    swr_build_matrix2(&a, &b, Q, Q, 0., 1., 1., out.as_mut_ptr(), 2, 0, null_mut()),
                    EINVAL
                );
                assert_eq!(out, [51.; 12]);
                av_channel_layout_uninit(&mut a);
                av_channel_layout_uninit(&mut b);
            }
        });
    }

    #[test]
    fn dolby_and_peak_limit_use_physical_channels() {
        let ids = [0, 1, 2, 3, 4, 5];
        let source = || Channels::new(6, |i| ids[i]).unwrap();
        let stereo = || Channels::new(2, |i| i as i32).unwrap();
        let down = Mixer::<8>::build(source(), stereo(), [Q, Q, 0., 100., 1.], 2).unwrap();
        assert_eq!(down[0][2], Q);
        assert!((down[0][4] + (0.75f64).sqrt()).abs() < 1e-14);
        assert!((down[1][4] - 0.5).abs() < 1e-14);
        let normalized = Mixer::<8>::build(source(), stereo(), [Q, Q, 0., 1., 1.], 0).unwrap();
        assert!((normalized[0].iter().sum::<f64>() - 1.).abs() < 1e-14);
        assert!(Mixer::<8>::build(source(), stereo(), [Q, Q, 0., 0., 1.], 0).is_err());
        let asymmetric = Channels::new(2, |i| [0, 2][i]).unwrap();
        assert!(Mixer::<8>::build(asymmetric, stereo(), [Q, Q, 0., 1., 1.], 0).is_err());
    }
}

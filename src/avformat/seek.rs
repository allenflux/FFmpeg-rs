// SPDX-License-Identifier: LGPL-2.1-or-later
//! 只在容器已有可随机访问的样本索引时定位。成功后按解码顺序继续交错读取各流。

use super::*;
use rff_format::SampleIndex;

const BACKWARD: i32 = 1;
const ANY: i32 = 4;
const DISCARD_ALL: i32 = 48;
const MICROS: Ratio = Ratio {
    num: 1,
    den: 1_000_000,
};

// 采用有符号 128 位中间值，支持负时间戳，避免 MIN/MAX 在换算时溢出。
fn ticks(ts: i64, src: Ratio, dst: Ratio, round: i32) -> Result<i64, i32> {
    if src.num <= 0 || src.den <= 0 || dst.num <= 0 || dst.den <= 0 {
        return Err(EINVAL);
    }
    let n = i128::from(ts) * i128::from(src.num) * i128::from(dst.den);
    let d = i128::from(src.den) * i128::from(dst.num);
    let value = match round {
        -1 => n.div_euclid(d),
        1 => -(-n).div_euclid(d),
        _ => (n + n.signum() * (d / 2)) / d,
    };
    Ok(value.clamp(i64::MIN.into(), i64::MAX.into()) as i64)
}

#[derive(Clone, Copy)]
struct Window {
    min: i64,
    ts: i64,
    max: i64,
}

impl Window {
    fn closest(ts: i64) -> Self {
        Self {
            min: i64::MIN,
            ts,
            max: i64::MAX,
        }
    }

    fn convert(self, dst: Ratio) -> Result<Self, i32> {
        Ok(Self {
            min: if self.min == i64::MIN {
                i64::MIN
            } else {
                ticks(self.min, MICROS, dst, 1)?
            },
            ts: ticks(self.ts, MICROS, dst, 0)?,
            max: if self.max == i64::MAX {
                i64::MAX
            } else {
                ticks(self.max, MICROS, dst, -1)?
            },
        })
    }
}

// B 帧的显示时间在解码顺序中不一定单调。向前找同步帧优先使用索引，
// 其他情况只检查索引中的时间戳，不读媒体负载，也不另建样本表。
fn choose(
    index: &dyn SampleIndex,
    stream: usize,
    w: Window,
    sync: bool,
) -> Result<Option<u64>, i32> {
    if sync && w.max == w.ts {
        return match index.sync_at_or_before(stream, w.ts) {
            Some(pos) if index.sample_info(stream, pos).ok_or(INVALID)?.pts >= w.min => {
                Ok(Some(pos))
            }
            _ => Ok(None),
        };
    }
    let mut best = None;
    for pos in 0..index.sample_count(stream) {
        let sample = index.sample_info(stream, pos).ok_or(INVALID)?;
        let pts = sample.pts;
        if (sync && !sample.sync) || pts < w.min || pts > w.max {
            continue;
        }
        let score = (pts.abs_diff(w.ts), pts, pos);
        if best.is_none_or(|prev| score < prev) {
            best = Some(score);
            if pts == w.ts {
                break;
            }
        }
    }
    Ok(best.map(|(_, _, pos)| pos))
}

impl Input {
    fn seek(&mut self, stream: i32, mut w: Window, flags: i32, ranged: bool) -> Result<(), i32> {
        if w.min > w.ts || w.ts > w.max || stream < -1 || stream >= self.tracks.len() as i32 {
            return Err(EINVAL);
        }
        // 按字节、帧号、音频预卷和未知标志均无支持，禁止将其误当时间戳使用。
        if flags & !(BACKWARD | ANY) != 0 {
            return Err(ENOSYS);
        }
        let index = self.demux.sample_index().ok_or(ENOSYS)?;
        let selected = if stream == -1 {
            self.tracks
                .iter()
                .enumerate()
                .filter(|(i, t)| t.stream.discard < DISCARD_ALL && index.sample_count(*i) > 0)
                .max_by_key(|(i, t)| {
                    (
                        t.params.codec_type == 0,
                        t.params.codec_type == 1,
                        t.stream.disposition & 1,
                        std::cmp::Reverse(*i),
                    )
                })
                .map(|(i, _)| i)
                .ok_or(NO_STREAM)?
        } else {
            stream as usize
        };
        let reference = &self.tracks[selected];
        let base = reference.stream.time_base;
        if reference.stream.discard >= DISCARD_ALL || base.num <= 0 || base.den <= 0 {
            return Err(EINVAL);
        }
        if stream == -1 {
            w = w.convert(base)?;
        }
        // 新接口只看允许区间，按约定忽略 BACKWARD。旧接口则由方向决定区间。
        if !ranged {
            if flags & BACKWARD != 0 {
                w.max = w.ts;
            } else {
                w.min = w.ts;
            }
        }
        let key_only = |t: &Track| flags & ANY == 0 && t.params.codec_type == 0;
        let start = match choose(index, selected, w, key_only(reference))? {
            Some(pos) => pos,
            // 与 MOV 解复用器一致，旧接口向后定位到起点以前时退回第一个可解样本。
            None if !ranged && flags & BACKWARD != 0 => {
                choose(index, selected, Window::closest(w.ts), key_only(reference))?
                    .ok_or(INVALID)?
            }
            None => return Err(INVALID),
        };
        let anchor = index.sample_info(selected, start).ok_or(INVALID)?.pts;
        let mut tracks = Vec::new();
        tracks
            .try_reserve_exact(self.tracks.len())
            .map_err(|_| ENOMEM)?;
        for (i, t) in self.tracks.iter().enumerate() {
            if t.stream.discard >= DISCARD_ALL || index.sample_count(i) == 0 {
                continue;
            }
            let tb = t.stream.time_base;
            let first = if i == selected {
                start
            } else {
                // 其他流优先从目标之前最近的可解样本起读。延迟起播的流从首个有效样本开始。
                let ts = ticks(anchor, base, tb, 0)?;
                let before = Window {
                    max: ts,
                    ..Window::closest(ts)
                };
                match choose(index, i, before, key_only(t))? {
                    Some(pos) => pos,
                    None => choose(index, i, Window::closest(ts), key_only(t))?
                        .unwrap_or(index.sample_count(i)),
                }
            };
            tracks.push((i, first, tb.num, tb.den));
        }
        // 构建成功才替换，定位失败时原有读取位置仍然有效。
        self.cursor = Some(crate::index::Cursor::new(index, tracks).map_err(media_error)?);
        Ok(())
    }
}

unsafe fn seek(p: *mut Context, stream: i32, w: Window, flags: i32, ranged: bool) -> i32 {
    // SAFETY: 非空上下文来自本库，调用者在定位过程中独占该上下文。
    let Some(c) = (unsafe { p.as_mut() }) else {
        return EINVAL;
    };
    let Some(input) = c.input.as_mut() else {
        return EINVAL;
    };
    let flags = if ranged { flags | c.seek_flags } else { flags };
    match catch_unwind(AssertUnwindSafe(|| input.seek(stream, w, flags, ranged))) {
        Ok(Ok(())) => 0,
        Ok(Err(code)) => code,
        Err(_) => INVALID,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_seek_frame(p: *mut Context, stream: i32, ts: i64, flags: i32) -> i32 {
    // SAFETY: 调用者保证 p 指向已打开的独占输入，定位后由调用者刷新外部解码器。
    unsafe { seek(p, stream, Window::closest(ts), flags, false) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_seek_file(
    p: *mut Context,
    stream: i32,
    min: i64,
    ts: i64,
    max: i64,
    flags: i32,
) -> i32 {
    // SAFETY: 上下文所有权与 av_seek_frame 相同，区间在查询索引前验证。
    unsafe { seek(p, stream, Window { min, ts, max }, flags, true) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rff_format::SampleInfo;

    struct Reordered;

    impl SampleIndex for Reordered {
        fn sample_count(&self, _: usize) -> u64 {
            4
        }
        fn sample_info(&self, _: usize, pos: u64) -> Option<SampleInfo> {
            Some(SampleInfo {
                pts: *[0, 20, 10, 30].get(pos as usize)?,
                dts: (pos as i64 - 1) * 10,
                sync: matches!(pos, 0 | 3),
                offset: pos,
                duration: 10,
                size: 1,
            })
        }
        fn read_sample(&mut self, _: usize, _: u64) -> rff_core::Result<rff_core::Packet> {
            panic!("定位期间不应读取媒体负载")
        }
        fn sync_at_or_before(&self, _: usize, ts: i64) -> Option<u64> {
            (ts >= 0).then_some(if ts < 30 { 0 } else { 3 })
        }
    }

    #[test]
    fn pts_search_respects_direction_keys_and_range() {
        let before = Window {
            max: 19,
            ..Window::closest(19)
        };
        let after = Window {
            min: 19,
            ..Window::closest(19)
        };
        let narrow = Window {
            min: 18,
            max: 21,
            ts: 19,
        };
        assert_eq!(choose(&Reordered, 0, before, true), Ok(Some(0)));
        assert_eq!(choose(&Reordered, 0, after, true), Ok(Some(3)));
        assert_eq!(choose(&Reordered, 0, before, false), Ok(Some(2)));
        assert_eq!(choose(&Reordered, 0, narrow, true), Ok(None));
        assert_eq!(choose(&Reordered, 0, narrow, false), Ok(Some(1)));
    }

    #[test]
    fn negative_times_and_extreme_ranges() {
        let ms = Ratio { num: 1, den: 1000 };
        let range = Window {
            min: -1999,
            ts: -1200,
            max: -3,
        }
        .convert(ms)
        .unwrap();
        assert_eq!((range.min, range.ts, range.max), (-1, -1, -1));
        let from = Ratio {
            num: i32::MAX,
            den: 1,
        };
        let to = Ratio {
            num: 1,
            den: i32::MAX,
        };
        assert_eq!(ticks(i64::MIN, from, to, 0), Ok(i64::MIN));
        assert_eq!(ticks(i64::MAX, from, to, 0), Ok(i64::MAX));
        assert_eq!(ticks(0, ZERO, to, 0), Err(EINVAL));
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later
//! 只在容器已有可随机访问的样本索引时定位。成功后按解码顺序继续交错读取各流。

use super::*;
use rff_format::SampleIndex;

const BACKWARD: i32 = 1;
const ANY: i32 = 4;
pub(super) const PREROLL: i32 = 16;
const DISCARD_ALL: i32 = 48;
const MICROS: Ratio = Ratio {
    num: 1,
    den: 1_000_000,
};

// AVDictionary 中的标志支持整体赋值以及 +、- 的增量更新。
pub(super) fn parse(mut value: &str, old: i32) -> Result<i32, i32> {
    if value.is_empty() {
        return Err(EINVAL);
    }
    let mut bits = if value.starts_with(['+', '-']) {
        old
    } else {
        0
    };
    while !value.is_empty() {
        let remove = value.starts_with('-');
        if value.starts_with(['+', '-']) {
            value = &value[1..];
        }
        let end = value.find(['+', '-']).unwrap_or(value.len());
        let bit = match &value[..end] {
            "any" => ANY,
            "preroll" => PREROLL,
            name => name.parse::<i32>().ok().filter(|v| *v >= 0).ok_or(EINVAL)?,
        };
        if remove {
            bits &= !bit;
        } else {
            bits |= bit;
        }
        value = &value[end..];
    }
    Ok(bits)
}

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

// 上游 mov_seek_stream：把请求的 PTS 减去 (min_corrected_pts + dts_shift) 换算到 DTS 索引，
// 跳过被编辑表标记为丢弃的前导包，并按 av_index_search_timestamp 的方向查找同步/任意样本。
fn mov_seek_sample(
    index: &dyn SampleIndex,
    stream: usize,
    ts: i64,
    shift: i64,
    key_only: bool,
    backward: bool,
    discard_before: Option<i64>,
) -> Result<Option<u64>, i32> {
    let count = index.sample_count(stream);
    if count == 0 {
        return Ok(None);
    }
    let first_dts = index.sample_info(stream, 0).ok_or(INVALID)?.dts;
    let target = ts.saturating_sub(shift);
    let (mut lo, mut hi) = (0u64, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let dts = index.sample_info(stream, mid).ok_or(INVALID)?.dts;
        if dts < target || (backward && dts == target) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let usable = |info: rff_format::SampleInfo| {
        let discarded =
            discard_before.is_some_and(|start| info.pts.saturating_add(info.duration) <= start);
        !discarded && (!key_only || info.sync)
    };
    let found = if backward {
        let mut pos = lo;
        let mut hit = None;
        while pos > 0 {
            pos -= 1;
            let info = index.sample_info(stream, pos).ok_or(INVALID)?;
            if usable(info) {
                hit = Some(pos);
                break;
            }
        }
        hit
    } else {
        let mut pos = lo;
        let mut hit = None;
        while pos < count {
            let info = index.sample_info(stream, pos).ok_or(INVALID)?;
            if usable(info) {
                hit = Some(pos);
                break;
            }
            pos += 1;
        }
        hit
    };
    // 与上游 mov_seek_stream 一致：落点早于首条索引项时退回第 0 条样本。
    if found.is_none() && target < first_dts {
        return Ok(Some(0));
    }
    Ok(found)
}

impl Input {
    fn seek(&mut self, stream: i32, mut w: Window, flags: i32, ranged: bool) -> Result<(), i32> {
        if w.min > w.ts || w.ts > w.max {
            return Err(-1);
        }
        if stream < -1 || stream >= self.tracks.len() as i32 {
            return Err(EINVAL);
        }
        let ogg = matches!(self.demux, Source::Ogg(_));
        if ogg && flags & 2 != 0 {
            if let Source::Ogg(reader) = &mut self.demux {
                reader.seek(w.min, w.ts, w.max, true, false);
            }
            self.clear_packets();
            return Ok(());
        }
        // MOV 公开接口设置了 AVFMT_NO_BYTE_SEEK，上游从通用入口返回 -1。
        if flags & 2 != 0 && self.demux.sample_index().is_some() {
            return Err(-1);
        }
        // 不把按字节、帧号或未知标志的请求误当作时间戳。
        if flags & !(BACKWARD | ANY | PREROLL) != 0 {
            return Err(ENOSYS);
        }

        let selected = if stream == -1 && matches!(self.demux, Source::Other(_)) {
            let index = self.demux.sample_index().ok_or(ENOSYS)?;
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
            stream.max(0) as usize
        };
        let reference = &self.tracks[selected];
        let base = reference.stream.time_base;
        if reference.stream.discard >= DISCARD_ALL || base.num <= 0 || base.den <= 0 {
            return Err(EINVAL);
        }
        // 预卷以参与读取的所有音轨中最长的一段为准。向上取整，保证不少读一个样本。
        let requested_base = if stream == -1 { MICROS } else { base };
        let original_ts = w.ts;
        if ogg && !ranged {
            if flags & BACKWARD != 0 {
                w.max = w.ts;
            } else if flags & PREROLL == 0 {
                w.min = w.ts;
            }
        }
        if flags & PREROLL != 0 {
            let mut advance = 0;
            for t in &self.tracks {
                let par = &t.params;
                if t.stream.discard >= DISCARD_ALL
                    || par.codec_type != 1
                    || par.sample_rate <= 0
                    || par.seek_preroll <= 0
                {
                    continue;
                }
                let samples = Ratio {
                    num: 1,
                    den: par.sample_rate,
                };
                advance = advance.max(ticks(par.seek_preroll.into(), samples, requested_base, 1)?);
            }
            let beginning = if stream == -1 {
                self.tracks
                    .iter()
                    .filter_map(|t| {
                        (t.stream.start_time != NOPTS)
                            .then(|| ticks(t.stream.start_time, t.stream.time_base, MICROS, 0).ok())
                            .flatten()
                    })
                    .min()
                    .unwrap_or(NOPTS)
            } else {
                reference.stream.start_time
            };
            let target =
                w.ts.saturating_sub(advance)
                    .max(w.min)
                    .max(beginning.min(w.ts));
            if ogg && !ranged && flags & BACKWARD == 0 {
                w.min = target;
            }
            if w.max != i64::MAX {
                w.max = w.max.saturating_sub(w.ts.saturating_sub(target));
            }
            w.ts = target;
        }
        let requested = w.ts;
        if stream == -1 {
            w = w.convert(base)?;
        }
        if let Source::Wave(reader) = &mut self.demux {
            reader.seek(w.ts)?;
            if let Some(state) = self.tracks[0].stream.aux.as_mut() {
                state.flush();
            }
            self.clear_packets();
            return Ok(());
        }
        if let Source::Ogg(reader) = &mut self.demux {
            reader.seek(w.min, w.ts, w.max, false, flags & PREROLL != 0);
            self.clear_packets();
            return Ok(());
        }
        if let Source::Adts(reader) = &mut self.demux {
            let back = if ranged {
                w.ts.abs_diff(w.min) > w.ts.abs_diff(w.max)
            } else {
                flags & BACKWARD != 0
            };
            self.budget
                .store(crate::limits::memory_bytes() / 8, Ordering::Relaxed);
            let mut ok = reader.seek_packet(w.ts, back).map_err(io_error)?;
            if !ok && original_ts != requested {
                ok = reader
                    .seek_packet(ticks(original_ts, requested_base, base, 0)?, back)
                    .map_err(io_error)?;
            }
            if !ok {
                return Err(-1);
            }
            let t = &mut self.tracks[0];
            t.seek_skip = if flags & PREROLL != 0 {
                t.params.seek_preroll
            } else {
                0
            };
            self.clear_packets();
            return Ok(());
        }
        let index = self.demux.sample_index().ok_or(ENOSYS)?;
        let is_mov = self.name.as_bytes() == b"mov,mp4,m4a,3gp,3g2,mj2";
        let key_only = |t: &Track| flags & ANY == 0 && t.params.codec_type == 0;
        let discard_before = |t: &Track| {
            (!index.edit_list(t.stream.index as usize).is_empty()
                && t.params.initial_padding > 0
                && t.stream.start_time != NOPTS)
                .then_some(t.stream.start_time)
        };
        let backward = if ranged {
            w.ts.abs_diff(w.min) > w.ts.abs_diff(w.max)
        } else {
            flags & BACKWARD != 0
        };
        // MOV 只有 read_seek 接口；avformat_seek_file 先由区间确定方向，再走旧的单点接口。
        let fallback = ranged && w.ts != w.min && w.ts != w.max;
        let (orig_min, orig_max) = (w.min, w.max);
        w = Window::closest(w.ts);
        if backward {
            w.max = w.ts;
        } else {
            w.min = w.ts;
        }
        let mut dir = backward;
        let start = if is_mov {
            let mut chosen = mov_seek_sample(
                index,
                selected,
                w.ts,
                reference.mov_seek_shift,
                key_only(reference),
                dir,
                discard_before(reference),
            )?;
            if chosen.is_none() && fallback {
                let bound = if dir { orig_max } else { orig_min };
                if mov_seek_sample(
                    index,
                    selected,
                    bound,
                    reference.mov_seek_shift,
                    key_only(reference),
                    dir,
                    discard_before(reference),
                )?
                .is_some()
                {
                    dir = !dir;
                    chosen = mov_seek_sample(
                        index,
                        selected,
                        w.ts,
                        reference.mov_seek_shift,
                        key_only(reference),
                        dir,
                        discard_before(reference),
                    )?;
                }
            }
            chosen.ok_or(-1)?
        } else {
            let chosen = choose(index, selected, w, key_only(reference))?;
            match chosen {
                Some(pos) => pos,
                None if backward || fallback => {
                    choose(index, selected, Window::closest(w.ts), key_only(reference))?
                        .ok_or(INVALID)?
                }
                None => return Err(-1),
            }
        };
        let anchor = index.sample_info(selected, start).ok_or(INVALID)?.dts;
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
                // 其他流从主流落点的 DTS 起按同一方向查找，保留首包预卷和 B 帧对应的音频。
                let ts = ticks(anchor, base, tb, 0)?;
                if is_mov {
                    mov_seek_sample(
                        index,
                        i,
                        ts,
                        t.mov_seek_shift,
                        key_only(t),
                        dir,
                        discard_before(t),
                    )?
                    .unwrap_or(index.sample_count(i))
                } else {
                    let mut window = Window::closest(ts);
                    if dir {
                        window.max = ts;
                    } else {
                        window.min = ts;
                    }
                    choose(index, i, window, key_only(t))?.unwrap_or(if dir {
                        0
                    } else {
                        index.sample_count(i)
                    })
                }
            };
            tracks.push((i, first, tb.num, tb.den));
        }
        // 构建成功才替换，定位失败时原有读取位置仍然有效。
        let cursor = if is_mov {
            crate::index::Cursor::new_mov(index, tracks.iter().copied())
        } else {
            crate::index::Cursor::new(index, tracks.iter().copied())
        }
        .map_err(media_error)?;
        self.cursor = Some(cursor);
        self.clear_packets();
        for (i, first, _, _) in tracks {
            let t = &mut self.tracks[i];
            if let Some(state) = t.stream.aux.as_mut() {
                state.flush();
            }
            t.next_sample = first;
            t.last_stsd_index = usize::MAX;
            // 首包已有 initial_padding。定位到起点时不能在有效音频上再次扣减预卷。
            let past_start = t.stream.start_time == NOPTS
                || i128::from(requested)
                    * i128::from(requested_base.num)
                    * i128::from(t.stream.time_base.den)
                    > i128::from(t.stream.start_time)
                        * i128::from(t.stream.time_base.num)
                        * i128::from(requested_base.den);
            t.seek_skip = if flags & PREROLL != 0 && first != 0 && past_start {
                t.params.seek_preroll.max(0)
            } else {
                0
            };
        }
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
    let flags = if ranged || matches!(input.demux, Source::Ogg(_)) {
        flags | (c.seek_flags & (ANY | PREROLL))
    } else {
        flags
    };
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

    #[test]
    fn mov_seek_uses_shifted_dts_keys_and_rejects_forward_past_end() {
        // 类似 test_iibbibb：shift = 20，关键帧在 pos 0(dts=-20,pts=0) 与 pos 3(dts=10,pts=40)。
        struct Shifted;
        impl SampleIndex for Shifted {
            fn sample_count(&self, _: usize) -> u64 {
                5
            }
            fn sample_info(&self, _: usize, pos: u64) -> Option<SampleInfo> {
                let rows = [
                    (-20, 0, true),
                    (-10, 30, true),
                    (0, 20, false),
                    (10, 40, true),
                    (20, 35, false),
                ];
                let &(dts, pts, sync) = rows.get(pos as usize)?;
                Some(SampleInfo {
                    pts,
                    dts,
                    sync,
                    offset: pos,
                    duration: 10,
                    size: 1,
                })
            }
            fn read_sample(&mut self, _: usize, _: u64) -> rff_core::Result<rff_core::Packet> {
                panic!("定位期间不应读取媒体负载")
            }
            fn sync_at_or_before(&self, _: usize, _: i64) -> Option<u64> {
                None
            }
        }
        // 后向请求 ts=35 -> target=15 -> 落在 dts=10 (pos=3)，而非因 pts=40>35 退回 pos=1。
        assert_eq!(
            mov_seek_sample(&Shifted, 0, 35, 20, true, true, None),
            Ok(Some(3))
        );
        // 前向请求 ts=35 -> target=15 -> 超过末个关键帧 dts=10，必须返回 None（错误）。
        assert_eq!(
            mov_seek_sample(&Shifted, 0, 35, 20, true, false, None),
            Ok(None)
        );
        // 允许非关键帧（ANY）时前向 ts=35 -> target=15 落在 dts=20 (pos=4)。
        assert_eq!(
            mov_seek_sample(&Shifted, 0, 35, 20, false, false, None),
            Ok(Some(4))
        );
        // 早于首样本 DTS 时退回 pos=0。
        assert_eq!(
            mov_seek_sample(&Shifted, 0, -50, 20, true, true, None),
            Ok(Some(0))
        );
        // 丢弃前导包（pts + dur <= start_time）应被跳过。
        assert_eq!(
            mov_seek_sample(&Shifted, 0, 0, 20, true, false, Some(10)),
            Ok(Some(1))
        );
    }
}

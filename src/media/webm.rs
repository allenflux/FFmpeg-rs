//! Matroska 的轨道默认帧时长使用纳秒；容器的时间刻度通常仅为毫秒。
//! 从有界探测窗口提取原始精度，避免把 30000/1001 fps 误认为每帧正好 33 ms。
use rff_core::Rational;

pub(crate) mod packets;

pub(crate) fn number(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || bytes.len() > 8 {
        return None;
    }
    Some(bytes.iter().fold(0u64, |v, b| (v << 8) | u64::from(*b)))
}

// EBML 元素 ID 保留长度标记，长度值去掉标记。标量缺损时放弃该字段，
// 只有文件头外层的 Segment 才允许跨越探测边界或使用未知长度。
pub(crate) fn elements(mut bytes: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    std::iter::from_fn(move || {
        let n = bytes.first()?.leading_zeros() as usize + 1;
        if n > 4 {
            return None;
        }
        let id = number(bytes.get(..n)?)? as u32;
        let m = bytes.get(n)?.leading_zeros() as usize + 1;
        if m > 8 {
            return None;
        }
        let size = number(bytes.get(n..n + m)?)? & ((1u64 << (7 * m)) - 1);
        let mut len = usize::try_from(size).ok()?;
        let payload = bytes.get(n + m..)?;
        if id == 0x18538067 {
            len = len.min(payload.len());
        }
        let item = payload.get(..len)?;
        bytes = &payload[len..];
        Some((id, item))
    })
}

pub(crate) fn find(bytes: &[u8], key: u32) -> Option<&[u8]> {
    elements(bytes).find_map(|(id, b)| (id == key).then_some(b))
}

fn video_period(track: &[u8]) -> Option<Rational> {
    if number(find(track, 0x83)?)? != 1 {
        return None;
    }
    let mut ns = find(track, 0x23e383).and_then(number).unwrap_or(0);
    if ns == 0 {
        // 旧版 WebM 写入的是 Video.FrameRate 浮点数，先转换到纳秒再规约。
        let rate = find(find(track, 0xe0)?, 0x2383e3)?;
        let fps = match rate.len() {
            4 => f64::from(f32::from_be_bytes(rate.try_into().ok()?)),
            8 => f64::from_be_bytes(rate.try_into().ok()?),
            _ => return None,
        };
        if !fps.is_finite() || fps <= 0. {
            return None;
        }
        ns = (1e9 / fps) as u64;
    }
    if ns == 0 {
        return None;
    }
    let (rate, _) = crate::utility::reduce(1_000_000_000, i128::from(ns), 30_000);
    (rate.num > 0 && rate.den > 0).then(|| Rational::new(rate.den, rate.num))
}

pub(crate) fn periods(head: &[u8]) -> Vec<Option<Rational>> {
    let Some(tracks) = find(head, 0x18538067).and_then(|seg| find(seg, 0x1654ae6b)) else {
        return vec![];
    };
    elements(tracks)
        .filter(|(id, _)| *id == 0xae)
        .take(1024)
        .map(|(_, track)| video_period(track))
        .collect()
}

// 无 DefaultDuration 的旧视频按 FFmpeg ff_rfps_calculate 的标准帧率集合探测。
// 首帧只用来计算时间差，比较两种起始相位的舍入误差方差，避免抹平丢帧间隙。
pub(super) fn estimate(stamps: &[i64], tb: Rational) -> Option<Rational> {
    if stamps.len() < 3 || tb.num <= 0 || tb.den <= 0 {
        return None;
    }
    let n = (stamps.len() - 1) as f64;
    let mean = stamps.last()?.checked_sub(stamps[0])? as f64 * tb.as_f64() / n;
    let gcd = stamps
        .windows(2)
        .skip(3)
        .fold(0i64, |v, w| crate::av_gcd(v, w[1].saturating_sub(w[0])));
    fn reduce(a: i128, b: i128) -> Rational {
        let q = crate::utility::reduce(a, b, i64::from(i32::MAX)).0;
        Rational::new(q.num, q.den)
    }
    if n > 15. && gcd > (i64::from(tb.den) / (500 * i64::from(tb.num))).max(1) {
        return Some(reduce(i128::from(tb.num) * i128::from(gcd), tb.den.into()));
    }
    let rates = (12..=360)
        .map(|i| i * 1001)
        .chain((31..=60).chain([80, 120, 240]).map(|i| i * 12012))
        .chain([24, 30, 60, 12, 15, 48].map(|i| i * 12000));
    let mut best = 0.01;
    let mut found = None;
    for rate in rates {
        let fps = f64::from(rate) / 12012.;
        if mean * fps < 0.8 || fps * tb.as_f64() >= 1.01 {
            continue;
        }
        for phase in [0., 0.5] {
            let (mut sum, mut squares) = (0., 0.);
            for &stamp in &stamps[1..] {
                let x = stamp as f64 * tb.as_f64() * fps + phase;
                let delta = x - x.round_ties_even();
                sum += delta;
                squares += delta * delta;
            }
            let error = squares / n - (sum / n).powi(2);
            if error < best && best > 1e-9 {
                best = error;
                found = Some(rate);
            }
        }
    }
    found.map(|rate| reduce(12012, rate.into()))
}

// 探测只看前 24 个有效时间戳。包会依次返回原分发器，不构造整部影片的索引。
pub(super) fn probe(
    demux: &mut dyn rff_format::Demuxer,
    stream: &rff_format::Stream,
    periods: &mut Vec<Option<Rational>>,
) -> super::Result<std::collections::VecDeque<rff_core::Packet>> {
    let mut pending = std::collections::VecDeque::new();
    let mut budget = (crate::limits::memory_bytes() / 32).min(8 << 20);
    let mut stamps = Vec::new();
    while pending.len() < 96 && stamps.len() < 24 && budget > 0 {
        let p = match demux.read_packet() {
            Ok(p) => p,
            Err(rff_core::Error::Eof) => break,
            Err(e) => return Err(e.into()),
        };
        if p.data.len() > crate::limits::memory_bytes() / 8 {
            return Err("WebM 探测包超过内存预算".into());
        }
        budget = budget.saturating_sub(p.data.capacity() + size_of::<rff_core::Packet>());
        if p.stream_index == stream.index
            && let Some(t) = p.dts.or(p.pts)
            && stamps.last().is_none_or(|&prev| prev < t)
        {
            stamps.push(t);
        }
        pending.push_back(p);
    }
    if stream.index >= periods.len() {
        periods.resize(stream.index + 1, None);
    }
    periods[stream.index] = estimate(&stamps, stream.time_base);
    Ok(pending)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn estimates_only_with_enough_timestamps() {
        let tb = Rational::new(1, 1000);
        assert_eq!(estimate(&[0, 40], tb), None);
        assert_eq!(
            estimate(&[0, 40, 80, 120, 160, 200], tb),
            Some(Rational::new(1, 25))
        );
        assert_eq!(
            estimate(&[0, 33, 66, 100, 133, 166, 200, 233, 266, 300], tb),
            Some(Rational::new(1001, 30000))
        );
    }
    #[test]
    fn handles_fractional_and_truncated_tracks() {
        let mut header = vec![
            0x18, 0x53, 0x80, 0x67, 0xff, 0x16, 0x54, 0xae, 0x6b, 0x93, 0xae, 0x91, 0x83, 0x81, 1,
            0xe0, 0x8c, 0x23, 0x83, 0xe3, 0x88,
        ];
        header.extend((30000.0f64 / 1001.).to_be_bytes());
        assert_eq!(periods(&header), [Some(Rational::new(1001, 30000))]);
        for end in 0..header.len() {
            assert!(periods(&header[..end]).is_empty());
        }
        assert_eq!(
            video_period(&[0x83, 0x81, 1, 0x23, 0xe3, 0x83, 0x84, 2, 98, 90, 0]),
            Some(Rational::new(1, 25))
        );
    }
}

//! 索引定位后只保留每条流的下一条索引项，按解码时间或 MOV 偏移窗口交错取包。
use rff_core::{Error, Packet, Result};
use rff_format::SampleIndex;
use std::{
    cmp::{Ordering, Reverse},
    collections::BinaryHeap,
};

const MOV_INTERLEAVE_US: u64 = 1_000_000;

#[derive(Clone, Copy, Eq, PartialEq)]
struct Entry {
    stream: usize,
    sample: u64,
    num: i32,
    den: i32,
    dts: i64,
    offset: u64,
    size: u32,
}

impl Entry {
    // 与上游 mov_find_next_sample 一致，把轨道 DTS 换算到 AV_TIME_BASE（微秒），半值远离零舍入。
    fn dts_us(self) -> i64 {
        let n = i128::from(self.dts) * i128::from(self.num) * 1_000_000;
        let d = i128::from(self.den);
        let v = (n + n.signum() * (d / 2)) / d;
        v.clamp(i64::MIN.into(), i64::MAX.into()) as i64
    }
}

impl Ord for Entry {
    fn cmp(&self, other: &Self) -> Ordering {
        // 时间基不同的两条轨道不能直接比较 DTS，交叉乘法可容纳在 i128 内。
        let lhs = i128::from(self.dts) * i128::from(self.num) * i128::from(other.den);
        let rhs = i128::from(other.dts) * i128::from(other.num) * i128::from(self.den);
        let key = |e: &Self| (e.offset, e.stream, e.sample, e.num, e.den, e.size);
        lhs.cmp(&rhs).then_with(|| key(self).cmp(&key(other)))
    }
}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

enum Queue {
    ByDts(BinaryHeap<Reverse<Entry>>),
    // 上游 mov_find_next_sample 在 1 秒 DTS 差内按文件偏移优先，该关系不具传递性，
    // 按流号顺序线性扫描即可精确对齐且不破坏堆不变式。
    Mov(Vec<Entry>),
}

pub(crate) struct Cursor(Queue);

impl Cursor {
    pub(crate) fn new(
        index: &dyn SampleIndex,
        tracks: impl IntoIterator<Item = (usize, u64, i32, i32)>,
    ) -> Result<Self> {
        Self::build(index, tracks, Queue::ByDts(BinaryHeap::new()))
    }

    pub(crate) fn new_mov(
        index: &dyn SampleIndex,
        tracks: impl IntoIterator<Item = (usize, u64, i32, i32)>,
    ) -> Result<Self> {
        Self::build(index, tracks, Queue::Mov(Vec::new()))
    }

    fn build(
        index: &dyn SampleIndex,
        tracks: impl IntoIterator<Item = (usize, u64, i32, i32)>,
        queue: Queue,
    ) -> Result<Self> {
        let mut cursor = Self(queue);
        for (stream, sample, num, den) in tracks {
            if num <= 0 || den <= 0 {
                return Err(Error::invalid("无效的轨道时间基"));
            }
            if let Some(entry) = Self::entry(index, stream, sample, num, den)? {
                match &mut cursor.0 {
                    Queue::ByDts(heap) => heap.push(Reverse(entry)),
                    Queue::Mov(entries) => entries.push(entry),
                }
            }
        }
        Ok(cursor)
    }

    fn entry(
        index: &dyn SampleIndex,
        stream: usize,
        sample: u64,
        num: i32,
        den: i32,
    ) -> Result<Option<Entry>> {
        if sample == index.sample_count(stream) {
            return Ok(None);
        }
        let info = index
            .sample_info(stream, sample)
            .ok_or_else(|| Error::invalid("轨道索引不完整"))?;
        Ok(Some(Entry {
            stream,
            sample,
            num,
            den,
            dts: info.dts,
            offset: info.offset,
            size: info.size,
        }))
    }

    pub(crate) fn read(&mut self, index: &mut dyn SampleIndex) -> Result<Packet> {
        match &mut self.0 {
            Queue::ByDts(heap) => {
                let &Reverse(e) = heap.peek().ok_or(Error::Eof)?;
                if e.size as usize > crate::limits::memory_bytes() / 8 {
                    return Err(Error::invalid("索引记录的媒体包超过内存预算"));
                }
                let pkt = index.read_sample(e.stream, e.sample)?;
                heap.pop();
                if let Some(next) = Self::entry(index, e.stream, e.sample + 1, e.num, e.den)? {
                    heap.push(Reverse(next));
                }
                Ok(pkt)
            }
            Queue::Mov(entries) => {
                let Some((best_idx, e)) = select_mov(entries) else {
                    return Err(Error::Eof);
                };
                if e.size as usize > crate::limits::memory_bytes() / 8 {
                    return Err(Error::invalid("索引记录的媒体包超过内存预算"));
                }
                let pkt = index.read_sample(e.stream, e.sample)?;
                if let Some(next) = Self::entry(index, e.stream, e.sample + 1, e.num, e.den)? {
                    entries[best_idx] = next;
                } else {
                    entries.remove(best_idx);
                }
                Ok(pkt)
            }
        }
    }
}

fn select_mov(entries: &[Entry]) -> Option<(usize, Entry)> {
    let mut iter = entries.iter().copied().enumerate();
    let (mut best_idx, mut best) = iter.next()?;
    let mut best_dts = best.dts_us();
    for (idx, e) in iter {
        let dts = e.dts_us();
        let diff = best_dts.abs_diff(dts);
        if (diff <= MOV_INTERLEAVE_US && e.offset < best.offset)
            || (diff > MOV_INTERLEAVE_US && dts < best_dts)
        {
            best_idx = idx;
            best = e;
            best_dts = dts;
        }
    }
    Some((best_idx, best))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rff_format::SampleInfo;

    struct Index;
    impl SampleIndex for Index {
        fn sample_count(&self, _: usize) -> u64 {
            3
        }
        fn sample_info(&self, stream: usize, i: u64) -> Option<SampleInfo> {
            let dts = [1000, 24000][stream] * (i as i64 - 1);
            (i < 3).then_some(SampleInfo {
                dts,
                pts: -dts,
                duration: 1,
                sync: true,
                offset: stream as u64,
                size: 1,
            })
        }
        fn read_sample(&mut self, stream: usize, i: u64) -> Result<Packet> {
            Ok(Packet::from_data(stream, vec![i as u8]))
        }
        fn sync_at_or_before(&self, _: usize, _: i64) -> Option<u64> {
            None
        }
    }

    #[test]
    fn merge_after_seek_uses_decode_time() {
        let mut cursor = Cursor::new(&Index, [(0, 1, 1, 1000), (1, 0, 1, 48000)]).unwrap();
        for (i, n) in [(1, 0), (0, 1), (1, 1), (1, 2), (0, 2)] {
            let p = cursor.read(&mut Index).unwrap();
            assert_eq!((p.stream_index, p.data[0]), (i, n));
        }
        assert!(matches!(cursor.read(&mut Index), Err(Error::Eof)));
        assert!(Cursor::new(&Index, [(0, 4, 1, 1)]).is_err());
        assert!(Cursor::new(&Index, [(0, 0, 1, 0)]).is_err());
    }

    #[test]
    fn mov_interleave_prefers_offset_within_one_second_and_dts_beyond() {
        struct MovIndex;
        impl SampleIndex for MovIndex {
            fn sample_count(&self, stream: usize) -> u64 {
                [2, 2][stream]
            }
            fn sample_info(&self, stream: usize, i: u64) -> Option<SampleInfo> {
                let rows = match stream {
                    // stream 0: 0.967s @ pos 200, then 2.500s @ pos 400
                    0 => [(967, 200), (2500, 400)],
                    // stream 1: 0.981s @ pos 100 (within 1s -> smaller offset wins),
                    // then 1.000s @ pos 500 (>1s before 2.500s -> smaller DTS wins).
                    _ => [(981, 100), (1000, 500)],
                };
                let &(dts, offset) = rows.get(i as usize)?;
                Some(SampleInfo {
                    dts,
                    pts: dts,
                    duration: 10,
                    sync: true,
                    offset,
                    size: 1,
                })
            }
            fn read_sample(&mut self, stream: usize, i: u64) -> Result<Packet> {
                Ok(Packet::from_data(stream, vec![i as u8]))
            }
            fn sync_at_or_before(&self, _: usize, _: i64) -> Option<u64> {
                None
            }
        }
        let mut cursor = Cursor::new_mov(&MovIndex, [(0, 0, 1, 1000), (1, 0, 1, 1000)]).unwrap();
        for expected in [(1, 0), (0, 0), (1, 1), (0, 1)] {
            let p = cursor.read(&mut MovIndex).unwrap();
            assert_eq!((p.stream_index, p.data[0]), expected);
        }
        assert!(matches!(cursor.read(&mut MovIndex), Err(Error::Eof)));
    }
}

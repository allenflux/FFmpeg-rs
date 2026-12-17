//! 索引定位后只保留每条流的下一条索引项，按解码时间交错取包。
use rff_core::{Error, Packet, Result};
use rff_format::SampleIndex;
use std::{
    cmp::{Ordering, Reverse},
    collections::BinaryHeap,
};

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

pub(crate) struct Cursor(BinaryHeap<Reverse<Entry>>);

impl Cursor {
    pub(crate) fn new(
        index: &dyn SampleIndex,
        tracks: impl IntoIterator<Item = (usize, u64, i32, i32)>,
    ) -> Result<Self> {
        let mut cursor = Self(BinaryHeap::new());
        for (stream, sample, num, den) in tracks {
            if num <= 0 || den <= 0 {
                return Err(Error::invalid("无效的轨道时间基"));
            }
            cursor.push(index, stream, sample, num, den)?;
        }
        Ok(cursor)
    }

    fn push(
        &mut self,
        index: &dyn SampleIndex,
        stream: usize,
        sample: u64,
        num: i32,
        den: i32,
    ) -> Result<()> {
        if sample == index.sample_count(stream) {
            return Ok(());
        }
        let info = index
            .sample_info(stream, sample)
            .ok_or_else(|| Error::invalid("轨道索引不完整"))?;
        self.0.push(Reverse(Entry {
            stream,
            sample,
            num,
            den,
            dts: info.dts,
            offset: info.offset,
            size: info.size,
        }));
        Ok(())
    }

    pub(crate) fn read(&mut self, index: &mut dyn SampleIndex) -> Result<Packet> {
        let &Reverse(e) = self.0.peek().ok_or(Error::Eof)?;
        if e.size as usize > crate::limits::memory_bytes() / 8 {
            return Err(Error::invalid("索引记录的媒体包超过内存预算"));
        }
        let pkt = index.read_sample(e.stream, e.sample)?;
        self.0.pop();
        self.push(index, e.stream, e.sample + 1, e.num, e.den)?;
        Ok(pkt)
    }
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
}

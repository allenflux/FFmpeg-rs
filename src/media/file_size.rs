//! -fs 在完整的输出包之间判断。达到阈值时停止接收新包，仍需写入索引和文件尾。
use super::*;
use std::collections::VecDeque;
use std::io::SeekFrom;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

// 普通文件默认按 256 KiB 刷新。原版先取 avio_size，尚未刷出过任何数据时
// 才用 avio_tell。MOV 写完文件头便主动刷新，后续媒体数据从新缓冲区开始。
const BLOCK: u64 = 256 * 1024;

fn threshold(requested: u64, flushed: u64, regular: bool) -> u64 {
    if !regular || requested <= flushed || (flushed == 0 && requested <= BLOCK) {
        return requested;
    }
    let blocks = (requested - flushed).div_ceil(BLOCK);
    flushed.saturating_add(blocks.saturating_mul(BLOCK))
}

// 记录实际写出的最高位置，既包括封装头，又不会因回填长度而重复计数。
// 封装器持有独占写端，调用方仅在 write_packet 返回后读取计数。
struct Writer<W> {
    sink: W,
    pos: u64,
    high: Arc<AtomicU64>,
}

impl<W: Write> Write for Writer<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.sink.write(buf)?;
        self.pos = self.pos.saturating_add(n as u64);
        self.high.fetch_max(self.pos, Ordering::Relaxed);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.sink.flush()
    }
}

impl<W: Seek> Seek for Writer<W> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.pos = self.sink.seek(from)?;
        Ok(self.pos)
    }
}

pub(super) struct Meter(Option<Arc<AtomicU64>>);

impl Meter {
    pub(super) fn new(job: &Job, fmt: &str) -> Self {
        // null 和分片输出没有统一的 AVIO 文件，原版此时返回 -1。
        Self(
            (job.file_size.is_some() && !matches!(fmt, "null" | "hls" | "dash")).then(Arc::default),
        )
    }

    fn wrap<W>(sink: W, high: &Arc<AtomicU64>) -> Writer<W> {
        Writer {
            sink,
            pos: 0,
            high: Arc::clone(high),
        }
    }

    pub(super) fn sink<W: Write + Send + 'static>(&self, sink: W) -> rff_format::Output {
        match &self.0 {
            None => Box::new(sink),
            Some(high) => Box::new(Self::wrap(sink, high)),
        }
    }

    pub(super) fn file(&self, file: &File) -> io::Result<rff_format::SeekOutput> {
        self.seekable(file.try_clone()?)
    }

    pub(super) fn seekable<W: Write + Seek + Send + Sync + 'static>(
        &self,
        sink: W,
    ) -> io::Result<rff_format::SeekOutput> {
        Ok(match &self.0 {
            None => Box::new(sink),
            Some(high) => Box::new(Self::wrap(sink, high)),
        })
    }

    pub(super) fn start(
        self,
        inner: Box<dyn Muxer>,
        job: &Job,
        fmt: &str,
        channels: &[Channel],
        regular: bool,
    ) -> Output {
        let limit = self.0.zip(job.file_size).map(|(high, requested)| {
            let actual = high.load(Ordering::Relaxed);
            // 原版 H.264 MP4 在 ftyp 额外声明 avc1 兼容品牌。
            let (flushed, extra) = match fmt {
                "mp4" if channels.iter().any(|c| c.output.codec_id == CodecId::H264) => {
                    (actual + 4, 4)
                }
                "mov" | "mp4" => (actual, 0),
                _ => (0, 0),
            };
            let end = threshold(requested, flushed, regular).saturating_sub(extra);
            (high, end)
        });
        let interleave = limit.is_some() && matches!(fmt, "mp4" | "mov") && channels.len() > 1;
        Output {
            inner,
            limit,
            queues: if interleave {
                channels
                    .iter()
                    .map(|ch| Queue {
                        tb: ch.output.time_base,
                        packets: VecDeque::new(),
                    })
                    .collect()
            } else {
                Vec::new()
            },
            queued: 0,
            budget: (limits::memory_bytes() / 32).min(16 << 20),
        }
    }
}

// 上游在交错排序前检查 -fs。只有每轨都收到包才按 DTS 写出，达限时
// 仍会排空已接收的包。固定等待时间和全轨共享字节上限，防止缺轨时堆积。
struct Queue {
    tb: rff_core::Rational,
    packets: VecDeque<Packet>,
}

impl Queue {
    fn stamp(&self, p: &Packet) -> (i128, i128) {
        (
            i128::from(p.dts.or(p.pts).unwrap_or_default()) * i128::from(self.tb.num),
            i128::from(self.tb.den.max(1)),
        )
    }
}

pub(super) struct Output {
    inner: Box<dyn Muxer>,
    limit: Option<(Arc<AtomicU64>, u64)>,
    queues: Vec<Queue>,
    queued: usize,
    budget: usize,
}

impl Output {
    pub(super) fn full(&self) -> bool {
        self.limit
            .as_ref()
            .is_some_and(|(size, end)| size.load(Ordering::Relaxed) >= *end)
    }

    pub(super) fn write_packet(&mut self, packet: Packet) -> Result<()> {
        if self.queues.is_empty() {
            self.inner.write_packet(&packet)?;
            return Ok(());
        }
        let q = self
            .queues
            .get_mut(packet.stream_index)
            .ok_or("交错封装轨道编号越界")?;
        q.packets.try_reserve(1)?;
        self.queued += packet.data.capacity() + 2 * size_of::<Packet>();
        q.packets.push_back(packet);
        self.release(false)
    }

    fn release(&mut self, eof: bool) -> Result<()> {
        while self.queued != 0 {
            let mut latest = i128::MIN;
            let mut next = None;
            let mut missing = false;
            for (idx, q) in self.queues.iter().enumerate() {
                if let (Some(head), Some(tail)) = (q.packets.front(), q.packets.back()) {
                    // 比较 DTS 时保留完整时基。仅当时间完全相等才优先取低轨号。
                    let (n, d) = q.stamp(head);
                    if next.is_none_or(|(num, den, _)| n * den < num * d) {
                        next = Some((n, d, idx));
                    }
                    let (n, d) = q.stamp(tail);
                    latest = latest.max(n * 1_000_000 / d);
                } else {
                    missing = true;
                }
            }
            let (n, d, idx) = next.ok_or("交错封装队列计数异常")?;
            if !eof
                && missing
                && self.queued <= self.budget
                && latest - n * 1_000_000 / d <= 10_000_000
            {
                break;
            }
            let p = self.queues[idx]
                .packets
                .pop_front()
                .ok_or("交错封装队列异常")?;
            self.queued -= p.data.capacity() + 2 * size_of::<Packet>();
            self.inner.write_packet(&p)?;
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<Box<dyn Muxer>> {
        self.release(true)?;
        Ok(self.inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_and_pipe_flush_boundaries() {
        for (limit, flushed, expected) in [
            (0, 0, 0),
            (10, 0, 10),
            (BLOCK, 0, BLOCK),
            (BLOCK + 1, 0, 2 * BLOCK),
            (48, 48, 48),
            (49, 48, BLOCK + 48),
            (BLOCK + 48, 48, BLOCK + 48),
            (BLOCK + 49, 48, 2 * BLOCK + 48),
            (u64::MAX, 48, u64::MAX),
        ] {
            assert_eq!(threshold(limit, flushed, true), expected);
            assert_eq!(threshold(limit, flushed, false), limit);
        }
    }

    #[test]
    fn seeking_does_not_count_rewritten_bytes() {
        let size = Arc::default();
        let mut out = Meter::wrap(io::Cursor::new(vec![]), &size);
        out.write_all(&[5; 20]).unwrap();
        out.rewind().unwrap();
        out.write_all(&[1; 4]).unwrap();
        assert_eq!(size.load(Ordering::Relaxed), 20);
        out.seek(SeekFrom::End(2)).unwrap();
        out.write_all(&[1]).unwrap();
        assert_eq!(size.load(Ordering::Relaxed), 23);
    }
}

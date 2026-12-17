//! 有限长度的 HLS 点播封装，按视频关键帧切分。所有时间均为 90 kHz。
use super::*;
use rff_format_ts::TsMuxer;
use std::{
    io::BufWriter,
    sync::{Arc, Mutex},
};

type Counters = Arc<Mutex<[u8; 8192]>>;

struct Writer {
    file: BufWriter<File>,
    counters: Counters,
}
impl Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut block: [u8; 188] = bytes.try_into().map_err(|_| io::ErrorKind::InvalidData)?;
        if block[0] != 0x47 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let pid = usize::from(u16::from_be_bytes([block[1] & 0x1f, block[2]]));
        // 每个 TS 文件重新发 PAT/PMT，但所有分片属于同一个传输流。
        {
            let mut cc = self
                .counters
                .lock()
                .map_err(|_| io::ErrorKind::InvalidData)?;
            block[3] = (block[3] & 0xf0) | cc[pid];
            if block[3] & 0x10 != 0 {
                cc[pid] = (cc[pid] + 1) & 15;
            }
        }
        self.file.write_all(&block)?;
        Ok(block.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

pub(super) struct Playlist {
    dir: PathBuf,
    target: i64,
    streams: Vec<Stream>,
    reference: usize,
    mux: Option<TsMuxer>,
    counters: Counters,
    start: Option<i64>,
    end: i64,
    lengths: Vec<i64>,
}
impl Playlist {
    pub fn new(dir: PathBuf, seconds: f64) -> Self {
        Self {
            dir,
            target: (seconds * 90000.).round() as i64,
            streams: vec![],
            reference: 0,
            mux: None,
            counters: Arc::new(Mutex::new([0; 8192])),
            start: None,
            end: 0,
            lengths: vec![],
        }
    }
    fn roll(&mut self, next: Option<i64>) -> rff_core::Result<()> {
        if let Some(mut mux) = self.mux.take() {
            mux.write_trailer()?;
            let from = self
                .start
                .ok_or_else(|| Error::invalid("没有收到 HLS 参考流"))?;
            let len = next.unwrap_or(self.end).saturating_sub(from);
            if len <= 0 {
                return Err(Error::invalid("分片时长无效"));
            }
            self.lengths.push(len);
            self.start = None;
        }
        Ok(())
    }
}
impl Muxer for Playlist {
    fn write_header(&mut self, streams: &[Stream]) -> rff_core::Result<()> {
        self.streams = streams.to_vec();
        self.reference = streams
            .iter()
            .position(|s| s.media_type == MediaType::Video)
            .unwrap_or(0);
        Ok(())
    }
    fn write_packet(&mut self, p: &Packet) -> rff_core::Result<()> {
        if p.stream_index == self.reference {
            let t = p
                .pts
                .or(p.dts)
                .ok_or_else(|| Error::invalid("HLS 缺少时间戳"))?;
            let boundary =
                self.streams[self.reference].media_type != MediaType::Video || p.flags.keyframe;
            if self.start.is_none() && !boundary {
                return Err(Error::invalid("首段必须从关键帧开始"));
            }
            if boundary
                && self
                    .start
                    .is_some_and(|start| t.saturating_sub(start) >= self.target)
            {
                self.roll(Some(t))?;
            }
            self.start.get_or_insert(t);
            self.end = self.end.max(t.saturating_add(p.duration.max(1)));
        }
        if self.mux.is_none() {
            if self.lengths.len() >= 16384 {
                return Err(Error::invalid("HLS 分片数量超过上限"));
            }
            let path = self.dir.join(format!("index{}.ts", self.lengths.len()));
            let out = Writer {
                file: BufWriter::new(File::create_new(path)?),
                counters: self.counters.clone(),
            };
            let mut mux = TsMuxer::new(Box::new(out));
            mux.write_header(&self.streams)?;
            self.mux = Some(mux);
        }
        self.mux
            .as_mut()
            .ok_or_else(|| Error::invalid("缺少 HLS 分片"))?
            .write_packet(p)
    }
    fn write_trailer(&mut self) -> rff_core::Result<()> {
        self.roll(None)?;
        let max = self
            .lengths
            .iter()
            .max()
            .ok_or_else(|| Error::invalid("HLS 没有有效分片"))?;
        let seconds = 1 + (max - 1) / 90000;
        let mut f = BufWriter::new(File::create_new(self.dir.join("index.m3u8"))?);
        writeln!(
            f,
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{seconds}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD"
        )?;
        for (i, t) in self.lengths.iter().enumerate() {
            writeln!(f, "#EXTINF:{:.6},\nindex{i}.ts", *t as f64 / 90000.)?;
        }
        writeln!(f, "#EXT-X-ENDLIST")?;
        f.flush()?;
        Ok(())
    }
}

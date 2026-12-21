//! 大文件顺序转码时，及时通知内核已消费的干净页可以回收。
use rustix::fs::{Advice, fadvise};
use std::fs::File;
use std::io::{Read, Result, Seek, SeekFrom};
use std::num::NonZeroU64;

const CHUNK: u64 = 8 << 20;

pub(super) fn large(file: &File) -> bool {
    file.metadata()
        .is_ok_and(|m| m.is_file() && m.len() >= 8 * CHUNK)
}

pub(super) struct Reader {
    file: File,
    start: u64,
    pos: u64,
}

impl Reader {
    pub(super) fn new(mut file: File) -> Result<Self> {
        let _ = fadvise(&file, 0, None, Advice::NoReuse);
        let pos = file.stream_position()?;
        Ok(Self {
            file,
            start: pos,
            pos,
        })
    }
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let n = self.file.read(buf)?;
        self.pos += n as u64;
        // 只建议释放已连续读取的区间。尾部留一个窗口，避免频繁读回索引附近的页。
        if self.pos - self.start >= 2 * CHUNK {
            let len = self.pos - self.start - CHUNK;
            let _ = fadvise(
                &self.file,
                self.start,
                NonZeroU64::new(len),
                Advice::DontNeed,
            );
            self.start += len;
        }
        Ok(n)
    }
}

impl Seek for Reader {
    fn seek(&mut self, from: SeekFrom) -> Result<u64> {
        let pos = self.file.seek(from)?;
        if pos != self.pos {
            self.start = pos;
            self.pos = pos;
        }
        Ok(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::{MemfdFlags, memfd_create};
    use std::io::Write;

    #[test]
    fn cache_hints_preserve_bytes_and_never_span_seeks() -> Result<()> {
        let mut file = File::from(memfd_create("media-cache-test", MemfdFlags::CLOEXEC)?);
        assert!(!large(&file));
        file.set_len(8 * CHUNK)?;
        assert!(large(&file));
        file.seek(SeekFrom::Start(3 * CHUNK))?;
        file.write_all(b"check")?;
        file.seek(SeekFrom::Start(CHUNK))?;
        let mut reader = Reader::new(file)?;
        let mut buf = [0; 16384];
        for _ in 0..(2 * CHUNK / buf.len() as u64) {
            reader.read_exact(&mut buf)?;
        }
        assert_eq!(reader.start, 2 * CHUNK);
        let mut bytes = [0; 5];
        reader.read_exact(&mut bytes)?;
        assert_eq!(&bytes, b"check");
        reader.rewind()?;
        assert_eq!(reader.start, 0);
        reader.seek(SeekFrom::Start(3 * CHUNK))?;
        assert_eq!(reader.start, 3 * CHUNK);
        reader.read_exact(&mut bytes)?;
        assert_eq!(&bytes, b"check");
        Ok(())
    }
}

//! Private range transport. Only the parent knows the object key, URL or credentials.
//! stdout: R (read), W (write) or J (probe JSON), u64 offset and u32 length, big-endian.
//! W and J include their payload. R requires exactly the requested bytes on stdin.
use crate::access::Input;
use rff_format::{Format, FormatRegistry};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

const SIZE: &str = "FFMPEG_RS_RANGE_BYTES";
const BLOCK: usize = 64 * 1024;
const MAX_WRITE: usize = 256 * 1024;

pub(crate) fn enabled() -> bool {
    std::env::var_os(SIZE).is_some()
}

#[derive(Default, Clone)]
pub(crate) struct Remote {
    pos: u64,
    len: u64,
    header: Vec<u8>,
    block: u64,
    data: Vec<u8>,
}

fn message(kind: u8, offset: u64, n: usize, data: &[u8]) -> io::Result<()> {
    let mut header = [0; 13];
    header[0] = kind;
    header[1..9].copy_from_slice(&offset.to_be_bytes());
    header[9..].copy_from_slice(&(n as u32).to_be_bytes());
    let mut out = io::stdout().lock();
    out.write_all(&header)?;
    out.write_all(data)?;
    out.flush()
}

pub(crate) fn json(data: &[u8]) -> io::Result<()> {
    message(b'J', 0, data.len(), data)
}

impl Remote {
    pub(crate) fn open<'a>(
        input: &Path,
        access: &Input,
        registry: &'a FormatRegistry,
    ) -> io::Result<(Self, &'a Format)> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
        if input != Path::new("pipe:0") || !access.pipe_only() {
            return Err(invalid());
        }
        let value = std::env::var(SIZE).map_err(|_| invalid())?;
        if !value.bytes().all(|c| c.is_ascii_digit()) {
            return Err(invalid());
        }
        let len = value.parse::<u64>().map_err(|_| invalid())?;
        if len == 0 || len > i64::MAX as u64 {
            return Err(invalid());
        }
        let mut reader = Self {
            len,
            ..Self::default()
        };
        reader.fetch()?;
        reader.header = std::mem::take(&mut reader.data);
        let format = registry.probe(reader.header()).ok_or_else(invalid)?;
        access.format(format.name)?;
        match format.name {
            "mov" | "mp4" | "matroska" | "webm" | "yuv4mpegpipe" => {}
            "mpegts" | "ogg" | "avi" | "flv"
                if len <= (crate::limits::memory_bytes() / 4) as u64 => {}
            _ => return Err(invalid()),
        }
        Ok((reader, format))
    }

    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    pub(crate) fn header(&self) -> &[u8] {
        &self.header[..self.header.len().min(16 * 1024)]
    }

    // Keep the first block and one sliding block. This avoids repeated RPCs when
    // the index walker alternates between the file header and the trailing moov.
    fn fetch(&mut self) -> io::Result<()> {
        let block = self.pos / BLOCK as u64 * BLOCK as u64;
        let n = (self.len - block).min(BLOCK as u64) as usize;
        self.data.clear();
        message(b'R', block, n, &[])?;
        self.data.resize(n, 0);
        if let Err(e) = io::stdin().lock().read_exact(&mut self.data) {
            self.data.clear();
            return Err(e);
        }
        self.block = block;
        Ok(())
    }
}

impl Seek for Remote {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let p = match from {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
        };
        self.pos = p.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}

impl Read for Remote {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let mut data = if self.pos < self.header.len() as u64 {
            &self.header[self.pos as usize..]
        } else {
            if self.pos < self.block || self.pos >= self.block + self.data.len() as u64 {
                self.fetch()?;
            }
            &self.data[(self.pos - self.block) as usize..]
        };
        let n = data.read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl symphonia::core::io::MediaSource for Remote {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

impl Write for Remote {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(MAX_WRITE);
        if n > 0 {
            let end = self
                .pos
                .checked_add(n as u64)
                .ok_or(io::ErrorKind::InvalidInput)?;
            // The parent retains only the initial MP4 header for the mdat size fix-up.
            if self.pos != self.len && end > self.len.min(1024) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            message(b'W', self.pos, n, &buf[..n])?;
            self.pos = end;
            self.len = self.len.max(end);
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        io::stdout().flush()
    }
}

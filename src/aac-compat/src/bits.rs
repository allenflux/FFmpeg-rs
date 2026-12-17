//! 复用上游公开读位接口。频谱快速查表还要通过原始切片读取 64 位窗口。
use rff_codec_aac::BitReader as Reader;
use std::ops::{Deref, DerefMut};

pub(crate) struct BitReader<'a> {
    input: &'a [u8],
    reader: Reader<'a>,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            input: data,
            reader: Reader::new(data),
        }
    }

    pub fn data(&self) -> &'a [u8] {
        self.input
    }

    #[inline]
    pub fn window_at(data: &[u8], pos: usize) -> u64 {
        let tail = data.get(pos / 8..).unwrap_or_default();
        let mut bytes = [0u8; 8];
        let n = tail.len().min(8);
        bytes[..n].copy_from_slice(&tail[..n]);
        u64::from_be_bytes(bytes) << (pos % 8)
    }
}

impl<'a> Deref for BitReader<'a> {
    type Target = Reader<'a>;
    fn deref(&self) -> &Self::Target {
        &self.reader
    }
}
impl DerefMut for BitReader<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.reader
    }
}

//! AU 浮点和整数 PCM 使用网络字节序。流式输出长度保持未知，
//! 可回写的输出在封装结束后再更新数据长度，避免预先扫描整段音频。
use super::*;
use rff_core::SampleFormat;

pub(super) struct Writer {
    sink: rff_format::Output,
    width: usize,
    signed_byte: bool,
}

impl Writer {
    pub(super) fn new(sink: rff_format::Output) -> Self {
        Self {
            sink,
            width: 0,
            signed_byte: false,
        }
    }
}

impl Muxer for Writer {
    fn write_header(&mut self, streams: &[Stream]) -> rff_core::Result<()> {
        let [stream] = streams else {
            return Err(Error::unsupported("AU 只接受一条音轨"));
        };
        let (code, width) = match (stream.codec_id, stream.sample_format) {
            (CodecId::PcmMulaw, _) => (1u32, 1),
            (CodecId::Pcm, Some(SampleFormat::U8)) => (2, 1),
            (CodecId::Pcm, Some(SampleFormat::S16)) => (3, 2),
            (CodecId::Pcm, Some(SampleFormat::S24)) => (4, 3),
            (CodecId::Pcm, Some(SampleFormat::S32)) => (5, 4),
            (CodecId::Pcm, Some(SampleFormat::F32)) => (6, 4),
            (CodecId::Pcm, Some(SampleFormat::F64)) => (7, 8),
            (CodecId::PcmAlaw, _) => (27, 1),
            _ => return Err(Error::unsupported("AU 需要大端 PCM 或 G.711 音轨")),
        };
        self.width = width;
        self.signed_byte = code == 2;
        self.sink.write_all(b".snd")?;
        for v in [
            32,
            u32::MAX,
            code,
            stream.sample_rate,
            u32::from(stream.channels),
            0,
            0,
        ] {
            self.sink.write_all(&v.to_be_bytes())?;
        }
        Ok(())
    }
    fn write_packet(&mut self, p: &Packet) -> rff_core::Result<()> {
        if self.width == 0 || !p.data.len().is_multiple_of(self.width) {
            return Err(Error::invalid("AU 样本字节数无效"));
        }
        let mut scratch = [0; 12288];
        for bytes in p.data.chunks(scratch.len()) {
            let block = &mut scratch[..bytes.len()];
            block.copy_from_slice(bytes);
            if self.signed_byte {
                block.iter_mut().for_each(|v| *v ^= 128);
            } else if self.width > 1 {
                block.chunks_exact_mut(self.width).for_each(|s| s.reverse());
            }
            self.sink.write_all(block)?;
        }
        Ok(())
    }
    fn write_trailer(&mut self) -> rff_core::Result<()> {
        Ok(self.sink.flush()?)
    }
}

pub(super) fn finish(mut file: &File) -> Result<()> {
    let size = file
        .metadata()?
        .len()
        .checked_sub(32)
        .ok_or("AU 头被截断")?;
    file.seek(std::io::SeekFrom::Start(8))?;
    file.write_all(&u32::try_from(size).unwrap_or(u32::MAX).to_be_bytes())?;
    Ok(())
}

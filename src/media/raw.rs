//! 按显式参数读取没有容器头的像素或 PCM。一次只分配一个帧或一组采样。
use super::*;
use rff_core::{PixelFormat, Rational};

struct Raw {
    file: File,
    stream: Stream,
    block: usize,
    unit: usize,
    pts: i64,
    remaining: u64,
}

pub(crate) fn open(file: File, job: &Job, fmt: &str) -> Result<(Box<dyn Demuxer>, bool)> {
    let raw = job.raw;
    let (mut stream, unit, block) = if fmt == "rawvideo" {
        let (width, height) = raw.size.ok_or("裸视频输入需要指定 -video_size 或 -s")?;
        crate::video::check_size((width, height))?;
        let (w, h) = (width as usize, height as usize);
        let pixel = raw.format.unwrap_or(PixelFormat::Yuv420p);
        let bytes = match pixel {
            PixelFormat::Yuv420p | PixelFormat::Yuv420p10 | PixelFormat::Yuv420p12 => {
                w * h + 2 * w.div_ceil(2) * h.div_ceil(2)
            }
            PixelFormat::Yuv422p | PixelFormat::Yuv422p10 | PixelFormat::Yuv422p12 => {
                w * h + 2 * w.div_ceil(2) * h
            }
            PixelFormat::Yuv444p
            | PixelFormat::Yuv444p10
            | PixelFormat::Yuv444p12
            | PixelFormat::Rgb24 => 3 * w * h,
            PixelFormat::Rgba => 4 * w * h,
            _ => return Err("不支持的裸视频像素格式".into()),
        } * pixel.bytes_per_sample();
        let mut s = Stream::new(0, CodecId::RawVideo);
        s.width = width;
        s.height = height;
        s.pixel_format = Some(pixel);
        let (num, den) = raw.fps.unwrap_or((25, 1));
        s.time_base = Rational::new(den, num);
        (s, bytes, bytes)
    } else {
        let rate = raw.rate.unwrap_or(44100);
        let channels = raw.channels.unwrap_or(1);
        if !(1..=384000).contains(&rate) || !(1..=8).contains(&channels) {
            return Err("无效的裸音频采样率或声道数".into());
        }
        let sample =
            CodecId::sample_format_from_name(&format!("pcm_{fmt}")).ok_or("未知 PCM 格式")?;
        let mut s = Stream::new(0, CodecId::Pcm);
        s.sample_rate = rate;
        s.channels = channels;
        s.time_base = Rational::new(1, rate as i32);
        s.sample_format = Some(sample);
        let bytes = usize::from(channels) * sample.bytes_per_sample();
        // 原版按约 100 毫秒向下取整至 2 的幂，不以 4096 字节固定切块。
        let samples = 1usize << (rate / 10).max(1).ilog2();
        (s, bytes, bytes * samples)
    };
    let remaining = file.metadata()?.len();
    if remaining == 0 || !remaining.is_multiple_of(unit as u64) {
        return Err("裸输入不完整，末尾存在残缺的帧或采样".into());
    }
    job.access.allocation(block)?;
    if block > limits::memory_bytes() / 8 {
        return Err("单包超过内存预算".into());
    }
    let count = remaining / unit as u64;
    stream.duration = Some(i64::try_from(count)?);
    if fmt == "rawvideo" {
        stream.nb_frames = Some(count);
    }
    Ok((
        Box::new(Raw {
            file,
            stream,
            block,
            unit,
            pts: 0,
            remaining,
        }),
        false,
    ))
}

impl Demuxer for Raw {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        if self.remaining == 0 {
            return Err(Error::Eof);
        }
        let n = self.remaining.min(self.block as u64) as usize;
        let mut data = Vec::new();
        data.try_reserve_exact(n)
            .map_err(|_| Error::invalid("无法分配裸输入包"))?;
        data.resize(n, 0);
        self.file.read_exact(&mut data)?;
        let mut p = Packet::from_data(0, data);
        p.time_base = self.stream.time_base;
        p.duration = (n / self.unit) as i64;
        p.pts = Some(self.pts);
        p.dts = p.pts;
        p.flags.keyframe = true;
        self.pts += p.duration;
        self.remaining -= n as u64;
        Ok(p)
    }
}

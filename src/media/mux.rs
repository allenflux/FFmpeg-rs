//! 处理容器特有的时间基、码流封装和多文件发布。
use super::*;
use rff_core::{Rational, SampleFormat};
use rff_format::avc;

pub(super) struct Null;
impl Muxer for Null {
    fn write_header(&mut self, _: &[Stream]) -> rff_core::Result<()> {
        Ok(())
    }
    fn write_packet(&mut self, _: &Packet) -> rff_core::Result<()> {
        Ok(())
    }
    fn write_trailer(&mut self) -> rff_core::Result<()> {
        Ok(())
    }
}

// FLV 的标签使用毫秒，视频 NAL 前缀固定四字节长度。
// 等各流的起始 DTS 都已知再写序列头，避免丢掉 B 帧重排和 AAC 预卷造成的时间偏移。
struct Flv {
    inner: Box<dyn Muxer>,
    streams: Vec<Stream>,
    pending: Vec<Packet>,
    bytes: usize,
    offset: Option<i64>,
}

pub(crate) fn flv(inner: Box<dyn Muxer>) -> Box<dyn Muxer> {
    Box::new(Flv {
        inner,
        streams: vec![],
        pending: vec![],
        bytes: 0,
        offset: None,
    })
}
impl Flv {
    fn emit(&mut self, mut p: Packet) -> rff_core::Result<()> {
        let delta = self.offset.unwrap_or_default();
        let dts = p.dts.or(p.pts).unwrap_or(0).saturating_add(delta);
        p.dts = Some(dts);
        p.pts = p.pts.map(|n| n.saturating_add(delta));
        if !(0..=i64::from(u32::MAX)).contains(&dts)
            || !(-8388608..8388608).contains(&p.pts.unwrap_or(dts).saturating_sub(dts))
            || p.data.len() > 0xffffff - 5
        {
            return Err(Error::invalid("FLV 时间戳或单包过大"));
        }
        self.inner.write_packet(&p)
    }
}
impl Muxer for Flv {
    fn write_header(&mut self, streams: &[Stream]) -> rff_core::Result<()> {
        if streams.is_empty()
            || streams.len() > 2
            || (streams.len() == 2 && streams[0].media_type == streams[1].media_type)
        {
            return Err(Error::unsupported("FLV 只接受一路视频和一路音频"));
        }
        self.streams = streams.to_vec();
        for s in &mut self.streams {
            match s.codec_id {
                CodecId::H264 => {
                    s.extradata = avc::avcc_record_from_extradata(&s.extradata).unwrap_or_default()
                }
                CodecId::Aac if !s.extradata.is_empty() => {}
                _ => return Err(Error::unsupported("FLV 仅支持带配置的 H.264 和 AAC")),
            }
        }
        Ok(())
    }
    fn write_packet(&mut self, packet: &Packet) -> rff_core::Result<()> {
        let s = self
            .streams
            .get_mut(packet.stream_index)
            .ok_or_else(|| Error::invalid("FLV 流编号无效"))?;
        let mut p = packet.clone();
        let rescale = |n: i64| {
            crate::av_rescale(
                n,
                i64::from(s.time_base.num) * 1000,
                i64::from(s.time_base.den),
            )
        };
        p.dts = p.dts.map(rescale);
        p.pts = p.pts.map(rescale);
        p.time_base = Rational::new(1, 1000);
        if s.codec_id == CodecId::H264 {
            if s.extradata.is_empty() {
                s.extradata = avc::avcc_record_from_extradata(&p.data)
                    .ok_or_else(|| Error::invalid("FLV 首帧缺少 SPS/PPS"))?;
            }
            let mut data = Vec::with_capacity(p.data.len());
            for nal in avc::split_annexb(&p.data) {
                data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                data.extend_from_slice(nal);
            }
            if data.is_empty() {
                return Err(Error::invalid("期望 H.264 Annex B 码流"));
            }
            p.data = data;
        }
        if self.offset.is_some() {
            return self.emit(p);
        }
        self.bytes = self
            .bytes
            .saturating_add(size_of::<Packet>() + p.data.len());
        if self.bytes > limits::memory_bytes() / 32 {
            return Err(Error::invalid("FLV 序列头等待超过缓冲预算"));
        }
        self.pending.push(p);
        if self
            .streams
            .iter()
            .all(|s| self.pending.iter().any(|p| p.stream_index == s.index))
        {
            self.offset = Some(
                self.pending
                    .iter()
                    .filter_map(|p| p.dts.or(p.pts))
                    .min()
                    .unwrap_or(0)
                    .min(0)
                    .saturating_neg(),
            );
            self.inner.write_header(&self.streams)?;
            for p in std::mem::take(&mut self.pending) {
                self.emit(p)?
            }
        }
        Ok(())
    }
    fn write_trailer(&mut self) -> rff_core::Result<()> {
        if self.offset.is_none() {
            return Err(Error::invalid("FLV 没有收到全部流"));
        }
        self.inner.write_trailer()
    }
}

pub(super) fn avi(job: &Job, inputs: &[Stream], channels: &mut [Channel]) -> Result<()> {
    for c in channels {
        let input = &inputs[c.source];
        let s = &mut c.output;
        match s.codec_id {
            CodecId::Pcm if s.sample_format == Some(SampleFormat::S16) => {}
            CodecId::H264 | CodecId::Jpeg => {
                // AVI 的视频时基表示一整帧，而 MP4 经常使用采样时钟。
                s.time_base = if let Some((n, d)) = job.fps {
                    Rational::new(d, n)
                } else if let (Some(n), Some(d)) = (input.nb_frames, input.duration) {
                    let a = i64::from(input.time_base.num)
                        .checked_mul(d)
                        .ok_or("帧率溢出")?;
                    let b = i64::from(input.time_base.den)
                        .checked_mul(i64::try_from(n)?)
                        .ok_or("帧率溢出")?;
                    if a <= 0 || b <= 0 {
                        return Err("帧率无效".into());
                    }
                    let gcd = crate::av_gcd(a, b);
                    Rational::new((a / gcd).try_into()?, (b / gcd).try_into()?)
                } else if input.time_base.as_f64() >= 1. / 240. {
                    input.time_base
                } else {
                    return Err("AVI 无法确定帧率，请指定 -r".into());
                };
            }
            _ => {
                return Err("AVI 只支持 H.264、MJPEG 与 pcm_s16le，请检查 -c copy 的源编码".into());
            }
        }
    }
    Ok(())
}

// 新旧播放列表各自引用独立目录，发布前不会改写旧清单引用的任何片段。
pub(super) struct Segments {
    dir: PathBuf,
    name: String,
    committed: bool,
}
impl Segments {
    pub fn create(job: &Job) -> Result<Self> {
        let parent = job.output.parent().ok_or("无效的播放列表路径")?;
        for i in 0..1024 {
            let name = format!("segments-{}-{i}", std::process::id());
            let dir = parent.join(&name);
            match fs::create_dir(&dir) {
                Ok(()) => {
                    return Ok(Self {
                        dir,
                        name,
                        committed: false,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err("无法分配 HLS 目录".into())
    }
    pub fn writer(&self, duration: f64) -> Result<Box<dyn Muxer>> {
        Ok(Box::new(super::hls::Playlist::new(
            self.dir.clone(),
            duration,
        )))
    }
    pub fn finish(&self, mut file: &File) -> Result<()> {
        let playlist = self.dir.join("index.m3u8");
        let text = fs::read_to_string(&playlist)?;
        if text.len() > 1_048_576 {
            return Err("HLS 列表过长".into());
        }
        for line in text.lines() {
            if line.starts_with('#') || line.is_empty() {
                writeln!(file, "{line}")?
            } else {
                File::open(self.dir.join(line))?.sync_all()?;
                writeln!(file, "{}/{line}", self.name)?
            }
        }
        fs::remove_file(playlist)?;
        Ok(())
    }
    pub fn commit(&mut self) {
        self.committed = true
    }
}
impl Drop for Segments {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

// TS 的 PES 时间戳以 90 kHz 表示，音频访问单元要补 ADTS 头。
// 对 C 与命令行入口执行相同转换，防止只改封装名却直接拼接 MP4 样本。
struct Transport {
    inner: Box<dyn Muxer>,
    inputs: Vec<Stream>,
    offset: Option<i64>,
}
pub(crate) fn transport(inner: Box<dyn Muxer>) -> Box<dyn Muxer> {
    Box::new(Transport {
        inner,
        inputs: vec![],
        offset: None,
    })
}
impl Muxer for Transport {
    fn write_header(&mut self, streams: &[Stream]) -> rff_core::Result<()> {
        self.inputs = streams.to_owned();
        let mut outputs = streams.to_owned();
        for s in &mut outputs {
            if !matches!(s.codec_id, CodecId::H264 | CodecId::Aac | CodecId::Mp3) {
                return Err(Error::unsupported("TS 仅支持 H.264、AAC、MP3"));
            }
            s.time_base = Rational::new(1, 90000);
        }
        self.inner.write_header(&outputs)
    }
    fn write_packet(&mut self, p: &Packet) -> rff_core::Result<()> {
        let mut p = p.clone();
        let s = self
            .inputs
            .get(p.stream_index)
            .ok_or_else(|| Error::invalid("TS 流索引无效"))?;
        let ticks = |n: i64| {
            crate::av_rescale(
                n,
                i64::from(s.time_base.num) * 90_000,
                i64::from(s.time_base.den),
            )
        };
        let start = ticks(p.dts.or(p.pts).unwrap_or_default());
        let offset = *self.offset.get_or_insert(start.min(0).saturating_neg());
        p.pts = p.pts.map(|n| ticks(n).saturating_add(offset));
        p.dts = p.dts.map(|n| ticks(n).saturating_add(offset));
        p.duration = ticks(p.duration);
        p.time_base = Rational::new(1, 90000);
        if s.codec_id == CodecId::Aac && !matches!(p.data.as_slice(),[0xff,b,..] if b&0xf6==0xf0) {
            let header = adts_header(s, p.data.len())?;
            p.data.splice(..0, header);
        }
        if s.codec_id == CodecId::H264
            && !p.data.starts_with(&[0, 0, 1])
            && !p.data.starts_with(&[0, 0, 0, 1])
        {
            let cfg =
                avc::parse_avcc(&s.extradata).ok_or_else(|| Error::invalid("TS 缺少 AVC 参数"))?;
            let mut data = if p.flags.keyframe {
                cfg.headers_annexb
            } else {
                vec![]
            };
            avc::avcc_to_annexb(&p.data, cfg.nal_len, &mut data);
            p.data = data;
        }
        self.inner.write_packet(&p)
    }
    fn write_trailer(&mut self) -> rff_core::Result<()> {
        self.inner.write_trailer()
    }
}

mod dash;
impl Segments {
    pub fn dash(&self, seconds: f64) -> Result<Box<dyn Muxer>> {
        Ok(Box::new(dash::Dash::new(self.dir.clone(), seconds)))
    }
    pub fn finish_dash(&self, mut file: &File) -> Result<()> {
        let path = self.dir.join("index.mpd");
        if path.metadata()?.len() > 1 << 20 {
            return Err("DASH 清单过大".into());
        }
        let text = fs::read_to_string(&path)?;
        for entry in fs::read_dir(&self.dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|s| s == "m4s") {
                File::open(path)?.sync_all()?
            }
        }
        let text = text
            .replace(
                "initialization=\"init-",
                &format!("initialization=\"{}/init-", self.name),
            )
            .replace("media=\"chunk-", &format!("media=\"{}/chunk-", self.name));
        file.write_all(text.as_bytes())?;
        fs::remove_file(path)?;
        Ok(())
    }
}

// 管道不能回填 RIFF 长度。文件先用同样的未知长度标记，写完再回填。
pub(super) fn wave_header(
    w: &mut dyn Write,
    s: &Stream,
    exact: bool,
    seekable: bool,
) -> rff_core::Result<()> {
    let mask: u32 = match s.channels {
        1 => 4,
        2 => 3,
        3 => 11,
        4 => 0x107,
        5 => 0x37,
        6 => 0x3f,
        7 => 0x70f,
        8 => 0x63f,
        _ => return Err(Error::unsupported("WAV 需要 1 到 8 声道")),
    };
    let (tag, bits) = wave_format(s)?;
    let ext = s.sample_rate > 48000 || s.channels > 2 || (tag == 1 && bits > 16);
    let align = (bits / 8) * s.channels;
    let bytes = s
        .sample_rate
        .checked_mul(u32::from(align))
        .ok_or_else(|| Error::invalid("WAV 字节率过大"))?;
    w.write_all(b"RIFF\xff\xff\xff\xffWAVEfmt ")?;
    w.write_all(
        &(if ext {
            40_u32
        } else if tag == 1 {
            16
        } else {
            18
        })
        .to_le_bytes(),
    )?;
    w.write_all(&(if ext { 0xfffe_u16 } else { tag }).to_le_bytes())?;
    w.write_all(&s.channels.to_le_bytes())?;
    w.write_all(&s.sample_rate.to_le_bytes())?;
    w.write_all(&bytes.to_le_bytes())?;
    w.write_all(&align.to_le_bytes())?;
    w.write_all(&bits.to_le_bytes())?;
    if ext {
        w.write_all(&[22, 0, bits as u8, 0])?;
        w.write_all(&mask.to_le_bytes())?;
        w.write_all(&[
            tag as u8, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113,
        ])?;
    } else if tag != 1 {
        w.write_all(&[0, 0])?;
    }
    if seekable && tag != 1 {
        w.write_all(b"fact\x04\0\0\0\0\0\0\0")?;
    }
    if !exact {
        w.write_all(b"LIST\x1a\0\0\0INFOISFT\x0e\0\0\0Lavf63.21.102\0")?;
    }
    w.write_all(b"data\xff\xff\xff\xff")?;
    Ok(())
}

pub(super) fn finish_wave(mut file: &File, stream: &Stream, exact: bool) -> Result<()> {
    let mut header = Vec::with_capacity(102);
    wave_header(&mut header, stream, exact, true)?;
    let total = file.metadata()?.len();
    let data = total
        .checked_sub(header.len() as u64)
        .ok_or("WAV 输出头不完整")?;
    let len = header.len();
    let (tag, bits) = wave_format(stream)?;
    if tag != 1 {
        let count = data / (u64::from(bits / 8) * u64::from(stream.channels));
        let pos = if stream.sample_rate > 48000 || stream.channels > 2 {
            68
        } else {
            46
        };
        header[pos..pos + 4]
            .copy_from_slice(&u32::try_from(count).unwrap_or(u32::MAX).to_le_bytes());
    }
    // RIFF 块需偶数字节对齐，补齐字节不计入 data 长度。
    if total & 1 != 0 {
        file.write_all(&[0])?;
    }
    header[4..8].copy_from_slice(
        &u32::try_from(total + (total & 1) - 8)
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    header[len - 4..].copy_from_slice(&u32::try_from(data).unwrap_or(u32::MAX).to_le_bytes());
    file.rewind()?;
    file.write_all(&header)?;
    Ok(())
}

fn wave_format(s: &Stream) -> rff_core::Result<(u16, u16)> {
    match (s.codec_id, s.sample_format) {
        (CodecId::PcmAlaw, _) => Ok((6, 8)),
        (CodecId::PcmMulaw, _) => Ok((7, 8)),
        (CodecId::Pcm, Some(SampleFormat::F32)) => Ok((3, 32)),
        (CodecId::Pcm, Some(SampleFormat::F64)) => Ok((3, 64)),
        (
            CodecId::Pcm,
            Some(
                fmt
                @ (SampleFormat::U8 | SampleFormat::S16 | SampleFormat::S24 | SampleFormat::S32),
            ),
        ) => Ok((1, fmt.bytes_per_sample() as u16 * 8)),
        _ => Err(Error::unsupported("WAV 需要交错整数、浮点或 G.711 音频")),
    }
}

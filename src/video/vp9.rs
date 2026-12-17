//! VP9、H.264 和 HEVC 原始输出保留码流的色度采样和位深。RFF 包装器把 4:4:0 和 4:4:4 都
//! 标作 Yuv444；底层已裁到可见区域，因此需按实际色度行数区分并检查长度。
use super::*;
use rff_core::VideoFrame;

pub(super) struct Raw {
    requested: Option<String>,
    first: Option<&'static str>,
    size: (u32, u32),
}

impl Raw {
    pub(super) fn new(
        stream: &Stream,
        codec: CodecId,
        job: &Job,
        raw: bool,
        high10: bool,
    ) -> Result<Option<Self>> {
        let requested = job.output_pixel_format.as_deref();
        if raw
            && codec == CodecId::RawVideo
            && job.complex.is_none()
            && matches!(job.video_filter.as_str(), "" | "null" | "scale")
            && job.fps.is_none()
            && (stream.codec_id == CodecId::Vp9 && requested != Some("yuv420p")
                || high10 && matches!(requested, None | Some("yuv420p10le"))
                || stream.codec_string.as_deref() == Some("Annex B")
                    && (requested.is_none()
                        || stream
                            .pixel_format
                            .is_some_and(|fmt| Some(fmt.name()) == requested)))
        {
            return Ok(Some(Self {
                requested: job.output_pixel_format.clone(),
                first: None,
                size: (stream.width, stream.height),
            }));
        }
        if requested.is_some_and(|s| s != "yuv420p") {
            return Err(
                "该输出像素格式仅适用于保持 VP9、H.264 或 HEVC 原始像素的裸视频或校验输出".into(),
            );
        }
        Ok(None)
    }

    pub(super) fn packet(
        &mut self,
        frame: VideoFrame,
        index: usize,
        tb: Rational,
        duration: i64,
    ) -> Result<Packet> {
        let (w, h) = self.size;
        if (frame.width, frame.height) != (w, h)
            || frame.planes.len() != 3
            || frame.strides.len() != 3
        {
            return Err("输出帧尺寸或平面数变化".into());
        }
        let (w, h) = (w as usize, h as usize);
        let bytes = frame.format.bytes_per_sample();
        let (cw, ch, name) = match frame.format {
            PixelFormat::Yuv420p | PixelFormat::Yuv420p10 | PixelFormat::Yuv420p12 => {
                (w.div_ceil(2), h.div_ceil(2), frame.format.name())
            }
            PixelFormat::Yuv422p | PixelFormat::Yuv422p10 | PixelFormat::Yuv422p12 => {
                (w.div_ceil(2), h, frame.format.name())
            }
            PixelFormat::Yuv444p | PixelFormat::Yuv444p10 | PixelFormat::Yuv444p12 => {
                if frame.planes[1].len() == w * h.div_ceil(2) * bytes && h > 1 {
                    (
                        w,
                        h.div_ceil(2),
                        match frame.format.bit_depth() {
                            10 => "yuv440p10le",
                            12 => "yuv440p12le",
                            _ => "yuv440p",
                        },
                    )
                } else {
                    (w, h, frame.format.name())
                }
            }
            _ => return Err("不支持的裸视频输出格式".into()),
        };
        if self.requested.as_deref().is_some_and(|s| s != name)
            || self.first.is_some_and(|s| s != name)
        {
            return Err(format!("原始像素格式 {name} 与请求或前一帧不符").into());
        }
        self.first = Some(name);
        let mut data = Vec::new();
        data.try_reserve_exact((w * h + 2 * cw * ch) * bytes)
            .map_err(|_| "裸视频帧内存分配失败")?;
        for (i, (width, height)) in [(w, h), (cw, ch), (cw, ch)].into_iter().enumerate() {
            if frame.strides[i] != width * bytes || frame.planes[i].len() != width * height * bytes
            {
                return Err("解码帧平面长度不匹配".into());
            }
            data.extend_from_slice(&frame.planes[i]);
        }
        let mut p = Packet::from_data(index, data);
        p.pts = frame.pts;
        p.dts = p.pts;
        p.flags.keyframe = true;
        p.duration = duration;
        p.time_base = tb;
        Ok(p)
    }
}

// 输入 trim 的边界以原轨道 PTS 计。预卷包仍供预测解码，但不会输出区间外画面。
#[derive(Clone, Copy)]
pub(crate) struct Trim {
    pub start: i64,
    pub end: i64,
    pub preroll: bool,
}
impl Trim {
    pub fn parse(spec: &str) -> Result<Self> {
        let args = spec
            .strip_prefix("trim=")
            .ok_or("仅支持输入 VP9 的 trim 位流滤镜")?;
        let mut trim = Self {
            start: i64::MIN,
            end: i64::MAX,
            preroll: false,
        };
        for part in args.split(':') {
            let (key, value) = part.split_once('=').ok_or("trim 使用 key=value 参数")?;
            match key {
                "start" => trim.start = value.parse()?,
                "end" => trim.end = value.parse()?,
                "start_type" | "end_type" if value == "pts" => {}
                "preroll" => {
                    trim.preroll = match value {
                        "1" | "true" => true,
                        "0" | "false" => false,
                        _ => return Err("无效的预卷参数".into()),
                    }
                }
                _ => return Err(format!("未支持的 trim 参数 {key}").into()),
            }
        }
        if trim.end <= trim.start {
            return Err("trim 结束位置必须晚于开始位置".into());
        }
        Ok(trim)
    }
}

// 读取 VP9 尾部超级帧索引，不分配视频像素。大小字段为 1 至 4 字节小端整数。
fn split(data: &[u8]) -> Result<Option<Vec<&[u8]>>> {
    let Some(&marker) = data.last() else {
        return Ok(None);
    };
    let count = usize::from(marker & 7) + 1;
    let size = usize::from((marker >> 3) & 3) + 1;
    let n = 2 + size * count;
    if marker & 0xe0 != 0xc0 || data.len() < n || data[data.len() - n] != marker {
        return Ok(None);
    }
    let (mut payload, index) = data.split_at(data.len() - n);
    let mut frames = Vec::with_capacity(count);
    for bytes in index[1..n - 1].chunks_exact(size) {
        let len = bytes
            .iter()
            .rev()
            .fold(0usize, |a, &b| (a << 8) | usize::from(b));
        if len == 0 || len > payload.len() {
            return Err("VP9 超级帧索引越界".into());
        }
        let (frame, rest) = payload.split_at(len);
        frames.push(frame);
        payload = rest;
    }
    Ok(Some(frames))
}

fn visible(data: &[u8]) -> Result<bool> {
    let b = *data.first().ok_or("缺少 VP9 帧头")?;
    if b >> 6 != 2 {
        return Err("无效的 VP9 帧标记".into());
    }
    let shift = usize::from(b & 0x30 == 0x30);
    // show_existing_frame 或 show_frame。
    Ok(b & (0x0a >> shift) != 0)
}

pub(crate) struct Superframes {
    split: bool,
    merge: bool,
    hidden: Vec<Vec<u8>>,
}

impl Superframes {
    pub(crate) fn new(spec: &str) -> Result<Self> {
        let (split, merge) = match spec {
            "vp9_superframe_split" => (true, false),
            "vp9_superframe" => (false, true),
            "vp9_superframe_split,vp9_superframe" => (true, true),
            _ => return Err(format!("不支持的视频输出位流滤镜 {spec}").into()),
        };
        Ok(Self {
            split,
            merge,
            hidden: vec![],
        })
    }
    fn append(&mut self, mut packet: Packet, out: &mut Vec<Packet>) -> Result<()> {
        if !self.merge || packet.data.is_empty() {
            out.push(packet);
            return Ok(());
        }
        let show = visible(&packet.data)?;
        if self.hidden.is_empty() && show {
            out.push(packet);
            return Ok(());
        }
        let bytes = self.hidden.iter().map(Vec::len).sum::<usize>() + packet.data.len();
        if self.hidden.len() >= 7 || bytes + 34 > limits::memory_bytes() / 8 {
            return Err("VP9 超级帧缓存超过数量或内存预算".into());
        }
        self.hidden.push(std::mem::take(&mut packet.data));
        if show {
            let max_size = self
                .hidden
                .iter()
                .map(Vec::len)
                .max()
                .ok_or("缺少超级帧数据")?;
            let width = (max_size.ilog2() / 8 + 1) as usize;
            let marker = 0xc0 | ((width - 1) << 3) as u8 | (self.hidden.len() - 1) as u8;
            packet
                .data
                .reserve_exact(bytes + 2 + width * self.hidden.len());
            for data in &self.hidden {
                packet.data.extend_from_slice(data);
            }
            packet.data.push(marker);
            for data in self.hidden.drain(..) {
                packet
                    .data
                    .extend_from_slice(&data.len().to_le_bytes()[..width]);
            }
            packet.data.push(marker);
            out.push(packet);
        }
        Ok(())
    }
    pub(crate) fn process(&mut self, mut packet: Packet) -> Result<Vec<Packet>> {
        let data = std::mem::take(&mut packet.data);
        let mut out = Vec::new();
        if let Some(frames) = split(&data)? {
            if !self.split {
                if !self.hidden.is_empty() {
                    return Err("不能混合裸隐藏帧和 VP9 超级帧".into());
                }
                packet.data = data;
                return Ok(vec![packet]);
            }
            for frame in frames {
                let mut part = packet.clone();
                part.data = frame.to_vec();
                if !visible(frame)? {
                    part.pts = None;
                }
                self.append(part, &mut out)?;
            }
        } else {
            packet.data = data;
            self.append(packet, &mut out)?;
        }
        Ok(out)
    }
}

// VP9 可以在帧内更新尺寸，也能引用八个旧画面之一。逐个检查隐藏帧和
// 可见帧，在解码器为参考图、运动矢量及重建面分配空间之前执行预算校验。
#[derive(Default)]
pub(super) struct Guard {
    refs: [(u32, u32); 8],
}
impl Guard {
    pub fn check(&mut self, data: &[u8]) -> Result<()> {
        if let Some(parts) = split(data)? {
            for frame in parts {
                self.frame(frame)?;
            }
        } else {
            self.frame(data)?;
        }
        Ok(())
    }
    fn frame(&mut self, data: &[u8]) -> Result<()> {
        let mut bits = rusty_vp9::BitReader::new(data);
        let h = rusty_vp9::parse_uncompressed_header(&mut bits, &self.refs)
            .map_err(|e| format!("无效的 VP9 帧头 {e}"))?;
        if h.show_existing_frame {
            return Ok(());
        }
        check_size((h.width, h.height))?;
        for (i, size) in self.refs.iter_mut().enumerate() {
            if h.key_frame || h.refresh_frame_flags & (1 << i) != 0 {
                *size = (h.width, h.height);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_damaged_indexes_before_decoding() {
        assert!(split(&[0x82, 0xc1, 1, 8, 0xc1]).is_err());
        assert!(split(&[0x82, 0xc0, 0, 0xc0]).is_err());
        assert!(Guard::default().check(&[0x82, 0x49, 0x83]).is_err());
    }
    #[test]
    fn hidden_frames_are_split_and_merged() {
        let hidden = Packet::from_data(0, vec![0x84, 1, 2, 3]);
        let mut shown = Packet::from_data(0, vec![0x86, 0]);
        shown.pts = Some(17);
        let mut merge = Superframes::new("vp9_superframe").unwrap();
        assert!(merge.process(hidden).unwrap().is_empty());
        let packet = merge.process(shown).unwrap().pop().unwrap();
        assert_eq!(packet.data, [0x84, 1, 2, 3, 0x86, 0, 0xc1, 4, 2, 0xc1]);
        let mut split = Superframes::new("vp9_superframe_split").unwrap();
        let frames = split.process(packet).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].pts, None);
        assert_eq!(frames[1].pts, Some(17));
    }
}

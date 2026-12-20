//! 两个独立的输入只各保留一个候选包，按解码时间戳合并。
use super::*;
use rff_core::Rational;

struct Pair {
    readers: [Box<dyn Demuxer>; 2],
    packets: [Option<Packet>; 2],
    ended: [bool; 2],
    offsets: [usize; 2],
    tails: Vec<Option<(i64, i64)>>,
    streams: Vec<Stream>,
    discard: Vec<bool>,
}
impl Demuxer for Pair {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(self.streams.clone())
    }
    fn set_discard(&mut self, mask: &[bool]) {
        self.discard = mask.to_vec();
        let (a, b) = mask.split_at(self.offsets[1]);
        self.readers[0].set_discard(a);
        self.readers[1].set_discard(b);
        self.ended = [a.iter().all(|v| *v), b.iter().all(|v| *v)];
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        for i in 0..2 {
            while !self.ended[i] && self.packets[i].is_none() {
                match self.readers[i].read_packet() {
                    Err(Error::Eof) => self.ended[i] = true,
                    Err(e) => return Err(e),
                    Ok(mut p) => {
                        let end = if i == 0 {
                            self.offsets[1]
                        } else {
                            self.streams.len()
                        };
                        if p.stream_index >= end - self.offsets[i] {
                            return Err(Error::invalid("输入流编号越界"));
                        }
                        p.stream_index += self.offsets[i];
                        if !self.discard[p.stream_index] {
                            if let Some((pts, valid)) = self.tails[p.stream_index]
                                && p.pts == Some(pts)
                            {
                                p.duration = valid;
                            }
                            self.packets[i] = Some(p);
                        }
                    }
                }
            }
        }
        let timestamp = |p: &Packet| {
            let Rational { num, den } = self.streams[p.stream_index].time_base;
            crate::av_rescale(
                p.dts.or(p.pts).unwrap_or_default(),
                i64::from(num) * 1_000_000,
                i64::from(den),
            )
        };
        let i = match &self.packets {
            [Some(a), Some(b)] => usize::from(timestamp(a) > timestamp(b)),
            [None, _] => 1,
            _ => 0,
        };
        self.packets[i].take().ok_or(Error::Eof)
    }
}

pub(super) fn pair(
    reg: &FormatRegistry,
    job: &mut Job,
    mut a: Box<dyn Demuxer>,
    mut streams: Vec<Stream>,
) -> Result<Box<dyn Demuxer>> {
    let path = job.extra_input.as_ref().ok_or("缺少第二个输入")?;
    if [&job.input, path]
        .iter()
        .all(|p| rff_io::is_pipe(p.to_str().unwrap_or_default()))
    {
        return Err("不能重复读取标准输入".into());
    }
    // 两个输入都要按复制模式读取压缩音轨，否则第二路 Ogg 的页时间戳和尾裁剪会丢失。
    let mut second = job.second(path);
    second.audio.clone_from(&job.audio);
    let (mut b, _) = input(reg, &second)?;
    let split = streams.len();
    // 两个文件的采样索引各自独立。应在重排轨道编号之前记录各自的 AAC 编辑终点。
    let mut tails = streams
        .iter()
        .map(|s| a.sample_index().and_then(|idx| movie::tail(idx, s)))
        .collect::<Vec<_>>();
    let next = b.read_header()?;
    job.second_access.header(&next)?;
    for mut stream in next {
        tails.push(b.sample_index().and_then(|idx| movie::tail(idx, &stream)));
        stream.index = streams.len();
        streams.push(stream);
    }
    let mut remapped = Vec::new();
    for (i, map) in job.maps.iter().enumerate() {
        if i >= 32 {
            return Err("流映射数量过多".into());
        }
        let optional = map.ends_with('?');
        let mut spec = map.trim_end_matches('?').split(':');
        let (start, end) = match spec.next() {
            Some("0") => (0, split),
            Some("1") => (split, streams.len()),
            _ => return Err("无效的输入编号".into()),
        };
        let selected = match spec.next() {
            None => (start..end).collect::<Vec<_>>(),
            Some(ty @ ("a" | "v" | "V" | "s")) => {
                let kind = match ty {
                    "a" => MediaType::Audio,
                    "v" | "V" => MediaType::Video,
                    _ => MediaType::Subtitle,
                };
                let mut it = (start..end).filter(|&idx| streams[idx].media_type == kind);
                if let Some(n) = spec.next() {
                    it.nth(n.parse()?).into_iter().collect()
                } else {
                    it.collect()
                }
            }
            Some(n) => start
                .checked_add(n.parse()?)
                .filter(|n| *n < end)
                .into_iter()
                .collect(),
        };
        if spec.next().is_some() || selected.is_empty() && !optional {
            return Err(format!("无法匹配流 {map}").into());
        }
        remapped.extend(selected.into_iter().map(|n| format!("0:{n}")));
        if remapped.len() > 32 {
            return Err("流映射数量过多".into());
        }
    }
    if !job.maps.is_empty() && remapped.is_empty() {
        return Err("没有选中可输出的轨道".into());
    }
    job.maps = remapped;
    let discard = vec![false; streams.len()];
    Ok(Box::new(Pair {
        readers: [a, b],
        packets: [None, None],
        ended: [false; 2],
        offsets: [0, split],
        tails,
        streams,
        discard,
    }))
}

// FLV 需要解析配置标签，TS 的音频参数来自第一个 ADTS 头。
// 只保留有上限的探测窗口；C 入口仍按原容器交付长度前缀和 ADTS 头。
struct Framed {
    inner: Box<dyn Demuxer>,
    flv: bool,
    raw: bool,
    streams: Vec<Stream>,
    pending: std::collections::VecDeque<Packet>,
    audio: Option<super::adts::Adts>,
    first: Option<i64>,
    step: Vec<i64>,
}
pub(crate) fn framed(fmt: &str, inner: Box<dyn Demuxer>) -> Box<dyn Demuxer> {
    if !matches!(fmt, "flv" | "mpegts") {
        return inner;
    }
    Box::new(Framed {
        inner,
        flv: fmt == "flv",
        raw: false,
        streams: vec![],
        pending: Default::default(),
        audio: None,
        first: None,
        step: vec![],
    })
}
impl Demuxer for Framed {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        use rff_format::{aac, avc};
        let mut streams = self.inner.read_header()?;
        if streams.len() > 1024 {
            return Err(Error::invalid("轨道过多"));
        }
        self.step = vec![0; streams.len()];
        let mut prev = vec![None; streams.len()];
        if self.flv {
            for s in &mut streams {
                if s.codec_id == CodecId::H264 {
                    let cfg = avc::parse_avcc(&s.extradata)
                        .ok_or_else(|| Error::invalid("无效的 FLV AVC 参数"))?;
                    (s.width, s.height) = avc::find_sps_annexb(&cfg.headers_annexb)
                        .and_then(avc::sps_dimensions)
                        .ok_or_else(|| Error::invalid("无效的 FLV 分辨率"))?;
                }
            }
        }
        let mut budget = limits::memory_bytes() / 32;
        for _ in 0..256 {
            let p = match self.inner.read_packet() {
                Ok(p) => p,
                Err(Error::Eof) => break,
                Err(e) => return Err(e),
            };
            budget = budget
                .checked_sub(p.data.len() + size_of::<Packet>())
                .ok_or_else(|| Error::invalid("探测数据超过预算"))?;
            let i = p.stream_index;
            let s = streams
                .get_mut(i)
                .ok_or_else(|| Error::invalid("输入轨道编号越界"))?;
            if s.codec_id == CodecId::Aac && !self.flv && s.extradata.is_empty() {
                if !matches!(p.data.as_slice(),[0xff,b,_,_,..] if b&0xf6==0xf0) {
                    return Err(Error::invalid("TS 缺少 AAC 参数"));
                }
                let a = p.data[2];
                let b = p.data[3];
                s.extradata = vec![
                    ((a >> 6) + 1) << 3 | ((a >> 3) & 7),
                    ((a & 7) << 5) | (b >> 3 & 0x18),
                ];
            }
            if let Some(dts) = p.dts.or(p.pts) {
                if let Some(last) = prev[i]
                    && last < dts
                {
                    self.step[i] = dts.saturating_sub(last)
                }
                prev[i] = Some(dts);
                if let Some(pts) = p.pts {
                    self.first = Some(self.first.map_or(pts, |first| first.min(pts)))
                }
            }
            self.pending.push_back(p);
            if self.step.iter().all(|v| *v > 0) {
                break;
            }
        }
        for s in &mut streams {
            if s.codec_id == CodecId::Aac {
                s.sample_rate = aac::asc_sample_rate(&s.extradata)
                    .ok_or_else(|| Error::invalid("缺少 AAC 采样率"))?;
                s.channels = u16::from(s.extradata.get(1).copied().unwrap_or_default() >> 3 & 15);
                if s.channels == 7 {
                    s.channels = 8;
                }
            }
        }
        self.streams = streams.clone();
        Ok(streams)
    }
    fn set_raw_samples(&mut self, raw: bool) -> bool {
        self.raw = raw;
        true
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        use rff_format::avc;
        let mut p = if self.audio.is_some() {
            None
        } else {
            Some(match self.pending.pop_front() {
                Some(p) => p,
                None => self.inner.read_packet()?,
            })
        };
        let i = p
            .as_ref()
            .map(|p| p.stream_index)
            .or_else(|| self.audio.as_ref().map(|a| a.packet.stream_index))
            .ok_or(Error::Eof)?;
        let s = self
            .streams
            .get(i)
            .ok_or_else(|| Error::invalid("输入流索引越界"))?;
        if s.codec_id == CodecId::Aac && !self.flv {
            if let Some(data) = p.take() {
                self.audio = Some(super::adts::Adts {
                    packet: data,
                    offset: 0,
                    samples: 0,
                })
            }
            let adts = self.audio.as_mut().ok_or(Error::Eof)?;
            let mut frame = adts.next(s.time_base)?;
            if adts.offset == adts.packet.data.len() {
                self.audio = None
            }
            if !self.raw {
                let len = if frame.data[1] & 1 == 0 { 9 } else { 7 };
                if frame.data.len() <= len {
                    return Err(Error::invalid("ADTS 数据缺失"));
                }
                frame.data.drain(..len);
            }
            frame.flags.keyframe = true;
            p = Some(frame)
        }
        let mut p = p.ok_or(Error::Eof)?;
        if s.codec_id == CodecId::H264 {
            if self.flv {
                if let (Some(pts), Some(dts)) = (p.pts, p.dts)
                    && pts.saturating_sub(dts) >= 1 << 23
                {
                    p.pts = Some(pts.saturating_sub(1 << 24))
                }
                if !self.raw {
                    let cfg = avc::parse_avcc(&s.extradata)
                        .ok_or_else(|| Error::invalid("FLV 缺少 AVC 参数"))?;
                    let mut data = if p.flags.keyframe {
                        cfg.headers_annexb
                    } else {
                        vec![]
                    };
                    avc::avcc_to_annexb(&p.data, cfg.nal_len, &mut data);
                    p.data = data;
                }
            } else if avc::split_annexb(&p.data)
                .iter()
                .any(|n| n.first().is_some_and(|v| v & 31 == 5))
            {
                p.flags.keyframe = true
            }
        }
        if !self.raw {
            let base = self.first.unwrap_or(0);
            p.pts = p.pts.map(|n| n.saturating_sub(base));
            p.dts = p.dts.map(|n| n.saturating_sub(base));
        }
        if p.duration == 0 {
            p.duration = self.step[i]
        }
        p.time_base = s.time_base;
        Ok(p)
    }
}

// Y4M 输入的像素比例在 A 字段。仅补充底层没有保留的头信息，不读取或缓存像素。
struct Y4m {
    inner: Box<dyn Demuxer>,
    aspect: Option<(u32, u32)>,
    default_rate: bool,
    color_tag: Option<String>,
}

pub(super) fn y4m(inner: Box<dyn Demuxer>, head: &[u8]) -> Result<Box<dyn Demuxer>> {
    let end = head
        .iter()
        .position(|&c| c == b'\n')
        .ok_or("Y4M 文件头过长或不完整")?;
    let mut aspect = None;
    let mut default_rate = true;
    let mut color_tag = None;
    for token in std::str::from_utf8(&head[..end])?.split_ascii_whitespace() {
        if let Some(value) = token.strip_prefix('A') {
            let (n, d) = value.split_once(':').ok_or("无效的 Y4M 像素比例")?;
            let (n, d) = (n.parse::<u32>()?, d.parse::<u32>()?);
            if n > 0 && d > 0 {
                let gcd = crate::av_gcd(n.into(), d.into()) as u32;
                aspect = Some((n / gcd, d / gcd));
            }
        }
        if token.starts_with('C') {
            color_tag = Some(token.to_owned());
        }
        if let Some(value) = token.strip_prefix('F') {
            default_rate = value == "0:0";
        }
    }
    Ok(Box::new(Y4m {
        inner,
        aspect,
        default_rate,
        color_tag,
    }))
}
impl Demuxer for Y4m {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        let mut streams = self.inner.read_header()?;
        if let [s] = &mut streams[..] {
            s.pixel_aspect = self.aspect;
            s.codec_string = self.color_tag.take();
            if self.default_rate {
                s.time_base = Rational::new(1, 25);
            }
        }
        Ok(streams)
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        self.inner.read_packet()
    }
    fn set_discard(&mut self, mask: &[bool]) {
        self.inner.set_discard(mask);
    }
}

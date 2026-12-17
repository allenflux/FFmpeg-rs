//! 本地 concat 解封装。只保留文件清单、首段流参数和当前解封装器。
use super::*;
use rff_core::Rational;

struct Entry {
    path: PathBuf,
    duration: Option<i64>,
}

// ffconcat 使用单引号和引号外的反斜杠，不能把路径作为 shell 命令处理。
fn filename(s: &str) -> Result<String> {
    let mut out = String::new();
    let mut quoted = false;
    let mut chars = s.trim_start().chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => quoted = !quoted,
            '\\' if !quoted => out.push(chars.next().ok_or("concat 文件名转义不完整")?),
            c if c.is_whitespace() && !quoted => {
                let tail = chars.as_str().trim_start();
                if !tail.is_empty() && !tail.starts_with('#') {
                    return Err("concat 文件名含空格需加单引号".into());
                }
                break;
            }
            _ => out.push(c),
        }
    }
    if quoted || out.is_empty() || out.contains(['\0', ':']) || out == "-" {
        return Err("concat 只接受本地文件名".into());
    }
    Ok(out)
}

fn entries(job: &Job) -> Result<Vec<Entry>> {
    let list = job.input.canonicalize()?;
    let dir = list.parent().ok_or("concat 清单目录无效")?;
    if !list.is_file() {
        return Err("concat 清单必须是普通文件".into());
    }
    let mut text = String::new();
    let cap = (limits::memory_bytes() / 64).min(1 << 20);
    File::open(&list)?
        .take(cap as u64 + 1)
        .read_to_string(&mut text)?;
    if text.len() > cap {
        return Err("concat 清单超过预算".into());
    }
    let safe = job.safe.unwrap_or(true);
    let output = job.output.canonicalize().ok();
    let mut items: Vec<Entry> = Vec::new();
    let mut bytes = 0;
    for (n, line) in text.lines().enumerate() {
        let line = line.trim_start();
        if line.is_empty()
            || line.starts_with('#')
            || (n == 0 && line.trim_end() == "ffconcat version 1.0")
        {
            continue;
        }
        match line.split_once(char::is_whitespace) {
            Some(("file", arg)) => {
                if items.len() >= 4096 {
                    return Err("concat 最多支持 4096 段".into());
                }
                let name = filename(arg)?;
                if safe
                    && name.split('/').any(|part| {
                        part.is_empty()
                            || part.starts_with('.')
                            || !part
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                    })
                {
                    return Err(format!("concat 不安全路径 {name}").into());
                }
                let path = dir.join(name).canonicalize()?;
                bytes += path.as_os_str().len();
                if bytes > cap * 2
                    || !path.is_file()
                    || (safe && !path.starts_with(dir))
                    || output.as_ref() == Some(&path)
                    || path == list
                    || extension(&path) == "m3u8"
                {
                    return Err("concat 输入不是允许的本地媒体文件或路径超过预算".into());
                }
                items.push(Entry {
                    path,
                    duration: None,
                });
            }
            Some(("duration", arg)) => {
                let secs: f64 = arg.trim().parse()?;
                let entry = items.last_mut().ok_or("duration 必须跟在 file 后面")?;
                if entry.duration.is_some() || !(0.000001..=86400000.).contains(&secs) {
                    return Err("concat 时长无效".into());
                }
                entry.duration = Some((secs * 1e9).round() as i64);
            }
            _ => return Err(format!("不支持的 concat 指令，第 {} 行", n + 1).into()),
        }
    }
    Ok(items)
}

fn compatible(a: &Stream, b: &Stream) -> bool {
    a.codec_id == b.codec_id
        && a.media_type == b.media_type
        && a.time_base == b.time_base
        && a.width == b.width
        && a.height == b.height
        && a.pixel_format == b.pixel_format
        && a.sample_rate == b.sample_rate
        && a.channels == b.channels
        && a.sample_format == b.sample_format
        && a.extradata == b.extradata
        && a.display_matrix == b.display_matrix
        && a.pixel_aspect == b.pixel_aspect
}

// 片段间采用纳秒整数时间轴，按各流时间基一次性换算偏移，避免逐帧舍入误差。
fn nanos(t: i64, tb: Rational) -> rff_core::Result<i64> {
    let num = i128::from(t) * i128::from(tb.num) * 1_000_000_000;
    i64::try_from(num / i128::from(tb.den)).map_err(|_| Error::invalid("concat 时间戳溢出"))
}

fn segment(path: &Path, access: &crate::access::Input) -> Job {
    let mut j = Job::for_input(path);
    j.access = access.clone();
    j
}

struct Chain {
    access: crate::access::Input,
    reg: FormatRegistry,
    remaining: std::vec::IntoIter<Entry>,
    reader: Option<Box<dyn Demuxer>>,
    streams: Vec<Stream>,
    last_dts: Vec<Option<i64>>,
    duration: Option<i64>,
    start: i64,
    origin: Option<i64>,
    end: i64,
}

impl Chain {
    fn advance(&mut self) -> Result<()> {
        self.reader = None;
        let Some(entry) = self.remaining.next() else {
            return Ok(());
        };
        let (mut demux, mp4) = input(&self.reg, &segment(&entry.path, &self.access))?;
        let streams = demux.read_header()?;
        self.access.header(&streams)?;
        if streams.len() != self.streams.len()
            || streams
                .iter()
                .zip(&self.streams)
                .any(|(a, b)| !compatible(a, b))
        {
            return Err(
                format!("concat 流编码、时间基或参数不匹配 {}", entry.path.display()).into(),
            );
        }
        self.start = match self.duration {
            Some(d) => self.start.checked_add(d).ok_or("concat 总时长溢出")?,
            None if self.end > self.start => self.end,
            _ => return Err("concat 无法计算片段时长".into()),
        };
        self.end = self.start;
        self.origin = mp4.then_some(0);
        self.duration = entry.duration;
        self.reader = Some(demux);
        Ok(())
    }
}

impl Demuxer for Chain {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(self.streams.clone())
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        loop {
            let mut p = match self.reader.as_mut().ok_or(Error::Eof)?.read_packet() {
                Err(Error::Eof) => {
                    self.advance().map_err(|e| Error::invalid(e.to_string()))?;
                    continue;
                }
                other => other?,
            };
            let i = p.stream_index;
            let stream = self
                .streams
                .get(i)
                .ok_or_else(|| Error::invalid("concat 流编号越界"))?;
            let tb = stream.time_base;
            let overflow = || Error::invalid("concat 时间戳越界");
            let pts = p
                .pts
                .or(p.dts)
                .ok_or_else(|| Error::invalid("concat 缺少时间戳"))?;
            // 后续 AAC 段开头可能带完整的负时间预卷，不能覆盖上一段末包。
            if self.start > 0
                && stream.codec_id == CodecId::Aac
                && pts < 0
                && pts.saturating_add(p.duration) <= 0
            {
                continue;
            }
            let origin = *self.origin.get_or_insert(nanos(pts.max(0), tb)?);
            let den = i128::from(tb.num) * 1_000_000_000;
            let delta = i128::from(self.start.checked_sub(origin).ok_or_else(overflow)?)
                * i128::from(tb.den);
            let shift = i64::try_from((delta + delta.signum() * (den / 2)) / den)
                .map_err(|_| overflow())?;
            let adjust = |v: i64| v.checked_add(shift).ok_or_else(overflow);
            p.pts = p.pts.map(adjust).transpose()?;
            p.dts = p.dts.map(adjust).transpose()?;
            let dts = p.dts.or(p.pts).ok_or_else(overflow)?;
            let mut duration = p.duration;
            if let Some(prev) = self.last_dts[i] {
                if dts < prev {
                    return Err(Error::invalid("concat 解码时间戳回退"));
                }
                if duration <= 0 {
                    duration = dts.saturating_sub(prev);
                }
            }
            self.last_dts[i] = Some(dts);
            let end = adjust(pts)?
                .checked_add(duration.max(0))
                .ok_or_else(overflow)?;
            self.end = self.end.max(nanos(end, tb)?);
            return Ok(p);
        }
    }
}

pub(super) fn open(reg: &FormatRegistry, job: &Job) -> Result<(Box<dyn Demuxer>, bool)> {
    let mut remaining = entries(job)?.into_iter();
    let first = remaining.next().ok_or("concat 清单为空")?;
    let (mut reader, mp4) = input(reg, &segment(&first.path, &job.access))?;
    let mut streams = reader.read_header()?;
    if streams.is_empty() || streams.len() > 64 {
        return Err("concat 输入流数量无效".into());
    }
    for s in &mut streams {
        if s.time_base.num <= 0 || s.time_base.den <= 0 {
            return Err("concat 流时间基无效".into());
        }
        s.duration = None;
        s.nb_frames = None;
    }
    let chain = Chain {
        access: job.access.clone(),
        reg: formats(),
        remaining,
        reader: Some(reader),
        last_dts: vec![None; streams.len()],
        streams,
        duration: first.duration,
        start: 0,
        origin: mp4.then_some(0),
        end: 0,
    };
    Ok((Box::new(chain), false))
}

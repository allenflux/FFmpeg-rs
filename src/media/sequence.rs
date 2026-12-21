//! image2 按帧读写，每次只持有当前图像。文件发布沿用同目录匿名暂存。
use super::*;
use crate::convert::pixels::Format;
use std::io::BufRead;
mod bitmap;
mod netpbm;
mod qoi;
mod rle;
mod xwd;

fn dimensions(job: &Job, w: u32, h: u32, name: &str) -> Result<((usize, usize), usize)> {
    if w == 0 || h == 0 {
        return Err("无效的图像尺寸".into());
    }
    job.access.dimensions(w, h)?;
    let size = (w as usize, h as usize);
    let bytes = Format::parse(name)?.bytes(size)?;
    job.access.allocation(bytes)?;
    if bytes > limits::memory_bytes() / 8 {
        return Err("图像超过内存预算".into());
    }
    Ok((size, bytes))
}

fn read_image(
    frame: &mut Job,
    fmt: &str,
    reader: &mut BufReader<File>,
) -> Result<(Box<dyn Demuxer>, bool)> {
    match extension(&frame.input).as_str() {
        "xbm" | "wbmp" => bitmap::read(frame, fmt, reader),
        "pcx" => rle::read_pcx(frame, fmt, reader),
        "qoi" => qoi::read(frame, fmt, reader),
        "xwd" => xwd::read(frame, fmt, reader),
        _ => netpbm::read(frame, fmt, reader),
    }
}

fn write_image(
    file: &mut File,
    size: (usize, usize),
    ext: &str,
    name: &str,
    data: &[u8],
) -> Result<()> {
    match ext {
        "xbm" | "wbmp" => bitmap::write(file, size, ext, name, data),
        "qoi" => qoi::write(file, size, name, data),
        "xwd" => xwd::write(file, size, name, data),
        _ => netpbm::write(file, size, ext, name, data),
    }
}

fn portable(ext: &str) -> bool {
    matches!(
        ext,
        "ppm" | "pgm" | "pam" | "pfm" | "pbm" | "qoi" | "xwd" | "xbm" | "wbmp"
    )
}

pub(crate) fn reading(job: &Job) -> bool {
    let ext = extension(&job.input);
    !job.raw.pgmyuv
        && !pixels::pgm_trim(job)
        && matches!(
            job.input_fmt.as_deref(),
            None | Some("image2" | "image2pipe")
        )
        && (portable(&ext)
            || (ext == "pcx" && job.input_fmt.as_deref() != Some("image2pipe"))
            || (still::detect(job).is_some() && job.input.to_string_lossy().contains('%')))
}

pub(super) fn writing(job: &Job) -> bool {
    let ext = extension(&job.output);
    (job.raw.pgmyuv || matches!(job.input_fmt.as_deref(), Some("rawvideo" | "lavfi")))
        && matches!(
            job.output_fmt.as_deref(),
            None | Some("image2" | "image2pipe")
        )
        && (portable(&ext) || matches!(ext.as_str(), "bmp" | "exr" | "sgi" | "tga" | "sun" | "pcx"))
}

struct Frames {
    pipe: Option<BufReader<File>>,
    settings: Job,
    template: String,
    fmt: String,
    stream: Stream,
    first: Option<Packet>,
    start: usize,
    pos: usize,
}

// 只有存在性检查需要本地文件名。真正打开文件、检查协议时保留原始 URL，
// 避免把 file: 后面的路径再次当成协议来解析。
fn local(path: &Path) -> &Path {
    path.to_str()
        .and_then(|s| s.strip_prefix("file:"))
        .map_or(path, Path::new)
}

// 对未指定输入格式的单张图，按 img2dec 的探测顺序检查白名单。
// 编号模板及显式的 image2/image2pipe 由调用方处理，不能因后缀相同混用。
fn single_format(head: &[u8]) -> &'static str {
    if let [b'P', magic, rest @ ..] = head {
        let n = rest.iter().take_while(|&&b| b == b'\r').count();
        if matches!(&rest[n..], [b'\n', b'#' | b'0'..=b'9', ..]) {
            return match magic {
                b'1' | b'4' => "pbm_pipe",
                b'2' | b'5' => "pgm_pipe",
                b'3' | b'6' => "ppm_pipe",
                b'7' => "pam_pipe",
                b'F' | b'f' => "pfm_pipe",
                _ => "image2",
            };
        }
    }
    if head.starts_with(b"#define") || head.starts_with(b"/* XBM X10 format */") {
        return "xbm_pipe";
    }
    if head.starts_with(b"qoif") {
        return "qoi_pipe";
    }
    if head.len() >= 128
        && head[0] == 10
        && head[1] <= 5
        && head[2] == 1
        && head[3] == 8
        && head[64] == 0
        && head[74..128].iter().all(|&b| b == 0)
    {
        return "pcx_pipe";
    }
    if head.len() >= 100 {
        let word = |i: usize| u32::from_be_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]);
        let (w, bits, pad) = (
            u64::from(word(16)),
            u64::from(word(44)),
            u64::from(word(40)),
        );
        if word(0) >= 100
            && word(4) == 7
            && word(8) == 2
            && (1..=32).contains(&word(12))
            && w > 0
            && word(20) > 0
            && word(28) <= 1
            && matches!(word(32), 8 | 16 | 32)
            && word(36) <= 1
            && matches!(pad, 8 | 16 | 32)
            && (1..=32).contains(&bits)
            && word(68) <= 256
            && u64::from(word(48)) >= (w * bits).div_ceil(pad) * (pad / 8)
        {
            return "xwd_pipe";
        }
    }
    "image2"
}

fn decode(
    settings: &Job,
    fmt: &str,
    input: PathBuf,
    pipe: Option<&mut BufReader<File>>,
) -> Result<(Stream, Packet)> {
    let mut frame = settings.picture(input);
    let auto = settings.input_fmt.is_none() && !settings.input.to_string_lossy().contains('%');
    let kind = if pipe.is_some() {
        Some("image2pipe")
    } else if auto {
        None
    } else {
        Some("image2")
    };
    frame.access.start(&frame.input, kind)?;
    let (mut picture, _) = if let Some(kind) = still::detect(&frame) {
        still::open(&mut frame, fmt, kind)?
    } else if let Some(reader) = pipe {
        read_image(&mut frame, fmt, reader)?
    } else {
        let mut reader = BufReader::new(crate::source::open(&frame.input)?);
        if auto {
            frame.access.format(single_format(reader.fill_buf()?))?;
        }
        read_image(&mut frame, fmt, &mut reader)?
    };
    let stream = picture.read_header()?.pop().ok_or("图片缺少视频流")?;
    Ok((stream, picture.read_packet()?))
}

pub(super) fn open(job: &mut Job, fmt: &str) -> Result<(Box<dyn Demuxer>, bool)> {
    if job.video.as_deref() == Some("copy") || job.complex.is_some() || job.fps.is_some() {
        return Err("该图片序列不支持指定的流复制或滤镜".into());
    }
    let template = job.input.to_str().ok_or("无效的图片路径")?.to_owned();
    let start = (0..5)
        .find(|&n| pixels::path(&template, n).is_ok_and(|p| local(&p).is_file()))
        .ok_or("未找到图片序列")?;
    let mut pipe = if job.input_fmt.as_deref() == Some("image2pipe") {
        if !portable(&extension(&job.input)) || template.contains('%') {
            return Err("不支持该图片管道格式".into());
        }
        Some(BufReader::new(crate::source::open(&job.input)?))
    } else {
        None
    };
    let (mut stream, first) = decode(job, fmt, pixels::path(&template, start)?, pipe.as_mut())?;
    if template.contains('%') || pipe.is_some() {
        stream.duration = None;
        stream.nb_frames = None;
    }
    let settings = job.picture(job.input.clone());
    if checksum::Kind::parse(fmt).is_some()
        && matches!(job.video.as_deref(), None | Some("rawvideo"))
    {
        job.video = Some("copy".into());
        job.video_filter.clear();
    }
    Ok((
        Box::new(Frames {
            pipe,
            settings,
            template,
            fmt: fmt.into(),
            stream,
            first: Some(first),
            start,
            pos: 0,
        }),
        false,
    ))
}

impl Demuxer for Frames {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        let mut pkt = if let Some(first) = self.first.take() {
            first
        } else {
            if let Some(input) = &mut self.pipe {
                if input.fill_buf()?.is_empty() {
                    return Err(Error::Eof);
                }
            } else if !self.template.contains('%') {
                return Err(Error::Eof);
            }
            let path = pixels::path(&self.template, self.start + self.pos)
                .map_err(|_| Error::invalid("无效的图片模板"))?;
            if !local(&path).try_exists()? {
                return Err(Error::Eof);
            }
            let (s, p) = decode(&self.settings, &self.fmt, path, self.pipe.as_mut())
                .map_err(|e| Error::invalid(e.to_string()))?;
            if s.width != self.stream.width
                || s.height != self.stream.height
                || s.pixel_format != self.stream.pixel_format
            {
                return Err(Error::invalid("图片序列中途更换像素布局"));
            }
            p
        };
        pkt.pts = Some(self.pos as i64);
        pkt.dts = pkt.pts;
        self.pos += 1;
        Ok(pkt)
    }
}

pub(super) fn write(mut job: Job) -> Result<()> {
    let ext = extension(&job.output);
    if job.video.as_deref().is_some_and(|v| v != ext)
        || job.start != 0.0
        || job.file_size.is_some()
        || job.video_bsf.is_some()
    {
        return Err("图片输出不支持指定的流选项".into());
    }
    if let Some(q) = job.vopts.get("qscale") {
        // 无损编码仍校验公共量化选项的数值，不对像素做有损量化。
        if !q.parse::<f64>()?.is_finite() {
            return Err("无效的量化参数".into());
        }
    }
    let compression = job.vopts.get("compression");
    if compression.is_some() && ext != "exr" {
        return Err("-compression 只适用于 EXR".into());
    }
    let compression = compression.unwrap_or("none").to_owned();
    let default = match ext.as_str() {
        "pgm" => "gray",
        "pbm" | "xbm" => "monow",
        "wbmp" => "monob",
        "bmp" | "tga" | "sun" => "bgr24",
        "exr" | "pfm" => "gbrpf32le",
        _ => "rgb24",
    };
    let name = job
        .output_pixel_format
        .get_or_insert_with(|| default.into())
        .clone();
    let template = job.output.to_str().ok_or("无效的图片路径")?.to_owned();
    if job.input == job.output {
        return Err("禁止覆盖输入序列".into());
    }
    let (mut reader, _) = pixels::open(&mut job, "rawvideo")?;
    let stream = reader.read_header()?.pop().ok_or("输入缺少图像")?;
    job.access.header(std::slice::from_ref(&stream))?;
    let size = (stream.width as usize, stream.height as usize);
    let bytes = Format::parse(&name)?.bytes(size)?;
    job.access.allocation(bytes)?;
    if ext == "exr" && bytes > limits::memory_bytes() / 6 {
        return Err("EXR 输出超过内存预算".into());
    }
    if job.selected(std::slice::from_ref(&stream), false)? != [0] {
        return Err("图片输出需要一个视频流".into());
    }
    let count = job.end.map_or(u64::MAX, |end| {
        (end * f64::from(stream.time_base.den) / f64::from(stream.time_base.num)).ceil() as u64
    });
    let mut pipe = if job.output_fmt.as_deref() == Some("image2pipe") {
        if !portable(&ext) {
            return Err("不支持该管道输出格式".into());
        }
        Some(Staging::open(&job)?)
    } else {
        None
    };
    for index in 0..job.max_frames.unwrap_or(u64::MAX).min(count) {
        let packet = match reader.read_packet() {
            Err(Error::Eof) => break,
            r => r?,
        };
        if packet.data.len() != bytes {
            return Err("图片像素长度错误".into());
        }
        if let Some((_, file)) = pipe.as_mut() {
            write_image(file, size, &ext, &name, &packet.data)?;
            continue;
        }
        if index != 0 && !template.contains('%') {
            return Err("多帧输出需要编号模板".into());
        }
        job.output = pixels::path(&template, usize::try_from(index + 1)?)?;
        if job.raw.pgmyuv && job.output.exists() && job.input.to_string_lossy().contains('%') {
            let input = job.input.to_str().ok_or("无效的输入路径")?;
            let filename = job.output.canonicalize()?;
            for n in index..=index + 5 {
                if pixels::path(input, n.try_into()?)?
                    .canonicalize()
                    .is_ok_and(|p| p == filename)
                {
                    return Err("禁止覆盖输入图片".into());
                }
            }
        }
        let (stage, mut file) = Staging::open(&job)?;
        match ext.as_str() {
            "exr" => write_exr(
                &mut file,
                size,
                &name,
                &packet.data,
                &compression,
                stream.pixel_aspect,
            )?,
            "pcx" => rle::pcx(&mut file, size, &name, &packet.data, stream.pixel_aspect)?,
            "sgi" => rle::sgi(&mut file, size, &name, &packet.data)?,
            "sun" => rle::sun(&mut file, size, &name, &packet.data)?,
            "tga" => rle::tga(&mut file, size, &name, &packet.data)?,
            "bmp" if name == "bgr24" => bmp(&mut file, size, &packet.data)?,
            _ => write_image(&mut file, size, &ext, &name, &packet.data)?,
        }
        stage.publish(&job, file)?;
    }
    if let Some((stage, file)) = pipe {
        stage.publish(&job, file)?;
    }
    Ok(())
}

fn bmp(file: &mut File, (w, h): (usize, usize), data: &[u8]) -> Result<()> {
    let stride = (3 * w).next_multiple_of(4);
    let len = u32::try_from(stride * h)?;
    file.write_all(b"BM")?;
    for word in [
        len.checked_add(54).ok_or("BMP 尺寸过大")?,
        0,
        54,
        40,
        w as u32,
        h as u32,
        24 << 16 | 1,
        0,
        len,
        0,
        0,
        0,
        0,
    ] {
        file.write_all(&word.to_le_bytes())?;
    }
    for row in data.chunks_exact(w * 3).rev() {
        file.write_all(row)?;
        file.write_all(&[0; 3][..stride - 3 * w])?;
    }
    Ok(())
}

fn write_exr(
    file: &mut File,
    size: (usize, usize),
    name: &str,
    data: &[u8],
    codec: &str,
    aspect: Option<(u32, u32)>,
) -> Result<()> {
    use exr::prelude::{
        AnyChannel, AnyChannels, Compression, Encoding, FlatSamples, Image, Layer, LayerAttributes,
        WritableImage,
    };
    let compression = match codec {
        "none" | "0" => Compression::Uncompressed,
        "rle" | "1" => Compression::RLE,
        "zip1" | "2" => Compression::ZIP1,
        "zip16" | "3" => Compression::ZIP16,
        _ => return Err("不支持该 EXR 压缩方法".into()),
    };
    let labels: &[&str] = match name {
        "gbrpf32le" => &["G", "B", "R"],
        "gbrapf32le" => &["G", "B", "R", "A"],
        "grayf32le" => &["Y"],
        _ => return Err("EXR 需要浮点像素".into()),
    };
    let channels = AnyChannels::sort(
        labels
            .iter()
            .zip(data.chunks_exact(size.0 * size.1 * 4))
            .map(|(&label, plane)| {
                let samples = plane
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|p| f32::from_le_bytes(*p))
                    .collect();
                AnyChannel::new(label, FlatSamples::F32(samples))
            })
            .collect(),
    );
    let encoding = Encoding {
        compression,
        ..Encoding::UNCOMPRESSED
    };
    let layer = Layer::new(size, LayerAttributes::default(), encoding, channels);
    let mut image = Image::from_layer(layer);
    if let Some((n, d)) = aspect.filter(|&(n, d)| n > 0 && d > 0) {
        image.attributes.pixel_aspect = n as f32 / d as f32;
        image.write().non_parallel().to_unbuffered(file)?;
        return Ok(());
    }
    // EXR 库默认补写方形像素，但未声明比例的原版图像没有这个字段。
    // 单层扫描线文件去掉该属性后，块偏移也得相应前移。
    let mut bytes = Vec::new();
    image
        .write()
        .non_parallel()
        .to_buffered(io::Cursor::new(&mut bytes))?;
    let attrs = openexr::check_header(&mut io::Cursor::new(&bytes), bytes.len())?;
    let field = attrs.aspect.ok_or("EXR 编码器缺少比例属性")?;
    let rows = if compression == Compression::ZIP16 {
        16
    } else {
        1
    };
    let end = attrs.table + size.1.div_ceil(rows) * 8;
    for entry in bytes
        .get_mut(attrs.table..end)
        .ok_or("EXR 块偏移表缺失")?
        .as_chunks_mut::<8>()
        .0
    {
        let offset = u64::from_le_bytes(*entry);
        let updated = offset
            .checked_sub(field.len() as u64)
            .ok_or("EXR 块偏移错误")?;
        entry.copy_from_slice(&updated.to_le_bytes());
    }
    file.write_all(&bytes[..field.start])?;
    file.write_all(&bytes[field.end..])?;
    Ok(())
}

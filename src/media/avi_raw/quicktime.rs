// SPDX-License-Identifier: LGPL-2.1-or-later
//! QuickTime 原始视频及 Animation。参考 libavformat/movenc.c 的时间基和分块规则。
//! 单独验证 sample table 和媒体范围，不使用文件内声明的样本数量来分配数据区。
use super::{
    File, Format, Header, Job, Kind, Md5Writer, Read, Result, Seek, SeekFrom, convert, scc,
};

mod qtrle;
const TYPES: [(&str, [u8; 4], u16); 4] = [
    ("bgr24", *b"24BG", 24),
    ("rgb555le", *b"L555", 16),
    ("rgb565le", *b"L565", 16),
    ("v30xle", *b"v410", 24),
];
const MATRIX: [u32; 9] = [65536, 0, 0, 0, 65536, 0, 0, 0, 1 << 30];

fn words(buf: &mut Vec<u8>, values: &[u32]) {
    for v in values {
        buf.extend(v.to_be_bytes());
    }
}
fn atom(buf: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    words(buf, &[data.len() as u32 + 8]);
    buf.extend(tag);
    buf.extend(data);
}
fn nums(buf: &mut Vec<u8>, tag: &[u8; 4], values: &[u32]) {
    words(buf, &[values.len() as u32 * 4 + 8]);
    buf.extend(tag);
    words(buf, values);
}
fn handler(buf: &mut Vec<u8>, kind: &[u8; 8], name: &[u8]) {
    let mut data = vec![0; 4];
    data.extend(kind);
    data.extend([0; 12]);
    data.push(name.len() as u8);
    data.extend(name);
    atom(buf, b"hdlr", &data);
}

fn sample_description(h: &Header, exact: bool, rle: bool) -> Result<Vec<u8>> {
    let (w, y) = (h.size.0 as u32, h.size.1 as u32);
    let (_, tag, depth) = if rle {
        ("qtrle", *b"rle ", qtrle::depth(h.kind.input()?.name())?)
    } else {
        TYPES
            .into_iter()
            .find(|v| h.kind == Kind::Plain(v.0))
            .ok_or("不支持的 MOV 原始像素格式")?
    };
    let v410 = &tag == b"v410";
    let mut data = vec![];
    words(
        &mut data,
        &[
            0,
            1,
            if v410 { 2 << 16 } else { 0 },
            u32::from_be_bytes(*b"FFMP"),
            if rle { 512 } else { 0 },
            if rle { 512 } else { 1024 },
            w << 16 | y,
            72 << 16,
            72 << 16,
            0,
        ],
    );
    data.extend(1u16.to_be_bytes());
    let codec = if rle {
        if exact {
            "Lavc qtrle"
        } else {
            "Lavc63.31.101 qtrle"
        }
    } else if exact {
        "Lavc rawvideo"
    } else {
        "Lavc63.31.101 rawvideo"
    };
    data.push(codec.len() as u8);
    data.extend(codec.as_bytes());
    data.resize(42 + 32, 0);
    data.extend(depth.to_be_bytes());
    data.extend([255, 255]);
    atom(&mut data, b"fiel", &[1, 0]);
    if v410 {
        nums(&mut data, b"clap", &[w, 1, y, 1, 0, 1, 0, 1]);
    }
    let mut stsd = vec![];
    words(&mut stsd, &[0, 1]);
    atom(&mut stsd, &tag, &data);
    Ok(stsd)
}

fn moov(
    h: &Header,
    count: u32,
    bytes: u32,
    start: u32,
    exact: bool,
    packets: Option<&qtrle::Samples>,
) -> Result<Vec<u8>> {
    let (w, y) = (h.size.0 as u32, h.size.1 as u32);
    let (mut scale, mut duration) = (h.fps.0 as u32, h.fps.1 as u32);
    let movie_scale = scale.max(1000);
    while scale < 10000 {
        scale *= 2;
        duration = duration.checked_mul(2).ok_or("MOV 时间基越界")?;
    }
    let ticks = duration
        .checked_mul(count)
        .ok_or("MOV 媒体时长超出 32 位")?;
    let ms = u32::try_from((u64::from(ticks) * u64::from(movie_scale)).div_ceil(scale as u64))?;
    let mut root = vec![];
    let mut mvhd = vec![];
    words(&mut mvhd, &[0, 0, 0, movie_scale, ms, 65536, 1 << 24, 0, 0]);
    words(&mut mvhd, &MATRIX);
    words(&mut mvhd, &[0, 0, 0, 0, 0, 0, 2]);
    atom(&mut root, b"mvhd", &mvhd);
    let mut trak = vec![];
    let mut tkhd = vec![];
    words(&mut tkhd, &[15, 0, 0, 1, 0, ms, 0, 0, 0, 0]);
    words(&mut tkhd, &MATRIX);
    words(&mut tkhd, &[w << 16, y << 16]);
    atom(&mut trak, b"tkhd", &tkhd);
    let mut edits = vec![];
    nums(&mut edits, b"elst", &[0, 1, ms, 0, 65536]);
    atom(&mut trak, b"edts", &edits);
    let mut mdia = vec![];
    nums(&mut mdia, b"mdhd", &[0, 0, 0, scale, ticks, 0x55c40000]);
    handler(&mut mdia, b"mhlrvide", b"VideoHandler");
    let mut minf = vec![];
    nums(&mut minf, b"vmhd", &[1, 0, 0]);
    handler(&mut minf, b"dhlrurl ", b"DataHandler");
    let mut dinf = vec![];
    nums(
        &mut dinf,
        b"dref",
        &[0, 1, 12, u32::from_be_bytes(*b"url "), 1],
    );
    atom(&mut minf, b"dinf", &dinf);
    let mut stbl = vec![];
    atom(
        &mut stbl,
        b"stsd",
        &sample_description(h, exact, packets.is_some())?,
    );
    nums(&mut stbl, b"stts", &[0, 1, count, duration]);
    if let Some(p) = packets {
        p.index(&mut stbl, start)?;
    } else {
        // 连续样本尽量合块，合并后的大小严格小于 1 MiB，末块另列实际样本数。
        let per = (((1 << 20) - 1) / bytes).clamp(1, count);
        let n = count.div_ceil(per);
        if count.is_multiple_of(per) {
            nums(&mut stbl, b"stsc", &[0, 1, 1, per, 1]);
        } else {
            nums(&mut stbl, b"stsc", &[0, 2, 1, per, 1, n, count % per, 1]);
        }
        nums(&mut stbl, b"stsz", &[0, bytes, count]);
        let mut offsets = vec![];
        words(&mut offsets, &[0, n]);
        for i in 0..n {
            words(
                &mut offsets,
                &[start.checked_add(i * per * bytes).ok_or("MOV 偏移溢出")?],
            );
        }
        atom(&mut stbl, b"stco", &offsets);
    }
    atom(&mut minf, b"stbl", &stbl);
    atom(&mut mdia, b"minf", &minf);
    atom(&mut trak, b"mdia", &mdia);
    atom(&mut root, b"trak", &trak);
    if !exact {
        let mut udta = vec![];
        atom(&mut udta, b"\xa9swr", b"\x00\x0d\x55\xc4Lavf63.21.102");
        atom(&mut root, b"udta", &udta);
    }
    let mut buf = vec![];
    atom(&mut buf, b"moov", &root);
    Ok(buf)
}

pub(super) fn encode(
    job: &Job,
    h: &Header,
    count: u32,
    mut next: impl FnMut() -> Result<Vec<u8>>,
) -> Result<()> {
    if count == 0 {
        return Err("MOV 没有可写入的视频帧".into());
    }
    if job.video.as_deref() == Some("qtrle") {
        return qtrle::encode(job, h, count, next);
    }
    let bytes = u32::try_from(h.kind.input()?.bytes(h.size)?)?;
    let len = bytes
        .checked_mul(count)
        .and_then(|v| v.checked_add(8))
        .ok_or("MOV 需要 64 位媒体偏移")?;
    let mut ftyp = vec![];
    atom(&mut ftyp, b"ftyp", b"qt  \0\0\x02\0qt  ");
    let start = ftyp.len() as u32 + 16;
    let mut index = moov(h, count, bytes, start, job.bitexact, None)?;
    if job.faststart {
        index = moov(
            h,
            count,
            bytes,
            start + index.len() as u32,
            job.bitexact,
            None,
        )?;
    }
    scc::output(job, None, |out| {
        out.write_all(&ftyp)?;
        if job.faststart {
            out.write_all(&index)?;
        }
        out.write_all(b"\x00\x00\x00\x08wide")?;
        out.write_all(&len.to_be_bytes())?;
        out.write_all(b"mdat")?;
        for _ in 0..count {
            let data = next()?;
            if data.len() != bytes as usize {
                return Err("MOV 图像长度不符".into());
            }
            out.write_all(&data)?;
        }
        if !job.faststart {
            out.write_all(&index)?;
        }
        Ok(())
    })
}

fn be(data: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(
        data.get(at..at + 4).ok_or("MOV 字段缺失")?.try_into()?,
    ))
}
fn child<'a>(mut data: &'a [u8], name: &[u8; 4]) -> Result<&'a [u8]> {
    let mut hit = None;
    while !data.is_empty() {
        let n = be(data, 0)? as usize;
        if n < 8 || n > data.len() {
            return Err("MOV 子块越界".into());
        }
        if &data[4..8] == name && hit.replace(&data[8..n]).is_some() {
            return Err("MOV 含多条轨道或重复数据表".into());
        }
        data = &data[n..];
    }
    hit.ok_or_else(|| "MOV 缺少数据表".into())
}

enum Track {
    AnimationProbe,
    Animation(qtrle::Movie),
    Raw {
        header: Header,
        offset: u64,
        count: u32,
    },
}
pub(super) fn accepts(job: &Job, file: &mut File) -> Result<bool> {
    Ok(read(job, file, true)?.is_some())
}
fn read(job: &Job, file: &mut File, probe_only: bool) -> Result<Option<Track>> {
    file.rewind()?;
    let total = file.metadata()?.len();
    let mut media = None;
    let mut index = None;
    for _ in 0..1024 {
        let pos = file.stream_position()?;
        if pos == total {
            break;
        }
        let mut prefix = [0; 8];
        file.read_exact(&mut prefix)?;
        let mut len = be(&prefix, 0)?;
        let mut header = 8;
        if len == 1 {
            let mut wide = [0; 8];
            file.read_exact(&mut wide)?;
            len = u32::try_from(u64::from_be_bytes(wide))?;
            header = 16;
        }
        if len < header || pos + u64::from(len) > total {
            return Ok(None);
        }
        match &prefix[4..] {
            b"mdat" if media.is_none() => media = Some((pos + u64::from(header), len - header)),
            b"moov" if index.is_none() && len <= (1 << 20) => {
                job.access.allocation((len - header) as usize)?;
                let mut data = vec![0; (len - header) as usize];
                file.read_exact(&mut data)?;
                index = Some(data);
            }
            b"ftyp" | b"wide" | b"free" => {}
            _ => return Ok(None),
        }
        file.seek(SeekFrom::Start(pos + u64::from(len)))?;
    }
    let (Some((offset, bytes)), Some(index)) = (media, index) else {
        return Ok(None);
    };
    if let Some(track) = qtrle::inspect(&index, (offset, bytes), job, probe_only)? {
        return Ok(Some(track));
    }
    let Ok(trak) = child(&index, b"trak") else {
        return Ok(None);
    };
    let mdia = child(trak, b"mdia")?;
    let stbl = child(child(mdia, b"minf")?, b"stbl")?;
    let stsd = child(stbl, b"stsd")?;
    let Some((name, _, _)) = TYPES
        .into_iter()
        .find(|v| stsd.get(12..16) == Some(v.1.as_slice()))
    else {
        return Ok(None);
    };
    if be(stsd, 4)? != 1 || be(stsd, 8)? < 86 || be(stsd, 8)? as usize != stsd.len() - 8 {
        return Err("MOV 样本描述错误".into());
    }
    let dims = be(stsd, 40)?;
    let size = ((dims >> 16) as usize, (dims & 65535) as usize);
    crate::video::check_size((size.0 as u32, size.1 as u32))?;
    let kind = Kind::Plain(name);
    let sz = child(stbl, b"stsz")?;
    let count = be(sz, 8)?;
    let mut sample = be(sz, 4)?;
    if sample == 0 {
        sample = be(sz, 12)?;
        if sz.len() != 12 + count as usize * 4
            || sz[12..]
                .as_chunks::<4>()
                .0
                .iter()
                .any(|v| *v != sample.to_be_bytes())
        {
            return Err("MOV 样本长度不同".into());
        }
    }
    let timing = child(stbl, b"stts")?;
    let mdhd = child(mdia, b"mdhd")?;
    if count == 0
        || sample as usize != kind.input()?.bytes(size)?
        || count.checked_mul(sample) != Some(bytes)
        || be(timing, 4)? != 1
        || be(timing, 8)? != count
        || be(mdhd, 0)? != 0
    {
        return Err("MOV 非等时等长样本".into());
    }
    let fps = (
        i32::try_from(be(mdhd, 12)?)?,
        i32::try_from(be(timing, 12)?)?,
    );
    // 只在所有块偏移都与上一个块末尾一致时才逐帧顺序读取。
    let co = child(stbl, b"stco")?;
    let sc = child(stbl, b"stsc")?;
    let chunks = be(co, 4)? as usize;
    let runs = be(sc, 4)? as usize;
    if chunks == 0
        || runs == 0
        || chunks != (co.len() - 8) / 4
        || runs != (sc.len() - 8) / 12
        || be(sc, 8)? != 1
    {
        return Err("MOV 块计数无效".into());
    }
    let mut run = 0;
    let mut cursor = offset;
    for i in 0..chunks {
        if run + 1 < runs && be(sc, 20 + 12 * run)? as usize == i + 1 {
            run += 1;
        }
        let n = be(sc, 12 + 12 * run)?;
        if n == 0 || be(sc, 16 + 12 * run)? != 1 || u64::from(be(co, 8 + 4 * i)?) != cursor {
            return Err("MOV 样本块不连续".into());
        }
        cursor = cursor
            .checked_add(u64::from(n) * u64::from(sample))
            .filter(|v| *v <= offset + u64::from(bytes))
            .ok_or("MOV 样本块越界")?;
    }
    if run + 1 != runs || cursor != offset + u64::from(bytes) {
        return Err("MOV 索引与数据长度不符".into());
    }
    Ok(Some(Track::Raw {
        header: Header {
            size,
            kind,
            fps,
            extra: Vec::new(),
            flip: false,
            end: cursor,
        },
        offset,
        count,
    }))
}

pub(super) fn decode(job: &Job, md5: Option<Md5Writer>, mut file: File) -> Result<()> {
    let (h, offset, count) = match read(job, &mut file, false)?.ok_or("MOV 不是支持的编码")?
    {
        Track::AnimationProbe => return Err("MOV 解码缺少样本表".into()),
        Track::Animation(movie) => return movie.decode(job, md5, file),
        Track::Raw {
            header,
            offset,
            count,
        } => (header, offset, count),
    };
    let src = h.kind.input()?;
    let dst = job
        .output_pixel_format
        .as_deref()
        .map(Format::parse)
        .transpose()?
        .unwrap_or(src);
    h.check(job, dst.bytes(h.size)?)?;
    let bytes = src.bytes(h.size)?;
    let (first, last) = h.range(job, u64::from(count))?;
    file.seek(SeekFrom::Start(offset + first * bytes as u64))?;
    scc::output(job, md5, |out| {
        h.begin(job, out)?;
        for n in first..last {
            let mut data = vec![0; bytes];
            file.read_exact(&mut data)?;
            h.write_frame(job, out, n - first, &convert(job, h.size, src, dst, data)?)?;
        }
        Ok(())
    })
}

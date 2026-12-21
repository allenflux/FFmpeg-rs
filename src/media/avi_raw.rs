// SPDX-License-Identifier: LGPL-2.1-or-later
//! 单轨无损 AVI / MOV，参考 libavformat/avienc.c 和 riffenc.c。
//! 等长帧可直接计算索引，整个容器只保存当前帧，拒绝需要分段的 OpenDML 输出。
mod cljr;
mod fraps;
mod huffman;
mod huffyuv;
mod lagarith;
mod magicyuv;
mod packing;
mod quicktime;
mod utvideo;
mod utvideo_encode;
use super::{Job, Result, Staging, checksum::Md5Writer, extension, scc};
use crate::convert::pixels::{Format, Image, Size};
use packing::Kind;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

fn le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

pub(super) fn accepts(job: &Job) -> Result<bool> {
    let ext = extension(&job.output);
    let fmt = job.output_fmt.as_deref().unwrap_or(&ext);
    if job.video.as_deref() == Some("utvideo") && matches!(fmt, "framemd5" | "avi") {
        return Ok(job.raw.pgmyuv || job.input_fmt.as_deref() == Some("rawvideo"));
    }
    if fmt == "avi" && job.raw.pgmyuv && job.video.as_deref() == Some("rawvideo") {
        return Ok(true);
    }
    if fmt == "mov" && job.input_fmt.as_deref() == Some("rawvideo") {
        return Ok(matches!(job.video.as_deref(), Some("rawvideo" | "qtrle")));
    }
    if fmt == "avi" && job.input_fmt.as_deref() == Some("rawvideo") {
        return Ok(matches!(
            job.video.as_deref(),
            Some(
                "rawvideo"
                    | "cljr"
                    | "magicyuv"
                    | "yuv4"
                    | "y41p"
                    | "r210"
                    | "v210"
                    | "huffyuv"
                    | "ffvhuff"
            )
        ));
    }
    if matches!(fmt, "rawvideo" | "framecrc")
        && matches!(job.input_fmt.as_deref(), None | Some("avi" | "mov"))
        && matches!(job.video.as_deref(), None | Some("rawvideo"))
        && job.input.is_file()
    {
        let mut b = [0u8; 12];
        let mut f = File::open(&job.input)?;
        if f.read_exact(&mut b).is_err() {
            return Ok(false);
        }
        if (&b[4..] == b"ftypqt  " || matches!(&b[4..8], b"moov" | b"mdat" | b"wide"))
            && job.input_fmt.as_deref() != Some("avi")
        {
            return quicktime::accepts(job, &mut f);
        }
        if b.starts_with(b"RIFF") && &b[8..] == b"AVI " && job.input_fmt.as_deref() != Some("mov") {
            return Ok(Header::read(&mut f, job)?.is_some());
        }
    }
    Ok(false)
}

pub(super) fn execute(job: &mut Job, md5: Option<Md5Writer>) -> Result<()> {
    if job.extra_input.is_some()
        || job.input_max_size.is_some()
        || job.complex.is_some()
        || !matches!(job.video_filter.as_str(), "" | "scale")
        || job.video_bsf.is_some()
        || job.generic_bsf.is_some()
        || job.fps.is_some()
        || job.file_size.is_some()
        || job.hash.is_some()
        || job.format_version.is_some()
        || job.progress.is_some()
        || job.safe.is_some()
        || !matches!(job.hwaccel.as_deref(), None | Some("none"))
        || job.audio_mix.is_some()
        || job.audio_graph.is_some()
        || !job.metadata.is_empty()
    {
        return Err("无压缩 AVI / MOV 不支持这些额外选项".into());
    }
    let flags = job.sws_flags.as_deref().unwrap_or("bicubic");
    if flags
        .trim_start_matches('+')
        .split('+')
        .any(|s| !matches!(s, "bitexact" | "accurate_rnd" | "bicubic" | "neighbor"))
    {
        return Err("无压缩 AVI / MOV 不支持此缩放算法".into());
    }
    let stream = rff_format::Stream::new(0, rff_core::CodecId::RawVideo);
    if job.selected(&[stream], false)? != [0] {
        return Err("只能输出一条视频流".into());
    }
    job.access.count(1)?;
    if job.video.as_deref() == Some("utvideo") {
        return utvideo_encode::encode(job, md5);
    }
    if job.raw.pgmyuv {
        return sequence(job, md5);
    }
    let mut file = File::open(&job.input)?;
    if !file.metadata()?.is_file() {
        return Err("无压缩 AVI / MOV 输入必须可定位".into());
    }
    if job.input_fmt.as_deref() == Some("rawvideo") {
        let pipe =
            md5.is_some() || job.output == Path::new("-") || job.output == Path::new("pipe:1");
        let (width, height) = job.raw.size.ok_or("裸视频需要指定尺寸")?;
        let size = (width as usize, height as usize);
        let src = job.raw.layout.unwrap_or(Format::parse("yuv420p")?);
        let req = job.output_pixel_format.as_deref();
        let kind = match job.video.as_deref() {
            Some("qtrle") => Kind::Plain(
                Format::parse(req.unwrap_or(match src.name() {
                    name @ ("gray" | "argb" | "rgb555be") => name,
                    _ => "rgb24",
                }))?
                .name(),
            ),
            Some("magicyuv") => {
                Kind::Magic(magicyuv::Layout::for_format(req.unwrap_or(src.name()))?)
            }
            Some("huffyuv" | "ffvhuff") => Kind::Huff(huffyuv::Config::choose(job, src)?),
            Some("yuv4") => Kind::Yuv4,
            Some("cljr") => Kind::Cljr,
            Some("y41p") => Kind::Y41p,
            Some("v210") => Kind::V210(req.unwrap_or(src.name()) == "yuv422p10le"),
            Some("r210") => Kind::R210,
            _ => Kind::Plain(req.map(Format::parse).transpose()?.unwrap_or(src).name()),
        };
        let fps = job.raw.fps.unwrap_or((25, 1));
        let mut header = Header {
            size,
            kind,
            fps,
            extra: Vec::new(),
            flip: false,
            end: 0,
        };
        let rows = super::raw::Rows::new(job, size)?;
        let raw = rows.as_ref().map_or(src.bytes(size)?, |r| r.bytes);
        header.check(job, raw)?;
        let total = file.metadata()?.len();
        if rows.is_none() && !total.is_multiple_of(raw as u64) {
            return Err("裸视频尾帧不完整".into());
        }
        let (first, last) = header.range(job, total.div_ceil(raw as u64))?;
        file.seek(SeekFrom::Start(first * raw as u64))?;
        let count = u32::try_from(last - first)?;
        let mut read_frame = || -> Result<Vec<u8>> {
            let data = if let Some(r) = &rows {
                r.read(&mut file)?
            } else {
                let mut buf = vec![0; raw];
                file.read_exact(&mut buf)?;
                buf
            };
            convert(job, size, src, kind.input()?, data)
        };
        if let Kind::Magic(layout) = kind {
            header.extra = layout.extra(size);
            let mut left = count;
            return write_packets(job, md5, &header, || {
                if left == 0 {
                    return Ok(None);
                }
                left -= 1;
                layout.encode(job, size, &read_frame()?).map(Some)
            });
        }
        if let Kind::Huff(cfg) = kind {
            let (codec, extra) = huffyuv::Codec::encoder(cfg)?;
            header.extra = extra;
            let mut left = count;
            return write_packets(job, md5, &header, || {
                if left == 0 {
                    return Ok(None);
                }
                left -= 1;
                codec.encode(size, &read_frame()?).map(Some)
            });
        }
        if job.output_fmt.as_deref().unwrap_or(&extension(&job.output)) == "mov" {
            if pipe {
                return Err("非分片 MOV 输出必须可定位".into());
            }
            return quicktime::encode(job, &header, count, read_frame);
        }
        let bpp = kind.bitmap()?.1;
        let chunk = kind.length(size)? as u32;
        let step = chunk.next_multiple_of(2) + 8;
        let head = header.write(
            job,
            bpp,
            count,
            chunk,
            u64::from(count) * u64::from(step),
            pipe,
        )?;
        scc::output(job, md5, |w| {
            w.write_all(&head)?;
            for frame in 0..count {
                let raw = read_frame()?;
                let data = if kind == Kind::Cljr {
                    cljr::encode(job, size, &raw, frame)?
                } else {
                    kind.pack(size, raw)?
                };
                w.write_all(b"00dc")?;
                w.write_all(&chunk.to_le_bytes())?;
                w.write_all(&data)?;
                if chunk & 1 != 0 {
                    w.write_all(&[0])?;
                }
            }
            if !pipe {
                w.write_all(b"idx1")?;
                w.write_all(&(count * 16).to_le_bytes())?;
                for i in 0..count {
                    w.write_all(b"00dc\x10\0\0\0")?;
                    w.write_all(&(4 + i * step).to_le_bytes())?;
                    w.write_all(&chunk.to_le_bytes())?;
                }
            }
            Ok(())
        })
    } else {
        let mut magic = [0; 8];
        file.read_exact(&mut magic)?;
        if matches!(&magic[4..], b"ftyp" | b"moov" | b"mdat" | b"wide") {
            job.access.format("mov")?;
            return quicktime::decode(job, md5, file);
        }
        job.access.format("avi")?;
        let header = Header::read(&mut file, job)?.ok_or("AVI 不是支持的无压缩编码")?;
        let size = header.size;
        // AVI 的 BI_RGB 15 位像素始终按高位红色解释，与写入时的原始分量顺序无关。
        let src = if header.kind == Kind::Plain("bgr555le") {
            Format::parse("rgb555le")?
        } else {
            header.kind.input()?
        };
        let dst = job
            .output_pixel_format
            .as_deref()
            .map(Format::parse)
            .transpose()?
            .unwrap_or(src);
        header.check(job, dst.bytes(size)?)?;
        let huff = if let Kind::Huff(cfg) = header.kind {
            Some(huffyuv::Codec::decoder(cfg, &header.extra)?)
        } else {
            None
        };
        // 空包消耗时间但不计为输出帧。即使只剩一帧配额，也可能要读到下一张
        // 有效图像才能确定 CFR 补帧时应复制上一张还是当前图像。
        let (first, last) = header.time_range(job, u64::MAX)?;
        let cap = job.max_frames.unwrap_or(u64::MAX);
        scc::output(job, md5, |w| {
            let mut n = 0;
            let cfr = job.vopts.get("fps_mode") == Some("cfr");
            let mut previous: Option<Vec<u8>> = None;
            let mut pts = 0u64;
            let mut duplicates = [0u64; 3];
            header.begin(job, w)?;
            while n < last && pts < cap && file.stream_position()? < header.end {
                let (start, mut len, next, id) = chunk_header(&mut file, header.end, !job.xerror)?;
                if &id == b"00dc" || &id == b"00db" {
                    if next > header.end && !job.xerror {
                        // AVI 的最后一个包可能缺少尾部对齐。Lagarith 可自行判断剩余算术流能否解码。
                        let available = header.end.saturating_sub(start);
                        if available < u64::from(len) {
                            if !matches!(header.kind, Kind::Lag(_)) || available == 0 {
                                break;
                            }
                            len = available as u32;
                        }
                    }
                    if len == 0 || len == 8 && matches!(header.kind, Kind::Fraps(_)) {
                        n += 1;
                        file.seek(SeekFrom::Start(next))?;
                        continue;
                    }
                    if matches!(
                        header.kind,
                        Kind::Ut(_)
                            | Kind::Huff(_)
                            | Kind::Lag(_)
                            | Kind::Fraps(_)
                            | Kind::Magic(_)
                    ) {
                        job.access.allocation(len as usize)?;
                        if len as usize > crate::limits::memory_bytes() / 8 {
                            return Err("AVI 压缩包超出内存预算".into());
                        }
                    } else if len as usize != header.kind.length(size)? {
                        return Err("AVI 帧长与像素格式不符".into());
                    }
                    if n >= first {
                        let mut buf = vec![0; len as usize];
                        file.read_exact(&mut buf)?;
                        let mut data = if let Some(codec) = &huff {
                            codec.decode(size, &buf)?
                        } else {
                            header.kind.unpack(size, buf)?
                        };
                        if header.flip {
                            let line = data.len() / size.1;
                            for y in 0..size.1 / 2 {
                                let (a, b) = data.split_at_mut((size.1 - 1 - y) * line);
                                a[y * line..(y + 1) * line].swap_with_slice(&mut b[..line]);
                            }
                        }
                        let data = convert(job, size, src, dst, data)?;
                        if cfr {
                            // 空 AVI 包只占据时间，CFR 按 FFmpeg 的舍入规则用前后两帧补齐。
                            let gap = (n - first).saturating_sub(pts);
                            // 对齐 fftools/ffmpeg_filter.c 的默认时间戳错误阈值。
                            // 空包仅推进输入时钟，过大的间隔不能展开成数百万张重复帧。
                            if gap >= 3600 * 30 * 30 {
                                n += 1;
                                file.seek(SeekFrom::Start(next))?;
                                continue;
                            }
                            let old = gap.saturating_sub(1);
                            duplicates.rotate_right(1);
                            duplicates[0] = old;
                            for j in 0..(gap + 1).min(cap - pts) {
                                let frame = if j < old {
                                    previous.as_deref().unwrap_or(&data)
                                } else {
                                    &data
                                };
                                header.write_frame(job, w, pts, frame)?;
                                pts += 1;
                            }
                            previous = Some(data);
                        } else {
                            header.write_frame(job, w, n - first, &data)?;
                            pts += 1;
                        }
                    }
                    n += 1;
                } else if &id != b"JUNK" && !(job.no_audio && &id[2..] == b"wb") {
                    return Err("不支持此 AVI 媒体块".into());
                }
                file.seek(SeekFrom::Start(next))?;
            }
            if let Some(data) = previous {
                // 末帧延长量为最近三次复制数的中值。
                duplicates.sort_unstable();
                for _ in 0..duplicates[1]
                    .min((last - first).saturating_sub(pts))
                    .min(cap - pts)
                {
                    header.write_frame(job, w, pts, &data)?;
                    pts += 1;
                }
            }
            Ok(())
        })
    }
}

fn convert(job: &Job, size: Size, src: Format, dst: Format, data: Vec<u8>) -> Result<Vec<u8>> {
    if src.name() == dst.name() {
        return Ok(data);
    }
    if job.no_auto_convert && job.video_filter != "scale" {
        return Err("无压缩 AVI / MOV 需要像素转换".into());
    }
    let accurate = job
        .sws_flags
        .as_deref()
        .is_some_and(|s| s.contains("accurate_rnd"));
    let (w, h) = size;
    if src.name() == "monow" && dst.name() == "yuv420p" {
        // AVI 调色板黑白转换到有限范围亮度，不使用裸单色像素的全范围数值。
        let mut yuv = vec![128; dst.bytes(size)?];
        for (i, pixel) in yuv[..w * h].iter_mut().enumerate() {
            let bit = (data[i / w * w.div_ceil(8) + (i % w) / 8] >> (7 - i % w % 8)) & 1;
            *pixel = if bit == 0 { 235 } else { 16 };
        }
        return Ok(yuv);
    }
    if job
        .sws_flags
        .as_deref()
        .is_some_and(|s| s.contains("neighbor"))
    {
        let n = w * h;
        let cw = w.div_ceil(2);
        let c = cw * h.div_ceil(2);
        let pack = src.name() == "yuv420p";
        let other = if pack { dst.name() } else { src.name() };
        // 最近邻上下采样不能走默认的纵向双三次滤波；先做等高的 4:2:2 颜色矩阵。
        if w.is_multiple_of(2)
            && h.is_multiple_of(2)
            && (matches!(other, "rgb24" | "bgr24" | "rgba" | "bgra" | "argb" | "bgr0")
                || !pack && matches!(other, "gbrp" | "gbrap"))
            && (pack || dst.name() == "yuv420p")
        {
            let mid = Format::parse("yuv422p")?;
            if pack {
                let yuv = convert(job, size, src, mid, data)?;
                return Image::read(mid, size, &yuv)?
                    .scale(dst, size, true, accurate)?
                    .pack();
            }
            let yuv = Image::read(src, size, &data)?
                .scale(mid, size, true, accurate)?
                .pack()?;
            return convert(job, size, mid, dst, yuv);
        }
        if matches!(other, "yuv444p" | "gbrp" | "gbrap")
            && (pack || dst.name() == "yuv420p")
            && w.is_multiple_of(2)
            && h.is_multiple_of(2)
        {
            let yuv = Format::parse("yuv444p")?;
            let data = if !pack && other != "yuv444p" {
                Image::read(src, size, &data)?
                    .scale(yuv, size, true, accurate)?
                    .pack()?
            } else {
                data
            };
            let mut buf = vec![0; if pack { 3 * n } else { n + 2 * c }];
            buf[..n].copy_from_slice(&data[..n]);
            for i in 0..n {
                let uv = n + i / w / 2 * cw + (i % w) / 2;
                for (a, b) in [(uv, n + i), (uv + c, 2 * n + i)] {
                    if pack {
                        buf[b] = data[a];
                    } else {
                        buf[a] = data[b];
                    }
                }
            }
            if pack && other != "yuv444p" {
                return Image::read(yuv, size, &buf)?
                    .scale(dst, size, true, accurate)?
                    .pack();
            }
            return Ok(buf);
        }
        if other == "yuv422p" && (pack || dst.name() == "yuv420p") && h.is_multiple_of(2) {
            let mut buf = vec![0; dst.bytes(size)?];
            buf[..n].copy_from_slice(&data[..n]);
            for y in 0..h * 2 {
                let a = n + y / 2 * cw;
                let b = n + y * cw;
                if pack {
                    buf[b..b + cw].copy_from_slice(&data[a..a + cw]);
                } else {
                    buf[a..a + cw].copy_from_slice(&data[b..b + cw]);
                }
            }
            return Ok(buf);
        }
        if other == "v30xle" && (pack || dst.name() == "yuv420p") {
            // v410 每像素小端存储 10 位 U、Y、V，最低两位固定置 1。
            let mut buf = vec![0; dst.bytes(size)?];
            for i in 0..n {
                let uv = n + i / w / 2 * cw + (i % w) / 2;
                if pack {
                    let word = 3
                        | ((data[uv] as u32) << 4)
                        | ((data[i] as u32) << 14)
                        | ((data[uv + c] as u32) << 24);
                    buf[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
                } else {
                    let word = le(&data[i * 4..]);
                    buf[uv] = (word >> 4) as u8;
                    buf[i] = (word >> 14) as u8;
                    buf[uv + c] = (word >> 24) as u8;
                }
            }
            return Ok(buf);
        }
        if matches!(other, "uyva" | "vyu444") && (pack || dst.name() == "yuv420p") {
            let step = if other == "uyva" { 4 } else { 3 };
            let u = if step == 4 { 0 } else { 2 };
            let mut buf = vec![255; dst.bytes(size)?];
            for i in 0..n {
                let uv = n + i / w / 2 * cw + (i % w) / 2;
                for (a, b) in [
                    (i, i * step + 1),
                    (uv, i * step + u),
                    (uv + c, i * step + 2 - u),
                ] {
                    if pack {
                        buf[b] = data[a]
                    } else {
                        buf[a] = data[b]
                    }
                }
            }
            return Ok(buf);
        }
    }
    let mut buf = Image::read(src, size, &data)?
        .scale(dst, size, true, accurate)?
        .pack()?;
    if dst.name() == "monow" && accurate && !w.is_multiple_of(8) {
        // 上游有序抖动的多抽头路径在最后不足一字节时直接写入移位寄存器。
        let bits = w.next_multiple_of(2) % 8;
        if bits != 0 {
            for row in buf.chunks_exact_mut(w.div_ceil(8)) {
                let n = row.len() - 1;
                let prev = if n > 0 { row[n - 1] } else { 255 };
                row[n] = (prev << bits) | (row[n] >> (8 - bits));
            }
        }
    }
    Ok(buf)
}

struct Header {
    size: Size,
    kind: Kind,
    extra: Vec<u8>,
    fps: (i32, i32),
    flip: bool,
    end: u64,
}
impl Header {
    fn check(&self, job: &Job, extra: usize) -> Result<()> {
        let (w, h) = self.size;
        crate::video::check_size((w as u32, h as u32))?;
        job.access.dimensions(w as u32, h as u32)?;
        if let Kind::Huff(cfg) = self.kind {
            cfg.validate(self.size)?;
        }
        job.access.allocation(
            extra
                .max(self.kind.length(self.size)?)
                .max(self.kind.input()?.bytes(self.size)?),
        )?;
        Ok(())
    }
    fn range(&self, job: &Job, total: u64) -> Result<(u64, u64)> {
        let (first, end) = self.time_range(job, total)?;
        Ok((
            first,
            end.min(first.saturating_add(job.max_frames.unwrap_or(u64::MAX))),
        ))
    }

    fn time_range(&self, job: &Job, total: u64) -> Result<(u64, u64)> {
        let (num, den) = self.fps;
        if num <= 0 || den <= 0 {
            return Err("AVI 帧率无效".into());
        }
        let ticks = |s: f64| (s * f64::from(num) / f64::from(den)).ceil() as u64;
        let first = ticks(job.start).min(total);
        let last = job.end.map(ticks).unwrap_or(total).min(total);
        Ok((first, last.max(first)))
    }
    fn write(
        &self,
        job: &Job,
        depth: u32,
        count: u32,
        bytes: u32,
        media_bytes: u64,
        pipe: bool,
    ) -> Result<Vec<u8>> {
        let (w, h) = (self.size.0 as u32, self.size.1 as u32);
        let (num, den) = (self.fps.0 as u64, self.fps.1 as u64);
        let tag = self.kind.bitmap()?.0;
        let bits = u64::from(w * h) * u64::from(depth);
        let rate = match self.kind {
            Kind::Cljr | Kind::Yuv4 | Kind::Ut(_) | Kind::Huff(_) | Kind::Magic(_) => 200000,
            Kind::V210(_) => (bits * num / den).saturating_mul(16) / 15,
            Kind::R210 => u64::from(bytes) * 8 * num / den,
            _ => bits * num / den,
        }
        .min(i32::MAX as u64) as u32;
        let mut head = Vec::new();
        let mut avih = Vec::new();
        words(
            &mut avih,
            &[
                (1000000 * den / num).try_into()?,
                rate / 8,
                0,
                if pipe { 0x900 } else { 0x910 },
                if pipe { 0 } else { count },
                0,
                1,
                1 << 20,
                w,
                h,
                0,
                0,
                0,
                0,
            ],
        );
        let mut strh = b"vids".to_vec();
        strh.extend(tag);
        words(
            &mut strh,
            &[
                0,
                0,
                0,
                den as u32,
                num as u32,
                0,
                if pipe { 1 << 30 } else { count },
                if pipe { 1 << 20 } else { bytes },
                u32::MAX,
                0,
                0,
                w | (h << 16),
            ],
        );
        let mut strf = Vec::new();
        let height = if tag == [0; 4] { h.wrapping_neg() } else { h };
        words(
            &mut strf,
            &[
                if matches!(self.kind, Kind::Ut(_)) {
                    56
                } else {
                    40 + self.extra.len() as u32
                },
                w,
                height,
                1 | (depth << 16),
                u32::from_le_bytes(tag),
                bits.div_ceil(8) as u32,
                0,
                0,
                if depth == 1 { 2 } else { 0 },
                0,
            ],
        );
        strf.extend(&self.extra);
        if let Kind::Ut(codec) = self.kind {
            strf.extend(codec.extra());
        }
        if depth == 1 {
            words(&mut strf, &[0xffffff, 0]);
        }
        let mut list = b"strl".to_vec();
        chunk(&mut list, b"strh", &strh);
        chunk(&mut list, b"strf", &strf);
        if !pipe {
            // 为 OpenDML 主索引留出 256 项，单 RIFF 输出保留 JUNK 标识。
            let mut reserve = b"\x04\0\0\0\0\0\0\x0000dc".to_vec();
            reserve.resize(24 + 256 * 16, 0);
            chunk(&mut list, b"JUNK", &reserve);
        }
        let mut hdrl = b"hdrl".to_vec();
        chunk(&mut hdrl, b"avih", &avih);
        chunk(&mut hdrl, b"LIST", &list);
        if !pipe {
            let mut odml = b"odmldmlh\xf8\0\0\0".to_vec();
            odml.resize(260, 0);
            chunk(&mut hdrl, b"JUNK", &odml);
        }
        head.extend(b"RIFF\xff\xff\xff\xffAVI ");
        chunk(&mut head, b"LIST", &hdrl);
        if !job.bitexact {
            chunk(&mut head, b"LIST", b"INFOISFT\x0e\0\0\0Lavf63.21.102\0");
        }
        chunk(&mut head, b"JUNK", &[0; 1016]);
        let size = head.len() as u64 + 12 + u64::from(count) * 16 + media_bytes + 8;
        if !pipe && size > 1 << 30 {
            return Err("AVI 太大，需要 OpenDML 分段".into());
        }
        let movi = if pipe {
            u32::MAX
        } else {
            head[4..8].copy_from_slice(&(size as u32 - 8).to_le_bytes());
            4 + media_bytes as u32
        };
        head.extend(b"LIST");
        words(&mut head, &[movi]);
        head.extend(b"movi");
        Ok(head)
    }

    fn begin(&self, job: &Job, out: &mut dyn std::io::Write) -> Result<()> {
        if job.output_fmt.as_deref() == Some("framecrc") {
            let (num, den) = self.fps;
            let (mut a, mut b) = (num, den);
            while b != 0 {
                (a, b) = (b, a % b);
            }
            let (w, h) = self.size;
            writeln!(
                out,
                "#tb 0: {}/{}\n#media_type 0: video\n#codec_id 0: rawvideo\n#dimensions 0: {w}x{h}\n#sar 0: 0/1",
                den / a,
                num / a
            )?;
        }
        Ok(())
    }
    fn write_frame(
        &self,
        job: &Job,
        out: &mut dyn std::io::Write,
        pts: u64,
        data: &[u8],
    ) -> Result<()> {
        if job.output_fmt.as_deref() == Some("framecrc") {
            writeln!(
                out,
                "0, {pts:10}, {pts:10}, {:8}, {:8}, 0x{:08x}",
                1,
                data.len(),
                crate::hashes::adler(0, data)
            )?;
        } else {
            out.write_all(data)?;
        }
        Ok(())
    }
    fn read(f: &mut File, job: &Job) -> Result<Option<Self>> {
        f.rewind()?;
        let end = f.metadata()?.len();
        let mut riff = [0; 12];
        f.read_exact(&mut riff)?;
        if &riff[..4] != b"RIFF" || &riff[8..] != b"AVI " {
            return Ok(None);
        }
        let mut fps = None;
        let mut dims = None;
        let mut extra = Vec::new();
        let mut stack = vec![end];
        // 只遍历头部，限制畸形文件制造的空块数量和嵌套深度。
        for _ in 0..4096 {
            let Some(&limit) = stack.last() else {
                return Ok(None);
            };
            let pos = f.stream_position()?;
            if pos == limit {
                stack.pop();
                continue;
            }
            let (start, len, next, id) = chunk_header(f, limit, !job.xerror)?;
            match &id {
                b"LIST" if len >= 4 => {
                    let mut name = [0; 4];
                    f.read_exact(&mut name)?;
                    if &name == b"movi" {
                        let (Some(fps), Some((size, mut kind, flip))) = (fps, dims) else {
                            return Ok(None);
                        };
                        if let Kind::Lag(default) | Kind::Fraps(default) = kind {
                            let pos = f.stream_position()?;
                            let end = (start + u64::from(len)).min(limit);
                            for _ in 0..256 {
                                if f.stream_position()? >= end {
                                    break;
                                }
                                let (_, len, next, id) = chunk_header(f, end, !job.xerror)?;
                                if matches!(&id, b"00dc" | b"00db") && len > 0 {
                                    let mut t = [0];
                                    f.read_exact(&mut t)?;
                                    kind = if matches!(kind, Kind::Fraps(_)) {
                                        Kind::Fraps(fraps::format(t[0])?)
                                    } else {
                                        Kind::Lag(lagarith::format(t[0], default)?)
                                    };
                                    break;
                                }
                                f.seek(SeekFrom::Start(next))?;
                            }
                            f.seek(SeekFrom::Start(pos))?;
                        }
                        return Ok(Some(Self {
                            fps,
                            size,
                            kind,
                            flip,
                            extra,
                            end: (start + u64::from(len)).min(limit),
                        }));
                    }
                    if matches!(&name, b"hdrl" | b"strl") && stack.len() < 3 {
                        // 宽松读取允许尾部截断，但子块的可读上界不能超过文件或父块。
                        stack.push(next.min(limit));
                        continue;
                    }
                }
                b"strh" if len >= 56 => {
                    let mut b = [0; 56];
                    f.read_exact(&mut b)?;
                    if &b[..4] == b"auds" && job.no_audio && dims.is_some() {
                        f.seek(SeekFrom::Start(next))?;
                        continue;
                    }
                    if &b[..4] != b"vids" || fps.is_some() {
                        return Ok(None);
                    }
                    fps = Some((le(&b[24..]) as i32, le(&b[20..]) as i32));
                }
                b"strf" if len >= 40 && fps.is_some() && dims.is_none() => {
                    let mut b = [0; 40];
                    f.read_exact(&mut b)?;
                    let signed = le(&b[8..]) as i32;
                    if len > 40 + 131076 {
                        return Ok(None);
                    }
                    let tag = &b[16..20];
                    extra.resize((len - 40) as usize, 0);
                    f.read_exact(&mut extra)?;
                    let kind = if tag == b"FPS1" {
                        Kind::Fraps("bgr24")
                    } else if tag == b"LAGS" {
                        Kind::Lag(if b[14] == 32 { "gbrap" } else { "gbrp" })
                    } else if let Some(layout) = magicyuv::Layout::parse(tag, &extra) {
                        Kind::Magic(layout)
                    } else if matches!(tag, b"HFYU" | b"FFVH") {
                        Kind::Huff(huffyuv::Config::parse(tag, &extra)?)
                    } else if let Some(ut) = utvideo::Decoder::parse(tag, &extra)? {
                        Kind::Ut(ut)
                    } else if let Some(kind) =
                        Kind::identify(tag, u16::from_le_bytes([b[14], b[15]]))
                    {
                        kind
                    } else {
                        return Ok(None);
                    };
                    let size = (le(&b[4..]) as usize, signed.unsigned_abs() as usize);
                    dims = Some((size, kind, signed > 0 && le(&b[16..]) == 0));
                }
                _ => {}
            }
            f.seek(SeekFrom::Start(next))?;
        }
        Err("AVI 头部块过多".into())
    }
}

fn words(buf: &mut Vec<u8>, a: &[u32]) {
    for x in a {
        buf.extend(x.to_le_bytes())
    }
}
fn chunk(buf: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    buf.extend(tag);
    words(buf, &[data.len() as u32]);
    buf.extend(data);
    if !data.len().is_multiple_of(2) {
        buf.push(0)
    }
}
fn chunk_header(f: &mut File, limit: u64, partial: bool) -> Result<(u64, u32, u64, [u8; 4])> {
    let mut header = [0; 8];
    f.read_exact(&mut header)?;
    let start = f.stream_position()?;
    let mut len = le(&header[4..]);
    if len == u32::MAX && &header[..4] == b"LIST" {
        len = limit.checked_sub(start).ok_or("AVI 长度越界")?.try_into()?;
    }
    let next = start
        .checked_add(u64::from(len) + (len % 2) as u64)
        .filter(|&v| v <= limit || (partial && matches!(&header[..4], b"LIST" | b"00dc" | b"00db")))
        .ok_or("AVI 数据块越过容器末尾")?;
    Ok((
        start,
        len,
        next,
        [header[0], header[1], header[2], header[3]],
    ))
}

// 无法从文件长度预知帧数或包长的输入，写完后回填 AVI 流长度、最大包长及索引。
fn sequence(job: &mut Job, md5: Option<Md5Writer>) -> Result<()> {
    let (mut demux, _) = super::pixels::open(job, "avi")?;
    let input = demux
        .read_header()?
        .into_iter()
        .next()
        .ok_or("图片序列没有视频流")?;
    let size = (input.width as usize, input.height as usize);
    let kind = Kind::Plain(
        Format::parse(job.output_pixel_format.as_deref().ok_or("未指定像素格式")?)?.name(),
    );
    let header = Header {
        size,
        kind,
        fps: (input.time_base.den, input.time_base.num),
        extra: Vec::new(),
        flip: false,
        end: 0,
    };
    header.check(job, 0)?;
    let (first, last) = header.range(job, u64::MAX)?;
    let mut n = 0;
    write_packets(job, md5, &header, || {
        while n < last {
            let frame = match demux.read_packet() {
                Ok(p) => p,
                Err(rff_core::Error::Eof) => break,
                Err(e) => return Err(e.into()),
            };
            n += 1;
            if n > first {
                return kind.pack(size, frame.data.to_vec()).map(Some);
            }
        }
        Ok(None)
    })
}

fn write_packets(
    job: &Job,
    md5: Option<Md5Writer>,
    header: &Header,
    mut next: impl FnMut() -> Result<Option<Vec<u8>>>,
) -> Result<()> {
    let pipe = md5.is_some() || job.output == Path::new("-") || job.output == Path::new("pipe:1");
    let start = header.write(job, header.kind.bitmap()?.1, 0, 0, 0, pipe)?;
    let write = |out: &mut dyn Write, p: &[u8]| -> Result<()> {
        out.write_all(b"00dc")?;
        out.write_all(&u32::try_from(p.len())?.to_le_bytes())?;
        out.write_all(p)?;
        if !p.len().is_multiple_of(2) {
            out.write_all(&[0])?;
        }
        Ok(())
    };
    if pipe {
        return scc::output(job, md5, |out| {
            out.write_all(&start)?;
            while let Some(data) = next()? {
                write(out, &data)?;
            }
            Ok(())
        });
    }
    let (staging, mut file) = Staging::open(job)?;
    file.write_all(&start)?;
    let mut offsets = vec![];
    let mut total = 0u64;
    let mut largest = 0;
    while let Some(data) = next()? {
        if offsets.len() >= crate::limits::memory_bytes() / 32 {
            return Err("AVI 索引超出预算".into());
        }
        let len = u32::try_from(data.len())?;
        offsets.push((total as u32 + 4, len));
        total += u64::from(len.next_multiple_of(2)) + 8;
        if total > 1 << 30 {
            return Err("AVI 需要分段".into());
        }
        largest = largest.max(len);
        write(&mut file, &data)?;
    }
    let count = u32::try_from(offsets.len())?;
    file.write_all(b"idx1")?;
    file.write_all(&(16 * count).to_le_bytes())?;
    for (off, n) in offsets {
        file.write_all(b"00dc\x10\0\0\0")?;
        file.write_all(&off.to_le_bytes())?;
        file.write_all(&n.to_le_bytes())?;
    }
    file.rewind()?;
    file.write_all(&header.write(job, header.kind.bitmap()?.1, count, largest, total, false)?)?;
    staging.publish(job, file)
}

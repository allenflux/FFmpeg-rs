// SPDX-License-Identifier: LGPL-2.1-or-later
//! SGI、Targa、Sun Raster 与 PCX 的逐行游程编码。参考 FFmpeg rle.c 等文件。
use super::*;
use std::io::{BufWriter, SeekFrom};

// SGI 与 Targa 都要把重复像素从原样复制块末端退回到下一个游程。
// 单字节通道中只有两个相同值时，插入新块的开销通常更高。
fn blocks(mut line: &[u8], step: usize, sgi: bool, out: &mut Vec<u8>) {
    while !line.is_empty() {
        let limit = (line.len() / step).min(127);
        let equal = |i: usize| line[(i - 1) * step..i * step] == line[i * step..(i + 1) * step];
        let repeat = limit > 1 && equal(1);
        let mut n = 1;
        while n < limit {
            if equal(n) != repeat {
                if repeat {
                    break;
                }
                if step != 1 || n + 1 == limit || equal(n + 1) {
                    n -= 1;
                    break;
                }
            }
            n += 1;
        }
        let tag = if sgi { n as u8 } else { (n - 1) as u8 };
        out.push(tag | if sgi != repeat { 128 } else { 0 });
        out.extend_from_slice(&line[..if repeat { step } else { step * n }]);
        line = &line[n * step..];
    }
}

pub(super) fn tga(out: &mut File, (w, h): (usize, usize), name: &str, data: &[u8]) -> Result<()> {
    let step = match name {
        "bgr24" => 3,
        "bgra" => 4,
        "gray" => 1,
        _ => return Err("Targa 像素格式不支持".into()),
    };
    let mut header = [0u8; 18];
    header[2] = if step == 1 { 3 } else { 2 };
    header[12..14].copy_from_slice(&u16::try_from(w)?.to_le_bytes());
    header[14..16].copy_from_slice(&u16::try_from(h)?.to_le_bytes());
    header[16] = step as u8 * 8;
    header[17] = if step == 4 { 40 } else { 32 };
    // 先统计压缩长度，再写头部，避免整张图双份驻留。
    let mut line = Vec::new();
    let mut total = 0;
    for row in data.chunks_exact(w * step) {
        line.clear();
        blocks(row, step, false, &mut line);
        total += line.len();
        if total > data.len() {
            break;
        }
    }
    if total <= data.len() {
        header[2] |= 8;
        out.write_all(&header)?;
        for row in data.chunks_exact(w * step) {
            line.clear();
            blocks(row, step, false, &mut line);
            out.write_all(&line)?;
        }
    } else {
        out.write_all(&header)?;
        out.write_all(data)?;
    }
    out.write_all(b"\0\0\0\0\0\0\0\0TRUEVISION-XFILE.\0")?;
    Ok(())
}

pub(super) fn sgi(out: &mut File, (w, h): (usize, usize), name: &str, data: &[u8]) -> Result<()> {
    let channels = match name {
        "rgb24" => 3,
        "rgba" => 4,
        "gray" => 1,
        _ => return Err("SGI 像素格式不支持".into()),
    };
    let mut header = [0u8; 512];
    header[..4].copy_from_slice(&[1, 218, 1, 1]);
    header[5] = if channels == 1 { 2 } else { 3 };
    header[6..8].copy_from_slice(&u16::try_from(w)?.to_be_bytes());
    header[8..10].copy_from_slice(&u16::try_from(h)?.to_be_bytes());
    header[11] = channels as u8;
    header[19] = 255;
    out.write_all(&header)?;
    let n = h * channels;
    let mut table = vec![0u8; n * 8];
    let mut offset = 512 + table.len();
    out.seek(SeekFrom::Start(offset as u64))?;
    let mut line = vec![0; w];
    let mut encoded = Vec::new();
    for c in 0..channels {
        for (y, row) in data.chunks_exact(w * channels).rev().enumerate() {
            for (x, v) in line.iter_mut().enumerate() {
                *v = row[x * channels + c];
            }
            encoded.clear();
            blocks(&line, 1, true, &mut encoded);
            let i = (c * h + y) * 4;
            table[i..i + 4].copy_from_slice(&u32::try_from(offset)?.to_be_bytes());
            table[4 * n + i..4 * n + i + 4]
                .copy_from_slice(&u32::try_from(encoded.len())?.to_be_bytes());
            out.write_all(&encoded)?;
            offset += encoded.len();
        }
    }
    out.seek(SeekFrom::Start(512))?;
    out.write_all(&table)?;
    out.seek(SeekFrom::End(0))?;
    Ok(())
}

fn sun_run(out: &mut impl Write, pixel: u8, run: usize) -> io::Result<()> {
    if pixel == 128 || run > 2 {
        out.write_all(&[128, (run - 1) as u8])?;
        if run > 1 {
            out.write_all(&[pixel])?;
        }
    } else {
        out.write_all(&[pixel; 2][..run])?;
    }
    Ok(())
}

pub(super) fn sun(file: &mut File, (w, h): (usize, usize), name: &str, data: &[u8]) -> Result<()> {
    if name != "bgr24" {
        return Err("Sun Raster 需要 BGR24".into());
    }
    let mut out = BufWriter::new(file);
    for word in [
        0x59a66a95,
        u32::try_from(w)?,
        u32::try_from(h)?,
        24,
        0,
        2,
        0,
        0,
    ] {
        out.write_all(&word.to_be_bytes())?;
    }
    let mut pixel = 0;
    let mut run = 0;
    // Sun Raster 的游程可以跨行，包括偶数行跨度的填充字节。
    for row in data.chunks_exact(w * 3) {
        for &p in row.iter().chain([0u8; 1][..w % 2].iter()) {
            if run > 0 && (p != pixel || run == 256) {
                sun_run(&mut out, pixel, run)?;
                run = 0;
            }
            pixel = p;
            run += 1;
        }
    }
    if run > 0 {
        sun_run(&mut out, pixel, run)?;
    }
    let len = out.stream_position()? - 32;
    out.seek(SeekFrom::Start(16))?;
    out.write_all(&u32::try_from(len)?.to_be_bytes())?;
    out.seek(SeekFrom::End(0))?;
    Ok(())
}

pub(super) fn pcx(
    file: &mut File,
    (w, h): (usize, usize),
    name: &str,
    data: &[u8],
    aspect: Option<(u32, u32)>,
) -> Result<()> {
    if name != "rgb24" {
        return Err("PCX 需要 RGB24".into());
    }
    let mut header = [0u8; 128];
    header[..4].copy_from_slice(&[10, 5, 1, 8]);
    header[8..10].copy_from_slice(&u16::try_from(w - 1)?.to_le_bytes());
    header[10..12].copy_from_slice(&u16::try_from(h - 1)?.to_le_bytes());
    let (a, b) = aspect.unwrap_or((0, 1));
    header[12..14].copy_from_slice(&u16::try_from(a)?.to_le_bytes());
    header[14..16].copy_from_slice(&u16::try_from(b)?.to_le_bytes());
    header[65] = 3;
    let stride = w.next_multiple_of(2);
    header[66..68].copy_from_slice(&u16::try_from(stride)?.to_le_bytes());
    let mut out = BufWriter::new(file);
    out.write_all(&header)?;
    let mut line = vec![0; stride];
    for row in data.chunks_exact(w * 3) {
        for c in 0..3 {
            for x in 0..w {
                line[x] = row[x * 3 + c];
            }
            let mut start = 0;
            while start < stride {
                let pixel = line[start];
                let mut n = 1;
                while n < 63 && start + n < stride && line[start + n] == pixel {
                    n += 1;
                }
                if n > 1 || pixel >= 192 {
                    out.write_all(&[192 | n as u8])?;
                }
                out.write_all(&[pixel])?;
                start += n;
            }
        }
    }
    out.flush()?;
    Ok(())
}

pub(super) fn read_pcx(
    job: &mut Job,
    fmt: &str,
    input: &mut BufReader<File>,
) -> Result<(Box<dyn Demuxer>, bool)> {
    let mut header = [0u8; 128];
    input.read_exact(&mut header)?;
    if header[0] != 10 || header[2..4] != [1, 8] || header[65] != 3 {
        return Err("不支持的 PCX 类型".into());
    }
    let word = |i: usize| u16::from_le_bytes([header[i], header[i + 1]]) as u32;
    let w = (word(8) + 1)
        .checked_sub(word(4))
        .ok_or("PCX 水平边界无效")?;
    let h = (word(10) + 1)
        .checked_sub(word(6))
        .ok_or("PCX 垂直边界无效")?;
    let (size, bytes) = dimensions(job, w, h, "rgb24")?;
    let stride = word(66) as usize;
    if stride < size.0 || stride > size.0 + 1 {
        return Err("PCX 行跨度无效".into());
    }
    let mut data = vec![0; bytes];
    let mut line = vec![0; stride * 3];
    for row in data.chunks_exact_mut(size.0 * 3) {
        let mut rest = &mut line[..];
        while !rest.is_empty() {
            let mut pixel = [0u8];
            input.read_exact(&mut pixel)?;
            let n = if pixel[0] >= 192 {
                let n = usize::from(pixel[0] & 63);
                input.read_exact(&mut pixel)?;
                n
            } else {
                1
            };
            if n == 0 || n > rest.len() {
                return Err("PCX 游程越界".into());
            }
            let (block, tail) = rest.split_at_mut(n);
            block.fill(pixel[0]);
            rest = tail;
        }
        for (i, p) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            p.copy_from_slice(&[line[i], line[stride + i], line[2 * stride + i]]);
        }
    }
    let aspect = (word(12) > 0 && word(14) > 0).then(|| (word(12), word(14)));
    still::output(job, fmt, size, "rgb24", data, aspect)
}

// SPDX-License-Identifier: LGPL-2.1-or-later
//! QOI 逐像素编解码。游程跨行延续，一帧结束后重置索引。
use super::*;
use std::io::BufWriter;

fn slot([r, g, b, a]: [u8; 4]) -> usize {
    (r as usize * 3 + g as usize * 5 + b as usize * 7 + a as usize * 11) & 63
}

pub(super) fn write(
    file: &mut File,
    (w, h): (usize, usize),
    name: &str,
    data: &[u8],
) -> Result<()> {
    let channels = match name {
        "rgb24" => 3,
        "rgba" => 4,
        _ => return Err("QOI 只支持 RGB24 和 RGBA".into()),
    };
    let mut out = BufWriter::new(file);
    out.write_all(b"qoif")?;
    out.write_all(&u32::try_from(w)?.to_be_bytes())?;
    out.write_all(&u32::try_from(h)?.to_be_bytes())?;
    out.write_all(&[channels as u8, 0])?;
    let mut table = [[0u8; 4]; 64];
    let mut prev = [0, 0, 0, 255];
    let mut run = 0;
    for src in data.chunks_exact(channels) {
        let mut pixel = [0, 0, 0, 255];
        pixel[..channels].copy_from_slice(src);
        if pixel == prev {
            run += 1;
            if run == 62 {
                out.write_all(&[0xfd])?;
                run = 0;
            }
            continue;
        }
        if run > 0 {
            out.write_all(&[0xc0 + (run - 1)])?;
            run = 0;
        }
        let key = slot(pixel);
        if table[key] == pixel {
            out.write_all(&[key as u8])?;
        } else {
            table[key] = pixel;
            if pixel[3] != prev[3] {
                out.write_all(&[0xff])?;
                out.write_all(&pixel)?;
            } else {
                let diff = |i: usize| pixel[i].wrapping_sub(prev[i]);
                let (r, g, b) = (diff(0), diff(1), diff(2));
                let small = [r, g, b].map(|n| n.wrapping_add(2));
                let dr = r.wrapping_sub(g).wrapping_add(8);
                let db = b.wrapping_sub(g).wrapping_add(8);
                if small.iter().all(|&n| n < 4) {
                    out.write_all(&[0x40 | (small[0] << 4) | (small[1] << 2) | small[2]])?;
                } else if g.wrapping_add(32) < 64 && dr < 16 && db < 16 {
                    out.write_all(&[0x80 | g.wrapping_add(32), (dr << 4) | db])?;
                } else {
                    out.write_all(&[0xfe])?;
                    out.write_all(&pixel[..3])?;
                }
            }
        }
        prev = pixel;
    }
    if run > 0 {
        out.write_all(&[0xc0 + (run - 1)])?;
    }
    out.write_all(&1u64.to_be_bytes())?;
    out.flush()?;
    Ok(())
}

fn byte(input: &mut BufReader<File>) -> io::Result<u8> {
    let mut value = [0];
    input.read_exact(&mut value)?;
    Ok(value[0])
}

pub(super) fn read(
    job: &mut Job,
    fmt: &str,
    input: &mut BufReader<File>,
) -> Result<(Box<dyn Demuxer>, bool)> {
    let mut header = [0u8; 14];
    input.read_exact(&mut header)?;
    if &header[..4] != b"qoif" || !matches!(header[12], 3 | 4) || header[13] > 1 {
        return Err("无效的 QOI 文件头".into());
    }
    let w = u32::from_be_bytes(header[4..8].try_into()?);
    let h = u32::from_be_bytes(header[8..12].try_into()?);
    let channels = header[12] as usize;
    let name = if channels == 4 { "rgba" } else { "rgb24" };
    let (size, bytes) = dimensions(job, w, h, name)?;
    let mut data = Vec::new();
    data.try_reserve_exact(bytes)?;
    let mut table = [[0u8; 4]; 64];
    let mut p = [0u8, 0, 0, 255];
    while data.len() < bytes {
        let code = byte(input)?;
        let mut run = 1;
        match code {
            0xfe => input.read_exact(&mut p[..3])?,
            0xff => input.read_exact(&mut p)?,
            0..=63 => p = table[code as usize],
            64..=127 => {
                for (i, c) in p[..3].iter_mut().enumerate() {
                    *c = c.wrapping_add((code >> (4 - 2 * i)) & 3).wrapping_sub(2);
                }
            }
            128..=191 => {
                let g = (code & 63).wrapping_sub(32);
                let rb = byte(input)?;
                p[0] = p[0].wrapping_add(g).wrapping_add(rb >> 4).wrapping_sub(8);
                p[1] = p[1].wrapping_add(g);
                p[2] = p[2].wrapping_add(g).wrapping_add(rb & 15).wrapping_sub(8);
            }
            _ => run = (code & 63) as usize + 1,
        }
        if run > (bytes - data.len()) / channels {
            return Err("QOI 游程越过帧尾".into());
        }
        table[slot(p)] = p;
        for _ in 0..run {
            data.extend_from_slice(&p[..channels]);
        }
    }
    let mut end = [0; 8];
    input.read_exact(&mut end)?;
    if u64::from_be_bytes(end) != 1 {
        return Err("QOI 结束标记缺失".into());
    }
    still::output(job, fmt, size, name, data, None)
}

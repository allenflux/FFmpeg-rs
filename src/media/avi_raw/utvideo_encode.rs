// SPDX-License-Identifier: LGPL-2.1-or-later
//! Ut Video 八位无损编码。移植 libavcodec/utvideoenc.c 和 huffman.c 的码表及预测逻辑。
//! 独立计算每个平面的频率，在每个分片重启预测和 32 位写入。
use super::{Format, Header, Job, Kind, Md5Writer, Result, Size, extension, scc, utvideo::Decoder};
use crate::media::pixels;
use md5::{Digest, Md5};

// 同频率时始终优先左子树，移除最小值时保留堆的原位置，以匹配原版的平局处理。
fn sift(h: &mut [(u64, usize)], mut i: usize) {
    while 2 * i + 1 < h.len() {
        let mut j = 2 * i + 1;
        if j + 1 < h.len() && h[j + 1].0 < h[j].0 {
            j += 1;
        }
        if h[i].0 <= h[j].0 {
            break;
        }
        h.swap(i, j);
        i = j;
    }
}
fn lengths(samples: &[u8]) -> Result<[u8; 256]> {
    let mut frequencies = [0u64; 256];
    for &x in samples {
        frequencies[x as usize] += 1;
    }
    let mut lens = [255; 256];
    let active: Vec<_> = (0..256).filter(|&n| frequencies[n] != 0).collect();
    let n = active.len();
    if n == 0 {
        return Err("空的 Ut Video 平面".into());
    }
    if n == 1 {
        lens[active[0]] = 0;
        return Ok(lens);
    }
    for shift in 0..32 {
        let mut heap: Vec<_> = active
            .iter()
            .enumerate()
            .map(|(idx, &sym)| ((frequencies[sym] << 14) + (1u64 << shift), idx))
            .collect();
        for i in (0..n / 2).rev() {
            sift(&mut heap, i);
        }
        let mut parent = [0; 512];
        for idx in n..2 * n - 1 {
            let (a, ai) = heap[0];
            parent[ai] = idx;
            heap[0].0 = u64::MAX;
            sift(&mut heap, 0);
            let (b, bi) = heap[0];
            parent[bi] = idx;
            heap[0] = (a + b, idx);
            sift(&mut heap, 0);
        }
        let mut depth = [0u8; 512];
        for idx in (0..2 * n - 2).rev() {
            depth[idx] = depth[parent[idx]] + 1;
        }
        if depth[..n].iter().any(|&d| d >= 32) {
            continue;
        }
        for (i, &sym) in active.iter().enumerate() {
            lens[sym] = depth[i];
        }
        return Ok(lens);
    }
    Err("无法构造受限长度的 Ut Video 码表".into())
}

fn predict(buf: &mut [u8], width: usize, pred: u8) {
    if pred == 0 {
        return;
    }
    // 逆向计算残差，使邻近的原始样本始终可用。
    for i in (0..buf.len()).rev() {
        let p = if i == 0 {
            128
        } else if pred == 1 || i < width {
            buf[i - 1]
        } else if i == width {
            buf[0]
        } else {
            let (a, b) = (buf[i - 1], buf[i - width]);
            a.wrapping_add(b)
                .wrapping_sub(buf[i - width - 1])
                .clamp(a.min(b), a.max(b))
        };
        buf[i] = buf[i].wrapping_sub(p);
    }
}
fn plane(
    out: &mut Vec<u8>,
    pixels: &mut [u8],
    width: usize,
    align: usize,
    slices: usize,
    pred: u8,
) -> Result<()> {
    let starts: Vec<_> = (0..=slices)
        .map(|i| pixels.len() / width * i / slices / align * align * width)
        .collect();
    for win in starts.windows(2) {
        predict(&mut pixels[win[0]..win[1]], width, pred);
    }
    let lens = lengths(pixels)?;
    out.extend(lens);
    let index = out.len();
    out.resize(index + 4 * slices, 0);
    if lens.contains(&0) {
        return Ok(());
    }
    let mut codes = [0u64; 256];
    let mut order: Vec<_> = (0..256).filter(|&s| lens[s] != 255).collect();
    order.sort_unstable_by_key(|&s| (lens[s], s));
    let mut base = 0u64;
    for sym in order.into_iter().rev() {
        let shift = 32 - lens[sym];
        codes[sym] = base >> shift;
        base += 1u64 << shift;
    }
    let start = out.len();
    for (i, win) in starts.windows(2).enumerate() {
        let mut word = 0u64;
        let mut bits = 0;
        for &x in &pixels[win[0]..win[1]] {
            let sym = x as usize;
            word = (word << lens[sym]) | codes[sym];
            bits += lens[sym];
            if bits >= 32 {
                bits -= 32;
                out.extend(((word >> bits) as u32).to_le_bytes());
            }
        }
        if bits > 0 {
            out.extend(((word << (32 - bits)) as u32).to_le_bytes());
        }
        let n = u32::try_from(out.len() - start)?;
        out[index + 4 * i..index + 4 * i + 4].copy_from_slice(&n.to_le_bytes());
    }
    Ok(())
}

impl Decoder {
    pub(super) fn bitmap(self) -> ([u8; 4], u32) {
        match self.name {
            "gbrp" => (*b"ULRG", 24),
            "gbrap" => (*b"ULRA", 32),
            "yuv420p" => (*b"ULY0", 24),
            "yuv422p" => (*b"ULY2", 24),
            _ => (*b"ULY4", 24),
        }
    }
    pub(super) fn extra(self) -> [u8; 16] {
        let mut buf = [0; 16];
        buf[..4].copy_from_slice(&[240, 0, 0, 1]);
        buf[4..8].copy_from_slice(match self.name {
            "gbrp" => &[0, 0, 1, 24],
            "gbrap" => &[0, 0, 2, 24],
            "yuv420p" => b"YV12",
            "yuv422p" => b"YUY2",
            _ => b"YV24",
        });
        buf[8] = 4;
        buf[12] = 1;
        buf[15] = (self.slices - 1) as u8;
        buf
    }
    fn packet(self, size: Size, mut data: Vec<u8>, pred: u8) -> Result<Vec<u8>> {
        let fmt = Format::parse(self.name)?;
        if data.len() != fmt.bytes(size)? {
            return Err("Ut Video 平面长度异常".into());
        }
        let (widths, sizes) = fmt.layout(size)?;
        if self.name.starts_with("gbr") {
            let n = size.0 * size.1;
            let (g, rest) = data.split_at_mut(n);
            for channel in rest[..2 * n].chunks_exact_mut(n) {
                for (v, &green) in channel.iter_mut().zip(g.iter()) {
                    *v = v.wrapping_sub(green).wrapping_add(128);
                }
            }
        }
        let mut out = Vec::with_capacity(data.len() + 4096);
        let mut offset = 0;
        for (i, (width, bytes)) in widths.into_iter().zip(sizes).enumerate() {
            if width == 0 {
                continue;
            }
            let align = if self.name == "yuv420p" && i == 0 {
                2
            } else {
                1
            };
            plane(
                &mut out,
                &mut data[offset..offset + bytes],
                width,
                align,
                self.slices,
                pred,
            )?;
            offset += bytes;
        }
        out.extend([0, pred, 0, 0]);
        Ok(out)
    }
}

pub(super) fn encode(job: &mut Job, md5: Option<Md5Writer>) -> Result<()> {
    let fmt = job
        .output_fmt
        .clone()
        .unwrap_or_else(|| extension(&job.output));
    let pred = match job.ut_prediction.as_deref().unwrap_or("left") {
        "left" | "1" => 1,
        "none" | "0" => 0,
        "median" | "3" => 3,
        _ => return Err("不支持的 Ut Video 预测模式".into()),
    };
    if job.input_fmt.as_deref() == Some("rawvideo") && job.raw.layout.is_none() {
        job.raw.layout = Some(Format::parse("yuv420p")?);
    }
    let (mut source, _) = pixels::open(job, "framemd5")?;
    let input = source
        .read_header()?
        .into_iter()
        .next()
        .ok_or("Ut Video 无视频流")?;
    let size = (input.width as usize, input.height as usize);
    let (w, h) = size;
    crate::video::check_size((input.width, input.height))?;
    job.access.dimensions(input.width, input.height)?;
    let name = Format::parse(
        job.output_pixel_format
            .as_deref()
            .ok_or("Ut Video 需要指定像素格式")?,
    )?
    .name();
    match name {
        "gbrp" | "gbrap" | "yuv444p" => {}
        "yuv420p" if w % 2 == 0 && h % 2 == 0 => {}
        "yuv422p" if w % 2 == 0 => {}
        _ => return Err("Ut Video 像素格式或尺寸无效".into()),
    }
    let rows = if name == "yuv420p" { h / 2 } else { h };
    let slices = match job.ut_slices {
        Some(n) if n > 0 => n,
        _ => (rows / 120).clamp(1, 256),
    };
    if slices > 256 || slices > rows {
        return Err("Ut Video 分片数超出范围".into());
    }
    let codec = Decoder {
        name,
        slices,
        interlaced: false,
    };
    let tb = input.time_base;
    let header = Header {
        size,
        kind: Kind::Ut(codec),
        fps: (tb.den, tb.num),
        flip: false,
        end: 0,
    };
    header.check(job, 0)?;
    let (first, last) = header.range(job, u64::MAX)?;
    let mut index = 0;
    let mut next = || -> Result<Option<Vec<u8>>> {
        while index < last {
            let packet = match source.read_packet() {
                Ok(p) => p,
                Err(rff_core::Error::Eof) => break,
                Err(e) => return Err(e.into()),
            };
            index += 1;
            if index > first {
                return codec.packet(size, packet.data.to_vec(), pred).map(Some);
            }
        }
        Ok(None)
    };
    if fmt == "framemd5" {
        return scc::output(job, md5, |out| {
            writeln!(out, "#format: frame checksums\n#version: 2\n#hash: MD5")?;
            if !job.bitexact {
                writeln!(out, "#software: Lavf63.21.102")?;
            }
            writeln!(
                out,
                "#extradata 0, {:31}, {:x}",
                16,
                Md5::digest(codec.extra())
            )?;
            writeln!(
                out,
                "#tb 0: {}/{}\n#media_type 0: video\n#codec_id 0: utvideo\n#dimensions 0: {w}x{h}\n#sar 0: 0/1",
                tb.num, tb.den
            )?;
            writeln!(out, "#stream#, dts,        pts, duration,     size, hash")?;
            let mut n = 0;
            while let Some(data) = next()? {
                writeln!(
                    out,
                    "0, {n:10}, {n:10}, {:8}, {:8}, {:x}",
                    1,
                    data.len(),
                    Md5::digest(data)
                )?;
                n += 1;
            }
            Ok(())
        });
    }
    super::write_packets(job, md5, &header, next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_decodes_uneven_slices_and_constant_planes() -> Result<()> {
        for name in ["gbrp", "gbrap", "yuv420p", "yuv422p", "yuv444p"] {
            let codec = Decoder {
                name,
                slices: 3,
                interlaced: false,
            };
            let size = (34, 22);
            let bytes = Format::parse(name)?.bytes(size)?;
            for pred in [0, 1, 3] {
                for original in [
                    vec![128; bytes],
                    (0..bytes)
                        .map(|i| ((13 * i + i * i / 7) % 256) as u8)
                        .collect(),
                ] {
                    let packet = codec.packet(size, original.clone(), pred)?;
                    assert_eq!(codec.decode(size, &packet)?, original);
                }
            }
        }
        Ok(())
    }
    #[test]
    fn corrupted_packets_fail_before_crossing_plane_boundary() -> Result<()> {
        let codec = Decoder {
            name: "yuv420p",
            slices: 2,
            interlaced: false,
        };
        let size = (32, 22);
        let bytes = Format::parse(codec.name)?.bytes(size)?;
        let packet = codec.packet(size, (0..bytes).map(|x| x as u8).collect(), 1)?;
        for n in [0, 3, 4, 255, 256, 260, packet.len() - 5] {
            assert!(codec.decode(size, &packet[..n]).is_err());
        }
        let mut broken = packet.clone();
        broken[0] = 33;
        assert!(codec.decode(size, &broken).is_err());
        let mut broken = packet;
        broken[256..260].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(codec.decode(size, &broken).is_err());
        Ok(())
    }
}

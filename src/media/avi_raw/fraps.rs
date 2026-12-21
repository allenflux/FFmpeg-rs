// SPDX-License-Identifier: LGPL-2.1-or-later
//! Fraps 屏幕录像解码，参考 libavcodec/fraps.c 和 huffman.c。
use super::{Result, Size, le};

pub(super) fn format(version: u8) -> Result<&'static str> {
    match version {
        0 | 2 | 4 => Ok("yuvj420p"),
        1 | 3 | 5 => Ok("bgr24"),
        _ => Err("不支持此 Fraps 版本".into()),
    }
}

fn plane(src: &[u8], w: usize, h: usize, chroma: bool) -> Result<Vec<u8>> {
    let counts = src.get(..1024).ok_or("Fraps 频数表截断")?;
    let mut nodes = Vec::with_capacity(511);
    for (i, b) in counts.as_chunks::<4>().0.iter().enumerate() {
        nodes.push((le(b), i));
    }
    if nodes.iter().map(|n| u64::from(n.0)).sum::<u64>() >= 1 << 31 {
        return Err("Fraps 频数表超出范围".into());
    }
    nodes.sort_unstable();
    // 保留零次符号，同权值内部节点排在已有节点之后。已消费的节点一直留在原位。
    for i in (0..510).step_by(2) {
        let weight = nodes[i].0 + nodes[i + 1].0;
        let j = i + 2 + nodes[i + 2..].partition_point(|item| item.0 <= weight);
        nodes.insert(j, (weight, 256 + i));
    }
    let bytes = &src[1024..];
    let mut bit = 0usize;
    let mut out = Vec::<u8>::with_capacity(w * h);
    for i in 0..w * h {
        let mut value = nodes[510].1;
        let start = bit;
        while value >= 256 {
            if bit - start >= 32 {
                return Err("Fraps 霍夫曼码过长".into());
            }
            let b = *bytes.get((bit / 8) ^ 3).ok_or("Fraps 霍夫曼流截断")?;
            value = nodes[value - 256 + usize::from((b >> (7 - bit % 8)) & 1)].1;
            bit += 1;
        }
        let base = if i >= w {
            out[i - w]
        } else if chroma {
            128
        } else {
            0
        };
        out.push(base.wrapping_add(value as u8));
    }
    Ok(out)
}

pub(super) fn decode(name: &str, (w, h): Size, src: &[u8]) -> Result<Vec<u8>> {
    if src.len() < 4 || format(src[0])? != name {
        return Err("Fraps 帧头无效".into());
    }
    let offset = if src[3] & 64 != 0 { 8 } else { 4 };
    let buf = src.get(offset..).ok_or("Fraps 帧头截断")?;
    let n = w * h;
    let rgb = name == "bgr24";
    if !rgb && (!w.is_multiple_of(2) || !h.is_multiple_of(2)) {
        return Err("Fraps 4:2:0 需要偶数尺寸".into());
    }
    match src[0] {
        0 => {
            if !w.is_multiple_of(8) || buf.len() != n * 3 / 2 {
                return Err("Fraps v0 原始帧长度无效".into());
            }
            let mut out = vec![0; n * 3 / 2];
            for (i, b) in buf.as_chunks::<24>().0.iter().enumerate() {
                let y = (8 * i / w) * 2 * w + (8 * i) % w;
                let uv = n + 4 * i;
                out[y..y + 8].copy_from_slice(&b[..8]);
                out[y + w..y + w + 8].copy_from_slice(&b[8..16]);
                out[uv..uv + 4].copy_from_slice(&b[16..20]);
                out[uv + n / 4..uv + n / 4 + 4].copy_from_slice(&b[20..24]);
            }
            Ok(out)
        }
        1 => {
            if src[1] == 2 || buf.len() != 3 * n {
                return Err("Fraps v1 需要完整 BGR24 帧".into());
            }
            Ok(buf.chunks_exact(3 * w).rev().flatten().copied().collect())
        }
        _ => {
            if buf.len() < 16 || &buf[..4] != b"FPSx" {
                return Err("Fraps 分片头无效".into());
            }
            let off = [
                le(&buf[4..]) as usize,
                le(&buf[8..]) as usize,
                le(&buf[12..]) as usize,
                buf.len(),
            ];
            if off[0] < 16 || off.windows(2).any(|a| a[1] <= a[0] + 1024) {
                return Err("Fraps 平面偏移无效".into());
            }
            let mut out = if rgb {
                vec![0; n * 3]
            } else {
                Vec::with_capacity(n * 3 / 2)
            };
            for i in 0..3 {
                let chroma = !rgb && i != 0;
                let shift = usize::from(chroma);
                let p = plane(&buf[off[i]..off[i + 1]], w >> shift, h >> shift, chroma)?;
                if rgb {
                    for (k, &byte) in p.chunks_exact(w).rev().flatten().enumerate() {
                        out[k * 3 + i] = byte;
                    }
                } else {
                    out.extend(p)
                }
            }
            if rgb {
                for px in out.as_chunks_mut::<3>().0 {
                    px[0] = px[0].wrapping_add(px[1]);
                    px[2] = px[2].wrapping_add(px[1]);
                }
            }
            Ok(out)
        }
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later
//! OpenEXR 逐块解压。数据窗口可能越过显示窗口，裁剪后按原版的平面顺序输出。
use super::*;
use exr::{
    block::reader::ChunksReader,
    prelude::{SampleType, f16},
};

// 在解码库创建属性和通道对象之前，按单部件文件的头部格式限量预读。
// 只跳过属性值，不分配由输入控制的缓冲区，也不把压缩像素读入内存。
pub(super) struct Attributes {
    pub aspect: Option<std::ops::Range<usize>>,
    pub table: usize,
}
pub(super) fn check_header(src: &mut (impl Read + Seek), len: usize) -> Result<Attributes> {
    let mut aspect = None;
    fn name(src: &mut impl Read, buf: &mut [u8; 256]) -> Result<usize> {
        for (i, ch) in buf.iter_mut().enumerate() {
            src.read_exact(std::slice::from_mut(ch))?;
            if *ch == 0 {
                return Ok(i);
            }
        }
        Err("EXR 属性名过长".into())
    }
    let mut magic = [0; 8];
    src.read_exact(&mut magic)?;
    if magic[..4] != [118, 47, 49, 1] || magic[5] & 0x18 != 0 {
        return Err("不支持的 EXR 文件头或多部件图像".into());
    }
    let mut buf = [0; 256];
    let mut offset = 8;
    let limit = len.min(4 << 20);
    for _ in 0..2048 {
        let n = name(src, &mut buf)?;
        if n == 0 {
            src.rewind()?;
            return Ok(Attributes {
                aspect,
                table: offset + 1,
            });
        }
        let is_aspect = &buf[..n] == b"pixelAspectRatio";
        let m = name(src, &mut buf)?;
        let mut v = [0; 4];
        src.read_exact(&mut v)?;
        let size = u32::from_le_bytes(v) as usize;
        offset += n + m + 6;
        if size > limit.saturating_sub(offset) || (&buf[..m] == b"chlist" && size > 65536) {
            return Err("EXR 属性超出文件或头部预算".into());
        }
        if is_aspect && &buf[..m] == b"float" && size == 4 {
            aspect = Some(offset - (n + m + 6)..offset + size);
        }
        offset += size;
        src.seek_relative(size as i64)?;
    }
    Err("EXR 属性数量过多".into())
}

pub(super) fn open(job: &mut Job, fmt: &str) -> Result<(Box<dyn Demuxer>, bool)> {
    let file = crate::source::open(&job.input)?;
    let len = usize::try_from(file.metadata()?.len())?;
    job.access.allocation(len)?;
    if len > limits::memory_bytes() / 2 {
        return Err("EXR 文件超过内存预算".into());
    }
    let mut src = BufReader::new(file);
    let attrs = check_header(&mut src, len)?;
    let reader = exr::block::read(src, false)?;
    let [head] = reader.headers() else {
        return Err("暂不支持多部件 EXR".into());
    };
    if head.deep
        || head.chunk_count > len / 8
        || head.channels.bytes_per_pixel > 1024
        || head
            .channels
            .list
            .iter()
            .any(|c| c.sampling.0 != 1 || c.sampling.1 != 1)
    {
        return Err("EXR 块数或通道配置不支持".into());
    }
    let view = head.shared_attributes.display_window;
    let (w, h) = (view.size.0, view.size.1);
    for size in [view.size, head.layer_size] {
        let dims = (size.0.try_into()?, size.1.try_into()?);
        crate::video::check_size(dims)?;
        job.access.dimensions(dims.0, dims.1)?;
    }

    let tiles = head.max_block_pixel_size();
    let block_bytes = tiles
        .0
        .saturating_mul(tiles.1)
        .saturating_mul(head.channels.bytes_per_pixel);
    job.access.allocation(block_bytes)?;
    if block_bytes > limits::memory_bytes() / 8 {
        return Err("EXR 解压块超过内存预算".into());
    }
    let aspect = crate::utility::av_d2q(head.shared_attributes.pixel_aspect.into(), 255);
    let sar = (attrs.aspect.is_some() && aspect.num > 0 && aspect.den > 0)
        .then_some((aspect.num as u32, aspect.den as u32));
    let start = head.own_attributes.layer_position;
    let offset = (
        i64::from(start.0) - i64::from(view.position.0),
        i64::from(start.1) - i64::from(view.position.1),
    );
    let channels = head.channels.clone();
    let prefix = job
        .exr_layer
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| format!("{s}."))
        .unwrap_or_default();
    let index = |key: &str| {
        channels
            .list
            .iter()
            .position(|c| c.name.to_string() == format!("{prefix}{key}"))
    };
    let components = match (index("R"), index("G"), index("B"), index("Y"), index("A")) {
        (Some(r), Some(g), Some(b), _, alpha) => {
            vec![r, g, b].into_iter().chain(alpha).collect::<Vec<_>>()
        }
        (_, _, _, Some(y), alpha) => vec![y].into_iter().chain(alpha).collect(),
        _ => return Err("EXR 找不到指定图层的颜色通道".into()),
    };
    let ty = channels.list[components[0]].sample_type;
    if components
        .iter()
        .any(|&i| channels.list[i].sample_type != ty)
    {
        return Err("EXR 颜色通道位深不一致".into());
    }
    let n = components.len();
    let half = ty == SampleType::F16;
    let uint = ty == SampleType::U32;
    let name = match (uint, half) {
        (true, _) => ["gray16le", "ya16le", "rgb48le", "rgba64le"],
        (_, true) => ["grayf16le", "yaf16le", "gbrpf16le", "gbrapf16le"],
        _ => ["grayf32le", "yaf32le", "gbrpf32le", "gbrapf32le"],
    }[n - 1];
    let stride = if uint || half { 2 } else { 4 };
    let length = w * h * n * stride;
    job.access.allocation(length)?;
    let mut out = Vec::new();
    out.try_reserve_exact(length)?;
    out.resize(length, 0);
    // 不依赖偏移表。写入中断的文件可能已有完整的扫描行，但其偏移项仍为零。
    let mut blocks = reader.all_chunks(false)?.sequential_decompressor(false);
    while let Some(block) = blocks.decompress_next_block() {
        let block = block?;
        if block.index.level.0 != 0 || block.index.level.1 != 0 {
            continue;
        }
        for line in block.lines(&channels) {
            let pos = &line.location;
            let Some(c) = components.iter().position(|&id| id == pos.channel) else {
                continue;
            };
            let y = pos.position.1 as i64 + offset.1;
            if !(0..h as i64).contains(&y) {
                continue;
            }
            let x0 = pos.position.0 as i64 + offset.0;
            let plane = if n >= 3 { [2, 0, 1, 3][c] } else { c };
            let bytes = if ty == SampleType::F16 { 2 } else { 4 };
            for (i, s) in line.value.chunks_exact(bytes).enumerate() {
                let x = x0 + i as i64;
                if !(0..w as i64).contains(&x) {
                    continue;
                }
                let pixel = y as usize * w + x as usize;
                let dst = if uint || n == 2 {
                    pixel * n + c
                } else {
                    plane * w * h + pixel
                } * stride;
                let dst = &mut out[dst..dst + stride];
                // 原版的整数输出保留高 16 位，浮点输出保留负值与超白。
                match ty {
                    SampleType::U32 => dst.copy_from_slice(
                        &((u32::from_ne_bytes(s.try_into()?) >> 16) as u16).to_le_bytes(),
                    ),
                    SampleType::F32 => {
                        dst.copy_from_slice(&f32::from_ne_bytes(s.try_into()?).to_le_bytes())
                    }
                    SampleType::F16 => {
                        let v = f16::from_ne_bytes(s.try_into()?);
                        dst.copy_from_slice(&v.to_le_bytes());
                    }
                }
            }
        }
    }
    still::output(job, fmt, (w, h), name, out, sar)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn header_limits_precede_allocation() {
        let header = b"\x76\x2f\x31\x01\x02\0\0\0channels\0chlist\0";
        for n in [65537u32, u32::MAX] {
            let mut buf = header.to_vec();
            buf.extend_from_slice(&n.to_le_bytes());
            // 即使给足文件预算也应拒绝过长的通道表。
            assert!(check_header(&mut Cursor::new(buf), usize::MAX).is_err());
        }
        let mut src = Cursor::new(b"\x76\x2f\x31\x01\x02\0\0\0a\0int\0\x04\0\0\0test\0");
        let len = src.get_ref().len();
        check_header(&mut src, len).unwrap();
        assert_eq!(src.position(), 0);
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later
//! X11 Window Dump 的 ZPixmap。头和调色板为大端，像素字节序另由头部指定。
use super::*;

const RGB: [u32; 3] = [0xff0000, 0xff00, 0xff];
const BGR: [u32; 3] = [0xff, 0xff00, 0xff0000];
const R565: [u32; 3] = [0xf800, 0x7e0, 31];
const R555: [u32; 3] = [0x7c00, 0x3e0, 31];

pub(super) fn write(out: &mut File, (w, h): (usize, usize), name: &str, data: &[u8]) -> Result<()> {
    let w = u32::try_from(w)?;
    let h = u32::try_from(h)?;
    // 深度与存储位宽不同，例如 RGB555 占用 16 位，RGBA 的有效色深是 24。
    let (depth, bits, class, be, mask): (u32, u32, u32, u32, _) = match name {
        "rgb24" | "bgr24" => (24, 24, 4, u32::from(name == "rgb24"), RGB),
        "rgba" | "bgra" => (24, 32, 4, 0, if name == "rgba" { BGR } else { RGB }),
        "rgb565le" | "rgb565be" => (16, 16, 4, u32::from(name.ends_with("be")), R565),
        "rgb555le" | "rgb555be" => (15, 16, 4, u32::from(name.ends_with("be")), R555),
        "rgb8" => (8, 8, 3, 0, [0; 3]),
        "rgb4_byte" => (4, 8, 3, 0, [0; 3]),
        "gray" => (8, 8, 0, 0, [0; 3]),
        "monow" => (1, 1, 0, 1, [0; 3]),
        _ => return Err("不支持该 XWD 输出像素格式".into()),
    };
    let colors = if class == 3 { 256 } else { 0 };
    let pad = bits.next_power_of_two().max(8);
    let used = w.checked_mul(bits).ok_or("XWD 行宽溢出")?;
    let stride = used.div_ceil(pad) * (pad / 8);
    let [r, g, b] = mask;
    for value in [
        111,
        7,
        2,
        depth,
        w,
        h,
        0,
        be,
        32,
        u32::from(bits == 1),
        pad,
        bits,
        stride,
        class,
        r,
        g,
        b,
        8,
        colors,
        colors,
        w,
        h,
        0,
        0,
        0,
    ] {
        out.write_all(&value.to_be_bytes())?;
    }
    out.write_all(b"lavcxwdenc\0")?;
    for i in 0..colors {
        let (r, g, b) = if depth == 8 {
            ((i >> 5) * 36, ((i >> 2) & 7) * 36, (i & 3) * 85)
        } else {
            ((i >> 3) * 255, ((i >> 1) & 3) * 85, (i & 1) * 255)
        };
        out.write_all(&i.to_be_bytes())?;
        out.write_all(&[r as u8, 0, g as u8, 0, b as u8, 0, 7, 0])?;
    }
    let row = used.div_ceil(8) as usize;
    for line in data.chunks_exact(row) {
        out.write_all(line)?;
        out.write_all(&[0; 3][..stride as usize - row])?;
    }
    Ok(())
}

pub(super) fn read(
    job: &mut Job,
    fmt: &str,
    input: &mut BufReader<File>,
) -> Result<(Box<dyn Demuxer>, bool)> {
    let mut header = [0u32; 25];
    for field in &mut header {
        let mut buf = [0; 4];
        input.read_exact(&mut buf)?;
        *field = u32::from_be_bytes(buf);
    }
    let [
        length,
        7,
        2,
        _,
        w,
        h,
        0,
        be,
        _,
        bitorder,
        _,
        bits,
        stride,
        class,
        r,
        g,
        b,
        _,
        _,
        colors,
        ..,
    ] = header
    else {
        return Err("无效的 XWD 版本或布局".into());
    };
    if !(100..=65536).contains(&length) || be > 1 || colors > 256 {
        return Err("无效的 XWD 头长度、字节序或调色板".into());
    }
    let name = match (class, bits, [r, g, b], be) {
        (0, 1, _, _) if bitorder == 1 => "monow",
        (0, 8, _, _) => "gray",
        (3, 8, _, _) if colors > 0 => "pal8",
        (4, 16, R555, 1) => "rgb555be",
        (4, 16, R555, 0) => "rgb555le",
        (4, 16, R565, 1) => "rgb565be",
        (4, 16, R565, 0) => "rgb565le",
        (4, 24, RGB, 1) | (4, 24, BGR, 0) => "rgb24",
        (4, 24, RGB, 0) | (4, 24, BGR, 1) => "bgr24",
        (4, 32, RGB, 0) => "bgra",
        (4, 32, BGR, 0) => "rgba",
        (4, 32, RGB, 1) => "argb",
        (4, 32, BGR, 1) => "abgr",
        _ => return Err("不支持的 XWD 像素格式".into()),
    };
    let (size, bytes) = dimensions(job, w, h, if name == "pal8" { "gray" } else { name })?;
    let row = bytes / size.1;
    let stride = stride as usize;
    if stride < row || stride - row > 3 {
        return Err("无效的 XWD 行跨度".into());
    }
    let mut palette = [0u8; 1024];
    let mut extra = vec![0; length as usize - 100];
    input.read_exact(&mut extra)?;
    for entry in palette
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .take(colors as usize)
    {
        let mut color = [0u8; 12];
        input.read_exact(&mut color)?;
        entry.copy_from_slice(&[color[8], color[6], color[4], 255]);
    }
    let total = bytes + if name == "pal8" { 1024 } else { 0 };
    job.access.allocation(total)?;
    let mut data = vec![0; total];
    for line in data[..bytes].chunks_exact_mut(row) {
        input.read_exact(line)?;
        input.read_exact(&mut [0; 3][..stride - row])?;
    }
    if name == "pal8" {
        data[bytes..].copy_from_slice(&palette);
    }
    still::output(job, fmt, size, name, data, None)
}

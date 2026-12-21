//! 二进制 Netpbm 格式。PFM 采用自下而上的交错 RGB，内存中是平面 GBR。
use super::*;
use std::io::BufRead;

fn float_row(data: &[u8], row: &mut [u8], w: usize, h: usize, y: usize) {
    for (x, rgb) in row.as_chunks_mut::<12>().0.iter_mut().enumerate() {
        for (channel, plane) in rgb.as_chunks_mut::<4>().0.iter_mut().zip([2, 0, 1]) {
            let i = ((plane * h + y) * w + x) * 4;
            channel.copy_from_slice(&data[i..i + 4]);
        }
    }
}

pub(super) fn write(
    file: &mut File,
    (w, h): (usize, usize),
    ext: &str,
    name: &str,
    data: &[u8],
) -> Result<()> {
    let max = if name.ends_with("be") { 65535 } else { 255 };
    match (ext, name) {
        ("pbm", "monow") => writeln!(file, "P4\n{w} {h}")?,
        ("pgm", "gray" | "gray16be") => writeln!(file, "P5\n{w} {h}\n{max}")?,
        ("ppm", "rgb24" | "rgb48be") => writeln!(file, "P6\n{w} {h}\n{max}")?,
        ("pam", _) => {
            let (depth, tuple, max) = match name {
                "gray" | "gray16be" => (1, "GRAYSCALE", max),
                "monob" => (1, "BLACKANDWHITE", 1),
                "rgb24" | "rgb48be" => (3, "RGB", max),
                "rgba" | "rgba64be" => (4, "RGB_ALPHA", max),
                _ => return Err("PAM 像素格式不支持".into()),
            };
            writeln!(
                file,
                "P7\nWIDTH {w}\nHEIGHT {h}\nDEPTH {depth}\nMAXVAL {max}\nTUPLTYPE {tuple}\nENDHDR"
            )?;
            if name == "monob" {
                let mut row = vec![0; w];
                for bits in data.chunks_exact(w.div_ceil(8)) {
                    for (x, b) in row.iter_mut().enumerate() {
                        *b = (bits[x / 8] >> (7 - x % 8)) & 1;
                    }
                    file.write_all(&row)?;
                }
                return Ok(());
            }
        }
        ("pfm", "grayf32be" | "grayf32le" | "gbrpf32le" | "gbrpf32be") => {
            let sign = if name.ends_with("le") { "-" } else { "" };
            if name.starts_with("gray") {
                writeln!(file, "Pf\n{w} {h}\n{sign}1.000000")?;
                for row in data.chunks_exact(w * 4).rev() {
                    file.write_all(row)?;
                }
            } else {
                writeln!(file, "PF\n{w} {h}\n{sign}1.000000")?;
                let mut row = vec![0; w * 12];
                for y in (0..h).rev() {
                    float_row(data, &mut row, w, h, y);
                    file.write_all(&row)?;
                }
            }
            return Ok(());
        }
        _ => return Err("像素格式与图片编码器不匹配".into()),
    }
    file.write_all(data)?;
    Ok(())
}

// 限制所有头字段和注释的总长。末字段后只吃一个分隔符，以免丢掉值恰好为空白的像素。
struct Header<'a>(&'a mut BufReader<File>, usize);
impl Header<'_> {
    fn byte(&mut self) -> Result<u8> {
        self.1 = self.1.checked_sub(1).ok_or("图片头超过限制")?;
        let mut b = [0];
        self.0.read_exact(&mut b)?;
        Ok(b[0])
    }
    fn token(&mut self) -> Result<String> {
        let mut s = Vec::new();
        loop {
            let b = self.byte()?;
            if b == b'#' {
                while self.byte()? != b'\n' {}
            } else if !b.is_ascii_whitespace() {
                s.push(b);
                continue;
            } else if b == b'\r' && self.0.fill_buf()?.first() == Some(&b'\n') {
                self.byte()?;
            }
            if !s.is_empty() {
                return Ok(String::from_utf8(s)?);
            }
        }
    }
    fn num(&mut self) -> Result<usize> {
        Ok(self.token()?.parse()?)
    }
}

fn integer(depth: usize, max: usize) -> Result<&'static str> {
    Ok(match (depth, max) {
        (1, 1) => "monob",
        (1, 255) => "gray",
        (1, 65535) => "gray16be",
        (3, 255) => "rgb24",
        (3, 65535) => "rgb48be",
        (4, 255) => "rgba",
        (4, 65535) => "rgba64be",
        _ => return Err("不支持该 Netpbm 位深或通道数".into()),
    })
}

pub(super) fn read(
    job: &mut Job,
    fmt: &str,
    input: &mut BufReader<File>,
) -> Result<(Box<dyn Demuxer>, bool)> {
    let mut head = Header(input, 65536);
    let magic = head.token()?;
    let (w, h, name) = if magic == "P7" {
        let (mut w, mut h, mut depth, mut max) = (0, 0, 0, 0);
        loop {
            match head.token()?.as_str() {
                "WIDTH" => w = head.num()?,
                "HEIGHT" => h = head.num()?,
                "DEPTH" => depth = head.num()?,
                "MAXVAL" => max = head.num()?,
                "TUPLTYPE" => {
                    head.token()?;
                }
                "ENDHDR" => break,
                _ => return Err("PAM 头字段不支持".into()),
            }
        }
        (w, h, integer(depth, max)?)
    } else {
        let (w, h) = (head.num()?, head.num()?);
        let name = match magic.as_str() {
            "P4" => "monow",
            "P5" | "P6" => integer(if magic == "P5" { 1 } else { 3 }, head.num()?)?,
            "PF" | "Pf" => match (magic.as_str(), head.token()?.parse::<f32>()?) {
                ("PF", -1.0) => "gbrpf32le",
                ("PF", 1.0) => "gbrpf32be",
                ("Pf", -1.0) => "grayf32le",
                ("Pf", 1.0) => "grayf32be",
                _ => return Err("不支持的 PFM 缩放因子".into()),
            },
            _ => return Err("不是二进制 Netpbm 图片".into()),
        };
        (w, h, name)
    };
    let dims = (u32::try_from(w)?, u32::try_from(h)?);
    crate::video::check_size(dims)?;
    job.access.dimensions(dims.0, dims.1)?;
    let len = Format::parse(name)?.bytes((w, h))?;
    job.access.allocation(len)?;
    if len > limits::memory_bytes() / 3 {
        return Err("图片超出内存预算".into());
    }
    let mut data = vec![0; len];
    let input = head.0;
    match name {
        "monob" => {
            let mut row = vec![0; w];
            for dst in data.chunks_exact_mut(w.div_ceil(8)) {
                input.read_exact(&mut row)?;
                for (x, &v) in row.iter().enumerate() {
                    if v > 1 {
                        return Err("黑白 PAM 像素越界".into());
                    }
                    dst[x / 8] |= v << (7 - x % 8);
                }
            }
        }
        "grayf32le" | "grayf32be" => {
            for row in data.chunks_exact_mut(w * 4).rev() {
                input.read_exact(row)?;
            }
        }
        "gbrpf32le" | "gbrpf32be" => {
            let mut row = vec![0; w * 12];
            for y in (0..h).rev() {
                input.read_exact(&mut row)?;
                for (x, rgb) in row.as_chunks::<12>().0.iter().enumerate() {
                    for (channel, plane) in rgb.as_chunks::<4>().0.iter().zip([2, 0, 1]) {
                        let i = ((plane * h + y) * w + x) * 4;
                        data[i..i + 4].copy_from_slice(channel);
                    }
                }
            }
        }
        _ => input.read_exact(&mut data)?,
    }
    // PAM、PFM 默认解码到主机端序。直接换序保留浮点位模式，避免经过量化。
    // 显式请求文件端序时无需中间副本。
    let native = match (magic.as_str(), name, cfg!(target_endian = "little")) {
        ("P7", "gray16be", true) => Some(("gray16le", 2)),
        ("P7", "rgb48be", true) => Some(("rgb48le", 2)),
        ("P7", "rgba64be", true) => Some(("rgba64le", 2)),
        ("Pf", "grayf32be", true) => Some(("grayf32le", 4)),
        ("PF", "gbrpf32be", true) => Some(("gbrpf32le", 4)),
        ("Pf", "grayf32le", false) => Some(("grayf32be", 4)),
        ("PF", "gbrpf32le", false) => Some(("gbrpf32be", 4)),
        _ => None,
    };
    let name = if let Some((target, step)) = native
        && job.output_pixel_format.as_deref() != Some(name)
    {
        for word in data.chunks_exact_mut(step) {
            word.reverse();
        }
        target
    } else {
        name
    };
    still::output(job, fmt, (w, h), name, data, None)
}

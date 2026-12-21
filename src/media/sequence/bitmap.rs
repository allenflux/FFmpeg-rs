// SPDX-License-Identifier: LGPL-2.1-or-later
//! XBM 文本位图与 WBMP 单色位图。只把文本作为像素值解析，不执行其中的内容。
use super::*;

fn put_size(file: &mut File, value: u32) -> io::Result<()> {
    let mut buf = [0; 5];
    let mut i = 4;
    buf[i] = (value & 127) as u8;
    let mut n = value >> 7;
    while n != 0 {
        i -= 1;
        buf[i] = 128 | (n & 127) as u8;
        n >>= 7;
    }
    file.write_all(&buf[i..])
}

fn get_size(input: &mut BufReader<File>) -> Result<u32> {
    let mut size = 0u32;
    for _ in 0..5 {
        let mut b = [0];
        input.read_exact(&mut b)?;
        size = size.checked_mul(128).ok_or("WBMP 尺寸溢出")? | u32::from(b[0] & 127);
        if b[0] < 128 {
            return Ok(size);
        }
    }
    Err("WBMP 尺寸字段过长".into())
}

pub(super) fn write(
    file: &mut File,
    (w, h): (usize, usize),
    ext: &str,
    name: &str,
    data: &[u8],
) -> Result<()> {
    if ext == "wbmp" && name == "monob" {
        file.write_all(&[0, 0])?;
        for n in [w, h] {
            put_size(file, n.try_into()?)?;
        }
        file.write_all(data)?;
        return Ok(());
    }
    if ext != "xbm" || name != "monow" {
        return Err("单色位图的像素格式不匹配".into());
    }
    let mut file = io::BufWriter::new(file);
    writeln!(
        file,
        "#define image_width {w}\n#define image_height {h}\nstatic unsigned char image_bits[] = {{"
    )?;
    let width = w.div_ceil(8).min(84);
    for (i, b) in data.iter().enumerate() {
        write!(file, " 0x{:02X}", b.reverse_bits())?;
        if i + 1 < data.len() {
            write!(file, ",")?;
        }
        if (i + 1) % width == 0 {
            writeln!(file)?;
        }
    }
    writeln!(file, " }};")?;
    file.flush()?;
    Ok(())
}

pub(super) fn read(
    job: &mut Job,
    fmt: &str,
    input: &mut BufReader<File>,
) -> Result<(Box<dyn Demuxer>, bool)> {
    if extension(&job.input) == "wbmp" {
        let mut flags = [0; 2];
        input.read_exact(&mut flags)?;
        if flags != [0; 2] {
            return Err("不支持的 WBMP 类型".into());
        }
        let (size, n) = dimensions(job, get_size(input)?, get_size(input)?, "monob")?;
        let mut data = vec![0; n];
        input.read_exact(&mut data)?;
        return still::output(job, fmt, size, "monob", data, None);
    }
    let mut header = Vec::new();
    input.take(4096).read_until(b'{', &mut header)?;
    if header.last() != Some(&b'{') {
        return Err("XBM 文件头缺少像素数组".into());
    }
    let header = std::str::from_utf8(&header)?;
    let field = |suffix: &str| -> Result<u32> {
        for line in header.lines() {
            let mut fields = line.split_ascii_whitespace();
            if fields.next() == Some("#define")
                && fields.next().is_some_and(|key| key.ends_with(suffix))
            {
                return Ok(fields.next().ok_or("XBM 缺少尺寸值")?.parse()?);
            }
        }
        Err("XBM 缺少宽高".into())
    };
    let (size, n) = dimensions(job, field("_width")?, field("_height")?, "monow")?;
    let mut data = Vec::new();
    data.try_reserve_exact(n)?;
    let mut digits = Vec::new();
    while data.len() < n {
        digits.clear();
        if input
            .take(32)
            .read_until(if data.len() + 1 == n { b'}' } else { b',' }, &mut digits)?
            == 0
        {
            return Err("XBM 文件截断".into());
        }
        let token = std::str::from_utf8(&digits)?
            .strip_suffix(if data.len() + 1 == n { '}' } else { ',' })
            .ok_or("XBM 像素字段过长")?
            .trim();
        let value = token
            .strip_prefix("0x")
            .or_else(|| token.strip_prefix("0X"))
            .ok_or("XBM 需要十六进制像素")?;
        data.push(u8::from_str_radix(value, 16)?.reverse_bits());
    }
    let mut end = [0];
    input.read_exact(&mut end)?;
    if end[0] != b';' {
        return Err("XBM 缺少结尾".into());
    }
    // XBM 文本的尾部换行属于本帧。管道读到文件尾时不能再误判有下一帧。
    loop {
        let buf = input.fill_buf()?;
        let spaces = buf.iter().take_while(|b| b.is_ascii_whitespace()).count();
        if spaces == 0 {
            break;
        }
        input.consume(spaces);
    }
    still::output(job, fmt, size, "monow", data, None)
}

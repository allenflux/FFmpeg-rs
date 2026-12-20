// SPDX-License-Identifier: LGPL-2.1-or-later
//! 重封装保留字幕码流，分段解析 SUP，检查完整性后再写出。
use super::{Document, Job, Result, extension, scc::Counted};
use crate::hashes::adler;
use std::io::{BufReader, BufWriter, Read, Write};

fn header(out: &mut dyn Write, codec: &str, scale: u32, extra: &[u8]) -> Result<()> {
    if !extra.is_empty() {
        writeln!(
            out,
            "#extradata 0: {:8}, 0x{:08x}",
            extra.len(),
            adler(0, extra)
        )?;
    }
    writeln!(
        out,
        "#tb 0: 1/{scale}\n#media_type 0: subtitle\n#codec_id 0: {codec}"
    )?;
    Ok(())
}

fn checksum(out: &mut dyn Write, dts: i64, pts: i64, duration: i64, data: &[u8]) -> Result<()> {
    writeln!(
        out,
        "0,{dts:11},{pts:11},{duration:9},{:9}, 0x{:08x}",
        data.len(),
        adler(0, data)
    )?;
    Ok(())
}

pub(super) fn jaco(job: &Job, doc: &Document, out: &mut Counted<'_>, crc: bool) -> Result<()> {
    if crc {
        header(out, "jacosub", 100, doc.header.as_bytes())?;
    } else {
        out.write_all(doc.header.as_bytes())?;
    }
    for event in &doc.events {
        if job.file_size.is_some_and(|n| out.size >= n) {
            break;
        }
        let start = event.start - (job.start * 1000.).round() as i64;
        if (job.input_seek || job.output_seek) && start < 0
            || job
                .end
                .is_some_and(|e| event.start >= (e * 1000.).round() as i64)
        {
            continue;
        }
        let data = event.fields.as_bytes();
        if crc {
            checksum(
                out,
                start / 10,
                start / 10,
                event.duration.unwrap_or(0) / 10,
                data,
            )?;
        } else {
            out.write_all(data)?;
        }
    }
    out.flush()?;
    Ok(())
}

pub(super) fn sup(job: &Job, out: &mut dyn Write) -> Result<()> {
    job.access.format("sup")?;
    let ext = extension(&job.output);
    let crc = match job.output_fmt.as_deref().unwrap_or(&ext) {
        "framecrc" => true,
        "sup" => false,
        _ => return Err("不支持该 PGS 字幕封装".into()),
    };
    if job.subtitle.as_deref() != Some("copy") {
        return Err("PGS 字幕需要 -c:s copy".into());
    }
    let mut input = BufReader::new(crate::source::open(&job.input)?);
    let mut sink = Counted {
        out: BufWriter::new(out),
        size: 0,
    };
    if crc {
        header(&mut sink, "hdmv_pgs_subtitle", 90000, &[])?;
    }
    let mut segment = Vec::new();
    let mut any = false;
    let mut previous = i64::MIN;
    let offset = (job.start * 90000.).round() as i64;
    loop {
        let mut fixed = [0; 13];
        if input.read(&mut fixed[..1])? == 0 || job.file_size.is_some_and(|n| sink.size >= n) {
            break;
        }
        input.read_exact(&mut fixed[1..])?;
        if &fixed[..2] != b"PG" {
            return Err("PGS 字幕分段标识错误".into());
        }
        let pts = i64::from(u32::from_be_bytes(fixed[2..6].try_into()?));
        let dts = i64::from(u32::from_be_bytes(fixed[6..10].try_into()?));
        let dts = if dts == 0 { pts } else { dts };
        let size = usize::from(u16::from_be_bytes([fixed[11], fixed[12]])) + 3;
        job.access.allocation(size)?;
        segment.clear();
        segment.try_reserve_exact(size)?;
        segment.extend_from_slice(&fixed[10..]);
        segment.resize(size, 0);
        input.read_exact(&mut segment[3..])?;
        any = true;
        if pts < offset || job.end.is_some_and(|t| pts >= (t * 90000.).round() as i64) {
            continue;
        }
        // SUP 允许相同时间戳，但禁止倒退；-xerror 要在覆盖目标之前失败。
        if dts < previous && job.xerror {
            return Err("PGS 解码时间戳倒退".into());
        }
        let pts = if pts >= dts { pts.max(previous) } else { pts };
        let dts = dts.max(previous);
        previous = dts;
        if crc {
            checksum(&mut sink, dts - offset, pts - offset, 0, &segment)?;
        } else {
            sink.write_all(b"PG")?;
            sink.write_all(&((pts - offset) as u32).to_be_bytes())?;
            sink.write_all(&((dts - offset) as u32).to_be_bytes())?;
            sink.write_all(&segment)?;
        }
    }
    if !any {
        return Err("空的 PGS 输入".into());
    }
    sink.flush()?;
    Ok(())
}

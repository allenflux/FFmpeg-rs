//! 对只查询容器名称的请求进行有界探测。对可能拼接的输入，先排查重复的传输包结构。
use super::*;

fn transport(data: &[u8]) -> bool {
    // 连续同步字还须附带有效的 adaptation_field_control，避免把 TIFF 等图像误识别成 TS。
    for stride in [188, 192, 204] {
        let mut runs = [0u8; 204];
        for (i, header) in data.windows(4).enumerate() {
            let run = &mut runs[i % stride];
            if header[0] == 0x47 && header[1] & 0x80 == 0 && header[3] & 0x30 != 0 {
                *run += 1;
                if *run >= 7 {
                    return true;
                }
            } else {
                *run = 0;
            }
        }
    }
    false
}

fn program(data: &[u8]) -> bool {
    let mut packs = 0;
    let mut pes = 0;
    for p in data.windows(12) {
        if p[..3] != [0, 0, 1] {
            continue;
        }
        match p[3] {
            // MPEG-1 与 MPEG-2 的 pack_start_code 之后，SCR 的标志位布局不同。
            0xba if (p[4] & 0xf1 == 0x21 && p[6] & 1 != 0 && p[8] & 1 != 0)
                || (p[4] & 0xc4 == 0x44 && p[6] & 4 != 0 && p[8] & 4 != 0 && p[9] & 1 != 0) =>
            {
                packs += 1
            }
            0xbd | 0xc0..=0xef => pes += 1,
            _ => {}
        }
    }
    packs >= 2 && pes >= 2
}

fn png(mut chunks: &[u8]) -> Option<&'static str> {
    let first = chunks.get(..25)?;
    if &first[..8] != b"\0\0\0\rIHDR" || first[8..12] == [0; 4] || first[12..16] == [0; 4] {
        return None;
    }
    while let Some(header) = chunks.get(..8) {
        let length = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
        if length > i32::MAX as usize {
            return None;
        }
        match &header[4..] {
            b"acTL" if length == 8 && chunks.get(8..12).is_some_and(|v| v != [0; 4]) => {
                return Some("apng");
            }
            b"IDAT" | b"IEND" => break,
            _ => {}
        }
        let Some(next) = chunks.get(length + 12..) else {
            break;
        };
        chunks = next;
    }
    Some("png_pipe")
}

fn detect(data: &[u8]) -> Option<&'static str> {
    if let Some(chunks) = data.strip_prefix(b"\x89PNG\r\n\x1a\n") {
        return if transport(data) {
            Some("mpegts")
        } else {
            png(chunks)
        };
    }
    if data.starts_with(b"\xff\xd8\xff") && data.len() > 4 && (0xc0..=0xfe).contains(&data[3]) {
        return Some("jpeg_pipe");
    }
    if data.len() >= 8 && matches!(&data[..4], b"II*\0" | b"MM\0*") {
        return Some("tiff_pipe");
    }
    if data.len() >= 80 && matches!(&data[..4], [0x1f, 7, 0, 0x3f | 0xbf]) {
        return Some("dv");
    }
    if program(data) {
        return Some("mpeg");
    }
    None
}

pub(super) fn inspect(file: &mut File, opts: &Options) -> io::Result<Option<Report>> {
    // 需要流信息、像素或轨道上限时交给完整解复用器校验，不能绕过限制。
    if opts.forced.is_some()
        || opts.stream.enabled()
        || opts.chapter.enabled()
        || opts.packet.enabled()
        || opts.frame.enabled()
        || opts.program.enabled()
        || opts.program_stream.enabled()
        || opts.count_packets
        || opts.count_frames
        || opts.access.has_pixel_limit()
        || opts.access.stream_cap() != crate::access::DEFAULT_MAX_STREAMS as usize
        || opts.format.entries.all
        || opts.format.tags.enabled()
        || !opts.format.entries.contains("format_name")
        || opts.format.entries.names.iter().any(|v| {
            !matches!(
                v.as_str(),
                "filename" | "format_name" | "format_long_name" | "size"
            )
        })
    {
        return Ok(None);
    }
    let size = file.metadata()?.len();
    let max = (crate::limits::memory_bytes() / 64)
        .min(128 << 10)
        .min(opts.access.alloc.unwrap_or(usize::MAX));
    let mut prefix = vec![0; size.min(max as u64) as usize];
    file.read_exact(&mut prefix)?;
    file.rewind()?;
    let Some(name) = detect(&prefix) else {
        return Ok(None);
    };
    opts.access.format(name)?;
    let mut row = Row::default();
    row.add("filename", opts.filename());
    row.add("format_name", name);
    row.add(
        "format_long_name",
        match name {
            "mpegts" => "MPEG-TS (MPEG-2 Transport Stream)",
            "mpeg" => "MPEG-PS (MPEG-2 Program Stream)",
            "dv" => "DV (Digital Video)",
            "apng" => "Animated Portable Network Graphics",
            "jpeg_pipe" => "piped jpeg sequence",
            "tiff_pipe" => "piped tiff sequence",
            _ => "piped png sequence",
        },
    );
    if !rff_io::is_pipe(&opts.filename()) {
        row.add("size", size.to_string());
    }
    row.finish(&opts.format, Map::new(), Map::new());
    Ok(Some(Report {
        format: Some(row),
        ..Default::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sync_requires_valid_repeated_headers() {
        let mut b = vec![0; 191 + 188 * 9];
        for packet in b[191..].as_chunks_mut::<188>().0 {
            packet[0] = 0x47;
        }
        assert!(!transport(&b));
        for packet in b[191..].as_chunks_mut::<188>().0 {
            packet[3] = 0x10;
        }
        assert!(transport(&b));
    }
    #[test]
    fn inspect_chunk_boundaries_only() {
        let mut b = b"\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\0\0\0\0".to_vec();
        b.extend_from_slice(b"\0\0\0\x04tEXtacTL\0\0\0\0");
        assert_eq!(png(&b), Some("png_pipe"));
        b.extend_from_slice(b"\0\0\0\x08acTL\0\0\0\x02\0\0\0\0\0\0\0\0");
        assert_eq!(png(&b), Some("apng"));
    }
}

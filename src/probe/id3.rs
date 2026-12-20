//! ID3v2 私有帧保存二进制负载。先验证同步安全整数和帧边界，再按原顺序输出各所有者。
use super::*;

fn number(bytes: &[u8], safe: bool) -> Option<usize> {
    let mut n = 0usize;
    for &b in bytes {
        if safe && b >= 128 {
            return None;
        }
        n = (n << if safe { 7 } else { 8 }) | usize::from(b);
    }
    Some(n)
}

fn frames(mut body: &[u8], version: u8, filter: &Fields) -> Vec<(String, String)> {
    use std::fmt::Write;
    let mut tags = Vec::new();
    while let Some(header) = body.get(..10) {
        let Some(len) = number(&header[4..8], version == 4) else {
            break;
        };
        let Some(end) = len.checked_add(10) else {
            break;
        };
        let Some(frame) = body.get(10..end) else {
            break;
        };
        body = &body[end..];
        if header[0] == 0 || tags.len() >= 1024 {
            break;
        }
        if &header[..4] != b"PRIV" || header[9] != 0 {
            continue;
        }
        let Some(n) = frame.iter().position(|&v| v == 0) else {
            continue;
        };
        let key = format!("id3v2_priv.{}", String::from_utf8_lossy(&frame[..n]));
        if !filter.contains(&key) || tags.iter().any(|(k, _)| k == &key) {
            continue;
        }
        let mut text = String::new();
        for &b in &frame[n + 1..] {
            if (32..127).contains(&b) && b != b'\\' {
                text.push(b as char);
            } else {
                let _ = write!(text, "\\x{b:02x}");
            }
        }
        tags.push((key, text));
    }
    tags
}

pub(super) fn private(
    file: &mut File,
    head: &[u8],
    opts: &Options,
) -> io::Result<Vec<(String, String)>> {
    let max = (crate::limits::memory_bytes() / 512)
        .min(1 << 20)
        .min(opts.access.alloc.unwrap_or(usize::MAX));
    if !opts.format.tags.enabled()
        || head.len() < 10
        || !head.starts_with(b"ID3")
        || !matches!(head[3], 3 | 4)
        || head[5] & 0xc0 != 0
    {
        return Ok(Vec::new());
    }
    let Some(len) = number(&head[6..10], true).filter(|&n| n <= max) else {
        return Ok(Vec::new());
    };
    let mut body = Vec::new();
    file.seek(io::SeekFrom::Start(10))?;
    file.take(len as u64).read_to_end(&mut body)?;
    file.rewind()?;
    Ok(frames(&body, head[3], &opts.format.tags))
}

// MPEG 音频的 iTunSMPB 使用十六进制采样数，编码延时之外还需补上解码延时。
pub(super) fn itunes(head: &[u8]) -> Option<(u64, u64)> {
    let tag = head.get(..id3_len(head)?.min(head.len()))?;
    let key = b"iTunSMPB\0";
    let pos = tag.windows(key.len()).position(|v| v == key)? + key.len();
    let mut parts = std::str::from_utf8(tag.get(pos..pos + 44)?)
        .ok()?
        .split_ascii_whitespace();
    let skip = u64::from(mp3_padding(head)?);
    let n = u64::from_str_radix(parts.nth(3)?, 16).ok()?;
    (n > 0 && n <= i64::MAX as u64 / 14_112_000).then_some((skip, n))
}

// ID3v2.2 使用三字节标识和三字节长度，COMM 的语言和说明共同构成键名。
fn legacy(mut body: &[u8], filter: &Fields) -> Vec<(String, String)> {
    let mut tags = Vec::new();
    while let Some((hdr, rest)) = body.split_at_checked(6) {
        if hdr[0] == 0 || tags.len() >= 1024 {
            break;
        }
        let Some((frame, tail)) = rest.split_at_checked(number(&hdr[3..], false).unwrap_or(0))
        else {
            break;
        };
        body = tail;
        let Some((&encoding, data)) = frame.split_first() else {
            continue;
        };
        if encoding != 0 {
            continue;
        }
        let (key, text) = match &hdr[..3] {
            b"TT2" => ("title".to_string(), data),
            b"TEN" => ("encoded_by".to_string(), data),
            b"TAL" => ("album".to_string(), data),
            b"TP1" => ("artist".to_string(), data),
            b"COM" if data.len() >= 4 => {
                let lang = String::from_utf8_lossy(&data[..3]);
                let Some(n) = data[3..].iter().position(|&v| v == 0) else {
                    continue;
                };
                let desc = String::from_utf8_lossy(&data[3..3 + n]);
                (format!("comment-{desc}-{lang}"), &data[4 + n..])
            }
            _ => continue,
        };
        if filter.contains(&key) {
            tags.push((
                key,
                text.iter()
                    .copied()
                    .take_while(|&v| v != 0)
                    .map(char::from)
                    .collect(),
            ));
        }
    }
    tags
}

fn encoder(frame: &[u8], h: &rff_codec_mp3::rusty_mp3::header::FrameHeader) -> Option<String> {
    let tag =
        frame.get(4 + 2 * usize::from(h.crc_protected) + h.side_info_len()..h.frame_size())?;
    if !matches!(tag.get(..4), Some(b"Xing" | b"Info")) {
        return None;
    }
    let flags = u32::from_be_bytes(tag.get(4..8)?.try_into().ok()?);
    let offset = 8
        + 4 * usize::from(flags & 1 != 0)
        + 4 * usize::from(flags & 2 != 0)
        + 100 * usize::from(flags & 4 != 0)
        + 4 * usize::from(flags & 8 != 0);
    let name = tag.get(offset..offset + 9)?;
    if !matches!(name.get(..4), Some(b"LAME" | b"Lavc" | b"Lavf")) {
        return None;
    }
    Some(
        std::str::from_utf8(name)
            .ok()?
            .trim_end_matches('\0')
            .to_owned(),
    )
}

pub(super) fn mp3(head: &[u8], report: &mut Report, opts: &Options, len: u64) {
    use rff_codec_mp3::rusty_mp3::header::FrameHeader;
    let Some(offset) = id3_len(head) else { return };
    let Some(mut data) = head.get(offset..) else {
        return;
    };
    let mut frames = 0;
    let mut header = None;
    while let Some(h) = data
        .get(..4)
        .and_then(|v| FrameHeader::parse(v.try_into().ok()?).ok())
    {
        let n = h.frame_size();
        if n == 0 {
            break;
        }
        frames += 1;
        header.get_or_insert(h);
        if frames >= 7 || n > data.len() {
            break;
        }
        data = &data[n..];
    }
    let Some(h) = header else { return };
    if frames < 2 {
        return;
    }
    let rate = u64::from(h.sample_rate);
    if rate == 0 {
        return;
    }
    let gap = itunes(head);
    let scale = 14_112_000 / rate;
    let fix = |row: &mut Row, is_stream: bool| {
        for (k, v) in &mut row.0 {
            if is_stream && *k == "bit_rate" && v.is_null() {
                *v = json!((u64::from(h.bitrate_kbps) * 1000).to_string());
            }
            if let Some((skip, n)) = gap {
                let duration = n as f64 / rate as f64;
                match *k {
                    "start_pts" => *v = json!(skip * scale),
                    "start_time" => *v = json!(format!("{:.6}", skip as f64 / rate as f64)),
                    "duration_ts" => *v = json!(n * scale),
                    "duration" => *v = json!(format!("{duration:.6}")),
                    "initial_padding" => *v = json!(skip),
                    "bit_rate" if !is_stream => *v = json!(super::rate(len, duration)),
                    _ => {}
                }
            }
        }
    };
    if let Some(row) = report.streams.first_mut() {
        fix(row, true);
        if opts.stream.tags.contains("encoder")
            && let Some(name) = encoder(&head[offset..], &h)
        {
            add_tag(row, "encoder", &name, opts);
        }
    }
    if let Some(row) = &mut report.format {
        fix(row, false);
        if opts.format.entries.contains("probe_score") && frames >= 7 {
            let pos = row
                .0
                .iter()
                .position(|(k, _)| *k == "tags")
                .unwrap_or(row.0.len());
            row.0.insert(
                pos,
                (
                    "probe_score",
                    json!(if opts.forced.is_some() { 0 } else { 52 }),
                ),
            );
        }
        if head.starts_with(b"ID3\x02") && offset >= 10 {
            let tags = legacy(&head[10..offset], &opts.format.tags);
            // 旧版读取器会将所有带说明的 COM 合并成一个 comment，移除这些重复的原始键。
            for (k, v) in &mut row.0 {
                if *k == "tags"
                    && let Some(map) = v.as_object_mut()
                {
                    for (key, _) in &tags {
                        match key.as_str() {
                            "encoded_by" => {
                                map.remove("TEN");
                            }
                            s if s.starts_with("comment-") => {
                                map.remove("comment");
                            }
                            _ => {}
                        }
                    }
                }
            }
            for (k, v) in tags {
                if !row
                    .0
                    .iter()
                    .any(|(key, obj)| *key == "tags" && obj.get(&k).is_some())
                {
                    add_tag(row, &k, &v, opts);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_owner_payload_is_escaped_and_bounded() {
        let filter = Fields {
            all: true,
            ..Default::default()
        };
        let data = b"PRIV\0\0\0\x06\0\0k\0A\x01\\\xff";
        assert_eq!(
            frames(data, 4, &filter),
            [("id3v2_priv.k".into(), "A\\x01\\x5c\\xff".into())]
        );
        assert!(frames(&data[..data.len() - 1], 4, &filter).is_empty());
        assert_eq!(number(&[0, 0, 1, 1], true), Some(129));
        assert_eq!(number(&[0, 0, 1, 128], true), None);
    }
}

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

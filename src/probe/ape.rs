//! APEv2 标签是有序键值，不能将其 Artist、Year 等原始键名规范化。
//! 从文件末尾读取经大小校验的标签区，不根据音频数据中的字符串猜测偏移。
use super::*;

fn word(data: &[u8]) -> u32 {
    u32::from_le_bytes([data[0], data[1], data[2], data[3]])
}

fn entries(mut data: &[u8], count: u32, fields: &Fields) -> Option<Vec<(String, String)>> {
    if count > 4096 {
        return None;
    }
    let mut tags = Vec::new();
    for _ in 0..count {
        let header = data.get(..8)?;
        let n = word(header) as usize;
        let flags = word(&header[4..]);
        data = &data[8..];
        let end = data.iter().take(256).position(|&v| v == 0)?;
        let key = std::str::from_utf8(&data[..end]).ok()?;
        if key.is_empty() || !key.bytes().all(|b| (32..=126).contains(&b) && b != b'=') {
            return None;
        }
        data = &data[end + 1..];
        let value = data.get(..n)?;
        if flags & 6 == 0 && fields.contains(key) {
            tags.push((key.to_owned(), String::from_utf8_lossy(value).into_owned()));
        }
        data = &data[n..];
    }
    Some(tags)
}

pub(super) fn read(
    file: &mut File,
    len: u64,
    opts: &Options,
) -> io::Result<Option<Vec<(String, String)>>> {
    if len < 32 || !opts.format.tags.enabled() {
        return Ok(None);
    }
    let mut footer = [0; 32];
    file.seek(io::SeekFrom::End(-32))?;
    file.read_exact(&mut footer)?;
    file.rewind()?;
    let n = word(&footer[12..]) as usize;
    if &footer[..8] != b"APETAGEX" || word(&footer[8..]) != 2000 || n < 32 || n as u64 > len {
        return Ok(None);
    }
    let max = (crate::limits::memory_bytes() / 128)
        .min(4 << 20)
        .min(opts.access.alloc.unwrap_or(usize::MAX));
    if n > max {
        return Err(io::ErrorKind::OutOfMemory.into());
    }
    let mut data = vec![0; n - 32];
    file.seek(io::SeekFrom::Start(len - n as u64))?;
    file.read_exact(&mut data)?;
    file.rewind()?;
    Ok(entries(&data, word(&footer[16..]), &opts.format.tags))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_length_overrun_and_skip_binary_items() {
        let fields = Fields {
            all: true,
            ..Default::default()
        };
        assert!(entries(b"\x02\0\0\0\0\0\0\0key\0x", 1, &fields).is_none());
        assert!(
            entries(b"\x01\0\0\0\x02\0\0\0key\0x", 1, &fields)
                .unwrap()
                .is_empty()
        );
    }
}

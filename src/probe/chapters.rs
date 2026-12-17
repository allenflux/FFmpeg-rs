//! RIFF 的 cue 点以采样为单位，Vorbis 章节以毫秒为单位。最后一段使用容器结束时间。
use super::*;
use symphonia::core::meta::{ChapterGroup, ChapterGroupItem};

fn rows(
    mut markers: Vec<(u32, u64)>,
    mut labels: BTreeMap<u32, String>,
    end: u64,
    rate: u32,
    opts: &Options,
) -> Vec<Row> {
    if rate == 0 {
        return Vec::new();
    }
    markers.sort_by_key(|item| item.1);
    let mut result = Vec::new();
    for (i, &(id, start)) in markers.iter().enumerate() {
        let end = markers.get(i + 1).map_or(end, |v| v.1);
        let mut row = Row::default();
        row.add("id", id);
        row.add("time_base", format!("1/{rate}"));
        row.add("start", start);
        row.add(
            "start_time",
            format!("{:.6}", start as f64 / f64::from(rate)),
        );
        row.add("end", end);
        row.add("end_time", format!("{:.6}", end as f64 / f64::from(rate)));
        let mut tags = Map::new();
        if opts.chapter.tags.contains("title")
            && let Some(text) = labels.remove(&id)
        {
            tags.insert("title".into(), text.into());
        }
        row.finish(&opts.chapter, tags, Map::new());
        result.push(row);
    }
    result
}

pub(super) fn vorbis(group: &ChapterGroup, duration: f64, opts: &Options) -> io::Result<Vec<Row>> {
    if group.items.len() > (crate::limits::memory_bytes() / 65536).min(4096) {
        return Err(io::ErrorKind::OutOfMemory.into());
    }
    let mut labels = BTreeMap::new();
    let mut markers = Vec::new();
    for (i, item) in group.items.iter().enumerate() {
        if let ChapterGroupItem::Chapter(chapter) = item
            && let Ok(start) = u64::try_from(chapter.start_time.as_millis())
        {
            let id = (i + 1) as u32;
            markers.push((id, start));
            for tag in &chapter.tags {
                if let Some(StandardTag::ChapterTitle(title)) = &tag.std {
                    labels.insert(id, title.as_ref().to_owned());
                }
            }
        }
    }
    Ok(rows(
        markers,
        labels,
        (duration * 1000.).round() as u64,
        1000,
        opts,
    ))
}

fn word(d: &[u8]) -> u32 {
    u32::from_le_bytes([d[0], d[1], d[2], d[3]])
}

pub(super) fn wave(file: &mut File, len: u64, opts: &Options) -> io::Result<Vec<Row>> {
    let mut markers = Vec::new();
    let mut labels = BTreeMap::new();
    let (mut offset, mut rate, mut stride, mut bytes) = (12u64, 0, 0, 0);
    let mut budget = (crate::limits::memory_bytes() / 64)
        .min(2 << 20)
        .min(opts.access.alloc.unwrap_or(usize::MAX));
    let mut head = [0; 16];
    for _ in 0..4096 {
        if len.saturating_sub(offset) < 8 {
            break;
        }
        file.seek(io::SeekFrom::Start(offset))?;
        file.read_exact(&mut head[..8])?;
        let n = word(&head[4..]) as usize;
        offset += 8;
        if n as u64 > len - offset {
            break;
        }
        match &head[..4] {
            b"fmt " if n >= 16 => {
                file.read_exact(&mut head)?;
                if matches!(u16::from_le_bytes([head[0], head[1]]), 1 | 3 | 0xfffe) {
                    rate = word(&head[4..]);
                    stride = u16::from_le_bytes([head[12], head[13]]);
                }
            }
            b"data" => bytes = n as u64,
            b"cue " if n >= 4 => {
                file.read_exact(&mut head[..4])?;
                let count = word(&head) as usize;
                if count > (n - 4) / 24 {
                    break;
                }
                budget = budget
                    .checked_sub(count * 1024)
                    .ok_or(io::ErrorKind::OutOfMemory)?;
                let mut entry = [0; 24];
                for _ in 0..count {
                    file.read_exact(&mut entry)?;
                    markers.push((word(&entry), u64::from(word(&entry[20..]))));
                }
            }
            b"LIST" | b"list" if n >= 4 => {
                file.read_exact(&mut head[..4])?;
                if &head[..4] == b"adtl" {
                    budget = budget.checked_sub(n).ok_or(io::ErrorKind::OutOfMemory)?;
                    let mut block = vec![0; n - 4];
                    file.read_exact(&mut block)?;
                    let mut rest = block.as_slice();
                    while rest.len() >= 8 {
                        let size = word(&rest[4..]) as usize;
                        let Some(data) = rest.get(8..8 + size) else {
                            break;
                        };
                        if &rest[..4] == b"labl" && size >= 4 {
                            budget = budget.checked_sub(128).ok_or(io::ErrorKind::OutOfMemory)?;
                            let label = String::from_utf8_lossy(&data[4..]);
                            labels.insert(word(data), label.trim_end_matches('\0').to_string());
                        }
                        let Some(next) = rest.get(8 + size + (size & 1)..) else {
                            break;
                        };
                        rest = next;
                    }
                }
            }
            _ => {}
        }
        offset += (n + (n & 1)) as u64;
    }
    file.rewind()?;
    Ok(rows(
        markers,
        labels,
        bytes.checked_div(u64::from(stride)).unwrap_or(0),
        rate,
        opts,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cue_offsets_keep_sample_precision() {
        let mut opts = Options::default();
        opts.chapter.show_all();
        let out = rows(
            vec![(2, 44100), (1, 22050)],
            BTreeMap::new(),
            88200,
            44100,
            &opts,
        );
        let mut iter = out.into_iter();
        assert_eq!(iter.next().unwrap().into_json()["end_time"], "1.000000");
        assert_eq!(iter.next().unwrap().into_json()["end"], 88200);
    }
}

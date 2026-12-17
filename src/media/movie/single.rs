//! 只有一帧时没有第二个 DTS 可推导解码间隔，通用 MP4 写入器会省掉 ctts。
//! 本模块仅处理我们刚刚写出的临时文件，覆盖前逐项验证样本表，绝不修改输入。
use super::*;
use std::io::SeekFrom;

#[derive(Clone, Copy)]
struct Region {
    header: u64,
    start: u64,
    end: u64,
}

impl Region {
    fn child(self, file: &mut &File, name: &[u8; 4], mut index: usize) -> Result<Self> {
        let mut pos = self.start;
        while self.end.saturating_sub(pos) >= 8 {
            file.seek(SeekFrom::Start(pos))?;
            let mut header = [0u8; 8];
            file.read_exact(&mut header)?;
            let mut size = u64::from(u32::from_be_bytes(header[..4].try_into()?));
            let mut data = pos + 8;
            if size == 1 && self.end - data >= 8 {
                let mut wide = [0u8; 8];
                file.read_exact(&mut wide)?;
                size = u64::from_be_bytes(wide);
                data += 8;
            }
            if size < data - pos || size > self.end - pos {
                return Err("MP4 样本表范围无效".into());
            }
            let end = pos + size;
            if &header[4..] == name {
                if index == 0 {
                    return Ok(Self {
                        header: pos,
                        start: data,
                        end,
                    });
                }
                index -= 1;
            }
            pos = end;
        }
        Err("缺少 MP4 样本表".into())
    }
}

// -fs 可能在第一包之前达到阈值。上游不为没有样本的流发布 trak。
// 仅改成等长的 free，不移动其他轨道、章节或媒体数据。
pub(in crate::media) fn omit_empty(mut file: &File, channels: &[Channel]) -> Result<()> {
    let root = Region {
        header: 0,
        start: 0,
        end: file.metadata()?.len(),
    };
    let movie = root.child(&mut file, b"moov", 0)?;
    for ch in channels.iter().rev().filter(|ch| ch.written == 0) {
        let track = movie.child(&mut file, b"trak", ch.output.index)?;
        file.seek(SeekFrom::Start(track.header + 4))?;
        file.write_all(b"free")?;
    }
    Ok(())
}

pub(super) fn write(mut file: &File, track: usize, offset: u32) -> Result<()> {
    let root = Region {
        header: 0,
        start: 0,
        end: file.metadata()?.len(),
    };
    let table = root
        .child(&mut file, b"moov", 0)?
        .child(&mut file, b"trak", track)?
        .child(&mut file, b"mdia", 0)?
        .child(&mut file, b"minf", 0)?
        .child(&mut file, b"stbl", 0)?;
    let size = table.child(&mut file, b"stsz", 0)?;
    let sync = table.child(&mut file, b"stss", 0)?;
    let start = size.start - 8;
    let len = usize::try_from(sync.end.checked_sub(start).ok_or("样本表顺序错误")?)?;
    // 单帧同步表 stss 可以省略，单帧的 stsz 可以用定长写法减少 4 字节。
    // 两项正好释放一个 ctts 所需的 24 字节，不改变其他任何块的位置。
    if !matches!(len, 64 | 68) || size.end - size.start != 16 || sync.end - sync.start != 12 {
        return Err("单帧 MP4 样本表结构不符".into());
    }
    let mut buf = [0u8; 68];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut buf[..len])?;
    let chunk = &buf[24..len - 20];
    if buf[8..16] != [0; 8]
        || buf[16..20] != 1u32.to_be_bytes()
        || buf[20..24] == [0; 4]
        || buf[len - 8..len - 4] != 1u32.to_be_bytes()
        || buf[len - 4..len] != 1u32.to_be_bytes()
        || chunk[..4] != (chunk.len() as u32).to_be_bytes()
        || &chunk[4..8] != if len == 64 { b"stco" } else { b"co64" }
        || chunk[12..16] != 1u32.to_be_bytes()
    {
        return Err("单帧 MP4 样本尺寸或同步标记不符".into());
    }
    buf.copy_within(24..len - 20, 44);
    buf.copy_within(20..24, 36);
    buf[24..36].copy_from_slice(b"\0\0\0\x14stsz\0\0\0\0");
    buf[40..44].copy_from_slice(&1u32.to_be_bytes());
    buf[..20].copy_from_slice(b"\0\0\0\x18ctts\0\0\0\0\0\0\0\x01\0\0\0\x01");
    buf[20..24].copy_from_slice(&offset.to_be_bytes());
    file.seek(SeekFrom::Start(start))?;
    file.write_all(&buf[..len])?;
    Ok(())
}

//! FLV 优先读取 onMetaData 的时长。若封装器没有写元数据，依据尾部
//! PreviousTagSize 反向定位最后一个有效媒体标签，与原版的时间戳回退一致。
use super::*;
use std::io::SeekFrom;

#[derive(Default)]
pub(super) struct Metadata {
    pub duration: Option<f64>,
    pub fps: Option<f64>,
    pub audio: Option<i64>,
    pub video: Option<i64>,
}

fn timestamp(head: &[u8; 11]) -> i64 {
    i64::from(u32::from_be_bytes([head[7], head[4], head[5], head[6]]))
}
fn length(head: &[u8; 11]) -> u64 {
    u64::from(u32::from_be_bytes([0, head[1], head[2], head[3]]))
}
fn number(data: &[u8], key: &[u8]) -> Option<f64> {
    if !data.starts_with(b"\x02\0\x0aonMetaData") {
        return None;
    }
    let at = data.windows(key.len()).position(|s| s == key)? + key.len();
    let d = f64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?);
    (d.is_finite() && d > 0. && d < i64::MAX as f64 / 1e6).then_some(d)
}

impl Metadata {
    pub fn read(file: &mut (impl Read + Seek), size: u64) -> io::Result<Self> {
        file.rewind()?;
        let mut header = [0u8; 9];
        file.read_exact(&mut header)?;
        let mut pos = u64::from(u32::from_be_bytes([
            header[5], header[6], header[7], header[8],
        ])) + 4;
        let mut result = Self::default();
        let mut head = [0; 11];
        for _ in 0..128 {
            if pos + 11 > size {
                break;
            }
            file.seek(SeekFrom::Start(pos))?;
            file.read_exact(&mut head)?;
            let n = length(&head);
            if n > size - pos - 11 {
                return Err(invalid("FLV 标签长度超出文件范围"));
            }
            let ts = timestamp(&head);
            match head[0] {
                18 if result.duration.is_none() => {
                    let mut data = vec![0; n.min(64 << 10) as usize];
                    file.read_exact(&mut data)?;
                    result.duration = number(&data, b"\0\x08duration\0");
                    result.fps = number(&data, b"\0\x09framerate\0");
                }
                8 | 9 if n >= 2 => {
                    let mut payload = [0u8; 5];
                    let bytes = n.min(5) as usize;
                    file.read_exact(&mut payload[..bytes])?;
                    if head[0] == 8 && (payload[0] >> 4 != 10 || payload[1] == 1) {
                        result.audio.get_or_insert(ts);
                    }
                    if head[0] == 9 && payload[0] & 15 == 7 && payload[1] == 1 && n >= 5 {
                        // AVC 的合成偏移是有符号 24 位整数。
                        let cts = i32::from_be_bytes([payload[2], payload[3], payload[4], 0]) >> 8;
                        result.video.get_or_insert(ts + i64::from(cts));
                    }
                }
                _ => {}
            }
            pos += 15 + n;
            if (header[4] & 1 == 0 || result.video.is_some())
                && (header[4] & 4 == 0 || result.audio.is_some())
            {
                break;
            }
        }
        let mut end = size;
        for _ in 0..64 {
            if result.duration.is_some() || end < 15 {
                break;
            }
            file.seek(SeekFrom::Start(end - 4))?;
            let mut previous = [0; 4];
            file.read_exact(&mut previous)?;
            let n = u64::from(u32::from_be_bytes(previous));
            if n < 11 || n > end - 4 {
                break;
            }
            end -= 4 + n;
            file.seek(SeekFrom::Start(end))?;
            file.read_exact(&mut head)?;
            if length(&head) + 11 != n {
                break;
            }
            let ts = timestamp(&head);
            if matches!(head[0], 8 | 9) && ts > 0 {
                result.duration = Some(ts as f64 / 1000.);
            }
        }
        Ok(result)
    }

    pub fn enrich(&self, s: &mut Stream) {
        if s.codec_id == CodecId::Aac
            && let [first, second, ..] = s.extradata[..]
        {
            let rates = [
                96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
                7350,
            ];
            let idx = ((first & 7) << 1) | (second >> 7);
            let channels = (second >> 3) & 15;
            if let Some(&rate) = rates.get(idx as usize) {
                s.sample_rate = rate;
            }
            if (1..=7).contains(&channels) {
                s.channels = if channels == 7 {
                    8
                } else {
                    u16::from(channels)
                };
            }
        }
    }
}

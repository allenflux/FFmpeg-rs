// SPDX-License-Identifier: LGPL-2.1-or-later
//! H.264 软解的显示队列。上层每投递一个访问单元，就按 SPS 的重排深度释放一张图。
//! 解码帧的 PTS 来自其自身的包，pkt_dts 来自促使该帧出队的包。排空时没有后者。
use super::*;

pub(super) struct Avc {
    decoder: rusty_h264_decoder::Decoder,
    high10: Option<Box<crate::video::avc::Avc>>,
    delay: usize,
    sequence: u64,
    pictures: Vec<((u64, i32), Picture)>,
    ready: Option<Picture>,
}

impl Avc {
    pub(super) fn new(delay: i32) -> Self {
        Self {
            decoder: rusty_h264_decoder::Decoder::new(),
            high10: None,
            delay: delay.clamp(0, 16) as usize,
            sequence: 0,
            pictures: Vec::new(),
            ready: None,
        }
    }

    pub(super) fn send(&mut self, data: &[u8], packet: &Packet) -> Result<(), i32> {
        let mut pict_type = 0;
        let mut idr = false;
        let mut messages = Vec::new();
        let mut budget = crate::limits::memory_bytes() / 256;
        let nals = avc::split_annexb(data);
        if nals.iter().any(|n| n[0] & 31 == 7) {
            let mut params = Parameters::empty();
            if headers::avc_info(data, &mut params).is_some() {
                self.delay = params.video_delay.clamp(0, 16) as usize;
                if params.format == 62 && self.high10.is_none() {
                    if self.sequence != 0 || !self.pictures.is_empty() {
                        return Err(ENOSYS);
                    }
                    let desc = crate::video::avc::inspect(data)
                        .map_err(media_error)?
                        .ok_or(INVALID)?;
                    self.high10 = Some(Box::new(crate::video::avc::Avc::from_description(desc)));
                }
            }
        }
        for nal in nals {
            match nal[0] & 31 {
                1 | 5 if pict_type == 0 => {
                    pict_type = headers::slice_type(nal).unwrap_or(0);
                    idr = nal[0] & 31 == 5;
                }
                6 => sei(&nal[1..], &mut messages, &mut budget)?,
                _ => (),
            }
        }
        let pts = (packet.pts != NOPTS).then_some(packet.pts);
        let (video, poc, reset) = if let Some(decoder) = &mut self.high10 {
            decoder.decode_progressive(data, pts).map_err(media_error)?
        } else {
            let picture = match catch_unwind(AssertUnwindSafe(|| self.decoder.decode(data))) {
                Ok(Ok(frame)) => frame,
                Ok(Err(rusty_h264_decoder::DecodeError::Unsupported(_))) => return Err(ENOSYS),
                Ok(Err(_)) => return Err(INVALID),
                Err(_) => {
                    // 异常输入不能让后续调用沿用可能未完成更新的参考表。
                    *self = Self::new(0);
                    return Err(INVALID);
                }
            };
            let Some(decoded) = picture else {
                return Ok(());
            };

            let video = VideoFrame {
                width: decoded.width as u32,
                height: decoded.height as u32,
                format: PixelFormat::Yuv420p,
                planes: vec![decoded.y, decoded.u, decoded.v],
                strides: vec![decoded.width, decoded.width / 2, decoded.width / 2],
                pts,
            };

            (video, self.decoder.last_poc(), idr)
        };
        if reset {
            self.sequence = self.sequence.saturating_add(1);
        }
        let output = Picture {
            video,
            time: Timing {
                pts: packet.pts,
                dts: NOPTS,
                duration: packet.duration,
                key: idr || packet.flags & 1 != 0,
            },
            pict_type,
            discard: packet.flags & 4 != 0,
            messages,
        };
        // IDR 重置 POC。序列号保证前一组尚未输出的 B 帧先于下一组 IDR。
        let key = (self.sequence, poc);
        let position = self.pictures.partition_point(|(k, _)| *k <= key);
        self.pictures.try_reserve(1).map_err(|_| ENOMEM)?;
        self.pictures.insert(position, (key, output));
        if self.pictures.len() > self.delay {
            let mut output = self.pictures.remove(0).1;
            output.time.dts = packet.dts;
            if !output.discard {
                self.ready = Some(output);
            }
        }
        Ok(())
    }

    pub(super) fn receive(&mut self, drain: bool) -> Result<Picture, i32> {
        if let Some(f) = self.ready.take() {
            return Ok(f);
        }
        if !drain {
            return Err(AGAIN);
        }
        while !self.pictures.is_empty() {
            let f = self.pictures.remove(0).1;
            if !f.discard {
                return Ok(f);
            }
        }
        Err(EOF)
    }
}

// SEI 的类型和长度均由任意个 0xff 扩展字节与一个尾字节组成。
fn field(src: &mut &[u8]) -> Option<usize> {
    let n = src.iter().position(|&b| b != 255)?;
    let value = n.checked_mul(255)?.checked_add(src[n].into())?;
    *src = &src[n + 1..];
    Some(value)
}

fn sei(nal: &[u8], messages: &mut Vec<Vec<u8>>, limit: &mut usize) -> Result<(), i32> {
    let mut rbsp = Vec::new();
    rbsp.try_reserve_exact(nal.len()).map_err(|_| ENOMEM)?;
    let mut zeros = 0;
    for &b in nal {
        if zeros == 2 && b == 3 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    let mut rest = rbsp.as_slice();
    while rest.len() > 1 {
        let Some(kind) = field(&mut rest) else { break };
        let Some(size) = field(&mut rest) else { break };
        let Some((msg, tail)) = rest.split_at_checked(size) else {
            break;
        };
        // user_data_unregistered 至少含一个 UUID。保留完整二进制内容，不做字符集转换。
        if kind == 5 && size >= 16 {
            if messages.len() >= 1024 {
                return Err(ENOMEM);
            }
            *limit = limit.checked_sub(size).ok_or(ENOMEM)?;
            messages.try_reserve(1).map_err(|_| ENOMEM)?;
            messages.push(msg.to_vec());
        }
        rest = tail;
    }
    Ok(())
}

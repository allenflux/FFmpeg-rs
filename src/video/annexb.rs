// SPDX-License-Identifier: LGPL-2.1-or-later
use super::*;
use rff_core::VideoFrame;
use rff_format::avc;

// 裸流没有容器提供的 PTS。B 帧在解码器内部按 POC 重排，
// 因此等到取出每幅可显示的图像时再生成时间戳，排空和双路合成也共用该逻辑。
pub(super) struct DisplayClock {
    decoder: Box<dyn Decoder>,
    hevc_format: Option<PixelFormat>,
    next: i64,
    step: i64,
    visible: (u32, u32),
    origin: Option<(u32, u32)>,
}

impl DisplayClock {
    pub(super) fn new(
        decoder: Box<dyn Decoder>,
        hevc_format: Option<PixelFormat>,
        visible: (u32, u32),
    ) -> Self {
        Self {
            decoder,
            hevc_format,
            visible,
            origin: None,
            next: 0,
            step: 1,
        }
    }
}
impl Decoder for DisplayClock {
    fn send_packet(&mut self, packet: &Packet) -> rff_core::Result<()> {
        if let Some(fmt) = self.hevc_format {
            let sequence = crate::avformat::decoder::check_hevc_sequence(&packet.data, true)
                .map_err(|_| Error::invalid("HEVC 参数损坏或超出限制"))?;
            if sequence.is_some_and(|(_, current)| current != fmt) {
                return Err(Error::invalid("不支持 HEVC 中途改变色度采样或位深"));
            }
        } else if let Some(nal) = avc::find_sps_annexb(&packet.data) {
            let s = crate::avformat::decoder::parse_sps(nal)
                .map_err(|_| Error::invalid("无效的 H.264 序列参数集"))?;
            let origin = (
                s.frame_crop_left * 2,
                s.frame_crop_top * s.crop_unit_y() as u32,
            );
            if (s.display_width() as u32, s.display_height() as u32) != self.visible
                || self.origin.is_some_and(|old| origin != old)
            {
                return Err(Error::invalid("不支持 H.264 中途改变裁剪窗口"));
            }
            self.origin = Some(origin);
        }
        self.step = packet.duration.max(1);
        self.decoder.send_packet(packet)
    }
    fn receive_frame(&mut self) -> rff_core::Result<Frame> {
        let mut frame = self.decoder.receive_frame()?;
        if let Frame::Video(v) = &mut frame {
            // RFF 以 16 位小端完整存储高位深样本，但将 12 位也标成 10 位。
            // 每个参数集都经过上方校验，按流的实际采样方式恢复格式。
            if let Some(fmt) = self.hevc_format {
                use PixelFormat::*;
                if matches!(
                    (v.format, fmt),
                    (Yuv420p10, Yuv420p12) | (Yuv422p10, Yuv422p12) | (Yuv444p10, Yuv444p12)
                ) {
                    v.format = fmt;
                } else if v.format != fmt {
                    return Err(Error::invalid("解码图像与 HEVC 序列格式不符"));
                }
            } else if let Some(origin) = self.origin {
                crop_origin(v, self.visible, origin)?;
            }
            v.pts = Some(self.next);
            self.next = self
                .next
                .checked_add(self.step)
                .ok_or_else(|| Error::invalid("显示时间戳溢出"))?;
        }
        Ok(frame)
    }
    fn flush(&mut self) {
        self.decoder.flush();
    }
}

// H.264 软件解码器已经去掉右、下边缘，左、上边缘需在显示时单独去除。
// 先核对实际尺寸，再在原平面内逐行前移，避免重复裁剪或再分配整幅图像。
fn crop_origin(
    frame: &mut VideoFrame,
    (w, h): (u32, u32),
    (left, top): (u32, u32),
) -> rff_core::Result<()> {
    if (frame.width, frame.height) == (w, h) {
        return Ok(());
    }
    if (frame.width, frame.height) != (w + left, h + top)
        || frame.format != PixelFormat::Yuv420p
        || frame.planes.len() != 3
        || frame.strides.len() != 3
    {
        return Err(Error::invalid("H.264 图像与裁剪窗口不符"));
    }
    for i in 0..3 {
        let divisor = if i == 0 { 1 } else { 2 };
        let [w, h, x, y] = [w, h, left, top].map(|n| (n / divisor) as usize);
        let stride = frame.strides[i];
        let plane = &mut frame.planes[i];
        if stride < w + x || plane.len() / stride < h + y {
            return Err(Error::invalid("H.264 裁剪超出解码平面"));
        }
        for row in 0..h {
            let start = (row + y) * stride + x;
            plane.copy_within(start..start + w, row * w);
        }
        plane.truncate(w * h);
        frame.strides[i] = w;
    }
    (frame.width, frame.height) = (w, h);
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_has_chroma_offsets_and_respects_padded_stride() {
        let mut frame = VideoFrame {
            width: 4,
            height: 4,
            strides: vec![6, 3, 3],
            planes: vec![(0..24).collect(), (30..36).collect(), (40..46).collect()],
            pts: Some(31),
            format: PixelFormat::Yuv420p,
        };
        let mut broken = frame.clone();
        broken.planes[1].truncate(3);
        assert!(crop_origin(&mut broken, (2, 2), (2, 2)).is_err());
        crop_origin(&mut frame, (2, 2), (2, 2)).unwrap();
        assert_eq!(frame.planes, [vec![14, 15, 20, 21], vec![34], vec![44]]);
        assert_eq!(frame.strides, [2, 1, 1]);
        assert_eq!(frame.pts, Some(31));
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later
//! 软件 H.264 裸流解码。按访问单元送包，交给同一个解码实例执行场配对、
//! 多参考图像预测及显示重排。每个包中的全部 SPS 均在送入解码器前检查。
use super::*;
use oxideav_core::{self as core, Decoder as _};
use oxideav_h264::{h264_decoder::H264CodecDecoder, nal, sps::Sps};
use rff_core::{Result as MediaResult, VideoFrame};
use std::panic::{AssertUnwindSafe, catch_unwind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Description {
    pub size: (u32, u32),
    pub format: PixelFormat,
    monochrome: bool,
}

fn description(sps: &Sps) -> MediaResult<Description> {
    let w = sps
        .pic_width_in_mbs()
        .checked_mul(16)
        .ok_or_else(|| Error::invalid("H.264 宽度溢出"))?;
    let h = sps
        .frame_height_in_mbs()
        .checked_mul(16)
        .ok_or_else(|| Error::invalid("H.264 高度溢出"))?;
    let size = sps.cropped_dimensions();
    if w > 16384
        || h > 16384
        || size.0 == 0
        || size.1 == 0
        || sps.max_num_ref_frames > 16
        || sps
            .vui
            .as_ref()
            .and_then(|v| v.bitstream_restriction.as_ref())
            .is_some_and(|r| r.max_num_reorder_frames > 16 || r.max_dec_frame_buffering > 16)
    {
        return Err(Error::invalid("H.264 编码尺寸、裁剪窗口或参考帧数量无效"));
    }
    // 参考缓冲、显示队列和当前图像同时存在，按未裁剪尺寸保守计入预算。
    let bytes_per_pixel = if sps.chroma_format_idc <= 1 { 128 } else { 224 };
    if u64::from(w) * u64::from(h) * bytes_per_pixel > limits::memory_bytes() as u64 {
        return Err(Error::invalid("H.264 解码参考帧超出内存预算"));
    }
    if sps.bit_depth_chroma_minus8 != sps.bit_depth_luma_minus8 {
        return Err(Error::invalid("暂不支持 H.264 亮度和色度位深不同"));
    }
    use PixelFormat::*;
    let format = match (sps.chroma_format_idc, sps.bit_depth_luma_minus8) {
        (0 | 1, 0) => Yuv420p,
        (1, 2) => Yuv420p10,
        (1, 4) => Yuv420p12,
        (2, 0) => Yuv422p,
        (2, 2) => Yuv422p10,
        (2, 4) => Yuv422p12,
        (3, 0) => Yuv444p,
        (3, 2) => Yuv444p10,
        (3, 4) => Yuv444p12,
        _ => return Err(Error::invalid("暂不支持该 H.264 采样或位深")),
    };
    Ok(Description {
        size,
        format,
        monochrome: sps.chroma_format_idc == 0,
    })
}

pub(crate) fn inspect(data: &[u8]) -> MediaResult<Option<Description>> {
    if data.len() > limits::memory_bytes() / 32
        || !(data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1]))
    {
        return Err(Error::invalid("H.264 包过大或起始码无效"));
    }
    let mut desc = None;
    let mut first = false;
    let max_headers = (limits::memory_bytes() / 65536).min(4096);
    for (idx, n) in nal::AnnexBSplitter::new(data).enumerate() {
        if n.is_empty() || n[0] & 128 != 0 || idx >= max_headers {
            return Err(Error::invalid("H.264 NAL 头或数量无效"));
        }
        match n[0] & 31 {
            7 | 8 if n.len() > 65535 => return Err(Error::invalid("H.264 参数集过大")),
            7 => {
                let s = catch_unwind(|| {
                    let n =
                        nal::parse_nal_unit(n).map_err(|_| Error::invalid("H.264 SPS NAL 损坏"))?;
                    let sps = Sps::parse(&n.rbsp).map_err(|_| Error::invalid("H.264 SPS 损坏"))?;
                    description(&sps)
                })
                .map_err(|_| Error::invalid("H.264 参数解析异常"))??;
                if desc.is_some_and(|old| old != s) {
                    return Err(Error::invalid("暂不支持一个包具有多种 H.264 图像格式"));
                }
                desc = Some(s);
            }
            1..=5 if n.len() < 2 => return Err(Error::invalid("H.264 切片缺少数据")),
            1 | 2 | 5 if n.get(1).is_some_and(|b| b & 128 != 0) => {
                if first {
                    return Err(Error::invalid("单包中包含多个 H.264 画面"));
                }
                first = true;
            }
            14 | 15 | 20 | 21 => return Err(Error::invalid("暂不支持 H.264 扩展层")),
            _ => {}
        }
    }
    Ok(desc)
}

pub(super) struct Avc {
    inner: Box<H264CodecDecoder>,
    desc: Description,
    headers: Box<oxideav_h264::decoder::Decoder>,
    next: i64,
    step: i64,
    drained: bool,
    flush_error: Option<Error>,
}

impl Avc {
    pub(super) fn new(input: &Stream) -> Result<Self> {
        let inner = Box::new(H264CodecDecoder::new(core::CodecId::new("h264")));
        Ok(Self {
            inner,
            headers: Box::new(oxideav_h264::decoder::Decoder::new()),
            desc: Description {
                monochrome: false,
                size: (input.width, input.height),
                format: input.pixel_format.ok_or("H.264 缺少像素格式")?,
            },
            next: 0,
            step: 1,
            drained: false,
            flush_error: None,
        })
    }

    // 仅依赖 first_mb_in_slice 不足以识别伪造的多图像包。先逐 NAL 解析
    // 场标志和图像编号，防止一次 send_packet 在后端积压任意数量的输出帧。
    fn check_headers(&mut self, data: &[u8]) -> MediaResult<()> {
        use oxideav_h264::decoder::Event;
        let mut key = None;
        for n in nal::AnnexBSplitter::new(data) {
            let kind = n[0] & 31;
            if !matches!(kind, 1 | 2 | 5 | 7 | 8) {
                continue;
            }
            let parsed = self
                .headers
                .process_nal(n)
                .map_err(|_| Error::invalid("H.264 图像头损坏"))?;
            match parsed {
                Event::PpsStored(id) => {
                    // 显式 FMO 映射会在解析每个片时复制，拒绝无法界定内存的组合。
                    if let Some(p) = self.headers.pps(id)
                        && matches!(
                            &p.slice_group_map,
                            Some(oxideav_h264::pps::SliceGroupMap::Explicit { .. })
                        )
                    {
                        return Err(Error::invalid("暂不支持显式 H.264 切片组映射"));
                    }
                }
                Event::Slice {
                    header: h,
                    nal_ref_idc,
                    sps,
                    ..
                }
                | Event::SliceDataPartitionA {
                    header: h,
                    nal_ref_idc,
                    sps,
                    ..
                } => {
                    let current = (
                        h.frame_num,
                        h.pic_parameter_set_id,
                        h.field_pic_flag,
                        h.bottom_field_flag,
                        h.idr_pic_id,
                        kind == 5,
                        nal_ref_idc != 0,
                        h.pic_order_cnt_lsb,
                        h.delta_pic_order_cnt_bottom,
                        h.delta_pic_order_cnt,
                    );
                    if key.is_some_and(|old| old != current)
                        || h.first_mb_in_slice >= sps.pic_size_in_mbs(h.field_pic_flag)
                    {
                        return Err(Error::invalid("H.264 切片跨越图像边界"));
                    }
                    key = Some(current);
                }
                _ => {}
            }
        }
        if key.is_none() {
            return Err(Error::invalid("H.264 包缺少图像切片"));
        }
        Ok(())
    }

    fn decode<T>(
        &mut self,
        action: impl FnOnce(&mut H264CodecDecoder) -> core::Result<T>,
    ) -> MediaResult<T> {
        let result = catch_unwind(AssertUnwindSafe(|| action(&mut self.inner)))
            .map_err(|_| Error::invalid("H.264 解码时发生异常"))?;
        if self.inner.decode_error_count() != 0 {
            return Err(Error::invalid("H.264 图像重建失败"));
        }
        result.map_err(|e| match e {
            core::Error::NeedMore => Error::Again,
            core::Error::Eof => Error::Eof,
            _ => Error::invalid(format!("H.264 解码失败：{e}")),
        })
    }
}

impl Decoder for Avc {
    fn send_packet(&mut self, packet: &Packet) -> MediaResult<()> {
        if let Some(d) = inspect(&packet.data)? {
            if d.format != self.desc.format || d.size != self.desc.size {
                return Err(Error::invalid("不支持 H.264 中途改变图像格式"));
            }
            self.desc.monochrome = d.monochrome;
        }
        catch_unwind(AssertUnwindSafe(|| self.check_headers(&packet.data)))
            .map_err(|_| Error::invalid("H.264 图像头解析异常"))??;
        self.step = packet.duration.max(1);
        let tb = core::TimeBase::new(packet.time_base.num.into(), packet.time_base.den.into());
        let mut buf = Vec::new();
        buf.try_reserve_exact(packet.data.len())
            .map_err(|_| Error::invalid("H.264 包分配失败"))?;
        buf.extend_from_slice(&packet.data);
        let source = core::Packet::new(0, tb, buf);
        self.decode(|decoder| decoder.send_packet(&source))
    }

    fn receive_frame(&mut self) -> MediaResult<Frame> {
        if let Some(err) = self.flush_error.take() {
            return Err(err);
        }
        let frame = self.decode(|decoder| decoder.receive_frame())?;
        let core::Frame::Video(mut v) = frame else {
            return Err(Error::invalid("H.264 输出图像参数变化"));
        };
        let (width, height) = self.desc.size;
        let format = self.desc.format;
        let mut strides = Vec::with_capacity(3);
        let mut planes = Vec::with_capacity(3);
        let (sw, sh) = match format {
            PixelFormat::Yuv420p | PixelFormat::Yuv420p10 | PixelFormat::Yuv420p12 => (2, 2),
            PixelFormat::Yuv422p | PixelFormat::Yuv422p10 | PixelFormat::Yuv422p12 => (2, 1),
            _ => (1, 1),
        };
        if self.desc.monochrome && v.planes.len() == 1 {
            // FFmpeg 将 8 位单色 H.264 扩展为 4:2:0，中性色度样本为 128。
            let stride = width.div_ceil(2) as usize;
            let samples = stride * height.div_ceil(2) as usize;
            for _ in 0..2 {
                let mut data = Vec::new();
                data.try_reserve_exact(samples)
                    .map_err(|_| Error::invalid("H.264 色度平面分配失败"))?;
                data.resize(samples, 128);
                v.planes.push(core::VideoPlane { stride, data });
            }
        }
        if v.planes.len() < 3 {
            return Err(Error::invalid("H.264 输出缺少平面"));
        }
        for (i, p) in v.planes.into_iter().take(3).enumerate() {
            let (w, h) = if i == 0 {
                (width, height)
            } else {
                (width.div_ceil(sw), height.div_ceil(sh))
            };
            if p.stride != w as usize * format.bytes_per_sample()
                || p.data.len() != p.stride * h as usize
            {
                return Err(Error::invalid("H.264 解码平面尺寸与序列不符"));
            }
            strides.push(p.stride);
            planes.push(p.data);
        }
        let pts = Some(self.next);
        self.next = self
            .next
            .checked_add(self.step)
            .ok_or_else(|| Error::invalid("显示时间戳溢出"))?;
        Ok(Frame::Video(VideoFrame {
            width,
            height,
            format,
            strides,
            planes,
            pts,
        }))
    }

    fn flush(&mut self) {
        if !self.drained {
            self.drained = true;
            self.flush_error = self.decode(|decoder| decoder.flush()).err();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 构造最简 Baseline 参数集，尺寸以宏块为单位，裁剪量以 4:2:0 色度样本为单位。
    fn sps(width: u32, height: u32, crop_right: u32, crop_bottom: u32) -> Vec<u8> {
        fn ue(n: u32) -> String {
            let bits = format!("{:b}", n + 1);
            format!("{}{bits}", "0".repeat(bits.len() - 1))
        }
        let mut bits = format!(
            "110110100{}{}1111{}1{}01",
            ue(width - 1),
            ue(height - 1),
            ue(crop_right),
            ue(crop_bottom)
        );
        while !bits.len().is_multiple_of(8) {
            bits.push('0');
        }
        let mut bytes = vec![0, 0, 0, 1, 0x67, 66, 0, 31];
        for chunk in bits.as_bytes().as_chunks::<8>().0 {
            bytes.push(chunk.iter().fold(0, |out, b| (out << 1) | (b & 1)));
        }
        bytes
    }

    #[test]
    fn annexb_budget_uses_coded_dimensions_before_crop() {
        let compact = sps(12, 9, 8, 0);
        let actual = inspect(&compact).unwrap().unwrap();
        assert_eq!(actual.size, (176, 144));
        assert_eq!(actual.format, PixelFormat::Yuv420p);
        assert!(inspect(&sps(1025, 1025, 8192, 8192)).is_err());
        assert!(inspect(&sps(12, 9, 96, 0)).is_err());
        for n in 5..compact.len() - 1 {
            assert!(inspect(&compact[..n]).is_err());
        }
    }

    #[test]
    fn annexb_invalid_or_repeated_slices_are_rejected() {
        for data in [
            vec![0, 0, 1, 0xe5, 128],
            vec![0, 0, 1, 0x65],
            vec![0, 0, 1, 0x67, 0, 0, 3],
            [0, 0, 1, 0x65, 0x80].repeat(2),
            [0, 0, 1, 0x09, 0xf0].repeat(4097),
        ] {
            assert!(inspect(&data).is_err());
        }
        let mut stream = Stream::new(0, CodecId::H264);
        stream.width = 176;
        stream.height = 144;
        stream.pixel_format = Some(PixelFormat::Yuv420p);
        let mut decoder = Avc::new(&stream).unwrap();
        let packet = Packet::from_data(0, vec![0, 0, 1, 0x65, 0x80, 0x80]);
        assert!(decoder.send_packet(&packet).is_err());
    }
}

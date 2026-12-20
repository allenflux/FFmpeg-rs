// SPDX-License-Identifier: LGPL-2.1-or-later
//! 软件 H.264 解码。按访问单元送包，交给同一个解码实例执行场配对、
//! 多参考图像预测及显示重排。每个包中的全部 SPS 均在送入解码器前检查。
mod compact;
mod progressive;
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

fn display_window(sps: &Sps, blocks: u64) -> (u32, u32) {
    // H.264 表 A-1。oxideav 解码器用级别上限作为显示队列深度的下限。
    let max_blocks = match sps.level_idc {
        9 | 10 => 396,
        11 if sps.constraint_set_flags & 8 != 0 => 396,
        11 => 900,
        12 | 13 | 20 => 2376,
        21 => 4752,
        22 | 30 => 8100,
        31 => 18000,
        32 => 20480,
        40 | 41 => 32768,
        42 => 34816,
        50 => 110400,
        51 | 52 => 184320,
        60..=62 => 696320,
        _ => 696320,
    };
    let delay = (max_blocks / blocks.max(1)).clamp(1, 16) as u32;
    if let Some(v) = sps
        .vui
        .as_ref()
        .and_then(|v| v.bitstream_restriction.as_ref())
    {
        let delay = delay.max(v.max_num_reorder_frames);
        (delay, delay.max(v.max_dec_frame_buffering))
    } else {
        (delay, delay)
    }
}

// 逐行 8 位 4:2:0 单路直通转码。按未裁剪宏块数计算，显示队列仍按未压缩大小计入预算。
fn transcode_bytes(sps: &Sps, blocks: u64, encoder: u64) -> u64 {
    let display = u64::from(display_window(sps, blocks).1);
    let refs = u64::from(sps.max_num_ref_frames.max(1));
    // 每宏块 384 字节像素，参考图像另留 192 字节给双向运动矢量及索引。
    // 切片重建包含可扩容的宏块数组、邻接表、32 位残差及分区预测。
    let decoding = 2 * size_of::<oxideav_h264::macroblock_layer::Macroblock>()
        + size_of::<oxideav_h264::mb_grid::MbInfo>()
        + 384 * 4
        + 2048;
    let live = 576 * (refs + 1) + 384 * (display + 1) + decoding as u64;
    // 为分配器、读写包及容器索引额外预留每宏块 4 KiB，最多 64 MiB。
    // 小图不能按大图的固定开销估算，否则 32/64 MiB 容器连缩略图也无法处理。
    blocks * live + encoder + (blocks * 4096).min(64 << 20)
}

fn description(sps: &Sps, encoder: Option<u64>) -> MediaResult<Description> {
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
    let pixels = u64::from(w) * u64::from(h);
    let required = match encoder {
        Some(bytes)
            if sps.frame_mbs_only_flag
                && sps.chroma_format_idc == 1
                && sps.bit_depth_luma_minus8 == 0 =>
        {
            transcode_bytes(sps, pixels / 256, bytes)
        }
        _ => pixels * bytes_per_pixel,
    };
    if required > limits::memory_bytes() as u64 {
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

pub(crate) fn parse_sequence(n: &[u8]) -> MediaResult<(Sps, Description)> {
    parse_checked(n, None)
}

fn parse_checked(n: &[u8], encoder: Option<u64>) -> MediaResult<(Sps, Description)> {
    if !(2..=65535).contains(&n.len()) || n[0] & 0x9f != 7 {
        return Err(Error::invalid("H.264 SPS NAL 无效"));
    }
    catch_unwind(|| {
        let n = nal::parse_nal_unit(n).map_err(|_| Error::invalid("H.264 SPS NAL 损坏"))?;
        let sps = Sps::parse(&n.rbsp).map_err(|_| Error::invalid("H.264 SPS 损坏"))?;
        let desc = description(&sps, encoder)?;
        Ok((sps, desc))
    })
    .map_err(|_| Error::invalid("H.264 参数解析异常"))?
}

pub(crate) fn inspect(data: &[u8]) -> MediaResult<Option<Description>> {
    inspect_checked(data, None)
}

fn inspect_checked(data: &[u8], encoder: Option<u64>) -> MediaResult<Option<Description>> {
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
                let (_, s) = parse_checked(n, encoder)?;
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

// libavcodec 的显示队列长度由 VUI 决定。底层解码器按级别上限延迟输出，
// 逐行图像在这里单独计算 POC，交给与 8 位解码相同的队列按包出帧。
#[derive(Default)]
struct Order {
    state: oxideav_h264::poc::PocState,
    reset: Option<i32>,
    current: Option<(i32, bool)>,
    frame_num: u32,
    window: (u32, u32),
}

impl Order {
    fn update(
        &mut self,
        s: &Sps,
        h: &oxideav_h264::slice_header::SliceHeader,
        idr: bool,
        reference: bool,
    ) -> MediaResult<()> {
        use oxideav_h264::{
            poc::{PocSlice, PocSps, derive_poc},
            slice_header::MmcoOp,
        };
        if h.field_pic_flag {
            return Err(Error::invalid("10 位 H.264 场图像暂不支持逐包输出"));
        }
        let params = PocSps {
            pic_order_cnt_type: s.pic_order_cnt_type,
            log2_max_frame_num_minus4: s.log2_max_frame_num_minus4,
            log2_max_pic_order_cnt_lsb_minus4: s.log2_max_pic_order_cnt_lsb_minus4,
            delta_pic_order_always_zero_flag: s.delta_pic_order_always_zero_flag,
            offset_for_non_ref_pic: s.offset_for_non_ref_pic,
            offset_for_top_to_bottom_field: s.offset_for_top_to_bottom_field,
            num_ref_frames_in_pic_order_cnt_cycle: s.num_ref_frames_in_pic_order_cnt_cycle,
            offset_for_ref_frame: s.offset_for_ref_frame.clone(),
            frame_mbs_only_flag: s.frame_mbs_only_flag,
        };
        let slice = PocSlice {
            is_reference: reference,
            is_idr: idr,
            frame_num: h.frame_num,
            field_pic_flag: h.field_pic_flag,
            bottom_field_flag: h.bottom_field_flag,
            pic_order_cnt_lsb: h.pic_order_cnt_lsb,
            delta_pic_order_cnt_bottom: h.delta_pic_order_cnt_bottom,
            delta_pic_order_cnt: h.delta_pic_order_cnt,
            prev_had_mmco5: self.reset.is_some(),
            prev_reference_top_foc_for_mmco5: self.reset.unwrap_or(0),
        };
        let order = derive_poc(&params, &slice, &mut self.state)
            .map_err(|_| Error::invalid("H.264 图像顺序号无效"))?;
        let mmco5 = h
            .dec_ref_pic_marking
            .as_ref()
            .and_then(|m| m.adaptive_marking.as_ref())
            .is_some_and(|ops| ops.contains(&MmcoOp::MarkAllUnused));
        if reference {
            self.reset = mmco5.then(|| {
                order
                    .top_field_order_cnt
                    .saturating_sub(order.pic_order_cnt)
            });
        }
        self.frame_num = h.frame_num;
        self.window = display_window(
            s,
            u64::from(s.pic_width_in_mbs()) * u64::from(s.frame_height_in_mbs()),
        );
        self.current = Some((if mmco5 { 0 } else { order.pic_order_cnt }, idr || mmco5));
        Ok(())
    }
}

pub(crate) struct Avc {
    inner: Box<H264CodecDecoder>,
    encoder_bytes: Option<u64>,
    desc: Description,
    headers: Box<oxideav_h264::decoder::Decoder>,
    prefix: Vec<u8>,
    generate_pts: bool,
    to_8bit: bool,
    order: Option<Order>,
    display: Option<compact::Display>,
    progressive: Option<Box<progressive::Decoder>>,
    next: i64,
    step: i64,
    drained: bool,
    flush_error: Option<Error>,
    pending: std::collections::VecDeque<VideoFrame>,
}

impl Avc {
    pub(crate) fn from_description(desc: Description) -> Self {
        let inner = Box::new(H264CodecDecoder::new(core::CodecId::new("h264")));
        Self {
            inner,
            encoder_bytes: None,
            headers: Box::new(oxideav_h264::decoder::Decoder::new()),
            desc,
            prefix: Vec::new(),
            generate_pts: false,
            to_8bit: false,
            order: None,
            display: None,
            progressive: None,
            next: 0,
            step: 1,
            drained: false,
            flush_error: None,
            pending: std::collections::VecDeque::new(),
        }
    }

    pub(super) fn new(input: &Stream) -> Result<Self> {
        let mut decoder = Self::from_description(Description {
            monochrome: false,
            size: (input.width, input.height),
            format: input.pixel_format.ok_or("H.264 缺少像素格式")?,
        });
        decoder.generate_pts = true;
        Ok(decoder)
    }

    // 容器解封装交付 Annex B 包。部分解封装器只在 avcC 中给出参数集。
    // 从 SPS 取得真实位深，防止把 10 位画面当成 8 位交给后续滤镜。
    pub(crate) fn container(input: &Stream, strict: bool) -> MediaResult<Option<Self>> {
        Self::transcode(input, strict, None)
    }

    pub(super) fn transcode(
        input: &Stream,
        strict: bool,
        encoder: Option<u64>,
    ) -> MediaResult<Option<Self>> {
        if input.codec_id != CodecId::H264 || input.extradata.is_empty() {
            return Ok(None);
        }
        let data = &input.extradata;
        if data.len() > limits::memory_bytes() / 32 {
            return Err(Error::invalid("H.264 参数集超过内存预算"));
        }
        let avcc;
        let prefix = if data[0] == 1 {
            avcc = rff_format::avc::parse_avcc(data).ok_or_else(|| Error::invalid("无效 avcC"))?;
            &avcc.headers_annexb
        } else {
            data
        };
        let Some(nal) =
            nal::AnnexBSplitter::new(prefix).find(|n| n.first().is_some_and(|v| v & 31 == 7))
        else {
            return Ok(None);
        };
        if !(2..=65535).contains(&nal.len()) {
            return Err(Error::invalid("H.264 参数集长度无效"));
        }
        // -xerror 必须能识别宏块重建错误和只包含 SEI 的残缺视频样本。
        // 使用会报告重建错误数的后端，避免普通解码器静默跳过坏包。
        if !strict && !matches!(rff_format::avc::sps_chroma_depth(nal), Some((1, 2, 2))) {
            return Ok(None);
        }
        let desc =
            inspect_checked(prefix, encoder)?.ok_or_else(|| Error::invalid("H.264 缺少参数集"))?;
        if !matches!(desc.format, PixelFormat::Yuv420p10 | PixelFormat::Yuv420p)
            || desc.size != (input.width, input.height)
        {
            return Err(Error::invalid("H.264 色度、位深或尺寸与容器声明不符"));
        }
        let mut decoder = Self::from_description(desc);
        decoder.encoder_bytes = encoder;
        // 只为大图、单路、严格检测、原尺寸的 8 位转码启用。原始帧与 ABI 保持原路径。
        if encoder.is_some()
            && strict
            && desc.format == PixelFormat::Yuv420p
            && u64::from(input.width) * u64::from(input.height) >= 4 << 20
        {
            decoder.display = Some(compact::Display::new());
            decoder.order = Some(Order::default());
            decoder.progressive = progressive::Decoder::new(prefix, desc.size);
        }
        decoder.prefix = prefix.clone();
        Ok(Some(decoder))
    }

    pub(super) fn format(&self) -> PixelFormat {
        self.desc.format
    }

    pub(super) fn output_8bit(mut self, enabled: bool) -> Self {
        self.to_8bit = enabled;
        self
    }

    pub(crate) fn decode_progressive(
        &mut self,
        data: &[u8],
        pts: Option<i64>,
    ) -> MediaResult<(VideoFrame, i32, bool)> {
        self.order.get_or_insert_with(Order::default);
        self.submit(data, pts, 1, Rational::new(1, 1))?;
        // 固定版本的 oxideav-h264 将显示缓冲与参考图像分开。
        // flush 只排空显示队列，reset 才会丢弃用于后续帧间预测的参考图像。
        self.decode(|decoder| decoder.flush())?;
        let Frame::Video(frame) = self.receive_frame()? else {
            return Err(Error::invalid("H.264 缺少图像"));
        };
        let (poc, reset) = self
            .order
            .as_mut()
            .and_then(|v| v.current.take())
            .ok_or_else(|| Error::invalid("H.264 缺少图像顺序号"))?;
        Ok((frame, poc, reset))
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
            // 这里仅读取切片头。长头重试完整的 NAL，重建时始终交付原始全包。
            // 参数集不能截短，否则会改变后续切片引用的解码状态。
            let parsed = if matches!(kind, 1 | 5) && n.len() > 4096 {
                self.headers
                    .process_nal(&n[..4096])
                    .or_else(|_| self.headers.process_nal(n))
            } else {
                self.headers.process_nal(n)
            }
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
                    if self.display.is_some() && !sps.frame_mbs_only_flag {
                        // 场配对仍交给后端；先排空切换前的逐行画面。
                        self.order = None;
                        if let Some(display) = &mut self.display {
                            display.flush();
                        }
                    }
                    if key.is_none()
                        && let Some(order) = &mut self.order
                    {
                        order.update(&sps, &h, kind == 5, nal_ref_idc != 0)?;
                    }
                    if key.is_none()
                        && nal_ref_idc != 0
                        && let Some(decoder) = self.progressive.as_mut()
                    {
                        decoder.reference(&sps, &h, kind == 5)?;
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
    fn reset_for_resize(&mut self, desc: Description) -> MediaResult<()> {
        self.decode(|decoder| decoder.flush())?;
        loop {
            match self.receive_inner() {
                Ok(Frame::Video(frame)) => self.pending.push_back(frame),
                Ok(_) => return Err(Error::invalid("H.264 解码未返回视频帧")),
                Err(Error::Again | Error::Eof) => break,
                Err(e) => return Err(e),
            }
        }
        *self.inner = H264CodecDecoder::new(core::CodecId::new("h264"));
        *self.headers = oxideav_h264::decoder::Decoder::new();
        self.order = self.order.as_ref().map(|_| Order::default());
        self.desc = desc;
        Ok(())
    }

    fn submit(
        &mut self,
        data: &[u8],
        pts: Option<i64>,
        duration: i64,
        time_base: Rational,
    ) -> MediaResult<()> {
        let mut buf = Vec::new();
        let size = data
            .len()
            .checked_add(self.prefix.len())
            .filter(|&n| n <= limits::memory_bytes() / 32)
            .ok_or_else(|| Error::invalid("H.264 包过大"))?;
        buf.try_reserve_exact(size + 6)
            .map_err(|_| Error::invalid("H.264 包分配失败"))?;
        buf.extend_from_slice(&self.prefix);
        buf.extend_from_slice(data);
        if let Some(d) = inspect_checked(&buf, self.encoder_bytes)? {
            if d.format != self.desc.format || (d.size != self.desc.size && self.display.is_some())
            {
                return Err(Error::invalid("不支持 H.264 中途改变图像格式"));
            }
            if d.size != self.desc.size {
                self.reset_for_resize(d)?;
            } else {
                self.desc.monochrome = d.monochrome;
            }
        }
        catch_unwind(AssertUnwindSafe(|| self.check_headers(&buf)))
            .map_err(|_| Error::invalid("H.264 图像头解析异常"))??;
        if let Some(decoder) = self.progressive.as_mut() {
            // 只在第一张独立图像开始使用快路径，避免缺少参考帧时错误地拼接解码状态。
            if let (Some(display), Some(order)) = (&mut self.display, &self.order)
                && decoder.accepts(&mut buf)?
            {
                let frame = decoder.picture(&buf, self.desc.size, pts)?;
                display.push(frame, order)?;
                self.prefix.clear();
                return Ok(());
            }
            self.progressive = None;
        }
        // 每个容器包已经检查为单个访问单元。显式给出边界，使本帧
        // 在当前送包时完成重建，避免推迟一次 receive_frame 和解码错误。
        if !self.generate_pts {
            buf.extend_from_slice(&[0, 0, 0, 1, 9, 0xf0]);
        }
        self.step = duration.max(1);
        let tb = core::TimeBase::new(time_base.num.into(), time_base.den.into());
        let mut source = core::Packet::new(0, tb, buf);
        source.pts = pts;
        self.decode(|decoder| decoder.send_packet(&source))?;
        self.prefix.clear();
        Ok(())
    }
}

impl Avc {
    fn receive_inner(&mut self) -> MediaResult<Frame> {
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
        // 裸流没有时间戳，只能按显示顺序派生。容器的 B 帧及可变帧率需保留原始 PTS。
        let pts = if self.generate_pts {
            let pts = Some(self.next);
            self.next = self
                .next
                .checked_add(self.step)
                .ok_or_else(|| Error::invalid("显示时间戳溢出"))?;
            pts
        } else {
            v.pts
        };
        let mut format = format;
        if self.to_8bit && format == PixelFormat::Yuv420p10 {
            // 解码器交付紧密存放的 16 位小端样本。按原版有序抖动规则
            // 就地收窄，逐平面重新起算，保持 10 位原始输出与公开接口不受影响。
            for (data, stride) in planes.iter_mut().zip(&mut strides) {
                *stride /= 2;
                for i in 0..data.len() / 2 {
                    let n = u16::from_le_bytes([data[i * 2], data[i * 2 + 1]]);
                    let bias = crate::convert::pixels::dither(i % *stride, i / *stride) >> 5;
                    data[i] = ((u32::from(n) + bias) >> 2).min(255) as u8;
                }
                data.truncate(data.len() / 2);
            }
            format = PixelFormat::Yuv420p;
        }
        Ok(Frame::Video(VideoFrame {
            width,
            height,
            format,
            strides,
            planes,
            pts,
        }))
    }
}

impl Decoder for Avc {
    fn send_packet(&mut self, packet: &Packet) -> MediaResult<()> {
        if !self.pending.is_empty() || self.display.as_ref().is_some_and(compact::Display::waiting)
        {
            return Err(Error::Again);
        }
        self.submit(&packet.data, packet.pts, packet.duration, packet.time_base)?;
        if self.progressive.is_none() && self.display.is_some() && self.order.is_some() {
            // 与逐包高位深解码一样，flush 只排空显示队列，保留后续解码所需的参考帧。
            self.decode(|decoder| decoder.flush())?;
            match self.receive_inner() {
                Ok(Frame::Video(frame)) => {
                    if let (Some(display), Some(order)) = (&mut self.display, &self.order) {
                        display.push(frame, order)?;
                    }
                }
                // 恢复点之前的图像会重建，但不会显示。
                Err(Error::Again | Error::Eof) => {}
                Err(e) => return Err(e),
                _ => return Err(Error::invalid("H.264 解码未返回视频帧")),
            }
        }
        Ok(())
    }

    fn receive_frame(&mut self) -> MediaResult<Frame> {
        if let Some(frame) = self.pending.pop_front() {
            return Ok(Frame::Video(frame));
        }
        if let Some(error) = self.flush_error.take() {
            return Err(error);
        }
        if let Some(display) = &mut self.display {
            if display.waiting() {
                return display.pop();
            }
            if self.order.is_some() {
                return Err(if self.drained {
                    Error::Eof
                } else {
                    Error::Again
                });
            }
        }
        self.receive_inner()
    }

    fn flush(&mut self) {
        if !self.drained {
            if let Some(display) = &mut self.display {
                display.flush();
            }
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
    fn direct_avc_counts_both_dpbs_and_encoder() {
        let data = sps(256, 135, 8, 0);
        let nal = nal::parse_nal_unit(&data[4..]).unwrap();
        let mut seq = Sps::parse(&nal.rbsp).unwrap();
        seq.max_num_ref_frames = 4;
        seq.level_idc = 51;
        let blocks = u64::from(seq.pic_width_in_mbs()) * u64::from(seq.frame_height_in_mbs());
        assert_eq!(blocks, 256 * 135);
        assert_eq!(seq.cropped_dimensions(), (4080, 2160));
        let required = transcode_bytes(&seq, blocks, 96 << 20);
        assert!((256 << 20..=512 << 20).contains(&required));
        assert!(transcode_bytes(&seq, blocks, 192 << 20) > 512 << 20);
        seq.max_num_ref_frames = 16;
        assert!(transcode_bytes(&seq, blocks, 96 << 20) > 512 << 20);
        seq.max_num_ref_frames = 4;
        seq.level_idc = 60;
        assert!(transcode_bytes(&seq, blocks, 96 << 20) > 512 << 20);
        assert!(transcode_bytes(&seq, 12 * 9, 1 << 20) < 32 << 20);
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
    fn high10_uses_cropped_sps_and_rejects_mismatched_container() {
        let mut input = Stream::new(0, CodecId::H264);
        input.width = 320;
        input.height = 180;
        // 从测试图生成的 avcC，编码网格高 192，显示高 180，SPS 含防竞争字节。
        input.extradata = vec![
            1, 110, 0, 12, 255, 225, 0, 26, 103, 110, 0, 12, 166, 205, 148, 20, 25, 249, 240, 17,
            0, 0, 3, 0, 1, 0, 0, 3, 0, 48, 15, 20, 41, 150, 1, 0, 6, 104, 235, 227, 203, 34, 192,
            253, 250, 250, 0,
        ];
        let decoder = Avc::container(&input, false).unwrap().unwrap();
        assert_eq!(decoder.format(), PixelFormat::Yuv420p10);
        assert!(!decoder.generate_pts);
        input.height = 192;
        assert!(Avc::container(&input, false).is_err());
        input.height = 180;
        input.extradata.truncate(22);
        assert!(Avc::container(&input, true).is_err());
    }

    #[test]
    fn strict_avc_does_not_silently_drop_empty_samples() {
        let mut input = Stream::new(0, CodecId::H264);
        input.width = 176;
        input.height = 144;
        input.extradata = sps(12, 9, 8, 0);
        assert!(Avc::container(&input, false).unwrap().is_none());
        let mut decoder = Avc::container(&input, true).unwrap().unwrap();
        for data in [vec![], vec![0, 0, 1, 9, 0xf0], vec![0, 0, 1, 6, 0x80]] {
            assert!(decoder.send_packet(&Packet::from_data(0, data)).is_err());
        }
    }

    #[test]
    fn direct_large_avc_rejects_missing_slices_and_reports_flush_errors() {
        let mut input = Stream::new(0, CodecId::H264);
        input.width = 2560;
        input.height = 1792;
        input.extradata = sps(160, 112, 0, 0);
        let mut decoder = Avc::transcode(&input, true, Some(32 << 20))
            .unwrap()
            .unwrap();
        assert!(decoder.display.is_some());
        for bytes in [vec![], vec![0, 0, 1, 6, 128], vec![0, 0, 1, 0x65]] {
            assert!(decoder.send_packet(&Packet::from_data(0, bytes)).is_err());
        }
        decoder.flush_error = Some(Error::invalid("排空失败"));
        assert!(!matches!(
            decoder.receive_frame(),
            Ok(_) | Err(Error::Again | Error::Eof)
        ));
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

    #[test]
    fn avc_resize_resets_desc_and_guards_pending_queue() {
        let mut decoder = Avc::from_description(Description {
            size: (256, 128),
            format: PixelFormat::Yuv420p,
            monochrome: false,
        });
        // 新尺寸触发重置并更新描述，随后因缺少切片报错（但 desc 已完成切换）。
        let resized = sps(8, 8, 0, 0);
        assert!(decoder.send_packet(&Packet::from_data(0, resized)).is_err());
        assert_eq!(decoder.desc.size, (128, 128));
        // 若 pending 尚未取空，send_packet 必须返回 Again 防止无界堆积。
        decoder.pending.push_back(VideoFrame {
            width: 128,
            height: 128,
            format: PixelFormat::Yuv420p,
            strides: vec![128, 64, 64],
            planes: vec![vec![0; 128 * 128], vec![128; 64 * 64], vec![128; 64 * 64]],
            pts: Some(0),
        });
        assert!(matches!(
            decoder.send_packet(&Packet::from_data(0, sps(8, 8, 0, 0))),
            Err(Error::Again)
        ));
        let Frame::Video(frame) = decoder.receive_frame().unwrap() else {
            panic!("expected video frame");
        };
        assert_eq!((frame.width, frame.height), (128, 128));
        assert!(decoder.pending.is_empty());
    }
}

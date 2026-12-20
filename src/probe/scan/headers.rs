//! 同时跳过预测和逆变换时，只解析序列、图像、切片与 SEI 头。
//! 不申请像素平面。按 POC 或容器给出的 PTS 排列显示顺序，场图像按编码方式配对。
use super::*;
use oxideav_h264::{
    decoder::Event,
    nal::AnnexBSplitter,
    poc::{PocSlice, PocSps, PocState, derive_poc},
    slice_header::MmcoOp,
};
use rusty_h265::{
    bits::BitReader,
    nal::{NalHeader, unescape},
    ps, slice,
};
use std::io::{BufRead, BufReader};

pub(super) fn enabled(o: &Options) -> bool {
    o.skip_pred
        && o.skip_idct
        && o.frame.entries.enabled()
        && !o.frame.entries.all
        && o.frame.entries.names.iter().all(|f| {
            matches!(
                f.as_str(),
                "key_frame"
                    | "pts"
                    | "pict_type"
                    | "interlaced_frame"
                    | "top_field_first"
                    | "media_type"
                    | "stream_index"
            )
        })
        && !o.frame.tags.enabled()
        && !o.packet.enabled()
        && !o.stream.enabled()
        && !o.format.enabled()
        && !o.chapter.enabled()
        && !o.program.enabled()
        && !o.group.enabled()
        && !o.count_packets
        && !o.count_frames
        && o.intervals.is_empty()
}

pub(super) fn detect(file: &mut File, opts: &Options) -> io::Result<Option<CodecId>> {
    if opts.forced.is_some() {
        return Ok(None);
    }
    let mut buf = [0; 8192];
    let n = file.read(&mut buf)?;
    file.rewind()?;
    if !buf[..n].starts_with(&[0, 0, 1]) && !buf[..n].starts_with(&[0, 0, 0, 1]) {
        return Ok(None);
    }
    for nal in AnnexBSplitter::new(&buf[..n]) {
        if nal.first().is_some_and(|v| v & 0x9f == 7) {
            opts.access.format("h264")?;
            return Ok(Some(CodecId::H264));
        }
        if NalHeader::parse(nal)
            .is_some_and(|h| matches!(h.nal_type.id(), 32 | 33) && h.layer_id == 0)
        {
            opts.access.format("hevc")?;
            return Ok(Some(CodecId::Hevc));
        }
    }
    Ok(None)
}

#[derive(Default)]
struct Picture {
    pts: Option<i64>,
    poc: i64,
    key: bool,
    reset: bool,
    interlaced: bool,
    top: bool,
    kind: &'static str,
    sei: bool,
}

#[derive(Default)]
struct Sei {
    user: bool,
    structure: u8,
}
impl Sei {
    fn parse(&mut self, mut data: &[u8], hevc: bool) {
        fn value(d: &mut &[u8]) -> Option<usize> {
            let i = d.iter().position(|&b| b != 255)?;
            let v = 255 * i + usize::from(d[i]);
            *d = &d[i + 1..];
            Some(v)
        }
        while let (Some(t), Some(n)) = (value(&mut data), value(&mut data)) {
            let Some((payload, rest)) = data.split_at_checked(n) else {
                break;
            };
            data = rest;
            match t {
                1 if hevc && n > 0 => self.structure = payload[0] >> 4,
                5 if n >= 16 => self.user = true,
                _ => {}
            }
        }
    }
}

struct Avc {
    headers: Box<oxideav_h264::decoder::Decoder>,
    state: PocState,
    mmco5: Option<i32>,
    field: Option<(u32, Picture)>,
}
impl Avc {
    fn next(&mut self, nal: &[u8], sei: &mut Sei, opts: &Options) -> io::Result<Option<Picture>> {
        let kind = nal[0] & 31;
        if kind == 6 {
            sei.parse(&unescape(&nal[1..]).data, false);
            return Ok(None);
        }
        if !matches!(kind, 1 | 2 | 5 | 7 | 8) {
            return Ok(None);
        }
        if kind == 7 {
            let (_, desc) = crate::video::avc::parse_sequence(nal).map_err(invalid)?;
            opts.access.dimensions(desc.size.0, desc.size.1)?;
        }
        let Event::Slice {
            header: h,
            nal_ref_idc,
            sps: s,
            ..
        } = self
            .headers
            .process_nal(nal)
            .map_err(|_| invalid("AVC 切片头损坏"))?
        else {
            return Ok(None);
        };
        if h.first_mb_in_slice != 0 {
            return Ok(None);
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
            is_reference: nal_ref_idc != 0,
            is_idr: kind == 5,
            frame_num: h.frame_num,
            field_pic_flag: h.field_pic_flag,
            bottom_field_flag: h.bottom_field_flag,
            pic_order_cnt_lsb: h.pic_order_cnt_lsb,
            delta_pic_order_cnt_bottom: h.delta_pic_order_cnt_bottom,
            delta_pic_order_cnt: h.delta_pic_order_cnt,
            prev_had_mmco5: self.mmco5.is_some(),
            prev_reference_top_foc_for_mmco5: self.mmco5.unwrap_or(0),
        };
        let order =
            derive_poc(&params, &slice, &mut self.state).map_err(|_| invalid("AVC POC 无效"))?;
        let reset = h
            .dec_ref_pic_marking
            .as_ref()
            .and_then(|v| v.adaptive_marking.as_ref())
            .is_some_and(|ops| ops.contains(&MmcoOp::MarkAllUnused));
        if nal_ref_idc != 0 {
            self.mmco5 = reset.then(|| {
                order
                    .top_field_order_cnt
                    .saturating_sub(order.pic_order_cnt)
            });
        }
        let pic = Picture {
            poc: if reset {
                0
            } else {
                i64::from(order.pic_order_cnt)
            },
            key: kind == 5,
            reset: kind == 5 || reset,
            interlaced: h.field_pic_flag,
            top: h.field_pic_flag && !h.bottom_field_flag,
            kind: ["P", "B", "I", "SP", "SI"][(h.slice_type_raw % 5) as usize],
            sei: std::mem::take(sei).user,
            ..Picture::default()
        };
        if h.field_pic_flag {
            if let Some((n, mut prev)) = self.field.take()
                && n == h.frame_num
                && prev.top != pic.top
            {
                if pic.poc < prev.poc {
                    prev.top = pic.top;
                    prev.poc = pic.poc;
                }
                prev.sei |= pic.sei;
                return Ok(Some(prev));
            }
            self.field = Some((h.frame_num, pic));
            return Ok(None);
        }
        self.field = None;
        Ok(Some(pic))
    }
}

#[derive(Default)]
struct Hevc {
    sps: BTreeMap<u8, ps::Sps>,
    pps: BTreeMap<u8, ps::Pps>,
    previous: Option<i64>,
    no_rasl: bool,
    discard_prior: bool,
    reorder: usize,
    config_user_data: bool,
}
impl Hevc {
    fn next(&mut self, nal: &[u8], sei: &mut Sei, opts: &Options) -> io::Result<Option<Picture>> {
        let header = NalHeader::parse(nal).ok_or_else(|| invalid("HEVC NAL 头无效"))?;
        let ty = header.nal_type;
        if header.layer_id != 0 {
            return Ok(None);
        }
        let rbsp = unescape(&nal[2..]).data;
        match ty.id() {
            33 => {
                let s = ps::parse_sps(&rbsp).map_err(invalid)?;
                opts.access.dimensions(s.width, s.height)?;
                self.sps.insert(s.id, s);
                return Ok(None);
            }
            34 => {
                let p = ps::parse_pps(&rbsp).map_err(invalid)?;
                self.pps.insert(p.id, p);
                return Ok(None);
            }
            36 | 37 => {
                // EOS/EOB 后的 CRA 开启新的序列，不允许输出其前导 RASL。
                self.previous = None;
                return Ok(None);
            }
            39 => {
                sei.parse(&rbsp, true);
                return Ok(None);
            }
            0..=31 if rbsp.first().is_some_and(|b| b & 128 != 0) => {}
            _ => return Ok(None),
        }
        let h = slice::parse_slice_header(
            &mut BitReader::new(&rbsp),
            &header,
            &|id| {
                let p = self.pps.get(&id)?;
                Some((self.sps.get(&p.sps_id)?, p))
            },
            None,
        )
        .map_err(invalid)?;
        let s = &self.sps[&self.pps[&h.pps_id].sps_id];
        let sei = std::mem::take(sei);
        self.reorder = s.ordering[usize::from(s.max_sub_layers_minus1)]
            .max_num_reorder_pics
            .min(16) as usize;
        let reset = ty.is_idr() || ty.is_bla() || ty.is_cra() && self.previous.is_none();
        self.discard_prior = reset && (ty.is_cra() || h.no_output_of_prior_pics);
        if ty.is_irap() {
            self.no_rasl = reset || self.previous.is_none();
        }
        // HEVC 8.3.1：仅用前一幅 temporal_id 为 0 的参考图像还原 POC 的高位。
        let range = 1i64
            .checked_shl(u32::from(s.log2_max_poc_lsb))
            .filter(|&v| v > 0)
            .ok_or_else(|| invalid("HEVC POC 位宽无效"))?;
        let lsb = i64::from(h.poc_lsb);
        let mut poc = lsb;
        if !reset && let Some(prev) = self.previous {
            let diff = lsb - prev.rem_euclid(range);
            let shift = if diff <= -range / 2 {
                range
            } else if diff > range / 2 {
                -range
            } else {
                0
            };
            poc = prev
                .checked_add(diff)
                .and_then(|v| v.checked_add(shift))
                .ok_or_else(|| invalid("HEVC POC 溢出"))?;
        }
        if header.temporal_id == 0 && !ty.is_rasl() && !ty.is_radl() && !ty.is_sub_layer_non_ref() {
            self.previous = Some(poc);
        }
        if !h.pic_output_flag || self.no_rasl && ty.is_rasl() {
            return Ok(None);
        }
        Ok(Some(Picture {
            poc,
            key: ty.is_irap(),
            reset,
            kind: if h.slice_type.is_intra() {
                "I"
            } else if h.slice_type.is_b() {
                "B"
            } else {
                "P"
            },
            interlaced: matches!(sei.structure,1..=6|9..=12),
            top: matches!(sei.structure, 1 | 3 | 5 | 9 | 11),
            sei: sei.user || self.config_user_data,
            ..Picture::default()
        }))
    }
}

struct Headers {
    avc: Option<Avc>,
    hevc: Hevc,
    sei: Sei,
    order: Vec<Picture>,
    index: usize,
    seen: bool,
}
impl Headers {
    fn new(codec: CodecId, index: usize) -> Self {
        Self {
            avc: (codec == CodecId::H264).then(|| Avc {
                headers: Box::new(oxideav_h264::decoder::Decoder::new()),
                state: PocState::default(),
                mmco5: None,
                field: None,
            }),
            hevc: Hevc::default(),
            sei: Sei::default(),
            order: Vec::new(),
            index,
            seen: false,
        }
    }
    fn drain(&mut self, events: &mut Events<impl Write>, keep: usize) -> io::Result<()> {
        let opts = events.opts;
        while self.order.len() > keep {
            let pic = self.order.remove(0);
            let mut row = Row::default();
            row.add("media_type", "video");
            row.add("stream_index", self.index);
            row.add("key_frame", u8::from(pic.key));
            row.add("pts", pic.pts);
            row.add("pict_type", pic.kind);
            row.add("interlaced_frame", u8::from(pic.interlaced));
            row.add("top_field_first", u8::from(pic.top));
            row.finish(&opts.frame, Map::new(), Map::new());
            if pic.sei {
                side(
                    &mut row,
                    &opts.frame.side,
                    opts,
                    json!({"side_data_type":"H.26[45] User Data Unregistered SEI message"}),
                );
            }
            events.write_row("frame", row)?;
        }
        Ok(())
    }
    fn submit(
        &mut self,
        nal: &[u8],
        info: Option<&Info>,
        events: &mut Events<impl Write>,
    ) -> io::Result<()> {
        if nal.is_empty() {
            return Ok(());
        }
        let nal = &nal[..nal.len().min(65535)];
        let pic = match &mut self.avc {
            Some(avc) => avc.next(nal, &mut self.sei, events.opts)?,
            None => self.hevc.next(nal, &mut self.sei, events.opts)?,
        };
        if let Some(mut p) = pic {
            self.seen = true;
            if let Some(info) = info {
                if info.discard {
                    return Ok(());
                }
                p.pts = info.pts;
            }
            if self.hevc.discard_prior {
                self.order.clear();
            } else if p.reset && p.pts.is_none() {
                self.drain(events, 0)?;
            }
            let i = self
                .order
                .partition_point(|v| v.pts.unwrap_or(v.poc) <= p.pts.unwrap_or(p.poc));
            self.order.insert(i, p);
            self.drain(
                events,
                if self.avc.is_some() {
                    16
                } else {
                    self.hevc.reorder
                },
            )?;
        }
        Ok(())
    }
    fn finish(mut self, mut events: Events<impl Write>) -> io::Result<i32> {
        if !self.seen {
            return Err(invalid("没有可探测的视频帧"));
        }
        self.drain(&mut events, 0)?;
        events.finish(Report::default())?;
        Ok(0)
    }
}

// hvcC 中的前缀 SEI 适用于整个序列。解复用器只把参数集拼到关键帧前，
// 因此需从原配置记录中逐个校验数组和 NAL 长度，单独提取 SEI。
fn hvcc_user_data(cfg: &[u8]) -> Option<bool> {
    let mut data = cfg.get(23..)?;
    let mut sei = Sei::default();
    for _ in 0..cfg[22] {
        let (hdr, rest) = data.split_at_checked(3)?;
        data = rest;
        for _ in 0..u16::from_be_bytes([hdr[1], hdr[2]]) {
            let (size, rest) = data.split_at_checked(2)?;
            let (nal, rest) =
                rest.split_at_checked(u16::from_be_bytes([size[0], size[1]]).into())?;
            data = rest;
            if hdr[0] & 63 == 39 && NalHeader::parse(nal)?.nal_type.id() == 39 {
                sei.parse(&unescape(&nal[2..]).data, true);
            }
        }
    }
    Some(sei.user)
}

pub(super) fn container(
    mut source: Source,
    opts: &Options,
    out: &mut impl Write,
) -> io::Result<i32> {
    let i = source.selected[0];
    let s = &source.streams[i];
    let mut dec = Headers::new(s.codec_id, i);
    let mut events = Events::new(opts, out)?;
    let cfg = match s.codec_id {
        CodecId::H264 => rff_format::avc::parse_avcc(&s.extradata),
        CodecId::Hevc => rff_format::hvc::parse_hvcc(&s.extradata),
        _ => None,
    };
    if s.codec_id == CodecId::Hevc && cfg.is_some() {
        dec.hevc.config_user_data = hvcc_user_data(&s.extradata).unwrap_or(false);
    }
    if let Some(cfg) = cfg {
        for nal in AnnexBSplitter::new(&cfg.headers_annexb) {
            dec.submit(nal, None, &mut events)?;
        }
    }
    source.locate(None)?;
    while let Some((mut packet, info)) = source.next()? {
        source.prepare_decode(&mut packet)?;
        for nal in AnnexBSplitter::new(&packet.data) {
            dec.submit(nal, Some(&info), &mut events)?;
        }
    }
    dec.finish(events)
}

pub(super) fn elementary(
    file: File,
    codec: CodecId,
    opts: &Options,
    out: &mut impl Write,
) -> io::Result<i32> {
    opts.access.count(1)?;
    let mut events = Events::new(opts, out)?;
    if !opts.select.matches("video", &mut 0) {
        events.finish(Report::default())?;
        return Ok(0);
    }
    let mut dec = Headers::new(codec, 0);
    // 大切片只保留有限的头部。跨缓冲区延续起始码检测，避免按文件长度分配。
    let limit = 65535.min(crate::limits::memory_bytes() / 64);
    opts.access.allocation(limit)?;
    let mut input = BufReader::new(file);
    let mut nal = Vec::with_capacity(limit);
    let mut zeros = 0usize;
    loop {
        let chunk = input.fill_buf()?;
        let len = chunk.len();
        if len == 0 {
            break;
        }
        for &b in chunk {
            if b == 0 {
                zeros = zeros.saturating_add(1);
                continue;
            }
            if b == 1 && zeros >= 2 {
                dec.submit(&nal, None, &mut events)?;
                nal.clear();
            } else if nal.len() < limit {
                nal.resize(limit.min(nal.len().saturating_add(zeros)), 0);
                if nal.len() < limit {
                    nal.push(b);
                }
            }
            zeros = 0;
        }
        input.consume(len);
    }
    dec.submit(&nal, None, &mut events)?;
    dec.finish(events)
}

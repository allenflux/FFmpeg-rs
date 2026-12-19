// SPDX-License-Identifier: LGPL-2.1-or-later
//! 复用已校验的 MP4 轨道与索引。媒体时长用于计算码率，编辑后的时长用于播放与裁剪。
use super::*;
use rff_format::SampleIndex;

#[derive(Default)]
pub(super) struct Description {
    pub id: Option<i32>,
    pub enabled: bool,
    pub tag: [u8; 4],
    pub bits: i32,
    language: Option<[u8; 3]>,
    handler: Vec<u8>,
    encoder: Vec<u8>,
    pub(super) sdtp: Vec<u8>,
}

impl Description {
    pub(super) fn header(&mut self, bytes: &[u8]) {
        let offset = if bytes.first() == Some(&1) { 20 } else { 12 };
        if let Some(b) = bytes.get(offset..offset + 4) {
            self.id = b.try_into().ok().map(i32::from_be_bytes);
            self.enabled = bytes[3] & 1 != 0;
        }
    }

    pub(super) fn media(&mut self, tag: &[u8], bytes: &[u8]) {
        match tag {
            b"mdhd" => {
                let pos = if bytes.first() == Some(&1) { 32 } else { 20 };
                if let Some([a, b]) = bytes.get(pos..pos + 2) {
                    let code = u16::from_be_bytes([*a, *b]);
                    let lang = [10, 5, 0].map(|n| ((code >> n) & 31) as u8 + 0x60);
                    if lang.iter().all(u8::is_ascii_lowercase) {
                        self.language = Some(lang);
                    }
                }
            }
            b"hdlr" if bytes.len() > 24 => {
                let name = &bytes[24..];
                let start = usize::from(name.len() == usize::from(name[0]) + 1);
                self.handler = name[start..]
                    .split(|b| *b == 0)
                    .next()
                    .unwrap_or_default()
                    .to_vec();
            }
            _ => (),
        }
    }

    pub(super) fn sample(&mut self, bytes: &[u8]) {
        if bytes.len() < 16 {
            return;
        }
        self.tag.copy_from_slice(&bytes[12..16]);
        let offset = match &self.tag {
            b"mp4a" => 34,
            b"avc1" | b"avc3" | b"hvc1" | b"hev1" => 90,
            _ => return,
        };
        if offset == 90 && bytes.len() >= 90 {
            self.encoder = bytes[59..59 + usize::from(bytes[58].min(31))].to_vec();
        }
        if let Some(b) = bytes.get(offset..offset + 2) {
            self.bits = i32::from(u16::from_be_bytes([b[0], b[1]]));
        }
    }
}

fn samples(ticks: i64, tb: Ratio, rate: i32) -> i32 {
    rescale(ticks, i128::from(tb.num) * i128::from(rate), tb.den.into())
        .and_then(|v| v.try_into().ok())
        .unwrap_or(0)
}

// 还原上游 mov_seek_stream 扣除的 (min_corrected_pts + dts_shift)，把请求 PTS 换算到 DTS 索引。
fn mov_seek_shift(
    index: &dyn SampleIndex,
    stream: usize,
    codec_type: i32,
    tb: Ratio,
    first: rff_format::SampleInfo,
) -> i64 {
    let edits = index.edit_list(stream);
    if edits.is_empty() {
        // 无编辑表时 min_corrected_pts 为 0，仅剩负 CTTS 引入的 dts_shift。
        return index
            .raw_sample_info(stream, 0)
            .map_or(0, |raw| raw.dts.saturating_sub(first.dts).max(0));
    }
    if !edits.iter().any(|e| e.media_time >= 0) {
        return 0;
    }
    let empty_edits = index
        .movie_timescale()
        .filter(|&scale| scale > 0)
        .and_then(|scale| {
            let sum = edits
                .iter()
                .take_while(|e| e.media_time == -1)
                .try_fold(0i64, |acc, e| acc.checked_add(e.segment_duration))?;
            rescale(sum, tb.den.into(), i128::from(scale) * i128::from(tb.num))
        })
        .unwrap_or(0);
    // 跳过编辑起点之前的丢弃前导包，取首个位于呈现窗口内的样本。
    let mut first_shown = first;
    for n in 0..index.sample_count(stream) {
        let Some(info) = index.sample_info(stream, n) else {
            break;
        };
        if info.pts >= empty_edits {
            first_shown = info;
            break;
        }
    }
    if codec_type == 0 {
        empty_edits.saturating_sub(first_shown.dts).max(0)
    } else {
        first_shown.pts.saturating_sub(empty_edits).max(0)
    }
}

impl Track {
    pub(super) fn mov_info(&mut self, index: &dyn SampleIndex, desc: Option<&mut Description>) {
        let st = &mut self.stream;
        let p = &mut self.params;
        let i = st.index as usize;
        if let Some(d) = desc.filter(|d| d.tag == p.codec_tag.to_le_bytes()) {
            if let Some(id) = d.id {
                st.id = id;
                st.disposition = (st.disposition & !1) | i32::from(d.enabled);
            }
            if d.bits > 0 {
                p.bits_per_coded_sample = d.bits;
            }
            if !d.sdtp.is_empty() {
                self.sdtp = std::mem::take(&mut d.sdtp);
            }
        }
        // 原始表未套用 elst。按实际长度累加，避免把首包的预卷错误算入平均码率。
        let mut bytes = 0i128;
        let mut duration = 0i128;
        for n in 0..index.raw_sample_count(i) {
            let Some(info) = index.raw_sample_info(i, n) else {
                return;
            };
            bytes += i128::from(info.size);
            duration += i128::from(info.duration);
        }
        let tb = st.time_base;
        if duration > 0 {
            p.bit_rate =
                i64::try_from(bytes * 8 * i128::from(tb.den) / (duration * i128::from(tb.num)))
                    .unwrap_or(0);
        }
        let Some(first) = index.sample_info(i, 0) else {
            return;
        };
        st.start_time = first.pts;
        self.mov_seek_shift = mov_seek_shift(index, i, p.codec_type, tb, first);
        if p.codec_id != 86018 {
            return;
        }
        // 从解复用器实际保留的首包推导预卷，不直接把 edit.media_time 作为跳过量。
        if let Some(scale) = index.movie_timescale() {
            let edits = index.edit_list(i);
            let delay = edits
                .iter()
                .take_while(|e| e.media_time == -1)
                .try_fold(0i64, |sum, e| sum.checked_add(e.segment_duration));
            if edits.iter().any(|e| e.media_time >= 0)
                && let Some(start) = delay
                    .and_then(|d| rescale(d, tb.den.into(), i128::from(scale) * i128::from(tb.num)))
            {
                let padding = samples(start.saturating_sub(first.pts), tb, p.sample_rate);
                if padding > 0 {
                    st.start_time = start;
                    p.initial_padding = padding;
                }
            }
        }
        if let Some([a, b, ..]) = index
            .sample_groups(i)
            .iter()
            .find(|g| g.grouping_type == *b"roll")
            .and_then(|g| g.description_of(0))
        {
            let distance = i32::from(i16::from_be_bytes([*a, *b]));
            p.seek_preroll = (-distance).max(0).saturating_mul(p.frame_size);
        }
    }

    pub(super) fn mov_packet(
        &mut self,
        index: &dyn SampleIndex,
        pkt: &mut Packet,
    ) -> Result<(), i32> {
        let i = self.stream.index as usize;
        let n = self.next_sample;
        self.next_sample = n.saturating_add(1);
        let Some(info) = index.sample_info(i, n) else {
            return Ok(());
        };
        if info.dts != pkt.dts || info.pts != pkt.pts {
            return Ok(());
        }
        pkt.pos = i64::try_from(info.offset).unwrap_or(-1);
        if let Some(&flags) = usize::try_from(n).ok().and_then(|idx| self.sdtp.get(idx))
            && ((flags >> 2) & 0x3) == 2
        {
            pkt.flags |= 16; // AV_PKT_FLAG_DISPOSABLE
        }
        let p = &self.params;
        if p.codec_id != 86018 || p.sample_rate <= 0 {
            return Ok(());
        }
        let tb = self.stream.time_base;
        let skip = if n == 0 {
            p.initial_padding.max(0)
        } else {
            std::mem::take(&mut self.seek_skip)
        };
        let length = samples(pkt.duration, tb, p.sample_rate);
        let discard = if n + 1 == index.sample_count(i) && length > 0 {
            p.frame_size.saturating_sub(length).max(0)
        } else {
            0
        };
        if !index.edit_list(i).is_empty()
            && pkt.pts < self.stream.start_time
            && pkt.pts.saturating_add(pkt.duration) <= self.stream.start_time
        {
            pkt.flags |= 4; // AV_PKT_FLAG_DISCARD，仍需送入解码器建立重叠窗口。
        }
        decoder::packet::skip_samples(pkt, skip, discard)
    }
}

// AVDictionary 复制字节，不依赖输入文件和 Rust 解复用器对象的生命周期。
fn put(dict: &mut *mut crate::dict::Dict, key: &[u8], value: &[u8]) -> Result<(), i32> {
    let prefix = |v: &[u8]| {
        CString::new(v.split(|b| *b == 0).next().unwrap_or_default()).map_err(|_| INVALID)
    };
    let (k, v) = (prefix(key)?, prefix(value)?);
    // SAFETY: 当前输入上下文独占字典，av_dict_set 在返回前复制这两个零结尾的字符串。
    let ret = unsafe { crate::dict::av_dict_set(dict, k.as_ptr(), v.as_ptr(), 0) };
    if ret < 0 { Err(ret) } else { Ok(()) }
}

fn copy_tags(
    dict: &mut *mut crate::dict::Dict,
    tags: Option<&rff_core::Dictionary>,
) -> Result<(), i32> {
    if let Some(tags) = tags {
        for (k, v) in tags.iter() {
            put(dict, k.as_bytes(), v.as_bytes())?;
        }
    }
    Ok(())
}

pub(super) fn metadata(
    global: &mut *mut crate::dict::Dict,
    input: &mut Input,
    header: &[u8],
    descriptions: &[Description],
) -> Result<(), i32> {
    if let [a, b, c, d, b'f', b't', b'y', b'p', major @ ..] = header {
        let n = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
        if let Some(ftyp) = n.checked_sub(8).and_then(|n| major.get(..n))
            && ftyp.len() >= 8
        {
            put(global, b"major_brand", &ftyp[..4])?;
            let minor = u32::from_be_bytes([ftyp[4], ftyp[5], ftyp[6], ftyp[7]]);
            put(global, b"minor_version", minor.to_string().as_bytes())?;
            put(global, b"compatible_brands", &ftyp[8..])?;
        }
    }
    copy_tags(global, input.demux.metadata())?;
    for (i, t) in input.tracks.iter_mut().enumerate() {
        // SAFETY: AVStream.metadata 的 ABI 是 AVDictionary *，该字段在打开阶段由流独占。
        let tags =
            unsafe { &mut *ptr::addr_of_mut!(t.stream.metadata).cast::<*mut crate::dict::Dict>() };
        if let Some(desc) = descriptions
            .get(i)
            .filter(|d| d.tag == t.params.codec_tag.to_le_bytes())
        {
            if let Some(language) = desc.language {
                put(tags, b"language", &language)?;
            }
            if !desc.handler.is_empty() {
                put(tags, b"handler_name", &desc.handler)?;
            }
            if !desc.encoder.is_empty() {
                put(tags, b"encoder", &desc.encoder)?;
            }
        }
        copy_tags(tags, input.demux.stream_metadata(i))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rff_format::{EditEntry, SampleInfo};

    struct FakeMov {
        raw: Vec<SampleInfo>,
        edited: Vec<SampleInfo>,
        edits: Vec<EditEntry>,
        movie_scale: u32,
    }

    impl SampleIndex for FakeMov {
        fn sample_count(&self, _: usize) -> u64 {
            self.edited.len() as u64
        }
        fn sample_info(&self, _: usize, i: u64) -> Option<SampleInfo> {
            self.edited.get(i as usize).copied()
        }
        fn raw_sample_count(&self, _: usize) -> u64 {
            self.raw.len() as u64
        }
        fn raw_sample_info(&self, _: usize, i: u64) -> Option<SampleInfo> {
            self.raw.get(i as usize).copied()
        }
        fn read_sample(&mut self, _: usize, _: u64) -> rff_core::Result<rff_core::Packet> {
            unreachable!()
        }
        fn sync_at_or_before(&self, _: usize, _: i64) -> Option<u64> {
            None
        }
        fn edit_list(&self, _: usize) -> &[EditEntry] {
            &self.edits
        }
        fn movie_timescale(&self) -> Option<u32> {
            Some(self.movie_scale)
        }
    }

    fn info(dts: i64, pts: i64) -> SampleInfo {
        SampleInfo {
            dts,
            pts,
            duration: 1024,
            sync: true,
            offset: 0,
            size: 16,
        }
    }

    #[test]
    fn mov_seek_shift_covers_ctts_edits_and_empty_edits() {
        let tb = Ratio { num: 1, den: 16384 };
        // 无编辑表、负 CTTS 引入 dts_shift = 32768。
        let neg_no_edit = FakeMov {
            raw: vec![info(0, 0)],
            edited: vec![info(-32768, 0)],
            edits: vec![],
            movie_scale: 1000,
        };
        assert_eq!(
            mov_seek_shift(&neg_no_edit, 0, 0, tb, info(-32768, 0)),
            32768
        );

        // 带编辑表且含 B 帧偏移（如 twofields_packet: dts=-3003, pts=6006）。
        let bframe = FakeMov {
            raw: vec![info(0, 9009)],
            edited: vec![info(-3003, 6006), info(0, 0)],
            edits: vec![EditEntry {
                segment_duration: 441441,
                media_time: 3003,
                media_rate: 1 << 16,
            }],
            movie_scale: 90000,
        };
        assert_eq!(
            mov_seek_shift(
                &bframe,
                0,
                0,
                Ratio { num: 1, den: 90000 },
                info(-3003, 6006)
            ),
            3003
        );

        // 前导空编辑 5s（empty_edit_5s: dts=pts=51200），偏移应为 0。
        let empty_edit = FakeMov {
            raw: vec![info(0, 0)],
            edited: vec![info(51200, 51200)],
            edits: vec![
                EditEntry {
                    segment_duration: 5000,
                    media_time: -1,
                    media_rate: 1 << 16,
                },
                EditEntry {
                    segment_duration: 10000,
                    media_time: 0,
                    media_rate: 1 << 16,
                },
            ],
            movie_scale: 1000,
        };
        assert_eq!(
            mov_seek_shift(
                &empty_edit,
                0,
                0,
                Ratio { num: 1, den: 10240 },
                info(51200, 51200)
            ),
            0
        );

        // 音频轨道前导丢弃包（dts=-1024），首有效帧 pts=0，偏移应为 0。
        let audio_edit = FakeMov {
            raw: vec![info(0, 0), info(1024, 1024)],
            edited: vec![info(-1024, -1024), info(0, 0)],
            edits: vec![EditEntry {
                segment_duration: 3000,
                media_time: 1024,
                media_rate: 1 << 16,
            }],
            movie_scale: 1000,
        };
        assert_eq!(
            mov_seek_shift(
                &audio_edit,
                0,
                1,
                Ratio { num: 1, den: 48000 },
                info(-1024, -1024),
            ),
            0
        );
    }

    #[test]
    fn sdtp_box_sets_disposable_packet_flag() {
        let mut stbl = Vec::new();
        let sdtp_payload = [0u8, 0, 0, 0, 0x00, 0x08, 0x0c, 0x04];
        stbl.extend_from_slice(&((8 + sdtp_payload.len()) as u32).to_be_bytes());
        stbl.extend_from_slice(b"sdtp");
        stbl.extend_from_slice(&sdtp_payload);
        let wrap = |tag: &[u8; 4], body: &[u8]| {
            let mut out = Vec::with_capacity(8 + body.len());
            out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(body);
            out
        };
        let moov = wrap(
            b"moov",
            &wrap(
                b"trak",
                &wrap(b"mdia", &wrap(b"minf", &wrap(b"stbl", &stbl))),
            ),
        );
        let mut cur = io::Cursor::new(&moov);
        let tracks = check_index(&mut cur, moov.len() as u64, 16, u64::MAX).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].sdtp, [0x00, 0x08, 0x0c, 0x04]);

        let idx = FakeMov {
            raw: vec![
                info(0, 0),
                info(1024, 1024),
                info(2048, 2048),
                info(3072, 3072),
            ],
            edited: vec![
                info(0, 0),
                info(1024, 1024),
                info(2048, 2048),
                info(3072, 3072),
            ],
            edits: vec![],
            movie_scale: 1000,
        };
        // SAFETY: 仅构造测试用的零初始化 Track 壳，不经 C 指针导出。
        let (mut params, mut stream): (Parameters, AvStream) = unsafe { std::mem::zeroed() };
        params.codec_type = 0;
        stream.index = 0;
        let mut tr = Track {
            stream,
            params,
            extra: Vec::new(),
            next_sample: 0,
            seek_skip: 0,
            mov_seek_shift: 0,
            sdtp: tracks[0].sdtp.clone(),
            mkv_pts: Vec::new(),
        };
        let mut got = Vec::new();
        for sample in &idx.edited {
            let mut pkt = Packet::blank();
            pkt.dts = sample.dts;
            pkt.pts = sample.pts;
            tr.mov_packet(&idx, &mut pkt).unwrap();
            got.push(pkt.flags);
        }
        // 仅 (b >> 2) & 3 == 2（即 0x08）设置 AV_PKT_FLAG_DISPOSABLE (16)。
        assert_eq!(got, [0, 16, 0, 0]);
    }
}

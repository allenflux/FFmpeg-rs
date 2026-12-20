// SPDX-License-Identifier: LGPL-2.1-or-later
//! 复用已校验的 MP4 轨道与索引。媒体时长用于计算码率，编辑后的时长用于播放与裁剪。
use super::*;
use rff_format::SampleIndex;

#[derive(Clone, Default)]
pub(crate) struct StsdSwitch {
    pub(crate) extradata: Vec<Vec<u8>>,
    /// 已合并相邻相同描述编号的 `(first_raw_sample, zero_based_stsd_index)`。
    pub(crate) runs: Vec<(u64, u32)>,
}

impl StsdSwitch {
    pub(crate) fn is_multi(&self) -> bool {
        self.extradata.len() > 1
    }

    pub(crate) fn index_for_sample(&self, sample: u64) -> usize {
        if self.runs.is_empty() {
            return 0;
        }
        let pos = self.runs.partition_point(|&(start, _)| start <= sample);
        self.runs[pos.saturating_sub(1)].1 as usize
    }

    pub(crate) fn extradata_for_index(&self, idx: usize) -> Option<&[u8]> {
        self.extradata
            .get(idx)
            .filter(|b| !b.is_empty())
            .map(Vec::as_slice)
    }
}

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
    pub(super) stsd: StsdSwitch,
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

    pub(super) fn parse_stsd_entries(&mut self, body: &[u8]) {
        if body.len() < 8 {
            return;
        }
        let count = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize;
        if count <= 1 || count > 4096 {
            return;
        }
        let mut entries = Vec::with_capacity(count);
        let mut pos = 8usize;
        for _ in 0..count {
            let Some(hdr) = body.get(pos..pos + 8) else {
                break;
            };
            let esize = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
            if esize < 8 || pos + esize > body.len() {
                break;
            }
            let entry = &body[pos..pos + esize];
            let fourcc = &entry[4..8];
            let target_box: Option<&[u8; 4]> = match fourcc {
                b"avc1" | b"avc3" | b"dvav" | b"dva1" => Some(b"avcC"),
                b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => Some(b"hvcC"),
                _ => None,
            };
            let mut extra = Vec::new();
            if let Some(want) = target_box {
                // VisualSampleEntry 固定头 86 字节（8 字节盒头 + 78 字节公共视频字段）。
                let mut cpos = 86usize;
                while let Some(chdr) = entry.get(cpos..cpos + 8) {
                    let csz = u32::from_be_bytes([chdr[0], chdr[1], chdr[2], chdr[3]]) as usize;
                    if csz < 8 || cpos + csz > entry.len() {
                        break;
                    }
                    if &chdr[4..8] == want {
                        extra.extend_from_slice(&entry[cpos + 8..cpos + csz]);
                        break;
                    }
                    cpos += csz;
                }
            }
            entries.push(extra);
            pos += esize;
        }
        if entries.len() > 1 {
            self.stsd.extradata = entries;
        }
    }
}

fn raw_sample_index(index: &dyn SampleIndex, stream: usize, edited_n: u64, offset: u64) -> u64 {
    if index
        .raw_sample_info(stream, edited_n)
        .is_some_and(|raw| raw.offset == offset)
    {
        return edited_n;
    }
    let count = index.raw_sample_count(stream);
    if count == 0 {
        return edited_n;
    }
    let (mut lo, mut hi) = (0u64, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match index.raw_sample_info(stream, mid) {
            Some(raw) if raw.offset < offset => lo = mid + 1,
            Some(raw) if raw.offset == offset => return mid,
            _ => hi = mid,
        }
    }
    edited_n
}

// 带重排的可变帧率视频，STTS 存的是解码间隔。与 mov_update_sample_durations
// 一致，只有完整的显示时间序列能推导出有效间隔时才替换整张表。
#[derive(Default)]
pub(crate) struct MovTiming {
    duration: Vec<u32>,
    window: Option<(i64, i64)>,
}

impl MovTiming {
    pub(crate) fn read(index: &dyn SampleIndex, stream: usize, tb: Ratio) -> Self {
        let Some(scale) = index.movie_timescale().filter(|&v| v != 0) else {
            return Self::default();
        };
        let edits = index.edit_list(stream);
        let window = (|| {
            // 前导空编辑只平移起点。多段媒体的重叠范围不能当成单个连续窗口。
            let mut list = edits.iter();
            let mut delay = 0i64;
            let edit = loop {
                let e = list.next()?;
                if e.media_time != -1 {
                    break e;
                }
                delay = delay.checked_add(e.segment_duration)?;
            };
            if list.next().is_some() || edit.segment_duration <= 0 || edit.media_rate != 65536 {
                return None;
            }
            let convert = |n| rescale(n, tb.den.into(), i128::from(scale) * i128::from(tb.num));
            let start = convert(delay)?;
            let end = start.checked_add(convert(edit.segment_duration)?)?;
            (start < end).then_some((start, end))
        })();
        Self {
            duration: Self::durations(index, stream).unwrap_or_default(),
            window,
        }
    }

    fn durations(index: &dyn SampleIndex, stream: usize) -> Option<Vec<u32>> {
        let n = usize::try_from(index.sample_count(stream)).ok()?;
        if n < 2 || n > crate::limits::memory_bytes() / 32 / 20 {
            return None;
        }
        let first = index.sample_info(stream, 0)?;
        let mut variable = false;
        let mut offset = false;
        for i in 0..n {
            let s = index.sample_info(stream, i as u64)?;
            variable |= s.duration != first.duration;
            offset |= s.pts != s.dts;
            if variable && offset {
                break;
            }
        }
        if !variable || !offset {
            return None;
        }
        let mut pts = Vec::new();
        pts.try_reserve_exact(n).ok()?;
        for i in 0..n {
            let t = index.sample_info(stream, i as u64)?.pts;
            if t == NOPTS {
                return None;
            }
            pts.push((t, i));
        }
        pts.sort_unstable();
        let mut out = Vec::new();
        out.try_reserve_exact(n).ok()?;
        out.resize(n, 0);
        for w in pts.windows(2) {
            let delta = u32::try_from(w[1].0.checked_sub(w[0].0)?).ok()?;
            if delta == 0 {
                return None;
            }
            out[w[0].1] = delta;
        }
        // 最后显示的样本没有下一个 PTS，保留它在 STTS 中的时长。
        Some(out)
    }

    pub(crate) fn duration(&self, n: u64) -> Option<i64> {
        self.duration
            .get(usize::try_from(n).ok()?)
            .copied()
            .filter(|&d| d > 0)
            .map(i64::from)
    }

    pub(crate) fn discard(&self, pts: i64) -> bool {
        pts != NOPTS && self.window.is_some_and(|(a, b)| pts < a || pts >= b)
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
            if d.stsd.is_multi() {
                self.stsd = std::mem::take(&mut d.stsd);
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
        // 对齐上游 mov_read_header：初始 codecpar.extradata 采用首样本实际引用的 stsd 条目。
        if self.stsd.is_multi() {
            let raw0 = raw_sample_index(index, i, 0, first.offset);
            let first_idx = self.stsd.index_for_sample(raw0);
            if first_idx > 0
                && let Some(extra) = self.stsd.extradata_for_index(first_idx)
            {
                let mut buf = Vec::new();
                if buf.try_reserve_exact(extra.len() + PADDING).is_ok() {
                    buf.extend_from_slice(extra);
                    buf.resize(extra.len() + PADDING, 0);
                    let len = extra.len() as i32;
                    self.extra = buf;
                    self.params.extradata = self.extra.as_mut_ptr();
                    self.params.extradata_size = len;
                    decoder::stream_info(&mut self.params, &self.extra[..len as usize]);
                }
            }
            self.last_stsd_index = first_idx;
        }
        let st = &mut self.stream;
        let p = &mut self.params;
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
        if let Some(duration) = self.mov_timing.duration(n) {
            pkt.duration = duration;
        }
        if self.mov_timing.discard(pkt.pts) {
            pkt.flags |= 4; // AV_PKT_FLAG_DISCARD
        }
        if let Some(&flags) = usize::try_from(n).ok().and_then(|idx| self.sdtp.get(idx))
            && ((flags >> 2) & 0x3) == 2
        {
            pkt.flags |= 16; // AV_PKT_FLAG_DISPOSABLE
        }
        // 对齐上游 mov_add_stsd_side_data：多 stsd 切换或定位后附带 AV_PKT_DATA_NEW_EXTRADATA (1)。
        if self.stsd.is_multi() && pkt.size > 0 {
            let raw_n = raw_sample_index(index, i, n, info.offset);
            let stsd_idx = self.stsd.index_for_sample(raw_n);
            if stsd_idx != self.last_stsd_index {
                if let Some(extra) = self.stsd.extradata_for_index(stsd_idx) {
                    // SAFETY: pkt 在读包阶段独占，分配的侧数据由 av_packet_unref 统一回收。
                    let side =
                        unsafe { decoder::packet::av_packet_new_side_data(pkt, 1, extra.len()) };
                    if side.is_null() {
                        return Err(ENOMEM);
                    }
                    // SAFETY: av_packet_new_side_data 刚分配了至少 extra.len() 字节的可写空间。
                    unsafe { ptr::copy_nonoverlapping(extra.as_ptr(), side, extra.len()) };
                }
                self.last_stsd_index = stsd_idx;
            }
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
    fn display_durations_are_atomic_and_edits_exclude_the_end() {
        let tb = Ratio { num: 1, den: 1000 };
        let mut mov = FakeMov {
            raw: vec![],
            edited: vec![info(-1, 0), info(0, 125), info(50, 50)],
            edits: vec![EditEntry {
                segment_duration: 125,
                media_time: 1,
                media_rate: 65536,
            }],
            movie_scale: 1000,
        };
        mov.edited[0].duration = 1;
        let timing = MovTiming::read(&mov, 0, tb);
        assert_eq!(timing.duration(0), Some(50));
        assert_eq!(timing.duration(1), None);
        assert_eq!(timing.duration(2), Some(75));
        assert!(timing.discard(-1) && timing.discard(125));
        assert!(!timing.discard(0) && !timing.discard(124));
        // 重复或超范围的 PTS 应保留整张 STTS，不能只覆盖部分时长。
        for pts in [125, i64::MAX, NOPTS] {
            mov.edited[2].pts = pts;
            assert!(MovTiming::read(&mov, 0, tb).duration.is_empty());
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
            mov_timing: MovTiming::default(),
            stsd: StsdSwitch::default(),
            last_stsd_index: usize::MAX,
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

    #[test]
    fn multi_stsd_and_stsc_emit_new_extradata_and_reset_after_seek() {
        // av_new_packet 和包附加数据使用全局分配计数，须与限额测试共用隔离锁。
        crate::avutil::isolated(check_stsd_switch_after_seek);
    }

    fn check_stsd_switch_after_seek() {
        let wrap = |tag: &[u8; 4], body: &[u8]| {
            let mut out = Vec::with_capacity(8 + body.len());
            out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(body);
            out
        };
        let visual_entry = |fourcc: &[u8; 4], cfg_tag: &[u8; 4], cfg: &[u8]| {
            let mut body = vec![0u8; 78];
            body.extend_from_slice(&wrap(cfg_tag, cfg));
            wrap(fourcc, &body)
        };
        let avcc1 = [
            1u8, 0x4d, 0x40, 0x29, 0xff, 0xe1, 0, 2, 0x27, 0x4d, 1, 0, 1, 0x28,
        ];
        let avcc2 = [
            1u8, 0x4d, 0x40, 0x28, 0xff, 0xe1, 0, 2, 0x27, 0x4d, 1, 0, 1, 0x28,
        ];
        let mut stsd_body = Vec::new();
        stsd_body.extend_from_slice(&0u32.to_be_bytes()); // version + flags
        stsd_body.extend_from_slice(&2u32.to_be_bytes()); // entry_count = 2
        stsd_body.extend_from_slice(&visual_entry(b"avc1", b"avcC", &avcc1));
        stsd_body.extend_from_slice(&visual_entry(b"avc1", b"avcC", &avcc2));

        let build_stsc = |rows: &[(u32, u32, u32)]| {
            let mut body = Vec::new();
            body.extend_from_slice(&0u32.to_be_bytes());
            body.extend_from_slice(&(rows.len() as u32).to_be_bytes());
            for &(fc, spc, sdi) in rows {
                body.extend_from_slice(&fc.to_be_bytes());
                body.extend_from_slice(&spc.to_be_bytes());
                body.extend_from_slice(&sdi.to_be_bytes());
            }
            wrap(b"stsc", &body)
        };

        // 场景 A：样本 0..2 用条目 1，样本 2..4 用条目 2；定位后需重发。
        let mut stbl = Vec::new();
        stbl.extend_from_slice(&wrap(b"stsd", &stsd_body));
        stbl.extend_from_slice(&build_stsc(&[(1, 2, 1), (2, 2, 2)]));
        let moov = wrap(
            b"moov",
            &wrap(
                b"trak",
                &wrap(b"mdia", &wrap(b"minf", &wrap(b"stbl", &stbl))),
            ),
        );
        let mut cur = io::Cursor::new(&moov);
        let mut tracks = check_index(&mut cur, moov.len() as u64, 16, u64::MAX).unwrap();
        assert_eq!(tracks.len(), 1);
        assert!(tracks[0].stsd.is_multi());
        assert_eq!(tracks[0].stsd.runs, [(0, 0), (2, 1)]);

        let idx = FakeMov {
            raw: vec![
                info(0, 0),
                info(1000, 1000),
                info(2000, 2000),
                info(3000, 3000),
            ],
            edited: vec![
                info(0, 0),
                info(1000, 1000),
                info(2000, 2000),
                info(3000, 3000),
            ],
            edits: vec![],
            movie_scale: 1000,
        };
        // SAFETY: 仅构造测试用的零初始化 Track 壳，包通过 av_packet_unref 完整释放。
        unsafe {
            let (mut params, mut stream): (Parameters, AvStream) = std::mem::zeroed();
            params.codec_type = 0;
            params.codec_tag = u32::from_le_bytes(*b"avc1");
            stream.index = 0;
            stream.time_base = Ratio { num: 1, den: 1000 };
            let mut tr = Track {
                stream,
                params,
                extra: avcc1.to_vec(),
                next_sample: 0,
                seek_skip: 0,
                mov_seek_shift: 0,
                sdtp: Vec::new(),
                mov_timing: MovTiming::default(),
                stsd: StsdSwitch::default(),
                last_stsd_index: usize::MAX,
                mkv_pts: Vec::new(),
            };
            tr.mov_info(&idx, tracks.get_mut(0));
            assert_eq!(tr.last_stsd_index, 0);

            let read_side = |tr: &mut Track, sample: &SampleInfo| -> Option<Vec<u8>> {
                let mut pkt = Packet::blank();
                assert_eq!(av_new_packet(&mut pkt, 4), 0);
                pkt.dts = sample.dts;
                pkt.pts = sample.pts;
                tr.mov_packet(&idx, &mut pkt).unwrap();
                let mut sz = 0usize;
                let ptr = decoder::packet::av_packet_get_side_data(&pkt, 1, &mut sz);
                let res = (!ptr.is_null() && sz > 0)
                    .then(|| std::slice::from_raw_parts(ptr, sz).to_vec());
                av_packet_unref(&mut pkt);
                res
            };
            assert_eq!(read_side(&mut tr, &idx.edited[0]), None);
            assert_eq!(read_side(&mut tr, &idx.edited[1]), None);
            assert_eq!(
                read_side(&mut tr, &idx.edited[2]).as_deref(),
                Some(&avcc2[..])
            );
            assert_eq!(read_side(&mut tr, &idx.edited[3]), None);

            // 模拟定位重置：回到样本 0 后应先发条目 1，再在样本 2 发条目 2。
            tr.next_sample = 0;
            tr.last_stsd_index = usize::MAX;
            assert_eq!(
                read_side(&mut tr, &idx.edited[0]).as_deref(),
                Some(&avcc1[..])
            );
            assert_eq!(read_side(&mut tr, &idx.edited[1]), None);
            assert_eq!(
                read_side(&mut tr, &idx.edited[2]).as_deref(),
                Some(&avcc2[..])
            );
        }

        // 场景 B（thezerotheorem-cut 模式）：全部样本引用条目 2，头阶段即提升为条目 2。
        let mut stbl2 = Vec::new();
        stbl2.extend_from_slice(&wrap(b"stsd", &stsd_body));
        stbl2.extend_from_slice(&build_stsc(&[(1, 3, 2), (2, 1, 2)]));
        let moov2 = wrap(
            b"moov",
            &wrap(
                b"trak",
                &wrap(b"mdia", &wrap(b"minf", &wrap(b"stbl", &stbl2))),
            ),
        );
        let mut cur2 = io::Cursor::new(&moov2);
        let mut tracks2 = check_index(&mut cur2, moov2.len() as u64, 16, u64::MAX).unwrap();
        assert_eq!(tracks2[0].stsd.runs, [(0, 1)]);
        // SAFETY: 仅构造测试用的零初始化 Track 壳。
        unsafe {
            let (mut params, mut stream): (Parameters, AvStream) = std::mem::zeroed();
            params.codec_type = 0;
            params.codec_tag = u32::from_le_bytes(*b"avc1");
            stream.index = 0;
            stream.time_base = Ratio { num: 1, den: 1000 };
            let mut tr = Track {
                stream,
                params,
                extra: avcc1.to_vec(),
                next_sample: 0,
                seek_skip: 0,
                mov_seek_shift: 0,
                sdtp: Vec::new(),
                mov_timing: MovTiming::default(),
                stsd: StsdSwitch::default(),
                last_stsd_index: usize::MAX,
                mkv_pts: Vec::new(),
            };
            tr.mov_info(&idx, tracks2.get_mut(0));
            assert_eq!(tr.last_stsd_index, 1);
            assert_eq!(tr.params.extradata_size as usize, avcc2.len());
            assert_eq!(&tr.extra[..avcc2.len()], &avcc2);
        }
    }
}

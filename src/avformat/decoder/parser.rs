// SPDX-License-Identifier: LGPL-2.1-or-later
//! 原始 Annex B 视频和 ADTS 音频的增量解析。每次最多产出一个完整访问单元。
//! 只扫描输入新到的字节，跨包起始码通过保留的短前缀识别，避免重复扫描整个缓冲。
use super::*;

mod amr;
mod vc1;
const AMR_NB: i32 = 73728;
const AMR_WB: i32 = 73729;
const VC1: i32 = 70;
const AAC: i32 = 86018;
const COMPLETE: i32 = 1;
const FETCHED: i32 = 4;
#[repr(C)]
struct Parser {
    ids: [i32; 7],
}
const fn entry(id: i32) -> Parser {
    Parser {
        ids: [id, 0, 0, 0, 0, 0, 0],
    }
}
static PARSERS: [Parser; 5] = [
    entry(H264),
    entry(HEVC),
    entry(AAC),
    Parser {
        ids: [AMR_NB, AMR_WB, 0, 0, 0, 0, 0],
    },
    entry(VC1),
];

#[repr(C)]
pub(crate) struct Context {
    priv_data: *mut c_void,
    parser: *const Parser,
    frame_offset: i64,
    cur_offset: i64,
    next_frame_offset: i64,
    pict_type: i32,
    repeat_pict: i32,
    pts: i64,
    dts: i64,
    last_pts: i64,
    last_dts: i64,
    fetch_timestamp: i32,
    cur_frame_start_index: i32,
    cur_frame_offset: [i64; 4],
    cur_frame_pts: [i64; 4],
    cur_frame_dts: [i64; 4],
    flags: i32,
    offset: i64,
    cur_frame_end: [i64; 4],
    key_frame: i32,
    dts_sync_point: i32,
    dts_ref_dts_delta: i32,
    pts_dts_delta: i32,
    cur_frame_pos: [i64; 4],
    pos: i64,
    last_pos: i64,
    duration: i32,
    field_order: i32,
    picture_structure: i32,
    output_picture_number: i32,
    width: i32,
    height: i32,
    coded_width: i32,
    coded_height: i32,
    format: i32,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::offset_of;
    assert!(size_of::<Context>() == 336);
    assert!(offset_of!(Context, flags) == 184);
    assert!(offset_of!(Context, key_frame) == 232);
    assert!(offset_of!(Context, format) == 328);
};

#[derive(Default)]
struct Pending {
    buf: Vec<u8>,
    out: Vec<u8>,
    has_slice: bool,
    recovery: headers::Recovery,
    eof: bool,
    duration_rem: i64,
    aac_count: i64,
    amr: amr::State,
    vc1: vc1::State,
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_parser_iterate(slot: *mut *mut c_void) -> *const Parser {
    // SAFETY: 迭代指针只保存整数下标，不用于访存。
    let Some(p) = (unsafe { slot.as_mut() }) else {
        return ptr::null();
    };
    let i = p.addr();
    let Some(parser) = PARSERS.get(i) else {
        return ptr::null();
    };
    *p = ptr::without_provenance_mut(i + 1);
    parser
}
#[unsafe(no_mangle)]
pub(crate) extern "C" fn av_parser_init(id: i32) -> *mut Context {
    let Some(parser) = PARSERS.iter().find(|p| id > 0 && p.ids.contains(&id)) else {
        return null_mut();
    };
    let ctx = av_mallocz(size_of::<Context>()).cast::<Context>();
    if ctx.is_null() {
        return null_mut();
    }
    let pending = av_mallocz(size_of::<Pending>()).cast::<Pending>();
    // SAFETY: 公开字段仅含整数和裸指针，全零有效。私有状态在读取前单独构造。
    unsafe {
        if pending.is_null() {
            av_free(ctx.cast());
            return null_mut();
        }
        pending.write(Pending::default());
        let s = &mut *ctx;
        s.parser = parser;
        s.priv_data = pending.cast();
        s.fetch_timestamp = 1;
        s.pict_type = i32::from(id != VC1);
        s.key_frame = -1;
        s.dts_sync_point = i32::MIN;
        s.dts_ref_dts_delta = i32::MIN;
        s.pts_dts_delta = i32::MIN;
        s.format = -1;
    }
    ctx
}
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_parser_close(p: *mut Context) {
    // SAFETY: 解析器只由本模块创建，私有缓冲在最后一次使用后由该解析器统一释放。
    unsafe {
        if let Some(s) = p.as_mut() {
            let state = s.priv_data.cast::<Pending>();
            ptr::drop_in_place(state);
            av_free(state.cast());
            av_free(p.cast());
        }
    }
}

impl Context {
    // MP4 已经按访问单元分包。只读取首个图像切片的类型，避免为了更新解析器
    // 的公开状态而复制整包或提前解码一帧。按上限检查 NAL 长度和数量。
    pub(in crate::avformat) fn observe_mov(
        &mut self,
        p: &Parameters,
        extra: &[u8],
        packet: &rff_core::Packet,
        pos: i64,
    ) {
        let Ok(len) = i32::try_from(packet.data.len()) else {
            return;
        };
        self.flags |= COMPLETE;
        self.timestamps(
            len,
            packet.pts.unwrap_or(NOPTS),
            packet.dts.unwrap_or(NOPTS),
            pos,
        );
        self.frame_offset = self.next_frame_offset;
        self.cur_offset = self.cur_offset.saturating_add(i64::from(len));
        self.next_frame_offset = self.cur_offset;
        self.fetch_timestamp = 1;
        self.key_frame = i32::from(packet.flags.keyframe);
        self.width = p.width;
        self.height = p.height;
        self.coded_width = p.width.saturating_add(15) & !15;
        self.coded_height = p.height.saturating_add(15) & !15;
        self.format = p.format;
        self.field_order = p.field_order;
        self.pict_type = self.key_frame;
        if p.codec_id != H264 || extra.first() != Some(&1) || extra.len() < 5 {
            return;
        }
        let prefix = usize::from(extra[4] & 3) + 1;
        let mut data: &[u8] = packet.data.as_ref();
        for _ in 0..4096 {
            let Some((bytes, rest)) = data.split_at_checked(prefix) else {
                break;
            };
            let n = bytes.iter().fold(0usize, |a, &b| (a << 8) | usize::from(b));
            let Some((nal, rest)) = rest.split_at_checked(n) else {
                break;
            };
            if nal.len() >= 2 && matches!(nal[0] & 31, 1 | 2 | 5) && nal[1] & 128 != 0 {
                self.pict_type = slice_type(nal[1]);
                break;
            }
            data = rest;
        }
    }

    fn timestamps(&mut self, size: i32, pts: i64, dts: i64, pos: i64) {
        if self.flags & FETCHED == 0 {
            self.cur_offset = pos;
            self.next_frame_offset = pos;
            self.flags |= FETCHED;
        }
        let end = self.cur_offset.saturating_add(size.into());
        let mut i = (self.cur_frame_start_index as usize) & 3;
        if size > 0 && end != self.cur_frame_end[i] {
            i = (i + 1) & 3;
            self.cur_frame_start_index = i as i32;
            self.cur_frame_offset[i] = self.cur_offset;
            self.cur_frame_end[i] = end;
            self.cur_frame_pts[i] = pts;
            self.cur_frame_dts[i] = dts;
            self.cur_frame_pos[i] = pos;
        }
        if self.fetch_timestamp != 0 {
            self.fetch_timestamp = 0;
            self.last_pts = self.pts;
            self.last_dts = self.dts;
            self.last_pos = self.pos;
            self.pts = NOPTS;
            self.dts = NOPTS;
            self.pos = -1;
            self.offset = 0;
            for n in 0..4 {
                let j = (i + 4 - n) & 3;
                let start = self.cur_frame_offset[j];
                if (start..self.cur_frame_end[j]).contains(&self.next_frame_offset) {
                    self.offset = self.next_frame_offset.saturating_sub(start);
                    self.pos = self.cur_frame_pos[j];
                    if self.offset == 0 {
                        self.pts = self.cur_frame_pts[j];
                        self.dts = self.cur_frame_dts[j];
                    }
                    break;
                }
            }
        }
    }

    fn audio(
        &mut self,
        c: &mut CodecContext,
        data: &[u8],
        remainder: &mut i64,
        count: &mut i64,
    ) -> Result<(), i32> {
        if data.len() >= 7 && data[0] == 255 && data[1] & 0xf6 == 0xf0 {
            let rates = [
                96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
                7350,
            ];
            let rate_index = (data[2] >> 2) & 15;
            let rate = *rates.get(rate_index as usize).ok_or(INVALID)?;
            // HE-AAC 的 ADTS 采样率可能是输出采样率的一半，不能覆盖解码器的布局和采样率。
            // 与 FFmpeg 一致，只有拼接流的帧时长发生变化时才填 duration，保留不足一个采样的余量。
            let blocks = 1 + i64::from(data[6] & 3);
            let samples = 1024 * blocks;
            self.duration = 0;
            if c.frame_size > 0
                && c.sample_rate > 0
                && 1024 * i64::from(c.sample_rate) != i64::from(c.frame_size) * i64::from(rate)
            {
                const COMMON: i64 = 28_224_000;
                let num =
                    samples * i64::from(c.sample_rate) * (COMMON / i64::from(rate)) + *remainder;
                self.duration = i32::try_from(num / COMMON).map_err(|_| INVALID)?;
                *remainder = num % COMMON;
            }
            if c.profile == -99 {
                c.profile = i32::from(data[2] >> 6);
            }
            self.key_frame = 1;
            let instantaneous = (data.len() as i64) * 8 * i64::from(rate) / samples;
            *count = count.saturating_add(1);
            c.bit_rate = c
                .bit_rate
                .saturating_add(instantaneous.saturating_sub(c.bit_rate) / *count);
        } else if self.flags & COMPLETE != 0 && c.extradata_size > 0 {
            self.duration = 0;
        } else {
            return Err(INVALID);
        }
        Ok(())
    }

    fn video(
        &mut self,
        c: &mut CodecContext,
        data: &[u8],
        recovery: &mut headers::Recovery,
    ) -> Result<(), i32> {
        let hevc = c.codec_id == HEVC;
        let bytes;
        let annex = if self.flags & COMPLETE != 0 && c.extradata_size > 0 && !c.extradata.is_null()
        {
            let n = extra_size(c.extradata_size)?;
            // SAFETY: 外部上下文在本次调用中提供长度正确的完整编解码配置。
            let cfg = unsafe { std::slice::from_raw_parts(c.extradata, n) };
            if cfg[0] == 1 {
                let prefix =
                    usize::from(cfg.get(if hevc { 21 } else { 4 }).ok_or(INVALID)? & 3) + 1;
                bytes = convert(data, prefix, hevc)?;
                &bytes[..]
            } else {
                data
            }
        } else {
            data
        };
        if hevc {
            check_hevc(annex)?
        } else {
            check_annexb(annex)?
        }
        self.key_frame = 0;
        self.pict_type = 0;
        let mut distance = None;
        for nal in avc::split_annexb(annex) {
            if hevc {
                let kind = nal[0] >> 1 & 63;
                if kind == 33 {
                    let raw = rusty_h265::nal::unescape(&nal[2..]);
                    let s = rusty_h265::ps::parse_sps(&raw.data).map_err(|_| INVALID)?;
                    self.coded_width = s.width as i32;
                    self.coded_height = s.height as i32;
                    self.width = (s.width - 2 * (s.conf_win[0] + s.conf_win[1])) as i32;
                    self.height = (s.height - 2 * (s.conf_win[2] + s.conf_win[3])) as i32;
                    self.format = if s.bit_depth_luma == 10 { 62 } else { 0 };
                } else if matches!(kind, 16..=23) {
                    self.key_frame = 1;
                    self.pict_type = 1;
                }
            } else {
                match nal[0] & 31 {
                    6 => {
                        distance = headers::recovery_point(nal).or(distance);
                    }
                    7 => match parse_sps(nal) {
                        Ok(s) => {
                            recovery.frame_bits = s.log2_max_frame_num;
                            self.width = s.display_width() as i32;
                            self.height = s.display_height() as i32;
                            self.coded_width = s.coded_width() as i32;
                            self.coded_height = s.coded_height() as i32;
                            self.format = 0;
                        }
                        Err(ENOSYS) => {
                            let (s, desc) = high10_sequence(nal)?;
                            recovery.frame_bits = s.log2_max_frame_num_minus4 + 4;
                            self.width = desc.size.0 as i32;
                            self.height = desc.size.1 as i32;
                            self.coded_width = (s.pic_width_in_mbs() * 16) as i32;
                            self.coded_height = (s.frame_height_in_mbs() * 16) as i32;
                            self.format = 62;
                        }
                        Err(e) => return Err(e),
                    },
                    kind @ (1 | 2 | 5) if nal.get(1).is_some_and(|v| v & 128 != 0) => {
                        self.key_frame = i32::from(kind == 5 || distance.is_some());
                        recovery.slice(nal, distance);
                        self.pict_type = slice_type(nal[1]);
                    }
                    _ => {}
                }
            }
        }
        if self.width == 0 && c.width > 0 && c.height > 0 {
            self.width = c.width;
            self.height = c.height;
            self.coded_width = c.coded_width;
            self.coded_height = c.coded_height;
            self.format = c.pix_fmt;
        }
        if c.width <= 0 {
            c.width = self.width
        }
        if c.height <= 0 {
            c.height = self.height
        }
        if c.coded_width <= 0 {
            c.coded_width = self.coded_width
        }
        if c.coded_height <= 0 {
            c.coded_height = self.coded_height
        }
        Ok(())
    }
}

fn video_end(prev: &[u8], input: &[u8], hevc: bool, slice: &mut bool) -> Option<usize> {
    // 保持至多七字节的滑动窗口，兼容起始码、NAL 头和首切片标志跨输入缓冲区的情况。
    let trailing = if hevc { 3 } else { 2 };
    let mut window = u64::MAX;
    for &b in &prev[prev.len().saturating_sub(6)..] {
        window = (window << 8) | u64::from(b)
    }
    for (i, &b) in input.iter().enumerate() {
        window = (window << 8) | u64::from(b);
        let head = window >> (trailing * 8);
        if head & 0xffffff != 1 {
            continue;
        }
        let header = (window >> ((trailing - 1) * 8)) as u8;
        let (vcl, delimiter) = if hevc {
            let kind = header >> 1 & 63;
            (kind <= 31, matches!(kind,32..=35|39|41..=44|48..=55))
        } else {
            let kind = header & 31;
            (matches!(kind, 1 | 2 | 5), matches!(kind,6..=9|14..=18))
        };
        if *slice && (delimiter || (vcl && b & 128 != 0)) {
            let len = trailing + if head & 0xffffffff == 1 { 4 } else { 3 };
            return Some(prev.len() + i + 1 - len);
        }
        *slice |= vcl;
    }
    None
}

fn aac_end(prev: &[u8], input: &[u8]) -> Result<Option<usize>, i32> {
    if prev.len() + input.len() < 7 {
        return Ok(None);
    }
    let mut h = [0u8; 7];
    for (dst, &src) in h.iter_mut().zip(prev.iter().chain(input)) {
        *dst = src
    }
    if h[0] != 255 || h[1] & 0xf6 != 0xf0 {
        return Err(INVALID);
    }
    let n = (usize::from(h[3] & 3) << 11) | (usize::from(h[4]) << 3) | usize::from(h[5] >> 5);
    if n <= if h[1] & 1 == 1 { 7 } else { 9 } {
        return Err(INVALID);
    }
    Ok((prev.len() + input.len() >= n).then_some(n))
}

// first_mb_in_slice=0 占一位，随后是 slice_type 的无符号指数哥伦布码。
fn slice_type(byte: u8) -> i32 {
    let code = byte << 1;
    let zeros = code.leading_zeros();
    if zeros > 3 {
        return 0;
    }
    let id = (code >> (7 - 2 * zeros)) - 1;
    [2, 3, 1, 6, 7][usize::from(id % 5)]
}

impl Pending {
    fn push(
        &mut self,
        s: &mut Context,
        c: &mut CodecContext,
        data: &[u8],
    ) -> Result<(usize, usize), i32> {
        if self.eof && !data.is_empty() {
            return Err(EINVAL);
        }
        let amr = matches!(c.codec_id, AMR_NB | AMR_WB);
        if amr {
            amr::prepare(c)?;
            if s.flags & COMPLETE != 0 {
                s.duration = amr::duration(c);
            }
        }
        let prev = self.buf.len();
        let limit = (crate::limits::memory_bytes() / 16).min(i32::MAX as usize - PADDING);
        let max = limit.saturating_sub(prev);
        let probe = &data[..data.len().min(max.saturating_add(7))];
        let end = if data.is_empty() {
            self.eof = true;
            if prev == 0 {
                return Ok((0, 0));
            }
            if c.codec_id == AAC {
                return Err(INVALID);
            }
            Some(prev)
        } else if s.flags & COMPLETE != 0 {
            if prev != 0 {
                return Err(EINVAL);
            }
            Some(data.len())
        } else if c.codec_id == AAC {
            aac_end(&self.buf, probe)?
        } else if amr {
            self.amr.end(prev, probe, c)
        } else if c.codec_id == VC1 {
            vc1::end(&self.buf, probe, &mut self.has_slice)
        } else {
            video_end(&self.buf, probe, c.codec_id == HEVC, &mut self.has_slice)
        };
        let used = end.map_or(data.len(), |n| n.saturating_sub(prev));
        if used > max {
            return Err(ENOMEM);
        }
        self.buf.try_reserve(used + PADDING).map_err(|_| ENOMEM)?;
        self.buf.extend_from_slice(&data[..used]);
        let Some(n) = end else { return Ok((used, 0)) };
        if n == 0 || n > self.buf.len() {
            return Err(INVALID);
        }
        let unit = &self.buf[..n];
        if c.codec_id == AAC {
            s.audio(c, unit, &mut self.duration_rem, &mut self.aac_count)?
        } else if amr {
            s.duration = amr::duration(c);
            if !data.is_empty() && s.flags & COMPLETE == 0 {
                self.amr.account(c, n);
            }
        } else if c.codec_id == VC1 {
            self.vc1.observe(s, c, unit)?;
        } else {
            s.video(c, unit, &mut self.recovery)?;
        }
        s.frame_offset = s.next_frame_offset;
        s.next_frame_offset = s.cur_offset.saturating_add(n as i64 - prev as i64);
        s.fetch_timestamp = 1;
        // 若刚识别的起始码有部分在上一包中，保留已经消费的那几个字节。
        self.out.clear();
        self.out
            .try_reserve(self.buf.len() - n)
            .map_err(|_| ENOMEM)?;
        self.out.extend_from_slice(&self.buf[n..]);
        std::mem::swap(&mut self.out, &mut self.buf);
        self.out.truncate(n);
        self.out.resize(n + PADDING, 0);
        self.has_slice = false;
        Ok((used, n))
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_parser_parse2(
    p: *mut Context,
    ctx: *mut CodecContext,
    out: *mut *mut u8,
    size: *mut i32,
    buf: *const u8,
    len: i32,
    pts: i64,
    dts: i64,
    pos: i64,
) -> i32 {
    if out.is_null() || size.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用方以独占方式传入解析器、编解码上下文及输出变量。输入缓冲只在本次调用中借用。
    unsafe {
        out.write(null_mut());
        size.write(0);
        let (Some(s), Some(c)) = (p.as_mut(), ctx.as_mut()) else {
            return EINVAL;
        };
        if len < 0
            || len > 0 && buf.is_null()
            || c.codec_id <= 0
            || !(*s.parser).ids.contains(&c.codec_id)
        {
            return EINVAL;
        }
        if s.flags & !(COMPLETE | FETCHED | 2 | 0x1000) != 0 {
            return ENOSYS;
        }
        let input = if len == 0 {
            &[][..]
        } else {
            std::slice::from_raw_parts(buf, len as usize)
        };
        let state = &mut *s.priv_data.cast::<Pending>();
        s.timestamps(len, pts, dts, pos);
        match catch_unwind(AssertUnwindSafe(|| state.push(s, c, input))) {
            Ok(Ok((used, n))) => {
                if n > 0 {
                    out.write(state.out.as_mut_ptr());
                    size.write(n as i32)
                }
                s.cur_offset = s.cur_offset.saturating_add(used as i64);
                used as i32
            }
            result => {
                state.buf.clear();
                state.has_slice = false;
                state.amr = amr::State::default();
                s.fetch_timestamp = 1;
                result.ok().and_then(Result::err).unwrap_or(INVALID)
            }
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_parser_full_picture(p: *const Context) -> i32 {
    // SAFETY: 仅 H.264 解析器提供完整画面标志，私有缓存从初始化一直保留到 close。
    unsafe {
        let Some(s) = p.as_ref() else {
            return -1;
        };
        if !ptr::eq(s.parser, &PARSERS[0]) {
            return -1;
        }
        s.priv_data
            .cast::<Pending>()
            .as_ref()
            .map_or(-1, |state| state.recovery.status())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_first_slice_across_all_split_points() {
        for (hevc, bytes) in [
            (false, &[0u8, 0, 1, 0x65, 0x80, 0, 0, 0, 1, 0x41, 0x80][..]),
            (
                true,
                &[0u8, 0, 1, 0x26, 1, 0x80, 0, 0, 0, 1, 0x02, 1, 0x80][..],
            ),
        ] {
            for i in 0..bytes.len() {
                let mut vcl = false;
                assert_eq!(video_end(&[], &bytes[..i], hevc, &mut vcl), None);
                assert_eq!(
                    video_end(&bytes[..i], &bytes[i..], hevc, &mut vcl),
                    Some(5 + usize::from(hevc))
                );
            }
        }
    }
    #[test]
    fn adts_checks_declared_size() {
        let bytes = [255, 241, 80, 128, 1, 31, 252, 42];
        for i in 0..bytes.len() {
            assert_eq!(aac_end(&bytes[..i], &bytes[i..]), Ok(Some(bytes.len())))
        }
        assert_eq!(aac_end(&[], &bytes[..7]), Ok(None));
        assert_eq!(aac_end(&[], &[0; 12]), Err(INVALID));
    }
}

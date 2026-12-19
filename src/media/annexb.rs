// SPDX-License-Identifier: LGPL-2.1-or-later
//! H.264/HEVC 裸码流按访问单元拆包。每次只读取一个画面和少量前瞻数据，
//! 不按文件总大小分配缓冲区。显示时间戳在解码重排完成后生成。
use super::coded::Syntax;
use super::*;
use rff_core::{ColorRange, Rational};

pub(super) fn detect(fmt: Option<&str>, head: &[u8]) -> Option<CodecId> {
    match fmt {
        Some("h264") => return Some(CodecId::H264),
        Some("hevc" | "h265") => return Some(CodecId::Hevc),
        Some(_) => return None,
        None => {}
    }
    if head.iter().find(|&&b| b != 0) != Some(&1) || !head.starts_with(&[0, 0]) {
        return None;
    }
    for prefix in head.windows(5).filter(|part| part[..3] == [0, 0, 1]) {
        match prefix[3] {
            0x27 | 0x47 | 0x67 => return Some(CodecId::H264),
            0x40 | 0x42 if prefix[4] & 7 != 0 => return Some(CodecId::Hevc),
            // MPEG 视频序列头、图像起始码等不能因后续载荷恰好像 SPS 而误识别。
            n if matches!(n & 31, 6 | 8 | 9 | 12..=15) && n & 128 == 0 => {}
            _ => return None,
        }
    }
    None
}

struct Units<R> {
    reader: R,
    buf: Vec<u8>,
    start: usize,
    eof: bool,
    syntax: Syntax,
    previous_layer: Option<u8>,
    limit: usize,
}

impl<R: Read> Units<R> {
    fn next(&mut self) -> rff_core::Result<(Vec<u8>, bool)> {
        let mut cursor = self.start;
        let mut first = None;
        let mut key = false;
        let mut seen = false;
        let mut pending_layer = false;
        let mut last_mb = None;
        let mut count = 0;
        let end = 'unit: loop {
            while cursor + 6 <= self.buf.len() {
                let Some(offset) = self.buf[cursor..].windows(3).position(|w| w == [0, 0, 1])
                else {
                    cursor = self.buf.len() - 2;
                    break;
                };
                cursor += offset;
                if cursor + 6 > self.buf.len() {
                    break;
                }
                let at = if cursor > self.start && self.buf[cursor - 1] == 0 {
                    cursor - 1
                } else {
                    cursor
                };
                let nal = &self.buf[cursor + 3..];
                // VCL 由首片标志划分。参数集、前缀 SEI 和 AUD 属于下一个画面。
                let (slice, start, prefix, idr) = if self.syntax == Syntax::Vvc {
                    // 独立图像头或者内嵌图像头的切片标志一幅新画面。
                    let kind = nal[1] >> 3;
                    let picture = kind == 19 || (kind <= 11 && nal[2] & 128 != 0);
                    (
                        picture,
                        picture,
                        matches!(kind, 12..=17 | 20 | 23 | 26 | 28 | 29),
                        matches!(kind, 7..=10),
                    )
                } else if self.syntax == Syntax::Hevc {
                    let kind = (nal[0] >> 1) & 63;
                    (
                        kind < 32,
                        nal[2] & 128 != 0,
                        matches!(kind, 32..=35|39|41..=44|48..=55),
                        matches!(kind, 16..=21),
                    )
                } else {
                    let kind = nal[0] & 31;
                    let slice = matches!(kind, 1 | 2 | 5);
                    // 使用首宏块地址回退判断新图像。分散宏块排序时首片地址可以非零。
                    let mut start = nal[1] & 128 != 0;
                    if slice {
                        if nal.len() < 7 && !self.eof {
                            break;
                        }
                        if let Ok(mb) = rusty_h264_common::BitReader::new(&nal[1..]).read_ue() {
                            start = last_mb.is_some_and(|prev| mb <= prev);
                            last_mb = Some(mb);
                        }
                    }
                    (slice, start, matches!(kind,6..=9|14..=18), kind == 5)
                };
                if seen && (prefix || slice && start) {
                    break 'unit at;
                }
                first.get_or_insert(at);
                count += 1;
                if count > 4096 {
                    return Err(Error::invalid("访问单元内的 NAL 数目过多"));
                }
                key |= idr;
                if self.syntax == Syntax::Vvc && slice {
                    // 多层画面按层号递增排列。提升层不单独递增解码时间戳，
                    // 直到再次遇到相同或更低的层号才提交已收集的图像单元。
                    let layer = nal[0] & 63;
                    pending_layer = self.previous_layer.is_some_and(|last| layer > last);
                    self.previous_layer = Some(layer);
                    seen = !pending_layer;
                } else {
                    seen |= slice;
                }
                cursor += 3;
            }
            if self.eof {
                if !seen && !pending_layer {
                    return Err(if self.start == self.buf.len() {
                        Error::Eof
                    } else {
                        Error::invalid("裸码流缺少完整的图像切片")
                    });
                }
                break self.buf.len();
            }
            if self.start > 0 {
                self.buf.copy_within(self.start.., 0);
                self.buf.truncate(self.buf.len() - self.start);
                cursor -= self.start;
                if let Some(at) = &mut first {
                    *at -= self.start;
                }
                self.start = 0;
            }
            let remaining = self.limit.saturating_sub(self.buf.len());
            if remaining == 0 {
                return Err(Error::invalid("裸码流单帧超过内存预算"));
            }
            let mut chunk = [0_u8; 32768];
            let n = self.reader.read(&mut chunk[..remaining.min(32768)])?;
            self.eof = n == 0;
            self.buf
                .try_reserve(n)
                .map_err(|_| Error::invalid("无法分配码流缓冲区"))?;
            self.buf.extend_from_slice(&chunk[..n]);
        };
        let at = first.ok_or_else(|| Error::invalid("无效的 Annex B 码流"))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(end - at)
            .map_err(|_| Error::invalid("无法分配图像包"))?;
        bytes.extend_from_slice(&self.buf[at..end]);
        self.start = end;
        Ok((bytes, key))
    }
}

struct Input {
    units: Units<File>,
    queued: std::collections::VecDeque<(Vec<u8>, bool)>,
    stream: Stream,
    next: i64,
    step: i64,
    emit_pts: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum CopyClock {
    Decode,
    Container,
    Checksum,
}

// 对齐上游 extract_extradata_h2645：按 3 字节 00 00 01 切分保留 raw_data（含下一 4 字节起始码前导 0），
// 每个参数集前统一写入 4 字节起始码 00 00 00 01，且要求存在 SPS（HEVC 同时要求 VPS）。
fn extract_extradata(data: &[u8], syntax: Syntax) -> Vec<u8> {
    let mut positions = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i..i + 3] == [0, 0, 1] {
            positions.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    let mut has_sps = false;
    let mut has_vps = false;
    for (idx, &pos) in positions.iter().enumerate() {
        let body = pos + 3;
        let end = positions.get(idx + 1).copied().unwrap_or(data.len());
        if body >= end {
            continue;
        }
        let keep = match syntax {
            Syntax::Avc => {
                let kind = data[body] & 31;
                if kind == 7 {
                    has_sps = true;
                }
                matches!(kind, 7 | 8)
            }
            Syntax::Hevc => {
                let kind = (data[body] >> 1) & 63;
                if kind == 32 {
                    has_vps = true;
                } else if kind == 33 {
                    has_sps = true;
                }
                matches!(kind, 32..=34)
            }
            Syntax::Vvc => false,
        };
        if keep {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&data[body..end]);
        }
    }
    let valid = match syntax {
        Syntax::Avc => has_sps,
        Syntax::Hevc => has_sps && has_vps,
        Syntax::Vvc => false,
    };
    if valid { out } else { Vec::new() }
}

pub(super) fn open(
    file: File,
    codec: CodecId,
    fps: Option<(i32, i32)>,
    max_alloc: Option<usize>,
    clock: CopyClock,
) -> Result<(Box<dyn Demuxer>, bool)> {
    let mut units = Units {
        reader: file,
        buf: Vec::new(),
        start: 0,
        eof: false,
        previous_layer: None,
        syntax: match codec {
            CodecId::Hevc => Syntax::Hevc,
            CodecId::H264 => Syntax::Avc,
            _ => return Err("不支持该裸流编码".into()),
        },
        limit: (limits::memory_bytes() / 16).min(max_alloc.unwrap_or(usize::MAX)),
    };
    let first = units.next()?;
    let mut queued = std::collections::VecDeque::new();
    let mut timing = None;
    let mut delay = 0i32;
    let mut probe_b = false;
    let mut stream = Stream::new(0, codec);
    stream.codec_string = Some("Annex B".into());
    if units.syntax == Syntax::Hevc {
        let data = &first.0;
        let (s, fmt) = crate::avformat::decoder::check_hevc_sequence(data, true)
            .map_err(|_| "HEVC 头损坏、格式不支持或尺寸超出预算")?
            .ok_or("HEVC 缺少序列参数集")?;
        (stream.width, stream.height) = s.output_size();
        stream.pixel_format = Some(fmt);
        if let Some(v) = s.vui {
            if v.sar_width > 0 && v.sar_height > 0 {
                stream.pixel_aspect = Some((v.sar_width.into(), v.sar_height.into()));
            } else if let Some(sar) = coded::hevc_vui_sar(data) {
                stream.pixel_aspect = Some(sar);
            }
            if v.timing_info_present && v.time_scale > 0 && v.num_units_in_tick > 0 {
                let gcd = crate::av_gcd(v.time_scale.into(), v.num_units_in_tick.into()) as u32;
                timing = Some((
                    (v.time_scale / gcd).try_into()?,
                    (v.num_units_in_tick / gcd).try_into()?,
                ));
            }
            stream.color.primaries = v.colour_primaries.into();
            stream.color.transfer = v.transfer_characteristics.into();
            stream.color.matrix = v.matrix_coeffs.into();
            stream.color_range = if v.video_full_range_flag {
                ColorRange::Full
            } else {
                ColorRange::Limited
            };
        }
    } else {
        let data = &first.0;
        let info = crate::video::avc::inspect(data)?.ok_or("H.264 缺少序列参数集")?;
        (stream.width, stream.height) = info.size;
        stream.pixel_format = Some(info.format);
        let (rate, explicit) = crate::avformat::decoder::avc_sequence_with_delay(data, &mut stream);
        timing = rate;
        if let Some(d) = explicit {
            delay = d;
        } else if clock == CopyClock::Checksum {
            probe_b = true;
        }
    }
    queued.push_back(first);
    if probe_b {
        // 对齐上游 demux.c/h264_slice.c：SPS 无 bitstream_restriction 时按前瞻帧中的 B 片设置 has_b_frames=1。
        let mut probed_bytes = queued[0].0.len();
        let probe_cap = (limits::memory_bytes() / 16).min(8 << 20);
        if crate::avformat::decoder::avc_has_b_slice(&queued[0].0) {
            delay = 1;
        } else {
            for _ in 1..16 {
                if probed_bytes >= probe_cap {
                    break;
                }
                match units.next() {
                    Ok(au) => {
                        let has_b = crate::avformat::decoder::avc_has_b_slice(&au.0);
                        probed_bytes = probed_bytes.saturating_add(au.0.len());
                        queued.push_back(au);
                        if has_b {
                            delay = 1;
                            break;
                        }
                    }
                    Err(Error::Eof) => break,
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
    let data = &queued[0].0;
    crate::video::check_size((stream.width, stream.height))?;
    let (num, den) = fps.or(timing).unwrap_or((25, 1));
    if num <= 0 || den <= 0 {
        return Err("无效的裸视频帧率".into());
    }
    // H.264 VUI 按场计时。参照 av_guess_frame_rate，若场率接近裸流默认
    // 的 25 fps，保留场时间基，每个完整的逐行画面占两个时间刻度。
    let fields = fps.is_none()
        && units.syntax == Syntax::Avc
        && timing.is_some()
        && (1.0 - 25.0 * f64::from(den) / (2.0 * f64::from(num))).abs() <= 0.1;
    let field_step = if fields { 2 } else { 1 };
    let (tb, step, next, emit_pts) = match clock {
        CopyClock::Checksum => {
            stream.extradata = extract_extradata(data, units.syntax);
            let frame_ticks = (1_200_000i128 * i128::from(den) * i128::from(field_step)
                + i128::from(num) / 2)
                / i128::from(num);
            let step = i64::try_from(frame_ticks.max(1)).map_err(|_| "视频时间基溢出")?;
            let start = -i64::from(delay.max(0)).saturating_mul(step);
            (Rational::new(1, 1_200_000), step, start, delay == 0)
        }
        CopyClock::Container => {
            let ticks = num.checked_mul(field_step).ok_or("视频时间基溢出")?;
            let gcd = crate::av_gcd(den.into(), ticks.into()) as i32;
            (
                Rational::new(den / gcd, ticks / gcd),
                i64::from(field_step),
                0,
                true,
            )
        }
        CopyClock::Decode => {
            let ticks = num.checked_mul(field_step).ok_or("视频时间基溢出")?;
            let gcd = crate::av_gcd(den.into(), ticks.into()) as i32;
            (
                Rational::new(den / gcd, ticks / gcd),
                i64::from(field_step),
                0,
                false,
            )
        }
    };
    stream.time_base = tb;
    Ok((
        Box::new(Input {
            units,
            queued,
            stream,
            next,
            step,
            emit_pts,
        }),
        false,
    ))
}

// 仅用于 VVC 裸流复制，不将其伪装成 HEVC 交给解码器。
pub(super) fn vvc(file: File, job: &Job) -> Result<(Box<dyn Demuxer>, bool)> {
    job.access.format("vvc")?;
    if job.access.has_pixel_limit() {
        return Err("VVC 尚不能校验输入像素上限".into());
    }
    let mut units = Units {
        reader: file,
        buf: Vec::new(),
        start: 0,
        eof: false,
        previous_layer: None,
        syntax: Syntax::Vvc,
        limit: (limits::memory_bytes() / 16).min(job.access.alloc.unwrap_or(usize::MAX)),
    };
    let first = units.next()?;
    if !rff_format::avc::split_annexb(&first.0)
        .iter()
        .any(|n| n.len() > 2 && n[0] & 0xc0 == 0 && n[1] >> 3 == 15 && n[1] & 7 != 0)
    {
        return Err("VVC 缺少有效的序列参数集".into());
    }
    let mut stream = Stream::new(0, CodecId::None);
    stream.media_type = MediaType::Video;
    stream.codec_string = Some("vvc".into());
    let (num, den) = job.raw.fps.unwrap_or((25, 1));
    stream.time_base = Rational::new(den, num);
    Ok((
        Box::new(Input {
            units,
            queued: std::collections::VecDeque::from([first]),
            stream,
            next: 0,
            step: 1,
            emit_pts: false,
        }),
        false,
    ))
}

impl Demuxer for Input {
    fn read_header(&mut self) -> rff_core::Result<Vec<Stream>> {
        Ok(vec![self.stream.clone()])
    }
    fn read_packet(&mut self) -> rff_core::Result<Packet> {
        let (bytes, key) = match self.queued.pop_front() {
            Some(f) => f,
            None => self.units.next()?,
        };
        let mut p = Packet::from_data(0, bytes);
        p.time_base = self.stream.time_base;
        p.duration = self.step;
        p.flags.keyframe = key;
        p.dts = Some(self.next);
        if self.emit_pts {
            p.pts = Some(self.next);
        }
        self.next = self
            .next
            .checked_add(self.step)
            .ok_or_else(|| Error::invalid("解码时间戳溢出"))?;
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 用极短的 read 模拟起始码和片头跨越任意读取边界。
    struct Chunks<'a>(&'a [u8], usize);
    impl Read for Chunks<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let len = self.1.min(buf.len());
            self.0.read(&mut buf[..len])
        }
    }

    fn units(input: &[u8], chunk: usize, hevc: bool) -> Units<Chunks<'_>> {
        Units {
            reader: Chunks(input, chunk),
            buf: Vec::new(),
            start: 0,
            eof: false,
            previous_layer: None,
            syntax: if hevc { Syntax::Hevc } else { Syntax::Avc },
            limit: 65_536,
        }
    }

    #[test]
    fn headers_identify_codec_without_claiming_other_formats() {
        let data = [0, 0, 1, 9, 240, 0, 0, 0, 1, 0x67, 100];
        assert_eq!(detect(None, &data), Some(CodecId::H264));
        assert_eq!(detect(Some("rawvideo"), &data), None);
        assert_eq!(detect(None, &[0, 0, 0, 1, 0x40, 1]), Some(CodecId::Hevc));
        assert_eq!(detect(None, &[0, 0, 1, 0x40, 0]), None);
        assert_eq!(detect(None, &[0, 0, 1, 0xb3, 1, 0, 0, 1, 0x67, 1]), None);
    }

    #[test]
    fn h264_split_slices_and_access_unit_delimiter() {
        let key = [
            0, 0, 0, 1, 0x67, 100, 0, 0, 1, 0x65, 0x80, 17, 0, 0, 1, 0x65, 0x40, 22,
        ];
        let p = [0, 0, 0, 1, 9, 0xf0, 0, 0, 1, 0x41, 0x80, 32];
        let q = [0, 0, 1, 0x41, 0x80, 42];
        let bytes = [&key[..], &p, &q].concat();
        for chunk in 1..=bytes.len() {
            let mut u = units(&bytes, chunk, false);
            assert_eq!(u.next().unwrap(), (key.to_vec(), true));
            assert_eq!(u.next().unwrap(), (p.to_vec(), false));
            assert_eq!(u.next().unwrap(), (q.to_vec(), false));
            assert!(matches!(u.next(), Err(Error::Eof)));
        }
    }

    #[test]
    fn hevc_keeps_suffix_sei_with_picture() {
        let first = [
            0, 0, 1, 0x26, 1, 128, 0, 0, 1, 0x26, 1, 48, 0, 0, 1, 80, 1, 42,
        ];
        let second = [0, 0, 1, 78, 1, 7, 0, 0, 1, 2, 1, 128];
        let input = [&first[..], &second].concat();
        for chunk in 1..=input.len() {
            let mut u = units(&input, chunk, true);
            assert_eq!(u.next().unwrap(), (first.to_vec(), true));
            assert_eq!(u.next().unwrap(), (second.to_vec(), false));
            assert!(matches!(u.next(), Err(Error::Eof)));
        }
    }

    #[test]
    fn malformed_and_oversize_units_fail_early() {
        for bytes in [&[0, 0, 0, 1, 0x65][..], &[0, 0, 1, 0x67, 7, 8]] {
            assert!(matches!(
                units(bytes, 1, false).next(),
                Err(Error::InvalidData(_))
            ));
        }
        let mut packet = units(&[0; 1024], 32, false);
        packet.limit = 128;
        assert!(packet.next().is_err());
        assert!(packet.buf.len() <= 128);
        assert!(
            units(&[0, 0, 1, 9, 240].repeat(4097), 8192, false)
                .next()
                .is_err()
        );
    }

    #[test]
    fn extract_extradata_matches_h2645_bsf_rules() {
        // SEI(4B) + SPS(4B) + PPS(4B) + IDR(3B)：SPS 后紧跟 4 字节起始码，raw_data 保留前导 0x00。
        let au = [
            0, 0, 0, 1, 0x06, 0x05, 0x80, 0, 0, 0, 1, 0x27, 0x4d, 0x40, 0x28, 0, 0, 0, 1, 0x28,
            0xde, 0x09, 0xc8, 0, 0, 1, 0x25, 0xb8,
        ];
        assert_eq!(
            extract_extradata(&au, Syntax::Avc),
            [
                0, 0, 0, 1, 0x27, 0x4d, 0x40, 0x28, 0, 0, 0, 0, 1, 0x28, 0xde, 0x09, 0xc8
            ]
        );
        // 仅有 PPS 缺少 SPS 时返回空。
        assert!(
            extract_extradata(&[0, 0, 0, 1, 0x28, 0xde, 0, 0, 1, 0x25, 0x80], Syntax::Avc)
                .is_empty()
        );
        // HEVC 同时要求 VPS 与 SPS。
        assert!(extract_extradata(&[0, 0, 0, 1, 0x42, 0x01, 0x01], Syntax::Hevc).is_empty());
        assert_eq!(
            extract_extradata(
                &[0, 0, 0, 1, 0x40, 0x01, 1, 0, 0, 1, 0x42, 0x01, 2],
                Syntax::Hevc
            ),
            [0, 0, 0, 1, 0x40, 0x01, 1, 0, 0, 0, 1, 0x42, 0x01, 2]
        );
    }
}

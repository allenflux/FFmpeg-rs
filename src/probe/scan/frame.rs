//! 每个被选中的流只有一个解码器。视频延迟输出时按显示时间戳匹配源包元数据，
//! 不在重排队列中保留图像或压缩数据。音频则按容器的有效时长裁去编码填充。
use super::*;
use rff_codec::{CodecParams, CodecRegistry, Decoder};
use rff_core::Frame;
use std::collections::VecDeque;

#[derive(Clone, Copy, Default)]
pub(super) struct Info {
    pub index: usize,
    pub serial: u64,
    pub stream_id: Option<u8>,
    pub pts: Option<i64>,
    pub dts: Option<i64>,
    pub duration: i64,
    pub pos: Option<u64>,
    pub size: usize,
    pub key: bool,
    pub skip: u64,
    pub discard: bool,
    pub padding: u64,
    pub vorbis_window: bool,
    picture: Option<&'static str>,
    sei: bool,
}

fn timestamp(v: Option<i64>, tb: f64) -> Option<String> {
    v.map(|v| format!("{:.6}", v as f64 * tb))
}

fn clock(stream: &Stream) -> (f64, i64) {
    if stream.codec_id == CodecId::Mp3
        && stream.sample_rate > 0
        && stream.time_base.num == 1
        && stream.time_base.den == stream.sample_rate as i32
    {
        return (1. / 14112000., 14112000 / i64::from(stream.sample_rate));
    }
    (stream.time_base.as_f64(), 1)
}

impl Info {
    pub fn new(p: &Packet, s: &Stream, pos: Option<u64>, size: usize) -> Self {
        let skip = if s.codec_id == CodecId::Aac
            && p.pts.is_some_and(|v| v < 0)
            && p.time_base.num == 1
            && p.time_base.den == s.sample_rate as i32
        {
            p.pts
                .unwrap_or(0)
                .unsigned_abs()
                .min(p.duration.max(0) as u64)
        } else {
            0
        };
        Self {
            index: p.stream_index,
            serial: 0,
            stream_id: None,
            pts: p.pts,
            dts: p.dts,
            duration: p.duration,
            pos,
            size,
            key: p.flags.keyframe,
            skip,
            discard: skip > 0 && skip >= p.duration.max(0) as u64,
            padding: u64::from(p.discard_padding),
            vorbis_window: false,
            picture: None,
            sei: false,
        }
    }
    fn timestamps(&self, s: &Stream, frame: bool, row: &mut Row) {
        let (tb, unit) = clock(s);
        let scale = |v: i64| v.saturating_mul(unit);
        let pts = self.pts.map(scale);
        let dts = self.dts.map(scale);
        let duration = (self.duration > 0).then(|| scale(self.duration));
        row.add("pts", pts);
        row.add("pts_time", timestamp(pts, tb));
        row.add(if frame { "pkt_dts" } else { "dts" }, dts);
        row.add(
            if frame { "pkt_dts_time" } else { "dts_time" },
            timestamp(dts, tb),
        );
        if frame {
            row.add("best_effort_timestamp", pts.or(dts));
            row.add("best_effort_timestamp_time", timestamp(pts.or(dts), tb));
        }
        row.add("duration", duration);
        row.add("duration_time", timestamp(duration, tb));
    }
    pub fn packet(&self, s: &Stream, opts: &Options, data: &[u8]) -> io::Result<Row> {
        let mut row = Row::default();
        row.add("codec_type", s.media_type.to_string());
        row.add("stream_index", self.index);
        self.timestamps(s, false, &mut row);
        row.add("size", self.size.to_string());
        row.add("pos", self.pos.map(|p| p.to_string()));
        // 预卷只附带要跳过的采样数，不能据此将整个包标记为丢弃。
        let discard = self.discard;
        row.add(
            "flags",
            match (self.key, discard) {
                (true, true) => "KD_",
                (true, false) => "K__",
                (false, true) => "_D_",
                _ => "___",
            },
        );
        row.finish(&opts.packet, Map::new(), Map::new());
        if opts.show_data && opts.packet.entries.contains("data") {
            row.add("data", dump(data, opts)?);
        }
        if let Some(initial) = &opts.data_hash
            && opts.packet.entries.contains("data_hash")
        {
            row.add("data_hash", data_hash(initial, data));
        }
        if let Some(id) = self.stream_id {
            side(
                &mut row,
                &opts.packet.side,
                opts,
                json!({"side_data_type":"MPEGTS Stream ID","id":id}),
            );
        }
        if self.skip != 0 || self.padding != 0 {
            side(
                &mut row,
                &opts.packet.side,
                opts,
                json!({
                    "side_data_type":"Skip Samples","skip_samples":self.skip,"discard_padding":self.padding,
                    "skip_reason":0,"discard_reason":0
                }),
            );
        }
        Ok(row)
    }
    fn frame(&self, s: &Stream, f: &Frame, opts: &Options, samples: usize) -> Row {
        let mut row = Row::default();
        row.add("media_type", s.media_type.to_string());
        row.add("stream_index", self.index);
        row.add("key_frame", u8::from(self.key));
        self.timestamps(s, true, &mut row);
        row.add("pkt_pos", self.pos.map(|pos| pos.to_string()));
        row.add("pkt_size", self.size.to_string());
        match f {
            Frame::Video(v) => {
                row.add("width", v.width);
                row.add("height", v.height);
                row.add("pix_fmt", v.format.name());
                let (n, d) = s.pixel_aspect.unwrap_or((1, 1));
                row.add("sample_aspect_ratio", format!("{n}:{d}"));
                row.add("pict_type", self.picture);
                details::colors(&mut row, s);
            }
            Frame::Audio(a) => {
                let format = match s.codec_id {
                    CodecId::Aac | CodecId::Mp3 | CodecId::Vorbis | CodecId::Opus => "fltp",
                    _ => a.format.name(),
                };
                row.add("sample_fmt", format);
                row.add("nb_samples", samples);
                row.add("channels", a.channels);
                let layout = match (s.codec_id, a.channels) {
                    (CodecId::Pcm, _) => None,
                    (_, 1) => Some("mono"),
                    (_, 2) => Some("stereo"),
                    (_, 6) => Some("5.1"),
                    (_, 8) => Some("7.1"),
                    _ => None,
                };
                row.add("channel_layout", layout);
            }
        }
        row.finish(&opts.frame, Map::new(), Map::new());
        if self.sei {
            side(
                &mut row,
                &opts.frame.side,
                opts,
                json!({"side_data_type":"H.26[45] User Data Unregistered SEI message"}),
            );
        }
        row
    }
}

// 读 H.264 slice_header 中的前两个无符号 Exp-Golomb 码即可确定 I/P/B，
// 只允许短码，避免畸形的全零输入触发超长移位。
fn picture_type(payload: &[u8]) -> Option<&'static str> {
    let mut bits = payload
        .iter()
        .take(10)
        .flat_map(|v| (0..8).rev().map(move |i| (v >> i) & 1));
    let mut unsigned = || -> Option<u32> {
        let mut zeros = 0;
        while bits.next()? == 0 {
            zeros += 1;
            if zeros > 30 {
                return None;
            }
        }
        let mut n = 1u32;
        for _ in 0..zeros {
            n = (n << 1) | u32::from(bits.next()?);
        }
        Some(n - 1)
    };
    unsigned()?;
    let kind = unsigned()?;
    (kind < 10).then_some(["P", "B", "I", "SP", "SI"][(kind % 5) as usize])
}

fn annotate(info: &mut Info, codec: CodecId, data: &[u8]) {
    match codec {
        CodecId::H264 => {
            for (i, marker) in data.windows(4).enumerate() {
                if marker[..3] != [0, 0, 1] {
                    continue;
                }
                let payload = &data[i + 4..];
                match marker[3] & 31 {
                    6 if payload.first() == Some(&5) => info.sei = true,
                    1 | 5 => {
                        info.picture = picture_type(payload);
                        break;
                    }
                    _ => {}
                }
            }
        }
        CodecId::RawVideo | CodecId::Png | CodecId::Jpeg | CodecId::Webp => {
            info.picture = Some("I");
            info.key = true;
        }
        _ if info.key => info.picture = Some("I"),
        _ => {}
    }
}

pub(super) struct Reader {
    decoder: Box<dyn Decoder>,
    recent: VecDeque<Info>,
    release: VecDeque<(u64, Option<i64>)>,
    delay: Option<usize>,
    pending: VecDeque<Row>,
}

impl Reader {
    pub fn new(s: &Stream) -> io::Result<Self> {
        if s.media_type == MediaType::Video && s.width > 0 && s.height > 0 {
            crate::video::check_size((s.width, s.height)).map_err(invalid)?;
        }
        if s.codec_id == CodecId::H264 && !s.extradata.is_empty() {
            if s.extradata[0] == 1 {
                let cfg = rff_format::avc::parse_avcc(&s.extradata)
                    .ok_or_else(|| invalid("无效的 avcC"))?;
                if !cfg.headers_annexb.is_empty() {
                    crate::avformat::decoder::check_annexb(&cfg.headers_annexb).map_err(invalid)?;
                }
            } else {
                crate::avformat::decoder::check_annexb(&s.extradata).map_err(invalid)?;
            }
        }
        if s.media_type == MediaType::Audio && (s.channels > 64 || s.sample_rate > 768000) {
            return Err(invalid("音频参数超出安全范围"));
        }
        let mut reg = CodecRegistry::new();
        rff_codec_h264::register(&mut reg);
        rff_codec_hevc::register(&mut reg);
        rff_codec_rawvideo::register(&mut reg);
        rff_codec_vp9::register(&mut reg);
        crate::video::register_images(&mut reg);
        rff_codec_pcm::register(&mut reg);
        crate::aac::register(&mut reg);
        rff_codec_mp3::register(&mut reg);
        rff_codec_flac::register(&mut reg);
        rff_codec_opus::register(&mut reg);
        rff_codec_vorbis::register(&mut reg);
        let decoder: Box<dyn Decoder> =
            if let Some(high10) = crate::video::avc::Avc::container(s, false).map_err(invalid)? {
                Box::new(high10)
            } else {
                let mut decoder = reg.find_decoder(s.codec_id).map_err(invalid)?;
                decoder
                    .configure(&CodecParams {
                        codec_id: s.codec_id,
                        width: s.width,
                        height: s.height,
                        pixel_format: s.pixel_format,
                        sample_rate: s.sample_rate,
                        channels: s.channels,
                        sample_format: s.sample_format,
                        extradata: s.extradata.clone(),
                    })
                    .map_err(invalid)?;
                decoder
            };
        Ok(Self {
            decoder,
            recent: VecDeque::new(),
            release: VecDeque::new(),
            delay: None,
            pending: VecDeque::new(),
        })
    }

    pub fn submit<W: Write>(
        &mut self,
        s: &Stream,
        input: Option<(&Packet, Info)>,
        events: &mut Events<W>,
        stats: &mut Counts,
    ) -> io::Result<()> {
        if let Some((pkt, mut info)) = input {
            if s.codec_id == CodecId::H264 {
                crate::avformat::decoder::check_annexb(&pkt.data).map_err(invalid)?;
            }
            if events.opts.frame.enabled() {
                annotate(&mut info, s.codec_id, &pkt.data);
            }
            self.decoder.send_packet(pkt).map_err(invalid)?;
            if self.recent.len() >= 128 {
                self.recent.pop_front();
            }
            self.recent.push_back(info);
            if s.media_type == MediaType::Video {
                if self.release.len() >= 128 {
                    self.release.pop_front();
                }
                // 遇到新关键帧时 RFF 可能一次释放整个上一组画面。此时只暂存
                // 元数据行，等对应包的解码时间可用后再与其他流交错输出。
                if let Some(mut row) = self.pending.pop_front() {
                    for (key, value) in &mut row.0 {
                        match *key {
                            "pkt_dts" => *value = json!(info.dts),
                            "pkt_dts_time" => {
                                *value = json!(timestamp(info.dts, s.time_base.as_f64()))
                            }
                            _ => {}
                        }
                    }
                    events.emit(info.serial, "frame", row)?;
                } else {
                    self.release.push_back((info.serial, info.dts));
                }
            }
        } else {
            while let Some(row) = self.pending.pop_front() {
                events.emit(events.serial, "frame", row)?;
            }
            self.decoder.flush();
        };
        for _ in 0..65536 {
            let frame = match self.decoder.receive_frame() {
                Ok(v) => v,
                Err(Error::Again | Error::Eof) => return Ok(()),
                Err(e) => return Err(invalid(e)),
            };
            let pos = self
                .recent
                .iter()
                .position(|info| info.pts == frame.pts())
                .unwrap_or(0);
            let mut info = self.recent.remove(pos).unwrap_or_else(|| Info {
                index: s.index,
                pts: frame.pts(),
                ..Info::default()
            });
            let mut samples = 0;
            let mut wait_for_dts = false;
            match &frame {
                Frame::Audio(a) => {
                    // Vorbis 解码器可能把过渡窗的样本提前交给上一帧。逐帧报告
                    // 以相邻两包的窗长之和除以四，保持与 Ogg 颗粒位置一致。
                    samples = if info.vorbis_window && info.duration > 0 {
                        info.duration as usize
                    } else {
                        a.samples
                    };
                    if s.codec_id == CodecId::Aac
                        && info.duration > 0
                        && s.time_base.num == 1
                        && s.time_base.den == a.sample_rate as i32
                    {
                        samples = samples
                            .min((info.duration as usize).saturating_add(info.padding as usize));
                    }
                    if info.vorbis_window
                        && let Some(pts) = info.pts.filter(|&x| x < 0)
                    {
                        info.skip = info.skip.max(pts.unsigned_abs());
                    }
                    if info.skip != 0 || info.padding != 0 {
                        samples = samples
                            .saturating_sub(info.skip as usize)
                            .saturating_sub(info.padding as usize);
                        // 跳过量按输出采样率计数。HE-AAC 开启 SBR 后，轨道时钟仍可能
                        // 使用核心采样率，不能直接将采样数加到 pts 上。
                        let ticks = |n: i64| {
                            let scale = i64::from(a.sample_rate) * i64::from(s.time_base.num);
                            if scale > 0 && s.time_base.den > 0 {
                                crate::av_rescale(n, i64::from(s.time_base.den), scale)
                            } else {
                                n
                            }
                        };
                        let skipped = ticks(info.skip.min(i64::MAX as u64) as i64);
                        info.pts = info.pts.map(|ts| ts.saturating_add(skipped));
                        info.dts = info.pts;
                        info.duration = ticks(samples as i64);
                    }
                    if samples == 0 {
                        continue;
                    }
                }
                Frame::Video(v) => {
                    crate::video::check_size((v.width, v.height)).map_err(invalid)?;
                    // 原接口的 pkt_dts 是释放当前显示帧的压缩包 DTS。按第一帧实际
                    // 进入显示队列的时刻定位，末尾排空没有对应的输入包。
                    if self.delay.is_none() {
                        let delay = self
                            .release
                            .iter()
                            .position(|(_, t)| t.is_some() && *t == v.pts)
                            .or_else(|| {
                                let first = self.release.front()?.1?;
                                let diff = v.pts?.saturating_sub(first);
                                (info.duration > 0)
                                    .then(|| (diff / info.duration).clamp(0, 16) as usize)
                            })
                            .unwrap_or(0)
                            .min(self.release.len());
                        self.release.drain(..delay);
                        self.delay = Some(delay);
                    }
                    wait_for_dts = input.is_some() && self.release.is_empty();
                    (info.serial, info.dts) =
                        self.release.pop_front().unwrap_or((events.serial, None));
                    info.pts = v.pts.or(info.pts);
                }
            }
            stats.frames = stats.frames.saturating_add(1);
            if events.opts.frame.enabled() {
                let row = info.frame(s, &frame, events.opts, samples);
                if wait_for_dts {
                    if self.pending.len() >= 128 {
                        return Err(invalid("视频重排超出预算"));
                    }
                    self.pending.push_back(row);
                } else {
                    events.emit(info.serial, "frame", row)?;
                }
            }
        }
        Err(invalid("单次解码返回过多帧"))
    }
}

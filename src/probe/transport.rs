//! 直接从 Y4M 头或 MPEG-TS 的首尾时间戳获取视频信息，无需解码画面。

use super::scan::transport as psi;
use super::{Map, Options, Report, Row, Value, rate};
use rff_core::{CodecId, MediaType, PixelFormat};
use rff_format::{Stream, avc, hvc};
use std::io::{self, Cursor, Read, Seek, SeekFrom};

fn invalid(reason: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}

// H.264 和 HEVC 的像素布局由 SPS 给出。解析失败时不猜测色度或位深。
fn pixel_format(chroma: u32, depth: u32) -> Option<String> {
    let prefix = match chroma {
        0 => "gray",
        1 => "yuv420p",
        2 => "yuv422p",
        3 => "yuv444p",
        _ => return None,
    };
    match depth {
        8 => Some(prefix.to_owned()),
        9..=16 => Some(format!("{prefix}{depth}le")),
        _ => None,
    }
}

pub(super) fn pixels(codec: &str, data: &[u8]) -> Option<String> {
    match codec {
        "h264" => {
            let (chroma, extra, _) = avc::sps_chroma_depth(avc::find_sps_annexb(data)?)?;
            pixel_format(chroma, extra.checked_add(8)?)
        }
        "hevc" => {
            let sps = hvc::sps_info(hvc::find_nal_annexb(data, 33)?)?;
            pixel_format(sps.chroma_format_idc.into(), sps.bit_depth_luma.into())
        }
        _ => None,
    }
}

#[derive(Clone, Default)]
struct Timing {
    start: Option<i64>,
    last: Option<i64>,
    last_dts: Option<i64>,
    step: Option<i64>,
    pixels: Option<String>,
}

impl Timing {
    fn record(&mut self, stream: &mut Stream, packet: &rff_core::Packet) {
        let Some(pts) = packet.pts else { return };
        self.start = Some(self.start.map_or(pts, |first| first.min(pts)));
        self.last = Some(self.last.map_or(pts, |last| last.max(pts)));
        if stream.media_type == MediaType::Video {
            if self.pixels.is_none() {
                self.pixels = pixels(stream.codec_id.name(), &packet.data);
            }
            // 含 B 帧的视频 PTS 不单调，帧间距依据解码时间戳。
            if let (Some(prev), Some(next)) = (self.last_dts, packet.dts)
                && next > prev
            {
                self.step = Some(self.step.map_or(next - prev, |s| s.min(next - prev)));
            }
            self.last_dts = packet.dts;
        } else if stream.codec_id == CodecId::Aac && packet.data.len() >= 7 {
            let header = &packet.data[..7];
            if header[0] == 0xff && header[1] & 0xf6 == 0xf0 {
                // ADTS 的采样率索引和声道数横跨两个字节。
                let index = (header[2] >> 2) & 15;
                let rates = [
                    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025,
                    8000, 7350,
                ];
                if let Some(&rate) = rates.get(index as usize) {
                    stream.sample_rate = rate;
                    stream.channels = u16::from(((header[2] & 1) << 2) | (header[3] >> 6));
                    self.step = Some(90_000 * 1024 / i64::from(rate));
                }
            }
        }
    }

    fn end(&self) -> Option<i64> {
        self.last?.checked_add(self.step?)
    }
}

fn y4m(stream: &Stream, header_bytes: usize, size: u64) -> io::Result<Timing> {
    let (w, h) = (u64::from(stream.width), u64::from(stream.height));
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let chroma = match stream.pixel_format {
        Some(PixelFormat::Yuv420p) => cw * ch,
        Some(PixelFormat::Yuv422p) => cw * h,
        Some(PixelFormat::Yuv444p) => w * h,
        _ => return Err(invalid("不支持的 Y4M 像素格式")),
    };
    // read_header 已验证宽高与每帧容量。标准 Y4M 每帧带六字节 FRAME 换行标记。
    let bytes_per_frame = w * h + 2 * chroma + 6;
    let count = size.saturating_sub(header_bytes as u64) / bytes_per_frame;
    Ok(Timing {
        start: Some(0),
        last: (count as i64).checked_sub(1),
        step: Some(1),
        pixels: stream.pixel_format.map(|f| f.name().to_owned()),
        ..Timing::default()
    })
}

fn stream_row(stream: &Stream, timing: &Timing, opts: &Options) -> Row {
    let mut row = Row::default();
    let tb = stream.time_base;
    row.add("index", stream.index);
    row.add("codec_name", stream.codec_id.name());
    row.add("codec_type", stream.media_type.to_string());
    let fps = if stream.media_type == MediaType::Video {
        row.add("width", stream.width);
        row.add("height", stream.height);
        row.add("pix_fmt", timing.pixels.clone());
        timing.step.map(|step| {
            let (mut x, mut y) = (i64::from(tb.den), i64::from(tb.num) * step);
            let (den, num) = (y, x);
            while y != 0 {
                (x, y) = (y, x % y);
            }
            format!("{}/{}", num / x, den / x)
        })
    } else {
        if stream.sample_rate > 0 {
            row.add("sample_rate", stream.sample_rate.to_string());
        }
        if stream.channels > 0 {
            row.add("channels", stream.channels);
            row.add(
                "channel_layout",
                match stream.channels {
                    1 => Some("mono"),
                    2 => Some("stereo"),
                    6 => Some("5.1"),
                    8 => Some("7.1"),
                    _ => None,
                },
            );
        }
        row.add("initial_padding", 0);
        row.add(
            "seek_preroll",
            if stream.codec_id == CodecId::Aac {
                1024
            } else {
                0
            },
        );
        None
    }
    .unwrap_or_else(|| "0/0".into());
    row.add("r_frame_rate", fps.as_str());
    row.add("avg_frame_rate", fps);
    row.add("time_base", tb.to_string());
    row.add("start_pts", timing.start);
    row.add(
        "start_time",
        timing
            .start
            .map(|p| format!("{:.6}", p as f64 * tb.as_f64())),
    );
    let ticks = timing
        .end()
        .zip(timing.start)
        .map(|(end, start)| end - start);
    row.add("duration_ts", ticks);
    row.add(
        "duration",
        ticks.map(|n| format!("{:.6}", n as f64 * tb.as_f64())),
    );
    row.add("nb_frames", Value::Null);
    row.finish(&opts.stream, Map::new(), Map::new());
    row
}

pub(super) fn inspect(
    file: &mut (impl Read + Seek),
    size: u64,
    opts: &Options,
    registry: &rff_format::FormatRegistry,
    fmt: &rff_format::Format,
) -> io::Result<Report> {
    let ts = fmt.name == "mpegts";
    // 长 TS 只采样两端的完整 188 字节包，避免巨大的 PES 触发无界分配。
    let window = if ts {
        (crate::limits::memory_bytes() / 64).min(2 << 20) / 188 * 188
    } else {
        16 << 10
    };
    let mut data = Vec::new();
    file.by_ref().take(window as u64).read_to_end(&mut data)?;
    if ts && size > window as u64 {
        let start = (size / 188 * 188)
            .saturating_sub(window as u64)
            .max(window as u64);
        file.seek(SeekFrom::Start(start))?;
        file.take(window as u64).read_to_end(&mut data)?;
    }
    let header_bytes = if ts {
        0
    } else {
        let end = data
            .iter()
            .position(|&b| b == b'\n')
            .ok_or_else(|| invalid("Y4M 头不完整"))?;
        let header = std::str::from_utf8(&data[..end]).map_err(invalid)?;
        if header
            .split_whitespace()
            .any(|token| token.starts_with("C420p") && token != "C420paldv")
        {
            return Err(invalid("暂不支持高位深 Y4M"));
        }
        end + 1
    };
    let (programs, pids) = if ts {
        psi::tables(&data)
    } else {
        Default::default()
    };
    let epg = ts && psi::has_epg(&data);
    let mut demux = registry
        .open_demuxer(fmt.name, Box::new(Cursor::new(data)))
        .map_err(invalid)?;
    let mut streams = demux.read_header().map_err(invalid)?;
    opts.access.header(&streams)?;
    opts.access.count(streams.len() + usize::from(epg))?;
    let mut timing = vec![Timing::default(); streams.len()];
    if ts {
        loop {
            match demux.read_packet() {
                Ok(packet) if packet.stream_index < streams.len() => {
                    let index = packet.stream_index;
                    timing[index].record(&mut streams[index], &packet);
                }
                Ok(_) => return Err(invalid("TS 流索引越界")),
                Err(rff_core::Error::Eof) => break,
                Err(err) => return Err(invalid(err)),
            }
        }
    } else if let Some(stream) = streams.first() {
        timing[0] = y4m(stream, header_bytes, size)?;
    }
    let mut report = Report::default();
    let mut ordinal = 0;
    let (mut start, mut end): (Option<f64>, Option<f64>) = (None, None);
    for (stream, times) in streams.iter().zip(&timing) {
        let tb = stream.time_base.as_f64();
        if let Some(p) = times.start {
            let t = p as f64 * tb;
            start = Some(start.map_or(t, |s| s.min(t)));
        }
        if let Some(p) = times.end() {
            let t = p as f64 * tb;
            end = Some(end.map_or(t, |s| s.max(t)));
        }
        if opts.stream.enabled()
            && psi::matches(
                &programs,
                &pids,
                stream.index,
                &opts.select,
                &stream.media_type.to_string(),
                &mut ordinal,
            )
        {
            let mut row = stream_row(stream, times, opts);
            if let Some(&pid) = pids.get(stream.index) {
                for p in &programs {
                    p.adjust_codec(pid, &mut row);
                }
                if opts.stream.entries.contains("id") {
                    row.add("id", format!("0x{pid:x}"));
                }
            }
            report.streams.push(row);
        }
    }
    if epg && opts.stream.enabled() && opts.select.matches("data", &mut ordinal) {
        let mut row = Row::default();
        row.add("index", streams.len());
        row.add("codec_name", "epg");
        row.add("codec_type", "data");
        row.add("id", "0x12");
        row.add("time_base", "1/90000");
        row.finish(&opts.stream, Map::new(), Map::new());
        report.streams.push(row);
    }
    let duration = start.zip(end).map(|(s, e)| e - s);
    let mut row = Row::default();
    row.add("filename", opts.filename());
    row.add("nb_streams", streams.len() + usize::from(epg));
    row.add("nb_programs", programs.len());
    row.add("nb_stream_groups", 0);
    row.add("format_name", fmt.name);
    row.add(
        "format_long_name",
        if ts { fmt.long_name } else { "YUV4MPEG pipe" },
    );
    row.add("start_time", start.map(|s| format!("{s:.6}")));
    row.add("duration", duration.map(|s| format!("{s:.6}")));
    row.add("size", size.to_string());
    row.add("bit_rate", duration.and_then(|s| rate(size, s)));
    row.finish(&opts.format, Map::new(), Map::new());
    report.format = Some(row);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn y4m_duration_uses_header_and_payload_size() {
        let mut data = b"YUV4MPEG2 W2 H2 F25:1 Ip A1:1 C420jpeg\n".to_vec();
        for _ in 0..3 {
            data.extend(b"FRAME\n\x00\x00\x00\x00\x80\x80");
        }
        let mut opts = Options::default();
        opts.entries("stream=width,height,pix_fmt:format=duration")
            .unwrap();
        let registry = crate::media::formats();
        let fmt = registry.probe(&data).unwrap();
        let report = inspect(
            &mut Cursor::new(&data),
            data.len() as u64,
            &opts,
            &registry,
            fmt,
        )
        .unwrap();
        assert_eq!(report.format.unwrap().into_json()["duration"], "0.120000");
        assert_eq!(
            report.streams.into_iter().next().unwrap().into_json()["pix_fmt"],
            "yuv420p"
        );
    }

    #[test]
    fn aac_adts_sampling_and_timing() {
        let mut timing = Timing::default();
        let mut stream = Stream::new(0, CodecId::Aac);
        let mut packet =
            rff_core::Packet::from_data(0, vec![0xff, 0xf1, 0x50, 0x40, 0x21, 0x3f, 0xfc]);
        packet.pts = Some(131110);
        timing.record(&mut stream, &packet);
        packet.pts = Some(216792);
        timing.record(&mut stream, &packet);
        assert_eq!(stream.sample_rate, 44100);
        assert_eq!(stream.channels, 1);
        assert_eq!(timing.end().unwrap() - timing.start.unwrap(), 87771);
    }
}

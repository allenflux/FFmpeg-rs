//! SDP 的 custom_io 只解析会话描述，绝不根据描述中的地址创建套接字。
use super::*;

#[derive(Default)]
struct Media<'a> {
    kind: &'a str,
    payload: u8,
    codec: &'static str,
    clock: i32,
    rate: i32,
    channels: u16,
}

fn positive_decimal(value: &str) -> Option<i32> {
    // 原版采用十进制 strtol，允许前导零和正号，超出有符号整型范围时保留原值。
    let value = value.trim_start();
    let value = value.strip_prefix('+').unwrap_or(value);
    let end = value.bytes().take_while(u8::is_ascii_digit).count();
    value[..end].parse().ok().filter(|&v| v > 0)
}

impl Media<'_> {
    fn mapping(&mut self, encoding: &str) {
        let mut fields = encoding.split('/');
        let Some(name) = fields.next() else { return };
        self.codec = match name.to_ascii_uppercase().as_str() {
            "L16" => "pcm_s16be",
            "L8" => "pcm_u8",
            "PCMU" => "pcm_mulaw",
            "PCMA" => "pcm_alaw",
            "OPUS" => "opus",
            "MPEG4-GENERIC" => "aac",
            "H264" => "h264",
            "H265" => "hevc",
            "VP8" => "vp8",
            "VP9" => "vp9",
            _ => "unknown",
        };
        if let Some(clock) = fields.next().and_then(positive_decimal) {
            self.clock = clock;
            self.rate = clock;
        }
        self.channels = fields
            .next()
            .and_then(|s| s.parse().ok())
            .filter(|&n| n > 0)
            .unwrap_or(1);
    }
}

pub(super) fn inspect(file: File, opts: &Options) -> io::Result<Report> {
    if opts.packet.enabled() || opts.frame.enabled() || opts.count_frames || opts.count_packets {
        return Err(invalid("SDP 自定义输入没有可读取的 RTP 媒体包"));
    }
    let limit = (crate::limits::memory_bytes() / 32)
        .min(1 << 20)
        .min(opts.access.alloc.unwrap_or(usize::MAX));
    let length = usize::try_from(file.metadata()?.len()).map_err(|_| io::ErrorKind::OutOfMemory)?;
    if length > limit {
        return Err(io::ErrorKind::OutOfMemory.into());
    }
    let mut bytes = vec![0; length];
    file.take(length as u64).read_exact(&mut bytes)?;
    let text = std::str::from_utf8(&bytes).map_err(invalid)?;
    let mut streams = Vec::<Media>::new();
    let (mut start, mut duration, mut title) = (None, None, None);
    for line in text.lines().map(str::trim) {
        if let Some(value) = line.strip_prefix("m=") {
            let mut f = value.split_ascii_whitespace();
            let kind = f.next().ok_or_else(|| invalid("缺少媒体类型"))?;
            let payload = f
                .nth(2)
                .and_then(|v| v.parse::<u8>().ok())
                .filter(|&n| n < 128)
                .ok_or_else(|| invalid("无效的 RTP 载荷类型"))?;
            if streams.len() >= opts.access.stream_cap().min(1024) {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            let mut media = Media {
                kind,
                payload,
                codec: "unknown",
                ..Default::default()
            };
            match payload {
                0 => media.mapping("PCMU/8000/1"),
                8 => media.mapping("PCMA/8000/1"),
                10 => media.mapping("L16/44100/2"),
                11 => media.mapping("L16/44100/1"),
                _ => {}
            }
            streams.push(media);
        } else if let Some(name) = line.strip_prefix("s=") {
            title = Some(name);
        } else if let Some((a, b)) = line
            .strip_prefix("a=range:npt=")
            .and_then(|s| s.split_once('-'))
        {
            start = seconds(a).ok();
            duration = seconds(b)
                .ok()
                .zip(start)
                .map(|(end, a)| end - a)
                .filter(|&v| v >= 0.);
        } else if let Some(media) = streams.last_mut() {
            if let Some((payload, encoding)) = line
                .strip_prefix("a=rtpmap:")
                .and_then(|v| v.split_once(char::is_whitespace))
                && payload.parse::<u8>().ok() == Some(media.payload)
            {
                media.mapping(encoding.trim());
            } else if let Some(rate) = line
                .strip_prefix("a=SampleRate:integer;")
                .and_then(positive_decimal)
            {
                // 采样率覆盖音频参数，RTP 时间基仍使用 rtpmap 的时钟。
                media.rate = rate;
            }
        }
    }
    if streams.is_empty() {
        return Err(invalid("SDP 缺少媒体描述"));
    }
    opts.access.count(streams.len())?;
    let mut format = Row::default();
    format.add("filename", opts.filename());
    format.add("nb_streams", streams.len());
    format.add("nb_programs", 0);
    format.add("nb_stream_groups", 0);
    format.add("format_name", "sdp");
    format.add("format_long_name", "SDP");
    let stamp = |s: f64| format!("{s:.6}");
    format.add("start_time", start.map(stamp));
    format.add("duration", duration.map(stamp));
    let mut tags = Map::new();
    if opts.format.tags.contains("title")
        && let Some(name) = title
    {
        tags.insert("title".into(), json!(name));
    }
    format.finish(&opts.format, tags, Map::new());
    let mut report = Report {
        format: Some(format),
        ..Default::default()
    };
    let mut ordinal = 0;
    for (i, s) in streams.iter().enumerate() {
        if !opts.stream.enabled() || !opts.select.matches(s.kind, &mut ordinal) {
            continue;
        }
        let mut row = Row::default();
        row.add("index", i);
        row.add("codec_name", s.codec);
        row.add("codec_type", s.kind);
        let mut bitrate = None;
        if s.kind == "audio" {
            let bits = match s.codec {
                "pcm_s16be" => 16,
                "pcm_u8" | "pcm_alaw" | "pcm_mulaw" => 8,
                _ => 0,
            };
            if bits > 0 {
                bitrate = Some((i64::from(s.rate) * i64::from(s.channels) * bits).to_string());
            }
            row.add("sample_rate", s.rate.to_string());
            row.add("channels", s.channels);
            row.add(
                "channel_layout",
                match s.channels {
                    1 => Some("mono"),
                    2 => Some("stereo"),
                    _ => None,
                },
            );
            row.add("bits_per_sample", bits);
        }
        row.add("r_frame_rate", "0/0");
        row.add("avg_frame_rate", "0/0");
        row.add("time_base", format!("1/{}", s.clock.max(1)));
        let ticks = |v: f64| (v * f64::from(s.clock)).round() as i64;
        row.add("start_pts", start.map(ticks));
        row.add("start_time", start.map(stamp));
        row.add("duration_ts", duration.map(ticks));
        row.add("duration", duration.map(stamp));
        row.add("bit_rate", bitrate);
        row.finish(&opts.stream, Map::new(), Map::new());
        report.streams.push(row);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sample_rate_uses_decimal_and_checks_overflow() {
        assert_eq!(positive_decimal(" +048000"), Some(48000));
        assert_eq!(positive_decimal("2147483647"), Some(i32::MAX));
        for value in ["-1", "0", "2147483648", "9999999999999999999999", ""] {
            assert!(positive_decimal(value).is_none());
        }
    }
}

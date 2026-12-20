//! 将音频图中的声道重排和多路合并编译为直达输入的索引。
//! 中间标签只描述路由，不复制完整音频。每路同步读取一帧，最短输入结束即停止合并。
use super::amix::AudioSource;
use super::*;
use crate::convert::layout::{audio_route_label, audio_routes};
use rff_codec::CodecRegistry;
use rff_core::{AudioFrame, Rational, SampleFormat};
use std::collections::HashMap;
mod crossfade;
mod wave;
pub(super) use wave::wave;

pub(crate) fn accepts(spec: &str) -> bool {
    let mut node = spec.trim();
    while let Some((_, tail)) = node.strip_prefix('[').and_then(|rest| rest.split_once(']')) {
        node = tail.trim_start();
    }
    matches!(
        node.split(['=', '[', ',', ';']).next(),
        Some(
            "amerge"
                | "asegment"
                | "channelmap"
                | "channelsplit"
                | "join"
                | "acrossfade"
                | "asetnsamples"
        )
    )
}

#[derive(Clone, Copy)]
struct Route {
    input: usize,
    lane: usize,
    channel: i32,
}

type Bus = Vec<Route>;

fn layout(s: &str) -> Result<Vec<i32>> {
    Ok(audio_routes(s)
        .ok_or_else(|| format!("无效的声道布局 {s}"))?
        .0)
}
fn default_layout(n: usize) -> Result<Vec<i32>> {
    layout(&format!("{n}c")).or_else(|_| layout(&format!("{n}C")))
}

fn describe(bus: &Bus) -> Result<String> {
    if bus.iter().all(|r| r.channel < 0) {
        return Ok(format!("{} channels", bus.len()));
    }
    let ids = bus
        .iter()
        .map(|r| audio_route_label(r.channel))
        .collect::<Vec<_>>()
        .join("+");
    Ok(audio_routes(&ids).ok_or("无效的输出声道布局")?.1)
}

fn select(id: &str, channels: &[i32]) -> Result<usize> {
    if let Ok(i) = id.parse::<usize>() {
        return (i < channels.len())
            .then_some(i)
            .ok_or("声道索引越界".into());
    }
    channels
        .iter()
        .position(|&ch| audio_route_label(ch) == id)
        .ok_or_else(|| format!("未找到声道 {id}").into())
}

// 按 FFmpeg 的位置参数规则识别前缀，命名参数不允许静默拼错。
fn options<'a>(text: &'a str, names: &[&str]) -> Result<Vec<Option<&'a str>>> {
    let mut values = vec![None; names.len()];
    if !text.is_empty() {
        for (n, arg) in text.split(':').enumerate() {
            let (index, value) = match arg.split_once('=') {
                Some((k, v)) => (
                    names
                        .iter()
                        .position(|&key| key == k)
                        .ok_or_else(|| format!("未知音频选项 {k}"))?,
                    v,
                ),
                None => (n, arg),
            };
            *values.get_mut(index).ok_or("音频选项过多")? = Some(value);
        }
    }
    Ok(values)
}

fn channel_map(bus: &Bus, args: &str) -> Result<Bus> {
    let opts = options(args, &["map", "channel_layout"])?;
    let input = bus.iter().map(|r| r.channel).collect::<Vec<_>>();
    let entries = opts[0]
        .map(|s| s.split('|').collect::<Vec<_>>())
        .unwrap_or_default();
    let dst = match opts[1] {
        Some(s) => layout(s)?,
        None => {
            let mut names = entries
                .iter()
                .filter_map(|s| s.split_once('-').map(|(_, out)| out))
                .filter(|s| s.parse::<usize>().is_err())
                .map(layout)
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
            if names.is_empty() {
                default_layout(entries.len())?
            } else {
                names.sort_unstable();
                names
            }
        }
    };
    if entries.is_empty() {
        if dst.len() != bus.len() {
            return Err("声道重命名需要相同数量的声道".into());
        }
        return Ok(bus
            .iter()
            .zip(dst)
            .map(|(&r, channel)| Route { channel, ..r })
            .collect());
    }
    if dst.len() != entries.len() {
        return Err("声道映射与输出布局不匹配".into());
    }
    let mut routes = vec![None; dst.len()];
    for (i, entry) in entries.iter().enumerate() {
        let (src, out) = match entry.split_once('-') {
            Some((s, d)) => (s, select(d, &dst)?),
            None => (*entry, i),
        };
        let r = bus[select(src, &input)?];
        if routes[out]
            .replace(Route {
                channel: dst[out],
                ..r
            })
            .is_some()
        {
            return Err("重复的目标声道".into());
        }
    }
    routes
        .into_iter()
        .map(|route| route.ok_or("缺少目标声道".into()))
        .collect()
}

fn combine(mut buses: Vec<Bus>, kind: &str, args: &str) -> Result<Bus> {
    let names = if kind == "amerge" {
        &["inputs", "layout_mode"]
    } else {
        &["inputs", "channel_layout"]
    };
    let opts = options(args, names)?;
    let count = opts[0].unwrap_or("2").parse::<usize>()?;
    if buses.len() != count || count == 0 {
        return Err("音频合并输入数量不匹配".into());
    }
    let mut bus = buses.drain(..).flatten().collect::<Vec<_>>();
    if bus.len() > 64 {
        return Err("音频合并超过 64 声道".into());
    }
    if kind == "join" {
        let dst = layout(opts[1].unwrap_or("stereo"))?;
        let mut routes = vec![None; dst.len()];
        // 先精确按声道名称匹配。所有已知声道都匹配完后，剩余位置按输入顺序填入。
        for (slot, &ch) in routes.iter_mut().zip(&dst) {
            if let Some(i) = bus.iter().position(|r| r.channel == ch) {
                *slot = Some(bus.remove(i));
            }
        }
        let mut spare = bus.into_iter();
        return routes
            .into_iter()
            .zip(dst)
            .map(|(entry, channel)| {
                Ok(Route {
                    channel,
                    ..entry.or_else(|| spare.next()).ok_or("join 缺少声道")?
                })
            })
            .collect();
    }
    match opts[1].unwrap_or("legacy") {
        "normal" | "2" => (),
        "reset" | "1" => bus.iter_mut().for_each(|r| r.channel = -1),
        "legacy" | "0" => {
            let mut mask = 0u64;
            if bus.iter().all(|r| {
                if !(0..64).contains(&r.channel) {
                    return false;
                }
                let bit = 1u64 << r.channel;
                let unused = mask & bit == 0;
                mask |= bit;
                unused
            }) {
                bus.sort_by_key(|r| r.channel);
            } else {
                let dst = default_layout(bus.len())?;
                for (r, id) in bus.iter_mut().zip(dst) {
                    r.channel = id;
                }
            }
        }
        _ => return Err("未知 amerge 布局模式".into()),
    }
    Ok(bus)
}

struct Graph {
    fade: Option<crossfade::Transition>,
    outputs: Vec<Bus>,
    points: Vec<i64>,
    destinations: Vec<usize>,
    chunk: usize,
    pad: bool,
}

fn points(args: &str, rate: u32) -> Result<Vec<i64>> {
    let opts = options(args, &["timestamps", "samples"])?;
    let (parts, time) = match opts.as_slice() {
        [Some(v), None] => (*v, true),
        [None, Some(v)] => (*v, false),
        _ => return Err("asegment 需要 timestamps 或 samples".into()),
    };
    let mut out = Vec::new();
    let mut last = 0;
    for value in parts.split('|') {
        let delta = value.strip_prefix('+').unwrap_or(value);
        let sample = if time {
            let us = crate::eval::duration(delta).map_err(|_| "无效的分段时间")?;
            crate::av_rescale(us, i64::from(rate), 1_000_000)
        } else {
            delta.parse::<i64>()?
        };
        let at = if value.starts_with('+') {
            sample.checked_add(last).ok_or("分段时间溢出")?
        } else {
            sample
        };
        if at < last || out.len() >= 255 {
            return Err("分段时间必须递增且最多 256 段".into());
        }
        out.push(at);
        last = at;
    }
    Ok(out)
}

fn labels(mut text: &str) -> Result<(Vec<&str>, &str)> {
    let mut result = Vec::new();
    while let Some(label) = text.strip_prefix('[') {
        let (id, rest) = label.split_once(']').ok_or("音频标签缺少 ]")?;
        if id.is_empty() || result.len() >= 256 {
            return Err("无效的音频标签".into());
        }
        result.push(id);
        text = rest.trim_start();
    }
    Ok((result, text))
}

// asplit 给每个分支提供相同的帧引用。若除一支外全部直接接到 anullsink，
// 无需为丢弃的分支分配队列，保留其余节点的执行顺序以及时间基。
pub(crate) fn single_output(spec: &str) -> Result<Option<String>> {
    if !spec.contains("asplit") || !spec.contains("anullsink") {
        return Ok(None);
    }
    let mut chains = spec.trim().trim_end_matches(';').split(';');
    let source = chains.next().ok_or("缺少音频输入")?.trim();
    let parts = crate::filtergraph::split(source)?;
    let (split, prefix) = parts.split_last().ok_or("缺少 asplit")?;
    let Some((node, _)) = split.split_once('[') else {
        return Ok(None);
    };
    let count = match node.trim().split_once('=') {
        Some(("asplit", args)) => args
            .strip_prefix("outputs=")
            .unwrap_or(args)
            .parse::<usize>()?,
        None if node.trim() == "asplit" => 2,
        _ => return Ok(None),
    };
    let (mut outputs, rest) = labels(&split[node.len()..])?;
    if outputs.len() != count || !rest.is_empty() {
        return Err("asplit 输出数与标签不匹配".into());
    }
    outputs.sort_unstable();
    if outputs.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err("asplit 输出标签重复".into());
    }
    let mut live = None;
    for chain in chains {
        let (input, filters) = labels(chain.trim())?;
        let [name] = input.as_slice() else {
            return Err("分支需要独立的输入标签".into());
        };
        let id = outputs
            .iter()
            .position(|label| label == name)
            .ok_or("分支输入不存在或已经使用")?;
        outputs.swap_remove(id);
        if filters == "anullsink" {
            continue;
        }
        if filters.is_empty() || filters.contains(['[', ']']) || live.replace(filters).is_some() {
            return Err("简单音频滤镜只能保留一个输出分支".into());
        }
    }
    if !outputs.is_empty() {
        return Err("asplit 输出未连接".into());
    }
    let mut chain = prefix.to_vec();
    chain.push(live.ok_or("没有可用的音频输出")?);
    Ok(Some(chain.join(",")))
}

fn parse(job: &Job, sources: &[AudioSource], spec: &str) -> Result<Graph> {
    let rate = sources[0].rate;
    let chunk = 1usize << (rate / 10).max(1).ilog2();
    let mut g = Graph {
        fade: None,
        destinations: Vec::new(),
        outputs: Vec::new(),
        points: Vec::new(),
        chunk,
        pad: false,
    };
    let mut available = HashMap::new();
    for (i, src) in sources.iter().enumerate() {
        let ids = match job.input_layouts.get(i).and_then(Option::as_deref) {
            Some(text) => layout(text)?,
            None => default_layout(src.channels.into())?,
        };
        if ids.len() != usize::from(src.channels) {
            return Err("输入声道布局与声道数不匹配".into());
        }
        available.insert(
            i.to_string(),
            ids.into_iter()
                .enumerate()
                .map(|(lane, channel)| Route {
                    input: i,
                    lane,
                    channel,
                })
                .collect::<Bus>(),
        );
    }
    for item in spec.trim().trim_end_matches(';').split(';') {
        if !g.points.is_empty() {
            return Err("分段输出后暂不支持继续连接其他滤镜".into());
        }
        let (ids, chain) = labels(item.trim())?;
        let mut buses = Vec::new();
        let mut take = |id: &str| -> Result<Bus> {
            let key = id
                .strip_suffix(":a:0")
                .or_else(|| id.strip_suffix(":a"))
                .unwrap_or(id);
            available
                .remove(key)
                .ok_or_else(|| format!("未找到可用的音频标签 [{id}]").into())
        };
        if ids.is_empty() {
            for i in 0..sources.len() {
                buses.push(take(&i.to_string())?);
            }
        } else {
            for id in ids {
                buses.push(take(id)?);
            }
        }
        let (chain, tails) = chain.split_at(chain.find('[').unwrap_or(chain.len()));
        for node in chain.trim().split(',') {
            let (kind, args) = node.trim().split_once('=').unwrap_or((node.trim(), ""));
            match kind {
                "acrossfade" if chain == node && !spec.contains(';') => {
                    g.fade = Some(crossfade::Transition::new(args, rate, &buses)?);
                    buses.truncate(1);
                }
                "amerge" | "join" => buses = vec![combine(buses, kind, args)?],
                _ if buses.len() != 1 => return Err("该音频滤镜需要单路输入".into()),
                "channelmap" => buses = vec![channel_map(&buses[0], args)?],
                "asetnsamples" => {
                    let aliases = args.replace("nb_out_samples=", "n=").replace("pad=", "p=");
                    let opts = options(&aliases, &["n", "p"])?;
                    g.chunk = opts[0].unwrap_or("1024").parse()?;
                    g.pad = match opts[1].unwrap_or("1") {
                        "1" | "true" => true,
                        "0" | "false" => false,
                        _ => return Err("无效的补零参数".into()),
                    };
                }
                "channelsplit" => {
                    let opts = options(args, &["channel_layout", "channels"])?;
                    let ids = layout(opts[0].unwrap_or("stereo"))?;
                    let chosen = if let Some(text) = opts[1].filter(|v| *v != "all") {
                        layout(text)?
                    } else {
                        ids.clone()
                    };
                    if ids.len() != buses[0].len() {
                        return Err("channelsplit 布局与输入不一致".into());
                    }
                    buses = chosen
                        .into_iter()
                        .map(|channel| {
                            let index = ids
                                .iter()
                                .position(|&id| id == channel)
                                .ok_or("未找到指定的拆分声道")?;
                            Ok(vec![Route {
                                channel,
                                ..buses[0][index]
                            }])
                        })
                        .collect::<Result<_>>()?;
                }
                "asegment" if g.points.is_empty() => {
                    g.points = points(args, rate)?;
                    buses = vec![buses[0].clone(); g.points.len() + 1];
                }
                _ => return Err(format!("尚不支持音频滤镜 {kind}").into()),
            }
        }
        let (names, extra) = labels(tails)?;
        if !extra.is_empty() || names.len() > buses.len() {
            return Err("音频输出标签数量错误".into());
        }
        if !g.points.is_empty() {
            if !g.outputs.is_empty() || job.maps.len() != names.len() {
                return Err("每个分段输出标签都必须映射一次".into());
            }
            // FFmpeg 先输出无标签的端口，再按 -map 的先后顺序排列有标签的端口。
            let unnamed = buses.len() - names.len();
            for name in &names {
                let label = format!("[{name}]");
                g.destinations.push(
                    unnamed
                        + job
                            .maps
                            .iter()
                            .position(|id| id == &label)
                            .ok_or("分段标签未映射")?,
                );
            }
            g.destinations.extend(0..unnamed);
        }
        for (label, bus) in names.iter().zip(buses.drain(..names.len())) {
            if available.insert(label.to_string(), bus).is_some() {
                return Err("重复音频标签".into());
            }
        }
        g.outputs.extend(buses);
    }
    for id in &job.maps {
        let label = id
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .ok_or("需要音频输出标签")?;
        g.outputs
            .push(available.remove(label).ok_or("音频输出标签未定义")?);
    }
    if !available.is_empty() || g.outputs.is_empty() || g.chunk == 0 || g.outputs.len() > 256 {
        return Err("音频滤镜图端点未连接或帧长无效".into());
    }
    Ok(g)
}

fn open(job: &Job) -> Result<Vec<AudioSource>> {
    let reg = formats();
    let mut codecs = CodecRegistry::new();
    crate::audio::register(&mut codecs);
    let mut src = Vec::new();
    src.push(AudioSource::open(
        &reg,
        &codecs,
        job,
        if job.input_seek { job.start } else { 0. },
        job.input_max_size,
    )?);
    for extra in &job.more_inputs {
        let mut input_job = Job::for_input(&extra.path);
        input_job.access = extra.access.clone();
        input_job.access.start(&extra.path, None)?;
        src.push(AudioSource::open(
            &reg,
            &codecs,
            &input_job,
            extra.start,
            extra.max_size,
        )?);
    }
    if src
        .iter()
        .any(|s| s.format != SampleFormat::S16 || s.rate != src[0].rate || s.rate > 384000)
    {
        return Err("多路音频图需要等采样率的 s16 输入".into());
    }
    Ok(src)
}

fn interleave(frames: &[AudioFrame], bus: &Bus, start: usize, samples: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(samples * bus.len() * 2);
    for i in start..start + samples {
        for route in bus {
            let f = &frames[route.input];
            let at = (i * usize::from(f.channels) + route.lane) * 2;
            data.extend_from_slice(f.planes[0].get(at..at + 2).unwrap_or(&[0, 0]));
        }
    }
    data
}

fn pump(
    g: &Graph,
    sources: &mut [AudioSource],
    out: &mut file_size::Output,
    job: &Job,
) -> Result<()> {
    let rate = sources[0].rate;
    // 限制同时在途的输入和单路输出大小。分段只复制切点相邻的一帧。
    let input = sources
        .iter()
        .map(|s| usize::from(s.channels))
        .sum::<usize>();
    let output = g.outputs.iter().map(Vec::len).max().unwrap_or(0);
    if g.chunk > limits::memory_bytes() / 16 / (input + output) {
        return Err("多路音频帧超过内存预算".into());
    }
    for src in sources.iter_mut() {
        src.chunk_samples = Some(g.chunk);
    }
    if let Some(fade) = &g.fade {
        return fade.pump(sources, out, job);
    }
    let mut pts = 0i64;
    let mut segment = 0usize;
    let mut queued = None;
    let mut counts = vec![0u64; g.outputs.len()];
    let mut stop = job.end.map_or(i64::MAX, |v| {
        ((v - if job.input_seek { job.start } else { 0. }) * f64::from(rate)).round() as i64
    });
    if job.output_seek {
        stop = stop.max(0);
    }
    let begin = if job.output_seek {
        (job.start * f64::from(rate)).round() as i64
    } else {
        0
    };
    while !out.full()
        && pts < stop
        && counts
            .iter()
            .any(|&n| n < job.audio_frames.unwrap_or(u64::MAX))
    {
        let mut frames = Vec::with_capacity(sources.len());
        for src in sources.iter_mut() {
            let Some(frame) = (match queued.take() {
                Some(frame) => Some(frame),
                None => src.next_frame()?,
            }) else {
                return Ok(());
            };
            frames.push(frame);
        }
        let n = frames
            .iter()
            .map(|f| f.samples)
            .min()
            .ok_or("缺少音频输入")?;
        let packet_samples = if g.pad { g.chunk } else { n };
        let mut end = pts
            .checked_add(packet_samples as i64)
            .ok_or("音频时间戳溢出")?
            .min(stop);
        // 同一帧被连续切开时，取样队列可能已预读下一帧。若完整下一帧也
        // 落在当前分段内，原版会把它与被跳过前缀的剩余样本一起交给输出端。
        if !g.points.is_empty() && sources.len() == 1 && n == g.chunk && end < stop {
            let first = g.points.partition_point(|&p| p <= pts);
            let after = g.points.partition_point(|&p| p < end);
            if after.saturating_sub(first) >= 2
                && let Some(next) = sources[0].next_frame()?
            {
                let next_end = end
                    .checked_add(next.samples as i64)
                    .ok_or("音频时间戳溢出")?;
                if g.points.get(after).is_none_or(|&limit| next_end <= limit) {
                    frames[0].samples += next.samples;
                    frames[0].planes[0].extend_from_slice(&next.planes[0]);
                    end = next_end.min(stop);
                } else {
                    queued = Some(next);
                }
            }
        }
        let mut at = pts.max(begin);
        while at < end && !out.full() {
            while g.points.get(segment).is_some_and(|&p| p <= at) {
                segment += 1;
            }
            let next = g.points.get(segment).copied().unwrap_or(end).min(end);
            let first = g.destinations.get(segment).copied().unwrap_or(0);
            let last = if g.points.is_empty() {
                g.outputs.len()
            } else {
                first + 1
            };
            let samples = (next - at) as usize;
            for (id, bus) in g.outputs.iter().enumerate().take(last).skip(first) {
                if job.audio_frames.is_some_and(|limit| counts[id] >= limit) || out.full() {
                    continue;
                }
                let data = interleave(&frames, bus, (at - pts) as usize, samples);
                let mut p = Packet::from_data(id, data);
                p.pts = Some(at - begin);
                p.dts = p.pts;
                p.duration = samples as i64;
                p.time_base = Rational::new(1, rate as i32);
                p.flags.keyframe = true;
                out.write_packet(p)?;
                counts[id] += 1;
            }
            at = next;
        }
        pts = end;
        if n < g.chunk {
            break;
        }
    }
    Ok(())
}

pub(super) fn run(job: Job, fmt: &str, md5: Option<checksum::Md5Writer>) -> Result<()> {
    if job.no_audio
        || job.audio_mix.is_some()
        || job.complex.is_some()
        || !job.video_filter.is_empty()
        || job.aopts.get("af").is_some()
        || job.audio.as_deref().is_some_and(|v| v != "pcm_s16le")
    {
        return Err("音频图要求独立的 PCM 输出".into());
    }
    let mut sources = open(&job)?;
    let rate = sources[0].rate;
    let g = parse(
        &job,
        &sources,
        job.audio_graph.as_deref().ok_or("缺少音频滤镜图")?,
    )?;
    let layouts = g.outputs.iter().map(describe).collect::<Result<Vec<_>>>()?;
    let streams = g
        .outputs
        .iter()
        .enumerate()
        .map(|(id, bus)| {
            let mut s = Stream::new(id, CodecId::Pcm);
            s.media_type = MediaType::Audio;
            s.sample_rate = rate;
            s.channels = bus.len() as u16;
            s.time_base = Rational::new(1, rate as i32);
            s.sample_format = Some(SampleFormat::S16);
            s.codec_string = Some("pcm_s16le".into());
            s
        })
        .collect::<Vec<_>>();
    if job.rate.is_some_and(|r| r != rate)
        || job
            .channels
            .is_some_and(|n| streams.iter().any(|s| s.channels != n))
    {
        return Err("输出布局或采样率与音频图不符".into());
    }
    let pipe = rff_io::is_pipe(job.output.to_str().unwrap_or(""));
    let staging = if pipe || fmt == "null" {
        None
    } else {
        Some(Staging::open(&job)?)
    };
    let regular = staging.is_some() && md5.is_none();
    let meter = file_size::Meter::new(&job, fmt);
    let writer = match (&md5, &staging) {
        (Some(digest), _) => meter.sink(digest.clone()),
        (_, Some((_, file))) => meter.sink(file.try_clone()?),
        _ => meter.sink(io::stdout()),
    };
    let mut mux: Box<dyn Muxer> = if let Some(kind) = checksum::Kind::parse(fmt) {
        Box::new(checksum::Output::audio(
            writer, fmt, kind, &job, &streams, &layouts,
        )?)
    } else if matches!(fmt, "wav" | "s16le") {
        Box::new(Elementary {
            writer,
            adts: false,
            wave: (fmt == "wav").then_some((job.bitexact, regular)),
            codec: CodecId::Pcm,
            pcm: SampleFormat::S16,
            stream: None,
        })
    } else if fmt == "null" {
        Box::new(mux::Null)
    } else {
        return Err("音频图输出需要 WAV、s16le 或校验格式".into());
    };
    mux.write_header(&streams)?;
    let mut out = meter.start(mux, &job, fmt, &[], regular);
    pump(&g, &mut sources, &mut out, &job)?;
    out.finish()?.write_trailer()?;
    if let Some(hash) = md5 {
        match &staging {
            Some((_, file)) => hash.finish(&mut &*file)?,
            None => hash.finish(&mut io::stdout())?,
        }
    }
    if let Some((temp, file)) = staging {
        if regular && fmt == "wav" {
            mux::finish_wave(&file, &streams[0], job.bitexact)?;
        }
        temp.publish(&job, file)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_offsets_and_invalid_boundaries() {
        assert_eq!(
            points("samples=400|+410|900", 8000).unwrap(),
            [400, 810, 900]
        );
        assert_eq!(points("timestamps=0.1|+0.125", 8000).unwrap(), [800, 1800]);
        assert!(points("samples=4|2", 8000).is_err());
        assert!(points("samples=9223372036854775807|+1", 8000).is_err());
        assert!(points("timestamps=0.5:samples=123", 8000).is_err());
    }

    #[test]
    fn discarded_branch_must_be_connected_once() {
        let spec = "aresample=16000,asplit=3[a][b][c];[b]anullsink;[c]anull;[a]anullsink";
        assert_eq!(
            single_output(spec).unwrap().as_deref(),
            Some("aresample=16000,anull")
        );
        assert!(single_output("asplit[a][b];[b]anullsink;[b]anull").is_err());
        assert!(single_output("asplit[a][b];[b]anullsink").is_err());
        assert!(single_output("asplit[a][a];[a]anullsink;[a]anull").is_err());
    }
}

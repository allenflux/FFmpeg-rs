//! 音频源支持交错和平面采样。采样读取可跨多帧，预览不消耗任何数据。
//! 使用图的帧队列和统一预算，避免消费者停滞时无界积压。
use super::*;
pub(in crate::filtergraph::ffi) mod amix;
mod chunks;
mod delay;
mod dsp;
mod effects;
mod graph;
mod hdcd;
pub(crate) use amix::{AudioMixGraph, MixPull};
pub(crate) use graph::AudioGraph;
mod pan;
mod plan;
mod time;
pub(in crate::filtergraph::ffi) use plan::{Plan, validate};

fn options(
    kind: &str,
    args: &str,
    mut accept: impl FnMut(&str, &str) -> Fallible<()>,
) -> Fallible<()> {
    let keys = parse::segment::keys(kind);
    for (i, part) in args.split(':').filter(|v| !v.is_empty()).enumerate() {
        let (key, value) = if let Some(kv) = part.split_once('=') {
            kv
        } else {
            (*keys.get(i).ok_or(EINVAL)?, part)
        };
        accept(key, value)?;
    }
    Ok(())
}
use crate::avformat::decoder::{av_frame_copy_props, av_frame_get_buffer};
use crate::convert::{layout::*, sample::*};
fn checked(n: i32) -> Fallible<()> {
    if n < 0 { Err(n) } else { Ok(()) }
}
pub(in crate::filtergraph::ffi) fn gain(s: &str) -> Fallible<f64> {
    let value = s.strip_prefix("volume=").unwrap_or(s);
    if value.is_empty() {
        return Ok(1.);
    }
    let n = if let Some(db) = value.strip_suffix("dB") {
        10f64.powf(db.parse::<f64>().map_err(|_| EINVAL)? / 20.)
    } else {
        value.parse::<f64>().map_err(|_| EINVAL)?
    };
    if !n.is_finite() || !(0.0..=65536.).contains(&n) {
        Err(EINVAL)
    } else {
        Ok(n)
    }
}
pub(in crate::filtergraph::ffi) fn parse(p: &mut Params, args: &str) -> Fallible<()> {
    for part in args.split(':').filter(|s| !s.is_empty()) {
        let (name, value) = part.split_once('=').ok_or(EINVAL)?;
        match name {
            "time_base" => p.tb = ratio(value)?,
            "sample_rate" => p.sample_rate = value.parse().map_err(|_| EINVAL)?,
            "sample_fmt" => {
                // SAFETY: 已注册采样格式的名称是静态字符串。
                p.format = value
                    .parse()
                    .ok()
                    .or_else(|| {
                        // SAFETY: 采样格式名称由本库静态表持有。
                        (0..12).find(|&n| unsafe { text(av_get_sample_fmt_name(n)) == Ok(value) })
                    })
                    .ok_or(EINVAL)?
            }
            "channel_layout" | "ch_layout" => {
                let s = CString::new(value).map_err(|_| EINVAL)?;
                // SAFETY: 布局在栈上解析，只保留不需要额外内存的掩码或未指定布局。
                unsafe {
                    let mut layout = EMPTY_LAYOUT;
                    checked(av_channel_layout_from_string(&mut layout, s.as_ptr()))?;
                    if layout.order > 1 {
                        av_channel_layout_uninit(&mut layout);
                        return Err(EINVAL);
                    }
                    p.ch_layout = layout
                }
            }
            "channels" => {
                let n = value.parse::<i32>().map_err(|_| EINVAL)?;
                if !(1..=32).contains(&n)
                    || (p.ch_layout.nb_channels != 0 && n != p.ch_layout.nb_channels)
                {
                    return Err(EINVAL);
                }
                if p.ch_layout.nb_channels == 0 {
                    // SAFETY: 输出布局为空，此处创建标准声道掩码。
                    unsafe { av_channel_layout_default(&mut p.ch_layout, n) }
                }
            }
            _ => return Err(EINVAL),
        }
    }
    if p.tb.num == 0 {
        p.tb = Ratio {
            num: 1,
            den: p.sample_rate,
        }
    }
    if p.tb.num <= 0
        || p.tb.den <= 0
        || !(1..=768000).contains(&p.sample_rate)
        || av_get_bytes_per_sample(p.format) <= 0
        || !(1..=32).contains(&p.ch_layout.nb_channels)
        || (p.ch_layout.nb_channels > 8 && av_sample_fmt_is_planar(p.format) != 0)
        // SAFETY: 布局解析已排除自定义指针。
        || unsafe { av_channel_layout_check(&p.ch_layout) } == 0
    {
        return Err(EINVAL);
    }
    Ok(())
}
pub(in crate::filtergraph::ffi) unsafe fn linear(
    g: &mut RawGraph,
    source: *mut Context,
    sink: *mut Context,
    audio: bool,
) -> Fallible<()> {
    // SAFETY: 配置入口已检查连线和节点完整性，且本次仅允许单链。
    unsafe {
        let mut no_auto = g.no_auto_convert;
        if audio && !no_auto {
            // HDCD 默认在整张图上禁止自动转换，避免控制码在重采样中损坏。
            for &ctx in &g.contexts {
                if let Some(spec) = (*ctx).spec.as_deref() {
                    let (kind, args) = spec.split_once('=').unwrap_or((spec, ""));
                    if kind == "hdcd" && hdcd::Config::parse(args)?.disable_auto {
                        no_auto = true;
                        break;
                    }
                }
            }
        }
        let mut p = (*source).params;
        let mut plan = Plan::default();
        let mut node = source;
        for _ in 0..g.contexts.len() {
            if node == sink {
                return Err(EINVAL);
            }
            let link = (*node).outgoing[0].as_mut().ok_or(EINVAL)?;
            link.format = p.format;
            link.media = i32::from(audio);
            link.tb = p.tb;
            link.ch_layout = p.ch_layout;
            link.sample_rate = p.sample_rate;
            link.w = p.w;
            link.h = p.h;
            link.sar = p.sar;
            link.colorspace = p.colorspace;
            link.color_range = p.color_range;
            link.side_data = p.side_data;
            link.nb_side_data = p.nb_side_data;
            node = link.dst;
            if node == sink {
                break;
            }
            if audio {
                p = plan.add(node, p, no_auto)?;
            } else if (*(*node).filter).kind != "null" {
                return Err(EINVAL);
            }
        }
        if node != sink || g.links.len() + 1 != g.contexts.len() {
            return Err(EINVAL);
        }
        let mut n = 0;
        let mut node = source;
        while node != sink && n < g.contexts.len() {
            node = (*(*node).outgoing[0]).dst;
            n += 1
        }
        if n != g.links.len() {
            return Err(EINVAL);
        }
        g.source = source;
        g.sink = sink;
        if audio {
            (*sink).params = p;
            g.audio_plan = plan;
        }
        g.audio = audio;
        Ok(())
    }
}
fn sample_bytes(p: Params, n: i32) -> Fallible<usize> {
    if n <= 0
        || !(1..=32).contains(&p.ch_layout.nb_channels)
        || (p.ch_layout.nb_channels > 8 && av_sample_fmt_is_planar(p.format) != 0)
        || av_get_bytes_per_sample(p.format) <= 0
    {
        return Err(EINVAL);
    }
    let bytes = (n as usize)
        .checked_mul(p.ch_layout.nb_channels as usize)
        .and_then(|n| n.checked_mul(av_get_bytes_per_sample(p.format) as usize))
        .ok_or(ENOMEM)?;
    if bytes > crate::limits::memory_bytes() / 4 || bytes > i32::MAX as usize {
        return Err(ENOMEM);
    }
    Ok(bytes)
}
unsafe fn allocate(p: Params, n: i32, src: *const AvFrame, queue: bool) -> Fallible<OwnedFrame> {
    let bytes = sample_bytes(p, n)?;
    // SAFETY: 输出帧独占。复制调用方的附加属性后设置音频平面并按样本数量分配。
    unsafe {
        let owner = if queue {
            OwnedFrame::queued(bytes, src.as_ref().ok_or(EINVAL)?)?
        } else {
            // 出队时不再次占用队列额度，避免积压达到上限后反而无法继续读取。
            OwnedFrame::new(Reservation::default())?
        };
        let f = owner.ptr.as_mut().ok_or(ENOMEM)?;
        checked(av_frame_copy_props(f, src))?;
        f.nb_samples = n;
        f.sample_rate = p.sample_rate;
        f.ch_layout = p.ch_layout;
        f.format = p.format;
        checked(av_frame_get_buffer(f, 0))?;
        Ok(owner)
    }
}
unsafe fn amplify(f: &mut AvFrame, gain: f64) -> Fallible<()> {
    if gain == 1. {
        return Ok(());
    }
    let planar = av_sample_fmt_is_planar(f.format) != 0;
    let channels = f.ch_layout.nb_channels as usize;
    let n = f.nb_samples as usize * if planar { 1 } else { channels };
    // SAFETY: 所有输出平面由 av_frame_get_buffer 分配，按实际打包方式和每个样本类型遍历。
    unsafe {
        for &data in &f.data[..if planar { channels } else { 1 }] {
            macro_rules! samples {
                ($ty:ty,$convert:expr) => {
                    for value in std::slice::from_raw_parts_mut(data.cast::<$ty>(), n) {
                        *value = ($convert)(*value as f64) as $ty
                    }
                };
            }
            match av_get_packed_sample_fmt(f.format) {
                0 => samples!(u8, |v: f64| ((v - 128.) * gain + 128.).round()),
                1 => samples!(i16, |v: f64| (v * gain).round()),
                2 => samples!(i32, |v: f64| (v * gain).round()),
                3 => samples!(f32, |v: f64| v * gain),
                4 => samples!(f64, |v: f64| v * gain),
                10 => samples!(i64, |v: f64| (v * gain).round()),
                _ => return Err(EINVAL),
            }
        }
    }
    Ok(())
}
pub(super) unsafe fn submit(g: &mut RawGraph, frame: *mut AvFrame, flags: i32) -> Fallible<()> {
    // SAFETY: 输入平面在提交期间只读，只有所有转换成功入队后才按调用标志释放输入。
    unsafe {
        let input = &*frame;
        let p = (*g.source).params;
        if input.nb_samples <= 0
            || p.sample_rate != input.sample_rate
            || p.format != input.format
            || input.extended_data.is_null()
            || av_channel_layout_compare(&p.ch_layout, &input.ch_layout) != 0
        {
            return Err(EINVAL);
        }
        let bytes = sample_bytes(p, input.nb_samples)?;
        let planes = if av_sample_fmt_is_planar(p.format) != 0 {
            p.ch_layout.nb_channels as usize
        } else {
            1
        };
        if input.linesize[0] < 0 {
            return Err(EINVAL);
        }
        for i in 0..planes {
            budget::plane(
                input,
                *input.extended_data.add(i),
                input.linesize[0],
                bytes / planes,
                1,
            )?;
        }
        if g.queue.len() >= 64 {
            return Err(AGAIN);
        }
        let output = allocate(p, input.nb_samples, frame, true)?;
        checked(av_samples_copy(
            (*output.ptr).extended_data,
            input.extended_data.cast(),
            0,
            0,
            input.nb_samples,
            p.ch_layout.nb_channels,
            p.format,
        ))?;
        (*output.ptr).duration = ticks(p, input.nb_samples);
        g.queue.try_reserve(1).map_err(|_| ENOMEM)?;
        if let Some(result) = g.audio_plan.process(output)? {
            g.queue.push_back(result);
        }
        if flags & 4 != 0 || g.contexts.len() == 2 {
            g.ready = g.queue.len();
            if g.audio_plan.ended {
                g.eof = true;
            }
        }
        g.failed = 0;
        if flags & 8 == 0 && !input.buf[0].is_null() {
            av_frame_unref(frame)
        }
        Ok(())
    }
}
fn ticks(p: Params, samples: i32) -> i64 {
    let den = i128::from(p.sample_rate) * i128::from(p.tb.num);
    ((i128::from(samples) * i128::from(p.tb.den) + den / 2) / den) as i64
}

unsafe fn deliver(
    g: &mut RawGraph,
    output: OwnedFrame,
    frame: *mut AvFrame,
    flags: i32,
) -> Fallible<()> {
    // SAFETY: 预览保留拼接结果，正式读取时转移同一帧的引用。
    unsafe {
        if flags & 1 != 0 {
            let ptr = output.ptr;
            g.audio_peek = Some(output);
            if !frame.is_null() {
                checked(av_frame_ref(frame, ptr))?;
            }
        } else {
            av_frame_unref(frame);
            av_frame_move_ref(frame, output.ptr);
        }
        Ok(())
    }
}
pub(super) unsafe fn read(
    g: &mut RawGraph,
    frame: *mut AvFrame,
    n: i32,
    flags: i32,
) -> Fallible<()> {
    // SAFETY: 队列中的帧均有相同协商格式。先拼成目标帧，成功后按实际使用的样本推进队列。
    unsafe {
        if !g.audio || n < 0 || (frame.is_null() && flags & 1 == 0) {
            return Err(EINVAL);
        }
        if let Some(output) = g.audio_peek.take() {
            return deliver(g, output, frame, flags);
        }
        let request = flags & 2 == 0;
        if request && g.audio_plan.ended {
            g.eof = true
        }
        let mut ready = if request { g.queue.len() } else { g.ready };
        let mut available = g
            .queue
            .iter()
            .take(ready)
            .map(|f| i64::from((*f.ptr).nb_samples))
            .sum::<i64>()
            - i64::from(g.audio_offset);
        // 尾部仍可能经过多级滤波。只在读取需要更多样本时排空，保留图级队列上限。
        if g.audio_mix.is_some() {
            if request {
                amix::pull_into_queue(g, i64::from(n.max(1)), &mut ready, &mut available)?;
            }
        } else {
            while request && available < i64::from(n.max(1)) && !g.audio_plan.drained() {
                if g.queue.len() >= 64 || g.queued() >= g.queue_limit() {
                    break;
                }
                g.queue.try_reserve(1).map_err(|_| ENOMEM)?;
                let pending = g.audio_plan.pull(g.eof)?;
                g.eof |= g.audio_plan.ended;
                let Some(result) = pending else {
                    break;
                };
                available += i64::from((*result.ptr).nb_samples);
                g.queue.push_back(result);
                ready += 1;
                g.ready = ready;
            }
        }
        let drained = g.eof
            && (if let Some(mix) = &g.audio_mix {
                mix.drained()
            } else {
                g.audio_plan.drained()
            })
            && ready == g.queue.len();
        if available == 0 && drained {
            return Err(EOF);
        }
        if available == 0 || (available < i64::from(n) && !drained) {
            if request {
                // 容量耗尽且请求仍未满足时，继续送帧和取帧都不会有进展。
                // 不移动已有样本，允许调用者缩小读取长度后重试。
                if g.queue.len() >= 64 || g.queued() >= g.queue_limit() {
                    return Err(ENOMEM);
                }
                if n > 0 {
                    sample_bytes((*g.sink).params, n)?;
                }
                g.ready = ready;
                g.failed = g.failed.saturating_add(1);
            }
            return Err(AGAIN);
        }
        let first = g.queue.front().ok_or(AGAIN)?.ptr;
        let p = (*g.sink).params;
        let n = if n == 0 {
            (*first).nb_samples - g.audio_offset
        } else {
            n
        };
        let used = i64::from(n).min(available) as i32;
        if g.audio_offset == 0 && used == (*first).nb_samples {
            let output = g.queue.pop_front().ok_or(AGAIN)?;
            g.ready = g.ready.saturating_sub(1);
            return deliver(g, output, frame, flags);
        }
        // EOF 时只交付实际样本数。合并或切分均继承首个输入帧的时长。
        let output = allocate(p, used, first, flags & 1 != 0)?;
        let f = &mut *output.ptr;
        let mut offset = g.audio_offset;
        let mut copied = 0;
        let mut pop = 0;
        for next in &g.queue {
            let len = (*next.ptr).nb_samples;
            let amount = (used - copied).min(len - offset);
            checked(av_samples_copy(
                f.extended_data,
                (*next.ptr).extended_data.cast(),
                copied,
                offset,
                amount,
                p.ch_layout.nb_channels,
                p.format,
            ))?;
            copied += amount;
            offset += amount;
            if offset == len {
                pop += 1;
                offset = 0
            }
            if copied == used {
                break;
            }
        }
        if copied != used {
            return Err(EINVAL);
        }
        g.queue.drain(..pop);
        if offset != 0 {
            let next = &mut *g.queue.front().ok_or(EINVAL)?.ptr;
            let skipped = if pop == 0 {
                offset - g.audio_offset
            } else {
                offset
            };
            if next.pts != i64::MIN {
                next.pts = next.pts.saturating_add(ticks(p, skipped));
            }
        }
        g.ready = g.ready.saturating_sub(pop).max(usize::from(offset != 0));
        g.audio_offset = offset;
        deliver(g, output, frame, flags)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffersink_get_samples(
    ctx: *mut Context,
    frame: *mut AvFrame,
    n: i32,
) -> i32 {
    if n <= 0 {
        return EINVAL;
    }
    // SAFETY: 接收端和输出帧在本次调用期间独占。
    status(|| unsafe { read(graph(ctx, false)?, frame, n, 0) })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffersink_set_frame_size(ctx: *mut Context, n: u32) {
    // SAFETY: 原接口允许在配置前设置帧长，绝不为异常长度提前分配内存。
    unsafe {
        if let Some(c) = ctx.as_mut()
            && (*c.filter).kind == "abuffersink"
        {
            c.samples = i32::try_from(n).unwrap_or(-1)
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffersink_get_channels(ctx: *const Context) -> i32 {
    // SAFETY: 所有权归图，只借用协商后的输入连线。
    unsafe {
        ctx.as_ref()
            .and_then(|c| c.incoming[0].as_ref())
            .map_or(0, |l| l.ch_layout.nb_channels)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffersink_get_ch_layout(
    ctx: *const Context,
    out: *mut ChannelLayout,
) -> i32 {
    // SAFETY: 将图中持有的布局复制到调用方提供的独立槽。
    unsafe {
        let Some(link) = ctx.as_ref().and_then(|c| c.incoming[0].as_ref()) else {
            return EINVAL;
        };
        if link.media != 1 || out.is_null() {
            return EINVAL;
        }
        av_channel_layout_copy(out, &link.ch_layout)
    }
}

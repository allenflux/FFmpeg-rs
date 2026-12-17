//! 音频源支持交错和平面采样。采样读取可跨多帧，预览不消耗任何数据。
//! 使用图的帧队列和统一预算，避免消费者停滞时无界积压。
use super::*;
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
                if !(1..=8).contains(&n)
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
    if p.tb.num<=0 || p.tb.den<=0 || !(1..=768000).contains(&p.sample_rate) || av_get_bytes_per_sample(p.format)<=0 || !(1..=8).contains(&p.ch_layout.nb_channels)
        // SAFETY: 布局解析已排除自定义指针。
        || unsafe{av_channel_layout_check(&p.ch_layout)}==0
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
        let p = (*source).params;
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
            if !matches!(
                (audio, (*(*node).filter).kind),
                (true, "anull" | "volume") | (false, "null")
            ) {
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
        g.audio = audio;
        Ok(())
    }
}
unsafe fn allocate(p: Params, n: i32, src: *const AvFrame) -> Fallible<OwnedFrame> {
    if n <= 0
        || n as usize * 8 * p.ch_layout.nb_channels as usize > crate::limits::memory_bytes() / 4
    {
        return Err(ENOMEM);
    }
    let owner = OwnedFrame(av_frame_alloc());
    // SAFETY: 输出帧独占。复制调用方的附加属性后设置音频平面并按样本数量分配。
    unsafe {
        let f = owner.0.as_mut().ok_or(ENOMEM)?;
        checked(av_frame_copy_props(f, src))?;
        f.nb_samples = n;
        f.sample_rate = p.sample_rate;
        f.ch_layout = p.ch_layout;
        f.time_base = p.tb;
        f.format = p.format;
        checked(av_frame_get_buffer(f, 0))?
    }
    Ok(owner)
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
        let n = input.nb_samples as usize;
        let total = n + g
            .queue
            .iter()
            .map(|f| (*f.0).nb_samples as usize)
            .sum::<usize>();
        if n * 8 * p.ch_layout.nb_channels as usize > crate::limits::memory_bytes() / 4 {
            return Err(ENOMEM);
        }
        if total * 8 * p.ch_layout.nb_channels as usize > crate::limits::memory_bytes() / 4
            || g.queue.len() >= 64
            || (g.max_buffered_frames > 0 && g.queue.len() >= g.max_buffered_frames as usize)
        {
            return Err(AGAIN);
        }
        let output = allocate(p, input.nb_samples, frame)?;
        checked(av_samples_copy(
            (*output.0).extended_data,
            input.extended_data.cast(),
            0,
            0,
            input.nb_samples,
            p.ch_layout.nb_channels,
            p.format,
        ))?;
        let mut current = g.source;
        while current != g.sink {
            current = (*(*current).outgoing[0]).dst;
            if (*(*current).filter).kind == "volume" {
                amplify(&mut *output.0, (*current).gain)?
            }
        }
        g.queue.try_reserve(1).map_err(|_| ENOMEM)?;
        g.queue.push_back(output);
        g.failed = 0;
        if flags & 8 == 0 {
            av_frame_unref(frame)
        }
        Ok(())
    }
}
pub(super) unsafe fn read(
    g: &mut RawGraph,
    frame: *mut AvFrame,
    n: i32,
    flags: i32,
    pad: bool,
) -> Fallible<()> {
    // SAFETY: 队列中的帧均有相同协商格式。先拼成目标帧，成功后按实际使用的样本推进队列。
    unsafe {
        if !g.audio || n < 0 || frame.is_null() {
            return Err(EINVAL);
        }
        let available = g
            .queue
            .iter()
            .map(|f| (*f.0).nb_samples as i64)
            .sum::<i64>()
            - i64::from(g.audio_offset);
        if available == 0 && g.eof {
            return Err(EOF);
        }
        if available == 0 || (available < i64::from(n) && !g.eof) {
            if flags & 2 == 0 {
                g.failed = g.failed.saturating_add(1)
            }
            return Err(AGAIN);
        }
        let first = g.queue.front().ok_or(AGAIN)?.0;
        let p = (*g.source).params;
        let n = if n == 0 {
            (*first).nb_samples - g.audio_offset
        } else {
            n
        };
        let used = i64::from(n).min(available) as i32;
        let size = if pad { n } else { used };
        let output = allocate(p, size, first)?;
        let f = &mut *output.0;
        let ticks = |samples: i32| {
            let den = i128::from(p.sample_rate) * i128::from(p.tb.num);
            ((i128::from(samples) * i128::from(p.tb.den) + den / 2) / den) as i64
        };
        if f.pts != i64::MIN {
            f.pts = f.pts.saturating_add(ticks(g.audio_offset))
        }
        f.duration = ticks(size);
        let mut offset = g.audio_offset;
        let mut copied = 0;
        let mut pop = 0;
        for next in &g.queue {
            let len = (*next.0).nb_samples;
            let amount = (used - copied).min(len - offset);
            checked(av_samples_copy(
                f.extended_data,
                (*next.0).extended_data.cast(),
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
        if size > used {
            checked(av_samples_set_silence(
                f.extended_data,
                used,
                size - used,
                p.ch_layout.nb_channels,
                p.format,
            ))?
        }
        if flags & 1 == 0 {
            g.queue.drain(..pop);
            g.audio_offset = offset
        }
        av_frame_unref(frame);
        av_frame_move_ref(frame, output.0);
        Ok(())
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
    status(|| unsafe { read(graph(ctx, false)?, frame, n, 0, false) })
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

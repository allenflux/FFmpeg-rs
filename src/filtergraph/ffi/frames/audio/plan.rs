//! 在图配置阶段确定各条连线的采样率、格式和时基。提交帧时只沿配置好的顺序执行。
//! 排空从上游开始，每个重采样器的尾部都继续经过剩余滤镜。
use super::*;
use crate::convert::{FilterResampler, ResampleOptions};
use chunks::Chunks;
use effects::{Fade, Pad, Select};
use time::{Decision, Timestamps, Trim};

enum Effect {
    Pass,
    Delay(delay::Delay),
    Lead {
        pad: Pad,
        shift: i64,
        queue: VecDeque<OwnedFrame>,
    },
    Dsp(dsp::Dsp),
    Hdcd(Box<hdcd::Hdcd>),
    Pan(pan::Pan),
    Fade(Fade),
    Rate,
    Select(Box<Select>),
    Pad(Pad),
    Chunks(Chunks),
    Trim(Trim),
    Pts(Box<Timestamps>),
    TimeBase,
    Volume(*const Context),
}

struct Stage {
    input: Params,
    output: Params,
    effect: Effect,
    convert: Option<FilterResampler>,
}

#[derive(Default)]
pub(in crate::filtergraph::ffi) struct Plan {
    stages: Vec<Stage>,
    drain: usize,
    pub(super) ended: bool,
    failed: Option<i32>,
}

fn choose<T: Copy>(
    list: &str,
    parser: impl Fn(&str) -> Fallible<T>,
    same: impl Fn(T) -> bool,
) -> Fallible<T> {
    let mut selected = None;
    for value in list.split('|') {
        let parsed = parser(value)?;
        if selected.is_none() || same(parsed) {
            selected = Some(parsed)
        }
    }
    selected.ok_or(EINVAL)
}
pub(super) fn layout(value: &str) -> Fallible<ChannelLayout> {
    let s = CString::new(value).map_err(|_| EINVAL)?;
    let mut result = EMPTY_LAYOUT;
    // SAFETY: 仅接受不持有自定义映射的布局。对解析生成的映射按原接口释放。
    unsafe {
        checked(av_channel_layout_from_string(&mut result, s.as_ptr()))?;
        if result.order > 1 || !(1..=32).contains(&result.nb_channels) {
            av_channel_layout_uninit(&mut result);
            return Err(EINVAL);
        }
    }
    Ok(result)
}

fn sample_fmt(name: &str) -> Fallible<i32> {
    (0..12)
        // SAFETY: 采样格式名称来自本库静态表。
        .find(|&v| unsafe { text(av_get_sample_fmt_name(v)) == Ok(name) })
        .ok_or(EINVAL)
}

pub(super) fn boolean(value: &str) -> Fallible<bool> {
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(EINVAL),
    }
}

struct Settings {
    internal: Option<i32>,
    exact: bool,
    linear: bool,
    opts: ResampleOptions,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            internal: None,
            exact: true,
            linear: true,
            opts: ResampleOptions::default(),
        }
    }
}

fn format(kind: &str, args: &str, mut p: Params, settings: &mut Settings) -> Fallible<Params> {
    let explicit = kind == "aresample";
    options(kind, args, |key, value| {
        if explicit && value.contains('|') {
            return Err(EINVAL);
        }
        let number = |low: f64| {
            value
                .parse::<f64>()
                .ok()
                .filter(|v| (low..=f64::from(i32::MAX)).contains(v))
                .map(|v| f64::from(v as f32))
                .ok_or(EINVAL)
        };
        match (explicit, key) {
            (true, "filter_size") => {
                settings.opts.filter_size = value
                    .parse::<u32>()
                    .ok()
                    .filter(|&n| n <= i32::MAX as u32)
                    .ok_or(EINVAL)?
            }
            (true, "phase_shift") => {
                settings.opts.phase_shift = value
                    .parse::<u32>()
                    .ok()
                    .filter(|&n| n <= 24)
                    .ok_or(EINVAL)?
            }
            (true, "async") => settings.opts.async_limit = number(f64::from(i32::MIN))?,
            (true, "min_hard_comp") => settings.opts.min_hard_comp = number(0.)?,
            (true, "first_pts") => {
                let n = value.parse::<i64>().map_err(|_| EINVAL)?;
                settings.opts.first_pts = (n != i64::MIN).then_some(n);
            }
            (true, "internal_sample_fmt" | "tsf") => {
                settings.internal = match value {
                    "none" | "-1" => None,
                    _ => match sample_fmt(value)? {
                        v @ 6..=9 => Some(v),
                        _ => return Err(EINVAL),
                    },
                };
            }
            (true, "exact_rational") => settings.exact = boolean(value)?,
            (true, "linear_interp") => settings.linear = boolean(value)?,

            (true, "sample_rate" | "osr" | "out_sample_rate") | (false, "sample_rates" | "r") => {
                if explicit && value == "0" {
                    return Ok(());
                }
                p.sample_rate = choose(
                    value,
                    |s| {
                        s.parse()
                            .ok()
                            .filter(|n| (1..=768000).contains(n))
                            .ok_or(EINVAL)
                    },
                    |v| v == p.sample_rate,
                )?;
            }
            (true, "osf" | "out_sample_fmt") | (false, "sample_fmts" | "f") => {
                p.format = choose(value, sample_fmt, |v| v == p.format)?;
            }
            (true, "ochl" | "out_chlayout") | (false, "channel_layouts" | "cl") => {
                p.ch_layout = choose(value, layout, |v| {
                    v.order == p.ch_layout.order
                        && v.mask == p.ch_layout.mask
                        && v.nb_channels == p.ch_layout.nb_channels
                })?;
            }
            _ => return Err(EINVAL),
        }
        Ok(())
    })?;
    Ok(p)
}

pub(in crate::filtergraph::ffi) fn validate(kind: &str, args: &str) -> Fallible<()> {
    match kind {
        "hdcd" => {
            hdcd::Config::parse(args)?;
        }
        "pan" => {
            pan::Pan::parse(args, EMPTY_LAYOUT)?;
        }
        "crystalizer" | "extrastereo" | "dcshift" | "earwax" | "agate" | "tremolo"
        | "aemphasis" | "stereotools" => {
            dsp::Dsp::parse(kind, args, 48000)?;
        }
        "adelay" | "aecho" => {
            delay::Delay::parse(kind, args, 48000, 0)?;
        }
        "afade" => {
            Fade::parse(args, 48000)?;
        }
        "asetrate" => {
            effects::rate(args)?;
        }
        "aselect" => {
            Select::parse(args)?;
        }
        "apad" => {
            Pad::parse(args, 48000)?;
        }
        "atrim" => {
            Trim::parse(args, 48000)?;
        }
        "asetpts" => {
            Timestamps::parse(args)?;
        }
        "asetnsamples" => {
            Chunks::parse(args)?;
        }
        "asettb" => {}
        "aresample" | "aformat" => {
            format(kind, args, Params::default(), &mut Settings::default())?;
        }
        _ => return Err(EINVAL),
    }
    Ok(())
}

impl Plan {
    pub(super) fn silence_reports(&mut self) {
        for stage in &mut self.stages {
            if let Effect::Hdcd(hdcd) = &mut stage.effect {
                hdcd.quiet = true;
            }
        }
    }
    pub(super) unsafe fn add(
        &mut self,
        node: *const Context,
        p: Params,
        no_auto: bool,
    ) -> Fallible<Params> {
        // SAFETY: 节点和已初始化的定义由图持有，原始指针只用于读取运行期音量。
        let (kind, args) = unsafe {
            let ctx = node.as_ref().ok_or(EINVAL)?;
            (
                (*ctx.filter).kind,
                ctx.spec
                    .as_deref()
                    .and_then(|s| s.split_once('='))
                    .map_or("", |(_, v)| v),
            )
        };
        let mut output = p;
        let mut settings = Settings::default();
        let effect = match kind {
            "anull" => Effect::Pass,
            "hdcd" => {
                output.format = 2;
                Effect::Hdcd(hdcd::Hdcd::new(args, p)?)
            }
            "adelay" | "aecho" => {
                output.format = dsp::format(kind, p.format);
                if output.ch_layout.nb_channels > 8 {
                    return Err(EINVAL);
                }
                Effect::Delay(delay::Delay::parse(
                    kind,
                    args,
                    p.sample_rate,
                    p.ch_layout.nb_channels as usize,
                )?)
            }
            "crystalizer" | "extrastereo" | "dcshift" | "earwax" | "agate" | "tremolo"
            | "aemphasis" | "stereotools" => {
                output.format = dsp::format(kind, p.format);
                if matches!(kind, "earwax" | "extrastereo" | "stereotools") {
                    output.ch_layout = layout("stereo")?;
                }
                if kind == "earwax" {
                    output.sample_rate = 44100;
                }
                if kind == "aemphasis" && p.ch_layout.nb_channels > 8 {
                    return Err(EINVAL);
                }
                Effect::Dsp(dsp::Dsp::parse(kind, args, p.sample_rate)?)
            }
            "pan" => {
                let pan = pan::Pan::parse(args, p.ch_layout)?;
                output.ch_layout = pan.output;
                if !matches!(av_get_packed_sample_fmt(p.format), 1..=4)
                    || (output.ch_layout.nb_channels > 8 && av_sample_fmt_is_planar(p.format) != 0)
                {
                    return Err(EINVAL);
                }
                Effect::Pan(pan)
            }
            "afade" => {
                if !matches!(av_get_packed_sample_fmt(p.format), 1..=4) {
                    output.format = if av_sample_fmt_is_planar(p.format) != 0 {
                        8
                    } else {
                        3
                    };
                }
                Effect::Fade(Fade::parse(args, p.sample_rate)?)
            }
            "asetrate" => {
                output.sample_rate = effects::rate(args)?;
                if p.tb.num == 1 && p.tb.den == p.sample_rate {
                    output.tb.den = output.sample_rate;
                }
                Effect::Rate
            }
            "aselect" => Effect::Select(Box::new(Select::parse(args)?)),
            "apad" => Effect::Pad(Pad::parse(args, p.sample_rate)?),
            "atrim" => Effect::Trim(Trim::parse(args, p.sample_rate)?),
            "asetnsamples" => Effect::Chunks(Chunks::parse(args)?),
            "asetpts" => Effect::Pts(Box::new(Timestamps::parse(args)?)),
            "asettb" => {
                output.tb = time::timebase(args, p)?;
                Effect::TimeBase
            }
            "volume" => {
                // volume 默认协商单精度浮点，保留原来的平面/交错顺序。
                output.format = if av_sample_fmt_is_planar(p.format) != 0 {
                    8
                } else {
                    3
                };
                Effect::Volume(node)
            }
            "aresample" | "aformat" => {
                // 显式重采样器能直接满足下一级 aformat 限制，避免先降位深再转回。
                // 本级指定的输出参数优先，冲突时由后一级按自动转换策略处理。
                if kind == "aresample" {
                    // SAFETY: 配置入口已验证图的连线，下一节点在计划编译期间保持有效。
                    let next = unsafe {
                        (*node).outgoing[0]
                            .as_ref()
                            .and_then(|link| link.dst.as_ref())
                            .ok_or(EINVAL)?
                    };
                    // 显式转换器优先匹配下一级仅接受的采样格式。
                    if let Some(next) = next.spec.as_deref() {
                        let name = next.split('=').next().unwrap_or_default();
                        output.format = dsp::format(name, p.format);
                        if matches!(name, "earwax" | "extrastereo" | "stereotools") {
                            output.ch_layout = layout("stereo")?;
                        }
                        if name == "earwax" {
                            output.sample_rate = 44100;
                        }
                    }
                    if let Some(opts) = next
                        .spec
                        .as_deref()
                        .and_then(|s| s.strip_prefix("aformat="))
                    {
                        output = format("aformat", opts, p, &mut settings)?;
                    }
                }
                output = format(kind, args, output, &mut settings)?;
                Effect::Pass
            }
            _ => return Err(EINVAL),
        };
        let changed = output.sample_rate != p.sample_rate
            || output.format != p.format
            || output.ch_layout.order != p.ch_layout.order
            || output.ch_layout.mask != p.ch_layout.mask
            || output.ch_layout.nb_channels != p.ch_layout.nb_channels;
        let convert =
            if (changed && !matches!(kind, "asetrate" | "pan" | "hdcd")) || kind == "aresample" {
                if no_auto && kind != "aresample" {
                    return Err(EINVAL);
                }
                output.tb = Ratio {
                    num: 1,
                    den: output.sample_rate,
                };
                Some(FilterResampler::new(
                    (&p.ch_layout, p.format, p.sample_rate),
                    (&output.ch_layout, output.format, output.sample_rate),
                    settings.internal,
                    settings.exact,
                    settings.linear,
                    settings.opts,
                )?)
            } else {
                None
            };
        self.stages.try_reserve(4).map_err(|_| ENOMEM)?;
        let mut convert = convert;
        let mut input = p;
        if let Effect::Delay(delay) = &effect {
            // 在延时线之前补入有限静音，使尾音也经过同一套混合和下游转换。
            if convert.is_some() {
                self.stages.push(Stage {
                    input,
                    output,
                    effect: Effect::Pass,
                    convert: convert.take(),
                });
                input = output;
            }
            if delay.lead > 0 {
                sample_bytes(output, delay.lead)?;
                self.stages.push(Stage {
                    input,
                    output,
                    effect: Effect::Lead {
                        pad: Pad::lead(delay.lead),
                        shift: ticks(output, delay.lead),
                        queue: VecDeque::new(),
                    },
                    convert: None,
                });
            }
            self.stages.push(Stage {
                input,
                output,
                effect: Effect::Pad(Pad::tail(delay.samples())),
                convert: None,
            });
        }
        self.stages.push(Stage {
            input,
            output,
            effect,
            convert,
        });
        Ok(output)
    }

    pub(super) fn add_convert(&mut self, from: Params, to: Params) -> Fallible<()> {
        self.stages.try_reserve(1).map_err(|_| ENOMEM)?;
        let convert = FilterResampler::new(
            (&from.ch_layout, from.format, from.sample_rate),
            (&to.ch_layout, to.format, to.sample_rate),
            None,
            true,
            true,
            ResampleOptions::default(),
        )?;
        self.stages.push(Stage {
            input: from,
            output: to,
            effect: Effect::Pass,
            convert: Some(convert),
        });
        Ok(())
    }

    pub(super) fn drained(&self) -> bool {
        self.drain >= self.stages.len()
    }

    // 在推进任何时间状态之前，为本次每一级转换预留带预算的输出帧。
    // 因队列过满返回 EAGAIN 时，调用者可以先取走旧帧再提交同一帧。
    unsafe fn run(
        &mut self,
        mut current: Option<OwnedFrame>,
        start: usize,
    ) -> Fallible<Option<OwnedFrame>> {
        if let Some(err) = self.failed {
            return Err(err);
        }
        let flushing = current.is_none();
        let empty = if flushing {
            Some(OwnedFrame::new(Reservation::default())?)
        } else {
            None
        };
        let src = current.as_ref().or(empty.as_ref()).ok_or(EINVAL)?.ptr;
        // SAFETY: src 始终指向由当前函数持有的帧，分配前只借用元数据。
        let mut count = unsafe { (*src).nb_samples };
        let mut frames = VecDeque::new();
        for (index, stage) in self.stages.iter_mut().enumerate().skip(start) {
            if flushing
                && index == start
                && let Effect::Pad(pad) = &stage.effect
            {
                pad.check_tail(stage.output)?;
                count = pad.count();
                frames.try_reserve(1).map_err(|_| ENOMEM)?;
                // SAFETY: 排空时继承空帧属性，按待补齐的实际采样数分配。
                frames.push_back(unsafe { allocate(stage.output, count, src, true)? });
            }
            if let Effect::Lead { pad, queue, .. } = &mut stage.effect {
                if !flushing || index != start {
                    queue.try_reserve(1).map_err(|_| ENOMEM)?;
                }
                if pad.count() > 0 {
                    count = pad.count();
                    frames.try_reserve(1).map_err(|_| ENOMEM)?;
                    // SAFETY: 在推进游标之前预留至多 2048 个采样点，静音帧独占输出缓冲。
                    frames.push_back(unsafe { allocate(stage.output, count, src, true)? });
                } else if let Some(first) = queue.front() {
                    // SAFETY: 仅查看队首帧的有效样本数，当前预留过程不会出队。
                    count = unsafe { (*first.ptr).nb_samples };
                }
            }
            if let Effect::Chunks(chunks) = &mut stage.effect {
                let head = chunks.prepare(!flushing || index != start)?;
                let attrs = if head.is_null() { src } else { head };
                count = chunks.size;
                frames.try_reserve(1).map_err(|_| ENOMEM)?;
                // SAFETY: 优先继承最早输入帧的附加属性，队列在本轮预分配期间不出队。
                frames.push_back(unsafe { allocate(stage.output, count, attrs, true)? });
            }
            if matches!(stage.effect, Effect::Pan(_) | Effect::Hdcd(_)) {
                frames.try_reserve(1).map_err(|_| ENOMEM)?;
                // SAFETY: 声道矩阵和 HDCD 都保留采样数，仅输出布局或位深会变化。
                frames.push_back(unsafe { allocate(stage.output, count.max(1), src, true)? });
            }
            if let Some(convert) = &stage.convert {
                count = if flushing && index == start {
                    convert.capacity(0)?.clamp(1, 4096)
                } else {
                    convert.capacity(count)?
                };
                frames.try_reserve(1).map_err(|_| ENOMEM)?;
                // SAFETY: 目标为本级协商参数，容量包含上一级的最大输出和本级的延迟。
                frames.push_back(unsafe { allocate(stage.output, count.max(1), src, true)? });
            }
        }
        // SAFETY: 当前输入和预分配帧各自独占，转换完成后才释放前一帧。
        unsafe {
            for (index, stage) in self.stages.iter_mut().enumerate().skip(start) {
                let p = stage.output;
                if let Some(convert) = &mut stage.convert {
                    let owner = frames.pop_front().ok_or(EINVAL)?;
                    let output = &mut *owner.ptr;
                    let input = current.as_ref().map(|f| &*f.ptr);
                    let pts = if let Some(frame) = input
                        && frame.pts != i64::MIN
                    {
                        let rate = i64::from(stage.input.sample_rate) * i64::from(p.sample_rate);
                        let units = rate
                            .checked_mul(i64::from(stage.input.tb.num))
                            .ok_or(EINVAL)?;
                        crate::av_rescale(frame.pts, units, i64::from(stage.input.tb.den))
                    } else {
                        i64::MIN
                    };
                    if let Err(code) = convert.process(input, output, pts) {
                        self.failed = Some(code);
                        return Err(code);
                    }
                    if output.nb_samples == 0 {
                        if flushing && index == start {
                            self.drain = start + 1
                        }
                        return Ok(None);
                    }
                    current = Some(owner);
                }
                if let Effect::Chunks(chunks) = &mut stage.effect {
                    let owner = frames.pop_front().ok_or(EINVAL)?;
                    current = chunks.apply(current, owner, p)?;
                    if current.is_none() {
                        return Ok(None);
                    }
                }
                if flushing
                    && index == start
                    && let Effect::Pad(pad) = &mut stage.effect
                {
                    let owner = frames.pop_front().ok_or(EINVAL)?;
                    pad.fill(&mut *owner.ptr, p)?;
                    current = Some(owner);
                }
                if let Effect::Lead { pad, queue, shift } = &mut stage.effect {
                    if let Some(input) = current.take() {
                        queue.push_back(input)
                    }
                    if pad.count() > 0 {
                        let owner = frames.pop_front().ok_or(EINVAL)?;
                        pad.fill(&mut *owner.ptr, p)?;
                        current = Some(owner);
                    } else {
                        let owner = queue.pop_front().ok_or(EINVAL)?;
                        let pts = &mut (*owner.ptr).pts;
                        if *pts != i64::MIN {
                            *pts = pts.saturating_add(*shift)
                        }
                        current = Some(owner);
                    }
                }
                if matches!(stage.effect, Effect::Pan(_) | Effect::Hdcd(_)) {
                    let owner = frames.pop_front().ok_or(EINVAL)?;
                    let input = &*current.as_ref().ok_or(EINVAL)?.ptr;
                    match &mut stage.effect {
                        Effect::Pan(pan) => pan.mix(input, &mut *owner.ptr)?,
                        Effect::Hdcd(hdcd) => hdcd.apply(input, &mut *owner.ptr)?,
                        _ => return Err(EINVAL),
                    }
                    current = Some(owner);
                }
                let frame = &mut *current.as_ref().ok_or(EINVAL)?.ptr;
                match &mut stage.effect {
                    Effect::Pass
                    | Effect::Chunks(_)
                    | Effect::Pan(_)
                    | Effect::Hdcd(_)
                    | Effect::Lead { .. } => {}
                    Effect::Dsp(dsp) => dsp.apply(frame)?,
                    Effect::Delay(delay) => delay.apply(frame)?,
                    Effect::Fade(fade) => fade.apply(frame, p)?,
                    Effect::Rate => {
                        if (stage.input.tb.num != 1
                            || stage.input.tb.den != stage.input.sample_rate)
                            && frame.pts != i64::MIN
                        {
                            frame.pts = crate::av_rescale(
                                frame.pts,
                                i64::from(stage.input.sample_rate),
                                i64::from(p.sample_rate),
                            );
                        }
                        frame.sample_rate = p.sample_rate;
                    }
                    Effect::Select(select) => {
                        if !select.keep(frame, p)? {
                            return Ok(None);
                        }
                    }
                    Effect::Pad(pad) => {
                        if !flushing || index != start {
                            pad.observe(frame, p)
                        }
                    }
                    Effect::Trim(trim) => match trim.apply(frame, p)? {
                        Decision::Keep => {}
                        Decision::Drop => return Ok(None),
                        Decision::End => {
                            self.ended = true;
                            self.drain = index + 1;
                            return Ok(None);
                        }
                    },
                    Effect::Pts(pts) => pts.apply(frame, p),
                    Effect::TimeBase => frame.pts = time::rescale(frame.pts, stage.input.tb, p.tb),
                    Effect::Volume(node) => amplify(frame, (**node).gain)?,
                }
                frame.duration = ticks(p, frame.nb_samples);
            }
        }
        Ok(current)
    }

    pub(super) unsafe fn process(&mut self, frame: OwnedFrame) -> Fallible<Option<OwnedFrame>> {
        if self.ended {
            return Ok(None);
        }
        // SAFETY: 当前帧已经核对过输入参数，由该次调用独占。
        unsafe { self.run(Some(frame), 0) }
    }

    pub(super) unsafe fn pull(&mut self, eof: bool) -> Fallible<Option<OwnedFrame>> {
        while !self.drained() {
            // 优先取最下游已经凑满的分块。只有在上游全部结束后才允许补静音。
            let ready = self
                .stages
                .iter()
                .enumerate()
                .skip(self.drain)
                .rfind(|(_, s)| {
                    matches!(&s.effect, Effect::Chunks(c) if c.ready())
                        || matches!(&s.effect,Effect::Lead{queue,..} if !queue.is_empty())
                        || s.convert.as_ref().is_some_and(FilterResampler::pending)
                })
                .map(|(i, _)| i);
            let start = if let Some(i) = ready {
                i
            } else if eof || self.ended {
                let stage = &self.stages[self.drain];
                if stage.convert.is_none()
                    && !matches!(&stage.effect, Effect::Pad(pad) if pad.count()>0)
                    && !matches!(&stage.effect, Effect::Chunks(c) if !c.empty())
                {
                    self.drain += 1;
                    continue;
                }
                self.drain
            } else {
                return Ok(None);
            };
            // SAFETY: 从第一个可用的分块器或尚未排空的转换器开始，尾帧同样经过后续节点。
            if let Some(frame) = unsafe { self.run(None, start) }? {
                return Ok(Some(frame));
            }
        }
        Ok(None)
    }
}

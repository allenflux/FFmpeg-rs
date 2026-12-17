//! 在图配置阶段确定各条连线的采样率、格式和时基。提交帧时只沿配置好的顺序执行。
//! 排空从上游开始，每个重采样器的尾部都继续经过剩余滤镜。
use super::*;
use crate::convert::{FilterResampler, ResampleOptions};
use chunks::Chunks;
use time::{Decision, Timestamps, Trim};

enum Effect {
    Pass,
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
fn layout(value: &str) -> Fallible<ChannelLayout> {
    let s = CString::new(value).map_err(|_| EINVAL)?;
    let mut result = EMPTY_LAYOUT;
    // SAFETY: 仅接受不持有自定义映射的布局。对解析生成的映射按原接口释放。
    unsafe {
        checked(av_channel_layout_from_string(&mut result, s.as_ptr()))?;
        if result.order > 1 || !(1..=8).contains(&result.nb_channels) {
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
        let convert = if changed || kind == "aresample" {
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
        self.stages.try_reserve(1).map_err(|_| ENOMEM)?;
        self.stages.push(Stage {
            input: p,
            output,
            effect,
            convert,
        });
        Ok(output)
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
            if let Effect::Chunks(chunks) = &mut stage.effect {
                let head = chunks.prepare(!flushing || index != start)?;
                let attrs = if head.is_null() { src } else { head };
                count = chunks.size;
                frames.try_reserve(1).map_err(|_| ENOMEM)?;
                // SAFETY: 优先继承最早输入帧的附加属性，队列在本轮预分配期间不出队。
                frames.push_back(unsafe { allocate(stage.output, count, attrs, true)? });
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
                let frame = &mut *current.as_ref().ok_or(EINVAL)?.ptr;
                match &mut stage.effect {
                    Effect::Pass | Effect::Chunks(_) => {}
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
                        || s.convert.as_ref().is_some_and(FilterResampler::pending)
                })
                .map(|(i, _)| i);
            let start = if let Some(i) = ready {
                i
            } else if eof || self.ended {
                let stage = &self.stages[self.drain];
                if stage.convert.is_none()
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

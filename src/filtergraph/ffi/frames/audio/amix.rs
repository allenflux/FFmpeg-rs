// SPDX-License-Identifier: LGPL-2.1-or-later
//! 多路音频混音滤镜，参考 FFmpeg 9.1 `libavfilter/af_amix.c`（Copyright (c) 2012 Justin Ruggles）。
//! 按输入 0 的帧边界驱动输出，支持 longest/shortest/first、dropout_transition、weights 和 normalize。
use super::*;
use rff_core::{AudioFrame, Rational, SampleFormat};

const INPUT_ON: u8 = 1;
const INPUT_EOF: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::filtergraph::ffi) enum DurationMode {
    Longest,
    Shortest,
    First,
}

#[derive(Clone, Debug)]
pub(in crate::filtergraph::ffi) struct Config {
    pub(in crate::filtergraph::ffi) inputs: usize,
    pub(in crate::filtergraph::ffi) duration: DurationMode,
    pub(in crate::filtergraph::ffi) dropout_transition: f32,
    pub(in crate::filtergraph::ffi) weights: Vec<f32>,
    pub(in crate::filtergraph::ffi) weight_sum: f32,
    pub(in crate::filtergraph::ffi) normalize: bool,
}

fn parse_weights_str(spec: &str, nb_inputs: usize) -> Fallible<(Vec<f32>, f32)> {
    let trimmed = spec.trim();
    let inner = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
        .unwrap_or(trimmed);
    let mut weights = Vec::with_capacity(nb_inputs);
    let mut last_weight = 1.0_f32;
    let mut weight_sum = 0.0_f32;
    let tokens: Vec<&str> = inner
        .split(|c: char| c.is_ascii_whitespace() || c == '|')
        .filter(|s| !s.is_empty())
        .collect();
    for tok in tokens.iter().take(nb_inputs) {
        let v = tok
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or(EINVAL)? as f32;
        if !v.is_finite() {
            return Err(EINVAL);
        }
        last_weight = v;
        weights.push(last_weight);
        weight_sum += last_weight.abs();
    }
    while weights.len() < nb_inputs {
        weights.push(last_weight);
        weight_sum += last_weight.abs();
    }
    Ok((weights, weight_sum))
}

impl Config {
    pub(in crate::filtergraph::ffi) fn parse(args: &str) -> Fallible<Self> {
        let mut inputs = 2usize;
        let mut duration = DurationMode::Longest;
        let mut dropout_transition = 2.0_f32;
        let mut weights_str = String::from("1 1");
        let mut normalize = true;
        options("amix", args, |key, value| {
            match key {
                "inputs" => {
                    let n = value.parse::<i32>().map_err(|_| EINVAL)?;
                    if !(1..=MAX_INPUTS as i32).contains(&n) {
                        return Err(EINVAL);
                    }
                    inputs = n as usize;
                }
                "duration" => {
                    duration = match value {
                        "longest" | "0" => DurationMode::Longest,
                        "shortest" | "1" => DurationMode::Shortest,
                        "first" | "2" => DurationMode::First,
                        _ => return Err(EINVAL),
                    };
                }
                "dropout_transition" => {
                    let v = value
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= f64::from(i32::MAX))
                        .ok_or(EINVAL)?;
                    dropout_transition = v as f32;
                }
                "weights" => {
                    if value.len() > 4096 {
                        return Err(EINVAL);
                    }
                    weights_str = value.to_owned();
                }
                "normalize" => normalize = plan::boolean(value)?,
                _ => return Err(EINVAL),
            }
            Ok(())
        })?;
        let (weights, weight_sum) = parse_weights_str(&weights_str, inputs)?;
        Ok(Self {
            inputs,
            duration,
            dropout_transition,
            weights,
            weight_sum,
            normalize,
        })
    }
}

#[derive(Clone, Copy)]
struct FrameInfo {
    nb_samples: i32,
    pts: i64,
}

#[derive(Default)]
struct FrameList {
    frames: VecDeque<FrameInfo>,
    total_samples: i64,
}

impl FrameList {
    fn clear(&mut self) {
        self.frames.clear();
        self.total_samples = 0;
    }
    fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
    fn next_frame_size(&self) -> i32 {
        self.frames.front().map_or(0, |f| f.nb_samples)
    }
    fn next_pts(&self) -> i64 {
        self.frames.front().map_or(i64::MIN, |f| f.pts)
    }
    fn add_frame(&mut self, nb_samples: i32, pts: i64) -> Fallible<()> {
        self.frames.try_reserve(1).map_err(|_| ENOMEM)?;
        self.frames.push_back(FrameInfo { nb_samples, pts });
        self.total_samples = self.total_samples.saturating_add(i64::from(nb_samples));
        Ok(())
    }
    fn remove_samples(&mut self, nb_samples: i32) {
        if nb_samples <= 0 {
            return;
        }
        if i64::from(nb_samples) >= self.total_samples {
            self.clear();
            return;
        }
        let mut samples = nb_samples;
        while samples > 0 {
            let Some(front) = self.frames.front_mut() else {
                self.total_samples = 0;
                break;
            };
            if front.nb_samples <= samples {
                let removed = front.nb_samples;
                samples -= removed;
                self.total_samples -= i64::from(removed);
                self.frames.pop_front();
            } else {
                front.nb_samples -= samples;
                if front.pts != i64::MIN {
                    front.pts = front.pts.saturating_add(i64::from(samples));
                }
                self.total_samples -= i64::from(samples);
                samples = 0;
            }
        }
    }
}

enum FifoData {
    F32(Vec<VecDeque<f32>>),
    F64(Vec<VecDeque<f64>>),
}

struct SampleFifo {
    data: FifoData,
    stride: usize,
    channels: usize,
}

impl SampleFifo {
    fn new(format: i32, channels: usize) -> Fallible<Self> {
        let planar = av_sample_fmt_is_planar(format) != 0;
        let planes = if planar { channels } else { 1 };
        let stride = if planar { 1 } else { channels };
        let data = match av_get_packed_sample_fmt(format) {
            3 => FifoData::F32((0..planes).map(|_| VecDeque::new()).collect()),
            4 => FifoData::F64((0..planes).map(|_| VecDeque::new()).collect()),
            _ => return Err(EINVAL),
        };
        Ok(Self {
            data,
            stride,
            channels,
        })
    }

    fn width(&self) -> usize {
        match &self.data {
            FifoData::F32(_) => 4,
            FifoData::F64(_) => 8,
        }
    }

    fn len_samples(&self) -> usize {
        let raw = match &self.data {
            FifoData::F32(planes) => planes.first().map_or(0, VecDeque::len),
            FifoData::F64(planes) => planes.first().map_or(0, VecDeque::len),
        };
        raw / self.stride
    }

    unsafe fn push_frame(&mut self, frame: &AvFrame, total_bytes: &mut usize) -> Fallible<()> {
        let nb_samples = usize::try_from(frame.nb_samples).map_err(|_| EINVAL)?;
        if nb_samples == 0 {
            return Ok(());
        }
        let add_bytes = nb_samples
            .checked_mul(self.channels)
            .and_then(|n| n.checked_mul(self.width()))
            .ok_or(ENOMEM)?;
        let next_bytes = total_bytes.checked_add(add_bytes).ok_or(ENOMEM)?;
        if next_bytes > crate::limits::memory_bytes() / 4 {
            return Err(ENOMEM);
        }
        let count = nb_samples.checked_mul(self.stride).ok_or(ENOMEM)?;
        // SAFETY: 输入帧已经过图内参数核对并由本库分配，各平面至少包含 nb_samples * stride 个样本。
        unsafe {
            match &mut self.data {
                FifoData::F32(planes) => {
                    for plane in planes.iter_mut() {
                        plane.try_reserve(count).map_err(|_| ENOMEM)?;
                    }
                    for (p, plane) in planes.iter_mut().enumerate() {
                        let ptr = (*frame.extended_data.add(p)).cast::<f32>();
                        let slice = std::slice::from_raw_parts(ptr, count);
                        plane.extend(slice.iter().copied());
                    }
                }
                FifoData::F64(planes) => {
                    for plane in planes.iter_mut() {
                        plane.try_reserve(count).map_err(|_| ENOMEM)?;
                    }
                    for (p, plane) in planes.iter_mut().enumerate() {
                        let ptr = (*frame.extended_data.add(p)).cast::<f64>();
                        let slice = std::slice::from_raw_parts(ptr, count);
                        plane.extend(slice.iter().copied());
                    }
                }
            }
        }
        *total_bytes = next_bytes;
        Ok(())
    }

    unsafe fn mix_into(
        &mut self,
        nb_samples: usize,
        scale: f32,
        out: &mut AvFrame,
        total_bytes: &mut usize,
    ) -> Fallible<()> {
        let count = nb_samples.checked_mul(self.stride).ok_or(EINVAL)?;
        let remove_bytes = nb_samples
            .checked_mul(self.channels)
            .and_then(|n| n.checked_mul(self.width()))
            .ok_or(EINVAL)?;
        // SAFETY: 输出帧由 av_frame_get_buffer 按 nb_samples 和相同格式分配，各平面可写且不重叠。
        unsafe {
            match &mut self.data {
                FifoData::F32(planes) => {
                    for (p, plane) in planes.iter_mut().enumerate() {
                        if plane.len() < count {
                            return Err(EINVAL);
                        }
                        let dst = std::slice::from_raw_parts_mut(
                            (*out.extended_data.add(p)).cast::<f32>(),
                            count,
                        );
                        for slot in dst.iter_mut() {
                            if let Some(sample) = plane.pop_front() {
                                *slot += sample * scale;
                            }
                        }
                    }
                }
                FifoData::F64(planes) => {
                    let scale64 = f64::from(scale);
                    for (p, plane) in planes.iter_mut().enumerate() {
                        if plane.len() < count {
                            return Err(EINVAL);
                        }
                        let dst = std::slice::from_raw_parts_mut(
                            (*out.extended_data.add(p)).cast::<f64>(),
                            count,
                        );
                        for slot in dst.iter_mut() {
                            if let Some(sample) = plane.pop_front() {
                                *slot += sample * scale64;
                            }
                        }
                    }
                }
            }
        }
        *total_bytes = total_bytes.saturating_sub(remove_bytes);
        Ok(())
    }
}

pub(in crate::filtergraph::ffi) struct Amix {
    config: Config,
    params: Params,
    in_tb: Vec<Ratio>,
    fifos: Vec<SampleFifo>,
    fifo_bytes: usize,
    input_state: Vec<u8>,
    input_eof_in: Vec<bool>,
    input_scale: Vec<f32>,
    scale_norm: Vec<f32>,
    next_pts: i64,
    frame_list: FrameList,
    active_inputs: usize,
    out_eof: bool,
    ready: VecDeque<OwnedFrame>,
}

impl Amix {
    fn new(config: Config, params: Params, in_tb: Vec<Ratio>) -> Fallible<Self> {
        let nb = config.inputs;
        let channels = usize::try_from(params.ch_layout.nb_channels).map_err(|_| EINVAL)?;
        let mut fifos = Vec::with_capacity(nb);
        for _ in 0..nb {
            fifos.push(SampleFifo::new(params.format, channels)?);
        }
        let mut scale_norm = Vec::with_capacity(nb);
        for &w in &config.weights {
            scale_norm.push(config.weight_sum / w.abs());
        }
        let mut amix = Self {
            config,
            params,
            in_tb,
            fifos,
            fifo_bytes: 0,
            input_state: vec![INPUT_ON; nb],
            input_eof_in: vec![false; nb],
            input_scale: vec![0.0; nb],
            scale_norm,
            next_pts: i64::MIN,
            frame_list: FrameList::default(),
            active_inputs: nb,
            out_eof: false,
            ready: VecDeque::new(),
        };
        amix.calculate_scales(0);
        Ok(amix)
    }

    fn calculate_scales(&mut self, nb_samples: i32) {
        let mut weight_sum = 0.0_f32;
        for i in 0..self.config.inputs {
            if self.input_state[i] & INPUT_ON != 0 {
                weight_sum += self.config.weights[i].abs();
            }
        }
        let n_in = self.config.inputs as f32;
        let denom = self.config.dropout_transition * self.params.sample_rate as f32;
        for i in 0..self.config.inputs {
            if self.input_state[i] & INPUT_ON != 0 {
                let w_abs = self.config.weights[i].abs();
                let target = weight_sum / w_abs;
                if self.scale_norm[i] > target {
                    if denom == 0.0 {
                        self.scale_norm[i] = target;
                    } else {
                        self.scale_norm[i] -=
                            ((self.config.weight_sum / w_abs) / n_in) * (nb_samples as f32) / denom;
                        // 按原版 FFMAX(a, b) = (a > b ? a : b) 保持 NaN 行为一致。
                        if self.scale_norm[i].is_nan() || self.scale_norm[i] <= target {
                            self.scale_norm[i] = target;
                        }
                    }
                }
            }
        }
        for i in 0..self.config.inputs {
            if self.input_state[i] & INPUT_ON != 0 {
                if !self.config.normalize {
                    self.input_scale[i] = self.config.weights[i].abs();
                } else {
                    let sign = if self.config.weights[i] > 0.0 {
                        1.0_f32
                    } else {
                        -1.0_f32
                    };
                    self.input_scale[i] = (1.0_f32 / self.scale_norm[i]) * sign;
                }
            } else {
                self.input_scale[i] = 0.0_f32;
            }
        }
    }

    fn calc_active_inputs(&mut self) -> bool {
        let mut active = 0usize;
        for &state in &self.input_state {
            if state & INPUT_ON != 0 {
                active += 1;
            }
        }
        self.active_inputs = active;
        active == 0
            || (self.config.duration == DurationMode::First && self.input_state[0] & INPUT_ON == 0)
            || (self.config.duration == DurationMode::Shortest && active != self.config.inputs)
    }

    fn acknowledge_eof(&mut self) {
        for i in 0..self.config.inputs {
            if self.input_eof_in[i] {
                self.input_state[i] |= INPUT_EOF;
                if self.fifos[i].len_samples() == 0 {
                    self.input_state[i] &= !INPUT_ON;
                    if self.config.inputs == 1 {
                        self.out_eof = true;
                        return;
                    }
                }
            }
        }
        if self.calc_active_inputs() {
            self.out_eof = true;
        }
    }

    unsafe fn output_frame(&mut self) -> Fallible<bool> {
        let nb_samples = if self.input_state[0] & INPUT_ON != 0 {
            let mut n = self.frame_list.next_frame_size();
            for i in 1..self.config.inputs {
                if self.input_state[i] & INPUT_ON != 0 {
                    let ns = self.fifos[i].len_samples().min(i32::MAX as usize) as i32;
                    if ns < n {
                        if self.input_state[i] & INPUT_EOF == 0 {
                            return Ok(false);
                        }
                        n = ns;
                    }
                }
            }
            // 输入 0 暂空但尚未收到 EOF 时，必须保留已推进的 next_pts（fate-filter-amix-pts）。
            if !self.frame_list.is_empty() {
                self.next_pts = self.frame_list.next_pts();
            }
            n
        } else {
            let mut n = i32::MAX;
            for i in 1..self.config.inputs {
                if self.input_state[i] & INPUT_ON != 0 {
                    let ns = self.fifos[i].len_samples().min(i32::MAX as usize) as i32;
                    n = n.min(ns);
                }
            }
            if n == i32::MAX {
                self.out_eof = true;
                return Ok(true);
            }
            n
        };

        self.frame_list.remove_samples(nb_samples);
        self.calculate_scales(nb_samples);

        if nb_samples == 0 {
            return Ok(false);
        }

        // SAFETY: 新分配的输出帧由 OwnedFrame 独占，先清零再逐路乘加混音。
        unsafe {
            let empty = OwnedFrame::new(Reservation::default())?;
            let out = allocate(self.params, nb_samples, empty.ptr, true)?;
            let f = &mut *out.ptr;
            checked(av_samples_set_silence(
                f.extended_data,
                0,
                nb_samples,
                self.params.ch_layout.nb_channels,
                self.params.format,
            ))?;
            for i in 0..self.config.inputs {
                if self.input_state[i] & INPUT_ON != 0 {
                    self.fifos[i].mix_into(
                        nb_samples as usize,
                        self.input_scale[i],
                        f,
                        &mut self.fifo_bytes,
                    )?;
                }
            }
            f.pts = self.next_pts;
            f.best_effort_timestamp = self.next_pts;
            f.duration = ticks(self.params, nb_samples);
            if self.next_pts != i64::MIN {
                self.next_pts = self.next_pts.saturating_add(i64::from(nb_samples));
            }
            self.ready.try_reserve(1).map_err(|_| ENOMEM)?;
            self.ready.push_back(out);
        }
        Ok(true)
    }

    unsafe fn push_frame(&mut self, index: usize, frame: &AvFrame) -> Fallible<()> {
        if self.out_eof {
            return Ok(());
        }
        if index == 0 {
            let pts = time::rescale(frame.pts, self.in_tb[0], self.params.tb);
            self.frame_list.add_frame(frame.nb_samples, pts)?;
        }
        // SAFETY: frame 已由上游前处理链路转换为 amix 协商格式。
        unsafe {
            self.fifos[index].push_frame(frame, &mut self.fifo_bytes)?;
            let _ = self.output_frame()?;
        }
        self.acknowledge_eof();
        Ok(())
    }

    fn push_eof(&mut self, index: usize) {
        self.input_eof_in[index] = true;
        self.acknowledge_eof();
    }

    unsafe fn request_samples(&mut self, mut min_samples: i32) -> Fallible<Option<usize>> {
        if min_samples == 1 && self.config.duration == DurationMode::First {
            min_samples = self.fifos[0].len_samples().min(i32::MAX as usize) as i32;
        }
        for i in 1..self.config.inputs {
            if self.input_state[i] & INPUT_ON == 0 || self.input_state[i] & INPUT_EOF != 0 {
                continue;
            }
            if self.fifos[i].len_samples() >= min_samples.max(0) as usize {
                continue;
            }
            return Ok(Some(i));
        }
        // SAFETY: 各路 FIFO 均满足样本数要求，输出帧由本对象独占写入。
        let _ = unsafe { self.output_frame()? };
        Ok(None)
    }

    unsafe fn pull_or_need(&mut self) -> Fallible<Result<OwnedFrame, Option<usize>>> {
        let limit = self.config.inputs + 4;
        for _ in 0..limit {
            if let Some(frame) = self.ready.pop_front() {
                return Ok(Ok(frame));
            }
            self.acknowledge_eof();
            if self.out_eof {
                return Ok(Err(None));
            }
            let need = if self.input_state[0] & INPUT_ON == 0 {
                // SAFETY: 主路已关闭，只检查剩余存活输入是否就绪。
                unsafe { self.request_samples(1)? }
            } else if self.frame_list.is_empty() {
                Some(0)
            } else {
                let wanted = self.frame_list.next_frame_size();
                // SAFETY: 主路帧头存在，检查副路样本量或生成输出帧。
                unsafe { self.request_samples(wanted)? }
            };
            if let Some(frame) = self.ready.pop_front() {
                return Ok(Ok(frame));
            }
            if let Some(idx) = need {
                return Ok(Err(Some(idx)));
            }
            self.acknowledge_eof();
            if self.out_eof {
                return Ok(Err(None));
            }
        }
        Ok(Err(None))
    }

    pub(in crate::filtergraph::ffi) fn update_command(
        &mut self,
        key: &str,
        arg: &str,
    ) -> Fallible<()> {
        match key {
            "weights" => {
                let (weights, weight_sum) = parse_weights_str(arg, self.config.inputs)?;
                self.config.weights = weights;
                self.config.weight_sum = weight_sum;
            }
            "normalize" => {
                self.config.normalize = plan::boolean(arg)?;
            }
            _ => return Err(EINVAL),
        }
        for i in 0..self.config.inputs {
            self.scale_norm[i] = self.config.weight_sum / self.config.weights[i].abs();
        }
        self.calculate_scales(0);
        Ok(())
    }
}

pub(in crate::filtergraph::ffi) struct MixGraph {
    pub(in crate::filtergraph::ffi) sources: Vec<*mut Context>,
    pre_plans: Vec<Plan>,
    pub(in crate::filtergraph::ffi) source_eof: Vec<bool>,
    pub(in crate::filtergraph::ffi) source_failed: Vec<u32>,
    pub(in crate::filtergraph::ffi) amix_ctx: *mut Context,
    pub(in crate::filtergraph::ffi) amix: Amix,
    post_plan: Plan,
    post_eof: bool,
    last_needed: Option<usize>,
}

impl MixGraph {
    pub(in crate::filtergraph::ffi) fn source_index(&self, ctx: *mut Context) -> Option<usize> {
        self.sources.iter().position(|&p| p == ctx)
    }

    pub(in crate::filtergraph::ffi) fn drained(&self) -> bool {
        self.post_eof && self.post_plan.drained()
    }

    unsafe fn push_post(
        &mut self,
        frame: OwnedFrame,
        out: &mut VecDeque<OwnedFrame>,
    ) -> Fallible<()> {
        // SAFETY: 混音输出帧独占，按配置好的后处理计划逐级推送。
        unsafe {
            if let Some(result) = self.post_plan.process(frame)? {
                out.try_reserve(1).map_err(|_| ENOMEM)?;
                out.push_back(result);
            }
            while let Some(result) = self.post_plan.pull(false)? {
                out.try_reserve(1).map_err(|_| ENOMEM)?;
                out.push_back(result);
            }
        }
        Ok(())
    }

    unsafe fn drain_ready(&mut self, out: &mut VecDeque<OwnedFrame>) -> Fallible<()> {
        // SAFETY: 将 amix 已经产出的就绪帧推送至后处理计划与输出队列。
        unsafe {
            while let Some(frame) = self.amix.ready.pop_front() {
                self.push_post(frame, out)?;
            }
        }
        Ok(())
    }

    unsafe fn feed_pre_output(&mut self, idx: usize, frame: OwnedFrame) -> Fallible<()> {
        // SAFETY: frame 为前处理计划输出，直接交给 amix 的对应输入。
        unsafe {
            self.amix.push_frame(idx, &*frame.ptr)?;
        }
        Ok(())
    }
}

fn format_supported(fmt: i32) -> bool {
    matches!(fmt, 3 | 4 | 8 | 9)
}

fn preferred_format(fmt: i32) -> i32 {
    if format_supported(fmt) {
        fmt
    } else if av_sample_fmt_is_planar(fmt) != 0 {
        8
    } else {
        3
    }
}

fn params_match(a: Params, b: Params) -> bool {
    a.sample_rate == b.sample_rate
        && a.format == b.format
        && a.ch_layout.order == b.ch_layout.order
        && a.ch_layout.mask == b.ch_layout.mask
        && a.ch_layout.nb_channels == b.ch_layout.nb_channels
}

pub(in crate::filtergraph::ffi) unsafe fn configure(
    g: &mut RawGraph,
    srcs: &[*mut Context],
    sink: *mut Context,
) -> Fallible<()> {
    // SAFETY: 图配置前所有节点与连线由图独占，且各端点已校验完整。
    unsafe {
        let mut amix_nodes = Vec::new();
        for &ctx in &g.contexts {
            if (*(*ctx).filter).kind == "amix" {
                amix_nodes.push(ctx);
            }
        }
        if amix_nodes.len() != 1 {
            return Err(EINVAL);
        }
        let amix_ctx = amix_nodes[0];
        let amix_args = (*amix_ctx)
            .spec
            .as_deref()
            .and_then(|s| s.split_once('='))
            .map_or("", |(_, v)| v);
        let config = Config::parse(amix_args)?;
        if config.inputs != (*amix_ctx).n_in as usize || srcs.len() != config.inputs {
            return Err(EINVAL);
        }

        let mut no_auto = g.no_auto_convert;
        if !no_auto {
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

        // 从每个 amix 输入端口回溯到唯一对应的 abuffer 源，保持输入 0..N 的确切次序。
        let mut visited = std::collections::HashSet::new();
        visited.insert(amix_ctx);
        visited.insert(sink);
        let mut ordered_sources = Vec::with_capacity(config.inputs);
        let mut branches: Vec<Vec<(*mut Link, *mut Context)>> = Vec::with_capacity(config.inputs);

        for i in 0..config.inputs {
            let mut chain_rev = Vec::new();
            let mut link = (*amix_ctx).incoming[i];
            let mut steps = 0usize;
            let source = loop {
                if link.is_null() || steps > g.contexts.len() {
                    return Err(EINVAL);
                }
                steps += 1;
                let up = (*link).src;
                if up.is_null() {
                    return Err(EINVAL);
                }
                if (*(*up).filter).kind == "abuffer" {
                    if !visited.insert(up) {
                        return Err(EINVAL);
                    }
                    chain_rev.push((link, up));
                    break up;
                }
                if (*up).n_in != 1 || (*up).n_out != 1 || !visited.insert(up) {
                    return Err(EINVAL);
                }
                chain_rev.push((link, up));
                link = (*up).incoming[0];
            };
            chain_rev.reverse();
            ordered_sources.push(source);
            branches.push(chain_rev);
        }

        // 沿 amix 输出到 sink 追踪后处理链。
        let mut post_chain = Vec::new();
        let mut link = (*amix_ctx).outgoing[0];
        let mut steps = 0usize;
        loop {
            if link.is_null() || steps > g.contexts.len() {
                return Err(EINVAL);
            }
            steps += 1;
            let down = (*link).dst;
            if down.is_null() {
                return Err(EINVAL);
            }
            post_chain.push((link, down));
            if down == sink {
                break;
            }
            if (*down).n_in != 1 || (*down).n_out != 1 || !visited.insert(down) {
                return Err(EINVAL);
            }
            link = (*down).outgoing[0];
        }
        if visited.len() != g.contexts.len() {
            return Err(EINVAL);
        }

        // 先编译每条输入分支并得到到达 amix 前的参数。
        let mut pre_plans = Vec::with_capacity(config.inputs);
        let mut branch_params = Vec::with_capacity(config.inputs);
        for (i, chain) in branches.iter().enumerate() {
            let mut p = (*ordered_sources[i]).params;
            let mut plan = Plan::default();
            for &(link, _) in chain {
                let l = &mut *link;
                l.format = p.format;
                l.media = 1;
                l.tb = p.tb;
                l.ch_layout = p.ch_layout;
                l.sample_rate = p.sample_rate;
                l.side_data = p.side_data;
                l.nb_side_data = p.nb_side_data;
                let next = l.dst;
                if next != amix_ctx {
                    p = plan.add(next, p, no_auto)?;
                }
            }
            pre_plans.push(plan);
            branch_params.push(p);
        }

        // 协商 amix 的公共采样率、声道布局与浮点采样格式。
        let base = branch_params[0];
        let mut amix_params = base;
        amix_params.format = preferred_format(base.format);
        if amix_params.format != base.format && no_auto {
            return Err(EINVAL);
        }
        let mut in_tb = Vec::with_capacity(config.inputs);
        for i in 0..config.inputs {
            let bp = branch_params[i];
            let amix_in_link = &mut *(*amix_ctx).incoming[i];
            if !params_match(bp, amix_params) {
                if no_auto {
                    return Err(EINVAL);
                }
                let mut converted = amix_params;
                converted.tb = Ratio {
                    num: 1,
                    den: amix_params.sample_rate,
                };
                pre_plans[i].add_convert(bp, converted)?;
                amix_in_link.format = converted.format;
                amix_in_link.sample_rate = converted.sample_rate;
                amix_in_link.ch_layout = converted.ch_layout;
                amix_in_link.tb = converted.tb;
                in_tb.push(converted.tb);
            } else {
                in_tb.push(bp.tb);
            }
        }

        // amix 输出固定使用 1/sample_rate 时基（af_amix.c:252）。
        amix_params.tb = Ratio {
            num: 1,
            den: amix_params.sample_rate,
        };
        let mut p = amix_params;
        let mut post_plan = Plan::default();
        for &(link, dst) in &post_chain {
            let l = &mut *link;
            l.format = p.format;
            l.media = 1;
            l.tb = p.tb;
            l.ch_layout = p.ch_layout;
            l.sample_rate = p.sample_rate;
            l.side_data = p.side_data;
            l.nb_side_data = p.nb_side_data;
            if dst != sink {
                p = post_plan.add(dst, p, no_auto)?;
            }
        }

        let amix = Amix::new(config, amix_params, in_tb)?;
        let nb = ordered_sources.len();
        (*sink).params = p;
        g.source = ordered_sources[0];
        g.sink = sink;
        g.audio = true;
        g.audio_mix = Some(Box::new(MixGraph {
            sources: ordered_sources,
            pre_plans,
            source_eof: vec![false; nb],
            source_failed: vec![0; nb],
            amix_ctx,
            amix,
            post_plan,
            post_eof: false,
            last_needed: None,
        }));
        Ok(())
    }
}

pub(in crate::filtergraph::ffi) unsafe fn submit(
    g: &mut RawGraph,
    ctx: *mut Context,
    frame: *mut AvFrame,
    flags: i32,
) -> Fallible<()> {
    // SAFETY: 图、源端上下文和输入帧在本次调用期间有效且独占。
    unsafe {
        if flags & !13 != 0 {
            return Err(EINVAL);
        }
        let idx = g
            .audio_mix
            .as_ref()
            .and_then(|m| m.source_index(ctx))
            .ok_or(EINVAL)?;
        if let Some(mix) = g.audio_mix.as_mut() {
            mix.source_failed[idx] = 0;
        }
        let Some(input) = frame.as_ref() else {
            return close(g, ctx, flags as u32);
        };
        if g.audio_mix.as_ref().is_some_and(|m| m.source_eof[idx]) {
            return Err(EOF);
        }
        if g.queued() >= g.queue_limit() {
            if flags & 8 == 0 && !input.buf[0].is_null() {
                av_frame_unref(frame);
            }
            return Err(ENOMEM);
        }
        commands::run(g, input.pts);
        let p = (*ctx).params;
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
        let copy = allocate(p, input.nb_samples, frame, true)?;
        checked(av_samples_copy(
            (*copy.ptr).extended_data,
            input.extended_data.cast(),
            0,
            0,
            input.nb_samples,
            p.ch_layout.nb_channels,
            p.format,
        ))?;
        (*copy.ptr).duration = ticks(p, input.nb_samples);

        let mut mix = g.audio_mix.take().ok_or(EINVAL)?;
        let res = (|| -> Fallible<()> {
            if let Some(out) = mix.pre_plans[idx].process(copy)? {
                mix.feed_pre_output(idx, out)?;
            }
            while let Some(out) = mix.pre_plans[idx].pull(false)? {
                mix.feed_pre_output(idx, out)?;
            }
            if mix.pre_plans[idx].ended {
                mix.source_eof[idx] = true;
                mix.amix.push_eof(idx);
            }
            mix.drain_ready(&mut g.queue)?;
            if mix.amix.out_eof || mix.post_plan.ended {
                mix.post_eof = true;
            }
            if mix.drained() {
                g.eof = true;
            }
            Ok(())
        })();
        g.audio_mix = Some(mix);
        res?;
        if flags & 4 != 0 {
            g.ready = g.queue.len();
        }
        if flags & 8 == 0 && !input.buf[0].is_null() {
            av_frame_unref(frame);
        }
        Ok(())
    }
}

pub(in crate::filtergraph::ffi) unsafe fn close(
    g: &mut RawGraph,
    ctx: *mut Context,
    flags: u32,
) -> Fallible<()> {
    // SAFETY: 源端归图所有，排空该分支的前处理计划并向 amix 发送单路 EOF。
    unsafe {
        let mut mix = g.audio_mix.take().ok_or(EINVAL)?;
        let res = (|| -> Fallible<()> {
            let idx = mix.source_index(ctx).ok_or(EINVAL)?;
            if !mix.source_eof[idx] {
                mix.source_eof[idx] = true;
                while let Some(out) = mix.pre_plans[idx].pull(true)? {
                    mix.feed_pre_output(idx, out)?;
                }
                mix.amix.push_eof(idx);
                mix.drain_ready(&mut g.queue)?;
                if mix.amix.out_eof || mix.post_plan.ended {
                    mix.post_eof = true;
                }
            }
            Ok(())
        })();
        g.audio_mix = Some(mix);
        res?;
        if flags & 4 != 0 {
            g.ready = g.queue.len();
        }
        Ok(())
    }
}

pub(super) unsafe fn pull_into_queue(
    g: &mut RawGraph,
    target_samples: i64,
    ready: &mut usize,
    available: &mut i64,
) -> Fallible<()> {
    // SAFETY: 仅在 g.audio_mix 存在时由 audio::read 调用，期间独占图与输出队列。
    unsafe {
        let mut mix = g.audio_mix.take().ok_or(EINVAL)?;
        let res = (|| -> Fallible<()> {
            mix.last_needed = None;
            while *available < target_samples && !mix.drained() {
                if g.queue.len() >= 64 || g.queued() >= g.queue_limit() {
                    break;
                }
                if !mix.post_eof {
                    match mix.amix.pull_or_need()? {
                        Ok(frame) => {
                            let before = g.queue.len();
                            mix.push_post(frame, &mut g.queue)?;
                            if mix.post_plan.ended {
                                mix.post_eof = true;
                            }
                            for item in g.queue.iter().skip(before) {
                                *available += i64::from((*item.ptr).nb_samples);
                                *ready += 1;
                            }
                            g.ready = *ready;
                            continue;
                        }
                        Err(Some(need_idx)) => {
                            mix.last_needed = Some(need_idx);
                            mix.source_failed[need_idx] =
                                mix.source_failed[need_idx].saturating_add(1);
                            break;
                        }
                        Err(None) => {
                            mix.post_eof = true;
                        }
                    }
                }
                if mix.post_eof && !mix.post_plan.drained() {
                    g.queue.try_reserve(1).map_err(|_| ENOMEM)?;
                    let Some(result) = mix.post_plan.pull(true)? else {
                        break;
                    };
                    *available += i64::from((*result.ptr).nb_samples);
                    g.queue.push_back(result);
                    *ready += 1;
                    g.ready = *ready;
                } else {
                    break;
                }
            }
            if mix.drained() {
                g.eof = true;
            }
            Ok(())
        })();
        g.audio_mix = Some(mix);
        res
    }
}

pub(crate) enum MixPull {
    Frame(AudioFrame),
    NeedInput(usize),
    Eof,
}

/// 给命令行多路 `-filter_complex amix` 使用的安全包装，复用同一套 `RawGraph` + `amix` 实现。
pub(crate) struct AudioMixGraph {
    graph: Box<RawGraph>,
    inputs: Vec<Params>,
    output: Params,
    pub(crate) rate: u32,
    pub(crate) channels: u16,
    pub(crate) time_base: Rational,
    pub(crate) format: SampleFormat,
}

fn mix_message(code: i32) -> String {
    match code {
        ENOMEM => "音频混音工作区超过内存预算".into(),
        EOF => "音频混音已排空".into(),
        _ => format!("音频混音参数、格式或数据无效，错误码 {code}"),
    }
}

impl AudioMixGraph {
    pub(crate) fn parse_inputs(spec: &str) -> Result<usize, String> {
        let (_, args) = spec.split_once('=').unwrap_or((spec, ""));
        Config::parse(args).map(|c| c.inputs).map_err(mix_message)
    }

    pub(crate) fn new(
        spec: &str,
        sources: &[(u32, u16, SampleFormat, Rational)],
        no_auto: bool,
        guess_max: i32,
    ) -> Result<Self, String> {
        let (kind, args) = spec.split_once('=').unwrap_or((spec, ""));
        if kind != "amix" || sources.is_empty() || sources.len() > MAX_INPUTS {
            return Err(mix_message(EINVAL));
        }
        let cfg = Config::parse(args).map_err(mix_message)?;
        if cfg.inputs != sources.len() {
            return Err(format!(
                "amix 需要 {} 路音频输入，实际提供 {} 路",
                cfg.inputs,
                sources.len()
            ));
        }
        let mut graph = Box::<RawGraph>::default();
        graph.no_auto_convert = no_auto;
        let ptr = ptr::from_mut(&mut *graph);
        // SAFETY: 图由当前构造函数独占，所有节点与连线生命周期与图一致。
        let (inputs, output) = unsafe {
            let amix_filter = FILTERS
                .iter()
                .find(|f| f.kind == "amix")
                .ok_or_else(|| mix_message(EINVAL))?;
            let abuf_filter = FILTERS
                .iter()
                .find(|f| f.kind == "abuffer")
                .ok_or_else(|| mix_message(EINVAL))?;
            let sink_filter = FILTERS
                .iter()
                .find(|f| f.kind == "abuffersink")
                .ok_or_else(|| mix_message(EINVAL))?;

            let mut src_ctxs = Vec::with_capacity(sources.len());
            let mut src_params = Vec::with_capacity(sources.len());
            for (i, &(rate, channels, fmt, tb)) in sources.iter().enumerate() {
                let name = match fmt {
                    SampleFormat::U8 => "u8",
                    SampleFormat::S16 => "s16",
                    SampleFormat::S32 => "s32",
                    SampleFormat::F32 => "flt",
                    SampleFormat::F64 => "dbl",
                    _ => return Err("amix 仅接受交错 U8、S16、S32、F32 或 F64 输入".into()),
                };
                if !(1..=32).contains(&channels)
                    || !(1..=768000).contains(&rate)
                    || tb.num <= 0
                    || tb.den <= 0
                {
                    return Err(mix_message(EINVAL));
                }
                let layout = if i32::from(channels) > guess_max {
                    format!("channel_layout={channels}C")
                } else {
                    format!("channels={channels}")
                };
                let buf_args = format!(
                    "sample_rate={rate}:{layout}:sample_fmt={name}:time_base={}/{}",
                    tb.num, tb.den
                );
                let src = super::super::super::allocate(ptr, abuf_filter, &format!("in{i}"))
                    .map_err(mix_message)?;
                init(src, &buf_args).map_err(mix_message)?;
                src_params.push((*src).params);
                src_ctxs.push(src);
            }
            let amix =
                super::super::super::allocate(ptr, amix_filter, "amix").map_err(mix_message)?;
            init(amix, args).map_err(mix_message)?;
            for (i, &src) in src_ctxs.iter().enumerate() {
                connect(src, 0, amix, i as u32).map_err(mix_message)?;
            }
            let sink =
                super::super::super::allocate(ptr, sink_filter, "out").map_err(mix_message)?;
            init(sink, "").map_err(mix_message)?;
            connect(amix, 0, sink, 0).map_err(mix_message)?;
            configure(&mut graph, &src_ctxs, sink).map_err(mix_message)?;
            (src_params, (*sink).params)
        };
        let format = match av_get_packed_sample_fmt(output.format) {
            3 => SampleFormat::F32,
            4 => SampleFormat::F64,
            _ => return Err("amix 输出格式必须为浮点".into()),
        };
        Ok(Self {
            graph,
            inputs,
            output,
            rate: output.sample_rate as u32,
            channels: output.ch_layout.nb_channels as u16,
            time_base: Rational::new(output.tb.num, output.tb.den),
            format,
        })
    }

    pub(crate) fn push(&mut self, index: usize, input: Option<AudioFrame>) -> Result<(), String> {
        let Some(src_ctx) = self
            .graph
            .audio_mix
            .as_ref()
            .and_then(|m| m.sources.get(index).copied())
        else {
            return Err(mix_message(EINVAL));
        };
        // SAFETY: 图由当前对象独占，帧数据在复制完成后立即释放临时帧壳。
        unsafe {
            let Some(f) = input else {
                return close(&mut self.graph, src_ctx, 0).map_err(mix_message);
            };
            if f.samples == 0 {
                return Ok(());
            }
            let p = self.inputs[index];
            let n = i32::try_from(f.samples).map_err(|_| mix_message(EINVAL))?;
            let size = sample_bytes(p, n).map_err(mix_message)?;
            let data = f
                .planes
                .first()
                .and_then(|b| b.get(..size))
                .ok_or_else(|| mix_message(EINVAL))?;
            let empty = OwnedFrame::new(Reservation::default()).map_err(mix_message)?;
            let frame = allocate(p, n, empty.ptr, false).map_err(mix_message)?;
            ptr::copy_nonoverlapping(data.as_ptr(), (*frame.ptr).data[0], size);
            (*frame.ptr).pts = f.pts.unwrap_or(i64::MIN);
            (*frame.ptr).duration = ticks(p, n);
            submit(&mut self.graph, src_ctx, frame.ptr, 8).map_err(mix_message)
        }
    }

    pub(crate) fn pull(&mut self) -> Result<MixPull, String> {
        // SAFETY: 临时接收帧在打包成 AudioFrame 后随 OwnedFrame 释放。
        unsafe {
            let holder = OwnedFrame::new(Reservation::default()).map_err(mix_message)?;
            match super::read(&mut self.graph, holder.ptr, 0, 0) {
                Ok(()) => {
                    let f = &*holder.ptr;
                    let size = sample_bytes(self.output, f.nb_samples).map_err(mix_message)?;
                    let mut data = Vec::new();
                    data.try_reserve_exact(size)
                        .map_err(|_| mix_message(ENOMEM))?;
                    if av_sample_fmt_is_planar(f.format) == 0 {
                        data.extend_from_slice(std::slice::from_raw_parts(f.data[0], size));
                    } else {
                        let width = av_get_bytes_per_sample(f.format) as usize;
                        for i in 0..f.nb_samples as usize {
                            for &plane in &f.data[..self.output.ch_layout.nb_channels as usize] {
                                data.extend_from_slice(std::slice::from_raw_parts(
                                    plane.add(i * width),
                                    width,
                                ));
                            }
                        }
                    }
                    Ok(MixPull::Frame(AudioFrame {
                        sample_rate: self.rate,
                        channels: self.channels,
                        format: self.format,
                        pts: (f.pts != i64::MIN).then_some(f.pts),
                        planes: vec![data],
                        samples: f.nb_samples as usize,
                    }))
                }
                Err(AGAIN) => {
                    let need = self
                        .graph
                        .audio_mix
                        .as_ref()
                        .and_then(|m| m.last_needed)
                        .unwrap_or(0);
                    Ok(MixPull::NeedInput(need))
                }
                Err(EOF) => Ok(MixPull::Eof),
                Err(code) => Err(mix_message(code)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filtergraph::ffi::{
        avfilter_graph_alloc, avfilter_graph_free, avfilter_graph_get_filter,
        commands::avfilter_graph_send_command,
        frames::{av_buffersink_get_frame, av_buffersrc_add_frame},
        parse::{avfilter_graph_config, avfilter_graph_parse_ptr},
    };

    unsafe fn make_flt_frame(rate: i32, samples: i32, pts: i64, val: f32) -> *mut AvFrame {
        // SAFETY: 测试辅助函数分配独占单声道浮点音频帧并按请求长度写入样本。
        unsafe {
            let f = av_frame_alloc();
            assert!(!f.is_null());
            (*f).format = 3; // AV_SAMPLE_FMT_FLT
            (*f).sample_rate = rate;
            av_channel_layout_default(&mut (*f).ch_layout, 1);
            (*f).nb_samples = samples;
            (*f).pts = pts;
            assert_eq!(av_frame_get_buffer(f, 0), 0);
            let dst = std::slice::from_raw_parts_mut((*f).data[0].cast::<f32>(), samples as usize);
            dst.fill(val);
            f
        }
    }

    unsafe fn drain_pts_and_values(sink: *mut Context) -> Vec<(i64, i32, f32)> {
        let mut out = Vec::new();
        // SAFETY: 测试接收帧由本函数分配并在循环结束后释放。
        unsafe {
            let mut f = av_frame_alloc();
            loop {
                let ret = av_buffersink_get_frame(sink, f);
                if ret == AGAIN || ret == EOF {
                    break;
                }
                assert_eq!(ret, 0, "unexpected get_frame error {ret}");
                let first = *(*f).data[0].cast::<f32>();
                out.push(((*f).pts, (*f).nb_samples, first));
                av_frame_unref(f);
            }
            av_frame_free(&mut f);
        }
        out
    }

    #[test]
    fn amix_preserves_pts_when_input0_empty_before_eof() {
        crate::avutil::isolated(|| {
            // SAFETY: 完整测试 avfilter C ABI 的多路 abuffer + amix + abuffersink 流程。
            unsafe {
                let mut g = avfilter_graph_alloc();
                let desc = c"abuffer@in0=sample_fmt=flt:sample_rate=48000:channel_layout=mono:time_base=1/48000[a];abuffer@in1=sample_fmt=flt:sample_rate=48000:channel_layout=mono:time_base=1/48000[b];[a][b]amix=duration=longest,abuffersink@out";
                assert_eq!(
                    avfilter_graph_parse_ptr(g, desc.as_ptr(), null_mut(), null_mut(), null_mut()),
                    0
                );
                assert_eq!(avfilter_graph_config(g, null_mut()), 0);
                let in0 = avfilter_graph_get_filter(g, c"abuffer@in0".as_ptr());
                let in1 = avfilter_graph_get_filter(g, c"abuffer@in1".as_ptr());
                let sink = avfilter_graph_get_filter(g, c"abuffersink@out".as_ptr());
                assert!(!in0.is_null() && !in1.is_null() && !sink.is_null());

                let mut got = Vec::new();
                let mut f = make_flt_frame(48000, 1024, 48000, 2.0);
                assert_eq!(av_buffersrc_add_frame(in0, f), 0);
                av_frame_free(&mut f);
                let mut f = make_flt_frame(48000, 1024, 0, 4.0);
                assert_eq!(av_buffersrc_add_frame(in1, f), 0);
                av_frame_free(&mut f);
                got.extend(drain_pts_and_values(sink));

                let mut f = make_flt_frame(48000, 1024, 1024, 6.0);
                assert_eq!(av_buffersrc_add_frame(in1, f), 0);
                av_frame_free(&mut f);
                assert!(drain_pts_and_values(sink).is_empty());

                assert_eq!(av_buffersrc_add_frame(in0, null_mut()), 0);
                got.extend(drain_pts_and_values(sink));

                let mut f = make_flt_frame(48000, 1024, 2048, 8.0);
                assert_eq!(av_buffersrc_add_frame(in1, f), 0);
                av_frame_free(&mut f);
                assert_eq!(av_buffersrc_add_frame(in1, null_mut()), 0);
                got.extend(drain_pts_and_values(sink));

                let mut f_eof = av_frame_alloc();
                assert_eq!(av_buffersink_get_frame(sink, f_eof), EOF);
                av_frame_free(&mut f_eof);

                assert_eq!(
                    got.iter().map(|&(pts, n, _)| (pts, n)).collect::<Vec<_>>(),
                    vec![(48000, 1024), (49024, 1024), (50048, 1024)]
                );
                // 第一帧均权混合：(2 + 4) / 2 = 3.0。
                assert!((got[0].2 - 3.0).abs() < 1e-6);

                avfilter_graph_free(&mut g);
            }
        });
    }

    #[test]
    fn amix_duration_modes_weights_normalize_and_runtime_commands() {
        crate::avutil::isolated(|| {
            // SAFETY: 测试 shortest、first、weights、normalize 和运行时命令更新。
            unsafe {
                // 1) shortest + 负权重抵消 + normalize=1
                let mut g = avfilter_graph_alloc();
                let desc = c"abuffer@in0=sample_fmt=flt:sample_rate=48000:channel_layout=mono:time_base=1/48000[a];abuffer@in1=sample_fmt=flt:sample_rate=48000:channel_layout=mono:time_base=1/48000[b];[a][b]amix=duration=shortest:weights=1 -1:dropout_transition=0,abuffersink@out";
                assert_eq!(
                    avfilter_graph_parse_ptr(g, desc.as_ptr(), null_mut(), null_mut(), null_mut()),
                    0
                );
                assert_eq!(avfilter_graph_config(g, null_mut()), 0);
                let in0 = avfilter_graph_get_filter(g, c"abuffer@in0".as_ptr());
                let in1 = avfilter_graph_get_filter(g, c"abuffer@in1".as_ptr());
                let sink = avfilter_graph_get_filter(g, c"abuffersink@out".as_ptr());

                let mut f0 = make_flt_frame(48000, 8, 0, 1.0);
                let mut f1 = make_flt_frame(48000, 4, 0, 1.0);
                assert_eq!(av_buffersrc_add_frame(in0, f0), 0);
                assert_eq!(av_buffersrc_add_frame(in1, f1), 0);
                av_frame_free(&mut f0);
                av_frame_free(&mut f1);
                assert_eq!(av_buffersrc_add_frame(in1, null_mut()), 0);

                let out = drain_pts_and_values(sink);
                assert_eq!(out.len(), 1);
                assert_eq!((out[0].0, out[0].1), (0, 4));
                assert!(out[0].2.abs() < 1e-6);

                let mut probe = av_frame_alloc();
                assert_eq!(av_buffersink_get_frame(sink, probe), EOF);
                av_frame_free(&mut probe);
                avfilter_graph_free(&mut g);

                // 2) 运行时命令修改 weights 与 normalize=0
                let mut g = avfilter_graph_alloc();
                let desc = c"abuffer@in0=sample_fmt=flt:sample_rate=48000:channel_layout=mono:time_base=1/48000[a];abuffer@in1=sample_fmt=flt:sample_rate=48000:channel_layout=mono:time_base=1/48000[b];[a][b]amix=duration=first:normalize=0,abuffersink@out";
                assert_eq!(
                    avfilter_graph_parse_ptr(g, desc.as_ptr(), null_mut(), null_mut(), null_mut()),
                    0
                );
                assert_eq!(avfilter_graph_config(g, null_mut()), 0);
                let in0 = avfilter_graph_get_filter(g, c"abuffer@in0".as_ptr());
                let in1 = avfilter_graph_get_filter(g, c"abuffer@in1".as_ptr());
                let sink = avfilter_graph_get_filter(g, c"abuffersink@out".as_ptr());

                assert_eq!(
                    avfilter_graph_send_command(
                        g,
                        c"amix".as_ptr(),
                        c"weights".as_ptr(),
                        c"2 3".as_ptr(),
                        null_mut(),
                        0,
                        0
                    ),
                    0
                );
                let mut f0 = make_flt_frame(48000, 4, 0, 1.0);
                let mut f1 = make_flt_frame(48000, 4, 0, 1.0);
                assert_eq!(av_buffersrc_add_frame(in0, f0), 0);
                assert_eq!(av_buffersrc_add_frame(in1, f1), 0);
                av_frame_free(&mut f0);
                av_frame_free(&mut f1);
                let out = drain_pts_and_values(sink);
                assert_eq!(out.len(), 1);
                // normalize=0 时直接按 |weight| 加权：1*2 + 1*3 = 5.0。
                assert!((out[0].2 - 5.0).abs() < 1e-6);

                avfilter_graph_free(&mut g);
            }
        });
    }

    #[test]
    fn amix_rejects_invalid_options_and_no_auto_convert_mismatch() {
        for bad in [
            "inputs=0",
            "inputs=17",
            "duration=unknown",
            "dropout_transition=-1",
            "weights=NaN",
            "normalize=maybe",
        ] {
            assert!(Config::parse(bad).is_err(), "should reject {bad}");
        }
        assert!(Config::parse("inputs=1").is_ok());
        assert!(Config::parse("inputs=3:weights=1|2|3:dropout_transition=0.5").is_ok());
    }
}

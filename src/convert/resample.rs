// SPDX-License-Identifier: LGPL-2.1-or-later
//! libswresample 的流式接口。采样率不变时保留原精度，变速时使用多相 Kaiser 窗滤波器。
//! 每次调用先预留输出，再推进滤波器状态，避免内存不足导致已处理的输入丢失。
use super::{sample::*, *};
use crate::avformat::{
    ChannelLayout,
    decoder::{AvFrame, av_frame_get_buffer},
};
mod filter;
pub(crate) use filter::{FilterResampler, ResampleOptions};
mod kernel;
mod matrix;
use kernel::Kernel;
use matrix::Matrix;

#[derive(Clone, Copy, PartialEq)]
struct Format {
    rate: i32,
    fmt: i32,
    channels: usize,
    mask: u64,
}

impl Default for Format {
    fn default() -> Self {
        Self {
            rate: 0,
            fmt: -1,
            channels: 0,
            mask: 0,
        }
    }
}

impl Format {
    fn complete(self) -> bool {
        (1..=8).contains(&self.channels)
            && (0..=11).contains(&self.fmt)
            && (1..=768000).contains(&self.rate)
    }
    fn layout(self) -> ChannelLayout {
        ChannelLayout {
            order: i32::from(self.mask != 0),
            nb_channels: self.channels as i32,
            mask: self.mask,
            opaque: null_mut(),
        }
    }
    fn set_layout(&mut self, layout: &ChannelLayout) -> Result<(), i32> {
        let format = Self::new(layout, 1, 48000).ok_or(EINVAL)?;
        self.channels = format.channels;
        self.mask = format.mask;
        Ok(())
    }

    fn new(layout: &ChannelLayout, fmt: i32, rate: i32) -> Option<Self> {
        if !(1..=8).contains(&layout.nb_channels)
            || !(0..=11).contains(&fmt)
            || !(1..=768_000).contains(&rate)
        {
            return None;
        }
        let mask = match layout.order {
            0 => match layout.nb_channels {
                1 => 4,
                2 => 3,
                3 => 7,
                4 => 0x107,
                5 => 0x37,
                6 => 0x3f,
                7 => 0x70f,
                8 => 0x63f,
                _ => return None,
            },
            1 if layout.mask.count_ones() == layout.nb_channels as u32 => layout.mask,
            _ => return None,
        };
        Some(Self {
            rate,
            fmt,
            channels: layout.nb_channels as usize,
            mask,
        })
    }
    fn frame(f: &AvFrame) -> Option<Self> {
        Self::new(&f.ch_layout, f.format, f.sample_rate)
    }
    fn planar(self) -> bool {
        av_sample_fmt_is_planar(self.fmt) != 0
    }
    fn width(self) -> usize {
        av_get_bytes_per_sample(self.fmt) as usize
    }
    fn step(self) -> usize {
        self.channels * self.width()
    }
    fn packed(self) -> i32 {
        av_get_packed_sample_fmt(self.fmt)
    }
    unsafe fn valid(self, buf: *const *const u8, n: i32) -> bool {
        if n == 0 {
            return true;
        }
        if n < 0 || buf.is_null() || n as usize > i32::MAX as usize / self.step() {
            return false;
        }
        let count = if self.planar() { self.channels } else { 1 };
        // SAFETY: 非空时调用方至少提供 count 个平面指针。
        (0..count).all(|i| unsafe { !(*buf.add(i)).is_null() })
    }
    unsafe fn sample(self, buf: *const *const u8, index: usize, ch: usize) -> *const u8 {
        // SAFETY: valid 已检查平面和跨度，调用方只传入有效样本和声道索引。
        unsafe {
            if self.planar() {
                (*buf.add(ch)).add(index * self.width())
            } else {
                (*buf).add((index * self.channels + ch) * self.width())
            }
        }
    }
    unsafe fn read(self, buf: *const *const u8, index: usize, ch: usize) -> f64 {
        // SAFETY: sample 返回当前样本地址，允许未对齐的本机字节序数据。
        unsafe {
            let p = self.sample(buf, index, ch);
            match self.packed() {
                0 => (f64::from(*p) - 128.) / 128.,
                1 => f64::from(p.cast::<i16>().read_unaligned()) / 32768.,
                2 => f64::from(p.cast::<i32>().read_unaligned()) / 2147483648.,
                3 => f64::from(p.cast::<f32>().read_unaligned()),
                4 => p.cast::<f64>().read_unaligned(),
                _ => p.cast::<i64>().read_unaligned() as f64 / 9223372036854775808.,
            }
        }
    }
    unsafe fn write(self, p: *mut u8, s: f64) {
        // SAFETY: 调用方在连续输出队列中为单个样本预留了 width 字节。整数转换饱和截断。
        unsafe {
            match self.packed() {
                0 => p.write((s * 128. + 128.).round_ties_even() as u8),
                1 => p
                    .cast::<i16>()
                    .write_unaligned((s * 32768.).round_ties_even() as i16),
                2 => p
                    .cast::<i32>()
                    .write_unaligned((s * 2147483648.).round_ties_even() as i32),
                3 => p.cast::<f32>().write_unaligned(s as f32),
                4 => p.cast::<f64>().write_unaligned(s),
                _ => p
                    .cast::<i64>()
                    .write_unaligned((s * 9223372036854775808.).round_ties_even() as i64),
            }
        }
    }
}

// 保持单个连续队列，短输出只推进读位置，避免每次取少量样本都搬移整个余量。
#[derive(Default)]
struct Queue {
    ptr: *mut u8,
    capacity: usize,
    start: usize,
    len: usize,
}
impl Drop for Queue {
    fn drop(&mut self) {
        // SAFETY: 队列独占经 av_realloc 分配的数据块。
        unsafe {
            av_free(self.ptr.cast());
        }
    }
}
impl Queue {
    fn reserve(&mut self, additional: usize) -> bool {
        let Some(end) = self.len.checked_add(additional) else {
            return false;
        };
        if end > (crate::limits::memory_bytes() / 8).min(32 << 20) {
            return false;
        }
        if self.capacity < end {
            // SAFETY: 仅在成功时替换原指针，失败后原内容仍有效。
            let p = unsafe { crate::avutil::av_realloc(self.ptr.cast(), end) };
            if p.is_null() {
                return false;
            }
            self.ptr = p.cast();
            self.capacity = end;
        }
        if self.capacity - self.start < end {
            // SAFETY: 队列未读区间在同一分配内，允许覆盖。
            unsafe {
                ptr::copy(self.ptr.add(self.start), self.ptr, self.len);
            }
            self.start = 0;
        }
        true
    }
    fn consume(&mut self, bytes: usize) {
        self.len -= bytes;
        self.start = if self.len == 0 { 0 } else { self.start + bytes };
    }
}

#[repr(transparent)]
struct Header(*const Class);
impl Default for Header {
    fn default() -> Self {
        Self(swr_get_class())
    }
}
#[repr(C)]
#[derive(Default)]
struct Swr {
    header: Header,
    input: Format,
    output: Format,
    filter: Option<Kernel>,
    custom: Option<Matrix>,
    mix: Option<Matrix>,
    mapping: Option<[i32; 8]>,
    drop_frames: usize,
    outpts: i64,
    ready: bool,
    flushed: bool,
    queue: Queue,
    // 单位是 1/(in_rate*out_rate) 秒。保留小数余量，连续小块输入也不会累积舍入误差。
    delay: i128,
}

impl Swr {
    fn reset(&mut self) {
        *self = Self {
            input: self.input,
            output: self.output,
            custom: self.custom,
            mapping: self.mapping,
            ..Self::default()
        };
    }
    fn init(&mut self) -> i32 {
        self.init_with(Kernel::new)
    }
    fn init_with(&mut self, make: impl FnOnce(Format, Format) -> Result<Kernel, i32>) -> i32 {
        self.reset();
        let (a, b) = (self.input, self.output);
        if !a.complete() || !b.complete() || a.rate.max(b.rate) > 64 * a.rate.min(b.rate) {
            return EINVAL;
        }
        if self
            .mapping
            .is_some_and(|m| m.iter().any(|&v| v >= a.channels as i32))
        {
            return EINVAL;
        }
        if let Some(m) = self.custom {
            self.mix = Some(m)
        } else if a.mask != b.mask {
            self.mix = match matrix::default_mix(a, b) {
                Ok(m) => Some(m),
                Err(code) => return code,
            };
        }
        if a.rate != b.rate {
            self.filter = match make(a, b) {
                Ok(k) => Some(k),
                Err(code) => return code,
            };
        }
        self.ready = true;
        0
    }
    fn estimate(&self, n: i32) -> i32 {
        if !self.ready || n < 0 {
            return EINVAL;
        }
        let pending = (self.queue.len / self.output.step()) as i128;
        let samples = match self.filter.as_ref() {
            Some(f) if !self.flushed => {
                f.estimate(n)
                    + 2
                    + ((i128::from(self.output.rate) * 2 + i128::from(self.input.rate) - 1)
                        / i128::from(self.input.rate))
            }
            _ => i128::from(n),
        };
        i32::try_from(pending + samples).unwrap_or(EINVAL)
    }
    unsafe fn mixed(&self, src: *const *const u8, i: usize, ch: usize) -> f64 {
        let read = |j: usize| {
            let index = self.mapping.as_ref().map_or(j as i32, |map| map[j]);
            if index < 0 {
                return 0.;
            }
            // SAFETY: 初始化时已验证声道映射表和输入声道数量。
            unsafe { self.input.read(src, i, index as usize) }
        };
        match self.mix.as_ref() {
            Some(m) => m[ch][..self.input.channels]
                .iter()
                .enumerate()
                .filter(|(_, w)| **w != 0.)
                .map(|(j, w)| read(j) * w)
                .sum(),
            None => read(ch),
        }
    }
    unsafe fn convert(
        &mut self,
        out: *const *mut u8,
        space: i32,
        src: *const *const u8,
        n: i32,
    ) -> i32 {
        let (a, b) = (self.input, self.output);
        if !self.ready || self.flushed && self.filter.is_some() && n > 0 {
            return EINVAL;
        }
        // SAFETY: 调用方按格式提供平面表，这里只检查指针和样本数。
        if !unsafe { a.valid(src, n) && b.valid(out.cast(), space) } {
            return EINVAL;
        }
        let flush = src.is_null() && !self.flushed;
        if n != 0 || flush {
            let frames = self.estimate(n);
            if frames < 0 {
                return EINVAL;
            }
            let Some(required) = (frames as usize).checked_mul(b.step()) else {
                return ENOMEM;
            };
            let count = n as usize * b.channels;
            if count > (crate::limits::memory_bytes() / 64).min(1 << 21)
                || !self.queue.reserve(required.saturating_sub(self.queue.len))
            {
                return ENOMEM;
            }
            // SAFETY: 已为本次全部输出预留空间。队列为空时仅构造地址，不解引用空指针。
            let tail = self
                .queue
                .ptr
                .wrapping_add(self.queue.start + self.queue.len);
            if self.filter.is_some() {
                let Ok(mut input) = kernel::Samples::new(count) else {
                    return ENOMEM;
                };
                for i in 0..n as usize {
                    for ch in 0..b.channels {
                        // SAFETY: 仅取有效样本和输出声道。
                        input[i * b.channels + ch] = unsafe { self.mixed(src, i, ch) };
                    }
                }
                let Some(filter) = self.filter.as_mut() else {
                    return EINVAL;
                };
                let max = required.saturating_sub(self.queue.len) / b.width();
                let result = filter.run(&input, flush, max, |j, value| {
                    // SAFETY: 滤波器每次先检查输出下标不超过预留元素总数。
                    unsafe { b.write(tail.add(j * b.width()), value) }
                });
                match result {
                    Ok(len) => self.queue.len += len * b.width(),
                    Err(code) => return code,
                }
            } else {
                for i in 0..n as usize {
                    for ch in 0..b.channels {
                        // SAFETY: 等采样率路径每输入一帧恰写一帧，队列与外部平面不重叠。
                        unsafe {
                            let dest = tail.add((i * b.channels + ch) * b.width());
                            if a.packed() == b.packed()
                                && self.mix.is_none()
                                && self.mapping.is_none()
                            {
                                ptr::copy_nonoverlapping(a.sample(src, i, ch), dest, b.width());
                            } else {
                                b.write(dest, self.mixed(src, i, ch));
                            }
                        }
                    }
                }
                self.queue.len += count * b.width();
            }
            self.delay = (self.queue.len / b.step()) as i128 * i128::from(a.rate)
                + self.filter.as_ref().map_or(0, Kernel::delay);
            if flush && self.filter.is_some() {
                self.flushed = true;
                self.delay = (self.queue.len / b.step()) as i128 * i128::from(a.rate);
            }
        }
        self.discard();
        let take = (self.queue.len / b.step()).min(space as usize);
        if take == 0 {
            return 0;
        }
        // SAFETY: take 受未读长度和输出容量双重限制，输出由调用方保证可写。
        unsafe {
            let q = self.queue.ptr.add(self.queue.start);
            if b.planar() {
                for i in 0..take {
                    for ch in 0..b.channels {
                        ptr::copy_nonoverlapping(
                            q.add((i * b.channels + ch) * b.width()),
                            (*out.add(ch)).add(i * b.width()),
                            b.width(),
                        );
                    }
                }
            } else {
                ptr::copy_nonoverlapping(q, *out, take * b.step());
            }
        }
        self.queue.consume(take * b.step());
        self.delay -= take as i128 * i128::from(a.rate);
        self.outpts = self.outpts.saturating_add(take as i64 * i64::from(a.rate));
        take as i32
    }

    fn discard(&mut self) {
        let n = self.drop_frames.min(self.queue.len / self.output.step());
        self.queue.consume(n * self.output.step());
        self.drop_frames -= n;
        self.delay -= n as i128 * i128::from(self.input.rate);
    }
}

#[unsafe(no_mangle)]
extern "C" fn swr_alloc() -> *mut Swr {
    let p = av_malloc(size_of::<Swr>()).cast::<Swr>();
    if !p.is_null() {
        // SAFETY: 成功分配并正确对齐，先初始化 Rust 类型再交给调用者。
        unsafe {
            p.write(Swr::default());
            let mut set = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
            if set.try_reserve(1).is_err() {
                ptr::drop_in_place(p);
                av_free(p.cast());
                return null_mut();
            }
            set.insert(p.addr());
        }
    }
    p
}
#[unsafe(no_mangle)]
unsafe extern "C" fn swr_free(slot: *mut *mut Swr) {
    if slot.is_null() {
        return;
    }
    // SAFETY: slot 独占 swr_alloc 产生的上下文，先清空再析构队列及滤波器。
    unsafe {
        let p = slot.replace(null_mut());
        if !p.is_null() {
            ACTIVE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&p.addr());
            ptr::drop_in_place(p);
            av_free(p.cast());
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn swr_alloc_set_opts2(
    slot: *mut *mut Swr,
    out: *const ChannelLayout,
    of: i32,
    or: i32,
    input: *const ChannelLayout,
    inf: i32,
    ir: i32,
    _log: i32,
    _ctx: *mut c_void,
) -> i32 {
    if slot.is_null() {
        return EINVAL;
    }
    // SAFETY: slot 初始为空或本库分配的上下文，声道布局在调用期间只读。
    unsafe {
        let config = out
            .as_ref()
            .and_then(|v| Format::new(v, of, or))
            .zip(input.as_ref().and_then(|v| Format::new(v, inf, ir)));
        let Some((output, input)) = config else {
            swr_free(slot);
            return EINVAL;
        };
        if (*slot).is_null() {
            slot.write(swr_alloc());
        }
        let Some(s) = (*slot).as_mut() else {
            return ENOMEM;
        };
        *s = Swr {
            input,
            output,
            ..Swr::default()
        };
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn swr_init(p: *mut Swr) -> i32 {
    // SAFETY: 调用方独占有效上下文。
    unsafe { p.as_mut() }.map_or(EINVAL, Swr::init)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn swr_close(p: *mut Swr) {
    // SAFETY: 关闭时上下文不被并发访问。
    if let Some(s) = unsafe { p.as_mut() } {
        s.reset();
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn swr_is_initialized(p: *const Swr) -> i32 {
    // SAFETY: 仅读取上下文初始化标记。
    i32::from(unsafe { p.as_ref() }.is_some_and(|s| s.ready))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn swr_get_delay(p: *const Swr, base: i64) -> i64 {
    // SAFETY: 查询期间上下文有效。
    let Some(s) = (unsafe { p.as_ref() }) else {
        return 0;
    };
    if !s.ready || base <= 0 {
        return 0;
    }
    let den = i128::from(s.input.rate) * i128::from(s.output.rate);
    i64::try_from((s.delay.max(0) * i128::from(base) + den / 2) / den).unwrap_or(i64::MAX)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn swr_get_out_samples(p: *const Swr, n: i32) -> i32 {
    // SAFETY: 查询期间上下文有效。
    unsafe { p.as_ref() }.map_or(EINVAL, |s| s.estimate(n))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn swr_convert(
    p: *mut Swr,
    out: *const *mut u8,
    cap: i32,
    src: *const *const u8,
    n: i32,
) -> i32 {
    // SAFETY: 调用方独占上下文，提供对应格式、长度的读写平面。
    unsafe { p.as_mut().map_or(EINVAL, |s| s.convert(out, cap, src, n)) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn swr_config_frame(
    p: *mut Swr,
    out: *const AvFrame,
    src: *const AvFrame,
) -> i32 {
    // SAFETY: 帧头可读，上下文可独占访问，不保留外部引用。
    let (Some(s), out, src) = (unsafe { (p.as_mut(), out.as_ref(), src.as_ref()) }) else {
        return EINVAL;
    };
    s.reset();
    if let Some(f) = src {
        let Some(fmt) = Format::frame(f) else {
            return EINVAL;
        };
        s.input = fmt;
    }
    if let Some(f) = out {
        let Some(fmt) = Format::frame(f) else {
            return EINVAL;
        };
        s.output = fmt;
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn swr_convert_frame(p: *mut Swr, out: *mut AvFrame, src: *const AvFrame) -> i32 {
    if p.is_null() || (!out.is_null() && ptr::eq(out, src)) {
        return EINVAL;
    }
    // SAFETY: 上下文独占，输入与输出是不同的有效帧。调用方允许空帧指针表示缓存或刷新。
    unsafe {
        if !(*p).ready {
            let code = swr_config_frame(p, out, src);
            if code < 0 {
                return code;
            }
            let code = swr_init(p);
            if code < 0 {
                return code;
            }
        }
        let s = &mut *p;
        let (mut data, mut n) = (null(), 0);
        let mut change = 0;
        if let Some(f) = src.as_ref() {
            if Format::frame(f) != Some(s.input) {
                change |= -0x636e6701;
            }
            n = f.nb_samples;
            data = f.extended_data.cast();
        }
        if let Some(f) = out.as_ref()
            && Format::frame(f) != Some(s.output)
        {
            change |= -0x636e6702;
        }
        if change != 0 {
            return change;
        }
        if out.is_null() {
            return s.convert(null(), 0, data, n).min(0);
        }
        if (*out).linesize[0] == 0 {
            let needed = s.estimate(n);
            if needed < 0 {
                return EINVAL;
            }
            (*out).nb_samples = needed.max(1);
            let code = av_frame_get_buffer(out, 0);
            if code < 0 {
                return code;
            }
        }
        let frame = &mut *out;
        let bytes = if s.output.planar() {
            s.output.width()
        } else {
            s.output.step()
        };
        let available = frame.linesize[0] / bytes as i32;
        if frame.nb_samples > available {
            return EINVAL;
        }
        let cap = if frame.nb_samples == 0 {
            available
        } else {
            frame.nb_samples
        };
        let ret = s.convert(frame.extended_data, cap, data, n);
        frame.nb_samples = ret.max(0);
        ret.min(0)
    }
}

const NOT_FOUND: i32 = -i32::from_le_bytes(*b"\xf8OPT");
use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
};
// av_opt_* 入口同时接收音频和滤镜等不透明对象，先核对已登记地址，再访问结构。
static ACTIVE: LazyLock<Mutex<HashSet<usize>>> = LazyLock::new(Default::default);
enum Field {
    Rate,
    Sample,
    Layout,
}
unsafe fn parameter<T>(
    obj: *mut c_void,
    name: *const c_char,
    write: bool,
    f: impl FnOnce(&mut Format, Field) -> Result<T, i32>,
) -> Result<T, i32> {
    let active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    if !active.contains(&obj.addr()) {
        return Err(NOT_FOUND);
    }
    if name.is_null() {
        return Err(EINVAL);
    }
    // SAFETY: 入参已经过对象登记表验证，调用者保证同个上下文串行访问，名称零终止。
    let (s, key) = unsafe { (&mut *obj.cast::<Swr>(), CStr::from_ptr(name).to_bytes()) };
    if s.ready && write {
        return Err(EINVAL);
    }
    let (fmt, field) = match key {
        b"isr" | b"in_sample_rate" => (&mut s.input, Field::Rate),
        b"osr" | b"out_sample_rate" => (&mut s.output, Field::Rate),
        b"isf" | b"in_sample_fmt" => (&mut s.input, Field::Sample),
        b"osf" | b"out_sample_fmt" => (&mut s.output, Field::Sample),
        b"ichl" | b"in_chlayout" => (&mut s.input, Field::Layout),
        b"ochl" | b"out_chlayout" => (&mut s.output, Field::Layout),
        _ => return Err(NOT_FOUND),
    };
    f(fmt, field)
}

fn parse_sample(text: &str) -> Result<i32, i32> {
    if let Ok(n) = text.parse::<i32>() {
        return (0..=11).contains(&n).then_some(n).ok_or(EINVAL);
    }
    (0..=11)
        .find(|&i| {
            // SAFETY: 以上范围内的所有格式都具有静态、非空、零终止的名称。
            unsafe { CStr::from_ptr(av_get_sample_fmt_name(i)) }.to_bytes() == text.as_bytes()
        })
        .ok_or(EINVAL)
}

pub(super) unsafe fn set_option(
    obj: *mut c_void,
    name: *const c_char,
    value: &str,
) -> Result<(), i32> {
    // SAFETY: parameter 先验证对象和名称。布局解析在栈上完成，成功或失败均归还可能分配的自定义表。
    unsafe {
        parameter(obj, name, true, |fmt, field| {
            match field {
                Field::Rate => {
                    fmt.rate = value
                        .parse()
                        .ok()
                        .filter(|v| (1..=768000).contains(v))
                        .ok_or(EINVAL)?
                }
                Field::Sample => fmt.fmt = parse_sample(value)?,
                Field::Layout => {
                    let text = std::ffi::CString::new(value).map_err(|_| EINVAL)?;
                    let mut layout = fmt.layout();
                    let code = layout::av_channel_layout_from_string(&mut layout, text.as_ptr());
                    if code < 0 {
                        return Err(code);
                    }
                    let result = fmt.set_layout(&layout);
                    layout::av_channel_layout_uninit(&mut layout);
                    result?;
                }
            }
            Ok(())
        })
    }
}

pub(super) unsafe fn get_option(obj: *const c_void, name: *const c_char) -> Result<String, i32> {
    // SAFETY: 已注册对象在选项访问期内有效，临时字符数组容量显式传入。
    unsafe {
        parameter(obj.cast_mut(), name, false, |fmt, field| match field {
            Field::Rate => Ok(fmt.rate.to_string()),
            Field::Sample => {
                let p = av_get_sample_fmt_name(fmt.fmt);
                if p.is_null() {
                    return Ok("none".to_owned());
                }
                Ok(CStr::from_ptr(p).to_string_lossy().into_owned())
            }
            Field::Layout => {
                let mut buf = [0; 512];
                let len =
                    layout::av_channel_layout_describe(&fmt.layout(), buf.as_mut_ptr(), buf.len());
                if len < 0 || len as usize > buf.len() {
                    return Err(EINVAL);
                }
                Ok(CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
            }
        })
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_chlayout(
    obj: *mut c_void,
    name: *const c_char,
    value: *const ChannelLayout,
    flags: i32,
) -> i32 {
    // SAFETY: value 指向调用方在本次设置期间持有的声道布局，非重采样对象回退通用 AVOption。
    unsafe {
        match parameter(obj, name, true, |fmt, field| {
            if !matches!(field, Field::Layout) {
                return Err(EINVAL);
            }
            fmt.set_layout(value.as_ref().ok_or(EINVAL)?)
        }) {
            Err(NOT_FOUND) => crate::filtergraph::generic_set_chlayout(obj, name, value, flags),
            result => result,
        }
    }
    .err()
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_get_chlayout(
    obj: *mut c_void,
    name: *const c_char,
    flags: i32,
    out: *mut ChannelLayout,
) -> i32 {
    if out.is_null() {
        return EINVAL;
    }
    // SAFETY: 输出为可写布局结构，非重采样对象回退通用 AVOption。
    unsafe {
        match parameter(obj, name, false, |fmt, field| {
            if !matches!(field, Field::Layout) {
                return Err(EINVAL);
            }
            out.write(fmt.layout());
            Ok(())
        }) {
            Err(NOT_FOUND) => crate::filtergraph::generic_get_chlayout(obj, name, flags, out),
            result => result,
        }
    }
    .err()
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_set_sample_fmt(
    obj: *mut c_void,
    name: *const c_char,
    value: i32,
    flags: i32,
) -> i32 {
    // SAFETY: 仅向注册过且处于关闭状态的上下文写入有效采样格式，其余对象回退通用 AVOption。
    unsafe {
        match parameter(obj, name, true, |fmt, field| {
            if !matches!(field, Field::Sample) || !(0..=11).contains(&value) {
                return Err(EINVAL);
            }
            fmt.fmt = value;
            Ok(())
        }) {
            Err(NOT_FOUND) => crate::filtergraph::generic_set_format(obj, name, value, flags, 14),
            result => result,
        }
    }
    .err()
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_opt_get_sample_fmt(
    obj: *mut c_void,
    name: *const c_char,
    flags: i32,
    out: *mut i32,
) -> i32 {
    if out.is_null() {
        return EINVAL;
    }
    // SAFETY: 输出参数有一个枚举值的可写空间，非重采样对象回退通用 AVOption。
    unsafe {
        match parameter(obj, name, false, |fmt, field| {
            if !matches!(field, Field::Sample) {
                return Err(EINVAL);
            }
            out.write(fmt.fmt);
            Ok(())
        }) {
            Err(NOT_FOUND) => {
                crate::filtergraph::generic_get_sample_fmt(obj, name, flags).map(|v| out.write(v))
            }
            result => result,
        }
    }
    .err()
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn swr_next_pts(p: *mut Swr, pts: i64) -> i64 {
    // SAFETY: 时间基采用输入输出采样率乘积，与内部延迟的计数单位相同。
    let Some(s) = (unsafe { p.as_mut() }) else {
        return i64::MIN;
    };
    if pts != i64::MIN {
        s.outpts = pts.saturating_sub(i64::try_from(s.delay).unwrap_or(i64::MAX))
    }
    s.outpts
}
#[unsafe(no_mangle)]
unsafe extern "C" fn swr_drop_output(p: *mut Swr, n: i32) -> i32 {
    // SAFETY: 上下文由调用者独占，先丢队列中的余量，未完成部分由后续输入补足。
    let Some(s) = (unsafe { p.as_mut() }) else {
        return EINVAL;
    };
    if !s.ready || n < 0 {
        return EINVAL;
    }
    let Some(next) = s.drop_frames.checked_add(n as usize) else {
        return EINVAL;
    };
    s.drop_frames = next;
    s.discard();
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn swr_inject_silence(p: *mut Swr, n: i32) -> i32 {
    // SAFETY: 当前上下文独占访问。
    let Some(s) = (unsafe { p.as_mut() }) else {
        return EINVAL;
    };
    if !s.ready || n < 0 {
        return EINVAL;
    }
    if n == 0 {
        return 0;
    }
    let f = s.input;
    let size = n as usize * f.step();
    if size > (crate::limits::memory_bytes() / 64).min(4 << 20) {
        return ENOMEM;
    }
    let mut zeros = vec![];
    if zeros.try_reserve_exact(size).is_err() {
        return ENOMEM;
    }
    zeros.resize(size, if f.packed() == 0 { 128u8 } else { 0 });
    let mut planes = [null(); 8];
    for (i, out) in planes[..f.channels].iter_mut().enumerate() {
        *out = zeros.as_ptr().wrapping_add(i * f.width() * n as usize);
    }
    // SAFETY: zeros 保持到转换结束，输入为完整的交错数据或各声道的连续平面。
    unsafe { s.convert(null(), 0, planes.as_ptr(), n) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn swr_set_compensation(p: *mut Swr, delta: i32, distance: i32) -> i32 {
    // SAFETY: 上下文独占访问。补偿期间保持正步长，拒绝异常放大倍数。
    let Some(s) = (unsafe { p.as_mut() }) else {
        return EINVAL;
    };
    if distance < 0
        || distance == 0 && delta != 0
        || distance > 0 && i64::from(delta) * 64 > i64::from(distance) * 63
    {
        return EINVAL;
    }
    if !s.ready {
        let ret = s.init();
        if ret < 0 {
            return ret;
        }
    }
    if s.filter.is_none() {
        let k = match Kernel::new(s.input, s.output) {
            Ok(k) => k,
            Err(e) => return e,
        };
        s.filter = Some(k);
    }
    if let Some(k) = s.filter.as_mut() {
        k.compensate(delta, distance)
    }
    0
}

/// 命令行与 swr_convert 共用相位、窗函数及尾部反射规则。每次只暂存一个音频块。
pub(crate) struct AudioResampler {
    kernel: Kernel,
    channels: usize,
    limit: usize,
}
impl AudioResampler {
    pub(crate) fn new(src: u32, dst: u32, channels: u16, limit: usize) -> Result<Self, String> {
        let channels = usize::from(channels);
        let fmt = |rate: u32| Format {
            rate: rate as i32,
            fmt: 3,
            channels,
            mask: 0,
        };
        if !fmt(src).complete() || !fmt(dst).complete() {
            return Err("重采样仅支持 1 到 8 声道的有效音频".into());
        }
        let kernel = Kernel::new(fmt(src), fmt(dst)).map_err(|_| "重采样滤波器超出内存预算")?;
        Ok(Self {
            kernel,
            channels,
            limit,
        })
    }

    pub(crate) fn process(&mut self, input: &[f32], flush: bool) -> Result<Vec<f32>, String> {
        let err = "重采样缓冲区超出内存预算";
        let n = i32::try_from(input.len() / self.channels).map_err(|_| err)?;
        let count = usize::try_from(self.kernel.estimate(n)).map_err(|_| err)?;
        let len = count.checked_mul(self.channels).ok_or(err)?;
        if input.len() > self.limit / 8 || len > self.limit / 4 {
            return Err(err.into());
        }
        let mut samples = Vec::new();
        samples.try_reserve_exact(input.len()).map_err(|_| err)?;
        samples.extend(input.iter().copied().map(f64::from));
        let mut out = Vec::new();
        out.try_reserve_exact(len).map_err(|_| err)?;
        self.kernel
            .run(&samples, flush, len, |_, value| out.push(value as f32))
            .map_err(|_| err)?;
        Ok(out)
    }
}

// CLI 音频轨仅提供声道数时使用默认布局，并沿用转换库的混音增益。
pub(crate) fn audio_matrix(input: u16, output: u16, integer: bool) -> Option<[[f64; 8]; 8]> {
    let make = |n: u16| {
        Format::new(
            &ChannelLayout {
                order: 0,
                nb_channels: n.into(),
                mask: 0,
                opaque: null_mut(),
            },
            if integer { 1 } else { 3 },
            48000,
        )
    };
    matrix::default_mix(make(input)?, make(output)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_options_cannot_start_or_poison_next_conversion() {
        crate::avutil::isolated(|| {
            let mut s = swr_alloc();
            assert!(!s.is_null());
            // SAFETY: 测试始终独占上下文；输入和输出均提供四个立体声样本的空间。
            unsafe {
                let obj = s.cast();
                for (name, value) in [
                    (c"isr", "48000"),
                    (c"osr", "48000"),
                    (c"isf", "s64"),
                    (c"osf", "s64p"),
                ] {
                    assert_eq!(set_option(obj, name.as_ptr(), value), Ok(()));
                }
                assert_eq!(swr_init(s), EINVAL);
                assert_eq!(set_option(obj, c"ichl".as_ptr(), "stereo"), Ok(()));
                assert_eq!(set_option(obj, c"ochl".as_ptr(), "stereo"), Ok(()));
                assert_eq!(swr_init(s), 0);
                assert_eq!(set_option(obj, c"isr".as_ptr(), "8000"), Err(EINVAL));
                let data = [i64::MIN, 1, i64::MAX, -1, 3, 5, 7, 9];
                let input = [data.as_ptr().cast()];
                let mut left = [0i64; 4];
                let mut right = [0i64; 4];
                let out = [left.as_mut_ptr().cast(), right.as_mut_ptr().cast()];
                assert_eq!(swr_convert(s, null(), 0, input.as_ptr(), 4), 0);
                assert_eq!(swr_get_delay(s, 48000), 4);
                assert_eq!(swr_convert(s, out.as_ptr(), 4, null(), 0), 4);
                assert_eq!(left, [i64::MIN, i64::MAX, 3, 7]);
                assert_eq!(right, [1, -1, 5, 9]);
                assert_eq!(swr_convert(s, out.as_ptr(), 4, null(), 0), 0);
                swr_free(&mut s);
                assert!(s.is_null());
            }
        });
    }
}

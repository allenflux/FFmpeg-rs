//! 图中的转换器直接持有 Rust 重采样器，避免通过 C 选项注册表反查内部对象。
use super::*;

#[derive(Clone, Copy)]
pub(crate) struct ResampleOptions {
    pub(crate) filter_size: u32,
    pub(crate) phase_shift: u32,
    pub(crate) async_limit: f64,
    pub(crate) min_hard_comp: f64,
    pub(crate) first_pts: Option<i64>,
}

impl Default for ResampleOptions {
    fn default() -> Self {
        Self {
            filter_size: 32,
            phase_shift: 10,
            async_limit: 0.,
            min_hard_comp: 0.1,
            first_pts: None,
        }
    }
}

pub(crate) struct FilterResampler {
    inner: Box<Swr>,
    output: Format,
    finish: Option<Finish>,
    temporary: Queue,
    options: ResampleOptions,
    first: Option<i64>,
    deferred: Option<(Option<i32>, bool, bool)>,
}

enum Finish {
    StereoToMono,
    FloatToS16,
    IntegerToS16,
}

impl FilterResampler {
    pub(crate) fn new(
        src: (&ChannelLayout, i32, i32),
        dst: (&ChannelLayout, i32, i32),
        internal: Option<i32>,
        exact: bool,
        linear: bool,
        settings: ResampleOptions,
    ) -> Result<Self, i32> {
        let a = Format::new(src.0, src.1, src.2).ok_or(EINVAL)?;
        let b = Format::new(dst.0, dst.1, dst.2).ok_or(EINVAL)?;
        let mut work = b;
        let float = internal.map_or(a.width() <= 4, |v| v == 8);
        let changed = a.rate != b.rate;
        let finish = if float && a.mask == 3 && b.mask == 4 && b.packed() == 3 {
            // 原版对立体声先分声道重采样、再混为单声道，交换次序会改变舍入。
            work = Format {
                fmt: 3,
                rate: b.rate,
                ..a
            };
            Some(Finish::StereoToMono)
        } else if b.packed() == 1 && (internal == Some(7) || !changed && a.packed() == 2) {
            work.fmt = 2;
            Some(Finish::IntegerToS16)
        } else if cfg!(target_arch = "aarch64")
            && crate::number::av_get_cpu_flags() & (1 << 5) != 0
            && float
            && b.packed() == 1
            && (changed || a.packed() == 3)
        {
            work.fmt = 3;
            Some(Finish::FloatToS16)
        } else {
            None
        };
        let mut inner = Box::new(Swr {
            input: a,
            output: work,
            ..Swr::default()
        });
        if !(0.0..=f64::from(a.rate)).contains(&settings.async_limit)
            || !settings.min_hard_comp.is_finite()
            || settings.min_hard_comp < 0.0
            || settings.phase_shift > 24
            || settings.filter_size > 4096
        {
            return Err(EINVAL);
        }
        // 只分配最终选定的一份系数表。同采样率时推迟到首次软补偿。
        let status =
            inner.init_with(|a, b| Kernel::configured(a, b, internal, exact, linear, settings));
        if status < 0 {
            return Err(status);
        }
        let first = if let Some(pts) = settings.first_pts {
            inner.outpts = pts.checked_mul(i64::from(b.rate)).ok_or(EINVAL)?;
            Some(inner.outpts)
        } else {
            None
        };
        Ok(Self {
            inner,
            output: b,
            finish,
            temporary: Queue::default(),
            options: settings,
            deferred: (!changed && settings.async_limit > 1.).then_some((internal, exact, linear)),
            first,
        })
    }

    pub(crate) fn capacity(&self, samples: i32) -> Result<i32, i32> {
        let s = &self.inner;
        if samples <= 0 {
            let n = s.estimate(samples);
            return if n < 0 { Err(n) } else { Ok(n) };
        }
        // aresample 每次按输入长度换算，另加 32 个样本和有限的历史延迟。
        // 首帧补静音超出这段空间时，剩余部分按单独帧取出，不吞并下一帧。
        let ratio = f64::from(s.output.rate) / f64::from(s.input.rate);
        let n = (f64::from(samples) * ratio) as i128 + 32;
        let rate = i128::from(s.input.rate);
        let delay = (s.delay + rate / 2) / rate;
        i32::try_from(n + delay.clamp(0, n.max(4096))).map_err(|_| ENOMEM)
    }

    pub(crate) fn pending(&self) -> bool {
        self.inner.queue.len > 0
    }

    // 音频滤镜的时间戳以两个采样率的乘积为单位。首包和大跳变用静音或丢样修正，
    // 其余偏差在一秒内平滑消化，不能让错误时间戳触发无限补零。
    fn start(&mut self, pts: i64) -> Result<i64, i32> {
        let s = &mut *self.inner;
        if pts == i64::MIN {
            return Ok(s.outpts);
        }
        let target = i128::from(pts) - s.delay;
        if self.options.async_limit == 0. && self.options.first_pts.is_none() {
            return i64::try_from(target).map_err(|_| EINVAL);
        }
        let first = *self.first.get_or_insert_with(|| {
            s.outpts = pts;
            pts
        });
        let src = i128::from(s.input.rate);
        let dst = i128::from(s.output.rate);
        let delta = target - i128::from(s.outpts) + s.drop_frames as i128 * src;
        let seconds = delta as f64 / (src * dst) as f64;
        if seconds.abs() > 0.001 {
            // SAFETY: 这里只操作当前滤镜独占的、已经初始化的转换器。
            let code = unsafe {
                if s.outpts == first || seconds.abs() > self.options.min_hard_comp {
                    if delta > 0 {
                        swr_inject_silence(s, i32::try_from(delta / dst).map_err(|_| EINVAL)?)
                    } else {
                        swr_drop_output(s, i32::try_from(-delta / src).map_err(|_| EINVAL)?)
                    }
                } else if self.options.async_limit > 1.0001 {
                    let bound = (self.options.async_limit / src as f64) as f32;
                    let change =
                        ((seconds as f32).clamp(-bound, bound) * s.output.rate as f32) as i32;
                    // 同采样率的通路只在首次软补偿时启用重采样。
                    // 此时 16 位输入输出沿用原版定点路径，补偿相位与异采样率共用。
                    if let Some((internal, exact, linear)) = self.deferred.take() {
                        let fixed = (s.input.width() <= 2 && self.output.width() <= 2).then_some(6);
                        s.filter = Some(Kernel::configured(
                            s.input,
                            s.output,
                            internal.or(fixed),
                            exact,
                            linear,
                            self.options,
                        )?);
                    }
                    swr_set_compensation(s, change, s.output.rate)
                } else {
                    0
                }
            };
            if code < 0 {
                return Err(code);
            }
        }
        Ok(s.outpts)
    }

    /// 将一帧送入滤波器。时间戳单位是输入、输出采样率之积的倒数。
    /// 传入空帧表示排空，保留上次转换结束时的时间戳。
    ///
    /// # Safety
    /// 两个帧的平面须与初始化格式一致，输出独占且可容纳 nb_samples 个样本。
    pub(crate) unsafe fn process(
        &mut self,
        input: Option<&AvFrame>,
        output: &mut AvFrame,
        pts: i64,
    ) -> Result<(), i32> {
        if let Some(frame) = input {
            output.nb_samples = output.nb_samples.min(self.capacity(frame.nb_samples)?);
        }
        // 内部队列仍有输出时使用非空表加零长度，不能提前反射尾部或关闭转换器。
        let empty = if self.pending() {
            output.extended_data.cast_const().cast()
        } else {
            ptr::null()
        };
        let start = self.start(pts)?;
        let s = &mut *self.inner;
        let (data, n) = input.map_or((empty, 0), |f| {
            (f.extended_data.cast_const().cast(), f.nb_samples)
        });
        let dest = if self.finish.is_some() {
            let size = (output.nb_samples as usize)
                .checked_mul(s.output.step())
                .ok_or(ENOMEM)?;
            if !self.temporary.reserve(size) {
                return Err(ENOMEM);
            }
            ptr::from_ref(&self.temporary.ptr)
        } else {
            output.extended_data.cast_const()
        };
        let prior = std::mem::replace(&mut s.outpts, start);
        // SAFETY: 外层按协商结果分配输出，中间缓冲为连续交错数据。排空时 data 为空。
        let written = unsafe { s.convert(dest, output.nb_samples, data, n) };
        if written < 0 {
            s.outpts = prior;
            return Err(written);
        }
        output.nb_samples = written;
        output.pts = if input.is_some() && pts == i64::MIN {
            i64::MIN
        } else {
            crate::av_rescale(start, 1, i64::from(s.input.rate))
        };
        if let Some(mode) = &self.finish {
            // SAFETY: written 不超过输出帧和交错工作区的采样容量。
            unsafe { mode.apply(self.temporary.ptr, output, self.output, s.input) };
        }
        Ok(())
    }
}

impl Finish {
    unsafe fn apply(&self, temp: *const u8, out: &mut AvFrame, b: Format, a: Format) {
        let count = out.nb_samples as usize;
        let stereo_pack = b.fmt == 1 && b.channels == 2 && (a.rate != b.rate || a.planar());
        let groups = count & !15;
        // SAFETY: 工作区由 av_realloc 对齐分配。各分支按传入的工作格式读取已写样本。
        unsafe {
            if matches!(self, Self::StereoToMono) {
                let w = std::f32::consts::FRAC_1_SQRT_2;
                for i in 0..count {
                    let src = temp.cast::<f32>().add(i * 2);
                    // Apple ARM64 基准融合一次乘加，Linux 基准则在相加前分别舍入。
                    // 反相声道混为单声道时，舍入次序会决定是否留下微小残差。
                    let x = if cfg!(all(target_arch = "aarch64", target_vendor = "apple")) {
                        (*src).mul_add(w, *src.add(1) * w)
                    } else {
                        *src * w + *src.add(1) * w
                    };
                    out.data[0].cast::<f32>().add(i).write_unaligned(x);
                }
                return;
            }
            for i in 0..count {
                for ch in 0..b.channels {
                    let j = i * b.channels + ch;
                    let dest = if b.planar() {
                        out.data[ch].cast::<i16>().add(i)
                    } else {
                        out.data[0].cast::<i16>().add(j)
                    };
                    let value = if matches!(self, Self::IntegerToS16) {
                        (*temp.cast::<i32>().add(j) >> 16) as i16
                    } else {
                        let v = *temp.cast::<f32>().add(j);
                        // ARM 的整组转换先转换为 Q31。双声道交错取高位，平面路径带舍入。
                        // 不足 16 个样本的尾部沿用标量路径的偶数舍入。
                        if i < groups {
                            let q = (v * 2147483648.) as i32;
                            (if stereo_pack {
                                q
                            } else {
                                q.saturating_add(32768)
                            } >> 16) as i16
                        } else {
                            (v * 32768.).round_ties_even() as i16
                        }
                    };
                    dest.write_unaligned(value);
                }
            }
        }
    }
}

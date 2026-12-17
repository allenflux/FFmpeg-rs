//! 时频变换统一复用单线程 RustFFT 计划。余弦和正弦变换通过奇偶延拓、相位旋转
//! 转换成 FFT，不构造平方大小的系数矩阵。初始化时申请全部工作区，逐次调用不分配。
//! AVTX 的 inv=1 DCT、DCT-I、DST-I 与 9.1.git 一样，len 是实际序列长度的一半。
use super::*;
use rustfft::{Fft, FftPlanner, num_complex::Complex64 as Complex};
use std::{
    f64::consts::PI,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

const UNSUPPORTED: i32 = if cfg!(target_os = "macos") { -78 } else { -38 };
const INPLACE: u64 = 1;
const FULL: u64 = 4;
const REAL: u64 = 8;
const IMAG: u64 = 16;
const MAX_LEN: usize = 1 << 20;
static RESERVED: AtomicUsize = AtomicUsize::new(0);
struct Budget(usize);
impl Budget {
    fn new(n: usize) -> Fallible<Self> {
        // 包含卷积计划、旋转因子、复数工作区、FFT 库额外的临时空间。
        let estimate = n
            .checked_mul(256)
            .and_then(|n| n.checked_add(4096))
            .ok_or(ENOMEM)?;
        let cap = crate::limits::memory_bytes() / 3;
        RESERVED
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |used| {
                used.checked_add(estimate).filter(|&n| n <= cap)
            })
            .map_err(|_| ENOMEM)?;
        Ok(Self(estimate))
    }
}
impl Drop for Budget {
    fn drop(&mut self) {
        RESERVED.fetch_sub(self.0, Ordering::AcqRel);
    }
}

type Transform = unsafe extern "C" fn(*mut Context, *mut c_void, *mut c_void, isize);
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Fft,
    Mdct,
    Rdft,
    Dct,
    Cosine,
    Sine,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sample {
    Float,
    Double,
    Int,
}
impl Sample {
    fn size(self) -> usize {
        if self == Self::Double { 8 } else { 4 }
    }
    unsafe fn read(self, p: *const u8) -> f64 {
        // SAFETY: 调用者按初始化时的数据格式提供完整样本，非对齐缓冲区同样可读。
        unsafe {
            match self {
                Self::Float => p.cast::<f32>().read_unaligned() as f64,
                Self::Double => p.cast::<f64>().read_unaligned(),
                Self::Int => p.cast::<i32>().read_unaligned() as f64,
            }
        }
    }
    unsafe fn write(self, p: *mut u8, n: f64) {
        // SAFETY: 输出槽与初始化时的样本格式一致，落到整数槽时按最近整数取值。
        unsafe {
            match self {
                Self::Float => p.cast::<f32>().write_unaligned(n as f32),
                Self::Double => p.cast::<f64>().write_unaligned(n),
                Self::Int => p.cast::<i32>().write_unaligned(n.round() as i64 as i32),
            }
        }
    }
}
struct Context {
    family: Family,
    sample: Sample,
    n: usize,
    inverse: bool,
    scale: f64,
    flags: u64,
    fft: Arc<dyn Fft<f64>>,
    work: Vec<Complex>,
    scratch: Vec<Complex>,
    phase: Vec<Complex>,
    _budget: Budget,
}
fn space(n: usize) -> Fallible<Vec<Complex>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| ENOMEM)?;
    v.resize(n, Complex::default());
    Ok(v)
}
impl Context {
    unsafe fn init(
        kind: i32,
        inverse: bool,
        len: i32,
        scale: *const c_void,
        flags: u64,
    ) -> Fallible<Self> {
        let family = match kind {
            0 | 2 | 4 => Family::Fft,
            1 | 3 | 5 => Family::Mdct,
            6..=8 => Family::Rdft,
            9..=11 => Family::Dct,
            12..=14 => Family::Cosine,
            15..=17 => Family::Sine,
            _ => return Err(EINVAL),
        };
        let sample = match kind {
            0 | 1 | 6 | 9 | 12 | 15 => Sample::Float,
            2 | 3 | 7 | 10 | 13 | 16 => Sample::Double,
            _ => Sample::Int,
        };
        if len <= 0 || flags & !31 != 0 {
            return Err(EINVAL);
        }
        if len as usize > MAX_LEN {
            return Err(ENOMEM);
        }
        let mut n = len as usize;
        let partial = flags & (REAL | IMAG);
        if partial != 0 && (family != Family::Rdft || inverse || partial == REAL | IMAG) {
            return Err(UNSUPPORTED);
        }
        if n == 1 && matches!(family, Family::Mdct | Family::Rdft) {
            return Err(EINVAL);
        }
        if n != 1 {
            let supported = match family {
                Family::Fft => true,
                Family::Mdct => n.is_multiple_of(2) && flags & INPLACE == 0,
                Family::Rdft => n.is_multiple_of(if partial == 0 { 4 } else { 2 }),
                Family::Dct => n.is_multiple_of(if inverse { 2 } else { 4 }),
                Family::Cosine | Family::Sine => n.is_multiple_of(2),
            };
            if !supported {
                return Err(UNSUPPORTED);
            }
            if inverse && matches!(family, Family::Dct | Family::Cosine | Family::Sine) {
                n *= 2
            }
        }
        let length = if n == 1 {
            1
        } else {
            match family {
                Family::Fft | Family::Rdft => n,
                Family::Mdct => 4 * n,
                Family::Dct => 2 * n,
                Family::Cosine => 2 * (n - 1),
                Family::Sine => 2 * (n + 1),
            }
        };
        if length > MAX_LEN {
            return Err(ENOMEM);
        }
        let budget = Budget::new(length)?;
        let mut gain = if scale.is_null() || family == Family::Fft {
            1.
        } else {
            // SAFETY: double 变换的系数为 double，float 和整数变换系数均为 float。
            unsafe {
                if sample == Sample::Double {
                    scale.cast::<f64>().read_unaligned()
                } else {
                    scale.cast::<f32>().read_unaligned() as f64
                }
            }
        };
        if !gain.is_finite() {
            return Err(EINVAL);
        }
        if inverse && matches!(family, Family::Cosine | Family::Sine) {
            gain *= 0.5
        }
        let mut planner = FftPlanner::<f64>::new();
        let reverse = inverse && matches!(family, Family::Fft | Family::Rdft | Family::Dct);
        let fft = if reverse {
            planner.plan_fft_inverse(length)
        } else {
            planner.plan_fft_forward(length)
        };
        let scratch_len = fft.get_inplace_scratch_len();
        if scratch_len > length * 8 {
            return Err(ENOMEM);
        }
        let mut phase = space(match family {
            Family::Dct => n,
            Family::Mdct if inverse => 2 * n,
            Family::Mdct => n,
            _ => 0,
        })?;
        for (i, p) in phase.iter_mut().enumerate() {
            let angle = match family {
                Family::Mdct if inverse => -PI * (2 * i + 1 + n) as f64 / (4 * n) as f64,
                Family::Mdct => -PI * ((2 * i + 1) * (n + 1) % (8 * n)) as f64 / (4 * n) as f64,
                _ => PI * i as f64 / (2 * n) as f64 * if inverse { 1. } else { -1. },
            };
            *p = Complex::from_polar(1., angle)
        }
        Ok(Self {
            family,
            sample,
            n,
            inverse,
            scale: gain,
            flags,
            fft,
            work: space(length)?,
            scratch: space(scratch_len)?,
            phase,
            _budget: budget,
        })
    }

    unsafe fn run(&mut self, out: *mut u8, input: *const u8, stride: usize) {
        let n = self.n;
        let bytes = self.sample.size();
        let step = stride.max(bytes);
        if step > isize::MAX as usize / (2 * n) || !step.is_multiple_of(bytes) {
            return;
        }
        let scalar = self.sample;
        // SAFETY: AVTX 调用者按类型和步幅准备缓冲区。先完整读取输入，再开始输出，允许原位转换。
        unsafe {
            let read = |i: usize| scalar.read(input.add(i));
            let write = |i: usize, x: f64| scalar.write(out.add(i), x);
            if n == 1 {
                write(0, read(0));
                if self.family == Family::Fft {
                    write(bytes, read(bytes))
                }
                return;
            }
            self.work.fill(Complex::default());
            let data = &mut self.work;
            match self.family {
                Family::Fft => {
                    for (i, x) in data.iter_mut().enumerate() {
                        let p = i * 2 * bytes;
                        *x = Complex::new(read(p), read(p + bytes))
                    }
                }
                Family::Rdft if self.inverse => {
                    // C2R 输入的首尾两项为直流和奈奎斯特分量，二者虚部为零。
                    let jump = step.max(2 * bytes);
                    data[0].re = read(0);
                    data[n / 2].re = read(n / 2 * jump);
                    for k in 1..n / 2 {
                        let x = Complex::new(read(k * jump), read(k * jump + bytes));
                        data[k] = x;
                        data[n - k] = x.conj()
                    }
                }
                Family::Rdft => {
                    for (i, x) in data.iter_mut().enumerate() {
                        x.re = read(i * step)
                    }
                }
                Family::Mdct => {
                    // 窗长 2N，使用 4N 点 FFT 的奇数频率并通过相位补偿半样本偏移。
                    let (count, advance) = if self.inverse {
                        (n, step)
                    } else {
                        (2 * n, bytes)
                    };
                    for (i, x) in data[..count].iter_mut().enumerate() {
                        x.re = read(i * advance)
                    }
                }
                Family::Dct if self.inverse => {
                    data[0].re = read(0);
                    for k in 1..n {
                        let v = self.phase[k] * read(k * step);
                        data[k] = v;
                        data[2 * n - k] = v.conj()
                    }
                }
                Family::Dct => {
                    for i in 0..n {
                        let x = read(i * step);
                        data[i].re = x;
                        data[2 * n - 1 - i].re = x
                    }
                }
                Family::Cosine => {
                    for i in 0..n {
                        data[i].re = read(i * step);
                        if i > 0 && i < n - 1 {
                            data[2 * n - 2 - i] = data[i]
                        }
                    }
                }
                Family::Sine => {
                    for i in 0..n {
                        let x = read(i * step);
                        data[i + 1].re = -x;
                        data[2 * n + 1 - i].re = x
                    }
                }
            }
            self.fft.process_with_scratch(data, &mut self.scratch);
            let gain = self.scale;
            match self.family {
                Family::Fft => {
                    for (i, v) in data.iter().enumerate() {
                        write(2 * i * bytes, v.re);
                        write((2 * i + 1) * bytes, v.im)
                    }
                }
                Family::Mdct if self.inverse => {
                    let full = self.flags & FULL != 0;
                    let (start, count) = if full { (0, 2 * n) } else { (n / 2, n) };
                    for i in 0..count {
                        let j = i + start;
                        let coefficient = data[(2 * j + 1 + n) % (4 * n)] * self.phase[j];
                        write(i * bytes, -gain * coefficient.re)
                    }
                }
                Family::Mdct => {
                    for i in 0..n {
                        write(i * step, gain * (data[2 * i + 1] * self.phase[i]).re)
                    }
                }
                Family::Rdft if !self.inverse => {
                    if self.flags & REAL != 0 {
                        for (k, v) in data[..=n / 2].iter().enumerate() {
                            write(k * bytes, gain * v.re)
                        }
                    } else if self.flags & IMAG != 0 {
                        for (k, v) in data[1..n / 2].iter().enumerate() {
                            write(k * bytes, gain * v.im)
                        }
                    } else {
                        for (k, v) in data[..=n / 2].iter().enumerate() {
                            write(2 * k * bytes, gain * v.re);
                            write(
                                (2 * k + 1) * bytes,
                                if k == 0 || k == n / 2 {
                                    0.
                                } else {
                                    gain * v.im
                                },
                            )
                        }
                    }
                }
                Family::Dct if !self.inverse => {
                    for (k, v) in data[..n].iter().enumerate() {
                        write(k * bytes, gain * (*v * self.phase[k]).re)
                    }
                }
                Family::Sine => {
                    for (k, v) in data[1..=n].iter().enumerate() {
                        write(k * bytes, gain * v.im)
                    }
                }
                _ => {
                    for (k, v) in data[..n].iter().enumerate() {
                        write(k * bytes, gain * v.re)
                    }
                }
            }
        }
    }
}
unsafe extern "C" fn transform(
    ctx: *mut Context,
    out: *mut c_void,
    input: *mut c_void,
    stride: isize,
) {
    if out.is_null() || input.is_null() || ctx.is_null() || stride < 0 {
        return;
    }
    // SAFETY: 函数指针仅与配对的 AVTXContext 一起使用。同一上下文的转换必须串行。
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        (*ctx).run(out.cast(), input.cast(), stride as usize)
    }));
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_tx_init(
    ctx: *mut *mut Context,
    func: *mut Option<Transform>,
    kind: i32,
    inverse: i32,
    len: i32,
    scale: *const c_void,
    flags: u64,
) -> i32 {
    if ctx.is_null() || func.is_null() {
        return EINVAL;
    }
    // SAFETY: 两个输出槽由调用方分配。初始化失败时不遗留半初始化的函数指针。
    unsafe {
        *ctx = ptr::null_mut();
        *func = None;
        match catch_unwind(|| Context::init(kind, inverse != 0, len, scale, flags)) {
            Ok(Ok(plan)) => {
                *ctx = Box::into_raw(Box::new(plan));
                *func = Some(transform);
                0
            }
            Ok(Err(e)) => e,
            Err(_) => EINVAL,
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_tx_uninit(slot: *mut *mut Context) {
    // SAFETY: 移出并清空指针，释放工作区、FFT 计划和累计内存额度。
    unsafe {
        if let Some(slot) = slot.as_mut()
            && !slot.is_null()
        {
            drop(Box::from_raw(std::mem::replace(slot, ptr::null_mut())))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_unbounded_plans_and_recovers() {
        let mut ctx = ptr::null_mut();
        let mut callback = None;
        // SAFETY: 两个输出槽有效，错误调用不传递任何数据指针。
        unsafe {
            for (kind, n, flags) in [
                (0, i32::MAX, 0),
                (3, 1 << 20, 0),
                (2, -1, 0),
                (3, 13, 0),
                (7, 8, 24),
                (5, 8, 1),
                (0, 8, u64::MAX),
            ] {
                assert!(av_tx_init(&mut ctx, &mut callback, kind, 0, n, ptr::null(), flags) < 0);
                assert!(ctx.is_null() && callback.is_none())
            }
            assert_eq!(
                av_tx_init(&mut ctx, &mut callback, 2, 0, 8, ptr::null(), 2),
                0
            );
            let mut input = [0f64; 16];
            input[0] = 1.;
            let mut out = [-1f64; 16];
            let transform = callback.unwrap();
            transform(
                ctx,
                out.as_mut_ptr().cast(),
                input.as_mut_ptr().cast(),
                isize::MAX,
            );
            assert_eq!(out, [-1.; 16]);
            transform(ctx, out.as_mut_ptr().cast(), input.as_mut_ptr().cast(), 16);
            for pair in out.as_chunks::<2>().0 {
                assert_eq!(*pair, [1., 0.])
            }
            av_tx_uninit(&mut ctx);
            assert!(ctx.is_null())
        }
    }
}

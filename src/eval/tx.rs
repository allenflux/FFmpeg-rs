//! 时频变换统一复用单线程 RustFFT 计划。余弦和正弦变换通过奇偶延拓、相位旋转
//! 转换成 FFT，不构造平方大小的系数矩阵。初始化时申请全部工作区，逐次调用不分配。
//! AVTX 的 inv=1 DCT、DCT-I、DST-I 与 9.1.git 一样，len 是实际序列长度的一半。
mod fixed;
mod mdct;
mod real;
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
// 原版的素数长度通用 DFT 不允许原位执行，只有原生基数或可作互素
// 分解的复合长度支持原位。子变换也继承调用方的原位要求。
fn coprime_factor(n: usize, f: usize) -> bool {
    if !n.is_multiple_of(f) {
        return false;
    }
    let (mut a, mut b) = (n / f, f);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a == 1
}
fn inplace_fft(n: usize) -> bool {
    n == 1 || n.is_multiple_of(2) || [3, 5, 7, 9].into_iter().any(|f| coprime_factor(n, f))
}
struct Context {
    family: Family,
    sample: Sample,
    n: usize,
    inverse: bool,
    scale: f64,
    flags: u64,
    fft: Arc<dyn Fft<f64>>,
    fixed: Option<fixed::Fixed>,
    work: Vec<Complex>,
    scratch: Vec<Complex>,
    phase: Vec<Complex>,
    aux: Vec<Complex>,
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
        if flags & FULL != 0 && (!inverse || family != Family::Mdct || n == 1) {
            return Err(UNSUPPORTED);
        }
        if n == 1 && partial != 0 {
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
        // 即使半长计划节省了工作区，也不放宽原有的每次变换规模上限。
        let span = match family {
            Family::Mdct => 4 * n,
            Family::Dct => 2 * n,
            Family::Cosine => 2 * (n - 1),
            Family::Sine => 2 * (n + 1),
            _ => n,
        };
        if span > MAX_LEN {
            return Err(ENOMEM);
        }
        let length = if n == 1 {
            1
        } else {
            match family {
                Family::Fft => n,
                Family::Mdct if inplace_fft(n / 2) => n / 2,
                Family::Mdct => 4 * n,
                Family::Rdft | Family::Dct => n / 2,
                Family::Cosine => n - 1,
                Family::Sine => n + 1,
            }
        };
        if flags & INPLACE != 0 && !inplace_fft(length) {
            return Err(UNSUPPORTED);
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
        let reverse = inverse
            && (matches!(family, Family::Fft | Family::Rdft | Family::Dct)
                || (family == Family::Mdct && length == n / 2));
        let fft = if reverse {
            planner.plan_fft_inverse(length)
        } else {
            planner.plan_fft_forward(length)
        };
        let scratch_len = fft.get_inplace_scratch_len();
        if scratch_len > length * 8 {
            return Err(ENOMEM);
        }
        let packed_mdct = family == Family::Mdct && length == n / 2;
        let mut phase = space(match family {
            Family::Fft => 0,
            Family::Mdct if packed_mdct => length,
            Family::Mdct if inverse => 2 * n,
            Family::Mdct => n,
            _ => length / 2 + 1,
        })?;
        for (i, p) in phase.iter_mut().enumerate() {
            let angle = match family {
                Family::Mdct if packed_mdct => {
                    PI * (i as f64 + 0.125) / n as f64 + if gain < 0. { PI * 0.5 } else { 0. }
                }
                Family::Mdct if inverse => -PI * (2 * i + 1 + n) as f64 / (4 * n) as f64,
                Family::Mdct => -PI * ((2 * i + 1) * (n + 1) % (8 * n)) as f64 / (4 * n) as f64,
                _ => PI * i as f64 / length as f64 * if reverse { 1. } else { -1. },
            };
            *p = Complex::from_polar(if packed_mdct { gain.abs().sqrt() } else { 1. }, angle);
        }
        let mut aux = space(if family == Family::Dct { n } else { 0 })?;
        if family == Family::Dct {
            for i in 0..n / 2 {
                let theta = PI * i as f64 / n as f64;
                aux[i].im = (theta + PI / (2 * n) as f64).sin();
                aux[n / 2 + i] = Complex::new(theta.sin(), theta.cos());
            }
        }
        Ok(Self {
            family,
            sample,
            n,
            inverse,
            scale: gain,
            flags,
            fft,
            // 无法折叠为半长 FFT 时，原版走双精度求和，最后才舍入到 Q31。
            // 此处仍用 RustFFT，避免对长序列逐项求和产生平方级开销。
            fixed: if sample == Sample::Int
                && (family != Family::Mdct || packed_mdct)
                && fixed::Fixed::supports(length)
            {
                Some(fixed::Fixed::new(length, reverse)?)
            } else {
                None
            },
            work: space(length + usize::from(matches!(family, Family::Dct | Family::Rdft)))?,
            scratch: space(scratch_len)?,
            phase,
            aux,
            _budget: budget,
        })
    }

    unsafe fn run(&mut self, out: *mut u8, input: *mut u8, stride: usize) {
        let n = self.n;
        let bytes = self.sample.size();
        let step = stride.max(bytes);
        if step > isize::MAX as usize / (2 * n) || !step.is_multiple_of(bytes) {
            return;
        }
        // 有步幅的缓冲区只借用，不为间隙分配空间。拒绝超出进程预算的地址跨度，
        // 避免把损坏的步幅传入 add。调用者仍须保证每个有效样本实际可访问。
        if matches!(self.family, Family::Mdct | Family::Cosine | Family::Sine)
            && (n - 1) * step + bytes > crate::limits::memory_bytes()
        {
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
            if !matches!(self.family, Family::Fft | Family::Mdct) {
                return self.real(out, input, step);
            }
            if self.family == Family::Mdct && self.fft.len() == n / 2 {
                return self.mdct(out, input, step);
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
                _ => return,
            }
            if let Some(q) = &mut self.fixed {
                q.process(data);
            } else {
                self.fft.process_with_scratch(data, &mut self.scratch);
            }
            let gain = self.scale;
            // 通用 MDCT 的 RESCALE 先以单精度舍入到最近偶数，再饱和至 i32。
            // 输入保留了 Q31 的整数倍，因此正反缩放的二次幂正好抵消。
            let rescale = |value: f64| {
                if scalar == Sample::Int {
                    f64::from((value as f32).round_ties_even() as i32)
                } else {
                    value
                }
            };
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
                        write(i * bytes, rescale(-gain * coefficient.re))
                    }
                }
                Family::Mdct => {
                    for i in 0..n {
                        write(
                            i * step,
                            rescale(gain * (data[2 * i + 1] * self.phase[i]).re),
                        )
                    }
                }
                _ => (),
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

    #[test]
    fn strided_full_imdct_stays_inside_flat_output() {
        // 原版在还原对称项时沿用了输入步幅，会越过 2N 项的连续输出。
        // 本实现保证写入恰好 2N 个元素并保留前后哨兵。
        const N: usize = 16;
        let mut ctx = ptr::null_mut();
        let mut callback = None;
        let mut input = [0f64; 3 * N];
        let mut contiguous = [0f64; N];
        for i in 0..N {
            input[i * 3] = i as f64 + 1.;
            contiguous[i] = input[i * 3];
        }
        let mut expected = [0f64; 2 * N];
        let mut out = [-1e12f64; 2 * N + 2];
        // SAFETY: 输入均覆盖 N 项，输出覆盖完整 2N 项。上下文在两次调用期间独占。
        unsafe {
            assert_eq!(
                av_tx_init(
                    &mut ctx,
                    &mut callback,
                    3,
                    1,
                    N as i32,
                    ptr::null(),
                    FULL | 2
                ),
                0
            );
            let call = callback.unwrap();
            call(
                ctx,
                expected.as_mut_ptr().cast(),
                contiguous.as_mut_ptr().cast(),
                8,
            );
            call(
                ctx,
                out.as_mut_ptr().add(1).cast(),
                input.as_mut_ptr().cast(),
                24,
            );
            av_tx_uninit(&mut ctx);
        }
        assert_eq!(out[0], -1e12);
        assert_eq!(out[2 * N + 1], -1e12);
        assert_eq!(out[1..2 * N + 1], expected);
    }
    #[test]
    fn integer_fft_reuses_workspace() {
        let mut ctx = ptr::null_mut();
        let mut callback = None;
        // SAFETY: 两个连续的 3 项复数数组，按 i32 实部和虚部交错排列。
        unsafe {
            assert_eq!(
                av_tx_init(&mut ctx, &mut callback, 4, 0, 3, ptr::null(), 2),
                0
            );
            let mut src = [40132i32, -60198, -160528, 210693, 110363, 10033];
            for _ in 0..2 {
                let mut dst = [0i32; 6];
                callback.unwrap()(ctx, dst.as_mut_ptr().cast(), src.as_mut_ptr().cast(), 8);
                assert_eq!(dst, [-10033, 160528, -108562, -405159, 238991, 64037]);
            }
            av_tx_uninit(&mut ctx);
        }
    }

    #[test]
    fn fixed_plan_extreme_values_and_invalid_stride() {
        assert!(!fixed::Fixed::supports(263));
        assert!(!fixed::Fixed::supports(257 * 2048));
        // 覆盖互质分解、内置短基数、通用短 DFT 和回退路径。仅对实际可写范围外放哨兵。
        for n in [2, 3, 5, 7, 9, 15, 28, 81, 257, 263, 512] {
            for inverse in [false, true] {
                let mut input = [i32::MIN, i32::MAX, i32::MAX, i32::MIN].repeat(n);
                let mut output = vec![347i32; 2 * n + 2];
                // SAFETY: 初始化使用默认增益。前后各保留一个独立哨兵，输入至少有 N 对样本。
                unsafe {
                    let mut plan = Context::init(4, inverse, n as i32, ptr::null(), 2).unwrap();
                    plan.run(
                        output.as_mut_ptr().add(1).cast(),
                        input.as_mut_ptr().cast(),
                        8,
                    );
                }
                assert_eq!((output[0], output[2 * n + 1]), (347, 347));
            }
        }
        // SAFETY: 无效步幅必须在进入转换之前拒绝，缓冲区仅覆盖正常的连续调用。
        unsafe {
            let mut plan = Context::init(5, false, 32, ptr::null(), 2).unwrap();
            let mut input = [1i32; 64];
            let mut output = [347i32; 32];
            for stride in [5, usize::MAX, isize::MAX as usize / 2] {
                plan.run(
                    output.as_mut_ptr().cast(),
                    input.as_mut_ptr().cast(),
                    stride,
                );
                assert_eq!(output, [347; 32]);
            }
        }
    }
}

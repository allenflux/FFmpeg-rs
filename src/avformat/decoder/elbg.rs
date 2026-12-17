// SPDX-License-Identifier: LGPL-2.1-or-later
//! 增强 LBG 矢量量化。通过拆分高误差簇、合并邻近低误差簇改进码本。
//! 使用饱和距离避免极端坐标溢出；上下文只缓存本库分配的工作区，不保留调用方指针。
use super::*;
const PRIME: usize = 433494437;
#[repr(C)]
struct Random {
    state: [u32; 64],
    index: i32,
}
impl Random {
    fn next(&mut self) -> u64 {
        let i = self.index as usize & 63;
        let n = self.state[(i + 40) & 63].wrapping_add(self.state[(i + 9) & 63]);
        self.state[i] = n;
        self.index = self.index.wrapping_add(1);
        u64::from(n)
    }
}
fn distance(x: &[i32], y: &[i32]) -> i32 {
    let mut sum = 0i32;
    for (&a, &b) in x.iter().zip(y) {
        let diff = i64::from(a) - i64::from(b);
        if diff.abs() > 46340 {
            return i32::MAX;
        }
        sum = sum.saturating_add((diff * diff) as i32);
    }
    sum
}
fn divide(v: &mut [i32], n: i32) {
    if n <= 1 {
        return;
    }
    for x in v {
        let value = i64::from(*x) + i64::from(x.signum() * (n / 2));
        *x = (value / i64::from(n)) as i32;
    }
}
fn add(dst: &mut [i32], src: &[i32]) {
    for (d, &s) in dst.iter_mut().zip(src) {
        *d = d.saturating_add(s);
    }
}
fn resize<T: Default + Clone>(v: &mut Vec<T>, n: usize) -> Result<(), i32> {
    v.try_reserve_exact(n.saturating_sub(v.len()))
        .map_err(|_| ENOMEM)?;
    v.resize(n, T::default());
    Ok(())
}
#[derive(Default)]
struct Workspace {
    dim: usize,
    code: Vec<i32>,
    closest: Vec<i32>,
    utility: Vec<i32>,
    counts: Vec<i32>,
    temp: Vec<i32>,
    weights: Vec<u64>,
}
impl Workspace {
    fn prepare(&mut self, n: usize, k: usize, d: usize) -> Result<(), i32> {
        self.dim = d;
        resize(&mut self.code, k * d)?;
        resize(&mut self.closest, n)?;
        resize(&mut self.utility, k)?;
        resize(&mut self.counts, k)?;
        resize(&mut self.temp, d * 5)?;
        resize(&mut self.weights, k)
    }
    fn shift(&mut self, points: &[i32], low: usize, high: usize, near: usize) -> i64 {
        let d = self.dim;
        let (min, rest) = self.temp.split_at_mut(d);
        let (max, rest) = rest.split_at_mut(d);
        let (merged, rest) = rest.split_at_mut(d);
        let (left, right) = rest.split_at_mut(d);
        min.fill(i32::MAX);
        max.fill(0);
        merged.fill(0);
        left.fill(0);
        right.fill(0);
        let mut m = 0;
        for (p, &id) in points.chunks_exact(d).zip(&self.closest) {
            let id = id as usize;
            if id == high {
                for i in 0..d {
                    min[i] = min[i].min(p[i]);
                    max[i] = max[i].max(p[i]);
                }
            } else if id == low || id == near {
                add(merged, p);
                m += 1;
            }
        }
        divide(merged, m);
        for i in 0..d {
            let diff = i64::from(max[i]) - i64::from(min[i]);
            max[i] = (i64::from(min[i]) + 2 * diff / 3) as i32;
            min[i] = (i64::from(min[i]) + diff / 3) as i32;
        }
        let (mut l, mut r, mut merge_error) = (0, 0, 0i32);
        for (p, &id) in points.chunks_exact(d).zip(&self.closest) {
            let id = id as usize;
            if id == high {
                if distance(p, min) < distance(p, max) {
                    add(left, p);
                    l += 1;
                } else {
                    add(right, p);
                    r += 1;
                }
            } else if id == low || id == near {
                merge_error = merge_error.saturating_add(distance(p, merged));
            }
        }
        divide(left, l);
        divide(right, r);
        let (mut le, mut re) = (0i32, 0i32);
        for (p, &id) in points.chunks_exact(d).zip(&self.closest) {
            if id as usize == high {
                let (a, b) = (distance(p, left), distance(p, right));
                if a <= b {
                    le = le.saturating_add(a);
                } else {
                    re = re.saturating_add(b);
                }
            }
        }
        let old = [low, high, near]
            .iter()
            .map(|&i| i64::from(self.utility[i]))
            .sum::<i64>();
        let new = i64::from(le.saturating_add(re).saturating_add(merge_error));
        if new >= old {
            return 0;
        }
        for (p, id) in points.chunks_exact(d).zip(&mut self.closest) {
            if *id as usize == low {
                *id = near as i32;
            } else if *id as usize == high && distance(p, left) <= distance(p, right) {
                *id = low as i32;
            }
        }
        self.utility[low] = le;
        self.utility[high] = re;
        self.utility[near] = merge_error;
        new - old
    }
    fn optimize(&mut self, p: &[i32], rng: &mut Random, total: &mut i64) {
        let k = self.utility.len();
        let d = self.dim;
        let mut dirty = true;
        for low in 0..k {
            if i64::from(self.utility[low]) * k as i64 >= *total {
                continue;
            }
            if dirty {
                let mut sum = 0u64;
                for (w, &value) in self.weights.iter_mut().zip(&self.utility) {
                    if i64::from(value) * k as i64 > *total {
                        sum += value as u64;
                    }
                    *w = sum.min(i32::MAX as u64);
                }
                dirty = false;
            }
            let sum = self.weights[k - 1];
            if sum == 0 {
                return;
            }
            let rand = if sum < i32::MAX as u64 {
                rng.next()
            } else {
                rng.next() << 32 | rng.next()
            };
            let key = rand % sum;
            let high = self.weights.partition_point(|&v| v <= key);
            let c = &self.code[low * d..low * d + d];
            let near = self
                .code
                .chunks_exact(d)
                .enumerate()
                .filter(|(i, _)| *i != low)
                .min_by_key(|(_, x)| distance(c, x))
                .map_or(low, |(i, _)| i);
            if high != low && high != near && low != near {
                let delta = self.shift(p, low, high, near);
                dirty = delta != 0;
                *total += delta;
            }
        }
    }
    fn run(&mut self, points: &[i32], steps: usize, rng: &mut Random) -> Result<(), i32> {
        let d = self.dim;
        let n = points.len() / d;
        let k = self.utility.len();
        if n > 24 * k {
            let mut sample = Vec::new();
            resize(&mut sample, n / 8 * d)?;
            for (i, p) in sample.chunks_exact_mut(d).enumerate() {
                let pos = (i * PRIME % n) * d;
                p.copy_from_slice(&points[pos..pos + d]);
            }
            self.run(&sample, steps.saturating_mul(2), rng)?;
        } else {
            for (i, p) in self.code.chunks_exact_mut(d).enumerate() {
                let pos = (i * PRIME % n) * d;
                p.copy_from_slice(&points[pos..pos + d]);
            }
        }
        let mut last = i64::MAX;
        let mut best = 0;
        for _ in 0..steps.max(1) {
            self.utility.fill(0);
            let mut total = 0i64;
            for (p, id) in points.chunks_exact(d).zip(&mut self.closest) {
                let mut dist = distance(p, &self.code[best * d..best * d + d]);
                for (i, c) in self.code.chunks_exact(d).enumerate() {
                    let e = distance(p, c);
                    if e < dist {
                        best = i;
                        dist = e;
                    }
                }
                *id = best as i32;
                self.utility[best] = self.utility[best].saturating_add(dist);
                total += i64::from(dist);
            }
            self.optimize(points, rng, &mut total);
            self.counts.fill(0);
            self.code.fill(0);
            for (p, &id) in points.chunks_exact(d).zip(&self.closest) {
                let i = id as usize;
                self.counts[i] += 1;
                add(&mut self.code[i * d..i * d + d], p);
            }
            for (c, &count) in self.code.chunks_exact_mut(d).zip(&self.counts) {
                divide(c, count);
            }
            if last - total <= total / 10 {
                break;
            }
            last = total;
        }
        Ok(())
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_elbg_do(
    slot: *mut *mut Workspace,
    points: *const i32,
    dim: i32,
    n: i32,
    book: *mut i32,
    k: i32,
    steps: i32,
    closest: *mut i32,
    rng: *mut Random,
    flags: usize,
) -> i32 {
    if slot.is_null()
        || points.is_null()
        || book.is_null()
        || closest.is_null()
        || rng.is_null()
        || flags != 0
        || dim <= 0
        || n <= 0
        || k <= 0
        || steps < 0
    {
        return EINVAL;
    }
    let (d, n, k, steps) = (dim as usize, n as usize, k as usize, steps as usize);
    // 先限制临时空间与最坏情况下的距离运算次数，避免异常请求长期占用服务线程。
    let bytes = (d * n)
        .saturating_add(d * k)
        .saturating_add(n + 4 * k + 5 * d)
        .saturating_mul(4);
    if bytes > crate::limits::memory_bytes() / 4 {
        return ENOMEM;
    }
    if (d * n).saturating_mul(k).saturating_mul(steps.max(1)) > u32::MAX as usize
        || k.saturating_mul(k).saturating_mul(d) > u32::MAX as usize
    {
        return -34;
    }
    // SAFETY: 三个数组分别有 n*d、k*d、n 个元素，随机状态由调用方独占。
    unsafe {
        if (*slot).is_null() {
            let p = av_mallocz(size_of::<Workspace>()).cast::<Workspace>();
            if p.is_null() {
                return ENOMEM;
            }
            p.write(Workspace::default());
            *slot = p;
        }
        let s = &mut **slot;
        let input = std::slice::from_raw_parts(points, n * d);
        if let Err(e) = s
            .prepare(n, k, d)
            .and_then(|()| s.run(input, steps, &mut *rng))
        {
            return e;
        }
        ptr::copy_nonoverlapping(s.code.as_ptr(), book, k * d);
        ptr::copy_nonoverlapping(s.closest.as_ptr(), closest, n);
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_elbg_free(slot: *mut *mut Workspace) {
    // SAFETY: 只能释放由 avpriv_elbg_do 创建的私有上下文，先回收数组，再释放结构体。
    unsafe {
        if let Some(slot) = slot.as_mut() {
            let p = std::mem::replace(slot, null_mut());
            if !p.is_null() {
                ptr::drop_in_place(p);
                av_free(p.cast());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extreme_vector_shapes_do_not_allocate_or_touch_outputs() {
        crate::avutil::isolated(|| {
            let mut ctx = null_mut();
            let src = [1, 2];
            let mut code = [91, 92];
            let mut selected = [9];
            let mut random = Random {
                state: [0; 64],
                index: 0,
            };
            // SAFETY: 溢出请求必须在构造切片前被拒绝，不访问数组中的任何元素。
            unsafe {
                assert_eq!(
                    avpriv_elbg_do(
                        &mut ctx,
                        src.as_ptr(),
                        i32::MAX,
                        i32::MAX,
                        code.as_mut_ptr(),
                        i32::MAX,
                        10,
                        selected.as_mut_ptr(),
                        &mut random,
                        0
                    ),
                    ENOMEM
                );
                assert!(ctx.is_null());
                assert_eq!(code, [91, 92]);
                assert_eq!(selected, [9]);
            }
        });
    }
}

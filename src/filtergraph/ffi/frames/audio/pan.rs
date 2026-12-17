//! 将 pan 的声道表达式编译为稀疏矩阵。命名声道按输入布局中的位置查找，
//! 数字声道按物理顺序查找。未出现的声道为静音，不参与归一化。
use super::*;

struct Weight {
    input: usize,
    gain: f64,
    fixed: i64,
}

pub(super) struct Pan {
    pub(super) output: ChannelLayout,
    rows: Vec<Vec<Weight>>,
}

fn channel(s: &str, layout: ChannelLayout) -> Fallible<(bool, u32, Option<usize>)> {
    if let Some(num) = s.strip_prefix('c') {
        let n = num.parse::<u32>().ok().filter(|&n| n < 64).ok_or(EINVAL)?;
        Ok((
            false,
            n,
            (n < layout.nb_channels as u32).then_some(n as usize),
        ))
    } else {
        if !s.starts_with(|c: char| c.is_ascii_uppercase()) {
            return Err(EINVAL);
        }
        let ch = plan::layout(s)?;
        if ch.order != 1 || ch.mask.count_ones() != 1 {
            return Err(EINVAL);
        }
        let index = (layout.mask & (ch.mask - 1)).count_ones() as usize;
        Ok((
            true,
            ch.mask.trailing_zeros(),
            (layout.mask & ch.mask != 0).then_some(index),
        ))
    }
}

impl Pan {
    pub(super) fn parse(args: &str, input: ChannelLayout) -> Fallible<Self> {
        let spec = args
            .strip_prefix("args=")
            .unwrap_or(args)
            .trim_matches('\'');
        let mut parts = spec.split('|').map(str::trim);
        let output = plan::layout(parts.next().ok_or(EINVAL)?)?;
        let mut rows: Vec<Vec<Weight>> = (0..output.nb_channels).map(|_| Vec::new()).collect();
        let mut named = None;
        let mut assigned = 0u64;
        for assignment in parts {
            let pos = assignment.find(['=', '<']).ok_or(EINVAL)?;
            let idx = channel(assignment[..pos].trim(), output)?.2.ok_or(EINVAL)?;
            let normal = assignment.as_bytes()[pos] == b'<';
            if assigned & (1 << idx) != 0 {
                return Err(EINVAL);
            }
            assigned |= 1 << idx;
            let row = &mut rows[idx];
            let mut rhs = assignment[pos + 1..].trim();
            let mut seen = 0u64;
            loop {
                let sign = if rhs.starts_with('-') { -1. } else { 1. };
                rhs = rhs.strip_prefix(['+', '-']).unwrap_or(rhs).trim_start();
                let end = rhs
                    .match_indices(['+', '-'])
                    .find(|&(i, _)| !rhs[..i].ends_with(['e', 'E']))
                    .map_or(rhs.len(), |(i, _)| i);
                let part = rhs[..end].trim();
                let split = part
                    .find(|c: char| c.is_ascii_alphabetic() && !matches!(c, 'e' | 'E'))
                    .ok_or(EINVAL)?;
                let coeff = part[..split].trim_end();
                let gain = sign
                    * if coeff.is_empty() {
                        1.
                    } else {
                        coeff
                            .strip_suffix('*')
                            .unwrap_or(coeff)
                            .trim_end()
                            .parse::<f64>()
                            .ok()
                            .filter(|g| g.is_finite() && g.abs() <= 65536.)
                            .ok_or(EINVAL)?
                    };
                let (is_name, id, source) = channel(&part[split..], input)?;
                if seen & (1 << id) != 0 || named.is_some_and(|n| n != is_name) {
                    return Err(EINVAL);
                }
                named = Some(is_name);
                seen |= 1 << id;
                if let Some(input) = source
                    && gain != 0.
                {
                    row.push(Weight {
                        input,
                        gain,
                        fixed: 0,
                    });
                }
                rhs = &rhs[end..];
                if rhs.is_empty() {
                    break;
                }
            }
            row.sort_unstable_by_key(|w| w.input);
            let norm = row.iter().map(|w| w.gain.abs()).sum::<f64>();
            // 小矩阵用按列传播量化误差的 Q15 系数，大矩阵逐项独立量化。
            let small = row.len() <= 2;
            let mut remainder = 0.;
            for i in 0..input.nb_channels as usize {
                let w = row.iter_mut().find(|w| w.input == i);
                let mut target = 0.;
                if let Some(w) = w {
                    if normal && norm >= 1e-5 {
                        w.gain /= norm
                    }
                    target = w.gain * 32768. + if small { remainder } else { 0. };
                    w.fixed = (target as f32).round_ties_even() as i64;
                    remainder += target - w.fixed as f64;
                } else if small {
                    target += remainder;
                    remainder += target - (target as f32).round_ties_even() as f64;
                }
            }
        }
        Ok(Self { output, rows })
    }

    pub(super) unsafe fn mix(&self, input: &AvFrame, out: &mut AvFrame) -> Fallible<()> {
        if input.nb_samples > out.nb_samples {
            return Err(EINVAL);
        }
        out.nb_samples = input.nb_samples;
        out.pts = input.pts;
        let planar = av_sample_fmt_is_planar(input.format) != 0;
        let nin = input.ch_layout.nb_channels as usize;
        let nout = out.ch_layout.nb_channels as usize;
        // SAFETY: 每个权重的输入位置在编译矩阵时校验，输出逐行对应协商后的声道。
        // 输入和输出来自不同的独占帧，分配时核验了每个平面的样本容量。
        unsafe {
            macro_rules! mix {
                ($t:ty,$sum:ty,$term:expr,$convert:expr) => {
                    for (dst, row) in self.rows.iter().enumerate() {
                        let dest = out.data[if planar { dst } else { 0 }].cast::<$t>();
                        for i in 0..input.nb_samples as usize {
                            let mut acc: $sum = 0 as $sum;
                            for w in row {
                                let src = input.data[if planar { w.input } else { 0 }].cast::<$t>();
                                let v = *src.add(if planar { i } else { i * nin + w.input });
                                acc += ($term)(v, w);
                            }
                            *dest.add(if planar { i } else { i * nout + dst }) = ($convert)(acc);
                        }
                    }
                };
            }
            match av_get_packed_sample_fmt(input.format) {
                1 => mix!(
                    i16,
                    i64,
                    |v: i16, w: &Weight| i64::from(v) * w.fixed,
                    |x: i64| ((x + 16384) >> 15).clamp(-32768, 32767) as i16
                ),
                2 => mix!(
                    i32,
                    f64,
                    |v: i32, w: &Weight| v as f64 * w.gain,
                    |x: f64| x.round_ties_even() as i32
                ),
                3 => mix!(f32, f32, |v: f32, w: &Weight| v * w.gain as f32, |x| x),
                4 => mix!(f64, f64, |v: f64, w: &Weight| v * w.gain, |x| x),
                _ => return Err(EINVAL),
            }
        }
        Ok(())
    }
}

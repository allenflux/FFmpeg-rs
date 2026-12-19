// SPDX-License-Identifier: LGPL-2.1-or-later
//! HEVC 的 hvcC 转 Annex B。参数集按完整内容匹配，且只允许前置依赖已经满足的
//! 带内参数集代替配置中的参数集。每包先验证并计算长度，再一次分配输出。
use super::{ENOMEM, INVALID, PADDING, START};

const VPS: u8 = 32;
const SPS: u8 = 33;
const PPS: u8 = 34;
const PREFIX: u8 = 39;
const SUFFIX: u8 = 40;
const MAX_HEADERS: usize = 2048;
const MAX_CHECKS: usize = 128;
const MAX_DEPTH: usize = 16;

struct Entry {
    kind: u8,
    begin: usize,
    end: usize,
    hash: u32,
    next: Option<usize>,
    matched: bool,
}

pub(crate) struct Config {
    width: usize,
    pub(super) headers: Vec<u8>,
    entries: Vec<Entry>,
    buckets: Vec<Option<usize>>,
}

fn hash(nal: &[u8]) -> u32 {
    nal.iter().fold(2166136261, |h, &b| {
        (h ^ u32::from(b)).wrapping_mul(16777619)
    })
}

impl Config {
    pub(crate) fn parse(data: &[u8]) -> Result<Self, i32> {
        let (head, mut rest) = data.split_at_checked(23).ok_or(INVALID)?;
        let mut headers = Vec::new();
        let mut entries = Vec::new();
        let mut sets = 0usize;
        for _ in 0..head[22] {
            let (array, tail) = rest.split_at_checked(3).ok_or(INVALID)?;
            let kind = array[0] & 63;
            if !matches!(kind, VPS..=PPS | PREFIX | SUFFIX) {
                return Err(INVALID);
            }
            let count = usize::from(u16::from_be_bytes([array[1], array[2]]));
            if count > MAX_HEADERS - entries.len() {
                return Err(INVALID);
            }
            entries.try_reserve(count).map_err(|_| ENOMEM)?;
            rest = tail;
            for _ in 0..count {
                let (len, tail) = rest.split_at_checked(2).ok_or(INVALID)?;
                let size = usize::from(u16::from_be_bytes([len[0], len[1]]));
                let (nal, tail) = tail.split_at_checked(size).ok_or(INVALID)?;
                if size < 2 {
                    return Err(INVALID);
                }
                let begin = headers.len();
                headers.try_reserve(size + 4).map_err(|_| ENOMEM)?;
                headers.extend_from_slice(START);
                headers.extend_from_slice(nal);
                entries.push(Entry {
                    kind,
                    begin,
                    end: headers.len(),
                    hash: 0,
                    next: None,
                    matched: false,
                });
                sets += usize::from(kind <= PPS);
                rest = tail;
            }
        }
        // FNV-1a 只用于选桶。限制每包查找次数和每次遍历深度，防止哈希碰撞放大工作量。
        let mut buckets = Vec::new();
        if sets != 0 {
            let n = (2 * sets).max(32).next_power_of_two();
            buckets.try_reserve_exact(n).map_err(|_| ENOMEM)?;
            buckets.resize(n, None);
            for (index, entry) in entries
                .iter_mut()
                .enumerate()
                .filter(|(_, e)| e.kind <= PPS)
            {
                entry.hash = hash(&headers[entry.begin + 4..entry.end]);
                entry.next = buckets[entry.hash as usize & (n - 1)].replace(index);
            }
        }
        Ok(Self {
            width: usize::from(head[21] & 3) + 1,
            headers,
            entries,
            buckets,
        })
    }

    fn match_set(&mut self, kind: u8, nal: &[u8]) {
        let key = hash(nal);
        let mut at = self.buckets[key as usize & (self.buckets.len() - 1)];
        for _ in 0..MAX_DEPTH {
            let Some(index) = at else { break };
            let entry = &mut self.entries[index];
            if entry.kind == kind
                && entry.hash == key
                && &self.headers[entry.begin + 4..entry.end] == nal
            {
                entry.matched = true;
            }
            at = entry.next;
        }
    }

    pub(crate) fn length_size(&self) -> usize {
        self.width
    }

    pub(crate) fn convert(&mut self, input: &[u8]) -> Result<Vec<u8>, i32> {
        let limit = (crate::limits::memory_bytes() / 16).min(i32::MAX as usize - PADDING - 1);
        if input.len() > limit {
            return Err(ENOMEM);
        }
        for e in &mut self.entries {
            e.matched = false;
        }
        let mut irap = false;
        let mut highest = VPS;
        let mut checks = 0;
        let mut total = 0usize;
        // 一旦前缀 SEI 或更高层参数集出现，后到的依赖项不能抵消已经需要的前置参数。
        scan(input, self.width, |kind, nal| {
            total = total.checked_add(nal.len() + 4).ok_or(INVALID)?;
            if !irap {
                if kind == PREFIX {
                    highest = PPS;
                }
                if (highest..=PPS).contains(&kind) {
                    highest = kind;
                    if checks < MAX_CHECKS && !self.buckets.is_empty() {
                        checks += 1;
                        self.match_set(kind, nal);
                    }
                }
                irap = matches!(kind, 16..=23);
            }
            Ok(())
        })?;
        if irap {
            for e in self.entries.iter().filter(|e| !e.matched) {
                total = total.checked_add(e.end - e.begin).ok_or(INVALID)?;
            }
        }
        if total > limit {
            return Err(ENOMEM);
        }
        let mut out = Vec::new();
        out.try_reserve_exact(total).map_err(|_| ENOMEM)?;
        let mut emitted = 0u64;
        let mut sps_seen = false;
        let mut emit = |through: u8, out: &mut Vec<u8>| {
            let mut sps = false;
            for ty in [VPS, SPS, PPS, PREFIX, SUFFIX] {
                if ty > through || emitted & (1 << ty) != 0 {
                    continue;
                }
                emitted |= 1 << ty;
                for e in self.entries.iter().filter(|e| e.kind == ty && !e.matched) {
                    out.extend_from_slice(&self.headers[e.begin..e.end]);
                    sps |= ty == SPS;
                }
            }
            sps
        };
        scan(input, self.width, |kind, nal| {
            if irap {
                match kind {
                    VPS..=PPS => sps_seen |= emit(kind, &mut out),
                    PREFIX => {
                        sps_seen |= emit(SPS, &mut out);
                        if sps_seen {
                            emit(PPS, &mut out);
                        }
                    }
                    SUFFIX => sps_seen |= emit(SUFFIX, &mut out),
                    0..=31 => sps_seen |= emit(PREFIX, &mut out),
                    _ => {}
                }
                sps_seen |= kind == SPS;
            }
            out.extend_from_slice(START);
            out.extend_from_slice(nal);
            Ok(())
        })?;
        if irap {
            emit(SUFFIX, &mut out);
        }
        if out.len() != total {
            return Err(INVALID);
        }
        Ok(out)
    }
}

fn scan(
    mut data: &[u8],
    width: usize,
    mut visit: impl FnMut(u8, &[u8]) -> Result<(), i32>,
) -> Result<(), i32> {
    while !data.is_empty() {
        let (len, tail) = data.split_at_checked(width).ok_or(INVALID)?;
        let n = len.iter().fold(0usize, |s, b| (s << 8) | usize::from(*b));
        let (nal, tail) = tail.split_at_checked(n).ok_or(INVALID)?;
        if n < 2 {
            return Err(INVALID);
        }
        visit((nal[0] >> 1) & 63, nal)?;
        data = tail;
    }
    Ok(())
}

// 兼容首字节为 0 的旧 hvcC，避免把 Annex B 起始码误判为新配置。
pub(crate) fn is_hvcc(prefix: &[u8]) -> bool {
    prefix[0] == 1 || (prefix[0] == 0 && (prefix[1] != 0 || prefix[2] > 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config(types: &[(u8, u8)]) -> Config {
        let mut bytes = vec![0; 23];
        bytes[0] = 1;
        bytes[22] = types.len() as u8;
        for &(ty, id) in types {
            bytes.extend_from_slice(&[ty, 0, 1, 0, 3, ty << 1, 1, id]);
        }
        Config::parse(&bytes).unwrap()
    }

    fn check(cfg: &mut Config, input: &[(u8, u8)], expected: &[(u8, u8)]) {
        let input: Vec<_> = input
            .iter()
            .flat_map(|&(ty, id)| [3, ty << 1, 1, id])
            .collect();
        let expected: Vec<_> = expected
            .iter()
            .flat_map(|&(ty, id)| [0, 0, 0, 1, ty << 1, 1, id])
            .collect();
        assert_eq!(cfg.convert(&input), Ok(expected));
    }

    #[test]
    fn distinct_sets_and_sei() {
        let (v, s, p, q, i, a, b) = (
            (VPS, 1),
            (SPS, 2),
            (PPS, 3),
            (PPS, 4),
            (19, 5),
            (PREFIX, 6),
            (SUFFIX, 7),
        );
        let mut cfg = config(&[v, s, p, a, b]);
        check(&mut cfg, &[q, i], &[v, s, p, q, a, i, b]);
        check(&mut cfg, &[p, s, i], &[v, s, p, s, a, i, b]);
        check(&mut cfg, &[a, v, s, i], &[v, s, p, a, v, s, a, i, b]);
        check(&mut cfg, &[v, s, p, i], &[v, s, p, a, i, b]);
        check(&mut cfg, &[(1, 2)], &[(1, 2)]);
        check(&mut cfg, &[i], &[v, s, p, a, i, b]);
    }

    #[test]
    fn reject_truncated_or_excessive_units() {
        let mut cfg = config(&[]);
        assert_eq!(cfg.convert(&[1, 0]), Err(INVALID));
        assert_eq!(cfg.convert(&[3, 32, 1]), Err(INVALID));
        let mut bytes = vec![0; 23];
        bytes[22] = 1;
        bytes.extend_from_slice(&[VPS, 8, 1]);
        assert!(matches!(Config::parse(&bytes), Err(INVALID)));
        assert!(!is_hvcc(&[0, 0, 1]));
        assert!(is_hvcc(&[0, 1, 0]));
    }
}

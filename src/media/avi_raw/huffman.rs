// SPDX-License-Identifier: LGPL-2.1-or-later
//! 由 libavcodec/huffman.c 的最小堆构造码长。Ut Video 省略空符号，HuffYUV 要保留它们。
use super::Result;
// 同频率时始终优先左子树，移除最小值时保留堆的原位置，以匹配原版的平局处理。
fn sift(h: &mut [(u64, usize)], mut i: usize) {
    while 2 * i + 1 < h.len() {
        let mut j = 2 * i + 1;
        if j + 1 < h.len() && h[j + 1].0 < h[j].0 {
            j += 1;
        }
        if h[i].0 <= h[j].0 {
            break;
        }
        h.swap(i, j);
        i = j;
    }
}
pub(super) fn lengths(frequencies: &[u64], skip_empty: bool) -> Result<Vec<u8>> {
    let mut lens = vec![255; frequencies.len()];
    let active: Vec<_> = (0..frequencies.len())
        .filter(|&n| !skip_empty || frequencies[n] != 0)
        .collect();
    let n = active.len();
    if n == 0 {
        return Err("空的 图像平面".into());
    }
    if n == 1 {
        lens[active[0]] = 0;
        return Ok(lens);
    }
    for shift in 0..32 {
        let mut heap: Vec<_> = active
            .iter()
            .enumerate()
            .map(|(idx, &sym)| ((frequencies[sym] << 14) + (1u64 << shift), idx))
            .collect();
        for i in (0..n / 2).rev() {
            sift(&mut heap, i);
        }
        let mut parent = vec![0; n * 2];
        for idx in n..2 * n - 1 {
            let (a, ai) = heap[0];
            parent[ai] = idx;
            heap[0].0 = u64::MAX;
            sift(&mut heap, 0);
            let (b, bi) = heap[0];
            parent[bi] = idx;
            heap[0] = (a + b, idx);
            sift(&mut heap, 0);
        }
        let mut depth = vec![0u8; n * 2];
        for idx in (0..2 * n - 2).rev() {
            depth[idx] = depth[parent[idx]] + 1;
        }
        if depth[..n].iter().any(|&d| d >= 32) {
            continue;
        }
        for (i, &sym) in active.iter().enumerate() {
            lens[sym] = depth[i];
        }
        return Ok(lens);
    }
    Err("无法构造受限长度的 Huffman 码表".into())
}

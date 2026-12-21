// SPDX-License-Identifier: LGPL-2.1-or-later
//! 大图的显示队列。只压缩已重建的待显示平面，不改参考图像。
//! 保留 PTS、图像顺序号、frame_num 和原解码器的排队/排空规则。
use super::*;
use oxideav_h264::dpb_output::{DpbOutput, OutputEntry};
use std::collections::VecDeque;

pub(super) struct Display {
    pending: DpbOutput<VideoFrame>,
    ready: VecDeque<VideoFrame>,
}

impl Display {
    pub fn new() -> Self {
        Self {
            pending: DpbOutput::new(1, 1),
            ready: VecDeque::new(),
        }
    }

    pub fn push(&mut self, mut frame: VideoFrame, order: &Order) -> MediaResult<()> {
        let (poc, reset) = order
            .current
            .ok_or_else(|| Error::invalid("缺少 H.264 图像顺序号"))?;
        if reset {
            self.flush();
        }
        // SPS 可以在同一序列内修改显示延迟。先按 POC 取出旧帧，再放入新窗口。
        let (delay, buffering) = order.window;
        if (
            self.pending.max_num_reorder_frames,
            self.pending.max_dec_frame_buffering,
        ) != order.window
        {
            let frames = self.pending.flush();
            self.pending = DpbOutput::new(delay, buffering);
            for entry in frames {
                self.insert(entry);
            }
        }
        for plane in &mut frame.planes {
            pack(plane);
        }
        self.insert(OutputEntry {
            picture: frame,
            pic_order_cnt: poc,
            frame_num: order.frame_num,
            needed_for_output: true,
        });
        Ok(())
    }

    fn insert(&mut self, entry: OutputEntry<VideoFrame>) {
        if let Some(out) = self.pending.push(entry) {
            self.ready.push_back(out.picture);
        }
    }

    pub fn flush(&mut self) {
        self.ready
            .extend(self.pending.flush().into_iter().map(|e| e.picture));
    }

    pub fn waiting(&self) -> bool {
        !self.ready.is_empty()
    }

    pub fn pop(&mut self) -> MediaResult<Frame> {
        let mut frame = self.ready.pop_front().ok_or(Error::Again)?;
        for (i, (plane, stride)) in frame.planes.iter_mut().zip(&frame.strides).enumerate() {
            let height = if i == 0 {
                frame.height
            } else {
                frame.height.div_ceil(2)
            };
            let len = stride
                .checked_mul(height as usize)
                .ok_or_else(|| Error::invalid("H.264 显示平面长度无效"))?;
            unpack(plane, len)?;
        }
        Ok(Frame::Video(frame))
    }
}

// 255 是转义符，后两字节为游程长度和像素值。只保留能明显节约内存的平面，
// 噪点等难压缩画面继续用原始数据。原始长度由解码器核对的行跨度和高度确定。
fn pack(plane: &mut Vec<u8>) {
    // 按分散的短行抽样，避免高熵大画面为试探游程编码再扫几 MiB。
    // 这里只决定是否保留原平面，不影响像素、显示顺序和内存预检。
    if plane.len() >= 1 << 20
        && plane
            .chunks(plane.len().div_ceil(16))
            .all(|block| block.windows(2).take(128).filter(|p| p[0] != p[1]).count() >= 96)
    {
        return;
    }
    let cap = plane.len() / 4;
    // 每次像素值改变都至少需要一个输出字节。先分块统计这个下界，
    // 让编译器向量化相邻字节比较，避免在高噪声平面逐字节试写再丢弃。
    if plane.len() >= 16384 {
        let mut changes = 0;
        for block in plane.chunks(8192) {
            changes += block
                .windows(2)
                .map(|pair| usize::from(pair[0] != pair[1]))
                .sum::<usize>();
            if changes > cap {
                return;
            }
        }
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start < plane.len() {
        let value = plane[start];
        let mut count = 1;
        while count < 255 && start + count < plane.len() && plane[start + count] == value {
            count += 1;
        }
        if out.len() + 3 > cap || out.try_reserve(3).is_err() {
            return;
        }
        if value == 255 || count >= 4 {
            out.extend_from_slice(&[255, count as u8, value]);
        } else {
            out.extend_from_slice(&plane[start..start + count]);
        }
        start += count;
    }
    *plane = out;
}

fn unpack(plane: &mut Vec<u8>, len: usize) -> MediaResult<()> {
    if plane.len() == len {
        return Ok(());
    }
    let invalid = || Error::invalid("H.264 显示队列中的平面损坏");
    let mut result = Vec::new();
    result
        .try_reserve_exact(len)
        .map_err(|_| Error::invalid("无法分配 H.264 显示平面"))?;
    let mut src = plane.iter().copied();
    while let Some(code) = src.next() {
        let (n, value) = if code == 255 {
            (
                src.next().ok_or_else(invalid)? as usize,
                src.next().ok_or_else(invalid)?,
            )
        } else {
            (1, code)
        };
        if n == 0 || n > len - result.len() {
            return Err(invalid());
        }
        result.resize(result.len() + n, value);
    }
    if result.len() != len {
        return Err(invalid());
    }
    *plane = result;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_planes_across_noise_cutoff() {
        for len in [16383, 16384, 16385, 32771] {
            for pattern in [1, 4, 16, 255, 8192] {
                let input: Vec<_> = (0..len).map(|i| ((i / pattern) % 256) as u8).collect();
                let mut data = input.clone();
                pack(&mut data);
                if pattern == 1 {
                    assert_eq!(data, input);
                }
                if pattern >= 16 {
                    assert!(data.len() <= len / 4);
                }
                unpack(&mut data, len).unwrap();
                assert_eq!(data, input);
            }
        }
    }

    #[test]
    fn runs_and_literals_roundtrip() {
        let mut input = vec![255; 4096];
        for len in [1, 2, 3, 4, 254, 255, 256, 511] {
            input.extend(std::iter::repeat_n(251, len));
            input.extend([8, 255, 20]);
        }
        input.extend(0..=255);
        let mut packed = input.clone();
        pack(&mut packed);
        assert!(packed.len() < input.len());
        unpack(&mut packed, input.len()).unwrap();
        assert_eq!(packed, input);
        let noise: Vec<_> = (0..=255).cycle().take(65536).collect();
        let mut original = noise.clone();
        pack(&mut original);
        assert_eq!(original, noise);
        for mut bad in [
            vec![255],
            vec![255, 2],
            vec![255, 0, 8],
            vec![255, 99, 1],
            vec![1, 2, 3],
        ] {
            assert!(unpack(&mut bad, 64).is_err());
        }
    }

    fn sample(pts: i64) -> VideoFrame {
        VideoFrame {
            width: 128,
            height: 65,
            format: PixelFormat::Yuv420p,
            strides: vec![128, 64, 64],
            planes: vec![
                vec![pts as u8; 128 * 65],
                vec![255; 64 * 33],
                vec![0; 64 * 33],
            ],
            pts: Some(pts),
        }
    }

    #[test]
    fn display_preserves_pts_across_b_frames_resets_and_window_changes() {
        let mut output = Display::new();
        let mut seen = Vec::new();
        let mut drain = |queue: &mut Display| {
            while queue.waiting() {
                let Frame::Video(v) = queue.pop().unwrap() else {
                    panic!("缺少视频帧")
                };
                let pts = v.pts.unwrap();
                assert_eq!(v.planes, sample(pts).planes);
                seen.push(pts);
            }
        };
        for (poc, frame_num, pts, reset, delay) in [
            (0, 0, -2, true, 3),
            (6, 1, 21, false, 3),
            (2, 2, 5, false, 3),
            (4, 3, 9, false, 3),
            (0, 0, 30, true, 3),
            (4, 2, 40, false, 3),
            (4, 1, 38, false, 3),
            (6, 4, 57, false, 1),
        ] {
            let order = Order {
                frame_num,
                window: (delay, 4),
                current: Some((poc, reset)),
                ..Default::default()
            };
            output.push(sample(pts), &order).unwrap();
            drain(&mut output);
        }
        output.flush();
        drain(&mut output);
        assert_eq!(seen, [-2, 5, 9, 21, 30, 38, 40, 57]);
        assert!(matches!(output.pop(), Err(Error::Again)));
    }
}

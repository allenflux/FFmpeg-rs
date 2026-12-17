// SPDX-License-Identifier: LGPL-2.1-or-later
//! AMR 文件模式下，一个 20 毫秒的块按声道依次存放带独立头部的语音帧。
use super::*;

const NB: [usize; 16] = [13, 14, 16, 18, 20, 21, 27, 32, 6, 1, 1, 1, 1, 1, 1, 1];
const WB: [usize; 16] = [18, 24, 33, 37, 41, 47, 51, 59, 61, 6, 1, 1, 1, 1, 1, 1];

#[derive(Default)]
pub(super) struct State {
    channel: i32,
    remaining: usize,
    bytes: u64,
    blocks: u64,
}

pub(super) fn prepare(c: &mut CodecContext) -> Result<(), i32> {
    if c.ch_layout.nb_channels < 0 {
        return Err(EINVAL);
    }
    if c.ch_layout.nb_channels == 0 {
        // SAFETY: 上下文独占其声道布局，替换前先释放可能存在的自定义映射。
        unsafe { crate::convert::layout::av_channel_layout_uninit(&mut c.ch_layout) };
        c.ch_layout = ChannelLayout {
            order: 1,
            nb_channels: 1,
            mask: 4,
            opaque: null_mut(),
        };
    }
    Ok(())
}

pub(super) fn duration(c: &CodecContext) -> i32 {
    if c.codec_id == AMR_NB { 160 } else { 320 }
}

impl State {
    pub(super) fn end(&mut self, prev: usize, input: &[u8], c: &CodecContext) -> Option<usize> {
        let sizes = if c.codec_id == AMR_NB { NB } else { WB };
        let mut offset = 0;
        while offset < input.len() {
            if self.remaining == 0 {
                self.remaining = sizes[usize::from(input[offset] >> 3 & 15)];
            }
            let n = self.remaining.min(input.len() - offset);
            offset += n;
            self.remaining -= n;
            if self.remaining == 0 {
                self.channel += 1;
                if self.channel >= c.ch_layout.nb_channels {
                    self.channel = 0;
                    return Some(prev + offset);
                }
            }
        }
        None
    }
    pub(super) fn account(&mut self, c: &mut CodecContext, n: usize) {
        if let Some(bytes) = self.bytes.checked_add(n as u64) {
            self.bytes = bytes;
            self.blocks += 1;
            // 和上游一样，先按整字节求平均块长，再折算每秒比特数。
            c.bit_rate = (bytes / self.blocks * 8 * 50) as i64;
        }
    }
}

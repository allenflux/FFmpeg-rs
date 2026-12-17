//! 视频限帧时，音频只写入完整落在视频展示区间内的包。按实际输出的 PTS
//! 判断，不从名义帧率或末包 DTS 反推时长，兼容 B 帧重排和变帧率输入。
use super::*;
use rff_core::Rational;
use std::collections::VecDeque;

#[derive(Clone, Copy)]
struct Clock {
    numerator: i128,
    denominator: i128,
}

impl Clock {
    fn end(p: &Packet, tb: Rational) -> Option<Self> {
        let start = p.pts.or(p.dts)?;
        if tb.num <= 0 || tb.den <= 0 {
            return None;
        }
        let end = start.saturating_add(p.duration.max(0));
        Some(Self {
            numerator: i128::from(end) * i128::from(tb.num),
            denominator: i128::from(tb.den),
        })
    }
    fn after(self, other: Self) -> bool {
        self.numerator * other.denominator > other.numerator * self.denominator
    }
}

#[derive(Default)]
pub(super) struct Window {
    // 每个输出独立计时，多路视频取其中最早结束的一路。
    shown: Option<Clock>,
    next_tick: i64,
    waiting: VecDeque<Packet>,
    pub(super) stopped: bool,
}

pub(super) struct Limits {
    enabled: bool,
    remaining: usize,
}

impl Limits {
    pub(super) fn new(job: &Job, channels: &[Channel]) -> Self {
        let has = |kind| channels.iter().any(|s| s.output.media_type == kind);
        Self {
            enabled: job.max_frames.is_some() && has(MediaType::Video) && has(MediaType::Audio),
            remaining: (limits::memory_bytes() / 32).min(16 << 20),
        }
    }
    fn cost(p: &Packet) -> usize {
        p.data.capacity().saturating_add(2 * size_of::<Packet>())
    }
    pub(super) fn push(
        &mut self,
        ch: &mut Channel,
        mut packet: Packet,
        mux: &mut file_size::Output,
    ) -> Result<()> {
        if mux.full() {
            return Ok(());
        }
        if ch.video_limit.is_some() && matches!(ch.mode, Mode::Video(_)) {
            // 逐帧图片编码器可能不回传时间戳。仅在缺失时用上一帧终点补齐，
            // 避免按容器默认帧率猜测，单独输出视频也使用相同的时钟。
            let start = packet.pts.or(packet.dts).unwrap_or(ch.window.next_tick);
            if packet.pts.is_none() {
                packet.pts = Some(start);
                packet.dts = Some(start);
            }
            ch.window.next_tick = start.saturating_add(packet.duration.max(0));
        }
        if self.enabled {
            match ch.output.media_type {
                MediaType::Video => {
                    if let Some(end) = Clock::end(&packet, ch.output.time_base)
                        && ch.window.shown.is_none_or(|t| end.after(t))
                    {
                        ch.window.shown = Some(end);
                    }
                }
                MediaType::Audio => {
                    // 仅缓存领先于视频的音频。所有轨道共享预算，避免非交错文件长期积压。
                    self.remaining = self
                        .remaining
                        .checked_sub(Self::cost(&packet))
                        .ok_or("音视频时间差超过限帧同步缓冲区预算")?;
                    ch.window.waiting.try_reserve(1)?;
                    ch.window.waiting.push_back(packet);
                    return Ok(());
                }
                _ => {}
            }
        }
        ch.write(packet, mux)
    }

    pub(super) fn release(
        &mut self,
        channels: &mut [Channel],
        mux: &mut file_size::Output,
        eof: bool,
    ) -> Result<()> {
        if !self.enabled || mux.full() {
            return Ok(());
        }
        let mut head = None;
        let mut final_head = eof;
        for ch in channels
            .iter()
            .filter(|ch| ch.output.media_type == MediaType::Video)
        {
            let Some(end) = ch.window.shown else {
                return Ok(());
            };
            if head.is_none_or(|old: Clock| old.after(end)) {
                head = Some(end);
                final_head = eof || ch.copy_done;
            }
        }
        let Some(head) = head else { return Ok(()) };
        for ch in channels
            .iter_mut()
            .filter(|ch| ch.output.media_type == MediaType::Audio)
        {
            while let Some(p) = ch.window.waiting.front() {
                let beyond = Clock::end(p, ch.output.time_base).is_some_and(|end| end.after(head));
                if beyond && !final_head {
                    break;
                }
                let packet = ch.window.waiting.pop_front().ok_or("音视频同步队列异常")?;
                self.remaining += Self::cost(&packet);
                if beyond {
                    // 编码音频包不能在中间剪断。视频已结束时，不再解码或写入后续音频。
                    ch.window.stopped = true;
                } else if !ch.window.stopped {
                    ch.write(packet, mux)?;
                }
            }
        }
        Ok(())
    }
}

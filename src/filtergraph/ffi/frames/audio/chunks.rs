//! asetnsamples 按目标长度读取已提交的样本。每次至多构造一个输出，
//! 小分块不会一次性展开成数万个帧。排空时才判断最后一个短帧是否补静音。
use super::*;

pub(super) struct Chunks {
    pub(super) size: i32,
    pad: bool,
    input: VecDeque<OwnedFrame>,
    offset: i32,
    available: i64,
}

impl Chunks {
    pub(super) fn parse(args: &str) -> Fallible<Self> {
        let mut size = 1024;
        let mut pad = true;
        options("asetnsamples", args, |key, value| {
            match key {
                "nb_out_samples" | "n" => {
                    size = value.parse::<i32>().ok().filter(|&n| n > 0).ok_or(EINVAL)?;
                }
                "pad" | "p" => pad = plan::boolean(value)?,
                _ => return Err(EINVAL),
            }
            Ok(())
        })?;
        Ok(Self {
            size,
            pad,
            input: VecDeque::new(),
            offset: 0,
            available: 0,
        })
    }

    pub(super) fn ready(&self) -> bool {
        self.available >= i64::from(self.size)
    }

    pub(super) fn empty(&self) -> bool {
        self.available == 0
    }

    pub(super) fn prepare(&mut self, input: bool) -> Fallible<*const AvFrame> {
        if input {
            self.input.try_reserve(1).map_err(|_| ENOMEM)?;
        }
        Ok(self
            .input
            .front()
            .map_or(ptr::null(), |f| f.ptr.cast_const()))
    }

    pub(super) unsafe fn apply(
        &mut self,
        current: Option<OwnedFrame>,
        output: OwnedFrame,
        p: Params,
    ) -> Fallible<Option<OwnedFrame>> {
        // SAFETY: 所有输入均在入图时校验、复制，次序不变，输出帧由计划独占分配。
        unsafe {
            if let Some(f) = current {
                self.available += i64::from((*f.ptr).nb_samples);
                self.input.push_back(f);
                if !self.ready() {
                    return Ok(None);
                }
            }
            let count = self.available.min(i64::from(self.size)) as i32;
            let f = &mut *output.ptr;
            let pts = (*self.input.front().ok_or(EINVAL)?.ptr).pts;
            f.pts = if pts == i64::MIN {
                pts
            } else {
                pts.saturating_add(ticks(p, self.offset))
            };
            let channels = p.ch_layout.nb_channels;
            let mut copied = 0;
            while copied < count {
                let src = &*self.input.front().ok_or(EINVAL)?.ptr;
                let used = (count - copied).min(src.nb_samples - self.offset);
                checked(av_samples_copy(
                    f.extended_data,
                    src.extended_data.cast(),
                    copied,
                    self.offset,
                    used,
                    channels,
                    p.format,
                ))?;
                copied += used;
                self.available -= i64::from(used);
                self.offset += used;
                if self.offset == src.nb_samples {
                    self.input.pop_front();
                    self.offset = 0;
                }
            }
            if count < self.size && self.pad {
                checked(av_samples_set_silence(
                    f.extended_data,
                    count,
                    self.size - count,
                    channels,
                    p.format,
                ))?;
            } else {
                f.nb_samples = count;
            }
            f.duration = ticks(p, f.nb_samples);
            Ok(Some(output))
        }
    }
}

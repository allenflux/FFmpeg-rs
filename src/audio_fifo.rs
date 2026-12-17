//! 对应 AVAudioFifo 的有界音频队列。每个平面独立环形存储，共用采样位置。
//! 给所有平面预留成功后才修改长度，避免分配失败导致声道不同步。
use crate::convert::sample::{av_get_bytes_per_sample, av_sample_fmt_is_planar};
use std::{collections::VecDeque, ptr};
const INVALID: i32 = -22;
const NO_MEMORY: i32 = -12;
struct AudioFifo {
    stride: usize,
    capacity: i32,
    planes: Vec<VecDeque<u8>>,
}
impl AudioFifo {
    fn len(&self) -> i32 {
        (self.planes[0].len() / self.stride) as i32
    }
    fn resize(&mut self, count: i32) -> i32 {
        if count <= 0 {
            return INVALID;
        }
        let bytes = (count as usize) * self.stride;
        if bytes > crate::limits::memory_bytes().min(i32::MAX as usize) / 4 / self.planes.len() {
            return NO_MEMORY;
        }
        for plane in &mut self.planes {
            if plane
                .try_reserve_exact(bytes.saturating_sub(plane.len()))
                .is_err()
            {
                return NO_MEMORY;
            }
        }
        self.capacity = count;
        0
    }
    fn discard(&mut self, n: i32) {
        let bytes = n.min(self.len()) as usize * self.stride;
        for plane in &mut self.planes {
            plane.drain(..bytes);
        }
    }
    unsafe fn read_at(&self, data: *const *mut u8, n: i32, offset: i32) -> i32 {
        let n = n.min(self.len());
        if offset < 0 || offset > self.len() || n < 0 || offset > self.len() - n {
            return INVALID;
        }
        if n == 0 {
            return 0;
        }
        if data.is_null() {
            return INVALID;
        }
        // SAFETY: 调用者提供与格式对应的平面指针表，输出至少容纳 n 个采样。
        let dst = unsafe { std::slice::from_raw_parts(data, self.planes.len()) };
        if dst.iter().any(|p| p.is_null()) {
            return INVALID;
        }
        let bytes = n as usize * self.stride;
        for (plane, &p) in self.planes.iter().zip(dst) {
            // SAFETY: 对应平面的输出区由调用者独占。
            let out = unsafe { std::slice::from_raw_parts_mut(p, bytes) };
            let (a, b) = plane.as_slices();
            let start = offset as usize * self.stride;
            let first = bytes.min(a.len().saturating_sub(start));
            if first != 0 {
                out[..first].copy_from_slice(&a[start..start + first])
            }
            let tail = start.saturating_sub(a.len());
            out[first..].copy_from_slice(&b[tail..tail + bytes - first]);
        }
        n
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_audio_fifo_alloc(fmt: i32, channels: i32, n: i32) -> *mut AudioFifo {
    let size = av_get_bytes_per_sample(fmt);
    if !(1..=512).contains(&channels) || size <= 0 {
        return ptr::null_mut();
    }
    let planar = av_sample_fmt_is_planar(fmt) != 0;
    let mut fifo = AudioFifo {
        stride: if planar { size } else { size * channels } as usize,
        capacity: 0,
        planes: vec![VecDeque::new(); if planar { channels as usize } else { 1 }],
    };
    if fifo.resize(n) < 0 {
        return ptr::null_mut();
    }
    Box::into_raw(Box::new(fifo))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_audio_fifo_free(p: *mut AudioFifo) {
    if !p.is_null() {
        // SAFETY: 本库分配的队列由调用者归还一次。
        unsafe { drop(Box::from_raw(p)) }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_audio_fifo_size(p: *const AudioFifo) -> i32 {
    // SAFETY: 只读查询存活队列，不允许同时写入。
    unsafe { p.as_ref() }.map_or(0, AudioFifo::len)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_audio_fifo_space(p: *const AudioFifo) -> i32 {
    // SAFETY: 只读查询存活队列，不允许同时写入。
    unsafe { p.as_ref() }.map_or(0, |f| f.capacity - f.len())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_audio_fifo_realloc(p: *mut AudioFifo, n: i32) -> i32 {
    // SAFETY: 调用方保证队列未释放并独占访问。
    unsafe { p.as_mut() }.map_or(INVALID, |f| f.resize(n))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_audio_fifo_write(p: *mut AudioFifo, data: *const *const u8, n: i32) -> i32 {
    // SAFETY: 当前调用独占队列，源平面在复制期间有效且不与队列重叠。
    let Some(f) = (unsafe { p.as_mut() }) else {
        return INVALID;
    };
    if n == 0 {
        return 0;
    }
    if data.is_null() || n < 0 {
        return INVALID;
    }
    // SAFETY: 声道和平面数来自创建时的格式。
    let src = unsafe { std::slice::from_raw_parts(data, f.planes.len()) };
    if src.iter().any(|p| p.is_null()) {
        return INVALID;
    }
    let Some(total) = n.checked_add(f.len()) else {
        return NO_MEMORY;
    };
    if total > f.capacity {
        let code = f.resize(total.saturating_mul(2));
        if code < 0 {
            return code;
        }
    }
    for (plane, &p) in f.planes.iter_mut().zip(src) {
        // SAFETY: 每个外部输入都至少有 n 个采样，长度受本队列上限约束。
        plane.extend(unsafe { std::slice::from_raw_parts(p, n as usize * f.stride) });
    }
    n
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_audio_fifo_peek_at(
    p: *const AudioFifo,
    data: *const *mut u8,
    n: i32,
    offset: i32,
) -> i32 {
    // SAFETY: read_at 会校验采样范围，外部指针表遵循原接口约定。
    unsafe {
        p.as_ref()
            .filter(|f| offset < f.len())
            .map_or(INVALID, |f| f.read_at(data, n, offset))
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_audio_fifo_peek(p: *const AudioFifo, data: *const *mut u8, n: i32) -> i32 {
    // SAFETY: 同 peek_at，偏移为零。
    unsafe { av_audio_fifo_peek_at(p, data, n, 0) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_audio_fifo_read(p: *mut AudioFifo, data: *const *mut u8, n: i32) -> i32 {
    // SAFETY: 读取时独占队列，外部目标缓冲区由调用者提供。
    let Some(f) = (unsafe { p.as_mut() }) else {
        return INVALID;
    };
    // SAFETY: 输出空间与声道数由调用者保证。
    let copied = unsafe { f.read_at(data, n, 0) };
    if copied > 0 {
        f.discard(copied)
    }
    copied
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_audio_fifo_drain(p: *mut AudioFifo, n: i32) -> i32 {
    // SAFETY: 只允许一个线程修改队列。
    let Some(f) = (unsafe { p.as_mut() }) else {
        return INVALID;
    };
    if n < 0 {
        return INVALID;
    }
    f.discard(n);
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_audio_fifo_reset(p: *mut AudioFifo) {
    // SAFETY: 队列有效，丢弃全部已写入采样。
    unsafe { av_audio_fifo_drain(p, i32::MAX) };
}

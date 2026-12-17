//! 基于同一内存预算的元素环形队列与线程消息队列。
//! 所有偏移以元素为单位，只有通过容量检查后才转换成字节。
use crate::avutil::{av_free, av_malloc, av_realloc};
use std::{
    ffi::c_void,
    ptr::{self, null_mut},
    sync::{Condvar, Mutex},
};
mod container;
mod executor;
mod pools;
type Ptr = *mut c_void;
type Callback = Option<unsafe extern "C" fn(Ptr, Ptr, *mut usize) -> i32>;
fn own<T>(value: T) -> *mut T {
    let p = av_malloc(size_of::<T>()).cast::<T>();
    // SAFETY: 使用 64 字节对齐的存储，分配失败自动析构 value。
    unsafe {
        if !p.is_null() {
            p.write(value)
        }
    }
    p
}
unsafe fn release<T>(pp: *mut *mut T) {
    // SAFETY: 只接受 own 创建的唯一指针，先置空再析构。
    unsafe {
        if !pp.is_null() {
            let p = pp.replace(null_mut());
            if !p.is_null() {
                p.drop_in_place();
                av_free(p.cast());
            }
        }
    }
}
struct Ring {
    data: *mut u8,
    cap: usize,
    width: usize,
    start: usize,
    len: usize,
    limit: usize,
    auto: bool,
}
// SAFETY: 数据分配独占，线程消息队列通过互斥锁串行读写，普通队列由调用方同步。
unsafe impl Send for Ring {}
impl Drop for Ring {
    fn drop(&mut self) {
        // SAFETY: 唯一持有的存储和分配时使用同一分配器。
        unsafe { av_free(self.data.cast()) }
    }
}
impl Ring {
    fn new(cap: usize, width: usize, auto: bool) -> Option<Self> {
        if width == 0 {
            return None;
        }
        let data = if cap == 0 {
            null_mut()
        } else {
            av_malloc(cap.checked_mul(width)?).cast::<u8>()
        };
        if cap > 0 && data.is_null() {
            return None;
        }
        Some(Self {
            data,
            cap,
            width,
            start: 0,
            len: 0,
            limit: (1048576 / width).max(1),
            auto,
        })
    }
    fn grow(&mut self, inc: usize) -> i32 {
        if inc == 0 {
            return 0;
        }
        let Some(cap) = self.cap.checked_add(inc) else {
            return -22;
        };
        let Some(size) = cap.checked_mul(self.width) else {
            return -12;
        };
        // SAFETY: 先保留扩容前的读指针，再将回绕部分向尾部移动，重叠区使用 copy。
        unsafe {
            let data = av_realloc(self.data.cast(), size).cast::<u8>();
            if data.is_null() {
                return -12;
            }
            let wrapped = (self.start + self.len).saturating_sub(self.cap);
            let shift = inc.min(wrapped);
            if shift > 0 {
                ptr::copy_nonoverlapping(data, data.add(self.cap * self.width), shift * self.width);
                ptr::copy(
                    data.add(shift * self.width),
                    data,
                    (wrapped - shift) * self.width,
                );
            }
            self.data = data;
            self.cap = cap;
        }
        0
    }
    fn space(&mut self, n: usize) -> i32 {
        let need = n.saturating_sub(self.cap - self.len);
        if need == 0 {
            return 0;
        }
        let left = self.limit.saturating_sub(self.cap);
        if !self.auto || need > left {
            return -28;
        }
        self.grow(if need < left / 2 { 2 * need } else { left })
    }
    fn drain(&mut self, n: usize) {
        if n <= self.len && self.cap > 0 {
            self.start = (self.start + n) % self.cap;
            self.len -= n
        }
    }
    unsafe fn transfer(
        &self,
        buf: Ptr,
        cb: Callback,
        count: &mut usize,
        offset: usize,
        write: bool,
    ) -> i32 {
        let n = *count;
        *count = 0;
        if !write && (offset > self.len || n > self.len - offset)
            || n > 0 && buf.is_null() && cb.is_none()
        {
            return -22;
        }
        if n == 0 {
            return 0;
        }
        let mut pos = (self.start + offset) % self.cap;
        let mut rc = 0;
        // SAFETY: 每段长度不超过当前环的连续区间。回调返回的数量再次校验。
        unsafe {
            while *count < n {
                let max = (n - *count).min(self.cap - pos);
                let mut len = max;
                let internal = self.data.add(pos * self.width);
                if let Some(callback) = cb {
                    rc = callback(buf, internal.cast(), &mut len);
                    if rc < 0 || len == 0 {
                        break;
                    }
                    if len > max {
                        return -22;
                    }
                } else {
                    let external = buf.cast::<u8>().add(*count * self.width);
                    if write {
                        ptr::copy(external, internal, len * self.width)
                    } else {
                        ptr::copy(internal, external, len * self.width)
                    }
                }
                *count += len;
                pos = (pos + len) % self.cap;
            }
        }
        rc
    }
    unsafe fn write(&mut self, buf: Ptr, cb: Callback, n: &mut usize) -> i32 {
        let r = self.space(*n);
        if r < 0 {
            return r;
        }
        // SAFETY: 已预留 n 个完整元素，部分回调也只提交成功数量。
        let r = unsafe { self.transfer(buf, cb, n, self.len, true) };
        self.len += *n;
        r
    }
    unsafe fn read(&mut self, buf: Ptr, cb: Callback, n: &mut usize) -> i32 {
        // SAFETY: transfer 检查范围并返回实际完成数量。
        let r = unsafe { self.transfer(buf, cb, n, 0, false) };
        self.drain(*n);
        r
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_fifo_alloc2(cap: usize, width: usize, flags: u32) -> *mut Ring {
    Ring::new(cap, width, flags & 1 != 0).map_or(null_mut(), own)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_fifo_freep2(p: *mut *mut Ring) {
    // SAFETY: 释放环形存储和队列本身。
    unsafe { release(p) }
}
macro_rules! fifo_get {
    ($name:ident,$expr:expr) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $name(p: *const Ring) -> usize {
            // SAFETY: 只读查询由调用方保持存活的队列。
            unsafe { p.as_ref().map_or(0, $expr) }
        }
    };
}
fifo_get!(av_fifo_can_write, |r| r.cap - r.len);
fifo_get!(av_fifo_can_read, |r| r.len);
fifo_get!(av_fifo_elem_size, |r| r.width);
#[unsafe(no_mangle)]
unsafe extern "C" fn av_fifo_auto_grow_limit(p: *mut Ring, n: usize) {
    // SAFETY: 由调用者独占修改配置。
    unsafe {
        if let Some(r) = p.as_mut() {
            r.limit = n
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_fifo_grow2(p: *mut Ring, inc: usize) -> i32 {
    // SAFETY: 调用者独占队列，扩容在失败时保留原有数据。
    unsafe { p.as_mut().map_or(-22, |r| r.grow(inc)) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_fifo_drain2(p: *mut Ring, n: usize) {
    // SAFETY: 独占访问，忽略超出队列大小的请求。
    unsafe {
        if let Some(r) = p.as_mut() {
            r.drain(n)
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_fifo_reset2(p: *mut Ring) {
    // SAFETY: 只重置读写下标，不释放已申请的存储。
    unsafe {
        if let Some(r) = p.as_mut() {
            r.len = 0;
            r.start = 0;
        }
    }
}
macro_rules! fifo_io {
    ($simple:ident,$callbacks:ident,$op:ident) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $simple(p: *mut Ring, buf: Ptr, mut n: usize) -> i32 {
            // SAFETY: 调用方提供至少 n 个元素，队列检查可用空间。
            unsafe { p.as_mut().map_or(-22, |r| r.$op(buf, None, &mut n)) }
        }
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $callbacks(
            p: *mut Ring,
            cb: Callback,
            arg: Ptr,
            n: *mut usize,
        ) -> i32 {
            if cb.is_none() || n.is_null() {
                return -22;
            }
            // SAFETY: 回调与上下文在本次同步调用期间有效。
            unsafe { p.as_mut().map_or(-22, |r| r.$op(arg, cb, &mut *n)) }
        }
    };
}
fifo_io!(av_fifo_write, av_fifo_write_from_cb, write);
fifo_io!(av_fifo_read, av_fifo_read_to_cb, read);
#[unsafe(no_mangle)]
unsafe extern "C" fn av_fifo_peek(p: *const Ring, out: Ptr, mut n: usize, off: usize) -> i32 {
    // SAFETY: 只读接口不改变队列位置。
    unsafe {
        p.as_ref()
            .map_or(-22, |r| r.transfer(out, None, &mut n, off, false))
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_fifo_peek_to_cb(
    p: *const Ring,
    cb: Callback,
    arg: Ptr,
    n: *mut usize,
    off: usize,
) -> i32 {
    if cb.is_none() || n.is_null() {
        return -22;
    }
    // SAFETY: 校验偏移和数量后交给回调，不改变读指针。
    unsafe {
        p.as_ref()
            .map_or(-22, |r| r.transfer(arg, cb, &mut *n, off, false))
    }
}

const AGAIN: i32 = if cfg!(target_os = "macos") { -35 } else { -11 };
type Free = Option<unsafe extern "C" fn(Ptr)>;
struct State {
    ring: Ring,
    err_send: i32,
    err_recv: i32,
    free: Free,
}
struct Queue {
    state: Mutex<State>,
    send: Condvar,
    recv: Condvar,
}
impl Queue {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn flush(&self) {
        let mut s = self.lock();
        if let Some(f) = s.free {
            while s.ring.len != 0 {
                // SAFETY: 回调只访问当前有效元素，受互斥锁保护。
                unsafe { f(s.ring.data.add(s.ring.start * s.ring.width).cast()) }
                s.ring.drain(1);
            }
        }
        // 即使没有析构回调，清空操作也必须让阻塞中的生产者继续。
        s.ring.len = 0;
        self.send.notify_all()
    }
}
impl Drop for Queue {
    fn drop(&mut self) {
        self.flush()
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_thread_message_queue_alloc(
    out: *mut *mut Queue,
    cap: u32,
    width: u32,
) -> i32 {
    if out.is_null() || cap == 0 || width == 0 || cap as u64 * width as u64 > i32::MAX as u64 {
        return -22;
    }
    let Some(ring) = Ring::new(cap as usize, width as usize, false) else {
        return -12;
    };
    let p = own(Queue {
        state: Mutex::new(State {
            ring,
            err_send: 0,
            err_recv: 0,
            free: None,
        }),
        send: Condvar::new(),
        recv: Condvar::new(),
    });
    if p.is_null() {
        return -12;
    }
    // SAFETY: 只有完整初始化后才对调用者可见。
    unsafe { *out = p }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_thread_message_queue_free(p: *mut *mut Queue) {
    // SAFETY: 调用者须先终止所有生产者和消费者，再释放队列。
    unsafe { release(p) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_thread_message_queue_nb_elems(p: *const Queue) -> i32 {
    // SAFETY: 上层保持队列存活，读写共用同一互斥锁。
    unsafe { p.as_ref().map_or(-22, |q| q.lock().ring.len as i32) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_thread_message_queue_set_free_func(p: *const Queue, f: Free) {
    // SAFETY: 回调在清空和释放完成前有效。
    unsafe {
        if let Some(q) = p.as_ref() {
            q.lock().free = f
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_thread_message_flush(p: *const Queue) {
    // SAFETY: 队列的内部锁保护所有元素和回调。
    unsafe {
        if let Some(q) = p.as_ref() {
            q.flush()
        }
    }
}
macro_rules! set_error {
    ($name:ident,$field:ident,$cv:ident) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $name(p: *const Queue, err: i32) {
            // SAFETY: 在锁内修改停止条件，再唤醒所有对应等待者。
            unsafe {
                if let Some(q) = p.as_ref() {
                    q.lock().$field = err;
                    q.$cv.notify_all()
                }
            }
        }
    };
}
set_error!(av_thread_message_queue_set_err_send, err_send, send);
set_error!(av_thread_message_queue_set_err_recv, err_recv, recv);
#[unsafe(no_mangle)]
unsafe extern "C" fn av_thread_message_queue_send(p: *const Queue, msg: Ptr, flags: u32) -> i32 {
    if msg.is_null() {
        return -22;
    }
    // SAFETY: 等待期间队列仍由调用者持有。
    let Some(q) = (unsafe { p.as_ref() }) else {
        return -22;
    };
    let mut s = q.lock();
    while s.err_send == 0 && s.ring.len == s.ring.cap {
        if flags & 1 != 0 {
            return AGAIN;
        }
        s = q.send.wait(s).unwrap_or_else(|e| e.into_inner())
    }
    if s.err_send != 0 {
        return s.err_send;
    }
    // SAFETY: 队列有空位，msg 包含一个完整元素。
    let v = unsafe { s.ring.write(msg, None, &mut 1) };
    q.recv.notify_one();
    v
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_thread_message_queue_recv(p: *const Queue, msg: Ptr, flags: u32) -> i32 {
    if msg.is_null() {
        return -22;
    }
    // SAFETY: 等待期间队列仍由调用者持有。
    let Some(q) = (unsafe { p.as_ref() }) else {
        return -22;
    };
    let mut s = q.lock();
    while s.err_recv == 0 && s.ring.len == 0 {
        if flags & 1 != 0 {
            return AGAIN;
        }
        s = q.recv.wait(s).unwrap_or_else(|e| e.into_inner())
    }
    if s.ring.len == 0 {
        return s.err_recv;
    }
    // SAFETY: msg 可写入一个元素，已有消息总是先于接收错误返回。
    let v = unsafe { s.ring.read(msg, None, &mut 1) };
    q.send.notify_one();
    v
}

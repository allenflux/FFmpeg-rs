//! 可复用对象队列，数据包和帧共用同一套引用转移及失败回收逻辑。
use super::super::{
    av_packet_alloc, av_packet_free, av_packet_move_ref, av_packet_ref, av_packet_unref,
    decoder::{av_frame_alloc, av_frame_free, av_frame_move_ref, av_frame_ref, av_frame_unref},
};
use super::*;
type Alloc = unsafe extern "C" fn(Ptr) -> Ptr;
type Cleanup = unsafe extern "C" fn(Ptr, Ptr);
type Transfer = unsafe extern "C" fn(Ptr, Ptr, Ptr, u32) -> i32;
struct Containers {
    arg: Ptr,
    alloc: Alloc,
    reset: Cleanup,
    free: Cleanup,
    transfer: Transfer,
    queue: Ring,
    spare: Vec<Ptr>,
}
impl Containers {
    fn take(&mut self) -> Option<Ptr> {
        let mut v: Ptr = null_mut();
        // SAFETY: 元素宽度固定为指针大小，出队后对象由调用者独占。
        (unsafe { self.queue.read(ptr::addr_of_mut!(v).cast(), None, &mut 1) } == 0).then_some(v)
    }
    fn recycle(&mut self, v: Ptr) {
        // SAFETY: 对象来自指定分配回调，重置后可以缓存或直接销毁。
        unsafe {
            (self.reset)(self.arg, v);
            if self.spare.try_reserve(1).is_ok() {
                self.spare.push(v)
            } else {
                (self.free)(self.arg, v)
            }
        }
    }
}
impl Drop for Containers {
    fn drop(&mut self) {
        while let Some(v) = self.take() {
            self.recycle(v)
        }
        for v in self.spare.drain(..) {
            // SAFETY: 缓存中的空闲对象只由本队列持有。
            unsafe { (self.free)(self.arg, v) }
        }
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_container_fifo_alloc(
    arg: Ptr,
    alloc: Option<Alloc>,
    reset: Option<Cleanup>,
    free: Option<Cleanup>,
    transfer: Option<Transfer>,
    _flags: u32,
) -> *mut Containers {
    let (Some(alloc), Some(reset), Some(free), Some(transfer), Some(queue)) = (
        alloc,
        reset,
        free,
        transfer,
        Ring::new(1, size_of::<Ptr>(), true),
    ) else {
        return null_mut();
    };
    own(Containers {
        arg,
        alloc,
        reset,
        free,
        transfer,
        queue,
        spare: Vec::new(),
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_container_fifo_free(p: *mut *mut Containers) {
    // SAFETY: 析构时依次释放排队与空闲对象。
    unsafe { release(p) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_container_fifo_write(p: *mut Containers, obj: Ptr, flags: u32) -> i32 {
    if obj.is_null() {
        return -22;
    }
    // SAFETY: 保证先有队列容量再移动对象，回调失败时归还空容器。
    unsafe {
        let Some(c) = p.as_mut() else { return -22 };
        let rc = c.queue.space(1);
        if rc < 0 {
            return rc;
        }
        let mut dst = c.spare.pop().unwrap_or_else(|| (c.alloc)(c.arg));
        if dst.is_null() {
            return -12;
        }
        let rc = (c.transfer)(c.arg, dst, obj, flags);
        if rc < 0 {
            c.recycle(dst);
            return rc;
        }
        c.queue.write(ptr::addr_of_mut!(dst).cast(), None, &mut 1)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_container_fifo_read(p: *mut Containers, dst: Ptr, flags: u32) -> i32 {
    if dst.is_null() {
        return -22;
    }
    // SAFETY: 仅向初始化过的空容器转移对象，每次出队后重置来源。
    unsafe {
        let Some(c) = p.as_mut() else { return -22 };
        let Some(src) = c.take() else { return -22 };
        let rc = (c.transfer)(c.arg, dst, src, flags);
        c.recycle(src);
        rc
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_container_fifo_can_read(p: *const Containers) -> usize {
    // SAFETY: 只读当前对象数量。
    unsafe { p.as_ref().map_or(0, |c| c.queue.len) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_container_fifo_peek(
    p: *const Containers,
    out: *mut Ptr,
    off: usize,
) -> i32 {
    // SAFETY: 借用队列对象，出队前有效，不改变计数。
    unsafe {
        p.as_ref().map_or(-22, |c| {
            c.queue.transfer(out.cast(), None, &mut 1, off, false)
        })
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_container_fifo_drain(p: *mut Containers, n: usize) {
    // SAFETY: 只操作队列内已有的对象。
    unsafe {
        if let Some(c) = p.as_mut() {
            for _ in 0..n.min(c.queue.len) {
                if let Some(v) = c.take() {
                    c.recycle(v)
                }
            }
        }
    }
}
macro_rules! media_queue {
    ($name:ident,$alloc:ident,$reset:ident,$free:ident,$reference:ident,$move:ident) => {
        #[unsafe(no_mangle)]
        extern "C" fn $name(_flags: u32) -> *mut Containers {
            unsafe extern "C" fn alloc(_: Ptr) -> Ptr {
                $alloc().cast()
            }
            unsafe extern "C" fn reset(_: Ptr, v: Ptr) {
                // SAFETY: 本队列只存放指定媒体类型。
                unsafe { $reset(v.cast()) }
            }
            unsafe extern "C" fn free(_: Ptr, v: Ptr) {
                // SAFETY: 对应类型的释放函数接收独占指针槽。
                unsafe { $free(&mut v.cast()) }
            }
            unsafe extern "C" fn transfer(_: Ptr, dst: Ptr, src: Ptr, flags: u32) -> i32 {
                // SAFETY: 空目标与已初始化源由队列或上层分别持有。
                unsafe {
                    if flags & 1 != 0 {
                        $reference(dst.cast(), src.cast())
                    } else {
                        $move(dst.cast(), src.cast());
                        0
                    }
                }
            }
            av_container_fifo_alloc(
                null_mut(),
                Some(alloc),
                Some(reset),
                Some(free),
                Some(transfer),
                0,
            )
        }
    };
}
media_queue!(
    av_container_fifo_alloc_avpacket,
    av_packet_alloc,
    av_packet_unref,
    av_packet_free,
    av_packet_ref,
    av_packet_move_ref
);
media_queue!(
    av_container_fifo_alloc_avframe,
    av_frame_alloc,
    av_frame_unref,
    av_frame_free,
    av_frame_ref,
    av_frame_move_ref
);

//! 缓冲池和引用结构。关闭时先拆出空闲链表，再于锁外释放。
//! 借出的对象持有池控制块，最后一次归还完成后才调用上层的池析构函数。
use super::super::{
    BufferRef, av_buffer_alloc, av_buffer_create, av_buffer_get_opaque, av_buffer_unref,
};
use super::*;
use crate::avutil::av_mallocz;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
type Dispose = Option<unsafe extern "C" fn(Ptr)>;
type Cleanup = Option<unsafe extern "C" fn(Ptr, Ptr)>;
type Init = Option<unsafe extern "C" fn(Ptr, Ptr) -> i32>;
struct Cache<T> {
    idle: Mutex<Option<Vec<T>>>,
    arg: Ptr,
    dispose: Dispose,
}
impl<T> Cache<T> {
    fn new(arg: Ptr, dispose: Dispose) -> Self {
        Self {
            idle: Mutex::new(Some(Vec::new())),
            arg,
            dispose,
        }
    }
    fn pop(&self) -> Option<T> {
        self.idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()?
            .pop()
    }
    fn put(&self, item: T) {
        let mut guard = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(items) = guard.as_mut()
            && items.try_reserve(1).is_ok()
        {
            items.push(item)
        }
    }
    fn close(&self) {
        let idle = self.idle.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(idle)
    }
}
impl<T> Drop for Cache<T> {
    fn drop(&mut self) {
        self.close();
        // SAFETY: 引用计数降至零后才释放上层提供的上下文。
        unsafe {
            if let Some(f) = self.dispose {
                f(self.arg)
            }
        }
    }
}
struct Original(*mut BufferRef);
impl Drop for Original {
    fn drop(&mut self) {
        // SAFETY: 池内部独占原始引用，保留原分配器及 opaque。
        unsafe { av_buffer_unref(&mut self.0) }
    }
}
type Alloc = Option<unsafe extern "C" fn(usize) -> *mut BufferRef>;
type Alloc2 = Option<unsafe extern "C" fn(Ptr, usize) -> *mut BufferRef>;
struct BufferPool {
    size: usize,
    alloc: Alloc,
    alloc2: Alloc2,
    cache: Cache<Original>,
}
// SAFETY: 自定义分配回调需要按原接口允许跨线程调用，空闲列表由锁保护。
unsafe impl Send for BufferPool {}
// SAFETY: 分配配置不可变，空闲引用只会被一个线程取出。
unsafe impl Sync for BufferPool {}
struct Lease {
    pool: Arc<BufferPool>,
    original: Original,
}
#[unsafe(no_mangle)]
extern "C" fn av_buffer_pool_init(size: usize, alloc: Alloc) -> *mut Arc<BufferPool> {
    own(Arc::new(BufferPool {
        size,
        alloc,
        alloc2: None,
        cache: Cache::new(null_mut(), None),
    }))
}
#[unsafe(no_mangle)]
extern "C" fn av_buffer_pool_init2(
    size: usize,
    arg: Ptr,
    alloc2: Alloc2,
    dispose: Dispose,
) -> *mut Arc<BufferPool> {
    own(Arc::new(BufferPool {
        size,
        alloc: None,
        alloc2,
        cache: Cache::new(arg, dispose),
    }))
}
unsafe extern "C" fn give_back(arg: Ptr, _data: *mut u8) {
    // SAFETY: 最后一个 AVBufferRef 销毁时恰好执行一次，取回借出记录的所有权。
    unsafe {
        let p = arg.cast::<Lease>();
        let lease = p.read();
        av_free(arg);
        lease.pool.cache.put(lease.original);
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffer_pool_get(p: *const Arc<BufferPool>) -> *mut BufferRef {
    // SAFETY: 调用者在取出期间保留池句柄，成功后由借出记录延长池的寿命。
    unsafe {
        let Some(pool) = p.as_ref() else {
            return null_mut();
        };
        let original = if let Some(item) = pool.cache.pop() {
            item
        } else {
            let raw = if let Some(f) = pool.alloc2 {
                f(pool.cache.arg, pool.size)
            } else if let Some(f) = pool.alloc {
                f(pool.size)
            } else {
                av_buffer_alloc(pool.size)
            };
            if raw.is_null() {
                return null_mut();
            }
            Original(raw)
        };
        let b = &*original.0;
        let (data, size) = (b.data, b.size);
        let lease = own(Lease {
            pool: pool.clone(),
            original,
        });
        if lease.is_null() {
            return null_mut();
        }
        let out = av_buffer_create(data, size, Some(give_back), lease.cast(), 0);
        if out.is_null() {
            give_back(lease.cast(), data)
        }
        out
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffer_pool_buffer_get_opaque(buf: *const BufferRef) -> Ptr {
    // SAFETY: 参数须为池返回的有效引用，内部引用在整个借用期保持不变。
    unsafe {
        if buf.is_null() || (*buf).buffer.is_null() {
            return null_mut();
        }
        let b = &*(*buf).buffer;
        if !b.release.is_some_and(|f| {
            std::ptr::fn_addr_eq(f, give_back as unsafe extern "C" fn(Ptr, *mut u8))
        }) {
            return null_mut();
        }
        let l = &*b.opaque.cast::<Lease>();
        av_buffer_get_opaque(l.original.0)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffer_pool_uninit(p: *mut *mut Arc<BufferPool>) {
    // SAFETY: 调用者不再启动新的取用操作，已经借出的引用可以继续存活。
    unsafe {
        if !p.is_null() && !(*p).is_null() {
            let mut pool = p.replace(null_mut());
            Arc::as_ref(&*pool).cache.close();
            release(&mut pool)
        }
    }
}
#[repr(align(64))]
struct Head {
    refs: AtomicUsize,
    arg: Ptr,
    cleanup: Cleanup,
    pool: Option<Arc<RefPool>>,
}
struct Idle {
    header: *mut Head,
}
impl Drop for Idle {
    fn drop(&mut self) {
        // SAFETY: 空闲对象没有使用者，析构回调仅在真正释放时调用。
        unsafe {
            let h = self.header;
            if let Some(f) = (*h).cleanup {
                f((*h).arg, h.add(1).cast())
            }
            h.drop_in_place();
            av_free(h.cast())
        }
    }
}
struct RefPool {
    cache: Cache<Idle>,
    size: usize,
    flags: u32,
    init: Init,
    reset: Cleanup,
    free: Cleanup,
}
// SAFETY: 对象缓存由锁独占，回调与 opaque 的跨线程有效性由池的创建者保证。
unsafe impl Send for RefPool {}
// SAFETY: 除空闲列表外字段均只读，引用计数独立于用户存储。
unsafe impl Sync for RefPool {}
#[unsafe(no_mangle)]
extern "C" fn av_refstruct_alloc_ext_c(size: usize, flags: u32, arg: Ptr, cleanup: Cleanup) -> Ptr {
    let Some(n) = size.checked_add(size_of::<Head>()) else {
        return null_mut();
    };
    let h = if flags & 1 == 0 {
        av_mallocz(n)
    } else {
        av_malloc(n)
    }
    .cast::<Head>();
    if h.is_null() {
        return null_mut();
    }
    // SAFETY: 分配器满足 64 字节对齐，用户数据位于完整头部之后。
    unsafe {
        h.write(Head {
            refs: AtomicUsize::new(1),
            arg,
            cleanup,
            pool: None,
        });
        h.add(1).cast()
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_refstruct_ref(p: Ptr) -> Ptr {
    if p.is_null() {
        return null_mut();
    }
    // SAFETY: 调用者持有一个有效引用，在加计数期间头部不能销毁。
    unsafe {
        (*p.cast::<Head>().sub(1))
            .refs
            .fetch_add(1, Ordering::Relaxed);
    }
    p
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_refstruct_ref_c(p: Ptr) -> Ptr {
    // SAFETY: 只修改头部计数，不修改只读用户数据。
    unsafe { av_refstruct_ref(p) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_refstruct_exclusive(p: Ptr) -> i32 {
    // SAFETY: 非空指针必须来自本模块的引用分配器。
    unsafe {
        i32::from(!p.is_null() && (*p.cast::<Head>().sub(1)).refs.load(Ordering::Acquire) == 1)
    }
}
#[unsafe(no_mangle)]
pub(in crate::avformat) unsafe extern "C" fn av_refstruct_unref(slot: *mut Ptr) {
    if slot.is_null() {
        return;
    }
    // SAFETY: 先清空指针槽。只有计数从 1 降至 0 的线程才能重置或销毁。
    unsafe {
        let p = slot.replace(null_mut());
        if p.is_null() {
            return;
        }
        let h = p.cast::<Head>().sub(1);
        if (*h).refs.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        let idle = Idle { header: h };
        if let Some(pool) = (*h).pool.take() {
            if let Some(f) = pool.reset {
                f(pool.cache.arg, p)
            }
            pool.cache.put(idle)
        }
    }
}
#[unsafe(no_mangle)]
pub(in crate::avformat) unsafe extern "C" fn av_refstruct_replace(slot: *mut Ptr, p: Ptr) {
    // SAFETY: 先引用新对象再放弃旧对象，自替换保持不变。
    unsafe {
        if !slot.is_null() && *slot != p {
            let mut old = slot.replace(av_refstruct_ref(p));
            av_refstruct_unref(&mut old)
        }
    }
}
unsafe extern "C" fn close_pool(_: Ptr, obj: Ptr) {
    // SAFETY: 池句柄也是引用对象，最后一个句柄才会关闭缓存。
    unsafe {
        let p = obj.cast::<Arc<RefPool>>();
        Arc::as_ref(&*p).cache.close();
        p.drop_in_place()
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_refstruct_pool_alloc_ext_c(
    size: usize,
    flags: u32,
    arg: Ptr,
    init: Init,
    reset: Cleanup,
    free: Cleanup,
    dispose: Dispose,
) -> *mut Arc<RefPool> {
    let p = av_refstruct_alloc_ext_c(size_of::<Arc<RefPool>>(), 1, null_mut(), Some(close_pool))
        .cast::<Arc<RefPool>>();
    // SAFETY: 为池句柄分配的空间对应一个独立 Arc，回调负责析构。
    unsafe {
        if !p.is_null() {
            p.write(Arc::new(RefPool {
                size,
                flags,
                cache: Cache::new(arg, dispose),
                init,
                reset,
                free,
            }))
        }
    }
    p
}
#[unsafe(no_mangle)]
extern "C" fn av_refstruct_pool_alloc(size: usize, flags: u32) -> *mut Arc<RefPool> {
    av_refstruct_pool_alloc_ext_c(size, flags, null_mut(), None, None, None, None)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_refstruct_pool_get(p: *const Arc<RefPool>) -> Ptr {
    // SAFETY: 空闲对象由锁保证唯一取出，新对象先初始化，再向上层发布。
    unsafe {
        let Some(pool) = p.as_ref() else {
            return null_mut();
        };
        let arg = pool.cache.arg;
        let h = if let Some(entry) = pool.cache.pop() {
            let h = std::mem::ManuallyDrop::new(entry).header;
            (*h).refs.store(1, Ordering::Relaxed);
            h
        } else {
            let obj = av_refstruct_alloc_ext_c(pool.size, pool.flags, arg, pool.free);
            if obj.is_null() {
                return null_mut();
            }
            let h = obj.cast::<Head>().sub(1);
            if let Some(init) = pool.init
                && init(arg, obj) < 0
            {
                if pool.flags & (1 << 16) != 0
                    && let Some(f) = pool.reset
                {
                    f(arg, obj)
                }
                if pool.flags & (1 << 17) == 0 {
                    (*h).cleanup = None
                }
                drop(Idle { header: h });
                return null_mut();
            }
            h
        };
        (*h).pool = Some(pool.clone());
        let obj = h.add(1).cast::<u8>();
        if pool.flags & (1 << 18) != 0 {
            ptr::write_bytes(obj, 0, pool.size)
        }
        obj.cast()
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later
// 原实现 libavutil/mem.c，Copyright (c) 2002 Fabrice Bellard
//! FFmpeg 内存接口。前置头和对齐填充也计入总预算，所有导出函数共用同一份计数。
//! 指针必须由同一份库分配和释放，不可与系统 malloc 或其他版本的 av_free 混用。

use std::alloc::{Layout, alloc, alloc_zeroed, dealloc, realloc};
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::ptr::{self, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

// Linux、macOS 和 Windows 上对应 AVERROR(ENOMEM)、AVERROR(EINVAL)。
const ENOMEM: c_int = -12;
const EINVAL: c_int = -22;
static MAX_ALLOC: AtomicUsize = AtomicUsize::new(c_int::MAX as usize);
static USED: AtomicUsize = AtomicUsize::new(0);

// 64 字节对齐满足 FFmpeg 的 SIMD 对齐要求。头部占一个完整的对齐单元。
#[repr(align(64))]
struct Header(Layout);

fn layout_for(size: usize) -> Option<Layout> {
    // 零长度也提供可正常释放的独立指针。
    let bytes = size_of::<Header>().checked_add(size.max(1))?;
    Some(
        Layout::from_size_align(bytes, align_of::<Header>())
            .ok()?
            .pad_to_align(),
    )
}

fn reserve(used: &AtomicUsize, amount: usize, limit: usize) -> bool {
    // 检查与预留必须作为一个原子操作完成，避免并发申请同时通过检查。
    let mut before = used.load(Relaxed);
    loop {
        let Some(after) = before.checked_add(amount).filter(|&n| n <= limit) else {
            return false;
        };
        match used.compare_exchange_weak(before, after, Relaxed, Relaxed) {
            Ok(_) => return true,
            Err(actual) => before = actual,
        }
    }
}

/// 新分配和扩缩容共用一个事务，失败时保留旧块并撤销本次预留。
unsafe fn resize(old: *mut c_void, size: usize, zero: bool, limit: usize) -> *mut c_void {
    if size > max_alloc() {
        return null_mut();
    }
    let Some(layout) = layout_for(size) else {
        return null_mut();
    };
    let previous = if old.is_null() {
        None
    } else {
        // SAFETY: 调用方独占本模块分配的有效数据指针，其前方恰有一个 Header。
        let header = unsafe { old.cast::<Header>().sub(1) };
        // SAFETY: 分配时写入了布局，释放或重新分配前不会更改。
        let old_layout = unsafe { (*header).0 };
        if layout == old_layout {
            return old;
        }
        Some((header, old_layout))
    };
    // realloc 搬迁时新旧内存可能同时存在，先为整个新块预留，而非只计差值。
    if !reserve(&USED, layout.size(), limit) {
        return null_mut();
    }
    // SAFETY: 布局非零且合法，扩缩容时传入原地址和原布局，新旧对齐要求相同。
    let base = unsafe {
        match previous {
            Some((header, before)) => realloc(header.cast(), before, layout.size()),
            None if zero => alloc_zeroed(layout),
            None => alloc(layout),
        }
    };
    if base.is_null() {
        USED.fetch_sub(layout.size(), Relaxed);
        return null_mut();
    }
    if let Some((_, before)) = previous {
        USED.fetch_sub(before.size(), Relaxed);
    }
    // SAFETY: 新块已按 Header 对齐，并为头部及至少一个数据字节预留空间。
    unsafe {
        let header = base.cast::<Header>();
        header.write(Header(layout));
        header.add(1).cast()
    }
}

thread_local! {
    static CLI_CAP: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
}

/// 嵌入式调用命令行入口时，不改变宿主设置的进程级 av_max_alloc 上限。
/// 即使解析器或解码器在中途出错，离开调用栈时也恢复先前的限制。
pub(crate) fn with_alloc_limit<T>(cap: Option<usize>, work: impl FnOnce() -> T) -> T {
    struct Reset(usize);
    impl Drop for Reset {
        fn drop(&mut self) {
            CLI_CAP.set(self.0);
        }
    }
    let _reset = Reset(CLI_CAP.get());
    if let Some(cap) = cap {
        CLI_CAP.set(cap.min(CLI_CAP.get()));
    }
    work()
}

pub(crate) fn max_alloc() -> usize {
    MAX_ALLOC.load(Relaxed).min(CLI_CAP.get())
}

#[unsafe(no_mangle)]
pub extern "C" fn av_max_alloc(max: usize) {
    // 只改每次请求的上限，不能绕过进程内的总预算。
    MAX_ALLOC.store(max, Relaxed);
}

#[unsafe(no_mangle)]
pub extern "C" fn av_malloc(size: usize) -> *mut c_void {
    // SAFETY: 传入空指针表示创建独立的新块。
    unsafe {
        resize(
            null_mut(),
            size.max(1),
            false,
            crate::limits::memory_bytes(),
        )
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn av_mallocz(size: usize) -> *mut c_void {
    // SAFETY: 仅对新分配的块请求清零。
    unsafe { resize(null_mut(), size.max(1), true, crate::limits::memory_bytes()) }
}

#[unsafe(no_mangle)]
pub extern "C" fn av_malloc_array(count: usize, size: usize) -> *mut c_void {
    count.checked_mul(size).map_or(null_mut(), |n| av_malloc(n))
}

#[unsafe(no_mangle)]
pub extern "C" fn av_calloc(count: usize, size: usize) -> *mut c_void {
    count
        .checked_mul(size)
        .map_or(null_mut(), |n| av_mallocz(n))
}

/// # Safety
/// p 必须为空或为本模块分配且尚未释放的独占块。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_free(p: *mut c_void) {
    if p.is_null() {
        return;
    }
    // SAFETY: p 指向头部之后的数据区，按原布局释放一次后不再访问。
    let bytes = unsafe {
        let header = p.cast::<Header>().sub(1);
        let layout = (*header).0;
        dealloc(header.cast(), layout);
        layout.size()
    };
    USED.fetch_sub(bytes, Relaxed);
}

/// # Safety
/// slot 指向可读写的指针变量，其值满足 av_free 的要求。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_freep(slot: *mut c_void) {
    if !slot.is_null() {
        // SAFETY: 按原 C 接口的 memcpy 语义读写，不要求指针变量自然对齐。
        unsafe {
            let slot = slot.cast::<*mut c_void>();
            let old = slot.read_unaligned();
            slot.write_unaligned(null_mut());
            av_free(old);
        }
    }
}

/// # Safety
/// p 必须符合 av_free 要求。分配失败时旧指针仍有效，成功时只能使用返回值。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_realloc(p: *mut c_void, size: usize) -> *mut c_void {
    // SAFETY: 调用方移交原块的独占权，零字节请求也会得到可释放的块。
    unsafe { resize(p, size, false, crate::limits::memory_bytes()) }
}

/// # Safety
/// p 必须符合 av_realloc 要求，乘法溢出时旧指针仍有效。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_realloc_array(
    p: *mut c_void,
    count: usize,
    size: usize,
) -> *mut c_void {
    let Some(bytes) = count.checked_mul(size) else {
        return null_mut();
    };
    // SAFETY: 原指针符合 av_realloc 的约定。
    unsafe { av_realloc(p, bytes) }
}

/// # Safety
/// p 必须符合 av_realloc 要求，失败时本函数会释放旧块。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_realloc_f(p: *mut c_void, count: usize, size: usize) -> *mut c_void {
    // SAFETY: 分配失败时原块仍有效，此处代调用方释放。
    unsafe {
        let result = av_realloc_array(p, count, size);
        if result.is_null() {
            av_free(p);
        }
        result
    }
}

/// # Safety
/// slot 必须符合 av_freep 的要求，且独立于待调整的块。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_reallocp_array(slot: *mut c_void, count: usize, size: usize) -> c_int {
    if slot.is_null() {
        return EINVAL;
    }
    // SAFETY: 读取旧指针后由 av_realloc_f 接管，失败时也写回空指针。
    let result = unsafe {
        let slot = slot.cast::<*mut c_void>();
        let result = av_realloc_f(slot.read_unaligned(), count, size);
        slot.write_unaligned(result);
        result
    };
    if result.is_null() && count != 0 && size != 0 {
        ENOMEM
    } else {
        0
    }
}

/// # Safety
/// slot 必须符合 av_reallocp_array 的要求。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_reallocp(slot: *mut c_void, size: usize) -> c_int {
    // SAFETY: 原调用方提供可写的独占指针变量。只有非数组版本在零长度时直接释放。
    unsafe {
        if size == 0 {
            av_freep(slot);
            0
        } else {
            av_reallocp_array(slot, 1, size)
        }
    }
}

fn growth(min: usize) -> Option<usize> {
    // 与 FFmpeg 一致，额外预留 1/16 加 32 字节，容量字段最多 32 位。
    let max = max_alloc().min(c_uint::MAX as usize);
    if min > max {
        return None;
    }
    let preferred = min.checked_add(min / 16 + 32).unwrap_or(min);
    Some(preferred.min(max))
}

/// # Safety
/// p 符合 av_realloc 要求，capacity 独立可写并记录实际可用容量。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_fast_realloc(
    p: *mut c_void,
    capacity: *mut c_uint,
    min: usize,
) -> *mut c_void {
    // SAFETY: 调用方独占容量变量，且该变量独立于缓冲区。
    let Some(capacity) = (unsafe { capacity.as_mut() }) else {
        return null_mut();
    };
    if min <= *capacity as usize {
        return p;
    }
    *capacity = 0;
    let Some(bytes) = growth(min) else {
        return null_mut();
    };
    // SAFETY: 与 av_realloc 一样，出错时仍由调用方负责释放旧指针。
    let result = unsafe { av_realloc(p, bytes) };
    if !result.is_null() {
        *capacity = bytes as c_uint;
    }
    result
}

unsafe fn fast_malloc(slot: *mut c_void, capacity: *mut c_uint, min: usize, zero: bool) {
    // SAFETY: 容量变量可独立读写，与指针变量及缓冲区不重叠。
    let Some(capacity) = (unsafe { capacity.as_mut() }) else {
        return;
    };
    if slot.is_null() || min <= *capacity as usize {
        return;
    }
    // SAFETY: 无需保留旧内容，先释放以便立即归还预算。
    unsafe { av_freep(slot) };
    *capacity = 0;
    let Some(bytes) = growth(min) else {
        return;
    };
    let result = if zero {
        av_mallocz(bytes)
    } else {
        av_malloc(bytes)
    };
    if !result.is_null() {
        // SAFETY: 调用方的指针变量在释放原缓冲区后仍可写。
        unsafe { slot.cast::<*mut c_void>().write_unaligned(result) };
        *capacity = bytes as c_uint;
    }
}

/// # Safety
/// slot 符合 av_freep 要求，capacity 独立可写并记录实际可用容量。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_fast_malloc(slot: *mut c_void, capacity: *mut c_uint, min: usize) {
    // SAFETY: 原样传递独占的指针及容量变量。
    unsafe { fast_malloc(slot, capacity, min, false) };
}

/// # Safety
/// 与 av_fast_malloc 相同，复用已有空间时保留原内容。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_fast_mallocz(slot: *mut c_void, capacity: *mut c_uint, min: usize) {
    // SAFETY: 原样传递独占的指针及容量变量。
    unsafe { fast_malloc(slot, capacity, min, true) };
}

/// # Safety
/// src 为空或至少可读取 size 字节。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_memdup(src: *const c_void, size: usize) -> *mut c_void {
    if src.is_null() {
        return null_mut();
    }
    let dst = av_malloc(size);
    if !dst.is_null() {
        // SAFETY: 新块独立于源数据，二者都至少有 size 个字节。
        unsafe { ptr::copy_nonoverlapping(src.cast::<u8>(), dst.cast::<u8>(), size) };
    }
    dst
}

/// # Safety
/// src 为空或可读取到首个零字节，若无零字节则至少可读取 len 字节。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_strndup(src: *const c_char, len: usize) -> *mut c_char {
    if src.is_null() {
        return null_mut();
    }
    let mut n = 0;
    // SAFETY: 首个零字节或长度上限处停止，避免对短字符串构造越界切片。
    while n < len && unsafe { src.add(n).read() } != 0 {
        n += 1;
    }
    let Some(bytes) = n.checked_add(1) else {
        return null_mut();
    };
    let dst = av_malloc(bytes).cast::<c_char>();
    if !dst.is_null() {
        // SAFETY: 新块多分配了结尾零字节，源数据的前 n 字节已验证可读。
        unsafe {
            ptr::copy_nonoverlapping(src, dst, n);
            dst.add(n).write(0);
        }
    }
    dst
}

/// # Safety
/// src 为空或指向以零字节结尾的 C 字符串。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_strdup(src: *const c_char) -> *mut c_char {
    // SAFETY: 字符串以零结尾时无需另设长度上限。
    unsafe { av_strndup(src, usize::MAX) }
}

/// # Safety
/// dst 前至少 back 字节可读，从 dst 起至少 count 字节可写，均在同一缓冲区内。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_memcpy_backptr(dst: *mut u8, back: c_int, count: c_int) {
    if dst.is_null() || back <= 0 || count <= 0 {
        return;
    }
    let (back, count) = (back as usize, count as usize);
    // SAFETY: 每轮只从已初始化的前缀复制，限制长度使本轮源区和目标区不重叠。
    unsafe {
        let src = dst.sub(back);
        let mut copied = 0;
        while copied < count {
            let n = (back + copied).min(count - copied);
            ptr::copy_nonoverlapping(src, dst.add(copied), n);
            copied += n;
        }
    }
}

// 复用原来的倍增容量规则，分配失败时保留旧数组，由调用方决定是否释放。
unsafe fn append(slot: *mut c_void, count: *mut c_int, size: usize, src: *const u8) -> *mut c_void {
    if slot.is_null() || count.is_null() || size == 0 {
        return null_mut();
    }
    // SAFETY: 调用方独占数组指针变量和计数，两者不在数组本身的存储区内。
    let (mut base, len) = unsafe { (slot.cast::<*mut c_void>().read_unaligned(), count.read()) };
    if len < 0 || (len > 0 && base.is_null()) {
        return null_mut();
    }
    let len = len as usize;
    let capacity = if len == 0 || len.is_power_of_two() {
        (len * 2).max(1)
    } else {
        len + 1
    };
    if capacity > c_int::MAX as usize / size {
        return null_mut();
    }
    if len == 0 || len.is_power_of_two() {
        // SAFETY: 数组独占，扩容容量及乘积已经过检查。
        base = unsafe { av_realloc(base, capacity * size) };
        if base.is_null() {
            return null_mut();
        }
        // SAFETY: 旧数组已经由 av_realloc 接管，写回新的基址。
        unsafe { slot.cast::<*mut c_void>().write_unaligned(base) };
    }

    // SAFETY: 扩容或复用后，数组末尾至少有一个空元素，源元素与数组不重叠。
    unsafe {
        let added = base.cast::<u8>().add(len * size);
        if !src.is_null() {
            ptr::copy_nonoverlapping(src, added, size);
        }
        count.write((len + 1) as c_int);
        added.cast()
    }
}

/// # Safety
/// slot 和 count 是独立可写的指针及计数变量，初始为空和零，之后由本接口维护。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_dynarray_add_nofree(
    slot: *mut c_void,
    count: *mut c_int,
    elem: *mut c_void,
) -> c_int {
    // SAFETY: 只复制指针值，不解引用 elem。局部指针变量独立于数组。
    let added = unsafe {
        append(
            slot,
            count,
            size_of::<*mut c_void>(),
            (&raw const elem).cast(),
        )
    };
    if added.is_null() { ENOMEM } else { 0 }
}

/// # Safety
/// 与 av_dynarray_add_nofree 相同，失败时释放数组，但不释放元素指向的对象。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_dynarray_add(slot: *mut c_void, count: *mut c_int, elem: *mut c_void) {
    // SAFETY: 两个变量都由调用方独占，失败后旧数组仍可释放。
    unsafe {
        if av_dynarray_add_nofree(slot, count, elem) < 0 && !count.is_null() {
            av_freep(slot);
            count.write(0);
        }
    }
}

/// # Safety
/// 数组初始为空，count 初始为零，元素大小保持不变。src 为空，或指向独立的 size 字节。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_dynarray2_add(
    slot: *mut *mut c_void,
    count: *mut c_int,
    size: usize,
    src: *const u8,
) -> *mut c_void {
    // SAFETY: 数组与源元素由调用方提供，失败时释放数组并重置计数。
    unsafe {
        let added = append(slot.cast(), count, size, src);
        if added.is_null() && !count.is_null() {
            av_freep(slot.cast());
            count.write(0);
        }
        added
    }
}

// av_max_alloc 和用量计数都是进程级的，涉及它们的测试之间必须隔离。
#[cfg(test)]
pub(crate) fn isolated(f: impl FnOnce()) {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap();
    let initial = MAX_ALLOC.load(Relaxed);
    assert_eq!(USED.load(Relaxed), 0);
    f();
    av_max_alloc(initial);
    assert_eq!(USED.load(Relaxed), 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;
    use std::sync::Barrier;
    use std::thread;

    #[test]
    fn aligned_zeroed_and_checked() {
        isolated(|| {
            assert!(av_malloc_array(usize::MAX, 2).is_null());
            assert!(av_calloc(2, usize::MAX).is_null());
            av_max_alloc(usize::MAX);
            assert!(av_malloc(usize::MAX).is_null());
            assert!(av_malloc(isize::MAX as usize).is_null());
            let mut p = av_calloc(33, 3);
            assert!(!p.is_null());
            assert_eq!(p.addr() % 64, 0);
            // SAFETY: p 至少包含 99 个已清零的字节，释放后只再次传入空指针。
            unsafe {
                assert_eq!(std::slice::from_raw_parts(p.cast::<u8>(), 99), &[0; 99]);
                av_freep((&raw mut p).cast());
                assert!(p.is_null());
                av_freep((&raw mut p).cast());
                let empty = av_malloc(0);
                assert!(!empty.is_null());
                av_free(empty);
            }
        });
    }

    #[test]
    fn realloc_preserves_data_and_rolls_back() {
        isolated(|| {
            // SAFETY: 每次只使用仍有效的独占指针，读写都在原始 8 字节内。
            unsafe {
                assert!(resize(null_mut(), 1, false, 0).is_null());
                let old = resize(null_mut(), 8, false, 256);
                assert!(!old.is_null());
                old.cast::<u64>().write(1234);
                assert_eq!(USED.load(Relaxed), 128);
                assert!(resize(old, 128, false, 256).is_null());
                assert_eq!(USED.load(Relaxed), 128);
                assert!(av_realloc_array(old, usize::MAX, 2).is_null());
                let mut p = av_realloc(old, 128);
                assert!(!p.is_null());
                assert_eq!(p.addr() % 64, 0);
                assert_eq!(p.cast::<u64>().read(), 1234);
                assert_eq!(USED.load(Relaxed), 192);
                av_max_alloc(64);
                assert!(av_realloc(p, 65).is_null());
                assert_eq!(av_reallocp((&raw mut p).cast(), 65), ENOMEM);
                assert!(p.is_null());
                assert_eq!(av_reallocp_array((&raw mut p).cast(), 0, 2), 0);
                assert!(!p.is_null());
                assert_eq!(av_reallocp((&raw mut p).cast(), 0), 0);
                assert!(p.is_null());
                assert!(av_realloc_f(av_malloc(16), 2, usize::MAX).is_null());
            }
        });
    }

    #[test]
    fn fast_growth_reuse_and_error_semantics() {
        isolated(|| {
            let mut p: *mut c_void = null_mut();
            let mut capacity = 0;
            av_max_alloc(100);
            // SAFETY: 容量和指针变量互相独立，成功分配后才读写首字节。
            unsafe {
                av_fast_mallocz((&raw mut p).cast(), &mut capacity, 16);
                assert_eq!(capacity, 49);
                assert_eq!(p.cast::<u8>().read(), 0);
                p.cast::<u8>().write(5);
                av_fast_mallocz((&raw mut p).cast(), &mut capacity, 40);
                assert_eq!(p.cast::<u8>().read(), 5);
                p = av_fast_realloc(p, &mut capacity, 96);
                assert_eq!(capacity, 100);
                assert!(av_fast_realloc(p, &mut capacity, 101).is_null());
                assert_eq!(capacity, 0);
                assert_eq!(p.cast::<u8>().read(), 5);
                av_fast_malloc((&raw mut p).cast(), &mut capacity, 101);
                assert!(p.is_null());
                assert_eq!(capacity, 0);
            }
        });
    }

    #[test]
    fn concurrent_allocations_never_exceed_limit() {
        isolated(|| {
            let barrier = Barrier::new(12);
            thread::scope(|s| {
                for _ in 0..12 {
                    s.spawn(|| {
                        // SAFETY: 各线程独立申请和释放自己的块，跨线程只共享预算计数。
                        let p = unsafe { resize(null_mut(), 8, false, 384) };
                        barrier.wait();
                        let observed = USED.load(Relaxed);
                        barrier.wait();
                        // SAFETY: 当前线程持有唯一引用，空指针也可释放。
                        unsafe { av_free(p) };
                        assert_eq!(observed, 384);
                    });
                }
            });
            assert!(!reserve(&AtomicUsize::new(usize::MAX), 1, usize::MAX));
        });
    }

    #[test]
    fn string_and_buffer_copy() {
        isolated(|| {
            // SAFETY: 输入是静态字节序列，字符串拷贝结果包含结尾零字节。
            unsafe {
                let text = av_strdup(c"abc".as_ptr());
                assert!(!text.is_null());
                assert_eq!(CStr::from_ptr(text), c"abc");
                av_free(text.cast());
                let part = av_strndup(b"abc".as_ptr().cast(), 2);
                assert!(!part.is_null());
                assert_eq!(CStr::from_ptr(part), c"ab");
                av_free(part.cast());
                assert!(av_strdup(ptr::null()).is_null());
                let bytes = av_memdup(b"a\0b".as_ptr().cast(), 3);
                assert!(!bytes.is_null());
                assert_eq!(bytes.cast::<[u8; 3]>().read(), *b"a\0b");
                av_free(bytes);
            }
        });
    }

    #[test]
    fn copies_overlapping_history() {
        for back in 1..32 {
            let mut bytes = [0u8; 333];
            for (i, b) in bytes[..back].iter_mut().enumerate() {
                *b = i as u8 + 1;
            }
            // SAFETY: 源前缀和待填充的剩余区域都在 bytes 内。
            unsafe {
                av_memcpy_backptr(
                    bytes.as_mut_ptr().add(back),
                    back as c_int,
                    (333 - back) as c_int,
                );
            }
            for (i, b) in bytes.iter().enumerate() {
                assert_eq!(*b, (i % back) as u8 + 1);
            }
        }
    }

    #[test]
    fn dynamic_array_growth_and_failure_ownership() {
        isolated(|| {
            let mut p: *mut c_void = null_mut();
            let mut n = 0;
            // SAFETY: 元素来自独立局部变量，数组始终由同一接口按相同元素宽度维护。
            unsafe {
                for i in 0..33u32 {
                    let slot = av_dynarray2_add(&mut p, &mut n, 4, (&raw const i).cast());
                    assert!(!slot.is_null());
                    assert_eq!(slot.cast::<u32>().read(), i);
                }
                assert_eq!(n, 33);
                assert_eq!(p.cast::<u32>().add(17).read(), 17);
                av_freep((&raw mut p).cast());
                n = 0;
                let mut target = 5u8;
                let elem = (&raw mut target).cast::<c_void>();
                av_dynarray_add((&raw mut p).cast(), &mut n, elem);
                assert_eq!(n, 1);
                av_max_alloc(size_of::<*mut c_void>());
                assert_eq!(
                    av_dynarray_add_nofree((&raw mut p).cast(), &mut n, elem),
                    ENOMEM
                );
                assert_eq!(n, 1);
                assert_eq!(p.cast::<*mut c_void>().read(), elem);
                av_dynarray_add((&raw mut p).cast(), &mut n, elem);
                assert_eq!(n, 0);
                assert!(p.is_null());
            }
        });
    }
}

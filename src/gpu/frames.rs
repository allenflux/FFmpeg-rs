// SPDX-License-Identifier: LGPL-2.1-or-later
//! CUDA 帧池和 NV12 上传、下载。仅接受本库注册的设备和帧，禁止把显存指针当成主机地址读取。
//! CUDA 操作使用设备主上下文，离开调用线程前恢复宿主的上下文栈。
use super::*;
use crate::avformat::{
    av_buffer_create, av_buffer_ref, av_buffer_unref,
    decoder::{
        AvFrame, av_frame_alloc, av_frame_free, av_frame_get_buffer, av_frame_move_ref,
        av_frame_unref,
    },
};
use crate::avutil::{av_free, av_mallocz};
#[cfg(nvidia)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    collections::HashSet,
    ptr,
    sync::{LazyLock, Mutex, OnceLock},
};

const EINVAL: i32 = -22;
const ENOMEM: i32 = -12;
const EIO: i32 = -5;
const ENOSYS: i32 = if cfg!(target_os = "macos") { -78 } else { -38 };
const CUDA: i32 = 117;
const NV12: i32 = 23;
type Result<T> = std::result::Result<T, i32>;

#[repr(C)]
struct Public {
    class: *const c_void,
    device_ref: *mut BufferRef,
    device_ctx: *mut c_void,
    hwctx: *mut c_void,
    free: Option<unsafe extern "C" fn(*mut Public)>,
    user_opaque: *mut c_void,
    pool: *mut c_void,
    initial_pool_size: i32,
    format: i32,
    sw_format: i32,
    width: i32,
    height: i32,
}

#[repr(C)]
struct Constraints {
    hardware: *mut i32,
    software: *mut i32,
    min_width: i32,
    min_height: i32,
    max_width: i32,
    max_height: i32,
}

fn format_list(format: i32) -> *mut i32 {
    let p = av_mallocz(2 * size_of::<i32>()).cast::<i32>();
    if !p.is_null() {
        // SAFETY: 分配了两个枚举槽位，末尾用 AV_PIX_FMT_NONE 终止列表。
        unsafe {
            p.write(format);
            p.add(1).write(-1)
        }
    }
    p
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwdevice_get_hwframe_constraints(
    device: *mut BufferRef,
    config: *const c_void,
) -> *mut Constraints {
    // SAFETY: 已传入的 AVCUDAHWConfig 只含一个硬件像素格式枚举。
    if unsafe {
        device_index(device).is_none() || (!config.is_null() && config.cast::<i32>().read() != CUDA)
    } {
        return null_mut();
    }
    let mut p = av_mallocz(size_of::<Constraints>()).cast::<Constraints>();
    if p.is_null() {
        return p;
    }
    // SAFETY: 新分配的结构和列表独立归调用者所有，部分失败时按逆序释放。
    unsafe {
        p.write(Constraints {
            hardware: format_list(CUDA),
            software: format_list(NV12),
            min_width: 2,
            min_height: 2,
            max_width: 16384,
            max_height: 16384,
        });
        if (*p).hardware.is_null() || (*p).software.is_null() {
            av_hwframe_constraints_free(&mut p)
        }
    }
    p
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwframe_constraints_free(slot: *mut *mut Constraints) {
    // SAFETY: 接管查询返回的唯一结果，先清空调用者的槽位，允许重复释放。
    unsafe {
        if slot.is_null() || (*slot).is_null() {
            return;
        }
        let p = slot.replace(null_mut());
        av_free((*p).hardware.cast());
        av_free((*p).software.cast());
        av_free(p.cast());
    }
}
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<Public>() == 80);
    assert!(std::mem::offset_of!(Public, format) == 60);
    assert!(std::mem::offset_of!(AvFrame, hw_frames_ctx) == 328);
};

#[derive(Clone, Copy)]
struct Layout {
    w: usize,
    h: usize,
    pitch: usize,
    bytes: usize,
    capacity: usize,
}
impl Layout {
    fn new(w: i32, h: i32, count: i32, budget: usize) -> Result<Self> {
        if !(2..=16384).contains(&w)
            || !(2..=16384).contains(&h)
            || (w | h) & 1 != 0
            || !(0..=64).contains(&count)
        {
            return Err(EINVAL);
        }
        let (w, h, capacity) = (w as usize, h as usize, count as usize);
        let pitch = w.next_multiple_of(256);
        let bytes = pitch.checked_mul(h + h / 2).ok_or(ENOMEM)?;
        if bytes > budget / 4 || bytes > budget / 2 / capacity.max(1) {
            return Err(ENOMEM);
        }
        Ok(Self {
            w,
            h,
            pitch,
            bytes,
            capacity,
        })
    }

    fn matches(self, f: &AvFrame) -> bool {
        f.width == self.w as i32 && f.height == self.h as i32
    }

    unsafe fn validate_host(self, f: &AvFrame) -> Result<()> {
        if f.format != NV12 || !f.hw_frames_ctx.is_null() || !self.matches(f) {
            return Err(EINVAL);
        }
        for i in 0..2 {
            let stride = f.linesize[i].unsigned_abs() as usize;
            let rows = self.h >> i;
            let advance = stride.checked_mul(rows - 1).ok_or(EINVAL)?;
            let first = f.data[i].addr();
            let start = if f.linesize[i] < 0 {
                first.checked_sub(advance).ok_or(EINVAL)?
            } else {
                first
            };
            let end = start
                .checked_add(advance)
                .and_then(|n| n.checked_add(self.w))
                .ok_or(EINVAL)?;
            if start == 0 || super::super::overlaps_surface(start, end) {
                return Err(EINVAL);
            }
            // 非引用计数宿主帧由调用方保证缓冲区长度；有引用时必须由某一个平面缓冲区完整覆盖。
            if !f.buf[0].is_null()
                && !f.buf.iter().any(|p| {
                    // SAFETY: 调用方在传输期间持有全部 AVBufferRef，检查区间不读取像素。
                    let Some(b) = (unsafe { p.as_ref() }) else {
                        return false;
                    };
                    let base = b.data.addr();
                    base != 0
                        && start >= base
                        && base
                            .checked_add(b.size)
                            .is_some_and(|end_buf| end <= end_buf)
                })
            {
                return Err(EINVAL);
            }
            if f.data[i].is_null()
                || stride < self.w
                || stride > crate::limits::memory_bytes() / (self.h >> i)
            {
                return Err(EINVAL);
            }
        }
        Ok(())
    }
    unsafe fn copy_host(self, host: &AvFrame, packed: *mut u8, upload: bool) {
        // SAFETY: 两端已按同一布局验证，主机帧平面由调用方保证可读或可写，
        // 暂存区独立分配。负行宽表示首指针位于该平面的末行。
        unsafe {
            for i in 0..2 {
                for y in 0..(self.h >> i) {
                    let row = host.data[i].offset(y as isize * host.linesize[i] as isize);
                    let raw = packed.add((i * self.h + y) * self.pitch);
                    if upload {
                        ptr::copy_nonoverlapping(row, raw, self.w)
                    } else {
                        ptr::copy_nonoverlapping(raw, row, self.w)
                    }
                }
            }
        }
    }
}

#[repr(C)]
struct Frames {
    abi: Public,
    // AV_PIX_FMT_CUDA 走线性显存，AVCUDAFramesContext 中的 CUarray 配置保持全零。
    cuda: [u64; 7],
    device: *mut BufferRef,
    layout: OnceLock<Layout>,
    spare: Mutex<Vec<u64>>,
}

static CONTEXTS: LazyLock<Mutex<HashSet<usize>>> = LazyLock::new(Default::default);
use super::super::SURFACES;
#[cfg(nvidia)]
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

#[cfg(nvidia)]
fn reserve(bytes: usize, limit: usize) -> Result<()> {
    LIVE_BYTES
        .try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
            v.checked_add(bytes).filter(|&n| n <= limit)
        })
        .map(|_| ())
        .map_err(|_| ENOMEM)
}

#[cfg(nvidia)]
pub(crate) struct VideoBudget(usize);
#[cfg(nvidia)]
impl VideoBudget {
    // NVDEC/NVENC 的内部表面由驱动分配，按对齐后的两字节像素保守预留。
    // 与面向调用方的帧池共用计数器，多个会话不能同时用完一张卡。
    pub(crate) fn surfaces(
        api: &mini_cuda::driver::DriverApi,
        w: usize,
        h: usize,
        count: usize,
    ) -> Result<Self> {
        if !(2..=16384).contains(&w) || !(2..=16384).contains(&h) || !(1..=64).contains(&count) {
            return Err(EINVAL);
        }
        let bytes = w.next_multiple_of(256) * h.next_multiple_of(64) * 2 * count;
        let (mut free, mut total) = (0, 0);
        // SAFETY: 调用者已将对应设备上下文入栈，输出变量在同步查询期间有效。
        unsafe { check((api.cuMemGetInfo_v2)(&mut free, &mut total))? }
        if free < bytes.saturating_add(total / 8) {
            return Err(ENOMEM);
        }
        reserve(bytes, (crate::limits::memory_bytes() / 2).min(total / 4))?;
        Ok(Self(bytes))
    }
}
#[cfg(nvidia)]
impl Drop for VideoBudget {
    fn drop(&mut self) {
        LIVE_BYTES.fetch_sub(self.0, Ordering::AcqRel);
    }
}
#[cfg(nvidia)]
struct Current(&'static mini_cuda::driver::DriverApi);
#[cfg(nvidia)]
impl Drop for Current {
    fn drop(&mut self) {
        // SAFETY: 每个守卫只对应当前线程一次成功的上下文入栈。
        unsafe {
            (self.0.cuCtxPopCurrent)(&mut null_mut());
        }
    }
}
#[cfg(nvidia)]
fn check(result: mini_cuda::CUresult) -> Result<()> {
    match result.0 {
        0 => Ok(()),
        2 => Err(ENOMEM),
        _ => Err(EIO),
    }
}

impl Frames {
    #[cfg(nvidia)]
    fn current(&self) -> Result<Current> {
        let api = mini_cuda::driver::try_init_driver().ok_or(-19)?;
        // SAFETY: Frames 持有分配时核对过的设备引用，直到所有帧和 CUDA 表面释放完毕。
        unsafe {
            let owner = &*(*self.device).data.cast::<Owner>();
            check((api.cuCtxPushCurrent)(
                owner._device.as_ref().ok_or(EINVAL)?.ctx,
            ))?;
        }
        Ok(Current(api))
    }

    fn ready(&self) -> Result<Layout> {
        self.layout.get().copied().ok_or(EINVAL)
    }

    #[cfg(nvidia)]
    fn allocate(&self, layout: Layout) -> Result<u64> {
        let current = self.current()?;
        let api = current.0;
        let (mut free, mut total, mut addr) = (0, 0, 0);
        // SAFETY: 输出变量在驱动调用期间有效，成功时 addr 对应指定字节数的连续线性显存。
        unsafe {
            check((api.cuMemGetInfo_v2)(&mut free, &mut total))?;
            // 限制本进程全部帧池之和，同时给宿主和其他 CUDA 使用者留出显存。
            if free < layout.bytes.saturating_add(total / 8) {
                return Err(ENOMEM);
            }
            reserve(
                layout.bytes,
                (crate::limits::memory_bytes() / 2).min(total / 4),
            )?;
            let ret = (api.cuMemAlloc_v2)(&mut addr, layout.bytes);
            if ret.0 != 0 {
                LIVE_BYTES.fetch_sub(layout.bytes, Ordering::AcqRel);
                return Err(if ret.0 == 2 { ENOMEM } else { EIO });
            }
        }
        Ok(addr)
    }
    #[cfg(not(nvidia))]
    fn allocate(&self, _layout: Layout) -> Result<u64> {
        Err(ENOSYS)
    }

    fn release(&self, addr: u64, layout: Layout) {
        #[cfg(nvidia)]
        if let Ok(current) = self.current() {
            // SAFETY: 只有持有唯一表面所有权时才能释放。驱动出错时保留预算占用，避免继续超配。
            if unsafe { (current.0.cuMemFree_v2)(addr) }.0 == 0 {
                LIVE_BYTES.fetch_sub(layout.bytes, Ordering::AcqRel);
            }
        }
        #[cfg(not(nvidia))]
        let _ = (addr, layout);
    }

    fn take(&self, layout: Layout) -> Result<u64> {
        #[cfg(nvidia)]
        let current = self.current()?;
        let spare = self.spare.lock().map_err(|_| EIO)?.pop();
        let address = match spare {
            Some(p) => p,
            None => self.allocate(layout)?,
        };
        #[cfg(nvidia)]
        {
            // SAFETY: 表面独占，清零包括行尾对齐区，防止复用时泄露前一帧内容。
            let result = unsafe {
                check((current.0.cuMemsetD8Async)(
                    address,
                    0,
                    layout.bytes,
                    null_mut(),
                ))
                .and_then(|_| check((current.0.cuStreamSynchronize)(null_mut())))
            };
            if let Err(e) = result {
                self.release(address, layout);
                return Err(e);
            }
        }
        Ok(address)
    }
    fn recycle(&self, addr: u64, layout: Layout) {
        if let Ok(mut spare) = self.spare.lock()
            && spare.len() < layout.capacity
        {
            spare.push(addr);
            return;
        }
        self.release(addr, layout);
    }

    fn transfer(&self, addr: u64, staging: *mut u8, bytes: usize, upload: bool) -> Result<()> {
        #[cfg(nvidia)]
        {
            let current = self.current()?;
            // SAFETY: 主机和设备地址均经校验且独占，使用同步传输以便本次调用结束后释放暂存区。
            unsafe {
                if upload {
                    check((current.0.cuMemcpyHtoD_v2)(addr, staging.cast(), bytes))?;
                    check((current.0.cuStreamSynchronize)(null_mut()))
                } else {
                    check((current.0.cuMemcpyDtoH_v2)(staging.cast(), addr, bytes))
                }
            }
        }
        #[cfg(not(nvidia))]
        {
            let _ = (addr, staging, bytes, upload);
            Err(ENOSYS)
        }
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        let spare = std::mem::take(self.spare.get_mut().unwrap_or_else(|e| e.into_inner()));
        if let Some(&layout) = self.layout.get() {
            for addr in spare {
                self.release(addr, layout)
            }
        }
        // SAFETY: 最后一个引用拥有帧池；约定先回收表面，再运行回调，最后释放父设备。
        unsafe {
            if let Some(free) = self.abi.free {
                free(&mut self.abi)
            }
            av_buffer_unref(&mut self.device);
        }
    }
}

unsafe extern "C" fn free_context(_: *mut c_void, data: *mut u8) {
    CONTEXTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&data.addr());
    // SAFETY: 只有 av_hwframe_ctx_alloc 登记的引用会安装此回调，data 来源于 Box::into_raw。
    unsafe { drop(Box::from_raw(data.cast::<Frames>())) }
}

unsafe fn context<'a>(p: *const BufferRef) -> Result<&'a Frames> {
    // SAFETY: 调用者持有本库有效引用，生命周期内不释放。只允许精确指向已登记的上下文。
    unsafe {
        let b = p.as_ref().ok_or(EINVAL)?;
        if b.size != size_of::<Public>()
            || !CONTEXTS.lock().map_err(|_| EIO)?.contains(&b.data.addr())
        {
            return Err(EINVAL);
        }
        Ok(&*b.data.cast::<Frames>())
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwframe_ctx_alloc(device: *mut BufferRef) -> *mut BufferRef {
    // SAFETY: device 必须是本库已注册设备的有效引用。先独立保留引用，再发布帧池。
    unsafe {
        if device_index(device).is_none() {
            return null_mut();
        }
        let retained = av_buffer_ref(device);
        if retained.is_null() {
            return null_mut();
        }
        let mut frames = Box::new(Frames {
            abi: Public {
                class: null(),
                device_ref: retained,
                device_ctx: (*retained).data.cast(),
                hwctx: null_mut(),
                free: None,
                user_opaque: null_mut(),
                pool: null_mut(),
                initial_pool_size: 0,
                format: -1,
                sw_format: -1,
                width: 0,
                height: 0,
            },
            cuda: [0; 7],
            device: retained,
            layout: OnceLock::new(),
            spare: Mutex::default(),
        });
        frames.abi.hwctx = frames.cuda.as_mut_ptr().cast();
        let data = Box::into_raw(frames).cast::<u8>();
        let result = av_buffer_create(data, size_of::<Public>(), Some(free_context), null_mut(), 0);
        if result.is_null() {
            drop(Box::from_raw(data.cast::<Frames>()));
            return null_mut();
        }
        CONTEXTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(data.addr());
        result
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwframe_ctx_init(p: *mut BufferRef) -> i32 {
    // SAFETY: 调用者在帧池配置结束后串行初始化，之后不得更改 ABI 中的配置。
    let frames = match unsafe { context(p) } {
        Ok(f) => f,
        Err(e) => return e,
    };
    let c = &frames.abi;
    if c.format != CUDA
        || c.sw_format != NV12
        || c.device_ref != frames.device
        || frames.layout.get().is_some()
    {
        return EINVAL;
    }
    if !c.pool.is_null()
        || !ptr::eq(c.hwctx, frames.cuda.as_ptr().cast())
        || frames.cuda.iter().any(|&v| v != 0)
    {
        return ENOSYS;
    }
    let layout = match Layout::new(
        c.width,
        c.height,
        c.initial_pool_size,
        crate::limits::memory_bytes(),
    ) {
        Ok(l) => l,
        Err(e) => return e,
    };
    let mut surfaces = Vec::with_capacity(layout.capacity);
    for _ in 0..layout.capacity {
        match frames.allocate(layout) {
            Ok(p) => surfaces.push(p),
            Err(e) => {
                for p in surfaces {
                    frames.release(p, layout)
                }
                return e;
            }
        }
    }
    let mut spare = frames.spare.lock().unwrap_or_else(|e| e.into_inner());
    if frames.layout.set(layout).is_err() {
        drop(spare);
        for p in surfaces {
            frames.release(p, layout)
        }
        return EINVAL;
    }
    *spare = surfaces;
    0
}

unsafe extern "C" fn free_surface(opaque: *mut c_void, data: *mut u8) {
    SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(data.addr() as u64));
    let mut owner = opaque.cast::<BufferRef>();
    // SAFETY: 每个表面有独立帧池引用，即便帧壳已销毁，外部 av_buffer_ref 仍可延长其寿命。
    unsafe {
        if let Ok(f) = context(owner)
            && let Ok(layout) = f.ready()
        {
            f.recycle(data.addr() as u64, layout);
        }
        av_buffer_unref(&mut owner)
    }
}

unsafe fn attach(p: *mut BufferRef, dst: *mut AvFrame) -> Result<()> {
    // SAFETY: 目标是调用方独占的空帧。显存地址仅作为整数计算偏移，不在 CPU 解引用。
    unsafe {
        let frame = dst.as_mut().ok_or(EINVAL)?;
        if !empty(frame) {
            return Err(EINVAL);
        }
        let frames = context(p)?;
        let layout = frames.ready()?;
        let addr = frames.take(layout)?;
        let mut reference = av_buffer_ref(p);
        let mut surface_owner = av_buffer_ref(p);
        if reference.is_null() || surface_owner.is_null() {
            av_buffer_unref(&mut reference);
            av_buffer_unref(&mut surface_owner);
            frames.recycle(addr, layout);
            return Err(ENOMEM);
        }
        let buffer = av_buffer_create(
            addr as *mut u8,
            layout.bytes,
            Some(free_surface),
            surface_owner.cast(),
            0,
        );
        if buffer.is_null() {
            av_buffer_unref(&mut reference);
            av_buffer_unref(&mut surface_owner);
            frames.recycle(addr, layout);
            return Err(ENOMEM);
        }
        SURFACES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(addr, (ptr::from_ref(frames).addr(), layout.bytes));
        frame.format = CUDA;
        frame.width = layout.w as i32;
        frame.height = layout.h as i32;
        frame.buf[0] = buffer;
        frame.hw_frames_ctx = reference;
        frame.linesize[0] = layout.pitch as i32;
        frame.linesize[1] = layout.pitch as i32;
        frame.data[0] = addr as *mut u8;
        frame.data[1] = (addr + ((layout.pitch * layout.h) as u64)) as *mut u8;
        frame.extended_data = frame.data.as_mut_ptr();
        Ok(())
    }
}

fn empty(f: &AvFrame) -> bool {
    f.buf.iter().all(|p| p.is_null())
        && f.data.iter().all(|p| p.is_null())
        && f.hw_frames_ctx.is_null()
        && f.nb_extended_buf == 0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwframe_get_buffer(
    p: *mut BufferRef,
    dst: *mut AvFrame,
    flags: i32,
) -> i32 {
    if flags != 0 {
        return EINVAL;
    }
    // SAFETY: 调用方在 attach 返回前保留帧池并独占输出帧。
    unsafe { attach(p, dst) }.err().unwrap_or(0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwframe_get_transfer_buffer(p: *mut BufferRef, frame: *mut AvFrame) -> i32 {
    // SAFETY: 只允许在与帧池布局匹配的空 NV12 帧上分配软件缓冲区。
    unsafe {
        let layout = match context(p).and_then(Frames::ready) {
            Ok(l) => l,
            Err(e) => return e,
        };
        let Some(f) = frame.as_ref() else {
            return EINVAL;
        };
        if !empty(f) || !layout.matches(f) || f.format != NV12 {
            return EINVAL;
        }
        av_frame_get_buffer(frame, 0)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwframe_transfer_get_formats(
    p: *mut BufferRef,
    direction: i32,
    formats: *mut *mut i32,
    flags: i32,
) -> i32 {
    if formats.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用方提供输出槽位，成功后格式数组归调用方所有，末尾以 AV_PIX_FMT_NONE 终止。
    unsafe {
        formats.write(null_mut());
        if flags != 0 || !matches!(direction, 0 | 1) {
            return EINVAL;
        }
        if let Err(e) = context(p).and_then(Frames::ready) {
            return e;
        }
        let list = format_list(NV12);
        if list.is_null() {
            return ENOMEM;
        }
        formats.write(list);
    }
    0
}

struct Staging(*mut u8);
impl Drop for Staging {
    fn drop(&mut self) {
        // SAFETY: 暂存区来自 av_mallocz，所有同步传输已结束，未曾对外转移所有权。
        unsafe { av_free(self.0.cast()) }
    }
}

unsafe fn surface(gpu: &AvFrame) -> Result<(&Frames, Layout, u64)> {
    // SAFETY: 帧持有引用。本库核对设备地址、上下文、步长和 UV 偏移，拒绝伪造的显存帧。
    unsafe {
        let frames = context(gpu.hw_frames_ctx)?;
        let layout = frames.ready()?;
        let buffer = gpu.buf[0].as_ref().ok_or(EINVAL)?;
        let addr = gpu.data[0].addr() as u64;
        if !layout.matches(gpu)
            || gpu.format != CUDA
            || gpu.linesize[..2] != [layout.pitch as i32; 2]
            || buffer.size < layout.bytes
            || buffer.data != gpu.data[0]
            || addr.checked_add((layout.pitch * layout.h) as u64) != Some(gpu.data[1].addr() as u64)
            || SURFACES.lock().map_err(|_| EIO)?.get(&addr).copied()
                != Some((ptr::from_ref(frames).addr(), layout.bytes))
        {
            return Err(EINVAL);
        }
        Ok((frames, layout, addr))
    }
}

pub(crate) unsafe fn valid_pool(p: *const BufferRef, width: i32, height: i32) -> bool {
    // SAFETY: 外部持有有效引用，在访问私有布局前必须先匹配登记表。
    unsafe { context(p) }
        .and_then(Frames::ready)
        .is_ok_and(|l| l.w == width as usize && l.h == height as usize)
}
pub(crate) unsafe fn valid_cuda_frame(frame: &AvFrame) -> bool {
    // SAFETY: 帧引用在本次查询期间有效，所有地址只与登记表核对，不执行 CPU 读取。
    unsafe { surface(frame) }.is_ok()
}

unsafe fn transfer(dst: *mut AvFrame, src: *const AvFrame) -> Result<()> {
    if ptr::eq(dst, src) {
        return Err(EINVAL);
    }
    // SAFETY: 读写帧不重叠，调用方保证软件帧的有效平面可按步幅访问。
    // GPU 平面只在通过帧池、地址、偏移和分配大小校验后传给当前设备的驱动。
    unsafe {
        let input = src.as_ref().ok_or(EINVAL)?;
        let output = dst.as_ref().ok_or(EINVAL)?;
        let upload = !output.hw_frames_ctx.is_null();
        // 两个软件帧之间没有设备传输后端，调用者应改用普通帧复制。
        if !upload && input.hw_frames_ctx.is_null() {
            return Err(ENOSYS);
        }
        if upload && !input.hw_frames_ctx.is_null() {
            #[cfg(nvidia)]
            {
                let (from, a, x) = surface(input)?;
                let (to, b, y) = surface(output)?;
                if a.w != b.w || a.h != b.h || device_index(from.device) != device_index(to.device)
                {
                    return Err(ENOSYS);
                }
                let current = to.current()?;
                if x != y {
                    check((current.0.cuMemcpy)(y, x, a.bytes))?;
                    check((current.0.cuStreamSynchronize)(null_mut()))?
                }
                return Ok(());
            }
            #[cfg(not(nvidia))]
            return Err(ENOSYS);
        }
        let (gpu, cpu) = if upload {
            (output, input)
        } else {
            (input, output)
        };
        let (frames, layout, addr) = surface(gpu)?;
        let allocate = !upload && empty(cpu);
        if allocate {
            if !matches!(cpu.format, -1 | NV12) {
                return Err(EINVAL);
            }
        } else {
            layout.validate_host(cpu)?
        }
        let staging = Staging(av_mallocz(layout.bytes).cast());
        if staging.0.is_null() {
            return Err(ENOMEM);
        }
        if upload {
            layout.copy_host(cpu, staging.0, true)
        }
        frames.transfer(addr, staging.0, layout.bytes, upload)?;
        if allocate {
            // 用临时帧完成所有分配，传输失败时原目标保持不变。
            let mut tmp = av_frame_alloc();
            if tmp.is_null() {
                return Err(ENOMEM);
            }
            (*tmp).format = NV12;
            (*tmp).width = layout.w as i32;
            (*tmp).height = layout.h as i32;
            let result = av_frame_get_buffer(tmp, 0);
            if result >= 0 {
                layout.copy_host(&*tmp, staging.0, false);
                av_frame_unref(dst);
                av_frame_move_ref(dst, tmp);
            }
            av_frame_free(&mut tmp);
            if result < 0 {
                return Err(result);
            }
        } else if !upload {
            layout.copy_host(cpu, staging.0, false)
        }
        Ok(())
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwframe_transfer_data(
    dst: *mut AvFrame,
    src: *const AvFrame,
    flags: i32,
) -> i32 {
    if flags != 0 {
        return EINVAL;
    }
    // SAFETY: 调用者独占目标，源及其引用在传输完成前有效。
    unsafe { transfer(dst, src) }.err().unwrap_or(0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwdevice_hwconfig_alloc(device: *mut BufferRef) -> *mut c_void {
    // SAFETY: 只允许初始化完毕的设备。AVCUDAHWConfig 前缀是单个枚举值。
    unsafe {
        if device_index(device).is_none() {
            return null_mut();
        }
        let p = av_mallocz(size_of::<i32>()).cast::<i32>();
        if !p.is_null() {
            p.write(CUDA)
        }
        p.cast()
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwframe_ctx_create_derived(
    out: *mut *mut BufferRef,
    format: i32,
    device: *mut BufferRef,
    source: *mut BufferRef,
    flags: i32,
) -> i32 {
    if out.is_null() {
        return EINVAL;
    }
    // SAFETY: 只在同一 CUDA 主上下文上复用已经配置的线性显存池，不跨设备别名。
    unsafe {
        *out = null_mut();
        let Ok(f) = context(source) else {
            return EINVAL;
        };
        if f.ready().is_err() || flags & !15 != 0 || device_index(device).is_none() {
            return EINVAL;
        }
        if format != CUDA || device_index(device) != device_index(f.device) {
            return ENOSYS;
        }
        *out = av_buffer_ref(source);
        if (*out).is_null() { ENOMEM } else { 0 }
    }
}

struct OwnedFrame(*mut AvFrame);
impl OwnedFrame {
    fn new() -> Result<Self> {
        let frame = av_frame_alloc();
        if frame.is_null() {
            Err(ENOMEM)
        } else {
            Ok(Self(frame))
        }
    }
}
impl Drop for OwnedFrame {
    fn drop(&mut self) {
        // SAFETY: 所有权即使转移给外部，留下的空壳仍由此处释放。
        unsafe { av_frame_free(&mut self.0) }
    }
}

// 软件映射需要保留原显存和暂存行。最后一个 AVBuffer 引用释放时再同步回写。
struct Mapped {
    gpu: OwnedFrame,
    host: OwnedFrame,
    write: bool,
}
unsafe extern "C" fn unmap(owner: *mut c_void, _data: *mut u8) {
    // SAFETY: 此回调仅用于已发布的独占映射。宿主通过引用计数保证 GPU 和主机平面都还存在。
    unsafe {
        let mapped = Box::from_raw(owner.cast::<Mapped>());
        if mapped.write && transfer(mapped.gpu.0, mapped.host.0).is_err() {
            crate::utility::log::av_log(null_mut(), 16, c"CUDA frame write-back failed\n".as_ptr());
        }
    }
}

unsafe fn map_frame(dst: *mut AvFrame, src: *const AvFrame, flags: i32) -> Result<()> {
    use crate::avformat::decoder::{av_frame_copy_props, av_frame_ref};
    if flags & !15 != 0 || ptr::eq(dst, src) {
        return Err(EINVAL);
    }
    // SAFETY: 输入帧保持存活，目标为调用者独占的空帧。所有可能失败的工作先在临时帧完成。
    unsafe {
        let (source, target) = (src.as_ref().ok_or(EINVAL)?, dst.as_ref().ok_or(EINVAL)?);
        if target.nb_extended_buf != 0
            || target.buf.iter().any(|p| !p.is_null())
            || target.data.iter().any(|p| !p.is_null())
        {
            return Err(EINVAL);
        }
        if source.hw_frames_ctx.is_null() && target.hw_frames_ctx.is_null() {
            return Err(ENOSYS);
        }
        let (frames, layout, _) = surface(source)?;
        if !target.hw_frames_ctx.is_null() {
            let other = context(target.hw_frames_ctx)?;
            if !ptr::eq(other, frames) || !matches!(target.format, -1 | CUDA) {
                return Err(ENOSYS);
            }
            let temp = OwnedFrame::new()?;
            let ret = av_frame_ref(temp.0, src);
            if ret < 0 {
                return Err(ret);
            }
            av_frame_unref(dst);
            av_frame_move_ref(dst, temp.0);
            return Ok(());
        }
        if flags & 8 != 0 || !matches!(target.format, -1 | NV12) {
            return Err(ENOSYS);
        }
        let gpu = OwnedFrame::new()?;
        let host = OwnedFrame::new()?;
        let result = av_frame_ref(gpu.0, src);
        if result < 0 {
            return Err(result);
        }
        if flags & 6 == 6 {
            (*host.0).format = NV12;
            (*host.0).width = layout.w as i32;
            (*host.0).height = layout.h as i32;
            let ret = av_frame_get_buffer(host.0, 0);
            if ret < 0 {
                return Err(ret);
            }
        } else {
            transfer(host.0, src)?
        }
        let temp = OwnedFrame::new()?;
        let ret = av_frame_copy_props(temp.0, src);
        if ret < 0 {
            return Err(ret);
        }
        let f = &mut *temp.0;
        f.format = NV12;
        f.width = source.width;
        f.height = source.height;
        f.data = (*host.0).data;
        f.linesize = (*host.0).linesize;
        let len = (*(*host.0).buf[0]).size;
        let owner = Box::into_raw(Box::new(Mapped {
            gpu,
            host,
            write: flags & 2 != 0,
        }));
        let b = av_buffer_create(
            f.data[0],
            len,
            Some(unmap),
            owner.cast(),
            i32::from(flags & 2 == 0),
        );
        if b.is_null() {
            drop(Box::from_raw(owner));
            return Err(ENOMEM);
        }
        f.buf[0] = b;
        av_frame_unref(dst);
        av_frame_move_ref(dst, temp.0);
        Ok(())
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwframe_map(dst: *mut AvFrame, src: *const AvFrame, flags: i32) -> i32 {
    // SAFETY: 源与目标不重叠，源引用至少保持到映射建立。
    unsafe { map_frame(dst, src, flags) }.err().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_contexts_and_dimensions() {
        crate::avutil::isolated(|| {
            let budget = 64 << 20;
            assert!(Layout::new(1920, 1080, 4, budget).is_ok());
            assert!(Layout::new(1921, 1080, 0, budget).is_err());
            assert!(Layout::new(1920, -1, 0, budget).is_err());
            assert!(Layout::new(1920, 1080, 32, budget).is_err());
            assert!(Layout::new(16384, 16384, 1, budget).is_err());
            // SAFETY: 传入正常分配但没有注册为设备或帧池的引用，接口必须识别并拒绝。
            unsafe {
                let mut b = crate::avformat::av_buffer_allocz(size_of::<Public>());
                assert!(!b.is_null());
                assert!(av_hwframe_ctx_alloc(b).is_null());
                assert!(av_hwdevice_get_hwframe_constraints(b, null()).is_null());
                assert_eq!(av_hwframe_ctx_init(b), EINVAL);
                let mut formats = null_mut();
                assert_eq!(
                    av_hwframe_transfer_get_formats(b, 0, &mut formats, 0),
                    EINVAL
                );
                assert!(formats.is_null());
                av_buffer_unref(&mut b);
            }
        });
    }

    #[test]
    fn nv12_planes_use_signed_strides() {
        crate::avutil::isolated(|| {
            let layout = Layout::new(4, 4, 0, 32 << 20).unwrap();
            let mut staging = vec![0; layout.bytes];
            let mut y = [
                11, 12, 13, 14, 0, 21, 22, 23, 24, 0, 31, 32, 33, 34, 0, 41, 42, 43, 44, 0,
            ];
            let mut uv = [1, 2, 3, 4, 0, 5, 6, 7, 8, 0];
            // SAFETY: 两个平面均提供每行 4 个有效字节和 1 字节填充，首行指针位于末端。
            unsafe {
                let mut frame = av_frame_alloc();
                let f = &mut *frame;
                f.width = 4;
                f.height = 4;
                f.format = NV12;
                f.data[0] = y.as_mut_ptr().add(15);
                f.data[1] = uv.as_mut_ptr().add(5);
                f.linesize[..2].fill(-5);
                layout.validate_host(f).unwrap();
                layout.copy_host(f, staging.as_mut_ptr(), true);
                assert_eq!(staging[..5], [41, 42, 43, 44, 0]);
                assert_eq!(
                    staging[4 * layout.pitch..4 * layout.pitch + 5],
                    [5, 6, 7, 8, 0]
                );
                y.fill(0);
                uv.fill(0);
                layout.copy_host(f, staging.as_mut_ptr(), false);
                assert_eq!(y[5..10], [21, 22, 23, 24, 0]);
                assert_eq!(uv, [1, 2, 3, 4, 0, 5, 6, 7, 8, 0]);
                f.linesize[0] = 2;
                assert_eq!(layout.validate_host(f), Err(EINVAL));
                av_frame_free(&mut frame);
            }
        });
    }

    #[cfg(nvidia)]
    #[test]
    #[ignore = "需要实际 NVIDIA 驱动及设备"]
    fn cuda_nv12_round_trip() {
        crate::avutil::isolated(|| {
            // SAFETY: 在真实设备上完整执行分配、上传、帧引用和下载，分别释放上层引用。
            unsafe {
                let mut device = null_mut();
                assert_eq!(
                    av_hwdevice_ctx_create(&mut device, 2, null(), null_mut(), 0),
                    0
                );
                let mut pool = av_hwframe_ctx_alloc(device);
                assert!(!pool.is_null());
                let mut constraints = av_hwdevice_get_hwframe_constraints(device, null());
                assert!(!constraints.is_null());
                assert_eq!(*(*constraints).hardware, CUDA);
                assert_eq!(*(*constraints).software, NV12);
                av_hwframe_constraints_free(&mut constraints);
                assert!(constraints.is_null());
                av_buffer_unref(&mut device);
                let c = &mut *(*pool).data.cast::<Public>();
                c.format = CUDA;
                c.sw_format = NV12;
                c.width = 64;
                c.height = 32;
                c.initial_pool_size = 2;
                assert_eq!(av_hwframe_ctx_init(pool), 0);
                let mut gpu = av_frame_alloc();
                let mut copy = av_frame_alloc();
                let mut src = av_frame_alloc();
                let mut dst = av_frame_alloc();
                assert_eq!(av_hwframe_get_buffer(pool, gpu, 0), 0);
                (*src).width = 64;
                (*src).height = 32;
                (*src).format = NV12;
                assert_eq!(av_hwframe_get_transfer_buffer(pool, src), 0);
                for i in 0..2 {
                    for y in 0..(32 >> i) {
                        (*src).data[i]
                            .add(y * (*src).linesize[i] as usize)
                            .write_bytes((i * 100 + y) as u8, 64);
                    }
                }
                assert_eq!(av_hwframe_transfer_data(gpu, src, 0), 0);
                assert_eq!(crate::avformat::decoder::av_frame_ref(copy, gpu), 0);
                av_frame_free(&mut gpu);
                av_buffer_unref(&mut pool);
                assert_eq!(av_hwframe_transfer_data(dst, copy, 0), 0);
                for i in 0..2 {
                    for y in 0..(32 >> i) {
                        let row = (*dst).data[i].add(y * (*dst).linesize[i] as usize);
                        assert!(
                            std::slice::from_raw_parts(row, 64)
                                .iter()
                                .all(|&b| b == (i * 100 + y) as u8)
                        );
                    }
                }
                av_frame_free(&mut src);
                av_frame_free(&mut dst);
                av_frame_free(&mut copy);
            }
        });
    }
}

#[cfg(test)]
mod safety {
    use super::*;
    #[test]
    fn rejects_crossing_device_memory_and_short_buffers() {
        crate::avutil::isolated(|| {
            let layout = Layout::new(8, 4, 0, 1 << 20).unwrap();
            // SAFETY: 只向校验器传入伪造地址，不执行任何复制。帧始终保留原始缓冲引用。
            unsafe {
                let mut frame = av_frame_alloc();
                let f = &mut *frame;
                f.width = 8;
                f.height = 4;
                f.format = NV12;
                assert_eq!(av_frame_get_buffer(frame, 0), 0);
                let f = &mut *frame;
                assert!(layout.validate_host(f).is_ok());
                let original = f.data[0];
                let start = original.addr() as u64 + 3;
                SURFACES.lock().unwrap().insert(start, (0, 4));
                let inside = crate::gpu::is_surface(original.wrapping_add(4));
                let result = layout.validate_host(f);
                SURFACES.lock().unwrap().remove(&start);
                assert!(inside);
                assert_eq!(result, Err(EINVAL));
                f.data[0] = original.wrapping_add((*f.buf[0]).size - 2);
                assert_eq!(layout.validate_host(f), Err(EINVAL));
                f.data[0] = ptr::without_provenance_mut(4);
                f.linesize[0] = -8;
                assert_eq!(layout.validate_host(f), Err(EINVAL));
                f.data[0] = ptr::without_provenance_mut(usize::MAX - 2);
                f.linesize[0] = 8;
                assert_eq!(layout.validate_host(f), Err(EINVAL));
                f.data[0] = original;
                av_frame_free(&mut frame)
            }
        })
    }
}

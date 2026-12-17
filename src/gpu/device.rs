//! 只注册本构建提供的设备。设备借用方通过 AVBufferRef 保持 CUDA 主上下文存活。
use crate::avformat::BufferRef;
use std::ffi::{CStr, c_char, c_void};
use std::ptr::{null, null_mut};
#[cfg(nvidia)]
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

// 名称查询按 9.1.git 的公开枚举顺序。只有设备遍历和创建才受实际后端限制。
const DEVICE_NAMES: [&CStr; 14] = [
    c"vdpau",
    c"cuda",
    c"vaapi",
    c"dxva2",
    c"qsv",
    c"videotoolbox",
    c"d3d11va",
    c"drm",
    c"opencl",
    c"mediacodec",
    c"vulkan",
    c"d3d12va",
    c"amf",
    c"ohcodec",
];

#[unsafe(no_mangle)]
extern "C" fn av_hwdevice_iterate_types(prev: i32) -> i32 {
    if cfg!(nvidia) && prev == 0 { 2 } else { 0 }
}
#[unsafe(no_mangle)]
extern "C" fn av_hwdevice_get_type_name(id: i32) -> *const c_char {
    DEVICE_NAMES
        .get(id.wrapping_sub(1) as usize)
        .map_or(null(), |name| name.as_ptr())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwdevice_find_type_by_name(name: *const c_char) -> i32 {
    if name.is_null() {
        return 0;
    }
    // SAFETY: 非空名称由调用者保证以零结尾，原版按大小写精确匹配。
    let name = unsafe { CStr::from_ptr(name) };
    DEVICE_NAMES
        .iter()
        .position(|&candidate| name == candidate)
        .map_or(0, |index| index as i32 + 1)
}
#[cfg(nvidia)]
static DEVICES: LazyLock<Mutex<HashMap<usize, Option<i32>>>> = LazyLock::new(Mutex::default);

#[cfg(nvidia)]
#[repr(C)]
struct Owner {
    class: *const c_void,
    kind: i32,
    hwctx: *mut c_void,
    free: Option<unsafe extern "C" fn(*mut Owner)>,
    opaque: *mut c_void,
    // 公开 AVHWDeviceContext 后保存 AVCUDADeviceContext 和设备所有权。
    cuda: [*mut c_void; 3],
    _device: Option<super::cuvid::Device>,
}
#[cfg(nvidia)]
unsafe extern "C" fn cleanup(_: *mut c_void, ptr: *mut u8) {
    DEVICES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&ptr.addr());
    // SAFETY: AVBuffer 最终引用独占此对象，按上层约定先运行回调再释放主上下文。
    unsafe {
        let mut owner = Box::from_raw(ptr.cast::<Owner>());
        if let Some(free) = owner.free {
            free(&mut *owner)
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn av_hwdevice_ctx_alloc(kind: i32) -> *mut BufferRef {
    if kind != 2 {
        return null_mut();
    }
    #[cfg(not(nvidia))]
    {
        null_mut()
    }
    #[cfg(nvidia)]
    {
        let mut owner = Box::new(Owner {
            class: null(),
            kind,
            hwctx: null_mut(),
            free: None,
            opaque: null_mut(),
            cuda: [null_mut(); 3],
            _device: None,
        });
        owner.hwctx = owner.cuda.as_mut_ptr().cast();
        let ptr = Box::into_raw(owner).cast::<u8>();
        // SAFETY: 只暴露 AVHWDeviceContext 前缀，最后一个 AVBuffer 引用释放整个设备对象。
        unsafe {
            let buf = crate::avformat::av_buffer_create(ptr, 40, Some(cleanup), null_mut(), 1);
            if buf.is_null() {
                drop(Box::from_raw(ptr.cast::<Owner>()));
                return null_mut();
            }
            DEVICES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(ptr.addr(), None);
            buf
        }
    }
}

unsafe fn initialize(p: *mut BufferRef, id: i32, current: bool) -> i32 {
    #[cfg(not(nvidia))]
    {
        let _ = (p, id, current);
        if cfg!(target_os = "macos") { -78 } else { -38 }
    }
    #[cfg(nvidia)]
    {
        // SAFETY: 先核对设备注册表，避免把其它类型的 AVBufferRef 当作 Owner 使用。
        unsafe {
            let Some(r) = p.as_ref() else { return -22 };
            let addr = r.data.addr();
            if r.size != 40
                || DEVICES.lock().unwrap_or_else(|e| e.into_inner()).get(&addr) != Some(&None)
            {
                return -22;
            }
            let owner = &mut *r.data.cast::<Owner>();
            if owner.kind != 2
                || owner.hwctx != owner.cuda.as_mut_ptr().cast()
                || !owner.cuda[1].is_null()
            {
                return -22;
            }
            let mut requested: mini_cuda::CUcontext = owner.cuda[0].cast();
            let mut ordinal = id;
            if current || !requested.is_null() {
                let Some(api) = mini_cuda::driver::try_init_driver() else {
                    return -19;
                };
                if (api.cuInit)(0).0 != 0 {
                    return -19;
                }
                if current && ((api.cuCtxGetCurrent)(&mut requested).0 != 0 || requested.is_null())
                {
                    return -19;
                }
                if (api.cuCtxPushCurrent)(requested).0 != 0 {
                    return -19;
                }
                let result = (api.cuCtxGetDevice)(&mut ordinal);
                let popped = (api.cuCtxPopCurrent)(&mut null_mut());
                if result.0 != 0 || popped.0 != 0 {
                    return -5;
                }
            }
            let Ok(device) = super::cuvid::Device::new(ordinal) else {
                return -19;
            };
            // 外部上下文只能在确认为同一主上下文后接管独立引用。
            if !requested.is_null() && requested != device.ctx {
                return -38;
            }
            owner.cuda[0] = device.ctx.cast();
            owner._device = Some(device);
            DEVICES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(addr, Some(ordinal));
            0
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwdevice_ctx_init(ctx: *mut BufferRef) -> i32 {
    // SAFETY: 调用方只初始化由本库分配且未发布的设备。
    unsafe { initialize(ctx, 0, false) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwdevice_ctx_create(
    out: *mut *mut BufferRef,
    kind: i32,
    name: *const c_char,
    opts: *mut c_void,
    flags: i32,
) -> i32 {
    if out.is_null() {
        return -22;
    }
    // SAFETY: 输出槽可写，设备名由调用者在本次调用期间持有。失败时撤销全部引用。
    unsafe {
        *out = null_mut();
        if kind != 2 || !cfg!(nvidia) {
            // 未注册的后端无法分配设备。原版创建函数在此处返回 AVERROR(ENOMEM)。
            return -12;
        }
        if !matches!(flags, 0..=2) || !opts.is_null() {
            return -22;
        }
        let id = if name.is_null() {
            0
        } else {
            let Some(n) = CStr::from_ptr(name)
                .to_str()
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
            else {
                return -22;
            };
            i32::from(n)
        };
        let mut p = av_hwdevice_ctx_alloc(kind);
        if p.is_null() {
            return -12;
        }
        let ret = initialize(p, id, flags == 2);
        if ret < 0 {
            crate::avformat::av_buffer_unref(&mut p)
        } else {
            *out = p
        }
        ret
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwdevice_ctx_create_derived_opts(
    out: *mut *mut BufferRef,
    kind: i32,
    src: *mut BufferRef,
    opts: *mut c_void,
    flags: i32,
) -> i32 {
    if out.is_null() {
        return -22;
    }
    // SAFETY: 同一后端派生设备时沿用原主上下文，返回独立的引用计数槽位。
    unsafe {
        *out = null_mut();
        if flags != 0 || device_index(src).is_none() {
            return -22;
        }
        if kind != 2 || !opts.is_null() {
            return if cfg!(target_os = "macos") { -78 } else { -38 };
        }
        *out = crate::avformat::av_buffer_ref(src);
        if (*out).is_null() { -12 } else { 0 }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwdevice_ctx_create_derived(
    out: *mut *mut BufferRef,
    kind: i32,
    src: *mut BufferRef,
    flags: i32,
) -> i32 {
    // SAFETY: 按无附加选项的同设备派生路径检查源和目标。
    unsafe { av_hwdevice_ctx_create_derived_opts(out, kind, src, null_mut(), flags) }
}
pub(crate) unsafe fn device_index(p: *const BufferRef) -> Option<i32> {
    #[cfg(nvidia)]
    {
        // SAFETY: 上层须持有有效引用，设备地址再经本库注册表验证。
        let device = unsafe { p.as_ref() }?;
        if device.size != 40 || device.data.is_null() {
            return None;
        }
        DEVICES
            .lock()
            .ok()?
            .get(&(device.data as usize))
            .copied()
            .flatten()
    }
    #[cfg(not(nvidia))]
    {
        let _ = p;
        None
    }
}

#[path = "frames.rs"]
pub(super) mod frames;

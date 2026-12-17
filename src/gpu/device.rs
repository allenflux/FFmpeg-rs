//! 只注册本构建提供的设备。设备借用方通过 AVBufferRef 保持 CUDA 主上下文存活。
use crate::avformat::BufferRef;
use std::ffi::{CStr, c_char, c_void};
use std::ptr::{null, null_mut};
#[cfg(nvidia)]
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

#[unsafe(no_mangle)]
extern "C" fn av_hwdevice_iterate_types(prev: i32) -> i32 {
    if cfg!(nvidia) && prev == 0 { 2 } else { 0 }
}
#[unsafe(no_mangle)]
extern "C" fn av_hwdevice_get_type_name(id: i32) -> *const c_char {
    if cfg!(nvidia) && id == 2 {
        c"cuda".as_ptr()
    } else {
        null()
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hwdevice_find_type_by_name(name: *const c_char) -> i32 {
    if cfg!(nvidia)
        && !name.is_null()
        // SAFETY: 非空名称必须是调用者提供的完整 C 字符串。
        && unsafe { CStr::from_ptr(name) }
            .to_bytes()
            .eq_ignore_ascii_case(b"cuda")
    {
        2
    } else {
        0
    }
}
#[cfg(nvidia)]
static DEVICES: LazyLock<Mutex<HashMap<usize, i32>>> = LazyLock::new(Mutex::default);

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
    _device: super::cuvid::Device,
}
#[cfg(nvidia)]
unsafe extern "C" fn cleanup(_: *mut c_void, ptr: *mut u8) {
    if let Ok(mut map) = DEVICES.lock() {
        map.remove(&(ptr as usize));
    }
    // SAFETY: AVBuffer 最终引用独占此对象，按上层约定先运行回调再释放主上下文。
    unsafe {
        let mut owner = Box::from_raw(ptr.cast::<Owner>());
        if let Some(free) = owner.free {
            free(&mut *owner)
        }
    }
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
    // SAFETY: 输出指针在失败时必须清空。
    unsafe { *out = null_mut() }
    if flags != 0 || kind != 2 || !opts.is_null() {
        return -22;
    }
    #[cfg(not(nvidia))]
    {
        let _ = name;
        if cfg!(target_os = "macos") { -78 } else { -38 }
    }
    #[cfg(nvidia)]
    {
        let n = if name.is_null() {
            0
        } else {
            // SAFETY: 非空设备号为调用方持有的零结尾字符串。
            let Some(n) = unsafe { CStr::from_ptr(name) }
                .to_str()
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
            else {
                return -22;
            };
            i32::from(n)
        };
        let Ok(device) = super::cuvid::Device::new(n) else {
            return -19;
        };
        let mut owner = Box::new(Owner {
            class: null(),
            kind,
            hwctx: null_mut(),
            free: None,
            opaque: null_mut(),
            cuda: [device.ctx.cast(), null_mut(), null_mut()],
            _device: device,
        });
        owner.hwctx = owner.cuda.as_mut_ptr().cast();
        let ptr = Box::into_raw(owner).cast::<u8>();
        let Ok(mut map) = DEVICES.lock() else {
            // SAFETY: 尚未交给 AVBuffer，当前路径仍然独占。
            unsafe { drop(Box::from_raw(ptr.cast::<Owner>())) };
            return -5;
        };
        // SAFETY: 成功时 AVBuffer 接管整个 Owner，公开长度只覆盖 ABI 前缀。
        let buf =
            unsafe { crate::avformat::av_buffer_create(ptr, 40, Some(cleanup), null_mut(), 1) };
        if buf.is_null() {
            // SAFETY: AVBuffer 分配失败不取走所有权。
            unsafe { drop(Box::from_raw(ptr.cast::<Owner>())) }
            return -12;
        }
        map.insert(ptr as usize, n);
        // SAFETY: out 指向独占的输出槽位。
        unsafe { *out = buf };
        0
    }
}
pub(crate) unsafe fn device_index(p: *const BufferRef) -> Option<i32> {
    #[cfg(nvidia)]
    {
        // SAFETY: 上层须持有有效引用，设备地址再经本库注册表验证。
        let device = unsafe { p.as_ref() }?;
        DEVICES.lock().ok()?.get(&(device.data as usize)).copied()
    }
    #[cfg(not(nvidia))]
    {
        let _ = p;
        None
    }
}

#[path = "frames.rs"]
mod frames;

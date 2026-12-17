//! 设备注册与控制。只在私有注册函数明确提供完整 FFInputFormat 或 FFOutputFormat 时调用尾部回调。
//! Linux 内置设备枚举只读取系统设备节点，不打开音视频数据流。
use super::*;
use decoder::{AvFrame, av_frame_free};
use std::sync::{LazyLock, Mutex};
type ListFn = unsafe extern "C" fn(*mut Context, *mut List) -> i32;
type Control = unsafe extern "C" fn(*mut Context, i32, *mut c_void, usize) -> i32;
type Command = unsafe extern "C" fn(*mut Context, i32, i32, *mut c_void) -> i32;
type SetState = unsafe extern "C" fn(*mut Context, i32) -> i32;
type Timestamp = unsafe extern "C" fn(*mut Context, i32, *mut i64, *mut i64);
type Write = unsafe extern "C" fn(*mut Context, i32, *mut *mut AvFrame, u32) -> i32;
#[repr(C)]
struct Device {
    name: *mut c_char,
    desc: *mut c_char,
    types: *mut i32,
    count: i32,
}
#[repr(C)]
struct List {
    devices: *mut *mut Device,
    count: i32,
    default: i32,
}
#[repr(C)]
struct InputBackend {
    public: InputFormat,
    private: [u8; 64],
    state: Option<SetState>,
    command: Option<Command>,
    seek: *const c_void,
    list: Option<ListFn>,
}
#[repr(C)]
struct OutputPrefix {
    name: *const c_char,
    desc: *const c_char,
    mime: *const c_char,
    ext: *const c_char,
    defaults: [i32; 3],
    flags: i32,
    tags: *const c_void,
    class: *const Class,
}
#[repr(C)]
struct OutputBackend {
    public: OutputPrefix,
    private: [u8; 48],
    timestamp: Option<Timestamp>,
    control: Option<Control>,
    write: Option<Write>,
    list: Option<ListFn>,
}
const _: () = {
    assert!(std::mem::offset_of!(InputBackend, list) == 144);
    assert!(std::mem::offset_of!(OutputBackend, list) == 136);
};
#[derive(Clone, Copy, Default)]
struct Backend {
    ptr: *const c_void,
    name: *const c_char,
    category: i32,
    listen: Option<ListFn>,
    state: Option<SetState>,
    command: Option<Command>,
    timestamp: Option<Timestamp>,
    control: Option<Control>,
    write: Option<Write>,
}
// SAFETY: 仅保存进程期间有效、不可变的已注册格式表和函数指针。锁释放后才执行回调。
unsafe impl Send for Backend {}
static DEVICES: LazyLock<Mutex<Vec<Backend>>> = LazyLock::new(Default::default);
fn registered(ptr: *const c_void) -> Option<Backend> {
    DEVICES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|b| b.ptr == ptr)
        .copied()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_register_devices(
    out: *const *const OutputBackend,
    input: *const *const InputBackend,
) {
    let mut list = Vec::new();
    // SAFETY: 私有 ABI 要求两张表都以空指针结束且格式定义静态有效；读取时仅提取所需的函数指针。
    unsafe {
        if !out.is_null() {
            for i in 0..256 {
                let Some(b) = (*out.add(i)).as_ref() else {
                    break;
                };
                let Some(c) = b.public.class.as_ref() else {
                    continue;
                };
                list.push(Backend {
                    ptr: ptr::from_ref(b).cast(),
                    name: b.public.name,
                    category: c.category,
                    listen: b.list,
                    timestamp: b.timestamp,
                    control: b.control,
                    write: b.write,
                    ..Default::default()
                })
            }
        }
        if !input.is_null() {
            for i in 0..256 {
                let Some(b) = (*input.add(i)).as_ref() else {
                    break;
                };
                let Some(c) = b.public.priv_class.cast::<Class>().as_ref() else {
                    continue;
                };
                list.push(Backend {
                    ptr: ptr::from_ref(b).cast(),
                    name: b.public.name,
                    category: c.category,
                    listen: b.list,
                    command: b.command,
                    state: b.state,
                    ..Default::default()
                })
            }
        }
    }
    *DEVICES.lock().unwrap_or_else(|e| e.into_inner()) = list;
}

#[unsafe(no_mangle)]
extern "C" fn avdevice_register_all() {
    // 系统不含可枚举的节点时，保留调用方已经注册的后端。
    let mut registry = DEVICES.lock().unwrap_or_else(|e| e.into_inner());
    if registry.is_empty() {
        *registry = system_devices()
    }
}
fn system_devices() -> Vec<Backend> {
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    static AUDIO_IN: Class = class(c"ALSA input", 43);
    static AUDIO_OUT: Class = class(c"ALSA output", 42);
    static VIDEO: Class = class(c"Video4Linux2", 41);
    static INPUTS: std::sync::OnceLock<[Info; 3]> = std::sync::OnceLock::new();
    enum Info {
        Input(InputFormat),
        Output(OutputPrefix),
    }
    // SAFETY: 内置描述只持有只读静态名称与类指针，不依赖线程局部状态。
    unsafe impl Send for Info {}
    // SAFETY: 所有字段在 OnceLock 发布后不再修改。
    unsafe impl Sync for Info {}
    let input = |name: &'static CStr, c: &'static Class| {
        Info::Input(InputFormat {
            name: name.as_ptr(),
            long_name: c.name,
            flags: 1,
            extensions: null(),
            codec_tag: null(),
            priv_class: ptr::from_ref(c).cast(),
            mime_type: null(),
        })
    };
    let all = INPUTS.get_or_init(|| {
        [
            input(c"alsa", &AUDIO_IN),
            input(c"video4linux2,v4l2", &VIDEO),
            Info::Output(OutputPrefix {
                name: c"alsa".as_ptr(),
                desc: AUDIO_OUT.name,
                mime: null(),
                ext: null(),
                defaults: [65536, 0, 0],
                flags: 1,
                tags: null(),
                class: &AUDIO_OUT,
            }),
        ]
    });
    all.iter()
        .zip([43, 41, 42])
        .map(|(entry, category)| {
            let (ptr, name) = match entry {
                Info::Input(s) => (ptr::from_ref(s).cast(), s.name),
                Info::Output(s) => (ptr::from_ref(s).cast(), s.name),
            };
            Backend {
                ptr,
                name,
                category,
                listen: Some(system_list),
                ..Default::default()
            }
        })
        .collect()
}
unsafe extern "C" fn system_list(p: *mut Context, out: *mut List) -> i32 {
    // SAFETY: 该函数只由本模块经过上下文身份匹配后进入，输出在失败时由统一清理路径回收。
    unsafe {
        let Some(c) = p.as_ref() else { return EINVAL };
        let Some(list) = out.as_mut() else {
            return EINVAL;
        };
        let Some(dev) = registered(if c.iformat.is_null() {
            c.oformat
        } else {
            c.iformat.cast()
        }) else {
            return EINVAL;
        };
        let video = dev.category == 41;
        let dir = if video { "/dev" } else { "/dev/snd" };
        let paths = match std::fs::read_dir(dir) {
            Ok(paths) => paths,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return 0,
            Err(e) => return io_error(e),
        };
        for item in paths.flatten().take(4096) {
            let name = item.file_name();
            let name = name.to_string_lossy();
            let label = if video {
                if !name
                    .strip_prefix("video")
                    .is_some_and(|v| !v.is_empty() && v.bytes().all(|x| x.is_ascii_digit()))
                {
                    continue;
                }
                format!("{dir}/{name}")
            } else {
                let Some((card, dev)) = name
                    .strip_prefix("pcmC")
                    .and_then(|s| s.strip_suffix(if dev.category == 42 { 'p' } else { 'c' }))
                    .and_then(|s| s.split_once('D'))
                else {
                    continue;
                };
                format!("hw:{card},{dev}")
            };
            let Ok(label) = CString::new(label) else {
                continue;
            };
            let next = av_realloc_array(
                list.devices.cast(),
                list.count as usize + 1,
                size_of::<*mut Device>(),
            )
            .cast::<*mut Device>();
            if next.is_null() {
                return ENOMEM;
            }
            list.devices = next;
            let d = av_mallocz(size_of::<Device>()).cast::<Device>();
            if d.is_null() {
                return ENOMEM;
            }
            *next.add(list.count as usize) = d;
            list.count += 1;
            (*d).name = crate::avutil::av_strdup(label.as_ptr());
            (*d).desc = crate::avutil::av_strdup(label.as_ptr());
            (*d).types = av_mallocz(4).cast();
            if (*d).name.is_null() || (*d).desc.is_null() || (*d).types.is_null() {
                return ENOMEM;
            }
            (*d).types.write(i32::from(!video));
            (*d).count = 1;
        }
    }
    0
}
// 设备注册表也属于封装/解封装器枚举的尾部；选择时只借用全局表里的静态指针。
pub(in crate::avformat) fn lookup(input: bool, name: Option<&[u8]>, index: usize) -> *const c_void {
    DEVICES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|b| b.category & 1 == i32::from(input))
        .filter(|b| {
            name.is_none_or(|key| {
                if key.is_empty() || b.name.is_null() {
                    return false;
                }
                // SAFETY: 设备名按注册约定静态零终止，按逗号分隔别名。
                unsafe { CStr::from_ptr(b.name) }
                    .to_bytes()
                    .split(|&b| b == b',')
                    .any(|n| n.eq_ignore_ascii_case(key))
            })
        })
        .nth(index)
        .map_or(null(), |b| b.ptr)
}
fn next(previous: *const c_void, category: i32) -> *const c_void {
    let registry = DEVICES.lock().unwrap_or_else(|e| e.into_inner());
    let mut found = previous.is_null();
    for b in &*registry {
        if !found {
            found = b.ptr == previous;
            continue;
        }
        if b.category == category || b.category == 44 + (category & 1) {
            return b.ptr;
        }
    }
    null()
}
#[unsafe(no_mangle)]
extern "C" fn av_input_audio_device_next(p: *const c_void) -> *const c_void {
    next(p, 43)
}
#[unsafe(no_mangle)]
extern "C" fn av_output_audio_device_next(p: *const c_void) -> *const c_void {
    next(p, 42)
}
#[unsafe(no_mangle)]
extern "C" fn av_input_video_device_next(p: *const c_void) -> *const c_void {
    next(p, 41)
}
#[unsafe(no_mangle)]
extern "C" fn av_output_video_device_next(p: *const c_void) -> *const c_void {
    next(p, 40)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avdevice_free_list_devices(slot: *mut *mut List) {
    // SAFETY: 列表及每个条目和字符串均按公开约定由 av_malloc 系列分配。
    unsafe {
        if slot.is_null() {
            return;
        }
        let p = slot.replace(null_mut());
        let Some(list) = p.as_mut() else { return };
        for i in 0..list.count.max(0) as usize {
            let d = *list.devices.add(i);
            if !d.is_null() {
                av_free((*d).name.cast());
                av_free((*d).desc.cast());
                av_free((*d).types.cast());
                av_free(d.cast())
            }
        }
        av_free(list.devices.cast());
        av_free(p.cast());
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avdevice_list_devices(p: *mut Context, out: *mut *mut List) -> i32 {
    // SAFETY: 上下文和可写输出指针在设备查询期间有效，失败时回收已填充的部分列表。
    unsafe {
        if out.is_null() {
            return EINVAL;
        }
        *out = null_mut();
        let Some(c) = p.as_ref() else { return EINVAL };
        let Some(f) = registered(if c.oformat.is_null() {
            c.iformat.cast()
        } else {
            c.oformat
        })
        .and_then(|b| b.listen) else {
            return ENOSYS;
        };
        let list = av_mallocz(size_of::<List>()).cast::<List>();
        if list.is_null() {
            return ENOMEM;
        }
        (*list).default = -1;
        *out = list;
        let rc = f(p, list);
        if rc < 0 {
            avdevice_free_list_devices(out);
            return rc;
        }
        (*list).count
    }
}
unsafe fn list_named(
    ptr: *const c_void,
    name: *const c_char,
    options: *mut Dict,
    out: *mut *mut List,
    input: bool,
) -> i32 {
    // SAFETY: 只匹配已注册的设备描述。临时查询上下文在回调返回时销毁，设备列表由调用方保留。
    unsafe {
        if out.is_null() {
            return EINVAL;
        }
        *out = null_mut();
        let backend = if !ptr.is_null() {
            registered(ptr)
        } else {
            if name.is_null() {
                return EINVAL;
            }
            let name = CStr::from_ptr(name).to_bytes();
            DEVICES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|b| {
                    b.category & 1 == i32::from(input)
                        && !b.name.is_null()
                        && CStr::from_ptr(b.name)
                            .to_bytes()
                            .split(|&v| v == b',')
                            .any(|v| v == name)
                })
                .copied()
        };
        let Some(b) = backend else { return EINVAL };
        if !options.is_null() && crate::dict::av_dict_count(options) > 0 {
            return ENOSYS;
        }
        let p = avformat_alloc_context();
        if p.is_null() {
            return ENOMEM;
        }
        if input {
            (*p).iformat = b.ptr.cast()
        } else {
            (*p).oformat = b.ptr
        }
        let code = avdevice_list_devices(p, out);
        avformat_free_context(p);
        code
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avdevice_list_input_sources(
    device: *const c_void,
    name: *const c_char,
    opts: *mut Dict,
    out: *mut *mut List,
) -> i32 {
    // SAFETY: 设备、名称、选项和列表槽由调用者提供。
    unsafe { list_named(device, name, opts, out, true) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avdevice_list_output_sinks(
    device: *const c_void,
    name: *const c_char,
    opts: *mut Dict,
    out: *mut *mut List,
) -> i32 {
    // SAFETY: 输出设备与输入设备共用查询与回收边界。
    unsafe { list_named(device, name, opts, out, false) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avdevice_app_to_dev_control_message(
    p: *mut Context,
    id: i32,
    data: *mut c_void,
    len: usize,
) -> i32 {
    // SAFETY: 控制消息仅传递给已注册输出设备，其回调自行解释消息负载。
    unsafe {
        p.as_ref()
            .and_then(|c| registered(c.oformat))
            .and_then(|b| b.control)
            .map_or(ENOSYS, |f| f(p, id, data, len))
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avdevice_dev_to_app_control_message(
    p: *mut Context,
    id: i32,
    data: *mut c_void,
    len: usize,
) -> i32 {
    // SAFETY: 原样调用上层在 AVFormatContext 安装的消息回调。
    unsafe {
        p.as_ref()
            .and_then(|c| c.control)
            .map_or(ENOSYS, |f| f(p, id, data, len))
    }
}
unsafe fn play(p: *mut Context, paused: i32) -> i32 {
    // SAFETY: 先调用解封装器指定状态回调，否则交给已安装的 AVIO 暂停回调。
    unsafe {
        let Some(c) = p.as_ref() else { return EINVAL };
        if let Some(f) = registered(c.iformat.cast()).and_then(|b| b.state) {
            return f(p, paused);
        }
        if c.pb.is_null() {
            return ENOSYS;
        }
        avio::extra::avio_pause(c.pb.cast(), paused)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_read_play(p: *mut Context) -> i32 {
    // SAFETY: 输入上下文由调用方保持有效。
    unsafe { play(p, 0) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_read_pause(p: *mut Context) -> i32 {
    // SAFETY: 输入上下文由调用方保持有效。
    unsafe { play(p, 1) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_send_command(p: *mut Context, id: i32, data: *mut c_void) -> i32 {
    // SAFETY: 透传请求，不在命令调用完成后保留负载指针。
    unsafe {
        p.as_ref()
            .and_then(|c| registered(c.iformat.cast()))
            .and_then(|b| b.command)
            .map_or(ENOSYS, |f| f(p, 0, id, data))
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_receive_command_reply(
    p: *mut Context,
    id: i32,
    data: *mut *mut c_void,
) -> i32 {
    if data.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用者为命令回复提供一个可写指针槽。
    unsafe {
        p.as_ref()
            .and_then(|c| registered(c.iformat.cast()))
            .and_then(|b| b.command)
            .map_or(ENOSYS, |f| f(p, 1, id, data.cast()))
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_get_output_timestamp(
    p: *mut Context,
    idx: i32,
    dts: *mut i64,
    wall: *mut i64,
) -> i32 {
    if dts.is_null() || wall.is_null() {
        return EINVAL;
    }
    // SAFETY: 输出时间戳由实际设备写入，缺少回调时不伪造墙钟时间。
    unsafe {
        let Some(f) = p
            .as_ref()
            .and_then(|c| registered(c.oformat))
            .and_then(|b| b.timestamp)
        else {
            return ENOSYS;
        };
        f(p, idx, dts, wall);
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_write_uncoded_frame_query(p: *mut Context, i: i32) -> i32 {
    // SAFETY: 查询仅向已注册格式传递标志，不传递帧。
    unsafe {
        p.as_ref()
            .and_then(|c| registered(c.oformat))
            .and_then(|b| b.write)
            .map_or(ENOSYS, |f| f(p, i, null_mut(), 1))
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_write_uncoded_frame(
    p: *mut Context,
    i: i32,
    mut frame: *mut AvFrame,
) -> i32 {
    // SAFETY: 接管后由设备写入，若设备未取走帧所有权则在返回前统一释放。
    unsafe {
        let code = p
            .as_ref()
            .and_then(|c| registered(c.oformat))
            .and_then(|b| b.write)
            .map_or(ENOSYS, |f| f(p, i, &mut frame, 0));
        av_frame_free(&mut frame);
        code
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_interleaved_write_uncoded_frame(
    p: *mut Context,
    i: i32,
    mut frame: *mut AvFrame,
) -> i32 {
    // SAFETY: 单流设备没有重排需求，多流设备在实现重排前直接拒绝，仍需归还帧所有权。
    unsafe {
        if p.as_ref().is_some_and(|s| s.nb_streams > 1) {
            av_frame_free(&mut frame);
            return ENOSYS;
        }
        av_write_uncoded_frame(p, i, frame)
    }
}

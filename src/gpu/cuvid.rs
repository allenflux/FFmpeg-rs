//! NVDEC 同步送包，解析器按显示顺序回调。只在驱动调用期间压入 CUDA 上下文。
use super::*;
use mini_cuda::{
    CUcontext, CUresult,
    driver::{DriverApi, try_init_driver},
};
use mini_nvcodec::{CuvidApi, cuvid_sys::*};
use rff_core::{Error, Frame, Packet, PixelFormat, VideoFrame};
use std::{
    collections::VecDeque,
    ffi::c_void,
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::null_mut,
};

fn check(result: CUresult) -> rff_core::Result<()> {
    if result.0 == 0 {
        Ok(())
    } else {
        Err(Error::invalid(format!("CUDA/NVDEC 驱动错误 {}", result.0)))
    }
}
pub(crate) struct Device {
    api: &'static DriverApi,
    id: i32,
    pub(crate) ctx: CUcontext,
}
impl Device {
    pub(crate) fn new(ordinal: i32) -> Result<Self> {
        let api = try_init_driver().ok_or("无法加载 libcuda.so.1")?;
        if api.cuDevicePrimaryCtxRelease_v2.is_none() {
            return Err("CUDA 缺少释放主上下文的接口".into());
        }
        let mut id = 0;
        let mut ctx = null_mut();
        // SAFETY: 驱动表由加载器持有，输出地址在同步调用期间有效，成功后持有一次主上下文引用。
        unsafe {
            check((api.cuInit)(0))?;
            check((api.cuDeviceGet)(&mut id, ordinal))?;
            check((api.cuDevicePrimaryCtxRetain)(&mut ctx, id))?;
        }
        if ctx.is_null() {
            return Err("CUDA 没有返回有效的主上下文".into());
        }
        Ok(Self { api, id, ctx })
    }
    pub(crate) fn encoder_budget(&self, w: usize, h: usize) -> rff_core::Result<VideoBudget> {
        let _guard = self.enter()?;
        VideoBudget::surfaces(self.api, w, h, 8)
            .map_err(|_| Error::invalid("NVENC 表面超出显存预算"))
    }
    fn enter(&self) -> rff_core::Result<Current> {
        // SAFETY: 主上下文尚未释放，栈守卫离开当前线程前恢复宿主上下文。
        unsafe { check((self.api.cuCtxPushCurrent)(self.ctx))? };
        Ok(Current(self.api))
    }
}
struct Current(&'static DriverApi);
impl Drop for Current {
    fn drop(&mut self) {
        // SAFETY: 每个守卫只对应一次成功的 push。
        unsafe {
            (self.0.cuCtxPopCurrent)(&mut null_mut());
        }
    }
}
impl Drop for Device {
    fn drop(&mut self) {
        if let Some(release) = &self.api.cuDevicePrimaryCtxRelease_v2 {
            // SAFETY: 释放恰好一个由本对象 retain 的引用，不重置其他任务的上下文。
            unsafe {
                release(self.id);
            }
        }
    }
}
struct State {
    cu: &'static DriverApi,
    video: &'static CuvidApi,
    handle: CUvideodecoder,
    width: usize,
    height: usize,
    codec: cudaVideoCodec,
    frames: VecDeque<Frame>,
    surfaces: u8,
    budget: Option<VideoBudget>,
    coded: (u32, u32, i32, i32),
    // cuvidParseVideoData 可能吞掉回调返回的 0，须保留首次失败。
    failure: Option<Error>,
    decoded: u64,
    displayed: u64,
}
impl State {
    fn fail(&mut self, reason: impl Into<String>) -> i32 {
        if self.failure.is_none() {
            self.failure = Some(Error::invalid(reason.into()));
        }
        0
    }
    fn configure(&mut self, f: &CUVIDEOFORMAT) -> i32 {
        #[cfg(test)]
        eprintln!("NVDEC 序列 {f:?}");
        let a = &f.display_area;
        let (cw, ch) = (f.coded_width, f.coded_height);
        if cw == 0
            || ch == 0
            || cw > 16384
            || ch > 16384
            || a.left < 0
            || a.top < 0
            || a.right <= a.left
            || a.bottom <= a.top
            || a.right > cw as i32
            || a.bottom > ch as i32
            || f.codec != self.codec
            || f.bit_depth_luma_minus8 != 0
            || f.bit_depth_chroma_minus8 != 0
            || f.chroma_format != cudaVideoChromaFormat::YUV420
            || f.progressive_sequence == 0
        {
            return self.fail(format!("NVDEC 不支持此视频序列 {f:?}"));
        }
        let (w, h) = ((a.right - a.left) as usize, (a.bottom - a.top) as usize);
        let count = f.min_num_decode_surfaces.max(2);
        if (w | h) & 1 != 0
            || count > 32
            || cw as usize * ch as usize * 64 > crate::limits::memory_bytes()
        {
            return self.fail(format!(
                "NVDEC 非法尺寸或解码表面超出内存预算 {w}x{h}, {count}"
            ));
        }
        if !self.handle.is_null() {
            return if (self.width, self.height) == (w, h)
                && self.coded == (cw, ch, a.left, a.top)
                && count <= self.surfaces
            {
                i32::from(self.surfaces)
            } else {
                self.fail("NVDEC 不允许解码会话中途改变格式")
            };
        }
        let Ok(budget) =
            VideoBudget::surfaces(self.cu, cw as usize, ch as usize, count as usize + 2)
        else {
            return self.fail("NVDEC 解码表面超出显存预算");
        };
        // SAFETY: 所有保留字段必须置零，其他字段为整数、可空句柄或整数新类型。
        let mut info: CUVIDDECODECREATEINFO = unsafe { std::mem::zeroed() };
        info.CodecType = f.codec;
        info.ChromaFormat = f.chroma_format;
        info.ulWidth = cw.into();
        info.ulHeight = ch.into();
        info.ulMaxWidth = cw.into();
        info.ulMaxHeight = ch.into();
        info.ulTargetWidth = w as u64;
        info.ulTargetHeight = h as u64;
        info.ulNumDecodeSurfaces = count.into();
        info.ulNumOutputSurfaces = 1;
        info.OutputFormat = cudaVideoSurfaceFormat::NV12;
        info.ulCreationFlags = cudaVideoCreate_PreferCUVID;
        info.display_area = CUVIDRECT {
            left: a.left as i16,
            right: a.right as i16,
            top: a.top as i16,
            bottom: a.bottom as i16,
        };
        info.target_rect = CUVIDRECT {
            left: 0,
            right: w as i16,
            top: 0,
            bottom: h as i16,
        };
        let mut handle = null_mut();
        // SAFETY: 已核对编码尺寸、显示区域和位深，当前线程持有 CUDA 上下文。
        let rc = unsafe { (self.video.cuvidCreateDecoder)(&mut handle, &mut info) }.0;
        if rc != 0 {
            return self.fail(format!(
                "cuvidCreateDecoder 失败 {rc}，编码 {cw}x{ch}，显示 {w}x{h}，表面 {count}"
            ));
        }
        if handle.is_null() {
            return self.fail("cuvidCreateDecoder 返回空句柄");
        }
        self.budget = Some(budget);
        self.coded = (cw, ch, a.left, a.top);
        self.handle = handle;
        self.width = w;
        self.height = h;
        self.surfaces = count;
        i32::from(count)
    }
    fn display(&mut self, info: &CUVIDPARSERDISPINFO) -> i32 {
        let (w, h) = (self.width, self.height);
        let bytes = w * h * 3 / 2;
        if self.handle.is_null()
            || info.picture_index < 0
            || info.picture_index >= self.surfaces as i32
            || self.frames.len() >= 32
            || (self.frames.len() + 2) * bytes > crate::limits::memory_bytes() / 2
        {
            return 0;
        }
        // SAFETY: 无额外输出流或外部图像地址，全部保留位为零。
        let mut params: CUVIDPROCPARAMS = unsafe { std::mem::zeroed() };
        params.progressive_frame = 1;
        params.top_field_first = info.top_field_first;
        let (mut addr, mut pitch) = (0, 0);
        // SAFETY: 解码句柄和画面编号属于同一会话，输出映射在守卫析构前有效。
        let rc = unsafe {
            (self.video.cuvidMapVideoFrame64)(
                self.handle,
                info.picture_index,
                &mut addr,
                &mut pitch,
                &mut params,
            )
        }
        .0;
        if rc != 0 {
            return self.fail(format!("cuvidMapVideoFrame64 失败 {rc}"));
        }
        let _mapping = Surface(self.video, self.handle, addr);
        let pitch = pitch as usize;
        if pitch < w || pitch > 65536 || addr == 0 {
            return 0;
        }
        let n = pitch * (h + h / 2);
        if n > crate::limits::memory_bytes() / 4 {
            return 0;
        }
        if addr.checked_add(n as u64).is_none() || self.frames.try_reserve(1).is_err() {
            return 0;
        }
        let mut raw = Vec::<u8>::new();
        if raw.try_reserve_exact(n).is_err() {
            return 0;
        }
        raw.resize(n, 0);
        // SAFETY: NV12 的 Y 和 UV 使用相同 pitch，高度为 h 和 h/2，目标长度正好为 n。
        let rc = unsafe { (self.cu.cuMemcpyDtoH_v2)(raw.as_mut_ptr().cast(), addr, n) }.0;
        if rc != 0 {
            return self.fail(format!("NVDEC cuMemcpyDtoH_v2 失败 {rc}"));
        }
        let (mut y, mut u, mut v) = (Vec::new(), Vec::new(), Vec::new());
        if y.try_reserve_exact(w * h).is_err()
            || u.try_reserve_exact(w * h / 4).is_err()
            || v.try_reserve_exact(w * h / 4).is_err()
        {
            return 0;
        }
        for row in raw[..pitch * h].chunks_exact(pitch) {
            y.extend_from_slice(&row[..w])
        }
        for row in raw[pitch * h..].chunks_exact(pitch) {
            for &[a, b] in row[..w].as_chunks::<2>().0 {
                u.push(a);
                v.push(b)
            }
        }
        #[cfg(test)]
        if self.displayed < 3 {
            eprintln!("NVDEC 输出 {info:?}，pitch={pitch}");
        }
        self.displayed += 1;
        self.frames.push_back(Frame::Video(VideoFrame {
            width: w as u32,
            height: h as u32,
            format: PixelFormat::Yuv420p,
            planes: vec![y, u, v],
            strides: vec![w, w / 2, w / 2],
            pts: Some(info.timestamp),
        }));
        1
    }
}
struct Surface(&'static CuvidApi, CUvideodecoder, u64);
impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: 本对象只在映射成功时创建，所有退出路径都解除一次映射。
        unsafe {
            (self.0.cuvidUnmapVideoFrame64)(self.1, self.2);
        }
    }
}
unsafe extern "C" fn sequence(data: *mut c_void, f: *mut CUVIDEOFORMAT) -> i32 {
    if data.is_null() || f.is_null() {
        return 0;
    }
    // SAFETY: 解析器同步回调，用户数据地址稳定，描述在回调返回前有效。
    catch_unwind(AssertUnwindSafe(|| unsafe {
        (&mut *data.cast::<State>()).configure(&*f)
    }))
    .unwrap_or(0)
}
unsafe extern "C" fn decode(data: *mut c_void, p: *mut CUVIDPICPARAMS) -> i32 {
    if data.is_null() || p.is_null() {
        return 0;
    }
    // SAFETY: 图像参数由同一驱动的解析器提供，只在本次回调交给解码器。
    unsafe {
        let s = &mut *data.cast::<State>();
        if s.handle.is_null() {
            return s.fail("NVDEC 未收到有效参数集");
        }
        let rc = (s.video.cuvidDecodePicture)(s.handle, p).0;
        if rc != 0 {
            return s.fail(format!("cuvidDecodePicture 失败 {rc}"));
        }
        s.decoded += 1;
        1
    }
}
unsafe extern "C" fn display(data: *mut c_void, f: *mut CUVIDPARSERDISPINFO) -> i32 {
    if f.is_null() {
        return 1;
    }
    if data.is_null() {
        return 0;
    }
    // SAFETY: 同一解析器不会并发进入回调，遇到非法输入禁止异常展开越过 ABI。
    catch_unwind(AssertUnwindSafe(|| unsafe {
        let state = &mut *data.cast::<State>();
        if state.display(&*f) == 0 {
            return state.fail("NVDEC 映射参数异常或帧暂存区超出预算");
        }
        1
    }))
    .unwrap_or(0)
}
struct Decode {
    device: Device,
    parser: CUvideoparser,
    state: *mut State,
    video: &'static CuvidApi,
    finished: bool,
    error: Option<Error>,
    inputs: u64,
}
// SAFETY: 状态与驱动对象独占，每次调用都在当前线程压入对应 CUDA 上下文。
unsafe impl Send for Decode {}
impl Drop for Decode {
    fn drop(&mut self) {
        let _guard = self.device.enter();
        // SAFETY: 先停止同步解析器，再回收最后的回调数据及解码器。
        unsafe {
            if !self.parser.is_null() {
                (self.video.cuvidDestroyVideoParser)(self.parser);
            }
            let state = Box::from_raw(self.state);
            if !state.handle.is_null() {
                (self.video.cuvidDestroyDecoder)(state.handle);
            }
        }
    }
}
pub(crate) fn decoder(id: CodecId, device: i32) -> Result<Box<dyn Decoder>> {
    let codec = match id {
        CodecId::H264 => cudaVideoCodec::H264,
        CodecId::Hevc => cudaVideoCodec::HEVC,
        _ => return Err("NVDEC 只支持 H.264 与 HEVC".into()),
    };
    let device = Device::new(device)?;
    let video = mini_nvcodec::try_init_cuvid().ok_or("无法加载 libnvcuvid.so.1")?;
    let _guard = device.enter()?;
    let state = Box::into_raw(Box::new(State {
        cu: device.api,
        video,
        handle: null_mut(),
        width: 0,
        height: 0,
        codec,
        frames: VecDeque::new(),
        surfaces: 0,
        budget: None,
        coded: (0, 0, 0, 0),
        failure: None,
        decoded: 0,
        displayed: 0,
    }));
    let mut session = Decode {
        device,
        parser: null_mut(),
        state,
        video,
        finished: false,
        error: None,
        inputs: 0,
    };
    // SAFETY: 参数只包含可为零的整数、句柄与回调指针。
    let mut params: CUVIDPARSERPARAMS = unsafe { std::mem::zeroed() };
    params.CodecType = codec;
    params.ulMaxNumDecodeSurfaces = 1;
    params.ulMaxDisplayDelay = 1;
    params.pUserData = state.cast();
    params.pfnSequenceCallback = Some(sequence);
    params.pfnDecodePicture = Some(decode);
    params.pfnDisplayPicture = Some(display);
    // SAFETY: 注册的数据在销毁解析器之后才释放。回调均为同步调用。
    unsafe {
        check((video.cuvidCreateVideoParser)(
            &mut session.parser,
            &mut params,
        ))?
    }
    Ok(Box::new(session))
}
impl Decode {
    fn parse(&mut self, p: Option<&Packet>) -> rff_core::Result<()> {
        let _guard = self.device.enter()?;
        let mut packet = match p {
            Some(p) => CUVIDSOURCEDATAPACKET {
                flags: if p.pts.is_some() {
                    CUVID_PKT_TIMESTAMP
                } else {
                    0
                },
                payload: p.data.as_ptr(),
                payload_size: p.data.len() as u64,
                timestamp: p.pts.unwrap_or(0),
            },
            None => CUVIDSOURCEDATAPACKET {
                flags: CUVID_PKT_ENDOFSTREAM,
                payload: std::ptr::null(),
                payload_size: 0,
                timestamp: 0,
            },
        };
        // SAFETY: 同步解析时源切片没有移动，调用结束后驱动不再读取它。
        let rc = unsafe { (self.video.cuvidParseVideoData)(self.parser, &mut packet) };
        // SAFETY: 解析调用已结束，同步回调不会与读取状态重叠。
        let state = unsafe { &mut *self.state };
        if let Some(err) = state.failure.take() {
            return Err(err);
        }
        check(rc)?;
        if p.is_none() && self.inputs != 0 {
            #[cfg(test)]
            eprintln!(
                "NVDEC 包 {} 解码 {} 显示 {}",
                self.inputs, state.decoded, state.displayed
            );
            if state.displayed == 0 {
                return Err(Error::invalid(format!(
                    "NVDEC 排空无输出，输入 {} 包，解码 {} 帧，序列已配置 {}",
                    self.inputs,
                    state.decoded,
                    !state.handle.is_null()
                )));
            }
        }
        Ok(())
    }
}
impl Decoder for Decode {
    fn configure(&mut self, params: &rff_codec::CodecParams) -> rff_core::Result<()> {
        // MP4 解复用器默认输出 Annex B，但容器参数集也应单独送入解析器，
        // 以覆盖片段、非关键帧起始、参数集只存于 avcC/hvcC 等情况。
        let extra = &params.extradata;
        if extra.is_empty() {
            return Ok(());
        }
        if extra.len() > crate::limits::memory_bytes() / 64 {
            return Err(Error::invalid("NVDEC 视频参数集超出内存预算"));
        }
        let bytes = match (params.codec_id, extra[0]) {
            (CodecId::H264, 1) => {
                rff_format::avc::parse_avcc(extra)
                    .ok_or_else(|| Error::invalid("NVDEC 无效 avcC"))?
                    .headers_annexb
            }
            (CodecId::Hevc, 1) => {
                rff_format::hvc::parse_hvcc(extra)
                    .ok_or_else(|| Error::invalid("NVDEC 无效 hvcC"))?
                    .headers_annexb
            }
            _ => extra.clone(),
        };
        if !bytes.is_empty() {
            self.parse(Some(&Packet::from_data(0, bytes)))?;
        }
        Ok(())
    }

    fn send_packet(&mut self, p: &Packet) -> rff_core::Result<()> {
        if self.finished {
            return Err(Error::Eof);
        }
        if p.data.len() > crate::limits::memory_bytes() / 8 {
            return Err(Error::invalid("NVDEC 输入包超出内存预算"));
        }
        #[cfg(test)]
        if self.inputs == 0 {
            eprintln!(
                "NVDEC 首包 {} 字节 {:?}，pts={:?}",
                p.data.len(),
                &p.data[..p.data.len().min(12)],
                p.pts
            );
        }
        self.inputs += 1;
        self.parse(Some(p))
    }
    fn receive_frame(&mut self) -> rff_core::Result<Frame> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        // SAFETY: 只在解析调用返回后访问队列，回调不能与此借用重叠。
        unsafe { (*self.state).frames.pop_front() }.ok_or(if self.finished {
            Error::Eof
        } else {
            Error::Again
        })
    }
    fn flush(&mut self) {
        if !self.finished {
            self.finished = true;
            self.error = self.parse(None).err()
        }
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later
//! 软件 H.264 编码。关闭帧前瞻和 B 帧，单个上下文最多保留一个已编码但未被取走的包。
use super::*;
use crate::dict::{Dict, av_dict_get, av_dict_set};
use rusty_h264_common::{Profile, YuvFrame};
use rusty_h264_encoder::{Encoder, EncoderConfig, Pps, Preset, Sps};

const GLOBAL_HEADER: i32 = 1 << 22;
static ENCODER: Codec = Codec {
    name: c"h264".as_ptr(),
    long_name: c"H.264 / AVC (Rust)".as_ptr(),
    media_type: 0,
    id: H264,
    capabilities: 0,
    max_lowres: 0,
    skip_frame_fill_param: false,
    priv_class: ptr::null(),
    profiles: ptr::null(),
    wrapper_name: ptr::null(),
};

pub(super) fn descriptor() -> *const c_void {
    ptr::from_ref(&ENCODER).cast()
}

#[unsafe(no_mangle)]
extern "C" fn avcodec_find_encoder(id: i32) -> *const c_void {
    if id == H264 {
        descriptor()
    } else {
        let sub = subtitle::by_id(id, true);
        if !sub.is_null() {
            return sub;
        }
        audio::by_id(id, true)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_find_encoder_by_name(name: *const c_char) -> *const c_void {
    if name.is_null() {
        return ptr::null();
    }
    // SAFETY: 非空名称由调用方提供，必须是以零结尾的字符串。保留常用上层名称，描述符始终标明 Rust。
    let name = unsafe { CStr::from_ptr(name) };
    match name.to_bytes() {
        b"h264" | b"libx264" => descriptor(),
        _ => {
            let sub = subtitle::by_name(name, true);
            if !sub.is_null() {
                return sub;
            }
            let encoder = audio::by_name(name, true);
            if encoder.is_null() {
                hardware::find(name, true)
            } else {
                encoder
            }
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn av_codec_is_encoder(codec: *const c_void) -> i32 {
    i32::from(
        codec == descriptor()
            || matches!(
                hardware::identify(codec)
                    .or_else(|| audio::identify(codec))
                    .or_else(|| subtitle::identify(codec)),
                Some((true, _))
            ),
    )
}
#[unsafe(no_mangle)]
extern "C" fn av_codec_is_decoder(codec: *const c_void) -> i32 {
    i32::from(
        codec == avcodec_find_decoder(H264)
            || codec == avcodec_find_decoder(HEVC)
            || matches!(
                hardware::identify(codec)
                    .or_else(|| audio::identify(codec))
                    .or_else(|| subtitle::identify(codec)),
                Some((false, _))
            ),
    )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_codec_iterate(opaque: *mut *mut c_void) -> *const c_void {
    // SAFETY: 迭代状态引用由调用者单独持有，仅保存本库只读静态对象的地址。
    let Some(state) = (unsafe { opaque.as_mut() }) else {
        return ptr::null();
    };
    let mut all = [
        descriptor(),
        avcodec_find_decoder(H264),
        avcodec_find_decoder(HEVC),
    ]
    .into_iter()
    .chain(hardware::entries())
    .chain(audio::entries())
    .chain(subtitle::entries());
    if !state.is_null() {
        all.find(|&p| ptr::eq(p, *state));
    }
    let Some(next) = all.next() else {
        return ptr::null();
    };
    *state = next.cast_mut();
    next
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_get_supported_config(
    ctx: *const CodecContext,
    codec: *const c_void,
    config: i32,
    flags: u32,
    out: *mut *const c_void,
    count: *mut i32,
) -> i32 {
    static PIXELS: [i32; 2] = [0, -1];
    static HEVC_PIXELS: [i32; 3] = [0, 62, -1];
    if out.is_null() || flags != 0 {
        return EINVAL;
    }
    // SAFETY: 若未传描述符则从有效上下文读取，结果数组静态有效。
    unsafe {
        let codec = if codec.is_null() {
            ctx.as_ref().map_or(ptr::null(), |c| c.codec)
        } else {
            codec
        };
        if av_codec_is_encoder(codec) == 0 && av_codec_is_decoder(codec) == 0 {
            return EINVAL;
        }
        let (data, len) = if let Some((encode, id)) = audio::identify(codec) {
            match audio::supported(id, encode, config) {
                Ok(v) => v,
                Err(code) => return code,
            }
        } else {
            match config {
                0 if codec == avcodec_find_decoder(HEVC) => (HEVC_PIXELS.as_ptr().cast(), 2),
                0 => (PIXELS.as_ptr().cast(), 1),
                1 => (ptr::null(), 0),
                _ => return ENOSYS,
            }
        };
        out.write(data);
        if !count.is_null() {
            count.write(len);
        }
    }
    0
}

struct Compressed {
    data: Vec<u8>,
    pts: i64,
    duration: i64,
    key: bool,
}

enum Engine {
    Cpu(Box<Encoder>),
    Nv {
        backend: Box<dyn rff_codec::Encoder>,
        timing: VecDeque<(i64, i64)>,
    },
}

pub(super) struct Output {
    encoder: Engine,
    pending: Option<Compressed>,
    global: bool,
    drained: bool,
}

pub(super) unsafe fn open(c: &mut CodecContext, opts: *mut *mut Dict) -> Result<(), i32> {
    if c.encoder.is_some() {
        return Ok(());
    }
    if c.state.is_some()
        || !matches!(c.codec_id, 0 | H264)
        || c.pix_fmt != 0
        || c.width <= 0
        || c.height <= 0
        || (c.width | c.height) & 1 != 0
        || c.time_base.num <= 0
        || c.time_base.den <= 0
    {
        return Err(EINVAL);
    }
    if c.max_b_frames != 0 || c.color_range == 2 {
        return Err(ENOSYS);
    }
    check_size(c.width as u32, c.height as u32)?;
    let (w, h) = (c.width as usize, c.height as usize);
    let mut profile = c.profile;
    let mut preset = Preset::Fast;
    let mut qp = None;
    let mut bitrate = c.bit_rate;
    let mut gop = c.gop_size;
    let mut params = None;
    let mut consumed = Vec::new();
    // SAFETY: 字典中的值由字典持有，先读取解析所有配置，提交成功后再删除条目。
    if let Some(&dict) = unsafe { opts.as_ref() } {
        for key in [
            c"profile",
            c"preset",
            c"qp",
            c"crf",
            c"g",
            c"b",
            c"tune",
            c"x264-params",
        ] {
            // SAFETY: 读取阶段字典仍有效，查询命中时取出的值是以零结尾的字符串。
            let Some(entry) = (unsafe { av_dict_get(dict, key.as_ptr(), ptr::null(), 0).as_ref() })
            else {
                continue;
            };
            // SAFETY: 条目未被替换或移除，值由字典持有。
            let text = unsafe { CStr::from_ptr(entry.value) }
                .to_str()
                .map_err(|_| EINVAL)?;
            match key.to_bytes() {
                b"profile" => {
                    profile = match text {
                        "baseline" | "constrained_baseline" => 578,
                        "main" => 77,
                        "high" => 100,
                        _ => return Err(ENOSYS),
                    }
                }
                b"preset" => {
                    preset = match text {
                        "ultrafast" | "superfast" | "veryfast" | "faster" | "fast" => Preset::Fast,
                        "medium" | "balanced" => Preset::Balanced,
                        "slow" | "slower" | "veryslow" | "placebo" | "quality" => Preset::Quality,
                        _ => return Err(EINVAL),
                    }
                }
                b"qp" | b"crf" => {
                    qp = Some(text.parse::<u8>().ok().filter(|&v| v <= 51).ok_or(EINVAL)?)
                }
                b"g" => gop = text.parse::<i32>().map_err(|_| EINVAL)?,
                b"b" => bitrate = text.parse::<i64>().map_err(|_| EINVAL)?,
                b"tune" if text == "zerolatency" => {}
                b"x264-params" => {
                    params = Some(crate::avc_encoder::Parameters::parse(text).ok_or(EINVAL)?);
                }
                _ => continue,
            }
            consumed.push(key);
        }
    }
    let mut cfg = match profile {
        -99 | 66 | 578 => EncoderConfig::baseline(w, h),
        77 | 100 => {
            let mut cfg = EncoderConfig::new(w, h);
            cfg.profile = if profile == 77 {
                Profile::Main
            } else {
                Profile::High
            };
            cfg
        }
        _ => return Err(ENOSYS),
    };
    cfg.preset = preset;
    cfg.gop_size = u32::try_from(gop).map_err(|_| EINVAL)?.max(1);
    cfg.min_keyint = cfg.gop_size;
    cfg.bitrate = u32::try_from(bitrate).map_err(|_| EINVAL)?;
    cfg.framerate = if c.framerate.num > 0 && c.framerate.den > 0 {
        c.framerate.num as f32 / c.framerate.den as f32
    } else {
        c.time_base.den as f32 / c.time_base.num as f32
    };
    if let Some(q) = qp {
        cfg.qp = q;
        cfg.bitrate = 0;
    } else {
        crate::avc_encoder::configure_abr(&mut cfg);
    }
    if c.level > 0 {
        cfg.level_idc = c.level.try_into().map_err(|_| EINVAL)?;
    }
    cfg.mbtree = false;
    cfg.bframes = 0;
    cfg.lookahead = 0;
    cfg.scenecut = 0;
    if let Some(params) = params {
        params.apply(&mut cfg);
        // ABI 路径每次只暂存一个输出包。恒定质量模式下的多帧排空尚不能从该接口返回。
        if cfg.mbtree && cfg.bitrate == 0 {
            return Err(ENOSYS);
        }
    }
    if cfg.memory_estimate().total > crate::limits::memory_bytes() / 2 {
        return Err(ENOMEM);
    }
    let encoder = Box::new(Encoder::new(cfg).map_err(|_| ENOSYS)?);
    let global = c.flags & GLOBAL_HEADER != 0;
    let sps = Sps::from_config(encoder.config());
    if global {
        // 使用编码器最终生效的配置生成 SPS/PPS，写容器头前即可取得扩展数据。
        let mut bytes = sps.to_nal().to_annex_b();
        Pps::from_config(encoder.config())
            .to_nal()
            .write_annex_b(&mut bytes);
        let data = av_mallocz(bytes.len() + PADDING).cast::<u8>();
        if data.is_null() {
            return Err(ENOMEM);
        }
        // SAFETY: 新块包含头数据及规定的零填充，替换后旧块不再被引用。
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
            av_free(c.extradata.cast());
        }
        c.extradata = data;
        c.extradata_size = bytes.len() as i32;
    }
    for key in consumed {
        // SAFETY: 消费的键为静态常量，调用方允许移除已接受的配置。
        unsafe { av_dict_set(opts, key.as_ptr(), ptr::null(), 0) };
    }
    c.codec = descriptor();
    c.codec_type = 0;
    c.codec_id = H264;
    c.thread_count = 1;
    c.profile = if sps.profile_idc == 66 {
        578
    } else {
        sps.profile_idc.into()
    };
    c.level = sps.level_idc.into();
    c.gop_size = gop;
    c.bit_rate = bitrate;
    c.sw_pix_fmt = 0;
    c.coded_width = c.width;
    c.coded_height = c.height;
    c.encoder = Some(Output {
        encoder: Engine::Cpu(encoder),
        pending: None,
        global,
        drained: false,
    });
    Ok(())
}

pub(super) fn open_gpu(c: &mut CodecContext, opts: &rff_core::Dictionary) -> Result<(), i32> {
    if c.flags & GLOBAL_HEADER != 0 || c.max_b_frames != 0 || c.pix_fmt != 0 {
        return Err(ENOSYS);
    }
    if c.width <= 0
        || c.height <= 0
        || (c.width | c.height) & 1 != 0
        || c.time_base.num <= 0
        || c.time_base.den <= 0
    {
        return Err(EINVAL);
    }
    check_size(c.width as u32, c.height as u32)?;
    let fps = if c.framerate.num > 0 && c.framerate.den > 0 {
        (c.framerate.num as u32, c.framerate.den as u32)
    } else {
        (c.time_base.den as u32, c.time_base.num as u32)
    };
    let id = if c.codec_id == HEVC {
        CodecId::Hevc
    } else {
        CodecId::H264
    };
    let backend = crate::gpu::encoder(id, c.device, opts, fps).map_err(|_| ENOSYS)?;
    c.encoder = Some(Output {
        encoder: Engine::Nv {
            backend,
            timing: VecDeque::new(),
        },
        pending: None,
        global: false,
        drained: false,
    });
    Ok(())
}

impl Output {
    fn poll_gpu(&mut self) -> Result<(), i32> {
        let Engine::Nv { backend, timing } = &mut self.encoder else {
            return Ok(());
        };
        if self.pending.is_some() {
            return Ok(());
        }
        match backend.receive_packet() {
            Ok(packet) => {
                // NVENC 禁用了 B 帧，输入顺序就是输出顺序。
                let (pts, duration) = timing.pop_front().ok_or(INVALID)?;
                self.pending = Some(Compressed {
                    pts,
                    duration,
                    key: packet.flags.keyframe,
                    data: packet.data,
                });
                Ok(())
            }
            Err(Error::Again) => Ok(()),
            Err(err) => Err(media_error(err)),
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_send_frame(ctx: *mut CodecContext, frame: *const AvFrame) -> i32 {
    // SAFETY: 编码器在本次调用中由调用者独占，帧的各平面在调用结束前保持有效。
    let Some(c) = (unsafe { ctx.as_mut() }) else {
        return EINVAL;
    };
    guarded(|| {
        // SAFETY: 非空帧在本次调用期间持有其所有平面引用，软件和 NVENC 输入均要求主机内存。
        unsafe {
            if let Some(f) = frame.as_ref() {
                f.require_host()?;
            }
        }
        if let Some(audio) = c.audio.as_mut() {
            // SAFETY: 非空帧及音频数据在本次调用内有效，空帧表示排空。
            unsafe { audio.send_frame(frame.as_ref()) }?;
            if !frame.is_null() {
                c.frame_num = c.frame_num.saturating_add(1);
            }
            return Ok(());
        }
        let state = c.encoder.as_mut().ok_or(EINVAL)?;
        if state.drained {
            return Err(EOF);
        }
        // SAFETY: 空帧请求排空。流式配置没有帧前瞻或 B 帧，已生成的包仍可接收。
        let Some(f) = (unsafe { frame.as_ref() }) else {
            if let Engine::Nv { backend, .. } = &mut state.encoder {
                backend.flush();
            }
            state.drained = true;
            return Ok(());
        };
        state.poll_gpu()?;
        if state.pending.is_some() {
            return Err(AGAIN);
        }
        if f.width != c.width || f.height != c.height || f.format != 0 {
            return Err(EINVAL);
        }
        // SAFETY: 已核对编码尺寸和格式；按每行步幅读取，立即复制到独立内存。
        let v = unsafe { f.to_video() }?;
        let duration = if f.duration > 0 {
            f.duration
        } else if c.framerate.num > 0 && c.framerate.den > 0 {
            crate::av_rescale(
                1,
                i64::from(c.time_base.den) * i64::from(c.framerate.den),
                i64::from(c.time_base.num) * i64::from(c.framerate.num),
            )
            .max(1)
        } else {
            1
        };
        let encoder = match &mut state.encoder {
            Engine::Cpu(encoder) => encoder,
            Engine::Nv { backend, timing } => {
                if timing.len() >= 32 {
                    return Err(ENOMEM);
                }
                backend.send_frame(&Frame::Video(v)).map_err(media_error)?;
                timing.push_back((f.pts, duration));
                c.frame_num = c.frame_num.saturating_add(1);
                return Ok(());
            }
        };
        let [y, u, v] = <[Vec<u8>; 3]>::try_from(v.planes).map_err(|_| EINVAL)?;
        if f.pict_type == 1 {
            encoder.request_keyframe();
        }
        let mut data = encoder
            .try_encode(&YuvFrame {
                width: f.width as usize,
                height: f.height as usize,
                y,
                u,
                v,
            })
            .map_err(|_| INVALID)?;
        let nals = avc::split_annexb(&data);
        let key = nals.iter().any(|n| n[0] & 31 == 5);
        if key && state.global {
            let mut packet = Vec::new();
            for n in nals {
                if !matches!(n[0] & 31, 7 | 8) {
                    packet.extend_from_slice(&[0, 0, 0, 1]);
                    packet.extend_from_slice(n);
                }
            }
            data = packet;
        }
        if data.is_empty() {
            return Err(INVALID);
        }
        if data.len() > crate::limits::memory_bytes() / 8 {
            return Err(ENOMEM);
        }
        state.pending = Some(Compressed {
            data,
            pts: f.pts,
            duration,
            key,
        });
        c.frame_num = c.frame_num.saturating_add(1);
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_receive_packet(ctx: *mut CodecContext, pkt: *mut Packet) -> i32 {
    if pkt.is_null() {
        return EINVAL;
    }
    // SAFETY: 输出包必须已初始化，并在整个接收过程中由调用方独占。
    unsafe { av_packet_unref(pkt) };
    // SAFETY: 上下文与输出包互相独立，非空上下文由本库分配。
    let Some(c) = (unsafe { ctx.as_mut() }) else {
        return EINVAL;
    };
    guarded(|| {
        if let Some(audio) = c.audio.as_mut() {
            // SAFETY: 前面已检查 pkt 并重置为空包，调用方在接收期间独占输出包。
            return audio.receive_packet(unsafe { &mut *pkt });
        }
        let state = c.encoder.as_mut().ok_or(EINVAL)?;
        state.poll_gpu()?;
        let p = state
            .pending
            .as_ref()
            .ok_or(if state.drained { EOF } else { AGAIN })?;
        let len = i32::try_from(p.data.len()).map_err(|_| ENOMEM)?;
        // SAFETY: 新包带解码器填充，分配失败保留未取走的包供调用方重试。
        unsafe {
            let status = av_new_packet(pkt, len);
            if status < 0 {
                return Err(status);
            }
            ptr::copy_nonoverlapping(p.data.as_ptr(), (*pkt).data, p.data.len());
            (*pkt).pts = p.pts;
            (*pkt).dts = p.pts;
            (*pkt).flags = i32::from(p.key);
            (*pkt).duration = p.duration;
            (*pkt).time_base = c.time_base;
        }
        state.pending = None;
        Ok(())
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_encode_reconfigure(
    p: *mut CodecContext,
    opts: *mut *mut crate::dict::Dict,
) -> i32 {
    // SAFETY: 上下文由本库分配，字典只读验证，失败时不消耗任何选项。
    unsafe {
        if opts.is_null()
            || (*opts).is_null()
            || avcodec_is_open(p) == 0
            || av_codec_is_encoder((*p).codec) == 0
        {
            return EINVAL;
        }
        let codec = &*(*p).codec.cast::<Codec>();
        // 当前编码器均未声明 AV_CODEC_CAP_ENCODER_RECONF，不能以静默忽略参数代替重配。
        if codec.capabilities & 4 == 0 {
            return ENOSYS;
        }
        // 与原接口相同，若描述符声明可重配而实现中没有处理器，属于后端内部错误。
        -i32::from_le_bytes(*b"BUG!")
    }
}

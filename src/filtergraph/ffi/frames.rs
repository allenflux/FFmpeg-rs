use super::*;
pub(super) mod audio;
mod budget;
use crate::convert::scale::gray;
use budget::Reservation;
pub(super) struct OwnedFrame {
    pub(super) ptr: *mut AvFrame,
    _charge: Reservation,
}
impl OwnedFrame {
    fn new(charge: Reservation) -> Fallible<Self> {
        let ptr = av_frame_alloc();
        if ptr.is_null() {
            return Err(ENOMEM);
        }
        Ok(Self {
            ptr,
            _charge: charge,
        })
    }
    unsafe fn queued(payload: usize, input: &AvFrame) -> Fallible<Self> {
        // SAFETY: 输入帧及其所有元数据在本次提交期间由调用方持有。
        Self::new(unsafe {
            Reservation::acquire(
                payload,
                input.metadata.cast(),
                input.side_data,
                input.nb_side_data,
            )?
        })
    }
}
impl Drop for OwnedFrame {
    fn drop(&mut self) {
        // SAFETY: 队列中每个指针仅由一个守卫持有，已移动的帧壳也可单独释放。
        unsafe { av_frame_free(&mut self.ptr) }
    }
}

#[cfg(target_os = "macos")]
const AGAIN: i32 = -35;
#[cfg(not(target_os = "macos"))]
const AGAIN: i32 = -11;

unsafe fn graph<'a>(ctx: *mut Context, is_source: bool) -> Fallible<&'a mut RawGraph> {
    // SAFETY: 单个图内调用串行，调用者不会同时持有图和节点的其他可变引用。
    unsafe {
        let g = ctx.as_ref().ok_or(EINVAL)?.graph.as_mut().ok_or(EINVAL)?;
        if g.source.is_null() {
            return Err(EINVAL);
        }
        let valid = if is_source {
            if let Some(mix) = &g.audio_mix {
                mix.source_index(ctx).is_some()
            } else {
                ctx == g.source
            }
        } else {
            ctx == g.sink
        };
        if !valid {
            return Err(EINVAL);
        }
        Ok(g)
    }
}

unsafe fn submit(ctx: *mut Context, frame: *mut AvFrame, flags: i32) -> Fallible<()> {
    // SAFETY: 图和输入帧均在调用期间有效。先复制像素和属性，成功入队后才按标志转移所有权。
    unsafe {
        let g = graph(ctx, true)?;
        if g.audio_mix.is_some() {
            return audio::amix::submit(g, ctx, frame, flags);
        }
        if flags & !13 != 0 {
            return Err(EINVAL);
        }
        g.failed = 0;
        let Some(input) = frame.as_ref() else {
            g.eof = true;
            return Ok(());
        };
        if g.eof {
            return Err(EOF);
        }
        // 即便上层错误地将 CUDA 帧标记成软件格式，也禁止在 CPU 上访问显存。
        if input.format != 117
            && (!input.hw_frames_ctx.is_null()
                || input
                    .data
                    .iter()
                    .any(|&p| !p.is_null() && crate::gpu::is_surface(p)))
        {
            return Err(EINVAL);
        }
        // 显式设置的图级容量与进程自身的安全限额独立。原版先移动有
        // 引用计数的输入，再向连线提交，因此图级 ENOMEM 已接管该引用。
        if g.queued() >= g.queue_limit() {
            if flags & 8 == 0 && !input.buf[0].is_null() {
                av_frame_unref(frame);
            }
            return Err(ENOMEM);
        }
        commands::run(g, input.pts);
        if g.audio {
            return audio::submit(g, frame, flags);
        }
        let src = (*ctx).params;
        // 即使调用者要求跳过格式检查，也不能用错误的尺寸读取原始平面。
        if (input.width, input.height, input.format) != (src.w, src.h, src.format) {
            return Err(EINVAL);
        }
        if src.format == 117 {
            if !crate::gpu::valid_cuda_frame(input)
                || input.hw_frames_ctx.is_null()
                || src.hardware.is_null()
                || (*input.hw_frames_ctx).data
                    != (*src.hardware.cast::<crate::avformat::BufferRef>()).data
            {
                return Err(EINVAL);
            }
            if g.queue.len() >= 64 {
                return Err(AGAIN);
            }
            g.queue.try_reserve(1).map_err(|_| ENOMEM)?;
            // 显存已由帧池记账，这里仅保留帧引用和属性的主机内存额度。
            let output = OwnedFrame::queued(0, input)?;
            let n = av_frame_ref(output.ptr, frame);
            if n < 0 {
                return Err(n);
            }
            g.queue.push_back(output);
            if flags & 4 != 0 || g.contexts.len() == 2 {
                g.ready = g.queue.len();
            }
            g.failed = 0;
            if flags & 8 == 0 && !input.buf[0].is_null() {
                av_frame_unref(frame)
            }
            return Ok(());
        }
        budget::video(input)?;
        let pipeline = g.pipeline.as_mut().ok_or(EINVAL)?;
        let (w, h) = pipeline.size;
        // 为对齐后的行、平面边界和元数据留余量，限制积压。队列满时不接管调用者的帧。
        let bytes = (w as usize * 4 + 192) * h as usize;
        if g.queue.len() >= 64 {
            return Err(AGAIN);
        }
        g.queue.try_reserve(1).map_err(|_| ENOMEM)?;
        let output = OwnedFrame::queued(bytes, input)?;
        let link = &*(*g.sink).incoming[0];
        let f = output.ptr.as_mut().ok_or(ENOMEM)?;
        let limited = if input.color_range != 0 {
            input.color_range == 1
        } else {
            src.color_range != 2
        };
        if link.format == 8 {
            f.width = w as i32;
            f.height = h as i32;
            f.format = 8;
            let ret = crate::avformat::decoder::av_frame_get_buffer(f, 0);
            if ret < 0 {
                return Err(ret);
            }
        }
        let pts = if link.format == 8 && src.format == 0 && g.contexts.len() == 2 {
            // 直连时只需要一次转换，不复制输入到额外的 YUV 帧。颜色属性按帧优先。
            let space = if input.colorspace == 2 {
                src.colorspace
            } else {
                input.colorspace
            };
            let location = if input.chroma_location == 0 {
                src.chroma_location
            } else {
                input.chroma_location
            };
            gray::convert(input, f, space, limited, location)?;
            input.pts
        } else {
            let Some(video) = pipeline.apply(input.to_video()?).map_err(|_| EINVAL)? else {
                g.failed = 0;
                if flags & 8 == 0 && !input.buf[0].is_null() {
                    av_frame_unref(frame)
                }
                return Ok(());
            };
            let pts = video.pts.unwrap_or(i64::MIN);
            if link.format == 8 {
                // 显式滤镜图的颜色矩阵可能已变化。不将源矩阵再次套到滤镜输出上。
                let stride = *video.strides.first().ok_or(EINVAL)?;
                let plane = video.planes.first().ok_or(EINVAL)?;
                for y in 0..h as usize {
                    let start = y.checked_mul(stride).ok_or(EINVAL)?;
                    let end = start.checked_add(w as usize).ok_or(EINVAL)?;
                    let row = plane.get(start..end).ok_or(EINVAL)?;
                    let dst = std::slice::from_raw_parts_mut(
                        f.data[0].add(y * f.linesize[0] as usize),
                        w as usize,
                    );
                    gray::expand_luma(row, dst, limited);
                }
            } else {
                f.fill(video)?
            }
            pts
        };
        let code = crate::avformat::decoder::av_frame_copy_props(output.ptr, frame);
        if code < 0 {
            return Err(code);
        }
        let f = &mut *output.ptr;
        if g.stack {
            f.duration = 0;
        }
        f.pts = pts;
        f.best_effort_timestamp = pts;
        if link.sar.num != 0 || f.sample_aspect_ratio.num == 0 {
            f.sample_aspect_ratio = link.sar
        }
        if f.chroma_location == 0 {
            f.chroma_location = src.chroma_location;
        }
        if f.alpha_mode == 0 {
            f.alpha_mode = link.alpha_mode;
        }
        if link.format == 8 || f.color_range == 0 {
            f.color_range = link.color_range
        }
        if link.format == 8 || f.colorspace == 2 {
            f.colorspace = link.colorspace
        }
        g.queue.push_back(output);
        if flags & 4 != 0 || g.contexts.len() == 2 {
            g.ready = g.queue.len();
        }
        g.failed = 0;
        if flags & 8 == 0 && !input.buf[0].is_null() {
            av_frame_unref(frame)
        }
        Ok(())
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffersrc_add_frame_flags(
    ctx: *mut Context,
    frame: *mut AvFrame,
    flags: i32,
) -> i32 {
    // SAFETY: 调用者提供有效源端；非空帧的平面和引用在提交期间有效。
    status(|| unsafe { submit(ctx, frame, flags) })
}
#[unsafe(no_mangle)]
pub(in crate::filtergraph::ffi) unsafe extern "C" fn av_buffersrc_add_frame(
    ctx: *mut Context,
    frame: *mut AvFrame,
) -> i32 {
    // SAFETY: 本入口允许在提交成功后释放原帧引用。
    unsafe { av_buffersrc_add_frame_flags(ctx, frame, 0) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffersrc_write_frame(ctx: *mut Context, frame: *const AvFrame) -> i32 {
    // SAFETY: KEEP_REF 阻止释放或修改只读输入帧。转换仅用于复用统一的提交入口。
    unsafe { av_buffersrc_add_frame_flags(ctx, frame.cast_mut(), 8) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffersrc_close(ctx: *mut Context, _pts: i64, flags: u32) -> i32 {
    // SAFETY: 直接关闭源端不重置失败计数。推送模式下已生成帧都可被非阻塞读取。
    status(|| unsafe {
        let g = graph(ctx, true)?;
        if g.audio_mix.is_some() {
            return audio::amix::close(g, ctx, flags);
        }
        g.eof = true;
        if flags & 4 != 0 {
            g.ready = g.queue.len();
        }
        Ok(())
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffersrc_get_nb_failed_requests(ctx: *mut Context) -> u32 {
    // SAFETY: 调用者保证源端在查询期间仍由图持有。
    unsafe {
        graph(ctx, true).map_or(0, |g| {
            if let Some(mix) = &g.audio_mix {
                mix.source_index(ctx).map_or(0, |i| mix.source_failed[i])
            } else {
                g.failed
            }
        })
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffersrc_get_status(ctx: *mut Context) -> i32 {
    // SAFETY: 查询期间不允许另一个线程销毁或修改图。
    // 9.1 的源端使用 AVERROR(EOF)，与接收端 AVERROR_EOF 的整数值不同。
    unsafe {
        graph(ctx, true).map_or(EINVAL, |g| {
            if let Some(mix) = &g.audio_mix {
                mix.source_index(ctx)
                    .map_or(EINVAL, |i| i32::from(mix.source_eof[i]))
            } else {
                i32::from(g.eof)
            }
        })
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffersink_get_frame_flags(
    ctx: *mut Context,
    frame: *mut AvFrame,
    flags: i32,
) -> i32 {
    // SAFETY: 调用者独占输出帧。预览时增加引用，正常消费时从队列中移出原引用。
    status(|| unsafe {
        let g = graph(ctx, false)?;
        if (frame.is_null() && flags & 1 == 0) || flags & !3 != 0 {
            return Err(EINVAL);
        }
        if g.audio {
            return audio::read(g, frame, (*ctx).samples, flags);
        }
        if flags & 2 != 0 && g.ready == 0 && !g.queue.is_empty() {
            return Err(AGAIN);
        }
        if !g.peeked && g.branch_peak > g.queue_limit() && !g.queue.is_empty() {
            g.queue.pop_front();
            g.ready = g.ready.saturating_sub(1);
            return Err(ENOMEM);
        }
        let Some(front) = g.queue.front() else {
            if g.eof {
                return Err(EOF);
            }
            if flags & 2 == 0 {
                g.failed = g.failed.saturating_add(g.requests.max(1))
            }
            return Err(AGAIN);
        };
        if flags & 1 != 0 {
            g.ready = g.ready.max(1);
            g.peeked = true;
            if frame.is_null() {
                return Ok(());
            }
            let result = av_frame_ref(frame, front.ptr);
            if result < 0 {
                return Err(result);
            }
        } else {
            g.ready = g.ready.saturating_sub(1);
            g.peeked = false;
            let owned = g.queue.pop_front().ok_or(AGAIN)?;
            av_frame_unref(frame);
            av_frame_move_ref(frame, owned.ptr);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub(in crate::filtergraph::ffi) unsafe extern "C" fn av_buffersink_get_frame(
    ctx: *mut Context,
    frame: *mut AvFrame,
) -> i32 {
    // SAFETY: 使用默认的所有权转移模式，输出帧由调用者独占。
    unsafe { av_buffersink_get_frame_flags(ctx, frame, 0) }
}

macro_rules! sink_getter {
    ($name:ident,$field:ident,$ty:ty,$default:expr) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $name(ctx: *const Context) -> $ty {
            // SAFETY: 读取当前仍然存活的接收端的唯一输入连线。
            unsafe {
                let Some(c) = ctx.as_ref() else {
                    return $default;
                };
                c.incoming[0].as_ref().map_or($default, |link| link.$field)
            }
        }
    };
}
sink_getter!(av_buffersink_get_w, w, i32, 0);
sink_getter!(av_buffersink_get_h, h, i32, 0);
sink_getter!(av_buffersink_get_type, media, i32, -1);
sink_getter!(av_buffersink_get_format, format, i32, -1);
sink_getter!(av_buffersink_get_time_base, tb, Ratio, ZERO);
sink_getter!(av_buffersink_get_sample_aspect_ratio, sar, Ratio, ZERO);
sink_getter!(av_buffersink_get_colorspace, colorspace, i32, 2);
sink_getter!(av_buffersink_get_color_range, color_range, i32, 0);
sink_getter!(av_buffersink_get_alpha_mode, alpha_mode, i32, 0);
sink_getter!(av_buffersink_get_chroma_location, chroma_location, i32, 0);

#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffersink_get_frame_rate(ctx: *const Context) -> Ratio {
    // SAFETY: 图在查询期间持有源端和接收端，源端为空时返回未知帧率。
    unsafe {
        let Some(c) = ctx.as_ref() else { return ZERO };
        (*c.graph).source.as_ref().map_or(ZERO, |s| s.params.fps)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_graph_request_oldest(graph: *mut RawGraph) -> i32 {
    // SAFETY: 调用者提供独占的图，查询时可以更新请求失败次数。
    let Some(g) = (unsafe { graph.as_mut() }) else {
        return EINVAL;
    };
    if g.source.is_null() {
        return EINVAL;
    }
    if g.audio {
        // SAFETY: 配置后图持有接收端，预览只在图内保留合并后的帧。
        return status(|| unsafe { audio::read(g, null_mut(), (*g.sink).samples, 1) });
    }
    if !g.queue.is_empty() {
        g.ready = g.ready.max(1);
        g.peeked = true;
        return 0;
    }
    if g.eof {
        return EOF;
    }
    g.failed = g.failed.saturating_add(g.requests.max(1));
    AGAIN
}

sink_getter!(av_buffersink_get_sample_rate, sample_rate, i32, 0);

#[unsafe(no_mangle)]
unsafe extern "C" fn avfilter_link_get_hw_frames_ctx(link: *mut Link) -> *mut c_void {
    // SAFETY: 仅在已协商的硬件帧链上借用源端持有的帧池引用。
    unsafe {
        let Some(link) = link.as_ref() else {
            return null_mut();
        };
        if link.format != 117 {
            return null_mut();
        }
        let g = &*(*link.src).graph;
        g.source.as_ref().map_or(null_mut(), |c| c.params.hardware)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffersink_get_hw_frames_ctx(ctx: *const Context) -> *mut c_void {
    // SAFETY: 返回引用归图所有，调用者不得释放。
    unsafe {
        ctx.as_ref().map_or(null_mut(), |c| {
            avfilter_link_get_hw_frames_ctx(c.incoming[0])
        })
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_buffersink_get_side_data(
    ctx: *const Context,
    count: *mut i32,
) -> *mut c_void {
    // SAFETY: 附加数据由源端帧持有，输出仅借用图内保存的深复制结果。
    unsafe {
        let Some(link) = ctx.as_ref().and_then(|c| c.incoming[0].as_ref()) else {
            return null_mut();
        };
        if !count.is_null() {
            *count = link.nb_side_data
        }
        link.side_data
    }
}
pub(super) unsafe fn copy_side_data(param: &Params) -> Fallible<Option<OwnedFrame>> {
    if param.nb_side_data == 0 {
        return Ok(None);
    }
    if !(1..=1024).contains(&param.nb_side_data) || param.side_data.is_null() {
        return Err(EINVAL);
    }
    // SAFETY: 临时帧只借用调用方条目，复制后立即解除借用，真正持有副本的是目标帧。
    unsafe {
        let source = OwnedFrame::new(Reservation::default())?;
        let dest = OwnedFrame::new(Reservation::acquire(
            0,
            ptr::null(),
            param.side_data.cast(),
            param.nb_side_data,
        )?)?;
        (*source.ptr).side_data = param.side_data.cast();
        (*source.ptr).nb_side_data = param.nb_side_data;
        let n = crate::avformat::decoder::av_frame_copy_props(dest.ptr, source.ptr);
        (*source.ptr).side_data = null_mut();
        (*source.ptr).nb_side_data = 0;
        if n < 0 {
            return Err(n);
        }
        Ok(Some(dest))
    }
}

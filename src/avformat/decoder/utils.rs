// SPDX-License-Identifier: LGPL-2.1-or-later
//! 常用编解码参数查询及上层直接提供音频缓冲的接口。
use super::*;
use crate::convert::sample::{
    av_sample_fmt_is_planar, av_samples_fill_arrays, av_samples_get_buffer_size,
};

#[unsafe(no_mangle)]
extern "C" fn avcodec_get_type(id: i32) -> i32 {
    // 编解码类型与当前构建有无可用编解码器无关，保留相应枚举段里的空洞。
    match id {
        1..=276 | 98307..=98309 | 98316 | 135169..=135170 => 0,
        65536..=65552
        | 65554..=65574
        | 69632..=69695
        | 73728..=73729
        | 77824..=77825
        | 81920..=81928
        | 86016..=86125
        | 135171 => 1,
        98304..=98306 | 98310..=98315 | 98317..=98318 | 131072 => 2,
        94208..=94234 => 3,
        _ => -1,
    }
}

#[unsafe(no_mangle)]
extern "C" fn av_get_pcm_codec(fmt: i32, be: i32) -> i32 {
    let big = match be {
        0 => false,
        1 => true,
        _ => cfg!(target_endian = "big"),
    };
    match fmt {
        0 | 5 => 65541,
        1 | 6 => 65536 + i32::from(big),
        2 | 7 => 65544 + i32::from(big),
        3 | 8 => 65557 - i32::from(big),
        4 | 9 => 65559 - i32::from(big),
        11 => 65567 + i32::from(big),
        _ => 0,
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_get_exact_bits_per_sample(id: i32) -> i32 {
    match id {
        86112 => 1,
        69636
        | 69644
        | 69646
        | 69651
        | 69655
        | 69660..=69661
        | 69664
        | 69670
        | 69674..=69675
        | 69677..=69678
        | 69690
        | 69694
        | 86070..=86071 => 4,
        65540..=65543 | 65563 | 65571..=65572 | 69692 | 81924 | 81926..=81928 | 86089..=86092 => 8,
        65536..=65539 | 65554 | 65566 => 16,
        65548..=65552 | 65564 => 24,
        65544..=65547 | 65556 | 65557 | 65565 | 65569 | 65570 => 32,
        65558 | 65559 | 65567 | 65568 => 64,
        _ => 0,
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_get_bits_per_sample(id: i32) -> i32 {
    match id {
        69649 | 69695 | 86123 => 2,
        69648 => 3,
        69632..=69633 | 69638 | 69645 | 69647 | 69684 => 4,
        _ => av_get_exact_bits_per_sample(id),
    }
}

fn duration(id: i32, rate: i32, ch: i32, frame: i32, bytes: i32) -> i32 {
    let bits = av_get_exact_bits_per_sample(id);
    if bits > 0 && (1..32768).contains(&ch) && bytes > 0 {
        return i32::try_from(i64::from(bytes) * 8 / i64::from(ch * bits)).unwrap_or(0);
    }
    match id {
        69632 => 64,
        // AMR-NB、RA288、GSM、QCELP 和 EVRC 每帧均为 160 个样本。
        73728 | 77825 | 86034 | 86040 | 86087 => 160,
        73729 | 86046 => 320,
        86062 => 512,
        86055 => 2048,
        86116 => 1024,
        86016 => 1152,
        86019 => 1536,
        86058 => 384,
        86017 if rate > 0 => {
            if rate <= 24000 {
                576
            } else {
                1152
            }
        }
        _ if frame > 1 && bytes > 0 => frame,
        _ => 0,
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_get_audio_frame_duration(c: *const CodecContext, bytes: i32) -> i32 {
    // SAFETY: 仅读取调用方在本次调用期间持有的上下文。
    unsafe { c.as_ref() }.map_or(0, |p| {
        duration(
            p.codec_id,
            p.sample_rate,
            p.ch_layout.nb_channels,
            p.frame_size,
            bytes,
        )
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_get_audio_frame_duration2(c: *const Parameters, bytes: i32) -> i32 {
    // SAFETY: 仅读取流参数的公开字段。
    unsafe { c.as_ref() }.map_or(0, |p| {
        duration(
            p.codec_id,
            p.sample_rate,
            p.ch_layout.nb_channels,
            p.frame_size,
            bytes,
        )
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_fill_audio_frame(
    frame: *mut AvFrame,
    ch: i32,
    fmt: i32,
    data: *const u8,
    bytes: i32,
    align: i32,
) -> i32 {
    // SAFETY: 外部缓冲由调用者持有，不接管释放权。写入平面地址前先核对总字节数。
    unsafe {
        let Some(f) = frame.as_mut() else {
            return EINVAL;
        };
        let required = av_samples_get_buffer_size(null_mut(), ch, f.nb_samples, fmt, align);
        if data.is_null()
            || required < 0
            || bytes < required
            || !f.buf[0].is_null()
            || !f.extended_buf.is_null()
            || !(1..=64).contains(&ch)
        {
            return EINVAL;
        }
        // 扩展声道只分配平面地址表，音频数据仍归调用者。先完整校验，再替换原表。
        let mut planes = [null_mut(); 64];
        let mut stride = 0;
        let result = av_samples_fill_arrays(
            planes.as_mut_ptr(),
            &mut stride,
            data,
            ch,
            f.nb_samples,
            fmt,
            align,
        );
        if result < 0 {
            return result;
        }
        let extended = if ch > 8 && av_sample_fmt_is_planar(fmt) != 0 {
            let table =
                crate::avutil::av_calloc(ch as usize, size_of::<*mut u8>()).cast::<*mut u8>();
            if table.is_null() {
                return ENOMEM;
            }
            ptr::copy_nonoverlapping(planes.as_ptr(), table, ch as usize);
            table
        } else {
            f.data.as_mut_ptr()
        };
        if f.extended_data != f.data.as_mut_ptr() {
            av_free(f.extended_data.cast());
        }
        f.extended_data = extended;
        f.data.copy_from_slice(&planes[..8]);
        f.linesize[0] = stride;
        result
    }
}

#[cfg(test)]
#[test]
fn external_audio_tables_rollback_on_allocation_failure() {
    use crate::avutil::{av_max_alloc, isolated};
    isolated(|| {
        // SAFETY: 样本缓冲的生命周期覆盖所有帧引用。仅由本测试更改分配上限。
        unsafe {
            let mut frame = av_frame_alloc();
            assert!(!frame.is_null());
            (*frame).nb_samples = 10;
            let samples = [0u8; 480];
            assert_eq!(
                avcodec_fill_audio_frame(frame, 10, 8, samples.as_ptr(), 480, 1),
                400
            );
            let table = (*frame).extended_data;
            assert_eq!(*table.add(9), samples.as_ptr().add(360).cast_mut());
            av_max_alloc(1);
            assert_eq!(
                avcodec_fill_audio_frame(frame, 12, 8, samples.as_ptr(), 480, 1),
                ENOMEM
            );
            av_max_alloc(i32::MAX as usize);
            assert_eq!(table, (*frame).extended_data);
            assert_eq!(
                avcodec_fill_audio_frame(frame, 2, 1, samples.as_ptr(), 480, 1),
                40
            );
            assert_eq!((*frame).extended_data, (*frame).data.as_mut_ptr());
            av_frame_free(&mut frame);
        }
    });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_default_get_buffer2(
    ctx: *const CodecContext,
    frame: *mut AvFrame,
    _flags: i32,
) -> i32 {
    // SAFETY: 上下文只读，帧为调用方持有的未分配目标。硬件帧不得写入 CPU 缓冲。
    unsafe {
        let Some(c) = ctx.as_ref() else { return EINVAL };
        if !c.hw_frames_ctx.is_null() {
            return ENOSYS;
        }
        av_frame_get_buffer(frame, 0)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_default_get_encode_buffer(
    _ctx: *const CodecContext,
    pkt: *mut Packet,
    _flags: i32,
) -> i32 {
    // SAFETY: 调用方已填写 size，申请带尾部零填充的包体，保留原有时间戳等其他字段。
    unsafe {
        let Some(p) = pkt.as_mut() else { return EINVAL };
        if !p.buf.is_null()
            || !p.data.is_null()
            || !(0..=i32::MAX - PADDING as i32).contains(&p.size)
        {
            return EINVAL;
        }
        let buf = av_buffer_allocz(p.size as usize + PADDING);
        if buf.is_null() {
            return ENOMEM;
        }
        p.buf = buf;
        p.data = (*buf).data;
        0
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_xiphlacing(out: *mut u8, value: u32) -> u32 {
    if out.is_null() {
        return 0;
    }
    let n = value / 255;
    // SAFETY: 按 Xiph 长度编码约定，调用方预留 value / 255 + 1 字节。
    unsafe {
        ptr::write_bytes(out, 255, n as usize);
        *out.add(n as usize) = (value % 255) as u8;
    }
    n + 1
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_cpb_properties_alloc(size: *mut usize) -> *mut c_void {
    let bytes = 5 * size_of::<u64>();
    let p = av_mallocz(bytes);
    if !p.is_null() {
        // SAFETY: 四个 64 位速率、缓冲区字段后紧跟 64 位延迟值。
        unsafe {
            *p.cast::<u64>().add(4) = u64::MAX;
            if !size.is_null() {
                *size = bytes
            }
        }
    }
    p
}

unsafe fn padded(slot: *mut c_void, capacity: *mut u32, min: usize, clear: bool) {
    if slot.is_null() || capacity.is_null() {
        return;
    }
    // SAFETY: 传入的指针槽与容量变量相互独立，由调用方持有。
    unsafe {
        let Some(total) = min.checked_add(PADDING) else {
            crate::avutil::av_freep(slot);
            *capacity = 0;
            return;
        };
        crate::avutil::av_fast_mallocz(slot, capacity, total);
        let p = slot.cast::<*mut u8>().read_unaligned();
        if !p.is_null() {
            if clear {
                ptr::write_bytes(p, 0, total)
            } else {
                ptr::write_bytes(p.add(min), 0, PADDING)
            }
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_fast_padded_malloc(slot: *mut c_void, capacity: *mut u32, min: usize) {
    // SAFETY: 复用已有缓冲，只清零解码要求的尾部。
    unsafe { padded(slot, capacity, min, false) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_fast_padded_mallocz(slot: *mut c_void, capacity: *mut u32, min: usize) {
    // SAFETY: 复用已有缓冲时连同前段也清零。
    unsafe { padded(slot, capacity, min, true) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn avcodec_default_execute(
    ctx: *mut CodecContext,
    func: Option<unsafe extern "C" fn(*mut CodecContext, *mut c_void) -> i32>,
    arg: *mut c_void,
    ret: *mut i32,
    count: i32,
    stride: i32,
) -> i32 {
    let Some(func) = func else { return EINVAL };
    if count < 0 || stride < 0 || count > 1 && stride > 0 && arg.is_null() {
        return EINVAL;
    }
    // SAFETY: 逐个同步调用，不创建额外线程，调用方保证参数数组与可选输出数组足够长。
    unsafe {
        for i in 0..count as usize {
            let result = func(ctx, arg.wrapping_byte_add(i * stride as usize));
            if !ret.is_null() {
                ret.add(i).write(result)
            }
        }
    }
    0
}
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn avcodec_default_execute2(
    ctx: *mut CodecContext,
    func: Option<unsafe extern "C" fn(*mut CodecContext, *mut c_void, i32, i32) -> i32>,
    arg: *mut c_void,
    ret: *mut i32,
    count: i32,
) -> i32 {
    let Some(func) = func else { return EINVAL };
    if count < 0 {
        return EINVAL;
    }
    // SAFETY: 回调使用同一参数和线程编号 0，各任务结果按下标写回。
    unsafe {
        for i in 0..count {
            let result = func(ctx, arg, i, 0);
            if !ret.is_null() {
                ret.add(i as usize).write(result)
            }
        }
    }
    0
}

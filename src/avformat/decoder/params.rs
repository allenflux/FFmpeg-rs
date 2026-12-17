// SPDX-License-Identifier: LGPL-2.1-or-later
//! 编解码参数的所有权独立于流和上下文。复制时先准备新副本，再替换旧值。
use super::*;

impl Parameters {
    pub(super) fn empty() -> Self {
        // SAFETY: 本 C 结构只包含整数、裸指针和由它们组成的子结构，允许全零。
        let mut p: Self = unsafe { std::mem::zeroed() };
        p.codec_type = -1;
        p.format = -1;
        p.color_primaries = 2;
        p.color_trc = 2;
        p.color_space = 2;
        p.sample_aspect_ratio = ZERO;
        p.framerate = ZERO;
        p.profile = -99;
        p.level = -99;
        p
    }
}

#[unsafe(no_mangle)]
pub(in crate::avformat) extern "C" fn avcodec_parameters_alloc() -> *mut Parameters {
    let p = av_mallocz(size_of::<Parameters>()).cast::<Parameters>();
    if !p.is_null() {
        // SAFETY: 刚分配了对齐的完整参数空间。
        unsafe { p.write(Parameters::empty()) };
    }
    p
}

#[unsafe(no_mangle)]
pub(in crate::avformat) unsafe extern "C" fn avcodec_parameters_free(slot: *mut *mut Parameters) {
    if slot.is_null() {
        return;
    }
    // SAFETY: slot 由调用方独占，指向空指针或本模块创建的参数对象。
    unsafe {
        let p = slot.replace(null_mut());
        if !p.is_null() {
            av_free((*p).extradata.cast());
            packet::av_packet_side_data_free(
                &mut (*p).coded_side_data,
                &mut (*p).nb_coded_side_data,
            );
            crate::convert::layout::av_channel_layout_uninit(&mut (*p).ch_layout);
            av_free(p.cast());
        }
    }
}

#[unsafe(no_mangle)]
pub(in crate::avformat) unsafe extern "C" fn avcodec_parameters_copy(
    dst: *mut Parameters,
    src: *const Parameters,
) -> i32 {
    if dst.is_null() || src.is_null() {
        return EINVAL;
    }
    if ptr::eq(dst, src) {
        return 0;
    }
    // SAFETY: 来源对象和嵌套字段在调用期间有效。目标只持有由本库分配的独立缓冲。
    unsafe {
        let s = &*src;
        let n = match extra_size(s.extradata_size) {
            Ok(n) => n,
            Err(e) => return e,
        };
        let mut extra = null_mut();
        if n > 0 {
            if s.extradata.is_null() {
                return EINVAL;
            }
            extra = av_mallocz(n + PADDING).cast::<u8>();
            if extra.is_null() {
                return ENOMEM;
            }
            ptr::copy_nonoverlapping(s.extradata, extra, n);
        }
        let (mut side, mut count) = match packet::copy_side(s.coded_side_data, s.nb_coded_side_data)
        {
            Ok(pair) => pair,
            Err(code) => {
                av_free(extra.cast());
                return code;
            }
        };
        let mut layout = Parameters::empty().ch_layout;
        let status = crate::convert::layout::av_channel_layout_copy(&mut layout, &s.ch_layout);
        if status < 0 {
            packet::av_packet_side_data_free(&mut side, &mut count);
            av_free(extra.cast());
            return status;
        }
        crate::convert::layout::av_channel_layout_uninit(&mut (*dst).ch_layout);
        av_free((*dst).extradata.cast());
        packet::av_packet_side_data_free(
            &mut (*dst).coded_side_data,
            &mut (*dst).nb_coded_side_data,
        );
        ptr::copy_nonoverlapping(src, dst, 1);
        (*dst).ch_layout = layout;
        (*dst).extradata = extra;
        (*dst).coded_side_data = side;
        (*dst).nb_coded_side_data = count;
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn avcodec_parameters_from_context(
    dst: *mut Parameters,
    src: *const CodecContext,
) -> i32 {
    // SAFETY: 输入上下文在调用期间有效，独立目标参数由调用方持有。
    let Some(c) = (unsafe { src.as_ref() }) else {
        return EINVAL;
    };
    let mut p = Parameters::empty();
    p.codec_type = c.codec_type;
    p.codec_id = c.codec_id;
    p.codec_tag = c.codec_tag;
    p.bit_rate = c.bit_rate;
    p.bits_per_coded_sample = c.bits_per_coded_sample;
    p.bits_per_raw_sample = c.bits_per_raw_sample;
    p.profile = c.profile;
    p.level = c.level;
    p.width = c.width;
    p.height = c.height;
    p.field_order = c.field_order;
    p.color_range = c.color_range;
    p.color_primaries = c.color_primaries;
    p.color_trc = c.color_trc;
    p.color_space = c.colorspace;
    p.chroma_location = c.chroma_sample_location;
    p.sample_aspect_ratio = c.sample_aspect_ratio;
    p.framerate = c.framerate;
    p.video_delay = c.has_b_frames;
    p.format = match c.codec_type {
        1 => c.sample_fmt,
        0 if c.sw_pix_fmt >= 0 => c.sw_pix_fmt,
        _ => c.pix_fmt,
    };
    p.ch_layout = c.ch_layout;
    p.sample_rate = c.sample_rate;
    p.frame_size = c.frame_size;
    p.block_align = c.block_align;
    p.initial_padding = c.initial_padding;
    p.trailing_padding = c.trailing_padding;
    p.seek_preroll = c.seek_preroll;
    p.coded_side_data = c.coded_side_data;
    p.nb_coded_side_data = c.nb_coded_side_data;
    p.alpha_mode = c.alpha_mode;
    p.extradata = c.extradata;
    p.extradata_size = c.extradata_size;
    // SAFETY: p 仅借用上下文的扩展数据，复制后 dst 独立持有一份带零填充的副本。
    unsafe { avcodec_parameters_copy(dst, &p) }
}

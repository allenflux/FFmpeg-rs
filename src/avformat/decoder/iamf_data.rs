// SPDX-License-Identifier: LGPL-2.1-or-later
// 由 tests/abi_iamf.c 离线提取自 FFmpeg 9.1.git，版权归 FFmpeg 开发者所有。
static PARAM_OPTS: &[Opt] = &[
Opt{name:c"parameter_id".as_ptr(),help:c"set parameter_id".as_ptr(),offset:32,kind:20,default:Value{num:0},min:0.0000000000e+00,max:4.2949672950e+09,flags:1,unit:ptr::null()},
Opt{name:c"parameter_rate".as_ptr(),help:c"set parameter_rate".as_ptr(),offset:36,kind:20,default:Value{num:0},min:0.0000000000e+00,max:4.2949672950e+09,flags:1,unit:ptr::null()},
Opt{name:c"duration".as_ptr(),help:c"set duration".as_ptr(),offset:40,kind:20,default:Value{num:0},min:0.0000000000e+00,max:4.2949672950e+09,flags:1,unit:ptr::null()},
Opt{name:c"constant_subblock_duration".as_ptr(),help:c"set constant_subblock_duration".as_ptr(),offset:44,kind:20,default:Value{num:0},min:0.0000000000e+00,max:4.2949672950e+09,flags:1,unit:ptr::null()},
EMPTY,];
static GAIN_OPTS: &[Opt] = &[
Opt{name:c"subblock_duration".as_ptr(),help:c"set subblock_duration".as_ptr(),offset:8,kind:20,default:Value{num:1},min:1.0000000000e+00,max:4.2949672950e+09,flags:1,unit:ptr::null()},
Opt{name:c"animation_type".as_ptr(),help:c"set animation_type".as_ptr(),offset:12,kind:20,default:Value{num:0},min:0.0000000000e+00,max:2.0000000000e+00,flags:1,unit:ptr::null()},
Opt{name:c"start_point_value".as_ptr(),help:c"set start_point_value".as_ptr(),offset:16,kind:7,default:Value{num:0},min:-1.2800000000e+02,max:1.2800000000e+02,flags:1,unit:ptr::null()},
Opt{name:c"end_point_value".as_ptr(),help:c"set end_point_value".as_ptr(),offset:24,kind:7,default:Value{num:0},min:-1.2800000000e+02,max:1.2800000000e+02,flags:1,unit:ptr::null()},
Opt{name:c"control_point_value".as_ptr(),help:c"set control_point_value".as_ptr(),offset:32,kind:7,default:Value{num:0},min:-1.2800000000e+02,max:1.2800000000e+02,flags:1,unit:ptr::null()},
Opt{name:c"control_point_relative_time".as_ptr(),help:c"set control_point_relative_time".as_ptr(),offset:40,kind:7,default:Value{num:0},min:0.0000000000e+00,max:1.0000000000e+00,flags:1,unit:ptr::null()},
EMPTY,];
static DEMIX_OPTS: &[Opt] = &[
Opt{name:c"subblock_duration".as_ptr(),help:c"set subblock_duration".as_ptr(),offset:8,kind:20,default:Value{num:1},min:1.0000000000e+00,max:4.2949672950e+09,flags:1,unit:ptr::null()},
Opt{name:c"dmixp_mode".as_ptr(),help:c"set dmixp_mode".as_ptr(),offset:12,kind:20,default:Value{num:0},min:0.0000000000e+00,max:6.0000000000e+00,flags:1,unit:ptr::null()},
EMPTY,];
static RECON_OPTS: &[Opt] = &[
Opt{name:c"subblock_duration".as_ptr(),help:c"set subblock_duration".as_ptr(),offset:8,kind:20,default:Value{num:1},min:1.0000000000e+00,max:4.2949672950e+09,flags:1,unit:ptr::null()},
EMPTY,];
static AUDIO_OPTS: &[Opt] = &[
Opt{name:c"audio_element_type".as_ptr(),help:c"set audio_element_type".as_ptr(),offset:40,kind:2,default:Value{num:0},min:0.0000000000e+00,max:1.0000000000e+00,flags:1,unit:c"audio_element_type".as_ptr()},
Opt{name:c"channel".as_ptr(),help:ptr::null(),offset:0,kind:11,default:Value{num:0},min:0.0000000000e+00,max:0.0000000000e+00,flags:0,unit:c"audio_element_type".as_ptr()},
Opt{name:c"scene".as_ptr(),help:ptr::null(),offset:0,kind:11,default:Value{num:1},min:0.0000000000e+00,max:0.0000000000e+00,flags:0,unit:c"audio_element_type".as_ptr()},
Opt{name:c"default_w".as_ptr(),help:c"set default_w".as_ptr(),offset:44,kind:20,default:Value{num:0},min:0.0000000000e+00,max:1.0000000000e+01,flags:1,unit:ptr::null()},
EMPTY,];
static LAYER_OPTS: &[Opt] = &[
Opt{name:c"ch_layout".as_ptr(),help:c"set ch_layout".as_ptr(),offset:8,kind:19,default:Value{num:0},min:0.0000000000e+00,max:0.0000000000e+00,flags:1,unit:ptr::null()},
Opt{name:c"flags".as_ptr(),help:c"set flags".as_ptr(),offset:32,kind:1,default:Value{num:0},min:0.0000000000e+00,max:1.0000000000e+00,flags:1,unit:c"flags".as_ptr()},
Opt{name:c"recon_gain".as_ptr(),help:c"Recon gain is present".as_ptr(),offset:0,kind:11,default:Value{num:1},min:-2.1474836480e+09,max:2.1474836470e+09,flags:1,unit:c"flags".as_ptr()},
Opt{name:c"output_gain_flags".as_ptr(),help:c"set output_gain_flags".as_ptr(),offset:36,kind:1,default:Value{num:0},min:0.0000000000e+00,max:6.3000000000e+01,flags:1,unit:c"output_gain_flags".as_ptr()},
Opt{name:c"FL".as_ptr(),help:c"Left channel".as_ptr(),offset:0,kind:11,default:Value{num:32},min:-2.1474836480e+09,max:2.1474836470e+09,flags:1,unit:c"output_gain_flags".as_ptr()},
Opt{name:c"FR".as_ptr(),help:c"Right channel".as_ptr(),offset:0,kind:11,default:Value{num:16},min:-2.1474836480e+09,max:2.1474836470e+09,flags:1,unit:c"output_gain_flags".as_ptr()},
Opt{name:c"BL".as_ptr(),help:c"Left surround channel".as_ptr(),offset:0,kind:11,default:Value{num:8},min:-2.1474836480e+09,max:2.1474836470e+09,flags:1,unit:c"output_gain_flags".as_ptr()},
Opt{name:c"BR".as_ptr(),help:c"Right surround channel".as_ptr(),offset:0,kind:11,default:Value{num:4},min:-2.1474836480e+09,max:2.1474836470e+09,flags:1,unit:c"output_gain_flags".as_ptr()},
Opt{name:c"TFL".as_ptr(),help:c"Left top front channel".as_ptr(),offset:0,kind:11,default:Value{num:2},min:-2.1474836480e+09,max:2.1474836470e+09,flags:1,unit:c"output_gain_flags".as_ptr()},
Opt{name:c"TFR".as_ptr(),help:c"Right top front channel".as_ptr(),offset:0,kind:11,default:Value{num:1},min:-2.1474836480e+09,max:2.1474836470e+09,flags:1,unit:c"output_gain_flags".as_ptr()},
Opt{name:c"output_gain".as_ptr(),help:c"set output_gain".as_ptr(),offset:40,kind:7,default:Value{num:0},min:-1.2800000000e+02,max:1.2800000000e+02,flags:1,unit:ptr::null()},
Opt{name:c"ambisonics_mode".as_ptr(),help:c"set ambisonics_mode".as_ptr(),offset:48,kind:2,default:Value{num:0},min:0.0000000000e+00,max:1.0000000000e+00,flags:1,unit:c"ambisonics_mode".as_ptr()},
Opt{name:c"mono".as_ptr(),help:ptr::null(),offset:0,kind:11,default:Value{num:0},min:0.0000000000e+00,max:0.0000000000e+00,flags:0,unit:c"ambisonics_mode".as_ptr()},
Opt{name:c"projection".as_ptr(),help:ptr::null(),offset:0,kind:11,default:Value{num:1},min:0.0000000000e+00,max:0.0000000000e+00,flags:0,unit:c"ambisonics_mode".as_ptr()},
Opt{name:c"demixing_matrix".as_ptr(),help:c"set demixing_matrix".as_ptr(),offset:56,kind:65543,default:Value{array:&Array{initial:ptr::null(),min:0,max:130050,sep:124}},min:-1.0000000000e+00,max:1.0000000000e+00,flags:1,unit:ptr::null()},
EMPTY,];
static PRESENT_OPTS: &[Opt] = &[
Opt{name:c"annotations".as_ptr(),help:c"set annotations".as_ptr(),offset:24,kind:9,default:Value{num:0},min:0.0000000000e+00,max:0.0000000000e+00,flags:1,unit:ptr::null()},
EMPTY,];
static MIX_OPTS: &[Opt] = &[
Opt{name:c"default_mix_gain".as_ptr(),help:c"Default mix gain".as_ptr(),offset:48,kind:7,default:Value{num:0},min:-1.2800000000e+02,max:1.2800000000e+02,flags:1,unit:ptr::null()},
EMPTY,];
static ELEMENT_OPTS: &[Opt] = &[
Opt{name:c"headphones_rendering_mode".as_ptr(),help:c"Headphones rendering mode".as_ptr(),offset:32,kind:2,default:Value{num:0},min:0.0000000000e+00,max:1.0000000000e+00,flags:1,unit:c"headphones_rendering_mode".as_ptr()},
Opt{name:c"stereo".as_ptr(),help:ptr::null(),offset:0,kind:11,default:Value{num:0},min:0.0000000000e+00,max:0.0000000000e+00,flags:0,unit:c"headphones_rendering_mode".as_ptr()},
Opt{name:c"binaural".as_ptr(),help:ptr::null(),offset:0,kind:11,default:Value{num:1},min:0.0000000000e+00,max:0.0000000000e+00,flags:0,unit:c"headphones_rendering_mode".as_ptr()},
Opt{name:c"default_mix_gain".as_ptr(),help:c"Default mix gain".as_ptr(),offset:24,kind:7,default:Value{num:0},min:-1.2800000000e+02,max:1.2800000000e+02,flags:1,unit:ptr::null()},
Opt{name:c"annotations".as_ptr(),help:c"Annotations".as_ptr(),offset:40,kind:9,default:Value{num:0},min:0.0000000000e+00,max:0.0000000000e+00,flags:1,unit:ptr::null()},
EMPTY,];
static LAYOUT_OPTS: &[Opt] = &[
Opt{name:c"layout_type".as_ptr(),help:c"Layout type".as_ptr(),offset:8,kind:2,default:Value{num:2},min:2.0000000000e+00,max:3.0000000000e+00,flags:1,unit:c"layout_type".as_ptr()},
Opt{name:c"loudspeakers".as_ptr(),help:ptr::null(),offset:0,kind:11,default:Value{num:2},min:0.0000000000e+00,max:0.0000000000e+00,flags:0,unit:c"layout_type".as_ptr()},
Opt{name:c"binaural".as_ptr(),help:ptr::null(),offset:0,kind:11,default:Value{num:3},min:0.0000000000e+00,max:0.0000000000e+00,flags:0,unit:c"layout_type".as_ptr()},
Opt{name:c"sound_system".as_ptr(),help:c"Sound System".as_ptr(),offset:16,kind:19,default:Value{num:0},min:0.0000000000e+00,max:0.0000000000e+00,flags:1,unit:ptr::null()},
Opt{name:c"integrated_loudness".as_ptr(),help:c"Integrated loudness".as_ptr(),offset:40,kind:7,default:Value{num:0},min:-1.2800000000e+02,max:1.2800000000e+02,flags:1,unit:ptr::null()},
Opt{name:c"digital_peak".as_ptr(),help:c"Digital peak".as_ptr(),offset:48,kind:7,default:Value{num:0},min:-1.2800000000e+02,max:1.2800000000e+02,flags:1,unit:ptr::null()},
Opt{name:c"true_peak".as_ptr(),help:c"True peak".as_ptr(),offset:56,kind:7,default:Value{num:0},min:-1.2800000000e+02,max:1.2800000000e+02,flags:1,unit:ptr::null()},
Opt{name:c"dialog_anchored_loudness".as_ptr(),help:c"Anchored loudness (Dialog)".as_ptr(),offset:64,kind:7,default:Value{num:0},min:-1.2800000000e+02,max:1.2800000000e+02,flags:1,unit:ptr::null()},
Opt{name:c"album_anchored_loudness".as_ptr(),help:c"Anchored loudness (Album)".as_ptr(),offset:72,kind:7,default:Value{num:0},min:-1.2800000000e+02,max:1.2800000000e+02,flags:1,unit:ptr::null()},
EMPTY,];

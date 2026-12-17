//! 公开接口对应本项目已移植的 FFmpeg 9.1.git 子集，所有媒体处理在 Rust 内执行。
mod aac;
mod access;
mod audio;
mod audio_fifo;
mod avc_encoder;
mod avformat;
mod avutil;
mod compat;
mod convert;
mod dict;
mod filtergraph;
mod gpu;
mod index;
pub mod limits;
#[path = "../rust/avutil/src/port.rs"]
mod math;
pub mod media;
mod options;
pub mod probe;
pub(crate) mod source;
mod utility;
mod video;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AVRational {
    pub num: i32,
    pub den: i32,
}

#[unsafe(no_mangle)]
pub extern "C" fn av_gcd(a: i64, b: i64) -> i64 {
    math::av_gcd(a, b)
}
#[unsafe(no_mangle)]
pub extern "C" fn av_rescale(a: i64, b: i64, c: i64) -> i64 {
    math::av_rescale(a, b, c)
}
#[unsafe(no_mangle)]
pub extern "C" fn av_rescale_rnd(a: i64, b: i64, c: i64, mode: i32) -> i64 {
    math::av_rescale_rnd(a, b, c, mode)
}
#[unsafe(no_mangle)]
pub extern "C" fn av_rescale_q_rnd(a: i64, b: AVRational, c: AVRational, mode: i32) -> i64 {
    av_rescale_rnd(
        a,
        i64::from(b.num) * i64::from(c.den),
        i64::from(c.num) * i64::from(b.den),
        mode,
    )
}
#[unsafe(no_mangle)]
pub extern "C" fn av_rescale_q(a: i64, b: AVRational, c: AVRational) -> i64 {
    av_rescale_q_rnd(a, b, c, 5)
}
#[unsafe(no_mangle)]
pub extern "C" fn av_compare_mod(a: u64, b: u64, m: u64) -> i64 {
    math::av_compare_mod(a, b, m)
}
/// # Safety
/// out 必须为空或指向独占且按 usize 对齐的可写位置。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_size_mult(a: usize, b: usize, out: *mut usize) -> i32 {
    // SAFETY: 由 C 调用方保证指针有效，空指针返回 EINVAL。
    math::av_size_mult(a, b, unsafe { out.as_mut() })
}

mod bprint;
mod hashes;
#[path = "../rust/timecode/src/port.rs"]
mod tc_math;
mod timecode;

// 预链接调用方可能按原对象的长度执行 COPY 重定位，版本数据须与基准完全一致。
// Rust 实现标记仍通过命令行和构建配置提供。
macro_rules! ffversion {
    ($($name:ident),+) => {$(
        #[unsafe(no_mangle)]
        pub static $name: [u8; 23] = *b"FFmpeg version 9.1.git\0";
    )+};
}
ffversion!(
    av_codec_ffversion,
    av_device_ffversion,
    av_filter_ffversion,
    av_format_ffversion,
    av_util_ffversion,
    swr_ffversion
);
mod ciphers;
mod encryption;
mod eval;
mod legacy;
mod number;
mod strings;

//! C 调用方常用的版本、时间和错误查询。版本号对应结构布局所依据的头文件。
use std::ffi::{CStr, c_char, c_int};

#[unsafe(no_mangle)]
extern "C" fn av_version_info() -> *const c_char {
    c"9.1.git-ffmpeg-rs".as_ptr()
}

#[unsafe(no_mangle)]
extern "C" fn avutil_version() -> u32 {
    (61 << 16) | (22 << 8) | 100
}
#[unsafe(no_mangle)]
extern "C" fn avcodec_version() -> u32 {
    (63 << 16) | (31 << 8) | 101
}
#[unsafe(no_mangle)]
extern "C" fn avformat_version() -> u32 {
    (63 << 16) | (21 << 8) | 102
}

#[unsafe(no_mangle)]
extern "C" fn av_get_media_type_string(kind: i32) -> *const c_char {
    let name: &CStr = match kind {
        0 => c"video",
        1 => c"audio",
        2 => c"data",
        3 => c"subtitle",
        4 => c"attachment",
        _ => return std::ptr::null(),
    };
    name.as_ptr()
}

#[unsafe(no_mangle)]
extern "C" fn av_compare_ts(a: i64, at: crate::AVRational, b: i64, bt: crate::AVRational) -> i32 {
    // 有效时间基为正。以交叉相乘比较时间戳，最宽为 64+32+32 位。
    let lhs = i128::from(a) * i128::from(at.num) * i128::from(bt.den);
    let rhs = i128::from(b) * i128::from(bt.num) * i128::from(at.den);
    lhs.cmp(&rhs) as i32
}

fn error_text(code: c_int) -> Option<&'static str> {
    // FFmpeg 的错误标签按小端排列，与处理器端序无关。
    Some(match &code.wrapping_neg().to_le_bytes() {
        b"EOF " => "End of file",
        b"EXIT" => "Immediate exit requested",
        b"INDA" => "Invalid data found when processing input",
        b"\xf8DEC" => "Decoder not found",
        b"\xf8ENC" => "Encoder not found",
        b"\xf8DEM" => "Demuxer not found",
        b"\xf8STR" => "Stream not found",
        b"\xf8OPT" => "Option not found",
        b"\xf8MUX" => "Muxer not found",
        b"\xf8PRO" => "Protocol not found",
        _ => match code {
            0 => "Success",
            -1 => "Operation not permitted",
            -2 => "No such file or directory",
            -5 => "Input/output error",
            -12 => "Cannot allocate memory",
            -13 => "Permission denied",
            -22 => "Invalid argument",
            -28 => "No space left on device",
            -32 => "Broken pipe",
            #[cfg(target_os = "macos")]
            -35 => "Resource temporarily unavailable",
            #[cfg(target_os = "linux")]
            -11 => "Resource temporarily unavailable",
            #[cfg(target_os = "macos")]
            -78 => "Function not implemented",
            #[cfg(target_os = "linux")]
            -38 => "Function not implemented",
            _ => return None,
        },
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_strerror(code: c_int, buf: *mut c_char, len: usize) -> c_int {
    if buf.is_null() || len == 0 {
        return -22;
    }
    let fallback;
    let (text, status) = match error_text(code) {
        Some(msg) => (msg, 0),
        None => {
            fallback = format!("Error number {code} occurred");
            (fallback.as_str(), -22)
        }
    };
    let n = text.len().min(len - 1);
    // SAFETY: 调用者提供至少 len 字节的可写缓冲区，复制后始终补零。
    unsafe {
        std::ptr::copy_nonoverlapping(text.as_ptr(), buf.cast(), n);
        buf.add(n).write(0);
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_message() {
        let mut bytes = [0x7f; 8];
        // SAFETY: 输出数组有八个字节，故意传入较小的长度以检查边界。
        assert_eq!(unsafe { av_strerror(-12, bytes.as_mut_ptr(), 4) }, 0);
        assert_eq!(bytes, [67, 97, 110, 0, 127, 127, 127, 127]);
    }
}

#[unsafe(no_mangle)]
extern "C" fn avdevice_version() -> u32 {
    (63 << 16) | (6 << 8) | 100
}

// 兼容调用方查询构建选项。这里报告本构建的实际能力，不能照搬原版 configure 参数。
macro_rules! library_info {
    ($config:ident, $license:ident) => {
        #[unsafe(no_mangle)]
        extern "C" fn $config() -> *const c_char {
            if cfg!(nvidia) {
                c"ffmpeg-rs --enable-cuda --enable-nvenc --enable-nvdec".as_ptr()
            } else {
                c"ffmpeg-rs --disable-cuda".as_ptr()
            }
        }
        #[unsafe(no_mangle)]
        extern "C" fn $license() -> *const c_char {
            c"LGPL version 2.1 or later".as_ptr()
        }
    };
}
library_info!(avdevice_configuration, avdevice_license);
library_info!(avcodec_configuration, avcodec_license);
library_info!(avutil_configuration, avutil_license);
library_info!(avformat_configuration, avformat_license);
library_info!(avfilter_configuration, avfilter_license);
library_info!(swscale_configuration, swscale_license);
library_info!(swresample_configuration, swresample_license);

// Rust 网络后端在建立各连接时独立初始化，连接关闭时回收。
// 和原版一样，旧程序仍可成对调用这两个可选的进程初始化接口。
#[unsafe(no_mangle)]
extern "C" fn avformat_network_init() -> i32 {
    0
}
#[unsafe(no_mangle)]
extern "C" fn avformat_network_deinit() -> i32 {
    0
}

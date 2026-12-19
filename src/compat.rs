//! C 调用方常用的版本、时间和错误查询。版本号对应结构布局所依据的头文件。
use std::ffi::{CStr, c_char, c_int};

#[unsafe(no_mangle)]
extern "C" fn av_version_info() -> *const c_char {
    // 同一基准提交以 Git 工作区和发行源码包构建时，版本字符串不同。
    if cfg!(target_os = "macos") {
        c"N-130108-ga969c0ca8a".as_ptr()
    } else {
        c"9.1.git".as_ptr()
    }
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
        b"\xf8BSF" => "Bitstream filter not found",
        b"BUG!" | b"BUG " => "Internal bug, should not have happened",
        b"BUFS" => "Buffer too small",
        b"EXT " => "Generic error in an external library",
        b"\xf8FIL" => "Filter not found",
        b"PAWE" => "Not yet implemented in FFmpeg, patches welcome",
        b"UNKN" => "Unknown error occurred",
        b"\xf8400" => "Server returned 400 Bad Request",
        b"\xf8401" => "Server returned 401 Unauthorized (authorization failed)",
        b"\xf8403" => "Server returned 403 Forbidden (access denied)",
        b"\xf8404" => "Server returned 404 Not Found",
        b"\xf8429" => "Server returned 429 Too Many Requests",
        b"\xf84XX" => "Server returned 4XX Client Error, but not one of 40{0,1,3,4}",
        b"\xf85XX" => "Server returned 5XX Server Error reply",
        _ => match code {
            -0x2bb2afa8 => "Experimental feature",
            -0x636e6701 => "Input changed",
            -0x636e6702 => "Output changed",
            -0x636e6700 => "Input and output changed",
            _ => return None,
        },
    })
}

#[cfg(unix)]
unsafe extern "C" {
    // 使用操作系统的 POSIX 错误文本及 ERANGE 语义，和原版一样跟随当前区域设置。
    #[cfg_attr(
        all(target_os = "linux", target_env = "gnu"),
        link_name = "__xpg_strerror_r"
    )]
    fn strerror_r(err: c_int, buf: *mut c_char, len: usize) -> c_int;
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_strerror(code: c_int, buf: *mut c_char, len: usize) -> c_int {
    if buf.is_null() && len != 0 {
        return -22;
    }
    let fallback;
    let (text, status) = match error_text(code) {
        Some(msg) => (msg, 0),
        None => {
            let mut scratch = 0;
            let dest = if len == 0 { &mut scratch } else { buf };
            #[cfg(unix)]
            // SAFETY: 缓冲区由调用方提供，长度为零时仍传入有效地址。
            let status = unsafe { strerror_r(code.wrapping_neg(), dest, len) }.wrapping_neg();
            #[cfg(not(unix))]
            let status = -22;
            if status >= 0 {
                return status;
            }
            fallback = format!("Error number {code} occurred");
            (fallback.as_str(), status)
        }
    };
    if len == 0 {
        return status;
    }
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
        let status = unsafe { av_strerror(-0x20464f45, bytes.as_mut_ptr(), 4) };
        assert_eq!(status, 0);
        assert_eq!(bytes, [69, 110, 100, 0, 127, 127, 127, 127]);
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

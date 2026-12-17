//! GPU 仅在 Linux GNU x86_64 按需加载。明确指定硬件时禁止静默切回 CPU。
use crate::media::Result;
use rff_codec::{Decoder, Encoder};
use rff_core::{CodecId, Dictionary};

#[cfg(nvidia)]
mod cuvid;
#[cfg(nvidia)]
mod nvenc;
#[cfg(nvidia)]
pub(crate) use cuvid::decoder;
#[cfg(nvidia)]
pub(crate) use nvenc::encoder;

#[cfg(not(nvidia))]
const NO_DRIVER: &str = "该构建不包含 NVIDIA 驱动加载器，请使用 Linux x86_64 GNU 构建";
#[cfg(not(nvidia))]
pub(crate) fn decoder(_: CodecId, _: i32) -> Result<Box<dyn Decoder>> {
    Err(NO_DRIVER.into())
}
#[cfg(not(nvidia))]
pub(crate) fn encoder(
    _: CodecId,
    _: i32,
    _: &Dictionary,
    _: (u32, u32),
) -> Result<Box<dyn Encoder>> {
    Err(NO_DRIVER.into())
}

// 驱动侧使用 NV12，CPU 滤镜使用 YUV420P。每行按有效像素宽度复制，排除对齐填充。
#[cfg(any(nvidia, test))]
fn pack_nv12(v: &rff_core::VideoFrame) -> rff_core::Result<Vec<u8>> {
    let (w, h) = (v.width as usize, v.height as usize);
    if v.format != rff_core::PixelFormat::Yuv420p
        || w == 0
        || h == 0
        || (w | h) & 1 != 0
        || w > 16384
        || h > 16384
        || w * h > crate::limits::memory_bytes() / 32
        || v.planes.len() != 3
        || v.strides.len() != 3
    {
        return Err(rff_core::Error::invalid(
            "NVENC 需要预算内的偶数尺寸 YUV420P 帧",
        ));
    }
    let mut buf = vec![0; w * h * 3 / 2];
    for plane in 0..3 {
        let (width, rows) = if plane == 0 { (w, h) } else { (w / 2, h / 2) };
        let stride = v.strides[plane];
        if stride < width
            || v.planes[plane].len() < stride.saturating_mul(rows - 1).saturating_add(width)
        {
            return Err(rff_core::Error::invalid("NVENC 平面长度无效"));
        }
        for y in 0..rows {
            let row = &v.planes[plane][y * stride..y * stride + width];
            if plane == 0 {
                buf[y * w..(y + 1) * w].copy_from_slice(row)
            } else {
                for (x, &b) in row.iter().enumerate() {
                    buf[(h + y) * w + x * 2 + plane - 1] = b
                }
            }
        }
    }
    Ok(buf)
}
#[cfg(test)]
mod tests {
    #[test]
    fn nv12_respects_strides() {
        let mut v = rff_core::VideoFrame {
            width: 4,
            height: 2,
            format: rff_core::PixelFormat::Yuv420p,
            planes: vec![vec![1, 2, 3, 4, 0, 5, 6, 7, 8], vec![9, 11], vec![10, 12]],
            strides: vec![5, 2, 2],
            pts: None,
        };
        assert_eq!(super::pack_nv12(&v).unwrap(), (1..=12).collect::<Vec<_>>());
        v.planes[2].truncate(1);
        assert!(super::pack_nv12(&v).is_err());
    }
}

mod device;
pub(crate) use device::device_index;

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

static SURFACES: LazyLock<Mutex<HashMap<u64, usize>>> = LazyLock::new(Default::default);

/// 检查缓冲区是否为设备地址，禁止通用写时复制路径在 CPU 上解引用显存。
pub(crate) fn is_surface(address: *mut u8) -> bool {
    SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&(address.addr() as u64))
}

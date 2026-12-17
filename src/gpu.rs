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
    let bytes = w * h * 3 / 2;
    let mut buf = Vec::new();
    buf.try_reserve_exact(bytes)
        .map_err(|_| rff_core::Error::invalid("NV12 暂存区内存不足"))?;
    buf.resize(bytes, 0);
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
#[cfg(nvidia)]
pub(crate) use device::frames::VideoBudget;
pub(crate) use device::{
    device_index,
    frames::{valid_cuda_frame, valid_pool},
};

use std::{
    collections::BTreeMap,
    sync::{LazyLock, Mutex},
};

type Allocations = BTreeMap<u64, (usize, usize)>;
static SURFACES: LazyLock<Mutex<Allocations>> = LazyLock::new(Default::default);

/// 检查缓冲区是否为设备地址，禁止通用写时复制路径在 CPU 上解引用显存。
pub(crate) fn is_surface(address: *mut u8) -> bool {
    SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .range(..=address.addr() as u64)
        .next_back()
        .is_some_and(|(&base, &(_, bytes))| address.addr() as u64 - base < bytes as u64)
}

// 主机平面可能使用负行宽，必须校验整个覆盖区间，而不仅是第一个地址。
fn overlaps_surface(start: usize, end: usize) -> bool {
    if start >= end {
        return true;
    }
    SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .range(..end as u64)
        .next_back()
        .is_some_and(|(&base, &(_, bytes))| base.saturating_add(bytes as u64) > start as u64)
}

mod vulkan;

// 对照合成样片逐包检查排空和时间戳，防止只有文件头或漏写尾帧时误报通过。
#[cfg(all(test, nvidia))]
fn verify_output(file: &str, codec: CodecId) {
    let mut d = crate::media::formats()
        .open_demuxer_seekable("mp4", Box::new(std::fs::File::open(file).unwrap()))
        .unwrap();
    let streams = d.read_header().unwrap();
    assert_eq!(streams.len(), 1);
    let s = &streams[0];
    assert_eq!((s.width, s.height, s.codec_id), (640, 360, codec));
    for i in 0..75 {
        let packet = d.read_packet().expect("编码器未写出完整的 75 帧");
        assert!(!packet.data.is_empty());
        let t = packet.pts.expect("缺少显示时间戳") as f64 * s.time_base.as_f64();
        assert!((t - i as f64 / 25.).abs() < 0.0001, "第 {i} 帧时间 {t}");
    }
    assert!(matches!(d.read_packet(), Err(rff_core::Error::Eof)));
}

// 在只有 CUDA 计算能力的容器中也要检验 auto 选择软件解码的实际输出。
#[cfg(all(test, nvidia))]
#[test]
#[ignore = "需要独立目录与 75 帧合成输入"]
fn cuda_auto_decode() {
    let out = "auto.mp4";
    assert!(!std::path::Path::new(out).exists());
    let args = [
        "-hwaccel", "auto", "-i", "src.mp4", "-an", "-c:v", "libx264", "-threads", "1", out,
    ]
    .map(std::ffi::OsString::from);
    crate::media::run(&args).unwrap();
    verify_output(out, CodecId::H264);
}

// 单独将主机帧送入 NVENC。硬解不可用时也能定位编码器和 MP4 封装问题。
#[cfg(all(test, nvidia))]
#[test]
#[ignore = "需要 NVIDIA 显卡和 75 帧合成输入"]
fn cuda_encoder_only() {
    for (name, codec, out) in [
        ("h264_nvenc", CodecId::H264, "enc-h264.mp4"),
        ("hevc_nvenc", CodecId::Hevc, "enc-hevc.mp4"),
    ] {
        assert!(!std::path::Path::new(out).exists());
        let args = [
            "-hwaccel", "none", "-i", "src.mp4", "-an", "-c:v", name, "-b:v", "2M", "-g", "25", out,
        ]
        .map(std::ffi::OsString::from);
        crate::media::run(&args).unwrap_or_else(|e| panic!("{name} 编码失败，{e}"));
        verify_output(out, codec);
    }
}

// 只在集成测试里调用库入口。业务 CLI 仍然必须通过 cgroup v2 硬限制检查。
// 输入固定为 75 帧的合成 H.264。要求调用者在独立目录中准备样本，禁止覆盖已有文件。
#[cfg(all(test, nvidia))]
#[test]
#[ignore = "需要可用的 NVIDIA 驱动、视频引擎和独立测试目录"]
fn cuda_transcode_synthetic() {
    use std::{ffi::OsString, path::Path};
    let mut input = "src.mp4";
    assert!(Path::new(input).is_file());
    for (codec, out) in [
        ("h264_nvenc", "a.mp4"),
        ("hevc_nvenc", "b.mp4"),
        ("h264_nvenc", "c.mp4"),
    ] {
        assert!(!Path::new(out).exists());
        let args = [
            "-hwaccel",
            "cuda",
            "-hwaccel_device",
            "0",
            "-i",
            input,
            "-an",
            "-c:v",
            codec,
            "-b:v",
            "2M",
            "-g",
            "25",
            "-preset",
            "p4",
            out,
        ]
        .map(OsString::from);
        crate::media::run(&args).unwrap_or_else(|e| panic!("{input} -> {codec} 失败，{e}"));
        let size = std::fs::metadata(out).unwrap().len();
        assert!(size > 0);
        verify_output(
            out,
            if codec == "h264_nvenc" {
                CodecId::H264
            } else {
                CodecId::Hevc
            },
        );
        println!("{input} -> {codec} {out} {size}");
        input = out;
    }
}

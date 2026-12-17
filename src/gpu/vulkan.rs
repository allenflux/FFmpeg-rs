//! AVVkFrame 描述符和 VkFormat 平面查询不需要加载 Vulkan 运行时。
//! 分配描述符不会创建设备、图像、显存或同步对象，硬件能力仍由设备接口报告。
use std::sync::atomic::AtomicBool;
#[repr(C)]
struct Frame {
    images: [u64; 8],
    tiling: u32,
    memory: [u64; 8],
    size: [usize; 8],
    flags: u32,
    access: [u64; 8],
    layout: [u32; 8],
    semaphores: [u64; 8],
    values: [u64; 8],
    offsets: [isize; 8],
    queues: [u32; 8],
    internal: *mut AtomicBool,
}
#[repr(C)]
struct Storage {
    frame: Frame,
    locked: AtomicBool,
}
#[unsafe(no_mangle)]
extern "C" fn av_vk_frame_alloc() -> *mut Frame {
    if !cfg!(feature = "vulkan-descriptors") {
        return std::ptr::null_mut();
    }
    let storage = crate::avutil::av_mallocz(size_of::<Storage>()).cast::<Storage>();
    if storage.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: 公开结构位于分配首地址，内部状态与描述符寿命相同，可由 av_free 一次释放。
    unsafe {
        (&raw mut (*storage).locked).write(AtomicBool::new(false));
        (*storage).frame.internal = &raw mut (*storage).locked;
        &raw mut (*storage).frame
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_vkfmt_from_pixfmt(pixel: i32) -> *const i32 {
    if !cfg!(feature = "vulkan-descriptors") {
        return std::ptr::null();
    }
    FORMATS
        .binary_search_by_key(&pixel, |&(fmt, _)| fmt)
        .map_or(std::ptr::null(), |i| FORMATS[i].1.as_ptr())
}
// 此表以 9.1.git 小端 AVPixelFormat 为键，值是逐平面 VkFormat，0 表示 VK_FORMAT_UNDEFINED。
const R8_UNORM: i32 = 9;
const R8G8_UNORM: i32 = 16;
const R8G8B8_UNORM: i32 = 23;
const B8G8R8_UNORM: i32 = 30;
const R8G8B8A8_UNORM: i32 = 37;
const A2R10G10B10_UNORM_PACK32: i32 = 58;
const A2B10G10R10_UNORM_PACK32: i32 = 64;
const R16_UNORM: i32 = 70;
const R16_SFLOAT: i32 = 76;
const R16G16_UNORM: i32 = 77;
const R16G16B16_UNORM: i32 = 84;
const R16G16B16A16_UNORM: i32 = 91;
const R16G16B16A16_SFLOAT: i32 = 97;
const R32_UINT: i32 = 98;
const R32_SFLOAT: i32 = 100;
const R32G32B32_UINT: i32 = 104;
const R32G32B32_SFLOAT: i32 = 106;
const R32G32B32A32_UINT: i32 = 107;
const R32G32B32A32_SFLOAT: i32 = 109;
#[rustfmt::skip]
static FORMATS:&[(i32,[i32;5])]=&[
    (0, [R8_UNORM, R8_UNORM, R8_UNORM, 0, 0]), // YUV420P
    (1, [R8G8B8A8_UNORM, 0, 0, 0, 0]), // YUYV422
    (2, [R8G8B8_UNORM, 0, 0, 0, 0]), // RGB24
    (3, [B8G8R8_UNORM, 0, 0, 0, 0]), // BGR24
    (4, [R8_UNORM, R8_UNORM, R8_UNORM, 0, 0]), // YUV422P
    (5, [R8_UNORM, R8_UNORM, R8_UNORM, 0, 0]), // YUV444P
    (8, [R8_UNORM, 0, 0, 0, 0]), // GRAY8
    (15, [R8G8B8A8_UNORM, 0, 0, 0, 0]), // UYVY422
    (23, [R8_UNORM, R8G8_UNORM, 0, 0, 0]), // NV12
    (26, [R8G8B8A8_UNORM, 0, 0, 0, 0]), // RGBA
    (28, [R8G8B8A8_UNORM, 0, 0, 0, 0]), // BGRA
    (30, [R16_UNORM, 0, 0, 0, 0]), // GRAY16
    (33, [R8_UNORM, R8_UNORM, R8_UNORM, R8_UNORM, 0]), // YUVA420P
    (35, [R16G16B16_UNORM, 0, 0, 0, 0]), // RGB48
    (45, [R16_UNORM, R16_UNORM, R16_UNORM, 0, 0]), // YUV420P16
    (47, [R16_UNORM, R16_UNORM, R16_UNORM, 0, 0]), // YUV422P16
    (49, [R16_UNORM, R16_UNORM, R16_UNORM, 0, 0]), // YUV444P16
    (62, [R16_UNORM, R16_UNORM, R16_UNORM, 0, 0]), // YUV420P10
    (64, [R16_UNORM, R16_UNORM, R16_UNORM, 0, 0]), // YUV422P10
    (68, [R16_UNORM, R16_UNORM, R16_UNORM, 0, 0]), // YUV444P10
    (71, [R8_UNORM, R8_UNORM, R8_UNORM, 0, 0]), // GBRP
    (75, [R16_UNORM, R16_UNORM, R16_UNORM, 0, 0]), // GBRP10
    (77, [R16_UNORM, R16_UNORM, R16_UNORM, 0, 0]), // GBRP16
    (78, [R8_UNORM, R8_UNORM, R8_UNORM, R8_UNORM, 0]), // YUVA422P
    (79, [R8_UNORM, R8_UNORM, R8_UNORM, R8_UNORM, 0]), // YUVA444P
    (87, [R16_UNORM, R16_UNORM, R16_UNORM, R16_UNORM, 0]), // YUVA420P10
    (89, [R16_UNORM, R16_UNORM, R16_UNORM, R16_UNORM, 0]), // YUVA422P10
    (91, [R16_UNORM, R16_UNORM, R16_UNORM, R16_UNORM, 0]), // YUVA444P10
    (93, [R16_UNORM, R16_UNORM, R16_UNORM, R16_UNORM, 0]), // YUVA420P16
    (95, [R16_UNORM, R16_UNORM, R16_UNORM, R16_UNORM, 0]), // YUVA422P16
    (97, [R16_UNORM, R16_UNORM, R16_UNORM, R16_UNORM, 0]), // YUVA444P16
    (101, [R8_UNORM, R8G8_UNORM, 0, 0, 0]), // NV16
    (105, [R16G16B16A16_UNORM, 0, 0, 0, 0]), // RGBA64
    (111, [R8_UNORM, R8_UNORM, R8_UNORM, R8_UNORM, 0]), // GBRAP
    (113, [R16_UNORM, R16_UNORM, R16_UNORM, R16_UNORM, 0]), // GBRAP16
    (119, [R8G8B8A8_UNORM, 0, 0, 0, 0]), // RGB0
    (121, [R8G8B8A8_UNORM, 0, 0, 0, 0]), // BGR0
    (123, [R16_UNORM, R16_UNORM, R16_UNORM, 0, 0]), // YUV420P12
    (127, [R16_UNORM, R16_UNORM, R16_UNORM, 0, 0]), // YUV422P12
    (131, [R16_UNORM, R16_UNORM, R16_UNORM, 0, 0]), // YUV444P12
    (135, [R16_UNORM, R16_UNORM, R16_UNORM, 0, 0]), // GBRP12
    (137, [R16_UNORM, R16_UNORM, R16_UNORM, 0, 0]), // GBRP14
    (145, [R16_UNORM, 0, 0, 0, 0]), // BAYER_RGGB16
    (158, [R16_UNORM, R16G16_UNORM, 0, 0, 0]), // P010
    (161, [R16_UNORM, R16_UNORM, R16_UNORM, R16_UNORM, 0]), // GBRAP12
    (163, [R16_UNORM, R16_UNORM, R16_UNORM, R16_UNORM, 0]), // GBRAP10
    (166, [R16_UNORM, 0, 0, 0, 0]), // GRAY12
    (168, [R16_UNORM, 0, 0, 0, 0]), // GRAY10
    (169, [R16_UNORM, R16G16_UNORM, 0, 0, 0]), // P016
    (175, [R32_SFLOAT, R32_SFLOAT, R32_SFLOAT, 0, 0]), // GBRPF32
    (177, [R32_SFLOAT, R32_SFLOAT, R32_SFLOAT, R32_SFLOAT, 0]), // GBRAPF32
    (181, [R16_UNORM, 0, 0, 0, 0]), // GRAY14
    (183, [R32_SFLOAT, 0, 0, 0, 0]), // GRAYF32
    (185, [R16_UNORM, R16_UNORM, R16_UNORM, R16_UNORM, 0]), // YUVA422P12
    (187, [R16_UNORM, R16_UNORM, R16_UNORM, R16_UNORM, 0]), // YUVA444P12
    (188, [R8_UNORM, R8G8_UNORM, 0, 0, 0]), // NV24
    (192, [R16G16B16A16_UNORM, 0, 0, 0, 0]), // Y210
    (193, [A2R10G10B10_UNORM_PACK32, 0, 0, 0, 0]), // X2RGB10
    (195, [A2B10G10R10_UNORM_PACK32, 0, 0, 0, 0]), // X2BGR10
    (198, [R16_UNORM, R16G16_UNORM, 0, 0, 0]), // P210
    (200, [R16_UNORM, R16G16_UNORM, 0, 0, 0]), // P410
    (202, [R16_UNORM, R16G16_UNORM, 0, 0, 0]), // P216
    (204, [R16_UNORM, R16G16_UNORM, 0, 0, 0]), // P416
    (207, [R16G16B16A16_SFLOAT, 0, 0, 0, 0]), // RGBAF16
    (209, [R16_UNORM, R16G16_UNORM, 0, 0, 0]), // P012
    (212, [R16G16B16A16_UNORM, 0, 0, 0, 0]), // Y212
    (214, [A2R10G10B10_UNORM_PACK32, 0, 0, 0, 0]), // XV30
    (216, [R16G16B16A16_UNORM, 0, 0, 0, 0]), // XV36
    (218, [R32G32B32_SFLOAT, 0, 0, 0, 0]), // RGBF32
    (220, [R32G32B32A32_SFLOAT, 0, 0, 0, 0]), // RGBAF32
    (222, [R16_UNORM, R16G16_UNORM, 0, 0, 0]), // P212
    (224, [R16_UNORM, R16G16_UNORM, 0, 0, 0]), // P412
    (226, [R16_UNORM, R16_UNORM, R16_UNORM, R16_UNORM, 0]), // GBRAP14
    (236, [R32G32B32A32_UINT, 0, 0, 0, 0]), // RGBA128
    (238, [R32G32B32_UINT, 0, 0, 0, 0]), // RGB96
    (240, [R16G16B16A16_UNORM, 0, 0, 0, 0]), // Y216
    (242, [R16G16B16A16_UNORM, 0, 0, 0, 0]), // XV48
    (244, [R16_SFLOAT, R16_SFLOAT, R16_SFLOAT, 0, 0]), // GBRPF16
    (246, [R16_SFLOAT, R16_SFLOAT, R16_SFLOAT, R16_SFLOAT, 0]), // GBRAPF16
    (251, [R32_UINT, 0, 0, 0, 0]), // GRAY32
    (257, [R32_UINT, R32_UINT, R32_UINT, R32_UINT, 0]), // GBRAP32
    (268, [R16_UNORM, R16_UNORM, R16_UNORM, 0, 0]), // XYZP12
];
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn descriptor_and_plane_formats() {
        assert_eq!(std::mem::offset_of!(Frame, internal), 528);
        assert!(FORMATS.windows(2).all(|p| p[0].0 < p[1].0));
        assert!(av_vkfmt_from_pixfmt(-1).is_null());
        if !cfg!(feature = "vulkan-descriptors") {
            assert!(av_vk_frame_alloc().is_null());
            assert!(av_vkfmt_from_pixfmt(23).is_null());
            return;
        }
        crate::avutil::isolated(|| {
            let p = av_vk_frame_alloc();
            assert!(!p.is_null());
            // SAFETY: 分配成功的帧由本用例独占，格式表包含五个 int。
            unsafe {
                assert!(!(*p).internal.is_null());
                assert_eq!((*p).images, [0; 8]);
                assert_eq!(
                    std::slice::from_raw_parts(av_vkfmt_from_pixfmt(23), 3),
                    [R8_UNORM, R8G8_UNORM, 0]
                );
                crate::avutil::av_free(p.cast())
            }
        })
    }
}

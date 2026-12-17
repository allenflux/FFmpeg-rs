// 版本、许可证、静态注册表和通用媒体属性。构建配置和可用设备随机器变化。
#include <assert.h>
#include <stdio.h>
#include <stdint.h>
#include <string.h>
#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavdevice/avdevice.h>
#include <libavfilter/avfilter.h>
#include <libswscale/swscale.h>
#include <libswresample/swresample.h>
#include <libavutil/avutil.h>
#include <libavutil/cpu.h>
#include <libavutil/imgutils.h>
#include <libavutil/mastering_display_metadata.h>
#include <libavutil/parseutils.h>
#include <libavutil/stereo3d.h>
#include <libavutil/random_seed.h>

// 基准未启用 Vulkan，按其 hwcontext_stub.c 的声明调用，无需安装 Vulkan SDK。
typedef struct AVVkFrame AVVkFrame;
typedef enum VkFormat VkFormat;
AVVkFrame *av_vk_frame_alloc(void);
const VkFormat *av_vkfmt_from_pixfmt(enum AVPixelFormat p);

static void software_frames(void) {
    AVFrame *src=av_frame_alloc(), *dst=av_frame_alloc();
    assert(src && dst);
    src->format=dst->format=AV_PIX_FMT_NV12;
    src->width=dst->width=64;
    src->height=dst->height=32;
    assert(!av_frame_get_buffer(src,0));
    memset(src->data[0],17,src->linesize[0]*32);
    memset(src->data[1],128,src->linesize[1]*16);
    assert(av_hwframe_map(dst,src,AV_HWFRAME_MAP_READ)==AVERROR(ENOSYS));
    assert(!dst->buf[0] && dst->format==AV_PIX_FMT_NV12);
    assert(!av_frame_get_buffer(dst,0));
    dst->data[0][0]=3;
    assert(av_hwframe_transfer_data(dst,src,0)==AVERROR(ENOSYS));
    assert(dst->data[0][0]==3);
    av_frame_free(&src);
    av_frame_free(&dst);
}

extern const char av_codec_ffversion[], av_device_ffversion[], av_filter_ffversion[],
                  av_format_ffversion[], av_util_ffversion[], swr_ffversion[];

#define VERSION(lib, expected) do { \
    const char *config = lib##_configuration(); \
    assert(lib##_version() == (expected)); \
    assert(config && *config && !strcmp(config, avutil_configuration())); \
    printf("%s %u %s\n", #lib, lib##_version(), lib##_license()); \
} while(0)

static void versions(void) {
    VERSION(avcodec, LIBAVCODEC_VERSION_INT);
    VERSION(avdevice, LIBAVDEVICE_VERSION_INT);
    VERSION(avfilter, LIBAVFILTER_VERSION_INT);
    VERSION(avformat, LIBAVFORMAT_VERSION_INT);
    VERSION(avutil, LIBAVUTIL_VERSION_INT);
    VERSION(swscale, LIBSWSCALE_VERSION_INT);
    VERSION(swresample, LIBSWRESAMPLE_VERSION_INT);
    const char *v[] = { av_codec_ffversion, av_device_ffversion, av_filter_ffversion,
                        av_format_ffversion, av_util_ffversion, swr_ffversion };
    for (int i=0;i<6;i++) {
        assert(!strncmp(v[i], "FFmpeg version ", 15) && !strcmp(v[i],v[0]));
#ifdef __linux__
        assert(!strcmp(v[i]+15,av_version_info()));
        puts(v[i]);
#endif
    }
}

static void iterate(void) {
    // 检查注册表的迭代契约及业务使用的条目，不要求两个构建装有完全相同的编解码器。
    void *state = NULL;
    const AVCodec *c;
    int audio = 0, video = 0;
    while ((c = av_codec_iterate(&state))) {
        assert(c->name && *c->name);
        audio |= c->id == AV_CODEC_ID_AAC && av_codec_is_decoder(c);
        video |= c->id == AV_CODEC_ID_H264 && av_codec_is_decoder(c);
    }
    assert(audio && video);
    state = NULL;
    const AVInputFormat *in;
    int mov = 0;
    while ((in=av_demuxer_iterate(&state))) {
        assert(in->name && *in->name);
        mov |= strstr(in->name,"mp4") != NULL;
    }
    assert(mov);
    state = NULL;
    const AVOutputFormat *out;
    int mp4 = 0;
    while ((out=av_muxer_iterate(&state))) {
        assert(out->name && *out->name);
        mp4 |= !strcmp(out->name,"mp4");
    }
    assert(mp4);
    state = NULL;
    const AVFilter *f;
    int split=0;
    while ((f=av_filter_iterate(&state))) {
        assert(f->name && *f->name);
        split |= !strcmp(f->name,"split");
    }
    assert(split);
    enum AVHWDeviceType type = AV_HWDEVICE_TYPE_NONE;
    while ((type=av_hwdevice_iterate_types(type)) != AV_HWDEVICE_TYPE_NONE) {
        const char *name=av_hwdevice_get_type_name(type);
        assert(name && av_hwdevice_find_type_by_name(name) == type);
    }
    assert(!av_hwdevice_get_type_name(AV_HWDEVICE_TYPE_NONE));
    assert(av_hwdevice_find_type_by_name("none") == AV_HWDEVICE_TYPE_NONE);
    assert(av_hwdevice_find_type_by_name("CUDA") == AV_HWDEVICE_TYPE_NONE);
    for (int i=AV_HWDEVICE_TYPE_VDPAU; i<=AV_HWDEVICE_TYPE_OHCODEC; ++i) {
        const char *name = av_hwdevice_get_type_name(i);
        assert(name && av_hwdevice_find_type_by_name(name) == i);
        printf("device %d %s\n",i,name);
    }
    AVBufferRef *unavailable = NULL;
    assert(av_hwdevice_ctx_create(&unavailable, AV_HWDEVICE_TYPE_NONE, NULL, NULL, 0)==AVERROR(ENOMEM));
    assert(!unavailable);
    assert(!av_vk_frame_alloc() && !av_vkfmt_from_pixfmt(AV_PIX_FMT_NV12));
    software_frames();
}

int main(void) {
    versions();
    assert(!avformat_network_init());
    avdevice_register_all();
    iterate();
    assert(!avformat_network_deinit());
    assert(av_cpu_count() > 0);
    av_cpu_force_count(1);
    assert(av_cpu_count() == 1);
    av_cpu_force_count(0);
    uint8_t buf[32];
    assert(!av_random_bytes(buf,sizeof(buf)));
    (void)av_get_random_seed();
    for (int i = 0; i < AVMEDIA_TYPE_NB; ++i) {
        const char *s=av_get_media_type_string(i);
        printf("media %d %s\n",i,s?s:"-");
    }
    AVStereo3D *st=av_stereo3d_alloc();
    AVMasteringDisplayMetadata *mdm=av_mastering_display_metadata_alloc();
    assert(st && mdm && !mdm->has_luminance && !mdm->has_primaries);
    for (int i=0; i<3; ++i) {
        const char *v=av_stereo3d_view_name(i), *e=av_stereo3d_primary_eye_name(i);
        assert(v && e);
        printf("view %s %d %s %d\n",v,av_stereo3d_view_from_name(v),e,av_stereo3d_primary_eye_from_name(e));
    }
    av_free(st);
    av_free(mdm);
    const char *resolutions[] = {"hd720","hd1080","uhd2160","2k","4k","176x144","63:31"};
    for (size_t i=0; i<sizeof(resolutions)/sizeof(*resolutions); ++i) {
        int w,h;
        assert(!av_parse_video_size(&w,&h,resolutions[i]));
        assert(!av_image_check_size(w,h,0,NULL));
        printf("%s %dx%d %d\n",resolutions[i],w,h,av_image_check_sar(w,h,(AVRational){4,3}));
    }
    return 0;
}

/* 仅链接 Rust 动态库。CPU 机先验证拒绝路径，GPU 机另跑上传、下载和映射回写。 */
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/mem.h>

int main(void) {
    AVBufferRef *device = NULL, *alias = NULL, *pool = NULL, *other = NULL;
    AVBufferRef *fake = av_buffer_allocz(sizeof(AVHWFramesContext));
    AVFrame *src = av_frame_alloc(), *gpu = av_frame_alloc(), *host = av_frame_alloc();
    assert(src && gpu && host && fake);
    assert(!av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_NONE));
    assert(!av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_VULKAN));
    assert(av_hwdevice_ctx_create(&device, AV_HWDEVICE_TYPE_VULKAN, NULL, NULL, 0)<0 && !device);
    assert(av_hwdevice_ctx_create(&device, AV_HWDEVICE_TYPE_CUDA, "-1", NULL, 0)<0 && !device);
    assert(av_hwdevice_ctx_create(&device, AV_HWDEVICE_TYPE_CUDA, "0", NULL, 3)<0 && !device);
    assert(!av_hwframe_ctx_alloc(fake));
    enum AVPixelFormat *formats=NULL;
    assert(av_hwframe_transfer_get_formats(fake,AV_HWFRAME_TRANSFER_DIRECTION_FROM,&formats,0)<0 && !formats);
    assert(av_hwframe_get_buffer(fake,gpu,0)<0 && !gpu->buf[0]);
    assert(av_hwframe_map(host,src,AV_HWFRAME_MAP_DIRECT)<0 && !host->buf[0]);
    assert(!av_hwdevice_hwconfig_alloc(fake));
    assert(av_hwdevice_ctx_init(fake) < 0);
    assert(av_hwframe_ctx_init(fake) < 0);
    assert(av_hwdevice_ctx_create_derived(&alias, AV_HWDEVICE_TYPE_CUDA, fake, 0) < 0 && !alias);
    assert(av_hwframe_ctx_create_derived(&other, AV_PIX_FMT_CUDA, fake, fake, 0) < 0 && !other);
    assert(av_hwframe_transfer_data(host, src, 0) < 0);
    assert(av_hwframe_map(host, src, AV_HWFRAME_MAP_READ) < 0 && !host->buf[0]);
    av_buffer_unref(&fake);
    if (av_hwdevice_ctx_create(&device, AV_HWDEVICE_TYPE_CUDA, "0", NULL, 0) < 0) {
        assert(!device);
        puts("CUDA unavailable, negative cases passed");
        goto end;
    }
    assert(!av_hwdevice_ctx_create_derived_opts(&alias, AV_HWDEVICE_TYPE_CUDA, device, NULL, 0));
    void *config = av_hwdevice_hwconfig_alloc(alias);
    assert(config);
    *(enum AVPixelFormat *)config = AV_PIX_FMT_CUDA;
    AVHWFramesConstraints *caps = av_hwdevice_get_hwframe_constraints(alias, config);
    assert(caps && caps->valid_hw_formats[0] == AV_PIX_FMT_CUDA);
    av_hwframe_constraints_free(&caps);
    av_free(config);
    pool = av_hwframe_ctx_alloc(device);
    assert(pool);
    AVHWFramesContext *f = (AVHWFramesContext *)pool->data;
    f->format = AV_PIX_FMT_CUDA;
    f->sw_format = AV_PIX_FMT_NV12;
    f->width = 64;
    f->height = 32;
    f->initial_pool_size = 1;
    assert(!av_hwframe_ctx_init(pool));
    assert(!av_hwframe_ctx_create_derived(&other, f->format, alias, pool, 0));
    src->format = f->sw_format;
    src->width = f->width;
    src->height = f->height;
    assert(!av_hwframe_get_transfer_buffer(pool, src));
    for (int p = 0; p < 2; ++p)
        for (int y = 0; y < (32 >> p); ++y)
            memset(src->data[p] + y * src->linesize[p], p * 100 + y, 64);
    assert(!av_hwframe_get_buffer(other, gpu, 0));
    assert(!av_hwframe_transfer_data(gpu, src, 0));
    uint8_t *saved=src->data[0];
    src->data[0]=gpu->data[0]+1;
    assert(av_hwframe_transfer_data(gpu,src,0)<0);
    src->data[0]=saved;
    assert(av_hwframe_map(host,gpu,AV_HWFRAME_MAP_DIRECT)<0 && !host->buf[0]);
    assert(!av_hwframe_map(host, gpu, AV_HWFRAME_MAP_READ | AV_HWFRAME_MAP_WRITE));
    assert(host->format == AV_PIX_FMT_NV12 && host->data[1][0] == 100);
    host->data[0][42] = 239;
    av_frame_unref(host);
    assert(!av_hwframe_transfer_data(host, gpu, 0));
    assert(host->data[0][42] == 239);
    assert(host->data[1][host->linesize[1]] == 101);
    puts("CUDA NV12 transfer and write-back passed");
end:
    av_buffer_unref(&pool);
    av_buffer_unref(&other);
    av_buffer_unref(&alias);
    av_buffer_unref(&device);
    av_frame_free(&src);
    av_frame_free(&gpu);
    av_frame_free(&host);
    return 0;
}

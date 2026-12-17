// 仅在真实 CUDA 机器双跑。原版也必须有 CUDA 后端，能力缺失不得计为通过。
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <libavutil/hwcontext.h>
#include <libavutil/mem.h>
#include <libavutil/frame.h>
#include <libavutil/log.h>

static int contains(const enum AVPixelFormat *list, enum AVPixelFormat fmt) {
    if (!list) return 0;
    for (int i=0; list[i] != AV_PIX_FMT_NONE; ++i) if (list[i] == fmt) return 1;
    return 0;
}

static void constraints(AVBufferRef *device) {
    void *config=av_hwdevice_hwconfig_alloc(device);
    // 9.1 的 AVCUDAHWConfig 首字段是 hw_format，某些构建不提供配置对象。
    enum AVPixelFormat format=AV_PIX_FMT_CUDA;
    if (config) memcpy(config,&format,sizeof(format));
    AVHWFramesConstraints *c=av_hwdevice_get_hwframe_constraints(device,config);
    assert(c && contains(c->valid_hw_formats,AV_PIX_FMT_CUDA));
    assert(contains(c->valid_sw_formats,AV_PIX_FMT_NV12));
    printf("config=%d\n",config!=NULL);
    av_free(config);
    av_hwframe_constraints_free(&c);
    assert(!c);
}

static void copy_frame(AVBufferRef *pool, int index) {
    AVFrame *host=av_frame_alloc(), *gpu=av_frame_alloc(), *dst=av_frame_alloc();
    assert(host && gpu && dst);
    host->format=AV_PIX_FMT_NV12;
    host->width=64;
    host->height=32;
    assert(!av_hwframe_get_transfer_buffer(pool,host));
    assert(!av_hwframe_get_buffer(pool,gpu,0));
    assert(gpu->hw_frames_ctx && gpu->format==AV_PIX_FMT_CUDA);
    for (int p=0;p<2;p++)
        for (int y=0;y<(32>>p);y++)
            for (int x=0;x<64;x++) host->data[p][y*host->linesize[p]+x]=(uint8_t)(p*23+y*5+x+index);
    assert(!av_hwframe_transfer_data(gpu,host,0));
    dst->format=AV_PIX_FMT_NV12;
    assert(!av_hwframe_transfer_data(dst,gpu,0));
    av_frame_free(&gpu);
    assert(dst->format==AV_PIX_FMT_NV12 && dst->width==64 && dst->height==32);
    for (int p=0;p<2;p++)
        for (int y=0;y<(32>>p);y++)
            assert(!memcmp(host->data[p]+y*host->linesize[p],dst->data[p]+y*dst->linesize[p],64));
    av_frame_free(&host);
    av_frame_free(&dst);
}

int main(void) {
    AVBufferRef *device=NULL, *other=NULL, *alias=NULL, *derived=NULL;
    // AV_CUDA_USE_PRIMARY_CONTEXT 的公开值为 1。运行无需编译时 CUDA SDK。
    int ret=av_hwdevice_ctx_create(&device,AV_HWDEVICE_TYPE_CUDA,"0",NULL,1);
    if (ret < 0) {
        fprintf(stderr,"无法创建真实 CUDA 主上下文，返回 %d\n",ret);
        return 77;
    }
    AVBufferRef *manual=av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_CUDA);
    assert(manual);
    AVHWDeviceContext *src=(AVHWDeviceContext *)device->data;
    AVHWDeviceContext *dst=(AVHWDeviceContext *)manual->data;
    // 仅借用 AVCUDADeviceContext 的 cuda_ctx。原持有者始终最后释放。
    assert(src->hwctx && dst->hwctx);
    memcpy(dst->hwctx,src->hwctx,sizeof(void *));
    assert(!av_hwdevice_ctx_init(manual));
    av_buffer_unref(&manual);
    assert(!av_hwdevice_ctx_create_derived(&other,AV_HWDEVICE_TYPE_CUDA,device,0));
    assert(!av_hwdevice_ctx_create_derived_opts(&alias,AV_HWDEVICE_TYPE_CUDA,other,NULL,0));
    av_buffer_unref(&other);
    constraints(alias);
    AVBufferRef *pool=av_hwframe_ctx_alloc(alias);
    assert(pool);
    AVHWFramesContext *c=(AVHWFramesContext *)pool->data;
    c->format=AV_PIX_FMT_CUDA;
    c->sw_format=AV_PIX_FMT_NV12;
    c->width=64;
    c->height=32;
    c->initial_pool_size=2;
    assert(!av_hwframe_ctx_init(pool));
    for (int i=0;i<2;i++) {
        enum AVPixelFormat *formats=NULL;
        assert(!av_hwframe_transfer_get_formats(pool,i,&formats,0));
        assert(contains(formats,AV_PIX_FMT_NV12));
        av_free(formats);
    }
    assert(!av_hwframe_ctx_create_derived(&derived,AV_PIX_FMT_CUDA,alias,pool,0));
    av_buffer_unref(&derived);
    av_buffer_unref(&alias);
    for (int i=0;i<64;i++) copy_frame(pool,i);
    av_buffer_unref(&pool);
    av_buffer_unref(&device);
    puts("CUDA NV12 64/64");
    return 0;
}

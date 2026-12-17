// 选项查询、色彩元数据归一化和复用同一帧头的缩放判断。
#include <assert.h>
#include <stdio.h>
#include <libavutil/frame.h>
#include <libavutil/pixdesc.h>
#include <libswscale/swscale.h>

static void report(AVFrame *a, AVFrame *b) {
    printf("check %d %d %d %d\n",a->format, sws_test_frame(a,0),
        sws_test_frame(b,1),sws_is_noop(b,a));
}

int main(void) {
    const int formats[] = { AV_PIX_FMT_YUV420P, AV_PIX_FMT_YUV444P, AV_PIX_FMT_RGB24,
                            AV_PIX_FMT_NV12, AV_PIX_FMT_GRAY8, AV_PIX_FMT_YUVJ420P };
    printf("hw %d %d\n",sws_test_hw_format(AV_PIX_FMT_NONE), sws_test_hw_format(AV_PIX_FMT_CUDA));
    for (int i=0;i<=24;i++)
        printf("csp %d %d %d %d %d %d %d\n",i,sws_test_colorspace(i,0),sws_test_colorspace(i,1),
            sws_test_primaries(i,0),sws_test_primaries(i,1),sws_test_transfer(i,0),sws_test_transfer(i,1));
    printf("extended %d %d %d\n",sws_test_primaries(256,0),sws_test_transfer(256,0),sws_test_transfer(256,1));
    for (size_t n=0; n<sizeof(formats)/sizeof(*formats); ++n) {
        int fmt = formats[n];
        printf("fmt %d %d %d %d\n",fmt,sws_test_format(fmt,0),sws_test_format(fmt,1),
               sws_isSupportedEndiannessConversion(fmt));
        AVFrame *a=av_frame_alloc(), *b=av_frame_alloc();
        assert(a && b);
        a->width=b->width=64;
        a->height=b->height=48;
        a->format=b->format=fmt;
        report(a,b);
        b->color_range=AVCOL_RANGE_JPEG;
        report(a,b);
        b->color_range=a->color_range;
        b->colorspace=AVCOL_SPC_BT709;
        report(a,b);
        b->colorspace=a->colorspace;
        b->chroma_location=AVCHROMA_LOC_LEFT;
        report(a,b);
        a->chroma_location=AVCHROMA_LOC_CENTER;
        report(a,b);
        b->chroma_location=a->chroma_location;
        b->flags |= AV_FRAME_FLAG_INTERLACED;
        report(a,b);
        b->flags=0;
        b->color_primaries=AVCOL_PRI_RESERVED;
        report(a,b);
        b->color_primaries=a->color_primaries;
        b->color_trc=AVCOL_TRC_RESERVED;
        report(a,b);
        b->color_trc=a->color_trc;
        SwsContext *ctx=sws_alloc_context();
        assert(ctx && sws_frame_setup(ctx,b,a)>=0);
        sws_free_context(&ctx);
        av_frame_free(&a);
        av_frame_free(&b);
    }
    SwsVector *v = sws_allocVec(5);
    assert(v && v->length == 5 && v->coeff);
    sws_freeVec(v);
    SwsContext *ctx=sws_getContext(64,48,AV_PIX_FMT_YUV420P,32,24,AV_PIX_FMT_RGBA,
                                   SWS_BILINEAR,NULL,NULL,NULL);
    int *a,*b,ar,br,bright,contrast,sat;
    assert(ctx && !sws_getColorspaceDetails(ctx,&a,&ar,&b,&br,&bright,&contrast,&sat));
    printf("matrix %d %d %d %d %d %d %d\n",a[0],b[0],ar,br,bright,contrast,sat);
    sws_free_context(&ctx);
    return 0;
}

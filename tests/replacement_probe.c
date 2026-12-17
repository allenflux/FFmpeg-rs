// 生产替换前的独立差异探针。保留原版和兼容库的原始数据，不对差异设置放宽阈值。
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavformat/avformat.h>
#include <libavcodec/avcodec.h>
#include <libavutil/tx.h>

static void wave(const char *input) {
    AVFormatContext *c = NULL, *out = NULL;
    assert(!avformat_open_input(&c, input, NULL, NULL));
    assert(avformat_find_stream_info(c, NULL) >= 0);
    int idx = av_find_best_stream(c, AVMEDIA_TYPE_AUDIO, -1, -1, NULL, 0);
    assert(idx >= 0 && c->streams[idx]->codecpar->codec_id == AV_CODEC_ID_AAC);
    assert(!avformat_alloc_output_context2(&out, NULL, "wav", NULL));
    AVStream *s = avformat_new_stream(out, NULL);
    assert(s && !avcodec_parameters_copy(s->codecpar, c->streams[idx]->codecpar));
    s->codecpar->codec_tag = 0;
    s->time_base = c->streams[idx]->time_base;
    assert(!avio_open_dyn_buf(&out->pb));
    printf("wav/aac query %d\n", avformat_query_codec(out->oformat, AV_CODEC_ID_AAC, FF_COMPLIANCE_NORMAL));
    int ret = avformat_write_header(out, NULL);
    printf("wav/aac write_header %d\n", ret);
    if (ret >= 0) av_write_trailer(out);
    uint8_t *data = NULL;
    avio_close_dyn_buf(out->pb, &data);
    av_free(data);
    out->pb = NULL;
    avformat_free_context(out);
    avformat_close_input(&c);
}

static void transform(int amplitude) {
    AVTXContext *ctx = NULL;
    av_tx_fn tx = NULL;
    float scale = 1;
    _Alignas(64) int32_t in[256], out[256] = {0};
    for (int i=0; i<256; i++)
        in[i] = ((i * 131 + 23) % 47 - 19) * amplitude;
    assert(!av_tx_init(&ctx, &tx, AV_TX_INT32_MDCT, 1, 84, &scale, AV_TX_UNALIGNED));
    tx(ctx, out, in, sizeof(int32_t));
    printf("imdct84 %d",amplitude);
    for (int i=0; i<84; i++) printf(" %d",out[i]);
    putchar('\n');
    av_tx_uninit(&ctx);
}

static void gray(int w, int h) {
    AVFilterGraph *graph = avfilter_graph_alloc();
    assert(graph);
    AVFilterContext *src=avfilter_graph_alloc_filter(graph,avfilter_get_by_name("buffer"),"src");
    AVBufferSrcParameters *p=av_buffersrc_parameters_alloc();
    assert(src && p);
    p->width=w;
    p->height=h;
    p->format=AV_PIX_FMT_YUV420P;
    p->time_base=(AVRational){1,25};
    p->color_space=AVCOL_SPC_BT709;
    p->color_range=AVCOL_RANGE_MPEG;
    p->chroma_location=AVCHROMA_LOC_LEFT;
    assert(!av_buffersrc_parameters_set(src,p));
    av_free(p);
    assert(!avfilter_init_str(src,NULL));
    AVFilterContext *sink=NULL;
    assert(!avfilter_graph_create_filter(&sink,avfilter_get_by_name("buffersink"),"sink",
                                         "pixel_formats=gray8",NULL,graph));
    assert(!avfilter_link(src,0,sink,0));
    assert(!avfilter_graph_config(graph,NULL));
    AVFrame *a=av_frame_alloc(), *b=av_frame_alloc();
    assert(a && b);
    a->width=w;
    a->height=h;
    a->format=AV_PIX_FMT_YUV420P;
    a->colorspace=AVCOL_SPC_BT709;
    a->color_range=AVCOL_RANGE_MPEG;
    a->chroma_location=AVCHROMA_LOC_LEFT;
    assert(!av_frame_get_buffer(a,0));
    for(int j=0;j<h;j++)
        for(int i=0;i<w;i++) a->data[0][a->linesize[0]*j+i]=16+(j*w+i)%224;
    for(int plane=1;plane<=2;plane++)
        for(int j=0;j<h/2;j++) memset(a->data[plane]+a->linesize[plane]*j,128,w/2);
    assert(!av_buffersrc_write_frame(src,a));
    assert(!av_buffersink_get_frame(sink,b));
    assert(b->format==AV_PIX_FMT_GRAY8 && b->width==w && b->height==h);
    printf("gray %dx%d",w,h);
    for(int j=0;j<h;j++)
        for(int i=0;i<w;i++) printf(" %d",b->data[0][j*b->linesize[0]+i]);
    putchar('\n');
    av_frame_free(&a);
    av_frame_free(&b);
    avfilter_graph_free(&graph);
}

int main(int argc, char **argv) {
    assert(argc==2);
    av_log_set_level(AV_LOG_ERROR);
    wave(argv[1]);
    transform(1);
    transform(10033);
    for(int h=4;h<=16;h*=2)
        for(int w=2;w<=256;w+=2) gray(w,h);
    return 0;
}

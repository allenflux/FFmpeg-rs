// SPDX-License-Identifier: LGPL-2.1-or-later
/* 共用 9.1.git 头，分别链接原版和 Rust 版。所有场景只使用内存数据。 */
#include <assert.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include <libavcodec/bsf.h>
#include <libavcodec/packet.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavutil/channel_layout.h>
#include <libavutil/container_fifo.h>
#include <libavutil/fifo.h>
#include <libavutil/dict.h>
#include <libavutil/log.h>
#include <libavutil/mem.h>
#include <libavutil/refstruct.h>

/* 分别走空列表、单滤镜直接返回、多个滤镜串联的初始化和清理路径。 */
static void packet_chain(int count) {
    AVBSFList *list = av_bsf_list_alloc();
    AVBSFContext *first = NULL, *chain = NULL;
    AVDictionary *options = NULL;
    assert(list);
    assert(av_bsf_list_append2(list, "no_such_bsf", NULL) == AVERROR_BSF_NOT_FOUND);
    if (count) {
        assert(!av_bsf_alloc(av_bsf_get_by_name("null"), &first));
        assert(!av_bsf_list_append(list, first));
    }
    if (count == 3) {
        assert(!av_bsf_list_append2(list, "aac_adtstoasc", &options));
        assert(!av_bsf_list_append2(list, "null", NULL));
        assert(!options);
    }
    assert(!av_bsf_list_finalize(&list, &chain) && !list && chain);
    if (count == 1) assert(chain == first);
    chain->par_in->codec_id = AV_CODEC_ID_AAC;
    chain->par_in->codec_type = AVMEDIA_TYPE_AUDIO;
    chain->par_in->sample_rate = 44100;
    chain->time_base_in = (AVRational){1, 44100};
    assert(!av_bsf_init(chain));
    assert(chain->par_out->codec_id == AV_CODEC_ID_AAC);
    assert(chain->par_out->sample_rate == 44100);
    assert(chain->time_base_out.num == 1 && chain->time_base_out.den == 44100);

    AVPacket *in = av_packet_alloc(), *out = av_packet_alloc();
    assert(in && out);
    const uint8_t header[] = {255, 241, 80, 128, 1, 31, 252};
    unsigned checksum = 0;
    for (int i = 0; i < 4; ++i) {
        assert(av_bsf_receive_packet(chain, out) == AVERROR(EAGAIN));
        assert(!av_new_packet(in, 8));
        memcpy(in->data, header, 7);
        in->data[7] = 51 + i;
        in->pts = in->dts = 1024 * i;
        in->duration = 1024;
        assert(!av_bsf_send_packet(chain, in));
        assert(!in->buf && !in->size);
        assert(!av_bsf_receive_packet(chain, out));
        assert(out->pts == 1024 * i && out->duration == 1024);
        assert(out->size == (count == 3 ? 1 : 8));
        assert(out->data[out->size - 1] == 51 + i);
        size_t n = 0;
        const uint8_t *side = av_packet_get_side_data(out, AV_PKT_DATA_NEW_EXTRADATA, &n);
        if (count == 3 && !i) {
            assert(side && n == 2 && side[0] == 0x12 && side[1] == 0x10);
        } else {
            assert(!side && !n);
        }
        for (int j = 0; j < out->size; ++j) checksum = checksum * 31u + out->data[j];
        av_packet_unref(out);
    }
    assert(!av_bsf_send_packet(chain, NULL));
    assert(av_bsf_receive_packet(chain, out) == AVERROR_EOF);
    av_bsf_flush(chain);
    assert(av_bsf_receive_packet(chain, out) == AVERROR(EAGAIN));
    printf("bsf count=%d checksum=%08x\n", count, checksum);
    av_packet_free(&in);
    av_packet_free(&out);
    av_bsf_free(&chain);
    assert(!chain);
    av_bsf_list_free(&list);
    list = av_bsf_list_alloc();
    /* 不识别的选项仍属于调用者，不能遮蔽查找错误。 */
    assert(list && !av_dict_set(&options, "unknown", "keep", 0));
    assert(av_bsf_list_append2(list, "no_such_bsf", &options) == AVERROR_BSF_NOT_FOUND);
    assert(av_dict_count(options) == 1);
    assert(!av_bsf_list_append2(list, "null", &options));
    const AVDictionaryEntry *item = av_dict_get(options, "unknown", NULL, 0);
    assert(item && !strcmp(item->value, "keep") && av_dict_count(options) == 1);
    av_dict_free(&options);
    av_bsf_list_free(&list);
    assert(!list);
}

static void registered_filters(void) {
    const char *needed[] = {"buffer", "buffersink", "abuffer", "anull", "abuffersink",
                            "hflip", "vflip", "split", "hstack"};
    void *cursor = NULL;
    unsigned seen = 0, visited = 0;
    const AVFilter *f;
    while ((f = av_filter_iterate(&cursor))) {
        assert(f->name && ++visited < 10000);
        for (unsigned i = 0; i < sizeof(needed) / sizeof(*needed); i++) {
            if (strcmp(needed[i], f->name)) continue;
            assert(!(seen & (1u << i)) && avfilter_get_by_name(needed[i]) == f);
            seen |= 1u << i;
        }
    }
    assert(seen == (1u << (sizeof(needed) / sizeof(*needed))) - 1);
}

static AVFilterContext *node(AVFilterGraph *graph, const char *name, const char *args) {
    AVFilterContext *ctx = NULL;
    assert(!avfilter_graph_create_filter(&ctx, avfilter_get_by_name(name), name, args, NULL, graph));
    assert(ctx && ctx->graph == graph);
    return ctx;
}

static AVFilterInOut *port(AVFilterContext *ctx, const char *name) {
    AVFilterInOut *p = avfilter_inout_alloc();
    assert(p && (p->name = av_strdup(name)));
    p->filter_ctx = ctx;
    return p;
}

static AVFrame *picture(void) {
    AVFrame *a = av_frame_alloc();
    assert(a);
    a->width = 8;
    a->height = 4;
    a->format = AV_PIX_FMT_YUV420P;
    a->pts = 17;
    a->color_range = AVCOL_RANGE_MPEG;
    a->colorspace = AVCOL_SPC_BT709;
    a->chroma_location = AVCHROMA_LOC_LEFT;
    assert(!av_frame_get_buffer(a, 0));
    for (int y = 0; y < 4; ++y)
        for (int x = 0; x < 8; ++x)
            a->data[0][y * a->linesize[0] + x] = 16 + 8 * y + x;
    for (int p = 1; p <= 2; ++p)
        for (int y = 0; y < 2; ++y)
            memset(a->data[p] + y * a->linesize[p], 128, 4);
    return a;
}

static AVFilterContext *video_source(AVFilterGraph *g) {
    AVFilterContext *src = avfilter_graph_alloc_filter(g, avfilter_get_by_name("buffer"), "camera");
    AVBufferSrcParameters *p = av_buffersrc_parameters_alloc();
    assert(src && p);
    p->width = 8; p->height = 4;
    p->format = AV_PIX_FMT_YUV420P;
    p->time_base = (AVRational){1,25};
    p->color_space = AVCOL_SPC_BT709;
    p->color_range = AVCOL_RANGE_MPEG;
    p->chroma_location = AVCHROMA_LOC_LEFT;
    assert(!av_buffersrc_parameters_set(src, p));
    av_free(p);
    assert(!avfilter_init_str(src, NULL));
    return src;
}

static void video(void) {
    AVFilterGraph *g = avfilter_graph_alloc();
    assert(g);
    avfilter_graph_set_auto_convert(g, AVFILTER_AUTO_CONVERT_NONE);
    AVFilterContext *src = video_source(g);
    AVFilterContext *sink = node(g, "buffersink", NULL);
    /* 旧式 parse 接管两个端口描述链。函数返回后上层仅保留图上的上下文。 */
    assert(!avfilter_graph_parse(g, "[input]hflip,vflip[output]",
                                 port(sink, "output"), port(src, "input"), NULL));
    assert(!avfilter_graph_config(g, NULL));
    assert(av_buffersink_get_type(sink) == AVMEDIA_TYPE_VIDEO);
    assert(av_buffersink_get_format(sink) == AV_PIX_FMT_YUV420P);
    assert(av_buffersink_get_colorspace(sink) == AVCOL_SPC_BT709);
    assert(av_buffersink_get_color_range(sink) == AVCOL_RANGE_MPEG);
    assert(av_buffersink_get_chroma_location(sink) == AVCHROMA_LOC_LEFT);
    assert(av_buffersink_get_alpha_mode(sink) == AVALPHA_MODE_UNSPECIFIED);
    AVFrame *a = picture(), *out = av_frame_alloc();
    assert(out && !av_buffersrc_add_frame(src, a) && !a->buf[0]);
    assert(!av_buffersink_get_frame(sink, out) && out->pts == 17);
    assert(out->width == 8 && out->height == 4);
    for (int y = 0; y < 4; y++)
        for (int x = 0; x < 8; x++)
            assert(out->data[0][out->linesize[0]*y+x] == 47 - (y*8+x));
    printf("video type=%d color=%d/%d/%d/%d\n", av_buffersink_get_type(sink),
           av_buffersink_get_colorspace(sink), av_buffersink_get_color_range(sink),
           av_buffersink_get_chroma_location(sink), av_buffersink_get_alpha_mode(sink));
    av_frame_free(&a);
    av_frame_free(&out);
    avfilter_graph_free(&g);

    /* 禁止自动色彩转换时，不相容的输入和输出必须在配置阶段失败。 */
    g = avfilter_graph_alloc();
    assert(g);
    avfilter_graph_set_auto_convert(g, AVFILTER_AUTO_CONVERT_NONE);
    src = video_source(g);
    sink = node(g, "buffersink", "pixel_formats=gray8");
    assert(!avfilter_link(src, 0, sink, 0));
    assert(avfilter_graph_config(g, NULL) == AVERROR(EINVAL));
    avfilter_graph_free(&g);

    /* 允许自动转换时，灰度连线为全范围，帧仍保留源色度位置。 */
    g = avfilter_graph_alloc();
    assert(g);
    avfilter_graph_set_auto_convert(g, AVFILTER_AUTO_CONVERT_ALL);
    src = video_source(g);
    sink = node(g, "buffersink", "pixel_formats=gray8");
    assert(!avfilter_link(src, 0, sink, 0) && !avfilter_graph_config(g, NULL));
    assert(av_buffersink_get_format(sink) == AV_PIX_FMT_GRAY8);
    assert(av_buffersink_get_colorspace(sink) == AVCOL_SPC_UNSPECIFIED);
    assert(av_buffersink_get_color_range(sink) == AVCOL_RANGE_JPEG);
    assert(av_buffersink_get_chroma_location(sink) == AVCHROMA_LOC_UNSPECIFIED);
    assert(av_buffersink_get_alpha_mode(sink) == AVALPHA_MODE_UNSPECIFIED);
    AVRational tb = av_buffersink_get_time_base(sink);
    assert(tb.num == 1 && tb.den == 25);
    a = picture(); out = av_frame_alloc();
    assert(out && !av_buffersrc_add_frame(src, a));
    assert(!av_buffersink_get_frame(sink, out) && out->format == AV_PIX_FMT_GRAY8);
    assert(out->colorspace == AVCOL_SPC_UNSPECIFIED && out->color_range == AVCOL_RANGE_JPEG);
    assert(out->chroma_location == AVCHROMA_LOC_LEFT && out->data[0][0] == 0);
    assert(out->time_base.num == 0 && out->time_base.den == 1);
    av_frame_free(&a); av_frame_free(&out);
    avfilter_graph_free(&g);
}

static void segmented_video(void) {
    AVFilterGraph *g = avfilter_graph_alloc();
    AVFilterGraphSegment *seg = NULL;
    AVFilterInOut *in = NULL, *out = NULL;
    assert(g);
    avfilter_graph_set_auto_convert(g, AVFILTER_AUTO_CONVERT_ALL);
    const char *desc = "[camera]split=2[left][other];[other]hflip[right];[left][right]hstack=2[view]";
    assert(!avfilter_graph_segment_parse(g, desc, 0, &seg));
    assert(seg && seg->nb_chains == 3);
    assert(!avfilter_graph_segment_create_filters(seg, 0));
    assert(!avfilter_graph_segment_apply_opts(seg, 0));
    assert(!avfilter_graph_segment_init(seg, 0));
    assert(!avfilter_graph_segment_link(seg, 0, &in, &out));
    assert(in && !in->next && !strcmp(in->name, "camera"));
    assert(out && !out->next && !strcmp(out->name, "view"));
    avfilter_graph_segment_free(&seg);
    assert(!seg && g->nb_filters == 3);
    AVFilterContext *src = video_source(g);
    AVFilterContext *sink = node(g, "buffersink", NULL);
    assert(!avfilter_link(src, 0, in->filter_ctx, in->pad_idx));
    assert(!avfilter_link(out->filter_ctx, out->pad_idx, sink, 0));
    avfilter_inout_free(&in);
    avfilter_inout_free(&out);
    assert(!avfilter_graph_config(g, NULL));
    AVFrame *a = picture(), *b = av_frame_alloc();
    assert(b && !av_buffersrc_write_frame(src, a) && a->buf[0]);
    assert(!av_buffersink_get_frame(sink, b));
    assert(b->pts == 17 && b->width == 16 && b->height == 4);
    for (int y = 0; y < 4; y++)
        for (int x = 0; x < 16; x++)
            assert(b->data[0][b->linesize[0]*y+x] == 16 + y*8 + (x < 8 ? x : 15-x));
    printf("segment width=%d first=%u end=%u\n", b->width, b->data[0][0], b->data[0][15]);
    av_frame_free(&a);
    av_frame_free(&b);
    avfilter_graph_free(&g);
}

static void audio(void) {
    AVFilterGraph *g = avfilter_graph_alloc();
    assert(g);
    AVFilterContext *src = node(g, "abuffer", "time_base=1/48000:sample_fmt=s16:sample_rate=48000:channel_layout=stereo");
    AVFilterContext *sink = node(g, "abuffersink", NULL);
    assert(!avfilter_graph_parse(g, "anull", port(sink, "out"), port(src, "in"), NULL));
    assert(!avfilter_graph_config(g, NULL));
    av_buffersink_set_frame_size(sink, 4);
    assert(av_buffersink_get_type(sink) == AVMEDIA_TYPE_AUDIO);
    assert(av_buffersink_get_channels(sink) == 2 && av_buffersink_get_sample_rate(sink) == 48000);
    assert(av_buffersink_get_format(sink) == AV_SAMPLE_FMT_S16);
    AVFrame *a = av_frame_alloc(), *b = av_frame_alloc();
    assert(a && b);
    a->nb_samples = 4;
    a->sample_rate = 48000;
    a->format = AV_SAMPLE_FMT_S16;
    a->ch_layout = (AVChannelLayout)AV_CHANNEL_LAYOUT_STEREO;
    assert(!av_frame_get_buffer(a, 0));
    for (int j = 0; j < 6; j++) {
        a->pts = 4*j;
        a->duration = 4;
        for (int i = 0; i < 8; ++i) ((int16_t *)a->data[0])[i] = 8*j + i;
        assert(!av_buffersrc_write_frame(src, a));
        assert(!av_buffersink_get_frame(sink, b));
        assert(b->pts == 4*j && b->duration == 4 && b->nb_samples == 4);
        for (int i = 0; i < 8; i++) assert(((int16_t *)b->data[0])[i] == 8*j + i);
        av_frame_unref(b);
    }
    assert(!av_buffersrc_close(src, 24, 0));
    assert(av_buffersink_get_frame(sink, b) == AVERROR_EOF);
    av_frame_free(&a); av_frame_free(&b);
    avfilter_graph_free(&g);
}

/* 跨输入帧拼接，预览复用同一引用，EOF 后尾部不能填充静音。 */
static void audio_tail(void) {
    AVFilterGraph *g = avfilter_graph_alloc();
    assert(g);
    AVFilterContext *src = node(g, "abuffer", "time_base=1/48000:sample_fmt=s16:sample_rate=48000:channel_layout=stereo");
    AVFilterContext *sink = node(g, "abuffersink", NULL);
    assert(!avfilter_link(src, 0, sink, 0) && !avfilter_graph_config(g, NULL));
    av_buffersink_set_frame_size(sink, 6);
    AVFrame *a = av_frame_alloc(), *b = av_frame_alloc(), *peek = av_frame_alloc();
    assert(a && b && peek);
    a->nb_samples = 4;
    a->sample_rate = 48000;
    a->format = AV_SAMPLE_FMT_S16;
    a->ch_layout = (AVChannelLayout)AV_CHANNEL_LAYOUT_STEREO;
    assert(!av_frame_get_buffer(a, 0));
    for (int j = 0; j < 2; j++) {
        assert(!av_frame_make_writable(a));
        a->pts = 4*j;
        for (int i = 0; i < 8; ++i) ((int16_t *)a->data[0])[i] = 8*j + i;
        assert(!av_buffersrc_write_frame(src, a));
        if (!j) assert(av_buffersink_get_frame(sink, b) == AVERROR(EAGAIN));
    }
    assert(!av_buffersrc_close(src, 8, 0));
    assert(!avfilter_graph_request_oldest(g));
    assert(!av_buffersink_get_frame_flags(sink, NULL, AV_BUFFERSINK_FLAG_PEEK));
    assert(!av_buffersink_get_frame_flags(sink, peek, AV_BUFFERSINK_FLAG_PEEK));
    assert(!av_buffersink_get_frame(sink, b) && b->data[0] == peek->data[0]);
    assert(b->time_base.num == 0 && b->time_base.den == 1);
    assert(b->nb_samples == 6 && b->pts == 0 && b->duration == 4);
    for (int i = 0; i < 12; ++i) assert(((int16_t *)b->data[0])[i] == i);
    av_frame_unref(b);
    assert(!av_buffersink_get_frame(sink, b));
    assert(b->nb_samples == 2 && b->pts == 6 && b->duration == 4);
    for (int i = 0; i < 4; ++i) assert(((int16_t *)b->data[0])[i] == 12 + i);
    av_frame_unref(b);
    assert(av_buffersink_get_frame(sink, b) == AVERROR_EOF);
    av_frame_free(&peek); av_frame_free(&a); av_frame_free(&b);
    avfilter_graph_free(&g);
}

/* 逐项消费，强制回调跨回绕点。错误与主动停止须只提交成功处理的元素。 */
typedef struct Collector {
    int values[12];
    size_t count, stop;
    int status;
} Collector;

static int collect(void *opaque, void *input, size_t *n) {
    Collector *c = opaque;
    assert(*n && c->count < 12);
    if (c->count == c->stop) {
        *n = 0;
        return c->status;
    }
    *n = 1;
    c->values[c->count++] = *(int *)input;
    return 0;
}

static void ring(void) {
    AVFifo *f = av_fifo_alloc2(7, sizeof(int), 0);
    const int data[] = {0,1,2,3,4,5,6,7,8,9,10,11};
    assert(f && !av_fifo_write(f, data, 7));
    av_fifo_drain2(f, 5);
    assert(av_fifo_can_read(f) == 2 && av_fifo_can_write(f) == 5);
    assert(!av_fifo_write(f, data + 7, 5));
    Collector c = {.stop=12};
    size_t n = 5;
    assert(!av_fifo_peek_to_cb(f, collect, &c, &n, 1));
    assert(n == 5 && c.count == 5 && av_fifo_can_read(f) == 7);
    for (int i = 0; i < 5; ++i) assert(c.values[i] == i + 6);
    n = 2;
    assert(av_fifo_peek_to_cb(f, collect, &c, &n, 6) == AVERROR(EINVAL));
    assert(!n && c.count == 5);
    c = (Collector){.stop=3, .status=AVERROR(EIO)};
    n = 7;
    assert(av_fifo_read_to_cb(f, collect, &c, &n) == AVERROR(EIO));
    assert(n == 3 && c.count == 3 && av_fifo_can_read(f) == 4);
    c.status = 0;
    c.stop = 4;
    n = 4;
    assert(!av_fifo_read_to_cb(f, collect, &c, &n));
    assert(n == 1 && c.count == 4 && av_fifo_can_read(f) == 3);
    c.stop = 12;
    n = 3;
    assert(!av_fifo_read_to_cb(f, collect, &c, &n) && n == 3);
    for (int i = 0; i < 7; i++) assert(c.values[i] == i + 5);
    assert(!av_fifo_can_read(f) && av_fifo_can_write(f) == 7);
    printf("fifo consumed=%zu last=%d\n", c.count, c.values[6]);
    av_fifo_freep2(&f);
    assert(!f);
}

/* 自定义容器同时保存媒体包和上层关联对象。检查复制、移动、预览、失败和析构。 */
typedef struct Envelope {
    AVPacket *packet;
    void *key;
} Envelope;

typedef struct Trace {
    int alloc, reset, release, transfer, deleted;
} Trace;

static void key_cleanup(AVRefStructOpaque opaque, void *obj) {
    Trace *trace = opaque.nc;
    assert(*(int *)obj == 431);
    ++trace->deleted;
}

static void *envelope_alloc(void *opaque) {
    Trace *trace = opaque;
    Envelope *e = av_mallocz(sizeof(*e));
    assert(e && (e->packet = av_packet_alloc()));
    ++trace->alloc;
    return e;
}

static void envelope_reset(void *opaque, void *obj) {
    Trace *trace = opaque;
    Envelope *e = obj;
    ++trace->reset;
    av_packet_unref(e->packet);
    av_refstruct_unref(&e->key);
}

static void envelope_free(void *opaque, void *obj) {
    Trace *trace = opaque;
    Envelope *e = obj;
    assert(!e->packet->buf && !e->key);
    ++trace->release;
    av_packet_free(&e->packet);
    av_free(e);
}

static int envelope_transfer(void *opaque, void *dst, void *src, unsigned flags) {
    Trace *trace = opaque;
    Envelope *d = dst, *s = src;
    ++trace->transfer;
    assert(!d->packet->buf && !d->key && s->packet->buf && s->key);
    if (flags & AV_CONTAINER_FIFO_FLAG_USER) return AVERROR(EIO);
    if (flags & AV_CONTAINER_FIFO_FLAG_REF) {
        int ret = av_packet_ref(d->packet, s->packet);
        if (ret < 0) return ret;
        d->key = (void *)av_refstruct_ref_c(s->key);
    } else {
        av_packet_move_ref(d->packet, s->packet);
        d->key = s->key;
        s->key = NULL;
    }
    return 0;
}

static void containers(void) {
    Trace trace = {0};
    AVContainerFifo *q = av_container_fifo_alloc(&trace, envelope_alloc, envelope_reset,
                                                envelope_free, envelope_transfer, 0);
    Envelope in = {av_packet_alloc(), NULL}, out = {av_packet_alloc(), NULL};
    assert(q && in.packet && out.packet);
    in.key = av_refstruct_alloc_ext_c(sizeof(int), 0, (AVRefStructOpaque){.nc=&trace}, key_cleanup);
    assert(in.key && av_refstruct_exclusive(in.key));
    *(int *)in.key = 431;
    assert(!av_new_packet(in.packet, 10));
    in.packet->pts = 100;
    memset(in.packet->data, 17, 10);
    assert(av_container_fifo_write(q, &in, AV_CONTAINER_FIFO_FLAG_USER) == AVERROR(EIO));
    assert(!av_container_fifo_can_read(q) && in.packet->size == 10 && trace.reset == 1);
    assert(!av_container_fifo_write(q, &in, AV_CONTAINER_FIFO_FLAG_REF));
    assert(in.packet->buf && !av_refstruct_exclusive(in.key));
    in.packet->pts = 200;
    assert(!av_container_fifo_write(q, &in, 0));
    assert(!in.packet->buf && !in.key && av_container_fifo_can_read(q) == 2);
    void *borrowed = NULL;
    int transfers = trace.transfer;
    assert(!av_container_fifo_peek(q, &borrowed, 1));
    Envelope *peek = borrowed;
    assert(peek && peek->packet->pts == 200 && trace.transfer == transfers);
    assert(!av_container_fifo_read(q, &out, 0));
    assert(out.packet->pts == 100 && out.packet->data[9] == 17);
    assert(out.key == peek->key && !av_refstruct_exclusive(out.key));
    av_container_fifo_drain(q, 1);
    assert(!av_container_fifo_can_read(q) && av_refstruct_exclusive(out.key));
    av_refstruct_unref(&out.key);
    av_packet_unref(out.packet);
    assert(trace.deleted == 1);
    assert(av_container_fifo_read(q, &out, 0) == AVERROR(EINVAL));

    /* 关闭池后，排队中的引用仍要存活，直到读取失败或整个队列关闭。 */
    AVRefStructPool *pool = av_refstruct_pool_alloc(sizeof(int), 0);
    assert(pool && (in.key = av_refstruct_pool_get(pool)));
    *(int *)in.key = 777;
    assert(!av_new_packet(in.packet, 3));
    assert(!av_container_fifo_write(q, &in, AV_CONTAINER_FIFO_FLAG_REF));
    assert(!av_container_fifo_write(q, &in, 0));
    av_refstruct_pool_uninit(&pool);
    assert(!pool);
    assert(av_container_fifo_read(q, &out, AV_CONTAINER_FIFO_FLAG_USER) == AVERROR(EIO));
    assert(!out.key && !out.packet->buf && av_container_fifo_can_read(q) == 1);
    assert(!av_container_fifo_peek(q, &borrowed, 0));
    peek = borrowed;
    assert(*(int *)peek->key == 777 && av_refstruct_exclusive(peek->key));
    av_container_fifo_free(&q);
    assert(!q && trace.alloc == trace.release && trace.alloc == 2);
    printf("containers alloc=%d reset=%d free=%d transfers=%d\n",
           trace.alloc, trace.reset, trace.release, trace.transfer);
    av_packet_free(&in.packet);
    av_packet_free(&out.packet);
}

int main(void) {
    av_log_set_level(AV_LOG_QUIET);
    packet_chain(0);
    packet_chain(1);
    packet_chain(3);
    registered_filters();
    video();
    segmented_video();
    audio();
    audio_tail();
    ring();
    containers();
    puts("routing OK");
    return 0;
}

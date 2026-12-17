/* 原 9.1.git 与 Rust 库共用的 C 客户端。测试输入完全在内存中生成。 */
#include <assert.h>
#include <errno.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavutil/mem.h>
#include <libavutil/log.h>
#include <libavutil/opt.h>

_Static_assert(offsetof(AVFilterContext, graph) == 80 &&
               offsetof(AVFilterContext, nb_outputs) == 64, "AVFilterContext");
_Static_assert(offsetof(AVFilterLink, time_base) == 96 &&
               offsetof(AVFilterLink, w) == 40, "AVFilterLink");
_Static_assert(offsetof(AVFilterGraph, nb_filters) == 16, "AVFilterGraph");
_Static_assert(sizeof(AVBufferSrcParameters) == 112, "AVBufferSrcParameters");

static AVFilterContext *create(AVFilterGraph *g, const char *filter,
                               const char *name, const char *options)
{
    AVFilterContext *c = NULL;
    const AVFilter *f = avfilter_get_by_name(filter);
    assert(f && strcmp(f->name, filter) == 0);
    assert(!avfilter_graph_create_filter(&c, f, name, options, NULL, g));
    assert(c && c->graph == g && c->filter == f && !strcmp(c->name, name));
    assert(avfilter_graph_get_filter(g, name) == c);
    return c;
}

static AVFilterInOut *port(AVFilterContext *c, const char *name)
{
    AVFilterInOut *io = avfilter_inout_alloc();
    assert(io);
    io->filter_ctx = c;
    io->name = av_strdup(name);
    assert(io->name);
    return io;
}

static AVFrame *sample(void)
{
    AVFrame *frame = av_frame_alloc();
    assert(frame);
    frame->width = 8;
    frame->height = 4;
    frame->format = AV_PIX_FMT_YUV420P;
    frame->pts = 42;
    frame->duration = 1;
    assert(!av_frame_get_buffer(frame, 0));
    for (int y = 0; y < 4; ++y)
        for (int x = 0; x < 8; ++x)
            frame->data[0][y * frame->linesize[0] + x] = y * 8 + x;
    for (int p = 1; p <= 2; ++p)
        for (int y = 0; y < 2; ++y)
            memset(frame->data[p] + y * frame->linesize[p], 128, 4);
    return frame;
}

static void verify_split(void)
{
    AVFilterGraph *g = avfilter_graph_alloc();
    AVFilterContext *src = create(g, "buffer", "in",
        "video_size=8x4:pix_fmt=0:time_base=1/25:pixel_aspect=1/1:frame_rate=25/1");
    AVFilterContext *sink = create(g, "buffersink", "out", NULL);
    AVFilterInOut *inputs = port(sink, "out"), *outputs = port(src, "in");
    assert(avfilter_graph_parse_ptr(g,
        "[in]split=2[a][b];[b]hflip[m];[a][m]hstack=2[out]",
        &inputs, &outputs, NULL) == 0);
    assert(!inputs && !outputs);
    assert(!avfilter_graph_set_max_buffered_frames(g, AVMEDIA_TYPE_VIDEO, 1));
    assert(!avfilter_graph_config(g, NULL));
    char *dump = avfilter_graph_dump(g, NULL);
    assert(dump && strstr(dump, "hstack") && strstr(dump, "16x4"));
    av_free(dump);
    assert(g->nb_filters == 5 && g->filters[0] == src);
    assert(src->nb_outputs == 1 && src->outputs[0]->src == src && src->outputs[0]->w == 8);
    assert(sink->nb_inputs == 1 && sink->inputs[0]->dst == sink && sink->inputs[0]->w == 16);
    assert(av_buffersink_get_w(sink) == 16 && av_buffersink_get_h(sink) == 4);
    assert(av_buffersink_get_format(sink) == AV_PIX_FMT_YUV420P);
    assert(av_buffersink_get_frame_rate(sink).num == 25);
    assert(av_buffersink_get_time_base(sink).den == 25);
    assert(av_buffersink_get_sample_aspect_ratio(sink).num == 1);
    AVFrame *in = sample(), *out = av_frame_alloc(), *peek = av_frame_alloc();
    assert(out && peek);
    assert(av_buffersink_get_frame_flags(sink, out, AV_BUFFERSINK_FLAG_NO_REQUEST) == AVERROR(EAGAIN));
    assert(av_buffersrc_get_nb_failed_requests(src) == 0);
    assert(av_buffersink_get_frame(sink, out) == AVERROR(EAGAIN));
    /* 两条分支分别从 split 和 hflip 请求输入。 */
    assert(av_buffersrc_get_nb_failed_requests(src) == 2);
    printf("split empty=%u\n", av_buffersrc_get_nb_failed_requests(src));
    assert(!av_buffersrc_write_frame(src, in) && in->buf[0]);
    assert(av_buffersrc_get_nb_failed_requests(src) == 0);
    /* 连线容量不足时，KEEP_REF 与移动帧引用的所有权行为不同。 */
    assert(av_buffersrc_write_frame(src, in) == AVERROR(ENOMEM) && in->buf[0]);
    AVFrame *extra = sample();
    assert(av_buffersrc_add_frame(src, extra) == AVERROR(ENOMEM) && !extra->buf[0]);
    av_frame_free(&extra);
    assert(!avfilter_graph_set_max_buffered_frames(g, AVMEDIA_TYPE_VIDEO, 4));
    assert(!avfilter_graph_set_max_buffered_frames(g, AVMEDIA_TYPE_AUDIO, 1));
    assert(avfilter_graph_set_max_buffered_frames(g, AVMEDIA_TYPE_NB, 0) == AVERROR(EINVAL));
    assert(av_buffersink_get_frame_flags(sink, out, AV_BUFFERSINK_FLAG_NO_REQUEST) == AVERROR(EAGAIN));
    assert(!av_buffersink_get_frame_flags(sink, NULL, AV_BUFFERSINK_FLAG_PEEK));
    assert(!av_buffersink_get_frame_flags(sink, peek, AV_BUFFERSINK_FLAG_PEEK));
    assert(!av_buffersink_get_frame(sink, out));
    assert(out->data[0] == peek->data[0]);
    av_frame_free(&peek);
    assert(out->pts == 42 && out->duration == 0 && out->width == 16 && out->height == 4);
    for (int y = 0; y < 4; ++y)
        for (int x = 0; x < 16; ++x)
            assert(out->data[0][y * out->linesize[0] + x] == y * 8 + (x < 8 ? x : 15 - x));
    av_frame_unref(out);
    assert(!av_buffersrc_add_frame(src, in) && !in->buf[0]);
    assert(!av_buffersrc_close(src, 43, 0));
    assert(av_buffersrc_get_status(src) == AVERROR(EOF));
    printf("source status=%d\n", av_buffersrc_get_status(src));
    assert(!av_buffersink_get_frame(sink, out));
    av_frame_unref(out);
    assert(av_buffersink_get_frame(sink, out) == AVERROR_EOF);
    av_frame_free(&in);
    av_frame_free(&out);
    avfilter_graph_free(&g);
    assert(!g);
}

static void verify_open_ports(void)
{
    AVFilterGraph *g = avfilter_graph_alloc();
    AVFilterInOut *inputs = NULL, *outputs = NULL;
    assert(avfilter_graph_parse2(g, "[entry]crop=4:2:0:0,vflip[exit]", &inputs, &outputs) == 0);
    assert(inputs && !strcmp(inputs->name, "entry") && outputs && !strcmp(outputs->name, "exit"));
    AVFilterContext *src = avfilter_graph_alloc_filter(g, avfilter_get_by_name("buffer"), "src");
    AVBufferSrcParameters *p = av_buffersrc_parameters_alloc();
    assert(src && p);
    p->width = 8;
    p->height = 4;
    p->format = AV_PIX_FMT_YUV420P;
    p->time_base = (AVRational){1, 25};
    assert(!av_buffersrc_parameters_set(src, p));
    av_free(p);
    assert(!avfilter_init_str(src, NULL));
    AVFilterContext *sink = create(g, "buffersink", "sink", NULL);
    assert(!avfilter_link(src, 0, inputs->filter_ctx, inputs->pad_idx));
    assert(!avfilter_link(outputs->filter_ctx, outputs->pad_idx, sink, 0));
    avfilter_inout_free(&inputs);
    avfilter_inout_free(&outputs);
    assert(!inputs && !outputs);
    assert(!avfilter_graph_config(g, NULL));
    AVFrame *in = sample(), *out = av_frame_alloc();
    assert(!av_buffersrc_add_frame(src, in));
    assert(!av_buffersink_get_frame(sink, out));
    assert(out->width == 4 && out->height == 2 && out->data[0][0] == 8);
    avfilter_graph_free(&g);
    assert(out->data[0][out->linesize[0]] == 0);
    av_frame_free(&in);
    av_frame_free(&out);
}

static void verify_options(void)
{
    AVFilterGraph *g = avfilter_graph_alloc();
    AVFilterContext *src = avfilter_graph_alloc_filter(g, avfilter_get_by_name("buffer"), "in");
    AVFilterContext *sink = avfilter_graph_alloc_filter(g, avfilter_get_by_name("buffersink"), "out");
    assert(src && sink);
    assert(src->av_class == avfilter_get_class());
    assert(!strcmp(src->av_class->item_name(src), "in"));
    assert(av_opt_set_int(g, "width", 8, AV_OPT_SEARCH_CHILDREN) == AVERROR_OPTION_NOT_FOUND);
    assert(!av_opt_set_int(src, "width", 8, AV_OPT_SEARCH_CHILDREN));
    assert(!av_opt_set_int(src, "height", 4, AV_OPT_SEARCH_CHILDREN));
    assert(!av_opt_set_q(src, "time_base", (AVRational){1, 25}, AV_OPT_SEARCH_CHILDREN));
    AVDictionary *opts = NULL;
    assert(!av_dict_set(&opts, "pix_fmt", "yuv420p", 0));
    assert(!av_dict_set(&opts, "other", "preserve", 0));
    assert(!avfilter_init_dict(src, &opts));
    int width = 0, height = 0;
    AVRational time_base;
    enum AVPixelFormat fmt;
    assert(!av_opt_get_image_size(src, "video_size", AV_OPT_SEARCH_CHILDREN, &width, &height));
    assert(width == 8 && height == 4);
    assert(!av_opt_get_q(src, "time_base", AV_OPT_SEARCH_CHILDREN, &time_base));
    assert(time_base.num == 1 && time_base.den == 25);
    assert(!av_opt_get_pixel_fmt(src, "pix_fmt", AV_OPT_SEARCH_CHILDREN, &fmt));
    assert(fmt == AV_PIX_FMT_YUV420P);
    assert(av_dict_count(opts) == 1 && av_dict_get(opts, "other", NULL, 0));
    av_dict_free(&opts);
    assert(!av_opt_set(sink, "pixel_formats", "gray8", AV_OPT_SEARCH_CHILDREN));
    assert(!avfilter_init_dict(sink, NULL));
    AVFilterInOut *inputs = port(sink, "out"), *outputs = port(src, "in");
    assert(!avfilter_graph_parse_ptr(g, "scale=4:2,transpose=cclock", &inputs, &outputs, NULL));
    assert(!avfilter_graph_config(g, NULL));
    assert(av_buffersink_get_format(sink) == AV_PIX_FMT_GRAY8);
    assert(avfilter_graph_request_oldest(g) == AVERROR(EAGAIN));
    AVFrame *in = sample(), *out = av_frame_alloc();
    assert(!av_buffersrc_add_frame_flags(src, in, AV_BUFFERSRC_FLAG_KEEP_REF));
    assert(!avfilter_graph_request_oldest(g));
    assert(!av_buffersink_get_frame(sink, out));
    assert(out->format == AV_PIX_FMT_GRAY8 && out->width == 2 && out->height == 4);
    assert(out->data[0] && !out->data[1]);
    av_frame_free(&in);
    av_frame_free(&out);
    avfilter_free(src);
    assert(!avfilter_graph_get_filter(g, "in"));
    avfilter_graph_free(&g);
}

static void verify_timestamps_and_links(void)
{
    AVFilterGraph *g = avfilter_graph_alloc();
    AVFilterContext *src = create(g, "buffer", "entry", "video_size=8x4:pix_fmt=0:time_base=1/25");
    AVFilterContext *sink = create(g, "buffersink", "exit", NULL);
    AVFilterInOut *inputs = port(sink, "out"), *outputs = port(src, "in");
    assert(avfilter_graph_parse_ptr(g, "null,unknown", &inputs, &outputs, NULL) == AVERROR_FILTER_NOT_FOUND);
    /* 解析失败后图已清空，链表归用户，链表里的旧上下文不得再次使用。 */
    assert(inputs && outputs && !g->filters && !g->nb_filters);
    avfilter_inout_free(&inputs);
    avfilter_inout_free(&outputs);
    src = create(g, "buffer", "entry", "video_size=8x4:pix_fmt=0:time_base=1/25");
    sink = create(g, "buffersink", "exit", NULL);
    inputs = port(sink, "out");
    outputs = port(src, "in");
    assert(!avfilter_graph_parse_ptr(g, "select='not(mod(n,2))',setpts=PTS-STARTPTS",
                                     &inputs, &outputs, NULL));
    AVFilterContext *fade = create(g, "fade", "fade", "in:0:2");
    assert(!avfilter_insert_filter(sink->inputs[0], fade, 0, 0));
    assert(sink->inputs[0]->src == fade);
    assert(!avfilter_graph_config(g, NULL));
    AVFrame *input = sample(), *output = av_frame_alloc();
    for (int i = 0; i < 5; i++) {
        input->pts = i + 42;
        assert(!av_buffersrc_write_frame(src, input));
        int ret = av_buffersink_get_frame(sink, output);
        if (i & 1) {
            assert(ret == AVERROR(EAGAIN));
        } else {
            assert(!ret && output->pts == i);
            assert(output->data[0][0] == 16 - i * 4);
            av_frame_unref(output);
        }
    }
    av_frame_free(&input);
    av_frame_free(&output);
    avfilter_graph_free(&g);
}

int main(void)
{
    /* 失败场景下日志含运行期指针。只回放公开返回值和分支状态。 */
    av_log_set_level(AV_LOG_QUIET);
    assert(avfilter_version() == LIBAVFILTER_VERSION_INT);
    assert(!avfilter_get_by_name("does_not_exist"));
    const AVFilter *f = avfilter_get_by_name("hflip");
    assert(avfilter_filter_pad_count(f, 1) == 1);
    assert(avfilter_pad_get_type(f->inputs, 0) == AVMEDIA_TYPE_VIDEO);
    assert(!strcmp(avfilter_pad_get_name(f->inputs, 0), "default"));
    verify_split();
    verify_open_ports();
    verify_options();
    verify_timestamps_and_links();
    puts("libavfilter ABI OK");
    return 0;
}

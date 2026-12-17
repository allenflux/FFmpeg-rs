// SPDX-License-Identifier: LGPL-2.1-or-later
/* 使用 9.1.git 公开头。两条转换路径先逐字节互检，再写出全部可见像素供跨库比较。 */
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavutil/cpu.h>
#include <libavutil/frame.h>
#include <libavutil/log.h>
#include <libavutil/mem.h>
#include <libswscale/swscale.h>

#define COUNT(a) (sizeof(a) / sizeof((a)[0]))

static void reverse_stride(AVFrame *frame, int plane, int rows) {
    frame->data[plane] += (rows - 1) * frame->linesize[plane];
    frame->linesize[plane] *= -1;
}

static void check(int w, int h, int space, int range, int location, int pattern, int reverse) {
    AVFrame *a = av_frame_alloc(), *b = av_frame_alloc(), *c = av_frame_alloc();
    assert(a && b && c);
    a->width = w;
    a->height = h;
    a->format = AV_PIX_FMT_YUV420P;
    a->colorspace = space;
    a->color_range = range;
    a->chroma_location = location;
    assert(!av_frame_get_buffer(a, 0));
    for (int p = 0; p < 3; ++p) {
        int rows = p ? (h + 1) / 2 : h;
        int cols = p ? (w + 1) / 2 : w;
        if (reverse)
            reverse_stride(a, p, rows);
        for (int y = 0; y < rows; ++y) {
            uint8_t *row = a->data[p] + y * a->linesize[p];
            for (int x = 0; x < cols; ++x) {
                if (pattern == 0)
                    row[x] = p ? 128 : y * w + x;
                else if (pattern == 1)
                    row[x] = p ? x * p * 79 + y * 53 + p * 61 : x * 97 + y * 37 + 33;
                else
                    row[x] = (x ^ y ^ p) & 1 ? 0 : 255;
            }
        }
    }

    AVFilterGraph *graph = avfilter_graph_alloc();
    assert(graph);
    AVFilterContext *src = avfilter_graph_alloc_filter(graph, avfilter_get_by_name("buffer"), "src");
    AVBufferSrcParameters *config = av_buffersrc_parameters_alloc();
    assert(src && config);
    config->width = w;
    config->height = h;
    config->format = a->format;
    config->color_space = space;
    config->color_range = range;
    config->chroma_location = location;
    config->time_base = (AVRational){1, 25};
    assert(!av_buffersrc_parameters_set(src, config));
    av_free(config);
    assert(!avfilter_init_str(src, NULL));
    AVFilterContext *sink = NULL;
    assert(!avfilter_graph_create_filter(&sink, avfilter_get_by_name("buffersink"), "sink",
                                         "pixel_formats=gray8", NULL, graph));
    assert(!avfilter_link(src, 0, sink, 0));
    assert(!avfilter_graph_config(graph, NULL));
    assert(!av_buffersrc_write_frame(src, a));
    assert(!av_buffersink_get_frame(sink, b));
    assert(b->format == AV_PIX_FMT_GRAY8 && b->width == w && b->height == h);

    SwsContext *ctx = sws_alloc_context();
    assert(ctx);
    c->width = w;
    c->height = h;
    c->format = AV_PIX_FMT_GRAY8;
    if (reverse) {
        assert(!av_frame_get_buffer(c, 0));
        reverse_stride(c, 0, h);
    }
    assert(!sws_scale_frame(ctx, c, a));
    printf("%d %d %d %d %d %d %d\n", w, h, space, range, location, pattern, reverse);
    for (int y = 0; y < h; ++y) {
        const uint8_t *first = b->data[0] + y * b->linesize[0];
        const uint8_t *second = c->data[0] + y * c->linesize[0];
        if (memcmp(first, second, w)) {
            fprintf(stderr, "滤镜与 swscale 不同，%dx%d 行=%d 矩阵=%d 范围=%d 色度=%d 图案=%d 反向=%d\n",
                    w, h, y, space, range, location, pattern, reverse);
            assert(0);
        }
        assert(fwrite(first, 1, w, stdout) == (size_t)w);
    }
    sws_free_context(&ctx);
    avfilter_graph_free(&graph);
    av_frame_free(&a);
    av_frame_free(&b);
    av_frame_free(&c);
}

int main(int argc, char **argv) {
    av_log_set_level(AV_LOG_ERROR);
    if (argc > 1 && !strcmp(argv[1], "--scalar"))
        av_force_cpu_flags(0);
    /* 旧差异列表中的 1,440 组奇数高度与 960 组偶数高度。 */
    const int widths[] = {2,4,6,8,14,16,18,24,32,48,64,128,130,254,256,1,3,7,9,17,31,63,127,255};
    const int heights[] = {4,16,17,3,1};
    const int spaces[] = {1,2,5,6,9};
    for (size_t y = 0; y < COUNT(heights); ++y)
        for (size_t x = 0; x < COUNT(widths); ++x)
            for (size_t c = 0; c < COUNT(spaces); ++c)
                for (int range = 1; range <= 2; ++range)
                    for (int pattern = 0; pattern <= 1; ++pattern)
                        check(widths[x], heights[y], spaces[c], range, AVCHROMA_LOC_LEFT, pattern, 0);

    /* 覆盖单抽头、双抽头、普通双三次核、所有色度位置及奇宽全色度重建。 */
    const int more_w[] = {1,2,3,4,7,8,9,10,11,12,13,14,15,16,17,18,31,32,37};
    const int more_h[] = {1,3,5,7,9,11,13,15,17,19,23,31,37,61};
    const int matrices[] = {AVCOL_SPC_BT709, AVCOL_SPC_BT2020_NCL};
    for (size_t y = 0; y < COUNT(more_h); ++y)
        for (size_t x = 0; x < COUNT(more_w); ++x)
            for (size_t c = 0; c < COUNT(matrices); ++c)
                for (int range = 1; range <= 2; ++range)
                    for (int loc = 0; loc <= 6; ++loc)
                        check(more_w[x], more_h[y], matrices[c], range, loc, 1, 0);

    /* 负行距和饱和色度单独交叉，避免仅在水平渐变图上成立。 */
    const int wide[] = {23,64,117,192,255,256};
    for (size_t i = 0; i < COUNT(wide); ++i)
        for (int loc = 0; loc <= 6; ++loc)
            for (int pattern = 1; pattern <= 2; ++pattern)
                check(wide[i], 47, AVCOL_SPC_BT709, AVCOL_RANGE_MPEG, loc, pattern, 1);
    return fflush(stdout) != 0;
}

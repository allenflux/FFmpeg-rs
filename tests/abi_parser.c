// SPDX-License-Identifier: LGPL-2.1-or-later
// 仅离线验证。原始 ADTS 和真实视频都按不同长度分片，核对输出边界与每个字节。
#include <assert.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <libavcodec/avcodec.h>
#include <libavcodec/bsf.h>
#include <libavformat/avformat.h>
#include <libavutil/mem.h>

_Static_assert(sizeof(AVCodecParserContext) == 336 &&
               offsetof(AVCodecParserContext, flags) == 184 &&
               offsetof(AVCodecParserContext, duration) == 296, "AVCodecParserContext");

static int check(enum AVCodecID id, const uint8_t *data, int bytes,
                 int chunk, int expected, int width, int height)
{
    AVCodecParserContext *parser = av_parser_init(id);
    AVCodecContext *ctx = avcodec_alloc_context3(NULL);
    assert(parser && parser->parser->codec_ids[0] == id && ctx);
    ctx->codec_id = id;
    ctx->codec_type = avcodec_get_type(id);
    int in = 0, out = 0, frames = 0, keys = 0;
    for (;;) {
        int n = bytes - in;
        if (n > chunk) n = chunk;
        uint8_t *frame = NULL;
        int size = 0;
        int used = av_parser_parse2(parser, ctx, &frame, &size,
                                    n ? data + in : NULL, n, in, in, in);
        assert(used >= 0 && used <= n && (used || size || !n));
        if (size) {
            assert(frame && size > 0 && size <= bytes - out);
            assert(memcmp(frame, data + out, size) == 0);
            if (id == AV_CODEC_ID_AAC) {
                assert(size == 8 && parser->duration == 0 && parser->key_frame == 1);
                assert(ctx->sample_rate == 0 && ctx->profile == AV_PROFILE_AAC_LOW);
            } else {
                assert(parser->width == width && parser->height == height);
                keys += parser->key_frame == 1;
            }
            out += size;
            assert(++frames <= expected);
        }
        if (!n && !size) break;
        in += used;
    }
    assert(frames == expected && out == bytes);
    if (id != AV_CODEC_ID_AAC) assert(keys > 0);
    av_parser_close(parser);
    avcodec_free_context(&ctx);
    return frames;
}

static void video(const char *path)
{
    AVFormatContext *fmt = NULL;
    AVPacket *p = av_packet_alloc();
    AVBSFContext *bsf = NULL;
    assert(p && !avformat_open_input(&fmt, path, NULL, NULL));
    assert(avformat_find_stream_info(fmt, NULL) >= 0);
    int index = av_find_best_stream(fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    assert(index >= 0);
    const AVStream *st = fmt->streams[index];
    enum AVCodecID id = st->codecpar->codec_id;
    assert(id == AV_CODEC_ID_H264 || id == AV_CODEC_ID_HEVC);
    const char *name = id == AV_CODEC_ID_H264 ? "h264_mp4toannexb" : "hevc_mp4toannexb";
    assert(!av_bsf_alloc(av_bsf_get_by_name(name), &bsf));
    assert(!avcodec_parameters_copy(bsf->par_in, st->codecpar));
    bsf->time_base_in = st->time_base;
    assert(!av_bsf_init(bsf));
    // 限制测试样片的缓存总量。实际解析器无需将全片读进内存。
    const int max = 16 << 20;
    uint8_t *raw = av_mallocz(max + AV_INPUT_BUFFER_PADDING_SIZE);
    int size = 0, count = 0;
    assert(raw);
    while (av_read_frame(fmt, p) == 0) {
        if (p->stream_index == index) {
            assert(!av_bsf_send_packet(bsf, p));
            assert(!av_bsf_receive_packet(bsf, p));
            assert(p->size > 0 && p->size <= max - size);
            memcpy(raw + size, p->data, p->size);
            size += p->size;
            count++;
        }
        av_packet_unref(p);
    }
    assert(count && size);
    int chunks[] = {1, 13, 4096, size};
    for (unsigned i = 0; i < sizeof(chunks)/sizeof(chunks[0]); ++i)
        check(id, raw, size, chunks[i], count, st->codecpar->width, st->codecpar->height);
    printf("parser %s frames=%d bytes=%d\n", avcodec_get_name(id), count, size);
    av_free(raw);
    av_packet_free(&p);
    av_bsf_free(&bsf);
    avformat_close_input(&fmt);
}

int main(int argc, char **argv)
{
    void *opaque = NULL;
    unsigned found = 0;
    const AVCodecParser *parser;
    while ((parser = av_parser_iterate(&opaque)))
        if (parser->codec_ids[0] == AV_CODEC_ID_H264) found++;
    assert(found == 1 && !av_parser_init(AV_CODEC_ID_NONE));
    uint8_t bytes[32 + AV_INPUT_BUFFER_PADDING_SIZE] = {0};
    const uint8_t frame[] = {255, 241, 80, 128, 1, 31, 252, 42};
    for (int i = 0; i < 4; ++i) memcpy(bytes + i * 8, frame, 8);
    for (int n = 1; n <= 32; ++n)
        check(AV_CODEC_ID_AAC, bytes, 32, n, 4, 0, 0);
    for (int i = 1; i < argc; ++i) video(argv[i]);
    puts("parser ok");
    return 0;
}

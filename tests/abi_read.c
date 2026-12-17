/* 只做离线 ABI 验证。使用原工程 9.1.git 头文件，链接本项目的 Rust 库。 */
#include <assert.h>
#include <inttypes.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <libavformat/avformat.h>

_Static_assert(sizeof(AVFormatContext) == 488 &&
               offsetof(AVFormatContext, duration) == 104, "AVFormatContext");
_Static_assert(sizeof(AVStream) == 216 && offsetof(AVStream, codecpar) == 16, "AVStream");
_Static_assert(sizeof(AVCodecParameters) == 184 &&
               offsetof(AVCodecParameters, sample_rate) == 152, "AVCodecParameters");
_Static_assert(sizeof(AVPacket) == 104 && offsetof(AVPacket, duration) == 64, "AVPacket");

int main(int argc, char **argv)
{
    if (argc != 2) {
        fprintf(stderr, "用法：%s 输入文件\n", argv[0]);
        return 2;
    }

    AVFormatContext *ctx = NULL;
    int ret = avformat_open_input(&ctx, argv[1], NULL, NULL);
    if (ret < 0) {
        assert(!ctx);
        fprintf(stderr, "打开失败，错误码 %d\n", ret);
        return 1;
    }
    ret = avformat_find_stream_info(ctx, NULL);
    assert(ret >= 0 && ctx->nb_streams > 0 && ctx->streams);
    assert(ctx->url && !strcmp(ctx->url, argv[1]));
    printf("%s duration=%" PRId64 " streams=%u\n", ctx->iformat->name, ctx->duration, ctx->nb_streams);
    for (unsigned i = 0; i < ctx->nb_streams; ++i) {
        AVStream *s = ctx->streams[i];
        AVCodecParameters *par = s->codecpar;
        assert(s->index == (int)i && par && s->time_base.den > 0);
        ret = av_find_best_stream(ctx, par->codec_type, i, -1, NULL, 0);
        assert(ret == (int)i);
        printf("%u %s %dx%d %dHz %dch time_base=%d/%d duration=%" PRId64 " frames=%" PRId64 "\n",
               i, avcodec_get_name(par->codec_id), par->width, par->height,
               par->sample_rate, par->ch_layout.nb_channels, s->time_base.num,
               s->time_base.den, s->duration, s->nb_frames);
    }

    AVPacket *pkt = av_packet_alloc(), *keep = NULL;
    assert(pkt);
    unsigned long long count = 0;
    uint8_t first = 0;
    while ((ret = av_read_frame(ctx, pkt)) >= 0) {
        assert((unsigned)pkt->stream_index < ctx->nb_streams && pkt->buf && pkt->size >= 0);
        assert(pkt->buf->data == pkt->data && pkt->buf->size >= (size_t)pkt->size);
        for (int i = 0; i < AV_INPUT_BUFFER_PADDING_SIZE; ++i)
            assert(!pkt->data[pkt->size + i]);
        if (!keep && pkt->size) {
            keep = av_packet_clone(pkt);
            assert(keep && keep->data == pkt->data && av_buffer_get_ref_count(pkt->buf) == 2);
            first = pkt->data[0];
        }
        ++count;
        av_packet_unref(pkt);
        assert(!pkt->data && !pkt->buf && pkt->pts == AV_NOPTS_VALUE);
    }
    assert(ret == AVERROR_EOF && !pkt->data && !pkt->buf && count);
    av_packet_free(&pkt);
    avformat_close_input(&ctx);
    assert(!ctx && !pkt);
    /* 独立引用必须在原包和输入关闭后仍然有效。 */
    if (keep) {
        assert(keep->data[0] == first && av_buffer_get_ref_count(keep->buf) == 1);
        av_packet_free(&keep);
    }
    printf("packets=%llu\n", count);
    return 0;
}

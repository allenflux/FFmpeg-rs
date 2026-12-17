/* 同一个程序分别链接 9.1.git 基线和 Rust 库，验证 MP4 索引定位。 */
#include <assert.h>
#include <inttypes.h>
#include <stddef.h>
#include <stdio.h>
#include <libavformat/avformat.h>

_Static_assert(offsetof(AVFormatContext, seek_flags) == 484, "AVFormatContext.seek_flags");

static int64_t next_video(AVFormatContext *ctx, AVPacket *pkt, int video, int key)
{
    while (av_read_frame(ctx, pkt) == 0) {
        int found = pkt->stream_index == video;
        int64_t pts = pkt->pts;
        if (found && key)
            assert(pkt->flags & AV_PKT_FLAG_KEY);
        av_packet_unref(pkt);
        if (found)
            return pts;
    }
    return AV_NOPTS_VALUE;
}

int main(int argc, char **argv)
{
    if (argc != 2) {
        fprintf(stderr, "用法：%s 含至少两帧视频的.mp4\n", argv[0]);
        return 2;
    }
    AVFormatContext *ctx = NULL;
    AVPacket *pkt = av_packet_alloc();
    assert(pkt && avformat_open_input(&ctx, argv[1], NULL, NULL) == 0);
    assert(avformat_find_stream_info(ctx, NULL) >= 0);
    int v = av_find_best_stream(ctx, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    assert(v >= 0);
    int64_t first = next_video(ctx, pkt, v, 1);
    int64_t second = next_video(ctx, pkt, v, 0);
    assert(first != AV_NOPTS_VALUE && second > first);

    assert(av_seek_frame(ctx, v, first, AVSEEK_FLAG_BACKWARD) == 0);
    assert(next_video(ctx, pkt, v, 1) == first);
    /* 无效区间、流号和未支持的定位方式均不应改变读取位置。 */
    assert(avformat_seek_file(ctx, v, second, first, second, 0) == -1);
    assert(av_seek_frame(ctx, -2, first, 0) == AVERROR(EINVAL));
    assert(av_seek_frame(ctx, v, first, AVSEEK_FLAG_BYTE) == -1);
    assert(next_video(ctx, pkt, v, 0) == second);
    /* MOV 对 ANY 也使用 DTS 索引。B 帧可使落点的视频 PTS 与请求值不同。 */
    const AVIndexEntry *entry = avformat_index_get_entry(ctx->streams[v], 0);
    assert(entry);
    int64_t dts = second - (first - entry->timestamp);
    int index = av_index_search_timestamp(ctx->streams[v], dts, AVSEEK_FLAG_ANY);
    entry = avformat_index_get_entry(ctx->streams[v], index);
    assert(entry);
    int64_t expected = entry->timestamp;
    assert(avformat_seek_file(ctx, v, second, second, second, AVSEEK_FLAG_ANY) == 0);
    for (;;) {
        assert(av_read_frame(ctx, pkt) == 0);
        if (pkt->stream_index == v) break;
        av_packet_unref(pkt);
    }
    assert(pkt->dts == expected);
    printf("any pts=%" PRId64 " dts=%" PRId64 "\n", pkt->pts, pkt->dts);
    av_packet_unref(pkt);
    assert(av_seek_frame(ctx, v, first, 0) == 0);
    assert(next_video(ctx, pkt, v, 1) == first);
    int64_t us = av_rescale_q(first, ctx->streams[v]->time_base, AV_TIME_BASE_Q);
    assert(av_seek_frame(ctx, -1, us, AVSEEK_FLAG_BACKWARD) == 0);

    /* 定位后的多流输出按 DTS 交错，比较时须先统一两个流的时间基。 */
    int status, count = 0;
    int64_t last = AV_NOPTS_VALUE;
    AVRational old = {0, 1};
    while ((status = av_read_frame(ctx, pkt)) == 0) {
        AVRational tb = ctx->streams[pkt->stream_index]->time_base;
        assert(pkt->dts != AV_NOPTS_VALUE);
        if (last != AV_NOPTS_VALUE)
            assert((__int128)last * old.num * tb.den <= (__int128)pkt->dts * tb.num * old.den);
        last = pkt->dts;
        old = tb;
        ++count;
        av_packet_unref(pkt);
    }
    assert(status == AVERROR_EOF && count >= 2);
    assert(avformat_seek_file(ctx, v, first, first, first, 0) == 0);
    assert(next_video(ctx, pkt, v, 1) == first);
    printf("streams=%u first=%" PRId64 " second=%" PRId64 " packets=%d\n",
           ctx->nb_streams, first, second, count);
    av_packet_free(&pkt);
    avformat_close_input(&ctx);
    return 0;
}

/* 从不同时间基和方向定位同一个文件，逐次比较落点与后续的音视频交错顺序。 */
#include <assert.h>
#include <inttypes.h>
#include <stdio.h>
#include <libavformat/avformat.h>
#include <libavutil/intreadwrite.h>

static void check(AVFormatContext *in, int i, int64_t ts, int flags, int ranged)
{
    AVPacket *pkt = av_packet_alloc();
    assert(pkt);
    int ret = ranged ? avformat_seek_file(in, i, INT64_MIN, ts, ts, flags)
                     : av_seek_frame(in, i, ts, flags);
    printf("seek %d %d %" PRId64 " %d = %d\n", ranged, i, ts, flags, ret);
    for (int n = 0; ret == 0 && n < 6; n++) {
        ret = av_read_frame(in, pkt);
        if (ret == AVERROR_EOF) break;
        assert(ret == 0);
        printf("%d %" PRId64 " %" PRId64 " %" PRId64 " %d %d\n", pkt->stream_index,
               pkt->pts, pkt->dts, pkt->pos, pkt->flags, pkt->side_data_elems);
        size_t side_size = 0;
        const uint8_t *side = av_packet_get_side_data(pkt, AV_PKT_DATA_SKIP_SAMPLES, &side_size);
        if (side) {
            assert(side_size == 10);
            printf("trim %u %u\n", AV_RL32(side), AV_RL32(side + 4));
        }
        av_packet_unref(pkt);
    }
    av_packet_free(&pkt);
}

int main(int argc, char **argv)
{
    assert(argc == 2);
    AVFormatContext *in = NULL;
    assert(avformat_open_input(&in, argv[1], NULL, NULL) == 0);
    assert(avformat_find_stream_info(in, NULL) >= 0);
    int video = av_find_best_stream(in, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    int audio = av_find_best_stream(in, AVMEDIA_TYPE_AUDIO, -1, -1, NULL, 0);
    assert(video >= 0 && audio >= 0);
    for (int i = 0; i < 3; i++) {
        int stream = i == 0 ? video : i == 1 ? audio : -1;
        AVRational tb = stream == -1 ? AV_TIME_BASE_Q : in->streams[stream]->time_base;
        int64_t middle = av_rescale_q(in->duration / 2, AV_TIME_BASE_Q, tb);
        check(in, stream, 0, AVSEEK_FLAG_BACKWARD, 0);
        check(in, stream, middle, AVSEEK_FLAG_BACKWARD, 0);
        check(in, stream, middle, 0, 0);
        check(in, stream, middle, 0, 1);
        check(in, stream, middle, AVSEEK_FLAG_ANY, 0);
        check(in, stream, middle, AVSEEK_FLAG_PREROLL, 0);
        check(in, stream, middle, AVSEEK_FLAG_PREROLL | AVSEEK_FLAG_BACKWARD, 0);
        check(in, stream, middle, AVSEEK_FLAG_PREROLL | AVSEEK_FLAG_ANY, 0);
        check(in, stream, middle, AVSEEK_FLAG_PREROLL, 1);
        check(in, stream, 0, AVSEEK_FLAG_PREROLL, 1);
        in->seek_flags = AVSEEK_FLAG_PREROLL;
        check(in, stream, middle, 0, 1);
        in->seek_flags = 0;
    }
    avformat_close_input(&in);
    return 0;
}

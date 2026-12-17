/* 直接传递首尾裁剪标记。覆盖跨包跳过、丢弃整包、复位、手动裁剪以及非采样时间基。 */
#include <assert.h>
#include <inttypes.h>
#include <stdio.h>
#include <libavcodec/avcodec.h>
#include <libavutil/intreadwrite.h>

static void decode(AVCodecContext *c, int start, int skip, int discard, int dropped)
{
    AVPacket *pkt = av_packet_alloc();
    AVFrame *f = av_frame_alloc();
    assert(pkt && f && av_new_packet(pkt, 40) == 0);
    pkt->pts = start;
    pkt->dts = start - 1;
    pkt->duration = 20;
    if (dropped) pkt->flags |= AV_PKT_FLAG_DISCARD;
    for (int i = 0; i < 10; i++) {
        AV_WL16(pkt->data + 4*i, 100 + i);
        AV_WL16(pkt->data + 4*i + 2, 200 + i);
    }
    if (skip || discard) {
        uint8_t *p = av_packet_new_side_data(pkt, AV_PKT_DATA_SKIP_SAMPLES, 10);
        assert(p);
        AV_WL32(p, skip);
        AV_WL32(p + 4, discard);
        p[8] = 1;
        p[9] = 0;
    }
    assert(avcodec_send_packet(c, pkt) == 0);
    av_packet_free(&pkt);
    int ret = avcodec_receive_frame(c, f);
    printf("samples %d %d %d %d ", start, skip, discard, dropped);
    if (ret == 0) {
        const int16_t *pcm = (const int16_t *)f->data[0];
        assert(f->format == AV_SAMPLE_FMT_S16 && f->nb_samples > 0 && pcm);
        printf("%d %d %d %" PRId64 " %" PRId64 " %" PRId64 " %" PRId64 " %d/%d %d",
               f->nb_samples, pcm[0], pcm[2*f->nb_samples - 1], f->pts, f->pkt_dts,
               f->duration, f->best_effort_timestamp, f->time_base.num, f->time_base.den, f->flags);
        AVFrameSideData *side = av_frame_get_side_data(f, AV_FRAME_DATA_SKIP_SAMPLES);
        if (side) {
            assert(side->size == 10);
            printf(" side %u %u %u %u", AV_RL32(side->data), AV_RL32(side->data + 4),
                   side->data[8], side->data[9]);
        }
        ret = avcodec_receive_frame(c, f);
    } else {
        printf("skip");
    }
    putchar('\n');
    assert(ret == AVERROR(EAGAIN) && !f->data[0]);
    av_frame_free(&f);
}

int main(void)
{
    av_log_set_level(AV_LOG_ERROR);
    for (int mode = 0; mode < 3; mode++) {
        const AVCodec *codec = avcodec_find_decoder(AV_CODEC_ID_PCM_S16LE);
        AVCodecContext *c = avcodec_alloc_context3(codec);
        assert(codec && c);
        av_channel_layout_default(&c->ch_layout, 2);
        c->sample_rate = 48000;
        if (mode != 1) c->pkt_timebase = (AVRational){1, 96000};
        if (mode == 2) c->flags2 |= AV_CODEC_FLAG2_SKIP_MANUAL;
        assert(avcodec_open2(c, codec, NULL) == 0);
        printf("mode %d %d/%d\n", mode, c->time_base.num, c->time_base.den);
        decode(c, 0, 3, 2, 0);
        decode(c, 20, 14, 0, 0);
        decode(c, 40, 0, 0, 0);
        decode(c, 60, 0, 10, 0);
        decode(c, 80, 0, 12, 0);
        decode(c, 100, 0, 0, 1);
        decode(c, 120, 14, 0, 1);
        avcodec_flush_buffers(c);
        decode(c, 140, 0, 0, 0);
        assert(avcodec_send_packet(c, NULL) == 0);
        avcodec_free_context(&c);
    }
    return 0;
}

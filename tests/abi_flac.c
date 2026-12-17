/* 原版头文件驱动按帧 FLAC 编码与解码。验证音频有效值和时间戳，允许不同的无损压缩决策。 */
#include <assert.h>
#include <inttypes.h>
#include <stdio.h>
#include <string.h>
#include <libavcodec/avcodec.h>

static void check(int rate, int channels, FILE *stream) {
    const AVCodec *enc = avcodec_find_encoder(AV_CODEC_ID_FLAC);
    const AVCodec *dec = avcodec_find_decoder(AV_CODEC_ID_FLAC);
    assert(enc && dec);
    AVCodecContext *e = avcodec_alloc_context3(enc), *d = avcodec_alloc_context3(dec);
    assert(e && d);
    assert(e->bit_rate == 128000 && d->bit_rate == 128000);
    assert(e->gop_size == 0 && d->gop_size == 0);
    e->sample_rate = rate;
    e->sample_fmt = AV_SAMPLE_FMT_S16;
    e->time_base = (AVRational){1, rate};
    av_channel_layout_default(&e->ch_layout, channels);
    assert(!avcodec_open2(e, enc, NULL));
    assert(e->extradata_size == 34 && e->frame_size >= 16);
    if (stream) {
        const uint8_t head[] = {'f','L','a','C',0x80,0,0,34};
        assert(fwrite(head, 1, sizeof(head), stream) == sizeof(head));
        assert(fwrite(e->extradata, 1, 34, stream) == 34);
    }
    d->request_sample_fmt = AV_SAMPLE_FMT_S16;
    assert(!av_channel_layout_copy(&d->ch_layout, &e->ch_layout));
    assert(!avcodec_open2(d, dec, NULL));
    AVPacket *p = av_packet_alloc();
    AVFrame *f = av_frame_alloc(), *out = av_frame_alloc();
    assert(f && out && p);
    f->sample_rate = rate;
    f->format = AV_SAMPLE_FMT_S16;
    f->nb_samples = e->frame_size;
    assert(!av_channel_layout_copy(&f->ch_layout, &e->ch_layout));
    assert(!av_frame_get_buffer(f, 0));
    uint32_t hash = 2166136261U;
    int64_t pts = 0;
    for (int j=0; j<131; ++j) {
        assert(!av_frame_make_writable(f));
        if (j == 130) f->nb_samples = 11;
        f->pts = pts;
        int size = f->nb_samples * channels * 2;
        for (int i=0; i<size/2; ++i)
            ((int16_t *)f->data[0])[i] = j ? (int16_t)(i*997 + j*37) : 0;
        assert(!avcodec_send_frame(e, f));
        assert(!avcodec_receive_packet(e, p));
        assert(p->size > 0 && p->pts == pts && p->duration == f->nb_samples);
        if (stream) assert(fwrite(p->data, 1, p->size, stream) == (size_t)p->size);
        assert(!avcodec_send_packet(d, p));
        av_packet_unref(p);
        assert(avcodec_receive_packet(e, p) == AVERROR(EAGAIN));
        assert(!avcodec_receive_frame(d, out));
        assert(out->nb_samples == f->nb_samples && out->sample_rate == rate);
        assert(out->format == f->format && !av_channel_layout_compare(&f->ch_layout, &out->ch_layout));
        assert(!memcmp(out->data[0], f->data[0], size));
        for (int i=0; i<size; ++i) hash = (hash ^ out->data[0][i]) * 16777619U;
        av_frame_unref(out);
        pts += f->nb_samples;
    }
    printf("FLAC %d %d %d %" PRId64 " %08" PRIx32 "\n", rate, channels, e->frame_size, pts, hash);
    av_frame_free(&f);
    av_frame_free(&out);
    av_packet_free(&p);
    avcodec_free_context(&e);
    avcodec_free_context(&d);
}

int main(int argc, char **argv) {
    FILE *stream = NULL;
    if (argc == 3 && !strcmp(argv[1], "--write-flac")) {
        stream = fopen(argv[2], "wb");
        assert(stream);
    }
    check(44100, 2, stream);
    if (stream) assert(!fclose(stream));
    check(11025, 1, NULL);
    check(48000, 6, NULL);
    return 0;
}

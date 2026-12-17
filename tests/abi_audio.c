/* 使用原头文件调本项目 Rust 库。无参数时验证 AAC、PCM 编解码，可额外传媒体文件验证读取。 */
#include <assert.h>
#include <inttypes.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <libavformat/avformat.h>
#include <libavcodec/avcodec.h>
#include <libavutil/intreadwrite.h>

_Static_assert(offsetof(AVCodecContext, sample_fmt) == 348 &&
               offsetof(AVCodecContext, ch_layout) == 352 &&
               offsetof(AVCodecContext, frame_size) == 376, "AVCodecContext");
_Static_assert(offsetof(AVFrame, ch_layout) == 384, "AVFrame");

static void roundtrip(enum AVCodecID id, enum AVSampleFormat format)
{
    const AVCodec *encoder = avcodec_find_encoder(id);
    const AVCodec *decoder = avcodec_find_decoder(id);
    assert(encoder && decoder && encoder->type == AVMEDIA_TYPE_AUDIO);
    assert(av_codec_is_encoder(encoder) && av_codec_is_decoder(decoder));
    AVCodecContext *out = avcodec_alloc_context3(encoder);
    AVCodecContext *in = avcodec_alloc_context3(decoder);
    AVCodecParameters *par = avcodec_parameters_alloc();
    AVPacket *pkt = av_packet_alloc();
    AVFrame *src = av_frame_alloc(), *dst = av_frame_alloc();
    assert(out && in && src && dst && par && pkt);
    out->sample_rate = 48000;
    out->sample_fmt = format;
    out->time_base = (AVRational){1, 48000};
    av_channel_layout_default(&out->ch_layout, 2);
    out->bit_rate = 128000;
    assert(avcodec_open2(out, encoder, NULL) == 0);
    const enum AVSampleFormat *formats = NULL;
    int n = 0;
    assert(avcodec_get_supported_config(out, NULL, AV_CODEC_CONFIG_SAMPLE_FORMAT,
                                         0, (const void **)&formats, &n) == 0);
    assert(formats && n > 0 && formats[0] == format && formats[n] == AV_SAMPLE_FMT_NONE);
    assert(avcodec_parameters_from_context(par, out) == 0);
    if (id == AV_CODEC_ID_AAC)
        assert(par->extradata_size >= 2 && par->frame_size == 1024 && par->initial_padding == 1024);
    assert(avcodec_parameters_to_context(in, par) == 0);
    avcodec_parameters_free(&par);
    in->pkt_timebase = out->time_base;
    assert(avcodec_open2(in, decoder, NULL) == 0);
    src->format = format;
    src->sample_rate = 48000;
    src->nb_samples = 1024;
    assert(av_channel_layout_copy(&src->ch_layout, &out->ch_layout) == 0);
    assert(av_frame_get_buffer(src, 0) == 0);
    int frames = 0, samples = 0;
    double energy = 0;
    int64_t end = -out->initial_padding;
    for (int i = 0; i <= 4; ++i) {
        if (i == 4) {
            assert(avcodec_send_frame(out, NULL) == 0);
        } else {
            src->pts = i * 1024;
            src->nb_samples = i == 3 ? 127 : 1024;
            assert(av_frame_make_writable(src) == 0);
            for (int j = 0; j < src->nb_samples; ++j) {
                int v = (j % 64) - 32;
                if (format == AV_SAMPLE_FMT_FLTP) {
                    ((float *)src->data[0])[j] = v / 64.f;
                    ((float *)src->data[1])[j] = -v / 64.f;
                } else {
                    ((int16_t *)src->data[0])[2*j] = 500 * v;
                    ((int16_t *)src->data[0])[2*j+1] = -500 * v;
                }
            }
            assert(avcodec_send_frame(out, src) == 0);
        }
        int status;
        while ((status = avcodec_receive_packet(out, pkt)) == 0) {
            assert(pkt->size > 0 && pkt->pts == end && pkt->duration > 0);
            end = pkt->pts + pkt->duration;
            size_t size = 0;
            const uint8_t *side = av_packet_get_side_data(pkt, AV_PKT_DATA_SKIP_SAMPLES, &size);
            int priming = id == AV_CODEC_ID_AAC && pkt->pts < 0;
            int trailing = id == AV_CODEC_ID_AAC && pkt->duration < 1024;
            if (priming || trailing) {
                assert(side && size == 10);
                assert(AV_RL32(side) == (priming ? 1024u : 0u));
                assert(AV_RL32(side + 4) == (trailing ? 897u : 0u));
            } else {
                assert(!side);
            }
            assert(pkt->time_base.num == 0 && pkt->time_base.den == 1);
            assert(avcodec_send_packet(in, pkt) == 0);
            int64_t pts = pkt->pts;
            av_packet_unref(pkt);
            /* AAC 预卷包只建立重叠窗口。末包按编码器的附加数据裁去补零样本。 */
            if (priming) {
                assert(avcodec_receive_frame(in, dst) == AVERROR(EAGAIN));
                continue;
            }
            assert(avcodec_receive_frame(in, dst) == 0);
            assert(dst->sample_rate == 48000 && dst->nb_samples > 0 && dst->pts == pts);
            assert(dst->ch_layout.nb_channels == 2 && dst->format == format);
            assert(dst->nb_samples == (frames == 3 ? 127 : 1024));
            samples += dst->nb_samples;
            if (format == AV_SAMPLE_FMT_FLTP) {
                assert(dst->data[0] && dst->data[1]);
                for (int j = 0; j < dst->nb_samples; ++j) {
                    float x = ((float *)dst->data[0])[j];
                    energy += x * x;
                }
            } else {
                assert(((int16_t *)dst->data[0])[0] == -16000);
                assert(((int16_t *)dst->data[0])[1] == 16000);
            }
            ++frames;
            av_frame_unref(dst);
        }
        assert(status == (i == 4 ? AVERROR_EOF : AVERROR(EAGAIN)));
    }
    assert(end == 3199);
    assert(frames == 4 && samples == 3199);
    if (id == AV_CODEC_ID_AAC) assert(energy > 5.0);
    assert(avcodec_send_packet(in, NULL) == 0);
    assert(avcodec_receive_frame(in, dst) == AVERROR_EOF);
    avcodec_flush_buffers(in);
    assert(avcodec_receive_frame(in, dst) == AVERROR(EAGAIN));
    printf("%s frames=%d end=%" PRId64 "\n", encoder->name, frames, end);
    av_frame_free(&src);
    av_frame_free(&dst);
    avcodec_free_context(&out);
    avcodec_free_context(&in);
    av_packet_free(&pkt);
}

static void decode_file(const char *file)
{
    AVFormatContext *ctx = NULL;
    const AVCodec *decoder = NULL;
    assert(avformat_open_input(&ctx, file, NULL, NULL) == 0);
    assert(avformat_find_stream_info(ctx, NULL) >= 0);
    int stream = av_find_best_stream(ctx, AVMEDIA_TYPE_AUDIO, -1, -1, &decoder, 0);
    assert(stream >= 0 && decoder);
    AVCodecContext *in = avcodec_alloc_context3(decoder);
    AVPacket *pkt = av_packet_alloc();
    AVFrame *frame = av_frame_alloc();
    assert(in && frame && pkt);
    assert(avcodec_parameters_to_context(in, ctx->streams[stream]->codecpar) == 0);
    in->pkt_timebase = ctx->streams[stream]->time_base;
    assert(avcodec_open2(in, decoder, NULL) == 0);
    int64_t samples = 0;
    for (;;) {
        int status = av_read_frame(ctx, pkt);
        assert(status == 0 || status == AVERROR_EOF);
        if (status == AVERROR_EOF || pkt->stream_index == stream) {
            assert(avcodec_send_packet(in, status == AVERROR_EOF ? NULL : pkt) == 0);
            int received;
            while ((received = avcodec_receive_frame(in, frame)) == 0) {
                assert(frame->data[0] && frame->sample_rate > 0 && frame->nb_samples > 0);
                samples += frame->nb_samples;
                av_frame_unref(frame);
            }
            assert(received == (status == AVERROR_EOF ? AVERROR_EOF : AVERROR(EAGAIN)));
        }
        av_packet_unref(pkt);
        if (status == AVERROR_EOF) break;
    }
    assert(samples > 0);
    printf("%s %d Hz channels=%d samples=%" PRId64 "\n",
           decoder->name, in->sample_rate, in->ch_layout.nb_channels, samples);
    av_frame_free(&frame);
    av_packet_free(&pkt);
    avcodec_free_context(&in);
    avformat_close_input(&ctx);
}

int main(int argc, char **argv)
{
    av_log_set_level(AV_LOG_ERROR);
    roundtrip(AV_CODEC_ID_PCM_S16LE, AV_SAMPLE_FMT_S16);
    roundtrip(AV_CODEC_ID_AAC, AV_SAMPLE_FMT_FLTP);
    for (int i = 1; i < argc; ++i)
        decode_file(argv[i]);
    return 0;
}

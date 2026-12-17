/* 使用原 9.1.git 头文件验证 Rust 解码路径。只链接本项目的库。 */
#include <assert.h>
#include <inttypes.h>
#include <stddef.h>
#include <stdio.h>
#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>

_Static_assert(sizeof(AVCodec) == 56 && sizeof(AVCodecContext) == 872, "AVCodec");
_Static_assert(offsetof(AVCodecContext, width) == 112 &&
               offsetof(AVCodecContext, thread_count) == 656, "AVCodecContext");
_Static_assert(sizeof(AVFrame) == 424 && offsetof(AVFrame, buf) == 184 &&
               offsetof(AVFrame, duration) == 408, "AVFrame");

static unsigned frames;
static uint32_t hash = 2166136261U;

static int drain(AVCodecContext *decoder, AVFrame *frame)
{
    int status;
    while ((status = avcodec_receive_frame(decoder, frame)) == 0) {
        assert(frame->format == AV_PIX_FMT_YUV420P && frame->buf[0]);
        assert(frame->width > 0 && frame->height > 0);
        assert(frame->extended_data == frame->data);
        for (int i = 0; i < 3; ++i) {
            int width = i ? (frame->width + 1) / 2 : frame->width;
            int height = i ? (frame->height + 1) / 2 : frame->height;
            assert(frame->data[i] && frame->linesize[i] >= width);
            for (int y = 0; y < height; ++y)
                for (int x = 0; x < width; ++x)
                    hash = (hash ^ frame->data[i][y * frame->linesize[i] + x]) * 16777619U;
        }
        ++frames;
        av_frame_unref(frame);
        assert(!frame->buf[0] && !frame->data[0] && frame->pts == AV_NOPTS_VALUE);
    }
    return status;
}

int main(int argc, char **argv)
{
    if (argc != 2) {
        fprintf(stderr, "用法：%s H.264视频.mp4\n", argv[0]);
        return 2;
    }
    AVFormatContext *in = NULL;
    AVCodecContext *ctx = NULL;
    const AVCodec *codec = NULL;
    AVPacket *pkt = av_packet_alloc();
    AVFrame *frame = av_frame_alloc();
    int result = 1;
    if (!pkt || !frame || avformat_open_input(&in, argv[1], NULL, NULL) < 0 ||
        avformat_find_stream_info(in, NULL) < 0)
        goto done;
    int stream = av_find_best_stream(in, AVMEDIA_TYPE_VIDEO, -1, -1, &codec, 0);
    if (stream < 0 || !codec)
        goto done;
    assert(codec == avcodec_find_decoder(AV_CODEC_ID_H264) && codec->id == AV_CODEC_ID_H264);
    ctx = avcodec_alloc_context3(codec);
    if (!ctx || avcodec_parameters_to_context(ctx, in->streams[stream]->codecpar) < 0)
        goto done;
    ctx->pkt_timebase = in->streams[stream]->time_base;
    if (avcodec_open2(ctx, codec, NULL) < 0)
        goto done;
    assert(avcodec_is_open(ctx));
    int status;
    while ((status = av_read_frame(in, pkt)) == 0) {
        if (pkt->stream_index == stream) {
            status = avcodec_send_packet(ctx, pkt);
            av_packet_unref(pkt);
            if (status < 0 || drain(ctx, frame) != AVERROR(EAGAIN))
                goto done;
        } else {
            av_packet_unref(pkt);
        }
    }
    avformat_close_input(&in);
    if (status != AVERROR_EOF || avcodec_send_packet(ctx, NULL) < 0 ||
        drain(ctx, frame) != AVERROR_EOF || !frames)
        goto done;
    assert(ctx->frame_num == frames);
    assert(avcodec_send_packet(ctx, NULL) == AVERROR_EOF);
    printf("frames=%u size=%dx%d fnv1a=%08" PRIx32 "\n", frames, ctx->width, ctx->height, hash);
    result = 0;
done:
    avcodec_free_context(&ctx);
    av_packet_free(&pkt);
    av_frame_free(&frame);
    avformat_close_input(&in);
    assert(!ctx && !pkt && !frame && !in);
    return result;
}

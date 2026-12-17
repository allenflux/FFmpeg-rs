/* 仅在对照测试中使用原版头文件。两种库单独链接，比较帧内容与元数据。 */
#include <assert.h>
#include <inttypes.h>
#include <stdio.h>
#include <libavformat/avformat.h>
#include <libavcodec/avcodec.h>

static void receive(AVCodecContext *c, AVFrame *frame, int packet)
{
    int err;
    while ((err = avcodec_receive_frame(c, frame)) == 0) {
        assert(frame->format == AV_PIX_FMT_YUV420P10LE && frame->width > 0 && frame->height > 0);
        assert(frame->extended_data == frame->data && frame->buf[0]);
        printf("%d %d %d %d %"PRId64" %"PRId64" %"PRId64" %"PRId64" %d %d %d",
               packet, frame->format, frame->width, frame->height, frame->pts, frame->pkt_dts,
               frame->best_effort_timestamp, frame->duration, frame->pict_type, frame->flags, frame->nb_side_data);
        for (int i = 0; i < 3; i++) {
            uint32_t hash = 2166136261U;
            int bytes = 2 * (i ? (frame->width + 1) / 2 : frame->width);
            int rows = i ? (frame->height + 1) / 2 : frame->height;
            assert(frame->data[i] && frame->linesize[i] >= bytes);
            for (int y = 0; y < rows; y++)
                for (int x = 0; x < bytes; x++)
                    hash = (hash ^ frame->data[i][y * frame->linesize[i] + x]) * 16777619U;
            printf(" %08" PRIx32, hash);
        }
        puts("");
        av_frame_unref(frame);
    }
    assert(err == (packet < 0 ? AVERROR_EOF : AVERROR(EAGAIN)));
}

int main(int argc, char **argv)
{
    assert(argc == 2);
    AVFormatContext *input = NULL;
    const AVCodec *codec = NULL;
    AVPacket *pkt = av_packet_alloc();
    AVFrame *frame = av_frame_alloc();
    assert(pkt && frame);
    assert(avformat_open_input(&input, argv[1], NULL, NULL) == 0);
    assert(avformat_find_stream_info(input, NULL) >= 0);
    int index = av_find_best_stream(input, AVMEDIA_TYPE_VIDEO, -1, -1, &codec, 0);
    assert(index >= 0 && codec && codec->id == AV_CODEC_ID_H264);
    AVCodecContext *c = avcodec_alloc_context3(codec);
    AVStream *stream = input->streams[index];
    assert(c && avcodec_parameters_to_context(c, stream->codecpar) == 0);
    c->thread_count = 1;
    c->pkt_timebase = stream->time_base;
    assert(avcodec_open2(c, codec, NULL) == 0);
    int packet = 0, err;
    while ((err = av_read_frame(input, pkt)) >= 0) {
        if (pkt->stream_index == index) {
            assert(avcodec_send_packet(c, pkt) == 0);
            receive(c, frame, ++packet);
        }
        av_packet_unref(pkt);
    }
    assert(err == AVERROR_EOF && packet > 0);
    assert(avcodec_send_packet(c, NULL) == 0);
    receive(c, frame, -1);
    assert(c->frame_num == packet && avcodec_send_packet(c, NULL) == AVERROR_EOF);
    avcodec_flush_buffers(c);
    assert(avcodec_receive_frame(c, frame) == AVERROR(EAGAIN));
    avcodec_free_context(&c);
    av_packet_free(&pkt);
    av_frame_free(&frame);
    avformat_close_input(&input);
}

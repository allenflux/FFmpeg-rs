/* 原 9.1.git 头文件的离线 ABI 验证，编解码和内存管理仅链接本项目的 Rust 库。 */
#include <assert.h>
#include <inttypes.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <libavcodec/avcodec.h>
#include <libavutil/dict.h>
#include <libavutil/mem.h>

_Static_assert(offsetof(AVCodecContext, gop_size) == 332 &&
               offsetof(AVCodecContext, profile) == 688, "AVCodecContext");

static int released;
static void release(void *opaque, uint8_t *data)
{
    assert(opaque == &released && data[0] == 99);
    ++released;
    av_free(data);
}

static void check_buffers(void)
{
    uint8_t *data = av_mallocz(16);
    assert(data);
    data[0] = 99;
    AVBufferRef *buf = av_buffer_create(data, 16, release, &released, AV_BUFFER_FLAG_READONLY);
    assert(buf && !av_buffer_is_writable(buf));
    assert(av_buffer_get_opaque(buf) == &released);
    AVBufferRef *keep = av_buffer_ref(buf);
    assert(keep && av_buffer_make_writable(&buf) == 0 && buf->data != keep->data);
    buf->data[0] = 0;
    av_buffer_unref(&buf);
    assert(!released && keep->data[0] == 99);
    av_buffer_unref(&keep);
    assert(released == 1);

    AVPacket *pkt = av_packet_alloc();
    assert(pkt && av_new_packet(pkt, 8) == 0);
    pkt->data[0] = 51;
    AVPacket *other = av_packet_clone(pkt);
    assert(other && other->data == pkt->data);
    assert(av_packet_make_writable(pkt) == 0);
    pkt->data[0] = 75;
    assert(other->data[0] == 51 && av_grow_packet(pkt, 16) == 0 && pkt->size == 24);
    av_shrink_packet(pkt, 3);
    assert(pkt->size == 3 && pkt->data[0] == 75 && !pkt->data[3]);
    av_packet_free(&pkt);
    av_packet_free(&other);

    AVFrame *base = av_frame_alloc(), *copy = av_frame_alloc();
    assert(base && copy);
    AVFrameSideData *sd = av_frame_new_side_data(base, AV_FRAME_DATA_SEI_UNREGISTERED, 16);
    assert(sd && sd->buf);
    sd->data[0] = 73;
    assert(!av_dict_set(&sd->metadata, "test", "frame", 0));
    assert(!av_frame_copy_props(copy, base));
    AVFrameSideData *dup = av_frame_get_side_data(copy, AV_FRAME_DATA_SEI_UNREGISTERED);
    assert(dup && dup->data != sd->data && dup->size == 16);
    av_frame_remove_side_data(base, AV_FRAME_DATA_SEI_UNREGISTERED);
    assert(!base->nb_side_data && dup->data[0] == 73 && av_dict_count(dup->metadata) == 1);
    av_frame_free(&copy);
    av_frame_free(&base);
}

static int drain(AVCodecContext *dec, AVFrame *frame, int *count)
{
    int status;
    while ((status = avcodec_receive_frame(dec, frame)) == 0) {
        assert(frame->width == 32 && frame->height == 18 && frame->format == AV_PIX_FMT_YUV420P);
        assert(frame->pts == *count && frame->data[0] && frame->data[1]);
        int expected = 64 + *count * 16;
        assert(frame->data[0][0] >= expected - 8 && frame->data[0][0] <= expected + 8);
        ++*count;
        av_frame_unref(frame);
    }
    return status;
}

int main(void)
{
    check_buffers();
    const AVCodec *codec = avcodec_find_encoder(AV_CODEC_ID_H264);
    assert(codec && codec->id == AV_CODEC_ID_H264 && av_codec_is_encoder(codec));
    assert(avcodec_find_encoder_by_name("h264") == codec && !av_codec_is_decoder(codec));
    AVCodecContext *enc = avcodec_alloc_context3(codec);
    assert(enc);
    enc->width = 32;
    enc->height = 18;
    enc->time_base = (AVRational){1,25};
    enc->framerate = (AVRational){25,1};
    enc->pix_fmt = AV_PIX_FMT_YUV420P;
    enc->gop_size = 2;
    enc->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;
    AVDictionary *opts = NULL;
    av_dict_set(&opts, "preset", "fast", 0);
    av_dict_set(&opts, "profile", "baseline", 0);
    assert(avcodec_open2(enc, codec, &opts) == 0 && av_dict_count(opts) == 0);
    assert(avcodec_is_open(enc) && enc->extradata_size > 0);
    AVCodecParameters *par = avcodec_parameters_alloc(), *copy = avcodec_parameters_alloc();
    assert(par && copy && avcodec_parameters_from_context(par, enc) == 0);
    assert(par->width == 32 && par->height == 18 && par->extradata != enc->extradata);
    AVPacketSideData *sd = av_packet_side_data_new(&par->coded_side_data, &par->nb_coded_side_data,
                                                    AV_PKT_DATA_DISPLAYMATRIX, 9 * sizeof(int32_t), 0);
    assert(sd && sd->data && sd->size == 9 * sizeof(int32_t));
    sd->data[0] = 34;
    assert(avcodec_parameters_copy(copy, par) == 0 && copy->extradata != par->extradata);
    assert(copy->nb_coded_side_data == 1 && copy->coded_side_data[0].data != sd->data);
    assert(!memcmp(copy->extradata, par->extradata, par->extradata_size));
    avcodec_parameters_free(&par);
    const AVCodec *decoder = avcodec_find_decoder(copy->codec_id);
    AVCodecContext *dec = avcodec_alloc_context3(decoder);
    assert(dec && avcodec_parameters_to_context(dec, copy) == 0);
    assert(dec->nb_coded_side_data == 1 &&
           dec->coded_side_data[0].data != copy->coded_side_data[0].data);
    avcodec_parameters_free(&copy);
    assert(dec->coded_side_data[0].data[0] == 34);
    assert(avcodec_open2(dec, decoder, NULL) == 0);

    AVFrame *src = av_frame_alloc(), *dst = av_frame_alloc();
    AVPacket *packet = av_packet_alloc();
    assert(src && dst && packet);
    src->format = enc->pix_fmt;
    src->width = enc->width;
    src->height = enc->height;
    assert(av_frame_get_buffer(src, 32) == 0);
    assert(av_frame_get_plane_buffer(src, 2) && av_frame_is_writable(src));
    assert(avcodec_receive_packet(enc, packet) == AVERROR(EAGAIN));
    int decoded = 0;
    for (int i = 0; i < 4; ++i) {
        assert(av_frame_make_writable(src) == 0);
        src->pts = i;
        src->duration = 1;
        for (int j = 0; j < 3; ++j)
            for (int y = 0; y < (j ? 9 : 18); ++y)
                memset(src->data[j] + y * src->linesize[j], j ? 128 : 64 + i * 16, j ? 16 : 32);
        AVFrame *clone = av_frame_clone(src);
        assert(clone && !av_frame_is_writable(src) && clone->data[0] == src->data[0]);
        assert(av_frame_make_writable(clone) == 0 && clone->data[0] != src->data[0]);
        clone->data[0][0] = 0;
        assert(src->data[0][0] == 64 + i * 16);
        av_frame_free(&clone);
        assert(avcodec_send_frame(enc, src) == 0);
        assert(avcodec_send_frame(enc, src) == AVERROR(EAGAIN));
        assert(avcodec_receive_packet(enc, packet) == 0);
        assert(packet->pts == i && packet->dts == i && packet->duration == 1 && packet->size > 0);
        assert(!!(packet->flags & AV_PKT_FLAG_KEY) == !(i % 2));
        assert(avcodec_send_packet(dec, packet) == 0);
        av_packet_rescale_ts(packet, enc->time_base, (AVRational){1,1000});
        assert(packet->pts == i * 40 && packet->duration == 40);
        av_packet_unref(packet);
        assert(drain(dec, dst, &decoded) == AVERROR(EAGAIN));
    }
    assert(avcodec_send_frame(enc, NULL) == 0);
    assert(avcodec_receive_packet(enc, packet) == AVERROR_EOF);
    assert(avcodec_send_packet(dec, NULL) == 0);
    assert(drain(dec, dst, &decoded) == AVERROR_EOF && decoded == 4);
    printf("H264 encoded=%" PRId64 " decoded=%d global_header=%d\n", enc->frame_num, decoded, enc->extradata_size);
    av_dict_free(&opts);
    av_frame_free(&src);
    av_frame_free(&dst);
    av_packet_free(&packet);
    avcodec_free_context(&enc);
    avcodec_free_context(&dec);
    return 0;
}

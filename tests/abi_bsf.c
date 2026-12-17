// SPDX-License-Identifier: LGPL-2.1-or-later
// 仅离线对照。用同一组 9.1.git 头文件分别链接原动态库和 Rust 动态库。
// 无参数检查空过滤器、过滤器链、错误及 AAC。可附加 H.264 / HEVC 的 MP4 样片。
#include <assert.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <libavcodec/bsf.h>
#include <libavformat/avformat.h>
#include <libavutil/mem.h>

static void test_null(void) {
    AVBSFContext *b = NULL;
    AVPacket *in = av_packet_alloc(), *out = av_packet_alloc();
    void *iter = NULL;
    int found = 0;
    const AVBitStreamFilter *filter;
    while ((filter = av_bsf_iterate(&iter))) {
        if (filter == av_bsf_get_by_name("h264_mp4toannexb")) found++;
    }
    assert(in && out && found == 1);
    assert(!av_bsf_get_by_name("not_registered"));
    assert(av_bsf_get_null_filter(&b) == 0);
    assert(b->av_class == av_bsf_get_class());
    b->par_in->codec_id = AV_CODEC_ID_H264;
    b->time_base_in = (AVRational){1, 90000};
    assert(!av_bsf_init(b));
    assert(b->time_base_out.den == 90000 && b->par_out->codec_id == AV_CODEC_ID_H264);
    assert(av_bsf_receive_packet(b, out) == AVERROR(EAGAIN));
    assert(!av_new_packet(in, 1));
    in->data[0] = 91;
    in->pts = 210;
    assert(!av_bsf_send_packet(b, in));
    assert(!in->data && !in->size);
    assert(!av_new_packet(in, 3));
    assert(av_bsf_send_packet(b, in) == AVERROR(EAGAIN));
    assert(in->size == 3 && in->data);
    av_packet_unref(in);
    assert(!av_bsf_receive_packet(b, out));
    assert(out->size == 1 && out->data[0] == 91 && out->pts == 210);
    av_packet_unref(out);
    assert(!av_bsf_send_packet(b, NULL));
    assert(av_bsf_receive_packet(b, out) == AVERROR_EOF);
    av_bsf_flush(b);
    assert(av_bsf_receive_packet(b, out) == AVERROR(EAGAIN));
    av_bsf_free(&b);
    assert(!b);
    av_packet_free(&in);
    av_packet_free(&out);
}

static void test_aac(void) {
    // AAC-LC，44.1 kHz 双声道。最后一字节是本测试的包体。
    const uint8_t input[] = {255, 241, 80, 128, 1, 31, 252, 42};
    AVBSFContext *b = NULL;
    AVPacket *pkt = av_packet_alloc();
    assert(pkt && !av_bsf_list_parse_str("null,aac_adtstoasc", &b));
    b->par_in->codec_id = AV_CODEC_ID_AAC;
    b->par_in->codec_type = AVMEDIA_TYPE_AUDIO;
    b->time_base_in = (AVRational){1, 44100};
    assert(!av_bsf_init(b));
    assert(!av_new_packet(pkt, sizeof(input)));
    memcpy(pkt->data, input, sizeof(input));
    assert(!av_bsf_send_packet(b, pkt));
    assert(!av_bsf_receive_packet(b, pkt));
    assert(pkt->size == 1 && pkt->data[0] == 42);
    size_t size = 0;
    uint8_t *side = av_packet_get_side_data(pkt, AV_PKT_DATA_NEW_EXTRADATA, &size);
    assert(side && size == 2 && side[0] == 0x12 && side[1] == 0x10);
    av_packet_free(&pkt);
    av_bsf_free(&b);
}

static void test_video(const char *path) {
    AVFormatContext *fmt = NULL;
    AVBSFContext *b = NULL;
    AVPacket *p = av_packet_alloc();
    assert(p && !avformat_open_input(&fmt, path, NULL, NULL));
    assert(avformat_find_stream_info(fmt, NULL) >= 0);
    int index = av_find_best_stream(fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    assert(index >= 0);
    const AVStream *st = fmt->streams[index];
    const char *name = st->codecpar->codec_id == AV_CODEC_ID_HEVC ?
        "hevc_mp4toannexb" : "h264_mp4toannexb";
    assert(!av_bsf_alloc(av_bsf_get_by_name(name), &b));
    assert(!avcodec_parameters_copy(b->par_in, st->codecpar));
    b->time_base_in = st->time_base;
    assert(!av_bsf_init(b));
    assert(b->par_out->extradata_size >= 4 && !memcmp(b->par_out->extradata, "\0\0\0\1", 4));
    unsigned count = 0;
    uint32_t hash = 2166136261U;
    while (av_read_frame(fmt, p) == 0) {
        if (p->stream_index == index) {
            int64_t pts = p->pts, dts = p->dts;
            assert(!av_bsf_send_packet(b, p) && !p->data);
            assert(!av_bsf_receive_packet(b, p));
            assert(p->pts == pts && p->dts == dts);
            assert(p->size > 4 && !memcmp(p->data, "\0\0\0\1", 4));
            for (int j = 0; j < p->size; j++) hash = (hash ^ p->data[j]) * 16777619U;
            count++;
        }
        av_packet_unref(p);
    }
    assert(count);
    printf("%s packets=%u fnv=%08x\n", name, count, hash);
    av_packet_free(&p);
    av_bsf_free(&b);
    avformat_close_input(&fmt);
}

int main(int argc, char **argv) {
    test_null();
    test_aac();
    for (int i = 1; i < argc; ++i) test_video(argv[i]);
    puts("bsf ok");
    return 0;
}

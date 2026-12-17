// 同一进程内由多个线程各自创建、排空并销毁解码上下文。
// 样片固定，逐次核对原版的帧数、YUV 校验和和实际音频采样数。
#include <assert.h>
#include <inttypes.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <libavformat/avformat.h>
#include <libavcodec/avcodec.h>

typedef struct {
    const char *path;
    unsigned rounds;
} Job;
typedef struct {
    uint32_t hash;
    unsigned video, audio, samples;
} Counts;

static void pump(AVCodecContext *c, AVFrame *f, AVPacket *p, Counts *out) {
    assert(avcodec_send_packet(c, p) == 0);
    int r;
    while ((r = avcodec_receive_frame(c, f)) == 0) {
        if (c->codec_type == AVMEDIA_TYPE_VIDEO) {
            assert(f->format == AV_PIX_FMT_YUV420P && f->width == 160 && f->height == 96);
            for (int i = 0; i < 3; ++i) {
                int w = i ? 80 : 160, h = i ? 48 : 96;
                assert(f->data[i] && f->linesize[i] >= w);
                for (int y = 0; y < h; ++y)
                    for (int x = 0; x < w; ++x)
                        out->hash = (out->hash ^ f->data[i][y*f->linesize[i] + x]) * 16777619U;
            }
            ++out->video;
        } else {
            assert(f->nb_samples > 0 && f->sample_rate == 48000 && f->extended_data[0]);
            out->samples += f->nb_samples;
            ++out->audio;
        }
        av_frame_unref(f);
    }
    assert(r == (p ? AVERROR(EAGAIN) : AVERROR_EOF));
}

static void *worker(void *opaque) {
    const Job *job = opaque;
    for (unsigned j = 0; j < job->rounds; ++j) {
        Counts out = { .hash = 2166136261U };
        AVFormatContext *in = NULL;
        AVCodecContext *dec[2];
        AVFrame *frame = av_frame_alloc();
        AVPacket *pkt = av_packet_alloc();
        assert(pkt && frame && avformat_open_input(&in, job->path, NULL, NULL) == 0);
        assert(avformat_find_stream_info(in, NULL) >= 0 && in->nb_streams == 2);
        for (int i = 0; i < 2; ++i) {
            AVStream *st = in->streams[i];
            const AVCodec *codec = avcodec_find_decoder(st->codecpar->codec_id);
            assert(codec);
            dec[i] = avcodec_alloc_context3(codec);
            assert(dec[i] && !avcodec_parameters_to_context(dec[i], st->codecpar));
            dec[i]->thread_count = 1;
            dec[i]->pkt_timebase = st->time_base;
            assert(!avcodec_open2(dec[i], codec, NULL));
        }
        int n = 0, rc;
        while ((rc = av_read_frame(in, pkt)) == 0) {
            assert((unsigned)pkt->stream_index < 2);
            pump(dec[pkt->stream_index], frame, pkt, &out);
            av_packet_unref(pkt);
            ++n;
        }
        assert(rc == AVERROR_EOF && n == 178);
        avformat_close_input(&in);
        for (int i = 0; i < 2; ++i) {
            pump(dec[i], frame, NULL, &out);
            avcodec_free_context(&dec[i]);
            assert(!dec[i]);
        }
        av_packet_free(&pkt);
        av_frame_free(&frame);
        assert(!in && !pkt && !frame);
        assert(out.video == 36 && out.audio == 141 && out.samples == 144000);
        assert(out.hash == 0xc18609af);
    }
    return NULL;
}

int main(int argc, char **argv) {
    assert(argc == 2 || argc == 4);
    unsigned workers = argc == 4 ? strtoul(argv[2], NULL, 10) : 4;
    Job job = { argv[1], argc == 4 ? strtoul(argv[3], NULL, 10) : 3 };
    assert(workers > 0 && workers <= 64 && job.rounds > 0 && job.rounds <= 100000);
    pthread_t threads[64];
    for (unsigned i = 0; i < workers; ++i)
        assert(!pthread_create(&threads[i], NULL, worker, &job));
    for (unsigned i = 0; i < workers; ++i)
        assert(!pthread_join(threads[i], NULL));
    printf("workers=%u loops=%u packets=%" PRIu64 " frames=%" PRIu64 " samples=%" PRIu64 "\n",
           workers, job.rounds, (uint64_t)workers*job.rounds*178,
           (uint64_t)workers*job.rounds*36, (uint64_t)workers*job.rounds*144000);
    return 0;
}

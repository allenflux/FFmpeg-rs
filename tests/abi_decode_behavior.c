/* 使用同一客户端交错读取音视频并逐包解码。只输出可跨进程比较的字段。 */
#include <assert.h>
#include <inttypes.h>
#include <stdio.h>
#include <math.h>
#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>

#define I "%" PRId64
#define Q "%d/%d"
#define R(q) (q).num, (q).den

static uint32_t hash(const uint8_t *p, size_t n)
{
    uint32_t h = 2166136261u;
    while (n--) h = (h ^ *p++) * 16777619u;
    return h;
}

static void stream(const AVStream *s)
{
    const AVCodecParameters *p = s->codecpar;
    printf("stream %d %d " Q " " I " " I " " I " %d " Q " " Q " " Q " %d\n",
           s->index, s->id, R(s->time_base), s->start_time, s->duration, s->nb_frames,
           s->disposition, R(s->sample_aspect_ratio), R(s->avg_frame_rate),
           R(s->r_frame_rate), s->pts_wrap_bits);
    printf("params %d %d %x %d %08x %d " I " %d %d %d %d %d %d " Q " " Q
           " %d %d %d %d %d %d %d %d %d %" PRIx64 " %d %d %d %d %d %d\n",
           p->codec_type, p->codec_id, p->codec_tag, p->extradata_size,
           hash(p->extradata, p->extradata_size), p->format, p->bit_rate, p->bits_per_coded_sample,
           p->bits_per_raw_sample, p->profile, p->level, p->width, p->height,
           R(p->sample_aspect_ratio), R(p->framerate), p->field_order, p->color_range,
           p->color_primaries, p->color_trc, p->color_space, p->chroma_location, p->video_delay,
           p->ch_layout.order, p->ch_layout.nb_channels, p->ch_layout.u.mask, p->sample_rate,
           p->block_align, p->frame_size, p->initial_padding, p->trailing_padding, p->seek_preroll);
}

static void context(const AVCodecContext *c)
{
    printf("decoder %s %d " Q " " Q " " Q " %d %d %d %d %d " Q " %d %d %d %d %d %d %d %d %d %d %d %d %d %d %d " I "\n",
           c->codec->name, c->codec_id, R(c->time_base), R(c->pkt_timebase), R(c->framerate),
           c->delay, c->width, c->height, c->coded_width, c->coded_height, R(c->sample_aspect_ratio),
           c->pix_fmt, c->sw_pix_fmt, c->color_primaries, c->color_trc, c->colorspace, c->color_range,
           c->chroma_sample_location, c->field_order, c->has_b_frames, c->sample_rate, c->sample_fmt,
           c->ch_layout.nb_channels, c->frame_size, c->profile, c->level, c->frame_num);
}

static void pump(AVCodecContext *c, const AVPacket *pkt, AVFrame *f, int64_t *samples)
{
    assert(avcodec_send_packet(c, pkt) == 0);
    int status;
    while ((status = avcodec_receive_frame(c, f)) == 0) {
        printf("frame %d " I " " I " " I " " I " " Q " %d %d %d %d %d " Q " %d %d %d %d %d %d %d %d %d\n",
               c->codec_id, f->pts, f->pkt_dts, f->best_effort_timestamp, f->duration, R(f->time_base),
               f->width, f->height, f->format, f->pict_type, f->flags, R(f->sample_aspect_ratio),
               f->color_range, f->color_primaries, f->color_trc, f->colorspace, f->chroma_location,
               f->sample_rate, f->ch_layout.nb_channels, f->nb_samples, f->decode_error_flags);
        if (f->nb_side_data) {
            printf("side %d", f->nb_side_data);
            for (int i = 0; i < f->nb_side_data; i++) {
                const AVFrameSideData *side = f->side_data[i];
                printf(" %d:%zu:%08x", side->type, side->size, hash(side->data, side->size));
            }
            putchar('\n');
        }
        assert(f->extended_data && f->data[0] && f->buf[0]);
        if (f->nb_samples) {
            assert(f->format == AV_SAMPLE_FMT_FLTP);
            for (int ch = 0; ch < f->ch_layout.nb_channels; ch++) {
                const float *pcm = (const float *)f->extended_data[ch];
                assert(pcm);
                for (int j = 0; j < f->nb_samples; j++) assert(isfinite(pcm[j]));
            }
        } else {
            /* 只比较可见像素，不计入由分配器选择的平面对齐填充。 */
            assert(f->format == AV_PIX_FMT_YUV420P);
            printf("pixels");
            for (int i = 0; i < 3; i++) {
                int w = i ? (f->width + 1) / 2 : f->width;
                int h = i ? (f->height + 1) / 2 : f->height;
                uint32_t v = 2166136261u;
                assert(f->data[i] && f->linesize[i] >= w);
                for (int y = 0; y < h; y++)
                    v = (v ^ hash(f->data[i] + y * f->linesize[i], w)) * 16777619u;
                printf(" %08x", v);
            }
            putchar('\n');
        }
        *samples += f->nb_samples;
        av_frame_unref(f);
    }
    assert(status == (pkt ? AVERROR(EAGAIN) : AVERROR_EOF));
}

int main(int argc, char **argv)
{
    assert(argc == 2);
    AVFormatContext *in = NULL;
    AVCodecContext *dec[2] = {0};
    AVPacket *p = av_packet_alloc();
    AVFrame *f = av_frame_alloc();
    int64_t samples = 0;
    assert(p && f && avformat_open_input(&in, argv[1], NULL, NULL) == 0);
    assert(avformat_find_stream_info(in, NULL) >= 0 && in->nb_streams == 2);
    printf("file %s " I " " I " " I "\n", in->iformat->name, in->start_time, in->duration, in->bit_rate);
    for (int i = 0; i < 2; i++) {
        AVStream *s = in->streams[i];
        stream(s);
        const AVCodec *codec = NULL;
        assert(av_find_best_stream(in, s->codecpar->codec_type, i, -1, &codec, 0) == i && codec);
        AVCodecContext *c = dec[i] = avcodec_alloc_context3(codec);
        assert(c && avcodec_parameters_to_context(c, s->codecpar) == 0);
        c->pkt_timebase = s->time_base;
        c->thread_count = 1;
        assert(avcodec_open2(c, codec, NULL) == 0);
        context(c);
        assert(avcodec_receive_frame(c, f) == AVERROR(EAGAIN));
    }
    int ret;
    while ((ret = av_read_frame(in, p)) == 0) {
        printf("packet %d " I " " I " " I " " I " " Q " %d %d %08x %d", p->stream_index, p->pts,
               p->dts, p->duration, p->pos, R(p->time_base), p->flags, p->size,
               hash(p->data, p->size), p->side_data_elems);
        for (int i = 0; i < p->side_data_elems; i++)
            printf(" %d:%zu:%08x", p->side_data[i].type, p->side_data[i].size,
                   hash(p->side_data[i].data, p->side_data[i].size));
        putchar('\n');
        assert((unsigned)p->stream_index < 2);
        pump(dec[p->stream_index], p, f, &samples);
        av_packet_unref(p);
    }
    assert(ret == AVERROR_EOF);
    avformat_close_input(&in);
    for (int i = 0; i < 2; i++) {
        puts("drain");
        pump(dec[i], NULL, f, &samples);
        context(dec[i]);
        assert(avcodec_receive_frame(dec[i], f) == AVERROR_EOF);
        assert(avcodec_send_packet(dec[i], NULL) == AVERROR_EOF);
        avcodec_flush_buffers(dec[i]);
        assert(avcodec_receive_frame(dec[i], f) == AVERROR(EAGAIN));
        avcodec_free_context(&dec[i]);
    }
    printf("samples " I "\n", samples);
    av_packet_free(&p);
    av_frame_free(&f);
    return 0;
}

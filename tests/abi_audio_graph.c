// 使用原版 9.1 公开头文件，记录每次推送、取帧、排空以及全部有效样本的字节校验。
// scripts/verify_abi_migration.sh target/native/baseline audio_graph
#include <assert.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavutil/mem.h>

static AVFilterContext *create(AVFilterGraph *graph, const char *kind, const char *args) {
    AVFilterContext *ctx = NULL;
    int rc = avfilter_graph_create_filter(&ctx, avfilter_get_by_name(kind), kind, args, NULL, graph);
    assert(!rc && ctx);
    return ctx;
}

static AVFilterInOut *port(AVFilterContext *ctx, const char *name) {
    AVFilterInOut *p = avfilter_inout_alloc();
    assert(p);
    p->name = av_strdup(name);
    assert(p->name);
    p->filter_ctx = ctx;
    return p;
}

static int connect_graph(AVFilterGraph *graph, AVFilterContext *src, AVFilterContext *sink,
                         const char *chain) {
    AVFilterInOut *inputs = port(sink, "out"), *outputs = port(src, "in");
    int rc = avfilter_graph_parse_ptr(graph, chain, &inputs, &outputs, NULL);
    assert(!rc && !inputs && !outputs);
    return avfilter_graph_config(graph, NULL);
}

static void negotiation(const char *chain, int expected) {
    AVFilterGraph *graph = avfilter_graph_alloc();
    assert(graph);
    avfilter_graph_set_auto_convert(graph, AVFILTER_AUTO_CONVERT_NONE);
    const char *args = "sample_rate=48000:sample_fmt=s16:channel_layout=stereo:time_base=1/48000";
    AVFilterContext *src = create(graph, "abuffer", args);
    AVFilterContext *sink = create(graph, "abuffersink", NULL);
    int rc = connect_graph(graph, src, sink, chain);
    assert(rc == expected);
    printf("no auto %s %d\n", chain, rc);
    avfilter_graph_free(&graph);
}

static uint32_t checksum(const AVFrame *frame) {
    uint32_t hash = 2166136261u;
    int channels = frame->ch_layout.nb_channels;
    int planes = av_sample_fmt_is_planar(frame->format) ? channels : 1;
    int bytes = av_get_bytes_per_sample(frame->format) * frame->nb_samples * channels / planes;
    for (int c = 0; c < planes; ++c)
        for (int i = 0; i < bytes; ++i)
            hash = (hash ^ frame->extended_data[c][i]) * 16777619u;
    return hash;
}

static void fill(AVFrame *frame, int offset) {
    int planar = av_sample_fmt_is_planar(frame->format);
    for (int i = 0; i < frame->nb_samples; ++i) {
        for (int c = 0; c < 2; ++c) {
            void *base = frame->extended_data[planar ? c : 0];
            int index = planar ? i : 2*i + c;
            int v = ((offset + i) % 100 + 1) * (c ? -1 : 1);
            switch (av_get_packed_sample_fmt(frame->format)) {
                case AV_SAMPLE_FMT_S16: ((int16_t *)base)[index] = v * 128; break;
                case AV_SAMPLE_FMT_FLT: ((float *)base)[index] = v / 256.f; break;
                default: abort();
            }
        }
    }
}

static void run_frames(const char *chain, const char *fmt, int tb, int rate,
                int64_t start, int n, int expected, int fixed, int frames) {
    AVFilterGraph *graph = avfilter_graph_alloc();
    assert(graph);
    char args[256];
    snprintf(args, sizeof(args), "sample_rate=%d:sample_fmt=%s:channel_layout=stereo:time_base=1/%d",
             rate, fmt, tb);
    printf("case %s %s tb=%d\n", chain, fmt, tb);
    AVFilterContext *src = create(graph, "abuffer", args);
    AVFilterContext *sink = create(graph, "abuffersink", NULL);
    int rc = connect_graph(graph, src, sink, chain);
    assert(!rc);
    if (fixed) av_buffersink_set_frame_size(sink, fixed);
    int type = av_buffersink_get_format(sink);
    AVRational time = av_buffersink_get_time_base(sink);
    printf("sink %s %d %d %d/%d\n", av_get_sample_fmt_name(type), av_buffersink_get_sample_rate(sink),
           av_buffersink_get_channels(sink), time.num, time.den);

    AVFrame *in = av_frame_alloc(), *out = av_frame_alloc();
    assert(in && out);
    in->sample_rate = rate;
    in->format = av_get_sample_fmt(fmt);
    in->nb_samples = n;
    in->ch_layout = (AVChannelLayout)AV_CHANNEL_LAYOUT_STEREO;
    assert(!av_frame_get_buffer(in, 0));
    int total = 0;
    for (int j = 0; j <= frames; ++j) {
        if (j < frames) {
            assert(!av_frame_make_writable(in));
            fill(in, j * n);
            in->pts = start == AV_NOPTS_VALUE ? start : start + av_rescale(j * n, tb, rate);
            rc = av_buffersrc_write_frame(src, in);
            assert(rc == 0 || rc == AVERROR_EOF);
        } else {
            rc = av_buffersrc_close(src, AV_NOPTS_VALUE, 0);
            assert(!rc);
        }
        printf("push %d %d status=%d\n", j, rc, av_buffersrc_get_status(src));
        while (!(rc = av_buffersink_get_frame(sink, out))) {
            assert(out->format == type && out->nb_samples > 0);
            assert(out->ch_layout.nb_channels == av_buffersink_get_channels(sink));
            assert(out->sample_rate == av_buffersink_get_sample_rate(sink));
            assert(out->nb_samples <= expected - total);
            printf("frame %" PRId64 " %" PRId64 " %d %08" PRIx32 "\n",
                   out->pts, out->duration, out->nb_samples, checksum(out));
            total += out->nb_samples;
            av_frame_unref(out);
        }
        assert(rc == AVERROR_EOF || (j < frames && rc == AVERROR(EAGAIN)));
        printf("pull %d status=%d\n", rc, av_buffersrc_get_status(src));
    }
    assert(total == expected);
    assert(av_buffersink_get_frame(sink, out) == AVERROR_EOF);
    printf("total %d\n", total);
    av_frame_free(&in);
    av_frame_free(&out);
    avfilter_graph_free(&graph);
}

static void run(const char *chain, const char *fmt, int tb, int rate,
                int64_t start, int n, int expected, int fixed) {
    run_frames(chain, fmt, tb, rate, start, n, expected, fixed, 4);
}

#define RESAMPLE(fmt) "atrim=end_sample=1400,aresample=32000:internal_sample_fmt=" fmt \
                      ":exact_rational=0:linear_interp=0,aformat=" fmt ",aresample=48000:tsf=" fmt \
                      ":exact_rational=0:linear_interp=0,aformat=s16"
#define JITTER "atrim=end_sample=10240,asetnsamples=2048,asetpts=PTS+random(0)*200-100"

int main(void) {
    av_log_set_level(AV_LOG_QUIET);
    run("atrim=start_sample=3:end_sample=13", "s16", 1000, 1000, 30, 6, 10, 0);
    run("atrim=0.033:0.043,asetpts=PTS-STARTPTS,volume=0.5", "s16p", 1000, 1000, 30, 6, 10, 0);
    run("atrim=start=0.033:duration=0.010,asetpts=N/SR/TB,asettb=1/10000",
        "fltp", 1000, 1000, 30, 6, 10, 0);
    run("atrim=start_sample=1:duration=0.006,asetpts=N/SR/TB",
        "s16p", 1000, 1000, AV_NOPTS_VALUE, 5, 6, 0);
    run("aresample=44100", "s16", 48000, 48000, 100, 480, 1764, 0);
    run("atrim=start_sample=48:end_sample=1400,asetpts=PTS-STARTPTS,aresample=32000",
        "s16p", 48000, 48000, 320, 480, 902, 0);
    run("aresample=48000,asetpts=PTS-STARTPTS", "s16", 1000, 44100, 710, 441, 1920, 0);
    run("aresample=8000", "s16", 48000, 48000, 0, 9, 0, 0);
    run("aformat=sample_fmts=fltp:sample_rates=44100:channel_layouts=mono",
        "s16", 48000, 48000, 0, 480, 1764, 0);

    // 上游四组 atrim。两种起点取较早的一个，两种终点取较晚的一个。
    run("atrim=start=0.1:duration=0.01", "s16", 44100, 44100, 0, 4096, 441, 0);
    run("atrim=start=0.05:start_sample=1025:end=0.1:end_sample=4411",
        "s16", 44100, 44100, 0, 4096, 3386, 0);
    run("atrim=start_sample=26:end_sample=80", "s16", 44100, 44100, 0, 4096, 54, 0);
    run("atrim=0.1:0.2", "s16", 44100, 44100, 0, 4096, 4410, 0);
    run(RESAMPLE("s16p"), "s16", 48000, 48000, 0, 480, 1401, 0);
    run(RESAMPLE("s32p"), "s16", 48000, 48000, 0, 480, 1401, 0);
    run(RESAMPLE("fltp"), "s16", 48000, 48000, 0, 480, 1401, 0);
    run(RESAMPLE("dblp"), "s16", 48000, 48000, 0, 480, 1401, 0);
    negotiation("aformat=fltp", AVERROR(EINVAL));
    negotiation("aresample=44100,aformat=fltp", 0);
    negotiation("aresample=44100:osf=s16,aformat=fltp", AVERROR(EINVAL));
    negotiation("volume=0.5", AVERROR(EINVAL));

    // 强制分块同时检查随机时钟、填充和两级滤波器排空次序。
    run("asetnsamples=7:p=0,asetpts=PTS+random(0)*200-100", "s16p", 1000, 1000, 30, 6, 24, 0);
    run("asetnsamples=n=3:pad=1,asetpts=PTS-STARTPTS", "fltp", 1000, 1000, 30, 5, 21, 0);
    run("asetnsamples=3,asetnsamples=7:p=0", "s16p", 1000, 1000, 30, 5, 21, 0);
    run(JITTER, "s16", 44100, 44100, 0, 4096, 10240, 0);
    run("aresample=44100,asetnsamples=512:p=0", "s16", 48000, 48000, 0, 480, 1764, 0);
    run("asetnsamples=256:p=0,aresample=44100", "s16", 48000, 48000, 0, 480, 1764, 0);
    run("atrim=end_sample=1400,aresample=8000:filter_size=1:phase_shift=0:linear_interp=0:"
        "internal_sample_fmt=fltp,aformat=fltp,aresample=44100:linear_interp=0:"
        "exact_rational=0:internal_sample_fmt=fltp,aformat=s16", "s16", 44100, 44100, 0, 480, 1401, 0);
    run(JITTER ",aresample=32000:async=50:min_hard_comp=0.1:first_pts=0:linear_interp=0:"
        "exact_rational=0:internal_sample_fmt=fltp,aformat=fltp,aresample=44100:linear_interp=0:"
        "exact_rational=0:internal_sample_fmt=fltp,aformat=s16", "s16", 44100, 44100, 0, 4096, 10197, 0);
    run("aresample=44100", "s16", 48000, 48000, 100, 480, 1764, 512);
    // 同采样率首帧补零后应先交付 132 和 68 个样本，随后时钟漂移触发软补偿。
    run_frames("asetpts=PTS+S+S*floor(ld(1)/4)+st(1\\,ld(1)+1)*0,atrim=end=2,"
               "aresample=async=300:first_pts=0", "s16", 1000, 1000, 0, 100, 1947, 0, 20);
    return 0;
}

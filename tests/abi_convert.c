/*
 * 使用 FFmpeg 9.1.git 原头文件，独立验证 Rust 动态库。
 * 先运行 cargo build --offline --lib，再从项目根目录执行
 * cc -I"$FFMPEG_BUILD" -I"$FFMPEG_SRC" tests/abi_convert.c -Ltarget/debug \
 *    -lffmpeg_rs -Wl,-rpath,"$PWD/target/debug" -lm -o target/abi_convert
 * target/abi_convert
 * 若要验证基准库，单独把链接选项替换为原版的 -lswscale -lswresample -lavutil。
 * 两种实现不在同一进程混用。缩放和重采样采用不同滤波器，检查像素容差和总样本数。
 */
#include <assert.h>
#include <limits.h>
#include <math.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <libavutil/channel_layout.h>
#include <libavutil/frame.h>
#include <libavutil/imgutils.h>
#include <libavutil/mem.h>
#include <libavutil/opt.h>
#include <libavutil/pixdesc.h>
#include <libavutil/samplefmt.h>
#include <libswresample/swresample.h>
#include <libswresample/version.h>
#include <libswscale/swscale.h>
#include <libswscale/version.h>

#if UINTPTR_MAX == UINT64_MAX
_Static_assert(sizeof(AVChannelLayout) == 24 && sizeof(AVChannelCustom) == 32, "AVChannelLayout");
_Static_assert(offsetof(SwsContext, src_w) == 56 && offsetof(SwsContext, backends) == 116, "SwsContext");
_Static_assert(offsetof(AVPixFmtDescriptor, comp) == 24 && sizeof(AVPixFmtDescriptor) == 112, "AVPixFmtDescriptor");
#endif

static void check_layout(void)
{
    AVChannelLayout a = {0}, b = {0};
    av_channel_layout_default(&a, 2);
    assert(av_channel_layout_check(&a) == 1 && a.u.mask == AV_CH_LAYOUT_STEREO);
    assert(av_channel_layout_from_string(&b, "FL+FR") == 0);
    assert(av_channel_layout_compare(&a, &b) == 0);
    assert(av_channel_layout_channel_from_index(&a, 1) == AV_CHAN_FRONT_RIGHT);
    assert(av_channel_layout_index_from_string(&a, "FR") == 1);
    assert(av_channel_layout_index_from_channel(&a, AV_CHAN_FRONT_CENTER) < 0);
    assert(av_channel_layout_subset(&a, AV_CH_LAYOUT_5POINT1) == AV_CH_LAYOUT_STEREO);
    char text[128];
    assert(av_channel_layout_describe(&a, text, sizeof(text)) == 7);
    assert(!strcmp(text, "stereo"));
    assert(av_channel_layout_describe(&a, text, 4) == 7 && !strcmp(text, "ste"));
    av_channel_layout_uninit(&a);
    assert(!av_channel_layout_from_string(&a, "FR@right+FL@left"));
    assert(a.order == AV_CHANNEL_ORDER_CUSTOM);
    assert(av_channel_layout_channel_from_string(&a, "@left") == AV_CHAN_FRONT_LEFT);
    assert(!av_channel_layout_copy(&b, &a));
    assert(a.u.map != b.u.map && !av_channel_layout_compare(&a, &b));
    av_channel_layout_uninit(&a);
    assert(av_channel_layout_describe(&b, text, sizeof(text)) > 0);
    assert(!strcmp(text, "2 channels (FR@right+FL@left)"));
    av_channel_layout_uninit(&b);
    assert(!av_channel_layout_from_string(&a, "ambisonic 1+stereo"));
    assert(av_channel_layout_ambisonic_order(&a) == 1 && a.nb_channels == 6);
    av_channel_layout_uninit(&a);
    void *cursor = NULL;
    const AVChannelLayout *standard;
    int count = 0;
    while ((standard = av_channel_layout_standard(&cursor))) {
        int len = av_channel_layout_describe(standard, text, sizeof(text));
        assert(len > 0 && len == (int)strlen(text) + 1);
        assert(!av_channel_layout_from_string(&a, text) && !av_channel_layout_compare(standard, &a));
        av_channel_layout_uninit(&a);
        ++count;
    }
    assert(count == 42);
}

static void check_samples(void)
{
    uint8_t **buf = NULL;
    int stride;
    for (int fmt = 0; fmt < AV_SAMPLE_FMT_NB; ++fmt) {
        const char *name = av_get_sample_fmt_name(fmt);
        assert(name && av_get_sample_fmt(name) == fmt);
        int n = av_samples_alloc_array_and_samples(&buf, &stride, 2, 33, fmt, 0);
        int planes = av_sample_fmt_is_planar(fmt) ? 2 : 1;
        assert(n == 128 * av_get_bytes_per_sample(fmt) && n == stride * planes);
        for (int i = 0; i < planes; ++i) {
            assert(buf[i] == buf[0] + i * stride);
            int silence = fmt == AV_SAMPLE_FMT_DSD ? 0x69 :
                          av_get_packed_sample_fmt(fmt) == AV_SAMPLE_FMT_U8 ? 128 : 0;
            assert(buf[i][0] == silence);
            buf[i][0] = 0x44;
        }
        assert(!av_samples_copy(buf, buf, 1, 0, 20, 2, fmt));
        assert(buf[0][av_get_bytes_per_sample(fmt) * 2 / planes] == 0x44);
        assert(!av_samples_set_silence(buf, 0, 1, 2, fmt));
        av_freep(&buf[0]);
        av_freep(&buf);
        assert(!buf);
    }
    assert(av_samples_get_buffer_size(NULL, 2, INT_MAX, AV_SAMPLE_FMT_S16, 1) < 0);
}

static void check_resample(void)
{
    SwrContext *s = swr_alloc();
    AVChannelLayout stereo = AV_CHANNEL_LAYOUT_STEREO, mono = AV_CHANNEL_LAYOUT_MONO;
    AVChannelLayout surround = AV_CHANNEL_LAYOUT_SURROUND, actual = {0};
    enum AVSampleFormat fmt = AV_SAMPLE_FMT_NONE;
    assert(s && av_opt_set_chlayout(s, "in_chlayout", &stereo, 0) == 0);
    assert(av_opt_set_int(s, "in_sample_rate", 48000, 0) == 0);
    assert(av_opt_set_sample_fmt(s, "in_sample_fmt", AV_SAMPLE_FMT_DBL, 0) == 0);
    assert(av_opt_set_chlayout(s, "out_chlayout", &surround, 0) == 0);
    assert(av_opt_set_int(s, "out_sample_rate", 44100, 0) == 0);
    assert(av_opt_set_sample_fmt(s, "out_sample_fmt", AV_SAMPLE_FMT_S16, 0) == 0);
    assert(av_opt_get_chlayout(s, "ochl", 0, &actual) == 0);
    assert(!av_channel_layout_compare(&surround, &actual));
    assert(!av_opt_get_sample_fmt(s, "isf", 0, &fmt) && fmt == AV_SAMPLE_FMT_DBL);
    av_channel_layout_uninit(&actual);
    assert(!swr_init(s));
    swr_close(s);
    assert(!swr_alloc_set_opts2(&s, &stereo, AV_SAMPLE_FMT_FLTP, 48000,
                                &stereo, AV_SAMPLE_FMT_S16, 48000, 0, NULL));
    assert(s && !swr_is_initialized(s) && !swr_init(s) && swr_is_initialized(s));
    const int16_t input[8] = { -32768, 16384, 8192, -8192, 0, 32767, 123, -321 };
    const uint8_t *src[8] = {(const uint8_t *)input};
    float l[4] = {0}, r[4] = {0};
    uint8_t *dst[8] = {(uint8_t *)l, (uint8_t *)r};
    assert(swr_convert(s, dst, 2, src, 4) == 2);
    assert(l[0] == -1.0f && r[0] == 0.5f && l[1] == 0.25f && r[1] == -0.25f);
    assert(swr_get_delay(s, 48000) == 2);
    assert(swr_convert(s, dst, 4, NULL, 0) == 2);
    assert(l[0] == 0.0f && r[0] == 32767 / 32768.0f);
    assert(l[1] == 123 / 32768.0f && r[1] == -321 / 32768.0f);
    swr_close(s);
    assert(!swr_is_initialized(s));

    assert(!swr_alloc_set_opts2(&s, &mono, AV_SAMPLE_FMT_FLT, 44100,
                                &stereo, AV_SAMPLE_FMT_S16, 48000, 0, NULL));
    assert(!swr_init(s));
    int16_t signal[2 * 480];
    for (int i = 0; i < 960; ++i)
        signal[i] = 8192;
    src[0] = (const uint8_t *)signal;
    float audio[500] = {0};
    dst[0] = (uint8_t *)audio;
    assert(swr_get_out_samples(s, 480) >= 441);
    int n = swr_convert(s, dst, 80, src, 480);
    assert(n == 80 && swr_get_delay(s, 44100) >= 360);
    for (int i = 0; i < 10; ++i) {
        dst[0] = (uint8_t *)(audio + n);
        int more = swr_convert(s, dst, 500 - n, NULL, 0);
        assert(more >= 0 && more <= 500 - n);
        n += more;
        if (more == 0)
            break;
    }
    assert(n == 441);
    for (int i = 40; i < n - 40; ++i)
        assert(fabsf(audio[i] - 0.35355339f) < 0.0001f);
    swr_free(&s);
    assert(!s);
}

static void check_image(void)
{
    int fmts[] = {
        AV_PIX_FMT_YUV420P, AV_PIX_FMT_RGB24, AV_PIX_FMT_BGR24, AV_PIX_FMT_YUV422P,
        AV_PIX_FMT_YUV444P, AV_PIX_FMT_YUV410P, AV_PIX_FMT_YUV411P, AV_PIX_FMT_GRAY8,
        AV_PIX_FMT_YUVJ420P, AV_PIX_FMT_YUVJ422P, AV_PIX_FMT_YUVJ444P, AV_PIX_FMT_NV12,
        AV_PIX_FMT_NV21, AV_PIX_FMT_ARGB, AV_PIX_FMT_RGBA, AV_PIX_FMT_ABGR, AV_PIX_FMT_BGRA,
        AV_PIX_FMT_YUV440P, AV_PIX_FMT_YUVJ440P, AV_PIX_FMT_YUVA420P, AV_PIX_FMT_GBRP, AV_PIX_FMT_GBRAP
    };
    for (unsigned i = 0; i < sizeof(fmts)/sizeof(*fmts); ++i) {
        int fmt = fmts[i];
        const AVPixFmtDescriptor *d = av_pix_fmt_desc_get(fmt);
        assert(d && d->name && av_get_pix_fmt(d->name) == fmt && av_pix_fmt_desc_get_id(d) == fmt);
        assert(av_get_padded_bits_per_pixel(d) == av_get_bits_per_pixel(d));
        assert(av_pix_fmt_count_planes(fmt) > 0 && sws_isSupportedInput(fmt) && sws_isSupportedOutput(fmt));
        uint8_t *data[4] = {0}, *contiguous[4] = {0};
        int lines[4], packed[4];
        int size = av_image_alloc(data, lines, 17, 13, fmt, 32);
        assert(size > 0 && data[0] && !(lines[0] % 32));
        ptrdiff_t strides[4] = {lines[0], lines[1], lines[2], lines[3]};
        size_t sizes[4];
        assert(av_image_fill_plane_sizes(sizes, fmt, 13, strides) == 0);
        assert((int)(sizes[0] + sizes[1] + sizes[2] + sizes[3]) == size);
        assert(!av_image_fill_black(data, strides, fmt, AVCOL_RANGE_MPEG, 17, 13));
        int tight = av_image_get_buffer_size(fmt, 17, 13, 1);
        assert(tight > 0 && tight <= size);
        uint8_t *buf = av_malloc(tight);
        assert(buf && av_image_fill_arrays(contiguous, packed, buf, fmt, 17, 13, 1) == tight);
        assert(av_image_copy_to_buffer(buf, tight, (const uint8_t *const *)data, lines, fmt, 17, 13, 1) == tight);
        for (int p = 0; p < av_pix_fmt_count_planes(fmt); ++p)
            assert(!memcmp(contiguous[p], data[p], packed[p]));
        av_freep(&data[0]);
        av_free(buf);
    }
    assert(av_image_get_buffer_size(AV_PIX_FMT_YUV420P, 3, 3, 1) == 17);
    assert(av_image_get_buffer_size(AV_PIX_FMT_NV12, 3, 3, 1) == 17);
    assert(av_image_get_linesize(AV_PIX_FMT_NV12, 3, 1) == 4);
    assert(av_image_check_size2(100, 100, 9999, AV_PIX_FMT_RGBA, 0, NULL) < 0);
}

static void check_scale(void)
{
    enum { W = 32, H = 16 };
    uint8_t *src[4] = {0}, *dst[4] = {0};
    int ss[4], ds[4];
    assert(av_image_alloc(src, ss, W, H, AV_PIX_FMT_YUV420P, 32) > 0);
    assert(av_image_alloc(dst, ds, W*2, H*2, AV_PIX_FMT_RGBA, 32) > 0);
    ptrdiff_t strides[] = {ss[0], ss[1], ss[2], ss[3]};
    const uint32_t red[] = {81, 90, 240, 255};
    assert(!av_image_fill_color(src, strides, AV_PIX_FMT_YUV420P, red, W, H, 0));
    SwsContext *s = sws_getContext(W,H,AV_PIX_FMT_YUV420P,W*2,H*2,AV_PIX_FMT_RGBA,
                                   SWS_BILINEAR,NULL,NULL,NULL);
    assert(s && s->src_w == W && s->dst_h == H*2 && s->dst_format == AV_PIX_FMT_RGBA);
    s = sws_getCachedContext(s,W,H,AV_PIX_FMT_YUV420P,W*2,H*2,AV_PIX_FMT_RGBA,
                             SWS_BILINEAR,NULL,NULL,NULL);
    assert(s);
    const int *matrix = sws_getCoefficients(SWS_CS_ITU601);
    assert(matrix && !sws_setColorspaceDetails(s, matrix, 0, matrix, 1, 0, 65536, 65536));
    const uint8_t *slice[4] = {src[0], src[1], src[2], NULL};
    int n = sws_scale(s, slice, ss, 0, H/2, dst, ds);
    assert(n >= 0);
    for (int p = 0; p < 3; ++p)
        slice[p] += ss[p] * (p ? H/4 : H/2);
    n += sws_scale(s, slice, ss, H/2, H/2, dst, ds);
    assert(n == 2*H);
    for (int y = 0; y < H*2; ++y)
        for (int x = 0; x < W*2; ++x) {
            const uint8_t *p = dst[0] + y*ds[0] + x*4;
            assert(p[0] >= 250 && p[1] <= 3 && p[2] <= 3 && p[3] == 255);
        }
    sws_free_context(&s);
    assert(!s);
    av_freep(&src[0]);
    av_freep(&dst[0]);
}

static void check_frames(void)
{
    AVFrame *a = av_frame_alloc(), *b = av_frame_alloc();
    SwsContext *s = sws_alloc_context();
    assert(a && b && s);
    a->format = AV_PIX_FMT_BGR24;
    a->width = b->width = 16;
    a->height = b->height = 8;
    b->format = AV_PIX_FMT_RGBA;
    assert(!av_frame_get_buffer(a, 32));
    for (int y = 0; y < a->height; ++y)
        for (int x = 0; x < a->width; ++x) {
            uint8_t *p = a->data[0] + a->linesize[0]*y + 3*x;
            p[0] = 7; p[1] = 99; p[2] = 223;
        }
    assert(sws_scale_frame(s, b, a) >= 0);
    assert(b->data[0] && b->data[0][0] == 223 && b->data[0][1] == 99 &&
           b->data[0][2] == 7 && b->data[0][3] == 255);
    sws_free_context(&s);
    av_frame_unref(a);
    av_frame_unref(b);
    a->format = AV_SAMPLE_FMT_S16;
    b->format = AV_SAMPLE_FMT_FLTP;
    a->sample_rate = b->sample_rate = 48000;
    a->nb_samples = 64;
    av_channel_layout_default(&a->ch_layout, 2);
    av_channel_layout_default(&b->ch_layout, 2);
    assert(!av_frame_get_buffer(a, 0));
    for (int i = 0; i < 128; ++i)
        ((int16_t *)a->data[0])[i] = i % 2 ? 8192 : -8192;
    SwrContext *r = swr_alloc();
    assert(r && !swr_convert_frame(r, b, a));
    assert(b->nb_samples == 64 && ((float *)b->data[0])[0] == -0.25f && ((float *)b->data[1])[0] == 0.25f);
    swr_free(&r);
    av_frame_free(&a);
    av_frame_free(&b);
}

int main(void)
{
    assert(swscale_version() == LIBSWSCALE_VERSION_INT);
    assert(swresample_version() == LIBSWRESAMPLE_VERSION_INT);
    check_layout();
    check_samples();
    check_resample();
    check_image();
    check_scale();
    check_frames();
    puts("convert ABI OK (42 layouts, 13 sample formats, 22 pixel formats, 480 -> 441 samples)");
    return 0;
}

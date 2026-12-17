/* 分别链接原版和 Rust 版运行，输出应当逐字节相同。固定随机种子方便跨平台复测。 */
#include <assert.h>
#include <inttypes.h>
#include <limits.h>
#include <math.h>
#include <stdio.h>
#include <stdarg.h>
#include <string.h>
#include <libavutil/avutil.h>
#include <libavutil/log.h>
#include <libavutil/mathematics.h>
#include <libavutil/rational.h>
#include <libavutil/time.h>

static uint32_t seed = 0x9f85da17U;
static uint32_t random32(void)
{
    seed = seed * 1664525U + 1013904223U;
    return seed;
}

static uint64_t hash = UINT64_C(14695981039346656037);
static void mix(uint64_t n)
{
    hash = (hash ^ n) * UINT64_C(1099511628211);
}

static void rational(AVRational r)
{
    mix((uint32_t)r.num);
    mix((uint32_t)r.den);
}

static void test_rationals(void)
{
    const AVRational rates[] = {{24, 1}, {24000, 1001}, {25, 1}, {30000, 1001}, {30, 1}, {60, 1}, {0, 0}};
    const double special[] = {NAN, INFINITY, -INFINITY, -0., -0.5, 0.000001, 24000.0 / 1001, 29.97};
    for (unsigned i = 0; i < sizeof(special)/sizeof(*special); ++i) {
        AVRational r = av_d2q(special[i], INT_MAX);
        rational(r);
        mix(av_q2intfloat(r));
    }
    for (int i = 0; i < 20000; ++i) {
        AVRational a = {(int32_t)random32(), (int)(1 + random32() % 1000000)};
        AVRational b = {(int32_t)random32(), (int)(1 + random32() % 1000000)};
        AVRational q = {(int)(random32() % 60000), 1001};
        int max = (int)(random32() % 100000 + 1);
        int n = 0, d = 0;
        mix(av_reduce(&n, &d, (int64_t)a.num * b.den, (int64_t)b.num * a.den, max));
        mix((uint32_t)n);
        mix((uint32_t)d);
        rational(av_mul_q(a, b));
        rational(av_div_q(a, b));
        rational(av_add_q(a, b));
        rational(av_sub_q(a, b));
        rational(av_d2q(av_q2d(a), max));
        rational(av_gcd_q(a, b, max, q));
        mix(av_q2intfloat(a));
        mix(av_nearer_q(q, a, b));
        mix(av_find_nearest_q_idx(q, rates));
        mix(av_log2((unsigned)a.num));
        mix(av_log2_16bit((unsigned)b.num & 65535));
    }
}

static void test_time(void)
{
    int64_t last = AV_NOPTS_VALUE;
    int64_t now = 0;
    const AVRational ms = {1, 1000}, audio = {1, 44100}, movie = {1, 90000};
    for (int i = 0; i < 5000; i++) {
        int64_t pts = av_rescale_q(1024LL * i, audio, ms);
        if (i == 2501) pts += 300;
        mix(av_rescale_delta(ms, pts, audio, 1024, &last, movie));
        mix(last);
        now = av_add_stable(movie, now, audio, 1024);
        mix(now);
    }
    assert(av_gettime() > 1000000000000000LL);
    assert(av_gettime_relative_is_monotonic());
    int64_t begin = av_gettime_relative();
    assert(!av_usleep(1500));
    assert(av_gettime_relative() - begin >= 1000);
}

static int messages, message_level;
static char message[256];
static void callback(void *ctx, int level, const char *format, va_list args)
{
    int prefix = 1;
    char small[7];
    va_list copy;
    va_copy(copy, args);
    int length = av_log_format_line2(ctx, level, format, copy, small, sizeof(small), &prefix);
    va_end(copy);
    prefix = 1;
    av_log_format_line(ctx, level, format, args, message, sizeof(message), &prefix);
    assert(length == (int)strlen(message) && prefix == 1);
    assert(small[6] == 0 && !strncmp(message, small, 6));
    messages++;
    message_level = level;
}
static void test_log(void)
{
    int state = 0;
    AVClass cls = {.class_name = "sample", .category = AV_CLASS_CATEGORY_FILTER};
    AVClass *ptr = &cls;
    assert(av_default_get_category(&ptr) == AV_CLASS_CATEGORY_FILTER);
    assert(!strcmp(av_default_item_name(&ptr), "sample"));
    av_log_set_callback(callback);
    av_log(NULL, AV_LOG_INFO, "%s:%08x:%+" PRId64 ":%.*s:%.2f:%zu %%\n",
           "frame", 42u, INT64_C(1234567890123), 3, "video", 2.75, (size_t)41);
    assert(!strcmp(message, "[info] frame:0000002a:+1234567890123:vid:2.75:41 %\n"));
    av_log_once(NULL, AV_LOG_WARNING, AV_LOG_VERBOSE, &state, "%s\n", "once");
    assert(state && message_level == AV_LOG_WARNING);
    av_log_once(NULL, AV_LOG_WARNING, AV_LOG_VERBOSE, &state, "%s\n", "again");
    assert(message_level == AV_LOG_VERBOSE && messages == 3);
    av_log_set_callback(NULL);
    av_log(NULL, AV_LOG_ERROR, "silent\n");
    assert(messages == 3);
    av_log_set_callback(av_log_default_callback);
}

int main(void)
{
    int level = av_log_get_level(), flags = av_log_get_flags();
    av_log_set_level(AV_LOG_WARNING);
    av_log_set_flags(AV_LOG_SKIP_REPEATED | AV_LOG_PRINT_LEVEL);
    assert(av_log_get_level() == AV_LOG_WARNING && av_log_get_flags() == 3);
    test_log();
    av_log_set_level(level);
    av_log_set_flags(flags);
    test_rationals();
    test_time();
    printf("libavutil fnv1a=%016" PRIx64 "\n", hash);
    return 0;
}

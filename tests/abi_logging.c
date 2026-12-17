// SPDX-License-Identifier: LGPL-2.1-or-later
/* 以原版头文件验证可变参数 ABI。传入 --trace 时打印每次回调的完整内容和边界。 */
#include <assert.h>
#include <inttypes.h>
#include <stdarg.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>

#include <libavutil/avassert.h>
#include <libavutil/bprint.h>
#include <libavutil/log.h>
#include <libavutil/mem.h>
#include <libavutil/version.h>

/* libavutil/internal.h 中的这两个声明不随公开头文件安装。 */
void avpriv_report_missing_feature(void *avc, const char *msg, ...) av_printf_format(2, 3);
void avpriv_request_sample(void *avc, const char *msg, ...) av_printf_format(2, 3);

typedef struct Logger {
    const AVClass *class;
    int offset;
} Logger;

static const AVClass logger_class = {
    .class_name = "probe",
    .item_name = av_default_item_name,
    .version = LIBAVUTIL_VERSION_INT,
    .log_level_offset_offset = offsetof(Logger, offset),
};

static int trace;
static void *expected_context;
static int expected_level;
static int calls;
static char message[2048];
static size_t used;
static size_t ends[3];

static void expect(void *context, int level)
{
    expected_context = context;
    expected_level = level;
    calls = 0;
    used = 0;
    message[0] = 0;
}

/* 拼接后相同的消息也可能有不同的回调边界，必须按原始分段逐条比较。 */
static void expect_part(int index, const char *text)
{
    assert(index >= 0 && index < calls);
    size_t start = index ? ends[index - 1] : 0;
    size_t length = ends[index] - start;
    assert(length == strlen(text) && !memcmp(message + start, text, length));
}

/* 同一份参数分别交给系统格式化与 AVBPrint，比较字节及长度。
 * 每个消费者各用一份 va_copy，兼容 va_list 为数组的目标平台。 */
static void collect(void *context, int level, const char *fmt, va_list args)
{
    AVBPrint buf;
    va_list copy;
    assert(context == expected_context && level == expected_level);
    assert(fmt && used < sizeof(message) && calls < 3);
    va_copy(copy, args);
    int n = vsnprintf(message + used, sizeof(message) - used, fmt, copy);
    va_end(copy);
    assert(n >= 0 && (size_t)n < sizeof(message) - used);

    av_bprint_init(&buf, 0, AV_BPRINT_SIZE_UNLIMITED);
    va_copy(copy, args);
    av_vbprintf(&buf, fmt, copy);
    va_end(copy);
    assert(av_bprint_is_complete(&buf) && buf.len == (unsigned)n);
    assert(!memcmp(buf.str, message + used, (size_t)n + 1));
    if (trace)
        printf("callback[%d] level=%d bytes=%u <%s>\n", calls, level, buf.len, buf.str);
    assert(!av_bprint_finalize(&buf, NULL));
    used += n;
    ends[calls++] = used;
}

static void forward(void *context, int level, const char *fmt, ...)
{
    va_list args;
    va_start(args, fmt);
    av_vlog(context, level, fmt, args);
    va_end(args);
}

static void append(AVBPrint *buf, const char *fmt, ...)
{
    va_list args;
    va_start(args, fmt);
    av_vbprintf(buf, fmt, args);
    va_end(args);
}

static void buffers(void)
{
    AVBPrint buf;
    char *text = NULL;
    char tiny[10];
    memset(tiny, '#', sizeof(tiny));
    av_bprint_init_for_buffer(&buf, tiny + 1, 8);
    append(&buf, "%s:", "id");
    append(&buf, "%08x", 42u);
    append(&buf, "/%.*s", 2, "test");
    assert(!av_bprint_is_complete(&buf) && buf.len == 14);
    assert(tiny[0] == '#' && tiny[9] == '#' && !strcmp(tiny + 1, "id:0000"));

    av_bprint_init(&buf, 0, AV_BPRINT_SIZE_COUNT_ONLY);
    append(&buf, "%*d:%.*f", 1500, 17, 3, 0.125);
    assert(buf.len == 1506 && !av_bprint_is_complete(&buf));
    unsigned length = buf.len;
    assert(!av_bprint_finalize(&buf, NULL));

    /* 迫使长字段从内联缓冲区搬到堆上，并检查最终字符串的所有权。 */
    av_bprint_init(&buf, 0, AV_BPRINT_SIZE_UNLIMITED);
    append(&buf, "%*d", 1500, 17);
    append(&buf, ":%.*f", 3, 0.125);
    assert(av_bprint_is_complete(&buf) && buf.len == length);
    assert(!av_bprint_finalize(&buf, &text) && text);
    for (unsigned i = 0; i < 1498; ++i)
        assert(text[i] == ' ');
    assert(!strcmp(text + 1498, "17:0.125"));
    av_free(text);
    printf("bprint length=%u prefix=%s\n", length, tiny + 1);
}

static void logging(void)
{
    Logger logger = {&logger_class, 8};
    int original_level = av_log_get_level();
    av_log_set_level(AV_LOG_QUIET);
    av_log_set_callback(collect);

    /* 自定义回调仍接收被默认回调过滤的级别。高于等于 FATAL 时带上对象偏移。 */
    expect(&logger, AV_LOG_DEBUG + logger.offset);
    forward(&logger, AV_LOG_DEBUG, "%*.*s/%08x/%+" PRId64 "/%zu/%.3f/%c/%%\n",
            -5, 3, "track", 42u, INT64_C(9000000001), (size_t)31, 1.125, 'Z');
    assert(calls == 1 && !strcmp(message, "tra  /0000002a/+9000000001/31/1.125/Z/%\n"));
    printf("vlog level=%d %s", expected_level, message);
    expect(&logger, AV_LOG_PANIC);
    forward(&logger, AV_LOG_PANIC, "panic %d", -8);
    assert(calls == 1 && !strcmp(message, "panic -8"));
    expect(NULL, AV_LOG_WARNING);
    forward(NULL, AV_LOG_WARNING, "%d:%d:%d:%d:%d:%d:%d:%d:%d",
            1, 2, 3, 4, 5, 6, 7, 8, 9);
    assert(calls == 1 && !strcmp(message, "1:2:3:4:5:6:7:8:9"));

    /* 原版通过多次回调拼接完整警告。仅核对内存中的文案，不访问任何外部服务。 */
    static const char missing[] =
        " is not implemented. Update your FFmpeg version to the newest one from Git. "
        "If the problem still occurs, it means that your file has a feature which "
        "has not been implemented.\n";
    static const char sample[] =
        "If you want to help, upload a sample of this file to https://streams.videolan.org/upload/ "
        "and contact the ffmpeg-devel mailing list. (ffmpeg-devel@ffmpeg.org)\n";
    expect(&logger, AV_LOG_WARNING + logger.offset);
    avpriv_report_missing_feature(&logger, "codec %s profile %d", "h264", 17);
    assert(calls == 2);
    expect_part(0, "codec h264 profile 17");
    expect_part(1, missing);
    printf("missing callbacks=%d bytes=%zu\n", calls, used);

    expect(NULL, AV_LOG_WARNING);
    avpriv_request_sample(NULL, "stream %u type %.3s", 5u, "audio");
    assert(calls == 3);
    expect_part(0, "stream 5 type aud");
    expect_part(1, missing);
    expect_part(2, sample);
    printf("sample callbacks=%d bytes=%zu\n", calls, used);

    av_log_set_callback(NULL);
    expect(NULL, AV_LOG_ERROR);
    forward(NULL, AV_LOG_ERROR, "disabled %d", 2);
    avpriv_request_sample(NULL, "disabled %u", 3u);
    assert(!calls);
    av_log_set_callback(av_log_default_callback);
    av_log_set_level(original_level);
}

int main(int argc, char **argv)
{
    trace = argc > 1 && !strcmp(argv[1], "--trace");
    /* 只检查正常 FPU 状态，避免刻意制造会终止宿主进程的断言。 */
    volatile double x = 0.625;
#if defined(__clang__) || defined(__GNUC__)
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
#endif
    av_assert0_fpu();
    assert(x * 2.0 == 1.25);
    buffers();
    logging();
    av_assert0_fpu();
#if defined(__clang__) || defined(__GNUC__)
#pragma GCC diagnostic pop
#endif
    assert(x + 0.375 == 1.0);
    puts("logging OK");
    return 0;
}

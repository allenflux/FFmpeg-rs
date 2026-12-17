// 在同一台机器上与原版比较错误码、截断缓冲区、消息所有权和 LZO 结束标记。
#include <libavutil/avutil.h>
#include <libavutil/avstring.h>
#include <inttypes.h>
#include <libavutil/error.h>
#include <libavutil/lzo.h>
#include <libavutil/threadmessage.h>
#include <assert.h>
#include <stdio.h>
#include <string.h>

static int released;
static void release(void *p) { released = released * 10 + *(int *)p; }

static void queues(void) {
    AVThreadMessageQueue *q = NULL;
    assert(!av_thread_message_queue_alloc(&q, 3, sizeof(int)));
    for (int i = 1; i <= 3; ++i) assert(!av_thread_message_queue_send(q, &i, 0));
    av_thread_message_flush(q);
    assert(av_thread_message_queue_nb_elems(q) == 3);
    int i = 0;
    assert(!av_thread_message_queue_recv(q, &i, AV_THREAD_MESSAGE_NONBLOCK) && i == 1);
    i = 4;
    assert(!av_thread_message_queue_send(q, &i, AV_THREAD_MESSAGE_NONBLOCK));
    av_thread_message_queue_set_free_func(q, release);
    av_thread_message_flush(q);
    assert(av_thread_message_queue_nb_elems(q) == 0 && released == 234);
    av_thread_message_queue_free(&q);
    assert(!q && released == 234);
}

static void lzo(void) {
    unsigned char src[7 + AV_LZO_INPUT_PADDING] = {20, 'A', 'B', 'C', 17};
    for (int n = 5; n <= 7; ++n) {
        unsigned char dst[8 + AV_LZO_OUTPUT_PADDING] = {0};
        int in = n, out = 8;
        int ret = av_lzo1x_decode(dst, &out, src, &in);
        assert(!ret && !in && out == 5 && !memcmp(dst, "ABC", 3));
    }
}

static uint32_t state = 24681;
static uint32_t next_word(void) {
    state ^= state << 13;
    state ^= state >> 17;
    state ^= state << 5;
    return state;
}

static void random_lzo(void) {
    uint64_t h = UINT64_C(14695981039346656037);
    // 逐次比较返回码、消耗长度与有效输出。只读取已初始化部分，不比较尾部工作区。
    for (int trial = 0; trial < 20000; trial++) {
        unsigned char src[49 + AV_LZO_INPUT_PADDING] = {0}, dst[119 + AV_LZO_OUTPUT_PADDING] = {0};
        int in = 1 + next_word() % 49, size = 1 + next_word() % 119, out = size;
        for (int j = 0; j < in; ++j) src[j] = (unsigned char)next_word();
        int ret = av_lzo1x_decode(dst, &out, src, &in);
        assert(out >= 0 && out <= size && in >= 0 && in <= 49);
        h = (h ^ ret) * UINT64_C(1099511628211);
        h = (h ^ out) * UINT64_C(1099511628211);
        h = (h ^ in) * UINT64_C(1099511628211);
        for (int j = 0; j < size - out; ++j) h = (h ^ dst[j]) * UINT64_C(1099511628211);
    }
    printf("LZO %016" PRIx64 "\n", h);
}

static void names(void) {
    char words[341][5] = {{0}};
    for (int i = 1; i < 341; ++i) {
        words[i][0] = "aA,-"[(i-1)%4];
        memcpy(&words[i][1], words[(i-1)/4], 4);
    }
    uint64_t h = UINT64_C(14695981039346656037);
    for (int i = 0; i < 341; ++i)
        for (int j = 0; j < 341; ++j) {
            h = (h ^ av_match_name(words[i], words[j])) * UINT64_C(1099511628211);
            h = (h ^ av_match_list(words[i], words[j], ',')) * UINT64_C(1099511628211);
        }
    printf("names %016" PRIx64 "\n", h);
}


int main(void) {
    random_lzo();
    names();
    queues();
    lzo();
    const int errors[] = {
        AVERROR_BSF_NOT_FOUND, AVERROR_BUG, AVERROR_BUG2, AVERROR_BUFFER_TOO_SMALL,
        AVERROR_DECODER_NOT_FOUND, AVERROR_DEMUXER_NOT_FOUND, AVERROR_ENCODER_NOT_FOUND,
        AVERROR_EOF, AVERROR_EXIT, AVERROR_EXTERNAL, AVERROR_FILTER_NOT_FOUND,
        AVERROR_INPUT_CHANGED, AVERROR_INVALIDDATA, AVERROR_MUXER_NOT_FOUND,
        AVERROR_OPTION_NOT_FOUND, AVERROR_OUTPUT_CHANGED, AVERROR_PATCHWELCOME,
        AVERROR_PROTOCOL_NOT_FOUND, AVERROR_STREAM_NOT_FOUND, AVERROR_UNKNOWN,
        AVERROR_EXPERIMENTAL, AVERROR_INPUT_CHANGED | AVERROR_OUTPUT_CHANGED,
        AVERROR_HTTP_BAD_REQUEST, AVERROR_HTTP_UNAUTHORIZED, AVERROR_HTTP_FORBIDDEN,
        AVERROR_HTTP_NOT_FOUND, AVERROR_HTTP_TOO_MANY_REQUESTS, AVERROR_HTTP_OTHER_4XX,
        AVERROR_HTTP_SERVER_ERROR, -12, -22, 0, 99999, -2147483647
    };
    const size_t sizes[] = {0, 1, 4, 96};
    printf("version=%s\n", av_version_info());
    for (size_t i = 0; i < sizeof(errors)/sizeof(*errors); ++i) {
        for (size_t j = 0; j < sizeof(sizes)/sizeof(*sizes); ++j) {
            char buf[97];
            memset(buf, '#', sizeof(buf));
            int r = av_strerror(errors[i], buf, sizes[j]);
            assert(buf[sizes[j]] == '#');
            assert(!sizes[j] || memchr(buf, 0, sizes[j]));
            printf("%d %zu %d %s\n", errors[i], sizes[j], r, sizes[j] ? buf : "");
        }
    }
    return 0;
}

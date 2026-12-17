// SPDX-License-Identifier: LGPL-2.1-or-later
// 在相同客户端中核对选项可见性、残留字典、打开结果及逐层授权。
// 只对照公开 C 接口，不参与 Rust 媒体处理程序的构建。
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <libavformat/avformat.h>
#include <libavutil/opt.h>

static const char *show(const char *s) { return s ? s : "~"; }

static AVDictionary *options(const char *proto, const char *deny, const char *fmt) {
    AVDictionary *o = NULL;
    assert(!av_dict_set(&o, "before", "A", 0));
    assert(!av_dict_set(&o, "protocol_whitelist", proto, 0));
    assert(!av_dict_set(&o, "protocol_blacklist", deny, 0));
    assert(!av_dict_set(&o, "format_whitelist", fmt, 0));
    assert(!av_dict_set(&o, "after", "B", 0));
    return o;
}

static void remaining(AVDictionary **o) {
    const AVDictionaryEntry *e = NULL;
    while ((e = av_dict_iterate(*o, e)))
        printf(" %s=%s", e->key, e->value);
    puts("");
    av_dict_free(o);
}

static void dump(const AVIOContext *io) {
    if (io)
        printf(" io(%s;%s)", show(io->protocol_whitelist), show(io->protocol_blacklist));
    else
        printf(" io(-)");
}

static void check_io(const char *path, const char *proto, const char *deny, int flags) {
    AVDictionary *o = options(proto, deny, "mov");
    AVIOContext *io = NULL;
    int ret = avio_open2(&io, path, flags, NULL, &o);
    printf("avio %s;%s %d=%d", show(proto), show(deny), flags, ret);
    dump(io);
    remaining(&o);
    avio_closep(&io);
    assert(!io);
}

static void check_input(const char *path, const char *proto, const char *deny, const char *fmt,
                        int custom, int preset, int forced) {
    AVFormatContext *s = avformat_alloc_context();
    AVIOContext *pb = NULL;
    assert(s);
    if (preset) {
        int a = av_opt_set(s, "protocol_whitelist", "http", 0);
        int b = av_opt_set(s, "format_whitelist", "wav", AV_OPT_SEARCH_CHILDREN);
        int c = av_opt_set(s, "protocol_blacklist", "udp", 0);
        printf("preset(%d;%d;%d) ", a, b, c);
    }
    if (custom) {
        assert(!avio_open(&pb, path, AVIO_FLAG_READ));
        s->pb = pb;
    }
    AVDictionary *o = options(proto, deny, fmt);
    const AVInputFormat *f = forced ? av_find_input_format("mov") : NULL;
    assert(!forced || f);
    int ret = avformat_open_input(&s, custom ? NULL : path, f, &o);
    printf("open %s;%s;%s %d%d%d=%d", show(proto), show(deny), show(fmt), custom, preset, forced, ret);
    if (s) {
        printf(" ctx(%s;%s;%s;%s)", s->iformat->name, show(s->protocol_whitelist),
               show(s->protocol_blacklist), show(s->format_whitelist));
        dump(s->pb);
        uint8_t *text = NULL;
        int got = av_opt_get(s, "protocol_whitelist", 0, &text);
        printf(" read(%d;%s)", got, show((const char *)text));
        av_free(text);
    } else {
        printf(" ctx(-)");
    }
    remaining(&o);
    avformat_close_input(&s);
    assert(!s);
    avio_closep(&pb);
}

static void url_from_option(const char *path) {
    AVDictionary *o = options("file", "http", NULL);
    assert(!av_dict_set(&o, "path", path, 0));
    const char *borrowed = av_dict_get(o, "path", NULL, 0)->value;
    AVIOContext *io = NULL;
    int ret = avio_open2(&io, borrowed, AVIO_FLAG_READ, NULL, &o);
    printf("borrowed url ret=%d", ret);
    dump(io);
    remaining(&o);
    avio_closep(&io);
}

static void check_max(const char *path, const char *limit) {
    AVFormatContext *s = avformat_alloc_context();
    assert(s);
    if (limit) {
        int set = av_opt_set(s, "max_streams", limit, 0);
        printf("option %s ret=%d result=%d\n", limit, set, s->max_streams);
        av_opt_set_defaults(s);
    }
    AVDictionary *o = options("file", NULL, "mp4");
    assert(!av_dict_set(&o, "max_streams", limit, 0));
    printf("max %s default=%d", show(limit), s->max_streams);
    int ret = avformat_open_input(&s, path, NULL, &o);
    printf(" ret=%d", ret);
    if (s)
        printf(" max=%d n=%u", s->max_streams, s->nb_streams);
    remaining(&o);
    avformat_close_input(&s);
}

static void duplicate_options(const char *path) {
    AVFormatContext *ctx = NULL;
    AVIOContext *io = NULL;
    for (int api = 0; api < 2; ++api) {
        AVDictionary *o = options("tcp", NULL, "mov");
        assert(!av_dict_set(&o, "protocol_whitelist", "file", AV_DICT_MULTIKEY));
        assert(!av_dict_set(&o, "before", "C", AV_DICT_MULTIKEY));
        int ret = api ? avformat_open_input(&ctx, path, NULL, &o)
                      : avio_open2(&io, path, AVIO_FLAG_READ, NULL, &o);
        printf("duplicate %d ret=%d", api, ret);
        remaining(&o);
        avformat_close_input(&ctx);
        avio_closep(&io);
    }
}

static void stream_cap(void) {
    AVFormatContext *s = avformat_alloc_context();
    assert(s);
    int ret = av_opt_set_int(s, "max_streams", 1, 0);
    int first = avformat_new_stream(s, NULL) != NULL;
    int second = avformat_new_stream(s, NULL) != NULL;
    printf("new stream ret=%d first=%d second=%d n=%u\n", ret, first, second, s->nb_streams);
    avformat_free_context(s);
}

int main(int argc, char **argv) {
    assert(argc == 2);
    av_log_set_level(AV_LOG_QUIET);
    const char *path = argv[1];
    char url[512];
    assert(snprintf(url, sizeof(url), "file:%s", path) < (int)sizeof(url));
    const char *names[] = {NULL, "", "file", "FILE", "ALL", "file2", "tcp,file,udp", "http", ",file,", "-file,ALL"};
    for (unsigned i = 0; i < sizeof(names)/sizeof(*names); ++i) {
        check_io(path, names[i], "http", AVIO_FLAG_READ);
        check_input(path, names[i], "http", "mov", 0, 0, 0);
    }
    check_io(url, NULL, NULL, AVIO_FLAG_READ);
    check_io(path, "file", "tcp,file", AVIO_FLAG_READ);
    check_io("missing.mp4", "file", NULL, AVIO_FLAG_READ);
    check_io("missing.mp4", "tcp", NULL, AVIO_FLAG_READ);
    assert(access("blocked.mp4", F_OK) != 0);
    check_io("blocked.mp4", "file", "file", AVIO_FLAG_WRITE);
    assert(access("blocked.mp4", F_OK) != 0);
    const char *formats[] = {NULL, "", "mov", "MOV", "mp4", "m4a", "3gp", "3g2", "mj2", "mp", "ALL", "avi,mov,flv", "mkv"};
    for (unsigned i = 0; i < sizeof(formats)/sizeof(*formats); ++i) {
        check_input(url, "file", NULL, formats[i], 0, 0, 0);
        check_input(path, NULL, NULL, formats[i], 0, 0, 1);
    }
    check_input(path, "file", "file", NULL, 0, 0, 0);
    check_input("missing.mp4", "file", NULL, "mov", 0, 0, 0);
    check_input("missing.mp4", "http", NULL, "mov", 0, 0, 0);
    check_input(path, NULL, NULL, NULL, 0, 1, 0);
    check_input(path, "file", NULL, "mov", 0, 1, 0);
    check_input(path, NULL, NULL, NULL, 1, 0, 0);
    check_input(path, "tcp", "file", "mp4", 1, 0, 0);
    check_input(path, "file", NULL, "wav", 1, 0, 0);
    const char *limits[] = {NULL, "0", "1", "2", "2.5", "3.9", "-1", "", "abc", "1+1", "2147483648", "max", "default",
                            "none", "all", "min", "0x10", "1k", "0.4", "-0.4", "default+1", "max-1", "2*(all+2)"};
    for (unsigned i = 0; i < sizeof(limits)/sizeof(*limits); ++i)
        check_max(path, limits[i]);
    stream_cap();
    url_from_option(path);
    duplicate_options(path);
    check_input("index.m3u8", "file", NULL, "hls,mpegts", 0, 0, 0);
    check_input("index.m3u8", "file", NULL, "hls", 0, 0, 0);
    check_input("index.m3u8", "file", NULL, "mpegts", 0, 0, 0);
    check_input("index.m3u8", "http", NULL, "hls,mpegts", 0, 0, 0);
    check_input("qzunknown:invalid", "file", NULL, "mov", 0, 0, 0);
    check_io("qzunknown:invalid", "file", NULL, AVIO_FLAG_READ);
    check_input("udp://127.0.0.1:11111", "file", NULL, "mov", 0, 0, 0);
    check_io("udp://127.0.0.1:11111", "file", NULL, AVIO_FLAG_READ);
    check_input("tcp://127.0.0.1:11111", "file", NULL, "mov", 0, 0, 0);
    check_io("tcp://127.0.0.1:11111", "file", NULL, AVIO_FLAG_READ);
    check_input("pipe:0", "file", NULL, "mov", 0, 0, 0);
    check_io("pipe:0", "file", NULL, AVIO_FLAG_READ);
    return 0;
}

// SPDX-License-Identifier: LGPL-2.1-or-later
// 复验命令为 scripts/verify_abi_migration.sh target/native/baseline format_private。
// 额外传入 --edges 可单独观察临时文件的 CLOEXEC 安全策略差异。
#define _DARWIN_C_SOURCE
#define _DEFAULT_SOURCE
#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/mem.h>

/* 私有头不随安装导出。声明逐一核对 9.1.git 的 libavutil/file_open.h、
 * libavformat/internal.h 与 libavformat/demux.h，客户端仅读写公开字段。 */
extern int avpriv_open(const char *filename, int flags, ...);
extern FILE *avpriv_fopen_utf8(const char *path, const char *mode);
extern int avpriv_tempfile(const char *prefix, char **filename, int log_offset, void *log_ctx);
extern void avpriv_set_pts_info(AVStream *st, int pts_wrap_bits, unsigned int pts_num, unsigned int pts_den);
extern void avpriv_update_cur_dts(AVFormatContext *s, AVStream *ref_st, int64_t timestamp);
extern void avpriv_stream_set_need_parsing(AVStream *st, enum AVStreamParseType type);
extern AVChapter *avpriv_new_chapter(AVFormatContext *s, int64_t id, AVRational time_base,
                                    int64_t start, int64_t end, const char *title);

static int cloexec(int fd)
{
    int flags = fcntl(fd, F_GETFD);
    assert(flags >= 0);
    return !!(flags & FD_CLOEXEC);
}

static void temporary(const char *prefix, int edges)
{
    /* 两版接口都固定以 /tmp 为根目录，使用本轮独有前缀和随机后缀。
     * 核实文件身份后立即解除目录项，后续只使用该次调用返回的描述符。 */
    char *name = NULL;
    int fd = avpriv_tempfile(prefix, &name, 0, NULL);
    assert(fd >= 0 && name);
    const char *base = strrchr(name, '/');
    assert(base && !strncmp(base + 1, prefix, strlen(prefix)));
    assert(strlen(base + 1) == strlen(prefix) + 6);
    struct stat opened, named;
    assert(fstat(fd, &opened) == 0 && lstat(name, &named) == 0);
    assert(opened.st_dev == named.st_dev && opened.st_ino == named.st_ino);
    assert(unlink(name) == 0);
    av_freep(&name);
    assert(!name && S_ISREG(opened.st_mode) && !(opened.st_mode & 0077));
    assert(write(fd, "abc", 3) == 3 && lseek(fd, 0, SEEK_SET) == 0);
    char buf[4] = {0};
    assert(read(fd, buf, 3) == 3 && !strcmp(buf, "abc"));
    printf("temporary %s %d\n", buf, !!(opened.st_mode & S_IWUSR));
    if (edges) printf("temporary cloexec %d\n", cloexec(fd));
    assert(close(fd) == 0);
}

static void files(const char *path)
{
    errno = 0;
    assert(avpriv_open(path, O_RDONLY) == -1 && errno == ENOENT);
    errno = 0;
    assert(!avpriv_fopen_utf8(path, "x") && errno == EINVAL);
    int fd = avpriv_open(path, O_RDWR | O_CREAT | O_EXCL, 0600u);
    assert(fd >= 0 && cloexec(fd));
    errno = 0;
    assert(avpriv_open(path, O_WRONLY | O_CREAT | O_EXCL, 0600u) == -1 && errno == EEXIST);
    assert(write(fd, "abcd", 4) == 4 && close(fd) == 0);
    FILE *f = avpriv_fopen_utf8(path, "rb+");
    assert(f && cloexec(fileno(f)) && fseek(f, 2, SEEK_SET) == 0);
    assert(fwrite("CD", 1, 2, f) == 2 && fclose(f) == 0);
    f = avpriv_fopen_utf8(path, "ab");
    assert(f && fseek(f, 0, SEEK_SET) == 0);
    assert(fwrite("ef", 1, 2, f) == 2 && fclose(f) == 0);
    fd = avpriv_open(path, O_RDONLY);
    assert(fd >= 0 && cloexec(fd));
    char buf[8] = {0};
    assert(read(fd, buf, sizeof(buf)) == 6 && !strcmp(buf, "abCDef"));
    printf("utf8 %s %d\n", buf, cloexec(fd));
    assert(close(fd) == 0);
}

static void wave(const char *path, int64_t start)
{
    /* 生成没有逐包时间戳的四个 PCM 样本。通过首包观察内部时钟的影响。 */
    const uint8_t data[] = {
        'R','I','F','F',44,0,0,0,'W','A','V','E','f','m','t',' ',
        16,0,0,0,1,0,1,0,64,31,0,0,128,62,0,0,2,0,16,0,
        'd','a','t','a',8,0,0,0,10,0,20,0,30,0,40,0
    };
    FILE *f = avpriv_fopen_utf8(path, "wb");
    assert(f && fwrite(data, 1, sizeof(data), f) == sizeof(data) && fclose(f) == 0);
    AVFormatContext *c = NULL;
    AVPacket *pkt = av_packet_alloc();
    assert(pkt && avformat_open_input(&c, path, NULL, NULL) == 0);
    assert(c->nb_streams == 1 && c->streams[0]->codecpar->codec_id == AV_CODEC_ID_PCM_S16LE);
    avpriv_update_cur_dts(c, c->streams[0], start);
    assert(av_read_frame(c, pkt) == 0 && pkt->size == 8);
    assert(!memcmp(pkt->data, data + 44, 8));
    assert(pkt->pts == start && pkt->dts == start && pkt->duration == 4);
    printf("wave %" PRId64 " %" PRId64 " %" PRId64 " %" PRId64 "\n",
           start, pkt->pts, pkt->dts, pkt->duration);
    av_packet_unref(pkt);
    assert(av_read_frame(c, pkt) == AVERROR_EOF);
    av_packet_free(&pkt);
    avformat_close_input(&c);
}

static void time_base(AVStream *st, int bits, unsigned num, unsigned den)
{
    avpriv_set_pts_info(st, bits, num, den);
    printf("time %d %d/%d %d\n", st->index, st->time_base.num, st->time_base.den, st->pts_wrap_bits);
}

static void chapters(void)
{
    AVFormatContext *c = avformat_alloc_context();
    assert(c);
    AVStream *v = avformat_new_stream(c, NULL), *a = avformat_new_stream(c, NULL);
    assert(v && a);
    time_base(v, 33, 3000, 270000000);
    time_base(a, 64, 2, 96000);
    time_base(v, 9, 0, 4000);
    time_base(a, 17, 1, 0);
    assert(v->time_base.num == 1 && v->time_base.den == 90000 && v->pts_wrap_bits == 33);
    assert(a->time_base.num == 1 && a->time_base.den == 48000 && a->pts_wrap_bits == 64);
    avpriv_update_cur_dts(c, v, 90000);
    avpriv_update_cur_dts(c, a, -1024);
    time_base(v, 32, UINT_MAX, UINT_MAX - 1);
    assert(v->time_base.num == 1 && v->time_base.den == 1 && v->pts_wrap_bits == 32);
    AVRational ms = {1, 1000};
    int64_t id = INT64_C(4294967301);
    AVChapter *first = avpriv_new_chapter(c, id, ms, 0, 800, "初始");
    AVChapter *last = avpriv_new_chapter(c, 2, ms, 800, AV_NOPTS_VALUE, NULL);
    assert(first && last && c->nb_chapters == 2);
    assert(!avpriv_new_chapter(c, 3, ms, 6, 5, "无效"));
    char title[] = "已更新";
    assert(avpriv_new_chapter(c, id, a->time_base, 0, 38400, title) == first);
    title[0] = 0;
    assert(c->nb_chapters == 2 && c->chapters[0] == first && c->chapters[1] == last);
    for (unsigned i = 0; i < c->nb_chapters; i++) {
        const AVChapter *ch = c->chapters[i];
        const AVDictionaryEntry *e = av_dict_get(ch->metadata, "title", NULL, 0);
        if (!i) assert(e && !strcmp(e->value, "已更新"));
        printf("chapter %" PRId64 " %d/%d %" PRId64 " %" PRId64 " %s\n",
               ch->id, ch->time_base.num, ch->time_base.den, ch->start, ch->end, e ? e->value : "-");
    }
    assert(av_dict_set(&first->metadata, "language", "zho", 0) == 0);
    assert(avpriv_new_chapter(c, id, ms, 0, 800, NULL) == first);
    assert(!av_dict_get(first->metadata, "title", NULL, 0));
    assert(av_dict_get(first->metadata, "language", NULL, 0));
    printf("clear title %d\n", av_dict_count(first->metadata));
    avformat_free_context(c);
}

static void movie(const char *path)
{
    AVFormatContext *c = NULL;
    assert(avformat_open_input(&c, path, NULL, NULL) == 0);
    assert(c->nb_streams == 2 && c->streams[0]->codecpar->codec_id == AV_CODEC_ID_H264);
    AVStream *video = c->streams[0];
    avpriv_stream_set_need_parsing(video, AVSTREAM_PARSE_HEADERS);
    assert(!av_stream_get_parser(video));
    printf("parser before %d\n", !!av_stream_get_parser(video));
    assert(avformat_find_stream_info(c, NULL) >= 0);
    AVCodecParserContext *p = av_stream_get_parser(video);
    assert(p && (p->flags & PARSER_FLAG_COMPLETE_FRAMES));
    printf("parser %d %d %d %d\n", p->flags, p->width, p->height, p->pict_type);
    /* 容器给出的显式 DTS 必须优先于内部时钟，不得导致已缓存包被丢弃。 */
    avpriv_update_cur_dts(c, video, 100);
    AVPacket *pkt = av_packet_alloc();
    assert(pkt);
    for (int i = 0; i < 4; i++) {
        assert(av_read_frame(c, pkt) == 0);
        printf("packet %d %" PRId64 " %" PRId64 " %d\n", pkt->stream_index, pkt->pts, pkt->dts, pkt->size);
        av_packet_unref(pkt);
    }
    avpriv_stream_set_need_parsing(video, AVSTREAM_PARSE_NONE);
    assert(av_stream_get_parser(video) == p);
    printf("parser after %d\n", !!av_stream_get_parser(video));
    assert(avformat_flush(c) == 0 && !av_stream_get_parser(video));
    av_packet_free(&pkt);
    avformat_close_input(&c);
}

int main(int argc, char **argv)
{
    assert(argc == 2 || (argc == 3 && !strcmp(argv[2], "--edges")));
    int edges = argc == 3;
    av_log_set_level(AV_LOG_QUIET);
    setbuf(stdout, NULL);
    char dir[] = "./ff-private-XXXXXX", path[128];
    assert(mkdtemp(dir));
    int n = snprintf(path, sizeof(path), "%s/测试音轨.wav", dir);
    assert(n > 0 && (size_t)n < sizeof(path));
    files(path);
    wave(path, 0);
    wave(path, 400);
    wave(path, -27);
    assert(unlink(path) == 0 && rmdir(dir) == 0);
    temporary(dir + 2, edges);
    chapters();
    movie(argv[1]);
    return 0;
}

/* 原版与 Rust 库独立运行，临时文件仅由当前进程创建并在退出前删除。 */
#define _DARWIN_C_SOURCE
#define _DEFAULT_SOURCE
#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <inttypes.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <libavformat/avformat.h>
#include <libavutil/bprint.h>
#include <libavutil/mem.h>

#define I "%" PRId64

static void state(const char *tag, AVIOContext *s)
{
    int64_t tell = avio_tell(s);
    printf("%s " I " pos=" I " rw=" I "/" I " eof=%d error=%d seek=%d\n",
           tag, tell, s->pos, s->bytes_read, s->bytes_written, s->eof_reached, s->error, s->seekable);
}

static void read_bytes(AVIOContext *s, int count, int partial)
{
    uint8_t data[64] = {0};
    assert(count >= 0 && count <= 64);
    int n = partial ? avio_read_partial(s, data, count) : avio_read(s, data, count);
    printf("%s %d -> %d ", partial ? "partial" : "read", count, n);
    for (int j = 0; j < n; j++) printf("%02x", data[j]);
    putchar(' ');
    state("after", s);
}

static int format(AVIOContext *s, const char *fmt, ...)
{
    va_list args;
    va_start(args, fmt);
    int n = avio_vprintf(s, fmt, args);
    va_end(args);
    return n;
}

static void write_values(AVIOContext *s)
{
    avio_w8(s, 0xef);
    avio_wl16(s, 0x2345);
    avio_wl24(s, 0x89abcd);
    avio_wl32(s, 0x11223344u);
    avio_wl64(s, UINT64_C(0x1122334455667788));
    avio_wb16(s, 0x3456);
    avio_wb24(s, 0x456789);
    avio_wb32(s, 0x55667788u);
    avio_wb64(s, UINT64_C(0x8877665544332211));
    assert(avio_put_str(s, "hello") == 6);
    assert(avio_put_str(s, NULL) == 1);
    assert(avio_put_str16le(s, "中文") == 6);
    assert(avio_put_str16be(s, "𝄞") == 6);
    assert(format(s, "%s/%03d", "abc", 9) == 7);
    avio_write(s, (const uint8_t *)"xyz", 3);
    state("wrote", s);
}

static void read_values(AVIOContext *s)
{
    assert(avio_r8(s) == 0xef);
    assert(avio_rl16(s) == 0x2345);
    assert(avio_rl24(s) == 0x89abcd);
    assert(avio_rl32(s) == 0x11223344u);
    assert(avio_rl64(s) == UINT64_C(0x1122334455667788));
    assert(avio_rb16(s) == 0x3456);
    assert(avio_rb24(s) == 0x456789);
    assert(avio_rb32(s) == 0x55667788u);
    assert(avio_rb64(s) == UINT64_C(0x8877665544332211));
    char text[20];
    int n = avio_get_str(s, 10, text, 4);
    printf("str %d %s\n", n, text);
    n = avio_get_str(s, 1, text, 2);
    printf("str %d %s\n", n, text);
    n = avio_get_str16le(s, 6, text, 20);
    printf("le %d %s\n", n, text);
    n = avio_get_str16be(s, 6, text, 20);
    printf("be %d %s\n", n, text);
    AVBPrint print;
    av_bprint_init(&print, 0, AV_BPRINT_SIZE_UNLIMITED);
    assert(avio_read_to_bprint(s, &print, 7) == 0);
    printf("print %u %s\n", print.len, print.str);
    av_bprint_finalize(&print, NULL);
    read_bytes(s, 9, 0);
    printf("at end %d\n", avio_feof(s));
    read_bytes(s, 2, 1);
    read_bytes(s, 0, 0);
    printf("back " I "\n", avio_skip(s, -2));
    read_bytes(s, 1, 1);
    printf("past %x\n", avio_rb32(s));
    state("eof", s);
}

static void memory(void)
{
    AVIOContext *s = NULL;
    uint8_t *data = NULL;
    assert(avio_open_dyn_buf(&s) == 0);
    int n = avio_get_dyn_buf(s, &data);
    printf("empty %d %d\n", n, data != NULL);
    write_values(s);
    n = avio_get_dyn_buf(s, &data);
    printf("peek %d %02x %02x\n", n, data[0], data[n-1]);
    assert(avio_seek(s, 1, SEEK_SET) == 1);
    avio_wl16(s, 0x2345);
    assert(avio_seek(s, n, SEEK_SET) == n);
    state("patched", s);
    avio_flush(s);
    state("flushed", s);
    printf("size " I "\n", avio_size(s));
    int closed = avio_close_dyn_buf(s, &data);
    assert(closed == n && data);
    for (int i = 0; i < AV_INPUT_BUFFER_PADDING_SIZE; i++) assert(data[n+i] == 0);
    /* 没有 read_packet 时，调用方给出的缓冲就是完整的只读数据。 */
    s = avio_alloc_context(data, n, 0, NULL, NULL, NULL, NULL);
    assert(s);
    state("fixed", s);
    read_values(s);
    av_freep(&s->buffer);
    avio_context_free(&s);
    assert(!s);
}

static void files(void)
{
    char dir[] = "./avio-XXXXXX", path[100];
    assert(mkdtemp(dir));
    snprintf(path, sizeof(path), "%s/data.bin", dir);
    AVIOContext *s = NULL;
    assert(avio_open2(&s, path, AVIO_FLAG_WRITE, NULL, NULL) == 0);
    write_values(s);
    avio_flush(s);
    state("flushed", s);
    assert(avio_close(s) == 0);
    printf("check %d\n", avio_check(path, AVIO_FLAG_READ_WRITE));
    assert(avio_open(&s, path, AVIO_FLAG_READ) == 0);
    /* 文件协议没有握手步骤，也不能接受新连接，无需占用端口。 */
    AVIOContext *client = NULL;
    int handshake = avio_handshake(s);
    int accepted = avio_accept(s, &client);
    printf("file protocol %d %d %d\n", handshake, accepted, !client);
    printf("file " I "\n", avio_size(s));
    read_values(s);
    printf("seek-end " I "\n", avio_seek(s, -1, SEEK_END));
    printf("seek-neg " I "\n", avio_seek(s, -1, SEEK_SET));
    printf("seek-force " I "\n", avio_seek(s, 3, SEEK_SET | AVSEEK_FORCE));
    read_bytes(s, 5, 1);
    avio_flush(s);
    state("flush input", s);
    assert(avio_closep(&s) == 0 && !s);
    for (int i = 0; i < 2; i++) {
        AVIODirContext *d = NULL;
        AVIODirEntry *e = NULL;
        int result = i ? avio_open_dir2(&d, dir, NULL, NULL) : avio_open_dir(&d, dir, NULL);
        assert(result == 0 && avio_read_dir(d, &e) == 0 && e);
        printf("dir %s %d " I "\n", e->name, e->type, e->size);
        avio_free_directory_entry(&e);
        assert(!e && avio_read_dir(d, &e) == 0 && !e);
        assert(avio_close_dir(&d) == 0 && !d);
    }
    assert(unlink(path) == 0 && rmdir(dir) == 0);
    printf("missing %d\n", avio_check(path, AVIO_FLAG_READ));
}

typedef struct {
    const uint8_t *data;
    int pos, size, step, error;
} Source;

static int short_read(void *opaque, uint8_t *dst, int len)
{
    Source *s = opaque;
    if (s->pos >= s->size) return s->error;
    if (len > s->step) len = s->step;
    if (len > s->size - s->pos) len = s->size - s->pos;
    memcpy(dst, s->data + s->pos, len);
    s->pos += len;
    return len;
}

/* 故意不支持 AVSEEK_SIZE，检查 avio_size 的回退和物理位置恢复。 */
static int64_t source_seek(void *opaque, int64_t offset, int whence)
{
    Source *s = opaque;
    if (whence == AVSEEK_SIZE) return AVERROR(ENOSYS);
    if (whence == SEEK_CUR) {
        if (s->error == AVERROR(EIO)) return s->error;
        offset += s->pos;
    } else if (whence == SEEK_END) {
        offset += s->size;
    } else if (whence != SEEK_SET) {
        return AVERROR(EINVAL);
    }
    if (offset < 0 || offset > s->size) return AVERROR(EINVAL);
    return s->pos = (int)offset;
}

static int64_t source_time(void *opaque, int stream, int64_t ts, int flags)
{
    assert(stream == 2 && flags == AVSEEK_FLAG_BACKWARD);
    return source_seek(opaque, ts, SEEK_SET);
}

static int source_pause(void *opaque, int pause)
{
    assert(opaque);
    return pause ? 0 : AVERROR(EAGAIN);
}

static void seekable(void)
{
    Source src = {(const uint8_t *)"0123456789abcdef", 0, 16, 8, AVERROR_EOF};
    AVIOContext *s = avio_alloc_context(av_malloc(8), 8, 0, &src, short_read, NULL, source_seek);
    assert(s);
    s->read_seek = source_time;
    s->read_pause = source_pause;
    assert(avio_pause(s, 1) == 0 && avio_pause(s, 0) == AVERROR(EAGAIN));
    read_bytes(s, 2, 1);
    int64_t size = avio_size(s);
    int unsupported = avio_seek(s, 0, AVSEEK_SIZE) == AVERROR(ENOSYS);
    printf("fallback " I " %d %d\n", size, src.pos, unsupported);
    read_bytes(s, 2, 1);
    printf("time " I "\n", avio_seek_time(s, 2, 9, AVSEEK_FLAG_BACKWARD));
    read_bytes(s, 3, 1);
    src.error = AVERROR(EIO);
    printf("time-error " I "\n", avio_seek_time(s, 2, 3, AVSEEK_FLAG_BACKWARD));
    av_freep(&s->buffer);
    avio_context_free(&s);
}

static void callbacks(void)
{
    for (int i = 0; i < 2; i++) {
        Source src = {(const uint8_t *)"0123456789", 0, 10, 3, i ? AVERROR(EIO) : AVERROR_EOF};
        AVIOContext *s = avio_alloc_context(av_malloc(8), 8, 0, &src, short_read, NULL, NULL);
        assert(s);
        read_bytes(s, 2, 1);
        read_bytes(s, 5, 1);
        read_bytes(s, 5, 0);
        printf("skip " I "\n", avio_skip(s, -1));
        read_bytes(s, 9, 0);
        read_bytes(s, 6, 1);
        printf("caps %d %d %d\n", avio_size(s) == AVERROR(ENOSYS),
               avio_pause(s, 1) == AVERROR(ENOSYS), avio_seek_time(s, 0, 0, 0) == AVERROR(ENOSYS));
        av_freep(&s->buffer);
        avio_context_free(&s);
    }
}

static void probe(const char *path)
{
    AVIOContext *s = NULL;
    const AVInputFormat *f = NULL;
    assert(avio_open(&s, path, AVIO_FLAG_READ) == 0);
    int score = av_probe_input_buffer2(s, &f, path, NULL, 0, 4096);
    printf("probe %d %s " I "\n", score, f ? f->name : "NULL", avio_tell(s));
    assert(avio_tell(s) == 0);
    f = NULL;
    assert(av_probe_input_buffer(s, &f, path, NULL, 0, 4096) == 0 && f);
    uint8_t bytes[4096 + AVPROBE_PADDING_SIZE] = {0};
    assert(avio_read(s, bytes, 4096) == 4096);
    AVProbeData pd = { .filename="file.mp4", .buf=bytes, .buf_size=4096 };
    assert(av_probe_input_format(&pd, 1));
    score = 0;
    f = av_probe_input_format2(&pd, 1, &score);
    printf("format2 %d %s\n", score, f ? f->name : "NULL");
    assert(av_probe_input_format2(&pd, 1, &score) == NULL);
    pd.buf_size = 0;
    f = av_probe_input_format3(&pd, 1, &score);
    printf("extension %d %s\n", score, f ? f->name : "NULL");
    assert(avio_closep(&s) == 0);
    Source src = {bytes, 0, 4096, 73, AVERROR_EOF};
    s = avio_alloc_context(av_malloc(32), 32, 0, &src, short_read, NULL, NULL);
    f = NULL;
    assert(s && av_probe_input_buffer(s, &f, path, NULL, 0, 4096) == 0 && f);
    assert(avio_tell(s) == 0);
    read_bytes(s, 16, 0);
    printf("probe skip " I "\n", avio_skip(s, 4));
    read_bytes(s, 8, 1);
    printf("probe back " I "\n", avio_seek(s, 4, SEEK_SET));
    read_bytes(s, 8, 1);
    av_freep(&s->buffer);
    avio_context_free(&s);
}

static int marker(void *opaque, const uint8_t *data, int size, enum AVIODataMarkerType kind, int64_t time)
{
    int *calls = opaque;
    printf("marker %d %d " I " %d ", ++*calls, kind, time, size);
    for (int i = 0; i < size; i++) printf("%02x", data[i]);
    putchar('\n');
    return size;
}

static int sink(void *opaque, const uint8_t *data, int len)
{
    int *calls = opaque;
    printf("sink %d %d %02x\n", ++*calls, len, data[0]);
    return *calls == 1 ? 0 : AVERROR(EIO);
}

static void output_callbacks(void)
{
    int calls = 0;
    AVIOContext *s = avio_alloc_context(av_malloc(8), 8, 1, &calls, NULL, NULL, NULL);
    assert(s);
    s->write_data_type = marker;
    avio_write_marker(s, 10, AVIO_DATA_MARKER_HEADER);
    avio_w8(s, 'a');
    avio_write_marker(s, 20, AVIO_DATA_MARKER_HEADER);
    avio_w8(s, 'b');
    avio_write_marker(s, 30, AVIO_DATA_MARKER_SYNC_POINT);
    avio_write(s, (const uint8_t *)"abcdefghij", 10);
    avio_write_marker(s, 40, AVIO_DATA_MARKER_UNKNOWN);
    avio_w8(s, 'x');
    s->ignore_boundary_point = 1;
    avio_write_marker(s, 50, AVIO_DATA_MARKER_BOUNDARY_POINT);
    avio_w8(s, 'y');
    s->min_packet_size = 6;
    avio_write_marker(s, 60, AVIO_DATA_MARKER_FLUSH_POINT);
    avio_w8(s, 'z');
    avio_write_marker(s, 70, AVIO_DATA_MARKER_TRAILER);
    avio_w8(s, '!');
    avio_flush(s);
    state("marker result", s);
    av_freep(&s->buffer);
    avio_context_free(&s);
    calls = 0;
    s = avio_alloc_context(av_malloc(4), 4, 1, &calls, NULL, sink, NULL);
    assert(s);
    avio_write(s, (const uint8_t *)"abcdefghi", 9);
    avio_flush(s);
    state("sink result", s);
    av_freep(&s->buffer);
    avio_context_free(&s);
}

static void more_probes(void)
{
    uint8_t head[64 + AVPROBE_PADDING_SIZE] = {0};
    const char *names[] = { "x.mp4", "x.wav", "x.mp3", "x.mkv", "x.ts", "x.unknown" };
    const char *types[] = { "video/mp4", "audio/x-wav", "audio/mpeg", "video/x-matroska",
                            "video/mp2t", "application/octet-stream" };
    for (int i = 0; i < 6; i++) {
        for (int mode = 0; mode < 3; mode++) {
            AVProbeData pd = { .filename=mode == 2 ? "" : names[i], .buf=head, .buf_size=64,
                               .mime_type=mode == 0 ? NULL : types[i] };
            int score = 0;
            const AVInputFormat *fmt = av_probe_input_format3(&pd, 1, &score);
            printf("hint %s %d %d %s\n", names[i], mode, score, fmt ? fmt->name : "-");
        }
    }
}

static void large_dynamic(void)
{
    AVIOContext *io;
    uint8_t bytes[2500];
    for (int i = 0; i < 2500; i++) bytes[i] = (uint8_t)i;
    assert(avio_open_dyn_buf(&io) == 0);
    avio_write(io, bytes, 2500);
    state("large", io);
    uint8_t *data = NULL;
    assert(avio_get_dyn_buf(io, &data) == 2500 && !memcmp(bytes, data, 2500));
    state("peek", io);
    assert(avio_seek(io, 100, SEEK_SET) == 100);
    avio_wb16(io, 0xaabb);
    avio_flush(io);
    state("overwrite", io);
    int64_t size = avio_size(io);
    printf("large size " I "\n", size);
    assert(avio_seek(io, 2500, SEEK_SET) == 2500);
    assert(avio_close_dyn_buf(io, &data) == 2500);
    assert(data[100] == 0xaa && data[101] == 0xbb);
    av_free(data);
    assert(avio_get_dyn_buf(NULL, &data) == 0 && !data);
    assert(avio_close_dyn_buf(NULL, &data) == 0 && !data);
}

int main(int argc, char **argv)
{
    assert(argc == 2);
    av_log_set_level(AV_LOG_ERROR);
    setbuf(stdout, NULL);
    printf("protocol %s %s %d\n", avio_find_protocol_name(argv[1]), avio_find_protocol_name("file:sample"),
           avio_protocol_get_class("file") != NULL);
    for (int i = 0; i < 2; i++) {
        void *state = NULL;
        const char *name;
        int file = 0;
        while ((name = avio_enum_protocols(&state, i))) file |= !strcmp(name, "file");
        assert(file);
    }
    probe(argv[1]);
    files();
    callbacks();
    seekable();
    memory();
    output_callbacks();
    more_probes();
    large_dynamic();
    return 0;
}

// 按同一份原版头文件分别链接两套库，验证 AAC 直写 WAV 时的块长度、定位回填和包体。
#define _DARWIN_C_SOURCE
#define _DEFAULT_SOURCE
#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/intreadwrite.h>

static uint32_t checksum(const uint8_t *data, size_t n)
{
    uint32_t hash = 0;
    for (size_t i = 0; i < n; ++i) hash = 31 * hash + data[i];
    return hash;
}

static void inspect(const uint8_t *data, size_t len, const uint8_t *body, size_t total, int pcm)
{
    assert(len >= 44 && !memcmp(data, "RIFF", 4) && !memcmp(data + 8, "WAVE", 4));
    assert(AV_RL32(data + 4) == len - 8);
    int format = 0, fact = 0, payload = 0;
    for (size_t offset = 12; offset + 8 <= len; ) {
        const uint8_t *chunk = data + offset;
        uint32_t size = AV_RL32(chunk + 4);
        offset += 8;
        assert(size <= len - offset);
        if (!memcmp(chunk, "fmt ", 4)) {
            assert(!format++ && size >= 16);
            assert(pcm ? AV_RL16(chunk + 8) == 1 : AV_RL16(chunk + 8) != 1);
        } else if (!memcmp(chunk, "fact", 4)) {
            assert(!fact++ && size == 4);
            if (!pcm) printf(" fact=%" PRIu32, AV_RL32(chunk + 8));
        } else if (!memcmp(chunk, "data", 4)) {
            assert(!payload++ && size == total);
            assert(!memcmp(chunk + 8, body, total));
            if (size & 1) assert(offset + size < len && data[offset + size] == 0);
        }
        offset += size + (size & 1);
    }
    assert(format && payload && (pcm || fact));
    if (!pcm) printf(" bytes=%zu riff=%08" PRIx32, len, checksum(data, len));
    printf(" body=%zu:%08" PRIx32 "\n", total, checksum(body, total));
}

static void roundtrip(const char *path, int file, int limit, int variant)
{
    int pcm = variant == 3;
    AVFormatContext *in = NULL, *out = NULL;
    assert(avformat_open_input(&in, path, NULL, NULL) == 0);
    assert(avformat_find_stream_info(in, NULL) >= 0);
    int index = av_find_best_stream(in, AVMEDIA_TYPE_AUDIO, -1, -1, NULL, 0);
    assert(index >= 0 && in->streams[index]->codecpar->codec_id == AV_CODEC_ID_AAC);
    assert(avformat_alloc_output_context2(&out, NULL, "wav", NULL) == 0);
    AVStream *s = avformat_new_stream(out, NULL);
    assert(s);
    AVCodecParameters *par = s->codecpar;
    if (pcm) {
        par->codec_id = AV_CODEC_ID_PCM_S16LE;
        par->codec_type = AVMEDIA_TYPE_AUDIO;
        par->format = AV_SAMPLE_FMT_S16;
        par->sample_rate = 8000;
        av_channel_layout_default(&par->ch_layout, 1);
    } else {
        assert(avcodec_parameters_copy(par, in->streams[index]->codecpar) == 0);
        par->codec_tag = 0;
        if (variant == 1) {
            out->flags |= AVFMT_FLAG_BITEXACT;
            par->codec_tag = 0x1610;
        } else if (variant == 2) {
            assert(av_dict_set(&out->metadata, "title", "音乐", 0) == 0);
            assert(av_dict_set(&out->metadata, "artist", "A", 0) == 0);
        }
    }
    assert(avformat_query_codec(out->oformat, par->codec_id, FF_COMPLIANCE_NORMAL) == 1);
    s->time_base = (AVRational){1, par->sample_rate};
    char dir[] = "./wave-test-XXXXXX", output[80];
    if (file) {
        assert(mkdtemp(dir));
        snprintf(output, sizeof(output), "%s/out.wav", dir);
        assert(avio_open(&out->pb, output, AVIO_FLAG_WRITE) == 0);
    } else {
        assert(avio_open_dyn_buf(&out->pb) == 0);
    }
    assert(avformat_write_header(out, NULL) >= 0);
    printf("wave %d %d %d", file, limit, variant);
    if (!pcm) printf(" tag=%x tb=%d/%d wrap=%d", par->codec_tag, s->time_base.num, s->time_base.den, s->pts_wrap_bits);
    AVPacket *p = av_packet_alloc();
    uint8_t body[65536] = {0};
    size_t total = 0;
    assert(p);
    for (int count = 0; count < limit; ) {
        if (pcm) {
            assert(!av_new_packet(p, 20));
            for (int i = 0; i < 20; ++i) p->data[i] = (uint8_t)(i + count);
            p->pts = p->dts = 10 * count;
            p->duration = 10;
        } else {
            int r = av_read_frame(in, p);
            if (r == AVERROR_EOF) break;
            assert(r == 0);
            if (p->stream_index != index) {
                av_packet_unref(p);
                continue;
            }
            av_packet_rescale_ts(p, in->streams[index]->time_base, s->time_base);
        }
        p->stream_index = 0;
        assert(p->size > 0 && total + p->size <= sizeof(body));
        memcpy(body + total, p->data, p->size);
        total += p->size;
        if (file) assert(av_interleaved_write_frame(out, p) == 0 && !p->data);
        else assert(av_write_frame(out, p) == 0 && p->data);
        av_packet_unref(p);
        ++count;
    }
    av_packet_free(&p);
    assert(av_write_trailer(out) == 0);
    uint8_t *data = NULL;
    int len;
    if (file) {
        assert(avio_closep(&out->pb) == 0);
        FILE *fp = fopen(output, "rb");
        assert(fp && !fseek(fp, 0, SEEK_END));
        len = (int)ftell(fp);
        assert(len > 0 && len < 100000);
        data = av_malloc(len);
        assert(data && !fseek(fp, 0, SEEK_SET) && fread(data, 1, len, fp) == (size_t)len);
        assert(!fclose(fp) && !unlink(output) && !rmdir(dir));
    } else {
        len = avio_close_dyn_buf(out->pb, &data);
        out->pb = NULL;
    }
    assert(len > 0 && data);
    inspect(data, len, body, total, pcm);
    av_free(data);
    avformat_free_context(out);
    avformat_close_input(&in);
}

/* 仅检查头部，不给改变采样率后的轨道塞入与配置不符的音频包。 */
static void header(int channels, int rate, int asc, unsigned tag)
{
    AVFormatContext *out = NULL;
    assert(!avformat_alloc_output_context2(&out, NULL, "wav", NULL));
    AVStream *s = avformat_new_stream(out, NULL);
    assert(s);
    AVCodecParameters *p = s->codecpar;
    p->codec_id = AV_CODEC_ID_AAC;
    p->codec_type = AVMEDIA_TYPE_AUDIO;
    p->sample_rate = rate;
    p->bit_rate = 128000;
    p->codec_tag = tag;
    av_channel_layout_default(&p->ch_layout, channels);
    if (asc) {
        p->extradata_size = 2;
        p->extradata = av_mallocz(2 + AV_INPUT_BUFFER_PADDING_SIZE);
        assert(p->extradata);
        int freq = rate == 96000 ? 0 : 3;
        AV_WB16(p->extradata, 2 << 11 | freq << 7 | channels << 3);
    }
    assert(!avio_open_dyn_buf(&out->pb));
    int ret = avformat_write_header(out, NULL);
    printf("header %d %d %d %04x %d", channels, rate, asc, tag, ret);
    if (!asc && tag == 0xff) assert(ret == AVERROR(ENOSYS));
    else assert(ret >= 0 && !av_write_trailer(out));
    uint8_t *data = NULL;
    int n = avio_close_dyn_buf(out->pb, &data);
    out->pb = NULL;
    if (ret >= 0) {
        assert(n > 44 && data);
        printf(" %d %08" PRIx32, n, checksum(data, n));
    }
    putchar('\n');
    av_free(data);
    avformat_free_context(out);
}

typedef struct {
    uint8_t data[4096];
    int len;
} Stream;

static int append(void *user, const uint8_t *data, int size)
{
    Stream *dst = user;
    assert(size >= 0 && size <= (int)sizeof(dst->data) - dst->len);
    memcpy(dst->data + dst->len, data, size);
    dst->len += size;
    return size;
}

static void nonseekable(const char *path)
{
    AVFormatContext *in = NULL, *out = NULL;
    AVPacket *pkt = av_packet_alloc();
    assert(pkt && !avformat_open_input(&in, path, NULL, NULL));
    assert(avformat_find_stream_info(in, NULL) >= 0);
    int idx = av_find_best_stream(in, AVMEDIA_TYPE_AUDIO, -1, -1, NULL, 0);
    assert(idx >= 0 && !avformat_alloc_output_context2(&out, NULL, "wav", NULL));
    AVStream *s = avformat_new_stream(out, NULL);
    assert(s && !avcodec_parameters_copy(s->codecpar, in->streams[idx]->codecpar));
    s->codecpar->codec_tag = 0;
    Stream dst = {0};
    out->pb = avio_alloc_context(av_malloc(256), 256, 1, &dst, NULL, append, NULL);
    assert(out->pb && avformat_write_header(out, NULL) >= 0);
    while (av_read_frame(in, pkt) >= 0 && pkt->stream_index != idx) av_packet_unref(pkt);
    assert(pkt->size > 0 && pkt->stream_index == idx);
    pkt->stream_index = 0;
    assert(!av_write_frame(out, pkt) && !av_write_trailer(out));
    avio_flush(out->pb);
    assert(dst.len >= pkt->size + 44 && AV_RL32(dst.data + 4) == UINT32_MAX);
    assert(!memcmp(dst.data + dst.len - pkt->size, pkt->data, pkt->size));
    printf("stream %d %08" PRIx32 "\n", dst.len, checksum(dst.data, dst.len));
    av_freep(&out->pb->buffer);
    avio_context_free(&out->pb);
    av_packet_free(&pkt);
    avformat_free_context(out);
    avformat_close_input(&in);
}

int main(int argc, char **argv)
{
    assert(argc == 2);
    av_log_set_level(AV_LOG_QUIET);
    setbuf(stdout, NULL);
    for (int file = 0; file < 2; file++) {
        roundtrip(argv[1], file, 0, 0);
        roundtrip(argv[1], file, 1, 0);
        roundtrip(argv[1], file, 2, 0);
        roundtrip(argv[1], file, 1000, 0);
        roundtrip(argv[1], file, 4, 1);
        roundtrip(argv[1], file, 7, 2);
        roundtrip(argv[1], file, 3, 3);
    }
    nonseekable(argv[1]);
    header(2, 48000, 0, 0xff);
    header(2, 48000, 0, 0x1610);
    header(2, 96000, 1, 0xff);
    header(6, 48000, 1, 0xff);
    return 0;
}

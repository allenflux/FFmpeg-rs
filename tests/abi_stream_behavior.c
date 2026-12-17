/* 比较文件、流级元数据及索引，读取后再次查看新增包事件。 */
#include <assert.h>
#include <inttypes.h>
#include <stdio.h>
#include <libavformat/avformat.h>

static void tags(const AVDictionary *d)
{
    const AVDictionaryEntry *e = NULL;
    while ((e = av_dict_iterate(d, e)))
        printf("tag %s=%s\n", e->key, e->value);
}

int main(int argc, char **argv)
{
    assert(argc == 2);
    AVFormatContext *c = NULL;
    AVPacket *pkt = av_packet_alloc();
    assert(pkt && avformat_open_input(&c, argv[1], NULL, NULL) == 0);
    int ret = avformat_find_stream_info(c, NULL);
    assert(ret >= 0);
    printf("info %d %d %u %u %u %d\n", ret, c->probe_score, c->nb_streams,
           c->nb_chapters, c->nb_programs, c->event_flags);
    tags(c->metadata);
    for (unsigned i = 0; i < c->nb_streams; i++) {
        AVStream *s = c->streams[i];
        int count = avformat_index_get_entries_count(s);
        printf("stream %d %d %d %d\n", s->index, s->event_flags, s->discard, count);
        tags(s->metadata);
        for (int n = 0; n < count; n++) {
            const AVIndexEntry *e = avformat_index_get_entry(s, n);
            assert(e);
            printf("index %d %" PRId64 " %" PRId64 " %d %d %d\n",
                   n, e->pos, e->timestamp, e->size, e->flags, e->min_distance);
        }
        s->event_flags = 0;
    }
    for (int n = 0; n < 4; n++) {
        assert(av_read_frame(c, pkt) == 0);
        AVStream *s = c->streams[pkt->stream_index];
        printf("event %d %d\n", pkt->stream_index, s->event_flags);
        s->event_flags = 0;
        av_packet_unref(pkt);
    }
    av_packet_free(&pkt);
    avformat_close_input(&c);
    return 0;
}

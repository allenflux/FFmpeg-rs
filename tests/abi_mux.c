/* 原版与 Rust 版共用。读取本地 MP4，封装至内存后从自定义 AVIO 再打开。 */
#include <libavformat/avformat.h>
#include <libavcodec/avcodec.h>
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

_Static_assert(sizeof(AVIOContext)==208 && offsetof(AVIOContext,bytes_written)==200,"AVIOContext");
_Static_assert(offsetof(AVFormatContext,metadata)==192 && offsetof(AVFormatContext,flags)==128,"AVFormatContext");

typedef struct Data {
    uint8_t *data;
    int64_t pos, size;
} Data;
static int read_data(void *opaque, uint8_t *buf, int n) {
    Data *d = opaque;
    if (d->pos >= d->size) return AVERROR_EOF;
    if (n > d->size - d->pos) n = d->size - d->pos;
    if (n > 251) n = 251;
    memcpy(buf, d->data + d->pos, n);
    d->pos += n;
    return n;
}
static int64_t seek_data(void *opaque, int64_t n, int whence) {
    Data *d = opaque;
    if (whence == AVSEEK_SIZE) return d->size;
    if (whence == SEEK_CUR) n += d->pos;
    else if (whence == SEEK_END) n += d->size;
    if (n < 0 || n > d->size) return AVERROR(EINVAL);
    return d->pos = n;
}
int main(int argc, char **argv) {
    assert(argc == 2 || (argc == 3 && !strcmp(argv[2], "--small-pipe")));
    AVFormatContext *in = NULL, *out = NULL;
    assert(avformat_open_input(&in, argv[1], NULL, NULL) == 0);
    assert(avformat_find_stream_info(in, NULL) >= 0 && in->nb_streams == 2);
    assert(in->pb && avio_size(in->pb)>0);
    assert(avformat_alloc_output_context2(&out, NULL, "mp4", NULL)==0);
    AVPacket *pkt=av_packet_alloc();
    assert(pkt && out && out->oformat);
    for (int i=0;i<2;i++) {
        AVStream *st=avformat_new_stream(out,NULL);
        assert(st && avcodec_parameters_copy(st->codecpar,in->streams[i]->codecpar)==0);
        st->codecpar->codec_tag=0;
        st->time_base=in->streams[i]->time_base;
    }
    assert(avio_open_dyn_buf(&out->pb)==0);
    assert(av_dict_set(&out->metadata,"title","Rust",0)==0);
    assert(avformat_write_header(out,NULL)>=0);
    int count=0;
    while(av_read_frame(in,pkt)>=0){
        int i=pkt->stream_index;
        av_packet_rescale_ts(pkt,in->streams[i]->time_base,out->streams[i]->time_base);
        pkt->pos=-1;
        assert(av_interleaved_write_frame(out,pkt)==0);
        assert(!pkt->data && !pkt->buf);
        ++count;
    }
    assert(count==178 && av_write_trailer(out)==0);
    Data d={0};
    d.size=avio_close_dyn_buf(out->pb,&d.data);
    out->pb=NULL;
    assert(d.size>10000 && d.data && !memcmp(d.data+4,"ftyp",4));
    avformat_free_context(out);
    avformat_close_input(&in);
    for(int i=0;i<2;i++){
        d.pos=0;
        // 尾置 moov 的非 seekable 输入需要保留前面已经读过的 mdat。
        // 双跑时给足回读空间，另由 Rust 专项回归原先仅 4 KiB 的管道场景。
        int capacity = i && argc == 2 ? 131072 : 4096;
        AVIOContext *io=avio_alloc_context(av_malloc(capacity),capacity,0,&d,read_data,NULL,i?NULL:seek_data);
        in=avformat_alloc_context();
        assert(io && in);
        in->pb=io;
        assert(avformat_open_input(&in,NULL,av_find_input_format("mp4"),NULL)==0);
        assert(avformat_find_stream_info(in,NULL)>=0 && in->nb_streams==2);
        assert(in->streams[0]->codecpar->width==160);
        int read=0;
        while(av_read_frame(in,pkt)==0){++read; av_packet_unref(pkt);}
        assert(read==count);
        avformat_close_input(&in);
        av_freep(&io->buffer);
        avio_context_free(&io);
    }
    av_free(d.data);
    av_packet_free(&pkt);
    printf("MP4 memory remux, custom IO: %d packets\n",count);
    return 0;
}

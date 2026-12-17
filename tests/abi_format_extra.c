/* 原工程 9.1.git 头文件编译，同一份程序分别链接原库和 Rust 库。
 * 参数为 tests/fixtures/av.mp4。检查公开结构、回调、附加读和文件位置。 */
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include <libavformat/avformat.h>
#include <libavutil/bprint.h>
#include <libavutil/mem.h>

typedef struct Input {
    uint8_t *p;
    int len;
} Input;
static int read_cb(void *opaque, uint8_t *dest, int size) {
    Input *input = opaque;
    if (!input->len) return AVERROR_EOF;
    if (size > input->len) size = input->len;
    memcpy(dest, input->p, size);
    input->p += size;
    input->len -= size;
    return size;
}
int main(int argc, char **argv) {
    assert(argc == 2);
    char file[64], proto[32], auth[32], host[32], path[64];
    int port;
    av_url_split(proto,32,auth,32,host,32,&port,path,64,"rtsp://a:b@[::1]:554/v?x=3");
    assert(!strcmp(proto,"rtsp") && !strcmp(auth,"a:b") && !strcmp(host,"::1") && port==554 && !strcmp(path,"/v?x=3"));
    assert(av_filename_number_test("part-%03d.ts"));
    assert(av_get_frame_filename2(file,sizeof(file),"part-%03d.ts",15,0)==0 && !strcmp(file,"part-015.ts"));
    assert(!strcmp(av_disposition_to_string(av_disposition_from_string("forced")),"forced"));
    const struct AVCodecTag *tags[] = { avformat_get_mov_video_tags(), NULL };
    unsigned int tag;
    assert(av_codec_get_tag2(tags, AV_CODEC_ID_H264, &tag) && av_codec_get_id(tags,tag)==AV_CODEC_ID_H264);
    AVFormatContext *c = avformat_alloc_context();
    assert(c && c->av_class == avformat_get_class());
    AVStream *v = avformat_new_stream(c,NULL), *a = avformat_new_stream(c,NULL);
    assert(v && a && v->av_class==av_stream_get_class());
    v->codecpar->codec_type=AVMEDIA_TYPE_VIDEO;
    v->codecpar->codec_id=AV_CODEC_ID_H264;
    a->codecpar->codec_type=AVMEDIA_TYPE_AUDIO;
    a->codecpar->codec_id=AV_CODEC_ID_OPUS;
    a->codecpar->sample_rate=48000;
    a->codecpar->ch_layout=(AVChannelLayout)AV_CHANNEL_LAYOUT_STEREO;
    for(int kind=1;kind<=8;kind++){
        AVStreamGroup *g=avformat_stream_group_create(c,kind,NULL);
        assert(g && g->index==(unsigned)(kind-1) && g->type==kind);
        assert(avformat_stream_group_add_stream(g,kind<=2?a:v)==0);
        assert(g->nb_entries==1 && g->entries[0]->stream==(kind<=2?a:v));
    }
    AVProgram *program = av_new_program(c,7);
    assert(program && c->nb_programs==1 && c->programs[0]==program);
    av_program_add_stream_index(c,7,v->index);
    av_program_add_stream_index(c,7,a->index);
    assert(av_find_program_from_stream(c,NULL,1)==program);
    assert(avformat_match_stream_specifier(c,v,"v:0")==1 && avformat_match_stream_specifier(c,a,"p:7:a:0")==1);
    assert(av_add_index_entry(v,440,20,100,0,0)==0);
    assert(av_add_index_entry(v,330,10,99,0,AVINDEX_KEYFRAME)==0);
    assert(av_index_search_timestamp(v,15,AVSEEK_FLAG_BACKWARD)==0);
    const AVIndexEntry *e=avformat_index_get_entry_from_timestamp(v,15,AVSEEK_FLAG_ANY);
    assert(e && e->timestamp==20 && e->size==100 && e->pos==440);
    char sdp[4096];
    c->url=av_strdup("rtp://127.0.0.1:5004");
    assert(av_sdp_create(&c,1,sdp,sizeof(sdp))==0 && strstr(sdp,"m=video 5004 RTP/AVP ") && strstr(sdp,"opus/48000/2"));
    avformat_free_context(c);
    c=NULL;
    AVIOContext *io=NULL;
    assert(avio_open_dyn_buf(&io)==0);
    int le=avio_put_str16le(io,"中𝄞"),be=avio_put_str16be(io,"音乐");
    assert(le==8 && be==6);
    assert(avio_printf(io,"%s-%d","abc",42)==6);
    avio_print_string_array(io,(const char*[]){"1","2",NULL});
    uint8_t *data=NULL;
    int n=avio_close_dyn_buf(io,&data);
    assert(n==22 && !memcmp(data+14,"abc-4212",8));
    Input input = { data,n };
    io=avio_alloc_context(av_malloc(64),64,0,&input,read_cb,NULL,NULL);
    assert(io);
    assert(avio_get_str16le(io,le,file,64)==le && !strcmp(file,"中𝄞"));
    assert(avio_get_str16be(io,be,file,64)==be && !strcmp(file,"音乐"));
    av_freep(&io->buffer);
    avio_context_free(&io);
    av_free(data);
    assert(avio_open(&io,argv[1],AVIO_FLAG_READ)==0);
    const AVInputFormat *fmt=NULL;
    int score=av_probe_input_buffer2(io,&fmt,argv[1],NULL,0,4096);
    assert(score>0 && fmt && avio_tell(io)==0);
    AVPacket *pkt=av_packet_alloc();
    assert(av_get_packet(io,pkt,8)==8 && !memcmp(pkt->data+4,"ftyp",4));
    assert(av_append_packet(io,pkt,24)==24 && pkt->size==32);
    FILE *dump=tmpfile();
    assert(dump);
    av_hex_dump(dump,pkt->data,pkt->size);
    assert(ftell(dump)>48);
    fclose(dump);
    av_packet_free(&pkt);
    avio_closep(&io);
    assert(avformat_open_input(&c,argv[1],NULL,NULL)==0);
    v=c->streams[0];
    int count=avformat_index_get_entries_count(v);
    assert(count>0 && avformat_index_get_entry(v,0));
    AVBPrint text;
    av_bprint_init(&text,0,AV_BPRINT_SIZE_AUTOMATIC);
    assert(av_mime_codec_str(v->codecpar,v->avg_frame_rate,&text)>=0);
    assert(strstr(text.str,"avc1."));
    printf("format ABI ok, score=%d index=%d mime=%s\n",score,count,text.str);
    av_bprint_finalize(&text,NULL);
    avformat_close_input(&c);
}

// 检查节目表复制、嵌套流组、帧附加参数与输入控制回调。
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include <libavformat/avformat.h>
#include <libavutil/cpu.h>
#include <libavutil/film_grain_params.h>

static void programs(void) {
    AVFormatContext *a = avformat_alloc_context(), *b = avformat_alloc_context();
    assert(a && b);
    for (int i=0; i<3; i++) {
        AVStream *s = avformat_new_stream(a, NULL);
        AVStream *d = avformat_new_stream(b, NULL);
        assert(s && d);
        s->id = i+10;
        d->id = 12-i;
    }
    AVProgram *p = av_new_program(a, 7);
    assert(p && !av_dict_set(&p->metadata, "service_name", "channel", 0));
    p->program_num = 15;
    p->pmt_pid = 0x1000;
    p->pcr_pid = 0x101;
    assert(!av_program_add_stream_index2(a, 7, 0));
    assert(!av_program_add_stream_index2(a, 7, 0));
    assert(!av_program_add_stream_index2(a, 7, 1));
    assert(p->nb_stream_indexes == 2);
    assert(!av_program_copy(b,a,7,0));
    AVProgram *q = b->programs[0];
    assert(q && q != p && q->nb_stream_indexes == 2);
    assert(q->stream_index[0]==1 && q->stream_index[1]==2);
    assert(q->program_num==15 && q->pmt_pid==0x1000 && q->pcr_pid==0x101);
    assert(q->metadata && q->metadata != p->metadata);
    assert(av_program_copy(b,a,7,AVFMT_PROGCOPY_MATCH_BY_ID)==AVERROR(EEXIST));
    assert(!av_program_copy(b,a,7,AVFMT_PROGCOPY_MATCH_BY_INDEX|AVFMT_PROGCOPY_OVERWRITE));
    assert(q->stream_index[0]==0 && q->stream_index[1]==1);
    assert(av_program_copy(b,a,7,3)==AVERROR(EINVAL));
    assert(av_stream_group_get_class());
    for (int i=1;i<=AV_STREAM_GROUP_PARAMS_ALPHA;++i)
        printf("group %d %s\n",i,avformat_stream_group_name(i));
    AVStreamGroup *g = avformat_stream_group_create(a,AV_STREAM_GROUP_PARAMS_TREF,NULL);
    AVStreamGroup *h = avformat_stream_group_create(a,AV_STREAM_GROUP_PARAMS_TILE_GRID,NULL);
    assert(g && h && !avformat_stream_group_add_stream(h,a->streams[0]));
    assert(!avformat_stream_group_add_stream_group(g,h));
    assert(avformat_stream_group_add_stream_group(g,h)==AVERROR(EEXIST));
    assert(g->nb_entries==1 && g->entries[0]->type==AV_STREAM_GROUP_ENTRY_STREAM_GROUP);
    assert(g->entries[0]->stream_group==h);
    avformat_free_context(a);
    assert(!strcmp(av_dict_get(q->metadata,"service_name",NULL,0)->value,"channel"));
    avformat_free_context(b);
}

static void grain(void) {
    AVFrame *f = av_frame_alloc();
    assert(f);
    f->format = AV_PIX_FMT_YUV420P;
    f->width = 640;
    f->height = 360;
    assert(!av_film_grain_params_select(f));
    AVFilmGrainParams *p = av_film_grain_params_create_side_data(f);
    assert(p);
    p->type = AV_FILM_GRAIN_PARAMS_AV1;
    p->subsampling_x = p->subsampling_y = 1;
    p->width = 640;
    p->height = 360;
    p->bit_depth_luma = p->bit_depth_chroma = 8;
    assert(av_film_grain_params_select(f)==p);
    p->bit_depth_chroma = 10;
    assert(!av_film_grain_params_select(f));
    av_frame_free(&f);
}

int main(int argc, char **argv) {
    assert(argc==2 && av_cpu_count()>=1);
    av_cpu_force_count(1);
    assert(av_cpu_count()==1);
    av_cpu_force_count(0);
    unsigned flags = 0;
    assert(!av_parse_cpu_caps(&flags,"none") && !flags);
    programs();
    grain();
    AVFormatContext *in = NULL;
    assert(!avformat_open_input(&in,argv[1],NULL,NULL));
    assert(av_read_pause(in)==AVERROR(ENOSYS));
    assert(av_read_play(in)==AVERROR(ENOSYS));
    AVRTSPCommandRequest req = {0};
    void *reply = NULL;
    assert(avformat_send_command(in,AVFORMAT_COMMAND_RTSP_SET_PARAMETER,&req)==AVERROR(ENOSYS));
    assert(avformat_receive_command_reply(in,AVFORMAT_COMMAND_RTSP_SET_PARAMETER,&reply)==AVERROR(ENOSYS));
    assert(!reply);
    avformat_close_input(&in);
    return 0;
}

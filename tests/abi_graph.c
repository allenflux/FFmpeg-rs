/* 同一客户端分别链接原版和 Rust 实现，对比分段构图、动态裁剪、音频拼帧与结束语义。 */
#include <assert.h>
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavutil/opt.h>
#include <libavutil/mem.h>

static AVFilterContext *create(AVFilterGraph *g,const char *name,const char *args){
    AVFilterContext *c=NULL;
    assert(!avfilter_graph_create_filter(&c,avfilter_get_by_name(name),name,args,NULL,g));
    return c;
}
static void segment(void){
    AVFilterGraph *g=avfilter_graph_alloc();
    AVFilterGraphSegment *s=NULL;
    AVFilterInOut *in=NULL,*out=NULL;
    assert(!avfilter_graph_segment_parse(g,"[src]crop@box=4:2:0:0,hflip[dst]",0,&s));
    assert(s && !g->nb_filters && s->nb_chains==1 && s->chains[0]->nb_filters==2);
    AVFilterParams *f=s->chains[0]->filters[0];
    assert(!strcmp(f->filter_name,"crop") && !strcmp(f->instance_name,"box"));
    assert(f->nb_inputs==1 && !strcmp(f->inputs[0]->label,"src"));
    assert(!av_dict_set(&f->opts,"x","2",0));
    assert(!avfilter_graph_segment_create_filters(s,0));
    assert(f->filter && !f->filter_name && !f->instance_name);
    assert(!avfilter_graph_segment_apply_opts(s,0) && !f->opts);
    assert(!avfilter_graph_segment_init(s,0));
    assert(!avfilter_graph_segment_apply(s,0,&in,&out));
    assert(in && !strcmp(in->name,"src") && out && !strcmp(out->name,"dst"));
    AVFilterContext *crop=f->filter;
    avfilter_graph_segment_free(&s);
    assert(!s);
    AVFilterContext *src=create(g,"buffer","video_size=8x4:pix_fmt=0:time_base=1/25");
    AVFilterContext *sink=create(g,"buffersink",NULL);
    assert(!avfilter_link(src,0,in->filter_ctx,in->pad_idx));
    assert(!avfilter_link(out->filter_ctx,out->pad_idx,sink,0));
    avfilter_inout_free(&in);avfilter_inout_free(&out);
    assert(!avfilter_graph_config(g,NULL));
    assert(!av_buffersink_get_hw_frames_ctx(sink));
    assert(!avfilter_link_get_hw_frames_ctx(src->outputs[0]));
    int count=-1;
    assert(!av_buffersink_get_side_data(sink,&count) && count==0);
    char response[128]={0};
    assert(!avfilter_process_command(crop,"ping","",response,sizeof(response),0));
    assert(strstr(response,"pong from:crop"));
    assert(avfilter_graph_send_command(g,"missing","x","0",NULL,0,0)<0);
    assert(!avfilter_graph_queue_command(g,"crop","x","0",0,0.04));
    AVFrame *a=av_frame_alloc(),*b=av_frame_alloc();
    a->width=8;a->height=4;a->format=AV_PIX_FMT_YUV420P;
    assert(!av_frame_get_buffer(a,0));
    for(int y=0;y<4;y++)for(int x=0;x<8;x++)a->data[0][y*a->linesize[0]+x]=y*8+x;
    for(int i=0;i<3;i++){
        a->pts=i;
        if(i==2)assert(!avfilter_graph_send_command(g,"crop","x","4",NULL,0,0));
        assert(!av_buffersrc_write_frame(src,a));
        assert(!av_buffersink_get_frame(sink,b));
        assert(b->width==4 && b->height==2);
        printf("crop[%d]=%d\n",i,b->data[0][0]);
        assert(b->data[0][0]==(i==0?5:i==1?3:7));
        av_frame_unref(b);
    }
    av_frame_free(&a);av_frame_free(&b);avfilter_graph_free(&g);
}
static void audio(void){
    AVFilterGraph *g=avfilter_graph_alloc();
    AVFilterContext *src=create(g,"abuffer","sample_fmt=s16:sample_rate=48000:channel_layout=stereo:time_base=1/48000");
    AVFilterContext *pass=create(g,"anull",NULL),*sink=create(g,"abuffersink",NULL);
    assert(!avfilter_link(src,0,pass,0) && !avfilter_link(pass,0,sink,0));
    assert(!avfilter_graph_config(g,NULL));
    assert(av_buffersink_get_sample_rate(sink)==48000 && av_buffersink_get_channels(sink)==2);
    AVChannelLayout layout={0};
    assert(!av_buffersink_get_ch_layout(sink,&layout) && layout.nb_channels==2);
    av_channel_layout_uninit(&layout);
    AVFrame *a=av_frame_alloc(),*b=av_frame_alloc();
    a->sample_rate=48000;a->ch_layout=(AVChannelLayout)AV_CHANNEL_LAYOUT_STEREO;
    a->nb_samples=4;a->format=AV_SAMPLE_FMT_S16;
    assert(!av_frame_get_buffer(a,0));
    for(int i=0;i<8;i++)((int16_t*)a->data[0])[i]=i;
    a->pts=0;assert(!av_buffersrc_write_frame(src,a));
    assert(av_buffersink_get_samples(sink,b,6)==AVERROR(EAGAIN));
    a->pts=4;assert(!av_buffersrc_write_frame(src,a));
    assert(!av_buffersink_get_samples(sink,b,6) && b->nb_samples==6);
    for(int i=0;i<12;i++)assert(((int16_t*)b->data[0])[i]==i%8);
    av_frame_unref(b);
    assert(!av_buffersrc_close(src,8,0));
    assert(!av_buffersink_get_samples(sink,b,6) && b->nb_samples==2 && b->pts==6);
    printf("audio=%d pts=%lld\n",b->nb_samples,(long long)b->pts);
    av_frame_unref(b);assert(av_buffersink_get_samples(sink,b,6)==AVERROR_EOF);
    av_frame_free(&a);av_frame_free(&b);avfilter_graph_free(&g);
}
int main(void){segment();audio();puts("graph ABI OK");return 0;}

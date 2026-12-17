// SPDX-License-Identifier: LGPL-2.1-or-later
// 使用原 9.1.git 头分别链接原库和 Rust 库。测试过滤图的时基、背压及引用生命周期。
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include <libavcodec/bsf.h>
#include <libavcodec/avcodec.h>

_Static_assert(sizeof(AVBitStreamFilterContext)==88&&sizeof(AVBitStreamFilterGraph)==24,"graph");

int main(void) {
    AVBitStreamFilterGraph *g=av_bsf_graph_alloc();
    AVBitStreamFilterContext *src=NULL, *sink=NULL, *pass=NULL;
    assert(g);
    assert(!av_bsf_graph_alloc_filter(&src,av_bsf_get_by_name("source"),"in",g));
    assert(!av_bsf_graph_alloc_filter(&pass,av_bsf_get_by_name("null"),"pass",g));
    assert(!av_bsf_graph_create_filter(&sink,av_bsf_get_by_name("sink"),"out",NULL,g));
    assert(g->nb_filters==3 && g->filters[0]==src && pass->graph==g);
    assert(av_bsf_graph_get_filter(g,"pass")==pass);
    assert(!strcmp(av_bsf_pad_get_name(src->output_pads,0),"default"));
    assert(!av_bsf_pad_get_codec_ids(src->output_pads,0));
    AVCodecParameters *par=avcodec_parameters_alloc();
    par->codec_id=AV_CODEC_ID_H264;
    par->codec_type=AVMEDIA_TYPE_VIDEO;
    par->width=352;
    par->height=288;
    assert(!av_bsf_source_parameters_set(src,par));
    avcodec_parameters_free(&par);
    assert(!av_bsf_init_str(src,"time_base=1/90000"));
    assert(!av_bsf_init_dict(pass,NULL));
    assert(!av_bsf_link(src,0,pass,0));
    assert(!av_bsf_link(pass,0,sink,0));
    assert(!av_bsf_graph_config(g,NULL));
    assert(av_bsf_sink_get_time_base(sink).den==90000);
    assert(av_bsf_sink_get_parameters(sink)->width==352);
    AVPacket *p=av_packet_alloc(),*out=av_packet_alloc();
    assert(p&&out);
    assert(av_bsf_sink_get_packet(sink,out,AV_BSF_SINK_FLAG_NO_REQUEST)==AVERROR(EAGAIN));
    assert(av_bsf_graph_source_needs_input(g)==0);
    assert(!av_new_packet(p,32));
    p->data[0]=82;
    p->pts=900;
    assert(!av_bsf_source_add_packet(src,p,AV_BSF_SOURCE_FLAG_KEEP_REF));
    assert(p->data[0]==82);
    av_packet_unref(p);
    assert(!av_bsf_sink_get_packet(sink,out,AV_BSF_SINK_FLAG_PEEK));
    assert(out->pts==900&&out->data[0]==82);
    av_packet_unref(out);
    assert(!av_bsf_sink_get_packet(sink,out,0));
    assert(out->pts==900&&out->data[0]==82);
    av_packet_unref(out);
    assert(!av_bsf_source_close(src,1000,0));
    assert(av_bsf_source_get_status(src)==AVERROR(EOF));
    assert(av_bsf_sink_get_packet(sink,out,0)==AVERROR_EOF);
    av_packet_free(&out);
    av_packet_free(&p);
    av_bsf_graph_free(&g);
    assert(!g);
    puts("bsf graph ok");
    return 0;
}

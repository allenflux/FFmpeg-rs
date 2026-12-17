// SPDX-License-Identifier: LGPL-2.1-or-later
// 使用原 9.1.git 头校验字幕布局、时间基、解码后所有权、重新编码和清理。
#include <assert.h>
#include <string.h>
#include <stdio.h>
#include <libavcodec/avcodec.h>
_Static_assert(sizeof(AVSubtitleRect)==96&&sizeof(AVSubtitle)==32,"sub");
_Static_assert(offsetof(AVCodecContext,subtitle_header)==752&&offsetof(AVCodecContext,subtitle_header_size)==748,"header");
int main(void){
    const char *names[]={"subrip","webvtt","text","ass"};
    for(int j=0;j<4;j++){
        const AVCodec *dec=avcodec_find_decoder_by_name(names[j]),*enc=avcodec_find_encoder_by_name(names[j]);
        assert(dec&&enc&&av_codec_is_decoder(dec)&&av_codec_is_encoder(enc));
        AVCodecContext *c=avcodec_alloc_context3(dec), *e=avcodec_alloc_context3(enc);
        c->pkt_timebase=(AVRational){1,90000};
        e->time_base=(AVRational){1,1000};
        assert(!avcodec_open2(c,dec,NULL));
        AVPacket *p=av_packet_alloc();
        const char *msg=j==3?"0,0,Default,,0,0,0,,Hello\\Nworld":"Hello\nworld";
        assert(!av_new_packet(p,strlen(msg)));
        memcpy(p->data,msg,p->size);
        p->pts=45000;
        p->duration=90000;
        AVSubtitle s;
        int got=0;
        int r=avcodec_decode_subtitle2(c,&s,&got,p);
        assert(r==p->size&&got&&s.num_rects==1);
        printf("%s: %d %d %lld %d %d %s\n",names[j],r,s.format,(long long)s.pts,s.end_display_time,s.rects[0]->type,s.rects[0]->ass);
        av_packet_free(&p);
        if(c->subtitle_header_size>0){
            e->subtitle_header=av_memdup(c->subtitle_header,c->subtitle_header_size+1);
            e->subtitle_header_size=c->subtitle_header_size;
        }
        assert(!avcodec_open2(e,enc,NULL));
        unsigned char out[512]={0};
        int n=avcodec_encode_subtitle(e,out,sizeof out,&s);
        assert(n>0);
        printf("encoded %d %.*s\n",n,n,out);
        avsubtitle_free(&s);
        assert(!s.num_rects&&!s.rects);
        avcodec_free_context(&c);
        avcodec_free_context(&e);
    }
}

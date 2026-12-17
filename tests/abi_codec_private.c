// SPDX-License-Identifier: LGPL-2.1-or-later
// 对照内部头时定义 FFMPEG_PRIVATE_HEADERS，附加 -I target/native 和原源码根目录。
// 常规构建只用安装目录的公开头，按 9.1.git 布局声明内部接口。
#include <assert.h>
#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#ifdef FFMPEG_PRIVATE_HEADERS
#include "config.h"
#include "libavcodec/ac3_parser_internal.h"
#include "libavcodec/adts_header.h"
#include "libavcodec/dca.h"
#include "libavcodec/elbg.h"
#include "libavcodec/fits.h"
#include "libavcodec/mpeg4audio.h"
#include "libavcodec/mpegaudiodecheader.h"
#include "libavcodec/tak.h"
#include "libavcodec/xiph.h"
#endif
#include <libavutil/lfg.h>
#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#ifndef FFMPEG_PRIVATE_HEADERS
typedef struct AC3HeaderInfo { uint16_t sync_word,crc1; uint8_t sr_code,bitstream_id,bitstream_mode,channel_mode,lfe_on,frame_type; int substreamid,center,surround; uint8_t map_present; uint16_t map; int num_blocks,dolby; uint8_t shift; uint16_t sample_rate; uint32_t bit_rate; uint8_t channels; uint16_t frame_size; uint64_t channel_layout; uint8_t tail[16]; } AC3HeaderInfo;
typedef struct AACADTSHeaderInfo {uint32_t sample_rate,samples,bit_rate; uint8_t fields[5];uint32_t frame_length;} AACADTSHeaderInfo;
typedef struct DCACoreFrameHeader {uint8_t normal_frame,deficit_samples,crc_present,npcmblocks;uint16_t frame_size;uint8_t audio_mode,sr_code,br_code,flags[16];} DCACoreFrameHeader;
typedef struct MPADecodeHeader {int frame_size,error_protection,layer,sample_rate,sample_rate_index,bit_rate,nb_channels,mode,ext,lsf;} MPADecodeHeader;
typedef struct MPADecodeHeader2 {int frame_size,error_protection,layer,sample_rate,sample_rate_index,bit_rate,nb_channels,mode,ext,lsf,extra[6];} MPADecodeHeader2;
typedef struct MPEG4AudioConfig {int object_type,sampling_index,sample_rate,chan_config,sbr,ext_object_type,ext_sampling_index,ext_sample_rate,ext_chan_config,channels,ps,frame_length_short,frame_length;} MPEG4AudioConfig;
typedef struct TAKStreamInfo {int flags,codec,data_type,sample_rate,channels,bps,frame_num,frame_samples,last;uint64_t ch_layout;int64_t samples;} TAKStreamInfo;
typedef struct FITSHeader {int state;unsigned index;int bitpix;int64_t blank;int found,naxis,naxisn[999],pcount,gcount,groups,rgb,image_extension;double bscale,bzero;int fmin;double min;int fmax;double max;} FITSHeader;
struct ELBGContext;
extern int avpriv_elbg_do(struct ELBGContext **,int *,int,int,int *,int,int,int *,AVLFG *,uintptr_t);
extern void avpriv_elbg_free(struct ELBGContext **);
extern int avpriv_fits_header_init(FITSHeader *,int);
extern int avpriv_fits_header_parse_line(void *,FITSHeader *,const uint8_t *,AVDictionary ***);
extern int avpriv_ac3_parse_header(AC3HeaderInfo **,const uint8_t *,size_t);
extern int avpriv_adts_header_parse(AACADTSHeaderInfo **,const uint8_t *,size_t);
extern int avpriv_dca_convert_bitstream(const uint8_t *,int,uint8_t *,int);
extern int avpriv_dca_parse_core_frame_header(DCACoreFrameHeader *,const uint8_t *,int);
extern int avpriv_mpegaudio_decode_header(MPADecodeHeader *,uint32_t);
extern int avpriv_mpegaudio_decode_header2(MPADecodeHeader2 **,uint32_t);
extern int avpriv_mpeg4audio_get_config2(MPEG4AudioConfig *,const uint8_t *,int,int,void *);
extern int avpriv_tak_parse_streaminfo(TAKStreamInfo *,const uint8_t *,int);
extern int avpriv_split_xiph_headers(const uint8_t *,int,int,const uint8_t **,int *);
#endif
extern int avpriv_codec_get_cap_skip_frame_fill_param(const AVCodec *);
extern int avpriv_h264_has_num_reorder_frames(AVCodecContext *);
extern int avpriv_parser_full_picture(const AVCodecParserContext *);
extern const uint8_t *avpriv_find_start_code(const uint8_t *,const uint8_t *,uint32_t *);

static void check_headers(void){
    _Static_assert(sizeof(AC3HeaderInfo)==72&&sizeof(AACADTSHeaderInfo)==24&&sizeof(DCACoreFrameHeader)==26,"AC3 and DTS");
    _Static_assert(sizeof(MPADecodeHeader)==40&&sizeof(MPADecodeHeader2)==64&&sizeof(MPEG4AudioConfig)==52&&sizeof(TAKStreamInfo)==56,"audio");
    uint8_t ac3[128]={11,119,0,0,0,8<<3,0x40};
    AC3HeaderInfo *h=NULL;
    for(int mode=0;mode<8;mode++){
        ac3[6]=mode<<5;
        int bits=avpriv_ac3_parse_header(&h,ac3,32);
        assert(bits>0&&h->bitstream_id==8&&h->frame_size==128);
        printf("ac3 %d %d %d %d %llu\n",bits,h->sample_rate,h->bit_rate,h->channels,(unsigned long long)h->channel_layout);
    }
    ac3[3]=63;ac3[4]=0x34;ac3[5]=16<<3;ac3[6]=0;
    int bits=avpriv_ac3_parse_header(&h,ac3,32);
    assert(bits>0&&h->bitstream_id==16&&h->frame_size==128);
    printf("ec3 %d %d %d %d %llu\n",bits,h->sample_rate,h->bit_rate,h->channels,(unsigned long long)h->channel_layout);
    av_free(h);
    uint8_t adts[128]={0xff,0xf1,0x50,0x80,0x04,0x1f,0xfc};
    AACADTSHeaderInfo *a=NULL;
    assert(!avpriv_adts_header_parse(&a,adts,7)&&a->frame_length==32&&a->samples==1024&&a->sample_rate==44100);
    av_free(a);
    uint8_t asc[128]={0x12,0x10};
    MPEG4AudioConfig cfg={0};
    assert(avpriv_mpeg4audio_get_config2(&cfg,asc,2,1,NULL)==13&&cfg.channels==2&&cfg.frame_length==1024&&cfg.sample_rate==44100);
    MPADecodeHeader mp={0};
    MPADecodeHeader2 *mp2=NULL;
    for(unsigned v=0;v<4;v++)for(unsigned layer=1;layer<=3;layer++)for(unsigned rate=0;rate<15;rate++){
        unsigned head=0xffe00000|(v<<19)|(layer<<17)|(rate<<12);
        int r=avpriv_mpegaudio_decode_header(&mp,head);
        assert(r==avpriv_mpegaudio_decode_header2(&mp2,head));
        if(r>=0){
            assert(!memcmp(&mp,mp2,sizeof mp));
            assert(mp.sample_rate>0&&mp.frame_size>=0);
        }
    }
    av_free(mp2);
    uint8_t raw[128]={0x7f,0xfe,0x80,1,0xfc,0x3c,0x3f,0xf0,0xb5,0x40};
    uint8_t out[128]={0};
    DCACoreFrameHeader d={0};
    assert(!avpriv_dca_parse_core_frame_header(&d,raw,16));
    assert(d.frame_size==1024&&d.sr_code==13&&d.npcmblocks==16);
    for(int i=0;i<16;i+=2){uint8_t t=raw[i];raw[i]=raw[i+1];raw[i+1]=t;}
    assert(avpriv_dca_convert_bitstream(raw,16,out,sizeof out)==16&&out[0]==0x7f&&out[1]==0xfe);
    uint8_t tak[128]={2};
    TAKStreamInfo stream={0};
    assert(!avpriv_tak_parse_streaminfo(&stream,tak,16)&&stream.sample_rate==6000&&stream.frame_samples==562);
    uint8_t xiph[]={2,1,1,3,4,5};
    const uint8_t *parts[3];
    int counts[3];
    assert(!avpriv_split_xiph_headers(xiph,sizeof xiph,30,parts,counts)&&counts[2]==1&&*parts[1]==4);
}
static void check_fits(void){
    FITSHeader fits={0};
    assert(!avpriv_fits_header_init(&fits,0));
    const char *cards[]={"SIMPLE  = T","BITPIX  = 16","NAXIS   = 2","NAXIS1  = 800","NAXIS2  = 600","BSCALE  = 0.25","END"};
    AVDictionary *d=NULL,**pd=&d;
    for(int i=0;i<7;i++){
        uint8_t record[80];memset(record,' ',80);memcpy(record,cards[i],strlen(cards[i]));
        assert(avpriv_fits_header_parse_line(NULL,&fits,record,&pd)==(i==6));
    }
    assert(fits.naxisn[1]==600&&fits.bscale==0.25&&av_dict_count(d)==5);
    av_dict_free(&d);
}
static void check_elbg(void){
    struct ELBGContext *ctx=NULL;
    AVLFG state;
    av_lfg_init(&state,7);
    for(int n=8;n<=128;n*=2){
        int p[256],assign[128],book[8];
        for(int i=0;i<2*n;i++)p[i]=(i*i+19*i)%173;
        assert(!avpriv_elbg_do(&ctx,p,2,n,book,4,5,assign,&state,0));
        for(int i=0;i<n;i++)assert(assign[i]>=0&&assign[i]<4);
        for(int j=0;j<8;j++)printf("%d ",book[j]);
        printf("index %d\n",state.index);
    }
    avpriv_elbg_free(&ctx);assert(!ctx);
}
static void check_video(const char *path){
    AVFormatContext *f=NULL;
    assert(!avformat_open_input(&f,path,NULL,NULL)&&avformat_find_stream_info(f,NULL)>=0);
    const AVCodec *d=avcodec_find_decoder(AV_CODEC_ID_H264);
    assert(d&&!avpriv_codec_get_cap_skip_frame_fill_param(d));
    AVCodecParserContext *parser=av_parser_init(d->id);
    assert(parser&&avpriv_parser_full_picture(parser)==-1);
    av_parser_close(parser);
    AVCodecContext *c=avcodec_alloc_context3(d);
    int i=av_find_best_stream(f,AVMEDIA_TYPE_VIDEO,-1,-1,NULL,0);
    assert(i>=0&&!avcodec_parameters_to_context(c,f->streams[i]->codecpar));
    assert(!avcodec_open2(c,d,NULL));
    AVPacket *p=av_packet_alloc();
    while(!av_read_frame(f,p)){
        if(p->stream_index==i){assert(!avcodec_send_packet(c,p));break;}
        av_packet_unref(p);
    }
    printf("reorder %d\n",avpriv_h264_has_num_reorder_frames(c));
    av_packet_free(&p);
    avcodec_free_context(&c);
    avformat_close_input(&f);
    uint32_t state=UINT32_MAX;
    uint8_t sample[]={0x11,0,0,1,0x67,0,0,1,0x68};
    assert(avpriv_find_start_code(sample,sample+sizeof sample,&state)==sample+5&&state==0x167);
}
int main(int argc,char **argv){
    check_headers();check_fits();check_elbg();
    check_video(argc>1?argv[1]:"tests/fixtures/av.mp4");
}

// SPDX-License-Identifier: LGPL-2.1-or-later
// 分别与原库和 Rust 库链接，检查音频头、附加数据、字幕组和字典的公开接口。
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include <libavcodec/avcodec.h>
#include <libavcodec/smpte_436m.h>
#include <libavcodec/adts_parser.h>
#include <libavcodec/ac3_parser.h>
#include <libavcodec/vorbis_parser.h>
static void audio(void) {
    uint8_t a[]={0xff,0xf1,0x50,0x80,0x04,0x1f,0xfc};
    uint32_t samples=0;
    uint8_t frames=0;
    for(int i=0;i<4;++i) {
        a[6]=0xfc+i;
        assert(!av_adts_header_parse(a,&samples,&frames));
        assert(samples==1024*(i+1)&&frames==i+1);
    }
    a[1]=0;
    assert(av_adts_header_parse(a,&samples,&frames)<0);
    uint8_t ac3[32]={11,119,0,0,0,8<<3,0x40};
    uint8_t id=0;
    uint16_t bytes=0;
    for(int i=0;i<38;i++) {
        ac3[4]=i;
        assert(!av_ac3_parse_header(ac3,sizeof ac3,&id,&bytes)&&id==8);
        ac3[4]|=64;
        assert(!av_ac3_parse_header(ac3,sizeof ac3,&id,&bytes)&&id==8);
        ac3[4]=i+128;
        assert(!av_ac3_parse_header(ac3,sizeof ac3,&id,&bytes)&&id==8);
    }
    assert(bytes==3840);
    uint8_t x[3+30+7+23]={2,30,7};
    memcpy(x+3,"\1vorbis",7);
    x[31]=0xa8; x[32]=1;
    memcpy(x+33,"\3vorbis",7);
    memcpy(x+40,"\5vorbis",7);
    x[62]=128;
    AVVorbisParseContext *s=av_vorbis_parse_init(x,sizeof x);
    assert(s);
    int flags=0;
    assert(!av_vorbis_parse_frame_flags(s,x+33,7,&flags)&&flags==VORBIS_FLAG_COMMENT);
    assert(av_vorbis_parse_frame(s,x+3,7)<0);
    av_vorbis_parse_reset(s);
    assert(av_vorbis_parse_frame(s,x+1,4)==128);
    av_vorbis_parse_free(&s);
    assert(!s);
}
static void anc(void) {
    AVSmpte291mAnc8bit a={.did=0x61,.sdid_or_dbn=1,.data_count=12,.payload={0x96,0x69,12,1,0,0,0,0x72,1,4,5,6}};
    uint8_t cc[3];
    assert(av_smpte_291m_anc_8bit_extract_cta_708(&a,cc,NULL)==1&&cc[2]==6);
    av_smpte_291m_anc_8bit_fill_checksum(&a);
    AVSmpte436mCodedAnc b={0},c={0};
    assert(av_smpte_291m_anc_8bit_get_sample_count(&a,4,NULL)==15);
    assert(!av_smpte_291m_anc_8bit_encode(&b,10,1,4,&a,NULL));
    assert(!av_smpte_436m_coded_anc_validate(&b));
    assert(av_smpte_436m_coded_anc_payload_size(4,15)==16);
    uint8_t buf[64];
    int n=av_smpte_436m_anc_encode(buf,sizeof buf,1,&b);
    AVPacket *p=av_packet_alloc();
    assert(!av_smpte_436m_anc_append(p,1,&b));
    assert(n==32&&n==p->size&&!memcmp(p->data,buf,n));
    AVSmpte436mAncIterator it;
    assert(!av_smpte_436m_anc_iter_init(&it,p->data,p->size));
    assert(!av_smpte_436m_anc_iter_next(&it,&c));
    assert(av_smpte_436m_anc_iter_next(&it,&c)==AVERROR_EOF);
    AVSmpte291mAnc8bit copy={0};
    assert(!av_smpte_291m_anc_8bit_decode(&copy,c.payload_sample_coding,c.payload_sample_count,c.payload,NULL));
    assert(copy.checksum==a.checksum);
    av_packet_free(&p);
}
int main(void) {
    /* 这里只核对解析结果与错误码，忽略实例地址和诊断文案。 */
    av_log_set_level(AV_LOG_QUIET);
    audio();
    anc();
    size_t n;
    AVCPBProperties *props=av_cpb_properties_alloc(&n);
    assert(props&&n==sizeof(*props)&&props->vbv_delay==UINT64_MAX);
    av_free(props);
    AVDictionary *d=NULL,*d2=NULL;
    assert(!av_dict_set(&d,"alpha","beta",0));
    uint8_t *p=av_packet_pack_dictionary(d,&n);
    assert(p&&n==11&&!av_packet_unpack_dictionary(p,n,&d2));
    assert(!strcmp(av_dict_get(d2,"alpha",NULL,0)->value,"beta"));
    av_dict_free(&d);
    av_dict_free(&d2);
    av_freep(&p);
    unsigned cap=0;
    av_fast_padded_malloc(&p,&cap,24);
    assert(p&&cap>=24+AV_INPUT_BUFFER_PADDING_SIZE&&!p[0]);
    memset(p,3,24);
    av_fast_padded_malloc(&p,&cap,16);
    assert(p&&p[0]==3&&!p[16]);
    av_fast_padded_mallocz(&p,&cap,16);
    assert(p&&!p[0]);
    av_free(p);
    puts("codec misc ok");
}

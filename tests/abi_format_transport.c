/* 原生私有接口回归。用与原头文件同版的库编译，输入样片可用以下命令生成。
 * ffmpeg -i tests/fixtures/av.mp4 -c copy sample.ts
 * ffmpeg -f lavfi -i color=black:s=720x576:r=25:d=0.08 -f lavfi -i sine=sample_rate=48000:duration=0.08 -ac 2 -c:a pcm_s16le -c:v dvvideo -pix_fmt yuv420p -threads 1 sample.dv
 * 运行方式为 abi_format_transport sample.ts sample.dv */
#include <assert.h>
#include <inttypes.h>
#include <stdio.h>
#include <libavformat/avformat.h>
#include <string.h>
/* 安装头不含私有类型的定义，按原接口只声明不透明指针。 */
typedef struct MpegTSContext MpegTSContext;
typedef struct DVDemuxContext DVDemuxContext;
MpegTSContext *avpriv_mpegts_parse_open(AVFormatContext *);
int avpriv_mpegts_parse_packet(MpegTSContext *, AVPacket *, const uint8_t *, int);
void avpriv_mpegts_parse_close(MpegTSContext *);
DVDemuxContext *avpriv_dv_init_demux(AVFormatContext *);
int avpriv_dv_get_packet(DVDemuxContext *, AVPacket *);
int avpriv_dv_produce_packet(DVDemuxContext *, AVPacket *, uint8_t *, int, int64_t);
#include <libavutil/mem.h>

static uint8_t input[1024*1024+64];
static int load(const char *file){
    FILE *f=fopen(file,"rb");
    assert(f);
    size_t len=fread(input,1,sizeof(input)-64,f);
    assert(feof(f) && len>0);
    fclose(f);
    return (int)len;
}
static unsigned checksum(unsigned start,const AVPacket *p){
    for(int i=0;i<p->size;i++) start=start*31+p->data[i];
    return start;
}
int main(int argc, char **argv) {
    /* check_abi.sh 统一传入 MP4 文件时，直接在内存中构造最小 PES 和 PAL DV25 帧。
     * 传入两个独立样片路径则测试完整真实数据，含 PAT、PMT、连续帧与双声道解交错。 */
    assert(argc==2 || argc==3);
    int len=188;
    if(argc==3) len=load(argv[1]);
    else {
        const uint8_t pes[]={0x47,0x41,0x00,0x10,0,0,1,0xe0,0,178,0x80,0x80,5,0x21,0,1,0,1,0,0,1,0x65};
        memcpy(input,pes,sizeof(pes));
    }
    AVFormatContext *c=avformat_alloc_context();
    c->iformat=av_find_input_format("mpegts");
    MpegTSContext *ts=avpriv_mpegts_parse_open(c);
    AVPacket *p=av_packet_alloc();
    assert(ts && p);
    unsigned hash=0;
    int count=0;
    for(int pos=0;pos<len;){
        int n=avpriv_mpegts_parse_packet(ts,p,input+pos,len-pos);
        if(n<0)break;
        assert(n>0 && p->size>0 && p->pts!=AV_NOPTS_VALUE);
        if(count<2)printf("ts: pid=%d size=%d pts=%" PRId64 " dts=%" PRId64 "\n",c->streams[p->stream_index]->id,p->size,p->pts,p->dts);
        hash=checksum(hash,p);
        count++;
        av_packet_unref(p);
        pos+=n;
    }
    printf("ts: streams=%u count=%d checksum=%08x\n",c->nb_streams,count,hash);
    if(argc==3) assert(c->nb_streams==2 && count>5);
    else assert(c->nb_streams==1 && count==1 && c->streams[0]->id==256 && hash==0x5e233d84);
    avpriv_mpegts_parse_close(ts);
    avformat_free_context(c);
    c=avformat_alloc_context();
    DVDemuxContext *dv=avpriv_dv_init_demux(c);
    assert(dv);
    if(argc==3) len=load(argv[2]);
    else {
        len=288000;
        memset(input,0,sizeof(input));
        for(int i=0;i<24;i++){
            uint8_t *dif=input+i*12000;
            const uint8_t header[]={0x1f,7,0,0xbf,0xf8};
            const uint8_t src[]={0x50,0xd8,0,0xe0,0x80};
            memcpy(dif,header,sizeof(header));
            dif[448]=0x60;
            for(int k=0;k<9;k++){
                int pos=480+k*1280;
                dif[pos]=0x76;
                memcpy(dif+pos+3,src,sizeof(src));
                dif[pos+9]=1+i;
            }
        }
    }
    assert(len==288000);
    for(int pos=0;pos<len;pos+=144000){
        assert(avpriv_dv_produce_packet(dv,p,input+pos,len-pos,pos)==144000);
        assert(p->duration==2400 && p->pts==pos/60 && p->pos==pos);
        assert(c->streams[0]->codecpar->codec_id==AV_CODEC_ID_DVVIDEO);
        av_packet_unref(p);
        assert(avpriv_dv_get_packet(dv,p)==7680);
        assert(p->stream_index==1 && p->duration==564480);
        if(argc==2) assert(checksum(0,p)==(pos ? 0xb23f1e32U : 0x55459b42U));
        printf("dv: pts=%" PRId64 " checksum=%08x\n",p->pts,checksum(0,p));
        av_packet_unref(p);
        assert(avpriv_dv_get_packet(dv,p)<0);
    }
    av_free(dv);
    av_packet_free(&p);
    avformat_free_context(c);
}

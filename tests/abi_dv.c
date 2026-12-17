// SPDX-License-Identifier: LGPL-2.1-or-later
// 离线提取 FFmpeg 9.1.git 的 DV 格式参数及原始像素标签。用基线 include 和原源码根目录作头文件路径。
// 先链接 -lavcodec -lavutil，输出保存为 src/avformat/decoder/dv_data.rs。再换 -lffmpeg_rs 对比。
#include <stdio.h>
#include <string.h>
#include <assert.h>
#include <libavcodec/dv_profile.h>
#if __has_include(<libavcodec/raw_pix_fmt_tags.h>)
#include <libavcodec/raw_pix_fmt_tags.h>
#else
extern int avpriv_pix_fmt_find(int,unsigned);
#endif
static void ratio(AVRational r){printf("Ratio{num:%d,den:%d}",r.num,r.den);}
int main(int argc, char **argv) {
    // 批量检查传入样片路径时仍执行全部校验，避免将生成的表格写入日志。
    if(argc>1&&strcmp(argv[1],"--verify")&&!freopen("/dev/null","w",stdout))return 1;
    _Static_assert(sizeof(AVDVProfile)==120,"DV profile");
    puts("// SPDX-License-Identifier: LGPL-2.1-or-later");
    puts("// 由 tests/abi_dv.c 离线提取自 FFmpeg 9.1.git，版权归 FFmpeg 开发者及 Fabrice Bellard 所有。");
    const int src[][3]={{0,0,0},{1,0,0},{1,0,1},{0,4,0},{1,4,0},{0,20,0},{1,20,0},{0,24,0},{1,24,0},{1,1,0}};
    puts("static DV: [Profile; 10] = [");
    for(int i=0;i<10;i++){
        uint8_t frame[480]={0};
        frame[3]=src[i][0]<<7;frame[451]=src[i][1];frame[4]=src[i][2];
        const AVDVProfile *p=av_dv_frame_profile(NULL,frame,sizeof frame);
        assert(p&&p->video_stype==frame[451]);
        assert(av_dv_codec_profile(p->width,p->height,p->pix_fmt));
        assert(av_dv_codec_profile2(p->width,p->height,p->pix_fmt,(AVRational){p->time_base.den,p->time_base.num}));
        printf("Profile{dsf:%d,stype:%d,size:%d,dif:%d,channels:%d,tb:",p->dsf,p->video_stype,p->frame_size,p->difseg_size,p->n_difchan);
        ratio(p->time_base);
        printf(",ltc:%d,h:%d,w:%d,sar:[",p->ltc_divisor,p->height,p->width);
        ratio(p->sar[0]);printf(",");ratio(p->sar[1]);
        printf("],pix:%d,bpm:%d,blocks:&[",p->pix_fmt,p->bpm);
        for(int k=0;k<8;k++)printf("%d,",p->block_sizes[k]);
        printf("],stride:%d,samples:[",p->audio_stride);
        for(int k=0;k<3;k++)printf("%d,",p->audio_min_samples[k]);
        printf("],dist:[");
        for(int k=0;k<5;k++)printf("%d,",p->audio_samples_dist[k]);
        printf("],shuffle:[");
        for(int k=0;k<p->difseg_size;k++){
            printf("[");
            for(int j=0;j<9;j++)printf("%d,",p->audio_shuffle[k][j]);
            printf("],");
        }
        puts("].as_ptr()},");
    }
    puts("];");
    puts("static TAGS: &[(u32,i32)] = &[");
#if __has_include(<libavcodec/raw_pix_fmt_tags.h>)
    for(int i=0;raw_pix_fmt_tags[i].pix_fmt>=0;i++){
        unsigned tag=raw_pix_fmt_tags[i].fourcc;
        printf("(%u,%d),\n",tag,avpriv_pix_fmt_find(0,tag));
    }
#endif
    puts("];");
    puts("static BITS: &[(i32,u32,i32)] = &[");
    for(int i=1;i<=2;i++)for(unsigned b=0;b<=64;b++){
        int id=avpriv_pix_fmt_find(i,b);
        if(id>=0)printf("(%d,%u,%d),\n",i,b,id);
    }
    puts("];");
}

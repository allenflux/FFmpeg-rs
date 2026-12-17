// SPDX-License-Identifier: LGPL-2.1-or-later
// 9.1.git 的 21 个序列头预置，原库输出保存为 src/avformat/decoder/dirac_data.rs，再与 Rust 比较。
#include <assert.h>
#include <stdio.h>
#include <stdint.h>
#include <string.h>
#include <libavcodec/dirac.h>
#include <libavutil/mem.h>
static uint8_t bits[128];
static unsigned used;
static void bit(unsigned b){bits[used/8]|=(b&1)<<(7-used%8);used++;}
static void value(unsigned n){
    int w=0;
    n++;
    for(int v=n;v>1;v>>=1)w++;
    while(w>0){bit(0);bit(n>>--w);}
    bit(1);
}
int main(int argc, char **argv) {
    // 批量检查传入样片路径时仍执行全部校验，避免将生成的表格写入日志。
    if(argc>1&&strcmp(argv[1],"--verify")&&!freopen("/dev/null","w",stdout))return 1;
    _Static_assert(sizeof(AVDiracSeqHeader)==80,"Dirac");
    puts("// SPDX-License-Identifier: LGPL-2.1-or-later");
    puts("// 由 tests/abi_dirac.c 离线提取自 FFmpeg 9.1.git，版权归 FFmpeg 开发者所有。");
    puts("static PRESETS: [[u32; 13]; 21] = [");
    for(int i=0;i<=20;i++){
        memset(bits,0,sizeof bits);used=0;
        value(2);value(0);value(0);value(0);value(i);
        for(int j=0;j<8;j++)bit(0);
        value(0);
        AVDiracSeqHeader *h=NULL;
        assert(!av_dirac_parse_sequence_header(&h,bits,(used+7)/8,NULL));
        assert(h&&h->framerate.num>0&&h->sample_aspect_ratio.den>0&&h->bit_depth>=8);
        printf("    [%u, %u, %u, %u, %u, %u, %u, %u, %u, %u, %u, %u, %u],\n",h->width,h->height,h->chroma_format,h->interlaced,h->top_field_first,h->frame_rate_index,h->aspect_ratio_index,h->clean_width,h->clean_height,h->clean_left_offset,h->clean_right_offset,h->color_range==AVCOL_RANGE_JPEG?1:h->pixel_range_index,h->color_spec_index);
        av_free(h);
    }
    puts("];");
    printf("const PIX:[[i32;3];3]=[[%d,%d,%d],[%d,%d,%d],[%d,%d,%d]];\n",AV_PIX_FMT_YUV444P,AV_PIX_FMT_YUV444P10,AV_PIX_FMT_YUV444P12,AV_PIX_FMT_YUV422P,AV_PIX_FMT_YUV422P10,AV_PIX_FMT_YUV422P12,AV_PIX_FMT_YUV420P,AV_PIX_FMT_YUV420P10,AV_PIX_FMT_YUV420P12);
}

// SPDX-License-Identifier: LGPL-2.1-or-later
// 原头校验变换缩放约定和像素回调。
#include <assert.h>
#include <string.h>
#include <libavcodec/avdct.h>
#include <libavutil/mem.h>
_Static_assert(sizeof(AVDCT)==120,"AVDCT");
int main(void){
    AVDCT *d=avcodec_dct_alloc();
    assert(d&&d->av_class==avcodec_dct_get_class()&&d->bits_per_sample==8);
    assert(!avcodec_dct_init(d));
    _Alignas(16) int16_t block[64];
    _Alignas(16) uint8_t src[128];
    memset(src,7,sizeof src);
    d->get_pixels(block,src,16);
    d->fdct(block);
    assert(block[0]==448&&block[1]==0);
    d->idct(block);
    for(int i=0;i<64;i++)assert(block[i]==56);
    d->get_pixels_unaligned(block,src+1,16);
    assert(block[63]==7);
    av_free(d);
}

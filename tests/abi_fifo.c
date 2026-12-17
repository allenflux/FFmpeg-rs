/* 检查平面音频环形队列的扩容、回绕、窥视与清空。 */
#include <assert.h>
#include <libavutil/audio_fifo.h>
#include <stdint.h>
#include <stdio.h>
int main(void) {
    AVAudioFifo *f = av_audio_fifo_alloc(AV_SAMPLE_FMT_S16P, 2, 4);
    int16_t a[] = {1,2,3,4}, b[] = {10,20,30,40}, x[8], y[8];
    void *src[] = {a,b}, *dst[] = {x,y};
    assert(f && av_audio_fifo_write(f,src,4)==4);
    assert(av_audio_fifo_drain(f,3)==0 && av_audio_fifo_space(f)==3);
    assert(av_audio_fifo_write(f,src,3)==3);
    assert(av_audio_fifo_peek_at(f,dst,2,1)==2 && x[0]==1 && y[1]==20);
    assert(av_audio_fifo_peek(f,dst,2)==2 && x[0]==4 && y[1]==10);
    assert(av_audio_fifo_write(f,src,4)==4 && av_audio_fifo_size(f)==8);
    assert(av_audio_fifo_read(f,dst,8)==8 && x[7]==4 && y[3]==30);
    assert(av_audio_fifo_read(f,dst,8)==0 && av_audio_fifo_realloc(f,32)==0);
    assert(av_audio_fifo_write(f,src,1)==1);
    av_audio_fifo_reset(f);
    assert(av_audio_fifo_space(f)==32);
    av_audio_fifo_free(f);
    puts("audio FIFO OK");
}

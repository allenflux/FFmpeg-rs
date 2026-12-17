// 核对采样格式、声道名称、布局重排和实际平面字节，含窄缓冲区与多声道。
#include <assert.h>
#include <inttypes.h>
#include <stdio.h>
#include <string.h>
#include <libavutil/channel_layout.h>
#include <libavutil/mem.h>
#include <libavutil/samplefmt.h>
#include <libavutil/pixdesc.h>
#include <libavcodec/avcodec.h>

static void samples(int fmt, int channels, int align) {
    int n = 33, line = -1, other = -1;
    uint8_t *p[64] = {0}, *q[64] = {0};
    int size = av_samples_alloc(p,&line,channels,n,fmt,align);
    printf("%d/%d/%d size=%d stride=%d",fmt,channels,align,size,line);
    if (size >= 0) {
        assert(p[0] && av_samples_fill_arrays(q,&other,p[0],channels,n,fmt,align) == size && line == other);
        int planes = av_sample_fmt_is_planar(fmt) ? channels : 1;
        for (int j=0;j<planes;++j) assert(p[j] == q[j] && p[j] == p[0] + j*line);
        int width = av_get_bytes_per_sample(fmt) * channels / planes;
        printf(" %d %d", p[0][0], p[planes-1][n*width-1]);
        memset(p[0], 0xc5, size);
        assert(!av_samples_set_silence(p, 2, 3, channels, fmt));
        assert(p[planes-1][5*width] == 0xc5 && p[0][2*width-1] == 0xc5);
        printf(" %d %d",p[0][2*width],p[planes-1][5*width-1]);
        av_freep(&p[0]);
    }
    putchar('\n');
}

int main(void) {
    char text[128], name[30];
    for (int i=0; i<AV_SAMPLE_FMT_NB; i++) {
        printf("fmt %s %s %d %d %d %d %d\n",av_get_sample_fmt_name(i),
            av_get_sample_fmt_string(text,sizeof(text),i),av_get_alt_sample_fmt(i,0),
            av_get_alt_sample_fmt(i,1),av_get_planar_sample_fmt(i),
            av_get_pcm_codec(i,0),av_get_pcm_codec(i,1));
        for (int ch = 1; ch <= 64; ch *= 2) {
            samples(i,ch,0); samples(i,ch,1); samples(i,ch,32);
        }
    }
    for (int i=-1; i<72; i++) {
        int a=av_channel_name(name,sizeof(name),i);
        int b=av_channel_description(text,sizeof(text),i);
        printf("%d %d %s %d %s %d\n",i,a,name,b,text,av_channel_from_string(name));
        a=av_channel_name(name,3,i);
        b=av_channel_description(text,4,i);
        printf("%d short %d %s %d %s\n",i,a,name,b,text);
    }
    AVChannelLayout ch = {0};
    assert(!av_channel_layout_from_mask(&ch, AV_CH_LAYOUT_5POINT1));
    assert(!av_channel_layout_retype(&ch,AV_CHANNEL_ORDER_CUSTOM,AV_CHANNEL_LAYOUT_RETYPE_FLAG_LOSSLESS));
    assert(ch.nb_channels == 6 && ch.order == AV_CHANNEL_ORDER_CUSTOM);
    assert(!av_channel_layout_retype(&ch,AV_CHANNEL_ORDER_NATIVE,0));
    assert(ch.u.mask == AV_CH_LAYOUT_5POINT1);
    av_channel_layout_uninit(&ch);
    assert(!av_channel_layout_custom_init(&ch,2));
    ch.u.map[0].id = AV_CHAN_FRONT_RIGHT;
    ch.u.map[1].id = AV_CHAN_FRONT_LEFT;
    printf("custom %d\n",av_channel_layout_retype(&ch,AV_CHANNEL_ORDER_NATIVE,0));
    av_channel_layout_uninit(&ch);
    for (int i=0;i<=24;i++) {
        const char *s[] = {av_alpha_mode_name(i),av_color_range_name(i),av_color_primaries_name(i),
            av_color_space_name(i),av_color_transfer_name(i)};
        printf("colors %d",i);
        for (int j=0;j<5;j++) printf(" %s",s[j]?s[j]:"-");
        putchar('\n');
    }
    return 0;
}

// 逐个枚举格式，比较每个分量的布局以及奇数尺寸、位打包和调色板的实际复制结果。
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <inttypes.h>
#include <string.h>
#include <libavutil/pixdesc.h>
#include <libavutil/imgutils.h>
#include <libavutil/mem.h>

static uint32_t digest(const uint8_t *p, int n) {
    uint32_t v = 2166136261U;
    for (int i=0; i<n; i++) v = (v ^ p[i]) * 16777619U;
    return v;
}

static void layout(enum AVPixelFormat fmt, int width, int height, int alignment) {
    int lines[4], ret = av_image_fill_linesizes(lines,fmt,width);
    printf("lines %d",ret);
    ptrdiff_t strides[4];
    for (int i=0; i<4; i++) {
        printf(" %d/%d", lines[i], av_image_get_linesize(fmt,width,i));
        strides[i] = lines[i];
    }
    int size = av_image_get_buffer_size(fmt,width,height,alignment);
    printf(" size %d",size);
    if (ret < 0) {
        putchar('\n');
        return;
    }
    size_t sizes[4];
    assert(!av_image_fill_plane_sizes(sizes,fmt,height,strides));
    uint8_t *s[4], *d[4], *out = av_mallocz(size);
    int sl[4], dl[4];
    int n = av_image_alloc(s,sl,width,height,fmt,alignment);
    assert(n >= size && size > 0 && out);
    uint8_t *mapped[4];
    assert(av_image_fill_pointers(mapped,fmt,height,s[0],sl)==n);
    for (int i=0; i<4; i++) assert(s[i]==mapped[i]);
    assert(av_image_alloc(d,dl,width,height,fmt,alignment) == n);
    for (int j=0; j<n; j++) s[0][j] = (uint8_t)(j*131 + j/3);
    memset(d[0],0,n);
    av_image_copy(d,dl,(const uint8_t *const *)s,sl,fmt,width,height);
    assert(av_image_copy_to_buffer(out,size,(const uint8_t *const *)d,dl,fmt,width,height,alignment)==size);
    for (int i=0; i<4; ++i)
        printf(" %zu,%d,%td",sizes[i], sl[i], s[i] ? s[i]-s[0] : -1);
    printf(" %08x\n",digest(out,size));
    av_freep(&out);
    av_freep(&s[0]);
    av_freep(&d[0]);
}
// 非缓存内存复制要求行首对齐。普通复制同时校验负行距和行尾填充。
static void padded_copy(void) {
    _Alignas(64) uint8_t data[12*64], out[12*64];
    const uint8_t *src[4] = {data,data+8*64};
    uint8_t *dst[4] = {out,out+8*64};
    const ptrdiff_t strides[4] = {64,64};
    for (size_t i=0;i<sizeof(data);i++) data[i]=(uint8_t)(i+i/64);
    memset(out,0,sizeof(out));
    av_image_copy_uc_from(dst,strides,src,strides,AV_PIX_FMT_NV12,64,8);
    assert(!memcmp(out,data,sizeof(data)));
    memset(out,0,sizeof(out));
    av_image_copy_plane_uc_from(out,64,data,64,64,4);
    av_image_copy_plane(out+4*64,64,data+11*64,-64,53,8);
    assert(!memcmp(out,data,4*64));
    for (int i=0;i<8;++i) {
        assert(!memcmp(out+(i+4)*64,data+(11-i)*64,53));
        for (int j=53;j<64;++j) assert(out[(i+4)*64+j]==0);
    }
}
int main(void) {
    padded_copy();
    const AVPixFmtDescriptor *d = NULL;
    int seen = 0;
    while ((d = av_pix_fmt_desc_next(d))) {
        int fmt = av_pix_fmt_desc_get_id(d);
        assert(fmt == seen++ && d == av_pix_fmt_desc_get(fmt));
        int x,y,steps[4],idx[4];
        char line[128];
        assert(!av_pix_fmt_get_chroma_sub_sample(fmt,&x,&y));
        av_image_fill_max_pixsteps(steps,idx,d);
        printf("format %d %s %s %d %d %d %d %d %d %d %" PRIu64 " %s\n",fmt,
               av_get_pix_fmt_name(fmt),d->alias?d->alias:"-",av_get_pix_fmt(d->name),
               x,y,av_pix_fmt_count_planes(fmt),av_get_bits_per_pixel(d),
               av_get_padded_bits_per_pixel(d),av_pix_fmt_swap_endianness(fmt),d->flags,
               av_get_pix_fmt_string(line,sizeof(line),fmt));
        for (int i = 0; i < 4; ++i) {
            AVComponentDescriptor c=d->comp[i];
            printf("%d,%d,%d,%d,%d %d/%d ",c.plane,c.step,c.offset,c.shift,c.depth,steps[i],idx[i]);
        }
        putchar('\n');
        layout(fmt,17,9,4);
        layout(fmt,30,16,32);
    }
    assert(seen == AV_PIX_FMT_NB && !av_pix_fmt_desc_get(seen));
    const char *names[]={"rgb32","bgr32","rgb32_1","bgr32_1","gray16","yuv420p10","p010","gray8","y8","GRAY8"};
    for (size_t i=0;i<sizeof(names)/sizeof(*names);++i)
        printf("alias %s %d\n",names[i],av_get_pix_fmt(names[i]));
    return 0;
}

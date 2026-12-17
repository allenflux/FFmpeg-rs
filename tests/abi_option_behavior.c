// SPDX-License-Identifier: LGPL-2.1-or-later
/* 使用调用方自己的 AVClass 和真实缩放、重采样上下文。仅依赖安装头文件。 */
#include <assert.h>
#include <errno.h>
#include <inttypes.h>
#include <limits.h>
#include <stddef.h>
#include <stdint.h>
#include <stdarg.h>
#include <stdio.h>
#include <string.h>
#include <libavutil/opt.h>
#include <libavutil/mem.h>
#include <libavutil/frame.h>
#include <libavutil/error.h>
#include <libavutil/channel_layout.h>
#include <libswresample/swresample.h>
#include <libswscale/swscale.h>

#define N(x) (sizeof(x) / sizeof(*(x)))
#define V AV_OPT_FLAG_VIDEO_PARAM
#define A AV_OPT_FLAG_AUDIO_PARAM
typedef struct {
    const AVClass *cls;
    unsigned flags;
    int64_t big;
    unsigned count;
    float gain;
    double scale;
    AVRational sample_aspect;
    AVRational fps;
    enum AVPixelFormat format;
    enum AVSampleFormat sample;
    int width, height;
    char *name;
} Options;
#define O(n) offsetof(Options,n)
static const AVOption fields[] = {
    {"flags", "features", O(flags), AV_OPT_TYPE_FLAGS, {.i64=1}, 0, UINT_MAX, A, "features"},
    {"hi", "high", 0, AV_OPT_TYPE_CONST, {.i64=1}, 0, 0, A, "features"},
    {"low", "low", 0, AV_OPT_TYPE_CONST, {.i64=2}, 0, 0, A, "features"},
    {"big", "big integer", O(big), AV_OPT_TYPE_INT64, {.i64=7}, -1e15, 1e15, A, NULL},
    {"count", "count", O(count), AV_OPT_TYPE_UINT, {.i64=3}, 0, UINT_MAX, A, NULL},
    {"gain", "gain", O(gain), AV_OPT_TYPE_FLOAT, {.dbl=.5}, -10, 10, A, NULL},
    {"scale", "scale", O(scale), AV_OPT_TYPE_DOUBLE, {.dbl=.25}, 0, 4, V, NULL},
    {"sar", "aspect", O(sample_aspect), AV_OPT_TYPE_RATIONAL, {.dbl=1}, 0, 20, V, NULL},
    {"fps", "frame rate", O(fps), AV_OPT_TYPE_VIDEO_RATE, {.str="25/1"}, 1, 120, V, NULL},
    {"format", "pixel format", O(format), AV_OPT_TYPE_PIXEL_FMT, {.i64=AV_PIX_FMT_GRAY8}, -1, AV_PIX_FMT_NB-1, V, NULL},
    {"size", "image size", O(width), AV_OPT_TYPE_IMAGE_SIZE, {.str="320x240"}, 0, 0, V, NULL},
    {"name", "label", O(name), AV_OPT_TYPE_STRING, {.str=NULL}, 0, 0, 0, NULL},
    {"sample", "sample format", O(sample), AV_OPT_TYPE_SAMPLE_FMT, {.i64=AV_SAMPLE_FMT_NONE}, -1, AV_SAMPLE_FMT_NB-1, A, NULL},
    {.name=NULL}
};
static const AVClass cls = {.class_name="Options", .item_name=av_default_item_name,
    .option=fields, .version=LIBAVUTIL_VERSION_INT};
typedef struct {
    const AVClass *cls;
    Options value;
} Root;
static void *next_child(void *ctx, void *prev) {
    Root *parent = ctx;
    return prev ? NULL : &parent->value;
}
static const AVClass *next_class(void **state) {
    if (*state) return NULL;
    *state = (void *)&cls;
    return &cls;
}
static const AVClass root = {.class_name="Root", .item_name=av_default_item_name,
    .version=LIBAVUTIL_VERSION_INT, .child_next=next_child, .child_class_iterate=next_class};

static void get(void *obj, const char *key, int flags) {
    uint8_t *v = NULL;
    int ret = av_opt_get(obj, key, flags, &v);
    printf("get %s %d %s\n", key, ret, v ? (char*)v : "(null)");
    if (!strcmp(key,"format")) assert(!ret && v && !strcmp((char *)v,"rgb24"));
    av_free(v);
}
static void eval(Options *x) {
    int flags=1;
    int64_t big=0;
    unsigned count=0;
    float gain=0;
    double scale=0;
    AVRational sar={0,1};
    int rc = av_opt_eval_flags(x, fields, "+low-hi", &flags);
    printf("flags %d %d\n", rc, flags);
    rc=av_opt_eval_int64(x, fields+3, "-4294967297", &big);
    printf("big %d %" PRId64 "\n", rc, big);
    rc=av_opt_eval_uint(x, fields+4, "4294967295", &count);
    printf("count %d %u\n", rc, count);
    rc=av_opt_eval_float(x, fields+5, "1.25", &gain);
    printf("gain %d %g\n", rc, gain);
    rc=av_opt_eval_double(x, fields+6, "3/4", &scale);
    printf("scale %d %g\n", rc, scale);
    rc=av_opt_eval_q(x, fields+7, "16/9", &sar);
    printf("sar %d %d/%d\n", rc, sar.num, sar.den);
    assert(flags==2 && big==INT64_C(-4294967297) && count==UINT_MAX);
    assert(gain==1.25f && scale==.75 && sar.num==16 && sar.den==9);
    assert(x->flags == 1 && x->scale == .25 && x->big == 7 && x->count == 3);
    rc=av_opt_eval_double(x, fields+6, "22", &scale);
    printf("range-error %d %g\n",rc,scale);
    rc=av_opt_eval_double(x, fields+5, "2", &scale);
    printf("type-error %d %g\n",rc,scale);
}
/* 验证 show2 的筛选结果，不要求日志空格和分行方式一致。 */
static char log_text[8192];
static void capture(void *ctx, int level, const char *fmt, va_list args) {
    (void)ctx;
    (void)level;
    size_t n=strlen(log_text);
    if (n<sizeof(log_text)-1)
        vsnprintf(log_text+n,sizeof(log_text)-n,fmt,args);
}
static void custom(void) {
    Root r={.cls=&root,.value={.cls=&cls}};
    Options *x=&r.value;
    void *state=NULL;
    assert(av_opt_child_next(&r,NULL)==x && !av_opt_child_next(&r,x));
    assert(av_opt_child_class_iterate(&root,&state)==&cls);
    assert(!av_opt_child_class_iterate(&root,&state));
    assert(!av_opt_find(&r,"scale",NULL,V,0));
    assert(av_opt_find(&r,"scale",NULL,V,AV_OPT_SEARCH_CHILDREN)==fields+6);
    assert(!av_opt_find(x,"scale",NULL,A,0));
    assert(av_opt_find(x,"low","features",0,0)==fields+2);
    const AVClass *fake=&cls;
    assert(av_opt_find(&fake,"scale",NULL,V,AV_OPT_SEARCH_FAKE_OBJ)==fields+6);
    /* 只给类指针时，不能访问根对象的成员或调用对象迭代回调。 */
    const AVClass *parent=&root;
    assert(av_opt_find(&parent,"scale",NULL,V,AV_OPT_SEARCH_CHILDREN|AV_OPT_SEARCH_FAKE_OBJ)==fields+6);
    /* 按类递归不允许传回临时子类地址。查无此项时原版也保留输出槽。 */
    void *owner=x;
    assert(av_opt_find2(&parent,"scale",NULL,V,AV_OPT_SEARCH_CHILDREN|AV_OPT_SEARCH_FAKE_OBJ,&owner)==fields+6);
    assert(owner==x);
    assert(!av_opt_find2(&r,"missing",NULL,V,AV_OPT_SEARCH_CHILDREN,&owner) && owner==x);
    assert(av_opt_find2(&fake,"scale",NULL,V,AV_OPT_SEARCH_FAKE_OBJ,&owner)==fields+6 && !owner);
    assert(av_opt_find2(&r,"scale",NULL,V,AV_OPT_SEARCH_CHILDREN,&owner)==fields+6 && owner==x);
    x->big=98;
    av_opt_set_defaults2(x,V,V);
    printf("default %g %d %d %d %d %" PRId64 "\n", x->scale,x->fps.num,x->format,x->width,x->height,x->big);
    av_opt_set_defaults2(x,A,A);
    eval(x);
    uint8_t *sample=NULL;
    assert(x->sample==AV_SAMPLE_FMT_NONE);
    assert(!av_opt_get(x,"sample",0,&sample) && sample && !strcmp((char *)sample,"none"));
    av_freep(&sample);
    assert(!av_opt_set(x,"sample","fltp",0) && x->sample==AV_SAMPLE_FMT_FLTP);
    assert(!av_opt_get(x,"sample",0,&sample) && sample && !strcmp((char *)sample,"fltp"));
    av_freep(&sample);
    int rc=av_opt_set_double(&r,"scale",1.75,AV_OPT_SEARCH_CHILDREN);
    double scale=0;
    int err=av_opt_get_double(x,"scale",0,&scale);
    assert(!rc && !err && scale==1.75);
    printf("double %d %d %g\n",rc,err,scale);
    rc=av_opt_set_image_size(x,"size",720,480,0);
    int w=0,h=0;
    err=av_opt_get_image_size(x,"size",0,&w,&h);
    assert(!rc && !err && w==720 && h==480);
    assert(!av_opt_get_image_size(x,"size",0,&w,NULL) && w==720);
    assert(!av_opt_get_image_size(x,"size",0,NULL,&h) && h==480);
    printf("image %d %d %dx%d\n",rc,err,w,h);
    rc=av_opt_set_pixel_fmt(x,"format",AV_PIX_FMT_RGB24,0);
    enum AVPixelFormat pix=AV_PIX_FMT_NONE;
    err=av_opt_get_pixel_fmt(x,"format",0,&pix);
    assert(!rc && !err && pix==AV_PIX_FMT_RGB24);
    printf("pixel %d %d %d\n",rc,err,pix);
    int64_t value=-1;
    assert(!av_opt_get_int(x,"format",0,&value) && value==AV_PIX_FMT_RGB24);
    assert(!av_opt_get_int(x,"sample",0,&value) && value==AV_SAMPLE_FMT_FLTP);
    rc=av_opt_set_video_rate(x,"fps",(AVRational){30000,1001},0);
    AVRational fps={0,1};
    assert(rc==0 && x->fps.num==30000 && x->fps.den==1001);
    /* 9.1 的 get_video_rate 按 get_q 读取。另检验可作为帧率读取的有理数字段。 */
    err=av_opt_get_video_rate(x,"fps",0,&fps);
    assert(err==AVERROR(EINVAL) && fps.num==0 && fps.den==1);
    assert(av_opt_get_int(x,"fps",0,&value)==AVERROR(EINVAL) && value==AV_SAMPLE_FMT_FLTP);
    assert(av_opt_get_double(x,"fps",0,&scale)==AVERROR(EINVAL) && scale==1.75);
    assert(av_opt_get_q(x,"fps",0,&fps)==AVERROR(EINVAL) && fps.num==0 && fps.den==1);
    printf("video-rate %d %d/%d\n",err,fps.num,fps.den);
    assert(!av_opt_set_q(x,"sar",(AVRational){25,2},0));
    err=av_opt_get_video_rate(x,"sar",0,&fps);
    assert(!err && fps.num==25 && fps.den==2);
    assert(!av_opt_get_video_rate(x,"scale",0,&fps) && fps.num==7 && fps.den==4);
    assert(!av_opt_get_int(x,"sar",0,&value) && value==12);
    assert(!av_opt_get_int(x,"scale",0,&value) && value==1);
    assert(av_opt_get_pixel_fmt(x,"count",0,&pix)==AVERROR(EINVAL) && pix==AV_PIX_FMT_RGB24);
    assert(!av_opt_get_video_rate(x,"sar",0,&fps));
    printf("fps %d %d %d/%d\n",rc,err,fps.num,fps.den);
    get(x,"name",AV_OPT_ALLOW_NULL);
    get(x,"name",0);
    get(x,"absent",0);
    for(size_t i=0;i<N(fields)-1;i++) {
        if(fields[i].type==AV_OPT_TYPE_CONST) continue;
        get(x,fields[i].name,0);
        AVOptionRanges *ranges=NULL;
        int result=av_opt_query_ranges_default(&ranges,x,fields[i].name,0);
        printf("ranges %s %d",fields[i].name,result);
        if(result>0) {
            assert(ranges && ranges->nb_ranges>0 && ranges->nb_components>0);
            AVOptionRange *rg=ranges->range[0];
            printf(" %d %d %d %.12g %.12g %.12g %.12g",ranges->nb_ranges,ranges->nb_components,
                   rg->is_range,rg->value_min,rg->value_max,rg->component_min,rg->component_max);
        }
        puts("");
        av_opt_freep_ranges(&ranges);
        assert(!ranges);
    }
    AVDictionary *dict=NULL;
    assert(!av_dict_set(&dict,"name","alpha",0));
    assert(!av_dict_set(&dict,"missing","keep",0));
    assert(!av_dict_set(&dict,"big","4294967297",0));
    rc=av_opt_set_dict2(&r,&dict,AV_OPT_SEARCH_CHILDREN);
    int64_t big=0;
    err=av_opt_get_int(&r,"big",AV_OPT_SEARCH_CHILDREN,&big);
    printf("dict %d %d %" PRId64 " %d\n",rc,err,big,av_dict_count(dict));
    assert(!rc && !err && big==INT64_C(4294967297) && av_dict_count(dict)==1);
    assert(av_dict_get(dict,"missing",NULL,0));
    av_dict_free(&dict);
    get(&r,"name",AV_OPT_SEARCH_CHILDREN);
    av_log_set_level(AV_LOG_INFO);
    av_log_set_callback(capture);
    rc=av_opt_show2(x,NULL,V,A);
    av_log_set_callback(av_log_default_callback);
    av_log_set_level(AV_LOG_QUIET);
    assert(!rc && strstr(log_text,"scale") && strstr(log_text,"size"));
    assert(!strstr(log_text,"gain"));
    printf("show %d\n",rc);
    av_opt_free(x);
    assert(!x->name);
}
static void pairs(void) {
    static const char *const inputs[]={" key = 'a:b' :next=2","opt.name=x\\:y:z=q","plain:value", "key=,b=3", "bad key=2", "foo/bar=42", "k='x'\\''y'", "a-b=1"};
    for(size_t i=0;i<N(inputs);i++) {
        const char *s=inputs[i];
        char *key=NULL,*value=NULL;
        int rc=av_opt_get_key_value(&s,"=",":,",i==2?AV_OPT_FLAG_IMPLICIT_KEY:0,&key,&value);
        printf("pair %zu %d %td %s %s\n", i,rc,s-inputs[i],key?key:"-",value?value:"-");
        av_free(key);
        av_free(value);
    }
}
static void scale(void) {
    SwsContext *s=sws_alloc_context();
    assert(s);
    /* 由 AVOption 配置旧版 sws_scale 路径，直接验证公开结构体也能观察到字段。 */
    assert(!av_opt_set_int(s,"srcw",8,0) && !av_opt_set_int(s,"dstw",8,0));
    assert(!av_opt_set_int(s,"srch",4,0) && !av_opt_set_int(s,"dsth",4,0));
    assert(!av_opt_set_pixel_fmt(s,"src_format",AV_PIX_FMT_GRAY8,0));
    assert(!av_opt_set_pixel_fmt(s,"dst_format",AV_PIX_FMT_GRAY8,0));
    assert(!av_opt_set_int(s,"sws_flags",SWS_POINT,0));
    assert(s->src_w == 8 && s->dst_h == 4 && s->src_format == AV_PIX_FMT_GRAY8);
    int rc=sws_init_context(s,NULL,NULL);
    assert(!rc);
    printf("scale-init %d\n",rc);
    if(rc>=0) {
        uint8_t src[4*32], dst[4*32]={0};
        for(size_t i=0;i<sizeof(src);i++) src[i]=(uint8_t)(i+1);
        const uint8_t *ip[4]={src};
        uint8_t *op[4]={dst};
        int strides[4]={32};
        rc=sws_scale(s,ip,strides,0,4,op,strides);
        assert(rc==4);
        printf("scaled %d %u %u\n",rc,dst[0],dst[103]);
        for(unsigned y=0;y<4;y++) assert(!memcmp(src+32*y,dst+32*y,8));
    }
    get(s,"srcw",0);
    get(s,"src_format",0);
    sws_free_context(&s);
    assert(!s);
}
static void audio(void) {
    SwrContext *s=swr_alloc();
    AVFrame *in=av_frame_alloc(), *out=av_frame_alloc();
    assert(s && in && out);
    in->sample_rate=out->sample_rate=48000;
    in->format=AV_SAMPLE_FMT_S16;
    out->format=AV_SAMPLE_FMT_FLTP;
    av_channel_layout_default(&in->ch_layout,2);
    av_channel_layout_default(&out->ch_layout,2);
    int rc=swr_config_frame(s,out,in);
    assert(!rc && !swr_is_initialized(s));
    printf("config %d %d\n",rc,swr_is_initialized(s));
    get(s,"in_sample_rate",0);
    get(s,"out_sample_fmt",0);
    int64_t hz=0;
    rc=av_opt_get_int(s,"in_sample_rate",0,&hz);
    assert(!rc && hz==48000);
    printf("hz %d %" PRId64 "\n",rc,hz);
    assert(!swr_init(s));
    int16_t samples[]={16384,-16384,8192,-8192,4096,-4096};
    float left[3]={0},right[3]={0};
    const uint8_t *src[]={(uint8_t *)samples};
    uint8_t *dst[]={(uint8_t*)left,(uint8_t*)right};
    rc=swr_convert(s,dst,3,src,3);
    assert(rc==3 && left[0]==.5f && right[0]==-.5f && left[2]==.125f && right[2]==-.125f);
    printf("converted %d %g %g %g %g\n",rc,left[0],right[0],left[2],right[2]);
    out->sample_rate=44100;
    rc=swr_config_frame(s,out,NULL);
    assert(!rc && !swr_is_initialized(s));
    printf("reconfig %d %d\n",rc,swr_is_initialized(s));
    rc=swr_init(s);
    assert(!rc && swr_is_initialized(s));
    printf("restart %d %d\n",rc,swr_is_initialized(s));
    av_frame_free(&in);
    av_frame_free(&out);
    swr_free(&s);
    assert(!s);
}
int main(void) {
    av_log_set_level(AV_LOG_QUIET);
    setvbuf(stdout,NULL,_IONBF,0);
    custom();
    pairs();
    scale();
    audio();
    return 0;
}

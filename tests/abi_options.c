/* 以同一源码分别链接上游 libavutil 和 Rust 库，验证外部 AVClass 的布局和生命周期。 */
#include <assert.h>
#include <limits.h>
#include <stdio.h>
#include <string.h>
#include <libavutil/error.h>
#include <libavutil/opt.h>
#include <libavutil/mem.h>

typedef struct UserConfig {
    const AVClass *av_class;
    int width;
    char *name;
    double factor;
    AVRational rate;
    unsigned flags;
    int *list;
    unsigned count;
    AVDictionary *labels;
    uint8_t *bytes;
    int len;
} UserConfig;
#define O(x) offsetof(UserConfig, x)
static const AVOptionArrayDef values = {.def="3,4", .size_max=4};
static const AVOption options[]={
    {"width","width",O(width),AV_OPT_TYPE_INT,{.i64=640},1,1920,AV_OPT_FLAG_VIDEO_PARAM,NULL},
    {"name","name",O(name),AV_OPT_TYPE_STRING,{.str="default"},0,0,0,NULL},
    {"factor","factor",O(factor),AV_OPT_TYPE_DOUBLE,{.dbl=.5},0,10,0,NULL},
    {"rate","rate",O(rate),AV_OPT_TYPE_RATIONAL,{.dbl=2},0,60,0,NULL},
    {"flags","flags",O(flags),AV_OPT_TYPE_FLAGS,{.i64=0},0,UINT_MAX,0,"f"},
    {"fast","fast",0,AV_OPT_TYPE_CONST,{.i64=1},0,0,0,"f"},
    {"safe","safe",0,AV_OPT_TYPE_CONST,{.i64=2},0,0,0,"f"},
    {"list","list",O(list),AV_OPT_TYPE_INT|AV_OPT_TYPE_FLAG_ARRAY,{.arr=&values},0,100,0,NULL},
    {"labels","labels",O(labels),AV_OPT_TYPE_DICT,{.str=NULL},0,0,0,NULL},
    {"bytes","bytes",O(bytes),AV_OPT_TYPE_BINARY,{.str=NULL},0,0,0,NULL},
    {.name=NULL}
};
static const AVClass cls={.class_name="UserConfig",.item_name=av_default_item_name,
                         .option=options,.version=LIBAVUTIL_VERSION_INT};
int main(void) {
    av_log_set_level(AV_LOG_QUIET);
    UserConfig x={.av_class=&cls}, copy={.av_class=&cls};
    av_opt_set_defaults(&x);
    assert(x.width==640 && x.factor==.5 && x.count==2 && x.list[1]==4);
    assert(!strcmp(x.name,"default"));
    assert(av_opt_next(&x,NULL)==options);
    void *owner=NULL;
    assert(av_opt_find2(&x,"width",NULL,0,0,&owner)==options && owner==&x);
    assert(av_opt_is_set_to_default(&x,options)==1);
    assert(av_set_options_string(&x,"name='a:b':width=720:flags=fast+safe","=",":")==3);
    assert(x.width==720 && !strcmp(x.name,"a:b") && x.flags==3);
    assert(av_opt_flag_is_set(&x,"flags","safe"));
    assert(av_opt_is_set_to_default_by_name(&x,"width",0)==0);
    assert(av_opt_set_int(&x,"width",2000,0)<0 && x.width==720);
    assert(av_opt_set_int(&x,"absent",1,0)==AVERROR_OPTION_NOT_FOUND);
    const char *keys[]={"width","name",NULL};
    assert(av_opt_set_from_string(&x,"800:'a=b':factor=3.25",keys,"=",":")==3);
    assert(!strcmp(x.name,"a=b") && x.factor==3.25 && x.width==800);
    assert(!av_opt_set_q(&x,"rate",(AVRational){25,2},0));
    assert(x.rate.num==25 && x.rate.den==2);
    int n=0;
    assert(!av_opt_eval_int(&x,options,"44",&n) && n==44 && x.width==800);
    AVOptionRanges *ranges=NULL;
    assert(av_opt_query_ranges(&ranges,&x,"width",0)==1);
    assert(ranges && ranges->nb_ranges==1 && ranges->range[0]->value_max==1920);
    av_opt_freep_ranges(&ranges);
    assert(!ranges);
    int a[]={5,6}, out[4]={0};
    assert(!av_opt_set_array(&x,"list",0,1,2,AV_OPT_TYPE_INT,a));
    assert(av_opt_set_array(&x,"list",0,1,2,AV_OPT_TYPE_INT,a)<0);
    unsigned count=0;
    assert(!av_opt_get_array_size(&x,"list",0,&count) && count==4);
    assert(!av_opt_get_array(&x,"list",0,0,4,AV_OPT_TYPE_INT,out));
    assert(out[0]==3 && out[1]==5 && out[2]==6 && out[3]==4);
    assert(!av_opt_set_array(&x,"list",0,1,1,AV_OPT_TYPE_INT,NULL));
    assert(x.count==3 && x.list[1]==6);
    int invalid[]={1,101};
    assert(av_opt_set_array(&x,"list",AV_OPT_ARRAY_REPLACE,0,2,AV_OPT_TYPE_INT,invalid)<0);
    assert(x.count==3 && x.list[0]==3 && x.list[1]==6);
    assert(av_opt_get_array(&x,"list",0,UINT_MAX,1,AV_OPT_TYPE_INT,out)<0);
    assert(av_opt_set_array(&x,"list",0,0,UINT_MAX,AV_OPT_TYPE_INT,a)<0);
    assert(av_opt_set_array(&x,"list",0,4,1,AV_OPT_TYPE_INT,NULL)<0);
    assert(x.count==3 && x.list[0]==3 && x.list[1]==6);
    AVDictionary *opts=NULL,*labels=NULL;
    assert(!av_dict_set(&opts,"width","1024",0));
    assert(!av_dict_set(&opts,"unknown","keep",0));
    assert(!av_opt_set_dict(&x,&opts) && av_dict_count(opts)==1 && x.width==1024);
    assert(!av_opt_set_dict_val(&x,"labels",opts,0));
    assert(!av_opt_get_dict_val(&x,"labels",0,&labels) && labels!=opts && av_dict_count(labels)==1);
    av_dict_free(&opts); av_dict_free(&labels);
    const uint8_t bytes[]={0,1,254,255};
    assert(!av_opt_set_bin(&x,"bytes",bytes,4,0));
    assert(!av_opt_copy(&copy,&x));
    assert(copy.name!=x.name && !strcmp(copy.name,x.name) && copy.list!=x.list);
    assert(copy.len==4 && copy.bytes!=x.bytes && !memcmp(copy.bytes,bytes,4));
    char *s=NULL;
    assert(!av_opt_serialize(&x,AV_OPT_FLAG_VIDEO_PARAM,0,&s,'=',':'));
    assert(!strcmp(s,"width=1024"));
    printf("AVOptions OK %s %s %d %d\n",s,x.name,x.width,x.list[1]);
    av_free(s); av_opt_free(&x); av_opt_free(&copy);
    return 0;
}

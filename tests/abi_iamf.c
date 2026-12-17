// SPDX-License-Identifier: LGPL-2.1-or-later
// 用 9.1.git 基线头文件和 -lavutil 离线运行，标准输出作为 src/avformat/decoder/iamf_data.rs。
// 改为 -lffmpeg_rs，复验公开参数表、目录遍历、默认值和多级释放。
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include <libavutil/iamf.h>
#include <libavutil/opt.h>
#include <libavutil/mem.h>
static void str(const char *s){
    if(!s){printf("ptr::null()");return;}
    printf("c\"");
    for(;*s;++s){if(*s=='"'||*s=='\\')putchar('\\');putchar(*s);}
    printf("\".as_ptr()");
}
static void options(const AVClass *c,const char *symbol){
    printf("static %s: &[Opt] = &[\n",symbol);
    for(const AVOption *o=c->option;o->name;o++){
        printf("Opt{name:");str(o->name);printf(",help:");str(o->help);
        printf(",offset:%d,kind:%d,default:",o->offset,o->type);
        if(o->type&AV_OPT_TYPE_FLAG_ARRAY){
            const AVOptionArrayDef *a=o->default_val.arr;
            assert(a&&!a->def);
            printf("Value{array:&Array{initial:ptr::null(),min:%u,max:%u,sep:%d}}",a->size_min,a->size_max,a->sep);
        }else printf("Value{num:%lld}",(long long)o->default_val.i64);
        printf(",min:%.10e,max:%.10e,flags:%d,unit:",o->min,o->max,o->flags);str(o->unit);
        printf("},\n");
    }
    puts("EMPTY,];");
}
static void children(const AVClass *c,int n){
    void *it=NULL;
    for(int i=0;i<n;i++)assert(c->child_class_iterate(&it));
    assert(!c->child_class_iterate(&it));
}
int main(int argc, char **argv) {
    // 批量检查传入样片路径时仍执行全部校验，避免将生成的表格写入日志。
    if(argc>1&&strcmp(argv[1],"--verify")&&!freopen("/dev/null","w",stdout))return 1;
    _Static_assert(sizeof(AVOption)==64&&sizeof(AVIAMFParamDefinition)==48&&sizeof(AVIAMFLayer)==72&&sizeof(AVIAMFAudioElement)==48,"audio");
    _Static_assert(sizeof(AVIAMFSubmix)==56&&sizeof(AVIAMFSubmixElement)==48&&sizeof(AVIAMFSubmixLayout)==80&&sizeof(AVIAMFMixPresentation)==32,"mix");
    puts("// SPDX-License-Identifier: LGPL-2.1-or-later");
    puts("// 由 tests/abi_iamf.c 离线提取自 FFmpeg 9.1.git，版权归 FFmpeg 开发者所有。");
    options(av_iamf_param_definition_get_class(),"PARAM_OPTS");
    children(av_iamf_param_definition_get_class(),3);
    for(int i=0;i<3;i++){
        size_t size=0;
        AVIAMFParamDefinition *p=av_iamf_param_definition_alloc(i,3,&size);
        assert(p&&p->av_class==av_iamf_param_definition_get_class()&&p->type==i&&size==48+3*p->subblock_size);
        const size_t sizes[]={48,16,88};
        assert(p->subblock_size==sizes[i]);
        const AVIAMFMixGain *b=av_iamf_param_definition_get_subblock(p,2);
        options(b->av_class,(const char*[]){"GAIN_OPTS","DEMIX_OPTS","RECON_OPTS"}[i]);
        av_free(p);
    }
    AVIAMFAudioElement *a=av_iamf_audio_element_alloc();
    assert(a&&a->av_class==av_iamf_audio_element_get_class());
    options(a->av_class,"AUDIO_OPTS");
    children(a->av_class,1);
    a->demixing_info=av_iamf_param_definition_alloc(1,3,NULL);
    a->recon_gain_info=av_iamf_param_definition_alloc(2,3,NULL);
    AVIAMFLayer *l=av_iamf_audio_element_add_layer(a);
    assert(l&&a->layers[0]==l&&l->output_gain.den==1);
    options(l->av_class,"LAYER_OPTS");
    assert(av_iamf_audio_element_add_layer(a)&&a->nb_layers==2);
    av_iamf_audio_element_free(&a);
    assert(!a);
    AVIAMFMixPresentation *p=av_iamf_mix_presentation_alloc();
    assert(p&&p->av_class==av_iamf_mix_presentation_get_class());
    options(p->av_class,"PRESENT_OPTS");
    children(p->av_class,1);
    AVIAMFSubmix *s=av_iamf_mix_presentation_add_submix(p);
    assert(s&&s->default_mix_gain.den==1&&p->nb_submixes==1);
    options(s->av_class,"MIX_OPTS");
    children(s->av_class,3);
    s->output_mix_config=av_iamf_param_definition_alloc(0,1,NULL);
    assert(s->av_class->child_next(s,NULL)==s->output_mix_config);
    AVIAMFSubmixElement *e=av_iamf_submix_add_element(s);
    assert(e&&e->default_mix_gain.den==1&&s->nb_elements==1);
    options(e->av_class,"ELEMENT_OPTS");
    children(e->av_class,1);
    av_dict_set(&e->annotations,"en","audio",0);
    AVIAMFSubmixLayout *l2=av_iamf_submix_add_layout(s);
    assert(l2&&l2->layout_type==2&&l2->true_peak.den==1&&s->nb_layouts==1);
    options(l2->av_class,"LAYOUT_OPTS");
    av_iamf_mix_presentation_free(&p);
    assert(!p);
}

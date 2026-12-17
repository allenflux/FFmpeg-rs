/* 借助原工程的私有设备表，验证注册、遍历、列表所有权和双向控制，无需打开物理设备。
 * 需要完整的原工程源码和已配置的构建目录。F 指向原工程，B 指向运行过 configure 的构建目录。
 * 在本项目根目录执行 cargo build --offline --lib ，再运行
 * cc -I"$B" -I"$F" tests/private_device.c -Ltarget/debug -lffmpeg_rs -Wl,-rpath,"$PWD/target/debug" -o target/device_test
 * target/device_test
 * 对照原库时将 -Ltarget/debug -lffmpeg_rs 替换为原库目录和 -lavdevice -lavformat -lavcodec -lavutil，并配置对应动态库搜索路径。 */
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include <libavcodec/avcodec.h>
#include <libavdevice/avdevice.h>
#include <libavformat/demux.h>
#include <libavformat/mux.h>
#include <libavformat/avformat_internal.h>
#include <libavutil/mem.h>
#include <libavutil/hwcontext.h>
static int notify(AVFormatContext *ctx, int id, void *msg, size_t len){
    return ctx && msg && len==4 ? id : -1;
}
static int list(AVFormatContext *ctx, AVDeviceInfoList *list){
    assert(ctx);
    list->devices=av_mallocz(sizeof(*list->devices));
    list->devices[0]=av_mallocz(sizeof(AVDeviceInfo));
    list->devices[0]->device_name=av_strdup("sample");
    list->devices[0]->device_description=av_strdup("sample device");
    list->nb_devices=1;
    list->default_device=0;
    return 0;
}
static void stamp(AVFormatContext *ctx,int stream,int64_t *dts,int64_t *wall){
    *dts=stream+1; *wall=10;
}
static const AVClass ic={.class_name="sample mic",.item_name=av_default_item_name,.category=AV_CLASS_CATEGORY_DEVICE_AUDIO_INPUT};
static const AVClass oc={.class_name="sample screen",.item_name=av_default_item_name,.category=AV_CLASS_CATEGORY_DEVICE_VIDEO_OUTPUT};
static const FFInputFormat input={.p={.name="testmic",.flags=AVFMT_NOFILE,.priv_class=&ic},.get_device_list=list};
static const FFOutputFormat output={.p={.name="testdisp",.flags=AVFMT_NOFILE,.priv_class=&oc},.get_device_list=list,.control_message=notify,.get_output_timestamp=stamp};
int main(void){
    // 不伪造硬件上下文，只核对无设备时的分配和软件解码器能力查询。
    assert(!av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_NONE));
    AVHWFramesConstraints *caps=NULL;
    av_hwframe_constraints_free(&caps);
    assert(!caps);
    const AVCodec *pcm=avcodec_find_decoder(AV_CODEC_ID_PCM_S16LE);
    assert(pcm && !avcodec_get_hw_config(pcm,0));
    static const FFOutputFormat *const outs[]={&output,NULL};
    static const FFInputFormat *const ins[]={&input,NULL};
    avpriv_register_devices(outs,ins);
    assert(av_find_input_format("testmic")==&input.p);
    assert(av_guess_format("testdisp",NULL,NULL)==&output.p);
    /* 原库的设备遍历只返回静态编译的驱动，这里验证返回对象的类型。 */
    const AVInputFormat *in=av_input_audio_device_next(NULL);
    if(in) assert(AV_IS_INPUT_DEVICE(in->priv_class->category));
    in=av_input_video_device_next(NULL);
    if(in) assert(AV_IS_INPUT_DEVICE(in->priv_class->category));
    const AVOutputFormat *out=av_output_video_device_next(NULL);
    if(out) assert(AV_IS_OUTPUT_DEVICE(out->priv_class->category));
    out=av_output_audio_device_next(NULL);
    if(out) assert(AV_IS_OUTPUT_DEVICE(out->priv_class->category));
    AVDeviceInfoList *l=NULL;
    assert(avdevice_list_input_sources(&input.p,NULL,NULL,&l)==1);
    assert(!strcmp(l->devices[0]->device_name,"sample"));
    avdevice_free_list_devices(&l);
    assert(l==NULL);
    assert(avdevice_list_output_sinks(&output.p,NULL,NULL,&l)==1);
    avdevice_free_list_devices(&l);
    AVFormatContext *ctx=avformat_alloc_context();
    ctx->oformat=&output.p;
    assert(avdevice_list_devices(ctx,&l)==1);
    assert(l && l->default_device==0 && l->nb_devices==1);
    assert(!strcmp(l->devices[0]->device_description,"sample device"));
    avdevice_free_list_devices(&l);
    assert(!l);
    ctx->control_message_cb=notify;
    int msg=7;
    assert(avdevice_app_to_dev_control_message(ctx,42,&msg,4)==42);
    assert(avdevice_dev_to_app_control_message(ctx,12,&msg,4)==12);
    int64_t dts=0,wall=0;
    assert(av_get_output_timestamp(ctx,0,&dts,&wall)==0 && dts==1 && wall==10);
    ctx->oformat=NULL;
    avformat_free_context(ctx);
    puts("device ABI ok");
}

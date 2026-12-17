// SPDX-License-Identifier: LGPL-2.1-or-later
// 对照构建时未开启 Android、D3D11VA 与 QSV 的 9.1.git 基线，避免误报平台能力。
#include <libavutil/log.h>
#include <assert.h>
#include <libavcodec/jni.h>
#include <libavcodec/mediacodec.h>
struct AVD3D11VAContext;
struct AVQSVContext;
extern struct AVD3D11VAContext *av_d3d11va_alloc_context(void);
extern struct AVQSVContext *av_qsv_alloc_context(void);
int main(void){
    av_log_set_level(AV_LOG_QUIET);
    assert(av_jni_set_java_vm(NULL,NULL)==AVERROR(ENOSYS));
    assert(!av_jni_get_java_vm(NULL));
    assert(!av_mediacodec_alloc_context());
    assert(av_mediacodec_default_init(NULL,NULL,NULL)==AVERROR(ENOSYS));
    av_mediacodec_default_free(NULL);
    assert(av_mediacodec_release_buffer(NULL,0)==AVERROR(ENOSYS));
    assert(av_mediacodec_render_buffer_at_time(NULL,0)==AVERROR(ENOSYS));
    assert(!av_qsv_alloc_context()&&!av_d3d11va_alloc_context());
    AVCodecContext *c=avcodec_alloc_context3(avcodec_find_encoder_by_name("pcm_s16le"));
    assert(c&&avcodec_encode_reconfigure(c,NULL)==AVERROR(EINVAL));
    c->time_base=(AVRational){1,48000}; c->sample_rate=48000; c->sample_fmt=AV_SAMPLE_FMT_S16; c->ch_layout=(AVChannelLayout)AV_CHANNEL_LAYOUT_STEREO;
    assert(!avcodec_open2(c,NULL,NULL));
    AVDictionary *opts=NULL;
    assert(!av_dict_set(&opts,"bitrate","10",0));
    assert(avcodec_encode_reconfigure(c,&opts)==AVERROR(ENOSYS));
    assert(av_dict_count(opts)==1);
    av_dict_free(&opts);
    avcodec_free_context(&c);
}

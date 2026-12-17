#include <libavutil/ambient_viewing_environment.h>
#include <libavutil/detection_bbox.h>
#include <libavutil/dovi_meta.h>
#include <libavutil/downmix_info.h>
#include <libavutil/film_grain_params.h>
#include <libavutil/gain_map.h>
#include <libavutil/hdr_dynamic_metadata.h>
#include <libavutil/hdr_dynamic_vivid_metadata.h>
#include <libavutil/mastering_display_metadata.h>
#include <libavutil/raw_color_params.h>
#include <libavutil/stereo3d.h>
#include <libavutil/tdrdi.h>
#include <libavutil/video_enc_params.h>
#include <libavutil/video_hint.h>
#include <libavutil/mem.h>
#include <assert.h>
#include <stdio.h>
#include <stddef.h>

// 逐个列出非零默认值和偏移，核对 64 位布局，兼顾原头文件的内联访问器。
static void show(const char *name, void *p, size_t len) {
    assert(p && len > 0);
    printf("%s %zu", name, len);
    const unsigned char *data = p;
    for (size_t i=0;i<len;i++) if (data[i]) printf(" %zu=%u",i,data[i]);
    puts("");
    av_free(p);
}
#define SHOW(name, expr) do {n=0; void *p=(expr); show(#name,p,n);}while(0)
#define ALLOC(name) SHOW(name,av_##name##_alloc(&n))
int main(void) {
    size_t n=0;
    ALLOC(ambient_viewing_environment);
    ALLOC(content_light_metadata);
    ALLOC(dovi);
    ALLOC(dovi_metadata);
    ALLOC(dynamic_hdr_plus);
    ALLOC(dynamic_hdr_vivid);
    ALLOC(dynamic_hdr_smpte2094_app5);
    ALLOC(film_grain_params);
    ALLOC(gain_map_params);
    ALLOC(raw_color_params);
    SHOW(mastering_display_metadata, av_mastering_display_metadata_alloc_size(&n));
    SHOW(stereo3d,av_stereo3d_alloc_size(&n));
    SHOW(video_hint,av_video_hint_alloc(3,&n));
    SHOW(video_enc_params,av_video_enc_params_alloc(2,3,&n));
    SHOW(detection_bbox,av_detection_bbox_alloc(3,&n));
    SHOW(tdrdi,av_tdrdi_alloc(3,&n));
    SHOW(downmix_matrix,av_downmix_matrix_alloc(2,3,&n));
    printf("downmix %zu dovi %zu %zu %zu\n",sizeof(AVDownmixInfo),offsetof(AVDOVIMetadata,num_ext_blocks),offsetof(AVDOVIMetadata,ext_block_offset),offsetof(AVDOVIMetadata,ext_block_size));
    AVFrame *f=av_frame_alloc();
    assert(f);
    AVStereo3D *s=av_stereo3d_create_side_data(f);
    assert(s && s->horizontal_field_of_view.den==1);
    for(int i=0; i<9; ++i) assert(av_stereo3d_from_name(av_stereo3d_type_name(i))==i);
    assert(av_mastering_display_metadata_create_side_data(f)->white_point[1].den==1);
    assert(av_content_light_metadata_create_side_data(f));
    assert(av_film_grain_params_create_side_data(f));
    assert(av_dynamic_hdr_plus_create_side_data(f));
    assert(av_dynamic_hdr_vivid_create_side_data(f));
    assert(av_dynamic_hdr_smpte2094_app5_create_side_data(f));
    assert(av_ambient_viewing_environment_create_side_data(f));
    assert(av_raw_color_params_create_side_data(f));
    assert(av_gain_map_params_create_side_data(&f->side_data, &f->nb_side_data));
    AVDownmixInfo *dm=av_downmix_info_update_side_data(f);
    assert(dm && av_downmix_info_update_side_data(f)==dm);
    AVDetectionBBoxHeader *b=av_detection_bbox_create_side_data(f,3);
    assert(b && b->nb_bboxes==3);
    AVVideoEncParams *v=av_video_enc_params_create_side_data(f,1,5);
    assert(v && v->nb_blocks==5);
    AVVideoHint *vh=av_video_hint_create_side_data(f,6);
    assert(vh && vh->nb_rects==6);
    assert(!av_video_hint_alloc(SIZE_MAX,&n));
    av_frame_free(&f);
    AVDOVIMetadata *d=av_dovi_metadata_alloc(&n);
    d->num_ext_blocks=2; av_dovi_get_ext(d,1)->level=7;
    assert(av_dovi_find_level(d,7)==av_dovi_get_ext(d,1));
    av_free(d);
    return 0;
}

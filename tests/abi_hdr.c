// SPDX-License-Identifier: LGPL-2.1-or-later
// 对照 9.1.git 的动态 HDR T.35 负载、容量查询、截断和多窗口/多图像参数继承。
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include <libavutil/hdr_dynamic_metadata.h>
#include <libavutil/mem.h>
_Static_assert(sizeof(AVDynamicHDRPlus)==11304&&sizeof(AVDynamicHDRSmpte2094App5)==890,"HDR");
static void dump(const uint8_t *b,size_t n){for(size_t i=0;i<n;i++)printf("%02x",b[i]);puts("");}
int main(void){
    AVDynamicHDRPlus a={0},b={0};
    a.num_windows=2;
    a.targeted_system_display_maximum_luminance=(AVRational){1000,1};
    a.targeted_system_display_actual_peak_luminance_flag=1;
    a.num_rows_targeted_system_display_actual_peak_luminance=2;
    a.num_cols_targeted_system_display_actual_peak_luminance=2;
    for(int i=0;i<2;i++){
        AVHDRPlusColorTransformParams *w=&a.params[i];
        w->window_upper_left_corner_x=w->window_upper_left_corner_y=(AVRational){0,1};
        w->window_lower_right_corner_x=w->window_lower_right_corner_y=(AVRational){600,1};
        w->maxscl[0]=w->maxscl[1]=w->maxscl[2]=w->average_maxrgb=(AVRational){75,100};
        w->fraction_bright_pixels=(AVRational){1,5};
        w->num_distribution_maxrgb_percentiles=1;
        w->distribution_maxrgb[0]=(AVHDRPlusPercentile){90,{87654,100000}};
        w->tone_mapping_flag=1;
        w->knee_point_x=w->knee_point_y=(AVRational){1,2};
        w->num_bezier_curve_anchors=1;
        w->bezier_curve_anchors[0]=(AVRational){1,2};
        w->color_saturation_mapping_flag=1;
        w->color_saturation_weight=(AVRational){2,1};
        for(int j=0;j<2;j++)a.targeted_system_display_actual_peak_luminance[i][j]=(AVRational){i+j,15};
    }
    uint8_t *buf=NULL;
    size_t n=0,q=0;
    assert(!av_dynamic_hdr_plus_to_t35(&a,NULL,&q));
    assert(!av_dynamic_hdr_plus_to_t35(&a,&buf,&n)&&q==n);
    dump(buf,n);
    assert(!av_dynamic_hdr_plus_from_t35(&b,buf,n));
    assert(b.num_windows==2&&b.params[1].distribution_maxrgb[0].percentile.num==87654);
    q=n-1;
    assert(av_dynamic_hdr_plus_to_t35(&a,&buf,&q)==AVERROR_BUFFER_TOO_SMALL);
    assert(av_dynamic_hdr_plus_from_t35(&b,buf,q)<0);
    av_freep(&buf);
    AVDynamicHDRSmpte2094App5 c={0},d={0};
    c.application_version=1;
    c.minimum_application_version=1;
    c.has_custom_hdr_reference_white_flag=1;
    c.has_adaptive_tone_map_flag=1;
    c.hdr_reference_white=810;
    c.baseline_hdr_headroom=1337;
    c.num_alternate_images=2;
    c.gain_application_space_chromaticities_flag=3;
    c.has_common_component_mix_params_flag=1;
    c.has_common_curve_params_flag=1;
    c.component_mixing_type[0]=3;
    c.has_component_mixing_coefficient_flag[0][3]=1;
    c.component_mixing_coefficient[0][3]=400;
    c.gain_curve_num_control_points_minus_1[0]=c.gain_curve_num_control_points_minus_1[1]=2;
    c.gain_curve_control_points_x[0][1]=900;
    c.gain_curve_control_points_theta[1][2]=123;
    assert(!av_dynamic_hdr_smpte2094_app5_to_t35(&c,NULL,&q));
    assert(!av_dynamic_hdr_smpte2094_app5_to_t35(&c,&buf,&n)&&n==q);
    dump(buf,n);
    assert(!av_dynamic_hdr_smpte2094_app5_from_t35(&d,buf,n));
    assert(d.component_mixing_coefficient[1][3]==400&&d.gain_curve_control_points_x[1][1]==900&&d.gain_curve_control_points_theta[1][2]==123);
    buf[0]|=1;
    assert(av_dynamic_hdr_smpte2094_app5_from_t35(&d,buf,n)<0);
    av_free(buf);
}

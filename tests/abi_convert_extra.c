/* 复用 tests/abi_convert.c 的编译命令，换成本文件名即可。
 * 先链接原版，再链接 Rust 库，对比两次运行的标准输出。
 * 不依赖媒体样本，覆盖颜色空间、帧切片、多声道混音和符号指针的实际调用。
 */
#include <assert.h>
#include <errno.h>
#include <math.h>
#include <stdio.h>
#include <string.h>
#include <libavutil/avutil.h>
#include <libavutil/bprint.h>
#include <libavutil/csp.h>
#include <libavutil/display.h>
#include <libavutil/frame.h>
#include <libavutil/imgutils.h>
extern int avpriv_set_systematic_pal2(uint32_t pal[256], enum AVPixelFormat pix_fmt);
#include <libavutil/mem.h>
#include <libavutil/opt.h>
#include <libavutil/parseutils.h>
#include <libavutil/pixdesc.h>
#include <libavutil/pixelutils.h>
#include <libavutil/spherical.h>
#include <libswscale/swscale.h>
#include <libswresample/swresample.h>

static void colors(void) {
    const uint8_t *rgb;
    uint8_t rgba[4];
    int n = 0;
    while (av_get_known_color_name(n, &rgb)) {
        const char *s = av_get_known_color_name(n++, &rgb);
        assert(!av_parse_color(rgba, s, -1, NULL));
        assert(!memcmp(rgb, rgba, 3) && rgba[3] == 255);
    }
    assert(!av_parse_color(rgba, "orange@0.5", -1, NULL));
    assert(rgba[0] == 255 && rgba[1] == 165 && rgba[2] == 0 && rgba[3] == 127);
    printf("colors %d\n", n);
    for (int i = 1; i <= 6; ++i) {
        int x, y;
        assert(!av_chroma_location_enum_to_pos(&x, &y, i));
        assert((int)av_chroma_location_pos_to_enum(x,y) == i);
        assert(av_chroma_location_from_name(av_chroma_location_name(i)) == i);
    }
    assert(av_color_range_from_name("tv") == AVCOL_RANGE_MPEG);
    assert(av_color_primaries_from_name("vgamut") == AVCOL_PRI_V_GAMUT);
    assert(av_color_transfer_from_name("vlog") == AVCOL_TRC_V_LOG);
    assert(av_color_space_from_name("bt2020nc") == AVCOL_SPC_BT2020_NCL);
    assert(av_alpha_mode_from_name("straight") == AVALPHA_MODE_STRAIGHT);
    assert(av_csp_luma_coeffs_from_avcsp(AVCOL_SPC_BT709)->cr.num == 21260);
    for (int i = 0; i <= 256; i++) {
        const AVColorPrimariesDesc *d = av_csp_primaries_desc_from_id(i);
        if (d)
            printf("prim %d %d %d\n", i, av_csp_primaries_id_from_desc(d), d->prim.b.y.num);
        av_csp_trc_function t = av_csp_trc_func_from_id(i);
        av_csp_trc_function ti = av_csp_trc_func_inv_from_id(i);
        av_csp_eotf_function e = av_csp_itu_eotf(i);
        av_csp_eotf_function ei = av_csp_itu_eotf_inv(i);
        if (t) {
            assert(ti && fabs(ti(t(0.218)) - 0.218) < 1e-6);
            printf("trc %d %.9f %.9f %.3f %.3f\n", i, t(0.218),ti(0.819),
                   av_csp_approximate_trc_gamma(i),av_csp_approximate_eotf_gamma(i));
        }
        if (e) {
            double value[3] = {0.2,0.5,0.9};
            e(1000, 0.1, value);
            printf("eotf %d %.8f %.8f %.8f\n",i,value[0],value[1],value[2]);
            assert(ei);
            ei(1000, 0.1, value);
            assert(fabs(value[0] - 0.2) < 1e-6 && fabs(value[2] - 0.9) < 1e-6);
        }
    }
}

static void pixels(void) {
    uint8_t values[24] = {0}, *planes[] = {values,NULL,NULL,NULL};
    const uint8_t *src[] = {values,NULL,NULL,NULL};
    int lines[] = {12,0,0,0};
    uint16_t v16[3] = {3,5,8}, r16[3];
    uint32_t v32[3] = {23,47,89}, r32[3];
    const AVPixFmtDescriptor *d = av_pix_fmt_desc_get(AV_PIX_FMT_RGB24);
    av_write_image_line(v16,planes,lines,d,1,1,0,3);
    av_write_image_line2(v32,planes,lines,d,1,1,1,3,4);
    av_read_image_line(r16,src,lines,d,1,1,0,3,0);
    av_read_image_line2(r32,src,lines,d,1,1,1,3,0,4);
    assert(!memcmp(v16,r16,sizeof r16) && !memcmp(v32,r32,sizeof r32));
    int loss = 0;
    assert(av_find_best_pix_fmt_of_2(AV_PIX_FMT_YUV420P, AV_PIX_FMT_RGB24,
        AV_PIX_FMT_RGBA, 1, &loss) == AV_PIX_FMT_RGB24);
    assert(loss == FF_LOSS_ALPHA);
    assert(av_pix_fmt_swap_endianness(AV_PIX_FMT_GRAY16LE) == AV_PIX_FMT_GRAY16BE);
    assert(av_get_picture_type_char(AV_PICTURE_TYPE_B) == 'B');
    uint32_t palette[256];
    assert(!avpriv_set_systematic_pal2(palette, AV_PIX_FMT_GRAY8));
    uint8_t indices[2] = {10,20}, dest[8];
    sws_convertPalette8ToPacked24(indices,dest,2,(uint8_t *)palette);
    assert(dest[1] == 10 && dest[4] == 20);
    sws_convertPalette8ToPacked32(indices,dest,2,(uint8_t *)palette);
    assert(!memcmp(dest, palette+10,4) && !memcmp(dest+4,palette+20,4));
    av_pixelutils_sad_fn sad = av_pixelutils_get_sad_fn(2,2,0,NULL);
    uint8_t black[16] = {0}, gray[16];
    memset(gray, 3, 16);
    if (sad) assert(sad(black,4,gray,4) == 48);
    int32_t angle[9];
    av_display_rotation_set(angle,90.);
    assert(fabs(av_display_rotation_get(angle) + 90.)<1e-7);
    av_display_matrix_flip(angle,0,1);
    assert(fabs(av_display_rotation_get(angle) - 90.)<1e-7);
    size_t size, left,top,right,bottom;
    AVSphericalMapping *mapping = av_spherical_alloc(&size);
    assert(mapping && size == sizeof(*mapping) && mapping->projection == AV_SPHERICAL_RECTILINEAR);
    assert(av_spherical_from_name(av_spherical_projection_name(AV_SPHERICAL_CUBEMAP)) == AV_SPHERICAL_CUBEMAP);
    mapping->bound_left = mapping->bound_right = UINT32_MAX/4;
    av_spherical_tile_bounds(mapping, 320,240,&left,&top,&right,&bottom);
    printf("sphere %zu %zu %zu %zu\n",left,top,right,bottom);
    av_free(mapping);
}

static void slices(void) {
    SwsVector *v = sws_getGaussianVec(1.5,3.0);
    assert(v && v->length == 5);
    sws_scaleVec(v,2.);
    sws_normalizeVec(v,1.);
    printf("vector %.10f\n",v->coeff[2]);
    sws_freeVec(v);
    SwsFilter *filter = sws_getDefaultFilter(0,0,0,0,0,0,0);
    assert(filter && filter->lumH->length==1);
    sws_freeFilter(filter);
    SwsContext *s = sws_getContext(32,32,AV_PIX_FMT_GRAY8,32,32,AV_PIX_FMT_GRAY8,SWS_POINT,NULL,NULL,NULL);
    assert(s && *(const AVClass **)s == sws_get_class());
    AVFrame *in = av_frame_alloc(), *out = av_frame_alloc();
    assert(in && out);
    in->width = in->height = 32;
    in->format = AV_PIX_FMT_GRAY8;
    assert(!av_frame_get_buffer(in,0));
    for (int i=0; i<32; ++i)
        memset(in->data[0]+i*in->linesize[0],i,32);
    assert(!sws_frame_start(s,out,in));
    assert(sws_receive_slice_alignment(s)>0);
    assert(sws_receive_slice(s,0,32)==AVERROR(EAGAIN));
    assert(!sws_send_slice(s,0,32));
    assert(sws_receive_slice(s,0,32)>=0);
    sws_frame_end(s);
    for (int i=0; i<32; ++i)
        assert(out->data[0][i*out->linesize[0]+15]==i);
    uint8_t *p = out->data[0];
    out->crop_top = 2;
    out->crop_left = 3;
    assert(!av_frame_apply_cropping(out,AV_FRAME_CROP_UNALIGNED));
    assert(out->width==29 && out->height==30 && out->data[0]==p+2*out->linesize[0]+3);
    av_frame_free(&in);
    av_frame_free(&out);
    sws_freeContext(s);
}

static void mixing(void) {
    AVChannelLayout stereo = AV_CHANNEL_LAYOUT_STEREO, mono = AV_CHANNEL_LAYOUT_MONO;
    AVBPrint bp;
    av_bprint_init(&bp,0,AV_BPRINT_SIZE_UNLIMITED);
    av_channel_name_bprint(&bp,AV_CHAN_FRONT_LEFT);
    av_channel_description_bprint(&bp,AV_CHAN_FRONT_RIGHT);
    assert(!av_channel_layout_describe_bprint(&stereo,&bp));
    printf("channels %s\n",bp.str);
    av_bprint_finalize(&bp,NULL);
    double matrix[64*64]={0};
    assert(!swr_build_matrix2(&stereo,&mono,0.707,0.707,0,1,1,matrix,64,AV_MATRIX_ENCODING_NONE,NULL));
    assert(fabs(matrix[0]-0.5)<1e-6 && fabs(matrix[1]-0.5)<1e-6);
    SwrContext *s=NULL;
    assert(!swr_alloc_set_opts2(&s,&mono,AV_SAMPLE_FMT_FLT,48000,&stereo,AV_SAMPLE_FMT_FLT,48000,0,NULL));
    assert(*(const AVClass **)s == swr_get_class());
    double select[] = {1,0};
    int map[] = {1,0};
    assert(!swr_set_matrix(s,select,2));
    assert(!swr_set_channel_mapping(s,map));
    assert(!swr_init(s));
    assert(swr_next_pts(s,12000)==12000);
    float input[] = {0.1f,0.2f,0.3f,0.4f}, output[10]={0};
    const uint8_t *in[]={(uint8_t *)input};
    uint8_t *out[]={(uint8_t *)output};
    assert(!swr_inject_silence(s,5));
    assert(!swr_drop_output(s,3));
    int n=swr_convert(s,out,10,in,2);
    printf("mix %d %.3f %.3f %.3f %.3f\n",n,output[0],output[1],output[2],output[3]);
    assert(n==4 && !output[0] && !output[1] && output[2]==0.2f && output[3]==0.4f);
    swr_free(&s);
    assert(!swr_alloc_set_opts2(&s,&mono,AV_SAMPLE_FMT_FLT,44100,&mono,AV_SAMPLE_FMT_FLT,48000,0,NULL));
    assert(!swr_init(s));
    assert(!swr_set_compensation(s,1,4410));
    float tone[4800]={0}, result[5000]={0};
    in[0]=(uint8_t *)tone;
    out[0]=(uint8_t *)result;
    n=swr_convert(s,out,5000,in,4800);
    // 补偿距离耗尽时原版会切换回原步进，可能仍有一个待排空样本。
    assert(n > 0 && n < 5000);
    for (int i=0; i<4; i++) {
        out[0]=(uint8_t *)(result+n);
        int tail=swr_convert(s,out,5000-n,NULL,0);
        assert(tail>=0 && tail<=5000-n);
        if (!tail) break;
        n+=tail;
    }
    assert(n==4411);
    printf("compensation %d\n", n);
    swr_free(&s);
}

int main(void) {
    colors();
    pixels();
    slices();
    mixing();
    puts("convert extra ABI OK");
    return 0;
}

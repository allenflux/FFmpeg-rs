// SPDX-License-Identifier: LGPL-2.1-or-later
// 离线获取 FFmpeg 9.1.git 公开枚举数据，同时进行逐项 C ABI 对照。
// 使用 target/native/baseline 下的 include 和 lib，链接 -lavcodec -lavutil。
// 将程序的标准输出重定向到 src/avformat/decoder/catalog_data.rs。
// 再用相同头文件改链接 -lffmpeg_rs，运行时传入 --verify，比较标准输出，验证 Rust 查询结果。
// 不参与 Rust 构建或运行，目录描述已定义的格式，并不表示存在相应的编解码后端。
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include <stddef.h>
#include <libavcodec/avcodec.h>
#include <libavutil/pixdesc.h>

_Static_assert(sizeof(AVCodecDescriptor) == 48 && sizeof(AVProfile) == 16,"descriptor");
_Static_assert(sizeof(AVClass)==80 && offsetof(AVCodecContext, profile)==688,"class");

static void literal(const char *str) {
    if (!str) {
        printf("ptr::null()");
        return;
    }
    fputs("c\"", stdout);
    for (; *str; ++str) {
        unsigned char c = (unsigned char)*str;
        if (c == '\\' || c == '"') putchar('\\');
        if (c < 32 || c > 126) printf("\\x%02x", c);
        else putchar(c);
    }
    fputs("\".as_ptr()", stdout);
}

int main(int argc, char **argv) {
    // 批量检查传入样片路径时仍执行全部校验，避免将生成的表格写入日志。
    if(argc>1&&strcmp(argv[1],"--verify")&&!freopen("/dev/null","w",stdout))return 1;
    (void)argv;
    const AVCodecDescriptor *d = NULL;
    puts("// SPDX-License-Identifier: LGPL-2.1-or-later");
    puts("// 数据来自 FFmpeg 9.1.git (a969c0ca8a)，版权归 FFmpeg 项目贡献者所有。");
    puts("// 只读协议数据，提取与逐项验证方法见 tests/abi_codec_catalog.c。");
    puts("#[rustfmt::skip]\nstatic CATALOG: &[Descriptor] = &[");
    while ((d = avcodec_descriptor_next(d))) {
        assert(avcodec_descriptor_get(d->id) == d);
        assert(avcodec_descriptor_get_by_name(d->name) == d);
        assert(avcodec_get_type(d->id)==d->type);
        printf("    Descriptor{id:%u,kind:%d,name:",d->id,d->type);
        literal(d->name);
        fputs(",long_name:",stdout);
        literal(d->long_name);
        printf(",props:%d,mime_types:",d->props);
        if (d->mime_types) {
            fputs("[",stdout);
            for(int i=0;d->mime_types[i];++i) {
                literal(d->mime_types[i]);putchar(',');
            }
            fputs("ptr::null()].as_ptr()",stdout);
        }else fputs("ptr::null()",stdout);
        fputs(",profiles:",stdout);
        if(d->profiles) {
            fputs("[",stdout);
            for(const AVProfile *p=d->profiles;p->profile!=AV_PROFILE_UNKNOWN;++p){
                printf("Profile{id:%d,name:",p->profile);
                literal(p->name);fputs("},",stdout);
                assert(avcodec_profile_name(d->id,p->profile));
            }
            fputs("Profile{id:-99,name:ptr::null()}].as_ptr()",stdout);
        }else fputs("ptr::null()",stdout);
        puts("},");
    }
    puts("];\n#[rustfmt::skip]\nstatic SIDES: &[Name] = &[");
    for (int i=0;i<AV_PKT_DATA_NB;i++){
        fputs("    Name(",stdout);
        literal(av_packet_side_data_name(i));
        puts("),");
    }
    puts("];\n#[rustfmt::skip]\nstatic PIXELS: &[(u32,i32,i32,i32,bool)] = &[");
    AVCodecContext *ctx=avcodec_alloc_context3(NULL);
    assert(ctx);
    for (int i=0;i<AV_PIX_FMT_NB;i++) {
        const AVPixFmtDescriptor *p=av_pix_fmt_desc_get(i);
        int w=1,h=1,a[8]={0};
        ctx->pix_fmt=i;
        avcodec_align_dimensions2(ctx,&w,&h,a);
        int shift=p ? p->log2_chroma_w : 0, hw=p && (p->flags&AV_PIX_FMT_FLAG_HWACCEL);
        if (argc > 1) {
            // 复核时从 libavcodec 的实际对齐与格式选择接口反推色度偏移和硬件标志，
            // 避免依赖待测动态库中的 libavutil 描述符是否完整。
            int aligned=257, h2=1;
            avcodec_align_dimensions(ctx,&aligned,&h2);
            shift=0;
            while (shift<3 && 256+(a[0]<<shift)<aligned) ++shift;
            enum AVPixelFormat choices[]={i,0,AV_PIX_FMT_NONE};
            hw=avcodec_default_get_format(ctx,choices)!=i;
        }
        printf("    (0x%08x,%d,%d,%d,%s),\n",avcodec_pix_fmt_to_codec_tag(i),w,h,shift,hw?"true":"false");
    }
    puts("];\n#[rustfmt::skip]\nstatic SIDE_MAP: &[(i32,i32)] = &[");
    for (int i=0;i<AV_PKT_DATA_NB;i++) {
        uint8_t value=71;
        AVPacketSideData entry={.type=i,.size=1,.data=&value};
        AVFrameSideData **frame=NULL;
        int count=0;
        if(av_packet_side_data_to_frame(&frame,&count,&entry,0)<0) continue;
        assert(count==1 && *frame[0]->data==71);
        printf("    (%d,%d),\n",i,frame[0]->type);
        AVPacketSideData *roundtrip=NULL;
        int n=0;
        assert(!av_packet_side_data_from_frame(&roundtrip,&n,frame[0],0));
        assert(n==1 && roundtrip->type==entry.type && *roundtrip->data==71);
        av_packet_side_data_free(&roundtrip,&n);
        av_frame_side_data_free(&frame,&count);
    }
    puts("];");
    avcodec_free_context(&ctx);
    return 0;
}

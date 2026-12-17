// SPDX-License-Identifier: LGPL-2.1-or-later
// 用 9.1.git 原头链接 -lavcodec -lavutil，输出保存为 src/avformat/decoder/exif_tags.rs。
// 同样头文件改链接 -lffmpeg_rs 后，重复运行并逐字节比较结果。
#include <stdio.h>
#include <string.h>
#include <stdint.h>
#include <assert.h>
#include <libavcodec/exif.h>
int main(int argc, char **argv) {
    // 批量检查传入样片路径时仍执行全部校验，避免将生成的表格写入日志。
    if(argc>1&&strcmp(argv[1],"--verify")&&!freopen("/dev/null","w",stdout))return 1;
    _Static_assert(sizeof(AVExifMetadata)==16&&sizeof(AVExifEntry)==40,"EXIF layout");
    puts("// SPDX-License-Identifier: LGPL-2.1-or-later");
    puts("// 由 tests/abi_exif_tags.c 离线提取自 FFmpeg 9.1.git，版权归 FFmpeg 开发者所有。");
    puts("static TAGS: &[(u16, &CStr)] = &[");
    for(int id=0;id<65536;++id){
        const char *name=av_exif_get_tag_name(id);
        if(name){
            printf("    (0x%04x, c\"%s\"),\n",id,name);
            assert(av_exif_get_tag_id(name)==id);
        }
    }
    puts("];");
}

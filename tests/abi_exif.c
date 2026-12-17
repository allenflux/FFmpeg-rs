// SPDX-License-Identifier: LGPL-2.1-or-later
// 使用 9.1.git 头与原库、Rust 实现分别链接，对比全部五种前缀和字节序的序列化结果。
#include <stdio.h>
#include <string.h>
#include <stdint.h>
#include <assert.h>
#include <libavcodec/exif.h>
#include <libavutil/mem.h>
int main(void) {
    for(int i=1;i<=8;i++){
        int32_t m[9];
        assert(!av_exif_orientation_to_matrix(m,i)&&av_exif_matrix_to_orientation(m)==i);
    }
    AVExifMetadata m={0}, child={0};
    uint64_t width=4096, orientation=8;
    AVRational gps={1234,567};
    assert(!av_exif_set_entry(NULL,&m,0x112,AV_TIFF_SHORT,1,NULL,0,&orientation));
    assert(!av_exif_set_entry(NULL,&m,0x100,AV_TIFF_LONG,1,NULL,0,&width));
    assert(!av_exif_set_entry(NULL,&m,0x10f,AV_TIFF_STRING,6,NULL,0,"Rust!\0"));
    assert(!av_exif_set_entry(NULL,&child,2,AV_TIFF_RATIONAL,1,NULL,0,&gps));
    assert(!av_exif_set_entry(NULL,&m,0x8825,AV_TIFF_IFD,1,NULL,0,&child));
    av_exif_free(&child);
    for(int i=0;i<5;++i){
        AVBufferRef *b=NULL;
        assert(!av_exif_write(NULL,&m,&b,i));
        AVExifMetadata out={0};
        int n=av_exif_parse_buffer(NULL,b->data,b->size,&out,i);
        assert(n>0);
        printf("size=%zu pos=%d ",b->size,n);
        for(size_t j=0;j<b->size;++j)printf("%02x",b->data[j]);
        puts("");
        av_buffer_unref(&b);
        AVExifMetadata *copy=av_exif_clone_ifd(&out);
        assert(copy&&copy->count==4);
        av_exif_free(&out);
        AVDictionary *dict=NULL;
        assert(!av_exif_ifd_to_dict(NULL,copy,&dict));
        const AVDictionaryEntry *e=NULL;
        while((e=av_dict_iterate(dict,e)))printf("%s=%s\n",e->key,e->value);
        av_dict_free(&dict);
        AVExifEntry *item=NULL;
        assert(av_exif_get_entry(NULL,copy,2,1,&item)>0&&item->value.rat[0].den==567);
        assert(av_exif_remove_entry(NULL,copy,2,1)==1);
        assert(!av_exif_get_entry(NULL,copy,2,1,&item));
        av_exif_free(copy);
        av_free(copy);
    }
    av_exif_free(&m);
}

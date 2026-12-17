// 一次调用进程内核对内存上限、失败后的指针所有权及文件映射。
#define _POSIX_C_SOURCE 200809L
#include <assert.h>
#include <errno.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <libavutil/file.h>
#include <libavutil/mem.h>
#include <libavutil/error.h>
#include <libavutil/avstring.h>

static void arrays(void) {
    int values[257], count = 0, n = 0;
    int **list = NULL, *data = NULL;
    for (int i = 0; i < 257; i++) {
        values[i] = i * 3 + 5;
        if (i % 2) av_dynarray_add(&list, &count, &values[i]);
        else assert(!av_dynarray_add_nofree(&list, &count, &values[i]));
        int *dest = av_dynarray2_add((void **)&data, &n, sizeof(int),
                                     i % 3 ? (uint8_t *)&values[i] : NULL);
        assert(n == count && n == i + 1 && dest == &data[i]);
        if (i % 3 == 0) *dest = values[i];
    }
    assert(!memcmp(data, values, sizeof(values)));
    for (int i = 0; i < count; ++i) assert(list[i] == values + i);
    av_free(data);
    av_free(list);
}

static void memory(void) {
    unsigned cap = 0;
    uint8_t *v = NULL;
    for (unsigned i = 1; i < 20000; i *= 3) {
        v = av_fast_realloc(v, &cap, i);
        assert(v && cap >= i);
        printf("grow %u %u\n", i, cap);
        v[0] = 27;
        av_fast_malloc(&v, &cap, i);
        assert(v && v[0] == 27);
        av_fast_mallocz(&v, &cap, cap+1);
        assert(v);
        for (unsigned j = 0; j < cap; ++j) assert(!v[j]);
    }
    av_freep(&v);
    volatile size_t impossible = SIZE_MAX;
    assert(!v && !av_malloc_array(impossible, 4) && !av_calloc(3,impossible));
    v = av_calloc(4, 4);
    assert(v && !v[0] && !v[15]);
    v[0] = 79;
    v = av_realloc_array(v, 8, 4);
    v = av_realloc_f(v, 12, 4);
    v = av_realloc(v, 64);
    assert(v && v[0] == 79);
    assert(!av_reallocp_array(&v, 2, 8) && v && v[0] == 79);
    assert(!av_reallocp(&v, 0) && !v);
    v = av_malloc_array(2,8);
    assert(v);
    av_max_alloc(128);
    assert(!av_realloc(v,129));
    assert(av_reallocp_array(&v,3,64) == AVERROR(ENOMEM) && !v);
    cap = 0;
    v = av_fast_realloc(NULL, &cap, 126);
    assert(v && cap == 128 && !av_fast_realloc(v, &cap, 129) && !cap);
    av_freep(&v);
    av_max_alloc(INT_MAX);
    char *s = av_strndup("abcdef",3);
    assert(s && !strcmp(s,"abc"));
    av_free(s);
    uint8_t bytes[517] = "abc";
    av_memcpy_backptr(bytes + 3,3,514);
    for (int i = 0; i < 517; ++i) assert(bytes[i] == "abc"[i%3]);
}

static void mapping(const char *file) {
    uint8_t *in = NULL;
    size_t size = 0;
    assert(!av_file_map(file, &in, &size, 0, NULL));
    assert(size > 4096 && !memcmp(in+4, "ftyp", 4));
    FILE *f = tmpfile();
    assert(f && fwrite(in,1,4096,f) == 4096 && !fflush(f));
    void *shared = NULL;
    assert(av_file_map_shared(fileno(f), 0, &shared) == AVERROR(EINVAL) && !shared);
    assert(!av_file_map_shared(fileno(f),4096,&shared));
    assert(!memcmp(shared,in,4096));
    ((uint8_t *)shared)[16] = 0x5a;
    av_file_unmap_shared(shared,4096);
    assert(!fseek(f,16,SEEK_SET) && fgetc(f) == 0x5a);
    fclose(f);
    printf("file size %zu\n",size);
    av_file_unmap(in,size);
}
int main(int argc, char **argv) {
    assert(argc == 2);
    arrays();
    memory();
    mapping(argv[1]);
    return 0;
}

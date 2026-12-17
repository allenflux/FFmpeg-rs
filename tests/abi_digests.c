// 对同一段二进制数据分块喂入和一次性喂入，核对所有输出字节和上下文尺寸。
#include <assert.h>
#include <inttypes.h>
#include <stdio.h>
#include <string.h>
#include <libavutil/adler32.h>
#include <libavutil/hash.h>
#include <libavutil/hmac.h>
#include <libavutil/mem.h>
#include <libavutil/md5.h>
#include <libavutil/ripemd.h>
#include <libavutil/sha.h>
#include <libavutil/sha512.h>
#include <libavutil/murmur3.h>

static void emit(const uint8_t *p, unsigned n) {
    for (unsigned i = 0; i < n; ++i) printf("%02x", p[i]);
    putchar('\n');
}

#define CHECK(name, bits) do { \
    void *ctx = av_##name##_alloc(); \
    assert(ctx && !av_##name##_init(ctx, bits)); \
    for (int j = 0; j < len; j += 13) \
        av_##name##_update(ctx, src+j, len-j < 13 ? len-j : 13); \
    av_##name##_final(ctx, result); \
    emit(result, bits / 8); \
    av_free(ctx); \
} while (0)

// 使用原版公开长度自己分配内存。两端保留哨兵，确认初始化、更新和结束都没有越界。
static void check_guard(const uint8_t *buf, size_t n) {
    for (size_t i = 0; i < 16; ++i)
        assert(buf[i] == 0xa5 && buf[16+n+i] == 0xa5);
}

#define EXTERNAL(name, bytes, bits) do { \
    assert(av_##name##_size == bytes); \
    memset(storage, 0xa5, sizeof(storage)); \
    void *ctx = storage + 16; \
    assert(!av_##name##_init(ctx, bits)); \
    av_##name##_update(ctx, src, 1033); \
    av_##name##_final(ctx, result); \
    check_guard(storage, bytes); \
    emit(result, bits / 8); \
} while (0)

int main(void) {
    uint8_t src[1033], result[AV_HASH_MAX_SIZE], other[AV_HASH_MAX_SIZE];
    for (int j = 0; j < 1033; ++j) src[j] = (uint8_t)(j*j + 41*j + 17);
    printf("sizes %d %d %d %d\n", av_md5_size, av_sha_size, av_sha512_size, av_ripemd_size);
    _Alignas(16) uint8_t storage[240];
    EXTERNAL(sha, 120, 256);
    EXTERNAL(sha512, 208, 512);
    EXTERNAL(ripemd, 128, 320);
    assert(av_md5_size == 88);
    memset(storage, 0xa5, sizeof(storage));
    struct AVMD5 *manual = (struct AVMD5 *)(storage + 16);
    av_md5_init(manual);
    av_md5_update(manual, src, 1033);
    av_md5_final(manual, result);
    check_guard(storage, 88);
    emit(result, 16);
    int lengths[] = {0, 1, 15, 16, 55, 56, 63, 64, 65, 111, 112, 127, 128, 129, 1033};
    for (size_t i = 0; i < sizeof(lengths)/sizeof(*lengths); ++i) {
        int len = lengths[i], half = len / 2;
        printf("%d adler=%08x\n", len, av_adler32_update(1, src, len));
        struct AVMD5 *md = av_md5_alloc();
        assert(md);
        av_md5_init(md);
        av_md5_update(md, src, half);
        av_md5_update(md, src + half, len - half);
        av_md5_final(md, result);
        av_md5_sum(other, src, len);
        assert(!memcmp(other, result, 16));
        emit(result, 16);
        av_free(md);
        CHECK(sha, 160); CHECK(sha, 224); CHECK(sha, 256);
        CHECK(sha512, 224); CHECK(sha512, 256); CHECK(sha512, 384); CHECK(sha512, 512);
        CHECK(ripemd, 128); CHECK(ripemd, 160); CHECK(ripemd, 256); CHECK(ripemd, 320);
        struct AVMurMur3 *m = av_murmur3_alloc();
        assert(m);
        for (int seed = 0; seed < 2; ++seed) {
            if (seed) av_murmur3_init_seeded(m, UINT64_C(0x1246366594121315));
            else av_murmur3_init(m);
            av_murmur3_update(m, src, half);
            av_murmur3_update(m, src+half, len-half);
            av_murmur3_final(m, result);
            emit(result, 16);
        }
        av_free(m);
        AVHMAC *h = av_hmac_alloc(AV_HMAC_SHA256);
        assert(h);
        av_hmac_init(h, src, 80);
        av_hmac_update(h, src, half);
        av_hmac_update(h, src+half, len-half);
        assert(av_hmac_final(h, result, sizeof(result)) == 32);
        emit(result, 32);
        av_hmac_free(h);
        struct AVHashContext *hc = NULL;
        assert(!av_hash_alloc(&hc, "SHA256"));
        av_hash_init(hc);
        av_hash_update(hc, src, len);
        av_hash_final(hc, other);
        av_hash_init(hc);
        av_hash_update(hc, src, len);
        memset(result, 0xff, sizeof(result));
        av_hash_final_bin(hc, result, 40);
        assert(!memcmp(result, other, 32));
        emit(result, 40);
        av_hash_freep(&hc);
    }
    return 0;
}

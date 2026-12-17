/* Q31 变换回放。直接比较每个 32 位输出，不使用浮点容差。
 * 整数频谱系数允许按二进制补码回绕，宿主在栈上预留所有尾部工作区。 */
#include <libavutil/tx.h>
#include <assert.h>
#include <stdint.h>
#include <inttypes.h>
#include <stdio.h>

static void run(enum AVTXType kind, int inv, int n, float gain, int amplitude) {
    _Alignas(64) int32_t in[4096], out[4096];
    AVTXContext *ctx = NULL;
    av_tx_fn tx = NULL;
    for (int i = 0; i < 4096; i++) {
        in[i] = (int32_t)((uint32_t)((i * 131 + 23) % 47 - 19) * (uint32_t)amplitude);
        out[i] = -777;
    }
    assert(av_tx_init(&ctx, &tx, kind, inv, n, &gain, AV_TX_UNALIGNED) == 0);
    int complex_input = kind == AV_TX_INT32_FFT || (kind == AV_TX_INT32_RDFT && inv);
    tx(ctx, out, in, (complex_input ? 2 : 1) * sizeof(int32_t));
    int len = n;
    if (kind == AV_TX_INT32_FFT || (kind >= AV_TX_INT32_DCT && inv)) len = 2 * n;
    if (kind == AV_TX_INT32_RDFT && !inv) len = n + 2;
    uint64_t h = UINT64_C(14695981039346656037);
    for (int i = 0; i < len; i++) h = (h ^ (uint32_t)out[i]) * UINT64_C(1099511628211);
    printf("%d/%d/%d/%g/%d %016" PRIx64 "\n", kind, inv, n, gain, amplitude, h);
    av_tx_uninit(&ctx);
    assert(!ctx);
}

int main(void) {
    const int amplitude[] = {1, 10033, 91234567};
    const float gain[] = {.5f, 1.f, -.75f};
    for (int inv = 0; inv < 2; inv++) {
        /* 同时覆盖奇数基数、互素长度分解和分裂基数。 */
        for (int n = 2; n <= 128; n++)
            for (int i = 0; i < 3; i++)
                run(AV_TX_INT32_FFT, inv, n, 1.f, amplitude[i]);
        for (int n = 4; n <= 1024; n *= 2)
            for (int i = 0; i < 3; i++)
                for (int j = 0; j < 3; j++) {
                    run(AV_TX_INT32_FFT, inv, n, gain[j], amplitude[i]);
                    run(AV_TX_INT32_MDCT, inv, n, gain[j], amplitude[i]);
                    run(AV_TX_INT32_RDFT, inv, n, gain[j], amplitude[i]);
                    /* DCT-III 的前向差分需要有符号加减的余量。 */
                    if (i < 2) run(AV_TX_INT32_DCT, inv, n, gain[j], amplitude[i]);
                    if (n <= 64) {
                        run(AV_TX_INT32_DCT_I, inv, n, gain[j], amplitude[i]);
                        run(AV_TX_INT32_DST_I, inv, n, gain[j], amplitude[i]);
                    }
                }
    }
    return 0;
}

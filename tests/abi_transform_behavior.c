/*
 * 9.1.git AVTX 调用回放。两次链接使用相同的输入，比较所有有效输出样本，
 * 以及 RDFT 逆变换和 DCT-II/III 在输入工作区内留下的值。
 */
#include <libavutil/tx.h>
#include <assert.h>
#include <inttypes.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

static uint64_t samples(const double *p, int count, int stride) {
    /* 屏蔽不同 FFT 分解方式造成的浮点尾差，半个百万分之一为量化步长的一半。 */
    uint64_t h = UINT64_C(14695981039346656037);
    for (int i = 0; i < count; i++) {
        double x = p[i * stride];
        assert(isfinite(x) && fabs(x) < 1e8);
        h = (h ^ (uint64_t)llround(x * 1e6)) * UINT64_C(1099511628211);
    }
    return h;
}

static void run(enum AVTXType type, int inverse, int n, int flags, int stride, double gain) {
    _Alignas(64) double input[1024], output[1024];
    AVTXContext *ctx = NULL;
    av_tx_fn tx = NULL;
    int status = av_tx_init(&ctx, &tx, type, inverse, n, &gain, flags | AV_TX_UNALIGNED);
    printf("%d/%d/%d/%d/%d/%g = %d", type, inverse, n, flags, stride, gain, status);
    if (status < 0) {
        assert(!ctx);
        puts("");
        return;
    }
    assert(ctx && tx);
    int inplace = !!(flags & AV_TX_INPLACE);
    int mdct = type == AV_TX_DOUBLE_MDCT;
    int rdft = type == AV_TX_DOUBLE_RDFT;
    int partial = flags & (AV_TX_REAL_TO_REAL | AV_TX_REAL_TO_IMAGINARY);
    int written = n, overwritten = 0;
    if (mdct && (flags & AV_TX_FULL_IMDCT)) written *= 2;
    if (rdft && !inverse)
        written = partial ? n / 2 + (partial == AV_TX_REAL_TO_REAL ? 1 : -1) : n + 2;
    if (rdft && inverse) overwritten = n;
    if (!mdct && !rdft && inverse) written *= 2;
    if (type == AV_TX_DOUBLE_DCT) overwritten = written + inverse;
    for (int iteration = 0; iteration < 2; iteration++) {
        for (int i = 0; i < 1024; i++) {
            input[i] = ((i * 131 + 23 + iteration * 7) % 47) - 19;
            output[i] = -777;
        }
        double *dst = inplace ? input : output;
        tx(ctx, dst, input, stride * sizeof(double));
        printf(" %016" PRIx64, samples(dst, written, mdct && !inverse ? stride : 1));
        if (overwritten && !inplace)
            printf("/%016" PRIx64, samples(input, overwritten, 1));
    }
    puts("");
    av_tx_uninit(&ctx);
    assert(!ctx);
}

int main(void) {
    const double gains[] = {0.5, 0.75, -1.5, 2.};
    const int sizes[] = {4, 6, 8, 10, 12, 14, 16, 20, 24, 28, 32, 40, 48, 64};
    for (unsigned i = 0; i < sizeof(sizes) / sizeof(*sizes); i++) {
        int n = sizes[i];
        for (unsigned j = 0; j < sizeof(gains) / sizeof(*gains); j++) {
            double gain = gains[j];
            for (int step = 1; step <= 3; step++) {
                for (int inv = 0; inv < 2; inv++) {
                    run(AV_TX_DOUBLE_MDCT, inv, n, 0, step, gain);
                    run(AV_TX_DOUBLE_RDFT, inv, n, 0, step * (inv + 1), gain);
                    run(AV_TX_DOUBLE_DCT, inv, n, 0, step, gain);
                    run(AV_TX_DOUBLE_DCT_I, inv, n, 0, step, gain);
                    run(AV_TX_DOUBLE_DST_I, inv, n, 0, step, gain);
                }
                run(AV_TX_DOUBLE_RDFT, 0, n, AV_TX_REAL_TO_REAL, step, gain);
                run(AV_TX_DOUBLE_RDFT, 0, n, AV_TX_REAL_TO_IMAGINARY, step, gain);
            }
            /* 完整逆变换按头文件使用连续输出。 */
            run(AV_TX_DOUBLE_MDCT, 1, n, AV_TX_FULL_IMDCT, 1, gain);
            run(AV_TX_DOUBLE_RDFT, 1, n, AV_TX_INPLACE, 2, gain);
            run(AV_TX_DOUBLE_DCT, 1, n, AV_TX_INPLACE, 1, gain);
            run(AV_TX_DOUBLE_DCT_I, 0, n, AV_TX_INPLACE, 1, gain);
            run(AV_TX_DOUBLE_DST_I, 0, n, AV_TX_INPLACE, 1, gain);
        }
    }
    run(AV_TX_DOUBLE_MDCT, 0, 8, AV_TX_FULL_IMDCT, 1, 1.);
    run(AV_TX_DOUBLE_MDCT, 0, 8, AV_TX_INPLACE, 1, 1.);
    run(AV_TX_DOUBLE_RDFT, 1, 8, AV_TX_REAL_TO_REAL, 1, 1.);
    run(AV_TX_DOUBLE_RDFT, 0, 8, AV_TX_REAL_TO_IMAGINARY | AV_TX_REAL_TO_REAL, 1, 1.);
    return 0;
}

// SPDX-License-Identifier: LGPL-2.1-or-later
/* 私有头不会由 make install 安装。默认声明取自 FFmpeg 9.1.git。
 * 在原版配置目录和源码目录可用时，增加下列参数即可直接使用原版头文件。
 * -DFFMPEG_PRIVATE_HEADERS -Itarget/native -Itarget/native/src -Wno-deprecated-declarations
 */
#include <assert.h>
#include <inttypes.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <libavutil/cpu.h>
#include <libavutil/mem.h>

#ifdef FFMPEG_PRIVATE_HEADERS
#include <libavutil/fixed_dsp.h>
#include <libavutil/float_dsp.h>
#include <libavutil/lls.h>
#include <libavutil/slicethread.h>
#include <libavutil/xga_font_data.h>
#else
typedef struct AVFixedDSPContext {
    void (*vector_fmul_window_scaled)(int16_t *, const int32_t *, const int32_t *, const int32_t *, int, uint8_t);
    void (*vector_fmul_window)(int32_t *, const int32_t *, const int32_t *, const int32_t *, int);
    void (*vector_fmul)(int *, const int *, const int *, int);
    void (*vector_fmul_reverse)(int *, const int *, const int *, int);
    void (*vector_fmul_add)(int *, const int *, const int *, const int *, int);
    int (*scalarproduct_fixed)(const int *, const int *, int);
    void (*butterflies_fixed)(int *restrict, int *restrict, int);
} AVFixedDSPContext;
AVFixedDSPContext *avpriv_alloc_fixed_dsp(int strict);

typedef struct AVFloatDSPContext {
    void (*vector_fmul)(float *, const float *, const float *, int);
    void (*vector_fmac_scalar)(float *, const float *, float, int);
    void (*vector_dmac_scalar)(double *, const double *, double, int);
    void (*vector_fmul_scalar)(float *, const float *, float, int);
    void (*vector_dmul_scalar)(double *, const double *, double, int);
    void (*vector_fmul_window)(float *, const float *, const float *, const float *, int);
    void (*vector_fmul_add)(float *, const float *, const float *, const float *, int);
    void (*vector_fmul_reverse)(float *, const float *, const float *, int);
    void (*butterflies_float)(float *restrict, float *restrict, int);
    float (*scalarproduct_float)(const float *, const float *, int);
    void (*vector_dmul)(double *, const double *, const double *, int);
    double (*scalarproduct_double)(const double *, const double *, size_t);
} AVFloatDSPContext;
AVFloatDSPContext *avpriv_float_dsp_alloc(int strict);

#define MAX_VARS 32
#define MAX_VARS_ALIGN 36
typedef struct LLSModel {
    _Alignas(32) double covariance[MAX_VARS_ALIGN][MAX_VARS_ALIGN];
    _Alignas(32) double coeff[MAX_VARS][MAX_VARS];
    double variance[MAX_VARS];
    int indep_count;
    void (*update_lls)(struct LLSModel *, const double *);
    double (*evaluate_lls)(struct LLSModel *, const double *, int);
} LLSModel;
void avpriv_init_lls(LLSModel *, int);
void avpriv_solve_lls(LLSModel *, double, unsigned short);
const uint8_t *avpriv_cga_font_get(void);
const uint8_t *avpriv_vga16_font_get(void);

typedef struct AVSliceThread AVSliceThread;
int avpriv_slicethread_create(AVSliceThread **, void *, void (*)(void *, int, int, int, int),
                              void (*)(void *), int);
void avpriv_slicethread_execute(AVSliceThread *, int, int);
void avpriv_slicethread_free(AVSliceThread **);
#endif

enum { N = 64 };
/* 定点乘积使用有符号 Q31 舍入。输入留出累加余量，避免有符号溢出。 */
static int q31(int64_t v) {
    return (int)((v + INT64_C(0x40000000)) >> 31);
}

static void fixed_dsp(int strict) {
    AVFixedDSPContext *d = avpriv_alloc_fixed_dsp(strict);
    _Alignas(64) int a[N], b[N], c[N], w[2*N], out[2*N];
    _Alignas(64) int16_t pcm[2*N];
    int64_t dot = 0;
    assert(d && d->vector_fmul && d->vector_fmul_add && d->vector_fmul_reverse);
    assert(d->vector_fmul_window && d->vector_fmul_window_scaled);
    assert(d->scalarproduct_fixed && d->butterflies_fixed);
    for (int i = 0; i < N; ++i) {
        a[i] = (i - 31) * 4100003;
        b[i] = ((i * 23) % 37 - 18) * 1777717;
        c[i] = 97 * i - 1881;
        dot += (int64_t)a[i] * b[i];
    }
    for (int i = 0; i < 2*N; ++i)
        w[i] = 0x40000000 + (i - N) * 7900001;

    d->vector_fmul(out, a, b, N);
    for (int i = 0; i < N; ++i) assert(out[i] == q31((int64_t)a[i] * b[i]));
    d->vector_fmul_reverse(out, a, b, N);
    for (int i = 0; i < N; ++i) assert(out[i] == q31((int64_t)a[i] * b[N-1-i]));
    d->vector_fmul_add(out, a, b, c, N);
    for (int i = 0; i < N; ++i) assert(out[i] == q31((int64_t)a[i] * b[i]) + c[i]);
    assert(d->scalarproduct_fixed(a, b, N) == q31(dot));
    d->vector_fmul_window(out, a, b, w, N);
    for (int i = 0; i < N; ++i) {
        int64_t x = a[i], y = b[N-1-i];
        int j = 2*N-1-i;
        assert(out[i] == q31(x * w[j] - y * w[i]));
        assert(out[j] == q31(x * w[i] + y * w[j]));
    }
    /* 同一窗口同时覆盖不移位、限幅和保留低幅度细节的情况。 */
    for (unsigned bits = 0; bits <= 16; bits += 8) {
        int bias = (1 << bits) / 2, saturated = 0;
        d->vector_fmul_window_scaled(pcm, a, b, w, N, bits);
        for (int i = 0; i < 2*N; ++i) {
            int v = (out[i] + bias) >> bits;
            if (v > INT16_MAX || v < INT16_MIN) ++saturated;
            assert(pcm[i] == (v > INT16_MAX ? INT16_MAX : v < INT16_MIN ? INT16_MIN : v));
        }
        printf("fixed %d bits=%u clipped=%d pcm=%d,%d\n", strict, bits, saturated, pcm[0], pcm[2*N-1]);
    }
    memcpy(out, a, sizeof(a));
    memcpy(out + N, b, sizeof(b));
    d->butterflies_fixed(out, out + N, N);
    for (int i = 0; i < N; ++i) {
        assert(out[i] == a[i] + b[i]);
        assert(out[N+i] == a[i] - b[i]);
    }
    printf("fixed %d dot=%d butterfly=%d,%d\n", strict, q31(dot), out[0], out[N]);
    av_freep(&d);
    assert(!d);
    av_freep(&d);
}

/* 所有数都可用二进制精确表示，向量化与标量计算须逐元素完全一致。 */
static void float_dsp(int strict) {
    AVFloatDSPContext *d = avpriv_float_dsp_alloc(strict);
    _Alignas(64) float a[N], b[N], w[2*N], out[2*N];
    _Alignas(64) double x[N], y[N], z[N];
    double dot = 0;
    assert(d && d->vector_fmul && d->vector_dmul && d->vector_fmul_window);
    assert(d->vector_fmul_scalar && d->vector_dmul_scalar && d->vector_fmac_scalar && d->vector_dmac_scalar);
    assert(d->vector_fmul_add && d->vector_fmul_reverse && d->butterflies_float);
    assert(d->scalarproduct_float && d->scalarproduct_double);
    for (int i = 0; i < N; ++i) {
        x[i] = a[i] = (i - N/2) / 8.0f;
        y[i] = b[i] = ((i * 7) % 17 - 8) / 16.0f;
        dot += x[i] * y[i];
    }
    for (int i = 0; i < 2*N; ++i) w[i] = (i+1) / 128.0f;
    d->vector_fmul(out, a, b, N);
    d->vector_dmul(z, x, y, N);
    for (int i = 0; i < N; ++i) assert(out[i] == a[i]*b[i] && z[i] == x[i]*y[i]);
    d->vector_fmul_scalar(out, a, -0.25f, N);
    d->vector_dmul_scalar(z, x, -0.25, N);
    for (int i = 0; i < N; ++i) assert(out[i] == -x[i]/4 && z[i] == -x[i]/4);
    d->vector_fmac_scalar(out, b, 1.5f, N);
    d->vector_dmac_scalar(z, y, 1.5, N);
    for (int i = 0; i < N; ++i) assert(out[i] == -x[i]/4 + y[i]*1.5 && z[i] == out[i]);
    d->vector_fmul_reverse(out, a, b, N);
    for (int i = 0; i < N; ++i) assert(out[i] == a[i]*b[N-1-i]);
    d->vector_fmul_add(out, a, b, w, N);
    for (int i = 0; i < N; ++i) assert(out[i] == a[i]*b[i] + w[i]);
    d->vector_fmul_window(out, a, b, w, N);
    for (int i = 0; i < N; ++i) {
        int j = 2*N-1-i;
        assert(out[i] == a[i]*w[j] - b[N-1-i]*w[i]);
        assert(out[j] == a[i]*w[i] + b[N-1-i]*w[j]);
    }
    assert(d->scalarproduct_float(a, b, N) == dot);
    assert(d->scalarproduct_double(x, y, N) == dot);
    printf("float %d dot=%g window=%g,%g\n", strict, dot, out[0], out[2*N-1]);
    d->butterflies_float(a, b, N);
    for (int i = 0; i < N; ++i) assert(a[i] == x[i]+y[i] && b[i] == x[i]-y[i]);
    /* 单精度无法保留这部分尾数，单独验证四个双精度入口没有降精度。 */
    x[0] += 0x1p-32;
    assert(d->scalarproduct_double(x, y, N) == dot + y[0]*0x1p-32);
    d->vector_dmul(z, x, y, N);
    assert(z[0] == x[0]*y[0]);
    d->vector_dmul_scalar(z, x, 0.5, N);
    assert(z[0] == x[0]/2);
    d->vector_dmac_scalar(z, x, 0.25, N);
    assert(z[0] == x[0]*0.75);
    av_freep(&d);
    assert(!d);
}

static void least_squares(void) {
    LLSModel m;
    _Alignas(32) double sample[MAX_VARS_ALIGN] = {0};
    memset(&m, 0xa5, sizeof(m));
    avpriv_init_lls(&m, 3);
    assert(m.indep_count == 3 && m.update_lls && m.evaluate_lls);
    assert(m.covariance[0][0] == 0 && m.variance[2] == 0 && m.coeff[2][2] == 0);
    /* 三列正交，每列平方和为 4。常量残差 1/4 与这些列均不相关。 */
    for (int i = 0; i < 4; ++i) {
        sample[1] = i & 1 ? -1 : 1;
        sample[2] = i & 2 ? -1 : 1;
        sample[3] = sample[1] * sample[2];
        sample[0] = 2*sample[1] - 3*sample[2] + sample[3]/2 + 0.25;
        m.update_lls(&m, sample);
    }
    assert(m.covariance[0][0] == 53.25 && m.covariance[0][1] == 8);
    assert(m.covariance[0][2] == -12 && m.covariance[0][3] == 2);
    m.variance[0] = 99;
    avpriv_solve_lls(&m, 1e-9, 1);
    assert(m.variance[0] == 99 && m.variance[1] == 1.25 && m.variance[2] == 0.25);
    avpriv_solve_lls(&m, 1e-9, 0);
    assert(m.variance[0] == 37.25);
    assert(m.coeff[2][0] == 2 && m.coeff[2][1] == -3 && m.coeff[2][2] == 0.5);
    sample[1] = 2;
    sample[2] = 3;
    sample[3] = -2;
    const double predicted[] = {4, -5, -6};
    for (int i = 0; i < 3; ++i) {
        double value = m.evaluate_lls(&m, sample + 1, i);
        assert(value == predicted[i]);
        printf("lls order=%d prediction=%g variance=%g\n", i, value, m.variance[i]);
    }

    /* 完全相关的输入触发阈值分支，初始化同一块内存时旧模型必须清空。 */
    avpriv_init_lls(&m, 2);
    assert(m.indep_count == 2 && m.variance[0] == 0 && m.coeff[2][1] == 0);
    sample[0] = 7.5;
    sample[1] = sample[2] = 1;
    sample[3] = 0;
    m.update_lls(&m, sample);
    avpriv_solve_lls(&m, 1e-8, 0);
    assert(m.variance[1] == 0 && m.coeff[1][1] == 0 && m.evaluate_lls(&m, sample + 1, 1) == 7.5);

    /* 最大阶数同时验证矩阵行步长和两端系数，末尾为 SIMD 所需的零填充。 */
    avpriv_init_lls(&m, MAX_VARS);
    for (int i = 0; i < MAX_VARS; ++i) {
        memset(sample, 0, sizeof(sample));
        sample[0] = 2 * (i - 16);
        sample[i+1] = 2;
        m.update_lls(&m, sample);
    }
    avpriv_solve_lls(&m, 1e-9, MAX_VARS-1);
    for (int i = 0; i < MAX_VARS; ++i) {
        assert(m.coeff[MAX_VARS-1][i] == i-16);
        sample[i+1] = 1;
    }
    double value = m.evaluate_lls(&m, sample + 1, MAX_VARS-1);
    assert(value == -16 && m.variance[MAX_VARS-1] == 0);
    printf("lls full=%d prediction=%g\n", m.indep_count, value);
}

/* 只读静态数据由库持有。检查两次取址一致，遍历 256 个字形的每一行。 */
static uint64_t font_digest(const uint8_t *p, unsigned height) {
    uint64_t hash = UINT64_C(14695981039346656037);
    for (unsigned i = 0; i < 256*height; ++i)
        hash = (hash ^ p[i]) * UINT64_C(1099511628211);
    return hash;
}

static void fonts(void) {
    const uint8_t *cga = avpriv_cga_font_get();
    const uint8_t *vga = avpriv_vga16_font_get();
    assert(cga && vga && cga != vga);
    assert(cga == avpriv_cga_font_get() && vga == avpriv_vga16_font_get());
    uint64_t a = font_digest(cga, 8);
    uint64_t b = font_digest(vga, 16);
    printf("font cga=%016" PRIx64 " vga16=%016" PRIx64 "\n", a, b);
    assert(a == UINT64_C(0xd9dbbc3df2c7b6b6));
    assert(b == UINT64_C(0xcdda50985ef51571));
}

enum { MAX_JOBS = 71 };
typedef struct {
    pthread_t caller;
    int jobs, active, use_main;
    atomic_int main_calls, caller_jobs, seen[MAX_JOBS], thread_used[2];
} SliceState;

static void slice_worker(void *opaque, int job, int tid, int jobs, int threads) {
    SliceState *s = opaque;
    assert(jobs == s->jobs && threads == s->active);
    assert(job >= 0 && job < jobs && tid >= 0 && tid < threads);
    assert(atomic_fetch_add(&s->seen[job], 1) == 0);
    atomic_fetch_add(&s->thread_used[tid], 1);
    if (pthread_equal(s->caller, pthread_self())) {
        assert(!s->use_main);
        atomic_fetch_add(&s->caller_jobs, 1);
    }
}

static void slice_main(void *opaque) {
    SliceState *s = opaque;
    assert(s->use_main && pthread_equal(s->caller, pthread_self()));
    atomic_fetch_add(&s->main_calls, 1);
}

static void slices(int with_main) {
    AVSliceThread *pool = NULL;
    SliceState s = {0};
    s.caller = pthread_self();
    int requested = av_cpu_count() > 1 ? 2 : 1;
    int n = avpriv_slicethread_create(&pool, &s, slice_worker, with_main ? slice_main : NULL, requested);
    assert(n == requested && pool);
    int total = 0, mains = 0;
    /* 旧版回调无返回码。验证任务恰好执行一次，不固定并发执行的先后顺序。 */
    for (int pass = 0; pass < 12; ++pass) {
        s.jobs = pass % 3 == 0 ? 1 : pass % 3 == 1 ? 2 : MAX_JOBS;
        s.active = s.jobs < n ? s.jobs : n;
        s.use_main = with_main && (pass & 1);
        s.caller_jobs = 0;
        for (int j = 0; j < MAX_JOBS; ++j) s.seen[j] = 0;
        for (int i = 0; i < n; ++i) s.thread_used[i] = 0;
        avpriv_slicethread_execute(pool, s.jobs, pass & 1);
        for (int j = 0; j < MAX_JOBS; ++j) assert(s.seen[j] == (j < s.jobs));
        for (int i = 0; i < n; ++i) assert((s.thread_used[i] > 0) == (i < s.active));
        assert((s.caller_jobs == 0) == s.use_main);
        mains += s.use_main;
        total += s.jobs;
        assert(s.main_calls == mains);
    }
    avpriv_slicethread_free(&pool);
    assert(!pool);
    avpriv_slicethread_free(&pool);
    assert(!pool && s.main_calls == mains);
    printf("slices threads=%d jobs=%d main=%d\n", n, total, mains);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    for (int strict = 0; strict <= 1; ++strict) {
        fixed_dsp(strict);
        float_dsp(strict);
    }
    least_squares();
    fonts();
    slices(0);
    slices(1);
    return 0;
}

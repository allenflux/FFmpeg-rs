// 使用公开的执行器和原始分片线程签名验证任务依赖、回调次数与线程回收。
#include <assert.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <libavutil/executor.h>

// 私有头不在 make install 范围内，声明取自同版本 libavutil/slicethread.h。
typedef struct AVSliceThread AVSliceThread;
int avpriv_slicethread_create2(AVSliceThread **, void *, int (*)(void *, int, int, int, int), int (*)(void *), int);
int avpriv_slicethread_execute2(AVSliceThread *, int, int);
void avpriv_slicethread_free(AVSliceThread **);

typedef struct Job { AVTask task; int index; } Job;
typedef struct State {
    AVExecutor *executor;
    Job jobs[8];
    int ready, count, order;
    atomic_int main_calls, seen[97];
} State;

static int higher(const AVTask *a, const AVTask *b) {
    return ((const Job *)a)->index > ((const Job *)b)->index;
}
static int ready(const AVTask *task, void *opaque) {
    return ((State *)opaque)->ready;
}
static int run(AVTask *task, void *local, void *opaque) {
    State *s = opaque;
    int i = ((Job *)task)->index;
    assert(*(int *)local == s->count);
    ++*(int *)local;
    ++s->count;
    if (i == 6) {
        // 从回调内再次提交，不允许递归进入回调本身。
        av_executor_execute(s->executor, &s->jobs[7].task);
        assert(s->count == 1);
    }
    s->order = s->order * 10 + i;
    return 0;
}
static int slice(void *opaque, int job, int thread, int jobs, int threads) {
    State *s = opaque;
    assert(job >= 0 && job < jobs && jobs == 97 && thread >= 0 && thread < threads);
    atomic_fetch_add(&s->seen[job], 1);
    return 0;
}
static int on_main(void *opaque) {
    atomic_fetch_add(&((State *)opaque)->main_calls, 1);
    return 0;
}
int main(void) {
    State s = {0};
    AVTaskCallbacks cb = {&s, sizeof(int), higher, ready, run};
    s.executor = av_executor_alloc(&cb, 0);
    assert(s.executor);
    for (int i = 0; i < 8; ++i) s.jobs[i].index = i;
    for (int i = 0; i < 7; ++i) av_executor_execute(s.executor, &s.jobs[i].task);
    assert(!s.count);
    s.ready = 1;
    av_executor_execute(s.executor, NULL);
    assert(s.count == 8 && s.order == 67543210);
    av_executor_free(&s.executor);
    assert(!s.executor);

    AVSliceThread *pool = NULL;
    int n = avpriv_slicethread_create2(&pool, &s, slice, on_main, 2);
    assert(n >= 1 && n <= 2 && pool);
    for (int i = 0; i < 16; ++i) {
        assert(avpriv_slicethread_execute2(pool, 97, i % 2) == 0);
        for (int j = 0; j < 97; ++j) assert(s.seen[j] == i + 1);
    }
    avpriv_slicethread_free(&pool);
    assert(!pool && s.main_calls == 8);
    printf("tasks=%d order=%d slices=%d main=%d\n", s.count, s.order, 16*97, (int)s.main_calls);
    return 0;
}

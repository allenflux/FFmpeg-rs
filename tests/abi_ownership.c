/* 两次链接完全相同的客户端。比较引用计数、写时复制、错误时的所有权与回调次数。
 * 仅检查公开字段之间的相对关系，不输出受 ASLR 影响的进程地址。 */
#include <assert.h>
#include <errno.h>
#include <limits.h>
#include <stdio.h>
#include <string.h>
#include <libavcodec/avcodec.h>
#include <libavutil/buffer.h>
#include <libavutil/frame.h>
#include <libavutil/mem.h>

static void release(void *opaque, uint8_t *data) {
    ++*(int *)opaque;
    av_buffer_default_free(NULL, data);
}

static char order[6];
static int events;
static void record(void *opaque, uint8_t *data) {
    assert(events < 5);
    order[events++] = *(char *)opaque;
    av_free(data);
}

static AVBufferRef *tag(char *label) {
    uint8_t *data = av_mallocz(80);
    assert(data);
    AVBufferRef *r = av_buffer_create(data, 80, record, label, 0);
    assert(r);
    return r;
}

static void callback_order(void) {
    /* 只在最后一个持有者释放时回调，且必须沿用原版对附加数据和主数据的释放顺序。 */
    AVPacket *p = av_packet_alloc();
    AVFrame *f = av_frame_alloc();
    assert(p && f);
    p->buf = tag("B"); p->data = p->buf->data; p->size = 16;
    p->opaque_ref = tag("O");
    AVPacket *q = av_packet_clone(p);
    assert(q);
    av_packet_free(&p);
    assert(!events);
    av_packet_free(&q);
    assert(events == 2);
    f->width = 4; f->height = 2; f->format = AV_PIX_FMT_GRAY8;
    f->buf[0] = tag("P"); f->data[0] = f->buf[0]->data; f->linesize[0] = 4;
    f->opaque_ref = tag("U");
    assert(av_frame_new_side_data_from_buf(f, AV_FRAME_DATA_A53_CC, tag("S")));
    AVFrame *g = av_frame_clone(f);
    assert(g);
    av_frame_free(&f);
    assert(events == 2);
    av_frame_free(&g);
    assert(events == 5);
    printf("released=%s\n", order);
}

static void buffers(void) {
    int calls = 0;
    uint8_t *data = av_malloc(19);
    assert(data);
    for (int i = 0; i < 19; ++i) data[i] = 100 + i;
    AVBufferRef *a = av_buffer_create(data, 19, release, &calls, AV_BUFFER_FLAG_READONLY);
    AVBufferRef *b = av_buffer_ref(a), *c = av_buffer_allocz(9);
    assert(a && b && c && !c->data[0] && !c->data[8]);
    assert(av_buffer_get_opaque(b) == &calls && av_buffer_get_ref_count(a) == 2);
    b->data += 6;
    b->size = 9;
    assert(!av_buffer_replace(&c, a));
    AVBufferRef *slot = c;
    assert(!av_buffer_replace(&c, b));
    assert(c->data == b->data && c->size == 9 && av_buffer_get_ref_count(c) == 3);
    printf("replace=%d ", slot == c);
    slot = c;
    assert(!av_buffer_realloc(&c, 9));
    printf("same=%d/%d/%d ", slot == c, c->data == b->data, av_buffer_get_ref_count(b));
    av_max_alloc(1);
    int ret = av_buffer_make_writable(&b);
    av_max_alloc(INT_MAX);
    assert(ret == AVERROR(ENOMEM) && b->data == data + 6 && !av_buffer_is_writable(b));
    slot = b;
    assert(!av_buffer_make_writable(&b) && av_buffer_is_writable(b));
    assert(b->data != a->data && !memcmp(b->data, data + 6, 9));
    printf("copy=%d/%d ", slot == b, av_buffer_get_ref_count(a));
    b->data[0] = 7;
    assert(a->data[6] == 106);
    assert(!av_buffer_replace(&c, NULL) && !c);
    assert(!av_buffer_is_writable(a) && !calls);
    av_buffer_unref(&a);
    assert(!a && calls == 1);
    slot = b;
    assert(!av_buffer_realloc(&b, 50) && b->size == 50 && b->data[0] == 7 && b->data[8] == 114);
    printf("grow=%d free=%d\n", slot == b, calls);
    assert(!av_buffer_realloc(&b, 3) && b->size == 3 && b->data[0] == 7);
    av_buffer_unref(&b);
    assert(!av_buffer_realloc(&b, 0) && b && !b->size);
    av_buffer_unref(&b);

    AVBufferPool *pool = av_buffer_pool_init(12, NULL);
    assert(pool);
    a = av_buffer_pool_get(pool);
    assert(a && a->size == 12);
    a->data[5] = 43;
    av_buffer_unref(&a);
    b = av_buffer_pool_get(pool);
    assert(b && b->data[5] == 43);
    av_buffer_pool_uninit(&pool);
    assert(!pool && b->data[5] == 43);
    av_buffer_unref(&b);
}

static void packet_sides(void) {
    AVPacketSideData *s = NULL;
    int n = 0;
    enum AVPacketSideDataType k = AV_PKT_DATA_NEW_EXTRADATA;
    AVPacketSideData *x = av_packet_side_data_new(&s, &n, k, 5, 0);
    assert(x && x->size == 5 && n == 1 && !x->data[5]);
    uint8_t *q = av_mallocz(7 + AV_INPUT_BUFFER_PADDING_SIZE);
    assert(q);
    *q = 99;
    assert(av_packet_side_data_add(&s, &n, k, q, 7, 0));
    x = (AVPacketSideData *)av_packet_side_data_get(s, n, k);
    assert(n == 1 && x && x->size == 7 && x->data == q);
    assert(av_packet_side_data_new(&s, &n, AV_PKT_DATA_A53_CC, 4, 0));
    av_packet_side_data_remove(s, &n, k);
    assert(n == 1 && s[0].type == AV_PKT_DATA_A53_CC && !av_packet_side_data_get(s, n, k));
    av_packet_side_data_free(&s, &n);
    assert(!s && !n);
}

static void packets(void) {
    uint8_t external[] = {11, 13, 17, 19};
    AVPacket raw = {.data=external, .size=4, .pts=83, .pos=5};
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
    av_init_packet(&raw);
#pragma GCC diagnostic pop
    assert(raw.data == external && raw.size == 4 && raw.pts == AV_NOPTS_VALUE);
    assert(raw.pos == -1 && !raw.buf && raw.time_base.den == 1);
    assert(!av_packet_make_refcounted(&raw) && raw.buf && raw.data != external);
    assert(!memcmp(raw.data, external, 4));
    av_packet_unref(&raw);
    AVPacket *p = av_packet_alloc(), *q = av_packet_alloc(), *r = av_packet_alloc();
    uint8_t *data = av_mallocz(24 + AV_INPUT_BUFFER_PADDING_SIZE);
    assert(p && q && r && data);
    for (int i = 0; i < 24; ++i) data[i] = i + 1;
    p->pts = 37;
    p->stream_index = 3;
    assert(!av_packet_from_data(p, data, 24));
    printf("adopt=%lld/%d ", (long long)p->pts, p->stream_index);
    p->pts = 41; p->duration = 7; p->opaque_ref = av_buffer_alloc(3);
    enum AVPacketSideDataType k = AV_PKT_DATA_NEW_EXTRADATA;
    uint8_t *extra = av_mallocz(6 + AV_INPUT_BUFFER_PADDING_SIZE);
    assert(extra && p->opaque_ref);
    extra[2] = 66;
    assert(!av_packet_add_side_data(p, k, extra, 6));
    assert(av_packet_shrink_side_data(p, k, 7) == AVERROR(ENOMEM));
    assert(av_packet_shrink_side_data(p, AV_PKT_DATA_A53_CC, 0) == AVERROR(ENOENT));
    assert(!av_packet_shrink_side_data(p, k, 3));
    assert(!av_packet_ref(q, p) && q->data == p->data);
    assert(!av_new_packet(r, 4));
    r->data[0] = 8;
    assert(!av_packet_copy_props(r, p));
    assert(r->data[0] == 8 && r->size == 4 && r->pts == 41 && r->duration == 7);
    assert(av_buffer_get_ref_count(r->opaque_ref) == 3);
    size_t sz = 0;
    uint8_t *own = av_packet_get_side_data(q, k, &sz);
    assert(own && own != extra && sz == 3 && own[2] == 66);
    own[2] = 77;
    assert(extra[2] == 66);
    av_packet_free_side_data(r);
    assert(!r->side_data && !r->side_data_elems);
    assert(!av_packet_make_writable(q) && q->data != p->data && q->data[0] == 1);
    av_shrink_packet(q, 10);
    assert(q->size == 10 && p->size == 24);
    for (int i = 0; i < AV_INPUT_BUFFER_PADDING_SIZE; ++i) assert(!q->data[10+i]);
    uint8_t *previous = q->data;
    assert(!av_grow_packet(q, 2) && q->size == 12);
    printf("reuse=%d/%zu ", previous == q->data, q->buf->size);
    p->data += 4; p->size -= 4;
    AVPacket *snapshot = av_packet_clone(p);
    assert(snapshot && snapshot->data == p->data);
    assert(!av_grow_packet(p, 13) && p->size == 33 && p->data[0] == 5);
    printf("offset=%td/%zu old=%d ", p->data - p->buf->data, p->buf->size, snapshot->size);
    assert(snapshot->size == 20 && snapshot->data != p->data && snapshot->data[19] == 24);
    for (int i = 0; i < AV_INPUT_BUFFER_PADDING_SIZE; ++i) assert(!p->data[p->size+i]);
    previous = p->data;
    av_max_alloc(1);
    int oom = av_grow_packet(p, 1024);
    av_max_alloc(INT_MAX);
    assert(oom == AVERROR(ENOMEM) && p->data == previous && p->size == 33);
    int neg = av_grow_packet(p, -1), max = av_grow_packet(p, INT_MAX);
    printf("errors=%d/%d\n", neg, max);
    assert(neg < 0 && max < 0 && p->size == 33);
    av_packet_unref(r);
    av_packet_move_ref(r, p);
    assert(!p->buf && !p->size && p->pts == AV_NOPTS_VALUE && r->size == 33);
    av_packet_free(&snapshot); av_packet_free(&p); av_packet_free(&q); av_packet_free(&r);
}

static void frame_sides(void) {
    AVFrameSideData **s = NULL;
    int n = 0;
    enum AVFrameSideDataType type = AV_FRAME_DATA_DISPLAYMATRIX;
    const AVSideDataDescriptor *d = av_frame_side_data_desc(type);
    assert(d && !strcmp(d->name, av_frame_side_data_name(type)));
    AVFrameSideData *a = av_frame_side_data_new(&s, &n, type, 36, 0);
    assert(a && n == 1 && !av_frame_side_data_new(&s, &n, type, 9, 0));
    AVBufferRef *buf = av_buffer_allocz(36);
    assert(buf);
    buf->data[1] = 17;
    assert(av_frame_side_data_add(&s, &n, type, &buf, AV_FRAME_SIDE_DATA_FLAG_REPLACE | AV_FRAME_SIDE_DATA_FLAG_NEW_REF));
    assert(buf && n == 1 && av_buffer_get_ref_count(buf) == 2);
    assert(av_frame_side_data_get_c((const AVFrameSideData *const *)s, n, type)->data[1] == 17);
    AVFrameSideData **other = NULL;
    int m = 0;
    assert(!av_frame_side_data_clone(&other, &m, s[0], 0));
    assert(m == 1 && av_buffer_get_ref_count(buf) == 3);
    assert(av_frame_side_data_clone(&other, &m, s[0], 0) == AVERROR(EEXIST));
    av_frame_side_data_remove(&other, &m, type);
    assert(!m && av_buffer_get_ref_count(buf) == 2);
    av_frame_side_data_free(&other, &m);
    av_buffer_unref(&buf);
    buf = av_buffer_alloc(8);
    assert(av_frame_side_data_add(&s, &n, AV_FRAME_DATA_PANSCAN, &buf, 0) && !buf && n == 2);
    av_frame_side_data_remove_by_props(&s, &n, AV_SIDE_DATA_PROP_SIZE_DEPENDENT);
    assert(n == 1 && s[0]->type == type);
    av_frame_side_data_free(&s, &n);
    assert(!s && !n);
}

static AVFrame *picture(int w, int h) {
    AVFrame *f = av_frame_alloc();
    assert(f);
    f->width = w; f->height = h; f->format = AV_PIX_FMT_YUV420P;
    assert(!av_frame_get_buffer(f, 32));
    for (int i = 0; i < 3; ++i)
        for (int y = 0; y < h/(i ? 2 : 1); ++y)
            memset(f->data[i] + f->linesize[i] * y, 37 + i + y, w/(i ? 2 : 1));
    return f;
}
static void frames(void) {
    AVFrame *a = picture(20, 8), *b = av_frame_alloc(), *c = picture(24, 12);
    assert(b && av_frame_is_writable(a) && !av_frame_get_plane_buffer(a, 3));
    assert(av_frame_get_plane_buffer(a, 2) == a->buf[0]);
    a->pts = 432; a->duration = 32; a->opaque_ref = av_buffer_allocz(7);
    assert(a->opaque_ref && !av_dict_set(&a->metadata, "source", "raw", 0));
    assert(!av_dict_set(&c->metadata, "original", "retain", 0));
    AVFrameSideData *side = av_frame_new_side_data(a, AV_FRAME_DATA_PANSCAN, 16);
    assert(side);
    memset(side->data, 0, 16);
    AVBufferRef *buf = av_buffer_allocz(8);
    assert(buf && av_frame_new_side_data_from_buf(a, AV_FRAME_DATA_A53_CC, buf));
    buf->data[0] = 17;
    assert(!av_frame_ref(b, a) && !av_frame_is_writable(a) && a->data[0] == b->data[0]);
    assert(av_frame_get_side_data(b, AV_FRAME_DATA_A53_CC)->data == buf->data);
    int copy = av_frame_copy(c, a);
    assert(!av_frame_copy_props(c, a));
    printf("frame=%d/%d/%d/%d ", copy, c->nb_side_data, av_dict_count(c->metadata), c->pts == 432);
    assert(av_frame_get_side_data(c, AV_FRAME_DATA_A53_CC)->data != buf->data);
    assert(av_frame_copy(a, c) == AVERROR(EINVAL));
    AVFrame *clone = av_frame_clone(a);
    assert(clone && av_buffer_get_ref_count(a->buf[0]) == 3);
    assert(!av_frame_make_writable(clone) && av_frame_is_writable(clone));
    assert(clone->data[0][0] == 37 && clone->data[0] != a->data[0]);
    av_frame_remove_side_data(clone, AV_FRAME_DATA_A53_CC);
    assert(clone->nb_side_data == 1 && a->nb_side_data == 2);
    assert(!av_frame_replace(c, clone) && c->data[0] == clone->data[0]);
    printf("self=%d ", av_frame_replace(c, c));
    av_frame_unref(b);
    av_frame_move_ref(b, c);
    assert(!c->buf[0] && b->extended_data == b->data && c->extended_data == c->data);
    c->pts = 112; c->duration = 79;
    assert(!av_frame_replace(b, c));
    printf("empty=%lld/%lld\n", (long long)b->pts, (long long)b->duration);
    av_frame_free(&a); av_frame_free(&b); av_frame_free(&c); av_frame_free(&clone);
}

static void frame_views(void) {
    AVFrame *a = picture(20, 8), *b = av_frame_clone(a), *c = picture(20, 8);
    assert(a && b && c);
    AVBufferRef *previous = b->buf[0];
    /* 已共享底层分配时，替换引用无需再申请内存。 */
    a->data[0] += 7 * a->linesize[0];
    a->linesize[0] *= -1;
    a->pts = 910;
    av_max_alloc(1);
    int result = av_frame_replace(b, a);
    av_max_alloc(INT_MAX);
    assert(!result && b->buf[0] == previous && b->pts == 910);
    assert(b->data[0] == a->data[0] && b->linesize[0] < 0);
    assert(!av_frame_copy(c, b));
    assert(c->data[0][0] == 44 && c->data[0][7 * c->linesize[0]] == 37);
    av_frame_free(&a); av_frame_free(&b); av_frame_free(&c);
    /* 交错 RGB24 用宽度对齐后再乘 3。跨平台指定 128 字节对齐。 */
    a = av_frame_alloc();
    assert(a);
    a->format = AV_PIX_FMT_RGB24; a->width = 19; a->height = 17;
    assert(!av_frame_get_buffer(a, 128));
    assert(a->linesize[0] == 384 && !((uintptr_t)a->data[0] & 127));
    printf("rgb=%d/%zu\n", a->linesize[0], a->buf[0]->size);
    av_frame_free(&a);
}

static void planar(int channels) {
    AVFrame *a = av_frame_alloc(), *b;
    assert(a);
    a->nb_samples = 37;
    a->sample_rate = 48000;
    a->format = AV_SAMPLE_FMT_FLTP;
    av_channel_layout_default(&a->ch_layout, channels);
    int ret = av_frame_get_buffer(a, 0);
    printf("planar=%d/%d", channels, ret);
    if (!ret) {
        printf("/%d/%d/%d", a->linesize[0], a->nb_extended_buf,
               av_frame_get_plane_buffer(a, 1) != a->buf[0]);
        for (int i = 0; i < channels; ++i) {
            assert(a->extended_data[i] && av_frame_get_plane_buffer(a, i));
            memset(a->extended_data[i], i + 9, 37 * sizeof(float));
        }
        b = av_frame_clone(a);
        assert(b && !av_frame_is_writable(b) && !av_frame_make_writable(b));
        assert(av_frame_is_writable(b) && av_frame_is_writable(a));
        for (int i = 0; i < channels; ++i)
            assert(b->extended_data[i] != a->extended_data[i] && b->extended_data[i][7] == i+9);
        av_frame_free(&b);
    }
    putchar('\n');
    av_frame_free(&a);
}

int main(void) {
    buffers(); packet_sides(); packets(); frame_sides(); frames(); frame_views();
    planar(2); planar(12); planar(64); callback_order();
    puts("ownership OK");
    return 0;
}

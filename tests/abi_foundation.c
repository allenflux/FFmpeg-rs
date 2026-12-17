// SPDX-License-Identifier: LGPL-2.1-or-later
// 使用 9.1.git 安装头，分别链接原版和 Rust 版。标准输出不含指针、时钟和宿主 CPU 型号。
// 复验命令为 scripts/verify_abi_migration.sh target/native/baseline foundation。
#include <assert.h>
#include <errno.h>
#include <inttypes.h>
#include <math.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <libavutil/avstring.h>
#include <libavutil/avutil.h>
#include <libavutil/cpu.h>
#include <libavutil/encryption_info.h>
#include <libavutil/gain_map.h>
#include <libavutil/lzo.h>
#include <libavutil/mathematics.h>
#include <libavutil/mem.h>
#include <libavutil/parseutils.h>
#include <libavutil/tree.h>
#include <libavutil/uuid.h>

_Static_assert(sizeof(AVEncryptionInfo) == 64 && offsetof(AVEncryptionInfo, subsamples) == 48, "CENC");
_Static_assert(sizeof(AVEncryptionInitInfo) == 56 && offsetof(AVEncryptionInitInfo, next) == 48, "CENC init");
_Static_assert(sizeof(AVGainMapParams) == 148 && sizeof(AVUUID) == 16, "gain map and UUID");

static uint32_t feed(uint32_t h, uint32_t x) {
    return (h ^ x) * UINT32_C(16777619);
}
static void dump(const char *name, const uint8_t *b, size_t n) {
    printf("%s %zu ", name, n);
    for (size_t i = 0; i < n; i++) printf("%02x", b[i]);
    puts("");
}

static int compare(const void *first, const void *second) {
    const int a = *(const int *)first, b = *(const int *)second;
    return (a > b) - (a < b);
}
struct Range {
    int lo, hi, last, count;
    uint32_t hash;
};
static int in_range(void *opaque, void *elem) {
    const struct Range *r = opaque;
    const int v = *(const int *)elem;
    return (v > r->hi) - (v < r->lo);
}
static int visit(void *opaque, void *elem) {
    struct Range *r = opaque;
    const int v = *(const int *)elem;
    assert(v > r->last && v >= r->lo && v <= r->hi);
    r->last = v;
    r->count++;
    r->hash = feed(r->hash, v);
    return 0;
}
static void inspect_tree(struct AVTreeNode *root, int phase, const int *alive) {
    uint32_t hash = 0;
    for (int q = -1; q <= 258; q++) {
        void *next[2] = {0};
        int *hit = av_tree_find(root, &q, compare, next);
        int lo = -1, hi = -1;
        for (int i = 0; i < 129; i++) if (alive[i]) {
            if (2*i < q) lo = 2*i;
            if (2*i > q && hi < 0) hi = 2*i;
        }
        assert(!!hit == (q >= 0 && q < 258 && q % 2 == 0 && alive[q/2]));
        assert(!hit || *hit == q);
        assert((next[0] ? *(int *)next[0] : -1) == lo);
        assert((next[1] ? *(int *)next[1] : -1) == hi);
        hash = feed(feed(feed(hash, !!hit), lo), hi);
    }
    struct Range r = {26, 161, -1, 0, 0};
    av_tree_enumerate(root, &r, in_range, visit);
    printf("tree %d %d %d %08" PRIx32 " %08" PRIx32 "\n",
           av_tree_node_size, phase, r.count, r.hash, hash);
}
static void tree(void) {
    int keys[129], alive[129] = {0};
    struct AVTreeNode *root = NULL, *spare = NULL;
    for (int i = 0; i < 129; i++) {
        const int j = 31*i % 129;
        keys[j] = 2*j;
        spare = av_tree_node_alloc();
        assert(spare);
        // 插入或删除成功时返回值可能为 key 或 NULL，仅检验节点所有权和树内容。
        av_tree_insert(&root, &keys[j], compare, &spare);
        assert(!spare);
        alive[j] = 1;
    }
    inspect_tree(root, 0, alive);
    int duplicate = 64;
    spare = av_tree_node_alloc();
    assert(spare && av_tree_insert(&root, &duplicate, compare, &spare) == &keys[32]);
    assert(spare);
    av_freep(&spare);
    for (int i = 0; i < 95; i++) {
        const int j = 43*i % 128;
        av_tree_insert(&root, &keys[j], compare, &spare);
        assert(spare);
        av_freep(&spare);
        alive[j] = 0;
    }
    inspect_tree(root, 1, alive);
    for (int i = 0; i < 129; i++) if (!alive[i]) {
        spare = av_mallocz(av_tree_node_size);
        assert(spare);
        av_tree_insert(&root, &keys[i], compare, &spare);
        assert(!spare);
        alive[i] = 1;
    }
    inspect_tree(root, 2, alive);
    av_tree_destroy(root);
}

static void uuids(void) {
    AVUUID id = {0}, copy = {0};
    char u[37];
    const char *text = "01234567-89AB-CDEF-8420-CaFE01234567";
    assert(!av_uuid_parse(text, id));
    av_uuid_unparse(id, u);
    assert(!strcmp(u, "01234567-89ab-cdef-8420-cafe01234567"));
    assert(!av_uuid_urn_parse("URN:UUID:01234567-89ab-cdef-8420-cafe01234567", copy));
    assert(av_uuid_equal(id, copy));
    const char *part = "/01234567-89AB-CDEF-8420-CaFE01234567/file";
    assert(!av_uuid_parse_range(part+1, part+37, copy) && av_uuid_equal(id, copy));
    printf("uuid %s %d %d %d %d\n", u, av_uuid_parse_range(part+1, part+36, copy),
           av_uuid_parse("bad", copy), av_uuid_parse("01234567-89ab-cdef-8420-cafe0123456X", copy),
           av_uuid_urn_parse("uuid:01234567-89ab-cdef-8420-cafe01234567", copy));
}
static void unicode(void) {
    static const uint8_t cases[][6] = {
        {0}, {1}, {9}, {10}, {13}, {127}, {0xc2,0xa2}, {0xe4,0xb8,0xad},
        {0xf0,0x9f,0x98,0x80}, {0xed,0xa0,0x80}, {0xef,0xbf,0xbf}, {0xef,0xbf,0xbe},
        {0xf4,0x8f,0xbf,0xbf}, {0xf4,0x90,0x80,0x80}, {0xf8,0x88,0x80,0x80,0x80},
        {0xfc,0x84,0x80,0x80,0x80,0x80}, {0xe2,0x28,0xa1}, {0xc0,0xaf},
        {0xe0,0x80,0x80}, {0xf0,0x80,0x80,0x80}, {0xff}, {0x80}
    };
    // 所有单字节前缀都要正确推进游标，避免损坏输入导致调用者无法继续扫描。
    uint32_t prefixes = 0;
    for (unsigned first = 0; first <= 255; ++first) {
        const uint8_t bytes[] = {first, 0x9f, 0x98, 0x80, 0x93, 0x81};
        for (int n = 1; n <= 6; ++n) {
            const uint8_t *p = bytes;
            int32_t cp = -1;
            int ret = av_utf8_decode(&cp, &p, bytes+n, 0);
            assert(p > bytes && p <= bytes+n);
            prefixes = feed(feed(feed(prefixes, !!ret), cp), (unsigned)(p-bytes));
        }
    }
    printf("utf8 prefixes %08" PRIx32 "\n", prefixes);
    for (unsigned flags = 0; flags < 16; ++flags) {
        uint32_t h = 0;
        for (size_t i = 0; i < sizeof(cases)/sizeof(*cases); i++) {
            for (size_t n = 0; n <= sizeof(*cases); n++) {
                int32_t cp = -1;
                const uint8_t *start = cases[i], *p = start;
                int ret = av_utf8_decode(&cp, &p, start+n, flags);
                assert(p >= start && p <= start+n && (!n || p > start));
                assert(!ret || ret == AVERROR(EILSEQ));
                h = feed(feed(feed(h, !!ret), cp), (uint32_t)(p-start));
            }
        }
        printf("utf8 %02u %08" PRIx32 "\n", flags, h);
    }
}

static void encryption(void) {
    AVEncryptionInfo *a = av_encryption_info_alloc(3, 16, 8);
    assert(a && a->subsamples && a->iv && a->key_id);
    a->scheme = MKBETAG('c','b','c','s');
    a->crypt_byte_block = 1;
    a->skip_byte_block = 9;
    for (int i = 0; i < 16; i++) a->key_id[i] = i;
    for (int i = 0; i < 8; i++) a->iv[i] = 0xa0+i;
    for (int i = 0; i < 3; i++) a->subsamples[i] = (AVSubsampleEncryptionInfo){i+1, 4096u << i};
    AVEncryptionInfo *b = av_encryption_info_clone(a);
    assert(b && b->iv != a->iv && b->key_id != a->key_id && b->subsamples != a->subsamples);
    a->iv[0] = 0;
    av_encryption_info_free(a);
    assert(b->iv[0] == 0xa0 && b->subsamples[2].bytes_of_protected_data == 16384);
    size_t n = 0;
    uint8_t *bytes = av_encryption_info_add_side_data(b, &n);
    av_encryption_info_free(b);
    assert(bytes && n == 72);
    dump("cenc", bytes, n);
    for (size_t i = 0; i < n; ++i) assert(!av_encryption_info_get_side_data(bytes, i));
    AVEncryptionInfo *out = av_encryption_info_get_side_data(bytes, n);
    assert(out && out->scheme == MKBETAG('c','b','c','s') && out->subsample_count == 3);
    av_free(bytes);
    assert(out->key_id[15] == 15 && out->subsamples[0].bytes_of_clear_data == 1);
    av_encryption_info_free(out);
    // 全零表示不带子样本和密钥的合法空记录，伪造的超大长度必须在分配前被拒绝。
    uint8_t forged[24] = {0};
    out = av_encryption_info_get_side_data(forged, sizeof(forged));
    assert(out && !out->subsample_count && !out->iv_size && !out->key_id_size);
    av_encryption_info_free(out);
    memset(forged+12, 255, 12);
    assert(!av_encryption_info_get_side_data(forged, sizeof(forged)));
}
static void init_info(void) {
    AVEncryptionInitInfo *first = av_encryption_init_info_alloc(16, 2, 16, 5);
    AVEncryptionInitInfo *next = av_encryption_init_info_alloc(16, 0, 0, 3);
    assert(first && next);
    memset(first->system_id, 1, 16);
    memset(next->system_id, 2, 16);
    memset(first->key_ids[0], 3, 16);
    memset(first->key_ids[1], 4, 16);
    memcpy(first->data, "first", 5);
    memcpy(next->data, "two", 3);
    first->next = next;
    uint8_t *bytes = NULL;
    unsigned cap = 0;
    size_t n = 0, size = 0;
    assert(!av_encryption_init_info_append_side_data(&bytes, &n, &cap, first));
    uint8_t *single = av_encryption_init_info_add_side_data(first, &size);
    assert(bytes && single && size == n && n <= cap && !memcmp(bytes, single, n));
    av_free(single);
    assert(!av_encryption_init_info_append_side_data(&bytes, &n, &cap, next));
    av_encryption_init_info_free(first);
    assert(n <= cap);
    dump("init", bytes, n);
    for (size_t i = 0; i < n; i++) assert(!av_encryption_init_info_get_side_data(bytes, i));
    AVEncryptionInitInfo *out = av_encryption_init_info_get_side_data(bytes, n);
    av_free(bytes);
    assert(out && out->next && out->next->next && !out->next->next->next);
    assert(out->num_key_ids == 2 && out->key_ids[1][15] == 4 && !memcmp(out->data, "first", 5));
    assert(out->next->system_id[0] == 2 && !memcmp(out->next->next->data, "two", 3));
    av_encryption_init_info_free(out);
    uint8_t invalid[20] = {0, 0, 0, 1};
    memset(invalid+4, 255, 16);
    assert(!av_encryption_init_info_get_side_data(invalid, sizeof(invalid)));
}

static void gain(void) {
    size_t size = 0;
    AVGainMapParams *g = av_gain_map_params_alloc(&size);
    assert(g && size == sizeof(*g) && !av_gain_map_params_validate(g));
    assert(g->nb_channels == 1 && g->channels[0].gamma.num == 1);
    AVFrameSideData **side = NULL;
    int count = 0;
    AVGainMapParams *s = av_gain_map_params_create_side_data(&side, &count);
    assert(s && count == 1 && side[0]->type == AV_FRAME_DATA_GAIN_MAP_PARAMS);
    assert(side[0]->size == size && s == (void *)side[0]->data);
    assert(!memcmp(g, s, size));
    av_frame_side_data_free(&side, &count);
    uint8_t data[AV_GAIN_MAP_MAX_PAYLOAD_SIZE] = {0};
    AVGainMapParams parsed = {0};
    for (int mode = 0; mode < 4; mode++) {
        g->nb_channels = mode == 0 ? 1 : 3;
        g->use_base_color_space = mode & 1;
        g->base_hdr_headroom = (AVRational){2, 4};
        g->alternate_hdr_headroom = (AVRational){9, 4};
        for (int c = 0; c < 3; c++) {
            g->channels[c].gain_map_min = (AVRational){-1, 2};
            g->channels[c].gain_map_max = (AVRational){mode == 3 ? c+1 : 1, 1};
            g->channels[c].gamma = (AVRational){2, 1};
        }
        if (mode == 2) g->channels[1].gain_map_min = (AVRational){-2, 4};
        assert(!av_gain_map_params_validate(g));
        int n = av_gain_map_params_to_iso21496(g, data);
        assert(n == 61 || n == AV_GAIN_MAP_MAX_PAYLOAD_SIZE);
        for (int len = 0; len < n; len++)
            assert(av_gain_map_params_from_iso21496(&parsed, data, len) < 0);
        assert(!av_gain_map_params_from_iso21496(&parsed, data, n));
        assert(parsed.base_hdr_headroom.num == 1 && parsed.base_hdr_headroom.den == 2);
        printf("gain %d %d %d %d/%d\n", mode, av_gain_map_channels_identical(g),
               parsed.nb_channels, parsed.channels[1].gain_map_min.num, parsed.channels[1].gain_map_min.den);
        dump("iso21496", data, n);
    }
    // 非零写入版本允许忽略后续版本新定义的标志，最低读取版本仍须兼容。
    data[4] |= 1;
    assert(av_gain_map_params_from_iso21496(&parsed, data, sizeof(data)) < 0);
    data[3] = 1;
    assert(!av_gain_map_params_from_iso21496(&parsed, data, sizeof(data)));
    data[1] = 1;
    assert(av_gain_map_params_from_iso21496(&parsed, data, sizeof(data)) < 0);
    data[1] = data[3] = 0;
    data[4] &= 0xc0;
    memset(data+9, 0, 4);
    assert(av_gain_map_params_from_iso21496(&parsed, data, sizeof(data)) < 0);
    g->channels[1].gamma.num = 0;
    assert(av_gain_map_params_validate(g) == AVERROR_INVALIDDATA);
    g->nb_channels = 2;
    assert(av_gain_map_params_to_iso21496(g, data) == AVERROR_INVALIDDATA);
    av_free(g);
}

static void strings(void) {
    char buf[48] = {0};
    const char *suffix = NULL;
    assert(av_strstart("foo/bar", "foo", &suffix) && !strcmp(suffix, "/bar"));
    assert(av_stristart("FoO/bar", "foo", &suffix) && !strcmp(suffix, "/bar"));
    assert(av_strcasecmp("CODEC", "codec") == 0);
    assert(av_strncasecmp("Video", "VIDe", 4) == 0);
    const char *src = "oneTwoOne";
    assert(av_stristr(src, "TWO") == src+3 && av_strnstr(src, "Two", 6) == src+3);
    assert(!av_strnstr(src, "Two", 5));
    char *r = av_strireplace(src, "One", "x");
    assert(r && !strcmp(r, "xTwox"));
    av_free(r);
    assert(av_strlcpy(buf, "001122", 5) == 6 && !strcmp(buf, "0011"));
    assert(av_strlcat(buf, "-abc", 8) == 8 && !strcmp(buf, "0011-ab"));
    size_t n = av_strlcatf(buf, sizeof(buf), "-%d-%04x", -71, 42);
    printf("format %zu %s\n", n, buf);
    char *formatted = av_asprintf("%s/%u/%lld", "audio", 42u, 1234567890123LL);
    assert(formatted);
    printf("asprintf %s\n", formatted);
    av_free(formatted);
    const char *tokens = "  a\\:b  : 'c d'   :e\\ :f  ";
    for (int i = 0; i < 4; i++) {
        char *token = av_get_token(&tokens, ":");
        assert(token);
        printf("token %d <%s>\n", i, token);
        av_free(token);
        if (*tokens == ':') ++tokens;
    }
    char list[] = "  h264::aac: mp3 ", *save = NULL;
    for (char *t = av_strtok(list, ": ", &save); t; t = av_strtok(NULL, ": ", &save))
        printf("strtok <%s>\n", t);
    char path[] = "/tmp/test/file.mp4";
    assert(!strcmp(av_basename(path), "file.mp4"));
    assert(!strcmp(av_dirname(path), "/tmp/test"));
    const char *dirs[] = { "/tmp/test/", "/tmp/test", ".", "" };
    const char *files[] = { "/video", "clip", "", "asset" };
    for (size_t i = 0; i < 4; i++) {
        char *joined = av_append_path_component(dirs[i], files[i]);
        assert(joined);
        printf("path <%s>\n", joined);
        av_free(joined);
    }
    printf("match %d %d %d %d %d %d\n",
           av_match_name("H264", "-hevc,h264"), av_match_name("mp3", "-mp3,ALL"),
           av_match_name("aac", "ALL,-aac"), av_match_name("a", "abc"),
           av_match_list("h264|hevc", "aac|hevc", '|'), av_match_list("a|ab", "abc", '|'));
    // 空分隔项和包含分隔符的名称遵守 9.1.git 的前缀匹配行为。
    int name_leading = av_match_name("", ",x");
    int name_middle = av_match_name("", "a,,b");
    int name_list = av_match_name("a,b", "a,b");
    int separators = av_match_list(",", ",", ',');
    printf("empty match %d %d %d %d\n", name_leading, name_middle, name_list, separators);
    assert(name_leading == 1 && name_middle == 1 && name_list == 1 && separators == 1);
    assert(!av_match_name("", "") && !av_match_name("", "a,"));
    assert(!av_match_list("", "", ',') && !av_match_list("a,", "b,", ','));
    const char *tags[] = {"component", "id", "empty", "encoded"};
    for (size_t i = 0; i < 4; ++i) {
        int ok = av_find_info_tag(buf, 8, tags[i], "?id=1&id=2&component=long+name&empty&encoded=%26+%2F");
        printf("tag %d <%s>\n", ok, ok ? buf : "");
    }
    char four[AV_FOURCC_MAX_STRING_SIZE];
    uint32_t hash = 0;
    for (unsigned b = 0; b <= 255; ++b) {
        av_fourcc_make_string(four, b * UINT32_C(0x01010101));
        assert(strlen(four) < sizeof(four));
        for (const char *c = four; *c; ++c) hash = feed(hash, (unsigned char)*c);
    }
    printf("fourcc table %08" PRIx32 "\n", hash);
    printf("fourcc %s\n", av_fourcc_make_string(four, MKTAG('H', '2', '6', '4')));
    printf("fourcc %s\n", av_fourcc_make_string(four, MKTAG(0, 32, '.', 255)));
}

static void numbers(void) {
    AVRational tick = av_get_time_base_q();
    assert(tick.num == 1 && tick.den == AV_TIME_BASE);
    // 只比对可移植精度，避免浮点数学库最后几位的舍入差异。
    const double values[] = {0, 0.25, 1, 3.5, 14.99, 15, 25, 50, 100, 500};
    for (size_t i = 0; i < sizeof(values)/sizeof(*values); ++i) {
        double x = values[i], y = av_bessel_i0(x);
        assert(isfinite(y) && y >= 1.0 && y == av_bessel_i0(-x));
        printf("bessel %.2f %.10e\n", x, y);
    }
    // 禁用自动检测再恢复，避免把运行机器架构写进对照数据。
    av_force_cpu_flags(0);
    assert(av_get_cpu_flags() == 0);
    printf("cpu scalar alignment %zu\n", av_cpu_max_align());
    av_force_cpu_flags(-1);
    assert(av_cpu_max_align() >= 8);
}

static void compression(void) {
    // LZO1X 纯字面量块后接规范的尾部标志，输入输出均有文档规定的填充。
    uint8_t in[9 + AV_LZO_INPUT_PADDING] = {22, 'h', 'e', 'l', 'l', 'o', 17, 0, 0};
    uint8_t bytes[32 + AV_LZO_OUTPUT_PADDING] = {0};
    int input = 9, output = 32;
    int rc = av_lzo1x_decode(bytes, &output, in, &input);
    assert(rc == 0 && input == 0 && output == 27 && !memcmp(bytes, "hello", 5));
    for (int cap = 1; cap <= 6; cap++) {
        input = 9;
        output = cap;
        rc = av_lzo1x_decode(bytes, &output, in, &input);
        printf("lzo %d %d %d %d\n", cap, rc, input, output);
    }
}

int main(void) {
    tree();
    uuids();
    unicode();
    encryption();
    init_info();
    gain();
    strings();
    numbers();
    compression();
    return 0;
}

// SPDX-License-Identifier: LGPL-2.1-or-later
/* 只依赖安装头文件。相同客户端链接原版及 Rust 库，比较返回值、长度、字节内容和所有权。
 * 运行 scripts/verify_abi_migration.sh target/native/baseline text_behavior。 */
#include <assert.h>
#include <inttypes.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include <libavutil/avstring.h>
#include <libavutil/avutil.h>
#include <libavutil/bprint.h>
#include <libavutil/dict.h>
#include <libavutil/mem.h>
#include <libavutil/parseutils.h>
#include <libavutil/uuid.h>
#include <libavformat/avformat.h>

#define COUNT(a) (sizeof(a) / sizeof(*(a)))
static uint64_t digest(const void *ptr, size_t len) {
    const unsigned char *p = ptr;
    uint64_t hash = UINT64_C(14695981039346656037);
    for (size_t i = 0; i < len; i++)
        hash = (hash ^ p[i]) * UINT64_C(1099511628211);
    return hash;
}

static void state(const char *test, const AVBPrint *b) {
    unsigned n = b->size > b->len ? b->len + 1 : b->size;
    assert(!n || b->str[n-1] == 0);
    printf("%s %u %u %u %d %016" PRIx64 "\n", test, b->len, b->size,
           b->size_max, av_bprint_is_complete(b), digest(b->str, n));
}

static void print_buffer(void) {
    static const unsigned capacities[] = {0, 1, 2, 4, 7, 20, 1004, 1005, 2048, UINT_MAX};
    for (size_t i = 0; i < COUNT(capacities); i++) {
        AVBPrint b;
        char *out = NULL;
        unsigned char *data = NULL;
        unsigned avail;
        av_bprint_init(&b, i == 8 ? 1870 : 0, capacities[i]);
        av_bprint_append_data(&b, "a\0b", 3);
        av_bprint_chars(&b, '+', 2);
        av_bprintf(&b, "%04d/%.3s", 9, "abcdef");
        state("append", &b);
        av_bprint_get_buffer(&b, 1900, &data, &avail);
        assert((!data && !avail) || (avail && data == (unsigned char *)b.str + b.len));
        printf("room %u %u\n", b.size, avail);
        av_bprint_clear(&b);
        state("clear", &b);
        av_bprint_get_buffer(&b, 1, &data, &avail);
        if (avail > 2) {
            memcpy(data, "ok", 3);
            b.len += 2;
        }
        av_bprint_chars(&b, 'Z', 1093);
        state("large", &b);
        assert(av_bprint_finalize(&b, &out) == 0);
        printf("finish %u %u %016" PRIx64 "\n", b.len, b.size, digest(out, b.size));
        av_free(out);
    }
    for (unsigned size = 0; size <= 12; size++) {
        AVBPrint b;
        unsigned char guard[16];
        memset(guard, 0x5a, sizeof(guard));
        av_bprint_init_for_buffer(&b, (char *)guard + 2, size);
        av_bprint_append_data(&b, "abc", 3);
        av_bprint_escape(&b, "a&\nb", NULL, AV_ESCAPE_MODE_XML, 0);
        state("external", &b);
        av_bprint_clear(&b);
        av_bprintf(&b, "%s-%zu", "name", (size_t)12);
        state("external-clear", &b);
        for (size_t j = 0; j < sizeof(guard); j++)
            if (j < 2 || j >= 2 + size)
                assert(guard[j] == 0x5a);
        /* 外部存储归调用方。原版 finalize 会尝试释放非内联地址，禁止把栈地址交给它。 */
    }
    AVBPrint b;
    av_bprint_init(&b, 0, AV_BPRINT_SIZE_COUNT_ONLY);
    av_bprint_chars(&b, 'a', UINT_MAX);
    av_bprint_chars(&b, 'b', 32);
    state("count-only", &b);
    assert(av_bprint_finalize(&b, NULL) == 0);
}

static void long_format(void) {
    /* 文本接口不应被日志的最大长度截断。容量不足时仍须返回完整的逻辑长度。 */
    const size_t n = 70001;
    char *source = av_malloc(n + 1);
    assert(source);
    memset(source, 'q', n);
    source[n] = 0;
    char shortbuf[8] = "x";
    size_t needed = av_strlcatf(shortbuf, sizeof(shortbuf), "%s/%05d", source, 4);
    assert(needed == n + 7 && !strcmp(shortbuf, "xqqqqqq"));
    printf("long-cat %zu %s\n", needed, shortbuf);
    AVBPrint b;
    av_bprint_init(&b, 0, 9);
    av_bprintf(&b, "%*s+%s", 71000, "last", source);
    assert(b.len == n + 71001);
    state("long-width", &b);
    assert(!av_bprint_finalize(&b, NULL));
    av_bprint_init(&b, 0, AV_BPRINT_SIZE_COUNT_ONLY);
    av_bprintf(&b, "%-100000d/", 12);
    state("long-count", &b);
    assert(!av_bprint_finalize(&b, NULL));
    av_bprint_init(&b, 0, AV_BPRINT_SIZE_UNLIMITED);
    av_bprintf(&b, "%s/", source);
    assert(b.len == n + 1 && av_bprint_is_complete(&b));
    state("long-bprint", &b);
    assert(!av_bprint_finalize(&b, NULL));
    char *copy = av_asprintf("%s/%#.0o/%#.6o", source, 0u, 15u);
    assert(copy && strlen(copy) >= n && !memcmp(copy, source, n));
    printf("long-alloc %zu %s\n", strlen(copy), copy + n);
    av_free(copy);
    av_free(source);
}

static void escaping(void) {
    static const char *const inputs[] = {
        "", " \talpha,beta='a b'\\ ", "\r\n雪", "&<a>\"'\\", "\001\b\f\031\177\377"
    };
    static const int modes[] = {AV_ESCAPE_MODE_AUTO, AV_ESCAPE_MODE_BACKSLASH,
        AV_ESCAPE_MODE_QUOTE, AV_ESCAPE_MODE_XML, AV_ESCAPE_MODE_JSON, 99};
    static const int flags[] = {0, AV_ESCAPE_FLAG_WHITESPACE, AV_ESCAPE_FLAG_STRICT,
        AV_ESCAPE_FLAG_WHITESPACE | AV_ESCAPE_FLAG_STRICT,
        AV_ESCAPE_FLAG_XML_SINGLE_QUOTES | AV_ESCAPE_FLAG_XML_DOUBLE_QUOTES};
    for (size_t m = 0; m < COUNT(modes); m++) {
        uint64_t h = 0;
        for (size_t i = 0; i < COUNT(inputs); i++) {
            for (size_t j = 0; j < COUNT(flags); j++) {
                const char *special = j ? ",=\"" : NULL;
                char *full = NULL;
                int rc = av_escape(&full, inputs[i], special, modes[m], flags[j]);
                assert(full && rc >= 0 && (size_t)rc == strlen(full));
                h = h * 131 + digest(full, (size_t)rc + 1);
                for (unsigned n = 2; n <= 16; n++) {
                    AVBPrint b;
                    av_bprint_init(&b, 0, n);
                    av_bprint_escape(&b, inputs[i], special, modes[m], flags[j]);
                    unsigned real = b.len < n ? b.len : n - 1;
                    assert(b.len == (unsigned)rc && !memcmp(full, b.str, real) && b.str[real] == 0);
                    h = h * 131 + digest(b.str, real);
                    assert(av_bprint_finalize(&b, NULL) == 0);
                }
                av_free(full);
            }
        }
        printf("escape %d %016" PRIx64 "\n", modes[m], h);
    }
}

static void show_dict(AVDictionary *d, int rc) {
    char *text = NULL;
    const AVDictionaryEntry *e = NULL;
    int count = 0;
    while ((e = av_dict_iterate(d, e))) {
        assert(e->key && e->value);
        count++;
    }
    assert(count == av_dict_count(d));
    assert(av_dict_get_string(d, &text, '=', ',') == 0);
    printf("dict %d %d %s\n", rc, count, text);
    av_free(text);
}

static void dictionary(void) {
    static const int ownership = AV_DICT_DONT_STRDUP_KEY | AV_DICT_DONT_STRDUP_VAL;
    AVDictionary *d = NULL, *copy = NULL;
    char *key = av_strdup("Title"), *value = av_strdup(" title,=\\' ");
    assert(key && value && av_dict_set(&d, key, value, ownership) == 0);
    AVDictionaryEntry *found = av_dict_get(d, "title", NULL, 0);
    assert(found && found->key == key && found->value == value);
    assert(!av_dict_get(d, "title", NULL, AV_DICT_MATCH_CASE));
    assert(av_dict_get(d, "Tit", NULL, AV_DICT_IGNORE_SUFFIX) == found);
    assert(!av_dict_set(&d, av_strdup("title"), av_strdup("unused"),
                        ownership | AV_DICT_DONT_OVERWRITE));
    assert(!av_dict_set_int(&d, "min", INT64_MIN, AV_DICT_DONT_STRDUP_VAL));
    assert(!av_dict_set_int(&d, av_strdup("max"), INT64_MAX, ownership));
    assert(!av_dict_set_int(&d, "zero", 0, 0));
    show_dict(d, 0);
    assert(!av_dict_copy(&copy, d, 0));
    found = av_dict_get(copy, "title", NULL, 0);
    assert(found && found->key != key && found->value != value);
    assert(!av_dict_set(&d, "title", "/suffix", AV_DICT_APPEND));
    assert(!av_dict_set(&d, "zero", NULL, 0));
    assert(!av_dict_set(&d, "min", av_dict_get(d, "max", NULL, 0)->value, 0));
    show_dict(d, 0);
    show_dict(copy, 0);
    assert(!av_dict_copy(&copy, d, AV_DICT_DONT_OVERWRITE));
    av_dict_free(&d);
    show_dict(copy, 0);
    av_dict_free(&copy);
    assert(!d && !copy);
    const int both = AV_DICT_MULTIKEY | AV_DICT_DEDUP;
    assert(!av_dict_set(&d, "K", "v", both));
    assert(!av_dict_set(&d, "k", "v", both));
    assert(!av_dict_set(&d, "k", "V", both));
    assert(!av_dict_set(&d, "K", "v", AV_DICT_MULTIKEY));
    assert(!av_dict_copy(&copy, d, both));
    show_dict(copy, 0);
    av_dict_free(&copy);
    assert(!av_dict_copy(&copy, d, AV_DICT_APPEND));
    show_dict(copy, 0);
    av_dict_free(&copy);
    av_dict_free(&d);

    static const char *const input[] = {
        NULL, "", "title = ' a b ' , count:5", "a=b\\,c,k='x:y',q=e\\ ",
        " a=1,a=2,", "k='unterminated  ", "ok=1,broken", "empty=", "=bad",
        "a=1;;b=3", "a=1, bad: ''", "x='it'\\''s',y=z"
    };
    for (size_t i = 0; i < COUNT(input); i++) {
        int rc = av_dict_parse_string(&d, input[i], "=:", ",;", ownership | AV_DICT_MULTIKEY);
        show_dict(d, rc);
        char *str = NULL;
        assert(!av_dict_get_string(d, &str, '=', ','));
        assert(!av_dict_parse_string(&copy, str, "=", ",", AV_DICT_MULTIKEY));
        char *again = NULL;
        assert(!av_dict_get_string(copy, &again, '=', ','));
        assert(!strcmp(str, again));
        av_free(str);
        av_free(again);
        av_dict_free(&d);
        av_dict_free(&copy);
    }
    char *str = NULL;
    assert(av_dict_get_string(NULL, &str, '=', '=') < 0 && !str);
    assert(av_dict_get_string(NULL, &str, '\\', ',') < 0 && !str);
    assert(av_dict_get_string(NULL, &str, 0, ',') < 0 && !str);
    assert(av_dict_set(&d, NULL, av_strdup("released"), AV_DICT_DONT_STRDUP_VAL) < 0 && !d);
}

static void strings(void) {
    for (size_t size = 0; size < 12; size++) {
        char buf[16];
        memset(buf, 0x5a, sizeof(buf));
        buf[0] = 0;
        size_t a = av_strlcpy(buf, "ab", size);
        size_t b = av_strlcat(buf, "CD", size);
        size_t c = av_strlcatf(buf, size, "%04x", 15u);
        assert(buf[size ? size : 1] == 0x5a);
        printf("short %zu %zu %zu %zu %s\n", size, a, b, c, buf);
    }
    const char *raw = "abc\0def";
    assert(av_strnstr(raw, "def", 7) == raw + 4);
    assert(!av_strnstr(raw, "def", 6));
    char *a = av_strndup(raw + 4, 2);
    char *b = av_strndup(raw, 0);
    char *c = av_strireplace("aBAbab", "Ab", "Z");
    char *d = av_asprintf("%+06d %.2f %#x %zu %lld %.*s", -7, 2.25, 32u, (size_t)35, -13LL, 3, "alpha");
    assert(a && b && c && d);
    printf("strings %s/%s/%s/%s\n", a, b, c, d);
    av_free(a);
    av_free(b);
    av_free(c);
    av_free(d);
    const char *s = "  'a b'\\ :foo", *rest = NULL;
    a = av_get_token(&s, ":");
    assert(a && !strcmp(a, "a b ") && av_strstart(s, ":", &rest));
    assert(av_stristart(rest, "Fo", &rest) && !strcmp(rest, "o"));
    av_free(a);
    char list[] = ",a;;b,", *save = NULL;
    assert(!strcmp(av_strtok(list, ",;", &save), "a"));
    assert(!strcmp(av_strtok(NULL, ",;", &save), "b"));
    assert(!av_strtok(NULL, ",;", &save) && !save);
    char path[] = "/a/b";
    assert(!strcmp(av_basename(path), "b") && !strcmp(av_dirname(path), "/a"));
    a = av_append_path_component("left/", "/right");
    assert(a && !strcmp(a, "left/right"));
    av_free(a);
    char arg[4];
    assert(av_find_info_tag(arg, sizeof(arg), "k", "?n=2&k=a+bcd") == 1 && !strcmp(arg, "a b"));
    printf("match %d %d %d %d %d %d\n", av_match_name("aac", "-aac,ALL"),
           av_match_list("a:b", "b:c", ':'), av_match_ext("file.Mp4", "mov,mp4"),
           av_match_ext("other.xyz", "-mp4,ALL"), av_match_ext("x.mp4", "-mp4,mp4"),
           av_match_ext("folder/name", "ALL"));

    static const uint8_t utf8[][6] = {{0x61}, {0xe9,0x9b,0xaa}, {0xc0,0x81}, {0xff},
        {0xed,0xa0,0x80}, {0xef,0xbf,0xbe}, {0xf4,0x90,0x80,0x80}, {0xe1,0x80,0x61}, {1}};
    for (size_t i = 0; i < COUNT(utf8); i++) {
        for (unsigned flags = 0; flags < 16; flags += 7) {
            const uint8_t *p = utf8[i];
            int32_t code = -1;
            int rc = av_utf8_decode(&code, &p, utf8[i] + sizeof(utf8[i]), flags);
            printf("utf8 %zu %u %d %" PRId32 " %td\n", i, flags, rc, code, p - utf8[i]);
        }
    }

    AVUUID uuid;
    char text[37];
    assert(!av_uuid_urn_parse("URN:UUID:00112233-4455-6677-8899-AABBCCDDEEFF", uuid));
    av_uuid_unparse(uuid, text);
    assert(!strcmp(text, "00112233-4455-6677-8899-aabbccddeeff"));
    assert(!av_uuid_parse_range(text, text + 36, uuid));
    memset(uuid, 0x5a, sizeof(uuid));
    int rc = av_uuid_parse("00112233-4455-66xz-8899-aabbccddeeff", uuid);
    printf("uuid %d %016" PRIx64 "\n", rc, digest(uuid, sizeof(uuid)));
}

int main(void) {
    print_buffer();
    long_format();
    escaping();
    dictionary();
    strings();
    return 0;
}

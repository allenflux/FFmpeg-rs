/* 时间码、重采样刻度和 128 位整数。原版 integer.h 未安装，下面是原型。 */
#include <assert.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <libavutil/timecode.h>
#include <libavutil/timestamp.h>
#include <libavutil/mathematics.h>
#include <libavutil/log.h>
#include <libavutil/mem.h>

typedef struct { uint16_t v[8]; } AVInteger;
extern AVInteger av_add_i(AVInteger, AVInteger), av_sub_i(AVInteger, AVInteger);
extern AVInteger av_mul_i(AVInteger, AVInteger), av_div_i(AVInteger, AVInteger);
extern AVInteger av_mod_i(AVInteger *, AVInteger, AVInteger), av_shr_i(AVInteger, int);
extern AVInteger av_int2i(int64_t);
extern int64_t av_i2int(AVInteger);
extern int av_log2_i(AVInteger), av_cmp_i(AVInteger, AVInteger);

static uint64_t h = UINT64_C(14695981039346656037);
static void mix(uint64_t n) {
    h = (h ^ n) * UINT64_C(1099511628211);
}
static void wide(AVInteger n) {
    for (int i = 0; i < 8; ++i) mix(n.v[i]);
}
static void integer(void) {
    for (int j = -200; j <= 200; ++j) {
        int64_t val = (int64_t)j * 41934369173;
        AVInteger a = av_int2i(val), b = av_int2i(239 + j), q;
        assert(av_i2int(a) == val);
        wide(av_add_i(a,b)); wide(av_sub_i(a,b)); wide(av_mul_i(a,b));
        wide(av_mod_i(&q,a,b)); wide(q); wide(av_div_i(a,b));
        wide(av_shr_i(a,j%129));
        mix(av_cmp_i(a,b)); mix(av_log2_i(a)); mix(av_gcd(val, 48000));
        mix(av_compare_mod(j+200, 41, 256));
        mix(av_compare_ts(val, (AVRational){1,44100}, val+1, (AVRational){1,48000}));
        mix(av_rescale(val,48000,44100));
        mix(av_rescale_rnd(val,1001,30000,AV_ROUND_DOWN));
        mix(av_rescale_q_rnd(val, (AVRational){1,48000},(AVRational){1,44100},AV_ROUND_UP));
        size_t n;
        assert(!av_size_mult(j+200, j+251, &n));
        mix(n);
    }
    printf("integer %016" PRIx64 "\n",h);
}

int main(void) {
    integer();
    const AVRational rates[] = {{24000,1001},{25,1},{30000,1001},{50,1},{60000,1001},
                                {120,1},{150,1},{1,1},{0,1}};
    int frames[] = {0, 1, 23, 29, 30, 59, 1799, 1800, 17982, 1234567};
    char text[AV_TIMECODE_STR_SIZE], timestamp[AV_TS_MAX_STRING_SIZE];
    for (size_t i=0; i < sizeof(rates)/sizeof(*rates); ++i) {
        AVRational r = rates[i];
        printf("rate %d/%d %d\n", r.num, r.den, av_timecode_check_frame_rate(r));
        for (int flags = 0; flags <= 3; ++flags) {
            AVTimecode tc = {0};
            int ret = av_timecode_init_from_components(&tc, r, flags, 1, 1, 3, 4, NULL);
            printf("init %d %d %d %u\n", flags, ret, tc.start, tc.fps);
            if (ret < 0) continue;
            AVTimecode copy;
            assert(!av_timecode_init(&copy, r, flags, tc.start, NULL));
            for (size_t j = 0; j < sizeof(frames)/sizeof(*frames); ++j) {
                int n = frames[j];
                uint32_t smpte = av_timecode_get_smpte_from_framenum(&tc,n);
                printf("time %d %08x %s ", n, smpte, av_timecode_make_string(&copy,text,n));
                printf("%s ", av_timecode_make_smpte_tc_string(text,smpte,0));
                printf("%s ", av_timecode_make_smpte_tc_string2(text,r,smpte,0,0));
                printf("%s ", av_timecode_make_mpeg_tc_string(text,smpte & 0x1ffffff));
                printf("%08x %s\n", av_timecode_get_smpte(r,flags & 1,4,59,59,n%60),
                       av_ts_make_time_string2(timestamp,n,av_inv_q(r)));
                if (flags & 1) mix(av_timecode_adjust_ntsc_framenum2(n,tc.fps));
            }
        }
    }
    AVTimecode bad;
    assert(av_timecode_init_from_string(&bad,rates[0],"not-a-timecode",NULL) == AVERROR_INVALIDDATA);
    printf("drop %016" PRIx64 "\n",h);
    return 0;
}

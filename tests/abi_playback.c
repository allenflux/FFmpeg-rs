/* 用原版头文件查询真实 MP4，核对容器识别、解码参数、音频平面和时间戳。 */
#include <assert.h>
#include <inttypes.h>
#include <stdio.h>
#include <string.h>
#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/samplefmt.h>
#include <libavutil/avstring.h>

#include <libavutil/pixdesc.h>
#include <libavcodec/bsf.h>

/* 通过列表 API 把 MP4 里的 AVCC 包转换成带起始码的 H.264 包。 */
static void filters(const AVStream *s, const AVPacket *source)
{
    AVBSFList *list = av_bsf_list_alloc();
    AVBSFContext *stage = NULL, *chain = NULL;
    AVPacket *packet = av_packet_clone(source);
    assert(packet && list && av_bsf_alloc(av_bsf_get_by_name("null"), &stage) == 0);
    assert(av_bsf_list_append(list, stage) == 0);
    assert(av_bsf_list_append2(list, "h264_mp4toannexb", NULL) == 0);
    assert(av_bsf_list_finalize(&list, &chain) == 0 && !list && chain);
    assert(avcodec_parameters_copy(chain->par_in, s->codecpar) == 0);
    chain->time_base_in = s->time_base;
    assert(av_bsf_init(chain) == 0);
    assert(av_bsf_send_packet(chain, packet) == 0 && !packet->data);
    assert(av_bsf_receive_packet(chain, packet) == 0);
    assert(packet->size >= 4 && !memcmp(packet->data, "\0\0\0\1", 4));
    uint32_t hash = 0;
    for (int i = 0; i < packet->size; i++) hash = hash * 31 + packet->data[i];
    printf("annexb %d %08x %" PRId64 " %" PRId64 "\n", packet->size, hash, packet->pts, packet->dts);
    av_packet_free(&packet);
    av_bsf_free(&chain);
    list = av_bsf_list_alloc();
    assert(list && av_bsf_list_append2(list, "null", NULL) == 0);
    av_bsf_list_free(&list);
    assert(!list);
}

static int job(AVCodecContext *ctx, void *arg)
{
    assert(ctx->sample_rate == 48000);
    return 3 * *(int *)arg;
}

static int batch(AVCodecContext *ctx, void *arg, int index, int thread)
{
    assert(thread == 0);
    return job(ctx, (int *)arg + index);
}

/* 让解码器使用外部分配的包，校验解码输出和两类默认串行执行回调。 */
static void pcm(int flags)
{
    const AVCodec *decoder = avcodec_find_decoder(AV_CODEC_ID_PCM_S16LE);
    AVCodecContext *ctx = avcodec_alloc_context3(decoder);
    AVFrame *f = av_frame_alloc();
    AVPacket *p = av_packet_alloc();
    assert(decoder && ctx && f && p);
    av_channel_layout_default(&ctx->ch_layout, 2);
    ctx->sample_rate = 48000;
    ctx->thread_count = 1;
    assert(avcodec_open2(ctx, decoder, NULL) == 0);
    int bytes[] = {4, 8, -4}, a[3], b[3];
    assert(avcodec_default_execute(ctx, job, bytes, a, 3, sizeof(int)) == 0);
    assert(avcodec_default_execute2(ctx, batch, bytes, b, 3) == 0);
    for (int i = 0; i < 3; i++) assert(a[i] == bytes[i]*3 && a[i] == b[i]);
    av_channel_layout_default(&f->ch_layout, 2);
    f->sample_rate = 48000;
    f->format = AV_SAMPLE_FMT_S16;
    f->nb_samples = 37;
    assert(avcodec_default_get_buffer2(ctx, f, AV_GET_BUFFER_FLAG_REF) == 0);
    assert(f->data[0] && f->buf[0] && av_frame_is_writable(f));
    printf("buffer %d %d %d\n", f->linesize[0], f->nb_samples, f->format);
    av_frame_unref(f);
    p->pts = 17;
    p->size = 148;
    assert(avcodec_default_get_encode_buffer(ctx, p, AV_GET_ENCODE_BUFFER_FLAG_REF) == 0);
    assert(p->buf && p->data && p->buf->size >= 148 + AV_INPUT_BUFFER_PADDING_SIZE);
    memset(p->data, 0, p->buf->size);
    p->data[0] = 5;
    p->data[146] = 6;
    assert(avcodec_send_packet(ctx, p) == 0);
    av_packet_unref(p);
    int r = avcodec_receive_frame_flags(ctx, f, flags);
    printf("pcm %d %d", flags, r);
    assert(r == 0);
    if (r == 0) {
        assert(f->nb_samples == 37 && f->data[0]);
        printf(" %d %d %" PRId64, f->data[0][0], f->data[0][146], f->pts);
        assert(avcodec_receive_frame_flags(ctx, f, flags) == AVERROR(EAGAIN));
    }
    putchar('\n');
    av_packet_free(&p);
    av_frame_free(&f);
    avcodec_free_context(&ctx);
}

static void pixels(void)
{
    const enum AVPixelFormat list[] = { AV_PIX_FMT_RGB24, AV_PIX_FMT_YUV420P, AV_PIX_FMT_RGBA, AV_PIX_FMT_NONE };
    const enum AVPixelFormat sources[] = {AV_PIX_FMT_RGBA, AV_PIX_FMT_YUV420P, AV_PIX_FMT_YUV422P, AV_PIX_FMT_BGRA};
    for (size_t i = 0; i < sizeof(sources)/sizeof(*sources); i++) {
        int loss = 0;
        enum AVPixelFormat best = avcodec_find_best_pix_fmt_of_list(list, sources[i], 1, &loss);
        printf("pix %d %d %d %d\n", sources[i], best, loss, av_get_pix_fmt_loss(best, sources[i], 1));
    }
}

static void ratio_overrides(AVFormatContext *ctx, AVStream *s)
{
    AVFrame *f = av_frame_alloc();
    assert(f);
    AVRational old = s->sample_aspect_ratio;
    f->sample_aspect_ratio = (AVRational){ 16, 12 };
    s->sample_aspect_ratio = (AVRational){ 0, 1 };
    AVRational fr = av_guess_sample_aspect_ratio(ctx, s, f);
    s->sample_aspect_ratio = (AVRational){ 4, 2 };
    AVRational st = av_guess_sample_aspect_ratio(ctx, s, f);
    s->sample_aspect_ratio = (AVRational){ 0, 1 };
    f->sample_aspect_ratio = (AVRational){ 1, 0 };
    AVRational unknown = av_guess_sample_aspect_ratio(ctx, s, f);
    assert(unknown.num == 0 && unknown.den == 1);
    s->sample_aspect_ratio = old;
    printf("sar override %d/%d %d/%d\n", fr.num, fr.den, st.num, st.den);
    av_frame_free(&f);
}

/* 复制节目和嵌套流组，验证新索引与原索引指向各自上下文。 */
static void programs(void)
{
    AVFormatContext *src = avformat_alloc_context(), *dst = avformat_alloc_context();
    assert(src && dst);
    for (int i = 0; i < 2; i++) {
        AVStream *a = avformat_new_stream(src, NULL), *b = avformat_new_stream(dst, NULL);
        assert(a && b);
        a->id = 41 + i;
        b->id = 42 - i;
        a->codecpar->codec_type = b->codecpar->codec_type = AVMEDIA_TYPE_VIDEO;
    }
    AVProgram *p = av_new_program(src, 7);
    assert(p && av_dict_set(&p->metadata, "title", "main", 0) == 0);
    assert(av_program_add_stream_index2(src, 7, 0) == 0);
    int r = av_program_copy(dst, src, 7, AVFMT_PROGCOPY_MATCH_BY_ID);
    printf("program %d %u", r, dst->nb_programs);
    assert(r >= 0 && dst->nb_programs == 1);
    if (dst->nb_programs) {
        AVProgram *copied = dst->programs[0];
        assert(copied != p && copied->nb_stream_indexes == 1);
        const AVDictionaryEntry *title = av_dict_get(copied->metadata, "title", NULL, 0);
        assert(title);
        printf(" %d %u %s", copied->id, copied->stream_index[0], title->value);
    }
    putchar('\n');
    AVStreamGroup *a = avformat_stream_group_create(src, AV_STREAM_GROUP_PARAMS_TILE_GRID, NULL);
    AVStreamGroup *b = avformat_stream_group_create(src, AV_STREAM_GROUP_PARAMS_TREF, NULL);
    assert(a && b && a->av_class == av_stream_group_get_class());
    assert(avformat_stream_group_add_stream(a, src->streams[0]) == 0);
    assert(avformat_stream_group_add_stream_group(b, a) == 0);
    assert(b->nb_entries == 1 && b->entries[0]->stream_group == a);
    printf("groups %s %s %d\n", avformat_stream_group_name(a->type), avformat_stream_group_name(b->type),
           avformat_stream_group_add_stream_group(b, a));
    avformat_free_context(src);
    avformat_free_context(dst);
}

/* 本地文件不接受 RTSP 指令，核对错误码以及回复槽的所有权。 */
static void controls(AVFormatContext *ctx)
{
    AVRTSPCommandRequest request = {0};
    void *reply = NULL;
    int cmd = avformat_send_command(ctx, AVFORMAT_COMMAND_RTSP_SET_PARAMETER, &request);
    int r = avformat_receive_command_reply(ctx, AVFORMAT_COMMAND_RTSP_SET_PARAMETER, &reply);
    printf("command %d %d %d\n", cmd, r, !!reply);
    assert(!reply);
}

/* 用单轨 MP4 走非交错写入，确保调用者持有的包在返回后仍可复用。 */
static void remux(const AVStream *source, const AVPacket *pkt)
{
    AVFormatContext *out = NULL;
    assert(avformat_alloc_output_context2(&out, NULL, "mp4", NULL) == 0);
    AVStream *s = avformat_new_stream(out, NULL);
    assert(s && avcodec_parameters_copy(s->codecpar, source->codecpar) == 0);
    s->codecpar->codec_tag = 0;
    s->time_base = source->time_base;
    assert(avio_open_dyn_buf(&out->pb) == 0);
    int init = avformat_init_output(out, NULL);
    assert(init >= 0);
    int header = avformat_write_header(out, NULL);
    assert(header >= 0);
    int64_t dts = -9, wall = -7;
    int time = av_get_output_timestamp(out, 0, &dts, &wall);
    int query = av_write_uncoded_frame_query(out, 0);
    AVFrame *a = av_frame_alloc(), *b = av_frame_alloc();
    assert(a && b);
    int direct = av_write_uncoded_frame(out, 0, a);
    int inter = av_interleaved_write_uncoded_frame(out, 0, b);
    printf("mp4 %d %d %d %d %d %d\n", init, header, time, query, direct, inter);
    AVPacket *copy = av_packet_clone(pkt);
    assert(copy);
    copy->stream_index = 0;
    av_packet_rescale_ts(copy, source->time_base, s->time_base);
    assert(av_write_frame(out, copy) == 0 && copy->size == pkt->size && copy->data == pkt->data);
    av_packet_free(&copy);
    assert(av_write_trailer(out) == 0);
    uint8_t *data = NULL;
    int len = avio_close_dyn_buf(out->pb, &data);
    out->pb = NULL;
    assert(len > pkt->size && !memcmp(data + 4, "ftyp", 4));
    av_free(data);
    avformat_free_context(out);
}

#define COUNT(x) (sizeof(x) / sizeof(*(x)))

static const char *name(const char *s) { return s ? s : "-"; }

/* 两个库可用的编解码器集合不同，检查业务需要的输入、输出和解码器是否能找到。 */
static void registry(void)
{
    void *state = NULL;
    const AVCodec *codec;
    const AVInputFormat *in;
    const AVOutputFormat *out;
    int aac = 0, h264 = 0, wav = 0, mov = 0, mp4 = 0;
    while ((codec = av_codec_iterate(&state))) {
        if (!av_codec_is_decoder(codec)) continue;
        aac |= codec->id == AV_CODEC_ID_AAC;
        h264 |= codec->id == AV_CODEC_ID_H264;
    }
    state = NULL;
    while ((in = av_demuxer_iterate(&state))) {
        wav |= !strcmp(in->name, "wav");
        mov |= av_match_name("mov", in->name) > 0;
    }
    state = NULL;
    while ((out = av_muxer_iterate(&state))) mp4 |= !strcmp(out->name, "mp4");
    assert(aac && h264 && wav && mov && mp4);
    printf("classes %s %s\n", avcodec_get_class()->class_name, avcodec_get_subtitle_rect_class()->class_name);
    const unsigned lengths[] = {0, 1, 254, 255, 256, 1024};
    for (size_t i = 0; i < COUNT(lengths); i++) {
        unsigned char data[8];
        unsigned n = av_xiphlacing(data, lengths[i]);
        assert(n <= sizeof(data));
        printf("lace %u %u ", lengths[i], n);
        for (unsigned j = 0; j < n; j++) printf("%02x", data[j]);
        putchar('\n');
    }
}

static void tags(void)
{
    const struct AVCodecTag *groups[] = {avformat_get_mov_audio_tags(), avformat_get_mov_video_tags(),
                                        avformat_get_riff_audio_tags(), avformat_get_riff_video_tags()};
    const enum AVCodecID ids[] = { AV_CODEC_ID_PCM_S16LE, AV_CODEC_ID_AAC, AV_CODEC_ID_MP3,
        AV_CODEC_ID_H264, AV_CODEC_ID_HEVC, AV_CODEC_ID_MPEG4, AV_CODEC_ID_FLAC, AV_CODEC_ID_OPUS };
    for (size_t i = 0; i < COUNT(groups); i++) {
        const struct AVCodecTag *table[] = { groups[i], NULL };
        assert(table[0]);
        for (size_t j = 0; j < COUNT(ids); j++) {
            unsigned tag = av_codec_get_tag(table, ids[j]), tag2 = 0;
            int found = av_codec_get_tag2(table, ids[j], &tag2);
            if (found) assert(tag == tag2);
            printf("tag %zu %d %d %08x %d\n", i, ids[j], found, tag, av_codec_get_id(table, tag));
        }
    }
}

static void formats(void)
{
    const char *paths[] = {"a.mp4", "a.mov", "a.mkv", "a.wav", "a.mp3", "a.ts", "a.webm", "a.m4a", "a.unknown"};
    for (size_t i = 0; i < COUNT(paths); i++) {
        const AVOutputFormat *fmt = av_guess_format(NULL, paths[i], NULL);
        printf("format %s %s", paths[i], fmt ? fmt->name : "-");
        if (fmt) {
            printf(" codec=%d,%d", av_guess_codec(fmt, NULL, paths[i], NULL, AVMEDIA_TYPE_VIDEO),
                   av_guess_codec(fmt, NULL, paths[i], NULL, AVMEDIA_TYPE_AUDIO));
            /* WAV 后端只写 PCM，其他容器用源文件的 AAC、H.264 组合。 */
            enum AVCodecID audio = !strcmp(fmt->name, "wav") ? AV_CODEC_ID_PCM_S16LE : AV_CODEC_ID_AAC;
            printf(" query=%d,%d", avformat_query_codec(fmt, audio, FF_COMPLIANCE_NORMAL),
                   avformat_query_codec(fmt, AV_CODEC_ID_H264, FF_COMPLIANCE_NORMAL));
        }
        putchar('\n');
    }
    char path[64];
    assert(av_get_frame_filename(path, sizeof(path), "frame-%04d.png", 123) == 0);
    printf("filename %s\n", path);
}

static void duration(enum AVCodecID id, int rate, int ch, int size, int samples)
{
    AVCodecContext *ctx = avcodec_alloc_context3(NULL);
    AVCodecParameters *par = avcodec_parameters_alloc();
    assert(ctx && par);
    par->codec_type = AVMEDIA_TYPE_AUDIO;
    par->codec_id = id;
    par->frame_size = samples;
    par->sample_rate = rate;
    av_channel_layout_default(&par->ch_layout, ch);
    assert(avcodec_parameters_to_context(ctx, par) == 0);
    printf("duration %s %d %d %d %d %d %d %d %d\n", avcodec_get_name(id), rate, ch, size, samples,
           av_get_bits_per_sample(id), av_get_exact_bits_per_sample(id),
           av_get_audio_frame_duration(ctx, size), av_get_audio_frame_duration2(par, size));
    avcodec_free_context(&ctx);
    avcodec_parameters_free(&par);
}

static void external_audio(enum AVSampleFormat fmt, int channels, int align)
{
    AVFrame *f = av_frame_alloc();
    assert(f);
    f->nb_samples = 37;
    const int planes = av_sample_fmt_is_planar(fmt) ? channels : 1;
    int stride = 0;
    int size = av_samples_get_buffer_size(&stride, channels, f->nb_samples, fmt, align);
    assert(size > 0);
    uint8_t *data = av_mallocz(size);
    assert(data);
    int short_buf = avcodec_fill_audio_frame(f, channels, fmt, data, size - 1, align);
    int ret = avcodec_fill_audio_frame(f, channels, fmt, data, size, align);
    printf("planes %s %d %d %d %d %d %d", av_get_sample_fmt_name(fmt), channels, align, size,
           short_buf, ret, f->linesize[0]);
    assert(short_buf == AVERROR(EINVAL) && ret == size);
    if (ret >= 0) {
        assert(f->linesize[0] == stride && !f->buf[0]);
        for (int i = 0; i < planes; i++) {
            assert(f->extended_data[i] == data + i * stride);
            if (i < AV_NUM_DATA_POINTERS) assert(f->data[i] == f->extended_data[i]);
            printf(" %td", f->extended_data[i] - data);
        }
    }
    putchar('\n');
    av_frame_free(&f);
    av_free(data);
}

static void audios(void)
{
    duration(AV_CODEC_ID_AAC, 44100, 2, 380, 1024);
    duration(AV_CODEC_ID_AAC, 44100, 2, 0, 1024);
    duration(AV_CODEC_ID_PCM_S16LE, 48000, 2, 4100, 0);
    duration(AV_CODEC_ID_PCM_S24BE, 48000, 2, 4096, 0);
    duration(AV_CODEC_ID_PCM_F32LE, 44100, 6, 4800, 0);
    duration(AV_CODEC_ID_MP3, 22050, 2, 512, 0);
    duration(AV_CODEC_ID_MP3, 48000, 2, 512, 0);
    duration(AV_CODEC_ID_AC3, 48000, 6, 512, 0);
    duration(AV_CODEC_ID_ADPCM_IMA_QT, 44100, 2, 68, 0);
    duration(AV_CODEC_ID_ADPCM_IMA_WAV, 44100, 2, 1024, 0);
    duration(AV_CODEC_ID_AMR_NB, 8000, 1, 32, 0);
    duration(AV_CODEC_ID_AMR_WB, 16000, 1, 64, 0);
    external_audio(AV_SAMPLE_FMT_S16, 2, 1);
    external_audio(AV_SAMPLE_FMT_FLTP, 2, 0);
    external_audio(AV_SAMPLE_FMT_S32P, 6, 32);
    external_audio(AV_SAMPLE_FMT_FLTP, 10, 1);
}

/* 预读会先更新解析器，交付缓存包时不重复推进。刷新后按新包重新建立。 */
static void parser_state(AVStream *stream)
{
    AVCodecParserContext *p = av_stream_get_parser(stream);
    if (!p) {
        printf("parser %d none\n", stream->index);
        return;
    }
    printf("parser %d %d %" PRId64 " %" PRId64 " %" PRId64 " %" PRId64 " %" PRId64
           " %d %d %d %d %d %d\n", stream->index, p->flags, p->pos, p->pts, p->dts,
           p->cur_offset, p->frame_offset, p->key_frame, p->pict_type, p->width, p->height, p->format, p->field_order);
}

static void input(const char *path)
{
    AVFormatContext *ctx = NULL;
    assert(avformat_open_input(&ctx, path, NULL, NULL) == 0);
    for (unsigned i = 0; i < ctx->nb_streams; i++) parser_state(ctx->streams[i]);
    assert(avformat_find_stream_info(ctx, NULL) >= 0);
    int v = av_find_best_stream(ctx, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    int a = av_find_best_stream(ctx, AVMEDIA_TYPE_AUDIO, -1, -1, NULL, 0);
    assert(a >= 0 && v >= 0);
    AVStream *s = ctx->streams[v];
    int selected = av_find_default_stream_index(ctx);
    s->discard = AVDISCARD_ALL;
    int audio = av_find_default_stream_index(ctx);
    s->discard = AVDISCARD_DEFAULT;
    assert(selected == v && audio == a);
    printf("choose %d %d %d %d\n", v, a, selected, audio);
    AVRational rate = av_guess_frame_rate(ctx, s, NULL);
    AVRational ratio = av_guess_sample_aspect_ratio(ctx, s, NULL);
    printf("rate %d/%d sar %d/%d\n", rate.num, rate.den, ratio.num, ratio.den);
    ratio_overrides(ctx, s);
    controls(ctx);
    av_dump_format(ctx, 0, path, 0);
    for (unsigned i = 0; i < ctx->nb_streams; i++) {
        AVStream *st = ctx->streams[i];
        AVCodecParameters *p = st->codecpar;
        const AVCodec *codec = avcodec_find_decoder(p->codec_id);
        AVCodecContext *dec = avcodec_alloc_context3(codec);
        assert(codec && dec && avcodec_parameters_to_context(dec, p) == 0);
        printf("stream %u %s %s %s parser=%d\n", i, name(av_get_media_type_string(p->codec_type)),
               codec->name, name(av_get_profile_name(codec, p->profile)), !!av_stream_get_parser(st));
        parser_state(st);
        char text[512];
        avcodec_string(text, sizeof(text), dec, 0);
        printf("description %s\n", text);
        avcodec_free_context(&dec);
    }
    int pause = av_read_pause(ctx);
    int play = av_read_play(ctx);
    printf("control %d %d\n", pause, play);
    assert(avformat_queue_attached_pictures(ctx) == 0);
    AVPacket *pkt = av_packet_alloc();
    assert(pkt);
    for (int i = 0; i < 7; i++) {
        if (i == 3) {
            assert(avformat_flush(ctx) == 0);
            parser_state(s);
            parser_state(ctx->streams[a]);
        }
        int r = av_read_frame(ctx, pkt);
        assert(r == 0);
        printf("packet %d %d %" PRId64 " %" PRId64 " %" PRId64 " %d\n",
               i, pkt->stream_index, pkt->pts, pkt->dts, pkt->duration, pkt->size);
        parser_state(ctx->streams[pkt->stream_index]);
        if (i == 0) {
            assert(pkt->stream_index == v && pkt->size >= 8);
            filters(s, pkt);
            remux(s, pkt);
            av_pkt_dump2(stdout, pkt, 0, ctx->streams[pkt->stream_index]);
            av_pkt_dump_log2(ctx, AV_LOG_DEBUG, pkt, 0, ctx->streams[pkt->stream_index]);
            av_hex_dump_log(ctx, AV_LOG_DEBUG, pkt->data, 8);
        }
        av_packet_unref(pkt);
    }
    av_packet_free(&pkt);
    avformat_close_input(&ctx);
}

int main(int argc, char **argv)
{
    assert(argc == 2);
    av_log_set_level(AV_LOG_ERROR);
    setbuf(stdout, NULL);
    assert(avformat_network_init() == 0);
    pcm(0);
    pcm(AV_CODEC_RECEIVE_FRAME_FLAG_SYNCHRONOUS);
    pixels();
    programs();
    registry();
    tags();
    formats();
    audios();
    input(argv[1]);
    assert(avformat_network_deinit() == 0);
    return 0;
}

//! DV25 的 DIF 序列按固定位置交错。上下文由调用方直接 av_free，待取音频也放在同一块内存中。
use super::*;
struct Dv {
    ctx: *mut Context,
    video: *mut AvStream,
    audio: *mut AvStream,
    vpts: i64,
    apts: i64,
    duration: i64,
    pos: i64,
    len: usize,
    pcm: [u8; 8192],
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_dv_init_demux(ctx: *mut Context) -> *mut Dv {
    let dv = av_mallocz(size_of::<Dv>()).cast::<Dv>();
    if dv.is_null() {
        return dv;
    }
    // SAFETY: 新分配对象只有整数和指针字段；父上下文拥有新增的流。
    unsafe {
        let video = output::avformat_new_stream(ctx, null());
        if video.is_null() {
            av_free(dv.cast());
            return null_mut();
        }
        (*dv).video = video;
        (*dv).ctx = ctx;
        (*video).time_base = Ratio { num: 1, den: 60000 };
        (*video).pts_wrap_bits = 64;
        (*video).start_time = 0;
        (*(*video).codecpar).codec_type = 0;
        (*(*video).codecpar).codec_id = 24;
        (*ctx).ctx_flags |= 1;
    }
    dv
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_dv_get_packet(p: *mut Dv, pkt: *mut Packet) -> i32 {
    // SAFETY: 按原有借用约定，数据在下次解析前有效。调用方不可释放 PCM 指针。
    unsafe {
        let (Some(d), Some(pkt)) = (p.as_mut(), pkt.as_mut()) else {
            return EINVAL;
        };
        if d.len == 0 {
            return -1;
        }
        pkt.size = d.len as i32;
        pkt.data = d.pcm.as_mut_ptr();
        pkt.stream_index = (*d.audio).index;
        pkt.pos = d.pos;
        pkt.flags = 1;
        pkt.pts = d.apts;
        pkt.duration = d.duration;
        d.apts = d.apts.saturating_add(d.duration);
        d.len = 0;
        pkt.size
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_dv_produce_packet(
    p: *mut Dv,
    pkt: *mut Packet,
    data: *mut u8,
    size: i32,
    pos: i64,
) -> i32 {
    if p.is_null() || data.is_null() || size < 120000 {
        return INVALID;
    }
    // SAFETY: buf_size 由调用方提供。按制式验证完整帧长度后再访问 DIF 块和当前上下文持有的流。
    unsafe {
        let d = &mut *p;
        let buf = std::slice::from_raw_parts(data, size as usize);
        let pal = buf[3] & 128 != 0;
        let sequences = if pal { 12 } else { 10 };
        let frame = sequences * 12000;
        if buf.len() < frame || buf[0] >> 5 != 0 {
            return INVALID;
        }
        if buf[451] & 31 != 0 {
            return ENOSYS;
        }
        d.len = 0;
        let blocks =
            || (0..sequences).flat_map(|i| (0..9).map(move |j| (i, j, i * 12000 + 480 + j * 1280)));
        if let Some((_, _, offset)) = blocks().find(|&(_, _, k)| buf[k + 3] == 0x50) {
            let pack = &buf[offset + 3..offset + 8];
            let idx = ((pack[4] >> 3) & 7) as usize;
            if idx > 2 || pack[4] & 7 != 0 {
                return ENOSYS;
            }
            let rate = [48000, 44100, 32000][idx];
            let samples = if pal {
                [1896, 1742, 1264]
            } else {
                [1580, 1452, 1053]
            }[idx]
                + usize::from(pack[1] & 63);
            if d.audio.is_null() {
                d.audio = output::avformat_new_stream(d.ctx, null());
                if d.audio.is_null() {
                    return ENOMEM;
                }
                (*d.audio).time_base = Ratio {
                    num: 1,
                    den: 14112000,
                };
                (*d.audio).pts_wrap_bits = 64;
                (*d.audio).start_time = 0;
            }
            let par = &mut *(*d.audio).codecpar;
            par.codec_type = 1;
            par.codec_id = 65536;
            par.format = 1;
            par.sample_rate = rate;
            par.ch_layout = ChannelLayout {
                order: 1,
                nb_channels: 2,
                mask: 3,
                opaque: null_mut(),
            };
            par.bit_rate = i64::from(rate) * 32;
            par.bits_per_coded_sample = 16;
            par.block_align = 4;
            d.len = samples * 4;
            d.duration = (samples as i64) * 14112000 / i64::from(rate);
            d.pos = pos;
            d.pcm.fill(0);
            // 前后两个半帧分别存放左右声道，块内每隔 90（NTSC）或 108（PAL）个采样交错。
            let half = sequences / 2;
            let group = 3 * sequences;
            for (i, j, k) in blocks() {
                let base =
                    (6 * (i % half) + group - 10 * (j / 3)) % group + group * (j % 3) + i / half;
                for n in 0..36 {
                    let dst = 2 * (base + n * group * 3);
                    if dst >= d.len {
                        break;
                    }
                    let src = k + 8 + 2 * n;
                    let value = i16::from_be_bytes([buf[src], buf[src + 1]]);
                    if value != i16::MIN {
                        d.pcm[dst..dst + 2].copy_from_slice(&value.to_le_bytes())
                    }
                }
            }
        }
        let Some(pkt) = pkt.as_mut() else {
            return d.len as i32;
        };
        let s = &mut *d.video;
        let par = &mut *s.codecpar;
        par.width = 720;
        par.height = if pal { 576 } else { 480 };
        par.format = if pal && buf[4] & 7 == 0 { 0 } else { 7 };
        let wide = buf[453] == 0x61 && (buf[455] & 7 == 2 || buf[4] & 7 == 0 && buf[455] & 7 == 7);
        let (num, den) = match (pal, wide) {
            (true, false) => (16, 15),
            (true, true) => (64, 45),
            (false, false) => (8, 9),
            (false, true) => (32, 27),
        };
        s.sample_aspect_ratio = Ratio { num, den };
        s.avg_frame_rate = if pal {
            Ratio { num: 25, den: 1 }
        } else {
            Ratio {
                num: 30000,
                den: 1001,
            }
        };
        par.framerate = s.avg_frame_rate;
        pkt.data = data;
        pkt.pos = pos;
        pkt.size = frame as i32;
        pkt.flags |= 1;
        pkt.stream_index = s.index;
        pkt.pts = d.vpts;
        pkt.duration = if pal { 2400 } else { 2002 };
        par.bit_rate = (frame as i64 * 8 * 60000 + pkt.duration / 2) / pkt.duration;
        d.vpts = d.vpts.saturating_add(pkt.duration);
        pkt.size
    }
}

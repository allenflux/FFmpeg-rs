//! 单轨 ISO BMFF 初始化段。媒体数据仅由后续 moof/trun 索引，故此处样本表保持为空。
use super::*;

fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

// 只处理配置和固定长度描述，调用方已限定 extradata 不超过 64 KiB。
fn atom(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&(8 + body.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(body);
    out
}
fn full(tag: &[u8; 4], version_flags: u32, body: &[u8]) -> Vec<u8> {
    let mut data = version_flags.to_be_bytes().to_vec();
    data.extend_from_slice(body);
    atom(tag, &data)
}

fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
    // ISO 14496-1 描述符长度每字节使用七位，允许用四字节定长表示。
    let mut out = vec![tag];
    for shift in [21, 14, 7, 0] {
        out.push(((body.len() >> shift) & 127) as u8 | if shift == 0 { 0 } else { 128 })
    }
    out.extend_from_slice(body);
    out
}
fn sample_entry(s: &Stream, config: &[u8], bitrate: u32) -> Vec<u8> {
    let mut data = words(&[0, 1]); // 6 字节预留和 1 起始的数据引用编号。
    if s.codec_id == CodecId::H264 {
        data.extend_from_slice(&[0; 16]);
        data.extend_from_slice(&(s.width as u16).to_be_bytes());
        data.extend_from_slice(&(s.height as u16).to_be_bytes());
        data.extend_from_slice(&words(&[72 << 16, 72 << 16, 0]));
        data.extend_from_slice(&1u16.to_be_bytes());
        data.extend_from_slice(&[0; 32]);
        data.extend_from_slice(&[0, 24, 255, 255]);
        data.extend_from_slice(&atom(b"avcC", config));
        atom(b"avc1", &data)
    } else {
        data.extend_from_slice(&[0; 8]);
        data.extend_from_slice(&s.channels.to_be_bytes());
        data.extend_from_slice(&16u16.to_be_bytes());
        // 采样率超过 16.16 格式可表示的范围时，读取器从 AudioSpecificConfig 取精确值。
        data.extend_from_slice(&words(&[
            0,
            if s.sample_rate <= 65535 {
                s.sample_rate << 16
            } else {
                0
            },
        ]));
        let mut decoder = vec![0x40, 0x15, 0, 0, 0];
        decoder.extend_from_slice(&words(&[bitrate, bitrate]));
        decoder.extend_from_slice(&descriptor(5, config));
        let mut es = vec![0, 1, 0];
        es.extend_from_slice(&descriptor(4, &decoder));
        es.extend_from_slice(&descriptor(6, &[2]));
        data.extend_from_slice(&full(b"esds", 0, &descriptor(3, &es)));
        atom(b"mp4a", &data)
    }
}

/// 每个文件只有一个自包含分片。索引里的首个可见 PTS 和时长必须用 MPD
/// 的展示时间轴，不能把 AAC 预卷及最后一包的填充采样也算入可播放区间。
pub(super) fn prefix(t: &Track, len: usize, elapsed: u64) -> Result<Vec<u8>> {
    let duration = u32::try_from(elapsed).map_err(|_| Error::invalid("分片展示时间过长"))?;
    let size = u32::try_from(len)
        .ok()
        .filter(|n| *n < 1 << 31)
        .ok_or_else(|| Error::invalid("分片超过 sidx 引用范围"))?;
    let mut data = atom(b"styp", b"msdh\0\0\0\0msdhmsix");
    let mut index = words(&[t.id + 1, t.scale]);
    index.extend_from_slice(&t.span.to_be_bytes());
    let sap = if t.samples.first().is_some_and(|s| s.keyframe) {
        1 << 31
    } else {
        0
    };
    index.extend_from_slice(&words(&[0, 0, 1, size, duration, sap]));
    data.extend_from_slice(&full(b"sidx", 1 << 24, &index));
    Ok(data)
}

pub(super) fn segment(t: &Track, bitrate: u32) -> Vec<u8> {
    let id = t.id + 1;
    let s = &t.stream;
    let video = t.video();
    let matrix = words(&[65536, 0, 0, 0, 65536, 0, 0, 0, 1 << 30]);
    let mut mvhd = words(&[0, 0, t.scale, 0, 65536, 1 << 24, 0, 0]);
    mvhd.extend_from_slice(&matrix);
    mvhd.extend_from_slice(&[0; 24]);
    mvhd.extend_from_slice(&(id + 1).to_be_bytes());
    let mut moov = full(b"mvhd", 0, &mvhd);
    let mut tkhd = words(&[0, 0, id, 0, 0, 0, 0, 0, if video { 0 } else { 1 << 24 }]);
    tkhd.extend_from_slice(&matrix);
    tkhd.extend_from_slice(&words(&[s.width << 16, s.height << 16]));
    let mut trak = full(b"tkhd", 3, &tkhd);
    // 保留负 DTS 和编码器预热包。编辑表仅位于初始化段，不能在每个分片重复扣除延迟。
    if t.edit > 0 {
        let mut body = words(&[1, 0, 0]);
        body.extend_from_slice(&t.edit.to_be_bytes());
        body.extend_from_slice(&65536u32.to_be_bytes());
        trak.extend_from_slice(&atom(b"edts", &full(b"elst", 1 << 24, &body)));
    }
    let mut mdia = full(b"mdhd", 0, &words(&[0, 0, t.scale, 0, 0x55c4_0000]));
    let mut hdlr = vec![0; 4];
    hdlr.extend_from_slice(if video { b"vide" } else { b"soun" });
    hdlr.extend_from_slice(&[0; 13]);
    mdia.extend_from_slice(&full(b"hdlr", 0, &hdlr));
    let mut minf = if video {
        full(b"vmhd", 1, &[0; 8])
    } else {
        full(b"smhd", 0, &[0; 4])
    };
    let mut reference = words(&[1]);
    reference.extend_from_slice(&full(b"url ", 1, &[]));
    minf.extend_from_slice(&atom(b"dinf", &full(b"dref", 0, &reference)));
    let mut desc = words(&[1]);
    desc.extend_from_slice(&sample_entry(s, &t.config, bitrate));
    let mut stbl = full(b"stsd", 0, &desc);
    for tag in [b"stts", b"stsc", b"stsz", b"stco"] {
        stbl.extend_from_slice(&full(
            tag,
            0,
            if tag == b"stsz" { &[0; 8] } else { &[0; 4] },
        ));
    }
    minf.extend_from_slice(&atom(b"stbl", &stbl));
    mdia.extend_from_slice(&atom(b"minf", &minf));
    trak.extend_from_slice(&atom(b"mdia", &mdia));
    moov.extend_from_slice(&atom(b"trak", &trak));
    moov.extend_from_slice(&atom(b"mvex", &full(b"trex", 0, &words(&[id, 1, 0, 0, 0]))));
    let mut file = atom(b"ftyp", b"iso6\0\0\x02\0iso6dashcmfc");
    file.extend_from_slice(&atom(b"moov", &moov));
    file
}

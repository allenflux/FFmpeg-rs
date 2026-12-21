// SPDX-License-Identifier: LGPL-2.1-or-later
//! 根据 FFmpeg libavformat/id3v2/writer.c 写入 MP3 文本帧、语言和私有标签。
//! 只暂存受限的标签数据。补齐部分分段写出，使管道和普通文件的长度字段一致。
use super::{Job, Result};
use rff_core::Dictionary;
use std::io::Write;

#[derive(Default, Clone)]
pub(crate) struct Settings {
    pub(crate) version: Option<u8>,
    pub(crate) padding: Option<usize>,
    pub(crate) no_xing: bool,
    pub(crate) order: Vec<String>,
    keep: Vec<String>,
}

impl Settings {
    pub(crate) fn keep(&mut self, spec: &str, key: &str) -> Result<()> {
        match spec {
            "" | "g" => self.keep.push(key.to_owned()),
            "s" | "s:a" | "s:v" | "s:s" => {}
            _ if spec.starts_with("s:") => {
                let stream = &spec[2..];
                let index = stream
                    .strip_prefix("a:")
                    .or_else(|| stream.strip_prefix("v:"))
                    .unwrap_or(stream);
                if index.parse::<usize>().is_err() {
                    return Err(format!(
                        "Trailing garbage at the end of a stream specifier: {stream}"
                    )
                    .into());
                }
            }
            _ => return Err(format!("Invalid metadata type {spec}").into()),
        }
        Ok(())
    }

    pub(super) fn retain(&self, key: &str) -> bool {
        // 音频重新编码后，旧的无缝播放延迟和响度测量已经失效。
        !matches!(
            key,
            "iTunPGAP"
                | "comment-iTunPGAP-eng"
                | "iTunSMPB"
                | "comment-iTunSMPB-eng"
                | "gapless_playback"
                | "iTunNORM"
                | "comment-iTunNORM-eng"
        ) || self.keep.iter().any(|v| v == key)
    }
    pub(super) fn explicit(&self) -> bool {
        self.version.is_some() || self.padding.is_some() || self.no_xing
    }
}

// ISO 639-2 书目与术语代码对应 libavformat/avlanguage.c，
// Cyril Comparon、Larbi Joubala、Resonate-MP4，2009。
const CODES: &str = "
aar abk ace ach ada ady afa afh afr ain aka akk alb ale alg alt amh ang anp apa ara arc
arg arm arn arp art arw asm ast ath aus ava ave awa aym aze bad bai bak bal bam ban baq
bas bat bej bel bem ben ber bho bih bik bin bis bla bnt bod bos bra bre btk bua bug bul
bur byn cad cai car cat cau ceb cel ces cha chb che chg chi chk chm chn cho chp chr chu
chv chy cmc cop cor cos cpe cpf cpp cre crh crp csb cus cym cze dak dan dar day del den
deu dgr din div doi dra dsb dua dum dut dyu dzo efi egy eka ell elx eng enm epo est eus
ewe ewo fan fao fas fat fij fil fin fiu fon fra fre frm fro frr frs fry ful fur gaa gay
gba gem geo ger gez gil gla gle glg glv gmh goh gon gor got grb grc gre grn gsw guj gwi
hai hat hau haw heb her hil him hin hit hmn hmo hrv hsb hun hup hye iba ibo ice ido iii
ijo iku ile ilo ina inc ind ine inh ipk ira iro isl ita jav jbo jpn jpr jrb kaa kab kac
kal kam kan kar kas kat kau kaw kaz kbd kha khi khm kho kik kin kir kmb kok kom kon kor
kos kpe krc krl kro kru kua kum kur kut lad lah lam lao lat lav lez lim lin lit lol loz
ltz lua lub lug lui lun luo lus mac mad mag mah mai mak mal man mao map mar mas may mdf
mdr men mga mic min mis mkd mkh mlg mlt mnc mni mno moh mon mos mri msa mul mun mus mwl
mwr mya myn myv nah nai nap nau nav nbl nde ndo nds nep new nia nic niu nld nno nob nog
non nor nqo nso nub nwc nya nym nyn nyo nzi oci oji ori orm osa oss ota oto paa pag pal
pam pan pap pau peo per phi phn pli pol pon por pra pro pus que raj rap rar roa roh rom
ron rum run rup rus sad sag sah sai sal sam san sas sat scn sco sel sem sga sgn shn sid
sin sio sit sla slk slo slv sma sme smi smj smn smo sms sna snd snk sog som son sot spa
sqi srd srn srp srr ssa ssw suk sun sus sux swa swe syc syr tah tai tam tat tel tem ter
tet tgk tgl tha tib tig tir tiv tkl tlh tli tmh tog ton tpi tsi tsn tso tuk tum tup tur
tut tvl twi tyv udm uga uig ukr umb und urd uzb vai ven vie vol vot wak wal war was wel
wen wln wol xal xho yao yap yid yor ypk zap zbl zen zha zho znd zul zun zxx zza
";

fn language(name: &str) -> bool {
    name.len() == 3 && CODES.split_ascii_whitespace().any(|c| name == c)
}

fn comment(key: &str) -> Option<(&str, &str, &str)> {
    for (name, tag) in [("comment", "COMM"), ("lyrics", "USLT")] {
        if key == name || key == tag {
            return Some((tag, "und", ""));
        }
        if let Some(tail) = key.strip_prefix(name).and_then(|s| s.strip_prefix('-')) {
            // 尾横线强制将前缀当作描述符，例如 comment-eng- 不表示英文。
            return Some(match tail.rsplit_once('-') {
                Some((d, "")) => (tag, "und", d),
                Some((d, lang)) if language(lang) => (tag, lang, d),
                None if language(tail) => (tag, tail, ""),
                _ => (tag, "und", tail),
            });
        }
    }
    None
}

const TEXT: &[(&str, &str)] = &[
    ("album", "TALB"),
    ("composer", "TCOM"),
    ("genre", "TCON"),
    ("copyright", "TCOP"),
    ("encoded_by", "TENC"),
    ("title", "TIT2"),
    ("language", "TLAN"),
    ("artist", "TPE1"),
    ("album_artist", "TPE2"),
    ("performer", "TPE3"),
    ("disc", "TPOS"),
    ("publisher", "TPUB"),
    ("track", "TRCK"),
    ("encoder", "TSSE"),
];

fn text_id(key: &str, version: u8) -> Option<&str> {
    if let Some((_, tag)) = TEXT.iter().find(|(k, _)| key.eq_ignore_ascii_case(k)) {
        return Some(tag);
    }
    if version == 4 {
        match key {
            "date" => return Some("TDRC"),
            "creation_time" => return Some("TDEN"),
            "album-sort" => return Some("TSOA"),
            "artist-sort" => return Some("TSOP"),
            "title-sort" => return Some("TSOT"),
            "disc_subtitle" => return Some("TSST"),
            "grouping" => return Some("TIT1"),
            _ => {}
        }
    }
    let common = "TALB TBPM TCOM TCON TCOP TDLY TENC TEXT TFLT TIT1 TIT2 TIT3 TKEY TLAN TLEN TMED TOAL TOFN TOLY TOPE TOWN TPE1 TPE2 TPE3 TPE4 TPOS TPUB TRCK TRSN TRSO TSRC TSSE";
    let specific = if version == 3 {
        "TDAT TIME TORY TRDA TSIZ TYER"
    } else {
        "TDEN TDOR TDRC TDRL TDTG TIPL TMCL TMOO TPRO TSOA TSOP TSOT TSST"
    };
    common
        .split_ascii_whitespace()
        .chain(specific.split_ascii_whitespace())
        .any(|id| key == id)
        .then_some(key)
}

fn safe(len: usize) -> [u8; 4] {
    [21, 14, 7, 0].map(|shift| ((len >> shift) & 127) as u8)
}

fn string(data: &mut Vec<u8>, text: &str, encoding: u8) {
    if encoding == 1 {
        data.extend([0xff, 0xfe]);
        for unit in text.encode_utf16().chain([0]) {
            data.extend(unit.to_le_bytes());
        }
    } else {
        data.extend_from_slice(text.as_bytes());
        data.push(0);
    }
}

fn frame(data: &mut Vec<u8>, version: u8, key: &str, value: &str, budget: usize) -> Result<()> {
    if value.is_empty() {
        return Ok(());
    }
    let cap = key
        .len()
        .saturating_add(value.len())
        .saturating_mul(2)
        .saturating_add(32);
    if cap > budget.saturating_sub(data.len()) {
        return Err("ID3 标签超过内存预算".into());
    }
    data.try_reserve(cap)?;
    let start = data.len();
    data.extend([0; 10]);
    let tag = if let Some(owner) = key.strip_prefix("id3v2_priv.") {
        string(data, owner, 0);
        let mut bytes = value.as_bytes();
        while let Some((&b, rest)) = bytes.split_first() {
            if let Some(hex) = bytes.strip_prefix(b"\\x") {
                let pair = hex.get(..2).ok_or("私有标签的转义序列不完整")?;
                data.push(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?);
                bytes = &hex[2..];
            } else {
                data.push(b);
                bytes = rest;
            }
        }
        "PRIV"
    } else {
        let (name, lang, descr) = match comment(key) {
            Some((name, lang, descr)) => (name, Some(lang), Some(descr)),
            None => match text_id(key, version) {
                Some(id) => (id, None, None),
                None => ("TXXX", None, Some(key)),
            },
        };
        let encoding = if version == 4 {
            3
        } else {
            u8::from(!value.is_ascii() || descr.is_some_and(|v| !v.is_ascii()))
        };
        data.push(encoding);
        if let Some(lang) = lang {
            data.extend_from_slice(lang.as_bytes());
        }
        if let Some(d) = descr {
            string(data, d, encoding);
        }
        string(data, value, encoding);
        name
    };
    let len = data.len() - start - 10;
    let size = if version == 3 {
        (len as u32).to_be_bytes()
    } else {
        safe(len)
    };
    data[start..start + 4].copy_from_slice(tag.as_bytes());
    data[start + 4..start + 8].copy_from_slice(&size);
    Ok(())
}

pub(super) fn write(out: &mut impl Write, job: &Job, source: &Dictionary) -> Result<()> {
    let version = job.id3.version.unwrap_or(4);
    if version == 0 {
        return Ok(());
    }
    let budget = (crate::limits::memory_bytes() / 64)
        .min(16 << 20)
        .min(job.access.alloc.unwrap_or(usize::MAX));
    let mut data = Vec::new();
    let mut emit = |k: &str, v: &str| frame(&mut data, version, k, v, budget);
    if job.map_metadata != Some(false) {
        for (key, value) in source.iter() {
            if job.metadata.get(key).is_none() && key != "encoder" {
                emit(key, value)?;
            }
        }
    }
    // Dictionary 对键排序，输出 ID3 时恢复命令行写入顺序。
    for key in &job.id3.order {
        if let Some(value) = job.metadata.get(key) {
            emit(key, value)?;
        }
    }
    if !job.bitexact && job.metadata.get("encoder").is_none() {
        emit("encoder", "Lavf63.21.102")?;
    }
    let mut padding = job
        .id3
        .padding
        .unwrap_or(10)
        .clamp(10, 0x0fff_ffff - data.len());
    out.write_all(&[b'I', b'D', b'3', version, 0, 0])?;
    out.write_all(&safe(data.len() + padding))?;
    out.write_all(&data)?;
    let zeros = [0; 4096];
    while padding > 0 {
        let n = padding.min(zeros.len());
        out.write_all(&zeros[..n])?;
        padding -= n;
    }
    Ok(())
}

// 仅从已读入的探测窗口提取完整帧，不能按损坏文件的标签长度分配缓冲。
fn read_string(encoding: u8, data: &mut &[u8]) -> Option<String> {
    if matches!(encoding, 0 | 3) {
        let n = data.iter().position(|&v| v == 0).unwrap_or(data.len());
        let text = &data[..n];
        *data = data.get(n + 1..).unwrap_or_default();
        return if encoding == 0 {
            Some(text.iter().copied().map(char::from).collect())
        } else {
            Some(std::str::from_utf8(text).ok()?.to_owned())
        };
    }
    let little = match encoding {
        1 if data.starts_with(&[0xff, 0xfe]) => true,
        1 if data.starts_with(&[0xfe, 0xff]) => false,
        2 => false,
        _ => return None,
    };
    if encoding == 1 {
        *data = &data[2..];
    }
    let mut units = Vec::new();
    while let Some((bytes, rest)) = data.split_at_checked(2) {
        *data = rest;
        let pair = [bytes[0], bytes[1]];
        let unit = if little {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        };
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16(&units).ok()
}

fn read_tag(id: &str, frame: &[u8]) -> Option<(String, String)> {
    if id == "PRIV" {
        use std::fmt::Write;
        let i = frame.iter().position(|&v| v == 0)?;
        let key = format!("id3v2_priv.{}", std::str::from_utf8(&frame[..i]).ok()?);
        let mut data = String::new();
        for &b in &frame[i + 1..] {
            if (32..127).contains(&b) && b != b'\\' {
                data.push(char::from(b));
            } else {
                write!(data, "\\x{b:02x}").ok()?;
            }
        }
        return Some((key, data));
    }
    let (&encoding, mut data) = frame.split_first()?;
    let key = match id {
        "COMM" | "USLT" => {
            let (lang, tail) = data.split_at_checked(3)?;
            let lang = std::str::from_utf8(lang).ok()?;
            data = tail;
            let desc = read_string(encoding, &mut data)?;
            let mut key = if id == "COMM" {
                String::from("comment")
            } else {
                String::from("lyrics")
            };
            if !desc.is_empty() {
                key.push('-');
                key.push_str(&desc);
            }
            if lang != "und" && language(lang) {
                key.push('-');
                key.push_str(lang);
            } else if language(desc.rsplit('-').next().unwrap_or_default()) {
                key.push('-');
            }
            key
        }
        "TXXX" => read_string(encoding, &mut data)?,
        "TDRC" => String::from("date"),
        _ => TEXT.iter().find(|(_, tag)| *tag == id)?.0.to_owned(),
    };
    Some((key, read_string(encoding, &mut data)?))
}

pub(super) fn read(head: &[u8]) -> Vec<(String, String)> {
    let mut tags = Vec::new();
    if !head.starts_with(b"ID3")
        || head.len() < 10
        || !matches!(head[3], 3 | 4)
        || head[5] & 0xc0 != 0
    {
        return tags;
    }
    let Some(length) = crate::probe::id3_len(head) else {
        return tags;
    };
    let Some(mut data) = head.get(10..length.min(head.len())) else {
        return tags;
    };
    while let Some((frame, rest)) = data.split_at_checked(10) {
        if frame[0] == 0 || tags.len() >= 1024 {
            break;
        }
        let size = if head[3] == 4 {
            if frame[4..8].iter().any(|&byte| byte >= 128) {
                break;
            }
            frame[4..8]
                .iter()
                .fold(0usize, |n, &b| n * 128 + usize::from(b))
        } else {
            u32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]]) as usize
        };
        let Some((body, tail)) = rest.split_at_checked(size) else {
            break;
        };
        data = tail;
        if frame[9] == 0
            && let Ok(id) = std::str::from_utf8(&frame[..4])
            && let Some(tag) = read_tag(id, body)
        {
            tags.push(tag);
        }
    }
    tags
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn descriptors_and_tag_sizes() {
        assert_eq!(comment("comment-eng-"), Some(("COMM", "und", "eng")));
        assert_eq!(comment("lyrics-x-y-fra"), Some(("USLT", "fra", "x-y")));
        assert_eq!(comment("comment-x-xyz"), Some(("COMM", "und", "x-xyz")));
        assert_eq!(comment("COMM-eng"), None);
        let mut tag = Vec::new();
        frame(&mut tag, 3, "title", "音乐", 256).unwrap();
        assert_eq!(&tag[10..13], &[1, 0xff, 0xfe]);
        tag.clear();
        frame(&mut tag, 4, "title", &"a".repeat(128), 512).unwrap();
        assert_eq!(&tag[4..8], &[0, 0, 1, 2]);
        assert!(frame(&mut tag, 4, "title", "x", 128).is_err());
    }
}

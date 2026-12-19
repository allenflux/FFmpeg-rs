// SPDX-License-Identifier: LGPL-2.1-or-later
//! 裸视频流复制。只在位流滤镜需要时重组访问单元，普通复制保留原始填充。
use super::*;
use crate::avformat::decoder::bsf;
use rff_core::Result as AvResult;
use rff_format::Output;

mod colour;
pub(crate) use colour::hevc_vui_sar;
mod discard;
pub(super) mod elementary;
pub(super) mod ivf;
mod sei;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Syntax {
    Avc,
    Hevc,
    Vvc,
}

impl Syntax {
    pub fn from_format(fmt: &str) -> Option<Self> {
        match fmt {
            "h264" => Some(Self::Avc),
            "hevc" => Some(Self::Hevc),
            "vvc" => Some(Self::Vvc),
            _ => None,
        }
    }
    fn kind(self, data: &[u8]) -> AvResult<u8> {
        if data.is_empty()
            || (data.len() < 2 && !(self == Self::Avc && matches!(data[0] & 31, 10 | 11)))
            || data[0] & 128 != 0
        {
            return Err(Error::invalid("NAL 单元头无效"));
        }
        match self {
            Self::Avc if data[0] & 31 != 0 => Ok(data[0] & 31),
            Self::Hevc if data[1] & 7 != 0 => Ok(data[0] >> 1),
            Self::Vvc if data[0] & 64 == 0 && data[1] & 7 != 0 => Ok(data[1] >> 3),
            _ => Err(Error::invalid("NAL 单元类型或时域层编号无效")),
        }
    }
    fn parameter(self, kind: u8) -> bool {
        match self {
            Self::Avc => matches!(kind, 7 | 8),
            Self::Hevc => matches!(kind, 32..=34),
            Self::Vvc => matches!(kind, 12..=18),
        }
    }
}

pub(super) fn handles(fmt: &str, stream: &Stream) -> bool {
    match fmt {
        "apv" | "lcevc" => stream.codec_string.as_deref() == Some(fmt),
        "mpeg2video" => stream.codec_id == CodecId::Mpeg2Video,
        "h264" => stream.codec_id == CodecId::H264,
        "hevc" => stream.codec_id == CodecId::Hevc,
        "vvc" => stream.codec_string.as_deref() == Some("vvc"),
        "rawvideo" => stream.codec_string.as_deref() == Some("av1"),
        "ivf" => stream.codec_id == CodecId::Vp9,
        _ => false,
    }
}

#[derive(Clone, Copy)]
enum Selection {
    Types(u64),
    NonRef,
    BiDir,
    NonIntra,
    NonKey,
}

fn mask(text: &str) -> Result<u64> {
    let mut mask = 0;
    for range in text.split('|') {
        let (a, b) = range.split_once('-').unwrap_or((range, range));
        let (a, b) = (a.parse::<u32>()?, b.parse::<u32>()?);
        if b < a || b > i32::MAX as u32 {
            return Err("无效的 NAL 类型范围".into());
        }
        for t in a..=b.min(63) {
            mask |= 1u64 << t;
        }
    }
    Ok(mask)
}

impl Selection {
    fn parse(syntax: Syntax, spec: &str) -> Result<Self> {
        let metadata = match syntax {
            Syntax::Avc => "h264_metadata",
            Syntax::Hevc => "hevc_metadata",
            Syntax::Vvc => "vvc_metadata",
        };
        let selection = if spec == metadata {
            Self::Types(u64::MAX)
        } else if let Some(types) = spec.strip_prefix("filter_units=pass_types=") {
            Self::Types(mask(types)?)
        } else if let Some(types) = spec.strip_prefix("filter_units=remove_types=") {
            Self::Types(!mask(types)?)
        } else if spec == "filter_units=discard=nonref" && syntax != Syntax::Vvc {
            Self::NonRef
        } else if spec == "filter_units=discard=bidir" && syntax != Syntax::Vvc {
            Self::BiDir
        } else if spec == "filter_units=discard=nonintra" && syntax != Syntax::Vvc {
            Self::NonIntra
        } else if spec == "filter_units=discard=nonkey" && syntax != Syntax::Vvc {
            Self::NonKey
        } else if spec.strip_prefix(metadata) == Some("=aud=remove") && syntax != Syntax::Vvc {
            Self::Types(!(1u64 << if syntax == Syntax::Avc { 9 } else { 35 }))
        } else {
            return Err(format!("不支持该视频位流滤镜 {spec}").into());
        };
        Ok(selection)
    }
}

// 与 avcC 共用单包上限。必须在切分过程中检查，不能先给每个短 NAL 分配索引。
const MAX_UNITS: usize = 4096;

fn split_annexb(data: &[u8]) -> AvResult<Vec<&[u8]>> {
    let mut units = Vec::new();
    let mut start = None;
    for (pos, _) in data.windows(3).enumerate().filter(|(_, w)| *w == [0, 0, 1]) {
        if let Some(begin) = start {
            let end = pos - usize::from(pos > begin && data[pos - 1] == 0);
            if end <= begin {
                return Err(Error::invalid("Annex B 含空 NAL 单元"));
            }
            units.push(&data[begin..end]);
            if units.len() >= MAX_UNITS {
                return Err(Error::invalid("Annex B 访问单元内 NAL 过多"));
            }
        }
        start = Some(pos + 3);
    }
    let begin = start
        .filter(|&i| i < data.len())
        .ok_or_else(|| Error::invalid("Annex B 缺少 NAL 载荷"))?;
    units.push(&data[begin..]);
    Ok(units)
}

// 元数据重写会重新生成防竞争字节，解转义前先拒绝不完整或越界的 00 00 03。
fn checked_rbsp(data: &[u8]) -> AvResult<std::borrow::Cow<'_, [u8]>> {
    if data.ends_with(&[0, 0, 3]) || data.windows(4).any(|b| b[..3] == [0, 0, 3] && b[3] > 3) {
        return Err(Error::invalid("损坏的 NAL 防竞争序列"));
    }
    Ok(rusty_h264_common::nal::emulation_unprevent(data))
}

// 先去除防竞争字节再重新转义。仅在遇到 00 00 03 时跳过输入的 03，
// 不把转义后的第二个 03 误当成标志，也不把末尾补零写成片数据。
fn write_unit(out: &mut impl Write, data: &[u8], long: bool) -> AvResult<()> {
    if long {
        out.write_all(&[0])?;
    }
    out.write_all(&[0, 0, 1])?;
    let (mut input_zeros, mut output_zeros) = (0u8, 0u8);
    let mut start = 0;
    for (i, &byte) in data.iter().enumerate() {
        if input_zeros == 2 && byte == 3 {
            if data.get(i + 1).is_none_or(|&next| next > 3) {
                return Err(Error::invalid("损坏的 NAL 防竞争序列"));
            }
            out.write_all(&data[start..i])?;
            start = i + 1;
            input_zeros = 0;
            continue;
        }
        input_zeros = if byte == 0 {
            (input_zeros + 1).min(2)
        } else {
            0
        };
        if output_zeros == 2 && byte <= 3 {
            out.write_all(&data[start..i])?;
            out.write_all(&[3])?;
            start = i;
            output_zeros = 0;
        }
        output_zeros = if byte == 0 { output_zeros + 1 } else { 0 };
    }
    out.write_all(&data[start..])?;
    Ok(())
}

pub(super) struct AnnexB {
    syntax: Syntax,
    selection: Option<Selection>,
    explicit_mp4toannexb: bool,
    headers: discard::Headers,
    sei: Option<sei::Metadata>,
    colour: Option<colour::Colour>,
    avc_bsf: Option<bsf::h264::H264Mp4ToAnnexB>,
    hevc_bsf: Option<bsf::hevc::Config>,
    stsd: Option<crate::avformat::StsdSwitch>,
    last_stsd_index: usize,
    sample_index: u64,
}

fn split_length_prefixed(mut bytes: &[u8], width: usize) -> AvResult<Vec<&[u8]>> {
    let mut units = Vec::new();
    while !bytes.is_empty() {
        if !(1..=4).contains(&width) || bytes.len() < width || units.len() >= MAX_UNITS {
            return Err(Error::invalid("无效的长度前缀"));
        }
        let len = bytes[..width]
            .iter()
            .fold(0usize, |n, &v| (n << 8) | usize::from(v));
        if len > bytes.len() - width {
            return Err(Error::invalid("容器包内的 NAL 长度越界"));
        }
        if len > 0 {
            units.push(&bytes[width..width + len]);
        }
        bytes = &bytes[width + len..];
    }
    Ok(units)
}

fn strip_mp4toannexb(syntax: Syntax, spec: &str) -> Option<&str> {
    let name = match syntax {
        Syntax::Avc => "h264_mp4toannexb",
        Syntax::Hevc => "hevc_mp4toannexb",
        Syntax::Vvc => return None,
    };
    if spec == name {
        Some("")
    } else {
        spec.strip_prefix(name)?.strip_prefix(',')
    }
}

impl AnnexB {
    pub fn new(
        syntax: Syntax,
        job: &Job,
        stream: &Stream,
        stsd: Option<crate::avformat::StsdSwitch>,
    ) -> Result<Self> {
        let mut sei = None;
        let mut colour = None;
        let raw_spec = job.video_bsf.as_deref().or(job.generic_bsf.as_deref());
        let mut explicit_mp4toannexb = false;
        let effective = match raw_spec {
            None => None,
            Some(spec) => match strip_mp4toannexb(syntax, spec) {
                Some("") => {
                    explicit_mp4toannexb = true;
                    None
                }
                Some(rest) => {
                    explicit_mp4toannexb = true;
                    Some(rest)
                }
                None => Some(spec),
            },
        };
        let selection = match effective {
            None | Some("null") => None,
            Some(spec) if syntax == Syntax::Avc && spec.starts_with("h264_metadata=") => {
                sei = Some(sei::Metadata::parse(spec)?);
                Some(Selection::Types(u64::MAX))
            }
            Some(spec)
                if syntax == Syntax::Hevc
                    && spec.starts_with("hevc_metadata=")
                    && spec != "hevc_metadata=aud=remove" =>
            {
                colour = Some(colour::Colour::parse(spec)?);
                Some(Selection::Types(u64::MAX))
            }
            Some(spec) => Some(
                Selection::parse(syntax, spec)
                    .map_err(|_| CliFailure(-22, "无效或暂不支持的位流滤镜参数"))?,
            ),
        };
        let avc_bsf = if syntax == Syntax::Avc && !stream.extradata.is_empty() {
            let (state, _) = bsf::h264::H264Mp4ToAnnexB::from_extradata(&stream.extradata)
                .map_err(|_| Error::invalid("无效的 avcC 参数集"))?;
            state.is_active().then_some(state)
        } else {
            None
        };
        let hevc_bsf = if syntax == Syntax::Hevc
            && stream.extradata.len() >= 23
            && bsf::hevc::is_hvcc(&stream.extradata[..3])
        {
            Some(
                bsf::hevc::Config::parse(&stream.extradata)
                    .map_err(|_| Error::invalid("无效的 hvcC 参数集"))?,
            )
        } else {
            None
        };
        let last_stsd_index = stsd
            .as_ref()
            .filter(|s| s.is_multi())
            .map_or(0, |s| s.index_for_sample(0));
        Ok(Self {
            syntax,
            selection,
            explicit_mp4toannexb,
            headers: Default::default(),
            sei,
            colour,
            avc_bsf,
            hevc_bsf,
            stsd: stsd.filter(crate::avformat::StsdSwitch::is_multi),
            last_stsd_index,
            sample_index: 0,
        })
    }
    fn maybe_reload_stsd(&mut self) -> AvResult<()> {
        let Some(stsd) = &self.stsd else {
            return Ok(());
        };
        let n = self.sample_index;
        self.sample_index = n.saturating_add(1);
        let idx = stsd.index_for_sample(n);
        if idx == self.last_stsd_index {
            return Ok(());
        }
        if let Some(extra) = stsd.extradata_for_index(idx) {
            match self.syntax {
                Syntax::Avc if extra.first() == Some(&1) => {
                    if let Some(state) = self.avc_bsf.as_mut() {
                        state
                            .update_extradata(extra)
                            .map_err(|_| Error::invalid("无效的新 avcC 参数集"))?;
                    } else {
                        let (state, _) = bsf::h264::H264Mp4ToAnnexB::from_extradata(extra)
                            .map_err(|_| Error::invalid("无效的新 avcC 参数集"))?;
                        self.avc_bsf = state.is_active().then_some(state);
                    }
                }
                Syntax::Hevc if extra.len() >= 23 && bsf::hevc::is_hvcc(&extra[..3]) => {
                    self.hevc_bsf = Some(
                        bsf::hevc::Config::parse(extra)
                            .map_err(|_| Error::invalid("无效的新 hvcC 参数集"))?,
                    );
                }
                _ => {}
            }
        }
        self.last_stsd_index = idx;
        Ok(())
    }
    // 必须在限帧和文件大小检查之前完成过滤。丢掉的包不能占用输出帧数。
    pub fn process(&mut self, p: &mut Packet) -> AvResult<bool> {
        self.maybe_reload_stsd()?;
        if self.avc_bsf.is_none() && self.hevc_bsf.is_none() && self.selection.is_none() {
            return Ok(true);
        }
        let mut out = Vec::new();
        self.convert(p, &mut out)?;
        p.data = out;
        Ok(!p.data.is_empty())
    }
    fn convert(&mut self, p: &Packet, writer: &mut Vec<u8>) -> AvResult<()> {
        let converted;
        let units = if let Some(bsf) = &mut self.avc_bsf {
            if self.selection.is_none() || self.explicit_mp4toannexb {
                converted = bsf
                    .filter(&p.data)
                    .map_err(|_| Error::invalid("avcC 包内的 NAL 长度越界"))?;
                if self.selection.is_none() {
                    writer.extend_from_slice(&converted);
                    return Ok(());
                }
                split_annexb(&converted)?
            } else {
                split_length_prefixed(&p.data, bsf.length_size())?
            }
        } else if let Some(bsf) = &mut self.hevc_bsf {
            if self.selection.is_none() || self.explicit_mp4toannexb {
                converted = bsf
                    .convert(&p.data)
                    .map_err(|_| Error::invalid("hvcC 包内的 NAL 长度越界"))?;
                if self.selection.is_none() {
                    writer.extend_from_slice(&converted);
                    return Ok(());
                }
                split_annexb(&converted)?
            } else {
                split_length_prefixed(&p.data, bsf.length_size())?
            }
        } else {
            if !p.data.starts_with(&[0, 0, 1]) && !p.data.starts_with(&[0, 0, 0, 1]) {
                return Err(Error::invalid("缺少 Annex B 起始码"));
            }
            if self.selection.is_none() {
                writer.write_all(&p.data)?;
                return Ok(());
            }
            split_annexb(&p.data)?
        };
        let edits;
        let units = if let Some(sei) = &mut self.sei {
            edits = sei.process(&units)?;
            edits.iter().map(Vec::as_slice).collect()
        } else {
            units
        };
        let mask = match self.selection {
            Some(Selection::Types(mask)) => mask,
            Some(discard) if self.headers.discard(self.syntax, discard, &units)? => return Ok(()),
            _ => u64::MAX,
        };
        let mut first = true;
        for nal in units {
            let size = nal.iter().rposition(|&v| v != 0).map_or(0, |i| i + 1);
            let nal = &nal[..size];
            let kind = self.syntax.kind(nal)?;
            if mask & (1u64 << kind) != 0 {
                let edited;
                let nal = if let Some(colour) = &self.colour
                    && kind == 33
                {
                    edited = colour.rewrite(nal)?;
                    edited.as_slice()
                } else {
                    nal
                };
                write_unit(writer, nal, first || self.syntax.parameter(kind))?;
                first = false;
            }
        }
        Ok(())
    }
}

pub(super) struct Raw(pub Output, pub Syntax);
impl Muxer for Raw {
    fn write_header(&mut self, streams: &[Stream]) -> AvResult<()> {
        match streams {
            [s] if matches!(
                (self.1, s.codec_id),
                (Syntax::Avc, CodecId::H264) | (Syntax::Hevc, CodecId::Hevc)
            ) =>
            {
                Ok(())
            }
            [s] if self.1 == Syntax::Vvc && s.codec_string.as_deref() == Some("vvc") => Ok(()),
            _ => Err(Error::unsupported("裸流输出需要一条对应的 Annex B 视频流")),
        }
    }
    fn write_packet(&mut self, p: &Packet) -> AvResult<()> {
        if !p.data.starts_with(&[0, 0, 1]) && !p.data.starts_with(&[0, 0, 0, 1]) {
            return Err(Error::invalid("缺少 Annex B 起始码"));
        }
        Ok(self.0.write_all(&p.data)?)
    }
    fn write_trailer(&mut self) -> AvResult<()> {
        Ok(self.0.flush()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_annexb() {
        let input = [0, 0, 1, 9, 16, 0, 0, 0, 1, 10];
        assert_eq!(split_annexb(&input).unwrap(), [&input[3..5], &input[9..]]);
        assert!(split_annexb(&[0, 0, 1, 0, 0, 1, 10]).is_err());
        assert!(split_annexb(&[0, 0, 1, 10, 0, 0, 1]).is_err());
        let flood = [0, 0, 1, 10].repeat(MAX_UNITS + 1);
        assert!(split_annexb(&flood).is_err());
        assert_eq!(split_annexb(&flood[4..]).unwrap().len(), MAX_UNITS);
    }
    #[test]
    fn escapes_and_ranges() {
        let mut out = Vec::new();
        write_unit(&mut out, &[0x65, 0, 0, 3, 3, 0, 0, 2, 0x80], true).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x65, 0, 0, 3, 3, 0, 0, 3, 2, 0x80]);
        assert!(write_unit(&mut out, &[0x65, 0, 0, 3], false).is_err());
        assert_eq!(mask("0|2-4|63").unwrap(), (1 << 63) | 29);
        assert!(mask("3-2").is_err());
        assert_eq!(mask("63-64").unwrap(), 1 << 63);
    }
}

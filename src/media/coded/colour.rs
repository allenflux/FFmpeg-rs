// SPDX-License-Identifier: LGPL-2.1-or-later
//! HEVC SPS 的视频信号和色彩描述。只替换 VUI 中的相关位串，保留原始
//! 时序、显示窗口、扩展和参考图像集。重写后重新生成 RBSP 尾部和防竞争字节。
use rff_core::Error;
use rusty_h264_common::{BitWriter, nal::emulation_prevent_into};
use rusty_h265::{Result, bits::BitReader, ps};

const HEVC_SAR: [(u32, u32); 17] = [
    (0, 1),
    (1, 1),
    (12, 11),
    (10, 11),
    (16, 11),
    (40, 33),
    (24, 11),
    (20, 11),
    (32, 11),
    (80, 33),
    (18, 11),
    (15, 11),
    (64, 33),
    (160, 99),
    (4, 3),
    (3, 2),
    (2, 1),
];

/// 从 Annex B 缓冲中的 HEVC SPS VUI 读取标准 `aspect_ratio_idc`（1..=16）或扩展 SAR（255）。
pub(crate) fn hevc_vui_sar(annexb: &[u8]) -> Option<(u32, u32)> {
    let nal = rff_format::avc::split_annexb(annexb)
        .into_iter()
        .find(|n| {
            (3..=65535).contains(&n.len())
                && n[0] & 128 == 0
                && ((n[0] >> 1) & 63) == 33
                && n[1] & 7 != 0
        })?;
    let rbsp = super::checked_rbsp(&nal[2..]).ok()?;
    let mut input = BitReader::new(&rbsp);
    skip_sps(&mut input).ok()?;
    if !input.read_flag().ok()? || !input.read_flag().ok()? {
        return None;
    }
    let idc = input.read_bits(8).ok()? as usize;
    let (num, den) = if idc == 255 {
        (input.read_bits(16).ok()?, input.read_bits(16).ok()?)
    } else {
        *HEVC_SAR.get(idc)?
    };
    (num > 0 && den > 0).then_some((num, den))
}

#[derive(Default, Clone, Copy, Debug)]
pub(super) struct Colour {
    format: Option<u8>,
    full_range: Option<u8>,
    description: [Option<u8>; 3],
}

impl Colour {
    pub fn parse(spec: &str) -> crate::media::Result<Self> {
        let mut result = Self::default();
        let options = spec
            .strip_prefix("hevc_metadata=")
            .ok_or("缺少 hevc_metadata 参数")?;
        for item in options.split(':') {
            let (key, text) = item.split_once('=').ok_or("无效的 HEVC 色彩参数")?;
            let (field, max) = match key {
                "video_format" => (&mut result.format, 7),
                "video_full_range_flag" => (&mut result.full_range, 1),
                "colour_primaries" => (&mut result.description[0], 255),
                "transfer_characteristics" => (&mut result.description[1], 255),
                "matrix_coefficients" => (&mut result.description[2], 255),
                _ => return Err(format!("不支持的 HEVC 元数据参数 {key}").into()),
            };
            let value = text.parse::<i16>()?;
            if !(-1..=max).contains(&value) {
                return Err("HEVC 色彩参数超出允许范围".into());
            }
            *field = u8::try_from(value).ok();
        }
        Ok(result)
    }

    pub fn rewrite(&self, nal: &[u8]) -> rff_core::Result<Vec<u8>> {
        if nal.len() < 3 || nal[0] >> 1 != 33 || nal[1] & 7 == 0 || nal.len() > 1 << 20 {
            return Err(Error::invalid("无效或过大的 HEVC SPS"));
        }
        if self.format.is_none()
            && self.full_range.is_none()
            && self.description.iter().all(Option::is_none)
        {
            return Ok(nal.to_vec());
        }
        let rbsp = super::checked_rbsp(&nal[2..])?;
        let data = self
            .patch(&rbsp)
            .map_err(|e| Error::invalid(format!("无法改写 HEVC SPS：{e}")))?;
        let mut out = nal[..2].to_vec();
        emulation_prevent_into(&data, &mut out);
        Ok(out)
    }

    fn patch(&self, rbsp: &[u8]) -> Result<Vec<u8>> {
        // 先验证包括 VUI 在内的完整 SPS，不能把残缺的后半段当作可透传的扩展。
        ps::parse_sps(rbsp)?;
        let mut input = BitReader::new(rbsp);
        skip_sps(&mut input)?;
        let prefix = input.bit_pos();
        let vui = input.read_flag()?;
        let mut out = BitWriter::new();
        copy_bits(&mut out, rbsp, 0, prefix);
        out.write_bit(true);
        if vui {
            // 比例和过扫描位于 video_signal_type 之前。
            let begin = input.bit_pos();
            if input.read_flag()? && input.read_bits(8)? == 255 {
                input.skip_bits(32)?;
            }
            if input.read_flag()? {
                input.skip_bits(1)?;
            }
            copy_bits(&mut out, rbsp, begin, input.bit_pos());
        } else {
            out.write_bits(0, 2);
        }
        let mut format = 5;
        let mut full = 0;
        let mut description = [2; 3];
        let mut present = false;
        if vui && input.read_flag()? {
            format = input.read_bits(3)?;
            full = input.read_bits(1)?;
            present = input.read_flag()?;
            if present {
                for field in &mut description {
                    *field = input.read_bits(8)?;
                }
            }
        }
        out.write_bit(true);
        out.write_bits(self.format.map_or(format, u32::from), 3);
        out.write_bits(self.full_range.map_or(full, u32::from), 1);
        present |= self.description.iter().any(Option::is_some);
        out.write_bit(present);
        if present {
            for (value, old) in self.description.into_iter().zip(description) {
                out.write_bits(value.map_or(old, u32::from), 8);
            }
        }
        if !vui {
            // 新建 VUI 时色度位置、三种场标志、显示窗口、时序、码流限制均缺省。
            out.write_bits(0, 7);
        }
        if !input.more_rbsp_data() {
            return Err(rusty_h265::Error::invalid("缺少 SPS 扩展标志"));
        }
        while input.more_rbsp_data() {
            out.write_bit(input.read_bit()?);
        }
        out.rbsp_trailing_bits();
        Ok(out.into_bytes())
    }
}

fn copy_bits(out: &mut BitWriter, data: &[u8], begin: usize, end: usize) {
    for i in begin..end {
        out.write_bit(data[i / 8] & (128 >> (i % 8)) != 0);
    }
}

// H.265 7.3.2.2.1。长度可变的短期参考图像集复用解码器，避免漏读预测模式下的标志。
fn skip_sps(r: &mut BitReader<'_>) -> Result<()> {
    r.skip_bits(4)?;
    let layers = r.read_bits(3)?;
    // temporal_id_nesting_flag 和 general_profile_tier_level
    r.skip_bits(1 + 96)?;
    if layers != 0 {
        let mut extra = 0;
        for _ in 0..layers {
            extra += r.read_bits(1)? * 88 + r.read_bits(1)? * 8;
        }
        r.skip_bits(2 * (8 - layers) + extra)?;
    }
    r.read_ue_max(15)?;
    if r.read_ue_max(3)? == 3 {
        r.skip_bits(1)?;
    }
    r.read_ue()?;
    r.read_ue()?;
    if r.read_flag()? {
        for _ in 0..4 {
            r.read_ue()?;
        }
    }
    r.read_ue()?;
    r.read_ue()?;
    let poc_bits = r.read_ue_max(12)? + 4;
    let count = if r.read_flag()? { layers + 1 } else { 1 };
    // 每个子层三个缓冲参数，其后是六个编码块和变换块参数。
    for _ in 0..(3 * count + 6) {
        r.read_ue()?;
    }
    if r.read_flag()? && r.read_flag()? {
        for size in 0..4 {
            for _ in 0..if size == 3 { 2 } else { 6 } {
                if !r.read_flag()? {
                    r.read_ue()?;
                    continue;
                }
                if size > 1 {
                    r.read_se()?;
                }
                for _ in 0..if size == 0 { 16 } else { 64 } {
                    r.read_se()?;
                }
            }
        }
    }
    r.skip_bits(2)?;
    if r.read_flag()? {
        r.skip_bits(8)?;
        r.read_ue()?;
        r.read_ue()?;
        r.skip_bits(1)?;
    }
    let mut sets = vec![];
    for i in 0..r.read_ue_max(64)? as usize {
        let set = ps::parse_st_ref_pic_set(r, i, &sets, false)?;
        sets.push(set);
    }
    if r.read_flag()? {
        let n = r.read_ue_max(32)?;
        r.skip_bits(n * (poc_bits + 1))?;
    }
    r.skip_bits(2)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_metadata_values() -> crate::media::Result<()> {
        let edit = Colour::parse(
            "hevc_metadata=colour_primaries=0:matrix_coefficients=255:video_format=-1",
        )?;
        assert_eq!(edit.description, [Some(0), None, Some(255)]);
        assert_eq!(edit.format, None);
        for spec in [
            "colour_primaries=256",
            "video_full_range_flag=2",
            "video_format=-2",
            "fake=0",
        ] {
            assert!(Colour::parse(&format!("hevc_metadata={spec}")).is_err());
        }
        assert!(edit.rewrite(&[66, 1, 0]).is_err());
        assert!(edit.rewrite(&[68, 1, 0]).is_err());
        Ok(())
    }

    fn build_hevc_sps_annexb(vui_sar: Option<(u8, Option<(u16, u16)>)>) -> Vec<u8> {
        let mut bw = BitWriter::new();
        // sps_video_parameter_set_id(4) + max_sub_layers_minus1(3) + temporal_id_nesting(1)
        bw.write_bits(0, 4);
        bw.write_bits(0, 3);
        bw.write_bit(true);
        // general_profile_tier_level (96 bits)
        for _ in 0..3 {
            bw.write_bits(0, 32);
        }
        bw.write_ue(0); // sps_seq_parameter_set_id
        bw.write_ue(1); // chroma_format_idc = 4:2:0
        bw.write_ue(128); // pic_width_in_luma_samples
        bw.write_ue(128); // pic_height_in_luma_samples
        bw.write_bit(false); // conformance_window_flag
        bw.write_ue(0); // bit_depth_luma_minus8
        bw.write_ue(0); // bit_depth_chroma_minus8
        bw.write_ue(4); // log2_max_pic_order_cnt_lsb_minus4
        bw.write_bit(false); // sps_sub_layer_ordering_info_present_flag
        for _ in 0..3 {
            bw.write_ue(0); // ordering info
        }
        for _ in 0..6 {
            bw.write_ue(0); // log2_min/diff coding & transform block sizes
        }
        bw.write_bit(false); // scaling_list_enabled_flag
        bw.write_bits(0, 2); // amp_enabled + sao_enabled
        bw.write_bit(false); // pcm_enabled_flag
        bw.write_ue(0); // num_short_term_ref_pic_sets
        bw.write_bit(false); // long_term_ref_pics_present_flag
        bw.write_bits(0, 2); // temporal_mvp + strong_intra_smoothing
        if let Some((idc, extended)) = vui_sar {
            bw.write_bit(true); // vui_parameters_present_flag
            bw.write_bit(true); // aspect_ratio_info_present_flag
            bw.write_bits(u32::from(idc), 8);
            if idc == 255
                && let Some((w, h)) = extended
            {
                bw.write_bits(u32::from(w), 16);
                bw.write_bits(u32::from(h), 16);
            }
            bw.write_bits(0, 7);
        } else {
            bw.write_bit(false);
        }
        bw.write_bit(false); // sps_extension_present_flag
        bw.rbsp_trailing_bits();
        let rbsp = bw.into_bytes();
        let mut nal = vec![0, 0, 0, 1, 33 << 1, 1];
        emulation_prevent_into(&rbsp, &mut nal);
        nal
    }

    #[test]
    fn hevc_vui_sar_parses_standard_and_extended_idc() {
        assert_eq!(hevc_vui_sar(&build_hevc_sps_annexb(None)), None);
        assert_eq!(hevc_vui_sar(&build_hevc_sps_annexb(Some((0, None)))), None);
        assert_eq!(
            hevc_vui_sar(&build_hevc_sps_annexb(Some((1, None)))),
            Some((1, 1))
        );
        assert_eq!(
            hevc_vui_sar(&build_hevc_sps_annexb(Some((14, None)))),
            Some((4, 3))
        );
        assert_eq!(
            hevc_vui_sar(&build_hevc_sps_annexb(Some((255, Some((16, 9)))))),
            Some((16, 9))
        );
        assert_eq!(
            hevc_vui_sar(&build_hevc_sps_annexb(Some((255, Some((0, 9)))))),
            None
        );
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later
//! HEVC SPS 的视频信号和色彩描述。只替换 VUI 中的相关位串，保留原始
//! 时序、显示窗口、扩展和参考图像集。重写后重新生成 RBSP 尾部和防竞争字节。
use rff_core::Error;
use rusty_h264_common::{BitWriter, nal::emulation_prevent_into};
use rusty_h265::{Result, bits::BitReader, ps};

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
}

// SPDX-License-Identifier: LGPL-2.1-or-later
//! 依据 libavformat/codecstring.c 和 hevc.c 提取 RFC 6381 所需的配置。
//! MIME 查询只读参数集，不能分配参考图像，也不应受解码器支持的像素格式限制。
use super::{EINVAL, INVALID};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Profile {
    space: u8,
    tier: bool,
    id: u8,
    compatibility: u32,
    constraints: [u8; 6],
    level: u8,
}

impl Profile {
    // hvcC 和 VPS/SPS 的通用 profile_tier_level 都以这 12 个字节开头。
    fn read(input: &[u8]) -> Result<Self, i32> {
        let &[flags, a, b, c, d, e, f, g, h, i, j, level, ..] = input else {
            return Err(INVALID);
        };
        Ok(Self {
            space: flags >> 6,
            tier: flags & 32 != 0,
            id: flags & 31,
            compatibility: u32::from_be_bytes([a, b, c, d]),
            constraints: [e, f, g, h, i, j],
            level,
        })
    }

    fn merge(&mut self, other: Self) {
        // 采用最高档次、配置和等级。仅当所有参数集均声明兼容时才保留对应位。
        self.space = other.space;
        self.level = if !self.tier && other.tier {
            other.level
        } else {
            self.level.max(other.level)
        };
        self.tier |= other.tier;
        self.id = self.id.max(other.id);
        self.compatibility &= other.compatibility;
        for (this, next) in self.constraints.iter_mut().zip(other.constraints) {
            *this &= next;
        }
    }

    fn string(self, tag: &str) -> Result<String, i32> {
        if self.id == 0 || self.level == 0 {
            return Err(EINVAL);
        }
        let space = ["", "A", "B", "C"][self.space as usize];
        let tier = if self.tier { 'H' } else { 'L' };
        let mut out = format!(
            "{tag}.{space}{}.{:x}.{tier}{}",
            self.id,
            self.compatibility.reverse_bits(),
            self.level
        );
        // 全零约束也必须保留首字节 .00。
        let len = self
            .constraints
            .iter()
            .rposition(|&b| b != 0)
            .map_or(1, |last| last + 1);
        for byte in &self.constraints[..len] {
            out.push_str(&format!(".{byte:02x}"));
        }
        Ok(out)
    }
}

fn hvcc(data: &[u8]) -> Result<Profile, i32> {
    // hvcC 已包含通用参数，不应再用附带的 SPS 覆盖。逐项核验长度防止截断。
    let mut arrays = &data[23..];
    for _ in 0..data[22] {
        let [_, hi, lo, tail @ ..] = arrays else {
            return Err(INVALID);
        };
        arrays = tail;
        for _ in 0..u16::from_be_bytes([*hi, *lo]) {
            let [hi, lo, tail @ ..] = arrays else {
                return Err(INVALID);
            };
            let len = u16::from_be_bytes([*hi, *lo]) as usize;
            arrays = tail.get(len..).ok_or(INVALID)?;
        }
    }
    Profile::read(&data[1..])
}

fn annexb(data: &[u8]) -> Result<Profile, i32> {
    if !data.starts_with(&[0, 0]) || data.iter().find(|&&b| b != 0) != Some(&1) {
        return Err(INVALID);
    }
    let mut combined: Option<Profile> = None;
    for nal in oxideav_h264::nal::AnnexBSplitter::new(data) {
        let [a, b, raw @ ..] = nal else { continue };
        let kind = (a >> 1) & 63;
        if !matches!(kind, 32 | 33) || a & 1 != 0 || b >> 3 != 0 {
            continue;
        }
        if a & 128 != 0 || b & 7 == 0 || raw.len() > 65535 {
            return Err(INVALID);
        }
        // 先去掉 00 00 03 中的防竞争字节，再定位 VPS 的 32 位前缀或 SPS 的 8 位前缀。
        let rbsp = rusty_h265::nal::unescape(raw);
        let offset = if kind == 32 { 4 } else { 1 };
        let profile = Profile::read(rbsp.data.get(offset..).ok_or(INVALID)?)?;
        if let Some(prev) = &mut combined {
            prev.merge(profile);
        } else {
            combined = Some(profile);
        }
    }
    combined.ok_or(EINVAL)
}

pub(super) fn hevc(tag: [u8; 4], data: &[u8]) -> Result<String, i32> {
    let tag = match &tag {
        b"hvc1" => "hvc1",
        b"hev1" => "hev1",
        _ => return Err(EINVAL),
    };
    if data.is_empty() {
        return Err(EINVAL);
    }
    if data.len() < 6 {
        return Err(INVALID);
    }
    // 版本 0 与起始码都从 0 开始，按 ff_hevc_is_hvcc 的规则检查后两个字节。
    let profile =
        if data.len() >= 23 && (data[0] == 1 || data[0] == 0 && (data[1] != 0 || data[2] > 1)) {
            hvcc(data)?
        } else {
            annexb(data)?
        };
    profile.string(tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_hevc_record_checks_declared_arrays_and_zero_fields() {
        let mut record = [0u8; 23];
        record[1] = 0xa2;
        record[2] = 0x40;
        record[12] = 123;
        for version in [0, 1] {
            record[0] = version;
            assert_eq!(hevc(*b"hev1", &record).unwrap(), "hev1.B2.2.H123.00");
            assert_eq!(hevc(*b"avc1", &record), Err(EINVAL));
        }
        for end in 0..23 {
            assert!(hevc(*b"hev1", &record[..end]).is_err());
        }
        record[22] = 1;
        assert_eq!(hevc(*b"hvc1", &record), Err(INVALID));
        let mut arrays = record.to_vec();
        arrays.extend_from_slice(&[33, 0, 1, 0, 2, 66]);
        assert_eq!(hevc(*b"hvc1", &arrays), Err(INVALID));
        arrays.push(1);
        assert_eq!(hevc(*b"hvc1", &arrays).unwrap(), "hvc1.B2.2.H123.00");
        record[22] = 0;
        record[12] = 0;
        assert_eq!(hevc(*b"hvc1", &record), Err(EINVAL));
        record[12] = 10;
        record[1] = 0;
        assert_eq!(hevc(*b"hvc1", &record), Err(EINVAL));
    }

    #[test]
    fn mime_hevc_annexb_combines_base_layer_profiles() {
        let mut input = vec![0, 0, 0, 0, 1, 0x40, 1, 0x0c, 1, 255, 255];
        input.extend_from_slice(&[1, 0x60, 0, 0, 3, 0, 0xf0, 0, 0, 3, 0, 0, 3, 0, 120]);
        assert_eq!(hevc(*b"hvc1", &input).unwrap(), "hvc1.1.6.L120.f0");
        input.extend_from_slice(&[
            0, 0, 1, 0x42, 1, 1, 0x22, 0x40, 0, 0, 3, 0, 0x90, 0, 0, 3, 0, 0, 3, 0, 90,
        ]);
        assert_eq!(hevc(*b"hev1", &input).unwrap(), "hev1.2.2.H90.90");
        input.extend_from_slice(&[0, 0, 1, 0x42, 9, 0x42]);
        assert_eq!(hevc(*b"hev1", &input).unwrap(), "hev1.2.2.H90.90");
        assert_eq!(hevc(*b"hev1", &[0, 0, 1, 0x42, 1, 0x01]), Err(INVALID));
    }
}

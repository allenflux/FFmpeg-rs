// SPDX-License-Identifier: LGPL-2.1-or-later
//! H.264 访问单元分隔符和补充增强信息。只改动选中的消息，保留其他载荷的原始字节。
use crate::media::Result;
use rff_core::{Error, Result as AvResult};
use rusty_h264_common::{
    BitReader,
    nal::{emulation_prevent_into, emulation_unprevent},
};

const FILLER: usize = 3;
const USER_DATA: usize = 5;
const ORIENTATION: usize = 47;

#[derive(Default, PartialEq)]
enum Action {
    #[default]
    Pass,
    Insert,
    Remove,
}

impl Action {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "pass" | "0" => Ok(Self::Pass),
            "insert" | "1" => Ok(Self::Insert),
            "remove" | "2" => Ok(Self::Remove),
            _ => Err("H.264 元数据操作必须是 pass、insert 或 remove".into()),
        }
    }
}

#[derive(Default)]
pub(super) struct Metadata {
    aud: Action,
    orientation: Action,
    user: Option<Vec<u8>>,
    rotation: Option<u16>,
    flip: u8,
    delete_filler: bool,
    started: bool,
}

fn user_data(text: &str) -> Result<Vec<u8>> {
    let (uuid, value) = text.split_once('+').ok_or("用户数据需要 UUID+文本")?;
    if uuid.len() > 64 || uuid.ends_with('-') || value.contains('\0') {
        return Err("无效的 H.264 用户数据".into());
    }
    let mut data = vec![0u8; 16];
    let mut digits = 0;
    for ch in uuid.bytes().filter(|&ch| ch != b'-') {
        let nibble = char::from(ch)
            .to_digit(16)
            .ok_or("无效的 UUID 十六进制数字")?;
        let byte = data.get_mut(digits / 2).ok_or("UUID 过长")?;
        *byte = (*byte << 4) | nibble as u8;
        digits += 1;
    }
    if digits != 32 {
        return Err("UUID 必须含有 32 个十六进制数字".into());
    }
    // ffmpeg 将 C 字符串的终止字节一同写入未注册用户数据。
    data.try_reserve_exact(value.len() + 1)?;
    data.extend_from_slice(value.as_bytes());
    data.push(0);
    Ok(data)
}

fn invalid() -> Error {
    Error::invalid("H.264 SEI 消息长度、尾部或切片头无效")
}

// SEI 的载荷类型和字节数都按任意多个 0xff 加最后一个不足 255 的字节编码。
fn read_count(bytes: &mut &[u8]) -> AvResult<usize> {
    let mut total = 0usize;
    loop {
        let (&v, rest) = bytes.split_first().ok_or_else(invalid)?;
        *bytes = rest;
        total = total.checked_add(usize::from(v)).ok_or_else(invalid)?;
        if v < 255 {
            return Ok(total);
        }
    }
}

fn message(out: &mut Vec<u8>, kind: usize, data: &[u8]) {
    for n in [kind, data.len()] {
        out.extend(std::iter::repeat_n(255, n / 255));
        out.push((n % 255) as u8);
    }
    out.extend_from_slice(data);
}

// 表 7-5 按全部切片的类型集合选择最小的 primary_pic_type。
// slice_type 的 5..9 只额外约束画面内的其它切片，允许的画面类型不变。
fn delimiter(units: &[&[u8]]) -> AvResult<Vec<u8>> {
    let mut mask = 0u8;
    for &nal in units {
        if matches!(nal[0] & 31, 1 | 5) {
            let rbsp = emulation_unprevent(&nal[1..nal.len().min(24)]);
            let mut bits = BitReader::new(&rbsp);
            bits.read_ue().map_err(|_| invalid())?;
            let ty = bits.read_ue().map_err(|_| invalid())?;
            if ty > 9 {
                return Err(invalid());
            }
            mask |= 1 << (ty % 5);
        }
    }
    // 各位从低到高依次为 P、B、I、SP、SI。
    let allowed = [4u8, 5, 7, 16, 24, 20, 29, 31];
    let pic = allowed
        .iter()
        .position(|&set| mask & !set == 0)
        .ok_or_else(invalid)?;
    Ok(vec![9, ((pic as u8) << 5) | 0x10])
}

fn messages(nal: &[u8], mut visit: impl FnMut(usize, &[u8]) -> AvResult<()>) -> AvResult<()> {
    let end = nal.iter().rposition(|&b| b != 0).ok_or_else(invalid)?;
    if end == 0 || nal[end] != 0x80 {
        return Err(invalid());
    }
    let rbsp = super::checked_rbsp(&nal[1..end])?;
    let mut bytes = rbsp.as_ref();
    while !bytes.is_empty() {
        let kind = read_count(&mut bytes)?;
        let len = read_count(&mut bytes)?;
        let (body, rest) = bytes.split_at_checked(len).ok_or_else(invalid)?;
        visit(kind, body)?;
        bytes = rest;
    }
    Ok(())
}

// 上游先将已有方向换成 16.16 显示矩阵，再据对角线符号重新提取翻转和旋转。
// 这里保留这一次截断，包括原版提取角度时采用的半圆单位。
fn display(body: &[u8]) -> AvResult<(u16, u8)> {
    let mut bits = BitReader::new(body);
    if bits.read_bit().map_err(|_| invalid())? {
        return Ok((0, 0));
    }
    let h = if bits.read_bit().map_err(|_| invalid())? {
        -1.
    } else {
        1.
    };
    let v = if bits.read_bit().map_err(|_| invalid())? {
        -1.
    } else {
        1.
    };
    let rotation = bits.read_bits(16).map_err(|_| invalid())?;
    bits.read_ue().map_err(|_| invalid())?;
    bits.read_bit().map_err(|_| invalid())?;
    let angle = f64::from(rotation) * std::f64::consts::PI / 65536. * h * v;
    let c = (angle.cos() * 65536.).trunc();
    let s = (angle.sin() * 65536.).trunc();
    let flip = u8::from(c * h < 0.) | (u8::from(c * v < 0.) << 1);
    let sign = if flip & 1 != 0 { -h } else { h };
    let angle = (s * sign).atan2(c * sign).rem_euclid(std::f64::consts::TAU);
    Ok((
        (angle * 32768. / std::f64::consts::PI).round_ties_even() as u32 as u16,
        flip,
    ))
}

impl Metadata {
    pub fn parse(spec: &str) -> Result<Self> {
        let mut meta = Self::default();
        if spec == "h264_metadata" {
            return Ok(meta);
        }
        let options = spec
            .strip_prefix("h264_metadata=")
            .ok_or("预期 h264_metadata 位流滤镜")?;
        if options.len() > crate::limits::memory_bytes() / 128 {
            return Err("H.264 元数据超出内存预算".into());
        }
        let mut chars = options.chars().peekable();
        while chars.peek().is_some() {
            let mut field = String::new();
            let mut quoted = false;
            while let Some(ch) = chars.next() {
                match ch {
                    '\'' => quoted = !quoted,
                    ':' if !quoted => break,
                    '\\' if !quoted => field.push(chars.next().ok_or("不完整的 H.264 参数转义")?),
                    _ => field.push(ch),
                }
            }
            if quoted {
                return Err("H.264 参数引号未闭合".into());
            }
            let (key, value) = field.split_once('=').unwrap_or(("aud", &field));
            match key {
                "aud" => meta.aud = Action::parse(value)?,
                "display_orientation" => meta.orientation = Action::parse(value)?,
                "sei_user_data" => meta.user = Some(user_data(value)?),
                "rotate" => {
                    let degrees = value.parse::<f64>()?;
                    if !(-360.0..=360.0).contains(&degrees) {
                        return Err("旋转角必须在 -360 到 360 度之间".into());
                    }
                    meta.rotation = Some(
                        (degrees.rem_euclid(360.) * 65536. / 360.).round_ties_even() as u32 as u16,
                    );
                }
                "flip" => {
                    let mut flags = 0u8;
                    for name in value.split(['+', '|']) {
                        flags |= match name {
                            "horizontal" => 1,
                            "vertical" => 2,
                            v => v
                                .parse::<u8>()
                                .ok()
                                .filter(|&n| n < 4)
                                .ok_or("无效的翻转参数")?,
                        };
                    }
                    meta.flip = flags;
                }
                "delete_filler" => {
                    meta.delete_filler = match value {
                        "0" => false,
                        "1" => true,
                        _ => return Err("delete_filler 只能是 0 或 1".into()),
                    }
                }
                _ => return Err(format!("不支持的 H.264 元数据参数 {key}").into()),
            }
        }
        Ok(meta)
    }

    fn update(&self, nal: &[u8], user: bool, orientation: Option<(u16, u8)>) -> AvResult<Vec<u8>> {
        let mut data = Vec::new();
        if !nal.is_empty() {
            messages(nal, |kind, body| {
                if !(kind == FILLER && self.delete_filler
                    || kind == ORIENTATION && self.orientation != Action::Pass)
                {
                    message(&mut data, kind, body);
                }
                Ok(())
            })?;
        }
        if user && let Some(payload) = &self.user {
            message(&mut data, USER_DATA, payload);
        }
        if let Some((rotation, flip)) = orientation {
            // 取消位为零，后接水平和垂直翻转、16 位逆时针角度、ue(1)、扩展位及对齐位。
            let flags = (u32::from(flip & 1) << 22) | (u32::from(flip & 2) << 20);
            let packed = flags | (u32::from(rotation) << 5) | 0b01001;
            message(&mut data, ORIENTATION, &packed.to_be_bytes()[1..]);
        }
        data.push(0x80);
        let mut escaped = vec![6];
        emulation_prevent_into(&data, &mut escaped);
        Ok(escaped)
    }

    pub fn process(&mut self, units: &[&[u8]]) -> AvResult<Vec<Vec<u8>>> {
        if units.is_empty() {
            return Ok(Vec::new());
        }
        let mut remaining = crate::limits::memory_bytes() / 16;
        let mut seek = !self.started;
        let mut existing = None;
        let mut orientation = None;
        let mut before = units.len();
        for (i, &nal) in units.iter().enumerate() {
            if nal.is_empty() || nal[0] & 128 != 0 || nal[0] & 31 == 0 {
                return Err(invalid());
            }
            remaining = remaining
                .checked_sub(nal.len().saturating_add(size_of::<Vec<u8>>()))
                .ok_or_else(|| Error::invalid("访问单元超过内存预算"))?;
            let ty = nal[0] & 31;
            seek |= matches!(ty, 5 | 7);
            if ty == 6 {
                existing.get_or_insert(i);
                if self.orientation == Action::Insert {
                    messages(nal, |kind, body| {
                        if kind == ORIENTATION {
                            orientation = Some(display(body)?);
                        }
                        Ok(())
                    })?;
                }
            }
            // 对齐原版 cbs_sei_get_unit 的严格小于比较，只有 IDR 切片时新 SEI 放在末尾。
            if ty < 5 {
                before = before.min(i);
            }
        }
        if seek && self.orientation == Action::Insert && (self.rotation.is_some() || self.flip != 0)
        {
            let (rot, flip) = orientation.unwrap_or_default();
            orientation = Some((
                self.rotation.unwrap_or(rot),
                if self.flip != 0 { self.flip } else { flip },
            ));
        }
        let user = seek && self.user.is_some();
        let add = user || orientation.is_some();
        let mut out = Vec::new();
        out.try_reserve_exact(units.len() + 2)
            .map_err(|_| invalid())?;
        if self.aud == Action::Insert {
            out.push(delimiter(units)?);
        }
        for (i, &nal) in units.iter().enumerate() {
            if add && existing.is_none() && before == i {
                out.push(self.update(&[], user, orientation)?);
            }
            let kind = nal[0] & 31;
            if kind == 9 && self.aud == Action::Remove || kind == 12 && self.delete_filler {
                continue;
            }
            if kind == 6 && (add || self.delete_filler || self.orientation != Action::Pass) {
                out.push(self.update(
                    nal,
                    user && existing == Some(i),
                    if existing == Some(i) {
                        orientation
                    } else {
                        None
                    },
                )?);
            } else {
                out.push(nal.to_vec());
            }
        }
        if add && existing.is_none() && before == units.len() {
            out.push(self.update(&[], user, orientation)?);
        }
        self.started = true;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_sei_is_not_repaired_as_payload() {
        let mut meta = Metadata::parse("h264_metadata=delete_filler=1").unwrap();
        for bad in [
            &[6, 127, 4, 0, 0, 3, 4, 128][..],
            &[6, 127, 3, 0, 0, 3, 128],
            &[6, 255, 128],
            &[6, 127, 255, 1, 128],
            &[6, 127, 2, 1, 128],
        ] {
            assert!(meta.process(&[bad]).is_err());
            assert!(!meta.started);
        }
        let sei = [6, 127, 3, 0, 0, 3, 3, 3, 1, 255, 128];
        assert_eq!(
            meta.process(&[&sei]).unwrap(),
            [vec![6, 127, 3, 0, 0, 3, 3, 128]]
        );
    }
}

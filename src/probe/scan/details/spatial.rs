//! 从 MOV 的视觉样本描述中解析显示环境及空间视频附加信息。
use super::*;
use crate::media::webm::{elements, find, number};

fn child(mut bytes: &[u8], tag: [u8; 4]) -> Option<&[u8]> {
    while let Some(header) = bytes.get(..8) {
        let n = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
        let body = bytes.get(8..n)?;
        if header[4..] == tag {
            return Some(body);
        }
        bytes = &bytes[n..];
    }
    None
}

fn long(bytes: &[u8], pos: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(pos..pos + 4)?.try_into().ok()?,
    ))
}

fn bounds(size: u32, first: u32, last: u32) -> Option<(u64, u64)> {
    // 球面裁切边界是 0.32 定点坐标。先还原全景尺寸，再将左边和上边向上取整。
    let scale = u128::from(u32::MAX);
    let size = u128::from(size);
    let full =
        (size * scale).checked_div(scale.checked_sub(u128::from(first) + u128::from(last))?)?;
    let before = (full * u128::from(first)).div_ceil(scale);
    Some((
        before.try_into().ok()?,
        full.checked_sub(size + before)?.try_into().ok()?,
    ))
}

fn sphere(data: &[u8], s: &Stream) -> Option<Value> {
    let proj = child(data, *b"proj")?;
    let head = child(proj, *b"prhd")?;
    if *head.first()? != 0 {
        return None;
    }
    let angle = |i| Some((long(head, i)? as i32) / 65536);
    let mut obj = json!({"side_data_type":"Spherical Mapping","yaw":angle(4)?,"pitch":angle(8)?,"roll":angle(12)?});
    if let Some(e) = child(proj, *b"equi") {
        return equi(e, s, obj);
    } else {
        let cube = child(proj, *b"cbmp")?;
        if long(cube, 4)? != 0 {
            return None;
        }
        obj["projection"] = json!("cubemap");
        obj["padding"] = json!(long(cube, 8)?);
    }
    Some(obj)
}

fn equi(e: &[u8], s: &Stream, mut obj: Value) -> Option<Value> {
    if *e.first()? != 0 {
        return None;
    }
    let (l, r) = bounds(s.width, long(e, 12)?, long(e, 16)?)?;
    let (t, b) = bounds(s.height, long(e, 4)?, long(e, 8)?)?;
    if l | r | t | b == 0 {
        obj["projection"] = json!("equirectangular");
    } else {
        obj["projection"] = json!("tiled equirectangular");
        obj["bound_left"] = json!(l);
        obj["bound_top"] = json!(t);
        obj["bound_right"] = json!(r);
        obj["bound_bottom"] = json!(b);
    }

    Some(obj)
}

pub(super) fn hidden_chapters(head: &[u8]) -> BTreeSet<u64> {
    let mut hidden = BTreeSet::new();
    let Some(chapters) = find(head, 0x18538067).and_then(|segment| find(segment, 0x1043a770))
    else {
        return hidden;
    };
    for (_, edition) in elements(chapters).filter(|(id, _)| *id == 0x45b9) {
        for (_, atom) in elements(edition).filter(|(id, _)| *id == 0xb6) {
            if (find(atom, 0x98).and_then(number) == Some(1)
                || find(atom, 0x4588).and_then(number) == Some(0))
                && let Some(id) = find(atom, 0x73c4).and_then(number)
            {
                hidden.insert(id);
            }
        }
    }
    hidden
}

fn angle(bytes: Option<&[u8]>) -> Option<i32> {
    let Some(bytes) = bytes else {
        return Some(0);
    };
    let n = match bytes.len() {
        4 => f64::from(f32::from_be_bytes(bytes.try_into().ok()?)),
        8 => f64::from_be_bytes(bytes.try_into().ok()?),
        _ => return None,
    };
    (n.is_finite() && n.abs() <= 360.).then_some(n as i32)
}

fn projection(bytes: &[u8], s: &Stream) -> Option<Value> {
    let kind = find(bytes, 0x7671).and_then(number)?;
    let obj = json!({"side_data_type":"Spherical Mapping","yaw":angle(find(bytes,0x7673))?,
        "pitch":angle(find(bytes,0x7674))?,"roll":angle(find(bytes,0x7675))?});
    if kind == 1 {
        return equi(find(bytes, 0x7672).unwrap_or(&[0; 20]), s, obj);
    }
    None
}

pub(super) fn mkv(head: &[u8], s: &Stream) -> Vec<Value> {
    let mut result = Vec::new();
    let Some(track) = find(head, 0x18538067)
        .and_then(|segment| find(segment, 0x1654ae6b))
        .and_then(|tracks| {
            elements(tracks)
                .filter(|(id, _)| *id == 0xae)
                .nth(s.index)
                .map(|p| p.1)
        })
    else {
        return result;
    };
    if let Some(video) = find(track, 0xe0) {
        if let Some(mode) = find(video, 0x53b8).and_then(number) {
            let code = match mode {
                0 => Some(0),
                1 => Some(2),
                3 => Some(1),
                _ => None,
            };
            if let Some(code) = code
                && let Some(info) = datum(b"st3d", &[0, 0, 0, 0, code], s)
            {
                result.push(info);
            }
        }
        if let Some(info) = find(video, 0x7670).and_then(|p| projection(p, s)) {
            result.push(info);
        }
    }
    // BlockAdditionMapping 的类型字段是四字节标识，附加数据与 MOV 使用相同的配置布局。
    for (_, mapping) in elements(track).filter(|(id, _)| *id == 0x41e4).take(32) {
        if let Some(tag) = find(mapping, 0x41e7).and_then(|v| v.try_into().ok())
            && let Some(data) = find(mapping, 0x41ed)
            && let Some(info) = datum(tag, data, s)
        {
            result.push(info);
        }
    }
    result
}

pub(super) fn datum(tag: &[u8; 4], data: &[u8], s: &Stream) -> Option<Value> {
    let value = match tag {
        b"amve" if data.len() >= 8 => json!({
            "side_data_type":"Ambient viewing environment",
            "ambient_illuminance":format!("{}/10000",long(data,0)?),
            "ambient_light_x":format!("{}/50000",u16::from_be_bytes([data[4],data[5]])),
            "ambient_light_y":format!("{}/50000",u16::from_be_bytes([data[6],data[7]]))
        }),
        b"dvcC" | b"dvvC" | b"dvwC" if data.len() >= 4 => {
            let bits = u16::from_be_bytes([data[2], data[3]]);
            let flags = data.get(4).copied().unwrap_or_default();
            json!({"side_data_type":"DOVI configuration record","dv_version_major":data[0],"dv_version_minor":data[1],
                "dv_profile":bits>>9,"dv_level":(bits>>3)&63,"rpu_present_flag":(bits>>2)&1,
                "el_present_flag":(bits>>1)&1,"bl_present_flag":bits&1,"dv_bl_signal_compatibility_id":flags>>4,
                "dv_md_compression":match (flags>>2)&3 {0=>"none",1=>"limited",2=>"extended",_=>"unknown"}})
        }
        b"hvcE" if data.len() >= 23 => {
            json!({"side_data_type":"HEVC enhancement-layer decoder configuration"})
        }
        b"sv3d" => return sphere(data, s),
        b"st3d" if data.len() >= 5 && data[0] == 0 => {
            let kind = match data[4] {
                0 => "2D",
                1 => "top and bottom",
                2 => "side by side",
                _ => return None,
            };
            json!({"side_data_type":"Stereo 3D","type":kind,"inverted":0,"view":"packed","primary_eye":"none",
                "baseline":0,"horizontal_disparity_adjustment":"0/1","horizontal_field_of_view":"0/1"})
        }
        _ => return None,
    };
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_invalid_bounds_and_short_boxes() {
        assert_eq!(bounds(1920, 0, 0), Some((0, 0)));
        assert_eq!(bounds(1920, u32::MAX, 0), None);
        assert!(child(b"\0\0\0\x07proj", *b"proj").is_none());
        assert!(child(b"\0\0\0\x09proj", *b"proj").is_none());
    }
}

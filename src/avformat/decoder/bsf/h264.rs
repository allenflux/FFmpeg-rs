// SPDX-License-Identifier: LGPL-2.1-or-later
//! H.264 的 avcC 转 Annex B 位流滤镜，按上游 libavcodec/bsf/h264_mp4toannexb.c 维护跨包参数集与 IDR 状态。
use super::{ENOMEM, INVALID, PADDING, START};

const H264_NAL_SLICE: u8 = 1;
const H264_NAL_IDR_SLICE: u8 = 5;
const H264_NAL_SEI: u8 = 6;
const H264_NAL_SPS: u8 = 7;
const H264_NAL_PPS: u8 = 8;
const SEI_TYPE_BUFFERING_PERIOD: u8 = 0;
const MAX_UNITS: usize = 4096;

pub(crate) struct H264Mp4ToAnnexB {
    sps: Vec<u8>,
    pps: Vec<u8>,
    length_size: usize,
    new_idr: bool,
    idr_sps_seen: bool,
    idr_pps_seen: bool,
    extradata_parsed: bool,
}

fn push_checked(out: &mut Vec<u8>, bytes: &[u8], limit: usize) -> Result<(), i32> {
    if bytes.len() > limit.saturating_sub(out.len()) {
        return Err(ENOMEM);
    }
    out.try_reserve(bytes.len()).map_err(|_| ENOMEM)?;
    out.extend_from_slice(bytes);
    Ok(())
}

impl H264Mp4ToAnnexB {
    /// 解析 avcC 配置，返回状态机以及对应的 Annex B 全局 extradata（已为 Annex B 时直通）。
    pub(crate) fn from_extradata(extra: &[u8]) -> Result<(Self, Option<Vec<u8>>), i32> {
        if extra.is_empty() || extra.starts_with(&START[1..]) || extra.starts_with(START) {
            return Ok((
                Self {
                    sps: Vec::new(),
                    pps: Vec::new(),
                    length_size: 0,
                    new_idr: false,
                    idr_sps_seen: false,
                    idr_pps_seen: false,
                    extradata_parsed: false,
                },
                None,
            ));
        }
        if extra.len() < 7 || extra[0] != 1 {
            return Err(INVALID);
        }
        let limit = (crate::limits::memory_bytes() / 16).min(i32::MAX as usize - PADDING - 1);
        let length_size = usize::from(extra[4] & 0x3) + 1;
        let mut rest = &extra[5..];
        let sps_count = usize::from(rest[0] & 0x1f);
        rest = &rest[1..];
        let mut sps = Vec::new();
        for _ in 0..sps_count {
            let (len_bytes, tail) = rest.split_at_checked(2).ok_or(INVALID)?;
            let unit_size = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
            // 为后续 pps_count 字节预留至少 1 字节。
            if tail.len() < unit_size + 1 {
                return Err(INVALID);
            }
            let (unit, tail) = tail.split_at(unit_size);
            push_checked(&mut sps, START, limit)?;
            push_checked(&mut sps, unit, limit)?;
            rest = tail;
        }
        let (&pps_count_byte, mut rest) = rest.split_first().ok_or(INVALID)?;
        let pps_count = usize::from(pps_count_byte);
        let mut pps = Vec::new();
        for _ in 0..pps_count {
            let (len_bytes, tail) = rest.split_at_checked(2).ok_or(INVALID)?;
            let unit_size = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
            let (unit, tail) = tail.split_at_checked(unit_size).ok_or(INVALID)?;
            push_checked(&mut pps, START, limit)?;
            push_checked(&mut pps, unit, limit)?;
            rest = tail;
        }
        let mut annexb = Vec::new();
        push_checked(&mut annexb, &sps, limit)?;
        push_checked(&mut annexb, &pps, limit)?;
        Ok((
            Self {
                sps,
                pps,
                length_size,
                new_idr: true,
                idr_sps_seen: false,
                idr_pps_seen: false,
                extradata_parsed: true,
            },
            Some(annexb),
        ))
    }

    pub(crate) fn update_extradata(&mut self, extra: &[u8]) -> Result<(), i32> {
        if extra.first() != Some(&1) {
            return Ok(());
        }
        let (next, _) = Self::from_extradata(extra)?;
        *self = next;
        Ok(())
    }

    pub(crate) fn flush(&mut self) {
        self.idr_sps_seen = false;
        self.idr_pps_seen = false;
        self.new_idr = self.extradata_parsed;
    }

    pub(crate) fn is_active(&self) -> bool {
        self.extradata_parsed
    }

    pub(crate) fn length_size(&self) -> usize {
        self.length_size
    }

    pub(crate) fn filter(&mut self, input: &[u8]) -> Result<Vec<u8>, i32> {
        if !self.extradata_parsed {
            return Ok(input.to_vec());
        }
        let limit = (crate::limits::memory_bytes() / 16).min(i32::MAX as usize - PADDING - 1);
        if !(1..=4).contains(&self.length_size) || input.is_empty() {
            return Err(INVALID);
        }
        if input.len() > limit {
            return Err(ENOMEM);
        }

        // 第一遍（对应 h264_mp4toannexb_filter_ps）：校验全部长度前缀，并提取包内最新 SPS/PPS。
        let mut new_sps = Vec::new();
        let mut new_pps = Vec::new();
        {
            let mut cursor = input;
            let mut units = 0usize;
            while !cursor.is_empty() {
                let (len_bytes, tail) = cursor.split_at_checked(self.length_size).ok_or(INVALID)?;
                let nal_size = len_bytes
                    .iter()
                    .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
                let (nal, tail) = tail.split_at_checked(nal_size).ok_or(INVALID)?;
                cursor = tail;
                units += 1;
                if units > MAX_UNITS {
                    return Err(ENOMEM);
                }
                if nal_size == 0 {
                    continue;
                }
                match nal[0] & 0x1f {
                    H264_NAL_SPS => {
                        push_checked(&mut new_sps, START, limit)?;
                        push_checked(&mut new_sps, nal, limit)?;
                    }
                    H264_NAL_PPS => {
                        push_checked(&mut new_pps, START, limit)?;
                        push_checked(&mut new_pps, nal, limit)?;
                    }
                    _ => {}
                }
            }
        }

        let active_sps: &[u8] = if new_sps.is_empty() {
            &self.sps
        } else {
            &new_sps
        };
        let active_pps: &[u8] = if new_pps.is_empty() {
            &self.pps
        } else {
            &new_pps
        };

        // 第二遍：按上游顺序插入带外参数集与 3/4 字节起始码，出错时不修改内部状态。
        let mut new_idr = self.new_idr;
        let mut sps_seen = self.idr_sps_seen;
        let mut pps_seen = self.idr_pps_seen;
        let mut out = Vec::new();
        out.try_reserve(input.len()).map_err(|_| ENOMEM)?;

        let mut cursor = input;
        while !cursor.is_empty() {
            let (len_bytes, tail) = cursor.split_at_checked(self.length_size).ok_or(INVALID)?;
            let nal_size = len_bytes
                .iter()
                .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
            let (nal, tail) = tail.split_at_checked(nal_size).ok_or(INVALID)?;
            cursor = tail;
            if nal_size == 0 {
                continue;
            }
            let unit_type = nal[0] & 0x1f;
            if unit_type == H264_NAL_SPS {
                sps_seen = true;
                new_idr = true;
            } else if unit_type == H264_NAL_PPS {
                pps_seen = true;
                new_idr = true;
                if !sps_seen && !active_sps.is_empty() {
                    push_checked(&mut out, active_sps, limit)?;
                    sps_seen = true;
                }
            }

            // 连续两个 IDR 帧（如场编码或紧邻 IDR）：首宏块地址为 0（buf[1] 最高位为 1）时重置。
            if !new_idr
                && unit_type == H264_NAL_IDR_SLICE
                && nal.get(1).is_some_and(|&b| b & 0x80 != 0)
            {
                new_idr = true;
            }

            // Buffering Period SEI 之前尚未见到 SPS/PPS 时提前补入带外参数集。
            if unit_type == H264_NAL_SEI
                && nal.get(1) == Some(&SEI_TYPE_BUFFERING_PERIOD)
                && !sps_seen
                && !pps_seen
            {
                if !active_sps.is_empty() {
                    push_checked(&mut out, active_sps, limit)?;
                    sps_seen = true;
                }
                if !active_pps.is_empty() {
                    push_checked(&mut out, active_pps, limit)?;
                    pps_seen = true;
                }
            }

            if new_idr && unit_type == H264_NAL_IDR_SLICE && !sps_seen && !pps_seen {
                if !active_sps.is_empty() {
                    push_checked(&mut out, active_sps, limit)?;
                }
                if !active_pps.is_empty() {
                    push_checked(&mut out, active_pps, limit)?;
                }
                new_idr = false;
            } else if new_idr
                && unit_type == H264_NAL_IDR_SLICE
                && sps_seen
                && !pps_seen
                && !active_pps.is_empty()
            {
                push_checked(&mut out, active_pps, limit)?;
            }

            let code = if matches!(unit_type, H264_NAL_SPS | H264_NAL_PPS) || out.is_empty() {
                START
            } else {
                &START[1..]
            };
            push_checked(&mut out, code, limit)?;
            push_checked(&mut out, nal, limit)?;

            if unit_type == H264_NAL_SLICE {
                new_idr = true;
                sps_seen = false;
                pps_seen = false;
            }
        }

        if !new_sps.is_empty() {
            self.sps = new_sps;
        }
        if !new_pps.is_empty() {
            self.pps = new_pps;
        }
        self.new_idr = new_idr;
        self.idr_sps_seen = sps_seen;
        self.idr_pps_seen = pps_seen;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn avcc(sps: &[u8], pps: &[u8]) -> Vec<u8> {
        let mut out = vec![1, 0x4d, 0x40, 0x28, 0xfd, 0xe1];
        out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        out.extend_from_slice(sps);
        out.push(1);
        out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        out.extend_from_slice(pps);
        out
    }

    fn pkt_2byte(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            out.extend_from_slice(nal);
        }
        out
    }

    #[test]
    fn buffering_period_sei_and_zero_length_and_idr_state() {
        let sps = [0x67, 0x4d, 0x40, 0x28];
        let pps = [0x68, 0xee, 0x3c];
        let (mut bsf, extra) = H264Mp4ToAnnexB::from_extradata(&avcc(&sps, &pps)).unwrap();
        assert_eq!(
            extra.as_deref(),
            Some(
                &[
                    0, 0, 0, 1, 0x67, 0x4d, 0x40, 0x28, 0, 0, 0, 1, 0x68, 0xee, 0x3c
                ][..]
            )
        );

        // AUD + 0-len NAL + Buffering Period SEI + IDR：参数集应插在 Buffering Period SEI 之前，
        // 且仅插入一次，不在随后的 IDR 前重复插入。
        let aud = [0x09, 0x10];
        let bp_sei = [0x06, 0x00, 0x01, 0x80];
        let idr = [0x65, 0x88, 0x84];
        let out = bsf.filter(&pkt_2byte(&[&aud, &[], &bp_sei, &idr])).unwrap();
        let expected = [
            &[0, 0, 0, 1][..],
            &aud,
            &[0, 0, 0, 1],
            &sps,
            &[0, 0, 0, 1],
            &pps,
            &[0, 0, 1],
            &bp_sei,
            &[0, 0, 1],
            &idr,
        ]
        .concat();
        assert_eq!(out, expected);

        // 紧随的非 IDR 切片应重置 new_idr / sps_seen / pps_seen。
        let slice = [0x41, 0x9a];
        let out2 = bsf.filter(&pkt_2byte(&[&slice])).unwrap();
        assert_eq!(out2, [0, 0, 0, 1, 0x41, 0x9a]);

        // 下一个 IDR（无带内参数集）再次补入缓存的 SPS+PPS。
        let out3 = bsf.filter(&pkt_2byte(&[&idr])).unwrap();
        let expected3 = [
            &[0, 0, 0, 1][..],
            &sps,
            &[0, 0, 0, 1],
            &pps,
            &[0, 0, 1],
            &idr,
        ]
        .concat();
        assert_eq!(out3, expected3);
    }

    #[test]
    fn inband_sps_replaces_cached_extradata_and_errors_preserve_state() {
        let old_sps = [0x67, 0x4d, 0x40, 0x29];
        let new_sps = [0x67, 0x4d, 0x40, 0x28];
        let pps = [0x68, 0xde, 0x09];
        let idr = [0x65, 0x88];
        let slice = [0x41, 0x9a];
        let (mut bsf, _) = H264Mp4ToAnnexB::from_extradata(&avcc(&old_sps, &pps)).unwrap();

        // 包 0 携带更新后的带内 SPS + PPS + IDR。
        let _ = bsf.filter(&pkt_2byte(&[&new_sps, &pps, &idr])).unwrap();
        // 损坏包必须报错且不能破坏状态。
        assert_eq!(bsf.filter(&[0, 99, 0x65]), Err(INVALID));
        // 经过非 IDR 切片后，下一 IDR 应插入更新后的 new_sps，而非旧的 old_sps。
        let _ = bsf.filter(&pkt_2byte(&[&slice])).unwrap();
        let out = bsf.filter(&pkt_2byte(&[&idr])).unwrap();
        let expected = [
            &[0, 0, 0, 1][..],
            &new_sps,
            &[0, 0, 0, 1],
            &pps,
            &[0, 0, 1],
            &idr,
        ]
        .concat();
        assert_eq!(out, expected);

        // flush 重置 IDR 标志但保留最新缓存参数集。
        bsf.flush();
        let out_after_flush = bsf.filter(&pkt_2byte(&[&idr])).unwrap();
        assert_eq!(out_after_flush, expected);
    }
}

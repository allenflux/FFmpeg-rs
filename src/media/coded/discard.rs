// SPDX-License-Identifier: LGPL-2.1-or-later
//! 帧级丢弃规则。丢弃整个画面时同时丢弃它附带的 AUD 和 SEI。
use super::*;
use rusty_h264_common::{BitReader, nal::emulation_unprevent};

pub(super) struct Headers {
    sps: [Option<u32>; 16],
    pps: [Option<(u8, bool, u8)>; 64],
}

impl Default for Headers {
    fn default() -> Self {
        Self {
            sps: [None; 16],
            pps: [None; 64],
        }
    }
}
fn invalid() -> Error {
    Error::invalid("损坏或缺失的切片头参数")
}

impl Headers {
    fn parameter(&mut self, kind: u8, nal: &[u8]) -> AvResult<()> {
        if nal.len() > 1 << 20 {
            return Err(Error::invalid("HEVC 参数集过大"));
        }
        let data = super::checked_rbsp(&nal[2..])?;
        if kind == 33 {
            let s = rusty_h265::ps::parse_sps(&data).map_err(|_| invalid())?;
            let block = 1u32
                .checked_shl(s.log2_ctb_size.into())
                .ok_or_else(invalid)?;
            let n = s
                .width
                .div_ceil(block)
                .checked_mul(s.height.div_ceil(block))
                .ok_or_else(invalid)?;
            let last = n.checked_sub(1).ok_or_else(invalid)?;
            *self.sps.get_mut(s.id as usize).ok_or_else(invalid)? = Some(32 - last.leading_zeros());
        } else {
            let mut r = BitReader::new(&data);
            let id = r.read_ue().map_err(|_| invalid())?;
            let sps = r.read_ue().map_err(|_| invalid())?;
            if sps >= 16 {
                return Err(invalid());
            }
            let dependent = r.read_bit().map_err(|_| invalid())?;
            r.skip_bits(1).map_err(|_| invalid())?;
            let extra = r.read_bits(3).map_err(|_| invalid())?;
            *self.pps.get_mut(id as usize).ok_or_else(invalid)? =
                Some((sps as u8, dependent, extra as u8));
        }
        Ok(())
    }

    pub fn discard(
        &mut self,
        syntax: Syntax,
        selection: Selection,
        units: &[&[u8]],
    ) -> AvResult<bool> {
        let mut independent = false;
        for &nal in units {
            let kind = syntax.kind(nal)?;
            match syntax {
                Syntax::Avc if matches!(kind, 1 | 5 | 19) => {
                    if nal[0] & 0x60 == 0 || matches!(selection, Selection::NonKey) && kind != 5 {
                        return Ok(true);
                    }
                    let data = emulation_unprevent(&nal[1..nal.len().min(24)]);
                    let mut r = BitReader::new(&data);
                    r.read_ue().map_err(|_| invalid())?;
                    let ty = r.read_ue().map_err(|_| invalid())?;
                    if ty > 9 {
                        return Err(invalid());
                    }
                    let code = ty % 5;
                    if (matches!(selection, Selection::BiDir | Selection::NonIntra) && code == 1)
                        || (matches!(selection, Selection::NonIntra) && !matches!(code, 2 | 4))
                    {
                        return Ok(true);
                    }
                }
                Syntax::Hevc if matches!(kind, 33 | 34) => self.parameter(kind, nal)?,
                Syntax::Hevc if kind <= 9 => {
                    if kind & 1 == 0 || matches!(selection, Selection::NonKey) {
                        return Ok(true);
                    }
                    if matches!(selection, Selection::NonRef) {
                        continue;
                    }
                    let data = emulation_unprevent(&nal[2..nal.len().min(32)]);
                    let mut r = BitReader::new(&data);
                    let first = r.read_bit().map_err(|_| invalid())?;
                    let id = r.read_ue().map_err(|_| invalid())? as usize;
                    let (sps, dep, extra) =
                        self.pps.get(id).copied().flatten().ok_or_else(invalid)?;
                    if !first {
                        if dep && r.read_bit().map_err(|_| invalid())? {
                            if !independent {
                                return Err(invalid());
                            }
                            continue;
                        }
                        r.skip_bits(self.sps[sps as usize].ok_or_else(invalid)?)
                            .map_err(|_| invalid())?;
                    }
                    r.skip_bits(extra.into()).map_err(|_| invalid())?;
                    let ty = r.read_ue().map_err(|_| invalid())?;
                    if ty > 2 {
                        return Err(invalid());
                    }
                    if ty == 0 || (ty == 1 && matches!(selection, Selection::NonIntra)) {
                        return Ok(true);
                    }
                    independent = true;
                }
                _ => {}
            }
        }
        Ok(false)
    }
}

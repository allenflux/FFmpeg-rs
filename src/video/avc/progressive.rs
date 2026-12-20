//! 大图单路转码的逐行 8 位 AVC 解码。复用公开解码接口的 Rust 后端，
//! 参数集校验、内存预检和按 POC 显示仍由外层负责。
use super::*;

pub(super) struct Decoder {
    inner: rusty_h264_decoder::Decoder,
    started: bool,
    references: References,
    sps: Vec<u8>,
    pps: Vec<u8>,
}

impl Decoder {
    pub(super) fn new(prefix: &[u8], size: (u32, u32)) -> Option<Box<Self>> {
        // 仅接管一组已知可解码的参数集。场图像、扩展档次和自定义缩放矩阵沿用通用路径。
        let mut seq = None;
        let mut pic = None;
        for n in nal::AnnexBSplitter::new(prefix) {
            match *n.first()? & 31 {
                7 if seq.is_none() => seq = Some(n),
                8 if pic.is_none() => pic = Some(n),
                6 | 9 => (),
                _ => return None,
            }
        }
        let (sps, pps) = (seq?, pic?);
        let (s, p) = catch_unwind(|| {
            let a = nal::parse_nal_unit(sps).ok()?;
            let b = nal::parse_nal_unit(pps).ok()?;
            Some((
                rusty_h264_decoder::Sps::parse(&a.rbsp).ok()?,
                rusty_h264_decoder::Pps::parse(&b.rbsp).ok()?,
            ))
        })
        .ok()??;
        if !s.frame_mbs_only
            || s.chroma_format_idc != 1
            || s.frame_crop_left != 0
            || s.frame_crop_top != 0
            || s.transform_bypass
            || !matches!(s.profile_idc, 66 | 77 | 100)
            || s.pic_order_cnt_type == 1
            || s.has_scaling
            || p.pic_scaling_matrix_present
            || s.seq_parameter_set_id != p.seq_parameter_set_id
            || p.redundant_pic_cnt_present_flag
            || s.max_num_ref_frames > 4
            || (s.display_width(), s.display_height()) != (size.0 as usize, size.1 as usize)
        {
            return None;
        }
        Some(Box::new(Self {
            inner: rusty_h264_decoder::Decoder::new(),
            started: false,
            references: References::default(),
            sps: sps.to_vec(),
            pps: pps.to_vec(),
        }))
    }

    pub(super) fn reference(
        &mut self,
        s: &Sps,
        h: &oxideav_h264::slice_header::SliceHeader,
        idr: bool,
    ) -> MediaResult<()> {
        if s.max_num_ref_frames > 4 || s.log2_max_frame_num_minus4 > 12 {
            return Ok(());
        }
        self.references.update(
            h.frame_num,
            1 << (s.log2_max_frame_num_minus4 + 4),
            s.max_num_ref_frames.max(1) as usize,
            idr,
            h.dec_ref_pic_marking.as_ref(),
        )
    }

    pub(super) fn accepts(&self, data: &mut Vec<u8>) -> MediaResult<bool> {
        let mut independent = false;
        let mut compatible = true;
        let mut slices = 0;
        for n in nal::AnnexBSplitter::new(data) {
            match n[0] & 31 {
                1 | 5 => {
                    // 单片必须从首宏块开始（无符号 Exp-Golomb 的零由一个 1 表示）。
                    // 多切片交给通用解码器，避免只凭末片终点误判前面的缺片。
                    slices += 1;
                    compatible &= n.get(1).is_some_and(|v| v & 128 != 0);
                    independent |= n[0] & 31 == 5;
                }
                7 => compatible &= n == self.sps,
                8 => compatible &= n == self.pps,
                2..=4 => compatible = false,
                _ => (),
            }
        }
        compatible &= slices == 1;
        if !self.started {
            return Ok(independent && compatible);
        }
        if !compatible {
            if !independent {
                return Err(Error::invalid("H.264 参考序列中途改变切片布局或参数集"));
            }
            // IDR 清空参考帧。在交接时先补齐容器参数集，随后包内更新按原顺序生效。
            let extra = self.sps.len() + self.pps.len() + 8;
            let length = data.len();
            if extra.saturating_add(length) > limits::memory_bytes() / 32 {
                return Err(Error::invalid("H.264 参数切换包过大"));
            }
            data.try_reserve_exact(extra + 6)
                .map_err(|_| Error::invalid("H.264 参数切换分配失败"))?;
            data.resize(length + extra, 0);
            data.copy_within(0..length, extra);
            let mut header = &mut data[..extra];
            for n in [&self.sps, &self.pps] {
                header[..4].copy_from_slice(&[0, 0, 0, 1]);
                header[4..4 + n.len()].copy_from_slice(n);
                header = &mut header[4 + n.len()..];
            }
        }
        Ok(compatible)
    }

    pub(super) fn picture(
        &mut self,
        data: &[u8],
        size: (u32, u32),
        pts: Option<i64>,
    ) -> MediaResult<VideoFrame> {
        // 不吞掉损坏的切片或返回半张图像。decode 按编码顺序交付，外层再按 POC 排序。
        let f = catch_unwind(AssertUnwindSafe(|| self.inner.decode(data)))
            .map_err(|_| Error::invalid("H.264 逐行解码异常"))?
            .map_err(|e| Error::invalid(format!("H.264 逐行解码失败：{e}")))?
            .ok_or_else(|| Error::invalid("H.264 访问单元缺少完整图像"))?;
        let (w, h) = (size.0 as usize, size.1 as usize);
        if (f.width, f.height) != (w, h)
            || f.y.len() != w * h
            || f.u.len() != w * h / 4
            || f.v.len() != w * h / 4
        {
            return Err(Error::invalid("H.264 逐行解码结果尺寸不匹配"));
        }
        self.started = true;
        Ok(VideoFrame {
            width: size.0,
            height: size.1,
            format: PixelFormat::Yuv420p,
            strides: vec![w, w / 2, w / 2],
            planes: vec![f.y, f.u, f.v],
            pts,
        })
    }
}

// 快路径最多预留 SPS 声明的四幅参考画面。后端遇到损坏的自适应标记时
// 仍可能继续分配，故先在很小的编号表中演算一次标记，不复制实际图像。
#[derive(Default)]
struct References(Vec<(u32, Option<u32>)>);

impl References {
    fn update(
        &mut self,
        n: u32,
        modulus: u32,
        limit: usize,
        idr: bool,
        mark: Option<&oxideav_h264::slice_header::DecRefPicMarking>,
    ) -> MediaResult<()> {
        use oxideav_h264::slice_header::MmcoOp::*;
        if idr {
            self.0.clear();
        }
        let mut current = (n, mark.filter(|m| m.long_term_reference_flag).map(|_| 0));
        let ops = mark
            .and_then(|m| m.adaptive_marking.as_deref())
            .unwrap_or_default();
        if ops.is_empty()
            && self.0.len() >= limit
            && let Some(index) = self.0.iter().position(|r| r.1.is_none())
        {
            self.0.remove(index);
        }
        let pic = |x: u32| {
            if x > n {
                i64::from(x) - i64::from(modulus)
            } else {
                i64::from(x)
            }
        };
        let target = |d: u32| i64::from(n) - i64::from(d) - 1;
        for op in ops {
            match *op {
                MarkShortTermUnused(d) => {
                    self.0.retain(|&(x, l)| l.is_some() || pic(x) != target(d))
                }
                MarkLongTermUnused(i) => self.0.retain(|r| r.1 != Some(i)),
                AssignLongTerm(d, i) => {
                    self.0.retain(|r| r.1 != Some(i));
                    for (x, l) in &mut self.0 {
                        if l.is_none() && pic(*x) == target(d) {
                            *l = Some(i)
                        }
                    }
                }
                SetMaxLongTermIdx(i) => self.0.retain(|r| r.1.is_none_or(|v| v < i)),
                MarkAllUnused => {
                    self.0.clear();
                    current.0 = 0;
                }
                AssignCurrentLongTerm(i) => {
                    self.0.retain(|r| r.1 != Some(i));
                    current.1 = Some(i)
                }
            }
        }
        if self.0.len() >= limit || current.1.is_some_and(|idx| idx >= limit as u32) {
            return Err(Error::invalid("H.264 自适应标记超过参考帧预算"));
        }
        self.0.push(current);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_reference_marking_cannot_expand_budget() {
        use oxideav_h264::slice_header::{DecRefPicMarking, MmcoOp};
        let mut refs = References::default();
        refs.update(15, 16, 1, true, None).unwrap();
        let mut mark = DecRefPicMarking {
            no_output_of_prior_pics_flag: false,
            long_term_reference_flag: false,
            adaptive_marking: Some(vec![MmcoOp::MarkShortTermUnused(0)]),
        };
        refs.update(0, 16, 1, false, Some(&mark)).unwrap();
        mark.adaptive_marking = Some(vec![MmcoOp::MarkShortTermUnused(2)]);
        assert!(refs.update(1, 16, 1, false, Some(&mark)).is_err());
        assert_eq!(refs.0.len(), 1);
    }

    #[test]
    fn only_handoff_at_independent_picture() {
        let mut decoder = Decoder {
            inner: rusty_h264_decoder::Decoder::new(),
            started: false,
            references: References::default(),
            sps: vec![0x67, 42],
            pps: vec![0x68, 44],
        };
        let idr = vec![0, 0, 0, 1, 0x65, 0x80];
        let mut single = idr.clone();
        assert!(decoder.accepts(&mut single).unwrap());
        let mut multi = idr.repeat(2);
        assert!(!decoder.accepts(&mut multi).unwrap());
        let mut partial = vec![0, 0, 0, 1, 0x41, 0x40];
        assert!(!decoder.accepts(&mut partial).unwrap());
        decoder.started = true;
        assert!(decoder.accepts(&mut partial).is_err());
        assert!(!decoder.accepts(&mut multi).unwrap());
        assert_eq!(&multi[..12], &[0, 0, 0, 1, 0x67, 42, 0, 0, 0, 1, 0x68, 44]);
        assert_eq!(&multi[12..], &idr.repeat(2));
        assert!(decoder.picture(&[], (1920, 1080), None).is_err());
    }
}

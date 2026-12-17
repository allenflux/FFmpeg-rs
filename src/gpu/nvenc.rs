//! NVENC 输出为 Annex B。禁用 B 帧以控制延迟，PTS 使用调用方的原始时间基。
use super::*;
use rff_core::{Error, Frame, Packet};
use rusty_nvenc as nv;
use std::collections::VecDeque;

fn error(e: nv::Error) -> Error {
    let unavailable = match &e {
        nv::Error::Driver { status, .. } => matches!(status.code(), 1..=5),
        nv::Error::Cuda { code: 100, .. }
        | nv::Error::NoDriver { .. }
        | nv::Error::NoCuda { .. } => true,
        _ => false,
    };
    if unavailable {
        Error::unsupported(format!("NVENC {e}，{}", super::cuvid::DEVICE_HINT))
    } else {
        Error::unsupported(format!("NVENC {e}"))
    }
}

pub(crate) fn encoder(
    codec: CodecId,
    device: i32,
    opts: &Dictionary,
    fps: (u32, u32),
) -> Result<Box<dyn Encoder>> {
    if !matches!(codec, CodecId::H264 | CodecId::Hevc) || device < 0 || fps.0 == 0 || fps.1 == 0 {
        return Err("NVENC 编码参数错误".into());
    }
    nv::Driver::load().map_err(error)?;
    let mut cfg = if codec == CodecId::H264 {
        nv::Config::h264(0, 0)
    } else {
        nv::Config::hevc(0, 0)
    };
    cfg.frame_rate = fps;
    cfg.device = device as u32;
    cfg.b_frames = Some(0);
    cfg.gop_length = opts.get("g").map(str::parse).transpose()?;
    cfg.preset = match opts.get("preset").unwrap_or("p4") {
        "p1" | "ultrafast" => nv::Preset::P1,
        "p2" => nv::Preset::P2,
        "p3" | "fast" => nv::Preset::P3,
        "p4" | "medium" | "default" => nv::Preset::P4,
        "p5" | "slow" => nv::Preset::P5,
        "p6" => nv::Preset::P6,
        "p7" => nv::Preset::P7,
        _ => return Err("不支持的 NVENC preset".into()),
    };
    cfg.rate_control = if let Some(rate) = opts.get_bitrate("b") {
        nv::RateControl::cbr(rate.try_into()?)
    } else {
        let qp = opts
            .get("qp")
            .or_else(|| opts.get("cq"))
            .or_else(|| opts.get("crf"))
            .unwrap_or("23")
            .parse()?;
        if qp > 51 {
            return Err("NVENC 量化参数必须在 0 到 51 之间".into());
        }
        nv::RateControl::const_qp(qp)
    };
    Ok(Box::new(Encode {
        cfg,
        session: None,
        budget: None,
        packets: VecDeque::new(),
        finished: false,
        failed: None,
    }))
}
struct Encode {
    cfg: nv::Config,
    session: Option<nv::Encoder>,
    budget: Option<VideoBudget>,
    packets: VecDeque<Packet>,
    finished: bool,
    failed: Option<Error>,
}
impl Encode {
    fn push(&mut self, p: nv::Packet) -> rff_core::Result<()> {
        let pending = self
            .packets
            .iter()
            .fold(p.data.len(), |sum, p| sum.saturating_add(p.data.len()));
        if pending > crate::limits::memory_bytes() / 8
            || self.packets.len() >= 32
            || self.packets.try_reserve(1).is_err()
        {
            return Err(Error::invalid("NVENC 输出超出缓冲预算"));
        }
        let mut out = Packet::from_data(0, p.data);
        out.pts = Some(p.pts as i64);
        out.dts = out.pts;
        out.flags.keyframe = p.keyframe;
        self.packets.push_back(out);
        Ok(())
    }
    fn finish(&mut self) -> rff_core::Result<()> {
        if let Some(mut session) = self.session.take() {
            session.finish().map_err(error)?;
            while let Some(pkt) = session.receive_packet().map_err(error)? {
                self.push(pkt)?
            }
            #[cfg(test)]
            eprintln!(
                "NVENC 帧 {} 包 {}",
                session.frames_sent(),
                session.packets_received()
            );
            if session.frames_sent() != session.packets_received() {
                return Err(Error::invalid(format!(
                    "NVENC 排空后帧包数量不符，输入 {}，输出 {}",
                    session.frames_sent(),
                    session.packets_received()
                )));
            }
        }
        Ok(())
    }
}
impl Encoder for Encode {
    fn send_frame(&mut self, f: &Frame) -> rff_core::Result<()> {
        if self.finished {
            return Err(Error::Eof);
        }
        let Frame::Video(v) = f else {
            return Err(Error::invalid("NVENC 只接收视频帧"));
        };
        if self.packets.len() >= 32 {
            return Err(Error::Again);
        }
        let bytes = super::pack_nv12(v)?;
        if self.session.is_none() {
            self.cfg.width = v.width;
            self.cfg.height = v.height;
            let gpu = super::cuvid::Device::new(self.cfg.device as i32)
                .map_err(|e| Error::invalid(e.to_string()))?;
            let budget = gpu.encoder_budget(v.width as usize, v.height as usize)?;
            self.session = Some(nv::Encoder::new(&self.cfg).map_err(error)?);
            self.budget = Some(budget);
        }
        if (v.width, v.height) != (self.cfg.width, self.cfg.height) {
            return Err(Error::invalid("NVENC 会话不允许中途改变尺寸"));
        }
        let frame = nv::Frame::from_nv12(&bytes, v.width, v.height, v.pts.unwrap_or(0) as u64)
            .map_err(error)?;
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| Error::invalid("NVENC 未初始化"))?;
        if let Some(pkt) = session.encode(&frame).map_err(error)? {
            self.push(pkt)?
        }
        Ok(())
    }
    fn receive_packet(&mut self) -> rff_core::Result<Packet> {
        if let Some(err) = self.failed.take() {
            return Err(err);
        }
        self.packets.pop_front().ok_or(if self.finished {
            Error::Eof
        } else {
            Error::Again
        })
    }
    fn flush(&mut self) {
        if !self.finished {
            self.finished = true;
            self.failed = self.finish().err()
        }
    }
}

#[cfg(test)]
#[test]
fn unsupported_device_mentions_container_video() {
    let message = error(nv::Error::Driver {
        call: "nvEncOpenEncodeSessionEx",
        status: nv::Status(nv::abi::NV_ENC_ERR_UNSUPPORTED_DEVICE),
        detail: String::new(),
    })
    .to_string();
    assert!(message.contains("NV_ENC_ERR_UNSUPPORTED_DEVICE (2)") && message.contains("video"));
    assert!(!error(nv::Error::QueueFull).to_string().contains("video"));
}

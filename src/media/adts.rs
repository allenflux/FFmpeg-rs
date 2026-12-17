//! 一个 PES 可以携带多个 ADTS 帧，按累计采样数计算时间戳，避免逐包取整误差。
use rff_core::{Error, Packet};
pub(crate) struct Adts {
    pub packet: Packet,
    pub offset: usize,
    pub samples: i64,
}

impl Adts {
    pub fn next(&mut self, tb: rff_core::Rational) -> rff_core::Result<Packet> {
        let data = &self.packet.data[self.offset..];
        if data.len() < 7 || data[0] != 0xff || data[1] & 0xf6 != 0xf0 {
            return Err(Error::invalid("无效的 ADTS 同步字"));
        }
        let rates = [
            96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
        ];
        let rate = *rates
            .get(((data[2] >> 2) & 15) as usize)
            .ok_or_else(|| Error::invalid("无效的 ADTS 采样率"))?;
        let bytes =
            ((data[3] as usize & 3) << 11) | ((data[4] as usize) << 3) | (data[5] as usize >> 5);
        if bytes < 7 || bytes > data.len() {
            return Err(Error::invalid("ADTS 帧被截断"));
        }
        let mut out = Packet::from_data(self.packet.stream_index, data[..bytes].to_vec());
        let ticks = |n: i64| (n as f64 / rate as f64 / tb.as_f64()).round() as i64;
        let base = ticks(self.samples);
        out.pts = self.packet.pts.map(|p| p.saturating_add(base));
        out.dts = out.pts;
        self.samples += 1024 * i64::from(1 + (data[6] & 3));
        out.duration = ticks(self.samples).saturating_sub(base);
        self.offset += bytes;
        Ok(out)
    }
}

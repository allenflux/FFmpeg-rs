// 取自 rusty_aac 2.3.0（Apache-2.0），此文件为本项目的解码子集，改动见根目录 NOTICE。
//! 仅替换 ARM64 的 AAC 解码。保留上游公开的配置、布局、读位、输出和错误类型。
mod bits;
mod codebook;
pub mod decode;
mod dsp;
mod huffman;
mod ics;
mod imdct;
mod register;
mod sbr;
mod swb;
mod tables;
#[rustfmt::skip]
mod tables_ext;

pub use register::register;
use rff_codec_aac::rusty_aac::{
    adts_raw_blocks, config, is_adts, parse_adts, prof, AudioSpecificConfig, DecodedAudio, Error,
    Result,
};

// Decoder — stream-level: ADTS stripping + lazy core init.
// ---------------------------------------------------------------------------

/// Stream-level AAC-LC decoder: accepts either ADTS frames (`.aac` elementary
/// streams — the config is read from the header) or bare raw access units
/// (MP4 — configure via [`AacDecoder::with_config`] from the `esds`
/// [`AudioSpecificConfig`]).
#[derive(Default)]
pub struct AacDecoder {
    config: Option<AudioSpecificConfig>,
    stream: Option<config::StreamConfig>,
    decoder: Option<decode::Decoder>,
    /// HE-AAC parameters, when built via [`AacDecoder::with_config_bytes`].
    sbr: Option<sbr::SbrConfig>,
    /// (object type, rate, channel configuration) of the ADTS stream decoded so
    /// far: a change mid-stream rebuilds the decoder, as a real stream switch must.
    adts_key: Option<(u8, u32, u16)>,
}

impl AacDecoder {
    /// A decoder that learns its parameters from the stream (ADTS headers).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A decoder pre-configured from an out-of-band [`AudioSpecificConfig`]
    /// (the MP4 `esds` payload) — required for bare raw access units.
    #[must_use]
    pub fn with_config(cfg: AudioSpecificConfig) -> Self {
        Self {
            stream: Some(config::StreamConfig::lc(
                cfg.object_type,
                cfg.sample_rate,
                cfg.channels as u8,
            )),
            config: Some(cfg),
            ..Default::default()
        }
    }

    /// A decoder configured from the **raw** `AudioSpecificConfig` bytes.
    ///
    /// Prefer this over [`with_config`](Self::with_config) whenever the raw bytes
    /// are available (they always are — `esds`, `StreamMuxConfig`): HE-AAC
    /// signalling, PCE channel layouts, the 960-sample frame flag and the
    /// LD/ELD parameters all live in fields the plain [`AudioSpecificConfig`]
    /// does not carry.
    ///
    /// # Errors
    ///
    /// As [`config::parse`], plus [`Error::Unsupported`] for a configuration
    /// the decoder cannot run.
    pub fn with_config_bytes(data: &[u8]) -> Result<Self> {
        let stream = config::parse(data)?;
        Ok(Self::with_stream_config(stream))
    }

    /// A decoder for an already-parsed [`config::StreamConfig`].
    #[must_use]
    pub fn with_stream_config(stream: config::StreamConfig) -> Self {
        let sbr = sbr::SbrConfig {
            sbr_present: stream.sbr,
            ps_present: stream.ps,
            core_sample_rate: stream.sample_rate,
            // ELD's low-delay SBR is not reconstructed: output stays at the core rate.
            output_sample_rate: if stream.sbr && stream.object_type != config::aot::ER_AAC_ELD {
                stream.ext_sample_rate
            } else {
                stream.sample_rate
            },
            core_object_type: stream.object_type,
        };
        Self {
            config: Some(AudioSpecificConfig {
                object_type: stream.object_type,
                sample_rate: stream.sample_rate,
                channels: stream.channels() as u16,
            }),
            stream: Some(stream),
            decoder: None,
            sbr: Some(sbr),
            adts_key: None,
        }
    }

    /// HE-AAC parameters, when the decoder was built from raw config bytes.
    #[must_use]
    pub fn sbr_config(&self) -> Option<sbr::SbrConfig> {
        self.sbr
    }

    /// How much of this stream can actually be reconstructed.
    #[must_use]
    pub fn sbr_support(&self) -> sbr::SbrSupport {
        match self.sbr {
            Some(s) => s.support(),
            None => sbr::SbrSupport::NotPresent,
        }
    }

    /// The stream's **output** sample rate (twice the coded rate for dual-rate
    /// HE-AAC). Returns `None` until the configuration is known.
    #[must_use]
    pub fn output_sample_rate(&self) -> Option<u32> {
        if let Some(d) = &self.decoder {
            return Some(d.output_sample_rate());
        }
        match self.sbr {
            Some(s) if s.sbr_present => Some(s.output_sample_rate),
            _ => self.config.map(|c| c.sample_rate),
        }
    }

    fn ensure_decoder(&mut self) -> Result<&mut decode::Decoder> {
        if self.decoder.is_none() {
            let stream = self
                .stream
                .clone()
                .ok_or_else(|| Error::invalid("aac: stream parameters unknown"))?;
            self.decoder = Some(decode::Decoder::with_stream_config(stream)?);
        }
        // Cannot fail: `self.decoder` was filled just above when absent.
        Ok(self.decoder.as_mut().unwrap())
    }

    /// Decode one packet (an ADTS frame or a bare raw access unit) into PCM.
    ///
    /// ADTS framing, if present, is stripped (and configures the decoder; a
    /// header change mid-stream reconfigures it). An ADTS frame carrying several
    /// raw data blocks decodes to all of them. Returns [`Error::Again`] for an
    /// empty packet (nothing to decode — feed the next one).
    ///
    /// # Errors
    ///
    /// [`Error::Again`] for an empty packet; [`Error::InvalidData`] for a malformed
    /// one and [`Error::Unsupported`] for unimplemented syntax. A failed packet
    /// leaves the decoder usable.
    pub fn decode(&mut self, packet: &[u8], pts: Option<i64>) -> Result<DecodedAudio> {
        if !is_adts(packet) {
            if packet.is_empty() {
                return Err(Error::Again);
            }
            return self.ensure_decoder()?.decode(packet, pts);
        }
        let header = parse_adts(packet)?;
        let key = (header.object_type, header.sample_rate, header.channels);
        if self.adts_key != Some(key) {
            let reconfigure = self.adts_key.is_some() || self.stream.is_none();
            self.adts_key = Some(key);
            if reconfigure {
                self.config = Some(AudioSpecificConfig {
                    object_type: header.object_type,
                    sample_rate: header.sample_rate,
                    channels: header.channels,
                });
                self.stream = Some(config::StreamConfig::lc(
                    header.object_type,
                    header.sample_rate,
                    header.channels as u8,
                ));
                self.decoder = None;
            }
        }
        let end = header.frame_length.min(packet.len());
        let blocks = adts_raw_blocks(packet) as usize;
        let protected = header.header_len == 9;
        if blocks == 0 {
            let data = packet.get(header.header_len..end).unwrap_or(&[]);
            if data.is_empty() {
                return Err(Error::Again);
            }
            return self.ensure_decoder()?.decode(data, pts);
        }
        // Several raw_data_blocks: with protection the header carries their
        // positions (and each block a CRC); without, they simply follow each
        // other, each byte-aligned.
        let mut pos = if protected { 7 + 2 * blocks + 2 } else { 7 };
        let mut out: Option<DecodedAudio> = None;
        for _ in 0..=blocks {
            let data = packet.get(pos..end).unwrap_or(&[]);
            if data.is_empty() {
                break;
            }
            let (frame, used) = self.ensure_decoder()?.decode_block(data, pts)?;
            pos += used + if protected { 2 } else { 0 };
            match out.as_mut() {
                Some(o) => o.samples.extend_from_slice(&frame.samples),
                None => out = Some(frame),
            }
        }
        out.ok_or(Error::Again)
    }
}

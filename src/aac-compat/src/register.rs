// 依据 rff-codec-aac 1.1.37（Apache-2.0）改写，改动见本子包 NOTICE。
//! 保留原有编码器和外部框架。注册成功后每个压缩包只会进入一个解码器。
use crate::{AacDecoder, AudioSpecificConfig, Error as AacError};
use rff_codec::{Codec, CodecParams, CodecRegistry, Decoder};
use rff_core::{AudioFrame, CodecId, Error, Frame, Packet, Result, SampleFormat};

pub fn register(registry: &mut CodecRegistry) {
    rff_codec_aac::register(registry);
    let Some(codec) = registry.by_id(CodecId::Aac) else {
        return;
    };
    registry.register(Codec {
        decoder: Some(|| Box::new(Adapter::default())),
        ..*codec
    });
}

fn map_error(err: AacError) -> Error {
    match err {
        AacError::Again => Error::Again,
        AacError::Eof => Error::Eof,
        AacError::Unimplemented(what) => Error::Unimplemented(what),
        AacError::InvalidData(text) => Error::InvalidData(text),
        AacError::Unsupported(text) => Error::Unsupported(text),
        other => Error::InvalidData(format!("rusty_aac: {other}")),
    }
}

#[derive(Default)]
struct Adapter {
    decoder: AacDecoder,
    ready: Option<Frame>,
    eof: bool,
}

impl Decoder for Adapter {
    fn configure(&mut self, params: &CodecParams) -> Result<()> {
        // 原始 ASC 保留显式 SBR、PS 和帧长字段。缺少 ASC 时由 ADTS 头补充。
        if !params.extradata.is_empty() {
            self.decoder = AacDecoder::with_config_bytes(&params.extradata)
                .or_else(|_| {
                    rff_codec_aac::parse_audio_specific_config(&params.extradata)
                        .map(AacDecoder::with_config)
                })
                .map_err(map_error)?;
        } else if params.sample_rate > 0 {
            self.decoder = AacDecoder::with_config(AudioSpecificConfig {
                object_type: 2,
                sample_rate: params.sample_rate,
                channels: params.channels,
            });
        }
        Ok(())
    }

    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        // 保持队列有界。调用方先取走上一帧即可继续写入。
        if self.ready.is_some() {
            return Err(Error::Again);
        }
        let pcm = match self.decoder.decode(&packet.data, packet.pts) {
            Ok(pcm) => pcm,
            Err(AacError::Again) => return Ok(()),
            Err(e) => return Err(map_error(e)),
        };
        let samples = pcm.frames();
        let bytes = pcm.samples.into_iter().flat_map(f32::to_le_bytes).collect();
        self.ready = Some(Frame::Audio(AudioFrame {
            sample_rate: pcm.sample_rate,
            channels: pcm.channels,
            format: SampleFormat::F32,
            samples,
            planes: vec![bytes],
            pts: pcm.pts,
        }));
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Frame> {
        self.ready
            .take()
            .ok_or(if self.eof { Error::Eof } else { Error::Again })
    }

    fn flush(&mut self) {
        self.eof = true;
    }
}

//! 保留上游编码器，仅在 AArch64 使用相同舍入顺序的 AAC 解码器。
#[cfg(target_arch = "aarch64")]
pub(crate) use ffmpeg_aac_compat::register;
#[cfg(not(target_arch = "aarch64"))]
pub(crate) use rff_codec_aac::register;

#[inline]
pub(crate) fn to_s16(sample: f32, channels: u16) -> i16 {
    #[cfg(target_arch = "aarch64")]
    {
        // NEON 先向零截断到 Q31。平面转多声道交错时直接合并高 16 位。
        // 单声道走单独的饱和舍入指令，正负半值均向上。
        let q31 = (sample * 2_147_483_648.0) as i32;
        if channels > 1 {
            (q31 >> 16) as i16
        } else {
            ((i64::from(q31) + 32_768) >> 16).min(i64::from(i16::MAX)) as i16
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = channels;
        (sample * 32_768.0).round_ties_even() as i16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_quantization_saturates_and_preserves_half_steps() {
        for channels in [1, 2, 3, 6] {
            assert_eq!(to_s16(f32::NAN, channels), 0);
            assert_eq!(to_s16(-1.0, channels), i16::MIN);
            assert_eq!(to_s16(1.0, channels), i16::MAX);
            assert_eq!(to_s16(f32::NEG_INFINITY, channels), i16::MIN);
            assert_eq!(to_s16(f32::INFINITY, channels), i16::MAX);
            assert_eq!(to_s16(-0.5, channels), -16384);
        }
        let half = 1.0 / 65536.0;
        if cfg!(target_arch = "aarch64") {
            assert_eq!(to_s16(half, 1), 1);
            assert_eq!(to_s16(-3.0 * half, 1), -1);
            assert_eq!(to_s16(half, 2), 0);
            assert_eq!(to_s16(-half, 2), -1);
        } else {
            assert_eq!(to_s16(half, 1), 0);
            assert_eq!(to_s16(-3.0 * half, 1), -2);
        }
    }
}

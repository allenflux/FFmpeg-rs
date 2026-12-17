//! 隐式 SBR 可以在解码中途出现。这里与核心声道共用同一份解码状态。
pub(crate) mod dec;
pub(crate) mod ps;
mod qmf;
#[rustfmt::skip]
mod tables;
pub use rff_codec_aac::rusty_aac::sbr::{SbrConfig, SbrSupport};

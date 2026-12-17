//! rff-io 0.9.9 只调用 provider()。转发至使用新版 RSA 和证书类型的纯 Rust 提供方。
//! 不改动根证书、服务器名称、协议协商及证书校验。上游放宽依赖版本后可移除本层。
#![forbid(unsafe_code)]

pub use upstream::provider;

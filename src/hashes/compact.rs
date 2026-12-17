// SPDX-License-Identifier: LGPL-2.1-or-later
//! 这四类上下文允许调用方按导出的字节数自行分配并逐字节复制。
//! 禁止写入较大的通用枚举或需要独立释放的指针。
use super::*;
use md5::digest::core_api::{Buffer, FixedOutputCore, UpdateCore};

/// 最长只需暂存 63 个字节，空出的一个字节记录长度。
#[derive(Clone, Default)]
struct Md5 {
    core: md5::Md5Core,
    tail: Tail,
}
#[derive(Clone)]
struct Tail {
    bytes: [u8; 63],
    used: u8,
}
impl Default for Tail {
    fn default() -> Self {
        Self {
            bytes: [0; 63],
            used: 0,
        }
    }
}
impl Md5 {
    fn update(&mut self, data: &[u8]) {
        let mut b = Buffer::<md5::Md5Core>::new(&self.tail.bytes[..self.tail.used as usize]);
        b.digest_blocks(data, |blocks| self.core.update_blocks(blocks));
        self.tail.used = b.get_pos() as u8;
        self.tail.bytes[..b.get_pos()].copy_from_slice(b.get_data());
    }
    fn finish(&self) -> ([u8; 64], usize) {
        let mut b = Buffer::<md5::Md5Core>::new(&self.tail.bytes[..self.tail.used as usize]);
        let mut digest = Default::default();
        self.core.clone().finalize_fixed_core(&mut b, &mut digest);
        let mut out = [0; 64];
        out[..16].copy_from_slice(&digest);
        (out, 16)
    }
}

macro_rules! variants {
    ($name:ident, $($tag:ident: $ty:ty, $bits:literal);+) => {
        enum $name { $($tag($ty)),+ }
        impl $name {
            fn new(bits: i32) -> Option<Self> {
                Some(match bits { $($bits => Self::$tag(<$ty>::new()),)+ _ => return None })
            }
            fn update(&mut self, data: &[u8]) {
                match self { $(Self::$tag(c) => c.update(data),)+ }
            }
            fn finish(&self) -> ([u8;64],usize) {
                let mut out = [0;64];
                match self {
                    $(Self::$tag(c) => {
                        out[..$bits / 8].copy_from_slice(&c.clone().finalize());
                        (out, $bits / 8)
                    },)+
                }
            }
        }
    }
}
variants!(Sha, S1:sha1::Sha1,160; S224:sha2::Sha224,224; S256:sha2::Sha256,256);
variants!(Ripemd, R128:ripemd::Ripemd128,128; R160:ripemd::Ripemd160,160;
    R256:ripemd::Ripemd256,256; R320:ripemd::Ripemd320,320);

/// SHA-512 家族使用原版的 64 位累计字节数，压缩轮由 RustCrypto 实现。
#[derive(Clone)]
struct Sha512 {
    state: [u64; 8],
    block: [u8; 128],
    count: u64,
    output: u8,
}
impl Sha512 {
    fn new(bits: i32) -> Option<Self> {
        // FIPS 180-4 各变体的标准初值。
        let state = match bits {
            224 => [
                0x8C3D37C819544DA2,
                0x73E1996689DCD4D6,
                0x1DFAB7AE32FF9C82,
                0x679DD514582F9FCF,
                0x0F6D2B697BD44DA8,
                0x77E36F7304C48942,
                0x3F9D85A86A1D36C8,
                0x1112E6AD91D692A1,
            ],
            256 => [
                0x22312194FC2BF72C,
                0x9F555FA3C84C64C2,
                0x2393B86B6F53B151,
                0x963877195940EABD,
                0x96283EE2A88EFFE3,
                0xBE5E1E2553863992,
                0x2B0199FC2C85B8AA,
                0x0EB72DDC81C52CA2,
            ],
            384 => [
                0xCBBB9D5DC1059ED8,
                0x629A292A367CD507,
                0x9159015A3070DD17,
                0x152FECD8F70E5939,
                0x67332667FFC00B31,
                0x8EB44A8768581511,
                0xDB0C2E0D64F98FA7,
                0x47B5481DBEFA4FA4,
            ],
            512 => [
                0x6A09E667F3BCC908,
                0xBB67AE8584CAA73B,
                0x3C6EF372FE94F82B,
                0xA54FF53A5F1D36F1,
                0x510E527FADE682D1,
                0x9B05688C2B3E6C1F,
                0x1F83D9ABFB41BD6B,
                0x5BE0CD19137E2179,
            ],
            _ => return None,
        };
        Some(Self {
            state,
            block: [0; 128],
            count: 0,
            output: (bits / 8) as u8,
        })
    }
    fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            let pos = self.count as usize & 127;
            let n = (128 - pos).min(input.len());
            self.block[pos..pos + n].copy_from_slice(&input[..n]);
            self.count = self.count.wrapping_add(n as u64);
            input = &input[n..];
            if pos + n == 128 {
                sha2::compress512(&mut self.state, &[self.block.into()]);
            }
        }
    }
    fn finish(&self) -> ([u8; 64], usize) {
        let mut c = self.clone();
        let mut padding = [0; 128];
        padding[0] = 0x80;
        let used = self.count as usize & 127;
        c.update(&padding[..if used < 112 { 112 - used } else { 240 - used }]);
        c.update(&(u128::from(self.count) * 8).to_be_bytes());
        let mut out = [0; 64];
        for (chunk, value) in out.as_chunks_mut::<8>().0.iter_mut().zip(c.state) {
            chunk.copy_from_slice(&value.to_be_bytes());
        }
        (out, self.output as usize)
    }
}

macro_rules! api {
    ($ty:ty, $size:ident, $n:literal, $alloc:ident, $update:ident, $end:ident) => {
        const _: () = {
            assert!(size_of::<$ty>() <= $n && align_of::<$ty>() <= 8);
            assert!(!std::mem::needs_drop::<$ty>());
        };
        #[unsafe(no_mangle)]
        static $size: i32 = $n;
        #[unsafe(no_mangle)]
        extern "C" fn $alloc() -> *mut $ty {
            av_mallocz($n).cast()
        }
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $update(p: *mut $ty, input: *const u8, length: usize) {
            // SAFETY: 按接口约定先初始化再更新，上层独占上下文且输入不与其重叠。
            unsafe {
                if let Some(ctx) = p.as_mut() {
                    ctx.update(bytes(input, length))
                }
            }
        }
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $end(p: *mut $ty, out: *mut u8) {
            if p.is_null() || out.is_null() {
                return;
            }
            // SAFETY: 调用者为初始化时选择的摘要位数提供足够的目标空间。
            unsafe {
                let (buf, n) = (*p).finish();
                ptr::copy_nonoverlapping(buf.as_ptr(), out, n);
            }
        }
    };
}
macro_rules! init {
    ($ty:ty,$init:ident) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $init(p: *mut $ty, bits: i32) -> i32 {
            if p.is_null() {
                return -22;
            }
            let Some(ctx) = <$ty>::new(bits) else {
                return -22;
            };
            // SAFETY: 上层提供对应大小的可写空间。旧状态不持有动态资源。
            unsafe { p.write(ctx) }
            0
        }
    };
}
api!(
    Md5,
    av_md5_size,
    88,
    av_md5_alloc,
    av_md5_update,
    av_md5_final
);
api!(
    Sha,
    av_sha_size,
    120,
    av_sha_alloc,
    av_sha_update,
    av_sha_final
);
api!(
    Sha512,
    av_sha512_size,
    208,
    av_sha512_alloc,
    av_sha512_update,
    av_sha512_final
);
api!(
    Ripemd,
    av_ripemd_size,
    128,
    av_ripemd_alloc,
    av_ripemd_update,
    av_ripemd_final
);
init!(Sha, av_sha_init);
init!(Sha512, av_sha512_init);
init!(Ripemd, av_ripemd_init);

#[unsafe(no_mangle)]
unsafe extern "C" fn av_md5_init(p: *mut Md5) {
    if !p.is_null() {
        // SAFETY: 调用方提供至少 av_md5_size 字节并保证独占。
        unsafe { p.write(Md5::default()) }
    }
}

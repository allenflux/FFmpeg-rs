//! 媒体格式使用的传统分组与流密码接口。上下文大小通过各自导出值公开。
//! 按块读入栈上再写回，兼容原位处理。CBC 解密保留输入密文作为下一个向量。
use crate::avutil::{av_free, av_mallocz};
use aes::cipher::{Block, BlockDecrypt, BlockEncrypt, KeyInit, typenum::Unsigned};
use std::ptr::{self, null_mut};
mod pi;
macro_rules! allocator {
    ($name:ident,$t:ty) => {
        #[unsafe(no_mangle)]
        extern "C" fn $name() -> *mut $t {
            av_mallocz(size_of::<$t>()).cast()
        }
    };
}
struct Io {
    dst: *mut u8,
    src: *const u8,
    n: i32,
    iv: *mut u8,
    dec: bool,
    mac: bool,
}
impl Io {
    fn new(dst: *mut u8, src: *const u8, n: i32, iv: *mut u8, dec: i32) -> Self {
        Self {
            dst,
            src,
            n,
            iv,
            dec: dec != 0,
            mac: false,
        }
    }
    unsafe fn blocks(&self, size: usize, mut crypt: impl FnMut(&mut [u8], bool)) {
        if self.dst.is_null() || self.n <= 0 {
            return;
        }
        let mut chain = [0u8; 16];
        let mut block = [0u8; 16];
        // SAFETY: 接口中的 n 为块数，源和目标分别至少有 n 块，MAC 模式只写最后一块。
        unsafe {
            if !self.iv.is_null() {
                ptr::copy_nonoverlapping(self.iv, chain.as_mut_ptr(), size)
            }
            for i in 0..self.n as usize {
                if self.src.is_null() {
                    block.fill(0)
                } else {
                    ptr::copy_nonoverlapping(self.src.add(i * size), block.as_mut_ptr(), size)
                }
                let input = block;
                if !self.dec {
                    for j in 0..size {
                        block[j] ^= chain[j]
                    }
                }
                crypt(&mut block[..size], self.dec);
                if self.dec {
                    for j in 0..size {
                        block[j] ^= chain[j]
                    }
                }
                if !self.iv.is_null() {
                    chain = if self.dec { input } else { block }
                }
                ptr::copy_nonoverlapping(
                    block.as_ptr(),
                    self.dst.add(if self.mac { 0 } else { i * size }),
                    size,
                );
            }
            if !self.iv.is_null() {
                ptr::copy_nonoverlapping(chain.as_ptr(), self.iv, size)
            }
        }
    }
    unsafe fn run<C: BlockEncrypt + BlockDecrypt + KeyInit>(&self, key: &[u8]) {
        let Ok(c) = C::new_from_slice(key) else {
            return;
        };
        // SAFETY: 仅用于 8 或 16 字节块，切片长度来自同一类型的块大小。
        unsafe {
            self.blocks(C::BlockSize::USIZE, |b, dec| {
                let block = Block::<C>::from_mut_slice(b);
                if dec {
                    c.decrypt_block(block)
                } else {
                    c.encrypt_block(block)
                }
            })
        }
    }
}
#[repr(C)]
struct Key {
    data: [u8; 32],
    len: u32,
}
unsafe fn init(p: *mut Key, key: *const u8, bits: i32, kind: u8) -> i32 {
    if p.is_null() || key.is_null() || bits < 0 {
        return -22;
    }
    let len = match kind {
        1 if (40..=128).contains(&bits) && bits % 8 == 0 => bits / 8,
        2 => {
            if bits <= 128 {
                16
            } else if bits <= 192 {
                24
            } else {
                32
            }
        }
        3 if matches!(bits, 64 | 192) => bits / 8,
        0 if matches!(bits, 128 | 192 | 256) => bits / 8,
        _ => return -22,
    };
    let mut data = [0; 32];
    // SAFETY: 从声明的密钥长度读取至多 32 字节。Twofish 不足部分补零。
    unsafe {
        ptr::copy_nonoverlapping(key, data.as_mut_ptr(), (bits / 8).min(32) as usize);
        p.write(Key {
            data,
            len: len as u32,
        })
    }
    i32::from(bits != len * 8)
}
impl Key {
    fn bytes(&self) -> &[u8] {
        &self.data[..(self.len as usize).min(32)]
    }
}
// 固定基准的 64 位公开大小也用于调用方自行分配、复制和清零。
// 密钥仅占前缀，分配函数仍须提供完整的可写空间。
macro_rules! opaque {
    ($size:ident,$bytes:literal,$alloc:ident,$crypt:ident,$a:ty,$b:ty,$c:ty) => {
        const _: () = assert!(size_of::<Key>() <= $bytes);
        #[unsafe(no_mangle)]
        extern "C" fn $alloc() -> *mut Key {
            av_mallocz($bytes).cast()
        }
        #[unsafe(no_mangle)]
        static $size: i32 = $bytes;
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $crypt(
            p: *const Key,
            dst: *mut u8,
            src: *const u8,
            n: i32,
            iv: *mut u8,
            dec: i32,
        ) {
            let io = Io::new(dst, src, n, iv, dec);
            // SAFETY: 已初始化的密钥和本次调用的块范围由上层提供。
            unsafe {
                if let Some(k) = p.as_ref() {
                    let key = k.bytes();
                    match k.len {
                        24 => io.run::<$b>(key),
                        32 => io.run::<$c>(key),
                        _ => io.run::<$a>(key),
                    }
                }
            }
        }
    };
}
opaque!(
    av_aes_size,
    288,
    av_aes_alloc,
    av_aes_crypt,
    aes::Aes128,
    aes::Aes192,
    aes::Aes256
);
opaque!(
    av_camellia_size,
    280,
    av_camellia_alloc,
    av_camellia_crypt,
    camellia::Camellia128,
    camellia::Camellia192,
    camellia::Camellia256
);
opaque!(
    av_twofish_size,
    4276,
    av_twofish_alloc,
    av_twofish_crypt,
    twofish::Twofish,
    twofish::Twofish,
    twofish::Twofish
);
opaque!(
    av_cast5_size,
    140,
    av_cast5_alloc,
    av_cast5_crypt2,
    cast5::Cast5,
    cast5::Cast5,
    cast5::Cast5
);
#[unsafe(no_mangle)]
unsafe extern "C" fn av_aes_init(p: *mut Key, key: *const u8, bits: i32, _dec: i32) -> i32 {
    // SAFETY: 按标准 AES 密钥长度检查并复制。
    unsafe { init(p, key, bits, 0) }
}
macro_rules! key_init {
    ($name:ident,$kind:literal) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $name(p: *mut Key, key: *const u8, bits: i32) -> i32 {
            // SAFETY: 按算法的密钥长度检查并复制。
            unsafe { init(p, key, bits, $kind) }
        }
    };
}
key_init!(av_camellia_init, 0);
key_init!(av_cast5_init, 1);
key_init!(av_twofish_init, 2);
#[unsafe(no_mangle)]
unsafe extern "C" fn av_cast5_crypt(p: *const Key, dst: *mut u8, src: *const u8, n: i32, dec: i32) {
    // SAFETY: 无向量的入口固定选择 ECB。
    unsafe { av_cast5_crypt2(p, dst, src, n, null_mut(), dec) }
}

#[repr(C)]
struct Des {
    rounds: [[u64; 16]; 3],
    triple: i32,
}
allocator!(av_des_alloc, Des);
#[unsafe(no_mangle)]
unsafe extern "C" fn av_des_init(p: *mut Des, key: *const u8, bits: i32, _dec: i32) -> i32 {
    if p.is_null() || key.is_null() || !matches!(bits, 64 | 192) {
        return -22;
    }
    // SAFETY: 保存计算所需的密钥并保持原公开字段的偏移和容量。
    unsafe {
        p.write(Des {
            rounds: [[0; 16]; 3],
            triple: i32::from(bits == 192),
        });
        ptr::copy_nonoverlapping(key, p.cast(), bits as usize / 8)
    }
    0
}
unsafe fn des_blocks(p: *const Des, io: Io) {
    // SAFETY: DES 上下文由初始化入口写入，输入和输出均以八字节为单位。
    unsafe {
        if let Some(d) = p.as_ref() {
            if d.triple != 0 {
                io.run::<des::TdesEde3>(std::slice::from_raw_parts(p.cast(), 24))
            } else {
                io.run::<des::Des>(std::slice::from_raw_parts(p.cast(), 8))
            }
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_des_crypt(
    p: *const Des,
    dst: *mut u8,
    src: *const u8,
    n: i32,
    iv: *mut u8,
    dec: i32,
) {
    // SAFETY: 原样转发块数和可选的 CBC 向量。
    unsafe { des_blocks(p, Io::new(dst, src, n, iv, dec)) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_des_mac(p: *const Des, dst: *mut u8, src: *const u8, n: i32) {
    let mut iv = [0u8; 8];
    let mut io = Io::new(dst, src, n, iv.as_mut_ptr(), 0);
    io.mac = true;
    // SAFETY: 使用栈上全零向量，只输出最后的八个字节。
    unsafe { des_blocks(p, io) }
}
#[derive(Default)]
struct Ctr {
    counter: [u8; 16],
    key: [u8; 16],
    stream: [u8; 16],
    offset: usize,
}
allocator!(av_aes_ctr_alloc, Ctr);
#[unsafe(no_mangle)]
unsafe extern "C" fn av_aes_ctr_free(p: *mut Ctr) {
    // SAFETY: 独占状态由同一分配器释放。
    unsafe {
        if !p.is_null() {
            ptr::write_bytes(p, 0, 1);
            av_free(p.cast())
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_aes_ctr_init(p: *mut Ctr, key: *const u8) -> i32 {
    if p.is_null() || key.is_null() {
        return -22;
    }
    // SAFETY: CTR 的密钥长度固定为 16 字节。
    unsafe {
        p.write(Ctr {
            key: key.cast::<[u8; 16]>().read(),
            ..Ctr::default()
        })
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_aes_ctr_get_iv(p: *const Ctr) -> *const u8 {
    // SAFETY: 返回随上下文存活的计数器数组地址。
    unsafe { p.as_ref().map_or(ptr::null(), |c| c.counter.as_ptr()) }
}
unsafe fn set_iv(p: *mut Ctr, src: *const u8, n: usize) {
    if p.is_null() || src.is_null() {
        return;
    }
    let mut counter = [0; 16];
    // SAFETY: n 固定为 8 或 16，先复制以允许使用上下文本身的计数器。
    unsafe {
        ptr::copy_nonoverlapping(src, counter.as_mut_ptr(), n);
        (*p).counter = counter;
        (*p).offset = 0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_aes_ctr_set_iv(p: *mut Ctr, src: *const u8) {
    // SAFETY: 八字节前缀形式，后八字节清零。
    unsafe { set_iv(p, src, 8) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_aes_ctr_set_full_iv(p: *mut Ctr, src: *const u8) {
    // SAFETY: 完整的十六字节计数器。
    unsafe { set_iv(p, src, 16) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_aes_ctr_set_random_iv(p: *mut Ctr) {
    let mut iv = [0; 8];
    if getrandom::fill(&mut iv).is_ok() {
        // SAFETY: 栈上随机前缀在调用内复制。
        unsafe { set_iv(p, iv.as_ptr(), 8) }
    }
}
fn bump(v: &mut [u8]) {
    for b in v.iter_mut().rev() {
        *b = b.wrapping_add(1);
        if *b != 0 {
            break;
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_aes_ctr_increment_iv(p: *mut Ctr) {
    // SAFETY: 对独占上下文的前半段计数，后半段重置。
    unsafe {
        if let Some(c) = p.as_mut() {
            bump(&mut c.counter[..8]);
            c.counter[8..].fill(0);
            c.offset = 0
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_aes_ctr_crypt(p: *mut Ctr, dst: *mut u8, src: *const u8, n: i32) {
    if dst.is_null() || src.is_null() || n <= 0 {
        return;
    }
    // SAFETY: 每轮仅读写输入输出对应的一个字节，支持分段和原位处理。
    unsafe {
        if let Some(c) = p.as_mut() {
            let aes = aes::Aes128::new((&c.key).into());
            for i in 0..n as usize {
                if c.offset == 0 {
                    c.stream = c.counter;
                    aes.encrypt_block((&mut c.stream).into());
                    bump(&mut c.counter[8..]);
                }
                *dst.add(i) = *src.add(i) ^ c.stream[c.offset];
                c.offset = (c.offset + 1) % 16;
            }
        }
    }
}

#[repr(C)]
struct Rc4 {
    state: [u8; 256],
    x: i32,
    y: i32,
}
allocator!(av_rc4_alloc, Rc4);
#[unsafe(no_mangle)]
unsafe extern "C" fn av_rc4_init(p: *mut Rc4, key: *const u8, bits: i32, _dec: i32) -> i32 {
    if p.is_null() || key.is_null() || bits < 8 || bits % 8 != 0 {
        return -22;
    }
    let mut state = std::array::from_fn(|i| i as u8);
    let mut y = 0u8;
    // SAFETY: 非空密钥按字节循环读取，整个状态一次初始化。
    unsafe {
        for i in 0..256 {
            y = y
                .wrapping_add(state[i])
                .wrapping_add(*key.add(i % (bits as usize / 8)));
            state.swap(i, y as usize)
        }
        p.write(Rc4 {
            state,
            x: 1,
            y: state[1] as i32,
        });
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_rc4_crypt(
    p: *mut Rc4,
    dst: *mut u8,
    src: *const u8,
    n: i32,
    _iv: *mut u8,
    _dec: i32,
) {
    if dst.is_null() {
        return;
    }
    // SAFETY: 输出至少有 n 字节，空输入表示输出密钥流。
    unsafe {
        if let Some(c) = p.as_mut() {
            let (mut x, mut y) = (c.x as u8, c.y as u8);
            for i in 0..n.max(0) as usize {
                let sum = c.state[x as usize].wrapping_add(c.state[y as usize]);
                c.state.swap(x as usize, y as usize);
                *dst.add(i) = c.state[sum as usize] ^ if src.is_null() { 0 } else { *src.add(i) };
                x = x.wrapping_add(1);
                y = y.wrapping_add(c.state[x as usize]);
            }
            c.x = x as i32;
            c.y = y as i32;
        }
    }
}

fn word(data: &[u8], le: bool) -> u32 {
    let b = [data[0], data[1], data[2], data[3]];
    if le {
        u32::from_le_bytes(b)
    } else {
        u32::from_be_bytes(b)
    }
}
fn encode(block: &mut [u8], le: bool, l: u32, r: u32) {
    let bytes = |x: u32| if le { x.to_le_bytes() } else { x.to_be_bytes() };
    block[..4].copy_from_slice(&bytes(l));
    block[4..].copy_from_slice(&bytes(r));
}
#[repr(C)]
struct Tea {
    key: [u32; 16],
    rounds: i32,
}
allocator!(av_tea_alloc, Tea);
allocator!(av_xtea_alloc, [u32; 16]);
#[unsafe(no_mangle)]
static av_tea_size: i32 = size_of::<Tea>() as i32;
unsafe fn tea_key(dst: *mut u32, key: *const u8, le: bool) {
    if key.is_null() || dst.is_null() {
        return;
    }
    // SAFETY: 密钥固定为 16 字节，目标的前四个字保存有效部分。
    unsafe {
        let b = std::slice::from_raw_parts(key, 16);
        let words: [u32; 4] = std::array::from_fn(|i| word(&b[4 * i..], le));
        ptr::copy_nonoverlapping(words.as_ptr(), dst, 4)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_tea_init(p: *mut Tea, key: *const u8, rounds: i32) {
    // SAFETY: 原结构包含 16 个字，轮数位于其后。
    unsafe {
        if !p.is_null() {
            tea_key(p.cast(), key, false);
            (*p).rounds = rounds;
        }
    }
}
unsafe fn tea(p: *const u32, io: Io, le: bool, rounds: Option<i32>) {
    if p.is_null() {
        return;
    }
    // SAFETY: 初始化入口已写入四个字，块回调固定接收八个字节。
    unsafe {
        let k = p.cast::<[u32; 4]>().read();
        let n = rounds.map_or(32, |r| r.max(0) as u32 / 2);
        const DELTA: u32 = 0x9e3779b9;
        io.blocks(8, |b, dec| {
            let (mut l, mut r) = (word(b, le), word(&b[4..], le));
            let step = |x: u32, s: u32, hi: bool| {
                if rounds.is_some() {
                    let i = if hi { 2 } else { 0 };
                    (x << 4).wrapping_add(k[i])
                        ^ x.wrapping_add(s)
                        ^ (x >> 5).wrapping_add(k[i + 1])
                } else {
                    let i = (if hi { s >> 11 } else { s }) as usize & 3;
                    ((x << 4) ^ (x >> 5)).wrapping_add(x) ^ s.wrapping_add(k[i])
                }
            };
            for j in 0..n {
                let s = DELTA.wrapping_mul(if dec { n - j } else { j + 1 });
                let prev = if rounds.is_some() {
                    s
                } else {
                    s.wrapping_sub(DELTA)
                };
                if dec {
                    r = r.wrapping_sub(step(l, s, true));
                    l = l.wrapping_sub(step(r, prev, false))
                } else {
                    l = l.wrapping_add(step(r, prev, false));
                    r = r.wrapping_add(step(l, s, true))
                }
            }
            encode(b, le, l, r)
        })
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_tea_crypt(
    p: *const Tea,
    dst: *mut u8,
    src: *const u8,
    n: i32,
    iv: *mut u8,
    dec: i32,
) {
    // SAFETY: 只读取初始化过的四个密钥字和轮数。
    unsafe {
        if !p.is_null() {
            tea(
                p.cast(),
                Io::new(dst, src, n, iv, dec),
                false,
                Some((*p).rounds),
            )
        }
    }
}
macro_rules! xtea {
    ($init:ident,$crypt:ident,$le:literal) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $init(p: *mut u32, key: *const u8) {
            // SAFETY: 使用接口指定的端序复制十六字节密钥。
            unsafe { tea_key(p, key, $le) }
        }
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $crypt(
            p: *const u32,
            dst: *mut u8,
            src: *const u8,
            n: i32,
            iv: *mut u8,
            dec: i32,
        ) {
            // SAFETY: 调用者按块传递数据，XTEA 固定使用 32 个周期。
            unsafe { tea(p, Io::new(dst, src, n, iv, dec), $le, None) }
        }
    };
}
xtea!(av_xtea_init, av_xtea_crypt, false);
xtea!(av_xtea_le_init, av_xtea_le_crypt, true);

type Blowfish = [u32; 1042];
allocator!(av_blowfish_alloc, Blowfish);
fn bf(t: &Blowfish, mut l: u32, mut r: u32, dec: bool) -> (u32, u32) {
    let key = |i: usize| t[if dec { 17 - i } else { i }];
    l ^= key(0);
    for i in 1..=16 {
        let [a, b, c, d] = l.to_be_bytes();
        r ^= (t[18 + a as usize].wrapping_add(t[274 + b as usize]) ^ t[530 + c as usize])
            .wrapping_add(t[786 + d as usize])
            ^ key(i);
        std::mem::swap(&mut l, &mut r);
    }
    (r ^ key(17), l)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_blowfish_init(p: *mut Blowfish, key: *const u8, len: i32) {
    if p.is_null() || key.is_null() || len <= 0 {
        return;
    }
    let mut t = pi::PI;
    // SAFETY: 前 18 个字为 P 数组，之后是四个连续的 256 字 S 盒。
    unsafe {
        for (i, x) in t[..18].iter_mut().enumerate() {
            let b = std::array::from_fn(|j| *key.add((i * 4 + j) % len as usize));
            *x ^= u32::from_be_bytes(b)
        }
        let mut pair = (0, 0);
        for i in (0..1042).step_by(2) {
            pair = bf(&t, pair.0, pair.1, false);
            t[i] = pair.0;
            t[i + 1] = pair.1
        }
        p.write(t)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_blowfish_crypt_ecb(p: *const Blowfish, l: *mut u32, r: *mut u32, dec: i32) {
    if l.is_null() || r.is_null() {
        return;
    }
    // SAFETY: 左右字均可读写，原位更新。
    unsafe {
        if let Some(t) = p.as_ref() {
            (*l, *r) = bf(t, *l, *r, dec != 0)
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_blowfish_crypt(
    p: *const Blowfish,
    dst: *mut u8,
    src: *const u8,
    n: i32,
    iv: *mut u8,
    dec: i32,
) {
    // SAFETY: 按大端读取并写回每个八字节块。
    unsafe {
        if let Some(t) = p.as_ref() {
            Io::new(dst, src, n, iv, dec).blocks(8, |b, decrypt| {
                let (l, r) = bf(t, word(b, false), word(&b[4..], false), decrypt);
                encode(b, false, l, r)
            })
        }
    }
}

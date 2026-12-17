//! 文件校验与摘要接口。所有状态只占固定空间，不缓存整段媒体。
use crate::avutil::{av_free, av_mallocz};
use sha2::Digest;
use std::{
    ffi::{CStr, c_char},
    ptr::{self, null_mut},
    sync::OnceLock,
};

unsafe fn bytes<'a>(p: *const u8, n: usize) -> &'a [u8] {
    if p.is_null() || n == 0 || n > isize::MAX as usize {
        return &[];
    }
    // SAFETY: 上层保证源区在当前调用期间至少有 n 个可读字节。
    unsafe { std::slice::from_raw_parts(p, n) }
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
pub(crate) fn base64(src: &[u8], out: &mut [u8]) {
    for (input, block) in src.chunks(3).zip(out.as_chunks_mut::<4>().0) {
        let x = u32::from_be_bytes([
            0,
            input[0],
            input.get(1).copied().unwrap_or(0),
            input.get(2).copied().unwrap_or(0),
        ]);
        for (i, b) in block.iter_mut().enumerate() {
            *b = if i > input.len() {
                b'='
            } else {
                ALPHABET[(x as usize >> (18 - i * 6)) & 63]
            };
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_base64_encode(
    out: *mut c_char,
    size: i32,
    input: *const u8,
    len: i32,
) -> *mut c_char {
    if len < 0
        || len as u32 >= u32::MAX / 4
        || size < 1
        || out.is_null()
        || input.is_null() && len != 0
    {
        return null_mut();
    }
    let n = (len as usize).div_ceil(3) * 4;
    if size as usize <= n {
        return null_mut();
    }
    // SAFETY: 调用者的输入输出不重叠，已核对编码结果和终止符的总长度。
    unsafe {
        base64(
            bytes(input, len as usize),
            std::slice::from_raw_parts_mut(out.cast(), n),
        );
        *out.add(n) = 0;
    }
    out
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_base64_decode(out: *mut u8, input: *const u8, size: i32) -> i32 {
    if input.is_null() || size < 0 {
        return -22;
    }
    let (mut acc, mut bits, mut count) = (0u32, 0, 0);
    let mut p = input;
    // SAFETY: 逐字节读取零结尾的输入，支持原地解码以及只校验不写入。
    unsafe {
        loop {
            let v = match *p {
                0 | b'=' => break,
                b'A'..=b'Z' => *p - b'A',
                b'a'..=b'z' => *p - b'a' + 26,
                b'0'..=b'9' => *p - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return -1094995529,
            };
            p = p.add(1);
            acc = acc << 6 | v as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                if !out.is_null() && count < size {
                    *out.add(count as usize) = (acc >> bits) as u8;
                    count += 1
                }
            }
        }
    }
    count
}
fn crc_table(dst: &mut [u32], le: bool, bits: u32, poly: u32) {
    for (i, c) in dst.iter_mut().take(256).enumerate() {
        let mut x = i as u32;
        if !le {
            x <<= 24
        }
        for _ in 0..8 {
            x = if le {
                x >> 1 ^ (poly & 0u32.wrapping_sub(x & 1))
            } else {
                x << 1 ^ ((poly << (32 - bits)) & 0u32.wrapping_sub(x >> 31))
            }
        }
        *c = if le { x } else { x.swap_bytes() };
    }
    dst[256] = 1;
    if dst.len() == 1024 {
        for i in 256..1024 {
            let x = dst[i - 256];
            dst[i] = x >> 8 ^ dst[(x & 255) as usize];
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_crc_init(dst: *mut u32, le: i32, bits: u32, poly: u32, size: i32) -> i32 {
    if dst.is_null()
        || !matches!(size, 1028 | 4096)
        || !(8..=32).contains(&bits)
        || poly as u64 >= 1u64 << bits
    {
        return -22;
    }
    // SAFETY: 原接口以字节表示表长，仅允许 257 或 1024 个表项。
    unsafe {
        crc_table(
            std::slice::from_raw_parts_mut(dst, size as usize / 4),
            le != 0,
            bits,
            poly,
        )
    }
    0
}
fn table(id: usize) -> Option<&'static [u32; 1024]> {
    static TABLES: [OnceLock<[u32; 1024]>; 8] = [const { OnceLock::new() }; 8];
    let &(le, bits, poly) = [
        (false, 8, 7),
        (false, 16, 0x8005),
        (false, 16, 0x1021),
        (false, 32, 0x04c11db7),
        (true, 32, 0xedb88320),
        (true, 16, 0xa001),
        (false, 24, 0x864cfb),
        (false, 8, 0x1d),
    ]
    .get(id)?;
    Some(TABLES[id].get_or_init(|| {
        let mut t = [0; 1024];
        crc_table(&mut t, le, bits, poly);
        t
    }))
}
#[unsafe(no_mangle)]
extern "C" fn av_crc_get_table(id: i32) -> *const u32 {
    table(id as usize).map_or(ptr::null(), |t| t.as_ptr())
}
fn crc(tab: &[u32], mut v: u32, src: &[u8]) -> u32 {
    for &b in src {
        v = tab[(b ^ (v as u8)) as usize] ^ v >> 8
    }
    v
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_crc(tab: *const u32, v: u32, p: *const u8, n: usize) -> u32 {
    if tab.is_null() {
        return v;
    }
    // SAFETY: 只读取两种表长都有的前 256 项。
    unsafe { crc(std::slice::from_raw_parts(tab, 256), v, bytes(p, n)) }
}
fn adler(v: u32, data: &[u8]) -> u32 {
    let (mut a, mut b) = (v & 65535, v >> 16);
    for chunk in data.chunks(5552) {
        for &x in chunk {
            a += x as u32;
            b += a
        }
        a %= 65521;
        b %= 65521;
    }
    a | b << 16
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_adler32_update(v: u32, data: *const u8, n: usize) -> u32 {
    // SAFETY: 输入仅在本次更新期间借用。
    unsafe { adler(v, bytes(data, n)) }
}

#[derive(Clone, Default)]
struct Murmur {
    a: u64,
    b: u64,
    total: u64,
    buf: [u8; 16],
}
impl Murmur {
    fn seeded(seed: u64) -> Self {
        Self {
            a: seed,
            b: seed,
            ..Self::default()
        }
    }
    fn new() -> Self {
        Self::seeded(0x725acc55daddca55)
    }
    fn mix(&self) -> (u64, u64) {
        const C1: u64 = 0x87c37b91114253d5;
        const C2: u64 = 0x4cf5ad432745937f;
        let word = u128::from_le_bytes(self.buf);
        (
            (word as u64)
                .wrapping_mul(C1)
                .rotate_left(31)
                .wrapping_mul(C2),
            ((word >> 64) as u64)
                .wrapping_mul(C2)
                .rotate_left(33)
                .wrapping_mul(C1),
        )
    }
    fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let offset = self.total as usize % 16;
            let n = (16 - offset).min(data.len());
            self.buf[offset..offset + n].copy_from_slice(&data[..n]);
            data = &data[n..];
            self.total = self.total.wrapping_add(n as u64);
            if offset + n == 16 {
                let (x, y) = self.mix();
                self.a = (self.a ^ x)
                    .rotate_left(27)
                    .wrapping_add(self.b)
                    .wrapping_mul(5)
                    .wrapping_add(0x52dce729);
                self.b = (self.b ^ y)
                    .rotate_left(31)
                    .wrapping_add(self.a)
                    .wrapping_mul(5)
                    .wrapping_add(0x38495ab5);
                self.buf = [0; 16];
            }
        }
    }
    fn finalize(self) -> [u8; 16] {
        fn end(x: u64) -> u64 {
            let x = (x ^ x >> 33).wrapping_mul(0xff51afd7ed558ccd);
            let x = (x ^ x >> 33).wrapping_mul(0xc4ceb9fe1a85ec53);
            x ^ x >> 33
        }
        let (x, y) = self.mix();
        let b = self.b ^ y ^ self.total;
        let a = (self.a ^ x ^ self.total).wrapping_add(b);
        let b = end(b.wrapping_add(a));
        let a = end(a).wrapping_add(b);
        ((a as u128) | ((b.wrapping_add(a) as u128) << 64)).to_le_bytes()
    }
}

macro_rules! digests{
    ($($tag:ident:$ty:ty,$id:literal,$name:expr,$len:literal);+ $(;)?)=>{
        #[derive(Clone)]
        enum State{$($tag($ty),)+Crc(u32),Adler(u32)}
        const ALGS:[(&CStr,usize);15]=[$(($name,$len),)+(c"CRC32",4),(c"adler32",4)];
        impl State{
            fn new(id:usize)->Self{match id{$($id=>Self::$tag(<$ty>::new()),)+13=>Self::Crc(!0),_=>Self::Adler(1)}}
            fn id(&self)->usize{match self{$(Self::$tag(_)=>$id,)+Self::Crc(_)=>13,Self::Adler(_)=>14}}
            fn update(&mut self,input:&[u8]){
                match self{$(Self::$tag(v)=>v.update(input),)+Self::Crc(v)=>if let Some(t)=table(4){*v=crc(t,*v,input)},Self::Adler(v)=>*v=adler(*v,input)}
            }
            fn finish(&self)->[u8;64]{
                let mut out=[0;64];match self{
                    $(Self::$tag(v)=>out[..$len].copy_from_slice(&v.clone().finalize()),)+
                    Self::Crc(v)=>out[..4].copy_from_slice(&(!v).to_be_bytes()),
                    Self::Adler(v)=>out[..4].copy_from_slice(&v.to_be_bytes())
                }out
            }
        }
    }
}
digests! {
    Md5:md5::Md5,0,c"MD5",16;Murmur:Murmur,1,c"murmur3",16;
    R128:ripemd::Ripemd128,2,c"RIPEMD128",16;R160:ripemd::Ripemd160,3,c"RIPEMD160",20;
    R256:ripemd::Ripemd256,4,c"RIPEMD256",32;R320:ripemd::Ripemd320,5,c"RIPEMD320",40;
    S1:sha1::Sha1,6,c"SHA160",20;S224:sha2::Sha224,7,c"SHA224",28;S256:sha2::Sha256,8,c"SHA256",32;
    T224:sha2::Sha512_224,9,c"SHA512/224",28;T256:sha2::Sha512_256,10,c"SHA512/256",32;
    S384:sha2::Sha384,11,c"SHA384",48;S512:sha2::Sha512,12,c"SHA512",64;
}
const _: () = assert!(!std::mem::needs_drop::<State>());
fn allocate<T>(v: T) -> *mut T {
    let p = av_mallocz(size_of::<T>()).cast::<T>();
    // SAFETY: 分配器提供 64 字节对齐，状态不含额外的堆指针。
    unsafe {
        if !p.is_null() {
            p.write(v)
        }
    }
    p
}
#[unsafe(no_mangle)]
extern "C" fn av_hash_names(i: i32) -> *const c_char {
    ALGS.get(i as usize).map_or(ptr::null(), |a| a.0.as_ptr())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hash_alloc(slot: *mut *mut State, name: *const c_char) -> i32 {
    if slot.is_null() || name.is_null() {
        return -22;
    }
    // SAFETY: 比较零结尾的名称，失败时清空输出指针。
    unsafe {
        *slot = null_mut();
        let name = CStr::from_ptr(name).to_bytes();
        let Some(i) = ALGS
            .iter()
            .position(|a| a.0.to_bytes().eq_ignore_ascii_case(name))
        else {
            return -22;
        };
        *slot = allocate(State::new(i));
        if (*slot).is_null() { -12 } else { 0 }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hash_freep(slot: *mut *mut State) {
    // SAFETY: 状态独占且无需析构，只释放一次。
    unsafe {
        if !slot.is_null() {
            av_free(slot.replace(null_mut()).cast())
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hash_init(p: *mut State) {
    // SAFETY: 仅在分配的摘要状态上重新初始化。
    unsafe {
        if let Some(s) = p.as_mut() {
            *s = State::new(s.id())
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hash_get_name(p: *const State) -> *const c_char {
    // SAFETY: 状态标签来自分配函数。
    unsafe { p.as_ref().map_or(ptr::null(), |s| ALGS[s.id()].0.as_ptr()) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hash_get_size(p: *const State) -> i32 {
    // SAFETY: 状态标签来自分配函数。
    unsafe { p.as_ref().map_or(0, |s| ALGS[s.id()].1 as i32) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hash_update(p: *mut State, input: *const u8, len: usize) {
    // SAFETY: 输入与独占状态分离，更新时不保留上层指针。
    unsafe {
        if let Some(s) = p.as_mut() {
            s.update(bytes(input, len))
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hash_final_bin(p: *mut State, dst: *mut u8, size: i32) {
    if dst.is_null() || size <= 0 {
        return;
    }
    // SAFETY: 只写入调用者提供的大小，超出摘要的部分补零。
    unsafe {
        if let Some(s) = p.as_ref() {
            let n = (size as usize).min(ALGS[s.id()].1);
            let d = s.finish();
            ptr::copy_nonoverlapping(d.as_ptr(), dst, n);
            ptr::write_bytes(dst.add(n), 0, size as usize - n);
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hash_final(p: *mut State, dst: *mut u8) {
    // SAFETY: 调用方保证 dst 长度达到算法的摘要大小。
    unsafe { av_hash_final_bin(p, dst, av_hash_get_size(p)) }
}
unsafe fn text(p: *mut State, dst: *mut u8, size: i32, b64: bool) {
    if dst.is_null() || size < 1 {
        return;
    }
    // SAFETY: 固定栈数组容纳最长 64 字节摘要的十六进制文本。
    unsafe {
        if let Some(s) = p.as_ref() {
            let d = s.finish();
            let n = ALGS[s.id()].1;
            let mut out = [0; 128];
            let len = if b64 {
                base64(&d[..n], &mut out);
                n.div_ceil(3) * 4
            } else {
                let hex = b"0123456789abcdef";
                for (i, &v) in d[..n].iter().enumerate() {
                    out[2 * i] = hex[(v >> 4) as usize];
                    out[2 * i + 1] = hex[(v & 15) as usize];
                }
                n * 2
            }
            .min(size as usize - 1);
            ptr::copy_nonoverlapping(out.as_ptr(), dst, len);
            *dst.add(len) = 0;
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hash_final_hex(p: *mut State, dst: *mut u8, size: i32) {
    // SAFETY: 转交已知容量的目标缓冲区。
    unsafe { text(p, dst, size, false) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hash_final_b64(p: *mut State, dst: *mut u8, size: i32) {
    // SAFETY: 转交已知容量的目标缓冲区。
    unsafe { text(p, dst, size, true) }
}
macro_rules! family {
    ($alloc:ident,$update:ident,$end:ident,$base:literal) => {
        #[unsafe(no_mangle)]
        extern "C" fn $alloc() -> *mut State {
            allocate(State::new($base))
        }
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $update(p: *mut State, input: *const u8, len: usize) {
            // SAFETY: 各摘要族使用相同的内部状态布局。
            unsafe { av_hash_update(p, input, len) }
        }
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $end(p: *mut State, dst: *mut u8) {
            // SAFETY: 调用者为指定算法提供足够的输出空间。
            unsafe { av_hash_final(p, dst) }
        }
    };
}
macro_rules! sized_family {
    ($size:ident,$init:ident,$alloc:ident,$update:ident,$end:ident,$base:literal,$last:literal) => {
        family!($alloc, $update, $end, $base);
        #[unsafe(no_mangle)]
        static $size: i32 = size_of::<State>() as i32;
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $init(p: *mut State, bits: i32) -> i32 {
            if p.is_null() {
                return -22;
            }
            let Some(id) = ($base..=$last).find(|&id| ALGS[id].1 as i32 * 8 == bits) else {
                return -22;
            };
            // SAFETY: 对按导出大小分配的未初始化状态只写不读。
            unsafe { p.write(State::new(id)) }
            0
        }
    };
}
sized_family!(
    av_sha_size,
    av_sha_init,
    av_sha_alloc,
    av_sha_update,
    av_sha_final,
    6,
    8
);
sized_family!(
    av_sha512_size,
    av_sha512_init,
    av_sha512_alloc,
    av_sha512_update,
    av_sha512_final,
    9,
    12
);
sized_family!(
    av_ripemd_size,
    av_ripemd_init,
    av_ripemd_alloc,
    av_ripemd_update,
    av_ripemd_final,
    2,
    5
);
family!(av_md5_alloc, av_md5_update, av_md5_final, 0);
family!(av_murmur3_alloc, av_murmur3_update, av_murmur3_final, 1);
#[unsafe(no_mangle)]
static av_md5_size: i32 = size_of::<State>() as i32;
#[unsafe(no_mangle)]
unsafe extern "C" fn av_md5_init(p: *mut State) {
    // SAFETY: 状态大小由 av_md5_size 给出。
    unsafe {
        if !p.is_null() {
            p.write(State::new(0))
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_murmur3_init_seeded(p: *mut State, seed: u64) {
    // SAFETY: 调用者持有独占的摘要状态。
    unsafe {
        if !p.is_null() {
            p.write(State::Murmur(Murmur::seeded(seed)))
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_murmur3_init(p: *mut State) {
    // SAFETY: 初始化标准种子。
    unsafe {
        if !p.is_null() {
            p.write(State::new(1))
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_md5_sum(dst: *mut u8, input: *const u8, len: usize) {
    // SAFETY: 先计算完整摘要再写回，允许输入输出重叠。
    unsafe {
        if !dst.is_null() {
            let d = md5::Md5::digest(bytes(input, len));
            ptr::copy_nonoverlapping(d.as_ptr(), dst, 16)
        }
    }
}

struct Hmac {
    inner: State,
    outer: State,
}
#[unsafe(no_mangle)]
extern "C" fn av_hmac_alloc(kind: i32) -> *mut Hmac {
    let Some(&id) = [0, 6, 7, 8, 11, 12].get(kind as usize) else {
        return null_mut();
    };
    allocate(Hmac {
        inner: State::new(id),
        outer: State::new(id),
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hmac_free(ctx: *mut Hmac) {
    // SAFETY: 清空独占状态再交还原分配器。
    unsafe {
        if !ctx.is_null() {
            ptr::write_bytes(ctx, 0, 1);
            av_free(ctx.cast())
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hmac_init(p: *mut Hmac, key: *const u8, len: u32) {
    // SAFETY: 密钥只借用到初始化完成，内部保留摘要状态。
    let Some(c) = (unsafe { p.as_mut() }) else {
        return;
    };
    // SAFETY: 调用者提供 len 字节密钥。
    let key = unsafe { bytes(key, len as usize) };
    let id = c.inner.id();
    let block = if id >= 11 { 128 } else { 64 };
    let mut pad = [0u8; 128];
    if key.len() > block {
        let mut s = State::new(id);
        s.update(key);
        pad[..64].copy_from_slice(&s.finish())
    } else {
        pad[..key.len()].copy_from_slice(key)
    }
    c.inner = State::new(id);
    c.outer = State::new(id);
    for b in &mut pad[..block] {
        *b ^= 0x36
    }
    c.inner.update(&pad[..block]);
    for b in &mut pad[..block] {
        *b ^= 0x36 ^ 0x5c
    }
    c.outer.update(&pad[..block]);
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hmac_update(p: *mut Hmac, input: *const u8, len: u32) {
    // SAFETY: 上层独占上下文并提供指定长度的数据。
    unsafe {
        if let Some(c) = p.as_mut() {
            c.inner.update(bytes(input, len as usize))
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hmac_final(p: *mut Hmac, dst: *mut u8, size: u32) -> i32 {
    // SAFETY: 检查输出容量后才写入完整结果。
    unsafe {
        let Some(c) = p.as_ref() else { return -22 };
        let n = ALGS[c.inner.id()].1;
        if dst.is_null() || (size as usize) < n {
            return -22;
        }
        let mut s = c.outer.clone();
        s.update(&c.inner.finish()[..n]);
        ptr::copy_nonoverlapping(s.finish().as_ptr(), dst, n);
        n as i32
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_hmac_calc(
    p: *mut Hmac,
    input: *const u8,
    len: u32,
    key: *const u8,
    klen: u32,
    dst: *mut u8,
    size: u32,
) -> i32 {
    // SAFETY: 此便捷入口与三个增量接口具有相同的缓冲区约定。
    unsafe {
        av_hmac_init(p, key, klen);
        av_hmac_update(p, input, len);
        av_hmac_final(p, dst, size)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_random_bytes(dst: *mut u8, n: usize) -> i32 {
    if n == 0 {
        return 0;
    }
    if dst.is_null() || n > isize::MAX as usize {
        return -22;
    }
    // SAFETY: 调用者提供可写的未初始化字节区，不读取其旧内容。
    let buf = unsafe { std::slice::from_raw_parts_mut(dst.cast(), n) };
    if getrandom::fill_uninit(buf).is_ok() {
        0
    } else {
        -5
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_get_random_seed() -> u32 {
    getrandom::u32().unwrap_or_else(|_| {
        use std::hash::{BuildHasher, RandomState};
        RandomState::new().hash_one(std::time::Instant::now()) as u32
    })
}
#[repr(C)]
struct Lfg {
    state: [u32; 64],
    idx: u32,
}
impl Lfg {
    fn next(&mut self) -> u32 {
        let i = self.idx as usize % 64;
        let x = self.state[(i + 40) % 64].wrapping_add(self.state[(i + 9) % 64]);
        self.state[i] = x;
        self.idx = self.idx.wrapping_add(1);
        x
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_lfg_init(p: *mut Lfg, seed: u32) {
    if p.is_null() {
        return;
    }
    let mut tmp = [0; 16];
    let mut state = [0; 64];
    for i in (8..64).step_by(4) {
        tmp[..4].copy_from_slice(&seed.to_le_bytes());
        tmp[4] = i as u8;
        tmp = md5::Md5::digest(tmp).into();
        for (word, b) in state[i..i + 4].iter_mut().zip(tmp.as_chunks::<4>().0) {
            *word = u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        }
    }
    // SAFETY: 原结构由 64 个状态字与一个下标组成。
    unsafe { p.write(Lfg { state, idx: 0 }) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_lfg_init_from_data(p: *mut Lfg, src: *const u8, n: u32) -> i32 {
    if p.is_null() || n > u32::MAX / 128 || src.is_null() && n != 0 {
        return -22;
    }
    // SAFETY: 输入在读取期间有效，长度已限制。
    let data = unsafe { bytes(src, n as usize) };
    let Some(t) = table(3) else { return -22 };
    let mut state = [0; 64];
    let mut v = 1;
    for (i, x) in state.iter_mut().enumerate() {
        v = crc(t, v, &data[i * data.len() / 64..(i + 1) * data.len() / 64]);
        *x = v
    }
    // SAFETY: 结果一次性写回，不读取未初始化状态。
    unsafe { p.write(Lfg { state, idx: 0 }) }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bmg_get(p: *mut Lfg, dst: *mut f64) {
    if dst.is_null() {
        return;
    }
    // SAFETY: 调用者独占已初始化的状态，并提供两个输出位置。
    unsafe {
        if let Some(s) = p.as_mut() {
            for _ in 0..1024 {
                let x = 2. / u32::MAX as f64 * s.next() as f64 - 1.;
                let y = 2. / u32::MAX as f64 * s.next() as f64 - 1.;
                let w = x * x + y * y;
                if w > 0. && w < 1. {
                    let z = (-2. * w.ln() / w).sqrt();
                    *dst = x * z;
                    *dst.add(1) = y * z;
                    return;
                }
            }
            // 防止全零等异常种子使服务线程永久自旋。
            *dst = 0.;
            *dst.add(1) = 0.;
        }
    }
}

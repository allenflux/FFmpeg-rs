//! 通用加密附加数据。磁盘采用大端序，公开结构中每个数组独立分配。
//! 对不可信的长度和计数先检查完整范围，再分配或链接节点。
use crate::avutil::{av_calloc, av_fast_realloc, av_free, av_mallocz};
use std::ptr::{self, null_mut};
#[repr(C)]
struct Info {
    scheme: u32,
    crypt: u32,
    skip: u32,
    key: *mut u8,
    k: u32,
    iv: *mut u8,
    v: u32,
    subs: *mut [u32; 2],
    n: u32,
}
#[repr(C)]
struct Init {
    system: *mut u8,
    s: u32,
    keys: *mut *mut u8,
    n: u32,
    k: u32,
    data: *mut u8,
    d: u32,
    next: *mut Init,
}
fn be(buf: &[u8], pos: usize) -> u32 {
    u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]])
}
fn put(dst: &mut [u8], v: u32) {
    dst[..4].copy_from_slice(&v.to_be_bytes())
}
unsafe fn copy(dst: *mut u8, src: *const u8, n: u32) {
    // SAFETY: 源、目标属于两个独立分配。零长度字段可以没有指针。
    unsafe {
        if n != 0 {
            ptr::copy_nonoverlapping(src, dst, n as usize)
        }
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_encryption_info_alloc(n: u32, k: u32, v: u32) -> *mut Info {
    let p = av_mallocz(size_of::<Info>()).cast::<Info>();
    if p.is_null() {
        return p;
    }
    // SAFETY: 所有子数组以零初始化，失败时统一回滚。
    unsafe {
        let x = &mut *p;
        x.k = k;
        x.v = v;
        x.n = n;
        x.key = av_mallocz(k as usize).cast();
        x.iv = av_mallocz(v as usize).cast();
        x.subs = av_calloc(n as usize, 8).cast();
        if x.key.is_null() || x.iv.is_null() || x.subs.is_null() && n != 0 {
            av_encryption_info_free(p);
            return null_mut();
        }
    }
    p
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_encryption_info_free(p: *mut Info) {
    // SAFETY: 子数组来自本模块的独立分配，最后释放外层。
    unsafe {
        if !p.is_null() {
            av_free((*p).key.cast());
            av_free((*p).iv.cast());
            av_free((*p).subs.cast());
            av_free(p.cast())
        }
    }
}
impl Info {
    fn complete(&self) -> bool {
        (self.n == 0 || !self.subs.is_null())
            && (self.k == 0 || !self.key.is_null())
            && (self.v == 0 || !self.iv.is_null())
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_encryption_info_clone(src: *const Info) -> *mut Info {
    // SAFETY: 目标使用与输入相同的字段长度，复制后互不引用。
    unsafe {
        let Some(s) = src.as_ref().filter(|x| x.complete()) else {
            return null_mut();
        };
        let p = av_encryption_info_alloc(s.n, s.k, s.v);
        if p.is_null() {
            return p;
        }
        let x = &mut *p;
        x.scheme = s.scheme;
        x.crypt = s.crypt;
        x.skip = s.skip;
        copy(x.key, s.key, s.k);
        copy(x.iv, s.iv, s.v);
        if s.n != 0 {
            ptr::copy_nonoverlapping(s.subs, x.subs, s.n as usize)
        }
        p
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_encryption_info_get_side_data(src: *const u8, size: usize) -> *mut Info {
    if src.is_null() || !(24..=isize::MAX as usize).contains(&size) {
        return null_mut();
    }
    // SAFETY: 读取长度后先验证完整的密钥、向量和子样本表，再复制。
    unsafe {
        let b = std::slice::from_raw_parts(src, size);
        let (k, v, n) = (be(b, 12), be(b, 16), be(b, 20));
        if 24 + k as u64 + v as u64 + 8 * n as u64 > size as u64 {
            return null_mut();
        }
        let p = av_encryption_info_alloc(n, k, v);
        if p.is_null() {
            return p;
        }
        let x = &mut *p;
        x.scheme = be(b, 0);
        x.crypt = be(b, 4);
        x.skip = be(b, 8);
        copy(x.key, src.add(24), k);
        copy(x.iv, src.add(24 + k as usize), v);
        let pos = 24 + k as usize + v as usize;
        for i in 0..n as usize {
            *x.subs.add(i) = [be(b, pos + i * 8), be(b, pos + i * 8 + 4)]
        }
        p
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_encryption_info_add_side_data(
    src: *const Info,
    size: *mut usize,
) -> *mut u8 {
    if size.is_null() {
        return null_mut();
    }
    // SAFETY: 在 64 位宽度计算大小，输出受原接口 32 位长度上限约束。
    unsafe {
        let Some(s) = src.as_ref().filter(|x| x.complete()) else {
            return null_mut();
        };
        let n = 24 + s.k as u64 + s.v as u64 + 8 * s.n as u64;
        if n > u32::MAX as u64 {
            return null_mut();
        }
        *size = n as usize;
        let p = av_mallocz(*size).cast::<u8>();
        if p.is_null() {
            return p;
        }
        let b = std::slice::from_raw_parts_mut(p, *size);
        for (i, x) in [s.scheme, s.crypt, s.skip, s.k, s.v, s.n]
            .into_iter()
            .enumerate()
        {
            put(&mut b[4 * i..], x)
        }
        copy(b.as_mut_ptr().add(24), s.key, s.k);
        copy(b.as_mut_ptr().add(24 + s.k as usize), s.iv, s.v);
        let pos = 24 + s.k as usize + s.v as usize;
        for i in 0..s.n as usize {
            let [a, c] = *s.subs.add(i);
            put(&mut b[pos + i * 8..], a);
            put(&mut b[pos + i * 8 + 4..], c)
        }
        p
    }
}
#[unsafe(no_mangle)]
extern "C" fn av_encryption_init_info_alloc(s: u32, n: u32, k: u32, d: u32) -> *mut Init {
    if n != 0 && k == 0 {
        return null_mut();
    }
    // 小密钥也会有分配头开销。先核对最低内存开销，避免异常计数导致长时间循环。
    if n as u64 * (k as u64 + 72) > crate::limits::memory_bytes() as u64 {
        return null_mut();
    }
    let p = av_mallocz(size_of::<Init>()).cast::<Init>();
    if p.is_null() {
        return p;
    }
    // SAFETY: 每完成一个密钥才增加计数，失败路径不会访问未初始化的条目。
    unsafe {
        let x = &mut *p;
        x.s = s;
        x.k = k;
        x.d = d;
        x.system = av_mallocz(s as usize).cast();
        x.data = av_mallocz(d as usize).cast();
        if k != 0 {
            x.keys = av_calloc(n as usize, size_of::<*mut u8>()).cast()
        }
        if x.system.is_null() && s != 0 || x.data.is_null() && d != 0 || n != 0 && x.keys.is_null()
        {
            av_encryption_init_info_free(p);
            return null_mut();
        }
        for i in 0..n as usize {
            let key = av_mallocz(k as usize).cast::<u8>();
            if key.is_null() {
                av_encryption_init_info_free(p);
                return null_mut();
            }
            *x.keys.add(i) = key;
            x.n += 1
        }
    }
    p
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_encryption_init_info_free(mut p: *mut Init) {
    // SAFETY: 上层交回完整链表的唯一所有权，先保存 next 再逐节点释放。
    unsafe {
        while !p.is_null() {
            let x = &*p;
            let next = x.next;
            if !x.keys.is_null() {
                for i in 0..x.n as usize {
                    av_free((*x.keys.add(i)).cast())
                }
            }
            av_free(x.keys.cast());
            av_free(x.system.cast());
            av_free(x.data.cast());
            av_free(p.cast());
            p = next
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_encryption_init_info_get_side_data(
    src: *const u8,
    size: usize,
) -> *mut Init {
    if src.is_null() || !(4..=isize::MAX as usize).contains(&size) {
        return null_mut();
    }
    let mut head = null_mut();
    let mut tail = &mut head;
    // SAFETY: 每个节点首部要有 16 字节。余量逐个检查，失败时清理整条链表。
    unsafe {
        let b = std::slice::from_raw_parts(src, size);
        let mut pos = 4;
        let count = be(b, 0) as usize;
        if count > (size - 4) / 16 {
            return null_mut();
        }
        for _ in 0..count {
            if size - pos < 16 {
                av_encryption_init_info_free(head);
                return null_mut();
            }
            let (s, n, k, d) = (be(b, pos), be(b, pos + 4), be(b, pos + 8), be(b, pos + 12));
            pos += 16;
            if s as u64 + d as u64 + n as u64 * k as u64 > (size - pos) as u64 {
                av_encryption_init_info_free(head);
                return null_mut();
            }
            let p = av_encryption_init_info_alloc(s, n, k, d);
            if p.is_null() {
                av_encryption_init_info_free(head);
                return null_mut();
            }
            let x = &mut *p;
            copy(x.system, src.add(pos), s);
            pos += s as usize;
            for i in 0..n as usize {
                copy(*x.keys.add(i), src.add(pos), k);
                pos += k as usize
            }
            copy(x.data, src.add(pos), d);
            pos += d as usize;
            *tail = p;
            tail = &mut x.next;
        }
    }
    head
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_encryption_init_info_append_side_data(
    out: *mut *mut u8,
    size: *mut usize,
    cap: *mut u32,
    info: *const Init,
) -> i32 {
    if out.is_null() || size.is_null() || cap.is_null() {
        return -22;
    }
    // SAFETY: 第一遍检查链表、所有指针和大小，扩容成功后第二遍写入，失败不改动原对象。
    unsafe {
        let mut count = 0u32;
        let mut pos = 4;
        if !(*out).is_null() {
            // add_side_data 只返回有效长度。第一次追加时调用方可把未知容量传为 0，
            // 此时仍保留已有的长度和计数，由 av_fast_realloc 重新确定容量。
            if !(4..=u32::MAX as usize).contains(&*size) || (*cap != 0 && *size > *cap as usize) {
                return -22;
            }
            count = u32::from_be((*out).cast::<u32>().read_unaligned());
            pos = *size
        }
        let mut total = pos as u64;
        let mut cur = info;
        let mut slow = info;
        let mut step = false;
        while let Some(x) = cur.as_ref() {
            if count == u32::MAX
                || x.s != 0 && x.system.is_null()
                || x.d != 0 && x.data.is_null()
                || x.n != 0 && (x.keys.is_null() || x.k == 0)
            {
                return -22;
            }
            let len = 16 + x.s as u64 + x.d as u64;
            if len > u32::MAX as u64 || x.n as u64 * x.k as u64 > u32::MAX as u64 {
                return -22;
            }
            total += len + x.n as u64 * x.k as u64;
            if total > u32::MAX as u64 {
                return -22;
            }
            for i in 0..x.n as usize {
                if (*x.keys.add(i)).is_null() {
                    return -22;
                }
            }
            count += 1;
            cur = x.next;
            if step {
                slow = (*slow).next
            }
            step = !step;
            if !cur.is_null() && cur == slow {
                return -22;
            }
        }
        let mut capacity = if (*out).is_null() { 0 } else { *cap };
        let buf = av_fast_realloc((*out).cast(), &mut capacity, total as usize).cast::<u8>();
        if buf.is_null() {
            return -12;
        }
        buf.cast::<u32>().write_unaligned(count.to_be());
        cur = info;
        while let Some(x) = cur.as_ref() {
            for v in [x.s, x.n, x.k, x.d] {
                buf.add(pos).cast::<u32>().write_unaligned(v.to_be());
                pos += 4
            }
            copy(buf.add(pos), x.system, x.s);
            pos += x.s as usize;
            for i in 0..x.n as usize {
                copy(buf.add(pos), *x.keys.add(i), x.k);
                pos += x.k as usize
            }
            copy(buf.add(pos), x.data, x.d);
            pos += x.d as usize;
            cur = x.next;
        }
        *cap = capacity;
        *size = pos;
        *out = buf
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_encryption_init_info_add_side_data(
    info: *const Init,
    size: *mut usize,
) -> *mut u8 {
    let mut buf = null_mut();
    // SAFETY: 空缓冲区作为追加操作的初始状态。
    unsafe {
        if av_encryption_init_info_append_side_data(&mut buf, size, &mut 0, info) < 0 {
            return null_mut();
        }
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_with_unknown_capacity_preserves_first_entry() {
        crate::avutil::isolated(|| {
            // SAFETY: 两节点及其数据均由本测试独占。首次追加只传入有效字节数，
            // 将结果与一次性序列化两节点的字节逐个比较，最后释放两个独立缓冲区。
            unsafe {
                let first = av_encryption_init_info_alloc(1, 1, 4, 2);
                let second = av_encryption_init_info_alloc(2, 2, 3, 1);
                assert!(!first.is_null() && !second.is_null());
                *(*first).system = 0x71;
                *(*second).data = 0x82;
                let mut size = 0;
                let mut buf = av_encryption_init_info_add_side_data(first, &mut size);
                assert!(!buf.is_null());
                (*first).next = second;
                let mut expected_size = 0;
                let expected = av_encryption_init_info_add_side_data(first, &mut expected_size);
                assert!(!expected.is_null());
                let mut capacity = 0;
                assert_eq!(
                    av_encryption_init_info_append_side_data(
                        &mut buf,
                        &mut size,
                        &mut capacity,
                        second
                    ),
                    0
                );
                assert!(capacity as usize >= size);
                assert_eq!(size, expected_size);
                assert_eq!(
                    std::slice::from_raw_parts(buf, size),
                    std::slice::from_raw_parts(expected, expected_size)
                );
                av_encryption_init_info_free(first);
                av_free(buf.cast());
                av_free(expected.cast());
            }
        });
    }

    #[test]
    fn failed_append_does_not_replace_existing_buffer() {
        crate::avutil::isolated(|| {
            // SAFETY: 缓冲区由原接口创建，分配失败后旧指针和有效内容仍归本测试所有。
            unsafe {
                let node = av_encryption_init_info_alloc(2, 0, 0, 0);
                assert!(!node.is_null());
                let mut size = 0;
                let mut buf = av_encryption_init_info_add_side_data(node, &mut size);
                assert!(!buf.is_null());
                let original = (buf, size);
                let mut capacity = 0;
                crate::avutil::av_max_alloc(1);
                assert_eq!(
                    av_encryption_init_info_append_side_data(
                        &mut buf,
                        &mut size,
                        &mut capacity,
                        node
                    ),
                    -12
                );
                assert_eq!((buf, size), original);
                assert_eq!(capacity, 0);
                assert_eq!(buf.cast::<u32>().read_unaligned().to_be(), 1);
                av_free(buf.cast());
                av_encryption_init_info_free(node);
            }
        });
    }
}

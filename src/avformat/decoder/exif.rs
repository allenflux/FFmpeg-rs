// SPDX-License-Identifier: LGPL-2.1-or-later
//! TIFF/EXIF 元数据。文件和内存中的整数宽度不同，统一在读取与写出时转成宿主表示。
//! 解析使用独立的临时目录，遇到坏偏移或资源不足时自动清理，不破坏调用方原目录。
use super::*;
use crate::dict::{Dict, av_dict_set};
use std::mem::ManuallyDrop;
include!("exif_tags.rs");

#[repr(C)]
#[derive(Default)]
struct Ifd {
    entries: *mut Entry,
    count: u32,
    size: u32,
}
#[repr(C)]
union Value {
    bytes: *mut u8,
    child: ManuallyDrop<Ifd>,
}
#[repr(C)]
struct Entry {
    id: u16,
    kind: i32,
    count: u32,
    offset: u32,
    lead: *mut u8,
    value: Value,
}
const MAX_DEPTH: usize = 3;
const IFD: i32 = 13;
const LIMIT: usize = 4096;
const fn width(kind: i32) -> usize {
    match kind {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 => 4,
        5 | 10 | 12 => 8,
        _ => 0,
    }
}
fn limit() -> usize {
    (crate::limits::memory_bytes() / 8).min(64 << 20)
}
fn capacity(kind: i32, n: u32) -> Result<usize, i32> {
    let w = width(kind);
    if w == 0 {
        return Err(EINVAL);
    }
    let bytes = n as usize * if w == 1 { 1 } else { 8 };
    if bytes > limit() {
        return Err(ENOMEM);
    }
    Ok(bytes)
}
fn name(id: u16) -> Option<&'static CStr> {
    TAGS.binary_search_by_key(&id, |p| p.0)
        .ok()
        .map(|i| TAGS[i].1)
}
#[unsafe(no_mangle)]
extern "C" fn av_exif_get_tag_name(id: u16) -> *const c_char {
    name(id).map_or(ptr::null(), CStr::as_ptr)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_exif_get_tag_id(s: *const c_char) -> i32 {
    if s.is_null() {
        return -1;
    }
    // SAFETY: 输入为调用方持有的 NUL 结尾标签名称。
    let key = unsafe { CStr::from_ptr(s) };
    TAGS.iter()
        .find(|(_, n)| *n == key)
        .map_or(-1, |p| i32::from(p.0))
}

impl Drop for Entry {
    fn drop(&mut self) {
        // SAFETY: 两种联合体成员严格由 kind 区分，目录和内容都由单一条目持有。
        unsafe {
            av_free(self.lead.cast());
            if self.kind == IFD {
                ManuallyDrop::drop(&mut self.value.child);
            } else {
                av_free(self.value.bytes.cast());
            }
        }
    }
}
impl Drop for Ifd {
    fn drop(&mut self) {
        if !self.entries.is_null() {
            // SAFETY: count 仅包括构造完成的条目，数组容量可能更大。
            unsafe {
                ptr::drop_in_place(ptr::slice_from_raw_parts_mut(
                    self.entries,
                    self.count as usize,
                ));
                av_free(self.entries.cast());
            }
        }
    }
}
impl Entry {
    fn child(&self) -> Option<&Ifd> {
        if self.kind == IFD {
            // SAFETY: 只有种类为 IFD 时联合体的活动成员才是目录。
            Some(unsafe { &self.value.child })
        } else {
            None
        }
    }
    fn bytes(&self) -> Result<&[u8], i32> {
        let n = capacity(self.kind, self.count)?;
        if n == 0 {
            return Ok(&[]);
        }
        // SAFETY: 已排除目录，原生整数、浮点和有理数均每项八字节。
        unsafe {
            let p = self.value.bytes;
            if p.is_null() {
                return Err(EINVAL);
            }
            Ok(std::slice::from_raw_parts(p, n))
        }
    }
    fn nested(id: u16, child: Ifd) -> Self {
        Self {
            id,
            kind: IFD,
            count: 1,
            offset: 0,
            lead: null_mut(),
            value: Value {
                child: ManuallyDrop::new(child),
            },
        }
    }
    fn scalar(id: u16, kind: i32, count: u32) -> Result<Self, i32> {
        let n = capacity(kind, count)?;
        let p = av_mallocz(n + 1).cast::<u8>();
        if p.is_null() {
            return Err(ENOMEM);
        }
        Ok(Self {
            id,
            kind,
            count,
            offset: 0,
            lead: null_mut(),
            value: Value { bytes: p },
        })
    }
    unsafe fn copy_from(
        id: u16,
        kind: i32,
        count: u32,
        value: *const u8,
        depth: usize,
    ) -> Result<Self, i32> {
        if value.is_null() {
            return Err(EINVAL);
        }
        // SAFETY: 调用方按类型提供内容。先复制再替换旧目录，允许使用原目录的元素作输入。
        unsafe {
            if kind == IFD {
                if depth >= MAX_DEPTH {
                    return Err(INVALID);
                }
                return Ok(Self::nested(
                    id,
                    (&*value.cast::<Ifd>()).duplicate(depth + 1)?,
                ));
            }
            let e = Self::scalar(id, kind, count)?;
            ptr::copy_nonoverlapping(value, e.value.bytes, capacity(kind, count)?);
            Ok(e)
        }
    }
    unsafe fn with_lead(mut self, lead: *const u8, offset: u32) -> Result<Self, i32> {
        if lead.is_null() != (offset == 0) {
            return Err(EINVAL);
        }
        if offset > 0 {
            let n = offset as usize;
            if n > limit() {
                return Err(ENOMEM);
            }
            self.lead = av_mallocz(n).cast();
            if self.lead.is_null() {
                return Err(ENOMEM);
            }
            // SAFETY: 调用方提供前导字节和对应大小，新缓冲区与源不重叠。
            unsafe {
                ptr::copy_nonoverlapping(lead, self.lead, n);
            }
            self.offset = offset;
        }
        Ok(self)
    }
}
impl Ifd {
    fn list(&self) -> Result<&[Entry], i32> {
        if self.count == 0 {
            return Ok(&[]);
        }
        if self.entries.is_null() || self.count > u16::MAX as u32 {
            return Err(EINVAL);
        }
        // SAFETY: C 接口传入的目录至少有 count 个已构造的条目。
        Ok(unsafe { std::slice::from_raw_parts(self.entries, self.count as usize) })
    }
    fn append(&mut self, e: Entry) -> Result<(), i32> {
        if self.count >= u16::MAX as u32 {
            return Err(EINVAL);
        }
        let min = (self.count as usize + 1) * size_of::<Entry>();
        let mut size = self.size;
        // SAFETY: 元素无自引用，容量仅在扩容成功后更新。失败时 e 由 Rust 释放。
        unsafe {
            let p =
                crate::avutil::av_fast_realloc(self.entries.cast(), &mut size, min).cast::<Entry>();
            if p.is_null() {
                return Err(ENOMEM);
            }
            p.add(self.count as usize).write(e);
            self.entries = p;
            self.size = size;
            self.count += 1;
        }
        Ok(())
    }
    fn duplicate(&self, depth: usize) -> Result<Ifd, i32> {
        let mut copy = Self::default();
        for e in self.list()? {
            // SAFETY: 从正在借用的原目录深复制，活动联合体成员由 kind 引导。
            unsafe {
                let v = match e.child() {
                    Some(child) => ptr::from_ref(child).cast(),
                    None => e.value.bytes.cast_const(),
                };
                let mut item = Entry::copy_from(e.id, e.kind, e.count, v, depth)?
                    .with_lead(e.lead, e.offset)?;
                item.count = e.count;
                copy.append(item)?;
            }
        }
        Ok(copy)
    }
    fn lookup(
        &mut self,
        id: u16,
        depth: usize,
        remove: bool,
        found: &mut *mut Entry,
    ) -> Result<i32, i32> {
        let n = self.list()?.len();
        let mut offset = 1i32;
        for i in 0..n {
            // SAFETY: 只查阅当前仍存活的条目，删除时先析构目标再搬移，末尾旧副本不再析构。
            unsafe {
                let item = self.entries.add(i);
                if (*item).id == id {
                    if !remove {
                        *found = item;
                        return Ok(offset.saturating_add(i as i32));
                    }
                    ptr::drop_in_place(item);
                    ptr::copy(item.add(1), item, n - i - 1);
                    self.count -= 1;
                    if self.count == 0 {
                        av_free(self.entries.cast());
                        self.entries = null_mut();
                        self.size = 0;
                    }
                    return Ok((n - i) as i32);
                }
                if (*item).kind == IFD {
                    let child = &mut (*item).value.child;
                    if depth > 0 {
                        let r = child.lookup(id, depth - 1, remove, found)?;
                        if r > 0 {
                            return Ok(if remove { r } else { r.saturating_add(offset) });
                        }
                    }
                    offset = offset.saturating_add(child.count as i32);
                }
            }
        }
        Ok(0)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_exif_free(p: *mut Ifd) {
    // SAFETY: 仅析构目录内容，保留调用方提供的外层结构。
    if let Some(ifd) = unsafe { p.as_mut() } {
        *ifd = Ifd::default();
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_exif_clone_ifd(p: *const Ifd) -> *mut Ifd {
    // SAFETY: 来源只读；成功时将新分配的完整目录交给调用方持有。
    unsafe {
        let Some(copy) = p.as_ref().and_then(|x| x.duplicate(0).ok()) else {
            return null_mut();
        };
        let dest = av_mallocz(size_of::<Ifd>()).cast::<Ifd>();
        if !dest.is_null() {
            dest.write(copy);
        }
        dest
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_exif_get_entry(
    _log: *mut c_void,
    p: *mut Ifd,
    id: u16,
    flags: i32,
    out: *mut *mut Entry,
) -> i32 {
    // SAFETY: 返回值借用原目录，增删条目后调用者须重新查找。
    let (Some(ifd), Some(slot)) = (unsafe { (p.as_mut(), out.as_mut()) }) else {
        return EINVAL;
    };
    ifd.lookup(id, (flags as usize & 1) * MAX_DEPTH, false, slot)
        .unwrap_or_else(|e| e)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_exif_remove_entry(
    _log: *mut c_void,
    p: *mut Ifd,
    id: u16,
    flags: i32,
) -> i32 {
    // SAFETY: 删除操作独占目录及其子目录。
    let Some(ifd) = (unsafe { p.as_mut() }) else {
        return EINVAL;
    };
    ifd.lookup(id, (flags as usize & 1) * MAX_DEPTH, true, &mut null_mut())
        .unwrap_or_else(|e| e)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_exif_set_entry(
    _log: *mut c_void,
    p: *mut Ifd,
    id: u16,
    kind: i32,
    count: u32,
    lead: *const u8,
    offset: u32,
    value: *const c_void,
) -> i32 {
    if p.is_null() {
        return EINVAL;
    }
    // SAFETY: 在独占目标前完整复制输入，复制失败不会破坏旧值或转移其所有权。
    unsafe {
        let result = Entry::copy_from(id, kind, count, value.cast(), 0)
            .and_then(|e| e.with_lead(lead, offset));
        let mut item = match result {
            Ok(e) => e,
            Err(e) => return e,
        };
        item.count = count;
        let ifd = &mut *p;
        let Ok(list) = ifd.list() else {
            return EINVAL;
        };
        if let Some(i) = list.iter().position(|e| e.id == id) {
            *ifd.entries.add(i) = item;
            0
        } else {
            ifd.append(item).err().unwrap_or(0)
        }
    }
}

fn read(data: &[u8], offset: usize, n: usize, le: bool) -> Result<u64, i32> {
    let b = data.get(offset..offset + n).ok_or(INVALID)?;
    let mut v = 0;
    for i in 0..n {
        v |= u64::from(b[if le { i } else { n - i - 1 }]) << (8 * i);
    }
    Ok(v)
}
fn put(data: &mut [u8], offset: usize, n: usize, le: bool, v: u64) {
    for i in 0..n {
        data[offset + if le { i } else { n - i - 1 }] = (v >> (8 * i)) as u8;
    }
}
struct Reader<'a> {
    data: &'a [u8],
    le: bool,
    entries: usize,
    remaining: usize,
    budget: usize,
}
impl Reader<'_> {
    fn directory(&mut self, pos: usize, depth: usize) -> Result<(Ifd, usize, usize), i32> {
        if depth > MAX_DEPTH {
            return Err(INVALID);
        }
        let n = read(self.data, pos, 2, self.le)? as usize;
        let end = pos + 2 + n * 12;
        if n > LIMIT || n > self.entries || end > self.data.len() {
            return Err(INVALID);
        }
        self.entries -= n;
        self.budget = self
            .budget
            .checked_sub(n * size_of::<Entry>())
            .ok_or(ENOMEM)?;
        let mut dir = Ifd::default();
        for i in 0..n {
            let j = pos + 2 + i * 12;
            let id = read(self.data, j, 2, self.le)? as u16;
            let kind = read(self.data, j + 2, 2, self.le)? as i32;
            if kind == 0 {
                continue;
            }
            let count = read(self.data, j + 4, 4, self.le)? as u32;
            let payload = read(self.data, j + 8, 4, self.le)? as usize;
            if kind > IFD || count >= (i32::MAX / 8) as u32 {
                return Err(INVALID);
            }
            if kind == IFD || matches!(id, 0x8769 | 0x8825 | 0xa005) {
                if payload != 0 {
                    dir.append(Entry::nested(id, self.directory(payload, depth + 1)?.0))?;
                }
                continue;
            }
            let w = width(kind);
            let len = w * count as usize;
            self.remaining = self.remaining.checked_sub(len).ok_or(INVALID)?;
            self.budget = self
                .budget
                .checked_sub(capacity(kind, count)? + 1)
                .ok_or(ENOMEM)?;
            let start = if len > 4 { payload } else { j + 8 };
            let src = self.data.get(start..start + len).ok_or(INVALID)?;
            let item = Entry::scalar(id, kind, count)?;
            // SAFETY: 本条目是尚未公开的新分配，长度按原生表示精确计算。
            let dst =
                unsafe { std::slice::from_raw_parts_mut(item.value.bytes, capacity(kind, count)?) };
            if w == 1 {
                dst.copy_from_slice(src);
            } else {
                for (k, d) in dst.as_chunks_mut::<8>().0.iter_mut().enumerate() {
                    let v = read(src, k * w, w, self.le)?;
                    let val = match kind {
                        8 => (v as i16 as i64) as u64,
                        9 => (v as i32 as i64) as u64,
                        11 => f64::from(f32::from_bits(v as u32)).to_bits(),
                        5 | 10 => {
                            d[..4].copy_from_slice(
                                &(read(src, k * w, 4, self.le)? as u32).to_ne_bytes(),
                            );
                            d[4..].copy_from_slice(
                                &(read(src, k * w + 4, 4, self.le)? as u32).to_ne_bytes(),
                            );
                            continue;
                        }
                        _ => v,
                    };
                    d.copy_from_slice(&val.to_ne_bytes());
                }
            }
            dir.append(item)?;
        }
        let next = read(self.data, end, 4, self.le).unwrap_or(0) as usize;
        Ok((dir, next, (end + 4).min(self.data.len())))
    }
}
fn parse(data: &[u8], mode: i32) -> Result<(Ifd, i32), i32> {
    let prefix = match mode {
        0..=2 => 0,
        3 => read(data, 0, 4, false)? as usize + 4,
        4 => 6,
        _ => return Err(EINVAL),
    };
    let data = data.get(prefix..).ok_or(INVALID)?;
    let (le, start) = if matches!(mode, 1 | 2) {
        (mode == 1, 0)
    } else {
        let le = match data.get(..4) {
            Some(b"II*\0") => true,
            Some(b"MM\0*") => false,
            _ => return Err(INVALID),
        };
        (le, read(data, 4, 4, le)? as usize)
    };
    let mut r = Reader {
        data,
        le,
        entries: data.len() / 12,
        remaining: data.len(),
        budget: limit(),
    };
    let (mut root, mut next, mut end) = r.directory(start, 0)?;
    let mut visited = vec![start];
    for id in (0xffed..=0xfffc).rev() {
        if next == 0 {
            break;
        }
        if visited.contains(&next) {
            return Err(INVALID);
        }
        visited.push(next);
        let (child, n, e) = r.directory(next, 1)?;
        root.append(Entry::nested(id, child))?;
        next = n;
        end = e;
    }
    if next != 0 {
        return Err(INVALID);
    }
    Ok((root, (prefix + end) as i32))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_exif_parse_buffer(
    _log: *mut c_void,
    p: *const u8,
    len: usize,
    out: *mut Ifd,
    mode: i32,
) -> i32 {
    if p.is_null() || len > i32::MAX as usize || out.is_null() {
        return EINVAL;
    }
    // SAFETY: 借用原始缓冲区仅用于复制，成功后提交独立目录。
    unsafe {
        match parse(std::slice::from_raw_parts(p, len), mode) {
            Ok((d, n)) => {
                *out = d;
                n
            }
            Err(e) => e,
        }
    }
}

struct Writer {
    le: bool,
    data: Vec<u8>,
}
impl Writer {
    fn reserve(&mut self, n: usize) -> Result<usize, i32> {
        let offset = self.data.len();
        if n > limit().saturating_sub(offset) {
            return Err(ENOMEM);
        }
        self.data.try_reserve(n).map_err(|_| ENOMEM)?;
        self.data.resize(offset + n, 0);
        Ok(offset)
    }
    fn number(&mut self, pos: usize, n: usize, value: u64) {
        put(&mut self.data, pos, n, self.le, value);
    }
    fn directory(&mut self, ifd: &Ifd, depth: usize, root: bool) -> Result<usize, i32> {
        if depth > MAX_DEPTH {
            return Err(INVALID);
        }
        let list = ifd.list()?;
        let filtered = || {
            list.iter()
                .filter(|x| !(root && x.kind == IFD && (0xffed..=0xfffc).contains(&x.id)))
        };
        let n = filtered().count();
        if n > LIMIT {
            return Err(EINVAL);
        }
        let base = self.reserve(6 + n * 12)?;
        self.number(base, 2, n as u64);
        for (i, e) in filtered().enumerate() {
            let j = base + 2 + i * 12;
            self.number(j, 2, u64::from(e.id));
            self.number(j + 2, 2, e.kind as u64);
            self.number(j + 4, 4, u64::from(e.count));
            if let Some(child) = e.child() {
                let off = self.reserve(e.offset as usize)?;
                self.number(j + 8, 4, off as u64);
                if e.offset > 0 {
                    if e.lead.is_null() {
                        return Err(EINVAL);
                    }
                    // SAFETY: 原目录的前导数据长度为 offset，输出为独立缓冲。
                    self.data[off..].copy_from_slice(unsafe {
                        std::slice::from_raw_parts(e.lead, e.offset as usize)
                    });
                }
                self.directory(child, depth + 1, false)?;
                if e.id == 0x927c {
                    self.number(j + 2, 2, 7);
                    self.number(j + 4, 4, (self.data.len() - off - e.offset as usize) as u64);
                }
                continue;
            }
            let src = e.bytes()?;
            let w = width(e.kind);
            let len = e.count as usize * w;
            let pos = if len > 4 {
                let p = self.reserve(len)?;
                self.number(j + 8, 4, p as u64);
                p
            } else {
                j + 8
            };
            if w == 1 {
                self.data[pos..pos + len].copy_from_slice(src);
            } else {
                for (k, d) in src.as_chunks::<8>().0.iter().enumerate() {
                    let p = pos + k * w;
                    if matches!(e.kind, 5 | 10) {
                        self.number(p, 4, read(d, 0, 4, cfg!(target_endian = "little"))?);
                        self.number(p + 4, 4, read(d, 4, 4, cfg!(target_endian = "little"))?);
                    } else {
                        let mut v = read(d, 0, 8, cfg!(target_endian = "little"))?;
                        if e.kind == 11 {
                            v = u64::from((f64::from_bits(v) as f32).to_bits());
                        }
                        self.number(p, w, v);
                    }
                }
            }
        }
        let link = base + 2 + n * 12;
        if depth > 0 {
            self.number(link, 4, self.data.len() as u64);
        }
        Ok(link)
    }
}
fn encode_exif(ifd: &Ifd, mode: i32) -> Result<*mut BufferRef, i32> {
    let prefix: &[u8] = match mode {
        0..=2 => b"",
        3 => &[0; 4],
        4 => b"Exif\0\0",
        _ => return Err(EINVAL),
    };
    let mut w = Writer {
        le: mode != 2,
        data: Vec::new(),
    };
    if !matches!(mode, 1 | 2) {
        w.data.extend_from_slice(b"II*\0\x08\0\0\0");
    }
    let mut link = w.directory(ifd, 0, true)?;
    for id in (0xffed..=0xfffc).rev() {
        if let Some(child) = ifd
            .list()?
            .iter()
            .find(|e| e.id == id)
            .and_then(Entry::child)
        {
            w.number(link, 4, w.data.len() as u64);
            link = w.directory(child, 0, false)?;
        }
    }
    let total = prefix.len() + w.data.len();
    let out = av_buffer_alloc(total);
    if out.is_null() {
        return Err(ENOMEM);
    }
    // SAFETY: 输出缓冲恰好容纳前缀和已编码的 TIFF 数据，交由调用者释放。
    unsafe {
        let dst = std::slice::from_raw_parts_mut((*out).data, total);
        dst[..prefix.len()].copy_from_slice(prefix);
        dst[prefix.len()..].copy_from_slice(&w.data);
    }
    Ok(out)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_exif_write(
    _log: *mut c_void,
    p: *const Ifd,
    slot: *mut *mut BufferRef,
    mode: i32,
) -> i32 {
    // SAFETY: 输入只读，原有的有效输出不能覆盖。
    let (Some(ifd), Some(out)) = (unsafe { (p.as_ref(), slot.as_mut()) }) else {
        return EINVAL;
    };
    if !out.is_null() {
        return EINVAL;
    }
    match encode_exif(ifd, mode) {
        Ok(buf) => {
            *out = buf;
            0
        }
        Err(e) => e,
    }
}

fn float_text(v: f64) -> String {
    if v == 0. || !v.is_finite() {
        return v.to_string().to_lowercase();
    }
    let exp = v.abs().log10().floor() as i32;
    if !(-4..15).contains(&exp) {
        let s = format!("{v:.14e}");
        if let Some((m, e)) = s.split_once('e') {
            return format!(
                "{}e{:+03}",
                m.trim_end_matches('0').trim_end_matches('.'),
                e.parse::<i32>().unwrap_or(exp)
            );
        }
        return s;
    }
    let s = format!("{v:.prec$}", prec = (14 - exp) as usize);
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    }
}
fn value_text(e: &Entry) -> Result<CString, i32> {
    use std::fmt::Write;
    let src = e.bytes()?;
    if e.kind == 2 {
        return CString::new(src.split(|b| *b == 0).next().unwrap_or_default())
            .map_err(|_| INVALID);
    }
    let (step, cols) = match e.kind {
        1 | 6 | 7 => (1, 16),
        3 | 4 | 8 | 9 => (8, 8),
        _ => (8, 4),
    };
    if src.len() / step > limit() / 32 {
        return Err(ENOMEM);
    }
    let mut s = String::new();
    s.try_reserve(src.len() / step * 32).map_err(|_| ENOMEM)?;
    for (i, b) in src.chunks_exact(step).enumerate() {
        if i > 0 {
            s.push_str(if i % cols == 0 { "\n" } else { ", " });
        }
        let num = read(b, 0, step, cfg!(target_endian = "little"))?;
        match e.kind {
            1 | 7 => write!(s, "{num:3}"),
            6 => write!(s, "{:3}", num as i8),
            3 | 4 => write!(s, "{:7}", num as u32),
            8 | 9 => write!(s, "{:7}", num as i32),
            5 | 10 => write!(
                s,
                "{:7}:{:<7}",
                read(b, 0, 4, cfg!(target_endian = "little"))? as i32,
                read(b, 4, 4, cfg!(target_endian = "little"))? as i32
            ),
            11 | 12 => write!(s, "{}", float_text(f64::from_bits(num))),
            _ => return Err(EINVAL),
        }
        .map_err(|_| ENOMEM)?;
    }
    CString::new(s).map_err(|_| INVALID)
}
unsafe fn dictionary(
    ifd: &Ifd,
    prefix: &str,
    dst: *mut *mut Dict,
    depth: usize,
) -> Result<(), i32> {
    if depth > MAX_DEPTH {
        return Err(INVALID);
    }
    for e in ifd.list()? {
        let key = match name(e.id) {
            Some(s) => format!("{prefix}{}", s.to_string_lossy()),
            None => format!("{prefix}0x{:04X}", e.id),
        };
        if let Some(child) = e.child() {
            // SAFETY: 各级共享同一个可写的输出字典，递归深度受限。
            unsafe {
                dictionary(child, &format!("{key}/"), dst, depth + 1)?;
            }
        } else {
            let key = CString::new(key).map_err(|_| INVALID)?;
            let val = value_text(e)?;
            // SAFETY: av_dict_set 在局部变量销毁前完成字符串复制。
            let result = unsafe { av_dict_set(dst, key.as_ptr(), val.as_ptr(), 0) };
            if result < 0 {
                return Err(result);
            }
        }
    }
    Ok(())
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_exif_ifd_to_dict(
    _log: *mut c_void,
    p: *const Ifd,
    dst: *mut *mut Dict,
) -> i32 {
    if p.is_null() || dst.is_null() {
        return EINVAL;
    }
    // SAFETY: 输入目录和输出字典必须独立有效。
    unsafe { dictionary(&*p, "", dst, 0).err().unwrap_or(0) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_exif_orientation_to_matrix(p: *mut [i32; 9], orientation: i32) -> i32 {
    let (a, b, c, d) = match orientation {
        1 => (1, 0, 0, 1),
        2 => (-1, 0, 0, 1),
        3 => (-1, 0, 0, -1),
        4 => (1, 0, 0, -1),
        5 => (0, 1, 1, 0),
        6 => (0, 1, -1, 0),
        7 => (0, -1, -1, 0),
        8 => (0, -1, 1, 0),
        _ => return EINVAL,
    };
    if p.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用方提供九个元素，二维旋转和缩放采用 16.16 定点数。
    unsafe {
        p.write([a << 16, b << 16, 0, c << 16, d << 16, 0, 0, 0, 1 << 30]);
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_exif_matrix_to_orientation(p: *const [i32; 9]) -> i32 {
    // SAFETY: 读取调用方提供的完整显示矩阵。
    let Some(m) = (unsafe { p.as_ref() }) else {
        return 0;
    };
    let (a, b, c, d) = (
        f64::from(m[0]),
        f64::from(m[1]),
        f64::from(m[3]),
        f64::from(m[4]),
    );
    let angle = -(b / b.hypot(d)).atan2(a / a.hypot(c)).to_degrees();
    if !angle.is_finite() {
        return 0;
    }
    let flip = i64::from(m[0]) * i64::from(m[4]) < i64::from(m[1]) * i64::from(m[3]);
    let i = ((angle + 0.5) as i32).rem_euclid(360) as usize / 90;
    [[1, 8, 3, 6], [4, 7, 2, 5]][usize::from(flip)][i]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cycles_and_forged_tiff_sizes_are_rejected() {
        crate::avutil::isolated(|| {
            // 目录含一个子目录项，指向同一目录。预算和深度检查必须在下一次分配前生效。
            let mut data = *b"II*\0\x08\0\0\0\x01\0\x69\x87\x0d\0\x01\0\0\0\x08\0\0\0\0\0\0\0";
            assert!(matches!(parse(&data, 0), Err(INVALID)));
            data[10..14].copy_from_slice(&[0, 1, 4, 0]);
            data[14..18].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(matches!(parse(&data, 0), Err(INVALID)));
            data[14..18].copy_from_slice(&1u32.to_le_bytes());
            data[22..26].copy_from_slice(&8u32.to_le_bytes());
            assert!(matches!(parse(&data, 0), Err(INVALID)));
        });
    }
    #[test]
    fn allocation_failure_keeps_old_entry() {
        crate::avutil::isolated(|| {
            let mut ifd = Ifd::default();
            let old = 8u64;
            let next = 4u64;
            // SAFETY: 目录为本测试独占，传入值按 AV_TIFF_SHORT 的内存约定使用 u64。
            unsafe {
                assert_eq!(
                    av_exif_set_entry(
                        null_mut(),
                        &mut ifd,
                        0x112,
                        3,
                        1,
                        ptr::null(),
                        0,
                        ptr::from_ref(&old).cast()
                    ),
                    0
                );
                crate::avutil::av_max_alloc(1);
                assert_eq!(
                    av_exif_set_entry(
                        null_mut(),
                        &mut ifd,
                        0x112,
                        3,
                        1,
                        ptr::null(),
                        0,
                        ptr::from_ref(&next).cast()
                    ),
                    ENOMEM
                );
                assert_eq!(ifd.count, 1);
                assert_eq!(ifd.list().unwrap()[0].bytes().unwrap(), old.to_ne_bytes());
            }
        });
    }
}

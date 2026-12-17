// SPDX-License-Identifier: LGPL-2.1-or-later
//! 压缩包过滤。只登记能真正处理的过滤器。一次缓存一个输入包，输出阶段才做格式转换。
//! 这些过滤器均为一进一出，串联时共用一个包，不随链长累积排队的媒体数据。
mod graph;
use super::*;

const AAC: i32 = 86018;
const NOT_FOUND: i32 = -i32::from_le_bytes(*b"\xf8BSF");
const NEW_EXTRA: i32 = 1;
const MAX_CHAIN: usize = 32;
const START: &[u8] = &[0, 0, 0, 1];

#[repr(C)]
struct Filter {
    name: *const c_char,
    ids: *const i32,
    class: *const c_void,
}
// SAFETY: 描述符和所有引用的目标都为静态常量。
unsafe impl Sync for Filter {}
const fn descriptor(name: &'static CStr, ids: &'static [i32]) -> Filter {
    Filter {
        name: name.as_ptr(),
        ids: if ids.is_empty() {
            ptr::null()
        } else {
            ids.as_ptr()
        },
        class: ptr::null(),
    }
}
static FILTERS: [Filter; 6] = [
    descriptor(c"null", &[]),
    descriptor(c"h264_mp4toannexb", &[H264, 0]),
    descriptor(c"hevc_mp4toannexb", &[HEVC, 0]),
    descriptor(c"aac_adtstoasc", &[AAC, 0]),
    descriptor(c"source", &[]),
    descriptor(c"sink", &[]),
];
static CHAIN: Filter = descriptor(c"bsf_list", &[]);

#[repr(C)]
struct Class {
    name: *const c_char,
    item_name: unsafe extern "C" fn(*const Bsf) -> *const c_char,
    options: *const c_void,
    version: i32,
    log_level_offset: i32,
    parent_offset: i32,
    category: i32,
    methods: [*const c_void; 4],
    state_offset: i32,
}
// SAFETY: 只读类信息引用的字符串与函数和进程同寿命。
unsafe impl Sync for Class {}
unsafe extern "C" fn item_name(p: *const Bsf) -> *const c_char {
    // SAFETY: 调用方提供本库创建的上下文或空值。
    unsafe { p.as_ref().map_or(CLASS.name, |v| (*v.filter).name) }
}
static CLASS: Class = Class {
    name: c"AVBSFContext".as_ptr(),
    item_name,
    options: ptr::null(),
    version: (61 << 16) | (22 << 8) | 100,
    log_level_offset: 0,
    parent_offset: 0,
    category: 8,
    methods: [ptr::null(); 4],
    state_offset: 0,
};
#[unsafe(no_mangle)]
extern "C" fn av_bsf_get_class() -> *const Class {
    &CLASS
}

#[repr(C)]
struct Bsf {
    class: *const Class,
    filter: *const Filter,
    priv_data: *mut c_void,
    input: *mut Parameters,
    output: *mut Parameters,
    tb_in: Ratio,
    tb_out: Ratio,
    // 从这里起只供 Rust 内部使用。
    packet: Packet,
    ready: bool,
    pending: bool,
    eof: bool,
    first: bool,
    prefix: usize,
    replacement: Option<avc::AvcConfig>,
    children: Vec<*mut Bsf>,
}
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::offset_of!(Bsf, packet) == 56);
    assert!(size_of::<Filter>() == 24);
};

#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_get_by_name(name: *const c_char) -> *const Filter {
    if name.is_null() {
        return ptr::null();
    }
    // SAFETY: 外部名称以零结尾，所有登记名为静态字符串。
    unsafe {
        let n = CStr::from_ptr(name);
        FILTERS
            .iter()
            .find(|b| CStr::from_ptr(b.name) == n)
            .map_or(ptr::null(), ptr::from_ref)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_iterate(opaque: *mut *mut c_void) -> *const Filter {
    // SAFETY: 此处只将调用方的迭代状态作为不透明整数，不解引用其值。
    let Some(slot) = (unsafe { opaque.as_mut() }) else {
        return ptr::null();
    };
    let i = slot.addr();
    let Some(f) = FILTERS.get(i) else {
        return ptr::null();
    };
    *slot = ptr::without_provenance_mut(i + 1);
    f
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_alloc(filter: *const Filter, slot: *mut *mut Bsf) -> i32 {
    if slot.is_null() || !(FILTERS.iter().any(|f| ptr::eq(f, filter)) || ptr::eq(filter, &CHAIN)) {
        return EINVAL;
    }
    if ptr::eq(filter, &FILTERS[4]) || ptr::eq(filter, &FILTERS[5]) {
        return if cfg!(target_os = "macos") { -45 } else { -95 };
    }
    let mut p = av_mallocz(size_of::<Bsf>()).cast::<Bsf>();
    if p.is_null() {
        return ENOMEM;
    }
    // SAFETY: 分配含公开前缀和私有尾部的完整对象，所有 Rust 字段在读取前初始化。
    unsafe {
        p.write(Bsf {
            class: &CLASS,
            filter,
            priv_data: null_mut(),
            input: avcodec_parameters_alloc(),
            output: avcodec_parameters_alloc(),
            tb_in: Ratio { num: 0, den: 0 },
            tb_out: Ratio { num: 0, den: 0 },
            packet: Packet::blank(),
            ready: false,
            pending: false,
            eof: false,
            first: true,
            prefix: 0,
            replacement: None,
            children: Vec::new(),
        });
        if (*p).input.is_null() || (*p).output.is_null() {
            av_bsf_free(&mut p);
            return ENOMEM;
        }
        slot.write(p);
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_get_null_filter(slot: *mut *mut Bsf) -> i32 {
    // SAFETY: 输出为调用方独占的指针变量。
    unsafe { av_bsf_alloc(&FILTERS[0], slot) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_free(slot: *mut *mut Bsf) {
    if slot.is_null() {
        return;
    }
    // SAFETY: 上下文独立拥有输入输出参数、排队的包以及链中各过滤器。
    unsafe {
        let p = slot.replace(null_mut());
        if let Some(b) = p.as_mut() {
            avcodec_parameters_free(&mut b.input);
            avcodec_parameters_free(&mut b.output);
            av_packet_unref(&mut b.packet);
            for child in &mut b.children {
                av_bsf_free(child)
            }
            ptr::drop_in_place(p);
            av_free(p.cast());
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_flush(p: *mut Bsf) {
    // SAFETY: 上下文有效且独占，清空输入队列并保留已解析的参数集。
    unsafe {
        if let Some(b) = p.as_mut() {
            av_packet_unref(&mut b.packet);
            b.pending = false;
            b.eof = false;
            for &child in &b.children {
                av_bsf_flush(child)
            }
        }
    }
}

fn check(result: i32) -> Result<(), i32> {
    if result < 0 { Err(result) } else { Ok(()) }
}

impl Bsf {
    unsafe fn init(&mut self) -> Result<(), i32> {
        if self.ready || self.input.is_null() || self.output.is_null() {
            return Err(EINVAL);
        }
        // SAFETY: 参数指针由分配函数创建，链中的参数通过深复制传递，没有共享可写指针。
        unsafe {
            let mut prev = self.input;
            let mut tb = self.tb_in;
            for &child in &self.children {
                params_copy((*child).input, prev)?;
                (*child).tb_in = tb;
                (*child).init()?;
                prev = (*child).output;
                tb = (*child).tb_out;
            }
            params_copy(self.output, prev)?;
            self.tb_out = tb;
            let ids = (*self.filter).ids;
            let params = &mut *self.output;
            if !ids.is_null() {
                if *ids != params.codec_id {
                    return Err(EINVAL);
                }
                let n = extra_size(params.extradata_size)?;
                if n > 0 {
                    let data = std::slice::from_raw_parts(params.extradata, n);
                    if params.codec_id == AAC {
                        if n < 2 || data[0] >> 3 == 0 {
                            return Err(INVALID);
                        }
                    } else if !data.starts_with(START) && !data.starts_with(&START[1..]) {
                        let cfg = configuration(data, params.codec_id == HEVC)?;
                        let bytes = cfg.headers_annexb;
                        let out = av_mallocz(bytes.len() + PADDING).cast::<u8>();
                        if out.is_null() {
                            return Err(ENOMEM);
                        }
                        ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
                        av_free(params.extradata.cast());
                        params.extradata = out;
                        params.extradata_size = bytes.len() as i32;
                        self.prefix = cfg.nal_len;
                    }
                }
            }
            self.ready = true;
        }
        Ok(())
    }

    unsafe fn apply(&mut self, p: &mut Packet) -> Result<(), i32> {
        // SAFETY: 包和嵌套过滤器由当前链独占。成功后将同一包传给下一个过滤器。
        unsafe {
            for &child in &self.children {
                (*child).apply(p)?;
            }
            if (*self.filter).ids.is_null() {
                return Ok(());
            }
            if p.size <= 0 || p.data.is_null() {
                return Err(INVALID);
            }
            let data = std::slice::from_raw_parts(p.data, p.size as usize);
            let params = &*self.output;
            if params.codec_id == AAC {
                if params.extradata_size > 0
                    && data.len() >= 2
                    && (data[0] != 255 || data[1] & 240 != 240)
                {
                    return Ok(());
                }
                let (n, asc) = adts(data)?;
                if self.first {
                    let extra = packet::av_packet_new_side_data(p, NEW_EXTRA, 2);
                    if extra.is_null() {
                        return Err(ENOMEM);
                    }
                    ptr::copy_nonoverlapping(asc.as_ptr(), extra, 2);
                    self.first = false;
                }
                p.data = p.data.add(n);
                p.size -= n as i32;
            } else {
                let mut size = 0;
                let extra = packet::av_packet_get_side_data(p, NEW_EXTRA, &mut size);
                // 包带有新配置时立即切换长度字段，保持公开的初始输出参数不变。
                let hevc = params.codec_id == HEVC;
                if !extra.is_null() && size > 0 && *extra == 1 {
                    extra_size(size.try_into().map_err(|_| ENOMEM)?)?;
                    self.replacement = Some(configuration(
                        std::slice::from_raw_parts(extra, size),
                        hevc,
                    )?);
                    packet::av_packet_side_data_remove(
                        p.side_data.cast(),
                        &mut p.side_data_elems,
                        NEW_EXTRA,
                    );
                }
                let (prefix, headers) = if let Some(cfg) = &self.replacement {
                    (cfg.nal_len, cfg.headers_annexb.as_slice())
                } else if self.prefix == 0 {
                    return Ok(());
                } else {
                    (
                        self.prefix,
                        std::slice::from_raw_parts(
                            params.extradata,
                            params.extradata_size as usize,
                        ),
                    )
                };
                let out = video(data, prefix, headers, hevc)?;
                let mut next = Packet::blank();
                check(av_new_packet(&mut next, out.len() as i32))?;
                ptr::copy_nonoverlapping(out.as_ptr(), next.data, out.len());
                av_buffer_unref(&mut p.buf);
                p.buf = next.buf;
                p.data = next.data;
                p.size = next.size;
            }
        }
        Ok(())
    }
}

unsafe fn params_copy(dst: *mut Parameters, src: *const Parameters) -> Result<(), i32> {
    // SAFETY: 输入和输出为链中不同过滤器拥有的独立对象。
    unsafe { check(params::avcodec_parameters_copy(dst, src)) }
}

// 解码器只需参数集，码流抽取还需保留 hvcC 内的前后缀 SEI。
fn configuration(data: &[u8], hevc: bool) -> Result<avc::AvcConfig, i32> {
    if data.first() != Some(&1) {
        return Err(INVALID);
    }
    if !hevc {
        return avc::parse_avcc(data).ok_or(INVALID);
    }
    let (head, mut tail) = data.split_at_checked(23).ok_or(INVALID)?;
    let mut headers = Vec::new();
    let mut count = 0usize;
    for _ in 0..head[22] {
        let (entry, rest) = tail.split_at_checked(3).ok_or(INVALID)?;
        let kind = entry[0] & 63;
        if !matches!(kind, 32..=34 | 39 | 40) {
            return Err(INVALID);
        }
        let n = u16::from_be_bytes([entry[1], entry[2]]) as usize;
        count += n;
        if count > 4096 {
            return Err(ENOMEM);
        }
        tail = rest;
        for _ in 0..n {
            let (len, rest) = tail.split_at_checked(2).ok_or(INVALID)?;
            let size = u16::from_be_bytes([len[0], len[1]]) as usize;
            let (nal, rest) = rest.split_at_checked(size).ok_or(INVALID)?;
            if nal.len() < 2 || nal[0] >> 1 & 63 != kind {
                return Err(INVALID);
            }
            headers.try_reserve(size + 4).map_err(|_| ENOMEM)?;
            headers.extend_from_slice(START);
            headers.extend_from_slice(nal);
            tail = rest;
        }
    }
    Ok(avc::AvcConfig {
        nal_len: usize::from(head[21] & 3) + 1,
        headers_annexb: headers,
    })
}

fn adts(data: &[u8]) -> Result<(usize, [u8; 2]), i32> {
    if data.len() < 7 || data[0] != 255 || data[1] & 0xf6 != 0xf0 {
        return Err(INVALID);
    }
    let offset = if data[1] & 1 != 0 { 7 } else { 9 };
    let len =
        (usize::from(data[3] & 3) << 11) | (usize::from(data[4]) << 3) | usize::from(data[5] >> 5);
    let object = (data[2] >> 6) + 1;
    let rate = (data[2] >> 2) & 15;
    let channels = ((data[2] & 1) << 2) | (data[3] >> 6);
    if len != data.len() || len <= offset || rate >= 13 {
        return Err(INVALID);
    }
    if channels == 0 || data[6] & 3 != 0 {
        return Err(ENOSYS);
    }
    Ok((
        offset,
        [(object << 3) | (rate >> 1), (rate << 7) | (channels << 3)],
    ))
}

fn video(mut input: &[u8], prefix: usize, headers: &[u8], hevc: bool) -> Result<Vec<u8>, i32> {
    let mut out = Vec::new();
    let limit = (crate::limits::memory_bytes() / 16).min(i32::MAX as usize - PADDING - 1);
    if !matches!(prefix, 1..=4) || input.is_empty() {
        return Err(INVALID);
    }
    if input.len() > limit {
        return Err(ENOMEM);
    }
    out.try_reserve_exact(input.len()).map_err(|_| ENOMEM)?;
    let mut seen = 0u64;
    let mut inserted = false;
    let mut units = 0;
    while !input.is_empty() {
        let (len, tail) = input.split_at_checked(prefix).ok_or(INVALID)?;
        let n = len.iter().fold(0usize, |s, b| (s << 8) | usize::from(*b));
        let (nal, tail) = tail.split_at_checked(n).ok_or(INVALID)?;
        input = tail;
        units += 1;
        if units > 4096 {
            return Err(ENOMEM);
        }
        if n == 0 && !hevc {
            continue;
        }
        if n <= usize::from(hevc) {
            return Err(INVALID);
        }
        let kind = if hevc { nal[0] >> 1 & 63 } else { nal[0] & 31 };
        let ps = if hevc {
            matches!(kind, 32..=34)
        } else {
            matches!(kind, 7 | 8)
        };
        let key = if hevc {
            matches!(kind, 16..=23)
        } else {
            kind == 5 || (kind == 6 && nal.get(1) == Some(&0))
        };
        if ps {
            seen |= 1u64 << kind;
        }
        // 首个随机访问图像之前按需补充缺失的参数集，多切片图像只插入一次。
        if key && !inserted {
            if headers.len() > limit.saturating_sub(out.len()) {
                return Err(ENOMEM);
            }
            out.try_reserve(headers.len()).map_err(|_| ENOMEM)?;
            if seen == 0 {
                out.extend_from_slice(headers)
            } else {
                for h in avc::split_annexb(headers) {
                    let ty = if hevc { h[0] >> 1 & 63 } else { h[0] & 31 };
                    if (seen >> ty) & 1 == 0 {
                        out.extend_from_slice(START);
                        out.extend_from_slice(h)
                    }
                }
            }
            inserted = true;
        }
        if n + 4 > limit.saturating_sub(out.len()) {
            return Err(ENOMEM);
        }
        out.try_reserve(n + 4).map_err(|_| ENOMEM)?;
        let code = if hevc || out.is_empty() || ps {
            START
        } else {
            &START[1..]
        };
        out.extend_from_slice(code);
        out.extend_from_slice(nal);
    }
    if out.is_empty() {
        return Err(INVALID);
    }
    Ok(out)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_init(p: *mut Bsf) -> i32 {
    // SAFETY: 调用方拥有未初始化的上下文及其输入参数。
    unsafe {
        p.as_mut()
            .ok_or(EINVAL)
            .and_then(|b| b.init())
            .err()
            .unwrap_or(0)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_send_packet(p: *mut Bsf, packet: *mut Packet) -> i32 {
    // SAFETY: 先确定能够接收，最后才移动引用，返回错误时调用方仍拥有包。
    unsafe {
        let Some(b) = p.as_mut() else { return EINVAL };
        if !b.ready {
            return EINVAL;
        }
        if packet.is_null() || ((*packet).data.is_null() && (*packet).side_data_elems == 0) {
            av_packet_unref(packet);
            b.eof = true;
            return 0;
        }
        if b.eof {
            return EINVAL;
        }
        if b.pending {
            return AGAIN;
        }
        if (*packet).size < 0 || ((*packet).size > 0 && (*packet).data.is_null()) {
            return EINVAL;
        }
        if (*packet).size as usize > crate::limits::memory_bytes() / 16 {
            return ENOMEM;
        }
        if device_buffer((*packet).buf) {
            return ENOSYS;
        }
        let status = packet::av_packet_make_refcounted(packet);
        if status < 0 {
            return status;
        }
        av_packet_move_ref(&mut b.packet, packet);
        b.pending = true;
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_receive_packet(p: *mut Bsf, packet: *mut Packet) -> i32 {
    // SAFETY: 失败只释放已由过滤器接管的输入引用，不改动调用方的输出对象。
    unsafe {
        let Some(b) = p.as_mut() else { return EINVAL };
        if !b.ready || packet.is_null() {
            return EINVAL;
        }
        if !b.pending {
            return if b.eof { EOF } else { AGAIN };
        }
        let mut input = std::mem::replace(&mut b.packet, Packet::blank());
        b.pending = false;
        match b.apply(&mut input) {
            Ok(()) => {
                packet.write(input);
                0
            }
            Err(code) => {
                av_packet_unref(&mut input);
                code
            }
        }
    }
}

// 限制链长并拒绝嵌套链，避免用户提供过深的递归释放路径。
struct List(Vec<*mut Bsf>);
#[unsafe(no_mangle)]
extern "C" fn av_bsf_list_alloc() -> *mut List {
    let p = av_mallocz(size_of::<List>()).cast::<List>();
    if !p.is_null() {
        // SAFETY: 新建对象拥有完整对齐的空间，在读取前初始化动态数组。
        unsafe { p.write(List(Vec::new())) }
    }
    p
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_list_free(slot: *mut *mut List) {
    if slot.is_null() {
        return;
    }
    // SAFETY: 每个加入列表的上下文只转移一次所有权，已移交给串联对象的列表为空。
    unsafe {
        let p = slot.replace(null_mut());
        if let Some(list) = p.as_mut() {
            for child in &mut list.0 {
                av_bsf_free(child)
            }
            ptr::drop_in_place(p);
            av_free(p.cast());
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_list_append(p: *mut List, child: *mut Bsf) -> i32 {
    // SAFETY: 调用方提供尚未交给其他列表的对象，成功后由列表负责释放。
    unsafe {
        let Some(list) = p.as_mut() else {
            return EINVAL;
        };
        if child.is_null() || (*child).ready || list.0.contains(&child) {
            return EINVAL;
        }
        if !(*child).children.is_empty() {
            return ENOSYS;
        }
        if list.0.len() >= MAX_CHAIN || list.0.try_reserve(1).is_err() {
            return ENOMEM;
        }
        list.0.push(child);
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_list_append2(
    p: *mut List,
    name: *const c_char,
    opts: *mut *mut c_void,
) -> i32 {
    // SAFETY: 只接收这些无私有选项的过滤器，未知选项保持原样并返回错误。
    unsafe {
        if !opts.is_null() && !(*opts).is_null() {
            return ENOSYS;
        }
        let filter = av_bsf_get_by_name(name);
        if filter.is_null() {
            return NOT_FOUND;
        }
        let mut child = null_mut();
        let status = av_bsf_alloc(filter, &mut child);
        if status < 0 {
            return status;
        }
        let status = av_bsf_list_append(p, child);
        if status < 0 {
            av_bsf_free(&mut child)
        }
        status
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_list_finalize(slot: *mut *mut List, out: *mut *mut Bsf) -> i32 {
    if out.is_null() || slot.is_null() {
        return EINVAL;
    }
    // SAFETY: 结果分配成功后才取走原列表。单过滤器直接交还其对象。
    unsafe {
        let Some(list) = (*slot).as_mut() else {
            return EINVAL;
        };
        if list.0.len() == 1 {
            out.write(list.0.remove(0));
        } else {
            let status = av_bsf_alloc(&CHAIN, out);
            if status < 0 {
                return status;
            }
            (**out).children = std::mem::take(&mut list.0);
        }
        av_bsf_list_free(slot);
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_bsf_list_parse_str(text: *const c_char, out: *mut *mut Bsf) -> i32 {
    // SAFETY: 字符串在解析期间有效，任何失败都释放未移交的列表及其中对象。
    unsafe {
        if text.is_null() {
            return av_bsf_get_null_filter(out);
        }
        let bytes = CStr::from_ptr(text).to_bytes();
        if bytes.len() > 4096 {
            return ENOMEM;
        }
        let mut list = av_bsf_list_alloc();
        if list.is_null() {
            return ENOMEM;
        }
        let mut result = 0;
        for part in bytes.split(|&b| b == b',') {
            let name = part.trim_ascii();
            if name.is_empty() {
                result = EINVAL;
                break;
            }
            if name.contains(&b'=') {
                result = ENOSYS;
                break;
            }
            let Ok(c) = CString::new(name) else {
                result = EINVAL;
                break;
            };
            result = av_bsf_list_append2(list, c.as_ptr(), null_mut());
            if result < 0 {
                break;
            }
        }
        if result >= 0 {
            result = av_bsf_list_finalize(&mut list, out)
        }
        av_bsf_list_free(&mut list);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_prefix_and_adts_must_fit_packet() {
        let h = [0, 0, 0, 1, 0x67, 0x80, 0, 0, 0, 1, 0x68, 0x80];
        assert_eq!(video(&[0, 3, 0x65, 0x80], 2, &h, false), Err(INVALID));
        let mut expected = h.to_vec();
        expected.extend_from_slice(&[0, 0, 1, 0x65, 0x80]);
        assert_eq!(video(&[0, 2, 0x65, 0x80], 2, &h, false), Ok(expected));
        assert_eq!(
            adts(&[255, 241, 80, 128, 1, 31, 252, 42]),
            Ok((7, [0x12, 0x10]))
        );
        assert_eq!(adts(&[255, 241, 80, 128, 1, 31, 252]), Err(INVALID));
    }
    #[test]
    fn ownership_after_filter_errors() {
        crate::avutil::isolated(|| {
            // SAFETY: 测试中的所有对象均由本库创建并独占，结束前释放所有引用。
            unsafe {
                let mut p = null_mut();
                assert_eq!(
                    av_bsf_list_parse_str(c"null,missing".as_ptr(), &mut p),
                    NOT_FOUND
                );
                assert!(p.is_null());
                assert_eq!(av_bsf_list_parse_str(c"null,null".as_ptr(), &mut p), 0);
                assert_eq!(av_bsf_init(p), 0);
                let mut packet = Packet::blank();
                assert_eq!(av_new_packet(&mut packet, 8), 0);
                assert_eq!(av_bsf_send_packet(p, &mut packet), 0);
                assert!(packet.data.is_null());
                assert_eq!(av_new_packet(&mut packet, 8), 0);
                assert_eq!(av_bsf_send_packet(p, &mut packet), AGAIN);
                assert!(!packet.data.is_null());
                av_packet_unref(&mut packet);
                av_bsf_flush(p);
                assert_eq!(av_bsf_receive_packet(p, &mut packet), AGAIN);
                av_bsf_free(&mut p);
                assert!(p.is_null());
            }
        });
    }
}

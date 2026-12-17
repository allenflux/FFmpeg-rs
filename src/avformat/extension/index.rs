//! 索引按 DTS 升序保存。索引大小受单轨和总预算限制，未启用索引不影响逐包解封装。
use super::*;
use decoder::parser::{self, Context as Parser};
#[repr(C)]
struct Entry {
    pos: i64,
    ts: i64,
    bits: u32,
    distance: i32,
}
#[derive(Default)]
pub(in crate::avformat) struct StreamState {
    entries: Vec<Entry>,
    parser: *mut Parser,
    parse_type: i32,
    dts: Option<i64>,
}
impl StreamState {
    pub(super) fn flush(&mut self) {
        // SAFETY: 解析器由本流创建且只在此处归还。
        unsafe { parser::av_parser_close(self.parser) }
        self.parser = null_mut();
        self.dts = None;
    }
}
impl Drop for StreamState {
    fn drop(&mut self) {
        self.flush()
    }
}
impl AvStream {
    fn entries(&self) -> &[Entry] {
        self.aux.as_ref().map_or(&[], |s| &s.entries)
    }
    fn state(&mut self) -> &mut StreamState {
        self.aux.get_or_insert_with(Box::default)
    }
}
pub(in crate::avformat) fn load_index(
    s: &mut AvStream,
    index: &dyn rff_format::SampleIndex,
    budget: &mut usize,
) {
    let id = s.index as usize;
    let count = index.sample_count(id);
    if count == 0 || count > (*budget / size_of::<Entry>()) as u64 || count > i32::MAX as u64 {
        return;
    }
    let mut entries: Vec<Entry> = Vec::new();
    if entries.try_reserve_exact(count as usize).is_err() {
        return;
    }
    let mut distance = 0;
    for i in 0..count {
        let Some(info) = index.sample_info(id, i) else {
            return;
        };
        if info.offset > i64::MAX as u64
            || info.size >= 1 << 30
            || entries.last().is_some_and(|e| e.ts > info.dts)
        {
            return;
        }
        if info.sync {
            distance = 0
        }
        entries.push(Entry {
            pos: info.offset as i64,
            ts: info.dts,
            bits: (info.size << 2) | u32::from(info.sync),
            distance,
        });
        distance += 1;
    }
    *budget -= entries.len() * size_of::<Entry>();
    s.state().entries = entries;
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_add_index_entry(
    stream: *mut AvStream,
    pos: i64,
    ts: i64,
    size: i32,
    distance: i32,
    flags: i32,
) -> i32 {
    if ts == NOPTS || !(0..1 << 30).contains(&size) {
        return -1;
    }
    // SAFETY: 仅更新调用者独占流的私有索引。
    let Some(s) = (unsafe { stream.as_mut() }) else {
        return EINVAL;
    };
    let entries = &mut s.state().entries;
    let i = entries.partition_point(|e| e.ts < ts);
    let e = Entry {
        pos,
        ts,
        bits: ((size as u32) << 2) | (flags as u32 & 3),
        distance,
    };
    if entries.get(i).is_some_and(|e| e.ts == ts) {
        let old = &entries[i];
        let keep = old.pos == pos && old.distance > distance;
        entries[i] = Entry {
            distance: if keep { old.distance } else { distance },
            ..e
        };
    } else {
        if entries.len() >= (crate::limits::memory_bytes() / 64 / size_of::<Entry>()).min(1 << 20)
            || entries.try_reserve(1).is_err()
        {
            return ENOMEM;
        }
        entries.insert(i, e);
    }
    i as i32
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_index_get_entries_count(stream: *const AvStream) -> i32 {
    // SAFETY: 查询期间流和索引均可读。
    unsafe { stream.as_ref() }.map_or(0, |s| s.entries().len() as i32)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_index_get_entry(stream: *const AvStream, i: i32) -> *const Entry {
    // SAFETY: 在索引重分配或流释放前返回只读借用。
    unsafe { stream.as_ref() }
        .and_then(|s| s.entries().get(i as usize))
        .map_or(null(), ptr::from_ref)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_index_search_timestamp(
    stream: *const AvStream,
    ts: i64,
    flags: i32,
) -> i32 {
    // SAFETY: 流存在时其索引在本次只读查询期间稳定。
    let Some(s) = (unsafe { stream.as_ref() }) else {
        return -1;
    };
    let e = s.entries();
    let usable = |x: &Entry| x.bits & 2 == 0 && (flags & 4 != 0 || x.bits & 1 != 0);
    if flags & 1 != 0 {
        let end = e.partition_point(|x| x.ts <= ts);
        e[..end].iter().rposition(usable).map_or(-1, |i| i as i32)
    } else {
        let start = e.partition_point(|x| x.ts < ts);
        e[start..]
            .iter()
            .position(usable)
            .map_or(-1, |i| (i + start) as i32)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_index_get_entry_from_timestamp(
    stream: *const AvStream,
    ts: i64,
    flags: i32,
) -> *const Entry {
    // SAFETY: 查询期间流内条目地址稳定。
    unsafe { avformat_index_get_entry(stream, av_index_search_timestamp(stream, ts, flags)) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_stream_get_parser(stream: *const AvStream) -> *mut Parser {
    // SAFETY: 不转移解析器所有权；调用者只在流有效且未刷新期间借用。
    unsafe { stream.as_ref() }
        .and_then(|s| s.aux.as_ref())
        .map_or(null_mut(), |s| s.parser)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_stream_set_need_parsing(stream: *mut AvStream, kind: i32) {
    // SAFETY: 解析器及编码参数标识来自该流，不持有外部缓冲区。
    unsafe {
        let Some(s) = stream.as_mut() else { return };
        let id = s.codecpar.as_ref().map_or(0, |p| p.codec_id);
        let state = s.state();
        if state.parse_type != kind {
            state.flush()
        }
        state.parse_type = kind;
        if kind != 0 && state.parser.is_null() {
            state.parser = parser::av_parser_init(id)
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_set_pts_info(stream: *mut AvStream, bits: i32, num: u32, den: u32) {
    if num == 0 || den == 0 {
        return;
    }
    // SAFETY: 修改独占流的时间基。
    if let Some(s) = unsafe { stream.as_mut() } {
        let gcd = crate::av_gcd(num.into(), den.into()) as u32;
        let (mut a, mut b) = (num / gcd, den / gcd);
        if a > i32::MAX as u32 || b > i32::MAX as u32 {
            a = a.div_ceil(2);
            b = b.div_ceil(2)
        }
        s.time_base = Ratio {
            num: a.min(i32::MAX as u32) as i32,
            den: b.min(i32::MAX as u32) as i32,
        };
        s.pts_wrap_bits = bits;
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_update_cur_dts(p: *mut Context, reference: *const AvStream, ts: i64) {
    // SAFETY: 源时间基先复制，再独立更新各流，可包含引用流本身。
    unsafe {
        let (Some(c), Some(r)) = (p.as_ref(), reference.as_ref()) else {
            return;
        };
        let from = r.time_base;
        for &st in c.streams() {
            let s = &mut *st;
            let tb = s.time_base;
            let value = crate::av_rescale(
                ts,
                i64::from(from.num) * i64::from(tb.den),
                i64::from(from.den) * i64::from(tb.num),
            );
            s.state().dts = Some(value);
        }
    }
}

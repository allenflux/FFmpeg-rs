//! 节目、章节和流组的 9.1.git 布局及所有权。共享的流指针由所属上下文释放。
use super::*;
#[repr(C)]
#[derive(Clone, Copy)]
pub(in crate::avformat) struct Program {
    pub(super) id: i32,
    flags: i32,
    discard: i32,
    indices: *mut u32,
    count: u32,
    pub(super) metadata: *mut Dict,
    num: i32,
    pmt: i32,
    pcr: i32,
    version: i32,
    start: i64,
    end: i64,
    reference: i64,
    behavior: i32,
}
impl Program {
    pub(super) fn indices(&self) -> &[u32] {
        if self.indices.is_null() {
            return &[];
        }
        // SAFETY: 节目索引由本模块分配和维护，追加成功后才递增计数。
        unsafe { std::slice::from_raw_parts(self.indices, self.count as usize) }
    }
    unsafe fn clear(&mut self) {
        // SAFETY: 仅在程序持有独占访问权时归还由本库分配的附属数据。
        unsafe {
            av_free(self.indices.cast());
            av_dict_free(&mut self.metadata);
        }
        self.indices = null_mut();
        self.count = 0;
    }
}
#[repr(C)]
struct Chapter {
    id: i64,
    base: Ratio,
    start: i64,
    end: i64,
    metadata: *mut Dict,
}
#[repr(C)]
struct GroupEntry {
    kind: i32,
    ptr: *mut c_void,
}
#[repr(C)]
pub(super) struct Group {
    class: *const c_void,
    priv_data: *mut c_void,
    pub(super) index: u32,
    pub(super) id: i64,
    kind: i32,
    params: *mut c_void,
    metadata: *mut Dict,
    pub(super) count: u32,
    pub(super) streams: *mut *mut AvStream,
    disposition: i32,
    n: u32,
    entries: *mut *mut GroupEntry,
    side: *mut c_void,
    side_count: i32,
    owner: *mut Context,
}
const _: () = {
    assert!(size_of::<Program>() == 88);
    assert!(size_of::<Chapter>() == 40);
    assert!(std::mem::offset_of!(Group, owner) == 104);
};

unsafe fn append<T: Copy>(data: &mut *mut T, count: &mut u32, item: T) -> Result<(), i32> {
    if *count >= 65536 {
        return Err(ENOMEM);
    }
    // SAFETY: 只在扩容成功后更新原表和长度，失败不改变原表。
    unsafe {
        let next =
            av_realloc_array((*data).cast(), *count as usize + 1, size_of::<T>()).cast::<T>();
        if next.is_null() {
            return Err(ENOMEM);
        }
        next.add(*count as usize).write(item);
        *data = next;
        *count += 1;
    }
    Ok(())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_new_program(p: *mut Context, id: i32) -> *mut Program {
    // SAFETY: 此处独占上下文，现有节目按编号复用，新增条目成功挂入表后转移所有权。
    unsafe {
        let Some(c) = p.as_mut() else {
            return null_mut();
        };
        if let Some(&old) = c.programs().iter().find(|&&v| (*v).id == id) {
            return old;
        }
        let entry = av_mallocz(size_of::<Program>()).cast::<Program>();
        if entry.is_null() {
            return null_mut();
        }
        (*entry).id = id;
        (*entry).discard = -16;
        (*entry).version = -1;
        (*entry).start = NOPTS;
        (*entry).end = NOPTS;
        (*entry).reference = NOPTS;
        if append(&mut c.programs, &mut c.nb_programs, entry).is_err() {
            av_free(entry.cast());
            return null_mut();
        }
        entry
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_program_add_stream_index2(p: *mut Context, id: i32, idx: u32) -> i32 {
    // SAFETY: 编号在当前流表范围内，节目所持索引独占更新。
    unsafe {
        let Some(c) = p.as_mut() else { return EINVAL };
        if idx >= c.nb_streams {
            return EINVAL;
        }
        for &prog in c.programs() {
            let t = &mut *prog;
            if t.id == id {
                if t.indices().contains(&idx) {
                    return 0;
                }
                return append(&mut t.indices, &mut t.count, idx).err().unwrap_or(0);
            }
        }
        EINVAL
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_program_add_stream_index(p: *mut Context, id: i32, idx: u32) {
    // SAFETY: 旧版接口沿用相同的参数验证，不返回错误码。
    unsafe {
        av_program_add_stream_index2(p, id, idx);
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_find_program_from_stream(
    p: *const Context,
    previous: *const Program,
    stream: i32,
) -> *mut Program {
    // SAFETY: previous 仅作地址比较，返回元素归上下文持有。
    unsafe {
        let Some(c) = p.as_ref() else {
            return null_mut();
        };
        let mut seen = previous.is_null();
        for &prog in c.programs() {
            if !seen {
                seen = ptr::eq(prog, previous);
                continue;
            }
            if (*prog).indices().contains(&(stream as u32)) {
                return prog;
            }
        }
        null_mut()
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_program_copy(
    dst: *mut Context,
    src: *const Context,
    id: i32,
    flags: i32,
) -> i32 {
    if ptr::eq(dst, src) || flags & 3 == 3 {
        return EINVAL;
    }
    // SAFETY: 两个上下文独立，先构造完整的临时索引和元数据，成功后再替换。
    unsafe {
        let (Some(d), Some(s)) = (dst.as_mut(), src.as_ref()) else {
            return EINVAL;
        };
        let Some(&old) = s.programs().iter().find(|&&p| (*p).id == id) else {
            return EINVAL;
        };
        if flags & 256 == 0 && d.programs().iter().any(|&v| (*v).id == id) {
            return -17;
        }
        let mut copy = Program {
            count: 0,
            indices: null_mut(),
            metadata: null_mut(),
            ..*old
        };
        let by_index = flags & 2 != 0
            || flags & 1 == 0
                && s.streams().iter().enumerate().any(|(i, &v)| {
                    (*v).id == 0 || s.streams()[..i].iter().any(|&u| (*u).id == (*v).id)
                });
        for (i, &v) in d.streams().iter().enumerate() {
            if (*old).indices().iter().any(|&n| {
                if by_index {
                    n as usize == i
                } else {
                    s.streams()
                        .get(n as usize)
                        .is_some_and(|&x| (*x).id == (*v).id)
                }
            }) && append(&mut copy.indices, &mut copy.count, i as u32).is_err()
            {
                copy.clear();
                return ENOMEM;
            }
        }
        let code = av_dict_copy(&mut copy.metadata, (*old).metadata, 0);
        if code < 0 {
            copy.clear();
            return code;
        }
        let Some(out) = av_new_program(dst, id).as_mut() else {
            copy.clear();
            return ENOMEM;
        };
        out.clear();
        *out = copy;
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_new_chapter(
    p: *mut Context,
    id: i64,
    base: Ratio,
    start: i64,
    end: i64,
    title: *const c_char,
) -> *mut Chapter {
    if end != NOPTS && start > end {
        return null_mut();
    }
    // SAFETY: 章节索引由本模块持有，标题按字典接口深拷贝。
    unsafe {
        let Some(c) = p.as_mut() else {
            return null_mut();
        };
        let mut list = c.chapters.cast::<*mut Chapter>();
        let mut result = (0..c.nb_chapters as usize)
            .map(|i| *list.add(i))
            .find(|&v| (*v).id == id)
            .unwrap_or(null_mut());
        if result.is_null() {
            result = av_mallocz(size_of::<Chapter>()).cast();
            if result.is_null() || append(&mut list, &mut c.nb_chapters, result).is_err() {
                av_free(result.cast());
                return null_mut();
            }
            c.chapters = list.cast();
        }
        let item = &mut *result;
        item.id = id;
        item.base = base;
        item.start = start;
        item.end = end;
        // 更新相同章节时，空标题表示删除旧字段，仍需保留其它元数据。
        if av_dict_set(&mut item.metadata, c"title".as_ptr(), title, 0) < 0 {
            return null_mut();
        }
        result
    }
}
#[unsafe(no_mangle)]
extern "C" fn avformat_stream_group_name(kind: i32) -> *const c_char {
    match kind {
        1 => c"IAMF Audio Element",
        2 => c"IAMF Mix Presentation",
        3 => c"Tile Grid",
        4 => c"LCEVC (Split video and enhancement)",
        5 => c"Track Reference",
        6 => c"Dolby Vision (Split base and enhancement layer)",
        7 => c"Gain Map (Split base rendition and gain map)",
        8 => c"Alpha (Split color and alpha channels)",
        _ => return null(),
    }
    .as_ptr()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_stream_group_create(
    p: *mut Context,
    kind: i32,
    _options: *mut *mut Dict,
) -> *mut Group {
    let bytes = match kind {
        1 | 2 => 0,
        3 => 72,
        5 => 16,
        4 | 6..=8 => 24,
        _ => return null_mut(),
    };
    // SAFETY: 私有尾部保存上下文地址，仅在同一上下文内允许插入子流与分组。
    unsafe {
        let Some(c) = p.as_mut() else {
            return null_mut();
        };
        let g = av_mallocz(size_of::<Group>()).cast::<Group>();
        if g.is_null() {
            return g;
        }
        (*g).class = av_stream_group_get_class();
        (*g).index = c.nb_stream_groups;
        (*g).owner = p;
        (*g).kind = kind;
        (*g).params = match kind {
            1 => decoder::iamf::av_iamf_audio_element_alloc().cast(),
            2 => decoder::iamf::av_iamf_mix_presentation_alloc().cast(),
            _ => av_mallocz(bytes),
        };
        let mut list = c.stream_groups.cast::<*mut Group>();
        if (*g).params.is_null() || append(&mut list, &mut c.nb_stream_groups, g).is_err() {
            free_params(&mut *g);
            av_free(g.cast());
            return null_mut();
        }
        if kind >= 3 {
            (*g).params.cast::<*const c_void>().write((*g).class);
        }
        c.stream_groups = list.cast();
        g
    }
}
unsafe fn add(g: *mut Group, item: *mut c_void, kind: i32) -> i32 {
    // SAFETY: 所有子项属于同一上下文，成员引用只由所属上下文释放。
    unsafe {
        let Some(group) = g.as_mut() else {
            return EINVAL;
        };
        if item.is_null() || ptr::eq(g.cast(), item) {
            return EINVAL;
        }
        if kind == 0 {
            if !(*group.owner).streams().contains(&item.cast()) {
                return EINVAL;
            }
        } else if (*item.cast::<Group>()).owner != group.owner {
            return EINVAL;
        }
        for i in 0..group.n as usize {
            let e = &**group.entries.add(i);
            if e.kind == kind && e.ptr == item {
                return -17;
            }
        }
        let e = av_mallocz(size_of::<GroupEntry>()).cast::<GroupEntry>();
        if e.is_null() {
            return ENOMEM;
        }
        e.write(GroupEntry { kind, ptr: item });
        let all_streams = group.n == group.count;
        if append(&mut group.entries, &mut group.n, e).is_err() {
            av_free(e.cast());
            return ENOMEM;
        }
        if kind == 0 && all_streams {
            if append(&mut group.streams, &mut group.count, item.cast()).is_err() {
                group.n -= 1;
                av_free(e.cast());
                return ENOMEM;
            }
        } else {
            group.count = 0
        }
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_stream_group_add_stream(group: *mut Group, s: *mut AvStream) -> i32 {
    // SAFETY: add 验证流指针属于该上下文。
    unsafe { add(group, s.cast(), 0) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avformat_stream_group_add_stream_group(
    group: *mut Group,
    child: *mut Group,
) -> i32 {
    // SAFETY: 追加前检查上下文归属与重复引用。
    unsafe { add(group, child.cast(), 1) }
}
unsafe fn free_params(group: &mut Group) {
    // SAFETY: 类型字段决定最初的分配方式，IAMF 可能持有嵌套图层和子混音，必须使用专用释放函数。
    unsafe {
        if group.params.is_null() {
            return;
        }
        match group.kind {
            1 => decoder::iamf::av_iamf_audio_element_free(ptr::addr_of_mut!(group.params).cast()),
            2 => {
                decoder::iamf::av_iamf_mix_presentation_free(ptr::addr_of_mut!(group.params).cast())
            }
            3 => {
                av_free(
                    group
                        .params
                        .cast::<u8>()
                        .add(24)
                        .cast::<*mut c_void>()
                        .read(),
                );
                av_free(group.params)
            }
            _ => av_free(group.params),
        }
    }
}
pub(super) unsafe fn release(c: &mut Context) {
    // SAFETY: 所有条目均由本模块创建，按附属数据、结构、指针表的顺序回收。
    unsafe {
        for &p in c.programs() {
            (*p).clear();
            av_free(p.cast())
        }
        av_free(c.programs.cast());
        for i in 0..c.nb_chapters as usize {
            let ch = *c.chapters.cast::<*mut Chapter>().add(i);
            av_dict_free(&mut (*ch).metadata);
            av_free(ch.cast())
        }
        av_free(c.chapters);
        for i in 0..c.nb_stream_groups as usize {
            let g = &mut **c.stream_groups.cast::<*mut Group>().add(i);
            av_dict_free(&mut g.metadata);
            for j in 0..g.n as usize {
                av_free((*g.entries.add(j)).cast())
            }
            av_free(g.entries.cast());
            av_free(g.streams.cast());
            free_params(g);
            av_free(ptr::from_mut(g).cast());
        }
        av_free(c.stream_groups);
    }
}

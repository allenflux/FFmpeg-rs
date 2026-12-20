// SPDX-License-Identifier: LGPL-2.1-or-later
//! 声道布局以 FFmpeg 9.1.git 的声道编号为准。联合体在自定义布局中保存映射表地址，
//! 其他布局保存声道掩码。复制自定义布局时必须深复制，不能直接共享表指针。
use super::*;
use crate::avformat::ChannelLayout as Layout;
use std::fmt::Write;

#[cfg(target_os = "macos")]
const ENOSYS: i32 = -78;
#[cfg(not(target_os = "macos"))]
const ENOSYS: i32 = -38;

#[repr(C)]
#[derive(Clone, Copy)]
struct Custom {
    id: i32,
    name: [u8; 16],
    opaque: *mut c_void,
}

impl Custom {
    fn label(&self) -> &[u8] {
        &self.name[..self.name.iter().position(|&v| v == 0).unwrap_or(16)]
    }
}
const UNKNOWN: i32 = 0x300;
const AMBI: i32 = 0x400;
const MAX_CUSTOM: i32 = 65536;
const EMPTY: Layout = Layout {
    order: 0,
    nb_channels: 0,
    mask: 0,
    opaque: null_mut(),
};
const fn native(mask: u64) -> Layout {
    Layout {
        order: 1,
        nb_channels: mask.count_ones() as i32,
        mask,
        ..EMPTY
    }
}

struct Standard(&'static str, Layout);
// SAFETY: 标准表只读，布局为原生掩码，opaque 永远为空。
unsafe impl Sync for Standard {}

// 顺序决定 av_channel_layout_default 为给定声道数选择的第一个标准布局。
macro_rules! standard{
    ($(($name:literal,$mask:literal)),* $(,)?)=>{&[$(Standard($name,native($mask))),*]}
}
static STANDARD: &[Standard] = standard![
    ("mono", 0x4),
    ("stereo", 0x3),
    ("2.1", 0xb),
    ("3.0", 0x7),
    ("3.0(back)", 0x103),
    ("4.0", 0x107),
    ("quad", 0x33),
    ("quad(side)", 0x603),
    ("3.1", 0xf),
    ("5.0", 0x37),
    ("5.0(side)", 0x607),
    ("4.1", 0x10f),
    ("5.1", 0x3f),
    ("5.1(side)", 0x60f),
    ("6.0", 0x707),
    ("6.0(front)", 0x6c3),
    ("3.1.2", 0x500f),
    ("hexagonal", 0x137),
    ("6.1", 0x70f),
    ("6.1(back)", 0x13f),
    ("6.1(front)", 0x6cb),
    ("7.0", 0x637),
    ("7.0(front)", 0x6c7),
    ("7.1", 0x63f),
    ("7.1(wide)", 0xff),
    ("7.1(wide-side)", 0x6cf),
    ("5.1.2", 0x560f),
    ("5.1.2(back)", 0x503f),
    ("octagonal", 0x737),
    ("cube", 0x2d033),
    ("5.1.4", 0x2d60f),
    ("5.1.6", 0x2fe0f),
    ("7.1.2", 0x563f),
    ("7.1.4", 0x2d63f),
    ("7.1.6", 0x2fe3f),
    ("7.2.3", 0x80001563f),
    ("9.1.4", 0x2d6ff),
    ("9.1.6", 0x300002d6ff),
    ("hexadecagonal", 0x18003f737),
    ("binaural", 0x6000000000000000),
    ("downmix", 0x60000000),
    ("22.2", 0x1f80003ffff),
];

const CHANNELS: &[(i32, &str, &str)] = &[
    (0, "FL", "front left"),
    (1, "FR", "front right"),
    (2, "FC", "front center"),
    (3, "LFE", "low frequency"),
    (4, "BL", "back left"),
    (5, "BR", "back right"),
    (6, "FLC", "front left-of-center"),
    (7, "FRC", "front right-of-center"),
    (8, "BC", "back center"),
    (9, "SL", "side left"),
    (10, "SR", "side right"),
    (11, "TC", "top center"),
    (12, "TFL", "top front left"),
    (13, "TFC", "top front center"),
    (14, "TFR", "top front right"),
    (15, "TBL", "top back left"),
    (16, "TBC", "top back center"),
    (17, "TBR", "top back right"),
    (29, "DL", "downmix left"),
    (30, "DR", "downmix right"),
    (31, "WL", "wide left"),
    (32, "WR", "wide right"),
    (33, "SDL", "surround direct left"),
    (34, "SDR", "surround direct right"),
    (35, "LFE2", "low frequency 2"),
    (36, "TSL", "top side left"),
    (37, "TSR", "top side right"),
    (38, "BFC", "bottom front center"),
    (39, "BFL", "bottom front left"),
    (40, "BFR", "bottom front right"),
    (41, "SSL", "side surround left"),
    (42, "SSR", "side surround right"),
    (43, "TTL", "top surround left"),
    (44, "TTR", "top surround right"),
    (61, "BIL", "binaural left"),
    (62, "BIR", "binaural right"),
    (-1, "NONE", "none"),
    (0x200, "UNSD", "unused"),
    (UNKNOWN, "UNK", "unknown"),
];

fn channel_name(id: i32, long: bool) -> String {
    if let Some(&(_, short, desc)) = CHANNELS.iter().find(|c| c.0 == id) {
        return if long { desc } else { short }.to_owned();
    }
    match (long, (AMBI..=0x7ff).contains(&id)) {
        (true, true) => format!("ambisonic ACN {}", id - AMBI),
        (false, true) => format!("AMBI{}", id - AMBI),
        (true, false) => format!("user {id}"),
        (false, false) => format!("USR{id}"),
    }
}
fn channel_id(name: &str) -> Option<i32> {
    if let Some(&id) = CHANNELS
        .iter()
        .find(|v| v.1 == name && v.0 >= 0)
        .map(|v| &v.0)
    {
        return Some(id);
    }
    if let Some(rest) = name.strip_prefix("AMBI") {
        return rest
            .parse::<i32>()
            .ok()
            .filter(|n| (0..=1023).contains(n))
            .map(|v| v + AMBI);
    }
    name.strip_prefix("USR")?
        .parse::<i32>()
        .ok()
        .filter(|&v| v >= 0)
}

unsafe fn export_name(buf: *mut c_char, size: usize, value: &str) -> i32 {
    if buf.is_null() && size > 0 {
        return EINVAL;
    }
    // SAFETY: 调用方提供 size 字节的缓冲区，返回长度包含结尾的零。
    unsafe { print(buf, size, value) + 1 }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_channel_name(buf: *mut c_char, size: usize, id: i32) -> i32 {
    // SAFETY: 仅写入所给的范围。
    unsafe { export_name(buf, size, &channel_name(id, false)) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_channel_description(buf: *mut c_char, size: usize, id: i32) -> i32 {
    // SAFETY: 仅写入所给的范围。
    unsafe { export_name(buf, size, &channel_name(id, true)) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_channel_from_string(name: *const c_char) -> i32 {
    if name.is_null() {
        return -1;
    }
    // SAFETY: 非空时调用方提供以零结尾的名称。
    unsafe { CStr::from_ptr(name) }
        .to_str()
        .ok()
        .and_then(channel_id)
        .unwrap_or(-1)
}

fn default_layout(n: i32) -> Layout {
    STANDARD.iter().find(|s| s.1.nb_channels == n).map_or(
        Layout {
            nb_channels: n,
            ..EMPTY
        },
        |s| s.1,
    )
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_channel_layout_default(out: *mut Layout, n: i32) {
    if !out.is_null() {
        // SAFETY: 初始化接口接受尚未初始化的可写布局。
        unsafe {
            out.write(default_layout(n));
        }
    }
}
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_channel_layout_from_mask(out: *mut Layout, mask: u64) -> i32 {
    if out.is_null() || mask == 0 {
        return EINVAL;
    }
    // SAFETY: 仅写入完整布局，不读取旧值。
    unsafe {
        out.write(native(mask));
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_channel_layout_standard(cursor: *mut *mut c_void) -> *const Layout {
    if cursor.is_null() {
        return null();
    }
    // SAFETY: 外部游标仅编码索引，不会被解引用为内存地址。
    unsafe {
        let n = (*cursor).addr();
        let Some(entry) = STANDARD.get(n) else {
            return null();
        };
        cursor.write(ptr::without_provenance_mut(n + 1));
        &entry.1
    }
}

fn custom_layout(n: i32) -> Result<Layout, i32> {
    if n <= 0 {
        return Err(EINVAL);
    }
    if n > MAX_CUSTOM {
        return Err(ENOMEM);
    }
    let p = av_calloc(n as usize, size_of::<Custom>()).cast::<Custom>();
    if p.is_null() {
        return Err(ENOMEM);
    }
    // SAFETY: 表包含 n 个已清零且对齐的条目，默认声道为未知。
    unsafe {
        for i in 0..n as usize {
            (*p.add(i)).id = UNKNOWN;
        }
    }
    Ok(Layout {
        order: 2,
        nb_channels: n,
        mask: p.expose_provenance() as u64,
        ..EMPTY
    })
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_channel_layout_custom_init(out: *mut Layout, n: i32) -> i32 {
    if out.is_null() {
        return EINVAL;
    }
    let layout = match custom_layout(n) {
        Ok(v) => v,
        Err(e) => return e,
    };
    // SAFETY: 为未初始化的输出布局交付表所有权。
    unsafe {
        out.write(layout);
    }
    0
}

fn custom_ptr(l: &Layout) -> *mut Custom {
    ptr::with_exposed_provenance_mut(l.mask as usize)
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_channel_layout_uninit(out: *mut Layout) {
    if out.is_null() {
        return;
    }
    // SAFETY: 调用方独占该已初始化布局，自定义表只在这里释放一次，opaque 不属于布局。
    unsafe {
        let old = out.replace(EMPTY);
        if old.order == 2 {
            av_free(custom_ptr(&old).cast());
        }
    }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_channel_layout_copy(
    out: *mut Layout,
    src: *const Layout,
) -> i32 {
    if out.is_null() || src.is_null() {
        return EINVAL;
    }
    if ptr::eq(out, src) {
        return 0;
    }
    // SAFETY: 两布局有效且互不重叠，源表可读。新表构造成功后才释放目标原有表。
    unsafe {
        let mut tmp = *src;
        if tmp.order == 2 {
            if tmp.mask == 0 {
                return EINVAL;
            }
            let new = match custom_layout(tmp.nb_channels) {
                Ok(v) => v,
                Err(e) => return e,
            };
            ptr::copy_nonoverlapping(custom_ptr(&tmp), custom_ptr(&new), tmp.nb_channels as usize);
            tmp.mask = new.mask;
        }
        av_channel_layout_uninit(out);
        out.write(tmp);
    }
    0
}

// 只读视图把自定义表的生命周期限制为外部布局的借用期。
struct View<'a> {
    layout: &'a Layout,
    entries: &'a [Custom],
}
impl<'a> View<'a> {
    unsafe fn get(p: *const Layout) -> Option<Self> {
        // SAFETY: 非空指针必须在视图存续期间指向只读布局。
        let layout = unsafe { p.as_ref() }?;
        let entries = if layout.order == 2 {
            if layout.mask == 0 || !(1..=MAX_CUSTOM).contains(&layout.nb_channels) {
                return None;
            }
            // SAFETY: 自定义布局由调用方保证有 nb_channels 个完整的有效条目。
            unsafe { std::slice::from_raw_parts(custom_ptr(layout), layout.nb_channels as usize) }
        } else {
            &[]
        };
        Some(Self { layout, entries })
    }
    fn valid(&self) -> bool {
        let l = self.layout;
        l.nb_channels > 0
            && match l.order {
                0 => true,
                1 => l.nb_channels == l.mask.count_ones() as i32,
                2 => self.entries.iter().all(|c| c.id != -1),
                3 => l.nb_channels > l.mask.count_ones() as i32,
                _ => false,
            }
    }
    fn channel(&self, mut index: usize) -> i32 {
        let l = self.layout;
        if l.nb_channels <= 0 || index >= l.nb_channels as usize {
            return -1;
        }
        match l.order {
            2 => return self.entries[index].id,
            3 => {
                let count = (l.nb_channels as usize).saturating_sub(l.mask.count_ones() as usize);
                if index < count {
                    return i32::try_from(index)
                        .ok()
                        .and_then(|v| v.checked_add(AMBI))
                        .unwrap_or(-1);
                }
                index -= count;
            }
            1 => {}
            _ => return -1,
        }
        let mut mask = l.mask;
        while mask != 0 {
            if index == 0 {
                return mask.trailing_zeros() as i32;
            }
            mask &= mask - 1;
            index -= 1;
        }
        -1
    }
    fn index(&self, id: i32) -> i32 {
        if id < 0 {
            return EINVAL;
        }
        let l = self.layout;
        if l.order == 2 {
            return self
                .entries
                .iter()
                .position(|c| c.id == id)
                .map_or(EINVAL, |n| n as i32);
        }
        if !matches!(l.order, 1 | 3) {
            return EINVAL;
        }
        let base = if l.order == 3 {
            l.nb_channels.saturating_sub(l.mask.count_ones() as i32)
        } else {
            0
        };
        if id >= AMBI && id - AMBI < base {
            return id - AMBI;
        }
        if id >= 64 || l.mask & (1 << id) == 0 {
            return EINVAL;
        }
        base + (l.mask & ((1 << id) - 1)).count_ones() as i32
    }
    fn named(&self) -> bool {
        self.entries.iter().any(|e| e.name[0] != 0)
    }
    fn ambi_count(&self) -> Option<i32> {
        let count = match self.layout.order {
            3 => self
                .layout
                .nb_channels
                .checked_sub(self.layout.mask.count_ones() as i32)?,
            2 => {
                let n = self
                    .entries
                    .iter()
                    .take_while(|e| (AMBI..=0x7ff).contains(&e.id))
                    .count();
                if self.entries[..n]
                    .iter()
                    .enumerate()
                    .any(|(i, e)| e.id != AMBI + i as i32)
                    || self.entries[n..]
                        .iter()
                        .any(|e| (AMBI..=0x7ff).contains(&e.id))
                {
                    return None;
                }
                n as i32
            }
            _ => return None,
        };
        if count <= 0 {
            return None;
        }
        let side = count.isqrt();
        (side * side == count).then_some(count)
    }
    fn mask(&self, start: usize) -> Option<u64> {
        let mut mask = 0;
        for e in self.entries.get(start..)? {
            if !(0..63).contains(&e.id) || mask >= 1u64 << e.id {
                return None;
            }
            mask |= 1u64 << e.id;
        }
        Some(mask)
    }
    fn canonical(&self) -> i32 {
        if self.layout.order != 2 || self.named() {
            return self.layout.order;
        }
        if self.entries.iter().all(|c| c.id == UNKNOWN) {
            return 0;
        }
        if self.mask(0).is_some() {
            return 1;
        }
        if self
            .ambi_count()
            .and_then(|n| self.mask(n as usize))
            .is_some()
        {
            return 3;
        }
        2
    }
    fn retype(&self, order: i32, flags: i32) -> Result<(Layout, i32), i32> {
        let l = self.layout;
        let mut out = Layout {
            order,
            nb_channels: l.nb_channels,
            opaque: l.opaque,
            ..EMPTY
        };
        let lossy = match order {
            0 => self.canonical() != 0,
            1 | 3 if l.order == 2 => {
                let start = if order == 3 {
                    self.ambi_count().ok_or(ENOSYS)? as usize
                } else {
                    0
                };
                out.mask = self.mask(start).ok_or(ENOSYS)?;
                self.named()
            }
            2 => {
                out.mask = custom_layout(l.nb_channels)?.mask;
                if l.order != 0 {
                    for i in 0..l.nb_channels as usize {
                        // SAFETY: 刚创建的自定义表有 nb_channels 个元素，尚未交付所有权。
                        unsafe {
                            (*custom_ptr(&out).add(i)).id = self.channel(i);
                        }
                    }
                }
                false
            }
            1 | 3 => return Err(ENOSYS),
            _ => return Err(EINVAL),
        };
        if lossy && flags & 1 != 0 {
            return Err(ENOSYS);
        }
        Ok((out, i32::from(lossy)))
    }
    fn describe(&self) -> Result<String, i32> {
        let l = self.layout;
        match l.order {
            0 => return Ok(format!("{} channels", l.nb_channels)),
            1 => {
                if let Some(s) = STANDARD.iter().find(|s| s.1.mask == l.mask) {
                    return Ok(s.0.to_owned());
                }
            }
            2 if !self.named() && matches!(self.canonical(), 1 | 3) => {
                let (v, _) = self.retype(self.canonical(), 0)?;
                return View {
                    layout: &v,
                    entries: &[],
                }
                .describe();
            }
            2 if self.ambi_count().is_some() => {
                let n = self.ambi_count().ok_or(EINVAL)?;
                let mut s = format!("ambisonic {}", n.isqrt() - 1);
                if n < l.nb_channels {
                    // 附加声道可能有名称或非标准排列，只借用尾部而不转移映射表。
                    let tail = Layout {
                        order: 2,
                        nb_channels: l.nb_channels - n,
                        ..EMPTY
                    };
                    let extra = View {
                        layout: &tail,
                        entries: &self.entries[n as usize..],
                    };
                    s.push('+');
                    s.push_str(&extra.describe()?);
                }
                return Ok(s);
            }
            2 => {}
            3 => {
                let n = self.ambi_count().ok_or(EINVAL)?;
                let mut s = format!("ambisonic {}", n.isqrt() - 1);
                if l.mask != 0 {
                    s.push('+');
                    s.push_str(
                        &View {
                            layout: &native(l.mask),
                            entries: &[],
                        }
                        .describe()?,
                    );
                }
                return Ok(s);
            }
            _ => return Err(EINVAL),
        }
        if !self.valid() {
            return Err(EINVAL);
        }
        let mut text = format!("{} channels (", l.nb_channels);
        for i in 0..l.nb_channels as usize {
            if i != 0 {
                text.push('+');
            }
            text.push_str(&channel_name(self.channel(i), false));
            if let Some(c) = self.entries.get(i).filter(|c| c.name[0] != 0) {
                let _ = write!(text, "@{}", String::from_utf8_lossy(c.label()));
            }
        }
        text.push(')');
        Ok(text)
    }
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_channel_layout_retype(
    p: *mut Layout,
    mut order: i32,
    flags: i32,
) -> i32 {
    // SAFETY: 借用只延续到构造新布局完成，之后才释放旧表。
    let Some(v) = (unsafe { View::get(p) }) else {
        return EINVAL;
    };
    if !v.valid() {
        return EINVAL;
    }
    if flags & 2 != 0 {
        order = v.canonical();
    }
    if order == v.layout.order {
        return 0;
    }
    let (next, ret) = match v.retype(order, flags) {
        Ok(res) => res,
        Err(e) => return e,
    };
    // SAFETY: 旧布局不再借用，目标可写，新布局接管独立的表。
    unsafe {
        av_channel_layout_uninit(p);
        p.write(next);
    }
    ret
}

fn ambisonic_extra(count: i32, extra: &Layout) -> Result<Layout, i32> {
    if extra.order != 2 {
        return Err(EINVAL);
    }
    // SAFETY: 附加布局由同一解析器创建，源表在复制结束前保持有效。
    // 新表首先存放 ACN 顺序的声道，然后完整复制附加声道编号和名称。
    unsafe {
        let view = View::get(extra).ok_or(EINVAL)?;
        if view.entries.iter().any(|e| (AMBI..=0x7ff).contains(&e.id)) {
            return Err(EINVAL);
        }
        let out = custom_layout(count.checked_add(extra.nb_channels).ok_or(EINVAL)?)?;
        let dst = custom_ptr(&out);
        for i in 0..count {
            (*dst.add(i as usize)).id = AMBI + i;
        }
        ptr::copy_nonoverlapping(
            view.entries.as_ptr(),
            dst.add(count as usize),
            view.entries.len(),
        );
        Ok(out)
    }
}

fn parse(text: &str, allow_ambi: bool) -> Result<Layout, i32> {
    if let Some(entry) = STANDARD.iter().find(|s| s.0 == text) {
        return Ok(entry.1);
    }
    if let Some(rest) = text.strip_prefix("ambisonic ") {
        if !allow_ambi {
            return Err(EINVAL);
        }
        let (order, extra) = rest
            .split_once('+')
            .map_or((rest, None), |(a, b)| (a, Some(b)));
        let count = order
            .parse::<i32>()
            .ok()
            .filter(|n| (0..=31).contains(n))
            .ok_or(EINVAL)?
            + 1;
        let mut l = Layout {
            order: 3,
            nb_channels: count * count,
            ..EMPTY
        };
        if let Some(extra) = extra {
            let mut ext = parse(extra, false)?;
            if ext.order != 1 {
                let combined = ambisonic_extra(l.nb_channels, &ext);
                // SAFETY: ext 在此函数内创建且不会再被使用。
                unsafe {
                    av_channel_layout_uninit(&mut ext);
                }
                return combined;
            }
            l.mask = ext.mask;
            l.nb_channels += ext.nb_channels;
        }
        return Ok(l);
    }
    if let Some(rest) = text
        .strip_suffix('c')
        .or_else(|| text.strip_suffix('C'))
        .or_else(|| text.strip_suffix(" channels"))
        && let Ok(n) = rest.parse::<i32>()
        && n > 0
    {
        if text.ends_with('c') {
            let l = default_layout(n);
            return if l.order == 1 { Ok(l) } else { Err(EINVAL) };
        }
        return Ok(Layout {
            nb_channels: n,
            ..EMPTY
        });
    }
    let numeric = if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16)
    } else if text.starts_with('0') {
        u64::from_str_radix(text, 8)
    } else {
        text.parse()
    };
    if let Ok(mask) = numeric
        && mask != 0
    {
        return Ok(native(mask));
    }
    let mut list = text;
    let mut expected = None;
    if let Some((n, rest)) = text.split_once(" channels (") {
        list = rest.strip_suffix(')').ok_or(EINVAL)?;
        expected = Some(n.parse::<usize>().map_err(|_| EINVAL)?);
    }
    let count = list.split('+').count();
    if count > MAX_CUSTOM as usize || expected.is_some_and(|n| n != count) {
        return Err(EINVAL);
    }
    let mut out = custom_layout(count as i32)?;
    for (i, item) in list.split('+').enumerate() {
        let (name, label) = item.split_once('@').unwrap_or((item, ""));
        let Some(id) = channel_id(name) else {
            // SAFETY: 回收本次解析创建的表，尚未交付调用方。
            unsafe {
                av_channel_layout_uninit(&mut out);
            }
            return Err(EINVAL);
        };
        // SAFETY: 通道数来自相同的分隔规则，名称最多占用十五个字节。
        unsafe {
            let entry = &mut *custom_ptr(&out).add(i);
            entry.id = id;
            let n = label.len().min(15);
            entry.name[..n].copy_from_slice(&label.as_bytes()[..n]);
        }
    }
    // SAFETY: 自定义表所有条目都已初始化，规范化时可能将其转换为原生掩码。
    unsafe {
        let code = av_channel_layout_retype(&mut out, 0, 2);
        if code < 0 {
            av_channel_layout_uninit(&mut out);
            return Err(code);
        }
    }
    Ok(out)
}

#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_channel_layout_from_string(
    out: *mut Layout,
    text: *const c_char,
) -> i32 {
    if out.is_null() || text.is_null() {
        return EINVAL;
    }
    // SAFETY: 字符串在本次调用中有效，输出布局尚未初始化。
    unsafe {
        out.write(EMPTY);
        let Ok(text) = CStr::from_ptr(text).to_str() else {
            return EINVAL;
        };
        match parse(text, true) {
            Ok(l) => {
                out.write(l);
                0
            }
            Err(e) => e,
        }
    }
}
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_channel_layout_describe(
    p: *const Layout,
    buf: *mut c_char,
    size: usize,
) -> i32 {
    // SAFETY: 布局和自定义表在调用期间有效，输出最多写入 size 字节。
    unsafe {
        let Some(v) = View::get(p) else {
            return EINVAL;
        };
        match v.describe() {
            Ok(text) => export_name(buf, size, &text),
            Err(e) => e,
        }
    }
}
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_channel_layout_check(p: *const Layout) -> i32 {
    // SAFETY: 布局及自定义表只读，允许空指针返回无效。
    i32::from(unsafe { View::get(p) }.is_some_and(|v| v.valid()))
}
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_channel_layout_compare(
    left: *const Layout,
    right: *const Layout,
) -> i32 {
    // SAFETY: 两个布局及其表在比较期内只读。
    let (Some(a), Some(b)) = (unsafe { (View::get(left), View::get(right)) }) else {
        return EINVAL;
    };
    if a.layout.nb_channels != b.layout.nb_channels {
        return 1;
    }
    let (x, y) = (a.layout.order, b.layout.order);
    if x == 0 || y == 0 {
        return i32::from(x != y);
    }
    if x == y && matches!(x, 1 | 3) {
        return i32::from(a.layout.mask != b.layout.mask);
    }
    if !a.valid() || !b.valid() {
        return EINVAL;
    }
    i32::from((0..a.layout.nb_channels as usize).any(|i| a.channel(i) != b.channel(i)))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_channel_layout_ambisonic_order(p: *const Layout) -> i32 {
    // SAFETY: 布局和表在查询期间有效。
    unsafe { View::get(p) }
        .and_then(|v| v.ambi_count())
        .map_or(EINVAL, |n| n.isqrt() - 1)
}
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_channel_layout_channel_from_index(
    p: *const Layout,
    index: u32,
) -> i32 {
    // SAFETY: 布局只读，通道索引由视图检查。
    unsafe { View::get(p) }.map_or(-1, |v| v.channel(index as usize))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_channel_layout_index_from_channel(p: *const Layout, id: i32) -> i32 {
    // SAFETY: 布局和表在查询期间有效。
    unsafe { View::get(p) }.map_or(EINVAL, |v| v.index(id))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_channel_layout_index_from_string(
    p: *const Layout,
    name: *const c_char,
) -> i32 {
    if name.is_null() {
        return EINVAL;
    }
    // SAFETY: 布局可读，名称是有效的零终止字符串。
    let (Some(v), Ok(text)) = (unsafe { (View::get(p), CStr::from_ptr(name).to_str()) }) else {
        return EINVAL;
    };
    if let Some((id, label)) = text.split_once('@') {
        let id = if id.is_empty() {
            None
        } else if let Some(id) = channel_id(id) {
            Some(id)
        } else {
            return EINVAL;
        };
        return v
            .entries
            .iter()
            .position(|c| {
                !label.is_empty() && c.label() == label.as_bytes() && id.is_none_or(|x| x == c.id)
            })
            .map_or(EINVAL, |i| i as i32);
    }
    channel_id(text).map_or(EINVAL, |id| v.index(id))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_channel_layout_channel_from_string(
    p: *const Layout,
    name: *const c_char,
) -> i32 {
    // SAFETY: 两次查询共用调用方的只读布局和名称。
    unsafe {
        let i = av_channel_layout_index_from_string(p, name);
        if i < 0 {
            -1
        } else {
            av_channel_layout_channel_from_index(p, i as u32)
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_channel_layout_subset(p: *const Layout, mask: u64) -> u64 {
    // SAFETY: 仅读取调用方提供的布局及自定义表。
    let Some(v) = (unsafe { View::get(p) }) else {
        return 0;
    };
    match v.layout.order {
        1 | 3 => v.layout.mask & mask,
        2 => {
            v.entries
                .iter()
                .filter(|c| (0..64).contains(&c.id))
                .fold(0, |m, c| m | (1 << c.id))
                & mask
        }
        _ => 0,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_channel_name_bprint(buf: *mut crate::bprint::Print, id: i32) {
    // SAFETY: 打印缓冲区由调用方独占，追加过程中临时字符串保持有效。
    unsafe { crate::bprint::append(buf, channel_name(id, false).as_bytes()) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_channel_description_bprint(buf: *mut crate::bprint::Print, id: i32) {
    // SAFETY: 调用方提供已初始化的打印缓冲区。
    unsafe { crate::bprint::append(buf, channel_name(id, true).as_bytes()) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_channel_layout_describe_bprint(
    p: *const Layout,
    buf: *mut crate::bprint::Print,
) -> i32 {
    // SAFETY: 本次调用期间布局及映射表可读，打印缓冲区可写。
    unsafe {
        if buf.is_null() {
            return EINVAL;
        }
        let Some(v) = View::get(p) else { return EINVAL };
        match v.describe() {
            Ok(text) => {
                crate::bprint::append(buf, text.as_bytes());
                0
            }
            Err(e) => e,
        }
    }
}

// 命令行路由仅保留声道编号与显示名称，解析过程不把自定义映射表的指针交给调用者。
pub(crate) fn audio_routes(text: &str) -> Option<(Vec<i32>, String)> {
    let mut layout = parse(text, false).ok()?;
    // SAFETY: 布局由本次解析独占，视图在释放前已经转换为自有数据。
    unsafe {
        let result = View::get(&layout)
            .filter(|_| (1..=64).contains(&layout.nb_channels))
            .and_then(|view| {
                let channels = (0..layout.nb_channels as usize)
                    .map(|i| view.channel(i).max(-1))
                    .collect();
                Some((channels, view.describe().ok()?))
            });
        av_channel_layout_uninit(&mut layout);
        result
    }
}

pub(crate) fn audio_route_label(id: i32) -> String {
    channel_name(if id < 0 { UNKNOWN } else { id }, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ambisonic_extra_channels_round_trip() {
        crate::avutil::isolated(|| {
            for (name, expected) in [
                ("ambisonic 1+FR+FL", "ambisonic 1+2 channels (FR+FL)"),
                ("ambisonic 2+FC@Foo", "ambisonic 2+1 channels (FC@Foo)"),
                ("ambisonic 1+stereo", "ambisonic 1+stereo"),
            ] {
                let mut l = parse(name, true).unwrap();
                // SAFETY: 自定义表仅由当前测试持有，视图结束后再释放布局。
                unsafe {
                    let text = View::get(&l).unwrap().describe().unwrap();
                    assert_eq!(text, expected);
                    let mut copy = parse(&text, true).unwrap();
                    assert_eq!(av_channel_layout_compare(&l, &copy), 0);
                    av_channel_layout_uninit(&mut copy);
                    av_channel_layout_uninit(&mut l);
                }
            }
            assert!(parse("ambisonic 2+AMBI1", true).is_err());
        });
    }
}

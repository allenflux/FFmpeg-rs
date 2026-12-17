//! Rust 1.99 起稳定的 C 可变参数接口。回调直接接收原始 va_list，允许上层自行格式化。
//! 内置格式化器处理常用 printf 整数、字符串、指针和浮点数。禁止通过 %n 写入内存。
use super::{av_gettime, av_log_get_flags, av_log_get_level, class};
use std::{
    ffi::{CStr, VaList, c_char, c_void},
    io::Write,
    sync::Mutex,
};

const LIMIT: usize = 65535;
type Callback = unsafe extern "C" fn(*mut c_void, i32, *const c_char, VaList<'_>);
static CALLBACK: Mutex<Option<Callback>> = Mutex::new(Some(av_log_default_callback));
struct State {
    prefix: bool,
    repeated: u64,
    previous: Vec<u8>,
}
static STANDARD: Mutex<State> = Mutex::new(State {
    prefix: true,
    repeated: 0,
    previous: Vec::new(),
});

fn level_name(level: i32) -> &'static str {
    match level {
        -8 => "quiet",
        0 => "panic",
        8 => "fatal",
        16 => "error",
        24 => "warning",
        32 => "info",
        40 => "verbose",
        48 => "debug",
        56 => "trace",
        _ => "",
    }
}

#[derive(Default)]
struct Format {
    left: bool,
    sign: bool,
    space: bool,
    alternate: bool,
    zero: bool,
    width: usize,
    precision: Option<usize>,
}

fn decimal(input: &mut &[u8], limit: usize) -> usize {
    let mut n = 0usize;
    while let [d @ b'0'..=b'9', tail @ ..] = *input {
        n = n
            .saturating_mul(10)
            .saturating_add(usize::from(*d - b'0'))
            .min(limit);
        *input = tail;
    }
    n
}
fn take(s: &mut &[u8], token: &[u8]) -> bool {
    if let Some(rest) = s.strip_prefix(token) {
        *s = rest;
        true
    } else {
        false
    }
}

unsafe fn parse(s: &mut &[u8], args: &mut VaList<'_>, limit: usize) -> Format {
    let mut f = Format::default();
    loop {
        match s.first() {
            Some(b'-') => f.left = true,
            Some(b'+') => f.sign = true,
            Some(b' ') => f.space = true,
            Some(b'0') => f.zero = true,
            Some(b'#') => f.alternate = true,
            _ => break,
        }
        *s = &s[1..];
    }
    // SAFETY: printf 中星号由调用者传入一个经整型提升的 int 参数。
    f.width = if take(s, b"*") {
        // SAFETY: 宽度由星号指定，仅读取相应的 int 实参。
        let width = unsafe { args.next_arg::<i32>() };
        f.left |= width < 0;
        (width.unsigned_abs() as usize).min(limit)
    } else {
        decimal(s, limit)
    };
    if take(s, b".") {
        f.precision = if take(s, b"*") {
            // SAFETY: 动态精度的实参类型必须为 int。
            usize::try_from(unsafe { args.next_arg::<i32>() })
                .ok()
                .map(|p| p.min(limit))
        } else {
            Some(decimal(s, limit))
        };
    }
    f
}

fn float(v: f64, kind: u8, precision: usize, alternate: bool) -> String {
    let p = precision.min(1024);
    let exp = if v == 0. { 0 } else { v.log10().floor() as i32 };
    let general = matches!(kind, b'g' | b'G');
    let scientific =
        matches!(kind, b'e' | b'E') || (general && (exp < -4 || exp >= p.max(1) as i32));
    let digits = if general {
        if scientific {
            p.max(1) - 1
        } else {
            (p.max(1) as i32 - exp - 1).clamp(0, 1024) as usize
        }
    } else {
        p
    };
    let mut text = if scientific {
        format!("{v:.digits$e}")
    } else {
        format!("{v:.digits$}")
    };
    let exponent = text.find('e').and_then(|i| {
        let e = text[i + 1..].parse::<i32>().ok();
        text.truncate(i);
        e
    });
    if general && !alternate && text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if alternate && v.is_finite() && !text.contains('.') {
        text.push('.')
    }
    if let Some(e) = exponent {
        text.push_str(&format!("e{e:+03}"))
    }
    if kind.is_ascii_uppercase() {
        text.make_ascii_uppercase()
    } else {
        text.make_ascii_lowercase()
    }
    text
}

// 输出容量与逻辑长度分开计算。短缓冲区及只计数模式下，即使宽度为数百万，
// 也不必为填充字符分配同样大的临时数组。
struct Text {
    data: Vec<u8>,
    limit: usize,
    total: usize,
}

impl Text {
    fn room(&mut self, count: usize) -> usize {
        self.total = self.total.saturating_add(count);
        let n = count.min(self.limit.saturating_sub(self.data.len()));
        if self.data.try_reserve(n).is_err() {
            self.limit = self.data.len();
            return 0;
        }
        n
    }
    fn put(&mut self, bytes: &[u8]) {
        let n = self.room(bytes.len());
        self.data.extend_from_slice(&bytes[..n]);
    }
    fn pad(&mut self, byte: u8, count: usize) {
        let n = self.room(count);
        self.data.resize(self.data.len() + n, byte);
    }
}

fn append(output: &mut Vec<u8>, s: &[u8]) {
    output.extend_from_slice(&s[..s.len().min(LIMIT - output.len())])
}

/// 调用者按 printf 的实参提升规则传入参数。未知格式立即停止，避免错误解释后续指针。
pub(crate) unsafe fn body(fmt: *const c_char, args: VaList<'_>) -> Vec<u8> {
    // SAFETY: 仅日志使用固定截断上限，达到上限后不再扫描剩余参数。
    unsafe { render(fmt, args, LIMIT, false).0 }
}

pub(crate) unsafe fn text(
    fmt: *const c_char,
    args: VaList<'_>,
    capacity: usize,
) -> (Vec<u8>, usize) {
    let budget = (crate::limits::memory_bytes() / 16).min(16 << 20);
    // SAFETY: 调用者保证实参和格式串一致。文本接口需要知道未截断时的长度。
    unsafe { render(fmt, args, capacity.min(budget), true) }
}

unsafe fn render(
    fmt: *const c_char,
    mut args: VaList<'_>,
    limit: usize,
    count_all: bool,
) -> (Vec<u8>, usize) {
    let mut out = Text {
        data: Vec::new(),
        total: 0,
        limit,
    };
    if fmt.is_null() {
        return (out.data, 0);
    }
    let max_field = if count_all { i32::MAX as usize } else { LIMIT };
    // SAFETY: 非空格式串在本次调用期间有效且以 NUL 结尾。
    let mut s = unsafe { CStr::from_ptr(fmt) }.to_bytes();
    while !s.is_empty() && (count_all || out.total < limit) {
        let n = s.iter().position(|b| *b == b'%').unwrap_or(s.len());
        out.put(&s[..n]);
        if n == s.len() {
            break;
        }
        s = &s[n + 1..];
        if take(&mut s, b"%") {
            out.put(b"%");
            continue;
        }
        // SAFETY: 按照格式串读取调用方匹配的宽度和精度实参。
        let f = unsafe { parse(&mut s, &mut args, max_field) };
        let size = if take(&mut s, b"ll")
            || take(&mut s, b"l")
            || take(&mut s, b"j")
            || take(&mut s, b"z")
            || take(&mut s, b"t")
        {
            8
        } else if take(&mut s, b"hh") {
            1
        } else if take(&mut s, b"h") {
            2
        } else {
            4
        };
        let Some((&kind, rest)) = s.split_first() else {
            break;
        };
        s = rest;
        let mut prefix = if f.sign {
            "+"
        } else if f.space {
            " "
        } else {
            ""
        };
        let mut zeros = 0usize;
        let mut string = None;
        let mut zero_pad = f.zero && !f.left;
        // SAFETY: 仅按已识别的长度修饰符和类型读入对应的实参；浮点数已提升为 double。
        let bytes = unsafe {
            match kind {
                b'c' if size == 4 => {
                    prefix = "";
                    zero_pad = false;
                    vec![args.next_arg::<i32>() as u8]
                }
                b's' if size == 4 => {
                    prefix = "";
                    zero_pad = false;
                    let p = args.next_arg::<*const c_char>();
                    let max = f.precision.unwrap_or(max_field).min(if count_all {
                        max_field
                    } else {
                        limit.saturating_sub(out.total)
                    });
                    string = Some(if p.is_null() {
                        &b"(null)"[..6.min(max)]
                    } else if count_all && f.precision.is_none() {
                        CStr::from_ptr(p).to_bytes()
                    } else {
                        // 带精度的 %s 可以是未补零字节串，最多读取指定长度。
                        let mut n = 0;
                        while n < max && p.add(n).read() != 0 {
                            n += 1;
                        }
                        std::slice::from_raw_parts(p.cast::<u8>(), n)
                    });
                    Vec::new()
                }
                b'p' => {
                    prefix = "0x";
                    format!("{:x}", args.next_arg::<*const c_void>().addr()).into_bytes()
                }
                b'd' | b'i' | b'u' | b'x' | b'X' | b'o' => {
                    let value = if matches!(kind, b'd' | b'i') {
                        let signed = match size {
                            8 => args.next_arg::<i64>(),
                            1 => args.next_arg::<i32>() as i8 as i64,
                            2 => args.next_arg::<i32>() as i16 as i64,
                            _ => i64::from(args.next_arg::<i32>()),
                        };
                        if signed < 0 {
                            prefix = "-"
                        }
                        signed.unsigned_abs()
                    } else {
                        prefix = "";
                        match size {
                            8 => args.next_arg::<u64>(),
                            1 => args.next_arg::<i32>() as u8 as u64,
                            2 => args.next_arg::<i32>() as u16 as u64,
                            _ => u64::from(args.next_arg::<u32>()),
                        }
                    };
                    if value != 0 && f.alternate {
                        prefix = match kind {
                            b'x' => "0x",
                            b'X' => "0X",
                            b'o' => "0",
                            _ => prefix,
                        }
                    }
                    let text = match kind {
                        b'x' => format!("{value:x}"),
                        b'X' => format!("{value:X}"),
                        b'o' => format!("{value:o}"),
                        _ => value.to_string(),
                    };
                    if let Some(p) = f.precision {
                        zero_pad = false;
                        zeros = p.saturating_sub(text.len());
                    }
                    // 八进制的 # 只要求首字符为零。精度已经补零时不再添加前缀，
                    // 数值和精度同时为零时仍要写出一个零。
                    let octal = kind == b'o' && f.alternate;
                    if octal && zeros > 0 {
                        prefix = "";
                    }
                    if value == 0 && f.precision == Some(0) && !octal {
                        Vec::new()
                    } else {
                        text.into_bytes()
                    }
                }
                b'f' | b'g' | b'e' | b'F' | b'G' | b'E' => {
                    let n = args.next_arg::<f64>();
                    if n.is_sign_negative() {
                        prefix = "-"
                    }
                    float(n.abs(), kind, f.precision.unwrap_or(6), f.alternate).into_bytes()
                }
                _ => {
                    out.put(b"[unsupported format]");
                    break;
                }
            }
        };
        let bytes = string.unwrap_or(&bytes);
        let remaining = f.width.saturating_sub(prefix.len() + bytes.len() + zeros);
        if !zero_pad && !f.left {
            out.pad(b' ', remaining)
        }
        out.put(prefix.as_bytes());
        out.pad(b'0', zeros + if zero_pad { remaining } else { 0 });
        out.put(bytes);
        if f.left {
            out.pad(b' ', remaining)
        }
    }
    (out.data, out.total)
}

unsafe fn context(ctx: *mut c_void) -> Vec<u8> {
    let mut name = Vec::new();
    // SAFETY: 同步回调期间外部对象及其父对象均遵守 AVClass 布局。
    unsafe {
        let Some(c) = class(ctx) else { return name };
        let mut emit = |obj: *mut c_void, cls: &super::LogClass| {
            let item = cls.item.map_or(cls.name, |f| f(obj));
            if !item.is_null() {
                append(&mut name, b"[");
                append(&mut name, CStr::from_ptr(item).to_bytes());
                append(&mut name, format!(" @ {obj:p}] ").as_bytes());
            }
        };
        // 原版只显示直接父级，不能递归遍历可能成环的对象图。
        if c.parent > 0 {
            let parent = ctx
                .cast::<u8>()
                .add(c.parent as usize)
                .cast::<*mut c_void>()
                .read_unaligned();
            if let Some(cls) = class(parent) {
                emit(parent, cls);
            }
        }
        emit(ctx, c);
    }
    name
}

fn line(label: &[u8], level: i32, data: &[u8], prefix: &mut bool) -> Vec<u8> {
    let mut msg = Vec::new();
    if *prefix {
        append(&mut msg, label);
        if level > -8 && av_log_get_flags() & 2 != 0 {
            append(&mut msg, format!("[{}] ", level_name(level)).as_bytes());
        }
    }
    append(&mut msg, data);
    if !msg.is_empty() {
        *prefix = matches!(data.last(), Some(b'\n' | b'\r'))
    }
    msg
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_log_format_line2(
    ctx: *mut c_void,
    level: i32,
    fmt: *const c_char,
    args: VaList<'_>,
    dst: *mut c_char,
    size: i32,
    print_prefix: *mut i32,
) -> i32 {
    if size < 0 || (size > 0 && dst.is_null()) || print_prefix.is_null() {
        return -22;
    }
    // SAFETY: 缓冲区大小由调用者提供，写入前预留结尾字节，前缀标志可独占更新。
    unsafe {
        let mut prefix = *print_prefix != 0;
        let msg = line(&context(ctx), level, &body(fmt, args), &mut prefix);
        *print_prefix = i32::from(prefix);
        if size > 0 {
            let n = msg.len().min(size as usize - 1);
            std::ptr::copy_nonoverlapping(msg.as_ptr(), dst.cast(), n);
            dst.add(n).write(0);
        }
        msg.len() as i32
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_log_format_line(
    ctx: *mut c_void,
    level: i32,
    fmt: *const c_char,
    args: VaList<'_>,
    dst: *mut c_char,
    size: i32,
    print_prefix: *mut i32,
) {
    // SAFETY: 沿用调用者的有效缓冲区、参数列表和前缀标志。
    unsafe {
        av_log_format_line2(ctx, level, fmt, args, dst, size, print_prefix);
    }
}

fn stamp() -> String {
    // 使用服务器 UTC 时钟，独立于宿主进程的时区和 locale。
    let time = av_gettime().max(0) / 1000;
    let sec = time / 1000;
    let mut s = String::new();
    if av_log_get_flags() & 8 != 0 {
        let days = sec / 86400 + 719468;
        let era = days / 146097;
        let d = days % 146097;
        let year = (d - d / 1460 + d / 36524 - d / 146096) / 365;
        let doy = d - (365 * year + year / 4 - year / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = year + era * 400 + i64::from(month <= 2);
        s = format!("{y:04}-{month:02}-{day:02} ");
    }
    s.push_str(&format!(
        "{:02}:{:02}:{:02}.{:03} ",
        sec / 3600 % 24,
        sec / 60 % 60,
        sec % 60,
        time % 1000
    ));
    s
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_log_default_callback(
    ctx: *mut c_void,
    level: i32,
    fmt: *const c_char,
    args: VaList<'_>,
) {
    let level = if level < 0 { level } else { level & 255 };
    if level > av_log_get_level() {
        return;
    }
    // SAFETY: 传入有效的 AVClass 对象或空指针，格式与参数类型匹配。
    let (label, data) = unsafe { (context(ctx), body(fmt, args)) };
    // 先调用可能重入的 item_name，再加锁更新连续行和重复消息计数。
    let mut state = STANDARD.lock().unwrap_or_else(|e| e.into_inner());
    let dated = state.prefix && level > -8 && av_log_get_flags() & 12 != 0;
    let mut msg = line(&label, level, &data, &mut state.prefix);
    if state.prefix
        && av_log_get_flags() & 1 != 0
        && !msg.is_empty()
        && msg == state.previous
        && !msg.ends_with(b"\r")
    {
        state.repeated = state.repeated.saturating_add(1);
        return;
    }
    let mut stderr = std::io::stderr().lock();
    if state.repeated > 0 {
        let _ = writeln!(stderr, "    Last message repeated {} times", state.repeated);
        state.repeated = 0;
    }
    state.previous.clone_from(&msg);
    if dated {
        let _ = stderr.write_all(stamp().as_bytes());
    }
    for b in &mut msg {
        if *b < 32 && !matches!(*b, b'\n' | b'\r' | b'\t') {
            *b = b'?';
        }
    }
    let _ = stderr.write_all(&msg);
}

#[unsafe(no_mangle)]
extern "C" fn av_log_set_callback(cb: Option<Callback>) {
    *CALLBACK.lock().unwrap_or_else(|e| e.into_inner()) = cb;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_vlog(
    ctx: *mut c_void,
    mut level: i32,
    fmt: *const c_char,
    args: VaList<'_>,
) {
    let cb = *CALLBACK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: 有效的类偏移指向对象内的整型字段。回调只借用当前作用域的参数列表。
    unsafe {
        if let Some(c) = class(ctx)
            && c.version >= 0x320f02
            && c.offset > 0
            && level >= 8
        {
            level = level.saturating_add(
                ctx.cast::<u8>()
                    .add(c.offset as usize)
                    .cast::<i32>()
                    .read_unaligned(),
            );
        }
        if let Some(callback) = cb {
            callback(ctx, level, fmt, args)
        }
    }
}
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn av_log(
    ctx: *mut c_void,
    level: i32,
    fmt: *const c_char,
    args: ...
) {
    // SAFETY: 调用者保证格式与传入的可变参数一一对应。
    unsafe { av_vlog(ctx, level, fmt, args) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_log_once(
    ctx: *mut c_void,
    first: i32,
    next: i32,
    state: *mut i32,
    fmt: *const c_char,
    args: ...
) {
    if state.is_null() {
        return;
    }
    // SAFETY: state 是调用者独占的可读写标志，参数列表转交一次。
    unsafe {
        av_vlog(ctx, if *state == 0 { first } else { next }, fmt, args);
        *state = 1;
    }
}

// 调用方可能逐段接收日志，保留基准的分段、标点和换行。这两条消息只交给日志回调。
const MISSING_FEATURE: &CStr = c" is not implemented. Update your FFmpeg version to the newest one from Git. If the problem still occurs, it means that your file has a feature which has not been implemented.\n";
const REQUEST_SAMPLE: &CStr = c"If you want to help, upload a sample of this file to https://streams.videolan.org/upload/ and contact the ffmpeg-devel mailing list. (ffmpeg-devel@ffmpeg.org)\n";

#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_report_missing_feature(
    ctx: *mut c_void,
    fmt: *const c_char,
    args: ...
) {
    // SAFETY: 保留上层注册的日志回调和原可变参数类型。
    unsafe {
        av_vlog(ctx, 24, fmt, args);
        av_log(ctx, 24, MISSING_FEATURE.as_ptr())
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_request_sample(ctx: *mut c_void, fmt: *const c_char, args: ...) {
    // SAFETY: 仅生成警告，不读取或上传用户媒体。
    unsafe {
        av_vlog(ctx, 24, fmt, args);
        av_log(ctx, 24, MISSING_FEATURE.as_ptr());
        av_log(ctx, 24, REQUEST_SAMPLE.as_ptr())
    }
}

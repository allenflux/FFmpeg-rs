// SPDX-License-Identifier: LGPL-2.1-or-later
//! libavutil 表达式与参数解析。常量、函数编号沿用调用者提供的顺序。
//! 表达式持有自己的寄存器及随机数状态。递归深度、节点数和单次求值步数均有限制，
//! 避免用户构造的 while、root 或嵌套 taylor 让服务线程永久占用处理器。
use crate::AVRational;
use std::{
    ffi::{CStr, CString, c_char, c_void},
    ptr,
};
mod calendar;
pub(crate) use calendar::duration;
mod expression;
mod number;
mod scan;
mod tx;
use expression::{Expression, Func1, Func2};
const EINVAL: i32 = -22;
const ENOMEM: i32 = -12;
type Fallible<T> = Result<T, i32>;
type Names = *const *const c_char;
unsafe fn text<'a>(p: *const c_char) -> Fallible<&'a str> {
    if p.is_null() {
        return Err(EINVAL);
    }
    // SAFETY: 输入以零结尾，调用方保证在本次解析期间有效。
    let s = unsafe { CStr::from_ptr(p) };
    if s.to_bytes().len() > 65536 {
        return Err(EINVAL);
    }
    s.to_str().map_err(|_| EINVAL)
}
unsafe fn names<'a>(p: Names) -> Fallible<Vec<&'a str>> {
    let mut result = vec![];
    if p.is_null() {
        return Ok(result);
    }
    // SAFETY: 名称表以空指针结束，不保存表中任何指针到表达式对象。
    unsafe {
        for i in 0..4096 {
            let name = *p.add(i);
            if name.is_null() {
                return Ok(result);
            }
            result.push(text(name)?)
        }
    }
    Err(EINVAL)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn av_expr_parse(
    out: *mut *mut Expression,
    s: *const c_char,
    constants: Names,
    unary: Names,
    funcs1: *const Option<Func1>,
    binary: Names,
    funcs2: *const Option<Func2>,
    offset: i32,
    log: *mut c_void,
) -> i32 {
    if out.is_null() {
        return EINVAL;
    }
    // SAFETY: 外部函数表长度对应名称表。表达式复制函数指针，所有参数名仅在编译时读取。
    let result = (|| unsafe {
        *out = ptr::null_mut();
        let names1 = names(unary)?;
        let names2 = names(binary)?;
        if (!names1.is_empty() && funcs1.is_null()) || (!names2.is_empty() && funcs2.is_null()) {
            return Err(EINVAL);
        }
        let mut f1 = Vec::new();
        let mut f2 = Vec::new();
        for (i, name) in names1.into_iter().enumerate() {
            f1.push((name, (*funcs1.add(i)).ok_or(EINVAL)?))
        }
        for (i, name) in names2.into_iter().enumerate() {
            f2.push((name, (*funcs2.add(i)).ok_or(EINVAL)?))
        }
        let expr = match Expression::compile_diagnosed(text(s)?, &names(constants)?, &f1, &f2) {
            Ok(expr) => expr,
            Err((code, msg)) => {
                if let Some(msg) = msg.and_then(|m| CString::new(m).ok()) {
                    crate::utility::log::av_log(
                        log,
                        16i32.saturating_add(offset),
                        c"%s".as_ptr(),
                        msg.as_ptr(),
                    );
                } else {
                    crate::utility::log::av_log(
                        log,
                        16i32.saturating_add(offset),
                        c"Invalid expression\n".as_ptr(),
                    );
                }
                return Err(code);
            }
        };
        *out = Box::into_raw(Box::new(expr));
        Ok(())
    })();
    match result {
        Err(e) => e,
        Ok(()) => 0,
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_expr_eval(
    expr: *mut Expression,
    values: *const f64,
    opaque: *mut c_void,
) -> f64 {
    // SAFETY: 已编译对象独占，常量值表按解析时的名称索引提供。未传入值表时禁止引用变量。
    unsafe {
        let Some(e) = expr.as_mut() else {
            return f64::NAN;
        };
        let vars = if values.is_null() {
            &[]
        } else {
            std::slice::from_raw_parts(values, e.required())
        };
        e.run(vars, opaque)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_expr_free(p: *mut Expression) {
    if !p.is_null() {
        // SAFETY: 调用者交还 av_expr_parse 唯一分配的表达式。
        unsafe { drop(Box::from_raw(p)) }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_expr_parse_and_eval(
    out: *mut f64,
    s: *const c_char,
    constants: Names,
    values: *const f64,
    unary: Names,
    funcs1: *const Option<Func1>,
    binary: Names,
    funcs2: *const Option<Func2>,
    opaque: *mut c_void,
    offset: i32,
    log: *mut c_void,
) -> i32 {
    if out.is_null() {
        return EINVAL;
    }
    // SAFETY: 编译、执行和释放在同一调用内完成，临时表达式不会泄露给外部。
    unsafe {
        let mut e = ptr::null_mut();
        let code = av_expr_parse(
            &mut e, s, constants, unary, funcs1, binary, funcs2, offset, log,
        );
        if code < 0 {
            *out = f64::NAN;
            return code;
        }
        *out = av_expr_eval(e, values, opaque);
        av_expr_free(e);
        if (*out).is_nan() { EINVAL } else { 0 }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_expr_count_func(
    p: *const Expression,
    counter: *mut u32,
    n: i32,
    arity: i32,
) -> i32 {
    if counter.is_null() || n <= 0 || !(0..=2).contains(&arity) {
        return EINVAL;
    }
    // SAFETY: 计数数组至少 n 个 unsigned，保留调用者已有计数。
    unsafe {
        let Some(e) = p.as_ref() else { return EINVAL };
        e.count(std::slice::from_raw_parts_mut(counter, n as usize), arity);
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_expr_count_vars(p: *const Expression, counter: *mut u32, n: i32) -> i32 {
    // SAFETY: 零元函数编号对应常量变量索引。
    unsafe { av_expr_count_func(p, counter, n, 0) }
}

pub(crate) struct Formula(Expression);
impl Formula {
    pub(crate) fn compile(s: &str, names: &[&str]) -> Fallible<Self> {
        Expression::compile(s, names, &[], &[]).map(Self)
    }
    pub(crate) fn evaluate(&mut self, values: &[f64]) -> Fallible<f64> {
        // SAFETY: 本库内部表达式不接受外部回调，不会使用 opaque。
        // 逐帧表达式采用更小的步数限制，避免每帧触发昂贵的嵌套求值。
        let n = unsafe { self.0.limited(values, ptr::null_mut(), 8192) };
        if n.is_finite() { Ok(n) } else { Err(EINVAL) }
    }
}

// 数值型命令行选项使用 av_strtod 的单位规则，不接受表达式。
pub(crate) fn literal(s: &str) -> Option<f64> {
    let (v, n) = number::number(s)?;
    (s.len() == n && v.is_finite()).then_some(v)
}
/// 与 av_expr_parse_and_eval 相同，允许内部模块按原版格式向指定日志上下文报错。
pub(crate) unsafe fn eval_logged(
    s: &str,
    constants: &[&str],
    values: &[f64],
    offset: i32,
    log: *mut c_void,
) -> Fallible<f64> {
    let mut expr = match Expression::compile_diagnosed(s, constants, &[], &[]) {
        Ok(expr) => expr,
        Err((code, msg)) => {
            // SAFETY: 仅把格式常量和有效 C 字符串传给外部或内置日志回调。
            unsafe {
                if let Some(msg) = msg.and_then(|m| CString::new(m).ok()) {
                    crate::utility::log::av_log(
                        log,
                        16i32.saturating_add(offset),
                        c"%s".as_ptr(),
                        msg.as_ptr(),
                    );
                } else {
                    crate::utility::log::av_log(
                        log,
                        16i32.saturating_add(offset),
                        c"Invalid expression\n".as_ptr(),
                    );
                }
            }
            return Err(code);
        }
    };
    // SAFETY: 内部表达式不注册外部回调，constants 与 values 一一对应。
    let v = unsafe { expr.run(values, ptr::null_mut()) };
    if v.is_nan() { Err(EINVAL) } else { Ok(v) }
}

pub(crate) fn value(s: &str) -> Fallible<f64> {
    Formula::compile(s, &[])?.evaluate(&[])
}
fn ratio_logged(
    s: &str,
    max: i32,
    offset: i32,
    log: *mut c_void,
    emit_log: bool,
) -> Fallible<AVRational> {
    if max <= 0 {
        return Err(EINVAL);
    }
    if let Some((n, d)) = s.split_once(':')
        && let (Ok(n), Ok(d)) = (n.trim_start().parse::<i32>(), d.trim_start().parse::<i32>())
    {
        return Ok(crate::utility::reduce(n.into(), d.into(), max.into()).0);
    }
    let n = if emit_log {
        // SAFETY: 比率表达式不含外部变量，log 由调用方保证在本次调用期间有效。
        unsafe { eval_logged(s, &[], &[], offset, log)? }
    } else {
        let mut e = Expression::compile(s, &[], &[], &[])?;
        // SAFETY: 比率表达式没有外部变量或回调。无穷值按原接口保留为 1/0。
        let n = unsafe { e.run(&[], ptr::null_mut()) };
        if n.is_nan() {
            return Err(EINVAL);
        }
        n
    };
    Ok(crate::utility::av_d2q(n, max))
}
pub(crate) fn video_rate(s: &str) -> Fallible<AVRational> {
    video_rate_logged(s, false)
}
pub(crate) fn video_rate_logged(s: &str, emit_log: bool) -> Fallible<AVRational> {
    // AV_LOG_MAX_OFFSET = AV_LOG_TRACE (56) - AV_LOG_QUIET (-8) = 64，静默默认回调但保留自定义回调记录。
    const MAX_OFFSET: i32 = 64;
    let (num, den) = match s {
        "ntsc" | "qntsc" | "sntsc" => (30000, 1001),
        "pal" | "qpal" | "spal" => (25, 1),
        "film" => (24, 1),
        "ntsc-film" => (24000, 1001),
        _ => {
            let mut q = ratio_logged(s, 1001000, MAX_OFFSET, ptr::null_mut(), emit_log)?;
            if q.num == 0 || q.den == 0 {
                q = ratio_logged(s, i32::MAX, MAX_OFFSET, ptr::null_mut(), emit_log)?
            }
            (q.num, q.den)
        }
    };
    if num <= 0 || den <= 0 {
        return Err(EINVAL);
    }
    Ok(AVRational { num, den })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_parse_ratio(
    out: *mut AVRational,
    s: *const c_char,
    max: i32,
    offset: i32,
    log: *mut c_void,
) -> i32 {
    if out.is_null() {
        return EINVAL;
    }
    // SAFETY: 传入字符串在解析期间有效，只有成功才修改目标有理数。
    unsafe {
        match text(s).and_then(|s| ratio_logged(s, max, offset, log, true)) {
            Ok(v) => {
                *out = v;
                0
            }
            Err(e) => e,
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_parse_video_rate(out: *mut AVRational, s: *const c_char) -> i32 {
    if out.is_null() {
        return EINVAL;
    }
    // SAFETY: 调用方提供一个可写的 AVRational。
    unsafe {
        match text(s).and_then(|s| video_rate_logged(s, true)) {
            Ok(v) => {
                *out = v;
                0
            }
            Err(e) => e,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hostile_expressions_are_bounded() {
        assert!(value("while(1,st(0,1))").is_err());
        assert!(value(&format!("{}1{}", "(".repeat(200), ")".repeat(200))).is_err());
        assert!(value(&"1+".repeat(50000)).is_err());
        assert_eq!(value("st(0,2);ld(0)^3").unwrap(), 8.);
    }
}

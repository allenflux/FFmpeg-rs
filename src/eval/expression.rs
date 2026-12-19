//! 表达式编译为按索引连接的紧凑节点表，销毁不依赖递归释放。执行保留短路语义。
use super::*;
use std::f64::consts::{E, PI};
pub(super) type Func1 = unsafe extern "C" fn(*mut c_void, f64) -> f64;
pub(super) type Func2 = unsafe extern "C" fn(*mut c_void, f64, f64) -> f64;
const MAX_NODES: usize = 4096;
const DEPTH: u8 = 100;
const STEPS: u32 = 1_000_000;
const MISSING: usize = usize::MAX;
#[derive(Clone, Copy)]
enum Op {
    Literal(f64),
    Variable(usize),
    Unary(usize, Func1),
    Binary(usize, Func2),
    Math(fn(f64) -> f64),
    Pair(fn(f64, f64) -> f64),
    Load,
    Store,
    Random,
    RandomIn,
    While,
    Taylor,
    Root,
    If(bool),
    Between,
    Clip,
    Lerp,
    Print,
}
fn builtin(name: &str) -> Option<(Op, usize, usize)> {
    let unary = |f| Some((Op::Math(f), 1, 1));
    let pair = |f| Some((Op::Pair(f), 2, 2));
    match name {
        "sinh" => unary(f64::sinh),
        "cosh" => unary(f64::cosh),
        "tanh" => unary(f64::tanh),
        "sin" => unary(f64::sin),
        "cos" => unary(f64::cos),
        "tan" => unary(f64::tan),
        "asin" => unary(f64::asin),
        "acos" => unary(f64::acos),
        "atan" => unary(f64::atan),
        "sqrt" => unary(f64::sqrt),
        "exp" => unary(f64::exp),
        "log" => unary(f64::ln),
        "abs" => unary(f64::abs),
        "round" => unary(f64::round),
        "floor" => unary(f64::floor),
        "ceil" => unary(f64::ceil),
        "trunc" => unary(f64::trunc),
        "isinf" => unary(|n| f64::from(n.is_infinite())),
        "isnan" => unary(|n| f64::from(n.is_nan())),
        "not" => unary(|n| f64::from(n == 0.)),
        "sgn" => unary(|n| f64::from(n > 0.) - f64::from(n < 0.)),
        "squish" => unary(|n| 1. / (1. + (4. * n).exp())),
        "gauss" => unary(|n| (-n * n / 2.).exp() / (2. * PI).sqrt()),
        "time" => unary(|_| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(f64::NAN, |d| d.as_micros() as f64 * 1e-6)
        }),
        "mod" => pair(|a, b| a - (a / b).floor() * b),
        "pow" => pair(f64::powf),
        "min" => pair(|a, b| if a < b { a } else { b }),
        "max" => pair(|a, b| if a > b { a } else { b }),
        "eq" => pair(|a, b| f64::from(a == b)),
        "gte" => pair(|a, b| f64::from(a >= b)),
        "gt" => pair(|a, b| f64::from(a > b)),
        "lt" => pair(|a, b| f64::from(a < b)),
        "lte" => pair(|a, b| f64::from(a <= b)),
        "hypot" => pair(f64::hypot),
        "atan2" => pair(f64::atan2),
        "gcd" => pair(|a, b| crate::av_gcd(a as i64, b as i64) as f64),
        "bitand" => pair(|a, b| {
            if a.is_nan() || b.is_nan() {
                f64::NAN
            } else {
                (a as i64 & b as i64) as f64
            }
        }),
        "bitor" => pair(|a, b| {
            if a.is_nan() || b.is_nan() {
                f64::NAN
            } else {
                (a as i64 | b as i64) as f64
            }
        }),
        "if" | "ifnot" => Some((Op::If(name == "ifnot"), 2, 3)),
        "random" => Some((Op::Random, 1, 1)),
        "randomi" => Some((Op::RandomIn, 3, 3)),
        "st" => Some((Op::Store, 2, 2)),
        "ld" => Some((Op::Load, 1, 1)),
        "while" => Some((Op::While, 2, 2)),
        "root" => Some((Op::Root, 2, 2)),
        "taylor" => Some((Op::Taylor, 2, 3)),
        "between" => Some((Op::Between, 3, 3)),
        "clip" => Some((Op::Clip, 3, 3)),
        "lerp" => Some((Op::Lerp, 3, 3)),
        "print" => Some((Op::Print, 1, 2)),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct Node {
    op: Op,
    children: [usize; 3],
    depth: u8,
    negative: bool,
}
struct Parser<'a> {
    text: &'a str,
    constants: &'a [&'a str],
    f1: &'a [(&'a str, Func1)],
    f2: &'a [(&'a str, Func2)],
    nodes: Vec<Node>,
    required: usize,
    diagnostic: Option<String>,
}
impl Parser<'_> {
    fn consume(&mut self, c: char) -> bool {
        if let Some(rest) = self.text.strip_prefix(c) {
            self.text = rest;
            true
        } else {
            false
        }
    }
    fn add(&mut self, op: Op, children: &[usize]) -> Fallible<usize> {
        if self.nodes.len() >= MAX_NODES {
            return Err(ENOMEM);
        }
        let depth = children
            .iter()
            .map(|&i| self.nodes[i].depth)
            .max()
            .unwrap_or(0)
            + 1;
        if depth > DEPTH {
            return Err(EINVAL);
        }
        let mut args = [MISSING; 3];
        args[..children.len()].copy_from_slice(children);
        self.nodes.try_reserve(1).map_err(|_| ENOMEM)?;
        self.nodes.push(Node {
            op,
            children: args,
            depth,
            negative: false,
        });
        Ok(self.nodes.len() - 1)
    }
    fn atom(&mut self, level: u8) -> Fallible<usize> {
        let start = self.text;
        if self.consume('(') {
            let id = self.expr(0, level + 1)?;
            if !self.consume(')') {
                self.diagnostic
                    .get_or_insert_with(|| format!("Missing ')' in '{start}'\n"));
                return Err(EINVAL);
            }
            return Ok(id);
        }
        if let Some((value, n)) = number::number(self.text) {
            self.text = &self.text[n..];
            return self.add(Op::Literal(value), &[]);
        }
        let n = self
            .text
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        if n == 0 {
            self.diagnostic
                .get_or_insert_with(|| format!("Undefined constant or missing '(' in '{start}'\n"));
            return Err(EINVAL);
        }
        let name = &self.text[..n];
        self.text = &self.text[n..];
        if !self.consume('(') {
            if let Some(i) = self.constants.iter().position(|s| *s == name) {
                self.required = self.required.max(i + 1);
                return self.add(Op::Variable(i), &[]);
            }
            let n = match name {
                "E" => E,
                "PI" => PI,
                "PHI" => (1. + 5f64.sqrt()) * 0.5,
                "QP2LAMBDA" => 118.,
                _ => {
                    self.diagnostic.get_or_insert_with(|| {
                        format!("Undefined constant or missing '(' in '{start}'\n")
                    });
                    return Err(EINVAL);
                }
            };
            return self.add(Op::Literal(n), &[]);
        }
        let (op, min, max) = builtin(name)
            .or_else(|| {
                self.f1
                    .iter()
                    .enumerate()
                    .find(|(_, entry)| entry.0 == name)
                    .map(|(i, &(_, f))| (Op::Unary(i, f), 1, 1))
            })
            .or_else(|| {
                self.f2
                    .iter()
                    .enumerate()
                    .find(|(_, entry)| entry.0 == name)
                    .map(|(i, &(_, f))| (Op::Binary(i, f), 2, 2))
            })
            .ok_or_else(|| {
                self.diagnostic
                    .get_or_insert_with(|| format!("Unknown function in '{start}'\n"));
                EINVAL
            })?;
        let mut args = [0; 3];
        let mut count = 0;
        loop {
            if count >= max {
                self.diagnostic
                    .get_or_insert_with(|| format!("Missing ')' or too many args in '{start}'\n"));
                return Err(EINVAL);
            }
            args[count] = self.expr(0, level + 1)?;
            count += 1;
            if self.consume(')') {
                break;
            }
            if !self.consume(',') {
                self.diagnostic
                    .get_or_insert_with(|| format!("Missing ')' or too many args in '{start}'\n"));
                return Err(EINVAL);
            }
        }
        if count < min {
            return Err(EINVAL);
        }
        self.add(op, &args[..count])
    }
    fn signed_atom(&mut self, level: u8) -> Fallible<(usize, bool)> {
        // 分贝前的负号在指数换算前生效。普通负号则等乘方运算完成后再应用。
        let db = self.text.starts_with('-')
            && number::decimal(self.text).is_some_and(|(_, i)| self.text[i..].starts_with("dB"));
        let minus = !db && self.consume('-');
        if !minus {
            self.consume('+');
        }
        Ok((self.atom(level)?, minus))
    }
    fn expr(&mut self, min: u8, level: u8) -> Fallible<usize> {
        if level >= DEPTH {
            return Err(EINVAL);
        }
        let (mut a, negative) = self.signed_atom(level)?;
        while self.consume('^') {
            let (b, minus) = self.signed_atom(level)?;
            self.nodes[b].negative ^= minus;
            a = self.add(Op::Pair(f64::powf), &[a, b])?;
        }
        self.nodes[a].negative ^= negative;
        loop {
            let (priority, f): (u8, fn(f64, f64) -> f64) = match self.text.as_bytes().first() {
                Some(b';') => (0, |_, b| b),
                Some(b'+' | b'-') => (1, |a, b| a + b),
                Some(b'*') => (2, |a, b| a * b),
                Some(b'/') => (2, |a, b| if b == 0. { a * f64::INFINITY } else { a / b }),
                _ => break,
            };
            if priority < min {
                break;
            }
            if priority != 1 {
                self.text = &self.text[1..]
            }
            let b = self.expr(priority + 1, level + 1)?;
            a = self.add(Op::Pair(f), &[a, b])?;
        }
        Ok(a)
    }
}

#[derive(Default, Clone, Copy)]
struct Generator {
    a: u64,
    b: u64,
    c: u64,
    index: u64,
}
impl Generator {
    fn next(&mut self) -> u64 {
        let n = self.a.wrapping_add(self.b).wrapping_add(self.index);
        self.index = self.index.wrapping_add(1);
        self.a = self.b ^ (self.b >> 11);
        self.b = self.c.wrapping_mul(9);
        self.c = self.c.rotate_left(24).wrapping_add(n);
        n
    }
    fn random(&mut self, seed: &mut f64) -> f64 {
        if self.index == 0 {
            let n = *seed as u64;
            *self = Self {
                a: n,
                b: n,
                c: n,
                index: 1,
            };
            for _ in 0..12 {
                self.next();
            }
        }
        *seed = self.next() as f64;
        *seed / (u64::MAX as f64)
    }
}
#[derive(Default)]
struct State {
    registers: [f64; 10],
    rng: [Generator; 10],
}
pub(super) struct Expression {
    nodes: Vec<Node>,
    root: usize,
    required: usize,
    state: State,
}
impl Expression {
    pub(super) fn compile(
        s: &str,
        constants: &[&str],
        f1: &[(&str, Func1)],
        f2: &[(&str, Func2)],
    ) -> Fallible<Self> {
        Self::compile_diagnosed(s, constants, f1, f2).map_err(|(code, _)| code)
    }
    pub(super) fn compile_diagnosed(
        s: &str,
        constants: &[&str],
        f1: &[(&str, Func1)],
        f2: &[(&str, Func2)],
    ) -> Result<Self, (i32, Option<String>)> {
        if s.len() > 65536 {
            return Err((EINVAL, None));
        }
        let input: String = s.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        let mut p = Parser {
            text: &input,
            constants,
            f1,
            f2,
            nodes: Vec::new(),
            required: 0,
            diagnostic: None,
        };
        let root = match p.expr(0, 0) {
            Ok(root) => root,
            Err(code) => return Err((code, p.diagnostic)),
        };
        if !p.text.is_empty() {
            return Err((
                EINVAL,
                Some(format!(
                    "Invalid chars '{}' at the end of expression '{}'\n",
                    p.text, input
                )),
            ));
        }
        Ok(Self {
            nodes: p.nodes,
            root,
            required: p.required,
            state: State::default(),
        })
    }
    pub(super) fn required(&self) -> usize {
        self.required
    }
    pub(super) fn count(&self, counters: &mut [u32], arity: i32) {
        let mut stack = vec![self.root];
        while let Some(index) = stack.pop() {
            let node = self.nodes[index];
            match (arity, node.op) {
                (0, Op::Variable(i)) | (1, Op::Unary(i, _)) | (2, Op::Binary(i, _)) => {
                    if let Some(x) = counters.get_mut(i) {
                        *x = x.wrapping_add(1)
                    }
                }
                _ => stack.extend(node.children.into_iter().filter(|&n| n != MISSING)),
            }
        }
    }
    pub(super) unsafe fn run(&mut self, vars: &[f64], opaque: *mut c_void) -> f64 {
        // SAFETY: 外部回调和常量数组由调用方在本次求值期间持有。
        unsafe { self.limited(vars, opaque, STEPS) }
    }
    pub(super) unsafe fn limited(&mut self, vars: &[f64], opaque: *mut c_void, steps: u32) -> f64 {
        if vars.len() < self.required {
            return f64::NAN;
        }
        let mut vm = Machine {
            nodes: &self.nodes,
            vars,
            state: &mut self.state,
            opaque,
            remaining: steps,
            prints: 0,
        };
        vm.eval(self.root).unwrap_or(f64::NAN)
    }
}
struct Machine<'a> {
    nodes: &'a [Node],
    vars: &'a [f64],
    state: &'a mut State,
    opaque: *mut c_void,
    remaining: u32,
    prints: u8,
}
fn slot(x: f64) -> usize {
    (x as usize).min(9)
}
impl Machine<'_> {
    fn eval(&mut self, index: usize) -> Fallible<f64> {
        self.remaining = self.remaining.checked_sub(1).ok_or(EINVAL)?;
        let node = self.nodes[index];
        let [a, b, c] = node.children;
        let value = match node.op {
            Op::Literal(n) => n,
            Op::Variable(i) => self.vars[i],
            Op::Math(f) => f(self.eval(a)?),
            Op::Pair(f) => f(self.eval(a)?, self.eval(b)?),
            Op::Unary(_, f) => {
                let x = self.eval(a)?;
                // SAFETY: 外部调用者保证在表达式生存期间回调指针有效且与 opaque 匹配。
                unsafe { f(self.opaque, x) }
            }
            Op::Binary(_, f) => {
                let x = self.eval(a)?;
                let y = self.eval(b)?;
                // SAFETY: 二元回调由解析时的同一张函数表提供。
                unsafe { f(self.opaque, x, y) }
            }
            Op::If(invert) => {
                if (self.eval(a)? != 0.) ^ invert {
                    self.eval(b)?
                } else if c != MISSING {
                    self.eval(c)?
                } else {
                    0.
                }
            }
            Op::Load => {
                let i = slot(self.eval(a)?);
                self.state.registers[i]
            }
            Op::Store => {
                let i = slot(self.eval(a)?);
                let n = self.eval(b)?;
                self.state.rng[i] = Generator::default();
                self.state.registers[i] = n;
                n
            }
            Op::Random | Op::RandomIn => {
                let (min, max) = if b == MISSING {
                    (0., 1.)
                } else {
                    (self.eval(b)?, self.eval(c)?)
                };
                let i = slot(self.eval(a)?);
                min + (max - min) * self.state.rng[i].random(&mut self.state.registers[i])
            }
            Op::While => {
                let mut v = f64::NAN;
                while self.eval(a)? != 0. {
                    v = self.eval(b)?
                }
                v
            }
            Op::Between => {
                let n = self.eval(a)?;
                f64::from(n >= self.eval(b)? && n <= self.eval(c)?)
            }
            Op::Clip => {
                let n = self.eval(a)?;
                let min = self.eval(b)?;
                let max = self.eval(c)?;
                if min <= max {
                    n.clamp(min, max)
                } else {
                    f64::NAN
                }
            }
            Op::Lerp => {
                let n = self.eval(a)?;
                n + (self.eval(b)? - n) * self.eval(c)?
            }
            Op::Print => {
                let n = self.eval(a)?;
                let level = if b == MISSING {
                    32
                } else {
                    self.eval(b)? as i32
                };
                if self.prints < 32 {
                    self.prints += 1;
                    // SAFETY: 固定格式只接受一个 double，限制每次求值的日志数量。
                    unsafe {
                        crate::utility::log::av_log(ptr::null_mut(), level, c"%f\n".as_ptr(), n)
                    }
                }
                n
            }
            Op::Taylor => {
                let x = self.eval(b)?;
                let i = if c == MISSING { 0 } else { slot(self.eval(c)?) };
                let saved = self.state.registers[i];
                let result = self.series(a, x, i);
                self.state.registers[i] = saved;
                result?
            }
            Op::Root => {
                let max = self.eval(b)?;
                let saved = self.state.registers[0];
                let result = self.root(a, max);
                self.state.registers[0] = saved;
                result?
            }
        };
        Ok(if node.negative { -value } else { value })
    }
    fn series(&mut self, a: usize, x: f64, i: usize) -> Fallible<f64> {
        let mut sum = 0.;
        let mut term = 1.;
        for j in 0..1000 {
            self.state.registers[i] = j as f64;
            let v = self.eval(a)?;
            let next = sum + term * v;
            if next == sum && v != 0. {
                break;
            }
            sum = next;
            term *= x / (j + 1) as f64
        }
        Ok(sum)
    }
    fn root(&mut self, a: usize, max: f64) -> Fallible<f64> {
        let (mut low, mut high) = (-1., -1.);
        let (mut left, mut right) = (-f64::MAX, f64::MAX);
        for i in -1i32..1024 {
            let x = if i < 255 {
                (i as u8).reverse_bits() as f64 * max / 255.
            } else {
                let step = max * 0.9f64.powi(i - 255);
                (if i & 2 != 0 { low } else { high }) + if i & 1 != 0 { -step } else { step }
            };
            self.state.registers[0] = x;
            let y = self.eval(a)?;
            if y <= 0. && y > left {
                low = x;
                left = y
            }
            if y >= 0. && y < right {
                high = x;
                right = y
            }
            if low >= 0. && high >= 0. {
                for _ in 0..1000 {
                    let mid = (low + high) * 0.5;
                    if mid == low || mid == high {
                        break;
                    }
                    self.state.registers[0] = mid;
                    let y = self.eval(a)?;
                    if y.is_nan() {
                        return Ok(y);
                    }
                    if y <= 0. {
                        low = mid
                    }
                    if y >= 0. {
                        high = mid
                    }
                }
                break;
            }
        }
        Ok(if -left < right { low } else { high })
    }
}

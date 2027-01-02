//! Random Rust programs that are well formed, end, and have no undefined behaviour: typed
//! expressions over integers, floats, tuples, arrays, structs, enums, `Option` and `Box`;
//! branches, loops with breaks, matches with guards; closures of every kind, trait objects,
//! generic functions, recursion; moves (conditional ones too), clones and drops; panics that
//! unwind through all of it.
//!
//! A case is a module `c<k>` with `pub fn run()`. What it does shows in `LOG`, a hash of every
//! value it notes and every drop, in order. Functions call later ones or themselves with a smaller
//! count, loops are counted, and every iteration and call spends `FUEL`, whose end unwinds the
//! case. Integers wrap, shifts mask, divisors are odd and indices are reduced, so nothing depends on
//! a build's checks.

use super::choices::Choices;

/// The generated crate's own items.
pub const PRELUDE: &str = r#"use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
pub static LOG: AtomicU64 = AtomicU64::new(0);
pub static FUEL: AtomicU64 = AtomicU64::new(0);
pub fn note(x: u64) { LOG.store((LOG.load(Relaxed).rotate_left(7) ^ x).wrapping_mul(0x9e37_79b9_7f4a_7c15), Relaxed); }
pub fn boom(x: u64) -> ! { note(x); resume_unwind(Box::new(x)) }
pub fn o() -> u64 { LOG.load(Relaxed) }
pub fn tick() { let f = FUEL.load(Relaxed); if f == 0 { boom(1) } FUEL.store(f - 1, Relaxed); }
pub trait Tr { const K: u64; fn w(&self) -> u64; fn twice(&self) -> u64 { self.w().wrapping_mul(2) ^ Self::K } }
pub trait Dy { fn d(&self) -> u64; }
impl<T: Tr> Dy for T { fn d(&self) -> u64 { self.w() ^ T::K } }
macro_rules! ints { ($($t:ty: $k:expr),*) => { $(impl Tr for $t { const K: u64 = $k; fn w(&self) -> u64 { *self as u64 } })* } }
ints!(u8: 1, u16: 2, u32: 3, u64: 4, i8: 5, i16: 6, i32: 7, i64: 8, usize: 9, u128: 10, i128: 11, bool: 12);
impl Tr for f64 { const K: u64 = 13; fn w(&self) -> u64 { if self.is_nan() { 7 } else { self.to_bits() } } }
impl Tr for f32 { const K: u64 = 14; fn w(&self) -> u64 { if self.is_nan() { 7 } else { self.to_bits() as u64 } } }
impl<T: Tr> Tr for Option<T> { const K: u64 = T::K + 100; fn w(&self) -> u64 { match self { Some(x) => x.w().rotate_left(3) ^ 1, None => 0 } } }
impl<T: Tr> Tr for Box<T> { const K: u64 = T::K + 200; fn w(&self) -> u64 { (**self).w() } }
impl<T: Tr> Tr for Vec<T> { const K: u64 = T::K + 300; fn w(&self) -> u64 { self.iter().fold(self.len() as u64, |a, x| a.rotate_left(9) ^ x.w()) } }
impl<T: Tr, const N: usize> Tr for [T; N] { const K: u64 = N as u64; fn w(&self) -> u64 { self.iter().fold(5, |a, x| a.rotate_left(9) ^ x.w()) } }
impl<A: Tr, B: Tr> Tr for (A, B) { const K: u64 = A::K ^ B::K; fn w(&self) -> u64 { self.0.w().rotate_left(11) ^ self.1.w() } }
/// A value whose drop shows.
pub struct D(pub u32);
impl Drop for D { fn drop(&mut self) { note(self.0 as u64 + 1000) } }
impl Clone for D { fn clone(&self) -> D { D(self.0.wrapping_add(1)) } }
impl Tr for D { const K: u64 = 15; fn w(&self) -> u64 { self.0 as u64 } }
pub fn sum<T: Tr>(x: &T, n: u32) -> u64 { let mut s = T::K; for i in 0..n % 5 { tick(); s = s.wrapping_mul(31) ^ x.w().wrapping_add(i as u64); } s }
pub fn pick<T: Tr>(a: T, b: T, c: bool) -> T { if c { a } else { b } }
pub fn case(run: fn()) -> u64 {
    LOG.store(0, Relaxed);
    FUEL.store(3000, Relaxed);
    if catch_unwind(run).is_err() { note(2); }
    LOG.load(Relaxed)
}
"#;

const INTS: [&str; 11] = ["u32", "u64", "i32", "u8", "i64", "i8", "u16", "i16", "usize", "u128", "i128"];

#[derive(Clone, PartialEq, Debug)]
enum Ty {
    Int(&'static str),
    Bool,
    Float(&'static str),
    /// a struct or enum of the case, by its place
    Item(usize),
    Tuple(Box<[Ty; 2]>),
    Array(Box<Ty>, usize),
    Option(Box<Ty>),
    Box(Box<Ty>),
    Vec(Box<Ty>),
    /// the value whose drop shows
    D,
}

impl Ty {
    fn name(&self) -> String {
        match self {
            Ty::Int(n) | Ty::Float(n) => n.to_string(),
            Ty::Bool => "bool".into(),
            Ty::Item(k) => format!("T{k}"),
            Ty::Tuple(t) => format!("({}, {})", t[0].name(), t[1].name()),
            Ty::Array(t, n) => format!("[{}; {n}]", t.name()),
            Ty::Option(t) => format!("Option<{}>", t.name()),
            Ty::Box(t) => format!("Box<{}>", t.name()),
            Ty::Vec(t) => format!("Vec<{}>", t.name()),
            Ty::D => "D".into(),
        }
    }
}

/// A struct (one unnamed variant) or an enum: each variant's fields.
struct Item {
    is_enum: bool,
    variants: Vec<Vec<Ty>>,
    copy: bool,
}

#[derive(Clone)]
struct Param {
    ty: Ty,
    /// "", "&" or "&mut "
    by: &'static str,
}

struct Sig {
    params: Vec<Param>,
    ret: Ty,
    recursive: bool,
}

struct Var {
    name: String,
    ty: Ty,
    mutable: bool,
    /// a parameter `&T` or `&mut T`: read and written through the reference, never moved
    by_ref: bool,
    moved: bool,
    /// borrowed by code around this point: neither moved nor written
    locked: u32,
    /// how many loops and closures were around its declaration
    level: u32,
}

struct Gen<'a, 'b> {
    c: &'a mut Choices<'b>,
    items: Vec<Item>,
    sigs: Vec<Sig>,
    /// the function being written; `sigs.len()` for `run`
    id: usize,
    vars: Vec<Var>,
    names: usize,
    level: u32,
    /// loops a `break` or `continue` can name here
    loops: u32,
    /// variables before this one are read only (a closure or a block inside an expression)
    writable_from: usize,
    /// `return` is allowed (not inside a closure)
    returns: Option<Ty>,
    /// statements and expressions this case may still make
    budget: u32,
    out: String,
    indent: usize,
    /// each type and function by its name, `run` last
    parts: Vec<(String, String)>,
}

pub fn program(c: &mut Choices, k: usize) -> String {
    let mut g = Gen { c, items: Vec::new(), sigs: Vec::new(), id: 0, vars: Vec::new(), names: 0, level: 0, loops: 0, writable_from: 0, returns: None, budget: 0, out: String::new(), indent: 1, parts: Vec::new() };
    // (each item of a list says whether one more follows: cutting an item's bytes cuts the item)
    while g.items.len() < 4 && g.c.chance(60) {
        g.item();
    }
    while g.sigs.len() < 4 && g.c.chance(60) {
        let recursive = g.c.chance(20);
        let mut params: Vec<Param> = if recursive { vec![Param { ty: Ty::Int("u32"), by: "" }] } else { Vec::new() };
        while params.len() < 4 && g.c.chance(60) {
            params.push(Param { ty: g.ty(2), by: ["", "", "&", "&mut "][g.c.below(4)] });
        }
        let ret = g.ty(2);
        g.sigs.push(Sig { params, ret, recursive });
    }
    let n = g.sigs.len();
    for id in 0..n {
        g.function(id);
        g.end_part(format!("g{id}"));
    }
    g.id = n;
    g.vars.clear();
    g.budget = 12 + g.c.below(60) as u32;
    g.line("pub fn run() {");
    g.body(8);
    g.line("}");
    g.end_part("run".to_string());
    format!("pub mod c{k} {{\n  use super::*;\n{}}}\n", reached(&g.parts))
}

/// The text of the parts `run` reaches (the last one), so a case that shrinks loses the types and
/// functions nothing names any more.
fn reached(parts: &[(String, String)]) -> String {
    let mut keep = vec![false; parts.len()];
    let mut todo = vec![parts.len() - 1];
    while let Some(k) = todo.pop() {
        if !std::mem::replace(&mut keep[k], true) {
            let words: Vec<&str> = parts[k].1.split(|c: char| !c.is_ascii_alphanumeric()).collect();
            todo.extend((0..parts.len()).filter(|&p| words.contains(&parts[p].0.as_str())));
        }
    }
    parts.iter().zip(keep).filter(|(_, keep)| *keep).map(|((_, text), _)| text.as_str()).collect()
}

impl Gen<'_, '_> {
    fn line(&mut self, text: &str) {
        for _ in 0..self.indent {
            self.out.push_str("  ");
        }
        self.out.push_str(text);
        self.out.push('\n');
    }

    /// What was written since the last part is `name`.
    fn end_part(&mut self, name: String) {
        self.parts.push((name, std::mem::take(&mut self.out)));
    }

    fn name(&mut self, p: &str) -> String {
        self.names += 1;
        format!("{p}{}", self.names)
    }

    // ---- types

    fn ty(&mut self, depth: u32) -> Ty {
        let items = self.items.len();
        match self.c.below(if depth == 0 { 7 } else { 13 }) {
            0..=3 => Ty::Int(self.c.pick(&INTS)),
            4 => Ty::Bool,
            5 => Ty::Float(self.c.pick(&["f64", "f32"])),
            6 => Ty::D,
            7 | 8 if items > 0 => Ty::Item(self.c.below(items)),
            7 | 9 => Ty::Tuple(Box::new([self.ty(depth - 1), self.ty(depth - 1)])),
            8 | 10 => Ty::Array(Box::new(self.ty(depth - 1)), 1 + self.c.below(4)),
            11 => Ty::Option(Box::new(self.ty(depth - 1))),
            _ if self.c.chance(50) => Ty::Vec(Box::new(self.ty(depth - 1))),
            _ => Ty::Box(Box::new(self.ty(depth - 1))),
        }
    }

    fn is_copy(&self, t: &Ty) -> bool {
        match t {
            Ty::Int(_) | Ty::Bool | Ty::Float(_) => true,
            Ty::Item(k) => self.items[*k].copy,
            Ty::Tuple(t) => t.iter().all(|t| self.is_copy(t)),
            Ty::Array(t, _) | Ty::Option(t) => self.is_copy(t),
            Ty::Box(_) | Ty::Vec(_) | Ty::D => false,
        }
    }

    fn item(&mut self) {
        let id = self.items.len();
        let is_enum = self.c.chance(50);
        let n = if is_enum { 1 + self.c.below(5) } else { 1 };
        let variants: Vec<Vec<Ty>> = (0..n).map(|_| (0..self.c.below(4)).map(|_| self.ty(1)).collect()).collect();
        let drops = self.c.chance(25);
        let copy = !drops && variants.iter().flatten().all(|t| self.is_copy(t));
        self.line(if copy { "#[derive(Clone, Copy)]" } else { "#[derive(Clone)]" });
        let types = |v: &[Ty]| v.iter().map(Ty::name).collect::<Vec<_>>();
        let names = |v: &[Ty]| (0..v.len()).map(|f| format!("a{f}")).collect::<Vec<_>>().join(", ");
        let hash = |v: &[Ty]| (0..v.len()).map(|f| format!(".rotate_left(5) ^ a{f}.w()")).collect::<Vec<_>>();
        if is_enum {
            let list: Vec<String> = variants.iter().enumerate().map(|(k, v)| if v.is_empty() { format!("V{k}") } else { format!("V{k}({})", types(v).join(", ")) }).collect();
            self.line(&format!("pub enum T{id} {{ {} }}", list.join(", ")));
        } else {
            let fields: Vec<String> = types(&variants[0]).iter().enumerate().map(|(k, t)| format!("pub f{k}: {t}")).collect();
            self.line(&format!("pub struct T{id} {{ {} }}", fields.join(", ")));
        }
        let arms: Vec<String> = variants.iter().enumerate().map(|(k, v)| {
            let start = format!("{}u64", k + 1);
            let sum = hash(v).iter().fold(start, |acc, h| format!("({acc}){h}"));
            match (is_enum, v.is_empty()) {
                (true, true) => format!("T{id}::V{k} => {sum}"),
                (true, false) => format!("T{id}::V{k}({}) => {sum}", names(v)),
                (false, _) => format!("T{id} {{ {} }} => {sum}", (0..v.len()).map(|f| format!("f{f}: a{f}")).collect::<Vec<_>>().join(", ")),
            }
        }).collect();
        self.line(&format!("impl Tr for T{id} {{ const K: u64 = {}; fn w(&self) -> u64 {{ match self {{ {} }} }} }}", 20 + id, arms.join(", ")));
        if drops {
            self.line(&format!("impl Drop for T{id} {{ fn drop(&mut self) {{ note(self.w() ^ {id}) }} }}"));
        }
        self.items.push(Item { is_enum, variants, copy });
        self.end_part(format!("T{id}"));
    }

    // ---- functions and statements

    fn function(&mut self, id: usize) {
        self.id = id;
        self.budget = 8 + self.c.below(24) as u32;
        self.vars.clear();
        let params = self.sigs[id].params.clone();
        let mut list = Vec::new();
        for p in params {
            let name = self.name("p");
            list.push(format!("{}{name}: {}{}", if p.by.is_empty() { "mut " } else { "" }, p.by, p.ty.name()));
            self.vars.push(Var { name, ty: p.ty, mutable: p.by != "&", by_ref: !p.by.is_empty(), moved: false, locked: 0, level: 0 });
        }
        let ret = self.sigs[id].ret.clone();
        let inline = self.c.pick(&["", "#[inline(never)] ", "#[inline(always)] "]);
        self.line(&format!("{inline}pub fn g{id}({}) -> {} {{", list.join(", "), ret.name()));
        self.indent += 1;
        self.line("tick();");
        self.indent -= 1;
        self.returns = Some(ret.clone());
        if self.sigs[id].recursive {
            // the count: read only, so every inner call has a smaller one
            self.vars[0].mutable = false;
            let n = self.vars[0].name.clone();
            self.indent += 1;
            let c = self.expr(&Ty::Bool, 1);
            self.line(&format!("if {n} > 0 && {c} {{"));
            self.level += 1;
            let args = self.args(id, Some(format!("{n} - 1")));
            self.level -= 1;
            self.line(&format!("  let r = {args}; note(r.w());"));
            self.line("}");
            self.indent -= 1;
        }
        self.body(5);
        self.indent += 1;
        let e = self.expr(&ret, 2);
        self.line(&e);
        self.indent -= 1;
        self.returns = None;
        self.line("}");
    }

    /// Up to `most` statements in a scope of their own.
    fn body(&mut self, most: usize) {
        let from = self.vars.len();
        self.indent += 1;
        let more = if self.id == self.sigs.len() && self.indent == 2 { 95 } else { 80 };
        for _ in 0..most {
            if self.budget == 0 || !self.c.chance(more) {
                break;
            }
            self.budget -= 1;
            self.statement();
        }
        self.indent -= 1;
        // (a function's own last expression still reads its variables)
        if self.indent > 1 {
            self.vars.truncate(from);
        }
    }

    fn block(&mut self, most: usize) {
        self.indent += 1;
        self.body(most);
        self.indent -= 1;
    }

    fn declare(&mut self, prefix: &str, ty: Ty, mutable: bool) -> String {
        let name = self.name(prefix);
        self.vars.push(Var { name: name.clone(), ty, mutable, by_ref: false, moved: false, locked: 0, level: self.level });
        name
    }

    fn statement(&mut self) {
        match self.c.below(20) {
            0 | 1 => {
                let t = self.ty(1);
                let e = self.expr(&t, 2);
                self.line(&format!("note(({e}).w());"));
            }
            2..=5 => {
                let t = self.ty(2);
                let e = self.expr(&t, 3);
                let name = self.declare("x", t.clone(), true);
                self.line(&format!("let mut {name}: {} = {e};", t.name()));
            }
            6..=8 => self.assign(),
            9 | 10 => {
                let c = self.expr(&Ty::Bool, 2);
                self.line(&format!("if {c} {{"));
                self.body(4);
                if self.c.chance(60) {
                    self.line("} else {");
                    self.body(4);
                }
                self.line("}");
            }
            11 | 12 => self.counted_loop(),
            13 => self.match_item(),
            14 => {
                let c = self.expr(&Ty::Bool, 2);
                let x = match (self.c.below(4), self.returns.clone()) {
                    (0, _) if self.loops > 0 => "break".to_string(),
                    (1, _) if self.loops > 0 => "continue".to_string(),
                    (2, Some(t)) => {
                        // the value is made only on this path, but what it moves is gone for the
                        // generator from here on
                        format!("return {}", self.expr(&t, 2))
                    }
                    _ => format!("boom({})", 10 + self.c.below(50)),
                };
                self.line(&format!("if {c} {{ {x} }}"));
            }
            15 => {
                // a value moved out and dropped early
                match self.movable() {
                    Some(k) => {
                        self.vars[k].moved = true;
                        let line = format!("drop({});", self.vars[k].name);
                        self.line(&line);
                    }
                    None => self.line("tick();"),
                }
            }
            16 => self.closure(),
            17 => {
                // unwinds end here at times
                let t = self.ty(1);
                let (writable, returns, loops) = (std::mem::replace(&mut self.writable_from, self.vars.len()), self.returns.take(), std::mem::take(&mut self.loops));
                self.level += 1;
                let (c, e) = (self.expr(&Ty::Bool, 1), self.expr(&t, 2));
                self.level -= 1;
                (self.writable_from, self.returns, self.loops) = (writable, returns, loops);
                self.line(&format!("note(catch_unwind(AssertUnwindSafe(|| {{ let d = D(3); if {c} {{ boom(4) }} ({e}).w() }})).unwrap_or(9));"));
            }
            18 => {
                self.line("{");
                self.body(4);
                self.line("}");
            }
            _ => self.collection(),
        }
    }

    fn counted_loop(&mut self) {
        if self.level >= 3 {
            return self.assign();
        }
        let n = 1 + self.c.below(6);
        let from = self.vars.len();
        self.level += 1;
        self.loops += 1;
        if self.c.chance(70) {
            let i = self.declare("i", Ty::Int("u32"), false);
            let range = match self.c.below(4) {
                0 | 1 => format!("0..{n}u32"),
                2 => format!("(0..{n}u32).rev()"),
                _ => format!("(0..={n}u32).step_by(2)"),
            };
            self.line(&format!("for {i} in {range} {{ tick();"));
        } else {
            let i = self.name("n");
            self.line(&format!("let mut {i} = {n}u32; while {i} > 0 {{ tick(); {i} -= 1;"));
        }
        self.body(5);
        self.line("}");
        self.level -= 1;
        self.loops -= 1;
        self.vars.truncate(from);
    }

    fn assign(&mut self) {
        let t = self.ty(1);
        let from = self.writable_from;
        // the value first: it may move the variable away
        let candidates: Vec<usize> = (from..self.vars.len()).filter(|&k| self.vars[k].mutable && !self.vars[k].moved && self.vars[k].locked == 0).collect();
        if candidates.is_empty() {
            let e = self.expr(&t, 2);
            return self.line(&format!("note(({e}).w());"));
        }
        let k = self.c.pick(&candidates);
        let (name, ty, by_ref) = (self.vars[k].name.clone(), self.vars[k].ty.clone(), self.vars[k].by_ref);
        let star = if by_ref { "*" } else { "" };
        self.vars[k].locked += 1;
        let line = match (&ty, self.c.below(3)) {
            (Ty::Int(n), 0 | 1) => {
                let e = self.expr(&ty, 2);
                let op = self.c.pick(&["wrapping_add", "wrapping_mul", "wrapping_sub"]);
                format!("{star}{name} = ({star}{name} as {n}).{op}({e});")
            }
            (Ty::Array(t, n), 0 | 1) => {
                let (e, i) = (self.expr(t, 2), self.expr(&Ty::Int("usize"), 1));
                format!("{name}[({i}) % {n}] = {e};")
            }
            (Ty::Tuple(t), 0 | 1) => {
                let f = self.c.below(2);
                let e = self.expr(&t[f], 2);
                format!("{name}.{f} = {e};")
            }
            (Ty::Item(id), 0 | 1) if !self.items[*id].is_enum && !self.items[*id].variants[0].is_empty() => {
                let f = self.c.below(self.items[*id].variants[0].len());
                let t = self.items[*id].variants[0][f].clone();
                let e = self.expr(&t, 2);
                format!("{name}.f{f} = {e};")
            }
            (Ty::Vec(t), 0) => {
                let e = self.expr(t, 2);
                format!("{name}.push({e});")
            }
            (Ty::Vec(_), 1) => format!("note({name}.pop().w());"),
            (Ty::Option(_), 0) => format!("note({name}.take().w());"),
            _ => {
                let e = self.expr(&ty, 2);
                if self.c.chance(25) {
                    format!("{{ let e = {e}; note(std::mem::replace(&mut {star}{name}, e).w()); }}")
                } else {
                    format!("{star}{name} = {e};")
                }
            }
        };
        self.vars[k].locked -= 1;
        self.line(&line);
    }

    /// `match` on an enum of the case (by reference or by value) or on an integer, with guards.
    fn match_item(&mut self) {
        let enums: Vec<usize> = (0..self.items.len()).filter(|&k| self.items[k].is_enum).collect();
        if enums.is_empty() || self.c.chance(25) {
            let e = self.expr(&Ty::Int("u32"), 2);
            self.line(&format!("match ({e}) % 7 {{"));
            for arm in ["0", "1 | 2", "3..=4"] {
                self.line(&format!("  {arm} => {{"));
                self.block(3);
                self.line("  }");
            }
            self.line("  _ => {}");
            return self.line("}");
        }
        let id = self.c.pick(&enums);
        let by_value = self.c.chance(40);
        let e = self.expr(&Ty::Item(id), 2);
        // (fields cannot move out of a type with a Drop: such a match is by reference)
        let variants = self.items[id].variants.clone();
        self.line(&format!("match {}({e}) {{", if by_value && self.items[id].copy { "" } else { "&" }));
        for (k, fields) in variants.iter().enumerate() {
            let names: Vec<String> = fields.iter().map(|_| self.name("m")).collect();
            let pattern = if names.is_empty() { format!("T{id}::V{k}") } else { format!("T{id}::V{k}({})", names.join(", ")) };
            let reads: Vec<String> = names.iter().map(|n| format!("note({n}.w());")).collect();
            if self.c.chance(30) {
                let c = self.expr(&Ty::Bool, 1);
                self.line(&format!("  {pattern} if {c} => {{ {} }}", reads.join(" ")));
            }
            self.line(&format!("  {pattern} => {{ {}", reads.join(" ")));
            self.block(3);
            self.line("  }");
        }
        self.line("}");
    }

    /// A closure made and called: Fn over borrows, FnMut over its own state, a boxed FnOnce.
    fn closure(&mut self) {
        let t = self.ty(1);
        let f = self.name("f");
        let kind = self.c.below(3);
        let state = (kind == 1).then(|| (self.name("s"), self.expr(&Ty::Int("u64"), 1)));
        // (a variable it captures by move is a clone made for it)
        let owned = (kind == 2).then(|| {
            let t = self.ty(1);
            (self.name("o"), self.expr(&t, 1), t)
        });
        let from = self.vars.len();
        let (writable, returns, loops) = (std::mem::replace(&mut self.writable_from, from), self.returns.take(), std::mem::take(&mut self.loops));
        self.level += 1;
        let a = self.declare("a", Ty::Int("u32"), false);
        let e = self.expr(&t, 3);
        self.level -= 1;
        self.vars.truncate(from);
        (self.writable_from, self.returns, self.loops) = (writable, returns, loops);
        let calls = [self.c.below(100), self.c.below(100)];
        self.line("{");
        match (state, owned) {
            (Some((s, init)), _) => {
                self.line(&format!("  let mut {s} = {init};"));
                self.line(&format!("  let mut {f} = |{a}: u32| {{ {s} = {s}.rotate_left(3) ^ {a} as u64; ({e}).w() }};"));
                self.line(&format!("  note({f}({})); note({f}({})); note({s});", calls[0], calls[1]));
            }
            (_, Some((o, init, t))) => {
                self.line(&format!("  let {o}: {} = {init};", t.name()));
                // it borrows the function's variables and owns its own
                self.line(&format!("  let {f}: Box<dyn FnOnce(u32) -> u64 + '_> = Box::new(|{a}: u32| {{ let {o} = {o}; ({e}).w() ^ {o}.w() }});"));
                self.line(&format!("  note({f}({}));", calls[0]));
            }
            _ => {
                self.line(&format!("  let {f} = |{a}: u32| -> {} {{ {e} }};", t.name()));
                self.line(&format!("  let r: &dyn Fn(u32) -> {} = &{f}; note({f}({}).w()); note(r({}).w());", t.name(), calls[0], calls[1]));
            }
        }
        self.line("}");
    }

    /// Iterators over a range, and a vector of trait objects.
    fn collection(&mut self) {
        let t = self.ty(1);
        let from = self.vars.len();
        let (writable, returns, loops) = (std::mem::replace(&mut self.writable_from, from), self.returns.take(), std::mem::take(&mut self.loops));
        self.level += 1;
        let i = self.declare("i", Ty::Int("u32"), false);
        let (e, c, other) = (self.expr(&t, 2), self.expr(&Ty::Bool, 1), self.expr(&Ty::Bool, 1));
        self.level -= 1;
        self.vars.truncate(from);
        (self.writable_from, self.returns, self.loops) = (writable, returns, loops);
        let n = 1 + self.c.below(6);
        if self.c.chance(50) {
            let v = self.declare("v", Ty::Vec(Box::new(t.clone())), true);
            self.line(&format!("let mut {v}: Vec<{}> = (0..{n}u32).filter(|&{i}| {c}).map(|{i}| {e}).collect();", t.name()));
        } else {
            self.line(&format!("{{ let v: Vec<Box<dyn Dy>> = (0..{n}u32).map(|{i}| if {c} {{ Box::new({e}) as Box<dyn Dy> }} else {{ Box::new({other}) }}).collect(); for x in v.iter().rev() {{ note(x.d()); }} }}"));
        }
    }

    // ---- expressions

    /// A variable that can move from here: not `Copy`, declared at this loop's level.
    fn movable(&mut self) -> Option<usize> {
        let found: Vec<usize> = (self.writable_from..self.vars.len()).filter(|&k| {
            let v = &self.vars[k];
            !v.moved && !v.by_ref && v.locked == 0 && v.level == self.level && !self.is_copy(&v.ty)
        }).collect();
        (!found.is_empty()).then(|| self.c.pick(&found))
    }

    /// A read of a variable of type `t`: its copy, its clone, or the variable moved.
    fn variable(&mut self, t: &Ty) -> Option<String> {
        let found: Vec<usize> = (0..self.vars.len()).filter(|&k| !self.vars[k].moved && self.vars[k].ty == *t).collect();
        if found.is_empty() {
            return None;
        }
        let k = self.c.pick(&found);
        let v = &self.vars[k];
        let name = v.name.clone();
        if self.is_copy(t) {
            return Some(if v.by_ref { format!("(*{name})") } else { name });
        }
        let movable = !v.by_ref && v.locked == 0 && v.level == self.level && k >= self.writable_from;
        if movable && self.c.chance(40) {
            self.vars[k].moved = true;
            return Some(name);
        }
        Some(format!("{name}.clone()"))
    }

    fn literal(&mut self, n: &str) -> String {
        let small = self.c.below(128);
        match self.c.below(8) {
            // what ran before decides: nothing folds it
            5.. => format!("(o() as {n})"),
            0..=2 => format!("{small}{n}"),
            3 => format!("{n}::MAX"),
            _ => format!("{n}::MIN"),
        }
    }

    /// An expression of type `t`.
    fn expr(&mut self, t: &Ty, depth: u32) -> String {
        if self.c.chance(45) {
            if let Some(v) = self.variable(t) {
                return v;
            }
        }
        if depth > 0 && self.budget > 0 && self.c.more() {
            self.budget -= 1;
            match self.c.below(12) {
                0 => {
                    let (c, a, b) = (self.expr(&Ty::Bool, depth - 1), self.expr(t, depth - 1), self.expr(t, depth - 1));
                    return format!("(if {c} {{ {a} }} else {{ {b} }})");
                }
                1 => {
                    if let Some(e) = self.call(t) {
                        return e;
                    }
                }
                2 => {
                    let (a, b, c) = (self.expr(t, depth - 1), self.expr(t, depth - 1), self.expr(&Ty::Bool, depth - 1));
                    return format!("pick::<{}>({a}, {b}, {c})", t.name());
                }
                3 => {
                    // a block with a value of its own, dropped before the result is used
                    let own = self.ty(1);
                    let init = self.expr(&own, depth - 1);
                    let from = self.vars.len();
                    let writable = std::mem::replace(&mut self.writable_from, from);
                    let x = self.declare("b", own.clone(), false);
                    let e = self.expr(t, depth - 1);
                    self.vars.truncate(from);
                    self.writable_from = writable;
                    return format!("{{ let {x}: {} = {init}; note({}); {e} }}", own.name(), self.c.below(100));
                }
                4 => {
                    // through an Option, as `?` and combinators do
                    let (c, a, b) = (self.expr(&Ty::Bool, depth - 1), self.expr(t, depth - 1), self.expr(t, depth - 1));
                    return format!("(if {c} {{ Some({a}) }} else {{ None }}).unwrap_or({b})");
                }
                _ => {}
            }
        }
        let next = depth.saturating_sub(1);
        match t {
            Ty::Int(n) => self.int(n, depth),
            Ty::Bool => self.boolean(depth),
            Ty::Float(n) => {
                if depth == 0 {
                    return format!("{}.{}{n}", self.c.below(200), self.c.pick(&["0", "5", "25"]));
                }
                match self.c.below(6) {
                    0 => format!("{}.5{n}", self.c.below(200)),
                    1 => {
                        let from = self.c.pick(&INTS);
                        format!("(({}) as {n})", self.expr(&Ty::Int(from), next))
                    }
                    2 => format!("(({}) as {n})", self.expr(&Ty::Float(if *n == "f64" { "f32" } else { "f64" }), next)),
                    _ => {
                        let (a, b) = (self.expr(t, next), self.expr(t, next));
                        format!("({a} {} {b})", self.c.pick(&["+", "-", "*", "/"]))
                    }
                }
            }
            Ty::D => format!("D({}u32)", self.c.below(256)),
            Ty::Tuple(t) => format!("({}, {})", self.expr(&t[0], next), self.expr(&t[1], next)),
            Ty::Array(t, n) => {
                if self.is_copy(t) && self.c.chance(30) {
                    return format!("[{}; {n}]", self.expr(t, next));
                }
                let list: Vec<String> = (0..*n).map(|_| self.expr(t, next)).collect();
                format!("[{}]", list.join(", "))
            }
            Ty::Option(t) => {
                if self.c.chance(70) {
                    format!("Some({})", self.expr(t, next))
                } else {
                    format!("None::<{}>", t.name())
                }
            }
            Ty::Box(t) => format!("Box::new({})", self.expr(t, next)),
            Ty::Vec(t) => {
                let list: Vec<String> = (0..self.c.below(4)).map(|_| self.expr(t, next)).collect();
                if list.is_empty() { format!("Vec::<{}>::new()", t.name()) } else { format!("vec![{}]", list.join(", ")) }
            }
            Ty::Item(id) => {
                let k = self.c.below(self.items[*id].variants.len());
                let fields = self.items[*id].variants[k].clone();
                let values: Vec<String> = fields.iter().map(|t| self.expr(t, next)).collect();
                if !self.items[*id].is_enum {
                    let fields: Vec<String> = values.iter().enumerate().map(|(f, v)| format!("f{f}: {v}")).collect();
                    // (parenthesised: a struct literal in a condition reads as its block)
                    format!("(T{id} {{ {} }})", fields.join(", "))
                } else if values.is_empty() {
                    format!("T{id}::V{k}")
                } else {
                    format!("T{id}::V{k}({})", values.join(", "))
                }
            }
        }
    }

    /// A place of integer type inside a variable: a field, an element.
    fn part(&mut self, n: &str) -> Option<String> {
        let mut found = Vec::new();
        for v in self.vars.iter().filter(|v| !v.moved) {
            match &v.ty {
                Ty::Tuple(t) => found.extend((0..2).filter(|&f| t[f] == Ty::Int(INTS.iter().find(|i| **i == n).unwrap())).map(|f| format!("{}.{f}", v.name))),
                Ty::Item(id) if !self.items[*id].is_enum => {
                    let fields = &self.items[*id].variants[0];
                    found.extend((0..fields.len()).filter(|&f| matches!(fields[f], Ty::Int(i) if i == n)).map(|f| format!("{}.f{f}", v.name)));
                }
                Ty::Array(t, len) if matches!(**t, Ty::Int(i) if i == n) => found.push(format!("{}[@ % {len}]", v.name)),
                _ => {}
            }
        }
        if found.is_empty() {
            return None;
        }
        let k = self.c.below(found.len());
        let place = found.swap_remove(k);
        Some(if place.contains('@') { place.replace('@', &format!("({})", self.expr(&Ty::Int("usize"), 1))) } else { place })
    }

    fn int(&mut self, n: &str, depth: u32) -> String {
        if self.c.chance(25) {
            if let Some(p) = self.part(n) {
                return p;
            }
        }
        if depth == 0 {
            return self.literal(n);
        }
        let t = Ty::Int(INTS.iter().find(|i| **i == n).unwrap());
        let next = depth - 1;
        match self.c.below(14) {
            0 => self.literal(n),
            1..=4 => {
                let op = self.c.pick(&["wrapping_add", "wrapping_sub", "wrapping_mul", "saturating_add", "saturating_sub"]);
                let (a, b) = (self.expr(&t, next), self.expr(&t, next));
                format!("(({a}) as {n}).{op}({b})")
            }
            5 | 6 => {
                let (a, b) = (self.expr(&t, next), self.expr(&t, next));
                format!("({a} {} {b})", self.c.pick(&["^", "&", "|"]))
            }
            7 => {
                let (a, b) = (self.expr(&t, next), self.expr(&Ty::Int("u32"), next));
                format!("(({a}) as {n}).{}({b})", self.c.pick(&["wrapping_shl", "wrapping_shr", "rotate_left"]))
            }
            8 => {
                let (a, b) = (self.expr(&t, next), self.expr(&t, next));
                format!("(({a}) as {n}).{}(({b}) | 1)", self.c.pick(&["wrapping_div", "wrapping_rem"]))
            }
            9 | 10 => {
                let from = self.c.pick(&INTS);
                format!("(({}) as {n})", self.expr(&Ty::Int(from), next))
            }
            11 => format!("(({}) as {n})", self.expr(&Ty::Float("f64"), next)),
            12 => {
                let of = self.ty(1);
                format!("(({}).{}() as {n})", self.expr(&of, next), self.c.pick(&["w", "twice"]))
            }
            _ => {
                let of = self.ty(1);
                let (e, k) = (self.expr(&of, next), self.expr(&Ty::Int("u32"), next));
                format!("(sum::<{}>(&{e}, {k}) as {n})", of.name())
            }
        }
    }

    fn boolean(&mut self, depth: u32) -> String {
        if depth == 0 {
            return self.c.pick(&["false", "true", "(o() % 2 == 0)", "(o() % 5 != 0)"]).to_string();
        }
        let next = depth - 1;
        match self.c.below(8) {
            0 => {
                let (a, b) = (self.expr(&Ty::Bool, next), self.expr(&Ty::Bool, next));
                format!("({a} {} {b})", self.c.pick(&["&&", "||", "^"]))
            }
            1 => format!("(!{})", self.expr(&Ty::Bool, next)),
            2 => {
                let t = Ty::Float("f64");
                let (a, b) = (self.expr(&t, next), self.expr(&t, next));
                format!("(({a}) {} ({b}))", self.c.pick(&["<", "<=", "=="]))
            }
            _ => {
                let t = Ty::Int(self.c.pick(&INTS));
                let (a, b) = (self.expr(&t, next), self.expr(&t, next));
                format!("(({a}) {} ({b}))", self.c.pick(&["<", "<=", ">", ">=", "==", "!="]))
            }
        }
    }

    /// A call of a later function that returns `t`.
    fn call(&mut self, t: &Ty) -> Option<String> {
        let first = if self.id == self.sigs.len() { 0 } else { self.id + 1 };
        let found: Vec<usize> = (first..self.sigs.len()).filter(|&k| self.sigs[k].ret == *t).collect();
        if found.is_empty() {
            // any function, for its effects
            if first >= self.sigs.len() || !self.c.chance(70) {
                return None;
            }
            let k = first + self.c.below(self.sigs.len() - first);
            let call = self.args(k, None);
            return Some(format!("{{ note(({call}).w()); {} }}", self.expr(t, 0)));
        }
        let k = self.c.pick(&found);
        Some(self.args(k, None))
    }

    /// The call of function `k`; `count` is a recursive call's first argument.
    fn args(&mut self, k: usize, count: Option<String>) -> String {
        let params = self.sigs[k].params.clone();
        let mut locked = Vec::new();
        let mut list = Vec::new();
        for (at, p) in params.iter().enumerate() {
            if at == 0 && self.sigs[k].recursive {
                let n = match &count {
                    Some(n) => n.clone(),
                    None => format!("({}) % 5", self.expr(&p.ty, 1)),
                };
                list.push(n);
                continue;
            }
            let place = (!p.by.is_empty() && self.c.chance(70)).then(|| {
                let write = p.by != "&";
                let from = if write { self.writable_from } else { 0 };
                (from..self.vars.len()).find(|&v| {
                    let v = &self.vars[v];
                    !v.moved && v.locked == 0 && v.ty == p.ty && (v.mutable || !write)
                })
            });
            match place.flatten() {
                Some(v) => {
                    // borrowed until the call: no later argument moves or writes it, and none reads
                    // what this one may write
                    self.vars[v].locked += 1;
                    if p.by != "&" {
                        self.vars[v].moved = true;
                    }
                    locked.push(v);
                    let star = if self.vars[v].by_ref { "*" } else { "" };
                    list.push(format!("{}{star}{}", p.by, self.vars[v].name));
                }
                None => {
                    let e = self.expr(&p.ty, 1);
                    list.push(if p.by.is_empty() { e } else { format!("{}{{ {e} }}", p.by) });
                }
            }
        }
        for v in locked {
            self.vars[v].locked -= 1;
            self.vars[v].moved = false;
        }
        format!("g{k}({})", list.join(", "))
    }
}

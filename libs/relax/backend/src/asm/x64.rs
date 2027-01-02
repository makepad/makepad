//! x86-64 instruction encoder for [`super`] (Intel syntax, the asm! default; AT&T with
//! `options(att_syntax)` / `.att_syntax`).
//!
//! Encodings follow LLVM's integrated assembler (what rustc uses): the oracle test in
//! tests_x64.rs assembles every supported form with clang and compares bytes.
//!
//! Deliberate differences from LLVM:
//! - Branches (jmp / jcc / call) to a label defined LATER or to a symbol always use the rel32
//!   form (the assembler is single pass; no relaxation). A backward label within rel8 range
//!   uses the short form, as LLVM does. `{disp32} jmp` in oracle sources forces LLVM's long form.
//! - VMRUN, VMLOAD and VMSAVE also accept `[rax]` (AT&T `(%rax)`) for the implicit RAX operand.
//!
//! AVX-512: the opmask instructions (`kmovw` ...) and the EVEX forms of [`evex_info`] (F, VL, BW,
//! DQ, VBMI, VBMI2) with `zmm0`..`zmm31`, `xmm16`..`xmm31`, write masks `{k1}`..`{k7}` / `{z}`
//! and `{1toN}` broadcasts. An instruction with a VEX form keeps it unless an operand needs
//! EVEX. Not supported: embedded rounding and `{sae}`, VSIB (gathers / scatters).

use super::{split_commas, Ctx, Encoder, FixKind, PReg, Tok, Value};

thread_local! {
    /// Where the legacy prefix statements (`lock`, `rep` ...) of the current instruction start.
    /// LLVM emits them after the segment / address-size / operand-size prefixes, so the byte
    /// emitters take them back and place them there.
    static PFX_START: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// The statement prefixes emitted since the instruction began (removed from the section).
fn take_pfx(ctx: &mut Ctx) -> Vec<u8> {
    match PFX_START.with(|c| c.take()) {
        Some(s) if (s as usize) < ctx.pos() as usize => ctx.bytes_mut().drain(s as usize..).collect(),
        _ => Vec::new(),
    }
}

const GPR64: [&str; 16] = ["rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15"];
const GPR32: [&str; 16] = ["eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi", "r8d", "r9d", "r10d", "r11d", "r12d", "r13d", "r14d", "r15d"];
const GPR16: [&str; 16] = ["ax", "cx", "dx", "bx", "sp", "bp", "si", "di", "r8w", "r9w", "r10w", "r11w", "r12w", "r13w", "r14w", "r15w"];
const GPR8: [&str; 16] = ["al", "cl", "dl", "bl", "spl", "bpl", "sil", "dil", "r8b", "r9b", "r10b", "r11b", "r12b", "r13b", "r14b", "r15b"];

/// A register by name (case-insensitive): the register, its width in bits (8, 16, 32, 64 for
/// integers; 128 xmm, 256 ymm, 512 zmm) and whether it is a high byte register (ah..bh, which
/// shares `PReg::int(0..=3)` with al..bl).
pub fn parse_reg(name: &str) -> Option<(PReg, u16, bool)> {
    let l = name.to_ascii_lowercase();
    let l = l.as_str();
    for (tab, bits) in [(&GPR64, 64u16), (&GPR32, 32), (&GPR16, 16), (&GPR8, 8)] {
        if let Some(n) = tab.iter().position(|x| *x == l) {
            return Some((PReg::int(n as u8), bits, false));
        }
    }
    match l {
        "ah" => return Some((PReg::int(0), 8, true)),
        "ch" => return Some((PReg::int(1), 8, true)),
        "dh" => return Some((PReg::int(2), 8, true)),
        "bh" => return Some((PReg::int(3), 8, true)),
        _ => {}
    }
    if let Some(rest) = l.strip_prefix('r') {
        if let Some(d) = rest.strip_suffix('l') {
            if let Ok(n) = d.parse::<u8>() {
                if (8..16).contains(&n) && d == n.to_string() {
                    return Some((PReg::int(n), 8, false));
                }
            }
        }
    }
    for (pre, bits) in [("xmm", 128u16), ("ymm", 256), ("zmm", 512)] {
        if let Some(d) = l.strip_prefix(pre) {
            if let Ok(n) = d.parse::<u8>() {
                if n < 32 && d == n.to_string() {
                    return Some((PReg::vec(n), bits, false));
                }
            }
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct R {
    n: u8,
    bits: u16,
    high: bool,
    vec: bool,
}

impl R {
    fn enc(&self) -> u8 {
        if self.high {
            self.n + 4
        } else {
            self.n
        }
    }
    fn rex8(&self) -> bool {
        self.bits == 8 && !self.high && !self.vec && (4..8).contains(&self.n)
    }
}

fn gpr(n: u8, bits: u16) -> R {
    R { n, bits, high: false, vec: false }
}

fn reg_of(t: &Tok) -> Option<R> {
    match t {
        Tok::Reg(p, m) => {
            if p.vec {
                let bits = match m {
                    Some('y') => 256,
                    Some('z') => 512,
                    _ => 128,
                };
                Some(R { n: p.n, bits, high: false, vec: true })
            } else {
                let (bits, high) = match m {
                    Some('l') => (8, false),
                    Some('h') => (8, true),
                    Some('x') => (16, false),
                    Some('e') => (32, false),
                    _ => (64, false),
                };
                Some(R { n: p.n, bits, high, vec: false })
            }
        }
        Tok::Ident(s) => parse_reg(s).map(|(p, bits, high)| R { n: p.n, bits, high, vec: p.vec }),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct M {
    size: u16,
    seg: u8,
    base: Option<R>,
    index: Option<(R, u8)>,
    rip: bool,
    disp: Value,
    /// an EVEX broadcast `{1toN}`: N (0 = none)
    bcst: u16,
}

#[derive(Clone, Debug)]
enum Op {
    R(R),
    M(M),
    I(Value),
    /// Opmask register `k0`..`k7`.
    K(u8),
    /// Control register `cr0`..`cr15`.
    Cr(u8),
    /// Debug register `dr0`..`dr7`.
    Dr(u8),
    /// Segment register (`es`=0, `cs`=1, `ss`=2, `ds`=3, `fs`=4, `gs`=5).
    Sreg(u8),
}

fn parse_cr(s: &str) -> Option<u8> {
    let l = s.to_ascii_lowercase();
    let d = l.strip_prefix("cr")?;
    let n = d.parse::<u8>().ok()?;
    (n < 16 && d == n.to_string()).then_some(n)
}

fn parse_dr(s: &str) -> Option<u8> {
    let l = s.to_ascii_lowercase();
    let d = l.strip_prefix("dr").or_else(|| l.strip_prefix("db"))?;
    let n = d.parse::<u8>().ok()?;
    (n < 8 && d == n.to_string()).then_some(n)
}

fn parse_k(s: &str) -> Option<u8> {
    let l = s.to_ascii_lowercase();
    let d = l.strip_prefix('k')?;
    let n = d.parse::<u8>().ok()?;
    (n < 8 && d == n.to_string()).then_some(n)
}

fn k_of(t: &Tok) -> Option<u8> {
    match t {
        Tok::Ident(s) => parse_k(s),
        _ => None,
    }
}

fn parse_sreg(s: &str) -> Option<u8> {
    Some(match s.to_ascii_lowercase().as_str() {
        "es" => 0,
        "cs" => 1,
        "ss" => 2,
        "ds" => 3,
        "fs" => 4,
        "gs" => 5,
        _ => return None,
    })
}

fn cr_of(t: &Tok) -> Option<u8> {
    match t {
        Tok::Ident(s) => parse_cr(s),
        _ => None,
    }
}

fn dr_of(t: &Tok) -> Option<u8> {
    match t {
        Tok::Ident(s) => parse_dr(s),
        _ => None,
    }
}

fn sreg_of(t: &Tok) -> Option<u8> {
    match t {
        Tok::Ident(s) => parse_sreg(s),
        _ => None,
    }
}

fn seg_prefix(s: &str) -> Option<u8> {
    Some(match s.to_ascii_lowercase().as_str() {
        "es" => 0x26,
        "cs" => 0x2e,
        "ss" => 0x36,
        "ds" => 0x3e,
        "fs" => 0x64,
        "gs" => 0x65,
        _ => return None,
    })
}

fn size_kw(s: &str) -> Option<u16> {
    Some(match s.to_ascii_lowercase().as_str() {
        "byte" => 8,
        "word" => 16,
        "dword" => 32,
        "qword" => 64,
        "tbyte" | "tword" => 80,
        "fword" => 48,
        "xmmword" | "oword" => 128,
        "ymmword" => 256,
        "zmmword" => 512,
        _ => return None,
    })
}

fn vadd(a: Value, b: Value) -> Result<Value, String> {
    Ok(match (a, b) {
        (Value::Const(x), Value::Const(y)) => Value::Const(x.wrapping_add(y)),
        (Value::Label(l, k), Value::Const(y)) | (Value::Const(y), Value::Label(l, k)) => Value::Label(l, k + y as i64),
        (Value::Sym(s, k), Value::Const(y)) | (Value::Const(y), Value::Sym(s, k)) => Value::Sym(s, k + y as i64),
        _ => return Err("unsupported combination of symbols in an address".to_string()),
    })
}

fn vneg(v: Value) -> Result<Value, String> {
    match v {
        Value::Const(x) => Ok(Value::Const(-x)),
        _ => Err("cannot subtract a symbol in an address".to_string()),
    }
}

fn mem_new() -> M {
    M { size: 0, seg: 0, base: None, index: None, rip: false, disp: Value::Const(0), bcst: 0 }
}

fn is_op(t: &Tok, c: u8) -> bool {
    t.is(c)
}

/// The inside of Intel `[ ... ]`.
fn parse_bracket(ctx: &Ctx, t: &[Tok], m: &mut M) -> Result<(), String> {
    let mut k = 0;
    let mut first = true;
    while k < t.len() {
        let mut neg = false;
        if is_op(&t[k], b'+') {
            k += 1;
        } else if is_op(&t[k], b'-') {
            neg = true;
            k += 1;
        } else if !first {
            return Err("invalid memory operand".to_string());
        }
        first = false;
        let mut e = k;
        let mut depth = 0i32;
        while e < t.len() {
            match &t[e] {
                Tok::Punct(b'(') => depth += 1,
                Tok::Punct(b')') => depth -= 1,
                Tok::Punct(b'+') | Tok::Punct(b'-') if depth == 0 && e > k => break,
                _ => {}
            }
            e += 1;
        }
        let term = &t[k..e];
        if term.is_empty() {
            return Err("invalid memory operand".to_string());
        }
        k = e;
        let one = |x: &Tok| reg_of(x);
        let (r_idx, scale): (Option<R>, Option<u8>) = if term.len() == 1 {
            (one(&term[0]), None)
        } else if term.len() == 3 && term[1].is(b'*') {
            match (one(&term[0]), &term[2], &term[0], one(&term[2])) {
                (Some(r), Tok::Int(s), _, _) => (Some(r), Some(*s as u8)),
                (None, _, Tok::Int(s), Some(r)) => (Some(r), Some(*s as u8)),
                _ => (None, None),
            }
        } else {
            (None, None)
        };
        let is_rip = matches!(term, [Tok::Ident(s)] if s.eq_ignore_ascii_case("rip"));
        if is_rip {
            if neg {
                return Err("invalid memory operand".to_string());
            }
            m.rip = true;
        } else if let Some(r) = r_idx {
            if neg {
                return Err("cannot subtract a register in an address".to_string());
            }
            if r.vec {
                return Err("vector index (VSIB) addressing is not supported".to_string());
            }
            match scale {
                Some(s) => {
                    if !matches!(s, 1 | 2 | 4 | 8) {
                        return Err("invalid scale in memory operand".to_string());
                    }
                    if m.index.is_some() {
                        return Err("invalid memory operand: two index registers".to_string());
                    }
                    m.index = Some((r, s));
                }
                None => {
                    if m.base.is_none() {
                        m.base = Some(r);
                    } else if m.index.is_none() {
                        m.index = Some((r, 1));
                    } else {
                        return Err("invalid memory operand: too many registers".to_string());
                    }
                }
            }
        } else {
            let mut i = 0;
            let mut v = ctx.expr(term, &mut i)?;
            if i != term.len() {
                return Err("invalid expression in memory operand".to_string());
            }
            if neg {
                v = vneg(v)?;
            }
            m.disp = vadd(std::mem::replace(&mut m.disp, Value::Const(0)), v)?;
        }
    }
    Ok(())
}

fn parse_imm(ctx: &Ctx, t: &[Tok]) -> Result<Value, String> {
    let mut i = 0;
    let v = ctx.expr(t, &mut i)?;
    if i != t.len() {
        return Err("invalid operand".to_string());
    }
    Ok(v)
}

fn parse_intel(ctx: &Ctx, t: &[Tok]) -> Result<Op, String> {
    let mut i = 0;
    let mut size = 0u16;
    if let Some(Tok::Ident(s)) = t.get(i) {
        if let Some(sz) = size_kw(s) {
            size = sz;
            i += 1;
            if matches!(t.get(i), Some(Tok::Ident(p)) if p.eq_ignore_ascii_case("ptr")) {
                i += 1;
            }
        }
    }
    if matches!(t.get(i), Some(Tok::Ident(p)) if p.eq_ignore_ascii_case("offset")) {
        return Ok(Op::I(parse_imm(ctx, &t[i + 1..])?));
    }
    let mut seg = 0u8;
    if let (Some(Tok::Ident(s)), Some(c)) = (t.get(i), t.get(i + 1)) {
        if c.is(b':') {
            if let Some(p) = seg_prefix(s) {
                seg = p;
                i += 2;
            }
        }
    }
    let rest = &t[i..];
    if rest.first().is_some_and(|x| x.is(b'[')) && rest.last().is_some_and(|x| x.is(b']')) {
        let mut m = mem_new();
        m.size = size;
        m.seg = seg;
        parse_bracket(ctx, &rest[1..rest.len() - 1], &mut m)?;
        return Ok(Op::M(m));
    }
    if size == 0 && seg == 0 {
        if rest.len() == 1 {
            if let Some(r) = reg_of(&rest[0]) {
                return Ok(Op::R(r));
            }
            if let Some(cr) = cr_of(&rest[0]) {
                return Ok(Op::Cr(cr));
            }
            if let Some(dr) = dr_of(&rest[0]) {
                return Ok(Op::Dr(dr));
            }
            if let Some(sr) = sreg_of(&rest[0]) {
                return Ok(Op::Sreg(sr));
            }
            if let Some(k) = k_of(&rest[0]) {
                return Ok(Op::K(k));
            }
        }
        if rest.len() == 2 && rest[0].is(b'%') {
            if let Some(r) = reg_of(&rest[1]) {
                return Ok(Op::R(r));
            }
            if let Some(cr) = cr_of(&rest[1]) {
                return Ok(Op::Cr(cr));
            }
            if let Some(dr) = dr_of(&rest[1]) {
                return Ok(Op::Dr(dr));
            }
            if let Some(sr) = sreg_of(&rest[1]) {
                return Ok(Op::Sreg(sr));
            }
            if let Some(k) = k_of(&rest[1]) {
                return Ok(Op::K(k));
            }
        }
        return Ok(Op::I(parse_imm(ctx, rest)?));
    }
    // `dword ptr sym` / `fs:8`: an absolute address
    let mut m = mem_new();
    m.size = size;
    m.seg = seg;
    m.disp = parse_imm(ctx, rest)?;
    Ok(Op::M(m))
}

/// `$` immediates arrive either as Ident("$...") or Punct('$') + expression.
fn att_imm(ctx: &Ctx, t: &[Tok]) -> Result<Option<Value>, String> {
    match t.first() {
        Some(Tok::Punct(b'$')) => Ok(Some(parse_imm(ctx, &t[1..])?)),
        Some(Tok::Ident(s)) if s.starts_with('$') => {
            let rest = &s[1..];
            if rest.is_empty() {
                return Ok(Some(parse_imm(ctx, &t[1..])?));
            }
            let mut v = t.to_vec();
            v[0] = Tok::Ident(rest.to_string());
            // a number lexed into the identifier
            if let Some(n) = parse_num(rest) {
                v[0] = Tok::Int(n);
            }
            Ok(Some(parse_imm(ctx, &v)?))
        }
        _ => Ok(None),
    }
}

fn parse_num(s: &str) -> Option<i128> {
    let (radix, d) = if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        (16, h)
    } else if let Some(b) = s.strip_prefix("0b") {
        (2, b)
    } else if s.len() > 1 && s.starts_with('0') {
        (8, &s[1..])
    } else {
        (10, s)
    };
    i128::from_str_radix(d, radix).ok()
}

fn parse_att(ctx: &Ctx, t: &[Tok], branch: bool) -> Result<Op, String> {
    let mut t = t;
    if t.first().is_some_and(|x| x.is(b'*')) {
        t = &t[1..];
    }
    if let Some(v) = att_imm(ctx, t)? {
        return Ok(Op::I(v));
    }
    if t.len() == 2 && t[0].is(b'%') {
        if let Some(r) = reg_of(&t[1]) {
            return Ok(Op::R(r));
        }
        if let Some(cr) = cr_of(&t[1]) {
            return Ok(Op::Cr(cr));
        }
        if let Some(dr) = dr_of(&t[1]) {
            return Ok(Op::Dr(dr));
        }
        if let Some(sr) = sreg_of(&t[1]) {
            return Ok(Op::Sreg(sr));
        }
        if let Some(k) = k_of(&t[1]) {
            return Ok(Op::K(k));
        }
    }
    if t.len() == 1 {
        if let Some(r @ R { .. }) = reg_of(&t[0]) {
            if matches!(t[0], Tok::Reg(..)) {
                return Ok(Op::R(r));
            }
        }
    }
    let mut m = mem_new();
    let mut i = 0;
    if t.len() >= 4 && t[0].is(b'%') && t[2].is(b':') {
        if let Tok::Ident(s) = &t[1] {
            if let Some(p) = seg_prefix(s) {
                m.seg = p;
                i = 3;
            }
        }
    }
    let rest = &t[i..];
    let mut disp_end = rest.len();
    let mut paren: Option<&[Tok]> = None;
    if rest.last().is_some_and(|x| x.is(b')')) {
        let mut depth = 0;
        let mut k = rest.len();
        while k > 0 {
            k -= 1;
            match &rest[k] {
                Tok::Punct(b')') => depth += 1,
                Tok::Punct(b'(') => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        let inner = &rest[k + 1..rest.len() - 1];
        let looks = inner.first().is_some_and(|x| x.is(b'%') || x.is(b',') || matches!(x, Tok::Reg(..)));
        if looks {
            paren = Some(inner);
            disp_end = k;
        }
    }
    if paren.is_none() && branch && m.seg == 0 {
        return Ok(Op::I(parse_imm(ctx, rest)?));
    }
    if disp_end > 0 {
        m.disp = parse_imm(ctx, &rest[..disp_end])?;
    }
    if let Some(inner) = paren {
        let parts = split_commas(inner);
        let reg = |p: &[Tok]| -> Result<Option<R>, String> {
            if p.is_empty() {
                return Ok(None);
            }
            if p.len() == 2 && p[0].is(b'%') {
                if let Tok::Ident(s) = &p[1] {
                    if s.eq_ignore_ascii_case("rip") {
                        return Ok(None);
                    }
                }
                return reg_of(&p[1]).map(Some).ok_or_else(|| "invalid register in memory operand".to_string());
            }
            if p.len() == 1 {
                return reg_of(&p[0]).map(Some).ok_or_else(|| "invalid register in memory operand".to_string());
            }
            Err("invalid memory operand".to_string())
        };
        let is_rip = parts.first().is_some_and(|p| p.len() == 2 && p[0].is(b'%') && matches!(&p[1], Tok::Ident(s) if s.eq_ignore_ascii_case("rip")));
        if is_rip {
            m.rip = true;
        } else {
            m.base = reg(parts.first().copied().unwrap_or(&[]))?;
        }
        if let Some(ip) = parts.get(1) {
            if let Some(r) = reg(ip)? {
                let mut s = 1u8;
                if let Some(sp) = parts.get(2) {
                    s = match parse_imm(ctx, sp)? {
                        Value::Const(k) if matches!(k, 1 | 2 | 4 | 8) => k as u8,
                        _ => return Err("invalid scale in memory operand".to_string()),
                    };
                }
                m.index = Some((r, s));
            }
        }
    }
    Ok(Op::M(m))
}

// ---------------------------------------------------------------- byte emission

#[derive(Clone, Copy, Default)]
struct F {
    /// mandatory prefix (0x66 / 0xf2 / 0xf3) and the operand-size prefix
    pfx: u8,
    p66: bool,
    w: bool,
    map: u8,
    op: u8,
    rex8: bool,
    high: bool,
}

fn f1(op: u8) -> F {
    F { op, ..F::default() }
}
fn f0f(op: u8) -> F {
    F { op, map: 1, ..F::default() }
}

fn konst(v: &Value) -> Result<i128, String> {
    match v {
        Value::Const(k) => Ok(*k),
        _ => Err("a symbol is not allowed as an immediate here".to_string()),
    }
}

fn imm_le(v: i128, n: usize) -> Result<Vec<u8>, String> {
    let bits = n * 8;
    let lo = -(1i128 << (bits - 1));
    let hi = (1i128 << bits) - 1;
    if v < lo || v > hi {
        return Err(format!("immediate {} out of range for {} bytes", v, n));
    }
    Ok(v.to_le_bytes()[..n].to_vec())
}

/// Operand-size setup: 16 -> 0x66, 64 -> REX.W; REX/high-byte needs of the operands.
fn mk(bits: u16, ops: &[Op], map: u8, op: u8) -> F {
    let mut f = F { op, map, p66: bits == 16, w: bits == 64, ..F::default() };
    for o in ops {
        if let Op::R(r) = o {
            f.rex8 |= r.rex8();
            f.high |= r.high;
        }
    }
    f
}

fn rm_xb(rm: &Op) -> Result<(u8, u8), String> {
    match rm {
        Op::R(r) => {
            if r.vec && r.n >= 16 {
                return Err("registers xmm16-xmm31 need EVEX, which this instruction has no form for".to_string());
            }
            Ok((0, r.enc() >> 3))
        }
        Op::K(_) => Ok((0, 0)),
        Op::M(m) => {
            let b = m.base.map_or(0, |b| b.n >> 3);
            let x = m.index.map_or(0, |(i, _)| i.n >> 3);
            Ok((x, b))
        }
        Op::I(_) | Op::Cr(_) | Op::Dr(_) | Op::Sreg(_) => Err("internal: non-r/m operand used as r/m".to_string()),
    }
}

fn put_pre(ctx: &mut Ctx, rm: &Op) {
    if let Op::M(m) = rm {
        if m.seg != 0 {
            ctx.emit_u8(m.seg);
        }
        let a32 = m.base.is_some_and(|b| b.bits == 32) || m.index.is_some_and(|(i, _)| i.bits == 32);
        if a32 {
            ctx.emit_u8(0x67);
        }
    }
}

fn put_disp32(ctx: &mut Ctx, v: &Value, kind: Option<FixKind>) -> Result<(), String> {
    match v {
        Value::Const(k) => {
            let b = imm_le(*k, 4)?;
            ctx.emit(&b);
        }
        _ => {
            let at = ctx.pos();
            ctx.emit(&[0; 4]);
            ctx.fixup(at, kind.unwrap_or(FixKind::Abs32), v.clone());
        }
    }
    Ok(())
}

/// `n`: the scale of an 8-bit displacement (EVEX compressed displacement; 1 otherwise).
fn put_modrm(ctx: &mut Ctx, reg: u8, rm: &Op, tail: usize, n: i128) -> Result<(), String> {
    let r3 = (reg & 7) << 3;
    match rm {
        Op::R(r) => ctx.emit_u8(0xC0 | r3 | (r.enc() & 7)),
        Op::K(k) => ctx.emit_u8(0xC0 | r3 | (k & 7)),
        Op::M(m) => {
            if m.rip {
                if m.base.is_some() || m.index.is_some() {
                    return Err("invalid memory operand: rip with a register".to_string());
                }
                ctx.emit_u8(r3 | 5);
                // a constant displacement is the raw field, as LLVM does for `[rip + 8]`
                put_disp32(ctx, &m.disp, Some(FixKind::X64Rel32 { tail: tail as u8 }))?;
                return Ok(());
            }
            if let Some((i, _)) = m.index {
                if i.n == 4 {
                    return Err("rsp cannot be an index register".to_string());
                }
            }
            let scale_bits = |s: u8| match s {
                1 => 0u8,
                2 => 1,
                4 => 2,
                _ => 3,
            };
            match (m.base, m.index) {
                (None, None) => {
                    ctx.emit_u8(r3 | 4);
                    ctx.emit_u8(0x25);
                    put_disp32(ctx, &m.disp, None)?;
                }
                (None, Some((i, s))) => {
                    ctx.emit_u8(r3 | 4);
                    ctx.emit_u8((scale_bits(s) << 6) | ((i.n & 7) << 3) | 5);
                    put_disp32(ctx, &m.disp, None)?;
                }
                (Some(b), idx) => {
                    let b3 = b.n & 7;
                    let (md, d8, d32): (u8, Option<i8>, bool) = match &m.disp {
                        Value::Const(0) if b3 != 5 => (0, None, false),
                        Value::Const(k) if k % n == 0 && (-128..128).contains(&(k / n)) => (1, Some((k / n) as i8), false),
                        _ => (2, None, true),
                    };
                    if idx.is_some() || b3 == 4 {
                        ctx.emit_u8((md << 6) | r3 | 4);
                        let (ib, s) = match idx {
                            Some((i, s)) => (i.n & 7, s),
                            None => (4, 1),
                        };
                        ctx.emit_u8((scale_bits(s) << 6) | (ib << 3) | b3);
                    } else {
                        ctx.emit_u8((md << 6) | r3 | b3);
                    }
                    if let Some(d) = d8 {
                        ctx.emit_u8(d as u8);
                    }
                    if d32 {
                        put_disp32(ctx, &m.disp, None)?;
                    }
                }
            }
        }
        Op::I(_) | Op::Cr(_) | Op::Dr(_) | Op::Sreg(_) => return Err("internal: non-r/m operand used as r/m".to_string()),
    }
    Ok(())
}

fn gen(ctx: &mut Ctx, f: &F, reg: u8, rm: &Op, imm: &[u8]) -> Result<(), String> {
    if reg >= 16 {
        return Err("registers xmm16-xmm31 need EVEX, which this instruction has no form for".to_string());
    }
    let (x, b) = rm_xb(rm)?;
    let r = reg >> 3;
    let rex = 0x40 | ((f.w as u8) << 3) | (r << 2) | (x << 1) | b;
    let need = rex != 0x40 || f.rex8;
    if need && f.high {
        return Err("cannot encode a high-byte register (ah, ch, dh, bh) with a REX prefix".to_string());
    }
    let sp = take_pfx(ctx);
    put_pre(ctx, rm);
    if f.p66 {
        ctx.emit_u8(0x66);
    }
    ctx.emit(&sp);
    if f.pfx != 0 {
        ctx.emit_u8(f.pfx);
    }
    if need {
        ctx.emit_u8(rex);
    }
    if f.map >= 1 {
        ctx.emit_u8(0x0F);
    }
    if f.map == 2 {
        ctx.emit_u8(0x38);
    } else if f.map == 3 {
        ctx.emit_u8(0x3A);
    }
    ctx.emit_u8(f.op);
    put_modrm(ctx, reg, rm, imm.len(), 1)?;
    ctx.emit(imm);
    Ok(())
}

/// Opcode + register in the low 3 bits (push, pop, mov imm, bswap, xchg, accumulator forms).
fn gen_plus(ctx: &mut Ctx, f: &F, r: &R, imm: &[u8]) -> Result<(), String> {
    let b = r.enc() >> 3;
    let rex = 0x40 | ((f.w as u8) << 3) | b;
    let need = rex != 0x40 || f.rex8;
    if need && f.high {
        return Err("cannot encode a high-byte register (ah, ch, dh, bh) with a REX prefix".to_string());
    }
    let sp = take_pfx(ctx);
    if f.p66 {
        ctx.emit_u8(0x66);
    }
    ctx.emit(&sp);
    if f.pfx != 0 {
        ctx.emit_u8(f.pfx);
    }
    if need {
        ctx.emit_u8(rex);
    }
    if f.map >= 1 {
        ctx.emit_u8(0x0F);
    }
    ctx.emit_u8(f.op + (r.enc() & 7));
    ctx.emit(imm);
    Ok(())
}

/// VEX-encoded instruction. `pp`: 0 none, 1 = 66, 2 = F3, 3 = F2.
fn gen_vex(ctx: &mut Ctx, pp: u8, map: u8, w: bool, l: bool, op: u8, reg: u8, vvvv: u8, rm: &Op, imm: &[u8]) -> Result<(), String> {
    if reg >= 16 || vvvv >= 16 {
        return Err("registers xmm16-xmm31 need EVEX, which this instruction has no form for".to_string());
    }
    let (x, b) = rm_xb(rm)?;
    let r = reg >> 3;
    let sp = take_pfx(ctx);
    put_pre(ctx, rm);
    ctx.emit(&sp);
    if map == 1 && !w && x == 0 && b == 0 {
        ctx.emit_u8(0xC5);
        ctx.emit_u8(((r ^ 1) << 7) | ((!vvvv & 15) << 3) | ((l as u8) << 2) | pp);
    } else {
        ctx.emit_u8(0xC4);
        ctx.emit_u8(((r ^ 1) << 7) | ((x ^ 1) << 6) | ((b ^ 1) << 5) | map);
        ctx.emit_u8(((w as u8) << 7) | ((!vvvv & 15) << 3) | ((l as u8) << 2) | pp);
    }
    ctx.emit_u8(op);
    put_modrm(ctx, reg, rm, imm.len(), 1)?;
    ctx.emit(imm);
    Ok(())
}

/// EVEX-encoded instruction (`62 P0 P1 P2`): `reg` and `vvvv` are register numbers 0..31 (opmask
/// 0..7), `vl` 0 / 1 / 2 for 128 / 256 / 512 bits, `b` the broadcast bit and `n` the scale of a
/// compressed 8-bit displacement.
fn gen_evex(ctx: &mut Ctx, e: &Ev, vl: u8, reg: u8, vvvv: u8, rm: &Op, mask: Mask, b: bool, n: i128, imm: &[u8]) -> Result<(), String> {
    // EVEX.X is register bit 4 of a register r/m operand, the index's bit 3 of a memory one
    let (x, bb) = match rm {
        Op::R(r) => ((r.n >> 4) & 1, (r.n >> 3) & 1),
        Op::K(_) => (0, 0),
        Op::M(m) => (m.index.map_or(0, |(i, _)| (i.n >> 3) & 1), m.base.map_or(0, |r| (r.n >> 3) & 1)),
        Op::I(_) | Op::Cr(_) | Op::Dr(_) | Op::Sreg(_) => return Err("internal: non-r/m operand used as r/m".to_string()),
    };
    let sp = take_pfx(ctx);
    put_pre(ctx, rm);
    ctx.emit(&sp);
    let inv = |v: u8, bit: u8| (!v >> bit) & 1;
    let p0 = (inv(reg, 3) << 7) | ((x ^ 1) << 6) | ((bb ^ 1) << 5) | (inv(reg, 4) << 4) | e.map;
    let p1 = ((e.w as u8) << 7) | ((!vvvv & 15) << 3) | 4 | e.pp;
    let p2 = ((mask.z as u8) << 7) | (vl << 5) | ((b as u8) << 4) | (inv(vvvv, 4) << 3) | mask.k;
    ctx.emit(&[0x62, p0, p1, p2, e.op]);
    put_modrm(ctx, reg, rm, imm.len(), n)?;
    ctx.emit(imm);
    Ok(())
}

// ---------------------------------------------------------------- integer instructions

fn bad(mn: &str) -> String {
    format!("unsupported operands for `{}`", mn)
}

fn cc_of(s: &str) -> Option<u8> {
    Some(match s {
        "o" => 0,
        "no" => 1,
        "b" | "c" | "nae" => 2,
        "ae" | "nb" | "nc" => 3,
        "e" | "z" => 4,
        "ne" | "nz" => 5,
        "be" | "na" => 6,
        "a" | "nbe" => 7,
        "s" => 8,
        "ns" => 9,
        "p" | "pe" => 10,
        "np" | "po" => 11,
        "l" | "nge" => 12,
        "ge" | "nl" => 13,
        "le" | "ng" => 14,
        "g" | "nle" => 15,
        _ => return None,
    })
}

fn ibits(o: &Op) -> Option<u16> {
    match o {
        Op::R(r) if !r.vec => Some(r.bits),
        Op::M(m) if m.size != 0 => Some(m.size),
        _ => None,
    }
}

/// The operand size of an instruction from its operands (a register wins over a memory keyword).
fn opsize(ops: &[Op]) -> Result<u16, String> {
    for o in ops {
        if let Op::R(r) = o {
            if !r.vec {
                return Ok(r.bits);
            }
        }
    }
    for o in ops {
        if let Op::M(m) = o {
            if m.size != 0 {
                return Ok(m.size);
            }
        }
    }
    Err("ambiguous operand size: add `byte ptr` / `word ptr` / `dword ptr` / `qword ptr`".to_string())
}

fn is_int_rm(o: &Op) -> bool {
    matches!(o, Op::R(r) if !r.vec) || matches!(o, Op::M(_))
}

fn is_acc(o: &Op) -> bool {
    matches!(o, Op::R(r) if r.n == 0 && !r.high && !r.vec)
}

fn same_size(a: &R, b: &R, mn: &str) -> Result<(), String> {
    if a.bits != b.bits {
        return Err(format!("operand size mismatch for `{}`", mn));
    }
    Ok(())
}

/// Normalises an immediate to the signed value of an operand of `bits` (32-bit 0xffffffff = -1).
fn norm_imm(k: i128, bits: u16) -> Result<i128, String> {
    let (lo, hi, m) = match bits {
        8 => (-128i128, 255i128, 1i128 << 8),
        16 => (-32768, 65535, 1 << 16),
        32 => (-(1i128 << 31), (1i128 << 32) - 1, 1 << 32),
        _ => (-(1i128 << 31), (1i128 << 31) - 1, 0),
    };
    if k < lo || k > hi {
        return Err(format!("immediate {} out of range for a {}-bit operand", k, bits));
    }
    if m != 0 && k >= m / 2 {
        return Ok(k - m);
    }
    Ok(k)
}

fn alu(ctx: &mut Ctx, mn: &str, n: u8, ops: &[Op]) -> Result<(), String> {
    if ops.len() != 2 {
        return Err(bad(mn));
    }
    let nb = |bits: u16| (bits != 8) as u8;
    match (&ops[0], &ops[1]) {
        (Op::R(a), Op::R(b)) if !a.vec && !b.vec => {
            same_size(a, b, mn)?;
            gen(ctx, &mk(a.bits, ops, 0, (n << 3) + nb(a.bits)), b.enc(), &ops[0], &[])
        }
        (Op::R(a), Op::M(_)) if !a.vec => gen(ctx, &mk(a.bits, ops, 0, (n << 3) + 2 + nb(a.bits)), a.enc(), &ops[1], &[]),
        (Op::M(_), Op::R(b)) if !b.vec => gen(ctx, &mk(b.bits, ops, 0, (n << 3) + nb(b.bits)), b.enc(), &ops[0], &[]),
        (dst, Op::I(v)) if is_int_rm(dst) => {
            let bits = opsize(&ops[..1])?;
            let k = norm_imm(konst(v)?, bits)?;
            let f = |op: u8| mk(bits, &ops[..1], 0, op);
            if bits == 8 {
                if is_acc(dst) {
                    return gen_plus(ctx, &f((n << 3) | 4), &gpr(0, 8), &imm_le(k, 1)?);
                }
                return gen(ctx, &f(0x80), n, dst, &imm_le(k, 1)?);
            }
            if (-128..128).contains(&k) {
                return gen(ctx, &f(0x83), n, dst, &imm_le(k, 1)?);
            }
            let isz = if bits == 16 { 2 } else { 4 };
            if is_acc(dst) {
                return gen_plus(ctx, &f((n << 3) | 5), &gpr(0, bits), &imm_le(k, isz)?);
            }
            gen(ctx, &f(0x81), n, dst, &imm_le(k, isz)?)
        }
        _ => Err(bad(mn)),
    }
}

fn mov(ctx: &mut Ctx, mn: &str, ops: &[Op], force_abs: bool) -> Result<(), String> {
    if ops.len() != 2 {
        return Err(bad(mn));
    }
    let nb = |bits: u16| (bits != 8) as u8;
    match (&ops[0], &ops[1]) {
        (Op::R(a), Op::Cr(cr)) if !a.vec && a.bits == 64 => gen(ctx, &f0f(0x20), *cr, &ops[0], &[]),
        (Op::Cr(cr), Op::R(b)) if !b.vec && b.bits == 64 => gen(ctx, &f0f(0x22), *cr, &ops[1], &[]),
        (Op::R(a), Op::Dr(dr)) if !a.vec && a.bits == 64 => gen(ctx, &f0f(0x21), *dr, &ops[0], &[]),
        (Op::Dr(dr), Op::R(b)) if !b.vec && b.bits == 64 => gen(ctx, &f0f(0x23), *dr, &ops[1], &[]),
        (Op::R(a), Op::Sreg(sr)) if !a.vec && a.bits != 8 => {
            gen(ctx, &F { p66: a.bits == 16 && ctx.att, w: a.bits == 64, op: 0x8C, ..F::default() }, *sr, &ops[0], &[])
        }
        (Op::M(m), Op::Sreg(sr)) if m.size == 0 || m.size == 16 => gen(ctx, &f1(0x8C), *sr, &ops[0], &[]),
        (Op::Sreg(sr), Op::R(b)) if *sr != 1 && !b.vec && b.bits != 8 => {
            gen(ctx, &F { p66: b.bits == 16 && !ctx.att, w: b.bits == 64, op: 0x8E, ..F::default() }, *sr, &ops[1], &[])
        }
        (Op::Sreg(sr), Op::M(m)) if *sr != 1 && (m.size == 0 || m.size == 16) => gen(ctx, &f1(0x8E), *sr, &ops[1], &[]),
        (Op::R(a), Op::R(b)) if !a.vec && !b.vec => {
            same_size(a, b, mn)?;
            gen(ctx, &mk(a.bits, ops, 0, 0x88 + nb(a.bits)), b.enc(), &ops[0], &[])
        }
        (Op::R(a), Op::M(_)) if !a.vec => gen(ctx, &mk(a.bits, ops, 0, 0x8A + nb(a.bits)), a.enc(), &ops[1], &[]),
        (Op::M(_), Op::R(b)) if !b.vec => gen(ctx, &mk(b.bits, ops, 0, 0x88 + nb(b.bits)), b.enc(), &ops[0], &[]),
        (Op::R(a), Op::I(v)) if !a.vec => {
            let f = mk(a.bits, ops, 0, 0);
            match v {
                Value::Const(k) => {
                    let k = *k;
                    match a.bits {
                        8 => gen_plus(ctx, &F { op: 0xB0, ..f }, a, &imm_le(norm_imm(k, 8)?, 1)?),
                        16 => gen_plus(ctx, &F { op: 0xB8, ..f }, a, &imm_le(norm_imm(k, 16)?, 2)?),
                        32 => gen_plus(ctx, &F { op: 0xB8, ..f }, a, &imm_le(norm_imm(k, 32)?, 4)?),
                        _ => {
                            if !force_abs && (-(1i128 << 31)..(1i128 << 31)).contains(&k) {
                                gen(ctx, &F { op: 0xC7, ..f }, 0, &ops[0], &imm_le(k, 4)?)
                            } else {
                                if k < i64::MIN as i128 || k > u64::MAX as i128 {
                                    return Err(format!("immediate {} out of range for a 64-bit operand", k));
                                }
                                gen_plus(ctx, &F { op: 0xB8, ..f }, a, &(k as u64).to_le_bytes())
                            }
                        }
                    }
                }
                _ => match a.bits {
                    32 => {
                        gen_plus(ctx, &F { op: 0xB8, ..f }, a, &[])?;
                        let at = ctx.pos();
                        ctx.emit(&[0; 4]);
                        ctx.fixup(at, FixKind::Abs32, v.clone());
                        Ok(())
                    }
                    64 => {
                        gen_plus(ctx, &F { op: 0xB8, ..f }, a, &[])?;
                        let at = ctx.pos();
                        ctx.emit(&[0; 8]);
                        ctx.fixup(at, FixKind::Abs64, v.clone());
                        Ok(())
                    }
                    _ => Err("a symbol needs a 32 or 64-bit register".to_string()),
                },
            }
        }
        (Op::M(m), Op::I(v)) => {
            let bits = if m.size != 0 { m.size } else { return Err(format!("ambiguous operand size for `{}`", mn)) };
            let k = norm_imm(konst(v)?, bits)?;
            let isz = match bits {
                8 => 1,
                16 => 2,
                _ => 4,
            };
            gen(ctx, &mk(bits, ops, 0, 0xC6 + nb(bits)), 0, &ops[0], &imm_le(k, isz)?)
        }
        _ => Err(bad(mn)),
    }
}

/// F6/F7 and FE/FF unary groups.
fn group3(ctx: &mut Ctx, mn: &str, base: u8, n: u8, ops: &[Op]) -> Result<(), String> {
    if ops.len() != 1 || !is_int_rm(&ops[0]) {
        return Err(bad(mn));
    }
    let bits = opsize(ops)?;
    gen(ctx, &mk(bits, ops, 0, base + (bits != 8) as u8), n, &ops[0], &[])
}

fn shift(ctx: &mut Ctx, mn: &str, n: u8, ops: &[Op]) -> Result<(), String> {
    if ops.is_empty() || ops.len() > 2 || !is_int_rm(&ops[0]) {
        return Err(bad(mn));
    }
    let bits = opsize(&ops[..1])?;
    let nb = (bits != 8) as u8;
    let f = |op: u8| mk(bits, &ops[..1], 0, op + nb);
    match ops.get(1) {
        None => gen(ctx, &f(0xD0), n, &ops[0], &[]),
        Some(Op::R(r)) if !r.vec && r.n == 1 && r.bits == 8 => gen(ctx, &f(0xD2), n, &ops[0], &[]),
        Some(Op::I(v)) => {
            let k = konst(v)?;
            if k == 1 {
                gen(ctx, &f(0xD0), n, &ops[0], &[])
            } else {
                gen(ctx, &f(0xC0), n, &ops[0], &imm_le(k, 1)?)
            }
        }
        _ => Err(bad(mn)),
    }
}

fn is_cl(o: &Op) -> bool {
    matches!(o, Op::R(r) if !r.vec && r.n == 1 && r.bits == 8)
}

/// A relative branch. `short`/`near` opcodes: jmp EB/E9, jcc 7x/0F 8x, call E8 only.
fn branch(ctx: &mut Ctx, mn: &str, ops: &[Op], kind: u8 /*0 jmp, 1 call, 2 jcc*/, cc: u8) -> Result<(), String> {
    if ops.len() != 1 {
        return Err(bad(mn));
    }
    match &ops[0] {
        Op::I(v) => {
            if let Value::Const(_) = v {
                return Err(format!("`{}` to an absolute address is not supported", mn));
            }
            if kind != 1 {
                if let Some((sec, off)) = ctx.label_now(v) {
                    if sec == ctx.section() {
                        let rel = off - (ctx.pos() as i64 + 2);
                        if (-128..128).contains(&rel) {
                            let op = if kind == 0 { 0xEB } else { 0x70 + cc };
                            ctx.emit(&[op, rel as i8 as u8]);
                            return Ok(());
                        }
                    }
                }
            }
            match kind {
                0 => ctx.emit_u8(0xE9),
                1 => ctx.emit_u8(0xE8),
                _ => ctx.emit(&[0x0F, 0x80 + cc]),
            }
            let at = ctx.pos();
            ctx.emit(&[0; 4]);
            ctx.fixup(at, FixKind::X64Branch32, v.clone());
            Ok(())
        }
        o if kind != 2 => match o {
            Op::R(r) if !r.vec && r.bits == 64 => gen(ctx, &mk(32, ops, 0, 0xFF), if kind == 0 { 4 } else { 2 }, o, &[]),
            Op::M(m) if m.size == 0 || m.size == 64 => gen(ctx, &f1(0xFF), if kind == 0 { 4 } else { 2 }, o, &[]),
            _ => Err(bad(mn)),
        },
        _ => Err(bad(mn)),
    }
}

fn short_only(ctx: &mut Ctx, mn: &str, ops: &[Op], pre: &[u8]) -> Result<(), String> {
    if let [Op::I(v)] = ops {
        if let Some((sec, off)) = ctx.label_now(v) {
            if sec == ctx.section() {
                let rel = off - (ctx.pos() as i64 + pre.len() as i64 + 1);
                if (-128..128).contains(&rel) {
                    ctx.emit(pre);
                    ctx.emit_u8(rel as i8 as u8);
                    return Ok(());
                }
            }
        }
        return Err(format!("`{}` needs a backward label within 128 bytes", mn));
    }
    Err(bad(mn))
}

fn simple(mn: &str) -> Option<&'static [u8]> {
    Some(match mn {
        "ud2" => &[0x0F, 0x0B],
        "int3" => &[0xCC],
        "int1" => &[0xF1],
        "hlt" => &[0xF4],
        "pause" => &[0xF3, 0x90],
        "cpuid" => &[0x0F, 0xA2],
        "rdtsc" => &[0x0F, 0x31],
        "rdtscp" => &[0x0F, 0x01, 0xF9],
        "rdpmc" => &[0x0F, 0x33],
        "rdmsr" => &[0x0F, 0x32],
        "wrmsr" => &[0x0F, 0x30],
        "xgetbv" => &[0x0F, 0x01, 0xD0],
        "xsetbv" => &[0x0F, 0x01, 0xD1],
        "syscall" => &[0x0F, 0x05],
        "sysret" | "sysretl" => &[0x0F, 0x07],
        "sysretq" => &[0x48, 0x0F, 0x07],
        "sysenter" => &[0x0F, 0x34],
        "monitor" => &[0x0F, 0x01, 0xC8],
        "mwait" => &[0x0F, 0x01, 0xC9],
        "swapgs" => &[0x0F, 0x01, 0xF8],
        "lfence" => &[0x0F, 0xAE, 0xE8],
        "mfence" => &[0x0F, 0xAE, 0xF0],
        "sfence" => &[0x0F, 0xAE, 0xF8],
        "cld" => &[0xFC],
        "std" => &[0xFD],
        "clc" => &[0xF8],
        "stc" => &[0xF9],
        "cmc" => &[0xF5],
        "cli" => &[0xFA],
        "sti" => &[0xFB],
        "cqo" => &[0x48, 0x99],
        "cdq" => &[0x99],
        "cwd" => &[0x66, 0x99],
        "cdqe" => &[0x48, 0x98],
        "cwde" => &[0x98],
        "cbw" => &[0x66, 0x98],
        "leave" => &[0xC9],
        "ret" | "retq" => &[0xC3],
        "retfq" | "lretq" => &[0x48, 0xCB],
        "iret" | "iretd" => &[0xCF],
        "iretq" => &[0x48, 0xCF],
        "sahf" => &[0x9E],
        "lahf" => &[0x9F],
        "pushf" | "pushfq" => &[0x9C],
        "popf" | "popfq" => &[0x9D],
        "movsb" => &[0xA4],
        "movsw" => &[0x66, 0xA5],
        "movsd" => &[0xA5],
        "movsq" => &[0x48, 0xA5],
        "cmpsb" => &[0xA6],
        "cmpsw" => &[0x66, 0xA7],
        "cmpsd" => &[0xA7],
        "cmpsq" => &[0x48, 0xA7],
        "stosb" => &[0xAA],
        "stosw" => &[0x66, 0xAB],
        "stosd" => &[0xAB],
        "stosq" => &[0x48, 0xAB],
        "lodsb" => &[0xAC],
        "lodsw" => &[0x66, 0xAD],
        "lodsd" => &[0xAD],
        "lodsq" => &[0x48, 0xAD],
        "scasb" => &[0xAE],
        "scasw" => &[0x66, 0xAF],
        "scasd" => &[0xAF],
        "scasq" => &[0x48, 0xAF],
        "insb" => &[0x6C],
        "insw" => &[0x66, 0x6D],
        "insd" => &[0x6D],
        "outsb" => &[0x6E],
        "outsw" => &[0x66, 0x6F],
        "outsd" => &[0x6F],
        "xlatb" => &[0xD7],
        "wait" | "fwait" => &[0x9B],
        "endbr64" => &[0xF3, 0x0F, 0x1E, 0xFA],
        "emms" => &[0x0F, 0x77],
        "vzeroupper" => &[0xC5, 0xF8, 0x77],
        "vzeroall" => &[0xC5, 0xFC, 0x77],
        "xend" => &[0x0F, 0x01, 0xD5],
        "xtest" => &[0x0F, 0x01, 0xD6],
        _ => return None,
    })
}

/// VMX and SVM have fixed operand sizes in 64-bit mode. Only VMREAD and VMWRITE
/// have AT&T size-suffixed spellings, so handle these before generic suffix inference.
fn vm_insn(ctx: &mut Ctx, mn: &str, ops: &[Op]) -> Result<bool, String> {
    let mn = match mn {
        "vmreadq" if ctx.att => "vmread",
        "vmwriteq" if ctx.att => "vmwrite",
        _ => mn,
    };
    match mn {
        "vmxon" | "vmclear" | "vmptrld" => match ops {
            [m @ Op::M(M { size: 0 | 64, .. })] => {
                let pfx = match mn { "vmxon" => 0xF3, "vmclear" => 0x66, _ => 0 };
                gen(ctx, &F { pfx, ..f0f(0xC7) }, 6, m, &[])?;
            }
            _ => return Err(bad(mn)),
        },
        "vmread" | "vmwrite" => {
            // Both are 64-bit by default. The field selector is always ModRM.reg.
            let [first, second] = ops else { return Err(bad(mn)) };
            let (field, value, op) = if mn == "vmread" {
                (second, first, 0x78)
            } else {
                (first, second, 0x79)
            };
            let Op::R(R { bits: 64, n, .. }) = field else { return Err(bad(mn)) };
            if !matches!(value, Op::R(R { bits: 64, .. }) | Op::M(M { size: 0 | 64, .. })) {
                return Err(bad(mn));
            }
            gen(ctx, &f0f(op), *n, value, &[])?;
        }
        "invept" | "invvpid" => match ops {
            [Op::R(R { bits: 64, n, .. }), m @ Op::M(M { size: 0 | 128, .. })] => {
                let op = if mn == "invept" { 0x80 } else { 0x81 };
                gen(ctx, &F { pfx: 0x66, map: 2, op, ..F::default() }, *n, m, &[])?;
            }
            _ => return Err(bad(mn)),
        },
        _ => {
            let op = match mn {
                "vmlaunch" => 0xC2,
                "vmresume" => 0xC3,
                "vmxoff" => 0xC4,
                "vmrun" => 0xD8,
                "vmload" => 0xDA,
                "vmsave" => 0xDB,
                "stgi" => 0xDC,
                "clgi" => 0xDD,
                "invlpga" => 0xDF,
                _ => return Ok(false),
            };
            // SVM's optional operands name registers implicit in the opcode.
            let valid = match (mn, ops) {
                (_, []) => true,
                ("vmrun" | "vmload" | "vmsave", [Op::R(r)]) => *r == gpr(0, 64),
                ("vmrun" | "vmload" | "vmsave", [Op::M(m)]) => {
                    m.base == Some(gpr(0, 64))
                        && m.index.is_none()
                        && !m.rip
                        && m.seg == 0
                        && m.disp == Value::Const(0)
                        && matches!(m.size, 0 | 64)
                }
                ("invlpga", [Op::R(addr), Op::R(asid)]) => *addr == gpr(0, 64) && *asid == gpr(1, 32),
                _ => false,
            };
            if !valid {
                return Err(bad(mn));
            }
            ctx.emit(&[0x0F, 0x01, op]);
        }
    }
    Ok(true)
}

/// Integer / system instructions. Ok(false) when `mn` is not one of them.
fn int_insn(ctx: &mut Ctx, mn: &str, ops: &[Op]) -> Result<bool, String> {
    const ALU: [&str; 8] = ["add", "or", "adc", "sbb", "and", "sub", "xor", "cmp"];
    if let Some(n) = ALU.iter().position(|x| *x == mn) {
        alu(ctx, mn, n as u8, ops)?;
        return Ok(true);
    }
    if let Some(b) = simple(mn) {
        if ops.is_empty() {
            let sp = take_pfx(ctx);
            ctx.emit(&sp);
            ctx.emit(b);
            return Ok(true);
        }
        if !matches!(mn, "movsd" | "cmpsd" | "ret" | "retq") {
            return Err(bad(mn));
        }
    }
    // conditional families
    for (pre, kind) in [("cmov", 0), ("set", 1), ("j", 2)] {
        if let Some(c) = mn.strip_prefix(pre) {
            if let Some(cc) = cc_of(c) {
                match kind {
                    0 => match ops {
                        [Op::R(a), src] if !a.vec && is_int_rm(src) && a.bits != 8 => gen(ctx, &mk(a.bits, ops, 1, 0x40 + cc), a.enc(), src, &[])?,
                        _ => return Err(bad(mn)),
                    },
                    1 => match ops {
                        [d] if is_int_rm(d) && ibits(d).is_none_or(|b| b == 8) => gen(ctx, &mk(8, ops, 1, 0x90 + cc), 0, d, &[])?,
                        _ => return Err(bad(mn)),
                    },
                    _ => branch(ctx, mn, ops, 2, cc)?,
                }
                return Ok(true);
            }
        }
    }
    match mn {
        "mov" => mov(ctx, mn, ops, false)?,
        "movabs" => mov(ctx, mn, ops, true)?,
        "movzx" | "movsx" | "movsxd" => {
            let (Some(Op::R(d)), Some(s)) = (ops.first(), ops.get(1)) else { return Err(bad(mn)) };
            if ops.len() != 2 || d.vec || !is_int_rm(s) {
                return Err(bad(mn));
            }
            let sb = ibits(s).ok_or_else(|| format!("ambiguous operand size for `{}`", mn))?;
            let zx = mn == "movzx";
            if sb == 32 && !zx {
                gen(ctx, &mk(d.bits, ops, 0, 0x63), d.enc(), s, &[])?;
            } else if sb == 8 || sb == 16 {
                if sb >= d.bits {
                    return Err(bad(mn));
                }
                let op = (if zx { 0xB6 } else { 0xBE }) + (sb == 16) as u8;
                gen(ctx, &mk(d.bits, ops, 1, op), d.enc(), s, &[])?;
            } else {
                return Err(bad(mn));
            }
        }
        "lea" => match ops {
            [Op::R(d), m @ Op::M(_)] if !d.vec && d.bits != 8 => gen(ctx, &mk(d.bits, &ops[..1], 0, 0x8D), d.enc(), m, &[])?,
            _ => return Err(bad(mn)),
        },
        "test" => {
            if ops.len() != 2 {
                return Err(bad(mn));
            }
            match (&ops[0], &ops[1]) {
                (a, Op::R(b)) if is_int_rm(a) && !b.vec => gen(ctx, &mk(b.bits, ops, 0, 0x84 + (b.bits != 8) as u8), b.enc(), a, &[])?,
                (Op::R(a), m @ Op::M(_)) if !a.vec => gen(ctx, &mk(a.bits, ops, 0, 0x84 + (a.bits != 8) as u8), a.enc(), m, &[])?,
                (dst, Op::I(v)) if is_int_rm(dst) => {
                    let bits = opsize(&ops[..1])?;
                    let k = norm_imm(konst(v)?, bits)?;
                    let isz = match bits {
                        8 => 1,
                        16 => 2,
                        _ => 4,
                    };
                    let f = |op: u8| mk(bits, &ops[..1], 0, op);
                    if is_acc(dst) {
                        gen_plus(ctx, &f(0xA8 + (bits != 8) as u8), &gpr(0, bits), &imm_le(k, isz)?)?;
                    } else {
                        gen(ctx, &f(0xF6 + (bits != 8) as u8), 0, dst, &imm_le(k, isz)?)?;
                    }
                }
                _ => return Err(bad(mn)),
            }
        }
        "not" => group3(ctx, mn, 0xF6, 2, ops)?,
        "neg" => group3(ctx, mn, 0xF6, 3, ops)?,
        "mul" => group3(ctx, mn, 0xF6, 4, ops)?,
        "div" => group3(ctx, mn, 0xF6, 6, ops)?,
        "idiv" => group3(ctx, mn, 0xF6, 7, ops)?,
        "inc" => group3(ctx, mn, 0xFE, 0, ops)?,
        "dec" => group3(ctx, mn, 0xFE, 1, ops)?,
        "imul" => match ops {
            [a] if is_int_rm(a) => group3(ctx, mn, 0xF6, 5, ops)?,
            [Op::R(d), s] if !d.vec && is_int_rm(s) && d.bits != 8 => gen(ctx, &mk(d.bits, ops, 1, 0xAF), d.enc(), s, &[])?,
            [Op::R(d), s, Op::I(v)] | [Op::R(d), s @ Op::R(_), Op::I(v)] if !d.vec && is_int_rm(s) && d.bits != 8 => {
                let k = norm_imm(konst(v)?, d.bits)?;
                if (-128..128).contains(&k) {
                    gen(ctx, &mk(d.bits, ops, 0, 0x6B), d.enc(), s, &imm_le(k, 1)?)?;
                } else {
                    gen(ctx, &mk(d.bits, ops, 0, 0x69), d.enc(), s, &imm_le(k, if d.bits == 16 { 2 } else { 4 })?)?;
                }
            }
            [Op::R(d), Op::I(v)] if !d.vec && d.bits != 8 => {
                let k = norm_imm(konst(v)?, d.bits)?;
                if (-128..128).contains(&k) {
                    gen(ctx, &mk(d.bits, ops, 0, 0x6B), d.enc(), &ops[0], &imm_le(k, 1)?)?;
                } else {
                    gen(ctx, &mk(d.bits, ops, 0, 0x69), d.enc(), &ops[0], &imm_le(k, if d.bits == 16 { 2 } else { 4 })?)?;
                }
            }
            _ => return Err(bad(mn)),
        },
        "rol" => shift(ctx, mn, 0, ops)?,
        "ror" => shift(ctx, mn, 1, ops)?,
        "rcl" => shift(ctx, mn, 2, ops)?,
        "rcr" => shift(ctx, mn, 3, ops)?,
        "shl" | "sal" => shift(ctx, mn, 4, ops)?,
        "shr" => shift(ctx, mn, 5, ops)?,
        "sar" => shift(ctx, mn, 7, ops)?,
        "shld" | "shrd" => {
            let base = if mn == "shld" { 0xA4 } else { 0xAC };
            match ops {
                [d, Op::R(s), Op::I(v)] if is_int_rm(d) && !s.vec => gen(ctx, &mk(s.bits, ops, 1, base), s.enc(), d, &imm_le(konst(v)?, 1)?)?,
                [d, Op::R(s), c] if is_int_rm(d) && !s.vec && is_cl(c) => gen(ctx, &mk(s.bits, &ops[..2], 1, base + 1), s.enc(), d, &[])?,
                _ => return Err(bad(mn)),
            }
        }
        "bt" | "bts" | "btr" | "btc" => {
            let (rop, n) = match mn {
                "bt" => (0xA3, 4),
                "bts" => (0xAB, 5),
                "btr" => (0xB3, 6),
                _ => (0xBB, 7),
            };
            match ops {
                [d, Op::R(s)] if is_int_rm(d) && !s.vec => gen(ctx, &mk(s.bits, ops, 1, rop), s.enc(), d, &[])?,
                [d, Op::I(v)] if is_int_rm(d) => {
                    let bits = opsize(&ops[..1])?;
                    gen(ctx, &mk(bits, &ops[..1], 1, 0xBA), n, d, &imm_le(konst(v)?, 1)?)?
                }
                _ => return Err(bad(mn)),
            }
        }
        "bsf" | "bsr" | "popcnt" | "lzcnt" | "tzcnt" => match ops {
            [Op::R(d), s] if !d.vec && is_int_rm(s) && d.bits != 8 => {
                let (pfx, op) = match mn {
                    "bsf" => (0, 0xBC),
                    "bsr" => (0, 0xBD),
                    "popcnt" => (0xF3, 0xB8),
                    "lzcnt" => (0xF3, 0xBD),
                    _ => (0xF3, 0xBC),
                };
                gen(ctx, &F { pfx, ..mk(d.bits, ops, 1, op) }, d.enc(), s, &[])?
            }
            _ => return Err(bad(mn)),
        },
        "bswap" => match ops {
            [Op::R(r)] if !r.vec && (r.bits == 32 || r.bits == 64) => gen_plus(ctx, &mk(r.bits, ops, 1, 0xC8), r, &[])?,
            _ => return Err(bad(mn)),
        },
        "xchg" => match ops {
            [Op::R(a), Op::R(b)] if !a.vec && !b.vec => {
                same_size(a, b, mn)?;
                if a.bits == 64 && a.n == 0 && b.n == 0 {
                    ctx.emit_u8(0x90);
                } else if a.bits != 8 && a != b && (a.n == 0 || b.n == 0) {
                    let other = if a.n == 0 { b } else { a };
                    gen_plus(ctx, &mk(a.bits, ops, 0, 0x90), other, &[])?;
                } else {
                    gen(ctx, &mk(a.bits, ops, 0, 0x86 + (a.bits != 8) as u8), a.enc(), &ops[1], &[])?;
                }
            }
            [Op::R(a), m @ Op::M(_)] | [m @ Op::M(_), Op::R(a)] if !a.vec => gen(ctx, &mk(a.bits, &[Op::R(*a)], 0, 0x86 + (a.bits != 8) as u8), a.enc(), m, &[])?,
            _ => return Err(bad(mn)),
        },
        "cmpxchg" | "xadd" => {
            let base = if mn == "cmpxchg" { 0xB0 } else { 0xC0 };
            match ops {
                [d, Op::R(s)] if is_int_rm(d) && !s.vec => gen(ctx, &mk(s.bits, ops, 1, base + (s.bits != 8) as u8), s.enc(), d, &[])?,
                _ => return Err(bad(mn)),
            }
        }
        "cmpxchg16b" | "cmpxchg8b" => match ops {
            [m @ Op::M(_)] => gen(ctx, &F { w: mn == "cmpxchg16b", ..f0f(0xC7) }, 1, m, &[])?,
            _ => return Err(bad(mn)),
        },
        "jmp" => branch(ctx, mn, ops, 0, 0)?,
        "call" => branch(ctx, mn, ops, 1, 0)?,
        "loop" => short_only(ctx, mn, ops, &[0xE2])?,
        "loope" | "loopz" => short_only(ctx, mn, ops, &[0xE1])?,
        "loopne" | "loopnz" => short_only(ctx, mn, ops, &[0xE0])?,
        "jrcxz" => short_only(ctx, mn, ops, &[0xE3])?,
        "jecxz" => short_only(ctx, mn, ops, &[0x67, 0xE3])?,
        "push" | "pop" => {
            let push = mn == "push";
            match ops {
                [Op::R(r)] if !r.vec && (r.bits == 64 || r.bits == 16) => gen_plus(ctx, &F { p66: r.bits == 16, op: if push { 0x50 } else { 0x58 }, ..F::default() }, r, &[])?,
                [m @ Op::M(mm)] if mm.size == 0 || mm.size == 64 || mm.size == 16 => {
                    let f = F { p66: mm.size == 16, op: if push { 0xFF } else { 0x8F }, ..F::default() };
                    gen(ctx, &f, if push { 6 } else { 0 }, m, &[])?
                }
                [Op::I(v)] if push => {
                    let k = konst(v)?;
                    if (-128..128).contains(&k) {
                        ctx.emit(&[0x6A]);
                        ctx.emit(&imm_le(k, 1)?);
                    } else {
                        ctx.emit_u8(0x68);
                        ctx.emit(&imm_le(norm_imm(k, 64)?, 4)?);
                    }
                }
                _ => return Err(bad(mn)),
            }
        }
        "ret" | "retq" | "retn" => match ops {
            [Op::I(v)] => {
                ctx.emit_u8(0xC2);
                ctx.emit(&imm_le(konst(v)?, 2)?);
            }
            _ => return Err(bad(mn)),
        },
        "nop" => match ops {
            [] => ctx.emit_u8(0x90),
            [o] if is_int_rm(o) => {
                let bits = ibits(o).unwrap_or(32);
                gen(ctx, &mk(bits, ops, 1, 0x1F), 0, o, &[])?
            }
            _ => return Err(bad(mn)),
        },
        "int" => match ops {
            [Op::I(v)] => {
                let k = konst(v)?;
                if k == 3 {
                    ctx.emit_u8(0xCC);
                } else {
                    ctx.emit_u8(0xCD);
                    ctx.emit(&imm_le(k, 1)?);
                }
            }
            _ => return Err(bad(mn)),
        },
        "enter" => match ops {
            [Op::I(a), Op::I(b)] => {
                ctx.emit_u8(0xC8);
                ctx.emit(&imm_le(konst(a)?, 2)?);
                ctx.emit(&imm_le(konst(b)?, 1)?);
            }
            _ => return Err(bad(mn)),
        },
        "rdrand" | "rdseed" => match ops {
            [o @ Op::R(r)] if !r.vec && r.bits != 8 => gen(ctx, &mk(r.bits, ops, 1, 0xC7), if mn == "rdrand" { 6 } else { 7 }, o, &[])?,
            _ => return Err(bad(mn)),
        },
        "rdfsbase" | "rdgsbase" | "wrfsbase" | "wrgsbase" => match ops {
            [o @ Op::R(r)] if !r.vec && r.bits >= 32 => {
                let n = match mn {
                    "rdfsbase" => 0,
                    "rdgsbase" => 1,
                    "wrfsbase" => 2,
                    _ => 3,
                };
                gen(ctx, &F { pfx: 0xF3, ..mk(r.bits, ops, 1, 0xAE) }, n, o, &[])?
            }
            _ => return Err(bad(mn)),
        },
        "prefetchnta" | "prefetcht0" | "prefetcht1" | "prefetcht2" | "prefetchw" | "prefetchwt1" => match ops {
            [m @ Op::M(_)] => {
                let (op, n) = match mn {
                    "prefetchnta" => (0x18, 0),
                    "prefetcht0" => (0x18, 1),
                    "prefetcht1" => (0x18, 2),
                    "prefetcht2" => (0x18, 3),
                    "prefetchw" => (0x0D, 1),
                    _ => (0x0D, 2),
                };
                gen(ctx, &f0f(op), n, m, &[])?
            }
            _ => return Err(bad(mn)),
        },
        "clflush" | "clflushopt" | "clwb" | "stmxcsr" | "ldmxcsr" | "fxsave" | "fxrstor" | "fxsave64" | "fxrstor64" | "xsave" | "xrstor" | "xsaveopt" | "xsavec" | "xsave64" | "xrstor64" | "xsaveopt64" | "xsavec64" => match ops {
            [m @ Op::M(_)] => {
                let name = mn.strip_suffix("64").unwrap_or(mn);
                let w = name.len() != mn.len();
                let (pfx, map_op, n) = match name {
                    "clflush" => (0, 0xAE, 7),
                    "clflushopt" => (0x66, 0xAE, 7),
                    "clwb" => (0x66, 0xAE, 6),
                    "stmxcsr" => (0, 0xAE, 3),
                    "ldmxcsr" => (0, 0xAE, 2),
                    "fxsave" => (0, 0xAE, 0),
                    "fxrstor" => (0, 0xAE, 1),
                    "xsave" => (0, 0xAE, 4),
                    "xrstor" => (0, 0xAE, 5),
                    "xsaveopt" => (0, 0xAE, 6),
                    _ => (0, 0xC7, 4),
                };
                if name == "xsavec" {
                    gen(ctx, &F { w, ..f0f(0xC7) }, 4, m, &[])?
                } else {
                    gen(ctx, &F { pfx, w, ..f0f(map_op) }, n, m, &[])?
                }
            }
            _ => return Err(bad(mn)),
        },
        "in" => {
            let att = ctx.att;
            let is_dx = |o: &Op| match o {
                Op::R(r) if !r.vec && r.n == 2 && r.bits == 16 => true,
                Op::M(m) if att && m.seg == 0 && !m.rip && m.index.is_none() && m.disp == Value::Const(0) => {
                    matches!(m.base, Some(r) if !r.vec && r.n == 2 && r.bits == 16)
                }
                _ => false,
            };
            match ops {
                [Op::R(a), src] if !a.vec && !a.high && a.n == 0 && matches!(a.bits, 8 | 16 | 32) => {
                    let dx = is_dx(src);
                    let port_imm = if !dx {
                        match src {
                            Op::I(v) => {
                                let k = konst(v)?;
                                if !(0..=255).contains(&k) {
                                    return Err(format!("port {} out of range for 8-bit immediate", k));
                                }
                                Some(k as u8)
                            }
                            _ => return Err(bad(mn)),
                        }
                    } else {
                        None
                    };
                    let sp = take_pfx(ctx);
                    if a.bits == 16 {
                        ctx.emit_u8(0x66);
                    }
                    ctx.emit(&sp);
                    if let Some(p) = port_imm {
                        ctx.emit(&[if a.bits == 8 { 0xE4 } else { 0xE5 }, p]);
                    } else {
                        ctx.emit_u8(if a.bits == 8 { 0xEC } else { 0xED });
                    }
                }
                _ => return Err(bad(mn)),
            }
        }
        "out" => {
            let att = ctx.att;
            let is_dx = |o: &Op| match o {
                Op::R(r) if !r.vec && r.n == 2 && r.bits == 16 => true,
                Op::M(m) if att && m.seg == 0 && !m.rip && m.index.is_none() && m.disp == Value::Const(0) => {
                    matches!(m.base, Some(r) if !r.vec && r.n == 2 && r.bits == 16)
                }
                _ => false,
            };
            match ops {
                [dst, Op::R(a)] if !a.vec && !a.high && a.n == 0 && matches!(a.bits, 8 | 16 | 32) => {
                    let dx = is_dx(dst);
                    let port_imm = if !dx {
                        match dst {
                            Op::I(v) => {
                                let k = konst(v)?;
                                if !(0..=255).contains(&k) {
                                    return Err(format!("port {} out of range for 8-bit immediate", k));
                                }
                                Some(k as u8)
                            }
                            _ => return Err(bad(mn)),
                        }
                    } else {
                        None
                    };
                    let sp = take_pfx(ctx);
                    if a.bits == 16 {
                        ctx.emit_u8(0x66);
                    }
                    ctx.emit(&sp);
                    if let Some(p) = port_imm {
                        ctx.emit(&[if a.bits == 8 { 0xE6 } else { 0xE7 }, p]);
                    } else {
                        ctx.emit_u8(if a.bits == 8 { 0xEE } else { 0xEF });
                    }
                }
                _ => return Err(bad(mn)),
            }
        }
        "sgdt" | "sidt" | "lgdt" | "lidt" | "invlpg" => match ops {
            [m @ Op::M(_)] => {
                let n = match mn {
                    "sgdt" => 0,
                    "sidt" => 1,
                    "lgdt" => 2,
                    "lidt" => 3,
                    _ => 7,
                };
                gen(ctx, &f0f(0x01), n, m, &[])?;
            }
            _ => return Err(bad(mn)),
        },
        "ltr" => match ops {
            [Op::R(r)] if !r.vec && r.bits == 16 => gen(ctx, &f0f(0x00), 3, &ops[0], &[])?,
            [m @ Op::M(mm)] if mm.size == 0 || mm.size == 16 => gen(ctx, &f0f(0x00), 3, m, &[])?,
            _ => return Err(bad(mn)),
        },
        "str" => match ops {
            [Op::R(r)] if !r.vec && r.bits != 8 => {
                gen(ctx, &F { p66: r.bits == 16, w: r.bits == 64, ..f0f(0x00) }, 1, &ops[0], &[])?;
            }
            [m @ Op::M(mm)] if mm.size == 0 || mm.size == 16 => gen(ctx, &f0f(0x00), 1, m, &[])?,
            _ => return Err(bad(mn)),
        },
        "vstmxcsr" | "vldmxcsr" => match ops {
            [m @ Op::M(_)] => gen_vex(ctx, 0, 1, false, false, 0xAE, if mn == "vstmxcsr" { 3 } else { 2 }, 0, m, &[])?,
            _ => return Err(bad(mn)),
        },
        _ => return Ok(false),
    }
    Ok(true)
}

// ---------------------------------------------------------------- SSE / AVX

#[derive(Clone, Copy, PartialEq)]
enum K {
    /// dst, src (legacy); dst, src1, src2 (VEX)
    A,
    /// dst, src in both
    B,
    /// A with a trailing imm8
    AI,
    /// B with a trailing imm8
    BI,
}

#[derive(Clone, Copy)]
struct I {
    pfx: u8,
    map: u8,
    op: u8,
    k: K,
    w: bool,
    /// scalar: VEX.L is 0 whatever the register width
    lig: bool,
}

fn info(pfx: u8, map: u8, op: u8, k: K) -> Option<I> {
    Some(I { pfx, map, op, k, w: false, lig: false })
}

fn sse_info(mn: &str) -> Option<I> {
    // the ps / pd / ss / sd families
    if mn.len() > 3 {
        let (stem, suf) = mn.split_at(mn.len() - 2);
        let sfx = match suf {
            "ps" => Some((0u8, false)),
            "pd" => Some((0x66, false)),
            "ss" => Some((0xF3, true)),
            "sd" => Some((0xF2, true)),
            _ => None,
        };
        if let Some((pfx, scalar)) = sfx {
            let all = |op: u8| Some(I { pfx, map: 1, op, k: K::A, w: false, lig: scalar });
            let r = match stem {
                "add" => all(0x58),
                "mul" => all(0x59),
                "sub" => all(0x5C),
                "min" => all(0x5D),
                "div" => all(0x5E),
                "max" => all(0x5F),
                "sqrt" => Some(I { pfx, map: 1, op: 0x51, k: if scalar { K::A } else { K::B }, w: false, lig: scalar }),
                "rcp" | "rsqrt" if pfx == 0 || pfx == 0xF3 => Some(I { pfx, map: 1, op: if stem == "rcp" { 0x53 } else { 0x52 }, k: if scalar { K::A } else { K::B }, w: false, lig: scalar }),
                "and" | "andn" | "or" | "xor" if !scalar => all(match stem {
                    "and" => 0x54,
                    "andn" => 0x55,
                    "or" => 0x56,
                    _ => 0x57,
                })
                .map(|i| I { lig: false, ..i }),
                "unpckl" if !scalar => all(0x14),
                "unpckh" if !scalar => all(0x15),
                "shuf" if !scalar => Some(I { pfx, map: 1, op: 0xC6, k: K::AI, w: false, lig: false }),
                "cmp" => Some(I { pfx, map: 1, op: 0xC2, k: K::AI, w: false, lig: scalar }),
                _ if stem.starts_with("cmp") && cmp_pred(mn).is_some() => Some(I { pfx, map: 1, op: 0xC2, k: K::AI, w: false, lig: scalar }),
                "ucomi" | "comi" if scalar => {
                    // ucomiss / ucomisd: "ss" means single (no prefix), "sd" double (66)
                    let p = if suf == "ss" { 0 } else { 0x66 };
                    Some(I { pfx: p, map: 1, op: if stem == "ucomi" { 0x2E } else { 0x2F }, k: K::B, w: false, lig: true })
                }
                "hadd" if suf == "ps" || suf == "pd" => Some(I { pfx: if suf == "ps" { 0xF2 } else { 0x66 }, map: 1, op: 0x7C, k: K::A, w: false, lig: false }),
                "hsub" if suf == "ps" || suf == "pd" => Some(I { pfx: if suf == "ps" { 0xF2 } else { 0x66 }, map: 1, op: 0x7D, k: K::A, w: false, lig: false }),
                "addsub" if suf == "ps" || suf == "pd" => Some(I { pfx: if suf == "ps" { 0xF2 } else { 0x66 }, map: 1, op: 0xD0, k: K::A, w: false, lig: false }),
                "round" => Some(I { pfx: 0x66, map: 3, op: match suf { "ps" => 0x08, "pd" => 0x09, "ss" => 0x0A, _ => 0x0B }, k: if scalar { K::AI } else { K::BI }, w: false, lig: scalar }),
                "blend" if !scalar => Some(I { pfx: 0x66, map: 3, op: if suf == "ps" { 0x0C } else { 0x0D }, k: K::AI, w: false, lig: false }),
                "insert" if suf == "ps" => Some(I { pfx: 0x66, map: 3, op: 0x21, k: K::AI, w: false, lig: true }),
                "dp" if !scalar => Some(I { pfx: 0x66, map: 3, op: if suf == "ps" { 0x40 } else { 0x41 }, k: K::AI, w: false, lig: false }),
                _ => None,
            };
            if r.is_some() {
                return r;
            }
        }
    }
    match mn {
        "cvtss2sd" => Some(I { pfx: 0xF3, map: 1, op: 0x5A, k: K::A, w: false, lig: true }),
        "cvtsd2ss" => Some(I { pfx: 0xF2, map: 1, op: 0x5A, k: K::A, w: false, lig: true }),
        "cvtps2pd" => info(0, 1, 0x5A, K::B),
        "cvtpd2ps" => info(0x66, 1, 0x5A, K::B),
        "cvtdq2ps" => info(0, 1, 0x5B, K::B),
        "cvtps2dq" => info(0x66, 1, 0x5B, K::B),
        "cvttps2dq" => info(0xF3, 1, 0x5B, K::B),
        "cvtdq2pd" => info(0xF3, 1, 0xE6, K::B),
        "cvtpd2dq" => info(0xF2, 1, 0xE6, K::B),
        "cvttpd2dq" => info(0x66, 1, 0xE6, K::B),
        "movhlps" => info(0, 1, 0x12, K::A),
        "movlhps" => info(0, 1, 0x16, K::A),
        "pshufd" => info(0x66, 1, 0x70, K::BI),
        "pshufhw" => info(0xF3, 1, 0x70, K::BI),
        "pshuflw" => info(0xF2, 1, 0x70, K::BI),
        "palignr" => info(0x66, 3, 0x0F, K::AI),
        "pblendw" => info(0x66, 3, 0x0E, K::AI),
        "pclmulqdq" => info(0x66, 3, 0x44, K::AI),
        "mpsadbw" => info(0x66, 3, 0x42, K::AI),
        "ptest" => info(0x66, 2, 0x17, K::B),
        "aesimc" => info(0x66, 2, 0xDB, K::B),
        "aesenc" => info(0x66, 2, 0xDC, K::A),
        "aesenclast" => info(0x66, 2, 0xDD, K::A),
        "aesdec" => info(0x66, 2, 0xDE, K::A),
        "aesdeclast" => info(0x66, 2, 0xDF, K::A),
        "aeskeygenassist" => info(0x66, 3, 0xDF, K::BI),
        _ => {
            // 66 0F integer ops
            let op = match mn {
                "pxor" => 0xEF,
                "pand" => 0xDB,
                "pandn" => 0xDF,
                "por" => 0xEB,
                "paddb" => 0xFC,
                "paddw" => 0xFD,
                "paddd" => 0xFE,
                "paddq" => 0xD4,
                "paddsb" => 0xEC,
                "paddsw" => 0xED,
                "paddusb" => 0xDC,
                "paddusw" => 0xDD,
                "psubb" => 0xF8,
                "psubw" => 0xF9,
                "psubd" => 0xFA,
                "psubq" => 0xFB,
                "psubsb" => 0xE8,
                "psubsw" => 0xE9,
                "psubusb" => 0xD8,
                "psubusw" => 0xD9,
                "pcmpeqb" => 0x74,
                "pcmpeqw" => 0x75,
                "pcmpeqd" => 0x76,
                "pcmpgtb" => 0x64,
                "pcmpgtw" => 0x65,
                "pcmpgtd" => 0x66,
                "punpcklbw" => 0x60,
                "punpcklwd" => 0x61,
                "punpckldq" => 0x62,
                "punpckhbw" => 0x68,
                "punpckhwd" => 0x69,
                "punpckhdq" => 0x6A,
                "punpcklqdq" => 0x6C,
                "punpckhqdq" => 0x6D,
                "packsswb" => 0x63,
                "packuswb" => 0x67,
                "packssdw" => 0x6B,
                "pmullw" => 0xD5,
                "pmulhw" => 0xE5,
                "pmulhuw" => 0xE4,
                "pmuludq" => 0xF4,
                "pmaddwd" => 0xF5,
                "pminub" => 0xDA,
                "pmaxub" => 0xDE,
                "pminsw" => 0xEA,
                "pmaxsw" => 0xEE,
                "pavgb" => 0xE0,
                "pavgw" => 0xE3,
                "psadbw" => 0xF6,
                "psllw" => 0xF1,
                "pslld" => 0xF2,
                "psllq" => 0xF3,
                "psrlw" => 0xD1,
                "psrld" => 0xD2,
                "psrlq" => 0xD3,
                "psraw" => 0xE1,
                "psrad" => 0xE2,
                _ => 0,
            };
            if op != 0 {
                return info(0x66, 1, op, K::A);
            }
            // 66 0F 38
            let (op, k) = match mn {
                "pshufb" => (0x00, K::A),
                "phaddw" => (0x01, K::A),
                "phaddd" => (0x02, K::A),
                "pmaddubsw" => (0x04, K::A),
                "phsubw" => (0x05, K::A),
                "phsubd" => (0x06, K::A),
                "psignb" => (0x08, K::A),
                "psignw" => (0x09, K::A),
                "psignd" => (0x0A, K::A),
                "pmulhrsw" => (0x0B, K::A),
                "pabsb" => (0x1C, K::B),
                "pabsw" => (0x1D, K::B),
                "pabsd" => (0x1E, K::B),
                "pmovsxbw" => (0x20, K::B),
                "pmovsxbd" => (0x21, K::B),
                "pmovsxbq" => (0x22, K::B),
                "pmovsxwd" => (0x23, K::B),
                "pmovsxwq" => (0x24, K::B),
                "pmovsxdq" => (0x25, K::B),
                "pmuldq" => (0x28, K::A),
                "pcmpeqq" => (0x29, K::A),
                "packusdw" => (0x2B, K::A),
                "pmovzxbw" => (0x30, K::B),
                "pmovzxbd" => (0x31, K::B),
                "pmovzxbq" => (0x32, K::B),
                "pmovzxwd" => (0x33, K::B),
                "pmovzxwq" => (0x34, K::B),
                "pmovzxdq" => (0x35, K::B),
                "pcmpgtq" => (0x37, K::A),
                "pminsb" => (0x38, K::A),
                "pminsd" => (0x39, K::A),
                "pminuw" => (0x3A, K::A),
                "pminud" => (0x3B, K::A),
                "pmaxsb" => (0x3C, K::A),
                "pmaxsd" => (0x3D, K::A),
                "pmaxuw" => (0x3E, K::A),
                "pmaxud" => (0x3F, K::A),
                "pmulld" => (0x40, K::A),
                _ => return None,
            };
            info(0x66, 2, op, k)
        }
    }
}

fn pp_of(pfx: u8) -> u8 {
    match pfx {
        0x66 => 1,
        0xF3 => 2,
        0xF2 => 3,
        _ => 0,
    }
}

fn is_vecr(o: &Op) -> bool {
    matches!(o, Op::R(r) if r.vec)
}
fn is_vecrm(o: &Op) -> bool {
    is_vecr(o) || matches!(o, Op::M(_))
}
fn vn(o: &Op) -> u8 {
    match o {
        Op::R(r) => r.n,
        _ => 0,
    }
}
fn wide(ops: &[Op]) -> bool {
    ops.iter().any(|o| matches!(o, Op::R(r) if r.vec && r.bits == 256))
}
fn no_zmm(ops: &[Op]) -> Result<(), String> {
    if ops.iter().any(|o| matches!(o, Op::R(r) if r.vec && r.bits == 512)) {
        return Err("zmm registers need EVEX, which this instruction has no form for".to_string());
    }
    Ok(())
}

/// An operand only EVEX encodes: zmm, xmm16-31 / ymm16-31, an opmask register, a broadcast.
fn needs_evex(o: &Op) -> bool {
    match o {
        Op::R(r) => r.vec && (r.n >= 16 || r.bits == 512),
        Op::K(_) => true,
        Op::M(m) => m.bcst != 0,
        _ => false,
    }
}

/// A vec reg (or gpr) dst + r/m with VEX or legacy encoding.
/// `vv`: the VEX.vvvv register (None = unused).
fn vecgen(ctx: &mut Ctx, vex: bool, pfx: u8, map: u8, w: bool, l: bool, op: u8, reg: u8, vv: Option<u8>, rm: &Op, imm: &[u8], rex8: bool) -> Result<(), String> {
    if vex {
        gen_vex(ctx, pp_of(pfx), map, w, l, op, reg, vv.unwrap_or(0), rm, imm)
    } else {
        gen(ctx, &F { pfx, w, map, op, rex8, ..F::default() }, reg, rm, imm)
    }
}

/// fmadd/fmsub/fnmadd/fnmsub + 132/213/231 + ps/pd/ss/sd: (opcode, VEX.W).
fn fma_info(nm: &str) -> Option<(u8, bool)> {
    let (kind, rest) = if let Some(r) = nm.strip_prefix("fnmadd") {
        (4u8, r)
    } else if let Some(r) = nm.strip_prefix("fnmsub") {
        (6, r)
    } else if let Some(r) = nm.strip_prefix("fmadd") {
        (0, r)
    } else if let Some(r) = nm.strip_prefix("fmsub") {
        (2, r)
    } else {
        return None;
    };
    let base = match rest.get(..3)? {
        "132" => 0x90u8,
        "213" => 0xA0,
        "231" => 0xB0,
        _ => return None,
    };
    let (w, scalar) = match &rest[3..] {
        "ps" => (false, false),
        "pd" => (true, false),
        "ss" => (false, true),
        "sd" => (true, true),
        _ => return None,
    };
    Some((base + 8 + kind + scalar as u8, w))
}

fn sse_insn(ctx: &mut Ctx, mn: &str, ops: &[Op], mask: Mask) -> Result<bool, String> {
    let vex = mn.starts_with('v') && mn.len() > 2;
    let nm = if vex { &mn[1..] } else { mn };
    if mask.k != 0 || ops.iter().any(needs_evex) {
        if vex && evex_insn(ctx, mn, nm, ops, mask)? {
            return Ok(true);
        }
        if mask.k != 0 || ops.iter().any(|o| matches!(o, Op::K(_)) || matches!(o, Op::M(m) if m.bcst != 0)) {
            return Err(format!("unsupported operands for `{}`: no EVEX form takes them", mn));
        }
        // zmm or xmm16-31: the legacy / VEX form names the register it cannot encode
        return sse_insn2(ctx, mn, nm, vex, ops);
    }
    let at = ctx.pos();
    let r = sse_insn2(ctx, mn, nm, vex, ops);
    if !vex || matches!(r, Ok(true)) || ctx.pos() != at {
        return r;
    }
    // the EVEX-only mnemonics and operand shapes (`vpandd`, `vpermq ymm0, ymm1, ymm2`, ...); an
    // instruction with a VEX form must be in the VEX tables, or it would get the EVEX one here,
    // which needs AVX-512
    match (evex_insn(ctx, mn, nm, ops, mask), r) {
        (Ok(true), _) => Ok(true),
        (e, Ok(false)) => e,
        (_, r) => r,
    }
}

fn sse_insn2(ctx: &mut Ctx, mn: &str, nm: &str, vex: bool, ops: &[Op]) -> Result<bool, String> {
    no_zmm(ops)?;
    let l = wide(ops);
    // ---- fused multiply-add (VEX only)
    if vex {
        if let Some((op, w)) = fma_info(nm) {
            let scalar = nm.ends_with("ss") || nm.ends_with("sd");
            return match ops {
                [d, s1, s2] if is_vecr(d) && is_vecr(s1) && is_vecrm(s2) => {
                    gen_vex(ctx, 1, 2, w, l && !scalar, op, vn(d), vn(s1), s2, &[])?;
                    Ok(true)
                }
                _ => Err(bad(mn)),
            };
        }
    }
    // ---- FMA4 (VEX.W picks which of the last two sources is r/m; the other is in imm8[7:4], and
    // registers alone take W = 1, as LLVM encodes them)
    if let ("vfmaddss" | "vfmaddsd", [d, s1, s2, s3]) = (mn, ops) {
        let op = if mn == "vfmaddss" { 0x6A } else { 0x6B };
        let bits = if mn == "vfmaddss" { 32 } else { 64 };
        let xmm = |o: &Op| matches!(o, Op::R(R { vec: true, bits: 128, n: 0..=15, .. }));
        let mem = |o: &Op| matches!(o, Op::M(m) if m.size == 0 || m.size == bits);
        let (w, rm, reg) = if xmm(s2) && (xmm(s3) || mem(s3)) {
            (true, s3, s2)
        } else if mem(s2) && xmm(s3) {
            (false, s2, s3)
        } else {
            return Err(bad(mn));
        };
        if !xmm(d) || !xmm(s1) {
            return Err(bad(mn));
        }
        gen_vex(ctx, 1, 3, w, false, op, vn(d), vn(s1), rm, &[vn(reg) << 4])?;
        return Ok(true);
    }
    // ---- moves
    let movlike = match nm {
        "movaps" => Some((0u8, 0x28u8, Some(0x29u8))),
        "movups" => Some((0, 0x10, Some(0x11))),
        "movapd" => Some((0x66, 0x28, Some(0x29))),
        "movupd" => Some((0x66, 0x10, Some(0x11))),
        "movdqa" => Some((0x66, 0x6F, Some(0x7F))),
        "movdqu" => Some((0xF3, 0x6F, Some(0x7F))),
        "movntps" => Some((0, 0, Some(0x2B))),
        "movntpd" => Some((0x66, 0, Some(0x2B))),
        "movntdq" => Some((0x66, 0, Some(0xE7))),
        "movlps" => Some((0, 0x12, Some(0x13))),
        "movhps" => Some((0, 0x16, Some(0x17))),
        "movlpd" => Some((0x66, 0x12, Some(0x13))),
        "movhpd" => Some((0x66, 0x16, Some(0x17))),
        "movddup" => Some((0xF2, 0x12, None)),
        "movshdup" => Some((0xF3, 0x16, None)),
        "movsldup" => Some((0xF3, 0x12, None)),
        "lddqu" => Some((0xF2, 0xF0, None)),
        _ => None,
    };
    if let Some((pfx, load, store)) = movlike {
        let three = vex && matches!(nm, "movlps" | "movhps" | "movlpd" | "movhpd") && ops.len() == 3;
        return match ops {
            [d, s] if is_vecr(d) && is_vecrm(s) && load != 0 => {
                vecgen(ctx, vex, pfx, 1, false, l, load, vn(d), None, s, &[], false)?;
                Ok(true)
            }
            [d @ Op::M(_), s] if is_vecr(s) && store.is_some() => {
                vecgen(ctx, vex, pfx, 1, false, l, store.unwrap(), vn(s), None, d, &[], false)?;
                Ok(true)
            }
            [d, s1, s2 @ Op::M(_)] if three && is_vecr(d) && is_vecr(s1) => {
                gen_vex(ctx, pp_of(pfx), 1, false, false, load, vn(d), vn(s1), s2, &[])?;
                Ok(true)
            }
            _ => Err(bad(mn)),
        };
    }
    if matches!(nm, "movss" | "movsd") && !ops.is_empty() {
        let pfx = if nm == "movss" { 0xF3 } else { 0xF2 };
        return match ops {
            [d, s] if is_vecr(d) && is_vecrm(s) => {
                vecgen(ctx, vex, pfx, 1, false, false, 0x10, vn(d), None, s, &[], false)?;
                Ok(true)
            }
            [d @ Op::M(_), s] if is_vecr(s) => {
                vecgen(ctx, vex, pfx, 1, false, false, 0x11, vn(s), None, d, &[], false)?;
                Ok(true)
            }
            [d, s1, s2] if vex && is_vecr(d) && is_vecr(s1) && is_vecr(s2) => {
                gen_vex(ctx, pp_of(pfx), 1, false, false, 0x10, vn(d), vn(s1), s2, &[])?;
                Ok(true)
            }
            _ => Err(bad(mn)),
        };
    }
    match nm {
        "movd" | "movq" => {
            let q = nm == "movq";
            return match ops {
                [d, s] if is_vecr(d) && matches!(s, Op::R(r) if !r.vec) => {
                    let Op::R(r) = s else { unreachable!() };
                    if r.bits != if q { 64 } else { 32 } {
                        return Err(bad(mn));
                    }
                    vecgen(ctx, vex, 0x66, 1, q, false, 0x6E, vn(d), None, s, &[], false)?;
                    Ok(true)
                }
                [d, s @ Op::M(m)] if is_vecr(d) && (!q || m.size == 0 || m.size == 64) => {
                    if q {
                        vecgen(ctx, vex, 0xF3, 1, false, false, 0x7E, vn(d), None, s, &[], false)?;
                    } else {
                        vecgen(ctx, vex, 0x66, 1, false, false, 0x6E, vn(d), None, s, &[], false)?;
                    }
                    Ok(true)
                }
                [d, s] if q && is_vecr(d) && is_vecr(s) => {
                    vecgen(ctx, vex, 0xF3, 1, false, false, 0x7E, vn(d), None, s, &[], false)?;
                    Ok(true)
                }
                [d @ Op::R(r), s] if !r.vec && is_vecr(s) => {
                    if r.bits != if q { 64 } else { 32 } {
                        return Err(bad(mn));
                    }
                    vecgen(ctx, vex, 0x66, 1, q, false, 0x7E, vn(s), None, d, &[], false)?;
                    Ok(true)
                }
                [d @ Op::M(_), s] if is_vecr(s) => {
                    if q {
                        vecgen(ctx, vex, 0x66, 1, false, false, 0xD6, vn(s), None, d, &[], false)?;
                    } else {
                        vecgen(ctx, vex, 0x66, 1, false, false, 0x7E, vn(s), None, d, &[], false)?;
                    }
                    Ok(true)
                }
                _ => Err(bad(mn)),
            };
        }
        "cvtsi2ss" | "cvtsi2sd" => {
            let pfx = if nm == "cvtsi2ss" { 0xF3 } else { 0xF2 };
            let (d, v1, s) = match ops {
                [d, s] if !vex => (d, None, s),
                [d, s1, s] if vex => (d, Some(s1), s),
                _ => return Err(bad(mn)),
            };
            if !is_vecr(d) || !is_int_rm(s) {
                return Err(bad(mn));
            }
            let bits = ibits(s).ok_or_else(|| format!("ambiguous operand size for `{}`", mn))?;
            if bits != 32 && bits != 64 {
                return Err(bad(mn));
            }
            vecgen(ctx, vex, pfx, 1, bits == 64, false, 0x2A, vn(d), v1.map(vn), s, &[], false)?;
            return Ok(true);
        }
        "cvttss2si" | "cvttsd2si" | "cvtss2si" | "cvtsd2si" => {
            let pfx = if nm.contains("ss") { 0xF3 } else { 0xF2 };
            let op = if nm.starts_with("cvtt") { 0x2C } else { 0x2D };
            return match ops {
                [d @ Op::R(r), s] if !r.vec && (r.bits == 32 || r.bits == 64) && is_vecrm(s) => {
                    vecgen(ctx, vex, pfx, 1, r.bits == 64, false, op, r.enc(), None, s, &[], false)?;
                    let _ = d;
                    Ok(true)
                }
                _ => Err(bad(mn)),
            };
        }
        "movmskps" | "movmskpd" | "pmovmskb" => {
            let pfx = if nm == "movmskps" { 0 } else { 0x66 };
            let op = if nm == "pmovmskb" { 0xD7 } else { 0x50 };
            return match ops {
                [Op::R(r), s] if !r.vec && is_vecr(s) && r.bits >= 32 => {
                    vecgen(ctx, vex, pfx, 1, false, l, op, r.enc(), None, s, &[], false)?;
                    Ok(true)
                }
                _ => Err(bad(mn)),
            };
        }
        "pextrb" | "pextrw" | "pextrd" | "pextrq" | "extractps" => {
            let (op, w) = match nm {
                "pextrb" => (0x14, false),
                "pextrw" => (0x15, false),
                "pextrd" => (0x16, false),
                "pextrq" => (0x16, true),
                _ => (0x17, false),
            };
            return match ops {
                [d, s, Op::I(v)] if is_vecr(s) && is_int_rm(d) => {
                    let imm = imm_le(konst(v)?, 1)?;
                    if nm == "pextrw" {
                        if let Op::R(r) = d {
                            // 66 0F C5 /r ib: reg = gpr, rm = xmm
                            vecgen(ctx, vex, 0x66, 1, false, false, 0xC5, r.enc(), None, s, &imm, false)?;
                            return Ok(true);
                        }
                    }
                    vecgen(ctx, vex, 0x66, 3, w, false, op, vn(s), None, d, &imm, false)?;
                    Ok(true)
                }
                _ => Err(bad(mn)),
            };
        }
        "pinsrb" | "pinsrw" | "pinsrd" | "pinsrq" => {
            let (map, op, w) = match nm {
                "pinsrb" => (3, 0x20, false),
                "pinsrw" => (1, 0xC4, false),
                "pinsrd" => (3, 0x22, false),
                _ => (3, 0x22, true),
            };
            let (d, v1, s, v) = match ops {
                [d, s, Op::I(v)] if !vex => (d, None, s, v),
                [d, s1, s, Op::I(v)] if vex => (d, Some(s1), s, v),
                _ => return Err(bad(mn)),
            };
            if !is_vecr(d) || !is_int_rm(s) {
                return Err(bad(mn));
            }
            let imm = imm_le(konst(v)?, 1)?;
            vecgen(ctx, vex, 0x66, map, w, false, op, vn(d), v1.map(vn), s, &imm, false)?;
            return Ok(true);
        }
        "pslldq" | "psrldq" | "psllw" | "pslld" | "psllq" | "psrlw" | "psrld" | "psrlq" | "psraw" | "psrad" if matches!(ops.last(), Some(Op::I(_))) => {
            let (op, n) = match nm {
                "psllw" => (0x71, 6),
                "pslld" => (0x72, 6),
                "psllq" => (0x73, 6),
                "psrlw" => (0x71, 2),
                "psrld" => (0x72, 2),
                "psrlq" => (0x73, 2),
                "psraw" => (0x71, 4),
                "psrad" => (0x72, 4),
                "pslldq" => (0x73, 7),
                _ => (0x73, 3),
            };
            let Some(Op::I(v)) = ops.last() else { unreachable!() };
            let imm = imm_le(konst(v)?, 1)?;
            return match ops {
                [d, _] if !vex && is_vecr(d) => {
                    vecgen(ctx, false, 0x66, 1, false, false, op, n, None, d, &imm, false)?;
                    Ok(true)
                }
                [d, s, _] if vex && is_vecr(d) && is_vecr(s) => {
                    gen_vex(ctx, 1, 1, false, l, op, n, vn(d), s, &imm)?;
                    Ok(true)
                }
                _ => Err(bad(mn)),
            };
        }
        // VEX-only data movement
        "broadcastss" | "broadcastsd" | "broadcastf128" | "broadcasti128" | "pbroadcastb" | "pbroadcastw" | "pbroadcastd" | "pbroadcastq" if vex => {
            let op = match nm {
                "broadcastss" => 0x18,
                "broadcastsd" => 0x19,
                "broadcastf128" => 0x1A,
                "broadcasti128" => 0x5A,
                "pbroadcastb" => 0x78,
                "pbroadcastw" => 0x79,
                "pbroadcastd" => 0x58,
                _ => 0x59,
            };
            return match ops {
                [d, s] if is_vecr(d) && is_vecrm(s) => {
                    gen_vex(ctx, 1, 2, false, l, op, vn(d), 0, s, &[])?;
                    Ok(true)
                }
                _ => Err(bad(mn)),
            };
        }
        "perm2f128" | "perm2i128" if vex => {
            let op = if nm == "perm2f128" { 0x06 } else { 0x46 };
            return match ops {
                [d, s1, s2, Op::I(v)] if is_vecr(d) && is_vecr(s1) && is_vecrm(s2) => {
                    gen_vex(ctx, 1, 3, false, true, op, vn(d), vn(s1), s2, &imm_le(konst(v)?, 1)?)?;
                    Ok(true)
                }
                _ => Err(bad(mn)),
            };
        }
        "permq" | "permpd" if vex => {
            let op = if nm == "permq" { 0x00 } else { 0x01 };
            return match ops {
                [d, s, Op::I(v)] if is_vecr(d) && is_vecrm(s) => {
                    gen_vex(ctx, 1, 3, true, true, op, vn(d), 0, s, &imm_le(konst(v)?, 1)?)?;
                    Ok(true)
                }
                _ => Err(bad(mn)),
            };
        }
        "psrlvd" | "psrlvq" | "psravd" | "psllvd" | "psllvq" if vex => {
            let op = match &nm[..5] {
                "psrlv" => 0x45,
                "psrav" => 0x46,
                _ => 0x47,
            };
            return match ops {
                [d, s1, s2] if is_vecr(d) && is_vecr(s1) && is_vecrm(s2) => {
                    gen_vex(ctx, 1, 2, nm.ends_with('q'), l, op, vn(d), vn(s1), s2, &[])?;
                    Ok(true)
                }
                _ => Err(bad(mn)),
            };
        }
        "permd" | "permps" if vex => {
            let op = if nm == "permd" { 0x36 } else { 0x16 };
            return match ops {
                [d, s1, s2] if is_vecr(d) && is_vecr(s1) && is_vecrm(s2) => {
                    gen_vex(ctx, 1, 2, false, true, op, vn(d), vn(s1), s2, &[])?;
                    Ok(true)
                }
                _ => Err(bad(mn)),
            };
        }
        "insertf128" | "inserti128" if vex => {
            let op = if nm == "insertf128" { 0x18 } else { 0x38 };
            return match ops {
                [d, s1, s2, Op::I(v)] if is_vecr(d) && is_vecr(s1) && is_vecrm(s2) => {
                    gen_vex(ctx, 1, 3, false, true, op, vn(d), vn(s1), s2, &imm_le(konst(v)?, 1)?)?;
                    Ok(true)
                }
                _ => Err(bad(mn)),
            };
        }
        "extractf128" | "extracti128" if vex => {
            let op = if nm == "extractf128" { 0x19 } else { 0x39 };
            return match ops {
                [d, s, Op::I(v)] if is_vecrm(d) && is_vecr(s) => {
                    gen_vex(ctx, 1, 3, false, true, op, vn(s), 0, d, &imm_le(konst(v)?, 1)?)?;
                    Ok(true)
                }
                _ => Err(bad(mn)),
            };
        }
        "blendvps" | "blendvpd" | "pblendvb" if vex => {
            let op = match nm {
                "blendvps" => 0x4A,
                "blendvpd" => 0x4B,
                _ => 0x4C,
            };
            return match ops {
                [d, s1, s2, Op::R(m)] if is_vecr(d) && is_vecr(s1) && is_vecrm(s2) && m.vec => {
                    gen_vex(ctx, 1, 3, false, l, op, vn(d), vn(s1), s2, &[m.n << 4])?;
                    Ok(true)
                }
                _ => Err(bad(mn)),
            };
        }
        _ => {}
    }
    // ---- the generic families
    let Some(mut i) = sse_info(nm) else { return Ok(false) };
    let mut ops2: Vec<Op>;
    let mut ops = ops;
    // cmpeqps ... : the predicate in the mnemonic
    if i.k == K::AI && i.op == 0xC2 && i.map == 1 {
        // `cmp<pred>ps`: handled by the caller's name split; plain `cmpps` has an explicit imm
    }
    let _ = &mut i;
    if let Some(p) = cmp_pred(nm) {
        ops2 = ops.to_vec();
        ops2.push(Op::I(Value::Const(p as i128)));
        ops = &ops2;
    }
    let l = l && !i.lig;
    let imm_of = |ops: &[Op]| -> Result<Vec<u8>, String> {
        match ops.last() {
            Some(Op::I(v)) => imm_le(konst(v)?, 1),
            _ => Err(bad(mn)),
        }
    };
    match i.k {
        K::A | K::AI => {
            let (nreg, imm) = if i.k == K::AI { (ops.len() - 1, imm_of(ops)?) } else { (ops.len(), vec![]) };
            let regs = &ops[..nreg.min(ops.len())];
            if i.k == K::AI && ops.is_empty() {
                return Err(bad(mn));
            }
            match (vex, regs) {
                (false, [d, s]) if is_vecr(d) && is_vecrm(s) => vecgen(ctx, false, i.pfx, i.map, i.w, false, i.op, vn(d), None, s, &imm, false)?,
                (true, [d, s1, s2]) if is_vecr(d) && is_vecr(s1) && is_vecrm(s2) => gen_vex(ctx, pp_of(i.pfx), i.map, i.w, l, i.op, vn(d), vn(s1), s2, &imm)?,
                _ => return Err(bad(mn)),
            }
        }
        K::B | K::BI => {
            let (nreg, imm) = if i.k == K::BI { (ops.len().saturating_sub(1), imm_of(ops)?) } else { (ops.len(), vec![]) };
            let regs = &ops[..nreg];
            match regs {
                [d, s] if is_vecr(d) && is_vecrm(s) => vecgen(ctx, vex, i.pfx, i.map, i.w, l, i.op, vn(d), None, s, &imm, false)?,
                _ => return Err(bad(mn)),
            }
        }
    }
    Ok(true)
}

/// `cmpeqps` ... `cmpordsd`: the predicate number.
fn cmp_pred(nm: &str) -> Option<u8> {
    let rest = nm.strip_prefix("cmp")?;
    let (p, _) = rest.split_at(rest.len().checked_sub(2)?);
    Some(match p {
        "eq" => 0,
        "lt" => 1,
        "le" => 2,
        "unord" => 3,
        "neq" => 4,
        "nlt" => 5,
        "nle" => 6,
        "ord" => 7,
        _ => return None,
    })
}

// ---------------------------------------------------------------- AVX-512

/// The write mask of an EVEX destination: `{k1}`..`{k7}` (0: none) and zeroing `{z}`.
#[derive(Clone, Copy, Default)]
struct Mask {
    k: u8,
    z: bool,
}

/// Splits the AVX-512 decorators off the end of an operand: a write mask `{k1}` (AT&T `{%k1}`),
/// zeroing `{z}` and a memory broadcast `{1to16}` (N).
fn decorators(t: &[Tok]) -> Result<(&[Tok], Mask, u16), String> {
    let (mut t, mut mask, mut bcst) = (t, Mask::default(), 0u16);
    while t.last().is_some_and(|x| x.is(b'}')) {
        let open = t.iter().rposition(|x| x.is(b'{')).ok_or("unbalanced `}` in an operand")?;
        match &t[open + 1..t.len() - 1] {
            [Tok::Ident(s)] if s.eq_ignore_ascii_case("z") && !mask.z => mask.z = true,
            [Tok::Ident(s)] | [Tok::Punct(b'%'), Tok::Ident(s)] if parse_k(s).is_some() && mask.k == 0 => {
                mask.k = parse_k(s).filter(|&k| k != 0).ok_or("`k0` cannot be a write mask")?;
            }
            [Tok::Int(1), Tok::Ident(s)] if bcst == 0 => {
                bcst = s.strip_prefix("to").and_then(|n| n.parse().ok()).filter(|&n| matches!(n, 2 | 4 | 8 | 16)).ok_or("invalid broadcast decorator")?;
            }
            _ => return Err("unsupported operand decorator (embedded rounding and `{sae}` are not supported)".to_string()),
        }
        t = &t[..open];
    }
    if mask.z && mask.k == 0 {
        return Err("zeroing `{z}` needs a write mask `{k1}`..`{k7}`".to_string());
    }
    Ok((t, mask, bcst))
}

/// The opmask instructions (VEX encoded). The size letter picks the prefix and VEX.W: `w` none
/// W0, `b` 66 W0, `q` none W1, `d` 66 W1.
fn kmask_insn(ctx: &mut Ctx, mn: &str, ops: &[Op]) -> Result<bool, String> {
    let Some(rest) = mn.strip_prefix('k') else { return Ok(false) };
    let unpck = match rest {
        "unpckbw" => Some((1, false)),
        "unpckwd" => Some((0, false)),
        "unpckdq" => Some((0, true)),
        _ => None,
    };
    if let Some((pp, w)) = unpck {
        let [Op::K(d), Op::K(a), b @ Op::K(_)] = ops else { return Err(bad(mn)) };
        gen_vex(ctx, pp, 1, w, true, 0x4B, *d, *a, b, &[])?;
        return Ok(true);
    }
    let Some(sz) = rest.chars().last() else { return Ok(false) };
    let stem = &rest[..rest.len() - 1];
    let (pp, w, bits) = match sz {
        'w' => (0, false, 16),
        'b' => (1, false, 8),
        'q' => (0, true, 64),
        'd' => (1, true, 32),
        _ => return Ok(false),
    };
    match stem {
        "mov" => {
            // to and from a general register: none / 66 / F2 (d, q), a 32-bit register below q
            let (gpp, gbits) = match sz {
                'w' => (0, 32),
                'b' => (1, 32),
                'd' => (3, 32),
                _ => (3, 64),
            };
            match ops {
                [Op::K(d), s @ (Op::K(_) | Op::M(_))] if ibits(s).is_none_or(|b| b == bits) => gen_vex(ctx, pp, 1, w, false, 0x90, *d, 0, s, &[])?,
                [m @ Op::M(mm), Op::K(s)] if mm.size == 0 || mm.size == bits => gen_vex(ctx, pp, 1, w, false, 0x91, *s, 0, m, &[])?,
                [Op::K(d), g @ Op::R(r)] if !r.vec && r.bits == gbits => gen_vex(ctx, gpp, 1, sz == 'q', false, 0x92, *d, 0, g, &[])?,
                [Op::R(r), s @ Op::K(_)] if !r.vec && r.bits == gbits => gen_vex(ctx, gpp, 1, sz == 'q', false, 0x93, r.n, 0, s, &[])?,
                _ => return Err(bad(mn)),
            }
        }
        "shiftl" | "shiftr" => {
            // 66 0F3A 30 (r) / 32 (l): b W0, w W1; one up: d W0, q W1
            let op = (if stem == "shiftl" { 0x32 } else { 0x30 }) + (bits >= 32) as u8;
            let [Op::K(d), s @ Op::K(_), Op::I(v)] = ops else { return Err(bad(mn)) };
            gen_vex(ctx, 1, 3, matches!(sz, 'w' | 'q'), false, op, *d, 0, s, &imm_le(konst(v)?, 1)?)?;
        }
        _ => {
            let (op, three) = match stem {
                "and" => (0x41, true),
                "andn" => (0x42, true),
                "not" => (0x44, false),
                "or" => (0x45, true),
                "xnor" => (0x46, true),
                "xor" => (0x47, true),
                "add" => (0x4A, true),
                "ortest" => (0x98, false),
                "test" => (0x99, false),
                _ => return Ok(false),
            };
            match (three, ops) {
                (true, [Op::K(d), Op::K(a), b @ Op::K(_)]) => gen_vex(ctx, pp, 1, w, true, op, *d, *a, b, &[])?,
                (false, [Op::K(d), s @ Op::K(_)]) => gen_vex(ctx, pp, 1, w, false, op, *d, 0, s, &[])?,
                _ => return Err(bad(mn)),
            }
        }
    }
    Ok(true)
}

/// Operand kinds of an EVEX form.
#[derive(Clone, Copy, PartialEq)]
enum Ek {
    /// a vector of the instruction's length
    V,
    /// half the length (256 of 512 bits)
    H,
    /// always xmm
    X,
    /// an opmask register
    K,
    G32,
    G64,
}

/// Operand order of an EVEX form (Intel order).
#[derive(Clone, Copy, PartialEq)]
enum Ef {
    /// dst (modrm.reg), src1 (vvvv), src2 (modrm.rm)
    Rvm,
    /// dst (modrm.reg), src (modrm.rm)
    Rm,
    /// dst (modrm.rm), src (modrm.reg)
    Mr,
    /// dst (vvvv), src (modrm.rm); the opcode extension in modrm.reg (shifts by an immediate)
    Vm(u8),
}

/// An EVEX form: prefix (`pp` 0 none, 1 66, 2 F3, 3 F2), opcode map (1 0F, 2 0F38, 3 0F3A),
/// opcode and W, then the operands.
#[derive(Clone, Copy)]
struct Ev {
    pp: u8,
    map: u8,
    op: u8,
    w: bool,
    f: Ef,
    /// a trailing imm8
    imm: bool,
    /// kind of the modrm.reg operand; vvvv is always a vector of the instruction's length
    rk: Ek,
    /// kind of the modrm.rm operand
    mk: Ek,
    /// bits a memory operand reads or writes (0: the width of `mk`)
    mb: u16,
    /// bytes of a `{1toN}` broadcast element (0: no broadcast form)
    bc: u8,
    /// scale of a compressed 8-bit displacement when it is not the access size (0)
    n: u8,
    /// vector lengths: bit 0 128, bit 1 256, bit 2 512
    vls: u8,
    /// takes a write mask
    mask: bool,
    /// the r/m operand: a register only / memory only
    reg_only: bool,
    mem_only: bool,
}

fn ev(pp: u8, map: u8, op: u8, w: bool, f: Ef) -> Ev {
    Ev { pp, map, op, w, f, imm: false, rk: Ek::V, mk: Ek::V, mb: 0, bc: 0, n: 0, vls: 7, mask: true, reg_only: false, mem_only: false }
}

impl Ev {
    fn i(self) -> Ev {
        Ev { imm: true, ..self }
    }
    /// broadcasts dwords (W0) or qwords (W1)
    fn b(self) -> Ev {
        Ev { bc: if self.w { 8 } else { 4 }, ..self }
    }
    /// writes an opmask register (compares, tests)
    fn kd(self) -> Ev {
        Ev { rk: Ek::K, ..self }
    }
    fn src(self, mk: Ek, mb: u16) -> Ev {
        Ev { mk, mb, ..self }
    }
    fn vl(self, vls: u8) -> Ev {
        Ev { vls, ..self }
    }
    /// a scalar of `bits`: xmm registers, L'L ignored (encoded 0)
    fn scalar(self, bits: u16) -> Ev {
        Ev { vls: 1, mb: bits, ..self }
    }
    fn nomask(self) -> Ev {
        Ev { mask: false, ..self }
    }
    /// Tuple1 Scalar of a full-vector access (compress / expand): disp8 scales by the element
    fn t1s(self, n: u8) -> Ev {
        Ev { n, ..self }
    }
}

/// The EVEX form of `nm` (the mnemonic without its `v`) for these operands.
fn evex_info(nm: &str, ops: &[Op]) -> Option<Ev> {
    use Ef::*;
    let imm_last = matches!(ops.last(), Some(Op::I(_)));
    let store = matches!(ops.first(), Some(Op::M(_)));
    let gpr = |i: usize| matches!(ops.get(i), Some(Op::R(r)) if !r.vec);
    if let Some((op, w)) = fma_info(nm) {
        let e = ev(1, 2, op, w, Rvm);
        return Some(if nm.ends_with("ss") || nm.ends_with("sd") { e.scalar(if w { 64 } else { 32 }) } else { e.b() });
    }
    // the ps / pd / ss / sd families
    if nm.len() > 3 {
        let (stem, suf) = nm.split_at(nm.len() - 2);
        let fam = match suf {
            "ps" => Some((0, false, false)),
            "pd" => Some((1, true, false)),
            "ss" => Some((2, false, true)),
            "sd" => Some((3, true, true)),
            _ => None,
        };
        if let Some((pp, w, scalar)) = fam {
            let arith = |op: u8| {
                let e = ev(pp, 1, op, w, Rvm);
                if scalar {
                    e.scalar(if w { 64 } else { 32 })
                } else {
                    e.b()
                }
            };
            let packed = |map: u8, op: u8, f: Ef| (!scalar).then(|| ev(if map == 1 { pp } else { 1 }, map, op, w, f).b());
            let e = match stem {
                "add" => Some(arith(0x58)),
                "mul" => Some(arith(0x59)),
                "sub" => Some(arith(0x5C)),
                "min" => Some(arith(0x5D)),
                "div" => Some(arith(0x5E)),
                "max" => Some(arith(0x5F)),
                "sqrt" if scalar => Some(arith(0x51)),
                "sqrt" => packed(1, 0x51, Rm),
                "cmp" => Some(arith(0xC2).i().kd()),
                "and" => packed(1, 0x54, Rvm),
                "andn" => packed(1, 0x55, Rvm),
                "or" => packed(1, 0x56, Rvm),
                "xor" => packed(1, 0x57, Rvm),
                "unpckl" => packed(1, 0x14, Rvm),
                "unpckh" => packed(1, 0x15, Rvm),
                "shuf" => packed(1, 0xC6, Rvm).map(Ev::i),
                "blendm" => packed(2, 0x65, Rvm),
                "permi2" => packed(2, 0x77, Rvm),
                "permt2" => packed(2, 0x7F, Rvm),
                "perm" if imm_last && w => packed(3, 0x01, Rm).map(|e| e.i().vl(6)),
                "perm" => packed(2, 0x16, Rvm).map(|e| e.vl(6)),
                _ => None,
            };
            if e.is_some() {
                return e;
            }
        }
    }
    // data movement
    let e = match nm {
        "movdqa32" | "movdqa64" | "movdqu32" | "movdqu64" | "movdqu8" | "movdqu16" => {
            let pp = match &nm[..6] {
                "movdqa" => 1,
                _ if nm == "movdqu8" || nm == "movdqu16" => 3,
                _ => 2,
            };
            let w = nm.ends_with("64") || nm.ends_with("16");
            if store {
                ev(pp, 1, 0x7F, w, Mr)
            } else {
                ev(pp, 1, 0x6F, w, Rm)
            }
        }
        "movups" | "movupd" | "movaps" | "movapd" => {
            let pd = nm.ends_with('d');
            let op = if nm.starts_with("movu") { 0x10 } else { 0x28 };
            if store {
                ev(pd as u8, 1, op + 1, pd, Mr)
            } else {
                ev(pd as u8, 1, op, pd, Rm)
            }
        }
        "movd" if gpr(0) || store => ev(1, 1, 0x7E, false, Mr).src(Ek::G32, 0).vl(1).nomask(),
        "movd" => ev(1, 1, 0x6E, false, Rm).src(Ek::G32, 0).vl(1).nomask(),
        "movq" if gpr(0) => ev(1, 1, 0x7E, true, Mr).src(Ek::G64, 0).vl(1).nomask(),
        "movq" if gpr(1) => ev(1, 1, 0x6E, true, Rm).src(Ek::G64, 0).vl(1).nomask(),
        "movq" if store => ev(1, 1, 0xD6, true, Mr).src(Ek::X, 64).vl(1).nomask(),
        "movq" => ev(2, 1, 0x7E, true, Rm).src(Ek::X, 64).vl(1).nomask(),
        "pbroadcastb" | "pbroadcastw" | "pbroadcastd" | "pbroadcastq" => {
            let (k, bits) = match nm {
                "pbroadcastb" => (0u8, 8u16),
                "pbroadcastw" => (1, 16),
                "pbroadcastd" => (2, 32),
                _ => (3, 64),
            };
            if gpr(1) {
                ev(1, 2, 0x7A + k.min(2), k == 3, Rm).src(if k == 3 { Ek::G64 } else { Ek::G32 }, 0)
            } else {
                ev(1, 2, [0x78, 0x79, 0x58, 0x59][k as usize], k == 3, Rm).src(Ek::X, bits)
            }
        }
        "broadcastss" => ev(1, 2, 0x18, false, Rm).src(Ek::X, 32),
        "broadcastsd" => ev(1, 2, 0x19, true, Rm).src(Ek::X, 64).vl(6),
        // 128 / 256-bit lanes; the float and integer forms differ only in the opcode, W picks
        // the element size (32x4 / 64x2, 32x8 / 64x4)
        "broadcastf32x4" | "broadcasti32x4" => Ev { mem_only: true, ..ev(1, 2, if nm == "broadcastf32x4" { 0x1A } else { 0x5A }, false, Rm).src(Ek::X, 128).vl(6) },
        "broadcastf64x4" | "broadcasti64x4" => Ev { mem_only: true, ..ev(1, 2, if nm == "broadcastf64x4" { 0x1B } else { 0x5B }, true, Rm).src(Ek::H, 256).vl(4) },
        "extractf32x4" | "extractf64x2" | "extracti32x4" | "extracti64x2" => {
            ev(1, 3, if nm.starts_with("extractf") { 0x19 } else { 0x39 }, nm.ends_with("x2"), Mr).i().src(Ek::X, 128).vl(6)
        }
        "extractf32x8" | "extractf64x4" | "extracti32x8" | "extracti64x4" => {
            ev(1, 3, if nm.starts_with("extractf") { 0x1B } else { 0x3B }, nm.ends_with("x4"), Mr).i().src(Ek::H, 256).vl(4)
        }
        "insertf32x4" | "insertf64x2" | "inserti32x4" | "inserti64x2" => {
            ev(1, 3, if nm.starts_with("insertf") { 0x18 } else { 0x38 }, nm.ends_with("x2"), Rvm).i().src(Ek::X, 128).vl(6)
        }
        "insertf32x8" | "insertf64x4" | "inserti32x8" | "inserti64x4" => {
            ev(1, 3, if nm.starts_with("insertf") { 0x1A } else { 0x3A }, nm.ends_with("x4"), Rvm).i().src(Ek::H, 256).vl(4)
        }
        "shuff32x4" | "shuff64x2" | "shufi32x4" | "shufi64x2" => ev(1, 3, if nm.starts_with("shuff") { 0x23 } else { 0x43 }, nm.ends_with("x2"), Rvm).i().b().vl(6),
        "pcompressb" | "pcompressw" | "pcompressd" | "pcompressq" | "pexpandb" | "pexpandw" | "pexpandd" | "pexpandq" => {
            let (op, n) = match nm {
                "pcompressb" => (0x63, 1),
                "pcompressw" => (0x63, 2),
                "pcompressd" => (0x8B, 4),
                "pcompressq" => (0x8B, 8),
                "pexpandb" => (0x62, 1),
                "pexpandw" => (0x62, 2),
                "pexpandd" => (0x89, 4),
                _ => (0x89, 8),
            };
            ev(1, 2, op, n == 2 || n == 8, if nm.starts_with("pcompress") { Mr } else { Rm }).t1s(n)
        }
        "pmovm2b" | "pmovm2w" | "pmovm2d" | "pmovm2q" => {
            let w = matches!(nm, "pmovm2w" | "pmovm2q");
            Ev { reg_only: true, ..ev(2, 2, if matches!(nm, "pmovm2b" | "pmovm2w") { 0x28 } else { 0x38 }, w, Rm).src(Ek::K, 0).nomask() }
        }
        "pmovb2m" | "pmovw2m" | "pmovd2m" | "pmovq2m" => {
            let w = matches!(nm, "pmovw2m" | "pmovq2m");
            Ev { reg_only: true, ..ev(2, 2, if matches!(nm, "pmovb2m" | "pmovw2m") { 0x29 } else { 0x39 }, w, Rm).kd().nomask() }
        }
        "cvtdq2ps" => ev(0, 1, 0x5B, false, Rm).b(),
        "cvtps2dq" => ev(1, 1, 0x5B, false, Rm).b(),
        "cvttps2dq" => ev(2, 1, 0x5B, false, Rm).b(),
        "cvtqq2pd" => ev(2, 1, 0xE6, true, Rm).b(),
        "cvtpd2qq" => ev(1, 1, 0x7B, true, Rm).b(),
        "pshufd" => ev(1, 1, 0x70, false, Rm).i().b(),
        "pshufhw" => ev(2, 1, 0x70, false, Rm).i(),
        "pshuflw" => ev(3, 1, 0x70, false, Rm).i(),
        "permq" if imm_last => ev(1, 3, 0x00, true, Rm).i().b().vl(6),
        "palignr" => ev(1, 3, 0x0F, false, Rvm).i(),
        "pslldq" | "psrldq" if imm_last => ev(1, 1, 0x73, false, Vm(if nm == "pslldq" { 7 } else { 3 })).i().nomask(),
        _ => {
            // shifts by an immediate: 66 0F 71 / 72 / 73 (word, dword, qword) and /n
            let by_imm = |n: u8, w_op: Option<u8>, d: u8, q: u8| -> Option<Ev> {
                let (op, w, b) = match nm.as_bytes()[nm.len() - 1] {
                    b'w' => (w_op?, false, false),
                    b'd' => (d, false, true),
                    _ => (q, true, true),
                };
                let e = ev(1, 1, op, w, Vm(n)).i();
                Some(if b { e.b() } else { e })
            };
            let shift_imm = match &nm[..nm.len().saturating_sub(1)] {
                _ if !imm_last || ops.len() != 3 => None,
                "psll" => by_imm(6, Some(0x71), 0x72, 0x73),
                "psrl" => by_imm(2, Some(0x71), 0x72, 0x73),
                "psra" => by_imm(4, Some(0x71), 0x72, 0x72),
                "prol" => by_imm(1, None, 0x72, 0x72),
                "pror" => by_imm(0, None, 0x72, 0x72),
                _ => None,
            };
            if shift_imm.is_some() {
                return shift_imm;
            }
            return evex_int(nm);
        }
    };
    Some(e)
}

/// The EVEX integer instructions (66 prefix) not shaped like a data move.
fn evex_int(nm: &str) -> Option<Ev> {
    use Ef::*;
    // byte / word element operations (W ignored, encoded 0): 0F and 0F38
    let bw = |map: u8, op: u8| Some(ev(1, map, op, false, Rvm));
    let e = match nm {
        "paddb" => bw(1, 0xFC),
        "paddw" => bw(1, 0xFD),
        "paddsb" => bw(1, 0xEC),
        "paddsw" => bw(1, 0xED),
        "paddusb" => bw(1, 0xDC),
        "paddusw" => bw(1, 0xDD),
        "psubb" => bw(1, 0xF8),
        "psubw" => bw(1, 0xF9),
        "psubsb" => bw(1, 0xE8),
        "psubsw" => bw(1, 0xE9),
        "psubusb" => bw(1, 0xD8),
        "psubusw" => bw(1, 0xD9),
        "pmullw" => bw(1, 0xD5),
        "pmulhw" => bw(1, 0xE5),
        "pmulhuw" => bw(1, 0xE4),
        "pminub" => bw(1, 0xDA),
        "pminsw" => bw(1, 0xEA),
        "pmaxub" => bw(1, 0xDE),
        "pmaxsw" => bw(1, 0xEE),
        "pavgb" => bw(1, 0xE0),
        "pavgw" => bw(1, 0xE3),
        "packsswb" => bw(1, 0x63),
        "packuswb" => bw(1, 0x67),
        "punpcklbw" => bw(1, 0x60),
        "punpcklwd" => bw(1, 0x61),
        "punpckhbw" => bw(1, 0x68),
        "punpckhwd" => bw(1, 0x69),
        "pmaddwd" => bw(1, 0xF5),
        "psadbw" => bw(1, 0xF6).map(Ev::nomask),
        "pcmpeqb" => bw(1, 0x74).map(Ev::kd),
        "pcmpeqw" => bw(1, 0x75).map(Ev::kd),
        "pcmpgtb" => bw(1, 0x64).map(Ev::kd),
        "pcmpgtw" => bw(1, 0x65).map(Ev::kd),
        "pshufb" => bw(2, 0x00),
        "pmaddubsw" => bw(2, 0x04),
        "pmulhrsw" => bw(2, 0x0B),
        "pminsb" => bw(2, 0x38),
        "pminuw" => bw(2, 0x3A),
        "pmaxsb" => bw(2, 0x3C),
        "pmaxuw" => bw(2, 0x3E),
        "pabsb" => Some(ev(1, 2, 0x1C, false, Rm)),
        "pabsw" => Some(ev(1, 2, 0x1D, false, Rm)),
        "pabsd" => Some(ev(1, 2, 0x1E, false, Rm).b()),
        "pabsq" => Some(ev(1, 2, 0x1F, true, Rm).b()),
        // shifts by an xmm count / 128-bit memory
        "psllw" | "psrlw" | "psraw" | "pslld" | "psrld" | "psrad" | "psllq" | "psrlq" | "psraq" => {
            let op = match nm {
                "psllw" => 0xF1,
                "pslld" => 0xF2,
                "psllq" => 0xF3,
                "psrlw" => 0xD1,
                "psrld" => 0xD2,
                "psrlq" => 0xD3,
                "psraw" => 0xE1,
                _ => 0xE2,
            };
            Some(ev(1, 1, op, nm.ends_with('q'), Rvm).src(Ek::X, 128))
        }
        _ => None,
    };
    if e.is_some() {
        return e;
    }
    // element-size pairs chosen by W0 / W1: (map, opcode), broadcastable when the elements are
    // dwords and qwords
    let pairs: &[(&str, &str, u8, u8, bool)] = &[
        ("pandd", "pandq", 1, 0xDB, true),
        ("pandnd", "pandnq", 1, 0xDF, true),
        ("pord", "porq", 1, 0xEB, true),
        ("pxord", "pxorq", 1, 0xEF, true),
        ("pmulld", "pmullq", 2, 0x40, true),
        ("pminsd", "pminsq", 2, 0x39, true),
        ("pminud", "pminuq", 2, 0x3B, true),
        ("pmaxsd", "pmaxsq", 2, 0x3D, true),
        ("pmaxud", "pmaxuq", 2, 0x3F, true),
        ("psrlvd", "psrlvq", 2, 0x45, true),
        ("psravd", "psravq", 2, 0x46, true),
        ("psllvd", "psllvq", 2, 0x47, true),
        ("permd", "permq", 2, 0x36, true),
        ("permi2d", "permi2q", 2, 0x76, true),
        ("permt2d", "permt2q", 2, 0x7E, true),
        ("pblendmd", "pblendmq", 2, 0x64, true),
        ("ptestmd", "ptestmq", 2, 0x27, true),
        ("ptestnmd", "ptestnmq", 2, 0x27, true),
        ("pternlogd", "pternlogq", 3, 0x25, true),
        ("alignd", "alignq", 3, 0x03, true),
        ("pcmpd", "pcmpq", 3, 0x1F, true),
        ("pcmpud", "pcmpuq", 3, 0x1E, true),
        ("permb", "permw", 2, 0x8D, false),
        ("permi2b", "permi2w", 2, 0x75, false),
        ("permt2b", "permt2w", 2, 0x7D, false),
        ("pblendmb", "pblendmw", 2, 0x66, false),
        ("ptestmb", "ptestmw", 2, 0x26, false),
        ("ptestnmb", "ptestnmw", 2, 0x26, false),
        ("pcmpb", "pcmpw", 3, 0x3F, false),
        ("pcmpub", "pcmpuw", 3, 0x3E, false),
    ];
    if let Some(&(d, q, map, op, b)) = pairs.iter().find(|p| nm == p.0 || nm == p.1) {
        let mut e = ev(if d.starts_with("ptestnm") { 2 } else { 1 }, map, op, nm == q, Rvm);
        if b {
            e = e.b();
        }
        if map == 3 {
            e = e.i();
        }
        if d.starts_with("ptest") || d.starts_with("pcmp") {
            e = e.kd();
        }
        if d == "permd" {
            e = e.vl(6);
        }
        return Some(e);
    }
    // the rest of the W0 dword / W1 qword instructions without a pair
    let (map, op, w) = match nm {
        "paddd" => (1, 0xFE, false),
        "paddq" => (1, 0xD4, true),
        "psubd" => (1, 0xFA, false),
        "psubq" => (1, 0xFB, true),
        "punpckldq" => (1, 0x62, false),
        "punpcklqdq" => (1, 0x6C, true),
        "punpckhdq" => (1, 0x6A, false),
        "punpckhqdq" => (1, 0x6D, true),
        "pmuludq" => (1, 0xF4, true),
        "pmuldq" => (2, 0x28, true),
        "packssdw" => (1, 0x6B, false),
        "packusdw" => (2, 0x2B, false),
        "pcmpeqd" => (1, 0x76, false),
        "pcmpgtd" => (1, 0x66, false),
        "pcmpeqq" => (2, 0x29, true),
        "pcmpgtq" => (2, 0x37, true),
        _ => return None,
    };
    let e = ev(1, map, op, w, Rvm).b();
    Some(if nm.starts_with("pcmp") { e.kd() } else { e })
}

/// An EVEX-encoded instruction; Ok(false) when `nm` has no EVEX form for the operand shape.
fn evex_insn(ctx: &mut Ctx, mn: &str, nm: &str, ops: &[Op], mask: Mask) -> Result<bool, String> {
    // `vcmpltps`: the predicate in the mnemonic
    let (cmp, with_pred);
    let (nm, ops) = match cmp_pred(nm) {
        Some(p) => {
            cmp = format!("cmp{}", &nm[nm.len() - 2..]);
            with_pred = ops.iter().cloned().chain([Op::I(Value::Const(p as i128))]).collect::<Vec<_>>();
            (cmp.as_str(), &with_pred[..])
        }
        None => (nm, ops),
    };
    let Some(e) = evex_info(nm, ops) else { return Ok(false) };
    let nreg = if e.f == Ef::Rvm { 3 } else { 2 };
    if ops.len() != nreg + e.imm as usize {
        return Err(bad(mn));
    }
    let imm = match ops.last() {
        Some(Op::I(v)) if e.imm => imm_le(konst(v)?, 1)?,
        _ if e.imm => return Err(bad(mn)),
        _ => Vec::new(),
    };
    // (operand, kind) of modrm.reg, vvvv and modrm.rm
    let (reg, vvvv, rm) = match e.f {
        Ef::Rvm => (Some((&ops[0], e.rk)), Some((&ops[1], Ek::V)), (&ops[2], e.mk)),
        Ef::Rm => (Some((&ops[0], e.rk)), None, (&ops[1], e.mk)),
        Ef::Mr => (Some((&ops[1], e.rk)), None, (&ops[0], e.mk)),
        Ef::Vm(_) => (None, Some((&ops[0], Ek::V)), (&ops[1], e.mk)),
    };
    let slots = [reg, vvvv, Some(rm)];
    // the vector length: the vector registers of the instruction's length (or half of it)
    let mut bits = None;
    for (o, k) in slots.iter().flatten() {
        let b = match (o, k) {
            (Op::R(r), Ek::V) if r.vec => r.bits,
            (Op::R(r), Ek::H) if r.vec => r.bits * 2,
            _ => continue,
        };
        if bits.is_some_and(|x| x != b) {
            return Err(format!("operand size mismatch for `{}`", mn));
        }
        bits = Some(b);
    }
    let bits = match bits {
        Some(b) => b,
        None if e.vls.count_ones() == 1 => 128 << e.vls.trailing_zeros(),
        None => return Err(bad(mn)),
    };
    let vl = match bits {
        128 => 0,
        256 => 1,
        512 => 2,
        _ => return Err(bad(mn)),
    };
    if e.vls & (1 << vl) == 0 {
        return Err(format!("`{}` has no {}-bit form", mn, bits));
    }
    let fits = |o: &Op, k: Ek, rm: bool| match (o, k) {
        (Op::R(r), Ek::V) => r.vec && r.bits == bits,
        (Op::R(r), Ek::H) => r.vec && r.bits * 2 == bits,
        (Op::R(r), Ek::X) => r.vec && r.bits == 128,
        (Op::R(r), Ek::G32) => !r.vec && r.bits == 32,
        (Op::R(r), Ek::G64) => !r.vec && r.bits == 64,
        (Op::K(_), Ek::K) => true,
        (Op::M(_), _) => rm && !e.reg_only,
        _ => false,
    };
    if !slots.iter().enumerate().all(|(i, s)| s.is_none_or(|(o, k)| fits(o, k, i == 2))) || (e.mem_only && !matches!(rm.0, Op::M(_))) {
        return Err(bad(mn));
    }
    if mask.k != 0 && !e.mask {
        return Err(format!("`{}` does not take a write mask", mn));
    }
    if mask.z && matches!(ops[0], Op::M(_)) {
        return Err(format!("zeroing `{{z}}` cannot apply to the memory destination of `{}`", mn));
    }
    if mask.z && matches!(ops[0], Op::K(_)) {
        return Err(format!("zeroing `{{z}}` cannot apply to the opmask destination of `{}`", mn));
    }
    // a memory operand: its size, the broadcast bit and the compressed displacement's scale
    let (mut bcast, mut n) = (false, 1i128);
    if let Op::M(m) = rm.0 {
        let access = match (e.mb, rm.1) {
            (0, Ek::H) => bits / 2,
            (0, Ek::G32) => 32,
            (0, Ek::G64) => 64,
            (0, _) => bits,
            (b, _) => b,
        };
        let size = if m.bcst != 0 {
            let elem = e.bc as u16 * 8;
            if elem == 0 || m.bcst != bits / elem {
                return Err(format!("invalid broadcast `{{1to{}}}` for `{}`", m.bcst, mn));
            }
            bcast = true;
            elem
        } else {
            access
        };
        if m.size != 0 && m.size != size {
            return Err(format!("memory operand size mismatch for `{}`", mn));
        }
        n = if e.n != 0 { e.n as i128 } else { size as i128 / 8 };
    }
    let num = |s: Option<(&Op, Ek)>| match s {
        Some((Op::R(r), _)) => r.n,
        Some((Op::K(k), _)) => *k,
        _ => 0,
    };
    let regn = match e.f {
        Ef::Vm(x) => x,
        _ => num(reg),
    };
    gen_evex(ctx, &e, vl, regn, num(vvvv), rm.0, mask, bcast, n, &imm)?;
    Ok(true)
}

// ---------------------------------------------------------------- the encoder

#[derive(Default)]
pub struct X64 {}

fn is_branch(mn: &str) -> bool {
    matches!(mn, "jmp" | "call" | "loop" | "loope" | "loopne" | "loopz" | "loopnz" | "jrcxz" | "jecxz") || mn.strip_prefix('j').is_some_and(|c| cc_of(c).is_some())
}

fn dispatch(ctx: &mut Ctx, mn: &str, ops: &[Op], mask: Mask) -> Result<bool, String> {
    let evex = mask.k != 0 || ops.iter().any(|o| matches!(o, Op::M(m) if m.bcst != 0));
    if !evex && (int_insn(ctx, mn, ops)? || kmask_insn(ctx, mn, ops)?) {
        return Ok(true);
    }
    sse_insn(ctx, mn, ops, mask)
}

/// AT&T mnemonic spellings that are not `base + size suffix`.
fn att_alias(mn: &str) -> Option<&'static str> {
    Some(match mn {
        "cltq" => "cdqe",
        "cqto" => "cqo",
        "cltd" => "cdq",
        "cwtl" => "cwde",
        "cbtw" => "cbw",
        "cwtd" => "cwd",
        "movsl" => "movsd",
        "stosl" => "stosd",
        "lodsl" => "lodsd",
        "scasl" => "scasd",
        "cmpsl" => "cmpsd",
        "insl" => "insd",
        "outsl" => "outsd",
        "movslq" => "movsxd",
        "retq" => "ret",
        _ => return None,
    })
}

fn att_bits(c: char) -> Option<u16> {
    Some(match c {
        'b' => 8,
        'w' => 16,
        'l' => 32,
        'q' => 64,
        _ => return None,
    })
}

fn set_mem_size(ops: &mut [Op], bits: u16) {
    for o in ops {
        if let Op::M(m) = o {
            if m.size == 0 {
                m.size = bits;
            }
        }
    }
}

impl Encoder for X64 {
    fn instruction(&mut self, ctx: &mut Ctx, mnemonic: &str, ops: &[Tok]) -> Result<(), String> {
        let mn = mnemonic.to_ascii_lowercase();
        let mn = mn.as_str();
        let prefix = match mn {
            "lock" => Some(0xF0),
            "rep" | "repe" | "repz" | "xrelease" => Some(0xF3),
            "repne" | "repnz" | "xacquire" => Some(0xF2),
            "data16" => Some(0x66),
            "addr32" => Some(0x67),
            _ => None,
        };
        if let Some(p) = prefix {
            if PFX_START.with(|c| c.get()).is_none() {
                PFX_START.with(|c| c.set(Some(ctx.pos())));
            }
            ctx.emit_u8(p);
            let r = match ops.first() {
                None => Ok(()),
                Some(Tok::Ident(n)) => {
                    let n = n.clone();
                    self.instruction(ctx, &n, &ops[1..])
                }
                Some(_) => Err(format!("invalid instruction after `{}`", mn)),
            };
            PFX_START.with(|c| c.set(None));
            return r;
        }
        let att = ctx.att;
        let branch = is_branch(mn) || (att && mn.strip_suffix('q').is_some_and(is_branch));
        let mut parsed: Vec<Op> = Vec::new();
        let (mut mask, mut mask_at) = (Mask::default(), None);
        for (i, g) in split_commas(ops).into_iter().enumerate() {
            let (g, m, bcst) = decorators(g)?;
            let mut op = if att { parse_att(ctx, g, branch)? } else { parse_intel(ctx, g)? };
            if m.k != 0 {
                if mask_at.is_some() {
                    return Err("only the destination takes a write mask".to_string());
                }
                (mask, mask_at) = (m, Some(i));
            }
            if bcst != 0 {
                let Op::M(mm) = &mut op else { return Err("a broadcast `{1toN}` needs a memory operand".to_string()) };
                mm.bcst = bcst;
            }
            parsed.push(op);
        }
        let reversed = att && !matches!(mn, "enter" | "invlpga");
        if reversed {
            parsed.reverse();
        }
        if mask_at.is_some_and(|i| i != if reversed { parsed.len() - 1 } else { 0 }) {
            return Err("only the destination takes a write mask".to_string());
        }
        let first = dispatch(ctx, mn, &parsed, mask);
        if let Ok(true) = first {
            return Ok(());
        }
        if mask.k == 0 && vm_insn(ctx, mn, &parsed)? {
            return Ok(());
        }
        if att {
            if let Some(a) = att_alias(mn) {
                if dispatch(ctx, a, &parsed, mask)? {
                    return Ok(());
                }
            }
            // movzbl / movzwq / movsbw ...: movz / movs + source + destination size
            if mn.len() == 6 && (mn.starts_with("movz") || mn.starts_with("movs")) {
                let c: Vec<char> = mn.chars().collect();
                if let (Some(sb), Some(_)) = (att_bits(c[4]), att_bits(c[5])) {
                    set_mem_size(&mut parsed, sb);
                    let base = if mn.starts_with("movz") { "movzx" } else { "movsx" };
                    if dispatch(ctx, base, &parsed, mask)? {
                        return Ok(());
                    }
                }
            }
            if let Some(last) = mn.chars().last() {
                if let Some(bits) = att_bits(last) {
                    let base = &mn[..mn.len() - 1];
                    set_mem_size(&mut parsed, bits);
                    if let Ok(true) = dispatch(ctx, base, &parsed, mask) {
                        return Ok(());
                    }
                }
            }
        }
        first?;
        Err(format!("unsupported instruction `{}`", mnemonic))
    }
    fn directive(&mut self, ctx: &mut Ctx, name: &str, _args: &[Tok]) -> Result<bool, String> {
        match name {
            ".intel_syntax" => ctx.att = false,
            ".att_syntax" => ctx.att = true,
            ".code64" => {}
            _ => return Ok(false),
        }
        Ok(true)
    }
    fn code_fill(&self, n: usize) -> Vec<u8> {
        vec![0x90; n]
    }
}

#[cfg(test)]
mod tests {
    use super::super::{assemble, Format, Kind, Piece, TargetArch};

    #[test]
    fn kernel_and_fma4_encodings() {
        let assemble_insn = |insn: &str, att| {
            assemble(TargetArch::X64, Format::Elf, Kind::Global, &[Piece::Text(insn.into())], &[], att)
        };
        // Intel SDM vol. 2 and AMD APM vol. 6 (FMA4). `clang` writes the same bytes.
        let cases: &[(&str, &str, &[u8])] = &[
            ("monitor", "monitor", &[0x0F, 0x01, 0xC8]),
            ("mwait", "mwait", &[0x0F, 0x01, 0xC9]),
            ("outsb", "outsb", &[0x6E]),
            ("rep outsb", "rep outsb", &[0xF3, 0x6E]),
            ("outsw", "outsw", &[0x66, 0x6F]),
            ("outsd", "outsl", &[0x6F]),
            ("insb", "insb", &[0x6C]),
            ("insw", "insw", &[0x66, 0x6D]),
            ("insd", "insl", &[0x6D]),
            ("mov rax, dr6", "movq %db6, %rax", &[0x0F, 0x21, 0xF0]),
            ("mov dr6, rax", "mov %rax, %dr6", &[0x0F, 0x23, 0xF0]),
            ("mov dr7, r9", "movq %r9, %dr7", &[0x41, 0x0F, 0x23, 0xF9]),
            ("mov r15, dr0", "mov %dr0, %r15", &[0x41, 0x0F, 0x21, 0xC7]),
            ("mov dr3, rcx", "mov %rcx, %dr3", &[0x0F, 0x23, 0xD9]),
            ("rdrand ax", "rdrand %ax", &[0x66, 0x0F, 0xC7, 0xF0]),
            ("rdrand eax", "rdrand %eax", &[0x0F, 0xC7, 0xF0]),
            ("rdrand r10", "rdrand %r10", &[0x49, 0x0F, 0xC7, 0xF2]),
            ("rdseed r9d", "rdseed %r9d", &[0x41, 0x0F, 0xC7, 0xF9]),
            ("rdseed rax", "rdseed %rax", &[0x48, 0x0F, 0xC7, 0xF8]),
            ("vfmaddsd xmm0, xmm0, xmm1, xmm2", "vfmaddsd %xmm2, %xmm1, %xmm0, %xmm0", &[0xC4, 0xE3, 0xF9, 0x6B, 0xC2, 0x10]),
            ("vfmaddss xmm0, xmm0, xmm1, xmm2", "vfmaddss %xmm2, %xmm1, %xmm0, %xmm0", &[0xC4, 0xE3, 0xF9, 0x6A, 0xC2, 0x10]),
            ("vfmaddsd xmm8, xmm9, xmm10, xmm11", "vfmaddsd %xmm11, %xmm10, %xmm9, %xmm8", &[0xC4, 0x43, 0xB1, 0x6B, 0xC3, 0xA0]),
            ("vfmaddss xmm15, xmm1, xmm12, xmm3", "vfmaddss %xmm3, %xmm12, %xmm1, %xmm15", &[0xC4, 0x63, 0xF1, 0x6A, 0xFB, 0xC0]),
            ("vfmaddsd xmm1, xmm2, qword ptr [r12 + 8], xmm3", "vfmaddsd %xmm3, 8(%r12), %xmm2, %xmm1",
                &[0xC4, 0xC3, 0x69, 0x6B, 0x4C, 0x24, 0x08, 0x30]),
            ("vfmaddsd xmm1, xmm2, xmm3, qword ptr [r12 + 8]", "vfmaddsd 8(%r12), %xmm3, %xmm2, %xmm1",
                &[0xC4, 0xC3, 0xE9, 0x6B, 0x4C, 0x24, 0x08, 0x30]),
            ("vfmaddss xmm1, xmm2, dword ptr [rax], xmm3", "vfmaddss %xmm3, (%rax), %xmm2, %xmm1",
                &[0xC4, 0xE3, 0x69, 0x6A, 0x08, 0x30]),
            ("vfmaddss xmm1, xmm2, xmm3, dword ptr [rip + 16]", "vfmaddss 16(%rip), %xmm3, %xmm2, %xmm1",
                &[0xC4, 0xE3, 0xE9, 0x6A, 0x0D, 0x10, 0, 0, 0, 0x30]),
        ];
        for &(intel, att, bytes) in cases {
            for (source, att_syntax) in [(intel, false), (att, true)] {
                let out = assemble_insn(source, att_syntax).unwrap_or_else(|e| panic!("{source}: {e}"));
                assert_eq!(out.sections[0].bytes, bytes, "{source}");
            }
        }
        for source in [
            "mov dr8, rax", "mov dr6, eax", "mov dr6, [rax]", "mov dr6, dr7", "monitor rax",
            "vfmaddsd xmm0, xmm1, xmm2", "vfmaddsd xmm0, xmm1, [rax], [rcx]", "vfmaddsd xmm0, xmm1, dword ptr [rax], xmm2",
            "vfmaddss xmm0, xmm1, xmm16, xmm2", "vfmaddsd ymm0, ymm1, ymm2, ymm3",
        ] {
            assert!(assemble_insn(source, false).is_err(), "accepted {source}");
        }
    }

    #[test]
    fn vmx_and_svm_encodings() {
        let assemble_insn = |insn: &str, att| {
            assemble(TargetArch::X64, Format::Elf, Kind::Global, &[Piece::Text(insn.into())], &[], att)
        };
        // Intel SDM vol. 3C, VMX Instruction Reference, and AMD APM vol. 3, appendix A.
        let cases: &[(&str, &str, &[u8])] = &[
            ("vmxon qword ptr [r12 + 8]", "vmxon 8(%r12)", &[0xF3, 0x41, 0x0F, 0xC7, 0x74, 0x24, 0x08]),
            ("vmclear [r13]", "vmclear (%r13)", &[0x66, 0x41, 0x0F, 0xC7, 0x75, 0x00]),
            ("vmptrld [rax]", "vmptrld (%rax)", &[0x0F, 0xC7, 0x30]),
            ("vmxoff", "vmxoff", &[0x0F, 0x01, 0xC4]),
            ("vmlaunch", "vmlaunch", &[0x0F, 0x01, 0xC2]),
            ("vmresume", "vmresume", &[0x0F, 0x01, 0xC3]),
            ("vmread rax, rcx", "vmreadq %rcx, %rax", &[0x0F, 0x78, 0xC8]),
            ("vmread r9, rdx", "vmread %rdx, %r9", &[0x41, 0x0F, 0x78, 0xD1]),
            ("vmread [rsp + 16], r10", "vmreadq %r10, 16(%rsp)", &[0x44, 0x0F, 0x78, 0x54, 0x24, 0x10]),
            ("vmwrite rax, rsp", "vmwrite %rsp, %rax", &[0x0F, 0x79, 0xC4]),
            ("vmwrite r10, rdx", "vmwriteq %rdx, %r10", &[0x44, 0x0F, 0x79, 0xD2]),
            ("vmwrite rcx, [r12 + 8]", "vmwrite 8(%r12), %rcx", &[0x41, 0x0F, 0x79, 0x4C, 0x24, 0x08]),
            ("invept r9, xmmword ptr [r12 + r10*4 + 16]", "invept 16(%r12,%r10,4), %r9",
                &[0x66, 0x47, 0x0F, 0x38, 0x80, 0x4C, 0x94, 0x10]),
            ("invvpid rcx, [rsi]", "invvpid (%rsi), %rcx", &[0x66, 0x0F, 0x38, 0x81, 0x0E]),
            ("vmrun", "vmrun", &[0x0F, 0x01, 0xD8]),
            ("vmrun rax", "vmrun %rax", &[0x0F, 0x01, 0xD8]),
            ("vmrun [rax]", "vmrun (%rax)", &[0x0F, 0x01, 0xD8]),
            ("vmload", "vmload", &[0x0F, 0x01, 0xDA]),
            ("vmload rax", "vmload %rax", &[0x0F, 0x01, 0xDA]),
            ("vmload [rax]", "vmload (%rax)", &[0x0F, 0x01, 0xDA]),
            ("vmsave", "vmsave", &[0x0F, 0x01, 0xDB]),
            ("vmsave rax", "vmsave %rax", &[0x0F, 0x01, 0xDB]),
            ("vmsave [rax]", "vmsave (%rax)", &[0x0F, 0x01, 0xDB]),
            ("stgi", "stgi", &[0x0F, 0x01, 0xDC]),
            ("clgi", "clgi", &[0x0F, 0x01, 0xDD]),
            ("invlpga", "invlpga", &[0x0F, 0x01, 0xDF]),
            ("invlpga rax, ecx", "invlpga %rax, %ecx", &[0x0F, 0x01, 0xDF]),
        ];
        for &(intel, att, bytes) in cases {
            for (source, att_syntax) in [(intel, false), (att, true)] {
                let out = assemble_insn(source, att_syntax).unwrap_or_else(|e| panic!("{source}: {e}"));
                assert_eq!(out.sections[0].bytes, bytes, "{source}");
            }
        }
        for source in [
            "vmxon rax", "vmclear dword ptr [rax]", "vmread rax, [rdx]", "vmread rax, edx",
            "vmwrite [rax], rdx", "vmwrite rdx, xmm0", "invept rax, rdx", "invvpid rax, qword ptr [rdx]",
            "vmrun rcx", "vmload [rax + 8]", "vmsave fs:[rax]", "invlpga rax, rcx",
        ] {
            assert!(assemble_insn(source, false).is_err(), "accepted {source}");
        }
        for source in ["vmreadl %rax, %rcx", "vmwritew %rax, %rcx", "invlpga %ecx, %rax", "vmrunq"] {
            assert!(assemble_insn(source, true).is_err(), "accepted {source}");
        }
    }
}


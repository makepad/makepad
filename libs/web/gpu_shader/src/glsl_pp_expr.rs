#![forbid(unsafe_code)]

//! GLSL preprocessor `#if` / `#elif` constant integer expression parser and evaluator.

use std::collections::HashMap;
use std::rc::Rc;

use makepad_web_types::GpuError;

use crate::glsl_pp_macro::{Expander, MacroDef};
use crate::glsl_pp_tok::{PpKind, PpTok};

const MAX_PP_EXPR_DEPTH: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
enum ExprTok {
    Int(i64),
    /// An identifier no macro replaced: an error where the expression is evaluated.
    Undef,
    LParen, RParen, Bang, Tilde, Plus, Minus, Star, Slash, Percent,
    Shl, Shr, Lt, Le, Gt, Ge, Eq, Ne, BitAnd, BitXor, BitOr, And, Or, QMark, Colon,
}

/// Evaluates the controlling expression of `#if` / `#elif` / `#line`: `defined` is resolved
/// first, then macros expand, and an identifier left over is an error once it is evaluated.
pub(super) fn eval_pp_expr(toks: &[PpTok], exp: &mut Expander<'_>, line_no: u32) -> Result<i64, GpuError> {
    let mut vals = eval_pp_exprs(toks, exp, line_no)?;
    if vals.len() != 1 {
        return Err(GpuError::ShaderCompile(format!("line {line_no}: unexpected trailing tokens in #if expression")));
    }
    Ok(vals.remove(0))
}

/// As `eval_pp_expr`, for a line holding one or more expressions side by side (`#line 1 2`).
pub(super) fn eval_pp_exprs(toks: &[PpTok], exp: &mut Expander<'_>, line_no: u32) -> Result<Vec<i64>, GpuError> {
    let resolved = resolve_defined_ops(toks, exp.macros, line_no)?;
    let expanded = exp.expand(resolved, true, 0)?;
    let toks = lex_pp_expr(&expanded, line_no)?;
    if toks.is_empty() {
        return Err(GpuError::ShaderCompile(format!("line {line_no}: missing preprocessor expression")));
    }
    let mut p = PpParser { toks: &toks, pos: 0, line_no, depth: 0 };
    let mut vals = Vec::new();
    while p.pos != p.toks.len() {
        vals.push(p.parse_ternary(true)?);
    }
    Ok(vals)
}

fn resolve_defined_ops(toks: &[PpTok], macros: &HashMap<Rc<str>, MacroDef>, line_no: u32) -> Result<Vec<PpTok>, GpuError> {
    let bad = || GpuError::ShaderCompile(format!("line {line_no}: expected identifier after 'defined'"));
    let mut out = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        i += 1;
        if !(t.is_ident() && &*t.text == "defined") {
            out.push(t.clone());
            continue;
        }
        let paren = toks.get(i).is_some_and(|p| p.is_punct("("));
        if paren {
            i += 1;
        }
        let name = toks.get(i).filter(|n| n.is_ident()).ok_or_else(bad)?;
        i += 1;
        if paren {
            if !toks.get(i).is_some_and(|p| p.is_punct(")")) {
                return Err(GpuError::ShaderCompile(format!("line {line_no}: expected ')' in defined({})", name.text)));
            }
            i += 1;
        }
        let known = macros.contains_key(&name.text) || matches!(&*name.text, "__LINE__" | "__FILE__");
        out.push(PpTok::new(PpKind::Number, if known { "1" } else { "0" }, t.line, true));
    }
    Ok(out)
}

fn lex_pp_expr(toks: &[PpTok], line_no: u32) -> Result<Vec<ExprTok>, GpuError> {
    let bad = |text: &str| GpuError::ShaderCompile(format!("line {line_no}: invalid token '{text}' in preprocessor expression"));
    let mut out = Vec::with_capacity(toks.len());
    for t in toks {
        out.push(match t.kind {
            PpKind::Ident => ExprTok::Undef,
            PpKind::Number => {
                let digits = t.text.trim_end_matches(['u', 'U']);
                let v = if let Some(hex) = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")) {
                    i64::from_str_radix(hex, 16)
                } else if digits.len() > 1 && digits.starts_with('0') {
                    i64::from_str_radix(&digits[1..], 8)
                } else {
                    digits.parse::<i64>()
                };
                ExprTok::Int(v.map_err(|_| bad(&t.text))?)
            }
            PpKind::Other => return Err(bad(&t.text)),
            PpKind::Punct => match &*t.text {
                "(" => ExprTok::LParen, ")" => ExprTok::RParen, "!" => ExprTok::Bang, "~" => ExprTok::Tilde,
                "+" => ExprTok::Plus, "-" => ExprTok::Minus, "*" => ExprTok::Star, "/" => ExprTok::Slash,
                "%" => ExprTok::Percent, "<<" => ExprTok::Shl, ">>" => ExprTok::Shr, "<" => ExprTok::Lt,
                "<=" => ExprTok::Le, ">" => ExprTok::Gt, ">=" => ExprTok::Ge, "==" => ExprTok::Eq,
                "!=" => ExprTok::Ne, "&" => ExprTok::BitAnd, "^" => ExprTok::BitXor, "|" => ExprTok::BitOr,
                "&&" => ExprTok::And, "||" => ExprTok::Or, "?" => ExprTok::QMark, ":" => ExprTok::Colon,
                other => return Err(bad(other)),
            },
        });
    }
    Ok(out)
}

struct PpParser<'a> {
    toks: &'a [ExprTok],
    pos: usize,
    line_no: u32,
    depth: usize,
}

impl<'a> PpParser<'a> {
    fn enter(&mut self) -> Result<(), GpuError> {
        self.depth += 1;
        if self.depth > MAX_PP_EXPR_DEPTH {
            return Err(GpuError::ShaderCompile(format!(
                "line {}: #if expression nesting exceeds {MAX_PP_EXPR_DEPTH}",
                self.line_no
            )));
        }
        Ok(())
    }
    fn leave(&mut self) { self.depth -= 1; }
    fn peek(&self) -> Option<&ExprTok> { self.toks.get(self.pos) }
    fn eat(&mut self, t: &ExprTok) -> bool {
        if self.peek() == Some(t) { self.pos += 1; true } else { false }
    }
    fn parse_ternary(&mut self, eval: bool) -> Result<i64, GpuError> {
        let c = self.parse_or(eval)?;
        if self.eat(&ExprTok::QMark) {
            self.enter()?;
            let t = self.parse_ternary(eval && c != 0);
            if t.is_ok() && !self.eat(&ExprTok::Colon) {
                self.leave();
                return Err(GpuError::ShaderCompile(format!("line {}: expected ':' in #if ternary", self.line_no)));
            }
            let f = t.and_then(|tv| Ok((tv, self.parse_ternary(eval && c == 0)?)));
            self.leave();
            let (tv, fv) = f?;
            Ok(if c != 0 { tv } else { fv })
        } else {
            Ok(c)
        }
    }
    fn parse_or(&mut self, eval: bool) -> Result<i64, GpuError> {
        let mut v = self.parse_and(eval)?;
        while self.eat(&ExprTok::Or) {
            let r = self.parse_and(eval && v == 0)?;
            v = i64::from(v != 0 || r != 0);
        }
        Ok(v)
    }
    fn parse_and(&mut self, eval: bool) -> Result<i64, GpuError> {
        let mut v = self.parse_bitor(eval)?;
        while self.eat(&ExprTok::And) {
            let r = self.parse_bitor(eval && v != 0)?;
            v = i64::from(v != 0 && r != 0);
        }
        Ok(v)
    }
    fn parse_bitor(&mut self, eval: bool) -> Result<i64, GpuError> {
        let mut v = self.parse_bitxor(eval)?;
        while self.eat(&ExprTok::BitOr) { v |= self.parse_bitxor(eval)?; }
        Ok(v)
    }
    fn parse_bitxor(&mut self, eval: bool) -> Result<i64, GpuError> {
        let mut v = self.parse_bitand(eval)?;
        while self.eat(&ExprTok::BitXor) { v ^= self.parse_bitand(eval)?; }
        Ok(v)
    }
    fn parse_bitand(&mut self, eval: bool) -> Result<i64, GpuError> {
        let mut v = self.parse_eq(eval)?;
        while self.eat(&ExprTok::BitAnd) { v &= self.parse_eq(eval)?; }
        Ok(v)
    }
    fn parse_eq(&mut self, eval: bool) -> Result<i64, GpuError> {
        let mut v = self.parse_rel(eval)?;
        loop {
            if self.eat(&ExprTok::Eq) { v = i64::from(v == self.parse_rel(eval)?); }
            else if self.eat(&ExprTok::Ne) { v = i64::from(v != self.parse_rel(eval)?); }
            else { break; }
        }
        Ok(v)
    }
    fn parse_rel(&mut self, eval: bool) -> Result<i64, GpuError> {
        let mut v = self.parse_shift(eval)?;
        loop {
            if self.eat(&ExprTok::Lt) { v = i64::from(v < self.parse_shift(eval)?); }
            else if self.eat(&ExprTok::Le) { v = i64::from(v <= self.parse_shift(eval)?); }
            else if self.eat(&ExprTok::Gt) { v = i64::from(v > self.parse_shift(eval)?); }
            else if self.eat(&ExprTok::Ge) { v = i64::from(v >= self.parse_shift(eval)?); }
            else { break; }
        }
        Ok(v)
    }
    fn parse_shift(&mut self, eval: bool) -> Result<i64, GpuError> {
        let mut v = self.parse_add(eval)?;
        loop {
            if self.eat(&ExprTok::Shl) { v = v.wrapping_shl(self.parse_add(eval)? as u32); }
            else if self.eat(&ExprTok::Shr) { v = v.wrapping_shr(self.parse_add(eval)? as u32); }
            else { break; }
        }
        Ok(v)
    }
    fn parse_add(&mut self, eval: bool) -> Result<i64, GpuError> {
        let mut v = self.parse_mul(eval)?;
        loop {
            if self.eat(&ExprTok::Plus) { v = v.wrapping_add(self.parse_mul(eval)?); }
            else if self.eat(&ExprTok::Minus) { v = v.wrapping_sub(self.parse_mul(eval)?); }
            else { break; }
        }
        Ok(v)
    }
    fn parse_mul(&mut self, eval: bool) -> Result<i64, GpuError> {
        let mut v = self.parse_unary(eval)?;
        loop {
            if self.eat(&ExprTok::Star) { v = v.wrapping_mul(self.parse_unary(eval)?); }
            else if self.eat(&ExprTok::Slash) {
                let d = self.parse_unary(eval)?;
                if d == 0 {
                    if eval { return Err(GpuError::ShaderCompile(format!("line {}: division by zero in #if", self.line_no))); }
                    v = 0;
                } else {
                    v = v.wrapping_div(d);
                }
            } else if self.eat(&ExprTok::Percent) {
                let d = self.parse_unary(eval)?;
                if d == 0 {
                    if eval { return Err(GpuError::ShaderCompile(format!("line {}: modulo by zero in #if", self.line_no))); }
                    v = 0;
                } else {
                    v = v.wrapping_rem(d);
                }
            } else { break; }
        }
        Ok(v)
    }
    fn parse_unary(&mut self, eval: bool) -> Result<i64, GpuError> {
        if self.eat(&ExprTok::Plus) {
            self.enter()?; let r = self.parse_unary(eval); self.leave(); return r;
        }
        if self.eat(&ExprTok::Minus) {
            self.enter()?; let r = self.parse_unary(eval).map(|v| v.wrapping_neg()); self.leave(); return r;
        }
        if self.eat(&ExprTok::Bang) {
            self.enter()?; let r = self.parse_unary(eval).map(|v| i64::from(v == 0)); self.leave(); return r;
        }
        if self.eat(&ExprTok::Tilde) {
            self.enter()?; let r = self.parse_unary(eval).map(|v| !v); self.leave(); return r;
        }
        match self.peek().cloned() {
            Some(ExprTok::Int(v)) => { self.pos += 1; Ok(v) }
            Some(ExprTok::Undef) if eval => Err(GpuError::ShaderCompile(format!("line {}: undefined identifier in preprocessor expression", self.line_no))),
            Some(ExprTok::Undef) => { self.pos += 1; Ok(0) }
            Some(ExprTok::LParen) => {
                self.pos += 1;
                self.enter()?;
                let r = self.parse_ternary(eval);
                self.leave();
                let v = r?;
                if !self.eat(&ExprTok::RParen) { return Err(GpuError::ShaderCompile(format!("line {}: expected ')' in #if", self.line_no))); }
                Ok(v)
            }
            _ => Err(GpuError::ShaderCompile(format!("line {}: invalid token in #if expression", self.line_no))),
        }
    }
}

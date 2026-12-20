#![forbid(unsafe_code)]

//! Macro table and expansion for the GLSL ES preprocessor: object-like and function-like
//! macros, `##` pasting, `__LINE__` / `__FILE__`, with byte and wall-clock budgets so a macro
//! bomb fails cleanly.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::time::Instant;

use makepad_web_types::GpuError;

use crate::glsl_pp_tok::{is_ident_start, PpKind, PpTok};

const MAX_ARG_NESTING: usize = 128;

#[derive(Clone, Debug)]
pub(super) struct MacroDef {
    pub(super) params: Option<Vec<Rc<str>>>,
    pub(super) body: Vec<PpTok>,
    /// Set by the implementation (`GL_ES`, `__VERSION__`, extension names): a shader cannot
    /// redefine or undefine it.
    pub(super) predefined: bool,
}

impl MacroDef {
    pub(super) fn object(value: &str) -> Self {
        Self { params: None, body: vec![PpTok::new(PpKind::Number, value, 0, true)], predefined: true }
    }

    /// The C rule for a legal redefinition: same parameters, same tokens, same spacing.
    pub(super) fn same_as(&self, other: &MacroDef) -> bool {
        self.params == other.params
            && self.body.len() == other.body.len()
            && self.body.iter().zip(&other.body).enumerate().all(|(i, (a, b))| a.text == b.text && (i == 0 || a.ws == b.ws))
    }
}

pub(super) struct Expander<'a> {
    pub(super) macros: &'a HashMap<Rc<str>, MacroDef>,
    pub(super) budget: &'a mut usize,
    pub(super) started: Instant,
    pub(super) max_ms: u64,
    /// Added to a token's physical line for `__LINE__` (set by `#line`).
    pub(super) line_delta: i64,
    pub(super) file: i64,
    pub(super) steps: usize,
}

enum Item {
    Tok(PpTok),
    /// The tokens of this macro's expansion end here: it may expand again.
    End(Rc<str>),
}

fn err(msg: impl Into<String>) -> GpuError {
    GpuError::ShaderCompile(msg.into())
}

impl Expander<'_> {
    fn charge(&mut self, toks: &[PpTok]) -> Result<(), GpuError> {
        let bytes: usize = toks.iter().map(|t| t.text.len() + 1).sum();
        if bytes > *self.budget {
            return Err(err("GLSL macro expansion exceeded maximum byte limit (possible macro bomb)"));
        }
        *self.budget -= bytes;
        Ok(())
    }

    fn tick(&mut self) -> Result<(), GpuError> {
        self.steps += 1;
        if self.steps & 255 == 0 && self.started.elapsed().as_millis() as u64 > self.max_ms {
            return Err(err("GLSL preprocess wall-clock limit exceeded"));
        }
        Ok(())
    }

    /// Expands every macro in `input`. `whole`: the tokens are a complete text run, so a
    /// function-like macro call left open at their end is an error; an argument's own tokens
    /// leave such a name alone.
    pub(super) fn expand(&mut self, input: Vec<PpTok>, whole: bool, depth: usize) -> Result<Vec<PpTok>, GpuError> {
        if depth > MAX_ARG_NESTING {
            return Err(err(format!("macro argument nesting exceeds limit ({MAX_ARG_NESTING})")));
        }
        let mut out = Vec::with_capacity(input.len());
        let mut q: VecDeque<Item> = input.into_iter().map(Item::Tok).collect();
        let mut active: Vec<Rc<str>> = Vec::new();
        let release = |active: &mut Vec<Rc<str>>, name: &Rc<str>| {
            if let Some(pos) = active.iter().rposition(|a| a == name) {
                active.remove(pos);
            }
        };
        while let Some(item) = q.pop_front() {
            self.tick()?;
            let mut t = match item {
                Item::End(name) => {
                    release(&mut active, &name);
                    continue;
                }
                Item::Tok(t) => t,
            };
            if !t.is_ident() || t.noexp {
                out.push(t);
                continue;
            }
            match &*t.text {
                "__LINE__" => {
                    out.push(PpTok::new(PpKind::Number, &(i64::from(t.line) + self.line_delta).to_string(), t.line, t.ws));
                    continue;
                }
                "__FILE__" => {
                    out.push(PpTok::new(PpKind::Number, &self.file.to_string(), t.line, t.ws));
                    continue;
                }
                _ => {}
            }
            let macros = self.macros;
            let Some(def) = macros.get(&t.text) else {
                out.push(t);
                continue;
            };
            if active.contains(&t.text) {
                t.noexp = true;
                out.push(t);
                continue;
            }
            let Some(params) = &def.params else {
                let body: Vec<PpTok> = def.body.iter().enumerate().map(|(i, b)| PpTok { line: t.line, ws: if i == 0 { t.ws } else { b.ws }, ..b.clone() }).collect();
                self.charge(&body)?;
                q.push_front(Item::End(t.text.clone()));
                for b in body.into_iter().rev() {
                    q.push_front(Item::Tok(b));
                }
                active.push(t.text);
                continue;
            };
            let ends = q.iter().take_while(|i| matches!(i, Item::End(_))).count();
            if !matches!(q.get(ends), Some(Item::Tok(p)) if p.is_punct("(")) {
                out.push(t);
                continue;
            }
            for _ in 0..=ends {
                if let Some(Item::End(name)) = q.pop_front() {
                    release(&mut active, &name);
                }
            }
            let mut args: Vec<Vec<PpTok>> = Vec::new();
            let mut cur: Vec<PpTok> = Vec::new();
            let mut nesting = 1usize;
            let close_line = loop {
                self.tick()?;
                let Some(item) = q.pop_front() else {
                    if whole {
                        return Err(err(format!("line {}: unterminated call of macro '{}'", t.line, t.text)));
                    }
                    // Not a call after all: the name stands as written and what followed it
                    // is scanned again as ordinary tokens.
                    out.push(t.clone());
                    let mut rest = vec![PpTok::new(PpKind::Punct, "(", t.line, false)];
                    for (k, a) in args.iter().chain(std::iter::once(&cur)).enumerate() {
                        if k > 0 {
                            rest.push(PpTok::new(PpKind::Punct, ",", t.line, false));
                        }
                        rest.extend(a.iter().cloned());
                    }
                    q.extend(rest.into_iter().map(Item::Tok));
                    break None;
                };
                let mut a = match item {
                    Item::End(name) => {
                        release(&mut active, &name);
                        continue;
                    }
                    Item::Tok(a) => a,
                };
                if a.is_punct("(") {
                    nesting += 1;
                } else if a.is_punct(")") {
                    nesting -= 1;
                    if nesting == 0 {
                        args.push(std::mem::take(&mut cur));
                        break Some(a.line);
                    }
                } else if a.is_punct(",") && nesting == 1 {
                    args.push(std::mem::take(&mut cur));
                    continue;
                } else if a.is_ident() && active.contains(&a.text) {
                    a.noexp = true;
                }
                cur.push(a);
            };
            let Some(close_line) = close_line else { continue };
            if params.is_empty() && args.len() == 1 && args[0].is_empty() {
                args.clear();
            }
            if args.len() != params.len() {
                return Err(err(format!("line {}: macro '{}' expects {} args, got {}", t.line, t.text, params.len(), args.len())));
            }
            let body = self.substitute(def, params, &args, close_line, t.ws, depth)?;
            self.charge(&body)?;
            q.push_front(Item::End(t.text.clone()));
            for b in body.into_iter().rev() {
                q.push_front(Item::Tok(b));
            }
            active.push(t.text);
        }
        Ok(out)
    }

    fn substitute(&mut self, def: &MacroDef, params: &[Rc<str>], args: &[Vec<PpTok>], line: u32, ws: bool, depth: usize) -> Result<Vec<PpTok>, GpuError> {
        let mut expanded: Vec<Option<Vec<PpTok>>> = vec![None; args.len()];
        let mut out: Vec<PpTok> = Vec::with_capacity(def.body.len());
        let pastes = |i: usize| def.body.get(i).is_some_and(|b| b.is_punct("##"));
        for (i, b) in def.body.iter().enumerate() {
            let first = out.len();
            match params.iter().position(|p| b.is_ident() && *p == b.text) {
                Some(pos) if pastes(i + 1) || (i > 0 && pastes(i - 1)) => out.extend(args[pos].iter().cloned()),
                Some(pos) => {
                    if expanded[pos].is_none() {
                        expanded[pos] = Some(self.expand(args[pos].clone(), false, depth + 1)?);
                    }
                    out.extend(expanded[pos].iter().flatten().cloned());
                }
                None => out.push(PpTok { line, ..b.clone() }),
            }
            if let Some(t) = out.get_mut(first) {
                t.ws = if i == 0 { ws } else { b.ws };
            }
        }
        if !out.iter().any(|t| t.is_punct("##")) {
            return Ok(out);
        }
        let mut pasted: Vec<PpTok> = Vec::with_capacity(out.len());
        let mut it = out.into_iter();
        while let Some(t) = it.next() {
            if !t.is_punct("##") {
                pasted.push(t);
                continue;
            }
            let (Some(left), Some(right)) = (pasted.pop(), it.next()) else {
                return Err(err("'##' cannot appear at either end of a macro expansion"));
            };
            let text = format!("{}{}", left.text, right.text);
            let kind = match text.as_bytes()[0] {
                b if is_ident_start(b) => PpKind::Ident,
                b if b.is_ascii_digit() || b == b'.' => PpKind::Number,
                _ => PpKind::Punct,
            };
            pasted.push(PpTok::new(kind, &text, left.line, left.ws));
        }
        Ok(pasted)
    }
}

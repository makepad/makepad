//! Recursive-descent statements and a precedence-climbing expression parser,
//! with automatic semicolon insertion (ECMA-262 §12.10) and strict-mode
//! directives.
//!
//! Each function is checked in its own lexical context. A cold function
//! leaves only its header, free names and child spans in the parent.

use crate::ast::*;
use crate::atom::{Atom, AtomTable};
use crate::bytecode::{DirectEvalSite, FuncKind};
use crate::lazy::{LazyParse, LC_ALLOW_SUPER_CALL, LC_CLASS_INITIALIZER, LC_IN_FUNCTION, LC_SELF_BINDING};
use crate::fast_hash::FastHashSet;
use crate::lexer::Lexer;
use crate::token::{Kw, ParseError, Tok, Token, P};
use crate::value::number_to_string;
use std::rc::Rc;

type PResult<T> = Result<T, ParseError>;

/// Nesting depth of statements and expressions the parser accepts; deeper
/// source is a SyntaxError instead of a native stack overflow.
const MAX_NESTING: u32 = 300;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
    /// Retain this function and all its descendants.
    #[default]
    Eager,
    /// Retain this function, but allow skimming its children.
    Full,
    /// Check the entire subtree and release its arena entries.
    Skim,
}

#[derive(Clone, Copy)]
enum Form {
    Declaration,
    Expression { pife: bool },
    Class,
    StaticBlock,
}

#[derive(Clone, Copy)]
struct FunctionStart {
    mark: AstMark,
    start: usize,
    parse: LazyParse,
}

// A parenthesized expression can turn out to be an arrow parameter list.
// Keep its effects separate until the token after the closing paren.
#[derive(Default)]
struct Uses {
    has_direct_eval: bool,
    dynamic: bool,
    reads_receiver: bool,
    captures_receiver: bool,
    /// How often the function names `arguments`, and how many of these are the list of an
    /// `f.apply(this, arguments)`.
    arguments: u32,
    forwarded_arguments: u32,
}

impl Uses {
    fn merge(&mut self, other: Self) {
        self.has_direct_eval |= other.has_direct_eval;
        self.dynamic |= other.dynamic;
        self.reads_receiver |= other.reads_receiver;
        self.captures_receiver |= other.captures_receiver;
        self.arguments += other.arguments;
        self.forwarded_arguments += other.forwarded_arguments;
    }

    fn forwards_arguments(&self) -> bool {
        self.arguments != 0 && self.arguments == self.forwarded_arguments && !self.dynamic && !self.has_direct_eval
    }
}

#[derive(Default)]
struct FnCtx {
    mode: Mode,
    lexical: u8,
    uses: Uses,
    is_module_top: bool,
    saw_tla: bool,
    is_async: bool,
    is_generator: bool,
    in_params: bool,
    var_names: Vec<Atom>,
    var_seen: FastHashSet<Atom>,
    strict: bool,
    strict_directive: bool,
    in_initializer: bool,
    /// A class static block: `await` is reserved, as in an async body.
    await_reserved: bool,
    /// `super.x` is allowed: a method, a field initializer, a static block,
    /// an arrow function inside one, or eval code (checked where it runs).
    super_prop: bool,
    /// The labels of the statements being parsed, outermost first.
    labels: Vec<Atom>,
    /// How often `await` was read as an identifier.
    await_idents: u32,
}

pub struct Parser<'a> {
    in_module: bool,
    lx: Lexer<'a>,
    atoms: &'a mut AtomTable,
    ast: Ast,
    tok: Token,
    peeked: Option<Token>,
    /// End offset of the last consumed token (function source spans).
    prev_end: usize,
    prev_line: u32,
    /// Immediately after an opening parenthesis or a unary PIFE prefix.
    pife: bool,
    funcs: Vec<FnCtx>,
    depth: u32,
    /// Inside a `for (` head, where `in` is not a binary operator.
    no_in: bool,
    /// Array and object literals with a comma after a spread element: no
    /// destructuring pattern.
    rest_comma: ExprSet,
    /// The identifier expression last read from a token with escapes.
    escaped_ident: Option<ExprId>,
    /// Index in `Ast::sources` of the text the lexer is reading.
    source_index: u8,
    /// Set while parsing one function again (`parse_lazy`).
    reparse: Option<lazy::Reparse<'a>>,
}

/// Parses a whole script; the returned function node is its top-level code.
pub fn parse_script(src: &str, atoms: &mut AtomTable) -> PResult<(Ast, FuncNodeId)> {
    parse_script_with_lazy(src, atoms, true)
}

pub fn parse_script_with_lazy(src: &str, atoms: &mut AtomTable, lazy: bool) -> PResult<(Ast, FuncNodeId)> {
    parse_program(src, &[], atoms, false, false, None, lazy, Source::Script)
}

/// Embedder functions print as native code, even before their first call.
pub fn parse_builtin_script(src: &str, atoms: &mut AtomTable, lazy: bool) -> PResult<(Ast, FuncNodeId)> {
    parse_program(src, &[], atoms, false, false, None, lazy, Source::Builtin)
}

#[derive(Clone, Copy)]
enum Source { Script, Builtin }

/// Reads just the callee at a failing call site. Use the same grammar as
/// the first parse so that escapes, literal keys and grouping agree.
pub(crate) fn parse_callee(src: &str, atoms: &mut AtomTable, func: &crate::bytecode::FunctionBytecode) -> PResult<(Ast, ExprId)> {
    let in_module = func.module_id().is_some() && func.strict();
    let mut p = Parser::new_with_mode(src, atoms, false, !in_module)?;
    p.in_module = in_module;
    p.ast.can_reparse = false;
    p.funcs.push(FnCtx {
        is_async: func.is_async(), is_generator: func.is_generator(), strict: func.strict(), super_prop: true,
        ..FnCtx::default()
    });
    let callee = p.left_hand_side()?;
    if p.tok.tok != Tok::Eof { return p.unexpected(); }
    Ok((p.ast, callee))
}

/// Parses eval code; `super_prop` says it may hold a `super` property, and
/// `surrogates` holds any lone-surrogate byte offsets from ill-formed UTF-16.
pub(crate) fn parse_eval_utf16(
    src: &str,
    surrogates: &[(usize, u16)],
    atoms: &mut AtomTable,
    strict: bool,
    super_prop: bool,
    site: Option<&DirectEvalSite>,
    lazy: bool,
) -> PResult<(Ast, FuncNodeId)> {
    parse_program(src, surrogates, atoms, strict, super_prop, site, lazy, Source::Script)
}

fn parse_program(
    src: &str,
    surrogates: &[(usize, u16)],
    atoms: &mut AtomTable,
    strict: bool,
    super_prop: bool,
    site: Option<&DirectEvalSite>,
    lazy: bool,
    source: Source,
) -> PResult<(Ast, FuncNodeId)> {
    let mut p = Parser::new_with_surrogates(src, surrogates, atoms, true, true)?;
    p.ast.hidden_source = matches!(source, Source::Builtin);
    let lexical = site.map_or(0, |site| {
        u8::from(site.in_function) * LC_IN_FUNCTION
            | u8::from(site.allow_super_call) * LC_ALLOW_SUPER_CALL
            | u8::from(site.class_initializer) * LC_CLASS_INITIALIZER
    });
    let mode = if lazy && p.ast.can_reparse && site.is_none() { Mode::Full } else { Mode::Eager };
    p.funcs.push(FnCtx { strict, super_prop, mode, lexical, ..FnCtx::default() });
    let mut body = p.directives()?;
    while p.tok.tok != Tok::Eof {
        let item = p.statement_list_item()?;
        p.no_using(item, "at the top level of a script")?;
        body.push(item);
    }
    let ctx = p.funcs.pop().expect("script context");
    if mode == Mode::Full && ctx.uses.has_direct_eval && p.has_skipped_since(0) {
        drop(p);
        return parse_program(src, surrogates, atoms, strict, super_prop, site, false, source);
    }
    let node = FuncNode {
        class_initializer: false,
        is_async: false,
        is_generator: false,
        name: None,
        code: FuncCode::new(Vec::new(), body, ctx.var_names),
        source: None,
        kind: FuncKind::Script,
        strict: ctx.strict,
        uses_arguments: false,
        forwards_arguments: false,
        param_has_direct_eval: false,
        body_has_direct_eval: ctx.uses.has_direct_eval,
        captures_receiver: ctx.uses.captures_receiver,
        implicit_super: false,
        line: 1,
    };
    let id = p.ast.add_func(node);
    p.check_function(id, lexical, true, &[], site)?;
    Ok((p.ast, id))
}

/// Parses the dynamic-function constructors' two source fragments (`new
/// Function`, `GeneratorFunction`, `AsyncFunction`, ...) to independent
/// end-of-input tokens. No hashbang: the fragments are not a script start.
pub(crate) fn parse_function_flags(
    params: &str,
    body_src: &str,
    atoms: &mut AtomTable,
    is_async: bool,
    is_generator: bool,
    host_name: Option<&str>,
) -> PResult<(Ast, FuncNodeId)> {
    // CreateDynamicFunction wraps `params` after `(` with no leading line
    // terminator, so a leading `-->` is not an HTML close comment (Annex B).
    let mut p = Parser::new_with_surrogates_at(params, &[], atoms, false, true, false)?;
    p.funcs.push(FnCtx::default());
    p.funcs.push(FnCtx { is_async, is_generator, in_params: true, lexical: LC_IN_FUNCTION, ..FnCtx::default() });
    let names = p.params_to(true)?;
    p.ctx().in_params = false;
    let param_eval = std::mem::take(&mut p.ctx().uses.has_direct_eval);
    p.lx = Lexer::new_with_mode(body_src, false, true);
    p.ast.sources.push(Rc::from(body_src));
    p.source_index = 1;
    p.tok = p.lx.next_token(p.atoms)?;
    p.peeked = None;
    let mut body = p.directives()?;
    while p.tok.tok != Tok::Eof {
        body.push(p.statement_list_item()?);
    }
    let ctx = p.funcs.pop().unwrap();
    p.check_params(None, &names, &ctx, FuncKind::Normal)?;
    let name = host_name.map_or(Atom::ANONYMOUS, |name| p.atoms.intern(name));
    let text = FnSource::Text(Rc::from(function_source(params, body_src, is_async, is_generator, host_name)));
    let root = p.ast.add_func(FuncNode {
        class_initializer: false,
        is_async,
        is_generator,
        name: Some(name),
        code: FuncCode::new(names, body, ctx.var_names),
        source: Some(text),
        kind: FuncKind::Normal,
        strict: ctx.strict,
        param_has_direct_eval: param_eval,
        body_has_direct_eval: ctx.uses.has_direct_eval,
        uses_arguments: ctx.uses.arguments != 0,
        forwards_arguments: ctx.uses.forwards_arguments() && !param_eval,
        captures_receiver: ctx.uses.captures_receiver,
        implicit_super: false,
        line: 1,
    });
    p.check_function(root, LC_IN_FUNCTION, true, &[], None)?;
    Ok((p.ast, root))
}

/// The exact source text both the host's compilation check and Function.prototype.toString see.
pub(crate) fn function_source(params: &str, body_src: &str, is_async: bool, is_generator: bool, host_name: Option<&str>) -> String {
    let prefix = match (is_async, is_generator) {
        (true, true) => "async function*",
        (true, false) => "async function",
        (false, true) => "function*",
        (false, false) => "function",
    };
    let (label, separator) = match host_name {
        Some(name) => (name, ""),
        None => ("anonymous", "\n"),
    };
    format!("{prefix} {label}({params}{separator}) {{\n{body_src}\n}}")
}

impl<'a> Parser<'a> {
    fn new_with_mode(
        src: &'a str,
        atoms: &'a mut AtomTable,
        allow_hashbang: bool,
        allow_html_comments: bool,
    ) -> PResult<Self> {
        Self::new_with_surrogates(src, &[], atoms, allow_hashbang, allow_html_comments)
    }

    fn new_with_surrogates(
        src: &'a str,
        surrogates: &'a [(usize, u16)],
        atoms: &'a mut AtomTable,
        allow_hashbang: bool,
        allow_html_comments: bool,
    ) -> PResult<Self> {
        Self::new_with_surrogates_at(src, surrogates, atoms, allow_hashbang, allow_html_comments, true)
    }

    fn new_with_surrogates_at(
        src: &'a str,
        surrogates: &'a [(usize, u16)],
        atoms: &'a mut AtomTable,
        allow_hashbang: bool,
        allow_html_comments: bool,
        at_line_start: bool,
    ) -> PResult<Self> {
        let mut lx = Lexer::new_with_surrogates(src, surrogates, allow_hashbang, allow_html_comments);
        lx.set_at_line_start(at_line_start);
        let mut p = Self::from_lexer(lx, atoms, Rc::from(src))?;
        p.ast.can_reparse = surrogates.is_empty();
        Ok(p)
    }

    /// A parser over `lx`, whose text is `source`, at its first token.
    fn from_lexer(mut lx: Lexer<'a>, atoms: &'a mut AtomTable, source: Rc<str>) -> PResult<Self> {
        let tok = lx.next_token(atoms)?;
        Ok(Self {
            lx,
            in_module: false,
            atoms,
            ast: Ast { sources: vec![source], can_reparse: true, ..Ast::default() },
            tok,
            peeked: None,
            prev_end: 0,
            prev_line: 1,
            pife: false,
            funcs: Vec::new(),
            depth: 0,
            no_in: false,
            rest_comma: Default::default(),
            escaped_ident: None,
            source_index: 0,
            reparse: None,
        })
    }

    fn err<T>(&self, message: impl Into<String>) -> PResult<T> {
        Err(ParseError { message: message.into(), line: self.tok.line })
    }

    fn unexpected<T>(&self) -> PResult<T> {
        let what = match &self.tok.tok {
            Tok::Template { .. } => "template literal".to_string(),
            Tok::Eof => "end of input".to_string(),
            Tok::PrivateIdent(a) | Tok::Ident(a) | Tok::Keyword(_, a) => format!("token '{}'", self.atoms.to_rc(*a)),
            Tok::Num(n) => format!("number {}", number_to_string(*n)),
            Tok::BigInt(s) => format!("number {s}n"),
            Tok::Str(_) | Tok::StrUtf16(_) => "string".to_string(),
            Tok::Punct(p) => format!("token {p:?}"),
        };
        self.err(format!("Unexpected {what}"))
    }

    fn advance(&mut self) -> PResult<Token> {
        if let Some(msg) = self.tok.strict_error {
            if self.funcs.last().is_some_and(|f| f.strict) {
                return self.err(msg);
            }
        }
        self.prev_end = self.tok.end;
        self.prev_line = self.tok.end_line;
        self.pife = self.is_p(P::LParen);
        let next = match self.peeked.take() {
            Some(t) => t,
            None => self.lx.next_token(self.atoms)?,
        };
        Ok(std::mem::replace(&mut self.tok, next))
    }

    fn peek(&mut self) -> PResult<&Token> {
        if self.peeked.is_none() {
            self.peeked = Some(self.lx.next_token(self.atoms)?);
        }
        Ok(self.peeked.as_ref().expect("peeked token"))
    }

    fn is_p(&self, p: P) -> bool {
        self.tok.tok == Tok::Punct(p)
    }

    fn eat_p(&mut self, p: P) -> PResult<bool> {
        if self.is_p(p) {
            self.advance()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn expect_p(&mut self, p: P) -> PResult<()> {
        if self.eat_p(p)? {
            Ok(())
        } else {
            self.unexpected()
        }
    }

    fn is_kw(&self, kw: Kw) -> bool {
        matches!(self.tok.tok, Tok::Keyword(k, _) if k == kw)
    }

    fn eat_kw(&mut self, kw: Kw) -> PResult<bool> {
        if self.is_kw(kw) {
            self.advance()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn expect_kw(&mut self, kw: Kw) -> PResult<()> {
        if self.eat_kw(kw)? {
            Ok(())
        } else {
            self.unexpected()
        }
    }

    /// The contextual keyword `atom` (`let`, `async`, `of`, `get`, ...),
    /// written without escapes.
    fn is_contextual(&self, atom: Atom) -> bool {
        self.tok.tok == Tok::Ident(atom) && !self.tok.escaped
    }

    fn is_strict_reserved(&self, a: Atom) -> bool {
        matches!(a, Atom::LET | Atom::STATIC | Atom::YIELD)
            || matches!(
                self.atoms.as_str(a),
                Some("implements" | "interface" | "package" | "private" | "protected" | "public")
            )
    }

    /// Early errors of an identifier reference or binding name.
    fn check_ident_ref(&self, a: Atom, escaped: bool, line: u32) -> PResult<()> {
        let fail = |message: String| Err(ParseError { message, line });
        if escaped && Kw::from_str(&self.atoms.to_rc(a)).is_some() {
            return fail("Keyword must not contain escaped characters".into());
        }
        let ctx = self.funcs.last().expect("function context");
        if ctx.strict && self.is_strict_reserved(a) {
            return fail(format!("Unexpected strict mode reserved word '{}'", self.atoms.to_rc(a)));
        }
        if a == Atom::YIELD && ctx.is_generator {
            return fail("Unexpected yield".into());
        }
        if a == Atom::AWAIT && (ctx.is_async || self.in_module || ctx.await_reserved) {
            return fail("Unexpected await".into());
        }
        Ok(())
    }

    fn check_binding_name(&self, a: Atom, line: u32) -> PResult<()> {
        if self.funcs.last().is_some_and(|f| f.strict) && matches!(a, Atom::EVAL | Atom::ARGUMENTS) {
            return Err(ParseError { message: "Unexpected eval or arguments in strict mode".into(), line });
        }
        Ok(())
    }

    /// A binding name: an identifier that strict code may also bind.
    fn binding_ident(&mut self) -> PResult<Atom> {
        let line = self.tok.line;
        let a = self.ident()?;
        self.check_binding_name(a, line)?;
        Ok(a)
    }

    /// A binding or reference name.
    fn ident(&mut self) -> PResult<Atom> {
        match self.tok.tok {
            Tok::Ident(a) => {
                self.check_ident_ref(a, self.tok.escaped, self.tok.line)?;
                self.advance()?;
                Ok(a)
            }
            _ => self.unexpected(),
        }
    }

    /// The optional name of a function expression. It is checked against the
    /// expression's own `[Yield, Await]` parameters, not the enclosing
    /// function's: `(function yield() {})` is legal in a sloppy generator.
    fn function_expr_name(&mut self, is_async: bool, is_generator: bool) -> PResult<Option<Atom>> {
        let Tok::Ident(a) = self.tok.tok else { return Ok(None) };
        let line = self.tok.line;
        let fail = |message: String| Err(ParseError { message, line });
        if self.tok.escaped && Kw::from_str(&self.atoms.to_rc(a)).is_some() {
            return fail("Keyword must not contain escaped characters".into());
        }
        let strict = self.ctx().strict;
        if strict && self.is_strict_reserved(a) {
            return fail(format!("Unexpected strict mode reserved word '{}'", self.atoms.to_rc(a)));
        }
        if (a == Atom::YIELD && is_generator) || (a == Atom::AWAIT && (is_async || self.in_module)) {
            return fail("Invalid function expression name".into());
        }
        self.advance()?;
        Ok(Some(a))
    }

    /// A name after `.` or as a property key: keywords are allowed.
    fn property_key(&mut self) -> PResult<(Atom, Option<ExprId>)> {
        if self.eat_p(P::LBracket)? {
            let old = std::mem::replace(&mut self.no_in, false);
            let e = self.assign()?;
            self.no_in = old;
            self.expect_p(P::RBracket)?;
            Ok((Atom::EMPTY, Some(e)))
        } else if let Some(s) = self.long_bigint_key() {
            // Its decimal form is quadratic work: the key is computed at run time.
            let e = self.ast.add_expr(Expr::BigInt(s), self.tok.line);
            self.advance()?;
            Ok((Atom::EMPTY, Some(e)))
        } else {
            Ok((self.property_name()?, None))
        }
    }

    fn long_bigint_key(&self) -> Option<Rc<str>> {
        match &self.tok.tok {
            Tok::BigInt(s) if s.len() > crate::bigint::JsBigInt::EAGER_DECIMAL_DIGITS => Some(s.clone()),
            _ => None,
        }
    }

    fn property_name(&mut self) -> PResult<Atom> {
        let key = match &self.tok.tok {
            Tok::Ident(a) | Tok::Keyword(_, a) => *a,
            Tok::Str(s) => self.atoms.intern(s),
            Tok::StrUtf16(u) => self.atoms.intern_utf16(u),
            Tok::Num(n) => self.atoms.intern(&number_to_string(*n)),
            Tok::BigInt(s) => {
                let key = crate::bigint::JsBigInt::parse_literal(s).unwrap_or_default().to_string_radix(10);
                self.atoms.intern(&key)
            }
            Tok::Punct(P::LBracket) => return self.err("Computed property names are not supported yet"),
            _ => return self.unexpected(),
        };
        self.advance()?;
        Ok(key)
    }

    /// Automatic semicolon insertion.
    fn consume_semi(&mut self) -> PResult<()> {
        if self.eat_p(P::Semi)? || self.is_p(P::RBrace) || self.tok.tok == Tok::Eof || self.tok.nl_before {
            Ok(())
        } else {
            self.unexpected()
        }
    }

    fn ctx(&mut self) -> &mut FnCtx {
        self.funcs.last_mut().expect("function context")
    }

    fn declare_var(&mut self, name: Atom) {
        const LINEAR: usize = 16;
        let ctx = self.ctx();
        if ctx.var_names.len() <= LINEAR {
            if ctx.var_names.contains(&name) { return; }
            ctx.var_names.push(name);
            if ctx.var_names.len() > LINEAR {
                ctx.var_seen.extend(ctx.var_names.iter().copied());
            }
        } else if ctx.var_seen.insert(name) {
            ctx.var_names.push(name);
        }
    }

    fn enter(&mut self) -> PResult<()> {
        self.depth += 1;
        if self.depth > MAX_NESTING {
            return self.err("Source is nested too deeply");
        }
        Ok(())
    }

    // ---- functions and classes ----

    fn params_to(&mut self, eof: bool) -> PResult<Vec<Pattern>> {
        let mut params = Vec::new();
        loop {
            let end = if eof { self.tok.tok == Tok::Eof } else { self.eat_p(P::RParen)? };
            if end {
                break;
            }
            let e = self.element()?;
            let p = self.expr_to_pattern(e, true)?;
            let rest = matches!(p, Pattern::Rest(_));
            params.push(p);
            if self.eat_p(P::Comma)? {
                if rest {
                    return self.err("Rest parameter must be last");
                }
            } else if !(if eof { self.tok.tok == Tok::Eof } else { self.is_p(P::RParen) }) {
                return self.unexpected();
            }
        }
        Ok(params)
    }

    /// Early errors of a function's parameters and name, checked after its
    /// body so that a `"use strict"` directive there applies to them too.
    fn check_params(&self, name: Option<Atom>, params: &[Pattern], ctx: &FnCtx, kind: FuncKind) -> PResult<()> {
        // Parameters are numbered, and counted, in 16 bits.
        if u16::try_from(params.len()).is_err() {
            return self.err("Too many parameters in function definition");
        }
        let simple = params.iter().all(|p| p.name().is_some());
        if !simple && ctx.strict_directive {
            return self.err("Illegal use strict directive in function with non-simple parameters");
        }
        let mut names = Vec::new();
        for p in params {
            p.names(&mut names);
        }
        let strict_bad = |n: Atom| matches!(n, Atom::EVAL | Atom::ARGUMENTS) || self.is_strict_reserved(n);
        if ctx.strict && kind == FuncKind::Normal && name.is_some_and(strict_bad) {
            return self.err("Invalid strict function name");
        }
        if ctx.strict && names.iter().any(|n| strict_bad(*n)) {
            return self.err("Invalid strict function parameter");
        }
        if names
            .iter()
            .any(|a| (*a == Atom::YIELD && (ctx.is_generator || ctx.strict)) || (*a == Atom::AWAIT && ctx.is_async))
        {
            return self.err("Invalid function parameter");
        }
        if !simple || ctx.strict || ctx.is_generator || ctx.is_async || kind != FuncKind::Normal {
            let duplicate = if names.len() <= 8 {
                names.iter().enumerate().any(|(i, n)| names[..i].contains(n))
            } else {
                let mut seen = FastHashSet::default();
                names.iter().any(|n| !seen.insert(*n))
            };
            if duplicate {
                return self.err("Duplicate parameter name");
            }
        }
        Ok(())
    }

    fn check_function(
        &mut self,
        id: FuncNodeId,
        lexical: u8,
        root: bool,
        imports: &[ImportSpec],
        site: Option<&DirectEvalSite>,
    ) -> PResult<()> {
        let names = early::check_function(&self.ast, id, self.atoms, lexical, root, imports, site)?;
        let FuncCode::Parsed { free, .. } = &mut self.ast.funcs[id.0 as usize].code else { unreachable!() };
        *free = names;
        Ok(())
    }

    fn has_skipped_since(&self, first: usize) -> bool {
        self.ast.funcs[first..].iter().any(|f| matches!(f.code, FuncCode::Skipped(_)))
    }

    fn child_mode(&mut self, keep: bool) -> Mode {
        match self.ctx().mode {
            Mode::Full if !keep => Mode::Skim,
            mode => mode,
        }
    }

    /// The function's name or computed method key is already consumed.
    #[allow(clippy::too_many_arguments)]
    fn function_flags(
        &mut self,
        name: Option<Atom>,
        kind: FuncKind,
        form: Form,
        is_async: bool,
        is_generator: bool,
        line: u32,
        start: usize,
    ) -> PResult<FuncNodeId> {
        use crate::lazy::{LP_OWN_NAME, LP_STRICT};
        if let Some(id) = self.seek_child(kind)? {
            return Ok(id);
        }
        let block = matches!(form, Form::StaticBlock);
        let strict = matches!(form, Form::Class | Form::StaticBlock) || self.ctx().strict;
        let keep = block || matches!(kind, FuncKind::ClassConstructor | FuncKind::DerivedConstructor)
            || matches!(form, Form::Expression { pife: true });
        let mut mode = self.child_mode(keep);
        let lexical = LC_IN_FUNCTION | u8::from(kind == FuncKind::DerivedConstructor) * LC_ALLOW_SUPER_CALL
            | u8::from(block) * LC_CLASS_INITIALIZER
            | u8::from(name.is_some() && matches!(form, Form::Expression { .. })) * LC_SELF_BINDING;
        let flags = u8::from(strict) * LP_STRICT | u8::from(name.is_some()) * LP_OWN_NAME;
        let head = FunctionStart {
            mark: self.ast.mark(), start,
            parse: LazyParse { resume_at: self.tok.start as u32, resume_line: self.tok.line, line, flags },
        };
        loop {
            self.funcs.push(FnCtx {
                strict, is_async, is_generator, mode, lexical, in_params: true,
                super_prop: kind != FuncKind::Normal, in_initializer: block, await_reserved: block,
                ..Default::default()
            });
            let params = if block {
                Vec::new()
            } else {
                // `in` is an operator in defaults, including in a `for` head.
                let saved = std::mem::replace(&mut self.no_in, false);
                self.expect_p(P::LParen)?;
                let params = self.params_to(false)?;
                self.no_in = saved;
                params
            };
            let ctx = self.funcs.pop().unwrap();
            if let Some(id) = self.function_body(name, params, kind, ctx, head)? {
                return Ok(id);
            }
            mode = Mode::Eager;
        }
    }

    /// None means dynamic lookup requires a second, entirely eager parse.
    fn function_body(
        &mut self,
        name: Option<Atom>,
        params: Vec<Pattern>,
        kind: FuncKind,
        mut ctx: FnCtx,
        head: FunctionStart,
    ) -> PResult<Option<FuncNodeId>> {
        if self.cancelled() {
            return self.err("Deferred parse cancelled");
        }
        ctx.in_params = false;
        let param_eval = std::mem::take(&mut ctx.uses.has_direct_eval);
        self.funcs.push(ctx);
        let body = if kind == FuncKind::Arrow && !self.is_p(P::LBrace) {
            let line = self.tok.line;
            let value = self.assign()?;
            vec![self.ast.add_stmt(Stmt::Return(Some(value)), line)]
        } else {
            let saved_no_in = std::mem::replace(&mut self.no_in, false);
            self.expect_p(P::LBrace)?;
            let mut body = self.directives()?;
            while !self.eat_p(P::RBrace)? {
                if self.tok.tok == Tok::Eof {
                    self.no_in = saved_no_in;
                    return self.unexpected();
                }
                body.push(self.statement_list_item()?);
            }
            self.no_in = saved_no_in;
            body
        };
        let ctx = self.funcs.pop().expect("function context");
        self.check_params(name, &params, &ctx, kind)?;
        let dynamic = ctx.uses.dynamic || param_eval || ctx.uses.has_direct_eval;
        self.ctx().uses.dynamic |= dynamic;
        let retry = match ctx.mode {
            Mode::Skim => dynamic && self.ctx().mode == Mode::Full,
            Mode::Full => (param_eval || ctx.uses.has_direct_eval) && self.has_skipped_since(head.mark.funcs),
            Mode::Eager => false,
        };
        if retry {
            self.rewind(head.mark, head.parse.resume_at, head.parse.resume_line)?;
            return Ok(None);
        }
        let arrow = kind == FuncKind::Arrow;
        let arrow_uses_arguments = arrow && ctx.uses.arguments != 0;
        let arrow_captures_receiver = arrow && (ctx.uses.reads_receiver || ctx.uses.captures_receiver);
        self.ctx().uses.arguments += u32::from(arrow_uses_arguments);
        self.ctx().uses.captures_receiver |= arrow_captures_receiver;
        let id = self.ast.add_func(FuncNode {
            class_initializer: ctx.in_initializer,
            is_async: ctx.is_async,
            is_generator: ctx.is_generator,
            name,
            code: FuncCode::new(params, body, ctx.var_names),
            source: None,
            kind,
            strict: ctx.strict,
            uses_arguments: !arrow && ctx.uses.arguments != 0,
            forwards_arguments: ctx.uses.forwards_arguments() && !param_eval,
            param_has_direct_eval: param_eval,
            body_has_direct_eval: ctx.uses.has_direct_eval,
            captures_receiver: ctx.uses.captures_receiver,
            implicit_super: false,
            line: head.parse.line,
        });
        self.ast.set_func_span(id, self.source_index, head.start, self.prev_end);
        self.check_function(id, ctx.lexical, false, &[], None)?;
        if ctx.mode == Mode::Skim {
            return Ok(Some(self.skim(id, head, ctx.lexical, arrow_uses_arguments, arrow_captures_receiver)));
        }
        Ok(Some(id))
    }
}

mod class;
mod early;
mod expr;
mod lazy;
mod module;
mod stmt;
pub(crate) use lazy::parse_lazy;
pub use module::{parse_module, parse_module_with_lazy};

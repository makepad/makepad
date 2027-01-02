#![forbid(unsafe_code)]
//! Custom functions (CSS Mixins 1): the `@function` rule and the evaluation of
//! `<dashed-function>` calls during substitution.
//!
//! A call resolves its parameters over the caller's custom properties, then its
//! locals over the parameters, both lazily so that declarations may refer to
//! each other and to callers. A reference back into a value still being
//! resolved, or a call of a function already running, makes every member of
//! that cycle guaranteed-invalid.

use crate::attr::{contains_subst, tag_slice, untag, Lookup, ResolvedVar, SubstCtx, Tagged};
use crate::media::{parse_media_query_list, MediaQueryList};
use crate::parser::{parse_declaration_list, trim_ws};
use crate::registered::{matches_syntax, parse_syntax, PropertyRule, Syntax};
use crate::style::ViewportCtx;
use crate::tokenizer::{block_end, find_top_level, split_top_level, Token};
use crate::values::{comp_ident, comma_items, unwrap_braces, valid_free_form};
use std::cell::RefCell;
use std::sync::Arc;

/// Deepest nesting of distinct functions; a deeper call is invalid.
const MAX_CALL_DEPTH: usize = 32;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Param {
    pub(crate) name: String,
    pub(crate) syntax: Syntax,
    pub(crate) default: Option<Vec<Token>>,
}

#[derive(Clone, Debug, PartialEq)]
enum Guard {
    Media(MediaQueryList),
    Container(Arc<crate::parser::ContainerRule>),
}

#[derive(Debug, PartialEq)]
struct BodyDecl {
    /// Every enclosing conditional must match at the call site.
    guards: Vec<Guard>,
    /// A custom property name, or `result`.
    name: String,
    value: Vec<Token>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Function {
    name: String,
    params: Vec<Param>,
    returns: Syntax,
    body: Vec<BodyDecl>,
}

impl Function {
    pub(crate) fn containers(&self) -> impl Iterator<Item = &crate::parser::ContainerRule> {
        self.body.iter().flat_map(|d| d.guards.iter()).filter_map(|g| match g {
            Guard::Container(c) => Some(c.as_ref()),
            Guard::Media(_) => None,
        })
    }

    fn values(&self) -> impl Iterator<Item = &[Token]> {
        self.body.iter().map(|d| d.value.as_slice()).chain(self.params.iter().filter_map(|p| p.default.as_deref()))
    }
}

/// The functions of a tree scope in ascending priority: the last applicable one
/// of a name wins.
#[derive(Clone, Debug, Default)]
pub(crate) struct Functions {
    /// Those of the enclosing tree scopes, which this tree's own shadow.
    outer: Option<Arc<Functions>>,
    own: Vec<(Arc<Function>, Vec<MediaQueryList>)>,
    own_reads_tree: bool,
    outer_reads_tree: bool,
}

impl Functions {
    pub(crate) fn push(&mut self, function: Arc<Function>, media: Vec<MediaQueryList>) {
        self.own_reads_tree |= function.values().any(crate::tree_count::needs_element);
        self.own.push((function, media));
    }

    /// Makes the functions of `outer` visible underneath this tree's own.
    pub(crate) fn set_outer(&mut self, outer: &Self) {
        self.outer_reads_tree = outer.reads_tree();
        self.outer = (!outer.own.is_empty()).then(|| Arc::new(outer.clone())).or_else(|| outer.outer.clone());
    }

    pub(crate) fn clear_own(&mut self) {
        self.own.clear();
        self.own_reads_tree = false;
    }

    pub(crate) fn reads_tree(&self) -> bool {
        self.own_reads_tree || self.outer_reads_tree
    }
}

/// A reference from :host or ::slotted() starts in the shadow tree and
/// continues in the tree containing the subject. That boundary may be inside
/// a second shadow tree, before the document-wide registry.
#[derive(Clone, Copy)]
pub(crate) struct FunctionScope<'a> {
    pub local: &'a Functions,
    pub parent: Option<&'a Functions>,
}

impl<'a> FunctionScope<'a> {
    fn find(mut self, name: &str, viewport: &ViewportCtx) -> Option<(Self, &'a Arc<Function>)> {
        loop {
            if let Some((function, _)) = self.local.own.iter().rev()
                .find(|(f, media)| f.name == name && media.iter().all(|m| m.matches(viewport))) {
                return Some((self, function));
            }
            self.local = self.parent.take().or_else(|| self.local.outer.as_deref())?;
        }
    }
}

// ---------------------------------------------------------------------------
// Parsing

/// `<css-type>`: one syntax component, or `type(<syntax>)`.
pub(crate) fn parse_css_type(tokens: &[Token]) -> Option<Syntax> {
    let t = trim_ws(tokens);
    let syntax = |tokens: &[Token]| parse_syntax(&crate::cssom::serialize_escaped(tokens));
    if let Some(Token::Function(f)) = t.first() {
        if !f.eq_ignore_ascii_case("type") || block_end(t, 0) + 1 != t.len() {
            return None;
        }
        return syntax(&t[1..t.len() - 1]);
    }
    if t.iter().any(|t| matches!(t, Token::Whitespace | Token::Delim('|' | '*'))) {
        return None;
    }
    syntax(t)
}

fn typed_default_is_valid(syntax: &Syntax, default: &[Token]) -> bool {
    // A default that needs substitution is checked when the function runs.
    if *syntax == Syntax::Universal { return true; }
    let default = unwrap_braces(default);
    contains_subst(default)
        || crate::shorthand::is_css_wide_tokens(default)
        || matches_syntax(syntax, default)
}

/// A parameter's authored syntax. CSSOM keeps the braces around a default,
/// while the evaluator binds only the value inside them.
#[derive(Clone, Copy)]
pub struct FunctionParameter<'a> {
    pub name: &'a str,
    pub ty: &'a [Token],
    pub default: Option<&'a [Token]>,
}

impl<'a> FunctionParameter<'a> {
    pub(crate) fn parse(tokens: &'a [Token]) -> Option<Self> {
        let (Token::Ident(name), rest) = trim_ws(tokens).split_first()? else { return None };
        if !name.starts_with("--") || name.len() < 3 { return None; }
        let colon = find_top_level(rest, 0, |t| *t == Token::Colon);
        Some(Self { name, ty: &rest[..colon], default: rest.get(colon + 1..).map(trim_ws) })
    }

    pub(crate) fn checked_type(self) -> Option<Syntax> {
        let syntax = if trim_ws(self.ty).is_empty() { Syntax::Universal } else { parse_css_type(self.ty)? };
        if let Some(value) = self.default {
            if !valid_free_form(value, syntax == Syntax::Universal, true) || !crate::attr::valid_subst_calls(value, true)
                || !typed_default_is_valid(&syntax, value) {
                return None;
            }
        }
        Some(syntax)
    }
}

/// The structure of an `@function` or `@mixin` prelude. CSSOM can read the
/// name and return type of an admitted rule without binding its parameters.
#[derive(Clone, Copy)]
pub struct FunctionSignature<'a> {
    pub name: &'a str,
    args: &'a [Token],
    pub returns: Option<&'a [Token]>,
}

impl<'a> FunctionSignature<'a> {
    pub fn parse(prelude: &'a [Token]) -> Option<Self> {
        let t = trim_ws(prelude);
        let Some(Token::Function(name)) = t.first() else { return None };
        if !name.starts_with("--") || name.len() < 3 { return None; }
        let end = block_end(t, 0);
        if t.get(end) != Some(&Token::RightParen) { return None; }
        let returns = match trim_ws(&t[end + 1..]).split_first() {
            None => None,
            Some((Token::Ident(word), ty)) if word.eq_ignore_ascii_case("returns") => Some(ty),
            Some(_) => return None,
        };
        Some(Self { name, args: trim_ws(&t[1..end]), returns })
    }

    /// One item per top-level parameter. A missing dashed name yields `None`.
    /// The parser validates types and defaults when admitting the rule.
    pub fn parameters(self) -> impl Iterator<Item = Option<FunctionParameter<'a>>> {
        comma_items(self.args).filter(move |_| !self.args.is_empty()).map(FunctionParameter::parse)
    }

    /// Check every typed default and the return grammar, visiting each parameter once.
    pub(crate) fn check(self, mut visit: impl FnMut(FunctionParameter<'a>, Syntax)) -> Option<Syntax> {
        let mut names = std::collections::BTreeSet::new();
        for part in self.parameters() {
            let param = part?;
            if !names.insert(param.name) { return None; }
            visit(param, param.checked_type()?);
        }
        match self.returns { Some(ty) => parse_css_type(ty), None => Some(Syntax::Universal) }
    }

    pub(crate) fn bind(self) -> Option<(Vec<Param>, Syntax)> {
        let mut params = Vec::new();
        let returns = self.check(|param, syntax| {
            let default = param.default.map(|t| unwrap_braces(t).to_vec());
            params.push(Param { name: param.name.to_owned(), syntax, default });
        })?;
        Some((params, returns))
    }
}

/// Collects the descriptors of a function body, entering conditional rules.
fn parse_body(block: &[Token], guards: &mut Vec<Guard>, out: &mut Vec<BodyDecl>) {
    let mut i = 0;
    let mut start = 0;
    let flush = |from: usize, to: usize, guards: &[Guard], out: &mut Vec<BodyDecl>| {
        for part in split_top_level(&block[from..to], Token::Semicolon) {
            let segment = trim_ws(part);
            if segment.is_empty() { continue; }
            // An empty `result` is a value, unlike an empty declaration of an ordinary property.
            if matches!(segment, [Token::Ident(n), after @ ..] if n.eq_ignore_ascii_case("result") && trim_ws(after) == [Token::Colon]) {
                out.push(BodyDecl { guards: guards.to_vec(), name: "result".to_owned(), value: vec![Token::Whitespace] });
            } else {
                for d in parse_declaration_list(segment) {
                    if !d.important && (d.name.starts_with("--") || d.name == "result") {
                        out.push(BodyDecl { guards: guards.to_vec(), name: d.name.into(), value: d.value });
                    }
                }
            }
        }
    };
    while i < block.len() {
        match &block[i] {
            Token::AtKeyword(at) => {
                flush(start, i, guards, out);
                let mut j = find_top_level(block, i + 1, |t| matches!(t, Token::LeftBrace | Token::Semicolon));
                if j < block.len() && block[j] == Token::LeftBrace {
                    let end = block_end(block, j).min(block.len());
                    let prelude = &block[i + 1..j];
                    let inner = &block[j + 1..end];
                    if at.eq_ignore_ascii_case("media") {
                        guards.push(Guard::Media(parse_media_query_list(prelude)));
                        parse_body(inner, guards, out);
                        guards.pop();
                    } else if at.eq_ignore_ascii_case("container") {
                        if let Some(rule) = crate::parser::ContainerRule::parse(prelude, None) {
                            guards.push(Guard::Container(Arc::new(rule)));
                            parse_body(inner, guards, out);
                            guards.pop();
                        }
                    } else if at.eq_ignore_ascii_case("supports") && crate::cssom::eval_supports_tokens(prelude) {
                        parse_body(inner, guards, out);
                    }
                    j = end;
                }
                i = (j + 1).min(block.len());
                start = i;
            }
            Token::Semicolon => i += 1,
            t if t.is_open() => i = (block_end(block, i) + 1).min(block.len()),
            _ => i += 1,
        }
    }
    flush(start.min(block.len()), block.len(), guards, out);
}

/// Parses `@function <prelude> { <block> }`; `None` drops the rule.
pub(crate) fn parse_function(prelude: &[Token], block: &[Token]) -> Option<Function> {
    let signature = FunctionSignature::parse(prelude)?;
    let (params, returns) = signature.bind()?;
    let mut body = Vec::new();
    parse_body(block, &mut Vec::new(), &mut body);
    Some(Function { name: signature.name.to_owned(), params, returns, body })
}

/// The arguments of a `<dashed-function>` as written: `<declaration-value>#?`,
/// none starting like a named argument.
pub(crate) fn valid_call_args(args: &[Token], require_closed: bool) -> bool {
    if trim_ws(args).is_empty() {
        return true;
    }
    comma_items(args).all(|arg| {
        let arg = trim_ws(arg);
        let named = matches!(arg.split_first(), Some((Token::Ident(n), rest)) if n.starts_with("--")
            && trim_ws(rest).first() == Some(&Token::Colon));
        !named && valid_free_form(arg, false, require_closed) && crate::attr::valid_subst_calls(arg, require_closed)
    })
}

// ---------------------------------------------------------------------------
// Evaluation

/// What `style()` queries inside a running function see of one of its names.
struct Declared {
    name: String,
    syntax: Syntax,
    /// The argument or default: what `initial` means.
    initial: Option<Arc<Vec<Token>>>,
}

struct Call {
    function: Arc<Function>,
    cyclic: bool,
    declared: Vec<Declared>,
    /// The caller's values that the body reads through `inherit`, `unset` or `inherit()`.
    inherited: Vec<(String, Option<ResolvedVar>)>,
}

thread_local! {
    /// The functions being evaluated on this thread, outermost first.
    static CALLS: RefCell<Vec<Call>> = const { RefCell::new(Vec::new()) };
}

/// Marks every call from `from` on as part of a cycle.
fn mark_cyclic(from: usize) {
    CALLS.with(|c| c.borrow_mut().iter_mut().skip(from).for_each(|call| call.cyclic = true));
}

/// Keeps one call on [`CALLS`].
struct CallGuard(usize);

impl CallGuard {
    fn enter(function: &Arc<Function>) -> Option<Self> {
        CALLS.with(|c| {
            let mut calls = c.borrow_mut();
            if let Some(at) = calls.iter().position(|call| Arc::ptr_eq(&call.function, function)) {
                calls.iter_mut().skip(at).for_each(|call| call.cyclic = true);
                return None;
            }
            if calls.len() >= MAX_CALL_DEPTH {
                return None;
            }
            calls.push(Call { function: function.clone(), cyclic: false, declared: Vec::new(), inherited: Vec::new() });
            Some(Self(calls.len() - 1))
        })
    }

    fn cyclic(&self) -> bool {
        CALLS.with(|c| c.borrow().get(self.0).is_some_and(|call| call.cyclic))
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        CALLS.with(|c| c.borrow_mut().truncate(self.0));
    }
}

/// The syntax of `name` where a running function declares it, innermost first.
pub(crate) fn local_syntax(name: &str) -> Option<Syntax> {
    CALLS.with(|c| {
        c.borrow().iter().rev().find_map(|call| call.declared.iter().rev().find(|d| d.name == name).map(|d| d.syntax.clone()))
    })
}

/// The caller's value of `name` as the innermost running function inherits it;
/// `None` when no function is running or its body never inherits that name.
pub(crate) fn caller_value(name: &str) -> Option<Option<ResolvedVar>> {
    CALLS.with(|c| c.borrow().last()?.inherited.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone()))
}

/// The names a value reads from the caller: those of its `inherit()` calls.
fn inherit_calls<'t>(tokens: &'t [Token], out: &mut Vec<&'t str>) {
    for (i, t) in tokens.iter().enumerate() {
        if matches!(t, Token::Function(f) if f.eq_ignore_ascii_case("inherit")) {
            if let Some(Token::Ident(name)) = trim_ws(&tokens[i + 1..]).first() {
                out.push(name);
            }
        }
    }
}

fn has_inherit_keyword(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| matches!(t, Token::Ident(w) if w.eq_ignore_ascii_case("inherit") || w.eq_ignore_ascii_case("unset")))
}

/// What the CSS-wide keyword `word` stands for when the innermost function
/// declares `name`; `None` when it does not.
pub(crate) fn local_keyword(name: &str, word: &str) -> Option<Option<Arc<Vec<Token>>>> {
    CALLS.with(|c| {
        let calls = c.borrow();
        let call = calls.last()?;
        let declared = call.declared.iter().rev().find(|d| d.name == name)?;
        if word.eq_ignore_ascii_case("initial") {
            Some(declared.initial.clone())
        } else if word.eq_ignore_ascii_case("inherit") || word.eq_ignore_ascii_case("unset") {
            Some(call.inherited.iter().find(|(n, _)| n == name).and_then(|(_, v)| v.as_ref().map(|v| v.0.clone())))
        } else {
            None
        }
    })
}

#[derive(Clone)]
enum State {
    Pending(Vec<Token>),
    Done(Option<ResolvedVar>),
}

struct Var {
    name: String,
    syntax: Syntax,
    state: State,
    cyclic: bool,
}

/// The parameters, or the locals, of one call.
struct Frame {
    vars: Vec<Var>,
    resolving: Vec<usize>,
    /// Position of the call in [`CALLS`].
    depth: usize,
}

/// What every value of a call is resolved with.
struct Env<'s, 'a, F: Fn(&str) -> Option<String>> {
    sctx: &'s SubstCtx<'a, F>,
    depth: usize,
    function: &'s str,
    invocation: u64,
}

impl<F: Fn(&str) -> Option<String>> Env<'_, '_, F> {
    fn substitute(&self, tokens: &[Token], get_var: &mut Lookup<'_>) -> Option<Vec<Tagged>> {
        self.sctx.child().substitute(tokens, get_var, self.depth + 1)
    }

    /// A substituted value and its taint as a value of `syntax`, computed; `None` when it does not match.
    fn typed(&self, name: &str, syntax: &Syntax, (mut value, taint): (Vec<Token>, bool)) -> Option<ResolvedVar> {
        if *syntax != Syntax::Universal {
            let _scope = if crate::tree_count::needs_element(&value) {
                crate::random_fn::canonicalize_random(&format!("{}-{name}", self.function), &mut value);
                let mut extras = crate::values::unit_extras();
                extras.random_element = Some(self.invocation);
                Some(crate::values::UnitExtrasGuard::push(extras))
            } else { None };
            if !matches_syntax(syntax, &value) {
                return None;
            }
            let env = self.sctx.if_env?;
            let rule = PropertyRule { name: String::new(), syntax: syntax.clone(), inherits: false, initial: None };
            value = crate::values_fn::compute_registered_tokens(&rule, &value, &env.length_ctx, env.color);
        }
        let taint = taint.then(|| Arc::new(vec![true; value.len()]));
        Some((Arc::new(value), taint))
    }
}

impl Frame {
    fn lookup<F: Fn(&str) -> Option<String>>(&mut self, name: &str, env: &Env<'_, '_, F>, outer: &mut Lookup<'_>) -> Option<ResolvedVar> {
        match self.vars.iter().position(|v| v.name == name) {
            Some(i) => self.resolve(i, env, outer),
            None => outer(name),
        }
    }

    fn resolve<F: Fn(&str) -> Option<String>>(&mut self, i: usize, env: &Env<'_, '_, F>, outer: &mut Lookup<'_>) -> Option<ResolvedVar> {
        let tokens = match &self.vars[i].state {
            State::Done(value) => return value.clone(),
            State::Pending(tokens) => tokens.clone(),
        };
        if let Some(at) = self.resolving.iter().position(|&j| j == i) {
            for &j in &self.resolving[at..] {
                self.vars[j].cyclic = true;
            }
            // Calls made since this one are inside the cycle too.
            mark_cyclic(self.depth + 1);
            return None;
        }
        self.resolving.push(i);
        let value = {
            let mut get = |n: &str| self.lookup(n, env, outer);
            env.substitute(&tokens, &mut get)
        };
        self.resolving.pop();
        let value = value.and_then(|v| {
            let (plain, taint) = untag(v);
            match comp_ident(trim_ws(&plain)) {
                Some(word) if word.eq_ignore_ascii_case("inherit") || word.eq_ignore_ascii_case("unset") => {
                    caller_value(&self.vars[i].name).flatten()
                }
                Some(word) if crate::shorthand::is_css_wide(word) => {
                    local_keyword(&self.vars[i].name, word).flatten().map(|v| (v, None))
                }
                _ => env.typed(&self.vars[i].name, &self.vars[i].syntax, (plain, taint)),
            }
        });
        let value = if self.vars[i].cyclic { None } else { value };
        self.vars[i].state = State::Done(value.clone());
        value
    }

    fn resolve_all<F: Fn(&str) -> Option<String>>(&mut self, env: &Env<'_, '_, F>, outer: &mut Lookup<'_>) {
        for i in 0..self.vars.len() {
            self.resolve(i, env, outer);
        }
    }
}

/// Splits call arguments on top-level commas, removing `{}` wrappers.
pub(crate) fn split_args(args: &[Token]) -> Vec<&[Token]> {
    let args = trim_ws(args);
    if args.is_empty() {
        return Vec::new();
    }
    comma_items(args).map(|a| unwrap_braces(trim_ws(a))).collect()
}

/// Evaluates the call `name(args)` for substitution into the caller's value.
/// `None` is the guaranteed-invalid value.
pub(crate) fn call<F: Fn(&str) -> Option<String>>(
    sctx: &mut SubstCtx<'_, F>,
    name: &str,
    args: &[Token],
    get_var: &mut Lookup<'_>,
    depth: usize,
) -> Option<Vec<Tagged>> {
    let ife = sctx.if_env?;
    let start = ife.function_scope.unwrap_or(FunctionScope { local: &ife.registry.functions, parent: None });
    let (scope, function) = start.find(name, &ife.viewport)?;
    let env = Env { sctx, depth, function: name, invocation: crate::random_fn::invocation_key() };
    // Arguments are substituted where they are written.
    let args = split_args(args);
    if args.len() > function.params.len() {
        return None;
    }
    if function.params.iter().skip(args.len()).any(|p| p.default.is_none()) {
        return None;
    }
    let args: Vec<Option<Vec<Tagged>>> = args.iter().map(|a| env.substitute(a, get_var)).collect();

    // What the body inherits is the caller's, read before this call's own names exist.
    let mut names: Vec<&str> = Vec::new();
    for value in function.values() {
        inherit_calls(value, &mut names);
    }
    if function.values().any(has_inherit_keyword) {
        names.extend(function.params.iter().map(|p| p.name.as_str()));
        names.extend(function.body.iter().map(|d| d.name.as_str()).filter(|n| *n != "result"));
    }
    names.sort_unstable();
    names.dedup();
    let inherited: Vec<(String, Option<ResolvedVar>)> = names.into_iter().map(|n| (n.to_owned(), get_var(n))).collect();

    let guard = CallGuard::enter(function)?;
    let mut body = sctx.child();
    body.if_env = Some(crate::if_fn::IfEnv { function_scope: Some(scope), ..ife });
    let env = Env { sctx: &body, ..env };
    CALLS.with(|c| {
        if let Some(call) = c.borrow_mut().get_mut(guard.0) {
            call.inherited = inherited;
        }
    });
    let mut params = Frame { vars: Vec::new(), resolving: Vec::new(), depth: guard.0 };
    let mut args = args.into_iter();
    for p in &function.params {
        let given = args.next().flatten().and_then(|a| env.typed(&p.name, &p.syntax, untag(a)));
        let state = match (given, &p.default) {
            (Some(value), _) => State::Done(Some(value)),
            (None, Some(default)) => State::Pending(default.clone()),
            (None, None) => State::Done(None),
        };
        params.vars.push(Var { name: p.name.clone(), syntax: p.syntax.clone(), state, cyclic: false });
    }
    params.resolve_all(&env, get_var);

    // The declarations that apply, the last of a name winning.
    let mut result: Option<&[Token]> = None;
    let mut locals = Frame { vars: Vec::new(), resolving: Vec::new(), depth: guard.0 };
    for d in &function.body {
        if !d.guards.iter().all(|g| match g {
            Guard::Media(m) => m.matches(&ife.viewport),
            Guard::Container(c) => ife.container.is_some_and(|matches| matches(c)),
        }) {
            continue;
        }
        if d.name == "result" {
            result = Some(&d.value);
            continue;
        }
        let syntax = function.params.iter().find(|p| p.name == d.name).map_or(Syntax::Universal, |p| p.syntax.clone());
        let var = Var { name: d.name.clone(), syntax, state: State::Pending(d.value.clone()), cyclic: false };
        match locals.vars.iter_mut().find(|v| v.name == d.name) {
            Some(slot) => *slot = var,
            None => locals.vars.push(var),
        }
    }

    let mut declared = Vec::with_capacity(params.vars.len() + locals.vars.len());
    for v in &params.vars {
        let State::Done(value) = &v.state else { continue };
        declared.push(Declared { name: v.name.clone(), syntax: v.syntax.clone(), initial: value.as_ref().map(|v| v.0.clone()) });
    }
    for v in &locals.vars {
        if declared.iter().any(|d| d.name == v.name) {
            continue;
        }
        declared.push(Declared { name: v.name.clone(), syntax: Syntax::Universal, initial: None });
    }
    CALLS.with(|c| {
        if let Some(call) = c.borrow_mut().get_mut(guard.0) {
            call.declared = declared;
        }
    });

    let mut over_params = |n: &str| params.lookup(n, &env, get_var);
    locals.resolve_all(&env, &mut over_params);
    let result = result?;
    let value = {
        let mut get = |n: &str| locals.lookup(n, &env, &mut over_params);
        env.substitute(result, &mut get)?
    };
    if guard.cyclic() {
        return None;
    }
    let (value, taint) = env.typed("result", &function.returns, untag(value))?;
    Some(tag_slice(&value, false, taint.as_deref().map(Vec::as_slice)))
}

#[cfg(test)]
mod tests {
    use crate::ua::tests::{read, El};

    #[test]
    fn function_headers_keep_authored_defaults_until_binding() {
        use super::FunctionSignature;
        use crate::parser::{cssom_rules, RuleContext};

        let source = "--f(--a type(<length> | auto): 2px, --b: {a,b:c}, --empty: , --last) returns <color>";
        let tokens = crate::tokenize(source);
        let header = FunctionSignature::parse(&tokens).unwrap();
        let fields = header.parameters().collect::<Option<Vec<_>>>().unwrap();
        assert_eq!(fields.iter().map(|p| p.name).collect::<Vec<_>>(), ["--a", "--b", "--empty", "--last"]);
        assert_eq!(fields[1].default, Some(crate::tokenize("{a,b:c}").as_slice()));
        assert_eq!(fields[2].default, Some([].as_slice()));
        assert!(fields[3].default.is_none());
        let (bound, _) = header.bind().unwrap();
        assert_eq!(bound[1].default, Some(crate::tokenize("a,b:c")));
        let rule = |head| cssom_rules(&format!("@function {head} {{}}"), RuleContext::Sheet, false);
        assert_eq!(rule(source)[0].prelude, format!("@function {source}"));
        for bad in ["--f(--x, --x)", "--f(--x,)", "--f(--x <length>: red)", "--f() returns"] {
            assert!(FunctionSignature::parse(&crate::tokenize(bad)).and_then(|h| h.bind()).is_none(), "{bad}");
            assert!(rule(bad).is_empty(), "{bad}");
        }
    }

    #[test]
    fn random_keys_belong_to_the_context_that_computes_the_value() {
        let mut engine = crate::StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet("
            @function --f() returns <length> { result: random(property-index-scoped, 1px, 1000px); }
            @function --g() returns <length> { result: random(property-index-scoped, 1px, 1000px); }
            @function --raw() { result: random(property-index-scoped, 1px, 1000px); }
            @function --arg(--x <length>: random(element-scoped, 1px, 1000px)) { result: var(--x); }"));
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        assert!(engine.has_sibling_fn());
        let s = style("width: --f(); height: --f(); top: --g(); left: --raw(); right: --raw()");
        assert_eq!(read(&s, "width"), read(&s, "height"));
        assert_ne!(read(&s, "width"), read(&s, "top"));
        assert_ne!(read(&s, "left"), read(&s, "right"));
        let css = "margin: --arg() --arg()";
        let a = style(css);
        assert_ne!(read(&a, "margin-left"), read(&a, "margin-top"));
        assert_eq!(read(&a, "margin-top"), read(&style(css), "margin-top"));
    }

    #[test]
    fn nested_calls_look_up_the_definition_tree() {
        let mut outer = crate::StyleEngine::new();
        outer.add_author_stylesheet(crate::parse_stylesheet("
            @function --a() { result: 8px; }
            @function --b() { result: --a(); }"));
        let mut inner = crate::StyleEngine::new();
        inner.add_author_stylesheet(crate::parse_stylesheet("
            @function --a() { result: --b(); }
            div { width: --a(); }"));
        inner.adopt_registry(outer.registry(), false);
        let child = inner.compute_style(El("div"), None, &[], Default::default());
        assert_eq!(read(&child, "width"), "8px");
    }

    #[test]
    fn typed_arguments_use_the_invoking_propertys_font() {
        let mut engine = crate::StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet("
            @function --len(--x <length>) returns <length> { result: var(--x); }
            html { font-size: 10px }
            div { font-size: --len(2em); width: --len(2em) }"));
        let root = engine.compute_style(El("html"), None, &[], Default::default());
        let child = engine.compute_style(El("div"), Some(&root), &[], Default::default());
        assert_eq!(read(&child, "font-size"), "20px");
        assert_eq!(read(&child, "width"), "40px");
    }

    #[test]
    fn functions_bind_arguments_type_results_and_break_cycles() {
        let mut engine = crate::StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet(
            "@function --double(--x <length>) returns <length> { result: calc(var(--x) * 2); } \
             @function --pick(--a, --b: 5px) { --c: var(--a); result: var(--c, var(--b)); } \
             @function --loop() { result: --loop(); }"));
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let width = |v: &str| read(&style(&format!("width: {v}")), "width");
        assert_eq!(width("--double(20px)"), "40px");
        assert_eq!(width("--pick(7px)"), "7px");
        assert_eq!(width("--double(red)"), "auto");
        assert_eq!(width("--loop()"), "auto");
        assert_eq!(width("--missing(1px)"), "auto");
    }
}

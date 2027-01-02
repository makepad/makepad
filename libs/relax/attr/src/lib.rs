//! `#[relax(O2)]` / `#[relax(O3)]` / `#[relax(O3, always)]` on a fn or an impl block: the
//! optimisation level Relax (makepad's JIT) compiles those functions at, ahead of their first call
//! on worker threads, so code that is hot before the first frame does not run at the cheapest
//! level (O1). `always`: a call made before the O3 code is ready waits for it. Relax reads the
//! attribute itself; under rustc it changes nothing: the item passes through as written.
//! `#[relax(hot)]`: the time goes here, so the ahead-of-time build optimizes these functions in
//! full. A fn and an impl block take it as written; a module or a crate takes it for everything in
//! it as `#[cfg_attr(relax, relax(hot))]` / `#![cfg_attr(relax, relax(hot))]`, which stable rustc
//! accepts there and which needs no dependency on this crate.
//! `#[relax(keep_reachable)]`: a rare but required path (a GC, a growth path): a trace-shaken
//! export keeps the fn and everything it can call even when the trace never ran it.
//!
//! The verified contracts, written `#[relax::no_panic]`, `#[relax::requires(i < xs.len())]`, ..
//! with this crate as the dependency `relax` (`relax = { package = "relax-attr", .. }`), or
//! `#[cfg_attr(relax, relax::..)]` in a crate with no dependency at all. `makepad check` proves
//! them; Relax reads them itself and never runs these macros. Under rustc:
//!   - the effect directives (`no_panic`, `no_alloc`, `no_alloc_only`, `no_lock`, `no_io`,
//!     `no_net`, `pure`, `bounded_loop`, `realtime`, `rt_audio`, `irq_context`, `ui_thread`,
//!     `lock_rank(N)`, `effect(..)`, `allow_effect(.., reason = "..")`) check the shape of their
//!     arguments and pass the item through as written (their names and effects are Relax's to
//!     check);
//!   - `requires(pred)` checks the predicate's grammar and, in a debug build, asserts it on
//!     entry to the fn; a release build gets the item as written;
//!   - `ensures(pred)` checks the grammar and, in a debug build, asserts it on the returned value
//!     where wrapping the body is sure to keep its meaning (an explicit, owned return type; the
//!     predicate reading only shared references and integers); otherwise it checks nothing.
extern crate proc_macro;
use proc_macro::{Delimiter, Group, Spacing, TokenStream, TokenTree};

mod contracts;

#[proc_macro_attribute]
pub fn relax(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args: Vec<TokenTree> = attr.into_iter().collect();
    match args.as_slice() {
        [TokenTree::Ident(level)] if matches!(level.to_string().as_str(), "O2" | "O3" | "hot") => item,
        [TokenTree::Ident(keep)] if keep.to_string() == "keep_reachable" => item,
        [TokenTree::Ident(level), TokenTree::Punct(comma), TokenTree::Ident(always)]
            if level.to_string() == "O3" && comma.as_char() == ',' && always.to_string() == "always" => item,
        _ => error("expected #[relax(hot)], #[relax(O2)], #[relax(O3)], #[relax(O3, always)] or #[relax(keep_reachable)]", item),
    }
}

fn error(msg: &str, item: TokenStream) -> TokenStream {
    let mut out: TokenStream = format!("::core::compile_error!({msg:?});").parse().unwrap();
    out.extend(item);
    out
}

/// Rust's compound operators, which a joint punct run spells.
const COMPOUND: &[&str] = &["&&", "||", "=>", "<=", ">=", "==", "!=", ">>", "<<", "::", "..", "->"];

/// The attribute's tokens one string each, groups opened and closed in line, a joint punct run
/// split into the longest compound operators (the form Relax's lexer reads).
fn flat(ts: TokenStream, out: &mut Vec<String>) {
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut Vec<String>| {
        let mut rest = run.as_str();
        while !rest.is_empty() {
            let op = COMPOUND.iter().find(|op| rest.starts_with(**op)).map_or(&rest[..1], |op| &rest[..op.len()]);
            out.push(op.to_string());
            rest = &rest[op.len()..];
        }
        run.clear();
    };
    for tt in ts {
        match tt {
            TokenTree::Punct(p) => {
                run.push(p.as_char());
                if p.spacing() == Spacing::Alone { flush(&mut run, out); }
            }
            other => {
                flush(&mut run, out);
                match other {
                    TokenTree::Group(g) => {
                        let (open, close) = match g.delimiter() {
                            Delimiter::Parenthesis => ("(", ")"),
                            Delimiter::Bracket => ("[", "]"),
                            Delimiter::Brace => ("{", "}"),
                            Delimiter::None => ("", ""),
                        };
                        if !open.is_empty() { out.push(open.into()); }
                        flat(g.stream(), out);
                        if !close.is_empty() { out.push(close.into()); }
                    }
                    t => out.push(t.to_string()),
                }
            }
        }
    }
    flush(&mut run, out);
}

fn tokens(attr: TokenStream) -> Vec<String> {
    let mut out = Vec::new();
    flat(attr, &mut out);
    out
}

/// A directive without arguments: the item as written.
fn plain(name: &str, attr: TokenStream, item: TokenStream) -> TokenStream {
    if attr.is_empty() { item } else { error(&format!("`{name}` takes no arguments"), item) }
}

macro_rules! plain_directives {
    ($($name:ident),+ $(,)?) => {$(
        #[proc_macro_attribute]
        pub fn $name(attr: TokenStream, item: TokenStream) -> TokenStream { plain(stringify!($name), attr, item) }
    )+};
}

plain_directives!(no_panic, no_alloc, no_alloc_only, no_lock, no_io, no_net, pure, bounded_loop, realtime, rt_audio, irq_context, ui_thread);

/// `lock_rank(N)`, `N` from 0 to 255.
#[proc_macro_attribute]
pub fn lock_rank(attr: TokenStream, item: TokenStream) -> TokenStream {
    let t = tokens(attr);
    let ok = match t.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [n] | [n, ","] => n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u8>().is_ok(),
        _ => false,
    };
    if ok { item } else { error("lock_rank requires an integer from 0 to 255", item) }
}

fn is_name(s: &str) -> bool {
    s.chars().next().is_some_and(|c| c == '_' || c.is_ascii_alphabetic()) && s.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// `effect(lock, blocking_wait, ..)`: the effects a leaf produces, by name.
#[proc_macro_attribute]
pub fn effect(attr: TokenStream, item: TokenStream) -> TokenStream {
    let t = tokens(attr);
    let mut names = 0;
    let mut expect_name = true;
    for tok in &t {
        if expect_name && is_name(tok) { names += 1; expect_name = false; }
        else if !expect_name && tok == "," { expect_name = true; }
        else { return error("effect takes a list of effect names: effect(lock, blocking_wait)", item); }
    }
    if names == 0 { return error("effect takes a list of effect names: effect(lock, blocking_wait)", item); }
    item
}

/// `allow_effect(effects.., reason = "..")`: an audited exception, whose reason is no empty text.
#[proc_macro_attribute]
pub fn allow_effect(attr: TokenStream, item: TokenStream) -> TokenStream {
    const EXPECTED: &str = "allow_effect requires an effect and a non-empty reason = \"...\"";
    let t = tokens(attr);
    let t: Vec<&str> = t.iter().map(String::as_str).collect();
    let t = t.strip_suffix(&[","]).unwrap_or(&t);
    let Some(at) = t.iter().rposition(|&x| x == "reason") else { return error(EXPECTED, item) };
    let reason = match &t[at..] {
        ["reason", "=", lit] => lit.strip_prefix('r').map(|r| r.trim_matches('#')).unwrap_or(lit),
        _ => return error(EXPECTED, item),
    };
    let text = reason.strip_prefix('"').and_then(|r| r.strip_suffix('"'));
    if at < 2 || t[at - 1] != "," || !is_name(t[0]) || text.is_none_or(|s| s.replace("\\n", "").replace("\\t", "").trim().is_empty()) {
        return error(EXPECTED, item);
    }
    item
}

/// A fn item's parts, as tokens.
struct FnItem {
    /// everything before the parameter list (attributes, visibility, qualifiers, name, generics)
    head: Vec<TokenTree>,
    params: Group,
    /// `-> T` without the arrow; empty for `()`
    ret: Vec<TokenTree>,
    /// the where clause, if any
    where_: Vec<TokenTree>,
    body: Option<Group>,
    /// `const` before `fn`
    is_const: bool,
    /// `const`, `async`, `unsafe` or `extern` before `fn`
    special: bool,
}

fn punct(t: &TokenTree, c: char) -> bool { matches!(t, TokenTree::Punct(p) if p.as_char() == c) }

fn word(t: &TokenTree, w: &str) -> bool { matches!(t, TokenTree::Ident(i) if i.to_string() == w) }

fn parse_fn(item: &TokenStream) -> Option<FnItem> {
    let toks: Vec<TokenTree> = item.clone().into_iter().collect();
    let mut i = 0;
    let mut special = false;
    let mut is_const = false;
    // attributes, visibility and qualifiers up to `fn`
    loop {
        let t = toks.get(i)?;
        if punct(t, '#') { i += 2; continue; }
        if word(t, "fn") { break; }
        if ["const", "async", "unsafe", "extern"].iter().any(|w| word(t, w)) { special = true; }
        is_const |= word(t, "const");
        i += 1;
    }
    i += 2; // `fn` and the name
    let mut depth = 0i32;
    let params = loop {
        let t = toks.get(i)?;
        match t {
            TokenTree::Group(g) if depth == 0 && g.delimiter() == Delimiter::Parenthesis => break g.clone(),
            _ if punct(t, '<') => depth += 1,
            _ if punct(t, '>') && !(i > 0 && punct(&toks[i - 1], '-')) => depth -= 1,
            _ => {}
        }
        i += 1;
    };
    let head = toks[..i].to_vec();
    i += 1;
    let mut ret = Vec::new();
    let mut where_ = Vec::new();
    if toks.get(i).is_some_and(|t| punct(t, '-')) && toks.get(i + 1).is_some_and(|t| punct(t, '>')) {
        i += 2;
        while let Some(t) = toks.get(i) {
            if word(t, "where") || matches!(t, TokenTree::Group(g) if g.delimiter() == Delimiter::Brace && i + 1 == toks.len()) || (punct(t, ';') && i + 1 == toks.len()) { break; }
            ret.push(t.clone());
            i += 1;
        }
    }
    if toks.get(i).is_some_and(|t| word(t, "where")) {
        while let Some(t) = toks.get(i) {
            if matches!(t, TokenTree::Group(g) if g.delimiter() == Delimiter::Brace && i + 1 == toks.len()) || (punct(t, ';') && i + 1 == toks.len()) { break; }
            where_.push(t.clone());
            i += 1;
        }
    }
    let body = match toks.get(i)? {
        TokenTree::Group(g) if g.delimiter() == Delimiter::Brace && i + 1 == toks.len() => Some(g.clone()),
        t if punct(t, ';') && i + 1 == toks.len() => None,
        _ => return None,
    };
    Some(FnItem { head, params, ret, where_, body, is_const, special })
}

/// How an ensures check may read a parameter after the body ran: a shared reference or an
/// integer, bound without `mut`, reads the same as on entry.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ParamClass { Stable, Other }

fn param_classes(params: &Group) -> Vec<(String, ParamClass)> {
    let toks: Vec<TokenTree> = params.stream().into_iter().collect();
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    let mut pieces = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if punct(t, '<') { depth += 1; }
        if punct(t, '>') && !(i > 0 && punct(&toks[i - 1], '-')) { depth -= 1; }
        if depth == 0 && punct(t, ',') { pieces.push(&toks[start..i]); start = i + 1; }
    }
    pieces.push(&toks[start..]);
    for mut p in pieces {
        while p.first().is_some_and(|t| punct(t, '#')) { p = &p[p.len().min(2)..]; }
        if p.is_empty() { continue; }
        let text: Vec<String> = p.iter().map(|t| t.to_string()).collect();
        let text: Vec<&str> = text.iter().map(String::as_str).collect();
        // `self` shorthands
        match text.as_slice() {
            ["&", "self"] | ["&", "'", _, "self"] => { out.push(("self".into(), ParamClass::Stable)); continue; }
            [.., "self"] => { out.push(("self".into(), ParamClass::Other)); continue; }
            _ => {}
        }
        let Some(colon) = text.iter().position(|&t| t == ":") else { continue };
        let (name, class) = match &text[..colon] {
            [name] => (name.to_string(), true),
            ["mut", name] => (name.to_string(), false),
            _ => continue,
        };
        let ty = &text[colon + 1..];
        let stable = class && match ty {
            ["&", rest @ ..] => rest.first() != Some(&"mut") && !(rest.first() == Some(&"'") && rest.get(2) == Some(&"mut")),
            [t] => matches!(*t, "u8" | "u16" | "u32" | "u64" | "usize" | "i8" | "i16" | "i32" | "i64" | "isize" | "bool"),
            _ => false,
        };
        out.push((name, if stable { ParamClass::Stable } else { ParamClass::Other }));
    }
    out
}

/// Parse a contract attribute's tokens with the shared grammar; the error is E9005, as Relax
/// reports it.
fn contract(name: &str, attr: TokenStream, item: &TokenStream) -> Result<(contracts::Contract, FnItem), TokenStream> {
    debug_assert!(contracts::is_contract_attr(name));
    let t = tokens(attr);
    let r: Vec<&str> = t.iter().map(String::as_str).collect();
    let c = contracts::parse_contract(name, &r).map_err(|e| error(&format!("E9005: invalid `{name}`: {e}"), item.clone()))?;
    let f = parse_fn(item).ok_or_else(|| error(&format!("`{}` applies to a function", c.kind.name()), item.clone()))?;
    Ok((c, f))
}

fn ts(s: &str) -> TokenStream { s.parse().unwrap() }

/// `#[cfg(debug_assertions)] ::core::debug_assert!(cond, "{}", text);`
fn assertion(cond: &str, text: &str) -> TokenStream {
    format!("#[cfg(debug_assertions)] ::core::debug_assert!({cond}, \"{{}}\", {text:?});").parse().unwrap()
}

/// Insert `stmt` at the start of `body`, after its inner attributes and the assertions earlier
/// (outer) `requires` put there, so stacked preconditions run in declaration order.
fn prepend(body: &Group, stmt: TokenStream) -> Group {
    let toks: Vec<TokenTree> = body.stream().into_iter().collect();
    let mut i = 0;
    while toks.get(i).is_some_and(|t| punct(t, '#')) && toks.get(i + 1).is_some_and(|t| punct(t, '!')) { i += 3; }
    // an earlier assertion: `# [cfg(debug_assertions)] : : core : : debug_assert ! (..) ;`
    while toks.get(i).is_some_and(|t| punct(t, '#'))
        && toks.get(i + 1).is_some_and(|t| t.to_string().replace(' ', "") == "[cfg(debug_assertions)]")
        && toks.get(i + 7).is_some_and(|t| word(t, "debug_assert")) {
        i += 11;
    }
    let i = i.min(toks.len());
    let mut out: TokenStream = toks[..i].iter().cloned().collect();
    out.extend(stmt);
    out.extend(toks[i..].iter().cloned());
    let mut g = Group::new(Delimiter::Brace, out);
    g.set_span(body.span());
    g
}

fn rebuild(f: &FnItem, body: Group) -> TokenStream {
    let mut out: TokenStream = f.head.iter().cloned().collect();
    out.extend([TokenTree::Group(f.params.clone())]);
    if !f.ret.is_empty() {
        out.extend("->".parse::<TokenStream>().unwrap());
        out.extend(f.ret.iter().cloned());
    }
    out.extend(f.where_.iter().cloned());
    out.extend([TokenTree::Group(body)]);
    out
}

/// `requires(pred)`: the grammar always; a debug build asserts the predicate on entry.
#[proc_macro_attribute]
pub fn requires(attr: TokenStream, item: TokenStream) -> TokenStream {
    let text = attr.to_string();
    let (c, f) = match contract("requires", attr, &item) { Ok(x) => x, Err(e) => return e };
    // (a const fn could not call `.len()` of every type; a declaration has no body to check)
    let Some(body) = f.body.as_ref().filter(|_| !f.is_const) else { return item };
    let stmt = assertion(&contracts::rust_condition(&c, None), &format!("relax::requires failed: {text}"));
    rebuild(&f, prepend(body, stmt))
}

/// `ensures(pred)`: the grammar always; a debug build checks the returned value when it can.
/// The debug item runs the body as a closure returning the fn's type and checks its value; the
/// release item is the item as written.
#[proc_macro_attribute]
pub fn ensures(attr: TokenStream, item: TokenStream) -> TokenStream {
    let text = attr.to_string();
    let (c, f) = match contract("ensures", attr, &item) { Ok(x) => x, Err(e) => return e };
    let Some(body) = f.body.as_ref() else { return item };
    let ret_text: Vec<String> = f.ret.iter().map(|t| t.to_string()).collect();
    // an owned, named return type: a closure returning it means the same
    let owned = !f.ret.is_empty() && !ret_text.iter().any(|t| matches!(t.as_str(), "&" | "'" | "impl" | "dyn" | "!" | "_"))
        && !f.ret.iter().any(|t| matches!(t, TokenTree::Group(g) if { let s = g.to_string(); s.contains('&') || s.contains('\'') || s.contains("impl ") || s.contains("dyn ") }));
    let inner_attrs = body.stream().into_iter().next().is_some_and(|t| punct(&t, '#'));
    let classes = param_classes(&f.params);
    let binder = c.ret_name().map(str::to_string);
    let stable = c.places().iter().all(|p| Some(p.root.as_str()) == binder.as_deref()
        || classes.iter().find(|(n, _)| *n == p.root).is_none_or(|(_, k)| *k == ParamClass::Stable));
    if f.special || !owned || inner_attrs || !stable {
        return item;
    }
    let ret: TokenStream = f.ret.iter().cloned().collect();
    let name = binder.unwrap_or_else(|| "ret".into());
    let check = assertion(&contracts::rust_condition(&c, Some(&name)), &format!("relax::ensures failed: {text}"));
    let binding = match &c.binder {
        contracts::CBinder::Ok(_) => format!("if let ::core::result::Result::Ok({name}) = &__relax_ret"),
        contracts::CBinder::Some(_) => format!("if let ::core::option::Option::Some({name}) = &__relax_ret"),
        _ => format!("#[allow(unused_variables)] let {name} = &__relax_ret;"),
    };
    // `let __relax_ret: T = (|| -> T { body })(); <binding> { check } __relax_ret`, the body's
    // own tokens (and spans) kept
    let mut closure = ts("|| ->");
    closure.extend(ret.clone());
    closure.extend([TokenTree::Group(body.clone())]);
    let mut block = ts("#[allow(clippy::redundant_closure_call)] let __relax_ret:");
    block.extend(ret);
    block.extend(ts("="));
    block.extend([TokenTree::Group(Group::new(Delimiter::Parenthesis, closure)), TokenTree::Group(Group::new(Delimiter::Parenthesis, TokenStream::new()))]);
    block.extend(ts(";"));
    block.extend(ts(&binding));
    block.extend([TokenTree::Group(Group::new(Delimiter::Brace, check))]);
    block.extend(ts("__relax_ret"));
    let mut wrapped = Group::new(Delimiter::Brace, block);
    wrapped.set_span(body.span());
    let mut out = ts("#[cfg(debug_assertions)]");
    out.extend(rebuild(&f, wrapped));
    out.extend(ts("#[cfg(not(debug_assertions))]"));
    out.extend(item);
    out
}

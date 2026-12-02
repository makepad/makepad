//! Item-level demand for Rust file selection. Collection resolves every loaded
//! item's declaration (ADT fields, impl headers and bounds, constants, trait
//! signatures), so a reached file contributes those names as declarations.
//! A function, method or macro adds its references only once it is used: by
//! name, through its impl's self type and trait, or (inherent methods and
//! trait members) through a member name used by reached code.
use super::*;
use demand::NameSym as Sym;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind { Fn, Decl, Value, Trait, Impl, Use, Macro, Mod, Opaque }

#[derive(Clone)]
pub struct Member {
    pub name: String,
    pub range: (usize, usize),
    pub sig: (usize, usize),
    pub is_fn: bool,
    pub has_body: bool,
    pub nested: Vec<Nested>,
}

/// An item declared inside a function body. Collection (and `check`'s constant
/// evaluation) sees it whenever its file is loaded, used or not.
#[derive(Clone)]
pub struct Nested { pub range: (usize, usize), pub evaluated: bool }

#[derive(Clone)]
pub struct Head {
    /// Qualified self-type candidates; empty for a structural or parameter self type.
    pub selves: Vec<String>,
    /// Qualified trait candidates; empty for an inherent impl.
    pub traits: Vec<String>,
    pub inherent: bool,
}

#[derive(Clone)]
pub struct Item {
    pub module: String,
    pub names: Vec<String>,
    pub kind: Kind,
    pub range: (usize, usize),
    pub header: (usize, usize),
    pub members: Vec<Member>,
    pub head: Option<Head>,
    pub global: bool,
    /// A cold free function's signature is needed now; its body is resolved by
    /// the JIT on first call, using the ordinary deferred-module transaction.
    pub cold: bool,
    pub nested: Vec<Nested>,
}

fn word(src: &[u8], t: &Tok) -> String {
    String::from_utf8_lossy(&src[t.lo as usize..t.hi as usize]).trim_start_matches("r#").to_owned()
}

/// rs_expand's outline_item_end over a token slice: an item ends at a `;`, or
/// after the brace group that closes it (unless an initializer or alias is open).
fn item_end(toks: &[Tok], mut at: usize, hi: usize) -> usize {
    let mut semicolon = false;
    let mut angles = 0i32;
    while at < hi {
        match toks[at].kind {
            T::Lt => angles += 1,
            T::Gt => angles = (angles - 1).max(0),
            T::Shr => angles = (angles - 2).max(0),
            T::KwUse | T::KwStatic | T::KwType => semicolon = true,
            T::Eq if angles == 0 => semicolon = true,
            T::KwFn => semicolon = false,
            T::Semi => return at + 1,
            T::CloseBrace | T::Eof => return at.max(1),
            T::OpenParen | T::OpenBracket => at = demand::close(toks, at),
            T::OpenBrace => {
                at = demand::close(toks, at);
                if !semicolon && angles == 0 { return at + 1; }
            }
            _ => {}
        }
        at += 1;
    }
    hi
}

const GLOBAL_ATTRS: &[&[u8]] = &[b"lang", b"no_mangle", b"export_name", b"link", b"link_section", b"used",
    b"global_allocator", b"alloc_error_handler", b"panic_handler"];

/// Split `toks[lo..hi]` (one module scope) into items; inline modules recurse.
pub fn split(src: &[u8], toks: &[Tok], lo: usize, hi: usize, module: &str, out: &mut Vec<Item>) {
    let mut at = lo;
    while at < hi {
        let kind0 = toks[at].kind;
        if matches!(kind0, T::Semi | T::Eof | T::CloseBrace) { at += 1; continue; }
        let start = at;
        let mut global = false;
        let mut cold = false;
        // Attributes (inner ones are inert at item level).
        while at < hi && toks[at].kind == T::Pound {
            let open = at + 1 + usize::from(toks.get(at + 1).is_some_and(|t| t.kind == T::Not));
            if !toks.get(open).is_some_and(|t| t.kind == T::OpenBracket) { break; }
            let end = demand::close(toks, open);
            cold |= end == open + 2 && &src[toks[open + 1].lo as usize..toks[open + 1].hi as usize] == b"cold";
            global |= toks[open + 1..end.min(hi)].iter().any(|t| GLOBAL_ATTRS.contains(&&src[t.lo as usize..t.hi as usize]));
            at = end + 1;
        }
        if at >= hi { break; }
        let head = at;
        let end = item_end(toks, head, hi).max(head + 1).min(hi);
        // Visibility and qualifiers.
        let mut k = head;
        while k < end {
            match toks[k].kind {
                T::KwPub => {
                    k += 1;
                    if toks.get(k).is_some_and(|t| t.kind == T::OpenParen) { k = demand::close(toks, k) + 1; }
                }
                T::KwUnsafe | T::KwAsync => k += 1,
                T::KwConst if toks.get(k + 1).is_some_and(|t| matches!(t.kind, T::KwFn | T::KwUnsafe | T::KwAsync | T::KwExtern)) => k += 1,
                T::KwExtern if toks.get(k + 1).is_some_and(|t| t.kind == T::Str) && toks.get(k + 2).is_some_and(|t| matches!(t.kind, T::KwFn | T::KwUnsafe)) => k += 2,
                T::KwExtern if toks.get(k + 1).is_some_and(|t| matches!(t.kind, T::KwFn | T::KwUnsafe)) => k += 1,
                T::Ident if matches!(&src[toks[k].lo as usize..toks[k].hi as usize], b"default" | b"auto")
                    && toks.get(k + 1).is_some_and(|t| matches!(t.kind, T::KwFn | T::KwImpl | T::KwTrait | T::KwUnsafe | T::KwType | T::KwConst | T::KwAsync)) => k += 1,
                _ => break,
            }
        }
        let name_after = |i: usize| toks.get(i).filter(|t| matches!(t.kind, T::Ident | T::RawIdent)).map(|t| format!("{module}::{}", word(src, t)));
        let mut item = Item { module: module.to_owned(), names: Vec::new(), kind: Kind::Opaque, range: (start, end),
            header: (start, end), members: Vec::new(), head: None, global, cold, nested: Vec::new() };
        let open_brace = |from: usize| (from..end).find(|&i| toks[i].kind == T::OpenBrace);
        match toks.get(k).map(|t| t.kind) {
            Some(T::KwFn) => {
                item.kind = Kind::Fn;
                item.names.extend(name_after(k + 1));
                if let Some(body) = (k..end).find(|&i| toks[i].kind == T::OpenBrace && demand::close(toks, i) + 1 == end) {
                    item.header = (start, body);
                }
            }
            Some(T::KwStruct | T::KwEnum | T::KwType | T::KwStatic | T::KwConst) => {
                item.kind = if matches!(toks[k].kind, T::KwStatic | T::KwConst) { Kind::Value } else { Kind::Decl };
                // A static's initializer runs when code using the static is built, not at
                // load or signature collection: its header is the type part only, and the
                // initializer's names are loaded on demand (the post-boot loader).
                if toks[k].kind == T::KwStatic {
                    let mut depth = 0i32;
                    if let Some(eq) = (k..end).find(|&i| { match toks[i].kind { T::Lt | T::OpenParen | T::OpenBracket => depth += 1, T::Gt | T::CloseParen | T::CloseBracket => depth -= 1, T::Shr => depth -= 2, _ => {} } depth <= 0 && toks[i].kind == T::Eq }) {
                        item.header = (start, eq);
                    }
                }
                let mut n = k + 1;
                if toks.get(n).is_some_and(|t| t.kind == T::KwMut) { n += 1; }
                item.names.extend(name_after(n));
            }
            Some(T::Ident) if &src[toks[k].lo as usize..toks[k].hi as usize] == b"union" && toks.get(k + 1).is_some_and(|t| t.kind == T::Ident) => {
                item.kind = Kind::Decl;
                item.names.extend(name_after(k + 1));
            }
            Some(T::KwTrait) => {
                item.kind = Kind::Trait;
                item.names.extend(name_after(k + 1));
                if let Some(open) = open_brace(k) {
                    item.header = (start, open);
                    item.members = members(src, toks, open + 1, demand::close(toks, open), module);
                }
            }
            Some(T::KwImpl) => {
                item.kind = Kind::Impl;
                if let Some(open) = open_brace(k) {
                    item.header = (start, open);
                    item.members = members(src, toks, open + 1, demand::close(toks, open), module);
                }
            }
            Some(T::KwUse) => {
                item.kind = Kind::Use;
                let mut uses = Vec::new();
                let semi = (k..end).find(|&i| toks[i].kind == T::Semi).unwrap_or(end);
                super::super::use_tree(&|i| word(src, &toks[i]), toks, k + 1, semi, &[], module, &crate::macros::UseVis::Private, &mut uses);
                item.names.extend(uses.into_iter().filter_map(|u| u.bind).filter(|b| b != "_").map(|b| format!("{module}::{b}")));
            }
            Some(T::KwExtern) if toks.get(k + 1).is_some_and(|t| t.kind == T::KwCrate) => {
                item.kind = Kind::Use;
                let alias = if toks.get(k + 3).is_some_and(|t| t.kind == T::KwAs) { k + 4 } else { k + 2 };
                item.names.extend(name_after(alias));
            }
            Some(T::KwExtern) => {
                // Foreign block: its declarations are resolved with the block.
                item.kind = Kind::Decl;
                if let Some(open) = open_brace(k) {
                    let close = demand::close(toks, open);
                    for i in open + 1..close {
                        if matches!(toks[i].kind, T::KwFn | T::KwStatic | T::KwType) { item.names.extend(name_after(i + 1 + usize::from(toks.get(i + 1).is_some_and(|t| t.kind == T::KwMut)))); }
                    }
                }
            }
            Some(T::KwMod) => {
                item.kind = Kind::Mod;
                item.names.extend(name_after(k + 1));
                if toks.get(k + 2).is_some_and(|t| t.kind == T::OpenBrace) {
                    let close = demand::close(toks, k + 2);
                    let inner = format!("{module}::{}", word(src, &toks[k + 1]));
                    out.push(item);
                    split(src, toks, k + 3, close, &inner, out);
                    at = end;
                    continue;
                }
            }
            Some(T::Ident) if &src[toks[k].lo as usize..toks[k].hi as usize] == b"macro_rules" && toks.get(k + 1).is_some_and(|t| t.kind == T::Not) => {
                item.kind = Kind::Macro;
                item.names.extend(name_after(k + 2));
            }
            _ => {}
        }
        if item.kind == Kind::Impl { item.head = Some(outline_head(src, toks, item.header)); }
        if item.kind == Kind::Fn { item.nested = nested_items(src, toks, item.range); }
        out.push(item);
        at = end;
    }
}

fn members(src: &[u8], toks: &[Tok], lo: usize, hi: usize, module: &str) -> Vec<Member> {
    let mut items = Vec::new();
    split(src, toks, lo, hi, module, &mut items);
    items.into_iter().map(|item| {
        let name = item.names.first().map(|n| n.rsplit("::").next().unwrap_or("").to_owned()).unwrap_or_default();
        let is_fn = item.kind == Kind::Fn;
        let body = if is_fn { (item.range.0..item.range.1).rev().find(|&i| toks[i].kind == T::CloseBrace)
            .map(|close| (item.range.0..close).find(|&i| toks[i].kind == T::OpenBrace && demand::close(toks, i) == close)).flatten() } else { None };
        Member { name, range: item.range, sig: (item.range.0, body.unwrap_or(item.range.1)), is_fn, has_body: body.is_some(), nested: item.nested }
    }).collect()
}

/// Items declared anywhere inside a function's body: statics and named
/// constants (evaluated by `check`), and type declarations (their fields are
/// resolved by collection).
fn nested_items(src: &[u8], toks: &[Tok], range: (usize, usize)) -> Vec<Nested> {
    let Some(open) = (range.0..range.1).find(|&i| toks[i].kind == T::OpenBrace && demand::close(toks, i) + 1 == range.1) else { return Vec::new(); };
    let mut out = Vec::new();
    let mut at = open + 1;
    while at + 1 < range.1 {
        let evaluated = match toks[at].kind {
            T::KwStatic => Some(true),
            T::KwConst if toks.get(at + 2).is_some_and(|t| t.kind == T::Colon) && toks.get(at + 1).is_some_and(|t| matches!(t.kind, T::Ident | T::RawIdent)) => Some(true),
            T::KwStruct | T::KwEnum | T::KwType => Some(false),
            T::Ident if &src[toks[at].lo as usize..toks[at].hi as usize] == b"union" && toks.get(at + 1).is_some_and(|t| t.kind == T::Ident) => Some(false),
            _ => None,
        };
        if let Some(evaluated) = evaluated {
            let end = item_end(toks, at, range.1 - 1).min(range.1 - 1);
            out.push(Nested { range: (at, end), evaluated });
            at = end.max(at + 1);
            continue;
        }
        at += 1;
    }
    out
}

/// Split an impl header during outline expansion, before namespace preparation.
fn outline_head(src: &[u8], toks: &[Tok], header: (usize, usize)) -> Head {
    let (lo, hi) = header;
    let Some(mut at) = (lo..hi).find(|&i| toks[i].kind == T::KwImpl) else { return Head { selves: Vec::new(), traits: Vec::new(), inherent: true } };
    at += 1;
    let mut params = BTreeSet::new();
    if toks.get(at).is_some_and(|t| t.kind == T::Lt) {
        let mut depth = 0i32;
        let mut parameter = true;
        while at < hi {
            match toks[at].kind {
                T::Lt => depth += 1,
                T::Gt => depth -= 1,
                T::Shr => depth -= 2,
                T::Comma if depth == 1 => parameter = true,
                T::Ident | T::RawIdent if depth == 1 && parameter => { params.insert(word(src, &toks[at])); parameter = false; }
                T::Lifetime | T::KwConst if depth == 1 => parameter = false,
                _ => {}
            }
            at += 1;
            if depth <= 0 { break; }
        }
    }
    let end = (at..hi).find(|&i| toks[i].kind == T::KwWhere).unwrap_or(hi);
    // A `for` at angle depth 0 separates the trait from the self type.
    let mut depth = 0i32;
    let mut split_at = None;
    for i in at..end {
        match toks[i].kind {
            T::Lt => depth += 1,
            T::Gt => depth -= 1,
            T::Shr => depth -= 2,
            T::KwFor if depth == 0 => { split_at = Some(i); break; }
            T::OpenParen | T::OpenBracket => {}
            _ => {}
        }
    }
    let path = |from: usize, to: usize| -> Option<Vec<String>> {
        let mut i = from;
        if toks.get(i).is_some_and(|t| t.kind == T::Not) { return None; }
        let mut segs = Vec::new();
        if toks.get(i).is_some_and(|t| t.kind == T::PathSep) { segs.push(String::new()); i += 1; }
        while i < to {
            match toks[i].kind {
                T::Ident | T::RawIdent | T::KwCrate | T::KwSelfValue | T::KwSuper | T::KwSelfType => segs.push(word(src, &toks[i])),
                _ => return None,
            }
            i += 1;
            if i < to && toks[i].kind == T::Lt {
                let mut depth = 0i32;
                while i < to {
                    match toks[i].kind { T::Lt => depth += 1, T::Gt => depth -= 1, T::Shr => depth -= 2, _ => {} }
                    i += 1;
                    if depth <= 0 { break; }
                }
            }
            if i < to && toks[i].kind == T::PathSep { i += 1; continue; }
            break;
        }
        (!segs.is_empty()).then_some(segs)
    };
    let (trait_range, self_range) = match split_at { Some(f) => (Some((at, f)), (f + 1, end)), None => (None, (at, end)) };
    let selves = path(self_range.0, self_range.1)
        .filter(|segs| !(segs.len() == 1 && params.contains(&segs[0])))
        .map(|segs| vec![segs.join("::")]).unwrap_or_default();
    let traits = trait_range.and_then(|(a, b)| path(a, b)).map(|segs| vec![segs.join("::")]).unwrap_or_default();
    Head { selves, traits, inherent: trait_range.is_none() }
}

/// Resolve a file's split impl heads once its crate's namespace is prepared.
pub(crate) fn qualify(names: &demand::Names, ci: usize, items: &mut [Item]) {
    for item in items {
        if let Some(head) = &mut item.head { qualify_head(names, ci, &item.module, head); }
    }
}

/// Resolve the already split paths once the namespace is complete.
fn qualify_head(names: &demand::Names, ci: usize, module: &str, head: &mut Head) {
    let qualify = |path: &str| -> Vec<String> {
        let segs: Vec<String> = path.split("::").map(str::to_owned).collect();
        let own = format!("{module}::{}", segs.join("::"));
        if segs.len() == 1 && names.is_type(&own) { return vec![own]; }
        names.resolve_path(ci, module, &segs).into_iter().filter(|n| !n.contains("::prelude::") || names.is_type(n) || names.is_trait(n)).collect()
    };
    head.selves = head.selves.iter().flat_map(|path| qualify(path)).collect();
    head.traits = head.traits.iter().flat_map(|path| qualify(path)).collect();
}

/// Names reached code can call as members: an identifier after `.` (method
/// call or field), or the last segment of a path that is called (`T::f(`,
/// `T::f::<..>(`). Module segments of a path are not members.
pub fn member_names(names: &demand::Names, src: &[u8], toks: &[Tok], out: &mut Vec<Sym>, cache: &mut demand::SymCache) {
    let text = |t: &Tok| std::str::from_utf8(&src[t.lo as usize..t.hi as usize]).map_or("\u{fffd}", |s| s.trim_start_matches("r#"));
    for (i, t) in toks.iter().enumerate() {
        // `dyn Trait`: a vtable needs every method of each implementation.
        if t.kind == T::KwDyn {
            let mut at = i + 1;
            let mut last = None;
            while at < toks.len() && matches!(toks[at].kind, T::Ident | T::RawIdent | T::PathSep | T::KwCrate | T::KwSuper | T::KwSelfValue) {
                if matches!(toks[at].kind, T::Ident | T::RawIdent) { last = Some(text(&toks[at])); }
                at += 1;
            }
            if let Some(last) = last { out.push(names.sym(cache, &format!("dyn {last}"))); }
            continue;
        }
        if !matches!(t.kind, T::Ident | T::RawIdent) || i == 0 { continue; }
        let member = match toks[i - 1].kind {
            T::Dot => true,
            T::PathSep => match toks.get(i + 1).map(|t| t.kind) {
                Some(T::OpenParen) => true,
                Some(T::PathSep) => toks.get(i + 2).is_some_and(|t| t.kind == T::Lt),
                _ => false,
            },
            _ => false,
        };
        if member { out.push(names.sym(cache, text(t))); }
    }
}

#[derive(Clone)]
pub struct FileInput<'a> {
    pub ci: usize,
    pub path: &'a str,
    pub module: &'a str,
    pub index: &'a FileIndex,
    pub surface: Option<(&'a [u8], &'a [Tok])>,
    pub eager_bodies: Option<&'a BTreeSet<u32>>,
    pub items: Arc<Vec<Item>>,
    /// Every item is used once the file is reached (unindexed body impls,
    /// unexpanded item macros, an opaque module scope).
    pub force: bool,
    pub root: bool,
}

impl FileInput<'_> {
    fn tokens(&self) -> Option<(&[u8], &[Tok])> {
        self.surface
    }
    fn eager(&self) -> Option<&BTreeSet<u32>> {
        self.eager_bodies
    }
}

/// Equality of the planner's token transfer, ignoring literal values and byte
/// offsets. Reference lookup and member discovery observe literal *kinds*, not
/// their values. Keep eager-body markers relative to tokens, not source bytes.
pub(super) fn same_transfer(a: (&[u8], &[Tok], Option<&BTreeSet<u32>>), b: (&[u8], &[Tok], Option<&BTreeSet<u32>>)) -> bool {
    a.1.len() == b.1.len() && a.1.iter().zip(b.1).all(|(at, bt)| {
        let (alo, blo) = (at.lo, bt.lo);
        at.kind == bt.kind
            && (at.kind != T::OpenBrace || a.2.is_some_and(|s| s.contains(&alo)) == b.2.is_some_and(|s| s.contains(&blo)))
            && (matches!(at.kind, T::Str | T::RawStr | T::Int | T::Float | T::Char | T::Byte)
                || a.0[at.lo as usize..at.hi as usize] == b.0[bt.lo as usize..bt.hi as usize])
    })
}

pub struct Closure {
    pub reached: Vec<bool>,
    pub reasons: Vec<(String, String)>,
    pub items: usize,
    pub used_items: usize,
    /// RELAX_ITEMS_TRACE only: per reached file, the file whose evaluated
    /// reference first produced the name/member that reached it, and that key.
    pub parents: Vec<Option<(Option<usize>, String)>>,
}

#[path = "rs_closure.rs"]
mod rs_closure;
pub use rs_closure::closure;

use crate::crate_image::{Codec, Decode, fields};
fields!(Member, name, range, sig, is_fn, has_body, nested);
fields!(Nested, range, evaluated);
fields!(Head, selves, traits, inherent);
fields!(Item, module, names, kind, range, header, members, head, global, cold, nested);
impl Codec for Kind {
    fn put(&self, w: &mut Vec<u8>) { (*self as u8).put(w); }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(match u8::get(r)? {
            0 => Self::Fn, 1 => Self::Decl, 2 => Self::Value, 3 => Self::Trait,
            4 => Self::Impl, 5 => Self::Use, 6 => Self::Macro, 7 => Self::Mod,
            8 => Self::Opaque, _ => return None,
        })
    }
}

use crate::crate_image::strings::{self, Pack};
strings::fields!(Member, name, range, sig, is_fn, has_body, nested);
strings::fields!(Nested, range, evaluated);
strings::fields!(Head, selves, traits, inherent);
strings::fields!(Item, module, names, kind, range, header, members, head, global, cold, nested);
impl Pack for Kind {
    fn pack(&self, w: &mut Vec<u8>, _: &mut strings::Strings) { self.put(w); }
    fn unpack(r: &mut Decode<'_>, _: &[String]) -> Option<Self> { Self::get(r) }
    fn plain_size(&self) -> usize { 1 }
}

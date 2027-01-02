//! Boot metadata for an all-or-nothing crate restore. Arrays live in separate mapped front
//! images; this compact, checked encoding owns only strings and loader/macro bookkeeping.
//! Hash maps are written in key order; vectors retain their semantic load/definition order.
use crate::fxhash::{HashMap, HashSet};
use crate::{
    macros::*,
    parser::{LazyCtx, ParsedFile},
    preload::CrateAhead,
    program::FilePrep,
};
use std::sync::Arc;

// Collected modules store the restricting module of a single import beside its flags.
pub const VERSION: u32 = 34;

pub(crate) mod strings;

pub trait Codec: Sized {
    fn put(&self, w: &mut Vec<u8>);
    fn get(r: &mut Decode<'_>) -> Option<Self>;
}
pub struct Decode<'a> {
    pub bytes: &'a [u8],
    depth: usize,
}
impl<'a> Decode<'a> {
    pub fn new(bytes: &'a [u8]) -> Self { Self { bytes, depth: 0 } }
    pub fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let x = self.bytes.get(..n)?;
        self.bytes = &self.bytes[n..];
        Some(x)
    }
}
pub fn encode<T: Codec>(x: &T) -> Vec<u8> {
    let _mem = crate::memstat::tag(crate::memstat::Tag::FrontRecord);
    let mut b = Vec::new();
    x.put(&mut b);
    b
}
pub fn decode<T: Codec>(b: &[u8]) -> Option<T> {
    let mut r = Decode { bytes: b, depth: 0 };
    let x = T::get(&mut r)?;
    r.bytes.is_empty().then_some(x)
}
macro_rules! num {
    ($($t:ty),*) => {$ (impl Codec for $t {
        fn put(&self, w: &mut Vec<u8>) { w.extend_from_slice(&self.to_le_bytes()); }
        fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Self::from_le_bytes(r.take(std::mem::size_of::<Self>())?.try_into().ok()?)) }
    })*};
}
num!(u8, u16, u32, u64, u128, i128);
impl Codec for bool {
    fn put(&self, w: &mut Vec<u8>) {
        (*self as u8).put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        match u8::get(r)? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
}
impl Codec for usize {
    fn put(&self, w: &mut Vec<u8>) {
        u32::try_from(*self).expect("front metadata length").put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(u32::get(r)? as usize)
    }
}
impl Codec for String {
    fn put(&self, w: &mut Vec<u8>) {
        self.len().put(w);
        w.extend_from_slice(self.as_bytes());
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let n = usize::get(r)?;
        String::from_utf8(r.take(n)?.to_vec()).ok()
    }
}
impl<T: Codec> Codec for Vec<T> {
    fn put(&self, w: &mut Vec<u8>) {
        self.len().put(w);
        for x in self {
            x.put(w);
        }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let n = usize::get(r)?;
        if n > r.bytes.len() || r.depth >= 256 {
            return None;
        }
        r.depth += 1;
        let v = (0..n).map(|_| T::get(r)).collect();
        r.depth -= 1;
        v
    }
}
impl<T: Codec> Codec for Option<T> {
    fn put(&self, w: &mut Vec<u8>) {
        self.is_some().put(w);
        if let Some(x) = self {
            x.put(w);
        }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(if bool::get(r)? { Some(T::get(r)?) } else { None })
    }
}
impl<T: Codec> Codec for Arc<T> {
    fn put(&self, w: &mut Vec<u8>) {
        (**self).put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Arc::new(T::get(r)?))
    }
}
impl<T: Codec> Codec for Box<T> {
    fn put(&self, w: &mut Vec<u8>) {
        (**self).put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Box::new(T::get(r)?))
    }
}
impl<A: Codec, B: Codec> Codec for (A, B) {
    fn put(&self, w: &mut Vec<u8>) {
        self.0.put(w);
        self.1.put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some((A::get(r)?, B::get(r)?))
    }
}
impl<K: Codec + Ord + std::hash::Hash, V: Codec> Codec for HashMap<K, V> {
    fn put(&self, w: &mut Vec<u8>) {
        let mut v: Vec<_> = self.iter().collect();
        v.sort_by(|a, b| a.0.cmp(b.0));
        v.len().put(w);
        for (k, v) in v {
            k.put(w);
            v.put(w);
        }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Vec::<(K, V)>::get(r)?.into_iter().collect())
    }
}
impl<T: Codec + Ord + std::hash::Hash> Codec for HashSet<T> {
    fn put(&self, w: &mut Vec<u8>) {
        let mut v: Vec<_> = self.iter().collect();
        v.sort();
        v.len().put(w);
        for x in v {
            x.put(w);
        }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Vec::<T>::get(r)?.into_iter().collect())
    }
}
impl<T: Codec + Ord> Codec for std::collections::BTreeSet<T> {
    fn put(&self, w: &mut Vec<u8>) {
        self.len().put(w);
        for item in self { item.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Vec::<T>::get(r)?.into_iter().collect()) }
}
macro_rules! fields {
    ($t:ty, $($f:ident),+ $(,)?) => { impl Codec for $t {
        fn put(&self, w: &mut Vec<u8>) { $(self.$f.put(w);)+ }
        fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Self { $($f: Codec::get(r)?,)+ }) }
    }};
}
pub(crate) use fields;
macro_rules! tuple_codec {
    ($($t:ident:$i:tt),+) => { impl<$($t: Codec),+> Codec for ($($t,)+) {
        fn put(&self, w: &mut Vec<u8>) { $(self.$i.put(w);)+ }
        fn get(r: &mut Decode<'_>) -> Option<Self> { Some(($($t::get(r)?,)+)) }
    }};
}
tuple_codec!(A:0, B:1, C:2, D:3, E:4);
tuple_codec!(A:0, B:1, C:2, D:3, E:4, F:5);
impl<K: Codec + Ord, V: Codec> Codec for std::collections::BTreeMap<K, V> {
    fn put(&self, w: &mut Vec<u8>) {
        self.len().put(w);
        for (k, v) in self { k.put(w); v.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Vec::<(K, V)>::get(r)?.into_iter().collect()) }
}
impl Codec for crate::lexer::Tok {
    fn put(&self, w: &mut Vec<u8>) {
        let Self { kind, lo, hi } = *self;
        kind.put(w); lo.put(w); hi.put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Self { kind: Codec::get(r)?, lo: Codec::get(r)?, hi: Codec::get(r)? })
    }
}
// RuleInput is only a parse cache; keep the image format and semantic hashes unchanged.
impl Codec for MacroDef {
    fn put(&self, w: &mut Vec<u8>) {
        self.name.put(w); self.krate.put(w); self.exported.put(w); self.rules.put(w);
        self.builtin.put(w); self.def_file.put(w); self.def_pos.put(w); self.scope_pos.put(w); self.def_mod.put(w); self.edition.put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Self { name: Codec::get(r)?, krate: Codec::get(r)?, exported: Codec::get(r)?, rules: Codec::get(r)?,
            builtin: Codec::get(r)?, def_file: Codec::get(r)?, def_pos: Codec::get(r)?, scope_pos: Codec::get(r)?, def_mod: Codec::get(r)?, edition: Codec::get(r)?, input: None })
    }
}
impl UseVis {
    pub(crate) fn tag(&self) -> u8 {
        match self { Self::Private => 0, Self::Pub => 1, Self::Crate => 2, Self::Super => 3, Self::In(_) => 4 }
    }
    pub(crate) fn from_tag(tag: u8, path: impl FnOnce() -> Option<Vec<String>>) -> Option<Self> {
        Some(match tag {
            0 => Self::Private, 1 => Self::Pub, 2 => Self::Crate, 3 => Self::Super,
            4 => Self::In(path()?), _ => return None,
        })
    }
}
impl Codec for UseVis {
    fn put(&self, w: &mut Vec<u8>) {
        w.push(self.tag());
        if let Self::In(path) = self { path.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Self::from_tag(u8::get(r)?, || Vec::<String>::get(r))
    }
}
fields!(ExpUse, path, vis);
fields!(UseItem, module, path, bind, vis);
fields!(ModItem, pos, end, macro_use, vis);
fields!(LazyCtx, krate, path, module_path, mods, s2_fmt);
/// Tags 0 and 1 retain the plain Option encoding. Tag 2 carries a length-prefixed
/// LZ4 frame of a present context, so a mapped file can test presence without inflating.
impl Codec for crate::parser::FileLazy {
    fn put(&self, w: &mut Vec<u8>) {
        if let Some(bytes) = self.image() { w.extend_from_slice(bytes); return; }
        let Some(ctx) = self.as_ref() else { w.push(0); return };
        let start = w.len();
        w.push(1);
        ctx.put(w);
        let raw = &w[start + 1..];
        let frame = crate::lz4::compress_framed(raw);
        if frame.len() + 4 < raw.len() {
            w.truncate(start);
            w.push(2);
            frame.len().put(w);
            w.extend_from_slice(&frame);
        }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(read_lazy(r)?.into()) }
}

pub(crate) fn read_lazy(r: &mut Decode<'_>) -> Option<Option<Box<LazyCtx>>> {
    Some(match u8::get(r)? {
        0 => None,
        1 => Some(Box::new(LazyCtx::get(r)?)),
        2 => {
            let n = usize::get(r)?;
            let raw = crate::lz4::decompress_framed(r.take(n)?, u32::MAX as usize)?;
            Some(Box::new(decode(&raw)?))
        }
        _ => return None,
    })
}
fields!(FilePrep, idents, blocks, lines);
fields!(crate::preload::FileIndex, ci, path, module, names, glob_names, impls, blankets, force);
impl Codec for crate::preload::DemandImage {
    fn put(&self, w: &mut Vec<u8>) {
        self.graph.put(w); self.fingerprint.put(w); self.inputs.put(w); self.probes.put(w);
        self.late_inputs.put(w); self.files.put(w); self.reached.put(w); self.opaque_crates.put(w);
        self.eager_prefix.put(w); self.parts.put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Self { graph: Codec::get(r)?, fingerprint: Codec::get(r)?, inputs: Codec::get(r)?, probes: Codec::get(r)?,
            late_inputs: Codec::get(r)?, files: Codec::get(r)?, reached: Codec::get(r)?, opaque_crates: Codec::get(r)?,
            eager_prefix: Codec::get(r)?, parts: Codec::get(r)?, recording: None })
    }
}
impl Codec for crate::lexer::T {
    fn put(&self, w: &mut Vec<u8>) {
        (*self as u8).put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let n = u8::get(r)?;
        if n > Self::LazyBody as u8 {
            return None;
        }
        Some(unsafe { std::mem::transmute::<u8, Self>(n) })
    }
}
impl Codec for Frag {
    fn put(&self, w: &mut Vec<u8>) {
        (*self as u8).put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(match u8::get(r)? {
            0 => Self::Expr,
            1 => Self::Ident,
            2 => Self::Ty,
            3 => Self::Tt,
            4 => Self::Pat,
            5 => Self::PatParam,
            6 => Self::Path,
            7 => Self::Literal,
            8 => Self::Block,
            9 => Self::Item,
            10 => Self::Stmt,
            11 => Self::Vis,
            12 => Self::Lifetime,
            13 => Self::Meta,
            14 => Self::Expr2021,
            _ => return None,
        })
    }
}
/// The rules by content: per arm its matcher and body nodes, each token with its kind, text and
/// position. No offset into a `RuleSet`'s arrays is written, so equal rules have equal bytes.
impl Codec for RuleSet {
    fn put(&self, w: &mut Vec<u8>) {
        self.arms().len().put(w);
        for arm in self.arms() {
            put_matcher(self, arm.matcher, w);
            put_body(self, arm.body, w);
        }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let n = usize::get(r)?;
        if n > r.bytes.len() { return None; }
        let mut b = RuleBuilder::default();
        for _ in 0..n {
            let matcher = get_matcher(&mut b, r)?;
            let body = get_body(&mut b, r)?;
            b.arm(matcher, body);
        }
        Some(b.finish())
    }
}
fn put_text(text: &str, w: &mut Vec<u8>) {
    text.len().put(w);
    w.extend_from_slice(text.as_bytes());
}
fn get_text<'a>(r: &mut Decode<'a>) -> Option<&'a str> {
    let n = usize::get(r)?;
    std::str::from_utf8(r.take(n)?).ok()
}
fn put_tok(rules: &RuleSet, t: u32, w: &mut Vec<u8>) {
    rules.tok(t).kind.put(w);
    put_text(rules.tok_text(t), w);
    rules.tok(t).pos.put(w);
}
fn get_tok(b: &mut RuleBuilder, r: &mut Decode<'_>) -> Option<u32> {
    let (kind, text, pos) = (Codec::get(r)?, get_text(r)?, Codec::get(r)?);
    Some(b.tok(kind, text, pos))
}
fn put_sep(rules: &RuleSet, sep: Option<u32>, w: &mut Vec<u8>) {
    sep.is_some().put(w);
    if let Some(t) = sep { put_tok(rules, t, w); }
}
fn get_sep(b: &mut RuleBuilder, r: &mut Decode<'_>) -> Option<Option<u32>> {
    Some(if bool::get(r)? { Some(get_tok(b, r)?) } else { None })
}
fn put_matcher(rules: &RuleSet, nodes: Nodes, w: &mut Vec<u8>) {
    let nodes = rules.matcher(nodes);
    nodes.len().put(w);
    for n in nodes {
        match *n {
            MNode::Tok(t) => { w.push(0); put_tok(rules, t, w) }
            MNode::Var(name, frag) => { w.push(1); put_text(rules.text(name), w); frag.put(w) }
            MNode::Rep { nodes, sep, op } => { w.push(2); put_matcher(rules, nodes, w); put_sep(rules, sep, w); op.put(w) }
            MNode::Group { open, close, nodes } => { w.push(3); put_tok(rules, open, w); put_tok(rules, close, w); put_matcher(rules, nodes, w) }
        }
    }
}
fn get_matcher(b: &mut RuleBuilder, r: &mut Decode<'_>) -> Option<Nodes> {
    let n = usize::get(r)?;
    if n > r.bytes.len() || r.depth >= 256 { return None; }
    r.depth += 1;
    let begin = b.begin_matcher();
    for _ in 0..n {
        let node = match u8::get(r)? {
            0 => MNode::Tok(get_tok(b, r)?),
            1 => MNode::Var(b.text(get_text(r)?), Codec::get(r)?),
            2 => MNode::Rep { nodes: get_matcher(b, r)?, sep: get_sep(b, r)?, op: Codec::get(r)? },
            3 => MNode::Group { open: get_tok(b, r)?, close: get_tok(b, r)?, nodes: get_matcher(b, r)? },
            _ => return None,
        };
        b.matcher_node(node);
    }
    r.depth -= 1;
    Some(b.end_matcher(begin))
}
fn put_body(rules: &RuleSet, nodes: Nodes, w: &mut Vec<u8>) {
    let nodes = rules.body(nodes);
    nodes.len().put(w);
    for n in nodes {
        match *n {
            TNode::Tok(t) => { w.push(0); put_tok(rules, t, w) }
            TNode::Var { name, pos, .. } => { w.push(1); put_text(rules.text(name), w); pos.put(w) }
            TNode::Rep { nodes, sep, op } => { w.push(2); put_body(rules, nodes, w); put_sep(rules, sep, w); op.put(w) }
            TNode::Group { open, close, nodes } => { w.push(3); put_tok(rules, open, w); put_tok(rules, close, w); put_body(rules, nodes, w) }
            TNode::Crate => w.push(4),
        }
    }
}
fn get_body(b: &mut RuleBuilder, r: &mut Decode<'_>) -> Option<Nodes> {
    let n = usize::get(r)?;
    if n > r.bytes.len() || r.depth >= 256 { return None; }
    r.depth += 1;
    let begin = b.begin_body();
    for _ in 0..n {
        let node = match u8::get(r)? {
            0 => TNode::Tok(get_tok(b, r)?),
            1 => {
                let name = b.text(get_text(r)?);
                b.body_var(name, Codec::get(r)?);
                continue;
            }
            2 => TNode::Rep { nodes: get_body(b, r)?, sep: get_sep(b, r)?, op: Codec::get(r)? },
            3 => TNode::Group { open: get_tok(b, r)?, close: get_tok(b, r)?, nodes: get_body(b, r)? },
            4 => TNode::Crate,
            _ => return None,
        };
        b.body_node(node);
    }
    r.depth -= 1;
    Some(b.end_body(begin))
}
impl Codec for CrateMods {
    fn put(&self, w: &mut Vec<u8>) {
        self.root.put(w);
        self.src.put(w);
        self.mods.put(w);
        self.items.put(w);
        self.inner_macro_use.put(w);
        self.uses.put(w);
        self.externs.put(w);
        self.renames.put(w);
        self.recursion_limit.put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Self { root: Codec::get(r)?, src: Codec::get(r)?, mods: Codec::get(r)?, items: Codec::get(r)?, inner_macro_use: Codec::get(r)?, uses: Codec::get(r)?, externs: Codec::get(r)?, renames: Codec::get(r)?, recursion_limit: Codec::get(r)?, ..Default::default() })
    }
}
impl Codec for MacroUse {
    fn put(&self, w: &mut Vec<u8>) {
        self.local.put(w);
        self.uses.put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Self::from_image(Codec::get(r)?, Codec::get(r)?))
    }
}
impl Codec for crate::ast::ItemId {
    fn put(&self, w: &mut Vec<u8>) {
        self.0.put(w)
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Self(u32::get(r)?))
    }
}
impl Codec for crate::ast::BlockId {
    fn put(&self, w: &mut Vec<u8>) {
        self.0.put(w)
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Self(u32::get(r)?))
    }
}
impl CrateAhead {
    fn put_head(&self, w: &mut Vec<u8>) {
        self.inputs.put(w);
        self.probes.put(w);
        self.deferred.put(w);
        self.demand_plan.put(w);
        self.complete.put(w);
    }
    fn put_tail(&self, w: &mut Vec<u8>) {
        self.name.put(w);
        self.defs.put(w);
        self.aliases.put(w);
        self.macro_use.put(w);
        self.mods.put(w);
        self.files.put(w);
    }
}
impl Codec for CrateAhead {
    fn put(&self, w: &mut Vec<u8>) { self.put_head(w); self.put_tail(w); }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Self {
            inputs: Codec::get(r)?,
            probes: Codec::get(r)?,
            deferred: Codec::get(r)?,
            demand_plan: Codec::get(r)?,
            complete: Codec::get(r)?,
            name: Codec::get(r)?,
            defs: Codec::get(r)?,
            aliases: Codec::get(r)?,
            macro_use: Codec::get(r)?,
            mods: Codec::get(r)?,
            files: Codec::get(r)?,
            idx: 0,
            prelexed: Vec::new(),
            image: true,
            valid: true,
        })
    }
}
/// Metadata captured at the exact load_file boundary, before collection can ask for bodies.
/// Kept encoded in Program, so recording does not keep a second macro table alive.
pub struct FileMeta {
    pub path: String,
    pub module: String,
    pub hash: u128,
    /// how the parse this metadata was captured from numbered the file (ParsedFile::numbering):
    /// its lazy bodies and prepared blocks hold that parse's ids, so it is restored over an
    /// image of that parse only (front.rs restore)
    pub numbering: u128,
    pub shared: bool,
    pub edition: u16,
    pub src_len: u32,
    pub token_input: bool,
    pub lazy: crate::parser::FileLazy,
    pub used: MacroUse,
    pub prep: FilePrep,
    /// the parse's macro lookups for a replay (MacroUse::replay_bytes; empty: none): an edited
    /// crate's unchanged file takes its image when they replay in the loader's scope
    pub replay: Blob,
}
fields!(FileMeta, path, module, hash, numbering, shared, edition, src_len, token_input, lazy, used, prep, replay);

/// Bytes, encoded as a length and the bytes (one copy, not a decode per byte)
#[derive(Clone, Default)]
pub struct Blob(pub Vec<u8>);
impl Codec for Blob {
    fn put(&self, w: &mut Vec<u8>) {
        self.0.len().put(w);
        w.extend_from_slice(&self.0);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let n = usize::get(r)?;
        Some(Blob(r.take(n)?.to_vec()))
    }
}
pub fn file_meta(path: &str, module: &str, pf: &ParsedFile, used: &MacroUse, prep: &FilePrep, shared: bool) -> Vec<u8> {
    let _mem = crate::memstat::tag(crate::memstat::Tag::FrontRecord);
    let mut w = Vec::new();
    path.to_string().put(&mut w);
    module.to_string().put(&mut w);
    pf.source_hash(path).put(&mut w);
    pf.numbering().put(&mut w);
    shared.put(&mut w);
    pf.edition.put(&mut w);
    pf.src_len.put(&mut w);
    pf.token_input.put(&mut w);
    pf.lazy.put(&mut w);
    used.put(&mut w);
    prep.put(&mut w);
    Blob(used.replay_bytes().unwrap_or_default()).put(&mut w);
    w
}
/// The program's proc-macro crates by name and fingerprint: what a parse of a file reads of other
/// crates besides the macro lookups a replay checks. None: one's fingerprint is not known.
pub fn proc_fps(crates: impl Iterator<Item = (String, Option<u128>)>) -> Option<u128> {
    let mut v: Vec<(String, u128)> = crates.map(|(n, f)| Some((n, f?))).collect::<Option<_>>()?;
    v.sort();
    let mut h = crate::sip::Sip128::new();
    h.str("proc-macro-deps");
    for (n, f) in &v { h.str(n); h.u128(*f); }
    Some(h.finish128())
}
pub fn file_hash(path: &str, src: &[u8]) -> u128 {
    let mut h = crate::sip::Sip128::new();
    h.str(&crate::dirs::anchored(path));
    h.write(src);
    h.finish128()
}
/// A crate's dependency fingerprints as its fingerprint hashes them: by crate name, each
/// (name, fingerprint) once -- the load adds `extern crate x as y` aliases (and std's crates)
/// to a crate's dependencies, the preload knows only the unit graph's.
pub fn canon_deps(mut named: Vec<(String, u128)>) -> Vec<u128> {
    named.sort();
    named.dedup();
    named.into_iter().map(|x| x.1).collect()
}

/// Same byte stream as stable::crate_fingerprints. Dependency aliases are checked separately
/// in the identity because the historical fingerprint includes only their fingerprints.
pub fn fingerprint(name: &str, root: &str, edition: u16, proc_macro: bool, cfg: &[String], files: impl Iterator<Item = u128>, deps: &[u128], selection_hash: u128) -> u128 {
    let mut h = fingerprint_head(name, root, edition, proc_macro, cfg);
    for f in files {
        h.u128(f);
    }
    h.u128(selection_hash);
    h.u32(deps.len() as u32);
    for d in deps {
        h.u128(*d);
    }
    h.finish128()
}

pub fn fingerprint_head(name: &str, root: &str, edition: u16, proc_macro: bool, cfg: &[String]) -> crate::sip::Sip128 {
    let mut h = crate::sip::Sip128::new();
    h.str("crate");
    h.str(name);
    h.str(&crate::dirs::anchored(root));
    h.u32(edition as u32);
    h.u8(proc_macro as u8);
    let mut cfg = cfg.to_vec();
    cfg.sort();
    h.u32(cfg.len() as u32);
    for c in cfg {
        h.str(&c)
    }
    h
}
pub struct Record {
    pub name: String,
    pub root: String,
    pub edition: u16,
    pub cfg: Vec<String>,
    pub proc_macro: bool,
    pub deps: Vec<(String, String)>,
    pub dep_fps: Vec<u128>,
    pub lazy_auto: bool,
    pub parse_options: u128,
    pub ahead: CrateAhead,
    pub files: Vec<FileMeta>,
    pub selection_hash: u128,
    /// proc_fps of the program's crates loaded when it was recorded (None: one was not known): an
    /// edited dependency changes dep_fps, but a file's parse depends on it only through its macro
    /// lookups (replayed) and proc macros (this)
    pub proc_fps: Option<u128>,
}
// The fields a restore validates come first (RecordHead): the files' paths and hashes, then the
// crate's own inputs and demand selection (CrateAhead's leading fields); the macro and module
// tables and the files' images after them.
impl Codec for Record {
    fn put(&self, w: &mut Vec<u8>) {
        let start = w.len();
        0u32.put(w);
        self.name.put(w); self.root.put(w); self.edition.put(w); self.cfg.put(w); self.proc_macro.put(w);
        self.deps.put(w); self.dep_fps.put(w); self.lazy_auto.put(w); self.parse_options.put(w); self.selection_hash.put(w);
        self.files.len().put(w);
        for f in &self.files { f.path.put(w); f.hash.put(w); }
        self.ahead.put_head(w);
        let head_len = u32::try_from(w.len() - start).expect("front metadata length");
        w[start..start + 4].copy_from_slice(&head_len.to_le_bytes());
        self.ahead.put_tail(w); self.files.put(w); self.proc_fps.put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let len = usize::get(r)?;
        if len.checked_sub(4)? > r.bytes.len() { return None; }
        let (name, root, edition, cfg, proc_macro) = (Codec::get(r)?, Codec::get(r)?, Codec::get(r)?, Codec::get(r)?, Codec::get(r)?);
        let (deps, dep_fps, lazy_auto, parse_options, selection_hash) = (Codec::get(r)?, Codec::get(r)?, Codec::get(r)?, Codec::get(r)?, Codec::get(r)?);
        let _hashes: Vec<(String, u128)> = Codec::get(r)?;
        Some(Self { name, root, edition, cfg, proc_macro, deps, dep_fps, lazy_auto, parse_options, ahead: Codec::get(r)?, files: Codec::get(r)?, selection_hash, proc_fps: Codec::get(r)? })
    }
}
/// What validating a crate's record reads (`decode_record_head`): not its macro and module tables
/// nor its files' images.
pub struct RecordHead {
    pub name: String,
    pub root: String,
    /// its files' paths and source hashes
    pub files: Vec<(String, u128)>,
    pub inputs: Vec<(String, u128)>,
    pub probes: Vec<(String, bool)>,
    pub deferred: Vec<String>,
    pub demand_plan: u128,
    pub complete: bool,
}
pub fn decode_record_head(b: &[u8]) -> Option<RecordHead> {
    let len = u32::from_le_bytes(*b.first_chunk::<4>()?) as usize;
    let r = &mut Decode::new(b.get(4..len)?);
    let (name, root) = (String::get(r)?, String::get(r)?);
    u16::get(r)?; Vec::<String>::get(r)?; bool::get(r)?; Vec::<(String, String)>::get(r)?; Vec::<u128>::get(r)?; bool::get(r)?; u128::get(r)?; u128::get(r)?;
    let files = Codec::get(r)?;
    let head = RecordHead { name, root, files, inputs: Codec::get(r)?, probes: Codec::get(r)?, deferred: Codec::get(r)?, demand_plan: Codec::get(r)?, complete: Codec::get(r)? };
    r.bytes.is_empty().then_some(head)
}
impl Record {
    pub fn file_hashes(&self) -> Vec<u128> {
        self.files.iter().map(|f| f.hash).collect()
    }
}
pub struct CrateImage {
    pub selection_hash: u128,
    pub fingerprint: u128,
    pub ahead: CrateAhead,
    pub files: Vec<(String, crate::preload::Preparsed)>,
    /// the record validated (sources, probes, identity unchanged) but its file images are not
    /// all in its store: the crate is parsed, its
    /// fingerprint lets dependents restore
    pub fp_only: bool,
}
/// The compiler owns store discovery and mappings; the front end owns scheduling and replay.
pub struct DemandParts {
    /// The plan that recorded these parts reached every file of the last crate (lazy.rs selected_prefix).
    pub last_selected: bool,
    pub valid: Vec<bool>,
    pub load: Arc<dyn Fn() -> Vec<Option<Arc<crate::preload::DemandPart>>> + Send + Sync>,
}

/// A checked range in a section of an existing per-crate front image. Planning
/// streams that differ from parser streams use their own image in that store.
#[derive(Clone)]
pub struct DemandSlice {
    pub image: u128,
    pub start: usize,
    pub len: usize,
    pub hash: u128,
}
fields!(DemandSlice, image, start, len, hash);

// Within a demand-front image, sections 1 and 2 were raw source and native Tok.
// Separate section IDs preserve both that representation and normal file-image source reuse.
const DEMAND_SRC: u32 = 1;
const DEMAND_TOKS: u32 = 2;
const DEMAND_DELTA: u32 = 4;
const DEMAND_DELTA_LZ4: u32 = 5;
const DEMAND_SRC_LZ4: u32 = 6;

/// Span starts can move backwards in expanded or reordered scans. A wrapping u32 gap from
/// the preceding end preserves those positions as well as the usual zero- or one-byte gap.
pub fn demand_surface_image<'a>(src: &'a [u8], toks: &'a [crate::lexer::Tok]) -> crate::image::Writer<'a> {
    let mut image = crate::image::Writer::default();
    // Each image section occupies a whole number of 8-byte units on disk.
    let units = |len: usize| len.div_ceil(8);
    let compressed = (!src.is_empty()).then(|| crate::lz4::compress_block(src));
    if let Some(compressed) = compressed.filter(|bytes| units(bytes.len()) < units(src.len())) {
        image.add_bytes(DEMAND_SRC_LZ4, compressed);
    } else {
        image.add(DEMAND_SRC, src);
    }

    let mut rows = Vec::with_capacity(toks.len() * 3);
    let mut previous_end: u32 = 0;
    for t in toks {
        rows.push(t.kind as u8);
        strings::put_var(&mut rows, u64::from(t.lo.wrapping_sub(previous_end)));
        strings::put_var(&mut rows, u64::from(t.hi.wrapping_sub(t.lo)));
        previous_end = t.hi;
    }
    let raw_len = std::mem::size_of_val(toks);
    let compressed = crate::lz4::compress_framed(&rows);
    if units(compressed.len()) < units(rows.len().min(raw_len)) {
        image.add_bytes(DEMAND_DELTA_LZ4, compressed);
    } else if units(rows.len()) < units(raw_len) {
        image.add_bytes(DEMAND_DELTA, rows);
    } else {
        image.add(DEMAND_TOKS, toks);
    }
    image
}

impl DemandSlice {
    pub(crate) fn read_source(&self, image: &crate::image::Reader) -> Option<crate::preload::ScanBytes> {
        use crate::preload::ScanBytes;
        if let Some(raw) = image.bytes(0, DEMAND_SRC) {
            return Some(ScanBytes::Mapped(raw.get(self.start..self.start.checked_add(self.len)?)?));
        }
        // Compressed fallback sections always contain the whole scan.
        if self.start != 0 { return None; }
        crate::lz4::decompress_block(image.bytes(0, DEMAND_SRC_LZ4)?, self.len).map(ScanBytes::Owned)
    }

    pub(crate) fn read_tokens(&self, image: &crate::image::Reader, src_len: usize) -> Option<crate::arena::Arena<crate::lexer::Tok>> {
        use crate::{arena::Arena, lexer::{T, Tok}};
        if let Some(raw) = image.slice::<Tok>(1, DEMAND_TOKS) {
            let slice = raw.get(self.start..self.start.checked_add(self.len)?)?;
            if slice.iter().any(|t| t.lo > t.hi || t.hi as usize > src_len) { return None; }
            return Some(Arena::Mapped(slice));
        }
        // A main file stores four-byte packed words. Its checksum and full image identity
        // were verified before this reader was opened. Demand planning owns the unpacked
        // prefix, just as it owns a decoded delta stream.
        if let Some(words) = image.slice::<u32>(1, DEMAND_TOKS) {
            let packed = crate::packed::PackedToks::mapped(words)?;
            if self.start.checked_add(self.len)? > packed.len() { return None; }
            let mut out = Vec::new();
            out.try_reserve_exact(self.len).ok()?;
            for token in packed.iter_from(self.start).take(self.len) {
                if token.lo > token.hi || token.hi as usize > src_len { return None; }
                out.push(token);
            }
            return Some(Arena::from(out));
        }
        if self.start != 0 { return None; }
        // Each token uses one kind byte and two u32 varints of one to five bytes each.
        let max_bytes = self.len.saturating_mul(11);
        let expanded;
        let rows = if let Some(rows) = image.bytes(1, DEMAND_DELTA) {
            rows
        } else {
            expanded = crate::lz4::decompress_framed(image.bytes(1, DEMAND_DELTA_LZ4)?, max_bytes)?;
            &expanded
        };
        if self.len > rows.len() / 3 || rows.len() > max_bytes { return None; }
        let mut r = Decode::new(rows);
        let mut toks = Vec::new();
        toks.try_reserve_exact(self.len).ok()?;
        let mut previous_end: u32 = 0;
        for _ in 0..self.len {
            let kind = T::get(&mut r)?;
            let gap = u32::try_from(strings::get_var(&mut r)?).ok()?;
            let len = u32::try_from(strings::get_var(&mut r)?).ok()?;
            let lo = previous_end.wrapping_add(gap);
            let hi = lo.checked_add(len)?;
            if hi as usize > src_len { return None; }
            toks.push(Tok { kind, lo, hi });
            previous_end = hi;
        }
        r.bytes.is_empty().then_some(Arena::Owned(toks))
    }
}

pub fn demand_token_hash(toks: &[crate::lexer::Tok]) -> u128 {
    let mut h = crate::sip::Sip128::new();
    h.str("demand-tokens-v2");
    // 9 bytes a token, written in blocks (one `write` per token field made the hash a
    // per-byte tail loop)
    let mut block = [0u8; 9 * 256];
    for chunk in toks.chunks(256) {
        for (i, t) in chunk.iter().enumerate() {
            let (kind, lo, hi) = (t.kind as u8, t.lo, t.hi);
            let at = i * 9;
            block[at] = kind;
            block[at + 1..at + 5].copy_from_slice(&lo.to_le_bytes());
            block[at + 5..at + 9].copy_from_slice(&hi.to_le_bytes());
        }
        h.write(&block[..chunk.len() * 9]);
    }
    h.finish128()
}

pub trait DemandWriter {
    fn store_name(&self) -> &str;
    fn surface(&mut self, path: &str, hash: u128, src: &[u8], toks: &[crate::lexer::Tok]) -> Option<(DemandSlice, DemandSlice)>;
    fn definition(&mut self, def: &MacroDef) -> Option<(u128, usize)>;
}
/// An edited crate's unchanged files' images (CrateImages::previous_files): the image of the file
/// at (path, source hash) as preparsed at that module path, when one is recorded
pub type PreviousFiles = Arc<dyn Fn(&str, u128, &str) -> Option<crate::preload::Preparsed> + Send + Sync>;

pub trait CrateImages {
    /// Validation is shared only during this immutable preload, never across edits.
    fn begin_load(&self, _crates: &[crate::preload::PreCrate]) {}
    fn end_load(&self) {}
    fn demand_image(&self, _crates: &[crate::preload::PreCrate], _graph: u128) -> Option<Arc<crate::preload::DemandImage>> { None }
    /// The demand plan an earlier load of these crates recorded, when this load can take it as it
    /// is although its inputs changed (PendingPlan::carried): it selected every file of the last
    /// crate and its module probes hold.
    fn carried_demand_image(&self, _crates: &[crate::preload::PreCrate]) -> Option<Arc<crate::preload::DemandImage>> { None }
    fn take_demand_plan(&self, _crates: &[crate::preload::PreCrate]) -> Option<Arc<crate::preload::DemandPlan>> { None }
    fn demand_parts(&self, _crates: &[crate::preload::PreCrate], _graph: u128) -> Option<DemandParts> { None }
    fn crate_image(&self, c: &crate::preload::PreCrate, dep_fps: &[u128]) -> Option<CrateImage>;
    /// A crate that is parsed (no valid image): the images of its files from an earlier record
    /// made with the same identity and dependency fingerprints (`dep_fps`; None: a dependency is
    /// parsed in this load too), with their macro lookups to replay. None: no such record.
    /// `proc_fps`: proc_fps values a record of it can hold now, each over proc-macro crates that
    /// include all it can reach (empty: none known): a record whose dependency fingerprints
    /// differ is taken when its proc_fps is one of them.
    fn previous_files(&self, _c: &crate::preload::PreCrate, _dep_fps: Option<&[u128]>, _proc_fps: &[u128]) -> Option<PreviousFiles> { None }
    /// The proc-macro crates a partial restore kept (not in this load), by name and fingerprint
    fn retained_proc_macros(&self) -> Vec<(String, u128)> { Vec::new() }
    fn crate_image_selected(&self, c: &crate::preload::PreCrate, dep_fps: &[u128], plan: u128, deferred: &[String]) -> Option<CrateImage> {
        self.crate_image(c, dep_fps).filter(|image| image.ahead.demand_plan == plan && image.ahead.deferred == deferred)
    }
}

/// A separate graph record can be replaced even if its last crate is unchanged.
#[derive(Clone)]
pub struct GraphRecipe {
    pub identity: u128,
    /// the same crates in any load order (each crate's recipe with its dependencies by name):
    /// the key of the graph's last load order (cache.rs load_order)
    pub set: u128,
    pub crates: Vec<crate::preload::CrateKey>,
    /// a reordered load's base graph (cache.rs load_order): the graph store its retained demand
    /// parts are read from when this graph is recorded
    pub base: Option<u128>,
}
impl GraphRecipe {
    pub fn new(crates: &[crate::preload::PreCrate]) -> Self {
        let mut h = crate::sip::Sip128::new();
        h.str("eager-front-graph");
        h.u32(VERSION);
        h.u8(crate::parser::lazy_auto() as u8);
        h.u32(crates.len() as u32);
        let mut set: Vec<u128> = Vec::with_capacity(crates.len());
        for c in crates {
            let mut k = crate::sip::Sip128::new();
            for h in [&mut h, &mut k] {
                h.str(&c.name); h.str(&crate::dirs::anchored(&c.root)); h.u32(c.edition as u32);
                h.u128(parse_options(&c.cfg.session.options)); h.u8(c.proc_macro as u8);
                let mut cfg = c.cfg.set.clone(); cfg.sort();
                h.u32(cfg.len() as u32);
                for value in cfg { h.str(&value); }
                h.u32(c.deps.len() as u32);
                for (alias, name) in &c.deps { h.str(alias); h.str(name); }
            }
            h.u32(c.image_deps.len() as u32);
            for d in &c.image_deps { h.u32(*d as u32); }
            for h in [&mut h, &mut k] {
                h.u32(c.image_dep_names.len() as u32);
                for (alias, name) in &c.image_dep_names { h.str(alias); h.str(name); }
            }
            set.push(k.finish128());
        }
        set.sort_unstable();
        let mut s = crate::sip::Sip128::new();
        s.str("front-graph-set");
        s.u32(VERSION);
        s.u8(crate::parser::lazy_auto() as u8);
        s.u32(set.len() as u32);
        for k in set { s.u128(k); }
        Self { identity: h.finish128(), set: s.finish128(), crates: crates.iter().map(|c| c.key()).collect(), base: None }
    }
}

/// One certificate for every authored/schema input and module probe in the graph.
/// ASTs stay in per-file images in the named crate stores; no name index is needed.
pub struct GraphHead {
    pub identity: u128,
    pub crates: Vec<(crate::preload::CrateKey, u128)>,
    pub inputs: Vec<(String, u128)>,
    /// per input (same order): the stat the recorded hash was taken under; None when the input
    /// has none (virtual) or changed too close to `recorded_ns` to trust a stat ("racy")
    pub stamps: Vec<Option<crate::vfs::FileStat>>,
    pub probes: Vec<(String, bool)>,
}

pub struct GraphImage {
    pub head: GraphHead,
    /// Whole-plan selection proof, independent of any one crate's identity.
    pub demand_image: Option<Arc<crate::preload::DemandImage>>,
}
fields!(crate::vfs::FileStat, size, mtime_ns, ctime_ns, ino);
fields!(GraphHead, identity, crates, inputs, stamps, probes);

impl Codec for GraphImage {
    fn put(&self, out: &mut Vec<u8>) {
        let start = out.len();
        0u32.put(out);
        self.head.put(out);
        self.demand_image.is_some().put(out);
        let len = u32::try_from(out.len() - start).expect("front metadata length");
        out[start..start + 4].copy_from_slice(&len.to_le_bytes());
        if let Some(plan) = &self.demand_image { plan.put(out); }
    }

    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let n = usize::get(r)?.checked_sub(4)?;
        let (head, has_plan) = decode::<(GraphHead, bool)>(r.take(n)?)?;
        let demand_image = if has_plan { Some(Codec::get(r)?) } else { None };
        Some(Self { head, demand_image })
    }
}

/// Inputs to parsed files, macro expansion and the collected program. Per-crate
/// cfg sets and dependency graphs are hashed by the recipe and crate fingerprint.
/// The effective body parser mode is also in the recipe and front store name.
pub fn parse_options(options: &crate::options::Options) -> u128 {
    let mut h = crate::sip::Sip128::new();
    h.str(options.check_target.triple());
    for flag in [options.no_asm, options.derives, options.pre_derives, options.native_bitflags,
        options.lazy_bodies, options.source_eager, options.rs_lazy, options.lazy_macro_output] {
        h.u8(flag as u8);
    }
    h.u8((crate::compile_time::policy() == crate::compile_time::Policy::Sandboxed) as u8);
    h.finish128()
}

#[cfg(test)]
mod parse_option_tests {
    use super::parse_options;
    use crate::options::Options;

    #[test]
    fn front_identity_tracks_parse_and_collection_inputs() {
        let options = Options::default();
        let base = parse_options(&options);
        let mut code = options.clone();
        code.no_avx = !code.no_avx;
        code.no_windows = !code.no_windows;
        code.check_windows = !code.check_windows;
        code.const_fuel = !code.const_fuel;
        code.tier1 = !code.tier1;
        code.gandalf = !code.gandalf;
        code.live_stream = !code.live_stream;
        assert_ne!(options.fingerprint(), code.fingerprint());
        assert_eq!(base, parse_options(&code));
        for change in [
            |o: &mut Options| o.no_asm = !o.no_asm,
            |o: &mut Options| o.derives = !o.derives,
            |o: &mut Options| o.pre_derives = !o.pre_derives,
            |o: &mut Options| o.native_bitflags = !o.native_bitflags,
            |o: &mut Options| o.lazy_bodies = !o.lazy_bodies,
            |o: &mut Options| o.source_eager = !o.source_eager,
            |o: &mut Options| o.rs_lazy = !o.rs_lazy,
            |o: &mut Options| o.lazy_macro_output = !o.lazy_macro_output,
        ] {
            let mut changed = options.clone();
            change(&mut changed);
            assert_ne!(base, parse_options(&changed));
        }
    }
}

#[cfg(test)]
mod rule_tests {
    use super::*;

    /// The stored form of a definition's rules, written out: a change here needs a new `VERSION`.
    #[test]
    fn rules_are_stored_by_content() {
        fn tok(w: &mut Vec<u8>, kind: crate::lexer::T, text: &str) {
            w.push(kind as u8);
            w.extend_from_slice(&(text.len() as u32).to_le_bytes());
            w.extend_from_slice(text.as_bytes());
            w.extend_from_slice(&u32::MAX.to_le_bytes());
        }
        use crate::lexer::T;
        // ($($__t:tt)*) => { n!($($__t)*) }
        let def = forwarding_def("m", "c", "n").unwrap();
        let name = [&[1, 3, 0, 0, 0][..], b"__t"].concat();
        let mut want = vec![1, 0, 0, 0];
        want.extend([1, 0, 0, 0, 2, 1, 0, 0, 0]);
        want.extend(&name);
        want.extend([Frag::Tt as u8, 0, b'*']);
        want.extend([3, 0, 0, 0, 0]);
        tok(&mut want, T::Ident, "n");
        want.push(0);
        tok(&mut want, T::Not, "!");
        want.push(3);
        tok(&mut want, T::OpenParen, "(");
        tok(&mut want, T::CloseParen, ")");
        want.extend([1, 0, 0, 0, 2, 1, 0, 0, 0]);
        want.extend(&name);
        want.extend(u32::MAX.to_le_bytes());
        want.extend([0, b'*']);
        assert_eq!(encode(&def.rules), want);
        assert!(decode::<RuleSet>(&want).unwrap() == def.rules);
        for end in 0..want.len() { assert!(decode::<RuleSet>(&want[..end]).is_none(), "cut at {end}"); }
    }
}

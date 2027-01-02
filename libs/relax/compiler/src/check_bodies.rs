//! Body verdicts: a fresh crate's body whose check's inputs are as a stored check saw them is
//! replayed, not checked -- its facts (relax_types body_facts.rs: what the crate passes after the
//! bodies read of it) recorded as that check left them.
//!
//! A body verdict's key is the crate's body base (check_reuse.rs `body_base`: the crate key's
//! parts without the crate's text and without the interfaces), the owner's stable identity
//! (cache.rs `def_key_in`) and its body's text
//! (cache/items.rs `owner_body_hash`: a fn body no other item's check sees, or a const or async
//! fn's or one returning `impl Trait`, whose text is interface text the body base already holds,
//! with what its macros expanded to). Only such a fn's body is stored, and only one whose check
//! was clean and whose positions are its own item's (body_facts.rs `stored`: its lints,
//! expectations met and dead-code notes kept relative to the item, placed where the item is now
//! when replayed; nothing accepted only in relaxed Rust): any other is checked every time. A
//! check that met a constant's evaluation failure, a query error or a delayed bug stores none.
//!
//! A crate's verdicts are one blob in the check store (`KIND_BODIES`, keyed by the body base):
//! the late inputs its check read (any value changed, none of them stands), the interfaces its
//! bodies were checked against (the crate's own and its interface-keyed dependencies'), a stable
//! table, and each body's facts by key with the names its check can read through (`dep_names`).
//! Under the same interfaces every body whose key is found stands, and the item verdict with
//! them. Under others (red/green: check_reuse.rs `body_dirty` compares the interfaces by node) a
//! body stands when none of its names is dirty and its parse expands no macro (its expansion's
//! names are not stored); the item checks run, and nothing stands when what changed is not known
//! or no name shows it. The table names definitions, modules, crates and symbols: their
//! process-local indices cannot survive another process or another load order. Resolution
//! computes def_key_in only for matching name-and-kind candidates (about 1.6 us per def,
//! measured), never for a crate's whole definition list.
//!
//! Item verdicts: a fresh crate's item checks (the signatures, well-formedness and privacy of
//! its definitions) rest on its interface, not on the text of its hole bodies: the same inputs as
//! its body base. A check whose item checks of a crate said nothing -- no error, no lint, no
//! expectation met, no trait method used, no dead-code reference -- stores the import uses they
//! and the crate's item cells went through, under the blob's own entry; a later check with the
//! same base publishes them instead of checking those definitions (`ItemPhase`). Checked in every
//! check, as their text or their effect is not the interface's: what a body defines (a hole's
//! text), what a block holds, closures, anonymous constants and opaque types, and the
//! definitions that hold an anonymous constant (their lowering gives it its type). A crate with replayed item checks holds
//! its import reports back as one with replayed bodies does (lint_imports::Judge): with a
//! candidate its item checks run after all.
//!
//! A replayed body whose text may call a macro, carry an attribute or define an item
//! (cache/items.rs `may_expand`) is still parsed and its macros expanded (check.rs): the late
//! inputs it reads, the names its expansions write and the expansion records the early lints read
//! come from that. Any other is not parsed: its parse would add nothing.
//!
//! Keys, decoding and encoding run on the pool: the definition keys are shared (`DefIndex`, each
//! computed once a check), the bodies decode in slices with a resolver each, and the blobs
//! encode side by side, each table's indices assigned by one thread in the bodies' order -- the
//! bytes written do not depend on the thread count.
//! Verify mode (cache Mode::Verify) checks every body and compares the stored verdicts under each
//! body's key with its check's facts.

use crate::cache::{def_key_in, def_kind_code};
use crate::program::{DefId, DefKind, Program, Sym};
use crate::tcx::Tcx;
use relax_types::body_facts::{BodyFacts, FactCodec, FactDecodec};
use crate::program::ImportUses;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use relax_types::lint::par_each;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
#[cfg(test)]
use std::cell::Cell;

/// A definition's stable identity, with name and kind narrowing the expensive key comparisons.
#[derive(Clone)]
struct DefEntry {
    /// The defining crate's identity, independent of the order crates were loaded.
    krate: u128,
    /// The spelling used to find candidates without interning new symbols.
    name: String,
    /// The cache's stable kind tag, so equally named items of other kinds are not candidates.
    kind: u32,
    /// The cache's definition key, distinguishing candidates within the crate.
    key: u128,
}

/// A worker's memo of the keys it computed (cache.rs `def_key_in`): parents and files recur.
#[derive(Default)]
struct Memo {
    keys: HashMap<DefId, u128>,
    files: HashMap<u32, u128>,
}

/// The program's definitions by crate, name and kind, with their stable keys: shared by every
/// table and every worker of a check, so a key is computed once, and only for the names asked.
pub(crate) struct DefIndex<'a> {
    /// The checked program supplies names and module ownership.
    prog: &'a Program,
    /// Collected types provide the impl identities used by definition keys.
    tcx: &'a Tcx,
    /// Crate identities in this program's crate order.
    idents: &'a [u128],
    /// Identity lookup, independent of the reading program's crate order.
    crate_ids: HashMap<u128, u32>,
    /// Every definition by crate: one pass, at the first name asked.
    crate_defs: OnceLock<Vec<Vec<DefId>>>,
    /// A crate's name-and-kind buckets, built when its first definition is asked.
    names: Vec<OnceLock<HashMap<(Sym, u32), Bucket>>>,
}

/// The definitions of one crate with one name and kind.
#[derive(Default)]
struct Bucket {
    /// In definition order.
    defs: Vec<DefId>,
    /// Computed when first asked.
    keys: OnceLock<Keys>,
}

/// A bucket's keys.
struct Keys {
    /// By position in the bucket's definitions.
    of: Vec<u128>,
    /// The definition a key names; None: two of them share it.
    only: HashMap<u128, Option<DefId>>,
}

/// Looks definitions up by their stored names, computing keys only for matching candidates.
impl<'a> DefIndex<'a> {
    /// `idents` names every crate of the program.
    pub(crate) fn new(prog: &'a Program, tcx: &'a Tcx, idents: &'a [u128]) -> DefIndex<'a> {
        DefIndex {
            prog, tcx, idents,
            crate_ids: idents.iter().enumerate().map(|(i, &k)| (k, i as u32)).collect(),
            crate_defs: OnceLock::new(),
            names: prog.crates.iter().map(|_| OnceLock::new()).collect(),
        }
    }

    /// The bucket of a name and kind in crate `krate`, its keys computed.
    fn bucket(&self, krate: u32, name: Sym, kind: u32, memo: &mut Memo) -> Option<(&Bucket, &Keys)> {
        let names = self.names.get(krate as usize)?.get_or_init(|| {
            let by_crate = self.crate_defs.get_or_init(|| {
                let mut by_crate = vec![Vec::new(); self.prog.crates.len()];
                for (i, def) in self.prog.defs.iter().enumerate() { by_crate[def.krate as usize].push(DefId(i as u32)); }
                by_crate
            });
            let mut names: HashMap<(Sym, u32), Bucket> = HashMap::new();
            for &d in &by_crate[krate as usize] {
                let def = self.prog.def(d);
                names.entry((def.name, def_kind_code(&def.kind))).or_default().defs.push(d);
            }
            names
        });
        let bucket = names.get(&(name, kind))?;
        // (the initialiser asks the index nothing, so no cell waits on itself)
        let keys = bucket.keys.get_or_init(|| {
            let of: Vec<u128> = bucket.defs.iter().map(|&d| def_key_in(self.prog, self.tcx, self.idents, &mut memo.keys, &mut memo.files, d)).collect();
            let mut only = HashMap::with_capacity(of.len());
            for (&key, &d) in of.iter().zip(&bucket.defs) { only.entry(key).and_modify(|x| *x = None).or_insert(Some(d)); }
            Keys { of, only }
        });
        Some((bucket, keys))
    }

    /// `d`'s stable key (cache.rs `def_key_in`).
    fn key(&self, d: DefId, memo: &mut Memo) -> u128 {
        let def = self.prog.def(d);
        let at = self.bucket(def.krate, def.name, def_kind_code(&def.kind), memo)
            .and_then(|(b, k)| b.defs.binary_search(&d).ok().map(|i| k.of[i]));
        at.unwrap_or_else(|| def_key_in(self.prog, self.tcx, self.idents, &mut memo.keys, &mut memo.files, d))
    }

    /// The stable entry of `d`; None: no definition of this program. A body-local definition
    /// (`DefId::is_body_local`) is its owner's entry with BODY_LOCAL_ENTRY_BIT and its ordinal in
    /// the kind: resolved by its owner, its body is never opened.
    fn entry(&self, d: DefId, memo: &mut Memo) -> Option<DefEntry> {
        if d.is_body_local() {
            let owner = d.body_owner();
            // (an edit gave the owner another body: the ordinal is the replaced one's)
            if !self.prog.fn_is_lazy(owner) { return None; }
            let mut e = self.entry(owner, memo)?;
            e.kind |= BODY_LOCAL_ENTRY_BIT | ((d.body_ord() as u32) << 8);
            return Some(e);
        }
        if d.0 as usize >= self.prog.defs.len() { return None; }
        let def = self.prog.def(d);
        Some(DefEntry {
            krate: *self.idents.get(def.krate as usize)?,
            name: self.prog.syms.str(def.name).to_string(),
            kind: def_kind_code(&def.kind),
            key: self.key(d, memo),
        })
    }

    /// The one definition an entry names (no symbol interned); None: absent or ambiguous.
    fn resolve(&self, e: &DefEntry, memo: &mut Memo) -> Option<DefId> {
        let krate = *self.crate_ids.get(&e.krate)?;
        let name = self.prog.syms.get(&e.name)?;
        if e.kind & BODY_LOCAL_ENTRY_BIT != 0 {
            let ord = (e.kind & !BODY_LOCAL_ENTRY_BIT) >> 8;
            let owner = (*self.bucket(krate, name, e.kind & 0xFF, memo)?.1.only.get(&e.key)?)?;
            return crate::cache::body_local_def(self.prog, owner, ord);
        }
        *self.bucket(krate, name, e.kind, memo)?.1.only.get(&e.key)?
    }

    /// The module a module's own definition owns; a block borrowing another module's def: None.
    fn module_of(&self, d: DefId) -> Option<u32> {
        let def = self.prog.def(d);
        if def.kind != DefKind::Mod { return None; }
        (self.prog.mods.get(def.sub as usize)?.def == d).then_some(def.sub)
    }
}

/// A blob's stable table.
#[derive(Clone, Default)]
struct Table {
    /// Stored definition names and keys in table order.
    defs: Vec<DefEntry>,
    /// Module definitions by definition index, so load-local module numbers are never written.
    modules: Vec<u32>,
    /// Crate identities in table order.
    crates: Vec<u128>,
    /// Symbol text in table order.
    syms: Vec<String>,
}

/// Builds a single table for a blob so its bodies share stable names.
pub(crate) struct FactTable<'i, 'a> {
    /// The definitions' keys, shared with every other table.
    index: &'i DefIndex<'a>,
    /// The entries in the order their indices were assigned.
    table: Table,
    /// This table's key memo.
    memo: Memo,
    /// Definition indices or failed stable names, so a failure is not recomputed per reference.
    def_indices: HashMap<DefId, Option<u32>>,
    /// Module indices or failed ownership checks, including block modules.
    module_indices: HashMap<u32, Option<u32>>,
    /// Crate indices already assigned to identities.
    crate_indices: HashMap<u128, u32>,
    /// Symbol indices already assigned to text.
    sym_indices: HashMap<String, u32>,
    /// A stored table's definitions by identity (`extend`), used again where they resolve to the
    /// definition named.
    def_at: HashMap<(u128, String, u32, u128), u32>,
    /// A stored table's modules by their definition's index (`extend`).
    module_at: HashMap<u32, u32>,
}

/// Assigns indices in the order the bodies name their values.
impl<'i, 'a> FactTable<'i, 'a> {
    /// Starts empty.
    pub(crate) fn new(index: &'i DefIndex<'a>) -> FactTable<'i, 'a> {
        FactTable {
            index, table: Table::default(), memo: Memo::default(),
            def_indices: HashMap::new(), module_indices: HashMap::new(),
            crate_indices: HashMap::new(), sym_indices: HashMap::new(),
            def_at: HashMap::new(), module_at: HashMap::new(),
        }
    }

    /// The table of a stored blob (`stored`), its entries kept at their indices (the facts of
    /// the bodies replayed from it name them) and new ones added after them; an entry already
    /// there is used again when it resolves to the value named.
    pub(crate) fn extend(stored: &FactResolver<'i, 'a>) -> FactTable<'i, 'a> {
        let table = Table::clone(&stored.table);
        let mut t = FactTable::new(stored.index);
        t.def_at = table.defs.iter().enumerate().rev().map(|(i, e)| ((e.krate, e.name.clone(), e.kind, e.key), i as u32)).collect();
        t.module_at = table.modules.iter().enumerate().rev().map(|(i, &d)| (d, i as u32)).collect();
        t.crate_indices = table.crates.iter().enumerate().rev().map(|(i, &k)| (k, i as u32)).collect();
        t.sym_indices = table.syms.iter().enumerate().rev().map(|(i, s)| (s.clone(), i as u32)).collect();
        t.table = table;
        t
    }

    /// Writes the stable table in index order so a new resolver needs no encoder-side state.
    pub(crate) fn write(&self, out: &mut Vec<u8>) {
        let mut w = W(out);
        w.u32(self.table.defs.len() as u32);
        for e in &self.table.defs { w.u128(e.krate); w.str(&e.name); w.u32(e.kind); w.u128(e.key); }
        w.u32(self.table.modules.len() as u32);
        for &m in &self.table.modules { w.u32(m); }
        w.u32(self.table.crates.len() as u32);
        for &k in &self.table.crates { w.u128(k); }
        w.u32(self.table.syms.len() as u32);
        for s in &self.table.syms { w.str(s); }
    }
}

/// Rejects definitions and modules whose stable names cannot find the original value uniquely.
impl FactCodec for FactTable<'_, '_> {
    /// Adds a definition only when its name finds exactly this DefId, remembering failures too.
    fn def(&mut self, d: DefId) -> Option<u32> {
        if let Some(&got) = self.def_indices.get(&d) { return got; }
        let got = (|| {
            let e = self.index.entry(d, &mut self.memo)?;
            if self.index.resolve(&e, &mut self.memo) != Some(d) { return None; }
            if let Some(&i) = self.def_at.get(&(e.krate, e.name.clone(), e.kind, e.key)) { return Some(i); }
            let i = u32::try_from(self.table.defs.len()).ok()?;
            self.table.defs.push(e);
            Some(i)
        })();
        self.def_indices.insert(d, got);
        got
    }

    /// Names a module by its own definition; a block borrowing another module's def is rejected.
    fn module(&mut self, m: u32) -> Option<u32> {
        if let Some(&got) = self.module_indices.get(&m) { return got; }
        let got = (|| {
            let d = self.index.prog.mods.get(m as usize)?.def;
            let def = self.def(d)?;
            if self.index.module_of(d) != Some(m) { return None; }
            if let Some(&i) = self.module_at.get(&def) { return Some(i); }
            let i = u32::try_from(self.table.modules.len()).ok()?;
            self.table.modules.push(def);
            Some(i)
        })();
        self.module_indices.insert(m, got);
        got
    }

    /// Deduplicates crate identities so a later load can assign different crate numbers.
    fn krate(&mut self, k: u32) -> Option<u32> {
        let ident = *self.index.idents.get(k as usize)?;
        if let Some(&i) = self.crate_indices.get(&ident) { return Some(i); }
        let i = u32::try_from(self.table.crates.len()).ok()?;
        self.table.crates.push(ident);
        self.crate_indices.insert(ident, i);
        Some(i)
    }

    /// Deduplicates symbol text so no interner indices enter stored facts.
    fn sym(&mut self, s: Sym) -> Option<u32> {
        let name = self.index.prog.syms.str(s);
        if let Some(&i) = self.sym_indices.get(name) { return Some(i); }
        let i = u32::try_from(self.table.syms.len()).ok()?;
        self.table.syms.push(name.to_string());
        self.sym_indices.insert(name.to_string(), i);
        Some(i)
    }
}

/// Computes the keys an encoding will ask, naming nothing: run over slices of the bodies on the
/// pool, it leaves the one thread that assigns a table's indices only look-ups.
struct WarmKeys<'i, 'a> {
    index: &'i DefIndex<'a>,
    memo: Memo,
    seen: HashSet<DefId>,
}

/// Answers every name so that a body is walked to its end.
impl FactCodec for WarmKeys<'_, '_> {
    fn def(&mut self, d: DefId) -> Option<u32> {
        // (a body-local definition's entry is its owner's)
        let d = d.skeleton();
        if (d.0 as usize) < self.index.prog.defs.len() && self.seen.insert(d) { self.index.key(d, &mut self.memo); }
        Some(0)
    }
    fn module(&mut self, m: u32) -> Option<u32> {
        if let Some(module) = self.index.prog.mods.get(m as usize) { self.def(module.def); }
        Some(0)
    }
    fn krate(&mut self, _: u32) -> Option<u32> { Some(0) }
    fn sym(&mut self, _: Sym) -> Option<u32> { Some(0) }
}

/// A table in the reading program, resolving only requested entries and memoizing misses too.
pub(crate) struct FactResolver<'i, 'a> {
    /// The reading program's definitions by stable name.
    index: &'i DefIndex<'a>,
    /// The stored table, shared by the resolvers of its blob (`fork`).
    table: Arc<Table>,
    /// This resolver's key memo.
    memo: Memo,
    /// Queried definitions; None keeps an absent or ambiguous one from being retried.
    resolved_defs: HashMap<u32, Option<DefId>>,
    /// Queried symbols, including names absent from this program's interner.
    resolved_syms: HashMap<u32, Option<Sym>>,
}

/// Reconstructs table state without carrying anything from the encoding program's tables.
impl<'i, 'a> FactResolver<'i, 'a> {
    /// Reads one table prefix, leaving body bytes to their own codec and rejecting malformed entries.
    pub(crate) fn read(index: &'i DefIndex<'a>, bytes: &mut &[u8]) -> Option<FactResolver<'i, 'a>> {
        if index.idents.len() != index.prog.crates.len() { return None; }
        let mut r = R(*bytes);
        let mut table = Table::default();
        for _ in 0..r.u32()? {
            table.defs.push(DefEntry { krate: r.u128()?, name: r.str()?, kind: r.u32()?, key: r.u128()? });
        }
        for _ in 0..r.u32()? {
            let def = r.u32()?;
            if def as usize >= table.defs.len() { return None; }
            table.modules.push(def);
        }
        for _ in 0..r.u32()? { table.crates.push(r.u128()?); }
        for _ in 0..r.u32()? { table.syms.push(r.str()?); }
        *bytes = r.0;
        Some(FactResolver { index, table: Arc::new(table), memo: Memo::default(), resolved_defs: HashMap::new(), resolved_syms: HashMap::new() })
    }

    /// A resolver of the same table for another worker.
    fn fork(&self) -> FactResolver<'i, 'a> {
        FactResolver { index: self.index, table: self.table.clone(), memo: Memo::default(), resolved_defs: HashMap::new(), resolved_syms: HashMap::new() }
    }
}

/// Maps stored indices to current values without interning names or accepting ambiguous keys.
impl FactDecodec for FactResolver<'_, '_> {
    /// Computes keys only for matching name-and-kind candidates and requires exactly one match.
    fn def(&mut self, i: u32) -> Option<DefId> {
        if let Some(&got) = self.resolved_defs.get(&i) { return got; }
        let got = self.index.resolve(self.table.defs.get(i as usize)?, &mut self.memo);
        self.resolved_defs.insert(i, got);
        got
    }

    /// Uses a module definition's documented sub index and verifies that it owns that module.
    fn module(&mut self, i: u32) -> Option<u32> {
        let def = *self.table.modules.get(i as usize)?;
        let d = self.def(def)?;
        self.index.module_of(d)
    }

    /// Resolves a crate identity so reordered loads do not change the fact's meaning.
    fn krate(&mut self, i: u32) -> Option<u32> {
        self.index.crate_ids.get(self.table.crates.get(i as usize)?).copied()
    }

    /// Finds existing symbol text without mutating the reading program's symbol table.
    fn sym(&mut self, i: u32) -> Option<Sym> {
        if let Some(&got) = self.resolved_syms.get(&i) { return got; }
        let got = self.index.prog.syms.get(self.table.syms.get(i as usize)?);
        self.resolved_syms.insert(i, got);
        got
    }
}

/// `items` in the slices the pool's workers take: a few each, so an unevenly costly one does not
/// leave the others idle.
/// A body's verdict key: its blob's, its owner's and its text's, and its place when the body's
/// value can be its position. `anon`: the body can hold an anonymous constant (its crate's places;
/// a crate with no places known reads them). A lazily parsed body's macros expand only when it is
/// parsed, past its file's text, so its text hash misses what `line!()` gives (an eager body's
/// expansions are in it): its place goes in when its text can call `line!` or `column!`.
fn body_key(blob: u128, owner_key: u128, pf: &crate::parser::ParsedFile, dg: &crate::cache::FileDigest, text_hash: u128, span: (u32, u32), anon: Option<Option<&crate::check_reuse::CratePlaces>>) -> u128 {
    let mut h = crate::sip::Sip128::new();
    h.str("relax-check-body");
    h.u128(blob);
    h.u128(owner_key);
    h.u128(text_hash);
    if let Some(places) = anon {
        let (lo, hi) = span;
        if places.is_none_or(|p| p.body_reads(pf, dg, lo, hi)) {
            let (l, c) = pf.location(lo);
            h.u8(1);
            h.u64(l as u64);
            h.u64(c as u64);
            // Position-sensitive constants can also move within the body.
            h.write(pf.bytes(lo, hi));
        }
    }
    h.finish128()
}

fn slices<T>(items: &[T]) -> std::slice::Chunks<'_, T> {
    items.chunks(items.len().div_ceil(crate::preload::jobs() * 4).max(1))
}

/// A body to decode: its blob (an index into the resolvers), the owner and the stored bytes.
type Stored<'r> = (usize, DefId, &'r [u8]);

/// Each stored body's facts, in `bodies`' order, decoded in slices on the pool (None: a name
/// this program does not have). A blob's bodies are adjacent.
fn decode_bodies(tables: &[Option<FactResolver>], bodies: &[Stored]) -> Vec<(DefId, Option<BodyFacts>)> {
    let tasks: Vec<&[Stored]> = slices(bodies).collect();
    par_each(&tasks, |task| {
        let mut resolver: Option<(usize, FactResolver)> = None;
        task.iter().map(|&(bi, d, bytes)| {
            if resolver.as_ref().is_none_or(|r| r.0 != bi) { resolver = tables[bi].as_ref().map(|t| (bi, t.fork())); }
            (d, resolver.as_mut().and_then(|r| BodyFacts::decode(bytes, &mut r.1)))
        }).collect::<Vec<_>>()
    }).into_iter().flatten().collect()
}

/// One blob to encode: the stored table it extends, if any, and the facts to add.
struct Encode<'r, 'i, 'a> {
    extends: Option<FactResolver<'i, 'a>>,
    facts: &'r [(DefId, &'r BodyFacts)],
    /// The crate's item verdict, encoded after the bodies.
    items: Option<&'r BodyFacts>,
}

/// One blob encoded: its table, and each body that has a stable encoding.
struct Encoded<'i, 'a> {
    table: FactTable<'i, 'a>,
    bodies: Vec<(DefId, Vec<u8>)>,
    items: Option<Vec<u8>>,
}

/// Encodes the blobs on the pool, the keys first (`WarmKeys`, in slices across all of them),
/// then each blob's table by one thread in its bodies' order.
fn encode_blobs<'i, 'a>(index: &'i DefIndex<'a>, blobs: &[Encode<'_, 'i, 'a>]) -> Vec<Encoded<'i, 'a>> {
    let warm: Vec<Vec<&BodyFacts>> = blobs.iter().flat_map(|b| slices(b.facts).map(|s| s.iter().map(|x| x.1).collect()).chain(b.items.map(|f| vec![f]))).collect();
    par_each(&warm, |facts| {
        let mut keys = WarmKeys { index, memo: Memo::default(), seen: HashSet::new() };
        let mut scratch = Vec::new();
        for f in facts.iter() {
            scratch.clear();
            f.encode(&mut keys, &mut scratch);
        }
    });
    // (the biggest first: the pool's workers end together)
    let mut order: Vec<usize> = (0..blobs.len()).collect();
    order.sort_unstable_by_key(|&i| (std::cmp::Reverse(blobs[i].facts.len()), i));
    let mut out: Vec<(usize, Encoded)> = order.iter().copied().zip(par_each(&order, |&i| {
        let blob = &blobs[i];
        let mut table = blob.extends.as_ref().map_or_else(|| FactTable::new(index), FactTable::extend);
        let mut bodies = Vec::new();
        for (d, f) in blob.facts {
            let mut bytes = Vec::new();
            if f.encode(&mut table, &mut bytes) { bodies.push((*d, bytes)); }
        }
        let items = blob.items.and_then(|f| { let mut bytes = Vec::new(); f.encode(&mut table, &mut bytes).then_some(bytes) });
        Encoded { table, bodies, items }
    })).collect();
    out.sort_unstable_by_key(|x| x.0);
    out.into_iter().map(|x| x.1).collect()
}

/// One check's item checks against its stored item verdicts (module doc).
pub(crate) struct ItemPhase {
    /// By crate: its stored item verdict is published instead of its replayable checks.
    replay: Vec<bool>,
    /// By crate: its replayable checks are recorded (to store, or in Verify mode to compare).
    record: Vec<bool>,
    /// By crate: a recorded check said something, or did not end.
    dirty: Vec<AtomicBool>,
    /// The recorded checks' own import uses, by crate.
    uses: Mutex<Vec<(u32, ImportUses)>>,
    /// The definitions of the fresh crates that every check checks.
    live: HashSet<DefId>,
    /// How many definitions the program had when the phase began.
    known: usize,
}

/// What the check that stored the replayed item verdicts evaluated stands for the constants and
/// statics of their crates whose text did not change. One no plain fn body holds rests on the
/// interface (its text, and every constant, const fn and static outside a plain fn body, are in
/// it: items.rs `check_extra`), the dependencies' and the late inputs, which the verdict's key and
/// inputs hold; one a fn's body holds rests besides on that body's text, which a replayed body
/// verdict holds unchanged.
pub(crate) struct Stood {
    replay: Vec<bool>,
    /// How many definitions the program had when the phase began.
    known: usize,
}

impl Stood {
    /// `bodies`: the owners whose body verdicts are replayed.
    pub(crate) fn holds(&self, prog: &Program, d: DefId, bodies: &HashSet<DefId>) -> bool {
        !d.is_body_local() && (d.0 as usize) < self.known && self.replay[prog.def(d).krate as usize] && holding_fn(prog, d).is_none_or(|f| bodies.contains(&f))
    }
}

/// The outermost definition whose body holds `d`'s text, when it is a fn; None: `d` is at module
/// level, or in a constant's or static's block, interface text whole.
fn holding_fn(prog: &Program, d: DefId) -> Option<DefId> {
    let mut outer = None;
    let mut m = prog.def(d).scope;
    while let Some(&owner) = prog.block_owner.get(&m) {
        outer = Some(owner);
        m = prog.def(owner).scope;
    }
    outer.filter(|&o| !matches!(prog.def(o).kind, DefKind::Const | DefKind::Static))
}

impl ItemPhase {
    /// No stored verdicts and nothing to record: every definition checked.
    pub(crate) fn none(prog: &Program) -> ItemPhase {
        relax_types::body_facts::replayed_items(Vec::new());
        ItemPhase {
            replay: vec![false; prog.crates.len()], record: vec![false; prog.crates.len()],
            dirty: prog.crates.iter().map(|_| AtomicBool::new(false)).collect(), uses: Mutex::new(Vec::new()), live: HashSet::new(), known: prog.defs.len(),
        }
    }

    /// Before the item checks: publishes the stored item verdicts that stand, and opens the item
    /// phase for the fresh crates whose verdicts this check stores or compares.
    pub(crate) fn begin(bodies: &mut Bodies, reuse: &crate::check_reuse::Reuse, prog: &Program) -> ItemPhase {
        let mut replayed = 0;
        let verdicts = bodies.blobs.iter().enumerate().map(|(i, blob)| {
            let stored = bodies.items_stored[i].as_ref().filter(|_| !bodies.verify);
            replayed += usize::from(stored.is_some());
            (blob.krate, stored, bodies.write || bodies.verify)
        });
        let phase = Self::from_verdicts(prog, verdicts, |d| {
            reuse.digest(d.file as usize).is_none_or(|dg| dg.hole_owner(d.item) != d.item.0)
        });
        bodies.stats.items_replayed += replayed;
        phase
    }

    /// The same item phase accepts verdicts from disk and from a resident session.
    pub(crate) fn from_verdicts<'a>(prog: &Program, verdicts: impl Iterator<Item = (u32, Option<&'a BodyFacts>, bool)>,
        in_hole: impl Fn(&crate::program::Def) -> bool) -> ItemPhase {
        let mut p = Self::none(prog);
        let mut publish = Vec::new();
        for (c, stored, record) in verdicts {
            if let Some(f) = stored {
                p.replay[c as usize] = true;
                publish.push((crate::program::NO_DEF, f.canonical()));
            } else { p.record[c as usize] = record; }
        }
        // the definitions every check checks: closures, anonymous constants and opaque types,
        // what holds an anonymous constant, and what a hole body's text defines
        let mut holders = HashSet::new();
        let judged = |k: u32| p.replay[k as usize] || p.record[k as usize];
        for (i, def) in prog.defs.iter().enumerate() {
            if !judged(def.krate) { continue; }
            let d = DefId(i as u32);
            if !prog.is_live_def(d) { continue; }
            let in_a_hole = in_hole(def);
            // (and what a block holds -- a `const _` block's impls -- its scope's `use`s named by
            // no stable name: checked, they record them)
            if matches!(def.kind, DefKind::Closure | DefKind::AnonConst | DefKind::OpaqueTy) || in_a_hole || block_scope(prog, def.scope) { p.live.insert(d); }
            if def.kind == DefKind::AnonConst {
                // (through the field or variant that holds it, to the item that is checked)
                let mut at = def.parent;
                while at != crate::program::NO_DEF {
                    holders.insert(at);
                    let held = prog.def(at);
                    if !matches!(held.kind, DefKind::Field | DefKind::Variant | DefKind::Closure | DefKind::AnonConst | DefKind::OpaqueTy) { break; }
                    at = held.parent;
                }
            }
        }
        p.live.extend(holders);
        relax_types::body_facts::replayed_items(p.replay.clone());
        relax_types::body_facts::publish(prog, publish);
        if p.record.iter().any(|&r| r) { relax_types::body_facts::items_begin(); }
        p
    }

    /// Whether `d`'s item checks are the stored verdict's: none run.
    pub(crate) fn skips(&self, prog: &Program, d: DefId) -> bool {
        // (a lazily parsed body's definitions are checked with it, as `live` holds the skeleton's)
        if d.is_body_local() { return false; }
        self.replay[prog.def(d).krate as usize] && !self.live.contains(&d)
    }

    /// The constants and statics whose evaluation stands (`Stood`).
    pub(crate) fn stood(&self) -> Stood { Stood { replay: self.replay.clone(), known: self.known } }

    /// The crates whose item checks are replayed.
    pub(crate) fn replayed(&self) -> impl Iterator<Item = u32> + '_ {
        self.replay.iter().enumerate().filter(|(_, &r)| r).map(|(c, _)| c as u32)
    }

    /// One item check of `d` (`silent`: its result reports nothing), recorded for its crate's
    /// verdict when this check makes one.
    pub(crate) fn check<R>(&self, prog: &Program, d: DefId, silent: impl Fn(&R) -> bool, f: impl FnOnce() -> R) -> R {
        if d.is_body_local() { return f(); }
        let c = prog.def(d).krate;
        if !self.record[c as usize] || self.live.contains(&d) { return f(); }
        /// A check that unwinds (a file to load, a failure) leaves its crate's verdict unmade.
        struct Unmade<'a>(Option<&'a AtomicBool>);
        impl Drop for Unmade<'_> {
            fn drop(&mut self) { if let Some(d) = self.0 { d.store(true, Ordering::Release); } }
        }
        let mut unmade = Unmade(Some(&self.dirty[c as usize]));
        let (r, uses, quiet) = relax_types::body_facts::item_check(prog, d, f);
        if quiet && silent(&r) { unmade.0 = None; }
        if !uses.import.is_empty() || !uses.glob.is_empty() || !uses.ext.is_empty() {
            self.uses.lock().unwrap_or_else(|e| e.into_inner()).push((c, uses));
        }
        r
    }

    /// After the item checks (`whole`: every one of them ran, the well-formedness checks among
    /// them): each recorded crate whose checks said nothing keeps their import uses as its
    /// verdict. Verify mode: each against the stored one; the differences, as internal errors.
    pub(crate) fn end(self, bodies: &mut Bodies, prog: &Program, whole: bool) -> Vec<String> {
        let mut out = Vec::new();
        let indices: HashMap<_, _> = bodies.blobs.iter().enumerate().map(|(i, b)| (b.krate as usize, i)).collect();
        for (c, made) in self.verdicts(prog, whole, &bodies.checked) {
            let bi = indices[&c];
            if !bodies.verify { bodies.items_found[bi] = made; continue; }
            // (a check whose item checks did not all run compares none)
            let Some(stored) = bodies.items_stored[bi].as_ref().filter(|_| whole) else { continue };
            bodies.stats.items_verified += 1;
            let why = match &made {
                None => Some("the item checks said something".to_string()),
                Some(f) => stored.canonical().first_difference(prog, f),
            };
            if let Some(why) = why {
                bodies.stats.differ += 1;
                out.push(format!("internal: a stored item verdict differs from the item checks: `{}`: {}", prog.syms.str(prog.crates[c].name), why));
            }
        }
        out
    }

    /// Closes recording, returning each checked crate's reusable item facts.
    pub(crate) fn verdicts(self, prog: &Program, whole: bool, checked: &[bool]) -> Vec<(usize, Option<BodyFacts>)> {
        let mut out = Vec::new();
        if !self.record.iter().any(|&r| r) { return out; }
        let mut by: Vec<ImportUses> = (0..prog.crates.len()).map(|_| ImportUses::default()).collect();
        let cells = relax_types::body_facts::items_end();
        for (c, u) in cells.into_iter().chain(self.uses.into_inner().unwrap_or_else(|e| e.into_inner())) { by[c as usize].append(u); }
        for c in 0..self.record.len() {
            if !self.record[c] { continue; }
            let made = (whole && !self.dirty[c].load(Ordering::Acquire)).then(|| {
                let mut f = BodyFacts::default();
                f.import_uses = std::mem::take(&mut by[c]);
                f.retain_uses(prog, |k| checked[k as usize]);
                // (a block's own: the checks that run in every check record them, `begin`)
                f.import_uses.import.retain(|x| !block_scope(prog, x.0));
                f.import_uses.glob.retain(|x| !block_scope(prog, x.0));
                f.canonical()
            });
            out.push((c, made));
        }
        out
    }
}

/// The blob format's version: a blob of another is no blob of this check's (it is in the key).
pub(crate) const BLOB_VERSION: u32 = 11;

/// In a stored definition entry's kind (def_kind_code is under 256): a body-local definition,
/// its ordinal in bits 8.., named by its owner's crate, name, kind and key (DefIndex::entry).
const BODY_LOCAL_ENTRY_BIT: u32 = 1 << 31;

/// One fresh crate's stored body verdicts as this check read them.
struct Blob {
    /// The crate.
    krate: u32,
    /// Its body base now (check_reuse.rs): the blob's store key and the interfaces.
    base: crate::check_reuse::BodyBase,
    /// The payload when it stands (its late inputs unchanged), else empty.
    raw: Vec<u8>,
    /// The table's range in `raw`.
    table: (usize, usize),
    /// Each stored body by key: its entry in `raw`.
    entries: HashMap<u128, Entry>,
    /// Stored under other interfaces: the names dirty since (red/green, module doc).
    dirty: Option<crate::fxhash::HashSet<u64>>,
}

/// A stored entry's place in its blob: the entry (its names, then its facts), its facts.
#[derive(Clone, Copy)]
struct Entry { at: usize, facts: usize, hi: usize }

impl Blob {
    /// The entry's facts.
    fn facts(&self, e: Entry) -> &[u8] { &self.raw[e.facts..e.hi] }
    /// The whole entry, as a blob that carries it writes it.
    fn entry(&self, e: Entry) -> &[u8] { &self.raw[e.at..e.hi] }
    /// Whether the stored body under `key` stands (module doc), `expand`: its parse expands.
    fn stands(&self, key: u128, expand: bool) -> bool {
        let Some(&e) = self.entries.get(&key) else { return false };
        let Some(dirty) = &self.dirty else { return true };
        if dirty.is_empty() { return true; }
        !expand && self.raw[e.at + 4..e.facts].chunks_exact(8).all(|b| !dirty.contains(&u64::from_le_bytes(b.try_into().unwrap())))
    }
}

/// Whether module `m` is a block's: it has no definition of its own to name it by.
pub(crate) fn block_scope(prog: &Program, m: u32) -> bool {
    prog.mods.get(m as usize).is_some_and(|m| m.lexical_parent.is_some())
}

/// The key of a blob's item verdict among its entries (a body's holds its owner and text).
fn items_key(base: u128) -> u128 {
    let mut h = crate::sip::Sip128::new();
    h.str("relax-check-items");
    h.u128(base);
    h.finish128()
}

/// A check's body verdict blobs encoded: the new ones and those kept, how many bodies the new
/// ones hold, and what they were encoded of (the fresh and replayed owners, the late inputs read).
pub(crate) struct Encoding {
    new: Vec<(u128, Vec<u8>)>,
    keep: Vec<(u128, Vec<u8>)>,
    /// (crate, interface) the blobs written under this check's interfaces were checked against
    ifaces: Vec<(u32, u128)>,
    stored: usize,
    of: (usize, usize),
    late: Vec<(String, u8, String, u128)>,
}

/// What `Bodies` counted.
#[derive(Default)]
pub(crate) struct Stats {
    /// The owners whose verdicts can be stored.
    pub(crate) owners: usize,
    /// The owners replayed from stored verdicts.
    pub(crate) replayed: usize,
    /// Verify: the stored verdicts compared, and those that differ.
    pub(crate) verified: usize,
    pub(crate) differ: usize,
    /// The verdicts this check stored anew.
    pub(crate) stored: usize,
    /// The crates whose item checks were replayed, and Verify mode's compared ones.
    pub(crate) items_replayed: usize,
    pub(crate) items_verified: usize,
    /// The replayed owners checked after all (lint_imports::Judge), and those whose stored
    /// verdict differed from what their check found.
    pub(crate) rechecked: usize,
    pub(crate) recheck_differ: usize,
    /// Where the time went: keys, blob reads and decoding before the bodies; encoding after.
    pub(crate) open: std::time::Duration,
    pub(crate) store: std::time::Duration,
}

/// One check's body verdicts (module doc): the replayed owners, and after the bodies the facts
/// to store.
pub(crate) struct Bodies {
    /// Verify mode: compare, never replay.
    verify: bool,
    /// The check stores what it finds.
    write: bool,
    /// By fresh crate.
    blobs: Vec<Blob>,
    /// The owners whose verdicts can be stored: owner -> (blob, body key).
    owners: HashMap<DefId, (usize, u128)>,
    /// The owners replayed, and in Verify mode the stored facts of the owners with a verdict.
    replayed: HashSet<DefId>,
    /// The owners whose parse can do more than build their body's tree (items.rs `may_expand`),
    /// and those whose body is interface text (another body's check can type-check them).
    expand: HashSet<DefId>,
    iface: HashSet<DefId>,
    expected: HashMap<DefId, BodyFacts>,
    /// The fresh owners' facts to store (`collect`), canonical.
    fresh: Vec<(DefId, BodyFacts)>,
    /// By crate: checked (a stored verdict keeps the import uses in their modules).
    checked: Vec<bool>,
    /// By blob: its stored item verdict (replayed, or in Verify mode compared), and the one this
    /// check found to store.
    items_stored: Vec<Option<BodyFacts>>,
    items_found: Vec<Option<BodyFacts>>,
    /// The blobs by crate.
    slot: Vec<Option<usize>>,
    pub(crate) stats: Stats,
}

/// A reused crate's interface is enough for type checking its callers. Effects
/// also depend on its bodies, so fetch their summaries without publishing lints.
pub(crate) fn reused_effects(reuse: &mut crate::check_reuse::Reuse, prog: &Program, tcx: &Tcx, crates: &[u32])
    -> Vec<(DefId, std::sync::Arc<relax_types::effects::BodyEffectSummary>)> {
    let mut stored = Bodies::load(reuse, prog, tcx, crates);
    let owners: Vec<_> = crate::check::body_owners(prog, crates).into_iter().filter_map(|d|
        Some((crate::borrowck::body::CheckedBody::item(prog, d)?, false))).collect();
    stored.open_bodies(reuse, prog, tcx, &owners).into_iter().filter_map(|(d, f)| Some((d, f.effects?))).collect()
}

impl Bodies {
    /// Before the item checks: each fresh crate's blob whose late inputs stand, and its stored
    /// item verdict.
    pub(crate) fn load(reuse: &mut crate::check_reuse::Reuse, prog: &Program, tcx: &Tcx, fresh: &[u32]) -> Bodies {
        let t0 = std::time::Instant::now();
        let mut b = Bodies {
            verify: reuse.verifying(), write: reuse.writes(), blobs: Vec::new(), owners: HashMap::new(),
            replayed: HashSet::new(), expand: HashSet::new(), iface: HashSet::new(), expected: HashMap::new(), fresh: Vec::new(), checked: vec![false; prog.crates.len()],
            items_stored: Vec::new(), items_found: Vec::new(), slot: vec![None; prog.crates.len()], stats: Stats::default(),
        };
        for &c in reuse.checked() { b.checked[c as usize] = true; }
        for &c in fresh {
            let Some(base) = reuse.body_base(prog, c) else { continue };
            b.slot[c as usize] = Some(b.blobs.len());
            b.blobs.push(Blob { krate: c, base, raw: Vec::new(), table: (0, 0), entries: HashMap::new(), dirty: None });
        }
        // the blobs whose late inputs stand
        let mut late_memo: HashMap<(String, u8, String), u128> = HashMap::new();
        let keys: Vec<u128> = b.blobs.iter().map(|x| x.base.key).collect();
        // RELAX_CHECK_REUSE_TRACE: what became of each crate's blob
        let trace = std::env::var_os("RELAX_CHECK_REUSE_TRACE").is_some();
        let said = |c: u32, what: &str| if trace { eprintln!("relax check: body verdicts of {}: {what}", prog.syms.str(prog.crates[c as usize].name)); };
        for (blob, raw) in b.blobs.iter_mut().zip(reuse.body_blobs(&keys)) {
            let Some(raw) = raw else { said(blob.krate, "none stored"); continue };
            let Some(parsed) = parse_blob(&raw) else { said(blob.krate, "unreadable"); continue };
            // (a blob bound to another worktree: its crate's bodies are checked)
            let Some(late) = reuse.unstow_late(parsed.tree, parsed.late) else { said(blob.krate, "another worktree's"); continue };
            let stands = late.iter().all(|(c, kind, name, hash)| {
                *late_memo.entry((c.clone(), *kind, name.clone())).or_insert_with(|| crate::check_reuse::late_now(c, *kind, name)) == *hash
            });
            if !stands { said(blob.krate, "a late input changed"); continue; }
            // (checked against other interfaces: red/green, or nothing stands)
            if (parsed.iface, &parsed.deps) != (blob.base.iface, &blob.base.deps) {
                let Some(dirty) = reuse.body_dirty(prog, blob.krate, parsed.iface, &parsed.deps) else { said(blob.krate, "other interfaces, changed beyond names"); continue };
                said(blob.krate, &format!("other interfaces, {} dirty names", dirty.len()));
                blob.dirty = Some(dirty);
            } else { said(blob.krate, "same interfaces"); }
            blob.table = parsed.table;
            blob.entries = parsed.entries;
            blob.raw = raw;
        }
        let idents = reuse.idents().to_vec();
        let index = DefIndex::new(prog, tcx, &idents);
        b.items_stored = b.blobs.iter().map(|blob| {
            let &e = blob.entries.get(&items_key(blob.base.key)).filter(|_| blob.dirty.is_none())?;
            let mut table = &blob.raw[blob.table.0..blob.table.1];
            BodyFacts::decode(blob.facts(e), &mut FactResolver::read(&index, &mut table)?)
        }).collect();
        #[cfg(test)]
        if std::env::var_os("RELAX_CHECK_REUSE_DROP_ITEM_USES").is_some() {
            for f in b.items_stored.iter_mut().flatten() { f.import_uses = Default::default(); }
        }
        b.items_found = b.blobs.iter().map(|_| None).collect();
        b.stats.open = t0.elapsed();
        b
    }

    /// Before the bodies: each storable owner's key among `fns`, and the stored facts of the
    /// owners whose verdict stands (to replay: none in Verify mode).
    pub(crate) fn open_bodies(&mut self, reuse: &crate::check_reuse::Reuse, prog: &Program, tcx: &Tcx, fns: &[(crate::borrowck::body::CheckedBody, bool)]) -> Vec<(DefId, BodyFacts)> {
        let t0 = std::time::Instant::now();
        let b = self;
        let slot = &b.slot;
        let idents = reuse.idents().to_vec();
        let index = DefIndex::new(prog, tcx, &idents);
        // The fns of the fresh crates that hold an anonymous constant (`const { .. }`, an array
        // length, a const argument), through the closures that hold it: its value can be the line
        // it is on with no byte of the body changed, so such a body's key takes its place when
        // its text can read one.
        let mut has_anon_const: HashSet<DefId> = HashSet::new();
        for def in prog.defs.iter() {
            if def.kind != DefKind::AnonConst || slot.get(def.krate as usize).copied().flatten().is_none() { continue; }
            let mut at = def.parent;
            while at != crate::program::NO_DEF {
                let held = prog.def(at);
                if matches!(held.kind, DefKind::Fn | DefKind::AssocFn) { has_anon_const.insert(at); break; }
                if !matches!(held.kind, DefKind::Field | DefKind::Variant | DefKind::Closure | DefKind::AnonConst | DefKind::OpaqueTy) { break; }
                at = held.parent;
            }
        }
        // (owner, blob, its file and that file's digest, with an anonymous constant: its crate's places)
        let mut owned = Vec::new();
        for (owner, _) in fns {
            if owner.kind != crate::borrowck::body::BodyKind::Function { continue; }
            let d = owner.owner;
            let def = prog.def(d);
            let Some(bi) = slot.get(def.krate as usize).copied().flatten() else { continue };
            let (Some(pf), Some(dg)) = (prog.files.get(def.file as usize), reuse.digest(def.file as usize)) else { continue };
            // (a lazily parsed body's constants are body-local, out of the scan above: any such
            // body may hold one -- the same answer whether it was opened or not)
            owned.push((d, bi, pf, dg.clone(), (has_anon_const.contains(&d) || prog.fn_is_lazy(d)).then(|| reuse.crate_places(def.krate))));
        }
        let blobs = &b.blobs;
        let tasks: Vec<_> = slices(&owned).collect();
        // (owner, blob, owner key, body key, its parse can expand, interface text)
        let keyed: Vec<(DefId, usize, u128, u128, bool, bool)> = par_each(&tasks, |task| {
            let mut memo = Memo::default();
            task.iter().filter_map(|(d, bi, pf, dg, anon)| {
                let text = crate::cache::owner_body_hash(pf, dg, prog.def(*d).item)?;
                let owner_key = index.key(*d, &mut memo);
                let key = body_key(blobs[*bi].base.key, owner_key, pf, dg, text.hash, text.span, *anon);
                Some((*d, *bi, owner_key, key, text.expand, text.iface))
            }).collect::<Vec<_>>()
        }).into_iter().flatten().collect();
        // two owners of one stable identity: neither is stored (a verdict names no other's facts)
        let mut seen: HashMap<(usize, u128), usize> = HashMap::new();
        for k in &keyed { *seen.entry((k.1, k.2)).or_default() += 1; }
        let keyed: Vec<_> = keyed.into_iter().filter(|k| seen[&(k.1, k.2)] == 1).collect();
        b.expand = keyed.iter().filter(|k| k.4).map(|k| k.0).collect();
        b.iface = keyed.iter().filter(|k| k.5).map(|k| k.0).collect();
        b.owners = keyed.into_iter().map(|(d, bi, _, key, _, _)| (d, (bi, key))).collect();
        b.stats.owners = b.owners.len();
        // the owners whose verdicts stand: decoded with their blob's table
        let mut by_blob: Vec<Vec<(DefId, u128)>> = vec![Vec::new(); b.blobs.len()];
        for (&d, &(bi, key)) in &b.owners { if b.blobs[bi].stands(key, b.expand.contains(&d)) { by_blob[bi].push((d, key)); } }
        let mut tables = Vec::new();
        let mut stored: Vec<Stored> = Vec::new();
        for (bi, (blob, mut want)) in b.blobs.iter().zip(by_blob).enumerate() {
            let mut table = &blob.raw[blob.table.0..blob.table.1];
            tables.push(if want.is_empty() { None } else { FactResolver::read(&index, &mut table) });
            if tables[bi].is_none() { continue; }
            want.sort_unstable();
            stored.extend(want.into_iter().map(|(d, key)| (bi, d, blob.facts(blob.entries[&key]))));
        }
        let mut replay = Vec::new();
        let effects = relax_front::item_hints::has_effects(prog);
        let contracts = relax_front::item_hints::has_contracts(prog);
        for (d, facts) in decode_bodies(&tables, &stored) {
            let Some(facts) = facts else { continue };
            if (effects && facts.effects.is_none() || contracts && facts.contracts.is_none()) && matches!(prog.def(d).kind, DefKind::Fn | DefKind::AssocFn) { continue; }
            if b.verify { b.expected.insert(d, facts); continue; }
            // (its reports, expectations and notes where its item is now; none there: checked)
            let Some(facts) = facts.placed(prog, d) else { continue };
            #[cfg(test)]
            let facts = test_dropped_uses(prog, d, facts);
            b.replayed.insert(d);
            replay.push((d, facts));
        }
        b.stats.replayed = b.replayed.len();
        b.stats.open += t0.elapsed();
        replay
    }

    /// The owners replayed.
    pub(crate) fn replayed(&self) -> &HashSet<DefId> { &self.replayed }

    /// The owners whose parse can do more than build their body's tree: a replayed one is parsed.
    pub(crate) fn needs_expand(&self) -> &HashSet<DefId> { &self.expand }

    /// The owners whose body is interface text: a body that calls one can type-check it (its
    /// hidden type, a constant's evaluation), replayed or not.
    #[cfg(test)]
    pub(crate) fn interface_bodies(&self) -> &HashSet<DefId> { &self.iface }

    /// The replayed owners `again` checked after all (lint_imports::Judge: a crate's import
    /// reports wait on them), `facts` their facts (`unclean`: the failed ones), taken out of the
    /// replayed: each one's stored verdict against its check, the differences described (a
    /// verdict that lacked a use is how a report would have been false), and its facts stored
    /// anew, as a checked owner's.
    pub(crate) fn rechecked(&mut self, prog: &Program, tcx: &Tcx, idents: &[u128], facts: &[(DefId, BodyFacts)], unclean: &HashSet<DefId>, again: &[DefId]) -> Vec<String> {
        let mut out = Vec::new();
        let none = BodyFacts::default();
        let mut by_blob: HashMap<usize, Vec<DefId>> = HashMap::new();
        let index = DefIndex::new(prog, tcx, idents);
        for &d in again {
            if self.replayed.remove(&d) { by_blob.entry(self.owners[&d].0).or_default().push(d); }
        }
        for (bi, mut ds) in by_blob {
            ds.sort_unstable();
            let blob = &self.blobs[bi];
            let mut table = &blob.raw[blob.table.0..blob.table.1];
            let mut resolver = FactResolver::read(&index, &mut table);
            for d in ds {
                self.stats.rechecked += 1;
                let stored = resolver.as_mut().and_then(|r| BodyFacts::decode(blob.facts(blob.entries[&self.owners[&d].1]), r));
                let fresh = if unclean.contains(&d) { None } else {
                    let f = facts.binary_search_by_key(&d, |x| x.0).map_or(&none, |i| &facts[i].1);
                    f.stored_for(prog, d).map(|mut f| { f.retain_uses(prog, |c| self.checked[c as usize]); f.canonical() })
                };
                let why = match (&stored, &fresh) {
                    (Some(s), Some(f)) => s.canonical().first_difference(prog, f),
                    (_, None) => Some("the body's check failed or left facts with positions".to_string()),
                    (None, Some(_)) => Some("its stored verdict reads no more".to_string()),
                };
                if let Some(why) = why {
                    self.stats.recheck_differ += 1;
                    out.push(format!("`{}`: {}", prog.def_path(d), why));
                }
                if let Some(f) = fresh.filter(|_| self.write && !self.verify) { self.fresh.push((d, f)); }
            }
        }
        out
    }

    /// Verify mode: the stored verdicts are compared, none replayed.
    pub(crate) fn verifying(&self) -> bool { self.verify }

    /// The evaluation of the checked crates' constants and statics said something (a report, an
    /// expectation met), which a later check must find said again: this check stores no item
    /// verdict it made, and no verdict of a body that holds a constant or static. Stored ones
    /// stay: what they stand for said nothing.
    pub(crate) fn evaluation_said_something(&mut self, prog: &Program) {
        for v in &mut self.items_found { *v = None; }
        let holders: HashSet<DefId> = (0..prog.defs.len() as u32).map(DefId)
            .filter(|&d| matches!(prog.def(d).kind, DefKind::Const | DefKind::Static))
            .filter_map(|d| holding_fn(prog, d))
            .collect();
        self.fresh.retain(|(d, _)| !holders.contains(d));
    }

    /// After the bodies (and their anonymous constants), before the facts are published: the
    /// facts of each fresh owner whose check was clean (`unclean`: the others) and that hold no
    /// position, to store. Verify mode: each against its stored verdict; the differences, as the
    /// check's internal errors.
    pub(crate) fn collect(&mut self, prog: &Program, facts: &[(DefId, BodyFacts)], unclean: &HashSet<DefId>) -> Vec<String> {
        let mut out = Vec::new();
        let mut owners: Vec<DefId> = self.owners.keys().copied().filter(|d| !self.replayed.contains(d)).collect();
        owners.sort_unstable();
        let none = BodyFacts::default();
        let checked = &self.checked;
        let tasks: Vec<&[DefId]> = slices(&owners).collect();
        let found: Vec<(DefId, Option<BodyFacts>)> = par_each(&tasks, |task| task.iter().map(|&d| {
            let stored = if unclean.contains(&d) { None } else {
                let f = facts.binary_search_by_key(&d, |x| x.0).map_or(&none, |i| &facts[i].1);
                f.stored_for(prog, d).map(|mut f| { f.retain_uses(prog, |c| checked[c as usize]); f.canonical() })
            };
            (d, stored)
        }).collect::<Vec<_>>()).into_iter().flatten().collect();
        for (d, stored) in found {
            let failed = unclean.contains(&d);
            if let Some(expected) = self.expected.remove(&d) {
                self.stats.verified += 1;
                let why = match &stored {
                    None if failed => Some("the body's check failed or met a file the load skipped".to_string()),
                    None => Some("the body's check left facts it cannot store (a position outside its item, relaxed Rust)".to_string()),
                    Some(f) => expected.canonical().first_difference(prog, f),
                };
                if let Some(why) = why {
                    self.stats.differ += 1;
                    out.push(format!("internal: a stored body verdict differs from the body's check: `{}`: {}", prog.def_path(d), why));
                }
            }
            if let Some(f) = stored.filter(|_| self.write && !self.verify) { self.fresh.push((d, f)); }
        }
        out
    }

    /// At the end of the check: the blob of each fresh crate with a body checked and stored anew,
    /// its replayed bodies' facts as they were (`blocked`: the check met a failure no body is
    /// charged with -- nothing stored), handed to `reuse` to store. What was counted.
    /// Writes the blobs: those `ahead` encoded while the crate lints ran, when they are still
    /// this check's (nothing checked after all since, no new late input, the check not blocked),
    /// else encoded now.
    pub(crate) fn store(mut self, reuse: &mut crate::check_reuse::Reuse, prog: &Program, tcx: &Tcx, blocked: bool, ahead: Option<Encoding>) -> Stats {
        if !self.write || self.verify { return self.stats; }
        let t0 = std::time::Instant::now();
        let ahead = ahead.filter(|a| !blocked && a.of == (self.fresh.len(), self.replayed.len()) && a.late == crate::sip::late_inputs());
        let encoding = ahead.unwrap_or_else(|| self.encoding(reuse, prog, tcx, blocked));
        self.stats.stored += encoding.stored;
        reuse.put_bodies(prog, encoding.new, encoding.keep, &encoding.ifaces);
        self.stats.store = t0.elapsed();
        self.stats
    }

    /// The blobs as `store` would write them now for a check that is not blocked, encoded ahead
    /// of its end; None: the check stores none.
    pub(crate) fn encode_ahead(&self, reuse: &crate::check_reuse::Reuse, prog: &Program, tcx: &Tcx) -> Option<Encoding> {
        (self.write && !self.verify).then(|| self.encoding(reuse, prog, tcx, false))
    }

    /// The blobs this check stores (`blocked`: no verdict it made) and those it keeps as they are.
    fn encoding(&self, reuse: &crate::check_reuse::Reuse, prog: &Program, tcx: &Tcx, blocked: bool) -> Encoding {
        let late = crate::sip::late_inputs();
        let idents = reuse.idents().to_vec();
        let mut fresh: Vec<Vec<(DefId, &BodyFacts)>> = (0..self.blobs.len()).map(|_| Vec::new()).collect();
        if !blocked {
            for (d, f) in &self.fresh { fresh[self.owners[d].0].push((*d, f)); }
        }
        let mut replayed: Vec<Vec<u128>> = vec![Vec::new(); self.blobs.len()];
        for d in &self.replayed { let (bi, key) = self.owners[d]; replayed[bi].push(key); }
        let (mut new, mut keep, mut ifaces) = (Vec::new(), Vec::new(), Vec::new());
        let index = DefIndex::new(prog, tcx, &idents);
        let (mut which, mut jobs) = (Vec::new(), Vec::new());
        let found: Vec<Option<&BodyFacts>> = self.items_found.iter().map(|f| f.as_ref().filter(|_| !blocked)).collect();
        for (bi, blob) in self.blobs.iter().enumerate() {
            if fresh[bi].is_empty() && found.get(bi).copied().flatten().is_none() {
                if !blob.raw.is_empty() {
                    keep.push((blob.base.key, blob.raw.clone()));
                    // (one stored under other interfaces keeps their table)
                    if blob.dirty.is_none() { ifaces.push((blob.krate, blob.base.iface)); }
                }
                continue;
            }
            ifaces.push((blob.krate, blob.base.iface));
            // (a stored item verdict replayed stays with the replayed bodies)
            if self.items_stored.get(bi).is_some_and(Option::is_some) && found.get(bi).copied().flatten().is_none() { replayed[bi].push(items_key(blob.base.key)); }
            // the stored table, extended, while its entries are carried (their facts name its
            // indices: carried only with it); else a new one
            let extends = if replayed[bi].is_empty() { None } else {
                let mut t = &blob.raw[blob.table.0..blob.table.1];
                FactResolver::read(&index, &mut t)
            };
            which.push(bi);
            jobs.push(Encode { extends, facts: &fresh[bi], items: found.get(bi).copied().flatten() });
        }
        // each fresh body's names (`dep_names`), on the pool
        let tasks: Vec<&[(DefId, BodyFacts)]> = if blocked { Vec::new() } else { slices(&self.fresh).collect() };
        let binds = if tasks.is_empty() { HashMap::new() } else { trait_binds(prog, &which.iter().map(|&bi| self.blobs[bi].krate).collect::<Vec<_>>()) };
        let named: HashMap<DefId, Vec<u64>> = par_each(&tasks, |task| task.iter().map(|(d, f)| (*d, dep_names(prog, *d, f, &binds))).collect::<Vec<_>>())
            .into_iter().flatten().collect();
        let mut stored = 0;
        for ((&bi, job), encoded) in which.iter().zip(&jobs).zip(encode_blobs(&index, &jobs)) {
            let blob = &self.blobs[bi];
            let carried: &[u128] = if job.extends.is_some() { &replayed[bi] } else { &[] };
            let mut made: Vec<(u128, Vec<u8>)> = encoded.bodies.iter().filter_map(|(d, v)| Some((self.owners[d].1, with_names(named.get(d)?, v)))).collect();
            stored += made.len();
            made.extend(encoded.items.iter().map(|v| (items_key(blob.base.key), with_names(&[], v))));
            let mut entries: Vec<(u128, &[u8])> = carried.iter().map(|key| (*key, blob.entry(blob.entries[key]))).collect();
            entries.extend(made.iter().map(|(key, v)| (*key, v.as_slice())));
            entries.sort_unstable_by_key(|e| e.0);
            entries.dedup_by_key(|e| e.0);
            new.push((blob.base.key, write_blob(reuse.stow_late(reuse.late_inputs_of(prog, blob.krate, &late)), &blob.base, &encoded.table, &entries)));
        }
        Encoding { new, keep, ifaces, stored, of: (self.fresh.len(), self.replayed.len()), late }
    }
}

/// A test's stand-in for a stored verdict that lacks a use (check_reuse_tests): the stored
/// facts of the owner whose path ends with RELAX_CHECK_REUSE_DROP_USES hold no import uses.
#[cfg(test)]
fn test_dropped_uses(prog: &Program, d: DefId, mut facts: BodyFacts) -> BodyFacts {
    if std::env::var("RELAX_CHECK_REUSE_DROP_USES").is_ok_and(|n| prog.def_path(d).ends_with(n.as_str())) {
        facts.import_uses = Default::default();
    }
    facts
}

/// The trait imports of the modules of crates `crates`: by module, the name each binds a trait
/// under and the names of that trait's items (`as _` and glob imports are always nodes:
/// check_reuse.rs). A call in the module's scope that writes an item's name can go through it.
fn trait_binds(prog: &Program, crates: &[u32]) -> HashMap<u32, Vec<(u64, Vec<u64>)>> {
    // (these lookups are no uses of the imports)
    let _quiet = crate::program::QuietLookups::begin();
    let name = |s: Sym| crate::cache::name_of(prog.syms.str(s).as_bytes());
    let mut out: HashMap<u32, Vec<(u64, Vec<u64>)>> = HashMap::new();
    for imp in prog.imports.iter() {
        let Some(bind) = imp.bind.filter(|_| !imp.glob && !imp.ext) else { continue };
        if !prog.mods.get(imp.module as usize).is_some_and(|m| crates.contains(&m.krate)) { continue; }
        let Some(t) = prog.lookup_in_module(imp.module, bind, true, &mut Vec::new()) else { continue };
        if prog.def(t).kind != DefKind::Trait { continue; }
        let items = prog.traits.get(prog.def(t).sub as usize).map_or(Vec::new(), |v| v.iter().map(|&i| name(prog.def(i).name)).collect());
        out.entry(imp.module).or_default().push((name(bind), items));
    }
    out
}

/// The names a body's check can read through beyond its body's text (check_reuse.rs
/// `body_dirty`): those its item's text writes (its signature and attributes besides its body),
/// those of the headers of the impls and traits it is an item of, the names of its modules (their
/// attributes set its lint levels), the imports its lookups went through, and the traits its
/// method calls may take: the traits it called methods of and the trait imports in its scope of
/// a trait with an item whose name it writes (`binds`: a trait in scope is named by no
/// identifier of the call). Sorted.
fn dep_names(prog: &Program, d: DefId, facts: &BodyFacts, binds: &HashMap<u32, Vec<(u64, Vec<u64>)>>) -> Vec<u64> {
    let def = prog.def(d);
    let mut names: Vec<u64> = Vec::new();
    let Some(pf) = prog.files.get(def.file as usize) else { return names };
    let ast = &pf.ast;
    let it = ast.item(def.item);
    let mut segs = vec![(it.lo, it.hi)];
    let mut at = def.parent;
    while at != crate::program::NO_DEF {
        let p = prog.def(at);
        match p.kind {
            DefKind::Impl | DefKind::Trait => {
                let Some(hf) = prog.files.get(p.file as usize) else { break };
                let item = hf.ast.item(p.item);
                let members: &[crate::ast::ItemId] = match &item.kind {
                    crate::ast::ItemKind::Impl(r) => hf.ast.list(hf.ast.row(*r).items),
                    crate::ast::ItemKind::Trait(r) => hf.ast.list(hf.ast.row(*r).items),
                    _ => &[],
                };
                let hi = members.iter().map(|m| hf.ast.item(*m).lo).min().unwrap_or(item.hi).max(item.lo);
                if p.file == def.file { segs.push((item.lo, hi)); }
                else { crate::cache::scan(&hf.src, &[(item.lo, hi)], &[], &mut names, &mut Vec::new()); }
            }
            DefKind::Mod => names.push(crate::cache::name_of(prog.syms.str(p.name).as_bytes())),
            _ => {}
        }
        at = p.parent;
    }
    crate::cache::scan(&pf.src, &segs, &[], &mut names, &mut Vec::new());
    names.sort_unstable();
    names.dedup();
    let mut m = def.scope;
    let mut traits = Vec::new();
    loop {
        for (bind, items) in binds.get(&m).into_iter().flatten() {
            if items.iter().any(|i| names.binary_search(i).is_ok()) { traits.push(*bind); }
        }
        match prog.mods.get(m as usize).and_then(|md| md.lexical_parent) { Some(p) => m = p, None => break }
    }
    names.extend(traits);
    let uses = &facts.import_uses;
    names.extend(uses.import.iter().map(|x| x.1).chain(uses.ext.iter().map(|x| x.1)).map(|s| crate::cache::name_of(prog.syms.str(s).as_bytes())));
    names.extend(facts.method_traits.iter().map(|&(_, t)| crate::cache::name_of(prog.syms.str(prog.def(t).name).as_bytes())));
    names.sort_unstable();
    names.dedup();
    names
}

/// `dep_names` of `bodies` (each of a crate of `crates`), on the pool, in their order: a resident
/// session asks before it commits an interface edit, as a check's store does when it ends.
pub(crate) fn body_names(prog: &Program, crates: &[u32], bodies: &[(DefId, &BodyFacts)]) -> Vec<Vec<u64>> {
    if bodies.is_empty() { return Vec::new(); }
    let binds = trait_binds(prog, crates);
    let tasks: Vec<_> = slices(bodies).collect();
    par_each(&tasks, |task| task.iter().map(|&(d, f)| dep_names(prog, d, f, &binds)).collect::<Vec<_>>()).into_iter().flatten().collect()
}

/// The live definitions of the crates a resident session collects again, by stable identity
/// (`def_key_in`) while they are collected: the same item is another DefId after.
pub(crate) struct CrateKeys {
    keys: Vec<((u32, u128), DefId)>,
    /// The modules with a definition of their own: (module, its definition).
    modules: Vec<(u32, DefId)>,
}

impl CrateKeys {
    pub(crate) fn of(prog: &Program, tcx: &Tcx, crates: &[u32]) -> CrateKeys {
        let idents: Vec<u128> = (0..prog.crates.len() as u32).map(|c| crate::check_reuse::ident(prog, c)).collect();
        let defs: Vec<DefId> = (0..prog.defs.len() as u32).map(DefId).filter(|&d| crates.contains(&prog.def(d).krate) && prog.is_live_def(d)).collect();
        let tasks: Vec<_> = slices(&defs).collect();
        let keys = par_each(&tasks, |task| {
            let mut memo = Memo::default();
            task.iter().map(|&d| ((def_kind_code(&prog.def(d).kind), def_key_in(prog, tcx, &idents, &mut memo.keys, &mut memo.files, d)), d)).collect::<Vec<_>>()
        }).into_iter().flatten().collect();
        let modules = prog.mods.iter().enumerate().filter(|(m, x)| crates.contains(&x.krate) && x.def != crate::program::NO_DEF
            && { let def = prog.def(x.def); def.kind == DefKind::Mod && def.sub == *m as u32 }).map(|(m, x)| (m as u32, x.def)).collect();
        CrateKeys { keys, modules }
    }
}

/// Where the definitions of the crates collected again went (`CrateKeys` before and after).
/// Facts cross the recollection through it (`moved`); a definition of any other crate is itself.
pub(crate) struct Moved<'a> {
    prog: &'a Program,
    crates: &'a [u32],
    defs: HashMap<DefId, DefId>,
    modules: HashMap<u32, u32>,
}

impl<'a> Moved<'a> {
    pub(crate) fn new(prog: &'a Program, crates: &'a [u32], before: &CrateKeys, after: &CrateKeys) -> Moved<'a> {
        // (two definitions of one identity: neither stands for the other)
        let only = |keys: &CrateKeys| {
            let mut only: HashMap<(u32, u128), Option<DefId>> = HashMap::with_capacity(keys.keys.len());
            for &(k, d) in &keys.keys { only.entry(k).and_modify(|x| *x = None).or_insert(Some(d)); }
            only
        };
        let (old, new) = (only(before), only(after));
        let defs: HashMap<DefId, DefId> = old.iter().filter_map(|(k, d)| Some(((*d)?, (*new.get(k)?)?))).collect();
        let at: HashMap<DefId, u32> = after.modules.iter().map(|&(m, d)| (d, m)).collect();
        let modules = before.modules.iter().filter_map(|&(m, d)| Some((m, *at.get(defs.get(&d)?)?))).collect();
        Moved { prog, crates, defs, modules }
    }

    /// The definition `d` is now.
    pub(crate) fn of(&self, d: DefId) -> Option<DefId> {
        if d.is_body_local() {
            let owner = d.body_owner();
            let now = self.of(owner)?;
            return if now == owner { Some(d) } else { crate::cache::body_local_def(self.prog, now, d.body_ord() as u32) };
        }
        // (a definition collected again is a module of its crate now: `recollect_check_crate`)
        if self.crates.contains(&self.prog.defs.get(d.0 as usize)?.krate) { self.defs.get(&d).copied() } else { Some(d) }
    }

    /// `facts` with every definition and module where it is now; None: one is gone.
    pub(crate) fn moved(&self, facts: &BodyFacts) -> Option<BodyFacts> {
        let mut bytes = Vec::new();
        if !facts.encode(&mut Here, &mut bytes) { return None; }
        BodyFacts::decode(&bytes, &mut &*self)
    }
}

/// Facts written for this process alone: every value is its own index.
struct Here;

impl FactCodec for Here {
    fn def(&mut self, d: DefId) -> Option<u32> { Some(d.0) }
    fn module(&mut self, m: u32) -> Option<u32> { Some(m) }
    fn krate(&mut self, k: u32) -> Option<u32> { Some(k) }
    fn sym(&mut self, s: Sym) -> Option<u32> { Some(s) }
}

impl FactDecodec for &Moved<'_> {
    fn def(&mut self, i: u32) -> Option<DefId> { self.of(DefId(i)) }
    fn module(&mut self, m: u32) -> Option<u32> {
        if self.crates.contains(&self.prog.mods.get(m as usize)?.krate) { self.modules.get(&m).copied() } else { Some(m) }
    }
    fn krate(&mut self, k: u32) -> Option<u32> { Some(k) }
    fn sym(&mut self, s: u32) -> Option<Sym> { Some(s) }
}

/// A stored entry: its names (`dep_names`), then its facts.
fn with_names(names: &[u64], facts: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 8 * names.len() + facts.len());
    out.extend_from_slice(&(names.len() as u32).to_le_bytes());
    for n in names { out.extend_from_slice(&n.to_le_bytes()); }
    out.extend_from_slice(facts);
    out
}

/// A blob: the version, the worktree it is bound to and the late inputs (crate, kind, name, value)
/// as check_reuse.rs stores them (`Reuse::stow_late`: tree 0, worktree-free), the interfaces its
/// bodies were checked against (`base`), the table (its length first), the bodies by key (key,
/// length, entry: `with_names`).
fn write_blob((tree, late): (u128, Vec<(String, u8, String, u128)>), base: &crate::check_reuse::BodyBase, table: &FactTable<'_, '_>, entries: &[(u128, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut tb = Vec::new();
    table.write(&mut tb);
    let mut w = W(&mut out);
    w.u32(BLOB_VERSION);
    w.u128(tree);
    w.u32(late.len() as u32);
    for (c, kind, name, hash) in &late { w.str(c); w.u8(*kind); w.str(name); w.u128(*hash); }
    w.u128(base.iface);
    w.u32(base.deps.len() as u32);
    for &(ident, iface) in &base.deps { w.u128(ident); w.u128(iface); }
    w.u32(tb.len() as u32);
    w.0.extend_from_slice(&tb);
    w.u32(entries.len() as u32);
    for (key, bytes) in entries { w.u128(*key); w.u32(bytes.len() as u32); w.0.extend_from_slice(bytes); }
    out
}

/// A blob read (`write_blob`): its worktree and late inputs as stored, the interfaces, and the
/// table's range and each body's entry.
struct Parsed {
    tree: u128,
    late: Vec<(String, u8, String, u128)>,
    iface: u128,
    deps: Vec<(u128, u128)>,
    table: (usize, usize),
    entries: HashMap<u128, Entry>,
}

fn parse_blob(p: &[u8]) -> Option<Parsed> {
    let mut r = R(p);
    let at = |r: &R| p.len() - r.0.len();
    if r.u32()? != BLOB_VERSION { return None; }
    let tree = r.u128()?;
    let mut late = Vec::new();
    for _ in 0..r.u32()? { late.push((r.str()?, r.u8()?, r.str()?, r.u128()?)); }
    let iface = r.u128()?;
    let mut deps = Vec::new();
    for _ in 0..r.u32()? { deps.push((r.u128()?, r.u128()?)); }
    let n = r.u32()? as usize;
    let lo = at(&r);
    r.take(n)?;
    let table = (lo, lo + n);
    let mut entries = HashMap::new();
    for _ in 0..r.u32()? {
        let key = r.u128()?;
        let n = r.u32()? as usize;
        let lo = at(&r);
        let mut e = R(r.take(n)?);
        let names = e.u32()? as usize;
        e.take(names.checked_mul(8)?)?;
        entries.insert(key, Entry { at: lo, facts: lo + n - e.0.len(), hi: lo + n });
    }
    r.0.is_empty().then_some(Parsed { tree, late, iface, deps, table, entries })
}

/// Little-endian table output, following check_reuse's length-prefixed encoding.
struct W<'a>(&'a mut Vec<u8>);

/// Keeps the table's scalar and string encoding together so the reader mirrors it.
impl W<'_> {
    /// Writes a late input's kind.
    fn u8(&mut self, x: u8) { self.0.push(x); }
    /// Writes a table count or index in a process-independent byte order.
    fn u32(&mut self, x: u32) { self.0.extend_from_slice(&x.to_le_bytes()); }
    /// Writes an identity or key without depending on machine endianness.
    fn u128(&mut self, x: u128) { self.0.extend_from_slice(&x.to_le_bytes()); }
    /// Prefixes UTF-8 text with its byte length so adjacent names remain distinct.
    fn str(&mut self, s: &str) { self.u32(s.len() as u32); self.0.extend_from_slice(s.as_bytes()); }
}

/// A table-prefix reader whose remaining slice preserves the body bytes following the table.
struct R<'a>(&'a [u8]);

/// Checks byte availability before every scalar or text read, avoiding limits unrelated to the input.
impl<'a> R<'a> {
    /// Takes an available prefix, rejecting truncation before splitting the input.
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n { return None; }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    /// Reads a late input's kind.
    fn u8(&mut self) -> Option<u8> { Some(self.take(1)?[0]) }
    /// Reads a count or index in the writer's little-endian order.
    fn u32(&mut self) -> Option<u32> { Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?)) }
    /// Reads a complete crate identity or definition key.
    fn u128(&mut self) -> Option<u128> { Some(u128::from_le_bytes(self.take(16)?.try_into().ok()?)) }
    /// Rejects truncated or invalid UTF-8 names instead of inventing a replacement symbol.
    fn str(&mut self) -> Option<String> { let n = self.u32()? as usize; String::from_utf8(self.take(n)?.to_vec()).ok() }
}

#[cfg(test)]
thread_local! {
    /// Opts one check on the test thread into the codec proof without changing ordinary checks.
    pub(crate) static FACT_CODEC_CHECK: Cell<bool> = const { Cell::new(false) };
    /// The checked owners the proof found unstorable (facts with positions), by path.
    pub(crate) static FACT_CODEC_REFUSED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Proves stored facts keep their meaning with a fresh resolver, before publishing the original facts.
#[cfg(test)]
pub(crate) fn assert_round_trip(prog: &Program, tcx: &Tcx, own_all: &[bool], facts: &[(DefId, relax_types::body_facts::BodyFacts)]) {
    let idents: Vec<_> = (0..prog.crates.len()).map(|k| crate::check_reuse::ident(prog, k as u32)).collect();
    let index = DefIndex::new(prog, tcx, &idents);
    let mut table = FactTable::new(&index);
    let mut encoded = Vec::new();
    let mut storable = Vec::new();
    let mut failed = 0;
    for (owner, facts) in facts {
        let krate = prog.def(*owner).krate;
        if !own_all[krate as usize] { continue; }
        let Some(stored) = facts.stored_for(prog, *owner) else {
            FACT_CODEC_REFUSED.with(|r| r.borrow_mut().push(prog.def_path(*owner)));
            continue;
        };
        let mut bytes = Vec::new();
        if stored.encode(&mut table, &mut bytes) { encoded.push((*owner, bytes)); storable.push((*owner, stored)); } else { failed += 1; }
    }
    let mut bytes = Vec::new();
    table.write(&mut bytes);
    // the pool's encoding, from keys nothing computed yet, writes the bytes one thread writes:
    // two blobs of the same bodies side by side
    let cold = DefIndex::new(prog, tcx, &idents);
    let refs: Vec<(DefId, &relax_types::body_facts::BodyFacts)> = storable.iter().map(|(d, f)| (*d, f)).collect();
    let jobs = [Encode { extends: None, facts: &refs, items: None }, Encode { extends: None, facts: &refs, items: None }];
    for pooled in encode_blobs(&cold, &jobs) {
        let mut pooled_table = Vec::new();
        pooled.table.write(&mut pooled_table);
        assert!(pooled_table == bytes, "the pool's body-fact table differs from one thread's");
        assert!(pooled.bodies == encoded, "the pool's body-fact bytes differ from one thread's");
    }
    // a stored table extended by its own bodies adds nothing and writes them as they were
    let mut tail = bytes.as_slice();
    let read = FactResolver::read(&cold, &mut tail).expect("body-fact table did not decode");
    assert!(tail.is_empty(), "body-fact table left trailing bytes");
    let again = encode_blobs(&cold, &[Encode { extends: Some(read.fork()), facts: &refs, items: None }]).remove(0);
    let mut extended = Vec::new();
    again.table.write(&mut extended);
    assert!(extended == bytes && again.bodies == encoded, "a stored table extended by its own bodies changed");
    // each body decodes to its facts, in slices on the pool, in the order asked
    let tables = [Some(read)];
    let asked: Vec<Stored> = encoded.iter().map(|(d, b)| (0, *d, b.as_slice())).collect();
    let decoded = decode_bodies(&tables, &asked);
    assert_eq!(decoded.len(), storable.len(), "a body was not decoded");
    for ((owner, stored), (d, facts)) in storable.iter().zip(decoded) {
        assert_eq!(*owner, d, "bodies decoded out of order");
        let facts = facts.unwrap_or_else(|| panic!("body facts did not decode: {}", prog.def_path(d)));
        assert!(stored.same_stored(&facts), "body facts changed through the store codec: {}", prog.def_path(d));
    }
    assert!(!encoded.is_empty(), "no body facts exercised the store codec");
    assert_eq!(failed, 0, "storable test owners had no stable fact encoding");
}

#[cfg(test)]
mod tests {
    //! Body verdicts end to end: each check runs in a child process (check_reuse_tests.rs
    //! `reuse_child`) on a package on disk -- crate `pkg` (lib.rs) and binary `bin0` (bin.rs) --
    //! with the verdict store in its `store` folder. A check that replays prints what a check of
    //! every crate prints, and Verify mode finds every stored verdict as the body's check.
    use std::path::{Path, PathBuf};

    /// One child check: its diagnostic lines, its stderr, the bodies it replayed, and in Verify
    /// mode how many stored verdicts differ.
    struct Run { diags: Vec<String>, err: String, replayed: usize, differ: Option<usize> }

    fn check(dir: &Path, reuse: bool, env: &[(&str, &str)]) -> Run {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "check_reuse_tests::reuse_child", "--nocapture", "--test-threads=1", "--format=terse"])
            .env("RELAX_CHECK_REUSE_CHILD", dir).env_remove("RELAX_LINT_FLAGS").env_remove("RELAX_CHECK_REUSE_STORE").env_remove("RELAX_CACHE");
        if reuse { cmd.env("RELAX_CHECK_REUSE_STORE", dir.join("store")); }
        for (k, v) in env { cmd.env(k, v); }
        let out = crate::test_child::output(&mut cmd);
        let (stdout, err) = (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned());
        assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{err}");
        let lines: Vec<&str> = err.lines().chain(stdout.lines()).collect();
        let diags = lines.iter().filter(|l| l.contains(": warning: ") || l.contains(": error: ") || l.contains("internal: ") || coded_error(l)).map(|l| l.to_string()).collect();
        let after = |what: &str| lines.iter().find_map(|l| l.strip_prefix("relax check: ")?.split_once(what).map(|(a, b)| (a.to_string(), b.to_string())));
        let replayed = after(" bodies replayed from stored verdicts").map_or(0, |(n, _)| n.split(' ').next().unwrap().parse().unwrap());
        let differ = after(" stored body verdicts verified, ").map(|(_, n)| n.split(' ').next().unwrap().parse().unwrap());
        Run { diags, err, replayed, differ }
    }

    /// A package folder with `files`, its store empty.
    fn package(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("relax-check-bodies-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::pack::ensure_private_dir(&dir.join("store")).unwrap();
        for (f, src) in files { std::fs::write(dir.join(f), src).unwrap(); }
        dir
    }

    /// The check reusing verdicts (`env` set) printing what the check of every crate prints, and
    /// Verify mode finding each stored verdict as its body's check left it.
    fn alike(dir: &Path, env: &[(&str, &str)], what: &str) -> Run {
        let reused = check(dir, true, env);
        let full = check(dir, false, env);
        assert_eq!(reused.diags, full.diags, "{what}: replaying prints what a full check prints\n{}", reused.err);
        let mut venv = env.to_vec();
        venv.push(("RELAX_CACHE", "verify"));
        let verify = check(dir, true, &venv);
        assert!(verify.differ == Some(0) && !verify.diags.iter().any(|d| d.contains("internal: ")), "{what}: a stored verdict differs from its body's check\n{}", verify.err);
        reused
    }

    /// An edit checked against the verdicts stored under the old interfaces (red/green): Verify
    /// mode finds each verdict that stands as its body's check, then the reusing check prints what
    /// a full one does (`alike`).
    fn red_green(dir: &Path, env: &[(&str, &str)], what: &str) -> Run {
        let mut venv = env.to_vec();
        venv.push(("RELAX_CACHE", "verify"));
        let verify = check(dir, true, &venv);
        assert!(verify.differ == Some(0) && !verify.diags.iter().any(|d| d.contains("internal: ")), "{what}: a verdict that stands under the new interfaces differs from its body's check\n{}", verify.err);
        alike(dir, env, what)
    }

    /// A package checked, `lib.rs` edited from `lib` to `edited`, and checked under red/green.
    fn edited(name: &str, lib: &str, edited: &str, bin: &str, what: &str) -> Run {
        let dir = package(name, &[("lib.rs", lib), ("bin.rs", bin)]);
        check(&dir, true, &[]);
        std::fs::write(dir.join("lib.rs"), edited).unwrap();
        let r = red_green(&dir, &[], what);
        let _ = std::fs::remove_dir_all(&dir);
        r
    }

    /// An error line: `file:line:col: E0308: message`.
    fn coded_error(l: &str) -> bool {
        l.split(": ").nth(1).is_some_and(|c| c.len() == 5 && c.starts_with('E') && c[1..].bytes().all(|b| b.is_ascii_digit()))
    }

    fn has_error(r: &Run, at: &str) -> bool { r.diags.iter().any(|d| d.contains(at) && coded_error(d)) }

    #[test]
    fn red_green_signature_edit_replays_the_bodies_that_do_not_name_it() {
        let fns: String = (0..20).map(|i| format!("pub fn f{i}() -> u32 {{ {i} }}\n")).collect();
        let lib = format!("{fns}pub fn sig(x: u32) -> u32 {{ x }}\npub fn user() -> u32 {{ sig(1) }}\n");
        let r = edited("rg-sig", &lib, &lib.replace("sig(x: u32) -> u32", "sig(x: u32, _y: u32) -> u32"),
            "fn main() { pkg::f0(); pkg::user(); }\n", "a parameter added to a called fn");
        assert!(r.replayed >= 20, "the 20 bodies that name no edited item are replayed\n{}", r.err);
        assert!(has_error(&r, "lib.rs:22:"), "the caller is checked against the new signature: {:?}", r.diags);
    }

    #[test]
    fn red_green_std_trait_import_removed_checks_its_method_calls() {
        let lib = "use core::fmt::Write;\npub fn w(s: &mut String) -> core::fmt::Result { s.write_str(\"x\") }\npub fn other() -> u32 { 3 }\n";
        let r = edited("rg-std-trait-out", lib, &lib.replace("use core::fmt::Write;\n", "\n"),
            "fn main() { let _ = pkg::w(&mut String::new()); pkg::other(); }\n", "a std trait's import removed");
        assert!(r.replayed >= 1, "`other` is replayed\n{}", r.err);
        assert!(has_error(&r, "lib.rs:2:"), "`s.write_str` finds no trait in scope: {:?}", r.diags);
    }

    #[test]
    fn red_green_std_trait_import_added_checks_the_calls_it_makes_ambiguous() {
        let lib = "pub trait Local { fn write_str(&mut self, _: &str) -> core::fmt::Result { Ok(()) } }\nimpl Local for String {}\n\
            \npub fn w(s: &mut String) -> core::fmt::Result { s.write_str(\"x\") }\npub fn other() -> u32 { 3 }\n";
        let r = edited("rg-std-trait-in", lib, &lib.replacen("\n\n", "\nuse core::fmt::Write;\n", 1),
            "fn main() { let _ = pkg::w(&mut String::new()); pkg::other(); }\n", "a std trait imported");
        assert!(r.replayed >= 1, "`other` is replayed\n{}", r.err);
        assert!(has_error(&r, "lib.rs:4:"), "two traits in scope give `s.write_str`: {:?}", r.diags);
    }

    #[test]
    fn red_green_trait_import_added_checks_the_calls_it_makes_ambiguous() {
        let lib = "pub mod t {\n    pub trait A { fn go(&self) -> u32 { 1 } }\n    pub trait B { fn go(&self) -> u32 { 2 } }\n    impl A for u8 {}\n    impl B for u8 {}\n}\n\
            use t::A;\n\npub fn call() -> u32 { 5u8.go() }\npub fn other() -> u32 { 3 }\n";
        let r = edited("rg-trait-in", lib, &lib.replace("use t::A;\n\n", "use t::A;\nuse t::B;\n"),
            "fn main() { pkg::call(); pkg::other(); }\n", "a second trait with the method imported");
        assert!(r.replayed >= 1, "`other` is replayed\n{}", r.err);
        assert!(has_error(&r, "lib.rs:9:"), "`5u8.go()` is ambiguous: {:?}", r.diags);
    }

    #[test]
    fn red_green_blanket_impl_removed_checks_its_method_calls() {
        let lib = "pub trait Tr { fn go(&self) -> u32; }\nimpl<T: Copy> Tr for T { fn go(&self) -> u32 { 2 } }\npub fn call() -> u32 { 7u32.go() }\npub fn other() -> u32 { 3 }\n";
        let r = edited("rg-blanket", lib, &lib.replace("impl<T: Copy> Tr for T { fn go(&self) -> u32 { 2 } }\n", "\n"),
            "fn main() { pkg::call(); pkg::other(); }\n", "a blanket impl removed");
        assert!(r.replayed >= 1, "`other` is replayed\n{}", r.err);
        assert!(has_error(&r, "lib.rs:3:"), "`7u32.go()` finds no impl: {:?}", r.diags);
    }

    #[test]
    fn red_green_inherent_method_edit_checks_its_callers() {
        let lib = "pub struct S;\nimpl S { pub fn m(&self) -> u32 { 1 } }\npub fn call() -> u32 { S.m() }\npub fn other() -> u32 { 3 }\n";
        let r = edited("rg-inherent", lib, &lib.replace("m(&self) -> u32 { 1 }", "m(&self) -> u64 { 1 }"),
            "fn main() { pkg::call(); pkg::other(); }\n", "an inherent method's return type edited");
        assert!(r.replayed >= 1, "`other` is replayed\n{}", r.err);
        assert!(has_error(&r, "lib.rs:3:"), "`S.m()` returns another type: {:?}", r.diags);
    }

    #[test]
    fn red_green_glob_import_edit_checks_the_crate() {
        let lib = "pub mod a { pub fn h() -> u32 { 1 } }\npub mod b { pub fn h() -> u64 { 2 } }\nuse a::*;\npub fn call() -> u32 { h() }\npub fn other() -> u32 { 3 }\n";
        let r = edited("rg-glob", lib, &lib.replace("use a::*;", "use b::*;"),
            "fn main() { pkg::call(); pkg::other(); }\n", "a glob import's module edited");
        assert!(has_error(&r, "lib.rs:4:"), "`h()` is the other module's: {:?}", r.diags);
    }

    #[test]
    fn red_green_macro_edit_checks_its_invocations() {
        let lib = "macro_rules! two { () => { 2u32 } }\npub fn call() -> u32 { two!() }\npub fn other() -> u32 { 3 }\n";
        let r = edited("rg-macro", lib, &lib.replace("2u32", "2u64"),
            "fn main() { pkg::call(); pkg::other(); }\n", "a macro's expansion edited");
        assert!(r.replayed >= 1, "`other` is replayed\n{}", r.err);
        assert!(has_error(&r, "lib.rs:1:"), "`two!()` expands to another type: {:?}", r.diags);
    }

    #[test]
    fn contracts_replay_rejects_bad_postconditions_and_names() {
        let lib = "#[relax::ensures(ret < 3)] pub fn bad(i: usize) -> usize { i }\n\
                   #[relax::requires(other > 0)] pub fn invalid(_x: u32) {}\n";
        let dir = package("contract_errors", &[("lib.rs", lib), ("bin.rs", "fn main() {}\n")]);
        let bad = check(&dir, true, &[]);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(bad.err.contains("E9004") && bad.err.contains("E9005") && bad.err.contains("reuse child exit 1"), "{}", bad.err);
    }

    #[test]
    fn contracts_replay_and_reject_changed_obligations() {
        let lib = "#[relax::requires(i < 8)] #[relax::no_panic] pub fn at(a: &[u8; 8], i: usize) -> u8 { a[i] }\n";
        let bin = "fn main() { let _ = pkg::at(&[0; 8], 7); }\n";
        let dir = package("contracts", &[("lib.rs", lib), ("bin.rs", bin)]);
        let first = check(&dir, true, &[]);
        assert!(first.err.contains("reuse child exit 0"), "{}", first.err);
        std::fs::write(dir.join("bin.rs"), format!("{bin}fn extra() {{}}\n")).unwrap();
        let warm = check(&dir, true, &[]);
        assert!(warm.err.contains("reuse child exit 0") && warm.replayed > 0, "{}", warm.err);
        std::fs::write(dir.join("lib.rs"), lib.replace("i < 8", "i < 7")).unwrap();
        let bad = check(&dir, true, &[]);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(bad.err.contains("E9003") && bad.err.contains("reuse child exit 1"), "{}", bad.err);
    }

    #[test]
    fn effects_replay_keeps_the_unchanged_callers_edge() {
        let lib = "#[makepad::bounded_loop] pub fn checked() { leaf(); }\nfn leaf() {}\n";
        let bin = "#[makepad::bounded_loop] fn main() { pkg::checked(); }\n";
        let dir = package("effects", &[("lib.rs", lib), ("bin.rs", bin)]);
        let env = [("RELAX_CHECK_TEST_UNPARSED", "1")];
        let first = check(&dir, true, &env);
        assert!(first.err.contains("reuse child exit 0"), "{}", first.err);
        let changed = lib.replace("fn leaf() {}", "fn leaf() { loop {} }")
            .replace("checked() { leaf();", "checked() {\n    /* shifted */ leaf();");
        std::fs::write(dir.join("lib.rs"), changed).unwrap();
        let edited = check(&dir, true, &env);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(edited.replayed > 0 && edited.err.contains("replayed body not parsed: pkg::checked"), "{}", edited.err);
        assert!(edited.err.contains("main -> checked -> leaf -> unproven loop") && edited.err.contains("reuse child exit 1"), "{}", edited.err);
        assert!(edited.err.contains("lib.rs:2:"), "the replayed call moved to the second line: {}", edited.err);
        assert!(edited.err.contains(": E9001:") && !edited.err.contains("internal:"), "{}", edited.err);
    }

    #[test]
    fn effects_replay_sees_a_new_rank_in_an_unchanged_caller() {
        let lib = |low: &str, high: &str| format!("pub struct Guard;\nimpl Drop for Guard {{ fn drop(&mut self) {{}} }}\npub struct Table;\nimpl Table {{\n\
            {low} pub fn low(&self) -> Guard {{ Guard }}\n{high} pub fn high(&self) -> Guard {{ Guard }}\n}}\n#[relax::no_alloc] pub fn leaf() {{}}\n");
        let bin = "fn inner(t: &pkg::Table) { let _g = t.low(); }\nfn main() { let t = pkg::Table; let _g = t.high(); inner(&t); }\n";
        let dir = package("effects_rank", &[("lib.rs", &lib("", "")), ("bin.rs", bin)]);
        let first = check(&dir, true, &[]);
        assert!(first.err.contains("reuse child exit 0"), "{}", first.err);
        std::fs::write(dir.join("lib.rs"), lib("#[relax::lock_rank(1)]", "#[relax::lock_rank(8)]")).unwrap();
        let edited = check(&dir, true, &[]);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(edited.err.contains("E9002") && edited.err.contains("reuse child exit 1"), "{}", edited.err);
    }

    #[test]
    fn body_verdict_replays_warning_with_shifted_line_numbers() {
        let lib = "pub fn a() {}\npub fn b() { let mut x = 1; let _ = x; }\n";
        let dir = package("shifted", &[("lib.rs", lib), ("bin.rs", "fn main() { pkg::a(); pkg::b(); }\n")]);
        let first = check(&dir, true, &[]);
        assert!(first.diags.iter().any(|d| d.contains("lib.rs:2:") && d.ends_with("[unused_mut]")), "{:?}", first.diags);
        let changed = lib.replace("pub fn a() {}", "pub fn a() {\n\n\n\n}")
            .replace("b() { let mut", "b() {\n    /* moved */ let mut");
        std::fs::write(dir.join("lib.rs"), changed).unwrap();
        let r = alike(&dir, &[], "lines added above and within a body with a warning");
        assert_eq!(r.replayed, 2, "`a` and `b` are replayed with the warning at its new position\n{}", r.err);
        assert!(r.diags.iter().any(|d| d.contains("lib.rs:7:") && d.ends_with("[unused_mut]")), "the warning moves with its line: {:?}", r.diags);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn body_verdict_replays_expect_attr_fulfilled() {
        // expectations on the fn, on its impl and in an inline module's inner attributes
        let lib = "pub fn a() {}\n#[expect(unused_mut)]\npub fn b() { let mut x = 1; let _ = x; }\n\
            pub struct S;\n#[expect(unused_mut)]\nimpl S { pub fn d() { let mut z = 3; let _ = z; } }\n\
            pub mod inner {\n    #![expect(unused_mut)]\n    pub fn c() { let mut y = 2; let _ = y; }\n}\n";
        let dir = package("expect", &[("lib.rs", lib), ("bin.rs", "fn main() { pkg::a(); pkg::b(); pkg::S::d(); pkg::inner::c(); }\n")]);
        let first = check(&dir, true, &[]);
        assert!(first.diags.is_empty(), "every expectation is met: {:?}", first.diags);
        std::fs::write(dir.join("lib.rs"), lib.replace("pub fn a() {}", "pub fn a() {\n\n\n}")).unwrap();
        let r = alike(&dir, &[], "lines added above bodies that meet expectations");
        assert_eq!(r.replayed, 4, "`a`, `b`, `d` and `c` are replayed\n{}", r.err);
        assert!(r.diags.is_empty(), "no expectation is unfulfilled: {:?}", r.diags);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn body_verdict_replays_async_const_and_rpit_fns() {
        let lib = "pub async fn r() -> u32 { 1 }\npub const fn k() -> u32 { 3 }\npub fn f() -> impl Copy { 5u32 }\npub fn leaf() -> u32 { 7 }\n";
        let dir = package("iface-bodies", &[("lib.rs", lib), ("bin.rs", "fn main() { let _ = pkg::r(); let _ = pkg::k(); let _ = pkg::f(); let _ = pkg::leaf(); }\n")]);
        check(&dir, true, &[]);
        std::fs::write(dir.join("lib.rs"), lib.replace("{ 7 }", "{ 8 }")).unwrap();
        let r = alike(&dir, &[], "a leaf body edited");
        assert_eq!(r.replayed, 3, "the async, const and `impl Copy` fns are replayed\n{}", r.err);
        // the `impl Copy` fn's body is its callers' interface: they are checked, the bodies that
        // do not name it replayed (red/green)
        std::fs::write(dir.join("lib.rs"), lib.replace("{ 7 }", "{ 8 }").replace("5u32", "6u32")).unwrap();
        let r = red_green(&dir, &[], "an `impl Trait` fn's body edited");
        assert_eq!(r.replayed, 3, "the async and const fns and `leaf` are replayed, `f` and its caller `main` checked\n{}", r.err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn body_verdict_skips_fn_body_parse_for_macro_free_replay() {
        let dir = package("parse", &[
            ("lib.rs", "pub mod m;\npub mod e;\npub fn leaf() -> u32 { 7 }\n"),
            ("m.rs", "pub fn z() -> u32 { let a = 1; a + 1 }\n"),
            ("e.rs", "pub fn name() -> Option<&'static str> { option_env!(\"RELAX_CHECK_BODIES_TEST_UNSET\") }\n"),
            ("bin.rs", "fn main() { pkg::leaf(); pkg::m::z(); pkg::e::name(); }\n"),
        ]);
        let env = [("RELAX_CHECK_TEST_UNPARSED", "1")];
        check(&dir, true, &env);
        std::fs::write(dir.join("lib.rs"), "pub mod m;\npub mod e;\npub fn leaf() -> u32 { 8 }\n").unwrap();
        let r = alike(&dir, &env, "a leaf body edited");
        assert_eq!(r.replayed, 2, "`z` and `name` are replayed\n{}", r.err);
        let unparsed: Vec<&str> = r.err.lines().filter_map(|l| l.strip_prefix("relax check: replayed body not parsed: ")).collect();
        // (a body that reads a late input is parsed: its macro records the input)
        assert_eq!(unparsed, ["pkg::m::z"], "only the replayed body that calls no macro is left unparsed\n{}", r.err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_file_digest_cache_hits_unchanged_files_in_edited_crate() {
        let mods: Vec<(String, String)> = (0..9).map(|i| (format!("m{i}.rs"), format!("pub fn f() -> u32 {{ {i} }}\n"))).collect();
        let lib: String = (0..9).map(|i| format!("pub mod m{i};\n")).collect::<String>() + "pub fn leaf() -> u32 { 7 }\n";
        let mut files: Vec<(&str, &str)> = mods.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        files.push(("lib.rs", &lib));
        files.push(("bin.rs", "fn main() { pkg::leaf(); }\n"));
        let dir = package("digests", &files);
        let env = [("RELAX_CHECK_TIMES", "1")];
        check(&dir, true, &env);
        std::fs::write(dir.join("m3.rs"), "pub fn f() -> u32 { 33 }\n").unwrap();
        let r = check(&dir, true, &env);
        assert!(r.err.lines().any(|l| l == "relax check: file digests by file: 9 from the store, 1 computed"), "{}", r.err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lazily parsed body's `const { line!() }` is its line with no byte of the body changed
    /// (its macros expand only when it is parsed): its verdict key changes when a line is added
    /// above it, as an eager body's does through its expansion, and a lazy body that cannot read
    /// its place keeps its key across the shift.
    #[test]
    fn check_bodies_lazy_anon_const_line_macro_invalidates_on_shift() {
        isolated_test!(check_bodies_lazy_anon_const_line_macro_invalidates_on_shift);
        let src = "pub fn a() {}\npub fn at() -> u32 { let x = 1; x + const { line!() } }\npub fn plain() -> u32 { let x = 1; x + 2 }\n";
        let shifted = src.replace("pub fn a() {}", "pub fn a() {\n}");
        let dir = std::env::temp_dir().join(format!("relax-check-bodies-lazy-line-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let keys = |src: &str, lazy: bool| -> Vec<u128> {
            crate::parser::LAZY_AUTO.store(lazy, std::sync::atomic::Ordering::Relaxed);
            let path = dir.join("lib.rs");
            std::fs::write(&path, src).unwrap();
            let session = std::sync::Arc::new(crate::Session::default());
            let mut prog = crate::program::Program::new(&session);
            std::sync::Arc::make_mut(&mut prog.macros).s2_fmt = true;
            prog.load_crate("lazy_line", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
            let places = crate::check_reuse::CratePlaces::default();
            ["at", "plain"].iter().map(|name| {
                let d = (0..prog.defs.len() as u32).map(crate::program::DefId).find(|&d| prog.name(d) == *name).unwrap();
                assert_eq!(prog.fn_is_lazy(d), lazy, "`{name}`'s body is lazily parsed exactly under lazy loading");
                let def = prog.def(d);
                let pf = &prog.files[def.file as usize];
                assert!(pf.part.get().is_none(), "computing `{name}`'s key opens no lazily parsed body");
                let digest = crate::cache::file_digest(pf);
                let text = crate::cache::owner_body_hash(pf, &digest, def.item).unwrap();
                let anon = (*name == "at" || lazy).then_some(Some(&places));
                super::body_key(1, 2, pf, &digest, text.hash, text.span, anon)
            }).collect()
        };
        let (lazy_before, lazy_after) = (keys(src, true), keys(&shifted, true));
        assert_ne!(lazy_before[0], lazy_after[0], "a lazy body's `const {{ line!() }}` moved a line: its verdict key changes");
        assert_eq!(lazy_before[1], lazy_after[1], "a lazy body that names no position macro keeps its key across the shift");
        let within = src.replace("let x", "\n    /* caller line!() */ let x");
        let lazy_within = keys(&within, true);
        assert_ne!(lazy_before[0], lazy_within[0], "the anonymous constant moved within its body");
        assert_eq!(lazy_before[1], lazy_within[1], "a comment reads no position");
        let (eager_before, eager_after) = (keys(src, false), keys(&shifted, false));
        assert_ne!(eager_before[0], eager_after[0], "an eager body's `line!()` expansion moved: its key changes as the lazy one does");
        assert_eq!(eager_before[1], eager_after[1], "an eager body with no position keeps its key");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

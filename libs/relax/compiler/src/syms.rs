//! Symbols: every run-dependent value compiled code uses (plans/relax-cache.md, C1).
//!
//! Code never holds an address, a panic site index or another per-run number as an immediate:
//! RIR names it as a `Sym` (an id into this table + an offset), the back end loads it from the
//! function's address pool and reports a relocation. The table maps each id to what it stands
//! for (`SymKind`) and to its value in this run (a u64 array the back ends read through
//! `Env::syms`). Code made in another run (the disk cache) is linked by looking its symbols up
//! here and rewriting the pool words.
//!
//! Data objects (literals, constants, vtables, `Location`s) are registered with what their
//! bytes hold, so the optimiser's constant-load folding (`ro_read`) can tell an integer from a
//! pointer: a pointer word folds to a symbolic address, never to a bare number; a word whose
//! meaning is unknown does not fold.

include!("rt_abi.rs");

use crate::jit::Unit;
use crate::program::DefId;
use relax_backend::rir::{Mem, Sym, SymClass};
use crate::types::{TyId, TyKind};
use crate::fxhash::HashMap;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicUsize, Ordering};
use std::sync::OnceLock;
use relax_session::sync::Mutex;

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum SymKind {
    /// a Relax runtime entry or glue routine, by name
    Rt(&'static str),
    /// a data object (`DataObj`), by index
    Data(u32),
    /// a static's memory
    Static(DefId),
    /// a C symbol (function or foreign static), by name
    Foreign(String),
    /// the panicking stand-in for a C symbol this host lacks, by name
    Missing(String),
    /// a static's address in the compile domain (domain 0), absolute: what an `asm!` `sym`
    /// operand naming a Rust static holds (assembly cannot add a thread's domain base)
    StaticAddr(DefId),
    /// a panic site (the value is the site's index)
    Site(u32),
    /// a function slot's permanent callable address (fn pointers stored in data)
    Thunk(u32),
    /// a function slot's loop counter (its tier record's back-edge word: jit.rs `loop_counter`),
    /// which the slot's own baseline / O1 / O2 code decrements per loop iteration
    TierRec(u32),
    /// an anonymous mutable block (a promoted temporary lowering placed in static memory):
    /// index into `Syms::rw_blocks` (size, align)
    Rw(u32),
    /// an entry of a provided (host-built) crate: `shim:<key>`, `last_panic:<crate>`,
    /// `drop:<type def path>`, `static:<static def path>`
    Provided(String),
    /// a `#[thread_local]` static's offset (jit.rs Unit::thread_local_place): from the thread
    /// pointer, or in the thread-local block
    ThreadLocal(DefId),
    /// sandboxed code (sandbox.rs): twin slot `.0`'s sandbox thunk, its value as a fn pointer
    SbThunk(u32),
    /// sandboxed code: the offset in the sandbox's data image of the data symbol `.0` names
    SbPlace(u32),
    /// sandboxed code: the offset in a segment's thread-locals of the thread-local symbol `.0`
    SbTls(u32),
    /// sandboxed code: the base of the sandbox thunk table (indirect calls are masked into it)
    SbTable,
    /// sandboxed code: the version of host entry `.0` (`c:<C name>`, `rt:<runtime entry>`) the
    /// domain's policy gives its code
    SbHost(String),
    /// What code calls through, named by a stable string (jit.rs `RtNote`). `Func::notes`
    /// carries it to a `RelocKind::Note`. Its value is zero and no code reads it.
    Note(String),
    /// the made cell of the vtable whose data symbol is `.0` (Syms::made_cell): a byte set the
    /// first time code makes a trait object with that vtable (lower.rs note_made), so a patch
    /// tells a trait object that was made from one only some code that never ran would make
    Made(u32),
}

/// What the bytes of a data object hold.
#[derive(Clone, Debug)]
pub enum DataKind {
    /// plain bytes (string literals, file paths): no pointers
    Bytes,
    /// a value of this type: pointer words are found by walking the type
    Typed(TyId),
    /// 8-byte words, each a pointer (Some) or an integer (None): vtables, Locations
    Words(Vec<Option<Sym>>),
    /// Explicit byte offsets and targets, retained when linking cached data (also packed fields).
    Relocs(Vec<(u32, Sym)>),
}

pub struct DataObj {
    pub start: u64,
    pub len: u64,
    pub align: u64,
    pub kind: DataKind,
    pub sym: u32,
    /// stable identity (const path + args, vtable types, location); None: by content
    pub name: Option<String>,
    is_vtable: bool,
    /// Another object was registered later at this same start.
    shadowed: bool,
    /// writable at run time (promoted values in statics): a pointer target, never folded
    pub mutable: bool,
    /// pointer words (offset -> target, None = a pointer whose target is unknown, or a word
    /// that cannot be classified), computed on the first fold that reads the object
    ptrs: Option<std::sync::Arc<Vec<(u32, Option<Sym>)>>>,
    /// the type walk could not classify the object (union, unknown ADT): nothing folds
    opaque: bool,
}

pub const SYM_CAP: usize = 1 << 22;

pub struct Syms {
    /// value table (u64 per id), the back ends' `Env::syms`
    pub vals: u64,
    /// `rir::SymClass` per id (u8): how a backend may encode the symbol (`Env::sym_class`)
    pub classes: u64,
    /// a byte per id: the made cell of a vtable's data symbol (`SymKind::Made`, made_cell); the
    /// program's code sets it, so a wasm32 program's are in its window (Unit::new)
    made: u64,
    /// kind per id (append-only: read without a lock)
    kinds: crate::conc::AppendVec<SymKind>,
    inner: Mutex<SymsInner>,
    data: Mutex<DataIndex>,
    /// Published length of the vtable index for the real-time walk.
    vtable_count: AtomicUsize,
    /// How many `SymKind::Thunk` symbols exist: the real-time walk scans the table for new ones
    /// only when this grew (fn pointers held in data, matched against called signatures).
    thunk_count: AtomicUsize,
    /// (size, align) of each `SymKind::Rw` block
    pub rw_blocks: Mutex<Vec<(u64, u64)>>,
    /// the writable blocks lowering made, by address: start -> (size, the value's type)
    /// (promoted_copy)
    pub rw_starts: Mutex<BTreeMap<u64, (u64, TyId)>>,
    /// start address -> symbol of each anonymous mutable block (`Unit::rw_sym`): a constant
    /// re-homed per domain (domain.rs rehome_const) is one, and lowering finds its symbol by address
    pub rw_syms: Mutex<BTreeMap<u64, Sym>>,
    /// Live JIT static storage by start address. Failed initializers revoke their spans so
    /// off-owner reverse lookup never needs the owner's `Unit::statics` map.
    /// Leaf lock: never acquire another lock while holding it.
    static_spans: Mutex<BTreeMap<u64, (DefId, u64)>>,
    /// the anonymous mutable blocks that hold a constant's value copied per domain
    /// (domain.rs rehome_const), by symbol: the start of the constant data object copied. Their
    /// bytes are the value, not storage code writes before it reads, so a cache entry names
    /// them as "the copy of that object" (cache.rs enc_sym tag 10), never as a fresh block
    pub const_copies: Mutex<HashMap<u32, u64>>,
    /// Declared initial bytes of statics and their promoted data, before host execution.
    pub initial_data: Mutex<HashMap<u32, Vec<u8>>>,
    /// What capture found in each initial image (INITIAL_ALL_ZERO, INITIAL_NO_DOMAIN_PTR): set
    /// before its `initial_data` entry, so a domain's copy of an all-zero static skips its bytes.
    pub(crate) initial_meta: Mutex<HashMap<u32, u8>>,
    /// the definition behind each Foreign / Missing symbol
    pub(crate) foreign_defs: Mutex<ForeignDefs>,
    /// Reverse attribution is lazy and shared by every pointer word in this Unit.
    rt_by_addr: OnceLock<HashMap<u64, Sym>>,
    foreign_by_addr: Mutex<ForeignIndex>,
    /// The compile domain's static block (domain 0): the address its offsets are relative to.
    /// A domain symbol (a static, a writable block: `SymClass::Domain`) is interned with its
    /// address in that block and holds the offset; `addr` gives the address back.
    dom0: u64,
}

#[derive(Default)]
struct ForeignIndex {
    by_addr: HashMap<u64, Sym>,
    /// Program definitions are append-only, including hot reload / runtime modules.
    defs_scanned: usize,
}

/// Dedup map for symbols that can be asked for more than once (runtime entries, statics, C
/// symbols, thunks, asm stubs, panic sites -- one per site index); data objects and blocks are new every time.
#[derive(Default)]
struct SymsInner {
    map: HashMap<SymKind, u32>,
    rt_map: HashMap<&'static str, u32>,
    /// the call-site notes (`SymKind::Note`), by name: probed with a `&str` (note_str)
    note_map: HashMap<String, u32>,
}

/// Resolved host addresses can have several declarations. A target
/// relocation or a restored binding has one specific declaration.
#[derive(Default)]
pub(crate) struct ForeignDefs {
    pub by_symbol: HashMap<u32, DefId>,
    pub by_declaration: HashMap<DefId, u32>,
}

impl ForeignDefs {
    pub fn bind(&mut self, sym: u32, d: DefId) {
        self.by_symbol.insert(sym, d);
        self.by_declaration.insert(d, sym);
    }
}

#[derive(Default)]
struct DataIndex {
    objs: Vec<DataObj>,
    by_start: Vec<(u64, u32)>,
    /// the objects named as vtables (`vtable:<type>:<dyn type>`), in registration order
    vtables: Vec<u32>,
    /// the largest end (`start + len`) of every object inserted: no address above it is in one
    max_end: u64,
}

/// Positions in the append-only object table for snapshot static and TLS
/// placeholders. Check the original symbol again before replacing it.
#[derive(Default)]
pub(crate) struct SnapshotDataRefs {
    by_symbol: HashMap<u32, Vec<(u32, usize)>>,
    #[cfg(test)]
    pub(crate) visited: AtomicUsize,
}

impl DataIndex {
    fn insert_start(&mut self, start: u64, len: u64, idx: u32) {
        self.max_end = self.max_end.max(start.saturating_add(len));
        if let Some(last) = self.by_start.last_mut() {
            if last.0 == start {
                self.objs[last.1 as usize].shadowed = true;
                last.1 = idx;
                return;
            }
            if last.0 > start {
                match self.by_start.binary_search_by_key(&start, |e| e.0) {
                    Ok(i) => {
                        self.objs[self.by_start[i].1 as usize].shadowed = true;
                        self.by_start[i].1 = idx;
                    }
                    Err(i) => self.by_start.insert(i, (start, idx)),
                }
                return;
            }
        }
        self.by_start.push((start, idx));
    }

    /// Indexes the objects from `first` on as `insert_start` of each in turn does: the latest at a
    /// start has it and shadows the others. It moves the entries behind the lowest new start once.
    fn insert_starts(&mut self, first: usize) {
        let new = &self.objs[first..];
        let Some(low) = new.iter().map(|o| o.start).min() else { return };
        self.max_end = new.iter().fold(self.max_end, |end, o| end.max(o.start.saturating_add(o.len)));
        let from = self.by_start.partition_point(|e| e.0 < low);
        self.by_start.extend(new.iter().zip(first as u32..).map(|(o, i)| (o.start, i)));
        let tail = &mut self.by_start[from..];
        if tail.is_sorted_by(|a, b| a.0 < b.0) { return; }
        // The stable sort merges the runs already in order.
        tail.sort();
        let mut kept = from;
        for i in from + 1..self.by_start.len() {
            let (last, next) = (self.by_start[kept], self.by_start[i]);
            if last.0 == next.0 { self.objs[last.1 as usize].shadowed = true; } else { kept += 1; }
            self.by_start[kept] = next;
        }
        self.by_start.truncate(kept + 1);
    }

    fn get_start(&self, start: u64) -> Option<u32> {
        let i = self.by_start.binary_search_by_key(&start, |e| e.0).ok()?;
        Some(self.by_start[i].1)
    }

    fn is_vtable(&self, addr: u64) -> bool {
        addr <= self.max_end && self.by_start.first().is_some_and(|e| addr >= e.0)
            && self.get_start(addr).is_some_and(|i| self.objs[i as usize].is_vtable)
    }

    fn floor(&self, addr: u64) -> Option<(u64, u32)> {
        let end = self.by_start.partition_point(|e| e.0 <= addr);
        self.by_start.get(end.checked_sub(1)?).copied()
    }
}

/// `Syms::initial_meta`: the initial image is all zero bytes.
pub(crate) const INITIAL_ALL_ZERO: u8 = 1;
/// `Syms::initial_meta`: no word of the initial image is an address in the compile domain's block.
pub(crate) const INITIAL_NO_DOMAIN_PTR: u8 = 2;

/// The name prefix of a vtable's data object (jit.rs Unit::vtable).
pub const VTABLE_NAME: &str = "vtable:";
/// Separates a vtable's dyn type and each principal key it serves.
pub const VTABLE_KEY_SEP: char = '\u{1f}';

/// The concrete type, followed by the dyn type and the keys sharing its vtable.
fn vtable_name_fields(name: &str) -> Option<(&str, std::str::Split<'_, char>)> {
    let rest = name.strip_prefix(VTABLE_NAME)?;
    let b = rest.as_bytes();
    // The last `#<hash>:` ends the concrete type. The dyn type and keys end in a hash or '-'.
    let cut = (0..b.len()).rev().find(|&i| b[i] == b'#' && i + 9 < b.len() && b[i + 9] == b':' && b[i + 1..i + 9].iter().all(u8::is_ascii_hexdigit))?;
    Some((&rest[..cut + 9], rest[cut + 10..].split(VTABLE_KEY_SEP)))
}

/// The concrete and dyn types of a vtable, with their stable_ty hashes.
pub fn vtable_name_parts(name: &str) -> Option<(&str, &str)> {
    let (ty, mut fields) = vtable_name_fields(name)?;
    Some((ty, fields.next()?))
}

/// The principal keys this vtable serves, in segment order.
pub fn vtable_name_keys(name: &str) -> impl Iterator<Item = &str> {
    vtable_name_fields(name).into_iter().flat_map(|(_, fields)| fields.skip(1))
}

impl Syms {
    /// `made`: SYM_CAP zeroed bytes, the made cells (made_cell)
    pub fn new(vals: u64, dom0: u64, made: u64) -> Syms {
        Self::with_tables(vals, dom0, made, crate::jit::alloc_rw(SYM_CAP), SYM_CAP)
    }

    pub(crate) fn empty_staging() -> Syms {
        Self::with_tables(0, 0, 0, 0, 0)
    }

    fn with_tables(vals: u64, dom0: u64, made: u64, classes: u64, capacity: usize) -> Syms {
        Syms { dom0, vals, classes, made, kinds: crate::conc::AppendVec::new_kept(capacity), inner: Mutex::new(SymsInner::default()), data: Mutex::new(DataIndex::default()), vtable_count: AtomicUsize::new(0), thunk_count: AtomicUsize::new(0), rw_blocks: Mutex::new(Vec::new()), rw_starts: Mutex::new(BTreeMap::new()), rw_syms: Mutex::new(BTreeMap::new()), static_spans: Mutex::new(BTreeMap::new()), const_copies: Mutex::new(HashMap::default()), initial_data: Mutex::new(HashMap::default()), initial_meta: Mutex::new(HashMap::default()), foreign_defs: Mutex::new(ForeignDefs::default()), rt_by_addr: OnceLock::new(), foreign_by_addr: Mutex::new(ForeignIndex::default()) }
    }

    pub(crate) fn insert_static_span(&self, start: u64, def: DefId, size: u64) {
        let _k = crate::zone_alloc::kept();
        self.static_spans.lock().unwrap_or_else(|e| e.into_inner()).insert(start, (def, size));
    }

    /// Publishes a link section's spans together.
    pub(crate) fn insert_static_spans(&self, spans: impl IntoIterator<Item = (u64, DefId, u64)>) {
        let _k = crate::zone_alloc::kept();
        let mut m = self.static_spans.lock().unwrap_or_else(|e| e.into_inner());
        for (start, def, size) in spans {
            m.insert(start, (def, size));
        }
    }

    /// A zero-sized section member can share its address with another member.
    pub(crate) fn remove_static_span(&self, start: u64, def: DefId) {
        let mut m = self.static_spans.lock().unwrap_or_else(|e| e.into_inner());
        if m.get(&start).is_some_and(|&(d, _)| d == def) {
            m.remove(&start);
        }
    }

    pub(crate) fn clear_static_spans(&self) {
        self.static_spans.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub(crate) fn static_span_at(&self, start: u64) -> Option<(DefId, u64)> {
        self.static_spans.lock().unwrap_or_else(|e| e.into_inner()).get(&start).copied()
    }

    /// The start, definition and size of the static containing `addr`. A ZST owns its start.
    pub(crate) fn static_span_containing(&self, addr: u64) -> Option<(u64, DefId, u64)> {
        let m = self.static_spans.lock().unwrap_or_else(|e| e.into_inner());
        let (&start, &(def, size)) = m.range(..=addr).next_back()?;
        if addr != start && addr >= start + size {
            return None;
        }
        Some((start, def, size))
    }

    /// Runs `f` with the span lock held (tests: a lookup outside the writable region must not wait).
    #[cfg(test)]
    pub(crate) fn with_static_spans_locked<R>(&self, f: impl FnOnce() -> R) -> R {
        let _g = self.static_spans.lock().unwrap_or_else(|e| e.into_inner());
        f()
    }

    /// What capture found in symbol `sym`'s initial image (`initial_meta`; 0: nothing known).
    pub(crate) fn initial_meta(&self, sym: u32) -> u8 {
        self.initial_meta.lock().unwrap_or_else(|e| e.into_inner()).get(&sym).copied().unwrap_or(0)
    }

    /// Whether every byte of `b` is zero (eight at a time).
    pub(crate) fn is_all_zero(b: &[u8]) -> bool {
        let mut words = b.chunks_exact(8);
        let mut acc = 0u64;
        for w in words.by_ref() { acc |= u64::from_ne_bytes(w.try_into().unwrap()); }
        acc == 0 && words.remainder().iter().all(|&x| x == 0)
    }

    /// The symbol for `kind` (created with `value` on first use; later calls return the same id).
    pub fn intern(&self, kind: SymKind, value: u64) -> Sym {
        if matches!(kind, SymKind::Data(_) | SymKind::Rw(_)) {
            return self.push(kind, value);
        }
        if let SymKind::Note(name) = kind {
            return self.note_str(&name);
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = g.map.get(&kind) {
            return Sym::new(id);
        }
        // identity state: the kind (and its string) outlives the compiler arena
        let _k = crate::zone_alloc::kept();
        let own = kind.clone();
        let s = self.push(own.clone(), value);
        if let SymKind::Rt(name) = own {
            g.rt_map.insert(name, s.id);
        }
        g.map.insert(own, s.id);
        s
    }

    /// `intern(SymKind::Provided(name), value)` for each of `items`, in order, under one hold of
    /// the symbol map (the startup image's provided crates' symbols: thousands at once).
    pub fn intern_provided_batch(&self, items: &[(&str, u64)]) -> Vec<Sym> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // identity state: the kind (and its string) outlives the compiler arena
        let _k = crate::zone_alloc::kept();
        g.map.reserve(items.len());
        items.iter().map(|&(name, value)| {
            let kind = SymKind::Provided(name.to_string());
            if let Some(&id) = g.map.get(&kind) {
                return Sym::new(id);
            }
            let s = self.push(kind.clone(), value);
            g.map.insert(kind, s.id);
            s
        }).collect()
    }

    /// Vtable data symbol `vt`'s made cell: a byte code sets the first time it makes a trait
    /// object with that vtable (lower.rs note_made), and the cache and image linkers set for a
    /// vtable data they link points at (a constant holding a `&dyn`: its value exists, no code
    /// made it this run). One a twin's code reaches is set when the twin is built (sandbox.rs).
    pub fn made_cell(&self, vt: Sym) -> u64 {
        self.made + vt.id as u64
    }

    pub fn is_made(&self, vt: Sym) -> bool {
        unsafe { (*(self.made_cell(vt) as *const AtomicU8)).load(Ordering::Acquire) != 0 }
    }

    pub fn set_made(&self, vt: Sym) {
        unsafe { (*(self.made_cell(vt) as *const AtomicU8)).store(1, Ordering::Release) }
    }

    /// The symbol of vtable data symbol `vt`'s made cell, as code names it.
    pub fn made_sym(&self, vt: Sym) -> Sym {
        self.intern(SymKind::Made(vt.id), self.made_cell(vt))
    }

    /// Whether code that makes trait objects with vtable data symbol `vt` sets its made cell
    /// (its symbol exists: the makers lowered or linked so far name it).
    pub fn has_made_cell(&self, vt: Sym) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).map.contains_key(&SymKind::Made(vt.id))
    }

    /// Whether symbol `s` is the start of a vtable's data object.
    pub fn is_vtable_sym(&self, s: Sym) -> bool {
        s.off == 0 && matches!(self.kind_ref(s.id), Some(SymKind::Data(i)) if self.is_vtable_obj(*i))
    }

    /// The symbol for a real-time call-site note.
    pub fn note(&self, name: String) -> Sym {
        self.note_str(&name)
    }

    /// `note` by `&str`: the name is copied only for a new note.
    pub fn note_str(&self, name: &str) -> Sym {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = g.note_map.get(name) {
            return Sym::new(id);
        }
        // identity state: the name outlives the compiler arena
        let _k = crate::zone_alloc::kept();
        let name = name.to_string();
        let s = self.push(SymKind::Note(name.clone()), 0);
        g.note_map.insert(name, s.id);
        s
    }

    /// Transfer the captured initializer to its decoded identity. The running
    /// program may already have modified the static, so do not recapture it.
    pub(crate) fn bind_snapshot_static(&self, old: u32, new: u32) {
        let mut images = self.initial_data.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(init) = images.remove(&old) { images.insert(new, init); }
        drop(images);
        let mut meta = self.initial_meta.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flags) = meta.remove(&old) { meta.insert(new, flags); }
    }

    /// The same domain-relative representation as a placed static. Its final
    /// definition arrives at hydration. Keep it out of the anonymous-block
    /// address map so rehoming a pointer to it cannot capture an unfinished image.
    pub(crate) fn snapshot_static(&self, addr: u64, size: u64, align: u64) -> Sym {
        let mut blocks = self.rw_blocks.lock().unwrap_or_else(|e| e.into_inner());
        let id = blocks.len() as u32;
        blocks.push((size, align));
        self.push(SymKind::Rw(id), addr)
    }

    pub(crate) fn snapshot_data_refs(&self, objects: &[u64], pending: impl Iterator<Item = u32>) -> SnapshotDataRefs {
        let mut index = SnapshotDataRefs::default();
        if objects.is_empty() { return index; }
        for id in pending { index.by_symbol.entry(id).or_default(); }
        if index.by_symbol.is_empty() { return index; }
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        for &addr in objects {
            let Some(i) = d.get_start(addr) else { continue };
            if let DataKind::Relocs(refs) = &d.objs[i as usize].kind {
                for (j, (_, s)) in refs.iter().enumerate() {
                    if let Some(rows) = index.by_symbol.get_mut(&s.id) { rows.push((i, j)); }
                }
            }
        }
        index.by_symbol.retain(|_, rows| !rows.is_empty());
        index
    }

    pub(crate) fn bind_snapshot_data_refs(&self, objects: &[u64], rebound: &crate::fxhash::HashMap<u32, u32>, sparse: Option<&SnapshotDataRefs>) {
        let mut d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = sparse {
            for (&old, &new) in rebound {
                let Some(rows) = index.by_symbol.get(&old) else { continue };
                #[cfg(test)]
                index.visited.fetch_add(rows.len(), Ordering::Relaxed);
                for &(i, j) in rows {
                    let obj = &mut d.objs[i as usize];
                    if obj.shadowed { continue; }
                    if let DataKind::Relocs(refs) = &mut obj.kind {
                        if let Some((_, s)) = refs.get_mut(j) {
                            if s.id == old {
                                s.id = new;
                                obj.ptrs = None;
                            }
                        }
                    }
                }
            }
            return;
        }
        for &addr in objects {
            if let Some(i) = d.get_start(addr) {
                let obj = &mut d.objs[i as usize];
                if let DataKind::Relocs(ref mut refs) = obj.kind {
                    for (_, s) in refs {
                        if let Some(&id) = rebound.get(&s.id) {
                            s.id = id;
                            obj.ptrs = None;
                        }
                    }
                }
            }
        }
    }

    /// One target relocation identity per declaration. A process symbol
    /// keyed by link name cannot reconstruct the caller's source path.
    pub(crate) fn target_import(&self, def: DefId, name: String) -> Sym {
        let mut g = self.foreign_defs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = g.by_declaration.get(&def) { return Sym::new(id); }
        let _keep = crate::zone_alloc::kept();
        let sym = self.push(SymKind::Foreign(name.clone()), 0);
        g.bind(sym.id, def);
        sym
    }

    /// One resolved address may have multiple source declarations.
    /// Their edit-time bindings need independently assignable symbols.
    pub(crate) fn import_alias(&self, id: u32) -> Option<Sym> {
        let kind @ (SymKind::Foreign(_) | SymKind::Missing(_)) = self.kind_ref(id)? else { return None };
        if self.len() >= SYM_CAP { return None; }
        let _keep = crate::zone_alloc::kept();
        Some(self.push(kind.clone(), self.value(Sym::new(id))))
    }

    /// A snapshot TLS offset before its definition has been decoded. Keep the
    /// immediate relocation class, without entering a synthetic definition in the map.
    pub(crate) fn snapshot_tls(&self, value: u64) -> Sym {
        self.push(SymKind::ThreadLocal(crate::program::NO_DEF), value)
    }

    fn push(&self, kind: SymKind, value: u64) -> Sym {
        // a domain symbol's table value is its offset in the domain static block (0: no storage)
        let value = if class_of(&kind) == relax_backend::rir::SymClass::Domain && value != 0 { value - self.dom0 } else { value };
        let thunk = matches!(kind, SymKind::Thunk(_));
        let id = self.kinds.push(kind) as u32;
        if id as usize >= SYM_CAP {
            panic!("symbol table full");
        }
        unsafe { std::ptr::write((self.vals as *mut u64).add(id as usize), value) };
        let class = class_of(&self.kinds[id as usize]);
        unsafe { std::ptr::write((self.classes as *mut u8).add(id as usize), class as u8) };
        if thunk {
            self.thunk_count.fetch_add(1, Ordering::Release);
        }
        Sym::new(id)
    }

    /// How many thunk symbols exist (see `thunk_count`).
    pub fn thunk_count(&self) -> usize {
        self.thunk_count.load(Ordering::Acquire)
    }

    /// The slot of a tier record symbol (`SymKind::TierRec`), without copying the kind.
    pub(crate) fn tier_slot(&self, id: u32) -> Option<u32> {
        match ((id as usize) < self.kinds.len()).then(|| &self.kinds[id as usize]) {
            Some(SymKind::TierRec(s)) => Some(*s),
            _ => None,
        }
    }

    pub fn kind(&self, id: u32) -> Option<SymKind> {
        self.kind_ref(id).cloned()
    }

    pub fn kind_ref(&self, id: u32) -> Option<&SymKind> {
        ((id as usize) < self.kinds.len()).then(|| &self.kinds[id as usize])
    }

    /// The symbol's table value: what code relocated against it holds. For a domain symbol that
    /// is the offset in a domain's static block; use `addr` for a pointer to it.
    pub fn value(&self, s: Sym) -> u64 {
        unsafe { s.value(self.vals) }
    }

    /// The address a pointer to the symbol holds in memory the compile domain (domain 0) owns:
    /// its value, in the domain static block for a domain symbol.
    pub fn addr(&self, s: Sym) -> u64 {
        let v = self.value(s);
        // a static whose storage failed has the value 0 (no offset is 0: the block starts later)
        let base = v.wrapping_sub(s.off as u64);
        if SymClass::of(self.classes, s.id) == SymClass::Domain && base != 0 {
            v.wrapping_add(self.dom0)
        } else {
            v
        }
    }

    /// The compile domain's static block.
    pub fn dom0(&self) -> u64 {
        self.dom0
    }

    pub fn len(&self) -> usize {
        self.kinds.len()
    }

    /// Published symbol kinds starting at the cursor. Each index can resume a bounded scan.
    pub fn kinds_from(&self, cursor: usize) -> impl Iterator<Item = (usize, &SymKind)> {
        (cursor..self.len()).map(move |i| (i, &self.kinds[i]))
    }

    /// Registers the data object at `start..start+len` (Unit::data); returns its symbol.
    pub fn add_data(&self, start: u64, len: u64, align: u64, kind: DataKind, mutable: bool) -> Sym {
        // one critical section: the object's index and its symbol must agree (lock order:
        // data, then the symbol table)
        let mut d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let _k = crate::zone_alloc::kept();
        let kind = kind.clone();
        let idx = d.objs.len() as u32;
        let s = self.intern(SymKind::Data(idx), start);
        d.objs.push(DataObj { start, len, align, kind, sym: s.id, name: None, is_vtable: false, shadowed: false, mutable, ptrs: None, opaque: false });
        d.insert_start(start, len, idx);
        s
    }

    /// Registers data objects placed together (cache/image.rs place_data) under one lock:
    /// (start, len, align, name) each, read-only; `ptrs(i, syms)`: object `i`'s pointer words,
    /// given the symbol of every object of the batch.
    pub fn add_data_batch(&self, objs: Vec<(u64, u64, u64, Option<String>)>, ptrs: impl FnMut(usize, &[Sym]) -> Vec<(u32, Sym)>) -> Vec<Sym> {
        self.add_data_batch_with(objs, ptrs, crate::jit::realtime_vtable)
    }

    /// `add_data_batch` with each object's pointer words made by `build` on the image workers
    /// (a large batch: the startup image's data): `build(i, syms)` writes only object `i`'s
    /// memory and reads the symbols' values, so the objects' calls are independent. Registered
    /// under the one data lock, in batch order, as add_data_batch registers them.
    pub fn add_data_batch_par(&self, objs: Vec<(u64, u64, u64, Option<String>)>, build: impl Fn(usize, &[Sym]) -> Vec<(u32, Sym)> + Sync) -> Vec<Sym> {
        let workers = if objs.len() >= 512 { crate::cache::image_workers() } else { 1 };
        if workers <= 1 {
            return self.add_data_batch(objs, |i, syms| build(i, syms));
        }
        let n = objs.len();
        self.add_data_batch_relocs(objs, |syms| {
            let per = n.div_ceil(workers);
            let build = &build;
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..n).step_by(per).map(|lo| scope.spawn(move || {
                    let _k = crate::zone_alloc::kept();
                    (lo..(lo + per).min(n)).map(|i| build(i, syms)).collect::<Vec<_>>()
                })).collect();
                handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
            })
        }, crate::jit::realtime_vtable)
    }

    fn add_data_batch_with(&self, objs: Vec<(u64, u64, u64, Option<String>)>, mut ptrs: impl FnMut(usize, &[Sym]) -> Vec<(u32, Sym)>, notify_vtable: impl FnMut(u64, &str)) -> Vec<Sym> {
        let n = objs.len();
        self.add_data_batch_relocs(objs, |syms| (0..n).map(|i| ptrs(i, syms)).collect(), notify_vtable)
    }

    /// The batch's registration: `relocs(syms)` gives each object's pointer words (made under
    /// the data lock, in the kept heap), the objects' symbols interned first.
    fn add_data_batch_relocs(&self, objs: Vec<(u64, u64, u64, Option<String>)>, relocs: impl FnOnce(&[Sym]) -> Vec<Vec<(u32, Sym)>>, mut notify_vtable: impl FnMut(u64, &str)) -> Vec<Sym> {
        let mut d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let _k = crate::zone_alloc::kept();
        d.objs.reserve(objs.len());
        let first = d.objs.len() as u32;
        let syms: Vec<Sym> = objs.iter().enumerate().map(|(i, o)| self.intern(SymKind::Data(first + i as u32), o.0)).collect();
        let relocs = relocs(&syms);
        debug_assert_eq!(relocs.len(), objs.len());
        let mut rt_vtables = Vec::new();
        for ((i, (start, len, align, name)), r) in objs.into_iter().enumerate().zip(relocs) {
            let kind = DataKind::Relocs(r);
            let vtable = name.as_deref().filter(|n| n.starts_with(VTABLE_NAME));
            if let Some(n) = vtable {
                d.vtables.push(first + i as u32);
                rt_vtables.push((start, n.to_owned()));
            }
            d.objs.push(DataObj { start, len, align, kind, sym: syms[i].id, is_vtable: vtable.is_some(), shadowed: false, name, mutable: false, ptrs: None, opaque: false });
        }
        d.insert_starts(first as usize);
        if !rt_vtables.is_empty() { self.vtable_count.store(d.vtables.len(), Ordering::Release); }
        // a placed object that is no vtable and points at one (a constant holding a `&dyn`): the
        // trait object exists, though no code made it this run (made_cell)
        let is_vt = |i: usize| d.objs.get(i).is_some_and(|o| o.is_vtable);
        for i in first as usize..d.objs.len() {
            if is_vt(i) {
                continue;
            }
            if let DataKind::Relocs(r) = &d.objs[i].kind {
                for (_, t) in r {
                    if t.off == 0 && matches!(self.kind_ref(t.id), Some(SymKind::Data(k)) if is_vt(*k as usize)) {
                        self.set_made(*t);
                    }
                }
            }
        }
        drop(d);
        // (the data lock released: the real-time reach's lock goes first)
        for (start, name) in rt_vtables {
            notify_vtable(start, &name);
        }
        syms
    }

    /// The anonymous mutable block (`Unit::rw_sym`) containing `addr`, as its symbol + offset.
    pub(crate) fn rw_sym_at(&self, addr: u64) -> Option<Sym> {
        if addr.wrapping_sub(self.dom0) >= crate::domain::BLOCK_SIZE as u64 { return None; }
        let (start, sym) = {
            let m = self.rw_syms.lock().unwrap_or_else(|e| e.into_inner());
            let (&start, &sym) = m.range(..=addr).next_back()?;
            (start, sym)
        };
        let Some(SymKind::Rw(k)) = self.kind(sym.id) else { return None };
        let size = self.rw_blocks.lock().unwrap_or_else(|e| e.into_inner()).get(k as usize)?.0;
        (addr < start + size.max(1)).then(|| Sym { id: sym.id, off: (addr - start) as i64 })
    }

    /// The data object containing `addr`: (start, len, align, mutable).
    pub(crate) fn object_of(&self, addr: u64) -> Option<(u64, u64, u64, bool)> {
        if addr <= 0x10000 {
            return None;
        }
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let (start, i) = d.floor(addr)?;
        let o = &d.objs[i as usize];
        (addr < start + o.len.max(1)).then(|| (o.start, o.len, o.align, o.mutable))
    }

    /// What the data object starting at `start` holds (`Bytes` when unknown).
    pub(crate) fn kind_at(&self, start: u64) -> DataKind {
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        d.get_start(start).map(|i| d.objs[i as usize].kind.clone()).unwrap_or(DataKind::Bytes)
    }

    /// The symbol of the data object starting exactly at `start`.
    pub fn data_at(&self, start: u64) -> Option<Sym> {
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        d.get_start(start).map(|i| Sym::new(d.objs[i as usize].sym))
    }

    /// Drops the entries of `data` (start, len, align, name) whose start has an object already.
    pub fn retain_missing_data(&self, data: &mut Vec<(u64, u64, u64, Option<String>)>) {
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        data.retain(|r| d.get_start(r.0).is_none());
    }

    /// Sets what a registered object holds (its bytes are written after `Unit::data`).
    pub fn set_data_kind(&self, start: u64, kind: DataKind) {
        let _k = crate::zone_alloc::kept();
        let kind = kind.clone();
        let mut d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = d.get_start(start) {
            let o = &mut d.objs[i as usize];
            o.kind = kind;
            o.ptrs = None;
            o.opaque = false;
        }
    }

    /// Names a registered object (its stable identity across runs).
    pub fn set_data_name(&self, start: u64, name: String) {
        let _k = crate::zone_alloc::kept();
        let mut name = name.clone();
        let vtable = name.starts_with(VTABLE_NAME);
        {
            let mut d = self.data.lock().unwrap_or_else(|e| e.into_inner());
            let Some(i) = d.get_start(start) else { return };
            if vtable && !d.objs[i as usize].is_vtable {
                d.vtables.push(i);
                self.vtable_count.store(d.vtables.len(), Ordering::Release);
            }
            d.objs[i as usize].is_vtable = vtable;
            d.objs[i as usize].name = Some(if vtable { name.clone() } else { std::mem::take(&mut name) });
        }
        // (the data lock released: the real-time reach's lock goes first)
        if vtable {
            crate::jit::realtime_vtable(start, &name);
        }
    }

    /// Every vtable of this run (lowered, linked from the disk cache, placed from the startup
    /// image -- only a lowered one is in Unit::vtables): (start, name).
    pub fn vtable_objs(&self) -> Vec<(u64, String)> {
        self.vtables_from(0).0
    }

    pub fn vtable_starts(&self) -> crate::fxhash::HashSet<u64> {
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        d.vtables.iter().map(|&i| d.objs[i as usize].start).collect()
    }

    pub fn vtable_count(&self) -> usize {
        self.vtable_count.load(Ordering::Acquire)
    }

    /// Vtables registered since the last scan, in registration order, and the next cursor.
    pub fn vtables_from(&self, cursor: usize) -> (Vec<(u64, String)>, usize) {
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let objs = d.vtables[cursor..].iter().map(|&i| &d.objs[i as usize]);
        (objs.filter_map(|o| Some((o.start, o.name.clone()?))).collect(), d.vtables.len())
    }

    /// The vtables of this run (see vtable_objs) whose dyn type `of(start, dyn type)` takes, by its
    /// name (vtable_name_parts): (start, dyn type).
    pub fn vtables_of(&self, mut of: impl FnMut(u64, &str) -> bool) -> Vec<(u64, String)> {
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for o in d.vtables.iter().filter_map(|&i| d.objs.get(i as usize)) {
            if let Some((_, dy)) = o.name.as_deref().and_then(vtable_name_parts) {
                if of(o.start, dy) {
                    out.push((o.start, dy.to_string()));
                }
            }
        }
        out
    }

    /// Whether a code reference names a vtable object.
    pub fn is_vtable_obj(&self, idx: u32) -> bool {
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        d.objs.get(idx as usize).is_some_and(|o| o.is_vtable)
    }

    /// Whether a vtable's data object starts at `addr`.
    pub fn is_vtable(&self, addr: u64) -> bool {
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        d.is_vtable(addr)
    }

    /// The vtables made by one linked body. Take the data lock once, releasing
    /// it before recording makers. Addends and reused starts go by address.
    pub(crate) fn vtable_refs(&self, syms: impl Iterator<Item = Sym>) -> Vec<u64> {
        if self.vtable_count() == 0 { return Vec::new(); }
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        syms.filter_map(|s| {
            if s.off == 0 {
                if let Some(&SymKind::Data(i)) = self.kind_ref(s.id) {
                    let o = &d.objs[i as usize];
                    if !o.shadowed { return o.is_vtable.then_some(o.start); }
                }
            }
            let a = self.value(s);
            d.is_vtable(a).then_some(a)
        }).collect()
    }

    /// The runtime entry named `name` (RtSyms field name).
    pub fn find_rt(&self, name: &str) -> Option<Sym> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).rt_map.get(name).copied().map(Sym::new)
    }

    /// A resolved C symbol, including symbols from libraries with local visibility.
    pub fn find_foreign(&self, name: &str) -> Option<Sym> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.map.get(&SymKind::Foreign(name.to_string())).copied().map(Sym::new)
    }

    pub fn foreign_def(&self, id: u32) -> Option<DefId> {
        self.foreign_defs.lock().unwrap_or_else(|e| e.into_inner()).by_symbol.get(&id).copied()
    }

    /// The symbol a pointer value stands for (data object + offset, thunk, static), if any.
    pub fn symbol_at(&self, v: u64, u: &Unit) -> Option<Sym> {
        provenance(u, v)
    }

    /// A pinned front can reuse a previously captured immutable object.
    /// A new one must be plain bytes with no pointer graph to discover.
    pub(crate) fn is_pure_ro_bytes(&self, idx: u32, known: impl FnOnce(u32) -> bool) -> bool {
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        d.objs.get(idx as usize).is_some_and(|o| !o.mutable && !o.shadowed
            && (!o.is_vtable && matches!(o.kind, DataKind::Bytes) || known(o.sym)))
    }

    /// (start, len, align, mutable) of data object `idx`.
    pub fn obj_info(&self, idx: u32) -> Option<(u64, u64, u64, bool)> {
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        d.objs.get(idx as usize).map(|o| (o.start, o.len, o.align, o.mutable))
    }

    /// The stable identity of data object `idx` (const path + args, vtable types, location), if
    /// it has one (literals: none, they are one object per content).
    pub fn obj_name(&self, idx: u32) -> Option<String> {
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        d.objs.get(idx as usize).and_then(|o| o.name.clone())
    }

    /// The data object a symbol names: (index, start, len).
    fn obj_of(&self, s: Sym) -> Option<u32> {
        match self.kind(s.id)? {
            SymKind::Data(i) => Some(i),
            _ => None,
        }
    }

    /// The object containing `addr` (start <= addr <= end: one past the end belongs to the
    /// object; `Unit::data` leaves a gap after every object, so that is never another start).
    /// The data objects the 8-byte words of `b` (those above 0x10000) point into, as
    /// `containing` finds them, under one lock.
    pub(crate) fn data_words(&self, b: &[u8]) -> Vec<Sym> {
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let Some(&(first, _)) = d.by_start.first() else { return Vec::new() };
        // (a word below every object's start or past every object's end, as most words are:
        // floats, text, small integers, is in none, without the search; one past an end is in it)
        let (min_addr, max_end) = (first.max(0x10001), d.max_end);
        b.chunks_exact(8).filter_map(|w| {
            let addr = u64::from_le_bytes(w.try_into().unwrap());
            if addr < min_addr || addr > max_end {
                return None;
            }
            let (start, i) = d.floor(addr)?;
            let o = &d.objs[i as usize];
            (addr <= o.start + o.len).then(|| Sym { id: o.sym, off: (addr - start) as i64 })
        }).collect()
    }

    pub(crate) fn containing_mutable(&self, addr: u64) -> Option<Sym> {
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let (start, i) = d.floor(addr)?;
        let o = &d.objs[i as usize];
        (o.mutable && addr <= start + o.len).then(|| Sym { id: o.sym, off: (addr - start) as i64 })
    }

    fn containing(&self, addr: u64) -> Option<Sym> {
        let d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let (start, i) = d.floor(addr)?;
        let o = &d.objs[i as usize];
        if addr > o.start + o.len {
            return None;
        }
        Some(Sym { id: o.sym, off: (addr - start) as i64 })
    }
}

static UNIT_PTR: AtomicPtr<Unit> = AtomicPtr::new(std::ptr::null_mut());

rt_fn! {
/// SPEC-V: the address an indirect call from unverified code goes to: the unverified-mode twin's entry
/// when `addr` is the entry of a fn instance or closure, else `addr` itself. A `Callee::Host`
/// entry: Relax's convention (SysV on Windows too, where "C" would read the argument from rcx).
pub fn relax_alias_entry(addr: u64) -> u64 {
    let up = UNIT_PTR.load(Ordering::Acquire);
    if up.is_null() { return addr; }
    let u = unsafe { &*up };
    // (slab code takes a function's address without its thunk)
    let Some(id) = u.thunk_slot(addr).or_else(|| crate::jit::slab_load::named_by(u, addr)) else { return addr };
    if let Some(twin) = u.plain_twin_of(id) { return u.slots.callable(twin); }
    // (a slot of a pool may still have no identity, which its twin is made by)
    if u.published_slot_key(id).is_none() {
        // SAFETY: the running code holds its unit.
        if let Err(e) = unsafe { Unit::name_bound_slot(up, id) } {
            eprintln!("relax: a function pointer to slot #{id} keeps its aliasing: {e}");
            return addr;
        }
    }
    // The owner writes a slot's entry: only the published key is read here. Glue, shims and twins
    // have no twin, so a call through one of them never waits for the owner.
    use crate::jit::FnKey;
    if !matches!(u.published_slot_key(id), Some(FnKey::Inst(..) | FnKey::Closure(..))) { return addr; }
    u.slots.callable(crate::owner::call(crate::owner::Class::Program, || u.plain_twin(id)))
}
}

pub fn set_unit(u: *mut Unit) {
    UNIT_PTR.store(u, Ordering::SeqCst);
}

/// The optimiser's constant-load reader (`passes::RoReader`): `n` bytes at symbol + offset of
/// the unit `ctx` points to -- the unit the function is built for (Unit::ro_reader), never a
/// process-wide one: the proc-macro world's unit is made after the program's on a warm start,
/// and folding the program's loads against its symbol tables (or, once the world is freed,
/// freed memory) baked another object's bytes into the program's code (a constant slice's
/// length read as 0; that O2 code went to the disk cache, so every later warm start ran it).
pub fn ro_read(ctx: usize, s: Sym, n: u32) -> relax_backend::passes::RoRead {
    let u = unsafe { &*(ctx as *const Unit) };
    if n == relax_backend::passes::FN_QUERY {
        return match u.syms.kind(s.id) {
            Some(SymKind::Thunk(id)) if s.off == 0 => relax_backend::passes::RoRead::Fn(id),
            _ => relax_backend::passes::RoRead::No,
        };
    }
    read_obj(u, s, n)
}

pub fn read_obj(u: &Unit, s: Sym, n: u32) -> relax_backend::passes::RoRead {
    use relax_backend::passes::RoRead;
    let idx = match u.syms.obj_of(s) {
        Some(i) => i,
        None => return RoRead::No,
    };
    if n == 0 {
        return match u.syms.obj_info(idx) {
            Some((_, len, _, false)) if s.off >= 0 && s.off as u64 <= len => RoRead::Range(len - s.off as u64),
            _ => RoRead::No,
        };
    }
    let (start, len, ptrs, opaque) = match obj_ptrs(u, idx) {
        Some(x) => x,
        None => return RoRead::No,
    };
    if opaque || s.off < 0 || s.off as u64 + n as u64 > len {
        return RoRead::No;
    }
    let off = s.off as u32;
    let pw = u.ptr_bytes();
    for (po, target) in ptrs.iter() {
        // any overlap with a pointer word: only the exact read of it folds (to a symbol)
        if *po < off + n && off < po + pw {
            return match target {
                Some(t) if *po == off && n == pw => RoRead::Ptr(*t),
                _ => RoRead::No,
            };
        }
    }
    let p = (start + off as u64) as *const u8;
    let raw = unsafe {
        match n {
            1 => *p as u64,
            2 => (p as *const u16).read_unaligned() as u64,
            4 => (p as *const u32).read_unaligned() as u64,
            8 => (p as *const u64).read_unaligned(),
            _ => return RoRead::No,
        }
    };
    RoRead::Bytes(raw)
}

/// A constant leaf the front end reads at compile time (lower.rs const_val and pattern tests).
pub fn read_leaf(u: &Unit, s: Sym, m: Mem) -> relax_backend::passes::RoRead {
    let n = match m {
        Mem::Int(n, _) => n as u32,
        Mem::F32 => 4,
        Mem::F64 => 8,
    };
    read_obj(u, s, n)
}

/// Thunks under a data address, including supertrait vtables of an explicit real-time root.
pub(crate) fn data_thunks(u: &Unit, addr: u64, out: &mut Vec<u32>) {
    if let Some(idx) = u.syms.data_at(addr).and_then(|s| u.syms.obj_of(s)) {
        obj_thunks(u, vec![idx], out, true);
    }
}

/// The vtables the vtable at `addr` points at: its supertraits', which an upcast of a trait object
/// with it reaches.
pub(crate) fn vtable_supers(u: &Unit, addr: u64, out: &mut Vec<u64>) {
    let Some(idx) = u.syms.data_at(addr).and_then(|s| u.syms.obj_of(s)) else { return };
    let Some((_, _, ptrs, _)) = obj_ptrs(u, idx) else { return };
    for t in ptrs.iter().filter_map(|p| p.1) {
        if u.syms.is_vtable_sym(t) {
            out.push(u.syms.value(t));
        }
    }
}

/// The thunks reachable through non-vtable data. A vtable's callers name its words in notes.
pub(crate) fn data_obj_thunks(u: &Unit, idx: u32, out: &mut Vec<u32>) {
    obj_thunks(u, vec![idx], out, false);
}

/// The vtable objects named by data object `idx`: itself, or reached through its non-vtable
/// data (a constant `&dyn T`, a static's initializer holding one).
pub(crate) fn data_obj_vtables(u: &Unit, idx: u32, out: &mut Vec<u32>) {
    let mut seen = crate::fxhash::HashSet::default();
    let mut todo = vec![idx];
    while let Some(i) = todo.pop() {
        if !seen.insert(i) { continue; }
        if u.syms.is_vtable_obj(i) {
            out.push(i);
            continue;
        }
        let Some((_, _, ptrs, _)) = obj_ptrs(u, i) else { continue };
        for (_, s) in ptrs.iter() {
            if let Some(SymKind::Data(d)) = s.and_then(|s| u.syms.kind(s.id)) { todo.push(d); }
        }
    }
}

fn obj_thunks(u: &Unit, todo: Vec<u32>, out: &mut Vec<u32>, include_vtables: bool) {
    obj_thunks_seen(u, todo, out, include_vtables, &mut crate::fxhash::HashSet::default());
}

pub(crate) fn obj_thunks_seen(u: &Unit, mut todo: Vec<u32>, out: &mut Vec<u32>, include_vtables: bool, seen: &mut crate::fxhash::HashSet<u32>) {
    visit_objects(u, &mut todo, out, include_vtables, seen, &mut || true);
}

/// Keep the unvisited object stack when a background owner turn yields.
pub(crate) fn visit_objects(u: &Unit, todo: &mut Vec<u32>, out: &mut Vec<u32>, include_vtables: bool,
    seen: &mut crate::fxhash::HashSet<u32>, take: &mut dyn FnMut() -> bool) -> bool {
    while let Some(&idx) = todo.last() {
        if !take() { return false; }
        todo.pop();
        if !seen.insert(idx) || (!include_vtables && u.syms.is_vtable_obj(idx)) { continue; }
        let Some((_, _, ptrs, _)) = obj_ptrs(u, idx) else { continue };
        for (_, s) in ptrs.iter() {
            match s.and_then(|s| u.syms.kind(s.id)) {
                Some(SymKind::Thunk(id)) => out.push(id),
                Some(SymKind::Data(i)) => todo.push(i),
                _ => {}
            }
        }
    }
    true
}

/// Indexes thunk words in the immutable initializer object or the captured initial bytes.
/// Mutable storage is read from its declared initial image. `vtables`: the vtables it names are
/// walked too (the real-time index keys them on their own and passes false).
pub(crate) fn static_initial_thunks(u: &Unit, d: DefId, initial: Option<u64>, vtables: bool) -> Vec<u32> {
    let mut slots = Vec::new();
    static_initial_thunks_seen(u, d, initial, vtables, &mut slots, &mut crate::fxhash::HashSet::default());
    slots
}

/// `static_initial_thunks` into `slots`, skipping the symbols in `seen` (data objects, statics,
/// thunks): one set over many statics' walks, so a graph they share is walked once.
pub(crate) fn static_initial_thunks_seen(u: &Unit, d: DefId, initial: Option<u64>, vtables: bool, slots: &mut Vec<u32>, seen: &mut crate::fxhash::HashSet<u32>) {
    let mut todo = initializer_root(u, d, initial).into_iter().collect();
    visit_initializer(u, &mut todo, vtables, slots, seen, None, &mut || true);
}

pub(crate) fn initializer_root(u: &Unit, d: DefId, initial: Option<u64>) -> Option<Sym> {
    initial.and_then(|a| u.syms.data_at(a)).or_else(|| {
        u.statics.get(&d).and_then(|&a| u.static_sym_at(a))
    })
}

/// A relocation can start anywhere in an initializer graph. Follow the
/// original image through immutable objects, writable blocks and statics.
pub(crate) fn initial_thunks_seen(u: &Unit, mut todo: Vec<Sym>, vtables: bool, slots: &mut Vec<u32>, seen: &mut crate::fxhash::HashSet<u32>) {
    visit_initializer(u, &mut todo, vtables, slots, seen, None, &mut || true);
}

/// Walk captured images outside publish. Only stable symbol IDs cross turns.
/// The tables that lead from a static to its initializer are the owner's alone: a worker passes
/// `statics` and leaves there each one it reaches, marked as seen but not followed.
pub(crate) fn visit_initializer(u: &Unit, todo: &mut Vec<Sym>, vtables: bool, slots: &mut Vec<u32>,
    seen: &mut crate::fxhash::HashSet<u32>, mut statics: Option<&mut Vec<Sym>>, take: &mut dyn FnMut() -> bool) -> bool {
    while let Some(&sym) = todo.last() {
        if !take() { return false; }
        todo.pop();
        let Some(kind) = u.syms.kind_ref(sym.id) else { continue };
        match *kind {
            SymKind::Thunk(_) | SymKind::Made(_) | SymKind::Data(_) | SymKind::Static(_)
            | SymKind::StaticAddr(_) | SymKind::ThreadLocal(_) | SymKind::Rw(_) => {}
            _ => continue,
        }
        if !seen.insert(sym.id) { continue; }
        match *kind {
            SymKind::Thunk(id) => { slots.push(id); continue; }
            SymKind::Made(v) => { todo.push(Sym::new(v)); continue; }
            SymKind::Data(i) => {
                if !vtables && u.syms.is_vtable_obj(i) { continue; }
                if let Some((_, _, ptrs, _)) = obj_ptrs(u, i) {
                    todo.extend(ptrs.iter().filter_map(|(_, s)| *s));
                    continue;
                }
            }
            SymKind::Static(d) | SymKind::StaticAddr(d) | SymKind::ThreadLocal(d) => {
                if let Some(statics) = &mut statics { statics.push(sym); continue; }
                let initial = u.snapshot_static_initial(d).and_then(|a| u.syms.data_at(a))
                    .or_else(|| u.statics.get(&d).and_then(|&a| u.static_sym_at(a)));
                if let Some(root) = initial.filter(|r| r.id != sym.id) {
                    todo.push(root);
                    continue;
                }
            }
            _ => {}
        }
        let bytes = {
            let data = u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner());
            let Some(bytes) = data.get(&sym.id) else { continue };
            // A zero initializer contains no thunk or child address.
            if bytes.iter().all(|&b| b == 0) { continue; }
            bytes.clone()
        };
        // Type and layout queries can wait even for an already placed static.
        crate::owner::forbid_in_strict_publish("a static initializer layout", u32::MAX);
        let Some(offsets) = pointer_offsets(u, u.syms.addr(Sym::new(sym.id)), &bytes) else { continue };
        for off in offsets {
            if off as usize + u.ptr_bytes() as usize > bytes.len() { continue; }
            let v = word_in(u, &bytes, off as usize);
            if let Some(id) = u.thunk_slot(v) {
                slots.push(id);
            } else if let Some(child) = u.syms.containing(v).or_else(|| u.static_sym_at(v)).or_else(|| u.syms.rw_sym_at(v)) {
                todo.push(child);
            }
        }
    }
    true
}

/// Thunk at one pointer-sized vtable word, if that word names a function.
pub(crate) fn vtable_word_thunk(u: &Unit, addr: u64, word: u32) -> Option<u32> {
    let idx = u.syms.obj_of(u.syms.data_at(addr)?)?;
    let (_, _, ptrs, _) = obj_ptrs(u, idx)?;
    let offset = word.checked_mul(u.ptr_bytes())?;
    let sym = ptrs.iter().find(|(off, _)| *off == offset)?.1?;
    match u.syms.kind(sym.id)? { SymKind::Thunk(id) => Some(id), _ => None }
}

/// Thunks in the vtable itself. Stored supertrait pointers have their own vtable keys.
pub(crate) fn vtable_thunks(u: &Unit, addr: u64) -> Vec<u32> {
    let Some(idx) = u.syms.data_at(addr).and_then(|s| u.syms.obj_of(s)) else { return Vec::new() };
    let Some((_, _, ptrs, _)) = obj_ptrs(u, idx) else { return Vec::new() };
    ptrs.iter().filter_map(|(_, s)| match u.syms.kind(s.as_ref()?.id)? {
        SymKind::Thunk(id) => Some(id),
        _ => None,
    }).collect()
}

/// The data objects the constant data object at `addr` points at itself (a vtable's supertrait
/// vtables): their addresses.
pub(crate) fn data_children(u: &Unit, addr: u64) -> Vec<u64> {
    let mut out = Vec::new();
    for idx in u.syms.data_at(addr).into_iter().filter_map(|s| match u.syms.kind(s.id) { Some(SymKind::Data(i)) => Some(i), _ => None }) {
        let Some((_, _, ptrs, _)) = obj_ptrs(u, idx) else { continue };
        for s in ptrs.iter().filter_map(|(_, s)| *s) {
            if let Some(SymKind::Data(_)) = u.syms.kind(s.id) {
                out.push(u.syms.addr(s));
            }
        }
    }
    out
}

/// (start, len, pointer words, opaque) of object `idx`, computing the pointer words once.
fn obj_ptrs(u: &Unit, idx: u32) -> Option<(u64, u64, std::sync::Arc<Vec<(u32, Option<Sym>)>>, bool)> {
    let (start, len, kind) = {
        let mut d = u.syms.data.lock().unwrap_or_else(|e| e.into_inner());
        let o = d.objs.get_mut(idx as usize)?;
        if o.mutable {
            return None;
        }
        if let Some(p) = &o.ptrs {
            return Some((o.start, o.len, p.clone(), o.opaque));
        }
        // Fill explicit relocations under the same lock as sparse rebinding.
        // A worker must never republish a placeholder after its invalidation.
        if let DataKind::Relocs(rows) = &o.kind {
            let ptrs = crate::zone_alloc::kept_with(|| std::sync::Arc::new(
                rows.iter().map(|(off, s)| (*off, Some(*s))).collect::<Vec<_>>()));
            o.ptrs = Some(ptrs.clone());
            o.opaque = false;
            return Some((o.start, o.len, ptrs, false));
        }
        (o.start, o.len, o.kind.clone())
    };
    let mut ptrs = Vec::new();
    let mut opaque = false;
    match &kind {
        DataKind::Bytes => {}
        DataKind::Relocs(_) => unreachable!(),
        DataKind::Words(w) => {
            // fewer words than the object holds: its pointer words are unknown (a cached object
            // whose pointers could not be attributed): never stored or folded
            let pw = u.ptr_bytes() as u64;
            if (w.len() as u64) < len / pw {
                opaque = true;
            }
            for (i, x) in w.iter().enumerate() {
                if let Some(t) = x {
                    ptrs.push(((i as u64 * pw) as u32, Some(*t)));
                }
            }
        }
        DataKind::Typed(t) => {
            // The walk reads the program, the type context and layouts: front state, which a
            // front write changes (adopt_collected_tables frees the type interner's arena chunks
            // its image now holds) or replaces (the settle rebuild). Optimiser passes ask here
            // from any compile thread (an O3 worker's simplify): off the owner the walk runs under
            // a front read -- the one the thread holds, or its own. (Without it an O3 worker read a
            // freed chunk in Types::flags during a cold run's adopt: SIGSEGV, JITCOLD3.)
            let _front = (!crate::owner::is_owner() && crate::jit::front_reads_held() == 0).then(|| crate::jit::front_read("ro data walk"));
            let mut words = Vec::new();
            if walk::<false>(u, *t, start, 0, len, &mut words, 0, &mut Vec::new()).is_none() {
                opaque = true;
            }
            for (off, pointee) in words {
                let v = read_ptr(u, start + off as u64);
                // Null/dangling pointers and negative ABI sentinels (macOS RTLD_DEFAULT is
                // -2) live in the reserved end pages, never in a user allocation. They are
                // fixed integers, not addresses to relocate. Do not infer this for other
                // unattributed values: those may be heap or runtime-only addresses.
                if v < 4096 || v >= u64::MAX - 4095 {
                    continue;
                }
                // a word into an anonymous writable block names, in constant data, a read-only
                // copy of the block's bytes (promoted_copy) or nothing: the block's symbol would
                // be stored as a fresh, zeroed block per link (cache.rs enc_sym tag 8), so the
                // next run read zeros where the cold run read the initializer's bytes
                let s = match provenance(u, v) {
                    Some(s) if matches!(u.syms.kind(s.id), Some(SymKind::Rw(_))) => pointee.and_then(|m| promoted_copy(u, m, v)),
                    s => s.or_else(|| pointee.and_then(|m| promoted_copy(u, m, v))),
                };
                ptrs.push((off, s));
            }
        }
    }
    let ptrs = crate::zone_alloc::kept_with(|| std::sync::Arc::new(ptrs.clone()));
    let mut d = u.syms.data.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(o) = d.objs.get_mut(idx as usize) {
        o.ptrs = Some(ptrs.clone());
        o.opaque = opaque;
    }
    Some((start, len, ptrs, opaque))
}

/// A constant value's shared pointer into a writable block an initializer's code wrote (a
/// promoted temporary that was not constant bytes when the code was lowered, e.g. a table of
/// pointers: lower.rs `rw_sym`): the block's bytes as a read-only data object of the block's
/// type, and the pointer as that object plus its offset. A shared `&'static T` / `*const T`
/// into a `Freeze` block is never written through, so the copy is the same value (only its
/// address differs, as a promoted constant's may); `&mut`, `*mut`, interior mutability and
/// blocks linked from the disk cache (untyped) keep the pointer unattributed.
fn promoted_copy(u: &Unit, mutable: bool, v: u64) -> Option<Sym> {
    if mutable {
        return None;
    }
    let (start, size, ty) = {
        let b = u.syms.rw_starts.lock().unwrap_or_else(|e| e.into_inner());
        let (&start, &(size, ty)) = b.range(..=v).next_back()?;
        (start, size, ty)
    };
    if v >= start + size || !u.in_rw(start, size) || !u.tcx.is_freeze(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), ty) {
        return None;
    }
    // a constant's per-domain copy (domain.rs rehome_const) is per-domain on purpose: its words
    // reach statics, and a shared read-only copy would hand every domain the compile domain's
    let block = u.syms.rw_syms.lock().unwrap_or_else(|e| e.into_inner()).get(&start).copied();
    if block.is_some_and(|b| u.syms.const_copies.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&b.id)) {
        return None;
    }
    let l = u.lay.of(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, ty);
    if l.size as u64 > size {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(start as *const u8, l.size as usize) }.to_vec();
    let a = u.data(&bytes, l.align.max(1) as u64, DataKind::Typed(ty));
    let mut s = u.data_sym(a);
    s.off = (v - start) as i64;
    Some(s)
}

/// The domain-local target of a word in an initializer. Preserve data object precedence
/// (including its one-past pointer) and avoid resolving process-wide symbols.
pub(crate) fn domain_target_at(u: &Unit, addr: u64) -> Option<Sym> {
    if addr.wrapping_sub(u.syms.dom0()) >= crate::domain::BLOCK_SIZE as u64 { return None; }
    u.syms.containing_mutable(addr).or_else(|| u.static_sym_at(addr)).or_else(|| u.syms.rw_sym_at(addr))
}

/// What a pointer value stored in data points to, as a symbol: a data object (+ offset), a
/// function's thunk, a static. None: not attributable (the word then never folds).
fn provenance(u: &Unit, v: u64) -> Option<Sym> {
    if let Some(s) = u.syms.containing(v) {
        return Some(s);
    }
    if let Some(id) = u.thunk_slot(v) {
        return Some(u.syms.intern(SymKind::Thunk(id), v));
    }
    if let Some(s) = u.static_sym_at(v) {
        return Some(s);
    }
    if let Some((key, start)) = crate::provided::shared_at(u, v) {
        let mut s = u.syms.intern(SymKind::Provided(format!("static:{key}")), start);
        s.off = (v - start) as i64;
        return Some(s);
    }
    // an anonymous mutable block (a promoted temporary, a per-domain constant): per-domain storage
    // like a static, so a word pointing into it is rebased in every domain's copy (domain.rs)
    if let Some(s) = u.syms.rw_sym_at(v) {
        return Some(s);
    }
    // Runtime entries are all installed at Unit creation. Prefer their stable names over
    // foreign aliases (e.g. memcpy), never the symbol id / order of compilation.
    let rt = u.syms.rt_by_addr.get_or_init(|| {
        let _k = crate::zone_alloc::kept();
        let mut entries: Vec<_> = u.syms.kinds.iter().enumerate().filter_map(|(i, k)| match k {
            SymKind::Rt(n) => Some((*n, Sym::new(i as u32))),
            _ => None,
        }).collect();
        entries.sort_unstable_by_key(|(n, s)| (*n, s.id));
        let mut by_addr = HashMap::default();
        for (_, s) in entries {
            by_addr.entry(u.syms.value(s)).or_insert(s);
        }
        by_addr
    });
    if let Some(&s) = rt.get(&v) {
        return Some(s);
    }
    // Search declarations, not just symbols encountered so far: the latter set depends on
    // compilation order. Distinct C names can alias one address; choose by link name, and
    // let enc_sym canonicalize duplicate declarations of that name. Resolve each batch only
    // once: misses must not trigger another declaration scan / dlsym per pointer word.
    let mut index = u.syms.foreign_by_addr.lock().unwrap_or_else(|e| e.into_inner());
    if index.defs_scanned < u.prog.defs.len() {
        let mut foreign: Vec<_> = u.prog.defs[index.defs_scanned..].iter().enumerate().filter_map(|(i, d)| {
            if matches!(d.kind, crate::program::DefKind::ForeignFn | crate::program::DefKind::ForeignStatic) {
                let d = DefId((index.defs_scanned + i) as u32);
                Some((u.link_name(d), d))
            } else {
                None
            }
        }).collect();
        foreign.sort_unstable_by(|(a, da), (b, db)| a.cmp(b).then(da.0.cmp(&db.0)));
        foreign.dedup_by(|a, b| a.0 == b.0);
        let _k = crate::zone_alloc::kept();
        for (_, d) in foreign {
            if let Some(addr) = u.loaded_foreign_addr(d) {
                // First per address wins, also when later modules add aliases.
                if let std::collections::hash_map::Entry::Vacant(e) = index.by_addr.entry(addr) {
                    if let Some(s) = u.foreign_sym(d) {
                        e.insert(s);
                    }
                }
            }
        }
        index.defs_scanned = u.prog.defs.len();
    }
    index.by_addr.get(&v).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_accepts_zst_closure_and_zero_or_ptr_free_unions_rejects_nonzero_ptr_union() {
        isolated_test!(walk_accepts_zst_closure_and_zero_or_ptr_free_unions_rejects_nonzero_ptr_union);
        use crate::cache::tests::{snapshot_def, snapshot_dir, std_snapshot_unit};
        let dir = snapshot_dir("pointer_maps", r#"
            use std::{mem::MaybeUninit, sync::{LazyLock, OnceLock}};
            pub type PtrUnion = MaybeUninit<*const u8>;
            pub type ScalarUnion = MaybeUninit<u64>;
            pub type PtrArray = [PtrUnion; 4];
            pub type Lock = OnceLock<*const u8>;
            pub type Locks = [OnceLock<u64>; 2];
            unsafe fn write<T>(p: *mut u8, v: T) { (p as *mut T).write(v); }
            pub unsafe fn make_lazy(p: *mut u8) { write(p, LazyLock::new(|| 42u64)); }
            pub fn capture(p: &u64) -> u64 { (move || *p)() }
        "#);
        let (mut u, app) = std_snapshot_unit(&dir);
        let ty = |name| u.tcx.type_of(&u.prog, snapshot_def(&u, app, name)).unwrap();
        let (ptr, scalar, array, lock, locks) = (ty("PtrUnion"), ty("ScalarUnion"), ty("PtrArray"), ty("Lock"), ty("Locks"));
        let make_lazy = snapshot_def(&u, app, "make_lazy");
        let lazy_body = crate::typeck::codegen_body(&u.prog, &u.tcx, make_lazy, &[]);
        let closure = |b: &crate::typeck::Body| b.expr_ty.iter().copied().find(|&t| matches!(u.tcx.tys.kind(t), TyKind::Closure(..))).unwrap();
        let zst = closure(&lazy_body);
        let captures = closure(&crate::typeck::codegen_body(&u.prog, &u.tcx, snapshot_def(&u, app, "capture"), &[]));
        let lazy = lazy_body.expr_ty.iter().copied().find(|&t| matches!(
            u.tcx.tys.kind(t), TyKind::Adt(d, args, _) if u.prog.name(*d) == "LazyLock" && u.tcx.tys.list(*args).last() == Some(&zst)
        )).expect("uncoerced LazyLock closure");
        let words = |u: &Unit, t, bytes: &[u8]| {
            let sym = u.data_sym(u.data(bytes, 8, DataKind::Typed(t)));
            obj_pointer_words(u, u.syms.obj_of(sym).unwrap())
        };
        assert_eq!(u.layout_of(zst).size, 0);
        assert_eq!(words(&u, zst, &[]), Some(vec![]));
        assert_eq!(u.layout_of(captures).size, 8);
        assert_eq!(words(&u, captures, &[0; 8]), None);
        assert_eq!(words(&u, ptr, &[0; 8]), Some(vec![]));
        assert_eq!(words(&u, scalar, &7u64.to_ne_bytes()), Some(vec![]));
        assert_eq!(words(&u, ptr, &0x1234_5678u64.to_ne_bytes()), None);
        let mut elements = [0; 32];
        elements[16..24].copy_from_slice(&0x1234_5678u64.to_ne_bytes());
        assert_eq!(words(&u, array, &elements), None);

        let lazy_size = u.layout_of(lazy).size as usize;
        let mut lazy_bytes = vec![0u64; lazy_size.div_ceil(8)];
        let entry = u.entry(u.fn_id(crate::jit::FnKey::Inst(make_lazy, vec![])));
        unsafe { crate::jit::call_jit(&mut *u, entry, lazy_bytes.as_mut_ptr() as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        let bytes = unsafe { std::slice::from_raw_parts(lazy_bytes.as_ptr().cast(), lazy_size) };
        assert_eq!(words(&u, lazy, bytes), Some(vec![]));

        for (t, count) in [(lock, 1usize), (locks, 2)] {
            let et = match u.tcx.tys.kind(t) { TyKind::Array(et, _) => *et, _ => t };
            let l = u.layout_of(et);
            let stride = l.size as usize;
            let state = l.fields[0] as usize;
            let value = l.fields[1] as usize;
            let mut bytes = vec![0xaa; count * stride];
            bytes[state..state + 4].copy_from_slice(&3u32.to_ne_bytes());
            if count == 2 {
                bytes[stride + state..stride + state + 4].fill(0);
                bytes[stride + value..stride + value + 8].fill(0x55);
            }
            crate::ctfe::zero_undefined(&mut u, t, bytes.as_mut_ptr() as u64);
            assert_eq!(bytes[value..value + 8], [0; 8], "incomplete OnceLock");
            if count == 2 { assert_eq!(bytes[stride + value..stride + value + 8], [0x55; 8], "complete OnceLock"); }
            assert_eq!(words(&u, t, &bytes), Some(vec![]));
            assert_eq!(typed_offsets::<true>(&u, t, &bytes), Some(vec![]));
            if count == 2 {
                // Even a pointer-free lock must check its own unpublished payload.
                bytes[stride + state..stride + state + 4].copy_from_slice(&3u32.to_ne_bytes());
                assert_eq!(typed_offsets::<true>(&u, t, &bytes), None);
            }
        }
        // An incomplete OnceLock with non-zero bytes in its uninitialized payload must still be refused portably.
        let l = u.layout_of(lock);
        let mut dirty = vec![0u8; l.size as usize];
        dirty[l.fields[0] as usize..l.fields[0] as usize + 4].copy_from_slice(&3u32.to_ne_bytes());
        dirty[l.fields[1] as usize..l.fields[1] as usize + 8].fill(0x55);
        assert_eq!(typed_offsets::<true>(&u, lock, &dirty), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn walk_array_beyond_cutoff_never_drops_tail_elements() {
        isolated_test!(walk_array_beyond_cutoff_never_drops_tail_elements);
        const TAIL: usize = 1 << 20;
        let (u, _) = crate::jit::tests::unit_of("array_relocations", r#"
            #![no_std]
            pub union PtrUnion { ptr: *const u8, bits: u64 }
            pub union ScalarUnion { byte: u8, other: i8 }
            #[repr(C)] pub enum OptPtr { None, Some(*const u8) }
            pub type ArrU8 = [u8; 1048577];
            pub type ArrScalarUnion = [ScalarUnion; 1048577];
            pub type ArrPtr = [*const u8; 1048577];
            pub type ArrPtrUnion = [PtrUnion; 1048577];
            pub type ArrOptPtr = [OptPtr; 1048577];
            pub type ArrZeroPtrUnion = [PtrUnion; 0];
        "#, &[], false);
        let ty = |name: &str| {
            let d = DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == name).unwrap() as u32);
            u.tcx.type_of(&u.prog, d).unwrap()
        };
        let scalars = vec![0x5a; TAIL + 1];
        for name in ["ArrU8", "ArrScalarUnion"] {
            assert_eq!(value_pointer_offsets(&u, ty(name), &scalars), Some(vec![]), "{name}");
        }
        assert_eq!(value_pointer_offsets(&u, ty("ArrZeroPtrUnion"), &[]), Some(vec![]));
        let target = u.data(b"target", 1, DataKind::Bytes);
        for name in ["ArrPtr", "ArrPtrUnion", "ArrOptPtr"] {
            let t = ty(name);
            let TyKind::Array(et, _) = *u.tcx.tys.kind(t) else { panic!("{name} array") };
            let layout = u.layout_of(et);
            let stride = layout.size as usize;
            let mut bytes = vec![0; (TAIL + 1) * stride];
            let last = &mut bytes[TAIL * stride..];
            let ptr_off = if name == "ArrOptPtr" {
                let (tag, _) = layout.tag.unwrap();
                last[tag as usize] = 1;
                layout.variant_fields[1][0] as usize
            } else { 0 };
            last[ptr_off..ptr_off + 8].copy_from_slice(&target.to_ne_bytes());
            assert_eq!(value_pointer_offsets(&u, t, &bytes), None, "{name} tail");
            let at = u.data(&bytes, layout.align as u64, DataKind::Typed(t));
            let sym = u.data_sym(at);
            assert_eq!(obj_pointer_words(&u, u.syms.obj_of(sym).unwrap()), None, "{name} object");
            assert!(matches!(read_obj(&u, sym, 1), relax_backend::passes::RoRead::No), "{name} read");
        }
    }

    #[test]
    fn a_batch_between_registered_objects_indexes_as_one_insertion_each() {
        isolated_test!(a_batch_between_registered_objects_indexes_as_one_insertion_each);
        let obj = |start, len, sym| DataObj { start, len, align: 8, kind: DataKind::Bytes, sym, name: None, is_vtable: false,
            shadowed: false, mutable: false, ptrs: None, opaque: false };
        // Vtables first, then batches between, onto, before and behind them, with repeats of their own.
        let vtables: Vec<(u64, u64)> = (0..64).map(|i| (0x20000 + i * 0x100, 24)).collect();
        let between = (0..200).map(|i| (0x20000 + i * 7 % 200 * 0x40, 8 + i % 5)).collect();
        let batches: [Vec<(u64, u64)>; 7] = [vtables.clone(), between, vec![], vec![(0x1f000, 8)], vec![(0x90000, 0), (0x90000, 0x4000), (0x91000, 8)],
            vec![(0x20100, 8), (0x20100, 16), (0x1f000, 8), (0x20100, 32)], vec![(0xa0000, 8), (0xa0100, 8)]];
        let (mut one, mut all) = (DataIndex::default(), DataIndex::default());
        for batch in batches {
            let first = all.objs.len();
            for &(start, len) in &batch {
                let idx = one.objs.len() as u32;
                one.objs.push(obj(start, len, idx));
                one.insert_start(start, len, idx);
                all.objs.push(obj(start, len, idx));
            }
            all.insert_starts(first);
            assert!(all.by_start.is_sorted_by(|a, b| a.0 < b.0));
            assert_eq!((&all.by_start, all.max_end), (&one.by_start, one.max_end));
            assert!(all.objs.iter().zip(&one.objs).all(|(a, b)| a.shadowed == b.shadowed));
        }
        assert!(all.objs.iter().any(|o| o.shadowed));

        let mut u = Unit::new_code_only(&std::sync::Arc::new(crate::Session::default()), false);
        u.retired = true;
        let before = u.syms.data.lock().unwrap().by_start.len();
        let row = |&(start, len): &(u64, u64)| (start, len, 8, None);
        u.syms.add_data_batch(vtables.iter().map(row).collect(), |_, _| Vec::new());
        let mut data: Vec<_> = [(0x1f000, 8), vtables[3], (0x20308, 8), vtables[9]].iter().map(row).collect();
        u.syms.retain_missing_data(&mut data);
        assert_eq!(data.iter().map(|r| r.0).collect::<Vec<_>>(), [0x1f000, 0x20308]);
        let syms = u.syms.add_data_batch(data, |_, _| Vec::new());
        assert_eq!([0x1f000, 0x20308].map(|at| u.syms.data_at(at).unwrap()), syms[..]);
        assert_eq!(u.syms.data.lock().unwrap().by_start.len(), before + vtables.len() + 2);
    }

    #[test]
    fn sorted_by_start_replacement_and_o1_find_rt() {
        isolated_test!(sorted_by_start_replacement_and_o1_find_rt);
        let session = std::sync::Arc::new(crate::Session::default());
        let prog = crate::program::Program::new(&session);
        let mut u = Unit::new(prog, crate::tcx::Tcx::new(), 0);
        let boot = u.syms.find_rt("memcpy").unwrap();
        assert_eq!(u.syms.kind_ref(boot.id), Some(&SymKind::Rt("memcpy")));
        assert!(u.syms.find_rt("const_fuel").is_none());
        let lazy = crate::lower::intern_lazy_rt(&mut u, "const_fuel").unwrap();
        assert_eq!(u.syms.find_rt("const_fuel"), Some(lazy));
        assert_eq!(u.syms.intern(SymKind::Rt("const_fuel"), 0), lazy);
        // a cached twin's alias entry links through the lazy table as the other helpers do
        let alias = crate::lower::intern_lazy_rt(&mut u, "alias_entry").expect("alias_entry is a lazy runtime helper");
        assert_eq!(u.syms.addr(alias), relax_alias_entry as *const () as usize as u64);
        assert_eq!(u.syms.find_rt("alias_entry"), Some(alias));

        let syms = &u.syms;
        // notes are found by name without a String (note_str), as note and intern find them
        let note = syms.note_str("call site a");
        assert_eq!(syms.note("call site a".to_string()), note);
        assert_eq!(syms.intern(SymKind::Note("call site a".to_string()), 0), note);
        assert_ne!(syms.note_str("call site b"), note);
        assert!(matches!(syms.kind_ref(note.id), Some(SymKind::Note(n)) if n == "call site a"));
        let start = 0x20000;
        let old = syms.add_data(start, 32, 1, DataKind::Bytes, false);
        syms.add_data(start + 64, 0, 4, DataKind::Bytes, false);
        let name = "vtable:object#00000000:dyn Trait#00000000";
        let mut notified = Vec::new();
        let batch = syms.add_data_batch_with(
            vec![(start + 64, 0, 1, None), (start, 16, 8, Some(name.into())), (start + 32, 8, 8, None)],
            |i, all| if i == 2 { vec![(0, all[1])] } else { Vec::new() },
            |at, n| {
                assert!(syms.data.try_lock().is_ok(), "notify after releasing the data index");
                notified.push((at, n.to_owned()));
            },
        );
        assert_eq!(notified, [(start, name.to_owned())]);
        assert!(syms.is_made(batch[1]), "a placed constant refers to the placed vtable");
        assert!(syms.is_vtable(start));
        let offset = Sym { id: batch[2].id, off: -32 };
        assert_eq!(syms.vtable_refs([old, batch[1], batch[2], offset].into_iter()), [start; 3]);
        assert_eq!(syms.data_at(start + 64), Some(batch[0]), "equal greatest start replaces that entry");
        assert_eq!(syms.object_of(start + 64), Some((start + 64, 0, 1, false)), "zero-size objects own their start");
        assert_eq!(syms.object_of(start + 65), None);
        let new = syms.add_data(start, 8, 4, DataKind::Relocs(vec![(0, old)]), true);
        assert_ne!(new, batch[1]);
        assert_eq!(syms.data_at(start), Some(new));
        assert!(matches!(syms.kind_at(start), DataKind::Relocs(r) if r == [(0, old)]));
        assert_eq!(pointer_offsets(&u, start, &[]), Some(vec![0]));
        assert!(!syms.is_vtable(start), "the latest object at this start has no vtable name");
        assert!(syms.vtable_refs([batch[1], new, offset].into_iter()).is_empty());
        assert!(syms.vtable_starts().contains(&start), "the earlier vtable keeps its address");
        assert_eq!(syms.object_of(start + 7), Some((start, 8, 4, true)));
        assert_eq!(syms.object_of(start + 8), None);
        let end = Sym { id: new.id, off: 8 };
        assert_eq!(syms.containing(start + 8), Some(end));
        assert_eq!(syms.containing(start + 9), None);
        assert_eq!(syms.data_words(&(start + 8).to_le_bytes()), [end]);
        assert!(syms.data_words(&(start + 9).to_le_bytes()).is_empty());
        // data_words' range guard finds what a search of every word finds: one past the highest
        // object's end belongs to it; below the lowest start or past every end, nothing (a float,
        // text, a small integer)
        let words = [start + 64, start + 65, start - 1, 1.0f64.to_bits(), u64::from_le_bytes(*b"ASCIItxt"), start + 33, start, 0x10000, u64::MAX];
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let each: Vec<Sym> = words.iter().filter(|&&w| w > 0x10000).filter_map(|&w| syms.containing(w)).collect();
        assert_eq!(each.len(), 3, "the highest object's end, an interior word and a start");
        assert_eq!(syms.data_words(&bytes), each);
        assert_eq!(syms.data_at(start + 1), None);
        syms.set_data_kind(start, DataKind::Bytes);
        assert_eq!(pointer_offsets(&u, start, &[]), Some(Vec::new()));
    }
}

#[cfg(test)]
mod provenance_tests {
    use super::*;

    #[test]
    fn rw_sym_at_rejects_out_of_block_addresses_without_lock() {
        isolated_test!(rw_sym_at_rejects_out_of_block_addresses_without_lock);
        let (u, _) = crate::jit::tests::unit_of("rw_lookup", "#![no_std] fn f() {}", &[], false);
        let rw = u.rw_sym(16, 8, None);
        let at = u.syms.addr(rw);
        let ro = u.data(&[0; 8], 8, DataKind::Bytes);
        let held = u.syms.rw_syms.lock().unwrap();
        for word in [0, 0x10001, ro, u.syms.dom0() + crate::domain::BLOCK_SIZE as u64] {
            assert_eq!(u.syms.rw_sym_at(word), None);
        }
        drop(held);
        assert_eq!(u.syms.rw_sym_at(at + 7), Some(Sym { id: rw.id, off: 7 }));
        assert_eq!(u.syms.rw_sym_at(at + 16), None);
    }

    #[test]
    fn domain_create_rebases_static_and_rw_without_foreign_scan() {
        isolated_test!(domain_create_rebases_static_and_rw_without_foreign_scan);
        let (u, _) = crate::jit::tests::unit_of("domain_words",
            "#![no_std] static A: usize = 0; static B: usize = 0; extern \"C\" { fn abs(x: i32) -> i32; }", &[], false);
        let dom0 = u.syms.dom0();
        let mut images = Vec::new();
        for (name, size) in [("A", 16), ("B", 8)] {
            let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
            let at = u.rw_data(size, 8);
            u.syms.insert_static_span(at, d, size);
            images.push((u.syms.intern(SymKind::Static(d), at), at));
        }
        let [(a, aa), (b, ab)] = images[..] else { unreachable!() };
        let table = u.rw_sym(65544, 8, None);
        let at = u.syms.addr(table);
        let scalar = 0x1234_5678_4321u64;
        unsafe {
            (aa as *mut u64).write(aa);
            ((aa + 8) as *mut u64).write(at);
            (ab as *mut u64).write(aa);
            std::slice::from_raw_parts_mut(at as *mut u64, 65544 / 8).fill(scalar);
        }
        crate::domain::capture_static_sized(&u, a, 16);
        crate::domain::capture_static_sized(&u, b, 8);
        let base = crate::domain::create(&u);
        let copy = |addr| base + (addr - dom0);
        unsafe {
            assert_eq!(*(copy(aa) as *const u64), copy(aa));
            assert_eq!(*(copy(aa + 8) as *const u64), copy(at));
            assert_eq!(*(copy(ab) as *const u64), copy(aa));
            assert!(std::slice::from_raw_parts(copy(at) as *const u64, 65544 / 8).iter().all(|&w| w == scalar));
        }
        assert_eq!(u.syms.foreign_by_addr.lock().unwrap().defs_scanned, 0);
        crate::domain::destroy(base);
    }

    #[test]
    fn address_maps_are_lazy_and_extend_for_new_defs() {
        isolated_test!(address_maps_are_lazy_and_extend_for_new_defs);
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-provenance-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("first.rs");
        std::fs::write(&source, r#"
            extern "C" {
                #[link_name = "abs"] fn abs_b(x: i32) -> i32;
                #[link_name = "abs"] fn abs_a(x: i32) -> i32;
            }
        "#).unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("first", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let def = |u: &Unit, name: &str| DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == name).unwrap() as u32);
        assert!(u.syms.rt_by_addr.get().is_none());
        assert_eq!(u.syms.foreign_by_addr.lock().unwrap().defs_scanned, 0);
        let data = u.data(b"data", 1, DataKind::Bytes);
        assert_eq!(provenance(&u, data), Some(u.data_sym(data)));
        assert!(u.syms.rt_by_addr.get().is_none());

        let rt = u.syms.find_rt("memcpy").unwrap();
        assert_eq!(provenance(&u, u.syms.value(rt)), Some(rt));
        assert!(u.syms.rt_by_addr.get().is_some());
        assert_eq!(u.syms.foreign_by_addr.lock().unwrap().defs_scanned, 0);

        let abs = def(&u, "abs_b");
        let addr = u.loaded_foreign_addr(abs).unwrap();
        let sym = provenance(&u, addr).unwrap();
        // Equal link names choose the first DefId, regardless of Rust declaration name.
        assert_eq!(u.syms.foreign_def(sym.id), Some(abs));
        assert_eq!(u.syms.foreign_by_addr.lock().unwrap().defs_scanned, u.prog.defs.len());
        let heap = Box::new(42u64);
        for _ in 0..100 {
            assert_eq!(provenance(&u, addr), Some(sym));
            assert_eq!(provenance(&u, &*heap as *const u64 as u64), None);
        }

        let source = root.join("later.rs");
        std::fs::write(&source, r#"
            extern "C" {
                fn llabs(x: i64) -> i64;
                #[link_name = "abs"] fn abs_later(x: i32) -> i32;
            }
        "#).unwrap();
        // (llabs, not labs: a 32-bit `long` makes Windows' labs the same code as abs, at abs's
        // address, which names abs_b)
        u.prog.load_crate("later", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let llabs = def(&u, "llabs");
        let addr_llabs = u.loaded_foreign_addr(llabs).unwrap();
        let sym_llabs = provenance(&u, addr_llabs).unwrap();
        assert_eq!(u.syms.foreign_def(sym_llabs.id), Some(llabs));
        assert_eq!(provenance(&u, addr), Some(sym));
        assert_eq!(u.syms.foreign_by_addr.lock().unwrap().defs_scanned, u.prog.defs.len());
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// Collects the pointer words of a value of type `t` at `base + off`: (offset, whether a data
/// pointer is `&mut` / `*mut`; None for a fn pointer or a vtable word). None: the value cannot
/// be classified (union, unknown layout): the whole object is opaque.
/// A pointer word of the program's data at native address `at`, as a native address (a wasm32
/// word holds the offset into the window; null and small sentinels stay as they are).
pub fn read_ptr(u: &Unit, at: u64) -> u64 {
    if u.ptr_bytes() == 4 {
        let v = unsafe { (at as *const u32).read_unaligned() } as u64;
        if v < 4096 || v >= u32::MAX as u64 - 4095 { v } else { crate::web32::native(v) }
    } else {
        unsafe { (at as *const u64).read_unaligned() }
    }
}

/// The pointer word at byte `k` of a data image, as a native address (see `read_ptr`).
pub fn word_in(u: &Unit, b: &[u8], k: usize) -> u64 {
    read_ptr(u, b[k..k + u.ptr_bytes() as usize].as_ptr() as u64)
}

/// Writes pointer word `v` (a native address, or a small integer) at native address `at`.
pub unsafe fn write_ptr(u: &Unit, at: u64, v: u64) {
    let w = u.ptr_word(v);
    std::ptr::copy_nonoverlapping(w.as_ptr(), at as *mut u8, w.len());
}

const WALK_ARRAY_CAP: u64 = 1 << 20;

fn walk<const PORTABLE: bool>(u: &Unit, t: TyId, base: u64, off: u32, limit: u64, out: &mut Vec<(u32, Option<bool>)>, depth: u32, discs: &mut Vec<(DefId, Vec<i128>)>) -> Option<()> {
    if depth > 24 {
        return None;
    }
    // N:rustc_ty_utils/src/layout.rs:63-75 @8d1a764: inspect the normalized
    // type, including native array lengths, just as the layout query does.
    let t = u.tcx.try_normalize_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), t).ok()?;
    match u.tcx.tys.kind(t).clone() {
        TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) | TyKind::Never => Some(()),
        TyKind::Tuple(ts) if ts.is_empty() => Some(()),
        TyKind::Ref(m, inner, _) | TyKind::Ptr(m, inner) => {
            out.push((off, Some(m)));
            match u.tcx.tys.kind(inner).clone() {
                // fat pointers: (ptr, len) or (ptr, vtable)
                TyKind::Str | TyKind::Slice(_) => {}
                TyKind::Dyn(..) => out.push((off + u.ptr_bytes(), None)),
                // an unsized struct (`&CStr`, `&Path`): its tail's metadata, a length or a vtable
                _ => match u.lay.unsized_tail(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, inner) {
                    Some((_, tail)) => match u.tcx.tys.kind(tail) {
                        TyKind::Str | TyKind::Slice(_) => {}
                        TyKind::Dyn(..) => out.push((off + u.ptr_bytes(), None)),
                        _ => return None,
                    },
                    None => {}
                },
            }
            Some(())
        }
        TyKind::FnPtr(..) => {
            out.push((off, None));
            Some(())
        }
        TyKind::FnDef(..) => Some(()),
        TyKind::Array(et, n) => {
            let n = n.try_to_target_usize(&u.tcx.tys).expect("normalized array length");
            let es = u.lay.of(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, et).size as u64;
            if n == 0 || es == 0 {
                return Some(());
            }
            let total = n.checked_mul(es)?;
            if (off as u64).checked_add(total)? > limit { return None; }
            let mut probe = Vec::new();
            walk::<PORTABLE>(u, et, base, off, limit, &mut probe, depth + 1, discs)?;
            let value_dep = has_value_dependent(u, et, 0);
            if probe.is_empty() && !value_dep { return Some(()); }
            if n > WALK_ARRAY_CAP { return None; }
            out.extend_from_slice(&probe);
            if !value_dep {
                out.reserve(probe.len().checked_mul((n - 1) as usize)?);
                for i in 1..n {
                    let delta = i.checked_mul(es)?;
                    for &(po, m) in &probe {
                        let next = u32::try_from((po as u64).checked_add(delta)?).ok()?;
                        out.push((next, m));
                    }
                }
            } else {
                for i in 1..n {
                    let elem_off = u32::try_from((off as u64).checked_add(i.checked_mul(es)?)?).ok()?;
                    walk::<PORTABLE>(u, et, base, elem_off, limit, out, depth + 1, discs)?;
                }
            }
            Some(())
        }
        TyKind::Tuple(ts) => {
            let l = u.lay.of(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, t);
            for (i, ft) in u.tcx.tys.list(ts).iter().enumerate() {
                let fo = *l.fields.get(i)?;
                walk::<PORTABLE>(u, *ft, base, off.checked_add(fo)?, limit, out, depth + 1, discs)?;
            }
            Some(())
        }
        TyKind::Adt(d, args, _) => {
            let adt = u.tcx.adts.get(&d)?;
            let l = u.lay.of(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, t);
            if !adt.is_enum && !adt.is_union {
                let end = (off as u64).checked_add(l.size as u64)?;
                if end <= limit && crate::ctfe::is_incomplete_once_lock(u, d, &l, base + off as u64) {
                    let val_off = *l.fields.get(1)?;
                    let val_ty = u.tcx.field_ty(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, 0, 1, u.tcx.tys.list(args));
                    let val_size = u.lay.of(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, val_ty).size as usize;
                    let val_start = (off as u64).checked_add(val_off as u64)?;
                    if val_start.checked_add(val_size as u64)? > limit { return None; }
                    // SAFETY: the whole payload lies within the input image.
                    let bytes = unsafe { std::slice::from_raw_parts((base + val_start) as *const u8, val_size) };
                    return bytes.iter().all(|&b| b == 0).then_some(());
                }
            }
            if adt.is_union {
                // A zero word can be folded locally, but it does not prove which
                // union field the producer initialized for a portable image.
                if PORTABLE { return type_has_no_ptrs(u, t, 0).then_some(()); }
                let end = (off as u64).checked_add(l.size as u64)?;
                if end > limit { return None; }
                let bytes = unsafe { std::slice::from_raw_parts((base + off as u64) as *const u8, l.size as usize) };
                return (bytes.iter().all(|&b| b == 0) || type_has_no_ptrs(u, t, 0)).then_some(());
            }
            let vi = if adt.is_enum {
                match l.tag {
                    Some((toff, Mem::Int(n, _))) => {
                        let mut raw = [0u8; 16];
                        let pos = (off as u64).checked_add(toff as u64)?;
                        if pos.checked_add(n as u64)? > limit || n as usize > 16 { return None; }
                        let p = (base + pos) as *const u8;
                        for k in 0..n as usize {
                            raw[k] = unsafe { *p.add(k) };
                        }
                        let disc = crate::lower::decode_tag_const(u, i128::from_le_bytes(raw), &l, &adt)?;
                        // the enum's discriminant values are the type's, not the element's: worked
                        // out once per walk (an array of enums asks once per element)
                        let at = match discs.iter().position(|(x, _)| *x == d) {
                            Some(at) => at,
                            None => {
                                discs.push((d, adt.discriminants(&u.tcx, &u.prog).iter().map(|(_, v)| v.signed_value()).collect()));
                                discs.len() - 1
                            }
                        };
                        discs[at].1.iter().position(|v| *v == disc)?
                    }
                    Some(_) => return None,
                    None => 0,
                }
            } else {
                0
            };
            let fields = adt.variants.get(vi)?.fields.clone();
            for fi in 0..fields.len() {
                let ft = u.tcx.field_ty(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, vi as u32, fi as u32, u.tcx.tys.list(args));
                let fo = if adt.is_enum { l.variant_fields.get(vi).and_then(|v| v.get(fi)).copied() } else { l.fields.get(fi).copied() };
                walk::<PORTABLE>(u, ft, base, off.checked_add(fo?)?, limit, out, depth + 1, discs)?;
            }
            Some(())
        }
        TyKind::Closure(..) => (u.lay.of(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, t).size == 0).then_some(()),
        _ => None,
    }
}

/// A union is pointer-free only when every possible field is pointer-free.
fn type_has_no_ptrs(u: &Unit, t: TyId, depth: u32) -> bool {
    if depth > 16 { return false; }
    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
    let Ok(t) = u.tcx.try_normalize_erasing_regions(&u.prog, env, t) else { return false };
    match u.tcx.tys.kind(t).clone() {
        TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) | TyKind::Never | TyKind::FnDef(..) => true,
        TyKind::Closure(..) => u.lay.of(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, t).size == 0,
        TyKind::Tuple(ts) => u.tcx.tys.list(ts).iter().all(|&ft| type_has_no_ptrs(u, ft, depth + 1)),
        TyKind::Array(e, _) => type_has_no_ptrs(u, e, depth + 1),
        TyKind::Adt(d, args, _) => u.tcx.adts.get(&d).is_some_and(|a| {
            a.variants.iter().enumerate().all(|(vi, v)| (0..v.fields.len()).all(|fi| {
                let ft = u.tcx.field_ty(&u.prog, env, d, vi as u32, fi as u32, u.tcx.tys.list(args));
                type_has_no_ptrs(u, ft, depth + 1)
            }))
        }),
        _ => false,
    }
}

/// Whether a different array element could have a different pointer map.
fn has_value_dependent(u: &Unit, t: TyId, depth: u32) -> bool {
    if depth > 8 {
        return true;
    }
    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
    let Ok(t) = u.tcx.try_normalize_erasing_regions(&u.prog, env, t) else { return true };
    match u.tcx.tys.kind(t).clone() {
        TyKind::Adt(d, args, _) => match u.tcx.adts.get(&d) {
            Some(a) if a.is_enum => true,
            Some(a) if a.is_union => !type_has_no_ptrs(u, t, 0),
            Some(_) if crate::ctfe::is_std_once_lock_def(u, d) => true,
            Some(a) => a.variants.iter().enumerate().any(|(vi, v)| (0..v.fields.len()).any(|fi| {
                let ft = u.tcx.field_ty(&u.prog, env, d, vi as u32, fi as u32, u.tcx.tys.list(args));
                has_value_dependent(u, ft, depth + 1)
            })),
            None => true,
        },
        TyKind::Tuple(ts) => u.tcx.tys.list(ts).iter().any(|&x| has_value_dependent(u, x, depth + 1)),
        TyKind::Array(e, _) => has_value_dependent(u, e, depth + 1),
        TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) | TyKind::Never | TyKind::FnDef(..)
        | TyKind::FnPtr(..) | TyKind::Ref(..) | TyKind::Ptr(..) | TyKind::Closure(..) => false,
        _ => true,
    }
}

/// Every symbol and its kind (RELAX_SYMS diagnostics).
pub fn dump(u: &Unit) -> Vec<(u32, SymKind, u64)> {
    u.syms.kinds.iter().enumerate().map(|(i, k)| (i as u32, k.clone(), unsafe { std::ptr::read((u.syms.vals as *const u64).add(i)) })).collect()
}

/// A stable description of a symbol (the same in every run of the same sources): what the
/// RELAX_RELOC_SIG / RELAX_CODE_SIG dumps print instead of symbol ids, and what the disk cache
/// will key relocations by.
pub fn describe(u: &Unit, s: Sym) -> String {
    let base = match u.syms.kind(s.id) {
        None => format!("?{}", s.id),
        Some(SymKind::Rt(n)) => format!("rt:{}", n),
        Some(SymKind::Static(d)) => format!("static:{}", u.prog.def_path(d)),
        Some(SymKind::ThreadLocal(d)) => format!("thread_local:{}", u.prog.def_path(d)),
        Some(SymKind::Foreign(n)) => format!("c:{}", n),
        Some(SymKind::Missing(n)) => format!("missing:{}", n),
        Some(SymKind::StaticAddr(d)) => format!("static-addr:{}", u.prog.def_path(d)),
        Some(SymKind::Site(i)) => {
            let sites = u.sites.lock().unwrap_or_else(|e| e.into_inner());
            match sites.get(i as usize) {
                Some(x) => format!("site:{}:{}:{}", u.prog.file_paths.get(x.file as usize).map_or("", |p| p.as_str()), x.pos, x.msg),
                None => format!("site:?{}", i),
            }
        }
        Some(SymKind::Thunk(id)) => format!("thunk:{}", stable_fn_name(u, id)),
        Some(SymKind::TierRec(id)) => format!("loop-counter:{}", stable_fn_name(u, id)),
        Some(SymKind::Provided(n)) => format!("provided:{}", n),
        Some(SymKind::SbThunk(id)) => format!("sandbox-thunk:{}", stable_fn_name(u, id)),
        Some(SymKind::SbPlace(id)) => format!("sandbox-place:{}", describe(u, Sym::new(id))),
        Some(SymKind::SbTls(id)) => format!("sandbox-tls:{}", describe(u, Sym::new(id))),
        Some(SymKind::SbTable) => "sandbox-table".to_string(),
        Some(SymKind::SbHost(n)) => format!("sandbox-host:{}", n),
        Some(SymKind::Note(n)) => format!("note:{n}"),
        Some(SymKind::Made(v)) => format!("made:{}", describe(u, Sym::new(v))),
        Some(SymKind::Rw(k)) => {
            let b = u.syms.rw_blocks.lock().unwrap_or_else(|e| e.into_inner());
            let (sz, al) = b.get(k as usize).copied().unwrap_or((0, 0));
            format!("rw:{}:{}", sz, al)
        }
        Some(SymKind::Data(i)) => {
            let (name, start, len, align, mutable) = {
                let d = u.syms.data.lock().unwrap_or_else(|e| e.into_inner());
                match d.objs.get(i as usize) {
                    Some(o) => (o.name.clone(), o.start, o.len, o.align, o.mutable),
                    None => return format!("data:?{}", i),
                }
            };
            match name {
                Some(n) => format!("data:{}", n),
                // a writable block's bytes are the program's (pointers included): by shape
                None if mutable => format!("rwobj:{}:{}", len, align),
                None => {
                    // pointer words by what they point to, not by this run's addresses
                    let mut b = unsafe { std::slice::from_raw_parts(start as *const u8, len as usize) }.to_vec();
                    let mut h = crate::sip::Sip128::new();
                    for (o, t) in obj_pointer_words(u, i).unwrap_or_default() {
                        let o = o as usize;
                        if o + 8 <= b.len() {
                            b[o..o + 8].fill(0);
                        }
                        h.u32(o as u32);
                        h.str(&describe(u, t));
                    }
                    h.write(&b);
                    format!("bytes:{:032x}", h.finish128())
                }
            }
        }
    };
    if s.off == 0 {
        base
    } else {
        format!("{}{:+}", base, s.off)
    }
}

/// `Sym { id: N, off: M }` in a RIR dump -> its stable description.
pub fn canon_dump(u: &Unit, d: &str) -> String {
    let mut out = String::with_capacity(d.len());
    let mut rest = d;
    while let Some(i) = rest.find("Sym { id: ") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 10..];
        let parsed = (|| {
            let c = tail.find(", off: ")?;
            let id: u32 = tail[..c].parse().ok()?;
            let t2 = &tail[c + 7..];
            let e = t2.find(" }")?;
            let off: i64 = t2[..e].parse().ok()?;
            Some((Sym { id, off }, c + 7 + e + 2))
        })();
        match parsed {
            Some((sym, n)) => {
                out.push_str("Sym(");
                out.push_str(&describe(u, sym));
                out.push(')');
                rest = &tail[n..];
            }
            None => {
                out.push_str("Sym { id: ");
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

fn reloc_sig_code() -> Option<&'static str> {
    static VALUE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    VALUE.get_or_init(|| crate::zone_alloc::kept_with(|| std::env::var("RELAX_RELOC_SIG_CODE").ok())).as_deref()
}

fn reloc_sig_verbose() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_RELOC_SIG_VERBOSE").is_some())
}

/// RELAX_RELOC_SIG=<file>: per compiled function, a hash of its machine code with the address
/// pool zeroed, its relocations by stable description and its pc map by file path. Two runs of
/// the same program (one with RELAX_PERTURB) must print the same lines: a difference is a
/// run-dependent value that reached code without a relocation.
pub fn reloc_sig(u: &Unit, name: impl FnOnce() -> String, code: &[u8], relocs: &[relax_backend::rir::RelocAt], pc_map: &[(u32, u64)]) {
    static F: std::sync::OnceLock<Option<Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    let m = match F.get_or_init(|| std::env::var("RELAX_RELOC_SIG").ok().and_then(|p| std::fs::File::create(p).ok()).map(Mutex::new)) {
        Some(m) => m,
        None => return,
    };
    let name = name();
    let mut c = code.to_vec();
    let mut rs: Vec<String> = Vec::new();
    for rl in relocs {
        let (off, r) = (&rl.at, &rl.target);
        let o = *off as usize;
        let w = match rl.kind {
            relax_backend::rir::RelocKind::Note => 0,
            relax_backend::rir::RelocKind::Pool64 => 8,
            relax_backend::rir::RelocKind::A64LdrUImm12X => 4,
            _ => 4,
        };
        if o + w <= c.len() {
            c[o..o + w].fill(0);
        }
        let d = match r {
            relax_backend::rir::Reloc::Sym(s) => describe(u, *s),
            relax_backend::rir::Reloc::Slot(id) => format!("slot:{}", stable_fn_name(u, *id)),
            relax_backend::rir::Reloc::Call(id) => format!("call:{}", stable_fn_name(u, *id)),
            relax_backend::rir::Reloc::Body(id) => format!("body:{}", stable_fn_name(u, *id)),
            relax_backend::rir::Reloc::Thunk(id) => format!("thunk:{}", stable_fn_name(u, *id)),
            other => format!("{:?}", other),
        };
        rs.push(format!("{}={}", off, d));
    }
    let mut h = crate::sip::Sip128::new();
    h.write(&c);
    for x in &rs {
        h.str(x);
    }
    // (the variable table, the inline stack entries and contexts are not code: left out)
    for (o, pos) in pc_map.iter().filter(|x| x.0 < relax_backend::dbgloc::PC_VARS) {
        h.u32(*o);
        h.str(u.prog.file_paths.get(relax_backend::rir::pos_file(*pos) as usize).map_or("", |p| p.as_str()));
        h.u32(*pos as u32);
    }
    use std::io::Write;
    if let Some(want) = reloc_sig_code() {
        if want == "*" || name.contains(want) {
            let hex: String = c.iter().map(|b| format!("{:02x}", b)).collect();
            // the pool as compiled (values), for debugging relocations
            let vals: Vec<String> = relocs.iter().filter(|rl| rl.kind != relax_backend::rir::RelocKind::Note).map(|rl| {
                let (o, r) = (&rl.at, &rl.target);
                let o = *o as usize;
                let v = if o + 8 <= code.len() { u64::from_le_bytes(code[o..o + 8].try_into().unwrap()) } else { 0 };
                format!("{}:{:?}={:#x}", o, r, v)
            }).collect();
            let _ = m.lock().unwrap_or_else(|e| e.into_inner()).write_all(format!("POOL\t{}\t{}\n", name, vals.join(" ")).as_bytes());
            let pcs: Vec<String> = pc_map.iter().filter(|x| x.0 < relax_backend::dbgloc::PC_VARS).map(|(o, p)| format!("{}:{}:{}", o, relax_backend::rir::pos_file(*p), *p as u32)).collect();
            let _ = m.lock().unwrap_or_else(|e| e.into_inner()).write_all(format!("CODE\t{}\t{}\t{}\n", name, hex, pcs.join(" ")).as_bytes());
        }
    }
    let line = if reloc_sig_verbose() {
        format!("{}\t{}\t{:032x}\t{}\n", name, code.len(), h.finish128(), rs.join(" "))
    } else {
        format!("{}\t{}\t{:032x}\n", name, code.len(), h.finish128())
    };
    let _ = m.lock().unwrap_or_else(|e| e.into_inner()).write_all(line.as_bytes());
}

/// RELAX_PERTURB=<n>: shifts the per-run numbering compiled code must not depend on (dummy
/// sites and symbols; the data / static areas start later). 0 when unset.
pub fn perturb(options: &crate::options::Options) -> u64 {
    options.perturb
}

/// A slot's name without slot numbers (a closure is named by its file, expression and its
/// parent's stable name, not the parent's slot id).
pub fn stable_fn_name(u: &Unit, id: u32) -> String {
    stable_fn_name_d(u, id, 0)
}

fn stable_fn_name_d(u: &Unit, id: u32, depth: u32) -> String {
    if id as usize >= u.fns.len() {
        return format!("?{}", id);
    }
    let f = &u.fns[id as usize];
    match f.key().clone() {
        crate::jit::FnKey::Inst(d, a) => {
            let mut s = u.prog.def_path(d);
            for t in a.iter() {
                s.push(',');
                s.push_str(&stable_ty(u, *t));
            }
            s
        }
        crate::jit::FnKey::Sandbox(b) => if b == u32::MAX { "sandbox:invalid".to_string() } else { format!("sandbox:{}", stable_fn_name_d(u, b, depth + 1)) },
        crate::jit::FnKey::Plain(b) => format!("plain:{}", stable_fn_name_d(u, b, depth + 1)),
        crate::jit::FnKey::Ctfe(b) => format!("ctfe:{}", stable_fn_name_d(u, b, depth + 1)),
        crate::jit::FnKey::Closure(file, e, p) => {
            let parent = if depth < 16 { stable_fn_name_d(u, p, depth + 1) } else { String::new() };
            format!("closure:{}:{}@{}", u.prog.file_paths.get(file as usize).map_or("", |x| x.as_str()), e, parent)
        }
        crate::jit::FnKey::Shim(ref shim) => crate::lower::shim_name(&u.prog, &u.tcx, shim),
        // a canonical drop plan by its structure (never its run-local index)
        crate::jit::FnKey::Glue(g, _) if crate::jit::is_drop_plan_glue(g) => format!("drop_plan:{:016x}", crate::lower::drop_plan::plan_digest(u, crate::jit::drop_plan_id(g))),
        crate::jit::FnKey::Glue(g, t) => format!("glue{}:{}", g, stable_ty(u, t)),
    }
}

/// The program's unit (for diagnostics that have no `&Unit` at hand; run.rs set_unit).
pub fn unit() -> Option<&'static Unit> {
    let up = UNIT_PTR.load(Ordering::Acquire);
    if up.is_null() {
        None
    } else {
        Some(unsafe { &*up })
    }
}

/// A type's printed name with a short stable hash (two types that print alike stay apart).
pub fn stable_ty(u: &Unit, t: TyId) -> String {
    let t = u.tcx.tys.erase_regions(t);
    format!("{}#{:08x}", crate::typeck::ty_to_string(false, &u.prog, &u.tcx, t), crate::stable::type_hash(&u.prog, &u.tcx, t) as u32)
}

/// The pointer offsets of the data object, promoted block or static at `start`, from what its
/// bytes are (its type, its relocations, its word table) -- never from what the words happen to
/// hold: a table of integers can hold a value that is an address in this run. None when the
/// object is not one, or its kind cannot tell (a union, a word table shorter than the object).
/// `image` is the value being relocated: an enum's active variant must come from
/// that image, not from the potentially mutated live object in the trace host.
pub(crate) fn pointer_offsets(u: &Unit, start: u64, image: &[u8]) -> Option<Vec<u32>> {
    let (len, kind) = image_kind(u, start)?;
    match kind {
        DataKind::Bytes => Some(Vec::new()),
        DataKind::Relocs(p) => Some(p.iter().map(|(o, _)| *o).collect()),
        DataKind::Words(w) => {
            let pw = u.ptr_bytes() as u64;
            ((w.len() as u64) >= len / pw).then(|| w.iter().enumerate().filter(|(_, x)| x.is_some()).map(|(i, _)| (i as u64 * pw) as u32).collect())
        }
        DataKind::Typed(t) => value_pointer_offsets(u, t, image),
    }
}

/// No fallback to plain bytes for storage with an unknown type.
pub(crate) fn image_kind(u: &Unit, start: u64) -> Option<(u64, DataKind)> {
    let described = {
        let d = u.syms.data.lock().unwrap_or_else(|e| e.into_inner());
        d.get_start(start).map(|i| {
            let o = &d.objs[i as usize];
            (o.len, o.kind.clone())
        })
    };
    Some(match described {
        Some(info) => info,
        None => {
            let promoted = u.syms.rw_starts.lock().unwrap_or_else(|e| e.into_inner()).get(&start).copied();
            let (len, ty) = match promoted {
                Some(info) => info,
                None => {
                    let (def, len) = u.syms.static_span_at(start)?;
                    (len, u.tcx.const_ty(&u.prog, def)?)
                }
            };
            (len, DataKind::Typed(ty))
        }
    })
}

/// The pointer offsets of a value of type `t` whose bytes are `image` (an enum's active variant
/// comes from them). None when the type cannot tell (a union) or `image` is too short.
pub(crate) fn value_pointer_offsets(u: &Unit, t: TyId, image: &[u8]) -> Option<Vec<u32>> {
    typed_offsets::<false>(u, t, image)
}

pub(crate) fn typed_offsets<const PORTABLE: bool>(u: &Unit, t: TyId, image: &[u8]) -> Option<Vec<u32>> {
    if u.layout_of(t).size as usize > image.len() { return None; }
    let mut words = Vec::new();
    walk::<PORTABLE>(u, t, image.as_ptr() as u64, 0, image.len() as u64, &mut words, 0, &mut Vec::new())?;
    Some(words.into_iter().map(|(o, _)| o).collect())
}

pub fn obj_pointer_words(u: &Unit, idx: u32) -> Option<Vec<(u32, Sym)>> {
    let (_, _, ptrs, opaque) = obj_ptrs(u, idx)?;
    if opaque {
        return None;
    }
    let mut out = Vec::with_capacity(ptrs.len());
    for (o, t) in ptrs.iter() {
        out.push((*o, (*t)?));
    }
    // Stable offset order also determines the first site of a shared child.
    out.sort_unstable_by_key(|word| word.0);
    Some(out)
}

/// The shape of a reference, independent of whether the identity comes from a
/// live symbol or the pool dictionary. Only runtime entries vary by name.
pub(crate) enum SymShape<'a> {
    Rt(&'a str), Data, Static, Foreign, Missing, StaticAddr, Site, Thunk, TierRec,
    Rw, Provided, ThreadLocal, Sandbox, Note, Made,
}

impl SymShape<'_> {
    pub(crate) fn class(self) -> SymClass {
        match self {
            Self::Rt("panic_site" | "panic_bounds" | "panic_impl" | "resume" | "land")
            | Self::Data | Self::Thunk | Self::Missing => SymClass::Near,
            Self::Static | Self::Rw => SymClass::Domain,
            Self::Site | Self::ThreadLocal | Self::Note => SymClass::Imm,
            Self::Rt(_) | Self::Foreign | Self::Provided | Self::StaticAddr
            | Self::TierRec | Self::Made | Self::Sandbox => SymClass::Far,
        }
    }
}

/// How a backend may encode the symbol in every run.
pub fn class_of(k: &SymKind) -> SymClass {
    match k {
        SymKind::Rt(n) => SymShape::Rt(n),
        SymKind::Data(_) => SymShape::Data,
        SymKind::Static(_) => SymShape::Static,
        SymKind::Foreign(_) => SymShape::Foreign,
        SymKind::Missing(_) => SymShape::Missing,
        SymKind::StaticAddr(_) => SymShape::StaticAddr,
        SymKind::Site(_) => SymShape::Site,
        SymKind::Thunk(_) => SymShape::Thunk,
        SymKind::TierRec(_) => SymShape::TierRec,
        SymKind::Rw(_) => SymShape::Rw,
        SymKind::Provided(_) => SymShape::Provided,
        SymKind::ThreadLocal(_) => SymShape::ThreadLocal,
        SymKind::SbThunk(_) | SymKind::SbPlace(_) | SymKind::SbTls(_) | SymKind::SbTable | SymKind::SbHost(_) => SymShape::Sandbox,
        SymKind::Note(_) => SymShape::Note,
        SymKind::Made(_) => SymShape::Made,
    }.class()
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&UNIT_PTR, AtomicPtr::new(std::ptr::null_mut()));
}

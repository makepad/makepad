//! Target-independent register allocation for RIR: liveness, hull live intervals,
//! linear scan with copy hints, call-crossing handling, and a parallel-move
//! sequentializer. Backends (x64, arm64) pass a `RegConfig` and map `Loc`s to
//! their own registers.
//!
//! Positions: block b's instruction i uses its operands at `block_start[b] + 2i + 1`
//! and defines its result at `+ 2i + 2`; the terminator uses at `block_end[b] - 1`.

use crate::analysis::{DomTree, PredGraph};
use crate::bitset_simd::*;
use crate::rir::*;
use relax_base::fxhash::{HashMap as FxHashMap, HashSet as FxHashSet};
use relax_base::zone_alloc::pass_checkpoint;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

pub struct RegConfig {
    /// allocatable caller-saved integer registers (clobbered by calls)
    pub int_caller: Vec<u8>,
    /// allocatable callee-saved integer registers (saved once in the prologue)
    pub int_callee: Vec<u8>,
    /// Integer argument and result registers in ABI order, for soft placement preferences.
    pub abi_arg_int: &'static [u8],
    pub abi_ret_int: &'static [u8],
    pub flt_caller: Vec<u8>,
    pub flt_callee: Vec<u8>,
    /// indexed accesses ([base + idx << k + disp]) take a stack-slot base for free (x64 [rbp + ..]);
    /// without it (arm64) a slot address used by indexed accesses competes for a register
    pub slot_index_free: bool,
    /// registers an instruction overwrites while it runs (backend scratch use, e.g. x64 rcx for
    /// variable shifts): bit r = int register r, bit 32 + x = float register x. No value live at
    /// such an instruction (operands, result, or live across) is placed in them.
    pub clobbers: Option<fn(&relax_session::Options, &Func, &Inst) -> u64>,
    /// `Env::sym_class` (0: none): an address of a domain symbol is a thread-local block read
    /// and an add, not a constant, so it is never rematerialised
    pub sym_class: u64,
    /// which recomputed constants a store writes straight from the instruction (x64: imm32,
    /// sign-extended for 8 bytes; arm64: 0 from xzr): such stores need no register for them
    pub store_imm: fn(i64) -> bool,
    /// scalar float constants are recomputed at their uses instead of spilled (Remat::FConst)
    pub fconst_remat: bool,
    /// instructions that recompute a value at a use (Alloc::remat): arm64 builds a 64-bit
    /// constant in up to four (movz / movk). A recomputation dearer than a reload ranks with the
    /// instructions it costs, crosses calls in a register, and spills when no register is left
    pub remat_cost: fn(&Remat) -> u8,
    /// spill windows for float / vector values too (the emitter reads Alloc::windows in its float
    /// operand path and loads / recomputes them at a window's start: arm64)
    pub float_windows: bool,
    /// whether the emitter may emit instruction k of a block together with the next one, at the
    /// next one's position (arm64 shifted operands / madd / rev + shift, x64 compares into a cmov,
    /// folded loads, test / bt into the branch): its operands are then read there and its one
    /// result is never written. `uses[v]`: v's reads. The emitter asks it before every such
    /// deferral, so it holds for each one (dead_spill_stores keeps the stores those reads need)
    pub defers: fn(&OpPool, BlockRef<'_>, usize, &[u32]) -> bool,
    /// the emitter moves two registers to or from adjacent 8-byte cells in one instruction
    /// (arm64 stp / ldp): registers saved around the same calls get neighbouring cells
    pub pair_cells: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Loc {
    Reg(u8),
    Flt(u8),
    /// spill slot: byte offset into the spill area (multiple of 8)
    Stack(i32),
    None,
}

/// Set by drivers that compare builds (RELAX_CODE_SIG): backends then report `alloc_sig`.
pub static SIG_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Hash of an allocation (every vreg's location, frame, saves): address-independent, so
/// back-end refactors can check equal output between builds.
pub fn alloc_sig(al: &Alloc) -> u64 {
    if !SIG_ON.load(std::sync::atomic::Ordering::Relaxed) {
        return 0;
    }
    allocation_signature(al)
}

fn allocation_signature(al: &Alloc) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut mix = |x: u64| h = (h ^ x).wrapping_mul(0x100_0000_01b3);
    for l in &al.loc {
        match *l {
            Loc::Reg(r) => mix(1 << 8 | r as u64),
            Loc::Flt(r) => mix(2 << 8 | r as u64),
            Loc::Stack(o) => mix(3 << 40 | o as u32 as u64),
            Loc::None => mix(4),
        }
    }
    mix(al.spill_bytes as u64);
    for (p, v) in al.saves.iter() {
        mix(p as u64);
        for (r, o) in v {
            mix(r.0 as u64);
            mix(*o as u32 as u64);
        }
    }
    for (p, v) in al.entry_saves.iter() {
        mix(p as u64 | 1 << 40);
        for (r, o) in v {
            mix(r.0 as u64);
            mix(*o as u32 as u64);
        }
    }
    h
}

#[derive(Clone)]
pub struct Alloc {
    pub loc: Vec<Loc>,
    pub used_callee_int: Vec<u8>,
    pub used_callee_flt: Vec<u8>,
    /// bytes of spill + save area (8 per slot)
    pub spill_bytes: u32,
    pub block_start: Vec<u32>,
    pub block_end: Vec<u32>,
    /// call position -> values in caller-saved registers that live across it, with
    /// their save slot offset
    pub saves: PosLists<(VReg, i32)>,
    pub start: Vec<u32>,
    pub end: Vec<u32>,
    /// number of uses per vreg
    pub uses: Vec<u32>,
    /// vregs without a location whose value the backend recomputes at each use: their single
    /// definition (Iconst / SlotAddr / Addr / FnAddr), which the backend then does not emit. A
    /// stack-slot address used only as a load/store base never takes a register; the others get
    /// one when one is free and are recomputed instead of spilled.
    pub remat: Vec<Remat>,
    /// spilled values held in a free register over a run of their uses in one block (no def in
    /// between, no call): (vreg, first use position, last use position, register). The backend
    /// loads the register before the first use; uses in the run read it; the slot stays the
    /// value's home (paths that read the slot directly remain right).
    pub windows: Vec<(u32, u32, u32, u8)>,
    /// windows entered with the value already in the register (region windows whose block's
    /// predecessors all hold it there): uses read the register, nothing is loaded
    pub chained: Vec<(u32, u32, u32, u8)>,
    /// (call position, vreg) saves whose slot already holds the value (saved at an earlier call
    /// on every path, not redefined since): no store
    pub save_skip: PosVregSet,
    /// (call position, vreg) restores nobody reads (the value is not used before the next call
    /// whose save skips its store, or before it dies): no load
    pub restore_skip: PosVregSet,
    /// (instruction position, vreg) definitions of a spilled value whose store home nobody reads
    /// (dead_spill_stores): the result only goes to the region window's register
    pub store_skip: PosVregSet,
    /// position -> (vreg, register) stores of a region's register into the value's home: at a
    /// block's start (block_start) before anything else -- every predecessor holds the value in
    /// that register -- or at a region block's terminator (block_end - 1) before its jump. The
    /// value's definitions in the region skip their store (store_skip): it goes home on the way
    /// out, where the slot is read after the region (dead_spill_stores). Such a block is never
    /// skipped
    pub exit_stores: PosLists<(u32, u8)>,
    /// loop preheader (the one block a loop is entered from) terminator position (block_end - 1)
    /// -> values stored there from their register into their save slot, so that the saves around the calls in the loop find the slot
    /// clean (redundant_saves)
    pub entry_saves: PosLists<(VReg, i32)>,
    /// (use position, spilled vreg) -> register of a live copy in that value's bank.
    pub copy_reg: PosVregRegs,
}

/// Sorted `(position, vreg)` pairs, one `position << 32 | vreg` key each (Alloc::save_skip,
/// restore_skip, store_skip): built once by the allocator, then only searched -- nothing hashed,
/// one order on every run.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct PosVregSet(Vec<u64>);

impl PosVregSet {
    #[inline(always)]
    fn key(p: u32, v: u32) -> u64 {
        (p as u64) << 32 | v as u64
    }

    /// The set of keys given in any order (repeats dropped).
    fn from_keys(mut keys: Vec<u64>) -> PosVregSet {
        keys.sort_unstable();
        keys.dedup();
        PosVregSet(keys)
    }

    #[inline]
    pub fn contains(&self, &(p, v): &(u32, u32)) -> bool {
        !self.0.is_empty() && self.0.binary_search(&Self::key(p, v)).is_ok()
    }

    /// Adds `(p, v)`; false when it was there already.
    pub fn insert(&mut self, (p, v): (u32, u32)) -> bool {
        let k = Self::key(p, v);
        match self.0.binary_search(&k) {
            Ok(_) => false,
            Err(i) => {
                self.0.insert(i, k);
                true
            }
        }
    }

    /// The pairs in (position, vreg) order.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.0.iter().map(|&k| ((k >> 32) as u32, k as u32))
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

impl std::fmt::Debug for PosVregSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

/// Registers keyed by `(position, vreg)`, flat (Alloc::copy_reg): `PosVregSet`'s keys, each with
/// its register. Empty for most functions, so a lookup tests that first.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct PosVregRegs(Vec<(u64, u8)>);

impl PosVregRegs {
    /// From entries in any order; a repeated pair has one register.
    fn from_entries(mut e: Vec<(u64, u8)>) -> PosVregRegs {
        e.sort_unstable();
        e.dedup();
        debug_assert!(e.windows(2).all(|w| w[0].0 != w[1].0));
        PosVregRegs(e)
    }

    #[inline]
    pub fn get(&self, &(p, v): &(u32, u32)) -> Option<u8> {
        if self.0.is_empty() {
            return None;
        }
        let k = PosVregSet::key(p, v);
        self.0.binary_search_by_key(&k, |e| e.0).ok().map(|i| self.0[i].1)
    }

    #[inline]
    pub fn contains_key(&self, k: &(u32, u32)) -> bool {
        self.get(k).is_some()
    }

    /// The entries in (position, vreg) order.
    pub fn iter(&self) -> impl Iterator<Item = ((u32, u32), u8)> + '_ {
        self.0.iter().map(|&(k, r)| (((k >> 32) as u32, k as u32), r))
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for PosVregRegs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

/// Lists keyed by position (or vreg), flat (Alloc::saves, exit_stores, entry_saves, window_maps): the positions ascending, list k is
/// `items[ends[k - 1]..ends[k]]` in the order it was built. One buffer for every list, searched
/// by position -- nothing hashed, no list allocated on its own.
#[derive(Clone, PartialEq)]
pub struct PosLists<T> {
    pos: Vec<u32>,
    ends: Vec<u32>,
    items: Vec<T>,
}

impl<T> Default for PosLists<T> {
    fn default() -> Self {
        PosLists { pos: Vec::new(), ends: Vec::new(), items: Vec::new() }
    }
}

/// One list of a `PosLists` (a slice: `iter`, indexing, `as_slice`).
#[derive(Clone, Copy)]
pub struct Run<'a, T>(&'a [T]);

impl<'a, T> Run<'a, T> {
    #[inline]
    pub fn as_slice(self) -> &'a [T] {
        self.0
    }

    /// The items, borrowed from the lists (not from this handle).
    #[inline]
    pub fn iter(self) -> std::slice::Iter<'a, T> {
        self.0.iter()
    }
}

impl<'a, T> std::ops::Deref for Run<'a, T> {
    type Target = [T];
    #[inline]
    fn deref(&self) -> &[T] {
        self.0
    }
}

impl<'a, T> IntoIterator for Run<'a, T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<'a, T: std::fmt::Debug> std::fmt::Debug for Run<'a, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl<T: Copy> PosLists<T> {
    /// From `(position, item)` entries in build order: each position's list keeps that order.
    fn from_entries(mut e: impl AsMut<[(u32, T)]>) -> PosLists<T> {
        let e = e.as_mut();
        if e.is_empty() {
            return PosLists::default();
        }
        // stable: a position's items stay in the order they were pushed
        e.sort_by_key(|x| x.0);
        let n = 1 + e.windows(2).filter(|w| w[0].0 != w[1].0).count();
        let mut l = PosLists { pos: Vec::with_capacity(n), ends: Vec::with_capacity(n), items: Vec::with_capacity(e.len()) };
        for &(p, x) in &*e {
            if l.pos.last() != Some(&p) {
                if !l.pos.is_empty() {
                    l.ends.push(l.items.len() as u32);
                }
                l.pos.push(p);
            }
            l.items.push(x);
        }
        l.ends.push(l.items.len() as u32);
        l
    }
}

impl<T> PosLists<T> {
    #[inline]
    fn find(&self, p: u32) -> Option<usize> {
        if self.pos.is_empty() {
            return None;
        }
        self.pos.binary_search(&p).ok()
    }

    #[inline]
    fn run(&self, k: usize) -> std::ops::Range<usize> {
        (if k == 0 { 0 } else { self.ends[k - 1] as usize })..self.ends[k] as usize
    }

    /// The list at position `p`.
    #[inline]
    pub fn get(&self, p: &u32) -> Option<Run<'_, T>> {
        self.find(*p).map(|k| Run(&self.items[self.run(k)]))
    }

    /// Indices (for `item`) of the list at position `p` (empty: none): read while the caller
    /// mutates something else.
    #[inline]
    pub fn span(&self, p: u32) -> std::ops::Range<usize> {
        self.find(p).map_or(0..0, |k| self.run(k))
    }

    #[inline]
    pub fn item(&self, i: usize) -> &T {
        &self.items[i]
    }

    #[inline]
    pub fn contains_key(&self, p: &u32) -> bool {
        self.find(*p).is_some()
    }

    /// Sets the list at position `p` (replacing one there).
    pub fn insert(&mut self, p: u32, list: impl IntoIterator<Item = T>) {
        let new: Vec<T> = list.into_iter().collect();
        let k = self.pos.partition_point(|&q| q < p);
        let r = if self.pos.get(k) == Some(&p) { self.run(k) } else { let e = if k == 0 { 0 } else { self.ends[k - 1] as usize }; e..e };
        let (grow, at) = (new.len() as i64 - r.len() as i64, r.start);
        self.items.splice(r, new);
        if self.pos.get(k) != Some(&p) {
            self.pos.insert(k, p);
            self.ends.insert(k, at as u32);
        }
        for e in &mut self.ends[k..] {
            *e = (*e as i64 + grow) as u32;
        }
    }

    /// The lists in position order.
    pub fn iter(&self) -> impl Iterator<Item = (u32, Run<'_, T>)> + '_ {
        (0..self.pos.len()).map(|k| (self.pos[k], Run(&self.items[self.run(k)])))
    }

    /// The positions, ascending.
    pub fn keys(&self) -> impl Iterator<Item = &u32> + '_ {
        self.pos.iter()
    }

    /// Every list's items, to change in place (their positions stay).
    fn values_flat_mut(&mut self) -> &mut [T] {
        &mut self.items
    }

    /// Every item of every list, in position order.
    pub fn values_flat(&self) -> &[T] {
        &self.items
    }

    /// The number of positions with a list.
    #[inline]
    pub fn len(&self) -> usize {
        self.pos.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.pos.is_empty()
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for PosLists<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

/// A value the backend recomputes at each use instead of keeping it (see Alloc::remat).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Remat {
    No,
    Const(i64),
    /// the address of stack slot n
    Slot(u32),
    /// a vector constant: every lane `bits` (`Inst::VConst`, any vector class): one movi / literal load
    /// at a use beats a spill store at the definition and a reload at each use
    VConst(u32),
    /// a scalar float constant (`Inst::Fconst`: bits, f64?) where the target loads one in a single
    /// instruction at a use (`RegConfig::fconst_remat`; arm64: fmov #imm or a literal load)
    FConst(u64, bool),
    /// a symbol's value (relocated: loaded from the address pool)
    Addr(Sym),
    /// a function's table thunk
    FnAddr(u32),
    /// base + k: an address derived from a value that is never redefined and is live wherever
    /// this one is (e.g. `&self.table` from `self`); folds into the displacement of the
    /// accesses based on it. Never a call argument or returned value (an argument move may
    /// already have overwritten the base's register).
    Offset(VReg, i32),
}

impl Remat {
    #[inline]
    pub fn is_some(&self) -> bool {
        *self != Remat::No
    }
}

impl Alloc {
    /// Index spill windows for emission: per vreg its windows (first use, last use, register),
    /// and per position the windows loaded there (vreg, register). A chained window already
    /// holds its value on entry.
    pub(crate) fn window_maps(&self) -> (PosLists<(u32, u32, u8)>, PosLists<(u32, u8)>) {
        if self.windows.is_empty() && self.chained.is_empty() {
            return Default::default();
        }
        let mut win = Vec::with_capacity(self.windows.len() + self.chained.len());
        let mut starts = Vec::with_capacity(self.windows.len());
        for &(v, start, end, reg) in &self.windows {
            win.push((v, (start, end, reg)));
            starts.push((start, (v, reg)));
        }
        for &(v, start, end, reg) in &self.chained {
            win.push((v, (start, end, reg)));
        }
        (PosLists::from_entries(win), PosLists::from_entries(starts))
    }

    #[inline]
    pub fn inst_pos(&self, b: usize, i: usize) -> u32 {
        self.block_start[b] + 2 * i as u32 + 1
    }
}

/// Scratch buffers kept per thread between functions (RaScratch, the emitters' EmitScratch):
/// past this many bytes a buffer (one giant function's) shrinks back to SCRATCH_SHRINK_BYTES
/// when it is handed back, so one function never pins tens of MB on a thread.
pub(crate) const MAX_RETAIN_BYTES: usize = 4 << 20;
const SCRATCH_SHRINK_BYTES: usize = 64 << 10;

/// A kept scratch buffer made ready for a function: empty, with at least `min` capacity on the
/// program's heap (the kept phase). Growth in the compiler phase then stays on that heap
/// (zone_alloc never moves a heap block into an arena): nothing a thread keeps between
/// functions pins a compiler or job arena chunk.
#[inline]
pub(crate) fn scratch_ready<T>(v: &mut Vec<T>, min: usize) {
    v.clear();
    if v.capacity() < min {
        relax_base::zone_alloc::kept_with(|| v.reserve_exact(min));
    }
}

/// A scratch buffer handed back to its thread: emptied, and kept only when it lives on the
/// program's heap -- one an arena holds (a buffer replaced by one built in the compiler phase,
/// or cloned there) or a program domain does (the same in the run phase: the domain's end takes
/// its heap, the thread goes on) is dropped -- shrunk when it grew past MAX_RETAIN_BYTES.
pub(crate) fn scratch_keep<T>(v: &mut Vec<T>) {
    v.clear();
    if v.capacity() == 0 {
        return;
    }
    let p = v.as_ptr() as *const u8;
    use relax_base::zone_alloc as z;
    if z::compiler_owns(p) || z::burst_owns(p) || z::slots_owns(p) || z::domain_owns(p) {
        *v = Vec::new();
        return;
    }
    let size = std::mem::size_of::<T>().max(1);
    if v.capacity() * size > MAX_RETAIN_BYTES {
        z::kept_with(|| v.shrink_to(SCRATCH_SHRINK_BYTES / size));
    }
}

/// One of a thread's two kinds of kept emission buffers, and the bytes they hold.
#[derive(Default)]
pub(crate) struct KeptBuffers<T: Default> {
    buffers: std::cell::Cell<T>,
    bytes: std::cell::Cell<usize>,
}

impl<T: Default> KeptBuffers<T> {
    pub(crate) fn take(&self) -> T {
        self.bytes.set(0);
        self.buffers.take()
    }

    /// `buffers`, which hold `bytes`, back to the thread. With what it keeps of the `other` kind
    /// they stay within MAX_RETAIN_BYTES: past that the bigger of the two goes.
    pub(crate) fn give<U: Default>(&self, buffers: T, bytes: usize, other: &KeptBuffers<U>) {
        let beside = other.bytes.get();
        if bytes + beside > MAX_RETAIN_BYTES {
            if bytes >= beside { return; }
            drop(other.take());
        }
        self.bytes.set(bytes);
        self.buffers.set(buffers);
    }

    #[cfg(test)]
    pub(crate) fn look<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        let buffers = self.buffers.take();
        let r = f(&buffers);
        self.buffers.set(buffers);
        r
    }
}

/// The allocator's per-function temporaries, kept per thread between functions (capacity only):
/// the baseline allocator's (most functions are small and take it) and the operand table,
/// reachability and call lists of `place_vregs` / `finalize_alloc`. Taken empty, handed back
/// through scratch_keep; a settle rebuild retires them (memo_local).
#[derive(Default)]
struct RaScratch {
    ops: Vec<u32>,
    defs: Vec<u32>,
    ent: Vec<(u32, u32)>,
    first: Vec<u32>,
    reach: Vec<bool>,
    work: Vec<u32>,
    state: Vec<u8>,
    post: Vec<u32>,
    stack: Vec<(u32, u32)>,
    hint: Vec<u32>,
    fma_alt: Vec<(u32, u32, u32)>,
    refs: Vec<u32>,
    call_pos: Vec<u32>,
    call_res: Vec<(u32, u32)>,
    call_entries: Vec<u32>,
    order: Vec<u64>,
    cands: Vec<u8>,
    // build_ranges: a block's live-out words, the parameters written at entry, the open ranges
    live_out: Vec<u64>,
    arriving: Vec<u32>,
    open: Vec<(u32, u32)>,
    // call saves (position, (value, slot)) in build order, before they are grouped by call
    saves: Vec<(u32, (VReg, i32))>,
    // spill windows: the open runs (WinRuns), and the closed ones per kind
    win_at: Vec<u32>,
    win_open: Vec<WinRun>,
    win_done: [Vec<WinRun>; 3],
    // register occupancy: two of each form, as a split holds two placements at once
    occ_small: [Option<Box<[u64]>>; 2],
    occ_large: [Option<Box<LargeOcc>>; 2],
    place: Option<Box<PlaceScratch>>,
    split: Option<Box<SplitScratch>>,
    // placement_cost: the values in each slot
    slot_users: Vec<u32>,
    walk: Option<Box<WalkScratch>>,
}

/// Temporaries dead before `place_vregs` returns, shared by all of a function's placements
/// (`finalize_alloc`'s slot packing uses the range lists again).
#[derive(Default)]
struct PlaceScratch {
    refs: Vec<VregRefs>,
    call_w: Vec<f32>,
    abi_pref: Vec<u8>,
    // affinities: the edges in source order, then the lists
    edges: Vec<(u32, u32, f32)>,
    aff: Aff,
    remat: RematScratch,
    ok: Vec<bool>,
    // coalescing
    parent: Vec<u32>,
    merged_ix: Vec<u32>,
    merged: RangeLists,
    pairs: Vec<(f32, u32, u32)>,
    next: Vec<u32>,
    // per unit root, whether the unit holds a value or piece of a split family; per family root,
    // the last pair it was found in the first unit of
    kin: Vec<bool>,
    kin_at: Vec<u32>,
    mem_off: Vec<u32>,
    mem_v: Vec<u32>,
    // the placement order, and a dissolved unit's parts
    order: Vec<(f32, u32, u32)>,
    pending_parts: Vec<u32>,
    parts: Vec<u32>,
    // slot packing: the occupancy of the slots given out
    placed: RangeLists,
}

/// `remat_from_refs`' temporaries; `base_only` is out while its result is in use.
#[derive(Default)]
struct RematScratch {
    base_only: Vec<bool>,
    nonbase: Vec<bool>,
    argret: Vec<bool>,
    kdefs: Vec<u32>,
    movs: Vec<(u32, u32)>,
    offsets: Vec<(u32, u32)>,
    copy_of: Vec<u32>,
    round: Vec<u32>,
    term_regs: Vec<VReg>,
}

/// `loop_walk_in`'s temporaries; the latches are a result.
#[derive(Default)]
struct WalkScratch {
    visit: Vec<Visit>,
    latches: Vec<(u32, u32)>,
    edges: Vec<(u32, u32)>,
    stack: Vec<Frame>,
    work: Vec<u32>,
}

/// `split_loops`' temporaries.
#[derive(Default)]
struct SplitScratch {
    paths: LoopPaths,
    /// per spilled value, the references one iteration is expected to make
    refs_in: Vec<f32>,
    /// per value, its references' weight in the whole function (empty: not needed yet)
    weight: Vec<f32>,
    /// values passed through the loop in a register
    cands: Vec<u32>,
    /// `refs_in` of the loop's split slot values: integer ones, then those in float registers
    gains: [Vec<f32>; 2],
}

/// scratch_keep, and the bytes `v` still holds
pub(crate) fn scratch_bytes<T>(v: &mut Vec<T>) -> usize {
    scratch_keep(v);
    v.capacity() * std::mem::size_of::<T>()
}

impl PlaceScratch {
    /// Empties every buffer (scratch_keep); returns what they hold together. Most grow with the
    /// vregs, so the limit counts for all of them.
    fn keep(&mut self) -> usize {
        let PlaceScratch { refs, call_w, abi_pref, edges, aff, remat, ok, parent, merged_ix, merged, pairs, next, kin, kin_at, mem_off, mem_v, order, pending_parts, parts, placed } = self;
        let RematScratch { base_only, nonbase, argret, kdefs, movs, offsets, copy_of, round, term_regs } = remat;
        scratch_bytes(refs) + scratch_bytes(call_w) + scratch_bytes(abi_pref) + scratch_bytes(edges) + scratch_bytes(&mut aff.e) + scratch_bytes(&mut aff.off)
            + scratch_bytes(base_only) + scratch_bytes(nonbase) + scratch_bytes(argret) + scratch_bytes(kdefs) + scratch_bytes(movs) + scratch_bytes(offsets)
            + scratch_bytes(copy_of) + scratch_bytes(round) + scratch_bytes(term_regs) + scratch_bytes(ok) + scratch_bytes(parent) + scratch_bytes(merged_ix)
            + merged.keep() + scratch_bytes(pairs) + scratch_bytes(next) + scratch_bytes(kin) + scratch_bytes(kin_at) + scratch_bytes(mem_off) + scratch_bytes(mem_v) + scratch_bytes(order)
            + scratch_bytes(pending_parts) + scratch_bytes(parts) + placed.keep()
    }
}

impl WalkScratch {
    fn keep(&mut self) -> usize {
        let WalkScratch { visit, latches, edges, stack, work } = self;
        scratch_bytes(visit) + scratch_bytes(latches) + scratch_bytes(edges) + scratch_bytes(stack) + scratch_bytes(work)
    }
}

impl SplitScratch {
    fn keep(&mut self) -> usize {
        let SplitScratch { paths: LoopPaths { share, post, order, stack }, refs_in, weight, cands, gains: [int, flt] } = self;
        scratch_bytes(share) + scratch_bytes(post) + scratch_bytes(order) + scratch_bytes(stack) + scratch_bytes(refs_in)
            + scratch_bytes(weight) + scratch_bytes(cands) + scratch_bytes(int) + scratch_bytes(flt)
    }
}

relax_session::memo_local! {
    static RA_SCRATCH: std::cell::Cell<RaScratch>;
}

/// `f` on this thread's RaScratch (taken out for the call: a nested use finds an empty one)
fn ra_scratch<R>(f: impl FnOnce(&mut RaScratch) -> R) -> R {
    let mut s = RA_SCRATCH.try_with(|c| c.take()).unwrap_or_default();
    let r = f(&mut s);
    let _ = RA_SCRATCH.try_with(|c| c.set(s));
    r
}

/// The kept struct of a slot, on the program's heap
fn kept_box<T: Default>(slot: &mut Option<Box<T>>) -> &mut T {
    slot.get_or_insert_with(|| relax_base::zone_alloc::kept_with(Box::default))
}

/// Empties the slot's buffers (`keep`), and the slot when they hold over MAX_RETAIN_BYTES together
fn trim_slot<T>(slot: &mut Option<Box<T>>, keep: impl FnOnce(&mut T) -> usize) {
    if slot.as_mut().is_some_and(|b| keep(b) > MAX_RETAIN_BYTES) { *slot = None; }
}

/// This thread's PlaceScratch, taken out until `give_place_scratch`. An unwind drops it.
fn place_scratch() -> Box<PlaceScratch> {
    ra_scratch(|s| s.place.take()).unwrap_or_else(|| relax_base::zone_alloc::kept_with(Box::default))
}

fn give_place_scratch(mut p: Box<PlaceScratch>) {
    if p.keep() <= MAX_RETAIN_BYTES {
        ra_scratch(|s| s.place = Some(p));
    }
}

/// `v` as `n` times `value` (scratch_ready)
#[inline]
fn scratch_fill<T: Clone>(v: &mut Vec<T>, n: usize, value: T) {
    scratch_ready(v, n);
    v.resize(n, value);
}

/// A kept buffer out of its scratch slot, empty, room for `min` (scratch_ready)
#[inline]
fn scratch_out<T>(slot: &mut Vec<T>, min: usize) -> Vec<T> {
    let mut v = std::mem::take(slot);
    scratch_ready(&mut v, min);
    v
}

/// A buffer back into its scratch slot (scratch_keep); the bigger one stays
#[inline]
fn scratch_in<T>(slot: &mut Vec<T>, mut v: Vec<T>) {
    scratch_keep(&mut v);
    if v.capacity() > slot.capacity() {
        *slot = v;
    }
}

fn bit_set(s: &mut [u64], i: u32) {
    s[(i >> 6) as usize] |= 1 << (i & 63);
}
fn bit_get(s: &[u64], i: u32) -> bool {
    s[(i >> 6) as usize] & (1 << (i & 63)) != 0
}

/// Uses and defs of one instruction.
#[inline]
pub fn uses_defs(ops: &OpPool, i: &Inst, uses: &mut Vec<VReg>, defs: &mut Vec<VReg>) {
    uses.clear();
    defs.clear();
    i.for_uses_defs(ops, |u| uses.push(u), |d| defs.push(d));
}

/// The instruction's used vregs in uses_defs order, without a buffer.
#[inline(always)]
pub fn for_uses(ops: &OpPool, i: &Inst, uses: impl FnMut(VReg)) {
    i.for_uses(ops, uses);
}

/// The instruction's defined vregs in uses_defs order, without a buffer.
#[inline(always)]
pub fn for_defs(ops: &OpPool, i: &Inst, defs: impl FnMut(VReg)) {
    i.for_defs(ops, defs);
}

/// The registers a terminator reads, in operand order. One that reads nothing costs no call.
#[inline]
pub fn term_uses(ops: &OpPool, t: &Term, uses: &mut Vec<VReg>) {
    uses.clear();
    match *t {
        Term::Jump(_) | Term::Invoke(..) | Term::Unreachable | Term::Resume => {}
        _ => term_reads(ops, t, uses),
    }
}

fn term_reads(ops: &OpPool, t: &Term, uses: &mut Vec<VReg>) {
    t.for_uses(ops, |u| uses.push(u));
}

/// `reachable` into `r` (cleared), with `stack` as its work list
pub(crate) fn reachable_into(f: &Func, r: &mut Vec<bool>, stack: &mut Vec<u32>) {
    r.clear();
    r.resize(f.blocks.len(), false);
    stack.clear();
    r[0] = true;
    // One sweep in layout order walks all but the targets of backward edges found after their
    // turn: those, and what only they reach, are left to the work list.
    let blocks = f.blocks.headers();
    for (bi, b) in blocks.iter().enumerate() {
        if !r[bi] { continue; }
        b.term.for_succs(&f.ops, |t| {
            if !std::mem::replace(&mut r[t as usize], true) && (t as usize) < bi { stack.push(t); }
        });
    }
    while let Some(b) = stack.pop() {
        blocks[b as usize].term.for_succs(&f.ops, |t| {
            if !std::mem::replace(&mut r[t as usize], true) { stack.push(t); }
        });
    }
}

/// Blocks reachable from the entry.
pub fn reachable(f: &Func) -> Vec<bool> {
    let mut r = Vec::new();
    reachable_into(f, &mut r, &mut Vec::new());
    r
}

/// The reachable instructions' operands, decoded once for all of the allocator's walks:
/// per reachable block (in order) one entry per instruction, then one for the terminator.
#[derive(Default)]
struct OpTab {
    ops: Vec<u32>,
    defs: Vec<u32>,
    /// Offsets in ops and defs, with one trailing end entry.
    ent: Vec<(u32, u32)>,
    /// per block: its first entry (u32::MAX: unreachable)
    first: Vec<u32>,
    // Gate whole-function analyses while decoding the instruction kinds.
    slot_addr: bool,
    offset: bool,
    copies: bool,
    asm: bool,
}

impl OpTab {
    fn new(f: &Func, reach: &[bool]) -> OpTab {
        let n: usize = f.blocks.iter().zip(reach).filter(|(_, r)| **r).map(|(b, _)| b.insts.len() + 1).sum();
        let mut t = OpTab { ops: Vec::with_capacity(n * 2), defs: Vec::with_capacity(n), ent: Vec::with_capacity(n + 1), first: Vec::with_capacity(f.blocks.len()), ..Default::default() };
        t.fill(f, reach);
        t
    }

    /// Build into the thread's kept buffers (RaScratch).
    fn kept(f: &Func, reach: &[bool], s: &mut RaScratch) -> OpTab {
        let n: usize = f.blocks.iter().zip(reach).filter(|(_, r)| **r).map(|(b, _)| b.insts.len() + 1).sum();
        let mut t = OpTab { ops: scratch_out(&mut s.ops, n * 2), defs: scratch_out(&mut s.defs, n), ent: scratch_out(&mut s.ent, n + 1), first: scratch_out(&mut s.first, f.blocks.len()), ..Default::default() };
        t.fill(f, reach);
        t
    }

    fn fill(&mut self, f: &Func, reach: &[bool]) {
        self.first.resize(f.blocks.len(), u32::MAX);
        self.ent.push((0, 0));
        for (bi, b) in f.blocks.iter().enumerate() {
            if reach[bi] {
                self.update_block(&f.ops, bi, b);
            } else {
                // Callee writes include unreachable assembly, too.
                self.asm |= b.insts.iter().any(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Asm(_), .. })));
            }
        }
    }

    /// The table's buffers back to the thread's RaScratch
    fn give(self, s: &mut RaScratch) {
        scratch_in(&mut s.ops, self.ops);
        scratch_in(&mut s.defs, self.defs);
        scratch_in(&mut s.ent, self.ent);
        scratch_in(&mut s.first, self.first);
    }

    fn update_block(&mut self, ops: &OpPool, bi: usize, b: BlockRef<'_>) {
        self.first[bi] = (self.ent.len() - 1) as u32;
        for i in b.insts {
            i.for_uses_defs(ops, |u| self.ops.push(u.0), |d| self.defs.push(d.0));
            match i {
                Inst::SlotAddr(..) => self.slot_addr = true,
                Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, ..) => self.offset = true,
                Inst::Mov(..) | Inst::Conv(Conv::IntToInt(_), ..) => self.copies = true,
                _ if let Some(CallRef { callee: Callee::Asm(_), .. }) = ops.as_call(i) => self.asm = true,
                _ => {}
            }
            self.ent.push((self.ops.len() as u32, self.defs.len() as u32));
        }
        b.term.for_uses(ops, |u| self.ops.push(u.0));
        self.ent.push((self.ops.len() as u32, self.defs.len() as u32));
    }
    #[inline]
    fn uses(&self, k: usize) -> &[u32] {
        &self.ops[self.ent[k].0 as usize..self.ent[k + 1].0 as usize]
    }
    #[inline]
    fn defs(&self, k: usize) -> &[u32] {
        &self.defs[self.ent[k].1 as usize..self.ent[k + 1].1 as usize]
    }
    #[inline]
    fn block_defs(&self, bi: usize, n: usize) -> &[u32] {
        let first = self.first[bi] as usize;
        &self.defs[self.ent[first].1 as usize..self.ent[first + n].1 as usize]
    }
}

/// Every vreg's live ranges, flat: vreg v's sorted, merged ranges (inclusive position
/// pairs) are `r[off[v]..off[v + 1]]`. A parameter that is dead at entry and defined later has
/// the range (0, 0) first: the prologue writes its location there.
#[derive(Default)]
struct Ranges {
    r: Vec<(u32, u32)>,
    off: Vec<u32>,
}

impl Ranges {
    #[inline]
    fn of(&self, v: u32) -> &[(u32, u32)] {
        &self.r[self.off[v as usize] as usize..self.off[v as usize + 1] as usize]
    }
}

/// Any bit set in positions a..=b
#[inline]
fn bits_any(o: &[u64], a: u32, b: u32) -> bool {
    let (wa, wb) = ((a / 64) as usize, (b / 64) as usize);
    let ma = !0u64 << (a % 64);
    let mb = !0u64 >> (63 - b % 64);
    if wa == wb {
        return o[wa] & ma & mb != 0;
    }
    if o[wa] & ma != 0 || o[wb] & mb != 0 {
        return true;
    }
    o[wa + 1..wb].iter().any(|w| *w != 0)
}

/// Sets positions a..=b
#[inline]
fn bits_fill(o: &mut [u64], a: u32, b: u32) {
    let (wa, wb) = ((a / 64) as usize, (b / 64) as usize);
    let ma = !0u64 << (a % 64);
    let mb = !0u64 >> (63 - b % 64);
    if wa == wb {
        o[wa] |= ma & mb;
        return;
    }
    o[wa] |= ma;
    o[wb] |= mb;
    for w in &mut o[wa + 1..wb] {
        *w = !0;
    }
}

const SMALL_POS_WORDS: usize = 16;
const SPARSE_PROMOTE_MAX: usize = 512;
const DENSE_SUMMARY_MIN_WORDS: usize = 32;

#[derive(Default)]
struct DenseOcc {
    bits: Vec<u64>,
    /// one bit per word of `bits` (empty below DENSE_SUMMARY_MIN_WORDS)
    summary: Vec<u64>,
    min: u32,
    max: u32,
}

impl DenseOcc {
    /// No position taken, of a function of `pos_words` words.
    fn reset(&mut self, pos_words: usize) {
        scratch_fill(&mut self.bits, pos_words, 0);
        scratch_fill(&mut self.summary, if pos_words >= DENSE_SUMMARY_MIN_WORDS { pos_words.div_ceil(64) } else { 0 }, 0);
        (self.min, self.max) = (u32::MAX, 0);
    }

    fn any(&self, a: u32, b: u32) -> bool {
        if b < self.min || a > self.max {
            return false;
        }
        let (wa, wb) = ((a >> 6) as usize, (b >> 6) as usize);
        if self.summary.is_empty() || wb - wa <= 12 {
            return bits_any(&self.bits, a, b);
        }
        self.bits[wa] & (!0 << (a % 64)) != 0 || self.bits[wb] & (!0 >> (63 - b % 64)) != 0
            || bits_any(&self.summary, wa as u32 + 1, wb as u32 - 1)
    }

    fn fill(&mut self, a: u32, b: u32) {
        self.min = self.min.min(a);
        self.max = self.max.max(b);
        bits_fill(&mut self.bits, a, b);
        if !self.summary.is_empty() {
            bits_fill(&mut self.summary, a >> 6, b >> 6);
        }
    }
}

/// Occupancy past SMALL_POS_WORDS: sorted segments per register, or its bits once they are many.
struct LargeOcc {
    /// the active registers whose occupancy is in `bits`, not in `segs`
    dense: u64,
    segs: [Vec<(u32, u32)>; 64],
    bits: [DenseOcc; 64],
    scratch: Vec<(u32, u32)>,
    /// the bytes its buffers held when it was handed back
    kept: usize,
}

impl Default for LargeOcc {
    fn default() -> Self {
        LargeOcc { dense: 0, segs: std::array::from_fn(|_| Vec::new()), bits: std::array::from_fn(|_| DenseOcc::default()), scratch: Vec::new(), kept: 0 }
    }
}

impl LargeOcc {
    /// Empties every buffer (scratch_keep); returns what they hold together.
    fn keep(&mut self) -> usize {
        let LargeOcc { dense: _, segs, bits, scratch, kept } = self;
        *kept = segs.iter_mut().map(scratch_bytes).sum::<usize>()
            + bits.iter_mut().map(|d| scratch_bytes(&mut d.bits) + scratch_bytes(&mut d.summary)).sum::<usize>()
            + scratch_bytes(scratch);
        *kept
    }
}

enum RegOccBacking {
    /// `pos_words` per register
    SmallPool(Box<[u64]>),
    Large(Box<LargeOcc>),
}

/// The positions taken per physical register. The backing is the thread's (RaScratch) and comes
/// as another function left it: a register's row counts only while it is `active`, and its first
/// insertion clears it.
struct RegOccSet {
    pos_words: usize,
    active: u64,
    backing: RegOccBacking,
}

fn sparse_any(segs: &[(u32, u32)], a: u32, b: u32) -> bool {
    if b < segs[0].0 || a > segs.last().unwrap().1 {
        return false;
    }
    let k = segs.partition_point(|s| s.1 < a);
    segs[k].0 <= b
}

/// Discard an ascending prefix ending before `a`. Exponentially increase the
/// search window so a nearby next segment costs constant time.
fn skip_before(segs: &[(u32, u32)], a: u32) -> &[(u32, u32)] {
    let mut hi = 1;
    while hi < segs.len() && segs[hi].1 < a {
        hi *= 2;
    }
    let lo = hi / 2;
    let end = (hi + 1).min(segs.len());
    &segs[lo + segs[lo..end].partition_point(|s| s.1 < a)..]
}

fn append_segment(segs: &mut Vec<(u32, u32)>, seg: (u32, u32)) {
    if let Some(last) = segs.last_mut() {
        if seg.0 <= last.1.saturating_add(1) {
            last.1 = last.1.max(seg.1);
            return;
        }
    }
    segs.push(seg);
}

fn sparse_insert(segs: &mut Vec<(u32, u32)>, r: &[(u32, u32)], scratch: &mut Vec<(u32, u32)>) {
    if segs.last().map_or(true, |s| s.0 <= r[0].0) {
        for &s in r {
            append_segment(segs, s);
        }
        return;
    }
    let lo = segs.partition_point(|s| s.1.saturating_add(1) < r[0].0);
    if let &[mut added] = r {
        let hi = lo + segs[lo..].partition_point(|s| s.0 <= added.1.saturating_add(1));
        if lo == hi {
            segs.insert(lo, added);
        } else {
            added.0 = added.0.min(segs[lo].0);
            added.1 = added.1.max(segs[hi - 1].1);
            segs[lo] = added;
            segs.drain(lo + 1..hi);
        }
        return;
    }
    if (lo == segs.len() || r.last().unwrap().1.saturating_add(1) < segs[lo].0)
        && r.windows(2).all(|p| p[0].1.saturating_add(1) < p[1].0) {
        segs.splice(lo..lo, r.iter().copied());
        return;
    }
    scratch.clear();
    scratch.extend_from_slice(&segs[..lo]);
    let (mut i, mut j) = (lo, 0);
    while i < segs.len() || j < r.len() {
        if j == r.len() || (i < segs.len() && segs[i].0 <= r[j].0) {
            append_segment(scratch, segs[i]);
            i += 1;
        } else {
            append_segment(scratch, r[j]);
            j += 1;
        }
    }
    std::mem::swap(segs, scratch);
}

/// Lists of sorted, disjoint ranges that grow by union, in one buffer.
#[derive(Default)]
struct RangeLists {
    list: Vec<RangeList>,
    seg: Vec<(u32, u32)>,
    /// every list that holds ranges (and, until the next compaction, emptied or repeated ones)
    active: Vec<u32>,
    /// the ranges of all lists together
    live_ranges: usize,
    part: Vec<(u32, u32)>,
    merge: Vec<(u32, u32)>,
}

/// `seg[off..off + len]`, with room for `cap`; an empty list has no room. `off + cap` fits a u32
/// (RangeLists::reserve).
#[derive(Clone, Copy, Default)]
struct RangeList {
    off: u32,
    len: u32,
    cap: u32,
}

impl RangeList {
    #[inline]
    fn held(self) -> std::ops::Range<usize> {
        self.off as usize..self.off as usize + self.len as usize
    }

    #[inline]
    fn room(self) -> std::ops::Range<usize> {
        self.off as usize..self.off as usize + self.cap as usize
    }
}

const _: () = assert!(std::mem::size_of::<RangeList>() == 12 && !std::mem::needs_drop::<RangeList>());

impl RangeLists {
    /// `n` empty lists
    fn reset(&mut self, n: usize) {
        scratch_ready(&mut self.seg, 16);
        scratch_ready(&mut self.active, 8);
        self.live_ranges = 0;
        scratch_ready(&mut self.part, 8);
        scratch_ready(&mut self.merge, 8);
        scratch_fill(&mut self.list, n.max(8), RangeList::default());
        self.list.truncate(n);
    }

    fn keep(&mut self) -> usize {
        let RangeLists { list, seg, active, live_ranges: _, part, merge } = self;
        scratch_bytes(list) + scratch_bytes(seg) + scratch_bytes(active) + scratch_bytes(part) + scratch_bytes(merge)
    }

    #[inline]
    fn of(&self, k: usize) -> &[(u32, u32)] {
        &self.seg[self.list[k].held()]
    }

    fn push(&mut self, r: &[(u32, u32)]) -> usize {
        let k = self.list.len();
        self.list.push(RangeList::default());
        self.insert(k, r);
        k
    }

    /// List `k` with room for `more` ranges. A list that outgrows its place moves to the end with
    /// twice the room. Places left behind are squeezed out before the buffer would pass four times
    /// the ranges held and coming, so a growing buffer never does.
    fn reserve(&mut self, k: usize, more: usize) {
        let want = self.list[k].len as usize + more;
        if want <= self.list[k].cap as usize {
            return;
        }
        let end = |s: &Self| {
            let room = s.list[k].room();
            let off = if room.end == s.seg.len() { room.start } else { s.seg.len() };
            (off, want.checked_mul(2).and_then(|cap| off.checked_add(cap)).expect("range list buffer size"))
        };
        let (mut off, mut to) = end(self);
        if to > 4 * (self.live_ranges + more).max(64) {
            self.compact();
            (off, to) = end(self);
        }
        u32::try_from(to).expect("range list offsets fit a u32");
        let held = self.list[k].held();
        if off != held.start {
            self.seg.extend_from_within(held);
        }
        self.seg.resize(to, (0, 0));
        let l = &mut self.list[k];
        (l.off, l.cap) = (off as u32, (to - off) as u32);
    }

    /// Moves the lists together at the front of `seg`, in place and in order, without spare room.
    /// Its work is paid for by the ranges held and the lists filled since the last time.
    fn compact(&mut self) {
        let RangeLists { list, seg, active, .. } = self;
        active.retain(|&k| list[k as usize].len != 0);
        active.sort_unstable_by_key(|&k| list[k as usize].off);
        active.dedup();
        let mut end = 0;
        for &k in active.iter() {
            let l = &mut list[k as usize];
            seg.copy_within(l.held(), end);
            (l.off, l.cap) = (end as u32, l.len);
            end += l.len as usize;
        }
        seg.truncate(end);
    }

    /// List `k` with the union of its ranges and `r`, touching ranges joined (union_ranges)
    fn insert(&mut self, k: usize, r: &[(u32, u32)]) {
        let (Some(&first), Some(&last)) = (r.first(), r.last()) else { return };
        self.reserve(k, r.len());
        let l = &mut self.list[k];
        let mut n = l.len as usize;
        if n == 0 { self.active.push(k as u32); }
        self.live_ranges -= n;
        let s = &mut self.seg[l.room()];
        if n == 0 || s[n - 1].0 <= first.0 {
            for &x in r {
                if n != 0 && x.0 <= s[n - 1].1.saturating_add(1) {
                    s[n - 1].1 = s[n - 1].1.max(x.1);
                } else {
                    s[n] = x;
                    n += 1;
                }
            }
            l.len = n as u32;
            self.live_ranges += n;
            return;
        }
        // only the ranges in lo..hi can meet or touch `r`
        let lo = s[..n].partition_point(|x| x.1.saturating_add(1) < first.0);
        let hi = lo + s[lo..n].partition_point(|x| x.0 <= last.1.saturating_add(1));
        self.merge.clear();
        let (mut i, mut j) = (lo, 0);
        while i < hi || j < r.len() {
            if j == r.len() || (i < hi && s[i].0 <= r[j].0) {
                append_segment(&mut self.merge, s[i]);
                i += 1;
            } else {
                append_segment(&mut self.merge, r[j]);
                j += 1;
            }
        }
        let m = self.merge.len();
        s.copy_within(hi..n, lo + m);
        s[lo..lo + m].copy_from_slice(&self.merge);
        n = n - (hi - lo) + m;
        l.len = n as u32;
        self.live_ranges += n;
    }

    /// Moves list `from` into list `to`. The longer one keeps its place and takes in the other.
    fn absorb(&mut self, to: usize, from: usize) {
        debug_assert_ne!(to, from);
        if self.list[from].len > self.list[to].len {
            if self.list[to].len == 0 { self.active.push(to as u32); }
            self.list.swap(to, from);
        }
        let mut part = std::mem::take(&mut self.part);
        part.clear();
        part.extend_from_slice(self.of(from));
        self.live_ranges -= part.len();
        self.list[from] = RangeList::default();
        self.insert(to, &part);
        self.part = part;
    }
}

impl RegOccSet {
    fn new(max_pos: u32, s: &mut RaScratch) -> Self {
        let pos_words = (max_pos as usize >> 6) + 1;
        let backing = if pos_words <= SMALL_POS_WORDS {
            let kept = s.occ_small.iter_mut().find_map(Option::take);
            RegOccBacking::SmallPool(kept.unwrap_or_else(|| relax_base::zone_alloc::kept_with(|| vec![0; SMALL_POS_WORDS * 64].into_boxed_slice())))
        } else {
            let kept = s.occ_large.iter_mut().find_map(Option::take);
            let mut l = kept.unwrap_or_else(|| relax_base::zone_alloc::kept_with(Box::default));
            l.dense = 0;
            scratch_ready(&mut l.scratch, 8);
            RegOccBacking::Large(l)
        };
        Self { pos_words, active: 0, backing }
    }

    /// The backing back to the thread's RaScratch
    fn give(self, s: &mut RaScratch) {
        match self.backing {
            RegOccBacking::SmallPool(pool) => {
                if let Some(slot) = s.occ_small.iter_mut().find(|x| x.is_none()) { *slot = Some(pool); }
            }
            RegOccBacking::Large(mut l) => {
                // (one limit for all the thread keeps)
                let held: usize = s.occ_large.iter().flatten().map(|x| x.kept).sum();
                if let Some(slot) = s.occ_large.iter_mut().find(|x| x.is_none()) {
                    if held + l.keep() <= MAX_RETAIN_BYTES { *slot = Some(l); }
                }
            }
        }
    }

    #[inline]
    fn is_active(&self, reg: usize) -> bool {
        self.active & (1u64 << reg) != 0
    }

    #[inline]
    fn overlaps_range(&self, reg: usize, a: u32, b: u32) -> bool {
        if !self.is_active(reg) {
            return false;
        }
        match &self.backing {
            RegOccBacking::SmallPool(pool) => {
                let off = reg * self.pos_words;
                bits_any(&pool[off..off + self.pos_words], a, b)
            }
            RegOccBacking::Large(l) if l.dense & (1u64 << reg) != 0 => l.bits[reg].any(a, b),
            RegOccBacking::Large(l) => sparse_any(&l.segs[reg], a, b),
        }
    }

    #[inline]
    fn overlaps_ranges(&self, reg: usize, mut r: &[(u32, u32)]) -> bool {
        if !self.is_active(reg) || r.is_empty() {
            return false;
        }
        let l = match &self.backing {
            RegOccBacking::SmallPool(pool) => {
                let off = reg * self.pos_words;
                let bits = &pool[off..off + self.pos_words];
                return r.iter().any(|&(a, b)| bits_any(bits, a, b));
            }
            RegOccBacking::Large(l) => l,
        };
        if l.dense & (1u64 << reg) != 0 {
            let d = &l.bits[reg];
            return r.iter().any(|&(a, b)| d.any(a, b));
        }
        let segs = &l.segs[reg];
        if let &[(a, b)] = r { return sparse_any(segs, a, b); }
        if r.last().unwrap().1 < segs[0].0 || r[0].0 > segs.last().unwrap().1 {
            return false;
        }
        let mut s = &segs[segs.partition_point(|s| s.1 < r[0].0)..];
        while !s.is_empty() && !r.is_empty() {
            if r[0].1 < s[0].0 {
                r = skip_before(r, s[0].0);
            } else if s[0].1 < r[0].0 {
                s = skip_before(s, r[0].0);
            } else {
                return true;
            }
        }
        false
    }

    #[inline]
    fn insert_range(&mut self, reg: usize, a: u32, b: u32) {
        self.insert_ranges(reg, &[(a, b)]);
    }

    fn insert_ranges(&mut self, reg: usize, r: &[(u32, u32)]) {
        if r.is_empty() {
            return;
        }
        let bit = 1u64 << reg;
        // the row may hold another function's positions
        let first = self.active & bit == 0;
        self.active |= bit;
        match &mut self.backing {
            RegOccBacking::SmallPool(pool) => {
                let off = reg * self.pos_words;
                let bits = &mut pool[off..off + self.pos_words];
                if first { bits.fill(0); }
                for &(a, b) in r { bits_fill(bits, a, b); }
            }
            RegOccBacking::Large(l) => {
                let LargeOcc { dense, segs, bits, scratch, .. } = &mut **l;
                let (segs, d) = (&mut segs[reg], &mut bits[reg]);
                if first { scratch_ready(segs, 8); }
                if *dense & bit != 0 {
                    for &(a, b) in r { d.fill(a, b); }
                    return;
                }
                sparse_insert(segs, r, scratch);
                // One segment per cache line of the dense row already
                // makes repeated binary searches more costly than bit tests.
                if segs.len() > self.pos_words.div_ceil(8).min(SPARSE_PROMOTE_MAX) {
                    d.reset(self.pos_words);
                    for &(a, b) in segs.iter() { d.fill(a, b); }
                    *dense |= bit;
                }
            }
        }
    }

    fn for_busy_blocks(&self, reg: usize, starts: &[u32], ends: &[u32], reach: &[bool], mut busy: impl FnMut(usize)) -> bool {
        if !self.is_active(reg) {
            return false;
        }
        if let RegOccBacking::Large(l) = &self.backing {
            if l.dense & (1u64 << reg) == 0 {
                let mut b = 0;
                for &(a, z) in &l.segs[reg] {
                    if b < ends.len() && ends[b] < a {
                        b += ends[b..].partition_point(|&e| e < a);
                    }
                    while b < starts.len() && starts[b] <= z {
                        if reach[b] {
                            busy(b);
                        }
                        b += 1;
                    }
                }
                return true;
            }
        }
        for b in 0..starts.len() {
            if reach[b] && self.overlaps_range(reg, starts[b], ends[b]) {
                busy(b);
            }
        }
        true
    }
}

/// A vreg can enter the backward liveness solution only at a use before a
/// definition in its block. Other coordinates remain zero at the least fixpoint.
fn upward_vregs(f: &Func, reach: &[bool], tab: &OpTab, refs: Option<&[VregRefs]>) -> (Vec<u32>, Vec<u32>) {
    let nv = f.vregs.len();
    let mut v2g = vec![u32::MAX; nv];
    let mut exposed = Vec::new();
    if refs.is_none() {
        // Before placement, use the map as a last-definition block table.
        exposed.resize(nv, false);
        for (bi, b) in f.blocks.iter().enumerate() {
            if !reach[bi] { continue; }
            let first = tab.first[bi] as usize;
            for k in first..=first + b.insts.len() {
                for &u in tab.uses(k) {
                    if v2g[u as usize] != bi as u32 { exposed[u as usize] = true; }
                }
                for &d in tab.defs(k) { v2g[d as usize] = bi as u32; }
            }
        }
    }
    let mut g2v = Vec::new();
    for v in 0..nv {
        if refs.map_or_else(|| exposed[v], |r| r[v].exposed) {
            v2g[v] = g2v.len() as u32;
            g2v.push(v as u32);
        } else {
            v2g[v] = u32::MAX;
        }
    }
    (v2g, g2v)
}

/// Block live-in (or live-out) sets over a function's upward-exposed vregs.
pub struct LiveSets {
    words: usize,
    v2g: Vec<u32>,
    g2v: Vec<u32>,
    sets: Vec<u64>,
}

impl LiveSets {
    #[inline]
    fn words(&self) -> usize {
        self.words
    }

    #[inline]
    fn block_words(&self, b: usize) -> &[u64] {
        &self.sets[b * self.words..(b + 1) * self.words]
    }

    #[inline]
    fn v2g_of(&self, v: u32) -> u32 {
        self.v2g.get(v as usize).copied().unwrap_or(u32::MAX)
    }

    /// vreg `v` is in block `b`'s set
    #[inline]
    pub(crate) fn has(&self, b: usize, v: u32) -> bool {
        let g = self.v2g_of(v);
        g != u32::MAX && bit_get(self.block_words(b), g)
    }

    #[inline]
    fn each(&self, b: usize, f: impl FnMut(u32)) {
        self.each_in_words(self.block_words(b), f)
    }

    #[inline]
    fn each_in_words(&self, bits: &[u64], mut f: impl FnMut(u32)) {
        for (w, &word) in bits.iter().enumerate() {
            let mut m = word;
            while m != 0 {
                let k = m.trailing_zeros() as usize;
                m &= m - 1;
                f(self.g2v[w * 64 + k]);
            }
        }
    }
}

// A DFS resumes at an edge index. Restarting the successor iterator for
// each arm would walk a wide switch quadratically.
fn successor_at(ops: &OpPool, term: &Term, k: usize) -> Option<u32> {
    match term {
        Term::Jump(t) => (k == 0).then_some(*t),
        Term::Branch(_, t, e) | Term::BranchCmp(_, t, e) | Term::Invoke(t, e) => match k {
            0 => Some(*t),
            1 => Some(*e),
            _ => None,
        },
        Term::Switch(_, sw) => ops.switch(*sw).succ.get(k).copied(),
        any_ret!() | Term::Unreachable | Term::Resume => None,
    }
}

/// A block on a depth-first search's stack and the edges it has left, so that its terminator is
/// read once (a switch's: per edge, for its table).
struct Frame {
    block: u32,
    /// The next successor, `TABLE | k` for a switch's `k`th, or `DONE`.
    next: u32,
    /// The one after it, or `DONE`.
    then: u32,
}

impl Frame {
    const TABLE: u32 = 1 << 31;
    const DONE: u32 = u32::MAX;

    #[inline]
    fn new(f: &Func, block: u32) -> Frame {
        let (next, then) = match f.blocks.headers()[block as usize].term {
            Term::Jump(t) => (t, Self::DONE),
            Term::Branch(_, t, e) | Term::BranchCmp(_, t, e) | Term::Invoke(t, e) => (t, e),
            Term::Switch(..) => (Self::TABLE, Self::DONE),
            any_ret!() | Term::Unreachable | Term::Resume => (Self::DONE, Self::DONE),
        };
        Frame { block, next, then }
    }

    /// The next successor, in order and with repeats (`successor_at`).
    #[inline]
    fn step(&mut self, f: &Func) -> Option<u32> {
        if self.next == Self::DONE { return None; }
        if self.next & Self::TABLE != 0 {
            let t = successor_at(&f.ops, &f.blocks.headers()[self.block as usize].term, (self.next ^ Self::TABLE) as usize);
            self.next += 1;
            return t;
        }
        let t = self.next;
        self.next = std::mem::replace(&mut self.then, Self::DONE);
        Some(t)
    }
}

pub(crate) fn forward_edges(f: &Func, reach: &[bool]) -> bool {
    f.blocks.headers().iter().enumerate().all(|(bi, b)| !reach[bi] || b.term.succs(&f.ops).all(|t| t as usize > bi))
}

/// Raw live-in and (when `want_out`) live-out bitsets of `f` over its global vregs.
fn live_raw_sets(f: &Func, reach: &[bool], tab: &OpTab, want_out: bool, refs: Option<&[VregRefs]>) -> (usize, Vec<u32>, Vec<u32>, Vec<u64>, Vec<u64>) {
    let (v2g, g2v) = upward_vregs(f, reach, tab, refs);
    let words = (g2v.len() + 63) / 64;
    let nb = f.blocks.len();
    if words == 0 { return (words, v2g, g2v, Vec::new(), Vec::new()); }
    if nb == 1 {
        // Every global is exposed here. A self-edge makes the same set live out.
        let mut li = vec![!0u64; words];
        li[words - 1] >>= words * 64 - g2v.len();
        let lo = if !want_out { Vec::new() } else if f.blocks[0].term.succs(&f.ops).next().is_some() { li.clone() } else { vec![0; words] };
        return (words, v2g, g2v, li, lo);
    }
    let mut li = vec![0u64; nb * words];
    pass_checkpoint();
    let mut lo = if want_out { vec![0u64; nb * words] } else { Vec::new() };
    let forward = forward_edges(f, reach);
    for (bi, b) in f.blocks.iter().enumerate().rev() {
        if !reach[bi] { continue; }
        let (prefix, rest) = li.split_at_mut((bi + 1) * words);
        let row = &mut prefix[bi * words..];
        // Forward edges in layout order: every successor is already final.
        // Otherwise seed each row with its upward-exposed uses.
        if forward {
            for t in b.term.succs(&f.ops) {
                let off = (t as usize - bi - 1) * words;
                bit_or_assign(row, &rest[off..off + words]);
            }
            if want_out { lo[bi * words..(bi + 1) * words].copy_from_slice(row); }
        }
        let first = tab.first[bi] as usize;
        for k in (first..=first + b.insts.len()).rev() {
            for &d in tab.defs(k) {
                let g = v2g[d as usize];
                if g != u32::MAX { row[(g >> 6) as usize] &= !(1 << (g & 63)); }
            }
            for &u in tab.uses(k) {
                let g = v2g[u as usize];
                if g != u32::MAX { bit_set(row, g); }
            }
        }
    }
    if !forward {
        // The solution only grows. Keep gen in the live-in row and use the
        // block's contiguous definition list as a sparse kill set, avoiding
        // two more matrices of blocks times global vregs.
        let mut out = vec![0u64; words];
        live_postorder(f, reach, |bi| {
            let b = f.blocks.at(bi);
            let mut succ = b.term.succs(&f.ops);
            let Some(t) = succ.next() else { return false };
            let off = t as usize * words;
            out.copy_from_slice(&li[off..off + words]);
            for t in succ {
                let off = t as usize * words;
                bit_or_assign(&mut out, &li[off..off + words]);
            }
            let at = bi * words;
            if want_out { lo[at..at + words].copy_from_slice(&out); }
            for &d in tab.block_defs(bi, b.insts.len()) {
                let g = v2g[d as usize];
                if g != u32::MAX { out[(g >> 6) as usize] &= !(1 << (g & 63)); }
            }
            bit_or_assign_changed(&mut li[at..at + words], &out)
        });
    }
    (words, v2g, g2v, li, lo)
}

fn live_in_from_tab(f: &Func, reach: &[bool], tab: &OpTab, refs: Option<&[VregRefs]>) -> LiveSets {
    let (words, v2g, g2v, sets, _) = live_raw_sets(f, reach, tab, false, refs);
    LiveSets { words, v2g, g2v, sets }
}

/// gen | (union(successors) & !kill), for a block that may be its own successor.
#[inline]
fn live_transfer(ops: &OpPool, term: &Term, base: usize, li: &mut [u64], gen: &[u64], kill: &[u64], scratch: &mut [u64]) -> bool {
    let words = scratch.len();
    if words == 1 {
        let out = term.succs(ops).fold(0, |v, t| v | li[t as usize]);
        let x = gen[base] | (out & !kill[base]);
        return std::mem::replace(&mut li[base], x) != x;
    }
    let (gen, kill) = (&gen[base..base + words], &kill[base..base + words]);
    match term {
        Term::Jump(t) => {
            let t = *t as usize * words;
            let (row, rows) = split_row(li, base, words);
            if t == base { bit_transfer_self_1(row, gen, kill) } else { bit_transfer_1(row, rows.at(t), gen, kill) }
        }
        Term::Branch(_, t, e) | Term::BranchCmp(_, t, e) | Term::Invoke(t, e) => {
            let (t, e) = (*t as usize * words, *e as usize * words);
            let (row, rows) = split_row(li, base, words);
            match (t == base, e == base) {
                (true, true) => bit_transfer_self_1(row, gen, kill),
                (true, false) => bit_transfer_self_2(row, rows.at(e), gen, kill),
                (false, true) => bit_transfer_self_2(row, rows.at(t), gen, kill),
                (false, false) => bit_transfer_2(row, rows.at(t), rows.at(e), gen, kill),
            }
        }
        Term::Switch(_, table) => {
            scratch.fill(0);
            for &t in &ops.switch(*table).succ {
                let off = t as usize * words;
                bit_or_assign(scratch, &li[off..off + words]);
            }
            bit_transfer_1(&mut li[base..base + words], scratch, gen, kill)
        }
        any_ret!() | Term::Unreachable | Term::Resume => {
            let dst = &mut li[base..base + words];
            let grew = dst != gen;
            dst.copy_from_slice(gen);
            grew
        }
    }
}

/// `solve_liveness`' live-in sets, into `li` (all zero, `words` per block).
pub(crate) fn solve_live_in(f: &Func, reach: &[bool], words: usize, gen: &[u64], kill: &[u64], li: &mut [u64]) {
    let mut one = [0u64];
    let mut many = Vec::new();
    let scratch = if words == 1 { &mut one[..] } else { many.resize(words, 0u64); &mut many[..] };
    let mut visit = |b: usize| live_transfer(&f.ops, &f.blocks.headers()[b].term, b * words, li, gen, kill, scratch);
    if forward_edges(f, reach) {
        for b in (0..f.blocks.len()).rev() {
            if reach[b] {
                visit(b);
            }
        }
    } else {
        live_postorder(f, reach, visit);
    }
}

/// Backward liveness over reachable blocks. DAGs need just one sweep.
/// In a cyclic CFG, growing a block schedules only its predecessors.
#[inline(never)]
pub fn solve_liveness(f: &Func, reach: &[bool], words: usize, gen: &[u64], kill: &[u64], want_out: bool) -> (Vec<u64>, Vec<u64>) {
    if words == 0 {
        return (Vec::new(), Vec::new());
    }
    let nb = f.blocks.len();
    let mut li = vec![0u64; nb * words];
    pass_checkpoint();
    solve_live_in(f, reach, words, gen, kill, &mut li);
    let mut lo = Vec::new();
    if want_out {
        lo.resize(nb * words, 0);
        for (b, row) in lo.chunks_exact_mut(words).enumerate() {
            if reach[b] {
                for t in f.blocks[b].term.succs(&f.ops) {
                    let off = t as usize * words;
                    bit_or_assign(row, &li[off..off + words]);
                }
            }
        }
    }
    (li, lo)
}

/// Reschedule only predecessors of rows that grow. Use postorder on large graphs.
#[inline(never)]
fn live_postorder(f: &Func, reach: &[bool], mut visit: impl FnMut(usize) -> bool) {
    let nb = f.blocks.len();
    // When the worklist fits in a word, each block can schedule all its
    // predecessors with one OR. Start with the last layout block.
    if nb <= u64::BITS as usize {
        let mut preds = [0u64; u64::BITS as usize];
        let mut dirty = 0u64;
        for (bi, b) in f.blocks.headers().iter().enumerate() {
            if !reach[bi] { continue; }
            let bit = 1u64 << bi;
            dirty |= bit;
            for t in b.term.succs(&f.ops) { preds[t as usize] |= bit; }
        }
        pass_checkpoint();
        while dirty != 0 {
            let b = (63 - dirty.leading_zeros()) as usize;
            dirty ^= 1u64 << b;
            if visit(b) { dirty |= preds[b]; }
        }
        return;
    }
    const GREW: u8 = 3;
    const AGAIN: u8 = 4;
    let mut state = vec![0u8; nb];
    let mut post: Vec<u32> = Vec::with_capacity(nb);
    let mut dfs: Vec<Frame> = Vec::with_capacity(nb);
    // The edges to a block still on the stack, (source, target): the only ones whose source
    // comes before its target in postorder.
    let mut back: Vec<(u32, u32)> = Vec::new();
    for start in 0..nb {
        if !reach[start] || state[start] != 0 {
            continue;
        }
        state[start] = 1;
        dfs.push(Frame::new(f, start as u32));
        while let Some(top) = dfs.last_mut() {
            let b = top.block;
            if let Some(t) = top.step(f) {
                let ti = t as usize;
                if reach[ti] {
                    match state[ti] {
                        0 => {
                            state[ti] = 1;
                            dfs.push(Frame::new(f, t));
                        }
                        1 => back.push((b, t)),
                        _ => {}
                    }
                }
            } else {
                state[b as usize] = 2;
                post.push(b);
                dfs.pop();
            }
        }
    }
    pass_checkpoint();
    for &b in &post {
        if visit(b as usize) { state[b as usize] = GREW; }
    }
    // Only the source of such an edge has seen a row that grew since.
    back.retain(|&(_, t)| state[t as usize] == GREW);
    if !back.is_empty() {
        for &(b, _) in &back { state[b as usize] = AGAIN; }
        // CSR stores predecessor postorder ranks, directly usable as dirty bits.
        let mut off = vec![0usize; nb + 1];
        for &b in &post {
            f.blocks.headers()[b as usize].term.for_succs(&f.ops, |t| off[t as usize] += 1);
        }
        for b in 0..nb {
            off[b + 1] += off[b];
        }
        let mut preds = vec![0u32; off[nb]];
        let mut dirty = vec![0u64; post.len().div_ceil(64)];
        for (pi, &b) in post.iter().enumerate().rev() {
            if state[b as usize] == AGAIN { dirty[pi / 64] |= 1 << (pi % 64); }
            f.blocks.headers()[b as usize].term.for_succs(&f.ops, |t| {
                let ptr = &mut off[t as usize];
                *ptr -= 1;
                preds[*ptr] = pi as u32;
            });
        }
        loop {
            pass_checkpoint();
            let mut next = false;
            for wi in 0..dirty.len() {
                let mut dw = std::mem::take(&mut dirty[wi]);
                while dw != 0 {
                    let pi = wi * 64 + dw.trailing_zeros() as usize;
                    dw &= dw - 1;
                    let b = post[pi] as usize;
                    if visit(b) {
                        for &p in &preds[off[b]..off[b + 1]] {
                            let pr = p as usize;
                            let bit = 1u64 << (pr % 64);
                            if pr / 64 == wi && pr > pi {
                                dw |= bit;
                            } else {
                                dirty[pr / 64] |= bit;
                                next |= pr / 64 <= wi;
                            }
                        }
                    }
                }
            }
            if !next {
                break;
            }
        }
    }
}

/// The callee-saved registers asm! blocks write (outputs, clobbers): the prologue saves them as
/// it saves the ones values were given.
fn asm_callee_writes(f: &Func, cfg: &RegConfig, int: &mut Vec<u8>, flt: &mut Vec<u8>) {
    for b in &f.blocks {
        for i in b.insts {
            let Some(CallRef { callee: Callee::Asm(a), .. }) = f.ops.as_call(i) else { continue };
            let mut m = f.ops.asm(a).writes;
            while m != 0 {
                let bit = m.trailing_zeros() as u8;
                m &= m - 1;
                let (r, set, used) = if bit < 32 { (bit, &cfg.int_callee, &mut *int) } else { (bit - 32, &cfg.flt_callee, &mut *flt) };
                if set.contains(&r) && !used.contains(&r) {
                    used.push(r);
                }
            }
        }
    }
}

/// Whether `i` is a call to the allocator: it overwrites the caller-saved registers, so a value
/// in one is saved around it. An `asm!` block of no instructions (`black_box`: AsmBlock::is_empty)
/// is not: it writes no register, and the registers the emitter loads its inputs into are clobbers
/// of the instruction (RegConfig::clobbers), which no value live there is given. A block with
/// instructions stays a call.
fn is_call_position(ops: &OpPool, i: &Inst) -> bool {
    ops.as_call(i).is_some_and(|c| clobbers_callers(ops, c.callee))
}

fn clobbers_callers(ops: &OpPool, callee: Callee) -> bool {
    !matches!(callee, Callee::Asm(a) if ops.asm(a).is_empty())
}

pub fn allocate(options: &relax_session::Options, f: &Func, cfg: &RegConfig) -> Alloc {
    allocate_with(options, f, cfg, true, None)
}

/// `allocate`; `thorough` (or `options.ra_quick_coalesce`) adds copy coalescing (allocate_split adds
/// live-range splitting, thorough only).
pub fn allocate_with(options: &relax_session::Options, f: &Func, cfg: &RegConfig, thorough: bool, freq: Option<&[f32]>) -> Alloc {
    allocate_low(options, f, cfg, thorough, freq, None, None)
}

/// Result of Phase A (`place_vregs`): vreg placement and remat decisions complete, before
/// Phase B (`finalize_alloc`: slot sharing/packing, call saves, redundant-save hoisting,
/// region/block windows, dead spill stores). Keeping Phase A separate lets `allocate_split`
/// run Phase B once, only on the final kept allocation.
#[derive(Default)]
struct PreAnalysis {
    reach: Vec<bool>,
    tab: Option<OpTab>,
    live_in: Option<LiveSets>,
    preds: Option<PredGraph>,
    loops_all: Option<Vec<(u32, Vec<bool>)>>,
    depth: Option<Vec<u32>>,
    remat: Option<(Vec<Remat>, Vec<bool>)>,
}

struct PlacedAlloc<'a> {
    f: &'a Func,
    reach: Vec<bool>,
    tab: OpTab,
    trace: bool,
    live_in: LiveSets,
    preds_cache: Option<PredGraph>,
    loops_all_cache: Option<Vec<(u32, Vec<bool>)>>,
    block_start: Vec<u32>,
    block_end: Vec<u32>,
    ranges: Ranges,
    wts: Vec<f32>,
    depth: Vec<u32>,
    call_pos: Vec<u32>,
    // Parallel to call_pos, the operand table entry with each call's results.
    call_entries: Vec<u32>,
    use_count: Vec<u32>,
    occ: RegOccSet,
    loc: Vec<Loc>,
    used_callee_int: Vec<u8>,
    used_callee_flt: Vec<u8>,
    spill_bytes: u32,
    needs_save: Vec<u32>,
    region_candidates: Vec<u32>,
    remat: Vec<Remat>,
    start: Vec<u32>,
    end: Vec<u32>,
    origin: Option<&'a [u32]>,
}

/// The buffers `place_vregs` took from the thread's RaScratch, handed back.
fn give_placement(reach: Vec<bool>, tab: OpTab, call_pos: Vec<u32>, call_entries: Vec<u32>, occ: RegOccSet) {
    ra_scratch(|s| {
        occ.give(s);
        scratch_in(&mut s.reach, reach);
        tab.give(s);
        scratch_in(&mut s.call_pos, call_pos);
        scratch_in(&mut s.call_entries, call_entries);
    });
}

impl PlacedAlloc<'_> {
    /// Drops a placement that is not kept.
    fn discard(self) {
        let PlacedAlloc { reach, tab, call_pos, call_entries, occ, .. } = self;
        give_placement(reach, tab, call_pos, call_entries, occ);
    }

    /// Drops the placement but keeps what depends on the blocks and their edges alone, for
    /// another placement of the function after its operands were renamed.
    fn into_graph(self) -> PreAnalysis {
        #[cfg(test)]
        e1_tests::GRAPHS_CARRIED.with(|n| n.set(n.get() + 1));
        let PlacedAlloc { reach, tab, call_pos, call_entries, occ, depth, preds_cache, loops_all_cache, .. } = self;
        give_placement(Vec::new(), tab, call_pos, call_entries, occ);
        PreAnalysis { reach, depth: Some(depth), preds: preds_cache, loops_all: loops_all_cache, ..Default::default() }
    }
}

impl PreAnalysis {
    /// Panics unless the graph facts held are those of `f`.
    fn check_graph(&self, f: &Func) {
        let reach = reachable(f);
        let preds = preds_of(f, &reach);
        assert!(self.reach == reach, "relax: stale reachability carried into {}", f.name());
        assert!(self.depth.as_ref().is_none_or(|d| *d == loop_depths(f, &reach)), "relax: stale loop depths carried into {}", f.name());
        assert!(self.preds.as_ref().is_none_or(|p| *p == preds), "relax: stale predecessors carried into {}", f.name());
        assert!(self.loops_all.as_ref().is_none_or(|l| *l == natural_loops(f, &reach, &preds, true)), "relax: stale loops carried into {}", f.name());
    }
}

/// Binary search: does sorted disjoint `r` contain position `p`?
#[inline]
fn ranges_has(r: &[(u32, u32)], p: u32) -> bool {
    if let &[(a, b)] = r { return a <= p && p <= b; }
    let k = r.partition_point(|x| x.1 < p);
    k < r.len() && r[k].0 <= p
}

/// allocate_with, where the vregs flagged in `low` go last (they take a register only if one is
/// left: passed-through loop pieces)
/// `origin`: for a function `split_loops` made, each loop piece's original vreg (u32::MAX for
/// the others).
fn allocate_low(options: &relax_session::Options, f: &Func, cfg: &RegConfig, thorough: bool, freq: Option<&[f32]>, low: Option<&[bool]>, origin: Option<&[u32]>) -> Alloc {
    let placed = place_vregs(options, f, cfg, thorough, freq, low, None, origin, None);
    finalize_alloc(options, placed, cfg, thorough, None)
}

fn hint_abi_regs<V: std::borrow::Borrow<VReg>>(f: &Func, prefs: &mut [u8], vals: impl IntoIterator<Item = V>, regs: &[u8], floats: bool) {
    // The two register banks advance independently. Scalar FP arguments
    // use registers 0..8 on both targets, with results starting at 0 too.
    let mut ints = regs.iter().copied();
    let mut fp = 0..8;
    for v in vals {
        let v = *v.borrow();
        let reg = match f.cls(v) {
            Cls::I => ints.next(),
            Cls::F32 | Cls::F64 if floats => fp.next(),
            _ => None,
        };
        let Some(reg) = reg else { continue };
        let pref = &mut prefs[v.0 as usize];
        if *pref == u8::MAX {
            *pref = reg;
        }
    }
}

fn place_vregs<'a>(options: &relax_session::Options, f: &'a Func, cfg: &RegConfig, thorough: bool, freq: Option<&[f32]>, low: Option<&[bool]>, cold_temp: Option<&[bool]>, origin: Option<&'a [u32]>, pre: Option<PreAnalysis>) -> PlacedAlloc<'a> {
    pass_checkpoint();
    let nv = f.vregs.len() as u32;
    let nb = f.blocks.len();
    let pre = pre.unwrap_or_default();
    // the operand table, reachability and call lists in the thread's kept buffers (RaScratch:
    // finalize_alloc hands them back)
    let (reach, tab, mut call_pos, mut call_entries) = ra_scratch(|s| {
        let reach = if pre.reach.is_empty() {
            let mut r = scratch_out(&mut s.reach, nb);
            reachable_into(f, &mut r, &mut s.work);
            r
        } else {
            pre.reach
        };
        let tab = pre.tab.unwrap_or_else(|| OpTab::kept(f, &reach, s));
        (reach, tab, scratch_out(&mut s.call_pos, 8), scratch_out(&mut s.call_entries, 8))
    });
    let mut block_start = Vec::with_capacity(nb);
    let mut block_end = Vec::with_capacity(nb);
    let mut pos = 0u32;
    for b in &f.blocks {
        block_start.push(pos);
        pos += 2 * (b.insts.len() as u32 + 1);
        block_end.push(pos);
        pos += 2;
    }
    let cached_preds = pre.preds.as_ref().filter(|_| !crate::stats::opt_off(options, "-cfgreuse"));
    let depth = pre.depth.unwrap_or_else(|| loop_depths_with_preds(f, &reach, cached_preds));
    let wts = block_weights(options, f, &reach, freq, &depth);
    let mut sc = place_scratch();
    let PlaceScratch { refs, call_w, abi_pref, edges, aff, remat: remat_sc, ok, parent, merged_ix, merged, pairs, next, kin, kin_at, mem_off, mem_v, order, pending_parts, parts, placed: _ } = &mut *sc;
    // Collect the reference weights, definition counts and loop depths in
    // operand order, preserving the order of every floating point sum.
    scratch_fill(refs, nv as usize, VregRefs::default());
    for p in &f.params { refs[p.vreg.0 as usize].param = true; }
    scratch_ready(call_w, 8);
    let mut use_count = vec![0u32; nv as usize];
    // Baseline bodies can request thorough allocation too. Keep their
    // original argument preferences and placement costs.
    let optimized = thorough && !f.baseline();
    let hint_abi = thorough && !crate::stats::opt_off(options, "-abihint");
    let float_abi = optimized && hint_abi && !crate::stats::opt_off(options, "-fpabi");
    let unit_abi = optimized && hint_abi && !crate::stats::opt_off(options, "-unitabi");
    if hint_abi {
        scratch_fill(abi_pref, nv as usize, u8::MAX);
        hint_abi_regs(f, abi_pref, f.param_vregs(), cfg.abi_arg_int, float_abi);
    }
    let mut hint = |vals: &[VReg], regs: &[u8]| hint_abi_regs(f, abi_pref, vals, regs, float_abi);
    // Occupied ranges per physical register (ints 0..32, floats 32..64).
    let mut occ = ra_scratch(|s| RegOccSet::new(pos, s));
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        let k0 = tab.first[bi] as usize;
        let w = wts[bi];
        for (ii, i) in b.insts.iter().enumerate() {
            let p = block_start[bi] + 2 * ii as u32 + 1;
            for &u in tab.uses(k0 + ii) {
                use_count[u as usize] += 1;
                refs[u as usize].read(w, depth[bi], block_start[bi], p);
            }
            for &d in tab.defs(k0 + ii) {
                let r = &mut refs[d as usize];
                r.defs += 1;
                r.weight += w;
                r.def_pos = p + 1;
            }
            let mut asm = false;
            match i {
                Inst::Store(Mem::Int(..), _, _, v) | Inst::StoreX(Mem::Int(..), _, _, _, _, v) => refs[v.0 as usize].stored = true,
                any_call!() => {
                    let CallRef { callee, args, rets, .. } = f.ops.as_call(i).unwrap();
                    let ordinary = matches!(callee, Callee::Fn(_) | Callee::Host(_) | Callee::Indirect(_));
                    if hint_abi && (ordinary || matches!(callee, Callee::CFn(..) | Callee::CHost(..))) {
                        hint(rets, cfg.abi_ret_int);
                        hint(args, cfg.abi_arg_int);
                    }
                    if ordinary {
                        for v in args { refs[v.0 as usize].argument = true; }
                    }
                    // A call on a panic path clobbers nothing read afterwards.
                    asm = matches!(callee, Callee::Asm(_));
                    let noreturn = ii + 1 == b.insts.len() && matches!(b.term, Term::Unreachable);
                    if !noreturn && clobbers_callers(&f.ops, callee) {
                        call_pos.push(p);
                        call_w.push(w);
                        call_entries.push((k0 + ii) as u32);
                    }
                }
                _ => {}
            }
            if let Some(cl) = cfg.clobbers {
                let mut m = cl(options, f, i);
                if m == 0 {
                    continue;
                }
                // an asm! block's registers also hold its results until they are moved out: no
                // result of it lives in another one's register (positions p..=p+1)
                let w = if asm { 2 } else { 1 };
                while m != 0 {
                    let r = m.trailing_zeros() as usize;
                    m &= m - 1;
                    // a float register is the instruction's temporary from before it reads its
                    // operands until after it writes its results (x64 xmm0 / xmm1): its operands
                    // and results stay out too; an integer one only after the operands are read.
                    // An asm! block's registers also hold its results (w = 2).
                    occ.insert_range(r, p, p + if r >= 32 { 2 } else { w });
                }
            }
        }
        if hint_abi {
            if let Some(vals) = f.ops.as_ret(&b.term) {
                hint(vals, cfg.abi_ret_int);
            }
        }
        for &u in tab.uses(k0 + b.insts.len()) {
            use_count[u as usize] += 1;
            refs[u as usize].read(w, depth[bi], block_start[bi], block_end[bi] - 1);
        }
    }
    // live ranges with holes (per block, built backwards from live-out)
    let live_in = pre.live_in.unwrap_or_else(|| live_in_from_tab(f, &reach, &tab, Some(&refs[..])));
    pass_checkpoint();
    // A straight-line body with at most one start per value already
    // recorded both endpoints. No reverse walk or segment merge is needed.
    let ranges = if nb == 1 && f.blocks[0].term.succs(&f.ops).next().is_none()
        && refs.iter().all(|r| r.defs == 0 || (r.defs == 1 && !r.exposed)) {
        let mut off = Vec::with_capacity(refs.len() + 1);
        let mut pieces = Vec::with_capacity(refs.len());
        off.push(0);
        for r in refs.iter_mut() {
            if r.defs != 0 || r.exposed {
                let end = r.def_pos.max(r.last_read);
                r.len = end - r.def_pos + 1;
                if r.param && !r.exposed {
                    pieces.push((0, 0));
                    r.len += 1;
                }
                pieces.push((r.def_pos, end));
            }
            off.push(pieces.len() as u32);
        }
        Ranges { r: pieces, off }
    } else {
        build_ranges(f, &reach, &tab, &block_start, &block_end, &live_in, Some(&mut refs[..]))
    };
    pass_checkpoint();
    // start/end hull per vreg derived directly from ranges + params (identical to scanning every ref)
    let mut start = vec![u32::MAX; nv as usize];
    let mut end = vec![0u32; nv as usize];
    for v in 0..nv {
        let r = ranges.of(v);
        if let (Some(f0), Some(l0)) = (r.first(), r.last()) {
            start[v as usize] = f0.0;
            end[v as usize] = l0.1;
        }
    }
    for p in &f.params {
        start[p.vreg.0 as usize] = 0;
    }
    affinities(f, &reach, &block_start, &ranges, &wts, edges, aff);
    let (mut remat, base_only) = pre.remat.unwrap_or_else(|| remat_from_refs(options, f, &reach, &depth, cfg, refs, Some(&tab), remat_sc));
    // base + k is recomputed at its uses: the base must be live (hold its one value) at each of
    // them -- not over the whole range of the value (the cold-call split leaves the base a hole
    // at a call the value lives across). A base that is base + k itself is recomputed there too
    // (x64/arm64 base_disp fold the chain down to the first base with a location), so every base
    // of the chain must be live at the use: `v = w + 16, w = self + 0x2938` read v in a loop where
    // the split parked `self` in a copy (a hole) while w stayed live past the loop: the load used
    // `self`'s register, which the loop counter had taken (a game x64 fault at 0x2948).
    if remat.iter().any(|r| matches!(r, Remat::Offset(..))) {
        scratch_fill(ok, nv as usize, true);
        for (bi, b) in f.blocks.iter().enumerate() {
            if !reach[bi] {
                continue;
            }
            let k0 = tab.first[bi] as usize;
            for k in 0..=b.insts.len() {
                let p = if k < b.insts.len() { block_start[bi] + 2 * k as u32 + 1 } else { block_end[bi] - 1 };
                for &u in tab.uses(k0 + k) {
                    let mut at = u;
                    while let Remat::Offset(base, _) = remat[at as usize] {
                        // a frame address needs no live base: it is the frame's own register
                        if base_only[base.0 as usize] {
                            break;
                        }
                        if !ranges_has(ranges.of(base.0), p) {
                            ok[u as usize] = false;
                            break;
                        }
                        at = base.0;
                    }
                }
            }
        }
        for v in 0..nv as usize {
            if !ok[v] {
                remat[v] = Remat::No;
            }
        }
    }
    // copy coalescing: vregs joined by a copy (or an operation whose operand dies there) whose
    // live ranges never meet become one allocation unit, strongest pairs first. The copies
    // between them then cost nothing, whatever order the units are placed in.
    let is_cold = |v: u32| cold_temp.is_some_and(|mask| mask.get(v as usize) == Some(&true));
    let is_low = |v: u32| is_cold(v) || low.is_some_and(|mask| mask.get(v as usize) == Some(&true));
    scratch_ready(parent, nv as usize);
    parent.extend(0..nv);
    // merged units' ranges by dense index (no hashing during coalescing or placement)
    scratch_fill(merged_ix, nv as usize, u32::MAX);
    merged.reset(0);
    if (thorough || options.ra_quick_coalesce) && coalesce_on(options) {
        fn find(p: &mut [u32], mut x: u32) -> u32 {
            while p[x as usize] != x {
                let g = p[p[x as usize] as usize];
                p[x as usize] = g;
                x = g;
            }
            x
        }
        scratch_ready(pairs, (aff.e.len() / 2).max(8));
        for v in 0..nv {
            for &(u, w) in aff.of(v) {
                if v < u {
                    pairs.push((w, v, u));
                }
            }
        }
        let equal = equal_copies(options, f, &reach, &tab, &block_start, &ranges, &wts, &remat, refs);
        let eq_keys = add_equal_pairs(pairs, aff, equal);
        pairs.sort_unstable_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        // Only equal-copy and split-family checks need to enumerate a unit during merging.
        // Swap two links to join their cycles without copying either list.
        next.clear();
        if !eq_keys.is_empty() || origin.is_some() {
            scratch_ready(next, nv as usize);
            next.extend(0..nv);
        }
        if let Some(o) = origin {
            scratch_fill(kin, nv as usize, false);
            scratch_fill(kin_at, nv as usize, u32::MAX);
            for v in (0..nv).filter(|&v| o[v as usize] != u32::MAX) {
                kin[v as usize] = true;
                kin[origin_root(o, v) as usize] = true;
            }
        }
        for (k, &(_, a, b)) in pairs.iter().enumerate() {
            let (ra, rb) = (find(parent, a), find(parent, b));
            if ra == rb || f.vregs[ra as usize].cls() != f.vregs[rb as usize].cls() || remat[a as usize].is_some() || remat[b as usize].is_some() || remat[ra as usize].is_some() || remat[rb as usize].is_some() || is_low(a) || is_low(b) {
                continue;
            }
            let ia = merged_ix[ra as usize];
            let ib = merged_ix[rb as usize];
            let x = if ia != u32::MAX { merged.of(ia as usize) } else { ranges.of(ra) };
            let y = if ib != u32::MAX { merged.of(ib as usize) } else { ranges.of(rb) };
            if x.is_empty() || y.is_empty() {
                continue;
            }
            let disjoint = x[x.len() - 1].1 < y[0].0 || y[y.len() - 1].1 < x[0].0;
            // overlapping ranges join only for a copy of one value (equal_copies): wherever both
            // are live they hold the same bits. A value not yet in a unit joins its copy's unit
            // when it meets no other member there (`old = i` of a counter whose step `i = t`
            // already joined i and t: the register holds i wherever old is live)
            let lone_a = ra == a && ia == u32::MAX;
            let lone_b = rb == b && ib == u32::MAX;
            let only_meets = |root: u32, partner: u32, other: u32| {
                let mut u = root;
                loop {
                    if u != partner && ranges_meet(ranges.of(other), ranges.of(u)) { return false; }
                    u = next[u as usize];
                    if u == root { return true; }
                }
            };
            let same = !disjoint && !eq_keys.is_empty()
                && eq_keys.binary_search(&(a, b)).is_ok()
                && ((lone_a && lone_b) || (lone_a && only_meets(rb, b, a)) || (lone_b && only_meets(ra, a, b)));
            if !disjoint && !same && ranges_meet(x, y) {
                continue;
            }
            // A loop piece in one unit with its original, joined by their copy or through another
            // value, would take the original's low priority, and its spill. The copies between
            // them still make them prefer one register.
            if let Some(o) = origin {
                if kin[ra as usize] && kin[rb as usize] {
                    let mut u = ra;
                    loop {
                        kin_at[origin_root(o, u) as usize] = k as u32;
                        u = next[u as usize];
                        if u == ra { break; }
                    }
                    let mut u = rb;
                    let related = loop {
                        if kin_at[origin_root(o, u) as usize] == k as u32 { break true; }
                        u = next[u as usize];
                        if u == rb { break false; }
                    };
                    if related { continue; }
                }
                kin[ra as usize] |= kin[rb as usize];
            }
            // The common case is a short range joining a longer unit.
            // Keep the larger list's storage and insert only the new pieces.
            let dst = if ia == u32::MAX && ib == u32::MAX {
                let k = merged.push(ranges.of(ra));
                merged.insert(k, ranges.of(rb));
                k as u32
            } else if ib == u32::MAX || (ia != u32::MAX && x.len() >= y.len()) {
                if ib == u32::MAX { merged.insert(ia as usize, ranges.of(rb)) } else { merged.absorb(ia as usize, ib as usize) }
                ia
            } else {
                if ia == u32::MAX { merged.insert(ib as usize, ranges.of(ra)) } else { merged.absorb(ib as usize, ia as usize) }
                ib
            };
            merged_ix[ra as usize] = dst;
            merged_ix[rb as usize] = u32::MAX;
            if !next.is_empty() {
                next.swap(ra as usize, rb as usize);
            }
            parent[rb as usize] = ra;
        }
        if !merged.list.is_empty() {
            for v in 0..nv {
                parent[v as usize] = find(parent, v);
            }
        }
    }
    // Keep only non-root members, ascending by vreg for stable weight sums.
    // The fill cursors become start offsets by filling backwards.
    let units = merged.list.len();
    scratch_fill(mem_off, units + 1, 0u32);
    mem_v.clear();
    if units != 0 {
        for v in 0..nv {
            let p = parent[v as usize];
            if p != v {
                mem_off[merged_ix[p as usize] as usize] += 1;
            }
        }
        for k in 0..units {
            mem_off[k + 1] += mem_off[k];
        }
        scratch_fill(mem_v, mem_off[units] as usize, 0u32);
        for v in (0..nv).rev() {
            let p = parent[v as usize];
            if p != v {
                let at = &mut mem_off[merged_ix[p as usize] as usize];
                *at -= 1;
                mem_v[*at as usize] = v;
            }
        }
    }
    let (merged, mem_off, mem_v) = (&*merged, &*mem_off, &*mem_v);
    // Removing the root's index dissolves a unit that finds no register.
    let rng = |v: u32, ix: &[u32]| -> &[(u32, u32)] {
        let k = ix[v as usize];
        if k == u32::MAX { ranges.of(v) } else { merged.of(k as usize) }
    };
    let unit_members = |v: u32, ix: &[u32]| -> &[u32] {
        let k = ix[v as usize] as usize;
        if k == u32::MAX as usize { &[] } else { &mem_v[mem_off[k] as usize..mem_off[k + 1] as usize] }
    };
    // Compare the weights and first positions in the sort itself. Ties
    // take ascending vreg order, so register placement is deterministic.
    let direct = optimized && !crate::stats::opt_off(options, "-directimm");
    let pool_spill = optimized && remat_on(options) && !crate::stats::opt_off(options, "-poolspill");
    scratch_ready(order, nv as usize);
    for v in 0..nv {
        if parent[v as usize] != v || base_only[v as usize] { continue; }
        let Some(&(first, _)) = rng(v, &merged_ix).first() else { continue };
        let i = v as usize;
        if direct && use_count[i] == 1 && remat[i].is_some() && f.vregs[i].cls() == Cls::I {
            // A store can encode its literal, and a call materializes
            // constants directly into the final argument register.
            if (refs[i].stored && matches!(remat[i], Remat::Const(k) if (cfg.store_imm)(k)))
                || (refs[i].argument && refs[i].read_weight * 2.0 <= refs[i].weight) {
                continue;
            }
        }
        let (mut r, mut l) = (refs[i].weight, refs[i].len);
        for &u in unit_members(v, &merged_ix) {
            r += refs[u as usize].weight;
            l += refs[u as usize].len;
        }
        // Half weight per instruction to recompute a value (no store).
        let mut w = prio(r, l);
        if remat[v as usize].is_some() {
            w *= 0.5 * (cfg.remat_cost)(&remat[v as usize]) as f32;
        }
        if is_low(v) { w *= 1e-6; }
        order.push((w, first, v));
    }
    order.sort_unstable_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let entry_w = wts.first().copied().unwrap_or(1.0).max(1e-6);
    let half_entry = 0.5 * entry_w;
    let c_first = call_pos.first().copied().unwrap_or(u32::MAX);
    let c_last = call_pos.last().copied().unwrap_or(0);
    let remat_cross = !crate::stats::opt_off(options, "-rematcross");
    let call_spill = optimized && !crate::stats::opt_off(options, "-callspill");
    let mut preds_cache = pre.preds;
    let mut call_homes = None::<CallHomes>;
    // Count and weight the calls inside the actual segments, stopping once the decision is known.
    let cross_info = |r: &[(u32, u32)], exact: bool, budget: u32| -> (u32, bool, f32) {
        if call_pos.is_empty() || r.is_empty() || r.last().unwrap().1 <= c_first || r[0].0 >= c_last {
            return (0, false, 0.0);
        }
        let mut crossed = 0;
        let mut w = 0.0f32;
        let mut ci = 0;
        for &(a, b) in r {
            if b <= a + 1 || b <= c_first || a >= c_last {
                continue;
            }
            if ci < call_pos.len() && call_pos[ci] <= a {
                ci += 1;
                if ci < call_pos.len() && call_pos[ci] <= a {
                    ci += call_pos[ci..].partition_point(|p| *p <= a);
                }
            }
            while ci < call_pos.len() && call_pos[ci] < b {
                crossed += 1;
                w += call_w[ci];
                ci += 1;
                if !exact && w >= half_entry && crossed > budget {
                    return (crossed, false, w);
                }
            }
        }
        (crossed, crossed != 0 && w < half_entry, w)
    };
    let mut int_callee_mask = 0u32;
    for &c in &cfg.int_callee {
        int_callee_mask |= 1u32 << c;
    }
    let mut flt_callee_mask = 0u32;
    for &c in &cfg.flt_callee {
        flt_callee_mask |= 1u32 << c;
    }
    let mut loc = vec![Loc::None; nv as usize];
    let mut used_callee_int = Vec::new();
    let mut used_callee_flt = Vec::new();
    let mut used_callee_mask = 0u64;
    let mut spill_bytes = 0u32;
    let mut needs_save: Vec<u32> = Vec::new();
    let mut region_candidates = Vec::new();
    let no_callee: Vec<u8> = Vec::new();
    // dissolved unit parts take precedence over remaining `order` in O(1) without splicing `order`
    scratch_ready(pending_parts, 8);
    let mut oi = 0;
    while !pending_parts.is_empty() || oi < order.len() {
        let v = if let Some(p) = pending_parts.pop() {
            p
        } else {
            let x = order[oi].2;
            oi += 1;
            x
        };
        let r = rng(v, &merged_ix);
        let is_int = f.vregs[v as usize].cls() == Cls::I;
        let mv = unit_members(v, &merged_ix);
        let is_remat = remat[v as usize].is_some();
        let rcost = if is_remat { (cfg.remat_cost)(&remat[v as usize]) } else { 0 };
        let cheap_remat = is_remat && rcost <= 1;
        let single_remat = remat_cross && is_remat && mv.is_empty();
        let facts = &refs[v as usize];
        let spillable = call_spill && !is_remat && !is_cold(v) && mv.is_empty();
        let budget = if spillable { use_count[v as usize] } else { 0 };
        let (calls, cold_cross, cross_w) = cross_info(r, single_remat && !cheap_remat, budget);
        let crossing = calls != 0;
        let use_w = refs[v as usize].read_weight;
        // a recomputed value never pays for a call: no callee-saved register (push / pop on
        // every entry) and no saves around calls; it is recomputed after them instead
        if crossing && cheap_remat {
            loc[v as usize] = Loc::None;
            for &u in mv {
                loc[u as usize] = Loc::None;
            }
            continue;
        }
        // Cold-use remat constant crossing hot calls: avoid wasting even a callee-saved register.
        if crossing && single_remat && rcost <= 4 && (rcost as f32) * use_w < 0.5 * cross_w {
            loc[v as usize] = Loc::None;
            continue;
        }
        let (caller, callee, callee_mask) = if is_int { (&cfg.int_caller, &cfg.int_callee, int_callee_mask) } else { (&cfg.flt_caller, &cfg.flt_callee, flt_callee_mask) };
        // a vector crossing a call goes to a caller-saved register (saved/restored around
        // the call in 16 bytes): arm64's callee-saved d8-d15 keep only the low 64 bits
        let vec_cross = crossing && f.vregs[v as usize].cls().is_vec();
        let (callee, callee_mask) = if vec_cross { (&no_callee, 0u32) } else { (callee, callee_mask) };
        let base = if is_int { 0 } else { 32 };
        let cold = is_cold(v);
        let prefer_callee = crossing && !cold_cross && !callee.is_empty();
        let (first, second) = if prefer_callee { (callee, caller) } else { (caller, callee) };
        let mut pref = if hint_abi && !crossing { abi_pref[v as usize] } else { u8::MAX };
        if unit_abi && !crossing && pref == u8::MAX {
            // A call or return can name any member of a coalesced chain.
            for &u in mv {
                pref = abi_pref[u as usize];
                if pref != u8::MAX { break; }
            }
        }
        let abi_free = |c: usize| if unit_abi {
            !occ.overlaps_ranges(c, r)
        } else {
            !occ.overlaps_range(c, r[0].0, r[r.len() - 1].1)
        };
        let chosen = if cold {
            callee.iter().copied().find(|&c| used_callee_mask & (1u64 << (base + c as usize)) != 0
                && !occ.overlaps_ranges(base + c as usize, r))
        } else if pref != u8::MAX && caller.contains(&pref) && abi_free(base + pref as usize) {
            Some(pref)
        } else if mv.is_empty() && aff.of(v).is_empty() {
            first.iter().chain(second).copied().find(|&c| !occ.overlaps_ranges(base + c as usize, r))
        } else {
            // Cache overlap while comparing partners and the ordinary register pools.
            let (mut tested, mut free) = (0u32, 0u32);
            let mut is_free = |c: u8| {
                let bit = 1u32 << c;
                if tested & bit == 0 {
                    tested |= bit;
                    if !occ.overlaps_ranges(base + c as usize, r) { free |= bit; }
                }
                free & bit != 0
            };
            // Keep the strongest free partner directly. Strict comparisons
            // preserve ties in root, member, then partner order.
            let mut placed = false;
            let mut best = None::<(u8, f32)>;
            let mut saved_caller = None::<(u8, f32)>;
            let mut ahead = None::<(u32, f32)>;
            for m in std::iter::once(v).chain(mv.iter().copied()) {
                for &(u, w) in aff.of(m) {
                    let u = parent[u as usize];
                    if u == v { continue; }
                    let c = match loc[u as usize] {
                        Loc::Reg(c) if is_int => c,
                        Loc::Flt(c) if !is_int && !(vec_cross && (flt_callee_mask & (1u32 << c)) != 0) => c,
                        Loc::None if !placed && f.vregs[u as usize].cls() == f.vregs[v as usize].cls() => {
                            if ahead.is_none_or(|x| w > x.1) { ahead = Some((u, w)); }
                            continue;
                        }
                        _ => continue,
                    };
                    placed = true;
                    // A partner's caller-saved register across a hot call
                    // loses to any free callee-saved register.
                    let slot = if prefer_callee && callee_mask & (1u32 << c) == 0 { &mut saved_caller } else { &mut best };
                    if slot.is_none_or(|x| w > x.1) && is_free(c) { *slot = Some((c, w)); }
                }
            }
            let mut chosen = best.map(|x| x.0);
            if !placed {
                if let Some((u, _)) = ahead {
                    // With no partner placed, prefer a register that can also hold the strongest one.
                    let ru = rng(u, &merged_ix);
                    chosen = first.iter().chain(second).copied().find(|&c| (!prefer_callee || callee_mask & (1u32 << c) != 0)
                        && is_free(c) && !occ.overlaps_ranges(base + c as usize, ru));
                }
            }
            chosen.or_else(|| first.iter().copied().find(|&c| is_free(c)))
                .or_else(|| saved_caller.map(|x| x.0))
                .or_else(|| second.iter().copied().find(|&c| is_free(c)))
        };
        // Reloads after calls can run more often than the value's reads. Reading
        // its slot directly is then cheaper, and the loop splitter and region
        // windows still serve its hot subranges. The reloads must not be fewer
        // sites either: a path estimate can misjudge a single block. Reads
        // that never run leave only the size to compare.
        let chosen = chosen.filter(|&c| {
            if !spillable || calls < budget || callee_mask & (1u32 << c) != 0 {
                return true;
            }
            let homes = call_homes.get_or_insert_with(|| CallHomes::new(f, &reach, &tab, &block_start, &remat));
            let preds = preds_cache.get_or_insert_with(|| preds_of(f, &reach));
            let runs = freq.filter(|x| x.len() == nb).unwrap_or(&wts);
            let cost = homes.cost(v, r, preds, &block_start, &call_pos, runs);
            let hotter = cost.reload_w > cost.read_w && cost.reloads >= cost.reads;
            let smaller = cost.read_w == 0.0 && cost.reloads > cost.reads;
            !(hotter || smaller)
        });
        if chosen.is_none() {
            if !mv.is_empty() {
                // dissolve: the root and its members take their turns now, heaviest first, each its own
                // unit again (a member's partners are then found where they are placed: a loop piece and
                // its step's temporary share a register after their spilled original left the unit)
                scratch_ready(parts, mv.len() + 1);
                parts.extend_from_slice(mv);
                parts.push(v);
                merged_ix[v as usize] = u32::MAX;
                for &u in parts.iter() {
                    parent[u as usize] = u;
                }
                let priority = |u: u32| prio(refs[u as usize].weight, refs[u as usize].len);
                parts.sort_by(|a, b| priority(*b).partial_cmp(&priority(*a)).unwrap_or(std::cmp::Ordering::Equal));
                for &u in parts.iter().rev() {
                    if !ranges.of(u).is_empty() {
                        pending_parts.push(u);
                    }
                }
                continue;
            }
        }
        // Remat beats caller-saved call save/reload when recomputing at uses is no costlier than crossing calls.
        if let Some(c) = chosen {
            if crossing && single_remat && rcost <= 4 && (callee_mask & (1u32 << c)) == 0 && (rcost as f32) * use_w <= cross_w {
                loc[v as usize] = Loc::None;
                continue;
            }
        }
        // A hoisted pool load competes at full priority. If it loses,
        // reload directly from the pool instead of copying it to a slot.
        if chosen.is_none() && pool_spill && !is_remat && facts.defs == 1 && !facts.param && facts.max_depth > 0 {
            let b = block_start.partition_point(|&s| s < facts.def_pos) - 1;
            let k = ((facts.def_pos - block_start[b]) / 2 - 1) as usize;
            match f.blocks.insts(b)[k] {
                Inst::Addr(_, a) if is_int && SymClass::of(cfg.sym_class, a.id) != SymClass::Domain => {
                    remat[v as usize] = Remat::Addr(a);
                    continue;
                }
                Inst::Fconst(_, bits, w) if cfg.fconst_remat && f.vregs[v as usize].cls() == if w { Cls::F64 } else { Cls::F32 } => {
                    remat[v as usize] = Remat::FConst(bits, w);
                    continue;
                }
                _ => {}
            }
        }
        let l = match chosen {
            Some(c) => {
                occ.insert_ranges(base + c as usize, r);
                if (callee_mask & (1u32 << c)) != 0 {
                    let bit = 1u64 << (base + c as usize);
                    if used_callee_mask & bit == 0 {
                        used_callee_mask |= bit;
                        if is_int {
                            used_callee_int.push(c);
                        } else {
                            used_callee_flt.push(c);
                        }
                    }
                } else if crossing {
                    needs_save.push(v);
                    needs_save.extend_from_slice(mv);
                }
                if is_int {
                    Loc::Reg(c)
                } else {
                    Loc::Flt(c)
                }
            }
            // a dear recomputation (several instructions per use) spills instead: one load per use;
            // a 2-insn ALU remat beats a stack spill + reload (zero frame bytes, zero L1D load port).
            None if cheap_remat || (single_remat && rcost <= 2) => Loc::None,
            None => {
                // A region needs a free register over all the pieces in a
                // block. For a local integer we just tried all of them and
                // occupancy only grows. Cold temporaries tried a subset.
                if thorough && is_int && use_count[v as usize] != 0 {
                    let first = block_end.partition_point(|&z| z < r[0].0);
                    if cold || r.last().unwrap().1 > block_end[first] { region_candidates.push(v); }
                }
                // vectors: 16-aligned offsets (backends address slots downwards)
                spill_bytes = grow_spill(spill_bytes, f.vregs[v as usize].cls());
                Loc::Stack(spill_bytes as i32)
            }
        };
        loc[v as usize] = l;
        for &u in mv {
            loc[u as usize] = l;
        }
    }
    // RELAX_RA_TRACE=<fn suffix>: why each value spilled (weight, length, unit) and which
    // allocated values hold each register over its ranges
    let trace = trace_on(f);
    if trace {
        let mut weight = vec![0f32; nv as usize];
        for &(w, _, v) in order.iter() { weight[v as usize] = w; }
        for v in 0..nv as usize {
            if !matches!(loc[v], Loc::Stack(_)) {
                continue;
            }
            let is_int = f.vregs[v].cls() == Cls::I;
            let r = rng(v as u32, &merged_ix);
            let len: u32 = r.iter().map(|(a, b)| b - a + 1).sum();
            let unit = unit_members(v as u32, &merged_ix).len();
            let mut by: Vec<String> = Vec::new();
            let regs: Vec<u8> = if is_int { cfg.int_caller.iter().chain(cfg.int_callee.iter()).copied().collect() } else { cfg.flt_caller.iter().chain(cfg.flt_callee.iter()).copied().collect() };
            for c in regs {
                let at = if is_int { Loc::Reg(c) } else { Loc::Flt(c) };
                let hold: Vec<String> = (0..nv as usize).filter(|&u| loc[u] == at && ranges_meet(rng(u as u32, &merged_ix), r)).map(|u| format!("v{}({:.3})", u, weight[u])).collect();
                by.push(format!("{}{}:{}", if is_int { "r" } else { "f" }, c, hold.join("+")));
            }
            eprintln!("ra-spill {} v{} w={:.3} refs={:.2} len={} unit={} ranges={} | {}", f.name(), v, weight[v], refs[v].weight, len, unit, r.len(), by.join(" "));
        }
    }
    for v in 0..nv as usize {
        if !matches!(loc[v], Loc::None) {
            remat[v] = Remat::No;
        }
    }
    scratch_in(&mut remat_sc.base_only, base_only);
    give_place_scratch(sc);
    PlacedAlloc { f, reach, tab, trace, live_in, preds_cache, loops_all_cache: pre.loops_all, block_start, block_end, ranges, wts, depth, call_pos, call_entries, use_count, occ, loc, used_callee_int, used_callee_flt, spill_bytes, needs_save, region_candidates, remat, start, end, origin }
}

/// The reloads a value needs in a caller-saved register, against the reads of a stack home:
/// their sites and how often they run.
#[derive(Default)]
struct CallHomeCost {
    reloads: u32,
    reload_w: f32,
    reads: u32,
    read_w: f32,
}

/// The references of each value in position order, built when a placement first weighs a
/// caller-saved register against a stack home. A call is followed by a reload only when some path
/// reads the register before the next call or definition (redundant_saves), so a run of calls
/// reloads once. Alternative arms share the frequency of the path into them. Stores are left out:
/// either home stores a value at most once per definition.
struct CallHomes {
    off: Vec<u32>,
    /// keys of the reads and definitions
    at: Vec<u32>,
    /// the value whose events a block holds / whose reload is read past a block's end
    held: Vec<u32>,
    read_after: Vec<u32>,
    events: Vec<u32>,
    work: Vec<u32>,
}

impl CallHomes {
    // Keys keep position order: an instruction's reads, its call, its definitions.
    fn read(p: u32) -> u32 { 4 * p }
    fn call(p: u32) -> u32 { 4 * p + 1 }
    fn def(p: u32) -> u32 { 4 * p + 2 }

    fn new(f: &Func, reach: &[bool], tab: &OpTab, block_start: &[u32], remat: &[Remat]) -> Self {
        let mut refs: Vec<(u32, u32)> = Vec::with_capacity(tab.ops.len() + tab.defs.len());
        for (bi, b) in f.blocks.iter().enumerate() {
            if !reach[bi] { continue; }
            let k0 = tab.first[bi] as usize;
            for k in 0..=b.insts.len() {
                let p = block_start[bi] + 2 * k as u32 + 1;
                for &u in tab.uses(k0 + k) {
                    let mut u = u;
                    refs.push((u, Self::read(p)));
                    // recomputing base + k reads the base
                    while let Remat::Offset(base, _) = remat[u as usize] {
                        u = base.0;
                        refs.push((u, Self::read(p)));
                    }
                }
                if k < b.insts.len() {
                    refs.extend(tab.defs(k0 + k).iter().map(|&d| (d, Self::def(p))));
                }
            }
        }
        let nv = f.vregs.len();
        let mut off = vec![0u32; nv + 1];
        for &(v, _) in &refs { off[v as usize] += 1; }
        for v in 0..nv { off[v + 1] += off[v]; }
        let mut at = vec![0u32; refs.len()];
        for &(v, key) in refs.iter().rev() {
            off[v as usize] -= 1;
            at[off[v as usize] as usize] = key;
        }
        let nb = f.blocks.len();
        Self { off, at, held: vec![u32::MAX; nb], read_after: vec![u32::MAX; nb], events: Vec::new(), work: Vec::new() }
    }

    fn cost(&mut self, v: u32, r: &[(u32, u32)], preds: &PredGraph, block_start: &[u32], call_pos: &[u32], w: &[f32]) -> CallHomeCost {
        self.events.clear();
        self.events.extend_from_slice(&self.at[self.off[v as usize] as usize..self.off[v as usize + 1] as usize]);
        for &(a, b) in r {
            let from = call_pos.partition_point(|p| *p <= a);
            self.events.extend(call_pos[from..].iter().take_while(|p| **p < b).map(|&p| Self::call(p)));
        }
        self.events.sort_unstable();
        self.events.dedup();
        let block = |key: u32| block_start.partition_point(|&s| s <= key / 4) - 1;
        let mut last = usize::MAX;
        for &key in &self.events {
            let b = block(key);
            if b != last {
                last = b;
                self.held[b] = v;
                if key % 4 == 0 { self.work.push(b as u32); }
            }
        }
        while let Some(b) = self.work.pop() {
            for &p in &preds[b as usize] {
                if std::mem::replace(&mut self.read_after[p as usize], v) != v && self.held[p as usize] != v {
                    self.work.push(p);
                }
            }
        }
        let mut cost = CallHomeCost::default();
        for (i, &key) in self.events.iter().enumerate() {
            let b = block(key);
            match key % 4 {
                0 => { cost.reads += 1; cost.read_w += w[b]; }
                1 => {
                    let reload = match self.events.get(i + 1) {
                        Some(&next) if block(next) == b => next % 4 == 0,
                        _ => self.read_after[b] == v,
                    };
                    if reload { cost.reloads += 1; cost.reload_w += w[b]; }
                }
                _ => {}
            }
        }
        cost
    }
}

/// A complete block-local lifetime of a spilled scalar. The split allocator
/// can give this definition and its reads their own register-backed vreg.
struct FloatDef {
    block: usize,
    def: usize,
    last: usize,
    v: u32,
    reg: u8,
}

fn finalize_alloc(options: &relax_session::Options, placed: PlacedAlloc<'_>, cfg: &RegConfig, thorough: bool, mut float_defs: Option<&mut Vec<FloatDef>>) -> Alloc {
    pass_checkpoint();
    let PlacedAlloc { f, reach, tab, trace, live_in, mut preds_cache, mut loops_all_cache, block_start, block_end, ranges, wts, depth, call_pos, call_entries, use_count, mut occ, mut loc, mut used_callee_int, mut used_callee_flt, mut spill_bytes, needs_save, region_candidates, remat, start, end, origin } = placed;
    let nv = f.vregs.len() as u32;
    let nb = f.blocks.len();
    // spill slots shared along copies: a copy between two spilled values whose live ranges
    // never meet puts both in one slot, so the copy is no code at all (call-crossing splits of a
    // value that spilled anyway were a load + store per copy: shape's apply_forward moved values
    // between slots around every call)
    if thorough && slot_share_on(options) && spill_bytes > 0 {
        let mut pairs: Vec<(f32, i32, i32)> = Vec::new();
        for (bi, b) in f.blocks.iter().enumerate() {
            if !reach[bi] || !b.may_have(op::MOV) {
                continue;
            }
            for i in b.insts {
                if let Inst::Mov(d, s2) = i {
                    let (cd, cs) = (f.cls(*d), f.cls(*s2));
                    if cd.spill_bytes() != cs.spill_bytes() {
                        continue;
                    }
                    if let (Loc::Stack(a), Loc::Stack(b2)) = (loc[d.0 as usize], loc[s2.0 as usize]) {
                        if a != b2 {
                            pairs.push((wts[bi], a, b2));
                        }
                    }
                }
            }
        }
        if !pairs.is_empty() {
            pairs.sort_unstable_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
            let nslots = (spill_bytes as usize >> 3) + 1;
            let mut involved = vec![false; nslots];
            for &(_, a, b2) in &pairs {
                involved[a as usize >> 3] = true;
                involved[b2 as usize >> 3] = true;
            }
            let mut sc = place_scratch();
            let slot_r = &mut sc.merged;
            slot_r.reset(nslots);
            for v in 0..nv as usize {
                if let Loc::Stack(o) = loc[v] {
                    let si = o as usize >> 3;
                    if involved[si] {
                        slot_r.insert(si, ranges.of(v as u32));
                    }
                }
            }
            let mut to: Vec<i32> = (0..nslots).map(|i| (i << 3) as i32).collect();
            let root = |to: &[i32], mut o: i32| {
                while to[o as usize >> 3] != o {
                    o = to[o as usize >> 3];
                }
                o
            };
            let mut any_merged = false;
            for (_, a, b2) in pairs {
                let (ra, rb) = (root(&to, a), root(&to, b2));
                if ra == rb {
                    continue;
                }
                let (ia, ib) = (ra as usize >> 3, rb as usize >> 3);
                if ranges_meet(slot_r.of(ia), slot_r.of(ib)) {
                    continue;
                }
                slot_r.absorb(ia, ib);
                to[ib] = ra;
                any_merged = true;
            }
            give_place_scratch(sc);
            if any_merged {
                for l in loc.iter_mut() {
                    if let Loc::Stack(o) = *l {
                        let r = root(&to, o);
                        if r != o {
                            *l = Loc::Stack(r);
                        }
                    }
                }
            }
        }
    }
    // a loop piece that still spills uses its original's slot: the copies between them become
    // no-ops (both hold the same value wherever both are live: the piece lives inside its loop
    // only, where the original is dead when the piece is redefined, as every exit copies back)
    // only between slots no other vreg uses (coalescing may have put several vregs in one slot,
    // and another member of the original's unit can be live where the piece is)
    if let (Some(origin), true) = (origin, spill_bytes > 0) {
        let mut slot_users = vec![0u32; (spill_bytes as usize >> 3) + 1];
        for l in &loc {
            if let Loc::Stack(o) = l {
                slot_users[*o as usize >> 3] += 1;
            }
        }
        for v in 0..f.vregs.len() {
            let o = origin[v];
            if o != u32::MAX {
                let mut root = o;
                while origin[root as usize] != u32::MAX {
                    root = origin[root as usize];
                }
                if let (Loc::Stack(y), Loc::Stack(x)) = (loc[v], loc[root as usize]) {
                    if !f.vregs[v].cls().is_vec() && slot_users[x as usize >> 3] == 1 && slot_users[y as usize >> 3] == 1 {
                        loc[v] = Loc::Stack(x);
                    }
                }
            }
        }
    }
    // spill slots shared by live range: values that are never live at once take one slot.
    // Every spilled value had a slot of its own, so baseline frames carried one 8-byte cell per
    // spill (a large app's recursive type parser: ~800 bytes of parse_type's frame)
    if slot_share_on(options) && spill_bytes > 0 {
        let reuse_large = thorough && !f.baseline() && !crate::stats::opt_off(options, "-spillheap");
        spill_bytes = pack_spill_slots(f, &mut loc, &ranges, &start, spill_bytes, reuse_large);
    }
    let has_spills = spill_bytes != 0;
    // Values in caller-saved registers across calls are stored / reloaded around
    // every call strictly inside their ranges -- except a call whose result goes to the value's
    // register (the value itself redefined, `x = f(x)` in a loop: its ranges touch at the call
    // and merge; or a copy coalesced with it): the reload, after the result is in place, would
    // overwrite the result (FUZZ 5b89fad58bb77d74)
    let mut saves = ra_scratch(|s| scratch_out(&mut s.saves, 8));
    let mut repeated_save = false;
    // A saved value keeps its assigned register for its entire live range, even
    // between an omitted restore and the next save. A second save of that register
    // while the first value is live can only store the same bits. This includes a
    // preheader save: its operand is live on the incoming edge to the loop.
    let share = slot_share_on(options);
    let mut cells = [[0i32; 32]; 5];
    for v in needs_save {
        let cls = f.vregs[v as usize].cls();
        let mut private = 0;
        let slot = if share {
            match loc[v as usize] {
                Loc::Reg(r) => &mut cells[0][r as usize],
                Loc::Flt(r) => {
                    let bank = match cls { Cls::V128 => 2, Cls::V256 => 3, Cls::V512 => 4, _ => 1 };
                    &mut cells[bank][r as usize]
                }
                _ => unreachable!(),
            }
        } else { &mut private };
        let mut saved = false;
        for (a, b) in ranges.of(v) {
            // the calls strictly inside (a, b) (call_pos is sorted)
            let from = call_pos.partition_point(|p| *p <= *a);
            for (&p, &k) in call_pos[from..].iter().zip(&call_entries[from..]) {
                if p >= *b {
                    break;
                }
                if tab.defs(k as usize).iter().any(|&d| loc[d as usize] == loc[v as usize]) {
                    continue;
                }
                repeated_save |= saved;
                saved = true;
                if *slot == 0 {
                    spill_bytes = grow_spill(spill_bytes, cls);
                    *slot = spill_bytes as i32;
                }
                saves.push((p, (VReg(v), *slot)));
            }
        }
    }
    let mut saves = {
        let l = PosLists::from_entries(&mut saves);
        ra_scratch(|s| scratch_in(&mut s.saves, saves));
        l
    };
    // A single save of a value outside loops has no earlier store to reuse.
    let can_repeat = !saves.is_empty() && (repeated_save || depth.iter().any(|d| *d != 0));
    // lazily compute predecessors once across redundant_saves, region_windows_alloc and dead_spill_stores
    let (save_skip, restore_skip, mut entry_saves) = if thorough && can_repeat && !crate::stats::opt_off(options, "-saveskip") {
        let preds = preds_cache.get_or_insert_with(|| preds_of(f, &reach));
        let hoist = (!crate::stats::opt_off(options, "-savehoist")).then_some(SaveHoist { block_end: &block_end, ranges: &ranges, wts: &wts });
        redundant_saves(f, &reach, preds, &mut loops_all_cache, &tab, &block_start, &saves, &remat, hoist)
    } else {
        Default::default()
    };
    if cfg.pair_cells && share && !crate::stats::opt_off(options, "-savepair") {
        pair_save_cells(&loc, &cells, &block_start, &wts, &mut saves, &mut entry_saves, &save_skip, &restore_skip);
    }
    // Save slots alone do not qualify. Only remats the block builder can load
    // (not a folded slot base or offset) need a walk in a spill-free function.
    let (mut any_int_win, mut any_flt_win) = (false, false);
    if thorough && windows_on(options) {
        if crate::stats::opt_off(options, "-winskip") {
            (any_int_win, any_flt_win) = (true, cfg.float_windows);
        } else {
            for (v, &home) in loc.iter().enumerate() {
                match (home, f.vregs[v].cls()) {
                    (Loc::Stack(_), Cls::I) => any_int_win = true,
                    (Loc::None, Cls::I) => any_int_win |= matches!(remat[v], Remat::Const(_) | Remat::Addr(_) | Remat::FnAddr(_)),
                    (Loc::Stack(_), _) => any_flt_win |= cfg.float_windows,
                    (Loc::None, _) => any_flt_win |= cfg.float_windows && matches!(remat[v], Remat::FConst(..) | Remat::VConst(_)),
                    _ => {}
                }
                if any_int_win && (any_flt_win || !cfg.float_windows) {
                    break;
                }
            }
        }
    }
    // region windows (O3): a spilled int value used in many blocks once each (a loop-carried
    // value whose register some short temporary holds somewhere in the loop) gets a register
    // over the blocks where one is free over its whole live part: blocks it enters live and does
    // not redefine, with no call over it for a caller-saved register. Such a block loads the value
    // at its start only when a predecessor is not in the region (the slot stays its home, as for
    // windows); one whose predecessors all hold it in the register loads nothing.
    let mut chained: Vec<(u32, u32, u32, u8)> = Vec::new();
    let mut region_windows: Vec<(u32, u32, u32, u8)> = Vec::new();
    let mut regions = Regions::default();
    if any_int_win && !region_candidates.is_empty() && !crate::stats::opt_off(options, "-regionwin") {
        // RELAX_OPT=-defregion: regions leave out blocks that redefine the value;
        // -edgeload: entry loads stay at the region block's start
        let (dr, el) = (!crate::stats::opt_off(options, "-defregion"), !crate::stats::opt_off(options, "-edgeload"));
        region_windows_alloc(f, trace, &reach, &mut preds_cache, &depth, &tab, &block_start, &block_end, &ranges, &wts, &loc, region_candidates, &call_pos, cfg, &used_callee_int, &mut occ, &mut region_windows, &mut chained, &mut regions, dr, el);
    }
    // spill windows (O3): a spilled int value's runs of >= 2 uses inside a block take a
    // register free over the run in the final occupancy -- one load instead of one per use.
    // Recomputed constants and addresses too (one recomputation instead of one per use), except
    // as the value of a store that writes the constant directly (RegConfig::store_imm)
    let mut windows: Vec<(u32, u32, u32, u8)> = Vec::new();
    // windows that start at the value's definition: entered with the value in the register (no load)
    let mut def_wins: Vec<(u32, u32, u32, u8)> = Vec::new();
    let def_windows = !crate::stats::opt_off(options, "-defwin");

    if any_int_win || any_flt_win {
        let regs: Vec<u8> = cfg.int_caller.iter().chain(used_callee_int.iter()).copied().collect();
        let mut callee_mask = 0u32;
        for &c in &used_callee_int {
            callee_mask |= 1u32 << c;
        }
        // float / vector windows (RegConfig::float_windows): runs of >= 2 uses of a spilled (or
        // recomputed constant) float value in instructions that read it through the emitter's
        // float operand path, in a float register free over the run
        let fregs: Vec<u8> = cfg.flt_caller.iter().chain(used_callee_flt.iter()).copied()
            .filter(|&r| any_flt_win && float_window_reg(options, r)).collect();
        let fsimple = |i: &Inst| {
            any_flt_win
                && matches!(
                    i,
                    Inst::FBin(..) | Inst::FUnary(..) | Inst::FCmp(..) | Inst::FMulAdd(..) | Inst::Store(..) | Inst::StoreX(..) | Inst::VStore(..) | Inst::VStoreX(..) | Inst::VX(..) | Inst::Sel(..) | Inst::SelCmp(..) | Inst::Conv(..) | Inst::VSplat(..) | Inst::VExtract(..) | Inst::VInsert(..) | Inst::VSel(..) | Inst::VFma(..) | Inst::Mov(..)
                )
        };
        let fwin = |v: usize| f.vregs[v].cls() != Cls::I && (matches!(loc[v], Loc::Stack(_)) || (loc[v] == Loc::None && matches!(remat[v], Remat::FConst(..) | Remat::VConst(_))));
        let simple = |i: &Inst| matches!(i, Inst::IBin(..) | Inst::IBinI(..) | Inst::ICmp(..) | Inst::ICmpI(..) | Inst::Load(..) | Inst::Store(..) | Inst::LoadX(..) | Inst::StoreX(..) | Inst::Conv(..) | Inst::Mov(..));
        let has_call_in = |lo: u32, hi: u32| -> bool {
            let k = call_pos.partition_point(|&p| p < lo);
            k < call_pos.len() && call_pos[k] <= hi
        };
        // blocks heaviest first: hot runs get the free registers first
        let mut bo: Vec<usize> = (0..nb).filter(|b| reach[*b] && f.blocks.insts(*b).len() >= 4).collect();
        bo.sort_by(|a, b| wts[*b].partial_cmp(&wts[*a]).unwrap_or(std::cmp::Ordering::Equal));
        let (mut runs, [mut done, mut ddone, mut fdone]) = ra_scratch(|s| {
            let mut at = scratch_out(&mut s.win_at, nv as usize);
            at.resize(nv as usize, 0);
            (WinRuns { at, open: scratch_out(&mut s.win_open, 8) }, s.win_done.each_mut().map(|d| scratch_out(d, 8)))
        });
        let float_def_windows = any_flt_win && def_windows && split_on(options) && float_defs.is_some() && !crate::stats::opt_off(options, "-fdefwin");
        let is_int = |v: u32| f.vregs[v as usize].cls() == Cls::I;
        for bi in bo {
            let b = f.blocks.at(bi);
            let n = b.insts.len();
            let lim = n - 2;
            // a closed run by its kind; one that can become no window is dropped
            let mut closed = |r: WinRun| {
                if r.count >= if r.def == NO_DEF { 2 } else { 1 } {
                    if !is_int(r.v) { &mut fdone } else if r.def == NO_DEF { &mut done } else { &mut ddone }.push(r);
                }
            };
            for ii in 0..lim {
                let i = &b.insts[ii];
                if matches!(i, any_call!()) {
                    runs.close_all(&mut closed);
                    continue;
                }
                let k = tab.first[bi] as usize + ii;
                let ds = tab.defs(k);
                if fsimple(i) {
                    for &u in tab.uses(k) {
                        if fwin(u as usize) && !ds.contains(&u) {
                            runs.read(u, ii as u32);
                        }
                    }
                }
                if any_int_win && simple(i) {
                    let stored = match i {
                        Inst::Store(_, _, _, s2) | Inst::StoreX(_, _, _, _, _, s2) => match remat[s2.0 as usize] {
                            Remat::Const(k) if loc[s2.0 as usize] == Loc::None && (cfg.store_imm)(k) => Some(s2.0),
                            _ => None,
                        },
                        _ => None,
                    };
                    for &u in tab.uses(k) {
                        let uv = u as usize;
                        let rm = loc[uv] == Loc::None && matches!(remat[uv], Remat::Const(_) | Remat::Addr(_) | Remat::FnAddr(_)) && stored != Some(u);
                        if (matches!(loc[uv], Loc::Stack(_)) || rm) && f.vregs[uv].cls() == Cls::I && !ds.contains(&u) {
                            runs.read(u, ii as u32);
                        }
                    }
                } else if !runs.open.is_empty() {
                    // another instruction kind reads its operands its own way: no integer run that
                    // starts at a definition passes it
                    for &u in tab.uses(k) {
                        if runs.get(u).is_some_and(|r| r.def != NO_DEF) && is_int(u) {
                            runs.close(u).map(&mut closed);
                        }
                    }
                }
                for &d in ds {
                    runs.close(d).map(&mut closed);
                }
                // emitters that compute a result into def_i's register and store it home (fin_i)
                let defines_via_def_i = matches!(i, Inst::Load(Mem::Int(..), ..) | Inst::LoadX(Mem::Int(..), ..) | Inst::IBin(..) | Inst::IBinI(..) | Inst::Conv(Conv::IntToInt(_), ..));
                let defines_via_def_f = float_def_windows && matches!(i,
                    Inst::FBin(..) | Inst::FUnary(..) | Inst::FMulAdd(..)
                    | Inst::Load(Mem::F32 | Mem::F64, ..) | Inst::LoadX(Mem::F32 | Mem::F64, ..)
                    | Inst::Conv(Conv::IntToF(..) | Conv::F32ToF64 | Conv::F64ToF32, ..));
                if def_windows && (defines_via_def_i || defines_via_def_f) && ds.len() == 1 {
                    let d = ds[0];
                    if matches!(loc[d as usize], Loc::Stack(_)) && !tab.uses(k).contains(&d) {
                        match f.vregs[d as usize].cls() {
                            Cls::I if defines_via_def_i => { runs.start(d, ii as u32); }
                            Cls::F32 | Cls::F64 if defines_via_def_f => { runs.start(d, ii as u32); }
                            _ => {}
                        }
                    }
                }
            }
            runs.close_all(&mut closed);
            // (stable: one value's equal runs stay in block order)
            fdone.sort_by_key(|r| (Reverse(r.count), r.v));
            for us in fdone.drain(..) {
                let (v, di) = (us.v, us.def);
                let z = block_start[bi] + 2 * us.last + 1;
                if let (true, Some(pieces)) = (di != NO_DEF, float_defs.as_deref_mut()) {
                    // A partial window still needs a store home. Split only a
                    // whole segment, so the emitter can use def_f directly and
                    // no read outside this window can observe the old slot.
                    let a = block_start[bi] + 2 * di + 2;
                    let a0 = if di > 0 { a.saturating_sub(5) } else { a - 1 };
                    if ranges.of(v).binary_search(&(a, z)).is_ok() {
                        if let Some(&reg) = fregs.iter().find(|&&r| !occ.overlaps_range(32 + r as usize, a0, z)) {
                            occ.insert_range(32 + reg as usize, a0, z);
                            pieces.push(FloatDef { block: bi, def: di as usize, last: us.last as usize, v, reg });
                            continue;
                        }
                    }
                }
                if us.count < 2 {
                    continue;
                }
                let a = block_start[bi] + 2 * us.first;
                // free over the previous instruction too (fused pairs read their operands at the
                // second instruction)
                let a0 = if us.first > 0 { a - 2 } else { a };
                for &c in &fregs {
                    if occ.overlaps_range(32 + c as usize, a0, z) {
                        continue;
                    }
                    occ.insert_range(32 + c as usize, a0, z);
                    windows.push((v, a + 1, z, c));
                    break;
                }
            }
            ddone.sort_by_key(|r| (Reverse(r.count), r.v));
            for us in ddone.drain(..) {
                let (v, di) = (us.v, us.def);
                if regions.holds(v, bi as u32) {
                    continue;
                }
                let a = block_start[bi] + 2 * di + 2; // the definition
                let z = block_start[bi] + 2 * us.last + 1;
                // free over the defining instruction's operands and the one before it too (deferred
                // fused compares read at the next instruction); saturating: the entry block's second
                // instruction has a = 4 (a - 5 wrapped to u32::MAX and indexed far past the bit set:
                // an app's kernels, compute's x64 fuzzers)
                let a0 = if di > 0 { a.saturating_sub(5) } else { a - 1 };
                let has_call = !call_pos.is_empty() && has_call_in(a0, z);
                for &c in &regs {
                    if has_call && (callee_mask & (1u32 << c)) == 0 {
                        continue;
                    }
                    if occ.overlaps_range(c as usize, a0, z) {
                        continue;
                    }
                    occ.insert_range(c as usize, a0, z);
                    def_wins.push((v, a, z, c));
                    break;
                }
            }
            done.sort_by_key(|r| (Reverse(r.count), r.v));
            for us in done.drain(..) {
                let v = us.v;
                if regions.holds(v, bi as u32) {
                    continue;
                }
                let a = block_start[bi] + 2 * us.first; // just before the first use
                let z = block_start[bi] + 2 * us.last + 1;
                // the register must also be free over the previous instruction: the emitters defer
                // a folded load / fused compare into the next instruction, which then reads operands
                // whose ranges ended at the previous one -- after this window's load at its start
                let a0 = if us.first > 0 { a - 2 } else { a };
                // no call strictly inside for a caller-saved register (runs hold no calls, but be safe)
                let has_call = !call_pos.is_empty() && a + 1 <= z.saturating_sub(1) && has_call_in(a + 1, z - 1);
                for &c in &regs {
                    if has_call && (callee_mask & (1u32 << c)) == 0 {
                        continue;
                    }
                    if occ.overlaps_range(c as usize, a0, z) {
                        continue;
                    }
                    occ.insert_range(c as usize, a0, z);
                    windows.push((v, a + 1, z, c));
                    break;
                }
            }
        }
        ra_scratch(|s| {
            scratch_in(&mut s.win_at, runs.at);
            scratch_in(&mut s.win_open, runs.open);
            for (slot, d) in s.win_done.iter_mut().zip([done, ddone, fdone]) {
                scratch_in(slot, d);
            }
        });
    }
    // a value whose every read is served by its def window (a short temporary that spilled: def +
    // a few uses in one block) needs no store home either. RELAX_OPT=-defstore: only region
    // values' stores are checked
    let defstore = !crate::stats::opt_off(options, "-defstore");
    windows.extend(region_windows);
    // RELAX_OPT=-exitstore: region values' stores stay at their definitions
    let (store_skip, exit_stores) = if thorough && windows_on(options) && (!regions.is_empty() || (defstore && !def_wins.is_empty())) && !crate::stats::opt_off(options, "-storeskip") {
        let sink = (!crate::stats::opt_off(options, "-exitstore")).then_some(SinkStores { ranges: &ranges, wts: &wts });
        dead_spill_stores(f, &reach, &mut preds_cache, &tab, &block_start, &block_end, &loc, &regions, &windows, &chained, if defstore { &def_wins } else { &[] }, &use_count, cfg.defers, sink)
    } else {
        Default::default()
    };
    chained.extend(def_wins);
    if tab.asm { asm_callee_writes(f, cfg, &mut used_callee_int, &mut used_callee_flt); }
    if trace {
        eprintln!("ra-windows {}: {} windows, {} def windows/chained, {} dead stores, {} exit stores", f.name(), windows.len(), chained.len(), store_skip.len(), exit_stores.values_flat().len());
    }
    let mut al = Alloc { loc, used_callee_int, used_callee_flt, spill_bytes, block_start, block_end, saves, start, end, uses: use_count, remat, windows, chained, save_skip, restore_skip, store_skip, exit_stores, entry_saves, copy_reg: Default::default() };
    if thorough && has_spills && !crate::stats::opt_off(options, "-copyreuse") {
        let floats = cfg.float_windows && windows_on(options) && !crate::stats::opt_off(options, "-fcopy");
        al.copy_reg = if crate::stats::opt_off(options, "-copycache") {
            let reach = reachable(f);
            let tab = OpTab::new(f, &reach);
            copy_reuse_with_live_in(options, f, &al, &reach, &tab, None, floats)
        } else {
            copy_reuse_with_live_in(options, f, &al, &reach, &tab, Some(&live_in), floats)
        };
        if floats {
            // Float operands use the window map. The copy already holds the
            // value at this read, so this one-position window needs no load.
            for ((p, v), r) in al.copy_reg.iter() {
                if f.vregs[v as usize].cls() != Cls::I {
                    al.chained.push((v, p, p, r));
                }
            }
        }
    }
    give_placement(reach, tab, call_pos, call_entries, occ);
    al
}

/// RELAX_RA_TRACE=<fn name suffix>: the allocation as the emitter reads it (locations,
/// call saves and their skips, windows), one line each -- for reading a miscompile
/// next to its machine code.
pub fn trace_alloc(f: &Func, al: &Alloc) {
    if !trace_on(f) {
        return;
    }
    let mut o = format!("ra-alloc {}:\n{}", f.name(), f.dump());
    for (v, l) in al.loc.iter().enumerate() {
        if !matches!(l, Loc::None) || al.remat[v].is_some() {
            o.push_str(&format!("  v{} {:?} {:?} [{}, {}]\n", v, l, al.remat[v], al.start[v], al.end[v]));
        }
    }
    for (p, list) in al.saves.iter() {
        let sv: Vec<String> = list.iter().map(|(v, o2)| format!("v{}@{}{}{}", v.0, o2, if al.save_skip.contains(&(p, v.0)) { " nosave" } else { "" }, if al.restore_skip.contains(&(p, v.0)) { " norestore" } else { "" })).collect();
        o.push_str(&format!("  call @{}: {}\n", p, sv.join(", ")));
    }
    for w in &al.windows {
        o.push_str(&format!("  window v{} [{}, {}] r{}\n", w.0, w.1, w.2, w.3));
    }
    for w in &al.chained {
        o.push_str(&format!("  chained v{} [{}, {}] r{}\n", w.0, w.1, w.2, w.3));
    }
    for (p, v) in al.store_skip.iter() {
        o.push_str(&format!("  store_skip @{} v{}\n", p, v));
    }
    for (p, st) in al.entry_saves.iter() {
        for (v, slot) in st {
            o.push_str(&format!("  entry_save @{} v{}@{}\n", p, v.0, slot));
        }
    }
    for (p, st) in al.exit_stores.iter() {
        for (v, r) in st {
            o.push_str(&format!("  exit_store @{} v{} r{}\n", p, v, r));
        }
    }
    o.push_str(&format!("  blocks {:?}\n", al.block_start));
    eprint!("{}", o);
}

/// Whether the allocation checker runs (`+checkra` in the options or RELAX_OPT): then every
/// finding fails the function's compile (`check_or_fail`) -- the checker is a gate, not a log.
pub fn check_on(options: &relax_session::Options) -> bool {
    crate::stats::opt_off(options, "+checkra") || crate::stats::opt_env_off("+checkra")
}

/// `check_alloc`, fatal: Err with every finding. `copies`: the emitter serves reads from
/// copy_reuse's registers (it runs copy_reuse: env.opt_regs || f.full), so the check does too.
pub fn check_or_fail(options: &relax_session::Options, f: &Func, cfg: &RegConfig, al: &Alloc, copies: bool) -> Result<(), String> {
    let empty = PosVregRegs::default();
    let copy_reg = if copies { &al.copy_reg } else { &empty };
    let bad = check_alloc(options, f, cfg, al, copy_reg);
    if bad.is_empty() {
        return Ok(());
    }
    Err(format!("{}: the register allocation check failed ({} findings):\n{}", f.name(), bad.len(), bad.join("\n")))
}

/// Reachable blocks in reverse postorder and their ranks for forward dataflow.
fn forward_order(f: &Func, reach: &[bool]) -> (Vec<u32>, Vec<u32>) {
    let nb = f.blocks.len();
    let mut rpo: Vec<u32> = Vec::with_capacity(nb);
    let mut rpo_rank = vec![u32::MAX; nb];
    {
        let mut seen = vec![false; nb];
        let mut dfs: Vec<(u32, bool)> = vec![(0, false)];
        while let Some((b, done)) = dfs.pop() {
            if done {
                rpo.push(b);
            } else if reach[b as usize] && !seen[b as usize] {
                seen[b as usize] = true;
                dfs.push((b, true));
                for t in f.blocks[b as usize].term.succs(&f.ops) {
                    if reach[t as usize] && !seen[t as usize] {
                        dfs.push((t, false));
                    }
                }
            }
        }
        rpo.reverse();
        for (i, &b) in rpo.iter().enumerate() {
            rpo_rank[b as usize] = i as u32;
        }
    }
    (rpo, rpo_rank)
}

/// RELAX_OPT=+checkra: symbolic check of an allocation, as the emitter carries it out. A
/// forward dataflow over which values each register (integer r0..r31, float / vector f0..f31) and
/// each stack slot (spill homes, call save slots) holds. At a join, intersect the locations
/// of each value over the incoming paths on which that value may be defined:
/// - a definition sets its register, or its home slot -- unless Alloc::store_skip drops that
///   store -- and the register of a window starting right after it, and makes every other copy
///   of the value stale (non-SSA RIR: a location holds v only with v's latest value); a
///   same-location copy (a move, or an integer cast emitted as one) adds its result to what the
///   location holds, and every location holding its source holds it too; a cast that extends is a
///   fresh value;
/// - clobbers and calls empty registers; a call's saves copy the register into the save slot
///   (save_skip: the slot is left as it is) and its restores -- after its results are in place,
///   as the emitter orders them -- copy the slot back (restore_skip: the register stays empty);
/// - a window's start loads its register from the home slot (a recomputed value: the value
///   itself), chained windows load nothing; an exit store (Alloc::exit_stores) copies the
///   region's register into the home slot at its block's start;
/// - no two parameters arrive in one location;
/// - every read must find its value where the emitter reads it: its register, the window or the
///   copy_reuse register serving the read, or else its home slot; a store into a slot (a save)
///   must find the value in the register it stores.
/// - a move between two values sharing a slot emits nothing (no read; d is in the slot when its
///   source is).
/// Not modelled: reads the emitter defers to the next instruction (RegConfig::defers) are checked
/// at their own position. Returns one line per violation.
pub fn check_alloc(options: &relax_session::Options, f: &Func, cfg: &RegConfig, al: &Alloc, copy_reg: &PosVregRegs) -> Vec<String> {
    let mut out = Vec::new();
    let nb = f.blocks.len();
    let reach = reachable(f);
    // register index: integer r -> r, float / vector x -> 32 + x
    const NR: usize = 64;
    let loc_reg = |l: Loc| -> Option<usize> {
        match l {
            Loc::Reg(c) => Some(c as usize),
            Loc::Flt(x) => Some(32 + x as usize),
            _ => None,
        }
    };
    let is_int = |v: u32| f.vregs[v as usize].cls() == Cls::I;
    // a window's register: its class names the bank
    let win_idx = |v: u32, r: u8| if is_int(v) { r as usize } else { 32 + r as usize };
    // windows by value (loaded and chained), loads by start position
    let mut win_of: FxHashMap<u32, Vec<(u32, u32, usize)>> = FxHashMap::default();
    let mut win_load: FxHashMap<u32, Vec<(u32, usize)>> = FxHashMap::default();
    let mut def_win: FxHashMap<(u32, u32), usize> = FxHashMap::default();
    for &(v, a, z, r) in &al.windows {
        let ri = win_idx(v, r);
        win_of.entry(v).or_default().push((a, z, ri));
        win_load.entry(a).or_default().push((v, ri));
        def_win.insert((a, v), ri);
    }
    for &(v, a, z, r) in &al.chained {
        let ri = win_idx(v, r);
        win_of.entry(v).or_default().push((a, z, ri));
        def_win.insert((a, v), ri);
    }
    let in_win = |v: u32, p: u32| -> Option<usize> { win_of.get(&v)?.iter().find(|w| w.0 <= p && p <= w.1).map(|w| w.2) };
    // the copies: a Mov, or an integer cast both emitters emit as a plain move (its upper bits
    // nobody reads, or its source zero above fewer bits: x64 / arm64 conv, the condition
    // equal_copies coalesces by); any other cast extends, a fresh value
    let any_cast = f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::Conv(Conv::IntToInt(_), ..))));
    let (low, zero) = if any_cast {
        let low = crate::passes::low_bits_only(options, f);
        let zero = crate::passes::zero_above(options, f, &low);
        (low, zero)
    } else {
        (Vec::new(), Vec::new())
    };
    let copy_of = |i: &Inst| -> Option<(VReg, VReg)> {
        match *i {
            Inst::Mov(d, s2) => Some((d, s2)),
            Inst::Conv(Conv::IntToInt(it), d, s2) if low[d.0 as usize] || crate::passes::cast_is_move(zero[s2.0 as usize], it) => Some((d, s2)),
            _ => None,
        }
    };
    let mut caller = [false; NR];
    for &r in &cfg.int_caller {
        caller[r as usize] = true;
    }
    for &x in &cfg.flt_caller {
        caller[32 + x as usize] = true;
    }
    #[derive(Clone, PartialEq)]
    struct St {
        reg: Vec<Vec<u32>>,
        slot: std::collections::BTreeMap<i32, Vec<u32>>,
        may: Vec<u64>,
    }
    impl St {
        #[inline]
        fn slot_has(&self, o: i32, v: u32) -> bool {
            self.slot.get(&o).map_or(false, |s| s.contains(&v))
        }
        #[inline]
        fn has_may(&self, v: u32) -> bool {
            self.may[v as usize / 64] & (1u64 << (v % 64)) != 0
        }
        #[inline]
        fn set_may_to(&mut self, v: u32, val: bool) {
            let bit = 1u64 << (v % 64);
            if val {
                self.may[v as usize / 64] |= bit;
            } else {
                self.may[v as usize / 64] &= !bit;
            }
        }

        fn store_reg(&mut self, o: i32, ri: usize) {
            if self.reg[ri].is_empty() {
                self.slot.remove(&o);
            } else {
                self.slot.insert(o, self.reg[ri].clone());
            }
        }
    }
    let mut state_in: Vec<Option<St>> = vec![None; nb];
    let nvw = f.vregs.len().div_ceil(64);
    let mut entry = St { reg: vec![Vec::new(); NR], slot: Default::default(), may: vec![0; nvw] };
    for p in &f.params {
        entry.set_may_to(p.vreg.0, true);
        let held = match al.loc[p.vreg.0 as usize] {
            Loc::Stack(o) => entry.slot.entry(o).or_default(),
            l => match loc_reg(l) {
                Some(c) => &mut entry.reg[c],
                None => continue,
            },
        };
        // the prologue writes both: one is lost
        if let Some(other) = held.first() {
            out.push(format!("ra-check {}: parameters v{} and v{} both arrive in {:?}", f.name(), other, p.vreg.0, al.loc[p.vreg.0 as usize]));
        }
        held.push(p.vreg.0);
    }
    state_in[0] = Some(entry);
    // where a read of u is served: (the value, its location); recomputed bases + k follow to the base
    let home_of = |mut u: u32| -> Option<(u32, Loc)> {
        for _ in 0..8 {
            match (al.loc[u as usize], al.remat[u as usize]) {
                (Loc::None, Remat::Offset(b, _)) => u = b.0,
                (Loc::None, _) => return None,
                (l, _) => return Some((u, l)),
            }
        }
        None
    };
    let step_dd = |dd: &mut [u64], i: &Inst| {
        if let Some((d, s2)) = copy_of(i) {
            if d == s2 {
                return;
            }
            let s_def = match home_of(s2.0) {
                Some((sv, _)) => dd[sv as usize / 64] & (1u64 << (sv % 64)) != 0,
                None => al.remat[s2.0 as usize].is_some(),
            };
            let bit = 1u64 << (d.0 % 64);
            if s_def {
                dd[d.0 as usize / 64] |= bit;
            } else {
                dd[d.0 as usize / 64] &= !bit;
            }
            return;
        }
        for_defs(&f.ops, i, |v| dd[v.0 as usize / 64] |= 1u64 << (v.0 % 64));
    };
    let (mut us, mut ds) = (Vec::new(), Vec::new());
    let mut tu = Vec::new();
    // values defined on every path to a block start (a value read where some path never defined
    // it holds anything: RIR leaves such reads on infeasible paths, and coalescing shares registers
    // with them): must-analysis by intersection
    let mut defd: Vec<Option<Vec<u64>>> = vec![None; nb];
    {
        let mut e = vec![0u64; nvw];
        for p in &f.params {
            e[p.vreg.0 as usize / 64] |= 1 << (p.vreg.0 % 64);
        }
        defd[0] = Some(e);
        let mut wl: Vec<usize> = vec![0];
        while let Some(bi) = wl.pop() {
            let Some(mut d) = defd[bi].clone() else { continue };
            for i in f.blocks.insts(bi) {
                step_dd(&mut d, i);
            }
            for t in f.blocks[bi].term.succs(&f.ops) {
                let t = t as usize;
                if !reach[t] {
                    continue;
                }
                let ch = match &mut defd[t] {
                    None => {
                        defd[t] = Some(d.clone());
                        true
                    }
                    Some(o) => {
                        let mut ch = false;
                        for w in 0..nvw {
                            let x = o[w] & d[w];
                            ch |= x != o[w];
                            o[w] = x;
                        }
                        ch
                    }
                };
                if ch {
                    wl.push(t);
                }
            }
        }
    }
    let mut reported = FxHashSet::default();
    let name = |r: usize| if r < 32 { format!("r{}", r) } else { format!("f{}", r - 32) };
    // Solve the defining-path facts before checking any reads, including
    // loop headers whose entry and backedge carry different definitions.
    let mut transfer = |bi: usize, mut st: St, check: bool, out: &mut Vec<String>| {
        let mut dd = defd[bi].clone().unwrap_or_else(|| vec![0u64; nvw]);
        let b = f.blocks.at(bi);
        let n = b.insts.len();
        let bs = al.block_start[bi];
        let kill = |st: &mut St, m: u64| {
            let mut m = m;
            while m != 0 {
                let r = m.trailing_zeros() as usize;
                m &= m - 1;
                st.reg[r].clear();
            }
        };
        // a read of u at p: Some(description of where it looked and what it found) when it misses
        let miss = |st: &St, u: u32, p: u32| -> Option<(u32, String)> {
            let (v, l) = home_of(u)?;
            let at_reg = |r: usize| if st.reg[r].contains(&v) { None } else { Some((v, format!("{} holding {:?}", name(r), st.reg[r]))) };
            match l {
                Loc::Stack(o) => {
                    if let Some(r) = in_win(v, p) {
                        return at_reg(r);
                    }
                    if let Some(r) = copy_reg.get(&(p, v)) {
                        return at_reg(if is_int(v) { r as usize } else { 32 + r as usize });
                    }
                    if st.slot_has(o, v) {
                        None
                    } else {
                        Some((v, format!("slot {} holding {:?}", o, st.slot.get(&o).cloned().unwrap_or_default())))
                    }
                }
                l => at_reg(loc_reg(l)?),
            }
        };
        let read_held = |st: &St, v: u32, p: u32| -> Vec<u32> {
            match al.loc[v as usize] {
                Loc::Stack(o) => {
                    if let Some(r) = in_win(v, p) {
                        st.reg[r].clone()
                    } else if let Some(r) = copy_reg.get(&(p, v)) {
                        st.reg[if is_int(v) { r as usize } else { 32 + r as usize }].clone()
                    } else {
                        st.slot.get(&o).cloned().unwrap_or_default()
                    }
                }
                l => loc_reg(l).map(|r| st.reg[r].clone()).unwrap_or_default(),
            }
        };
        let report = |reported: &mut FxHashSet<(u32, u32)>, u: u32, p: u32, what: &str, st: &St, out: &mut Vec<String>| {
            if let Some((v, found)) = miss(st, u, p) {
                if st.has_may(v) && reported.insert((p, v)) {
                    // how the read value was defined (diagnosing the checker)
                    let mut defs = String::new();
                    for (b2, blk) in f.blocks.iter().enumerate() {
                        for (k, i) in blk.insts.iter().enumerate() {
                            let mut is = false;
                            for_defs(&f.ops, i, |d| is |= d.0 == v);
                            if is {
                                defs.push_str(&format!(" | v{} def b{}:{} {:?}", v, b2, k, i));
                            }
                        }
                    }
                    out.push(format!("ra-check {}: {} of v{} (via v{}) at {} (b{} +{}) reads {}{}", f.name(), what, v, u, p, bi, p - bs, found, defs));
                }
            }
        };
        // The emitters read the terminator's operands at the position of the block's last
        // instruction, after it ran, and x64 those of a compare fused into the branch at the
        // position of the instruction before it, after that one ran (copy_reuse): a copy register
        // serving a read at that position must hold the value then too
        let (_, ne) = branch_compare(&f.ops, b, &al.uses);
        let fused = n >= 2 && ne + 1 == n;
        let late_read = |reported: &mut FxHashSet<(u32, u32)>, u: u32, q: u32, st: &St, out: &mut Vec<String>| {
            let Some((v, Loc::Stack(_))) = home_of(u) else { return };
            if in_win(v, q).is_some() {
                return;
            }
            let Some(r) = copy_reg.get(&(q, v)) else { return };
            let ri = if is_int(v) { r as usize } else { 32 + r as usize };
            if check && !st.reg[ri].contains(&v) && st.has_may(v) && reported.insert((q, v)) {
                out.push(format!("ra-check {}: branch read of v{} (via v{}) through the copy register at {} (b{}) reads {} holding {:?}", f.name(), v, u, q, bi, name(ri), st.reg[ri]));
            }
        };
        // exit stores: the region's register -> the home slot, at the block's start (before
        // anything else) and before its terminator
        let exit_store = |st: &mut St, reported: &mut FxHashSet<(u32, u32)>, out: &mut Vec<String>, p: u32| {
            for &(v, r) in al.exit_stores.get(&p).into_iter().flatten() {
                let Loc::Stack(o) = al.loc[v as usize] else { continue };
                let ri = r as usize;
                if check && !st.reg[ri].contains(&v) && st.has_may(v) && reported.insert((p, v)) {
                    out.push(format!("ra-check {}: exit store of v{} at {} (b{}) stores {} holding {:?}", f.name(), v, p, bi, name(ri), st.reg[ri]));
                }
                st.store_reg(o, ri);
            }
        };
        exit_store(&mut st, &mut reported, out, bs);
        for ii in 0..=n {
            let p = if ii < n { bs + 2 * ii as u32 + 1 } else { al.block_end[bi] - 1 };
            if ii == n {
                exit_store(&mut st, &mut reported, out, p);
                for &(v, o) in al.entry_saves.get(&p).into_iter().flatten() {
                    let Some(ri) = loc_reg(al.loc[v.0 as usize]) else { continue };
                    if check && !st.reg[ri].contains(&v.0) && st.has_may(v.0) && reported.insert((p, v.0)) {
                        out.push(format!("ra-check {}: preheader save of v{} at {} (b{}) stores {} holding {:?}", f.name(), v.0, p, bi, name(ri), st.reg[ri]));
                    }
                    st.store_reg(o, ri);
                }
            }
            // window loads: the home slot into the register (a recomputed value: itself)
            if let Some(ls) = win_load.get(&p) {
                for &(v, ri) in ls {
                    st.reg[ri] = match al.loc[v as usize] {
                        Loc::Stack(o) => st.slot.get(&o).cloned().unwrap_or_default(),
                        _ => {
                            st.set_may_to(v, true);
                            vec![v]
                        }
                    };
                }
            }
            if ii == n {
                if !check { break; }
                term_uses(&f.ops, &b.term, &mut tu);
                for &u in &tu {
                    report(&mut reported, u.0, p, "terminator read", &st, out);
                    if n > 0 && !fused {
                        late_read(&mut reported, u.0, bs + 2 * (n - 1) as u32 + 1, &st, out);
                    }
                }
                break;
            }
            let i = &b.insts[ii];
            uses_defs(&f.ops, i, &mut us, &mut ds);
            if check && fused && ii + 1 == n {
                for u in &us {
                    late_read(&mut reported, u.0, p - 2, &st, out);
                }
            }
            // a move between values sharing a slot (pieces of one split value) emits nothing: no
            // read, no store -- d is in the slot only when its source is
            let slot_mov = matches!(*i, Inst::Mov(d, s2) if matches!(al.loc[d.0 as usize], Loc::Stack(_)) && al.loc[d.0 as usize] == al.loc[s2.0 as usize]);
            for u in &us {
                if check && !slot_mov {
                    report(&mut reported, u.0, p, &format!("read by {:?}", i), &st, out);
                }
            }
            if let Some(cl) = cfg.clobbers {
                kill(&mut st, cl(options, f, i));
            }
            if is_call_position(&f.ops, i) {
                let saves = al.saves.get(&p);
                // the saves: register -> save slot before the call (save_skip: the slot is kept)
                for &(v, o) in saves.into_iter().flatten() {
                    let Some(ri) = loc_reg(al.loc[v.0 as usize]) else { continue };
                    if !al.save_skip.contains(&(p, v.0)) {
                        if check && !st.reg[ri].contains(&v.0) && st.has_may(v.0) && reported.insert((p, v.0)) {
                            out.push(format!("ra-check {}: save of v{} at {} (b{} +{}) stores {} holding {:?}", f.name(), v.0, p, bi, p - bs, name(ri), st.reg[ri]));
                        }
                        st.store_reg(o, ri);
                    }
                }
                for r in 0..NR {
                    if caller[r] {
                        st.reg[r].clear();
                    }
                }
            }
            // (a cast emitted as a move is a copy; one that extends is a fresh value, even in its
            // operand's register)
            let noop_mov = matches!(
                *i,
                Inst::Mov(d, s2) if !matches!(al.loc[d.0 as usize], Loc::None) && al.loc[d.0 as usize] == al.loc[s2.0 as usize]
            );
            let same = copy_of(i);
            // Pre-write source metadata for copies (`d != s2`).
            let copy_info: Option<(VReg, VReg, bool, bool, Vec<u32>, Option<Vec<u32>>)> = match same {
                Some((dv, s2)) if s2 != dv => {
                    let (s2_may, s2_valid, src_held) = if noop_mov {
                        (st.has_may(s2.0), false, Vec::new())
                    } else if al.loc[s2.0 as usize] == Loc::None {
                        match home_of(s2.0) {
                            None => {
                                let ok = al.remat[s2.0 as usize].is_some();
                                (ok, ok, Vec::new())
                            }
                            Some((sv, _)) => {
                                let m = st.has_may(sv);
                                (m, m && miss(&st, s2.0, p).is_none(), Vec::new())
                            }
                        }
                    } else {
                        let m = st.has_may(s2.0);
                        let held = read_held(&st, s2.0, p);
                        let v = m && held.contains(&s2.0);
                        (m, v, held)
                    };
                    let mov_eq = if !noop_mov && s2_valid && dd[s2.0 as usize / 64] & (1u64 << (s2.0 % 64)) != 0 {
                        let mut eq = vec![s2.0];
                        for h in st.reg.iter().chain(st.slot.values()) {
                            if h.contains(&s2.0) {
                                for &x in h {
                                    if x != dv.0 && !eq.contains(&x) {
                                        eq.push(x);
                                    }
                                }
                            }
                        }
                        Some(eq)
                    } else {
                        None
                    };
                    Some((dv, s2, s2_may, s2_valid, src_held, mov_eq))
                }
                _ => None,
            };
            for d in &ds {
                if same == Some((*d, *d)) {
                    if !matches!(*i, Inst::Mov(..)) {
                        if let Loc::Stack(o) = al.loc[d.0 as usize] {
                            let held = read_held(&st, d.0, p);
                            if !al.store_skip.contains(&(p, d.0)) {
                                if held.is_empty() {
                                    st.slot.remove(&o);
                                } else {
                                    st.slot.insert(o, held.clone());
                                }
                            }
                            if let Some(&ri) = def_win.get(&(p + 1, d.0)) {
                                st.reg[ri] = held;
                            }
                        }
                    }
                    continue;
                }
                for r in st.reg.iter_mut() {
                    r.retain(|x| *x != d.0);
                }
                for s3 in st.slot.values_mut() {
                    s3.retain(|x| *x != d.0);
                }
                let l = al.loc[d.0 as usize];
                if let Some((dv, s2, s2_may, s2_valid, ref src_held, ref mov_eq)) = copy_info {
                    if dv == *d {
                        st.set_may_to(d.0, s2_may);
                        if noop_mov {
                            // No hardware read/write: `d` aliases `s2` only where `s2` actually lives.
                            if s2_may {
                                for h in st.reg.iter_mut().chain(st.slot.values_mut()) {
                                    if h.contains(&s2.0) && !h.contains(&d.0) {
                                        h.push(d.0);
                                    }
                                }
                            }
                        } else {
                            let mut new_held: Vec<u32> = src_held.iter().copied().filter(|&x| x != d.0).collect();
                            if s2_valid {
                                new_held.push(d.0);
                                if let Some(eq) = mov_eq {
                                    for &x in eq {
                                        if !new_held.contains(&x) {
                                            new_held.push(x);
                                        }
                                    }
                                }
                            }
                            match l {
                                Loc::Stack(o) => {
                                    if !al.store_skip.contains(&(p, d.0)) {
                                        if new_held.is_empty() {
                                            st.slot.remove(&o);
                                        } else {
                                            st.slot.insert(o, new_held.clone());
                                        }
                                    }
                                    if let Some(&ri) = def_win.get(&(p + 1, d.0)) {
                                        st.reg[ri] = new_held;
                                    }
                                }
                                l => {
                                    if let Some(c) = loc_reg(l) {
                                        st.reg[c] = new_held;
                                    }
                                }
                            }
                            if s2_valid && s2_may {
                                for h in st.reg.iter_mut().chain(st.slot.values_mut()) {
                                    if h.contains(&s2.0) && !h.contains(&d.0) {
                                        h.push(d.0);
                                    }
                                }
                            }
                        }
                        continue;
                    }
                }
                // Non-copy definition: fresh value.
                st.set_may_to(d.0, true);
                match l {
                    Loc::Stack(o) => {
                        if !al.store_skip.contains(&(p, d.0)) {
                            st.slot.insert(o, vec![d.0]);
                        }
                        if let Some(&ri) = def_win.get(&(p + 1, d.0)) {
                            st.reg[ri] = vec![d.0];
                        }
                    }
                    l => {
                        if let Some(c) = loc_reg(l) {
                            st.reg[c] = vec![d.0];
                        }
                    }
                }
            }
            step_dd(&mut dd, i);
            if matches!(i, any_call!()) {
                // the restores, after the results are in place (the emitter's order): save
                // slot -> register (restore_skip: the register stays empty; equal copies sharing
                // the register are restored together)
                for &(v, o) in al.saves.get(&p).into_iter().flatten() {
                    let Some(ri) = loc_reg(al.loc[v.0 as usize]) else { continue };
                    if !al.restore_skip.contains(&(p, v.0)) {
                        st.reg[ri] = st.slot.get(&o).cloned().unwrap_or_default();
                    }
                }
            }
        }
        st
    };
    // Visit dirty blocks in RPO sweeps. Merge all latches into a dispatch
    // header before walking its arms again. Each may bit rises at most once.
    // Once set, the incoming locations of that value only shrink.
    let (order, _) = forward_order(f, &reach);
    let mut dirty = vec![false; nb];
    dirty[0] = true;
    let mut pending = 1;
    for &b in order.iter().cycle() {
        let bi = b as usize;
        if !dirty[bi] {
            continue;
        }
        dirty[bi] = false;
        pending -= 1;
        let st = transfer(bi, state_in[bi].as_ref().unwrap().clone(), false, &mut out);
        for t in f.blocks[bi].term.succs(&f.ops) {
            let t = t as usize;
            if !reach[t] {
                continue;
            }
            let changed = match &mut state_in[t] {
                None => {
                    state_in[t] = Some(st.clone());
                    true
                }
                Some(old) => {
                    let mut ch = false;
                    // IMPORTANT: run steps 1–3 BEFORE updating `old.may` in step 4.
                    for r in 0..NR {
                        let before = old.reg[r].len();
                        old.reg[r].retain(|&v| !st.has_may(v) || st.reg[r].contains(&v));
                        ch |= old.reg[r].len() != before;
                        for &v in &st.reg[r] {
                            if !old.has_may(v) && !old.reg[r].contains(&v) {
                                old.reg[r].push(v);
                                ch = true;
                            }
                        }
                    }
                    let mut drop = Vec::new();
                    for (&o, vs) in old.slot.iter_mut() {
                        let before = vs.len();
                        match st.slot.get(&o) {
                            Some(s) => vs.retain(|&v| !st.has_may(v) || s.contains(&v)),
                            None => vs.retain(|&v| !st.has_may(v)),
                        }
                        ch |= vs.len() != before;
                        if vs.is_empty() {
                            drop.push(o);
                        }
                    }
                    for o in drop {
                        old.slot.remove(&o);
                    }
                    for (&o, s) in &st.slot {
                        for &v in s {
                            if !old.has_may(v) {
                                let e = old.slot.entry(o).or_default();
                                if !e.contains(&v) {
                                    e.push(v);
                                    ch = true;
                                }
                            }
                        }
                    }
                    for w in 0..nvw {
                        let x = old.may[w] | st.may[w];
                        ch |= x != old.may[w];
                        old.may[w] = x;
                    }
                    ch
                }
            };
            if changed && !dirty[t] {
                dirty[t] = true;
                pending += 1;
            }
        }
        if pending == 0 {
            break;
        }
    }
    for (bi, st) in state_in.into_iter().enumerate() {
        if let Some(st) = st {
            transfer(bi, st, true, &mut out);
        }
    }
    out
}

/// What redundant_saves needs to hoist saves out of loops.
struct SaveHoist<'a> {
    block_end: &'a [u32],
    ranges: &'a Ranges,
    wts: &'a [f32],
}

/// Saves around calls that need no store or no load (Alloc::save_skip / restore_skip): forward,
/// a value's save slot is clean after a save until the value is redefined (paths meet by
/// intersection); backward, a restore is needed only when the register is read before it is
/// redefined -- by a use or by a later save that stores (paths meet by union). A value live
/// across a run of calls (lookup_local: five values around 18 calls) is then stored once and
/// loaded only where it is used. A use of a recomputed base + k (Remat::Offset) reads its base's
/// register.
///
/// A loop entered through a preheader meets a clean latch with a dirty entry, so the first save of
/// each pass stores again although nothing changed the value since the last one (a loop-invariant
/// value: every pass). With `hoist`, such a value is stored once in the preheader
/// (Alloc::entry_saves) where the saves that makes redundant in the loop run more often than the
/// preheader. Outer loops first: what an outer preheader made clean an inner one finds so.
fn redundant_saves(f: &Func, reach: &[bool], preds: &PredGraph, loops_all_cache: &mut Option<Vec<(u32, Vec<bool>)>>, tab: &OpTab, block_start: &[u32], saves: &PosLists<(VReg, i32)>, remat: &[Remat], hoist: Option<SaveHoist<'_>>) -> (PosVregSet, PosVregSet, PosLists<(VReg, i32)>) {
    let mut skip_s: Vec<u64> = Vec::new();
    let mut skip_r: Vec<u64> = Vec::new();
    // (preheader terminator position, value, save slot) in the order they are chosen
    let mut entry: Vec<(u32, (VReg, i32))> = Vec::new();
    let done = |skip_s: Vec<u64>, skip_r: Vec<u64>, entry: Vec<(u32, (VReg, i32))>| (PosVregSet::from_keys(skip_s), PosVregSet::from_keys(skip_r), PosLists::from_entries(entry));
    if saves.is_empty() {
        return done(skip_s, skip_r, entry);
    }
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    // Dense index per saved vreg (u32::MAX if never saved), plus per-block CSR of save entries:
    // (call pos, vreg, slot, dense save idx, local forward state: 0=from entry, 1=always clean, 2=never clean)
    let mut v2s = vec![u32::MAX; nv];
    let mut k = 0usize;
    let mut save_off = vec![0u32; nb + 1];
    let mut save_entries: Vec<(u32, u32, i32, u32, u8)> = Vec::with_capacity(saves.values_flat().len());
    let mut cur_b = 0usize;
    // Ascending call positions are in (block, inst) order: block_start is monotonic.
    for (p, list) in saves.iter() {
        while cur_b + 1 < nb && block_start[cur_b + 1] <= p {
            save_off[cur_b + 1] = save_entries.len() as u32;
            cur_b += 1;
        }
        if !reach[cur_b] {
            continue;
        }
        for &(v, slot) in list {
            let mut si = v2s[v.0 as usize];
            if si == u32::MAX {
                si = k as u32;
                v2s[v.0 as usize] = si;
                k += 1;
            }
            save_entries.push((p, v.0, slot, si, 0));
        }
    }
    for b in cur_b + 1..=nb {
        save_off[b] = save_entries.len() as u32;
    }
    if k == 0 {
        return done(skip_s, skip_r, entry);
    }
    let w = (k + 63) / 64;
    #[inline]
    fn set(s: &mut [u64], i: usize) {
        s[i >> 6] |= 1u64 << (i & 63);
    }
    #[inline]
    fn clr(s: &mut [u64], i: usize) {
        s[i >> 6] &= !(1u64 << (i & 63));
    }
    #[inline]
    fn get(s: &[u64], i: usize) -> bool {
        (s[i >> 6] >> (i & 63)) & 1 != 0
    }
    // Single linear pass to precompute per-block forward (gen, kill) bitsets AND each save's
    // block-local clean state (0 = depends on block entry, 1 = saved earlier in block, 2 = defined earlier).
    let mut fwd_gen = vec![0u64; nb * w];
    let mut fwd_kill = vec![0u64; nb * w];
    for bi in 0..nb {
        if !reach[bi] {
            continue;
        }
        let k0 = tab.first[bi] as usize;
        let g = &mut fwd_gen[bi * w..(bi + 1) * w];
        let kl = &mut fwd_kill[bi * w..(bi + 1) * w];
        let s0 = save_off[bi] as usize;
        let s1 = save_off[bi + 1] as usize;
        if s0 == s1 {
            // fast path: no saves in this block, only record kills of saved vregs
            for &d in tab.block_defs(bi, f.blocks.insts(bi).len()) {
                let si = v2s[d as usize];
                if si != u32::MAX {
                    set(kl, si as usize);
                }
            }
        } else {
            let mut sj = s0;
            for ii in 0..f.blocks.insts(bi).len() {
                let p = block_start[bi] + 2 * ii as u32 + 1;
                while sj < s1 && save_entries[sj].0 == p {
                    let si = save_entries[sj].3 as usize;
                    save_entries[sj].4 = if get(g, si) {
                        1
                    } else if get(kl, si) {
                        2
                    } else {
                        0
                    };
                    set(g, si);
                    clr(kl, si);
                    sj += 1;
                }
                for &d in tab.defs(k0 + ii) {
                    let si = v2s[d as usize];
                    if si != u32::MAX {
                        clr(g, si as usize);
                        set(kl, si as usize);
                    }
                }
            }
        }
    }
    // RPO order of reachable blocks for fast forward must-analysis convergence
    let (rpo, rpo_rank) = forward_order(f, reach);
    let mut out = vec![!0u64; nb * w];
    let mut dirty = vec![false; nb];
    let mut tmp = vec![0u64; w];
    // Flat RPO worklist greatest-fixpoint forward solver (zero allocations per round, zero inst scans).
    let forward_solve = |fwd_gen: &[u64], out: &mut [u64], dirty: &mut [bool], tmp: &mut [u64]| {
        out.fill(!0u64);
        for &b in &rpo {
            dirty[b as usize] = true;
        }
        loop {
            let mut any = false;
            for &b in &rpo {
                let bi = b as usize;
                if !dirty[bi] {
                    continue;
                }
                dirty[bi] = false;
                if bi == 0 || preds[bi].is_empty() {
                    for j in 0..w {
                        tmp[j] = 0;
                    }
                } else {
                    for j in 0..w {
                        tmp[j] = !0u64;
                    }
                    for &pr in &preds[bi] {
                        let po = &out[pr as usize * w..(pr as usize + 1) * w];
                        bit_and_assign(tmp, po);
                    }
                }
                let bo = bi * w;
                if bit_transfer_1(&mut out[bo..bo + w], tmp, &fwd_gen[bo..bo + w], &fwd_kill[bo..bo + w]) {
                    any = true;
                    for t in f.blocks[bi].term.succs(&f.ops) {
                        if reach[t as usize] {
                            dirty[t as usize] = true;
                        }
                    }
                }
            }
            if !any {
                break;
            }
        }
    };
    forward_solve(&fwd_gen, &mut out, &mut dirty, &mut tmp);
    if let Some(h) = &hoist {
        let mut loops = loops_all_cache.take().unwrap_or_else(|| natural_loops(f, reach, preds, true));
        loops.sort_by_cached_key(|(head, body)| (std::cmp::Reverse(body.iter().filter(|x| **x).count()), *head));
        let mut cand_pos = vec![u32::MAX; k];
        let mut sub_idx = vec![u32::MAX; nb];
        let mut body_blocks: Vec<u32> = Vec::new();
        let mut body_rpo: Vec<u32> = Vec::new();
        let mut sub_out: Vec<u64> = Vec::new();
        let mut sub_dirty: Vec<bool> = Vec::new();
        let mut cand: Vec<(VReg, i32, u32)> = Vec::new();
        let mut cand_mask = vec![0u64; w];
        let mut before_w: Vec<f32> = Vec::new();
        let mut after_w: Vec<f32> = Vec::new();
        for (head, body) in &loops {
            let head = *head as usize;
            // the preheader: the one block the loop is entered from. It may branch elsewhere too
            // (a rotated loop's guard): the slot shadows the register, and a block that stores
            // reads a live register, so the store is right on every way out; its cost is weighed
            // by how often the block runs
            let mut outside = preds[head].iter().filter(|p| !body[**p as usize]);
            let (Some(&p), None) = (outside.next(), outside.next()) else { continue };
            let p = p as usize;
            if !matches!(f.blocks[p].term, Term::Jump(_) | Term::Branch(..) | Term::BranchCmp(..) | Term::Switch(..)) {
                continue;
            }
            body_blocks.clear();
            for bi in 0..nb {
                if reach[bi] && body[bi] {
                    body_blocks.push(bi as u32);
                }
            }
            // the values saved in the loop, live into it and not stored where it is entered
            cand.clear();
            let at = block_start[head];
            let po = &out[p * w..(p + 1) * w];
            for &b in &body_blocks {
                let bi = b as usize;
                for &(_, v, slot, si, _) in &save_entries[save_off[bi] as usize..save_off[bi + 1] as usize] {
                    if cand_pos[si as usize] == u32::MAX && !get(po, si as usize) && ranges_has(h.ranges.of(v), at) {
                        cand_pos[si as usize] = cand.len() as u32;
                        cand.push((VReg(v), slot, si));
                    }
                }
            }
            if cand.is_empty() {
                continue;
            }
            let nc = cand.len();
            before_w.clear();
            before_w.resize(nc, 0.0);
            after_w.clear();
            after_w.resize(nc, 0.0);
            for j in 0..w {
                cand_mask[j] = 0;
            }
            for &(_, _, si) in &cand {
                set(&mut cand_mask, si as usize);
            }
            // weighted saves in the loop that find their slot clean before hoisting (ascending block order)
            for &b in &body_blocks {
                let bi = b as usize;
                let s0 = save_off[bi] as usize;
                let s1 = save_off[bi + 1] as usize;
                if s0 == s1 {
                    continue;
                }
                if bi == 0 || preds[bi].is_empty() {
                    for j in 0..w {
                        tmp[j] = 0;
                    }
                } else {
                    for j in 0..w {
                        tmp[j] = !0u64;
                    }
                    for &pr in &preds[bi] {
                        let pro = &out[pr as usize * w..(pr as usize + 1) * w];
                        bit_and_assign(&mut tmp, pro);
                    }
                }
                let wb = h.wts[bi];
                for &(_, _, _, si, loc_st) in &save_entries[s0..s1] {
                    let ci = cand_pos[si as usize];
                    if ci != u32::MAX && (loc_st == 1 || (loc_st == 0 && get(&tmp, si as usize))) {
                        before_w[ci as usize] += wb;
                    }
                }
            }
            // Local greatest-fixpoint inside the natural loop with `fwd_gen[p] |= cand_mask`:
            // since `head` is the unique loop entry and `p` its unique outside predecessor (where
            // every cand bit is now unconditionally 1 at p's end), the greatest fixpoint on
            // `body_blocks` for every bit in `cand` is identical to solving over the whole CFG.
            body_rpo.clear();
            body_rpo.extend_from_slice(&body_blocks);
            body_rpo.sort_unstable_by_key(|&b| rpo_rank[b as usize]);
            let blen = body_rpo.len();
            for (li, &b) in body_rpo.iter().enumerate() {
                sub_idx[b as usize] = li as u32;
            }
            sub_out.clear();
            sub_out.resize(blen * w, !0u64);
            sub_dirty.clear();
            sub_dirty.resize(blen, true);
            loop {
                let mut any = false;
                for li in 0..blen {
                    if !sub_dirty[li] {
                        continue;
                    }
                    sub_dirty[li] = false;
                    let bi = body_rpo[li] as usize;
                    if bi == 0 || preds[bi].is_empty() {
                        for j in 0..w {
                            tmp[j] = 0;
                        }
                    } else {
                        for j in 0..w {
                            tmp[j] = !0u64;
                        }
                        for &pr in &preds[bi] {
                            let pri = pr as usize;
                            let sidx = sub_idx[pri];
                            if sidx != u32::MAX {
                                let so = &sub_out[sidx as usize * w..(sidx as usize + 1) * w];
                                bit_and_assign(&mut tmp, so);
                            } else if pri == p {
                                let pro = &out[pri * w..(pri + 1) * w];
                                bit_and_or_assign(&mut tmp, pro, &cand_mask);
                            } else {
                                let pro = &out[pri * w..(pri + 1) * w];
                                bit_and_assign(&mut tmp, pro);
                            }
                        }
                    }
                    let bo = bi * w;
                    let so = li * w;
                    if bit_transfer_1(&mut sub_out[so..so + w], &tmp, &fwd_gen[bo..bo + w], &fwd_kill[bo..bo + w]) {
                        any = true;
                        for t in f.blocks[bi].term.succs(&f.ops) {
                            let ti = sub_idx[t as usize];
                            if ti != u32::MAX {
                                sub_dirty[ti as usize] = true;
                            }
                        }
                    }
                }
                if !any {
                    break;
                }
            }
            // weighted saves clean after hoisting (ascending block order for bit-exact f32 sums)
            for &b in &body_blocks {
                let bi = b as usize;
                let s0 = save_off[bi] as usize;
                let s1 = save_off[bi + 1] as usize;
                if s0 == s1 {
                    continue;
                }
                if bi == 0 || preds[bi].is_empty() {
                    for j in 0..w {
                        tmp[j] = 0;
                    }
                } else {
                    for j in 0..w {
                        tmp[j] = !0u64;
                    }
                    for &pr in &preds[bi] {
                        let pri = pr as usize;
                        let sidx = sub_idx[pri];
                        if sidx != u32::MAX {
                            let so = &sub_out[sidx as usize * w..(sidx as usize + 1) * w];
                            bit_and_assign(&mut tmp, so);
                        } else if pri == p {
                            let pro = &out[pri * w..(pri + 1) * w];
                            bit_and_or_assign(&mut tmp, pro, &cand_mask);
                        } else {
                            let pro = &out[pri * w..(pri + 1) * w];
                            bit_and_assign(&mut tmp, pro);
                        }
                    }
                }
                let wb = h.wts[bi];
                for &(_, _, _, si, loc_st) in &save_entries[s0..s1] {
                    let ci = cand_pos[si as usize];
                    if ci != u32::MAX && (loc_st == 1 || (loc_st == 0 && get(&tmp, si as usize))) {
                        after_w[ci as usize] += wb;
                    }
                }
            }
            for &b in &body_rpo {
                sub_idx[b as usize] = u32::MAX;
            }
            let mut kept_any = false;
            for (ci, &(v, slot, si)) in cand.iter().enumerate() {
                cand_pos[si as usize] = u32::MAX;
                let gain = after_w[ci] - before_w[ci];
                if gain > h.wts[p] {
                    entry.push((h.block_end[p] - 1, (v, slot)));
                    set(&mut fwd_gen[p * w..(p + 1) * w], si as usize);
                    kept_any = true;
                }
            }
            if kept_any {
                forward_solve(&fwd_gen, &mut out, &mut dirty, &mut tmp);
            }
        }
    }
    let entry = PosLists::from_entries(entry);
    // the stores the clean state makes redundant (only blocks that have saves)
    let mut save_skipped = vec![false; save_entries.len()];
    for bi in 0..nb {
        let s0 = save_off[bi] as usize;
        let s1 = save_off[bi + 1] as usize;
        if !reach[bi] || s0 == s1 {
            continue;
        }
        if bi == 0 || preds[bi].is_empty() {
            for j in 0..w {
                tmp[j] = 0;
            }
        } else {
            for j in 0..w {
                tmp[j] = !0u64;
            }
            for &pr in &preds[bi] {
                let po = &out[pr as usize * w..(pr as usize + 1) * w];
                bit_and_assign(&mut tmp, po);
            }
        }
        for idx in s0..s1 {
            let (p, v, _, si, loc_st) = save_entries[idx];
            if loc_st == 1 || (loc_st == 0 && get(&tmp, si as usize)) {
                skip_s.push(PosVregSet::key(p, v));
                save_skipped[idx] = true;
            }
        }
    }
    // Saves are strictly interior to a live range, excluding call results.
    // The value must reach a read before its next definition. A later
    // save also reads the register unless that save skips its store.
    if skip_s.is_empty() {
        return (PosVregSet::default(), PosVregSet::default(), entry);
    }
    // backward: registers read before redefinition (a recomputed base + k reads its base, and
    // that base may be one too). Pure gen/kill per block -> flat RPO worklist via solve_liveness.
    let read_gk = |g: &mut [u64], kl: &mut [u64], mut u: u32| loop {
        let si = v2s[u as usize];
        if si != u32::MAX {
            set(g, si as usize);
            clr(kl, si as usize);
        }
        match remat[u as usize] {
            Remat::Offset(b, _) => u = b.0,
            _ => break,
        }
    };
    let read_st = |st: &mut [u64], mut u: u32| loop {
        let si = v2s[u as usize];
        if si != u32::MAX {
            set(st, si as usize);
        }
        match remat[u as usize] {
            Remat::Offset(b, _) => u = b.0,
            _ => break,
        }
    };
    let mut bwd_gen = vec![0u64; nb * w];
    let mut bwd_kill = vec![0u64; nb * w];
    for bi in 0..nb {
        if !reach[bi] {
            continue;
        }
        let b = f.blocks.at(bi);
        let k0 = tab.first[bi] as usize;
        let g = &mut bwd_gen[bi * w..(bi + 1) * w];
        let kl = &mut bwd_kill[bi * w..(bi + 1) * w];
        for &u in tab.uses(k0 + b.insts.len()) {
            read_gk(g, kl, u);
        }
        if !entry.is_empty() {
            if let Some(h) = &hoist {
                if let Some(es) = entry.get(&(h.block_end[bi] - 1)) {
                    for &(v, _) in es {
                        read_gk(g, kl, v.0);
                    }
                }
            }
        }
        let s0 = save_off[bi] as usize;
        let mut sj = save_off[bi + 1] as usize;
        for ii in (0..b.insts.len()).rev() {
            let p = block_start[bi] + 2 * ii as u32 + 1;
            let s_end = sj;
            while sj > s0 && save_entries[sj - 1].0 == p {
                sj -= 1;
            }
            for idx in sj..s_end {
                let si = save_entries[idx].3 as usize;
                clr(g, si);
                set(kl, si);
            }
            for &d in tab.defs(k0 + ii) {
                let si = v2s[d as usize];
                if si != u32::MAX {
                    clr(g, si as usize);
                    set(kl, si as usize);
                }
            }
            for idx in sj..s_end {
                if !save_skipped[idx] {
                    let si = save_entries[idx].3 as usize;
                    set(g, si);
                    clr(kl, si);
                }
            }
            for &u in tab.uses(k0 + ii) {
                read_gk(g, kl, u);
            }
        }
    }
    let (inn, _) = solve_liveness(f, reach, w, &bwd_gen, &bwd_kill, false);
    // Collect skip_r only for blocks that actually have saves.
    for bi in 0..nb {
        let s0 = save_off[bi] as usize;
        let s1 = save_off[bi + 1] as usize;
        if !reach[bi] || s0 == s1 {
            continue;
        }
        let b = f.blocks.at(bi);
        for j in 0..w {
            tmp[j] = 0;
        }
        for s2 in b.term.succs(&f.ops) {
            let so = &inn[s2 as usize * w..(s2 as usize + 1) * w];
            bit_or_assign(&mut tmp, so);
        }
        let k0 = tab.first[bi] as usize;
        for &u in tab.uses(k0 + b.insts.len()) {
            read_st(&mut tmp, u);
        }
        if !entry.is_empty() {
            if let Some(h) = &hoist {
                if let Some(es) = entry.get(&(h.block_end[bi] - 1)) {
                    for &(v, _) in es {
                        read_st(&mut tmp, v.0);
                    }
                }
            }
        }
        let mut sj = s1;
        for ii in (0..b.insts.len()).rev() {
            let p = block_start[bi] + 2 * ii as u32 + 1;
            let s_end = sj;
            while sj > s0 && save_entries[sj - 1].0 == p {
                sj -= 1;
            }
            for idx in sj..s_end {
                let (_, v, _, si, _) = save_entries[idx];
                if !get(&tmp, si as usize) {
                    skip_r.push(PosVregSet::key(p, v));
                }
                clr(&mut tmp, si as usize);
            }
            for &d in tab.defs(k0 + ii) {
                let si = v2s[d as usize];
                if si != u32::MAX {
                    clr(&mut tmp, si as usize);
                }
            }
            for idx in sj..s_end {
                if !save_skipped[idx] {
                    set(&mut tmp, save_entries[idx].3 as usize);
                }
            }
            for &u in tab.uses(k0 + ii) {
                read_st(&mut tmp, u);
            }
        }
    }
    (PosVregSet::from_keys(skip_s), PosVregSet::from_keys(skip_r), entry)
}

/// Region windows (see allocate_low): per spilled int value, heaviest first, the register whose
/// region -- blocks the value enters live, does not define, and holds the register free over --
/// saves the most weighted loads; a block of the region loads at its start unless every
/// predecessor is in the region too (`chained`: the register already holds the value).
#[allow(clippy::too_many_arguments)]
/// Stores home of region values nobody reads (Alloc::store_skip). A spilled value a region
/// window holds keeps its slot as home, stored at every definition; inside the region its reads
/// take the register. A store is dead when no read of the slot can follow before the slot is
/// written again: per slot (values sharing a slot share its contents), backward over the CFG,
/// the reads are the uses outside the value's region blocks (and uses there by instructions that
/// read operands their own way: calls, returns), the region's loads (block starts and the edge
/// loads before predecessors' terminators); the writes are the definitions. A loop counter dead
/// after its loop (piano's `i += 2` in a 49-instruction body) then lives in its register only.
/// Slots shared with float or vector values are left alone.
///
/// With `sink`: a region value whose slot is read only after the region (a hot loop's segment
/// fields, their region register taken on the cold accept path) skips the stores of its
/// definitions in the region and stores the register at the start of the blocks outside the region
/// where the slot is read next (Alloc::exit_stores), when those run less often than the
/// definitions. From each definition, forward over the region's blocks while the slot is stale: a
/// read of the slot there (a call's operand, a region block's load) keeps the stores; leaving the
/// region where the slot is read next needs a block whose predecessors all hold the value in the
/// register (all in the region, the value live into it).
fn dead_spill_stores(
    f: &Func,
    reach: &[bool],
    preds_cache: &mut Option<PredGraph>,
    tab: &OpTab,
    block_start: &[u32],
    block_end: &[u32],
    loc: &[Loc],
    regions: &Regions,
    loads: &[(u32, u32, u32, u8)],
    held: &[(u32, u32, u32, u8)],
    def_wins: &[(u32, u32, u32, u8)],
    uses: &[u32],
    defers: fn(&OpPool, BlockRef<'_>, usize, &[u32]) -> bool,
    sink: Option<SinkStores<'_>>,
) -> (PosVregSet, PosLists<(u32, u8)>) {
    // the dead stores' keys (PosVregSet::key) until the sinking below
    let mut out: Vec<u64> = Vec::new();
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    // the slots of region values and def-window values, and whether any non-integer value or
    // overlapping slot touches them
    let mut slots: Vec<i32> = Vec::new();
    for v in regions.vals.iter().map(|x| x.0).chain(def_wins.iter().map(|w| w.0)) {
        if let Loc::Stack(o) = loc[v as usize] {
            slots.push(o);
        }
    }
    if slots.is_empty() {
        return Default::default();
    }
    slots.sort_unstable();
    slots.dedup();
    for v in 0..nv {
        if let Loc::Stack(o) = loc[v] {
            if f.vregs[v].cls() != Cls::I {
                let n = f.vregs[v].cls().spill_bytes() as i32;
                // bytes [o - n, o) against the 8-byte slots [s - 8, s)
                slots.retain(|&s| !(o - n < s && s - 8 < o));
            }
        }
    }
    if slots.is_empty() {
        return Default::default();
    }
    let ns = slots.len();
    // dense vreg -> slot index (u32::MAX if not a tracked integer slot)
    let mut v2slot = vec![u32::MAX; nv];
    for v in 0..nv {
        if let Loc::Stack(o) = loc[v] {
            if f.vregs[v].cls() == Cls::I {
                if let Ok(si) = slots.binary_search(&o) {
                    v2slot[v] = si as u32;
                }
            }
        }
    }
    // uses inside a window (spill windows, def windows, region windows entered with the value:
    // `held`) read its register, not the slot; a window that is not entered with the value loads
    // it from the slot at its start (`loads`)
    let win_of = PosLists::from_entries(loads.iter().chain(held).chain(def_wins)
        .filter(|w| v2slot[w.0 as usize] != u32::MAX).map(|&(v, a, z, _)| (v, (a, z))).collect::<Vec<_>>());
    let in_win = |v: u32, p: u32| win_of.get(&v).is_some_and(|l| l.iter().any(|&(a, z)| a <= p && p <= z));
    // the slots' events in position order -- a read sorts before a write at the same position (an
    // instruction reads its operands before its result goes home)
    #[derive(Clone, Copy)]
    struct Event {
        p: u32,
        si: u32,
        v: u32,
        read: bool,
        // the write of a deferred result: its own store is judged, earlier ones stay live
        soft: bool,
    }
    let mut events: Vec<Event> = Vec::new();
    // (a select reads its condition and integer operands through the windows too: x64 cmov_sel,
    // arm64 csel)
    let simple = |i: &Inst| matches!(i, Inst::IBin(..) | Inst::IBinI(..) | Inst::ICmp(..) | Inst::ICmpI(..) | Inst::Load(..) | Inst::Store(..) | Inst::LoadX(..) | Inst::StoreX(..) | Inst::Conv(..) | Inst::Mov(..) | Inst::Sel(..) | Inst::SelCmp(..));
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        let k0 = tab.first[bi] as usize;
        for k in 0..=b.insts.len() {
            let p = if k < b.insts.len() { block_start[bi] + 2 * k as u32 + 1 } else { block_end[bi] - 1 };
            let reg_read = k < b.insts.len() && simple(&b.insts[k]);
            let deferred = k < b.insts.len() && defers(&f.ops, b, k, uses);
            for &u in tab.uses(k0 + k) {
                let si = v2slot[u as usize];
                if si != u32::MAX {
                    // a no-op move between two values of one slot reads nothing
                    let same = matches!(b.insts.get(k), Some(Inst::Mov(d, s2)) if s2.0 == u && loc[d.0 as usize] == loc[u as usize]);
                    let in_reg = if deferred { in_win(u, p) && in_win(u, p + 2) } else { regions.holds(u, bi as u32) || in_win(u, p) };
                    if !same && !(reg_read && in_reg) {
                        events.push(Event { p, si, v: u, read: true, soft: false });
                    }
                }
            }
            if k < b.insts.len() {
                for &d in tab.defs(k0 + k) {
                    let si = v2slot[d as usize];
                    if si != u32::MAX {
                        let same = matches!(b.insts[k], Inst::Mov(_, s2) if loc[s2.0 as usize] == loc[d as usize]);
                        if !same {
                            events.push(Event { p: p + 1, si, v: d, read: false, soft: deferred });
                        }
                    }
                }
            }
        }
    }
    for &(v, a, _, _) in loads {
        let si = v2slot[v as usize];
        if si != u32::MAX {
            events.push(Event { p: a, si, v, read: true, soft: false });
        }
    }
    // reads first at one position, each kind in the order found
    events.sort_by_key(|e| (e.p, !e.read));
    let mut ev_off = vec![0u32; nb + 1];
    let mut k = 0;
    for bi in 0..nb {
        while k < events.len() && block_start.get(bi + 1).is_none_or(|&s| events[k].p < s) {
            k += 1;
        }
        ev_off[bi + 1] = k as u32;
    }
    let ev = |bi: usize| &events[ev_off[bi] as usize..ev_off[bi + 1] as usize];
    // backward: slot needed at block entry (a read comes before any write)
    let words = (ns + 63) / 64;
    let mut gen = vec![0u64; nb * words];
    let mut kill = vec![0u64; nb * words];
    for bi in 0..nb {
        for e in ev(bi) {
            let (w, m) = (bi * words + e.si as usize / 64, 1u64 << (e.si % 64));
            if e.soft {
                continue;
            }
            if kill[w] & m == 0 {
                if e.read {
                    gen[w] |= m;
                } else {
                    kill[w] |= m;
                }
            }
        }
    }
    let (live_in, _) = solve_liveness(f, reach, words, &gen, &kill, false);
    let mut need = vec![0u64; words];
    for bi in 0..nb {
        if !reach[bi] || ev(bi).is_empty() {
            continue;
        }
        need.fill(0);
        for t in f.blocks[bi].term.succs(&f.ops) {
            if reach[t as usize] {
                bit_or_assign(&mut need, &live_in[t as usize * words..][..words]);
            }
        }
        for e in ev(bi).iter().rev() {
            let (w, m) = (e.si as usize / 64, 1u64 << (e.si % 64));
            if e.read {
                need[w] |= m;
            } else {
                if need[w] & m == 0 {
                    // the store at the defining instruction (position p - 1)
                    out.push(PosVregSet::key(e.p - 1, e.v));
                }
                if !e.soft {
                    need[w] &= !m;
                }
            }
        }
    }
    let mut out = PosVregSet::from_keys(out);
    let Some(sk) = sink else { return (out, Default::default()) };
    if regions.is_empty() {
        return (out, Default::default());
    }
    let mut exits: Vec<(u32, (u32, u8))> = Vec::new();
    let slot_live = |b: usize, si: usize| live_in[b * words + si / 64] & (1u64 << (si % 64)) != 0;
    let preds = preds_cache.get_or_insert_with(|| preds_of(f, reach));
    // the start loads: a window that opens at (block_start + 1, value)
    let loads_at = PosVregSet::from_keys(loads.iter().map(|w| PosVregSet::key(w.1, w.0)).collect());
    let trace = trace_on(f);
    let mut order: Vec<u32> = (0..regions.vals.len() as u32).collect();
    order.sort_unstable_by_key(|&k| regions.vals[k as usize].0);
    let mut seen_epoch = vec![0u32; nb];
    let mut epoch = 0u32;
    let mut inr_epoch = vec![0u32; nb];
    for k in order {
        let (v, c, _) = regions.vals[k as usize];
        let si = v2slot[v as usize];
        if si == u32::MAX { continue; }
        let blocks = regions.blocks_of(k as usize);
        if epoch == u32::MAX {
            seen_epoch.fill(0);
            inr_epoch.fill(0);
            epoch = 0;
        }
        epoch += 1;
        let cur_ep = epoch;
        for &b in blocks {
            inr_epoch[b as usize] = cur_ep;
        }
        let inr = |b: u32| inr_epoch[b as usize] == cur_ep;
        let rv = sk.ranges.of(v);
        // v's definitions in its region (each leaves the value in the register): (block, the
        // write's position); a deferred one is left alone
        let mut defs: Vec<(u32, u32)> = Vec::new();
        let mut soft_def = false;
        for &b in blocks {
            for e in ev(b as usize) {
                if !e.read && e.si == si && e.v == v {
                    soft_def |= e.soft;
                    defs.push((b, e.p));
                }
            }
        }
        if defs.is_empty() || soft_def {
            continue;
        }
        let mut work: Vec<(u32, u32)> = defs.iter().map(|&(b, p)| (b, p + 1)).collect();
        // stores at positions: block starts / terminators
        let mut stores: Vec<(u32, u32)> = Vec::new();
        // why the stores stay: (block, position of a read of the slot, or u32::MAX and the
        // successor the value leaves to)
        let mut kept: Option<(u32, u32, u32)> = None;
        'walk: while let Some((b, from)) = work.pop() {
            let bu = b as usize;
            for e in ev(bu) {
                if e.si != si || e.p < from {
                    continue;
                }
                if e.read {
                    kept = Some((b, e.p, e.v));
                    break 'walk;
                }
                // v's own definitions here write nothing either; another value's write ends it
                if e.v != v && !e.soft {
                    continue 'walk;
                }
            }
            let (mut into, mut starts, mut at_end) = (Vec::new(), Vec::new(), false);
            for t in f.blocks[bu].term.succs(&f.ops) {
                let tu = t as usize;
                if !reach[tu] || !slot_live(tu, si as usize) {
                    continue;
                }
                if !ranges_has(rv, block_start[tu]) {
                    kept = Some((b, u32::MAX, t));
                    break 'walk;
                }
                // (block 0 also starts the function, where the register holds nothing yet: a
                // store for it stays on the edge)
                if inr(t) && !loads_at.contains(&(block_start[tu] + 1, v)) {
                    into.push(t);
                } else if t != 0 && !inr(t) && preds[tu].iter().all(|&q| inr(q) && !matches!(f.blocks[q as usize].term, Term::Invoke(..))) {
                    starts.push(t);
                } else {
                    at_end = true;
                }
            }
            if at_end {
                if !matches!(f.blocks[bu].term, Term::Jump(_) | Term::Branch(..) | Term::BranchCmp(..) | Term::Switch(..)) {
                    kept = Some((b, u32::MAX, u32::MAX));
                    break 'walk;
                }
                let p = block_end[bu] - 1;
                if !stores.contains(&(p, b)) {
                    stores.push((p, b));
                }
                continue;
            }
            for t in starts {
                let p = block_start[t as usize];
                if !stores.contains(&(p, t)) {
                    stores.push((p, t));
                }
            }
            for t in into {
                let tu = t as usize;
                if seen_epoch[tu] != cur_ep {
                    seen_epoch[tu] = cur_ep;
                    work.push((t, block_start[tu]));
                }
            }
        }
        if let Some((b, p, x)) = kept {
            if trace {
                if p == u32::MAX {
                    if x == u32::MAX {
                        eprintln!("ra-exit {} v{}: stores kept, b{} would store before a terminator that cannot", f.name(), v, b);
                    } else {
                        eprintln!("ra-exit {} v{}: stores kept, leaves b{} to b{} where the slot is read next", f.name(), v, b, x);
                    }
                } else {
                    eprintln!("ra-exit {} v{}: stores kept, the slot is read in b{} at {} (v{})", f.name(), v, b, p, x);
                }
            }
            continue;
        }
        let new: Vec<(u32, u32)> = defs.iter().filter(|&&(_, p)| !out.contains(&(p - 1, v))).copied().collect();
        let before: f32 = new.iter().map(|&(b, _)| sk.wts[b as usize]).sum();
        let after: f32 = stores.iter().map(|&(_, b)| sk.wts[b as usize]).sum();
        if trace {
            let ts: Vec<String> = stores.iter().map(|&(p, b)| format!("b{}{}", b, if p == block_start[b as usize] { "" } else { "E" })).collect();
            eprintln!("ra-exit {} v{} r{}: {} definitions weigh {:.0}, exit stores at {} weigh {:.0}", f.name(), v, c, new.len(), before, ts.join(" "), after);
        }
        if new.is_empty() || after >= before {
            continue;
        }
        for (_, p) in new {
            out.insert((p - 1, v));
        }
        for (p, _) in stores {
            exits.push((p, (v, c)));
        }
    }
    (out, PosLists::from_entries(exits))
}

/// What dead_spill_stores needs to move region values' stores to the region's exits.
struct SinkStores<'a> {
    ranges: &'a Ranges,
    wts: &'a [f32],
}

/// The region windows chosen: each value with its register and its blocks.
#[derive(Default)]
struct Regions {
    /// per vreg: 1 + its index in `vals` (0: no region); empty without regions
    at: Vec<u32>,
    /// (value, register, end of its blocks in `blocks`), in the order they were placed
    vals: Vec<(u32, u8, u32)>,
    /// each value's blocks, ascending
    blocks: Vec<u32>,
}

impl Regions {
    #[inline]
    fn is_empty(&self) -> bool {
        self.vals.is_empty()
    }

    #[inline]
    fn blocks_of(&self, k: usize) -> &[u32] {
        let from = if k == 0 { 0 } else { self.vals[k - 1].2 };
        &self.blocks[from as usize..self.vals[k].2 as usize]
    }

    /// Whether `v`'s register holds it in block `b`.
    #[inline]
    fn holds(&self, v: u32, b: u32) -> bool {
        match self.at.get(v as usize) {
            None | Some(0) => false,
            Some(&k) => self.blocks_of(k as usize - 1).binary_search(&b).is_ok(),
        }
    }

    /// The region of `v` (one per value) in register `c`, its blocks ascending.
    fn add(&mut self, nv: usize, v: u32, c: u8, blocks: impl Iterator<Item = u32>) {
        if self.at.is_empty() {
            self.at.resize(nv, 0);
        }
        self.blocks.extend(blocks);
        self.vals.push((v, c, self.blocks.len() as u32));
        self.at[v as usize] = self.vals.len() as u32;
    }
}

/// A run of reads of one spilled value in a block: a window's candidate. Runs are ranked by the
/// number of distinct reading instructions; only the endpoints matter for register occupancy.
#[derive(Clone, Copy)]
struct WinRun {
    v: u32,
    /// the instruction whose result the run starts with (NO_DEF: it starts with a read)
    def: u32,
    count: u32,
    first: u32,
    last: u32,
}

const NO_DEF: u32 = u32::MAX;

/// A block's open runs, at most one per value.
struct WinRuns {
    /// per vreg: 1 + its index in `open` (0: none)
    at: Vec<u32>,
    open: Vec<WinRun>,
}

impl WinRuns {
    fn start(&mut self, v: u32, def: u32) -> &mut WinRun {
        debug_assert_eq!(self.at[v as usize], 0);
        self.open.push(WinRun { v, def, count: 0, first: 0, last: 0 });
        self.at[v as usize] = self.open.len() as u32;
        self.open.last_mut().unwrap()
    }

    /// Instruction `ii` reads `v`: its open run goes on, or one starts here.
    fn read(&mut self, v: u32, ii: u32) {
        let k = self.at[v as usize];
        let r = if k == 0 { self.start(v, NO_DEF) } else { &mut self.open[k as usize - 1] };
        if r.count == 0 {
            r.first = ii;
        } else if r.last == ii {
            return;
        }
        r.last = ii;
        r.count += 1;
    }

    #[inline]
    fn get(&self, v: u32) -> Option<&WinRun> {
        match self.at[v as usize] {
            0 => None,
            k => Some(&self.open[k as usize - 1]),
        }
    }

    fn close(&mut self, v: u32) -> Option<WinRun> {
        let k = std::mem::take(&mut self.at[v as usize]);
        if k == 0 {
            return None;
        }
        let r = self.open.swap_remove(k as usize - 1);
        if let Some(moved) = self.open.get(k as usize - 1) {
            self.at[moved.v as usize] = k;
        }
        Some(r)
    }

    fn close_all(&mut self, mut done: impl FnMut(WinRun)) {
        for r in self.open.drain(..) {
            self.at[r.v as usize] = 0;
            done(r);
        }
    }
}

fn region_windows_alloc(
    f: &Func,
    trace: bool,
    reach: &[bool],
    preds_cache: &mut Option<PredGraph>,
    depth: &[u32],
    tab: &OpTab,
    block_start: &[u32],
    block_end: &[u32],
    ranges: &Ranges,
    wts: &[f32],
    loc: &[Loc],
    mut order: Vec<u32>,
    call_pos: &[u32],
    cfg: &RegConfig,
    used_callee_int: &[u8],
    occ: &mut RegOccSet,
    loading: &mut Vec<(u32, u32, u32, u8)>,
    chained: &mut Vec<(u32, u32, u32, u8)>,
    regions: &mut Regions,
    def_regions: bool,
    edge_loads: bool,
) {
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    // the candidates, numbered densely (ci: vreg -> its number)
    let mut ci = vec![u32::MAX; nv];
    let ncand = order.len();
    for (i, &v) in order.iter().enumerate() {
        ci[v as usize] = i as u32;
    }
    let mut uses_in: Vec<Vec<(u32, u32)>> = vec![Vec::new(); ncand];
    // (block, definition position, whether it leaves the result in the register)
    let mut defs: Vec<Vec<(u32, u32, bool)>> = vec![Vec::new(); ncand];
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        let k0 = tab.first[bi] as usize;
        for k in 0..=b.insts.len() {
            for &u in tab.uses(k0 + k) {
                let cu = ci[u as usize];
                if cu != u32::MAX {
                    let l = &mut uses_in[cu as usize];
                    match l.last_mut() {
                        Some(x) if x.0 == bi as u32 => x.1 += 1,
                        _ => l.push((bi as u32, 1)),
                    }
                }
            }
            if k < b.insts.len() {
                let ds = tab.defs(k0 + k);
                for &d in ds {
                    let cd = ci[d as usize];
                    if cd != u32::MAX {
                        let i = &b.insts[k];
                        let ok = def_regions
                            && ds.len() == 1
                            && match i {
                                Inst::Mov(_, s2) => f.cls(*s2) == Cls::I && loc[s2.0 as usize] != loc[d as usize],
                                Inst::IBin(..) | Inst::IBinI(..) | Inst::Load(Mem::Int(..), ..) | Inst::LoadX(Mem::Int(..), ..) | Inst::Conv(Conv::IntToInt(_), ..) => true,
                                _ => false,
                            };
                        defs[cd as usize].push((bi as u32, block_start[bi] + 2 * k as u32 + 1, ok));
                    }
                }
            }
        }
    }
    let min_blocks = if edge_loads { 1 } else { 2 };
    order.retain(|v| uses_in[ci[*v as usize] as usize].len() >= min_blocks);
    if order.is_empty() {
        return;
    }
    let skippable: Vec<bool> = f.blocks.iter().map(|b| b.insts.is_empty() || (matches!(b.term, Term::Jump(_)) && b.insts.iter().all(|i| matches!(i, Inst::Mov(..))))).collect();
    let preds = preds_cache.get_or_insert_with(|| preds_of(f, reach));
    // a predecessor ending in an invoke reaches its successors (the landing pad) after a call
    let invoke_pred: Vec<bool> = (0..nb).map(|b| preds[b].iter().any(|&p| matches!(f.blocks[p as usize].term, Term::Invoke(..)))).collect();
    // the blocks that can load at their end
    let end_ok: Vec<bool> = f.blocks.headers().iter().zip(reach).map(|(b, &r)| r && matches!(b.term, Term::Jump(_) | Term::Branch(..) | Term::BranchCmp(..) | Term::Switch(..))).collect();
    let regs: Vec<u8> = cfg.int_caller.iter().chain(used_callee_int.iter()).copied().collect();
    let mut callee_mask = 0u32;
    for &c in used_callee_int {
        callee_mask |= 1u32 << c;
    }
    // One register mask per block. A live-through block needs only this
    // summary. For partial pieces, test the busy registers exactly once.
    let mut busy = vec![0u32; nb];
    let mut reg_mask = 0u32;
    for &c in &regs {
        let bit = 1u32 << c;
        reg_mask |= bit;
        occ.for_busy_blocks(c as usize, block_start, block_end, reach, |b| busy[b] |= bit);
    }
    let mut calls = vec![false; nb];
    let mut ci_call = 0;
    for b in 0..nb {
        while ci_call < call_pos.len() && call_pos[ci_call] <= block_end[b] {
            calls[b] = true;
            ci_call += 1;
        }
    }
    // A single incoming edge cannot pay for moving a load when the
    // predecessor is at least as hot. Decide this once for all registers.
    let can_edge: Vec<bool> = (0..nb).map(|b| b != 0 && edge_loads && !invoke_pred[b] && !preds[b].is_empty()
        && !(preds[b].len() == 1 && wts[preds[b][0] as usize] >= wts[b])).collect();
    // weighted uses, computed once, in block order
    let mut heat = vec![0f32; ncand];
    for &v in &order {
        let cv = ci[v as usize] as usize;
        heat[cv] = uses_in[cv].iter().map(|(b, n)| wts[*b as usize] * *n as f32).sum();
    }
    order.sort_unstable_by(|a, b| heat[ci[*b as usize] as usize].partial_cmp(&heat[ci[*a as usize] as usize]).unwrap_or(std::cmp::Ordering::Equal).then(a.cmp(b)));
    // an eligible block of the value at hand: its pieces, its definitions (a range of its list),
    // and what does not depend on the register
    struct Elig {
        b: u32,
        pieces: (u32, u32),
        defs: (usize, usize),
        // entered live (from the block start)
        entered: bool,
        loads: u32,
        used: bool,
    }
    let mut elig: Vec<Elig> = Vec::new();
    // Idle live-ins are dropped when they would load for nothing.
    let mut idle = vec![false; nb];
    // For each eligible block the set of registers still in its region.
    let mut active = vec![0u32; nb];
    let mut edge_mark = vec![0u32; nb];
    let mut queue: Vec<(u32, u32)> = Vec::new();
    let mut at_end: Vec<u32> = Vec::new();
    let mut edge: Vec<(u32, u32)> = Vec::new();
    for v in order {
        let cv = ci[v as usize] as usize;
        let (ul, dl) = (&uses_in[cv], &defs[cv]);
        let rv = ranges.of(v);
        for e in elig.drain(..) { active[e.b as usize] = 0; }
        for (p, _) in edge.drain(..) { edge_mark[p as usize] = 0; }
        let mut used_regs = 0u32;
        let (mut di, mut ui) = (0usize, 0usize);
        // Visit the blocks spanned by each interval without expanding it
        // into a temporary list. Clip partial pieces only where inspected.
        let (mut cursor, mut next_block) = (0usize, 0usize);
        while cursor < rv.len() {
            let a = rv[cursor].0;
            if block_end[next_block] < a {
                next_block += block_end[next_block..].partition_point(|&e| e < a);
            }
            let bu = next_block;
            next_block += 1;
            let (bs, be) = (block_start[bu], block_end[bu]);
            let p0 = cursor;
            while cursor < rv.len() && rv[cursor].1 <= be { cursor += 1; }
            let p1 = cursor + usize::from(cursor < rv.len() && rv[cursor].0 <= be);
            if !reach[bu] { continue; }
            let ps = &rv[p0..p1];
            let b = bu as u32;
            while di < dl.len() && dl[di].0 < b {
                di += 1;
            }
            let d0 = di;
            while di < dl.len() && dl[di].0 == b {
                di += 1;
            }
            let d1 = di;
            // (a piece of the start alone is a parameter's arrival, no value to read)
            let entered = ps[0].0 <= bs && ps[0].1 > bs;
            let has_def = d1 > d0;
            if !(if has_def { dl[d0..d1].iter().all(|x| x.2) } else { entered }) {
                continue;
            }
            while ui < ul.len() && ul[ui].0 < b {
                ui += 1;
            }
            let used = ui < ul.len() && ul[ui].0 == b;
            let full = ps.len() == 1 && entered && ps[0].1 >= be;
            let call = calls[bu] && (full || ps.iter().any(|&(a, z)| {
                let ck = call_pos.partition_point(|q| *q < a.max(bs));
                ck < call_pos.len() && call_pos[ck] <= z.min(be)
            }));
            let mut free = if call { callee_mask } else { reg_mask };
            if full {
                free &= !busy[bu];
            } else {
                let mut test = free & busy[bu];
                while test != 0 {
                    let cu = test.trailing_zeros() as usize;
                    test &= test - 1;
                    if ps.iter().any(|&(a, z)| occ.overlaps_range(cu, a.max(bs), z.min(be)))
                        || dl[d0..d1].iter().any(|x| occ.overlaps_range(cu, x.1.saturating_sub(4).max(bs), x.1 + 1)) {
                        free &= !(1u32 << cu);
                    }
                }
            }
            if free == 0 && !trace { continue; }
            if used { used_regs |= free; }
            active[bu] = free;
            idle[bu] = entered && (skippable[bu] || (!used && !has_def));
            elig.push(Elig {
                b,
                pieces: (p0 as u32, p1 as u32),
                defs: (d0, d1),
                entered,
                loads: 0,
                used,
            });
        }
        if elig.len() < min_blocks || (used_regs == 0 && !trace) {
            continue;
        }
        // A live-in needs a load for the registers missing on any incoming
        // edge, and at the function's entry. Compute this for all candidates with one
        // predecessor walk.
        let need_load = |b: usize, mask: u32, active: &[u32]| {
            if b == 0 || invoke_pred[b] || preds[b].is_empty() { return mask; }
            let mut held = mask;
            for &p in &preds[b] { held &= active[p as usize]; }
            mask & !held
        };
        // The registers of `mask` whose loads into `b` may move to its predecessors' ends: none
        // missing where no load can go, or where it would cost as much as in `b` by itself.
        let edge_mask = |b: usize, mut mask: u32, active: &[u32]| {
            if mask == 0 || !can_edge[b] { return 0; }
            for &p in &preds[b] {
                let pu = p as usize;
                if mask & !active[pu] != 0 && (pu == b || !end_ok[pu] || depth[pu] > depth[b] || wts[pu] >= wts[b]) {
                    mask &= active[pu];
                    if mask == 0 { break; }
                }
            }
            mask
        };
        // (`bit` is of edge_mask's)
        let edge_preds = |b: usize, bit: u32, active: &[u32], at_end: &mut Vec<u32>| -> bool {
            at_end.clear();
            let cu = bit.trailing_zeros() as usize;
            for &p in &preds[b] {
                let pu = p as usize;
                if active[pu] & bit != 0 || at_end.last() == Some(&p) {
                    continue;
                }
                let from = block_end[pu].saturating_sub(5).max(block_start[pu]);
                if busy[pu] & bit != 0 && occ.overlaps_range(cu, from, block_end[pu]) {
                    return false;
                }
                at_end.push(p);
            }
            !at_end.is_empty() && !(at_end.iter().map(|p| wts[*p as usize]).sum::<f32>() >= wts[b])
        };
        // Propagate loss of a register through idle live-through blocks.
        // Each register sees the same stack order as a separate traversal.
        for e in &elig {
            let mask = active[e.b as usize] & used_regs;
            if idle[e.b as usize] && mask != 0 { queue.push((e.b, mask)); }
        }
        while let Some((b, mask)) = queue.pop() {
            let bu = b as usize;
            let mut drop = need_load(bu, mask & active[bu], &active);
            let mut test = edge_mask(bu, drop, &active);
            while test != 0 {
                let bit = test & test.wrapping_neg();
                test -= bit;
                if edge_preds(bu, bit, &active, &mut at_end) { drop &= !bit; }
            }
            if drop != 0 {
                active[bu] &= !drop;
                for t in f.blocks[bu].term.succs(&f.ops) {
                    let lost = active[t as usize] & drop;
                    if lost != 0 && idle[t as usize] { queue.push((t, lost)); }
                }
            }
        }
        // Accumulate in block order for every register. Do not materialize
        // a plan until the winning register is known.
        let mut gains = [0f32; 32];
        let (mut seen, mut twice) = (0u32, 0u32);
        for e in &mut elig {
            let bu = e.b as usize;
            let mut mask = active[bu] & used_regs;
            if mask == 0 { continue; }
            twice |= seen & mask;
            seen |= mask;
            let loads = if e.entered { need_load(bu, mask, &active) } else { 0 };
            let ends = edge_mask(bu, loads, &active);
            let before = wts[bu] * if e.used { 1.0 } else { 0.0 };
            if !e.used && before == 0.0 { mask &= loads; }
            while mask != 0 {
                let cu = mask.trailing_zeros() as usize;
                let bit = 1u32 << cu;
                mask &= mask - 1;
                let cost = if loads & bit == 0 {
                    0.0
                } else if ends & bit != 0 && edge_preds(bu, bit, &active, &mut at_end) {
                    let mut cost = 0.0;
                    for &p in &at_end {
                        if edge_mark[p as usize] & bit == 0 {
                            edge_mark[p as usize] |= bit;
                            edge.push((p, bit));
                            cost += wts[p as usize];
                        }
                    }
                    cost
                } else {
                    e.loads |= bit;
                    wts[bu]
                };
                gains[cu] += before - cost;
            }
        }
        let enough = if min_blocks == 1 { seen } else { twice };
        let mut best: Option<(f32, u8)> = None;
        for &c in &regs {
            let gain = gains[c as usize];
            if enough & (1u32 << c) != 0 && gain > 0.0 && best.map_or(true, |x| gain > x.0) {
                best = Some((gain, c));
            }
        }
        if trace && best.is_none() {
            let eb: Vec<String> = elig.iter().map(|e| format!("b{}", e.b)).collect();
            eprintln!("ra-region {} v{}: no gain over {}", f.name(), v, eb.join(" "));
        }
        let Some((gain, c)) = best else { continue };
        let bit = 1u32 << c;
        let plan = elig.iter().filter(|e| active[e.b as usize] & bit != 0);
        let edges = edge.iter().filter(|x| x.1 == bit).map(|x| x.0);
        if trace {
            let bs: Vec<String> = plan.clone().map(|e| format!("b{}{}{}", e.b, if e.loads & bit != 0 { "L" } else { "" }, if e.defs.1 > e.defs.0 { "D" } else { "" })).collect();
            let es: Vec<String> = edges.clone().map(|b| format!("b{}", b)).collect();
            eprintln!("ra-region {} v{} r{} gain {:.0}: {} | end-loads {}", f.name(), v, c, gain, bs.join(" "), es.join(" "));
        }
        regions.add(nv, v, c, plan.clone().map(|e| e.b));
        let cu = c as usize;
        for e in plan {
            let bu = e.b as usize;
            busy[bu] |= bit;
            let ps = &rv[e.pieces.0 as usize..e.pieces.1 as usize];
            for &(a, z) in ps {
                occ.insert_range(cu, a.max(block_start[bu]), z.min(block_end[bu]));
            }
            let z = ps.last().unwrap().1.min(block_end[bu]);
            let dps = &dl[e.defs.0..e.defs.1];
            for x in dps {
                let p = x.1;
                occ.insert_range(cu, p.saturating_sub(4).max(block_start[bu]), p + 1);
                chained.push((v, p + 1, p + 1, c));
            }
            let a = if e.entered { block_start[bu] + 1 } else { dps.first().map_or(ps[0].0, |x| x.1 + 1) };
            if e.loads & bit != 0 {
                loading.push((v, a, z, c));
            } else {
                chained.push((v, a, z, c));
            }
        }
        for p in edges {
            let pu = p as usize;
            busy[pu] |= 1u32 << cu;
            let pos = block_end[pu] - 1;
            occ.insert_range(cu, block_end[pu].saturating_sub(5).max(block_start[pu]), block_end[pu]);
            loading.push((v, pos, block_end[pu], c));
        }
    }
}

/// Baseline-tier allocation (cold code, compiled once before it is known to matter; hot code
/// tiers up): one interval per vreg -- the hull of its live positions, no range pieces -- placed
/// by a linear scan in start order; when no register is free, the interval that ends last spills.
/// Positions follow the reverse post order, so without a loop every execution passes them in
/// ascending order and a value lives between its first and its last reference;
/// with a loop, block liveness extends the hulls. No copy affinities (a copy's result takes its
/// source's register when the source ends there), coalescing, spill weights or windows. Saves
/// around calls use the hulls for cost, then exclude calls in holes between live paths.
fn allocate_baseline(options: &relax_session::Options, f: &Func, cfg: &RegConfig, leaf: bool) -> Alloc {
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    // the temporaries in the thread's kept buffers (RaScratch), handed back at the end
    let mut sc = RA_SCRATCH.try_with(|c| c.take()).unwrap_or_default();
    // depth-first from the entry: post order, and whether an edge closes a loop (its target is
    // still on the search stack)
    let mut state = scratch_out(&mut sc.state, nb);
    state.resize(nb, 0);
    let mut post: Vec<u32> = scratch_out(&mut sc.post, nb);
    let mut cyclic = false;
    let mut stack: Vec<(u32, u32)> = scratch_out(&mut sc.stack, 8);
    if leaf {
        // At most two forward-only blocks. The second can be unreachable.
        if nb == 2 && f.blocks[0].term.succs(&f.ops).next().is_some() {
            state[1] = 2;
            post.push(1);
        }
        state[0] = 2;
        post.push(0);
    } else {
        stack.push((0, 0));
        state[0] = 1;
    }
    while let Some(top) = stack.last_mut() {
        let (b, k) = *top;
        match successor_at(&f.ops, &f.blocks[b as usize].term, k as usize) {
            Some(t) => {
                top.1 += 1;
                match state[t as usize] {
                    0 => {
                        state[t as usize] = 1;
                        stack.push((t, 0));
                    }
                    1 => cyclic = true,
                    _ => {}
                }
            }
            None => {
                state[b as usize] = 2;
                post.push(b);
                stack.pop();
            }
        }
    }
    let mut reach: Vec<bool> = scratch_out(&mut sc.reach, nb);
    reach.extend(state.iter().map(|s| *s != 0));
    // positions in reverse post order: every path runs through ascending positions (the backend
    // reads positions only as keys of its own blocks, in any block order)
    let mut block_start = vec![0u32; nb];
    let mut block_end = vec![0u32; nb];
    let mut pos = 0u32;
    for b in post.iter().rev().copied().chain((0..nb as u32).filter(|b| !reach[*b as usize])) {
        block_start[b as usize] = pos;
        pos += 2 * (f.blocks.insts(b as usize).len() as u32 + 1);
        block_end[b as usize] = pos;
        pos += 2;
    }
    #[inline]
    fn touch(start: &mut [u32], end: &mut [u32], v: u32, p: u32) {
        let i = v as usize;
        if p < start[i] {
            start[i] = p;
        }
        if p > end[i] {
            end[i] = p;
        }
    }
    let mut start = vec![u32::MAX; nv];
    let mut end = vec![0u32; nv];
    let mut use_count = vec![0u32; nv];
    let mut hint = scratch_out(&mut sc.hint, nv);
    hint.resize(nv, u32::MAX);
    // (FMA result, a, b): second and third register hints after the accumulator c
    let mut fma_alt: Vec<(u32, u32, u32)> = scratch_out(&mut sc.fma_alt, 4);
    // definitions per vreg (uses are added below)
    let mut refs = scratch_out(&mut sc.refs, nv);
    refs.resize(nv, 0);
    let mut call_pos: Vec<u32> = scratch_out(&mut sc.call_pos, 8);
    // (call position, a result of the call), ascending
    let mut call_res: Vec<(u32, u32)> = scratch_out(&mut sc.call_res, 8);
    // per physical register (ints 0..32, floats 32..64): positions of instructions that clobber it
    let mut clob: [Vec<u32>; 64] = [const { Vec::new() }; 64];
    let mut clob_used = 0u64;
    for p in &f.params {
        touch(&mut start, &mut end, p.vreg.0, 0);
    }
    // ascending positions: call_pos, call_res and clob come out sorted
    for &bi in post.iter().rev() {
        let bi = bi as usize;
        let b = f.blocks.at(bi);
        for (ii, i) in b.insts.iter().enumerate() {
            let p = block_start[bi] + 2 * ii as u32 + 1;
            for_uses(&f.ops, i, |u| {
                use_count[u.0 as usize] += 1;
                touch(&mut start, &mut end, u.0, p);
            });
            for_defs(&f.ops, i, |d| {
                refs[d.0 as usize] += 1;
                touch(&mut start, &mut end, d.0, p + 1)
            });
            // copy hint: the result takes its source's register when the source ends here
            let src = match i {
                Inst::Mov(d, a) | Inst::Conv(_, d, a) | Inst::FUnary(_, _, d, a) | Inst::INeg(_, d, a) | Inst::INot(_, d, a) | Inst::IBit(_, d, a) | Inst::IBinI(_, _, d, a, _) | Inst::IBin(_, _, d, a, _) | Inst::FBin(_, _, d, a, _) => Some((*d, *a)),
                _ => None,
            };
            if let Some((d, a)) = src {
                if d != a && hint[d.0 as usize] == u32::MAX {
                    hint[d.0 as usize] = a.0;
                }
            }
            // an FMA's result: the accumulator's register (x64 vfmadd231), else a's or b's (213)
            if let Inst::FMulAdd(_, _, _, d, a, b2, c) = *i {
                if hint[d.0 as usize] == u32::MAX && d != c {
                    hint[d.0 as usize] = c.0;
                    fma_alt.push((d.0, a.0, b2.0));
                }
            }
            // a call that never returns (panic path: last inst before Unreachable) clobbers
            // nothing anyone reads afterwards: it does not count as a call position
            if is_call_position(&f.ops, i) && !(ii + 1 == b.insts.len() && matches!(b.term, Term::Unreachable)) {
                call_pos.push(p);
                for_defs(&f.ops, i, |d| call_res.push((p, d.0)));
            }
            if let Some(cl) = cfg.clobbers {
                let mut m = cl(options, f, i);
                clob_used |= m;
                while m != 0 {
                    let r = m.trailing_zeros() as usize;
                    m &= m - 1;
                    clob[r].push(p);
                }
            }
        }
        let p = block_end[bi] - 1;
        match &b.term {
            Term::Branch(c, _, _) | Term::Switch(c, _) => {
                use_count[c.0 as usize] += 1;
                touch(&mut start, &mut end, c.0, p);
            }
            Term::BranchCmp(c, _, _) => f.ops.cmp(*c).uses(|u| {
                use_count[u.0 as usize] += 1;
                touch(&mut start, &mut end, u.0, p);
            }),
            _ if let Some(vs) = f.ops.as_ret(&b.term) => {
                for v in vs {
                    use_count[v.0 as usize] += 1;
                    touch(&mut start, &mut end, v.0, p);
                }
            }
            _ => {}
        }
    }
    // a loop: values live around it are live where they are not referenced
    let mut live_in = None;
    if cyclic {
        let tab = OpTab::kept(f, &reach, &mut sc);
        let (words, v2g, g2v, li, lo) = live_raw_sets(f, &reach, &tab, true, None);
        tab.give(&mut sc);
        if words > 0 {
            for &bi in &post {
                let bi = bi as usize;
                let base = bi * words;
                for w in 0..words {
                    let mut m = li[base + w];
                    while m != 0 {
                        let k = m.trailing_zeros() as usize;
                        m &= m - 1;
                        touch(&mut start, &mut end, g2v[w * 64 + k], block_start[bi]);
                    }
                    let mut m = lo[base + w];
                    while m != 0 {
                        let k = m.trailing_zeros() as usize;
                        m &= m - 1;
                        touch(&mut start, &mut end, g2v[w * 64 + k], block_end[bi]);
                    }
                }
            }
        }
        live_in = Some(LiveSets { words, v2g, g2v, sets: li });
    }
    fma_alt.sort_unstable();
    let depths;
    let depth = if leaf { &[0; LEAF_BLOCKS][..nb] } else {
        depths = loop_depths_in(f, &reach, None, &mut sc.walk);
        &depths[..]
    };
    let (mut remat, base_only) = remat_values_in(options, f, &reach, depth, cfg, &mut sc.place);
    // base + k: only inside the base's hull (it holds its one value there); a base that is base + k
    // itself is folded down to its own base at the use, so inside every hull of the chain
    for v in 0..nv {
        if start[v] == u32::MAX {
            continue;
        }
        let mut at = v;
        while let Remat::Offset(b, _) = remat[at] {
            let b = b.0 as usize;
            if base_only[b] {
                break;
            }
            if !(start[b] <= start[v] && end[v] <= end[b]) {
                remat[v] = Remat::No;
                break;
            }
            at = b;
        }
    }
    let mut order: Vec<u64> = scratch_out(&mut sc.order, nv);
    order.extend((0..nv).filter(|&v| start[v] != u32::MAX && !base_only[v]).map(|v| (start[v] as u64) << 32 | v as u64));
    order.sort_unstable();
    // a call strictly inside (s, e)
    let crosses = |s: u32, e: u32| -> bool {
        let k = call_pos.partition_point(|&p| p <= s);
        k < call_pos.len() && call_pos[k] < e
    };
    // an instruction clobbering register r runs over positions p..=p+1
    let clobbered = |r: usize, s: u32, e: u32| -> bool {
        if clob_used & (1u64 << r) == 0 {
            return false;
        }
        let l = &clob[r];
        let k = l.partition_point(|&c| c + 1 < s);
        k < l.len() && l[k] <= e
    };
    // per physical register: the vreg holding it, and up to which position
    let mut owner = [u32::MAX; 64];
    let mut busy = [0u32; 64];
    let mut loc = vec![Loc::None; nv];
    // spilled: Stack(0) until slots are packed below
    let spill = |v: usize, remat: &[Remat]| if remat[v].is_some() { Loc::None } else { Loc::Stack(0) };
    let mut used_callee_int: Vec<u8> = Vec::new();
    let mut used_callee_flt: Vec<u8> = Vec::new();
    let no_callee: Vec<u8> = Vec::new();
    let mut cands: Vec<u8> = scratch_out(&mut sc.cands, 32);
    // Keep the optimized ABI preferences without building copy affinities.
    let mut abi = [u8::MAX; LEAF_VREGS];
    if leaf && !crate::stats::opt_off(options, "-abihint") {
        let floats = !crate::stats::opt_off(options, "-fpabi");
        hint_abi_regs(f, &mut abi, f.param_vregs(), cfg.abi_arg_int, floats);
        for b in &f.blocks {
            if let Some(vals) = f.ops.as_ret(&b.term) {
                hint_abi_regs(f, &mut abi, vals, cfg.abi_ret_int, floats);
            }
        }
    }
    for &k in &order {
        let v = (k & 0xffff_ffff) as usize;
        let (s, e) = (start[v], end[v]);
        let is_int = f.vregs[v].cls() == Cls::I;
        let crossing = crosses(s, e);
        let (caller, callee) = if is_int { (&cfg.int_caller, &cfg.int_callee) } else { (&cfg.flt_caller, &cfg.flt_callee) };
        // a vector crossing a call goes to a caller-saved register (saved/restored around the call
        // in 16 bytes): arm64's callee-saved d8-d15 keep only the low 64 bits
        let callee = if crossing && f.vregs[v].cls().is_vec() { &no_callee } else { callee };
        let base = if is_int { 0 } else { 32 };
        cands.clear();
        if crossing {
            cands.extend_from_slice(callee);
            cands.extend_from_slice(caller);
        } else {
            cands.extend_from_slice(caller);
            cands.extend_from_slice(callee);
        }
        // a value in a caller-saved register is stored and reloaded around each call it crosses:
        // where that costs more than its slot does (a load per use, a store per def), it spills
        let ncalls = if crossing { call_pos.partition_point(|&p| p < e) - call_pos.partition_point(|&p| p <= s) } else { 0 };
        let caller_ok = 2 * ncalls as u32 <= refs[v] + use_count[v];
        let usable = |c: u8| (caller_ok || callee.contains(&c)) && !clobbered(base + c as usize, s, e);
        let free = |c: u8| {
            let r = base + c as usize;
            (owner[r] == u32::MAX || busy[r] < s) && usable(c)
        };
        let try_hint = |h: u32| match h {
            h if h == u32::MAX || f.vregs[h as usize].cls() != f.vregs[v].cls() => None,
            h => match loc[h as usize] {
                Loc::Reg(c) | Loc::Flt(c) if cands.contains(&c) && (!crossing || callee.is_empty() || callee.contains(&c)) && free(c) => Some(c),
                _ => None,
            },
        };
        let pref = if leaf { abi[v] } else { u8::MAX };
        let hinted = (pref != u8::MAX && caller.contains(&pref) && free(pref)).then_some(pref)
            .or_else(|| try_hint(hint[v])).or_else(|| {
                let k = fma_alt.binary_search_by_key(&(v as u32), |x| x.0).ok()?;
                try_hint(fma_alt[k].1).or_else(|| try_hint(fma_alt[k].2))
            });
        let mut chosen = hinted.or_else(|| cands.iter().copied().find(|&c| free(c)));
        if chosen.is_none() && !remat[v].is_some() {
            // the interval ending last gives up its register (spilled everywhere)
            let mut best: Option<(u8, u32)> = None;
            for &c in &cands {
                let r = base + c as usize;
                if busy[r] > e && best.map_or(true, |b| busy[r] > b.1) && usable(c) {
                    best = Some((c, busy[r]));
                }
            }
            if let Some((c, _)) = best {
                let w = owner[base + c as usize] as usize;
                loc[w] = spill(w, &remat);
                chosen = Some(c);
            }
        }
        loc[v] = match chosen {
            Some(c) => {
                owner[base + c as usize] = v as u32;
                busy[base + c as usize] = e;
                if callee.contains(&c) {
                    let used = if is_int { &mut used_callee_int } else { &mut used_callee_flt };
                    if !used.contains(&c) {
                        used.push(c);
                    }
                }
                if is_int {
                    Loc::Reg(c)
                } else {
                    Loc::Flt(c)
                }
            }
            None => spill(v, &remat),
        };
    }
    // spill slots shared by values whose intervals never meet (start order: a slot is free once
    // its last value ended)
    let mut spill_bytes = 0u32;
    if order.iter().any(|&k| matches!(loc[(k & 0xffff_ffff) as usize], Loc::Stack(_))) {
        let share = slot_share_on(options);
        // Each size class exposes the slot whose value dies first.
        let mut slots: [BinaryHeap<Reverse<(u32, i32)>>; 4] = Default::default();
        for &k in &order {
            let v = (k & 0xffff_ffff) as usize;
            if !matches!(loc[v], Loc::Stack(_)) {
                continue;
            }
            let cls = f.vregs[v].cls();
            let heap = &mut slots[match cls { Cls::V128 => 1, Cls::V256 => 2, Cls::V512 => 3, _ => 0 }];
            loc[v] = Loc::Stack(if share {
                reuse_expired(heap, start[v], end[v], &mut spill_bytes, cls.spill_bytes())
            } else {
                spill_bytes = grow_spill(spill_bytes, cls);
                spill_bytes as i32
            });
        }
    }
    // An interval can span an unrelated path, e.g. an Invoke's return value
    // across a cleanup call on the unwind edge. Do not save an undefined
    // register there. Keep the whole interval for implicit reads by remat.
    let save_live = nb > 1 && !call_pos.is_empty() && !crate::stats::opt_off(options, "-savelive");
    // The copy hints are no longer used. Mark bases which can be read
    // without an explicit operand in the instruction stream.
    let implicit = &mut hint;
    if save_live {
        implicit.fill(0);
        for (i, rm) in remat.iter().enumerate() {
            if let Remat::Offset(base, _) = rm {
                if loc[i] == Loc::None { implicit[base.0 as usize] = 1; }
            }
        }
    }
    // One slot per caller-saved value, only where a call crosses the value.
    let mut saves = scratch_out(&mut sc.saves, 8);
    for v in 0..nv {
        let saved = match loc[v] {
            Loc::Reg(c) => !cfg.int_callee.contains(&c),
            Loc::Flt(c) => f.vregs[v].cls().is_vec() || !cfg.flt_callee.contains(&c),
            _ => false,
        };
        if !saved || !crosses(start[v], end[v]) {
            continue;
        }
        let mut slot = 0;
        let (mut def_block, mut first_def) = (usize::MAX, usize::MAX);
        let from = call_pos.partition_point(|&p| p <= start[v]);
        for &p in &call_pos[from..] {
            if p >= end[v] {
                break;
            }
            if call_res.binary_search(&(p, v as u32)).is_ok() {
                continue;
            }
            if save_live && implicit[v] == 0 {
                // post is in descending position order. A value from
                // another block must be live on entry or defined locally.
                let bi = post[post.partition_point(|&b| block_start[b as usize] > p)] as usize;
                let bs = block_start[bi];
                if start[v] < bs && !live_in.get_or_insert_with(|| live_in_sets(f, &reach)).has(bi, v as u32) {
                    // Calls are sorted. Scan a block with a hole at most
                    // once for this vreg, including a loop-carried def.
                    if def_block != bi {
                        def_block = bi;
                        first_def = f.blocks.insts(bi).iter().position(|i| {
                            let mut defines = false;
                            for_defs(&f.ops, i, |d| defines |= d.0 as usize == v);
                            defines
                        }).unwrap_or(usize::MAX);
                    }
                    if first_def >= ((p - bs) / 2) as usize {
                        continue;
                    }
                }
            }
            if slot == 0 {
                spill_bytes = grow_spill(spill_bytes, f.vregs[v].cls());
                slot = spill_bytes as i32;
            }
            saves.push((p, (VReg(v as u32), slot)));
        }
    }
    let calls_saved = PosLists::from_entries(&mut saves);
    scratch_in(&mut sc.saves, saves);
    for v in 0..nv {
        if !matches!(loc[v], Loc::None) {
            remat[v] = Remat::No;
        }
    }
    asm_callee_writes(f, cfg, &mut used_callee_int, &mut used_callee_flt);
    scratch_in(&mut sc.state, state);
    scratch_in(&mut sc.post, post);
    scratch_in(&mut sc.stack, stack);
    scratch_in(&mut sc.reach, reach);
    scratch_in(&mut sc.hint, hint);
    scratch_in(&mut sc.fma_alt, fma_alt);
    scratch_in(&mut sc.refs, refs);
    scratch_in(&mut sc.call_pos, call_pos);
    scratch_in(&mut sc.call_res, call_res);
    scratch_in(&mut sc.order, order);
    scratch_in(&mut sc.cands, cands);
    scratch_in(&mut kept_box(&mut sc.place).remat.base_only, base_only);
    trim_slot(&mut sc.place, PlaceScratch::keep);
    let _ = RA_SCRATCH.try_with(|c| c.set(sc));
    Alloc { loc, used_callee_int, used_callee_flt, spill_bytes, block_start, block_end, saves: calls_saved, start, end, uses: use_count, remat, windows: Vec::new(), chained: Vec::new(), save_skip: Default::default(), restore_skip: Default::default(), store_skip: Default::default(), exit_stores: Default::default(), entry_saves: Default::default(), copy_reg: Default::default() }
}

/// Rematerialisable values: one definition by a constant-like instruction, not parameters.
/// Call arguments and returned values among them are recomputed straight into their argument /
/// result register (MLoc::K). Returns (per vreg its recomputation, whether it is a stack-slot
/// address used only as a memory base: such a value never takes a register).
fn remat_values(options: &relax_session::Options, f: &Func, reach: &[bool], depth: &[u32], cfg: &RegConfig) -> (Vec<Remat>, Vec<bool>) {
    ra_scratch(|s| {
        let found = remat_values_in(options, f, reach, depth, cfg, &mut s.place);
        // (`base_only` comes back, and counts, with the placement that uses it)
        trim_slot(&mut s.place, PlaceScratch::keep);
        found
    })
}

/// The caller hands `base_only` back, then trims the slot.
fn remat_values_in(options: &relax_session::Options, f: &Func, reach: &[bool], depth: &[u32], cfg: &RegConfig, slot: &mut Option<Box<PlaceScratch>>) -> (Vec<Remat>, Vec<bool>) {
    // The baseline allocator and the proactive splitter can need these
    // decisions before placement has gathered operand facts.
    let sc = kept_box(slot);
    let PlaceScratch { refs, remat: remat_sc, .. } = &mut *sc;
    let mut term_regs = scratch_out(&mut remat_sc.term_regs, 8);
    scratch_fill(refs, f.vregs.len(), VregRefs::default());
    for p in &f.params { refs[p.vreg.0 as usize].param = true; }
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] { continue; }
        for i in b.insts {
            for_defs(&f.ops, i, |d| refs[d.0 as usize].defs += 1);
        }
        if depth[bi] != 0 {
            let mut used = |r: VReg| {
                let d = &mut refs[r.0 as usize].max_depth;
                *d = (*d).max(depth[bi]);
            };
            for i in b.insts { for_uses(&f.ops, i, &mut used); }
            term_uses(&f.ops, &b.term, &mut term_regs);
            term_regs.iter().copied().for_each(used);
        }
    }
    let found = remat_from_refs(options, f, reach, depth, cfg, refs, None, remat_sc);
    scratch_in(&mut remat_sc.term_regs, term_regs);
    found
}

fn remat_from_refs(options: &relax_session::Options, f: &Func, reach: &[bool], depth: &[u32], cfg: &RegConfig, refs: &[VregRefs], tab: Option<&OpTab>, sc: &mut RematScratch) -> (Vec<Remat>, Vec<bool>) {
    let nv = f.vregs.len();
    let RematScratch { base_only, nonbase, argret, kdefs, movs, offsets, copy_of, round, term_regs: _ } = sc;
    let mut remat: Vec<Remat> = vec![Remat::No; nv];
    let mut base_only = scratch_out(base_only, nv);
    base_only.resize(nv, false);
    if remat_on(options) {
        let slots = tab.is_none_or(|t| t.slot_addr);
        let derived = tab.is_none_or(|t| t.offset);
        scratch_fill(nonbase, if slots { nv } else { 0 }, false);
        // A pool load or symbol address hoisted out of a loop should keep its register
        // through the deeper uses.
        let keep_hoisted = !crate::stats::opt_off(options, "-licmconst");
        // Only repeated integer definitions can share a recomputation.
        kdefs.clear();
        scratch_ready(movs, 8);
        // call arguments and returned values (no Remat::Offset for them)
        scratch_fill(argret, if derived { nv } else { 0 }, false);
        // `d = base + k` instructions: (d, base) -- whether that read of base needs it in a
        // register is decided with d's recomputation, below
        scratch_ready(offsets, 8);
        // RELAX_OPT=-slotbase: a slot's address takes a register when `+ k` or a copy reads it
        let slot_base = !crate::stats::opt_off(options, "-slotbase");
        for (bi, b) in f.blocks.iter().enumerate() {
            if !reach[bi] {
                continue;
            }
            for (ii, i) in b.insts.iter().enumerate() {
                match i {
                    Inst::Iconst(d, k) => {
                        let v = d.0 as usize;
                        if refs[v].defs > 1 {
                            if kdefs.is_empty() { scratch_fill(kdefs, nv, 0u32); }
                            if kdefs[v] == 0 || remat[v] == Remat::Const(*k) {
                                kdefs[v] += 1;
                            }
                        }
                        remat[v] = Remat::Const(*k);
                    }
                    Inst::SlotAddr(d, n) => remat[d.0 as usize] = Remat::Slot(*n),
                    Inst::Addr(d, a) if (!keep_hoisted || depth[bi] >= refs[d.0 as usize].max_depth)
                        && SymClass::of(cfg.sym_class, a.id) != SymClass::Domain => remat[d.0 as usize] = Remat::Addr(*a),
                    Inst::FnAddr(d, n) => remat[d.0 as usize] = Remat::FnAddr(*n),
                    Inst::VConst(d, bits) => remat[d.0 as usize] = Remat::VConst(*bits),
                    Inst::Fconst(d, bits, w) if cfg.fconst_remat && (!keep_hoisted || depth[bi] >= refs[d.0 as usize].max_depth
                        || *bits == 0 || crate::passes::a64_fmov_imm(*bits, *w)) => remat[d.0 as usize] = Remat::FConst(*bits, *w),
                    Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, d, b2, k) if *k == *k as i32 as i64 => remat[d.0 as usize] = Remat::Offset(*b2, *k as i32),
                    Inst::Mov(d, s2) => movs.push((d.0, s2.0)),
                    _ if let Some(CallRef { callee: c, args: a, .. }) = f.ops.as_call(i) => {
                        if derived { a.iter().for_each(|v| argret[v.0 as usize] = true); }
                        if slots {
                            if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c {
                                nonbase[v.0 as usize] = true;
                            }
                        }
                    }
                    _ => {}
                }
                // Only a slot address can be a base-only value.
                if !slots { continue; }
                match i {
                    Inst::Load(_, _, _, _) => {}
                    // both ends of a copy are memory bases
                    Inst::Copy(..) if slot_base => {}
                    Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, d, b2, k) if slot_base && *k == *k as i32 as i64 => offsets.push((d.0, b2.0)),
                    _ if let Some(CallRef { args: a, .. }) = f.ops.as_call(i) => a.iter().for_each(|v| nonbase[v.0 as usize] = true),
                    Inst::Store(_, _, _, s2) => nonbase[s2.0 as usize] = true,
                    Inst::LoadX(_, _, b2, x, _, _) => {
                        nonbase[x.0 as usize] = true;
                        if !cfg.slot_index_free {
                            nonbase[b2.0 as usize] = true;
                        }
                    }
                    Inst::StoreX(_, b2, x, _, _, s2) => {
                        nonbase[x.0 as usize] = true;
                        nonbase[s2.0 as usize] = true;
                        if !cfg.slot_index_free {
                            nonbase[b2.0 as usize] = true;
                        }
                    }
                    _ => if let Some(t) = tab {
                        for &u in t.uses(t.first[bi] as usize + ii) { nonbase[u as usize] = true; }
                    } else {
                        for_uses(&f.ops, i, |u| nonbase[u.0 as usize] = true);
                    }
                }
            }
            match &b.term {
                _ if let Some(vs) = f.ops.as_ret(&b.term) => vs.iter().for_each(|v| {
                    if slots { nonbase[v.0 as usize] = true; }
                    if derived { argret[v.0 as usize] = true; }
                }),
                Term::Branch(c, _, _) | Term::Switch(c, _) if slots => nonbase[c.0 as usize] = true,
                Term::BranchCmp(c, _, _) if slots => f.ops.cmp(*c).uses(|u| nonbase[u.0 as usize] = true),
                _ => {}
            }
        }
        // Round trips `t = v .. v = t` (t defined once by that copy)
        // give v back the value it had before the split.
        round.clear();
        if derived && !movs.is_empty() {
            scratch_fill(copy_of, nv, u32::MAX);
            for &(d, s2) in movs.iter() {
                if refs[d as usize].defs == 1 { copy_of[d as usize] = s2; }
            }
            scratch_fill(round, nv, 0u32);
            for &(d, s2) in movs.iter() {
                if copy_of[s2 as usize] == d { round[d as usize] += 1; }
            }
        }
        // An Offset base holds one value for the whole function: a parameter no instruction
        // redefines, or a value with one definition (round trips aside).
        let fixed = |v: VReg| {
            let v = v.0 as usize;
            let n = refs[v].defs - round.get(v).copied().unwrap_or(0);
            f.vregs[v].cls() == Cls::I && if refs[v].param { n == 0 } else { n == 1 }
        };
        for (d, candidate) in remat.iter_mut().enumerate() {
            if !candidate.is_some() { continue; }
            let same_const = matches!(*candidate, Remat::Const(_)) && kdefs.get(d) == Some(&refs[d].defs);
            let valid = match *candidate {
                Remat::VConst(_) => matches!(f.vregs[d].cls(), Cls::V128 | Cls::V256 | Cls::V512),
                Remat::FConst(_, w) => f.vregs[d].cls() == if w { Cls::F64 } else { Cls::F32 },
                Remat::Offset(b, _) => f.vregs[d].cls() == Cls::I && !argret[d] && fixed(b) && b.0 as usize != d,
                _ => f.vregs[d].cls() == Cls::I,
            };
            if refs[d].param || (refs[d].defs != 1 && !same_const) || !valid {
                *candidate = Remat::No;
            } else {
                base_only[d] = matches!(*candidate, Remat::Slot(..)) && !nonbase[d];
            }
        }
        // a single-def copy of such a value is the same value (chains: a few rounds)
        for _ in 0..3 {
            let mut more = false;
            for &(d, s2) in movs.iter() {
                let (d, s2) = (d as usize, s2 as usize);
                if !remat[d].is_some() && remat[s2].is_some() && refs[d].defs == 1 && !refs[d].param && f.vregs[d].cls() == Cls::I && !(matches!(remat[s2], Remat::Offset(..)) && argret[d]) {
                    remat[d] = remat[s2];
                    base_only[d] = matches!(remat[d], Remat::Slot(..)) && !nonbase[d];
                    more = true;
                }
            }
            if !more {
                break;
            }
        }
        if slot_base && slots && !offsets.is_empty() {
            // a sum kept as a value (not recomputed, or read as one) reads its base in a register
            loop {
                let mut more = false;
                for &(d, b2) in offsets.iter() {
                    let (d, b2) = (d as usize, b2 as usize);
                    if !(matches!(remat[d], Remat::Offset(..)) && !nonbase[d]) && !nonbase[b2] {
                        nonbase[b2] = true;
                        more = true;
                    }
                }
                if !more {
                    break;
                }
            }
            for v in 0..nv {
                base_only[v] = !nonbase[v] && matches!(remat[v], Remat::Slot(..));
            }
            // a slot's address + k read only as a memory base is [frame + constant] too: no
            // register, and nothing to spill or save around a call
            loop {
                let mut more = false;
                for &(d, b2) in offsets.iter() {
                    let (d, b2) = (d as usize, b2 as usize);
                    if !base_only[d] && !nonbase[d] && base_only[b2] && matches!(remat[d], Remat::Offset(b3, _) if b3.0 as usize == b2) {
                        base_only[d] = true;
                        more = true;
                    }
                }
                if !more {
                    break;
                }
            }
        }
    }
    (remat, base_only)
}

/// How often each block runs, relative: an annotated body's supplied frequencies directly
/// (e.g. cold deopt/guard exits from `js_jit` with `0.0001` vs `1.0`); otherwise `8^loop depth`
/// (capped), which structural frequencies raise up to 8x.
fn block_weights(options: &relax_session::Options, f: &Func, reach: &[bool], freq: Option<&[f32]>, depth: &[u32]) -> Vec<f32> {
    if let Some(fr) = freq {
        if fr.len() == f.blocks.len() && f.blocks.iter().any(|b| b.count() >= 0.0) && !crate::stats::opt_off(options, "-cntweights") {
            return fr.to_vec();
        }
    }
    let mut wts = static_weights(f, reach, depth);
    if let Some(fr) = freq.filter(|x| x.len() == f.blocks.len()) {
        // static estimate as the base, samples raise a block up to 8x: tier-up happens after a
        // handful of samples (glyph_cache: 9 of 176 blocks sampled, values 0.5 / 1.0), too
        // few to rank the blocks of a hot loop on their own
        for (s, x) in wts.iter_mut().zip(fr) { *s *= 1.0 + 7.0 * x; }
    }
    wts
}

/// Static block weights: 8^loop depth (capped), panic / unwind paths (blocks that can only end in
/// Unreachable or Resume, and landing pads) ~0.
fn static_weights(f: &Func, reach: &[bool], depth: &[u32]) -> Vec<f32> {
    let nb = f.blocks.len();
    let cold = crate::dom::cold_blocks(f, reach);
    (0..nb).map(|b| if cold[b] { 0.001 } else { 8f32.powi(depth[b].min(DEPTH_CAP) as i32) }).collect()
}

/// Whether the entry DFS used by loop_depths finds any back edge, including in irreducible flow.
#[cfg(any(target_arch = "aarch64", test, feature = "cross-backends"))]
pub(crate) fn has_dfs_back_edge(f: &Func, reach: &[bool]) -> bool {
    if forward_edges(f, reach) {
        return false;
    }
    let mut state = vec![0u8; f.blocks.len()];
    let mut stack = vec![(0, f.blocks[0].term.succs(&f.ops))];
    state[0] = 1;
    while let Some((b, succs)) = stack.last_mut() {
        if let Some(t) = succs.next() {
            let t = t as usize;
            match state[t] {
                1 => return true,
                0 => {
                    state[t] = 1;
                    stack.push((t, f.blocks[t].term.succs(&f.ops)));
                }
                _ => {}
            }
        } else {
            state[*b] = 2;
            stack.pop();
        }
    }
    false
}

/// Loop depth per block: the number of loops holding it. Loops from a depth-first search: an
/// edge to a block still on the search stack closes a loop over the blocks that reach its source
/// without passing the header inside its DFS subtree (the natural loop for reducible flow).
/// Paths from other entries into an irreducible loop do not make those entries repeat.
/// Block order is no guide:
/// rotated loops keep hot blocks after their latch. Linear in the blocks plus the loop bodies.
#[inline(never)]
pub fn loop_depths(f: &Func, reach: &[bool]) -> Vec<u32> {
    loop_depths_with_preds(f, reach, None)
}

/// `loop_depths`, over the reachable blocks' predecessors when the caller holds them.
pub(crate) fn loop_depths_with_preds(f: &Func, reach: &[bool], cached: Option<&PredGraph>) -> Vec<u32> {
    // no edge to an earlier or the same block: no loop (every loop has one)
    if forward_edges(f, reach) { return vec![0; f.blocks.len()]; }
    ra_scratch(|s| loop_walk_kept(f, cached, &mut s.walk))
}

/// `loop_depths_with_preds` for a caller that holds the thread's RaScratch
fn loop_depths_in(f: &Func, reach: &[bool], cached: Option<&PredGraph>, slot: &mut Option<Box<WalkScratch>>) -> Vec<u32> {
    if forward_edges(f, reach) { return vec![0; f.blocks.len()]; }
    loop_walk_kept(f, cached, slot)
}

fn loop_walk_kept(f: &Func, cached: Option<&PredGraph>, slot: &mut Option<Box<WalkScratch>>) -> Vec<u32> {
    let depth = loop_walk_in(f, cached, kept_box(slot));
    trim_slot(slot, WalkScratch::keep);
    depth
}

/// The loop depths, and the back edges that close the loops: (header, source), sorted.
pub(crate) fn loop_walk(f: &Func, cached: Option<&PredGraph>) -> (Vec<u32>, Vec<(u32, u32)>) {
    ra_scratch(|r| {
        let s = kept_box(&mut r.walk);
        let depth = loop_walk_in(f, cached, s);
        // (no allocation without a loop)
        let latches = s.latches.clone();
        trim_slot(&mut r.walk, WalkScratch::keep);
        (depth, latches)
    })
}

#[derive(Clone, Copy)]
struct Visit {
    /// First and last preorder number in the subtree. A zero first means new,
    /// a nonzero first with a zero last means still on the search stack.
    first: u32,
    last: u32,
    /// The last edge walked into the block (without the caller's predecessors).
    edge: u32,
    /// The last loop found to hold the block.
    in_loop: u32,
}

/// `loop_walk`, its back edges left in `s.latches`
#[inline(never)]
fn loop_walk_in(f: &Func, cached: Option<&PredGraph>, s: &mut WalkScratch) -> Vec<u32> {
    let WalkScratch { visit, latches, edges, stack, work } = s;
    let nb = f.blocks.len();
    let mut depth = vec![0u32; nb];
    scratch_fill(visit, nb, Visit { first: 0, last: 0, edge: u32::MAX, in_loop: u32::MAX });
    let mut clock = 1u32;
    visit[0].first = clock;
    latches.clear();
    // Per edge walked its source, and the edge into the same block before it.
    scratch_ready(edges, if cached.is_some() { 0 } else { 2 * nb });
    scratch_ready(stack, nb);
    stack.push(Frame::new(f, 0));
    while let Some(top) = stack.last_mut() {
        let b = top.block;
        match top.step(f) {
            Some(t) => {
                let to = &mut visit[t as usize];
                if cached.is_none() {
                    edges.push((b, std::mem::replace(&mut to.edge, edges.len() as u32)));
                }
                if to.first == 0 {
                    clock += 1;
                    to.first = clock;
                    stack.push(Frame::new(f, t));
                } else if to.last == 0 {
                    if latches.is_empty() { scratch_ready(latches, 8); }
                    latches.push((t, b));
                }
            }
            None => {
                visit[b as usize].last = clock;
                stack.pop();
            }
        }
    }
    if latches.is_empty() {
        return depth;
    }
    latches.sort_unstable();
    scratch_ready(work, 8);
    let mut k = 0;
    while k < latches.len() {
        let h = latches[k].0;
        let mark = k as u32;
        let Visit { first, last, .. } = visit[h as usize];
        visit[h as usize].in_loop = mark;
        depth[h as usize] += 1;
        while k < latches.len() && latches[k].0 == h {
            work.push(latches[k].1);
            k += 1;
        }
        while let Some(x) = work.pop() {
            if visit[x as usize].in_loop == mark {
                continue;
            }
            visit[x as usize].in_loop = mark;
            depth[x as usize] += 1;
            let mut enter = |p: u32| {
                let from = &visit[p as usize];
                if from.in_loop != mark && (first..=last).contains(&from.first) {
                    work.push(p);
                }
            };
            if let Some(preds) = cached {
                preds[x as usize].iter().copied().for_each(enter);
            } else {
                let mut e = visit[x as usize].edge;
                while let Some(&(p, before)) = edges.get(e as usize) {
                    enter(p);
                    e = before;
                }
            }
        }
    }
    depth
}

/// Copy affinities: for every `Mov(d, s)` of one class, d and s prefer one register (weighted by
/// 8^loop depth); an operation's result prefers an operand that dies there (two-address machines:
/// the first operand, or either operand of a commutative op). Per vreg, strongest first.
#[derive(Default)]
struct Aff {
    e: Vec<(u32, f32)>,
    off: Vec<u32>,
}

impl Aff {
    #[inline]
    fn of(&self, v: u32) -> &[(u32, f32)] {
        &self.e[self.off[v as usize] as usize..self.off[v as usize + 1] as usize]
    }
}

/// Does a range of `v` end exactly at position p (v dies at the instruction using it at p)?
#[inline]
fn dies_at(ranges: &Ranges, v: u32, p: u32) -> bool {
    let r = ranges.of(v);
    if let &[(a, b)] = r { return a <= p && p == b; }
    let k = r.partition_point(|x| x.1 < p);
    k < r.len() && r[k].1 == p && r[k].0 <= p
}

#[inline(never)]
fn affinities(f: &Func, reach: &[bool], block_start: &[u32], ranges: &Ranges, wts: &[f32], edges: &mut Vec<(u32, u32, f32)>, aff: &mut Aff) {
    let nv = f.vregs.len();
    let Aff { e, off } = aff;
    scratch_ready(edges, 8);
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        let w = wts[bi];
        for (ii, i) in b.insts.iter().enumerate() {
            let p = block_start[bi] + 2 * ii as u32 + 1;
            match i {
                Inst::Mov(d, s2) => {
                    if d != s2 && f.cls(*d) == f.cls(*s2) {
                        edges.push((d.0, s2.0, w));
                    }
                    continue;
                }
                // fused multiply-add accumulates in place on both targets (arm64 fmla/fmls
                // vd += vn*vm, x64 vfmadd231 d += a*b): the result prefers the addend's register
                Inst::VFma(_, _, _, _, d, _, _, c) => {
                    if d != c && dies_at(ranges, c.0, p) {
                        edges.push((d.0, c.0, w));
                    }
                    continue;
                }
                // scalar FMA: x64 writes the result in place over c (vfmadd231), a (213) or b (213
                // with a and b swapped), arm64 fmadd has a separate destination: the operand that
                // dies here, addend first
                Inst::FMulAdd(_, _, _, d, a, b2, c) => {
                    if let Some(s2) = [*c, *a, *b2].into_iter().find(|s2| *s2 != *d && dies_at(ranges, s2.0, p)) {
                        edges.push((d.0, s2.0, w));
                    }
                    continue;
                }
                // a select writes its result over either input (x64: cmov over the second, or over the
                // first on the inverse condition; a float select's first move; arm64 csel has its own
                // destination): the result prefers the input that dies here, and no copy comes first.
                // The first input first: x64's SSE min / max (`minsd d, b`) writes in place only over it
                Inst::Sel(d, _, a, b2) | Inst::SelCmp(d, _, a, b2) => {
                    if let Some(s2) = [*a, *b2].into_iter().find(|s2| *s2 != *d && f.cls(*s2) == f.cls(*d) && dies_at(ranges, s2.0, p)) {
                        edges.push((d.0, s2.0, w));
                    }
                    continue;
                }
                _ => {}
            }
            let (d, a, b2, comm) = match i {
                Inst::Conv(_, d, s2) | Inst::FUnary(_, _, d, s2) | Inst::INeg(_, d, s2) | Inst::INot(_, d, s2) | Inst::IBit(_, d, s2) | Inst::IBinI(_, _, d, s2, _) => (*d, *s2, None, false),
                Inst::IBin(op, _, d, x, y) => (*d, *x, Some(*y), matches!(op, IOp::Add | IOp::Mul | IOp::And | IOp::Or | IOp::Xor)),
                Inst::FBin(op, _, d, x, y) => (*d, *x, Some(*y), matches!(op, FOp::Add | FOp::Mul | FOp::Min | FOp::Max)),
                _ => continue,
            };
            if f.cls(d) != f.cls(a) {
                continue;
            }
            if d != a && dies_at(ranges, a.0, p) {
                edges.push((d.0, a.0, w));
            } else if let Some(b2) = b2 {
                if comm && d != b2 && dies_at(ranges, b2.0, p) {
                    edges.push((d.0, b2.0, w));
                }
            }
        }
    }
    // Scatter each undirected edge to its two partners. Filling backwards
    // keeps source order, including the order of sums for duplicate edges.
    scratch_fill(off, nv + 1, 0u32);
    e.clear();
    if edges.is_empty() {
        return;
    }
    for &(a, b, _) in edges.iter() {
        off[a as usize] += 1;
        off[b as usize] += 1;
    }
    for i in 0..nv {
        off[i + 1] += off[i];
    }
    scratch_fill(e, edges.len() * 2, (0u32, 0f32));
    for &(a, b, w) in edges.iter().rev() {
        off[a as usize] -= 1;
        off[b as usize] -= 1;
        e[off[a as usize] as usize] = (b, w);
        e[off[b as usize] as usize] = (a, w);
    }
    // Most vregs have one partner or none. Only sort within each list,
    // combining repeated partners before ranking them by decreasing weight.
    let mut n = 0;
    for v in 0..nv {
        let (lo, hi) = (off[v] as usize, off[v + 1] as usize);
        off[v] = n as u32;
        if hi == lo { continue; }
        if hi == lo + 1 {
            e[n] = e[lo];
            n += 1;
            continue;
        }
        let start = n;
        e[lo..hi].sort_by_key(|x| x.0);
        for i in lo..hi {
            let item = e[i];
            if n > start && e[n - 1].0 == item.0 {
                e[n - 1].1 += item.1;
            } else {
                e[n] = item;
                n += 1;
            }
        }
        e[start..n].sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    }
    off[nv] = n as u32;
    e.truncate(n);
}

/// Keep the first observed weight for each pair. The index is explicit so
/// ordering equal keys never depends on the sorting implementation.
fn add_equal_pairs(pairs: &mut Vec<(f32, u32, u32)>, aff: &Aff, equal: Vec<(f32, u32, u32)>) -> Vec<(u32, u32)> {
    let mut sorted: Vec<_> = equal.into_iter().enumerate().map(|(i, (w, a, b))| (a, b, i, w)).collect();
    sorted.sort_unstable_by_key(|&(a, b, i, _)| (a, b, i));
    sorted.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
    let mut keys = Vec::with_capacity(sorted.len());
    for (a, b, _, w) in sorted {
        keys.push((a, b));
        // Affinities are symmetric. A frequently copied source can have
        // thousands of partners while its destinations have just one.
        let (from, to) = if aff.of(a).len() <= aff.of(b).len() { (a, b) } else { (b, a) };
        if !aff.of(from).iter().any(|&(u, _)| u == to) {
            pairs.push((w, a, b));
        }
    }
    keys
}

/// Copies whose two values may share a register although both stay live: `d = s` (a `Mov`, or an
/// integer cast the backends emit as a plain move -- upper bits nobody reads, or a source already
/// zero above the target width; the condition both backends' `Conv::IntToInt` use) where every definition
/// of d copies s and s is not redefined anywhere d is live. Wherever both are live they hold the
/// same bits, so they do not interfere (LLVM's coalescer joins such copies by value number). A cast
/// of a value that stays live (`entry as u8` as a shift count, `entry` read again after) then needs
/// no copy. (weight, lower vreg, higher vreg).
#[allow(clippy::too_many_arguments)]
fn equal_copies(options: &relax_session::Options, f: &Func, reach: &[bool], tab: &OpTab, block_start: &[u32], ranges: &Ranges, wts: &[f32], remat: &[Remat], refs: &[VregRefs]) -> Vec<(f32, u32, u32)> {
    let nv = f.vregs.len();
    if !tab.copies { return Vec::new(); }
    let mut cand: Vec<(u32, u32, f32, u8)> = Vec::new(); // (d, s, weight, cast width or 0 for a Mov)
    let mut any_cast = false;
    let mut multi = Vec::new();
    let repeated = !f.baseline() && !crate::stats::opt_off(options, "-repeatcopy");
    let mut copies = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        for i in b.insts {
            let (d, s2, cast) = match *i {
                Inst::Mov(d, s2) => (d, s2, 0),
                // (bits | 0x80 for a signed target)
                Inst::Conv(Conv::IntToInt(it), d, s2) => (d, s2, it.bits | if it.signed { 0x80 } else { 0 }),
                _ => continue,
            };
            if d == s2 || f.cls(d) != f.cls(s2) || f.cls(d).is_vec() || remat[d.0 as usize].is_some() || remat[s2.0 as usize].is_some() {
                continue;
            }
            let dst = &refs[d.0 as usize];
            if dst.param { continue; }
            if dst.defs != 1 {
                // A rotated loop can repeat d = s at entry and on every
                // latch. Count just copies of the first source. Only the
                // last one can prove all definitions were that same move.
                if !repeated || cast != 0 { continue; }
                if copies.is_empty() { copies.resize(nv, (0u32, 0u32)); }
                let (src, n) = &mut copies[d.0 as usize];
                if *n == 0 { *src = s2.0; }
                if *src != s2.0 { continue; }
                *n += 1;
                if *n != dst.defs { continue; }
            }
            // Disjoint copies already have an affinity (a dying source
            // for a cast). Equality can only permit an overlapping join.
            if ranges.of(s2.0).last().unwrap().1 < ranges.of(d.0)[0].0 { continue; }
            let src = &refs[s2.0 as usize];
            if src.defs > 1 {
                if multi.is_empty() { multi.resize(nv, false); }
                multi[s2.0 as usize] = true;
            }
            any_cast |= cast != 0;
            cand.push((d.0, s2.0, wts[bi], cast));
        }
    }
    if cand.is_empty() {
        return Vec::new();
    }
    let (low, zero) = if any_cast {
        let low = crate::passes::low_bits_only(options, f);
        let zero = crate::passes::zero_above(options, f, &low);
        (low, zero)
    } else {
        (Vec::new(), Vec::new())
    };
    // Single definitions were recorded in the operand walk. Parameters
    // are defined at position 0, outside every open-closed interval (a, b].
    let mut off = Vec::new();
    let mut pos = Vec::new();
    if !multi.is_empty() {
        let mut n = 0u32;
        for (v, &needed) in multi.iter().enumerate() {
            if needed { n += refs[v].defs; }
            off.push(n);
        }
        off.push(n);
        pos.resize(n as usize, 0u32);
        for (bi, b) in f.blocks.iter().enumerate().rev() {
            if !reach[bi] { continue; }
            let k0 = tab.first[bi] as usize;
            for ii in (0..b.insts.len()).rev() {
                for &d in tab.defs(k0 + ii) {
                    if multi[d as usize] {
                        off[d as usize] -= 1;
                        pos[off[d as usize] as usize] = block_start[bi] + 2 * ii as u32 + 2;
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    for (d, s2, w, cast) in cand {
        // a cast is a plain move: its upper bits nobody reads, or its source zero above fewer bits
        if cast != 0 && !(low[d as usize] || crate::passes::cast_is_move(zero[s2 as usize], IntTy { bits: cast & 0x7f, signed: cast & 0x80 != 0 })) {
            continue;
        }
        let rd = ranges.of(d);
        let src = &refs[s2 as usize];
        let qs = if src.defs > 1 {
            &pos[off[s2 as usize] as usize..off[s2 as usize + 1] as usize]
        } else {
            std::slice::from_ref(&src.def_pos)
        };
        // Both `qs` and `rd` are sorted ascending: two-pointer check for any q in (a, b]
        let (mut qi, mut ri) = (0usize, 0usize);
        let mut conflicts = false;
        while qi < qs.len() && ri < rd.len() {
            let q = qs[qi];
            let (a, b) = rd[ri];
            if q <= a {
                qi += 1;
            } else if q > b {
                ri += 1;
            } else {
                conflicts = true;
                break;
            }
        }
        if conflicts {
            continue;
        }
        out.push((w, d.min(s2), d.max(s2)));
    }
    out
}

/// Facts shared by liveness, coalescing, spill weights and rematerialization.
#[derive(Clone, Copy, Default)]
struct VregRefs {
    defs: u32,
    def_pos: u32,
    last_read: u32,
    max_depth: u32,
    weight: f32,
    read_weight: f32,
    len: u32,
    param: bool,
    exposed: bool,
    stored: bool,
    argument: bool,
}

impl VregRefs {
    #[inline]
    fn read(&mut self, w: f32, depth: u32, start: u32, p: u32) {
        self.last_read = p;
        // A definition in this block always lies strictly after its start.
        self.exposed |= self.def_pos <= start;
        self.weight += w;
        self.read_weight += w;
        self.max_depth = self.max_depth.max(depth);
    }
}

/// Allocation priority: weighted references per square root of the live range's length. The
/// allocator places in this order and never evicts, so a value used once right after its
/// definition goes before one that holds a register across a loop for as many references: by
/// references alone those short temporaries came last and each spilled (a store and a reload
/// through one shared slot per orient64 term in the slicer's pair loop).
fn prio(refs: f32, len: u32) -> f32 {
    refs / (len.max(1) as f32).sqrt()
}

/// A move between locations (registers or spill/stack addresses as backends define them).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MLoc {
    R(u8),
    F(u8),
    /// memory (spill slot / staging); never a conflict source for register moves
    M(i32),
    /// (source only) vreg n recomputed into the destination (Alloc::remat): reads no register,
    /// so it is emitted with the moves from memory, after every register move
    K(u32),
}

/// Orders a set of simultaneous moves `(dst, src)` into a sequence, breaking cycles with
/// the scratch registers. Moves to memory come first (they only read registers),
/// moves from memory last (their destinations must be read first).
pub fn seq_moves(moves: &[(MLoc, MLoc)], int_scratch: u8, flt_scratch: u8) -> Vec<(MLoc, MLoc)> {
    let mut active = moves.iter().copied().filter(|(d, s)| d != s);
    let Some(first) = active.next() else { return Vec::new() };
    let Some(second) = active.next() else { return vec![first] };
    let mut out = Vec::with_capacity(moves.len() + 1);
    let mut pending = Vec::new();
    let mut from_mem = 0;
    for m in [first, second].into_iter().chain(active) {
        match m {
            (MLoc::M(_), _) => out.push(m),
            (_, MLoc::M(_) | MLoc::K(_)) => from_mem += 1,
            _ => pending.push(m),
        }
    }
    while !pending.is_empty() {
        let mut done = None;
        for i in 0..pending.len() {
            let d = pending[i].0;
            let mut blocked = false;
            for j in 0..pending.len() {
                if j != i && pending[j].1 == d {
                    blocked = true;
                    break;
                }
            }
            if !blocked {
                done = Some(i);
                break;
            }
        }
        match done {
            Some(i) => {
                out.push(pending[i]);
                pending.remove(i);
            }
            None => {
                // cycle: save the first destination's current value to scratch
                let d = pending[0].0;
                let tmp = match d {
                    MLoc::F(_) => MLoc::F(flt_scratch),
                    _ => MLoc::R(int_scratch),
                };
                out.push((tmp, d));
                for m in pending.iter_mut() {
                    if m.1 == d {
                        m.1 = tmp;
                    }
                }
            }
        }
    }
    if from_mem != 0 {
        out.extend(moves.iter().filter(|(d, s)| d != s && !matches!(d, MLoc::M(_)) && matches!(s, MLoc::M(_) | MLoc::K(_))));
    }
    out
}

/// Union the live-ins of a block's successors into a borrowed row or scratch.
fn live_out_words<'a>(ops: &OpPool, term: &Term, live: &'a LiveSets, buf: &'a mut [u64]) -> &'a [u64] {
    match term {
        any_ret!() | Term::Unreachable | Term::Resume => &[],
        Term::Jump(t) => live.block_words(*t as usize),
        Term::Branch(_, t, e) | Term::BranchCmp(_, t, e) | Term::Invoke(t, e) => {
            if t == e { return live.block_words(*t as usize); }
            bit_or2(buf, live.block_words(*t as usize), live.block_words(*e as usize));
            buf
        }
        Term::Switch(_, table) => {
            buf.fill(0);
            for &t in &ops.switch(*table).succ {
                bit_or_assign(buf, live.block_words(t as usize));
            }
            buf
        }
    }
}

/// Live ranges per vreg as sorted, disjoint [start, end] position pairs.
/// Placement can bridge a block separator when the value occupies both
/// neighboring positions. The separator is never a use, definition or call.
/// We subtract these holes from priority lengths, and the region allocator
/// splits the intervals at block boundaries before inspecting individual blocks.
#[inline(never)]
fn build_ranges(f: &Func, reach: &[bool], tab: &OpTab, block_start: &[u32], block_end: &[u32], live_in: &LiveSets, mut refs: Option<&mut [VregRefs]>) -> Ranges {
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    let compact = refs.is_some() && nb > 1 && live_in.words() != 0;
    let (mut out_buf, mut arriving, mut cur_end) = ra_scratch(|s| {
        (scratch_out(&mut s.live_out, live_in.words()), scratch_out(&mut s.arriving, f.params.len()), scratch_out(&mut s.open, nv))
    });
    out_buf.resize(live_in.words(), 0u64);
    let mut off = vec![0u32; nv + 1];
    if let Some(rs) = refs.as_deref() {
        for (count, r) in off.iter_mut().zip(rs) { *count = r.defs; }
    }
    // Count only starts. A vreg live through a chain of blocks gets one
    // pair in the final array and no temporary pairs for interior blocks.
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] { continue; }
        let prev = if compact && bi > 0 && reach[bi - 1] {
            // An edge here already carries every live-in across the separator.
            let term = &f.blocks[bi - 1].term;
            if term.succs(&f.ops).any(|t| t as usize == bi) { continue; }
            live_out_words(&f.ops, term, live_in, &mut out_buf)
        } else {
            &[]
        };
        if prev.is_empty() {
            live_in.each(bi, |v| off[v as usize] += 1);
        } else {
            for (w, (&in_, &out)) in live_in.block_words(bi).iter().zip(prev).enumerate() {
                let mut m = in_ & !out;
                while m != 0 {
                    off[live_in.g2v[w * 64 + m.trailing_zeros() as usize] as usize] += 1;
                    m &= m - 1;
                }
            }
        }
        if refs.is_some() { continue; }
        let k0 = tab.first[bi] as usize;
        for ii in 0..b.insts.len() {
            for &d in tab.defs(k0 + ii) {
                off[d as usize] += 1;
            }
        }
    }
    // The prologue writes every parameter that has a location, those dead at entry too.
    arriving.extend(f.params.iter().map(|p| p.vreg.0).filter(|&v| off[v as usize] != 0 && !live_in.has(0, v)));
    for &v in &arriving { off[v as usize] += 1; }
    for v in 0..nv {
        off[v + 1] += off[v];
    }
    let mut by = vec![(0u32, 0u32); off[nv] as usize];
    pass_checkpoint();
    // Descend in position order, filling each vreg from the end. Count the
    // bridged separators in len until the merged lengths are known below.
    let mut put = |v: u32, start: u32, b: usize, (end, last): (u32, u32)| {
        let at = &mut off[v as usize];
        *at -= 1;
        by[*at as usize] = (start, end);
        if last != b as u32 {
            refs.as_deref_mut().unwrap()[v as usize].len += last - b as u32;
        }
    };
    let none = (u32::MAX, 0);
    cur_end.resize(nv, none);
    for (bi, b) in f.blocks.iter().enumerate().rev() {
        // A jump to the next block leaves the open ranges exactly as they are.
        let falls_through = compact && reach[bi] && matches!(b.term, Term::Jump(t) if t as usize == bi + 1);
        if live_in.words() != 0 && !falls_through {
            let out = if reach[bi] { live_out_words(&f.ops, &b.term, live_in, &mut out_buf) } else { &[] };
            if compact && bi + 1 < nb && reach[bi + 1] {
                // cur_end carries the live-ins of the next layout block. Only
                // changed bits need to be opened or closed at the boundary.
                for (w, &next) in live_in.block_words(bi + 1).iter().enumerate() {
                    let mut m = next ^ out.get(w).copied().unwrap_or(0);
                    while m != 0 {
                        let v = live_in.g2v[w * 64 + m.trailing_zeros() as usize];
                        let e = &mut cur_end[v as usize];
                        if *e == none {
                            *e = (block_end[bi], bi as u32);
                        } else {
                            put(v, block_start[bi + 1], bi + 1, std::mem::replace(e, none));
                        }
                        m &= m - 1;
                    }
                }
            } else {
                live_in.each_in_words(out, |v| cur_end[v as usize] = (block_end[bi], bi as u32));
            }
        }
        if !reach[bi] { continue; }
        let k0 = tab.first[bi] as usize;
        for &u in tab.uses(k0 + b.insts.len()) {
            if cur_end[u as usize] == none {
                cur_end[u as usize] = (block_end[bi] - 1, bi as u32);
            }
        }
        for ii in (0..b.insts.len()).rev() {
            let p = block_start[bi] + 2 * ii as u32 + 1;
            for &d in tab.defs(k0 + ii) {
                let e = std::mem::replace(&mut cur_end[d as usize], none);
                put(d, p + 1, bi, if e == none { (p + 1, bi as u32) } else { e });
            }
            for &u in tab.uses(k0 + ii) {
                if cur_end[u as usize] == none {
                    cur_end[u as usize] = (p, bi as u32);
                }
            }
        }
        if !compact || bi == 0 {
            live_in.each(bi, |v| {
                let e = std::mem::replace(&mut cur_end[v as usize], none);
                debug_assert_ne!(e, none);
                put(v, block_start[bi], bi, e);
            });
        }
    }
    for &v in &arriving { put(v, 0, 0, (0, 0)); }
    ra_scratch(|s| {
        scratch_in(&mut s.live_out, out_buf);
        scratch_in(&mut s.arriving, arriving);
        scratch_in(&mut s.open, cur_end);
    });
    pass_checkpoint();
    // Compact and merge touching ranges in-place inside `by` (saves a second giant allocation).
    let mut out_len = 0usize;
    let mut k = 0usize;
    for v in 0..nv {
        off[v] = out_len as u32;
        let first = out_len;
        let end = off[v + 1] as usize;
        if k == end { continue; }
        if k + 1 == end {
            let (a, b) = by[k];
            by[out_len] = (a, b);
            out_len += 1;
            k += 1;
            if let Some(rs) = refs.as_deref_mut() {
                rs[v].len = b - a + 1 - rs[v].len;
            }
            continue;
        }
        while k < end {
            let x = by[k];
            k += 1;
            if out_len > first {
                let last = &mut by[out_len - 1];
                if x.0 <= last.1 + 1 {
                    if x.1 > last.1 {
                        last.1 = x.1;
                    }
                    continue;
                }
            }
            by[out_len] = x;
            out_len += 1;
        }
        if let Some(rs) = refs.as_deref_mut() {
            let len: u32 = by[first..out_len].iter().map(|(a, b)| b - a + 1).sum();
            rs[v].len = len - rs[v].len;
        }
    }
    off[nv] = out_len as u32;
    by.truncate(out_len);
    Ranges { r: by, off }
}

// ------------------------------------------------------------ live-range splitting at loops

/// RELAX_NO_THROUGH=1: no passed-through loop pieces (split_loops)
fn through_on(options: &relax_session::Options) -> bool {
    !options.no_through
}

/// RELAX_NO_WINDOWS=1: no spill windows (Alloc::windows)
fn windows_on(options: &relax_session::Options) -> bool {
    !options.no_windows
}

fn split_on(options: &relax_session::Options) -> bool {
    !options.no_split
}

thread_local! {
    /// the last allocate_split on this thread, when pass timing is on: ns of [first allocation,
    /// cold-call split + its allocation, loop split + its allocations], then vregs / blocks in,
    /// vregs / blocks of the split copy, values spilled (a slow O3 build's split)
    static RA_STATS: std::cell::Cell<[u64; 8]> = const { std::cell::Cell::new([0; 8]) };
}

pub fn ra_stats() -> [u64; 8] {
    RA_STATS.with(|c| c.get())
}

fn ra_stat(i: usize, v: u64) {
    RA_STATS.with(|c| {
        let mut a = c.get();
        a[i] = v;
        c.set(a);
    });
}

const LEAF_VREGS: usize = 48;
const LEAF_BLOCKS: usize = 2;
/// Above this many values a body without a loop is placed once: a split could only move its cold calls' saves.
const LARGE_VREGS: usize = 1200;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Quick,
    Linear,
    Single,
    Split,
}

/// Every edge leads to a later block, so `f` has no loop.
fn lays_out_forward(f: &Func) -> bool {
    f.blocks.iter().enumerate().all(|(bi, b)| b.term.succs(&f.ops).all(|t| t as usize > bi))
}

/// Pool O3 supplies structural frequencies even without a single sample. A large body with a loop
/// is split like any other: the splitter places it again only where a loop reads a spilled value.
pub(crate) fn allocation_mode(f: &Func, thorough: bool, pool: bool) -> Mode {
    if !thorough { return Mode::Quick; }
    if pool && !f.baseline() && !f.full() {
        if f.vregs.len() > LARGE_VREGS && lays_out_forward(f) {
            return Mode::Single;
        }
        if f.blocks.len() <= LEAF_BLOCKS && f.vregs.len() <= LEAF_VREGS
            && f.blocks.iter().enumerate().all(|(bi, b)| b.term.succs(&f.ops).all(|t| t as usize > bi)
                && !matches!(b.term, Term::Invoke(..) | Term::Resume) && !b.insts.iter().any(|i| is_call_position(&f.ops, i))) {
            return Mode::Linear;
        }
    }
    Mode::Split
}

/// `allocate`, then live-range splitting where it spilled: a value the first allocation put in a
/// stack slot that is used or defined inside a loop gets a loop-local copy (a fresh vreg standing
/// for it inside the loop: copied in on entry, copied back on the exits where the original is
/// live), so the allocator can give the loop piece a register while the rest stays in memory
/// (LLVM's region splitting around loops, done as renaming before a second allocation). Loops are
/// split innermost first; pieces that still spill share the original's slot (the copies between
/// them are then no-ops). Returns the function the allocation is for when it differs from `f`,
/// with its block frequencies when `freq` was given (the made blocks run about as often as the
/// block they stand for): the emitter's loop alignment reads them by the returned function's blocks.
/// `freq`: measured block frequencies of `f` (see block_weights), if any.
pub fn allocate_split(options: &relax_session::Options, f: &Func, cfg: &RegConfig, thorough: bool, freq: Option<&[f32]>) -> (Option<Func>, Alloc, Option<Vec<f32>>) {
    allocate_mode(options, f, cfg, allocation_mode(f, thorough, false), freq)
}

pub(crate) fn allocate_mode(options: &relax_session::Options, f: &Func, cfg: &RegConfig, mode: Mode, freq: Option<&[f32]>) -> (Option<Func>, Alloc, Option<Vec<f32>>) {
    let t0 = crate::stats::pass_clock();
    let (g, al, gfreq) = allocate_split_inner(options, f, cfg, mode, freq, t0);
    if t0 != 0 {
        ra_stat(3, f.vregs.len() as u64);
        ra_stat(4, f.blocks.len() as u64);
        let h = g.as_ref().unwrap_or(f);
        ra_stat(5, h.vregs.len() as u64);
        ra_stat(6, h.blocks.len() as u64);
        ra_stat(7, al.loc.iter().filter(|l| matches!(l, Loc::Stack(_))).count() as u64);
    }
    (g, al, gfreq)
}

/// (the split function's frequencies are None when nothing was split)
fn allocate_split_inner(options: &relax_session::Options, f: &Func, cfg: &RegConfig, mut mode: Mode, freq: Option<&[f32]>, t0: u64) -> (Option<Func>, Alloc, Option<Vec<f32>>) {
    // RELAX_OPT=-largeloopsplit: large bodies with loops are placed once too
    if mode == Mode::Split && f.vregs.len() > LARGE_VREGS && !f.baseline() && !f.full() && crate::stats::opt_off(options, "-largeloopsplit") {
        mode = Mode::Single;
    }
    if mode != Mode::Split {
        let al = if (f.baseline() || mode == Mode::Linear) && !options.no_quick_ra {
            allocate_baseline(options, f, cfg, mode == Mode::Linear)
        } else {
            // Keep coalescing, spill windows and save placement on large bodies.
            allocate_with(options, f, cfg, mode == Mode::Single, freq)
        };
        let t1 = crate::stats::pass_clock();
        if t0 != 0 {
            ra_stat(0, t1 - t0);
            ra_stat(1, 0);
            ra_stat(2, 0);
        }
        return (None, al, None);
    }
    // Phase A only on Pass 1: Phase B (slot packing, redundant_saves, windows, dead stores)
    // is deferred until we know which pass's placement is kept.
    let proactive = split_on(options) && !crate::stats::opt_off(options, "-proactivecold");
    let mut pre = None;
    let mut cold_ns = 0;
    if let Some(fr) = freq.filter(|_| proactive) {
        let outcome = split_cold_calls_proactive(options, f, cfg, fr);
        let t1 = crate::stats::pass_clock();
        if t0 != 0 {
            cold_ns = t1 - t0;
        }
        match outcome {
            ColdSplitOutcome::Unchanged(analysis) => pre = Some(analysis),
            ColdSplitOutcome::Split { func, cold_temp, pre } => {
                let placed = place_vregs(options, &func, cfg, true, freq, None, Some(&cold_temp), None, Some(pre));
                let t2 = crate::stats::pass_clock();
                let (h, al, hfreq) = allocate_split_loops(options, &func, placed, cfg, freq, Some(&cold_temp));
                if t0 != 0 {
                    ra_stat(0, t2 - t1);
                    ra_stat(1, cold_ns);
                    ra_stat(2, crate::stats::pass_clock() - t2);
                }
                return (Some(h.unwrap_or(func)), al, hfreq.or_else(|| Some(fr.to_vec())));
            }
        }
    }
    let mut p1 = place_vregs(options, f, cfg, true, freq, None, None, None, pre);
    let t1 = crate::stats::pass_clock();
    if t0 != 0 {
        ra_stat(0, t1 - t0 - cold_ns);
        ra_stat(1, cold_ns);
        ra_stat(2, 0);
    }
    if let (true, Some(fr)) = (split_on(options) && !proactive, freq) {
        // spilled values that are not recomputed instead
        let cand: Vec<bool> = p1.loc.iter().zip(&p1.remat).map(|(l, r)| matches!(l, Loc::Stack(_)) && !r.is_some()).collect();
        if cand.iter().any(|x| *x) {
            if let Some(g) = split_cold_calls(f, fr, &cand, &mut p1) {
                p1.discard();
                let p2 = place_vregs(options, &g, cfg, true, freq, None, None, None, None);
                let t2 = crate::stats::pass_clock();
                if t0 != 0 {
                    ra_stat(1, t2 - t1);
                }
                if trace_on(f) {
                    let sp: Vec<String> = (0..f.vregs.len()).filter(|v| cand[*v]).map(|v| format!("v{}{}", v, match p2.loc[v] { Loc::Reg(r) => format!("=r{}", r), Loc::Stack(_) => "=S".to_string(), _ => "=-".to_string() })).collect();
                    eprintln!("cold-split {}: first-pass spills now: {}", f.name(), sp.join(" "));
                }
                // (the cold split adds no blocks: g has f's frequencies)
                let (h, al3, hfreq) = allocate_split_loops(options, &g, p2, cfg, freq, None);
                if t0 != 0 {
                    ra_stat(2, crate::stats::pass_clock() - t2);
                }
                return (Some(h.unwrap_or(g)), al3, hfreq.or_else(|| freq.map(|x| x.to_vec())));
            }
        }
    }
    let r = allocate_split_loops(options, f, p1, cfg, freq, None);
    if t0 != 0 {
        ra_stat(2, crate::stats::pass_clock() - t1);
    }
    r
}

/// RELAX_RA_TRACE, read once: the allocator asks several times per function, and the environment
/// is behind one lock for all compile threads.
static RA_TRACE_ENV: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
/// `with_trace_filter` calls running in the process: with none, `trace_on` reads no thread-local.
static RA_TRACE_SCOPES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

thread_local! {
    /// the filter that stands in for RELAX_RA_TRACE on this thread
    static RA_TRACE_FILTER: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// `run` with RELAX_RA_TRACE=`name` for the allocations this thread makes in it.
pub fn with_trace_filter<R>(name: &str, run: impl FnOnce() -> R) -> R {
    use std::sync::atomic::Ordering::Relaxed;
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            RA_TRACE_FILTER.set(self.0.take());
            RA_TRACE_SCOPES.fetch_sub(1, Relaxed);
        }
    }
    let old = RA_TRACE_FILTER.replace(Some(name.to_string()));
    // (nothing from here to the guard can panic; the count orders nothing: only this thread
    // reads the filter it sets)
    RA_TRACE_SCOPES.fetch_add(1, Relaxed);
    let _restore = Restore(old);
    run()
}

fn trace_on(f: &Func) -> bool {
    let traced = |w: &String| f.name().ends_with(w.as_str());
    if RA_TRACE_SCOPES.load(std::sync::atomic::Ordering::Relaxed) != 0 {
        // (a thread on its way out has no filter)
        if let Ok(Some(on)) = RA_TRACE_FILTER.try_with(|w| w.borrow().as_ref().map(traced)) {
            return on;
        }
    }
    RA_TRACE_ENV.get_or_init(|| relax_base::zone_alloc::kept_with(|| std::env::var("RELAX_RA_TRACE").ok())).as_ref().is_some_and(traced)
}

/// Values live across a call in a cold block of a loop (one the sampler never hit while it hit
/// the loop): `t = v` before the call (the call reads t),
/// `v = t` after it. v then has a hole at the call and can stay in a caller-saved register through
/// the hot part of the loop; t crosses the call (a spill slot or a callee-saved register): the
/// save / restore happens on the cold path only. (Without this, every value live across such a
/// call -- an Rc drop_slow, a Vec grow inlined into the loop -- needs a callee-saved register for
/// the whole loop or spills: x64 has five.) Returns the rewritten copy, or None.

/// The most values the live-range splits (cold calls, loops) may add to a function of `nv`.
#[allow(non_snake_case)]
fn SPLIT_GROWTH_MAX(nv: usize) -> usize {
    nv + 1024
}

enum ColdSplitOutcome {
    Unchanged(PreAnalysis),
    Split { func: Func, cold_temp: Vec<bool>, pre: PreAnalysis },
}

fn splittable_call(ops: &OpPool, b: BlockRef<'_>, ii: usize) -> bool {
    is_call_position(ops, &b.insts[ii])
        && !(ii + 1 == b.insts.len() && matches!(b.term, Term::Unreachable | Term::Invoke(..)))
}

fn split_cold_calls_proactive(options: &relax_session::Options, f: &Func, cfg: &RegConfig, freq: &[f32]) -> ColdSplitOutcome {
    let mut pre = PreAnalysis::default();
    let fr = |b: usize| freq.get(b).copied().unwrap_or(0.0);
    // A forward-only layout cannot contain a candidate loop. Carry that
    // fact to placement, save hoisting and loop splitting.
    if lays_out_forward(f) {
        pre.loops_all = Some(Vec::new());
        pre.depth = Some(vec![0; f.blocks.len()]);
        return ColdSplitOutcome::Unchanged(pre);
    }
    if !freq.iter().take(f.blocks.len()).any(|x| *x > 0.0) {
        return ColdSplitOutcome::Unchanged(pre);
    }
    let mut cold = Vec::new();
    for (b, blk) in f.blocks.iter().enumerate() {
        if fr(b) == 0.0 && (0..blk.insts.len()).any(|i| splittable_call(&f.ops, blk, i)) {
            cold.push(b);
        }
    }
    if cold.is_empty() { return ColdSplitOutcome::Unchanged(pre); }
    pre.reach = reachable(f);
    let preds = pre.preds.insert(preds_of(f, &pre.reach));
    let loops = pre.loops_all.insert(natural_loops(f, &pre.reach, preds, true));
    let mut sampled = vec![None; loops.len()];
    let mut sites_in = Vec::new();
    for b in cold {
        if !pre.reach[b] { continue; }
        if let Some(li) = loops.iter().position(|(_, m)| m[b]) {
            if *sampled[li].get_or_insert_with(|| loops[li].1.iter().zip(freq).any(|(&inside, &x)| inside && x > 0.0)) {
                sites_in.push((b, li));
            }
        }
    }
    if sites_in.is_empty() {
        return ColdSplitOutcome::Unchanged(pre);
    }
    let tab = pre.tab.insert(OpTab::new(f, &pre.reach));
    let li = pre.live_in.insert(live_in_from_tab(f, &pre.reach, tab, None));
    let depth = pre.depth.insert(loop_depths_with_preds(f, &pre.reach, (!crate::stats::opt_off(options, "-cfgreuse")).then_some(preds)));
    let (remat, base_only) = pre.remat.insert(remat_values(options, f, &pre.reach, depth, cfg));
    let words = li.words();
    if words == 0 {
        return ColdSplitOutcome::Unchanged(pre);
    }
    let mut ints = vec![0; words];
    let mut floats = vec![0; words];
    for (g, &v) in li.g2v.iter().enumerate() {
        let v = v as usize;
        if !remat[v].is_some() {
            match f.vregs[v].cls() {
                Cls::I if !base_only[v] => bit_set(&mut ints, g as u32),
                Cls::F32 | Cls::F64 => bit_set(&mut floats, g as u32),
                _ => {}
            }
        }
    }
    let count = |bits: &[u64], mask: &[u64]| -> usize {
        bits.iter().zip(mask).map(|(x, y)| (x & y).count_ones() as usize).sum()
    };
    let int_total = cfg.int_callee.len() + cfg.int_caller.len();
    let flt_total = cfg.flt_callee.len() + cfg.flt_caller.len();
    let mut hot_loops = vec![None; loops.len()];
    let mut live = vec![0u64; words];
    let mut all_sites = Vec::new();
    let mut added = 0;
    for (b, loop_ix) in sites_in {
        let (hot_use, peak_i, peak_f) = hot_loops[loop_ix].get_or_insert_with(|| {
            let mut used = vec![0u64; words];
            let (mut peak_i, mut peak_f) = (0, 0);
            for (hb, &inside) in loops[loop_ix].1.iter().enumerate() {
                if !inside || fr(hb) <= 0.0 {
                    continue;
                }
                let row = li.block_words(hb);
                peak_i = peak_i.max(count(row, &ints));
                peak_f = peak_f.max(count(row, &floats));
                let first = tab.first[hb] as usize;
                for k in first..=first + f.blocks.insts(hb).len() {
                    for &v in tab.uses(k) {
                        let g = li.v2g_of(v);
                        if g != u32::MAX {
                            bit_set(&mut used, g);
                        }
                    }
                }
            }
            (used, peak_i, peak_f)
        });
        let blk = f.blocks.at(b);
        live.fill(0);
        for t in blk.term.succs(&f.ops) {
            bit_or_assign(&mut live, li.block_words(t as usize));
        }
        let first = tab.first[b] as usize;
        let set_uses = |bits: &mut [u64], k: usize| {
            for &u in tab.uses(k) {
                let g = li.v2g_of(u);
                if g != u32::MAX {
                    bit_set(bits, g);
                }
            }
        };
        set_uses(&mut live, first + blk.insts.len());
        let mut sites = Vec::new();
        let mut block_added = 0;
        for ii in (0..blk.insts.len()).rev() {
            let k = first + ii;
            for &d in tab.defs(k) {
                let g = li.v2g_of(d);
                if g != u32::MAX {
                    live[g as usize / 64] &= !(1 << (g % 64));
                }
            }
            if splittable_call(&f.ops, blk, ii) {
                let ni = count(&live, &ints);
                let nf = count(&live, &floats);
                let split_i = ni > cfg.int_callee.len() || *peak_i >= int_total.saturating_sub(2);
                let split_f = (!cfg.flt_callee.is_empty() && nf > cfg.flt_callee.len())
                    || nf >= flt_total.saturating_sub(2) || *peak_f >= flt_total.saturating_sub(2);
                let mut across = Vec::new();
                if split_i || split_f {
                    for w in 0..words {
                        let classes = (if split_i { ints[w] } else { 0 }) | (if split_f { floats[w] } else { 0 });
                        let mut m = live[w] & hot_use[w] & classes;
                        while m != 0 {
                            across.push(VReg(li.g2v[w * 64 + m.trailing_zeros() as usize]));
                            m &= m - 1;
                        }
                    }
                }
                if trace_on(f) {
                    eprintln!("cold-split {}: b{} @{}: {} int, {} float across, {} hot-used candidates", f.name(), b, ii, ni, nf, across.len());
                }
                if !across.is_empty() {
                    block_added += across.len();
                    sites.push((ii, across));
                }
            }
            set_uses(&mut live, k);
        }
        let cap = SPLIT_GROWTH_MAX(f.vregs.len()) / 2;
        if added + block_added > cap {
            eprintln!("relax ra: {}: cold-call pieces at the cap ({} over {} values): calls from b{} on left as they were", f.name(), cap, f.vregs.len(), b);
            break;
        }
        if block_added > 0 {
            added += block_added;
            all_sites.push((b, sites));
        }
    }
    if added == 0 {
        return ColdSplitOutcome::Unchanged(pre);
    }
    let mut g = f.clone();
    let mut pieces = Vec::with_capacity(added);
    for (bi, sites) in all_sites {
        for (ii, across) in sites {
            rewrite_cold_call(&mut g, bi, ii, &across, &mut pieces, true);
        }
        tab.update_block(&g.ops, bi, g.blocks.at(bi));
    }
    // Each new temp is defined and consumed in its call block. The original
    // value is read before the restore, so the block live-ins are preserved.
    li.v2g.resize(g.vregs.len(), u32::MAX);
    // A restore adds a definition and can invalidate a single-def copy used
    // to recognize a round trip on a different rematerialization base.
    pre.remat = None;
    let mut cold_temp = vec![false; g.vregs.len()];
    cold_temp[f.vregs.len()..].fill(true);
    g.dbg_add_pieces(&pieces);
    ColdSplitOutcome::Split { func: g, cold_temp, pre }
}

/// Sites are applied back to front so each index still refers to the original call.
/// The legacy splitter changes only argument operands, preserving its allocation signatures.
fn rewrite_cold_call(g: &mut Func, bi: usize, ii: usize, across: &[VReg], pieces: &mut Vec<(VReg, VReg)>, proactive: bool) {
    g.used_features |= IrFeature::ColdSplit.bit();
    let first = pieces.len();
    for &v in across {
        let t = g.vreg(g.cls(v));
        pieces.push((t, v));
    }
    let mut blk = g.blocks.at_mut(bi);
    let p = blk.pos().at(ii);
    let rewrite = |u: &mut VReg| {
        if let Ok(i) = across.binary_search_by_key(&u.0, |v| v.0) {
            *u = pieces[first + i].0;
        }
    };
    g.ops.edit_call(&mut *blk.inst_mut(ii), |callee, args, _| {
        if proactive {
            if let Callee::Indirect(target) | Callee::CIndirect(target, _) = callee {
                rewrite(target);
            }
        }
        args.iter_mut().for_each(rewrite);
    });
    let added = &pieces[first..];
    blk.splice(ii + 1..ii + 1, added.iter().map(|&(t, v)| Inst::Mov(v, t)), p);
    blk.splice(ii..ii, added.iter().map(|&(t, v)| Inst::Mov(t, v)), p);
}

fn split_cold_calls(f: &Func, freq: &[f32], cand: &[bool], placed: &mut PlacedAlloc<'_>) -> Option<Func> {
    if freq.len() >= f.blocks.len() && !freq[..f.blocks.len()].contains(&0.0) {
        return None;
    }
    let reach = &placed.reach;
    let preds = placed.preds_cache.get_or_insert_with(|| preds_of(f, reach));
    let loops = placed.loops_all_cache.get_or_insert_with(|| natural_loops(f, reach, preds, true));
    if loops.is_empty() {
        return None;
    }
    let fr = |b: usize| freq.get(b).copied().unwrap_or(0.0);
    let mut cold = vec![false; f.blocks.len()];
    // per cold block: the values its loop reads in hot blocks (worth a register there)
    let mut hot_use: Vec<Option<Vec<u64>>> = vec![None; f.blocks.len()];
    let words0 = (f.vregs.len() + 63) / 64;
    let mut any = false;
    for bi in 0..f.blocks.len() {
        if !reach[bi] || !f.blocks.insts(bi).iter().any(|i| is_call_position(&f.ops, i)) {
            continue;
        }
        // the innermost loop holding it (loops are sorted smallest first)
        if let Some((_, m)) = loops.iter().find(|(_, m)| m[bi]) {
            let hot = m.iter().enumerate().filter(|(_, x)| **x).map(|(b, _)| fr(b)).fold(0.0f32, f32::max);
            if trace_on(f) {
                eprintln!("cold-split {}: call block b{} freq {} loop hot {} term {:?}", f.name(), bi, fr(bi), hot, f.blocks[bi].term);
            }
            // never sampled: a call block's own samples are few even when its callee is hot (the
            // sampler counts the callee), so "rarely sampled" is not "cold" (the Splash VM's
            // run_core -> opcode() call saved 7 values per op when this was < 1/16 of the hottest)
            if hot > 0.0 && fr(bi) == 0.0 {
                let mut hu = vec![0u64; words0];
                for (b, x) in m.iter().enumerate() {
                    // sampled at all (samples are sparse: a block of the hot path can hold few)
                    if *x && fr(b) > 0.0 {
                        for i in f.blocks.insts(b) {
                            for_uses(&f.ops, i, |u| hu[u.0 as usize >> 6] |= 1u64 << (u.0 & 63));
                        }
                        f.blocks[b].term.for_uses(&f.ops, |u| hu[u.0 as usize >> 6] |= 1u64 << (u.0 & 63));
                    }
                }
                hot_use[bi] = Some(hu);
                cold[bi] = true;
                any = true;
            }
        }
    }
    if !any {
        return None;
    }
    let live_in = &placed.live_in;
    let words = words0;
    let nv0 = f.vregs.len();
    let mut owned: Option<Func> = None;
    let mut pieces: Vec<(VReg, VReg)> = Vec::new();
    for bi in 0..f.blocks.len() {
        if !cold[bi] {
            continue;
        }
        // live after each instruction, walking back from the block's end
        let mut live = vec![0u64; words];
        for s in f.blocks[bi].term.succs(&f.ops) {
            if reach[s as usize] {
                live_in.each(s as usize, |v| live[v as usize >> 6] |= 1u64 << (v & 63));
            }
        }
        f.blocks[bi].term.for_uses(&f.ops, |r| {
            if (r.0 as usize) < nv0 {
                live[r.0 as usize >> 6] |= 1u64 << (r.0 & 63);
            }
        });
        let b = f.blocks.at(bi);
        let n = b.insts.len();
        // (call index, values live across it)
        let mut sites: Vec<(usize, Vec<VReg>)> = Vec::new();
        for ii in (0..n).rev() {
            let i = &b.insts[ii];
            // an invoke's call ends its block (and may unwind to a pad that reads v): left alone
            let noreturn_or_invoke = ii + 1 == n && matches!(b.term, Term::Unreachable | Term::Invoke(..));
            let mut defs = Vec::new();
            for_defs(&f.ops, i, |d| defs.push(d));
            if is_call_position(&f.ops, i) && !noreturn_or_invoke {
                let mut across = Vec::new();
                let (mut n_live, mut n_cand) = (0, 0);
                for w in 0..words {
                    let mut m = live[w];
                    while m != 0 {
                        let v = (w * 64 + m.trailing_zeros() as usize) as u32;
                        m &= m - 1;
                        let hu = hot_use[bi].as_ref().unwrap();
                        n_live += 1;
                        if cand[v as usize] {
                            n_cand += 1;
                        }
                        if cand[v as usize] && hu[v as usize >> 6] & (1u64 << (v & 63)) != 0 && !defs.iter().any(|d| d.0 == v) && !f.vregs[v as usize].cls().is_vec() {
                            across.push(VReg(v));
                        }
                    }
                }
                if trace_on(f) {
                    eprintln!("cold-split {} nv {}: b{} @{} freq {}: live across {}, spilled {}, hot-used {}", f.name(), f.vregs.len(), bi, ii, fr(bi), n_live, n_cand, across.len());
                }
                if !across.is_empty() {
                    sites.push((ii, across));
                }
            }
            for d in &defs {
                live[d.0 as usize >> 6] &= !(1u64 << (d.0 & 63));
            }
            for_uses(&f.ops, i, |u| live[u.0 as usize >> 6] |= 1u64 << (u.0 & 63));
        }
        if sites.is_empty() {
            continue;
        }
        let added: usize = sites.iter().map(|(_, across)| across.len()).sum();
        if pieces.len() + added > SPLIT_GROWTH_MAX(nv0) / 2 {
            eprintln!("relax ra: {}: cold-call pieces at the cap ({} over {} values): calls from b{} on left as they were", f.name(), SPLIT_GROWTH_MAX(nv0) / 2, nv0, bi);
            break;
        }
        let g = owned.get_or_insert_with(|| f.clone());
        for (ii, across) in sites {
            rewrite_cold_call(g, bi, ii, &across, &mut pieces, false);
        }
    }
    let mut g = owned?;
    g.dbg_add_pieces(&pieces);
    Some(g)
}

/// (with the split function's frequencies: None when nothing was split)
fn allocate_split_loops(options: &relax_session::Options, f: &Func, p1: PlacedAlloc<'_>, cfg: &RegConfig, freq: Option<&[f32]>, cold_temp: Option<&[bool]>) -> (Option<Func>, Alloc, Option<Vec<f32>>) {
    let mut float_defs = Vec::new();
    let (mut h, mut al, gf) = allocate_split_loops_inner(options, f, p1, cfg, freq, cold_temp, &mut float_defs);
    if !float_defs.is_empty() {
        // Both float emitters honor Loc::Flt on definitions. Rename only
        // complete local segments, leaving instruction positions unchanged.
        let g = h.get_or_insert_with(|| f.clone());
        let mut pieces = Vec::with_capacity(float_defs.len());
        for FloatDef { block, def, last, v, reg } in float_defs {
            let piece = g.vreg(g.vregs[v as usize].cls());
            let mut refs = 0;
            for i in &mut *g.blocks.insts_range_mut(block, def..=last) {
                i.vregs_mut(&mut g.ops, |x| {
                    if x.0 == v {
                        *x = piece;
                        refs += 1;
                    }
                });
            }
            al.loc.push(Loc::Flt(reg));
            al.remat.push(Remat::No);
            al.start.push(al.inst_pos(block, def) + 1);
            al.end.push(al.inst_pos(block, last));
            al.uses.push(refs - 1);
            al.uses[v as usize] -= refs - 1;
            pieces.push((piece, VReg(v)));
        }
        g.dbg_add_pieces(&pieces);
    }
    // Only floating-point pieces can change the function without adding blocks.
    let gf = if h.is_some() { gf.or_else(|| freq.map(<[f32]>::to_vec)) } else { None };
    (h, al, gf)
}

#[inline]
fn origin_root(origin: &[u32], mut v: u32) -> u32 {
    while origin[v as usize] != u32::MAX {
        v = origin[v as usize];
    }
    v
}

/// Unify every failed piece of a wholly spilled family before copy sharing
/// and slot packing so both operate on the union of the family's live ranges.
fn can_skip_p3(
    g: &Func,
    p2: &PlacedAlloc<'_>,
    origin: &[u32],
    through: &[bool],
    back: &[u32],
    n_orig: usize,
) -> bool {
    let nv = g.vregs.len();

    let nslots = (p2.spill_bytes as usize >> 3) + 1;
    let mut slot_users = vec![0u32; nslots];
    for l in &p2.loc {
        if let Loc::Stack(o) = *l {
            let si = o as usize >> 3;
            if si >= nslots {
                return false;
            }
            slot_users[si] += 1;
        }
    }

    let mut root_bad = vec![false; n_orig];
    let mut piece_count = vec![0u32; n_orig];
    for r in 0..n_orig {
        if matches!(p2.loc[r], Loc::Reg(_) | Loc::Flt(_)) || p2.remat[r].is_some() {
            root_bad[r] = true;
        }
    }
    for w in n_orig..nv {
        if origin[w] == u32::MAX {
            continue;
        }
        let r = origin_root(origin, w as u32) as usize;
        piece_count[r] += 1;
        if through[w] || !matches!(p2.loc[w], Loc::Stack(_)) || p2.remat[w].is_some() {
            root_bad[r] = true;
        }
    }

    let mut is_offset_base = vec![false; nv];
    for rm in &p2.remat {
        if let Remat::Offset(base, _) = *rm {
            if (base.0 as usize) < nv {
                is_offset_base[base.0 as usize] = true;
            }
        }
    }

    for v in n_orig..nv {
        let root = back[v] as usize;
        if root == v {
            continue;
        }
        if root >= n_orig || g.vregs[v].cls().is_vec() || g.vregs[root].cls() != g.vregs[v].cls() {
            return false;
        }
        if root_bad[root] || is_offset_base[root] || is_offset_base[v] {
            return false;
        }
        let Loc::Stack(sv) = p2.loc[v] else {
            return false;
        };
        if slot_users[sv as usize >> 3] != 1 {
            return false;
        }
        match p2.loc[root] {
            // Case A: root spilled to its own single-user Stack slot -> pre-unify `v` into `sr`.
            Loc::Stack(sr) => {
                if slot_users[sr as usize >> 3] != 1 {
                    return false;
                }
            }
            // Case B: root has 0 reachable uses and 0 reachable defs in `g`, and `v` is its sole
            // piece -> 0 copies exist between `v` and `root`; `v` keeps `sv`.
            Loc::None => {
                if p2.use_count[root] != 0
                    || !p2.ranges.of(root as u32).is_empty()
                    || piece_count[root] != 1
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// The allocation from the placement before the split.
fn keep_first_placement(options: &relax_session::Options, p1: PlacedAlloc<'_>, cfg: &RegConfig, float_defs: &mut Vec<FloatDef>) -> (Option<Func>, Alloc, Option<Vec<f32>>) {
    #[cfg(test)]
    e1_tests::KEPT_INTERVALS.with(|n| n.set(p1.ranges.r.len()));
    (None, finalize_alloc(options, p1, cfg, true, Some(float_defs)), None)
}

/// Removes the blocks `split_loops` made whose copies all went away: their edges lead to their
/// target again. Whether there were any.
fn drop_empty_made_blocks(g: &mut Func, made: &mut Vec<bool>, freq: Option<&mut Vec<f32>>) -> bool {
    let empty = |g: &Func, b: usize| made[b] && g.blocks.insts(b).is_empty();
    let nb = g.blocks.len();
    if !(0..nb).any(|b| empty(g, b)) {
        return false;
    }
    let mut keep = Vec::with_capacity(nb);
    let mut to = vec![0u32; nb];
    for b in 0..nb {
        if !empty(g, b) {
            to[b] = keep.len() as u32;
            keep.push(b);
        }
    }
    for b in 0..nb {
        // one made block can lead to another, never around a loop: its header stays
        let mut t = b;
        while let (true, Term::Jump(next)) = (empty(g, t), g.blocks[t].term) { t = next as usize; }
        to[b] = to[t];
    }
    g.blocks.reorder(keep.iter().copied());
    g.blocks.for_each_mut(|_, mut b| b.term.map_succs(&mut g.ops, |t| to[t as usize]));
    if let Some(freq) = freq {
        *freq = keep.iter().map(|&b| freq[b]).collect();
    }
    *made = keep.iter().map(|&b| made[b]).collect();
    true
}

/// What a placement is expected to cost in memory accesses, recomputations and copies, by block
/// weight. The weights of two placements compare when one's function is the other's with its loops
/// split; `made` flags the blocks the split made (empty: none), which cost a jump.
fn placement_cost(f: &Func, p: &PlacedAlloc<'_>, cfg: &RegConfig, made: &[bool]) -> f64 {
    let recompute = |v: usize| if p.remat[v].is_some() { 0.5 * (cfg.remat_cost)(&p.remat[v]) as f32 } else { 0.0 };
    let read = |v: u32| match p.loc[v as usize] {
        Loc::Stack(_) => 1.0,
        Loc::None => recompute(v as usize),
        _ => 0.0,
    };
    let mut users = ra_scratch(|s| scratch_out(&mut s.slot_users, (p.spill_bytes as usize >> 3) + 1));
    users.resize((p.spill_bytes as usize >> 3) + 1, 0u32);
    for l in &p.loc {
        if let Loc::Stack(o) = l { users[*o as usize >> 3] += 1; }
    }
    let alone = |v: usize| matches!(p.loc[v], Loc::Stack(o) if users[o as usize >> 3] == 1) && !f.vregs[v].cls().is_vec();
    let copy = |d: VReg, s: VReg| {
        let (d, s) = (d.0 as usize, s.0 as usize);
        match (p.loc[d], p.loc[s]) {
            (Loc::None, _) => 0.0,
            (a, b) if a == b => 0.0,
            (a, Loc::None) => recompute(s) + matches!(a, Loc::Stack(_)) as u32 as f32,
            // a spilled piece takes its original's slot when no other value uses either one
            // (finalize_alloc); with others there, whether they meet tells
            (Loc::Stack(_), Loc::Stack(_)) => match p.origin.map(|o| (origin_root(o, d as u32), origin_root(o, s as u32))) {
                Some((x, y)) if x == y => if alone(d) && alone(s) && alone(x as usize) { 0.0 } else { 0.5 },
                _ => 2.0,
            },
            (Loc::Stack(_), _) | (_, Loc::Stack(_)) => 1.0,
            _ => 0.25,
        }
    };
    let mut cost = 0.0f64;
    for (bi, b) in f.blocks.iter().enumerate() {
        if !p.reach[bi] {
            continue;
        }
        let k0 = p.tab.first[bi] as usize;
        let mut c = if made.get(bi) == Some(&true) { 0.5 } else { 0.0 };
        for (ii, i) in b.insts.iter().enumerate() {
            if let Inst::Mov(d, s) = i {
                c += copy(*d, *s);
                continue;
            }
            c += p.tab.uses(k0 + ii).iter().map(|&v| read(v)).sum::<f32>();
            c += p.tab.defs(k0 + ii).iter().filter(|&&v| matches!(p.loc[v as usize], Loc::Stack(_))).count() as f32;
        }
        c += p.tab.uses(k0 + b.insts.len()).iter().map(|&v| read(v)).sum::<f32>();
        cost += c as f64 * p.wts[bi] as f64;
    }
    ra_scratch(|s| scratch_in(&mut s.slot_users, users));
    // a save and a reload around each call a value in a caller-saved register lives across
    for &v in &p.needs_save {
        for &(a, b) in p.ranges.of(v) {
            let from = p.call_pos.partition_point(|&c| c <= a);
            for &c in p.call_pos[from..].iter().take_while(|&&c| c < b) {
                cost += 2.0 * p.wts[p.block_start.partition_point(|&s| s <= c) - 1] as f64;
            }
        }
    }
    let callees = p.used_callee_int.len() + p.used_callee_flt.len();
    cost + 2.0 * callees as f64 * p.wts.first().copied().unwrap_or(0.0) as f64
}

fn allocate_split_loops_inner(options: &relax_session::Options, f: &Func, mut p1: PlacedAlloc<'_>, cfg: &RegConfig, freq: Option<&[f32]>, cold_temp: Option<&[bool]>, float_defs: &mut Vec<FloatDef>) -> (Option<Func>, Alloc, Option<Vec<f32>>) {
    pass_checkpoint();
    if !split_on(options) || p1.loops_all_cache.as_ref().map_or_else(|| p1.depth.iter().all(|d| *d == 0), Vec::is_empty)
        || freq.is_some_and(|fr| !fr.iter().take(f.blocks.len()).any(|x| *x > 0.0)) {
        return (None, finalize_alloc(options, p1, cfg, true, Some(float_defs)), None);
    }
    // Spilled values, and recomputed ones that cost more than the reload of a slot (a loop piece
    // keeps them in a register across that loop).
    let spilled: Vec<bool> = p1.loc.iter().zip(&p1.remat).enumerate().map(|(v, (l, r))| {
        // A proactive temporary already lives only at its cold call.
        !cold_temp.is_some_and(|ct| ct.get(v) == Some(&true)) && (matches!(l, Loc::Stack(_)) || (r.is_some() && (cfg.remat_cost)(r) >= 2))
    }).collect();
    if !spilled.iter().any(|x| *x) {
        return (None, finalize_alloc(options, p1, cfg, true, Some(float_defs)), None);
    }
    // with sampled frequencies, only loops the sampler hit are split: the second allocation is
    // most of thorough allocation's cost (back-end replay: 87 of +144 ms per 1k fns), and a loop
    // that never ran hot gains nothing from it
    // Avoid cloning `f` when there are no eligible hot natural loops to split.
    let Some(split) = split_loops(f, &spilled, through_on(options), freq, &mut p1) else {
        return (None, finalize_alloc(options, p1, cfg, true, Some(float_defs)), None);
    };
    let LoopSplit { func: mut g, origin, through, piece_loop, loops, mut made, freq: mut gf } = split;
    let first_cost = placement_cost(f, &p1, cfg, &[]);
    let p2 = place_vregs(options, &g, cfg, true, gf.as_deref(), Some(&through), cold_temp, Some(&origin), None);
    // a piece that did not get a register only adds copies: it goes back into its original
    // (renamed, the copies between them vanish) and the allocation runs once more
    let n_orig = f.vregs.len();
    let in_reg = |l: Loc| matches!(l, Loc::Reg(_) | Loc::Flt(_));
    let mut back: Vec<u32> = (0..g.vregs.len() as u32).collect();
    // per loop, whether a value of its own got an integer register, and a float one
    let mut won = vec![[false; 2]; loops];
    let flt = |v: usize| in_float_reg(g.vregs[v].cls()) as usize;
    let mut any_back = false;
    for v in (n_orig..g.vregs.len()).filter(|&v| !through[v]) {
        if in_reg(p2.loc[v]) {
            won[piece_loop[v - n_orig] as usize][flt(v)] = true;
        } else {
            back[v] = origin_root(&origin, v as u32);
            any_back = true;
        }
    }
    if !won.iter().flatten().any(|w| *w) {
        p2.discard();
        return keep_first_placement(options, p1, cfg, float_defs);
    }
    // A passed-through piece is meant to be in memory, for a loop value that took its register:
    // one of its kind, and only if the original has a register outside the loop.
    for v in (n_orig..g.vregs.len()).filter(|&v| through[v]) {
        let outside = p2.loc[origin[v] as usize];
        if !won[piece_loop[v - n_orig] as usize][flt(v)] || !in_reg(outside) || p2.loc[v] == outside {
            back[v] = origin_root(&origin, v as u32);
            any_back = true;
        }
    }
    let skipped_p3 = any_back && !crate::stats::opt_off(options, "-skipbackra") && can_skip_p3(&g, &p2, &origin, &through, &back, n_orig);
    let placed = if any_back && !skipped_p3 {
        // the renaming below leaves every block and edge in place
        let graph = p2.into_graph();
        for bi in 0..g.blocks.len() {
            let mut b = g.blocks.at_mut(bi);
            for i in b.insts_mut().iter_mut() {
                i.vregs_mut(&mut g.ops, |r| r.0 = back[r.0 as usize]);
            }
            b.term.vregs_mut(&mut g.ops, |r| r.0 = back[r.0 as usize]);
            b.retain(|_, i| !matches!(i, Inst::Mov(d, s2) if d == s2));
        }
        let dropped = drop_empty_made_blocks(&mut g, &mut made, gf.as_mut());
        let graph = (!dropped && !crate::stats::opt_off(options, "-cfgreuse")).then_some(graph);
        if let Some(graph) = graph.as_ref().filter(|_| check_on(options) || verify_passes_on()) {
            graph.check_graph(&g);
        }
        place_vregs(options, &g, cfg, true, gf.as_deref(), Some(&through), cold_temp, Some(&origin), graph)
    } else {
        let mut p2 = p2;
        if skipped_p3 {
            for v in n_orig..g.vregs.len() {
                let root = back[v] as usize;
                if root != v {
                    if let Loc::Stack(sr) = p2.loc[root] {
                        p2.loc[v] = Loc::Stack(sr);
                    }
                }
            }
        }
        p2
    };
    let split_cost = placement_cost(&g, &placed, cfg, &made);
    if trace_on(f) {
        eprintln!("ra {}: cost {first_cost:.2}, with split loops {split_cost:.2}", f.name());
    }
    // (an unordered cost keeps the first one)
    if !(split_cost < first_cost) {
        #[cfg(test)]
        e1_tests::SPLITS_REFUSED.with(|n| n.set(n.get() + 1));
        placed.discard();
        return keep_first_placement(options, p1, cfg, float_defs);
    }
    p1.discard();
    let al2 = finalize_alloc(options, placed, cfg, true, Some(float_defs));
    #[cfg(debug_assertions)]
    if skipped_p3 {
        for v in n_orig..g.vregs.len() {
            let root = back[v] as usize;
            if root != v && matches!(al2.loc[root], Loc::Stack(_)) {
                debug_assert_eq!(al2.loc[v], al2.loc[root]);
            }
        }
    }
    if trace_on(f) {
        let n2 = al2.loc.iter().filter(|l| matches!(l, Loc::Stack(_))).count();
        eprintln!("ra {}: spilled -> {} of {} vregs ({} pieces)", f.name(), n2, g.vregs.len(), g.vregs.len() - f.vregs.len());
        for v in f.vregs.len()..g.vregs.len() {
            eprintln!("  piece v{} of v{}: {:?}", v, origin[v], al2.loc[v]);
        }
        let reach = reachable(&g);
        let li = live_in_sets(&g, &reach);
        let depth = loop_depths(&g, &reach);
        for bi in 0..g.blocks.len() {
            if !reach[bi] || depth[bi] == 0 {
                continue;
            }
            let mut ints = Vec::new();
            for v in 0..g.vregs.len() {
                if li.has(bi, v as u32) && g.vregs[v].cls() == Cls::I {
                    ints.push(format!("v{}{}", v, match al2.loc[v] { Loc::Reg(r) => format!("=r{}", r), Loc::Stack(_) => "=S".to_string(), _ => String::new() }));
                }
            }
            let calls = g.blocks.insts(bi).iter().filter(|i| is_call_position(&g.ops, i)).count();
            eprintln!("  b{} depth {} calls {} live-in ints {}: {}", bi, depth[bi], calls, ints.len(), ints.join(" "));
        }
    }
    // the pieces that stay hold their originals' values (debug locations follow them)
    let pairs: Vec<(VReg, VReg)> = (n_orig..g.vregs.len()).filter(|&v| (skipped_p3 || back[v] as usize == v) && origin[v] != u32::MAX).map(|v| (VReg(v as u32), VReg(origin[v]))).collect();
    g.dbg_add_pieces(&pairs);
    (Some(g), al2, gf)
}

/// `d = base + k` of a slot's address, d read only as a memory base: the sum gets the slot's
/// address afresh, right before it, so that d is [frame + constant] (remat_values) even where the
/// address itself is also read as a value (a call's out pointer) and holds a register. RELAX_OPT=-slotbase: off.
pub fn own_slot_bases(options: &relax_session::Options, f: &Func) -> Option<Func> {
    let mut cur = std::borrow::Cow::Borrowed(f);
    own_slot_bases_cow(options, &mut cur);
    match cur {
        std::borrow::Cow::Owned(g) => Some(g),
        std::borrow::Cow::Borrowed(_) => None,
    }
}

pub(crate) fn own_slot_bases_cow(options: &relax_session::Options, cur: &mut std::borrow::Cow<'_, Func>) {
    let f = &**cur;
    if f.slots.is_empty() || f.blocks.op_mask() & op::SLOT_ADDR == 0 || crate::stats::opt_off(options, "-slotbase") {
        return;
    }
    // per vreg: the slot whose address it is (one definition, by SlotAddr)
    let mut ndef = vec![0u32; f.vregs.len()];
    let mut slot = vec![u32::MAX; f.vregs.len()];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 2;
    }
    for i in f.blocks.iter().flat_map(|b| b.insts) {
        for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        if let Inst::SlotAddr(d, n) = *i {
            slot[d.0 as usize] = n;
        }
    }
    // the ones some instruction or terminator reads as more than a base
    let mut value = vec![false; f.vregs.len()];
    let mut uses = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            match *i {
                Inst::Load(..) | Inst::Copy(..) | Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, ..) => {}
                Inst::Store(_, _, _, v) => value[v.0 as usize] = true,
                _ => for_uses(&f.ops, i, |u| value[u.0 as usize] = true),
            }
        }
        term_uses(&f.ops, &b.term, &mut uses);
        for u in &uses {
            value[u.0 as usize] = true;
        }
    }
    let wanted = |i: &Inst| match *i {
        Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, d, base, k) if k == k as i32 as i64 && d != base => {
            let b = base.0 as usize;
            (slot[b] != u32::MAX && ndef[b] == 1 && ndef[d.0 as usize] == 1 && !value[d.0 as usize]).then_some(slot[b])
        }
        _ => None,
    };
    if !f.blocks.iter().flat_map(|b| b.insts).any(|i| wanted(i).is_some()) {
        return;
    }
    let g = cur.to_mut();
    for bi in 0..g.blocks.len() {
        let count = g.blocks.insts(bi).iter().filter(|i| wanted(i).is_some()).count();
        if count == 0 {
            continue;
        }
        let (old_insts, old_pos) = g.blocks.at_mut(bi).take();
        let mut new_insts = Vec::with_capacity(old_insts.len() + count);
        let mut new_pos = Vec::with_capacity(old_pos.len() + count);
        for (mut inst, at) in old_insts.into_iter().zip(old_pos) {
            if let Some(n) = wanted(&inst) {
                let fresh = g.vreg(Cls::I);
                if let Inst::IBinI(_, _, _, base, _) = &mut inst {
                    *base = fresh;
                }
                new_insts.push(Inst::SlotAddr(fresh, n));
                new_pos.push(at);
            }
            new_insts.push(inst);
            new_pos.push(at);
        }
        g.blocks.at_mut(bi).replace(&new_insts, &new_pos);
    }
}

/// Keep the hot code contiguous after switch lowering. When the entry ran, use the
/// counting tier's exact zeros. Otherwise use static panic/unwind paths and zero
/// frequencies. Keep loop headers, latches and exits in place (the profile may have
/// stopped mid-loop). RELAX_OPT=-coldout disables both forms.
pub fn sink_cold_blocks(options: &relax_session::Options, f: &Func, freq: Option<&[f32]>) -> Option<(Func, Option<Vec<f32>>)> {
    let nb = f.blocks.len();
    if nb < 3 || crate::stats::opt_off(options, "-coldout") {
        return None;
    }
    let freq = freq.filter(|fr| fr.len() == nb);
    let counted = f.blocks.count(0) > 0.0;
    if counted {
        if !f.blocks.iter().any(|b| b.count() == 0.0) {
            return None;
        }
    } else if !freq.is_some_and(|fr| fr.contains(&0.0))
        && !f.blocks.iter().any(|b| matches!(b.term, Term::Unreachable | Term::Resume | Term::Invoke(..))) {
        return None;
    }
    let reach = reachable(f);
    let mut cold = if counted {
        f.blocks.iter().map(|b| b.count() == 0.0).collect()
    } else {
        let mut cold = crate::dom::cold_blocks(f, &reach);
        if let Some(fr) = freq {
            for (c, &v) in cold.iter_mut().zip(fr) {
                *c |= v == 0.0;
            }
        }
        cold
    };
    cold[0] = false;
    for (c, &r) in cold.iter_mut().zip(&reach) {
        *c &= r;
    }
    if !cold.iter().any(|&x| x) {
        return None;
    }
    if f.blocks.iter().enumerate().any(|(b, blk)| reach[b] && blk.term.succs(&f.ops).any(|t| t as usize <= b)) {
        let preds = preds_of(f, &reach);
        for (header, members) in natural_loops(f, &reach, &preds, true) {
            cold[header as usize] = false;
            for (b, _) in members.iter().enumerate().filter(|(_, m)| **m) {
                for t in f.blocks[b].term.succs(&f.ops) {
                    if t == header {
                        cold[b] = false;
                    } else if !members[t as usize] {
                        cold[t as usize] = false;
                    }
                }
            }
        }
    }
    if !cold.windows(2).any(|p| p[0] && !p[1]) {
        return None;
    }
    let mut order = Vec::with_capacity(nb);
    order.extend((0..nb).filter(|&b| !cold[b]));
    order.extend((0..nb).filter(|&b| cold[b]));
    let mut map = vec![0u32; nb];
    for (new, &old) in order.iter().enumerate() {
        map[old] = new as u32;
    }
    let mut g = f.clone();
    g.used_features |= IrFeature::ColdSplit.bit();
    for bi in 0..g.blocks.len() {
        let mut b = g.blocks.at_mut(bi);
        b.term.map_succs(&mut g.ops, |t| map[t as usize]);
    }
    for i in 0..nb {
        while map[i] as usize != i {
            let j = map[i] as usize;
            g.blocks.swap(i, j);
            map.swap(i, j);
        }
    }
    let freq = freq.map(|fr| order.iter().map(|&old| fr[old]).collect());
    Some((g, freq))
}

/// Natural loops (back edge b -> h with h dominating b): (header, member blocks), innermost
/// (smallest) first. Loops headed by the entry block or entered through an unwind edge are left out.
#[inline(never)]
pub fn natural_loops(f: &Func, reach: &[bool], preds: &PredGraph, all: bool) -> Vec<(u32, Vec<bool>)> {
    // No edge to an earlier or equal block => DAG, zero natural loops (avoids computing idoms).
    if forward_edges(f, reach) {
        return Vec::new();
    }
    let dom = DomTree::over(f, (!crate::stats::opt_env_off("-cfgreuse")).then_some(preds));
    natural_loops_in(f, reach, preds, &dom, all)
}

/// `natural_loops` over the function's dominator tree.
pub(crate) fn natural_loops_in(f: &Func, reach: &[bool], preds: &PredGraph, dom: &DomTree, all: bool) -> Vec<(u32, Vec<bool>)> {
    let nb = f.blocks.len();
    let mut by_header: Vec<(u32, Vec<bool>)> = Vec::new();
    // Count each loop while discovering its members. Sorting must not scan
    // the whole function again for each comparison of two headers.
    let mut headers = vec![(0usize, 0usize); nb];
    let mut work = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        for h in b.term.succs(&f.ops) {
            if !dom.dominates(h, bi as u32) || (h == 0 && !all) {
                continue;
            }
            let (idx, size) = &mut headers[h as usize];
            if *size == 0 {
                *idx = by_header.len();
                *size = 1;
                let mut m = vec![false; nb];
                m[h as usize] = true;
                by_header.push((h, m));
            }
            let members = &mut by_header[*idx].1;
            work.push(bi as u32);
            while let Some(x) = work.pop() {
                if members[x as usize] {
                    continue;
                }
                members[x as usize] = true;
                *size += 1;
                for &p in &preds[x as usize] {
                    if reach[p as usize] {
                        work.push(p);
                    }
                }
            }
        }
    }
    // entered through an unwind edge: no place for entry copies (check preds[*h] instead of all blocks)
    by_header.retain(|(h, m)| {
        all || !preds[*h as usize].iter().any(|&p| !m[p as usize] && matches!(f.blocks[p as usize].term, Term::Invoke(_, u) if u == *h))
    });
    by_header.sort_by_key(|(head, _)| headers[*head as usize].1);
    by_header
}

#[inline(never)]
pub fn preds_of(f: &Func, reach: &[bool]) -> PredGraph {
    PredGraph::new(f, reach)
}

/// Live-in sets per block (bitsets of `words`).
#[inline(never)]
pub(crate) fn live_in_sets(f: &Func, reach: &[bool]) -> LiveSets {
    let tab = OpTab::new(f, reach);
    live_in_from_tab(f, reach, &tab, None)
}

/// What `split_loops` made of a function.
struct LoopSplit {
    func: Func,
    /// per vreg, the one it was split from (u32::MAX: an original)
    origin: Vec<u32>,
    /// the pieces of values a loop only passes through
    through: Vec<bool>,
    /// per piece (the vregs after the originals), the loop it is for, of `loops`
    piece_loop: Vec<u32>,
    loops: usize,
    /// per block: made here, for entry or exit copies
    made: Vec<bool>,
    /// per block, when the original's frequencies were given
    freq: Option<Vec<f32>>,
}

/// How often one iteration of a loop runs each of its blocks: every block's share goes in equal
/// parts to the successors in the loop. Kept between the loops of a function.
#[derive(Default)]
struct LoopPaths {
    /// per block of the function (0 outside the loop)
    share: Vec<f32>,
    /// postorder number, or UNSEEN / OPEN
    post: Vec<u32>,
    order: Vec<u32>,
    stack: Vec<Frame>,
}

impl LoopPaths {
    const UNSEEN: u32 = u32::MAX;
    const OPEN: u32 = u32::MAX - 1;

    /// Empty, with room for a function of `nb` blocks.
    fn ready(&mut self, nb: usize) {
        scratch_ready(&mut self.share, nb);
        scratch_ready(&mut self.post, nb);
        scratch_ready(&mut self.order, nb);
        scratch_ready(&mut self.stack, 64);
    }

    /// `freq`: a successor of frequency 0 takes no share while another one has some.
    fn walk(&mut self, f: &Func, header: u32, inside: impl Fn(u32) -> bool, freq: Option<&[f32]>) {
        for &b in &self.order {
            self.share[b as usize] = 0.0;
            self.post[b as usize] = Self::UNSEEN;
        }
        self.order.clear();
        self.share.resize(f.blocks.len(), 0.0);
        self.post.resize(f.blocks.len(), Self::UNSEEN);
        self.post[header as usize] = Self::OPEN;
        self.stack.push(Frame::new(f, header));
        while let Some(top) = self.stack.last_mut() {
            let b = top.block;
            match top.step(f) {
                Some(t) => if self.post[t as usize] == Self::UNSEEN && inside(t) {
                    self.post[t as usize] = Self::OPEN;
                    self.stack.push(Frame::new(f, t));
                },
                None => {
                    self.post[b as usize] = self.order.len() as u32;
                    self.order.push(b);
                    self.stack.pop();
                }
            }
        }
        self.share[header as usize] = 1.0;
        for k in (0..self.order.len()).rev() {
            let b = self.order[k];
            let (share, post) = (self.share[b as usize], &self.post);
            // an inner loop's back edge takes nothing: what enters that loop leaves it again
            let takes = |t: u32, cold: bool| inside(t) && (t == header || post[t as usize] < k as u32)
                && (cold || freq.is_none_or(|fr| fr[t as usize] > 0.0));
            let succs = || f.blocks[b as usize].term.succs(&f.ops);
            let mut cold = false;
            let mut n = succs().filter(|&t| takes(t, cold)).count();
            if n == 0 {
                cold = true;
                n = succs().filter(|&t| takes(t, cold)).count();
            }
            for t in succs().filter(|&t| t != header && takes(t, cold)) {
                self.share[t as usize] += share / n as f32;
            }
        }
    }
}

/// The iterations a loop is taken to run per entry when no frequency tells: few, as the copies
/// are certain.
const LOOP_TRIPS: f64 = 4.0;
const NESTED_LOOP_TRIPS: f64 = 2.5;

/// Whether the references a loop makes to a value outweigh its copies. Not when a frequency
/// makes the product no number.
fn split_pays(trips: f64, refs: f32, copies: f32) -> bool {
    trips * refs as f64 > 1.5 * copies as f64
}

/// Whether values of the class live in float registers.
fn in_float_reg(cls: Cls) -> bool {
    !matches!(cls, Cls::I)
}

/// Splits the spilled values' live ranges at loops (see `allocate_split`), where the references a
/// loop is expected to make outweigh the copies at its entry and exits; None if nothing changed.
/// One liveness solution serves every loop: splitting an inner loop moves an original's uses and
/// defs to that loop's entry and exit copies, which leaves its liveness at every block outside the
/// loop as it was; blocks made here answer liveness through the block they stand in front of.
/// With `pass_through`: values the first allocation gave a register that live through a loop with
/// spilled references inside it but are never referenced there themselves get a piece too -- saved
/// at the entry, restored at the exits, dead inside -- so the registers they held through the loop
/// go to the loop's own values (a long value that is only passed through keeps the hot block's
/// temporaries in memory otherwise).
#[inline(never)]
fn split_loops(f0: &Func, spilled: &[bool], pass_through: bool, freq: Option<&[f32]>, p1: &mut PlacedAlloc<'_>) -> Option<LoopSplit> {
    let PlacedAlloc { reach: reach0, tab: tab0, live_in, loc: loc0, wts: wts0, preds_cache, loops_all_cache, .. } = p1;
    let (reach0, tab0, live_in, loc0, wts0) = (&*reach0, &*tab0, &*live_in, &*loc0, &*wts0);
    let preds = preds_cache.get_or_insert_with(|| preds_of(f0, reach0));
    let loops_all = loops_all_cache.get_or_insert_with(|| natural_loops(f0, reach0, preds, true));
    let mut loops: Vec<_> = loops_all.iter().filter(|(h, m)| {
        *h != 0 && !preds[*h as usize].iter().any(|&p| !m[p as usize] && matches!(f0.blocks[p as usize].term, Term::Invoke(_, u) if u == *h))
    }).collect();
    let trace = trace_on(f0);
    if trace {
        for (hd, m) in &loops {
            let hb = freq.is_none_or(|fr| m.iter().zip(fr).any(|(&inside, &x)| inside && x > 0.0));
            eprintln!("split-loop {} loop h{} blocks {} hot {}", f0.name(), hd, m.iter().filter(|x| **x).count(), hb);
        }
    }
    if let Some(fr) = freq {
        loops.retain(|(_, m)| m.iter().zip(fr).any(|(&inside, &x)| inside && x > 0.0));
    }
    if !loops.iter().any(|(_, members)| members.iter().enumerate().any(|(b, &inside)| {
        if !inside {
            return false;
        }
        let first = tab0.first[b] as usize;
        (first..=first + f0.blocks.insts(b).len()).any(|k| tab0.uses(k).iter().chain(tab0.defs(k)).any(|&v| spilled[v as usize]))
    })) {
        return None;
    }
    // (the blocks made below edit their neighbours' lists)
    let mut preds: Vec<Vec<u32>> = preds.iter().map(<[u32]>::to_vec).collect();
    let mut owned: Option<Func> = None;
    let nb0 = f0.blocks.len();
    let n_orig = f0.vregs.len();
    let mut origin: Vec<u32> = vec![u32::MAX; n_orig];
    // loop membership as loop indices, and each loop's blocks (blocks made below join them)
    let mut member: Vec<Vec<u32>> = vec![Vec::new(); nb0];
    let mut blocks_of: Vec<Vec<u32>> = vec![Vec::new(); loops.len()];
    for (li, (_, m)) in loops.iter().enumerate() {
        for (bi, x) in m.iter().enumerate() {
            if *x {
                member[bi].push(li as u32);
                blocks_of[li].push(bi as u32);
            }
        }
    }
    // a made block's liveness: that of the block it leads to (alias), less the originals it defines
    let mut alias: Vec<u32> = (0..nb0 as u32).collect();
    // (a made block can lead to another made block: an exit of an inner loop into the entry
    // block made for an outer one -- follow the chain to an original block)
    let live = |f: &Func, alias: &[u32], b: u32, v: u32| -> bool {
        let mut b = b;
        for _ in 0..f.blocks.len() + 1 {
            if (b as usize) < nb0 {
                // an inner loop's exit copies spliced at the start of this block (a target
                // entered only from that loop) define or read the original first: `live_in` is
                // the original function's. An outer loop sharing the exit edge must not copy its
                // own (stale) piece back over the value the inner copy wrote.
                for i in f.blocks.insts(b as usize) {
                    let Inst::Mov(d, s2) = i else { break };
                    if s2.0 == v {
                        return true;
                    }
                    if d.0 == v {
                        return false;
                    }
                }
                return v < n_orig as u32 && live_in.has(b as usize, v);
            }
            for i in f.blocks.insts(b as usize) {
                if let Inst::Mov(d, s2) = i {
                    if s2.0 == v {
                        return true;
                    }
                    if d.0 == v {
                        return false;
                    }
                }
            }
            b = alias[b as usize];
        }
        true
    };
    // new blocks: placed before (entry copies) or after (exit copies) an existing block in the
    // final order: (anchor block, after?, block)
    let mut placed: Vec<(u32, bool, u32)> = Vec::new();
    let mut uses = Vec::new();
    let mut defs = Vec::new();
    let mut seen = vec![false; n_orig];
    let mut defd = vec![false; n_orig];
    let mut refall = vec![false; n_orig];
    let mut touched_ref: Vec<u32> = Vec::new();
    let mut touched_def: Vec<u32> = Vec::new();
    let mut rename_map = vec![u32::MAX; n_orig];
    let mut through_pieces: Vec<u32> = Vec::new();
    let mut piece_loop: Vec<u32> = Vec::new();
    // per block, those made here too
    let mut freqs: Option<Vec<f32>> = freq.map(|fr| (0..nb0).map(|b| fr.get(b).copied().unwrap_or(0.0)).collect());
    let mut sc = ra_scratch(|s| s.split.take()).unwrap_or_else(|| relax_base::zone_alloc::kept_with(Box::default));
    let SplitScratch { paths, refs_in, weight, cands, gains } = &mut *sc;
    paths.ready(nb0);
    scratch_fill(refs_in, n_orig, 0.0f32);
    scratch_ready(weight, n_orig);
    scratch_ready(cands, 64);
    for g in gains.iter_mut() { scratch_ready(g, 16); }
    let (mut capped, mut capped_at) = (0usize, None::<u32>);
    for li in 0..loops.len() {
        let f = owned.as_ref().unwrap_or(f0);
        let header = loops[li].0;
        let (nv_loop, nt_loop) = (f.vregs.len(), through_pieces.len());
        let inl = |b: u32, member: &Vec<Vec<u32>>| member[b as usize].contains(&(li as u32));
        paths.walk(f, header, |b| inl(b, &member), freqs.as_deref());
        let depth = member[header as usize].len();
        // spilled originals referenced inside the loop (pieces made for inner loops are reached
        // through their originals' copies, which are split here too)
        let mut refd: Vec<u32> = Vec::new();
        touched_ref.clear();
        touched_def.clear();
        for &bi in &blocks_of[li] {
            let blk = f.blocks.at(bi as usize);
            let inner = member[bi as usize].len().saturating_sub(depth);
            let share = paths.share[bi as usize] * (LOOP_TRIPS as f32).powi(inner.min(DEPTH_CAP as usize) as i32);
            for i in blk.insts {
                uses_defs(&f.ops, i, &mut uses, &mut defs);
                for v in uses.iter().chain(defs.iter()) {
                    let v = v.0 as usize;
                    if v < n_orig {
                        if !refall[v] {
                            refall[v] = true;
                            touched_ref.push(v as u32);
                        }
                        if spilled[v] {
                            refs_in[v] += share;
                            if !seen[v] {
                                seen[v] = true;
                                refd.push(v as u32);
                            }
                        }
                    }
                }
                for d in &defs {
                    let v = d.0 as usize;
                    if v < n_orig && !defd[v] {
                        defd[v] = true;
                        touched_def.push(v as u32);
                    }
                }
            }
            term_uses(&f.ops, &blk.term, &mut uses);
            for v in &uses {
                let v = v.0 as usize;
                if v < n_orig {
                    if !refall[v] {
                        refall[v] = true;
                        touched_ref.push(v as u32);
                    }
                    if spilled[v] {
                        refs_in[v] += share;
                        if !seen[v] {
                            seen[v] = true;
                            refd.push(v as u32);
                        }
                    }
                }
            }
        }
        // exit edges (from a member to a non-member) and entering blocks
        // (from, to, unwind edge, copies on it take a block of their own)
        let mut exits: Vec<(u32, u32, bool, bool)> = Vec::new();
        for &bi in &blocks_of[li] {
            let t = &f.blocks[bi as usize].term;
            let unwind_to = if let Term::Invoke(_, u) = t { Some(*u) } else { None };
            for s2 in t.succs(&f.ops) {
                if !inl(s2, &member) {
                    exits.push((bi, s2, unwind_to == Some(s2), false));
                }
            }
        }
        if refd.iter().any(|&v| defd[v as usize]) || (pass_through && !refd.is_empty()) {
            // (edges to one target follow each other often: the arms of a switch)
            let mut last = None;
            for (from, to, _, own) in &mut exits {
                let mixed = match last {
                    Some((t, mixed)) if t == *to => mixed,
                    _ => preds[*to as usize].iter().any(|&p| !inl(p, &member) || matches!(f.blocks[p as usize].term, Term::Invoke(_, u) if u == *to)),
                };
                last = Some((*to, mixed));
                *own = mixed || matches!(f.blocks[*from as usize].term, Term::Invoke(_, u) if u == *to);
            }
        }
        let entries: Vec<u32> = preds[header as usize].iter().copied().filter(|p| !inl(*p, &member)).collect();
        let entry_block = !(entries.len() == 1 && matches!(f.blocks[entries[0] as usize].term, Term::Jump(_)));
        let entry_freq = freqs.as_ref().map(|fr| entries.iter().map(|&e| fr[e as usize]).sum::<f32>().min(fr[header as usize]));
        let trips = match (&freqs, entry_freq) {
            (Some(fr), Some(e)) if e > 0.0 => fr[header as usize] as f64 / e as f64,
            _ if depth <= 1 => LOOP_TRIPS,
            _ => NESTED_LOOP_TRIPS,
        };
        let mut split: Vec<(u32, u32, bool, Vec<u32>)> = Vec::new(); // (v, piece, entry copy, exits needing a copy back)
        for &v in &refd {
            let entry = live(f, &alias, header, v);
            let mut back: Vec<u32> = Vec::new();
            let mut ok = true;
            let mut blocks = (entry && entry_block) as u32;
            if defd[v as usize] {
                for (k, &(_, to, unwind, own)) in exits.iter().enumerate() {
                    if live(f, &alias, to, v) {
                        if unwind {
                            ok = false;
                        }
                        blocks += own as u32;
                        back.push(k as u32);
                    }
                }
            }
            let copies = entry as u32 as f32 + back.len() as f32 + 0.5 * blocks as f32;
            if !ok || !split_pays(trips, refs_in[v as usize], copies) {
                continue;
            }
            let piece = origin.len() as u32;
            origin.push(v);
            split.push((v, piece, entry, back));
        }
        // the pieces after these are of values passed through
        let n_refd = split.len();
        // values passed through in registers while the loop's own values spill: up to as many as
        // the loop has spilled values split, those the rest of the function needs least first.
        // Integer and float registers each count for themselves.
        for g in gains.iter_mut() { g.clear(); }
        if pass_through {
            for x in split.iter().filter(|x| matches!(loc0[x.0 as usize], Loc::Stack(_))) {
                gains[in_float_reg(f.vregs[x.0 as usize].cls()) as usize].push(refs_in[x.0 as usize]);
            }
        }
        if gains.iter().any(|g| !g.is_empty()) {
            for g in gains.iter_mut() { g.sort_unstable_by(|a, b| b.total_cmp(a)); }
            cands.clear();
            live_in.each(header as usize, |v| {
                let vi = v as usize;
                if vi < n_orig && matches!(loc0[vi], Loc::Reg(_) | Loc::Flt(_)) && !refall[vi] && !f.vregs[vi].cls().is_vec() {
                    cands.push(v);
                }
            });
            if weight.is_empty() && !cands.is_empty() {
                weight.resize(n_orig, 0.0);
                for (b, blk) in f0.blocks.iter().enumerate().filter(|(b, _)| reach0[*b]) {
                    let first = tab0.first[b] as usize;
                    for k in first..=first + blk.insts.len() {
                        for &v in tab0.uses(k).iter().chain(tab0.defs(k)) { weight[v as usize] += wts0[b]; }
                    }
                }
            }
            // (loops are innermost first)
            let around = member[header as usize].iter().find(|&&x| x as usize > li).map(|&x| wts0[loops[x as usize].0 as usize]);
            cands.sort_unstable_by(|&a, &b| weight[a as usize].total_cmp(&weight[b as usize]).then(a.cmp(&b)));
            let mut freed = [0usize; 2];
            for &v in cands.iter() {
                // the loop value that would take the register
                let kind = in_float_reg(f.vregs[v as usize].cls()) as usize;
                let Some(&gain) = gains[kind].get(freed[kind]) else { continue };
                if !live(f, &alias, header, v) {
                    continue;
                }
                let mut back: Vec<u32> = Vec::new();
                let mut ok = true;
                for (e, &(_, to, unwind, _)) in exits.iter().enumerate() {
                    if live(f, &alias, to, v) {
                        back.push(e as u32);
                        if unwind || back.len() > 2 {
                            ok = false;
                            break;
                        }
                    }
                }
                // read in each iteration of the loop around, it pays for its copies there
                let needed = around.is_some_and(|w| weight[v as usize] >= w);
                if !ok || (needed && !(gain > 2.0 * (1 + back.len()) as f32)) {
                    continue;
                }
                let piece = origin.len() as u32;
                origin.push(v);
                through_pieces.push(piece);
                split.push((v, piece, true, back));
                freed[kind] += 1;
            }
        }
        // (see split_cold_calls): past the cap this loop stays whole; the loops split before it
        // (innermost first) keep their pieces
        if origin.len() - n_orig > SPLIT_GROWTH_MAX(n_orig) {
            origin.truncate(nv_loop);
            through_pieces.truncate(nt_loop);
            split.clear();
            capped += 1;
            capped_at.get_or_insert(header);
        }
        for &v in &touched_ref {
            refall[v as usize] = false;
        }
        for &v in &refd {
            seen[v as usize] = false;
            refs_in[v as usize] = 0.0;
        }
        for &v in &touched_def {
            defd[v as usize] = false;
        }
        if trace {
            let sp: Vec<String> = split.iter().map(|x| format!("v{}->v{}{}", x.0, x.1, if through_pieces.contains(&x.1) { "t" } else { "" })).collect();
            eprintln!("split-loop {} h{} blocks {} exits {} refd {}: {}", f.name(), header, blocks_of[li].len(), exits.len(), refd.len(), sp.join(" "));
        }
        if split.is_empty() {
            continue;
        }
        let f = owned.get_or_insert_with(|| f0.clone());
        piece_loop.resize(origin.len() - n_orig, li as u32);
        for &(v, piece, _, _) in &split {
            let actual = f.vreg(f.vregs[v as usize].cls());
            debug_assert_eq!(actual.0, piece);
        }
        // rename inside the loop (dense lookup instead of per-loop HashMap)
        for &(orig, piece, _, _) in &split {
            rename_map[orig as usize] = piece;
        }
        for &bi in &blocks_of[li] {
            let mut b = f.blocks.at_mut(bi as usize);
            for i in b.insts_mut().iter_mut() {
                i.vregs_mut(&mut f.ops, |r| {
                    if (r.0 as usize) < n_orig {
                        let n = rename_map[r.0 as usize];
                        if n != u32::MAX {
                            r.0 = n;
                        }
                    }
                });
            }
            b.term.vregs_mut(&mut f.ops, |r| {
                if (r.0 as usize) < n_orig {
                    let n = rename_map[r.0 as usize];
                    if n != u32::MAX {
                        r.0 = n;
                    }
                }
            });
        }
        for &(orig, _, _, _) in &split {
            rename_map[orig as usize] = u32::MAX;
        }
        // entry copies: the saves of passed-through values first, whose registers the reloads take
        let ins: Vec<Inst> = split[n_refd..].iter().chain(&split[..n_refd]).filter(|x| x.2).map(|x| Inst::Mov(VReg(x.1), VReg(x.0))).collect();
        if !ins.is_empty() {
            let tp = f.blocks.term_pos(header as usize);
            if !entry_block {
                let mut b = f.blocks.at_mut(entries[0] as usize);
                let p = b.term_pos();
                for i in ins {
                    b.push(i, p);
                }
            } else {
                let nbk = f.blocks.len() as u32;
                let n = ins.len();
                f.blocks.push(BlockBuf { insts: ins, pos: vec![tp; n], term: Term::Jump(header), term_pos: tp, count: -1.0 });
                alias.push(header);
                if let (Some(fr), Some(e)) = (&mut freqs, entry_freq) { fr.push(e); }
                // member of the loops holding the header and every entering block, except this one
                let mut m: Vec<u32> = member[header as usize].iter().copied().filter(|x| *x != li as u32).collect();
                for &e in &entries {
                    m.retain(|x| member[e as usize].contains(x));
                }
                for &x in &m {
                    blocks_of[x as usize].push(nbk);
                }
                member.push(m);
                for &e in &entries {
                    f.blocks[e as usize].term.map_succs(&mut f.ops, |s2| if s2 == header { nbk } else { s2 });
                }
                preds[header as usize].retain(|p| inl(*p, &member));
                preds[header as usize].push(nbk);
                preds.push(entries.clone());
                placed.push((header, false, nbk));
            }
        }
        // exit copies: per exit edge, the values live at its target and defined in the loop
        let mut per_edge: Vec<Vec<Inst>> = vec![Vec::new(); exits.len()];
        for (v, piece, _, back) in &split {
            for &k in back {
                per_edge[k as usize].push(Inst::Mov(VReg(*v), VReg(*piece)));
            }
        }
        // A piece's back edges are selected solely by liveness at the
        // target. All exits to it have identical copies in split order.
        let mut done_target = FxHashSet::default();
        for ((from, to, _, own), copies) in exits.into_iter().zip(per_edge) {
            if copies.is_empty() || done_target.contains(&to) { continue; }
            if !own {
                done_target.insert(to);
                let mut b = f.blocks.at_mut(to as usize);
                let p = b.pos().first().unwrap_or(b.term_pos());
                b.splice(0..0, copies, p);
                continue;
            }
            let nbk = f.blocks.len() as u32;
            let tp = f.blocks.term_pos(to as usize);
            let n = copies.len();
            f.blocks.push(BlockBuf { insts: copies, pos: vec![tp; n], term: Term::Jump(to), term_pos: tp, count: -1.0 });
            alias.push(to);
            if let Some(fr) = &mut freqs { fr.push(fr[from as usize].min(fr[to as usize])); }
            let m: Vec<u32> = member[from as usize].iter().copied().filter(|x| member[to as usize].contains(x)).collect();
            for &x in &m {
                blocks_of[x as usize].push(nbk);
            }
            member.push(m);
            // retarget only this edge (an Invoke's normal edge or a branch arm)
            match &mut f.blocks[from as usize].term {
                Term::Jump(t) => *t = nbk,
                Term::Branch(_, t, e2) | Term::BranchCmp(_, t, e2) => {
                    if *t == to {
                        *t = nbk;
                    }
                    if *e2 == to {
                        *e2 = nbk;
                    }
                }
                Term::Invoke(t, _) => *t = nbk,
                sw @ Term::Switch(..) => sw.map_succs(&mut f.ops, |s2| if s2 == to { nbk } else { s2 }),
                _ => {}
            }
            if let Some(q) = preds[to as usize].iter().position(|p| *p == from) {
                preds[to as usize].remove(q);
            }
            preds[to as usize].push(nbk);
            preds.push(vec![from]);
            placed.push((from, true, nbk));
        }
    }
    ra_scratch(|s| {
        s.split = Some(sc);
        trim_slot(&mut s.split, SplitScratch::keep);
    });
    if capped > 0 {
        eprintln!("relax ra: {}: live-range pieces at the cap ({} over {} values): {} loops left whole, the first headed b{}", f0.name(), SPLIT_GROWTH_MAX(n_orig), n_orig, capped, capped_at.unwrap_or(0));
    }
    let mut f_owned = owned?;
    let f = &mut f_owned;
    let mut made: Vec<bool> = (0..f.blocks.len()).map(|b| b >= nb0).collect();
    // final order: entry blocks right before their header, exit blocks right after their source,
    // so layout (fall-through, back edges in block order) stays as it was
    if !placed.is_empty() {
        let nb = f.blocks.len();
        let n_old = nb - placed.len();
        let mut before: Vec<Vec<u32>> = vec![Vec::new(); nb];
        let mut after: Vec<Vec<u32>> = vec![Vec::new(); nb];
        for &(a2, aft, nbk) in &placed {
            if aft {
                after[a2 as usize].push(nbk);
            } else {
                before[a2 as usize].push(nbk);
            }
        }
        let mut order: Vec<u32> = Vec::with_capacity(nb);
        fn emit(b: u32, before: &[Vec<u32>], after: &[Vec<u32>], order: &mut Vec<u32>) {
            for &x in &before[b as usize] {
                emit(x, before, after, order);
            }
            order.push(b);
            for &x in &after[b as usize] {
                emit(x, before, after, order);
            }
        }
        for b in 0..n_old as u32 {
            emit(b, &before, &after, &mut order);
        }
        debug_assert_eq!(order.len(), nb);
        let mut newidx = vec![0u32; nb];
        for (k, &b) in order.iter().enumerate() {
            newidx[b as usize] = k as u32;
        }
        f.blocks.reorder(order.iter().map(|&b| b as usize));
        f.blocks.for_each_mut(|_, mut b| b.term.map_succs(&mut f.ops, |s2| newidx[s2 as usize]));
        made = order.iter().map(|&b| made[b as usize]).collect();
        freqs = freqs.map(|fr| order.iter().map(|&b| fr[b as usize]).collect());
    }
    let mut through = vec![false; f.vregs.len()];
    for p in through_pieces {
        through[p as usize] = true;
    }
    Some(LoopSplit { func: f_owned, origin, through, piece_loop, loops: loops.len(), made, freq: freqs })
}

fn coalesce_on(options: &relax_session::Options) -> bool {
    !options.no_coalesce
}

/// Do two sorted, disjoint range lists share a position?
#[inline(never)]
fn ranges_meet(x: &[(u32, u32)], y: &[(u32, u32)]) -> bool {
    let (mut i, mut j) = (0, 0);
    while i < x.len() && j < y.len() {
        if x[i].1 < y[j].0 {
            i += 1;
        } else if y[j].1 < x[i].0 {
            j += 1;
        } else {
            return true;
        }
    }
    false
}

/// Union of two sorted, disjoint range lists (touching ranges merged): what `RangeLists::insert` leaves.
#[cfg(test)]
fn union_ranges(x: &[(u32, u32)], y: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(x.len() + y.len());
    let (mut i, mut j) = (0, 0);
    while i < x.len() || j < y.len() {
        let r = if j >= y.len() || (i < x.len() && x[i] <= y[j]) {
            i += 1;
            x[i - 1]
        } else {
            j += 1;
            y[j - 1]
        };
        match out.last_mut() {
            Some(l) if r.0 <= l.1 + 1 => l.1 = l.1.max(r.1),
            _ => out.push(r),
        }
    }
    out
}

/// Renumbers the 8-byte save cells (`cells[0]`: by integer register, `cells[1]`: by float
/// register) so that registers stored or loaded around the same calls sit next to each other,
/// the most executed pairs first. The cells are the same storage: only which register uses which
/// one changes.
fn pair_save_cells(loc: &[Loc], cells: &[[i32; 32]; 5], block_start: &[u32], wts: &[f32], saves: &mut PosLists<(VReg, i32)>, entry_saves: &mut PosLists<(VReg, i32)>, save_skip: &PosVregSet, restore_skip: &PosVregSet) {
    let cell = |v: VReg| match loc[v.0 as usize] {
        Loc::Reg(r) if cells[0][r as usize] != 0 => Some(r as usize),
        Loc::Flt(r) if cells[1][r as usize] != 0 => Some(32 + r as usize),
        _ => None,
    };
    let old = |c: usize| cells[c / 32][c % 32];
    let used: Vec<usize> = (0..64).filter(|&c| old(c) != 0).collect();
    if used.len() < 3 {
        // two cells are neighbours already
        return;
    }
    let mut together = vec![0f32; 64 * 64];
    for (p, list) in saves.iter() {
        let weight = wts[block_start.partition_point(|&s| s <= p) - 1];
        for skip in [save_skip, restore_skip] {
            let mut moved = 0u64;
            for &(v, slot) in list {
                // (a wider value in the register has a cell of its own)
                if let Some(c) = cell(v).filter(|&c| old(c) == slot && !skip.contains(&(p, v.0))) {
                    moved |= 1 << c;
                }
            }
            for &a in &used {
                for &b in &used {
                    if a < b && a / 32 == b / 32 && moved >> a & moved >> b & 1 != 0 {
                        together[a * 64 + b] += weight;
                    }
                }
            }
        }
    }
    let mut pairs: Vec<(f32, usize, usize)> = Vec::new();
    for &a in &used {
        for &b in &used {
            if together[a * 64 + b] > 0.0 {
                pairs.push((together[a * 64 + b], a, b));
            }
        }
    }
    pairs.sort_by(|x, y| y.0.total_cmp(&x.0).then((x.1, x.2).cmp(&(y.1, y.2))));
    // disjoint pairs, heaviest first, then the registers left over
    let mut order: Vec<usize> = Vec::with_capacity(used.len());
    let mut placed = 0u64;
    for (_, a, b) in pairs {
        if (placed >> a | placed >> b) & 1 == 0 {
            placed |= 1 << a | 1 << b;
            order.extend([a, b]);
        }
    }
    order.extend(used.iter().copied().filter(|&c| placed >> c & 1 == 0));
    let mut at: Vec<i32> = used.iter().map(|&c| old(c)).collect();
    at.sort_unstable();
    let mut to = [0i32; 64];
    // a pair takes two neighbours: a wide cell between two of them leaves one for the end
    let mut free = std::collections::VecDeque::from(at);
    let mut single = Vec::new();
    let mut rest = order.as_slice();
    while let [a, b, tail @ ..] = rest {
        if placed >> *a & 1 == 0 {
            break;
        }
        while free.len() >= 2 && free[1] != free[0] + 8 {
            single.extend(free.pop_front());
        }
        let cells = if free.len() >= 2 { free.pop_front().zip(free.pop_front()) } else { None };
        let Some((x, y)) = cells else { break };
        (to[*a], to[*b]) = (x, y);
        rest = tail;
    }
    for (&c, x) in rest.iter().zip(single.into_iter().chain(free)) {
        to[c] = x;
    }
    let renumber = |v: VReg, slot: &mut i32| {
        if let Some(c) = cell(v).filter(|&c| old(c) == *slot) {
            *slot = to[c];
        }
    };
    for (v, slot) in saves.values_flat_mut() {
        renumber(*v, slot);
    }
    for (v, slot) in entry_saves.values_flat_mut() {
        renumber(*v, slot);
    }
}

/// The spill area grown by one slot of class `c` (`spill_offset`).
fn grow_spill(bytes: u32, c: Cls) -> u32 {
    spill_offset(bytes, c.spill_bytes())
}

/// The spill area `bytes` grown by one slot of `n` bytes: 8-byte slots packed, 64-byte (V512)
/// slots at 64-aligned offsets, the other vector slots at 16-aligned ones. The frame keeps only
/// 16-byte alignment, so a 64-byte slot's moves are the unaligned forms all the same.
fn spill_offset(bytes: u32, n: u32) -> u32 {
    match n {
        8 => bytes + 8,
        64 => bytes.next_multiple_of(64) + 64,
        n => bytes.next_multiple_of(16) + n,
    }
}

/// Assign an interval in start order. Only the earliest end can decide
/// whether any slot is already free at the new start.
fn reuse_expired(ends: &mut BinaryHeap<Reverse<(u32, i32)>>, start: u32, end: u32, bytes: &mut u32, width: u32) -> i32 {
    if let Some(mut earliest) = ends.peek_mut() {
        let Reverse((last, offset)) = *earliest;
        if last < start {
            *earliest = Reverse((end, offset));
            return offset;
        }
    }
    *bytes = spill_offset(*bytes, width);
    let offset = *bytes as i32;
    ends.push(Reverse((end, offset)));
    offset
}

/// Repacks the spill slots (`Loc::Stack` offsets) so that slots whose values cannot be live at
/// once share one offset: a slot's occupancy is its values' live ranges (with holes), which hold
/// every position one of them is defined at (a dead definition still stores); slots are placed in
/// order of their first position into the first offset whose occupancy they do not meet.
/// Each slot size (64, 32, 16 and 8 bytes, as `spill_offset` places them) is packed separately.
/// Returns the new spill area size.
fn pack_spill_slots(f: &Func, loc: &mut [Loc], ranges: &Ranges, start: &[u32], spill_bytes: u32, reuse_large: bool) -> u32 {
    let mut sc = place_scratch();
    let bytes = pack_spill_slots_in(f, loc, ranges, start, spill_bytes, reuse_large, &mut sc.merged, &mut sc.placed);
    give_place_scratch(sc);
    bytes
}

/// `occ_r`: what the old slots hold, `placed`: what each new one of a size holds
#[allow(clippy::too_many_arguments)]
fn pack_spill_slots_in(f: &Func, loc: &mut [Loc], ranges: &Ranges, start: &[u32], spill_bytes: u32, reuse_large: bool, occ_r: &mut RangeLists, placed: &mut RangeLists) -> u32 {
    // Dense per-slot occupancy indexed by `o >> 3` (all spill offsets are 8-byte multiples <= spill_bytes).
    let nslots = (spill_bytes as usize >> 3) + 1;
    let mut used = vec![false; nslots];
    occ_r.reset(nslots);
    let mut occ_w = vec![0u32; nslots];
    let mut n_occ = 0usize;
    let mut max_off = 0u32;
    for v in 0..loc.len() {
        if let Loc::Stack(o) = loc[v] {
            let si = o as usize >> 3;
            if !used[si] {
                used[si] = true;
                n_occ += 1;
                max_off = max_off.max(o as u32);
                occ_w[si] = 8;
            }
            if start[v] == u32::MAX {
                occ_r.insert(si, &[(0, u32::MAX)]);
            } else {
                occ_r.insert(si, ranges.of(v as u32));
            }
            occ_w[si] = occ_w[si].max(f.vregs[v].cls().spill_bytes());
        }
    }
    if n_occ < 2 {
        return max_off;
    }
    let mut old: Vec<(u32, i32, u32)> = Vec::with_capacity(n_occ);
    for si in 0..nslots {
        if used[si] {
            old.push((occ_r.of(si).first().map_or(0, |x| x.0), (si << 3) as i32, occ_w[si]));
        }
    }
    old.sort_unstable_by_key(|x| (x.0, x.1));
    let mut bytes = 0u32;
    let mut to = vec![0i32; nslots];
    for wide in [64u32, 32, 16, 8] {
        // (offset, max_end), the union of the occupancies placed there in `placed`
        let mut slots: Vec<(i32, u32)> = Vec::new();
        placed.reset(0);
        let mut ends = BinaryHeap::new();
        for &(_, o, w) in &old {
            if w != wide {
                continue;
            }
            let r = occ_r.of(o as usize >> 3);
            let r_first = r.first().map_or(0, |x| x.0);
            let r_last = r.last().map_or(0, |x| x.1);
            let found = if slots.len() <= 256 {
                slots.iter().enumerate().position(|(k, s)| (!r.is_empty() && s.1 < r_first) || !ranges_meet(placed.of(k), r))
            } else if reuse_large {
                // Past the linear search limit, reuse whole expired slots
                // in start order without scanning the frame.
                if ends.is_empty() {
                    ends.extend(slots.iter().map(|s| Reverse((s.1, s.0))));
                }
                to[o as usize >> 3] = reuse_expired(&mut ends, r_first, r_last, &mut bytes, wide);
                continue;
            } else {
                None
            };
            match found {
                Some(k) => {
                    // (strictly after the slot's end: appended in place)
                    placed.insert(k, r);
                    slots[k].1 = placed.of(k).last().map_or(0, |x| x.1);
                    to[o as usize >> 3] = slots[k].0;
                }
                None => {
                    bytes = spill_offset(bytes, wide);
                    slots.push((bytes as i32, r_last));
                    placed.push(r);
                    to[o as usize >> 3] = bytes as i32;
                }
            }
        }
    }
    for l in loc.iter_mut() {
        if let Loc::Stack(o) = *l {
            *l = Loc::Stack(to[o as usize >> 3]);
        }
    }
    bytes
}

/// RELAX_NO_SLOT_SHARE=1: every spilled value keeps a slot of its own
fn slot_share_on(options: &relax_session::Options) -> bool {
    !options.no_slot_share
}

fn remat_on(options: &relax_session::Options) -> bool {
    !options.no_remat
}


/// Constants and loops (backend preparation, target rules in `fits`):
/// - an operation on a constant vreg whose immediate form the target encodes takes that form
///   (`IBin` / `ICmp` with a single-def `Iconst` operand -> `IBinI` / `ICmpI`);
/// - immediates it cannot encode, inside loops, become registers: `IBinI` / `ICmpI` there turn
///   into `IBin` / `ICmp` on a constant vreg;
/// - constants used inside loops are defined once outside them, one vreg per value and place:
///   at the entry, or with `near` at the nearest dominator of the loop that is in no loop (the
///   block before the loop nest; a function whose loops sit in rarely taken arms, such as a
///   tokenizer's `next`, then builds none of them on the common path).
/// The allocator then keeps such a constant in a register across the loop, or recomputes it at
/// the use when none is free (what the backend did at every use before).
/// - with `floats`, float constants defined inside loops move out too (one vreg per value and
///   width): for targets that build them with instructions or a literal-pool load at each
///   definition (arm64 `fmov #imm`, `ldr s / d, =lit`), not for those that fold them into the
///   using instruction's memory operand (x64).
/// With measured block frequencies (`freq`, O3) a constant stays where it is when its block runs
/// no more often than the home block (a loop that rarely goes round: a state machine's `loop`
/// around its whole body would otherwise build every constant of every arm per call).
/// Returns the rewritten copy, or None when there is nothing to do.
pub(crate) fn hoist_loop_consts_cow(cur: &mut std::borrow::Cow<'_, Func>, fits: &dyn Fn(&Inst) -> bool, floats: bool, near: bool, freq: Option<&[f32]>) {
    let f = &**cur;
    // without an edge back there is no loop (loop_depths), and all that is left is a constant
    // operand becoming an immediate: nothing without both a constant and an operation to take one
    if f.blocks.iter().enumerate().all(|(bi, b)| b.term.succs(&f.ops).all(|t| t as usize > bi)) {
        let (mut constant, mut taker) = (false, false);
        let found = f.blocks.iter().flat_map(|b| b.insts).any(|i| {
            constant |= matches!(i, Inst::Iconst(..));
            taker |= matches!(i, Inst::IBin(..) | Inst::ICmp(..));
            constant && taker
        });
        if !found {
            return;
        }
    }
    let reach = reachable(f);
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    let mut ndef = vec![0u32; nv];
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        }
    }
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 2;
    }
    let mut cval: Vec<Option<i64>> = vec![None; nv];
    for b in &f.blocks {
        for i in b.insts {
            if let Inst::Iconst(d, k) = i {
                if ndef[d.0 as usize] == 1 {
                    cval[d.0 as usize] = Some(*k);
                }
            }
        }
    }
    let depth = loop_depths(f, &reach);
    let has_loop = depth.iter().any(|d| *d > 0);
    // where a constant of a block in a loop is defined: the entry, or (near) its nearest
    // dominator in no loop (it dominates every use of a value defined in that block)
    let idom = if near && has_loop { crate::dom::idoms(f) } else { Vec::new() };
    let home = |bi: usize| -> u32 {
        if idom.is_empty() {
            return 0;
        }
        let mut t = bi as u32;
        while depth[t as usize] > 0 && t != 0 {
            t = idom[t as usize];
        }
        t
    };
    let mut changed = false;
    // Keep insertion order within each block independent of the hash buckets.
    let mut consts = FxHashMap::default();
    let mut fconsts = FxHashMap::default();
    let mut defs: FxHashMap<u32, (Vec<Inst>, Vec<Inst>)> = FxHashMap::default();
    let mut moved = Vec::new();
    for bi in 0..nb {
        if !reach[bi] {
            continue;
        }
        let h = if depth[bi] > 0 { home(bi) } else { 0 };
        let iterates = match freq {
            Some(fr) if fr.len() == nb => fr[bi] > 1.5 * fr[h as usize],
            _ => true,
        };
        let in_loop = depth[bi] > 0 && iterates;
        let ninst = cur.blocks.insts(bi).len();
        for k in 0..ninst {
            let i = &cur.blocks.insts(bi)[k];
            // immediate forms the target encodes
            let as_imm = match *i {
                Inst::IBin(op, it, d, a, c) if cval[c.0 as usize].is_some() && !matches!(op, IOp::Div | IOp::Rem | IOp::MulHi) => Some(Inst::IBinI(op, it, d, a, cval[c.0 as usize].unwrap())),
                Inst::IBin(op @ (IOp::Add | IOp::Mul | IOp::And | IOp::Or | IOp::Xor), it, d, c, a) if cval[c.0 as usize].is_some() && cval[a.0 as usize].is_none() => Some(Inst::IBinI(op, it, d, a, cval[c.0 as usize].unwrap())),
                Inst::ICmp(cc, sg, d, a, c) if cval[c.0 as usize].is_some() => Some(Inst::ICmpI(cc, sg, d, a, cval[c.0 as usize].unwrap())),
                _ => None,
            };
            if let Some(ii) = as_imm {
                if fits(&ii) {
                    cur.to_mut().blocks.at_mut(bi).set(k, ii);
                    changed = true;
                    continue;
                }
            }
            if !in_loop {
                continue;
            }
            match *i {
                // a constant defined in the loop: defined outside it instead
                Inst::Iconst(d, v) if ndef[d.0 as usize] == 1 => {
                    changed = true;
                    if moved.is_empty() { moved.resize(nv, None); }
                    moved[d.0 as usize] = Some(*consts.entry((v, h)).or_insert_with(|| {
                        defs.entry(h).or_default().0.push(Inst::Iconst(d, v));
                        d
                    }));
                }
                Inst::Fconst(d, bits, w) if floats && ndef[d.0 as usize] == 1 => {
                    changed = true;
                    if moved.is_empty() { moved.resize(nv, None); }
                    moved[d.0 as usize] = Some(*fconsts.entry((bits, w, h)).or_insert_with(|| {
                        defs.entry(h).or_default().1.push(Inst::Fconst(d, bits, w));
                        d
                    }));
                }
                Inst::IBinI(.., v) | Inst::ICmpI(.., v) if !fits(i) => {
                    let g = cur.to_mut();
                    changed = true;
                    let c = *consts.entry((v, h)).or_insert_with(|| {
                        let c = g.vreg(Cls::I);
                        defs.entry(h).or_default().0.push(Inst::Iconst(c, v));
                        c
                    });
                    let i = &mut *g.blocks.inst_mut(bi, k);
                    *i = match *i {
                        Inst::IBinI(op, it, d, a, _) => Inst::IBin(op, it, d, a, c),
                        Inst::ICmpI(cc, sg, d, a, _) => Inst::ICmp(cc, sg, d, a, c),
                        _ => unreachable!(),
                    };
                }
                _ => {}
            }
        }
    }
    if !changed {
        return;
    }
    let g = cur.to_mut();
    if !moved.is_empty() {
        // The original definition disappears even when it supplied the representative.
        let rename = |r: &mut VReg| {
            if let Some(&Some(v)) = moved.get(r.0 as usize) { *r = v; }
        };
        let keep = |i: &Inst| !matches!(i, Inst::Iconst(d, _) | Inst::Fconst(d, _, _) if moved.get(d.0 as usize).is_some_and(Option::is_some));
        for bi in 0..g.blocks.len() {
            let mut b = g.blocks.at_mut(bi);
            b.retain(|_, i| keep(i));
            for i in &mut *b.insts_mut() {
                i.vregs_mut(&mut g.ops, rename);
            }
            b.term.vregs_mut(&mut g.ops, rename);
        }
    }
    // Integer definitions precede float definitions, each in first-seen order.
    for (hb, (ints, floats)) in defs {
        let mut b = g.blocks.at_mut(hb as usize);
        let p0 = b.pos().first().unwrap_or(b.term_pos());
        b.splice(0..0, floats, p0);
        b.splice(0..0, ints, p0);
    }
}

/// Loop depths above this weigh as this one (8^depth block weights).
const DEPTH_CAP: u32 = 5;

/// Indexed accesses of one base and index in a block, some with displacements (unrolled copies:
/// [b + i*4 + 4], [b + i*4 + 8], ...): one address `p = b + (i << s)` before the first and plain
/// accesses `[p + off]` after it -- for targets whose indexed form takes no displacement (arm64
/// otherwise adds base and index again for each). Returns the rewritten copy, or None.
pub fn share_index_bases_cow(cur: &mut std::borrow::Cow<'_, Func>) {
    if !cur.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::LoadX(..) | Inst::StoreX(..) | Inst::VLoadX(..) | Inst::VStoreX(..)))) {
        return;
    }
    let nb = cur.blocks.len();
    for bi in 0..nb {
        let plan: Vec<(usize, (VReg, VReg, u8), Vec<usize>)> = {
            let b = cur.blocks.at(bi);
            // (base, idx, sh) -> [inst index], current run (reset when base or idx is redefined)
            let mut groups: Vec<((VReg, VReg, u8), Vec<usize>)> = Vec::new();
            let mut open: Vec<usize> = Vec::new(); // indices into groups still valid
            for (k, i) in b.insts.iter().enumerate() {
                let key = match i {
                    Inst::LoadX(_, _, base, x, sh, _) | Inst::StoreX(_, base, x, sh, _, _) | Inst::VLoadX(_, base, x, sh, _) | Inst::VStoreX(base, x, sh, _, _) => Some((*base, *x, *sh)),
                    _ => None,
                };
                if let Some(key) = key {
                    match open.iter().find(|gi| groups[**gi].0 == key) {
                        Some(&gi) => groups[gi].1.push(k),
                        None => {
                            groups.push((key, vec![k]));
                            open.push(groups.len() - 1);
                        }
                    }
                }
                // a def of a base or index closes its groups (after this instruction: a load's own
                // destination may be its index)
                for_defs(&cur.ops, i, |d| {
                    open.retain(|gi| {
                        let (bs, x, _) = groups[*gi].0;
                        bs != d && x != d
                    });
                });
            }
            let mut p: Vec<(usize, (VReg, VReg, u8), Vec<usize>)> = groups
                .into_iter()
                .filter(|(_, ks)| ks.len() >= 2 && ks.iter().any(|k| matches!(b.insts[*k], Inst::LoadX(_, _, _, _, _, o) | Inst::StoreX(_, _, _, _, o, _) | Inst::VLoadX(_, _, _, _, o) | Inst::VStoreX(_, _, _, o, _) if o != 0)))
                .map(|(key, ks)| (ks[0], key, ks))
                .collect();
            p.sort_by(|a, b2| b2.0.cmp(&a.0));
            p
        };
        if plan.is_empty() {
            continue;
        }
        let gf = cur.to_mut();
        // the accesses are rewritten in place first, the address definitions spliced in after,
        // back to front (groups interleave: a load and a store run of one copy loop; splicing a
        // group's definition first moved the other group's later accesses off their indices)
        let mut splices: Vec<(usize, Vec<Inst>)> = Vec::new();
        for (first, (base, x, sh), ks) in plan {
            let p = gf.vreg(Cls::I);
            let mut ins: Vec<Inst> = Vec::new();
            if sh > 0 {
                let s = gf.vreg(Cls::I);
                ins.push(Inst::IBinI(IOp::Shl, IntTy { bits: 64, signed: false }, s, x, sh as i64));
                ins.push(Inst::IBin(IOp::Add, IntTy { bits: 64, signed: false }, p, base, s));
            } else {
                ins.push(Inst::IBin(IOp::Add, IntTy { bits: 64, signed: false }, p, base, x));
            }
            let mut blk = gf.blocks.at_mut(bi);
            for k in &ks {
                blk.set(*k, match blk.insts()[*k] {
                    Inst::LoadX(m, d, _, _, _, o) => Inst::Load(m, d, p, o),
                    Inst::StoreX(m, _, _, _, o, v) => Inst::Store(m, p, o, v),
                    Inst::VLoadX(d, _, _, _, o) => Inst::VLoad(d, p, o),
                    Inst::VStoreX(_, _, _, o, v) => Inst::VStore(p, o, v),
                    ref other => other.clone(),
                });
            }
            splices.push((first, ins));
        }
        // plan is sorted by first index, descending
        let mut blk = gf.blocks.at_mut(bi);
        for (first, ins) in splices {
            let ps = blk.pos().at(first);
            blk.splice(first..first, ins, ps);
        }
    }
}

/// Legacy encodings on x64 cannot address xmm16..31. An operand window may
/// also serve a use emitted without EVEX, even on an AVX-512 machine.
fn float_window_reg(options: &relax_session::Options, r: u8) -> bool {
    r < 16 || options.target.starts_with("aarch64")
}

/// A spilled operand can borrow a live register copy in the same block.
/// Callers needing an owned map can request a copy. Both emitters and the checker use the original.
pub fn copy_reuse(options: &relax_session::Options, _f: &Func, al: &Alloc) -> PosVregRegs {
    if crate::stats::opt_off(options, "-copyreuse") { PosVregRegs::default() } else { al.copy_reg.clone() }
}

fn copy_reuse_with_live_in(
    options: &relax_session::Options, f: &Func, al: &Alloc, reach: &[bool], tab: &OpTab, live_in: Option<&LiveSets>, floats: bool,
) -> PosVregRegs {
    let mut fresh = None;
    let mut out: Vec<(u64, u8)> = Vec::new();
    let no_live_out = crate::stats::opt_off(options, "-copyliveout");
    let pair = |i: &Inst| {
        let Inst::Mov(d, s) = *i else { return None };
        let cls = f.cls(d);
        if cls != f.cls(s) {
            return None;
        }
        let float = floats && matches!(cls, Cls::F32 | Cls::F64);
        match (al.loc[d.0 as usize], al.loc[s.0 as usize]) {
            (Loc::Reg(r), Loc::Stack(_)) if cls == Cls::I => Some((s.0, d.0, r)),
            (Loc::Stack(_), Loc::Reg(r)) if cls == Cls::I => Some((d.0, s.0, r)),
            (Loc::Flt(r), Loc::Stack(_)) if float && float_window_reg(options, r) => Some((s.0, d.0, r)),
            (Loc::Stack(_), Loc::Flt(r)) if float && float_window_reg(options, r) => Some((d.0, s.0, r)),
            _ => None,
        }
    };
    let mut have: Vec<(u32, u32, u8)> = Vec::new();
    let mut reads = Vec::new();
    // Per register vreg, the first event at or after the reverse cursor.
    // A block without an event falls back to the allocator's live-out solution.
    let mut next = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        let Some(first) = b.insts.iter().position(|i| pair(i).is_some()) else { continue };
        let k0 = tab.first[bi] as usize;
        have.clear();
        for (ii, i) in b.insts.iter().enumerate().skip(first) {
            if !have.is_empty() {
                for &u in tab.uses(k0 + ii) {
                    if let Some(&(_, c, r)) = have.iter().find(|h| h.0 == u) {
                        if f.vregs[u as usize].cls() == Cls::I || !matches!(i, any_call!()) {
                            reads.push((ii, u, c, r));
                        }
                    }
                }
                if matches!(i, any_call!()) {
                    have.clear();
                }
                let ds = tab.defs(k0 + ii);
                have.retain(|h| !ds.contains(&h.0) && !ds.contains(&h.1));
            }
            if let Some(p) = pair(i) {
                have.push(p);
            }
        }
        if reads.is_empty() {
            continue;
        }
        next.resize(f.vregs.len(), (usize::MAX, false));
        let n = b.insts.len();
        let cmp_tail = branch_compare(&f.ops, b, &al.uses).1 + 1 == n;
        for &u in tab.uses(k0 + n) {
            next[u as usize] = (bi, true);
        }
        for ii in (first + 1..n).rev() {
            let ds = tab.defs(k0 + ii);
            let us = tab.uses(k0 + ii);
            while reads.last().is_some_and(|x| x.0 == ii) {
                let (_, u, c, r) = reads.pop().unwrap();
                // Terminator operands can still be read after the last instruction,
                // or after the penultimate instruction with a fused compare.
                let tail = ii + 1 == n || (ii + 2 == n && cmp_tail);
                if tail && (ii..n).any(|k| {
                    let d = tab.defs(k0 + k);
                    d.contains(&u) || d.contains(&c)
                }) {
                    continue;
                }
                let (block, read) = next[c as usize];
                let holds = if !tail && us.contains(&c) {
                    true
                } else if ds.contains(&c) {
                    false
                } else if block == bi {
                    read
                } else if no_live_out {
                    false
                } else {
                    let li = match live_in {
                        Some(li) => li,
                        None => fresh.get_or_insert_with(|| live_in_from_tab(f, reach, tab, None)),
                    };
                    b.term.succs(&f.ops).any(|s| li.has(s as usize, c))
                };
                if holds {
                    out.push((PosVregSet::key(al.inst_pos(bi, ii), u), r));
                }
            }
            if reads.is_empty() {
                break;
            }
            for &d in ds {
                next[d as usize] = (bi, false);
            }
            for &u in us {
                next[u as usize] = (bi, true);
            }
        }
    }
    PosVregRegs::from_entries(out)
}

/// Loop counters stepped before their last read of the old value (`Range::next`: `old = i;
/// i = i + 1;` at the top of the body, the body reads `old`, the latch tests `i`): the step moves
/// down to the first instruction that reads or writes `i` again, along blocks entered only from
/// the block before, past side exits where `i` is dead (bounds-check panics). `old` then lives only
/// where `i` still holds the same value, so the allocator joins them (`equal_copies`) and the copy
/// `mov old, i` per iteration is gone (LLVM: one induction variable, its increment at the latch).
/// A step is `i = i +- k` in place or `t = i +- k; i = t` (t read only by that move).
/// RELAX_OPT=-sinkinc off.
pub fn sink_increments_cow(options: &relax_session::Options, cur_cow: &mut std::borrow::Cow<'_, Func>) {
    let f = &**cur_cow;
    // The first step that can move already writes its input, directly or
    // through the following move. Count uses and build the CFG only then.
    if crate::stats::opt_off(options, "-sinkinc") || !f.blocks.iter().any(|b| {
        b.insts.iter().enumerate().any(|(k, i)| match *i {
            Inst::IBinI(IOp::Add | IOp::Sub, _, t, x, _) => t == x || matches!(b.insts.get(k + 1), Some(Inst::Mov(d, s)) if *d == x && *s == t),
            _ => false,
        })
    }) {
        return;
    }
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    let mut uses = vec![0u32; nv];
    let mut ndef = vec![0u32; nv];
    for b in &f.blocks {
        for i in b.insts {
            i.for_uses_defs(&f.ops, |u| uses[u.0 as usize] += 1, |d| ndef[d.0 as usize] += 1);
        }
        b.term.for_uses(&f.ops, |u| uses[u.0 as usize] += 1);
    }
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let reach = reachable(f);
    let preds = preds_of(f, &reach);
    let touches = |ops: &OpPool, i: &Inst, v: VReg| {
        let mut t = false;
        for_uses(ops, i, |u| t |= u == v);
        for_defs(ops, i, |d| t |= d == v);
        t
    };
    let mut seen_ver = vec![0u32; nb];
    let mut seen_ep = 0u32;
    let mut work: Vec<u32> = Vec::new();
    // is v read on some path from the start of block x before it is written?
    let mut live_in = |f: &Func, x: u32, v: VReg| -> bool {
        if seen_ep == u32::MAX {
            seen_ver.fill(0);
            seen_ep = 0;
        }
        seen_ep += 1;
        let ep = seen_ep;
        work.clear();
        work.push(x);
        while let Some(b) = work.pop() {
            if seen_ver[b as usize] == ep {
                continue;
            }
            seen_ver[b as usize] = ep;
            let blk = f.blocks.at(b as usize);
            let mut written = false;
            for i in blk.insts {
                let mut r = false;
                for_uses(&f.ops, i, |u| r |= u == v);
                if r {
                    return true;
                }
                let mut w = false;
                for_defs(&f.ops, i, |d| w |= d == v);
                if w {
                    written = true;
                    break;
                }
            }
            if written {
                continue;
            }
            let mut read = false;
            blk.term.for_uses(&f.ops, |u| read |= u == v);
            if read {
                return true;
            }
            if let Term::Switch(_, t) = &blk.term {
                work.extend(f.ops.switch(*t).succ.iter().copied());
            } else {
                work.extend(blk.term.succs(&f.ops));
            }
        }
        false
    };
    let mut cand_pos: Vec<usize> = Vec::new();
    for bi in 0..nb {
        if !reach[bi] {
            continue;
        }
        cand_pos.clear();
        for (a, inst) in cur_cow.blocks.insts(bi).iter().enumerate().rev() {
            if matches!(inst, Inst::IBinI(IOp::Add | IOp::Sub, ..)) {
                cand_pos.push(a);
            }
        }
        // the block's steps, last first: a step only ever moves down and each is looked at once
        // (two steps of different counters before a common reader would otherwise keep hopping
        // over each other)
        for &a in &cand_pos {
            let cur = &**cur_cow;
            let b = cur.blocks.at(bi);
            // the step at a: (counter, number of instructions)
            let step = match b.insts[a] {
                Inst::IBinI(IOp::Add | IOp::Sub, _, d, x, _) if d == x && ndef[d.0 as usize] >= 2 => Some((d, 1)),
                Inst::IBinI(IOp::Add | IOp::Sub, _, t, x, _) if t != x && ndef[t.0 as usize] == 1 && uses[t.0 as usize] == 1 && matches!(b.insts.get(a + 1), Some(Inst::Mov(d, s)) if *d == x && *s == t) => Some((x, 2)),
                _ => None,
            };
            let Some((v, n)) = step else { continue };
            // walk to the first instruction that reads or writes v
            let (mut c, mut k) = (bi as u32, a + n);
            let target = loop {
                let blk = cur.blocks.at(c as usize);
                if let Some(off) = blk.insts[k..].iter().position(|i| touches(&cur.ops, i, v)) {
                    break (c, k + off);
                }
                let mut read = false;
                blk.term.for_uses(&cur.ops, |u| read |= u == v);
                // (an Invoke's call stays last: a step stopping in its block goes before the call)
                let end = (c, if matches!(blk.term, Term::Invoke(..)) { blk.insts.len().saturating_sub(1).max(if c as usize == bi { a + n } else { 0 }) } else { blk.insts.len() });
                if read {
                    break end;
                }
                // one way on: the successor entered only from here, the others side exits where v is dead
                let (succ, n_succ) = match &blk.term {
                    Term::Jump(t) => ([*t, 0], 1usize),
                    Term::Branch(_, t, e) | Term::BranchCmp(_, t, e) | Term::Invoke(t, e) if t != e => ([*t, *e], 2usize),
                    _ => break end,
                };
                let mut on = [0u32; 2];
                let mut n_on = 0usize;
                for &s in &succ[..n_succ] {
                    if s as usize != bi && preds[s as usize].len() == 1 && preds[s as usize][0] == c {
                        on[n_on] = s;
                        n_on += 1;
                    }
                }
                // an Invoke continues at its normal successor only (its call is the block's last instruction)
                // (of two such successors, the one that still needs v: the other is a side exit)
                let next = match &blk.term {
                    Term::Invoke(t, _) => on[..n_on].contains(t).then_some(*t),
                    _ if n_on == 1 => Some(on[0]),
                    _ => {
                        let mut found = None;
                        let mut count = 0usize;
                        for &s in &on[..n_on] {
                            if live_in(cur, s, v) {
                                found = Some(s);
                                count += 1;
                            }
                        }
                        if count == 1 { found } else { None }
                    }
                };
                let Some(next) = next else { break end };
                if succ[..n_succ].iter().any(|&s| s != next && live_in(cur, s, v)) {
                    break end;
                }
                c = next;
                k = 0;
            };
            if target == (bi as u32, a + n) {
                continue;
            }
            let gf = cur_cow.to_mut();
            let mut sb = gf.blocks.at_mut(bi);
            let moved: Vec<(Inst, u64)> = (a..a + n).map(|k| (sb.insts()[k], sb.pos().at(k))).collect();
            sb.remove_range(a..a + n);
            let at = if target.0 as usize == bi { target.1 - n } else { target.1 };
            let mut tb = gf.blocks.at_mut(target.0 as usize);
            for (j, (i, p)) in moved.into_iter().enumerate() {
                tb.insert(at + j, i, p);
            }
        }
    }
}

/// Selects on one condition next to each other: a later `Sel` on c moves up to right after the
/// first one in its block when nothing it passes defines its operands or touches its result, and
/// no call is passed. `x.min(y)` and `x.max(y)` (one compare, two selects) with arithmetic between
/// them otherwise made x64 materialise the condition (setcc + movzx) and test it again for the
/// second cmov (the arithmetic sets the flags); adjacent, both cmovs read the compare's flags.
pub fn pair_selects_cow(cur: &mut std::borrow::Cow<'_, Func>) {
    let nb = cur.blocks.len();
    for bi in 0..nb {
        if !cur.blocks[bi].may_have(op::SEL) { continue; }
        let mut i = 0;
        loop {
            let b = cur.blocks.at(bi);
            let n = b.insts.len();
            if i >= n {
                break;
            }
            let Inst::Sel(_, c, _, _) = b.insts[i] else {
                i += 1;
                continue;
            };
            // the run of selects on c that starts here
            let mut end = i + 1;
            while end < n && matches!(b.insts[end], Inst::Sel(_, c2, _, _) if c2 == c) {
                end += 1;
            }
            let mut k = end;
            let mut moved = None;
            while k < n {
                let inst = &b.insts[k];
                if matches!(inst, any_call!()) {
                    break;
                }
                let mut redef_c = false;
                for_defs(&cur.ops, inst, |d| redef_c |= d == c);
                if redef_c {
                    break;
                }
                if let Inst::Sel(d, c2, x, y) = *inst {
                    if c2 == c {
                        let blocked = (end..k).any(|j| {
                            let mut bad = false;
                            for_defs(&cur.ops, &b.insts[j], |w| bad |= w == x || w == y || w == d);
                            for_uses(&cur.ops, &b.insts[j], |u| bad |= u == d);
                            bad
                        });
                        if !blocked {
                            moved = Some(k);
                            break;
                        }
                    }
                }
                k += 1;
            }
            match moved {
                Some(k) => {
                    let mut blk = cur.to_mut().blocks.at_mut(bi);
                    blk.move_inst(k, end);
                    // look at the grown run again
                }
                None => i = end,
            }
        }
    }
}

/// The compare a block's branch reads and how many of its instructions come before it: the
/// terminator's own (`Term::BranchCmp`), or a compare used only by the `Branch` right after it
/// (the tiers that run no `compares_into_readers` lower `if a < b` so), which the emitters fuse
/// the same way and never emit as an instruction.
pub fn branch_compare(ops: &OpPool, b: BlockRef<'_>, uses: &[u32]) -> (Option<Cmp>, usize) {
    let n = b.insts.len();
    match b.term {
        Term::BranchCmp(c, ..) => (Some(ops.cmp(c)), n),
        Term::Branch(c, ..) if n > 0 && uses[c.0 as usize] == 1 => match Cmp::of(&b.insts[n - 1]) {
            Some((d, cmp)) if d == c => (Some(cmp), n - 1),
            _ => (None, n),
        },
        _ => (None, n),
    }
}

/// Branches and selects read their compare in place (`Term::BranchCmp`, `Inst::SelCmp`): the
/// condition is the flags of a compare made right at the reader (`cmp; jcc`, `cmp; cmov`) and never
/// lives in a register: no setcc, zero extension and test (LLVM's CodeGenPrepare sinks compares
/// into the blocks of their users for the same reason). A reader's condition is the compare that
/// made it, in its block or one that runs before it on every path (CSE: `x.max(y)` beside
/// `x.min(y)`; LICM: a loop's `tag == k`), through copies and `c ^ 1` (the opposite compare). A
/// block that only branches on a bool its predecessor has just made is skipped: `v = a < b; jump B`
/// with `B: branch v` becomes `branch a < b` (a constant bool: a jump). Compares, copies and
/// constants left without readers go; a pure operand made only for the branch moves next to it
/// (`t = x & K`: test x, K), not past a call (its operands would cross it).
///
/// RIR is not SSA: a compare's operands must hold at the reader the values they had at the compare.
/// In one block nothing between the two writes them; across blocks each has one definition, which
/// runs before the compare on every path (then no path from the compare to the reader passes it).
/// `sel_ok`: the backend's select takes that compare for that data class. RELAX_OPT=-cmpread.
pub fn compares_into_readers(options: &relax_session::Options, f: &Func, sel_ok: fn(&Cmp, Cls) -> bool) -> Option<Func> {
    let mut cur = std::borrow::Cow::Borrowed(f);
    compares_into_readers_cow(options, &mut cur, sel_ok);
    match cur {
        std::borrow::Cow::Owned(g) => Some(g),
        std::borrow::Cow::Borrowed(_) => None,
    }
}

pub(crate) fn compares_into_readers_cow(options: &relax_session::Options, cur: &mut std::borrow::Cow<'_, Func>, sel_ok: fn(&Cmp, Cls) -> bool) {
    let f = &**cur;
    if crate::stats::opt_off(options, "-cmpread") || !f.blocks.iter().any(|b| b.may_have(op::SEL) || matches!(b.term, Term::Branch(..))) {
        return;
    }
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    let mut ndef = vec![0u32; nv];
    let mut def_at = vec![(u32::MAX, 0usize); nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            for_defs(&f.ops, i, |d| {
                ndef[d.0 as usize] += 1;
                def_at[d.0 as usize] = (bi as u32, k);
            });
        }
    }
    let reach = reachable(f);
    // A compare and its reader usually share a block. Only a cross-block
    // definition needs the dominator tree.
    let dom = std::cell::OnceCell::new();
    let before = |d: (u32, usize), at: (u32, usize)| {
        if d.0 == at.0 { d.1 < at.1 } else { dom.get_or_init(|| crate::dom::Dom::new(f)).before(d, at) }
    };
    // where the value of v read at `at` was written: the last write before it in its block, else
    // its one definition when that runs before `at` on every path
    let def_of = |v: VReg, at: (u32, usize)| -> Option<(u32, usize)> {
        if ndef[v.0 as usize] == 1 {
            let d = def_at[v.0 as usize];
            return (d.0 != u32::MAX && before(d, at)).then_some(d);
        }
        let insts = f.blocks.insts(at.0 as usize);
        for j in (0..at.1.min(insts.len())).rev() {
            let mut w = false;
            for_defs(&f.ops, &insts[j], |d| w |= d == v);
            if w {
                return Some((at.0, j));
            }
        }
        None
    };
    // the compare whose result v (written at d) holds, and where it is made: through copies and `^ 1`
    // (the values on the way: `chain`)
    let source = |v: VReg, d: (u32, usize), chain: &mut Vec<VReg>| -> Option<(Cmp, (u32, usize))> {
        let (mut v, mut d, mut neg) = (v, d, false);
        loop {
            chain.push(v);
            let i = &f.blocks.insts(d.0 as usize)[d.1];
            if let Some((_, c)) = Cmp::of(i) {
                return if neg { c.not().map(|c| (c, d)) } else { Some((c, d)) };
            }
            let s = match *i {
                Inst::IBinI(IOp::Xor, _, r, s, 1) if r == v && s != v => {
                    neg = !neg;
                    s
                }
                Inst::Mov(r, s) if r == v && s != v => s,
                _ => return None,
            };
            d = def_of(s, d)?;
            v = s;
        }
    };
    // per vreg: its last write in the block being walked (stamped with the block)
    let mut last = vec![(u32::MAX, 0usize); nv];
    // the compare a reader at (bi, at) of c takes, with its operands holding their values there
    let read = |last: &[(u32, usize)], c: VReg, bi: u32, at: usize, chain: &mut Vec<VReg>| -> Option<Cmp> {
        let d = match last[c.0 as usize] {
            (b, j) if b == bi => (bi, j),
            _ => {
                let d = def_at[c.0 as usize];
                if ndef[c.0 as usize] != 1 || d.0 == u32::MAX || d.0 == bi || !before(d, (bi, at)) {
                    return None;
                }
                d
            }
        };
        let n0 = chain.len();
        let Some((cmp, p)) = source(c, d, chain) else {
            chain.truncate(n0);
            return None;
        };
        let mut ok = true;
        cmp.uses(|o| {
            let od = def_at[o.0 as usize];
            ok &= if p.0 == bi {
                !matches!(last[o.0 as usize], (b, j) if b == bi && j >= p.1)
            } else {
                ndef[o.0 as usize] == 1 && (od.0 == u32::MAX || before(od, p))
            };
        });
        if !ok {
            chain.truncate(n0);
        }
        ok.then_some(cmp)
    };
    // the values the converted readers' conditions came through (their writes may die)
    let mut chain: Vec<VReg> = Vec::new();
    let mut sels: Vec<(usize, usize, Cmp)> = Vec::new();
    let mut terms: Vec<(usize, Term, Option<u64>)> = Vec::new();
    // (their compares: the body's own pool is borrowed until the rewrite)
    let mut cmps = OpPool::default();
    for bi in 0..nb {
        if !reach[bi] {
            continue;
        }
        let b = f.blocks.at(bi);
        if !b.may_have(op::SEL) && !matches!(b.term, Term::Branch(..) | Term::Jump(_)) { continue; }
        for (k, i) in b.insts.iter().enumerate() {
            if let Inst::Sel(d, c, ..) = *i {
                let n0 = chain.len();
                match read(&last, c, bi as u32, k, &mut chain) {
                    Some(cmp) if sel_ok(&cmp, f.cls(d)) => sels.push((bi, k, cmp)),
                    _ => chain.truncate(n0),
                }
            }
            for_defs(&f.ops, i, |d| last[d.0 as usize] = (bi as u32, k));
        }
        let n = b.insts.len();
        match b.term {
            Term::Branch(c, t, e) => {
                if let Some(cmp) = read(&last, c, bi as u32, n, &mut chain) {
                    terms.push((bi, Term::BranchCmp(cmps.new_cmp(cmp), t, e), None));
                }
            }
            // a jump to a block that only branches on a bool written here
            Term::Jump(j) if j != 0 && j as usize != bi => {
                let jb = f.blocks.at(j as usize);
                if let (true, Term::Branch(v, t, e)) = (jb.insts.is_empty(), &jb.term) {
                    let (v, t, e) = (*v, *t, *e);
                    if let (true, (b2, k)) = (t != e, last[v.0 as usize]) {
                        if b2 == bi as u32 {
                            if let Inst::Iconst(_, x) = b.insts[k] {
                                terms.push((bi, Term::Jump(if x != 0 { t } else { e }), Some(jb.term_pos())));
                                chain.push(v);
                            } else if let Some(cmp) = read(&last, v, bi as u32, n, &mut chain) {
                                terms.push((bi, Term::BranchCmp(cmps.new_cmp(cmp), t, e), Some(jb.term_pos())));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if sels.is_empty() && terms.is_empty() {
        return;
    }
    let g = cur.to_mut();
    for (bi, k, cmp) in sels {
        let i = &mut *g.blocks.inst_mut(bi, k);
        let Inst::Sel(d, _, x, y) = *i else { unreachable!() };
        *i = Inst::SelCmp(d, g.ops.new_cmp(cmp), x, y);
    }
    let mut redirected = false;
    for (bi, t, pos) in terms {
        g.blocks[bi].term = g.ops.import_term(&cmps, &t);
        if let Some(p) = pos {
            redirected = true;
            g.blocks.set_term_pos(bi, p);
        }
    }
    // a skipped block nothing enters any more reads bools whose writes go below
    let reach = if redirected {
        let after = reachable(g);
        for bi in 0..nb {
            if reach[bi] && !after[bi] {
                let mut blk = g.blocks.at_mut(bi);
                blk.clear();
                blk.term = Term::Unreachable;
            }
        }
        after
    } else {
        reach
    };
    // the writes of those values that nothing reads any more go, and then those of what they read
    let mut uses = vec![0u32; nv];
    let mut on_chain = vec![false; nv];
    for v in &chain {
        on_chain[v.0 as usize] = true;
    }
    let mut writes: Vec<(u32, (usize, usize))> = Vec::new();
    for (bi, b) in g.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        for (k, i) in b.insts.iter().enumerate() {
            i.for_uses_defs(&g.ops, |u| uses[u.0 as usize] += 1, |d| {
                if on_chain[d.0 as usize] {
                    writes.push((d.0, (bi, k)));
                }
            });
        }
        b.term.for_uses(&g.ops, |u| uses[u.0 as usize] += 1);
    }
    let writes = PosLists::from_entries(writes);
    let pure = |i: &Inst| matches!(i, Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..) | Inst::IBinI(IOp::Xor, _, _, _, 1) | Inst::Mov(..) | Inst::Iconst(..));
    let mut gone = vec![false; nv];
    let mut drop_at: Vec<(usize, usize)> = Vec::new();
    while let Some(v) = chain.pop() {
        let vi = v.0 as usize;
        if gone[vi] || uses[vi] != 0 {
            continue;
        }
        let Some(ws) = writes.get(&v.0) else { continue };
        if !ws.iter().all(|&(bi, k)| pure(&g.blocks.insts(bi)[k])) {
            continue;
        }
        gone[vi] = true;
        for &(bi, k) in ws {
            drop_at.push((bi, k));
            for_uses(&g.ops, &g.blocks.insts(bi)[k], |u| {
                uses[u.0 as usize] -= 1;
                if on_chain[u.0 as usize] {
                    chain.push(u);
                }
            });
        }
    }
    drop_at.sort_unstable();
    for &(bi, k) in drop_at.iter().rev() {
        g.blocks.at_mut(bi).remove(k);
    }
    // a pure operand made only for the branch, earlier in its block, moves next to it
    let mut reads: Vec<VReg> = Vec::new();
    for bi in 0..nb {
        let Term::BranchCmp(cmp, ..) = g.blocks[bi].term else { continue };
        g.ops.cmp(cmp).uses(|o| {
            let blk = g.blocks.at(bi);
            let n = blk.insts.len();
            if uses[o.0 as usize] != 1 {
                return;
            }
            let Some(j) = (0..n).rev().find(|&k| {
                let mut w = false;
                for_defs(&g.ops, &blk.insts[k], |d| w |= d == o);
                w
            }) else {
                return;
            };
            if j + 1 == n || !matches!(blk.insts[j], Inst::IBinI(..) | Inst::IBin(..) | Inst::Conv(Conv::IntToInt(_), ..)) {
                return;
            }
            reads.clear();
            for_uses(&g.ops, &blk.insts[j], |u| reads.push(u));
            let blocked = blk.insts[j + 1..].iter().any(|i| {
                let mut bad = matches!(i, any_call!());
                for_defs(&g.ops, i, |d| bad |= d == o || reads.contains(&d));
                bad
            });
            if blocked {
                return;
            }
            let mut blk = g.blocks.at_mut(bi);
            blk.move_inst(j, n - 1);
        });
    }
}

/// An unsigned `<` / `>` as a 0 / 1 value whose one reader is an add (a carry: `n += (a < b) as
/// usize`, a branchless partition's step), with a select on the same compare between them, moves
/// down to just before that add, where nothing in between writes its operands: the backend then
/// compares once, for the select, and adds that carry flag (x64 `adc d, 0`) with no `setcc` /
/// `movzx` where the flags still hold. Without such a select the move would only keep the operands
/// alive longer (in a large sort's merge code: more spills than the two instructions saved), so
/// the compare stays; next to its add it takes `adc` where it is. Returns the rewritten copy, or
/// None. RELAX_OPT=-adc.
pub fn sink_carries_cow(options: &relax_session::Options, cur: &mut std::borrow::Cow<'_, Func>) {
    let f = &**cur;
    let candidate = |b: BlockRef<'_>| b.may_have(op::CMP) && b.may_have(op::SEL);
    if crate::stats::opt_off(options, "-adc") || !f.blocks.iter().any(|b| candidate(b) && b.insts.iter().any(|i| carry_compare(i).is_some())) {
        return;
    }
    let mut uses = vec![0u32; f.vregs.len()];
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            for_uses(&f.ops, i, |u| uses[u.0 as usize] += 1);
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            uses[u.0 as usize] += 1;
        }
    }
    let nb = f.blocks.len();
    for bi in 0..nb {
        if !candidate(cur.blocks.at(bi)) { continue; }
        // last compares first: moving one leaves the indices before it alone
        let ninst = cur.blocks.insts(bi).len();
        for k in (0..ninst).rev() {
            let insts = cur.blocks.insts(bi);
            let Some((c, x, y)) = carry_compare(&insts[k]) else { continue };
            if uses[c.0 as usize] != 1 {
                continue;
            }
            let Some((_, cmp)) = Cmp::of(&insts[k]) else { continue };
            let mut to = None;
            for m in k + 1..insts.len() {
                if carry_add(&insts[m], c).is_some() {
                    to = Some(m);
                    break;
                }
                let mut stop = false;
                for_uses(&cur.ops, &insts[m], |u| stop |= u == c);
                for_defs(&cur.ops, &insts[m], |d| stop |= d == c || d == x || Some(d) == y);
                if stop {
                    break;
                }
            }
            let Some(m) = to else { continue };
            if m == k + 1 || !insts[k + 1..m].iter().any(|i| matches!(i, Inst::SelCmp(_, other, ..) if cur.ops.cmp(*other) == cmp)) {
                continue;
            }
            let mut blk = cur.to_mut().blocks.at_mut(bi);
            blk.move_inst(k, m - 1);
        }
    }
}

/// A compare whose result is the carry flag of its `cmp`: (result, first operand, second operand
/// if it is a register) of an unsigned `x < y`, `x > y` (its operands swapped) or `x < k`.
pub fn carry_compare(i: &Inst) -> Option<(VReg, VReg, Option<VReg>)> {
    match *i {
        Inst::ICmp(Cond::Lt | Cond::Gt, false, c, x, y) if c != x && c != y => Some((c, x, Some(y))),
        Inst::ICmpI(Cond::Lt, false, c, x, _) if c != x => Some((c, x, None)),
        _ => None,
    }
}

/// `d = x + c` or `d = c + x` on 64 bits or u32, adding the carry `c`: (d, x, its type).
pub fn carry_add(i: &Inst, c: VReg) -> Option<(VReg, VReg, IntTy)> {
    match *i {
        Inst::IBin(IOp::Add, it, d, x, y) if (it.bits == 64 || (it.bits == 32 && !it.signed)) && (x == c) != (y == c) => Some((d, if x == c { y } else { x }, it)),
        _ => None,
    }
}

/// `s = a + b` on 64 bits, then the compare reading its carry (`s <u a` or `s <u b`, either
/// way round), then the add of that carry, at insts[k..k + 3]: the carry's compare result and the
/// compare's operands as `lower < higher`. The add's own carry flag holds that compare.
pub fn carry_chain(insts: &[Inst], k: usize) -> Option<(VReg, VReg, VReg)> {
    let &Inst::IBin(IOp::Add, it, s, a, b) = insts.get(k)? else { return None };
    let (c, low, high) = match *insts.get(k + 1)? {
        Inst::ICmp(Cond::Lt, false, c, x, y) => (c, x, y),
        Inst::ICmp(Cond::Gt, false, c, x, y) => (c, y, x),
        _ => return None,
    };
    if it.bits != 64 || low != s || high == s || !(high == a || high == b) || c == s || c == a || c == b {
        return None;
    }
    let (_, _, add) = carry_add(insts.get(k + 2)?, c)?;
    (add.bits == 64).then_some((c, low, high))
}

/// RELAX_OPT=-lanemov: off. `t = bits(x)` of an f64 read once, by a vector build further down the
/// block (`FromLo64`, a 64-bit splat or lane insert), moves down to just before it where nothing in
/// between writes x: the arm64 back end then moves the lane between the float registers, with no
/// general register in between. Returns the rewritten copy, or None.
pub fn sink_bit_moves_cow(options: &relax_session::Options, cur: &mut std::borrow::Cow<'_, Func>) {
    let f = &**cur;
    let candidate = |i: &Inst| matches!(i, Inst::Conv(Conv::FToBits(true), ..));
    if crate::stats::opt_off(options, "-lanemov") || !f.blocks.insts_with(op::VEC).any(candidate) {
        return;
    }
    let mut uses = vec![0u32; f.vregs.len()];
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            for_uses(&f.ops, i, |u| uses[u.0 as usize] += 1);
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            uses[u.0 as usize] += 1;
        }
    }
    let nb = f.blocks.len();
    for bi in 0..nb {
        if !cur.blocks[bi].may_have(op::VEC) { continue; }
        let mut k = 0;
        loop {
            let b = cur.blocks.at(bi);
            if k >= b.insts.len() {
                break;
            }
            let Inst::Conv(Conv::FToBits(true), t, x) = b.insts[k] else {
                k += 1;
                continue;
            };
            // the one reader further down, nothing before it writing x or t
            let mut to = None;
            for j in k + 1..b.insts.len() {
                if vector_build_reads(&b.insts[j], t) {
                    to = Some(j);
                    break;
                }
                let mut written = false;
                for_defs(&cur.ops, &b.insts[j], |d| written |= d == x || d == t);
                if written {
                    break;
                }
            }
            match to {
                Some(j) if uses[t.0 as usize] == 1 && j > k + 1 => {
                    let mut b = cur.to_mut().blocks.at_mut(bi);
                    b.move_inst(k, j - 1);
                    // (the instruction now at k is looked at next)
                }
                _ => k += 1,
            }
        }
    }
}

/// `i` builds a vector from the 64 bits in t (its low lane, both lanes, or one lane of another).
pub fn vector_build_reads(i: &Inst, t: VReg) -> bool {
    match *i {
        Inst::VX(VX::FromLo64 | VX::Splat(VW::D), _, x, _) => x == t,
        Inst::VX(VX::Insert(VW::D, _), _, v, s) => s == t && v != t,
        _ => false,
    }
}

/// Values whose register is the sign extension of its low bits: per vreg the width over all its
/// definitions and copies (0: unknown): a signed narrow load, a small constant, and a signed
/// narrow cast or arithmetic result that keeps its extension (`low`: passes::low_bits_only, whose
/// results leave the upper bits as they were). A signed cast of such a value to that width or wider
/// is a plain move (`i32 as i64` straight after a signed load or a signed add: no `sxtw`).
/// RELAX_OPT=-signabove: none.
pub fn sign_above(options: &relax_session::Options, f: &Func, low: &[bool]) -> Vec<u8> {
    let nv = f.vregs.len();
    if crate::stats::opt_off(options, "-signabove") {
        return vec![0; nv];
    }
    // (255: no definition seen yet; 0 absorbs; copies take their source's, to a fixed point)
    const NONE: u8 = 255;
    let mut s = vec![NONE; nv];
    for p in &f.params {
        s[p.vreg.0 as usize] = 0;
    }
    let mut copies: Vec<(u32, u32)> = Vec::new();
    let merge = |s: &mut [u8], d: usize, k: u8| {
        s[d] = if s[d] == NONE { k } else if s[d] == 0 || k == 0 { 0 } else { s[d].max(k) };
    };
    for b in &f.blocks {
        for i in b.insts {
            match *i {
                Inst::Mov(d, x) => copies.push((d.0, x.0)),
                Inst::Load(Mem::Int(n, true), d, _, _) | Inst::LoadX(Mem::Int(n, true), d, _, _, _, _) if n < 8 => merge(&mut s, d.0 as usize, 8 * n),
                Inst::Iconst(d, k) => {
                    let bits = if k == k as i8 as i64 { 8 } else if k == k as i16 as i64 { 16 } else if k == k as i32 as i64 { 32 } else { 0 };
                    merge(&mut s, d.0 as usize, bits)
                }
                Inst::IBin(IOp::Add | IOp::Sub | IOp::Mul | IOp::Div | IOp::Rem | IOp::Shl | IOp::Shr, it, d, _, _)
                | Inst::IBinI(IOp::Add | IOp::Sub | IOp::Mul | IOp::Div | IOp::Rem | IOp::Shl | IOp::Shr, it, d, _, _)
                | Inst::INeg(it, d, _)
                | Inst::Conv(Conv::IntToInt(it), d, _) => merge(&mut s, d.0 as usize, if it.signed && it.bits < 64 && !low[d.0 as usize] { it.bits } else { 0 }),
                _ => for_defs(&f.ops, i, |d| merge(&mut s, d.0 as usize, 0)),
            }
        }
    }
    // CSR worklist over copies by source with in-work dedup (linear instead of O(copies * depth)).
    if !copies.is_empty() {
        let mut off = vec![0u32; nv + 1];
        for &(_, x) in &copies {
            off[x as usize + 1] += 1;
        }
        for i in 0..nv {
            off[i + 1] += off[i];
        }
        let mut fill = off.clone();
        let mut to = vec![0u32; copies.len()];
        for &(d, x) in &copies {
            to[fill[x as usize] as usize] = d;
            fill[x as usize] += 1;
        }
        let mut in_work = vec![false; nv];
        let mut work: Vec<u32> = Vec::new();
        for &(_, x) in &copies {
            let xi = x as usize;
            if s[xi] != NONE && !in_work[xi] {
                in_work[xi] = true;
                work.push(x);
            }
        }
        while let Some(x) = work.pop() {
            let xi = x as usize;
            in_work[xi] = false;
            let k = s[xi];
            if k == NONE {
                continue;
            }
            for &d in &to[off[xi] as usize..off[xi + 1] as usize] {
                let di = d as usize;
                let was = s[di];
                merge(&mut s, di, k);
                if s[di] != was && !in_work[di] {
                    in_work[di] = true;
                    work.push(d);
                }
            }
        }
    }
    for k in s.iter_mut() {
        if *k == NONE {
            *k = 0;
        }
    }
    s
}

/// Overflow checks branch on the op's own overflow flag (`Cmp::O`: x64 `add; jo`, arm64 `cmn;
/// b.vs`). `lower` makes rustc's checked signed arithmetic with plain RIR ops, which reach here as
/// branches on `(a ^ d) & (b ^ d) < 0` for `d = a + b`, `(a ^ d) & (a ^ b) < 0` for `d = a - b`,
/// the 64-bit product's high word against its low word's sign (`mulhi(a, b) != (a * b) >> 63`)
/// and the 32-bit product against the 64-bit one; 4 to 6 instructions and a test each, a quarter
/// of the instructions in a large app's hottest loop where native has the op's `jo`. A branch on one of
/// these, its pieces all in the branch's block and the op's operands written by nothing from the
/// op on, reads `O(op, ty, a, b)`, the op made again on the flags (at 32 or 64 bits); the pieces
/// left without readers go. `mul`: the back end makes a multiply's overflow flag (x64 `imul`).
/// RELAX_OPT=-ovfbr.
pub fn overflows_into_branches(options: &relax_session::Options, f: &Func, mul: bool) -> Option<Func> {
    let mut cur = std::borrow::Cow::Borrowed(f);
    overflows_into_branches_cow(options, &mut cur, mul);
    match cur {
        std::borrow::Cow::Owned(g) => Some(g),
        std::borrow::Cow::Borrowed(_) => None,
    }
}

pub(crate) fn overflows_into_branches_cow(options: &relax_session::Options, cur: &mut std::borrow::Cow<'_, Func>, mul: bool) {
    let f = &**cur;
    if crate::stats::opt_off(options, "-ovfbr") {
        return;
    }
    let found: Vec<(usize, Cmp)> = f
        .blocks
        .iter()
        .enumerate()
        .filter_map(|(bi, b)| match b.term {
            Term::BranchCmp(c, ..) => overflow_check(&f.ops, b.insts, f.ops.cmp(c), mul).map(|o| (bi, o)),
            _ => None,
        })
        .collect();
    if found.is_empty() {
        return;
    }
    let g = cur.to_mut();
    for &(bi, o) in &found {
        if let Term::BranchCmp(c, ..) = &mut g.blocks[bi].term {
            *c = g.ops.new_cmp(o);
        }
    }
    // the checks' pieces nothing reads any more (an xor, an and, a multiply's high word, a
    // shift, a product), till none is left; count uses once and decrement incrementally.
    let mut uses = vec![0u32; g.vregs.len()];
    let mut tu = Vec::new();
    for b in &g.blocks {
        for i in b.insts {
            for_uses(&g.ops, i, |u| uses[u.0 as usize] += 1);
        }
        term_uses(&g.ops, &b.term, &mut tu);
        for u in &tu {
            uses[u.0 as usize] += 1;
        }
    }
    loop {
        let mut gone = false;
        for &(bi, _) in &found {
            let mut blk = g.blocks.at_mut(bi);
            let mut k = 0;
            while k < blk.insts().len() {
                let unread = match blk.insts()[k] {
                    Inst::IBin(IOp::Xor | IOp::And | IOp::Mul | IOp::MulHi, _, d, _, _) | Inst::IBinI(IOp::Shr, _, d, _, _)
                    | Inst::Conv(Conv::IntToInt(I32), d, _) => uses[d.0 as usize] == 0,
                    _ => false,
                };
                if unread {
                    let removed = blk.remove(k);
                    for_uses(&g.ops, &removed, |u| uses[u.0 as usize] -= 1);
                    gone = true;
                } else {
                    k += 1;
                }
            }
        }
        if !gone {
            break;
        }
    }
}

/// The overflow check a block's branch on `c` is (`overflows_into_branches`), as the `Cmp::O` it
/// reads instead.
fn overflow_check(ops: &OpPool, insts: &[Inst], c: Cmp, mul: bool) -> Option<Cmp> {
    // the last write of v before `at`: where, and what
    let def = |v: VReg, at: usize| -> Option<(usize, Inst)> {
        (0..at).rev().find(|&j| {
            let mut w = false;
            for_defs(ops, &insts[j], |d| w |= d == v);
            w
        })
        .map(|j| (j, insts[j].clone()))
    };
    // a and b hold at the branch what the op at k read: nothing from it on writes them
    let held = |k: usize, a: VReg, b: VReg| {
        !insts[k..].iter().any(|i| {
            let mut w = false;
            for_defs(ops, i, |d| w |= d == a || d == b);
            w
        })
    };
    let same = |x: (VReg, VReg), y: (VReg, VReg)| x == y || x == (y.1, y.0);
    let wide = |t: IntTy| t.signed && (t.bits == 32 || t.bits == 64);
    match c {
        // add / sub: (a ^ d) & (b ^ d) < 0, (a ^ d) & (a ^ b) < 0
        Cmp::K(Cond::Lt, true, s, 0) => {
            let n = insts.len();
            let (ks, Inst::IBin(IOp::And, and_ty, _, p, q)) = def(s, n)? else { return None };
            let (kp, Inst::IBin(IOp::Xor, p_ty, _, p1, p2)) = def(p, ks)? else { return None };
            let (kq, Inst::IBin(IOp::Xor, q_ty, _, q1, q2)) = def(q, ks)? else { return None };
            let check = |x: (VReg, VReg), y: (VReg, VReg), unsigned_result: bool| {
                for d in [x.0, x.1, y.0, y.1] {
                    let Some((kd, Inst::IBin(op @ (IOp::Add | IOp::Sub), t, _, a, b))) = def(d, kp.min(kq)) else { continue };
                    let views = (and_ty, p_ty, q_ty);
                    let exact = if unsigned_result { t == U32 } else { wide(t) && views == (t, t, t) };
                    if !exact || def(d, kp.max(kq)).map(|x| x.0) != Some(kd) || !held(kd, a, b) {
                        continue;
                    }
                    let other = if op == IOp::Add { (b, d) } else { (a, b) };
                    if (same(x, (a, d)) && same(y, other)) || (same(y, (a, d)) && same(x, other)) {
                        return Some(Cmp::O(op, t, a, b));
                    }
                }
                None
            };
            let direct = check((p1, p2), (q1, q2), false);
            if direct.is_some() || (and_ty, p_ty, q_ty) != (I32, I32, I32) {
                return direct;
            }
            // A wrapping u32 operation can supply both a zero-extended value
            // and the flags of its signed i32 view. Each conversion must read
            // the very value still in its source register at the branch.
            let signed = |v, at| {
                let (k, Inst::Conv(Conv::IntToInt(I32), _, x)) = def(v, at)? else { return None };
                held(k, x, x).then_some(x)
            };
            check((signed(p1, kp)?, signed(p2, kp)?), (signed(q1, kq)?, signed(q2, kq)?), true)
        }
        // mul: mulhi(a, b) != (a * b) >> 63 (64 bits), a * b at 64 bits != a * b at 32
        Cmp::R(Cond::Ne, _, x, y) if mul => {
            let n = insts.len();
            let (kx, ix) = def(x, n)?;
            let (ky, iy) = def(y, n)?;
            let pair = [(kx, ix.clone(), ky, iy.clone()), (ky, iy, kx, ix)];
            for (k1, i1, k2, i2) in pair {
                match (i1, i2) {
                    (Inst::IBin(IOp::MulHi, t @ I64, _, a, b), Inst::IBinI(IOp::Shr, I64, _, m, 63)) => {
                        let Some((km, Inst::IBin(IOp::Mul, I64, _, ma, mb))) = def(m, k2) else { continue };
                        if same((ma, mb), (a, b)) && held(k1.min(km), a, b) {
                            return Some(Cmp::O(IOp::Mul, t, a, b));
                        }
                    }
                    (Inst::IBin(IOp::Mul, I64, _, a, b), Inst::IBin(IOp::Mul, t @ I32, _, a2, b2)) => {
                        if same((a, b), (a2, b2)) && held(k1.min(k2), a, b) {
                            return Some(Cmp::O(IOp::Mul, t, a, b));
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        _ => None,
    }
}

/// The blocks whose start reads the running thread's domain base for a function that names domain
/// symbols (`SymClass::Domain`), in block order: per block that names one, that block lifted to the
/// shallowest loop depth on its chain of dominators (the base is the same on every iteration, so
/// it is read outside the loops that hold the uses), minus those another read dominates. Paths that
/// never name a domain symbol never read the base: html_parse's `process_entity` names an entity
/// table only after it has seen a `&`, and a `Result` fn names its error statics only on the
/// error returns (read_pb_varint read the base on its hot 1-byte path, at the uses' common
/// dominator). Empty: the function names no domain symbol.
pub fn domain_base_blocks(f: &Func, sym_class: u64, reach: &[bool]) -> Vec<usize> {
    if sym_class == 0 {
        return Vec::new();
    }
    let uses: Vec<usize> = f
        .blocks
        .iter()
        .enumerate()
        .filter(|(bi, b)| reach[*bi] && b.insts.iter().any(|i| matches!(i, Inst::Addr(_, s) if SymClass::of(sym_class, s.id) == SymClass::Domain)))
        .map(|(bi, _)| bi)
        .collect();
    if uses.is_empty() {
        return Vec::new();
    }
    let idom = crate::dom::idoms(f);
    // the dominator chain of a block, block first, entry last
    let chain = |mut b: usize| {
        let mut c = vec![b];
        while b != 0 {
            b = idom[b] as usize;
            c.push(b);
        }
        c
    };
    let depth = loop_depths(f, reach);
    let mut reads: Vec<usize> = Vec::new();
    let mut chains: Vec<Vec<usize>> = Vec::new();
    for &u in &uses {
        // from the use's block up to the entry: the shallowest loop depth, the latest on a tie
        let c = chain(u);
        let mut best = c[0];
        for &b in &c {
            if depth[b] < depth[best] {
                best = b;
            }
        }
        if !reads.contains(&best) {
            reads.push(best);
            chains.push(chain(best));
        }
    }
    // a read another read dominates (on its dominator chain) is redundant
    let keep: Vec<bool> = (0..reads.len()).map(|k| !(0..reads.len()).any(|j| j != k && chains[k][1..].contains(&reads[j]))).collect();
    let mut out: Vec<usize> = reads.iter().zip(&keep).filter(|x| *x.1).map(|x| *x.0).collect();
    out.sort_unstable();
    out
}

/// `f` on a thread in a program domain, which ends, its thread-locals with it, before the
/// domain's heap does. Only what `f` does in the run phase allocates there (the crate's tests
/// allocate as the loader does, rir/packed.rs).
#[cfg(test)]
pub(crate) fn in_a_domain(f: impl FnOnce() + Send) {
    use relax_base::zone_alloc::{compiler_arena_enabled, domain};
    assert!(compiler_arena_enabled(), "the run phase routes");
    domain::symbol(b"relax_alloc"); // binds the allocator's fast thread-local, as the loader does
    // SAFETY: no program allocator and no statics: nothing is asked of the caller.
    let heap = unsafe { domain::DomainHeap::new(None, (0, 0)) }.unwrap();
    let raw = domain::raw(&*heap) as usize;
    std::thread::scope(|s| s.spawn(move || {
        // SAFETY: the heap outlives this thread, which is joined below.
        unsafe { domain::restore(raw as *const ()) };
        f();
        unsafe { domain::restore(std::ptr::null()) };
    }).join().unwrap());
}

/// Whether this process counts its heap (RELAX_MEM_REPORT, read once at its first allocation). If
/// not, runs the calling test, `name` in `module`, in a child that does.
#[cfg(all(test, any(target_arch = "aarch64", feature = "cross-backends")))]
pub(crate) fn with_heap_accounting(module: &str, name: &str) -> bool {
    const REPORT: &str = "RELAX_MEM_REPORT";
    if std::env::var_os(REPORT).is_some_and(|v| v == "1") {
        assert!(relax_base::memstat::enabled());
        return true;
    }
    let test = format!("{}::{name}", module.split_once("::").unwrap().1);
    let out = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", &test, "--nocapture"]).env(REPORT, "1").output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("1 passed"), "{test}: {text}{}", String::from_utf8_lossy(&out.stderr));
    false
}

/// Functions for the scratch-reuse tests (RaScratch, the emitters' EmitScratch): a small one
/// with a call in a loop, zero constants, an f32 load, narrow arithmetic, a cast and a float min;
/// and a big one (many values live across many calls) whose buffers outgrow the small one's.
#[cfg(test)]
pub(crate) fn scratch_test_funcs() -> (Func, Func) {
    fn fill(f: &mut Func, b: u32, insts: Vec<Inst>, term: Term) {
        let mut blk = f.blocks.at_mut(b as usize);
        blk.set_term_pos(insts.len() as u64 + 1);
        blk.set_insts(insts, 0);
        blk.set_all_pos(1..=blk.insts().len() as u64);
        blk.term = term;
    }
    let mut a = Func::new("scratch_a".into(), 0);
    let (p, x, y) = (a.vreg(Cls::I), a.vreg(Cls::I), a.vreg(Cls::F64));
    a.set_params([p, x, y]);
    a.push_ret(Cls::I);
    let (entry, head, body, exit) = (a.block(), a.block(), a.block(), a.block());
    let (z, fz, l, n, w, i) = (a.vreg(Cls::I), a.vreg(Cls::F64), a.vreg(Cls::F32), a.vreg(Cls::I), a.vreg(Cls::I), a.vreg(Cls::I));
    let (c, r, sum, i2, fy, t, wc, fm) = (a.vreg(Cls::I), a.vreg(Cls::I), a.vreg(Cls::I), a.vreg(Cls::I), a.vreg(Cls::F64), a.vreg(Cls::I), a.vreg(Cls::I), a.vreg(Cls::F64));
    fill(&mut a, entry, vec![
        Inst::Iconst(z, 0),
        Inst::Fconst(fz, 0, true),
        Inst::Load(Mem::F32, l, p, 8),
        Inst::IBinI(IOp::Add, U32, n, x, 3),
        Inst::IBin(IOp::Add, U32, w, n, x),
        Inst::Iconst(i, 0),
        Inst::Store(Mem::Int(8, false), p, 0, z),
    ], Term::Jump(head));
    fill(&mut a, head, vec![Inst::ICmpI(Cond::Lt, true, c, i, 10)], Term::Branch(c, body, exit));
    let call = a.ops.call(Callee::Host(Sym::new(1)), [x], [r]);
    fill(&mut a, body, vec![
        call,
        Inst::IBin(IOp::Add, I64, sum, r, w),
        Inst::Store(Mem::Int(8, false), p, 16, sum),
        Inst::IBinI(IOp::Add, I64, i2, i, 1),
        Inst::Mov(i, i2),
    ], Term::Jump(head));
    fill(&mut a, exit, vec![
        Inst::FBin(FOp::Add, true, fy, y, fz),
        Inst::Conv(Conv::IntToInt(I64), wc, w),
        Inst::IBin(IOp::Add, I64, t, wc, n),
        Inst::Store(Mem::F64, p, 24, fy),
        Inst::Store(Mem::F32, p, 32, l),
        Inst::FBin(FOp::Min, true, fm, fy, y),
        Inst::Store(Mem::F64, p, 40, fm),
    ], Term::Ret1(t));

    let mut b = Func::new("scratch_b".into(), 0);
    let (q, u) = (b.vreg(Cls::I), b.vreg(Cls::F64));
    b.set_params([q, u]);
    b.push_ret(Cls::I);
    const BLOCKS: u32 = 64;
    let blocks: Vec<u32> = (0..=BLOCKS).map(|_| b.block()).collect();
    let (mut vals, mut prev, mut fprev) = (Vec::new(), q, u);
    for k in 0..BLOCKS as usize {
        let (v1, v2, r, fv) = (b.vreg(Cls::I), b.vreg(Cls::I), b.vreg(Cls::I), b.vreg(Cls::F64));
        let call1 = b.ops.call(Callee::Host(Sym::new(2)), [v2], [r]);
        fill(&mut b, blocks[k], vec![
            Inst::IBinI(IOp::Add, I64, v1, prev, k as i64 + 1),
            Inst::IBin(IOp::Mul, I64, v2, v1, q),
            call1,
            Inst::FBin(FOp::Mul, true, fv, u, fprev),
        ], Term::Jump(blocks[k + 1]));
        vals.extend([v1, v2, r]);
        prev = r;
        fprev = fv;
    }
    let mut insts = Vec::new();
    let mut acc = vals[0];
    for &v in &vals[1..] {
        let d = b.vreg(Cls::I);
        insts.push(Inst::IBin(IOp::Add, I64, d, acc, v));
        acc = d;
    }
    let fi = b.vreg(Cls::I);
    insts.push(Inst::Conv(Conv::FToInt(true, I64), fi, fprev));
    let out = b.vreg(Cls::I);
    insts.push(Inst::IBin(IOp::Add, I64, out, acc, fi));
    fill(&mut b, blocks[BLOCKS as usize], insts, Term::Ret1(out));
    a.verify().unwrap();
    b.verify().unwrap();
    (a, b)
}

#[cfg(all(test, any(target_arch = "aarch64", target_arch = "x86_64")))]
#[path = "tests/regalloc_spills.rs"]
mod regalloc_spills;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_moves_skip_identities_and_keep_cycle_order() {
        use MLoc::*;
        assert!(seq_moves(&[(R(1), R(1))], 9, 8).is_empty());
        assert_eq!(seq_moves(&[(R(1), R(1)), (F(0), M(4)), (F(1), F(1))], 9, 8), [(F(0), M(4))]);
        let moves = [(R(1), R(2)), (R(3), K(4)), (M(8), R(1)), (R(2), R(1))];
        assert_eq!(seq_moves(&moves, 9, 8), [(M(8), R(1)), (R(9), R(1)), (R(1), R(2)), (R(2), R(9)), (R(3), K(4))]);
    }

    #[test]
    fn compare_through_a_copy_and_an_empty_branch() {
        let mut f = Func::new("cmp_copy".into(), 0);
        let [x, c, take, copy] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x]);
        for _ in 0..5 { f.block(); }
        f.blocks.at_mut(0).set_insts(vec![Inst::ICmpI(Cond::Eq, false, c, x, 7), Inst::Iconst(take, 1)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].term = Term::Branch(take, 2, 3);
        f.blocks.at_mut(2).push(Inst::Mov(copy, c), 0);
        f.blocks[2].term = Term::Branch(copy, 3, 4);
        f.blocks[3].term = Term::Ret0;
        f.blocks[4].term = Term::Ret0;
        let g = compares_into_readers(&Default::default(), &f, |_, _| true).unwrap();
        assert!(matches!(g.blocks[0].term, Term::Jump(2)));
        assert!(matches!(g.blocks[1].term, Term::Unreachable));
        let Term::BranchCmp(cmp, 3, 4) = g.blocks[2].term else { panic!("missing compare") };
        assert_eq!(g.ops.cmp(cmp), Cmp::K(Cond::Eq, false, x, 7));
        assert!(g.blocks.all_insts().next().is_none());
    }

    #[test]
    fn signed_overflow_of_zero_extended_word_result() {
        let [a, b, sa, sb, r, sr, p, q, flag] = std::array::from_fn(|i| VReg(i as u32));
        let c = Cmp::K(Cond::Lt, true, flag, 0);
        for op in [IOp::Add, IOp::Sub] {
            let other = if op == IOp::Add { (sb, sr) } else { (sa, sb) };
            let raw = if op == IOp::Add { (b, r) } else { (a, b) };
            for ty in [I32, I64] {
                let mixed = [
                    Inst::IBin(op, I64, r, a, b),
                    Inst::IBin(IOp::Xor, ty, p, a, r),
                    Inst::IBin(IOp::Xor, ty, q, raw.0, raw.1),
                    Inst::IBin(IOp::And, ty, flag, p, q),
                ];
                assert_eq!(overflow_check(&OpPool::default(), &mixed, c, false), (ty == I64).then_some(Cmp::O(op, I64, a, b)));
            }
            let ops = vec![
                Inst::Conv(Conv::IntToInt(I32), sa, a),
                Inst::Conv(Conv::IntToInt(I32), sb, b),
                Inst::IBin(op, U32, r, a, b),
                Inst::Conv(Conv::IntToInt(I32), sr, r),
                Inst::IBin(IOp::Xor, I32, p, other.1, other.0),
                Inst::IBin(IOp::Xor, I32, q, sr, sa),
                Inst::IBin(IOp::And, I32, flag, q, p),
            ];
            assert_eq!(overflow_check(&OpPool::default(), &ops, c, false), Some(Cmp::O(op, U32, a, b)));
            for (at, v) in [(1, a), (3, b), (4, r), (5, sa)] {
                let mut changed = ops.clone();
                changed.insert(at, Inst::Iconst(v, 1));
                assert_eq!(overflow_check(&OpPool::default(), &changed, c, false), None);
            }
            let mut changed = ops.clone();
            changed[3] = Inst::Conv(Conv::IntToInt(U32), sr, r);
            assert_eq!(overflow_check(&OpPool::default(), &changed, c, false), None);
            let mut f = Func::new("word".into(), 0);
            f.vregs.resize(9, Cls::I.into());
            f.set_params([a, b]);
            f.push_ret(Cls::I);
            for _ in 0..3 { f.block(); }
            f.blocks.at_mut(0).set_insts(ops, 0);
            f.blocks[0].term = Term::BranchCmp(f.ops.new_cmp(c), 1, 2);
            f.blocks[1].term = Term::Ret1(sa);
            f.blocks[2].term = Term::Ret1(r);
            let g = overflows_into_branches(&Default::default(), &f, false).unwrap();
            assert!(matches!(g.blocks.insts(0), [Inst::Conv(_, _, _), Inst::IBin(_, U32, _, _, _)]));
            assert!(matches!(g.blocks[0].term, Term::BranchCmp(c, 1, 2) if g.ops.cmp(c) == Cmp::O(op, U32, a, b)));
            #[cfg(all(any(unix, windows), any(target_arch = "aarch64", target_arch = "x86_64")))]
            {
                #[cfg(target_arch = "aarch64")]
                use crate::arm64 as native;
                #[cfg(target_arch = "x86_64")]
                use crate::x64 as native;
                #[cfg(target_arch = "aarch64")]
                type Entry = unsafe extern "C" fn(u64, u64) -> u64;
                #[cfg(target_arch = "x86_64")]
                type Entry = unsafe extern "sysv64" fn(u64, u64) -> u64;
                f.verify().unwrap();
                let options = relax_session::Options { opt: vec!["+checkra".into()], ..Default::default() };
                let body = native::compile(&options, &f, &native::Env::standalone(true)).unwrap();
                let code = crate::exec::Code::new(&body.code).unwrap();
                // SAFETY: this leaf takes two words and returns one while the mapping is alive.
                let run: Entry = unsafe { std::mem::transmute(code.ptr()) };
                let words = [i32::MIN, -1, 0, 1, i32::MAX];
                for a in words {
                    for b in words {
                        let (r, overflow) = if op == IOp::Add { a.overflowing_add(b) } else { a.overflowing_sub(b) };
                        let expected = if overflow { a as u64 } else { u64::from(r as u32) };
                        // SAFETY: same leaf and ABI as above.
                        assert_eq!(unsafe { run(u64::from(a as u32), u64::from(b as u32)) }, expected, "{a} {op:?} {b}");
                    }
                }
            }
        }
    }

    /// RaScratch: an allocation is the same whatever the thread's kept buffers held before (a
    /// small function after a big one, for the baseline and the thorough allocator, with the
    /// host target's registers), and the buffers are kept between functions.
    #[test]
    fn ra_scratch_reuse_is_bit_identical() {
        fn same(x: &Alloc, y: &Alloc) -> Result<(), &'static str> {
            let checks = [
                (x.loc == y.loc, "loc"),
                (x.used_callee_int == y.used_callee_int && x.used_callee_flt == y.used_callee_flt, "callee-saved registers"),
                (x.spill_bytes == y.spill_bytes, "spill bytes"),
                (x.block_start == y.block_start && x.block_end == y.block_end, "block positions"),
                (x.saves == y.saves, "saves"),
                (x.start == y.start && x.end == y.end && x.uses == y.uses, "hulls and uses"),
                (x.remat == y.remat, "remat"),
                (x.windows == y.windows && x.chained == y.chained, "windows"),
                (x.copy_reg == y.copy_reg, "live copies"),
                (x.save_skip == y.save_skip && x.restore_skip == y.restore_skip && x.store_skip == y.store_skip, "skips"),
                (x.exit_stores == y.exit_stores && x.entry_saves == y.entry_saves, "exit stores / entry saves"),
                (allocation_signature(x) == allocation_signature(y), "alloc_sig"),
            ];
            checks.iter().find(|c| !c.0).map_or(Ok(()), |c| Err(c.1))
        }
        let options = relax_session::Options::default();
        let (a, big) = scratch_test_funcs();
        let (mut a_base, mut big_base) = (a.clone(), big.clone());
        a_base.set_baseline(true);
        big_base.set_baseline(true);
        #[cfg(target_arch = "aarch64")]
        let host = ("arm64", crate::arm64::reg_config());
        #[cfg(not(target_arch = "aarch64"))]
        let host = ("x64", crate::x64::reg_config(&options));
        for (target, cfg) in [host] {
            let run = |f: &Func, thorough: bool| allocate_split(&options, f, &cfg, thorough, None).1;
            for (path, small, large, thorough) in [("thorough", &a, &big, true), ("baseline", &a_base, &big_base, false)] {
                // a fresh thread: nothing kept yet
                let fresh = std::thread::scope(|sc| sc.spawn(|| run(small, thorough)).join().unwrap());
                let first = run(small, thorough);
                let large_al = run(large, thorough);
                assert!(large_al.loc.iter().any(|l| matches!(l, Loc::Stack(_))) && !large_al.saves.is_empty(), "{target} {path}: the big function spills and saves around its calls");
                let again = run(small, thorough);
                for (what, al) in [("first", &first), ("after the big function", &again)] {
                    if let Err(field) = same(&fresh, al) {
                        panic!("{target} {path}: the small function's allocation {what} differs from a fresh thread's in {field}");
                    }
                }
            }
        }
        let kept = RA_SCRATCH.with(|c| {
            let s = c.take();
            let caps = (s.reach.capacity(), s.ops.capacity(), s.hint.capacity());
            c.set(s);
            caps
        });
        assert!(kept.0 > 0 && kept.1 > 0 && kept.2 > 0, "the thread keeps its buffers between functions: {kept:?}");
    }

    #[test]
    fn has_dfs_back_edge_matches_loop_depths() {
        let branch = |a, b| Term::Branch(VReg(0), a, b);
        let ret = || Term::Ret0;
        for (name, expected, terms) in [
            ("diamond", vec![0, 0, 0, 0], vec![branch(1, 2), Term::Jump(3), Term::Jump(3), ret()]),
            ("backward DAG edge", vec![0, 0, 0], vec![Term::Jump(2), ret(), Term::Jump(1)]),
            ("self loop", vec![1], vec![Term::Jump(0)]),
            ("two entries", vec![0, 1, 1], vec![branch(1, 2), Term::Jump(2), Term::Jump(1)]),
            ("unreachable cycle", vec![0, 0, 0], vec![ret(), Term::Jump(2), Term::Jump(1)]),
            ("nested loops", vec![0, 1, 2, 1, 0], vec![Term::Jump(1), branch(2, 4), branch(2, 3), Term::Jump(1), ret()]),
            ("two latches", vec![0, 1, 1, 1, 0], vec![Term::Jump(1), branch(2, 3), branch(1, 4), Term::Jump(1), ret()]),
            ("unreachable block into a loop", vec![0, 1, 0, 0], vec![Term::Jump(1), branch(1, 2), ret(), Term::Jump(1)]),
        ] {
            let mut f = Func::new(name.into(), 0);
            let cond = f.vreg(Cls::I);
            f.params.push(cond.into());
            for term in terms {
                let b = f.block() as usize;
                f.blocks[b].term = term;
            }
            let reach = reachable(&f);
            let mut swept = vec![false; f.blocks.len()];
            swept[0] = true;
            for _ in 0..f.blocks.len() {
                for b in 0..f.blocks.len() {
                    if swept[b] { f.blocks[b].term.succs(&f.ops).for_each(|t| swept[t as usize] = true); }
                }
            }
            assert_eq!(reach, swept, "{name}");
            let found = has_dfs_back_edge(&f, &reach);
            let preds = preds_of(&f, &reach);
            assert_eq!(crate::dom::idoms_with_preds(&f, Some(&preds)), crate::dom::idoms(&f), "{name}");
            assert_eq!(loop_depths_with_preds(&f, &reach, Some(&preds)), expected, "{name}");
            assert_eq!(loop_depths(&f, &reach), expected, "{name}");
            assert_eq!(found, expected.iter().any(|&d| d != 0), "{name}: loop depths");
            let mut headers = vec![false; f.blocks.len()];
            for (h, _) in loop_walk(&f, None).1 { headers[h as usize] = true; }
            assert_eq!(headers, crate::passes::loop_headers(&f, &expected), "{name}: loop headers");
        }
    }

    #[test]
    fn licm_hoists_addr_and_pool_fconst_and_regalloc_keeps_in_reg() {
        let options = relax_session::Options { opt: vec!["+checkra".into()], ..Default::default() };
        #[cfg(target_arch = "aarch64")]
        let mut cfg = crate::arm64::reg_config();
        #[cfg(not(target_arch = "aarch64"))]
        let mut cfg = crate::x64::reg_config(&options);
        let mut f = Func::new("loop_constants".into(), 0);
        let (pre, header, end) = (f.block(), f.block(), f.block());
        let again = f.vreg(Cls::I);
        let addr = f.vreg(Cls::I);
        let scale = f.vreg(Cls::F32);
        let x = f.vreg(Cls::F32);
        f.set_params([again, x]);
        let pool = 0.9f32.to_bits() as u64;
        f.blocks[pre as usize].term = Term::Jump(header);
        let mut b = f.blocks.at_mut(header as usize);
        b.replace(&vec![Inst::Addr(addr, Sym::new(0)), Inst::Fconst(scale, pool, false),
                       Inst::FBin(FOp::Mul, false, x, x, scale), Inst::Store(Mem::F32, addr, 0, x)], &vec![1, 1, 2, 2]);
        b.set_term_pos(2);
        b.term = Term::Branch(again, header, end);
        f.blocks[end as usize].term = Term::Ret0;
        assert!(crate::passes::licm(&options, &mut f));
        assert_eq!(f.blocks.insts(pre as usize).len(), 2);
        f.verify().unwrap();
        let alloc = allocate(&options, &f, &cfg);
        assert!(matches!(alloc.loc[addr.0 as usize], Loc::Reg(_)));
        assert!(matches!(alloc.loc[scale.0 as usize], Loc::Flt(_)));
        #[cfg(target_arch = "aarch64")]
        {
            let code = crate::arm64::compile(&options, &f, &crate::arm64::Env::standalone(true)).unwrap();
            let mut loop_words = 0;
            for (pc, word) in code.code[..code.text_len as usize].chunks_exact(4).enumerate() {
                let idx = code.pc_map.partition_point(|&(offset, _)| offset as usize <= pc * 4);
                if idx != 0 && code.pc_map[idx - 1].1 == 2 {
                    loop_words += 1;
                    let insn = u32::from_le_bytes(word.try_into().unwrap());
                    assert_ne!(insn & 0x3b00_0000, 0x1800_0000, "literal load in loop at {pc}");
                }
            }
            assert!(loop_words > 0);
        }

        // Exercise the A64 remat policy on either build host, including a use only
        // in a terminator. Cheap float constants and same-depth uses still remat.
        cfg.fconst_remat = true;
        let zero = f.vreg(Cls::F32);
        let imm = f.vreg(Cls::F64);
        let flag = f.vreg(Cls::I);
        let local = f.vreg(Cls::F32);
        let dead_use = f.vreg(Cls::I);
        let mut pre = f.blocks.at_mut(pre as usize);
        pre.extend([Inst::Fconst(zero, 0, false), Inst::Fconst(imm, 1.0f64.to_bits(), true),
            Inst::Addr(flag, Sym::new(1)), Inst::Addr(dead_use, Sym::new(2))], 1);
        let mut b = f.blocks.at_mut(header as usize);
        b.extend([Inst::Fconst(local, pool, false), Inst::Store(Mem::F32, addr, 0, local),
            Inst::Store(Mem::F32, addr, 0, zero), Inst::Store(Mem::F64, addr, 0, imm)], 2);
        b.term = Term::Branch(flag, header, end);
        let dead = f.block() as usize;
        f.blocks[dead].term = Term::Branch(dead_use, dead as u32, end);
        let reach = reachable(&f);
        let (remat, _) = remat_values(&options, &f, &reach, &loop_depths(&f, &reach), &cfg);
        for v in [addr, scale, flag] { assert_eq!(remat[v.0 as usize], Remat::No); }
        assert_eq!(remat[local.0 as usize], Remat::FConst(pool, false));
        assert_eq!(remat[zero.0 as usize], Remat::FConst(0, false));
        assert_eq!(remat[imm.0 as usize], Remat::FConst(1.0f64.to_bits(), true));
        assert_eq!(remat[dead_use.0 as usize], Remat::Addr(Sym::new(2)));
    }

    #[test]
    fn baseline_spill_heap_valid_and_compact() {
        let mut options = relax_session::Options::default();
        options.opt.push("+checkra".into());
        #[cfg(target_arch = "aarch64")]
        let mut cfg = crate::arm64::reg_config();
        #[cfg(not(target_arch = "aarch64"))]
        let mut cfg = crate::x64::reg_config(&options);
        // Keep one spare register in each bank. Both are clobbered in the middle of each wave.
        cfg.int_caller = vec![1];
        cfg.flt_caller = vec![1];
        cfg.int_callee.clear();
        cfg.flt_callee.clear();
        cfg.clobbers = Some(|_, _, i| if matches!(i, Inst::Fence(..)) { 1 << 1 | 1 << 33 } else { 0 });

        let mut f = Func::new("spill_waves".into(), 0);
        f.set_baseline(true);
        let base = f.vreg(Cls::I);
        f.params.push(base.into());
        let b = f.block() as usize;
        let mut waves = Vec::new();
        for _ in 0..2 {
            let mut wave = Vec::new();
            for i in 0..200 {
                let cls = [Cls::I, Cls::V128, Cls::V256, Cls::V512][i % 4];
                let v = f.vreg(cls);
                wave.push(v);
                let offset = i as i32 * 32;
                f.blocks.at_mut(b).push(if cls.is_vec() { Inst::VLoad(v, base, offset) } else { Inst::Load(Mem::Int(8, false), v, base, offset) }, 0);
            }
            f.blocks.at_mut(b).push(Inst::Fence(AtomOrd::SeqCst, false), 0);
            for (i, &v) in wave.iter().enumerate().rev() {
                let offset = i as i32 * 32;
                let store = if f.cls(v).is_vec() { Inst::VStore(base, offset, v) } else { Inst::Store(Mem::Int(8, false), base, offset, v) };
                f.blocks.at_mut(b).push(store, 0);
            }
            waves.push(wave);
        }
        f.blocks[b].term = Term::Ret0;
        f.verify().unwrap();
        let al = allocate_baseline(&options, &f, &cfg, false);
        check_or_fail(&options, &f, &cfg, &al, false).unwrap();
        for wave in waves {
            let mut spans = Vec::new();
            for v in wave {
                let Loc::Stack(offset) = al.loc[v.0 as usize] else { panic!("v{} crosses the clobber", v.0) };
                let bytes = f.cls(v).spill_bytes() as i32;
                // (a 512-bit slot sits on 64 bytes of the spill area)
                assert_eq!(offset % if bytes == 64 { 64 } else { bytes.min(16) }, 0, "alignment of v{}", v.0);
                spans.push((offset - bytes, offset));
            }
            spans.sort_unstable();
            assert!(spans.windows(2).all(|p| p[0].1 <= p[1].0), "overlapping live spills");
        }
        // The former first-fit packer applied to exactly the same live intervals.
        let mut spills: Vec<_> = (0..al.loc.len()).filter(|&v| matches!(al.loc[v], Loc::Stack(_))).collect();
        spills.sort_unstable_by_key(|&v| (al.start[v], v));
        let mut slots: Vec<(u32, u32)> = Vec::new();
        let mut bytes = 0;
        for v in spills {
            let cls = f.vregs[v].cls();
            if let Some(slot) = slots.iter_mut().find(|(size, last)| *size == cls.spill_bytes() && *last < al.start[v]) {
                slot.1 = al.end[v];
            } else {
                bytes = grow_spill(bytes, cls);
                slots.push((cls.spill_bytes(), al.end[v]));
            }
        }
        assert!(al.spill_bytes <= bytes, "heap packed {} bytes, first-fit {bytes}", al.spill_bytes);
    }
}

#[cfg(test)]
mod dead_store_tests {
    use super::*;

    /// Whether v1's store home is dropped in `v1 = load [base]; insts...; store [base + 8], v4;
    /// ret v4` (v1 = vreg 2, v2 = 3, v3 = 4, v4 = 5) with v1 and v2 spilled and a def window over
    /// v1's definition and its read by the next instruction, under the backend's RegConfig::defers.
    fn skipped(body: &dyn Fn(VReg, VReg, [VReg; 4]) -> Vec<Inst>, defers: fn(&OpPool, BlockRef<'_>, usize, &[u32]) -> bool) -> bool {
        let mut f = Func::new("dead_store".into(), 0);
        let (x, base) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([x, base]);
        f.set_rets([Cls::I]);
        let b = f.block();
        let vs = [f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I)];
        let mut insts = vec![Inst::Load(Mem::Int(8, false), vs[0], base, 0)];
        insts.extend(body(x, base, vs));
        insts.push(Inst::Store(Mem::Int(8, false), base, 8, vs[3]));
        for i in insts {
            f.blocks.at_mut(b as usize).push(i, 0);
        }
        f.blocks[b as usize].term = Term::Ret1(vs[3]);
        f.verify().unwrap();
        let reach = reachable(&f);
        let tab = OpTab::new(&f, &reach);
        let mut uses = vec![0u32; f.vregs.len()];
        for k in 0..=f.blocks.insts(0).len() {
            for &u in tab.uses(k) {
                uses[u as usize] += 1;
            }
        }
        let n = f.blocks.insts(0).len() as u32;
        let (block_start, block_end) = (vec![0u32], vec![2 * (n + 1)]);
        let mut loc = vec![Loc::Reg(1); f.vregs.len()];
        loc[vs[0].0 as usize] = Loc::Stack(8);
        loc[vs[1].0 as usize] = Loc::Stack(16);
        // v1: defined at position 2 (instruction 0), read at 3 (instruction 1)
        let def_wins = [(vs[0].0, 2, 3, 9u8)];
        let mut preds_cache = None;
        let (out, _) = dead_spill_stores(&f, &reach, &mut preds_cache, &tab, &block_start, &block_end, &loc, &Default::default(), &[], &[], &def_wins, &uses, defers, None);
        out.contains(&(1, vs[0].0))
    }

    const W: IntTy = IntTy { bits: 64, signed: false };

    /// `v2 = v1 << 3; v3 = x + v2`: arm64 emits the shift with the add (`add v3, x, v1, lsl #3`),
    /// reading v1 at the add's position, past the window -- from the slot: v1's store home must
    /// stay (the arm64 O3 miscompile of powi's `work` / race_pack under more call-crossing spills).
    /// With v2 read twice the shift stands alone and the window serves v1's only read.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn deferred_reads_keep_the_store() {
        let shift = |twice: bool| {
            move |x: VReg, _: VReg, [v1, v2, v3, v4]: [VReg; 4]| {
                vec![Inst::IBinI(IOp::Shl, W, v2, v1, 3), Inst::IBin(IOp::Add, W, v3, x, v2), if twice { Inst::IBin(IOp::Add, W, v4, v3, v2) } else { Inst::Mov(v4, v3) }]
            }
        };
        let a64 = crate::arm64::reg_config().defers;
        assert!(!skipped(&shift(false), a64), "v1 is read from its slot when the shift is emitted with the add");
        assert!(skipped(&shift(true), a64), "a shift read by two instructions stands alone: the window serves v1");
        let word = |x: VReg, _: VReg, [v1, v2, v3, v4]: [VReg; 4]| vec![
            Inst::IBinI(IOp::Shr, W, v2, v1, 32), Inst::IBin(IOp::And, U32, v3, x, v2), Inst::Mov(v4, v3),
        ];
        assert!(!skipped(&word, a64), "the shifted operand reads v1 past its register window");
    }

    /// Only the pairs the emitter fuses defer a read. `v2 = v1 < x; v3 = v2 ? x : base`: x64 emits
    /// the compare with the select (cmp + cmov at the select's position: v1 from the slot, store
    /// kept); arm64 emits it at its own position (cmp + csel chain) inside the window: no store.
    /// `v2 = v1 + x; v3 = v2 ^ x` defers on neither (an add is never folded into the next op).
    #[test]
    fn only_fused_pairs_defer() {
        let sel = |x: VReg, base: VReg, [v1, v2, v3, v4]: [VReg; 4]| vec![Inst::ICmp(Cond::Lt, false, v2, v1, x), Inst::Sel(v3, v2, x, base), Inst::Mov(v4, v3)];
        let add = |x: VReg, _: VReg, [v1, v2, v3, v4]: [VReg; 4]| vec![Inst::IBin(IOp::Add, W, v2, v1, x), Inst::IBin(IOp::Xor, W, v3, v2, x), Inst::Mov(v4, v3)];
        #[cfg(not(target_arch = "aarch64"))]
        {
            let x64 = crate::x64::reg_config(&relax_session::Options::default()).defers;
            assert!(!skipped(&sel, x64), "x64 reads the compare's operands at the cmov");
            assert!(skipped(&add, x64), "an add feeding the next instruction is emitted where it stands");
        }
        #[cfg(target_arch = "aarch64")]
        {
            let a64 = crate::arm64::reg_config().defers;
            assert!(skipped(&sel, a64), "arm64 compares at the compare's own position");
            assert!(skipped(&add, a64), "an add feeding the next instruction is emitted where it stands");
        }
    }

    /// A loop whose values are each read three times per iteration (p, n, i, acc, a), with four
    /// registers, and two temporaries read once by the very next instruction (t, x): the
    /// temporaries go first and get registers, a loop-long value takes the slot (one reload per
    /// read). By references alone the temporaries came last and each went through the slot (a
    /// store and a reload per iteration each: split_until_planar's orient64 terms on x64).
    #[cfg(not(target_arch = "aarch64"))]
    #[test]
    fn one_instruction_temporaries_get_registers_before_loop_long_values() {
        let mut f = Func::new("pressure".into(), 0);
        let v: Vec<VReg> = (0..9).map(|_| f.vreg(Cls::I)).collect();
        let (p, n, i, acc, a, t, x, c, one) = (v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8]);
        f.set_params([p, n]);
        for _ in 0..3 {
            f.block();
        }
        let m = Mem::Int(8, false);
        f.blocks.at_mut(0).set_insts(vec![Inst::Iconst(i, 0), Inst::Iconst(acc, 0)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![
            Inst::Load(m, a, p, 0),
            Inst::IBin(IOp::Add, W, t, a, i),
            Inst::IBin(IOp::Xor, W, acc, acc, t),
            Inst::IBin(IOp::Add, W, acc, acc, n),
            Inst::Load(m, x, p, 8),
            Inst::IBin(IOp::Mul, W, acc, acc, x),
            Inst::IBin(IOp::Sub, W, acc, acc, n),
            Inst::IBin(IOp::Add, W, acc, acc, a),
            Inst::IBin(IOp::Xor, W, acc, acc, a),
            Inst::Iconst(one, 1),
            Inst::IBin(IOp::Add, W, i, i, one),
            Inst::Store(m, p, 16, acc),
            Inst::ICmp(Cond::Lt, false, c, i, n),
        ], 0);
        f.blocks[1].term = Term::Branch(c, 1, 2);
        f.blocks[2].term = Term::Ret0;
        f.verify().unwrap();
        let o = relax_session::Options::default();
        let mut cfg = crate::x64::reg_config(&o);
        // rsi, rdi; rbx, r12
        cfg.int_caller = vec![6, 7];
        cfg.int_callee = vec![3, 12];
        let al = allocate(&o, &f, &cfg);
        let in_reg = |v: VReg| matches!(al.loc[v.0 as usize], Loc::Reg(_));
        assert!(in_reg(t) && in_reg(x), "t {:?} x {:?}", al.loc[t.0 as usize], al.loc[x.0 as usize]);
    }
}

#[cfg(all(test, any(unix, windows)))]
mod call_site_tests {
    use super::*;
    use crate::asm::PReg;
    #[cfg(target_arch = "aarch64")]
    use crate::arm64 as native;
    #[cfg(not(target_arch = "aarch64"))]
    use crate::x64 as native;

    const U: IntTy = IntTy { bits: 64, signed: false };
    #[cfg(target_arch = "aarch64")]
    const NOP: &[u8] = &[0x1f, 0x20, 0x03, 0xd5];
    #[cfg(not(target_arch = "aarch64"))]
    const NOP: &[u8] = &[0x90];

    /// `black_box` of the value in the first argument register.
    fn barrier() -> AsmBlock {
        AsmBlock::opaque(vec![PReg::int(0)])
    }

    /// A block of one `nop`: a call to the allocator, which clobbers nothing here.
    fn nop_block() -> AsmBlock {
        AsmBlock { code: NOP.to_vec(), ..barrier() }
    }

    fn call(f: &mut Func, a: AsmBlock, arg: VReg) -> Inst {
        let a = f.ops.new_asm(a);
        f.ops.call(Callee::Asm(a), [arg], [])
    }

    fn options() -> relax_session::Options {
        let mut o = relax_session::Options::default();
        #[cfg(not(target_arch = "aarch64"))]
        {
            o.cpu = native::detect_cpu(&o);
        }
        o.opt.push("+checkra".into());
        o
    }

    fn allocation(o: &relax_session::Options, f: &Func) -> Alloc {
        #[cfg(target_arch = "aarch64")]
        let cfg = native::reg_config();
        #[cfg(not(target_arch = "aarch64"))]
        let cfg = native::reg_config(o);
        allocate(o, f, &cfg)
    }

    fn blocks(f: &mut Func, blocks: Vec<(Vec<Inst>, Term)>) {
        for (insts, term) in blocks {
            let b = f.block() as usize;
            f.blocks.at_mut(b).set_insts(insts, 0);
            f.blocks[b].term = term;
        }
        f.verify().unwrap();
    }

    /// An empty asm block is no call to the allocator: floats live across it (no callee-saved
    /// register on x64) are neither saved nor spilled. A block with an instruction is.
    #[test]
    fn an_empty_asm_block_saves_nothing() {
        for (block, saved) in [(barrier(), false), (nop_block(), true)] {
            // (out, in): out[k] = in[k] for four vectors read before the block and written after
            let mut f = Func::new("barrier".into(), 0);
            let (out, from) = (f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([out, from]);
            let v: Vec<VReg> = (0..4).map(|_| f.vreg(Cls::V128)).collect();
            let mut insts: Vec<Inst> = v.iter().enumerate().map(|(k, &x)| Inst::VLoad(x, from, 16 * k as i32)).collect();
            insts.push(call(&mut f, block, from));
            insts.extend(v.iter().enumerate().map(|(k, &x)| Inst::VStore(out, 16 * k as i32, x)));
            blocks(&mut f, vec![(insts, Term::Ret0)]);
            let o = options();
            let al = allocation(&o, &f);
            assert_eq!(!al.saves.is_empty(), saved, "saves around the block (with an instruction: {saved}): {:?}", al.saves);
            assert!(al.loc.iter().all(|l| !matches!(l, Loc::Stack(_))), "nothing spills: {:?}", al.loc);
            let body = native::compile(&o, &f, &native::Env::standalone(true)).unwrap();
            let code = crate::exec::Code::new(&body.code).unwrap();
            #[cfg(target_arch = "x86_64")]
            type Entry = extern "sysv64" fn(*mut u64, *const u64);
            #[cfg(not(target_arch = "x86_64"))]
            type Entry = extern "C" fn(*mut u64, *const u64);
            // SAFETY: the body copies eight words from the second buffer to the first.
            let run: Entry = unsafe { std::mem::transmute(code.ptr()) };
            let (input, mut output) = ([1u64, 2, 3, 4, 5, 6, 7, 8], [0u64; 8]);
            run(output.as_mut_ptr(), input.as_ptr());
            assert_eq!(output, input, "values across the block (with an instruction: {saved})");
        }
    }

    /// A vector that a loop's calls cross but never change is stored once, in the preheader: no
    /// save in the loop stores it again, and the result is right after no pass and many.
    #[test]
    fn a_loop_invariant_value_is_saved_in_the_preheader() {
        for guarded in [false, true] {
            // (out, in, n): acc = in[0..4]; step = in[4..8]; n times { call; acc += step }; out = acc
            let mut f = Func::new("invariant".into(), 0);
            let (out, from, n) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([out, from, n]);
            let (acc, step) = (f.vreg(Cls::V128), f.vreg(Cls::V128));
            let (i, more) = (f.vreg(Cls::I), f.vreg(Cls::I));
            let setup = vec![Inst::VLoad(acc, from, 0), Inst::VLoad(step, from, 16), Inst::Iconst(i, 0)];
            let pass = vec![call(&mut f, nop_block(), from), Inst::VX(VX::Add(VW::S), acc, acc, step), Inst::IBinI(IOp::Add, U, i, i, 1)];
            let out_block = (vec![Inst::VStore(out, 0, acc)], Term::Ret0);
            let test = vec![Inst::ICmp(Cond::Lt, false, more, i, n)];
            blocks(&mut f, if guarded {
                // `if i < n { do { .. } while i < n }`: the loop is entered from a branch
                let mut entry = setup;
                entry.extend(test.clone());
                let mut body = pass;
                body.extend(test);
                vec![(entry, Term::Branch(more, 1, 2)), (body, Term::Branch(more, 1, 2)), out_block]
            } else {
                vec![(setup, Term::Jump(1)), (test, Term::Branch(more, 2, 3)), (pass, Term::Jump(1)), out_block]
            });
            let body_block = if guarded { 1 } else { 2 };
            for off in [false, true] {
                let mut o = options();
                if off {
                    o.opt.push("-savehoist".into());
                }
                let al = allocation(&o, &f);
                let at_call = al.inst_pos(body_block, 0);
                let saved_in_loop = al.saves.get(&at_call).is_some_and(|l| l.iter().any(|s| s.0 == step));
                assert!(saved_in_loop, "the invariant crosses the call in a register: {:?} {:?}", al.loc, al.saves);
                let hoisted = al.entry_saves.get(&(al.block_end[0] - 1)).is_some_and(|l| l.iter().any(|s| s.0 == step));
                assert_eq!(hoisted, !off, "stored in the preheader (-savehoist: {off}): {:?}", al.entry_saves);
                assert_eq!(al.save_skip.contains(&(at_call, step.0)), !off, "no store in the loop (-savehoist: {off})");
                assert!(!al.save_skip.contains(&(at_call, acc.0)), "the sum changes each pass and is stored");
                let body = native::compile(&o, &f, &native::Env::standalone(true)).unwrap();
                let code = crate::exec::Code::new(&body.code).unwrap();
                #[cfg(target_arch = "x86_64")]
                type Entry = extern "sysv64" fn(*mut u32, *const u32, u64);
                #[cfg(not(target_arch = "x86_64"))]
                type Entry = extern "C" fn(*mut u32, *const u32, u64);
                // SAFETY: the body reads eight words from the second buffer and writes four to the first.
                let run: Entry = unsafe { std::mem::transmute(code.ptr()) };
                let input = [10u32, 20, 30, u32::MAX, 1, 2, 3, 4];
                for n in [0u32, 1, 2, 1000] {
                    let mut output = [0u32; 4];
                    run(output.as_mut_ptr(), input.as_ptr(), n as u64);
                    let want: [u32; 4] = std::array::from_fn(|k| input[k].wrapping_add(input[4 + k].wrapping_mul(n)));
                    assert_eq!(output, want, "{n} passes (guarded: {guarded}, -savehoist: {off})");
                }
            }
        }
    }
}

#[cfg(test)]
mod e1_tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 as usize % n
        }
    }

    fn random_func(seed: u64) -> Func {
        let mut rng = Rng(seed.wrapping_mul(0x9e3779b97f4a7c15));
        let nb = 1 + rng.below(80);
        let nv = 4 + rng.below(197);
        let mut f = Func::new("e1_liveness".into(), 0);
        for _ in 0..nv {
            f.vreg(Cls::I);
        }
        // v0 is an unused parameter. v1 is defined before every use, in every block.
        f.set_params([VReg(0), VReg(2)]);
        for bi in 0..nb {
            f.block();
            let mut b = f.blocks.at_mut(bi);
            b.push(Inst::Iconst(VReg(1), 0), 0);
            b.push(Inst::Mov(VReg(3), VReg(1)), 0);
            for _ in 0..rng.below(7) {
                let d = VReg((2 + rng.below(nv - 2)) as u32);
                let u = VReg((2 + rng.below(nv - 2)) as u32);
                b.push(Inst::Mov(d, u), 0);
            }
            let t = rng.below(nb) as u32;
            let e = ((bi + 1) % nb) as u32;
            b.term = match rng.below(6) {
                0 => Term::Ret1(VReg(2)),
                1 => Term::Jump(t),
                2 => Term::Switch(VReg(2), f.ops.new_switch(SwitchTable::new(0, vec![t, e, t], e))),
                3 => Term::Jump(e),
                _ => Term::Branch(VReg(2), t, e),
            };
        }
        f
    }

    #[test]
    fn graph_walks_match_plain_searches() {
        for seed in 0..400 {
            let f = random_func(seed);
            let nb = f.blocks.len();
            let succ: Vec<Vec<u32>> = f.blocks.iter().map(|b| (0..).map_while(|k| successor_at(&f.ops, &b.term, k)).collect()).collect();
            // the recursive search, its path in place of a stack
            fn search(b: u32, succ: &[Vec<u32>], seen: &mut [bool], path: &mut Vec<u32>, tree: &mut [Vec<u32>], back: &mut Vec<(u32, u32)>) {
                seen[b as usize] = true;
                path.push(b);
                for &a in path.iter() { tree[a as usize].push(b); }
                for &t in &succ[b as usize] {
                    if !seen[t as usize] { search(t, succ, seen, path, tree, back); } else if path.contains(&t) { back.push((t, b)); }
                }
                path.pop();
            }
            let (mut seen, mut tree, mut back) = (vec![false; nb], vec![Vec::new(); nb], Vec::new());
            search(0, &succ, &mut seen, &mut Vec::new(), &mut tree, &mut back);
            back.sort_unstable();
            assert_eq!(reachable(&f), seen, "{seed}");
            // a loop: what reaches a latch inside the header's subtree, without passing the header
            let mut depth = vec![0; nb];
            for h in 0..nb as u32 {
                let mut body: Vec<u32> = back.iter().filter(|e| e.0 == h).map(|e| e.1).collect();
                if body.is_empty() { continue; }
                body.push(h);
                loop {
                    let more: Vec<u32> = tree[h as usize].iter().copied().filter(|p| !body.contains(p) && succ[*p as usize].iter().any(|t| *t != h && body.contains(t))).collect();
                    if more.is_empty() { break; }
                    body.extend(more);
                }
                body.sort_unstable();
                body.dedup();
                for b in body { depth[b as usize] += 1; }
            }
            assert_eq!(loop_walk(&f, None), (depth, back), "{seed}");
        }
    }

    // Full-width, instruction-by-instruction backward interpretation, independent
    // of OpTab, the gen/kill builder and the solver's worklist.
    fn dense_reference(f: &Func, reach: &[bool]) -> (Vec<Vec<bool>>, Vec<Vec<bool>>) {
        let mut ins = vec![vec![false; f.vregs.len()]; f.blocks.len()];
        let mut outs = ins.clone();
        let mut term = Vec::new();
        loop {
            let mut changed = false;
            for (bi, b) in f.blocks.iter().enumerate() {
                if !reach[bi] {
                    continue;
                }
                let row = &mut outs[bi];
                for t in b.term.succs(&f.ops) {
                    for (dst, src) in row.iter_mut().zip(&ins[t as usize]) {
                        *dst |= src;
                    }
                }
                let mut live = row.clone();
                term_uses(&f.ops, &b.term, &mut term);
                for u in &term {
                    live[u.0 as usize] = true;
                }
                for i in b.insts.iter().rev() {
                    i.for_uses_defs(&f.ops, |_| {}, |d| live[d.0 as usize] = false);
                    i.for_uses_defs(&f.ops, |u| live[u.0 as usize] = true, |_| {});
                }
                changed |= live != ins[bi];
                ins[bi] = live;
            }
            if !changed {
                return (ins, outs);
            }
        }
    }

    #[test]
    fn upward_vregs_pruned_liveness_matches_dense_fixpoint_bit_exact() {
        for seed in 1..=400 {
            let mut f = random_func(seed);
            if seed > 200 {
                let last = f.blocks.len() - 1;
                for i in 0..f.blocks.len() {
                    let mut b = f.blocks.at_mut(i);
                    b.term = if i == last { Term::Ret1(VReg(2)) }
                        else { Term::Branch(VReg(2), (i + 1) as u32, last as u32) };
                }
            }
            let reach = reachable(&f);
            let tab = OpTab::new(&f, &reach);
            let (words, v2g, g2v, li, lo) = live_raw_sets(&f, &reach, &tab, true, None);
            assert!(!g2v.contains(&0) && !g2v.contains(&1), "dead and block-local values retained: seed {seed}");
            let (ins, outs) = dense_reference(&f, &reach);
            for b in 0..f.blocks.len() {
                for (v, &g) in v2g.iter().enumerate() {
                    let bit = |set: &[u64]| g != u32::MAX && bit_get(&set[b * words..(b + 1) * words], g);
                    assert_eq!((bit(&li), bit(&lo)), (ins[b][v], outs[b][v]), "seed {seed}, block {b}, v{v}");
                }
            }
        }
    }

    #[test]
    fn solve_liveness_non_monotonic_dag_and_irreducible_loop_exact() {
        let branch = |a, b| Term::Branch(VReg(0), a, b);
        let ret = || Term::Ret0;
        let check = |terms: Vec<Term>, gen: &[u64], kill: &[u64], ins: &[u64], outs: &[u64]| {
            let mut f = Func::new("e1_solver".into(), 0);
            for t in terms {
                let b = f.block();
                f.blocks[b as usize].term = t;
            }
            let reach = reachable(&f);
            let (li, lo) = solve_liveness(&f, &reach, 1, gen, kill, true);
            assert_eq!(li, ins);
            assert_eq!(lo, outs);
        };
        check(vec![branch(3, 1), Term::Jump(2), ret(), Term::Jump(1)], &[0, 2, 1, 4], &[0, 0, 0, 2],
            &[7, 3, 1, 5], &[7, 1, 0, 3]);
        check(vec![branch(1, 2), Term::Jump(2), branch(1, 3), ret()], &[0, 1, 2, 4], &[0, 2, 1, 0],
            &[7, 5, 6, 4], &[7, 6, 5, 0]);
        check(vec![Term::Jump(1), Term::Jump(1)], &[0, 1], &[0, 3], &[1, 1], &[1, 1]);
    }

    #[test]
    fn liveness_reschedules_across_the_worklist_word_boundary() {
        for n in [64, 65] {
            let mut f = Func::new("ring".into(), 0);
            for b in 0..n {
                f.block();
                f.blocks[b].term = Term::Jump(((b + 1) % n) as u32);
            }
            let mut gen = vec![0; n * 2];
            let mut kill = vec![0; n * 2];
            gen[0] = 1;
            gen[3] = 2;
            kill[1] = 2;
            let (li, lo) = solve_liveness(&f, &reachable(&f), 2, &gen, &kill, true);
            for b in 0..n {
                assert_eq!(&li[2 * b..][..2], &[1, if b == 1 { 2 } else { 0 }]);
                assert_eq!(&lo[2 * b..][..2], &[1, if b == 0 { 2 } else { 0 }]);
            }
        }
    }

    #[test]
    fn long_lived_parameters_keep_one_range_per_reachable_block() {
        let mut f = Func::new("live_across_blocks".into(), 0);
        let params: Vec<_> = (0..257).map(|_| f.vreg(Cls::I)).collect();
        f.set_params(params);
        let mut starts = Vec::new();
        let mut ends = Vec::new();
        for b in 0..384 {
            let at = f.block();
            f.blocks[at as usize].term = match b {
                0 => Term::Jump(2),
                383 => f.ops.ret(f.params.iter().map(|p| p.vreg).collect::<Vec<_>>()),
                _ => Term::Jump(b + 1),
            };
            starts.push(b * 4);
            ends.push(b * 4 + 2);
        }
        let reach = reachable(&f);
        let tab = OpTab::new(&f, &reach);
        let li = live_in_from_tab(&f, &reach, &tab, None);
        let ranges = build_ranges(&f, &reach, &tab, &starts, &ends, &li, None);
        let mut refs = vec![VregRefs::default(); f.vregs.len()];
        let packed = build_ranges(&f, &reach, &tab, &starts, &ends, &li, Some(&mut refs));
        for v in &f.params {
            assert_eq!(packed.of(v.vreg.0), &[(0, 2), (8, ends[383] - 1)]);
            assert_eq!(refs[v.vreg.0 as usize].len, 383 * 3 - 1);
        }
        let mut expected = starts.into_iter().zip(ends).collect::<Vec<_>>();
        expected.remove(1);
        expected.last_mut().unwrap().1 -= 1;
        for v in f.params {
            assert_eq!(ranges.of(v.vreg.0), expected);
        }
    }

    #[test]
    fn build_ranges_from_live_in_matches_live_out_bit_exact() {
        for seed in 1..=100 {
            let f = random_func(seed);
            let reach = reachable(&f);
            let (_, outs) = dense_reference(&f, &reach);
            let tab = OpTab::new(&f, &reach);
            let li = live_in_from_tab(&f, &reach, &tab, None);
            let (mut starts, mut ends) = (Vec::new(), Vec::new());
            let mut by = vec![Vec::new(); f.vregs.len()];
            let mut start = 0;
            let mut term = Vec::new();
            for (b, blk) in f.blocks.iter().enumerate() {
                let end = start + 2 * (blk.insts.len() as u32 + 1);
                starts.push(start);
                ends.push(end);
                if reach[b] {
                    let mut last = outs[b].iter().map(|&live| live.then_some(end)).collect::<Vec<_>>();
                    term_uses(&f.ops, &blk.term, &mut term);
                    for u in &term {
                        last[u.0 as usize].get_or_insert(end - 1);
                    }
                    for (k, i) in blk.insts.iter().enumerate().rev() {
                        let p = start + 2 * k as u32 + 1;
                        for_defs(&f.ops, i, |d| {
                            let v = d.0 as usize;
                            by[v].push((p + 1, last[v].take().unwrap_or(p + 1)));
                        });
                        for_uses(&f.ops, i, |u| { last[u.0 as usize].get_or_insert(p); });
                    }
                    for (v, last) in last.into_iter().enumerate() {
                        if let Some(z) = last {
                            by[v].push((start, z));
                        }
                    }
                }
                start = end + 2;
            }
            for p in &f.params {
                let pieces = &mut by[p.vreg.0 as usize];
                if !pieces.is_empty() && pieces.iter().all(|x| x.0 != 0) {
                    pieces.push((0, 0));
                }
            }
            let actual = build_ranges(&f, &reach, &tab, &starts, &ends, &li, None);
            let mut expected = Vec::<(u32, u32)>::new();
            let mut off = vec![0u32];
            for mut pieces in by {
                pieces.sort_unstable();
                let first = expected.len();
                for (a, z) in pieces {
                    if expected.len() > first && a <= expected.last().unwrap().1 + 1 {
                        let end = &mut expected.last_mut().unwrap().1;
                        *end = (*end).max(z);
                    } else {
                        expected.push((a, z));
                    }
                }
                off.push(expected.len() as u32);
            }
            assert_eq!(actual.r, expected, "range endpoints, seed {seed}");
            assert_eq!(actual.off, off, "vreg offsets, seed {seed}");
        }
    }

    #[test]
    fn placement_operand_facts_match_standalone_analysis() {
        let options = relax_session::Options::default();
        let cfg = test_config(&options);
        for seed in 1..=24 {
            let f = random_func(seed);
            let p = place_vregs(&options, &f, &cfg, true, None, None, None, None, None);
            let li = live_in_from_tab(&f, &p.reach, &p.tab, None);
            assert_eq!(p.live_in.v2g, li.v2g, "upward uses, seed {seed}");
            assert_eq!(p.live_in.sets, li.sets, "live-in, seed {seed}");
            let ranges = build_ranges(&f, &p.reach, &p.tab, &p.block_start, &p.block_end, &li, None);
            let mut refs = vec![VregRefs::default(); f.vregs.len()];
            for (bi, b) in f.blocks.iter().enumerate() {
                if p.reach[bi] {
                    for i in b.insts {
                        for_defs(&f.ops, i, |v| refs[v.0 as usize].defs += 1);
                    }
                }
            }
            let packed = build_ranges(&f, &p.reach, &p.tab, &p.block_start, &p.block_end, &li, Some(&mut refs));
            for v in 0..f.vregs.len() as u32 {
                let mut pieces = Vec::new();
                for &(a, z) in packed.of(v) {
                    let mut b = p.block_start.partition_point(|&s| s <= a) - 1;
                    while b < f.blocks.len() && p.block_start[b] <= z {
                        pieces.push((a.max(p.block_start[b]), z.min(p.block_end[b])));
                        b += 1;
                    }
                }
                let expected = ranges.of(v);
                assert_eq!(pieces, expected, "pieces, seed {seed} v{v}");
                assert_eq!(p.ranges.of(v), packed.of(v), "placement, seed {seed} v{v}");
                assert_eq!(refs[v as usize].len, expected.iter().map(|(a, b)| b - a + 1).sum::<u32>(), "length, seed {seed} v{v}");
            }
        }
    }

    /// `f(mem, a, b, c)` with b dead at entry and defined later, in the entry block or after a
    /// jump: its arrival takes a register no live parameter has.
    #[test]
    fn a_parameter_dead_at_entry_occupies_its_register_there() {
        let mut o = relax_session::Options::default();
        o.opt.push("+checkra".into());
        let cfg = test_config(&o);
        for blocks in [1, 2] {
            let mut f = Func::new("dead_at_entry".into(), 0);
            let [mem, a, b, c] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([mem, a, b, c]);
            f.push_ret(Cls::I);
            for _ in 0..blocks { f.block(); }
            f.blocks[0].term = Term::Jump(1);
            let mut last = f.blocks.at_mut(blocks - 1);
            last.set_insts(vec![Inst::Load(Mem::Int(8, false), b, mem, 376), Inst::IBin(IOp::Add, I64, b, b, a)], 0);
            last.term = Term::Ret1(b);
            let placed = place_vregs(&o, &f, &cfg, true, None, None, None, None, None);
            assert_eq!(placed.ranges.of(b.0)[0], (0, 0), "{blocks} block(s)");
            assert_eq!(placed.ranges.of(b.0).len(), 2, "{blocks} block(s)");
            assert!(placed.ranges.of(c.0).is_empty(), "a parameter nothing uses needs no register");
            for thorough in [false, true] {
                let al = allocate_with(&o, &f, &cfg, thorough, None);
                for live in [mem, a] {
                    assert_ne!(al.loc[b.0 as usize], al.loc[live.0 as usize], "{blocks} block(s), thorough={thorough}");
                }
                check_or_fail(&o, &f, &cfg, &al, false).unwrap();
                let mut lost = al;
                lost.loc[b.0 as usize] = lost.loc[mem.0 as usize];
                let found = check_or_fail(&o, &f, &cfg, &lost, false).unwrap_err();
                assert!(found.contains("both arrive in"), "{found}");
            }
        }
    }

    #[test]
    fn straight_line_ranges_include_parameters_terminators_and_dead_defs() {
        let options = relax_session::Options::default();
        let mut f = Func::new("one_block_ranges".into(), 0);
        let [p, unused, k, sum, dead] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, unused]);
        f.push_ret(Cls::I);
        f.block();
        f.blocks.at_mut(0).set_insts(vec![
            Inst::Iconst(k, 3),
            Inst::IBin(IOp::Add, IntTy { bits: 64, signed: false }, sum, p, k),
            Inst::Iconst(dead, 9),
        ], 0);
        f.blocks[0].term = Term::Ret1(sum);
        let placed = place_vregs(&options, &f, &test_config(&options), true, None, None, None, None, None);
        assert_eq!(placed.ranges.off, [0, 1, 1, 2, 3, 4]);
        assert_eq!(placed.ranges.r, [(0, 3), (2, 3), (4, 7), (6, 6)]);
        assert_eq!(placed.start, [0, 0, 2, 4, 6]);
        assert_eq!(placed.end, [3, 0, 3, 7, 6]);
    }

    #[test]
    fn restore_can_disappear_only_before_a_reused_save() {
        let options = relax_session::Options::default();
        let mut cfg = test_config(&options);
        cfg.int_caller = vec![1];
        cfg.int_callee.clear();
        cfg.clobbers = None;
        let mut f = Func::new("caller_saved_live_through".into(), 0);
        let v = f.vreg(Cls::I);
        f.params.push(v.into());
        f.push_ret(Cls::I);
        f.block();
        f.blocks[0].term = Term::Ret1(v);
        for calls in 1..=2 {
            let call = f.ops.call(Callee::Fn(7), [], []);
            f.blocks.at_mut(0).push(call, 0);
            let al = allocate_with(&options, &f, &cfg, true, None);
            let last = al.inst_pos(0, calls - 1);
            assert_eq!(al.saves.len(), calls);
            assert_eq!(al.save_skip.contains(&(last, v.0)), calls == 2);
            assert_eq!(al.restore_skip.contains(&(1, v.0)), calls == 2);
            assert!(!al.restore_skip.contains(&(last, v.0)));
        }
    }

    #[test]
    fn a_coalesced_member_that_crosses_no_call_takes_no_save_cell() {
        let options = relax_session::Options::default();
        let mut cfg = test_config(&options);
        cfg.int_caller = vec![1];
        cfg.int_callee.clear();
        cfg.clobbers = None;
        let mut f = Func::new("save_cell_on_first_use".into(), 0);
        let v = f.vreg(Cls::I);
        let w = f.vreg(Cls::I);
        f.params.push(v.into());
        f.push_ret(Cls::I);
        f.block();
        f.blocks.at_mut(0).set_insts(vec![f.ops.call(Callee::Fn(7), [], []), Inst::Mov(w, v)], 0);
        f.blocks[0].term = Term::Ret1(w);
        let al = allocate_with(&options, &f, &cfg, true, None);
        assert_eq!(al.loc[v.0 as usize], al.loc[w.0 as usize], "the copy coalesces: {:?}", al.loc);
        let saved: Vec<VReg> = al.saves.values_flat().iter().map(|s| s.0).collect();
        assert_eq!(saved, [v]);
        assert_eq!(al.spill_bytes, 8, "one cell, for the value that crosses the call");
    }

    #[test]
    fn caller_save_cells_separate_register_files_and_vector_widths() {
        let options = relax_session::Options::default();
        let mut cfg = test_config(&options);
        cfg.int_caller = vec![1];
        cfg.flt_caller = vec![1];
        cfg.int_callee.clear();
        cfg.flt_callee.clear();
        cfg.clobbers = None;
        let mut f = Func::new("save_widths".into(), 0);
        f.block();
        let mut live = Vec::new();
        for cls in [Cls::I, Cls::F32, Cls::V128, Cls::V256, Cls::V512, Cls::F64, Cls::V128] {
            let v = f.vreg(cls);
            let mut block = f.blocks.at_mut(0);
            let slot = 10 + 2 * v.0;
            block.push(f.ops.call(Callee::Fn(slot), [], [v]), 0);
            live.push((v, block.insts().len()));
            block.push(f.ops.call(Callee::Fn(7), [], []), 0);
            block.push(f.ops.call(Callee::Fn(slot + 1), [v], []), 0);
        }
        let mut block = f.blocks.at_mut(0);
        block.term = Term::Ret0;
        f.verify().unwrap();
        let al = allocate_with(&options, &f, &cfg, true, None);
        let mut ranges = Vec::new();
        for (v, ii) in live {
            let cls = f.cls(v);
            assert_eq!(al.loc[v.0 as usize], if cls == Cls::I { Loc::Reg(1) } else { Loc::Flt(1) });
            let saved = al.saves.get(&al.inst_pos(0, ii)).unwrap();
            assert_eq!(saved.len(), 1);
            let end = saved[0].1 as u32;
            let start = end - cls.spill_bytes();
            for &(other, lo, hi) in &ranges {
                if (cls == Cls::I) == (other == Cls::I) && end - start == hi - lo {
                    assert_eq!((start, end), (lo, hi));
                } else {
                    assert!(end <= lo || hi <= start);
                }
            }
            ranges.push((cls, start, end));
        }
        let errors = check_alloc(&options, &f, &cfg, &al, &PosVregRegs::default());
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn caller_save_cells_follow_the_register_across_disjoint_lifetimes() {
        let mut options = relax_session::Options::default();
        let mut cfg = test_config(&options);
        cfg.int_caller = vec![1, 2];
        cfg.int_callee.clear();
        cfg.clobbers = None;
        let mut f = Func::new("save_cells".into(), 0);
        let [a, x, y, sum] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([a, x]);
        f.push_ret(Cls::I);
        f.block();
        let call = f.ops.call(Callee::Fn(7), [], []);
        f.blocks.at_mut(0).set_insts(vec![
            f.ops.call(Callee::Fn(7), [], []),
            Inst::IBinI(IOp::Xor, U64, y, x, 7),
            call,
            Inst::IBin(IOp::Add, U64, sum, a, y),
        ], 0);
        f.blocks[0].term = Term::Ret1(sum);
        f.verify().unwrap();
        for share in [false, true] {
            options.no_slot_share = !share;
            let al = allocate_with(&options, &f, &cfg, true, None);
            let first = al.inst_pos(0, 0);
            let second = al.inst_pos(0, 2);
            let cell = |p, v| al.saves.get(&p).unwrap().iter().find(|x| x.0 == v).unwrap().1;
            assert_eq!(al.loc[x.0 as usize], al.loc[y.0 as usize]);
            assert_eq!(cell(first, x) == cell(second, y), share);
            assert_ne!(cell(first, x), cell(second, a));
            assert_eq!(al.spill_bytes, if share { 16 } else { 24 });
            assert!(al.restore_skip.contains(&(first, a.0)));
            assert!(al.save_skip.contains(&(second, a.0)));
            let errors = check_alloc(&options, &f, &cfg, &al, &PosVregRegs::default());
            assert!(errors.is_empty(), "{errors:?}");
        }
    }

    #[test]
    fn only_restricted_local_spills_need_region_search() {
        let options = relax_session::Options::default();
        let mut cfg = test_config(&options);
        cfg.int_caller.clear();
        cfg.int_callee.clear();
        let mut f = Func::new("local_spill".into(), 0);
        let v = f.vreg(Cls::I);
        f.params.push(v.into());
        f.push_ret(Cls::I);
        f.block();
        f.blocks[0].term = Term::Ret1(v);
        let candidates = |f: &Func, cold: Option<&[bool]>| place_vregs(&options, f, &cfg, true, None, None, cold, None, None).region_candidates;
        assert!(candidates(&f, None).is_empty());
        assert_eq!(candidates(&f, Some(&[true])), [v.0]);
        f.block();
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].term = Term::Ret1(v);
        assert_eq!(candidates(&f, None), [v.0]);
    }

    #[test]
    fn region_masks_propagate_lost_registers_and_keep_first_tie() {
        let mut f = Func::new("diamond_region".into(), 0);
        let v = f.vreg(Cls::I);
        f.params.push(v.into());
        f.push_ret(Cls::I);
        for term in [Term::Jump(1), Term::Branch(v, 2, 3), Term::Jump(4), Term::Jump(4), Term::Ret1(v)] {
            let b = f.block() as usize;
            f.blocks[b].term = term;
        }
        let reach = reachable(&f);
        let mut cfg = test_config(&relax_session::Options::default());
        cfg.int_caller = vec![1, 2, 3];
        let mut occ = ra_scratch(|s| RegOccSet::new(20, s));
        // Only r1 is busy in the right arm. It loses the join as well.
        occ.insert_range(1, 12, 14);
        let (mut loads, mut chained) = (Vec::new(), Vec::new());
        let mut regions = Regions::default();
        region_windows_alloc(&f, false, &reach, &mut None, &[0; 5], &OpTab::new(&f, &reach),
            &[0, 4, 8, 12, 16], &[2, 6, 10, 14, 18], &Ranges { r: vec![(0, 17)], off: vec![0, 1] },
            &[1., 8., 4., 4., 8.], &[Loc::Stack(8)], vec![v.0], &[], &cfg, &[], &mut occ,
            &mut loads, &mut chained, &mut regions, true, true);
        assert_eq!((regions.vals.as_slice(), regions.blocks.as_slice()), (&[(v.0, 2, 4)][..], &[1, 2, 3, 4][..]), "the entry block only loads at its end");
        assert!(regions.holds(v.0, 3) && !regions.holds(v.0, 0));
        assert_eq!(loads, [(v.0, 1, 2, 2)]);
        assert_eq!(chained, [(v.0, 5, 6, 2), (v.0, 9, 10, 2), (v.0, 13, 14, 2), (v.0, 17, 17, 2)]);
    }

    #[test]
    fn window_runs_and_copy_registers_find_their_entries() {
        let mut runs = WinRuns { at: vec![0; 4], open: Vec::new() };
        runs.read(0, 1);
        runs.start(1, 2);
        for ii in [3, 3, 5] { runs.read(2, ii); }
        // closing the first moves the last into its place
        assert_eq!(runs.close(0).map(|r| (r.def, r.count)), Some((NO_DEF, 1)));
        assert!(runs.close(0).is_none() && runs.get(3).is_none());
        runs.read(2, 7);
        runs.read(1, 8);
        assert_eq!(runs.close(2).map(|r| (r.count, r.first, r.last)), Some((3, 3, 7)));
        let mut left = Vec::new();
        runs.close_all(|r| left.push((r.v, r.def, r.count, r.first)));
        assert_eq!((left, runs.at), (vec![(1, 2, 1, 8)], vec![0; 4]));

        let k = PosVregSet::key;
        let regs = PosVregRegs::from_entries(vec![(k(9, 1), 4), (k(3, 7), 2), (k(9, 1), 4), (k(9, 0), 5)]);
        assert_eq!(regs.iter().collect::<Vec<_>>(), [((3, 7), 2), ((9, 0), 5), ((9, 1), 4)]);
        assert_eq!((regs.get(&(9, 1)), regs.get(&(3, 1))), (Some(4), None));
        assert!(regs.contains_key(&(3, 7)) && !PosVregRegs::default().contains_key(&(3, 7)));
    }

    #[test]
    fn reg_occ_small_sparse_and_promoted_dense_matches_bitset_fuzz() {
        let mut rng = Rng(0xd3477a91);
        // each set starts on the rows the one before left: small after large, large after small
        for max in [64u32, 1023, 512, 1024, 4096, 64, 130_000, 1023, 1024, 40_000] {
            let mut occ = ra_scratch(|s| RegOccSet::new(max, s));
            assert!((0..64).all(|r| !occ.overlaps_range(r, 0, max)), "max {max}: a row of the last function shows");
            let mut reference = vec![vec![0u64; max as usize / 64 + 1]; 64];
            let (mut starts, mut ends, mut reach) = (Vec::new(), Vec::new(), Vec::new());
            let mut a = 0;
            while a <= max {
                let b = (a + rng.below(127) as u32).min(max);
                starts.push(a);
                ends.push(b);
                reach.push(rng.below(5) > 0);
                a = b + 2;
            }
            // Promote one fragmented register; other registers remain sparse.
            let cap = occ.pos_words.min(SPARSE_PROMOTE_MAX);
            if max >= 1024 {
                for k in 0..=cap {
                    let p = k as u32 * 2;
                    occ.insert_range(63, p, p);
                    bit_set(&mut reference[63], p);
                }
                let RegOccBacking::Large(l) = &occ.backing else { panic!("large function") };
                assert_eq!(l.dense, 1 << 63);
            }
            for op in 0..8192 {
                let reg = rng.below(64);
                let mut ranges = Vec::new();
                let mut a = rng.below(max as usize + 1) as u32;
                let count = if op % 7 == 0 { 1 + rng.below(60) } else { 1 };
                for _ in 0..count {
                    if a > max { break; }
                    let b = max.min(a + rng.below(12) as u32);
                    ranges.push((a, b));
                    a = b + 1 + rng.below(32) as u32;
                }
                let expected = ranges.iter().any(|&(a, b)| bits_any(&reference[reg], a, b));
                assert_eq!(occ.overlaps_ranges(reg, &ranges), expected, "max {max}, reg {reg}, op {op}");
                let (a, b) = ranges[0];
                assert_eq!(occ.overlaps_range(reg, a, b), bits_any(&reference[reg], a, b));
                if op % 3 == 0 {
                    occ.insert_ranges(reg, &ranges);
                    for &(a, b) in &ranges {
                        bits_fill(&mut reference[reg], a, b);
                    }
                }
                if op % 97 == 0 {
                    let mut bm = vec![0; starts.len().div_ceil(64)];
                    assert_eq!(occ.for_busy_blocks(reg, &starts, &ends, &reach, |b| bit_set(&mut bm, b as u32)), reference[reg].iter().any(|&w| w != 0));
                    for i in 0..starts.len() {
                        assert_eq!(bit_get(&bm, i as u32), reach[i] && bits_any(&reference[reg], starts[i], ends[i]));
                    }
                }
            }
            if let RegOccBacking::Large(l) = &occ.backing {
                for (reg, DenseOcc { bits, summary, .. }) in l.bits.iter().enumerate().filter(|(r, _)| l.dense & (1 << r) != 0) {
                    assert_eq!(bits, &reference[reg]);
                    for (i, &v) in bits.iter().enumerate().filter(|_| !summary.is_empty()) {
                        assert_eq!(bit_get(summary, i as u32), v != 0);
                    }
                }
            }
            ra_scratch(|s| occ.give(s));
        }
    }

    /// Loads, stores, arithmetic, copies, casts, constants, slot addresses and calls over `nv`
    /// values live across `nb` randomly joined blocks, and short ones of single blocks.
    fn mixed_func(seed: u64, nb: usize, per_block: usize, nv: usize) -> Func {
        let mut rng = Rng((seed + 1).wrapping_mul(0x9e3779b97f4a7c15));
        let mut f = Func::new("mixed".into(), 0);
        let word = IntTy { bits: 64, signed: false };
        let p = f.vreg(Cls::I);
        f.set_params([p]);
        f.push_ret(Cls::I);
        let slot = f.slot(16, 8);
        let ints: Vec<VReg> = (0..nv).map(|_| f.vreg(Cls::I)).collect();
        let floats: Vec<VReg> = (0..nv / 2 + 1).map(|_| f.vreg(Cls::F64)).collect();
        for bi in 0..nb {
            f.block();
            let (mut is, mut fs, mut insts) = (ints.clone(), floats.clone(), Vec::new());
            if bi == 0 {
                insts.extend(ints.iter().enumerate().map(|(k, &v)| Inst::Load(Mem::Int(8, false), v, p, 8 * k as i32)));
                insts.extend(floats.iter().enumerate().map(|(k, &v)| Inst::Load(Mem::F64, v, p, 8 * k as i32)));
            }
            for _ in 0..rng.below(per_block + 1) {
                let (x, y) = (is[rng.below(is.len())], is[rng.below(is.len())]);
                let (u, v) = (fs[rng.below(fs.len())], fs[rng.below(fs.len())]);
                let short = rng.below(2) == 0;
                let kind = rng.below(12);
                let float = matches!(kind, 0 | 1);
                let d = match (short, float) {
                    (true, _) => f.vreg(if float { Cls::F64 } else { Cls::I }),
                    (false, true) => floats[rng.below(floats.len())],
                    (false, false) => ints[rng.below(nv)],
                };
                insts.push(match kind {
                    0 => Inst::FBin(FOp::Add, true, d, u, v),
                    1 => Inst::Mov(d, u),
                    2 | 3 => Inst::Mov(d, x),
                    4 => Inst::Conv(Conv::IntToInt(IntTy { bits: 32, signed: false }), d, x),
                    5 => Inst::IBinI(IOp::Add, word, d, x, 8),
                    6 => Inst::Iconst(d, rng.below(1 << 20) as i64),
                    7 => Inst::SlotAddr(d, slot),
                    8 => f.ops.call(Callee::Host(Sym::new(1)), [x, y], [d]),
                    9 => Inst::Load(Mem::Int(8, false), d, x, 16),
                    _ => Inst::IBin(IOp::Add, word, d, x, y),
                });
                if short { if float { fs.push(d) } else { is.push(d) } }
                if rng.below(4) == 0 { insts.push(Inst::Store(Mem::Int(8, false), p, 24, d)); }
                if float { insts.push(Inst::Store(Mem::F64, p, 32, d)); }
            }
            let (c, t, e) = (is[rng.below(is.len())], rng.below(nb) as u32, ((bi + 1) % nb) as u32);
            f.blocks.at_mut(bi).set_insts(insts, 0);
            f.blocks[bi].term = match rng.below(8) {
                _ if bi + 1 == nb => Term::Ret1(c),
                0 => Term::Ret1(c),
                1 | 2 => Term::Jump(e),
                3 => Term::Switch(c, f.ops.new_switch(SwitchTable::new(0, vec![t, e, t], e))),
                _ => Term::Branch(c, t, e),
            };
        }
        f.verify().unwrap();
        f
    }

    /// (function, configuration) pairs over both occupancy forms, register pressures and modes
    fn mixed_allocations(run: &mut dyn FnMut(usize, &relax_session::Options, &Func, &RegConfig, bool, Option<&[f32]>)) {
        let o = relax_session::Options::default();
        let full = test_config(&o);
        let mut few = test_config(&o);
        few.int_caller.truncate(4);
        few.int_callee.truncate(2);
        few.flt_caller.truncate(3);
        few.flt_callee.truncate(1);
        for k in 0..36 {
            let (nb, per_block, nv) = [(1, 20, 6), (12, 8, 12), (40, 40, 30), (6, 4, 3), (70, 12, 40), (20, 120, 16)][k % 6];
            let mut f = mixed_func(k as u64, nb, per_block, nv);
            f.set_baseline(k % 7 == 6);
            let freq: Vec<f32> = (0..nb).map(|b| [1.0, 0.5, 0.0, 0.25][(b * 7 + k) % 4]).collect();
            run(k, &o, &f, if k % 3 == 0 { &full } else { &few }, k % 7 != 6, (k % 2 == 1).then_some(&freq[..]));
        }
    }

    #[test]
    fn allocations_do_not_depend_on_what_the_scratch_held() {
        type Result = (Option<String>, u64, u64);
        let allocated = |o: &relax_session::Options, f: &Func, cfg: &RegConfig, thorough: bool, freq: Option<&[f32]>| -> (Result, Alloc) {
            let (g, al, _) = allocate_split(o, f, cfg, thorough, freq);
            check_or_fail(o, g.as_ref().unwrap_or(f), cfg, &al, true).unwrap();
            let h = al.start.iter().chain(&al.end).chain(&al.uses).fold(0u64, |h, &x| (h ^ x as u64).wrapping_mul(0x100_0000_01b3));
            ((g.map(|g| g.dump()), allocation_signature(&al), h), al)
        };
        let mut fresh = Vec::new();
        let (mut spills, mut saves, mut splits) = (0, 0, 0);
        mixed_allocations(&mut |_, o, f, cfg, thorough, freq| {
            RA_SCRATCH.with(|c| drop(c.take()));
            let (r, al) = allocated(o, f, cfg, thorough, freq);
            spills += al.loc.iter().filter(|l| matches!(l, Loc::Stack(_))).count();
            saves += al.saves.iter().count();
            splits += r.0.is_some() as usize;
            fresh.push(r);
        });
        assert!(spills > 100 && saves > 100 && splits > 3, "{spills} spills, {saves} calls with saves, {splits} splits");
        // in order, then each again after one of another size
        mixed_allocations(&mut |k, o, f, cfg, thorough, freq| {
            assert!(allocated(o, f, cfg, thorough, freq).0 == fresh[k], "{k}, in order");
            let big = mixed_func(99, 30, 60, 50 - k);
            allocated(o, &big, cfg, true, None);
            assert!(allocated(o, f, cfg, thorough, freq).0 == fresh[k], "{k}, after a big function");
        });
    }

    /// Repeated placements live in the buffers the first ones left, and a big one's do not stay.
    #[test]
    fn placement_scratch_is_reused_and_bounded() {
        let o = relax_session::Options::default();
        let cfg = test_config(&o);
        let held = || ra_scratch(|s| {
            let p = s.place.as_ref().expect("the placement scratch is kept");
            fn at<T>(v: &Vec<T>) -> (usize, usize) { (v.as_ptr() as usize, v.capacity()) }
            let w = s.walk.as_ref().expect("the loop walk's scratch is kept");
            let mut v = vec![at(&p.refs), at(&p.call_w), at(&p.abi_pref), at(&p.edges), at(&p.aff.e), at(&p.aff.off), at(&p.parent), at(&p.merged_ix),
                at(&p.merged.list), at(&p.merged.seg), at(&p.pairs), at(&p.mem_off), at(&p.mem_v), at(&p.order), at(&p.remat.base_only), at(&p.remat.nonbase),
                at(&p.remat.argret), at(&p.remat.movs), at(&w.visit), at(&w.edges), at(&w.stack)];
            v.extend(s.occ_small.iter().flatten().map(|x| (x.as_ptr() as usize, x.len())));
            for l in s.occ_large.iter().flatten() {
                v.extend(l.segs.iter().map(at));
                v.extend(l.bits.iter().map(|d| at(&d.bits)));
            }
            v
        });
        for (nb, per_block) in [(6, 8), (40, 60)] {
            RA_SCRATCH.with(|c| drop(c.take()));
            let f = mixed_func(5, nb, per_block, 12);
            let place = || place_vregs(&o, &f, &cfg, true, None, None, None, None, None).discard();
            // (the second pass sizes what swapped places in the first)
            place();
            place();
            let warm = held();
            assert!(warm[..8].iter().all(|x| x.1 != 0), "{warm:?}");
            for _ in 0..4 { place(); }
            assert_eq!(held().iter().map(|x| x.1).sum::<usize>(), warm.iter().map(|x| x.1).sum::<usize>());
            assert_eq!(held()[..21], warm[..21], "{nb} blocks");
        }
        // within the limit one by one, past it together
        let mut p = place_scratch();
        for v in [&mut p.parent, &mut p.merged_ix, &mut p.next] { scratch_ready(v, MAX_RETAIN_BYTES / 8); }
        give_place_scratch(p);
        assert!(ra_scratch(|s| s.place.is_none()));
        // the baseline allocator takes `base_only` out while it runs: it counts all the same
        let f = mixed_func(5, 6, 8, 12);
        for (base_only, stays) in [(0, true), (MAX_RETAIN_BYTES / 2, false)] {
            let mut p = place_scratch();
            scratch_ready(&mut p.parent, MAX_RETAIN_BYTES / 16 * 3);
            scratch_ready(&mut p.remat.base_only, base_only);
            ra_scratch(|s| s.place = Some(p));
            allocate_baseline(&o, &f, &cfg, false);
            assert_eq!(ra_scratch(|s| s.place.is_some()), stays, "{base_only}");
        }
    }

    /// The splitter's buffers stay with the thread, empty, and a big function's do not.
    #[test]
    fn split_scratch_is_reused_and_bounded() {
        let o = relax_session::Options::default();
        let cfg = test_config(&o);
        RA_SCRATCH.with(|c| drop(c.take()));
        let (f, _) = indirect_loop(false);
        let split = || {
            let mut first = place_vregs(&o, &f, &cfg, true, None, None, None, None, None);
            let dump = split_loops(&f, &[true], true, None, &mut first).map(|s| (s.func.dump(), s.origin));
            first.discard();
            dump
        };
        let held = || ra_scratch(|s| {
            let SplitScratch { paths: LoopPaths { share, post, order, stack }, refs_in, .. } = &**s.split.as_ref().expect("the split scratch is kept");
            assert!(share.is_empty() && post.is_empty() && order.is_empty() && stack.is_empty() && refs_in.is_empty());
            [share.as_ptr() as usize, post.as_ptr() as usize, order.as_ptr() as usize, stack.as_ptr() as usize, refs_in.as_ptr() as usize]
        });
        let first = split();
        assert!(first.is_some());
        split();
        let warm = held();
        assert!(split() == first);
        assert_eq!(held(), warm);
        let mut s = SplitScratch::default();
        for v in [&mut s.refs_in, &mut s.weight, &mut s.paths.share] { scratch_ready(v, MAX_RETAIN_BYTES / 8); }
        assert!(s.keep() > MAX_RETAIN_BYTES);
    }

    /// A split holds two occupancies at once: what the thread keeps of both has one limit.
    #[test]
    fn large_occupancies_share_one_retention_limit() {
        RA_SCRATCH.with(|c| drop(c.take()));
        for (bytes, kept) in [(MAX_RETAIN_BYTES / 4, 2), (MAX_RETAIN_BYTES / 4 * 3, 1)] {
            let mut sets = [0, 1].map(|_| ra_scratch(|s| RegOccSet::new(4096, s)));
            for o in &mut sets {
                let RegOccBacking::Large(l) = &mut o.backing else { panic!("large function") };
                scratch_ready(&mut l.scratch, bytes / 8);
            }
            for o in sets { ra_scratch(|s| o.give(s)); }
            ra_scratch(|s| {
                assert_eq!(s.occ_large.iter().flatten().count(), kept, "{bytes} bytes each");
                assert!(s.occ_large.iter_mut().flatten().map(|l| l.keep()).sum::<usize>() <= MAX_RETAIN_BYTES);
            });
        }
    }

    #[test]
    fn range_lists_grow_to_the_union() {
        let mut rng = Rng(0x51ab_77e3);
        let mut lists = RangeLists::default();
        let mut compacted = 0;
        for round in 0..40 {
            const N: usize = 9;
            lists.reset(N);
            let mut want: Vec<Vec<(u32, u32)>> = vec![Vec::new(); N];
            for op in 0..120 {
                let (k, from) = (rng.below(N), rng.below(N));
                let (seg, live) = (lists.seg.len(), lists.live_ranges);
                if op % 5 == 4 && k != from {
                    lists.absorb(k, from);
                    let x = std::mem::take(&mut want[from]);
                    want[k] = union_ranges(&want[k], &x);
                } else {
                    let mut r = Vec::new();
                    let mut a = rng.below(600) as u32;
                    for _ in 0..rng.below(6) {
                        let b = a + rng.below(9) as u32;
                        r.push((a, b));
                        a = b + 2 + rng.below(40) as u32;
                    }
                    lists.insert(k, &r);
                    want[k] = union_ranges(&want[k], &r);
                }
                for (k, w) in want.iter().enumerate() { assert_eq!(lists.of(k), w, "round {round}, op {op}, list {k}"); }
                assert_eq!(lists.live_ranges, want.iter().map(Vec::len).sum::<usize>());
                assert!(lists.seg.len() <= seg.max(4 * (live + 5).max(64)), "round {round}, op {op}");
                compacted += (lists.seg.len() < seg) as usize;
            }
            let k = lists.push(&[(3, 4)]);
            assert_eq!((k, lists.of(k)), (N, &[(3, 4)][..]));
        }
        assert!(compacted > 0);
        // (the largest range there is touches nothing past it)
        lists.reset(1);
        for r in [(5, 7), (0, u32::MAX), (9, 9)] { lists.insert(0, &[r]); }
        assert_eq!(lists.of(0), [(0, u32::MAX)]);
    }

    /// The union so far moves into the next list each time: the buffer stays linear in the ranges.
    #[test]
    fn chained_absorbs_keep_the_range_buffer_linear() {
        const N: usize = 10_000;
        let mut lists = RangeLists::default();
        for down in [false, true] {
            let one = |k: usize| { let p = 4 * if down { N - k } else { k } as u32; [(p, p + 1)] };
            lists.reset(N);
            for k in 0..N { lists.insert(k, &one(k)); }
            let mut want = one(0).to_vec();
            let mut peak = lists.seg.len();
            for k in 1..N {
                lists.absorb(k, k - 1);
                peak = peak.max(lists.seg.len());
                if k < 200 {
                    want = union_ranges(&want, &one(k));
                    assert_eq!(lists.of(k), want);
                } else {
                    want.extend(one(k));
                }
            }
            want.sort_unstable();
            assert_eq!(lists.of(N - 1), want);
            assert!((0..N - 1).all(|k| lists.of(k).is_empty()));
            assert!(peak <= 4 * (N + 1) && lists.live_ranges == N, "{peak} ranges of room");
        }
    }

    #[test]
    fn a_trace_filter_holds_for_its_scope_on_its_thread() {
        let named = |n: &str| Func::new(n.into(), 0);
        let (a, b) = (named("crate::first"), named("crate::second"));
        // (reads the environment: what follows holds after that too)
        let before = (trace_on(&a), trace_on(&b));
        assert!(RA_TRACE_ENV.get().is_some());
        with_trace_filter("first", || {
            assert_eq!((trace_on(&a), trace_on(&b)), (true, false));
            with_trace_filter("second", || assert_eq!((trace_on(&a), trace_on(&b)), (false, true)));
            assert_eq!((trace_on(&a), trace_on(&b)), (true, false));
            std::thread::scope(|s| s.spawn(|| assert_eq!((trace_on(&a), trace_on(&b)), before)).join().unwrap());
        });
        assert_eq!((trace_on(&a), trace_on(&b)), before);
        let caught = std::panic::catch_unwind(|| with_trace_filter("first", || std::panic::resume_unwind(Box::new(()))));
        assert!(caught.is_err());
        assert_eq!((trace_on(&a), trace_on(&b)), before);
    }

    #[test]
    fn repeated_affinities_keep_source_order_for_sums_and_partner_order_for_ties() {
        let mut f = Func::new("affinity_sums".into(), 0);
        let (a, b, c) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for (u, v) in [(c, a), (a, b), (a, c), (c, a)] {
            let k = f.block();
            f.blocks.at_mut(k as usize).push(Inst::Mov(u, v), 0);
        }
        // Adding the two unit weights together first would break the tie.
        let w = 16_777_216f32;
        let mut aff = Aff::default();
        affinities(&f, &[true; 4], &[0, 6, 12, 18], &Ranges::default(), &[w, w, 1.0, 1.0], &mut Vec::new(), &mut aff);
        assert_eq!(aff.of(a.0), &[(b.0, w), (c.0, w)]);
        assert_eq!(aff.of(b.0), &[(a.0, w)]);
        assert_eq!(aff.of(c.0), &[(a.0, w)]);
    }

    #[test]
    fn equal_copies_dedup_and_affinities_order_exact() {
        const N: usize = 1500;
        let mut f = Func::new("e1_casts".into(), 0);
        let source = f.vreg(Cls::I);
        f.params.push(source.into());
        f.block();
        let mut weights = vec![1.0];
        let mut starts = vec![0];
        let mut pieces = vec![(0, 0); N + 1];
        // Mutually exclusive arms each end the source's lifetime with a cast.
        // Tied weights have to keep their ascending partner-vreg order.
        let mut targets = Vec::new();
        for i in 0..N {
            let b = f.block();
            let d = f.vreg(Cls::I);
            let start = 4 + 6 * i as u32;
            starts.push(start);
            targets.push(b);
            f.blocks.at_mut(b as usize).push(Inst::Conv(Conv::IntToInt(IntTy { bits: 8, signed: false }), d, source), 0);
            f.blocks[b as usize].term = Term::Ret1(d);
            weights.push(1.0 + (i % 5) as f32);
            pieces[i + 1] = (start, start + 1);
        }
        f.blocks[0].term = Term::Switch(source, f.ops.new_switch(SwitchTable::new(0, targets, 1)));
        let mut off = vec![0, pieces.len() as u32];
        off.resize(N + 2, pieces.len() as u32);
        let ranges = Ranges { r: pieces, off };
        let mut aff = Aff::default();
        affinities(&f, &vec![true; N + 1], &starts, &ranges, &weights, &mut Vec::new(), &mut aff);
        let mut expected = (1..=N as u32).map(|d| (d, weights[d as usize])).collect::<Vec<_>>();
        expected.sort_by(|a, b| b.1.total_cmp(&a.1));
        assert_eq!(aff.of(source.0), &expected);
        let mut pairs = Vec::new();
        let keys = add_equal_pairs(&mut pairs, &aff, vec![(2.0, 1, 2), (5.0, 0, 2), (7.0, 1, 2), (4.0, 1, 3)]);
        assert_eq!(keys, vec![(0, 2), (1, 2), (1, 3)]);
        assert_eq!(pairs, vec![(2.0, 1, 2), (4.0, 1, 3)]);
    }

    fn test_config(options: &relax_session::Options) -> RegConfig {
        #[cfg(target_arch = "aarch64")]
        { let _ = options; crate::arm64::reg_config() }
        #[cfg(not(target_arch = "aarch64"))]
        { crate::x64::reg_config(options) }
    }

    #[test]
    fn baseline_saves_only_live_values_across_a_join() {
        let o = relax_session::Options::default();
        let mut cfg = test_config(&o);
        cfg.int_caller = vec![1, 2];
        cfg.int_callee.clear();
        cfg.clobbers = None;
        let mut f = Func::new("save_at_join".into(), 0);
        f.set_baseline(true);
        let (p, x) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.push(p.into());
        f.push_ret(Cls::I);
        for term in [Term::Branch(p, 1, 2), Term::Jump(2), Term::Ret1(x)] {
            let b = f.block() as usize;
            f.blocks[b].term = term;
        }
        f.blocks.at_mut(1).push(Inst::Iconst(x, 1), 0);
        // Only one predecessor defines x. The call crosses its interval,
        // but the next definition kills that value on every path.
        let word = IntTy { bits: 64, signed: false };
        f.blocks.at_mut(2).set_insts(vec![f.ops.call(Callee::Fn(7), [], []), Inst::IBin(IOp::Add, word, x, p, p)], 0);
        f.verify().unwrap();
        let al = allocate_baseline(&o, &f, &cfg, false);
        let pos = al.inst_pos(2, 0);
        assert!(al.saves.get(&pos).unwrap().iter().any(|&(v, _)| v == p));
        assert!(!al.saves.get(&pos).unwrap().iter().any(|&(v, _)| v == x));
        check_or_fail(&o, &f, &cfg, &al, false).unwrap();
    }

    #[test]
    fn static_cold_sinking_keeps_loop_boundaries() {
        let mut f = Func::new("static_cold".into(), 0);
        let c = f.vreg(Cls::I);
        f.params.push(c.into());
        for term in [Term::Branch(c, 1, 2), Term::Jump(4), Term::Branch(c, 3, 5), Term::Jump(2), Term::Unreachable, Term::Ret0] {
            let b = f.block() as usize;
            f.blocks.set_count(b, 0.0);
            f.blocks[b].term = term;
        }
        let mut o = relax_session::Options::default();
        let freq = [1.0, 0.01, 0.0, 0.0, 0.02, 0.0];
        let (g, moved) = sink_cold_blocks(&o, &f, Some(&freq)).unwrap();
        g.verify().unwrap();
        assert_eq!(moved.unwrap(), [1.0, 0.0, 0.0, 0.0, 0.01, 0.02]);
        assert!(matches!(g.blocks[0].term, Term::Branch(_, 4, 1)));
        assert!(matches!(g.blocks[1].term, Term::Branch(_, 2, 3)));
        assert!(matches!(g.blocks[2].term, Term::Jump(1)));
        assert!(matches!(g.blocks[3].term, any_ret!()));
        assert!(matches!(g.blocks[4].term, Term::Jump(5)));
        assert!(matches!(g.blocks[5].term, Term::Unreachable));
        assert!(sink_cold_blocks(&o, &f, None).is_some());
        o.opt.push("-coldout".into());
        assert!(sink_cold_blocks(&o, &f, Some(&freq)).is_none());
    }

    #[test]
    fn float_def_window_requires_a_free_register_for_the_whole_segment() {
        let mut o = relax_session::Options::default();
        o.target = "x86_64-unknown-linux-gnu".into();
        let mut cfg = test_config(&o);
        cfg.float_windows = true;
        cfg.flt_callee.clear();
        cfg.clobbers = Some(|_, _, i| if matches!(i, Inst::Fence(..)) { u64::MAX << 32 } else { 0 });
        for (cls, mem) in [(Cls::F32, Mem::F32), (Cls::F64, Mem::F64)] {
            let mut f = Func::new("float_def".into(), 0);
            let (base, x) = (f.vreg(Cls::I), f.vreg(cls));
            f.params.push(base.into());
            f.block();
            f.blocks.at_mut(0).set_insts(vec![
                Inst::Load(mem, x, base, 0), Inst::Store(mem, base, 8, x),
                Inst::Load(mem, x, base, 16), Inst::Fence(AtomOrd::SeqCst, false), Inst::Store(mem, base, 24, x),
            ], 0);
            f.blocks[0].term = Term::Ret0;
            f.verify().unwrap();
            cfg.flt_caller = vec![1];
            let (g, al, _) = allocate_split(&o, &f, &cfg, true, None);
            let g = g.expect("only the second lifetime crosses the clobber");
            g.verify().unwrap();
            let Inst::Load(_, piece, ..) = g.blocks.insts(0)[0] else { panic!() };
            assert_eq!(al.loc[piece.0 as usize], Loc::Flt(1));
            assert!(matches!(al.loc[x.0 as usize], Loc::Stack(_)));
            check_or_fail(&o, &g, &cfg, &al, true).unwrap();
            let mut off = o.clone();
            off.opt.push("-fdefwin".into());
            assert!(allocate_split(&off, &f, &cfg, true, None).0.is_none());
            cfg.flt_caller = vec![18];
            assert!(allocate_split(&o, &f, &cfg, true, None).0.is_none());
        }
    }

    #[test]
    fn float_copy_uses_successor_liveness() {
        let o = relax_session::Options::default();
        let mut cfg = test_config(&o);
        cfg.float_windows = true;
        cfg.flt_caller = vec![1];
        cfg.flt_callee.clear();
        cfg.clobbers = Some(|_, _, i| if matches!(i, Inst::Fence(..)) { 1 << 33 } else { 0 });
        let mut f = Func::new("float_copy".into(), 0);
        let (base, x, c) = (f.vreg(Cls::I), f.vreg(Cls::F64), f.vreg(Cls::F64));
        f.params.push(base.into());
        f.push_ret(Cls::F64);
        f.block();
        f.block();
        f.blocks.at_mut(0).set_insts(vec![
            Inst::Load(Mem::F64, x, base, 0), Inst::Fence(AtomOrd::SeqCst, false),
            Inst::Mov(c, x), Inst::Store(Mem::F64, base, 8, x),
        ], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].term = Term::Ret1(c);
        f.verify().unwrap();
        let al = allocate(&o, &f, &cfg);
        check_or_fail(&o, &f, &cfg, &al, true).unwrap();
        assert!(matches!(al.loc[x.0 as usize], Loc::Stack(_)));
        assert_eq!(al.loc[c.0 as usize], Loc::Flt(1));
        let p = al.inst_pos(0, 3);
        assert_eq!(al.copy_reg.get(&(p, x.0)), Some(1));
        assert!(al.chained.contains(&(x.0, p, p, 1)));
        for flag in ["-copycache", "-copyliveout", "-fcopy", "-copyreuse"] {
            let mut off = o.clone();
            off.opt.push(flag.into());
            let other = allocate(&off, &f, &cfg);
            assert_eq!(other.copy_reg.contains_key(&(p, x.0)), flag == "-copycache", "{flag}");
        }
    }

    fn indirect_loop(c_abi: bool) -> (Func, VReg) {
        let mut f = Func::new("e1_indirect".into(), 0);
        let fp = f.vreg(Cls::I);
        f.params.push(fp.into());
        for _ in 0..3 { f.block(); }
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].term = Term::Branch(fp, 1, 2);
        let callee = if c_abi {
            let sig = f.ops.new_csig(CSig {
                conv: CConv::Host, args: Vec::new(), ret: None, n_fixed: u32::MAX,
                ret_narrow: None, unwinds: false, math: false,
            });
            Callee::CIndirect(fp, sig)
        } else {
            Callee::Indirect(fp)
        };
        let call = f.ops.call(callee, [], []);
        f.blocks.at_mut(2).push(call, 0);
        f.blocks[2].term = Term::Jump(1);
        (f, fp)
    }

    #[test]
    fn loop_constants_share_definitions_and_keep_source_positions() {
        let (mut f, p) = indirect_loop(false);
        let (a, b) = (f.vreg(Cls::F64), f.vreg(Cls::F64));
        let (v, sum) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.blocks.at_mut(1).replace(&vec![
            Inst::Fconst(a, 42, true), Inst::IBinI(IOp::Add, U64, sum, p, 42),
            Inst::Fconst(b, 42, true), Inst::Iconst(v, 42), Inst::Store(Mem::F64, sum, 0, b),
        ], &vec![1, 2, 3, 4, 5]);
        f.blocks[1].term = Term::Branch(v, 1, 2);
        f.verify().unwrap();
        let mut cur = std::borrow::Cow::Borrowed(&f);
        hoist_loop_consts_cow(&mut cur, &|_| false, true, true, None);
        cur.verify().unwrap();
        let [Inst::Iconst(c, 42), Inst::Fconst(d, 42, true)] = &cur.blocks.insts(0)[..] else { panic!() };
        assert_eq!(*d, a);
        assert!(matches!(cur.blocks.insts(1)[..], [Inst::IBin(.., x), Inst::Store(.., y)] if x == *c && y == a));
        assert!(matches!(cur.blocks[1].term, Term::Branch(x, ..) if x == *c));
        assert_eq!(cur.blocks.pos(1), [2, 5]);
    }

    #[test]
    fn pool_linear_scan_only_for_forward_leaves() {
        let o = relax_session::Options::default();
        let cfg = test_config(&o);
        let mut f = Func::new("leaf".into(), 0);
        let p = f.vreg(Cls::I);
        f.params.push(p.into());
        f.push_ret(Cls::I);
        for term in [Term::Jump(1), Term::Ret1(p)] {
            let b = f.block() as usize;
            f.blocks[b].term = term;
        }
        f.vregs.resize(48, Cls::I.into());
        f.verify().unwrap();
        let mode = |f: &Func| allocation_mode(f, true, true);
        assert_eq!(mode(&f), Mode::Linear);
        let (g, al, _) = allocate_mode(&o, &f, &cfg, mode(&f), Some(&[1.0, 1.0]));
        assert!(g.is_none());
        check_or_fail(&o, &f, &cfg, &al, true).unwrap();
        if let Some(&arg) = cfg.abi_arg_int.first().filter(|r| cfg.int_caller.contains(r)) {
            assert_eq!(al.loc[p.0 as usize], Loc::Reg(arg));
        }
        assert_eq!(allocation_mode(&f, true, false), Mode::Split);
        assert_eq!(allocation_mode(&f, false, true), Mode::Quick);
        f.blocks[0].term = Term::Jump(0);
        assert_eq!(mode(&f), Mode::Split);
        f.blocks[0].term = Term::Jump(1);
        let call = f.ops.call(Callee::Fn(1), [], []);
        f.blocks.at_mut(0).push(call, 0);
        assert_eq!(mode(&f), Mode::Split);
        f.blocks.at_mut(0).clear();
        f.vreg(Cls::I);
        assert_eq!(mode(&f), Mode::Split);
    }

    /// Pads `f` with short-lived values in its entry block to `nv` values in all.
    fn pad_to(f: &mut Func, nv: usize) {
        let p = f.params[0].vreg;
        while f.vregs.len() < nv {
            let t = f.vreg(Cls::I);
            f.blocks.at_mut(0).splice(0..0, [Inst::Load(Mem::Int(8, false), t, p, 0), Inst::Store(Mem::Int(8, false), p, 8, t)], 0);
        }
    }

    #[test]
    fn large_pool_bodies_split_only_with_a_loop() {
        let mode = |f: &Func| allocation_mode(f, true, true);
        let mut f = Func::new("large".into(), 0);
        let c = f.vreg(Cls::I);
        f.set_params([c]);
        for t in [Term::Branch(c, 1, 2), Term::Jump(2), Term::Ret0] {
            let b = f.block() as usize;
            f.blocks[b].term = t;
        }
        f.vregs.resize(LARGE_VREGS, Cls::I.into());
        assert_eq!(mode(&f), Mode::Split);
        f.vreg(Cls::I);
        assert_eq!(mode(&f), Mode::Single, "no loop");
        assert_eq!(allocation_mode(&f, true, false), Mode::Split);
        f.blocks[1].term = Term::Branch(c, 1, 2);
        assert_eq!(mode(&f), Mode::Split, "a loop");
        f.vregs.resize(8 * LARGE_VREGS, Cls::I.into());
        assert_eq!(mode(&f), Mode::Split);
    }

    /// Two loops one after the other, each reading its own values. All of them live through both.
    fn two_loops(each: usize) -> Func {
        let mut f = Func::new("two_loops".into(), 0);
        let (p, acc, c) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([p]);
        f.push_ret(Cls::I);
        let vals: Vec<VReg> = (0..2 * each).map(|_| f.vreg(Cls::I)).collect();
        let add = |vs: &[VReg]| vs.iter().map(|&v| Inst::IBin(IOp::Add, U64, acc, acc, v)).collect::<Vec<_>>();
        let mut entry: Vec<Inst> = vals.iter().enumerate().map(|(k, &v)| Inst::Load(Mem::Int(8, false), v, p, 8 * k as i32)).collect();
        entry.push(Inst::Iconst(acc, 0));
        let body = |vs: &[VReg]| {
            let mut b = add(vs);
            b.push(Inst::ICmpI(Cond::Lt, false, c, acc, 1000));
            b
        };
        for (insts, term) in [
            (entry, Term::Jump(1)), (body(&vals[..each]), Term::Branch(c, 1, 2)), (vec![], Term::Jump(3)),
            (body(&vals[each..]), Term::Branch(c, 3, 4)), (add(&vals), Term::Ret1(acc)),
        ] {
            let b = f.block() as usize;
            f.blocks.at_mut(b).set_insts(insts, 0);
            f.blocks[b].term = term;
        }
        f
    }

    /// Operands in loops that the allocation left in a stack slot.
    fn loop_slot_reads(f: &Func, al: &Alloc) -> usize {
        let depth = loop_depths(f, &reachable(f));
        let mut n = 0;
        for bi in (0..f.blocks.len()).filter(|&b| depth[b] != 0) {
            let mut read = |v: VReg| n += matches!(al.loc[v.0 as usize], Loc::Stack(_)) as usize;
            for i in f.blocks.insts(bi) { for_uses(&f.ops, i, &mut read); }
            f.blocks[bi].term.for_uses(&f.ops, &mut read);
        }
        n
    }

    #[test]
    fn large_pool_loops_keep_their_values_in_registers() {
        let mut o = relax_session::Options::default();
        o.opt.push("+checkra".into());
        let mut off = o.clone();
        off.opt.push("-largeloopsplit".into());
        let mut cfg = test_config(&o);
        cfg.int_caller.truncate(7);
        cfg.int_callee.clear();
        let mut f = two_loops(4);
        pad_to(&mut f, LARGE_VREGS + 1);
        f.verify().unwrap();
        let freq = [0.125, 1.0, 0.125, 1.0, 0.125];
        let run = |o: &relax_session::Options, mode| {
            let (g, al, fr) = allocate_mode(o, &f, &cfg, mode, Some(&freq));
            let h = g.as_ref().unwrap_or(&f);
            h.verify().unwrap();
            assert!(fr.is_none_or(|fr| fr.len() == h.blocks.len()));
            check_or_fail(o, h, &cfg, &al, true).unwrap();
            (g.is_some(), loop_slot_reads(h, &al), allocation_signature(&al))
        };
        let mode = allocation_mode(&f, true, true);
        let (split, once) = (run(&o, mode), run(&o, Mode::Single));
        assert!(split.0 && !once.0);
        assert!(once.1 > 0, "the single placement spills in the loops");
        assert_eq!(split.1, 0, "{} before", once.1);
        assert_eq!(run(&off, mode), once);
    }

    /// Large bodies of every loop shape, each split and checked under few and all registers.
    #[test]
    fn large_pool_loops_of_any_shape_allocate_soundly() {
        let mut o = relax_session::Options::default();
        o.opt.push("+checkra".into());
        // blocks 1.. of `terms` each read four of the values that live through the whole body
        let shape = |terms: &dyn Fn(VReg) -> Vec<Term>, call_in: Option<usize>, nv: usize| {
            let mut f = Func::new("shape".into(), 0);
            let (p, acc, c) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([p]);
            f.push_ret(Cls::I);
            let vals: Vec<VReg> = (0..12).map(|_| f.vreg(Cls::I)).collect();
            let terms = terms(c);
            let last = terms.len() - 1;
            for (bi, term) in terms.into_iter().enumerate() {
                let b = f.block() as usize;
                let mut insts: Vec<Inst> = if bi == 0 {
                    vals.iter().enumerate().map(|(k, &v)| Inst::Load(Mem::Int(8, false), v, p, 8 * k as i32)).chain([Inst::Iconst(acc, 0)]).collect()
                } else {
                    let n = if bi == last { 12 } else { 4 };
                    (0..n).map(|k| Inst::IBin(IOp::Add, U64, acc, acc, vals[(3 * bi + k) % 12])).collect()
                };
                insts.push(Inst::IBinI(IOp::Add, U64, vals[bi % 12], vals[bi % 12], 1));
                insts.push(Inst::ICmpI(Cond::Lt, false, c, acc, 1000));
                if call_in == Some(bi) { insts.push(f.ops.call(Callee::Fn(1), [acc], [])); }
                f.blocks.at_mut(b).set_insts(insts, 0);
                f.blocks[b].term = if matches!(term, Term::Ret0) { Term::Ret1(acc) } else { term };
            }
            pad_to(&mut f, nv);
            f.verify().unwrap();
            f
        };
        let nested = |c| vec![Term::Jump(1), Term::Jump(2), Term::Jump(3), Term::Branch(c, 3, 4), Term::Branch(c, 2, 5), Term::Branch(c, 1, 6), Term::Ret0];
        let exits = |c| vec![Term::Jump(1), Term::Branch(c, 2, 5), Term::Branch(c, 3, 4), Term::Branch(c, 1, 5), Term::Jump(5), Term::Ret0];
        let irreducible = |c| vec![Term::Branch(c, 1, 2), Term::Jump(2), Term::Branch(c, 1, 3), Term::Branch(c, 3, 4), Term::Ret0];
        let unwind = |c| vec![Term::Jump(1), Term::Invoke(2, 4), Term::Branch(c, 1, 3), Term::Ret0, Term::Ret0];
        let bodies = [
            shape(&nested, None, LARGE_VREGS + 1), shape(&exits, None, LARGE_VREGS + 1),
            shape(&irreducible, None, LARGE_VREGS + 1), shape(&unwind, Some(1), LARGE_VREGS + 1),
            shape(&nested, Some(4), 4 * LARGE_VREGS), mixed_func(7, 60, 80, 24), mixed_func(8, 90, 90, 40),
        ];
        let mut splits = 0;
        for (k, f) in bodies.iter().enumerate() {
            assert!(f.vregs.len() > LARGE_VREGS, "body {k}: {} values", f.vregs.len());
            assert_eq!(allocation_mode(f, true, true), Mode::Split, "body {k}");
            // one block that is not expected to run
            let freq: Vec<f32> = (0..f.blocks.len()).map(|b| if b == 4 { 0.0 } else { 1.0 }).collect();
            for (regs, fr) in [(5, None), (5, Some(&freq[..])), (64, Some(&freq[..]))] {
                let mut cfg = test_config(&o);
                cfg.int_caller.truncate(regs);
                if regs < 64 { cfg.int_callee.clear(); }
                let (g, al, _) = allocate_mode(&o, f, &cfg, Mode::Split, fr);
                let h = g.as_ref().unwrap_or(f);
                h.verify().unwrap();
                check_or_fail(&o, h, &cfg, &al, true).unwrap_or_else(|e| panic!("body {k}, {regs} registers: {e}"));
                splits += g.is_some() as usize;
            }
        }
        assert!(splits >= bodies.len(), "{splits} splits");
    }

    /// Cold deopt/guard exits annotated with block counts (e.g. `js_jit` `0.0001` vs `1.0`)
    /// keep their direct 10,000:1 weighting in register allocation.
    #[test]
    fn block_weights_preserve_direct_cold_exit_counts() {
        let o = relax_session::Options::default();
        let mut f = Func::new("js_cold_exit".into(), 0);
        let c = f.vreg(Cls::I);
        f.params.push(c.into());
        f.push_ret(Cls::I);
        let (b0, b1, b2) = (f.block() as usize, f.block() as usize, f.block() as usize);
        f.blocks[b0].term = Term::Branch(c, b1 as u32, b2 as u32);
        f.blocks[b1].term = Term::Ret1(c);
        f.blocks[b2].term = Term::Ret1(c);
        f.blocks.set_count(b2, 0.0001);
        let reach = [true, true, true];
        let depth = [0, 0, 0];
        let freq = [1.0, 1.0, 0.0001];
        let wts = block_weights(&o, &f, &reach, Some(&freq), &depth);
        assert_eq!(wts, freq);
    }

    /// A loop's arm with frequency 0 (`Vec::grow_one`) takes no register from what the hot path
    /// reads: only the arm saves around its call.
    #[test]
    fn loop_values_keep_registers_across_a_call_not_expected_to_run() {
        let o = relax_session::Options::default();
        let mut cfg = test_config(&o);
        cfg.int_callee.truncate(2);
        // b1: the loop's hot body and test, b2: the arm that calls, b3: the latch, b4: out
        let mut f = Func::new("cold_arm".into(), 0);
        let held: Vec<VReg> = (0..5).map(|_| f.vreg(Cls::I)).collect();
        let c = f.vreg(Cls::I);
        f.set_params(held.iter().copied().chain([c]).collect::<Vec<_>>());
        for _ in 0..5 { f.block(); }
        f.blocks[0].term = Term::Jump(1);
        for &v in &held { f.blocks.at_mut(1).push(Inst::IBinI(IOp::Add, U64, v, v, 1), 0); }
        f.blocks[1].term = Term::Branch(c, 2, 3);
        let call = f.ops.call(Callee::Fn(1), [], []);
        f.blocks.at_mut(2).push(call, 0);
        f.blocks[2].term = Term::Jump(3);
        f.blocks[3].term = Term::Branch(c, 1, 4);
        f.blocks[4].term = Term::Ret0;
        f.verify().unwrap();
        let freq = [0.125, 1.0, 0.0, 1.0, 0.125];
        let (g, al, _) = allocate_mode(&o, &f, &cfg, allocation_mode(&f, true, true), Some(&freq));
        let g = g.expect("the values across the arm's call are split");
        check_or_fail(&o, &g, &cfg, &al, true).unwrap();
        for &v in &held {
            assert!(matches!(al.loc[v.0 as usize], Loc::Reg(_)), "v{} {:?}", v.0, al.loc[v.0 as usize]);
        }
        assert_eq!(g.blocks.insts(1), f.blocks.insts(1), "the hot body has no copies");
        assert!(g.blocks.insts(2).len() > 1, "the arm saves and restores");
    }

    #[test]
    fn loop_spills_that_all_revert_keep_the_original_allocation() {
        let o = relax_session::Options::default();
        let mut cfg = test_config(&o);
        cfg.int_caller.clear();
        cfg.int_callee.clear();
        let (f, fp) = indirect_loop(false);
        let mut first = place_vregs(&o, &f, &cfg, true, None, None, None, None, None);
        assert!(matches!(first.loc[fp.0 as usize], Loc::Stack(_)));
        let split = split_loops(&f, &[true], false, None, &mut first);
        assert!(split.is_some_and(|s| s.func.vregs.len() > f.vregs.len()));
        let (changed, al, _) = allocate_split_loops(&o, &f, first, &cfg, None, None);
        assert!(changed.is_none(), "no loop piece can get a register");
        check_or_fail(&o, &f, &cfg, &al, true).unwrap();
        let fresh = allocate_with(&o, &f, &cfg, true, None);
        assert_eq!(allocation_signature(&al), allocation_signature(&fresh));

        // values that live on through a long chain of blocks keep their few intervals
        let (mut f, _) = indirect_loop(false);
        let held: Vec<VReg> = (0..32).map(|_| f.vreg(Cls::I)).collect();
        for &v in &held { f.params.push(v.into()); f.push_ret(Cls::I); }
        for b in 3..200 { f.block(); f.blocks[b - 1].term = Term::Jump(b as u32); }
        f.blocks[1].term = Term::Branch(VReg(0), 2, 3);
        f.blocks[2].term = Term::Jump(1);
        f.blocks[199].term = f.ops.ret(held);
        f.verify().unwrap();
        let first = place_vregs(&o, &f, &cfg, true, None, None, None, None, None);
        let intervals = first.ranges.r.len();
        assert!(intervals <= 3 * f.vregs.len(), "{intervals} intervals");
        KEPT_INTERVALS.with(|n| n.set(0));
        assert!(allocate_split_loops(&o, &f, first, &cfg, None, None).0.is_none());
        assert_eq!(KEPT_INTERVALS.with(|n| n.get()), intervals);
    }

    /// A loop that spills an integer and a float: each kind of register is freed for its own value.
    #[test]
    fn a_loop_frees_registers_of_the_kind_its_values_need() {
        let o = relax_session::Options::default();
        let cfg = test_config(&o);
        let mut f = Func::new("kinds".into(), 0);
        let (p, c, i, x) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::F64));
        let held: Vec<VReg> = [Cls::I, Cls::I, Cls::F64, Cls::F64].into_iter().map(|cls| f.vreg(cls)).collect();
        f.set_params([p, c]);
        let load = |k: usize, v: VReg, mem| Inst::Load(mem, v, p, 8 * k as i32);
        let int = Mem::Int(8, false);
        let entry = vec![load(0, i, int), load(1, x, Mem::F64), load(2, held[0], int), load(3, held[1], int), load(4, held[2], Mem::F64), load(5, held[3], Mem::F64)];
        let end = held.iter().enumerate().map(|(k, &v)| Inst::Store(if k < 2 { int } else { Mem::F64 }, p, 8 * k as i32, v)).collect();
        for (insts, term) in [
            (entry, Term::Jump(1)),
            (vec![Inst::Store(int, p, 64, i), Inst::Store(Mem::F64, p, 72, x)], Term::Branch(c, 1, 2)),
            (end, Term::Ret0),
        ] {
            let b = f.block() as usize;
            f.blocks.at_mut(b).set_insts(insts, 0);
            f.blocks[b].term = term;
        }
        f.verify().unwrap();
        for (loop_values, want) in [(vec![i, x], [1, 1]), (vec![i], [1, 0]), (vec![x], [0, 1])] {
            let mut first = place_vregs(&o, &f, &cfg, true, None, None, None, None, None);
            let mut spilled = vec![false; f.vregs.len()];
            for (k, &v) in loop_values.iter().enumerate() {
                spilled[v.0 as usize] = true;
                first.loc[v.0 as usize] = Loc::Stack(8 * k as i32);
            }
            let s = split_loops(&f, &spilled, true, None, &mut first).unwrap();
            let count = |flt| (0..s.through.len()).filter(|&v| s.through[v] && in_float_reg(s.func.vregs[v].cls()) == flt).count();
            assert_eq!([count(false), count(true)], want, "{loop_values:?}");
        }
    }

    /// A loop whose only spilled value is a vector live across a call: no callee-saved float register
    /// it passes through helps, so the passed-through piece goes back with it and no block is added.
    #[test]
    fn passed_through_values_stay_put_when_no_loop_value_gets_a_register() {
        let o = relax_session::Options::default();
        let mut cfg = test_config(&o);
        cfg.flt_caller.clear();
        cfg.flt_callee = vec![8];
        let mut f = Func::new("orphans".into(), 0);
        let (p, c, x, held) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::V128), f.vreg(Cls::F64));
        f.set_params([p, c]);
        let call = f.ops.call(Callee::Fn(1), [], []);
        for (insts, term) in [
            (vec![Inst::VLoad(x, p, 0), Inst::Load(Mem::F64, held, p, 16)], Term::Branch(c, 1, 2)),
            (vec![call, Inst::VStore(p, 32, x), Inst::VLoad(x, p, 48)], Term::Branch(c, 1, 2)),
            (std::iter::once(Inst::VStore(p, 0, x)).chain((2..22).map(|k| Inst::Store(Mem::F64, p, 8 * k, held))).collect(), Term::Ret0),
        ] {
            let b = f.block() as usize;
            f.blocks.at_mut(b).set_insts(insts, 0);
            f.blocks[b].term = term;
        }
        f.verify().unwrap();
        let mut first = place_vregs(&o, &f, &cfg, true, None, None, None, None, None);
        let spilled: Vec<bool> = first.loc.iter().map(|l| matches!(l, Loc::Stack(_))).collect();
        assert!(spilled[x.0 as usize] && matches!(first.loc[held.0 as usize], Loc::Flt(_)));
        let s = split_loops(&f, &spilled, true, None, &mut first).unwrap();
        assert_eq!(s.through[f.vregs.len()..].iter().filter(|t| **t).count(), 1, "the held value");
        assert_eq!(s.made.iter().filter(|m| **m).count(), 2, "an entry and an exit block");

        // every piece renamed back: the made blocks go, and the function is the original again
        let (mut g, mut made) = (s.func, s.made);
        for bi in 0..g.blocks.len() {
            let mut b = g.blocks.at_mut(bi);
            for i in b.insts_mut().iter_mut() {
                i.vregs_mut(&mut g.ops, |r| r.0 = origin_root(&s.origin, r.0));
            }
            b.term.vregs_mut(&mut g.ops, |r| r.0 = origin_root(&s.origin, r.0));
            b.retain(|_, i| !matches!(i, Inst::Mov(d, s2) if d == s2));
        }
        assert!(drop_empty_made_blocks(&mut g, &mut made, None));
        assert_eq!(made, [false; 3]);
        for b in 0..3 {
            assert_eq!((g.blocks.insts(b), g.blocks[b].term), (f.blocks.insts(b), f.blocks[b].term));
        }

        let (changed, al, _) = allocate_split_loops(&o, &f, first, &cfg, None, None);
        assert!(changed.is_none());
        check_or_fail(&o, &f, &cfg, &al, true).unwrap();
        assert_eq!(allocation_signature(&al), allocation_signature(&allocate_with(&o, &f, &cfg, true, None)));
    }

    /// A loop piece competes with the references of its loop, not with its original's few ones.
    #[test]
    fn a_loop_piece_is_placed_apart_from_its_original() {
        let o = relax_session::Options::default();
        let mut cfg = test_config(&o);
        cfg.int_caller.truncate(4);
        cfg.int_callee.clear();
        // `x` is defined long before the loop that reads it. `held` lives as long and has more
        // references than `x` outside the loop: it goes before `x` as a whole, after its piece.
        let mut f = Func::new("apart".into(), 0);
        let (p, c, x, held) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([p, c]);
        f.push_ret(Cls::I);
        for (insts, term) in [
            ([Inst::Load(Mem::Int(8, false), x, p, 0), Inst::Load(Mem::Int(8, false), held, p, 8)].into_iter()
                .chain((0..50).map(|k| Inst::Store(Mem::Int(8, false), p, 16 + 8 * k, c))).collect::<Vec<_>>(), Term::Jump(1)),
            (vec![Inst::IBin(IOp::Add, U64, p, p, x)], Term::Branch(c, 1, 2)),
            (vec![Inst::IBin(IOp::Add, U64, p, p, held); 20], Term::Ret1(p)),
        ] {
            let b = f.block() as usize;
            f.blocks.at_mut(b).set_insts(insts, 0);
            f.blocks[b].term = term;
        }
        f.verify().unwrap();
        let mut first = place_vregs(&o, &f, &cfg, true, None, None, None, None, None);
        let spilled: Vec<bool> = (0..f.vregs.len()).map(|v| v == x.0 as usize).collect();
        let s = split_loops(&f, &spilled, false, None, &mut first).unwrap();
        let piece = s.origin.iter().position(|&v| v == x.0).unwrap();
        cfg.int_caller.truncate(3);
        let LoopSplit { func: mut g, mut origin, mut through, .. } = s;
        // joined by their copy, then only through another value
        for temp in [false, true] {
            if temp {
                let t = g.vreg(Cls::I);
                origin.push(u32::MAX);
                through.push(false);
                let (b, k) = (0..g.blocks.len()).find_map(|b| {
                    g.blocks.insts(b).iter().position(|i| matches!(i, Inst::Mov(d, _) if d.0 as usize == piece)).map(|k| (b, k))
                }).unwrap();
                g.blocks.at_mut(b).splice(k..k + 1, [Inst::Mov(t, x), Inst::Mov(VReg(piece as u32), t)], 0);
                g.verify().unwrap();
            }
            let p2 = place_vregs(&o, &g, &cfg, true, None, Some(&through), None, Some(&origin), None);
            assert!(matches!(p2.loc[piece], Loc::Reg(_)), "through a temporary: {temp}, {:?}", p2.loc);
            p2.discard();
        }
    }

    /// A value only one arm of a dispatch loop reads is not worth the copies around the loop; one
    /// each iteration reads is.
    #[test]
    fn loops_split_only_values_an_iteration_is_likely_to_read() {
        let o = relax_session::Options::default();
        let cfg = test_config(&o);
        let mut f = Func::new("arms".into(), 0);
        let (key, every, rare) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([key, every, rare]);
        // b0 and b3 enter the loop b1 with the arms b4.., left to b2
        for _ in 0..12 { f.block(); }
        f.blocks[0].term = Term::Branch(key, 1, 3);
        f.blocks.at_mut(1).push(Inst::IBin(IOp::Add, U64, key, key, every), 0);
        f.blocks[1].term = Term::Switch(key, f.ops.new_switch(SwitchTable::new(0, (4..12).collect(), 2)));
        f.blocks[2].term = Term::Ret0;
        f.blocks[3].term = Term::Jump(1);
        for b in 4..12 { f.blocks[b].term = Term::Jump(1); }
        f.blocks.at_mut(4).push(Inst::IBinI(IOp::Add, U64, rare, rare, 1), 0);
        f.verify().unwrap();
        let mut hot = [0.125; 12];
        hot[1] = 1.0;
        // (the other arms are not expected to run)
        let mut only = hot;
        only[5..].fill(0.0);
        // entered next to never, and the arm that reads `rare` is not expected to run
        let mut extreme = hot;
        (extreme[0], extreme[3], extreme[4]) = (f32::from_bits(1), f32::from_bits(1), 0.0);
        for (fr, want) in [(None, vec![every.0]), (Some(&hot), vec![every.0]), (Some(&only), vec![every.0, rare.0]), (Some(&extreme), vec![every.0])] {
            let fr = fr.map(|x| &x[..]);
            let mut first = place_vregs(&o, &f, &cfg, true, fr, None, None, None, None);
            let s = split_loops(&f, &[false, true, true], false, fr, &mut first).unwrap();
            assert_eq!(&s.origin[3..], want, "{fr:?}");
            s.func.verify().unwrap();
            // both entries lead through the made block: it runs as often as they do together
            let made = s.made.iter().position(|m| *m).unwrap();
            assert_eq!(s.freq.map(|x| x[made]), fr.map(|fr| fr[0] + fr[3]));
        }
        assert!(split_pays(4.0, 1.0, 1.0));
        for (trips, refs) in [(f64::INFINITY, 0.0), (f64::NAN, 1.0), (4.0, f32::NAN)] {
            assert!(!split_pays(trips, refs, 1.0), "{trips} trips, {refs} references");
        }
    }

    thread_local! {
        /// splits given up as their placement cost no less than the first one, on this thread
        pub(super) static SPLITS_REFUSED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        /// intervals of the last first placement kept over its split, on this thread
        pub(super) static KEPT_INTERVALS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// `PlacedAlloc::into_graph` calls on this thread
        pub(super) static GRAPHS_CARRIED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    /// When only some loop pieces lose their register, the placement made again over the second
    /// one's graph facts is the one computed from nothing (RELAX_OPT=-cfgreuse), under the checker.
    #[test]
    fn placement_after_a_partial_rollback_matches_a_fresh_one() {
        // `n` values live through two nested loops; the inner one reads the first `hot` of them,
        // the outer one the others
        let nest = |n: usize, hot: usize| {
            let mut f = Func::new("rollback".into(), 0);
            let vals: Vec<VReg> = (0..n).map(|_| f.vreg(Cls::I)).collect();
            let (p, acc, c) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([p]);
            f.set_rets([Cls::I]);
            for _ in 0..5 { f.block(); }
            let mut entry: Vec<Inst> = vals.iter().enumerate().map(|(k, &v)| Inst::Load(Mem::Int(8, false), v, p, 8 * k as i32)).collect();
            entry.push(Inst::Iconst(acc, 0));
            let add = |vs: &[VReg]| vs.iter().map(|&v| Inst::IBin(IOp::Add, U64, acc, acc, v)).collect::<Vec<_>>();
            let mut inner = add(&vals[..hot]);
            inner.push(Inst::ICmpI(Cond::Lt, false, c, acc, 1000));
            let mut latch = add(&vals[hot..]);
            latch.push(Inst::ICmpI(Cond::Lt, false, c, acc, 9000));
            for (b, insts, term) in [
                (0, entry, Term::Jump(1)), (1, vec![], Term::Jump(2)), (2, inner, Term::Branch(c, 2, 3)),
                (3, latch, Term::Branch(c, 1, 4)), (4, add(&vals), Term::Ret1(acc)),
            ] {
                f.blocks.at_mut(b).set_insts(insts, 0);
                f.blocks[b].term = term;
            }
            f.verify().unwrap();
            f
        };
        let mut o = relax_session::Options::default();
        o.opt.extend(["-skipbackra".into(), "+checkra".into()]);
        let mut fresh = o.clone();
        fresh.opt.push("-cfgreuse".into());
        GRAPHS_CARRIED.with(|n| n.set(0));
        SPLITS_REFUSED.with(|n| n.set(0));
        for regs in 3..8 {
            let mut cfg = test_config(&o);
            cfg.int_caller.truncate(regs);
            cfg.int_callee.clear();
            for (n, hot) in [(4, 2), (6, 3), (8, 4), (8, 6), (10, 5), (12, 8), (16, 12)] {
                let f = nest(n, hot);
                for freq in [None, Some(&[0.01, 0.1, 1.0, 0.1, 0.01][..])] {
                    let run = |o: &relax_session::Options| {
                        KEPT_INTERVALS.with(|n| n.set(0));
                        let (g, al, fr) = allocate_split(o, &f, &cfg, true, freq);
                        check_or_fail(o, g.as_ref().unwrap_or(&f), &cfg, &al, true).unwrap();
                        if g.is_none() {
                            let once = allocate_with(o, &f, &cfg, true, freq);
                            assert_eq!(allocation_signature(&al), allocation_signature(&once), "the first placement is kept whole");
                            let kept = KEPT_INTERVALS.with(|n| n.replace(0));
                            if kept != 0 {
                                let first = place_vregs(o, &f, &cfg, true, freq, None, None, None, None);
                                assert_eq!(kept, first.ranges.r.len());
                                first.discard();
                            }
                        }
                        (g.map(|g| g.dump()), allocation_signature(&al), fr)
                    };
                    assert_eq!(run(&o), run(&fresh), "{regs} registers, {n} values, {hot} hot");
                }
            }
        }
        assert_ne!(GRAPHS_CARRIED.with(|n| n.get()), 0, "no case took back only some pieces");
        assert_ne!(SPLITS_REFUSED.with(|n| n.get()), 0, "no case cost more split");
    }

    /// The kept buffers `build_ranges` works in leave nothing of the previous function behind,
    /// and a giant one's do not stay on the thread.
    #[test]
    fn range_scratch_is_clean_and_bounded_between_functions() {
        let body = |n: usize| {
            let mut f = Func::new("scratch".into(), 0);
            let c = f.vreg(Cls::I);
            f.set_params([c]);
            for t in [Term::Jump(1), Term::Branch(c, 1, 2), Term::Ret0] {
                let b = f.block() as usize;
                f.blocks[b].term = t;
            }
            for _ in 0..n {
                let v = f.vreg(Cls::I);
                f.params.push(v.into());
                f.blocks.at_mut(1).push(Inst::Mov(c, v), 0);
            }
            f
        };
        let ranges = |f: &Func| {
            let reach = reachable(f);
            let tab = OpTab::new(f, &reach);
            let li = live_in_from_tab(f, &reach, &tab, None);
            let (mut starts, mut ends, mut pos) = (Vec::new(), Vec::new(), 0);
            for b in &f.blocks {
                starts.push(pos);
                pos += 2 * (b.insts.len() as u32 + 1);
                ends.push(pos);
                pos += 2;
            }
            let r = build_ranges(f, &reach, &tab, &starts, &ends, &li, None);
            (r.r, r.off)
        };
        let small = body(3);
        let fresh = std::thread::scope(|s| s.spawn(|| ranges(&small)).join().unwrap());
        assert_eq!(ranges(&small), fresh);
        ranges(&body(MAX_RETAIN_BYTES / 8 + 1));
        assert_eq!(ranges(&small), fresh);
        ra_scratch(|s| assert!(s.open.capacity() * 8 <= MAX_RETAIN_BYTES && s.arriving.capacity() * 4 <= MAX_RETAIN_BYTES));
    }

    #[test]
    fn proactive_cold_split_rewrites_indirect_target_without_arguments() {
        let o = relax_session::Options::default();
        let mut cfg = test_config(&o);
        cfg.int_callee.clear();
        let fr = [1.0, 1.0, 0.0];
        for c_abi in [false, true] {
            let (f, fp) = indirect_loop(c_abi);
            let ColdSplitOutcome::Split { func, cold_temp, pre } = split_cold_calls_proactive(&o, &f, &cfg, &fr) else {
                panic!("expected indirect target to split");
            };
            assert_ne!(func.used_features & IrFeature::ColdSplit.bit(), 0);
            let [Inst::Mov(t, src), call, Inst::Mov(dst, restored)] = func.blocks.insts(2) else {
                panic!("missing cold save/restore");
            };
            let CallRef { callee, args, rets, .. } = func.as_call(call).expect("the cold call");
            assert_eq!((*src, *dst, *restored), (fp, fp, *t));
            assert!(matches!(callee, Callee::Indirect(v) | Callee::CIndirect(v, _) if v == *t));
            assert!(cold_temp[t.0 as usize] && args.is_empty() && rets.is_empty());
            let placed = place_vregs(&o, &func, &cfg, true, Some(&fr), None, Some(&cold_temp), None, Some(pre));
            assert!(!ranges_meet(placed.ranges.of(fp.0), placed.ranges.of(t.0)));
            assert!(matches!(placed.loc[t.0 as usize], Loc::Stack(_)));
            check_or_fail(&o, &func, &cfg, &finalize_alloc(&o, placed, &cfg, true, None), true).unwrap();
        }
    }

    #[test]
    fn regalloc_cold_split_preserved_preanalysis_matches_fresh_checkra() {
        let mut o = relax_session::Options::default();
        o.opt.push("+checkra".into());
        let mut cfg = test_config(&o);
        cfg.int_callee.clear();
        let fr = [1.0, 1.0, 0.0];
        let (mut f, v) = indirect_loop(false);
        let u = f.vreg(Cls::I);
        f.params[0] = u.into();
        let w = f.vreg(Cls::I);
        let loaded = f.vreg(Cls::I);
        f.blocks.at_mut(0).push(Inst::Mov(v, u), 0);
        f.blocks.at_mut(1).set_insts(vec![Inst::IBinI(IOp::Add, U64, w, u, 8), Inst::Load(Mem::Int(8, false), loaded, w, 0)], 0);
        f.blocks.at_mut(2).push(Inst::Mov(u, v), 0);
        let reach = reachable(&f);
        let depth = loop_depths(&f, &reach);
        assert_eq!(remat_values(&o, &f, &reach, &depth, &cfg).0[w.0 as usize], Remat::Offset(u, 8));
        let ColdSplitOutcome::Split { func, cold_temp, pre } = split_cold_calls_proactive(&o, &f, &cfg, &fr) else {
            panic!("expected the cold indirect call to split v");
        };
        assert_eq!(pre.depth.as_ref(), Some(&depth));
        assert!(pre.remat.is_none());
        let fresh_tab = OpTab::new(&func, &reach);
        let fresh_li = live_in_from_tab(&func, &reach, &fresh_tab, None);
        let li = pre.live_in.as_ref().unwrap();
        assert_eq!((&li.v2g, &li.g2v, &li.sets, li.words), (&fresh_li.v2g, &fresh_li.g2v, &fresh_li.sets, fresh_li.words));
        let allocate = |analysis| {
            let placed = place_vregs(&o, &func, &cfg, true, Some(&fr), None, Some(&cold_temp), None, analysis);
            assert_eq!(placed.remat[w.0 as usize], Remat::No, "splitting v breaks the single-def round trip for u");
            let al = finalize_alloc(&o, placed, &cfg, true, None);
            check_or_fail(&o, &func, &cfg, &al, true).unwrap();
            allocation_signature(&al)
        };
        assert_eq!(allocate(Some(pre)), allocate(None));
    }

    #[test]
    fn proactive_cold_split_low_pressure_skips_clone_and_never_opens_callee_reg() {
        let o = relax_session::Options::default();
        let mut cfg = test_config(&o);
        let (mut f, _) = indirect_loop(false);
        for _ in 1..3 {
            let v = f.vreg(Cls::I);
            f.params.push(v.into());
            let d = f.vreg(Cls::I);
            f.blocks.at_mut(1).push(Inst::Mov(d, v), 0);
        }
        let fr = [1.0, 1.0, 0.0];
        assert!(matches!(split_cold_calls_proactive(&o, &f, &cfg, &fr), ColdSplitOutcome::Unchanged(_)));
        for _ in 3..7 {
            let v = f.vreg(Cls::I);
            f.params.push(v.into());
            let d = f.vreg(Cls::I);
            f.blocks.at_mut(1).push(Inst::Mov(d, v), 0);
        }
        cfg.int_callee.truncate(5);
        let ColdSplitOutcome::Split { func, cold_temp, pre } = split_cold_calls_proactive(&o, &f, &cfg, &fr) else {
            panic!("seven live integers exceed five preserved registers");
        };
        let placed = place_vregs(&o, &func, &cfg, true, Some(&fr), None, Some(&cold_temp), None, Some(pre));
        let hot: Vec<_> = placed.loc[..f.vregs.len()].iter().filter_map(|l| match l { Loc::Reg(r) => Some(*r), _ => None }).collect();
        assert!(cfg.int_callee.iter().any(|r| !hot.contains(r)), "fixture needs a preserved register unused by hot values");
        for (v, &cold) in cold_temp.iter().enumerate() {
            if cold {
                assert!(matches!(placed.loc[v], Loc::Stack(_)) || matches!(placed.loc[v], Loc::Reg(r) if hot.contains(&r) && cfg.int_callee.contains(&r)));
            }
        }
        check_or_fail(&o, &func, &cfg, &finalize_alloc(&o, placed, &cfg, true, None), true).unwrap();
    }

    #[test]
    fn check_alloc_merges_latches_of_a_wide_dispatch() {
        let o = relax_session::Options::default();
        let cfg = test_config(&o);
        let mut f = Func::new("dispatch".into(), 0);
        let key = f.vreg(Cls::I);
        f.params.push(key.into());
        f.push_ret(Cls::I);
        f.block();
        f.block();
        f.blocks[0].term = Term::Jump(1);
        // Each arm feeds one new definition back to the same header.
        for _ in 0..128 {
            let b = f.block();
            let temp = f.vreg(Cls::I);
            let mut arm = f.blocks.at_mut(b as usize);
            arm.push(Inst::Iconst(temp, b as i64), 1);
            arm.term = Term::Jump(1);
        }
        let exit = f.block();
        f.blocks[1].term = Term::Switch(key, f.ops.new_switch(SwitchTable::new(0, (2..exit).collect(), exit)));
        f.blocks[exit as usize].term = Term::Ret1(key);
        let mut al = allocate_with(&o, &f, &cfg, false, None);
        let check = |al: &Alloc| check_alloc(&o, &f, &cfg, al, &PosVregRegs::default());
        let findings = check(&al);
        assert!(findings.is_empty(), "{findings:?}");
        // The last arm clobbers the key needed at the next dispatch.
        let last = al.loc.len() - 1;
        al.loc[last] = al.loc[key.0 as usize];
        al.remat[last] = Remat::No;
        assert!(check(&al).iter().any(|e| e.contains("read of v0")));
    }

    #[test]
    fn check_alloc_partially_defined_copy_distinguishes_overwrite_from_disjoint_paths() {
        let mut o = relax_session::Options::default();
        o.no_windows = true;
        let mut cfg = test_config(&o);
        cfg.clobbers = None;
        for overwrite in [false, true] {
            let mut f = Func::new("e1_payload".into(), 0);
            let (flag, root, third, piece) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.params.push(flag.into());
            f.push_ret(Cls::I);
            for _ in 0..6 { f.block(); }
            f.blocks[0].term = Term::Branch(flag, 1, 2);
            f.blocks.at_mut(1).push(Inst::Iconst(root, 7), 0);
            f.blocks[1].term = Term::Jump(3);
            f.blocks[2].term = Term::Jump(3);
            f.blocks.at_mut(if overwrite { 3 } else { 2 }).push(Inst::Iconst(third, 99), 0);
            f.blocks.at_mut(3).push(Inst::Mov(piece, root), 0);
            f.blocks[3].term = Term::Branch(flag, 4, 5);
            f.blocks[4].term = Term::Ret1(piece);
            f.blocks[5].term = Term::Ret1(third);
            let mut al = allocate_with(&o, &f, &cfg, false, None);
            al.loc = vec![Loc::Reg(1), Loc::Stack(8), Loc::Stack(8), Loc::Stack(8)];
            al.remat.fill(Remat::No);
            al.store_skip.clear();
            for dest in [Loc::Stack(8), Loc::Reg(0)] {
                al.loc[piece.0 as usize] = dest;
                let findings = check_alloc(&o, &f, &cfg, &al, &PosVregRegs::default());
                assert_eq!(!findings.is_empty(), overwrite, "overwrite={overwrite}, dest={dest:?}, findings={findings:?}");
            }
        }
    }

    #[test]
    fn check_alloc_identity_self_cast_preserves_register_copy() {
        let mut o = relax_session::Options::default();
        o.no_windows = true;
        let mut cfg = test_config(&o);
        cfg.clobbers = None;
        let mut f = Func::new("e1_self_cast".into(), 0);
        let root = f.vreg(Cls::I);
        let piece = f.vreg(Cls::I);
        f.push_ret(Cls::I);
        f.block();
        let ty = IntTy { bits: 32, signed: false };
        f.blocks.at_mut(0).set_insts(vec![
            Inst::Iconst(root, 7),
            Inst::Mov(piece, root),
            Inst::Mov(root, root),
        ], 0);
        f.blocks[0].term = Term::Ret1(piece);
        let mut al = allocate_with(&o, &f, &cfg, false, None);
        al.loc.fill(Loc::Reg(0));
        al.remat.fill(Remat::No);
        let copies = PosVregRegs::default();
        assert!(check_alloc(&o, &f, &cfg, &al, &copies).is_empty());
        f.blocks.at_mut(0).set(2, Inst::Conv(Conv::IntToInt(ty), root, root));
        f.verify().unwrap();
        let low = crate::passes::low_bits_only(&o, &f);
        let zero = crate::passes::zero_above(&o, &f, &low);
        assert!(crate::passes::cast_is_move(zero[root.0 as usize], ty));
        let findings = check_alloc(&o, &f, &cfg, &al, &copies);
        assert!(findings.is_empty(), "a self-cast emitted as a move preserves both register aliases: {findings:?}");
    }

}

//! Thread-local per-body scratch interner overlay for transient `HAS_ANY_INFER` (`HAS_RE_INFER`
//! and `HAS_NON_REGION_INFER`) types, lists, region argument lists, constants, value trees and parameter
//! environments.
//!
//! During `typeck`, `borrowck` (`renumber_mir` / NLL), and canonical trait-solver evaluations,
//! bodies intern millions of unique types containing body-local region variables (`ReVar`) and
//! non-region inference variables (`TyKind::Infer` / `IntVar` / `FloatVar` / `ConstKind::Infer`).
//! None of those IDs can ever be shared across bodies or outlive the current body's check.
//! Routing them into a thread-local chunked overlay keeps global `Types` / `Lists` / `Regions` /
//! `ConstInterner` / `Envs` free of transient entries, eliminates cross-thread lock contention
//! during parallel checks, and reclaims all scratch memory as soon as each body finishes.
//!
//! Safety invariants:
//! - Every scratch ID has bit 31 (`SCRATCH_BIT`) set, bits 25..31 set to the active scope's
//!   nonzero generation (`1..=63`), and bits 0..25 set to its dense entry index.
//! - Chunks inside a `ScratchFrame` never move while the scope is alive, so `&Entry`, `&[T]`,
//!   `&[RegionId]`, and `&ParamEnv` references remain valid across subsequent scratch internings
//!   on the same thread.
//! - `TOP` is the last frame of `STACK` or null: `push` and `pop` publish it, a `pop` before it
//!   resets the frame, also on unwind (`ScratchGuard`). A reference to a frame itself lives only
//!   inside `with_top` and `with_live`, whose closures never call back into `Types` or a scope.
//! - No permanent (global) entry may contain a scratch ID; reading a scratch ID outside its
//!   owning scope or with a mismatched generation panics immediately.

use super::list::{same_words, Lists};
use super::{Entry, RegionArgsId, RegionId, TyId, TyKind};
use crate::consts::{Const, ConstKind, ValTree, ValTreeKind};
use crate::fxhash::HashMap;
use crate::next_solver::ParamEnv;
use crate::tcx::ParamEnvId;
use std::alloc::{alloc, dealloc, handle_alloc_error, Layout};
use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const SCRATCH_BIT: u32 = 1 << 31;
const GEN_SHIFT: u32 = 25;
const GEN_MASK: u32 = 0x3F;
const IDX_MASK: u32 = (1 << GEN_SHIFT) - 1;

const ENTRY_CHUNK: usize = 256;
const WORD_CHUNK: usize = 2048;
const CONST_CHUNK: usize = 64;
const ENV_CHUNK: usize = 16;

static NEXT_TYPES_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_types_id() -> u64 {
    NEXT_TYPES_ID.fetch_add(1, Ordering::Relaxed)
}

#[inline(always)]
pub(crate) const fn is_scratch_raw(raw: u32) -> bool {
    raw & SCRATCH_BIT != 0
}

#[inline(always)]
fn pack(gen: u32, idx: usize) -> u32 {
    debug_assert!(gen >= 1 && gen <= GEN_MASK);
    assert!(idx <= IDX_MASK as usize, "relax: scratch type arena full");
    SCRATCH_BIT | (gen << GEN_SHIFT) | (idx as u32)
}

#[inline(always)]
fn unpack(raw: u32) -> (u32, usize) {
    debug_assert!(raw & SCRATCH_BIT != 0);
    ((raw >> GEN_SHIFT) & GEN_MASK, (raw & IDX_MASK) as usize)
}

/// Append-only arena of immovable fixed-size chunks.
struct ChunkedArena<T, const CHUNK: usize> {
    chunks: Vec<*mut T>,
    len: usize,
}

impl<T, const CHUNK: usize> ChunkedArena<T, CHUNK> {
    fn new() -> Self {
        Self { chunks: Vec::new(), len: 0 }
    }

    fn push(&mut self, value: T) -> usize {
        let idx = self.len;
        let ci = idx / CHUNK;
        let off = idx % CHUNK;
        if ci == self.chunks.len() {
            let ptr = crate::zone_alloc::kept_with(|| {
                let layout = Layout::array::<T>(CHUNK).unwrap();
                let p = unsafe { alloc(layout) as *mut T };
                if p.is_null() {
                    handle_alloc_error(layout);
                }
                p
            });
            crate::zone_alloc::kept_with(|| self.chunks.push(ptr));
        }
        unsafe { self.chunks[ci].add(off).write(value) };
        self.len = idx + 1;
        idx
    }

    #[inline(always)]
    fn get_ptr(&self, idx: usize) -> *const T {
        assert!(idx < self.len, "relax: scratch index {idx} out of bounds (len {})", self.len);
        // SAFETY: `push` makes chunk `idx / CHUNK` before `len` passes `idx`.
        unsafe { self.chunks.get_unchecked(idx / CHUNK).add(idx % CHUNK) }
    }

    fn drop_elements(&mut self) {
        if std::mem::needs_drop::<T>() && self.len > 0 {
            for idx in 0..self.len {
                let ci = idx / CHUNK;
                let off = idx % CHUNK;
                unsafe { std::ptr::drop_in_place(self.chunks[ci].add(off)) };
            }
        }
        self.len = 0;
    }

    /// Clears all elements and releases extra chunks; keeps chunk 0 warm if `keep_first`.
    fn clear(&mut self, keep_first: bool) {
        self.drop_elements();
        let keep = if keep_first && !self.chunks.is_empty() { 1 } else { 0 };
        let layout = Layout::array::<T>(CHUNK).unwrap();
        for p in self.chunks.drain(keep..) {
            unsafe { dealloc(p as *mut u8, layout) };
        }
        if !keep_first {
            self.chunks.shrink_to_fit();
        }
    }
}

impl<T, const CHUNK: usize> Drop for ChunkedArena<T, CHUNK> {
    fn drop(&mut self) {
        self.clear(false);
    }
}

/// Append-only immovable word buffer for scratch `List<T>` and `RegionArgsId` slices.
struct ScratchWords {
    chunks: Vec<*mut u32>,
    used: usize,
    /// Slices longer than a chunk, each a box of its own that `clear` frees: held by pointer,
    /// since moving a `Box` ends the validity of every pointer taken from it.
    overflow: Vec<NonNull<[u32]>>,
}

impl ScratchWords {
    fn new() -> Self {
        Self { chunks: Vec::new(), used: 0, overflow: Vec::new() }
    }

    fn push_slice(&mut self, words: &[u32]) -> *const u32 {
        let n = words.len();
        if n == 0 {
            return NonNull::<u32>::dangling().as_ptr();
        }
        if n > WORD_CHUNK {
            let slice = crate::zone_alloc::kept_with(|| NonNull::new(Box::into_raw(Box::<[u32]>::from(words))).unwrap());
            crate::zone_alloc::kept_with(|| self.overflow.push(slice));
            return slice.as_ptr() as *const u32;
        }
        if self.chunks.is_empty() || self.used + n > WORD_CHUNK {
            let ptr = crate::zone_alloc::kept_with(|| {
                let layout = Layout::array::<u32>(WORD_CHUNK).unwrap();
                let p = unsafe { alloc(layout) as *mut u32 };
                if p.is_null() {
                    handle_alloc_error(layout);
                }
                p
            });
            crate::zone_alloc::kept_with(|| self.chunks.push(ptr));
            self.used = 0;
        }
        let dst = unsafe { (*self.chunks.last().unwrap()).add(self.used) };
        unsafe { std::ptr::copy_nonoverlapping(words.as_ptr(), dst, n) };
        self.used += n;
        dst
    }

    fn clear(&mut self, keep_first: bool) {
        self.used = 0;
        for slice in std::mem::take(&mut self.overflow) {
            // SAFETY: `push_slice` made this pointer from a box and recorded it once; taking the
            // list drops that record, and a cleared scope's slices are not read again.
            drop(unsafe { Box::from_raw(slice.as_ptr()) });
        }
        let keep = if keep_first && !self.chunks.is_empty() { 1 } else { 0 };
        let layout = Layout::array::<u32>(WORD_CHUNK).unwrap();
        for p in self.chunks.drain(keep..) {
            unsafe { dealloc(p as *mut u8, layout) };
        }
        if !keep_first {
            self.chunks.shrink_to_fit();
        }
    }
}

impl Drop for ScratchWords {
    fn drop(&mut self) {
        self.clear(false);
    }
}

pub(crate) struct ScratchEnv {
    pub(crate) data: ParamEnv,
    pub(crate) flags: u32,
    pub(crate) meta_flags: u8,
    pub(crate) trait_bloom: u64,
    pub(crate) canonical: std::sync::OnceLock<crate::next_solver::canonical::CanonicalParamEnvCacheEntry>,
}

/// Linear-probing open-addressing index storing `idx + 1` (0 = empty).
struct ScratchTable {
    slots: Vec<u32>,
    count: usize,
}

impl ScratchTable {
    fn new() -> Self {
        Self { slots: Vec::new(), count: 0 }
    }

    #[inline]
    fn find(&self, hash: u32, mut hit: impl FnMut(usize) -> bool) -> Option<usize> {
        let len = self.slots.len();
        if len == 0 {
            return None;
        }
        let mask = len - 1;
        let mut i = (hash as usize) & mask;
        loop {
            let s = unsafe { *self.slots.get_unchecked(i) };
            if s == 0 {
                return None;
            }
            let idx = (s - 1) as usize;
            if hit(idx) {
                return Some(idx);
            }
            i = (i + 1) & mask;
        }
    }

    fn insert(&mut self, hash: u32, idx: usize, hash_at: impl Fn(usize) -> u32) {
        if self.slots.is_empty() {
            self.slots = crate::zone_alloc::kept_with(|| vec![0u32; 128]);
        } else if (self.count + 1) * 4 > self.slots.len() * 3 {
            let new_len = self.slots.len() * 2;
            let mut new_slots = crate::zone_alloc::kept_with(|| vec![0u32; new_len]);
            let mask = new_len - 1;
            for &s in &self.slots {
                if s != 0 {
                    let h = hash_at((s - 1) as usize);
                    let mut i = (h as usize) & mask;
                    while new_slots[i] != 0 {
                        i = (i + 1) & mask;
                    }
                    new_slots[i] = s;
                }
            }
            self.slots = new_slots;
        }
        let mask = self.slots.len() - 1;
        let mut i = (hash as usize) & mask;
        while self.slots[i] != 0 {
            i = (i + 1) & mask;
        }
        self.slots[i] = idx as u32 + 1;
        self.count += 1;
    }

    fn clear(&mut self, keep_small: bool) {
        if self.count == 0 && (!keep_small || self.slots.len() <= 512) {
            return;
        }
        self.count = 0;
        if keep_small && self.slots.len() <= 512 {
            self.slots.fill(0);
        } else {
            self.slots = Vec::new();
        }
    }
}

struct ScratchFrame {
    owner: u64,
    gen: u32,
    entries: ChunkedArena<Entry, ENTRY_CHUNK>,
    ty_table: ScratchTable,
    /// A branch's elements are in `words`, so both are cleared and dropped before it.
    valtrees: ChunkedArena<ValTreeKind<'static>, CONST_CHUNK>,
    valtree_map: HashMap<ValTreeKind<'static>, u32>,
    words: ScratchWords,
    lists: Vec<(*const u32, u32, u32)>,
    list_table: ScratchTable,
    rargs: Vec<(*const u32, u32, u32)>,
    rarg_table: ScratchTable,
    consts: ChunkedArena<ConstKind, CONST_CHUNK>,
    const_map: HashMap<ConstKind, u32>,
    envs: ChunkedArena<ScratchEnv, ENV_CHUNK>,
    env_map: HashMap<ParamEnv, u32>,
}

impl ScratchFrame {
    fn new(owner: u64, gen: u32) -> Self {
        Self {
            owner,
            gen,
            entries: ChunkedArena::new(),
            ty_table: ScratchTable::new(),
            valtrees: ChunkedArena::new(),
            valtree_map: HashMap::default(),
            words: ScratchWords::new(),
            lists: Vec::new(),
            list_table: ScratchTable::new(),
            rargs: Vec::new(),
            rarg_table: ScratchTable::new(),
            consts: ChunkedArena::new(),
            const_map: HashMap::default(),
            envs: ChunkedArena::new(),
            env_map: HashMap::default(),
        }
    }

    fn reset(&mut self, keep_small: bool) {
        self.entries.clear(keep_small);
        self.ty_table.clear(keep_small);
        self.valtrees.clear(false);
        if self.valtree_map.capacity() > 0 {
            self.valtree_map = HashMap::default();
        }
        self.words.clear(keep_small);
        self.lists.clear();
        if !keep_small || self.lists.capacity() > 512 {
            self.lists = Vec::new();
        }
        self.list_table.clear(keep_small);
        self.rargs.clear();
        if !keep_small || self.rargs.capacity() > 512 {
            self.rargs = Vec::new();
        }
        self.rarg_table.clear(keep_small);
        self.consts.clear(false);
        if !self.const_map.is_empty() || self.const_map.capacity() > 0 {
            self.const_map = HashMap::default();
        }
        self.envs.clear(false);
        if !self.env_map.is_empty() || self.env_map.capacity() > 0 {
            self.env_map = HashMap::default();
        }
    }

    fn find_ty(&self, hash: u32, kind: &TyKind) -> Option<TyId> {
        let idx = self.ty_table.find(hash, |idx| {
            let e = unsafe { &*self.entries.get_ptr(idx) };
            e.hash == hash && e.kind == *kind
        })?;
        Some(TyId(pack(self.gen, idx)))
    }

    fn insert_ty(&mut self, mut entry: Entry, self_erased: bool) -> TyId {
        let idx = self.entries.len;
        let id = TyId(pack(self.gen, idx));
        if self_erased {
            entry.erased = id;
        }
        let hash = entry.hash;
        let pushed = self.entries.push(entry);
        debug_assert_eq!(pushed, idx);
        let entries = &self.entries;
        self.ty_table.insert(hash, idx, |j| unsafe { (*entries.get_ptr(j)).hash });
        id
    }

    fn find_list(&self, hash: u32, w: &[u32]) -> Option<u32> {
        let idx = self.list_table.find(hash, |idx| {
            let (ptr, len, h) = self.lists[idx];
            // SAFETY: `ptr` names the `len` words `intern_list` wrote to `words`, whose chunks never move.
            h == hash && same_words(unsafe { std::slice::from_raw_parts(ptr, len as usize) }, w)
        })?;
        Some(pack(self.gen, idx))
    }

    fn intern_list(&mut self, hash: u32, w: &[u32]) -> u32 {
        if let Some(id) = self.find_list(hash, w) {
            return id;
        }
        let ptr = self.words.push_slice(w);
        let idx = self.lists.len();
        crate::zone_alloc::kept_with(|| self.lists.push((ptr, w.len() as u32, hash)));
        let lists = &self.lists;
        self.list_table.insert(hash, idx, |j| lists[j].2);
        pack(self.gen, idx)
    }

    fn intern_rargs(&mut self, args: &[RegionId]) -> RegionArgsId {
        let w = unsafe { std::slice::from_raw_parts(args.as_ptr() as *const u32, args.len()) };
        let hash = Lists::hash_words(w);
        if let Some(idx) = self.rarg_table.find(hash, |idx| {
            let (ptr, len, h) = self.rargs[idx];
            // SAFETY: as `find_list`, of the words `intern_rargs` wrote.
            h == hash && same_words(unsafe { std::slice::from_raw_parts(ptr, len as usize) }, w)
        }) {
            return RegionArgsId(pack(self.gen, idx));
        }
        let ptr = self.words.push_slice(w);
        let idx = self.rargs.len();
        crate::zone_alloc::kept_with(|| self.rargs.push((ptr, w.len() as u32, hash)));
        let rargs = &self.rargs;
        self.rarg_table.insert(hash, idx, |j| rargs[j].2);
        RegionArgsId(pack(self.gen, idx))
    }

    fn intern_const(&mut self, kind: ConstKind) -> Const {
        if let Some(&idx) = self.const_map.get(&kind) {
            return Const(pack(self.gen, idx as usize));
        }
        let idx = self.consts.push(kind);
        crate::zone_alloc::kept_with(|| self.const_map.insert(kind, idx as u32));
        Const(pack(self.gen, idx))
    }

    fn find_valtree(&self, kind: ValTreeKind<'_>) -> Option<ValTree> {
        let map: &HashMap<ValTreeKind<'_>, u32> = &self.valtree_map;
        map.get(&kind).map(|&idx| ValTree(pack(self.gen, idx as usize)))
    }

    fn intern_valtree(&mut self, kind: ValTreeKind<'_>) -> ValTree {
        if let Some(id) = self.find_valtree(kind) {
            return id;
        }
        let kept: ValTreeKind<'static> = match kind {
            ValTreeKind::Leaf(scalar) => ValTreeKind::Leaf(scalar),
            ValTreeKind::Branch(b) => {
                // SAFETY: a `Const` is one u32 word
                let ptr = self.words.push_slice(unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u32, b.len()) });
                // SAFETY: the words stay in place until the frame's reset, which drops this entry
                // too; `valtree_kind` hands them out only while the frame is live.
                ValTreeKind::Branch(unsafe { std::slice::from_raw_parts(ptr as *const Const, b.len()) })
            }
        };
        let idx = self.valtrees.push(kept);
        crate::zone_alloc::kept_with(|| self.valtree_map.insert(kept, idx as u32));
        ValTree(pack(self.gen, idx))
    }

    fn intern_env(&mut self, env: ParamEnv, flags: u32, meta_flags: u8, trait_bloom: u64) -> ParamEnvId {
        if let Some(&idx) = self.env_map.get(&env) {
            return ParamEnvId::from_raw(pack(self.gen, idx as usize));
        }
        let key = crate::zone_alloc::kept_with(|| env.clone());
        let entry = ScratchEnv { data: env, flags, meta_flags, trait_bloom, canonical: std::sync::OnceLock::new() };
        let idx = self.envs.push(entry);
        crate::zone_alloc::kept_with(|| self.env_map.insert(key, idx as u32));
        ParamEnvId::from_raw(pack(self.gen, idx))
    }
}

/// A frame on the heap, owned by pointer: `TOP` points into it, and moving a `Box` ends the
/// validity of every pointer taken from it.
struct OwnedFrame(NonNull<ScratchFrame>);

impl OwnedFrame {
    fn new(owner: u64, gen: u32) -> Self {
        // SAFETY: a box's pointer is never null.
        Self(unsafe { NonNull::new_unchecked(Box::into_raw(Box::new(ScratchFrame::new(owner, gen)))) })
    }

    fn get(&self) -> &ScratchFrame {
        // SAFETY: the frame lives until this is dropped; `with_top` and `with_live` hold a
        // reference to one only inside a call that reaches no frame another way.
        unsafe { self.0.as_ref() }
    }

    fn get_mut(&mut self) -> &mut ScratchFrame {
        // SAFETY: as `get`.
        unsafe { self.0.as_mut() }
    }
}

impl Drop for OwnedFrame {
    fn drop(&mut self) {
        // SAFETY: `new` took it from a box and this owner is its only one.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

struct ScratchStack {
    frames: Vec<OwnedFrame>,
    pool: Option<OwnedFrame>,
    next_gen: u32,
}

impl ScratchStack {
    const fn new() -> Self {
        Self { frames: Vec::new(), pool: None, next_gen: 1 }
    }

    fn alloc_gen(&mut self) -> u32 {
        loop {
            let g = self.next_gen;
            self.next_gen = if g >= GEN_MASK { 1 } else { g + 1 };
            if !self.frames.iter().any(|f| f.get().gen == g) {
                return g;
            }
        }
    }

    /// `TOP` names the last frame, or none.
    fn publish_top(&self) {
        TOP.with(|t| t.set(self.frames.last().map_or(std::ptr::null_mut(), |f| f.0.as_ptr())));
    }

    fn push(&mut self, owner: u64) -> u32 {
        let gen = self.alloc_gen();
        let frame = match self.pool.take() {
            Some(mut f) => {
                let frame = f.get_mut();
                frame.owner = owner;
                frame.gen = gen;
                f
            }
            None => crate::zone_alloc::kept_with(|| OwnedFrame::new(owner, gen)),
        };
        crate::zone_alloc::kept_with(|| self.frames.push(frame));
        self.publish_top();
        gen
    }

    fn pop(&mut self, expected_owner: u64, expected_gen: u32) {
        let mut top = self.frames.pop().expect("relax: scratch scope stack underflow");
        self.publish_top();
        let frame = top.get_mut();
        debug_assert_eq!(frame.owner, expected_owner);
        debug_assert_eq!(frame.gen, expected_gen);
        if self.pool.is_none() {
            frame.reset(true);
            self.pool = Some(top);
        } else {
            frame.reset(false);
        }
    }
}

impl Drop for ScratchStack {
    fn drop(&mut self) {
        // A scope the thread's exit leaves open: nothing may read its frame any more.
        TOP.with(|t| t.set(std::ptr::null_mut()));
    }
}

thread_local! {
    /// Owner `Types::instance_id` of the active top scratch frame (0 when none is active).
    static ACTIVE_OWNER: Cell<u64> = const { Cell::new(0) };
    /// The top frame of `STACK` (null: none). Every read of a scratch id goes through it, so it
    /// is a plain cell: no borrow flag and no destructor to register.
    static TOP: Cell<*mut ScratchFrame> = const { Cell::new(std::ptr::null_mut()) };
    static STACK: RefCell<ScratchStack> = const { RefCell::new(ScratchStack::new()) };
}

/// The innermost frame of `owner`, below a top frame that is another's.
#[cold]
#[inline(never)]
fn outer_top(owner: u64) -> Option<NonNull<ScratchFrame>> {
    STACK.with(|s| s.borrow().frames.iter().rev().find(|f| f.get().owner == owner).map(|f| f.0))
}

/// The frame of `owner` and `gen`, below the top.
#[cold]
#[inline(never)]
fn outer_live(owner: u64, gen: u32) -> Option<NonNull<ScratchFrame>> {
    STACK.with(|s| s.borrow().frames.iter().rev().find(|f| f.get().owner == owner && f.get().gen == gen).map(|f| f.0))
}

#[inline(always)]
fn top_ptr(owner: u64) -> Option<NonNull<ScratchFrame>> {
    let top = NonNull::new(TOP.with(|t| t.get()))?;
    // SAFETY: `TOP` is null or the last frame of this thread's stack, which `pop` unpublishes
    // before it resets the frame.
    if unsafe { top.as_ref() }.owner == owner { Some(top) } else { outer_top(owner) }
}

/// `f` on the innermost frame of `owner`, if one is open. `f` enters, leaves and reads no scope:
/// its exclusive reference is the only one to the frame.
#[inline(always)]
fn with_top<R>(owner: u64, f: impl FnOnce(&mut ScratchFrame) -> R) -> Option<R> {
    let mut frame = top_ptr(owner)?;
    // SAFETY: the frame is on this thread's stack and stays there while `f` runs, which reaches
    // no frame another way. What earlier calls handed out points into chunks, not the frame.
    Some(f(unsafe { frame.as_mut() }))
}

/// `f` on the open frame that `gen` of `owner` names. `f` as in `with_top`.
#[inline(always)]
fn with_live<R>(owner: u64, gen: u32, f: impl FnOnce(&ScratchFrame) -> R) -> Option<R> {
    let top = NonNull::new(TOP.with(|t| t.get()))?;
    // SAFETY: as `top_ptr`.
    let is_top = { let t = unsafe { top.as_ref() }; t.owner == owner && t.gen == gen };
    let frame = if is_top { top } else { outer_live(owner, gen)? };
    // SAFETY: as `with_top`.
    Some(f(unsafe { frame.as_ref() }))
}

/// RAII guard for a thread-local scratch interning scope.
pub struct ScratchGuard {
    active: Option<(u64, u32, u64)>,
}

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        let Some((owner, gen, prev_owner)) = self.active.take() else { return };
        ACTIVE_OWNER.with(|c| c.set(prev_owner));
        let _ = STACK.try_with(|s| s.borrow_mut().pop(owner, gen));
    }
}

/// Unconditionally enters a fresh isolated scratch scope for `owner`.
#[inline]
pub(crate) fn enter(owner: u64) -> ScratchGuard {
    let prev = ACTIVE_OWNER.with(|c| c.replace(owner));
    let gen = STACK.with(|s| s.borrow_mut().push(owner));
    ScratchGuard { active: Some((owner, gen, prev)) }
}

/// Enters a fresh scratch scope for `owner` only if no scope for `owner` is already active.
#[inline]
pub(crate) fn enter_if_none(owner: u64) -> ScratchGuard {
    if is_active(owner) {
        return ScratchGuard { active: None };
    }
    enter(owner)
}

/// Whether `owner` has an active scratch scope on the calling thread.
#[inline(always)]
pub(crate) fn is_active(owner: u64) -> bool {
    let top = ACTIVE_OWNER.with(|c| c.get());
    if top == owner {
        return true;
    }
    if top == 0 {
        return false;
    }
    top_ptr(owner).is_some()
}

/// Decoding declarations must not capture the calling body's scratch frame.
/// Leave the stack in place so already borrowed entries keep their addresses.
pub(crate) fn permanent<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(u64);
    impl Drop for Restore {
        fn drop(&mut self) { ACTIVE_OWNER.with(|c| c.set(self.0)); }
    }
    let _restore = Restore(ACTIVE_OWNER.with(|c| c.replace(0)));
    f()
}

/// Drops the warm pooled frame on the calling thread (if any).
pub(crate) fn trim_thread_pool() {
    let _ = STACK.try_with(|s| {
        if let Ok(mut s) = s.try_borrow_mut() {
            s.pool = None;
        }
    });
}

#[inline(always)]
pub(crate) fn find_ty(owner: u64, hash: u32, kind: &TyKind) -> Option<TyId> {
    with_top(owner, |frame| frame.find_ty(hash, kind))?
}

#[inline]
pub(super) fn insert_ty(owner: u64, entry: Entry, self_erased: bool) -> TyId {
    with_top(owner, |frame| frame.insert_ty(entry, self_erased)).expect("relax: scratch type insert without active scope")
}

#[inline(always)]
pub(super) fn entry_ptr(owner: u64, t: TyId) -> *const Entry {
    let (gen, idx) = unpack(t.0);
    with_live(owner, gen, |frame| frame.entries.get_ptr(idx)).expect("relax: scratch TyId escaped its scope")
}

#[inline]
pub(super) fn contains_ty(owner: u64, t: TyId) -> bool {
    let (gen, idx) = unpack(t.0);
    with_live(owner, gen, |frame| idx < frame.entries.len).unwrap_or(false)
}

/// The active frame's id for a list of these words, if it holds one.
#[inline]
pub(crate) fn find_list(owner: u64, hash: u32, w: &[u32]) -> Option<u32> {
    with_top(owner, |frame| frame.find_list(hash, w))?
}

#[inline]
pub(crate) fn intern_list(owner: u64, w: &[u32]) -> u32 {
    intern_list_hashed(owner, Lists::hash_words(w), w)
}

#[inline]
pub(crate) fn intern_list_hashed(owner: u64, hash: u32, w: &[u32]) -> u32 {
    with_top(owner, |frame| frame.intern_list(hash, w)).expect("relax: scratch list intern without active scope")
}

#[inline(always)]
pub(crate) fn list_words(owner: u64, raw: u32) -> (*const u32, usize) {
    let (gen, idx) = unpack(raw);
    let (ptr, len, _) = with_live(owner, gen, |frame| frame.lists[idx]).expect("relax: scratch List escaped its scope");
    (ptr, len as usize)
}

#[inline]
pub(crate) fn intern_rargs(owner: u64, args: &[RegionId]) -> RegionArgsId {
    with_top(owner, |frame| frame.intern_rargs(args)).expect("relax: scratch region args intern without active scope")
}

#[inline(always)]
pub(crate) fn rargs_slice(owner: u64, id: RegionArgsId) -> (*const RegionId, usize) {
    let (gen, idx) = unpack(id.0);
    let (ptr, len, _) = with_live(owner, gen, |frame| frame.rargs[idx]).expect("relax: scratch RegionArgsId escaped its scope");
    (ptr as *const RegionId, len as usize)
}

#[inline]
pub(crate) fn intern_const(owner: u64, kind: ConstKind) -> Const {
    with_top(owner, |frame| frame.intern_const(kind)).expect("relax: scratch Const intern without active scope")
}

#[inline]
pub(crate) fn const_kind(owner: u64, ct: Const) -> ConstKind {
    let (gen, idx) = unpack(ct.0);
    // SAFETY: `get_ptr` checked the index: the entry is written, and stays while its frame is open.
    with_live(owner, gen, |frame| unsafe { *frame.consts.get_ptr(idx) }).expect("relax: scratch Const escaped its scope")
}

/// The active frame's id for this tree, if it holds one.
#[inline]
pub(crate) fn find_valtree(owner: u64, kind: ValTreeKind<'_>) -> Option<ValTree> {
    with_top(owner, |frame| frame.find_valtree(kind))?
}

#[inline]
pub(crate) fn intern_valtree(owner: u64, kind: ValTreeKind<'_>) -> ValTree {
    with_top(owner, |frame| frame.intern_valtree(kind)).expect("relax: scratch ValTree intern without active scope")
}

/// The caller bounds the elements' lifetime by its borrow of the owning `Types`, as for lists.
#[inline]
pub(crate) fn valtree_kind(owner: u64, vt: ValTree) -> ValTreeKind<'static> {
    let (gen, idx) = unpack(vt.0);
    // SAFETY: as `const_kind`.
    with_live(owner, gen, |frame| unsafe { *frame.valtrees.get_ptr(idx) }).expect("relax: scratch ValTree escaped its scope")
}

#[inline]
pub(crate) fn intern_env(owner: u64, env: ParamEnv, flags: u32, meta_flags: u8, trait_bloom: u64) -> ParamEnvId {
    with_top(owner, |frame| frame.intern_env(env, flags, meta_flags, trait_bloom)).expect("relax: scratch ParamEnv intern without active scope")
}

#[inline(always)]
pub(crate) fn env_ptr(owner: u64, id: ParamEnvId) -> *const ScratchEnv {
    let (gen, idx) = unpack(id.raw());
    with_live(owner, gen, |frame| frame.envs.get_ptr(idx)).expect("relax: scratch ParamEnvId escaped its scope")
}

#[cfg(test)]
mod tests {
    use crate::consts::{AliasConst, AliasConstKind, Const, ConstKind, ConstVid, GenericArg, InferConst, IsRigid, ScalarInt, ValTree};
    use crate::crate_image::Codec;
    use crate::layout::{LayoutCx, Layouts};
    use crate::next_solver::{ParamEnv, Predicate, PredicateKind, ClauseKind};
    use crate::program::DefId;
    use crate::tcx::{EvalCx, EvalState, Tcx, TypingEnv};
    use crate::types::{FnHeader, List, RegionArgsId, RegionId, RegionKind, TyId, TyKind, TypeFlags, Types};

    /// Slices longer than a chunk keep their address and words while others are pushed, and a
    /// cleared buffer takes new ones.
    #[test]
    fn overflow_slices_stay_put_until_the_buffer_is_cleared() {
        use super::{ScratchWords, WORD_CHUNK};
        let mut words = ScratchWords::new();
        for keep_first in [true, false] {
            let long: Vec<Vec<u32>> = (0..40).map(|i| (0..(WORD_CHUNK + 1 + i * 97) as u32).map(|w| w ^ i as u32).collect()).collect();
            let at: Vec<*const u32> = long.iter().map(|w| { words.push_slice(&w[..3]); words.push_slice(w) }).collect();
            assert_eq!(words.overflow.len(), long.len());
            for (w, &p) in long.iter().zip(&at) {
                // SAFETY: `p` holds `w.len()` words until the buffer is cleared.
                assert_eq!(unsafe { std::slice::from_raw_parts(p, w.len()) }, &w[..]);
            }
            // a slice of exactly one chunk is no overflow
            words.push_slice(&long[0][..WORD_CHUNK]);
            assert_eq!(words.overflow.len(), long.len());
            words.clear(keep_first);
            assert_eq!((words.overflow.capacity(), words.used, words.chunks.len()), (0, 0, keep_first as usize));
        }
    }

    #[test]
    fn scratch_isolates_re_infer_types_lists_rargs_consts_and_envs() {
        let tcx = Tcx::new();
        let tys = &tcx.tys;

        // Pre-intern erased permanent targets so we can assert zero permanent growth for scratch items.
        let r_erased_ref = tys.intern(TyKind::Ref(false, tys.i32_, RegionId::ERASED));
        let r_erased_args = tys.intern_region_args(&[RegionId::ERASED]);
        let erased_adt = tys.intern(TyKind::Adt(DefId(42), tys.mk_list(&[r_erased_ref]), r_erased_args));
        let erased_tuple = tys.intern(TyKind::Tuple(tys.mk_list(&[r_erased_ref, tys.bool_])));
        let erased_ct = tys.intern_const(ConstKind::Alias(IsRigid::No, AliasConst {
            kind: AliasConstKind::Anon { def_id: DefId(99) },
            args: tys.mk_list(&[GenericArg::Lifetime(RegionId::ERASED)]),
        }));
        let erased_arr = tys.mk_array(r_erased_ref, erased_ct);

        let before_tys = tys.len();
        let before_rargs = tys.region_counts().1;
        let (before_words, before_consts) = tys.list_const_counts();

        {
            let _guard = tys.enter_scratch();
            let r0 = tys.intern_region(RegionKind::ReVar(0));
            let r1 = tys.intern_region(RegionKind::ReVar(1));

            let ref0 = tys.intern(TyKind::Ref(false, tys.i32_, r0));
            assert!(ref0.is_scratch());
            assert_eq!(ref0, tys.intern(TyKind::Ref(false, tys.i32_, r0)));
            assert_eq!(tys.lookup(&TyKind::Ref(false, tys.i32_, r0)), Some(ref0));
            assert_eq!(tys.erase_regions(ref0), r_erased_ref);
            assert!(!tys.erase_regions(ref0).is_scratch());

            let rargs = tys.intern_region_args(&[r0]);
            assert!(rargs.is_scratch());
            assert_eq!(tys.region_args(rargs), &[r0]);
            assert_eq!(rargs, tys.intern_region_args(&[r0]));

            let list = tys.mk_list(&[ref0]);
            assert!(list.is_scratch());
            assert_eq!(tys.list(list), &[ref0]);
            assert_eq!(list, tys.mk_list(&[ref0]));

            let adt = tys.intern(TyKind::Adt(DefId(42), list, rargs));
            assert!(adt.is_scratch());
            assert_eq!(tys.erase_regions(adt), erased_adt);

            let tup = tys.intern(TyKind::Tuple(tys.mk_list(&[ref0, tys.bool_])));
            assert!(tup.is_scratch());
            assert_eq!(tys.erase_regions(tup), erased_tuple);

            let ct = tys.intern_const(ConstKind::Alias(IsRigid::No, AliasConst {
                kind: AliasConstKind::Anon { def_id: DefId(99) },
                args: tys.mk_list(&[GenericArg::Lifetime(r1)]),
            }));
            assert!(ct.is_scratch());
            assert_eq!(ct, tys.intern_const(ConstKind::Alias(IsRigid::No, AliasConst {
                kind: AliasConstKind::Anon { def_id: DefId(99) },
                args: tys.mk_list(&[GenericArg::Lifetime(r1)]),
            })));
            let arr = tys.mk_array(ref0, ct);
            assert!(arr.is_scratch());
            assert_eq!(tys.erase_regions(arr), erased_arr);

            // Scratch ValTree branch bypasses global valtree map.
            let leaf = Const::new_value(tys, ValTree::from_scalar_int(tys, ScalarInt::try_from_uint(7, 4).unwrap()), ref0);
            assert!(leaf.is_scratch());
            let branch = ValTree::from_branches(tys, &[leaf]);
            let agg = Const::new_value(tys, branch, tup);
            assert!(agg.is_scratch());
            assert_eq!(agg.try_to_value(tys).unwrap().ty, tup);

            // Scratch ParamEnv with ReVar stays in scratch frame and supports canonical cell.
            let pred = Predicate::dummy(PredicateKind::Clause(ClauseKind::TypeOutlives(ref0, r1)));
            let env_id = tcx.intern_param_env(ParamEnv { clauses: vec![pred.clone()].into() });
            assert!(env_id.is_scratch());
            assert_eq!(tcx.param_env_by_id(env_id).clauses.as_ref(), &[pred]);
            assert!(tcx.param_env_flags(env_id) & TypeFlags::HAS_RE_INFER.bits() != 0);
            assert!(tcx.canonical_param_env(env_id).get().is_none());

            // Nested scope can read outer scratch IDs, and outer IDs remain valid after inner drops.
            {
                let _inner = tys.enter_scratch();
                assert!(*tys.kind(ref0) == TyKind::Ref(false, tys.i32_, r0));
                let inner_fn = tys.intern(TyKind::FnPtr(tys.mk_list(&[ref0]), tys.unit, FnHeader::RUST, 0));
                assert!(inner_fn.is_scratch());
                assert_eq!(tys.list(match *tys.kind(inner_fn) { TyKind::FnPtr(ps, ..) => ps, _ => unreachable!() }), &[ref0]);
            }
            assert!(*tys.kind(ref0) == TyKind::Ref(false, tys.i32_, r0));
            assert_eq!(tys.list(list), &[ref0]);
        }

        // Global interners did not grow from any of the scratch types, lists, rargs, or consts
        // (except possibly a permanent FnPtr erased target created by inner_fn's erasure).
        assert_eq!(tys.region_counts().1, before_rargs);
        assert_eq!(tys.list_const_counts().1, before_consts);
        // No global entry holds HAS_RE_INFER.
        for i in 0..tys.len() {
            let t = TyId(i as u32);
            assert!(!tys.flags(t).intersects(TypeFlags::HAS_RE_INFER), "global TyId({i}) unexpectedly has HAS_RE_INFER");
        }
        // Only at most the permanent erased FnPtr + its 1-element list could have been interned globally.
        assert!(tys.len() <= before_tys + 1);
        assert!(tys.list_const_counts().0 <= before_words + 2);
    }

    #[test]
    fn scratch_reclaims_across_scopes_and_parallel_threads() {
        let tys = std::sync::Arc::new(Types::new());
        // Pre-warm canonical erased ref so all scratch erasures hit global cache.
        let _ = tys.intern(TyKind::Ref(false, tys.i32_, RegionId::ERASED));
        let _ = tys.intern(TyKind::Tuple(tys.mk_list(&[
            tys.intern(TyKind::Ref(false, tys.i32_, RegionId::ERASED)),
            tys.intern(TyKind::Ref(false, tys.i32_, RegionId::ERASED)),
        ])));
        let before = tys.len();

        std::thread::scope(|s| {
            for tid in 0..4u32 {
                let tys = tys.clone();
                s.spawn(move || {
                    for round in 0..25u32 {
                        let _g = tys.enter_scratch();
                        for v in 0..40u32 {
                            let r = tys.intern_region(RegionKind::ReVar((tid * 50 + v) % 450));
                            let t1 = tys.intern(TyKind::Ref(false, tys.i32_, r));
                            let t2 = tys.intern(TyKind::Tuple(tys.mk_list(&[t1, t1])));
                            assert!(t1.is_scratch() && t2.is_scratch());
                            assert!(!tys.erase_regions(t2).is_scratch());
                            let _ = round;
                        }
                    }
                    super::trim_thread_pool();
                });
            }
        });
        assert_eq!(tys.len(), before);
    }

    #[test]
    #[should_panic(expected = "escaped its scope")]
    fn escaped_scratch_ty_panics_on_read() {
        let tys = Types::new();
        let leaked = {
            let _g = tys.enter_scratch();
            let r = tys.intern_region(RegionKind::ReVar(0));
            tys.intern(TyKind::Ref(false, tys.i32_, r))
        };
        let _ = tys.kind(leaked);
    }

    #[test]
    #[should_panic(expected = "escaped its scope")]
    fn escaped_inner_scratch_ty_panics_in_outer_scope() {
        let tys = Types::new();
        let _outer = tys.enter_scratch();
        let leaked_inner = {
            let _inner = tys.enter_scratch();
            let r = tys.intern_region(RegionKind::ReVar(3));
            tys.intern(TyKind::Ref(false, tys.u32_, r))
        };
        let _ = tys.kind(leaked_inner);
    }

    /// A panic in nested scopes, one of another interner, leaves the outer frame on top: its ids
    /// read back, new ones land in it, and the inner scopes' ids are refused.
    #[test]
    fn unwinding_nested_scopes_restores_the_outer_frame() {
        let (tys, other) = (Types::new(), Types::new());
        let refs = |t: &Types, v: u32| t.intern(TyKind::Ref(false, t.i32_, t.intern_region(RegionKind::ReVar(v))));
        let _outer = tys.enter_scratch();
        let outer = refs(&tys, 1);
        let mut inner = None;
        let mut entered = false;
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _a = tys.enter_scratch();
            inner = Some(refs(&tys, 2));
            let _b = other.enter_scratch();
            let foreign = refs(&other, 3);
            // below another interner's frame: read, found and interned in their own frames
            assert!(tys.contains(outer) && tys.contains(inner.unwrap()) && other.contains(foreign));
            assert_eq!(refs(&tys, 2), inner.unwrap());
            assert!(*tys.kind(outer) == TyKind::Ref(false, tys.i32_, tys.intern_region(RegionKind::ReVar(1))));
            entered = true;
            std::panic::resume_unwind(Box::new(()));
        })).unwrap_err();
        assert!(entered && tys.scratch_active() && !other.scratch_active());
        assert_eq!(refs(&tys, 1), outer);
        assert!(!tys.contains(inner.unwrap()));
        assert!(tys.contains(refs(&tys, 2)));
        drop(_outer);
        assert!(!tys.scratch_active() && !tys.contains(outer));
        assert!(super::TOP.with(|t| t.get().is_null()));
    }

    #[test]
    #[should_panic(expected = "scratch TyId cannot be serialized")]
    fn scratch_ty_cannot_be_serialized() {
        let tys = Types::new();
        let _g = tys.enter_scratch();
        let r = tys.intern_region(RegionKind::ReVar(0));
        let t = tys.intern(TyKind::Ref(false, tys.i32_, r));
        let mut buf = Vec::new();
        t.put(&mut buf);
    }

    #[test]
    fn typeck_and_borrowck_leave_zero_re_infer_types_in_global_tcx() {
        let src = r#"#![no_std]
            struct Wrapper<'a, T>(&'a T, &'a mut u32);
            trait Tr<'a> { fn get(&'a self) -> &'a u32; }
            impl<'a, T> Tr<'a> for Wrapper<'a, T> {
                fn get(&'a self) -> &'a u32 { self.1 }
            }
            fn pick<'a>(a: &'a u32, b: &'a u32, flag: bool) -> &'a u32 {
                if flag { a } else { b }
            }
            fn use_closure<'a>(x: &'a mut u32, y: &'a u32) -> u32 {
                let f = |z: &u32| -> u32 { *z + 1 };
                let r = pick(x, y, true);
                f(r)
            }
            fn generic_ref<'a, T: Copy>(w: &'a Wrapper<'a, T>) -> (&'a T, u32) {
                (w.0, *w.get())
            }
        "#;
        let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source(src, 2021, "scratch_e2e");
        let defs: Vec<DefId> = (0..prog.defs.len())
            .map(|i| DefId(i as u32))
            .filter(|&d| prog.def(d).krate == user && matches!(prog.def(d).kind, crate::program::DefKind::Fn | crate::program::DefKind::AssocFn))
            .collect();
        assert!(defs.len() >= 4);

        let state = EvalState::new();
        let mut checked_bodies = 0usize;
        for def in defs {
            let body = tcx.typeck(&prog, def);
            assert!(body.errors.is_empty(), "{:?}", body.errors);
            body.assert_no_scratch();
            if body.body.is_none() {
                continue;
            }
            let env = TypingEnv {
                limit: crate::tcx::RecursionLimit::for_item(&prog, def),
                param_env: body.param_env.unwrap_or_default(),
                mode: crate::tcx::TypingMode::borrowck(&tcx, &prog, def),
            };
            let cx = EvalCx::new(&prog, &tcx, env, &state);
            let verdict = crate::borrowck::check_body(&cx, &prog, &tcx, &body);
            assert!(verdict.errors.is_empty() && verdict.unchecked.is_empty(), "errors={:?} unchecked={:?}", verdict.errors, verdict.unchecked);
            checked_bodies += 1;
        }
        assert!(checked_bodies >= 4);

        // Zero global TyId entries should hold HAS_RE_INFER after full typeck + borrowck!
        let mut re_infer_global = 0usize;
        for i in 0..tcx.tys.len() {
            if tcx.tys.flags(TyId(i as u32)).intersects(TypeFlags::HAS_RE_INFER) {
                re_infer_global += 1;
            }
        }
        assert_eq!(re_infer_global, 0, "global Types retained {re_infer_global} HAS_RE_INFER entries");

        // Passing a scratch TyId into Tcx::is_freeze / resolve_instance_raw erases before caching.
        {
            let _g = tcx.tys.enter_scratch();
            let r = tcx.tys.intern_region(RegionKind::ReVar(0));
            let sref = tcx.tys.intern(TyKind::Ref(false, tcx.tys.u32_, r));
            assert!(sref.is_scratch());
            assert!(tcx.is_freeze(&prog, TypingEnv::fully_monomorphized(&prog), sref));
            let pick_def = (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| prog.def(d).krate == user && prog.name(d) == "pick").unwrap();
            let _ = tcx.resolve_instance_raw(&prog, TypingEnv::fully_monomorphized(&prog), pick_def, &[]);
            let _ = List::<TyId>::EMPTY;
            let _ = RegionArgsId::EMPTY;
        }
        // Re-check freeze outside the scratch scope (would panic if scratch TyId entered the cache key).
        assert!(tcx.is_freeze(&prog, TypingEnv::fully_monomorphized(&prog), tcx.tys.intern(TyKind::Ref(false, tcx.tys.u32_, RegionId::ERASED))));
    }

    #[test]
    fn scratch_isolates_non_region_infer_types_lists_consts_and_envs() {
        let tcx = Tcx::new();
        let tys = &tcx.tys;

        // Pre-intern one list/tuple with Infer(0) outside scratch to verify identity preservation.
        let tv0 = tys.intern(TyKind::Infer(0));
        assert!(!tv0.is_scratch(), "pre-interned Infer(0) stays permanent");
        let pre_list = tys.mk_list(&[tv0, tys.i32_]);
        let pre_tuple = tys.intern(TyKind::Tuple(pre_list));
        assert!(!pre_list.is_scratch() && !pre_tuple.is_scratch());

        let before_tys = tys.len();
        let before_rargs = tys.region_counts().1;
        let (before_words, before_consts) = tys.list_const_counts();

        {
            let _guard = tys.enter_scratch();

            // Pre-existing global items match identically inside scratch.
            assert_eq!(tys.mk_list(&[tv0, tys.i32_]), pre_list);
            assert_eq!(tys.intern(TyKind::Tuple(pre_list)), pre_tuple);

            // Direct non-region infer kinds above PRE_TY_VARS / IntVar / FloatVar / ConstKind::Infer.
            let tv_hi = tys.intern(TyKind::Infer(200));
            let iv0 = tys.intern(TyKind::IntVar(0));
            let fv0 = tys.intern(TyKind::FloatVar(0));
            let ct_inf = tys.intern_const(ConstKind::Infer(InferConst::Var(ConstVid(0))));
            assert!(tv_hi.is_scratch());
            assert!(iv0.is_scratch());
            assert!(fv0.is_scratch());
            assert!(ct_inf.is_scratch());
            assert_eq!(tv_hi, tys.intern(TyKind::Infer(200)));
            assert_eq!(iv0, tys.intern(TyKind::IntVar(0)));
            assert_eq!(fv0, tys.intern(TyKind::FloatVar(0)));
            assert_eq!(ct_inf, tys.intern_const(ConstKind::Infer(InferConst::Var(ConstVid(0)))));
            assert_eq!(tys.lookup(&TyKind::IntVar(0)), Some(iv0));

            // Lists containing permanent Infer(0) route to scratch, propagating to compound types.
            let list_tv0 = tys.mk_list(&[tv0, tys.u32_]);
            assert!(list_tv0.is_scratch());
            assert_eq!(tys.list(list_tv0), &[tv0, tys.u32_]);
            assert_eq!(list_tv0, tys.mk_list(&[tv0, tys.u32_]));

            let tup = tys.intern(TyKind::Tuple(list_tv0));
            let adt = tys.intern(TyKind::Adt(DefId(7), list_tv0, RegionArgsId::EMPTY));
            let slice = tys.intern(TyKind::Slice(iv0));
            let arr = tys.mk_array(fv0, ct_inf);
            let fn_ptr = tys.intern(TyKind::FnPtr(tys.mk_list(&[tv0]), iv0, FnHeader::RUST, 0));
            let dyn_binds = tys.mk_list(&[(DefId(11), tv0, 0u32)]);
            assert!(dyn_binds.is_scratch());
            let re_static = tys.intern_region(RegionKind::ReStatic);
            let dyn_ty = tys.intern(TyKind::Dyn(DefId(10), List::EMPTY, dyn_binds, RegionArgsId::EMPTY, re_static, 0, List::EMPTY));
            assert!(tup.is_scratch() && adt.is_scratch() && slice.is_scratch() && arr.is_scratch() && fn_ptr.is_scratch() && dyn_ty.is_scratch());

            // Pure HAS_NON_REGION_INFER erases regions to itself (still scratch).
            let ref_erased = tys.intern(TyKind::Ref(false, tv0, RegionId::ERASED));
            assert!(ref_erased.is_scratch());
            assert_eq!(tys.erase_regions(ref_erased), ref_erased);

            // Mixed HAS_NON_REGION_INFER | HAS_RE_INFER erases regions to the scratch erased form.
            let r0 = tys.intern_region(RegionKind::ReVar(0));
            let ref_mixed = tys.intern(TyKind::Ref(false, tv0, r0));
            assert!(ref_mixed.is_scratch());
            assert_eq!(tys.erase_regions(ref_mixed), ref_erased);
            assert!(tys.erase_regions(ref_mixed).is_scratch());

            // ConstKind::Alias and ValTree branches carrying Infer stay in scratch.
            let ct_alias = tys.intern_const(ConstKind::Alias(IsRigid::No, AliasConst {
                kind: AliasConstKind::Anon { def_id: DefId(55) },
                args: tys.mk_list(&[GenericArg::Type(tv0), GenericArg::Const(ct_inf)]),
            }));
            assert!(ct_alias.is_scratch());
            let leaf = Const::new_value(tys, ValTree::from_scalar_int(tys, ScalarInt::try_from_uint(3, 4).unwrap()), iv0);
            assert!(leaf.is_scratch());
            let branch = ValTree::from_branches(tys, &[leaf]);
            let agg = Const::new_value(tys, branch, tup);
            assert!(agg.is_scratch());

            // ParamEnv referencing Infer(0) stays in scratch.
            let pred = Predicate::dummy(PredicateKind::Clause(ClauseKind::TypeOutlives(tv0, re_static)));
            let env_id = tcx.intern_param_env(ParamEnv { clauses: vec![pred.clone()].into() });
            assert!(env_id.is_scratch());
            assert_eq!(tcx.param_env_by_id(env_id).clauses.as_ref(), &[pred]);
            assert!(tcx.param_env_flags(env_id) & TypeFlags::HAS_NON_REGION_INFER.bits() != 0);
        }

        // Exact zero growth in global Types, Lists, RegionArgs, and ConstInterner.
        assert_eq!(tys.len(), before_tys);
        assert_eq!(tys.region_counts().1, before_rargs);
        assert_eq!(tys.list_const_counts(), (before_words, before_consts));
    }

    #[test]
    fn scratch_non_region_infer_queries_do_not_pollute_permanent_caches() {
        let src = r#"#![no_std]
            struct Wrap<T>(T);
            struct DropWrap<T>(T);
            impl<T> Drop for DropWrap<T> { fn drop(&mut self) {} }
            fn id<T>(x: T) -> T { x }
        "#;
        let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source(src, 2021, "scratch_m3b_queries");
        let find_def = |name: &str| (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| prog.def(d).krate == user && prog.name(d) == name).unwrap();
        let wrap_def = find_def("Wrap");
        let drop_wrap_def = find_def("DropWrap");
        let id_def = find_def("id");

        let env = TypingEnv::fully_monomorphized(&prog);
        let layouts = Layouts::new();
        let lcx = LayoutCx::new(&prog);

        {
            let _g = tcx.tys.enter_scratch();
            let tv0 = tcx.tys.intern(TyKind::Infer(0));
            let iv0 = tcx.tys.intern(TyKind::IntVar(0));
            let fv0 = tcx.tys.intern(TyKind::FloatVar(0));

            let wrap_inf = tcx.tys.intern(TyKind::Adt(wrap_def, tcx.tys.mk_list(&[tv0]), RegionArgsId::EMPTY));
            let drop_inf = tcx.tys.intern(TyKind::Adt(drop_wrap_def, tcx.tys.mk_list(&[tv0]), RegionArgsId::EMPTY));
            let num_tup = tcx.tys.intern(TyKind::Tuple(tcx.tys.mk_list(&[iv0, fv0])));
            let unsized_tup = tcx.tys.intern(TyKind::Tuple(tcx.tys.mk_list(&[tv0, tcx.tys.intern(TyKind::Slice(tv0))])));
            assert!(wrap_inf.is_scratch() && drop_inf.is_scratch() && num_tup.is_scratch() && unsized_tup.is_scratch());

            let re_static = tcx.tys.intern_region(RegionKind::ReStatic);
            let pred = Predicate::dummy(PredicateKind::Clause(ClauseKind::TypeOutlives(tv0, re_static)));
            let scratch_env = TypingEnv {
                param_env: tcx.intern_param_env(ParamEnv { clauses: vec![pred].into() }),
                ..env
            };
            assert!(scratch_env.param_env.is_scratch());

            // Type queries bypass permanent caches cleanly on scratch types and scratch ParamEnvIds.
            assert!(!tcx.is_freeze(&prog, env, wrap_inf));
            assert!(tcx.is_freeze(&prog, scratch_env, tcx.tys.u32_));
            assert!(tcx.needs_drop(&prog, env, drop_inf));
            assert!(tcx.needs_drop(&prog, env, wrap_inf));
            assert!(!tcx.needs_drop(&prog, env, num_tup));
            assert!(!tcx.needs_drop(&prog, scratch_env, tcx.tys.u32_));
            assert_eq!(tcx.try_normalize_erasing_regions(&prog, env, wrap_inf), Ok(wrap_inf));
            let _ = tcx.resolve_instance_raw(&prog, env, id_def, &[tv0]);

            // Layout queries compute without touching LTable::slot for scratch TyIds.
            let _ = layouts.of(&lcx, &tcx, wrap_inf);
            let _ = layouts.of(&lcx, &tcx, num_tup);
            assert!(!layouts.is_unsized(&lcx, &tcx, wrap_inf));
            assert!(layouts.is_unsized(&lcx, &tcx, unsized_tup));
            assert!(!layouts.is_too_big(wrap_inf));
            assert!(!layouts.size_overflows(&lcx, &tcx, wrap_inf));
            assert!(layouts.laid_out().iter().all(|(t, _)| !t.is_scratch()));
        }

        // Permanent queries after scratch drop work cleanly with zero leaked scratch entries.
        let wrap_u32 = tcx.tys.intern(TyKind::Adt(wrap_def, tcx.tys.mk_list(&[tcx.tys.u32_]), RegionArgsId::EMPTY));
        let drop_u32 = tcx.tys.intern(TyKind::Adt(drop_wrap_def, tcx.tys.mk_list(&[tcx.tys.u32_]), RegionArgsId::EMPTY));
        assert!(!wrap_u32.is_scratch() && !drop_u32.is_scratch());
        assert!(tcx.is_freeze(&prog, env, wrap_u32));
        assert!(!tcx.needs_drop(&prog, env, wrap_u32));
        assert!(tcx.needs_drop(&prog, env, drop_u32));
        assert_eq!(layouts.of(&lcx, &tcx, wrap_u32).size, 4);
        assert!(!layouts.is_unsized(&lcx, &tcx, wrap_u32));
        assert!(layouts.laid_out().iter().all(|(t, _)| !t.is_scratch()));
    }

    #[test]
    #[should_panic(expected = "escaped its scope")]
    fn escaped_non_region_infer_ty_panics_on_read() {
        let tys = Types::new();
        let leaked = {
            let _g = tys.enter_scratch();
            let tv0 = tys.intern(TyKind::Infer(0));
            tys.intern(TyKind::Tuple(tys.mk_list(&[tv0, tys.u32_])))
        };
        let _ = tys.kind(leaked);
    }

    #[test]
    #[should_panic(expected = "escaped its scope")]
    fn escaped_non_region_infer_list_panics_on_read() {
        let tys = Types::new();
        let leaked = {
            let _g = tys.enter_scratch();
            let tv0 = tys.intern(TyKind::Infer(0));
            tys.mk_list(&[tv0, tys.u32_])
        };
        let _ = tys.list(leaked);
    }

    #[test]
    #[should_panic(expected = "escaped its scope")]
    fn escaped_non_region_infer_const_panics_on_read() {
        let tys = Types::new();
        let leaked = {
            let _g = tys.enter_scratch();
            tys.intern_const(ConstKind::Infer(InferConst::Var(ConstVid(0))))
        };
        let _ = tys.const_kind(leaked);
    }

    #[test]
    #[should_panic(expected = "escaped its scope")]
    fn escaped_non_region_infer_env_panics_on_read() {
        let tcx = Tcx::new();
        let leaked = {
            let _g = tcx.tys.enter_scratch();
            let tv0 = tcx.tys.intern(TyKind::Infer(0));
            let re_static = tcx.tys.intern_region(RegionKind::ReStatic);
            let pred = Predicate::dummy(PredicateKind::Clause(ClauseKind::TypeOutlives(tv0, re_static)));
            tcx.intern_param_env(ParamEnv { clauses: vec![pred].into() })
        };
        let _ = tcx.param_env_by_id(leaked);
    }

    #[test]
    fn typeck_and_borrowck_leave_only_pre_ty_vars_in_global_tcx() {
        let src = r#"#![no_std]
            struct Pair<A, B>(A, B);
            trait Map<T> { type Out; fn map(&self, x: T) -> Self::Out; }
            impl<T> Map<T> for u32 {
                type Out = Pair<u32, T>;
                fn map(&self, x: T) -> Self::Out { Pair(*self, x) }
            }
            fn infer_heavy<T: Copy>(x: T, flag: bool) -> (u32, f64, Pair<u32, T>) {
                let n = if flag { 1 } else { 2 };
                let f = if flag { 1.5 } else { 2.5 };
                let p = n.map(x);
                let arr = [n, 3, 4];
                let clos = |v| v + arr[0];
                (clos(n), f, p)
            }
        "#;
        let (prog, tcx, user) = crate::borrowck::mir_source_tests::load_source(src, 2021, "scratch_m3b_e2e");
        let defs: Vec<DefId> = (0..prog.defs.len())
            .map(|i| DefId(i as u32))
            .filter(|&d| prog.def(d).krate == user && matches!(prog.def(d).kind, crate::program::DefKind::Fn | crate::program::DefKind::AssocFn))
            .collect();
        let state = EvalState::new();
        for def in defs {
            let body = tcx.typeck(&prog, def);
            assert!(body.errors.is_empty(), "{:?}", body.errors);
            body.assert_no_scratch();
            if body.body.is_none() { continue; }
            let env = TypingEnv {
                limit: crate::tcx::RecursionLimit::for_item(&prog, def),
                param_env: body.param_env.unwrap_or_default(),
                mode: crate::tcx::TypingMode::borrowck(&tcx, &prog, def),
            };
            let cx = EvalCx::new(&prog, &tcx, env, &state);
            let verdict = crate::borrowck::check_body(&cx, &prog, &tcx, &body);
            assert!(verdict.errors.is_empty() && verdict.unchecked.is_empty(), "errors={:?} unchecked={:?}", verdict.errors, verdict.unchecked);
        }

        let mut re_infer_global = 0usize;
        let mut non_pre_infer_global = 0usize;
        for i in 0..tcx.tys.len() {
            let t = TyId(i as u32);
            let fl = tcx.tys.flags(t);
            if fl.intersects(TypeFlags::HAS_RE_INFER) {
                re_infer_global += 1;
            }
            if fl.intersects(TypeFlags::HAS_NON_REGION_INFER) {
                if !matches!(tcx.tys.kind(t), TyKind::Infer(v) if (*v as usize) < 100) {
                    non_pre_infer_global += 1;
                }
            }
        }
        assert_eq!(re_infer_global, 0, "global Types retained {re_infer_global} HAS_RE_INFER entries");
        assert_eq!(non_pre_infer_global, 0, "global Types retained {non_pre_infer_global} non-pre-interned HAS_NON_REGION_INFER entries");
    }

    #[test]
    fn mk_list_no_cross_type_word_aliasing_under_scratch() {
        let (tys, control) = (Types::new(), Types::new());
        let re = tys.intern_region(RegionKind::ReVar(0));
        let (w0, _) = tys.list_const_counts();
        let (c0, _) = control.list_const_counts();
        let _guard = tys.enter_scratch();
        let l1 = tys.mk_list(&[GenericArg::Lifetime(re)]);
        // A permanent list of another element type, interned while the scratch list is live.
        let t = tys.mk_list(&[TyId(0), TyId(1)]);
        let l2 = tys.mk_list(&[GenericArg::Lifetime(re)]);
        assert!(l1.is_scratch(), "a ReVar argument list lives in the frame");
        assert!(!t.is_scratch(), "a TyId list without inference variables is permanent");
        assert_eq!(l1, l2, "re-interning finds the frame's list");
        assert_ne!(l1.raw(), t.raw(), "lists of different element types share an id");
        assert_eq!(tys.list(l2), &[GenericArg::Lifetime(re)]);
        assert_eq!(tys.list(t), &[TyId(0), TyId(1)]);
        // The permanent arena took the TyId list and nothing for the GenericArg list.
        control.mk_list(&[TyId(0), TyId(1)]);
        assert_eq!(tys.list_const_counts().0 - w0, control.list_const_counts().0 - c0, "permanent lists grew for a scratch argument list");
    }

    #[test]
    fn scratch_isolates_trait_ref_alias_const_and_canonical_goal_has_no_scratch() {
        use crate::infer::opaque_types::OpaqueTypeKey;
        use crate::infer::InferCtxt;
        use crate::next_solver::canonical::{canonicalize_goal, CanonicalQueryInput};
        use crate::next_solver::{AliasTerm, ClausePolarity, Goal, ProjectionClause, Term, TraitClause, TraitRef};
        use crate::tcx::{ParamEnvId, TypingMode};
        use std::hash::{Hash, Hasher};
        let hash = |x: &CanonicalQueryInput| { let mut h = crate::fxhash::FxHasher::default(); x.hash(&mut h); h.finish() };
        let tcx = Tcx::new();
        let tys = &tcx.tys;
        let bound = tys.mk_anon_bound_regions(1);
        let (inputs, hashes) = {
            let _guard = tys.enter_scratch();
            let infcx = InferCtxt::new(&tcx, TypingMode::PostAnalysis, Default::default());
            let (ty, re) = (infcx.next_ty_var(), infcx.next_region_var());
            let before = tys.list_const_counts();
            let args = [GenericArg::Type(ty), GenericArg::Lifetime(re)];
            let trait_ref = TraitRef::new(tys, DefId(1), &args);
            let alias = AliasConst::new(tys, AliasConstKind::Anon { def_id: DefId(2) }, &args);
            let ct = tys.intern_const(ConstKind::Alias(IsRigid::No, alias));
            let key = OpaqueTypeKey::new(tys, DefId(3), &[GenericArg::Lifetime(re)]);
            let trait_pred = Predicate { kind: PredicateKind::Clause(ClauseKind::Trait(TraitClause { trait_ref, polarity: ClausePolarity::Positive })), bound_vars: bound };
            let proj_pred = Predicate::dummy(PredicateKind::Clause(ClauseKind::Projection(ProjectionClause { projection_term: AliasTerm::from_const(alias), term: Term::Ty(ty) })));
            assert!(trait_ref.args.is_scratch(), "TraitRef args");
            assert!(alias.args.is_scratch(), "AliasConst args");
            assert!(ct.is_scratch(), "alias constant");
            assert!(key.args.is_scratch(), "OpaqueTypeKey args");
            assert!(trait_pred.has_scratch() && proj_pred.has_scratch(), "predicates");
            assert_eq!(tys.list_const_counts(), before, "permanent lists or constants grew");
            let mut inputs = Vec::new();
            for (predicate, opaques) in [(trait_pred, vec![]), (proj_pred, vec![(key, ty)])] {
                let goal = Goal { param_env: ParamEnvId::EMPTY, predicate };
                assert!(goal.has_scratch());
                let (values, input) = canonicalize_goal(&infcx, &goal, &opaques, TypingMode::PostAnalysis);
                assert!(!input.has_scratch(), "canonical input names a scratch id: {input:?}");
                assert_eq!(tys.list(input.canonical.var_kinds).len(), values.len());
                inputs.push(input);
            }
            let hashes: Vec<u64> = inputs.iter().map(hash).collect();
            (inputs, hashes)
        };
        // After the frame is gone the inputs still read and hash the same.
        for (input, h) in inputs.iter().zip(hashes) {
            assert_eq!(hash(input), h, "canonical input hash changed after the frame dropped");
            let goal = input.canonical.value.goal;
            let _ = tys.list(input.canonical.var_kinds);
            let _ = tys.list(input.canonical.value.predefined_opaques_in_body);
            if let PredicateKind::Clause(ClauseKind::Trait(t)) = goal.predicate.kind {
                assert_eq!(tys.list(t.trait_ref.args).len(), 2);
            }
        }
    }
}

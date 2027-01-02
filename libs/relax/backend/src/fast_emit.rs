//! Tier-1.5 baseline emission (W2.1): a baseline body (`Func::baseline`) the streaming emitters
//! take whole is planned here without a RIR clone or register allocation. Large frames retain
//! the baseline slot coloring. The host's streaming emitter (`arm64::fast_emit`,
//! `x64::fast_emit`) emits the planned body. Anything this plan does not take returns `None` and the function goes to
//! the regular baseline path unchanged.
//!
//! The plan (`prepare_fast`):
//! - Phase 1, one scan of every instruction: eligibility, per-vreg block / use / def facts, call
//!   epochs (a value live across a call), loops (back edges: a successor at or before its block),
//!   pure single-def values rebuilt at each use (constants, symbol and frame addresses), and the
//!   static frame-slot provenance of single-def pointers.
//! - Phase 2, Micro-SROA without touching the RIR: a slot of at most 48 bytes whose address only
//!   ever serves as the base of scalar loads and stores (directly or through single-def `+ k`
//!   copies), or whole copies, becomes up to six scalar values ("cells") that
//!   compete for registers like any other value; its address code emits nothing.
//! - Phase 3, `coalesce`: a value that equals another one wherever it is read is that one
//!   (`FastPlanScratch::root`): moves, loads of cells, extensions of extended values.
//! - Phase 4: canonical homes. A value (or cell) of one block only (or of a chain of blocks that
//!   run one after the other: `FastPlanScratch::chain`), defined there before its uses and never
//!   live across a call, is block-local: it lives in the emitter's per-block cache of caller-saved
//!   registers. Every other one gets a canonical home: a register for the whole
//!   function where that is smaller than a frame word or a loop reads it, else an 8-byte frame
//!   word. Leaves, loop values and floating-point values proven dead across all calls take
//!   caller-saved registers first. Then the frame layout.
//!
//! The per-block register cache (`RegCache`) is shared bookkeeping; the emitters emit its loads,
//! spills and flushes. A block with one predecessor starts with what that one left cached
//! (`RegCache::end_block`). A block that only jumps is not emitted (`FastPlanScratch::thread`).
//! `RELAX_OPT=-fastbase`: never taken.
//!
//! Its per-function tables live in a per-thread memo (`FAST_PLAN_SCRATCH`, retired by a settle
//! rebuild), kept between functions through `regalloc::scratch_ready` / `scratch_keep`.

use crate::regalloc::MLoc;
use crate::rir::*;

/// What a host's streaming emitter offers the plan.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FastArchCfg {
    /// Pinned callee-saved GP registers in assignment priority order.
    pub pinned_int: &'static [u8],
    /// Pinned callee-saved FP registers (low 64 bits).
    pub pinned_flt: &'static [u8],
    /// Caller-saved GP pool of the per-block cache.
    pub caller_int: &'static [u8],
    /// Caller-saved FP pool of the per-block cache.
    pub caller_flt: &'static [u8],
    /// Integer argument registers in order.
    pub arg_int: &'static [u8],
    /// The integer result registers.
    pub ret_int: [u8; 2],
    /// GP registers and their limit in a leaf. FP leaves use the full caller bank.
    pub leaf_int: &'static [u8],
    pub leaf_int_max: u8,
    /// Leading caller registers for values dead at calls. Excludes results and fixed operands.
    pub pin_regs: [u8; 2],
    pub flt_arg_regs: u8,
    /// Code bytes of a frame store, a frame load, a register move, and a callee-saved
    /// register's save and restore.
    pub cost: [i32; 4],
    /// C ABI with the same scalar argument registers as a slot call.
    pub c_abi: crate::cabi::Target,
    pub tail: crate::tail::Arch,
    /// `Inst::Coverage` is emitted inline
    pub supports_coverage: bool,
    pub supports_locked_rmw: bool,
    pub supports_popcnt: bool,
    pub supports_fma: bool,
}

pub(crate) const MAX_FAST_INSTS: usize = 32_768;
pub(crate) const MAX_FAST_VREGS: usize = 65_535;
pub(crate) const MAX_FAST_SLOTS: usize = 8_192;
/// Below the baseline sharing threshold, lay out the unpromoted slots inline.
const SHARE_SLOT_BYTES: u64 = 4096;
/// The frame words every value without a register takes (canonical homes and block-local
/// spills, never shared): past this the regular path, whose allocator shares them, keeps deep
/// recursion's frames small.
pub(crate) const MAX_FAST_HOME_BYTES: u32 = 8192;
/// A leaf cannot stack these frames recursively. Both emitters probe large frames.
const MAX_LEAF_HOME_BYTES: u32 = 32_768;

const CROSS_BLK: u32 = u32::MAX;
pub(crate) const NO_HOME: i32 = i32::MIN;
pub(crate) const NO_SLOT: u32 = u32::MAX;
/// a free register in `RegCache`
pub(crate) const FREE: u32 = u32::MAX;

/// Canonical home of a value (a vreg or a Micro-SROA cell).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FastHome {
    /// Block-local, never live across a call: the per-block cache only (spilled to the block
    /// spill area under pressure).
    Local,
    /// A GP register for the whole function: callee-saved, or caller-saved when dead at calls.
    PinnedInt(u8),
    /// An FP register for the whole function (its low 64 bits), as `PinnedInt`.
    PinnedFlt(u8),
    /// An 8-byte frame word (arm64: `[sp + off]`, `off >= out_args_bytes`).
    Stack(i32),
    /// A pure single-definition value rebuilt at each use (`FastPlanScratch::v_remat`, or a frame
    /// address `v_slot_ptr` names): no storage, its definition emits nothing.
    Remat,
    /// Never read (no use; or the address of a promoted slot): its definitions emit nothing when
    /// pure, else write a scratch register.
    Dead,
}

/// Per-slot Micro-SROA disposition (0 RIR mutation).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FastSlot {
    /// No storage. Even SP+0 may belong to another, live slot.
    Unused,
    /// In the frame at `[sp + off]`.
    Stack(i32),
    /// Consecutive scalar cells starting here, with layout in the slot scan.
    Cells(u32),
}

/// Static pointer provenance of a single-def vreg: `slot`'s address + `off`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct SlotPtr {
    pub slot: u32,
    pub off: i32,
}

impl SlotPtr {
    pub const NONE: SlotPtr = SlotPtr { slot: NO_SLOT, off: 0 };
}

/// A pure value rebuilt at each use (`FastHome::Remat`), besides frame addresses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FastRemat {
    No,
    Const(i64),
    /// (bits, f64)
    FConst(u64, bool),
    /// `Reloc::Sym`: a non-domain symbol's value
    Sym(Sym),
    /// `Reloc::Thunk`: a slot's callable address
    Thunk(u32),
}

/// slot scan flags
const SS_REF: u8 = 1;
const SS_ESC: u8 = 2;
/// A whole-slot copy reads or writes it.
const SS_COPY: u8 = 4;
const MAX_FIELDS: usize = 6;
const MAX_SLOT_BYTES: u32 = MAX_FIELDS as u32 * 8;

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct SlotField {
    off: u8,
    bytes: u8,
    /// 0 I, 1 F32, 2 F64
    cls: u8,
}

/// Fields start on word boundaries, or a pair can split at byte four.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct SlotScan {
    /// Start of the prospective cells in the value table, before compaction.
    first: u32,
    flags: u8,
    present: u8,
    stored: u8,
    fields: [SlotField; MAX_FIELDS],
    /// What every stored value is extended from (`ext_join`, 0 before the first store).
    ext: [u8; MAX_FIELDS],
}

impl SlotScan {
    fn capacity(size: u32) -> usize {
        if size <= 4 { 1 } else { size.div_ceil(8).max(2) as usize }
    }

    fn index(off: i32) -> usize {
        if off == 4 { 1 } else { off as usize / 8 }
    }

    /// Whole copies must carry every byte. Gaps take an integer cell.
    /// Only a read-only integer field may widen into the rest of its word.
    fn settle(&mut self, size: u32) -> bool {
        self.ext.fill(64);
        let half = self.fields[1].off == 4 || self.fields[1].bytes == 0 && size == 8 && self.fields[0].bytes == 4;
        let mut off = 0;
        for (k, field) in self.fields.iter_mut().enumerate() {
            if off == size { break; }
            let end = if half && k == 0 { 4 } else if half { size } else { (off + 8).min(size) };
            let room = (end - off) as u8;
            if !matches!(room, 1 | 2 | 4 | 8) { return false; }
            if field.bytes != 0 && (field.off as u32 != off || field.bytes > room
                || field.bytes < room && (field.cls != 0 || self.stored & (1 << k) != 0)) {
                return false;
            }
            field.off = off as u8;
            field.bytes = room;
            self.present |= 1 << k;
            off = end;
        }
        off == size
    }

    /// Slots accessed only through scalar operations may have untouched fields.
    fn cell(&self, first: u32, k: usize) -> u32 {
        first + (self.present & ((1 << k) - 1)).count_ones()
    }
}

fn cls_code(c: Cls) -> u8 {
    match c {
        Cls::F32 => 1,
        Cls::F64 => 2,
        _ => 0,
    }
}

fn code_cls(c: u8) -> Cls {
    match c {
        1 => Cls::F32,
        2 => Cls::F64,
        _ => Cls::I,
    }
}

/// The class and byte width of a scalar memory access.
pub(crate) fn mem_cls_bytes(m: Mem) -> (Cls, u8) {
    match m {
        Mem::Int(n, _) => (Cls::I, n),
        Mem::F32 => (Cls::F32, 4),
        Mem::F64 => (Cls::F64, 8),
    }
}

/// A value's state in the per-block register cache.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ValState {
    /// In its home (a pinned register, its frame word; a block-local value: not defined yet in
    /// this block, or dead).
    Home,
    /// Cached in caller-saved GP register `reg` (dirty: `RegCache::int_dirty` bit).
    InInt(u8),
    /// Cached in caller-saved FP register `reg` (dirty: `RegCache::flt_dirty` bit).
    InFlt(u8),
    /// A block-local value spilled to its frame word (sp offset), which holds it.
    Evicted(i32),
    /// Computed into the pinned register its one reader, a move, copies it to.
    Sunk,
}

/// What a cache allocation displaced: the register's value goes to its frame word first.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Evict {
    pub reg: u8,
    pub off: i32,
}

/// The variable-sized part of the register cache, reused between functions.
#[derive(Default)]
pub(crate) struct CacheScratch {
    val_state: Vec<ValState>,
    local_spill: Vec<i32>,
    touched: Vec<u32>,
    snap_at: Vec<(u32, u32, u32)>,
    snaps: Vec<(u32, bool, u8, bool)>,
}

/// One owner per physical register (16 per bank on x64, 32 on arm64).
/// Only touched values need resetting between blocks.
pub(crate) struct RegCache<'a, const REGS: usize> {
    pub val_state: &'a mut [ValState],
    /// per vreg: the frame word a block-local value was spilled to (NO_HOME: none yet)
    pub local_spill: &'a mut [i32],
    /// values whose state is not `Home`
    touched: &'a mut Vec<u32>,
    int_owner: [u32; REGS],
    flt_owner: [u32; REGS],
    pub int_dirty: u32,
    pub flt_dirty: u32,
    next_local_spill: u32,
    rr_int: usize,
    rr_flt: usize,
    /// the block being emitted can run again: a value read before this point may be read later
    in_loop: bool,
    /// the chain of the block emitted last
    chain: u32,
    /// Per block: its range of `snaps` and the number of incoming edges seen.
    snap_at: &'a mut [(u32, u32, u32)],
    /// (value, float, register, dirty): frame values left cached on every incoming edge
    snaps: &'a mut Vec<(u32, bool, u8, bool)>,
}

impl CacheScratch {
    /// Ready for a function of `n_vals` values and `n_blocks` blocks.
    pub fn start<const REGS: usize>(&mut self, n_vals: usize, n_blocks: usize) -> RegCache<'_, REGS> {
        if n_blocks > 1 {
            reset_vec(&mut self.snap_at, n_blocks, (0, 0, 0));
            crate::regalloc::scratch_ready(&mut self.snaps, 64);
        }
        crate::regalloc::scratch_ready(&mut self.val_state, n_vals);
        self.val_state.resize(n_vals, ValState::Home);
        crate::regalloc::scratch_ready(&mut self.local_spill, n_vals);
        self.local_spill.resize(n_vals, NO_HOME);
        crate::regalloc::scratch_ready(&mut self.touched, 16);
        RegCache {
            val_state: &mut self.val_state, local_spill: &mut self.local_spill,
            touched: &mut self.touched, snap_at: &mut self.snap_at, snaps: &mut self.snaps,
            int_owner: [FREE; REGS], flt_owner: [FREE; REGS], int_dirty: 0, flt_dirty: 0,
            next_local_spill: 0, rr_int: 0, rr_flt: 0, in_loop: false, chain: 0,
        }
    }
}

impl<const REGS: usize> RegCache<'_, REGS> {
    /// Back to every value at home (a block start, after a call): O(touched).
    pub fn reset(&mut self) {
        for &v in self.touched.iter() {
            self.val_state[v as usize] = ValState::Home;
        }
        self.touched.clear();
        self.int_owner = [FREE; REGS];
        self.flt_owner = [FREE; REGS];
        self.int_dirty = 0;
        self.flt_dirty = 0;
    }

    /// A block's start: the next one of a chain goes on with everything; else the block spill
    /// area is free again and the registers hold what the block's one predecessor left in them.
    pub fn begin_block(&mut self, bi: usize, plan: &FastPlanScratch) {
        self.in_loop = plan.is_loop_block[bi] & 1 != 0;
        if std::mem::replace(&mut self.chain, plan.chain[bi]) == plan.chain[bi] {
            return;
        }
        self.reset();
        self.next_local_spill = 0;
        let (at, n, seen) = self.snap_at[bi];
        // A missing edge (including the extra predecessor of an unwind pad)
        // rules out inheriting any register.
        if n == 0 || seen != plan.preds[bi] { return; }
        for k in at as usize..(at + n) as usize {
            let (v, flt, r, dirty) = self.snaps[k];
            self.claim(flt, r, v, dirty);
        }
    }

    /// No read of `v` can follow position `pos` (one at `pos` may be still to come). Blocks are
    /// emitted in position order, and a block that an earlier position can follow is in a loop.
    pub fn dead_before(&self, v: u32, pos: u32, plan: &FastPlanScratch) -> bool {
        plan.life[v as usize].last_use < pos && (plan.homes[v as usize] == FastHome::Local || !self.in_loop)
    }

    /// Whether register `r` can take another value at `pos` with nothing to store or reload.
    pub fn vacant(&self, flt: bool, r: u8, pos: u32, plan: &FastPlanScratch) -> bool {
        let o = self.owner(flt, r);
        o == FREE || self.dead_before(o, pos, plan)
    }

    pub fn set(&mut self, v: u32, st: ValState) {
        if self.val_state[v as usize] == ValState::Home && st != ValState::Home {
            self.touched.push(v);
        }
        self.val_state[v as usize] = st;
    }

    /// `v` now lives in register `r` of its bank (`flt`), dirty or not; `r` loses its old owner.
    pub fn claim(&mut self, flt: bool, r: u8, v: u32, dirty: bool) {
        self.release(flt, r);
        // a value is in one register at most
        match self.val_state[v as usize] {
            ValState::InInt(o) if !flt => self.release(false, o),
            ValState::InFlt(o) if flt => self.release(true, o),
            _ => {}
        }
        let bit = 1u32 << r;
        if flt {
            self.flt_owner[r as usize] = v;
            if dirty { self.flt_dirty |= bit } else { self.flt_dirty &= !bit }
        } else {
            self.int_owner[r as usize] = v;
            if dirty { self.int_dirty |= bit } else { self.int_dirty &= !bit }
        }
        self.set(v, if flt { ValState::InFlt(r) } else { ValState::InInt(r) });
    }

    /// Register `r` holds nothing; its old owner (if this is its register) is back home.
    pub fn release(&mut self, flt: bool, r: u8) {
        let owners = if flt { &mut self.flt_owner } else { &mut self.int_owner };
        let o = owners[r as usize];
        owners[r as usize] = FREE;
        if flt { self.flt_dirty &= !(1 << r) } else { self.int_dirty &= !(1 << r) }
        if o != FREE {
            let here = if flt { ValState::InFlt(r) } else { ValState::InInt(r) };
            if self.val_state[o as usize] == here {
                self.val_state[o as usize] = ValState::Home;
            }
        }
    }

    pub fn owner(&self, flt: bool, r: u8) -> u32 {
        if flt { self.flt_owner[r as usize] } else { self.int_owner[r as usize] }
    }

    pub fn dirty(&self, flt: bool, r: u8) -> bool {
        (if flt { self.flt_dirty } else { self.int_dirty }) & (1 << r) != 0
    }

    /// The register `v` is cached in (its bank's).
    pub fn reg_of(&self, v: u32) -> Option<u8> {
        match self.val_state[v as usize] {
            ValState::InInt(r) | ValState::InFlt(r) => Some(r),
            _ => None,
        }
    }

    /// A register of `pool` for a new occupant at position `pos`, never one of `avoid`: a free
    /// one, a dead block-local value's, a clean canonical value's, else a victim whose value goes
    /// to its frame word (the `Evict` to emit before the register is written). Block-local values
    /// spilled get their frame word from the block spill area at `local_base`.
    pub fn pick(&mut self, flt: bool, pool: &[u8], avoid: u32, pos: u32, plan: &FastPlanScratch, local_base: i32) -> (u8, Option<Evict>) {
        let ok = |r: u8| avoid & (1 << r) == 0;
        for &r in pool {
            if ok(r) && self.owner(flt, r) == FREE {
                return (r, None);
            }
        }
        // a value past its last use (strictly: one read at `pos` may be an operand still to be
        // fetched)
        for &r in pool {
            if ok(r) && self.vacant(flt, r, pos, plan) {
                self.release(flt, r);
                return (r, None);
            }
        }
        // a canonical value whose home holds it
        for &r in pool {
            if ok(r) && !self.dirty(flt, r) && matches!(plan.homes[self.owner(flt, r) as usize], FastHome::Stack(_)) {
                self.release(flt, r);
                return (r, None);
            }
        }
        // one whose frame word is to be written anyway: a block-local value goes last
        // (`local_pressure` counts on it)
        for &r in pool {
            if ok(r) && matches!(plan.homes[self.owner(flt, r) as usize], FastHome::Stack(_)) {
                return (r, self.evict(flt, r, pos, plan, local_base));
            }
        }
        let n = pool.len();
        let start = if flt { self.rr_flt } else { self.rr_int };
        for k in 0..n {
            let r = pool[(start + k) % n];
            if !ok(r) {
                continue;
            }
            if flt { self.rr_flt = (start + k + 1) % n } else { self.rr_int = (start + k + 1) % n }
            let ev = self.evict(flt, r, pos, plan, local_base);
            return (r, ev);
        }
        unreachable!("fast_emit: every register of the pool is an operand of one instruction")
    }

    /// Empties register `r` (a fixed-register need or a victim): its value goes home first when
    /// it is still needed there. Returns the store to emit.
    pub fn evict(&mut self, flt: bool, r: u8, pos: u32, plan: &FastPlanScratch, local_base: i32) -> Option<Evict> {
        let o = self.owner(flt, r);
        if o == FREE {
            return None;
        }
        let dirty = self.dirty(flt, r);
        self.release(flt, r);
        if self.dead_before(o, pos, plan) {
            return None;
        }
        match plan.homes[o as usize] {
            FastHome::Stack(off) if dirty => Some(Evict { reg: r, off }),
            FastHome::Local => {
                // (one word a value: a later definition of it goes to the same)
                if self.local_spill[o as usize] == NO_HOME {
                    self.local_spill[o as usize] = local_base + 8 * self.next_local_spill as i32;
                    self.next_local_spill += 1;
                    debug_assert!(self.next_local_spill <= plan.max_local_spills, "fast_emit: block spill area bound");
                }
                let off = self.local_spill[o as usize];
                self.set(o, ValState::Evicted(off));
                dirty.then_some(Evict { reg: r, off })
            }
            _ => None,
        }
    }

    /// A forward join may retain a clean floating-point value when every
    /// incoming path holds it in the same register. Intersect in place.
    fn join_floats(&mut self, t: usize, plan: &FastPlanScratch) {
        let (mut at, n, seen) = self.snap_at[t];
        let mut kept = 0;
        if seen == 0 {
            at = self.snaps.len() as u32;
            for &r in plan.pool_flt.regs() {
                let v = self.owner(true, r);
                if v != FREE && matches!(plan.homes[v as usize], FastHome::Stack(_))
                    && !self.dirty(true, r) && !self.dead_before(v, plan.block_start[t], plan) {
                    self.snaps.push((v, true, r, false));
                    kept += 1;
                }
            }
        } else {
            for k in at..at + n {
                let row @ (v, _, r, _) = self.snaps[k as usize];
                if self.owner(true, r) == v && !self.dirty(true, r) {
                    self.snaps[(at + kept) as usize] = row;
                    kept += 1;
                }
            }
        }
        self.snap_at[t] = (at, kept, seen + 1);
    }

    /// Single-predecessor targets share a snapshot. A join has its own range.
    pub fn end_block(&mut self, bi: usize, succs: Succs<'_>, pos: u32, plan: &FastPlanScratch) {
        let mut snapshot = None;
        for t in succs {
            let t = plan.thread[t as usize] as usize;
            if t <= bi || plan.chain[bi] == plan.chain[t] { continue; }
            if plan.preds[t] != 1 {
                if plan.join_floats { self.join_floats(t, plan); }
                continue;
            }
            if let Some(range) = snapshot {
                self.snap_at[t] = range;
            } else {
                let at = self.snaps.len() as u32;
                for (flt, pool) in [(false, &plan.pool_int), (true, &plan.pool_flt)] {
                    for &r in pool.regs() {
                        let o = self.owner(flt, r);
                        if o != FREE && matches!(plan.homes[o as usize], FastHome::Stack(_)) && !self.dead_before(o, pos + 1, plan) {
                            let dirty = self.dirty(flt, r);
                            self.snaps.push((o, flt, r, dirty));
                        }
                    }
                }
                let range = (at, self.snaps.len() as u32 - at, 1);
                self.snap_at[t] = range;
                snapshot = Some(range);
            }
        }
    }

    /// The dirty canonical values' registers (int bank, then float), each with its frame word:
    /// the stores a block end or a call at `pos` emits, its own operands in registers already;
    /// they are clean afterwards. A value nothing reads later needs none.
    pub fn take_dirty(&mut self, pos: u32, plan: &FastPlanScratch, out: &mut Vec<(bool, u8, i32)>) {
        for flt in [false, true] {
            let mut m = if flt { self.flt_dirty } else { self.int_dirty };
            let mut kept = 0;
            while m != 0 {
                let r = m.trailing_zeros() as u8;
                m &= m - 1;
                let o = self.owner(flt, r);
                if let FastHome::Stack(off) = plan.homes[o as usize] {
                    if !self.dead_before(o, pos + 1, plan) {
                        out.push((flt, r, off));
                    }
                } else {
                    kept |= 1 << r;
                }
            }
            if flt { self.flt_dirty = kept } else { self.int_dirty = kept }
        }
    }
}

/// Facts touched together on every definition and use. Zero is the empty state.
/// Only zero, one and many are distinguished for the two counts.
#[derive(Clone, Copy, Default)]
pub(crate) struct ValueLife {
    /// Block number plus one, or CROSS_BLK when a local home cannot hold it.
    block: u32,
    /// Last block plus one that counted this value as a cache occupant.
    mark: u32,
    pub last_use: u32,
    call_epoch: u16,
    score: u32,
    /// Last segment (a stretch of code a cached register survives) plus one that read it.
    seg: u32,
    pub defs: u8,
    pub uses: u8,
    /// Segments with a read that needs it in a register.
    segs: u8,
    /// Reads as a call argument or a result, which a frame load serves as well as a move.
    passed: u8,
    /// The register plus one that a call or a return wants it in.
    pub hint: u8,
    crosses_call: bool,
    in_loop: bool,
    /// Defined more than once, or by code that can run again.
    redefined: bool,
    /// Defined by a parameter or a call's result: a register of its own takes a move.
    arrives: bool,
}

const _: () = {
    use std::mem::{needs_drop, size_of};
    assert!(MAX_FAST_INSTS <= u16::MAX as usize); // at most one call epoch per instruction
    assert!(size_of::<ValueLife>() <= 32 && !needs_drop::<ValueLife>());
    assert!(size_of::<SlotScan>() <= 32 && !needs_drop::<SlotScan>());
    assert!(size_of::<FastHome>() <= 32 && !needs_drop::<FastHome>());
    assert!(size_of::<RegCache<'static, 16>>() <= 240 && !needs_drop::<RegCache<'static, 16>>());
    assert!(size_of::<RegCache<'static, 32>>() <= 368 && !needs_drop::<RegCache<'static, 32>>());
};

/// A caller-saved register bank's part that the per-block cache uses in this function.
#[derive(Clone, Copy, Default)]
pub(crate) struct Pool {
    r: [u8; 24],
    n: u8,
    mask: u32,
}

impl Pool {
    fn without(all: &[u8], taken: u32) -> Pool {
        let mut p = Pool::default();
        for &r in all.iter().filter(|&&r| taken & (1 << r) == 0) {
            p.r[p.n as usize] = r;
            p.n += 1;
            p.mask |= 1 << r;
        }
        p
    }
    pub fn has(&self, r: u8) -> bool {
        self.mask & (1 << r) != 0
    }
    pub fn regs(&self) -> &[u8] {
        &self.r[..self.n as usize]
    }
}

/// Per-chain register pressure, indexed by integer / float bank.
#[derive(Clone, Copy, Default)]
struct BlockPressure {
    local: [u32; 2],
    /// Distinct values plus potential cells and fixed-register needs.
    bound: [u32; 2],
}

const _: () = assert!(std::mem::size_of::<BlockPressure>() == 16 && !std::mem::needs_drop::<BlockPressure>());

/// The plan's per-function tables, kept per thread (capacity only).
#[derive(Default)]
pub(crate) struct FastPlanScratch {
    // per vreg (len = n_vregs)
    pub v_slot_ptr: Vec<SlotPtr>,
    pub v_remat: Vec<FastRemat>,
    // per block (len = n_blocks)
    /// bit 0: in a loop (between a back edge's target and its source); bit 1: a self-loop
    pub is_loop_block: Vec<u8>,
    pub block_start: Vec<u32>,
    pressure: Vec<BlockPressure>,
    pub loop_diff: Vec<i32>,
    /// edges into each block from reachable ones (an unwind edge counts twice: no register
    /// survives it)
    preds: Vec<u32>,
    /// the first block of the chain each is in: every later one runs only right after the one laid
    /// out before it, so the registers go on through them
    pub chain: Vec<u32>,
    /// per block: its sibling call (tail::sibling_calls; empty: the function makes none)
    tail: Vec<Option<usize>>,
    /// where a branch to each block goes: past the ones that only jump
    pub thread: Vec<u32>,
    /// per vreg of one definition: the narrowest extension its register holds (`ext`; 0: unknown)
    ext: Vec<u8>,
    // per slot
    pub slot_state: Vec<SlotScan>,
    /// (dst, src, delta) of single-step pointer moves: Mov and 64-bit IBinI Add / Sub
    pub ptr_chain: Vec<(u32, u32, i32)>,
    /// (dst, src) slots of the copies between two that may be promoted
    slot_copies: Vec<(u32, u32)>,
    // outputs (values: vregs 0..n_vregs, then cells)
    pub val_cls: Vec<Cls>,
    pub life: Vec<ValueLife>,
    /// the value each one is a copy of for its whole life (itself: none)
    root: Vec<u32>,
    /// `coalesce`: per value, its first copy under watch and each copy's next one
    watch: Vec<[u32; 2]>,
    watched: Vec<u32>,
    pub homes: Vec<FastHome>,
    pub slots: Vec<FastSlot>,
    pub used_callee_int: Vec<u8>,
    pub used_callee_flt: Vec<u8>,
    pub pool_int: Pool,
    pub pool_flt: Pool,
    join_floats: bool,
    pub max_local_spills: u32,
    pub reach: Vec<bool>,
    pub stack: Vec<u32>,
}

/// Keep the immutable plan separate from the buffers the emitter writes.
/// Both are lent to a single function from the same thread-local memo.
#[derive(Default)]
pub(crate) struct FastScratch {
    pub plan: FastPlanScratch,
    pub cache: CacheScratch,
    /// the dirty cache entries a flush stores: (float, register, frame offset)
    pub flush_buf: Vec<(bool, u8, i32)>,
    /// parameters the entry's cache starts with (value, float, register / sp offset, in a register)
    pub seeds: Vec<(u32, bool, i32, bool)>,
    pub vars: FastVars,
    pub fix: FastFixups,
}

/// Code positions filled during emission and resolved after branch relaxation.
#[derive(Default)]
pub(crate) struct FastFixups {
    pub tls_cold: Vec<(usize, Option<usize>, usize)>,
    pub jumps: Vec<(usize, usize, u32)>,
    /// Return PC and cleanup block, converted to byte offsets for the unwind table.
    pub pads: Vec<(u32, u32)>,
    pub raw_blocks: Vec<usize>,
}

relax_session::memo_local! {
    static FAST_PLAN_SCRATCH: std::cell::Cell<FastScratch>;
}

impl FastScratch {
    /// This thread's tables, empty (a nested compile on the thread starts from fresh ones).
    pub fn take() -> Self {
        FAST_PLAN_SCRATCH.try_with(|c| c.take()).unwrap_or_default()
    }

    /// The tables back to this thread (buffers an arena holds or past regalloc::MAX_RETAIN_BYTES
    /// are not kept as they are: regalloc::scratch_keep).
    pub fn give(mut self) {
        use crate::regalloc::scratch_keep as keep;
        self.plan.keep();
        keep(&mut self.cache.snap_at);
        keep(&mut self.cache.snaps);
        keep(&mut self.cache.val_state);
        keep(&mut self.cache.local_spill);
        keep(&mut self.cache.touched);
        keep(&mut self.fix.tls_cold);
        keep(&mut self.fix.jumps);
        keep(&mut self.fix.pads);
        keep(&mut self.fix.raw_blocks);
        keep(&mut self.flush_buf);
        keep(&mut self.seeds);
        keep(&mut self.vars.calls);
        keep(&mut self.vars.loc);
        keep(&mut self.vars.remat);
        keep(&mut self.vars.block_start);
        let _ = FAST_PLAN_SCRATCH.try_with(|c| c.set(self));
    }
}

impl FastPlanScratch {
    fn keep(&mut self) {
        use crate::regalloc::scratch_keep as keep;
        keep(&mut self.life);
        keep(&mut self.v_slot_ptr);
        keep(&mut self.v_remat);
        keep(&mut self.is_loop_block);
        keep(&mut self.block_start);
        keep(&mut self.pressure);
        keep(&mut self.loop_diff);
        keep(&mut self.preds);
        keep(&mut self.chain);
        self.tail = Vec::new();
        keep(&mut self.thread);
        keep(&mut self.ext);
        keep(&mut self.root);
        keep(&mut self.watch);
        keep(&mut self.watched);
        keep(&mut self.slot_state);
        keep(&mut self.ptr_chain);
        keep(&mut self.slot_copies);
        keep(&mut self.val_cls);
        keep(&mut self.homes);
        keep(&mut self.slots);
        keep(&mut self.used_callee_int);
        keep(&mut self.used_callee_flt);
        keep(&mut self.reach);
        keep(&mut self.stack);
    }

    /// The frame-relative pointer a value is, when it is one into a slot laid out in the frame:
    /// (sp offset of the address).
    pub fn frame_addr(&self, v: u32) -> Option<i64> {
        let p = *self.v_slot_ptr.get(v as usize)?;
        if p.slot == NO_SLOT {
            return None;
        }
        match self.slots[p.slot as usize] {
            FastSlot::Stack(off) => Some(off as i64 + p.off as i64),
            _ => None,
        }
    }

    /// The integer constant a value rebuilt at each use is.
    pub fn konst(&self, v: VReg) -> Option<i64> {
        // (only a vreg is rebuilt, never a cell)
        if self.homes[v.0 as usize] != FastHome::Remat {
            return None;
        }
        match self.v_remat[v.0 as usize] {
            FastRemat::Const(k) if self.v_slot_ptr[v.0 as usize].slot == NO_SLOT => Some(k),
            _ => None,
        }
    }

    /// The code of block `bi`: a sibling call ends it (`Term::Unreachable`: control never comes
    /// back to this function).
    pub fn code<'f>(&self, f: &'f Func, bi: usize) -> (&'f [Inst], &'f Term) {
        let b = f.blocks.at(bi);
        match self.tail_at(bi) {
            Some(k) => (&b.insts[..=k], &Term::Unreachable),
            None => (b.insts, &f.blocks[bi].term),
        }
    }

    /// The index of block `bi`'s sibling call.
    pub fn tail_at(&self, bi: usize) -> Option<usize> {
        self.tail.get(bi).copied().flatten()
    }

    /// The value whose place holds `v`.
    pub fn root(&self, v: VReg) -> VReg {
        VReg(self.root[v.0 as usize])
    }

    /// Defined and read once, both in one block.
    fn single(&self, v: VReg) -> bool {
        let l = &self.life[v.0 as usize];
        l.uses == 1 && l.defs == 1 && self.homes[v.0 as usize] == FastHome::Local
    }

    /// The compare a block's branch makes, whether the branch takes its other side, and the index
    /// from which the block's instructions only make that condition (they emit nothing). Sees
    /// through the tests of a 0 / 1 value: `c = a < b; t = c ? 1 : 0; e = t == 0; branch e`.
    pub fn fused_branch(&self, b: BlockRef<'_>) -> Option<(Cmp, bool, usize)> {
        let Term::Branch(want, ..) = b.term else { return None };
        let mut want = self.root(want);
        let mut flip = false;
        let mut found = None;
        for (at, i) in b.insts.iter().enumerate().rev() {
            if self.emits_nothing(i) {
                continue;
            }
            if !self.single(want) {
                break;
            }
            match (Cmp::of(i), i) {
                (Some((d, cmp)), _) if d == want => {
                    found = Some((cmp, flip, at));
                    let Cmp::K(c @ (Cond::Eq | Cond::Ne), _, a, k @ (0 | 1)) = cmp else { break };
                    // only a 0 / 1 value's test can be the compare that made it
                    if !self.is_flag_before(b, at, a) {
                        break;
                    }
                    flip ^= (c == Cond::Eq) == (k == 0);
                    want = self.root(a);
                }
                (None, &Inst::Sel(d, c, x, y)) if d == want => {
                    let Some(inverted) = self.flag_arms(x, y) else { break };
                    flip ^= inverted;
                    found = Some((Cmp::K(Cond::Ne, false, c, 0), flip, at));
                    want = self.root(c);
                }
                _ => break,
            }
        }
        found
    }

    /// `c ? 1 : 0` (false) or `c ? 0 : 1` (true).
    pub fn flag_arms(&self, x: VReg, y: VReg) -> Option<bool> {
        match (self.konst(x), self.konst(y)) {
            (Some(1), Some(0)) => Some(false),
            (Some(0), Some(1)) => Some(true),
            _ => None,
        }
    }

    /// The instruction before `at` that emits code makes `v`, as 0 or 1.
    fn is_flag_before(&self, b: BlockRef<'_>, at: usize, v: VReg) -> bool {
        let v = self.root(v);
        match b.insts[..at].iter().rev().find(|i| !self.emits_nothing(i)) {
            Some(&Inst::Sel(d, _, x, y)) => d == v && self.flag_arms(x, y).is_some(),
            Some(i) => Cmp::of(i).is_some_and(|(d, _)| d == v),
            None => false,
        }
    }

    /// A pure instruction whose result is rebuilt at each use, a copy, or never read.
    pub fn emits_nothing(&self, i: &Inst) -> bool {
        let d = match *i {
            // (a promoted slot's field: a move)
            Inst::Load(_, d, base, off) if self.cell_of(base, off).is_some() => Some(d.0),
            Inst::Store(_, base, off, _) => self.cell_of(base, off),
            Inst::Copy(to, from, _) => {
                let mut cells = self.cells(to);
                return !cells.is_empty() && (cells == self.cells(from) || cells.all(|c| self.homes[c as usize] == FastHome::Dead));
            }
            _ => pure_def(i).map(|d| d.0),
        };
        d.is_some_and(|d| matches!(self.homes[d as usize], FastHome::Remat | FastHome::Dead))
    }

    /// The pinned register that the one reader of block-local `d`, a move further down `b`, copies
    /// it to, when nothing between `at` (its definition) and there touches that register's value:
    /// `d` is computed in it and the move emits nothing.
    pub fn sink(&self, ops: &OpPool, d: u32, bi: usize, b: BlockRef<'_>, at: u32) -> Option<u8> {
        /// (instructions looked at, so that a long block stays linear)
        const NEAR: usize = 16;
        let life = &self.life[d as usize];
        if self.homes[d as usize] != FastHome::Local || (life.uses, life.defs) != (1, 1) || life.last_use <= at {
            return None;
        }
        let to = (life.last_use - self.block_start[bi]) as usize;
        // (a copy writes one field before it reads for the other)
        if matches!(b.insts[(at - self.block_start[bi]) as usize], Inst::Copy(..)) {
            return None;
        }
        let v = match *b.insts.get(to)? {
            Inst::Mov(e, s) if self.root(s).0 == d => e.0,
            Inst::Store(_, base, off, s) if self.root(s).0 == d => self.cell_of(base, off)?,
            _ => return None,
        };
        let (FastHome::PinnedInt(r) | FastHome::PinnedFlt(r)) = self.homes[v as usize] else { return None };
        let between = &b.insts[(at - self.block_start[bi]) as usize + 1..to];
        if between.len() > NEAR {
            return None;
        }
        let touches = |i: &Inst| {
            let mut hit = false;
            i.for_uses(ops, |u| hit |= self.root(u).0 == v);
            i.for_defs(ops, |u| hit |= u.0 == v);
            if let Inst::Load(_, _, base, off) | Inst::Store(_, base, off, _) = *i {
                hit |= self.cell_of(base, off).is_some_and(|c| self.root(VReg(c)).0 == v);
            }
            if let Inst::Copy(to, from, _) = *i {
                hit |= self.cells(to).chain(self.cells(from)).any(|c| self.root[c as usize] == v);
            }
            hit
        };
        (!between.iter().any(|i| !self.emits_nothing(i) && touches(i))).then_some(r)
    }

    /// Slot coloring can coalesce a copy's source and destination.
    pub fn same_frame_addr(&self, dst: VReg, src: VReg) -> bool {
        self.frame_addr(dst.0).is_some_and(|off| self.frame_addr(src.0) == Some(off))
    }

    /// A promoted slot's cells occupy consecutive value ids. Planning a
    /// whole-slot copy only needs this range, not each field's memory operand.
    fn cells(&self, v: VReg) -> std::ops::Range<u32> {
        let slot = self.v_slot_ptr[v.0 as usize].slot as usize;
        let Some(&FastSlot::Cells(first)) = self.slots.get(slot) else { return 0..0 };
        first..first + self.slot_state[slot].present.count_ones()
    }

    /// The cells of the promoted slot `v` points to, each with the access that moves it whole and
    /// its offset (what a copy of the slot moves).
    pub fn fields(&self, v: VReg) -> Option<[Option<(VReg, Mem, i32)>; MAX_FIELDS]> {
        let slot = self.v_slot_ptr[v.0 as usize].slot as usize;
        let FastSlot::Cells(first) = *self.slots.get(slot)? else { return None };
        let st = &self.slot_state[slot];
        Some(std::array::from_fn(|k| {
            let field = st.fields[k];
            if field.bytes == 0 { return None; }
            let mem = match code_cls(field.cls) {
                Cls::F32 => Mem::F32,
                Cls::F64 => Mem::F64,
                _ => Mem::Int(field.bytes, false),
            };
            Some((VReg(st.cell(first, k)), mem, field.off as i32))
        }))
    }

    /// Cell of a scalar access already checked by the slot scan.
    pub fn cell_of(&self, base: VReg, off: i32) -> Option<u32> {
        let p = self.v_slot_ptr[base.0 as usize];
        let FastSlot::Cells(first) = *self.slots.get(p.slot as usize)? else { return None };
        let k = SlotScan::index(p.off + off);
        let st = &self.slot_state[p.slot as usize];
        debug_assert_eq!(st.fields[k].off as i32, p.off + off);
        Some(st.cell(first, k))
    }
}

/// The plan's summary of a function (`prepare_fast`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct FastPlanMeta {
    pub used_features: IrFeatureMask,
    pub n_vregs: u32,
    pub n_cells: u32,
    /// 16-aligned, the callee-saved words included (arm64: sp = fp - frame_bytes)
    pub frame_bytes: i32,
    /// the block spill area, right above the outgoing overflow arguments at [sp + 8k]
    pub local_spill_base: i32,
    /// the frame word of the domain base (any `Inst::Addr` of a `SymClass::Domain` symbol)
    pub dom_slot: Option<i32>,
    pub frameless: bool,
    /// nothing branches back to the entry: its registers hold the parameters only once
    pub entry_once: bool,
    pub total_insts: u32,
}

/// The destination of an instruction whose only effect is its result.
pub(crate) fn pure_def(i: &Inst) -> Option<VReg> {
    match *i {
        Inst::Iconst(d, _) | Inst::Fconst(d, ..) | Inst::Mov(d, _) | Inst::SlotAddr(d, _) | Inst::Addr(d, _) | Inst::FnAddr(d, _) | Inst::TlsStatic(d, _) => Some(d),
        Inst::IBin(_, _, d, ..) | Inst::IBinI(_, _, d, ..) | Inst::INeg(_, d, _) | Inst::INot(_, d, _) | Inst::IBit(_, d, _) => Some(d),
        Inst::ICmp(_, _, d, ..) | Inst::ICmpI(_, _, d, ..) | Inst::FCmp(_, _, d, ..) | Inst::FBin(_, _, d, ..) | Inst::FMulAdd(_, _, _, d, ..) | Inst::FUnary(_, _, d, _) | Inst::Conv(_, d, _) | Inst::Sel(d, ..) => Some(d),
        _ => None,
    }
}

/// PC lookup takes the last position at or before an offset. Repeated positions
/// therefore extend the same range, including across a block boundary. Keep
/// distinct positions even at the same PC for source and inline lookups.
#[inline]
pub(crate) fn note_pos(map: &mut Vec<(u32, u64)>, pc: u32, pos: u64) {
    if map.last().is_none_or(|&(_, prev)| prev != pos) { map.push((pc, pos)); }
}

/// The debugger reads canonical homes at call sites. Cache registers do not survive
/// calls, so only pinned registers, frame words and constants belong in this view.
#[derive(Default)]
pub(crate) struct FastVars {
    pub calls: Vec<(u32, u32)>,
    loc: Vec<crate::regalloc::Loc>,
    remat: Vec<crate::regalloc::Remat>,
    block_start: Vec<u32>,
}

impl FastVars {
    pub fn append(&mut self, f: &Func, p: &FastPlanScratch, m: &FastPlanMeta, arg_regs: &[u8], pc_map: &mut Vec<(u32, u64)>) {
        use crate::regalloc::{scratch_ready, Alloc, Loc, Remat};
        if m.frameless || f.aux().dbg.is_empty() || !crate::dbgloc::on()
            || self.calls.is_empty() && f.aux().dbg.iter().all(|d| d.k.is_empty() && !matches!(d.loc, DbgLoc::Slot(..))) {
            crate::dbgloc::note_stats(pc_map, &[], 0);
            return;
        }
        let nv = f.vregs.len();
        scratch_ready(&mut self.loc, nv);
        scratch_ready(&mut self.remat, nv);
        for (&root, &value) in p.root.iter().zip(&p.v_remat) {
            let (loc, remat) = match (p.homes[root as usize], value) {
                (FastHome::PinnedInt(r), _) => (Loc::Reg(r), Remat::No),
                (FastHome::PinnedFlt(r), _) => (Loc::Flt(r), Remat::No),
                (FastHome::Stack(off), _) => (Loc::Stack(off), Remat::No),
                (FastHome::Remat, FastRemat::Const(k)) => (Loc::None, Remat::Const(k)),
                (FastHome::Remat, FastRemat::FConst(bits, w)) => (Loc::None, Remat::FConst(bits, w)),
                _ => (Loc::None, Remat::No),
            };
            self.loc.push(loc);
            self.remat.push(remat);
        }
        // Alloc::inst_pos(b, i) = block_start[b] + 2*i + 1 = twice our position.
        scratch_ready(&mut self.block_start, p.block_start.len());
        self.block_start.extend(p.block_start.iter().map(|pos| 2 * pos - 1));
        let al = Alloc {
            loc: std::mem::take(&mut self.loc), remat: std::mem::take(&mut self.remat),
            block_start: std::mem::take(&mut self.block_start), block_end: Vec::new(),
            used_callee_int: Vec::new(), used_callee_flt: Vec::new(), spill_bytes: 0,
            saves: Default::default(), start: Vec::new(), end: Vec::new(), uses: Vec::new(),
            windows: Vec::new(), chained: Vec::new(), save_skip: Default::default(),
            restore_skip: Default::default(), store_skip: Default::default(), exit_stores: Default::default(),
            entry_saves: Default::default(), copy_reg: Default::default(),
        };
        let spill = |off: i32| off - m.frame_bytes;
        let slot = |s: u32| match p.slots[s as usize] {
            FastSlot::Stack(off) => Some(spill(off)),
            _ => None,
        };
        let frame = crate::dbgloc::Frame {
            callee_int: &p.used_callee_int, callee_flt: &p.used_callee_flt, arg_regs,
            captured: &[], call_writes: &[], spill_fp: &spill, slot_fp: &slot,
        };
        let vars = crate::dbgloc::build(f, &al, &frame, &self.calls);
        let entries = crate::dbgloc::pc_entries(&vars, f.file);
        crate::dbgloc::note_stats(pc_map, &entries, vars.len());
        pc_map.extend(entries);
        self.loc = al.loc;
        self.remat = al.remat;
        self.block_start = al.block_start;
    }
}

/// Where the scan is.
#[derive(Clone, Copy)]
struct At {
    block: u32,
    pos: u32,
    epoch: u16,
    seg: u32,
    weight: u32,
}

impl ValueLife {
    /// One access at `at`; true for the block's first.
    #[inline]
    fn touch(&mut self, at: At) -> bool {
        self.score = self.score.saturating_add(at.weight);
        self.in_loop |= at.weight > 1;
        if self.mark == at.block + 1 {
            return false;
        }
        self.mark = at.block + 1;
        if self.block == 0 { self.block = self.mark; }
        else if self.block != self.mark { self.block = CROSS_BLK; }
        true
    }

    #[inline]
    fn read(&mut self, at: At, passed: bool) {
        self.uses = self.uses.saturating_add(1);
        self.last_use = at.pos;
        if passed {
            self.passed = self.passed.saturating_add(1);
        } else if self.seg != at.seg + 1 {
            self.seg = at.seg + 1;
            self.segs = self.segs.saturating_add(1);
        }
        // Uses precede definitions within an instruction. Reading a value before
        // its first definition means it can be live on entry, even in a self-loop.
        if self.defs == 0 {
            self.block = CROSS_BLK;
            self.crosses_call = true;
        } else if self.block == at.block + 1 && self.call_epoch != at.epoch {
            self.crosses_call = true;
        }
    }

    /// In one block the last definition before a read is the one it sees.
    #[inline]
    fn write(&mut self, at: At) {
        self.redefined |= self.defs > 0 || at.weight > 1;
        self.call_epoch = at.epoch;
        self.seg = at.seg + 1;
        self.defs = self.defs.saturating_add(1);
    }

    fn local(&self) -> bool {
        self.block != CROSS_BLK && !self.crosses_call
    }

    /// The reads of a copy of this value are its own.
    fn absorb(&mut self, copy: ValueLife) {
        if self.uses != u8::MAX {
            // (the copy's one read of it is none)
            self.uses = (self.uses - 1).saturating_add(copy.uses);
        }
        if copy.hint != 0 {
            self.passed = self.passed.saturating_sub(1);
        }
        self.score = self.score.saturating_add(copy.score);
        self.segs = self.segs.saturating_add(copy.segs);
        self.passed = self.passed.saturating_add(copy.passed);
        self.last_use = self.last_use.max(copy.last_use);
        self.in_loop |= copy.in_loop;
        self.crosses_call |= copy.crosses_call;
        if self.block != copy.block {
            self.block = CROSS_BLK;
        }
        if self.hint == 0 {
            self.hint = copy.hint;
        }
    }

    /// The code bytes a callee-saved register saves over a frame word.
    fn gain(&self, [store, load, mov, save]: [i32; 4]) -> i32 {
        let (defs, segs, passed) = (self.defs as i32, self.segs as i32, self.passed as i32);
        store * defs + load * (segs + passed) - save - mov * (passed + i32::from(self.arrives))
    }
}

#[inline]
fn touch(s: &mut FastPlanScratch, k: usize, at: At) -> &mut ValueLife {
    let v = &mut s.life[k];
    if v.touch(at) {
        s.pressure[at.block as usize].bound[usize::from(s.val_cls[k] != Cls::I)] += 1;
    }
    v
}

fn reset_vec<T: Clone>(v: &mut Vec<T>, n: usize, x: T) {
    crate::regalloc::scratch_ready(v, n);
    v.resize(n, x);
}

/// What a register extended to 64 bits holds: the type's bits, bit 7 for a signed one.
fn ext(bits: u8, signed: bool) -> u8 {
    bits | u8::from(signed) << 7
}

fn ext_const(k: i64) -> u8 {
    if k >= 0 { ext((64 - k.leading_zeros()).max(1) as u8, false) } else { ext((65 - k.leading_ones()) as u8, true) }
}

/// Whether a value known as `e` is its own extension from `bits` bits.
fn ext_fits(e: u8, bits: u8, signed: bool) -> bool {
    let (b, s) = (e & 0x7f, e >> 7 != 0);
    bits >= 64 || b != 0 && if s == signed { b <= bits } else { signed && b < bits }
}

/// What two stored values both are (64 bits: anything).
fn ext_join(a: u8, b: u8) -> u8 {
    match (a, b) {
        (0, x) | (x, 0) => x,
        _ if a >> 7 == b >> 7 => a.max(b),
        _ => 64,
    }
}

/// The extension an instruction leaves its integer result with (the emitters re-extend every
/// narrow result but a bitwise one's, whose 32-bit unsigned form clears the high half).
fn known_ext(i: &Inst) -> Option<(VReg, u8)> {
    Some(match *i {
        Inst::ICmp(_, _, d, ..) | Inst::ICmpI(_, _, d, ..) | Inst::FCmp(_, _, d, ..) => (d, ext(1, false)),
        Inst::Load(Mem::Int(n @ 1..=7, s), d, ..) | Inst::LoadX(Mem::Int(n @ 1..=7, s), d, ..) => (d, ext(8 * n, s)),
        Inst::IBinI(IOp::And, _, d, _, k) if k >= 0 => (d, ext_const(k)),
        Inst::IBinI(IOp::Shr, IntTy { bits: 64, signed: false }, d, _, k @ 1..=63) => (d, ext(64 - k as u8, false)),
        Inst::IBin(IOp::And | IOp::Or | IOp::Xor, it, d, ..) | Inst::IBinI(IOp::And | IOp::Or | IOp::Xor, it, d, ..) if it == U32 => (d, ext(32, false)),
        Inst::IBin(IOp::Add | IOp::Sub | IOp::Mul | IOp::Div | IOp::Rem | IOp::Shl | IOp::Shr, it, d, ..)
        | Inst::IBinI(IOp::Add | IOp::Sub | IOp::Mul | IOp::Div | IOp::Rem | IOp::Shl | IOp::Shr, it, d, ..)
        | Inst::INeg(it, d, _) | Inst::INot(it, d, _) | Inst::Conv(Conv::IntToInt(it), d, _) if it.bits < 64 => (d, ext(it.bits, it.signed)),
        _ => return None,
    })
}

/// Finds the values that equal another one wherever they are read, so that they need no place and
/// no move: a move's or a full-width cell load's result, an extension of an extended value, `x + 0`,
/// a cell stored once. The source must hold still: it is defined once by code that runs once, or
/// the copy lives in one block chain and nothing writes the source before the copy's last read.
/// One pass; a write visits the copies watched on its value once.
fn coalesce(f: &Func, s: &mut FastPlanScratch, may_copy: bool) {
    const END: u32 = u32::MAX;
    let n = s.life.len();
    crate::regalloc::scratch_ready(&mut s.root, n);
    s.root.extend(0..n as u32);
    if !may_copy { return; }
    reset_vec(&mut s.watch, n, [END; 2]);
    s.watched.clear();
    let mut any = false;
    for bi in 0..f.blocks.len() {
        if !s.reach[bi] {
            continue;
        }
        let insts = s.code(f, bi).0;
        if s.chain[bi] == bi as u32 {
            while let Some(v) = s.watched.pop() {
                s.watch[v as usize][0] = END;
            }
        }
        for (ii, i) in insts.iter().enumerate() {
            let pos = s.block_start[bi] + ii as u32;
            let (mut cells, mut from) = (0..0, 0..0);
            let copy = match *i {
                Inst::Mov(d, a) => Some((d.0, a.0)),
                Inst::Conv(Conv::IntToInt(it), d, a) if ext_fits(s.ext[a.0 as usize], it.bits, it.signed) => Some((d.0, a.0)),
                Inst::IBinI(IOp::Add | IOp::Sub | IOp::Or | IOp::Xor | IOp::Shl | IOp::Shr, it, d, a, 0) if ext_fits(s.ext[a.0 as usize], it.bits, it.signed) => Some((d.0, a.0)),
                Inst::Load(m, d, base, off) => s.cell_of(base, off).filter(|_| match m {
                    Mem::Int(n @ 1..=7, signed) => {
                        let p = s.v_slot_ptr[base.0 as usize];
                        let e = s.slot_state[p.slot as usize].ext[SlotScan::index(p.off + off)];
                        ext_fits(e, 8 * n, signed)
                    }
                    _ => true,
                }).map(|c| (d.0, c)),
                Inst::Store(_, base, off, v) => {
                    s.cell_of(base, off).map(|c| {
                        cells = c..c + 1;
                        (c, v.0)
                    })
                }
                Inst::Copy(to, src, _) => {
                    cells = s.cells(to);
                    if !cells.is_empty() { from = s.cells(src); }
                    if cells == from { continue; }
                    None
                }
                _ => None,
            };
            // (a multi-field copy can write before its last read)
            let reads = pos + u32::from(cells.len() <= 1);
            let mut write = |v: u32| {
                let mut d = std::mem::replace(&mut s.watch[v as usize][0], END);
                while d != END {
                    let next = s.watch[d as usize][1];
                    if s.life[d as usize].last_use >= reads && s.root[d as usize] == v {
                        s.root[d as usize] = d;
                        // (what it was the source of may still count on v)
                        s.life[v as usize].uses = u8::MAX;
                    }
                    d = next;
                }
            };
            if !s.watched.is_empty() {
                i.for_defs(&f.ops, |d| write(d.0));
                for c in cells.clone() { write(c); }
            }
            for (d, a) in copy.into_iter().chain(cells.zip(from)) {
                let r = s.root[a as usize];
                let plain = |v: u32| v >= f.vregs.len() as u32 || s.v_remat[v as usize] == FastRemat::No && s.v_slot_ptr[v as usize].slot == NO_SLOT;
                let (ld, lr) = (&s.life[d as usize], &s.life[r as usize]);
                if d == r || ld.defs != 1 || ld.uses == 0 || lr.defs == 0 || s.val_cls[d as usize] != s.val_cls[r as usize] || !plain(d) || !plain(r) {
                    continue;
                }
                if lr.redefined {
                    if ld.block == CROSS_BLK {
                        continue;
                    }
                    if s.watch[r as usize][0] == END {
                        s.watched.push(r);
                    }
                    s.watch[d as usize][1] = std::mem::replace(&mut s.watch[r as usize][0], d);
                }
                if a != r {
                    // (r is read here only through `a`, which may have waited across a call)
                    s.life[d as usize].crosses_call |= s.life[a as usize].crosses_call;
                }
                s.root[d as usize] = r;
                any = true;
            }
        }
    }
    if !any {
        return;
    }
    for d in 0..n {
        // (a source seen before its own definition can have become a copy since)
        let mut r = s.root[d];
        while s.root[r as usize] != r {
            r = s.root[r as usize];
        }
        s.root[d] = r;
        if r as usize != d {
            let copy = s.life[d];
            s.life[r as usize].absorb(copy);
        }
    }
}

/// One outcome per attempted baseline body. The startup trace separates pre-present
/// attempts from later work, and the instruction count weights large fallbacks.
pub(crate) fn emit_stat(f: &Func, outcome: &str) {
    thread_local! {
        static ON: bool = std::env::var("RELAX_FAST_EMIT_STATS").as_deref() == Ok("1");
    }
    if ON.try_with(|enabled| *enabled).unwrap_or(false) {
        let n: usize = f.blocks.iter().map(|b| b.insts.len()).sum();
        eprintln!("relax fast-emit: {outcome} {n} {}", f.name());
    }
}

#[cold]
fn reject(f: &Func, reason: &str) -> Option<FastPlanMeta> {
    emit_stat(f, reason);
    None
}

/// Only fixed scalar calls share the slot argument layout. Aggregate staging,
/// variadic rules and other conventions belong to the full ABI planner.
pub(crate) fn c_signature(ops: &OpPool, c: Callee) -> Option<&CSig> {
    match c {
        Callee::CFn(_, sig) | Callee::CHost(_, sig) | Callee::CIndirect(_, sig) => Some(ops.csig(sig)),
        _ => None,
    }
}

/// Call and return moves usually arrive in a valid order. Only allocate a
/// parallel-move schedule if a write would clobber a later source.
pub(crate) fn ordered_moves(moves: &[(MLoc, MLoc)], int: u8, flt: u8) -> std::borrow::Cow<'_, [(MLoc, MLoc)]> {
    for (i, &(dst, src)) in moves.iter().enumerate() {
        if dst != src && moves[i + 1..].iter().any(|&(_, r)| r == dst) {
            return std::borrow::Cow::Owned(crate::regalloc::seq_moves(moves, int, flt));
        }
    }
    std::borrow::Cow::Borrowed(moves)
}

impl AsmBlock {
    /// The two exact forms of the black-box intrinsic. Its address escapes
    /// through the call operand even though it emits no machine instructions.
    pub fn is_opaque_barrier(&self, f: &Func, args: &[VReg], results: &[VReg]) -> bool {
        self.is_empty() && results.is_empty() && self.writes == 0 && self.mem == AsmMemContract::default()
            && self.opts == ASM_NOSTACK | ASM_PRESERVES_FLAGS && match (self.ins.as_slice(), args) {
                ([], []) => self.regs == 0,
                ([reg], [v]) => *reg == crate::asm::PReg::int(0) && self.regs == 1
                    && f.vregs.get(v.0 as usize).is_some_and(|v| v.cls() == Cls::I),
                _ => false,
            }
    }

    fn is_pause(&self, arch: crate::tail::Arch) -> bool {
        self.fixups.is_empty() && self.ins.is_empty() && self.outs.is_empty() && self.regs == 0 && self.writes == 0
            && self.mem == AsmMemContract::default() && self.opts & !(ASM_NOSTACK | ASM_NOMEM | ASM_PRESERVES_FLAGS) == 0
            && match arch {
                crate::tail::Arch::X64 => self.code == [0xf3, 0x90],
                crate::tail::Arch::Arm64 => self.code == 0xd503_203fu32.to_le_bytes(), // yield
            }
    }
}

/// Whether the instruction is one the streaming emitters take.
fn inst_ok(f: &Func, i: &Inst, cfg: &FastArchCfg) -> bool {
    let ops = &f.ops;
    match i {
        Inst::Iconst(..) | Inst::Fconst(..) | Inst::Mov(..) | Inst::INeg(..) | Inst::INot(..) => true,
        Inst::IBin(op, ..) | Inst::IBinI(op, ..) => op.crc32().is_none() && *op != IOp::Bzhi,
        Inst::IBit(BitOp::Popcnt, ..) => cfg.supports_popcnt,
        Inst::IBit(..) => true,
        Inst::FMulAdd(..) => cfg.supports_fma,
        Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..) | Inst::FBin(..) | Inst::FUnary(..) | Inst::Conv(..) | Inst::Sel(..) => true,
        Inst::Load(..) | Inst::Store(..) | Inst::SlotAddr(..) | Inst::Addr(..) | Inst::FnAddr(..) | Inst::Copy(..) | Inst::TlsAddr(..) | Inst::TlsStatic(..) => true,
        Inst::LoadX(_, _, _, _, sh, _) | Inst::StoreX(_, _, _, sh, _, _) => *sh <= 3,
        Inst::AtomicLoad(Mem::Int(1 | 2 | 4 | 8, _), ..)
        | Inst::AtomicStore(Mem::Int(1 | 2 | 4 | 8, _), ..) | Inst::Fence(..) => true,
        Inst::AtomicRmw(RmwOp::Add | RmwOp::Sub | RmwOp::Xchg, Mem::Int(1 | 2 | 4 | 8, _), ..)
        | Inst::AtomicCas(Mem::Int(1 | 2 | 4 | 8, _), ..) => cfg.supports_locked_rmw,
        Inst::Coverage { .. } => cfg.supports_coverage,
        _ if let Some(CallRef { callee: Callee::Fn(_) | Callee::Indirect(_) | Callee::Host(_), .. }) = ops.as_call(i) => true,
        _ if let Some(CallRef { callee: Callee::Asm(a), args, rets, .. }) = ops.as_call(i) => {
            let block = ops.asm(a);
            block.is_opaque_barrier(f, args, rets) || args.is_empty() && rets.is_empty() && block.is_pause(cfg.tail)
        }
        _ if let Some(CallRef { callee: c, args, .. }) = ops.as_call(i) => c_signature(ops, c).is_some_and(|sig| {
            sig.conv.target() == cfg.c_abi && sig.n_fixed == u32::MAX && sig.ret.is_none() && sig.args.len() == args.len()
                && sig.args.iter().all(|arg| matches!(arg, CArg::Scalar(_)))
        }),
        _ => false,
    }
}

impl FastPlanScratch {
    /// A forward edge to a block with no other incoming register state.
    pub fn carries(&self, bi: usize, target: usize) -> bool {
        target > bi && self.preds[target] == 1
    }

    /// Two single-move arms returning the compared values. Keep the false
    /// arm second, since a tie or NaN must choose it, including signed zero.
    pub fn float_select(&self, f: &Func, cmp: Cmp, tt: u32, ff: u32) -> Option<(Inst, u32)> {
        let Cmp::F(cc @ (Cond::Lt | Cond::Gt), w, x, y) = cmp else { return None };
        let arm = |t: u32| {
            let b = f.blocks.at(t as usize);
            match (b.insts, b.term) {
                ([Inst::Mov(d, v)], Term::Jump(join)) => Some((*d, *v, join)),
                _ => None,
            }
        };
        let (d, a, join) = arm(tt)?;
        let (e, b, next) = arm(ff)?;
        if d != e || join != next || self.homes[d.0 as usize] == FastHome::Dead { return None; }
        let min = if (x, y) == (a, b) { cc == Cond::Lt }
            else if (x, y) == (b, a) { cc == Cond::Gt }
            else { return None };
        Some((Inst::FBin(if min { FOp::MinLt } else { FOp::MaxGt }, w, d, a, b), join))
    }

    /// Block `bi` runs only after the block laid out before it (whose cached registers it keeps).
    fn follows(&self, f: &Func, bi: usize) -> bool {
        bi > 0 && self.preds[bi] == 1 && self.reach[bi - 1] && self.code(f, bi - 1).1.succs(&f.ops).any(|t| t as usize == bi)
    }
}

/// Turn the strict-compare diamonds left by inlining into a single select.
/// The emitter still sees the original arms for operands and source positions.
fn fold_float_diamonds(f: &Func, s: &mut FastPlanScratch) {
    for bi in 0..f.blocks.len() {
        if !s.reach[bi] { continue; }
        let b = f.blocks.at(bi);
        let Term::Branch(_, tt, ff) = b.term else { continue };
        let (t, e) = (tt as usize, ff as usize);
        if t == e || !s.reach[t] || !s.reach[e] || s.preds[t] != 1 || s.preds[e] != 1 { continue; }
        let Some((cmp, false, at)) = s.fused_branch(b) else { continue };
        // The select reuses the compare's live range and spill budget.
        if at + 1 != b.insts.len() { continue; }
        let Some((_, join)) = s.float_select(f, cmp, tt, ff) else { continue };
        let target = s.thread[join as usize];
        if s.preds[target as usize] != 2 { continue; }
        s.reach[t] = false;
        s.reach[e] = false;
        s.thread[t] = target;
        s.thread[e] = target;
        s.preds[target as usize] -= 1;
    }
}

/// A referenced slot can be promoted only if all its uses are scalar accesses
/// or pointer moves tracked by the plan. Skip this pass when none can be promoted.
fn scan_slot_uses(f: &Func, s: &mut FastPlanScratch, track_ranges: bool) {
    // The copy watches are idle until coalesce. Use two words per slot
    // for the first and last actual access, ignoring address creation.
    if track_ranges { reset_vec(&mut s.watch, f.slots.len(), [u32::MAX, 0]); }
    let access = |ranges: &mut [[u32; 2]], slot: usize, pos: u32| {
        if track_ranges {
            let [first, last] = &mut ranges[slot];
            *first = (*first).min(pos);
            *last = pos;
        }
    };
    let escape = |s: &mut FastPlanScratch, u: VReg| {
        let p = s.v_slot_ptr[u.0 as usize];
        if p.slot != NO_SLOT {
            s.slot_state[p.slot as usize].flags |= SS_ESC;
        }
    };
    let (mut epoch, mut seg) = (0u16, 0u32);
    for bi in 0..f.blocks.len() {
        if !s.reach[bi] {
            continue;
        }
        let (insts, term) = s.code(f, bi);
        let w = if s.is_loop_block[bi] & 1 != 0 { 8 } else { 1 };
        seg += u32::from(s.chain[bi] == bi as u32);
        for (ii, i) in insts.iter().enumerate() {
            match i {
                Inst::Load(m, _, base, off) | Inst::Store(m, base, off, _) => {
                    if let Inst::Store(_, _, _, val) = i {
                        escape(s, *val);
                    }
                    let p = s.v_slot_ptr[base.0 as usize];
                    if p.slot == NO_SLOT {
                        continue;
                    }
                    let at = At { block: s.chain[bi], pos: s.block_start[bi] + ii as u32, epoch, seg, weight: w };
                    let eff = p.off as i64 + *off as i64;
                    // a loaded value that is an argument is loaded into its register
                    let passed = matches!(i, Inst::Load(_, d, ..) if s.life[d.0 as usize].hint != 0);
                    let stored = match i {
                        Inst::Store(_, _, _, v) => Some(match s.v_remat[v.0 as usize] {
                            FastRemat::Const(k) => ext_const(k),
                            _ => match s.ext[v.0 as usize] { 0 => 64, e => e },
                        }),
                        _ => None,
                    };
                    let slot = p.slot as usize;
                    let st = &mut s.slot_state[slot];
                    let (cls, bytes) = mem_cls_bytes(*m);
                    let size = f.slots[slot].size;
                    if st.flags & SS_ESC != 0 || eff < 0 || eff != 4 && eff & 7 != 0 || eff + bytes as i64 > size as i64 {
                        st.flags |= SS_ESC;
                        continue;
                    }
                    let k = SlotScan::index(eff as i32);
                    let field = SlotField { off: eff as u8, cls: cls_code(cls), bytes };
                    if st.fields[k].bytes != 0 && st.fields[k] != field {
                        st.flags |= SS_ESC;
                        continue;
                    }
                    st.present |= 1 << k;
                    st.fields[k] = field;
                    access(&mut s.watch, slot, at.pos);
                    let life = &mut s.life[st.first as usize + k];
                    life.touch(at);
                    if let Some(e) = stored {
                        st.stored |= 1 << k;
                        st.ext[k] = ext_join(st.ext[k], e);
                        life.write(at);
                    } else {
                        life.read(at, passed);
                    }
                }
                Inst::Mov(d, a) | Inst::IBinI(IOp::Add | IOp::Sub, IntTy { bits: 64, .. }, d, a, _) => {
                    let (pd, pa) = (s.v_slot_ptr[d.0 as usize], s.v_slot_ptr[a.0 as usize]);
                    if pa.slot != NO_SLOT && pd.slot != pa.slot {
                        escape(s, *a);
                    }
                }
                Inst::Copy(d, a, n @ 1..=MAX_SLOT_BYTES) => {
                    let at = At { block: s.chain[bi], pos: s.block_start[bi] + ii as u32, epoch, seg, weight: w };
                    // (the source is read before the destination is written)
                    for (v, written) in [(*a, false), (*d, true)] {
                        let p = s.v_slot_ptr[v.0 as usize];
                        if p.slot == NO_SLOT {
                            continue;
                        }
                        if p.off != 0 || f.slots[p.slot as usize].size != *n {
                            escape(s, v);
                            continue;
                        }
                        let st = &mut s.slot_state[p.slot as usize];
                        if st.flags & SS_ESC != 0 { continue; }
                        st.flags |= SS_COPY;
                        access(&mut s.watch, p.slot as usize, at.pos);
                        let first = st.first as usize;
                        for life in &mut s.life[first..first + SlotScan::capacity(*n)] {
                            life.touch(at);
                            if written { life.write(at) } else { life.read(at, false) }
                        }
                    }
                    let (to, from) = (s.v_slot_ptr[d.0 as usize].slot, s.v_slot_ptr[a.0 as usize].slot);
                    if to != NO_SLOT && from != NO_SLOT {
                        s.slot_copies.push((to, from));
                    }
                }
                _ => i.for_uses(&f.ops, |u| escape(s, u)),
            }
            if matches!(i, any_call!()) && !matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Asm(_), .. })) {
                epoch += 1;
                seg += 1;
            }
        }
        match term {
            Term::Branch(c, ..) | Term::Switch(c, _) => escape(s, *c),
            _ if let Some(vals) = f.ops.as_ret(term) => {
                for v in vals {
                    escape(s, *v);
                }
            }
            _ => {}
        }
    }
}

/// The fields of the copied slots: two slots that one is copied between have the same.
fn settle_copies(f: &Func, s: &mut FastPlanScratch) {
    let known = |st: &SlotScan| st.present != 0;
    for (st, slot) in s.slot_state.iter_mut().zip(&f.slots) {
        if st.flags & (SS_COPY | SS_ESC) == SS_COPY && known(st) && !st.settle(slot.size) {
            st.flags |= SS_ESC;
        }
    }
    // a slot nothing else accesses takes its partner's (a few steps settle nearly all chains)
    for _ in 0..4 {
        let mut changed = false;
        for &(a, b) in &s.slot_copies {
            for (to, from) in [(a as usize, b as usize), (b as usize, a as usize)] {
                let x = s.slot_state[from];
                let st = &mut s.slot_state[to];
                if (x.flags | st.flags) & SS_ESC == 0 && known(&x) && !known(st) {
                    st.present = x.present;
                    st.fields = x.fields;
                    st.ext.fill(64);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    for (st, slot) in s.slot_state.iter_mut().zip(&f.slots) {
        if st.flags & (SS_COPY | SS_ESC) == SS_COPY && !known(st) && !st.settle(slot.size) {
            st.flags |= SS_ESC;
        }
    }
    for &(a, b) in &s.slot_copies {
        let (x, y) = (s.slot_state[a as usize], s.slot_state[b as usize]);
        if (x.flags | y.flags) & SS_ESC == 0 && x.fields != y.fields {
            s.slot_state[a as usize].flags |= SS_ESC;
        }
    }
}

/// With only forward edges, two promoted slots can share their cells when
/// the same whole copy ends the source's lifetime and starts the destination's.
/// The slot scan has excluded aliases, partial copies and mismatched layouts.
fn share_cells(s: &mut FastPlanScratch) {
    let FastPlanScratch { slots, slot_state, slot_copies, watch, life, .. } = s;
    slot_copies.retain(|&(to, from)| {
        let (to, from) = (to as usize, from as usize);
        if from == to || watch[from][1] != watch[to][0] { return false; }
        let (FastSlot::Cells(dst), FastSlot::Cells(src)) = (slots[to], slots[from]) else { return false };
        let n = slot_state[to].present.count_ones() as usize;
        for k in 0..n {
            let mut first = life[src as usize + k];
            let last = &mut life[dst as usize + k];
            // Drop the copy's one read and one write.
            first.absorb(*last);
            first.defs = first.defs.saturating_add(last.defs.saturating_sub(1));
            first.redefined |= last.redefined || first.defs > 1;
            *last = first;
            life[src as usize + k] = ValueLife::default();
        }
        watch[to][0] = watch[from][0];
        true
    });
    // Each subsequent transfer appears later in the instruction stream.
    for &(to, from) in slot_copies.iter().rev() {
        slots[from as usize] = slots[to as usize];
    }
}

/// The registers of each bank that the chain of block `first` can need at once: its live
/// block-local values, and one instruction's operands with frame homes.
fn local_pressure(f: &Func, s: &mut FastPlanScratch, first: usize, pool_i: u32) -> [u32; 2] {
    const LIVE: u32 = u32::MAX - 1;
    const DEAD: u32 = u32::MAX - 2;
    let (mut live, mut most) = ([0u32; 2], [0u32; 2]);
    let bank = |s: &FastPlanScratch, v: u32| usize::from(s.val_cls[v as usize] != Cls::I);
    let born = |s: &mut FastPlanScratch, v: u32, live: &mut [u32; 2]| {
        if s.homes[v as usize] == FastHome::Local && s.life[v as usize].mark != LIVE {
            s.life[v as usize].mark = LIVE;
            live[bank(s, v)] += 1;
        }
    };
    let read = |s: &mut FastPlanScratch, v: u32, pos: u32, live: &mut [u32; 2]| {
        let v = s.root[v as usize];
        let life = &mut s.life[v as usize];
        if life.mark == LIVE && life.last_use <= pos {
            life.mark = DEAD;
            live[bank(s, v)] -= 1;
        }
    };
    if first == 0 {
        for p in &f.params {
            born(s, p.vreg.0, &mut live);
        }
    }
    let homed = |s: &FastPlanScratch, v: u32| {
        let v = s.root[v as usize];
        let n = u32::from(matches!(s.homes[v as usize], FastHome::Stack(_)));
        if bank(s, v) == 0 { [n, 0] } else { [0, n] }
    };
    let mut fixed = 0;
    // (a compare and the select it is emitted with count as one instruction)
    let mut before = [0u32; 2];
    for bi in first..f.blocks.len() {
        if !s.reach[bi] || s.chain[bi] != first as u32 {
            break;
        }
        let (insts, term) = s.code(f, bi);
        for (ii, i) in insts.iter().enumerate() {
            let pos = s.block_start[bi] + ii as u32;
            let cell = match *i {
                Inst::Load(_, _, base, off) | Inst::Store(_, base, off, _) => s.cell_of(base, off),
                // (a register it needs is taken from whatever value has it)
                Inst::Copy(_, _, 257..) => {
                    fixed = pool_i;
                    None
                }
                _ => None,
            };
            i.for_defs(&f.ops, |d| born(s, d.0, &mut live));
            if let (Some(c), Inst::Store(..)) = (cell, i) {
                born(s, c, &mut live);
            }
            let (to, from) = match *i {
                Inst::Copy(to, from, _) => (s.cells(to), s.cells(from)),
                _ => (0..0, 0..0),
            };
            for c in to.clone() { born(s, c, &mut live); }
            let mut own = [0u32; 2];
            let mut count = |v: u32| {
                let n = homed(s, v);
                own = [own[0] + n[0], own[1] + n[1]];
            };
            i.for_defs(&f.ops, |d| count(d.0));
            // (a call's operands are moved, not cached)
            if !matches!(i, any_call!()) {
                i.for_uses(&f.ops, |u| count(u.0));
            }
            if let Some(c) = cell {
                count(c);
            }
            for c in to.chain(from.clone()) { count(c); }
            most = std::array::from_fn(|k| most[k].max(live[k] + own[k] + before[k]));
            before = own;
            i.for_uses(&f.ops, |u| read(s, u.0, pos, &mut live));
            if let (Some(c), Inst::Load(..)) = (cell, i) {
                read(s, c, pos, &mut live);
            }
            for c in from { read(s, c, pos, &mut live); }
        }
        let pos = s.block_start[bi] + insts.len() as u32;
        if let Term::Branch(c, ..) | Term::Switch(c, _) = *term {
            most[0] = most[0].max(live[0] + 1);
            read(s, c.0, pos, &mut live);
        }
    }
    [most[0] + fixed, most[1]]
}

/// Leaves out the blocks that only jump: branches go to where they lead.
fn thread_jumps(f: &Func, s: &mut FastPlanScratch) {
    let nb = f.blocks.len();
    crate::regalloc::scratch_ready(&mut s.thread, nb);
    s.thread.extend(0..nb as u32);
    let jumps = |s: &FastPlanScratch, bi: usize| match *s.code(f, bi).1 {
        Term::Jump(t) if bi > 0 && s.reach[bi] && t as usize != bi && f.blocks.insts(bi).iter().all(|i| s.emits_nothing(i)) => Some(t as usize),
        _ => None,
    };
    let mut any = false;
    // forward ones first, each to a target already settled; then those back to a real block
    for bi in (1..nb).rev() {
        if let Some(t) = jumps(s, bi).filter(|&t| t > bi) {
            s.thread[bi] = s.thread[t];
            any = true;
        }
    }
    for bi in 1..nb {
        if let Some(t) = jumps(s, bi).filter(|&t| t < bi && jumps(s, t).is_none()) {
            s.thread[bi] = t as u32;
            any = true;
        }
    }
    if !any {
        return;
    }
    // (an unwinder lands on a cleanup block itself)
    for b in f.blocks.iter() {
        if let Term::Invoke(_, pad) = b.term {
            s.thread[pad as usize] = pad;
        }
    }
    for bi in 0..nb {
        let t = s.thread[bi] as usize;
        s.thread[bi] = s.thread[t];
    }
    for bi in 0..nb {
        s.reach[bi] &= s.thread[bi] as usize == bi;
    }
    s.preds.clear();
    s.preds.resize(nb, 0);
    for bi in (0..nb).filter(|&bi| s.reach[bi]) {
        let term = s.code(f, bi).1;
        for t in term.succs(&f.ops) {
            let t = s.thread[t as usize];
            s.preds[t as usize] += 1;
        }
        if let Term::Invoke(_, pad) = *term {
            s.preds[pad as usize] += 1;
        }
    }
}

/// Whether the entry can be revisited and whether any block is in a loop.
fn plan_blocks(options: &relax_session::Options, f: &Func, cfg: &FastArchCfg, s: &mut FastPlanScratch) -> (bool, bool) {
    let nb = f.blocks.len();
    reset_vec(&mut s.reach, nb, true);
    if nb != 1 || f.blocks[0].may_have(op::CALL) {
        s.tail = crate::tail::sibling_calls(options, f, &s.reach, cfg.tail);
    } else {
        s.tail.clear();
    }
    crate::regalloc::scratch_ready(&mut s.chain, nb);
    if nb == 1 {
        // A successor of the only block is a back edge. Parameters then
        // need stable homes even though the body has no other predecessors.
        let repeats = s.code(f, 0).1.succs(&f.ops).next().is_some();
        s.chain.push(0);
        reset_vec(&mut s.is_loop_block, 1, if repeats { 3 } else { 0 });
        if repeats { reset_vec(&mut s.thread, 1, 0); }
        return (repeats, repeats);
    }
    // back edges (a successor at or before its block: lowering lays loops out in order): every
    // block from the target to the source is in the loop (prefix sums, O(B))
    // Propagate reachability in the same scan. Only a newly reachable earlier
    // block has missed its turn and needs a worklist visit.
    reset_vec(&mut s.loop_diff, nb + 1, 0);
    reset_vec(&mut s.preds, nb, 0);
    reset_vec(&mut s.is_loop_block, nb, 0);
    s.reach[1..].fill(false);
    s.stack.clear();
    let mut entry_target = false;
    for bi in 0..nb {
        for t in s.code(f, bi).1.succs(&f.ops) {
            let t = t as usize;
            if s.reach[bi] && !s.reach[t] {
                s.reach[t] = true;
                if t < bi { s.stack.push(t as u32); }
            }
            if t == 0 {
                entry_target = true;
            }
            if t == bi {
                s.is_loop_block[bi] |= 2;
            }
            if t <= bi {
                s.loop_diff[t] += 1;
                s.loop_diff[bi + 1] -= 1;
            }
        }
    }
    while let Some(b) = s.stack.pop() {
        for t in s.code(f, b as usize).1.succs(&f.ops) {
            if !s.reach[t as usize] {
                s.reach[t as usize] = true;
                s.stack.push(t);
            }
        }
    }
    for bi in (0..nb).filter(|&bi| s.reach[bi]) {
        let term = s.code(f, bi).1;
        for t in term.succs(&f.ops) {
            s.preds[t as usize] += 1;
        }
        if let Term::Invoke(_, pad) = *term {
            s.preds[pad as usize] += 1;
        }
    }
    for bi in 0..nb {
        let c = if s.follows(f, bi) { s.chain[bi - 1] } else { bi as u32 };
        s.chain.push(c);
    }
    let mut depth = 0i32;
    let mut has_loops = false;
    for bi in 0..nb {
        depth += s.loop_diff[bi];
        if depth > 0 {
            s.is_loop_block[bi] |= 1;
            has_loops = true;
        }
    }
    (entry_target, has_loops)
}

/// A call epoch only describes one straight-line chain. Check the shortlisted values
/// together across branches and back edges. Reuse the access marks, loop deltas and the two
/// pressure counters that have not yet been filled. One bit per value in all three tables.
fn call_crossings(f: &Func, s: &mut FastPlanScratch, top: [&[(u32, u32); 16]; 2], has_loops: bool) {
    let mut candidates = 0;
    for (k, &(_, v)) in top.into_iter().flatten().enumerate() {
        if v == u32::MAX { continue; }
        let life = &mut s.life[v as usize];
        // The second bank holds FP values. A call confined to a sibling path
        // need not force every scalar in an acyclic function into the frame.
        if (life.in_loop || k >= 16) && !life.crosses_call {
            life.mark = 1 << k;
            candidates |= life.mark;
        }
    }
    if candidates == 0 { return; }
    let mut across = 0;
    let nb = f.blocks.len();
    s.loop_diff.fill(0);
    for bi in 0..nb {
        if !s.reach[bi] { continue; }
        let (insts, term) = s.code(f, bi);
        let (mut live, mut defs, mut killed) = (0, 0, 0);
        let read = |v| s.life[s.root(v).0 as usize].mark;
        // A coalesced copy reads its root but never overwrites it.
        let write = |v: VReg| s.life[v.0 as usize].mark;
        for i in insts {
            let (mut uses, mut writes) = (0, 0);
            i.for_uses(&f.ops, |v| uses |= read(v));
            i.for_defs(&f.ops, |v| writes |= write(v));
            match *i {
                Inst::Load(_, _, p, off) => {
                    if let Some(c) = s.cell_of(p, off) { uses |= read(VReg(c)); }
                }
                Inst::Store(_, p, off, _) => {
                    if let Some(c) = s.cell_of(p, off) { writes |= write(VReg(c)); }
                }
                Inst::Copy(to, from, _) => {
                    let (to, from) = (s.cells(to), s.cells(from));
                    if to != from {
                        for v in from { uses |= read(VReg(v)); }
                        for v in to { writes |= write(VReg(v)); }
                    }
                }
                _ => {}
            }
            live |= uses & !defs;
            across |= uses & killed;
            // Arguments are read before a call and its results are defined after it.
            if matches!(i, any_call!()) && !matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Asm(_), .. })) {
                killed = candidates;
            }
            defs |= writes;
            killed &= !writes;
        }
        term.for_uses(&f.ops, |v| {
            live |= read(v) & !defs;
            across |= read(v) & killed;
        });
        s.loop_diff[bi] = live as i32;
        s.pressure[bi].local = [defs, killed];
    }
    loop {
        let mut changed = false;
        for bi in (0..nb).rev() {
            if !s.reach[bi] { continue; }
            let term = s.code(f, bi).1;
            let out = term.succs(&f.ops).fold(0, |mask, t| mask | s.loop_diff[t as usize] as u32);
            let [defs, killed] = s.pressure[bi].local;
            across |= out & killed;
            if let Term::Invoke(_, pad) = *term {
                // A throwing call never defines its normal results on the unwind edge.
                across |= s.loop_diff[pad as usize] as u32;
            }
            let more = out & !defs & !(s.loop_diff[bi] as u32);
            if more != 0 {
                s.loop_diff[bi] |= more as i32;
                changed = true;
            }
        }
        // Without back edges every successor has already been visited.
        if !has_loops || !changed || across == candidates { break; }
    }
    while across != 0 {
        let k = across.trailing_zeros() as usize;
        s.life[top[k / 16][k % 16].1 as usize].crosses_call = true;
        across &= across - 1;
    }
    for p in &mut s.pressure { p.local = [0; 2]; }
}

/// The plan of `f` for a streaming emitter, or None (the function goes to the regular path).
/// Eligibility, the pre-scan, Micro-SROA, homes and the frame layout. Only calls in
/// functions with loops can require more than a linear scan for register homes.
pub(crate) fn prepare_fast(options: &relax_session::Options, f: &Func, sym_class: u64, cfg: &FastArchCfg, scratch: &mut FastScratch) -> Option<FastPlanMeta> {
    let FastScratch { plan: s, vars, fix, seeds, flush_buf, .. } = scratch;
    // ---- phase 1: header, classes, loops, the scan
    if f.naked() || f.aux().cabi.is_some() || f.blocks.is_empty() || f.vregs.len() > MAX_FAST_VREGS || f.slots.len() > MAX_FAST_SLOTS || crate::regalloc::check_on(options) {
        return reject(f, if f.aux().cabi.is_some() { "cabi" } else { "header" });
    }
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    let ns = f.slots.len();
    let mut has_flt = false;
    crate::regalloc::scratch_ready(&mut s.val_cls, nv + MAX_FIELDS * ns);
    for v in f.vregs.iter() {
        let cls = v.cls();
        if cls.is_vec() { return reject(f, "simd"); }
        has_flt |= cls != Cls::I;
        s.val_cls.push(cls);
    }
    crate::regalloc::scratch_ready(&mut s.life, nv + MAX_FIELDS * ns);
    s.life.resize(nv, ValueLife::default());
    reset_vec(&mut s.v_slot_ptr, nv, SlotPtr::NONE);
    reset_vec(&mut s.v_remat, nv, FastRemat::No);
    crate::regalloc::scratch_ready(&mut s.block_start, nb);
    reset_vec(&mut s.pressure, nb, BlockPressure::default());
    reset_vec(&mut s.slot_state, ns, SlotScan::default());
    crate::regalloc::scratch_ready(&mut s.ptr_chain, 16);
    crate::regalloc::scratch_ready(&mut s.slot_copies, 16);

    reset_vec(&mut s.ext, nv, 0);
    let (entry_target, has_loops) = plan_blocks(options, f, cfg, s);

    // parameters: defined before block 0 (in a loop when anything branches back to the entry)
    let (mut np_i, mut np_f) = (0u32, 0u32);
    for p in &f.params {
        let k = p.vreg.0 as usize;
        let v = &mut s.life[k];
        v.defs = v.defs.saturating_add(1);
        v.block = if entry_target { CROSS_BLK } else { 1 };
        v.arrives = true;
        v.redefined = entry_target;
        // (the entry block is the first segment)
        v.seg = 2;
        if s.val_cls[k] == Cls::I { np_i += 1 } else { np_f += 1 }
    }
    // the entry's cache starts with them
    s.pressure[0].bound = [np_i, np_f];
    let int_arg_regs = cfg.arg_int.len() as u8;
    let stack_params = np_i > int_arg_regs as u32 || np_f > cfg.flt_arg_regs as u32;

    let mut pos = 1u32;
    let mut total = 0usize;
    let mut max_over = 0u32;
    let mut has_calls = false;
    let (mut epoch, mut seg) = (0u16, 0u32);
    let mut has_copy = false;
    let mut may_coalesce = false;
    let mut used_features = f.used_features;
    let mut has_domain = false;
    let mut has_tls = false;
    let pool_i = cfg.caller_int.len() as u32;
    for (bi, b) in f.blocks.iter().enumerate() {
        // (occupants and lives count per chain, under its first block)
        let block = s.chain[bi];
        s.block_start.push(pos);
        if !s.reach[bi] {
            // never emitted: nothing in it is read or needs a place
            pos += b.insts.len() as u32 + 1;
            continue;
        }
        seg += u32::from(block == bi as u32);
        let w = if s.is_loop_block[bi] & 1 != 0 { 8 } else { 1 };
        let (insts, term) = s.code(f, bi);
        used_features |= term.ir_features(&f.ops);
        if s.tail_at(bi).is_some() {
            used_features |= IrFeature::TailCall.bit();
        }
        total += insts.len();
        if total > MAX_FAST_INSTS {
            return reject(f, "size");
        }
        for (ii, i) in insts.iter().enumerate() {
            used_features |= i.ir_features(&f.ops);
            if !inst_ok(f, i, cfg) {
                return reject(f, match i {
                    _ if let Some(CallRef { callee: Callee::CFn(..), .. }) = f.ops.as_call(i) => "CFn",
                    _ if let Some(CallRef { callee: Callee::CIndirect(..), .. }) = f.ops.as_call(i) => "CIndirect",
                    _ if let Some(CallRef { callee: Callee::CHost(..), .. }) = f.ops.as_call(i) => "CHost",
                    _ if let Some(CallRef { callee: Callee::Asm(..), .. }) = f.ops.as_call(i) => "asm",
                    Inst::AtomicLoad(..) => "AtomicLoad",
                    Inst::AtomicStore(..) => "AtomicStore",
                    Inst::AtomicRmw(..) => "AtomicRmw",
                    Inst::AtomicCas(..) => "AtomicCas",
                    Inst::LoadX(..) | Inst::StoreX(..) => "indexed",
                    Inst::IBinI(..) => "IBinI",
                    Inst::IBit(..) => "IBit",
                    Inst::FMulAdd(..) => "FMulAdd",
                    _ => "other",
                });
            }
            let mut at = At { block, pos, epoch, seg, weight: w };
            let call = matches!(i, any_call!());
            if let Some((d, e)) = known_ext(i) {
                s.ext[d.0 as usize] = e;
            }
            i.for_uses(&f.ops, |u| touch(s, u.0 as usize, at).read(at, call));
            match i {
                _ if let Some(CallRef { callee: c, args, rets, .. }) = f.ops.as_call(i) => {
                    if matches!(c, Callee::Asm(_)) {
                        if ii + 1 == insts.len() && matches!(term, Term::Invoke(..)) { return reject(f, "invoke"); }
                        pos += 1;
                        continue;
                    }
                    let (mut ni, mut nf, mut ov) = (0u8, 0u8, 0u32);
                    for (k, a) in args.iter().enumerate() {
                        let int = f.cls(*a) == Cls::I;
                        let (used, regs) = if int { (&mut ni, int_arg_regs) } else { (&mut nf, cfg.flt_arg_regs) };
                        if *used < regs {
                            s.life[a.0 as usize].hint = 1 + if int { cfg.arg_int[*used as usize] } else { *used };
                            *used += 1;
                            continue;
                        }
                        // Darwin packs narrow arguments. AAPCS also needs special handling
                        // for spilled floats. Keep only the shared whole-word layout here.
                        if cfg.c_abi != crate::cabi::Target::SysV && c_signature(&f.ops, c).is_some_and(|sig| {
                            !matches!(sig.args.get(k), Some(CArg::Scalar(Mem::Int(8, _) | Mem::F64)))
                        }) {
                            return reject(f, "packed_args");
                        }
                        ov += 1;
                    }
                    let ri = rets.iter().filter(|r| f.cls(**r) == Cls::I).count();
                    if ri > 2 || rets.len() - ri > 2 {
                        return reject(f, "results");
                    }
                    max_over = max_over.max(ov);
                    has_calls |= s.tail_at(bi) != Some(ii);
                    // the arguments are read before the call, the results written after it
                    epoch += 1;
                    seg += 1;
                    (at.epoch, at.seg) = (epoch, seg);
                    for r in rets {
                        s.life[r.0 as usize].arrives = true;
                    }
                }
                Inst::Iconst(d, k) => s.v_remat[d.0 as usize] = FastRemat::Const(*k),
                Inst::Fconst(d, bits, w64) => s.v_remat[d.0 as usize] = FastRemat::FConst(*bits, *w64),
                Inst::FnAddr(d, id) => s.v_remat[d.0 as usize] = FastRemat::Thunk(*id),
                Inst::Addr(d, sym) => {
                    if SymClass::of(sym_class, sym.id) == SymClass::Domain {
                        has_domain = true;
                    } else {
                        s.v_remat[d.0 as usize] = FastRemat::Sym(*sym);
                    }
                }
                Inst::SlotAddr(d, sl) => {
                    let (dk, sk) = (d.0 as usize, *sl as usize);
                    s.slot_state[sk].flags |= SS_REF;
                    let old = s.v_slot_ptr[dk].slot;
                    if old != NO_SLOT {
                        s.slot_state[old as usize].flags |= SS_ESC;
                        s.slot_state[sk].flags |= SS_ESC;
                    }
                    s.v_slot_ptr[dk] = SlotPtr { slot: *sl, off: 0 };
                }
                Inst::Mov(d, a) => {
                    may_coalesce = true;
                    s.ptr_chain.push((d.0, a.0, 0));
                }
                Inst::Conv(Conv::IntToInt(_), ..) => may_coalesce = true,
                Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, d, a, k) => {
                    may_coalesce |= *k == 0;
                    if let Ok(k) = i32::try_from(*k) {
                        s.ptr_chain.push((d.0, a.0, k));
                    }
                }
                Inst::IBinI(IOp::Sub, IntTy { bits: 64, .. }, d, a, k) => {
                    may_coalesce |= *k == 0;
                    if let Some(k) = k.checked_neg().and_then(|n| i32::try_from(n).ok()) {
                        s.ptr_chain.push((d.0, a.0, k));
                    }
                }
                Inst::IBinI(IOp::Add | IOp::Sub | IOp::Or | IOp::Xor | IOp::Shl | IOp::Shr, _, _, _, 0) => may_coalesce = true,
                Inst::Load(m, ..) | Inst::Store(m, ..) => {
                    // a possible cell occupant
                    s.pressure[block as usize].bound[usize::from(mem_cls_bytes(*m).0 != Cls::I)] += 1;
                }
                // x8 (arm64) / rdi, rsi, rcx (x64): a fixed-register need may displace a live value
                Inst::Copy(_, _, n) => {
                    has_copy = true;
                    if *n > 256 { s.pressure[block as usize].bound[0] += pool_i; }
                    if *n <= MAX_SLOT_BYTES {
                        let fields = SlotScan::capacity(*n) as u32;
                        for bound in &mut s.pressure[block as usize].bound { *bound += 2 * fields; }
                    }
                }
                Inst::TlsAddr(..) | Inst::Coverage { .. } => has_tls = true,
                _ => {}
            }
            i.for_defs(&f.ops, |d| touch(s, d.0 as usize, at).write(at));
            pos += 1;
        }
        let at = At { block, pos, epoch, seg, weight: w };
        match term {
            Term::Jump(_) | Term::Unreachable => {}
            Term::Branch(c, ..) | Term::Switch(c, _) => {
                if let Term::Switch(_, id) = *term {
                    crate::regalloc::scratch_ready(&mut fix.jumps, f.ops.switch(id).targets.len());
                }
                touch(s, c.0 as usize, at).read(at, false);
            }
            any_ret!() => {
                let vals = f.ops.as_ret(term).unwrap();
                let ri = vals.iter().filter(|r| f.cls(**r) == Cls::I).count();
                if ri > 2 || vals.len() - ri > 2 {
                    return reject(f, "returns");
                }
                let (mut ni, mut nf) = (0u8, 0u8);
                for v in vals {
                    let int = f.cls(*v) == Cls::I;
                    let n = if int { &mut ni } else { &mut nf };
                    let life = touch(s, v.0 as usize, at);
                    life.read(at, true);
                    if life.hint == 0 {
                        life.hint = 1 + if int { cfg.ret_int[*n as usize] } else { *n };
                    }
                    *n += 1;
                }
            }
            Term::Invoke(..) => {
                if !matches!(b.insts.last(), Some(any_call!())) {
                    return reject(f, "invoke");
                }
                has_calls = true;
                if fix.pads.capacity() == 0 { crate::regalloc::scratch_ready(&mut fix.pads, 1); }
            }
            Term::Resume => has_calls = true,
            Term::BranchCmp(..) => return reject(f, "BranchCmp"),
        }
        pos = s.block_start[bi] + b.insts.len() as u32 + 1;
    }

    // A value of several definitions is none of them.
    for (k, v) in s.life.iter_mut().enumerate() {
        if v.defs != 1 {
            s.v_remat[k] = FastRemat::No;
            s.ext[k] = 0;
            let p = &mut s.v_slot_ptr[k];
            if p.slot != NO_SLOT {
                s.slot_state[p.slot as usize].flags |= SS_ESC;
                *p = SlotPtr::NONE;
            }
        }
    }

    // ---- phase 2: Micro-SROA (no RIR mutation)
    // A named slot needs its own stable frame address at every stop.
    for d in &f.aux().dbg {
        if let DbgLoc::Slot(slot, _) = d.loc {
            if let Some(st) = s.slot_state.get_mut(slot as usize) {
                st.flags |= SS_ESC;
            }
        }
    }
    let mut end = nv;
    for sl in 0..ns {
        let st = &mut s.slot_state[sl];
        if st.flags & SS_REF == 0 {
            continue;
        }
        let slot = &f.slots[sl];
        if slot.align() > 16 {
            return reject(f, "alignment");
        }
        if slot.size == 0 || slot.size > MAX_SLOT_BYTES {
            st.flags |= SS_ESC;
        } else if st.flags & SS_ESC == 0 {
            st.first = end as u32;
            end += SlotScan::capacity(slot.size);
        }
    }
    // single-step moves and `+ k`: the destination is the source's address (or constant) too.
    // Chains run in instruction order, so one pass settles nearly all; a few more settle the
    // rest, and what is left unsettled is an ordinary value (its source's slot escapes below).
    for _ in 0..4 {
        let mut changed = false;
        for &(d, src, delta) in &s.ptr_chain {
            let (dk, sk) = (d as usize, src as usize);
            let sp = s.v_slot_ptr[sk];
            if s.life[dk].defs != 1 {
                if sp.slot != NO_SLOT {
                    s.slot_state[sp.slot as usize].flags |= SS_ESC;
                }
                continue;
            }
            if sp.slot != NO_SLOT {
                if s.v_slot_ptr[dk].slot == NO_SLOT {
                    match sp.off.checked_add(delta).filter(|&o| o.unsigned_abs() <= (1 << 30)) {
                        Some(off) => {
                            s.v_slot_ptr[dk] = SlotPtr { slot: sp.slot, off };
                            changed = true;
                        }
                        None => s.slot_state[sp.slot as usize].flags |= SS_ESC,
                    }
                }
                continue;
            }
            if s.v_remat[dk] == FastRemat::No {
                let r = match (s.v_remat[sk], delta) {
                    (FastRemat::No, _) => FastRemat::No,
                    (r, 0) => r,
                    (FastRemat::Const(k), _) => FastRemat::Const(k.wrapping_add(delta as i64)),
                    (FastRemat::Sym(y), _) => FastRemat::Sym(y.plus(delta as i64)),
                    _ => FastRemat::No,
                };
                if r != FastRemat::No {
                    s.v_remat[dk] = r;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let track_ranges = !has_loops && has_copy && has_flt && ns >= 2;
    if end != nv {
        // Reserve only the cells each candidate can hold. Compact in place after the scan.
        s.life.resize(end, ValueLife::default());
        scan_slot_uses(f, s, track_ranges);
        settle_copies(f, s);
    }

    // the slots: promoted to cells, elided (never accessed), or in the frame
    crate::regalloc::scratch_ready(&mut s.slots, ns);
    let mut n_cells = 0u32;
    let mut non_sroa = 0u64;
    for sl in 0..ns {
        let st = s.slot_state[sl];
        let size = f.slots[sl].size;
        let esc = st.flags & SS_ESC != 0
            || st.fields[1].bytes != 0 && st.fields[0].bytes > st.fields[1].off;
        let d = if st.flags & SS_REF == 0 || !esc && st.present == 0 {
            FastSlot::Unused
        } else if esc {
            let a = f.slots[sl].align().max(1) as u64;
            non_sroa = (non_sroa + a - 1) / a * a + size as u64;
            FastSlot::Stack(-1)
        } else {
            let first = nv as u32 + n_cells;
            let mut fields = st.present;
            while fields != 0 {
                let k = fields.trailing_zeros() as usize;
                fields &= fields - 1;
                s.val_cls.push(code_cls(st.fields[k].cls));
                s.life[nv + n_cells as usize] = s.life[st.first as usize + k];
                n_cells += 1;
            }
            FastSlot::Cells(first)
        };
        s.slots.push(d);
    }
    let n_vals = nv + n_cells as usize;
    s.life.truncate(n_vals);
    // ---- phase 3: copies
    if track_ranges && !s.slot_copies.is_empty() { share_cells(s); }
    coalesce(f, s, may_coalesce || n_cells != 0);

    // ---- phase 4: homes, pinned registers, frame
    reset_vec(&mut s.homes, n_vals, FastHome::Local);
    let mut top_i = [(0u32, u32::MAX); 16];
    let mut top_f = [(0u32, u32::MAX); 16];
    let offer = |top: &mut [(u32, u32); 16], k: usize, score: u32, v: u32| {
        if k == 0 || score <= top[k - 1].0 && top[k - 1].1 != u32::MAX {
            return;
        }
        let mut j = k - 1;
        while j > 0 && (top[j - 1].1 == u32::MAX || top[j - 1].0 < score) {
            top[j] = top[j - 1];
            j -= 1;
        }
        top[j] = (score, v);
    };
    let pin_calls = has_calls && nb > 1 && (has_loops || has_flt);
    for v in 0..n_vals {
        if pin_calls { s.life[v].mark = 0; }
        let p = if v < nv { s.v_slot_ptr[v] } else { SlotPtr::NONE };
        let home = if s.life[v].uses == 0 || s.root[v] != v as u32 {
            // (a cell only ever written too; a copy is read where its root is)
            Some(FastHome::Dead)
        } else if p.slot != NO_SLOT {
            // an address into the frame is rebuilt at each use; one into a promoted (or never
            // accessed) slot is never built
            Some(if s.slots[p.slot as usize] == FastSlot::Stack(-1) { FastHome::Remat } else { FastHome::Dead })
        } else if v < nv && s.v_remat[v] != FastRemat::No {
            Some(FastHome::Remat)
        } else {
            None
        };
        if let Some(h) = home {
            s.homes[v] = h;
            continue;
        }
        let life = &s.life[v];
        let int = s.val_cls[v] == Cls::I;
        if life.local() {
            if !pin_calls {
                s.pressure[(life.block - 1) as usize].local[usize::from(!int)] += 1;
            }
            continue;
        }
        s.homes[v] = FastHome::Stack(NO_HOME);
        if !has_calls || life.in_loop || !int && pin_calls && !life.crosses_call || life.gain(cfg.cost) > 0 {
            if int { offer(&mut top_i, 16, life.score, v as u32) } else { offer(&mut top_f, 16, life.score, v as u32) }
        }
    }
    if pin_calls {
        call_crossings(f, s, [&top_i, &top_f], has_loops);
        for (v, &home) in s.homes.iter().enumerate() {
            if home == FastHome::Local {
                let b = (s.life[v].block - 1) as usize;
                s.pressure[b].local[usize::from(s.val_cls[v] != Cls::I)] += 1;
            }
        }
    }
    crate::regalloc::scratch_ready(&mut s.used_callee_int, 10);
    crate::regalloc::scratch_ready(&mut s.used_callee_flt, 8);
    let mut taken = [0u32; 2];
    for (flt, top) in [(false, &top_i), (true, &top_f)] {
        if top[0].1 == u32::MAX { continue; }
        let callee = if flt { cfg.pinned_flt } else { cfg.pinned_int };
        let args = (!flt).then_some(cfg.arg_int);
        let arg = |k: usize| match args {
            Some(a) => a.get(k).copied(),
            None => (k < cfg.flt_arg_regs as usize).then_some(k as u8),
        };
        // a parameter arrives in its register and holds it until its last read
        let mut arrives = [u32::MAX; 32];
        let mut incoming = 0u32;
        let can_pin = pin_calls && (has_loops || flt);
        if !has_calls || can_pin {
            for (k, p) in f.params.iter().filter(|p| (s.val_cls[p.vreg.0 as usize] != Cls::I) == flt).enumerate() {
                let Some(r) = arg(k) else { break };
                arrives[r as usize] = p.vreg.0;
                incoming |= 1 << r;
            }
        }
        let (bank, mut left) = if can_pin {
            let pool = if flt { cfg.caller_flt } else { cfg.caller_int };
            // Leave room for three source operands and a distinct result.
            (&pool[..cfg.pin_regs[usize::from(flt)] as usize], pool.len() as u8 - 4)
        } else if flt && !has_calls {
            // A leaf's FP argument registers can all be occupied on entry.
            (cfg.caller_flt, cfg.caller_flt.len() as u8 - 4)
        } else {
            (cfg.leaf_int, if has_calls { 0 } else { cfg.leaf_int_max })
        };
        let mut callee = callee.iter();
        for &(_, v) in top.iter().take_while(|t| t.1 != u32::MAX) {
            let own = |r: u8| if arrives[r as usize] == v { 0 } else { 1 };
            let free = |r: &&u8| taken[usize::from(flt)] & (1 << **r) == 0 && (incoming & (1 << **r) == 0 || own(**r) == 0);
            let life = &s.life[v as usize];
            let r = if left > 0 && (!has_calls || (life.in_loop || flt) && !life.crosses_call) {
                bank.iter().filter(free).min_by_key(|r| own(**r)).copied()
            } else { None };
            let r = match r {
                Some(r) => {
                    left -= 1;
                    taken[usize::from(flt)] |= 1 << r;
                    r
                }
                None => {
                    if !life.in_loop && life.gain(cfg.cost) <= 0 {
                        continue;
                    }
                    let Some(&r) = callee.next() else { continue };
                    if flt { s.used_callee_flt.push(r) } else { s.used_callee_int.push(r) }
                    r
                }
            };
            s.homes[v as usize] = if flt { FastHome::PinnedFlt(r) } else { FastHome::PinnedInt(r) };
        }
    }
    s.pool_int = Pool::without(cfg.caller_int, taken[0]);
    s.pool_flt = Pool::without(cfg.caller_flt, taken[1]);

    // block-local values per chain, and their spill area: a chain that can have more of them at
    // once than its pool holds spills each at most to one word
    let mut max_local_spills = 0u32;
    for bi in 0..nb {
        let BlockPressure { local: [li, lf], bound: [i, x] } = s.pressure[bi];
        let (over_i, over_f) = (li > 0 && i > s.pool_int.n as u32, lf > 0 && x > s.pool_flt.n as u32);
        if over_i || over_f {
            let [i, x] = local_pressure(f, s, bi, pool_i);
            let sp_i = if over_i && i > s.pool_int.n as u32 { li } else { 0 };
            let sp_f = if over_f && x > s.pool_flt.n as u32 { lf } else { 0 };
            max_local_spills = max_local_spills.max(sp_i + sp_f);
        }
    }
    s.max_local_spills = max_local_spills;

    // frame, from sp up: outgoing arguments, block spills, homes, the domain word, the slots,
    // the callee-saved registers ([fp - 8k])
    let out_args_bytes = 8 * max_over as i32;
    let mut off = out_args_bytes;
    let local_spill_base = off;
    off += 8 * max_local_spills as i32;
    let home_start = off;
    s.join_floats = false;
    for v in 0..n_vals {
        if s.homes[v] == FastHome::Stack(NO_HOME) {
            s.join_floats |= !has_loops && s.val_cls[v] != Cls::I;
            s.homes[v] = FastHome::Stack(off);
            off += 8;
        }
    }
    let limit = if has_calls || has_domain || has_tls { MAX_FAST_HOME_BYTES } else { MAX_LEAF_HOME_BYTES };
    if (off - home_start) as u32 + 8 * max_local_spills > limit {
        return reject(f, "homes");
    }
    if nb > 1 { thread_jumps(f, s); }
    if has_flt && !has_loops && nb >= 4 { fold_float_diamonds(f, s); }
    // An address nothing reads leaves the thread's block unread too: a body names the block's key
    // and slow path exactly when it names something in it.
    let has_domain = has_domain && (0..nb).filter(|&bi| s.reach[bi]).flat_map(|bi| s.code(f, bi).0).any(|i| {
        matches!(i, Inst::Addr(d, sym) if SymClass::of(sym_class, sym.id) == SymClass::Domain && s.homes[d.0 as usize] != FastHome::Dead)
    });
    let dom_slot = if has_domain {
        let d = off;
        off += 8;
        Some(d)
    } else {
        None
    };
    // a slot in the frame needs a frame base: a frameless x86-64 body's rsp is 8 mod 16, so
    // even a zero-sized slot (an over-aligned one taken by address) gets the frame record
    let mut has_stack_slot = false;
    let slot_align = |size| if size >= 16 { 16 } else if size >= 8 { 8 } else { 1 };
    if non_sroa >= SHARE_SLOT_BYTES {
        // Keep the baseline allocator's lifetime-based slot sharing for large frames.
        // Its offsets grow down from the top of the slot area, ours grow up from SP.
        let share = !crate::stats::opt_off(options, "-slotcolor");
        let (at, size, _) = crate::frame::slot_layout_aligned(f, 0, share, slot_align, true);
        let top = (off as i64 + size + 15) & !15;
        // A derived pointer can add another signed GiB to a frame displacement.
        let saved = 8 * (s.used_callee_int.len() + s.used_callee_flt.len()) as i64;
        if top + saved + 15 >= 1 << 30 {
            return reject(f, "displacement");
        }
        for (slot, distance) in s.slots.iter_mut().zip(at) {
            if *slot == FastSlot::Stack(-1) {
                *slot = FastSlot::Stack((top - distance) as i32);
            }
        }
        // Reuse the addresses from the plan. A coalesced whole-slot copy is a no-op,
        // but the regular path must handle a partial overlap in the final layout.
        if share && has_copy {
            for i in f.blocks.iter().flat_map(|b| b.insts) {
                let Inst::Copy(d, src, n) = i else { continue };
                if let (Some(a), Some(b)) = (s.frame_addr(d.0), s.frame_addr(src.0)) {
                    if a != b && a.abs_diff(b) < *n as u64 { return reject(f, "overlap"); }
                }
            }
        }
        has_stack_slot = true;
        off = top as i32;
    } else {
        for sl in 0..ns {
            if s.slots[sl] == FastSlot::Stack(-1) {
                has_stack_slot = true;
                let slot = &f.slots[sl];
                let a = slot.align().max(slot_align(slot.size)) as i32;
                off = (off + a - 1) / a * a;
                s.slots[sl] = FastSlot::Stack(off);
                off += slot.size as i32;
            }
        }
    }
    off = (off + 7) / 8 * 8;
    let saved_bytes = 8 * (s.used_callee_int.len() + s.used_callee_flt.len()) as i32;
    let frame_bytes = (off + saved_bytes + 15) / 16 * 16;
    let frame_bytes = if off == 0 && saved_bytes == 0 { 0 } else { frame_bytes };
    // an overflow argument's word is its home: [fp + 16 + 8k] = [sp + frame + 16 + 8k]
    if stack_params {
        let (mut ni, mut nf, mut at) = (0u8, 0u8, frame_bytes + 16);
        for p in &f.params {
            let (used, regs) = if s.val_cls[p.vreg.0 as usize] == Cls::I { (&mut ni, int_arg_regs) } else { (&mut nf, cfg.flt_arg_regs) };
            if *used < regs {
                *used += 1;
                continue;
            }
            if let FastHome::Stack(home) = &mut s.homes[p.vreg.0 as usize] {
                *home = at;
            }
            at += 8;
        }
    }
    let frameless = !has_calls && !has_loops && frame_bytes == 0 && !has_stack_slot && !stack_params && dom_slot.is_none() && !has_tls && !crate::stats::opt_off(options, "-frameless");
    if has_domain { used_features |= IrFeature::TlsAccess.bit(); }
    if has_domain || has_tls {
        crate::regalloc::scratch_ready(&mut fix.tls_cold, 1);
    }
    // Reserve on the kept heap before push can place a first allocation in the arena.
    crate::regalloc::scratch_ready(seeds, f.params.len());
    crate::regalloc::scratch_ready(flush_buf, cfg.caller_int.len() + cfg.caller_flt.len());
    if !f.aux().dbg.is_empty() {
        crate::regalloc::scratch_ready(&mut vars.calls, epoch as usize);
    }
    Some(FastPlanMeta {
        used_features,
        n_vregs: nv as u32,
        n_cells,
        frame_bytes,
        local_spill_base,
        dom_slot,
        frameless,
        entry_once: !entry_target,
        total_insts: total as u32,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A cache-sized test configuration (the arm64 one's shape).
    pub(crate) const TEST_CFG: FastArchCfg = FastArchCfg {
        pinned_int: &[19, 20, 21, 22, 23, 24, 25, 26, 27, 28],
        pinned_flt: &[8, 9, 10, 11, 12, 13, 14, 15],
        caller_int: &[9, 10, 11, 12, 13, 0, 1, 2, 3, 4, 5, 6, 7, 8],
        caller_flt: &[16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 0, 1, 2, 3, 4, 5, 6, 7],
        arg_int: &[0, 1, 2, 3, 4, 5, 6, 7],
        ret_int: [0, 1],
        leaf_int: &[0, 1, 2, 3, 4, 5, 6, 7],
        leaf_int_max: 8,
        pin_regs: [5, 13],
        flt_arg_regs: 8,
        cost: [4, 4, 4, 4],
        c_abi: crate::cabi::Target::Darwin64,
        tail: crate::tail::Arch::Arm64,
        supports_coverage: true,
        supports_locked_rmw: false,
        supports_popcnt: true,
        supports_fma: true,
    };

    pub(crate) fn fill(f: &mut Func, insts: Vec<Inst>, term: Term) -> u32 {
        let bi = f.block();
        let mut b = f.blocks.at_mut(bi as usize);
        b.set_insts(insts, 0);
        b.term = term;
        bi
    }

    /// One domain access, one dynamic and one fixed TLS address. The domain
    /// read runs in the prologue, the second block read with a live result.
    pub(crate) fn linux_cache_tls(compile: impl Fn(&Func, &[u8]) -> [Compiled; 2]) {
        let mut f = base("linux_tls");
        let [dom, var, fixed, sum, out] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.push_ret(Cls::I);
        let ty = IntTy { bits: 64, signed: false };
        fill(&mut f, vec![
            Inst::Addr(dom, Sym::new(0)), Inst::TlsAddr(var, Sym::new(1)),
            Inst::TlsStatic(fixed, Sym::new(2)), Inst::IBin(IOp::Add, ty, sum, dom, var),
            Inst::IBin(IOp::Sub, ty, out, sum, fixed),
        ], Term::Ret1(out));
        f.verify().unwrap();
        let bodies = compile(&f, &[SymClass::Domain as u8]);
        let fields = |b: &Compiled| b.relocs.iter().map(|r| (r.kind, r.target)).collect::<Vec<_>>();
        let mut expected = fields(&bodies[1]);
        for r in fields(&bodies[0]) {
            let i = expected.iter().position(|&x| x == r).expect("same Linux relocation");
            expected.swap_remove(i);
        }
        assert!(expected.is_empty(), "{expected:?}");
        #[cfg(target_arch = "aarch64")]
        let (key, slow) = (RelocKind::Pool64, RelocKind::A64Branch26);
        #[cfg(not(target_arch = "aarch64"))]
        let (key, slow) = (RelocKind::Imm32, RelocKind::X64Branch32);
        for body in bodies {
            let rels = fields(&body);
            assert!(rels.contains(&(key, Reloc::TlsKey)));
            assert_eq!(rels.iter().filter(|&&r| r == (slow, Reloc::TlsSlow)).count(), 2);
            #[cfg(target_arch = "aarch64")]
            {
                // A Mac has no Linux TCB. Check each mrs x16, tpidr_el0 and
                // supply a test thread pointer from a literal at that site.
                let cell = std::cell::Cell::new(0u64);
                let tp = cell.as_ptr() as u64 + 8;
                let mut code = body.code;
                let literal = code.len().next_multiple_of(8);
                code.resize(literal, 0);
                code.extend_from_slice(&tp.to_le_bytes());
                let mut reads = 0;
                for (i, w) in code[..body.text_len as usize].chunks_exact_mut(4).enumerate() {
                    if w == 0xd53b_d050u32.to_le_bytes() {
                        let delta = literal / 4 - i;
                        w.copy_from_slice(&(0x5800_0010 | (delta as u32) << 5).to_le_bytes());
                        reads += 1;
                    }
                }
                assert_eq!(reads, 3);
                let stub = code.len() as u64;
                let cold = 71u64;
                // ldr x16, .+8; ret; .quad block
                code.extend_from_slice(&0x5800_0050u32.to_le_bytes());
                code.extend_from_slice(&0xd65f_03c0u32.to_le_bytes());
                code.extend_from_slice(&(&cold as *const u64 as u64).to_le_bytes());
                link(&mut code, 0, &body.relocs, &|r| match r {
                    Reloc::TlsKey => (-8i32) as u32 as u64,
                    Reloc::TlsSlow => stub,
                    Reloc::Sym(s) => [8, 24, (-16i32) as u32 as u64][s.id as usize],
                    _ => panic!("{r:?}"),
                }).unwrap();
                let code = crate::exec::Code::new(&code).unwrap();
                // SAFETY: the leaf returns a word and its test cell and blocks outlive both calls.
                let run: extern "C" fn() -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                let hot = 37u64;
                for block in [&hot, &cold] {
                    let ptr = block as *const u64 as u64;
                    cell.set(if *block == hot { ptr } else { 0 });
                    assert_eq!(run(), (*block + 8 + ptr + 24).wrapping_sub(tp - 16));
                }
            }
            #[cfg(all(target_os = "linux", target_arch = "x86_64", not(relax)))]
            {
                std::thread_local! { static CELL: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }
                let reader = crate::exec::Code::new(&crate::x64::fs_reader()).unwrap();
                // SAFETY: fs_reader returns the calling thread's TCB self pointer.
                let tp: extern "C" fn() -> u64 = unsafe { std::mem::transmute(reader.ptr()) };
                CELL.with(|cell| {
                    let offset = (cell.as_ptr() as u64).wrapping_sub(tp()) as i64;
                    let key = i32::try_from(offset).unwrap() as u32;
                    let mut code = body.code;
                    let stub = code.len() as u64;
                    // mov r11, block; ret. The cold block differs from the hot one.
                    let cold = 71u64;
                    code.extend_from_slice(&[0x49, 0xbb]);
                    code.extend_from_slice(&(&cold as *const u64 as u64).to_le_bytes());
                    code.push(0xc3);
                    link(&mut code, 0, &body.relocs, &|r| match r {
                        Reloc::TlsKey => key as u64,
                        Reloc::TlsSlow => stub,
                        Reloc::Sym(s) => [8, 24, key as u64][s.id as usize],
                        _ => panic!("{r:?}"),
                    }).unwrap();
                    let code = crate::exec::Code::new(&code).unwrap();
                    // SAFETY: the leaf returns a word. Both TLS blocks and the code stay live.
                    let run: extern "C" fn() -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                    let hot = 37u64;
                    for block in [&hot, &cold] {
                        let ptr = block as *const u64 as u64;
                        cell.set(if *block == hot { ptr } else { 0 });
                        assert_eq!(run(), (*block + 8 + ptr + 24).wrapping_sub(cell.as_ptr() as u64));
                    }
                });
            }
        }
    }

    #[cfg(any(target_arch = "aarch64", all(target_arch = "x86_64", not(windows))))]
    pub(crate) fn fused_ops(compile: impl Fn(&Func) -> [Compiled; 2]) {
        for wide in [false, true] {
            for (np, na) in [(false, false), (true, false), (false, true), (true, true)] {
                let mut f = base("fused");
                let cls = if wide { Cls::F64 } else { Cls::F32 };
                let [a, b, c] = std::array::from_fn(|_| f.vreg(cls));
                f.set_params([a, b, c]);
                f.push_ret(cls);
                fill(&mut f, vec![Inst::FMulAdd(np, na, wide, b, a, b, c)], Term::Ret1(b));
                let bodies = compile(&f);
                #[cfg(target_arch = "x86_64")]
                if !std::is_x86_feature_detected!("fma") { continue; }
                let [fast, regular] = bodies.map(|b| crate::exec::Code::new(&b.code).unwrap());
                let run = |code: &crate::exec::Code, x: f64, y: f64, z: f64| {
                    // SAFETY: the three parameters and the result all have the selected precision.
                    if wide {
                        let call: extern "C" fn(f64, f64, f64) -> f64 = unsafe { std::mem::transmute(code.ptr()) };
                        call(x, y, z).to_bits()
                    } else {
                        let call: extern "C" fn(f32, f32, f32) -> f32 = unsafe { std::mem::transmute(code.ptr()) };
                        call(x as f32, y as f32, z as f32).to_bits() as u64
                    }
                };
                let e = if wide { f64::EPSILON } else { f32::EPSILON as f64 };
                for (x, y, z) in [(1.0 + e, 1.0 - e, -1.0), (-0.0, 3.0, 0.0), (f64::NAN, 1.0, 3.0), (2.0, 1.0, f64::NAN)] {
                    let got = run(&fast, x, y, z);
                    assert_eq!(got, run(&regular, x, y, z), "{wide} {np} {na}");
                    if x > 1.0 && !z.is_nan() && !np && !na { assert_ne!(got, 0, "one rounding"); }
                }
            }
        }
    }

    #[cfg(any(target_arch = "aarch64", all(target_arch = "x86_64", not(windows))))]
    pub(crate) fn mixed_results(compile: impl Fn(&Func) -> [Compiled; 2]) {
        for n in [3, 4] {
            let classes = &[Cls::I, Cls::F64, Cls::I, Cls::F64][..n];
            let mut callee = base("mixed_return");
            let vals: Vec<_> = classes.iter().map(|&c| callee.vreg(c)).collect();
            callee.set_rets(classes);
            let mut code = vec![Inst::Iconst(vals[0], 3), Inst::Fconst(vals[1], 5f64.to_bits(), true), Inst::Iconst(vals[2], 7)];
            if n == 4 { code.push(Inst::Fconst(vals[3], 11f64.to_bits(), true)); }
            let ret = callee.ops.ret(&vals);
            fill(&mut callee, code, ret);

            let mut caller = base("mixed_call");
            let [fun, dst] = std::array::from_fn(|_| caller.vreg(Cls::I));
            caller.set_params([fun, dst]);
            let rets: Vec<_> = classes.iter().map(|&c| caller.vreg(c)).collect();
            let mut code = vec![caller.ops.call(Callee::Indirect(fun), [], &rets)];
            for (k, &v) in rets.iter().enumerate() {
                let m = if classes[k] == Cls::I { Mem::Int(8, false) } else { Mem::F64 };
                code.push(Inst::Store(m, dst, 8 * k as i32, v));
            }
            fill(&mut caller, code, Term::Ret0);
            let callees = compile(&callee).map(|b| crate::exec::Code::new(&b.code).unwrap());
            for b in compile(&caller) {
                let code = crate::exec::Code::new(&b.code).unwrap();
                // SAFETY: caller takes the matching callee's address and a writable four-word buffer.
                let run: extern "C" fn(*const u8, *mut u64) = unsafe { std::mem::transmute(code.ptr()) };
                for target in &callees {
                    let mut out = [0; 4];
                    run(target.ptr(), out.as_mut_ptr());
                    assert_eq!(out, [3, 5f64.to_bits(), 7, if n == 4 { 11f64.to_bits() } else { 0 }]);
                }
            }
        }
    }

    #[cfg(any(target_arch = "aarch64", all(target_arch = "x86_64", not(windows))))]
    pub(crate) fn large_leaf(compile: impl Fn(&Func) -> [Compiled; 2]) {
        let (mut f, p) = leaf();
        let data = [1u64; 530];
        let vals: Vec<_> = data.iter().map(|_| f.vreg(Cls::I)).collect();
        let mut code: Vec<_> = vals.iter().enumerate().map(|(k, &v)| Inst::Load(Mem::Int(8, false), v, p, k as i32 * 8)).collect();
        let mut sum = vals[0];
        for &v in &vals[1..] {
            let next = f.vreg(Cls::I);
            code.push(Inst::IBin(IOp::Add, U64, next, sum, v));
            sum = next;
        }
        fill(&mut f, code, Term::Ret1(sum));
        let [fast, other] = compile(&f);
        assert!(fast.frame_size > MAX_FAST_HOME_BYTES);
        for b in [fast, other] {
            let code = crate::exec::Code::new(&b.code).unwrap();
            // SAFETY: the leaf sums exactly the supplied words.
            let run: extern "C" fn(*const u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            assert_eq!(run(data.as_ptr()), data.len() as u64);
        }
        let call = f.ops.call(Callee::Host(Sym::new(0)), [], []);
        f.blocks.at_mut(0).push(call, 0);
        assert!(plan(&f).is_none(), "non-leaf keeps the recursive frame limit");
    }

    fn plan(f: &Func) -> Option<(FastPlanMeta, FastPlanScratch)> {
        let mut s = FastScratch::default();
        let m = prepare_fast(&Default::default(), f, 0, &TEST_CFG, &mut s)?;
        Some((m, s.plan))
    }

    fn base(name: &str) -> Func {
        let mut f = Func::new(name.into(), 0);
        f.set_baseline(true);
        f
    }

    /// A leaf that returns its parameter: what each rejection case changes.
    fn leaf() -> (Func, VReg) {
        let mut f = base("leaf");
        let p = f.vreg(Cls::I);
        f.params.push(p.into());
        f.push_ret(Cls::I);
        (f, p)
    }

    #[test]
    fn fast_emit_single_block_back_edge_keeps_entry_values() {
        let (mut f, p) = leaf();
        fill(&mut f, vec![Inst::IBinI(IOp::Sub, U64, p, p, 1)], Term::Jump(0));
        let (m, s) = plan(&f).unwrap();
        assert!(!m.entry_once && !m.frameless);
        assert_eq!(s.thread, [0]);
        assert!(matches!(s.homes[p.0 as usize], FastHome::PinnedInt(_) | FastHome::Stack(_)));
    }

    #[test]
    fn fast_emit_reaches_a_cycle_in_reverse_layout_order() {
        let (mut f, p) = leaf();
        fill(&mut f, vec![], Term::Jump(4));
        fill(&mut f, vec![], Term::Branch(p, 2, 4));
        fill(&mut f, vec![], Term::Ret1(p));
        fill(&mut f, vec![], Term::Jump(0));
        fill(&mut f, vec![Inst::Fence(AtomOrd::SeqCst, false)], Term::Jump(1));
        let (_, s) = plan(&f).unwrap();
        assert_eq!(s.reach, [true, true, true, false, true]);
        // a block that only jumps is passed over
        f.blocks.at_mut(4).clear();
        let (_, s) = plan(&f).unwrap();
        assert_eq!(s.reach, [true, true, true, false, false]);
        assert_eq!(s.thread[4], 1);
    }

    #[test]
    fn fast_emit_accepts_only_matching_scalar_c_layouts() {
        let takes = |conv, arg, n| {
            let (mut f, p) = leaf();
            let sig = CSig { conv, args: vec![arg; n], ret: None, n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math: false };
            let sig = f.ops.new_csig(sig);
            let call = f.ops.call(Callee::CFn(1, sig), vec![p; n], []);
            fill(&mut f, vec![call], Term::Ret1(p));
            plan(&f).is_some()
        };
        let narrow = CArg::Scalar(Mem::Int(4, false));
        let word = CArg::Scalar(Mem::Int(8, false));
        let pair = CArg::Agg(CAgg { size: 16, align: 8, fields: vec![(0, Mem::Int(8, false)), (8, Mem::Int(8, false))] });
        assert!(takes(CConv::Darwin64, narrow.clone(), 8));
        assert!(takes(CConv::Darwin64, word.clone(), 9));
        assert!(!takes(CConv::Darwin64, narrow, 9));
        assert!(!takes(CConv::Darwin64, pair, 1));
        assert!(!takes(CConv::Win64, word, 1));
    }

    #[test]
    fn fast_emit_only_exact_barriers_and_target_pause() {
        let takes = |a: AsmBlock, input, arch| {
            let (mut f, x) = leaf();
            let sl = f.slot(8, 8);
            let ptr = f.vreg(Cls::I);
            let asm = f.ops.new_asm(a);
            let call = f.ops.call(Callee::Asm(asm), if input { std::slice::from_ref(&ptr) } else { &[] }, []);
            fill(&mut f, vec![Inst::SlotAddr(ptr, sl), Inst::Store(Mem::Int(8, false), ptr, 0, x), call], Term::Ret1(x));
            let mut s = FastScratch::default();
            let ok = prepare_fast(&Default::default(), &f, 0, &FastArchCfg { tail: arch, ..TEST_CFG }, &mut s).is_some();
            if ok && input { assert!(matches!(s.plan.slots[0], FastSlot::Stack(_))); }
            ok
        };
        use crate::tail::Arch::{X64, Arm64};
        for arch in [X64, Arm64] {
            assert!(takes(AsmBlock::opaque(vec![]), false, arch));
            assert!(takes(AsmBlock::opaque(vec![crate::asm::PReg::int(0)]), true, arch));
            assert!(!takes(AsmBlock::opaque(vec![crate::asm::PReg::int(1)]), true, arch));
            assert!(!takes(AsmBlock::opaque(vec![]), true, arch));
            let mut clobber = AsmBlock::opaque(vec![]);
            clobber.writes = 1;
            assert!(!takes(clobber, false, arch));
            for (target, code) in [(X64, vec![0xf3, 0x90]), (Arm64, 0xd503_203fu32.to_le_bytes().to_vec())] {
                let mut a = AsmBlock { code, ..AsmBlock::opaque(vec![]) };
                assert_eq!(takes(a.clone(), false, arch), arch == target);
                a.opts |= ASM_NORETURN;
                assert!(!takes(a, false, arch));
            }
        }
    }

    pub(crate) fn barrier_bytes(pause: &[u8], compile: &dyn Fn(&Func) -> Compiled) {
        let body = |bytes: Option<&[u8]>| {
            let (mut f, p) = leaf();
            let mut insts = Vec::new();
            if let Some(code) = bytes {
                let id = f.ops.new_asm(AsmBlock { code: code.to_vec(), ..AsmBlock::opaque(vec![]) });
                insts.push(f.ops.call(Callee::Asm(id), [], []));
            }
            fill(&mut f, insts, Term::Ret1(p));
            let mut b = compile(&f);
            assert!(b.relocs.is_empty());
            b.code.truncate(b.text_len as usize);
            b.code
        };
        let plain = body(None);
        assert_eq!(body(Some(&[])), plain);
        let mut code = body(Some(pause));
        let at = code.windows(pause.len()).position(|b| b == pause).unwrap();
        code.drain(at..at + pause.len());
        assert_eq!(code, plain);
    }

    #[test]
    fn fast_emit_eligibility_rejects_simd_cabi_atomic_big_frame() {
        let (ok, p) = leaf();
        let mut ok = ok;
        fill(&mut ok, vec![], Term::Ret1(p));
        assert!(plan(&ok).is_some(), "the plain leaf is taken");
        ok.aux_mut().dbg.push(DbgVar { ctx: 0, local: 0, loc: DbgLoc::Regs(vec![p]), k: vec![] });
        assert!(plan(&ok).is_some(), "a debug variable can use the streaming plan");
        let cases: Vec<(&str, Box<dyn Fn(&mut Func, VReg)>)> = vec![
            ("V128 vreg", Box::new(|f: &mut Func, _| { f.vreg(Cls::V128); })),
            ("V256 vreg", Box::new(|f: &mut Func, _| { f.vreg(Cls::V256); })),
            ("V512 vreg", Box::new(|f: &mut Func, _| { f.vreg(Cls::V512); })),
            ("C ABI", Box::new(|f: &mut Func, _| f.aux_mut().cabi = Some(Box::new(CSig { conv: CConv::Host, args: vec![], ret: None, n_fixed: 0, ret_narrow: None, unwinds: false, math: false })))),
            ("naked", Box::new(|f: &mut Func, _| f.set_naked(true))),
            ("atomic RMW", Box::new(|f: &mut Func, p| { let d = f.vreg(Cls::I); f.blocks.at_mut(0).insert(0, Inst::AtomicRmw(RmwOp::Add, Mem::Int(8, false), AtomOrd::SeqCst, d, p, p), 0); })),
            ("variadic C call", Box::new(|f: &mut Func, _| { let sig = f.ops.new_csig(CSig { conv: CConv::Host, args: vec![], ret: None, n_fixed: 0, ret_narrow: None, unwinds: false, math: false }); f.blocks.at_mut(0).insert(0, f.ops.call(Callee::CFn(1, sig), [], []), 0); })),
            ("asm with clobbers", Box::new(|f: &mut Func, _| { let asm = f.ops.new_asm(AsmBlock { writes: 1, regs: 1, ..AsmBlock::opaque(vec![]) }); f.blocks.at_mut(0).insert(0, f.ops.call(Callee::Asm(asm), [], []), 0); })),
            ("compare-branch terminator", Box::new(|f: &mut Func, p| { let b2 = f.block(); f.blocks[b2 as usize].term = Term::Ret1(p); f.blocks[0].term = Term::BranchCmp(f.ops.new_cmp(Cmp::K(Cond::Eq, false, p, 0)), b2, b2); })),
            ("over-aligned slot", Box::new(|f: &mut Func, _| { let s = f.slot(8, 32); let a = f.vreg(Cls::I); f.blocks.at_mut(0).insert(0, Inst::SlotAddr(a, s), 0); })),
            ("frame outside signed displacement budget", Box::new(|f: &mut Func, _| {
                let s = f.slot(1 << 30, 8);
                let a = f.vreg(Cls::I);
                f.blocks.at_mut(0).insert(0, Inst::SlotAddr(a, s), 0);
                let call = f.ops.call(Callee::Host(Sym::new(0)), [a], []);
                f.blocks.at_mut(0).insert(1, call, 0);
                })),
        ];
        for (what, change) in cases {
            let mut f = ok.clone();
            change(&mut f, p);
            assert!(plan(&f).is_none(), "{what}: falls back to the regular baseline path");
        }
    }

    #[test]
    fn large_frame_slots_use_the_baseline_layout() {
        let (mut f, x) = leaf();
        let mut insts = Vec::new();
        for size in [4096, 64, 256, 512, 96, 32, 16, 64] {
            let sl = f.slot(size, 16);
            let p = f.vreg(Cls::I);
            insts.push(Inst::SlotAddr(p, sl));
            insts.push(f.ops.call(Callee::Host(Sym::new(0)), [p], []));
        }
        fill(&mut f, insts, Term::Ret1(x));
        let (m, s) = plan(&f).unwrap();
        let (at, bytes, _) = crate::frame::slot_layout(&f, 0, true, true);
        assert!(m.frame_bytes as i64 >= bytes);
        let mut tops = s.slots.iter().zip(at).map(|(slot, d)| {
            let FastSlot::Stack(off) = slot else { panic!("escaped slot lost its home") };
            assert!(*off >= 0 && *off % 16 == 0);
            *off as i64 + d
        });
        let top = tops.next().unwrap();
        assert!(top <= m.frame_bytes as i64 && tops.all(|t| t == top));
    }

    #[test]
    fn large_frame_only_checks_the_copies_own_addresses() {
        let (mut f, x) = leaf();
        let slot = f.slot(4096, 16);
        let [p, q, addr] = std::array::from_fn(|_| f.vreg(Cls::I));
        fill(&mut f, vec![
            Inst::SlotAddr(p, slot), Inst::IBinI(IOp::Add, U64, q, p, 8),
            Inst::IBinI(IOp::Add, U64, addr, p, i64::MIN + 4096), Inst::Copy(q, x, 16),
        ], Term::Ret1(addr));
        assert!(plan(&f).is_some());
        *f.blocks.insts_mut(0).last_mut().unwrap() = Inst::Copy(q, p, 16);
        assert!(plan(&f).is_none());
    }

    /// A loop over a 4-byte counter, a 16-byte fat pointer and an 8-byte (u32, u32), all in
    /// slots addressed through SlotAddr (+ 8): (lp, len) = ([u64]); i = 0; while i < len { pair.0
    /// += lp[i] as u32; pair.1 ^= 1; i += 1 }
    pub(crate) fn sroa_loop() -> Func {
        let mut f = base("sroa_loop");
        let (data, n) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([data, n]);
        f.push_ret(Cls::I);
        let (ctr, fat, pair) = (f.slot(4, 4), f.slot(16, 8), f.slot(8, 4));
        let [pc, pf, pf8, pp, pp4, i, len, c, lp, e, x, a0, a1, b1, i2, s0, s1, r] = std::array::from_fn(|_| f.vreg(Cls::I));
        let w4 = Mem::Int(4, false);
        let w8 = Mem::Int(8, false);
        fill(&mut f, vec![
            Inst::SlotAddr(pc, ctr), Inst::SlotAddr(pf, fat), Inst::IBinI(IOp::Add, U64, pf8, pf, 8), Inst::SlotAddr(pp, pair), Inst::IBinI(IOp::Add, U64, pp4, pp, 4),
            Inst::Store(w8, pf, 0, data), Inst::Store(w8, pf8, 0, n), Inst::Store(w4, pc, 0, n), Inst::Store(w4, pp, 0, n), Inst::Store(w4, pp4, 0, n),
            Inst::Iconst(i, 0), Inst::Store(w4, pc, 0, i),
        ], Term::Jump(1));
        fill(&mut f, vec![Inst::Load(Mem::Int(4, false), i, pc, 0), Inst::Load(w8, len, pf8, 0), Inst::ICmp(Cond::Lt, false, c, i, len)], Term::Branch(c, 2, 3));
        fill(&mut f, vec![
            Inst::Load(w8, lp, pf, 0), Inst::IBinI(IOp::Shl, U64, e, i, 3), Inst::IBin(IOp::Add, U64, e, lp, e), Inst::Load(w8, x, e, 0),
            Inst::Load(w4, a0, pp, 0), Inst::IBin(IOp::Add, U32, a0, a0, x), Inst::Store(w4, pp, 0, a0),
            Inst::Load(w4, a1, pp4, 0), Inst::IBinI(IOp::Xor, U32, b1, a1, 1), Inst::Store(w4, pp4, 0, b1),
            Inst::IBinI(IOp::Add, U32, i2, i, 1), Inst::Store(w4, pc, 0, i2),
        ], Term::Jump(1));
        fill(&mut f, vec![Inst::Load(w4, s0, pp, 0), Inst::Load(w4, s1, pp4, 0), Inst::IBin(IOp::Add, U64, r, s0, s1)], Term::Ret1(r));
        f.verify().unwrap();
        f
    }

    #[test]
    fn fast_emit_micro_sroa_scalar_and_pair_promotion() {
        let f = sroa_loop();
        let (m, s) = plan(&f).expect("taken");
        let int = |bytes| Mem::Int(bytes, false);
        assert_eq!(layout(&s, VReg(2)), [(int(4), 0)], "the counter");
        assert_eq!(layout(&s, VReg(3)), [(int(8), 0), (int(8), 8)], "the fat pointer");
        assert_eq!(layout(&s, VReg(5)), [(int(4), 0), (int(4), 4)], "the pair");
        assert_eq!(m.n_cells, 5);
        let nv = f.vregs.len();
        // the counter and the pair change in the loop; the fat pointer is the parameters
        for c in [nv, nv + 3, nv + 4] {
            assert!(matches!(s.homes[c], FastHome::PinnedInt(_)), "cell {c} wins a register: {:?}", s.homes[c]);
        }
        for (c, p) in f.params.iter().enumerate().map(|(k, p)| (nv + 1 + k, *p)) {
            assert_eq!(s.root(VReg(c as u32)), p.vreg, "a cell stored once is its value");
            assert_eq!(s.homes[p.vreg.0 as usize], FastHome::PinnedInt(p.vreg.0 as u8), "a leaf's parameter stays where it arrives");
        }
        assert_eq!(m.frame_bytes, 0, "a body without calls saves nothing for eight values");
        // the slots' addresses (SlotAddr and the + 8 / + 4 copies) are never built
        for v in 2..7 {
            assert_eq!(s.homes[v], FastHome::Dead, "v{v}: a promoted slot's address");
        }
    }

    fn layout(s: &FastPlanScratch, a: VReg) -> Vec<(Mem, i32)> {
        s.fields(a).into_iter().flatten().flatten().map(|(_, m, off)| (m, off)).collect()
    }

    /// One slot accessed as `kind` (store then load), its address possibly also used otherwise.
    fn one_slot(store: Mem, load: Mem, extra: impl Fn(&mut Func, VReg, &mut Vec<Inst>)) -> (FastSlot, Vec<(Mem, i32)>) {
        let mut f = base("one_slot");
        let p = f.vreg(if mem_cls_bytes(store).0 == Cls::I { Cls::I } else { mem_cls_bytes(store).0 });
        f.params.push(p.into());
        let sl = f.slot(8, 8);
        let (a, d) = (f.vreg(Cls::I), f.vreg(mem_cls_bytes(load).0));
        f.push_ret(mem_cls_bytes(load).0);
        let mut insts = vec![Inst::SlotAddr(a, sl), Inst::Store(store, a, 0, p)];
        extra(&mut f, a, &mut insts);
        insts.push(Inst::Load(load, d, a, 0));
        fill(&mut f, insts, Term::Ret1(d));
        let (_, s) = plan(&f).expect("taken");
        (s.slots[0], layout(&s, a))
    }

    #[test]
    fn copied_slots_agree_on_their_fields() {
        // t = *p; u = t; tag of u; *p = u, the tag narrower than its word, the values floats or not
        for (tag, value) in [(Mem::Int(1, false), Mem::F64), (Mem::Int(4, true), Mem::Int(8, false))] {
            let mut f = base("tagged");
            let p = f.vreg(Cls::I);
            f.params.push(p.into());
            f.set_rets([Cls::I, mem_cls_bytes(value).0]);
            let (t, u) = (f.slot(16, 8), f.slot(16, 8));
            let [a, b, d] = std::array::from_fn(|_| f.vreg(Cls::I));
            let x = f.vreg(mem_cls_bytes(value).0);
            let mut insts = vec![
                Inst::SlotAddr(a, t), Inst::SlotAddr(b, u), Inst::Copy(a, p, 16), Inst::Copy(b, a, 16),
                Inst::Load(tag, d, b, 0), Inst::Load(value, x, b, 8), Inst::Copy(p, b, 16),
            ];
            fill(&mut f, insts.clone(), Term::Ret2([d, x]));
            let (m, s) = plan(&f).expect("taken");
            for p in [a, b] {
                assert_eq!(layout(&s, p), [(Mem::Int(8, false), 0), (value, 8)]);
            }
            assert_eq!(m.frame_bytes, 0);
            // t read as two words, u as a word and a float: one of them stays in the frame
            let y = f.vreg(Cls::I);
            insts.insert(3, Inst::Load(Mem::Int(8, false), y, a, 8));
            f.blocks.at_mut(0).set_insts(insts, 0);
            let (m, _) = plan(&f).expect("taken");
            assert_eq!(m.frame_bytes, if value == Mem::F64 { 16 } else { 0 });
        }
    }

    #[test]
    fn fast_emit_micro_sroa_rejects_escape_punning_and_multidef_ptr() {
        let w = Mem::Int(8, false);
        let stays = |what: &str, (d, fields): (FastSlot, Vec<(Mem, i32)>)| assert!(fields.is_empty() && matches!(d, FastSlot::Stack(o) if o >= 0), "{what}: stays in the frame ({d:?})");
        stays("address passed to a call", one_slot(w, w, |f, a, v| v.push(f.ops.call(Callee::Host(Sym::new(0)), [a], []))));
        stays("address stored as a value", one_slot(w, w, |f, a, v| {
            let q = f.vreg(Cls::I);
            v.push(Inst::Addr(q, Sym::new(1)));
            v.push(Inst::Store(w, q, 0, a));
        }));
        let copied = |store: Mem, load: Mem, n: u32| one_slot(store, load, |f, a, v| {
            let q = f.vreg(Cls::I);
            v.push(Inst::Addr(q, Sym::new(1)));
            v.push(Inst::Copy(q, a, n));
        });
        assert_eq!(copied(w, w, 8).1, [(w, 0)], "a copy of the whole slot moves its value");
        stays("a copy of a part", copied(w, w, 4));
        let half = Mem::Int(4, false);
        assert_eq!(copied(half, half, 8).1, [(half, 0), (half, 4)], "the copy moves the other half too");
        stays("a stored byte leaves the rest of its word", copied(Mem::Int(1, false), Mem::Int(1, false), 8));
        stays("float / int punning", one_slot(Mem::Int(4, false), Mem::F32, |_, _, _| {}));
        // a pointer defined in two blocks (a join of two SlotAddrs)
        let mut f = base("join");
        let c = f.vreg(Cls::I);
        f.params.push(c.into());
        f.push_ret(Cls::I);
        let (s0, s1) = (f.slot(8, 8), f.slot(8, 8));
        let (p, d) = (f.vreg(Cls::I), f.vreg(Cls::I));
        fill(&mut f, vec![Inst::SlotAddr(p, s0)], Term::Branch(c, 1, 2));
        fill(&mut f, vec![Inst::SlotAddr(p, s1)], Term::Jump(2));
        fill(&mut f, vec![Inst::Store(w, p, 0, c), Inst::Load(w, d, p, 0)], Term::Ret1(d));
        let (_, s) = plan(&f).expect("taken");
        for k in 0..2 {
            stays("a multi-def pointer's slots", (s.slots[k], layout(&s, p)));
        }
        assert!(matches!(s.homes[p.0 as usize], FastHome::Stack(_) | FastHome::PinnedInt(_)), "the joined pointer is an ordinary value");
    }

    #[test]
    fn fast_emit_micro_sroa_rejects_partial_width_mismatch() {
        let d = one_slot(Mem::Int(1, true), Mem::Int(8, false), |_, _, _| {});
        assert!(matches!(d.0, FastSlot::Stack(o) if o >= 0), "a byte stored, a word loaded: {d:?}");
        let d = one_slot(Mem::Int(1, true), Mem::Int(1, false), |_, _, _| {});
        assert_eq!(d.1, [(Mem::Int(1, false), 0)], "one byte both ways");
    }

    #[test]
    fn fast_emit_self_loop_upward_exposed_gets_canonical_home() {
        // b1 (a self-loop): t = acc + 1; acc = t * 3; w = y + acc (y read before its one
        // definition below: carried around the loop); y = [p]; u = w ^ 5 (defined before its use:
        // trip-local); [p + 8] = u; z += 1 (its one definition reads it: carried); n -= 1
        let mut f = base("self_loop");
        let (n, p) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([n, p]);
        f.push_ret(Cls::I);
        let [acc, t, w, y, u, c, z] = std::array::from_fn(|_| f.vreg(Cls::I));
        let m8 = Mem::Int(8, false);
        fill(&mut f, vec![Inst::Iconst(acc, 0)], Term::Jump(1));
        fill(&mut f, vec![
            Inst::IBinI(IOp::Add, U64, t, acc, 1), Inst::IBinI(IOp::Mul, U64, acc, t, 3), Inst::IBin(IOp::Add, U64, w, y, acc),
            Inst::Load(m8, y, p, 0), Inst::IBinI(IOp::Xor, U64, u, w, 5), Inst::Store(m8, p, 8, u),
            Inst::IBinI(IOp::Add, U64, z, z, 1), Inst::Store(m8, p, 16, z), Inst::IBinI(IOp::Sub, U64, n, n, 1), Inst::ICmpI(Cond::Ne, false, c, n, 0),
        ], Term::Branch(c, 1, 2));
        fill(&mut f, vec![], Term::Ret1(acc));
        f.verify().unwrap();
        let (_, s) = plan(&f).expect("taken");
        assert!(s.is_loop_block[1] & 3 == 3, "block 1 is a self-loop");
        let canonical = |v: VReg| matches!(s.homes[v.0 as usize], FastHome::PinnedInt(_) | FastHome::Stack(_));
        assert!(canonical(y), "y (upward-exposed, one definition): {:?}", s.homes[y.0 as usize]);
        assert!(canonical(z), "z (read by its one definition, z = z + 1): {:?}", s.homes[z.0 as usize]);
        assert!(canonical(acc), "acc: {:?}", s.homes[acc.0 as usize]);
        assert!(canonical(n), "n (redefined in the loop): {:?}", s.homes[n.0 as usize]);
        for v in [t, w, u, c] {
            assert_eq!(s.homes[v.0 as usize], FastHome::Local, "v{}: defined before its use each trip", v.0);
        }
    }

    #[test]
    fn fast_emit_high_pressure_local_spill_bound() {
        // 30 loads all live at once, then summed: more than the 14-register pool
        let mut f = base("pressure");
        let p = f.vreg(Cls::I);
        f.params.push(p.into());
        f.push_ret(Cls::I);
        let vals: Vec<VReg> = (0..30).map(|_| f.vreg(Cls::I)).collect();
        let mut insts: Vec<Inst> = vals.iter().enumerate().map(|(k, &v)| Inst::Load(Mem::Int(8, false), v, p, 8 * k as i32)).collect();
        let mut sum = vals[0];
        for &v in &vals[1..] {
            let n = f.vreg(Cls::I);
            insts.push(Inst::IBin(IOp::Add, U64, n, sum, v));
            sum = n;
        }
        fill(&mut f, insts, Term::Ret1(sum));
        let (m, s) = plan(&f).expect("taken");
        assert!(s.max_local_spills >= 30, "every block-local value of the block has a spill word: {}", s.max_local_spills);
        assert!(m.frame_bytes >= 8 * 30);
        assert!(vals.iter().all(|v| s.homes[v.0 as usize] == FastHome::Local));
    }

    // Copy a point through two slots and double each coordinate once per iteration. A call
    // either precedes the back edge or occurs only after the result has been stored.
    fn point_loop(bytes: u32, across: bool) -> Func {
        let mut f = base("point_loop");
        let [src, dst, fun, n, a, b, result] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([src, dst, fun, n]);
        f.push_ret(Cls::I);
        let (t, u) = (f.slot(bytes, 8), f.slot(bytes, 8));
        let z = f.vreg(Cls::F64);
        fill(&mut f, vec![
            Inst::SlotAddr(a, t), Inst::SlotAddr(b, u), Inst::Copy(a, src, bytes),
            Inst::Copy(b, a, bytes), Inst::Fconst(z, 0, true),
        ], Term::Jump(1));
        let mut body = Vec::new();
        for off in (0..bytes as i32).step_by(8) {
            let x = f.vreg(Cls::F64);
            body.push(Inst::Load(Mem::F64, x, b, off));
            body.push(Inst::FBin(FOp::Add, true, x, x, x));
            body.push(Inst::Store(Mem::F64, b, off, x));
        }
        body.push(Inst::IBinI(IOp::Sub, U64, n, n, 1));
        fill(&mut f, body, Term::Branch(n, 2, 3));
        let call = f.ops.call(Callee::Indirect(fun), [z; 8], []);
        let mut latch = vec![];
        let mut exit = vec![Inst::Copy(dst, b, bytes)];
        if across { latch.push(call); } else { exit.push(call); }
        fill(&mut f, latch, Term::Jump(1));
        exit.push(Inst::Iconst(result, 37));
        fill(&mut f, exit, Term::Ret1(result));
        f.verify().unwrap();
        f
    }

    fn point_branch(bytes: u32, across: bool) -> Func {
        let mut f = point_loop(bytes, across);
        f.blocks[2].term = Term::Jump(3);
        f.verify().unwrap();
        f
    }

    fn choose_endpoint(c: Cond, swapped: bool) -> Func {
        let mut f = base("choose_endpoint");
        let [a, b, d] = std::array::from_fn(|_| f.vreg(Cls::F64));
        let test = f.vreg(Cls::I);
        f.set_params([a, b]);
        f.push_ret(Cls::F64);
        fill(&mut f, vec![Inst::FCmp(c, true, test, a, b)], Term::Branch(test, 2, 1));
        fill(&mut f, vec![Inst::Mov(d, if swapped { a } else { b })], Term::Jump(3));
        fill(&mut f, vec![Inst::Mov(d, if swapped { b } else { a })], Term::Jump(3));
        fill(&mut f, vec![], Term::Ret1(d));
        f.verify().unwrap();
        f
    }

    #[test]
    fn fast_emit_fp_select_only_strict_comparisons() {
        for cc in [Cond::Lt, Cond::Gt, Cond::Le, Cond::Ge, Cond::Eq, Cond::Ne] {
            let (_, s) = plan(&choose_endpoint(cc, true)).unwrap();
            let fold = matches!(cc, Cond::Lt | Cond::Gt);
            assert_eq!(s.reach, [true, !fold, !fold, true]);
            assert_eq!(s.preds[3], if fold { 1 } else { 2 });
        }
    }

    #[test]
    fn fast_emit_fp_diamond_respects_the_compare_spill_budget() {
        let mut f = choose_endpoint(Cond::Lt, false);
        let [x, y, dead] = std::array::from_fn(|_| f.vreg(Cls::F64));
        f.params.push(x.into());
        f.params.push(y.into());
        f.blocks.at_mut(0).insert(1, Inst::FBin(FOp::Mul, true, dead, x, y), 0);
        f.verify().unwrap();
        let cfg = FastArchCfg {
            caller_flt: &[2, 3, 0, 1], flt_arg_regs: 4, pinned_flt: &[], pin_regs: [5, 2], ..TEST_CFG
        };
        let mut scratch = FastScratch::default();
        prepare_fast(&Default::default(), &f, 0, &cfg, &mut scratch).unwrap();
        let s = &scratch.plan;
        // The dead multiply keeps x and y live at the compare. A select
        // emitted there would need a fifth register for the two arms' result.
        assert!(s.emits_nothing(&f.blocks.insts(0)[1]));
        assert_eq!(s.homes[x.0 as usize], FastHome::Local);
        assert_eq!(s.homes[y.0 as usize], FastHome::Local);
        assert!(matches!(s.homes[2], FastHome::Stack(_)));
        assert_eq!(s.max_local_spills, 0);
        assert!(s.reach[1] && s.reach[2]);
    }

    #[test]
    fn fast_emit_fp_cells_across_branch_and_call() {
        for bytes in [16, 24] {
            for across in [false, true] {
                let f = point_branch(bytes, across);
                let (m, s) = plan(&f).unwrap();
                assert_eq!(m.n_cells, 2 * (bytes / 8));
                assert_eq!(s.slots[0], s.slots[1], "the transfer joins disjoint lifetimes");
                for (v, mem, _) in s.fields(VReg(5)).unwrap().into_iter().flatten() {
                    assert_eq!(mem, Mem::F64);
                    assert_eq!(s.life[v.0 as usize].crosses_call, across);
                    let FastHome::PinnedFlt(r) = s.homes[v.0 as usize] else { panic!("expected a pinned coordinate") };
                    assert_eq!(TEST_CFG.caller_flt.contains(&r), !across);
                }
            }
        }
    }

    #[test]
    fn fast_emit_fp_copies_with_overlapping_lifetimes_keep_distinct_cells() {
        for before in [false, true] {
            let mut f = point_branch(24, false);
            if before {
                f.blocks.at_mut(0).insert(2, Inst::Copy(VReg(5), VReg(0), 24), 0);
            } else {
                f.blocks.at_mut(3).insert(0, Inst::Copy(VReg(1), VReg(4), 24), 0);
            }
            f.verify().unwrap();
            let (_, s) = plan(&f).unwrap();
            assert_ne!(s.slots[0], s.slots[1]);
        }
    }

    #[test]
    fn fast_emit_fp_invoke_preserves_the_old_value_for_cleanup() {
        let mut f = base("fp_cleanup");
        let dst = f.vreg(Cls::I);
        let x = f.vreg(Cls::F64);
        f.set_params([dst, x]);
        f.push_ret(Cls::F64);
        let call = f.ops.call(Callee::Fn(7), [], [x]);
        fill(&mut f, vec![call], Term::Invoke(1, 2));
        fill(&mut f, vec![], Term::Ret1(x));
        fill(&mut f, vec![Inst::Store(Mem::F64, dst, 0, x)], Term::Resume);
        f.verify().unwrap();
        let mut scratch = FastScratch::default();
        let cfg = FastArchCfg { pinned_flt: &[], ..TEST_CFG };
        prepare_fast(&Default::default(), &f, 0, &cfg, &mut scratch).unwrap();
        let s = &scratch.plan;
        assert!(s.life[x.0 as usize].crosses_call);
        assert!(matches!(s.homes[x.0 as usize], FastHome::Stack(_)));
        assert!(s.carries(0, 1));
        assert!(!s.carries(0, 2));
        // Even a clean result register on the normal edge is invalid on unwind.
        let mut cache = scratch.cache.start::<32>(f.vregs.len(), f.blocks.len());
        cache.begin_block(0, s);
        cache.claim(true, 0, x.0, false);
        cache.end_block(0, f.blocks[0].term.succs(&f.ops), s.block_start[0] + 1, s);
        cache.begin_block(1, s);
        assert_eq!(cache.reg_of(x.0), Some(0));
        cache.begin_block(2, s);
        assert_eq!(cache.reg_of(x.0), None);
    }

    #[test]
    fn fast_emit_loop_pins_only_values_dead_at_calls() {
        for bytes in [16, 24, 32, 40, 48] {
            for across in [false, true] {
                let f = point_loop(bytes, across);
                let (m, s) = plan(&f).unwrap();
                assert_eq!(m.n_cells, 2 * (bytes / 8));
                assert_ne!(s.slots[0], s.slots[1], "the loop can revisit earlier accesses");
                for p in [VReg(4), VReg(5)] {
                    let fields = layout(&s, p);
                    assert_eq!(fields.len(), bytes as usize / 8);
                    for (i, field) in fields.into_iter().enumerate() {
                        assert_eq!(field, (Mem::F64, 8 * i as i32));
                    }
                }
                for (v, ..) in s.fields(VReg(5)).unwrap().into_iter().flatten() {
                    let FastHome::PinnedFlt(r) = s.homes[v.0 as usize] else { panic!("expected a pinned coordinate") };
                    assert_eq!(TEST_CFG.caller_flt.contains(&r), !across);
                    assert_eq!(s.life[v.0 as usize].crosses_call, across);
                }
                let FastHome::PinnedInt(r) = s.homes[3] else { panic!("expected a pinned counter") };
                assert_eq!(TEST_CFG.caller_int.contains(&r), !across);
            }
        }
    }

    #[cfg(any(target_arch = "aarch64", all(target_arch = "x86_64", not(windows))))]
    pub(crate) fn point_copies(compile: impl Fn(&Func) -> [Compiled; 2]) {
        extern "C" fn receive(_: f64, _: f64, _: f64, _: f64, _: f64, _: f64, _: f64, _: f64) {}
        for (cc, swapped) in [(Cond::Gt, true), (Cond::Lt, false)] {
            for body in compile(&choose_endpoint(cc, swapped)) {
                let code = crate::exec::Code::new(&body.code).unwrap();
                // SAFETY: two scalar double arguments and one scalar double result.
                let run: extern "C" fn(f64, f64) -> f64 = unsafe { std::mem::transmute(code.ptr()) };
                for (a, b) in [(0.0, -0.0), (1.0, -4.0), (f64::NAN, 1.0), (1.0, f64::NAN)] {
                    let cmp = if cc == Cond::Lt { a < b } else { a > b };
                    assert_eq!(run(a, b).to_bits(), (if cmp != swapped { a } else { b }).to_bits());
                }
            }
        }
        for (bytes, repeat) in [(16, false), (24, false), (16, true), (24, true), (32, true), (40, true), (48, true)] {
            for across in [false, true] {
                let f = if repeat { point_loop(bytes, across) } else { point_branch(bytes, across) };
                for b in compile(&f) {
                    let code = crate::exec::Code::new(&b.code).unwrap();
                    // SAFETY: the two arrays hold all coordinates and receive takes eight doubles.
                    let run: extern "C" fn(*const f64, *mut f64, *const (), u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                    let input = [1.5, -2.0, 0.125, 1024.0, -0.5, 11.25];
                    let mut out = [3.0; 6];
                    assert_eq!(run(input.as_ptr(), out.as_mut_ptr(), receive as *const (), 3), 37);
                    let n = bytes as usize / 8;
                    let factor = if repeat { 8.0 } else { 2.0 };
                    assert_eq!(out[..n], input.map(|v| v * factor)[..n]);
                    assert!(out[n..].iter().all(|&v| v == 3.0));
                }
            }
        }
        for b in compile(&leaf_coordinates().0) {
            let code = crate::exec::Code::new(&b.code).unwrap();
            // SAFETY: the loop accepts a trip count and eight scalar floating-point inputs.
            let run: extern "C" fn(u64, f64, f64, f64, f64, f64, f64, f64, f64) -> f64 = unsafe { std::mem::transmute(code.ptr()) };
            assert_eq!(run(3, 1., 2., 3., 4., 5., 6., 7., 8.), 528.);
        }
    }

    fn leaf_coordinates() -> (Func, [VReg; 6]) {
        let mut f = base("leaf_coordinates");
        let n = f.vreg(Cls::I);
        let args: [_; 8] = std::array::from_fn(|_| f.vreg(Cls::F64));
        f.set_params([n]);
        for v in args { f.params.push(v.into()); }
        f.push_ret(Cls::F64);
        let coords: [_; 6] = std::array::from_fn(|_| f.vreg(Cls::F64));
        let entry = coords.iter().enumerate().map(|(i, &v)| Inst::FBin(FOp::Add, true, v, args[i], args[6 + i % 2])).collect();
        fill(&mut f, entry, Term::Jump(1));
        let mut body: Vec<_> = coords.iter().map(|&v| Inst::FBin(FOp::Add, true, v, v, v)).collect();
        body.push(Inst::IBinI(IOp::Sub, U64, n, n, 1));
        fill(&mut f, body, Term::Branch(n, 1, 2));
        let exit = coords[1..].iter().map(|&v| Inst::FBin(FOp::Add, true, coords[0], coords[0], v)).collect();
        fill(&mut f, exit, Term::Ret1(coords[0]));
        f.verify().unwrap();
        (f, coords)
    }

    #[test]
    fn fast_emit_leaf_loop_uses_fp_registers_beyond_its_arguments() {
        let (f, coords) = leaf_coordinates();
        let (_, s) = plan(&f).unwrap();
        for v in coords {
            let FastHome::PinnedFlt(r) = s.homes[v.0 as usize] else { panic!("expected a pinned coordinate") };
            assert!(TEST_CFG.caller_flt.contains(&r) && r >= TEST_CFG.flt_arg_regs);
        }
    }

    // The packed RIR tests already install the loader allocator in this test binary.
    mod test_alloc {
        use relax_base::memstat::set_tracker;
        pub(super) fn measured(f: impl FnOnce()) -> usize {
            thread_local! { static COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
            struct Tracked;
            impl Drop for Tracked {
                fn drop(&mut self) { set_tracker(None); }
            }
            let _guard = Tracked;
            set_tracker(Some((|_, _| _ = COUNT.try_with(|c| c.set(c.get() + 1)), |_| {})));
            let before = COUNT.get();
            f();
            COUNT.get() - before
        }
    }

    #[test]
    fn fast_emit_six_field_plans_reuse_scratch() {
        let mut scratch = FastScratch::default();
        let options = Default::default();
        let bodies = [(point_loop(48, true), 12), (point_loop(48, false), 12), (point_branch(16, true), 4), (point_branch(24, false), 6)];
        let mut prepare = || for (f, expected) in &bodies {
            let m = prepare_fast(&options, f, 0, &TEST_CFG, &mut scratch).unwrap();
            assert_eq!(m.n_cells, *expected);
            scratch.cache.start::<32>((m.n_vregs + m.n_cells) as usize, f.blocks.len());
        };
        assert!(test_alloc::measured(&mut prepare) > 0, "count initial scratch allocation");
        assert_eq!(test_alloc::measured(prepare), 0);
    }

    #[test]
    fn fast_emit_sparse_fields_and_overlapping_reads() {
        let (mut f, p) = leaf();
        let slot = f.slot(32, 8);
        let [a, x, y] = std::array::from_fn(|_| f.vreg(Cls::I));
        let word = Mem::Int(8, false);
        fill(&mut f, vec![Inst::SlotAddr(a, slot), Inst::Store(word, a, 24, p), Inst::Load(word, x, a, 24)], Term::Ret1(x));
        let (m, s) = plan(&f).unwrap();
        assert_eq!(m.n_cells, 1);
        assert_eq!(s.cell_of(a, 24), Some(f.vregs.len() as u32));
        assert_eq!(layout(&s, a), [(word, 24)]);

        // A whole copy cannot narrow an eight-byte read to make room for a second read.
        let small = f.slot(8, 8);
        f.blocks.at_mut(0).set_insts(vec![
            Inst::SlotAddr(a, small), Inst::Copy(a, p, 8), Inst::Load(word, x, a, 0),
            Inst::Load(Mem::Int(4, false), y, a, 4),
        ], 0);
        let (_, s) = plan(&f).unwrap();
        assert!(matches!(s.slots[1], FastSlot::Stack(_)));
    }

    #[test]
    fn fast_emit_micro_sroa_rejects_partial_and_overlapping_point_accesses() {
        let (_, large) = plan(&point_loop(56, false)).unwrap();
        assert!(large.slots.iter().all(|s| matches!(s, FastSlot::Stack(_))));
        for bytes in [32, 48] {
            for kind in 0..5 {
                let mut f = point_loop(bytes, false);
                let p = VReg(5);
                let i = match kind {
                    0 => Inst::Copy(VReg(1), p, 24),
                    1 => Inst::Store(Mem::Int(4, false), p, 4, VReg(3)),
                    2 => Inst::Store(Mem::Int(4, false), p, bytes as i32 - 8, VReg(3)),
                    3 => Inst::Store(Mem::Int(4, false), p, bytes as i32 - 4, VReg(3)),
                    _ => f.ops.call(Callee::Indirect(VReg(2)), [p], []),
                };
                f.blocks.at_mut(3).insert(0, i, 0);
                let (_, s) = plan(&f).unwrap();
                assert!(s.fields(p).is_none());
                assert!(matches!(s.slots[1], FastSlot::Stack(_)));
            }
        }
    }

    #[test]
    fn fast_emit_loop_boost_pins_hot_cells_over_cold_entry_vregs() {
        // 30 values defined in the entry and read once each in the exit (cross-block, cold);
        // 4 values carried around a loop (read and written each trip)
        let mut f = base("loop_boost");
        let n = f.vreg(Cls::I);
        f.params.push(n.into());
        f.push_ret(Cls::I);
        let cold: Vec<VReg> = (0..30).map(|_| f.vreg(Cls::I)).collect();
        let hot: Vec<VReg> = (0..4).map(|_| f.vreg(Cls::I)).collect();
        let c = f.vreg(Cls::I);
        let mut entry: Vec<Inst> = cold.iter().enumerate().map(|(k, &v)| Inst::Load(Mem::Int(8, false), v, n, 8 * k as i32)).collect();
        entry.extend(hot.iter().map(|&v| Inst::Mov(v, n)));
        fill(&mut f, entry, Term::Jump(1));
        let mut body: Vec<Inst> = hot.iter().map(|&v| Inst::IBinI(IOp::Add, U64, v, v, 1)).collect();
        body.push(Inst::IBinI(IOp::Sub, U64, n, n, 1));
        body.push(Inst::ICmpI(Cond::Ne, false, c, n, 0));
        fill(&mut f, body, Term::Branch(c, 1, 2));
        let mut sum = hot[0];
        let mut exit = Vec::new();
        for &v in cold.iter().chain(&hot[1..]) {
            let t = f.vreg(Cls::I);
            exit.push(Inst::IBin(IOp::Add, U64, t, sum, v));
            sum = t;
        }
        fill(&mut f, exit, Term::Ret1(sum));
        f.verify().unwrap();
        let (_, s) = plan(&f).expect("taken");
        for v in &hot {
            assert!(matches!(s.homes[v.0 as usize], FastHome::PinnedInt(_)), "hot v{}: {:?}", v.0, s.homes[v.0 as usize]);
        }
        assert!(cold.iter().filter(|v| matches!(s.homes[v.0 as usize], FastHome::Stack(_))).count() >= 10, "most cold values stay in the frame");
    }
}

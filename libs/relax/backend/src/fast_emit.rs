//! Tier-1.5 baseline emission (W2.1): a baseline body (`Func::baseline`) the streaming emitters
//! take whole is planned here in linear passes -- no RIR clone, no register allocator, no slot
//! colouring -- and emitted by the host's streaming emitter (`arm64::fast_emit`,
//! `x64::fast_emit`). Anything this plan does not take returns `None` and the function goes to
//! the regular baseline path unchanged.
//!
//! The plan (`prepare_fast`):
//! - Phase 1, one scan of every instruction: eligibility, per-vreg block / use / def facts, call
//!   epochs (a value live across a call), loops (back edges: a successor at or before its block),
//!   pure single-def values rebuilt at each use (constants, symbol and frame addresses), and the
//!   static frame-slot provenance of single-def pointers.
//! - Phase 2, Micro-SROA without touching the RIR: a slot of at most 16 bytes whose address only
//!   ever serves as the base of scalar loads and stores (directly or through single-def `+ k`
//!   copies), at one or two uniform fields, becomes one or two synthetic values ("cells") that
//!   compete for registers like any other value; its address code emits nothing.
//! - Phase 3: canonical homes. A value used in one block only, defined once there before its
//!   uses and never live across a call, is block-local: it lives in the emitter's per-block cache
//!   of caller-saved registers. Every other value (and every cell) gets a canonical home: one of
//!   the top-K scored values a callee-saved register, the rest an 8-byte frame word. Then the
//!   frame layout.
//!
//! The per-block register cache (`RegCache`) is shared bookkeeping; the emitters emit its loads,
//! spills and flushes. `RELAX_OPT=-fastbase`: never taken.
//!
//! Its per-function tables live in a per-thread memo (`FAST_PLAN_SCRATCH`, retired by a settle
//! rebuild), kept between functions through `regalloc::scratch_ready` / `scratch_keep`.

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
    pub int_arg_regs: u8,
    pub flt_arg_regs: u8,
    /// `Inst::Coverage` is emitted inline
    pub supports_coverage: bool,
    /// `BitOp::Rev` has an instruction
    pub supports_ibit_rev: bool,
    /// the other bit operations have instructions
    pub supports_ibit_native: bool,
}

pub(crate) const MAX_FAST_INSTS: usize = 32_768;
pub(crate) const MAX_FAST_VREGS: usize = 65_535;
pub(crate) const MAX_FAST_SLOTS: usize = 8_192;
/// Matches frame::BASELINE_SLOT_SHARE_MIN_BYTES so giant-frame functions keep slot coloring.
pub(crate) const MAX_NON_SROA_SLOT_BYTES: u32 = 4096;
/// The frame words every value without a register takes (canonical homes and block-local
/// spills, never shared): past this the regular path, whose allocator shares them, keeps deep
/// recursion's frames small.
pub(crate) const MAX_FAST_HOME_BYTES: u32 = 8192;

pub(crate) const UNSEEN_BLK: u32 = u32::MAX;
pub(crate) const CROSS_BLK: u32 = u32::MAX - 1;
pub(crate) const NO_HOME: i32 = i32::MIN;
pub(crate) const NO_SLOT: u32 = u32::MAX;
/// no position (a value never used / never defined)
pub(crate) const NO_POS: u32 = u32::MAX;
/// a free register in `RegCache`
pub(crate) const FREE: u32 = u32::MAX;

/// Canonical home of a value (a vreg or a Micro-SROA cell).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FastHome {
    /// Block-local, never live across a call: the per-block cache only (spilled to the block
    /// spill area under pressure).
    Local,
    /// A callee-saved GP register for the whole function (blocks, loops, calls and unwinds).
    PinnedInt(u8),
    /// A callee-saved FP register for the whole function (its low 64 bits).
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
    /// In the frame at `[sp + off]` (or never addressed: off 0, no bytes).
    Stack(i32),
    /// 1..=8 byte non-escaping uniform-access scalar slot promoted to the value `cell`.
    Scalar { cell: u32, cls: Cls, bytes: u8 },
    /// <=16 byte non-escaping 2-field slot (fields at `0` and `split_off` in `{4, 8}`).
    Pair { split_off: u8, cell0: u32, cls0: Cls, bytes0: u8, cell1: u32, cls1: Cls, bytes1: u8 },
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
const SS_HAS0: u8 = 4;
const SS_HAS1: u8 = 8;

/// The compact per-slot state of the Micro-SROA scan.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct SlotScan {
    pub flags: u8,
    pub split: u8,
    /// field classes: 0 I, 1 F32, 2 F64
    pub cls0: u8,
    pub bytes0: u8,
    pub cls1: u8,
    pub bytes1: u8,
    /// weighted accesses per field (cell scores)
    pub w0: u32,
    pub w1: u32,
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
}

/// What a cache allocation displaced: the register's value goes to its frame word first.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Evict {
    pub reg: u8,
    pub off: i32,
}

/// The per-block cache of caller-saved registers (shared bookkeeping; the emitters emit what it
/// decides). Reset in O(touched) per block.
#[derive(Default)]
pub(crate) struct RegCache {
    pub val_state: Vec<ValState>,
    /// per vreg: the frame word a block-local value was spilled to (NO_HOME: none yet)
    pub local_spill: Vec<i32>,
    /// values whose state is not `Home`
    pub touched: Vec<u32>,
    pub int_owner: [u32; 32],
    pub flt_owner: [u32; 32],
    pub int_dirty: u32,
    pub flt_dirty: u32,
    pub next_local_spill: u32,
    pub rr_int: usize,
    pub rr_flt: usize,
}

impl RegCache {
    /// Ready for a function of `n_vals` values (`n_vregs` vregs).
    pub fn start(&mut self, n_vals: usize, n_vregs: usize) {
        crate::regalloc::scratch_ready(&mut self.val_state, n_vals);
        self.val_state.resize(n_vals, ValState::Home);
        crate::regalloc::scratch_ready(&mut self.local_spill, n_vregs);
        self.local_spill.resize(n_vregs, NO_HOME);
        crate::regalloc::scratch_ready(&mut self.touched, 16);
        self.int_owner = [FREE; 32];
        self.flt_owner = [FREE; 32];
        self.int_dirty = 0;
        self.flt_dirty = 0;
        self.next_local_spill = 0;
        self.rr_int = 0;
        self.rr_flt = 0;
    }

    /// Back to every value at home (a block start, after a call): O(touched).
    pub fn reset(&mut self) {
        for &v in &self.touched {
            self.val_state[v as usize] = ValState::Home;
        }
        self.touched.clear();
        self.int_owner = [FREE; 32];
        self.flt_owner = [FREE; 32];
        self.int_dirty = 0;
        self.flt_dirty = 0;
    }

    /// A block's start: the block spill area is free again too.
    pub fn begin_block(&mut self) {
        self.reset();
        self.next_local_spill = 0;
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
        // a block-local value past its last use (strictly: one read at `pos` may be an operand
        // still to be fetched)
        for &r in pool {
            if !ok(r) {
                continue;
            }
            let o = self.owner(flt, r);
            if (o as usize) < plan.v_block.len() && plan.homes[o as usize] == FastHome::Local && plan.v_last_pos[o as usize] < pos {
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
        match plan.homes[o as usize] {
            FastHome::Stack(off) if dirty => Some(Evict { reg: r, off }),
            FastHome::Local if plan.v_last_pos[o as usize] >= pos => {
                // a single-def value: once in its spill word it stays valid there
                let off = match self.local_spill[o as usize] {
                    NO_HOME => {
                        let off = local_base + 8 * self.next_local_spill as i32;
                        self.next_local_spill += 1;
                        debug_assert!(self.next_local_spill <= plan.max_local_spills, "fast_emit: block spill area bound");
                        self.local_spill[o as usize] = off;
                        Some(off)
                    }
                    _ => None,
                };
                self.set(o, ValState::Evicted(self.local_spill[o as usize]));
                off.map(|off| Evict { reg: r, off })
            }
            _ => None,
        }
    }

    /// The dirty canonical values' registers (int bank, then float), each with its frame word:
    /// the stores a block end or a call emits; they are clean afterwards.
    pub fn take_dirty(&mut self, plan: &FastPlanScratch, out: &mut Vec<(bool, u8, i32)>) {
        for flt in [false, true] {
            let mut m = if flt { self.flt_dirty } else { self.int_dirty };
            while m != 0 {
                let r = m.trailing_zeros() as u8;
                m &= m - 1;
                let o = self.owner(flt, r);
                if let FastHome::Stack(off) = plan.homes[o as usize] {
                    out.push((flt, r, off));
                }
            }
            if flt { self.flt_dirty = 0 } else { self.int_dirty = 0 }
        }
    }
}

/// The plan's per-function tables, kept per thread (capacity only).
#[derive(Default)]
pub(crate) struct FastPlanScratch {
    // per vreg (len = n_vregs)
    pub v_block: Vec<u32>,
    pub v_def_count: Vec<u16>,
    pub v_uses: Vec<u32>,
    pub v_last_pos: Vec<u32>,
    pub v_first_def: Vec<u32>,
    pub v_first_use: Vec<u32>,
    pub v_call_epoch: Vec<u32>,
    pub v_crosses_call: Vec<u8>,
    pub v_slot_ptr: Vec<SlotPtr>,
    pub v_remat: Vec<FastRemat>,
    /// last block (+ 1) that counted the vreg as one of its occupants
    pub v_mark: Vec<u32>,
    // per block (len = n_blocks)
    /// bit 0: in a loop (between a back edge's target and its source); bit 1: a self-loop
    pub is_loop_block: Vec<u8>,
    pub block_start: Vec<u32>,
    pub blk_local_i: Vec<u32>,
    pub blk_local_f: Vec<u32>,
    /// upper bound of the cache occupants other than block-local values (distinct values
    /// referenced, one per memory access for cells; a fixed-register need counts the pool)
    pub blk_canon_i: Vec<u32>,
    pub blk_canon_f: Vec<u32>,
    pub loop_diff: Vec<i32>,
    // per slot
    pub slot_state: Vec<SlotScan>,
    /// (dst, src, delta) of single-step pointer moves: Mov and 64-bit IBinI Add / Sub
    pub ptr_chain: Vec<(u32, u32, i32)>,
    // outputs (values: vregs 0..n_vregs, then cells)
    pub val_cls: Vec<Cls>,
    pub val_score: Vec<u32>,
    pub homes: Vec<FastHome>,
    pub slots: Vec<FastSlot>,
    pub used_callee_int: Vec<u8>,
    pub used_callee_flt: Vec<u8>,
    pub pinned_int_owner: [u32; 16],
    pub pinned_flt_owner: [u32; 16],
    pub max_local_spills: u32,
    // the emitters' per-function state, kept with the plan's
    pub cache: RegCache,
    pub reach: Vec<bool>,
    pub stack: Vec<u32>,
    /// the dirty cache entries a flush stores: (float, register, frame offset)
    pub flush_buf: Vec<(bool, u8, i32)>,
    /// block-local parameters: where block 0 finds them (value, float, register / sp offset, in a register)
    pub seeds: Vec<(u32, bool, i32, bool)>,
}

relax_session::memo_local! {
    static FAST_PLAN_SCRATCH: std::cell::Cell<FastPlanScratch>;
}

impl FastPlanScratch {
    /// This thread's tables, empty (a nested compile on the thread starts from fresh ones).
    pub fn take() -> FastPlanScratch {
        FAST_PLAN_SCRATCH.try_with(|c| c.take()).unwrap_or_default()
    }

    /// The tables back to this thread (buffers an arena holds or past regalloc::MAX_RETAIN_BYTES
    /// are not kept as they are: regalloc::scratch_keep).
    pub fn give(mut self) {
        use crate::regalloc::scratch_keep as keep;
        keep(&mut self.v_block);
        keep(&mut self.v_def_count);
        keep(&mut self.v_uses);
        keep(&mut self.v_last_pos);
        keep(&mut self.v_first_def);
        keep(&mut self.v_first_use);
        keep(&mut self.v_call_epoch);
        keep(&mut self.v_crosses_call);
        keep(&mut self.v_slot_ptr);
        keep(&mut self.v_remat);
        keep(&mut self.v_mark);
        keep(&mut self.is_loop_block);
        keep(&mut self.block_start);
        keep(&mut self.blk_local_i);
        keep(&mut self.blk_local_f);
        keep(&mut self.blk_canon_i);
        keep(&mut self.blk_canon_f);
        keep(&mut self.loop_diff);
        keep(&mut self.slot_state);
        keep(&mut self.ptr_chain);
        keep(&mut self.val_cls);
        keep(&mut self.val_score);
        keep(&mut self.homes);
        keep(&mut self.slots);
        keep(&mut self.used_callee_int);
        keep(&mut self.used_callee_flt);
        keep(&mut self.cache.val_state);
        keep(&mut self.cache.local_spill);
        keep(&mut self.cache.touched);
        keep(&mut self.reach);
        keep(&mut self.stack);
        keep(&mut self.flush_buf);
        keep(&mut self.seeds);
        let _ = FAST_PLAN_SCRATCH.try_with(|c| c.set(self));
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

    /// The cell a scalar access `[base + off]` (`m` wide) reads or writes, when `base` points
    /// into a promoted slot.
    pub fn cell_of(&self, base: VReg, off: i32) -> Option<u32> {
        let p = self.v_slot_ptr[base.0 as usize];
        if p.slot == NO_SLOT {
            return None;
        }
        let eff = p.off + off;
        match self.slots[p.slot as usize] {
            FastSlot::Scalar { cell, .. } => {
                debug_assert_eq!(eff, 0);
                Some(cell)
            }
            FastSlot::Pair { split_off, cell0, cell1, .. } => Some(if eff == 0 { cell0 } else { debug_assert_eq!(eff, split_off as i32); cell1 }),
            FastSlot::Stack(_) => None,
        }
    }
}

/// The plan's summary of a function (`prepare_fast`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct FastPlanMeta {
    pub n_vregs: u32,
    pub n_cells: u32,
    /// 16-aligned, the callee-saved words included (arm64: sp = fp - frame_bytes)
    pub frame_bytes: i32,
    /// the block spill area, right above the outgoing overflow arguments at [sp + 8k]
    pub local_spill_base: i32,
    /// the frame word of the domain base (any `Inst::Addr` of a `SymClass::Domain` symbol)
    pub dom_slot: Option<i32>,
    pub frameless: bool,
    pub total_insts: u32,
}

#[inline]
fn note_use(s: &mut FastPlanScratch, u: u32, bi: u32, pos: u32, epoch: u32, w: u32) {
    let k = u as usize;
    s.v_uses[k] += 1;
    s.val_score[k] = s.val_score[k].saturating_add(w);
    if s.v_first_use[k] == NO_POS {
        s.v_first_use[k] = pos;
    }
    s.v_last_pos[k] = pos;
    match s.v_block[k] {
        UNSEEN_BLK => s.v_block[k] = bi,
        b if b == bi => {}
        _ => s.v_block[k] = CROSS_BLK,
    }
    if s.v_block[k] == bi && s.v_call_epoch[k] != epoch {
        s.v_crosses_call[k] = 1;
    }
    if s.v_mark[k] != bi + 1 {
        s.v_mark[k] = bi + 1;
        if s.val_cls[k] == Cls::I { s.blk_canon_i[bi as usize] += 1 } else { s.blk_canon_f[bi as usize] += 1 }
    }
}

#[inline]
fn note_def(s: &mut FastPlanScratch, d: u32, bi: u32, pos: u32, epoch: u32, w: u32) {
    let k = d as usize;
    s.v_def_count[k] = s.v_def_count[k].saturating_add(1);
    s.val_score[k] = s.val_score[k].saturating_add(w);
    if s.v_first_def[k] == NO_POS {
        s.v_first_def[k] = pos;
        s.v_call_epoch[k] = epoch;
    }
    match s.v_block[k] {
        UNSEEN_BLK => s.v_block[k] = bi,
        b if b == bi => {}
        _ => s.v_block[k] = CROSS_BLK,
    }
    if s.v_mark[k] != bi + 1 {
        s.v_mark[k] = bi + 1;
        if s.val_cls[k] == Cls::I { s.blk_canon_i[bi as usize] += 1 } else { s.blk_canon_f[bi as usize] += 1 }
    }
}

fn reset_vec<T: Clone>(v: &mut Vec<T>, n: usize, x: T) {
    crate::regalloc::scratch_ready(v, n);
    v.resize(n, x);
}

/// Whether the instruction is one the streaming emitters take (`None`: the function is not).
fn inst_ok(i: &Inst, cfg: &FastArchCfg) -> bool {
    match i {
        Inst::Iconst(..) | Inst::Fconst(..) | Inst::Mov(..) | Inst::INeg(..) | Inst::INot(..) => true,
        Inst::IBin(op, ..) => op.crc32().is_none() && *op != IOp::Bzhi,
        Inst::IBinI(op, ..) => op.crc32().is_none() && !matches!(op, IOp::Bzhi | IOp::Div | IOp::Rem | IOp::MulHi),
        Inst::IBit(op, ..) => cfg.supports_ibit_native && (*op != BitOp::Rev || cfg.supports_ibit_rev),
        Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..) | Inst::FBin(..) | Inst::FUnary(..) | Inst::Conv(..) | Inst::Sel(..) => true,
        Inst::Load(..) | Inst::Store(..) | Inst::SlotAddr(..) | Inst::Addr(..) | Inst::FnAddr(..) | Inst::Copy(..) | Inst::TlsAddr(..) => true,
        Inst::Coverage { .. } => cfg.supports_coverage,
        Inst::Call(c, ..) => matches!(c, Callee::Fn(_) | Callee::Indirect(_) | Callee::Host(_)),
        _ => false,
    }
}

/// The plan of `f` for a streaming emitter, or None (the function goes to the regular path).
/// Eligibility, the pre-scan, Micro-SROA, homes and the frame layout in linear passes; an
/// ineligible construct returns as soon as the scan meets it.
pub(crate) fn prepare_fast(options: &relax_session::Options, f: &Func, sym_class: u64, cfg: &FastArchCfg, s: &mut FastPlanScratch) -> Option<FastPlanMeta> {
    // ---- phase 1: header, classes, loops, the scan
    if f.naked || f.cabi.is_some() || !f.dbg.is_empty() || f.blocks.is_empty() || f.vregs.len() > MAX_FAST_VREGS || f.slots.len() > MAX_FAST_SLOTS || crate::regalloc::check_on(options) {
        return None;
    }
    if f.vregs.iter().any(|c| c.is_vec()) {
        return None;
    }
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    let ns = f.slots.len();
    reset_vec(&mut s.val_cls, nv, Cls::I);
    s.val_cls.copy_from_slice(&f.vregs);
    reset_vec(&mut s.v_block, nv, UNSEEN_BLK);
    reset_vec(&mut s.v_def_count, nv, 0);
    reset_vec(&mut s.v_uses, nv, 0);
    reset_vec(&mut s.v_last_pos, nv, 0);
    reset_vec(&mut s.v_first_def, nv, NO_POS);
    reset_vec(&mut s.v_first_use, nv, NO_POS);
    reset_vec(&mut s.v_call_epoch, nv, NO_POS);
    reset_vec(&mut s.v_crosses_call, nv, 0);
    reset_vec(&mut s.v_slot_ptr, nv, SlotPtr::NONE);
    reset_vec(&mut s.v_remat, nv, FastRemat::No);
    reset_vec(&mut s.v_mark, nv, 0);
    reset_vec(&mut s.val_score, nv, 0);
    reset_vec(&mut s.is_loop_block, nb, 0);
    reset_vec(&mut s.block_start, nb, 0);
    reset_vec(&mut s.blk_canon_i, nb, 0);
    reset_vec(&mut s.blk_canon_f, nb, 0);
    reset_vec(&mut s.loop_diff, nb + 1, 0);
    reset_vec(&mut s.slot_state, ns, SlotScan::default());
    crate::regalloc::scratch_ready(&mut s.ptr_chain, 16);

    // back edges (a successor at or before its block: lowering lays loops out in order): every
    // block from the target to the source is in the loop (prefix sums, O(B))
    let mut entry_target = false;
    for (bi, b) in f.blocks.iter().enumerate() {
        for t in b.term.succs() {
            let t = t as usize;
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
    let mut depth = 0i32;
    let mut has_loops = false;
    for bi in 0..nb {
        depth += s.loop_diff[bi];
        if depth > 0 {
            s.is_loop_block[bi] |= 1;
            has_loops = true;
        }
    }

    // parameters: defined before block 0 (in a loop when anything branches back to the entry)
    let (mut np_i, mut np_f) = (0u32, 0u32);
    for p in &f.params {
        let k = p.0 as usize;
        s.v_def_count[k] = s.v_def_count[k].saturating_add(1);
        s.v_first_def[k] = 0;
        s.v_call_epoch[k] = 0;
        s.v_block[k] = if entry_target { CROSS_BLK } else { 0 };
        if s.val_cls[k] == Cls::I { np_i += 1 } else { np_f += 1 }
    }
    let stack_params = np_i > cfg.int_arg_regs as u32 || np_f > cfg.flt_arg_regs as u32;

    let mut pos = 1u32;
    let mut total = 0usize;
    let mut max_over = 0u32;
    let mut has_calls = false;
    let mut has_domain = false;
    let mut has_tls = false;
    let pool_i = cfg.caller_int.len() as u32;
    for (bi, b) in f.blocks.iter().enumerate() {
        let bu = bi as u32;
        s.block_start[bi] = pos;
        let w = if s.is_loop_block[bi] & 1 != 0 { 8 } else { 1 };
        let mut epoch = 0u32;
        total += b.insts.len();
        if total > MAX_FAST_INSTS {
            return None;
        }
        for i in &b.insts {
            if !inst_ok(i, cfg) {
                return None;
            }
            i.for_uses(|u| note_use(s, u.0, bu, pos, epoch, w));
            match i {
                Inst::Call(_, args, rets) => {
                    let (mut ni, mut nf, mut ov) = (0u8, 0u8, 0u32);
                    for a in args {
                        if f.vregs[a.0 as usize] == Cls::I {
                            if ni < cfg.int_arg_regs { ni += 1 } else { ov += 1 }
                        } else if nf < cfg.flt_arg_regs {
                            nf += 1
                        } else {
                            ov += 1
                        }
                    }
                    let ri = rets.iter().filter(|r| f.vregs[r.0 as usize] == Cls::I).count();
                    if ri > 2 || rets.len() - ri > 2 {
                        return None;
                    }
                    max_over = max_over.max(ov);
                    has_calls = true;
                    // the arguments are read before the call, the results written after it
                    epoch += 1;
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
                Inst::Mov(d, a) => s.ptr_chain.push((d.0, a.0, 0)),
                Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, d, a, k) => {
                    if let Ok(k) = i32::try_from(*k) {
                        s.ptr_chain.push((d.0, a.0, k));
                    }
                }
                Inst::IBinI(IOp::Sub, IntTy { bits: 64, .. }, d, a, k) => {
                    if let Some(k) = k.checked_neg().and_then(|n| i32::try_from(n).ok()) {
                        s.ptr_chain.push((d.0, a.0, k));
                    }
                }
                Inst::Load(m, ..) | Inst::Store(m, ..) => {
                    // a possible cell occupant
                    if mem_cls_bytes(*m).0 == Cls::I { s.blk_canon_i[bi] += 1 } else { s.blk_canon_f[bi] += 1 }
                }
                // x8 (arm64) / rdi, rsi, rcx (x64): a fixed-register need may displace a live value
                Inst::Copy(_, _, n) if *n > 256 => s.blk_canon_i[bi] += pool_i,
                Inst::TlsAddr(..) | Inst::Coverage { .. } => has_tls = true,
                _ => {}
            }
            i.for_defs(|d| note_def(s, d.0, bu, pos, epoch, w));
            pos += 1;
        }
        match &b.term {
            Term::Jump(_) | Term::Unreachable => {}
            Term::Branch(c, ..) | Term::Switch(c, _) => note_use(s, c.0, bu, pos, epoch, w),
            Term::Ret(vals) => {
                let ri = vals.iter().filter(|r| f.vregs[r.0 as usize] == Cls::I).count();
                if ri > 2 || vals.len() - ri > 2 {
                    return None;
                }
                for v in vals {
                    note_use(s, v.0, bu, pos, epoch, w);
                }
            }
            Term::Invoke(..) => {
                if !matches!(b.insts.last(), Some(Inst::Call(..))) {
                    return None;
                }
                has_calls = true;
            }
            Term::Resume => has_calls = true,
            Term::BranchCmp(..) => return None,
        }
        pos += 1;
    }

    // a value read in its block before its first definition there is live into the block (a
    // loop around it, or a read of an undefined value); several definitions join at their uses:
    // both need a canonical home
    for k in 0..nv {
        if s.v_block[k] < CROSS_BLK && (s.v_def_count[k] > 1 || (s.v_first_use[k] != NO_POS && (s.v_first_def[k] == NO_POS || s.v_first_use[k] <= s.v_first_def[k]))) {
            s.v_block[k] = CROSS_BLK;
        }
        if s.v_def_count[k] != 1 {
            s.v_remat[k] = FastRemat::No;
        }
    }

    // ---- phase 2: Micro-SROA (no RIR mutation)
    for sl in 0..ns {
        let st = &mut s.slot_state[sl];
        if st.flags & SS_REF == 0 {
            continue;
        }
        let slot = &f.slots[sl];
        if slot.align > 16 {
            return None;
        }
        if slot.size == 0 || slot.size > 16 {
            st.flags |= SS_ESC;
        }
    }
    // a pointer defined more than once is no static address
    for k in 0..nv {
        let p = s.v_slot_ptr[k];
        if p.slot != NO_SLOT && s.v_def_count[k] != 1 {
            s.slot_state[p.slot as usize].flags |= SS_ESC;
            s.v_slot_ptr[k] = SlotPtr::NONE;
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
            if s.v_def_count[dk] != 1 {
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
    // every use of a slot pointer: a scalar access's base, or the source of a move the chain
    // follows; anything else lets the slot escape
    let escape = |s: &mut FastPlanScratch, u: VReg| {
        let p = s.v_slot_ptr[u.0 as usize];
        if p.slot != NO_SLOT {
            s.slot_state[p.slot as usize].flags |= SS_ESC;
        }
    };
    for (bi, b) in f.blocks.iter().enumerate() {
        let w = if s.is_loop_block[bi] & 1 != 0 { 8 } else { 1 };
        for i in &b.insts {
            match i {
                Inst::Load(m, _, base, off) | Inst::Store(m, base, off, _) => {
                    if let Inst::Store(_, _, _, val) = i {
                        escape(s, *val);
                    }
                    let p = s.v_slot_ptr[base.0 as usize];
                    if p.slot == NO_SLOT {
                        continue;
                    }
                    let st = &mut s.slot_state[p.slot as usize];
                    let (c, n) = mem_cls_bytes(*m);
                    let (c, n) = (cls_code(c), n);
                    let size = f.slots[p.slot as usize].size as i64;
                    let eff = p.off as i64 + *off as i64;
                    if eff < 0 || eff + n as i64 > size {
                        st.flags |= SS_ESC;
                        continue;
                    }
                    if eff == 0 {
                        if st.flags & SS_HAS0 != 0 && (st.cls0, st.bytes0) != (c, n) {
                            st.flags |= SS_ESC;
                        }
                        st.flags |= SS_HAS0;
                        (st.cls0, st.bytes0) = (c, n);
                        st.w0 = st.w0.saturating_add(w);
                    } else if eff == 4 || eff == 8 {
                        if st.flags & SS_HAS1 != 0 && (st.cls1, st.bytes1, st.split) != (c, n, eff as u8) {
                            st.flags |= SS_ESC;
                        }
                        st.flags |= SS_HAS1;
                        (st.cls1, st.bytes1, st.split) = (c, n, eff as u8);
                        st.w1 = st.w1.saturating_add(w);
                    } else {
                        st.flags |= SS_ESC;
                    }
                }
                Inst::Mov(d, a) | Inst::IBinI(IOp::Add | IOp::Sub, IntTy { bits: 64, .. }, d, a, _) => {
                    let (pd, pa) = (s.v_slot_ptr[d.0 as usize], s.v_slot_ptr[a.0 as usize]);
                    if pa.slot != NO_SLOT && pd.slot != pa.slot {
                        escape(s, *a);
                    }
                }
                _ => i.for_uses(|u| escape(s, u)),
            }
        }
        match &b.term {
            Term::Branch(c, ..) | Term::Switch(c, _) => escape(s, *c),
            Term::Ret(vals) => {
                for v in vals {
                    escape(s, *v);
                }
            }
            _ => {}
        }
    }

    // the slots: promoted to cells, elided (never accessed), or in the frame
    crate::regalloc::scratch_ready(&mut s.slots, ns);
    let mut n_cells = 0u32;
    let mut non_sroa = 0u32;
    for sl in 0..ns {
        let st = s.slot_state[sl];
        let size = f.slots[sl].size;
        let mut esc = st.flags & SS_ESC != 0;
        if !esc && st.flags & SS_HAS1 != 0 && (st.flags & SS_HAS0 == 0 || st.bytes0 > st.split || st.split as u32 + st.bytes1 as u32 > size) {
            esc = true;
        }
        let d = if st.flags & SS_REF == 0 || (!esc && st.flags & (SS_HAS0 | SS_HAS1) == 0) {
            FastSlot::Stack(0)
        } else if esc {
            let a = f.slots[sl].align.max(1);
            non_sroa = (non_sroa + a - 1) / a * a + size;
            FastSlot::Stack(-1)
        } else if st.flags & SS_HAS1 == 0 {
            n_cells += 1;
            FastSlot::Scalar { cell: nv as u32 + n_cells - 1, cls: code_cls(st.cls0), bytes: st.bytes0 }
        } else {
            n_cells += 2;
            FastSlot::Pair { split_off: st.split, cell0: nv as u32 + n_cells - 2, cls0: code_cls(st.cls0), bytes0: st.bytes0, cell1: nv as u32 + n_cells - 1, cls1: code_cls(st.cls1), bytes1: st.bytes1 }
        };
        s.slots.push(d);
    }
    if non_sroa >= MAX_NON_SROA_SLOT_BYTES {
        return None;
    }

    // ---- phase 3: homes, pinned registers, frame
    let n_vals = nv + n_cells as usize;
    s.val_cls.resize(n_vals, Cls::I);
    s.val_score.resize(n_vals, 0);
    for sl in 0..ns {
        let st = s.slot_state[sl];
        match s.slots[sl] {
            FastSlot::Scalar { cell, cls, .. } => {
                s.val_cls[cell as usize] = cls;
                s.val_score[cell as usize] = st.w0.saturating_add(4);
            }
            FastSlot::Pair { cell0, cls0, cell1, cls1, .. } => {
                s.val_cls[cell0 as usize] = cls0;
                s.val_score[cell0 as usize] = st.w0.saturating_add(4);
                s.val_cls[cell1 as usize] = cls1;
                s.val_score[cell1 as usize] = st.w1.saturating_add(4);
            }
            FastSlot::Stack(_) => {}
        }
    }
    reset_vec(&mut s.homes, n_vals, FastHome::Local);
    let mut top_i = [(0u32, u32::MAX); 16];
    let mut top_f = [(0u32, u32::MAX); 16];
    let (ki, kf) = (cfg.pinned_int.len().min(16), cfg.pinned_flt.len().min(16));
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
    for v in 0..n_vals {
        let canonical = if v < nv {
            let p = s.v_slot_ptr[v];
            let home = if s.v_uses[v] == 0 {
                Some(FastHome::Dead)
            } else if p.slot != NO_SLOT {
                // an address into the frame is rebuilt at each use; one into a promoted (or never
                // accessed) slot is never built
                Some(if s.slots[p.slot as usize] == FastSlot::Stack(-1) { FastHome::Remat } else { FastHome::Dead })
            } else if s.v_remat[v] != FastRemat::No {
                Some(FastHome::Remat)
            } else {
                None
            };
            if let Some(h) = home {
                s.homes[v] = h;
                continue;
            }
            s.v_block[v] == CROSS_BLK || s.v_crosses_call[v] != 0
        } else {
            true
        };
        if !canonical {
            continue;
        }
        s.homes[v] = FastHome::Stack(NO_HOME);
        let crosses = if v < nv { s.v_crosses_call[v] != 0 } else { has_calls };
        let score = s.val_score[v];
        if score >= 2 || (score >= 1 && crosses && has_calls) {
            if s.val_cls[v] == Cls::I { offer(&mut top_i, ki, score, v as u32) } else { offer(&mut top_f, kf, score, v as u32) }
        }
    }
    crate::regalloc::scratch_ready(&mut s.used_callee_int, 10);
    crate::regalloc::scratch_ready(&mut s.used_callee_flt, 8);
    s.pinned_int_owner = [u32::MAX; 16];
    s.pinned_flt_owner = [u32::MAX; 16];
    for k in 0..ki {
        let v = top_i[k].1;
        if v == u32::MAX {
            break;
        }
        let r = cfg.pinned_int[k];
        s.homes[v as usize] = FastHome::PinnedInt(r);
        s.used_callee_int.push(r);
        s.pinned_int_owner[k] = v;
    }
    for k in 0..kf {
        let v = top_f[k].1;
        if v == u32::MAX {
            break;
        }
        let x = cfg.pinned_flt[k];
        s.homes[v as usize] = FastHome::PinnedFlt(x);
        s.used_callee_flt.push(x);
        s.pinned_flt_owner[k] = v;
    }

    // block-local values per block, and the block spill area: a block whose occupants can
    // outnumber its pool spills each of its block-local values at most once (one definition:
    // a value spilled stays valid in its word)
    reset_vec(&mut s.blk_local_i, nb, 0);
    reset_vec(&mut s.blk_local_f, nb, 0);
    for v in 0..nv {
        if s.homes[v] == FastHome::Local {
            let b = s.v_block[v] as usize;
            if b < nb {
                if s.val_cls[v] == Cls::I { s.blk_local_i[b] += 1 } else { s.blk_local_f[b] += 1 }
            }
        }
    }
    let mut max_local_spills = 0u32;
    for bi in 0..nb {
        let sp_i = if s.blk_canon_i[bi] > cfg.caller_int.len() as u32 { s.blk_local_i[bi] } else { 0 };
        let sp_f = if s.blk_canon_f[bi] > cfg.caller_flt.len() as u32 { s.blk_local_f[bi] } else { 0 };
        max_local_spills = max_local_spills.max(sp_i + sp_f);
    }
    s.max_local_spills = max_local_spills;

    // frame, from sp up: outgoing arguments, block spills, homes, the domain word, the slots,
    // the callee-saved registers ([fp - 8k])
    let out_args_bytes = 8 * max_over as i32;
    let mut off = out_args_bytes;
    let local_spill_base = off;
    off += 8 * max_local_spills as i32;
    let home_start = off;
    for v in 0..n_vals {
        if s.homes[v] == FastHome::Stack(NO_HOME) {
            s.homes[v] = FastHome::Stack(off);
            off += 8;
        }
    }
    if (off - home_start) as u32 + 8 * max_local_spills > MAX_FAST_HOME_BYTES {
        return None;
    }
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
    for sl in 0..ns {
        if s.slots[sl] == FastSlot::Stack(-1) {
            has_stack_slot = true;
            let slot = &f.slots[sl];
            let a = slot.align.max(if slot.size >= 16 { 16 } else if slot.size >= 8 { 8 } else { 1 }) as i32;
            off = (off + a - 1) / a * a;
            s.slots[sl] = FastSlot::Stack(off);
            off += slot.size as i32;
        }
    }
    off = (off + 7) / 8 * 8;
    let saved_bytes = 8 * (s.used_callee_int.len() + s.used_callee_flt.len()) as i32;
    let frame_bytes = (off + saved_bytes + 15) / 16 * 16;
    let frame_bytes = if off == 0 && saved_bytes == 0 { 0 } else { frame_bytes };
    let frameless = !has_calls && !has_loops && frame_bytes == 0 && !has_stack_slot && !stack_params && dom_slot.is_none() && !has_tls && !crate::stats::opt_off(options, "-frameless");
    Some(FastPlanMeta {
        n_vregs: nv as u32,
        n_cells,
        frame_bytes,
        local_spill_base,
        dom_slot,
        frameless,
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
        int_arg_regs: 8,
        flt_arg_regs: 8,
        supports_coverage: true,
        supports_ibit_rev: true,
        supports_ibit_native: true,
    };

    pub(crate) fn fill(f: &mut Func, insts: Vec<Inst>, term: Term) -> u32 {
        let bi = f.block();
        let b = &mut f.blocks[bi as usize];
        b.pos = vec![0; insts.len()];
        b.insts = insts;
        b.term = term;
        bi
    }

    fn plan(f: &Func) -> Option<(FastPlanMeta, FastPlanScratch)> {
        let mut s = FastPlanScratch::default();
        let m = prepare_fast(&Default::default(), f, 0, &TEST_CFG, &mut s)?;
        Some((m, s))
    }

    fn base(name: &str) -> Func {
        let mut f = Func::new(name.into(), 0);
        f.baseline = true;
        f
    }

    /// A leaf that returns its parameter: what each rejection case changes.
    fn leaf() -> (Func, VReg) {
        let mut f = base("leaf");
        let p = f.vreg(Cls::I);
        f.params.push(p);
        f.rets.push(Cls::I);
        (f, p)
    }

    #[test]
    fn fast_emit_eligibility_rejects_simd_cabi_atomic_dbg_big_frame() {
        let (ok, p) = leaf();
        let mut ok = ok;
        fill(&mut ok, vec![], Term::Ret(vec![p]));
        assert!(plan(&ok).is_some(), "the plain leaf is taken");
        let cases: Vec<(&str, Box<dyn Fn(&mut Func, VReg)>)> = vec![
            ("V128 vreg", Box::new(|f: &mut Func, _| { f.vreg(Cls::V128); })),
            ("V256 vreg", Box::new(|f: &mut Func, _| { f.vreg(Cls::V256); })),
            ("C ABI", Box::new(|f: &mut Func, _| f.cabi = Some(Box::new(CSig { conv: CConv::Host, args: vec![], ret: None, n_fixed: 0, ret_narrow: None, unwinds: false, math: false })))),
            ("naked", Box::new(|f: &mut Func, _| f.naked = true)),
            ("debug locals", Box::new(|f: &mut Func, p| f.dbg.push(DbgVar { ctx: 0, local: 0, loc: DbgLoc::Regs(vec![p]), k: vec![] }))),
            ("atomic load", Box::new(|f: &mut Func, p| { let d = f.vreg(Cls::I); f.blocks[0].insts.insert(0, Inst::AtomicLoad(Mem::Int(8, false), AtomOrd::SeqCst, d, p)); f.blocks[0].pos.push(0); })),
            ("C call", Box::new(|f: &mut Func, _| { f.blocks[0].insts.insert(0, Inst::Call(Callee::CFn(1, Box::new(CSig { conv: CConv::Host, args: vec![], ret: None, n_fixed: 0, ret_narrow: None, unwinds: false, math: false })), vec![], vec![])); f.blocks[0].pos.push(0); })),
            ("asm block", Box::new(|f: &mut Func, _| { f.blocks[0].insts.insert(0, Inst::Call(Callee::Asm(Box::new(AsmBlock::opaque(vec![]))), vec![], vec![])); f.blocks[0].pos.push(0); })),
            ("compare-branch terminator", Box::new(|f: &mut Func, p| { let b2 = f.block(); f.blocks[b2 as usize].term = Term::Ret(vec![p]); f.blocks[0].term = Term::BranchCmp(Cmp::K(Cond::Eq, false, p, 0), b2, b2); })),
            ("over-aligned slot", Box::new(|f: &mut Func, _| { let s = f.slot(8, 32); let a = f.vreg(Cls::I); f.blocks[0].insts.insert(0, Inst::SlotAddr(a, s)); f.blocks[0].pos.push(0); })),
            ("4096 frame bytes", Box::new(|f: &mut Func, _| {
                let s = f.slot(4096, 8);
                let a = f.vreg(Cls::I);
                f.blocks[0].insts.insert(0, Inst::SlotAddr(a, s));
                f.blocks[0].insts.insert(1, Inst::Call(Callee::Host(Sym::new(0)), vec![a], vec![]));
                f.blocks[0].pos.extend([0, 0]);
            })),
        ];
        for (what, change) in cases {
            let mut f = ok.clone();
            change(&mut f, p);
            assert!(plan(&f).is_none(), "{what}: falls back to the regular baseline path");
        }
    }

    /// A loop over a 4-byte counter, a 16-byte fat pointer and an 8-byte (u32, u32), all in
    /// slots addressed through SlotAddr (+ 8): (lp, len) = ([u64]); i = 0; while i < len { pair.0
    /// += lp[i] as u32; pair.1 ^= 1; i += 1 }
    pub(crate) fn sroa_loop() -> Func {
        let mut f = base("sroa_loop");
        let (data, n) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([data, n]);
        f.rets.push(Cls::I);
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
        fill(&mut f, vec![Inst::Load(w4, s0, pp, 0), Inst::Load(w4, s1, pp4, 0), Inst::IBin(IOp::Add, U64, r, s0, s1)], Term::Ret(vec![r]));
        f.verify().unwrap();
        f
    }

    #[test]
    fn fast_emit_micro_sroa_scalar_and_pair_promotion() {
        let f = sroa_loop();
        let (m, s) = plan(&f).expect("taken");
        assert!(matches!(s.slots[0], FastSlot::Scalar { bytes: 4, cls: Cls::I, .. }), "the counter: {:?}", s.slots[0]);
        assert!(matches!(s.slots[1], FastSlot::Pair { split_off: 8, bytes0: 8, bytes1: 8, .. }), "the fat pointer: {:?}", s.slots[1]);
        assert!(matches!(s.slots[2], FastSlot::Pair { split_off: 4, bytes0: 4, bytes1: 4, .. }), "the pair: {:?}", s.slots[2]);
        assert_eq!(m.n_cells, 5);
        let nv = f.vregs.len();
        for c in nv..nv + 5 {
            assert!(matches!(s.homes[c], FastHome::PinnedInt(_)), "cell {c} wins a callee-saved register: {:?}", s.homes[c]);
        }
        assert!(m.frame_bytes >= 8 * 5, "the pinned cells' save words");
        // the slots' addresses (SlotAddr and the + 8 / + 4 copies) are never built
        for v in 2..7 {
            assert_eq!(s.homes[v], FastHome::Dead, "v{v}: a promoted slot's address");
        }
    }

    /// One slot accessed as `kind` (store then load), its address possibly also used otherwise.
    fn one_slot(store: Mem, load: Mem, extra: impl Fn(&mut Func, VReg, &mut Vec<Inst>)) -> FastSlot {
        let mut f = base("one_slot");
        let p = f.vreg(if mem_cls_bytes(store).0 == Cls::I { Cls::I } else { mem_cls_bytes(store).0 });
        f.params.push(p);
        let sl = f.slot(8, 8);
        let (a, d) = (f.vreg(Cls::I), f.vreg(mem_cls_bytes(load).0));
        f.rets.push(mem_cls_bytes(load).0);
        let mut insts = vec![Inst::SlotAddr(a, sl), Inst::Store(store, a, 0, p)];
        extra(&mut f, a, &mut insts);
        insts.push(Inst::Load(load, d, a, 0));
        fill(&mut f, insts, Term::Ret(vec![d]));
        let (_, s) = plan(&f).expect("taken");
        s.slots[0]
    }

    #[test]
    fn fast_emit_micro_sroa_rejects_escape_punning_and_multidef_ptr() {
        let w = Mem::Int(8, false);
        let stays = |what: &str, d: FastSlot| assert!(matches!(d, FastSlot::Stack(o) if o >= 0), "{what}: stays in the frame ({d:?})");
        stays("address passed to a call", one_slot(w, w, |_, a, v| v.push(Inst::Call(Callee::Host(Sym::new(0)), vec![a], vec![]))));
        stays("address stored as a value", one_slot(w, w, |f, a, v| {
            let q = f.vreg(Cls::I);
            v.push(Inst::Addr(q, Sym::new(1)));
            v.push(Inst::Store(w, q, 0, a));
        }));
        stays("address copied by Copy", one_slot(w, w, |f, a, v| {
            let q = f.vreg(Cls::I);
            v.push(Inst::Addr(q, Sym::new(1)));
            v.push(Inst::Copy(q, a, 8));
        }));
        stays("float / int punning", one_slot(Mem::Int(4, false), Mem::F32, |_, _, _| {}));
        // a pointer defined in two blocks (a join of two SlotAddrs)
        let mut f = base("join");
        let c = f.vreg(Cls::I);
        f.params.push(c);
        f.rets.push(Cls::I);
        let (s0, s1) = (f.slot(8, 8), f.slot(8, 8));
        let (p, d) = (f.vreg(Cls::I), f.vreg(Cls::I));
        fill(&mut f, vec![Inst::SlotAddr(p, s0)], Term::Branch(c, 1, 2));
        fill(&mut f, vec![Inst::SlotAddr(p, s1)], Term::Jump(2));
        fill(&mut f, vec![Inst::Store(w, p, 0, c), Inst::Load(w, d, p, 0)], Term::Ret(vec![d]));
        let (_, s) = plan(&f).expect("taken");
        for k in 0..2 {
            stays("a multi-def pointer's slots", s.slots[k]);
        }
        assert!(matches!(s.homes[p.0 as usize], FastHome::Stack(_) | FastHome::PinnedInt(_)), "the joined pointer is an ordinary value");
    }

    #[test]
    fn fast_emit_micro_sroa_rejects_partial_width_mismatch() {
        let d = one_slot(Mem::Int(1, true), Mem::Int(8, false), |_, _, _| {});
        assert!(matches!(d, FastSlot::Stack(o) if o >= 0), "a byte stored, a word loaded: {d:?}");
        let d = one_slot(Mem::Int(1, true), Mem::Int(1, false), |_, _, _| {});
        assert!(matches!(d, FastSlot::Scalar { bytes: 1, cls: Cls::I, .. }), "one byte both ways: {d:?}");
    }

    #[test]
    fn fast_emit_self_loop_upward_exposed_gets_canonical_home() {
        // b1 (a self-loop): t = acc + 1; acc = t * 3; w = y + acc (y read before its one
        // definition below: carried around the loop); y = [p]; u = w ^ 5 (defined before its use:
        // trip-local); [p + 8] = u; z += 1 (its one definition reads it: carried); n -= 1
        let mut f = base("self_loop");
        let (n, p) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([n, p]);
        f.rets.push(Cls::I);
        let [acc, t, w, y, u, c, z] = std::array::from_fn(|_| f.vreg(Cls::I));
        let m8 = Mem::Int(8, false);
        fill(&mut f, vec![Inst::Iconst(acc, 0)], Term::Jump(1));
        fill(&mut f, vec![
            Inst::IBinI(IOp::Add, U64, t, acc, 1), Inst::IBinI(IOp::Mul, U64, acc, t, 3), Inst::IBin(IOp::Add, U64, w, y, acc),
            Inst::Load(m8, y, p, 0), Inst::IBinI(IOp::Xor, U64, u, w, 5), Inst::Store(m8, p, 8, u),
            Inst::IBinI(IOp::Add, U64, z, z, 1), Inst::Store(m8, p, 16, z), Inst::IBinI(IOp::Sub, U64, n, n, 1), Inst::ICmpI(Cond::Ne, false, c, n, 0),
        ], Term::Branch(c, 1, 2));
        fill(&mut f, vec![], Term::Ret(vec![acc]));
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
        f.params.push(p);
        f.rets.push(Cls::I);
        let vals: Vec<VReg> = (0..30).map(|_| f.vreg(Cls::I)).collect();
        let mut insts: Vec<Inst> = vals.iter().enumerate().map(|(k, &v)| Inst::Load(Mem::Int(8, false), v, p, 8 * k as i32)).collect();
        let mut sum = vals[0];
        for &v in &vals[1..] {
            let n = f.vreg(Cls::I);
            insts.push(Inst::IBin(IOp::Add, U64, n, sum, v));
            sum = n;
        }
        fill(&mut f, insts, Term::Ret(vec![sum]));
        let (m, s) = plan(&f).expect("taken");
        assert!(s.max_local_spills >= 30, "every block-local value of the block has a spill word: {}", s.max_local_spills);
        assert!(m.frame_bytes >= 8 * 30);
        assert!(vals.iter().all(|v| s.homes[v.0 as usize] == FastHome::Local));
    }

    #[test]
    fn fast_emit_loop_boost_pins_hot_cells_over_cold_entry_vregs() {
        // 20 values defined in the entry and read once each in the exit (cross-block, cold);
        // 4 values carried around a loop (read and written each trip)
        let mut f = base("loop_boost");
        let n = f.vreg(Cls::I);
        f.params.push(n);
        f.rets.push(Cls::I);
        let cold: Vec<VReg> = (0..20).map(|_| f.vreg(Cls::I)).collect();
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
        fill(&mut f, exit, Term::Ret(vec![sum]));
        f.verify().unwrap();
        let (_, s) = plan(&f).expect("taken");
        for v in &hot {
            assert!(matches!(s.homes[v.0 as usize], FastHome::PinnedInt(_)), "hot v{}: {:?}", v.0, s.homes[v.0 as usize]);
        }
        assert!(cold.iter().filter(|v| matches!(s.homes[v.0 as usize], FastHome::Stack(_))).count() >= 10, "most cold values stay in the frame");
    }
}

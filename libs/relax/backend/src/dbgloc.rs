//! Variable locations at call sites (makepad inspect `locals`): where each named local of the
//! source (`Func::dbg`) is while a call of the function runs -- a callee-saved register, a
//! frame slot, a constant -- or that it is held nowhere there ("optimised out"). Side metadata of
//! the finished allocation only: nothing here changes an instruction, a register or a slot.
//!
//! Every frame of a parked panic, a breakpoint or a paused thread above the innermost one is
//! stopped at a call (its return address), so call sites are the safepoints: what is live
//! across a call stays where the allocator keeps it until the call returns -- a callee-saved
//! register (the callee saves it where the frame walk finds it), a save slot (a caller-saved
//! register's value, `Alloc::saves`), a spill slot, or it is recomputed (a constant). A value
//! that is not live across the call may be overwritten by then: it is not reported.
//!
//! The table travels with the code in its pc map (`pc_entries`: entries at code offset
//! `PC_VARS`, four bytes of the table each), so every install path, the disk cache and the
//! startup image carry it unchanged.

use crate::regalloc::{for_defs, for_uses, term_uses, Alloc, Loc, Remat, Run};
use crate::rir::*;

/// Code offset of the pc-map entries carrying the variable table (after every instruction's
/// entry, before the inline stack's at u32::MAX: a lookup never reaches them).
pub const PC_VARS: u32 = u32::MAX - 1;

/// Where a value is while a call runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Home {
    /// a callee-saved integer register (the target's number)
    Reg(u8),
    /// a callee-saved float register (its low 64 bits)
    Flt(u8),
    /// memory at the frame pointer + this displacement
    Fp(i32),
    /// recomputed where it is used: this constant (integers; float bits)
    Const(i64),
    /// a caller-saved integer register as the call began (an argument of it, or a value the
    /// call sequence leaves alone): known only at a stop's innermost call, whose trampoline
    /// stores the caller-saved registers
    CallReg(u8),
    /// recomputed from another value's home: a named value held nowhere at the call that was
    /// made from one that is (`x * 2` from `x`: the salvage LLVM's debug info does)
    Calc(Calc),
}

/// `op(base, imm)` at an integer width (`Home::Calc`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Calc {
    pub op: CalcOp,
    pub bits: u8,
    pub signed: bool,
    pub imm: i64,
    pub base: Base,
}

/// The operations a `Calc` recomputes (`IBinI`'s with a constant operand).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalcOp {
    Add,
    Sub,
    Mul,
    And,
    Or,
    Xor,
    Shl,
    Shr,
}

/// Where a `Calc`'s operand is: the homes a stop reads (a constant operand folds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Base {
    Reg(u8),
    Fp(i32),
    CallReg(u8),
}

impl Base {
    pub fn home(self) -> Home {
        match self {
            Base::Reg(r) => Home::Reg(r),
            Base::Fp(d) => Home::Fp(d),
            Base::CallReg(r) => Home::CallReg(r),
        }
    }
}

impl CalcOp {
    const ALL: [CalcOp; 8] = [CalcOp::Add, CalcOp::Sub, CalcOp::Mul, CalcOp::And, CalcOp::Or, CalcOp::Xor, CalcOp::Shl, CalcOp::Shr];

    fn of(op: IOp) -> Option<CalcOp> {
        Some(match op {
            IOp::Add => CalcOp::Add,
            IOp::Sub => CalcOp::Sub,
            IOp::Mul => CalcOp::Mul,
            IOp::And => CalcOp::And,
            IOp::Or => CalcOp::Or,
            IOp::Xor => CalcOp::Xor,
            IOp::Shl => CalcOp::Shl,
            IOp::Shr => CalcOp::Shr,
            _ => return None,
        })
    }

    /// `op(x, imm)` at width `bits` (the low `bits` are the result; a right shift first
    /// narrows x to the width, sign-extended when signed).
    pub fn eval(self, bits: u8, signed: bool, imm: i64, x: u64) -> u64 {
        let w = bits.clamp(1, 64) as u32;
        let k = imm as u64;
        let sh = (k % w as u64) as u32;
        match self {
            CalcOp::Add => x.wrapping_add(k),
            CalcOp::Sub => x.wrapping_sub(k),
            CalcOp::Mul => x.wrapping_mul(k),
            CalcOp::And => x & k,
            CalcOp::Or => x | k,
            CalcOp::Xor => x ^ k,
            CalcOp::Shl => x << sh,
            CalcOp::Shr if signed => (((x << (64 - w)) as i64 >> (64 - w)) >> sh) as u64,
            CalcOp::Shr => ((x << (64 - w)) >> (64 - w)) >> sh,
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            CalcOp::Add => "+",
            CalcOp::Sub => "-",
            CalcOp::Mul => "*",
            CalcOp::And => "&",
            CalcOp::Or => "|",
            CalcOp::Xor => "^",
            CalcOp::Shl => "<<",
            CalcOp::Shr => ">>",
        }
    }
}

impl Calc {
    /// The value from its operand's 8 bytes.
    pub fn apply(&self, x: u64) -> u64 {
        self.op.eval(self.bits, self.signed, self.imm, x)
    }
}

/// How a variable is stored, for the whole function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VarKind {
    /// one value per layout leaf; each is located per call site
    Regs(u32),
    /// the bytes at the frame pointer + this displacement (its own stack slot)
    Frame(i32),
    /// its slot's storage is shared with other slots (lifetimes that do not overlap): its bytes
    /// are not known to be its own at a given call
    Shared,
    /// the bytes at the address the leaf-0 value holds, plus this offset
    Mem(i32),
}

/// A variable of the table: (inline context, local index in its fn's body, storage).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Var {
    pub ctx: u16,
    pub local: u32,
    pub kind: VarKind,
    /// (leaf, value) of `Regs` leaves that are constant everywhere (folded by the optimiser)
    pub consts: Vec<(u32, i64)>,
}

/// The decoded table: variables, and per call site (return-address code offset) the located
/// leaves (variable index, leaf index, home).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Table {
    pub vars: Vec<Var>,
    pub sites: Vec<(u32, Vec<(u32, u32, Home)>)>,
}

impl Table {
    /// The located leaves at the call whose return address is code offset `ret`.
    pub fn site(&self, ret: u32) -> Option<&[(u32, u32, Home)]> {
        self.sites.iter().find(|s| s.0 == ret).map(|s| s.1.as_slice())
    }
}

/// RELAX_VARS_STATS: [bodies with a table, bodies compiled, table bytes, pc-map bytes of
/// the table's entries (varint form as PcMap stores it), pc-map bytes of the code's own entries].
pub static STATS: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

pub fn stats_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_VARS_STATS").is_some())
}

/// Bytes of `entries` in PcMap's varint delta form, continuing from entry `prev`.
pub fn varint_bytes(prev: (u32, u64), entries: &[(u32, u64)]) -> u64 {
    let len = |x: u64| -> u64 { (64 - x.max(1).leading_zeros() as u64 + 6) / 7 };
    let (mut po, mut pp) = prev;
    let mut n = 0;
    for &(o, p) in entries {
        // positions as the cache stores them: a small file index
        let p = p & 0xffff_ffff;
        n += len(o.wrapping_sub(po) as u64);
        let d = p.wrapping_sub(pp) as i64;
        n += len(((d << 1) ^ (d >> 63)) as u64);
        po = o;
        pp = p;
    }
    n
}

/// Counts a body's pc map (its code entries, then the table's) for RELAX_VARS_STATS.
pub fn note_stats(code: &[(u32, u64)], vars: &[(u32, u64)], table_bytes: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    if !stats_on() {
        return;
    }
    let n = STATS[1].fetch_add(1, Relaxed) + 1;
    STATS[4].fetch_add(varint_bytes((0, 0), code), Relaxed);
    if n % 2000 == 0 {
        let g = |k: usize| STATS[k].load(Relaxed);
        eprintln!("relax vars: {} of {} bodies with a table, table bytes {}, its pc-map bytes {}, code pc-map bytes {}", g(0), g(1), g(2), g(3), g(4));
    }
    if !vars.is_empty() {
        STATS[0].fetch_add(1, Relaxed);
        STATS[2].fetch_add(table_bytes as u64, Relaxed);
        // (PcMap stores the length entry, then the table's bytes as they are)
        STATS[3].fetch_add(varint_bytes(code.last().map_or((0, 0), |e| (e.0, e.1)), &vars[..1]) + table_bytes as u64, Relaxed);
    }
}

/// Whether the table is built (RELAX_NO_VARS=1: not; the code is the same either way).
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_NO_VARS").is_none())
}

/// The target's facts the table needs: its callee-saved registers, a spill-area offset as a
/// frame-pointer displacement, a stack slot's displacement.
pub struct Frame<'a> {
    pub callee_int: &'a [u8],
    pub callee_flt: &'a [u8],
    /// the integer argument registers in order (the Relax ABI's)
    pub arg_regs: &'a [u8],
    /// the caller-saved registers a stop's trampoline stores as the call began
    pub captured: &'a [u8],
    /// registers a call sequence may write besides its argument registers (scratch, target)
    pub call_writes: &'a [u8],
    pub spill_fp: &'a dyn Fn(i32) -> i32,
    pub slot_fp: &'a dyn Fn(u32) -> Option<i32>,
}

/// Builds the table of `f` (after allocation `al`) for the calls the emitter placed: `calls`
/// = (the call's instruction position `Alloc::inst_pos`, its return address's code offset).
/// Empty when `f` keeps no variables.
pub fn build(f: &Func, al: &Alloc, fr: &Frame, calls: &[(u32, u32)]) -> Vec<u8> {
    if f.aux().dbg.is_empty() || !on() {
        return Vec::new();
    }
    let nv = f.vregs.len();
    // variables by (context, local); every debug entry is one of them (live-range pieces of a
    // leaf are twins of an entry)
    let mut vars: Vec<Var> = Vec::new();
    let mut var_of: Vec<((u16, u32), usize)> = f.aux().dbg.iter().map(|d| ((d.ctx, d.local), usize::MAX)).collect();
    var_of.sort_unstable_by_key(|x| x.0);
    var_of.dedup_by_key(|x| x.0);
    let mut of_entry: Vec<u32> = Vec::with_capacity(f.aux().dbg.len());
    let mut slots = Vec::new();
    if f.aux().dbg.iter().any(|d| matches!(d.loc, DbgLoc::Slot(..))) {
        slots.resize(f.slots.len(), None);
        let mut ranges = Vec::new();
        for (s, used) in used_slots(f).into_iter().enumerate() {
            // (a slot with no fixed home -- an over-aligned one, where its cell points -- holds none)
            if let Some(at) = used.then(|| (fr.slot_fp)(s as u32)).flatten() {
                slots[s] = Some((at, false));
                ranges.push((at as i64, at as i64 + f.slots[s].size as i64, s));
            }
        }
        // The furthest end detects every overlap; both slots are marked when they meet.
        // Empty slots sort first at the same start, preserving the strict overlap test.
        ranges.sort_unstable_by_key(|r| (r.0, r.1));
        let mut furthest: Option<(i64, i64, usize)> = None;
        for (start, end, s) in ranges {
            if let Some((a, z, t)) = furthest {
                if start < z && a < end {
                    slots[s].as_mut().unwrap().1 = true;
                    slots[t].as_mut().unwrap().1 = true;
                }
            }
            if furthest.is_none_or(|r| end > r.1) {
                furthest = Some((start, end, s));
            }
        }
    }
    for d in &f.aux().dbg {
        let kind = match &d.loc {
            DbgLoc::Regs(r) => VarKind::Regs(r.len() as u32),
            DbgLoc::Slot(s, off) => {
                let Some((at, shared)) = slots.get(*s as usize).copied().flatten() else {
                    // the slot went (promoted to values, forwarded): not held as such
                    of_entry.push(u32::MAX);
                    continue;
                };
                if shared {
                    VarKind::Shared
                } else {
                    VarKind::Frame(at + off)
                }
            }
            DbgLoc::Mem(_, off) => VarKind::Mem(*off),
        };
        // a twin (a live-range piece) is the same variable
        // The sorted keys are only for lookup; variables keep their first eligible entry's order.
        let entry = var_of.binary_search_by_key(&(d.ctx, d.local), |x| x.0).unwrap();
        let k = &mut var_of[entry].1;
        if *k == usize::MAX {
            *k = vars.len();
            vars.push(Var { ctx: d.ctx, local: d.local, kind, consts: Vec::new() });
        }
        let k = *k;
        for &c in &d.k {
            if !vars[k].consts.iter().any(|x| x.0 == c.0) {
                vars[k].consts.push(c);
            }
        }
        of_entry.push(k as u32);
    }
    // a function without calls has no site, and one without a leaf held in a value (variables
    // in slots or optimised away only) locates nothing: what follows only locates values at calls
    let tracks = |(e, d): (usize, &DbgVar)| of_entry[e] != u32::MAX && match &d.loc {
        DbgLoc::Regs(r) => r.iter().any(|v| *v != DBG_NONE && (v.0 as usize) < nv),
        DbgLoc::Mem(v, _) => *v != DBG_NONE && (v.0 as usize) < nv,
        DbgLoc::Slot(..) => false,
    };
    if calls.is_empty() || !f.aux().dbg.iter().enumerate().any(tracks) {
        return finish(f, al, Built::new(vars));
    }
    // one walk: definition counts, and the instructions copy classes and `Calc` read
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut movs: Vec<(VReg, VReg)> = Vec::new();
    let mut bins: Vec<(CalcOp, IntTy, VReg, VReg, i64)> = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] = ndef[d.0 as usize].saturating_add(1));
            match *i {
                Inst::Mov(d, s) if d != s => movs.push((d, s)),
                Inst::IBinI(op, ty, d, s, imm) => {
                    if let Some(op) = CalcOp::of(op) {
                        bins.push((op, ty, d, s, imm));
                    }
                }
                _ => {}
            }
        }
    }
    // copies between single-definition values hold the same value everywhere (O1 code is full
    // of them: a local read through a copy into a temporary): a leaf is held by any value of its
    // class
    movs.retain(|&(d, s)| ndef[d.0 as usize] == 1 && ndef[s.0 as usize] == 1 && f.cls(d) == f.cls(s));
    // (no such copy: every value is its own class, and no table of them is made)
    let mut rep: Vec<u32> = if movs.is_empty() { Vec::new() } else { (0..nv as u32).collect() };
    fn find(rep: &mut [u32], mut v: u32) -> u32 {
        if rep.is_empty() {
            return v;
        }
        while rep[v as usize] != v {
            rep[v as usize] = rep[rep[v as usize] as usize];
            v = rep[v as usize];
        }
        v
    }
    let mut copied: Vec<u32> = Vec::with_capacity(2 * movs.len());
    for &(d, s) in &movs {
        let (a, c) = (find(&mut rep, d.0), find(&mut rep, s.0));
        if a != c {
            rep[a as usize] = c;
        }
        copied.push(d.0);
        copied.push(s.0);
    }
    // the classes of more than one value, as (representative, member) in order: only a copy's
    // values can be in one
    copied.sort_unstable();
    copied.dedup();
    let mut classes: Vec<(u32, u32)> = copied.iter().map(|&v| (find(&mut rep, v), v)).collect();
    classes.sort_unstable();
    // the tracked values (Regs leaves and Mem addresses): dense numbers for the liveness sets,
    // and per number the (variable, leaf) pairs it holds
    const NONE: u32 = u32::MAX;
    let mut idx: Vec<u32> = vec![NONE; nv];
    let mut regs_of: Vec<u32> = Vec::new();
    let mut held_by: Vec<(u32, u32, u32)> = Vec::new();
    for (e, d) in f.aux().dbg.iter().enumerate() {
        let var = of_entry[e];
        if var == u32::MAX {
            continue;
        }
        let leaves: &[VReg] = match &d.loc {
            DbgLoc::Regs(r) => r,
            DbgLoc::Mem(v, _) => std::slice::from_ref(&v),
            DbgLoc::Slot(..) => &[],
        };
        for (k, v) in leaves.iter().enumerate() {
            if *v == DBG_NONE || v.0 as usize >= nv {
                continue;
            }
            let class = match &d.loc {
                DbgLoc::Regs(_) => {
                    let r = find(&mut rep, v.0);
                    let at = classes.partition_point(|x| x.0 < r);
                    &classes[at..at + classes[at..].iter().take_while(|x| x.0 == r).count()]
                }
                _ => &[],
            };
            let mut track = |m: u32| {
                if idx[m as usize] == NONE {
                    idx[m as usize] = regs_of.len() as u32;
                    regs_of.push(m);
                }
                held_by.push((idx[m as usize], var, k as u32));
            };
            if class.is_empty() {
                track(v.0);
            } else {
                class.iter().for_each(|x| track(x.1));
            }
        }
    }
    held_by.sort_unstable();
    held_by.dedup();
    // tracked single-definition values made as op(s, imm) from a single-definition s: where
    // one is held nowhere at a call but s is, the site recomputes it from s (s tracked too,
    // holding no leaf of its own)
    let mut calc_of: Vec<Option<(u32, CalcOp, IntTy, i64)>> = vec![None; regs_of.len()];
    for &(op, ty, d, s, imm) in &bins {
        let Some(&n) = idx.get(d.0 as usize).filter(|n| **n != NONE && (**n as usize) < calc_of.len()) else { continue };
        if ndef[d.0 as usize] != 1 || ndef[s.0 as usize] != 1 || f.cls(s) != Cls::I {
            continue;
        }
        if idx[s.0 as usize] == NONE {
            idx[s.0 as usize] = regs_of.len() as u32;
            regs_of.push(s.0);
        }
        calc_of[n as usize] = Some((idx[s.0 as usize], op, ty, imm));
    }
    // where each tracked value's pairs start in `held_by`
    let mut holds_at: Vec<u32> = vec![0; regs_of.len() + 1];
    for h in &held_by {
        holds_at[h.0 as usize + 1] += 1;
    }
    for n in 0..regs_of.len() {
        holds_at[n + 1] += holds_at[n];
    }
    let holds = |n: usize| &held_by[holds_at[n] as usize..holds_at[n + 1] as usize];
    let mut table = Built::new(vars);
    if !regs_of.is_empty() {
        // Stable sorting after reversing keeps the last return offset for a repeated position,
        // just as collecting the calls into a map did.
        let mut at = calls.to_vec();
        at.reverse();
        at.sort_by_key(|x| x.0);
        at.dedup_by_key(|x| x.0);
        let mut skipped: Vec<u32> = al.store_skip.iter().map(|x| x.1).collect();
        skipped.sort_unstable();
        skipped.dedup();
        // Each block starts at its own lower bound; a window need only be marked once as
        // positions advance, rather than revisited at every instruction after its start.
        let mut windows: Vec<(u32, u8)> = al.windows.iter().chain(al.chained.iter()).map(|&(_, a, _, r)| (a, r)).collect();
        windows.sort_unstable_by_key(|x| x.0);
        let words = (regs_of.len() + 63) / 64;
        let nb = f.blocks.len();
        let set = |s: &mut [u64], i: u32| s[(i / 64) as usize] |= 1 << (i % 64);
        let clr = |s: &mut [u64], i: u32| s[(i / 64) as usize] &= !(1 << (i % 64));
        // The targets use registers below 32, but Loc and Frame accept any u8. Cover the
        // whole type so membership stays exact without growing with the number of calls.
        let mut call_hits = [0u64; 4];
        for &r in fr.captured.iter().chain(fr.call_writes) {
            set(&mut call_hits, r as u32);
        }
        let tracked = |v: VReg| idx.get(v.0 as usize).copied().filter(|i| *i != NONE);
        let live_out = tracked_live_out(f, words, tracked);
        // predecessors (the values every predecessor leaves live: held on entry to a block):
        // block b's are preds[preds_at[b]..preds_at[b + 1]]
        let mut preds_at: Vec<u32> = vec![0; nb + 1];
        for blk in &f.blocks {
            for t in blk.term.succs(&f.ops) {
                if (t as usize) < nb {
                    preds_at[t as usize + 1] += 1;
                }
            }
        }
        for b in 0..nb {
            preds_at[b + 1] += preds_at[b];
        }
        let mut preds: Vec<u32> = vec![0; preds_at[nb] as usize];
        let mut fill: Vec<u32> = preds_at.clone();
        for (bi, blk) in f.blocks.iter().enumerate() {
            for t in blk.term.succs(&f.ops) {
                if (t as usize) < nb {
                    preds[fill[t as usize] as usize] = bi as u32;
                    fill[t as usize] += 1;
                }
            }
        }
        let has = |s: &[u64], n: usize| s[n / 64] & (1 << (n % 64)) != 0;
        let mut live = vec![0u64; words];
        let mut after: Vec<u64> = Vec::new();
        let mut held = vec![0u64; words];
        let mut tmp = vec![0u64; words];
        let mut cand = vec![0u64; words];
        // the frame displacements written, each 32 bytes long: sorted, each once
        let mut hit_mem: Vec<i32> = Vec::new();
        let hit = |m: &mut Vec<i32>, d: i32| {
            if let Err(k) = m.binary_search(&d) {
                m.insert(k, d);
            }
        };
        let mut uses = Vec::new();
        let mut defs_here = Vec::new();
        let mut int_args: Vec<u32> = Vec::new();
        let mut calc_rows: Vec<(u32, u32, Home)> = Vec::new();
        for (b, blk) in f.blocks.iter().enumerate() {
            if !blk.insts.iter().any(|i| matches!(i, any_call!())) {
                continue;
            }
            // backward: the tracked values live after each call of the block
            after.clear();
            live.copy_from_slice(&live_out[b * words..(b + 1) * words]);
            term_uses(&f.ops, &blk.term, &mut uses);
            for u in &uses {
                if let Some(i) = tracked(*u) {
                    set(&mut live, i);
                }
            }
            for inst in blk.insts.iter().rev() {
                if matches!(inst, any_call!()) {
                    after.extend_from_slice(&live);
                }
                for_defs(&f.ops, inst, |d| {
                    if let Some(i) = tracked(d) {
                        clr(&mut live, i);
                    }
                });
                for_uses(&f.ops, inst, |u| {
                    if let Some(i) = tracked(u) {
                        set(&mut live, i);
                    }
                });
            }
            // held on entry: live at the end of every predecessor (dead here, but nothing has
            // overwritten its home yet -- checked below)
            held.fill(0);
            let into = &preds[preds_at[b] as usize..preds_at[b + 1] as usize];
            if b != 0 && !into.is_empty() {
                held.iter_mut().for_each(|w| *w = !0);
                for &pb in into {
                    tmp.copy_from_slice(&live_out[pb as usize * words..(pb as usize + 1) * words]);
                    // reached by unwinding out of an invoked call: its results were never written
                    let pblk = f.blocks.at(pb as usize);
                    if matches!(pblk.term, Term::Invoke(_, u) if u as usize == b) {
                        if let Some(last) = pblk.insts.last() {
                            for_defs(&f.ops, last, |d| {
                                if let Some(i) = tracked(d) {
                                    clr(&mut tmp, i);
                                }
                            });
                        }
                    }
                    for w in 0..words {
                        held[w] &= tmp[w];
                    }
                }
            }
            // forward: per call, the located leaves; what the block's code has overwritten so far
            let mut hit_regs = [0u64; 4];
            let mut hit_flt = [0u64; 4];
            hit_mem.clear();
            let mut k_after = after.len();
            let start_pos = al.inst_pos(b, 0);
            let mut k_window = windows.partition_point(|x| x.0 < start_pos);
            for (ii, inst) in blk.insts.iter().enumerate() {
                let pos = al.inst_pos(b, ii);
                // region windows load spilled values into free registers before their uses
                while let Some(&(a, r)) = windows.get(k_window) {
                    if a > pos {
                        break;
                    }
                    set(&mut hit_regs, r as u32);
                    k_window += 1;
                }
                if let Some(CallRef { callee, args, .. }) = f.ops.as_call(inst) {
                    // Snapshots were appended in reverse call order; read them back from
                    // the end without allocating a separate liveness vector for each call.
                    k_after -= words;
                    let live_after = &after[k_after..k_after + words];
                    let saves = al.saves.get(&pos);
                    // a call's saves are stored before it runs
                    for &(_, off) in saves.map(|x| x.as_slice()).unwrap_or(&[]) {
                        hit(&mut hit_mem, (fr.spill_fp)(off));
                    }
                    if let Ok(k) = at.binary_search_by_key(&pos, |x| x.0) {
                        let ret = at[k].1;
                        defs_here.clear();
                        for_defs(&f.ops, inst, |d| defs_here.push(d.0));
                        // integer argument k of the call (the Relax ABI's register order), and
                        // the registers the call sequence writes before the call begins
                        let relax_call = matches!(callee, Callee::Fn(_) | Callee::Host(_));
                        int_args.clear();
                        int_args.extend(args.iter().filter(|a| f.cls(**a) == Cls::I).map(|a| a.0));
                        let written = |r: u8| fr.call_writes.contains(&r) || !relax_call || fr.arg_regs.iter().take(int_args.len()).any(|x| *x == r);
                        // the stop's innermost call only: a caller-saved register as the call began
                        let call_reg = |v: u32, dead_ok: bool| -> Option<Home> {
                            if relax_call {
                                if let Some(k) = int_args.iter().position(|a| *a == v) {
                                    return fr.arg_regs.get(k).map(|r| Home::CallReg(*r));
                                }
                            }
                            match al.loc[v as usize] {
                                Loc::Reg(r) if dead_ok && fr.captured.contains(&r) && !written(r) => Some(Home::CallReg(r)),
                                _ => None,
                            }
                        };
                        // the candidates: live after the call, held on entry, or its operands
                        for w in 0..words {
                            cand[w] = held[w] | live_after[w];
                        }
                        for a in args.iter().chain(match callee { Callee::Indirect(ref x) => std::slice::from_ref(x), _ => &[] }) {
                            if let Some(i) = tracked(*a) {
                                set(&mut cand, i);
                            }
                        }
                        // where tracked value n is while the call runs
                        let locate = |n: usize| -> Option<Home> {
                            let v = regs_of[n];
                            let across = has(live_after, n) && !defs_here.contains(&v);
                            let used = args.contains(&VReg(v)) || matches!(callee, Callee::Indirect(x) if x.0 == v);
                            let held_here = !across && !used && has(&held, n);
                            let h = if across || used {
                                home(f, al, fr, saves, &skipped, v, across)
                            } else if held_here {
                                // dead here but live into the block: its home still holds it
                                // unless the block's code before this call wrote there
                                held_home(f, al, fr, &skipped, v).filter(|h| match *h {
                                    Home::Reg(r) => !has(&hit_regs, r as usize),
                                    Home::Flt(x) => !has(&hit_flt, x as usize),
                                    Home::Fp(d) => {
                                        let first = hit_mem.partition_point(|&m| m <= d - 32);
                                        !hit_mem.get(first).is_some_and(|&m| m < d + 32)
                                    }
                                    _ => true,
                                })
                            } else {
                                None
                            };
                            h.or_else(|| {
                                let still = across || used || held_here && !matches!(al.loc[v as usize], Loc::Reg(r) if has(&hit_regs, r as usize));
                                if across || used || held_here { call_reg(v, still) } else { None }
                            })
                        };
                        let first_row = table.rows.len();
                        calc_rows.clear();
                        for w in 0..words {
                            let mut m = cand[w];
                            while m != 0 {
                                let n = w * 64 + m.trailing_zeros() as usize;
                                m &= m - 1;
                                if let Some(h) = locate(n) {
                                    table.rows.extend(holds(n).iter().map(|&(_, var, leaf)| (var, leaf, h)));
                                    continue;
                                }
                                // held nowhere: recomputed from its operand where that is located
                                let Some(&Some((s, op, ty, imm))) = calc_of.get(n) else { continue };
                                let calc = |base| Calc { op, bits: ty.bits, signed: ty.signed, imm, base };
                                let h = match locate(s as usize) {
                                    Some(Home::Reg(r)) => Home::Calc(calc(Base::Reg(r))),
                                    Some(Home::Fp(d)) => Home::Calc(calc(Base::Fp(d))),
                                    Some(Home::CallReg(r)) => Home::Calc(calc(Base::CallReg(r))),
                                    Some(Home::Const(k)) => Home::Const(op.eval(ty.bits, ty.signed, imm, k as u64) as i64),
                                    Some(Home::Flt(_) | Home::Calc(_)) | None => continue,
                                };
                                calc_rows.extend(holds(n).iter().map(|&(_, var, leaf)| (var, leaf, h)));
                            }
                        }
                        // one home per leaf (values of one copy class hold the same value; a
                        // value held somewhere before one recomputed)
                        table.rows.extend_from_slice(&calc_rows);
                        table.rows[first_row..].sort_by_key(|r| (r.0, r.1));
                        let mut kept = first_row;
                        for k in first_row..table.rows.len() {
                            let r = table.rows[k];
                            if kept == first_row || (table.rows[kept - 1].0, table.rows[kept - 1].1) != (r.0, r.1) {
                                table.rows[kept] = r;
                                kept += 1;
                            }
                        }
                        table.rows.truncate(kept);
                        table.sites.push((ret, first_row as u32, kept as u32));
                    }
                    // a call clobbers the caller-saved registers
                    for w in 0..hit_regs.len() {
                        hit_regs[w] |= call_hits[w];
                    }
                }
                // what this instruction writes: its results' homes; a value defined is no longer
                // the one held on entry
                for_defs(&f.ops, inst, |d| {
                    if let Some(i) = tracked(d) {
                        clr(&mut held, i);
                    }
                    match al.loc.get(d.0 as usize) {
                        Some(Loc::Reg(r)) => set(&mut hit_regs, *r as u32),
                        Some(Loc::Flt(x)) => set(&mut hit_flt, *x as u32),
                        Some(Loc::Stack(o)) => hit(&mut hit_mem, (fr.spill_fp)(*o)),
                        _ => {}
                    }
                });
            }
        }
        table.sites.sort_unstable_by_key(|s| s.0);
    }
    finish(f, al, table)
}

/// Per block (`words` words each), the tracked values live at its end: backward liveness,
/// swept in postorder (a block after its successors, so a function without loops is done in
/// one sweep and a loop nest in about its depth + 2).
fn tracked_live_out(f: &Func, words: usize, tracked: impl Fn(VReg) -> Option<u32>) -> Vec<u64> {
    let nb = f.blocks.len();
    let mut live_out = vec![0u64; nb * words];
    // (one block without a successor: nothing is live at its end)
    if nb == 1 && f.blocks[0].term.succs(&f.ops).next().is_none() {
        return live_out;
    }
    // per block: upward-exposed uses and definitions of the tracked values
    let mut gen = vec![0u64; nb * words];
    let mut kill = vec![0u64; nb * words];
    let mut uses = Vec::new();
    for (b, blk) in f.blocks.iter().enumerate() {
        let (g, k) = (&mut gen[b * words..(b + 1) * words], &mut kill[b * words..(b + 1) * words]);
        term_uses(&f.ops, &blk.term, &mut uses);
        for u in &uses {
            if let Some(i) = tracked(*u) {
                g[(i / 64) as usize] |= 1 << (i % 64);
            }
        }
        for inst in blk.insts.iter().rev() {
            for_defs(&f.ops, inst, |d| {
                if let Some(i) = tracked(d) {
                    k[(i / 64) as usize] |= 1 << (i % 64);
                    g[(i / 64) as usize] &= !(1 << (i % 64));
                }
            });
            for_uses(&f.ops, inst, |u| {
                if let Some(i) = tracked(u) {
                    g[(i / 64) as usize] |= 1 << (i % 64);
                }
            });
        }
    }
    // nothing is read in a block before it is defined there: nothing is live between blocks
    if gen.iter().all(|w| *w == 0) {
        return live_out;
    }
    let order = crate::frame::block_rpo(f);
    let mut live_in = gen.clone();
    let mut done = vec![false; nb];
    // a successor not yet swept when its predecessor is: a loop, so sweep until nothing changes
    let mut again = false;
    let mut first = true;
    loop {
        let mut changed = false;
        for &b in order.iter().rev() {
            let b = b as usize;
            let at = b * words;
            for w in 0..words {
                live_out[at + w] = 0;
            }
            for s in f.blocks[b].term.succs(&f.ops) {
                let s = s as usize;
                again |= first && !done[s];
                for w in 0..words {
                    live_out[at + w] |= live_in[s * words + w];
                }
            }
            done[b] = true;
            for w in 0..words {
                let n = gen[at + w] | (live_out[at + w] & !kill[at + w]);
                if n != live_in[at + w] {
                    live_in[at + w] = n;
                    changed = true;
                }
            }
        }
        first = false;
        if !changed || !again {
            return live_out;
        }
    }
}

/// A table as `build` collects it: every site's leaves in one list, a site (return offset,
/// first leaf, end).
struct Built {
    vars: Vec<Var>,
    rows: Vec<(u32, u32, Home)>,
    sites: Vec<(u32, u32, u32)>,
}

impl Built {
    fn new(vars: Vec<Var>) -> Built {
        Built { vars, rows: Vec::new(), sites: Vec::new() }
    }
}

/// The table as encoded: only what a stop can show.
fn finish(f: &Func, al: &Alloc, mut table: Built) -> Vec<u8> {
    // only what a stop can show: variables located somewhere (a site, a constant, a frame
    // slot) and the sites that locate something; a variable left out reads as optimised out
    let mut used = vec![false; table.vars.len()];
    for r in &table.rows {
        used[r.0 as usize] = true;
    }
    for (k, v) in table.vars.iter().enumerate() {
        used[k] |= !v.consts.is_empty() || matches!(v.kind, VarKind::Frame(_) | VarKind::Shared);
    }
    let mut renum = vec![u32::MAX; table.vars.len()];
    let mut kept = 0u32;
    for (k, u) in used.iter().enumerate() {
        if *u {
            renum[k] = kept;
            kept += 1;
        }
    }
    let mut k = 0;
    table.vars.retain(|_| {
        k += 1;
        used[k - 1]
    });
    table.sites.retain(|s| s.1 != s.2);
    for r in table.rows.iter_mut() {
        r.0 = renum[r.0 as usize];
    }
    if table.vars.is_empty() {
        return Vec::new();
    }
    let rows = &table.rows;
    let sites = table.sites.iter().map(|&(ret, a, z)| (ret, &rows[a as usize..z as usize]));
    static TRACE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    if let Some(w) = TRACE.get_or_init(|| std::env::var("RELAX_VARS_TRACE").ok()) {
        if f.name().contains(w.as_str()) {
            let shown = Table { vars: table.vars.clone(), sites: sites.clone().map(|(ret, row)| (ret, row.to_vec())).collect() };
            eprintln!("=== vars {}\ndbg {:?}\nloc {:?}\ntable {:?}\n{}", f.name(), f.aux().dbg, f.aux().dbg.iter().flat_map(|d| match &d.loc { DbgLoc::Regs(r) => r.clone(), _ => Vec::new() }).filter(|v| *v != DBG_NONE).map(|v| (v.0, al.loc[v.0 as usize], al.remat[v.0 as usize])).collect::<Vec<_>>(), shown, f.dump());
        }
    }
    encode_sites(&table.vars, table.sites.len(), sites)
}

/// Where tracked value `v` is while a call (whose saves are `saves`) runs: `across` it lives
/// on after the call (its save slot, a callee-saved register, its spill slot); else the call
/// is its last use and only a callee-saved register still holds it for sure (a spill slot's
/// storage may go to another value once it is dead).
#[allow(clippy::too_many_arguments)]
fn home(f: &Func, al: &Alloc, fr: &Frame, saves: Option<Run<'_, (VReg, i32)>>, skipped: &[u32], v: u32, across: bool) -> Option<Home> {
    if across {
        if let Some(&(_, off)) = saves.and_then(|s| s.iter().find(|x| x.0 .0 == v)) {
            return Some(Home::Fp((fr.spill_fp)(off)));
        }
    }
    let vec = f.vregs[v as usize].cls().is_vec();
    match al.loc[v as usize] {
        Loc::Reg(r) if fr.callee_int.contains(&r) => return Some(Home::Reg(r)),
        Loc::Flt(x) if !vec && fr.callee_flt.contains(&x) => return Some(Home::Flt(x)),
        Loc::Stack(o) if across && skipped.binary_search(&v).is_err() => return Some(Home::Fp((fr.spill_fp)(o))),
        _ => {}
    }
    match al.remat.get(v as usize) {
        Some(Remat::Const(k)) => Some(Home::Const(*k)),
        Some(Remat::FConst(bits, _)) => Some(Home::Const(*bits as i64)),
        _ => None,
    }
}

/// The home of a value held on entry to a block (live at the end of every predecessor), when
/// it is one a stop can read: a callee-saved register, its spill slot, a recomputed constant.
fn held_home(f: &Func, al: &Alloc, fr: &Frame, skipped: &[u32], v: u32) -> Option<Home> {
    let vec = f.vregs[v as usize].cls().is_vec();
    match al.loc[v as usize] {
        Loc::Reg(r) if fr.callee_int.contains(&r) => Some(Home::Reg(r)),
        Loc::Flt(x) if !vec && fr.callee_flt.contains(&x) => Some(Home::Flt(x)),
        Loc::Stack(o) if skipped.binary_search(&v).is_err() => Some(Home::Fp((fr.spill_fp)(o))),
        _ => match al.remat.get(v as usize) {
            Some(Remat::Const(k)) => Some(Home::Const(*k)),
            Some(Remat::FConst(bits, _)) => Some(Home::Const(*bits as i64)),
            _ => None,
        },
    }
}

// ------------------------------------------------------------------ encoding

fn put(b: &mut Vec<u8>, mut x: u64) {
    loop {
        if x < 0x80 {
            b.push(x as u8);
            return;
        }
        b.push((x as u8 & 0x7f) | 0x80);
        x >>= 7;
    }
}

fn put_s(b: &mut Vec<u8>, x: i64) {
    put(b, ((x << 1) ^ (x >> 63)) as u64);
}

// A home is one byte, tag in the top three bits: Reg / Flt / CallReg with the register number
// (< 32), Fp and Const followed by the zigzag value, Calc with its op (`CalcOp::ALL` index)
// followed by the width (bit 7: signed), the zigzag constant and the operand's home.
const H_REG: u8 = 0x00;
const H_FLT: u8 = 0x20;
const H_CALL: u8 = 0x40;
const H_FP: u8 = 0x60;
const H_CONST: u8 = 0x80;
const H_CALC: u8 = 0xa0;

fn put_home(b: &mut Vec<u8>, h: Home) {
    match h {
        Home::Reg(r) => b.push(H_REG | (r & 0x1f)),
        Home::Flt(r) => b.push(H_FLT | (r & 0x1f)),
        Home::CallReg(r) => b.push(H_CALL | (r & 0x1f)),
        Home::Fp(d) => {
            b.push(H_FP);
            put_s(b, d as i64);
        }
        Home::Const(k) => {
            b.push(H_CONST);
            put_s(b, k);
        }
        Home::Calc(c) => {
            b.push(H_CALC | CalcOp::ALL.iter().position(|o| *o == c.op).unwrap_or(0) as u8);
            put(b, c.bits as u64 | (c.signed as u64) << 7);
            put_s(b, c.imm);
            put_home(b, c.base.home());
        }
    }
}

/// The table's bytes: the variables (context, local, then one byte: kind in bits 0..1, a Regs
/// variable's leaf count - 1 in bits 3.., bit 2 = constant leaves follow), then per call site
/// that locates something its return offset (delta) and its located leaves (0: the same as the
/// previous site's), each (variable << 2 | leaf, leaf 3 = the leaf follows) and its home.
pub fn encode(t: &Table) -> Vec<u8> {
    encode_sites(&t.vars, t.sites.len(), t.sites.iter().map(|(ret, row)| (*ret, row.as_slice())))
}

/// `encode` of variables and `n` sites, each (return offset, located leaves).
fn encode_sites<'a>(vars: &[Var], n: usize, sites: impl Iterator<Item = (u32, &'a [(u32, u32, Home)])>) -> Vec<u8> {
    let mut b = Vec::new();
    put(&mut b, vars.len() as u64);
    for v in vars {
        put(&mut b, v.ctx as u64);
        put(&mut b, v.local as u64);
        match v.kind {
            VarKind::Regs(n) => {
                put(&mut b, (n.saturating_sub(1) as u64) << 3 | (!v.consts.is_empty() as u64) << 2);
                if !v.consts.is_empty() {
                    put(&mut b, v.consts.len() as u64);
                    for &(leaf, k) in &v.consts {
                        put(&mut b, leaf as u64);
                        put_s(&mut b, k);
                    }
                }
            }
            VarKind::Frame(d) => {
                put(&mut b, 1);
                put_s(&mut b, d as i64);
            }
            VarKind::Shared => put(&mut b, 2),
            VarKind::Mem(o) => {
                put(&mut b, 3);
                put_s(&mut b, o as i64);
            }
        }
    }
    put(&mut b, n as u64);
    let mut prev_ret = 0u32;
    let mut prev: Option<&[(u32, u32, Home)]> = None;
    for (ret, row) in sites {
        put(&mut b, (ret - prev_ret) as u64);
        prev_ret = ret;
        if prev == Some(row) {
            put(&mut b, 0);
            continue;
        }
        put(&mut b, row.len() as u64 + 1);
        for &(var, leaf, h) in row {
            put(&mut b, (var as u64) << 2 | leaf.min(3) as u64);
            if leaf >= 3 {
                put(&mut b, leaf as u64);
            }
            put_home(&mut b, h);
        }
        prev = Some(row);
    }
    // Keep the variable payload compact through cache reads, map installation
    // and position lookups. Only inspection of locals needs the actual table.
    relax_base::lz4::pack_tail(&mut b, 0, &PACKED_LOCALS);
    b
}

// A noncanonical encoding of one cannot begin a plain table (variable count).
// The joined function envelope uses the distinct noncanonical zero.
const PACKED_LOCALS: [u8; 2] = [0x81, 0];

struct Rd<'a> {
    b: &'a [u8],
    i: usize,
}

impl Rd<'_> {
    fn u(&mut self) -> Option<u64> {
        let mut x = 0u64;
        let mut sh = 0;
        loop {
            let c = *self.b.get(self.i)?;
            self.i += 1;
            if sh < 64 {
                x |= ((c & 0x7f) as u64) << sh;
            }
            if c < 0x80 {
                return Some(x);
            }
            sh += 7;
        }
    }
    fn s(&mut self) -> Option<i64> {
        let z = self.u()?;
        Some(((z >> 1) as i64) ^ -((z & 1) as i64))
    }
    fn home(&mut self) -> Option<Home> {
        let hb = *self.b.get(self.i)?;
        self.i += 1;
        Some(match hb & 0xe0 {
            H_REG => Home::Reg(hb & 0x1f),
            H_FLT => Home::Flt(hb & 0x1f),
            H_CALL => Home::CallReg(hb & 0x1f),
            H_FP => Home::Fp(self.s()? as i32),
            H_CONST => Home::Const(self.s()?),
            H_CALC => {
                let op = *CalcOp::ALL.get((hb & 0x1f) as usize)?;
                let ty = self.u()?;
                let imm = self.s()?;
                let base = match self.home()? {
                    Home::Reg(r) => Base::Reg(r),
                    Home::Fp(d) => Base::Fp(d),
                    Home::CallReg(r) => Base::CallReg(r),
                    _ => return None,
                };
                Home::Calc(Calc { op, bits: (ty & 0x7f) as u8, signed: ty & 0x80 != 0, imm, base })
            }
            _ => return None,
        })
    }
}

/// The table encoded in `b` (`encode`'s); None when it does not parse.
pub fn decode(b: &[u8]) -> Option<Table> {
    let unpacked;
    let b = if let Some(frame) = b.strip_prefix(&PACKED_LOCALS) {
        unpacked = relax_base::lz4::decompress_framed(frame, u32::MAX as usize)?;
        &unpacked[..]
    } else { b };
    let mut r = Rd { b, i: 0 };
    let nv = r.u()? as usize;
    let mut vars = Vec::with_capacity(nv.min(4096));
    for _ in 0..nv {
        let ctx = r.u()? as u16;
        let local = r.u()? as u32;
        let mut consts = Vec::new();
        let k = r.u()?;
        let kind = match k & 3 {
            0 => {
                if k & 4 != 0 {
                    for _ in 0..r.u()?.min(4096) {
                        consts.push((r.u()? as u32, r.s()?));
                    }
                }
                VarKind::Regs((k >> 3) as u32 + 1)
            }
            1 => VarKind::Frame(r.s()? as i32),
            2 => VarKind::Shared,
            _ => VarKind::Mem(r.s()? as i32),
        };
        vars.push(Var { ctx, local, kind, consts });
    }
    let ns = r.u()? as usize;
    let mut sites: Vec<(u32, Vec<(u32, u32, Home)>)> = Vec::with_capacity(ns.min(65536));
    let mut ret = 0u32;
    for _ in 0..ns {
        ret = ret.checked_add(r.u()? as u32)?;
        let n = r.u()? as usize;
        let row = if n == 0 {
            sites.last().map(|s| s.1.clone()).unwrap_or_default()
        } else {
            let mut row = Vec::with_capacity((n - 1).min(4096));
            for _ in 0..n - 1 {
                let vl = r.u()?;
                let var = (vl >> 2) as u32;
                let leaf = if vl & 3 == 3 { r.u()? as u32 } else { (vl & 3) as u32 };
                row.push((var, leaf, r.home()?));
            }
            row
        };
        sites.push((ret, row));
    }
    Some(Table { vars, sites })
}

/// The pc-map entries carrying table bytes `b` (at `PC_VARS`, four bytes per entry after one
/// holding the length; positions in file `file`, so a cache translates them as any other and
/// the bytes, their low 32 bits, stay as they are). The compiler's PcMap stores the chunks as
/// the bytes themselves after the length entry.
pub fn pc_entries(b: &[u8], file: u32) -> Vec<(u32, u64)> {
    if b.is_empty() {
        return Vec::new();
    }
    let hi = (file as u64 & 0xffff) << 32;
    let mut v = Vec::with_capacity(1 + (b.len() + 3) / 4);
    v.push((PC_VARS, hi | b.len() as u64));
    for c in b.chunks(4) {
        let mut w = [0u8; 4];
        w[..c.len()].copy_from_slice(c);
        v.push((PC_VARS, hi | u32::from_le_bytes(w) as u64));
    }
    v
}

/// The table bytes in a pc map's entries (`pc_entries`), in map order; empty when it has none.
pub fn from_pc_entries(entries: impl Iterator<Item = (u32, u64)>) -> Vec<u8> {
    let mut len = None;
    let mut b = Vec::new();
    for (o, p) in entries {
        if o != PC_VARS {
            continue;
        }
        match len {
            None => len = Some(p as u32 as usize),
            Some(_) => b.extend_from_slice(&(p as u32).to_le_bytes()),
        }
    }
    b.truncate(len.unwrap_or(0));
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_locals_stay_compressed_through_pc_entries() {
        let t = Table {
            vars: vec![Var { ctx: 0, local: 5, kind: VarKind::Regs(1), consts: vec![] }],
            sites: (1..=512).map(|i| (4 * i, vec![(0, 0, Home::Reg((i % 5) as u8))])).collect(),
        };
        let b = encode(&t);
        let frame = b.strip_prefix(&PACKED_LOCALS).unwrap();
        let plain = relax_base::lz4::decompress_framed(frame, u32::MAX as usize).unwrap();
        assert!(b.len() < plain.len());
        assert_eq!(decode(&plain), Some(t.clone()));
        let bytes = from_pc_entries(pc_entries(&b, 3).into_iter());
        let (table, off) = crate::rir::part_local_table(&bytes, 20).unwrap();
        assert_eq!(off, 20);
        assert_eq!(decode(table), Some(t));
        assert_eq!(decode(&b[..b.len() - 1]), None);
        assert_eq!(decode(&PACKED_LOCALS), None);
    }

    #[test]
    fn table_round_trips_through_pc_entries() {
        let t = Table {
            vars: vec![
                Var { ctx: 0, local: 3, kind: VarKind::Regs(2), consts: vec![(1, -7)] },
                Var { ctx: 1, local: 0, kind: VarKind::Frame(-48), consts: Vec::new() },
                Var { ctx: 2, local: 7, kind: VarKind::Shared, consts: Vec::new() },
                Var { ctx: 0, local: 1, kind: VarKind::Mem(8), consts: Vec::new() },
            ],
            sites: vec![
                (12, vec![(0, 0, Home::Reg(19)), (0, 1, Home::Fp(-24)), (3, 0, Home::Const(-5))]),
                (40, vec![(0, 0, Home::Reg(19)), (0, 1, Home::Fp(-24)), (3, 0, Home::Const(-5))]),
                (64, vec![(0, 0, Home::Calc(Calc { op: CalcOp::Shr, bits: 32, signed: true, imm: 3, base: Base::Fp(-16) })), (0, 1, Home::Flt(8)), (3, 0, Home::CallReg(2))]),
                (90, vec![]),
            ],
        };
        let b = encode(&t);
        let e = pc_entries(&b, 7);
        assert!(e.iter().all(|x| x.0 == PC_VARS && (x.1 >> 32) == 7));
        // a lookup map: real entries first, the inline stack's after
        let mut all = vec![(0u32, 1u64), (8, 2)];
        all.extend(e);
        all.push((u32::MAX, 5));
        let back = from_pc_entries(all.into_iter());
        assert_eq!(back, b);
        assert_eq!(decode(&back), Some(t));
    }

    #[test]
    fn a_calc_recomputes_at_its_width() {
        let c = |op, signed, imm| Calc { op, bits: 32, signed, imm, base: Base::Reg(15) };
        assert_eq!(c(CalcOp::Shl, false, 1).apply(3001) as u32, 6002);
        assert_eq!(c(CalcOp::Mul, false, 3).apply(0xdead_0000_0000_0001) as u32, 3);
        // a right shift reads only the width (bits above it are whatever the register held)
        assert_eq!(c(CalcOp::Shr, true, 2).apply(0x1234_5678_ffff_fff0) as u32, 0xffff_fffc);
        assert_eq!(c(CalcOp::Shr, false, 2).apply(0x1234_5678_ffff_fff0) as u32, 0x3fff_fffc);
        assert_eq!(c(CalcOp::Sub, false, 5).apply(2) as u32, u32::MAX - 2);
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&STATS, [const { std::sync::atomic::AtomicU64::new(0) }; 5]);
}

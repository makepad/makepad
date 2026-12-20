//! Optimisation remarks the back end records for an O3 build (makepad inspect `remarks`, `asm`):
//! which values the register allocator kept in stack slots and the circumstances -- how many calls
//! their range spans (caller-saved registers do not survive a call), how many values of their
//! class held registers where they start (pressure), how often they are used; which loads LICM
//! moved out of a loop or left in it and why; which bounds checks loop versioning and value ranges
//! removed or kept and why; how far the vectorisers got. Side metadata only: nothing here changes
//! an instruction, a register or a slot.
//!
//! The front end turns the sink on around one build on its thread (`begin` / `take`); with it off
//! (every other build) every `note_*` returns at once, and the passes test `on()` before they
//! gather anything for one.

use crate::regalloc::{Alloc, Loc};
use crate::rir::*;
use std::cell::RefCell;

/// One value the allocator spilled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpillRemark {
    /// source position of its definition (0: a parameter / block entry value)
    pub pos: u64,
    /// float / vector class (else integer)
    pub flt: bool,
    /// uses of the value
    pub uses: u32,
    /// calls inside its live range
    pub calls: u32,
    /// values of its class in registers live where it starts
    pub pressure: u32,
    /// positions its range spans (allocator positions: two per instruction)
    pub span: u32,
}

/// A loop a vectoriser looked at and how far it got: `stage` is the last check it passed (each
/// pass names its stages, `LoopRemark::describe`); `done`: it was vectorised.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoopRemark {
    /// source position of the loop's head (its first instruction, else its terminator)
    pub pos: u64,
    pub pass: &'static str,
    pub stage: u8,
    pub done: bool,
    /// The failed check, or empty when no refusal was recorded.
    pub reason: &'static str,
}

/// Why LICM left a load in its loop, or that it moved it out (`Hoisted`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LicmReason {
    /// moved to the loop's preheader
    Hoisted,
    /// no block can take hoisted code: an entry into the header is a switch case or an invoke's
    /// normal edge, or the header is the function's entry
    NoPreheader,
    /// the base is no noalias param (or noalias is off), and the loop writes memory
    MissingNoalias,
    /// the load reaches outside the bytes the base is known dereferenceable for
    NotDereferenceable,
    /// the param was handed to a call that may keep it (before or in the loop), and the loop writes
    /// through a loaded pointer or calls a writer
    ParamCaptured,
    /// the loop writes the param's memory or hands it to a call, or stores through a pointer of
    /// unknown root, or orders memory (atomics, fences)
    NoaliasClobbered,
    /// a stack slot whose address escapes, or that the loop writes
    SlotEscapedOrWritten,
}

impl LicmReason {
    /// The stable tag (JSON `reason`).
    pub fn code(self) -> &'static str {
        match self {
            Self::Hoisted => "hoisted",
            Self::NoPreheader => "no_preheader",
            Self::MissingNoalias => "missing_noalias",
            Self::NotDereferenceable => "not_dereferenceable",
            Self::ParamCaptured => "param_captured",
            Self::NoaliasClobbered => "noalias_clobbered",
            Self::SlotEscapedOrWritten => "slot_escaped_or_written",
        }
    }

    /// The reason in words.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Hoisted => "hoisted out of the loop",
            Self::NoPreheader => "nothing hoists: an entry into the loop is a switch case or an invoke's normal edge (or the loop heads the fn)",
            Self::MissingNoalias => "stays: its base is no noalias param and the loop writes memory",
            Self::NotDereferenceable => "stays: it reads outside the bytes its base is known dereferenceable for",
            Self::ParamCaptured => "stays: the param went to a call that may keep it, and the loop writes through loaded pointers or calls a writer",
            Self::NoaliasClobbered => "stays: the loop writes the param's memory, hands it to a call, or writes memory of unknown root",
            Self::SlotEscapedOrWritten => "stays: its stack slot's address escapes or the loop writes the slot",
        }
    }
}

/// One LICM decision about a load whose address does not change in the loop (or, for
/// `NoPreheader`, about the loop).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LicmRemark {
    /// source position of the load (the loop's head for `NoPreheader`)
    pub pos: u64,
    /// source position of the loop's head (`loop_pos`)
    pub loop_pos: u64,
    pub reason: LicmReason,
    /// source position of what blocked it when known (the capturing call, the clobbering store or
    /// call, the loop's first write), else 0
    pub blocker_pos: u64,
}

impl LicmRemark {
    pub fn hoisted(&self) -> bool {
        self.reason == LicmReason::Hoisted
    }
}

/// What became of a bounds check (a compare whose failing branch ends in a panic), or why a loop
/// with bounds checks got no check-free clone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum BceReason {
    /// ranges-bce: the value ranges prove it always passes; removed
    Eliminated,
    /// version-bce: the loop's check-free clone drops it, under a guard in front of the loop (the
    /// original loop, which keeps it, runs when the guard fails)
    VersionedFastLoop,
    /// version-bce: the fn's versioned loops reached the per-fn cap
    MaxLoopsCap,
    /// version-bce: the loop has more blocks or instructions than a clone may copy
    LoopTooLarge,
    /// version-bce: a call, invoke, switch or resume in the loop
    CallOrInvokeInLoop,
    /// version-bce: no counter `i < n; i += step` with a usable increment
    NotCountedLoop,
    /// version-bce: the length is defined in the loop (it may change between iterations)
    VariantBound,
    /// version-bce: the index is not the counter plus loop-invariant terms
    NonLinearIndex,
    /// ranges-bce: the value ranges do not prove it
    UnprovenRange,
}

impl BceReason {
    /// The stable tag (JSON `reason`).
    pub fn code(self) -> &'static str {
        match self {
            Self::Eliminated => "eliminated",
            Self::VersionedFastLoop => "versioned_fast_loop",
            Self::MaxLoopsCap => "max_loops_cap",
            Self::LoopTooLarge => "loop_too_large",
            Self::CallOrInvokeInLoop => "call_or_invoke_in_loop",
            Self::NotCountedLoop => "not_counted_loop",
            Self::VariantBound => "variant_bound",
            Self::NonLinearIndex => "non_linear_index",
            Self::UnprovenRange => "unproven_range",
        }
    }

    /// The pass that decided: `ranges-bce` (value ranges) or `version-bce` (loop versioning).
    pub fn pass(self) -> &'static str {
        match self {
            Self::Eliminated | Self::UnprovenRange => "ranges-bce",
            _ => "version-bce",
        }
    }

    /// The check is gone (from the clone, for a versioned loop).
    pub fn eliminated(self) -> bool {
        matches!(self, Self::Eliminated | Self::VersionedFastLoop)
    }

    /// The reason in words.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Eliminated => "removed: the value ranges prove it passes",
            Self::VersionedFastLoop => "removed from the loop's check-free clone (a guard in front picks it; the original keeps the check)",
            Self::MaxLoopsCap => "kept: the fn reached its cap of versioned loops",
            Self::LoopTooLarge => "kept: the loop is too large to clone",
            Self::CallOrInvokeInLoop => "kept: the loop calls (or has an invoke, switch or resume)",
            Self::NotCountedLoop => "kept: no counted loop variable (i < n; i += step)",
            Self::VariantBound => "kept: the length is defined in the loop",
            Self::NonLinearIndex => "kept: the index is not the counter plus loop-invariant terms",
            Self::UnprovenRange => "kept: the value ranges do not prove it",
        }
    }
}

/// One bounds-check decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BceRemark {
    /// source position of the check's compare (the loop's head for a loop-level refusal)
    pub pos: u64,
    /// source position of the head of the innermost loop holding it (0: in no loop)
    pub loop_pos: u64,
    pub reason: BceReason,
}

/// What one build recorded.
#[derive(Default, Debug)]
pub struct Remarks {
    pub spills: Vec<SpillRemark>,
    pub loops: Vec<LoopRemark>,
    pub licm: Vec<LicmRemark>,
    pub bce: Vec<BceRemark>,
}

impl Remarks {
    /// One record per (position, loop, reason), the latest look winning: passes run several
    /// rounds and look at the same load or check again. A later hoist supersedes earlier refusals
    /// of the same load, a later removal earlier keeps of the same pass's check (the number of
    /// records stays bounded by the sites, never by a cap).
    fn settle(&mut self) {
        use relax_base::fxhash::HashSet;
        fn latest<T: Copy, K: std::hash::Hash + Eq, W: std::hash::Hash + Eq>(v: &mut Vec<T>, key: impl Fn(&T) -> K, win: impl Fn(&T) -> Option<W>, lost: impl Fn(&T) -> Option<W>) {
            let (mut seen, mut won) = (HashSet::default(), HashSet::default());
            let mut out: Vec<T> = Vec::with_capacity(v.len());
            for r in v.iter().rev() {
                if !seen.insert(key(r)) || lost(r).is_some_and(|w| won.contains(&w)) {
                    continue;
                }
                if let Some(w) = win(r) {
                    won.insert(w);
                }
                out.push(*r);
            }
            out.reverse();
            *v = out;
        }
        latest(&mut self.licm, |r| (r.pos, r.loop_pos, r.reason), |r| r.hoisted().then_some((r.pos, r.loop_pos)), |r| (!r.hoisted()).then_some((r.pos, r.loop_pos)));
        latest(&mut self.bce, |r| (r.pos, r.loop_pos, r.reason), |r| r.reason.eliminated().then_some((r.pos, r.loop_pos, r.reason.pass())), |r| (!r.reason.eliminated()).then_some((r.pos, r.loop_pos, r.reason.pass())));
    }
}

thread_local! {
    static SINK: RefCell<Option<Remarks>> = const { RefCell::new(None) };
}

/// Collecting for one build on this thread; dropping it without `take` stops collecting.
pub struct Collect(());

impl Drop for Collect {
    fn drop(&mut self) {
        SINK.with(|s| *s.borrow_mut() = None);
    }
}

/// Starts collecting remarks for the build that follows on this thread (its optimisation and
/// its code generation).
pub fn begin() -> Collect {
    SINK.with(|s| *s.borrow_mut() = Some(Remarks::default()));
    Collect(())
}

/// Stops collecting and returns what the build recorded.
pub fn take(c: Collect) -> Remarks {
    let mut r = SINK.with(|s| s.borrow_mut().take()).unwrap_or_default();
    drop(c);
    r.settle();
    r
}

/// A build on this thread collects remarks: a pass gathers what a `note_*` takes only then.
pub fn on() -> bool {
    SINK.with(|s| s.borrow().is_some())
}

/// The position remarks name loop `head` by: its first instruction's, else its terminator's.
pub fn head_pos(f: &Func, head: usize) -> u64 {
    f.blocks.get(head).map_or(0, |b| b.pos.first().copied().unwrap_or(b.term_pos))
}

/// LICM's decision about one load (or loop).
pub fn note_licm(r: LicmRemark) {
    if !on() {
        return;
    }
    SINK.with(|s| {
        if let Some(sink) = s.borrow_mut().as_mut() {
            sink.licm.push(r);
        }
    });
}

/// A bounds-check decision.
pub fn note_bce(r: BceRemark) {
    if !on() {
        return;
    }
    SINK.with(|s| {
        if let Some(sink) = s.borrow_mut().as_mut() {
            sink.bce.push(r);
        }
    });
}

/// A vectoriser starts on the loop whose head is at `pos` (a later look at the same loop by the
/// same pass replaces the earlier record).
pub fn loop_try(pass: &'static str, pos: u64) {
    if !on() {
        return;
    }
    SINK.with(|s| {
        if let Some(r) = s.borrow_mut().as_mut() {
            r.loops.retain(|l| !(l.pass == pass && l.pos == pos));
            r.loops.push(LoopRemark { pos, pass, stage: 0, done: false, reason: "" });
        }
    });
}

/// The current loop passed check `stage`.
pub fn loop_stage(stage: u8) {
    if !on() {
        return;
    }
    SINK.with(|s| {
        if let Some(l) = s.borrow_mut().as_mut().and_then(|r| r.loops.last_mut()) {
            l.stage = l.stage.max(stage);
        }
    });
}

/// The current loop failed this check; a folded attempt replaces the earlier reason.
pub fn loop_refuse(reason: &'static str) {
    if !on() {
        return;
    }
    SINK.with(|s| {
        if let Some(l) = s.borrow_mut().as_mut().and_then(|r| r.loops.last_mut()) {
            l.reason = reason;
        }
    });
}

/// The current loop was vectorised.
pub fn loop_done() {
    if !on() {
        return;
    }
    SINK.with(|s| {
        if let Some(l) = s.borrow_mut().as_mut().and_then(|r| r.loops.last_mut()) {
            l.done = true;
        }
    });
}

impl LoopRemark {
    /// The pass and, when it gave up, the first check the loop failed.
    pub fn describe(&self) -> String {
        if self.done {
            return format!("{}: vectorised", self.pass);
        }
        let why = match (self.pass, self.stage) {
            ("stream-map", 0) => "not a single linear cycle (one entry, guards that exit, the back edge after the store) with one definition per value",
            ("stream-map", 1) => "the body has an operation or address it does not widen (u8 / f32 / i32 element loads and one store at stream positions, lane-wise ops, loop-invariant scalars)",
            ("stream-map", 2) => "a stream does not step one element per iteration",
            ("stream-map", 3) => "the exit tests are not a down-counting length, a pointer or counter reaching an end, a counter below a bound or a null test",
            ("stream-map", 4) => "a value computed in the loop is used after it, or the store overlaps a load within one vector",
            ("reduction", 0) => "not a single-block counted loop",
            ("reduction", 1) => "no integer sum over a contiguous array in it",
            ("lane-accumulators", 0) => "no group of independent accumulators of one array",
            ("slp", 0) => "the block has no run of like float trees or adjacent field stores that packs into lanes, or packing did not make it smaller",
            _ => "a later check failed",
        };
        let mut text = format!("{}: not vectorised: {}", self.pass, why);
        if !self.reason.is_empty() {
            text.push_str(" [");
            text.push_str(self.reason);
            text.push(']');
        }
        text
    }
}

/// The finished allocation `a` of `f`: its spilled values (called by the emitters).
pub fn note_spills(f: &Func, a: &Alloc) {
    if !on() {
        return;
    }
    // the position -> (block, instruction) map and the call positions
    let nb = f.blocks.len().min(a.block_start.len());
    let mut calls: Vec<u32> = Vec::new();
    for bi in 0..nb {
        for (ii, i) in f.blocks[bi].insts.iter().enumerate() {
            if matches!(i, Inst::Call(..)) {
                calls.push(a.block_start[bi] + 2 * ii as u32 + 1);
            }
        }
    }
    calls.sort_unstable();
    let src = |p: u32| -> u64 {
        let k = a.block_start[..nb].partition_point(|&s| s <= p);
        if k == 0 {
            return 0;
        }
        let bi = k - 1;
        let ii = (p.saturating_sub(a.block_start[bi] + 1) / 2) as usize;
        f.blocks[bi].pos.get(ii).copied().unwrap_or(f.blocks[bi].term_pos)
    };
    let is_flt = |v: usize| !matches!(f.vregs.get(v), Some(Cls::I) | None);
    let mut v = Vec::new();
    for (k, l) in a.loc.iter().enumerate() {
        if !matches!(l, Loc::Stack(_)) || k >= a.start.len() || k >= a.end.len() {
            continue;
        }
        let (s, e) = (a.start[k], a.end[k]);
        if e <= s {
            continue;
        }
        let flt = is_flt(k);
        let n_calls = (calls.partition_point(|&c| c < e) - calls.partition_point(|&c| c < s)) as u32;
        let pressure = a.loc.iter().enumerate().filter(|(u, lu)| {
            let u = *u;
            u < a.start.len() && u < a.end.len() && a.start[u] <= s && s < a.end[u] && match lu {
                Loc::Reg(_) => !flt,
                Loc::Flt(_) => flt,
                _ => false,
            }
        }).count() as u32;
        v.push(SpillRemark { pos: src(s), flt, uses: a.uses.get(k).copied().unwrap_or(0), calls: n_calls, pressure, span: e - s });
    }
    SINK.with(|s| {
        if let Some(sink) = s.borrow_mut().as_mut() {
            sink.spills.extend(v);
        }
    });
}

impl SpillRemark {
    /// The likely reason's stable tag (JSON `reason`), `regs` usable registers of its class:
    /// `across_calls`, `pressure` or `heuristic`.
    pub fn why_code(&self, regs: u32) -> &'static str {
        if self.calls > 0 && self.pressure + 1 < regs {
            "across_calls"
        } else if self.pressure + 1 >= regs {
            "pressure"
        } else {
            "heuristic"
        }
    }

    /// The likely reason in words: a range across calls (no caller-saved register survives them)
    /// or register pressure where it starts.
    pub fn describe(&self, regs: u32) -> String {
        let what = if self.flt { "float/vector" } else { "integer" };
        let why = match self.why_code(regs) {
            "across_calls" => format!("its range spans {} call(s): kept in a stack slot rather than a callee-saved register", self.calls),
            "pressure" => format!("register pressure: {} {} values held registers where it starts ({} usable)", self.pressure, what, regs),
            _ => "spilled with registers free where it starts (a split/heuristic choice of the allocator)".to_string(),
        };
        format!("{} value used {}x over {} positions, {} call(s) inside; {}", what, self.uses, self.span / 2, self.calls, why)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn licm(pos: u64, reason: LicmReason) -> LicmRemark {
        LicmRemark { pos, loop_pos: 1, reason, blocker_pos: 0 }
    }

    fn bce(pos: u64, reason: BceReason) -> BceRemark {
        BceRemark { pos, loop_pos: 1, reason }
    }

    /// With no build collecting, every note returns at once and nothing reaches a later build.
    #[test]
    fn remarks_off_record_nothing() {
        assert!(!on());
        note_licm(licm(5, LicmReason::Hoisted));
        note_bce(bce(5, BceReason::UnprovenRange));
        loop_try("slp", 5);
        loop_refuse("non_contiguous");
        let r = take(begin());
        assert!(r.licm.is_empty() && r.bce.is_empty() && r.loops.is_empty() && r.spills.is_empty(), "{r:?}");
        assert!(!on(), "take ends the collection");
    }

    /// Repeated rounds leave one record per site and reason; a later hoist or removal supersedes
    /// the earlier refusals of the same site, never another pass's verdict.
    #[test]
    fn remarks_collect_licm_and_bce_once_per_site() {
        let c = begin();
        assert!(on());
        loop_try("slp", 9);
        loop_refuse("lane_mismatch");
        note_licm(licm(10, LicmReason::NoaliasClobbered));
        note_licm(licm(10, LicmReason::NoaliasClobbered));
        note_licm(licm(20, LicmReason::ParamCaptured));
        note_licm(licm(20, LicmReason::Hoisted));
        note_licm(licm(30, LicmReason::Hoisted));
        note_licm(licm(30, LicmReason::MissingNoalias));
        note_bce(bce(40, BceReason::UnprovenRange));
        note_bce(bce(40, BceReason::UnprovenRange));
        note_bce(bce(40, BceReason::VersionedFastLoop));
        note_bce(bce(50, BceReason::UnprovenRange));
        note_bce(bce(50, BceReason::Eliminated));
        let r = take(c);
        let l: Vec<(u64, LicmReason)> = r.licm.iter().map(|x| (x.pos, x.reason)).collect();
        assert_eq!(l, [(10, LicmReason::NoaliasClobbered), (20, LicmReason::Hoisted), (30, LicmReason::Hoisted), (30, LicmReason::MissingNoalias)]);
        let b: Vec<(u64, BceReason)> = r.bce.iter().map(|x| (x.pos, x.reason)).collect();
        assert_eq!(b, [(40, BceReason::UnprovenRange), (40, BceReason::VersionedFastLoop), (50, BceReason::Eliminated)]);
        assert_eq!((r.loops.len(), r.loops[0].pass, r.loops[0].reason), (1, "slp", "lane_mismatch"));
        assert_eq!(r.loops[0].describe(), "slp: not vectorised: the block has no run of like float trees or adjacent field stores that packs into lanes, or packing did not make it smaller [lane_mismatch]");
        assert_eq!((BceReason::VersionedFastLoop.pass(), BceReason::UnprovenRange.pass()), ("version-bce", "ranges-bce"));
        assert_eq!((LicmReason::NoPreheader.code(), BceReason::NonLinearIndex.code()), ("no_preheader", "non_linear_index"));
    }

    /// A build that unwinds (or drops its collection without `take`) leaves the sink off.
    #[test]
    fn remarks_sink_ends_with_a_panicking_build() {
        let r = std::panic::catch_unwind(|| {
            let _c = begin();
            note_licm(licm(1, LicmReason::Hoisted));
            panic!("the build failed");
        });
        assert!(r.is_err());
        assert!(!on(), "the unwound collection turned the sink off");
        drop(begin());
        assert!(!on());
        assert!(take(begin()).licm.is_empty(), "nothing of the dropped builds is left");
    }
}

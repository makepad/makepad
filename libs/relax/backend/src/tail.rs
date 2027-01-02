//! Sibling calls: a call in tail position becomes a jump, as LLVM's sibcall lowering does for a
//! call rustc emits right before the return (X86ISelLowering IsEligibleForTailCallOptimization,
//! AArch64ISelLowering isEligibleForTailCallOptimization; the `tail` marking of TailCallElim).
//!
//! A call is in tail position when only moves of its results lead from it to the function's
//! return of exactly those results (`returns_results`): no drop, no copy and no other code runs
//! after it. An invoked call (`Term::Invoke`) is never one -- its unwind edge runs this function's
//! cleanup -- so the order of drops and unwinding stays rustc's: a panic in the callee unwinds
//! straight into the caller's caller, which is where it went before (the plain call had no pad
//! here).
//!
//! The jump reuses the caller's frame position, so it is only made when the callee can find
//! everything where a call would put it and nothing it reaches lives in the caller's frame:
//! - every argument goes in a register of the callee's convention (no stack arguments), and the
//!   result comes back where the caller's own return puts it (the same registers, no aggregate
//!   result buffer, no narrow C result the caller's caller would read extended);
//! - both sides keep the same callee-saved registers: Relax's convention and the host C
//!   convention agree on x86-64 SysV and AAPCS64; Win64 C bodies and calls are left alone;
//! - no address in this function's frame escapes (LLVM: no alloca reaches the call) on a path
//!   that can reach the call: a slot address that is stored, returned, passed to a call that
//!   may keep it (`Func::nocapture` lists those that do not) or to inline assembly could be read
//!   by the callee. A result buffer passed to an `sret` callee as
//!   its result address does not escape (the callee only writes it, rustc marks it nocapture),
//!   but is never an argument of the tail call itself (a buffer reused as a local afterwards and
//!   passed as `&mut self` escapes like any slot); a C body with aggregate parameters rebuilt in
//!   its frame makes none.
//!
//! A function's call of itself becomes a loop before that, folds of its result included
//! (`self_loops`).
//!
//! RELAX_OPT=-tailcall: every call stays a call. RELAX_TAIL_TRACE=<fn name suffix>: why
//! a matching fn's calls in tail position stay calls.

use crate::cabi::{self, ArgPlan, PLoc, RetPlan};
use crate::rir::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arch {
    X64,
    Arm64,
}

impl Arch {
    /// argument registers of Relax's own convention (integer, float)
    fn regs(self) -> (usize, usize) {
        match self {
            Arch::X64 => (6, 8),
            Arch::Arm64 => (8, 8),
        }
    }

    /// C conventions whose callee-saved registers and scalar argument / result registers are
    /// Relax's own on this architecture
    fn c_compatible(self, t: cabi::Target) -> bool {
        match self {
            Arch::X64 => t == cabi::Target::SysV,
            Arch::Arm64 => matches!(t, cabi::Target::Darwin64 | cabi::Target::Aapcs64),
        }
    }
}

/// Per block: the index of its call made as a jump (what follows it -- moves of the results, the
/// jumps to the Ret, the Ret -- is not emitted). Empty when the function has none.
pub fn sibling_calls(options: &relax_session::Options, f: &Func, reach: &[bool], arch: Arch) -> Vec<Option<usize>> {
    // a constant's evaluation (Func::keep_frames) ends an endless recursion in a stack overflow
    // (rustc: the interpreter's frame limit); a sibling call would turn it into an endless loop
    if f.naked() || f.keep_frames() || crate::stats::opt_off(options, "-tailcall") {
        return Vec::new();
    }
    let mut cands = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] || matches!(b.term, Term::Invoke(..)) {
            continue;
        }
        // the block's last call, followed by moves only
        let Some(k) = b.insts.iter().rposition(|i| !matches!(i, Inst::Mov(..))) else { continue };
        let Some(CallRef { callee: c, rets, .. }) = f.ops.as_call(&b.insts[k]) else { continue };
        if !matches!(c, Callee::Part(_) | Callee::Asm(_) | Callee::Host(_) | Callee::CHost(..)) && returns_results(f, bi, k + 1, rets) {
            cands.push((bi, k));
        }
    }
    let trace = trace_on(f.name());
    if cands.is_empty() || !caller_ok(f, arch) {
        if trace {
            eprintln!("tail {}: {}", f.name(), if cands.is_empty() { "no call in tail position" } else { "the caller's convention" });
        }
        return Vec::new();
    }
    let targets: Vec<usize> = cands.iter().map(|c| c.0).collect();
    let Some(derived) = frame_addresses(f, reach, &targets) else {
        if trace {
            let d = frame_derived(f, reach);
            let left: Vec<Escape> = escapes(f, reach, &d, &targets).into_iter().filter(|e| !matches!(e, Escape::Arg(c, k) if f.nocapture_of(*c, *k).next().is_some())).collect();
            eprintln!("tail {}: frame addresses escape: {:?} (known: {:?})", f.name(), left, f.aux().nocapture);
        }
        return Vec::new();
    };
    let mut out = vec![None; f.blocks.len()];
    let mut any = false;
    for (bi, k) in cands {
        let Some(CallRef { callee: c, args, rets, .. }) = f.ops.as_call(&f.blocks.insts(bi)[k]) else { continue };
        if args.iter().any(|a| derived[a.0 as usize]) {
            continue;
        }
        if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c {
            if derived[v.0 as usize] {
                continue;
            }
        }
        if callee_ok(f, arch, c, args, rets) {
            assert!(!matches!(c, Callee::Part(_)), "a private part call must keep the host frame");
            out[bi] = Some(k);
            any = true;
        } else if trace {
            eprintln!("tail {}: b{} callee convention {:?}", f.name(), bi, c);
        }
    }
    if any { out } else { Vec::new() }
}

/// Whether everything from instruction `at` of block `b` on only moves the results `rets` of the
/// call before it into the values the function returns: moves, jumps through blocks of moves
/// (the join of an `if` whose arms end in calls, as rustc's MIR has it), a Ret of exactly the
/// results in order (LLVM's CodeGenPrepare dupRetToEnableTailCallOpts does the same through phis).
pub fn returns_results(f: &Func, mut b: usize, mut at: usize, rets: &[VReg]) -> bool {
    // the values holding each result (result index per vreg)
    let mut holds: Vec<(VReg, usize)> = rets.iter().enumerate().map(|(k, r)| (*r, k)).collect();
    for _ in 0..8 {
        let blk = f.blocks.at(b);
        for i in &blk.insts[at..] {
            let Inst::Mov(d, s) = i else { return false };
            let from = holds.iter().find(|x| x.0 == *s).map(|x| x.1);
            holds.retain(|x| x.0 != *d);
            if let Some(k) = from {
                holds.push((*d, k));
            }
        }
        match &blk.term {
            _ if let Some(vals) = f.ops.as_ret(&blk.term) => {
                return vals.len() == rets.len() && vals.iter().enumerate().all(|(k, v)| holds.iter().any(|x| x.0 == *v && x.1 == k));
            }
            Term::Jump(t) => {
                b = *t as usize;
                at = 0;
            }
            _ => return false,
        }
    }
    false
}

/// RELAX_TAIL_TRACE=<fn name suffix>: why a matching fn's calls in tail position stay calls.
fn trace_on(name: &str) -> bool {
    static P: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    relax_session::phase::env_once(&P, "RELAX_TAIL_TRACE").is_some_and(|p| name.ends_with(p))
}

/// The caller's own convention allows its frame to be replaced: Relax's, or a C body in a
/// compatible convention that returns no aggregate and rebuilds no aggregate parameter in its
/// frame.
fn caller_ok(f: &Func, arch: Arch) -> bool {
    let Some(sig) = &f.aux().cabi else { return true };
    if !arch.c_compatible(sig.conv.target()) || sig.ret.is_some() || sig.n_fixed != u32::MAX {
        return false;
    }
    let plan = cabi::plan(sig, sig.conv.target());
    plan.ret == RetPlan::Scalar && plan.args.iter().all(|a| !matches!(a, ArgPlan::Parts(_)))
}

fn callee_ok(f: &Func, arch: Arch, c: Callee, args: &[VReg], rets: &[VReg]) -> bool {
    match c {
        Callee::Fn(_) | Callee::Indirect(_) => {
            let (ni, nf) = arch.regs();
            let (mut i, mut fl) = (0, 0);
            for a in args {
                match f.cls(*a) {
                    Cls::I => i += 1,
                    Cls::F32 | Cls::F64 => fl += 1,
                    _ => return false,
                }
            }
            i <= ni && fl <= nf && rets_ok(f, rets)
        }
        Callee::CFn(_, sig) | Callee::CIndirect(_, sig) => {
            let sig = f.ops.csig(sig);
            if !arch.c_compatible(sig.conv.target()) || sig.ret.is_some() || sig.n_fixed != u32::MAX {
                return false;
            }
            // a narrow C result is extended by the caller after the call: the caller's caller
            // reads it so only when it is a C caller of the same result type
            if sig.ret_narrow.is_some() && f.aux().cabi.as_ref().map(|s| s.ret_narrow) != Some(sig.ret_narrow) {
                return false;
            }
            let plan = cabi::plan(sig, sig.conv.target());
            plan.stack_bytes == 0 && plan.ret == RetPlan::Scalar && plan.args.iter().all(|a| matches!(a, ArgPlan::Scalar(PLoc::Int(_) | PLoc::Flt(_), _))) && rets.len() <= 1 && rets_ok(f, rets)
        }
        _ => false,
    }
}

/// Results in registers: at most two of each class, scalars only.
fn rets_ok(f: &Func, rets: &[VReg]) -> bool {
    let (mut i, mut fl) = (0, 0);
    for r in rets {
        match f.cls(*r) {
            Cls::I => i += 1,
            Cls::F32 | Cls::F64 => fl += 1,
            _ => return false,
        }
    }
    i <= 2 && fl <= 2
}

/// Per value: it may hold an address in this function's frame (a slot address, or computed from
/// one).
pub fn frame_derived(f: &Func, reach: &[bool]) -> Vec<bool> {
    let nv = f.vregs.len();
    let mut d = vec![false; nv];
    let mut changed = true;
    while changed {
        changed = false;
        for (bi, b) in f.blocks.iter().enumerate() {
            if !reach[bi] {
                continue;
            }
            for i in b.insts {
                let from = match i {
                    Inst::SlotAddr(..) => true,
                    // a loaded value is not the address it was loaded from (an address stored in
                    // memory has escaped already)
                    Inst::Load(..) | Inst::LoadX(..) | Inst::VLoad(..) | Inst::VLoadX(..) | Inst::VMaskLoad(..) | Inst::AtomicLoad(..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..) | Inst::VGather(..) | Inst::VTbl(..) => false,
                    _ if let Some(CallRef { callee: Callee::Asm(_), .. }) = f.ops.as_call(i) => true,
                    // a callee known to return the frame address it got (Func::nocapture)
                    _ if let Some(CallRef { callee: c, args, .. }) = f.ops.as_call(i) => args.iter().enumerate().any(|(k, a)| d[a.0 as usize] && f.nocapture_of(c, k).any(|x| x.2)),
                    Inst::Cpuid(..) | Inst::Xgetbv(..) | Inst::FpEnv(..) => false,
                    _ => {
                        let mut any = false;
                        crate::regalloc::for_uses(&f.ops, i, |u| any |= d[u.0 as usize]);
                        any
                    }
                };
                if from {
                    i.defs(&f.ops, |x| {
                        if !d[x.0 as usize] {
                            d[x.0 as usize] = true;
                            changed = true;
                        }
                    });
                }
            }
        }
    }
    d
}

/// Where a frame address may outlive its use: passed as argument `k` of a call to `callee`
/// (`f.nocapture` may vouch for it), or stored / returned / passed otherwise.
#[derive(Clone, Copy, Debug)]
pub enum Escape {
    Arg(Callee, usize),
    Other,
}

/// The escapes of frame addresses (`d`) in the blocks from which a block of `targets` can be
/// reached (an escape on a path that never reaches a sibling call -- a panic, another return --
/// cannot reach its callee). A result buffer passed as an `sret` callee's result address is none.
pub fn escapes(f: &Func, reach: &[bool], d: &[bool], targets: &[usize]) -> Vec<Escape> {
    let preds = crate::regalloc::preds_of(f, reach);
    let mut live = vec![false; f.blocks.len()];
    let mut work: Vec<usize> = targets.to_vec();
    while let Some(b) = work.pop() {
        if !std::mem::replace(&mut live[b], true) {
            work.extend(preds[b].iter().map(|&p| p as usize));
        }
    }
    let mut out = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] || !live[bi] {
            continue;
        }
        for i in b.insts {
            match i {
                Inst::Store(_, _, _, s) | Inst::StoreX(_, _, _, _, _, s) | Inst::VStore(_, _, s) | Inst::VStoreX(_, _, _, _, s) | Inst::AtomicStore(_, _, _, s) | Inst::AtomicRmw(_, _, _, _, _, s) if d[s.0 as usize] => out.push(Escape::Other),
                Inst::AtomicCas(_, _, _, _, _, e, n) if d[e.0 as usize] || d[n.0 as usize] => out.push(Escape::Other),
                // (the mask as well as the stored lanes: conservatively)
                Inst::VMaskStore(_, _, s, _, m) if d[s.0 as usize] || d[m.0 as usize] => out.push(Escape::Other),
                _ if let Some(call @ CallRef { callee: c, args, .. }) = f.ops.as_call(i) => {
                    if matches!(c, Callee::Indirect(v) | Callee::CIndirect(v, _) if d[v.0 as usize]) {
                        out.push(Escape::Other);
                    }
                    let sret = matches!(c, Callee::Fn(_)) && call.sret();
                    for (k, a) in args.iter().enumerate() {
                        if d[a.0 as usize] && !(sret && k == 0) {
                            out.push(match c {
                                Callee::Fn(_) | Callee::Host(_) => Escape::Arg(c, k),
                                _ => Escape::Other,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(vals) = f.ops.as_ret(&b.term) {
            if vals.iter().any(|v| d[v.0 as usize]) {
                out.push(Escape::Other);
            }
        }
    }
    out
}

/// Per value: it may hold an address in this function's frame. None when such an address escapes
/// where it could reach one of the sibling calls in `targets` (blocks), unless `f.nocapture`
/// vouches for the call it is passed to.
pub fn frame_addresses(f: &Func, reach: &[bool], targets: &[usize]) -> Option<Vec<bool>> {
    let d = frame_derived(f, reach);
    for e in escapes(f, reach, &d, targets) {
        match e {
            Escape::Arg(c, k) if f.nocapture_of(c, k).next().is_some() => {}
            _ => return None,
        }
    }
    Some(d)
}

/// Blocks with a call in tail position as `sibling_calls` sees them before the conventions are
/// asked (also an invoke whose normal edge returns its results): where the questions whose
/// answers `f.nocapture` holds come from.
pub fn tail_shaped(f: &Func, reach: &[bool]) -> Vec<usize> {
    let mut out = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        let Some(k) = b.insts.iter().rposition(|i| !matches!(i, Inst::Mov(..))) else { continue };
        let Some(CallRef { callee: c, rets, .. }) = f.ops.as_call(&b.insts[k]) else { continue };
        if matches!(c, Callee::Part(_) | Callee::Asm(_) | Callee::Host(_) | Callee::CHost(..)) {
            continue;
        }
        let shaped = match b.term {
            Term::Invoke(n, _) => k + 1 == b.insts.len() && returns_results(f, n as usize, 0, rets),
            _ => returns_results(f, bi, k + 1, rets),
        };
        if shaped {
            out.push(bi);
        }
    }
    out
}

/// What a run of self calls has added up outside the result of the last one: `op` on `ty`.
#[derive(Clone, Copy, PartialEq)]
struct Fold {
    op: IOp,
    ty: IntTy,
}

impl Fold {
    /// `a op identity == a` for a value of `ty` as RIR holds it, extended
    fn identity(self) -> i64 {
        match self.op {
            IOp::Mul => 1,
            IOp::And if self.ty.signed || self.ty.bits == 64 => -1,
            IOp::And => (1i64 << self.ty.bits) - 1,
            _ => 0,
        }
    }
}

/// A self call whose result is returned as it is or folded into other values first.
struct SelfTail {
    block: usize,
    call: usize,
    fold: Option<Fold>,
    /// the code between the call and the return with the folds on the accumulator, which it names
    /// `ACC`; its other values are its own
    after: Vec<(Inst, u64)>,
}

/// The accumulator in `SelfTail::after`, until the function has one
const ACC: VReg = VReg(u32::MAX);
/// Instructions of the entry block copied to the loop's end at most (a leaf test); a longer one is
/// the loop's header itself
const ENTRY_COPY_MAX: usize = 8;
/// Instructions of a leaf's return kept free of the accumulator at most
const LEAF_COPY_MAX: usize = 4;

/// Self recursion in tail position as a loop (LLVM's TailCallElim): the call becomes assignments
/// of the parameters and a jump back. `return x + f(..)` is one too: an accumulator, which every
/// return adds, starts at the operation's identity and takes x before the jump. Only wrapping
/// integer operations fold (associative and commutative bit for bit); a checked one branches on
/// its result, so its call is in no tail position and panics as before.
///
/// `slot` is the function's own id. The calls are plain ones (an invoke has a cleanup to run), the
/// frame's addresses reach none of them (`frame_addresses`), and a body whose endless recursion
/// must overflow the stack keeps its calls (`Func::keep_frames`). What runs between the call and
/// the return reads no memory and cannot trap: it runs before the call's work now.
///
/// The entry's leaf test is repeated at the loop's end, and a leaf called directly returns without
/// the accumulator, so the first test still runs before the frame is made (late.rs).
/// RELAX_OPT=-selfloop: self calls stay calls.
pub fn self_loops(options: &relax_session::Options, f: &mut Func, slot: u32) -> bool {
    if f.naked() || f.keep_frames() || f.baseline() || f.aux().cabi.is_some() || f.blocks.is_empty() || crate::stats::opt_off(options, "-selfloop") {
        return false;
    }
    if !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(c), .. }) if c == slot))) {
        return false;
    }
    let reach = crate::regalloc::reachable(f);
    let mut sites: Vec<SelfTail> = (0..f.blocks.len()).filter(|&b| reach[b]).filter_map(|b| self_tail(f, b, slot)).collect();
    // one accumulator, of one operation; a narrow one must leave every returned value as it is
    let fold = sites.iter().find_map(|s| s.fold).filter(|x| {
        x.ty.bits == 64 || f.blocks.iter().zip(&reach).all(|(b, r)| !matches!(f.ops.as_ret(&b.term), Some(v) if *r && !extended(f, slot, v[0], x.ty)))
    });
    sites.retain(|s| s.fold.is_none() || s.fold == fold);
    let targets: Vec<usize> = sites.iter().map(|s| s.block).collect();
    if sites.is_empty() {
        return false;
    }
    let Some(derived) = frame_addresses(f, &reach, &targets) else { return false };
    sites.retain(|s| matches!(f.ops.as_call(&f.blocks.insts(s.block)[s.call]), Some(CallRef { args, .. }) if !args.iter().any(|a| derived[a.0 as usize])));
    if sites.is_empty() {
        return false;
    }
    let fold = sites.iter().find_map(|s| s.fold);

    // the parameters a call changes no longer are what the caller passed
    let mut changed: Vec<VReg> = Vec::new();
    for s in &sites {
        let Some(CallRef { args, .. }) = f.ops.as_call(&f.blocks.insts(s.block)[s.call]) else { unreachable!("a self call") };
        changed.extend(f.param_vregs().zip(args).filter(|(p, a)| p != *a).map(|(p, _)| p));
    }
    // (the result's address and a private copy are the caller's: they are passed on or not at all)
    if changed.iter().any(|p| f.sret() == Some(*p) || f.has(*p, OWNED)) {
        return false;
    }
    for &v in &changed {
        f.unmark(v, NOALIAS);
        f.clear_deref(v);
    }
    f.params.iter_mut().filter(|p| changed.contains(&p.vreg)).for_each(|p| p.flags &= !PARAM_WITHHELD);

    let acc = fold.map(|fold| (f.vreg(Cls::I), fold));
    let start = |f: &mut Func| {
        let mut insts = Vec::new();
        if let Some((a, fold)) = acc {
            insts.push(Inst::Iconst(a, fold.identity()));
        }
        let at = f.blocks.term_pos(0);
        let b = f.block() as usize;
        f.blocks.at_mut(b).set_insts(insts, at);
        f.blocks.set_term_pos(b, at);
        f.blocks.set_count(b, f.blocks.count(0));
        b
    };
    let nb = f.blocks.len();
    let entered = f.blocks.iter().zip(&reach).any(|(b, r)| *r && b.term.succs(&f.ops).any(|t| t == 0));
    let test = !entered && f.blocks.insts(0).len() <= ENTRY_COPY_MAX
        && matches!(f.blocks[0].term, Term::Branch(..) | Term::BranchCmp(..))
        && !f.blocks.insts(0).iter().any(|i| matches!(i, any_call!()));
    let old: Vec<Term> = f.blocks.iter().map(|b| b.term.clone()).collect();
    // every return of the loop gives the accumulator's share
    let leaves: Vec<(usize, BlockBuf)> = if test && acc.is_some() {
        old[0].succs(&f.ops).filter_map(|t| Some((t as usize, leaf_return(f, t as usize)?))).collect()
    } else {
        Vec::new()
    };
    let ends: Vec<usize> = sites.iter().map(|s| s.block).collect();
    if let Some((a, fold)) = acc {
        for b in 0..nb {
            if !reach[b] || ends.contains(&b) {
                continue;
            }
            let Some(vals) = f.ops.as_ret(&f.blocks[b].term) else { continue };
            let v = vals[0];
            let r = f.vreg(Cls::I);
            let mut blk = f.blocks.at_mut(b);
            blk.push(Inst::IBin(fold.op, fold.ty, r, v, a), blk.term_pos());
            blk.term = Term::Ret1(r);
        }
    }
    let (head, copy) = if test {
        // the entry keeps its test and goes on to the loop through the accumulator's start
        let copy = entry_copy(f, &reach);
        if acc.is_some() {
            let mut to: Vec<(u32, u32)> = Vec::new();
            for t in old[0].succs(&f.ops).collect::<Vec<_>>() {
                let n = match leaves.iter().find(|l| l.0 == t as usize) {
                    Some((_, leaf)) => {
                        let mut leaf = leaf.clone();
                        own_values(f, &mut leaf);
                        f.blocks.push(leaf);
                        f.blocks.len() - 1
                    }
                    None => {
                        let b = start(f);
                        f.blocks[b].term = Term::Jump(t);
                        b
                    }
                };
                to.push((t, n as u32));
            }
            f.blocks[0].term.map_succs(&mut f.ops, |t| to.iter().find(|x| x.0 == t).map_or(t, |x| x.1));
        }
        (0, Some(copy))
    } else {
        // the entry's code moves out of block 0, which is entered from outside only
        let b = start(f);
        for blki in 0..f.blocks.len() {
            let mut blk = f.blocks.at_mut(blki);
            blk.term.map_succs(&mut f.ops, |t| if t == 0 { b as u32 } else { t });
        }
        f.blocks.swap(0, b);
        f.blocks[0].term = Term::Jump(b as u32);
        (b, None)
    };
    for mut s in sites {
        let b = if s.block == 0 { head } else { s.block };
        let mut blk = f.blocks.at_mut(b);
        let at = blk.pos().get(s.call).unwrap_or(blk.term_pos());
        let Some(CallRef { args, .. }) = f.ops.as_call(&blk.insts()[s.call]) else { unreachable!("a self call") };
        let args = args.to_vec();
        blk.truncate(s.call);
        if let Some((a, _)) = acc {
            for (i, _) in &mut s.after {
                i.vregs_mut(&mut f.ops, |v| if *v == ACC { *v = a });
            }
        }
        for (i, p) in s.after {
            blk.push(i, p);
        }
        // the parameters take their next values at once: one that is also an argument is read first
        let moves: Vec<(VReg, VReg)> = f.params.iter().map(|p| p.vreg).zip(args).filter(|(p, a)| p != a).collect();
        let mut code = Vec::with_capacity(2 * moves.len());
        let mut late = Vec::new();
        for (k, &(p, a)) in moves.iter().enumerate() {
            if moves[..k].iter().any(|m| m.0 == a) {
                let cls = f.cls(a);
                let t = f.vreg(cls);
                code.push(Inst::Mov(t, a));
                late.push(Inst::Mov(p, t));
            } else {
                late.push(Inst::Mov(p, a));
            }
        }
        code.append(&mut late);
        let mut blk = f.blocks.at_mut(b);
        blk.extend(code, at);
        match &copy {
            Some(c) => {
                blk.extend_with(&c.insts, &c.pos);
                blk.term = c.term.clone();
                blk.set_term_pos(c.term_pos);
            }
            None => {
                blk.term = Term::Jump(head as u32);
                blk.set_term_pos(at);
            }
        }
    }
    crate::passes::compact_reachable(f);
    true
}

/// Whether v always is a value of the narrow type `ty`, extended to the register: an operation on
/// `ty` with its identity leaves it alone.
fn extended(f: &Func, slot: u32, v: VReg, ty: IntTy) -> bool {
    let fits = |bits: u32, signed: bool| (bits, signed) == (ty.bits as u32, ty.signed) || bits < ty.bits as u32 && !signed;
    let mut seen = vec![v];
    let mut k = 0;
    while let Some(&v) = seen.get(k) {
        k += 1;
        if f.params.iter().any(|p| p.vreg == v && !p.int().is_some_and(|(bytes, signed)| fits(8 * bytes as u32, signed))) {
            return false;
        }
        for i in f.blocks.iter().flat_map(|b| b.insts) {
            let mut writes = false;
            i.defs(&f.ops, |d| writes |= d == v);
            if !writes {
                continue;
            }
            match i {
                Inst::Mov(_, s) => {
                    if !seen.contains(s) {
                        seen.push(*s);
                    }
                }
                // (the results of this function: what its returns are asked for)
                _ if let Some(CallRef { callee: Callee::Fn(c), .. }) = f.ops.as_call(i) && c == slot => {}
                Inst::Iconst(_, n) if ty.bits < 64 && if ty.signed { *n == (*n << (64 - ty.bits)) >> (64 - ty.bits) } else { (*n as u64) >> ty.bits == 0 } => {}
                Inst::IBin(IOp::Add | IOp::Sub | IOp::Mul | IOp::And | IOp::Or | IOp::Xor, t, ..)
                | Inst::IBinI(IOp::Add | IOp::Sub | IOp::Mul | IOp::And | IOp::Or | IOp::Xor, t, ..) if fits(t.bits as u32, t.signed) => {}
                Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..) if ty.bits > 1 => {}
                Inst::Load(Mem::Int(n, signed), ..) if fits(8 * *n as u32, *signed) => {}
                _ => return false,
            }
        }
    }
    true
}

/// The call of block b when it is one of this function (`slot`) in tail position, folds allowed.
fn self_tail(f: &Func, b: usize, slot: u32) -> Option<SelfTail> {
    let blk = f.blocks.at(b);
    if matches!(blk.term, Term::Invoke(..)) {
        return None;
    }
    let call = blk.insts.iter().rposition(|i| matches!(i, any_call!()))?;
    let Some(CallRef { callee: Callee::Fn(c), args, rets, .. }) = f.ops.as_call(&blk.insts[call]) else { return None };
    if c != slot || args.len() != f.params.len() || rets.len() != f.rets().len() {
        return None;
    }
    if returns_results(f, b, call + 1, rets) {
        return Some(SelfTail { block: b, call, fold: None, after: Vec::new() });
    }
    let &[r] = &rets[..] else { return None };
    if f.cls(r) != Cls::I {
        return None;
    }
    // the values that are the call's result with what was folded into it
    let mut holds = vec![r];
    // and every value that needs the call to have run: only folds and moves may read one
    let mut late = vec![r];
    let mut fold: Option<Fold> = None;
    let mut after = Vec::new();
    let (mut b2, mut at) = (b, call + 1);
    for _ in 0..8 {
        let blk = f.blocks.at(b2);
        for (k, i) in blk.insts.iter().enumerate().skip(at) {
            let pos = blk.pos().get(k).unwrap_or(blk.term_pos());
            let held = |v: &VReg| holds.contains(v);
            let early = |v: &VReg| !late.contains(v);
            let (d, step) = match i {
                Inst::Mov(d, s) if held(s) => (*d, None),
                Inst::IBin(op @ (IOp::Add | IOp::Mul | IOp::And | IOp::Or | IOp::Xor), ty, d, x, y) if held(x) && early(y) || held(y) && early(x) => {
                    (*d, Some((*op, *ty, Inst::IBin(*op, *ty, ACC, ACC, if held(x) { *y } else { *x }))))
                }
                // r - x: the sum takes -x
                Inst::IBin(IOp::Sub, ty, d, x, y) if held(x) && early(y) => (*d, Some((IOp::Add, *ty, Inst::IBin(IOp::Sub, *ty, ACC, ACC, *y)))),
                Inst::IBinI(op @ (IOp::Add | IOp::Mul | IOp::And | IOp::Or | IOp::Xor), ty, d, x, n) if held(x) => {
                    (*d, Some((*op, *ty, Inst::IBinI(*op, *ty, ACC, ACC, *n))))
                }
                Inst::IBinI(IOp::Sub, ty, d, x, n) if held(x) => (*d, Some((IOp::Add, *ty, Inst::IBinI(IOp::Sub, *ty, ACC, ACC, *n)))),
                // code that reads neither the result nor memory and cannot trap
                Inst::Mov(d, _) | Inst::Iconst(d, _)
                | Inst::IBin(IOp::Add | IOp::Sub | IOp::Mul | IOp::And | IOp::Or | IOp::Xor, _, d, ..)
                | Inst::IBinI(IOp::Add | IOp::Sub | IOp::Mul | IOp::And | IOp::Or | IOp::Xor | IOp::Shl | IOp::Shr, _, d, ..) => {
                    let mut reads = false;
                    crate::regalloc::for_uses(&f.ops, i, |v| reads |= !early(&v));
                    if reads {
                        return None;
                    }
                    // (a write of an argument would change what the call got)
                    if args.contains(d) || f.is_param(*d) {
                        return None;
                    }
                    holds.retain(|h| h != d);
                    late.retain(|h| h != d);
                    after.push((i.clone(), pos));
                    continue;
                }
                _ => return None,
            };
            if args.contains(&d) || f.is_param(d) {
                return None;
            }
            if let Some((op, ty, inst)) = step {
                let this = Fold { op, ty };
                if *fold.get_or_insert(this) != this {
                    return None;
                }
                // the values before this fold are no result any more
                holds.clear();
                after.push((inst, pos));
            }
            holds.push(d);
            late.push(d);
        }
        match &blk.term {
            _ if let Some(vals) = f.ops.as_ret(&blk.term) => return (vals.len() == 1 && holds.contains(&vals[0])).then_some(SelfTail { block: b, call, fold, after }),
            Term::Jump(t) => {
                b2 = *t as usize;
                at = 0;
            }
            _ => return None,
        }
    }
    None
}

/// Block b when only moves and constants lead from it to a return: one block that does it all.
fn leaf_return(f: &Func, mut b: usize) -> Option<BlockBuf> {
    let mut out = BlockBuf { insts: Vec::new(), pos: Vec::new(), term: Term::Unreachable, term_pos: 0, count: f.blocks.count(b) };
    for _ in 0..4 {
        let blk = f.blocks.at(b);
        if out.insts.len() + blk.insts.len() > LEAF_COPY_MAX || !blk.insts.iter().all(|i| matches!(i, Inst::Mov(..) | Inst::Iconst(..))) {
            return None;
        }
        out.insts.extend_from_slice(blk.insts);
        out.pos.extend(blk.pos());
        out.term_pos = blk.term_pos();
        match &blk.term {
            any_ret!() => {
                out.term = blk.term.clone();
                return Some(out);
            }
            Term::Jump(t) => b = *t as usize,
            _ => return None,
        }
    }
    None
}

/// Gives a copied leaf (moves and constants) values of its own.
fn own_values(f: &mut Func, leaf: &mut BlockBuf) {
    let mut own: Vec<(VReg, VReg)> = Vec::new();
    let now = |own: &[(VReg, VReg)], v: VReg| own.iter().rev().find(|o| o.0 == v).map_or(v, |o| o.1);
    for i in &mut leaf.insts {
        let (Inst::Mov(d, _) | Inst::Iconst(d, _)) = *i else { unreachable!("a leaf of moves and constants") };
        if let Inst::Mov(_, s) = i {
            *s = now(&own, *s);
        }
        let cls = f.cls(d);
        let n = f.vreg(cls);
        own.push((d, n));
        if let Inst::Mov(d, _) | Inst::Iconst(d, _) = i {
            *d = n;
        }
    }
    if matches!(leaf.term, any_ret!()) {
        leaf.term.vregs_mut(&mut f.ops, |v| *v = now(&own, *v));
    }
}

/// Block 0 for the loop's end. Its constants hold already; a value only it reads is a new one, so
/// both copies' values keep one definition.
fn entry_copy(f: &mut Func, reach: &[bool]) -> BlockBuf {
    let mut c = f.blocks.at(0).to_buf();
    let constant = |i: &Inst| matches!(i, Inst::Iconst(..) | Inst::Fconst(..) | Inst::Addr(..) | Inst::FnAddr(..) | Inst::SlotAddr(..));
    // per value: its definitions, and whether another block reads or writes it
    let mut defs = vec![0u32; f.vregs.len()];
    let mut outside = vec![false; f.vregs.len()];
    for p in &f.params {
        defs[p.vreg.0 as usize] += 1;
    }
    for (b, blk) in f.blocks.iter().enumerate().filter(|(b, _)| reach[*b]) {
        for i in blk.insts {
            i.defs(&f.ops, |d| defs[d.0 as usize] += 1);
            if b != 0 {
                i.for_uses(&f.ops, |u| outside[u.0 as usize] = true);
                i.defs(&f.ops, |d| outside[d.0 as usize] = true);
            }
        }
        if b != 0 {
            let mut uses = Vec::new();
            crate::regalloc::term_uses(&f.ops, &blk.term, &mut uses);
            uses.iter().for_each(|u| outside[u.0 as usize] = true);
        }
    }
    let mut keep = Vec::with_capacity(c.insts.len());
    for i in &c.insts {
        let mut once = true;
        i.defs(&f.ops, |d| once &= defs[d.0 as usize] == 1);
        keep.push(!(constant(i) && once));
    }
    let mut k = keep.iter();
    c.insts.retain(|_| *k.next().unwrap());
    let mut k = keep.iter();
    c.pos.retain(|_| *k.next().unwrap());
    let mut own: Vec<(VReg, VReg)> = Vec::new();
    for i in &c.insts {
        i.defs(&f.ops, |d| {
            if defs[d.0 as usize] == 1 && !outside[d.0 as usize] {
                own.push((d, d));
            }
        });
    }
    for (d, n) in &mut own {
        let cls = f.cls(*d);
        *n = f.vreg(cls);
    }
    let mut rename = |v: &mut VReg| {
        if let Some(o) = own.iter().find(|o| o.0 == *v) {
            *v = o.1;
        }
    };
    c.insts.iter_mut().for_each(|i| i.vregs_mut(&mut f.ops, &mut rename));
    match &mut c.term {
        Term::Branch(v, ..) => rename(v),
        t @ Term::BranchCmp(..) => t.vregs_mut(&mut f.ops, &mut rename),
        _ => {}
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(f: &mut Func, insts: Vec<Inst>, term: Term) {
        let b = f.block() as usize;
        f.blocks.at_mut(b).set_insts(insts, 0);
        f.blocks[b].term = term;
    }

    /// f(n, m) = n < 2 ? leaf : `insts` that end in `r`, a self call (`Fn(7)`) with its folds
    fn recursive(leaf: i64, insts: impl FnOnce(&mut Func, VReg, VReg) -> (Vec<Inst>, VReg)) -> Func {
        let mut f = Func::new("f".into(), 0);
        let (n, m, c, k) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([n, m]);
        f.push_ret(Cls::I);
        put(&mut f, vec![Inst::ICmpI(Cond::Lt, false, c, n, 2)], Term::Branch(c, 1, 2));
        put(&mut f, vec![Inst::Iconst(k, leaf)], Term::Ret1(k));
        let (insts, r) = insts(&mut f, n, m);
        put(&mut f, insts, Term::Ret1(r));
        f.verify().unwrap();
        f
    }

    fn run(f: &Func, n: u64, m: u64) -> crate::rir_eval::EvalOutcome {
        use crate::rir_eval::*;
        let input = EvalInput { args: vec![Arg::I(n), Arg::I(m)], ..EvalInput::default() };
        eval_in(&Env { funcs: &[(7, f)], max_steps: DEFAULT_MAX_STEPS }, f, &input)
    }

    fn self_calls(f: &Func) -> usize {
        f.blocks.iter().flat_map(|b| b.insts).filter(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(7), .. }))).count()
    }

    /// `f` with `left` self calls after the pass, and the same results
    fn looped(f: &Func, left: usize) -> Func {
        let mut g = f.clone();
        let before = self_calls(f);
        assert_eq!(self_loops(&relax_session::Options::default(), &mut g, 7), left != before, "{}", f.dump());
        g.verify().unwrap();
        assert_eq!(self_calls(&g), left, "{}", g.dump());
        assert!(g.blocks.iter().all(|b| b.insts.len() == b.pos().len()));
        for n in 0..12 {
            for m in [0, 5, u64::MAX, 1 << 40] {
                assert_eq!(run(f, n, m), run(&g, n, m), "f({n}, {m})\n{}\n{}", f.dump(), g.dump());
            }
        }
        g
    }

    #[test]
    fn a_self_call_folded_into_the_result_is_a_loop() {
        let call = |a, b, r| crate::rir::OpPool::default().call(Callee::Fn(7), [a, b], [r]);
        // fib: one of the two calls stays; the leaf test still comes first, without the accumulator
        let fib = recursive(1, |f, n, m| {
            let [a, b, x, y, r] = std::array::from_fn(|_| f.vreg(Cls::I));
            (vec![Inst::IBinI(IOp::Sub, U64, a, n, 1), call(a, m, x), Inst::IBinI(IOp::Sub, U64, b, n, 2), call(b, m, y), Inst::IBin(IOp::Add, U64, r, x, y)], r)
        });
        let g = looped(&fib, 1);
        let Term::Branch(_, leaf, _) = g.blocks[0].term else { panic!("{}", g.dump()) };
        assert!(matches!(g.blocks.insts(leaf as usize)[..], [Inst::Iconst(..)]), "{}", g.dump());
        // the parameters change places; the products of a call's own code after it
        for (op, ty) in [(IOp::Add, U64), (IOp::Mul, U64), (IOp::Xor, U64), (IOp::Or, U64), (IOp::And, U64), (IOp::Add, U32), (IOp::Mul, I32), (IOp::And, U32)] {
            looped(&recursive(3, |f, n, m| {
                let [a, x, k, r, s] = std::array::from_fn(|_| f.vreg(Cls::I));
                (vec![Inst::IBinI(IOp::Sub, U64, a, n, 1), call(a, n, x), Inst::IBinI(IOp::Mul, U64, k, m, 3), Inst::IBin(op, ty, r, k, x), Inst::IBinI(op, ty, s, r, 7)], s)
            }), 0);
        }
        looped(&recursive(3, |f, n, m| {
            let [a, x, r] = std::array::from_fn(|_| f.vreg(Cls::I));
            (vec![Inst::IBinI(IOp::Sub, U64, a, n, 1), call(a, a, x), Inst::IBin(IOp::Sub, U64, r, x, m)], r)
        }), 0);
        // no fold: every argument read before a parameter is written
        looped(&recursive(3, |f, n, m| {
            let [a, x] = std::array::from_fn(|_| f.vreg(Cls::I));
            (vec![Inst::IBin(IOp::And, U64, a, n, m), Inst::IBinI(IOp::And, U64, a, a, 1), call(a, n, x)], x)
        }), 0);
    }

    #[test]
    fn a_self_call_whose_result_is_read_stays() {
        let call = |a, b, r| crate::rir::OpPool::default().call(Callee::Fn(7), [a, b], [r]);
        let body = |leaf, after: fn(&mut Func, VReg, VReg) -> (Vec<Inst>, VReg)| recursive(leaf, |f, n, m| {
            let [a, x] = std::array::from_fn(|_| f.vreg(Cls::I));
            let (code, r) = after(f, x, m);
            ([vec![Inst::IBinI(IOp::Sub, U64, a, n, 1), call(a, m, x)], code].concat(), r)
        });
        // m - r, r + r, (r + m) * 3, (r ^ m) + r: no accumulator
        looped(&body(3, |f, x, m| { let r = f.vreg(Cls::I); (vec![Inst::IBin(IOp::Sub, U64, r, m, x)], r) }), 1);
        looped(&body(3, |f, x, _| { let r = f.vreg(Cls::I); (vec![Inst::IBin(IOp::Add, U64, r, x, x)], r) }), 1);
        looped(&body(3, |f, x, m| { let (r, s) = (f.vreg(Cls::I), f.vreg(Cls::I)); (vec![Inst::IBin(IOp::Add, U64, r, x, m), Inst::IBinI(IOp::Mul, U64, s, r, 3)], s) }), 1);
        looped(&body(3, |f, x, m| { let (r, s) = (f.vreg(Cls::I), f.vreg(Cls::I)); (vec![Inst::IBin(IOp::Add, U64, r, x, m), Inst::IBin(IOp::Add, U64, s, r, x)], s) }), 1);
        // a leaf value wider than the fold is returned whole when nothing was folded
        looped(&body(1 << 40, |f, x, m| { let r = f.vreg(Cls::I); (vec![Inst::IBin(IOp::Add, U32, r, x, m)], r) }), 1);
        // a constant's evaluation overflows its stack
        let mut f = body(3, |_, x, _| (vec![], x));
        looped(&f, 0);
        f.set_keep_frames(true);
        assert!(!self_loops(&relax_session::Options::default(), &mut f, 7));
        f.set_keep_frames(false);
        assert!(!self_loops(&relax_session::Options::default(), &mut f, 8), "another function");
    }

    #[test]
    fn a_self_call_that_sees_the_frame_or_cleans_up_stays() {
        let options = relax_session::Options::default();
        let call = |a, b, r| crate::rir::OpPool::default().call(Callee::Fn(7), [a, b], [r]);
        for escapes in [false, true] {
            let mut f = recursive(3, |f, n, m| {
                let s = f.slot(8, 8);
                let [p, a, x] = std::array::from_fn(|_| f.vreg(Cls::I));
                let at = if escapes { m } else { p };
                (vec![Inst::SlotAddr(p, s), Inst::Store(Mem::Int(8, false), at, 0, p), Inst::IBinI(IOp::Sub, U64, a, n, 1), call(a, m, x)], x)
            });
            // (an address stored in the frame itself counts as kept too)
            assert!(!self_loops(&options, &mut f, 7));
        }
        let mut f = recursive(3, |f, n, m| {
            let [a, x, r] = std::array::from_fn(|_| f.vreg(Cls::I));
            (vec![Inst::IBinI(IOp::Sub, U64, a, n, 1), call(a, m, x), Inst::IBin(IOp::Add, U64, r, x, m)], r)
        });
        let last = f.blocks.at_mut(2).pop().unwrap();
        let ret = std::mem::replace(&mut f.blocks[2].term, Term::Invoke(3, 4));
        put(&mut f, vec![last], ret);
        put(&mut f, vec![], Term::Resume);
        f.verify().unwrap();
        assert!(!self_loops(&options, &mut f, 7));
        // the facts of a parameter hold for its first value only
        let mut f = recursive(3, |f, n, m| {
            let [a, x] = std::array::from_fn(|_| f.vreg(Cls::I));
            (vec![Inst::IBinI(IOp::Add, U64, a, n, 8), call(a, m, x)], x)
        });
        let [n, m] = [f.params[0].vreg, f.params[1].vreg];
        for p in [n, m] {
            f.mark(p, NOALIAS);
            f.set_deref(p, 8);
        }
        assert!(self_loops(&options, &mut f, 7));
        assert!(!f.has(n, NOALIAS) && f.has(m, NOALIAS));
        assert_eq!(f.derefs().collect::<Vec<_>>(), [(m, 8)]);
    }

    #[test]
    fn a_tail_shaped_part_call_keeps_its_record_frame() {
        let mut f = Func::new("host".into(), 0);
        let slot = f.slot(16, 16);
        let (record, result) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.push_ret(Cls::I);
        f.block();
        f.blocks.at_mut(0).set_insts(vec![Inst::SlotAddr(record, slot), f.ops.call(Callee::Part(Some(2)), [record], [result])], 0);
        f.blocks[0].term = Term::Ret1(result);
        assert!(returns_results(&f, 0, 2, &[result]));
        for arch in [Arch::X64, Arch::Arm64] {
            assert!(sibling_calls(&relax_session::Options::default(), &f, &[true], arch).is_empty());
        }
    }
}

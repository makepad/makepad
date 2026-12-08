//! Runtime host entries lowered code calls, and their addresses.

use super::*;

/// A u128 as two u64 halves in the two integer result registers (C ABI).
#[repr(C)]
pub(super) struct WideRet {
    pub(super) lo: u64,
    pub(super) hi: u64,
}

rt_fn! {
/// A made cell's set block (note_made), once per vtable: after a patch that kept closures with no
/// trait object made, the live loop looks at them (reload::made_late: atomics and a wake, no
/// panic).
leaf fn rt_made_late() {
    crate::reload::made_late();
}
}

/// The address code calls for `rt_made_late` (SymKind::Rt("made_late")).
pub fn made_late_addr() -> u64 {
    let f: rt_fn_ty!(fn()) = rt_made_late;
    f as usize as u64
}

/// The address of the 128-bit division helper (its runtime symbol is interned at unit start).
pub fn divrem128_addr() -> u64 {
    let f: rt_fn_ty!(fn(u64, u64, u64, u64, u64) -> WideRet) = rt_divrem128;
    f as usize as u64
}

/// Scalar-only cast helpers, with the integer split to avoid a platform-specific i128 ABI.
pub fn wide_float_addrs() -> [u64; 2] {
    let f32_: rt_fn_ty!(fn(u64, u64, u64) -> f32) = rt_wide_f32;
    let f64_: rt_fn_ty!(fn(u64, u64, u64) -> f64) = rt_wide_f64;
    [f32_ as usize as u64, f64_ as usize as u64]
}

rt_fn! {
leaf fn rt_wide_f32(signed: u64, lo: u64, hi: u64) -> f32 {
    let value = ((hi as u128) << 64) | lo as u128;
    if signed != 0 { (value as i128) as f32 } else { value as f32 }
}
}

rt_fn! {
leaf fn rt_wide_f64(signed: u64, lo: u64, hi: u64) -> f64 {
    let value = ((hi as u128) << 64) | lo as u128;
    if signed != 0 { (value as i128) as f64 } else { value as f64 }
}
}

rt_fn! {
/// 128-bit quotient or remainder (mode bit 0: remainder, bit 1: signed). The caller has checked a
/// zero divisor and signed MIN / -1 (wide_divrem), so it cannot panic: a leaf entry, without the
/// panic guard each call paid (two divisions a crossing point in a large app's slicer). (A host helper
/// for now; candidate for an Rt entry.)
pub(super) leaf fn rt_divrem128(mode: u64, alo: u64, ahi: u64, blo: u64, bhi: u64) -> WideRet {
    let a = ((ahi as u128) << 64) | alo as u128;
    let b = ((bhi as u128) << 64) | blo as u128;
    let r: u128 = if mode & 2 != 0 {
        let (x, y) = (a as i128, b as i128);
        (if mode & 1 != 0 { x.wrapping_rem(y) } else { x.wrapping_div(y) }) as u128
    } else if mode & 1 != 0 {
        a % b
    } else {
        a / b
    };
    WideRet { lo: r as u64, hi: (r >> 64) as u64 }
}
}

/// The runtime helpers lowering interns on first use, by symbol name: a cached entry naming one links
/// before any lowering has run.
pub(crate) fn intern_lazy_rt(u: &mut Unit, name: &str) -> Option<relax_backend::rir::Sym> {
    let (kind, addr) = match name {
        "web_memory_base" => ("web_memory_base", crate::web::BASE),
        "made_late" => ("made_late", made_late_addr()),
        // a SPEC-V twin's indirect calls go through the alias entry (lower/call.rs interns it
        // while lowering a twin): a warm start links cached twins before any is lowered
        "alias_entry" => ("alias_entry", crate::syms::relax_alias_entry as *const () as usize as u64),
        "divrem128" => { let f: rt_fn_ty!(fn(u64, u64, u64, u64, u64) -> WideRet) = rt_divrem128; ("divrem128", f as usize as u64) }
        // the loop counters' helper (a trampoline in the code area)
        "loop_hot" => return Some(crate::jit::loop_hot_sym(u)),
        // a constant-evaluation twin's steps (ctfe_twin.rs steps, promoted_steps, back_edge): a
        // twin linked from the disk cache names them before any twin of the run was built
        "const_fuel" => ("const_fuel", const_fuel_addr()),
        "const_fuel_promoted" => ("const_fuel_promoted", const_fuel_promoted_addr()),
        "const_fuel_promoted_end" => ("const_fuel_promoted_end", const_fuel_promoted_end_addr()),
        // the combined sin/cos routine the optimiser pairs sin and cos calls into (note_sincos)
        "__sincos_stret" | "__sincosf_stret" | "relax_sincos_pair" | "relax_sincosf_pair" => {
            let k = ["__sincos_stret", "__sincosf_stret", "relax_sincos_pair", "relax_sincosf_pair"].into_iter().find(|k| *k == name)?;
            (k, crate::jit::sincos_addr(k)?)
        }
        _ => return None,
    };
    Some(u.syms.intern(crate::syms::SymKind::Rt(kind), addr))
}

/// rustc's AbortUnwindingCalls for a body that cannot unwind (an `extern "C"` / `"system"` fn
/// called from C): a panic must not leave it. rustc_mir_transform/src/abort_unwinding_calls.rs:
/// a call that would unwind straight out of the body (UnwindAction::Continue) gets
/// UnwindAction::Terminate(Abi), and a cleanup pad's UnwindResume becomes UnwindTerminate(Abi),
/// so the frame's own cleanups run first. Here, on the lowered RIR: every call that is not
/// already an Invoke ends its block as one, with a terminate pad as its unwind edge;
/// `Term::Resume` becomes the terminate call. The terminate pad calls `rt_cannot_unwind`, which
/// reports and aborts as rustc's panic_cannot_unwind does. (Calls the optimiser learns cannot
/// unwind go back to plain calls: opt::demote_invokes.)
pub(crate) fn abort_unwinding_calls(f: &mut relax_backend::rir::Func, terminate: relax_backend::rir::Sym) {
    use relax_backend::rir::{Callee, Inst, Term};
    let may_unwind = |i: &Inst| match i {
        Inst::Call(Callee::Host(s), _, _) => *s != terminate,
        Inst::Call(Callee::CHost(_, sig) | Callee::CIndirect(_, sig) | Callee::CFn(_, sig), _, _) => sig.unwinds,
        // asm! without may_unwind never unwinds (Relax rejects may_unwind)
        Inst::Call(Callee::Asm(_), _, _) => false,
        Inst::Call(..) => true,
        _ => false,
    };
    let mut pad: Option<u32> = None;
    let mut work: Vec<usize> = (0..f.blocks.len()).collect();
    while let Some(bi) = work.pop() {
        if matches!(f.blocks[bi].term, Term::Resume) {
            let pos = f.blocks[bi].term_pos;
            f.blocks[bi].insts.push(Inst::Call(Callee::Host(terminate), Vec::new(), Vec::new()));
            f.blocks[bi].pos.push(pos);
            f.blocks[bi].term = Term::Unreachable;
            continue;
        }
        let len = f.blocks[bi].insts.len();
        let ends_invoke = matches!(f.blocks[bi].term, Term::Invoke(..));
        // the first plain call that may unwind (an Invoke's own call keeps its pad)
        let Some(i) = (0..len).find(|&i| !(ends_invoke && i + 1 == len) && may_unwind(&f.blocks[bi].insts[i])) else { continue };
        let pos = f.blocks[bi].pos[i];
        let p = *pad.get_or_insert_with(|| {
            let b = f.block();
            f.blocks[b as usize].insts.push(Inst::Call(Callee::Host(terminate), Vec::new(), Vec::new()));
            f.blocks[b as usize].pos.push(pos);
            f.blocks[b as usize].term = Term::Unreachable;
            f.blocks[b as usize].term_pos = pos;
            b
        });
        // bi: insts[..=i], then Invoke(rest, pad); rest: the remaining insts and bi's terminator
        let rest = f.block();
        let tail_insts = f.blocks[bi].insts.split_off(i + 1);
        let tail_pos = f.blocks[bi].pos.split_off(i + 1);
        let term = std::mem::replace(&mut f.blocks[bi].term, Term::Invoke(rest, p));
        let term_pos = std::mem::replace(&mut f.blocks[bi].term_pos, pos);
        let r = &mut f.blocks[rest as usize];
        r.insts = tail_insts;
        r.pos = tail_pos;
        r.term = term;
        r.term_pos = term_pos;
        work.push(rest as usize);
    }
}

rt_fn! {
/// A panic reached the edge of a function that cannot unwind (an `extern "C"` body): rustc's
/// panic_cannot_unwind -- the message, then abort.
fn rt_cannot_unwind() {
    if crate::jit::in_checked_const_eval() { crate::jit::leave_pending_panic(); }
    eprintln!("panic in a function that cannot unwind");
    std::process::abort();
}
}

rt_fn! {
/// One step of the constant being evaluated (a constant-evaluation twin's call or loop back
/// edge: ctfe_twin.rs).
fn rt_const_fuel() {
    crate::jit::const_fuel_tick();
}
}

rt_fn! {
/// A promoted's steps begin inside a constant's evaluation (`promoted_call`).
fn rt_const_fuel_promoted() {
    crate::jit::const_fuel_promoted(true);
}
}

rt_fn! {
/// They end: the constant's steps go on.
fn rt_const_fuel_promoted_end() {
    crate::jit::const_fuel_promoted(false);
}
}

rt_fn! {
/// The sandboxed callee's result slot (`sandbox_result_slot`): `__relax_sb_alloca` in Relax's
/// convention (std calls that one through its C declaration).
pub(super) fn rt_sb_alloca(size: u64, align: u64) -> u64 {
    crate::sandbox::alloca(size, align)
}
}

pub fn const_fuel_addr() -> u64 {
    let f: rt_fn_ty!(fn()) = rt_const_fuel;
    f as usize as u64
}

pub(super) fn const_fuel_promoted_addr() -> u64 {
    let f: rt_fn_ty!(fn()) = rt_const_fuel_promoted;
    f as usize as u64
}

pub(super) fn const_fuel_promoted_end_addr() -> u64 {
    let f: rt_fn_ty!(fn()) = rt_const_fuel_promoted_end;
    f as usize as u64
}

/// How many times the function (every block, the entry initialisations, its parameters) writes `v`.
pub(crate) fn rir_writes(f: &Func, entry_inits: &[Inst], v: VReg) -> u32 {
    let mut n = f.params.iter().filter(|p| **p == v).count() as u32;
    for i in entry_inits.iter().chain(f.blocks.iter().flat_map(|b| b.insts.iter())) {
        i.defs(&mut |d| if d == v { n += 1; });
    }
    n
}

pub fn cannot_unwind_addr() -> u64 {
    let f: rt_fn_ty!(fn()) = rt_cannot_unwind;
    f as usize as u64
}

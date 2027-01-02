//! The wasm32 web target's execution on this machine (the compile half; compiler's web32.rs runs it):
//! a program built for `wasm32-unknown-unknown` has 4-byte pointers, and every pointer value is a
//! 32-bit offset into the linear memory's 4 GB window at `base` (zone_alloc/web.rs), where
//! everything the program can address lives: its code and data (the unit's reservation), its
//! statics and thread-local blocks, its shadow stacks and its heap. `transform` makes a function's
//! RIR run that way, after the wasm export's capture and before native code generation
//! (native.rs): only the program unit's functions (`Cfg::syms`, its symbol table) take it.
//! - every load, store, copy, atomic and vector access goes through `base + zext32(p)`;
//! - the instructions that make an address (a code or data symbol, a static, a thread-local, a
//!   function's thunk) make its offset;
//! - stack slots move to the thread's shadow stack in the window (its pointer and limit are two
//!   words of the thread-local block, `Cfg::ss`; `Cfg::grow` gives a thread its stack);
//! - an indirect call's target is `base + zext32(p)`.
//! Host functions take and return offsets (the web import ABI): the runtime names their W32
//! versions, so calls pass through unchanged.

use relax_backend::cabi::{self, ArgPlan, RetPlan};
use relax_backend::rir::{CallRef, any_ret, NOALIAS, BlockBuf, CArg, Callee, Cls, Cond, Conv, Func, IOp, Inst, InstSlab, Mem, Sym, SymClass, Term, VReg, U32, U64};
use std::collections::HashMap;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug)]
pub struct Cfg {
    /// the program unit's symbol value table (`Env::syms`): only its functions are transformed
    pub syms: u64,
    /// the window's base (4 GB aligned; 0 on Linux)
    pub base: u64,
    /// thread-local block offset of the shadow stack words: [pointer, limit] (native addresses)
    pub ss: Sym,
    /// runtime `fn(frame: u64) -> u64`: the new stack pointer after reserving `frame` bytes when
    /// the thread's shadow stack has no room (allocates it on first use, panics on overflow)
    pub grow: Sym,
}

static CFG: OnceLock<Cfg> = OnceLock::new();

/// Names the W32 program unit (once per process: one program world runs as wasm32).
pub fn configure(c: Cfg) -> bool {
    CFG.set(c).is_ok()
}

/// The configuration when the code being compiled (its symbol table) is the W32 program's.
pub fn applies(syms: u64) -> Option<Cfg> {
    CFG.get().copied().filter(|c| c.syms == syms && syms != 0)
}

/// The W32 configuration of this process, if any.
pub fn cfg() -> Option<Cfg> {
    CFG.get().copied()
}

/// Rewrites `f` for W32 execution (see the module header). `sym_class`: the unit's class table.
pub fn transform(f: &mut Func, c: &Cfg, sym_class: u64) -> Result<(), String> {
    let n = f.blocks.len() as u32;
    let pos0 = f.blocks.first().and_then(|b| b.pos().first()).unwrap_or(0);
    // Native C ABI lowering can make an aggregate's address on the native stack:
    // register pieces rebuilt by the prologue, incoming byval stack arguments,
    // and register-returned result buffers. Keep those addresses private to the
    // ABI boundary. The body sees a shadow copy, just like every other local.
    // By-reference arguments and sret already point into the caller's window;
    // those only need converting back to offsets. Use the backend's actual plan
    // (including register exhaustion), not an approximation based on size.
    let mut incoming = Vec::new();
    let mut outgoing = None;
    if let Some(sig) = f.aux().cabi.clone() {
        let plan = cabi::plan(&sig, sig.conv.target());
        let first = usize::from(sig.ret.is_some());
        for (k, arg) in sig.args.iter().enumerate() {
            if let CArg::Agg(ag) = arg {
                let p = f.params[first + k];
                let native = f.vreg(Cls::I);
                f.params[first + k] = native.into();
                let slot = match &plan.args[k] {
                    ArgPlan::Parts(_) | ArgPlan::Stack(_, _) => Some(f.slot(ag.size, ag.align)),
                    ArgPlan::ByRef(_) => None,
                    ArgPlan::Scalar(_, _) => unreachable!("C aggregate classified as scalar"),
                };
                incoming.push((p, native, slot, ag.size));
            }
        }
        if let Some(ag) = &sig.ret {
            let p = f.params[0];
            let native = f.vreg(Cls::I);
            f.params[0] = native.into();
            if matches!(plan.ret, RetPlan::Parts(_)) {
                let slot = f.slot(ag.size, ag.align);
                outgoing = Some((native, slot, ag.size));
                incoming.push((p, native, Some(slot), 0));
            } else {
                incoming.push((p, native, None, 0));
            }
        }
    }
    // shadow frame: the slots laid out in order, 16-byte aligned in all
    let mut offs = Vec::with_capacity(f.slots.len());
    let mut frame: u64 = 0;
    for s in &f.slots {
        let a = s.align().max(1) as u64;
        frame = (frame + a - 1) / a * a;
        offs.push(frame);
        frame += s.size as u64;
    }
    let frame = (frame + 15) & !15;
    // a slot aligned above the stack pointer's 16: the frame's base is aligned down to the
    // largest such alignment, and the room that takes is reserved with it
    let realign = f.slots.iter().map(|s| s.align() as u64).max().filter(|&a| a > 16);
    let room = frame + realign.map_or(0, |a| a - 16);
    let has_frame = !f.slots.is_empty();
    let base = f.vreg(Cls::I);
    let t_ss = f.vreg(Cls::I);
    let ssp0 = f.vreg(Cls::I);
    let nsp = f.vreg(Cls::I);
    // new block 0: the prologue; the old blocks shift by one
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        b.term.map_succs(&mut f.ops, |t| t + 1);
    }
    let mut b0 = BlockBuf { insts: Vec::new(), pos: Vec::new(), term: Term::Jump(1), term_pos: pos0, count: -1.0 };
    let push0 = |b: &mut BlockBuf, i: Inst| b.push(i, pos0);
    push0(&mut b0, Inst::Iconst(base, c.base as i64));
    let mut extra: Vec<BlockBuf> = Vec::new();
    if has_frame {
        let lim = f.vreg(Cls::I);
        let need = f.vreg(Cls::I);
        let short = f.vreg(Cls::I);
        let fr = f.vreg(Cls::I);
        push0(&mut b0, Inst::TlsAddr(t_ss, c.ss));
        push0(&mut b0, Inst::Load(Mem::Int(8, false), ssp0, t_ss, 0));
        push0(&mut b0, Inst::Load(Mem::Int(8, false), lim, t_ss, 8));
        push0(&mut b0, Inst::IBinI(IOp::Add, U64, need, lim, room as i64));
        // no room (or no stack yet: both words 0): the runtime's slow path
        push0(&mut b0, Inst::ICmp(Cond::Lt, false, short, ssp0, need));
        if let Some(a) = realign {
            let below = f.vreg(Cls::I);
            push0(&mut b0, Inst::IBinI(IOp::Sub, U64, below, ssp0, frame as i64));
            push0(&mut b0, Inst::IBinI(IOp::And, U64, nsp, below, -(a as i64)));
        } else {
            push0(&mut b0, Inst::IBinI(IOp::Sub, U64, nsp, ssp0, frame as i64));
        }
        let slow = n + 1;
        let cont = n + 2;
        b0.term = Term::Branch(short, slow, cont);
        let got = f.vreg(Cls::I);
        let mut insts = vec![Inst::Iconst(fr, room as i64), f.ops.call(Callee::Host(c.grow), [fr], [got])];
        if let Some(a) = realign {
            let up = f.vreg(Cls::I);
            insts.extend([Inst::IBinI(IOp::Add, U64, up, got, a as i64 - 1), Inst::IBinI(IOp::And, U64, nsp, up, -(a as i64))]);
        } else {
            insts.push(Inst::Mov(nsp, got));
        }
        extra.push(BlockBuf { pos: vec![pos0; insts.len()], insts, term: Term::Jump(cont), term_pos: pos0, count: -1.0 });
        extra.push(BlockBuf { insts: vec![Inst::Store(Mem::Int(8, false), t_ss, 0, nsp)], pos: vec![pos0], term: Term::Jump(1), term_pos: pos0, count: -1.0 });
    }
    // These copies deliberately use full native addresses and are not passed
    // through the body-access masking below. No native-stack pointer reaches
    // an original program vreg, including when the body takes &arg or casts it.
    let entry = if has_frame { extra.last_mut().unwrap() } else { &mut b0 };
    for (p, native, slot, size) in incoming {
        let address = if let Some(slot) = slot {
            let address = f.vreg(Cls::I);
            push0(entry, Inst::IBinI(IOp::Add, U64, address, nsp, offs[slot as usize] as i64));
            if size != 0 {
                push0(entry, Inst::Copy(address, native, size));
            }
            address
        } else {
            native
        };
        push0(entry, Inst::Conv(Conv::IntToInt(U32), p.vreg, address));
    }
    let blocks = std::mem::take(&mut f.blocks);
    let mut out = InstSlab::default();
    out.push(b0);
    for b in &blocks {
        let mut insts = Vec::with_capacity(b.insts.len() * 2);
        let mut pos = Vec::with_capacity(b.insts.len() * 2);
        // masked bases of this block (until the vreg is written again)
        let mut cache: HashMap<u32, VReg> = HashMap::new();
        for (&inst, p) in b.insts.iter().zip(b.pos()) {
            let mut defs: Vec<VReg> = Vec::new();
            relax_backend::regalloc::for_defs(&f.ops, &inst, |d| defs.push(d));
            let mut mask = |f: &mut Func, insts: &mut Vec<Inst>, pos: &mut Vec<u64>, v: VReg| -> VReg {
                if let Some(&m) = cache.get(&v.0) {
                    return m;
                }
                let z = f.vreg(Cls::I);
                insts.push(Inst::Conv(Conv::IntToInt(U32), z, v));
                pos.push(p);
                let m = if c.base == 0 {
                    z
                } else {
                    let m = f.vreg(Cls::I);
                    insts.push(Inst::IBin(IOp::Add, U64, m, z, base));
                    pos.push(p);
                    m
                };
                cache.insert(v.0, m);
                m
            };
            // an address-making instruction: `d` = its 32-bit offset
            let offset = |insts: &mut Vec<Inst>, pos: &mut Vec<u64>, i: Inst, d: VReg| {
                insts.push(i);
                pos.push(p);
                insts.push(Inst::Conv(Conv::IntToInt(U32), d, d));
                pos.push(p);
            };
            match inst {
                Inst::SlotAddr(d, s) => {
                    offset(&mut insts, &mut pos, Inst::IBinI(IOp::Add, U64, d, nsp, offs[s as usize] as i64), d);
                }
                Inst::Addr(d, sym) => match SymClass::of(sym_class, sym.id) {
                    SymClass::Near | SymClass::Domain => offset(&mut insts, &mut pos, Inst::Addr(d, sym), d),
                    // a per-run number, or a host address (a call target held as a value)
                    SymClass::Imm | SymClass::Far => {
                        insts.push(Inst::Addr(d, sym));
                        pos.push(p);
                    }
                },
                Inst::FnAddr(d, id) => offset(&mut insts, &mut pos, Inst::FnAddr(d, id), d),
                Inst::TlsAddr(d, sym) => offset(&mut insts, &mut pos, Inst::TlsAddr(d, sym), d),
                Inst::Load(m, d, a, o) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::Load(m, d, a, o));
                    pos.push(p);
                }
                Inst::Store(m, a, o, s) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::Store(m, a, o, s));
                    pos.push(p);
                }
                Inst::LoadX(m, d, a, x, sh, o) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::LoadX(m, d, a, x, sh, o));
                    pos.push(p);
                }
                Inst::StoreX(m, a, x, sh, o, s) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::StoreX(m, a, x, sh, o, s));
                    pos.push(p);
                }
                Inst::VLoad(d, a, o) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::VLoad(d, a, o));
                    pos.push(p);
                }
                Inst::VStore(a, o, s) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::VStore(a, o, s));
                    pos.push(p);
                }
                Inst::VLoadX(d, a, x, sh, o) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::VLoadX(d, a, x, sh, o));
                    pos.push(p);
                }
                Inst::VStoreX(a, x, sh, o, s) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::VStoreX(a, x, sh, o, s));
                    pos.push(p);
                }
                Inst::VMaskLoad(d, a, o, w, m) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::VMaskLoad(d, a, o, w, m));
                    pos.push(p);
                }
                Inst::VMaskStore(a, o, s, w, m) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::VMaskStore(a, o, s, w, m));
                    pos.push(p);
                }
                Inst::VGather(d, a, x) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::VGather(d, a, x));
                    pos.push(p);
                }
                Inst::VTbl(d, a, x, k) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::VTbl(d, a, x, k));
                    pos.push(p);
                }
                Inst::AtomicLoad(m, o, d, a) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::AtomicLoad(m, o, d, a));
                    pos.push(p);
                }
                Inst::AtomicStore(m, o, a, s) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::AtomicStore(m, o, a, s));
                    pos.push(p);
                }
                Inst::AtomicRmw(op, m, o, d, a, s) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::AtomicRmw(op, m, o, d, a, s));
                    pos.push(p);
                }
                Inst::AtomicCas(m, o1, o2, d, a, e, nw) => {
                    let a = mask(f, &mut insts, &mut pos, a);
                    insts.push(Inst::AtomicCas(m, o1, o2, d, a, e, nw));
                    pos.push(p);
                }
                Inst::Copy(dst, src, len) => {
                    let dst = mask(f, &mut insts, &mut pos, dst);
                    let src = mask(f, &mut insts, &mut pos, src);
                    insts.push(Inst::Copy(dst, src, len));
                    pos.push(p);
                }
                _ if let Some(CallRef { callee, flags, args, rets }) = f.ops.as_call(&inst) => {
                    let (mut args, rets) = (args.to_vec(), rets.to_vec());
                    // The backend reads/writes aggregate buffers while packing
                    // the native C ABI. Translate those implicit accesses too;
                    // scalar pointer arguments retain the web import offset ABI.
                    if let Callee::CFn(_, sig) | Callee::CHost(_, sig) | Callee::CIndirect(_, sig) = callee {
                        let sig = f.ops.csig(sig).clone();
                        let first = usize::from(sig.ret.is_some());
                        if first != 0 {
                            args[0] = mask(f, &mut insts, &mut pos, args[0]);
                        }
                        for (k, arg) in sig.args.iter().enumerate() {
                            if matches!(arg, CArg::Agg(_)) {
                                args[first + k] = mask(f, &mut insts, &mut pos, args[first + k]);
                            }
                        }
                    }
                    let callee = match callee {
                        Callee::Indirect(v) => Callee::Indirect(mask(f, &mut insts, &mut pos, v)),
                        Callee::CIndirect(v, sig) => Callee::CIndirect(mask(f, &mut insts, &mut pos, v), sig),
                        other => other,
                    };
                    insts.push(f.ops.call_with(callee, flags, &args, &rets));
                    pos.push(p);
                }
                other => {
                    insts.push(other);
                    pos.push(p);
                }
            }
            for d in defs {
                cache.remove(&d.0);
            }
        }
        // a return gives the shadow frame back
        if has_frame {
            if let any_ret!() = b.term {
                if let Some((native, slot, size)) = outgoing {
                    let address = f.vreg(Cls::I);
                    insts.push(Inst::IBinI(IOp::Add, U64, address, nsp, offs[slot as usize] as i64));
                    pos.push(b.term_pos());
                    insts.push(Inst::Copy(native, address, size));
                    pos.push(b.term_pos());
                }
                insts.push(Inst::Store(Mem::Int(8, false), t_ss, 0, ssp0));
                pos.push(b.term_pos());
            }
        }
        out.push(BlockBuf { insts, pos, term: b.term, term_pos: b.term_pos(), count: -1.0 });
    }
    out.extend(extra);
    f.blocks = out;
    f.slots.clear();
    // (the slots are gone into the shadow stack: no variable locations)
    if let Some(a) = f.aux_if() { a.dbg.clear(); }
    // facts about the old (offset) values do not hold for native addresses
    f.clear_derefs();
    f.unmark_all(NOALIAS);
    f.drop_withheld();
    f.verify().map_err(|e| format!("{}: web32 transform made invalid RIR: {}", f.name(), e))
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&CFG, OnceLock::new());
}

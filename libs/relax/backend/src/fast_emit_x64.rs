//! The x86-64 Tier-1.5 streaming baseline emitter (W2.1b): one pass over a baseline body planned
//! by `crate::fast_emit::prepare_fast`, no register allocator. Values live where the plan put
//! them (a pinned callee-saved register, a frame word, rebuilt at each use, or block-local);
//! within a block a lazy cache of the caller-saved registers holds what the code reads and
//! writes, flushed to the frame before every call and at the block's end. Instruction selection
//! follows `Gen` (the same encodings and the same semantics for every operation, with every
//! narrow result re-extended), so a body computes what the regular baseline code computes.
//!
//! Registers: the cache pools are r8 r9 rsi rdi rcx rdx rax and xmm2-13, xmm0, xmm1; r10 / r11
//! and xmm15 / xmm14 (XS / XS2) are this emitter's scratch registers, never cached. An operation
//! that needs a fixed register (rax / rdx for a division, cl for a variable shift or rotate,
//! rsi / rdi / rcx for `rep movsb`) computes in the scratch registers and saves an occupied
//! fixed register with push / pop around itself: the cache never spills for it (the plan's block
//! spill area holds only what register pressure displaces). Every value a sequence reads is in
//! a register or rebuilt with flag-neutral code (`mov` with no `xor`, `lea`, pool loads), so a
//! compare's flags reach their `jcc` / `cmovcc` / `setcc` intact.
//!
//! Anything past this emitter's reach returns `None` from `try_compile` and `compile_freq` goes on
//! to the regular path: an ineligible body (the plan), or more than two integer results.
//!
//! Frame (rbp-based): [rbp + 16 + 8k] the caller's overflow arguments; [rbp], [rbp + 8] the saved
//! rbp and the return address; [rbp - 8(k + 1)] the pinned callee-saved registers, pushed in the
//! unwinder's order; below, from rsp up: outgoing overflow arguments (stored at [rsp + 8k] before
//! each call: no staged stack adjustment), the block spill area, the frame words of values, the
//! domain base word, the stack slots. rsp = rbp - frame for the whole body and 16-aligned at
//! every call. Branches start as rel8 and widen only where needed (`relax_branches`).

use super::*;
use crate::fast_emit::{prepare_fast, FastArchCfg, FastHome, FastPlanMeta, FastPlanScratch, FastRemat, RegCache, ValState, FREE, NO_SLOT};

pub(super) const X64_FAST: FastArchCfg = FastArchCfg {
    pinned_int: &CALLEE_SAVED,
    pinned_flt: &[],
    // r10 r11 are the scratch registers
    caller_int: &[R8, R9, RSI, RDI, RCX, RDX, RAX],
    // xmm14 xmm15 are the float scratch registers
    caller_flt: &[2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 0, 1],
    int_arg_regs: INT_ARGS.len() as u8,
    flt_arg_regs: 8,
    c_abi: crate::cabi::Target::SysV,
    supports_coverage: false,
    supports_ibit_rev: false,
    // per host: `fast_cfg`
    supports_ibit_native: false,
};

/// The plan configuration for this CPU: popcnt / lzcnt / tzcnt as instructions only where the
/// host has them (the regular path expands them otherwise).
fn fast_cfg(options: &relax_session::Options) -> FastArchCfg {
    let (pc, lz, tz) = host_bits(options);
    FastArchCfg { supports_ibit_native: pc && lz && tz, ..X64_FAST }
}

/// `f` (a baseline body) as Tier-1.5 code under `dispatch`, or None: the regular path compiles it.
pub(super) fn try_compile(options: &relax_session::Options, f: &Func, env: &Env, dispatch: Dispatch) -> Option<Compiled> {
    let t_emit = crate::stats::pass_clock();
    let cfg = fast_cfg(options);
    let mut s = FastPlanScratch::take();
    let Some(m) = prepare_fast(options, f, env.sym_class, &cfg, &mut s) else {
        s.give();
        return None;
    };
    let _warm = crate::probe::backend(&f.name);
    let _cost_codegen = crate::probe::phase(5);
    crate::probe::size(f);
    let mut cache = std::mem::take(&mut s.cache);
    cache.start((m.n_vregs + m.n_cells) as usize, m.n_vregs as usize);
    let mut sc = EmitScratch::take();
    // the emitter's own buffers out of the plan's tables (it reads those shared)
    let flush_buf = std::mem::take(&mut s.flush_buf);
    let seeds = std::mem::take(&mut s.seeds);
    // about the size of the code: one reservation, not a growth series
    sc.b.reserve(8 * m.total_insts as usize + 64);
    let vars = std::mem::take(&mut s.vars);
    let mut g = FastGen {
        a: Asm { b: sc.b, used_features: m.used_features, ..Default::default() },
        options,
        f,
        p: &s,
        m,
        c: cache,
        sym_class: env.sym_class,
        near: env.near,
        slot_form: dispatch.slot_site(env.near),
        bypass: env.slots.wrapped() && f.blocks.first().is_some_and(|b| b.count > 0.0) && !crate::stats::opt_off(options, "-bypass"),
        bypass_here: false,
        bmi2: host_bmi2(options),
        b_spare: sc.b_spare,
        sites: sc.sites,
        tls_cold: Vec::new(),
        fpool: sc.fpool,
        apool: sc.apool,
        relocs: sc.relocs,
        pc_map: sc.pc_map,
        block_pos: sc.block_pos,
        next_block: sc.next_block,
        jt_fix: Vec::new(),
        pads: Vec::new(),
        rir_map: Vec::new(),
        rir_map_on: RIR_MAP.load(std::sync::atomic::Ordering::Relaxed),
        last_call_ret: 0,
        vars,
        pos: 0,
        flush_buf,
        seeds,
        text_len: 0,
        rest: (sc.fixups, sc.vpool, sc.thru, sc.slot_off, sc.slot_cell, sc.slot_pos),
    };
    g.gen();
    crate::stats::pass_time(12, t_emit);
    crate::probe::code(g.a.b.len());
    g.vars.append(f, g.p, &g.m, &INT_ARGS, &mut g.pc_map);
    let saved = 8 * g.p.used_callee_int.len() as i32;
    let out = Compiled {
        used_features: g.a.used_features,
        code: g.a.b.to_vec(),
        pc_map: g.pc_map.to_vec(),
        // the frame below the pushed registers (as the regular path's)
        frame_size: if g.m.frameless { 0 } else { (g.m.frame_bytes - saved) as u32 },
        text_len: g.text_len as u32,
        alloc_sig: 0,
        relocs: g.relocs.to_vec(),
        part_calls: Vec::new(),
        rir_emitted: if g.rir_map_on { f.dump() } else { String::new() },
        rir_map: std::mem::take(&mut g.rir_map),
    };
    let FastGen { a, c, vars, b_spare, sites, fpool, apool, relocs, pc_map, block_pos, next_block, flush_buf, seeds, rest, .. } = g;
    let (fixups, vpool, thru, slot_off, slot_cell, slot_pos) = rest;
    EmitScratch::keep(EmitScratch { b: a.b, b_spare, fixups, fpool, vpool, apool, block_pos, next_block, thru, slot_off, slot_cell, slot_pos, pc_map, relocs, sites });
    s.cache = c;
    s.vars = vars;
    s.flush_buf = flush_buf;
    s.seeds = seeds;
    s.give();
    crate::fast_emit::emit_stat(f, "hit");
    Some(out)
}

impl EmitScratch {
    /// Buffers back to this thread (as `give`, from their owner's parts).
    fn keep(mut s: EmitScratch) {
        use crate::regalloc::scratch_keep as keep;
        keep(&mut s.b);
        keep(&mut s.b_spare);
        keep(&mut s.fixups);
        keep(&mut s.fpool);
        keep(&mut s.vpool);
        keep(&mut s.apool);
        keep(&mut s.block_pos);
        keep(&mut s.next_block);
        keep(&mut s.thru);
        keep(&mut s.slot_off);
        keep(&mut s.slot_cell);
        keep(&mut s.slot_pos);
        keep(&mut s.pc_map);
        keep(&mut s.relocs);
        keep(&mut s.sites);
        let _ = EMIT_SCRATCH.try_with(|c| c.set(s));
    }
}

struct FastGen<'a> {
    a: Asm,
    options: &'a relax_session::Options,
    f: &'a Func,
    p: &'a FastPlanScratch,
    m: FastPlanMeta,
    c: RegCache,
    sym_class: u64,
    near: bool,
    /// how a call of a slot reaches its thunk (`Dispatch::slot_site`, as `Gen::slot_form`)
    slot_form: DispatchForm,
    /// a site that ran calls through the callee's body word (`Gen::bypass`)
    bypass: bool,
    bypass_here: bool,
    bmi2: bool,
    b_spare: Vec<u8>,
    /// every block branch, emitted rel32 and relaxed after the body (`relax_branches`)
    sites: Vec<BranchSite>,
    /// the inline TLS reads' cold stubs: (jz field, two-load jz field, return position)
    tls_cold: Vec<(usize, Option<usize>, usize)>,
    fpool: Vec<(usize, u64)>,
    apool: Vec<(usize, Reloc)>,
    relocs: Vec<RelocAt>,
    pc_map: Vec<(u32, u64)>,
    block_pos: Vec<usize>,
    /// per block: the next reachable block (u32::MAX: none), where it falls through to
    next_block: Vec<u32>,
    jt_fix: Vec<(usize, usize, u32)>,
    /// invoked calls: (return address position, cleanup pad block)
    pads: Vec<(usize, u32)>,
    rir_map: Vec<(u32, u32, u32)>,
    rir_map_on: bool,
    last_call_ret: usize,
    vars: crate::fast_emit::FastVars,
    /// the plan's position of the instruction being emitted
    pos: u32,
    flush_buf: Vec<(bool, u8, i32)>,
    /// block-local parameters: where block 0 finds them (value, float, register / sp offset, in a register)
    seeds: Vec<(u32, bool, i32, bool)>,
    text_len: usize,
    /// the kept buffers this emitter does not use (handed back as they came)
    rest: (Vec<(usize, u32)>, Vec<(usize, u128)>, Vec<u32>, Vec<i32>, Vec<i32>, Vec<i64>),
}

/// The destination of an instruction whose only effect is its result.
fn pure_def(i: &Inst) -> Option<VReg> {
    match *i {
        Inst::Iconst(d, _) | Inst::Fconst(d, ..) | Inst::Mov(d, _) | Inst::SlotAddr(d, _) | Inst::Addr(d, _) | Inst::FnAddr(d, _) => Some(d),
        Inst::IBin(_, _, d, ..) | Inst::IBinI(_, _, d, ..) | Inst::INeg(_, d, _) | Inst::INot(_, d, _) | Inst::IBit(_, d, _) => Some(d),
        Inst::ICmp(_, _, d, ..) | Inst::ICmpI(_, _, d, ..) | Inst::FCmp(_, _, d, ..) | Inst::FBin(_, _, d, ..) | Inst::FUnary(_, _, d, _) | Inst::Conv(_, d, _) | Inst::Sel(d, ..) => Some(d),
        _ => None,
    }
}

/// `cmovcc dst, src` (REX.W 0F 40+cc /r)
fn cmov(a: &mut Asm, cc: u8, dst: u8, src: u8) {
    a.rex(true, dst, 0, src, false);
    a.byte(0x0f);
    a.byte(0x40 | cc);
    a.modrm_rr(dst, src);
}

impl<'a> FastGen<'a> {
    fn home(&self, v: u32) -> FastHome {
        self.p.homes[v as usize]
    }
    fn is_flt(&self, v: u32) -> bool {
        self.p.val_cls[v as usize] != Cls::I
    }

    /// A frame offset (from rsp up, the plan's) as a base register and displacement.
    fn fa(&self, off: i32) -> (u8, i32) {
        if self.m.frameless {
            (RSP, off)
        } else {
            (RBP, off - self.m.frame_bytes)
        }
    }
    fn fa_i64(&self, off: i64) -> Option<(u8, i32)> {
        let d = if self.m.frameless { off } else { off - self.m.frame_bytes as i64 };
        i32::try_from(d).ok().map(|d| (if self.m.frameless { RSP } else { RBP }, d))
    }
    fn st64(&mut self, off: i32, r: u8) {
        let (b, d) = self.fa(off);
        self.a.store64(b, d, r);
    }
    fn ld64(&mut self, r: u8, off: i32) {
        let (b, d) = self.fa(off);
        self.a.load64(r, b, d);
    }
    fn stf(&mut self, off: i32, x: u8) {
        let (b, d) = self.fa(off);
        self.a.storef(true, b, d, x);
    }
    fn ldf(&mut self, x: u8, off: i32) {
        let (b, d) = self.fa(off);
        self.a.loadf(true, x, b, d);
    }

    // ---- the cache

    /// A register of the bank's pool for a new occupant (never one of `avoid`): a displaced
    /// value is stored first.
    fn alloc(&mut self, flt: bool, avoid: u32) -> u8 {
        let pool = if flt { X64_FAST.caller_flt } else { X64_FAST.caller_int };
        let (r, ev) = self.c.pick(flt, pool, avoid, self.pos, self.p, self.m.local_spill_base);
        if let Some(e) = ev {
            if flt { self.stf(e.off, e.reg) } else { self.st64(e.off, e.reg) }
        }
        r
    }

    /// Operands that die here (block-local values read for the last time) leave the cache:
    /// the result may take their register (read before it is written).
    fn release_dying(&mut self, flt: bool, avoid: u32) -> u32 {
        let mut m = avoid;
        let mut out = avoid;
        while m != 0 {
            let r = m.trailing_zeros() as u8;
            m &= m - 1;
            let o = self.c.owner(flt, r);
            if o != FREE && o < self.m.n_vregs && self.home(o) == FastHome::Local && self.p.life[o as usize].last_use <= self.pos {
                self.c.release(flt, r);
                out &= !(1 << r);
            }
        }
        out
    }

    /// The dirty cached values to their frame words (they stay cached, clean).
    fn flush_dirty(&mut self) {
        self.flush_buf.clear();
        self.c.take_dirty(self.p, &mut self.flush_buf);
        for k in 0..self.flush_buf.len() {
            let (flt, r, off) = self.flush_buf[k];
            if flt { self.stf(off, r) } else { self.st64(off, r) }
        }
    }

    /// Value `v` (integer) readable in a register: its pinned or cached register, rebuilt into
    /// `scratch`, or loaded into a cache register (added to `avoid`, as a cached one is).
    fn use_i(&mut self, v: VReg, scratch: u8, avoid: &mut u32) -> u8 {
        let v = v.0;
        match self.home(v) {
            FastHome::PinnedInt(r) => r,
            FastHome::Remat | FastHome::Dead => {
                self.remat_i(scratch, v);
                scratch
            }
            FastHome::PinnedFlt(_) => unreachable!("fast_emit: an integer read of a float value"),
            h => {
                let off = match self.c.val_state[v as usize] {
                    ValState::InInt(r) => {
                        *avoid |= 1 << r;
                        return r;
                    }
                    ValState::Evicted(off) => off,
                    ValState::InFlt(_) => unreachable!("fast_emit: v{v} cached as a float"),
                    ValState::Home => match h {
                        FastHome::Stack(off) => off,
                        // (not defined on this path: any value)
                        _ => {
                            self.a.mov_ri_nf(scratch, 0);
                            return scratch;
                        }
                    },
                };
                let r = self.alloc(false, *avoid);
                self.ld64(r, off);
                self.c.claim(false, r, v, false);
                *avoid |= 1 << r;
                r
            }
        }
    }

    fn use_f(&mut self, v: VReg, scratch: u8, avoid: &mut u32) -> u8 {
        let v = v.0;
        match self.home(v) {
            FastHome::PinnedFlt(x) => x,
            FastHome::Remat | FastHome::Dead => {
                self.remat_f(scratch, v);
                scratch
            }
            FastHome::PinnedInt(_) => unreachable!("fast_emit: a float read of an integer value"),
            h => {
                let off = match self.c.val_state[v as usize] {
                    ValState::InFlt(x) => {
                        *avoid |= 1 << x;
                        return x;
                    }
                    ValState::Evicted(off) => off,
                    ValState::InInt(_) => unreachable!("fast_emit: v{v} cached as an integer"),
                    ValState::Home => match h {
                        FastHome::Stack(off) => off,
                        _ => {
                            self.a.sse_rr(0, 0x57, scratch, scratch, false);
                            return scratch;
                        }
                    },
                };
                let x = self.alloc(true, *avoid);
                self.ldf(x, off);
                self.c.claim(true, x, v, false);
                *avoid |= 1 << x;
                x
            }
        }
    }

    /// The register an integer result is computed into (`avoid`: the operands' registers).
    fn def_i(&mut self, d: VReg, avoid: u32) -> u8 {
        match self.home(d.0) {
            FastHome::PinnedInt(r) => r,
            FastHome::Local | FastHome::Stack(_) => {
                if let ValState::InInt(r) = self.c.val_state[d.0 as usize] {
                    return r;
                }
                let avoid = self.release_dying(false, avoid);
                self.alloc(false, avoid)
            }
            _ => R10,
        }
    }

    /// The result is in `r` (def_i's register): the cache owns it.
    fn fin_i(&mut self, d: VReg, r: u8) {
        match self.home(d.0) {
            FastHome::Local => self.c.claim(false, r, d.0, false),
            FastHome::Stack(_) => self.c.claim(false, r, d.0, true),
            _ => {}
        }
    }

    fn def_f(&mut self, d: VReg, avoid: u32) -> u8 {
        match self.home(d.0) {
            FastHome::PinnedFlt(x) => x,
            FastHome::Local | FastHome::Stack(_) => {
                if let ValState::InFlt(x) = self.c.val_state[d.0 as usize] {
                    return x;
                }
                let avoid = self.release_dying(true, avoid);
                self.alloc(true, avoid)
            }
            _ => XS,
        }
    }

    fn fin_f(&mut self, d: VReg, x: u8) {
        match self.home(d.0) {
            FastHome::Local => self.c.claim(true, x, d.0, false),
            FastHome::Stack(_) => self.c.claim(true, x, d.0, true),
            _ => {}
        }
    }

    /// A value that a register `reg` of its bank holds now (a call's result, a parameter) is
    /// `v`'s: moved to its pinned register, or the cache takes the register.
    fn def_from(&mut self, v: VReg, flt: bool, reg: u8) {
        match self.home(v.0) {
            FastHome::PinnedInt(r) => self.a.mov_rr(r, reg),
            FastHome::PinnedFlt(x) => self.a.movf_rr(true, x, reg),
            FastHome::Local => self.c.claim(flt, reg, v.0, false),
            FastHome::Stack(_) => self.c.claim(flt, reg, v.0, true),
            FastHome::Remat | FastHome::Dead => {}
        }
    }

    /// Rebuilds a pure value into integer register `r` (flag-neutral: a compare's flags may be
    /// waiting for their reader).
    fn remat_i(&mut self, r: u8, v: u32) {
        if let Some(off) = self.p.frame_addr(v) {
            let (b, d) = self.fa_i64(off).expect("fast_emit slot_ptr offset bounded to <= 1 GiB");
            self.a.lea(r, b, d);
            return;
        }
        match self.p.v_remat[v as usize] {
            FastRemat::Const(k) => self.a.mov_ri_nf(r, k),
            FastRemat::FConst(bits, _) => self.a.mov_ri_nf(r, bits as i64),
            FastRemat::Sym(s) => self.mov_reloc(r, Reloc::Sym(s)),
            FastRemat::Thunk(id) => self.mov_reloc(r, Reloc::Thunk(id)),
            FastRemat::No => self.a.mov_ri_nf(r, 0),
        }
    }

    fn remat_f(&mut self, x: u8, v: u32) {
        match self.p.v_remat[v as usize] {
            FastRemat::FConst(bits, f64_) => self.fconst_into(x, bits, f64_),
            _ => self.a.sse_rr(0, 0x57, x, x, false),
        }
    }

    /// Where a value is for a parallel move (its pinned / cached register, its frame word, or
    /// rebuilt: `K`).
    fn mloc(&self, v: VReg) -> MLoc {
        let v = v.0;
        match self.home(v) {
            FastHome::PinnedInt(r) => MLoc::R(r),
            FastHome::PinnedFlt(x) => MLoc::F(x),
            FastHome::Remat | FastHome::Dead => MLoc::K(v),
            h => match self.c.val_state[v as usize] {
                ValState::InInt(r) => MLoc::R(r),
                ValState::InFlt(x) => MLoc::F(x),
                ValState::Evicted(off) => MLoc::M(off),
                ValState::Home => match h {
                    FastHome::Stack(off) => MLoc::M(off),
                    _ => MLoc::K(v),
                },
            },
        }
    }

    /// A sequentialised parallel move (cycles through r10 / XS); memory is the plan's frame
    /// offsets.
    fn moves(&mut self, mv: &[(MLoc, MLoc)]) {
        for &(d, s) in crate::fast_emit::ordered_moves(mv, R10, XS).iter() {
            if d == s { continue; }
            match (d, s) {
                (MLoc::R(d), MLoc::R(s)) => self.a.mov_rr(d, s),
                (MLoc::F(d), MLoc::F(s)) => self.a.movf_rr(true, d, s),
                (MLoc::R(d), MLoc::M(o)) => self.ld64(d, o),
                (MLoc::F(d), MLoc::M(o)) => self.ldf(d, o),
                (MLoc::M(o), MLoc::R(s)) => self.st64(o, s),
                (MLoc::M(o), MLoc::F(s)) => self.stf(o, s),
                (MLoc::M(o), MLoc::M(p)) => {
                    self.ld64(R10, p);
                    self.st64(o, R10);
                }
                (MLoc::M(o), MLoc::K(v)) => {
                    self.remat_i(R10, v);
                    self.st64(o, R10);
                }
                (MLoc::R(d), MLoc::K(v)) => self.remat_i(d, v),
                (MLoc::F(d), MLoc::K(v)) => self.remat_f(d, v),
                (MLoc::R(d), MLoc::F(s)) => self.a.movq_rx(d, s, true),
                (MLoc::F(d), MLoc::R(s)) => self.a.movq_xr(d, s, true),
                (d, s) => unreachable!("fast_emit move {:?} <- {:?}", d, s),
            }
        }
    }

    /// A general register for a short sequence, never one of `avoid`: a free one of the pool,
    /// else an occupied one the caller saves around its use (true).
    fn tmp_gp(&self, avoid: u32) -> (u8, bool) {
        let pool = X64_FAST.caller_int;
        if let Some(&r) = pool.iter().find(|&&r| avoid & (1 << r) == 0 && self.c.owner(false, r) == FREE) {
            return (r, false);
        }
        let r = *pool.iter().find(|&&r| avoid & (1 << r) == 0).expect("fast_emit: a free register");
        (r, true)
    }

    /// Whether a fixed register an operation writes must be saved around it: it holds a cached
    /// value that is read later (not a block-local one read for the last time here) and is not
    /// the result's own register.
    fn occupied(&self, r: u8, rd: u8) -> bool {
        let o = self.c.owner(false, r);
        r != rd && o != FREE && !(o < self.m.n_vregs && self.home(o) == FastHome::Local && self.p.life[o as usize].last_use <= self.pos)
    }

    // ---- relocated values, constants, TLS (as Gen)

    /// `mov rd, [rip + pool]`: a relocated value from the address pool after the code.
    fn mov_reloc(&mut self, rd: u8, r: Reloc) {
        let p = self.a.pos();
        self.a.rex(true, rd, 0, 0, false);
        self.a.byte(0x8b);
        self.a.byte(((rd & 7) << 3) | 5);
        let at = self.a.pos();
        self.a.u32(0);
        self.apool.push((at, r));
        self.a.neutral(p);
    }

    fn call_reloc(&mut self, r: Reloc) {
        self.a.byte(0xe8);
        let at = self.a.pos();
        self.a.u32(0);
        self.relocs.push(RelocAt { at: at as u32, kind: RelocKind::X64Branch32, target: r });
    }

    fn call_far(&mut self, r: Reloc) {
        if self.near {
            self.call_reloc(r);
        } else {
            self.mov_reloc(R11, r);
            self.a.call_r(R11);
        }
    }

    /// x = the float constant (`xorps` for +0.0, else `movsd` / `movss` from the pool)
    fn fconst_into(&mut self, x: u8, bits: u64, f64_: bool) {
        if bits == 0 {
            self.a.sse_rr(0, 0x57, x, x, false);
            return;
        }
        self.a.byte(if f64_ { 0xf2 } else { 0xf3 });
        self.a.rex(false, x, 0, 0, false);
        self.a.byte(0x0f);
        self.a.byte(0x10);
        self.a.byte(((x & 7) << 3) | 5);
        let at = self.a.pos();
        self.a.u32(0);
        self.fpool.push((at, if f64_ { bits } else { bits & 0xffff_ffff }));
    }

    /// `op xd, [rip + c]` (legacy SSE, scalar: reads the pool entry's low 4 / 8 bytes)
    fn sse_pool(&mut self, pfx: u8, op: u8, xd: u8, bits: u64) {
        self.a.byte(pfx);
        self.a.rex(false, xd, 0, 0, false);
        self.a.byte(0x0f);
        self.a.byte(op);
        self.a.byte(((xd & 7) << 3) | 5);
        let at = self.a.pos();
        self.a.u32(0);
        self.fpool.push((at, bits));
    }

    /// This thread's thread-local block in r11 (Gen::tls_block_r11, the two-load key in r10, not
    /// rax: rax is a cache register here); a null block goes to the cold `tls_slow` call.
    fn tls_block_r11(&mut self) {
        let (p, none) = if TLS_TWO_LOAD {
            self.mov_reloc(R10, Reloc::TlsKey);
            // mov r11, r10; sar r11, 32; mov r11, seg:[r11]
            self.a.b.extend_from_slice(&[0x4d, 0x89, 0xd3, 0x49, 0xc1, 0xfb, 0x20, TLS_SEG, 0x4d, 0x8b, 0x1b]);
            self.a.test_rr(R11, R11);
            let none = self.a.jcc32(CC_E);
            // mov r10d, r10d; mov r11, [r11 + r10]
            self.a.b.extend_from_slice(&[0x45, 0x89, 0xd2, 0x4f, 0x8b, 0x1c, 0x13]);
            self.a.test_rr(R11, R11);
            (self.a.jcc32(CC_E), Some(none))
        } else {
            // mov r11, fs:[disp32]
            self.a.b.extend_from_slice(&[TLS_SEG, 0x4c, 0x8b, 0x1c, 0x25]);
            let at = self.a.pos() as u32;
            self.a.u32(0);
            self.relocs.push(RelocAt { at, kind: RelocKind::Imm32, target: Reloc::TlsKey });
            self.a.test_rr(R11, R11);
            (self.a.jcc32(CC_E), None)
        };
        let back = self.a.pos();
        self.tls_cold.push((p, none, back));
    }

    /// The `tls_slow` calls of the inline TLS reads, after the body. `tls_slow` preserves every
    /// register but rax and r11: rax (a cache register) waits in r10 across it. rsp is the
    /// body's at the call (16-aligned; the unwinder's frame walk needs nothing staged).
    fn tls_cold_stubs(&mut self) {
        for (p, none, back) in std::mem::take(&mut self.tls_cold) {
            let at = self.a.pos();
            self.a.patch(p, at);
            if let Some(none) = none {
                self.a.patch(none, at);
            }
            self.a.mov_rr(R10, RAX);
            if self.near {
                self.call_reloc(Reloc::TlsSlow);
            } else {
                self.mov_reloc(RAX, Reloc::TlsSlow);
                self.a.call_r(RAX);
            }
            self.a.mov_rr(RAX, R10);
            let j = self.a.jmp32();
            self.a.patch(j, back);
        }
    }

    // ---- frame

    /// Touches each page of a frame bigger than one, top down (r11 walks, r10 counts).
    fn stack_probe(&mut self, frame: i32) {
        const PAGE: i32 = 4096;
        if frame <= PAGE {
            return;
        }
        self.a.mov_rr(R11, RSP);
        let n = frame / PAGE;
        let body = |a: &mut Asm| {
            // sub r11, 4096 ; or byte [r11], 0
            a.b.extend_from_slice(&[0x49, 0x81, 0xeb, 0x00, 0x10, 0x00, 0x00]);
            a.b.extend_from_slice(&[0x41, 0x80, 0x0b, 0x00]);
        };
        if n <= 16 {
            for _ in 0..n {
                body(&mut self.a);
            }
            return;
        }
        self.a.mov_ri(R10, n as i64);
        let top = self.a.pos();
        body(&mut self.a);
        // dec r10 ; jnz top
        self.a.b.extend_from_slice(&[0x49, 0xff, 0xca]);
        let p = self.a.jcc32(CC_NE);
        self.a.patch(p, top);
    }

    fn epilogue(&mut self) {
        if !self.m.frameless {
            let n = self.p.used_callee_int.len();
            let saved = 8 * n as i32;
            if self.m.frame_bytes != saved {
                self.a.lea(RSP, RBP, -saved);
            }
            for k in (0..n).rev() {
                let r = self.p.used_callee_int[k];
                self.a.pop(r);
            }
            self.a.pop(RBP);
        }
        self.a.ret();
    }

    /// Parameters into their homes: pinned registers and frame words now; block-local ones
    /// stay where they arrive (block 0's cache takes them).
    fn params_prologue(&mut self) {
        let f = self.f;
        let (mut ni, mut nf, mut k) = (0usize, 0u8, 0i32);
        for p in &f.params {
            let flt = self.is_flt(p.0);
            let src = if !flt && ni < INT_ARGS.len() {
                ni += 1;
                Some(INT_ARGS[ni - 1])
            } else if flt && nf < 8 {
                nf += 1;
                Some(nf - 1)
            } else {
                None
            };
            let h = self.home(p.0);
            match src {
                Some(r) => {
                    // Incoming registers and pinned registers are disjoint.
                    match h {
                        FastHome::PinnedInt(d) => self.a.mov_rr(d, r),
                        FastHome::PinnedFlt(d) => self.a.movf_rr(true, d, r),
                        FastHome::Stack(o) if flt => self.stf(o, r),
                        FastHome::Stack(o) => self.st64(o, r),
                        FastHome::Local => self.seeds.push((p.0, flt, r as i32, true)),
                        FastHome::Remat | FastHome::Dead => {}
                    }
                }
                None => {
                    // [rbp + 16 + 8k] = the plan's offset frame + 16 + 8k
                    let at = self.m.frame_bytes + 16 + 8 * k;
                    k += 1;
                    match h {
                        FastHome::PinnedInt(d) => self.ld64(d, at),
                        FastHome::PinnedFlt(d) => self.ldf(d, at),
                        FastHome::Stack(o) if flt => {
                            self.ldf(XS, at);
                            self.stf(o, XS);
                        }
                        FastHome::Stack(o) => {
                            self.ld64(R10, at);
                            self.st64(o, R10);
                        }
                        // already its frame word
                        FastHome::Local => self.seeds.push((p.0, flt, at, false)),
                        FastHome::Remat | FastHome::Dead => {}
                    }
                }
            }
        }
    }

    // ---- the function

    fn gen(&mut self) {
        let f = self.f;
        let nb = f.blocks.len();
        if !self.m.frameless {
            self.a.push(RBP);
            self.a.mov_rr(RBP, RSP);
            for k in 0..self.p.used_callee_int.len() {
                let r = self.p.used_callee_int[k];
                self.a.push(r);
            }
            let sub = self.m.frame_bytes - 8 * self.p.used_callee_int.len() as i32;
            self.stack_probe(sub);
            self.a.sub_rsp(sub as u32);
        }
        if let Some(d) = self.m.dom_slot {
            // the thread's domain base (slot 0 of its thread-local block), once
            self.tls_block_r11();
            self.a.load64(R11, R11, 0);
            self.st64(d, R11);
        }
        self.params_prologue();

        self.block_pos.clear();
        self.block_pos.resize(nb, 0);
        self.next_block.clear();
        self.next_block.resize(nb, u32::MAX);
        let mut next = u32::MAX;
        for bi in (0..nb).rev() {
            self.next_block[bi] = next;
            if self.p.reach[bi] {
                next = bi as u32;
            }
        }
        for bi in 0..nb {
            self.block_pos[bi] = self.a.pos();
            if !self.p.reach[bi] {
                continue;
            }
            self.c.begin_block();
            let b = &f.blocks[bi];
            self.bypass_here = self.bypass && b.count > 0.0;
            if bi == 0 {
                for k in 0..self.seeds.len() {
                    let (v, flt, at, reg) = self.seeds[k];
                    if reg {
                        self.c.claim(flt, at as u8, v, false);
                    } else {
                        self.c.local_spill[v as usize] = at;
                        self.c.set(v, ValState::Evicted(at));
                    }
                }
            }
            let n = b.insts.len();
            let start = self.p.block_start[bi];
            // the compare the branch reads, emitted with it (cmp + jcc)
            let fused = match (&b.term, b.insts.last()) {
                (Term::Branch(c, ..), Some(last)) => match Cmp::of(last) {
                    Some((d, cmp)) if d == *c && self.p.life[c.0 as usize].uses == 1 && self.p.life[c.0 as usize].defs == 1 && self.home(c.0) == FastHome::Local => Some(cmp),
                    _ => None,
                },
                _ => None,
            };
            for (ii, i) in b.insts.iter().enumerate() {
                crate::fast_emit::note_pos(&mut self.pc_map, self.a.pos() as u32, b.pos[ii]);
                if self.rir_map_on {
                    self.rir_map.push((self.a.pos() as u32, bi as u32, ii as u32));
                }
                if fused.is_some() && ii + 1 == n {
                    continue;
                }
                self.pos = start + ii as u32;
                self.inst(i);
            }
            crate::fast_emit::note_pos(&mut self.pc_map, self.a.pos() as u32, b.term_pos);
            if self.rir_map_on {
                self.rir_map.push((self.a.pos() as u32, bi as u32, u32::MAX));
            }
            // a fused compare reads its operands at its own position: they are live there (a
            // cache allocation for one never takes the other's register)
            self.pos = start + n as u32 - u32::from(fused.is_some());
            self.term(bi, fused);
        }
        self.bypass_here = false;
        self.compact();
        let mut unwind_tab: Vec<(u32, u32)> = Vec::with_capacity(self.pads.len());
        for &(ret, pad) in &self.pads {
            unwind_tab.push((ret as u32, self.block_pos[pad as usize] as u32));
        }
        for (at, start, t) in std::mem::take(&mut self.jt_fix) {
            let rel = self.block_pos[t as usize] as i64 - start as i64;
            self.a.b[at..at + 4].copy_from_slice(&(rel as i32).to_le_bytes());
        }
        self.tls_cold_stubs();
        self.text_len = self.a.pos();
        // float constant pool (8-byte entries, deduplicated), then the address pool
        if !self.fpool.is_empty() {
            while self.a.pos() % 8 != 0 {
                self.a.byte(0xcc);
            }
            let mut placed: Vec<(u64, usize)> = Vec::new();
            for k in 0..self.fpool.len() {
                let (at, bits) = self.fpool[k];
                let addr = match placed.iter().find(|p| p.0 == bits) {
                    Some(p) => p.1,
                    None => {
                        let addr = self.a.pos();
                        self.a.u64(bits);
                        placed.push((bits, addr));
                        addr
                    }
                };
                self.a.patch(at, addr);
            }
        }
        if !self.apool.is_empty() {
            while self.a.pos() % 8 != 0 {
                self.a.byte(0xcc);
            }
            let mut placed: Vec<(Reloc, usize)> = Vec::new();
            for k in 0..self.apool.len() {
                let (at, r) = self.apool[k];
                let addr = match placed.iter().find(|p| p.0 == r) {
                    Some(p) => p.1,
                    None => {
                        let a2 = self.a.pos();
                        self.a.u64(0);
                        placed.push((r, a2));
                        self.relocs.push(RelocAt { at: a2 as u32, kind: RelocKind::Pool64, target: r });
                        a2
                    }
                };
                self.a.patch(at, addr);
            }
        }
        // unwind info for the runtime's frame walk (rir::unwind_info_words), 4-byte aligned:
        // rbp - rsp is the whole frame at every call, nothing staged
        while self.a.pos() % 4 != 0 {
            self.a.byte(0xcc);
        }
        let saved: Vec<u32> = self.p.used_callee_int.iter().map(|r| *r as u32).collect();
        for w in crate::rir::unwind_info_words(&saved, &unwind_tab, &[], self.m.frame_bytes as u32) {
            self.a.u32(w);
        }
    }

    /// The block branches relaxed (rel8 where it reaches, Gen::compact_branches): the code
    /// copied once with each site's final form, every recorded position moved with it.
    fn compact(&mut self) {
        if self.sites.is_empty() {
            return;
        }
        let mut sites = std::mem::take(&mut self.sites);
        let raw_blocks = self.block_pos.clone();
        relax_branches(&mut sites, &raw_blocks, &mut self.block_pos, &[]);
        let mut offsets = OffsetCursor { sites: &sites, passed: 0 };
        // the relaxed code goes to the spare buffer, the raw one becomes the spare (EmitScratch)
        let raw = std::mem::replace(&mut self.a.b, std::mem::take(&mut self.b_spare));
        self.a.b.clear();
        self.a.b.reserve_exact(offsets.at(raw.len()));
        let mut copied = 0;
        for s in &sites {
            self.a.b.extend_from_slice(&raw[copied..s.raw]);
            debug_assert_eq!(self.a.pos(), s.pos);
            copied = s.raw + s.raw_len();
            if let BranchFragment::Jump { op, target } = s.fragment {
                let dest = self.block_pos[target as usize];
                if s.len == 2 {
                    let rel = i8::try_from(dest as i64 - (s.pos as i64 + 2)).expect("relaxed x64 branch");
                    self.a.b.extend_from_slice(&[op, rel as u8]);
                } else {
                    self.a.b.extend_from_slice(&raw[s.raw..copied]);
                    self.a.patch(s.pos + s.len - 4, dest);
                }
            }
        }
        self.a.b.extend_from_slice(&raw[copied..]);
        for (p, start, _) in &mut self.jt_fix {
            *p = offsets.at(*p);
            *start = offsets.at(*start);
        }
        for (p, _) in &mut self.pads {
            *p = offsets.at(*p);
        }
        for (p, none, back) in &mut self.tls_cold {
            *p = offsets.at(*p);
            if let Some(n) = none {
                *n = offsets.at(*n);
            }
            *back = offsets.at(*back);
        }
        for (p, _) in &mut self.pc_map {
            *p = offsets.at(*p as usize) as u32;
        }
        for (_, p) in &mut self.vars.calls {
            *p = offsets.at(*p as usize) as u32;
        }
        for (p, _, _) in &mut self.rir_map {
            *p = offsets.at(*p as usize) as u32;
        }
        for r in &mut self.relocs {
            r.at = offsets.at(r.at as usize) as u32;
        }
        for (p, _) in &mut self.fpool {
            *p = offsets.at(*p);
        }
        for (p, _) in &mut self.apool {
            *p = offsets.at(*p);
        }
        self.b_spare = raw;
        // the buffer back for the next body (EmitScratch::sites)
        sites.clear();
        self.sites = sites;
    }

    // ---- control flow

    fn jump_to(&mut self, target: u32, bi: usize) {
        if self.next_block[bi] != target {
            self.sites.push(BranchSite { raw: self.a.pos(), pos: 0, len: 2, fragment: BranchFragment::Jump { op: 0xeb, target } });
            self.a.jmp32();
        }
    }

    fn jcc_to(&mut self, cc: u8, target: u32) {
        self.sites.push(BranchSite { raw: self.a.pos(), pos: 0, len: 2, fragment: BranchFragment::Jump { op: 0x70 | cc, target } });
        self.a.jcc32(cc);
    }

    /// to `tt` when `cc` holds, else `ff` (the one laid out next falls through)
    fn branch_cc(&mut self, cc: u8, tt: u32, ff: u32, bi: usize) {
        if tt == self.next_block[bi] {
            self.jcc_to(cc ^ 1, ff);
        } else {
            self.jcc_to(cc, tt);
            self.jump_to(ff, bi);
        }
    }

    /// cmp r, k (imm8 / imm32 sign-extended; a wider k from r11; `test r, r` for 0)
    fn cmp_imm(&mut self, r: u8, k: i64) {
        if k == 0 {
            self.a.alu_rr(0x85, r, r);
            return;
        }
        if k as i32 as i64 != k {
            self.a.mov_ri(R11, k);
            self.a.alu_rr(0x39, r, R11);
            return;
        }
        self.a.rex(true, 0, 0, r, false);
        if (-128..128).contains(&k) {
            self.a.byte(0x83);
            self.a.modrm_rr(7, r);
            self.a.byte(k as i8 as u8);
        } else {
            self.a.byte(0x81);
            self.a.modrm_rr(7, r);
            self.a.u32(k as i32 as u32);
        }
    }

    /// ucomiss / ucomisd of a float compare, operands in the order its condition reads them
    /// (`a < b` is `b > a`: CF / ZF answer every ordered condition, unordered is false); the
    /// condition code for true.
    fn fcmp(&mut self, c: Cond, f64_: bool, xa: u8, xb: u8) -> u8 {
        let pfx = if f64_ { 0x66 } else { 0 };
        match c {
            Cond::Lt | Cond::Le => self.a.sse_rr(pfx, 0x2e, xb, xa, false),
            _ => self.a.sse_rr(pfx, 0x2e, xa, xb, false),
        }
        match c {
            Cond::Lt | Cond::Gt => CC_A,
            Cond::Le | Cond::Ge => CC_AE,
            Cond::Eq => CC_E,
            Cond::Ne => CC_NE,
        }
    }

    fn term(&mut self, bi: usize, fused: Option<Cmp>) {
        let f = self.f;
        match &f.blocks[bi].term {
            Term::Jump(t) => {
                self.flush_dirty();
                self.jump_to(*t, bi);
            }
            Term::Branch(c, tt, ff) => {
                let (tt, ff) = (*tt, *ff);
                let mut av = 0u32;
                let cc = match fused {
                    Some(Cmp::R(cnd, sg, a, b)) => {
                        let ra = self.use_i(a, R10, &mut av);
                        let rb = self.use_i(b, R11, &mut av);
                        self.flush_dirty();
                        self.a.alu_rr(0x39, ra, rb);
                        icc(cnd, sg)
                    }
                    Some(Cmp::K(cnd, sg, a, k)) => {
                        let ra = self.use_i(a, R10, &mut av);
                        self.flush_dirty();
                        self.cmp_imm(ra, k);
                        icc(cnd, sg)
                    }
                    Some(Cmp::F(cnd, w, a, b)) => {
                        let xa = self.use_f(a, XS, &mut av);
                        let xb = self.use_f(b, XS2, &mut av);
                        self.flush_dirty();
                        let cc = self.fcmp(cnd, w, xa, xb);
                        // unordered: Eq false, Ne true
                        match cnd {
                            Cond::Eq => self.jcc_to(CC_P, ff),
                            Cond::Ne => self.jcc_to(CC_P, tt),
                            _ => {}
                        }
                        cc
                    }
                    Some(Cmp::O(..)) => unreachable!("no overflow compares before the backend's passes"),
                    None => {
                        let r = self.use_i(*c, R10, &mut av);
                        self.flush_dirty();
                        self.a.test_rr(r, r);
                        CC_NE
                    }
                };
                self.branch_cc(cc, tt, ff, bi);
            }
            Term::Switch(_, tab) if tab.targets.is_empty() => {
                self.flush_dirty();
                self.jump_to(tab.default, bi);
            }
            Term::Switch(x, tab) => {
                // r10 = x - min; if r10 >u len - 1 { default }; jump through the table
                let mut av = 0u32;
                let r = self.use_i(*x, R10, &mut av);
                self.a.mov_rr(R10, r);
                self.flush_dirty();
                if tab.min == 0 {
                } else if tab.min as i32 as i64 == tab.min {
                    // sub r10, imm32
                    self.a.b.extend_from_slice(&[0x49, 0x81, 0xea]);
                    self.a.u32(tab.min as i32 as u32);
                } else {
                    self.a.mov_ri(R11, tab.min);
                    self.a.alu_rr(0x29, R10, R11);
                }
                // cmp r10, imm32
                self.a.b.extend_from_slice(&[0x49, 0x81, 0xfa]);
                self.a.u32(tab.targets.len() as u32 - 1);
                self.jcc_to(CC_A, tab.default);
                // lea r11, [rip + table]
                self.a.b.extend_from_slice(&[0x4c, 0x8d, 0x1d]);
                let at = self.a.pos();
                self.a.u32(0);
                // movsxd r10, dword [r11 + r10 * 4]; add r10, r11; jmp r10
                self.a.b.extend_from_slice(&[0x4f, 0x63, 0x14, 0x93, 0x4d, 0x01, 0xda, 0x41, 0xff, 0xe2]);
                let start = self.a.pos();
                self.a.patch(at, start);
                for &t in &tab.targets {
                    let p = self.a.pos();
                    self.a.u32(0);
                    self.jt_fix.push((p, start, t));
                }
            }
            Term::Ret(vals) => {
                // at most two of each bank (prepare_fast)
                let mut mv = [(MLoc::K(0), MLoc::K(0)); 4];
                let (mut ni, mut nf) = (0usize, 0u8);
                for (k, v) in vals.iter().enumerate() {
                    let dst = if self.is_flt(v.0) {
                        nf += 1;
                        MLoc::F(nf - 1)
                    } else {
                        ni += 1;
                        MLoc::R([RAX, RDX][ni - 1])
                    };
                    mv[k] = (dst, self.mloc(*v));
                }
                self.moves(&mv[..vals.len()]);
                self.epilogue();
            }
            Term::Unreachable => self.a.ud2(),
            Term::Invoke(normal, unwind) => {
                // everything was home at the call (flush before it): the unwinder lands on the
                // pad itself
                self.pads.push((self.last_call_ret, *unwind));
                self.flush_dirty();
                self.jump_to(*normal, bi);
            }
            Term::Resume => {
                self.call_far(Reloc::Resume);
                self.a.ud2();
            }
            Term::BranchCmp(..) => unreachable!("rejected by the plan"),
        }
    }

    // ---- instructions

    fn inst(&mut self, i: &Inst) {
        if let Some(d) = pure_def(i) {
            if matches!(self.home(d.0), FastHome::Remat | FastHome::Dead) {
                return;
            }
        }
        match i {
            Inst::Iconst(d, k) => {
                let rd = self.def_i(*d, 0);
                self.a.mov_ri(rd, *k);
                self.fin_i(*d, rd);
            }
            Inst::Fconst(d, bits, f64_) => {
                let xd = self.def_f(*d, 0);
                self.fconst_into(xd, *bits, *f64_);
                self.fin_f(*d, xd);
            }
            Inst::Mov(d, s) => self.mov(*d, *s),
            Inst::IBin(op, it, d, a, b) => self.ibin(*op, *it, *d, *a, *b),
            Inst::IBinI(op, it, d, a, k) => self.ibin_imm(*op, *it, *d, *a, *k),
            Inst::IBit(o, d, a) => {
                let mut av = 0;
                let ra = self.use_i(*a, R10, &mut av);
                let rd = self.def_i(*d, av);
                match o {
                    BitOp::Popcnt => self.a.f3_rr(0xb8, rd, ra),
                    BitOp::Ctz => self.a.f3_rr(0xbc, rd, ra),
                    BitOp::Clz => self.a.f3_rr(0xbd, rd, ra),
                    BitOp::Bswap => {
                        self.a.mov_rr(rd, ra);
                        self.a.bswap(rd);
                    }
                    BitOp::Rev => unreachable!("fast_emit: rejected by the plan (no x86 instruction)"),
                }
                self.fin_i(*d, rd);
            }
            Inst::INeg(it, d, a) | Inst::INot(it, d, a) => {
                let mut av = 0;
                let ra = self.use_i(*a, R10, &mut av);
                let rd = self.def_i(*d, av);
                self.a.mov_rr(rd, ra);
                self.a.grp3(if matches!(i, Inst::INeg(..)) { 3 } else { 2 }, rd);
                self.a.extend(rd, it.bits, it.signed);
                self.fin_i(*d, rd);
            }
            Inst::ICmp(c, signed, d, a, b) => {
                let mut av = 0;
                let ra = self.use_i(*a, R10, &mut av);
                let rb = self.use_i(*b, R11, &mut av);
                self.a.alu_rr(0x39, ra, rb);
                let rd = self.def_i(*d, av);
                self.a.setcc(icc(*c, *signed), rd);
                self.a.movzx8(rd, rd);
                self.fin_i(*d, rd);
            }
            Inst::ICmpI(c, signed, d, a, k) => {
                let mut av = 0;
                let ra = self.use_i(*a, R10, &mut av);
                self.cmp_imm(ra, *k);
                let rd = self.def_i(*d, av);
                self.a.setcc(icc(*c, *signed), rd);
                self.a.movzx8(rd, rd);
                self.fin_i(*d, rd);
            }
            Inst::FCmp(c, f64_, d, a, b) => {
                let mut avf = 0;
                let xa = self.use_f(*a, XS, &mut avf);
                let xb = self.use_f(*b, XS2, &mut avf);
                let cc = self.fcmp(*c, *f64_, xa, xb);
                let rd = self.def_i(*d, 0);
                self.a.setcc(cc, rd);
                match c {
                    // ordered and equal / unordered or not equal
                    Cond::Eq | Cond::Ne => {
                        self.a.setcc(if *c == Cond::Eq { CC_NP } else { CC_P }, R11);
                        self.a.movzx8(rd, rd);
                        self.a.movzx8(R11, R11);
                        self.a.alu_rr(if *c == Cond::Eq { 0x21 } else { 0x09 }, rd, R11);
                    }
                    _ => self.a.movzx8(rd, rd),
                }
                self.fin_i(*d, rd);
            }
            Inst::FBin(op, f64_, d, a, b) => self.fbin(*op, *f64_, *d, *a, *b),
            Inst::FUnary(op, f64_, d, a) => self.funary(*op, *f64_, *d, *a),
            Inst::Conv(c, d, s) => self.conv(*c, *d, *s),
            Inst::Sel(d, c, a, b) => self.sel(*d, *c, *a, *b),
            Inst::Load(m, d, base, off) => self.load(*m, *d, *base, *off),
            Inst::Store(m, base, off, src) => self.store(*m, *base, *off, *src),
            // All x86 loads acquire. The slot scan keeps atomic addresses out of SROA.
            Inst::AtomicLoad(m, _, d, base) => self.load(*m, *d, *base, 0),
            Inst::AtomicStore(Mem::Int(n, _), AtomOrd::SeqCst, base, src) => {
                let mut av = 0;
                let rb = self.use_i(*base, R11, &mut av);
                let rs = self.use_i(*src, R10, &mut av);
                // XCHG with memory is implicitly locked. Only the scratch is overwritten.
                self.a.mov_rr(R10, rs);
                if *n == 2 { self.a.byte(0x66); }
                self.a.rex(*n == 8, R10, 0, rb, *n == 1);
                self.a.byte(if *n == 1 { 0x86 } else { 0x87 });
                self.a.modrm_mem(R10, rb, 0);
            }
            Inst::AtomicStore(m, _, base, src) => self.store(*m, *base, 0, *src),
            Inst::Fence(order, single) => {
                if !*single && *order == AtomOrd::SeqCst {
                    self.a.b.extend_from_slice(&[0x0f, 0xae, 0xf0]); // mfence
                }
            }
            Inst::LoadX(m, d, base, idx, sh, off) => {
                let mut av = 0;
                let ri = self.use_i(*idx, R10, &mut av);
                let (rb, o) = self.base_disp(*base, *off, &mut av);
                self.load_mem(*m, *d, rb, o, Some((ri, *sh)), av);
            }
            Inst::StoreX(m, base, idx, sh, off, src) => {
                let mut av = 0;
                let ri = self.use_i(*idx, R10, &mut av);
                let (rb, o) = self.base_disp(*base, *off, &mut av);
                match *m {
                    Mem::Int(n, _) => {
                        // A rebuilt value can need r10 too. Finish the address before reading it.
                        let (rb, o, sib) = if ri == R10 {
                            self.a.sib = Some((ri, *sh));
                            self.a.lea(R11, rb, o);
                            (R11, 0, None)
                        } else { (rb, o, Some((ri, *sh))) };
                        let rs = self.use_i(*src, R10, &mut av);
                        self.a.sib = sib;
                        self.a.store_n(rb, o, rs, n);
                    }
                    Mem::F32 | Mem::F64 => {
                        let xs = self.use_f(*src, XS, &mut 0);
                        self.a.sib = Some((ri, *sh));
                        self.a.storef(*m == Mem::F64, rb, o, xs);
                    }
                }
            }
            Inst::SlotAddr(d, s) => {
                let crate::fast_emit::FastSlot::Stack(so) = self.p.slots[*s as usize] else {
                    unreachable!("fast_emit: a promoted slot's address is never built")
                };
                let rd = self.def_i(*d, 0);
                let (b, o) = self.fa(so);
                self.a.lea(rd, b, o);
                self.fin_i(*d, rd);
            }
            Inst::Addr(d, sym) => {
                let rd = self.def_i(*d, 0);
                if SymClass::of(self.sym_class, sym.id) == SymClass::Domain {
                    // the domain base from its frame word + the symbol's offset (Gen::dom_addr)
                    let (b, o) = self.fa(self.m.dom_slot.expect("a domain word"));
                    if crate::rir::domain_off_fits_imm(*sym) {
                        self.a.load64(rd, b, o);
                        let at = self.a.lea_disp32(rd, rd);
                        self.relocs.push(RelocAt { at: at as u32, kind: RelocKind::Imm32, target: Reloc::Sym(*sym) });
                    } else {
                        self.mov_reloc(rd, Reloc::Sym(*sym));
                        self.a.add_load64(rd, b, o);
                    }
                } else {
                    self.mov_reloc(rd, Reloc::Sym(*sym));
                }
                self.fin_i(*d, rd);
            }
            Inst::FnAddr(d, id) => {
                let rd = self.def_i(*d, 0);
                self.mov_reloc(rd, Reloc::Thunk(*id));
                self.fin_i(*d, rd);
            }
            Inst::Call(c, args, rets) => self.call(c, args, rets),
            Inst::Copy(dst, src, size) => self.copy(*dst, *src, *size),
            Inst::TlsAddr(d, off) => {
                self.tls_block_r11();
                // the variable's offset in the block (a symbol: it is assigned per run)
                let rd = self.def_i(*d, 0);
                self.mov_reloc(rd, Reloc::Sym(*off));
                self.a.alu_rr(0x01, rd, R11);
                self.fin_i(*d, rd);
            }
            _ => unreachable!("fast_emit: rejected by the plan: {:?}", i),
        }
    }

    fn mov(&mut self, d: VReg, s: VReg) {
        let flt = self.is_flt(d.0);
        // a block-local source read for the last time: its register is d's now (no move)
        if self.home(s.0) == FastHome::Local && self.p.life[s.0 as usize].last_use == self.pos && matches!(self.home(d.0), FastHome::Local | FastHome::Stack(_)) && self.c.reg_of(d.0).is_none() {
            if let Some(r) = self.c.reg_of(s.0) {
                self.def_from(d, flt, r);
                return;
            }
        }
        let mut av = 0;
        if flt {
            let xs = self.use_f(s, XS, &mut av);
            let xd = self.def_f(d, av);
            self.a.movf_rr(true, xd, xs);
            self.fin_f(d, xd);
        } else {
            let rs = self.use_i(s, R10, &mut av);
            let rd = self.def_i(d, av);
            self.a.mov_rr(rd, rs);
            self.fin_i(d, rd);
        }
    }

    /// The address operand of `[base + off]`: a frame slot's from rbp, else the base's register
    /// (r11 when rebuilt).
    fn base_disp(&mut self, base: VReg, off: i32, av: &mut u32) -> (u8, i32) {
        match self.p.frame_addr(base.0).and_then(|fo| self.fa_i64(fo + off as i64)) {
            Some(pair) => pair,
            None => (self.use_i(base, R11, av), off),
        }
    }

    fn load(&mut self, m: Mem, d: VReg, base: VReg, off: i32) {
        let flt = !matches!(m, Mem::Int(..));
        if let Some(cell) = self.p.cell_of(base, off) {
            // a promoted slot's field: its value, extended as the load extends
            let mut av = 0;
            let src = match (self.home(cell), self.c.reg_of(cell)) {
                (FastHome::PinnedInt(r) | FastHome::PinnedFlt(r), _) => r,
                (_, Some(r)) => {
                    av |= 1 << r;
                    r
                }
                (FastHome::Stack(home), None) => {
                    // straight from its frame word (little-endian: the low bytes)
                    let (b, o) = self.fa(home);
                    return self.load_mem(m, d, b, o, None, 0);
                }
                (h, None) => unreachable!("fast_emit: cell home {:?}", h),
            };
            if flt {
                let xd = self.def_f(d, av);
                self.a.movf_rr(true, xd, src);
                self.fin_f(d, xd);
            } else {
                let rd = self.def_i(d, av);
                match m {
                    Mem::Int(n, signed) if n < 8 => self.a.extend_from(rd, src, n * 8, signed),
                    _ => self.a.mov_rr(rd, src),
                }
                self.fin_i(d, rd);
            }
            return;
        }
        let mut av = 0;
        let (rb, o) = self.base_disp(base, off, &mut av);
        self.load_mem(m, d, rb, o, None, av);
    }

    fn load_mem(&mut self, m: Mem, d: VReg, rb: u8, o: i32, sib: Option<(u8, u8)>, av: u32) {
        // Set the SIB only after allocating the destination, which may spill.
        match m {
            Mem::Int(n, signed) => {
                let rd = self.def_i(d, av);
                self.a.sib = sib;
                self.a.load_ext(rd, rb, o, n, signed);
                self.fin_i(d, rd);
            }
            _ => {
                let xd = self.def_f(d, 0);
                self.a.sib = sib;
                self.a.loadf(m == Mem::F64, xd, rb, o);
                self.fin_f(d, xd);
            }
        }
    }

    fn store(&mut self, m: Mem, base: VReg, off: i32, src: VReg) {
        let flt = !matches!(m, Mem::Int(..));
        if let Some(cell) = self.p.cell_of(base, off) {
            self.store_cell(cell, flt, src);
            return;
        }
        // a rebuilt constant is the store's immediate (imm32, sign-extended for 8 bytes)
        let konst = match (self.home(src.0), self.p.v_remat[src.0 as usize]) {
            (FastHome::Remat, _) if self.p.v_slot_ptr[src.0 as usize].slot != NO_SLOT => None,
            (FastHome::Remat, FastRemat::Const(k)) if !flt && (m != Mem::Int(8, false) && m != Mem::Int(8, true) || k as i32 as i64 == k) => Some(k),
            (FastHome::Remat, FastRemat::FConst(0, _)) if flt => Some(0),
            _ => None,
        };
        let bytes = match m {
            Mem::Int(n, _) => n,
            Mem::F32 => 4,
            Mem::F64 => 8,
        };
        let mut av = 0;
        if let Some(k) = konst {
            let (rb, o) = self.base_disp(base, off, &mut av);
            self.a.store_imm(rb, o, k, bytes);
            return;
        }
        if flt {
            let mut avf = 0;
            let xs = self.use_f(src, XS, &mut avf);
            let (rb, o) = self.base_disp(base, off, &mut av);
            self.a.storef(m == Mem::F64, rb, o, xs);
        } else {
            let rs = self.use_i(src, R10, &mut av);
            let (rb, o) = self.base_disp(base, off, &mut av);
            self.a.store_n(rb, o, rs, bytes);
        }
    }

    /// A store into a promoted slot's field: the cell takes the value (a narrow one is extended
    /// by the loads).
    fn store_cell(&mut self, cell: u32, flt: bool, src: VReg) {
        match self.home(cell) {
            FastHome::PinnedInt(r) => {
                if matches!(self.home(src.0), FastHome::Remat | FastHome::Dead) {
                    self.remat_i(r, src.0);
                } else {
                    let mut av = 0;
                    let rs = self.use_i(src, R10, &mut av);
                    self.a.mov_rr(r, rs);
                }
            }
            FastHome::PinnedFlt(x) => {
                if matches!(self.home(src.0), FastHome::Remat | FastHome::Dead) {
                    self.remat_f(x, src.0);
                } else {
                    let mut av = 0;
                    let xs = self.use_f(src, XS, &mut av);
                    self.a.movf_rr(true, x, xs);
                }
            }
            FastHome::Stack(_) => {
                // a block-local value read for the last time: its register becomes the cell's
                if self.home(src.0) == FastHome::Local && self.p.life[src.0 as usize].last_use == self.pos {
                    if let Some(r) = self.c.reg_of(src.0) {
                        self.c.claim(flt, r, cell, true);
                        return;
                    }
                }
                let mut av = 0;
                if matches!(self.home(src.0), FastHome::Remat | FastHome::Dead) {
                    let r = match self.c.reg_of(cell) {
                        Some(r) => r,
                        None => self.alloc(flt, av),
                    };
                    if flt { self.remat_f(r, src.0) } else { self.remat_i(r, src.0) }
                    self.c.claim(flt, r, cell, true);
                    return;
                }
                let rs = if flt { self.use_f(src, XS, &mut av) } else { self.use_i(src, R10, &mut av) };
                let r = match self.c.reg_of(cell) {
                    Some(r) => r,
                    None => self.alloc(flt, av),
                };
                if flt { self.a.movf_rr(true, r, rs) } else { self.a.mov_rr(r, rs) }
                self.c.claim(flt, r, cell, true);
            }
            h => unreachable!("fast_emit: cell home {:?}", h),
        }
    }

    /// `r` = the address `v` is (a frame slot's: lea).
    fn addr_into(&mut self, r: u8, v: VReg, av: &mut u32) {
        match self.p.frame_addr(v.0) {
            Some(fo) => {
                let (b, o) = self.fa_i64(fo).expect("fast_emit slot_ptr offset bounded to <= 1 GiB");
                self.a.lea(r, b, o);
            }
            None => {
                let rv = self.use_i(v, r, av);
                self.a.mov_rr(r, rv);
            }
        }
    }

    fn copy(&mut self, dst: VReg, src: VReg, size: u32) {
        if size == 0 || self.p.same_frame_addr(dst, src) {
            return;
        }
        let mut av = 0;
        if size > 256 {
            // rep movsb (fast-string copy), rdi / rsi / rcx saved around it; the ends computed
            // first (either may sit in one of them)
            self.addr_into(R10, dst, &mut av);
            self.addr_into(R11, src, &mut av);
            self.a.push(RSI);
            self.a.push(RDI);
            self.a.push(RCX);
            self.a.mov_rr(RDI, R10);
            self.a.mov_rr(RSI, R11);
            self.a.mov_ri(RCX, size as i64);
            self.a.byte(0xf3);
            self.a.byte(0xa4);
            self.a.pop(RCX);
            self.a.pop(RDI);
            self.a.pop(RSI);
            return;
        }
        let (rd, od) = match self.p.frame_addr(dst.0) {
            Some(fo) => self.fa_i64(fo).expect("fast_emit slot_ptr offset bounded to <= 1 GiB"),
            None => (self.use_i(dst, R10, &mut av), 0),
        };
        let (rs, os) = match self.p.frame_addr(src.0) {
            Some(fo) => self.fa_i64(fo).expect("fast_emit slot_ptr offset bounded to <= 1 GiB"),
            None => (self.use_i(src, R11, &mut av), 0),
        };
        // 16 / 8 / 4-byte pieces through the float scratch (movups / movsd / movss), the same
        // pieces each time a value moves (every load reads one earlier store)
        let size = size as i32;
        let mut o = 0i32;
        while o + 16 <= size {
            self.a.sse_rm(0, 0x10, XS, rs, os + o);
            self.a.sse_rm(0, 0x11, XS, rd, od + o);
            o += 16;
        }
        for (w, f64_) in [(8, true), (4, false)] {
            if o + w <= size {
                self.a.loadf(f64_, XS, rs, os + o);
                self.a.storef(f64_, rd, od + o, XS);
                o += w;
            }
        }
        if o < size {
            // the 2 / 1-byte tail through a general register: r10 / r11 when the address is
            // not rebuilt into it (a frame address or a cached register leaves it free)
            let (t, save) = if rd != R10 {
                (R10, false)
            } else if rs != R11 {
                (R11, false)
            } else {
                self.tmp_gp(av | 1 << rd | 1 << rs)
            };
            if save {
                self.a.push(t);
            }
            for w in [2i32, 1] {
                if o + w <= size {
                    self.a.load_ext(t, rs, os + o, w as u8, false);
                    self.a.store_n(rd, od + o, t, w as u8);
                    o += w;
                }
            }
            if save {
                self.a.pop(t);
            }
        }
    }

    /// A call (Relax ABI): the cache's dirty values home, the arguments into place (overflow
    /// ones at [rsp + 8k] first, then one parallel move), the call; afterwards no caller-saved
    /// register holds anything, and the results' registers are their values'.
    fn call(&mut self, c: &Callee, args: &[VReg], rets: &[VReg]) {
        self.flush_dirty();
        // the indirect target first: argument moves may overwrite its register
        if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c {
            match self.mloc(*v) {
                MLoc::R(r) => self.a.mov_rr(R11, r),
                MLoc::M(o) => self.ld64(R11, o),
                MLoc::K(v) => self.remat_i(R11, v),
                MLoc::F(_) => unreachable!("fast_emit: a float call target"),
            }
        }
        // the register arguments' moves (at most 6 + 8: no allocation)
        let mut mv = [(MLoc::K(0), MLoc::K(0)); 16];
        let mut n_mv = 0;
        let (mut ni, mut nf, mut k) = (0usize, 0u8, 0i32);
        for a in args {
            let flt = self.is_flt(a.0);
            if !flt && ni < INT_ARGS.len() {
                mv[n_mv] = (MLoc::R(INT_ARGS[ni]), self.mloc(*a));
                n_mv += 1;
                ni += 1;
            } else if flt && nf < 8 {
                mv[n_mv] = (MLoc::F(nf), self.mloc(*a));
                n_mv += 1;
                nf += 1;
            } else {
                match self.mloc(*a) {
                    MLoc::R(r) => self.a.store64(RSP, 8 * k, r),
                    MLoc::F(x) => self.a.storef(true, RSP, 8 * k, x),
                    MLoc::M(o) => {
                        self.ld64(R10, o);
                        self.a.store64(RSP, 8 * k, R10);
                    }
                    MLoc::K(v) if flt => {
                        self.remat_f(XS, v);
                        self.a.storef(true, RSP, 8 * k, XS);
                    }
                    MLoc::K(v) => {
                        self.remat_i(R10, v);
                        self.a.store64(RSP, 8 * k, R10);
                    }
                }
                k += 1;
            }
        }
        self.moves(&mv[..n_mv]);
        match c {
            // a site that ran: through the callee's body word (r11 is no argument register)
            Callee::Fn(id) if self.bypass_here => {
                self.mov_reloc(R11, Reloc::Body(*id));
                self.a.call_mem(R11, 0);
            }
            Callee::Fn(id) | Callee::CFn(id, _) => dispatch_branch(&mut self.a, &mut self.relocs, &mut self.apool, Reloc::Call(*id), false, self.slot_form),
            Callee::Indirect(_) | Callee::CIndirect(..) => self.a.call_r(R11),
            Callee::Host(sym) | Callee::CHost(sym, _) => {
                if !self.near {
                    self.mov_reloc(R11, Reloc::Sym(*sym));
                }
                // al: the vector registers a variadic host reads
                self.a.mov_ri(RAX, nf as i64);
                if self.near {
                    self.call_reloc(Reloc::Sym(*sym));
                } else {
                    self.a.call_r(R11);
                }
            }
            _ => unreachable!("fast_emit: rejected by the plan"),
        }
        self.last_call_ret = self.a.pos();
        if !self.f.dbg.is_empty() {
            self.vars.calls.push((2 * self.pos, self.last_call_ret as u32));
        }
        if let Some(it) = crate::fast_emit::c_signature(c).and_then(|s| s.ret_narrow) {
            self.a.extend(RAX, it.bits, it.signed);
        }
        // every caller-saved register is the callee's now
        self.c.reset();
        let (mut ri, mut rf) = (0usize, 0u8);
        for r in rets {
            if self.is_flt(r.0) {
                self.def_from(*r, true, rf);
                rf += 1;
            } else {
                // at most two (prepare_fast)
                self.def_from(*r, false, [RAX, RDX][ri]);
                ri += 1;
            }
        }
    }

    /// d = a op b for the operations that need rax / rdx (div, idiv, mul, imul r/m): computed
    /// with the occupied ones saved around, the result through r10.
    fn muldiv(&mut self, op: IOp, it: IntTy, rd: u8, ra: u8, rb: u8) {
        // the divisor / multiplier out of rax and rdx (ra never is r11: its scratch is r10)
        let rb2 = if rb == RAX || rb == RDX {
            self.a.mov_rr(R11, rb);
            R11
        } else {
            rb
        };
        let (save_ax, save_dx) = (self.occupied(RAX, rd), self.occupied(RDX, rd));
        if save_ax {
            self.a.push(RAX);
        }
        if save_dx {
            self.a.push(RDX);
        }
        self.a.mov_rr(RAX, ra);
        match op {
            IOp::MulHi => {
                // rdx:rax = rax * rb
                self.a.grp3(if it.signed { 5 } else { 4 }, rb2);
                self.a.mov_rr(R10, RDX);
            }
            _ => {
                if it.signed {
                    self.a.cqo();
                    self.a.grp3(7, rb2);
                } else {
                    self.a.mov_ri(RDX, 0);
                    self.a.grp3(6, rb2);
                }
                self.a.extend_from(R10, if op == IOp::Div { RAX } else { RDX }, it.bits, it.signed);
            }
        }
        if save_dx {
            self.a.pop(RDX);
        }
        if save_ax {
            self.a.pop(RAX);
        }
        self.a.mov_rr(rd, R10);
    }

    /// d = a shifted / rotated by b in cl (no BMI2, or a rotate): computed in r10, rcx saved
    /// around when it holds another value.
    fn shift_cl(&mut self, op: IOp, it: IntTy, rd: u8, ra: u8, rb: u8) {
        self.a.mov_rr(R10, ra);
        let save = rb != RCX && self.occupied(RCX, rd);
        if save {
            self.a.push(RCX);
        }
        self.a.mov_rr(RCX, rb);
        match op {
            IOp::Rotl => {
                // rol by cl in the type's width (passes::rotl), then the canonical extension
                self.a.rol(it.bits, R10, None);
                if it.bits < 64 && it != U32 {
                    self.a.extend(R10, it.bits, it.signed);
                }
            }
            _ if it == U32 => {
                // 32-bit shift by cl: zero-extends, count mod 32
                self.a.rex(false, 0, 0, R10, false);
                self.a.byte(0xd3);
                self.a.modrm_rr(if op == IOp::Shl { 4 } else { 5 }, R10);
            }
            _ => {
                let ext = match op {
                    IOp::Shl => 4,
                    _ if it.signed => 7,
                    _ => 5,
                };
                self.a.shift_cl(ext, R10);
                self.a.extend(R10, it.bits, it.signed);
            }
        }
        if save {
            self.a.pop(RCX);
        }
        self.a.mov_rr(rd, R10);
    }

    fn ibin(&mut self, op: IOp, it: IntTy, d: VReg, a: VReg, b: VReg) {
        let mut av = 0;
        let ra = self.use_i(a, R10, &mut av);
        let rb = self.use_i(b, R11, &mut av);
        let rd = self.def_i(d, av);
        match op {
            IOp::MulHi | IOp::Div | IOp::Rem => {
                self.muldiv(op, it, rd, ra, rb);
                self.fin_i(d, rd);
                return;
            }
            // BMI2 shlx / shrx / sarx: any registers, flags untouched (no rcx)
            IOp::Shl | IOp::Shr if self.bmi2 => {
                let w = it != U32;
                let pp = match op {
                    IOp::Shl => 1,
                    _ if it.signed && w => 2,
                    _ => 3,
                };
                self.a.vex_rr(pp, 2, w, 0xf7, rd, rb, ra);
                if w {
                    self.a.extend(rd, it.bits, it.signed);
                }
                self.fin_i(d, rd);
                return;
            }
            IOp::Shl | IOp::Shr | IOp::Rotl => {
                self.shift_cl(op, it, rd, ra, rb);
                self.fin_i(d, rd);
                return;
            }
            _ => {}
        }
        // two-address form; when d aliases b, swap commutative operands or compute in r10
        let commutative = matches!(op, IOp::Add | IOp::Mul | IOp::And | IOp::Or | IOp::Xor);
        let (ra, rb) = if rd == rb && rd != ra && commutative { (rb, ra) } else { (ra, rb) };
        // a 64-bit sum into a third register: lea rd, [ra + rb]
        if op == IOp::Add && it.bits == 64 && rd != ra && rd != rb {
            self.a.sib = Some((rb, 0));
            self.a.lea(rd, ra, 0);
            self.fin_i(d, rd);
            return;
        }
        // d = a - b with d in b's register: neg d; add d, a
        if op == IOp::Sub && rd == rb && rd != ra && !crate::stats::opt_off(self.options, "-negadd") {
            self.a.rex(it != U32, 0, 0, rd, false);
            self.a.byte(0xf7);
            self.a.modrm_rr(3, rd);
            if it == U32 {
                self.a.alu_rr32(0x01, rd, ra);
            } else {
                self.a.alu_rr(0x01, rd, ra);
                if it.bits < 64 {
                    self.a.extend(rd, it.bits, it.signed);
                }
            }
            self.fin_i(d, rd);
            return;
        }
        // (r10: rb is never r10 -- its scratch is r11 -- and ra may be r10 already)
        let work = if rd == rb && rd != ra { R10 } else { rd };
        self.a.mov_rr(work, ra);
        if it == U32 {
            // 32-bit forms zero-extend for free
            match op {
                IOp::Add => self.a.alu_rr32(0x01, work, rb),
                IOp::Sub => self.a.alu_rr32(0x29, work, rb),
                IOp::And => self.a.alu_rr32(0x21, work, rb),
                IOp::Or => self.a.alu_rr32(0x09, work, rb),
                IOp::Xor => self.a.alu_rr32(0x31, work, rb),
                _ => {
                    // imul r32, r32
                    self.a.rex(false, work, 0, rb, false);
                    self.a.byte(0x0f);
                    self.a.byte(0xaf);
                    self.a.modrm_rr(work, rb);
                }
            }
            self.a.mov_rr(rd, work);
            self.fin_i(d, rd);
            return;
        }
        match op {
            IOp::Add => self.a.alu_rr(0x01, work, rb),
            IOp::Sub => self.a.alu_rr(0x29, work, rb),
            IOp::And => self.a.alu_rr(0x21, work, rb),
            IOp::Or => self.a.alu_rr(0x09, work, rb),
            IOp::Xor => self.a.alu_rr(0x31, work, rb),
            IOp::Mul => self.a.imul_rr(work, rb),
            _ => unreachable!("fast_emit: rejected by the plan: {:?}", op),
        }
        if it.bits < 64 && !matches!(op, IOp::And | IOp::Or | IOp::Xor) {
            self.a.extend(work, it.bits, it.signed);
        }
        self.a.mov_rr(rd, work);
        self.fin_i(d, rd);
    }

    fn ibin_imm(&mut self, op: IOp, it: IntTy, d: VReg, a: VReg, k: i64) {
        let mut av = 0;
        let ra = self.use_i(a, R10, &mut av);
        let rd = self.def_i(d, av);
        if matches!(op, IOp::Div | IOp::Rem | IOp::MulHi) {
            self.a.mov_ri(R11, k);
            self.muldiv(op, it, rd, ra, R11);
            self.fin_i(d, rd);
            return;
        }
        let w = it != U32;
        // d = a & 0xff / 0xffff / 0xffffffff: movzx / mov r32
        let mask_bits = match k {
            0xff => 8,
            0xffff => 16,
            0xffff_ffff => 32,
            _ => 0,
        };
        if op == IOp::And && mask_bits != 0 && (w || mask_bits < 32) {
            self.a.extend_from(rd, ra, mask_bits, false);
            self.fin_i(d, rd);
            return;
        }
        // x * (3, 5 or 9): `lea d, [x + x * (2, 4, 8)]`
        let lea = if op == IOp::Mul && !crate::stats::opt_off(self.options, "-mullea") { lea_multiple(k) } else { None };
        // the shared ALU forms: 83 /ext ib or 81 /ext id
        let alu_imm = |a: &mut Asm, w: bool, rd: u8, k: i64| {
            let ext = match op {
                IOp::Add => 0,
                IOp::Or => 1,
                IOp::And => 4,
                IOp::Sub => 5,
                _ => 6, // Xor
            };
            a.rex(w, 0, 0, rd, false);
            if (-128..128).contains(&k) {
                a.byte(0x83);
                a.modrm_rr(ext, rd);
                a.byte(k as i8 as u8);
            } else {
                a.byte(0x81);
                a.modrm_rr(ext, rd);
                a.u32(k as i32 as u32);
            }
        };
        if !w {
            // u32: 32-bit forms zero-extend for free (the constant's low 32 bits)
            match op {
                IOp::Mul if lea.is_some() => self.a.mul_lea(false, rd, ra, lea.unwrap()),
                IOp::Mul => {
                    self.a.rex(false, rd, 0, ra, false);
                    self.a.byte(0x69);
                    self.a.modrm_rr(rd, ra);
                    self.a.u32(k as i32 as u32);
                }
                IOp::Shl | IOp::Shr | IOp::Rotl => {
                    self.a.mov_rr(rd, ra);
                    self.a.rex(false, 0, 0, rd, false);
                    self.a.byte(0xc1);
                    self.a.modrm_rr(match op { IOp::Shl => 4, IOp::Rotl => 0, _ => 5 }, rd);
                    self.a.byte((k & 31) as u8);
                }
                IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor => {
                    self.a.mov_rr(rd, ra);
                    alu_imm(&mut self.a, false, rd, k as i32 as i64);
                }
                _ => unreachable!("fast_emit: rejected by the plan: {:?}", op),
            }
            self.fin_i(d, rd);
            return;
        }
        let add_disp = match op {
            IOp::Add => Some(k),
            IOp::Sub => Some(k.wrapping_neg()),
            _ => None,
        };
        match op {
            IOp::Mul if lea.is_some() => self.a.mul_lea(true, rd, ra, lea.unwrap()),
            IOp::Mul if k as i32 as i64 == k => {
                // imul rd, ra, imm32
                self.a.rex(true, rd, 0, ra, false);
                self.a.byte(0x69);
                self.a.modrm_rr(rd, ra);
                self.a.u32(k as i32 as u32);
            }
            // a constant outside imm32 is applied from r11, never truncated
            IOp::Mul | IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor if k as i32 as i64 != k => {
                self.a.mov_ri(R11, k);
                self.a.mov_rr(rd, ra);
                if op == IOp::Mul {
                    self.a.imul_rr(rd, R11);
                } else {
                    let opc = match op {
                        IOp::Add => 0x01,
                        IOp::Or => 0x09,
                        IOp::And => 0x21,
                        IOp::Sub => 0x29,
                        _ => 0x31, // Xor
                    };
                    self.a.alu_rr(opc, rd, R11);
                }
            }
            IOp::Rotl => {
                // rol by k in the type's width (passes::rotl); narrow results re-extended below
                self.a.mov_rr(rd, ra);
                self.a.rol(it.bits, rd, Some(k));
            }
            IOp::Shl | IOp::Shr => {
                self.a.mov_rr(rd, ra);
                let ext = match op {
                    IOp::Shl => 4,
                    _ if it.signed => 7,
                    _ => 5,
                };
                self.a.rex(true, 0, 0, rd, false);
                self.a.byte(0xc1);
                self.a.modrm_rr(ext, rd);
                self.a.byte((k & 63) as u8);
            }
            // d = a +- k into another register: lea d, [a + k]
            IOp::Add | IOp::Sub if rd != ra && add_disp.is_some_and(|v| v as i32 as i64 == v) => {
                self.a.lea(rd, ra, add_disp.unwrap() as i32);
            }
            IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor => {
                self.a.mov_rr(rd, ra);
                alu_imm(&mut self.a, true, rd, k);
            }
            _ => unreachable!("fast_emit: rejected by the plan: {:?}", op),
        }
        if it.bits < 64 && !matches!(op, IOp::And | IOp::Or | IOp::Xor) {
            self.a.extend(rd, it.bits, it.signed);
        }
        self.fin_i(d, rd);
    }

    /// A non-NaN constant rebuilt at each use (min / max give it on NaN and on a tie).
    fn non_nan_const(&self, v: VReg, f64_: bool) -> bool {
        if self.home(v.0) != FastHome::Remat {
            return false;
        }
        match self.p.v_remat[v.0 as usize] {
            FastRemat::FConst(bits, w) if w == f64_ => {
                if f64_ {
                    !f64::from_bits(bits).is_nan()
                } else {
                    !f32::from_bits(bits as u32).is_nan()
                }
            }
            _ => false,
        }
    }

    fn fbin(&mut self, op: FOp, f64_: bool, d: VReg, a: VReg, b: VReg) {
        let pfx = if f64_ { 0xf2 } else { 0xf3 };
        let opc = match op {
            FOp::Add => 0x58,
            FOp::Mul => 0x59,
            FOp::Sub => 0x5c,
            FOp::Div => 0x5e,
            FOp::Min | FOp::MinLt => 0x5d,
            FOp::Max | FOp::MaxGt => 0x5f,
        };
        let mut avf = 0;
        if matches!(op, FOp::Min | FOp::Max) {
            if self.non_nan_const(a, f64_) || self.non_nan_const(b, f64_) {
                // min / max with a non-NaN constant second: x86 returns the second operand on NaN
                // and on a tie, the constant -- Rust's answer (as Gen)
                let (x, c) = if self.non_nan_const(b, f64_) { (a, b) } else { (b, a) };
                let xo = self.use_f(x, XS, &mut avf);
                let xc = self.use_f(c, XS2, &mut avf);
                let xd = self.def_f(d, avf);
                if xd == xc && xd != xo {
                    self.a.movf_rr(true, XS, xo);
                    self.a.sse_rr(pfx, opc, XS, xc, false);
                    self.a.movf_rr(true, xd, XS);
                } else {
                    self.a.movf_rr(true, xd, xo);
                    self.a.sse_rr(pfx, opc, xd, xc, false);
                }
                self.fin_f(d, xd);
                return;
            }
            // Rust semantics: one NaN operand gives the other; equal operands give b. tmp =
            // op(a, b) (b if either is NaN); mask = b is NaN; d = mask ? a : tmp -- in XS / XS2
            // and d only (xmm0 / xmm1 are cache registers here)
            let xa = self.use_f(a, XS, &mut avf);
            let xb = self.use_f(b, XS2, &mut avf);
            self.a.movf_rr(true, XS2, xb);
            self.a.movf_rr(true, XS, xa);
            let xd = self.def_f(d, avf);
            self.a.movf_rr(true, xd, XS);
            self.a.sse_rr(pfx, opc, xd, XS2, false);
            self.a.sse_rr(pfx, 0xc2, XS2, XS2, false);
            self.a.byte(3); // cmpunord: XS2 = b is NaN
            self.a.sse_rr(0x66, 0x54, XS, XS2, false); // andpd: a & mask
            self.a.sse_rr(0x66, 0x55, XS2, xd, false); // andnpd: !mask & tmp
            self.a.sse_rr(0x66, 0x56, XS2, XS, false); // orpd
            self.a.movf_rr(true, xd, XS2);
            self.fin_f(d, xd);
            return;
        }
        let xa = self.use_f(a, XS, &mut avf);
        let xb = self.use_f(b, XS2, &mut avf);
        let xd = self.def_f(d, avf);
        if xd == xb && xd != xa && matches!(op, FOp::Add | FOp::Mul) {
            // commutative: d already holds b
            self.a.sse_rr(pfx, opc, xd, xa, false);
        } else if xd == xb && xd != xa {
            // compute in scratch to keep b intact
            self.a.movf_rr(true, XS, xa);
            self.a.sse_rr(pfx, opc, XS, xb, false);
            self.a.movf_rr(true, xd, XS);
        } else {
            self.a.movf_rr(true, xd, xa);
            self.a.sse_rr(pfx, opc, xd, xb, false);
        }
        self.fin_f(d, xd);
    }

    fn funary(&mut self, op: FUn, f64_: bool, d: VReg, a: VReg) {
        let mut avf = 0;
        let xa = self.use_f(a, XS, &mut avf);
        let xd = self.def_f(d, avf);
        match op {
            FUn::Neg | FUn::Abs => {
                let mask: u64 = match (op, f64_) {
                    (FUn::Neg, true) => 0x8000_0000_0000_0000,
                    (FUn::Neg, false) => 0x8000_0000,
                    (_, true) => 0x7fff_ffff_ffff_ffff,
                    (_, false) => 0x7fff_ffff,
                };
                self.a.mov_ri(R10, mask as i64);
                self.a.movq_xr(XS2, R10, true);
                self.a.movf_rr(f64_, xd, xa);
                // xorpd / andpd (66 0F 57 / 54)
                self.a.sse_rr(0x66, if op == FUn::Neg { 0x57 } else { 0x54 }, xd, XS2, false);
            }
            FUn::Sqrt => {
                self.a.break_dep(xd, xa);
                self.a.sse_rr(if f64_ { 0xf2 } else { 0xf3 }, 0x51, xd, xa, false);
            }
            FUn::Floor => self.a.roundf(f64_, xd, xa, 1),
            FUn::Ceil => self.a.roundf(f64_, xd, xa, 2),
            FUn::Trunc => self.a.roundf(f64_, xd, xa, 3),
            FUn::RoundEven => self.a.roundf(f64_, xd, xa, 0),
            FUn::RoundAway => {
                // trunc(x + copysign(0.49999.., x)) (Gen::round_away, in XS / XS2)
                let (sign, half): (u64, u64) = if f64_ { (0x8000_0000_0000_0000, 0.49999999999999994f64.to_bits()) } else { (0x8000_0000, 0.49999997f32.to_bits() as u64) };
                self.a.movq_rx(R10, xa, true);
                self.a.mov_ri(R11, sign as i64);
                self.a.alu_rr(0x21, R10, R11);
                self.a.mov_ri(R11, half as i64);
                self.a.alu_rr(0x09, R10, R11);
                self.a.movq_xr(XS2, R10, true);
                self.a.movf_rr(true, XS, xa);
                self.a.sse_rr(if f64_ { 0xf2 } else { 0xf3 }, 0x58, XS, XS2, false);
                self.a.roundf(f64_, xd, XS, 3);
            }
        }
        self.fin_f(d, xd);
    }

    /// d = c != 0 ? a : b: `test`, then the operands with flag-neutral code, then cmov (ints) or
    /// a branch over one movaps (floats).
    fn sel(&mut self, d: VReg, c: VReg, a: VReg, b: VReg) {
        let mut av = 0;
        let rc = self.use_i(c, R10, &mut av);
        self.a.test_rr(rc, rc);
        let cc = CC_NE;
        if !self.is_flt(d.0) {
            let ra = self.use_i(a, R10, &mut av);
            let rb = self.use_i(b, R11, &mut av);
            let rd = self.def_i(d, av);
            if rd == rb {
                cmov(&mut self.a, cc, rd, ra);
            } else if rd == ra {
                cmov(&mut self.a, cc ^ 1, rd, rb);
            } else {
                self.a.mov_rr(rd, rb);
                cmov(&mut self.a, cc, rd, ra);
            }
            self.fin_i(d, rd);
            return;
        }
        let mut avf = 0;
        let xa = self.use_f(a, XS, &mut avf);
        let xb = self.use_f(b, XS2, &mut avf);
        let xd = self.def_f(d, avf);
        // b, overwritten with a when true; when d holds a: a, overwritten with b when false
        let inverse = xd == xa;
        let (initial, other, take) = if inverse { (xa, xb, cc ^ 1) } else { (xb, xa, cc) };
        self.a.movf_rr(true, xd, initial);
        let skip = self.a.jcc32(take ^ 1);
        self.a.movf_rr(true, xd, other);
        let end = self.a.pos();
        self.a.patch(skip, end);
        self.fin_f(d, xd);
    }

    fn conv(&mut self, c: Conv, d: VReg, s: VReg) {
        let mut av = 0;
        match c {
            Conv::IntToInt(it) => {
                let rs = self.use_i(s, R10, &mut av);
                let rd = self.def_i(d, av);
                self.a.extend_from(rd, rs, it.bits, it.signed);
                self.fin_i(d, rd);
            }
            Conv::IntToF(from, to64) => {
                let rs = self.use_i(s, R10, &mut av);
                let xd = self.def_f(d, 0);
                let pfx = if to64 { 0xf2 } else { 0xf3 };
                if from.bits == 64 && !from.signed {
                    // u64 -> float: negative as i64: halve with the low bit sticky, convert, double
                    self.a.mov_rr(R10, rs);
                    self.a.test_rr(R10, R10);
                    let p = self.a.jcc32(0x8); // js
                    self.a.sse_rr(0, 0x57, xd, xd, false);
                    self.a.sse_rr(pfx, 0x2a, xd, R10, true);
                    let q = self.a.jmp32();
                    let neg = self.a.pos();
                    self.a.patch(p, neg);
                    self.a.mov_rr(R11, R10);
                    // shr r10, 1; and r11, 1; or r10, r11
                    self.a.rex(true, 0, 0, R10, false);
                    self.a.byte(0xd1);
                    self.a.modrm_rr(5, R10);
                    self.a.and_ri(R11, 1);
                    self.a.alu_rr(0x09, R10, R11);
                    self.a.sse_rr(0, 0x57, xd, xd, false);
                    self.a.sse_rr(pfx, 0x2a, xd, R10, true);
                    self.a.sse_rr(pfx, 0x58, xd, xd, false);
                    let end = self.a.pos();
                    self.a.patch(q, end);
                } else {
                    // values are extended to 64 bits by type: a 64-bit signed convert is exact
                    self.a.sse_rr(0, 0x57, xd, xd, false);
                    self.a.sse_rr(pfx, 0x2a, xd, rs, true);
                }
                self.fin_f(d, xd);
            }
            // bounds the source type holds exactly: clamp in the source precision, one convert
            // (Gen's f_to_int_clamped, SSE forms)
            Conv::FToInt(from64, it) if it.bits <= if from64 { 32 } else { 16 } && !(it.signed && it.bits == 32) && !crate::stats::opt_off(self.options, "-f2iclamp") => {
                let xs = self.use_f(s, XS2, &mut av);
                let rd = self.def_i(d, 0);
                let bits = it.bits as i32;
                let (lo, hi): (f64, f64) = if it.signed { (-(2f64).powi(bits - 1), (2f64).powi(bits - 1) - 1.0) } else { (0.0, (2f64).powi(bits) - 1.0) };
                let fb = |x: f64| if from64 { x.to_bits() } else { (x as f32).to_bits() as u64 };
                let pfx = if from64 { 0xf2 } else { 0xf3 };
                self.a.movf_rr(from64, XS2, xs);
                if it.signed {
                    // cmpord XS, XS (all ones unless NaN); andps XS2, XS; max with lo
                    self.a.movf_rr(from64, XS, xs);
                    self.a.sse_rr(pfx, 0xc2, XS, XS, false);
                    self.a.byte(7);
                    self.a.sse_rr(0, 0x54, XS2, XS, false);
                    self.sse_pool(pfx, 0x5f, XS2, fb(lo));
                } else {
                    self.a.sse_rr(0, 0x57, XS, XS, false);
                    self.a.sse_rr(pfx, 0x5f, XS2, XS, false);
                }
                self.sse_pool(pfx, 0x5d, XS2, fb(hi));
                self.a.sse_rr(pfx, 0x2c, rd, XS2, true);
                self.fin_i(d, rd);
            }
            Conv::FToInt(from64, it) => {
                let xs = self.use_f(s, XS, &mut av);
                // work in f64 (exact for f32 inputs)
                if from64 {
                    self.a.movf_rr(true, XS2, xs);
                } else {
                    self.a.break_dep(XS2, xs);
                    self.a.sse_rr(0xf3, 0x5a, XS2, xs, false);
                }
                let rd = self.def_i(d, 0);
                self.f_to_int(it);
                self.a.mov_rr(rd, R10);
                self.fin_i(d, rd);
            }
            Conv::F32ToF64 | Conv::F64ToF32 => {
                let xs = self.use_f(s, XS, &mut av);
                let xd = self.def_f(d, av);
                self.a.break_dep(xd, xs);
                self.a.sse_rr(if c == Conv::F32ToF64 { 0xf3 } else { 0xf2 }, 0x5a, xd, xs, false);
                self.fin_f(d, xd);
            }
            Conv::BitsToF(f64_) => {
                let rs = self.use_i(s, R10, &mut av);
                let xd = self.def_f(d, 0);
                self.a.movq_xr(xd, rs, f64_);
                self.fin_f(d, xd);
            }
            Conv::FToBits(f64_) => {
                let xs = self.use_f(s, XS, &mut av);
                let rd = self.def_i(d, 0);
                self.a.movq_rx(rd, xs, f64_);
                self.fin_i(d, rd);
            }
        }
    }

    /// Saturating f64 (in XS2) -> int in r10, Rust `as` semantics (Gen::f_to_int, r10 for rax).
    fn f_to_int(&mut self, it: IntTy) {
        if it.signed && (it.bits == 64 || it.bits == 32) {
            // cvttsd2si gives 0x80.. only for NaN / out of range: `cmp r10, 1` overflows
            // exactly for that value, then the exact saturating path runs
            let w = it.bits == 64;
            self.a.sse_rr(0xf2, 0x2c, R10, XS2, w);
            self.a.rex(w, 0, 0, R10, false);
            self.a.byte(0x83);
            self.a.modrm_rr(7, R10);
            self.a.byte(1);
            let p = self.a.jcc32(CC_O);
            if !w {
                self.a.extend(R10, 32, true);
            }
            let done = self.a.jmp32();
            let slow = self.a.pos();
            self.a.patch(p, slow);
            self.f_to_int_slow(it);
            let end = self.a.pos();
            self.a.patch(done, end);
            return;
        }
        self.f_to_int_slow(it);
    }

    /// Saturating f64 (in XS2) -> int in r10, Rust `as` semantics (Gen::f_to_int_slow, r10 for
    /// rax).
    fn f_to_int_slow(&mut self, it: IntTy) {
        let bits = it.bits as i32;
        let (lo_f, hi_f, min_v, max_v): (f64, f64, i64, i64) = if it.signed {
            let hi = (2f64).powi(bits - 1);
            (-hi, hi, if bits == 64 { i64::MIN } else { -(1i64 << (bits - 1)) }, if bits == 64 { i64::MAX } else { (1i64 << (bits - 1)) - 1 })
        } else {
            let hi = (2f64).powi(bits);
            (0.0, hi, 0, if bits == 64 { -1 } else { ((1u64 << bits) - 1) as i64 })
        };
        let mut done = Vec::new();
        // NaN -> 0
        self.a.mov_ri(R10, 0);
        self.a.sse_rr(0x66, 0x2e, XS2, XS2, false);
        done.push(self.a.jcc32(CC_P));
        // >= hi -> max
        self.a.mov_ri(R10, max_v);
        self.a.mov_ri(R11, hi_f.to_bits() as i64);
        self.a.movq_xr(XS, R11, true);
        self.a.sse_rr(0x66, 0x2e, XS2, XS, false);
        done.push(self.a.jcc32(CC_AE));
        // < lo (signed) / <= -1 (unsigned) -> min
        self.a.mov_ri(R10, min_v);
        let lo_cmp = if it.signed { lo_f } else { -1.0 };
        self.a.mov_ri(R11, lo_cmp.to_bits() as i64);
        self.a.movq_xr(XS, R11, true);
        self.a.sse_rr(0x66, 0x2e, XS2, XS, false);
        done.push(self.a.jcc32(if it.signed { CC_B } else { CC_BE }));
        if !it.signed && bits == 64 {
            // >= 2^63: subtract 2^63, convert, set the top bit
            self.a.mov_ri(R11, (2f64).powi(63).to_bits() as i64);
            self.a.movq_xr(XS, R11, true);
            self.a.sse_rr(0x66, 0x2e, XS2, XS, false);
            let small = self.a.jcc32(CC_B);
            self.a.sse_rr(0xf2, 0x5c, XS2, XS, false);
            self.a.sse_rr(0xf2, 0x2c, R10, XS2, true);
            self.a.mov_ri(R11, i64::MIN);
            self.a.alu_rr(0x31, R10, R11);
            done.push(self.a.jmp32());
            let s = self.a.pos();
            self.a.patch(small, s);
        }
        // in range: cvttsd2si r64
        self.a.sse_rr(0xf2, 0x2c, R10, XS2, true);
        let end = self.a.pos();
        for p in done {
            self.a.patch(p, end);
        }
    }
}

#[cfg(all(test, not(target_arch = "aarch64")))]
mod tests {
    use super::*;
    use crate::fast_emit::tests::{fill, sroa_loop};

    #[cfg(all(target_arch = "x86_64", not(windows)))]
    include!("tests/diff_fast.rs");

    fn base(name: &str) -> Func {
        let mut f = Func::new(name.into(), 0);
        f.baseline = true;
        f
    }

    /// Tier-1.5 code of `f` (it must be taken).
    fn fast(f: &Func, env: &Env) -> Compiled {
        fast_under(f, env, Dispatch::Legacy)
    }

    fn fast_under(f: &Func, env: &Env, dispatch: Dispatch) -> Compiled {
        f.verify().unwrap();
        try_compile(&Default::default(), f, env, dispatch).expect("the fast path takes it")
    }

    /// The regular baseline path's code of `f`.
    fn regular(f: &Func, env: &Env) -> Compiled {
        regular_under(f, env, Dispatch::Legacy)
    }

    fn regular_under(f: &Func, env: &Env, dispatch: Dispatch) -> Compiled {
        let mut options = relax_session::Options::default();
        options.opt.push("-fastbase".into());
        compile_dispatch(&options, f, env, None, dispatch).unwrap()
    }

    #[cfg(target_arch = "x86_64")]
    fn install(body: &Compiled, env: &Env) -> crate::exec::Code {
        let mut code = body.code.clone();
        crate::rir::link(&mut code, 0, &body.relocs, &|r| env.reloc_value(r)).unwrap();
        crate::exec::Code::new(&code).unwrap()
    }

    #[test]
    fn fast_emit_cell_alias_copy_on_store_preserves_old_value() {
        // v = [slot]; [slot] = 99; return v (+ the slot's value after)
        let mut f = base("cell_alias");
        let p = f.vreg(Cls::I);
        f.params.push(p);
        f.rets.extend([Cls::I, Cls::I]);
        let sl = f.slot(8, 8);
        let [a, v, k, after] = std::array::from_fn(|_| f.vreg(Cls::I));
        let w = Mem::Int(8, false);
        fill(&mut f, vec![Inst::SlotAddr(a, sl), Inst::Store(w, a, 0, p), Inst::Load(w, v, a, 0), Inst::Iconst(k, 99), Inst::Store(w, a, 0, k), Inst::Load(w, after, a, 0)], Term::Ret(vec![v, after]));
        let env = Env::standalone(true);
        let body = fast(&f, &env);
        assert!(!body.relocs.iter().any(|r| matches!(r.target, Reloc::Sym(_))), "no symbol: the slot is a register");
        #[cfg(target_arch = "x86_64")]
        {
            #[repr(C)]
            #[derive(Debug, PartialEq)]
            struct Two(u64, u64);
            let code = install(&body, &env);
            let run: extern "sysv64" fn(u64) -> Two = unsafe { std::mem::transmute(code.ptr()) };
            assert_eq!(run(7), Two(7, 99), "the load before the store keeps the old value");
        }
    }

    #[repr(C)]
    #[derive(Debug, PartialEq, Clone, Copy)]
    struct Pair(u64, u64);

    extern "sysv64" fn host_pair(a: u64, b: u64) -> Pair {
        Pair(a * 10 + 1, b * 10 + 2)
    }

    #[allow(clippy::too_many_arguments)]
    extern "sysv64" fn host_many(a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64, a6: u64, a7: u64, a8: u64, a9: u64, f0: f64, f1: f64, f2: f64, f3: f64, f4: f64, f5: f64, f6: f64, f7: f64, f8: f64, f9: f64) -> u64 {
        let ints = [a0, a1, a2, a3, a4, a5, a6, a7, a8, a9];
        let flts = [f0, f1, f2, f3, f4, f5, f6, f7, f8, f9];
        let mut h = 0u64;
        for k in 0..10 {
            h = h.wrapping_mul(31).wrapping_add(ints[k] * (k as u64 + 1));
            h = h.wrapping_mul(31).wrapping_add((flts[k] * 4.0) as u64);
        }
        h
    }

    #[test]
    fn fast_emit_parallel_move_swap_call_and_ret() {
        // (r0, r1) = pair(x1, x0); s = many(r1, x0, .., 10 ints; 10 floats); return (r1 + s, r0)
        let mut f = base("swap");
        let (x0, x1, fx) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::F64));
        f.params.extend([x0, x1, fx]);
        f.rets.extend([Cls::I, Cls::I]);
        let (r0, r1, s, t) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        let mut insts = vec![Inst::Call(Callee::Host(Sym::new(0)), vec![x1, x0], vec![r0, r1])];
        let mut ints = vec![r1, x0];
        for k in 0..8 {
            let v = f.vreg(Cls::I);
            insts.push(Inst::IBinI(IOp::Add, U64, v, x1, k + 3));
            ints.push(v);
        }
        let mut flts = vec![fx];
        for k in 0..9 {
            let (c, v) = (f.vreg(Cls::F64), f.vreg(Cls::F64));
            insts.push(Inst::Fconst(c, (k as f64 + 0.5).to_bits(), true));
            insts.push(Inst::FBin(FOp::Add, true, v, fx, c));
            flts.push(v);
        }
        ints.extend(flts);
        insts.push(Inst::Call(Callee::Host(Sym::new(1)), ints, vec![s]));
        insts.push(Inst::IBin(IOp::Add, U64, t, r1, s));
        fill(&mut f, insts, Term::Ret(vec![t, r0]));
        let syms = [host_pair as extern "sysv64" fn(u64, u64) -> Pair as usize as u64, host_many as *const () as usize as u64];
        let env = Env { syms: syms.as_ptr() as u64, ..Env::standalone(true) };
        let body = fast(&f, &env);
        let info = crate::rir::split_unwind_info(&body.code).host.unwrap();
        assert!(info.staged.is_empty(), "the overflow arguments go to the static frame: nothing staged");
        assert_eq!(info.sp_off % 16, 0, "rsp 16-aligned at the calls");
        #[cfg(target_arch = "x86_64")]
        {
            let code = install(&body, &env);
            let run: extern "sysv64" fn(u64, u64, f64) -> Pair = unsafe { std::mem::transmute(code.ptr()) };
            for (x0, x1, fx) in [(1u64, 2u64, 0.25f64), (100, 7, 3.0)] {
                let p = host_pair(x1, x0);
                let ints: Vec<u64> = [p.1, x0].into_iter().chain((0..8).map(|k| x1 + k + 3)).collect();
                let flts: Vec<f64> = std::iter::once(fx).chain((0..9).map(|k| fx + k as f64 + 0.5)).collect();
                let s = host_many(ints[0], ints[1], ints[2], ints[3], ints[4], ints[5], ints[6], ints[7], ints[8], ints[9], flts[0], flts[1], flts[2], flts[3], flts[4], flts[5], flts[6], flts[7], flts[8], flts[9]);
                assert_eq!(run(x0, x1, fx), Pair(p.1.wrapping_add(s), p.0), "swapped arguments, overflow arguments and swapped results ({x0}, {x1}, {fx})");
            }
        }
    }

    /// Every integer width through each operation (division, shifts and rotates by a register:
    /// rax / rdx / cl with the cache full around them), narrow cells, saturating float -> int and
    /// float min / max, stored to [out + 8k].
    fn arith() -> (Func, usize) {
        let mut f = base("arith");
        let (out, a, b, x) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::F64));
        f.params.extend([out, a, b, x]);
        let mut insts = Vec::new();
        let mut k = 0i32;
        let mut put = |f: &mut Func, insts: &mut Vec<Inst>, v: VReg| {
            if f.vregs[v.0 as usize] == Cls::I {
                insts.push(Inst::Store(Mem::Int(8, false), out, 8 * k, v));
            } else {
                let bits = f.vreg(Cls::I);
                let w = f.vregs[v.0 as usize] == Cls::F64;
                insts.push(Inst::Conv(Conv::FToBits(w), bits, v));
                insts.push(Inst::Store(Mem::Int(8, false), out, 8 * k, bits));
            }
            k += 1;
        };
        let tys = [8u8, 16, 32, 64].iter().flat_map(|&bits| [IntTy { bits, signed: true }, IntTy { bits, signed: false }]).collect::<Vec<_>>();
        for it in &tys {
            // the operands in the type's canonical form
            let (ca, cb) = (f.vreg(Cls::I), f.vreg(Cls::I));
            insts.push(Inst::Conv(Conv::IntToInt(*it), ca, a));
            insts.push(Inst::Conv(Conv::IntToInt(*it), cb, b));
            for op in [IOp::Add, IOp::Sub, IOp::Mul, IOp::Div, IOp::Rem, IOp::Shl, IOp::Shr, IOp::Rotl, IOp::And, IOp::Xor] {
                let d = f.vreg(Cls::I);
                insts.push(Inst::IBin(op, *it, d, ca, cb));
                put(&mut f, &mut insts, d);
                let e = f.vreg(Cls::I);
                let imm = if matches!(op, IOp::Div | IOp::Rem) { 0 } else { 5 };
                if imm != 0 {
                    insts.push(Inst::IBinI(op, *it, e, ca, imm));
                    put(&mut f, &mut insts, e);
                }
            }
            for neg in [true, false] {
                let d = f.vreg(Cls::I);
                insts.push(if neg { Inst::INeg(*it, d, ca) } else { Inst::INot(*it, d, ca) });
                put(&mut f, &mut insts, d);
            }
            // a narrow cell stored from a dirty register, loaded back extended
            let n = it.bits / 8;
            if n < 8 {
                let sl = f.slot(8, 8);
                let (p, l) = (f.vreg(Cls::I), f.vreg(Cls::I));
                insts.push(Inst::SlotAddr(p, sl));
                insts.push(Inst::Store(Mem::Int(n, false), p, 0, a));
                insts.push(Inst::Load(Mem::Int(n, it.signed), l, p, 0));
                put(&mut f, &mut insts, l);
            }
            for w in [false, true] {
                let d = f.vreg(Cls::I);
                let src = if w {
                    x
                } else {
                    let s = f.vreg(Cls::F32);
                    insts.push(Inst::Conv(Conv::F64ToF32, s, x));
                    s
                };
                insts.push(Inst::Conv(Conv::FToInt(w, *it), d, src));
                put(&mut f, &mut insts, d);
            }
        }
        let (one, nan) = (f.vreg(Cls::F64), f.vreg(Cls::F64));
        insts.push(Inst::Fconst(one, 1.5f64.to_bits(), true));
        insts.push(Inst::Fconst(nan, f64::NAN.to_bits(), true));
        for op in [FOp::Min, FOp::Max, FOp::MinLt, FOp::MaxGt, FOp::Add, FOp::Div] {
            for (p, q) in [(x, one), (one, x), (nan, x), (x, nan), (x, x)] {
                let d = f.vreg(Cls::F64);
                insts.push(Inst::FBin(op, true, d, p, q));
                put(&mut f, &mut insts, d);
            }
        }
        for c in [Cond::Lt, Cond::Ne, Cond::Ge, Cond::Eq] {
            let (d, e) = (f.vreg(Cls::I), f.vreg(Cls::I));
            insts.push(Inst::ICmp(c, true, d, a, b));
            insts.push(Inst::FCmp(c, true, e, x, one));
            put(&mut f, &mut insts, d);
            put(&mut f, &mut insts, e);
        }
        for (from, to64) in [(U64, true), (I64, true), (U64, false), (IntTy { bits: 32, signed: true }, true)] {
            let d = f.vreg(if to64 { Cls::F64 } else { Cls::F32 });
            insts.push(Inst::Conv(Conv::IntToF(from, to64), d, a));
            put(&mut f, &mut insts, d);
        }
        let n = k as usize;
        fill(&mut f, insts, Term::Ret(vec![]));
        (f, n)
    }

    #[test]
    fn fast_emit_narrow_int_extension_and_div_rem() {
        let (f, n) = arith();
        let env = Env::standalone(true);
        let body = fast(&f, &env);
        let reference = regular(&f, &env);
        assert_ne!(body.code, reference.code, "two different emitters");
        #[cfg(target_arch = "x86_64")]
        {
            let (fc, rc) = (install(&body, &env), install(&reference, &env));
            let run_f: extern "sysv64" fn(*mut u64, u64, u64, f64) = unsafe { std::mem::transmute(fc.ptr()) };
            let run_r: extern "sysv64" fn(*mut u64, u64, u64, f64) = unsafe { std::mem::transmute(rc.ptr()) };
            let inputs = [(0xffff_ffff_ffff_ff85u64, 3u64, f64::NAN), (0x1234_5678_9abc_def0, 0xffff_ffff_0000_0007, f64::INFINITY), (0x8000_0000_0000_0001, 0x41, f64::NEG_INFINITY), (77, 0xffff_ffff_ffff_fffd, -3.7e10), (0x7f, 0x81, 1.0e300), (5, 5, 1.5)];
            for (a, b, x) in inputs {
                let (mut got, mut want) = (vec![0u64; n], vec![0u64; n]);
                run_f(got.as_mut_ptr(), a, b, x);
                run_r(want.as_mut_ptr(), a, b, x);
                for k in 0..n {
                    assert_eq!(got[k], want[k], "result {k} for ({a:#x}, {b:#x}, {x}): fast {:#x}, regular {:#x}", got[k], want[k]);
                }
            }
        }
        let _ = n;
    }

    #[test]
    fn fast_emit_invoke_unwind_info_matches_frame_layout() {
        // values live across an invoked call with 10 integer arguments, in a loop
        let mut f = base("invoke");
        let (n, p) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([n, p]);
        f.rets.push(Cls::I);
        let [acc, r, c, q] = std::array::from_fn(|_| f.vreg(Cls::I));
        fill(&mut f, vec![Inst::Iconst(acc, 0)], Term::Jump(1));
        let args: Vec<VReg> = (0..10).map(|k| if k % 2 == 0 { n } else { acc }).collect();
        fill(&mut f, vec![Inst::IBinI(IOp::Add, U64, q, p, 8), Inst::Call(Callee::Fn(3), args, vec![r])], Term::Invoke(2, 3));
        fill(&mut f, vec![Inst::IBin(IOp::Add, U64, acc, acc, r), Inst::Store(Mem::Int(8, false), q, 0, acc), Inst::IBinI(IOp::Sub, U64, n, n, 1), Inst::ICmpI(Cond::Ne, false, c, n, 0)], Term::Branch(c, 1, 4));
        fill(&mut f, vec![Inst::Store(Mem::Int(8, false), p, 0, acc)], Term::Resume);
        fill(&mut f, vec![], Term::Ret(vec![acc]));
        let body = fast(&f, &Env::standalone(true));
        let info = crate::rir::split_unwind_info(&body.code).host.unwrap();
        let mut s = FastPlanScratch::default();
        let m = prepare_fast(&Default::default(), &f, 0, &fast_cfg(&Default::default()), &mut s).unwrap();
        assert_eq!(info.sp_off, m.frame_bytes as u32, "rsp = rbp - frame at every call");
        assert_eq!(info.sp_off % 16, 0);
        let saved: Vec<u32> = s.used_callee_int.iter().map(|r| *r as u32).collect();
        assert_eq!(&*info.saved, &saved[..], "the saved registers in their push order");
        assert!(!saved.is_empty(), "values across the call are pinned");
        assert!(info.staged.is_empty(), "the overflow arguments go to the static frame: nothing staged");
        assert!(m.local_spill_base >= 32, "four overflow arguments below the spill area");
        assert_eq!(body.frame_size as i32, m.frame_bytes - 8 * saved.len() as i32, "the frame below the pushed registers");
        // push rbp; mov rbp, rsp; then the pinned registers, in the unwinder's order
        let mut prologue = vec![0x55, 0x48, 0x89, 0xe5];
        for &r in &s.used_callee_int {
            if r >= 8 {
                prologue.push(0x41);
            }
            prologue.push(0x50 + (r & 7));
        }
        assert_eq!(&body.code[..prologue.len()], &prologue[..], "the frame record, then the saves");
        assert_eq!(info.pads.len(), 1, "one invoked call");
        let (ret, pad) = info.pads[0];
        assert_eq!(body.code[ret as usize - 5], 0xe8, "the pad's return address follows the call");
        assert!(body.relocs.iter().any(|r| r.at == ret - 4 && r.target == Reloc::Call(3)));
        // the pad lands on block 3's code: its store of acc, then the resume call
        assert!(pad > ret && (pad as usize) < body.text_len as usize, "pad {pad} after the call {ret}");
        assert!(body.relocs.iter().any(|r| r.target == Reloc::Resume), "the pad ends in the resume call");
    }

    #[test]
    fn fast_emit_domain_static_and_tls_addr() {
        let classes = [SymClass::Domain as u8, SymClass::Domain as u8, SymClass::Far as u8];
        let values = [16u64, 40];
        let env = Env { syms: values.as_ptr() as u64, sym_class: classes.as_ptr() as u64, ..Env::standalone(true) };
        // 8 parameters: two on the caller's stack
        for args in [6usize, 8] {
            let mut f = crate::rir::domain_leaf(args);
            f.baseline = true;
            let body = fast(&f, &env);
            let of = |kind: RelocKind| body.relocs.iter().filter(|r| r.kind == kind).map(|r| r.target).collect::<Vec<_>>();
            let imm = of(RelocKind::Imm32);
            assert!(imm.contains(&Reloc::Sym(Sym::new(0))) && imm.contains(&Reloc::Sym(Sym::new(1))), "domain offsets in lea disp32: {imm:?}");
            assert!(of(RelocKind::Pool64).contains(&Reloc::Sym(Sym::new(1).plus(-8))), "an address before its symbol keeps the pool word");
            assert_eq!(of(if TLS_TWO_LOAD { RelocKind::Pool64 } else { RelocKind::Imm32 }).iter().filter(|r| **r == Reloc::TlsKey).count(), 1, "one inline TLS read");
            assert!(of(RelocKind::Pool64).contains(&Reloc::TlsSlow), "its cold stub");
            assert!(body.frame_size > 0, "the domain base has its frame word");
        }
        // across calls in a loop, and a thread-local address
        let mut f = crate::rir::domain_and_u32_tests::domain_call_loop();
        f.baseline = true;
        let body = fast(&f, &env);
        assert_eq!(body.relocs.iter().filter(|r| r.kind == RelocKind::Imm32 && matches!(r.target, Reloc::Sym(_))).count(), 2, "both domain addresses");
        let mut t = base("tls");
        let d = t.vreg(Cls::I);
        t.rets.push(Cls::I);
        fill(&mut t, vec![Inst::TlsAddr(d, Sym::new(2))], Term::Ret(vec![d]));
        let body = fast(&t, &env);
        assert!(body.relocs.iter().any(|r| r.target == Reloc::TlsKey), "the thread's block");
        assert!(body.relocs.iter().any(|r| r.target == Reloc::TlsSlow), "its cold stub");
        assert!(body.relocs.iter().any(|r| r.target == Reloc::Sym(Sym::new(2))), "the variable's offset");
        assert!(body.frame_size == 0 && body.code.starts_with(&[0x55, 0x48, 0x89, 0xe5]), "a frame record around the stub's call");
        // the stub keeps rax (a cache register) in r10 across tls_slow: mov r10, rax; mov rax,
        // [rip + pool]; call rax; mov rax, r10; jmp back
        let text = &body.code[..body.text_len as usize];
        let stub: &[u8] = &[0x49, 0x89, 0xc2, 0x48, 0x8b, 0x05];
        let at = text.windows(stub.len()).position(|w| w == stub).expect("the cold stub");
        assert_eq!(&text[at + stub.len() + 4..][..6], &[0xff, 0xd0, 0x4c, 0x89, 0xd0, 0xe9], "the call, rax back, the jump back");
    }

    #[test]
    fn fast_emit_aligned_zst_stack_slot_not_frameless_and_16_aligned() {
        // `#[repr(align(16))] struct Z; &z as *const Z as usize`: a zero-sized slot taken by
        // address lays out at frame offset 0, a frameless body's rsp is 8 mod 16
        let mut f = base("zst_align");
        f.rets.push(Cls::I);
        let sl = f.slot(0, 16);
        // (`slot` rounds a size up to 1; a zero-sized type's slot is size 0)
        f.slots[sl as usize].size = 0;
        let a = f.vreg(Cls::I);
        fill(&mut f, vec![Inst::SlotAddr(a, sl)], Term::Ret(vec![a]));
        // the shared plan, for this target's and the arm64-shaped configuration
        for (name, cfg) in [("x64", fast_cfg(&Default::default())), ("arm64", crate::fast_emit::tests::TEST_CFG)] {
            let mut s = FastPlanScratch::default();
            let m = prepare_fast(&Default::default(), &f, 0, &cfg, &mut s).expect("the plan takes it");
            assert!(!m.frameless, "{name}: a slot in the frame gets the frame record");
            assert_eq!(s.slots[sl as usize], crate::fast_emit::FastSlot::Stack(0), "{name}: the slot at the frame's base");
            assert_eq!(m.frame_bytes, 0, "{name}: nothing else in the frame");
        }
        let env = Env::standalone(true);
        let body = fast(&f, &env);
        assert!(body.code.starts_with(&[0x55, 0x48, 0x89, 0xe5]), "push rbp; mov rbp, rsp: rbp is 16-aligned");
        assert_eq!(body.frame_size, 0);
        #[cfg(target_arch = "x86_64")]
        {
            let code = install(&body, &env);
            let run: extern "sysv64" fn() -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            let addr = run();
            assert_eq!(addr % 16, 0, "the align(16) slot's address {addr:#x}");
        }
    }

    #[test]
    fn fast_emit_kill_switch_fastbase_bypasses_fast_emit() {
        let f = sroa_loop();
        let env = Env::standalone(true);
        let default = compile(&Default::default(), &f, &env).unwrap();
        let direct = fast(&f, &env);
        assert_eq!(default.code, direct.code, "compile takes the fast path by default");
        let off = regular(&f, &env);
        assert_ne!(off.code, default.code, "-fastbase: the regular path");
        // not a baseline body: the regular path
        let mut full = f.clone();
        full.baseline = false;
        assert_ne!(compile(&Default::default(), &full, &env).unwrap().code, default.code);
        #[cfg(target_arch = "x86_64")]
        {
            let (fc, rc) = (install(&direct, &env), install(&off, &env));
            let run_f: extern "sysv64" fn(*const u64, u64) -> u64 = unsafe { std::mem::transmute(fc.ptr()) };
            let run_r: extern "sysv64" fn(*const u64, u64) -> u64 = unsafe { std::mem::transmute(rc.ptr()) };
            let data: Vec<u64> = (0..9).map(|k| k * 0x1_0000_0003).collect();
            for n in [0u64, 1, 9] {
                assert_eq!(run_f(data.as_ptr(), n), run_r(data.as_ptr(), n), "the loop over {n} words");
            }
        }
    }

    /// f(a) = slot 3(a) + 1: a call the fast path takes, not in tail position
    fn calls_slot() -> Func {
        let mut f = base("calls_slot");
        let a = f.vreg(Cls::I);
        f.params.push(a);
        f.rets.push(Cls::I);
        let [r, k, s] = std::array::from_fn(|_| f.vreg(Cls::I));
        fill(&mut f, vec![Inst::Call(Callee::Fn(3), vec![a], vec![r]), Inst::Iconst(k, 1), Inst::IBin(IOp::Add, U64, s, r, k)], Term::Ret(vec![s]));
        f
    }

    /// Both emitters place a slot call as `Dispatch::slot_site` says: `call rel32` to the thunk,
    /// byte for byte the legacy code, or (immutable code linked without veneers) `call [rip +
    /// pool]` with the thunk's address in an aligned pool word.
    #[test]
    fn slot_call_projection_is_one_in_both_emitters() {
        let f = calls_slot();
        for near in [true, false] {
            let env = Env { near, ..Env::standalone(true) };
            let legacy = [fast(&f, &env), regular(&f, &env)];
            for dispatch in [Dispatch::Legacy, Dispatch::Immutable] {
                let bodies = [fast_under(&f, &env, dispatch), regular_under(&f, &env, dispatch)];
                for (body, old) in bodies.iter().zip(&legacy) {
                    let &[r] = &body.relocs[..] else { panic!("{dispatch:?} near {near}: one call to link, {:?}", body.relocs) };
                    assert_eq!(r.target, Reloc::Call(3));
                    let text = body.text_len as usize;
                    match dispatch.slot_site(near) {
                        DispatchForm::Rel32 => {
                            assert_eq!((r.kind, body.code[r.at as usize - 1]), (RelocKind::X64Branch32, 0xe8));
                            assert_eq!((&body.code, &body.relocs), (&old.code, &old.relocs), "{dispatch:?} near {near}: the legacy code");
                        }
                        DispatchForm::Pool => {
                            assert_eq!(r.kind, RelocKind::Pool64);
                            assert!(r.at as usize >= text && r.at % 8 == 0, "an aligned pool word after the code");
                            let calls: Vec<_> = crate::asm::dis_x64::decode(&body.code[..text], 0).into_iter().filter(|i| i.mnem == "call").collect();
                            assert_eq!(calls.len(), 1);
                            assert_eq!((calls[0].ops.starts_with("qword ptr [rip"), calls[0].pc_ref), (true, Some(u64::from(r.at))), "call [rip + pool]");
                        }
                    }
                }
                let kinds = |c: &Compiled| c.relocs.iter().map(|r| (r.kind, r.target)).collect::<Vec<_>>();
                assert_eq!(kinds(&bodies[0]), kinds(&bodies[1]), "{dispatch:?} near {near}: both emitters");
            }
        }
    }

    /// A slot call's rel32 links from `i32::MIN` to `i32::MAX` past the field's end and is refused
    /// one byte beyond (where the embedder links a veneer); the pool form links at any distance.
    #[test]
    fn slot_call_rel32_endpoints_and_pool_fallback() {
        let f = calls_slot();
        let base = 0x7f00_0000_0000u64;
        let rel32 = fast(&f, &Env { near: true, ..Env::standalone(true) });
        let r = rel32.relocs[0];
        let end = base + u64::from(r.at) + 4;
        let (max, min) = (end + i32::MAX as u64, end - (1u64 << 31));
        for (thunk, disp) in [(max, Some(i32::MAX)), (max + 1, None), (min, Some(i32::MIN)), (min - 1, None)] {
            let mut code = rel32.code.clone();
            assert_eq!(crate::rir::link(&mut code, base, &[r], &|_| thunk).is_ok(), disp.is_some(), "{thunk:#x}");
            assert_eq!(DispatchForm::of(end, thunk) == DispatchForm::Rel32, disp.is_some());
            if let Some(d) = disp {
                assert_eq!(code[r.at as usize..r.at as usize + 4], d.to_le_bytes());
            }
        }
        let pool = fast_under(&f, &Env::standalone(true), Dispatch::Immutable);
        let r = pool.relocs[0];
        for thunk in [max + 1, min - 1, 1 << 47] {
            let mut code = pool.code.clone();
            crate::rir::link(&mut code, base, &[r], &|_| thunk).unwrap();
            assert_eq!(code[r.at as usize..r.at as usize + 8], thunk.to_le_bytes());
        }
    }

    /// A slot call reaches the code its table word names through an immutable thunk, from both
    /// emitters in both site forms; a store to the word retargets the next call.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn immutable_slot_call_runs_through_its_word() {
        extern "sysv64" fn triple(a: u64) -> u64 { a * 3 }
        extern "sysv64" fn quintuple(a: u64) -> u64 { a * 5 }
        let callees: [(extern "sysv64" fn(u64) -> u64, u64); 2] = [(triple, 22), (quintuple, 36)];
        let f = calls_slot();
        let word = Box::new(std::sync::atomic::AtomicU64::new(0));
        let (t, r) = immutable_thunk(Reloc::Slot(3), DispatchForm::Pool);
        let mut thunk = t.to_vec();
        crate::rir::link(&mut thunk, 0, &[r], &|_| &*word as *const _ as u64).unwrap();
        let mapped = crate::exec::Code::new(&thunk).unwrap();
        for near in [true, false] {
            let env = Env { near, ..Env::standalone(true) };
            for dispatch in [Dispatch::Legacy, Dispatch::Immutable] {
                for body in [fast_under(&f, &env, dispatch), regular_under(&f, &env, dispatch)] {
                    // Rel32: a copy of the thunk after the body (pc-relative); Pool: the mapped thunk
                    let mut code = body.code.clone();
                    let target = if dispatch.slot_site(near) == DispatchForm::Rel32 {
                        code.resize(code.len().next_multiple_of(8), 0xcc);
                        let at = code.len() as u64;
                        code.extend_from_slice(&thunk);
                        at
                    } else {
                        mapped.ptr() as u64
                    };
                    crate::rir::link(&mut code, 0, &body.relocs, &|_| target).unwrap();
                    let code = crate::exec::Code::new(&code).unwrap();
                    let run: extern "sysv64" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                    for (callee, expected) in callees {
                        word.store(callee as usize as u64, std::sync::atomic::Ordering::Release);
                        assert_eq!(run(7), expected, "{dispatch:?} near {near}");
                    }
                }
            }
        }
    }
}

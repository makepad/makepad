//! The arm64 Tier-1.5 streaming baseline emitter (W2.1a): one pass over a baseline body planned
//! by `crate::fast_emit::prepare_fast`, no register allocator. Values live where the plan put
//! them (a pinned callee-saved register, a frame word, rebuilt at each use, or block-local);
//! within a block a lazy cache of the caller-saved registers holds what the code reads and
//! writes, flushed to the frame before every call and at the block's end. Instruction selection
//! follows `Gen` (the same encodings and the same semantics for every operation, with every
//! narrow result re-extended), so a body computes what the regular baseline code computes.
//!
//! Anything past this emitter's reach returns `None` from `try_compile` and `compile_freq` goes on
//! to the regular path: an ineligible body (the plan), a branch or literal past imm19
//! (`BRANCH_RANGE`: the regular path's long mode).
//!
//! Frame (fp = x29): [fp + 16 + 8k] the caller's overflow arguments; [fp], [fp + 8] the frame
//! record; [fp - 8k] the pinned callee-saved registers (ints, then floats: the unwinder's order);
//! below, from sp up: outgoing overflow arguments, the block spill area, the frame words of
//! values, the domain base word, the stack slots. sp = fp - frame for the whole body.
//!
//! Dispatch (`Dispatch`): a call branches to the slot's thunk (`A64Branch26` on `Reloc::Call`)
//! and a function address is its thunk word (`Pool64` on `Reloc::Thunk`); this emitter has no
//! bypass site. So its code fits both contracts unchanged, but for coverage probes, which
//! `compile_dispatch` refuses under the immutable one before either emitter runs.

use super::*;
use crate::fast_emit::{prepare_fast, FastArchCfg, FastHome, FastPlanMeta, FastPlanScratch, FastRemat, RegCache, ValState, NO_SLOT};

pub(super) const ARM64_FAST: FastArchCfg = FastArchCfg {
    pinned_int: &[19, 20, 21, 22, 23, 24, 25, 26, 27, 28],
    pinned_flt: &[8, 9, 10, 11, 12, 13, 14, 15],
    // x14 x15 (S0 S1), x16 x17 (IP0 IP1) are the scratch registers, x18 the platform's
    caller_int: &[9, 10, 11, 12, 13, 0, 1, 2, 3, 4, 5, 6, 7, 8],
    // v29 v30 v31 are the float scratch registers
    caller_flt: &[16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 0, 1, 2, 3, 4, 5, 6, 7],
    int_arg_regs: INT_ARGS as u8,
    flt_arg_regs: FLT_ARGS as u8,
    // this host's; per target: `fast_cfg`
    c_abi: if cfg!(target_vendor = "apple") { crate::cabi::Target::Darwin64 } else { crate::cabi::Target::Aapcs64 },
    supports_coverage: true,
    supports_ibit_rev: true,
    supports_ibit_native: true,
};

/// The plan configuration for the session's target: the C ABI its C calls take (Apple's variant
/// of AAPCS64 or the standard one), from `check_target`, else this host's.
pub(super) fn fast_cfg(options: &relax_session::Options) -> FastArchCfg {
    use relax_session::options::CheckTarget;
    let c_abi = match options.check_target {
        CheckTarget::MacosArm64 | CheckTarget::IosArm64 => crate::cabi::Target::Darwin64,
        CheckTarget::LinuxArm64 | CheckTarget::AndroidArm64 => crate::cabi::Target::Aapcs64,
        _ => ARM64_FAST.c_abi,
    };
    FastArchCfg { c_abi, ..ARM64_FAST }
}

/// `f` (a baseline body) as Tier-1.5 code, or None: the regular path compiles it.
pub(super) fn try_compile(options: &relax_session::Options, f: &Func, env: &Env) -> Option<Compiled> {
    let t_emit = crate::stats::pass_clock();
    let cfg = fast_cfg(options);
    let mut s = FastPlanScratch::take();
    let Some(m) = prepare_fast(options, f, env.sym_class, &cfg, &mut s) else {
        s.give();
        return None;
    };
    let mut cache = std::mem::take(&mut s.cache);
    cache.start((m.n_vregs + m.n_cells) as usize, m.n_vregs as usize);
    let sc = EmitScratch::take();
    let flush_buf = std::mem::take(&mut s.flush_buf);
    let seeds = std::mem::take(&mut s.seeds);
    let vars = std::mem::take(&mut s.vars);
    let mut g = FastGen {
        a: Asm { w: sc.w, flags: None },
        f,
        p: &s,
        m,
        c: cache,
        sym_class: env.sym_class,
        near: env.near,
        fconst_isel: isel_flags(options) & A64_FCONST != 0,
        qcopy: isel_flags(options) & A64_QCOPY != 0,
        cold_tls: m.total_insts < 2000,
        tls_cold: Vec::new(),
        fixups: sc.fixups,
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
        text_words: 0,
        rest: (sc.vpool, sc.thru, sc.slot_off, sc.slot_cell, sc.slot_pos, sc.vreg_info),
    };
    BRANCH_RANGE.with(|c| c.set(false));
    TBZ_RANGE.with(|c| c.set(false));
    g.gen();
    // a branch or a literal load out of imm19's reach: the regular path's long mode
    let out_of_range = BRANCH_RANGE.with(|c| c.replace(false)) | TBZ_RANGE.with(|c| c.replace(false));
    let out = (!out_of_range).then(|| {
        let code = words_to_bytes(&g.a.w);
        crate::stats::pass_time(12, t_emit);
        crate::probe::code(code.len());
        g.vars.append(f, g.p, &g.m, &[0, 1, 2, 3, 4, 5, 6, 7], &mut g.pc_map);
        Compiled {
            used_features: g.m.used_features,
            code,
            pc_map: g.pc_map.to_vec(),
            frame_size: g.m.frame_bytes as u32,
            text_len: (g.text_words * 4) as u32,
            alloc_sig: 0,
            relocs: g.relocs.to_vec(),
            part_calls: Vec::new(),
            rir_emitted: if g.rir_map_on { emitted_dump(f) } else { String::new() },
            rir_map: std::mem::take(&mut g.rir_map),
        }
    });
    let FastGen { a, c, vars, flush_buf, seeds, fixups, fpool, apool, relocs, pc_map, block_pos, next_block, rest, .. } = g;
    let (vpool, thru, slot_off, slot_cell, slot_pos, vreg_info) = rest;
    EmitScratch::keep(EmitScratch { w: a.w, fixups, fpool, vpool, apool, block_pos, next_block, thru, slot_off, slot_cell, slot_pos, vreg_info, pc_map, relocs });
    s.cache = c;
    s.vars = vars;
    s.flush_buf = flush_buf;
    s.seeds = seeds;
    s.give();
    crate::fast_emit::emit_stat(f, if out_of_range { "range" } else { "hit" });
    out
}

impl EmitScratch {
    /// Buffers back to this thread (as `give`, from their owner's parts).
    fn keep(mut s: EmitScratch) {
        use crate::regalloc::scratch_keep as keep;
        keep(&mut s.w);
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
        keep(&mut s.vreg_info);
        keep(&mut s.pc_map);
        keep(&mut s.relocs);
        let _ = EMIT_SCRATCH.try_with(|c| c.set(s));
    }
}

struct FastGen<'a> {
    a: Asm,
    f: &'a Func,
    p: &'a FastPlanScratch,
    m: FastPlanMeta,
    c: RegCache,
    sym_class: u64,
    near: bool,
    fconst_isel: bool,
    qcopy: bool,
    /// the inline TLS reads call `tls_slow` from stubs after the body (cbz: +-1 MB)
    cold_tls: bool,
    tls_cold: Vec<(usize, Option<usize>, usize)>,
    fixups: Vec<(usize, u32)>,
    fpool: Vec<(usize, u64)>,
    apool: Vec<(usize, Reloc)>,
    relocs: Vec<RelocAt>,
    pc_map: Vec<(u32, u64)>,
    block_pos: Vec<usize>,
    /// per block: the next reachable block (u32::MAX: none), where it falls through to
    next_block: Vec<u32>,
    jt_fix: Vec<(usize, usize, u32)>,
    /// invoked calls: (return word index, cleanup pad block)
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
    text_words: usize,
    /// the kept buffers this emitter does not use (handed back as they came)
    rest: (Vec<(usize, u32)>, Vec<u32>, Vec<i64>, Vec<i64>, Vec<i64>, Vec<u32>),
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

impl<'a> FastGen<'a> {
    fn home(&self, v: u32) -> FastHome {
        self.p.homes[v as usize]
    }
    fn is_flt(&self, v: u32) -> bool {
        self.p.val_cls[v as usize] != Cls::I
    }

    // ---- the cache

    /// A register of the bank's pool for a new occupant (never one of `avoid`): a displaced
    /// value is stored first.
    fn alloc(&mut self, flt: bool, avoid: u32) -> u8 {
        let pool = if flt { ARM64_FAST.caller_flt } else { ARM64_FAST.caller_int };
        let (r, ev) = self.c.pick(flt, pool, avoid, self.pos, self.p, self.m.local_spill_base);
        if let Some(e) = ev {
            self.a.ldst(if flt { STRD } else { STRX }, 8, e.reg, SP, e.off as i64);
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
            if o != crate::fast_emit::FREE && o < self.m.n_vregs && self.home(o) == FastHome::Local && self.p.life[o as usize].last_use <= self.pos {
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
            self.a.ldst(if flt { STRD } else { STRX }, 8, r, SP, off as i64);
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
                            self.a.mov_imm(scratch, 0);
                            return scratch;
                        }
                    },
                };
                let r = self.alloc(false, *avoid);
                self.a.ldst(LDRX, 8, r, SP, off as i64);
                self.c.claim(false, r, v, false);
                *avoid |= 1 << r;
                r
            }
        }
    }

    /// `use_i` for a stored integer: a rebuilt 0 is xzr.
    fn use_stored(&mut self, v: VReg, scratch: u8, avoid: &mut u32) -> u8 {
        if self.home(v.0) == FastHome::Remat && self.p.v_remat[v.0 as usize] == FastRemat::Const(0) && self.p.v_slot_ptr[v.0 as usize].slot == NO_SLOT {
            return ZR;
        }
        self.use_i(v, scratch, avoid)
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
                            self.a.fmov_from_gp(true, scratch, ZR);
                            return scratch;
                        }
                    },
                };
                let x = self.alloc(true, *avoid);
                self.a.ldst(LDRD, 8, x, SP, off as i64);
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
            _ => S0,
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
            _ => FS0,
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
            FastHome::PinnedInt(r) => self.a.mov(r, reg),
            FastHome::PinnedFlt(x) => self.a.fmov(x, reg),
            FastHome::Local => self.c.claim(flt, reg, v.0, false),
            FastHome::Stack(_) => self.c.claim(flt, reg, v.0, true),
            FastHome::Remat | FastHome::Dead => {}
        }
    }

    /// Rebuilds a pure value into integer register `r`.
    fn remat_i(&mut self, r: u8, v: u32) {
        if let Some(off) = self.p.frame_addr(v) {
            self.a.add_any(r, SP, off);
            return;
        }
        match self.p.v_remat[v as usize] {
            FastRemat::Const(k) => self.a.mov_imm(r, k),
            FastRemat::FConst(bits, _) => self.a.mov_imm(r, bits as i64),
            FastRemat::Sym(s) => self.ldr_reloc(r, Reloc::Sym(s)),
            FastRemat::Thunk(id) => self.ldr_reloc(r, Reloc::Thunk(id)),
            FastRemat::No => self.a.mov_imm(r, 0),
        }
    }

    fn remat_f(&mut self, x: u8, v: u32) {
        match self.p.v_remat[v as usize] {
            FastRemat::FConst(bits, f64_) => self.fconst_into(x, bits, f64_),
            _ => self.a.fmov_from_gp(true, x, ZR),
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

    /// A sequentialised parallel move (cycles through S0 / FS0); memory is sp-relative.
    fn moves(&mut self, mv: &[(MLoc, MLoc)]) {
        for &(d, s) in crate::fast_emit::ordered_moves(mv, S0, FS0).iter() {
            if d == s { continue; }
            match (d, s) {
                (MLoc::R(d), MLoc::R(s)) => self.a.mov(d, s),
                (MLoc::F(d), MLoc::F(s)) => self.a.fmov(d, s),
                (MLoc::R(d), MLoc::M(o)) => self.a.ldst(LDRX, 8, d, SP, o as i64),
                (MLoc::F(d), MLoc::M(o)) => self.a.ldst(LDRD, 8, d, SP, o as i64),
                (MLoc::M(o), MLoc::R(s)) => self.a.ldst(STRX, 8, s, SP, o as i64),
                (MLoc::M(o), MLoc::F(s)) => self.a.ldst(STRD, 8, s, SP, o as i64),
                (MLoc::R(d), MLoc::K(v)) => self.remat_i(d, v),
                (MLoc::F(d), MLoc::K(v)) => self.remat_f(d, v),
                (MLoc::R(d), MLoc::F(s)) => self.a.fmov_to_gp(true, d, s),
                (MLoc::F(d), MLoc::R(s)) => self.a.fmov_from_gp(true, d, s),
                (d, s) => unreachable!("fast_emit move {:?} <- {:?}", d, s),
            }
        }
    }

    // ---- relocated values, constants, TLS (as Gen)

    fn ldr_reloc(&mut self, rd: u8, r: Reloc) {
        let at = self.a.pos();
        self.a.e(0x5800_0000 | rd as u32);
        self.apool.push((at, r));
    }

    fn imm32_reloc(&mut self, rd: u8, r: Reloc) {
        let at = self.a.pos();
        self.a.e(0xD280_0000 | rd as u32);
        self.a.e(0xF2A0_0000 | rd as u32);
        self.relocs.push(RelocAt { at: (at * 4) as u32, kind: RelocKind::A64MovzMovk, target: r });
    }

    fn bl_reloc(&mut self, r: Reloc) {
        let at = self.a.pos();
        self.a.e(0x9400_0000);
        self.relocs.push(RelocAt { at: (at * 4) as u32, kind: RelocKind::A64Branch26, target: r });
    }

    fn call_far(&mut self, r: Reloc) {
        if self.near {
            self.bl_reloc(r);
        } else {
            self.ldr_reloc(IP0, r);
            self.a.blr(IP0);
        }
    }

    fn fconst_into(&mut self, x: u8, bits: u64, f64_: bool) {
        if bits == 0 {
            self.a.fmov_from_gp(true, x, ZR);
        } else if !self.fconst_isel {
            // x17, not x16: an indirect call's target waits in x16 through the argument moves
            self.a.mov_imm(IP1, bits as i64);
            self.a.fmov_from_gp(f64_, x, IP1);
        } else if let Some(imm8) = fp_imm8(bits, f64_) {
            self.a.e(0x1E20_1000 | if f64_ { DBL } else { 0 } | imm8 << 13 | x as u32);
        } else {
            let at = self.a.pos();
            self.a.e(if f64_ { 0x5C00_0000 } else { 0x1C00_0000 } | x as u32);
            self.fpool.push((at, if f64_ { bits } else { bits & 0xffff_ffff }));
        }
    }

    fn tls_block_ip0(&mut self) {
        self.a.e(MRS_SLOT_BASE | IP0 as u32);
        if MASK_SLOT_BASE {
            self.a.e(AND_SLOT_BASE);
        }
        let none = if TLS_TWO_LOAD {
            self.ldr_reloc(IP1, Reloc::TlsKey);
            Some(tls_two_loads(&mut self.a))
        } else if TLS_BYTE_OFFSET {
            self.ldr_reloc(IP1, Reloc::TlsKey);
            // ldr x16, [x16, w17, sxtw]
            self.a.e(0xF860_C800 | (IP1 as u32) << 16 | (IP0 as u32) << 5 | IP0 as u32);
            None
        } else {
            let at = (self.a.pos() * 4) as u32;
            self.a.e(LDRX | (IP0 as u32) << 5 | IP0 as u32);
            self.relocs.push(RelocAt { at, kind: RelocKind::A64LdrUImm12X, target: Reloc::TlsKey });
            None
        };
        if self.cold_tls {
            let p = self.a.cbz(IP0);
            let back = self.a.pos();
            self.tls_cold.push((p, none, back));
            return;
        }
        let p = self.a.cbnz(IP0);
        if let Some(none) = none {
            let slow = self.a.pos();
            self.a.patch(none, slow);
        }
        self.tls_slow_call();
        let skip = self.a.pos();
        self.a.patch(p, skip);
    }

    fn tls_slow_call(&mut self) {
        if self.near {
            self.bl_reloc(Reloc::TlsSlow);
        } else {
            self.ldr_reloc(IP1, Reloc::TlsSlow);
            self.a.blr(IP1);
        }
    }

    /// The cold `tls_slow` calls after the body (this emitter's TLS users always have a frame
    /// record: `tls_slow` preserves every register but x16 / x17, and lr is saved).
    fn tls_cold_stubs(&mut self) {
        for (p, none, back) in std::mem::take(&mut self.tls_cold) {
            let at = self.a.pos();
            self.a.patch(p, at);
            if let Some(none) = none {
                self.a.patch(none, at);
            }
            self.tls_slow_call();
            let j = self.a.b();
            self.a.patch(j, back);
        }
    }

    // ---- frame

    fn stack_probe(&mut self, frame: i64) {
        const PAGE: i64 = 4096;
        if frame <= PAGE {
            return;
        }
        self.a.mov_sp(IP1, SP);
        let mut o = PAGE;
        if frame <= 16 * PAGE {
            while o < frame {
                self.a.sub_imm_lsl12(IP1, IP1, (PAGE >> 12) as u32);
                self.a.ldst(STRX, 8, ZR, IP1, 0);
                o += PAGE;
            }
            return;
        }
        self.a.mov_imm(IP0, frame / PAGE);
        let top = self.a.pos();
        self.a.sub_imm_lsl12(IP1, IP1, (PAGE >> 12) as u32);
        self.a.ldst(STRX, 8, ZR, IP1, 0);
        self.a.sub_imm(IP0, IP0, 1);
        let p = self.a.cbnz(IP0);
        self.a.patch(p, top);
    }

    /// The pinned callee-saved registers at [fp - 8k] (ints, then floats), paired by class.
    fn callee_saves(&mut self, save: bool) {
        let ni = self.p.used_callee_int.len();
        let n = ni + self.p.used_callee_flt.len();
        let reg = |p: &FastPlanScratch, k: usize| if k < ni { (false, p.used_callee_int[k]) } else { (true, p.used_callee_flt[k - ni]) };
        let mut k = 0usize;
        while k < n {
            let (fp, r) = reg(self.p, k);
            if k + 1 < n && reg(self.p, k + 1).0 == fp {
                let off = -8 * (k as i32 + 2);
                let r2 = reg(self.p, k + 1).1;
                if save { self.a.stp(fp, r2, r, FP, off) } else { self.a.ldp(fp, r2, r, FP, off) }
                k += 2;
            } else {
                let op = match (fp, save) {
                    (false, true) => STRX,
                    (false, false) => LDRX,
                    (true, true) => STRD,
                    (true, false) => LDRD,
                };
                self.a.ldst(op, 8, r, FP, -8 * (k as i64 + 1));
                k += 1;
            }
        }
    }

    fn epilogue(&mut self) {
        self.callee_saves(false);
        if !self.m.frameless {
            self.a.mov_sp(SP, FP);
            self.a.ldp_post(FP, LR, SP, 16);
        }
        self.a.ret();
    }

    /// Parameters into their homes: pinned registers and frame words now; block-local ones
    /// stay where they arrive (block 0's cache takes them).
    fn params_prologue(&mut self) {
        let f = self.f;
        let (mut ni, mut nf, mut k) = (0usize, 0usize, 0i64);
        for p in &f.params {
            let flt = self.is_flt(p.0);
            let src = if !flt && ni < INT_ARGS {
                ni += 1;
                Some(ni as u8 - 1)
            } else if flt && nf < FLT_ARGS {
                nf += 1;
                Some(nf as u8 - 1)
            } else {
                None
            };
            let h = self.home(p.0);
            match src {
                Some(r) => {
                    // Incoming registers and pinned registers are disjoint.
                    match h {
                        FastHome::PinnedInt(d) => self.a.mov(d, r),
                        FastHome::PinnedFlt(d) => self.a.fmov(d, r),
                        FastHome::Stack(o) => self.a.ldst(if flt { STRD } else { STRX }, 8, r, SP, o as i64),
                        FastHome::Local => self.seeds.push((p.0, flt, r as i32, true)),
                        FastHome::Remat | FastHome::Dead => {}
                    }
                }
                None => {
                    let off = 16 + 8 * k;
                    k += 1;
                    let op = if flt { LDRD } else { LDRX };
                    match h {
                        FastHome::PinnedInt(d) | FastHome::PinnedFlt(d) => self.a.ldst(op, 8, d, FP, off),
                        FastHome::Stack(o) => {
                            let t = if flt { FS0 } else { S1 };
                            self.a.ldst(op, 8, t, FP, off);
                            self.a.ldst(if flt { STRD } else { STRX }, 8, t, SP, o as i64);
                        }
                        // [fp + off] = [sp + frame + off]: already its frame word
                        FastHome::Local => self.seeds.push((p.0, flt, self.m.frame_bytes + off as i32, false)),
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
        let frame = self.m.frame_bytes as i64;
        if !self.m.frameless {
            self.a.stp_pre(FP, LR, SP, -16);
            self.a.mov_sp(FP, SP);
            self.stack_probe(frame);
            self.a.add_any(SP, SP, -frame);
        }
        self.callee_saves(true);
        if let Some(d) = self.m.dom_slot {
            // the thread's domain base (slot 0 of its thread-local block), once
            self.tls_block_ip0();
            self.a.e(0xF940_0000 | (IP0 as u32) << 5 | IP0 as u32);
            self.a.ldst(STRX, 8, IP0, SP, d as i64);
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
            let b = &f.blocks[bi];
            let n = b.insts.len();
            let start = self.p.block_start[bi];
            // the compare the branch reads, emitted with it (cmp + b.cond)
            let fused = match (&b.term, b.insts.last()) {
                (Term::Branch(c, ..), Some(last)) => match Cmp::of(last) {
                    Some((d, cmp)) if d == *c && self.p.life[c.0 as usize].uses == 1 && self.p.life[c.0 as usize].defs == 1 && self.home(c.0) == FastHome::Local => Some(cmp),
                    _ => None,
                },
                _ => None,
            };
            let mut stored = false;
            for (ii, i) in b.insts.iter().enumerate() {
                crate::fast_emit::note_pos(&mut self.pc_map, (self.a.pos() * 4) as u32, b.pos[ii]);
                if self.rir_map_on {
                    self.rir_map.push(((self.a.pos() * 4) as u32, bi as u32, ii as u32));
                }
                if std::mem::take(&mut stored) || fused.is_some() && ii + 1 == n {
                    continue;
                }
                self.pos = start + ii as u32;
                stored = self.inst(i, b.insts.get(ii + 1));
            }
            crate::fast_emit::note_pos(&mut self.pc_map, (self.a.pos() * 4) as u32, b.term_pos);
            if self.rir_map_on {
                self.rir_map.push(((self.a.pos() * 4) as u32, bi as u32, u32::MAX));
            }
            // a fused compare's operands were last read at its own position (n - 1): reading them
            // in the terminator at n would let the cache take their registers as dead
            self.pos = start + if fused.is_some() { n - 1 } else { n } as u32;
            self.term(bi, fused);
        }
        let mut unwind_tab: Vec<(u32, u32)> = Vec::with_capacity(self.pads.len());
        for &(ret, pad) in &self.pads {
            unwind_tab.push(((ret * 4) as u32, (self.block_pos[pad as usize] * 4) as u32));
        }
        for k in 0..self.fixups.len() {
            let (at, t) = self.fixups[k];
            let target = self.block_pos[t as usize];
            self.a.patch(at, target);
        }
        for (at, start, t) in std::mem::take(&mut self.jt_fix) {
            let rel = (self.block_pos[t as usize] as i64 - start as i64) * 4;
            self.a.w[at] = rel as i32 as u32;
        }
        self.tls_cold_stubs();
        self.text_words = self.a.pos();
        // float literal pool (8-byte entries, deduplicated), then the address pool
        if !self.fpool.is_empty() {
            if self.a.pos() % 2 != 0 {
                self.a.udf();
            }
            let mut placed: Vec<(u64, usize)> = Vec::new();
            for k in 0..self.fpool.len() {
                let (at, bits) = self.fpool[k];
                let addr = match placed.iter().find(|p| p.0 == bits) {
                    Some(p) => p.1,
                    None => {
                        let addr = self.a.pos();
                        self.a.e(bits as u32);
                        self.a.e((bits >> 32) as u32);
                        placed.push((bits, addr));
                        addr
                    }
                };
                self.a.patch(at, addr);
            }
        }
        if !self.apool.is_empty() {
            if self.a.pos() % 2 != 0 {
                self.a.udf();
            }
            let mut placed: Vec<(Reloc, usize)> = Vec::new();
            for k in 0..self.apool.len() {
                let (at, r) = self.apool[k];
                let addr = match placed.iter().find(|p| p.0 == r) {
                    Some(p) => p.1,
                    None => {
                        let a2 = self.a.pos();
                        self.a.e(0);
                        self.a.e(0);
                        placed.push((r, a2));
                        self.relocs.push(RelocAt { at: (a2 * 4) as u32, kind: RelocKind::Pool64, target: r });
                        a2
                    }
                };
                self.a.patch(at, addr);
            }
        }
        // unwind info for the runtime's frame walk
        let mut saved: Vec<u32> = self.p.used_callee_int.iter().map(|r| *r as u32).collect();
        saved.extend(self.p.used_callee_flt.iter().map(|x| 0x100 | *x as u32));
        for w in crate::rir::unwind_info_words(&saved, &unwind_tab, &[], self.m.frame_bytes as u32) {
            self.a.e(w);
        }
    }

    // ---- control flow

    fn cond_br(&mut self, c: CondBr, target: u32) {
        let p = match c {
            CondBr::B(cc) => self.a.bcond(cc),
            CondBr::Z(r) => self.a.cbz(r),
            CondBr::Nz(r) => self.a.cbnz(r),
            CondBr::Tz(r, bit) => self.a.tbz(false, r, bit),
            CondBr::Tnz(r, bit) => self.a.tbz(true, r, bit),
        };
        self.fixups.push((p, target));
    }

    fn jump_to(&mut self, target: u32, bi: usize) {
        if self.next_block[bi] != target {
            let p = self.a.b();
            self.fixups.push((p, target));
        }
    }

    fn branch_pair(&mut self, yes: CondBr, no: CondBr, tt: u32, ff: u32, bi: usize) {
        if tt == self.next_block[bi] {
            self.cond_br(no, ff);
        } else {
            self.cond_br(yes, tt);
            self.jump_to(ff, bi);
        }
    }

    fn cmp_imm(&mut self, ra: u8, v: i64) {
        if (0..4096).contains(&v) {
            self.a.e(0xF100_001F | (v as u32) << 10 | (ra as u32) << 5);
        } else if (-4095..0).contains(&v) {
            self.a.e(0xB100_001F | ((-v) as u32) << 10 | (ra as u32) << 5);
        } else {
            self.a.mov_imm(S1, v);
            self.a.cmp(ra, S1);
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
                let mut av = 0u32;
                match fused {
                    Some(Cmp::K(cnd @ (Cond::Eq | Cond::Ne), _, a, 0)) => {
                        let r = self.use_i(a, S0, &mut av);
                        self.flush_dirty();
                        let (yes, no) = if cnd == Cond::Eq { (CondBr::Z(r), CondBr::Nz(r)) } else { (CondBr::Nz(r), CondBr::Z(r)) };
                        self.branch_pair(yes, no, *tt, *ff, bi);
                    }
                    Some(Cmp::R(cnd, sg, a, b)) => {
                        let ra = self.use_i(a, S0, &mut av);
                        let rb = self.use_i(b, S1, &mut av);
                        self.flush_dirty();
                        self.a.cmp(ra, rb);
                        let cc = icc(cnd, sg);
                        self.branch_pair(CondBr::B(cc), CondBr::B(cc ^ 1), *tt, *ff, bi);
                    }
                    Some(Cmp::K(cnd, sg, a, k)) => {
                        let ra = self.use_i(a, S0, &mut av);
                        self.flush_dirty();
                        self.cmp_imm(ra, k);
                        let cc = icc(cnd, sg);
                        self.branch_pair(CondBr::B(cc), CondBr::B(cc ^ 1), *tt, *ff, bi);
                    }
                    Some(Cmp::F(cnd, w, a, b)) => {
                        let mut avf = 0u32;
                        let xa = self.use_f(a, FS0, &mut avf);
                        let xb = self.use_f(b, FS1, &mut avf);
                        self.flush_dirty();
                        self.a.fcmp(w, xa, xb);
                        let cc = fcc(cnd);
                        self.branch_pair(CondBr::B(cc), CondBr::B(cc ^ 1), *tt, *ff, bi);
                    }
                    Some(Cmp::O(..)) => unreachable!("no overflow compares before the backend's passes"),
                    None => {
                        let r = self.use_i(*c, S0, &mut av);
                        self.flush_dirty();
                        self.branch_pair(CondBr::Nz(r), CondBr::Z(r), *tt, *ff, bi);
                    }
                }
            }
            Term::Switch(_, tab) if tab.targets.is_empty() => {
                self.flush_dirty();
                self.jump_to(tab.default, bi);
            }
            Term::Switch(x, tab) => {
                let mut av = 0u32;
                let r = self.use_i(*x, S0, &mut av);
                self.flush_dirty();
                let idx = if tab.min == 0 {
                    r
                } else if (1..4096).contains(&tab.min) {
                    self.a.sub_imm(IP0, r, tab.min as u32);
                    IP0
                } else {
                    self.a.mov_imm(IP0, tab.min);
                    self.a.rrr(0xCB00_0000, IP0, r, IP0);
                    IP0
                };
                self.cmp_imm(idx, tab.targets.len() as i64 - 1);
                self.cond_br(CondBr::B(HI), tab.default);
                self.a.e(0x1000_0000 | (4 << 5) | IP1 as u32); // adr x17, .+16
                self.a.e(0xB8A0_7800 | (idx as u32) << 16 | (IP1 as u32) << 5 | IP0 as u32); // ldrsw x16, [x17, idx, lsl #2]
                self.a.rrr(0x8B00_0000, IP1, IP1, IP0);
                self.a.e(0xD61F_0000 | (IP1 as u32) << 5); // br x17
                let start = self.a.pos();
                for &t in &tab.targets {
                    let at = self.a.pos();
                    self.a.e(0);
                    self.jt_fix.push((at, start, t));
                }
            }
            Term::Ret(vals) => {
                // At most two results per bank (prepare_fast).
                let mut mv = [(MLoc::K(0), MLoc::K(0)); 4];
                let (mut ni, mut nf) = (0u8, 0u8);
                for (i, v) in vals.iter().enumerate() {
                    if self.is_flt(v.0) {
                        mv[i] = (MLoc::F(nf), self.mloc(*v));
                        nf += 1;
                    } else {
                        mv[i] = (MLoc::R(ni), self.mloc(*v));
                        ni += 1;
                    }
                }
                self.moves(&mv[..vals.len()]);
                self.epilogue();
            }
            Term::Unreachable => self.a.udf(),
            Term::Invoke(normal, unwind) => {
                // everything was home at the call (flush before it): the unwinder lands on the
                // pad itself
                self.pads.push((self.last_call_ret, *unwind));
                self.flush_dirty();
                self.jump_to(*normal, bi);
            }
            Term::Resume => {
                self.call_far(Reloc::Resume);
                self.a.udf();
            }
            Term::BranchCmp(..) => unreachable!("rejected by the plan"),
        }
    }

    // ---- instructions

    /// Sink arithmetic directly into a pinned cell when its temporary dies at the store.
    fn stored_result(&self, d: VReg, next: Option<&Inst>) -> Option<u8> {
        let Inst::Store(Mem::Int(..), p, off, v) = next? else { return None };
        if d != *v || self.home(d.0) != FastHome::Local || self.p.life[d.0 as usize].last_use != self.pos + 1 {
            return None;
        }
        let FastHome::PinnedInt(rd) = self.home(self.p.cell_of(*p, *off)?) else { return None };
        Some(rd)
    }

    /// True if this instruction also emitted the following store.
    fn inst(&mut self, i: &Inst, next: Option<&Inst>) -> bool {
        if let Some(d) = pure_def(i) {
            if matches!(self.home(d.0), FastHome::Remat | FastHome::Dead) {
                return false;
            }
        }
        match i {
            Inst::Iconst(d, k) => {
                let rd = self.def_i(*d, 0);
                self.a.mov_imm(rd, *k);
                self.fin_i(*d, rd);
            }
            Inst::Fconst(d, bits, f64_) => {
                let xd = self.def_f(*d, 0);
                self.fconst_into(xd, *bits, *f64_);
                self.fin_f(*d, xd);
            }
            Inst::Mov(d, s) => self.mov(*d, *s),
            Inst::IBin(op, it, d, a, b) => {
                let mut av = 0;
                let ra = self.use_i(*a, S0, &mut av);
                let rb = self.use_i(*b, S1, &mut av);
                let store = self.stored_result(*d, next);
                let rd = store.unwrap_or_else(|| self.def_i(*d, av));
                self.ibin_rr(*op, *it, rd, ra, rb);
                if store.is_some() { return true; }
                self.fin_i(*d, rd);
            }
            Inst::IBinI(op, it, d, a, k) => {
                let mut av = 0;
                let ra = self.use_i(*a, S0, &mut av);
                let store = self.stored_result(*d, next);
                let rd = store.unwrap_or_else(|| self.def_i(*d, av));
                self.ibin_imm(*op, *it, rd, ra, *k);
                if store.is_some() { return true; }
                self.fin_i(*d, rd);
            }
            Inst::IBit(o, d, a) => {
                let mut av = 0;
                let ra = self.use_i(*a, S0, &mut av);
                let rd = self.def_i(*d, av);
                match o {
                    BitOp::Clz => self.a.e(0xDAC0_1000 | (ra as u32) << 5 | rd as u32),
                    BitOp::Bswap => self.a.e(0xDAC0_0C00 | (ra as u32) << 5 | rd as u32),
                    BitOp::Rev => self.a.e(0xDAC0_0000 | (ra as u32) << 5 | rd as u32),
                    BitOp::Ctz => {
                        self.a.e(0xDAC0_0000 | (ra as u32) << 5 | rd as u32);
                        self.a.e(0xDAC0_1000 | (rd as u32) << 5 | rd as u32);
                    }
                    BitOp::Popcnt => {
                        self.a.fmov_from_gp(true, FS2, ra);
                        self.a.e(0x0E20_5800 | (FS2 as u32) << 5 | FS2 as u32);
                        self.a.e(0x0E31_B800 | (FS2 as u32) << 5 | FS2 as u32);
                        self.a.fmov_to_gp(false, rd, FS2);
                    }
                }
                self.fin_i(*d, rd);
            }
            Inst::INeg(it, d, a) | Inst::INot(it, d, a) => {
                let mut av = 0;
                let ra = self.use_i(*a, S0, &mut av);
                let rd = self.def_i(*d, av);
                if matches!(i, Inst::INeg(..)) {
                    self.a.rrr(0xCB00_0000, rd, ZR, ra);
                } else {
                    self.a.rrr(0xAA20_0000, rd, ZR, ra);
                }
                self.a.extend(rd, rd, it.bits, it.signed);
                self.fin_i(*d, rd);
            }
            Inst::ICmp(c, signed, d, a, b) => {
                let mut av = 0;
                let ra = self.use_i(*a, S0, &mut av);
                let rb = self.use_i(*b, S1, &mut av);
                self.a.cmp(ra, rb);
                let rd = self.def_i(*d, av);
                self.a.cset(rd, icc(*c, *signed));
                self.fin_i(*d, rd);
            }
            Inst::ICmpI(c, signed, d, a, k) => {
                let mut av = 0;
                let ra = self.use_i(*a, S0, &mut av);
                self.cmp_imm(ra, *k);
                let rd = self.def_i(*d, av);
                self.a.cset(rd, icc(*c, *signed));
                self.fin_i(*d, rd);
            }
            Inst::FCmp(c, f64_, d, a, b) => {
                let mut avf = 0;
                let xa = self.use_f(*a, FS0, &mut avf);
                let xb = self.use_f(*b, FS1, &mut avf);
                self.a.fcmp(*f64_, xa, xb);
                let rd = self.def_i(*d, 0);
                self.a.cset(rd, fcc(*c));
                self.fin_i(*d, rd);
            }
            Inst::FBin(op, f64_, d, a, b) => {
                let mut avf = 0;
                let xa = self.use_f(*a, FS0, &mut avf);
                let xb = self.use_f(*b, FS1, &mut avf);
                match op {
                    FOp::MinLt | FOp::MaxGt => {
                        // a < b ? a : b (fcmp; fcsel mi / gt: unordered picks b)
                        self.a.fcmp(*f64_, xa, xb);
                        let xd = self.def_f(*d, avf);
                        let cond = if *op == FOp::MinLt { MI } else { GT };
                        self.a.e(0x1E20_0C00 | if *f64_ { DBL } else { 0 } | (xb as u32) << 16 | (cond as u32) << 12 | (xa as u32) << 5 | xd as u32);
                        self.fin_f(*d, xd);
                    }
                    FOp::Min | FOp::Max => {
                        // a signaling NaN would propagate through fminnm / fmaxnm: each input
                        // quieted first, so one NaN gives the other input
                        self.a.fp3(FMINNM, *f64_, FS2, xa, xa);
                        self.a.fp3(FMINNM, *f64_, FS1, xb, xb);
                        let xd = self.def_f(*d, avf);
                        self.a.fp3(if *op == FOp::Min { FMINNM } else { FMAXNM }, *f64_, xd, FS2, FS1);
                        self.fin_f(*d, xd);
                    }
                    _ => {
                        let xd = self.def_f(*d, avf);
                        let opc = match op {
                            FOp::Add => FADD,
                            FOp::Sub => FSUB,
                            FOp::Mul => FMUL,
                            _ => FDIV,
                        };
                        self.a.fp3(opc, *f64_, xd, xa, xb);
                        self.fin_f(*d, xd);
                    }
                }
            }
            Inst::FUnary(op, f64_, d, a) => {
                let mut avf = 0;
                let xa = self.use_f(*a, FS0, &mut avf);
                let xd = self.def_f(*d, avf);
                let opc = match op {
                    FUn::Neg => FNEG,
                    FUn::Abs => FABS,
                    FUn::Sqrt => FSQRT,
                    FUn::Floor => FRINTM,
                    FUn::Ceil => FRINTP,
                    FUn::Trunc => FRINTZ,
                    FUn::RoundEven => FRINTN,
                    FUn::RoundAway => FRINTA,
                };
                self.a.fp2(opc, *f64_, xd, xa);
                self.fin_f(*d, xd);
            }
            Inst::Conv(c, d, s) => self.conv(*c, *d, *s),
            Inst::Sel(d, c, a, b) => {
                let mut av = 0;
                let rc = self.use_i(*c, S0, &mut av);
                self.cmp_imm(rc, 0);
                if self.is_flt(d.0) {
                    let w = self.p.val_cls[d.0 as usize] == Cls::F64;
                    let mut avf = 0;
                    let xa = self.use_f(*a, FS0, &mut avf);
                    let xb = self.use_f(*b, FS1, &mut avf);
                    let xd = self.def_f(*d, avf);
                    self.a.e(0x1E20_0C00 | if w { DBL } else { 0 } | (xb as u32) << 16 | (NE as u32) << 12 | (xa as u32) << 5 | xd as u32);
                    self.fin_f(*d, xd);
                } else {
                    let mut av = 0;
                    let ra = self.use_stored(*a, S0, &mut av);
                    let rb = self.use_stored(*b, S1, &mut av);
                    let rd = self.def_i(*d, av);
                    self.a.csel(rd, ra, rb, NE);
                    self.fin_i(*d, rd);
                }
            }
            Inst::Load(m, d, base, off) => self.load(*m, *d, *base, *off),
            Inst::Store(m, base, off, src) => self.store(*m, *base, *off, *src),
            Inst::AtomicLoad(Mem::Int(n, signed), AtomOrd::Acquire | AtomOrd::AcqRel | AtomOrd::SeqCst, d, base) => {
                let mut av = 0;
                let rb = self.use_i(*base, S1, &mut av);
                let rd = self.def_i(*d, av);
                self.a.e(0x08DF_FC00 | n.trailing_zeros() << 30 | (rb as u32) << 5 | rd as u32); // ldar
                if *signed && *n < 8 { self.a.extend(rd, rd, 8 * n, true); }
                self.fin_i(*d, rd);
            }
            Inst::AtomicLoad(m, _, d, base) => self.load(*m, *d, *base, 0),
            Inst::AtomicStore(Mem::Int(n, _), AtomOrd::Release | AtomOrd::AcqRel | AtomOrd::SeqCst, base, src) => {
                let mut av = 0;
                let rb = self.use_i(*base, S1, &mut av);
                let rs = self.use_stored(*src, S0, &mut av);
                self.a.e(0x089F_FC00 | n.trailing_zeros() << 30 | (rb as u32) << 5 | rs as u32); // stlr
            }
            Inst::AtomicStore(m, _, base, src) => self.store(*m, *base, 0, *src),
            Inst::Fence(order, single) => {
                if !*single && *order != AtomOrd::Relaxed {
                    self.a.e(if *order == AtomOrd::Acquire { 0xD503_39BF } else { 0xD503_3BBF }); // dmb ishld / ish
                }
            }
            Inst::LoadX(m, d, base, idx, sh, off) | Inst::StoreX(m, base, idx, sh, off, d) => {
                let load = matches!(i, Inst::LoadX(..));
                let flt = !matches!(m, Mem::Int(..));
                let (op, size) = mem_op(*m, load);
                let mut av = 0;
                let rb = self.use_i(*base, S1, &mut av);
                let ri = self.use_i(*idx, IP0, &mut av);
                let r = match (load, flt) {
                    (true, false) => self.def_i(*d, av),
                    (true, true) => self.def_f(*d, 0),
                    (false, false) => self.use_stored(*d, S0, &mut av),
                    (false, true) => self.use_f(*d, FS0, &mut 0),
                };
                if *off == 0 && (*sh == 0 || *sh as u32 == size.trailing_zeros()) {
                    // LDR/STR (register), LSL by zero or the access size.
                    self.a.e((op & !0x0100_0000) | 0x0020_6800 | (ri as u32) << 16
                        | u32::from(*sh != 0) << 12 | (rb as u32) << 5 | r as u32);
                } else {
                    // ldst can use ip1 for the displacement.
                    self.a.e(0x8B00_0000 | (ri as u32) << 16 | (*sh as u32) << 10 | (rb as u32) << 5 | IP0 as u32);
                    self.a.ldst(op, size, r, IP0, *off as i64);
                }
                if load {
                    if flt { self.fin_f(*d, r) } else { self.fin_i(*d, r) }
                }
            }
            Inst::SlotAddr(d, s) => {
                let crate::fast_emit::FastSlot::Stack(so) = self.p.slots[*s as usize] else {
                    unreachable!("fast_emit: a promoted slot's address is never built")
                };
                let rd = self.def_i(*d, 0);
                self.a.add_any(rd, SP, so as i64);
                self.fin_i(*d, rd);
            }
            Inst::Addr(d, sym) => {
                let rd = self.def_i(*d, 0);
                if SymClass::of(self.sym_class, sym.id) == SymClass::Domain {
                    // the domain base from its frame word + the symbol's offset
                    self.a.ldst(LDRX, 8, IP0, SP, self.m.dom_slot.expect("a domain word") as i64);
                    if crate::rir::domain_off_fits_imm(*sym) {
                        self.imm32_reloc(IP1, Reloc::Sym(*sym));
                    } else {
                        self.ldr_reloc(IP1, Reloc::Sym(*sym));
                    }
                    self.a.rrr(0x8B00_0000, rd, IP0, IP1);
                } else {
                    self.ldr_reloc(rd, Reloc::Sym(*sym));
                }
                self.fin_i(*d, rd);
            }
            Inst::FnAddr(d, id) => {
                let rd = self.def_i(*d, 0);
                self.ldr_reloc(rd, Reloc::Thunk(*id));
                self.fin_i(*d, rd);
            }
            Inst::Call(c, args, rets) => self.call(c, args, rets),
            Inst::Copy(dst, src, size) => self.copy(*dst, *src, *size),
            Inst::TlsAddr(d, off) => {
                let rd = self.def_i(*d, 0);
                self.tls_block_ip0();
                self.ldr_reloc(IP1, Reloc::Sym(*off));
                self.a.rrr(0x8B00_0000, rd, IP0, IP1);
                self.fin_i(*d, rd);
            }
            Inst::Coverage { word, mask, disabled } => {
                assert!(mask.is_power_of_two());
                let at = (self.a.pos() * 4) as u32;
                self.a.e(0xD503_201F);
                self.tls_block_ip0();
                self.ldr_reloc(IP1, Reloc::Sym(*disabled));
                self.a.e(0xF860_6800 | (IP1 as u32) << 16 | (IP0 as u32) << 5 | IP0 as u32);
                let skip = self.a.cbnz(IP0);
                self.a.mov_imm64_fixed(IP0, *word);
                self.a.mov_imm(IP1, *mask as i64);
                self.a.e(0xF820_3000 | (IP1 as u32) << 16 | (IP0 as u32) << 5 | ZR as u32);
                let end = self.a.pos();
                self.a.patch(skip, end);
                self.relocs.push(RelocAt { at, kind: RelocKind::A64CoverageBit { bit: mask.trailing_zeros() as u8, words: end as u32 - at / 4 }, target: Reloc::Value(*word) });
            }
            _ => unreachable!("fast_emit: rejected by the plan: {:?}", i),
        }
        false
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
            let xs = self.use_f(s, FS0, &mut av);
            let xd = self.def_f(d, av);
            self.a.fmov(xd, xs);
            self.fin_f(d, xd);
        } else {
            let rs = self.use_i(s, S0, &mut av);
            let rd = self.def_i(d, av);
            self.a.mov(rd, rs);
            self.fin_i(d, rd);
        }
    }

    fn load(&mut self, m: Mem, d: VReg, base: VReg, off: i32) {
        let (op, size) = mem_op(m, true);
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
                    if flt {
                        let xd = self.def_f(d, 0);
                        self.a.ldst(op, size, xd, SP, home as i64);
                        self.fin_f(d, xd);
                    } else {
                        let rd = self.def_i(d, 0);
                        self.a.ldst(op, size, rd, SP, home as i64);
                        self.fin_i(d, rd);
                    }
                    return;
                }
                (h, None) => unreachable!("fast_emit: cell home {:?}", h),
            };
            if flt {
                let xd = self.def_f(d, av);
                self.a.fmov(xd, src);
                self.fin_f(d, xd);
            } else {
                let rd = self.def_i(d, av);
                match m {
                    Mem::Int(n, signed) if n < 8 => self.a.extend(rd, src, n * 8, signed),
                    _ => self.a.mov(rd, src),
                }
                self.fin_i(d, rd);
            }
            return;
        }
        let mut av = 0;
        let (rb, o) = match self.p.frame_addr(base.0) {
            Some(fo) => (SP, fo + off as i64),
            None => (self.use_i(base, S1, &mut av), off as i64),
        };
        if flt {
            let xd = self.def_f(d, 0);
            self.a.ldst(op, size, xd, rb, o);
            self.fin_f(d, xd);
        } else {
            let rd = self.def_i(d, av);
            self.a.ldst(op, size, rd, rb, o);
            self.fin_i(d, rd);
        }
    }

    fn store(&mut self, m: Mem, base: VReg, off: i32, src: VReg) {
        let flt = !matches!(m, Mem::Int(..));
        if let Some(cell) = self.p.cell_of(base, off) {
            self.store_cell(cell, flt, src);
            return;
        }
        let (op, size) = mem_op(m, false);
        // the value first, then the base
        let mut av = 0;
        let mut avf = 0;
        let rs = if !flt {
            self.use_stored(src, S0, &mut av)
        } else if self.home(src.0) == FastHome::Remat && self.p.v_remat[src.0 as usize] == FastRemat::FConst(0, matches!(m, Mem::F64)) {
            // a float 0.0: the integer store of zr
            let (zop, zsize) = if size == 8 { (STRX, 8) } else { (STRW, 4) };
            let (rb, o) = match self.p.frame_addr(base.0) {
                Some(fo) => (SP, fo + off as i64),
                None => (self.use_i(base, S1, &mut av), off as i64),
            };
            self.a.ldst(zop, zsize, ZR, rb, o);
            return;
        } else {
            self.use_f(src, FS0, &mut avf)
        };
        let (rb, o) = match self.p.frame_addr(base.0) {
            Some(fo) => (SP, fo + off as i64),
            None => (self.use_i(base, S1, &mut av), off as i64),
        };
        self.a.ldst(op, size, rs, rb, o);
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
                    let rs = self.use_i(src, S0, &mut av);
                    self.a.mov(r, rs);
                }
            }
            FastHome::PinnedFlt(x) => {
                if matches!(self.home(src.0), FastHome::Remat | FastHome::Dead) {
                    self.remat_f(x, src.0);
                } else {
                    let mut av = 0;
                    let xs = self.use_f(src, FS0, &mut av);
                    self.a.fmov(x, xs);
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
                let rs = if flt { self.use_f(src, FS0, &mut av) } else { self.use_i(src, S0, &mut av) };
                let r = match self.c.reg_of(cell) {
                    Some(r) => r,
                    None => self.alloc(flt, av),
                };
                if flt { self.a.fmov(r, rs) } else { self.a.mov(r, rs) }
                self.c.claim(flt, r, cell, true);
            }
            h => unreachable!("fast_emit: cell home {:?}", h),
        }
    }

    fn copy(&mut self, dst: VReg, src: VReg, size: u32) {
        if size == 0 || self.p.same_frame_addr(dst, src) {
            return;
        }
        if size > 256 {
            // x8 = dst, x17 = src, x16 = 16-byte chunks: ldp / stp post-index loop
            if let Some(e) = self.c.evict(false, X8, self.pos, self.p, self.m.local_spill_base) {
                self.a.ldst(STRX, 8, e.reg, SP, e.off as i64);
            }
            let mut av = 1u32 << X8;
            let rd = self.use_i(dst, S0, &mut av);
            let rs = self.use_i(src, S1, &mut av);
            self.a.mov(X8, rd);
            self.a.mov(IP1, rs);
            let size = size as i64;
            self.a.mov_imm(IP0, size / 16);
            let top = self.a.pos();
            self.a.ldp_post(S0, S1, IP1, 16);
            self.a.e(0xA880_0000 | (2u32 << 15) | (S1 as u32) << 10 | (X8 as u32) << 5 | S0 as u32);
            self.a.e(0xF100_0400 | (IP0 as u32) << 5 | IP0 as u32);
            let p = self.a.bcond(NE);
            self.a.patch(p, top);
            let mut o = 0i64;
            let rest = size % 16;
            while o + 8 <= rest {
                self.a.ldst(LDRX, 8, S0, IP1, o);
                self.a.ldst(STRX, 8, S0, X8, o);
                o += 8;
            }
            while o < rest {
                self.a.ldst(LDRB, 1, S0, IP1, o);
                self.a.ldst(STRB, 1, S0, X8, o);
                o += 1;
            }
            return;
        }
        let size = size as i64;
        let q = size >= 32 && self.qcopy;
        let fits = |o: i64| if q { o % 16 == 0 && o >= -1024 && o + size - 16 <= 1008 } else { o >= 0 && o % 8 == 0 && o + size <= 4096 * 4 || o >= -256 && o + size <= 256 };
        let mut av = 0;
        let (rd, od) = match self.p.frame_addr(dst.0) {
            Some(fo) if fits(fo) => (SP, fo),
            _ => (self.use_i(dst, S0, &mut av), 0),
        };
        let (rs, os) = match self.p.frame_addr(src.0) {
            Some(fo) if fits(fo) => (SP, fo),
            _ => (self.use_i(src, S1, &mut av), 0),
        };
        let mut o = 0i64;
        if q {
            let pair = |x: i64| x % 16 == 0 && (-1024..=1008).contains(&x);
            while o + 32 <= size && pair(os + o) && pair(od + o) {
                self.a.e(0xAD40_0000 | ((((os + o) / 16) as u32) & 0x7f) << 15 | (FS1 as u32) << 10 | (rs as u32) << 5 | FS0 as u32);
                self.a.e(0xAD00_0000 | ((((od + o) / 16) as u32) & 0x7f) << 15 | (FS1 as u32) << 10 | (rd as u32) << 5 | FS0 as u32);
                o += 32;
            }
            while o + 16 <= size {
                self.vldst(true, FS0, rs, os + o);
                self.vldst(false, FS0, rd, od + o);
                o += 16;
            }
        }
        while o + 8 <= size {
            self.a.ldst(LDRX, 8, IP0, rs, os + o);
            self.a.ldst(STRX, 8, IP0, rd, od + o);
            o += 8;
        }
        while o + 4 <= size {
            self.a.ldst(LDRW, 4, IP0, rs, os + o);
            self.a.ldst(STRW, 4, IP0, rd, od + o);
            o += 4;
        }
        while o < size {
            self.a.ldst(LDRB, 1, IP0, rs, os + o);
            self.a.ldst(STRB, 1, IP0, rd, od + o);
            o += 1;
        }
    }

    fn vldst(&mut self, load: bool, t: u8, n: u8, off: i64) {
        if off >= 0 && off % 16 == 0 && off / 16 < 4096 {
            self.a.e(if load { 0x3DC0_0000 } else { 0x3D80_0000 } | ((off / 16) as u32) << 10 | (n as u32) << 5 | t as u32);
        } else if (-256..256).contains(&off) {
            self.a.e(if load { 0x3CC0_0000 } else { 0x3C80_0000 } | ((off as u32) & 0x1ff) << 12 | (n as u32) << 5 | t as u32);
        } else {
            self.a.add_any(IP1, n, off);
            self.a.e(if load { 0x3DC0_0000 } else { 0x3D80_0000 } | (IP1 as u32) << 5 | t as u32);
        }
    }

    /// A call (Relax ABI = AAPCS64): the cache's dirty values home, the arguments into place
    /// (overflow ones at [sp + 8k] first, then one parallel move), the call; afterwards no
    /// caller-saved register holds anything, and the results' registers are their values'.
    fn call(&mut self, c: &Callee, args: &[VReg], rets: &[VReg]) {
        self.flush_dirty();
        // the indirect target first: argument moves may overwrite its register
        if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c {
            match self.mloc(*v) {
                MLoc::R(r) => self.a.mov(IP0, r),
                MLoc::M(o) => self.a.ldst(LDRX, 8, IP0, SP, o as i64),
                MLoc::K(v) => self.remat_i(IP0, v),
                MLoc::F(_) => unreachable!("fast_emit: a float call target"),
            }
        }
        let mut mv = [(MLoc::K(0), MLoc::K(0)); INT_ARGS + FLT_ARGS];
        let (mut ni, mut nf, mut k) = (0usize, 0usize, 0i64);
        for a in args {
            let flt = self.is_flt(a.0);
            if !flt && ni < INT_ARGS {
                mv[ni + nf] = (MLoc::R(ni as u8), self.mloc(*a));
                ni += 1;
            } else if flt && nf < FLT_ARGS {
                mv[ni + nf] = (MLoc::F(nf as u8), self.mloc(*a));
                nf += 1;
            } else {
                match self.mloc(*a) {
                    MLoc::R(r) => self.a.ldst(STRX, 8, r, SP, 8 * k),
                    MLoc::F(x) => self.a.ldst(STRD, 8, x, SP, 8 * k),
                    MLoc::M(o) => {
                        self.a.ldst(LDRX, 8, S1, SP, o as i64);
                        self.a.ldst(STRX, 8, S1, SP, 8 * k);
                    }
                    MLoc::K(v) if flt => {
                        self.remat_f(FS1, v);
                        self.a.ldst(STRD, 8, FS1, SP, 8 * k);
                    }
                    MLoc::K(v) => {
                        self.remat_i(S1, v);
                        self.a.ldst(STRX, 8, S1, SP, 8 * k);
                    }
                }
                k += 1;
            }
        }
        self.moves(&mv[..ni + nf]);
        match c {
            Callee::Fn(id) | Callee::CFn(id, _) => self.bl_reloc(Reloc::Call(*id)),
            Callee::Indirect(_) | Callee::CIndirect(..) => self.a.blr(IP0),
            Callee::Host(sym) | Callee::CHost(sym, _) => self.call_far(Reloc::Sym(*sym)),
            _ => unreachable!("fast_emit: rejected by the plan"),
        }
        self.last_call_ret = self.a.pos();
        if !self.f.dbg.is_empty() {
            self.vars.calls.push((2 * self.pos, 4 * self.last_call_ret as u32));
        }
        if let Some(it) = crate::fast_emit::c_signature(c).and_then(|s| s.ret_narrow) {
            self.a.extend(0, 0, it.bits, it.signed);
        }
        // every caller-saved register is the callee's now
        self.c.reset();
        let (mut ri, mut rf) = (0u8, 0u8);
        for r in rets {
            if self.is_flt(r.0) {
                self.def_from(*r, true, rf);
                rf += 1;
            } else {
                self.def_from(*r, false, ri);
                ri += 1;
            }
        }
    }

    fn ibin_rr(&mut self, op: IOp, it: IntTy, rd: u8, ra: u8, rb: u8) {
        if op == IOp::Rotl {
            // rotate left by b = rorv by -b (W form below 64 bits, a narrow value replicated)
            self.a.e(0xCB00_03E0 | (rb as u32) << 16 | IP0 as u32);
            let src = self.rot_src(it.bits, ra);
            self.a.rrr(if it.bits < 64 { 0x1AC0_2C00 } else { 0x9AC0_2C00 }, rd, src, IP0);
            self.rot_ext(it, rd);
            return;
        }
        if it == U32 && op != IOp::MulHi {
            // W forms zero-extend for free (shift amounts are taken mod 32)
            let w = match op {
                IOp::Add => 0x0B00_0000,
                IOp::Sub => 0x4B00_0000,
                IOp::Mul => 0x1B00_7C00,
                IOp::And => 0x0A00_0000,
                IOp::Or => 0x2A00_0000,
                IOp::Xor => 0x4A00_0000,
                IOp::Shl => 0x1AC0_2000,
                IOp::Shr => 0x1AC0_2400,
                IOp::Div => 0x1AC0_0800,
                IOp::Rem => {
                    self.a.rrr(0x1AC0_0800, IP0, ra, rb);
                    self.a.e(0x1B00_8000 | (rb as u32) << 16 | (ra as u32) << 10 | (IP0 as u32) << 5 | rd as u32);
                    return;
                }
                _ => unreachable!("fast_emit: rejected by the plan"),
            };
            self.a.rrr(w, rd, ra, rb);
            return;
        }
        match op {
            IOp::Add => self.a.rrr(0x8B00_0000, rd, ra, rb),
            IOp::Sub => self.a.rrr(0xCB00_0000, rd, ra, rb),
            IOp::Mul => self.a.rrr(0x9B00_7C00, rd, ra, rb),
            IOp::And => self.a.rrr(0x8A00_0000, rd, ra, rb),
            IOp::Or => self.a.rrr(0xAA00_0000, rd, ra, rb),
            IOp::Xor => self.a.rrr(0xCA00_0000, rd, ra, rb),
            IOp::Shl => self.a.rrr(0x9AC0_2000, rd, ra, rb),
            IOp::Shr => self.a.rrr(if it.signed { 0x9AC0_2800 } else { 0x9AC0_2400 }, rd, ra, rb),
            IOp::Div => self.a.rrr(if it.signed { 0x9AC0_0C00 } else { 0x9AC0_0800 }, rd, ra, rb),
            IOp::MulHi => self.a.rrr(if it.signed { 0x9B40_7C00 } else { 0x9BC0_7C00 }, rd, ra, rb),
            IOp::Rem => {
                // q = a / b in IP0; d = a - q * b (rd may alias ra or rb)
                self.a.rrr(if it.signed { 0x9AC0_0C00 } else { 0x9AC0_0800 }, IP0, ra, rb);
                self.a.e(0x9B00_8000 | (rb as u32) << 16 | (ra as u32) << 10 | (IP0 as u32) << 5 | rd as u32);
            }
            _ => unreachable!("fast_emit: rejected by the plan"),
        }
        if it.bits < 64 && !matches!(op, IOp::And | IOp::Or | IOp::Xor) {
            self.a.extend(rd, rd, it.bits, it.signed);
        }
    }

    fn rot_src(&mut self, bits: u8, ra: u8) -> u8 {
        if bits >= 32 {
            return ra;
        }
        self.a.extend(IP1, ra, bits, false);
        let mut w = bits as u32;
        while w < 32 {
            self.a.e(0x2A00_0000 | (IP1 as u32) << 16 | w << 10 | (IP1 as u32) << 5 | IP1 as u32);
            w *= 2;
        }
        IP1
    }

    fn rot_ext(&mut self, it: IntTy, rd: u8) {
        if it.bits < 64 && it != U32 {
            self.a.extend(rd, rd, it.bits, it.signed);
        }
    }

    fn ibin_imm(&mut self, op: IOp, it: IntTy, rd: u8, ra: u8, imm: i64) {
        if op == IOp::Rotl {
            let w = if it.bits < 64 { 32u32 } else { 64 };
            let r = (w - ((imm as u64 % it.bits as u64) as u32 % w)) % w;
            let base = if w == 32 { 0x1380_0000u32 } else { 0x93C0_0000 };
            let src = self.rot_src(it.bits, ra);
            self.a.e(base | (src as u32) << 16 | r << 10 | (src as u32) << 5 | rd as u32);
            self.rot_ext(it, rd);
            return;
        }
        if it == U32 && matches!(op, IOp::Shl | IOp::Shr) {
            let s = (imm & 31) as u32;
            if op == IOp::Shl {
                self.a.lsl_w(rd, ra, s);
            } else {
                self.a.e(0x5300_0000 | s << 16 | 31 << 10 | (ra as u32) << 5 | rd as u32);
            }
            return;
        }
        let mut done = true;
        match op {
            IOp::Add | IOp::Sub if it == U32 => {
                if (-4095..=4095).contains(&imm) {
                    let sub = (op == IOp::Sub) ^ (imm < 0);
                    self.a.e(if sub { 0x5100_0000 } else { 0x1100_0000 } | (imm.unsigned_abs() as u32) << 10 | (ra as u32) << 5 | rd as u32);
                } else {
                    done = false;
                }
            }
            IOp::Add | IOp::Sub => {
                let v = if op == IOp::Sub { imm.wrapping_neg() } else { imm };
                if v.unsigned_abs() < (1 << 24) {
                    self.a.add_any(rd, ra, v);
                } else {
                    done = false;
                }
            }
            IOp::Mul if imm > 0 && (imm & (imm - 1)) == 0 => {
                let s = imm.trailing_zeros();
                if it != U32 {
                    self.a.ubfm(rd, ra, (64 - s) & 63, 63 - s);
                } else if s < 32 {
                    self.a.lsl_w(rd, ra, s);
                } else {
                    self.a.e(0x2A1F_03E0 | rd as u32);
                }
            }
            IOp::Mul if mul_shift_add(imm).is_some() => match mul_shift_add(imm).unwrap() {
                (k, _) if it == U32 && k >= 32 => done = false,
                (k, true) if it == U32 => self.a.e(0x0B00_0000 | (ra as u32) << 16 | k << 10 | (ra as u32) << 5 | rd as u32),
                (k, false) if it == U32 => {
                    self.a.lsl_w(IP0, ra, k);
                    self.a.rrr(0x4B00_0000, rd, IP0, ra);
                }
                (k, true) => self.a.e(0x8B00_0000 | (ra as u32) << 16 | k << 10 | (ra as u32) << 5 | rd as u32),
                (k, false) => {
                    self.a.ubfm(IP0, ra, (64 - k) & 63, 63 - k);
                    self.a.rrr(0xCB00_0000, rd, IP0, ra);
                }
            },
            IOp::Shl => {
                let s = (imm & 63) as u32;
                self.a.ubfm(rd, ra, (64 - s) & 63, 63 - s);
            }
            IOp::Shr => {
                let s = (imm & 63) as u32;
                if it.signed {
                    self.a.sbfm(rd, ra, s, 63);
                } else {
                    self.a.ubfm(rd, ra, s, 63);
                }
            }
            IOp::And if it != U32 && matches!(imm, 0xff | 0xffff | 0xffff_ffff) => {
                let bits = match imm {
                    0xff => 8,
                    0xffff => 16,
                    _ => 32,
                };
                self.a.extend(rd, ra, bits, false);
            }
            IOp::And | IOp::Or | IOp::Xor => {
                let fields = if it == U32 { bitmask_imm32(imm as u32).map(|(r, s)| (0, r, s)) } else if it.bits == 64 { bitmask_imm(imm as u64) } else { None };
                if let Some((n, immr, imms)) = fields {
                    let base = match op {
                        IOp::And => 0x1200_0000,
                        IOp::Or => 0x3200_0000,
                        _ => 0x5200_0000,
                    };
                    self.a.e(base | (u32::from(it.bits == 64) << 31) | n << 22 | immr << 16 | imms << 10 | (ra as u32) << 5 | rd as u32);
                } else {
                    done = false;
                }
            }
            _ => done = false,
        }
        if !done {
            self.a.mov_imm(S1, imm);
            self.ibin_rr(op, it, rd, ra, S1);
            return;
        }
        if it.bits < 64 && it != U32 && !matches!(op, IOp::And | IOp::Or | IOp::Xor) {
            self.a.extend(rd, rd, it.bits, it.signed);
        }
    }

    fn conv(&mut self, c: Conv, d: VReg, s: VReg) {
        let mut av = 0;
        match c {
            Conv::IntToInt(it) => {
                let rs = self.use_i(s, S0, &mut av);
                let rd = self.def_i(d, av);
                self.a.extend(rd, rs, it.bits, it.signed);
                self.fin_i(d, rd);
            }
            Conv::IntToF(from, to64) => {
                let rs = self.use_i(s, S0, &mut av);
                let xd = self.def_f(d, 0);
                // registers hold values extended to 64 bits: a 64-bit convert is exact; u64
                // needs the unsigned form
                let op = match (from.bits == 64 && !from.signed, to64) {
                    (true, true) => 0x9E63_0000,
                    (true, false) => 0x9E23_0000,
                    (false, true) => 0x9E62_0000,
                    (false, false) => 0x9E22_0000,
                };
                self.a.e(op | (rs as u32) << 5 | xd as u32);
                self.fin_f(d, xd);
            }
            Conv::FToInt(from64, it) => {
                // fcvtz[su] saturates and maps NaN to 0 (Rust `as` for 32 / 64 bits); narrower
                // targets clamp
                let xs = self.use_f(s, FS0, &mut av);
                let rd = self.def_i(d, 0);
                let src = if from64 { DBL } else { 0 };
                let uns = if it.signed { 0 } else { 0x0001_0000 };
                if it.bits == 64 {
                    self.a.e(0x9E38_0000 | src | uns | (xs as u32) << 5 | rd as u32);
                } else {
                    self.a.e(0x1E38_0000 | src | uns | (xs as u32) << 5 | rd as u32);
                    if it.signed {
                        self.a.extend(rd, rd, 32, true);
                    }
                    if it.bits < 32 {
                        let (lo, hi): (i64, i64) = if it.signed { (-(1i64 << (it.bits - 1)), (1i64 << (it.bits - 1)) - 1) } else { (0, (1i64 << it.bits) - 1) };
                        self.a.mov_imm(IP0, hi);
                        self.a.cmp(rd, IP0);
                        self.a.csel(rd, IP0, rd, if it.signed { GT } else { HI });
                        if it.signed {
                            self.a.mov_imm(IP0, lo);
                            self.a.cmp(rd, IP0);
                            self.a.csel(rd, IP0, rd, LT);
                        }
                    }
                }
                self.fin_i(d, rd);
            }
            Conv::F32ToF64 | Conv::F64ToF32 => {
                let xs = self.use_f(s, FS0, &mut av);
                let xd = self.def_f(d, av);
                self.a.e(if c == Conv::F32ToF64 { 0x1E22_C000 } else { 0x1E62_4000 } | (xs as u32) << 5 | xd as u32);
                self.fin_f(d, xd);
            }
            Conv::BitsToF(f64_) => {
                let rs = self.use_i(s, S0, &mut av);
                let xd = self.def_f(d, 0);
                self.a.fmov_from_gp(f64_, xd, rs);
                self.fin_f(d, xd);
            }
            Conv::FToBits(f64_) => {
                let xs = self.use_f(s, FS0, &mut av);
                let rd = self.def_i(d, 0);
                self.a.fmov_to_gp(f64_, rd, xs);
                self.fin_i(d, rd);
            }
        }
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use super::*;
    use crate::fast_emit::tests::{fill, sroa_loop};

    #[cfg(target_arch = "aarch64")]
    include!("tests/diff_fast.rs");

    fn base(name: &str) -> Func {
        let mut f = Func::new(name.into(), 0);
        f.baseline = true;
        f
    }

    /// Tier-1.5 code of `f` (it must be taken).
    fn fast(f: &Func, env: &Env) -> Compiled {
        f.verify().unwrap();
        try_compile(&Default::default(), f, env).expect("the fast path takes it")
    }

    /// The regular baseline path's code of `f`.
    fn regular(f: &Func, env: &Env) -> Compiled {
        let mut options = relax_session::Options::default();
        options.opt.push("-fastbase".into());
        compile(&options, f, env).unwrap()
    }

    #[cfg(target_arch = "aarch64")]
    fn install(body: &Compiled, env: &Env) -> crate::exec::Code {
        let mut code = body.code.clone();
        crate::rir::link(&mut code, 0, &body.relocs, &|r| env.reloc_value(r)).unwrap();
        crate::exec::Code::new(&code).unwrap()
    }

    #[test]
    fn fast_emit_cell_alias_copy_on_store_preserves_old_value() {
        // v = [slot]; [slot] = 99; return v (+ the slot's value after, through a loop that keeps
        // the cell hot)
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
        #[cfg(target_arch = "aarch64")]
        {
            #[repr(C)]
            #[derive(Debug, PartialEq)]
            struct Two(u64, u64);
            let code = install(&body, &env);
            let run: extern "C" fn(u64) -> Two = unsafe { std::mem::transmute(code.ptr()) };
            assert_eq!(run(7), Two(7, 99), "the load before the store keeps the old value");
        }
    }

    #[repr(C)]
    #[derive(Debug, PartialEq, Clone, Copy)]
    struct Pair(u64, u64);

    extern "C" fn host_pair(a: u64, b: u64) -> Pair {
        Pair(a * 10 + 1, b * 10 + 2)
    }

    #[allow(clippy::too_many_arguments)]
    extern "C" fn host_many(a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64, a6: u64, a7: u64, a8: u64, a9: u64, f0: f64, f1: f64, f2: f64, f3: f64, f4: f64, f5: f64, f6: f64, f7: f64, f8: f64, f9: f64) -> u64 {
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
        let syms = [host_pair as extern "C" fn(u64, u64) -> Pair as usize as u64, host_many as *const () as usize as u64];
        let env = Env { syms: syms.as_ptr() as u64, ..Env::standalone(true) };
        let body = fast(&f, &env);
        let _ = &body;
        #[cfg(target_arch = "aarch64")]
        {
            let code = install(&body, &env);
            let run: extern "C" fn(u64, u64, f64) -> Pair = unsafe { std::mem::transmute(code.ptr()) };
            for (x0, x1, fx) in [(1u64, 2u64, 0.25f64), (100, 7, 3.0)] {
                let p = host_pair(x1, x0);
                let ints: Vec<u64> = [p.1, x0].into_iter().chain((0..8).map(|k| x1 + k + 3)).collect();
                let flts: Vec<f64> = std::iter::once(fx).chain((0..9).map(|k| fx + k as f64 + 0.5)).collect();
                let s = host_many(ints[0], ints[1], ints[2], ints[3], ints[4], ints[5], ints[6], ints[7], ints[8], ints[9], flts[0], flts[1], flts[2], flts[3], flts[4], flts[5], flts[6], flts[7], flts[8], flts[9]);
                assert_eq!(run(x0, x1, fx), Pair(p.1.wrapping_add(s), p.0), "swapped arguments, overflow arguments and swapped results ({x0}, {x1}, {fx})");
            }
        }
    }

    /// Every integer width through each operation, narrow cells, saturating float -> int and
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
            for (p, q) in [(x, one), (one, x), (nan, x), (x, nan)] {
                let d = f.vreg(Cls::F64);
                insts.push(Inst::FBin(op, true, d, p, q));
                put(&mut f, &mut insts, d);
            }
        }
        for c in [Cond::Lt, Cond::Ne, Cond::Ge] {
            let (d, e) = (f.vreg(Cls::I), f.vreg(Cls::I));
            insts.push(Inst::ICmp(c, true, d, a, b));
            insts.push(Inst::FCmp(c, true, e, x, one));
            put(&mut f, &mut insts, d);
            put(&mut f, &mut insts, e);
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
        #[cfg(target_arch = "aarch64")]
        {
            let (fc, rc) = (install(&body, &env), install(&reference, &env));
            let run_f: extern "C" fn(*mut u64, u64, u64, f64) = unsafe { std::mem::transmute(fc.ptr()) };
            let run_r: extern "C" fn(*mut u64, u64, u64, f64) = unsafe { std::mem::transmute(rc.ptr()) };
            let inputs = [(0xffff_ffff_ffff_ff85u64, 3u64, f64::NAN), (0x1234_5678_9abc_def0, 0xffff_ffff_0000_0007, f64::INFINITY), (0x8000_0000_0000_0001, 0, f64::NEG_INFINITY), (77, 0xffff_ffff_ffff_fffd, -3.7e10), (0x7f, 0x81, 1.0e300)];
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
        let m = prepare_fast(&Default::default(), &f, 0, &ARM64_FAST, &mut s).unwrap();
        assert_eq!(info.sp_off, m.frame_bytes as u32, "sp = fp - frame");
        assert_eq!(info.sp_off % 16, 0);
        let mut saved: Vec<u32> = s.used_callee_int.iter().map(|r| *r as u32).collect();
        saved.extend(s.used_callee_flt.iter().map(|x| 0x100 | *x as u32));
        assert_eq!(&*info.saved, &saved[..], "the saved registers in their save order");
        assert!(!saved.is_empty(), "values across the call are pinned");
        assert!(m.local_spill_base >= 16, "two overflow arguments below the spill area");
        assert_eq!(info.pads.len(), 1, "one invoked call");
        let words: Vec<u32> = body.code[..body.text_len as usize].chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect();
        let (ret, pad) = info.pads[0];
        let bl = words[ret as usize / 4 - 1];
        assert_eq!(bl & 0xFC00_0000, 0x9400_0000, "the pad's return address follows the bl");
        assert!(body.relocs.iter().any(|r| r.at == ret - 4 && r.target == Reloc::Call(3)));
        // the pad lands on block 3's code: its store of acc, then the resume call
        assert!(pad > ret && (pad as usize) < body.text_len as usize, "pad {pad} after the call {ret}");
        assert!(body.relocs.iter().any(|r| r.target == Reloc::Resume && r.at > pad), "the pad ends in the resume call");
    }

    #[test]
    fn fast_emit_domain_static_and_tls_addr() {
        let classes = [SymClass::Domain as u8, SymClass::Domain as u8, SymClass::Far as u8];
        let values = [16u64, 40];
        let env = Env { syms: values.as_ptr() as u64, sym_class: classes.as_ptr() as u64, ..Env::standalone(true) };
        for args in [6usize, 8] {
            let mut f = crate::rir::domain_leaf(args);
            f.baseline = true;
            let body = fast(&f, &env);
            let of = |kind: RelocKind| body.relocs.iter().filter(|r| r.kind == kind).map(|r| r.target).collect::<Vec<_>>();
            let imm = of(RelocKind::A64MovzMovk);
            assert!(imm.contains(&Reloc::Sym(Sym::new(0))) && imm.contains(&Reloc::Sym(Sym::new(1))), "domain offsets in movz / movk: {imm:?}");
            assert!(of(RelocKind::Pool64).contains(&Reloc::Sym(Sym::new(1).plus(-8))), "an address before its symbol keeps the pool word");
            let uses_uimm12x = !TLS_TWO_LOAD && !TLS_BYTE_OFFSET;
            assert_eq!(of(RelocKind::A64LdrUImm12X).contains(&Reloc::TlsKey), uses_uimm12x);
            assert_eq!(of(RelocKind::Pool64).contains(&Reloc::TlsKey), !uses_uimm12x);
            assert!(body.frame_size > 0, "the domain base has its frame word");
            #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
            super::super::tests::run_domain_leaf(args, body, Env { syms: values.as_ptr() as u64, sym_class: classes.as_ptr() as u64, ..Env::standalone(true) });
        }
        // across calls in a loop, and a thread-local address
        let mut f = crate::rir::domain_and_u32_tests::domain_call_loop();
        f.baseline = true;
        let body = fast(&f, &env);
        assert_eq!(body.relocs.iter().filter(|r| r.kind == RelocKind::A64MovzMovk).count(), 2, "both domain addresses");
        let mut t = base("tls");
        let d = t.vreg(Cls::I);
        t.rets.push(Cls::I);
        fill(&mut t, vec![Inst::TlsAddr(d, Sym::new(2))], Term::Ret(vec![d]));
        let body = fast(&t, &env);
        assert!(body.relocs.iter().any(|r| r.target == Reloc::TlsKey), "the thread's block");
        assert!(body.relocs.iter().any(|r| r.target == Reloc::TlsSlow), "its cold stub");
        assert!(body.relocs.iter().any(|r| r.target == Reloc::Sym(Sym::new(2))), "the variable's offset");
        assert!(body.frame_size == 0 && u32::from_le_bytes(body.code[..4].try_into().unwrap()) == 0xA9BF_7BFD, "a frame record (lr) around the stub's call");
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
        assert!(direct.text_len < off.text_len, "the promoted slots make the loop smaller: {} vs {} bytes", direct.text_len, off.text_len);
        // not a baseline body: the regular path
        let mut full = f.clone();
        full.baseline = false;
        assert_ne!(compile(&Default::default(), &full, &env).unwrap().code, default.code);
        #[cfg(target_arch = "aarch64")]
        {
            let (fc, rc) = (install(&direct, &env), install(&off, &env));
            let run_f: extern "C" fn(*const u64, u64) -> u64 = unsafe { std::mem::transmute(fc.ptr()) };
            let run_r: extern "C" fn(*const u64, u64) -> u64 = unsafe { std::mem::transmute(rc.ptr()) };
            let data: Vec<u64> = (0..9).map(|k| k * 0x1_0000_0003).collect();
            for n in [0u64, 1, 9] {
                assert_eq!(run_f(data.as_ptr(), n), run_r(data.as_ptr(), n), "the loop over {n} words");
            }
        }
    }

    /// A branch's fused compare under register pressure: more loads than the cache's pool, all
    /// but two stored back, those two read only by the compare. Its first operand reloads into
    /// a full cache while the second is cached; the second's register is not free (its last read
    /// is the compare's own), so both keep their values. Every operand pair, both banks, both
    /// orders of the data; fast and regular code agree with the expected branch.
    #[test]
    fn fast_emit_fused_branch_keeps_compare_operands_under_pressure() {
        let env = Env::standalone(true);
        // one pool's worth plus two: the first loads go to their frame words
        for (flt, n) in [(false, ARM64_FAST.caller_int.len() + 2), (true, ARM64_FAST.caller_flt.len() + 2)] {
            let (cls, m) = if flt { (Cls::F64, Mem::F64) } else { (Cls::I, Mem::Int(8, false)) };
            let data: Vec<u64> = (1..=n as u64).map(|k| if flt { (k as f64).to_bits() } else { k }).collect();
            let rev: Vec<u64> = data.iter().rev().copied().collect();
            for i in 0..n {
                for j in (0..n).filter(|&j| j != i) {
                    let mut f = base("fused_pressure");
                    let (src, dst) = (f.vreg(Cls::I), f.vreg(Cls::I));
                    f.params.extend([src, dst]);
                    f.rets.push(Cls::I);
                    let vals: Vec<VReg> = (0..n).map(|_| f.vreg(cls)).collect();
                    let [c, one, zero] = std::array::from_fn(|_| f.vreg(Cls::I));
                    let mut insts: Vec<Inst> = vals.iter().enumerate().map(|(k, &v)| Inst::Load(m, v, src, 8 * k as i32)).collect();
                    insts.extend((0..n).filter(|&k| k != i && k != j).map(|k| Inst::Store(m, dst, 8 * k as i32, vals[k])));
                    insts.push(if flt { Inst::FCmp(Cond::Lt, true, c, vals[i], vals[j]) } else { Inst::ICmp(Cond::Lt, false, c, vals[i], vals[j]) });
                    fill(&mut f, insts, Term::Branch(c, 1, 2));
                    fill(&mut f, vec![Inst::Iconst(one, 1)], Term::Ret(vec![one]));
                    fill(&mut f, vec![Inst::Iconst(zero, 0)], Term::Ret(vec![zero]));
                    let body = fast(&f, &env);
                    let reference = regular(&f, &env);
                    let _ = (&body, &reference, &data, &rev);
                    #[cfg(target_arch = "aarch64")]
                    {
                        let (fc, rc) = (install(&body, &env), install(&reference, &env));
                        let run_f: extern "C" fn(*const u64, *mut u64) -> u64 = unsafe { std::mem::transmute(fc.ptr()) };
                        let run_r: extern "C" fn(*const u64, *mut u64) -> u64 = unsafe { std::mem::transmute(rc.ptr()) };
                        for input in [&data, &rev] {
                            let want = if flt { (f64::from_bits(input[i]) < f64::from_bits(input[j])) as u64 } else { (input[i] < input[j]) as u64 };
                            let (mut got_f, mut got_r) = (vec![0u64; n], vec![0u64; n]);
                            let (bf, br) = (run_f(input.as_ptr(), got_f.as_mut_ptr()), run_r(input.as_ptr(), got_r.as_mut_ptr()));
                            assert_eq!((bf, br), (want, want), "the branch on v{i} < v{j} (float {flt}, {:?}): (fast, regular)", &input[..2]);
                            assert_eq!(got_f, got_r, "the stored values (float {flt}, v{i} < v{j})");
                        }
                    }
                }
            }
        }
    }

    /// `Dispatch::Immutable` (`compile_dispatch`): what the fast path takes it emits byte for byte
    /// as under `Dispatch::Legacy`, with the regular path's projections (the same fields on the same slot,
    /// thunk and symbol targets), and only fixups Thing 3 records. A probe it would take is refused
    /// before it runs. On arm64 hosts the body runs through an immutable thunk whose word is
    /// republished under it.
    #[test]
    fn fast_emit_immutable_dispatch_matches_the_regular_path() {
        let env = Env::standalone(true);
        let mut f = base("dispatch");
        let a = f.vreg(Cls::I);
        let g = f.vreg(Cls::I);
        f.params.extend([a, g]);
        f.rets.push(Cls::I);
        let [r1, r2, p, s1, s2] = std::array::from_fn(|_| f.vreg(Cls::I));
        fill(&mut f, vec![
            Inst::Call(Callee::Fn(3), vec![a], vec![r1]),
            Inst::Call(Callee::Indirect(g), vec![r1], vec![r2]),
            Inst::FnAddr(p, 4),
            Inst::IBin(IOp::Add, U64, s1, r2, p),
            Inst::Call(Callee::Host(Sym::new(0)), vec![s1], vec![s2]),
        ], Term::Ret(vec![s2]));
        f.verify().unwrap();
        let direct = fast(&f, &env);
        let options = relax_session::Options::default();
        let mut slow = relax_session::Options::default();
        slow.opt.push("-fastbase".into());
        // (field, target) of every slot, thunk and symbol fixup, in order
        let projections = |c: &Compiled| -> Vec<String> {
            let mut v: Vec<String> = c.relocs.iter().filter(|r| matches!(r.target, Reloc::Call(_) | Reloc::Thunk(_) | Reloc::Slot(_) | Reloc::Body(_) | Reloc::Sym(_))).map(|r| format!("{:?} {:?}", r.kind, r.target)).collect();
            v.sort();
            v
        };
        let canonical = |r: &RelocAt| !matches!(r.kind, RelocKind::A64CoverageBit { .. } | RelocKind::X64Rel32 | RelocKind::X64Branch32 | RelocKind::Imm32) && !matches!(r.target, Reloc::Value(_));
        assert_eq!(projections(&direct), ["A64Branch26 Call(3)", "Pool64 Sym(Sym { id: 0, off: 0 })", "Pool64 Thunk(4)"]);
        for sync in [ReceiverSync::Isb, ReceiverSync::SyncCore] {
            let dispatch = Dispatch::Immutable(sync);
            let imm = compile_dispatch(&options, &f, &env, None, dispatch).unwrap();
            assert_eq!((&imm.code, &imm.relocs), (&direct.code, &direct.relocs), "the fast path, legacy bytes ({sync:?})");
            assert!(imm.relocs.iter().all(canonical), "{:?}", imm.relocs);
            let reg = compile_dispatch(&slow, &f, &env, None, dispatch).unwrap();
            assert_ne!(reg.code, imm.code, "-fastbase: the regular path");
            assert_eq!(projections(&reg), projections(&imm), "{sync:?}");
            assert!(reg.relocs.iter().all(canonical), "{:?}", reg.relocs);
        }
        // a probe the fast path takes under Legacy is refused under Immutable, before it runs
        let mut probe = base("probe");
        probe.rets.push(Cls::I);
        let r = probe.vreg(Cls::I);
        fill(&mut probe, vec![Inst::Coverage { word: 0x7700_0000_0010, mask: 4, disabled: Sym::new(0) }, Inst::Iconst(r, 1)], Term::Ret(vec![r]));
        assert!(fast(&probe, &env).relocs.iter().any(|r| matches!(r.kind, RelocKind::A64CoverageBit { .. })));
        assert!(compile_dispatch(&options, &probe, &env, None, Dispatch::Immutable(ReceiverSync::Isb)).err().expect("refused").contains("coverage probe"));
        #[cfg(target_arch = "aarch64")]
        {
            use std::sync::atomic::{AtomicU64, Ordering};
            extern "C" fn plus_ten(a: u64) -> u64 {
                a + 10
            }
            extern "C" fn times_four(a: u64) -> u64 {
                a * 4
            }
            extern "C" fn times_three(a: u64) -> u64 {
                a * 3
            }
            extern "C" fn host(a: u64) -> u64 {
                a ^ 0x100
            }
            // [body | slot 3's thunk], the thunk's table word on the heap
            let cell = Box::new(AtomicU64::new(plus_ten as *const () as u64));
            let at = direct.code.len().next_multiple_of(8);
            let (thunk, thunk_relocs) = immutable_thunk(Reloc::Slot(3), DispatchForm::Pool, ReceiverSync::Isb);
            let mut blob = direct.code.clone();
            blob.resize(at, 0);
            blob.extend_from_slice(&thunk);
            crate::rir::link(&mut blob[..at], 0, &direct.relocs, &|r| match r {
                Reloc::Call(3) => at as u64,
                Reloc::Thunk(4) => 0x40,
                Reloc::Sym(s) if s == Sym::new(0) => host as *const () as u64,
                r => panic!("{r:?}"),
            })
            .unwrap();
            crate::rir::link(&mut blob[at..], at as u64, &thunk_relocs, &|_| &*cell as *const AtomicU64 as u64).unwrap();
            let code = crate::exec::Code::new(&blob).unwrap();
            let run: extern "C" fn(u64, extern "C" fn(u64) -> u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            assert_eq!(run(5, times_three), ((5 + 10) * 3 + 0x40) ^ 0x100);
            cell.store(times_four as *const () as u64, Ordering::Release);
            assert_eq!(run(5, times_three), (5 * 4 * 3 + 0x40) ^ 0x100, "republished under the running body");
            assert_eq!(code.bytes(), &blob[..]);
        }
    }

    #[test]
    fn fast_emit_arm64_branch_range_fallback() {
        // block 0 branches over a block of more than 1 MB (copies, 8-byte pieces) to block 2
        let mut f = base("far");
        let (dst, src) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([dst, src]);
        fill(&mut f, vec![], Term::Branch(dst, 2, 1));
        fill(&mut f, vec![Inst::Copy(dst, src, 256); 4200], Term::Ret(vec![]));
        fill(&mut f, vec![], Term::Ret(vec![]));
        f.verify().unwrap();
        let mut options = relax_session::Options::default();
        options.a64.push("-qcopy".into());
        let env = Env::standalone(true);
        assert!(try_compile(&options, &f, &env).is_none(), "a branch past +-1 MB: the regular path");
        assert!(!BRANCH_RANGE.with(|c| c.get()), "the flag is cleared for the next function");
        let body = compile(&options, &f, &env).unwrap();
        assert!(body.code.len() > 1 << 20, "the regular path's long mode compiles it");
        // and the next small function is taken again
        assert!(try_compile(&options, &sroa_loop(), &env).is_some());
    }
}

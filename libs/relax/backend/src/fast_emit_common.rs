//! The part of the streaming baseline emitters both CPUs share: `fast_emit_x64.rs` and
//! `fast_emit_arm64.rs` each include this file as a module. Here are the lazy register cache's
//! reads and writes, the parallel moves, promoted slots, the walk over the blocks and the tables
//! after the code. What it takes from `super`:
//!
//! - `CFG`, `UNIT` (bytes per `Asm::pos` step), `PAIR_FLUSH`, the operand scratch registers `I0`
//!   `I1` and `F0`;
//! - `FastGen`, and its methods that emit the CPU's own instructions.

use super::*;
use crate::fast_emit::{note_pos, FastHome, FastRemat, Pool, ValState, FREE};

impl<'a> FastGen<'a> {
    pub(super) fn home(&self, v: u32) -> FastHome {
        self.p.homes[v as usize]
    }
    pub(super) fn is_flt(&self, v: u32) -> bool {
        self.p.val_cls[v as usize] != Cls::I
    }

    // ---- the cache

    fn pool(&self, flt: bool) -> &'a Pool {
        if flt { &self.p.pool_flt } else { &self.p.pool_int }
    }

    /// A cache register for `v` (never one of `avoid`): the one a call or a return wants it in
    /// when that is free, else any; a displaced value is stored first.
    fn alloc(&mut self, flt: bool, avoid: u32, v: u32) -> u8 {
        let pool = self.pool(flt);
        if let Some(r) = self.p.life[v as usize].hint.checked_sub(1) {
            if pool.has(r) && avoid & (1 << r) == 0 && self.c.vacant(flt, r, self.pos, self.p) {
                self.c.release(flt, r);
                return r;
            }
        }
        let (r, ev) = self.c.pick(flt, pool.regs(), avoid, self.pos, self.p, self.m.local_spill_base);
        if let Some(e) = ev {
            self.frame_store(flt, e.off, e.reg);
        }
        r
    }

    /// Operands read for the last time leave the cache: the result may take their register
    /// (read before it is written).
    fn release_dying(&mut self, flt: bool, avoid: u32) -> u32 {
        let mut m = avoid;
        let mut out = avoid;
        while m != 0 {
            let r = m.trailing_zeros() as u8;
            m &= m - 1;
            let o = self.c.owner(flt, r);
            if o != FREE && self.c.dead_before(o, self.pos + 1, self.p) {
                self.c.release(flt, r);
                out &= !(1 << r);
            }
        }
        out
    }

    /// The dirty cached values that are still needed to their frame words (they stay cached,
    /// clean).
    pub(super) fn flush_dirty(&mut self) {
        if self.c.int_dirty | self.c.flt_dirty == 0 { return; }
        self.flush_buf.clear();
        self.c.take_dirty(self.pos, self.p, self.flush_buf);
        if PAIR_FLUSH {
            // neighbouring words together
            self.flush_buf.sort_unstable_by_key(|&(flt, _, off)| (flt, off));
        }
        for k in 0..self.flush_buf.len() {
            let (flt, r, off) = self.flush_buf[k];
            self.frame_store(flt, off, r);
        }
    }

    /// Delay stores past a branch when every successor inherits the registers.
    /// A join or a back edge still needs canonical frame words on every path.
    pub(super) fn flush_edges(&mut self, targets: &[u32]) {
        if self.c.int_dirty | self.c.flt_dirty != 0 &&
            targets.iter().any(|&t| !self.p.carries(self.bi, self.p.thread[t as usize] as usize)) {
            self.flush_dirty();
        }
    }

    /// The frame word that holds `v` when no register does.
    fn in_frame(&self, v: u32) -> Option<i32> {
        match (self.c.val_state[v as usize], self.home(v)) {
            (ValState::Evicted(off), _) | (ValState::Home, FastHome::Stack(off)) => Some(off),
            _ => None,
        }
    }

    /// Value `v` (integer) readable in a register: its pinned or cached register, rebuilt into
    /// `scratch`, or loaded into a cache register (added to `avoid`, as a cached one is).
    pub(super) fn use_i(&mut self, v: VReg, scratch: u8, avoid: &mut u32) -> u8 {
        self.use_in(false, v, scratch, avoid)
    }
    /// `use_i` for a float value.
    pub(super) fn use_f(&mut self, v: VReg, scratch: u8, avoid: &mut u32) -> u8 {
        self.use_in(true, v, scratch, avoid)
    }
    fn use_in(&mut self, flt: bool, v: VReg, scratch: u8, avoid: &mut u32) -> u8 {
        let v = self.p.root(v).0;
        let off = match (self.home(v), self.c.val_state[v as usize]) {
            (FastHome::PinnedInt(r), _) if !flt => return r,
            (FastHome::PinnedFlt(x), _) if flt => return x,
            (FastHome::PinnedInt(_) | FastHome::PinnedFlt(_), _) => unreachable!("fast_emit: v{v} is read as the other bank's"),
            (FastHome::Remat | FastHome::Dead, _) => {
                self.remat(flt, scratch, v);
                return scratch;
            }
            (_, ValState::InInt(r)) if !flt => {
                *avoid |= 1 << r;
                return r;
            }
            (_, ValState::InFlt(x)) if flt => {
                *avoid |= 1 << x;
                return x;
            }
            (_, ValState::Evicted(off)) | (FastHome::Stack(off), ValState::Home) => off,
            // (not defined on this path: any value)
            (_, ValState::Home) => {
                self.zero(flt, scratch);
                return scratch;
            }
            (_, ValState::InInt(_) | ValState::InFlt(_) | ValState::Sunk) => unreachable!("fast_emit: v{v} is not cached in its bank"),
        };
        let r = self.alloc(flt, *avoid, v);
        self.frame_load(flt, r, off);
        self.c.claim(flt, r, v, false);
        *avoid |= 1 << r;
        r
    }

    /// The register a result is computed into (`avoid`: the operands' registers of its bank).
    fn def(&mut self, flt: bool, d: u32, avoid: u32) -> u8 {
        self.def_beside(flt, d, avoid, 0)
    }

    /// `def` while the registers `held` are still to be read after the result is written.
    pub(super) fn def_beside(&mut self, flt: bool, d: u32, avoid: u32, held: u32) -> u8 {
        match self.home(d) {
            FastHome::PinnedInt(r) | FastHome::PinnedFlt(r) => r,
            FastHome::Local | FastHome::Stack(_) => {
                if let Some(r) = self.p.sink(&self.f.ops, d, self.bi, self.f.blocks.at(self.bi), self.pos) {
                    return r;
                }
                if let Some(r) = self.c.reg_of(d) {
                    return r;
                }
                let avoid = self.release_dying(flt, avoid & !held) | held;
                self.alloc(flt, avoid, d)
            }
            _ => if flt { F0 } else { I0 },
        }
    }

    /// The result is in `r` (def's register): the cache owns it, or its reader has it already.
    pub(super) fn fin(&mut self, flt: bool, d: u32, r: u8) {
        if matches!(self.home(d), FastHome::Local | FastHome::Stack(_)) {
            if self.pool(flt).has(r) { self.c.claim(flt, r, d, true) } else { self.c.set(d, ValState::Sunk) }
        }
    }

    pub(super) fn def_i(&mut self, d: VReg, avoid: u32) -> u8 {
        self.def(false, d.0, avoid)
    }
    pub(super) fn fin_i(&mut self, d: VReg, r: u8) {
        self.fin(false, d.0, r)
    }
    pub(super) fn def_f(&mut self, d: VReg, avoid: u32) -> u8 {
        self.def(true, d.0, avoid)
    }
    pub(super) fn fin_f(&mut self, d: VReg, x: u8) {
        self.fin(true, d.0, x)
    }

    /// A value that a register `reg` of its bank holds now (a call's result) is `v`'s: moved to
    /// its pinned register, or the cache takes the register.
    fn def_from(&mut self, v: VReg, flt: bool, reg: u8) {
        match self.home(v.0) {
            FastHome::PinnedInt(r) => self.mov(false, r, reg),
            FastHome::PinnedFlt(x) => self.mov(true, x, reg),
            FastHome::Local | FastHome::Stack(_) => self.c.claim(flt, reg, v.0, true),
            FastHome::Remat | FastHome::Dead => {}
        }
    }

    /// Rebuilds a pure value into register `r` of its bank.
    pub(super) fn remat(&mut self, flt: bool, r: u8, v: u32) {
        let from = self.p.v_remat[v as usize];
        if flt {
            return match from {
                FastRemat::FConst(bits, f64_) => self.fconst_into(r, bits, f64_),
                _ => self.zero(true, r),
            };
        }
        if let Some(off) = self.p.frame_addr(v) {
            return self.frame_lea(r, off);
        }
        match from {
            FastRemat::Const(k) => self.imm(r, k),
            FastRemat::FConst(bits, _) => self.imm(r, bits as i64),
            FastRemat::Sym(s) => self.load_reloc(r, Reloc::Sym(s)),
            FastRemat::Thunk(id) => self.load_reloc(r, Reloc::Thunk(id)),
            FastRemat::No => self.zero(false, r),
        }
    }

    /// Where a value is for a parallel move (its pinned / cached register, its frame word, or
    /// rebuilt: `K`).
    pub(super) fn mloc(&self, v: VReg) -> MLoc {
        let v = self.p.root(v).0;
        match (self.home(v), self.c.val_state[v as usize]) {
            (FastHome::PinnedInt(r), _) => MLoc::R(r),
            (FastHome::PinnedFlt(x), _) => MLoc::F(x),
            (FastHome::Remat | FastHome::Dead, _) => MLoc::K(v),
            (_, ValState::InInt(r)) => MLoc::R(r),
            (_, ValState::InFlt(x)) => MLoc::F(x),
            (_, ValState::Evicted(off)) | (FastHome::Stack(off), ValState::Home) => MLoc::M(off),
            (_, ValState::Sunk) => unreachable!("fast_emit: v{v} has one reader, a move"),
            (_, ValState::Home) => MLoc::K(v),
        }
    }

    /// A sequentialised parallel move into registers (a call's arguments, a return's results;
    /// cycles go through I0 / F0); memory is the plan's frame offsets.
    pub(super) fn moves(&mut self, mv: &[(MLoc, MLoc)]) {
        for &(d, s) in crate::fast_emit::ordered_moves(mv, I0, F0).iter() {
            if d == s { continue; }
            match (d, s) {
                (MLoc::R(d), MLoc::R(s)) => self.mov(false, d, s),
                (MLoc::F(d), MLoc::F(s)) => self.mov(true, d, s),
                (MLoc::R(d), MLoc::M(o)) => self.frame_load(false, d, o),
                (MLoc::F(d), MLoc::M(o)) => self.frame_load(true, d, o),
                (MLoc::R(d), MLoc::K(v)) => match self.p.konst(VReg(v)) {
                    // (no flags wait here)
                    Some(k) => self.imm_flags(d, k),
                    None => self.remat(false, d, v),
                },
                (MLoc::F(d), MLoc::K(v)) => self.remat(true, d, v),
                (d, s) => self.mov_across(d, s),
            }
        }
    }

    // ---- the function

    /// Parameters into their homes: pinned registers now; the others stay where they arrive
    /// (block 0's cache takes a register, an overflow argument's word is its home).
    fn params_prologue(&mut self) {
        let f = self.f;
        let (mut ni, mut nf, mut k) = (0usize, 0u8, 0i32);
        for p in &f.params {
            let flt = self.is_flt(p.vreg.0);
            let src = if !flt && ni < CFG.arg_int.len() {
                ni += 1;
                Some(CFG.arg_int[ni - 1])
            } else if flt && nf < CFG.flt_arg_regs {
                nf += 1;
                Some(nf - 1)
            } else {
                None
            };
            let h = self.home(p.vreg.0);
            match src {
                // A pinned register is no other parameter's incoming one.
                Some(r) => match h {
                    FastHome::PinnedInt(d) | FastHome::PinnedFlt(d) => self.mov(flt, d, r),
                    FastHome::Stack(o) if !self.m.entry_once => self.frame_store(flt, o, r),
                    FastHome::Stack(_) | FastHome::Local => self.seeds.push((p.vreg.0, flt, r as i32, true)),
                    FastHome::Remat | FastHome::Dead => {}
                },
                None => {
                    // above the frame record: the plan's offset frame + off
                    let off = 16 + 8 * k;
                    k += 1;
                    match h {
                        FastHome::PinnedInt(d) | FastHome::PinnedFlt(d) => self.arg_load(flt, d, off),
                        // already its frame word
                        FastHome::Local => self.seeds.push((p.vreg.0, flt, self.m.frame_bytes + off, false)),
                        FastHome::Stack(_) | FastHome::Remat | FastHome::Dead => {}
                    }
                }
            }
        }
    }

    pub(super) fn gen(&mut self) {
        self.block_pos.clear();
        // (one more: a shared epilogue after the blocks)
        self.block_pos.resize(self.f.blocks.len() + 1, 0);
        self.prologue();
        if let Some(d) = self.m.dom_slot {
            // the thread's domain base (slot 0 of its thread-local block), once
            self.domain_base(d);
        }
        self.params_prologue();
        self.blocks();
        self.fix_branches();
        self.tls_cold_stubs();
        self.text_len = self.a.pos();
        self.tables();
    }

    fn blocks(&mut self) {
        let f = self.f;
        let nb = f.blocks.len();
        self.next_block.clear();
        self.next_block.resize(nb, u32::MAX);
        if nb > 1 {
            let mut next = u32::MAX;
            for bi in (0..nb).rev() {
                self.next_block[bi] = next;
                if self.p.reach[bi] {
                    next = bi as u32;
                }
            }
        }
        for bi in 0..nb {
            self.block_pos[bi] = self.a.pos();
            if !self.p.reach[bi] {
                continue;
            }
            self.bi = bi;
            self.c.begin_block(bi, self.p);
            if bi == 0 {
                for k in 0..self.seeds.len() {
                    let (v, flt, at, reg) = self.seeds[k];
                    if reg {
                        self.c.claim(flt, at as u8, v, true);
                    } else {
                        self.c.local_spill[v as usize] = at;
                        self.c.set(v, ValState::Evicted(at));
                    }
                }
            }
            let b = f.blocks.at(bi);
            let start = self.p.block_start[bi];
            // the compare the branch makes, emitted with it (cmp + conditional branch)
            let fused = self.p.fused_branch(b);
            let (insts, term) = self.p.code(f, bi);
            let n = fused.map_or(insts.len(), |x| x.2);
            for (ii, i) in insts.iter().enumerate() {
                self.note(b.pos().at(ii), ii as u32);
                self.pos = start + ii as u32;
                if ii < n && self.pos > self.skip {
                    self.inst(i);
                }
            }
            self.note(b.term_pos(), u32::MAX);
            // a fused compare reads its operands at its own position: they are live there (a
            // cache allocation for one never takes the other's register)
            self.pos = start + n as u32;
            if self.p.tail_at(bi).is_none() {
                self.term(fused.map(|x| (x.0, x.1)));
            }
            if bi + 1 < nb {
                self.c.end_block(bi, term.succs(&self.f.ops), self.pos, self.p);
            }
        }
    }

    /// Instruction `ii` of the block (u32::MAX: its terminator), at source position `src`,
    /// starts here.
    fn note(&mut self, src: u64, ii: u32) {
        let at = (self.a.pos() * UNIT) as u32;
        note_pos(&mut self.pc_map, at, src);
        if self.rir_map_on {
            self.rir_map.push((at, self.bi as u32, ii));
        }
    }

    /// After the code: the float constants and the relocated addresses (8 bytes each,
    /// deduplicated), then the unwind info for the runtime's frame walk
    /// (`rir::unwind_info_words`).
    fn tables(&mut self) {
        if !self.fpool.is_empty() {
            self.align(8);
        }
        // Compact distinct literals into the consumed prefix, replacing the fixup with the pool address.
        let mut placed = 0;
        for k in 0..self.fpool.len() {
            let (at, bits) = self.fpool[k];
            let addr = match self.fpool[..placed].iter().find(|p| p.1 == bits) {
                Some(p) => p.0,
                None => {
                    let addr = self.a.pos();
                    self.data(bits as u32);
                    self.data((bits >> 32) as u32);
                    self.fpool[placed] = (addr, bits);
                    placed += 1;
                    addr
                }
            };
            self.a.patch(at, addr);
        }
        // The installer removes the unwind data. A packed mask at the
        // end of the literal pool must still have a readable upper word.
        if placed != 0 && self.apool.is_empty() && self.wide_literal(self.fpool[placed - 1].1) {
            self.data(0);
            self.data(0);
        }
        if !self.apool.is_empty() {
            self.align(8);
        }
        let mut placed = 0;
        for k in 0..self.apool.len() {
            let (at, r) = self.apool[k];
            let addr = match self.apool[..placed].iter().find(|p| p.1 == r) {
                Some(p) => p.0,
                None => {
                    let addr = self.a.pos();
                    self.data(0);
                    self.data(0);
                    self.apool[placed] = (addr, r);
                    placed += 1;
                    self.relocs.push(RelocAt { at: (addr * UNIT) as u32, kind: RelocKind::Pool64, target: r });
                    addr
                }
            };
            self.a.patch(at, addr);
        }
        self.align(4);
        if self.fix.pads.is_empty() && self.p.used_callee_int.is_empty() && self.p.used_callee_flt.is_empty() {
            self.data(self.m.frame_bytes as u32);
            self.data(crate::rir::UNWIND_MAGIC << 24);
            return;
        }
        for (_, pad) in &mut self.fix.pads {
            *pad = (self.block_pos[*pad as usize] * UNIT) as u32;
        }
        let mut saved = [0; CFG.pinned_int.len() + CFG.pinned_flt.len()];
        let ints = self.p.used_callee_int.iter().map(|&r| r as u32);
        let floats = self.p.used_callee_flt.iter().map(|&r| 0x100 | r as u32);
        for (dst, r) in saved.iter_mut().zip(ints.chain(floats)) { *dst = r; }
        let n = self.p.used_callee_int.len() + self.p.used_callee_flt.len();
        for w in crate::rir::unwind_info_words(&saved[..n], &self.fix.pads, &[], self.m.frame_bytes as u32) {
            self.data(w);
        }
    }

    // ---- control flow

    /// Sets the flags for `cmp` and returns the condition that is true when it is (x86-64's float
    /// `==` / `!=`: of the ordered case, the parity flag has the other).
    pub(super) fn flags(&mut self, cmp: Cmp) -> u8 {
        let mut av = 0;
        match cmp {
            Cmp::R(c, sg, a, b) => {
                let ra = self.use_i(a, I0, &mut av);
                let rb = self.use_i(b, I1, &mut av);
                self.cmp(ra, rb);
                icc(c, sg)
            }
            Cmp::K(c, sg, a, k) => {
                let ra = self.use_i(a, I0, &mut av);
                self.cmp_imm(ra, k);
                icc(c, sg)
            }
            Cmp::F(c, w, a, b) => self.fcmp(c, w, a, b),
            Cmp::O(..) => unreachable!("no overflow compares before the backend's passes"),
        }
    }

    /// The block's terminator; `fused`: the compare its branch makes, and whether the arms
    /// are swapped.
    fn term(&mut self, fused: Option<(Cmp, bool)>) {
        let f = self.f;
        let bi = self.bi;
        match &f.blocks[bi].term {
            Term::Jump(t) => {
                self.flush_edges(&[*t]);
                self.jump_to(*t, bi);
            }
            Term::Branch(c, tt, ff) => {
                let (cmp, flip) = fused.unwrap_or((Cmp::K(Cond::Ne, false, *c, 0), false));
                let (tt, ff) = if flip { (*ff, *tt) } else { (*tt, *ff) };
                if !self.p.reach[tt as usize] && !self.p.reach[ff as usize] {
                    if let Some((select, join)) = self.p.float_select(f, cmp, tt, ff) {
                        self.inst(&select);
                        self.flush_edges(&[join]);
                        return self.jump_to(join, bi);
                    }
                }
                self.branch(cmp, tt, ff, bi);
            }
            Term::Switch(x, tab) => {
                let tab = f.ops.switch(*tab);
                if tab.targets.is_empty() {
                    self.flush_edges(&[tab.default]);
                    self.jump_to(tab.default, bi);
                } else {
                    self.switch(*x, tab);
                }
            }
            t @ any_ret!() => {
                let vals = f.ops.as_ret(t).unwrap();
                // at most two of each bank (prepare_fast)
                let mut mv = [(MLoc::K(0), MLoc::K(0)); 4];
                let (mut ni, mut nf) = (0usize, 0u8);
                for (k, v) in vals.iter().enumerate() {
                    let dst = if self.is_flt(v.0) {
                        nf += 1;
                        MLoc::F(nf - 1)
                    } else {
                        ni += 1;
                        MLoc::R(CFG.ret_int[ni - 1])
                    };
                    mv[k] = (dst, self.mloc(*v));
                }
                self.moves(&mv[..vals.len()]);
                self.epilogue();
            }
            Term::Unreachable => self.trap(),
            Term::Invoke(normal, unwind) => {
                // everything was home at the call (flush before it): the unwinder lands on the
                // pad itself
                self.fix.pads.push(((self.last_call_ret * UNIT) as u32, *unwind));
                self.flush_edges(&[*normal]);
                self.jump_to(*normal, bi);
            }
            Term::Resume => {
                self.call_far(Reloc::Resume);
                self.trap();
            }
            Term::BranchCmp(..) => unreachable!("rejected by the plan"),
        }
    }

    // ---- instructions

    /// The select right after the instruction at `pos` that only it makes the condition `c` of.
    pub(super) fn select_of(&self, c: VReg) -> Option<(VReg, VReg, VReg)> {
        let life = &self.p.life[c.0 as usize];
        if self.home(c.0) != FastHome::Local || (life.uses, life.defs) != (1, 1) {
            return None;
        }
        let start = self.p.block_start[self.bi];
        let b = self.f.blocks.at(self.bi);
        let to = (life.last_use - start) as usize;
        match *b.insts.get(to)? {
            Inst::Sel(d, k, x, y) if self.p.root(k) == c && !self.p.emits_nothing(&b.insts[to]) && b.insts[(self.pos - start) as usize + 1..to].iter().all(|i| self.p.emits_nothing(i)) => Some((d, x, y)),
            _ => None,
        }
    }

    /// `v` (a value or a cell) takes the value of `src`.
    pub(super) fn assign(&mut self, v: u32, src: VReg) {
        self.assign_beside(v, src, false)
    }

    /// `assign`; `again`: the same instruction reads `src` once more.
    fn assign_beside(&mut self, v: u32, src: VReg, again: bool) {
        let flt = self.is_flt(v);
        let home = self.home(v);
        let src = self.p.root(src);
        if self.c.val_state[src.0 as usize] == ValState::Sunk {
            // computed in v's register
            self.c.set(src.0, ValState::Home);
            return;
        }
        if matches!(self.home(src.0), FastHome::Remat | FastHome::Dead) {
            let r = self.def(flt, v, 0);
            self.remat(flt, r, src.0);
            self.fin(flt, v, r);
            return;
        }
        let dying = !again && self.c.dead_before(src.0, self.pos + 1, self.p);
        if let Some(off) = self.in_frame(src.0).filter(|_| !dying || !matches!(home, FastHome::Local | FastHome::Stack(_))) {
            // straight into its register
            let r = self.def(flt, v, 0);
            self.frame_load(flt, r, off);
            self.fin(flt, v, r);
            return;
        }
        let mut av = 0;
        let r = self.use_in(flt, src, if flt { F0 } else { I0 }, &mut av);
        let cached = self.pool(flt).has(r);
        match home {
            // a value read for the last time: its register is v's now
            FastHome::Local | FastHome::Stack(_) if cached && dying => {
                self.c.claim(flt, r, v, true);
                return;
            }
            // two values of one register: this one goes home now
            FastHome::Stack(off) => {
                if let Some(old) = self.c.reg_of(v) {
                    self.c.release(flt, old);
                }
                self.frame_store(flt, off, r);
                return;
            }
            _ => {}
        }
        let d = self.def_beside(flt, v, av, if again { av } else { 0 });
        self.mov(flt, d, r);
        self.fin(flt, v, d);
    }

    pub(super) fn load(&mut self, m: Mem, d: VReg, base: VReg, off: i32) {
        let Some(cell) = self.p.cell_of(base, off) else {
            return self.load_from(m, d, base, off, false);
        };
        // a promoted slot's field: its value, extended as the load extends
        let Mem::Int(n @ 1..=7, signed) = m else {
            return self.assign(d.0, VReg(cell));
        };
        let cell = self.p.root(VReg(cell)).0;
        if let Some(home) = self.in_frame(cell) {
            // straight from its frame word (little-endian: the low bytes)
            return self.load_word(m, d, home);
        }
        let mut av = 0;
        let src = self.use_i(VReg(cell), I0, &mut av);
        let rd = self.def_i(d, av);
        self.extend(rd, src, n * 8, signed);
        self.fin_i(d, rd);
    }

    pub(super) fn store(&mut self, m: Mem, base: VReg, off: i32, src: VReg) {
        if let Some(cell) = self.p.cell_of(base, off) {
            // (a narrow one is extended by the loads)
            self.assign(cell, src);
            return;
        }
        self.store_to(m, base, off, src);
    }

    /// A copy from or to a promoted slot: its fields' values move. False: both sides are memory.
    pub(super) fn copy_fields(&mut self, dst: VReg, src: VReg) -> bool {
        let (to, from) = (self.p.fields(dst), self.p.fields(src));
        let read = |g: &Self, c: Option<(VReg, Mem, i32)>| c.filter(|c| g.home(c.0.0) != FastHome::Dead);
        match (to, from) {
            (None, None) => return false,
            (Some(to), Some(from)) => {
                let to = to.map(|c| read(self, c));
                for k in 0..to.len() {
                    let (Some(d), Some(a)) = (to[k], from[k]) else { continue };
                    let again = (k + 1..to.len()).any(|j| to[j].is_some() && from[j].is_some_and(|b| self.p.root(b.0) == self.p.root(a.0)));
                    self.assign_beside(d.0.0, a.0, again);
                }
            }
            (Some(to), None) => {
                let to = to.map(|c| read(self, c));
                let mut live = to.into_iter().flatten().peekable();
                while let Some((d, m, off)) = live.next() {
                    self.load_from(m, d, src, off, live.peek().is_some());
                }
            }
            (None, Some(from)) => {
                for (a, m, off) in from.into_iter().flatten() {
                    self.store_to(m, dst, off, self.p.root(a));
                }
            }
        }
        true
    }

    /// A call (Relax ABI): the cache's dirty values home, the arguments into place (overflow
    /// ones at [sp + 8k] first, then one parallel move), the call; afterwards no caller-saved
    /// register holds anything, and the results' registers are their values'.
    pub(super) fn call(&mut self, c: Callee, args: &[VReg], rets: &[VReg]) {
        let tail = self.p.tail_at(self.bi) == Some((self.pos - self.p.block_start[self.bi]) as usize);
        if !tail {
            self.flush_dirty();
        }
        // the indirect target first: argument moves may overwrite its register
        if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c {
            self.call_target(self.mloc(v));
        }
        // the register arguments' moves (at most 8 + 8: no allocation)
        let mut mv = [(MLoc::K(0), MLoc::K(0)); 16];
        let (mut ni, mut nf, mut k) = (0usize, 0u8, 0i32);
        for a in args {
            let flt = self.is_flt(a.0);
            let src = self.mloc(*a);
            let n = ni + nf as usize;
            if !flt && ni < CFG.arg_int.len() {
                mv[n] = (MLoc::R(CFG.arg_int[ni]), src);
                ni += 1;
            } else if flt && nf < CFG.flt_arg_regs {
                mv[n] = (MLoc::F(nf), src);
                nf += 1;
            } else {
                self.arg_store(flt, 8 * k, src);
                k += 1;
            }
        }
        self.moves(&mv[..ni + nf as usize]);
        if tail {
            return self.tail_jump(c, nf);
        }
        self.call_to(c, nf);
        self.last_call_ret = self.a.pos();
        if !self.f.aux().dbg.is_empty() {
            self.vars.calls.push((2 * self.pos, (self.last_call_ret * UNIT) as u32));
        }
        if let Some(it) = crate::fast_emit::c_signature(&self.f.ops, c).and_then(|s| s.ret_narrow) {
            self.extend(CFG.ret_int[0], CFG.ret_int[0], it.bits, it.signed);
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
                self.def_from(*r, false, CFG.ret_int[ri]);
                ri += 1;
            }
        }
    }
}

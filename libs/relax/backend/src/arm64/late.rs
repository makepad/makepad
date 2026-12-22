//! Late frames (shrink wrapping, LLVM's ShrinkWrap): blocks that touch nothing in the frame run
//! before it exists, so a path that leaves early (`Vec::reserve` with room, an index in bounds, an
//! empty list) makes no frame record and saves no register.
//!
//! A *bare* block is reached from the entry without passing a block that needs the frame. The
//! frame is made on the first edge from a bare block into one that needs it, and is there from
//! then on. A small block reached both ways is emitted twice, bare and framed. A parameter whose
//! home is in the frame or in a callee-saved register waits in its argument register while bare (or
//! in another caller-saved one, when bare code writes that) and goes home when the frame is made.
//! A function with bare blocks only has no frame at all.
//!
//! Every call but a sibling call has the frame, so an unwind (which walks return addresses) finds
//! it, and so has every loop: a thread stopped in a bare block has its caller in lr only, which a
//! frame walk (the hang watchdog, a reload's look at what runs old code) does not name in its
//! place. Straight bare code is gone in a few instructions, as any function's first ones.
//! RELAX_OPT=-lateframe: only leaves without a loop go without a frame; -frameless: every function
//! has one from its start.

use super::*;

/// Instructions emitted twice at most, for blocks reached both bare and framed
const TWICE_MAX: usize = 24;
/// words of prologue copies at most, when more than one edge makes the frame
const ENTER_MAX: usize = 48;

/// Block states (`Late::state`), any of them together but none for a block no branch reaches
pub(super) const BARE: u8 = 1;
pub(super) const FRAMED: u8 = 2;
/// a bare block branches here: the frame is made in front of the framed block
pub(super) const ENTERED: u8 = 4;

/// A fixup's target branched to from a bare block
pub(super) const FROM_BARE: u32 = 1 << 31;

#[derive(Default)]
pub(super) struct Late {
    pub state: Vec<u8>,
    /// parameters that wait in a caller-saved register while bare: (parameter, home, register)
    pub params: Vec<(VReg, Loc, Loc)>,
}

fn callee_saved(l: Loc) -> bool {
    matches!(l, Loc::Reg(19..=28) | Loc::Flt(8..=15))
}

impl Gen<'_> {
    /// The late frame's plan, None when the function makes its frame at its start. Reads the
    /// allocation, the sibling calls and the resolved jump chains.
    pub(super) fn late_frame(&self, options: &relax_session::Options, reach: &[bool]) -> Option<Late> {
        if crate::stats::opt_off(options, "-frameless") || self.f.naked || self.f.cabi.is_some() || self.long {
            return None;
        }
        let (mut ni, mut nf) = (0, 0);
        let mut args = Vec::with_capacity(self.f.params.len());
        for p in &self.f.params {
            let arg = match self.cls(*p) {
                Cls::I if ni < INT_ARGS => {
                    ni += 1;
                    Loc::Reg(ni as u8 - 1)
                }
                Cls::F32 | Cls::F64 if nf < FLT_ARGS => {
                    nf += 1;
                    Loc::Flt(nf as u8 - 1)
                }
                _ => return None,
            };
            args.push((*p, self.al.loc[p.0 as usize], arg));
        }
        let framed_home = |l: Loc| callee_saved(l) || matches!(l, Loc::Stack(_));
        let mut stay: Vec<(VReg, Loc, Loc)> = args.iter().copied().filter(|a| framed_home(a.1)).collect();
        if self.needs_frame(0, &stay) {
            return None;
        }
        let mut forced = vec![false; self.f.blocks.len()];
        if regalloc::has_dfs_back_edge(self.f, reach) {
            for (f, d) in forced.iter_mut().zip(regalloc::loop_depths(self.f, reach)) {
                *f = d > 0;
            }
        }
        loop {
            let need = |b: usize| forced[b] || self.needs_frame(b, &stay);
            if need(0) {
                return None;
            }
            let mut state = vec![0u8; self.f.blocks.len()];
            state[0] = BARE;
            let (mut bare, mut framed) = (vec![0usize], Vec::new());
            let mut leaves = false;
            while let Some(b) = bare.pop() {
                leaves |= self.leaves(b);
                self.late_succs(b, |t| {
                    if state[t] & (BARE | ENTERED) == 0 {
                        if need(t) {
                            state[t] |= FRAMED | ENTERED;
                            framed.push(t);
                        } else {
                            state[t] |= BARE;
                            bare.push(t);
                        }
                    }
                });
            }
            if !leaves {
                return None;
            }
            while let Some(b) = framed.pop() {
                self.late_succs(b, |t| {
                    if state[t] & FRAMED == 0 {
                        state[t] |= FRAMED;
                        framed.push(t);
                    }
                });
            }
            if crate::stats::opt_off(options, "-lateframe") {
                let leaf = state.iter().all(|s| s & FRAMED == 0) && self.tail.iter().all(|t| t.is_none());
                return (leaf && self.frame == 0).then_some(Late { state, params: Vec::new() });
            }
            let twice = |s: u8| s & (BARE | FRAMED) == BARE | FRAMED;
            if state.iter().zip(&self.f.blocks).filter(|(s, _)| twice(**s)).map(|(_, b)| b.insts.len() + 1).sum::<usize>() > TWICE_MAX {
                for (f, s) in forced.iter_mut().zip(&state) {
                    *f |= twice(*s);
                }
                continue;
            }
            let entered = state.iter().filter(|s| **s & ENTERED != 0).count();
            if entered > 1 && entered * (3 + self.saved as usize / 16 + stay.len()) > ENTER_MAX {
                return None;
            }
            // the registers bare code writes: a parameter that waits in one of them waits in
            // another one instead
            let mut taken: Vec<Loc> = args.iter().filter(|a| !stay.contains(a)).map(|a| a.1).collect();
            taken.extend(self.dom_reg.map(Loc::Reg));
            for (b, _) in self.f.blocks.iter().zip(&state).filter(|(_, s)| **s & BARE != 0) {
                for i in &b.insts {
                    regalloc::for_defs(i, |d| {
                        if !stay.iter().any(|s| s.0 == d) {
                            taken.push(self.al.loc[d.0 as usize]);
                        }
                    });
                }
            }
            for k in 0..stay.len() {
                if !taken.contains(&stay[k].2) {
                    continue;
                }
                let free = |l: &Loc| !taken.contains(l) && !stay.iter().any(|s| s.2 == *l);
                let other = if matches!(stay[k].2, Loc::Reg(_)) { (9..=13).chain(0..=7).map(Loc::Reg).find(free) } else { (16..=28).chain(0..=7).map(Loc::Flt).find(free) };
                stay[k].2 = other?;
            }
            return Some(Late { state, params: stay });
        }
    }

    /// Whether block b ends the function: a return or a sibling call.
    fn leaves(&self, b: usize) -> bool {
        self.sibling_call(b).is_some() || matches!(self.f.blocks[b].term, Term::Ret(_))
    }

    fn sibling_call(&self, b: usize) -> Option<usize> {
        self.tail.get(b).copied().flatten()
    }

    /// The blocks b's code branches to (jump chains resolved; a landing pad is entered as it is).
    fn late_succs(&self, b: usize, mut to: impl FnMut(usize)) {
        if self.sibling_call(b).is_some() {
            return;
        }
        let term = &self.f.blocks[b].term;
        if let Term::Invoke(normal, pad) = term {
            to(self.thru(*normal) as usize);
            to(*pad as usize);
            return;
        }
        for t in term.succs() {
            to(self.thru(t) as usize);
        }
    }

    /// Whether block b's code reads or writes the frame or a callee-saved register, or calls.
    fn needs_frame(&self, b: usize, stay: &[(VReg, Loc, Loc)]) -> bool {
        let blk = &self.f.blocks[b];
        let (start, end) = (self.al.block_start[b], self.al.block_end[b] - 1);
        // (a domain base in a caller-saved register is read without one)
        if self.dom_read.get(b) == Some(&true) && !self.dom_reg.is_some_and(|r| r < 19) || self.al.exit_stores.contains_key(&start) {
            return true;
        }
        let mut need = false;
        let call = self.sibling_call(b);
        for (ii, i) in blk.insts.iter().enumerate() {
            if self.win_start.contains_key(&self.al.inst_pos(b, ii)) {
                return true;
            }
            match i {
                Inst::Call(..) if call != Some(ii) => return true,
                Inst::TlsAddr(..) => return true,
                // recomputed at each use: no code here
                Inst::Iconst(d, _) | Inst::Fconst(d, _, _) | Inst::SlotAddr(d, _) | Inst::Addr(d, _) | Inst::FnAddr(d, _) | Inst::Mov(d, _) | Inst::IBinI(IOp::Add, _, d, _, _) if self.al.remat[d.0 as usize].is_some() => continue,
                Inst::SlotAddr(..) => return true,
                _ => {}
            }
            regalloc::for_uses(i, |v| need |= self.in_frame(v, stay));
            if call == Some(ii) {
                return need;
            }
            regalloc::for_defs(i, |v| need |= self.al.loc[v.0 as usize] != Loc::None && self.in_frame(v, stay));
            if need {
                return true;
            }
        }
        if matches!(blk.term, Term::Invoke(..) | Term::Resume) || self.win_start.contains_key(&end) || self.al.exit_stores.contains_key(&end) || self.al.entry_saves.contains_key(&end) {
            return true;
        }
        let mut uses = Vec::new();
        regalloc::term_uses(&blk.term, &mut uses);
        uses.into_iter().any(|v| self.in_frame(v, stay))
    }

    /// Whether v is held in the frame, in a callee-saved register or as an address in the frame.
    fn in_frame(&self, v: VReg, stay: &[(VReg, Loc, Loc)]) -> bool {
        match self.al.loc[v.0 as usize] {
            Loc::None => self.win.get(&v.0).is_some() || match self.al.remat[v.0 as usize] {
                Remat::Slot(_) => true,
                Remat::Offset(base, _) => self.in_frame(base, stay),
                _ => false,
            },
            l => (callee_saved(l) || matches!(l, Loc::Stack(_))) && !stay.iter().any(|s| s.0 == v),
        }
    }

    /// The code emitted from here on is bare or has the frame: where its waiting parameters are.
    pub(super) fn set_framed(&mut self, framed: bool) {
        if self.framed == framed {
            return;
        }
        self.framed = framed;
        for &(p, home, reg) in &self.late.params {
            self.al.loc[p.0 as usize] = if framed { home } else { reg };
        }
    }

    /// Makes the frame on the way in from a bare block: the prologue, then the parameters home.
    pub(super) fn enter_late(&mut self) {
        self.set_framed(true);
        self.make_frame();
        let mv: Vec<(MLoc, MLoc)> = self.late.params.iter().map(|&(p, _, reg)| (self.mloc(p), match reg {
            Loc::Reg(r) => MLoc::R(r),
            Loc::Flt(x) => MLoc::F(x),
            _ => unreachable!("a parameter waits in a register"),
        })).collect();
        self.moves(&mv);
    }

    /// The blocks to emit in layout order, each with its state (one of BARE, FRAMED, and FRAMED |
    /// ENTERED when the frame is made in front of it), and the framed blocks whose way in from a
    /// bare block is a stub after the body: a framed block falls through into them.
    pub(super) fn late_order(&self) -> (Vec<(u32, u8)>, Vec<u32>) {
        let mut order: Vec<(u32, u8)> = Vec::with_capacity(self.late.state.len());
        let mut stubs = Vec::new();
        for (b, &s) in self.late.state.iter().enumerate() {
            if s & BARE != 0 {
                order.push((b as u32, BARE));
            }
            if s & FRAMED != 0 {
                let mut into = false;
                if let (true, Some(&(p, ps))) = (s & ENTERED != 0, order.last()) {
                    if ps & FRAMED != 0 {
                        self.late_succs(p as usize, |t| into |= t == b);
                    }
                }
                if into {
                    stubs.push(b as u32);
                }
                order.push((b as u32, if into { FRAMED } else { s & (FRAMED | ENTERED) }));
            }
        }
        (order, stubs)
    }
}

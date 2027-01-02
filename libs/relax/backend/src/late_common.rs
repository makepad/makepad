//! The part of late frames (shrink wrapping, LLVM's ShrinkWrap) both CPUs share: `x64/late.rs` and
//! `arm64/late.rs` each include this file as a module and define what it takes from `super` (the
//! argument registers, `ENTER_MAX`, `callee_saved`, `clobbers`, `stand_in` and the short `Gen`
//! methods). Blocks that touch nothing in the frame run before it exists, so a path that leaves
//! early (`Vec::reserve` with room, an index in bounds, an empty list) makes no frame record and
//! saves no register.
//!
//! A *bare* block is reached from the entry without passing a block that needs the frame, and
//! some way on from it leaves the function without one. The frame is made on the first edge from a
//! bare block into another one, and is there from then on. A small block reached both ways is
//! emitted twice, bare and framed. A callee-saved register is not saved while bare: a caller-saved
//! one that bare code leaves alone stands in for it, for every value it holds (a parameter's
//! argument register, when it can), and a parameter whose home is a frame slot waits in a register
//! too. They go home when the frame is made. A function with bare blocks only has no frame at all.
//!
//! Every call but a sibling call has the frame, so an unwind (which walks return addresses) finds
//! it, and so has every loop: a thread stopped in a bare block has its caller only at rsp or in
//! lr, which a frame walk (the hang watchdog, a reload's look at what runs old code) does not name
//! in its place. RELAX_OPT=-lateframe: only leaves without a loop go without a frame; -frameless:
//! every function has one from its start.

use super::*;

/// Instructions emitted twice at most, for blocks reached both bare and framed
const TWICE_MAX: usize = 24;

/// Block states (`Late::state`), any of them together but none for a block no branch reaches
pub(in super::super) const BARE: u8 = 1;
pub(in super::super) const FRAMED: u8 = 2;
/// a bare block branches here: the frame is made in front of the framed block
pub(in super::super) const ENTERED: u8 = 4;

#[derive(Clone, Default)]
pub(in super::super) struct Late {
    /// per block; empty: the frame is made at the start
    pub state: Vec<u8>,
    /// values not in their homes while bare: (value, home, register)
    away: Vec<(VReg, Loc, Loc)>,
    /// what makes the frame's moves: a value of each home framed code reads, and its register
    pub(super) home: Vec<(VReg, Loc)>,
}

impl Gen<'_> {
    /// The late frame's plan, None when the function makes its frame at its start. Reads the
    /// allocation, the sibling calls and the resolved jump chains.
    pub(in super::super) fn late_frame(&self, options: &relax_session::Options, reach: &[bool]) -> Option<Late> {
        if crate::stats::opt_off(options, "-frameless") || self.f.naked() || self.f.aux().cabi.is_some() || self.frame_first() {
            return None;
        }
        let (mut ni, mut nf) = (0, 0);
        let mut args = Vec::with_capacity(self.f.params.len());
        for p in &self.f.params {
            let arg = match self.f.cls(p.vreg) {
                Cls::I if ni < ARG_REGS.len() => {
                    ni += 1;
                    Loc::Reg(ARG_REGS[ni - 1])
                }
                Cls::F32 | Cls::F64 if nf < 8 => {
                    nf += 1;
                    Loc::Flt(nf as u8 - 1)
                }
                _ => return None,
            };
            args.push((*p, self.al.loc[p.vreg.0 as usize], arg));
        }
        let nb = self.f.blocks.len();
        let mut forced = self.in_loops(reach);
        for b in 0..nb {
            forced[b] |= !reach[b] || self.needs_frame(b);
            if forced[0] {
                return None;
            }
        }
        loop {
            let (state, idle) = self.late_states(&forced)?;
            // the frame at once where every way on makes it
            if idle.contains(&true) {
                for (f, i) in forced.iter_mut().zip(&idle) {
                    *f |= i;
                }
                if forced[0] {
                    return None;
                }
                continue;
            }
            if crate::stats::opt_off(options, "-lateframe") {
                let leaf = state.iter().all(|s| s & FRAMED == 0) && self.tail.iter().all(|t| t.is_none());
                return (leaf && self.no_frame()).then_some(Late { state, away: Vec::new(), home: Vec::new() });
            }
            let twice = |s: u8| s & (BARE | FRAMED) == BARE | FRAMED;
            if state.iter().zip(&self.f.blocks).filter(|(s, _)| twice(**s)).map(|(_, b)| b.insts.len() + 1).sum::<usize>() > TWICE_MAX {
                for (f, s) in forced.iter_mut().zip(&state) {
                    *f |= twice(*s);
                }
                continue;
            }
            // what bare code writes and reads where it is
            let mut taken: Vec<Loc> = self.dom_reg.map(Loc::Reg).into_iter().collect();
            let mut homes: Vec<Loc> = Vec::new();
            let mut note = |l: Loc| {
                let to = if callee_saved(l) { &mut homes } else { &mut taken };
                if l != Loc::None && !to.contains(&l) {
                    to.push(l);
                }
            };
            for a in &args {
                if !matches!(a.1, Loc::Stack(_)) {
                    note(a.1);
                }
            }
            for (b, _) in self.f.blocks.iter().zip(&state).filter(|(_, s)| **s & BARE != 0) {
                for i in b.insts {
                    let clobbers = clobbers(options, self.f, i);
                    (0..32u8).filter(|r| clobbers >> r & 1 != 0).for_each(|r| note(Loc::Reg(r)));
                    (0..32u8).filter(|x| clobbers >> (32 + x) & 1 != 0).for_each(|x| note(Loc::Flt(x)));
                    regalloc::for_defs(&self.f.ops, i, |d| note(self.al.loc[d.0 as usize]));
                }
            }
            // a parameter waits where it came in when it can
            let mut wait: Vec<(VReg, Loc, Loc)> = Vec::new();
            let (stay, go): (Vec<_>, Vec<_>) = args.iter().copied().filter(|a| callee_saved(a.1) || matches!(a.1, Loc::Stack(_))).partition(|a| !taken.contains(&a.2));
            taken.extend(stay.iter().map(|a| a.2));
            for (p, l, arg) in stay {
                homes.retain(|h| *h != l);
                wait.push((p.vreg, l, arg));
            }
            for (p, l, arg) in go {
                // (two parameters never share a home)
                let r = stand_in(&taken, matches!(arg, Loc::Reg(_)))?;
                taken.push(r);
                homes.retain(|h| *h != l);
                wait.push((p.vreg, l, r));
            }
            for l in homes {
                let r = stand_in(&taken, matches!(l, Loc::Reg(_)))?;
                taken.push(r);
                let v = self.al.loc.iter().position(|x| *x == l).expect("a value of a home in use");
                wait.push((VReg(v as u32), l, r));
            }
            // a home framed code never reads stays as it is (by register: a copy between two values of
            // one is no code, and may be in a block that jumps skip)
            let mut read: Vec<Loc> = Vec::new();
            let mut uses = Vec::new();
            let mut note = |v: VReg| {
                let l = self.al.loc[v.0 as usize];
                if l != Loc::None && !read.contains(&l) {
                    read.push(l);
                }
            };
            for (b, _) in self.f.blocks.iter().zip(&state).filter(|(_, s)| **s & FRAMED != 0) {
                b.insts.iter().for_each(|i| regalloc::for_uses(&self.f.ops, i, |v| self.reads_of(v, &mut note)));
                regalloc::term_uses(&self.f.ops, &b.term, &mut uses);
                uses.iter().for_each(|v| self.reads_of(*v, &mut note));
            }
            let home: Vec<(VReg, Loc)> = wait.iter().filter(|w| matches!(w.1, Loc::Stack(_)) || read.contains(&w.1)).map(|w| (w.0, w.2)).collect();
            let entered = state.iter().filter(|s| **s & ENTERED != 0).count();
            if entered > 1 && entered * (3 + self.save_steps() + home.len()) > ENTER_MAX {
                return None;
            }
            // every value of a register goes where its stand-in is
            let mut away = wait.clone();
            for &(first, l, r) in &wait {
                if callee_saved(l) {
                    away.extend(self.al.loc.iter().enumerate().filter(|(v, x)| **x == l && *v != first.0 as usize).map(|(v, _)| (VReg(v as u32), l, r)));
                }
            }
            return Some(Late { state, away, home });
        }
    }

    /// v and the values it is recomputed from where it is read.
    fn reads_of(&self, v: VReg, to: &mut impl FnMut(VReg)) {
        to(v);
        if let (Loc::None, Remat::Offset(base, _)) = (self.al.loc[v.0 as usize], self.al.remat[v.0 as usize]) {
            self.reads_of(base, to);
        }
    }

    /// Each block's state when the `forced` ones need the frame, and the bare ones from which no
    /// way leaves bare. None: the function never leaves bare.
    fn late_states(&self, forced: &[bool]) -> Option<(Vec<u8>, Vec<bool>)> {
        let nb = self.f.blocks.len();
        let mut state = vec![0u8; nb];
        state[0] = BARE;
        let (mut bare, mut framed) = (vec![0usize], Vec::new());
        let mut from: Vec<(usize, usize)> = Vec::new();
        let mut leaving = Vec::new();
        while let Some(b) = bare.pop() {
            if self.sibling_call(b).is_some() || matches!(self.f.blocks[b].term, any_ret!()) {
                leaving.push(b);
            }
            self.late_succs(b, |t| {
                if forced[t] {
                    if state[t] & ENTERED == 0 {
                        state[t] = FRAMED | ENTERED;
                        framed.push(t);
                    }
                    return;
                }
                from.push((t, b));
                if state[t] & BARE == 0 {
                    state[t] = BARE;
                    bare.push(t);
                }
            });
        }
        if leaving.is_empty() {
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
        let mut idle: Vec<bool> = state.iter().map(|s| s & BARE != 0).collect();
        from.sort_unstable();
        for &b in &leaving {
            idle[b] = false;
        }
        while let Some(t) = leaving.pop() {
            let k = from.partition_point(|e| e.0 < t);
            for &(_, b) in from[k..].iter().take_while(|e| e.0 == t) {
                if std::mem::take(&mut idle[b]) {
                    leaving.push(b);
                }
            }
        }
        Some((state, idle))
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
        for t in term.succs(&self.f.ops) {
            to(self.thru(t) as usize);
        }
    }

    /// Whether block b's code reads or writes the frame, or calls.
    fn needs_frame(&self, b: usize) -> bool {
        let blk = self.f.blocks.at(b);
        let (start, end) = (self.al.block_start[b], self.al.block_end[b] - 1);
        // (a domain base in a caller-saved register is read without one)
        if self.dom_read.get(b) == Some(&true) && !self.dom_reg.is_some_and(|r| !callee_saved(Loc::Reg(r))) || self.al.exit_stores.contains_key(&start) {
            return true;
        }
        let mut need = false;
        let call = self.sibling_call(b);
        for (ii, i) in blk.insts.iter().enumerate() {
            if self.win_start.contains_key(&self.al.inst_pos(b, ii)) {
                return true;
            }
            match i {
                any_call!() if call != Some(ii) => return true,
                Inst::TlsAddr(..) => return true,
                // recomputed at each use: no code here
                Inst::Iconst(d, _) | Inst::Fconst(d, _, _) | Inst::SlotAddr(d, _) | Inst::Addr(d, _) | Inst::FnAddr(d, _) | Inst::Mov(d, _) | Inst::IBinI(IOp::Add, _, d, _, _) if self.rebuilt(*d) => continue,
                Inst::SlotAddr(..) => return true,
                _ => {}
            }
            regalloc::for_uses(&self.f.ops, i, |v| need |= self.in_frame(v, b));
            if call == Some(ii) {
                return need;
            }
            regalloc::for_defs(&self.f.ops, i, |v| need |= self.al.loc[v.0 as usize] != Loc::None && self.in_frame(v, b));
            if need {
                return true;
            }
        }
        if matches!(blk.term, Term::Invoke(..) | Term::Resume) || self.win_start.contains_key(&end) || self.al.exit_stores.contains_key(&end) || self.al.entry_saves.contains_key(&end) {
            return true;
        }
        let mut uses = Vec::new();
        regalloc::term_uses(&self.f.ops, &blk.term, &mut uses);
        uses.into_iter().any(|v| self.in_frame(v, b))
    }

    /// Whether block b finds v in the frame, in a window's register (loaded from there) or as an
    /// address in the frame. A parameter's slot is not one: it waits in a register.
    fn in_frame(&self, v: VReg, b: usize) -> bool {
        if self.win.get(&v.0).is_some_and(|ws| ws.iter().any(|w| w.0 <= self.al.block_end[b] && w.1 >= self.al.block_start[b])) {
            return true;
        }
        match self.al.loc[v.0 as usize] {
            Loc::None => match self.al.remat[v.0 as usize] {
                Remat::Slot(_) => true,
                Remat::Offset(base, _) => self.in_frame(base, b),
                _ => false,
            },
            Loc::Stack(_) => !self.f.is_param(v),
            _ => false,
        }
    }

    /// The code emitted from here on is bare or has the frame: where the values are.
    pub(in super::super) fn set_framed(&mut self, framed: bool) {
        if self.framed == framed {
            return;
        }
        self.framed = framed;
        for &(v, home, reg) in &self.late.away {
            self.al.loc[v.0 as usize] = if framed { home } else { reg };
        }
    }

    /// The blocks to emit in layout order, each with its state (one of BARE, FRAMED, and FRAMED |
    /// ENTERED when the frame is made in front of it), and the framed blocks whose way in from a
    /// bare block is a stub after the body: a framed block falls through into them.
    pub(in super::super) fn late_order(&self) -> (Vec<(u32, u8)>, Vec<u32>) {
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

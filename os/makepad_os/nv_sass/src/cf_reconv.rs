//! Structured SIMT reconvergence: the MIR tree becomes basic blocks in layout order, every
//! `If` and `Loop` a region opened by `BSSY B<depth>` and closed by `BSYNC B<depth>` at the
//! start of its merge (or exit) block.
//!
//! No branch ever leaves a region except to that region's own merge: a `Break`, `Continue` or
//! `Return` nested in an `If` sets a flag register and jumps to the `If`'s merge; after the
//! `BSYNC` the parent region tests the flag and jumps on to its own merge, up to the loop
//! (whose exit block holds its `BSYNC`) or the top level (where a `Return` is an `EXIT`).
//! So every warp that entered a `BSSY` passes its `BSYNC` before it leaves, ends or exits.

use crate::isa::*;
use crate::mir::*;

/// Convergence barriers B0..B15.
pub const MAX_CONV_DEPTH: usize = 16;

#[derive(Clone, Copy)]
enum Ctx {
    If { merge: u32 },
    Loop { exit: u32, cont: u32, flag: Option<VRef> },
}

struct Flat {
    blocks: Vec<Block<MInst>>,
    /// Block index of each label.
    labels: Vec<Option<usize>>,
    vsize: Vec<u8>,
    npred: u32,
    depth_used: usize,
    rflag: Option<VRef>,
}

/// Lays out `mir` as blocks.
pub fn flatten(mir: MirFunc) -> Result<FlatFunc<MInst>, String> {
    let mut fl = Flat { blocks: vec![Block::default()], labels: Vec::new(), vsize: mir.vsize, npred: mir.npred, depth_used: 0, rflag: None };
    // a return below the top level needs a flag the regions pass outwards
    let nested_return = mir.body.iter().any(|n| !matches!(n, MNode::Return) && n.may_return());
    if nested_return {
        let r = fl.vreg();
        fl.mov_imm(r, 0);
        fl.rflag = Some(r);
    }
    let mut ctx = Vec::new();
    fl.nodes(&mir.body, &mut ctx)?;
    fl.push(Inst::new(Opc::Exit));
    // labels to block indices
    let labels = fl.labels.clone();
    let resolve = |l: u32| labels.get(l as usize).copied().flatten().ok_or_else(|| format!("unplaced label {l}"));
    for b in &mut fl.blocks {
        for i in &mut b.insts {
            match &mut i.opc {
                Opc::Bra { target } | Opc::Bssy { target, .. } => *target = resolve(*target)? as u32,
                _ => {}
            }
        }
    }
    Ok(FlatFunc {
        blocks: fl.blocks,
        vsize: fl.vsize,
        npred: fl.npred,
        shared_bytes: mir.shared_bytes,
        uses_bar: mir.uses_bar,
        conv_barriers: if fl.depth_used == 0 { 0 } else { fl.depth_used as u8 },
    })
}

impl Flat {
    fn vreg(&mut self) -> VRef {
        self.vsize.push(1);
        VRef { v: (self.vsize.len() - 1) as u32, c: 0 }
    }
    fn pred(&mut self) -> VPred {
        self.npred += 1;
        self.npred - 1
    }
    fn push(&mut self, i: MInst) {
        self.blocks.last_mut().expect("block").insts.push(i);
    }
    fn new_block(&mut self) {
        self.blocks.push(Block::default());
    }
    fn label(&mut self) -> u32 {
        self.labels.push(None);
        (self.labels.len() - 1) as u32
    }
    /// Starts the block `l` names (the current one when it is still empty and unlabelled).
    fn place(&mut self, l: u32) {
        let cur = self.blocks.len() - 1;
        let empty_unlabelled = self.blocks[cur].insts.is_empty() && !self.labels.contains(&Some(cur));
        if !empty_unlabelled {
            self.new_block();
        }
        self.labels[l as usize] = Some(self.blocks.len() - 1);
    }
    fn mov_imm(&mut self, d: VRef, k: u32) {
        let mut i = Inst::new(Opc::Mov);
        i.d = Some(d);
        i.b = if k == 0 { Src::Zero } else { Src::Imm(k) };
        self.push(i);
    }
    /// `p = (r != k)` (or `==` with `eq`).
    fn test(&mut self, r: VRef, k: u32, eq: bool) -> VPred {
        let p = self.pred();
        let mut i = Inst::new(Opc::ISetp { cmp: if eq { ICmp::Eq } else { ICmp::Ne }, signed: false, logic: PredLogic::And });
        i.a = Some(r);
        i.b = if k == 0 { Src::Zero } else { Src::Imm(k) };
        i.pd = Some(p);
        self.push(i);
        p
    }
    /// A branch ends its block.
    fn bra(&mut self, target: u32, guard: Option<(VPred, bool)>) {
        let mut i = Inst::new(Opc::Bra { target });
        i.guard = guard;
        self.push(i);
        self.new_block();
    }
    fn depth(&mut self, ctx: &[Ctx]) -> Result<u8, String> {
        let d = ctx.len();
        if d >= MAX_CONV_DEPTH {
            return Err(format!("control flow nests {} regions deep; convergence barriers B0..B15 allow 16", d + 1));
        }
        self.depth_used = self.depth_used.max(d + 1);
        Ok(d as u8)
    }
    fn innermost_loop(ctx: &[Ctx]) -> Option<(u32, u32, Option<VRef>)> {
        ctx.iter().rev().find_map(|c| match *c {
            Ctx::Loop { exit, cont, flag } => Some((exit, cont, flag)),
            _ => None,
        })
    }

    fn nodes(&mut self, nodes: &[MNode], ctx: &mut Vec<Ctx>) -> Result<(), String> {
        for n in nodes {
            match n {
                MNode::Inst(i) => self.push(*i),
                MNode::If { then_, else_, .. } | MNode::IfCmp { then_, else_, .. } => {
                    let p = match n {
                        MNode::If { cond, .. } => self.test(*cond, 0, false),
                        MNode::IfCmp { a, b, cmp, signed, .. } => {
                            let pred = self.pred();
                            let mut i = Inst::new(Opc::ISetp { cmp: *cmp, signed: *signed, logic: PredLogic::And });
                            i.pd = Some(pred);
                            i.a = Some(*a);
                            i.b = *b;
                            self.push(i);
                            pred
                        }
                        _ => unreachable!(),
                    };
                    // `if c { break }` / `if c { continue }` straight in a loop body: one branch
                    if let (Some(Ctx::Loop { exit, cont, .. }), true, [only @ (MNode::Break | MNode::Continue)]) = (ctx.last().copied(), else_.is_empty(), then_.as_slice()) {
                        self.bra(if matches!(only, MNode::Break) { exit } else { cont }, Some((p, false)));
                        continue;
                    }
                    self.if_region(p, then_, else_, ctx)?;
                    if n.may_escape_loop() || n.may_return() {
                        self.after_escape(ctx, false)?;
                    }
                }
                MNode::Loop { body, cont } => {
                    self.loop_region(body, cont, ctx)?;
                    if n.may_return() {
                        self.after_escape(ctx, true)?;
                    }
                }
                MNode::Break | MNode::Continue => {
                    let brk = matches!(n, MNode::Break);
                    match ctx.last().copied() {
                        Some(Ctx::Loop { exit, cont, .. }) => self.bra(if brk { exit } else { cont }, None),
                        Some(Ctx::If { merge }) => {
                            let (_, _, flag) = Self::innermost_loop(ctx).ok_or("break/continue outside a loop")?;
                            let flag = flag.ok_or("internal: loop escape without a flag")?;
                            self.mov_imm(flag, if brk { 1 } else { 2 });
                            self.bra(merge, None);
                        }
                        None => return Err("break/continue outside a loop".into()),
                    }
                }
                MNode::Return => match ctx.last().copied() {
                    None => {
                        self.push(Inst::new(Opc::Exit));
                        self.new_block();
                    }
                    Some(c) => {
                        let rflag = self.rflag.ok_or("internal: nested return without a flag")?;
                        self.mov_imm(rflag, 1);
                        match c {
                            Ctx::Loop { exit, .. } => self.bra(exit, None),
                            Ctx::If { merge } => {
                                if let Some((_, _, flag)) = Self::innermost_loop(ctx) {
                                    let flag = flag.ok_or("internal: loop escape without a flag")?;
                                    self.mov_imm(flag, 1);
                                }
                                self.bra(merge, None);
                            }
                        }
                    }
                },
            }
        }
        Ok(())
    }

    /// After a region that may have left through a flag: pass the escape on.
    fn after_escape(&mut self, ctx: &[Ctx], from_loop: bool) -> Result<(), String> {
        match ctx.last().copied() {
            None => {
                let rflag = self.rflag.ok_or("internal: return flag")?;
                let p = self.test(rflag, 0, false);
                let mut exit = Inst::new(Opc::Exit);
                exit.guard = Some((p, false));
                self.push(exit);
                self.new_block();
            }
            Some(Ctx::Loop { exit, cont, flag }) => {
                if from_loop {
                    let rflag = self.rflag.ok_or("internal: return flag")?;
                    let p = self.test(rflag, 0, false);
                    self.bra(exit, Some((p, false)));
                } else {
                    let flag = flag.ok_or("internal: loop escape without a flag")?;
                    let p = self.test(flag, 1, true);
                    self.bra(exit, Some((p, false)));
                    let p = self.test(flag, 2, true);
                    self.bra(cont, Some((p, false)));
                }
            }
            Some(Ctx::If { merge }) => {
                let outer = Self::innermost_loop(ctx);
                let pending = match outer {
                    Some((_, _, flag)) => {
                        let flag = flag.ok_or("internal: loop escape without a flag")?;
                        if from_loop {
                            // a return out of a nested loop breaks the enclosing one too
                            let rflag = self.rflag.ok_or("internal: return flag")?;
                            let mut or = Inst::new(Opc::Lop3 { lut: 0xfc });
                            or.d = Some(flag);
                            or.a = Some(flag);
                            or.b = Src::Reg(rflag);
                            self.push(or);
                        }
                        flag
                    }
                    None => self.rflag.ok_or("internal: return flag")?,
                };
                let p = self.test(pending, 0, false);
                self.bra(merge, Some((p, false)));
            }
        }
        Ok(())
    }

    fn if_region(&mut self, p: VPred, then_: &[MNode], else_: &[MNode], ctx: &mut Vec<Ctx>) -> Result<(), String> {
        let d = self.depth(ctx)?;
        let merge = self.label();
        let else_l = if else_.is_empty() { merge } else { self.label() };
        let mut bssy = Inst::new(Opc::Bssy { bar: d, target: merge });
        bssy.guard = None;
        self.push(bssy);
        self.bra(else_l, Some((p, true)));
        ctx.push(Ctx::If { merge });
        self.nodes(then_, ctx)?;
        if !else_.is_empty() {
            self.bra(merge, None);
            self.place(else_l);
            self.nodes(else_, ctx)?;
        }
        ctx.pop();
        self.place(merge);
        self.push(Inst::new(Opc::Bsync { bar: d }));
        Ok(())
    }

    fn loop_region(&mut self, body: &[MNode], cont: &[MNode], ctx: &mut Vec<Ctx>) -> Result<(), String> {
        let d = self.depth(ctx)?;
        let exit = self.label();
        let head = self.label();
        let cont_l = self.label();
        let needs_flag = body.iter().chain(cont).any(|n| matches!(n, MNode::If { .. } | MNode::IfCmp { .. }) && (n.may_escape_loop() || n.may_return()));
        let flag = if needs_flag { Some(self.vreg()) } else { None };
        self.push(Inst::new(Opc::Bssy { bar: d, target: exit }));
        self.place(head);
        if let Some(f) = flag {
            self.mov_imm(f, 0);
        }
        ctx.push(Ctx::Loop { exit, cont: cont_l, flag });
        self.nodes(body, ctx)?;
        self.place(cont_l);
        self.nodes(cont, ctx)?;
        self.bra(head, None);
        ctx.pop();
        self.place(exit);
        self.push(Inst::new(Opc::Bsync { bar: d }));
        Ok(())
    }
}

/// Checks the reconvergence invariants of a block list: every `BSSY Bn` names a block that
/// starts with `BSYNC Bn`, every path from a `BSSY Bn` reaches that `BSYNC` before an `EXIT`
/// or another `BSSY Bn`, and at most 16 barriers are used.
pub fn verify_reconvergence<R: Copy, P: Copy>(blocks: &[Block<Inst<R, P>>]) -> Result<u8, String> {
    let mut max_bar = 0u8;
    for (bi, b) in blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            let Opc::Bssy { bar, target } = i.opc else { continue };
            if bar as usize >= MAX_CONV_DEPTH {
                return Err(format!("BSSY B{bar} past B15"));
            }
            max_bar = max_bar.max(bar + 1);
            let t = target as usize;
            match blocks.get(t).and_then(|tb| tb.insts.first()) {
                Some(first) if first.opc == (Opc::Bsync { bar }) => {}
                _ => return Err(format!("BSSY B{bar} in block {bi} targets block {t}, which does not start with BSYNC B{bar}")),
            }
            // walk every path from after the BSSY; it must reach block t (the BSYNC) without
            // an EXIT or a re-opened B<bar> on the way
            let mut seen = vec![false; blocks.len()];
            let mut work: Vec<(usize, usize)> = vec![(bi, ii + 1)];
            while let Some((cb, start)) = work.pop() {
                if cb == t && start == 0 {
                    continue;
                }
                if start == 0 {
                    if seen[cb] {
                        continue;
                    }
                    seen[cb] = true;
                }
                for inst in &blocks[cb].insts[start..] {
                    match inst.opc {
                        Opc::Exit => return Err(format!("a path from BSSY B{bar} (block {bi}) reaches EXIT in block {cb} before BSYNC B{bar}")),
                        Opc::Bssy { bar: b2, .. } if b2 == bar => return Err(format!("BSSY B{bar} re-opened in block {cb} before its BSYNC")),
                        _ => {}
                    }
                }
                for s in successors(blocks, cb) {
                    work.push((s, 0));
                }
                if blocks[cb].insts.is_empty() && cb + 1 >= blocks.len() {
                    return Err(format!("a path from BSSY B{bar} falls off the end"));
                }
            }
        }
    }
    Ok(max_bar)
}

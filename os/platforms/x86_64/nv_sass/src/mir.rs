//! The machine IR between the shader IR and the register allocator: SASS instructions over
//! virtual registers, first as a structured tree (`MNode`: straight-line instructions, `If`,
//! `Loop`, `Break`/`Continue`/`Return`), then, after `cf_reconv`, as a list of basic blocks in
//! layout order whose branches name blocks.
//!
//! A virtual register (`vreg`) is 1, 2 or 4 consecutive hardware registers (a 64-bit address
//! pair, a 128-bit vector), allocated as one aligned unit; a `VRef` names one 32-bit component.
//! Predicates (`VPred`) live inside one block: lowering makes them right before their use.

use crate::isa::*;

/// Component `c` of virtual register `v`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VRef {
    pub v: u32,
    pub c: u8,
}

impl VRef {
    /// Returns the start of a contiguous, naturally aligned operand in one virtual tuple.
    pub fn aligned_slice(words: &[VRef]) -> Option<VRef> {
        let first = *words.first()?;
        let n = words.len();
        if !matches!(n, 1 | 2 | 4) || usize::from(first.c) % n != 0 {
            return None;
        }
        words.iter().enumerate().all(|(i, r)| r.v == first.v && usize::from(r.c) == usize::from(first.c) + i).then_some(first)
    }
}

pub type VPred = u32;
pub type MInst = Inst<VRef, VPred>;

impl MInst {
    /// MIR owns GPRs. The driver can also reference a live uniform selector
    /// in a physical OMMA, but no MIR instruction defines that register.
    pub(crate) fn validate_operands(&self, sizes: &[u8]) -> Result<(), String> {
        if self.scales.is_some_and(|s| s.selector != ScaleSelector::Zero) {
            return Err("OMMA requires a defined uniform scale selector".into());
        }
        for (r, width) in self.reg_uses().into_iter().chain(self.reg_def()) {
            let size = sizes.get(r.v as usize).ok_or_else(|| format!("unknown v{}", r.v))?;
            if u16::from(r.c) + u16::from(width) > u16::from(*size) {
                return Err(format!("v{}.{} width {width} exceeds tuple vsize {size}", r.v, r.c));
            }
        }
        Ok(())
    }
}

/// The structured form the lowering builds.
#[derive(Clone, Debug)]
pub enum MNode {
    Inst(MInst),
    /// `cond` is a 0/1 register (nonzero = true).
    If { cond: VRef, then_: Vec<MNode>, else_: Vec<MNode> },
    IfCmp { a: VRef, b: Src<VRef>, cmp: ICmp, signed: bool, then_: Vec<MNode>, else_: Vec<MNode> },
    /// Runs `body`, then `cont` (where `Continue` also lands), then again; `Break` leaves.
    Loop { body: Vec<MNode>, cont: Vec<MNode> },
    Break,
    Continue,
    /// Ends the invocation (the entry's `return`).
    Return,
}

impl MNode {
    /// The node may leave through `Break`/`Continue` of an enclosing loop.
    pub fn may_escape_loop(&self) -> bool {
        match self {
            MNode::Break | MNode::Continue => true,
            MNode::If { then_, else_, .. } | MNode::IfCmp { then_, else_, .. } => then_.iter().chain(else_).any(|n| n.may_escape_loop()),
            _ => false,
        }
    }
    /// The node may end the invocation.
    pub fn may_return(&self) -> bool {
        match self {
            MNode::Return => true,
            MNode::If { then_, else_, .. } | MNode::IfCmp { then_, else_, .. } => then_.iter().chain(else_).any(|n| n.may_return()),
            MNode::Loop { body, cont } => body.iter().chain(cont).any(|n| n.may_return()),
            _ => false,
        }
    }
}

/// The function being lowered: its tree and its register and resource needs.
#[derive(Clone, Debug, Default)]
pub struct MirFunc {
    pub body: Vec<MNode>,
    /// Allow f16 unpack/pack cancellation when storing the original pair.
    pub relax_half_roundtrip: bool,
    /// Registers per virtual register (1, 2 or 4).
    pub vsize: Vec<u8>,
    pub npred: u32,
    /// Bytes of user shared memory (past the reserved window).
    pub shared_bytes: u32,
    pub uses_bar: bool,
}

impl MirFunc {
    pub fn vreg(&mut self, size: u8) -> u32 {
        self.vsize.push(size);
        (self.vsize.len() - 1) as u32
    }
    pub fn pred(&mut self) -> VPred {
        self.npred += 1;
        self.npred - 1
    }
}

/// One basic block: straight-line instructions; a branch (`BRA`) only as the last one.
#[derive(Clone, Debug)]
pub struct Block<I> {
    pub insts: Vec<I>,
}

impl<I> Default for Block<I> {
    fn default() -> Self {
        Block { insts: Vec::new() }
    }
}

/// The block list `cf_reconv` makes (`I` = `MInst` before and `PhysInst` after allocation).
#[derive(Clone, Debug)]
pub struct FlatFunc<I> {
    pub blocks: Vec<Block<I>>,
    pub vsize: Vec<u8>,
    pub npred: u32,
    pub shared_bytes: u32,
    pub uses_bar: bool,
    /// Convergence barriers used (B0..Bn-1).
    pub conv_barriers: u8,
}

/// The blocks control can reach from block `i`.
pub fn successors<R: Copy, P: Copy>(blocks: &[Block<Inst<R, P>>], i: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut falls = true;
    if let Some(last) = blocks[i].insts.last() {
        match last.opc {
            Opc::Bra { target } => {
                out.push(target as usize);
                falls = last.guard.is_some();
            }
            Opc::Exit if last.guard.is_none() => falls = false,
            _ => {}
        }
    }
    if falls && i + 1 < blocks.len() && !out.contains(&(i + 1)) {
        out.push(i + 1);
    }
    out
}

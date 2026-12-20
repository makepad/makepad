//! Pruned block-argument SSA. The verifier supplies liveness including
//! exceptional edges. Each instruction names its pre-effect snapshot.
use super::*;

pub(super) type Id = usize;
pub(super) type State = Box<[Id]>;

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Debug)]
pub(super) enum Ty {
    #[default]
    Any,
    Int,
    Double,
    Bool,
    Object,
    Array(u32, bool),
}

impl Ty {
    pub fn class(self) -> Cls {
        if self == Self::Double { Cls::F64 } else { Cls::I }
    }

    /// Every signed 32-bit value has an exact binary64 representation.
    pub fn join(self, other: Self) -> Self {
        if self == other { self }
        else if matches!((self, other), (Self::Int, Self::Double) | (Self::Double, Self::Int)) { Self::Double }
        else { Self::Any }
    }

    pub fn literal(v: JsValue) -> Self {
        if v.is_int() { Self::Int }
        else if v.is_number() { Self::Double }
        else if v.is_bool() { Self::Bool }
        else { Self::Any }
    }
}

pub(super) const WRITE_SLOT: u8 = 1;
pub(super) const WRITE_ELEMENT: u8 = 2;
pub(super) const CHANGE_LENGTH: u8 = 4;
pub(super) const CHANGE_SHAPE: u8 = 8;
pub(super) const CHANGE_PROTO: u8 = 16;
pub(super) const SAFEPOINT: u8 = 32;
pub(super) const BARRIER: u8 = WRITE_SLOT | WRITE_ELEMENT | CHANGE_LENGTH | CHANGE_SHAPE | CHANGE_PROTO | SAFEPOINT;

#[derive(Clone, Copy)]
pub(super) enum Op {
    Bytecode,
    Concat,
    Property(Property),
    Intrinsic(Intrinsic, usize),
    Factory(usize),
    Inline(usize),
    Scalar(escape::Step),
    Allocate { init: spec::Init, field: Option<u8> },
    ProjectedRead,
    Construct { direct: bool },
    Runtime,
}

pub(super) struct Node {
    pub site: Site,
    pub op: Op,
    pub inputs: State,
    pub result: Id,
    pub second: Id,
    pub effects: u8,
    pub low_word: bool,
}

impl Node {
    pub fn receiver(&self) -> Id {
        use Opcode::*;
        let Insn { op, a, b, .. } = self.site.insn;
        match op {
            GetThisPropIC | GetThisMethodIC | SetThisPropIC => 0,
            SetPropIC | DefinePropIC => self.inputs[a as usize],
            _ => self.inputs[b as usize],
        }
    }
}

pub(super) struct Phi {
    pub reg: usize,
    pub id: Id,
    pub inputs: Vec<Id>,
}

#[derive(PartialEq, Eq)]
pub(super) enum Entry {
    Vm,
    Unseen,
    Edge(usize),
    Join(Vec<usize>),
}

pub(super) struct BasicBlock {
    pub pc: usize,
    pub entry: Entry,
    pub phis: Vec<Phi>,
    pub nodes: Vec<Node>,
    pub out: State,
}

pub(super) struct Tier2Ir {
    pub blocks: Vec<BasicBlock>,
    pub by_pc: Vec<usize>,
    pub types: Vec<Ty>,
    pub constants: Vec<(Id, usize)>,
    pub written: u64,
    pub bodies: inline::Bodies,
    pub regions: BTreeMap<usize, escape::Region>,
}

impl Tier2Ir {
    pub fn block(&self, pc: usize) -> &BasicBlock { &self.blocks[self.by_pc[pc]] }

    pub fn contains_loop(&self) -> bool {
        self.bodies.iter().flatten().any(|b| b.flow.loops() || b.ir.contains_loop())
    }

    pub fn single_return(&self) -> Option<usize> {
        let mut exits = self.blocks.iter().enumerate().filter(|(_, b)| b.nodes.last().is_some_and(|n|
            matches!(n.site.insn.op, Opcode::Ret | Opcode::RetUndef)));
        let (index, _) = exits.next()?;
        exits.next().is_none().then_some(index)
    }
}

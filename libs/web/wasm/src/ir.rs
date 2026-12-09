use crate::{Val, ValType};
use std::collections::HashSet;
use std::sync::Arc;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FuncType { pub params: Vec<ValType>, pub results: Vec<ValType> }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits { pub min: u32, pub max: Option<u32> }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableType { pub element: ValType, pub limits: Limits }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlobalType { pub value: ValType, pub mutable: bool }
#[derive(Clone, Copy, Debug)]
pub enum ExternType { Func(u32), Table(TableType), Memory(Limits), Global(GlobalType) }
#[derive(Clone, Debug)]
pub struct Import { pub module: String, pub name: String, pub ty: ExternType }
#[derive(Clone, Debug)]
pub struct Export { pub name: String, pub kind: u8, pub index: u32 }
/// A constant expression. A multi-instruction (extended) expression is `Expr`, an index into
/// `CompiledModule::const_exprs`, whose items are the other variants plus the `Op` arithmetic.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Init { Value(Val), Global(u32), RefFunc(u32), Expr(u32), Op(u8) }
#[derive(Clone, Debug)]
pub(crate) enum Mode { Passive, Active(u32, Init), Declarative }
#[derive(Clone, Debug)]
pub(crate) struct Element { pub mode: Mode, pub ty: ValType, pub items: Vec<Init> }
#[derive(Debug, Default)]
pub struct CompiledModule {
    pub(crate) types: Vec<Arc<FuncType>>,
    pub(crate) imports: Vec<Import>,
    pub(crate) exports: Vec<Export>,
    pub(crate) customs: Vec<(String, Vec<u8>)>,
    pub(crate) funcs: Vec<u32>,
    pub(crate) tables: Vec<TableType>,
    /// The initial element of each defined table: its initializer, or null.
    pub(crate) table_inits: Vec<Init>,
    pub(crate) memories: Vec<Limits>,
    pub(crate) globals: Vec<GlobalType>,
    pub(crate) imported: [usize; 4],
    pub(crate) initializers: Vec<Init>,
    pub(crate) const_exprs: Vec<Box<[Init]>>,
    pub(crate) elements: Vec<Element>,
    pub(crate) data: Vec<(Mode, Vec<u8>)>,
    pub(crate) data_count: Option<u32>,
    pub(crate) declared: HashSet<u32>,
    pub(crate) start: Option<u32>,
    pub(crate) code: Vec<Arc<CompiledFunc>>,
    // Largest frame in a module whose direct calls all stay inside the instance.
    pub(crate) closed_frame_slots: Option<usize>,
    pub(crate) uses_tagged: bool,
    pub(crate) uses_vectors: bool,
}

impl CompiledModule {
    pub fn initial_memory_bytes(&self) -> usize {
        self.memories[self.imported[2]..].iter().fold(0usize, |n, m| n.saturating_add((m.min as usize).saturating_mul(crate::PAGE_SIZE)))
    }
    pub fn imports(&self) -> &[Import] { &self.imports }
    pub fn exports(&self) -> &[Export] { &self.exports }
    pub fn signature(&self, idx: u32) -> Option<&FuncType> { self.types.get(idx as usize).map(AsRef::as_ref) }
    pub fn custom_sections<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [u8]> {
        self.customs.iter().filter(move |(n, _)| n == name).map(|(_, v)| v.as_slice())
    }
    pub fn func_type(&self, idx: u32) -> Option<&FuncType> {
        self.signature(*self.funcs.get(idx as usize)?)
    }
}

#[derive(Debug)]
pub struct CompiledFunc {
    pub ty: Arc<FuncType>,
    pub local_types: Box<[ValType]>,
    pub non_param_locals: u32,
    pub has_ref_locals: bool,
    pub has_v128_locals: bool,
    pub max_operands: usize,
    pub can_call: bool,
    pub word_result: bool,
    pub uses_tagged: bool,
    pub uses_vectors: bool,
    pub code: Box<[Instr]>,
    pub consts_u64: Box<[u64]>,
    pub consts_v128: Box<[crate::V128]>,
    pub branches: Box<[BrTarget]>,
    pub br_tables: Box<[Box<[BrTarget]>]>,
    /// (memory index, offset) of vector memory ops on a memory other than 0.
    pub mem_args: Box<[(u32, u32)]>,
}

/// A taken branch keeps the top arity values at the target operand height.
#[derive(Clone, Copy, Debug)]
pub struct BrTarget { pub pc: u32, pub arity: usize, pub height: usize }

/// `MemoryAt` is a vector memory op on a memory other than 0; its immediate indexes `mem_args`.
#[derive(Clone, Copy, Debug)]
pub enum SimdForm { Load, UnaryVector, BinaryVector, Other, MemoryAt }

#[derive(Clone, Copy, Debug)]
pub struct SimdOp { pub opcode: u16, pub lane: u8, pub form: SimdForm }

#[derive(Clone, Copy, Debug)]
pub enum Instr {
    Trap, If(u32), Jump(u32), JumpIf(u32), Br(u32), BrIf(u32), BrTableIdx(u32), Return,
    Call(u32), Indirect(u32, u32), TailCall(u32), TailIndirect(u32, u32), Drop, Select, LocalGet(u32), LocalSet(u32), LocalTee(u32),
    LocalRef(u8, u32), LocalVector(u8, u32), Global(u8, u32), Table(u8, u32),
    // Memory 0: (op, offset), or (op, memory index) for memory.size and memory.grow.
    Memory(u8, u32), MemoryAt(u8, u32, u32), I32Load(u32), I32Store(u32), I32Load8U(u32), I32Store8(u32),
    ConstI32(i32), ConstF32(u32), ConstI64Idx(u32), ConstF64Idx(u32), ConstV128Idx(u32), RefNull(ValType),
    I32Add, I32Sub, I32Mul, I32Shl, I32LtS, I32GeS, I32Eqz, Numeric(u8), RefFunc(u32), IsNull,
    Bulk(u8, u32, u32), SimdImm(SimdOp, u32),
}
const _: () = assert!(std::mem::size_of::<Instr>() <= 12);

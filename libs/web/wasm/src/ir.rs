use crate::{Val, ValType};
use crate::types::{Signature, Type};
use std::collections::HashSet;
use std::sync::Arc;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FuncType { pub params: Vec<ValType>, pub results: Vec<ValType> }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits { pub min: u32, pub max: Option<u32> }

/// Wasm limits retain the declared address width even for a small allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddressLimits { pub addr: ValType, pub min: u64, pub max: Option<u64> }

impl From<Limits> for AddressLimits {
    fn from(limits: Limits) -> Self {
        Self { addr: ValType::I32, min: u64::from(limits.min), max: limits.max.map(u64::from) }
    }
}

impl AddressLimits {
    pub(crate) fn memory_bound(self) -> u64 { if self.addr == ValType::I64 { 1 << 48 } else { 65536 } }
    pub fn initial_memory_bytes(self) -> Option<usize> {
        self.validate(true).ok()?;
        usize::try_from(self.min).ok()?.checked_mul(crate::PAGE_SIZE)
    }
    pub(crate) fn validate(self, memory: bool) -> crate::Result<()> {
        let bound = match (self.addr, memory) {
            (ValType::I32 | ValType::I64, true) => self.memory_bound(),
            (ValType::I32, false) => u64::from(u32::MAX),
            (ValType::I64, false) => u64::MAX,
            _ => return crate::invalid("invalid address type"),
        };
        if self.min > bound || self.max.is_some_and(|n| n > bound) {
            return crate::invalid(if memory { "memory size" } else { "table size" });
        }
        if self.max.is_some_and(|n| n < self.min) { return crate::invalid("size minimum must not be greater than maximum"); }
        Ok(())
    }
    pub(crate) fn copy_length(self, src: Self) -> ValType {
        if self.addr == src.addr { self.addr } else { ValType::I32 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableType<L = Limits> { pub element: ValType, pub limits: L }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlobalType { pub value: ValType, pub mutable: bool }
#[derive(Clone, Copy, Debug)]
pub enum ExternType { Func(u32), Table(TableType<AddressLimits>), Memory(AddressLimits), Global(GlobalType), Tag }
#[derive(Clone, Debug)]
pub struct Import { pub module: String, pub name: String, pub ty: ExternType }
#[derive(Clone, Debug)]
pub struct Export { pub name: String, pub kind: u8, pub index: u32 }
/// A constant expression. A multi-instruction (extended) expression is `Expr`, an index into
/// `CompiledModule::const_exprs`, whose items are the other variants plus the `Op` arithmetic.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Init { Value(Val), Global(u32), RefFunc(u32), Expr(u32), Op(u8), Gc(u8, u32, u32) }
#[derive(Clone, Debug)]
pub(crate) enum Mode { Passive, Active(u32, Init), Declarative }
#[derive(Clone, Debug)]
pub(crate) struct Element { pub mode: Mode, pub ty: Type, pub items: Vec<Init> }
#[derive(Debug, Default)]
pub struct CompiledModule {
    pub(crate) types: Arc<[Signature]>,
    pub(crate) table_refs: Vec<Type>,
    pub(crate) global_values: Vec<Type>,
    pub(crate) imports: Vec<Import>,
    pub(crate) exports: Vec<Export>,
    // Tags have instance identity and do not pass through the host's ExternVal ABI.
    pub(crate) tags: Vec<u32>,
    pub(crate) customs: Vec<(String, Vec<u8>)>,
    pub(crate) funcs: Vec<u32>,
    pub(crate) tables: Vec<TableType<AddressLimits>>,
    /// The initial element of each defined table: its initializer, or null.
    pub(crate) table_inits: Vec<Init>,
    pub(crate) memories: Vec<AddressLimits>,
    pub(crate) globals: Vec<GlobalType>,
    pub(crate) imported: [usize; 5],
    pub(crate) initializers: Vec<Init>,
    pub(crate) const_exprs: Vec<Box<[Init]>>,
    pub(crate) elements: Vec<Element>,
    pub(crate) data: Vec<(Mode, Vec<u8>)>,
    pub(crate) data_count: Option<u32>,
    pub(crate) declared: HashSet<u32>,
    pub(crate) start: Option<u32>,
    pub(crate) code: Vec<Arc<CompiledFunc>>,
}

impl CompiledModule {
    pub fn initial_memory_bytes(&self) -> usize {
        self.memories[self.imported[2]..].iter().fold(0usize, |n, m| {
            n.saturating_add(m.initial_memory_bytes().unwrap_or(usize::MAX))
        })
    }
    pub fn initial_table_bytes(&self) -> usize {
        self.tables[self.imported[1]..].iter().fold(0usize, |n, t| {
            n.saturating_add(usize::try_from(t.limits.min).unwrap_or(usize::MAX).saturating_mul(std::mem::size_of::<Val>()))
        })
    }
    /// Includes tags in declaration order. Linking takes tag identities separately.
    pub fn imports(&self) -> &[Import] { &self.imports }
    pub fn exports(&self) -> &[Export] { &self.exports }
    pub fn signature(&self, idx: u32) -> Option<&FuncType> { self.function_type(idx).ok().map(|s| s.storage.as_ref()) }
    pub fn custom_sections<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [u8]> {
        self.customs.iter().filter(move |(n, _)| n == name).map(|(_, v)| v.as_slice())
    }
    pub(crate) fn defined_signature(&self, index: usize) -> &Signature {
        &self.types[self.funcs[self.imported[0] + index] as usize]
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
    /// Direct scalar or SIMD accesses through the interpreter's borrowed memory-zero slice.
    pub(crate) uses_memory_zero: bool,
    pub word_result: bool,
    pub uses_tagged: bool,
    pub uses_vectors: bool,
    pub code: Box<[Instr]>,
    pub consts_u64: Box<[u64]>,
    pub consts_v128: Box<[crate::V128]>,
    pub branches: Box<[BrTarget]>,
    pub(crate) handlers: Box<[Handler]>,
    pub(crate) cast_types: Box<[Type]>,
    pub br_tables: Box<[Box<[BrTarget]>]>,
    /// (memory index, offset) of vector memory ops with an explicit memory or 64-bit address.
    pub mem_args: Box<[(u32, u64)]>,
}

impl CompiledFunc {
    pub(crate) fn simd_immediate(&self, op: SimdOp, imm: u32) -> (u32, u64) {
        match op.form {
            SimdForm::MemoryAt | SimdForm::Memory64 => self.mem_args[imm as usize],
            _ => (0, u64::from(imm)),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Handler {
    pub start: usize,
    pub end: usize,
    // Optional tag filter, destination, and whether to deliver the exception reference.
    pub catches: Vec<(Option<u32>, BrTarget, bool)>,
}

/// A taken branch keeps the top arity values at the target operand height.
#[derive(Clone, Copy, Debug)]
pub struct BrTarget { pub pc: u32, pub arity: usize, pub height: usize }

/// `MemoryAt` and `Memory64` index `mem_args`.
#[derive(Clone, Copy, Debug)]
pub enum SimdForm { Load, UnaryVector, BinaryVector, Other, MemoryAt, Memory64 }

#[derive(Clone, Copy, Debug)]
pub struct SimdOp { pub opcode: u16, pub lane: u8, pub form: SimdForm }

#[derive(Clone, Copy, Debug)]
pub enum Instr {
    Trap, Throw(u32), ThrowRef, TryTable(u32), If(u32), Jump(u32), JumpIf(u32), Br(u32), BrIf(u32), BrTableIdx(u32), Return,
    CallRef(u32), TailCallRef(u32), AsNonNull, BrOnNull(u32), BrOnNonNull(u32),
    Call(u32), Indirect(u32, u32), TailCall(u32), TailIndirect(u32, u32), Drop, Select, LocalGet(u32), LocalSet(u32), LocalTee(u32),
    LocalRef(u8, u32), LocalVector(u8, u32), Global(u8, u32), Table(u8, u32),
    // Memory 0: (op, offset), or (op, memory index) for memory.size and memory.grow.
    Memory(u8, u32),
    // (op, memory index, offset index in consts_u64).
    MemoryAt(u8, u32, u32), I32Load(u32), I32Store(u32), I32Load8U(u32), I32Store8(u32),
    ConstI32(i32), ConstF32(u32), ConstI64Idx(u32), ConstF64Idx(u32), ConstV128Idx(u32), RefNull(ValType),
    I32Add, I32Sub, I32Mul, I32Shl, I32LtS, I32GeS, I32Eqz, Numeric(u8), RefFunc(u32), IsNull, RefEq,
    Bulk(u8, u32, u32), SimdImm(SimdOp, u32),
    // GC opcode, type index, then field, count, source type or segment index.
    Gc(u8, u32, u32),
    // Test, cast or conditional cast branch. Indices into cast_types and branches.
    Cast(u8, u32, u32),
}
const _: () = assert!(std::mem::size_of::<Instr>() <= 12);

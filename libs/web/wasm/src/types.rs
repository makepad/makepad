//! Validation retains the heap type and nullability. The stack and host ABI use
//! the derived storage types, so a typed function reference still takes one word.
use crate::{invalid, CompiledModule, FuncType, Result, ValType, WasmError};
use std::collections::HashSet;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Heap {
    Func, NoFunc, Extern, NoExtern, Index(u32),
    Any, Eq, I31, Struct, Array, None, Exn, NoExn,
    // A polymorphic stack operand refined by ref.as_non_null or br_on_null.
    Bottom,
}

impl Heap {
    fn abstract_type(self, types: &[Signature]) -> Self {
        let Self::Index(i) = self else { return self };
        match types[i as usize].kind {
            Composite::Func => Self::Func,
            Composite::Struct(_) => Self::Struct,
            Composite::Array(_) => Self::Array,
        }
    }

    pub fn top(self, types: &[Signature]) -> Self {
        match self.abstract_type(types) {
            Self::Func | Self::NoFunc => Self::Func,
            Self::Extern | Self::NoExtern => Self::Extern,
            Self::Exn | Self::NoExn => Self::Exn,
            Self::Bottom => Self::Bottom,
            _ => Self::Any,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Type { I32, I64, F32, F64, V128, Ref { nullable: bool, heap: Heap } }

impl Type {
    pub const FUNCREF: Self = Self::Ref { nullable: true, heap: Heap::Func };

    pub fn storage(self, types: &[Signature]) -> ValType {
        match self {
            Self::I32 => ValType::I32, Self::I64 => ValType::I64, Self::F32 => ValType::F32,
            Self::F64 => ValType::F64, Self::V128 => ValType::V128,
            Self::Ref { heap, .. } if heap.top(types) == Heap::Func => ValType::FuncRef,
            Self::Ref { .. } => ValType::ExternRef,
        }
    }

    pub fn is_ref(self) -> bool { matches!(self, Self::Ref { .. }) }
    pub fn defaultable(self) -> bool { !matches!(self, Self::Ref { nullable: false, .. }) }

    pub fn matches(self, types: &[Signature], expected: Self, other: &[Signature]) -> bool {
        use Heap::*;
        match (self, expected) {
            (Self::Ref { nullable: true, .. }, Self::Ref { nullable: false, .. }) => false,
            (Self::Ref { heap: a, .. }, Self::Ref { heap: b, .. }) => match (a, b) {
                (Index(i), Index(j)) => subtype_index(types, i, other, j),
                (Bottom, _) => true,
                (NoFunc, _) => b.top(other) == Func,
                (None, _) => b.top(other) == Any,
                (NoExtern, Extern) | (NoExn, Exn) => true,
                _ => match (a.abstract_type(types), b) {
                    (I31 | Struct | Array, Eq | Any) | (Eq, Any) => true,
                    (x, y) => x == y,
                },
            },
            _ => self == expected,
        }
    }
}

impl From<ValType> for Type {
    fn from(t: ValType) -> Self {
        match t {
            ValType::I32 => Self::I32, ValType::I64 => Self::I64, ValType::F32 => Self::F32,
            ValType::F64 => Self::F64, ValType::V128 => Self::V128,
            ValType::FuncRef => Self::FUNCREF,
            ValType::ExternRef => Self::Ref { nullable: true, heap: Heap::Extern },
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Field {
    pub ty: Type,
    pub mutable: bool,
    /// Packed fields have an i32 operand type and store only 8 or 16 bits.
    pub packed: Option<u8>,
}

impl Field {
    fn matches(self, other: Self, types: &[Signature]) -> bool {
        self.mutable == other.mutable && self.packed == other.packed
            && self.ty.matches(types, other.ty, types)
            && (!self.mutable || other.ty.matches(types, self.ty, types))
    }
}

#[derive(Debug)]
pub(crate) enum Composite { Func, Struct(Vec<Field>), Array(Field) }

#[derive(Debug)]
pub(crate) struct Signature {
    pub kind: Composite,
    pub params: Vec<Type>,
    pub results: Vec<Type>,
    pub storage: Arc<FuncType>,
    pub group: std::ops::Range<u32>,
    pub is_final: bool,
    pub parent: Option<u32>,
    pub depth: u32,
}

impl Signature {
    pub fn extends(&self, parent: &Self, types: &[Signature]) -> bool {
        if parent.is_final { return false; }
        match (&self.kind, &parent.kind) {
            (Composite::Func, Composite::Func) => {
                self.params.len() == parent.params.len() && self.results.len() == parent.results.len()
                    && self.params.iter().zip(&parent.params).all(|(&x, &y)| y.matches(types, x, types))
                    && self.results.iter().zip(&parent.results).all(|(&x, &y)| x.matches(types, y, types))
            }
            (Composite::Struct(x), Composite::Struct(y)) => {
                x.len() >= y.len() && x.iter().zip(y).all(|(&a, &b)| a.matches(b, types))
            }
            (Composite::Array(x), Composite::Array(y)) => x.matches(*y, types),
            _ => false,
        }
    }

    pub fn matches_host(&self, host: &FuncType) -> bool {
        matches!(self.kind, Composite::Func) && self.is_final && self.parent.is_none() && self.group.len() == 1
            && self.params.iter().copied().eq(host.params.iter().copied().map(Type::from))
            && self.results.iter().copied().eq(host.results.iter().copied().map(Type::from))
    }
}

impl CompiledModule {
    pub(crate) fn function_type(&self, idx: u32) -> Result<&Signature> {
        let sig = self.types.get(idx as usize).ok_or(WasmError::CompileError("unknown type"))?;
        if !matches!(sig.kind, Composite::Func) { return invalid("function type expected"); }
        Ok(sig)
    }
    pub(crate) fn subtype(&self, actual: Type, expected: Type) -> bool {
        actual.matches(&self.types, expected, &self.types)
    }
    pub(crate) fn func_ref(&self, idx: u32) -> Type {
        Type::Ref { nullable: false, heap: Heap::Index(self.funcs[idx as usize]) }
    }
}

// Only declared supertypes participate. Equivalent groups have the same
// inheritance depth, so there is just one possible ancestor to compare.
pub(crate) fn subtype_index(a: &[Signature], mut i: u32, b: &[Signature], j: u32) -> bool {
    let depth = b[j as usize].depth;
    while a[i as usize].depth > depth {
        i = a[i as usize].parent.unwrap();
    }
    a[i as usize].depth == depth && equivalent(a, i, b, j)
}

// Recursive groups compare by position and structure, independently of module
// numbering. References outside the group always point to earlier groups. Use
// a worklist so deeply nested signatures cannot exhaust the native stack.
pub(crate) fn equivalent(a: &[Signature], i: u32, b: &[Signature], j: u32) -> bool {
    let same = std::ptr::eq(a, b);
    if same && i == j { return true; }
    let mut pending = Vec::new();
    let mut seen = HashSet::new();
    let mut pair = (i, j);
    loop {
        let (i, j) = pair;
        let x = &a[i as usize].group;
        let y = &b[j as usize].group;
        if x.len() != y.len() || i - x.start != j - y.start { return false; }
        let mut index = |u: u32, v: u32| {
            if u >= x.start || v >= y.start {
                return u.checked_sub(x.start) == v.checked_sub(y.start);
            }
            if same && u == v { return true; }
            let (l, r) = (a[u as usize].group.start, b[v as usize].group.start);
            if u - l != v - r { return false; }
            if seen.insert((l, r)) { pending.push((l, r)); }
            true
        };
        for (l, r) in x.clone().zip(y.clone()) {
            let (s, t) = (&a[l as usize], &b[r as usize]);
            if s.is_final != t.is_final { return false; }
            match (s.parent, t.parent) {
                (Some(u), Some(v)) if index(u, v) => {}
                (None, None) => {}
                _ => return false,
            }
            let mut ty = |p: Type, q: Type| match (p, q) {
                (Type::Ref { nullable: n, heap: Heap::Index(u) },
                 Type::Ref { nullable: m, heap: Heap::Index(v) }) => n == m && index(u, v),
                _ => p == q,
            };
            let mut field = |p: Field, q: Field| p.mutable == q.mutable && p.packed == q.packed && ty(p.ty, q.ty);
            match (&s.kind, &t.kind) {
                (Composite::Func, Composite::Func) => {
                    if s.params.len() != t.params.len() || s.results.len() != t.results.len()
                        || !s.params.iter().chain(&s.results).zip(t.params.iter().chain(&t.results))
                            .all(|(&p, &q)| ty(p, q)) { return false; }
                }
                (Composite::Struct(p), Composite::Struct(q)) if p.len() == q.len()
                    && p.iter().zip(q).all(|(&u, &v)| field(u, v)) => {}
                (Composite::Array(p), Composite::Array(q)) if field(*p, *q) => {}
                _ => return false,
            }
        }
        let Some(next) = pending.pop() else { return true };
        pair = next;
    }
}

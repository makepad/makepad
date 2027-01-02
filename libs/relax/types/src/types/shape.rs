//! Closed machine types used only after type checking. Their ABI lives in
//! the existing word interner. Drop identities belong to the compiling unit
//! and are encoded structurally by the code cache, separately from the ABI.

use super::{TyId, TyKind, Types};
use crate::layout::{Leaf, Niche, MAX_LEAVES};
use relax_backend::rir::{Cls, Mem};

/// Index in a unit's drop plan table, never a persistent identity.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct DropPlanId(pub u32);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ShapeDrop {
    None,
    /// Structural fingerprint for symbol names, kept at u32 alignment.
    Plan(DropPlanId, [u32; 2]),
    Glue(TyId),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ShapeId {
    abi: u32,
    pub drop: ShapeDrop,
}

/// rustc_abi PointerKind: a reference or a Box an argument scalar points with (pointee_at)
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PtrKind {
    Shared { frozen: bool },
    Mut { unpin: bool },
    Box { unpin: bool, global: bool },
}

/// rustc_abi PointeeInfo of an argument's pointer scalar: its kind (None: a raw pointer, or one
/// inside a ManuallyDrop), the pointee's size (0 when unsized), and whether the scalar may be null
/// (a niche's: `Option<&mut T>`)
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ArgPointee {
    pub kind: Option<PtrKind>,
    pub size: u32,
    pub maybe_null: bool,
}

impl ArgPointee {
    /// rustc_ty_utils abi.rs arg_attrs_for_rust_scalar's `no_alias` (`-Z box-noalias` on, its
    /// default)
    pub fn noalias(&self) -> bool {
        match self.kind {
            Some(PtrKind::Shared { frozen }) => frozen,
            Some(PtrKind::Mut { unpin }) => unpin,
            Some(PtrKind::Box { unpin, global }) => unpin && global,
            None => false,
        }
    }

    /// a `noalias` pointer the callee may write through (SPEC-V: alias_prone)
    pub fn unique(&self) -> bool {
        self.noalias() && !matches!(self.kind, Some(PtrKind::Shared { .. }))
    }
}

/// Pointer facts of a register leaf.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct LeafPtrAttr {
    pub pointee: Option<ArgPointee>,
    pub nonnull: bool,
}

pub const SHAPE_UNINHABITED: u16 = 1 << 0;
pub const SHAPE_IS_FREEZE: u16 = 1 << 1;
pub const SHAPE_IS_UNPIN: u16 = 1 << 2;
pub const SHAPE_IS_COPY: u16 = 1 << 3;
pub const SHAPE_NEEDS_DROP: u16 = 1 << 4;
pub const SHAPE_DROP_MAY_UNWIND: u16 = 1 << 5;
pub const SHAPE_MAY_HOLD_PTR: u16 = 1 << 6;
/// A reference parameter has its own dereferenceability contract.
pub const SHAPE_DIRECT_REF: u16 = 1 << 7;
pub const SHAPE_REPR_PACKED: u16 = 1 << 8;
pub const SHAPE_REPR_SIMD: u16 = 1 << 9;
pub const SHAPE_RUST_SCALARS: u16 = 1 << 10;
pub const SHAPE_RUST_PAIR: u16 = 1 << 11;
/// A raw pointer parameter is covered by the explicit no_alias hint.
pub const SHAPE_DIRECT_PTR: u16 = 1 << 12;
/// No layout was observed. A later body that needs one must re-derive it.
pub const SHAPE_PHANTOM: u16 = 1 << 13;
/// A wide integer, or a type its ABI queries find one in: lowering a copy uses Int128 too.
pub const SHAPE_INT128: u16 = 1 << 14;

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct ShapeAbi {
    pub size: u32,
    pub align: u32,
    /// 0xff for memory, otherwise the number of register leaves.
    pub leaves_len: u8,
    pub leaves: [Option<Leaf>; MAX_LEAVES],
    pub niche: Option<Niche>,
    pub ptr_attrs: [LeafPtrAttr; MAX_LEAVES],
    pub flags: u16,
    /// Offset of the second Rust scalar. A single i128 also has two leaves.
    pub pair_offset: u32,
}

// A tag disjoint from ListElem. The fixed prefix, optional second offset,
// up to MAX_LEAVES (offset, type, optional deref size) records and optional u128 niche.
const TAG: u32 = 0x1000_0000;
const MAX_WORDS: usize = 3 + 1 + MAX_LEAVES * 3 + 10;

impl ShapeAbi {
    pub fn phantom() -> Self {
        Self {
            size: 0, align: 1, leaves_len: 0, leaves: [None; MAX_LEAVES], pair_offset: 0,
            flags: SHAPE_PHANTOM | SHAPE_IS_COPY | SHAPE_IS_FREEZE | SHAPE_IS_UNPIN,
            ptr_attrs: [LeafPtrAttr::default(); MAX_LEAVES], niche: None,
        }
    }

    pub fn pointer_at(&self, off: u32) -> Option<LeafPtrAttr> {
        let i = self.leaves.iter().position(|l| l.is_some_and(|l| l.off == off))?;
        Some(self.ptr_attrs[i])
    }

    fn encode<'a>(&self, buf: &'a mut [u32; MAX_WORDS]) -> &'a [u32] {
        let mut len = 0;
        let mut push = |v| { buf[len] = v; len += 1; };
        push(TAG | self.flags as u32 | (self.leaves_len as u32) << 16 | (self.niche.is_some() as u32) << 24);
        push(self.size);
        push(self.align);
        if self.flags & SHAPE_RUST_PAIR != 0 { push(self.pair_offset); }
        for (&leaf, a) in self.leaves.iter().zip(&self.ptr_attrs) {
            let Some(l) = leaf else { break };
            let kind = match l.mem {
                Mem::Int(n, s) => n as u32 | (s as u32) << 5,
                Mem::F32 => 0x40,
                Mem::F64 => 0x80,
            };
            let (ptr, nullable, size) = match a.pointee {
                None => (0, false, 0),
                Some(p) => {
                    let code = match p.kind {
                        Some(PtrKind::Shared { frozen }) => 1 + !frozen as u32,
                        Some(PtrKind::Mut { unpin }) => 3 + !unpin as u32,
                        Some(PtrKind::Box { unpin, global }) => 5 + 2 * !unpin as u32 + !global as u32,
                        None => 9,
                    };
                    (code, p.maybe_null, p.size)
                }
            };
            push(l.off);
            push(kind | ptr << 8 | (nullable as u32) << 12 | (a.nonnull as u32) << 13 | ((size != 0) as u32) << 14);
            if size != 0 { push(size); }
        }
        if let Some(n) = self.niche {
            push(n.off);
            push(n.bytes);
            for v in [n.start, n.end] {
                for i in 0..4 { push((v >> (32 * i)) as u32); }
            }
        }
        &buf[..len]
    }

    pub fn decode(words: &[u32]) -> Option<Self> {
        let mut it = words.iter().copied();
        let h = it.next()?;
        let flags = h as u16;
        let leaves_len = (h >> 16) as u8;
        let size = it.next()?;
        let align = it.next()?;
        if h & 0xfe00_8000 != TAG || !align.is_power_of_two() || size % align != 0
            || (flags & SHAPE_INT128 != 0 && size < 16)
            || (leaves_len as usize > MAX_LEAVES && leaves_len != 0xff)
            || (flags & SHAPE_DROP_MAY_UNWIND != 0 && flags & SHAPE_NEEDS_DROP == 0) { return None; }
        let pair_offset = if flags & SHAPE_RUST_PAIR != 0 {
            let off = it.next()?;
            if flags & SHAPE_RUST_SCALARS == 0 || off == 0 || off >= size { return None; }
            off
        } else { 0 };
        let mut leaves = [None; MAX_LEAVES];
        let mut ptr_attrs = [LeafPtrAttr::default(); MAX_LEAVES];
        if leaves_len != 0xff {
            for i in 0..leaves_len as usize {
                let off = it.next()?;
                let k = it.next()?;
                let (mem, cls, n) = match k & 0xff {
                    0x40 => (Mem::F32, Cls::F32, 4),
                    0x80 => (Mem::F64, Cls::F64, 8),
                    x if matches!(x & !32, 1 | 2 | 4 | 8) =>
                        (Mem::Int((x & !32) as u8, x & 32 != 0), Cls::I, x & !32),
                    _ => return None,
                };
                let ptr_kind = ((k >> 8) & 15) as u8;
                if off.checked_add(n)? > size || k >> 15 != 0 || ptr_kind > 9 || (k >> 8 != 0 && cls != Cls::I) { return None; }
                let deref_size = if k & (1 << 14) != 0 { it.next().filter(|&v| v != 0)? } else { 0 };
                leaves[i] = Some(Leaf { off, mem, cls });
                let maybe_null = k & (1 << 12) != 0;
                let pointee = if ptr_kind == 0 {
                    if maybe_null || deref_size != 0 { return None; }
                    None
                } else {
                    let kind = match ptr_kind {
                        1 | 2 => Some(PtrKind::Shared { frozen: ptr_kind == 1 }),
                        3 | 4 => Some(PtrKind::Mut { unpin: ptr_kind == 3 }),
                        5..=8 => Some(PtrKind::Box { unpin: ptr_kind <= 6, global: ptr_kind & 1 != 0 }),
                        _ => None,
                    };
                    Some(ArgPointee { kind, size: deref_size, maybe_null })
                };
                ptr_attrs[i] = LeafPtrAttr { pointee, nonnull: k & (1 << 13) != 0 };
            }
        }
        let niche = if h & (1 << 24) != 0 {
            let off = it.next()?;
            let bytes = it.next()?;
            if !matches!(bytes, 1 | 2 | 4 | 8 | 16) || off.checked_add(bytes)? > size { return None; }
            let mut wide = || -> Option<u128> {
                let mut v = 0;
                for i in 0..4 { v |= (it.next()? as u128) << (32 * i); }
                Some(v)
            };
            Some(Niche { off, bytes, start: wide()?, end: wide()? })
        } else { None };
        if it.next().is_some() { return None; }
        let abi = Self { size, align, leaves_len, leaves, niche, ptr_attrs, flags, pair_offset };
        if flags & SHAPE_PHANTOM != 0 && abi != Self::phantom() { return None; }
        Some(abi)
    }
}

impl Types {
    pub fn intern_shape(&self, abi: &ShapeAbi, drop: ShapeDrop) -> TyId {
        assert!(!matches!(drop, ShapeDrop::Glue(t) if t.is_scratch()), "relax: closed shape cannot hold a scratch drop-glue type");
        let mut buf = [0; MAX_WORDS];
        let words = abi.encode(&mut buf);
        debug_assert_eq!(ShapeAbi::decode(words).as_ref(), Some(abi));
        debug_assert!(matches!(drop, ShapeDrop::None) || abi.flags & SHAPE_NEEDS_DROP != 0);
        let id = ShapeId { abi: self.lists.intern(words), drop };
        self.intern(TyKind::Shape(id))
    }

    pub fn shape_words(&self, id: ShapeId) -> &[u32] {
        self.lists.words(id.abi)
    }

    pub fn shape_flags(&self, id: ShapeId) -> u16 {
        self.shape_words(id)[0] as u16
    }

    pub fn shape_abi(&self, id: ShapeId) -> ShapeAbi {
        ShapeAbi::decode(self.shape_words(id)).expect("interned shape ABI")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_share_abi_but_keep_their_drop() {
        let t = Types::new();
        let abi = ShapeAbi {
            size: 32, align: 16, leaves_len: 4, pair_offset: 8,
            flags: SHAPE_RUST_SCALARS | SHAPE_RUST_PAIR | SHAPE_NEEDS_DROP | SHAPE_MAY_HOLD_PTR,
            leaves: [
                Some(Leaf { off: 0, mem: Mem::Int(8, false), cls: Cls::I }),
                Some(Leaf { off: 8, mem: Mem::Int(4, true), cls: Cls::I }),
                Some(Leaf { off: 12, mem: Mem::F32, cls: Cls::F32 }),
                Some(Leaf { off: 16, mem: Mem::F64, cls: Cls::F64 }),
                None, None, None, None,
            ],
            ptr_attrs: [
                LeafPtrAttr { pointee: Some(ArgPointee { kind: Some(PtrKind::Shared { frozen: true }), size: 42, maybe_null: false }), nonnull: true },
                LeafPtrAttr::default(), LeafPtrAttr::default(), LeafPtrAttr::default(),
                LeafPtrAttr::default(), LeafPtrAttr::default(), LeafPtrAttr::default(), LeafPtrAttr::default(),
            ],
            niche: Some(Niche { off: 16, bytes: 16, start: 1 << 111, end: u128::MAX }),
        };
        let a = t.intern_shape(&abi, ShapeDrop::Plan(DropPlanId(7), [5, 6]));
        let b = t.intern_shape(&abi, ShapeDrop::Glue(t.unit));
        assert_ne!(a, b);
        assert_eq!(a, t.intern_shape(&abi, ShapeDrop::Plan(DropPlanId(7), [5, 6])));
        let (&TyKind::Shape(x), &TyKind::Shape(y)) = (t.kind(a), t.kind(b)) else { panic!() };
        assert_eq!(x.abi, y.abi);
        assert_eq!(t.shape_abi(x), abi);
        assert_eq!(t.shape_flags(x), abi.flags);
        assert!(t.is_concrete(a));
        assert_eq!(t.erase_regions(a), a);
        let phantom = ShapeAbi::phantom();
        let &TyKind::Shape(p) = t.kind(t.intern_shape(&phantom, ShapeDrop::None)) else { panic!() };
        assert_eq!(t.shape_abi(p), phantom);
        let mut bad = t.shape_words(p).to_vec();
        bad[1] = 8;
        assert!(ShapeAbi::decode(&bad).is_none());
        let w = t.shape_words(x);
        for i in 0..w.len() { assert!(ShapeAbi::decode(&w[..i]).is_none()); }
        for (i, v) in [(0, 0), (1, 0), (2, 3), (3, 32), (4, u32::MAX), (5, 0x107)] {
            let mut bad = w.to_vec();
            bad[i] = v;
            assert!(ShapeAbi::decode(&bad).is_none());
        }
        let mut bad = w.to_vec();
        bad.push(0);
        assert!(ShapeAbi::decode(&bad).is_none());
        let word = |i: usize| Some(Leaf { off: i as u32 * 8, mem: Mem::Int(8, false), cls: Cls::I });
        let full = ShapeAbi { size: 64, align: 8, leaves_len: MAX_LEAVES as u8, leaves: std::array::from_fn(word), pair_offset: 0, flags: SHAPE_MAY_HOLD_PTR,
            ptr_attrs: [LeafPtrAttr { pointee: Some(ArgPointee { kind: Some(PtrKind::Shared { frozen: true }), size: 8, maybe_null: false }), nonnull: true }; MAX_LEAVES],
            niche: Some(Niche { off: 0, bytes: 8, start: 1, end: u64::MAX as u128 }) };
        let &TyKind::Shape(id) = t.kind(t.intern_shape(&full, ShapeDrop::None)) else { panic!() };
        assert_eq!(t.shape_abi(id), full);
        for (size, leaves_len) in [(0, 0), (128, 0xff)] {
            let other = ShapeAbi { size, align: 64, leaves_len, leaves: [None; MAX_LEAVES], pair_offset: 0, flags: SHAPE_IS_COPY,
                ptr_attrs: [LeafPtrAttr::default(); MAX_LEAVES], niche: None };
            let &TyKind::Shape(id) = t.kind(t.intern_shape(&other, ShapeDrop::None)) else { panic!() };
            assert_eq!(t.shape_abi(id), other);
            assert_eq!(t.shape_words(id).len(), 3);
        }
    }
}

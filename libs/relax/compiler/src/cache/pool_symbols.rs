//! Reversible structural symbols for the global function pool (Codex 6.3 §1.2, phase A2.2).
//!
//! A symbol names one function implementation by its structure, never by this run's numbers: no
//! slot, `DefId`, `TyId`, `DropPlanId`, `GLUE_UNNAMED` or address is ever written. A [`SymArena`]
//! node holds its tag, its logical crate, its canonical fields and its ordered child references.
//! A child is an earlier node of the same arena: a reference never points forward, so no parent,
//! owner or alias chain can close a cycle, and a closure's owner chain is stored once for every
//! closure, twin and alias above it. Definitions and types are leaves in the identity layer's
//! portable grammar ([`DefBytes`]: logical crate and stable definition path; [`TyBytes`]:
//! structural type trees with typed scalars, projections and fn pointer signatures, regions
//! erased exactly as the slot erases them).
//!
//! Three encodings of a node, all little-endian with length-delimited fields:
//! - expanded ([`SymArena::expanded`]): every child embedded, the payload of a
//!   `relax_pool_wire::index::Identity`; [`SymArena::intern_expanded`] rebuilds its nodes;
//! - dictionary ([`SymArena::encode_dict`]): every node once, children by their index;
//!   [`SymArena::decode_dict`] refuses a reference to a node itself or to a later one (a cycle);
//! - hashed: children by their symbols. `Sym = SHA-256("relax-sym-v1" 0, tag, crate, len, body)`
//!   over that form, so equal structures have equal symbols in every run and app.
//!
//! An identity-only dependency ([`DepTarget`]) names what a certificate read without requiring
//! executable code; its `Unknown` sentinel never certifies anything.

use crate::fxhash::HashMap as FxHashMap;
use relax_pool_wire::index::Identity;
use relax_pool_wire::{Digest32, LoweringMode, WireError, WireReader};
use std::collections::HashMap;
use std::sync::Arc;

/// The symbol hash domain (versioned with the node grammar).
pub const SYM_DOMAIN: &[u8] = b"relax-sym-v1\0";
/// The dictionary encoding's schema.
pub const DICT_SCHEMA: u16 = 1;
/// Expanded nesting a decoder follows: far past any key the identity layer writes (it refuses keys
/// 32 levels deep), and short of a stack a hostile payload could exhaust.
const MAX_DEPTH: u32 = 256;

/// Why a symbol could not be built, read or related. Every case leaves the arena as it was before
/// the failed call's first node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymError {
    Wire(WireError),
    /// a reference to a node itself or to a later one, or a sharing chain that closes on itself
    Cycle,
    /// two different symbols share a short (128-bit) prefix: a short lookup cannot pick one
    Ambiguous,
    /// two different nodes hash to one symbol
    Collision,
    /// a reference to no node, or a sharing exemplar the arena does not hold
    Missing,
    /// an identity with a process-local part (an unnamed startup slot, an unbound callee)
    Unnamed,
    /// bytes that decode but are not the one canonical spelling of their node
    NotCanonical(&'static str),
}

impl From<WireError> for SymError {
    fn from(e: WireError) -> Self { SymError::Wire(e) }
}

impl std::fmt::Display for SymError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SymError::Wire(e) => write!(f, "{e}"),
            SymError::Cycle => f.write_str("symbol reference cycle"),
            SymError::Ambiguous => f.write_str("ambiguous short symbol"),
            SymError::Collision => f.write_str("two symbol nodes share one digest"),
            SymError::Missing => f.write_str("reference to a missing symbol"),
            SymError::Unnamed => f.write_str("identity with a process-local part"),
            SymError::NotCanonical(what) => write!(f, "non-canonical symbol: {what}"),
        }
    }
}

/// A definition's portable identity bytes, as the identity layer writes them.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct DefBytes(pub Arc<[u8]>);

/// A monomorphic structural type, compared by its canonical encoding.
#[derive(Clone, Debug)]
pub struct TyBytes(pub TypeBytes);

#[derive(Clone)]
pub struct TypeBytes(TypeStorage);

impl std::fmt::Debug for TypeBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { std::fmt::Debug::fmt(&**self, f) }
}

#[derive(Clone)]
enum TypeStorage {
    Flat(Arc<[u8]>),
    Shared(Arc<TypeTable>, usize),
    // A typed reader of a spilled symbol can outlive the symbol arena.
    // Keep the mapping, not a second copy of every instantiated type.
    Mapped { file: Arc<crate::pack::Bytes>, start: u32, end: u32, first: u8 },
}

/// A joined wave packs the literal portions of its types together.
/// Splice the shared paths into the output at their literal offsets.
/// Only typed queries need to reconstruct a contiguous spelling.
#[derive(Default)]
struct TypeTable {
    literals: Vec<u8>,
    paths: Vec<(usize, Arc<[u8]>)>,
    types: Vec<TypeRange>,
}

struct TypeRange {
    literal: usize,
    path: usize,
    expanded: std::sync::OnceLock<Box<[u8]>>,
}

impl TypeTable {
    fn append(&self, i: usize, out: &mut Vec<u8>) {
        let ty = &self.types[i];
        let (end, paths) = self.types.get(i + 1).map_or((self.literals.len(), self.paths.len()), |next| (next.literal, next.path));
        let mut start = ty.literal;
        for (at, path) in &self.paths[ty.path..paths] {
            out.extend_from_slice(&self.literals[start..*at]);
            out.extend_from_slice(path);
            start = *at;
        }
        out.extend_from_slice(&self.literals[start..end]);
    }

    fn insert(&mut self, bytes: &[u8], paths: &super::pool_identity::DefPaths) -> Option<usize> {
        struct Split<'a> {
            paths: &'a super::pool_identity::DefPaths,
            table: &'a mut TypeTable,
            start: usize,
        }
        impl super::image::TypeVisitor for Split<'_> {
            fn definition(&mut self, d: &mut super::D) -> Option<()> {
                let path = d.bytes()?;
                let shared = self.paths.shared(path)?;
                self.table.literals.extend_from_slice(&d.b[self.start..d.p - path.len()]);
                self.table.paths.push((self.table.literals.len(), shared));
                self.start = d.p;
                Some(())
            }
            fn file(&mut self, d: &mut super::D) -> Option<()> { d.take(32).map(|_| ()) }
        }
        let range = TypeRange { literal: self.literals.len(), path: self.paths.len(), expanded: Default::default() };
        let mut d = super::D { b: bytes, p: 0 };
        let mut split = Split { paths, table: self, start: 0 };
        if super::image::skip_ty(&mut d, 0, &mut split).is_none() || d.p != bytes.len() || split.start == 0 {
            self.literals.truncate(range.literal);
            self.paths.truncate(range.path);
            return None;
        }
        let start = split.start;
        self.literals.extend_from_slice(&bytes[start..]);
        self.types.push(range);
        Some(self.types.len() - 1)
    }
}

impl From<Vec<u8>> for TypeBytes {
    fn from(bytes: Vec<u8>) -> Self { Self(TypeStorage::Flat(bytes.into())) }
}

impl From<&[u8]> for TypeBytes {
    fn from(bytes: &[u8]) -> Self { Self(TypeStorage::Flat(bytes.into())) }
}

impl std::ops::Deref for TypeBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match &self.0 {
            TypeStorage::Flat(bytes) => bytes,
            TypeStorage::Mapped { file, start, end, .. } => &file[*start as usize..*end as usize],
            TypeStorage::Shared(table, i) => table.types[*i].expanded.get_or_init(|| {
                let mut out = Vec::new();
                table.append(*i, &mut out);
                out.into()
            }),
        }
    }
}

impl PartialEq for TyBytes {
    fn eq(&self, other: &Self) -> bool { *self.0 == *other.0 }
}
impl Eq for TyBytes {}
impl std::hash::Hash for TyBytes {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) { std::hash::Hash::hash(&*self.0, state); }
}
impl PartialOrd for TyBytes {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> { Some(self.cmp(other)) }
}
impl Ord for TyBytes {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering { self.0.cmp(&other.0) }
}

impl TyBytes {
    fn write(&self, out: &mut Vec<u8>) {
        match &self.0.0 {
            TypeStorage::Flat(_) | TypeStorage::Mapped { .. } => put_bytes(out, &self.0),
            TypeStorage::Shared(table, i) => {
                let at = out.len();
                put_u64(out, 0);
                table.append(*i, out);
                let len = (out.len() - at - 8) as u64;
                out[at..at + 8].copy_from_slice(&len.to_le_bytes());
            }
        }
    }

    fn first(&self) -> Option<&u8> {
        match &self.0.0 {
            TypeStorage::Flat(bytes) => bytes.first(),
            TypeStorage::Mapped { first, .. } => Some(first),
            TypeStorage::Shared(table, i) => table.literals.get(table.types[*i].literal),
        }
    }
}

/// A const argument's value: a typed scalar keeps its width and sign.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum ValTree {
    Leaf { size: u8, signed: bool, bits: u128 },
    Branch(Vec<ValTree>),
}

/// One ordered generic argument of an instance.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Arg {
    Ty(TyBytes),
    Const { ty: TyBytes, value: Box<ValTree> },
}

/// A node of one arena (an index: never written as an identity, only as a dictionary position).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct SymRef(u32);

impl SymRef {
    pub fn index(self) -> usize { self.0 as usize }
}

/// Why a fn was reified: absent for a plain fn item, else as a fn pointer or a vtable entry.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum ReifyReason { Absent = 0, FnPtr = 1, Vtable = 2 }

/// What a lookup alias rewrote: an instance folded onto an equal one, or a constructor call
/// (a tuple struct's, an enum variant's) onto its constructor glue.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum AliasKind { MonoFold = 1, TupleCtor = 2, VariantCtor = 3 }

/// What an identity-only symbol stands for: a runtime routine, a foreign or host-provided symbol,
/// a panic site. None needs a thunk or code of the pool.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum SymbolicKind { Runtime = 1, Foreign = 2, Provided = 3, Site = 4 }

/// Where a closure or coroutine sits in its owner: the owner's closure ordinal with the
/// expression's text fingerprint, or (a body with no ordinal: an edit's file version, an async
/// body) the validated file revision and expression with that fingerprint.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum OwnerPlace {
    Ordinal { ordinal: u32, fingerprint: u64 },
    InFile(Box<InFilePlace>),
}

/// A place by file revision and expression.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct InFilePlace { pub file: Digest32, pub expr: u32, pub fingerprint: u64 }

/// One field or element a drop plan drops: at `off`, by `callee` (a child plan or unplanned drop
/// glue), `count` times `stride` apart, through an aligned temporary of `packed_copy`'s size and
/// alignment for a packed field.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct DropStep {
    pub off: u32,
    pub callee: SymRef,
    pub may_unwind: bool,
    pub packed_copy: Option<(u32, u32)>,
    pub count: u32,
    pub stride: u32,
}

/// The `Drop::drop` a plan calls first (an instance) and whether it may unwind.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct UserDrop {
    pub key: SymRef,
    pub may_unwind: bool,
}

/// An enum's tag: its offset, width in bytes and sign.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct TagAt {
    pub off: u32,
    pub bytes: u8,
    pub signed: bool,
}

/// What a drop plan drops after its user drop (lower/drop_plan.rs `DropPlan`, by structure).
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum DropShape {
    Flat(Vec<DropStep>),
    /// variants with a step by tag value, ascending
    Direct { tag: TagAt, variants: Vec<(u128, Vec<DropStep>)> },
    NicheUntaggedOnly { tag: TagAt, start: u128, span: u128, steps: Vec<DropStep> },
    /// niche-tagged variants by their offset from the niche start, ascending
    NicheGeneral { tag: TagAt, start: u128, span: u128, untagged: Vec<DropStep>, niche: Vec<(u32, Vec<DropStep>)> },
}

/// What a coroutine saves across its awaits: the size and alignment of the area, the digest of its
/// states and saved values, and the digest of the coroutine's type.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct CoroFrame { pub size: u32, pub align: u32, pub shape: Digest32, pub ty: Digest32 }

/// A canonical drop plan: its `Drop::drop`, if any, and what it drops after that.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct DropPlanNode { pub user_drop: Option<UserDrop>, pub shape: DropShape }

/// A coroutine body: its owner, place and captures as a closure's, and its frame.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct CoroutineNode { pub owner: SymRef, pub place: OwnerPlace, pub captures: Vec<TyBytes>, pub frame: CoroFrame }

/// One symbol node. Each variant is one tag ([`Node::tag`]). An arena holds one for every symbol,
/// so what only rare kinds need is boxed.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Node {
    /// a post-normalization instance: its definition and ordered arguments
    Instance { def: DefBytes, args: Vec<Arg> },
    VTableShim { def: DefBytes, args: Vec<Arg> },
    ReifyShim { def: DefBytes, reason: ReifyReason, args: Vec<Arg> },
    FnPtrShim { def: DefBytes, fn_ptr: Box<TyBytes>, args: Vec<Arg> },
    ClosureOnceShim { call_once: DefBytes, closure: DefBytes, track_caller: bool, args: Vec<Arg> },
    FnPtrAsPtrShim { def: DefBytes, fn_ptr: Box<TyBytes>, args: Vec<Arg> },
    FnPtrFromPtrShim { def: DefBytes, fn_ptr: Box<TyBytes>, args: Vec<Arg> },
    /// a type's own drop in place
    DropGlue { ty: TyBytes },
    CloneGlue { ty: TyBytes },
    /// a tuple struct's or variant's constructor as a fn value: its variant and fn pointer type
    CtorGlue { variant: u32, fn_ptr: TyBytes },
    /// a canonical drop plan by its structure (never its run-local plan index)
    DropPlan(Box<DropPlanNode>),
    /// a closure body: its owner (any code identity, nested layers included), its place there and
    /// its captures' types in order (its environment's layout)
    Closure { owner: SymRef, place: OwnerPlace, captures: Vec<TyBytes> },
    /// a coroutine body (an async block, an async fn's body): as a closure, with its frame
    Coroutine(Box<CoroutineNode>),
    /// an owner with no code or slot of its own (a const's body, an item holding only closures):
    /// its identity, and its own owner when it is nested
    Detached { def: DefBytes, args: Vec<Arg>, parent: Option<SymRef> },
    /// the Plain twin of `base`: noalias facts withheld, calls redirected to twins
    Plain { base: SymRef },
    /// the sandboxed twin of `base` under a confinement policy and its transforms
    Sandbox { base: SymRef, policy: Digest32, transforms: u64 },
    /// the constant-evaluation twin of `base`: baseline only, never normal optimized code
    Ctfe { base: SymRef },
    /// a lookup name (`def` with `args`) that resolves to `target`
    Alias { kind: AliasKind, def: DefBytes, args: Vec<Arg>, target: SymRef },
    /// an identity-only symbol
    Symbolic { kind: SymbolicKind, name: Box<[u8]> },
}

const _: () = assert!(std::mem::size_of::<Node>() <= 64);

/// The wire tag of each node kind (`Identity::tag`). Zero is never a tag.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u16)]
pub enum SymTag {
    Instance = 1,
    VTableShim = 2,
    ReifyShim = 3,
    FnPtrShim = 4,
    ClosureOnceShim = 5,
    FnPtrAsPtrShim = 6,
    FnPtrFromPtrShim = 7,
    DropGlue = 8,
    CloneGlue = 9,
    CtorGlue = 10,
    DropPlan = 11,
    Closure = 12,
    Coroutine = 13,
    Detached = 14,
    Plain = 15,
    Sandbox = 16,
    Ctfe = 17,
    Alias = Identity::ALIAS,
    Symbolic = 19,
}

impl SymTag {
    pub const ALL: [SymTag; 19] = [SymTag::Instance, SymTag::VTableShim, SymTag::ReifyShim, SymTag::FnPtrShim, SymTag::ClosureOnceShim,
        SymTag::FnPtrAsPtrShim, SymTag::FnPtrFromPtrShim, SymTag::DropGlue, SymTag::CloneGlue, SymTag::CtorGlue, SymTag::DropPlan,
        SymTag::Closure, SymTag::Coroutine, SymTag::Detached, SymTag::Plain, SymTag::Sandbox, SymTag::Ctfe, SymTag::Alias, SymTag::Symbolic];

    pub fn from_u16(v: u16) -> Result<SymTag, SymError> {
        SymTag::ALL.iter().copied().find(|t| *t as u16 == v).ok_or(SymError::Wire(WireError::UnknownTag { field: "symbol tag", tag: v as u64 }))
    }

    pub(crate) fn mode(self) -> LoweringMode {
        match self {
            Self::Plain => LoweringMode::Plain,
            Self::Sandbox => LoweringMode::Sandbox,
            Self::Ctfe => LoweringMode::Ctfe,
            _ => LoweringMode::Normal,
        }
    }

    /// An instance, glue or a shim: none of their fields refers to another symbol of the arena.
    pub(crate) fn is_leaf(self) -> bool {
        matches!(self, Self::Instance | Self::VTableShim | Self::ReifyShim | Self::FnPtrShim | Self::ClosureOnceShim
            | Self::FnPtrAsPtrShim | Self::FnPtrFromPtrShim | Self::DropGlue | Self::CloneGlue | Self::CtorGlue)
    }

    fn is_owner(self) -> bool {
        matches!(self, Self::Instance | Self::Closure | Self::Coroutine | Self::Detached)
    }

    fn is_twin(self) -> bool {
        matches!(self, Self::Plain | Self::Sandbox | Self::Ctfe)
    }

    pub(crate) fn has_code(self) -> bool {
        !matches!(self, Self::Alias | Self::Detached | Self::Symbolic)
    }
}

impl Node {
    pub(crate) fn fn_ptr_arg(&self) -> bool {
        let (Self::Instance { args, .. } | Self::Alias { args, .. }) = self else { return false };
        matches!(&args[..], [Arg::Ty(t)] if t.first() == Some(&super::TY_FN_PTR))
    }

    pub fn tag(&self) -> SymTag {
        match self {
            Node::Instance { .. } => SymTag::Instance,
            Node::VTableShim { .. } => SymTag::VTableShim,
            Node::ReifyShim { .. } => SymTag::ReifyShim,
            Node::FnPtrShim { .. } => SymTag::FnPtrShim,
            Node::ClosureOnceShim { .. } => SymTag::ClosureOnceShim,
            Node::FnPtrAsPtrShim { .. } => SymTag::FnPtrAsPtrShim,
            Node::FnPtrFromPtrShim { .. } => SymTag::FnPtrFromPtrShim,
            Node::DropGlue { .. } => SymTag::DropGlue,
            Node::CloneGlue { .. } => SymTag::CloneGlue,
            Node::CtorGlue { .. } => SymTag::CtorGlue,
            Node::DropPlan(_) => SymTag::DropPlan,
            Node::Closure { .. } => SymTag::Closure,
            Node::Coroutine(_) => SymTag::Coroutine,
            Node::Detached { .. } => SymTag::Detached,
            Node::Plain { .. } => SymTag::Plain,
            Node::Sandbox { .. } => SymTag::Sandbox,
            Node::Ctfe { .. } => SymTag::Ctfe,
            Node::Alias { .. } => SymTag::Alias,
            Node::Symbolic { .. } => SymTag::Symbolic,
        }
    }

    /// How code of this symbol is lowered: a twin's mode, else normal.
    pub fn mode(&self) -> LoweringMode { self.tag().mode() }

    /// Whether code of the pool can implement it (an alias names other code, a detached owner and an
    /// identity-only symbol have none).
    pub fn has_code(&self) -> bool { self.tag().has_code() }

    /// The owner, the place there and the captures of a closure or coroutine.
    pub(crate) fn closure(&self) -> Option<(SymRef, &OwnerPlace, &[TyBytes])> {
        match self {
            Node::Closure { owner, place, captures } => Some((*owner, place, captures)),
            Node::Coroutine(c) => Some((c.owner, &c.place, &c.captures)),
            _ => None,
        }
    }

    /// Its child references in canonical order.
    pub fn children(&self) -> Vec<SymRef> {
        fn steps(out: &mut Vec<SymRef>, s: &[DropStep]) { out.extend(s.iter().map(|s| s.callee)); }
        let mut out = Vec::new();
        match self {
            Node::DropPlan(plan) => {
                let DropPlanNode { user_drop, shape } = &**plan;
                out.extend(user_drop.iter().map(|u| u.key));
                match shape {
                    DropShape::Flat(s) | DropShape::NicheUntaggedOnly { steps: s, .. } => steps(&mut out, s),
                    DropShape::Direct { variants, .. } => variants.iter().for_each(|(_, s)| steps(&mut out, s)),
                    DropShape::NicheGeneral { untagged, niche, .. } => {
                        steps(&mut out, untagged);
                        niche.iter().for_each(|(_, s)| steps(&mut out, s));
                    }
                }
            }
            Node::Closure { owner, .. } => out.push(*owner),
            Node::Coroutine(c) => out.push(c.owner),
            Node::Detached { parent, .. } => out.extend(*parent),
            Node::Plain { base } | Node::Sandbox { base, .. } | Node::Ctfe { base } => out.push(*base),
            Node::Alias { target, .. } => out.push(*target),
            _ => {}
        }
        out
    }
}

/// A dependency's target as a certificate names it (Codex §1.2, identity-only dependencies).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub enum DepTarget {
    /// code the dependency calls, takes the address of or keeps a call to
    Code(Digest32),
    /// a callee only copied (inlined) or asked for facts: no executable code or thunk needed
    InlineOnly(Digest32),
    /// an identity-only symbol (a runtime routine, a foreign symbol, a panic site)
    Symbolic(Digest32),
    /// the certified function itself (an inlined recursive call)
    SelfRef,
    /// a dependency that could not be named: never certifies a hit
    Unknown,
}

impl DepTarget {
    /// Whether a fact about it can stand in a certificate.
    pub fn certifies(&self) -> bool {
        !matches!(self, DepTarget::Unknown)
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        let (tag, d) = match self {
            DepTarget::Code(d) => (1u8, Some(d)),
            DepTarget::InlineOnly(d) => (2, Some(d)),
            DepTarget::Symbolic(d) => (3, Some(d)),
            DepTarget::SelfRef => (4, None),
            DepTarget::Unknown => (5, None),
        };
        out.push(tag);
        if let Some(d) = d { out.extend_from_slice(&d.0); }
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<DepTarget, SymError> {
        let tag = r.u8()?;
        let digest = |r: &mut WireReader<'_>| -> Result<Digest32, SymError> {
            let d = Digest32(r.array()?);
            if d.is_zero() { return Err(SymError::NotCanonical("zero dependency symbol")); }
            Ok(d)
        };
        Ok(match tag {
            1 => DepTarget::Code(digest(r)?),
            2 => DepTarget::InlineOnly(digest(r)?),
            3 => DepTarget::Symbolic(digest(r)?),
            4 => DepTarget::SelfRef,
            5 => DepTarget::Unknown,
            tag => return Err(WireError::UnknownTag { field: "dependency target", tag: tag as u64 }.into()),
        })
    }
}

// ------------------------------------------------------------ encoding

fn put_u16(o: &mut Vec<u8>, v: u16) { o.extend_from_slice(&v.to_le_bytes()); }
fn put_u32(o: &mut Vec<u8>, v: u32) { o.extend_from_slice(&v.to_le_bytes()); }
fn put_u64(o: &mut Vec<u8>, v: u64) { o.extend_from_slice(&v.to_le_bytes()); }
fn put_u128(o: &mut Vec<u8>, v: u128) { o.extend_from_slice(&v.to_le_bytes()); }
fn put_bool(o: &mut Vec<u8>, v: bool) { o.push(v as u8); }
fn put_bytes(o: &mut Vec<u8>, b: &[u8]) {
    put_u64(o, b.len() as u64);
    o.extend_from_slice(b);
}
fn put_len(o: &mut Vec<u8>, n: usize) { put_u32(o, n as u32); }

fn get_bool(r: &mut WireReader<'_>) -> Result<bool, SymError> {
    match r.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(SymError::NotCanonical("bool")),
    }
}
fn get_u128(r: &mut WireReader<'_>) -> Result<u128, SymError> { Ok(u128::from_le_bytes(r.array()?)) }
fn get_bytes<'a, T: From<&'a [u8]>>(r: &mut WireReader<'a>, what: &'static str) -> Result<T, SymError> {
    let n = relax_pool_wire::to_usize(r.u64()?, what)?;
    let b = r.take(n)?;
    if b.is_empty() { return Err(SymError::NotCanonical(what)); }
    Ok(b.into())
}
/// A count of items each at least `min` bytes long: refused before anything is reserved when the
/// input cannot hold them.
fn get_len(r: &mut WireReader<'_>, min: usize) -> Result<usize, SymError> {
    let n = r.u32()? as usize;
    if n.saturating_mul(min.max(1)) > r.remaining() { return Err(WireError::Truncated { at: r.position(), need: n.saturating_mul(min.max(1)) }.into()); }
    Ok(n)
}

fn put_valtree(o: &mut Vec<u8>, v: &ValTree) {
    match v {
        ValTree::Leaf { size, signed, bits } => {
            o.push(0);
            o.push(*size);
            put_bool(o, *signed);
            put_u128(o, *bits);
        }
        ValTree::Branch(fields) => {
            o.push(1);
            put_len(o, fields.len());
            fields.iter().for_each(|f| put_valtree(o, f));
        }
    }
}

fn check_leaf(size: u8, bits: u128) -> Result<(), SymError> {
    if !matches!(size, 1 | 2 | 4 | 8 | 16) { return Err(SymError::NotCanonical("scalar width")); }
    if size < 16 && bits >> (size as u32 * 8) != 0 { return Err(SymError::NotCanonical("scalar bits beyond its width")); }
    Ok(())
}

fn get_valtree(r: &mut WireReader<'_>, depth: u32) -> Result<ValTree, SymError> {
    if depth > MAX_DEPTH { return Err(WireError::Invalid { field: "value tree depth" }.into()); }
    match r.u8()? {
        0 => {
            let (size, signed, bits) = (r.u8()?, get_bool(r)?, get_u128(r)?);
            check_leaf(size, bits)?;
            Ok(ValTree::Leaf { size, signed, bits })
        }
        1 => {
            let n = get_len(r, 1)?;
            let mut fields = Vec::with_capacity(n);
            for _ in 0..n { fields.push(get_valtree(r, depth + 1)?); }
            Ok(ValTree::Branch(fields))
        }
        tag => Err(WireError::UnknownTag { field: "value tree", tag: tag as u64 }.into()),
    }
}

fn check_valtree(v: &ValTree, depth: u32) -> Result<(), SymError> {
    if depth > MAX_DEPTH { return Err(WireError::Invalid { field: "value tree depth" }.into()); }
    match v {
        ValTree::Leaf { size, bits, .. } => check_leaf(*size, *bits),
        ValTree::Branch(f) => f.iter().try_for_each(|v| check_valtree(v, depth + 1)),
    }
}

fn put_args(o: &mut Vec<u8>, args: &[Arg]) {
    put_len(o, args.len());
    for a in args {
        match a {
            Arg::Ty(t) => {
                o.push(0);
                t.write(o);
            }
            Arg::Const { ty, value } => {
                o.push(1);
                ty.write(o);
                put_valtree(o, value);
            }
        }
    }
}

fn get_ty(r: &mut WireReader<'_>, file: Option<&Arc<crate::pack::Bytes>>) -> Result<TyBytes, SymError> {
    let bytes: &[u8] = get_bytes(r, "type")?;
    if let Some(file) = file {
        // Only a private wave passes its own backing file. The last row
        // can extend past the 32-bit range of the dictionary offsets.
        let start = bytes.as_ptr() as usize - file.as_ptr() as usize;
        if let Ok(end) = u32::try_from(start + bytes.len()) {
            return Ok(TyBytes(TypeBytes(TypeStorage::Mapped {
                file: file.clone(), start: start as u32, end, first: bytes[0],
            })));
        }
    }
    Ok(TyBytes(bytes.into()))
}

fn get_args(r: &mut WireReader<'_>, file: Option<&Arc<crate::pack::Bytes>>) -> Result<Vec<Arg>, SymError> {
    let n = get_len(r, 10)?;
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        v.push(match r.u8()? {
            0 => Arg::Ty(get_ty(r, file)?),
            1 => Arg::Const { ty: get_ty(r, file)?, value: Box::new(get_valtree(r, 0)?) },
            tag => return Err(WireError::UnknownTag { field: "generic argument", tag: tag as u64 }.into()),
        });
    }
    Ok(v)
}

fn put_place(o: &mut Vec<u8>, p: &OwnerPlace) {
    match p {
        OwnerPlace::Ordinal { ordinal, fingerprint } => {
            o.push(0);
            put_u32(o, *ordinal);
            put_u64(o, *fingerprint);
        }
        OwnerPlace::InFile(p) => {
            o.push(1);
            o.extend_from_slice(&p.file.0);
            put_u32(o, p.expr);
            put_u64(o, p.fingerprint);
        }
    }
}

fn get_place(r: &mut WireReader<'_>) -> Result<OwnerPlace, SymError> {
    Ok(match r.u8()? {
        0 => OwnerPlace::Ordinal { ordinal: r.u32()?, fingerprint: r.u64()? },
        1 => {
            let file = Digest32(r.array()?);
            if file.is_zero() { return Err(SymError::NotCanonical("zero file revision")); }
            OwnerPlace::InFile(Box::new(InFilePlace { file, expr: r.u32()?, fingerprint: r.u64()? }))
        }
        tag => return Err(WireError::UnknownTag { field: "owner place", tag: tag as u64 }.into()),
    })
}

fn put_tys(o: &mut Vec<u8>, tys: &[TyBytes]) {
    put_len(o, tys.len());
    tys.iter().for_each(|t| t.write(o));
}

fn get_tys(r: &mut WireReader<'_>, file: Option<&Arc<crate::pack::Bytes>>) -> Result<Vec<TyBytes>, SymError> {
    let n = get_len(r, 9)?;
    let mut v = Vec::with_capacity(n);
    for _ in 0..n { v.push(get_ty(r, file)?); }
    Ok(v)
}

fn put_tag_at(o: &mut Vec<u8>, t: &TagAt) {
    put_u32(o, t.off);
    o.push(t.bytes);
    put_bool(o, t.signed);
}

fn get_tag_at(r: &mut WireReader<'_>) -> Result<TagAt, SymError> {
    let t = TagAt { off: r.u32()?, bytes: r.u8()?, signed: get_bool(r)? };
    if !matches!(t.bytes, 1 | 2 | 4 | 8) { return Err(SymError::NotCanonical("tag width")); }
    Ok(t)
}

/// How a child is written: embedded (expanded), by dictionary index, or by its symbol (hashed).
type ChildOut<'c> = dyn FnMut(&mut Vec<u8>, SymRef) + 'c;
/// How a child is read back into the arena.
type ChildIn<'c> = dyn FnMut(&mut WireReader<'_>) -> Result<SymRef, SymError> + 'c;

fn put_steps(o: &mut Vec<u8>, steps: &[DropStep], child: &mut ChildOut<'_>) {
    put_len(o, steps.len());
    for s in steps {
        put_u32(o, s.off);
        child(o, s.callee);
        put_bool(o, s.may_unwind);
        match s.packed_copy {
            None => o.push(0),
            Some((size, align)) => {
                o.push(1);
                put_u32(o, size);
                put_u32(o, align);
            }
        }
        put_u32(o, s.count);
        put_u32(o, s.stride);
    }
}

fn get_steps(r: &mut WireReader<'_>, child: &mut ChildIn<'_>) -> Result<Vec<DropStep>, SymError> {
    // Without the callee, which an archive's node keeps apart.
    let n = get_len(r, 14)?;
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        let off = r.u32()?;
        let callee = child(r)?;
        let may_unwind = get_bool(r)?;
        let packed_copy = match r.u8()? {
            0 => None,
            1 => Some((r.u32()?, r.u32()?)),
            tag => return Err(WireError::UnknownTag { field: "packed copy", tag: tag as u64 }.into()),
        };
        v.push(DropStep { off, callee, may_unwind, packed_copy, count: r.u32()?, stride: r.u32()? });
    }
    Ok(v)
}

/// A node's body (everything after its tag and crate) with children written by `child`.
fn put_body(o: &mut Vec<u8>, node: &Node, child: &mut ChildOut<'_>) {
    match node {
        Node::Instance { def, args } | Node::VTableShim { def, args } => {
            put_bytes(o, &def.0);
            put_args(o, args);
        }
        Node::ReifyShim { def, reason, args } => {
            put_bytes(o, &def.0);
            o.push(*reason as u8);
            put_args(o, args);
        }
        Node::FnPtrShim { def, fn_ptr, args } | Node::FnPtrAsPtrShim { def, fn_ptr, args } | Node::FnPtrFromPtrShim { def, fn_ptr, args } => {
            put_bytes(o, &def.0);
            fn_ptr.write(o);
            put_args(o, args);
        }
        Node::ClosureOnceShim { call_once, closure, track_caller, args } => {
            put_bytes(o, &call_once.0);
            put_bytes(o, &closure.0);
            put_bool(o, *track_caller);
            put_args(o, args);
        }
        Node::DropGlue { ty } | Node::CloneGlue { ty } => ty.write(o),
        Node::CtorGlue { variant, fn_ptr } => {
            put_u32(o, *variant);
            fn_ptr.write(o);
        }
        Node::DropPlan(plan) => {
            let DropPlanNode { user_drop, shape } = &**plan;
            match user_drop {
                None => o.push(0),
                Some(u) => {
                    o.push(1);
                    child(o, u.key);
                    put_bool(o, u.may_unwind);
                }
            }
            match shape {
                DropShape::Flat(steps) => {
                    o.push(0);
                    put_steps(o, steps, child);
                }
                DropShape::Direct { tag, variants } => {
                    o.push(1);
                    put_tag_at(o, tag);
                    put_len(o, variants.len());
                    for (t, steps) in variants {
                        put_u128(o, *t);
                        put_steps(o, steps, child);
                    }
                }
                DropShape::NicheUntaggedOnly { tag, start, span, steps } => {
                    o.push(2);
                    put_tag_at(o, tag);
                    put_u128(o, *start);
                    put_u128(o, *span);
                    put_steps(o, steps, child);
                }
                DropShape::NicheGeneral { tag, start, span, untagged, niche } => {
                    o.push(3);
                    put_tag_at(o, tag);
                    put_u128(o, *start);
                    put_u128(o, *span);
                    put_steps(o, untagged, child);
                    put_len(o, niche.len());
                    for (v, steps) in niche {
                        put_u32(o, *v);
                        put_steps(o, steps, child);
                    }
                }
            }
        }
        Node::Closure { owner, place, captures } => {
            child(o, *owner);
            put_place(o, place);
            put_tys(o, captures);
        }
        Node::Coroutine(c) => {
            let CoroutineNode { owner, place, captures, frame } = &**c;
            child(o, *owner);
            put_place(o, place);
            put_tys(o, captures);
            put_u32(o, frame.size);
            put_u32(o, frame.align);
            o.extend_from_slice(&frame.shape.0);
            o.extend_from_slice(&frame.ty.0);
        }
        Node::Detached { def, args, parent } => {
            put_bytes(o, &def.0);
            put_args(o, args);
            match parent {
                None => o.push(0),
                Some(p) => {
                    o.push(1);
                    child(o, *p);
                }
            }
        }
        Node::Plain { base } | Node::Ctfe { base } => child(o, *base),
        Node::Sandbox { base, policy, transforms } => {
            child(o, *base);
            o.extend_from_slice(&policy.0);
            put_u64(o, *transforms);
        }
        Node::Alias { kind, def, args, target } => {
            o.push(*kind as u8);
            put_bytes(o, &def.0);
            put_args(o, args);
            child(o, *target);
        }
        Node::Symbolic { kind, name } => {
            o.push(*kind as u8);
            put_bytes(o, name);
        }
    }
}

fn get_body(tag: SymTag, r: &mut WireReader<'_>, file: Option<&Arc<crate::pack::Bytes>>, child: &mut ChildIn<'_>) -> Result<Node, SymError> {
    let def = |r: &mut WireReader<'_>| get_bytes(r, "definition").map(DefBytes);
    let ty = |r: &mut WireReader<'_>| get_ty(r, file);
    Ok(match tag {
        SymTag::Instance => Node::Instance { def: def(r)?, args: get_args(r, file)? },
        SymTag::VTableShim => Node::VTableShim { def: def(r)?, args: get_args(r, file)? },
        SymTag::ReifyShim => {
            let def = def(r)?;
            let reason = match r.u8()? {
                0 => ReifyReason::Absent,
                1 => ReifyReason::FnPtr,
                2 => ReifyReason::Vtable,
                tag => return Err(WireError::UnknownTag { field: "reify reason", tag: tag as u64 }.into()),
            };
            Node::ReifyShim { def, reason, args: get_args(r, file)? }
        }
        SymTag::FnPtrShim => Node::FnPtrShim { def: def(r)?, fn_ptr: Box::new(ty(r)?), args: get_args(r, file)? },
        SymTag::FnPtrAsPtrShim => Node::FnPtrAsPtrShim { def: def(r)?, fn_ptr: Box::new(ty(r)?), args: get_args(r, file)? },
        SymTag::FnPtrFromPtrShim => Node::FnPtrFromPtrShim { def: def(r)?, fn_ptr: Box::new(ty(r)?), args: get_args(r, file)? },
        SymTag::ClosureOnceShim => Node::ClosureOnceShim { call_once: def(r)?, closure: def(r)?, track_caller: get_bool(r)?, args: get_args(r, file)? },
        SymTag::DropGlue => Node::DropGlue { ty: ty(r)? },
        SymTag::CloneGlue => Node::CloneGlue { ty: ty(r)? },
        SymTag::CtorGlue => Node::CtorGlue { variant: r.u32()?, fn_ptr: ty(r)? },
        SymTag::DropPlan => {
            let user_drop = match r.u8()? {
                0 => None,
                1 => Some(UserDrop { key: child(r)?, may_unwind: get_bool(r)? }),
                tag => return Err(WireError::UnknownTag { field: "user drop", tag: tag as u64 }.into()),
            };
            let shape = match r.u8()? {
                0 => DropShape::Flat(get_steps(r, child)?),
                1 => {
                    let tag = get_tag_at(r)?;
                    let n = get_len(r, 20)?;
                    let mut variants = Vec::with_capacity(n);
                    for _ in 0..n { variants.push((get_u128(r)?, get_steps(r, child)?)); }
                    DropShape::Direct { tag, variants }
                }
                2 => DropShape::NicheUntaggedOnly { tag: get_tag_at(r)?, start: get_u128(r)?, span: get_u128(r)?, steps: get_steps(r, child)? },
                3 => {
                    let (tag, start, span) = (get_tag_at(r)?, get_u128(r)?, get_u128(r)?);
                    let untagged = get_steps(r, child)?;
                    let n = get_len(r, 8)?;
                    let mut niche = Vec::with_capacity(n);
                    for _ in 0..n { niche.push((r.u32()?, get_steps(r, child)?)); }
                    DropShape::NicheGeneral { tag, start, span, untagged, niche }
                }
                tag => return Err(WireError::UnknownTag { field: "drop shape", tag: tag as u64 }.into()),
            };
            Node::DropPlan(Box::new(DropPlanNode { user_drop, shape }))
        }
        SymTag::Closure => Node::Closure { owner: child(r)?, place: get_place(r)?, captures: get_tys(r, file)? },
        SymTag::Coroutine => Node::Coroutine(Box::new(CoroutineNode { owner: child(r)?, place: get_place(r)?, captures: get_tys(r, file)?,
            frame: CoroFrame { size: r.u32()?, align: r.u32()?, shape: Digest32(r.array()?), ty: Digest32(r.array()?) } })),
        SymTag::Detached => {
            let (def, args) = (def(r)?, get_args(r, file)?);
            let parent = match r.u8()? {
                0 => None,
                1 => Some(child(r)?),
                tag => return Err(WireError::UnknownTag { field: "detached parent", tag: tag as u64 }.into()),
            };
            Node::Detached { def, args, parent }
        }
        SymTag::Plain => Node::Plain { base: child(r)? },
        SymTag::Ctfe => Node::Ctfe { base: child(r)? },
        SymTag::Sandbox => Node::Sandbox { base: child(r)?, policy: Digest32(r.array()?), transforms: r.u64()? },
        SymTag::Alias => {
            let kind = match r.u8()? {
                1 => AliasKind::MonoFold,
                2 => AliasKind::TupleCtor,
                3 => AliasKind::VariantCtor,
                tag => return Err(WireError::UnknownTag { field: "alias kind", tag: tag as u64 }.into()),
            };
            Node::Alias { kind, def: def(r)?, args: get_args(r, file)?, target: child(r)? }
        }
        SymTag::Symbolic => {
            let kind = match r.u8()? {
                1 => SymbolicKind::Runtime,
                2 => SymbolicKind::Foreign,
                3 => SymbolicKind::Provided,
                4 => SymbolicKind::Site,
                tag => return Err(WireError::UnknownTag { field: "symbolic kind", tag: tag as u64 }.into()),
            };
            Node::Symbolic { kind, name: get_bytes(r, "symbolic name")? }
        }
    })
}

/// Backfill the length so even nested identities need only one buffer.
fn put_node(o: &mut Vec<u8>, krate: &Digest32, node: &Node, child: &mut ChildOut<'_>) {
    put_row(o, krate, node.tag(), |o| put_body(o, node, child));
}

fn put_row(o: &mut Vec<u8>, krate: &Digest32, tag: SymTag, body: impl FnOnce(&mut Vec<u8>)) {
    put_u16(o, tag as u16);
    o.extend_from_slice(&krate.0);
    put_u64(o, 0);
    let start = o.len();
    body(o);
    let len = (o.len() - start) as u64;
    o[start - 8..start].copy_from_slice(&len.to_le_bytes());
}

fn get_head(r: &mut WireReader<'_>) -> Result<(SymTag, Digest32, usize), SymError> {
    let tag = SymTag::from_u16(r.u16()?)?;
    let krate = Digest32(r.array()?);
    let len = relax_pool_wire::to_usize(r.u64()?, "symbol body length")?;
    if len > r.remaining() { return Err(WireError::Truncated { at: r.position(), need: len }.into()); }
    Ok((tag, krate, len))
}

/// The crate of a [`SymArena::archive_node`] with `children` children.
pub(super) fn archive_crate(bytes: &[u8], children: usize) -> Result<Digest32, SymError> {
    let mut r = WireReader::new(bytes);
    // The gaps end where the high bit is clear.
    for _ in 0..children { while r.u8()? >= 0x80 {} }
    r.u16()?;
    Ok(Digest32(r.array()?))
}

/// The body bytes before each of a [`SymArena::archive_node`]'s `children` children.
fn archive_gaps(r: &mut WireReader<'_>, children: usize) -> Result<Vec<usize>, SymError> {
    let mut gaps = Vec::with_capacity(children);
    for _ in 0..children {
        let (mut gap, mut shift) = (0usize, 0);
        loop {
            let b = r.u8()?;
            if shift > 21 { return Err(WireError::Overflow { field: "symbol child" }.into()); }
            gap |= usize::from(b & 0x7f) << shift;
            shift += 7;
            if b < 0x80 { break; }
        }
        gaps.push(gap);
    }
    Ok(gaps)
}

/// The tag of a [`SymArena::archive_node`] with `children` children.
pub(super) fn archive_tag(bytes: &[u8], children: usize) -> Result<SymTag, SymError> {
    let mut r = WireReader::new(bytes);
    archive_gaps(&mut r, children)?;
    SymTag::from_u16(r.u16()?)
}

/// The symbol of a [`SymArena::archive_node`] whose children have the symbols `children`.
pub(super) fn archive_sym(bytes: &[u8], children: &[Digest32]) -> Result<Digest32, SymError> {
    let mut r = WireReader::new(bytes);
    let gaps = archive_gaps(&mut r, children.len())?;
    let tag = SymTag::from_u16(r.u16()?)?;
    let krate = Digest32(r.array()?);
    let mut o = SYM_DOMAIN.to_vec();
    let mut bad = None;
    put_row(&mut o, &krate, tag, |o| {
        for (gap, child) in gaps.iter().zip(children) {
            match r.take(*gap) {
                Ok(b) => o.extend_from_slice(b),
                Err(e) => { bad = Some(e); return; }
            }
            o.extend_from_slice(&child.0);
        }
        match r.take(r.remaining()) { Ok(b) => o.extend_from_slice(b), Err(e) => bad = Some(e) }
    });
    match bad { Some(e) => Err(e.into()), None => Ok(Digest32(makepad_core_util::sha256::sha256(&o))) }
}

// ------------------------------------------------------------ short lookups

/// A dictionary of symbols by their first 16 bytes. Two different symbols sharing a prefix make it
/// ambiguous: a short lookup then fails closed, and only a full-digest lookup resolves either.
#[derive(Default, Debug)]
pub struct ShortIndex {
    map: HashMap<[u8; 16], ShortSlot>,
}

#[derive(Debug)]
enum ShortSlot {
    One(Digest32, SymRef),
    Ambiguous,
}

impl ShortIndex {
    pub fn short(d: &Digest32) -> [u8; 16] {
        let mut s = [0; 16];
        s.copy_from_slice(&d.0[..16]);
        s
    }

    /// Notes `full` as `r`. The same digest again keeps its first node.
    pub fn insert(&mut self, full: Digest32, r: SymRef) {
        let slot = self.map.entry(Self::short(&full)).or_insert(ShortSlot::One(full, r));
        if let ShortSlot::One(d, _) = slot {
            if *d != full { *slot = ShortSlot::Ambiguous; }
        }
    }

    pub fn get(&self, short: &[u8; 16]) -> Result<Option<(Digest32, SymRef)>, SymError> {
        match self.map.get(short) {
            None => Ok(None),
            Some(ShortSlot::One(d, r)) => Ok(Some((*d, *r))),
            Some(ShortSlot::Ambiguous) => Err(SymError::Ambiguous),
        }
    }
}

// ------------------------------------------------------------ the arena

#[derive(Debug)]
pub(super) struct Entry {
    krate: Digest32,
    node: Node,
    sym: Digest32,
}

/// Keep the digest and the graph resident during recording. Once the
/// workers have joined, a wave's immutable dictionary bodies can live on
/// private scratch until publication. Only typed readers need an Entry.
#[derive(Debug)]
enum Symbol {
    Full(Arc<Entry>),
    Packed(Arc<Wave>, u32),
}

struct Wave {
    bytes: Arc<crate::pack::Bytes>,
    crates: Vec<Digest32>,
    rows: Vec<Compact>,
    edges: Vec<(u32, SymRef)>,
    // Most dictionary traversal needs only the header and edges.
    typed: Vec<std::sync::OnceLock<Box<[std::sync::OnceLock<Arc<Entry>>; TYPED_PAGE]>>>,
}

impl std::fmt::Debug for Wave {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wave").field("symbols", &self.rows.len()).field("bytes", &self.bytes.len()).finish()
    }
}

const TYPED_PAGE: usize = 64;

/// A node's place among those of its depth in a desktop dictionary. The nodes lie all over memory,
/// so what a comparison needs of one is read once.
#[derive(Clone, Copy, Default)]
struct DictKey {
    def: u64,
    /// The first bytes of the symbol, in its order.
    sym: u64,
    at: u32,
    /// Whether the node ends its group.
    ends_group: bool,
}

const _: () = assert!(std::mem::size_of::<DictKey>() <= 24 && !std::mem::needs_drop::<DictKey>());

/// One worker's nodes in arena order. Their children and where each one's end only for a sorted
/// dictionary.
#[derive(Default)]
struct DictKeys {
    keys: Vec<DictKey>,
    children: Vec<SymRef>,
    child_ends: Vec<usize>,
}

/// One worker's groups of a desktop dictionary.
#[derive(Default)]
struct DictGroups {
    /// Its crates in the order its nodes first name them. `heads` numbers these.
    crates: Vec<Digest32>,
    heads: Vec<u8>,
    payloads: Vec<u8>,
}

struct Compact {
    sym: Digest32,
    start: u32,
    edge: u32,
    krate: u32,
    tag: SymTag,
    fn_ptr: bool,
}

impl Wave {
    fn edges(&self, i: usize) -> &[(u32, SymRef)] {
        &self.edges[self.rows[i].edge as usize..self.rows.get(i + 1).map_or(self.edges.len(), |r| r.edge as usize)]
    }

    // The sort key precedes the private body. Neither dictionary format
    // includes it, and only the sorted publication walk reads it.
    fn definition_hash(&self, i: usize) -> u64 {
        let start = self.rows[i].start as usize;
        u64::from_le_bytes(self.bytes[start..start + 8].try_into().unwrap())
    }

    fn body(&self, i: usize) -> &[u8] {
        &self.bytes[self.rows[i].start as usize + 8..self.rows.get(i + 1).map_or(self.bytes.len(), |r| r.start as usize)]
    }

    fn typed(&self, i: usize) -> &std::sync::OnceLock<Arc<Entry>> {
        let page = self.typed[i / TYPED_PAGE].get_or_init(|| Box::new(std::array::from_fn(|_| Default::default())));
        &page[i % TYPED_PAGE]
    }
}

impl Node {
    fn definition_hash(&self) -> u64 {
        use std::hash::BuildHasher;
        match self {
            Self::Instance { def, .. } | Self::Alias { def, .. } => crate::fxhash::FxBuild::default().hash_one(def),
            _ => 0,
        }
    }
}

impl Symbol {
    fn sym(&self) -> Digest32 {
        match self { Self::Full(e) => e.sym, Self::Packed(w, i) => w.rows[*i as usize].sym }
    }

    fn krate(&self) -> Digest32 {
        match self { Self::Full(e) => e.krate, Self::Packed(w, i) => w.crates[w.rows[*i as usize].krate as usize] }
    }

    fn tag(&self) -> SymTag {
        match self { Self::Full(e) => e.node.tag(), Self::Packed(w, i) => w.rows[*i as usize].tag }
    }

    fn fn_ptr_arg(&self) -> bool {
        match self { Self::Full(e) => e.node.fn_ptr_arg(), Self::Packed(w, i) => w.rows[*i as usize].fn_ptr }
    }

    fn alias(&self) -> Option<SymRef> {
        match self {
            Self::Full(e) => match e.node { Node::Alias { target, .. } => Some(target), _ => None },
            Self::Packed(w, i) => (w.rows[*i as usize].tag == SymTag::Alias).then(|| w.edges(*i as usize)[0].1),
        }
    }

    /// Appends the children, and gives the hash of the definition.
    fn sort_facts(&self, children: &mut Vec<SymRef>) -> u64 {
        match self {
            Self::Full(e) => {
                children.extend(e.node.children());
                e.node.definition_hash()
            }
            Self::Packed(w, i) => {
                children.extend(w.edges(*i as usize).iter().map(|e| e.1));
                w.definition_hash(*i as usize)
            }
        }
    }

    /// Replay literal runs around the original child positions. Both the
    /// checkpoint and the final installation can choose their own ordinals.
    fn write(&self, out: &mut Vec<u8>, child: &mut ChildOut<'_>) {
        match self {
            Self::Full(e) => put_body(out, &e.node, child),
            Self::Packed(w, i) => {
                let body = w.body(*i as usize);
                let mut start = 0;
                for &(at, r) in w.edges(*i as usize) {
                    let at = at as usize;
                    out.extend_from_slice(&body[start..at]);
                    child(out, r);
                    start = at + 4;
                }
                out.extend_from_slice(&body[start..]);
            }
        }
    }

    fn entry(&self) -> &Arc<Entry> {
        match self {
            Self::Full(e) => e,
            Self::Packed(w, i) => w.typed(*i as usize).get_or_init(|| {
                let mut reader = WireReader::new(w.body(*i as usize));
                let node = get_body(self.tag(), &mut reader, Some(&w.bytes), &mut |r| Ok(SymRef(r.u32()?))).expect("private dictionary body");
                debug_assert_eq!(reader.remaining(), 0);
                Arc::new(Entry { node, krate: self.krate(), sym: self.sym() })
            }),
        }
    }
}

/// The dense rows already own full digests. Index the usual unique prefix
/// and keep a full key only for its later collisions. Never accept a prefix
/// match without checking the digest stored in the row.
#[derive(Debug)]
pub(super) struct DigestIndex<T> {
    first: FxHashMap<u32, T>,
    rest: FxHashMap<Digest32, T>,
}

impl<T> Default for DigestIndex<T> {
    fn default() -> Self { Self { first: Default::default(), rest: Default::default() } }
}

impl<T: Copy> DigestIndex<T> {
    fn prefix(key: &Digest32) -> u32 { u32::from_le_bytes(key.0[..4].try_into().unwrap()) }

    pub fn get(&self, key: &Digest32, digest: impl FnOnce(T) -> Digest32) -> Option<T> {
        let &i = self.first.get(&Self::prefix(key))?;
        if digest(i) == *key { Some(i) } else { self.rest.get(key).copied() }
    }

    /// Return the original row on a duplicate, leaving the index unchanged.
    pub fn insert(&mut self, key: Digest32, row: T, digest: impl FnOnce(T) -> Digest32) -> Option<T> {
        use std::collections::hash_map::Entry;
        let prior = match self.first.entry(Self::prefix(&key)) {
            Entry::Vacant(e) => { e.insert(row); return None; }
            Entry::Occupied(e) => *e.get(),
        };
        if digest(prior) == key { return Some(prior); }
        match self.rest.entry(key) {
            Entry::Vacant(e) => { e.insert(row); None }
            Entry::Occupied(e) => Some(*e.get()),
        }
    }

    /// Only suffixes roll back, newest first. By the time the first
    /// occupant leaves, all collisions with that prefix have left too.
    fn pop(&mut self, key: &Digest32) {
        if self.rest.remove(key).is_none() { self.first.remove(&Self::prefix(key)); }
    }
}

/// An arena of symbol nodes (one run's interner or one authenticated dictionary's contents).
#[derive(Default, Debug)]
pub struct SymArena {
    entries: Vec<Symbol>,
    by_sym: DigestIndex<SymRef>,
    scratch: Vec<u8>,
    short: std::sync::OnceLock<ShortIndex>,
}

/// A full install pins a prefix. Every child precedes its parent, so later
/// interning can proceed while a writer expands these identities. A
/// promotion pins only the identities it expands, including children
/// which have no function slot.
#[derive(Default)]
pub(super) struct FrozenSymbols {
    prefix: Vec<Arc<Entry>>,
    selected: FxHashMap<SymRef, Arc<Entry>>,
}

fn put_expanded<'a>(entry: &impl Fn(SymRef) -> &'a Entry, o: &mut Vec<u8>, r: SymRef) {
    let e = entry(r);
    put_node(o, &e.krate, &e.node, &mut |o, c| crate::stack::ensure_sufficient_stack(|| put_expanded(entry, o, c)));
}

impl FrozenSymbols {
    pub(super) fn with_capacity(len: usize) -> Self { Self { prefix: Vec::with_capacity(len), ..Self::default() } }

    /// Only the writer's original prefix belongs to the image. Interning
    /// further entries between slices cannot change its child indices.
    pub(super) fn extend_to(&mut self, arena: &SymArena, end: usize) {
        self.prefix.extend(arena.entries[self.prefix.len()..end].iter().map(|e| e.entry().clone()));
    }

    pub(super) fn select(mut todo: Vec<SymRef>, mut pin: impl FnMut(SymRef) -> Arc<Entry>) -> Self {
        let mut selected = FxHashMap::default();
        while let Some(r) = todo.pop() {
            selected.entry(r).or_insert_with(|| {
                let entry = pin(r);
                todo.extend(entry.node.children());
                entry
            });
        }
        Self { prefix: Vec::new(), selected }
    }

    pub(super) fn binding<'a>(&self, r: SymRef, buf: &'a mut Vec<u8>) -> (Identity<'a>, LoweringMode, Digest32) {
        let entry = |r: SymRef| self.prefix.get(r.index()).unwrap_or_else(|| &self.selected[&r]).as_ref();
        let e = entry(r);
        buf.clear();
        put_expanded(&entry, buf, r);
        (Identity { namespace: e.krate, tag: e.node.tag() as u16, payload: buf }, e.node.mode(), e.sym)
    }
}

/// The identity facts needed by a mapped launch before the typed frontend.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DictionaryHead {
    pub in_root: bool,
    pub tag: SymTag,
    pub alias: Option<SymRef>,
    pub fn_ptr_arg: bool,
}

// A sealed desktop page needs only a tag, crate, alias and calling
// convention at launch. Keep those fields directly readable. The full
// front and cross-app validator also read the compressed type payloads.
// Use symbol boundaries so one insertion changes just its own group.
const DESKTOP_DICT: u16 = 3;
const DESKTOP_HEAD: usize = 2 + 4 + 4 + 1;
const DESKTOP_ROWS: usize = relax_pool_wire::fast::BLOCK_SIZE / relax_pool_wire::fast::FastColdRow::LEN;

struct DesktopDict<'a> {
    count: usize,
    crates: &'a [[u8; Digest32::LEN]],
    heads: WireReader<'a>,
    groups: Vec<DictGroup<'a>>,
}

struct DictGroup<'a> {
    start: usize,
    count: usize,
    raw: usize,
    packed: &'a [u8],
}

impl<'a> DesktopDict<'a> {
    fn header(bytes: &'a [u8]) -> Result<Option<(Digest32, WireReader<'a>)>, SymError> {
        let mut r = WireReader::new(bytes);
        if r.u16()? != DESKTOP_DICT { return Ok(None); }
        Ok(Some((Digest32(r.array()?), r)))
    }

    /// The count precedes the fixed-width heads. The linker can read it
    /// from the first authenticated block without visiting any group.
    fn directory(bytes: &'a [u8]) -> Result<Option<Self>, SymError> {
        let Some((_, mut r)) = Self::header(bytes)? else { return Ok(None) };
        let n = get_len(&mut r, Digest32::LEN)?;
        let crates = r.take(n * Digest32::LEN)?.as_chunks::<{ Digest32::LEN }>().0;
        let count = r.u32()? as usize;
        if n > count { return Err(SymError::NotCanonical("dictionary crates")); }
        Ok(Some(Self { count, crates, heads: r, groups: Vec::new() }))
    }

    fn open(bytes: &'a [u8]) -> Result<Option<Self>, SymError> {
        let Some(mut dict) = Self::directory(bytes)? else { return Ok(None) };
        let mut r = dict.heads.clone();
        let count = dict.count;
        dict.heads = WireReader::new(r.take(count.saturating_mul(DESKTOP_HEAD))?);
        let mut groups = Vec::with_capacity(count.div_ceil(DESKTOP_ROWS));
        let mut start = 0;
        while start < count {
            let rows = r.u32()? as usize;
            let raw = r.u64()?;
            let packed: &[u8] = get_bytes(&mut r, "dictionary block")?;
            if rows == 0 || rows > count - start || raw < rows as u64
                || raw > (packed.len() as u64).saturating_mul(relax_pool_wire::frame::LZ4_MAX_EXPANSION) {
                return Err(SymError::NotCanonical("dictionary block length"));
            }
            groups.push(DictGroup { start, count: rows, raw: relax_pool_wire::to_usize(raw, "dictionary block")?, packed });
            start += rows;
        }
        r.finish()?;
        dict.groups = groups;
        Ok(Some(dict))
    }

    fn head(crates: &[[u8; Digest32::LEN]], heads: &mut WireReader<'_>, i: usize) -> Result<(Digest32, SymTag, Option<SymRef>, bool), SymError> {
        let tag = SymTag::from_u16(heads.u16()?)?;
        let krate = Digest32(*crates.get(heads.u32()? as usize).ok_or(SymError::NotCanonical("dictionary crate"))?);
        let target = heads.u32()?;
        let alias = (target != u32::MAX).then_some(SymRef(target));
        let fn_ptr = get_bool(heads)?;
        if krate.is_zero() || alias.is_some() != (tag == SymTag::Alias)
            || fn_ptr && !matches!(tag, SymTag::Alias | SymTag::Instance) {
            return Err(SymError::NotCanonical("dictionary header"));
        }
        if alias.is_some_and(|r| r.index() >= i) { return Err(SymError::Cycle); }
        Ok((krate, tag, alias, fn_ptr))
    }

    fn read_groups(&self, groups: &[DictGroup<'a>],
        mut visit: impl FnMut(Digest32, Node) -> Result<(), SymError>) -> Result<(), SymError> {
        let mut heads = self.heads.clone();
        heads.take(groups.first().map_or(0, |g| g.start) * DESKTOP_HEAD)?;
        let mut buffer = Vec::new();
        for &DictGroup { start, count, raw: len, packed } in groups {
            buffer.clear();
            buffer.try_reserve_exact(len).map_err(|_| WireError::NoRoom { at: 0, need: len })?;
            buffer.resize(len, 0);
            relax_pool_wire::frame::lz4_decode(packed, &[], &mut buffer)?;
            let mut r = WireReader::new(&buffer);
            for i in start..start + count {
                let (krate, tag, alias, fn_ptr) = Self::head(self.crates, &mut heads, i)?;
                let node = get_body(tag, &mut r, None, &mut |r| {
                    if let Some(target) = alias { return Ok(target); }
                    let child = SymRef(r.u32()?);
                    if child.index() >= i { return Err(SymError::Cycle); }
                    Ok(child)
                })?;
                if node.fn_ptr_arg() != fn_ptr { return Err(SymError::NotCanonical("dictionary argument")); }
                visit(krate, node)?;
            }
            r.finish()?;
        }
        Ok(())
    }

    fn expand(self, workers: usize) -> Result<SymArena, SymError> {
        let mut arena = SymArena::new();
        arena.reserve_dict(self.count)?;
        let unique = |i, r: SymRef| if r.index() == i { Ok(()) } else { Err(SymError::NotCanonical("dictionary node twice")) };
        if workers <= 1 || self.groups.len() <= 1 {
            self.read_groups(&self.groups, |krate, node| unique(arena.len(), arena.intern(krate, node)?))?;
            return Ok(arena);
        }
        // Check and hash independent nodes on the inflating worker. Only
        // parents require earlier entries and the dictionary's exact order.
        enum Item { Leaf(Arc<Entry>), Parent(Box<(Digest32, Node)>) }
        let per = self.groups.len().div_ceil(workers);
        let dict = &self;
        crate::pool::scope(|scope| {
            let jobs: Vec<_> = self.groups.chunks(per).map(|part| scope.spawn(move || {
                let _zone = crate::zone_alloc::slots();
                let mut scratch = SymArena::new();
                let mut items = Vec::with_capacity(part.len() * DESKTOP_ROWS);
                dict.read_groups(part, |krate, node| {
                    items.push(if node.children().is_empty() {
                        scratch.check(&krate, &node)?;
                        let sym = scratch.sym_of(&krate, &node);
                        Item::Leaf(Arc::new(Entry { krate, node, sym }))
                    } else {
                        Item::Parent(Box::new((krate, node)))
                    });
                    Ok(())
                })?;
                Ok::<_, SymError>(items)
            })).collect();
            for job in jobs {
                for item in job.join().map_err(|_| SymError::NotCanonical("dictionary worker"))?? {
                    let i = arena.len();
                    let r = match item {
                        Item::Leaf(entry) => arena.insert(entry)?,
                        Item::Parent(pair) => arena.intern(pair.0, pair.1)?,
                    };
                    unique(i, r)?;
                }
            }
            Ok(arena)
        })
    }
}

fn dictionary_reader(bytes: &[u8]) -> Result<(WireReader<'_>, usize), SymError> {
    let mut r = WireReader::new(bytes);
    let schema = r.u16()?;
    if schema != DICT_SCHEMA { return Err(WireError::BadVersion { found: schema as u32 }.into()); }
    let n = get_len(&mut r, 42)?;
    Ok((r, n))
}

fn dictionary_node(tag: SymTag, body: &[u8], i: usize) -> Result<Node, SymError> {
    let mut br = WireReader::new(body);
    let node = get_body(tag, &mut br, None, &mut |cr: &mut WireReader<'_>| {
        let c = cr.u32()?;
        if c as usize >= i { return Err(SymError::Cycle); }
        Ok(SymRef(c))
    })?;
    br.finish()?;
    Ok(node)
}

/// A journal can omit nodes already durable in an installed image.
/// Preserve arena order within each delta so children still precede users.
#[derive(Default)]
pub(super) struct DictSubset {
    keys: Vec<SymRef>,
    indices: crate::fxhash::HashMap<SymRef, u32>,
}

impl DictSubset {
    pub fn add(&mut self, arena: &SymArena, key: SymRef) {
        let mut next = self.keys.len();
        let push = |this: &mut Self, r| {
            if let std::collections::hash_map::Entry::Vacant(e) = this.indices.entry(r) {
                e.insert(u32::MAX);
                this.keys.push(r);
            }
        };
        push(self, key);
        while next < self.keys.len() {
            for child in arena.node(self.keys[next]).children() { push(self, child); }
            next += 1;
        }
    }

    pub fn order(&mut self, start: usize) -> usize {
        self.keys[start..].sort_unstable();
        for i in start..self.keys.len() { self.indices.insert(self.keys[i], i as u32); }
        self.keys.len()
    }
}

impl SymArena {
    pub fn new() -> SymArena { SymArena::default() }

    pub(super) fn spill_wave(&mut self, start: usize, dir: &std::path::Path) -> std::io::Result<()> {
        let wave = &mut self.entries[start..];
        let per = wave.len().div_ceil(super::image_workers().max(1)).max(2048);
        crate::pool::scope(|scope| {
            let jobs: Vec<_> = wave.chunks_mut(per).map(|part| scope.spawn(move || Self::spill_rows(part, dir))).collect();
            for job in jobs {
                job.join().expect("dictionary spill worker")?;
            }
            Ok(())
        })
    }

    /// Publish a partition only once its write and mapping succeeded. A
    /// frozen prefix or another arena may already pin some of its entries.
    fn spill_rows(entries: &mut [Symbol], dir: &std::path::Path) -> std::io::Result<()> {
        if entries.iter().all(|slot| !matches!(slot, Symbol::Full(e) if Arc::strong_count(e) == 1)) { return Ok(()); }
        let _slot = crate::zone_alloc::slots();
        let mut crates = Vec::new();
        let mut indices = FxHashMap::default();
        let mut rows = Vec::with_capacity(entries.len());
        let mut edges = Vec::new();
        let mut positions = Vec::with_capacity(entries.len());
        let mut offset = 0usize;
        let bytes = crate::pack::Scratch::default().append(dir, |out| {
            const BATCH: usize = 64 << 10;
            let mut buf = Vec::with_capacity(BATCH);
            for (i, slot) in entries.iter().enumerate() {
                let Symbol::Full(e) = slot else { continue };
                if Arc::strong_count(e) != 1 { continue; }
                let krate = *indices.entry(e.krate).or_insert_with(|| {
                    let index = crates.len() as u32;
                    crates.push(e.krate);
                    index
                });
                positions.push(i);
                // An oversized partition retains its full entries, as on a failed write.
                let start = u32::try_from(offset).map_err(|_| std::io::Error::other("dictionary spill offset"))?;
                let edge = u32::try_from(edges.len()).map_err(|_| std::io::Error::other("dictionary spill edges"))?;
                rows.push(Compact { sym: e.sym, start, edge, krate, tag: e.node.tag(), fn_ptr: e.node.fn_ptr_arg() });
                buf.extend_from_slice(&e.node.definition_hash().to_le_bytes());
                let body = buf.len();
                put_body(&mut buf, &e.node, &mut |out, r| {
                    // Relative to the body, whose full length is checked before publication.
                    edges.push(((out.len() - body) as u32, r));
                    put_u32(out, r.0);
                });
                let len = buf.len() - body;
                u32::try_from(len).map_err(|_| std::io::Error::other("dictionary spill body"))?;
                offset = offset.checked_add(8 + len).ok_or_else(|| std::io::Error::other("dictionary spill size"))?;
                if buf.len() >= BATCH {
                    out.write_all(&buf)?;
                    buf.clear();
                }
            }
            out.write_all(&buf)
        })?;
        edges.shrink_to_fit();
        let typed = (0..rows.len().div_ceil(TYPED_PAGE)).map(|_| Default::default()).collect();
        let wave = Arc::new(Wave { bytes: Arc::new(bytes), crates, rows, edges, typed });
        for (row, i) in positions.into_iter().enumerate() { entries[i] = Symbol::Packed(wave.clone(), row as u32); }
        Ok(())
    }

    /// The joined wave no longer needs full paths for measuring scopes.
    /// Only rewrite unpinned entries. An adopted or frozen entry is shared.
    pub(super) fn compact_types(&mut self, start: usize, paths: &super::pool_identity::DefPaths) {
        let wave = &mut self.entries[start..];
        let per = wave.len().div_ceil(super::image_workers().max(1)).max(2048);
        crate::pool::scope(|scope| {
            for entries in wave.chunks_mut(per) {
                scope.spawn(move || Self::share_types(entries, paths));
            }
        });
    }

    fn share_types<'a>(entries: &'a mut [Symbol], paths: &super::pool_identity::DefPaths) {
        let _slot = crate::zone_alloc::slots();
        let mut table = TypeTable::default();
        let mut types = FxHashMap::default();
        let mut updates = Vec::new();
        let mut compact = |t: &'a mut TyBytes| {
            if t.0.len() < std::mem::size_of::<TypeRange>() { return; }
            if let Some(i) = *types.entry(t.clone()).or_insert_with(|| table.insert(&t.0, paths)) {
                updates.push((t, i));
            }
        };
        for entry in entries {
            let Symbol::Full(entry) = entry else { continue };
            let Some(entry) = Arc::get_mut(entry) else { continue };
            let args = match &mut entry.node {
                Node::Instance { args, .. } | Node::Alias { args, .. } | Node::VTableShim { args, .. }
                | Node::ReifyShim { args, .. } | Node::ClosureOnceShim { args, .. } | Node::Detached { args, .. } => args,
                Node::FnPtrShim { args, fn_ptr, .. } | Node::FnPtrAsPtrShim { args, fn_ptr, .. }
                | Node::FnPtrFromPtrShim { args, fn_ptr, .. } => { compact(fn_ptr); args }
                Node::DropGlue { ty } | Node::CloneGlue { ty } | Node::CtorGlue { fn_ptr: ty, .. } => { compact(ty); continue; }
                Node::Closure { captures, .. } => { captures.iter_mut().for_each(&mut compact); continue; }
                Node::Coroutine(c) => { c.captures.iter_mut().for_each(&mut compact); continue; }
                _ => continue,
            };
            for arg in args {
                let (Arg::Ty(t) | Arg::Const { ty: t, .. }) = arg;
                compact(t);
            }
        }
        table.types.shrink_to_fit();
        table.paths.shrink_to_fit();
        table.literals.shrink_to_fit();
        let table = Arc::new(table);
        for (t, i) in updates { t.0 = TypeBytes(TypeStorage::Shared(table.clone(), i)); }
    }

    pub fn len(&self) -> usize { self.entries.len() }

    pub fn is_empty(&self) -> bool { self.entries.is_empty() }

    pub fn node(&self, r: SymRef) -> &Node { &self.entries[r.index()].entry().node }

    pub fn krate(&self, r: SymRef) -> Digest32 { self.entries[r.index()].krate() }

    pub fn sym(&self, r: SymRef) -> Digest32 { self.entries[r.index()].sym() }

    /// The digests of the first `end` symbols, for a reader that goes on beside later interning.
    pub(super) fn syms(&self, end: usize) -> Vec<Digest32> {
        let entries = &self.entries[..end];
        let per = end.div_ceil(super::image_workers().max(1)).max(4096);
        let mut syms = vec![Digest32::ZERO; end];
        crate::pool::scope(|scope| {
            let copy = |out: &mut [Digest32], part: &[Symbol]| for (out, e) in out.iter_mut().zip(part) { *out = e.sym(); };
            let mut parts = syms.chunks_mut(per).zip(entries.chunks(per));
            let first = parts.next();
            for (out, part) in parts { scope.spawn(move || copy(out, part)); }
            if let Some((out, part)) = first { copy(out, part); }
        });
        syms
    }

    pub fn mode(&self, r: SymRef) -> LoweringMode { self.entries[r.index()].tag().mode() }

    pub(super) fn has_code(&self, r: SymRef) -> bool { self.entries[r.index()].tag().has_code() }

    pub(super) fn fn_ptr_arg(&self, r: SymRef) -> bool { self.entries[r.index()].fn_ptr_arg() }

    /// Look up a projection's dictionary ordinal and verify its full structural key.
    pub(super) fn at(&self, index: u32, key: &Digest32) -> Option<SymRef> {
        (self.entries.get(index as usize)?.sym() == *key).then_some(SymRef(index))
    }

    /// The node a full digest names, compared by canonical equality on insertion.
    pub fn lookup(&self, sym: &Digest32) -> Option<SymRef> { self.by_sym.get(sym, |r| self.sym(r)) }

    /// The node a 16-byte prefix names; an ambiguous prefix fails closed.
    pub fn lookup_short(&self, short: &[u8; 16]) -> Result<Option<SymRef>, SymError> {
        // Launch, demand and recording use full digests exclusively.
        let index = self.short.get_or_init(|| {
            let mut index = ShortIndex::default();
            for (i, e) in self.entries.iter().enumerate() { index.insert(e.sym(), SymRef(i as u32)); }
            index
        });
        Ok(index.get(short)?.map(|(_, r)| r))
    }

    /// The code an alias names (itself for any other node).
    pub fn resolve(&self, r: SymRef) -> SymRef {
        self.alias(r).unwrap_or(r)
    }

    pub(super) fn alias(&self, r: SymRef) -> Option<SymRef> {
        self.entries[r.index()].alias()
    }

    /// A child's node, or Missing when the reference names no node yet (a reference may only name
    /// an earlier node).
    fn child(&self, r: SymRef) -> Result<&Node, SymError> {
        self.entries.get(r.index()).map(|e| &e.entry().node).ok_or(SymError::Missing)
    }

    /// The rules beyond the grammar that make one spelling canonical and the structure meaningful.
    fn check(&self, krate: &Digest32, node: &Node) -> Result<(), SymError> {
        if krate.is_zero() { return Err(SymError::NotCanonical("zero logical crate")); }
        let child = |r: SymRef| self.entries.get(r.index()).map(Symbol::tag).ok_or(SymError::Missing);
        let args = |args: &[Arg]| args.iter().try_for_each(|a| match a { Arg::Const { value, .. } => check_valtree(value, 0), Arg::Ty(_) => Ok(()) });
        let steps = |steps: &[DropStep]| -> Result<(), SymError> {
            for s in steps {
                if !matches!(child(s.callee)?, SymTag::DropPlan | SymTag::DropGlue) {
                    return Err(SymError::NotCanonical("drop step callee is no drop plan or drop glue"));
                }
                if s.count == 0 { return Err(SymError::NotCanonical("drop step count")); }
                if let Some((_, align)) = s.packed_copy {
                    if !align.is_power_of_two() { return Err(SymError::NotCanonical("packed copy alignment")); }
                }
            }
            Ok(())
        };
        let closure_owner = |owner| if child(owner)?.is_owner() { Ok(()) } else { Err(SymError::NotCanonical("closure owner")) };
        fn ascending<K: Ord + Copy, V>(v: &[(K, V)]) -> bool { v.windows(2).all(|w| w[0].0 < w[1].0) }
        match node {
            Node::Instance { args: a, .. } | Node::VTableShim { args: a, .. } | Node::ReifyShim { args: a, .. } | Node::FnPtrShim { args: a, .. }
            | Node::ClosureOnceShim { args: a, .. } | Node::FnPtrAsPtrShim { args: a, .. } | Node::FnPtrFromPtrShim { args: a, .. } => args(a.as_slice())?,
            Node::DropGlue { .. } | Node::CloneGlue { .. } | Node::CtorGlue { .. } | Node::Symbolic { .. } => {}
            Node::DropPlan(plan) => {
                let DropPlanNode { user_drop, shape } = &**plan;
                if let Some(u) = user_drop {
                    if !matches!(child(u.key)?, SymTag::Instance) { return Err(SymError::NotCanonical("user drop is no instance")); }
                }
                match shape {
                    DropShape::Flat(s) | DropShape::NicheUntaggedOnly { steps: s, .. } => steps(s.as_slice())?,
                    DropShape::Direct { variants, .. } => {
                        if !ascending(variants) { return Err(SymError::NotCanonical("drop plan variants out of order")); }
                        variants.iter().try_for_each(|(_, s)| steps(s.as_slice()))?;
                    }
                    DropShape::NicheGeneral { untagged, niche, .. } => {
                        if !ascending(niche) { return Err(SymError::NotCanonical("drop plan niche variants out of order")); }
                        steps(untagged.as_slice())?;
                        niche.iter().try_for_each(|(_, s)| steps(s.as_slice()))?;
                    }
                }
            }
            Node::Closure { owner, .. } => closure_owner(*owner)?,
            Node::Coroutine(c) => closure_owner(c.owner)?,
            Node::Detached { args: a, parent, .. } => {
                args(a.as_slice())?;
                if let Some(p) = parent {
                    if !child(*p)?.is_owner() { return Err(SymError::NotCanonical("detached parent")); }
                }
            }
            Node::Plain { base } | Node::Sandbox { base, .. } | Node::Ctfe { base } => {
                let b = child(*base)?;
                if b.is_twin() || !b.has_code() { return Err(SymError::NotCanonical("twin of a twin or of no code")); }
                if self.krate(*base) != *krate { return Err(SymError::NotCanonical("twin crate differs from its base")); }
                if let Node::Sandbox { policy, .. } = node {
                    if policy.is_zero() { return Err(SymError::NotCanonical("zero sandbox policy")); }
                }
            }
            Node::Alias { args: a, target, .. } => {
                args(a.as_slice())?;
                let t = child(*target)?;
                if t == SymTag::Alias || !t.has_code() { return Err(SymError::NotCanonical("alias of an alias or of no code")); }
            }
        }
        Ok(())
    }

    fn sym_of(&mut self, krate: &Digest32, node: &Node) -> Digest32 {
        let entries = &self.entries;
        let b = &mut self.scratch;
        b.clear();
        b.extend_from_slice(SYM_DOMAIN);
        put_node(b, krate, node, &mut |o, c| o.extend_from_slice(&entries[c.index()].sym().0));
        Digest32(makepad_core_util::sha256::sha256(b))
    }

    /// Interns `node` of logical crate `krate`: an equal node already held is returned as it is.
    pub fn intern(&mut self, krate: Digest32, node: Node) -> Result<SymRef, SymError> {
        self.check(&krate, &node)?;
        let sym = self.sym_of(&krate, &node);
        self.insert(Entry { krate, node, sym })
    }

    pub(super) fn reserve(&mut self, more: usize) {
        self.entries.reserve(more);
        self.by_sym.first.reserve(more);
    }

    /// A leaf has no dictionary-local references. Once all its fields
    /// agree, its immutable entry can be shared verbatim.
    pub(super) fn share_leaf(&mut self, source: &Self, r: SymRef) -> Result<SymRef, SymError> {
        let symbol = source.entries.get(r.index()).ok_or(SymError::Missing)?;
        if !symbol.tag().is_leaf() { return Err(SymError::NotCanonical("expected leaf symbol")); }
        self.insert(symbol.entry().clone())
    }

    /// A closure without captures refers to its owner alone. Where `owner` is the owner's symbol
    /// in this arena, nothing its digest covers differs from the closure's entry in `source`.
    pub(super) fn share_closure(&mut self, source: &Self, r: SymRef, owner: SymRef) -> Result<SymRef, SymError> {
        let Entry { krate, node, sym } = &**source.entries.get(r.index()).ok_or(SymError::Missing)?.entry();
        let Node::Closure { owner: from, place, captures } = node else { return Err(SymError::NotCanonical("expected closure")) };
        if !captures.is_empty() || source.sym(*from) != self.sym(owner) || self.krate(owner) != *krate {
            return Err(SymError::NotCanonical("another closure owner"));
        }
        self.insert(Entry { krate: *krate, node: Node::Closure { owner, place: place.clone(), captures: Vec::new() }, sym: *sym })
    }

    fn insert(&mut self, entry: impl std::borrow::Borrow<Entry> + Into<Arc<Entry>>) -> Result<SymRef, SymError> {
        let candidate: &Entry = entry.borrow();
        let sym = candidate.sym;
        let r = SymRef(u32::try_from(self.entries.len()).map_err(|_| SymError::Wire(WireError::Overflow { field: "symbol arena" }))?);
        if let Some(old) = self.by_sym.insert(sym, r, |r| self.entries[r.index()].sym()) {
            let e = self.entries[old.index()].entry();
            return if e.krate == candidate.krate && e.node == candidate.node { Ok(old) } else { Err(SymError::Collision) };
        }
        self.entries.push(Symbol::Full(entry.into()));
        if let Some(index) = self.short.get_mut() { index.insert(sym, r); }
        Ok(r)
    }

    pub(super) fn pin(&self, r: SymRef) -> Arc<Entry> { self.entries[r.index()].entry().clone() }

    /// Node `r` with every child embedded: an `Identity` payload (its first two bytes repeat the tag).
    pub fn expanded(&self, r: SymRef) -> Vec<u8> {
        let mut o = Vec::new();
        put_expanded(&|r| self.entries[r.index()].entry().as_ref(), &mut o, r);
        o
    }

    /// Node `r` for an archive's dictionary ([`relax_pool_wire::v3::Node`]) and its children: the
    /// body bytes before each child (LEB128), then tag, crate and the body without its children.
    /// [`archive_sym`] gives its symbol back.
    pub(super) fn archive_node(&self, r: SymRef) -> (Vec<u8>, Vec<SymRef>) {
        let symbol = &self.entries[r.index()];
        let (mut body, mut out, mut children, mut last) = (Vec::new(), Vec::new(), Vec::new(), 0);
        symbol.write(&mut body, &mut |body, child| {
            let mut gap = body.len() - last;
            last = body.len();
            while gap >= 0x80 {
                out.push(gap as u8 | 0x80);
                gap >>= 7;
            }
            out.push(gap as u8);
            children.push(child);
        });
        put_u16(&mut out, symbol.tag() as u16);
        out.extend_from_slice(&symbol.krate().0);
        out.extend_from_slice(&body);
        (out, children)
    }

    /// Interns what [`SymArena::archive_node`] wrote as `bytes`. Its children are `children` here.
    pub(super) fn intern_archived(&mut self, bytes: &[u8], children: &[SymRef]) -> Result<SymRef, SymError> {
        let mut r = WireReader::new(bytes);
        let gaps = archive_gaps(&mut r, children.len())?;
        let tag = SymTag::from_u16(r.u16()?)?;
        let krate = Digest32(r.array()?);
        let mut at = r.position();
        let mut rest = gaps.iter().zip(children);
        let node = get_body(tag, &mut r, None, &mut |r| {
            let (gap, &child) = rest.next().ok_or(SymError::Missing)?;
            at += gap;
            if r.position() != at { return Err(SymError::NotCanonical("archive child")); }
            Ok(child)
        })?;
        if rest.next().is_some() { return Err(SymError::NotCanonical("archive children")); }
        r.finish()?;
        self.intern(krate, node)
    }

    /// The pool index identity of node `r` in symbol namespace `namespace`, its payload in `buf`.
    pub fn identity<'b>(&self, namespace: Digest32, r: SymRef, buf: &'b mut Vec<u8>) -> Identity<'b> {
        buf.clear();
        put_expanded(&|r| self.entries[r.index()].entry().as_ref(), buf, r);
        Identity { namespace, tag: self.node(r).tag() as u16, payload: buf.as_slice() }
    }

    fn get_expanded(&mut self, r: &mut WireReader<'_>, depth: u32) -> Result<SymRef, SymError> {
        if depth > MAX_DEPTH { return Err(WireError::Invalid { field: "symbol depth" }.into()); }
        let (tag, krate, len) = get_head(r)?;
        let body = r.take(len)?;
        let mut br = WireReader::new(body);
        let node = get_body(tag, &mut br, None, &mut |cr: &mut WireReader<'_>| {
            crate::stack::ensure_sufficient_stack(|| self.get_expanded(cr, depth + 1))
        })?;
        br.finish()?;
        self.intern(krate, node)
    }

    /// Rebuilds an expanded node and its children; the bytes must be exactly their canonical
    /// encoding. On failure the nodes added by this call are let go.
    pub fn intern_expanded(&mut self, bytes: &[u8]) -> Result<SymRef, SymError> {
        let mark = self.entries.len();
        let r = (|| {
            let mut rd = WireReader::new(bytes);
            let r = self.get_expanded(&mut rd, 0)?;
            rd.finish()?;
            if self.expanded(r) != bytes { return Err(SymError::NotCanonical("expanded spelling")); }
            Ok(r)
        })();
        if r.is_err() { self.truncate(mark); }
        r
    }

    /// `intern_expanded` of an identity whose tag must be its payload's.
    pub fn intern_identity(&mut self, id: &Identity<'_>) -> Result<SymRef, SymError> {
        let r = self.intern_expanded(id.payload)?;
        if self.node(r).tag() as u16 != id.tag { return Err(SymError::NotCanonical("identity tag")); }
        Ok(r)
    }

    fn truncate(&mut self, len: usize) {
        for e in self.entries.drain(len..).rev() {
            self.by_sym.pop(&e.sym());
        }
        self.short.take();
    }

    /// A sparse repair cannot reselect the full program's lang items or
    /// allocator. Only the exact sealed launch can recover this input.
    pub(super) fn desktop_global(bytes: &[u8]) -> Result<Option<Digest32>, SymError> {
        Ok(DesktopDict::header(bytes)?.map(|(global, _)| global).filter(|id| !id.is_zero()))
    }

    /// Streamed walks discover symbols in worker order. Emit by depth,
    /// then definition and symbol, with child indices in the same order.
    /// The in-memory arena and the live slot namespace never move.
    pub(super) fn append_desktop_dict(&self, out: &mut Vec<u8>, workers: usize, global: Option<Digest32>,
        ordinals: Option<&mut Vec<u32>>) -> Result<(), WireError> {
        let mut identity = Vec::new();
        let sorted = ordinals.is_some();
        let positions = ordinals.unwrap_or(&mut identity);
        let worker = |_| WireError::Invalid { field: "dictionary worker" };
        let order = self.desktop_order(sorted, positions, workers).map_err(worker)?;
        let mut groups = Vec::new();
        let mut start = 0;
        for (at, key) in order.iter().enumerate() {
            positions[key.at as usize] = at as u32;
            if key.ends_group || at + 1 == order.len() {
                groups.push(&order[start..=at]);
                start = at + 1;
            }
        }
        let positions = &*positions;
        let per = groups.len().div_ceil(workers.max(1)).max(1);
        let parts = crate::pool::scope(|scope| {
            let jobs: Vec<_> = groups.chunks(per).map(|part| scope.spawn(move || self.desktop_groups(part, positions))).collect();
            jobs.into_iter().map(|job| job.join().map_err(worker)?).collect::<Result<Vec<_>, WireError>>()
        })?;
        put_u16(out, DESKTOP_DICT);
        out.extend_from_slice(&global.unwrap_or(Digest32::ZERO).0);
        let mut crates = FxHashMap::default();
        let count = out.len();
        put_u32(out, 0);
        let numbers: Vec<Vec<u32>> = parts.iter().map(|part| part.crates.iter().map(|krate| {
            let next = crates.len() as u32;
            *crates.entry(*krate).or_insert_with(|| {
                out.extend_from_slice(&krate.0);
                next
            })
        }).collect()).collect();
        out[count..count + 4].copy_from_slice(&(crates.len() as u32).to_le_bytes());
        put_len(out, self.len());
        // The final buffer can be as large as all partitions combined.
        // Retire the input mappings before reserving it, in one pass.
        if sorted { crate::pack::release_scratch(); }
        // Zeroed storage is first touched by the worker that fills it.
        let start = out.len();
        let mut whole = vec![0; start + parts.iter().map(|part| part.heads.len() + part.payloads.len()).sum::<usize>()];
        whole[..start].copy_from_slice(out);
        let (mut heads, mut payloads) = whole[start..].split_at_mut(parts.iter().map(|part| part.heads.len()).sum());
        crate::pool::scope(|scope| {
            for (part, numbers) in parts.into_iter().zip(&numbers) {
                let (head, payload);
                (head, heads) = std::mem::take(&mut heads).split_at_mut(part.heads.len());
                (payload, payloads) = std::mem::take(&mut payloads).split_at_mut(part.payloads.len());
                scope.spawn(move || {
                    head.copy_from_slice(&part.heads);
                    for head in head.chunks_exact_mut(DESKTOP_HEAD) {
                        let krate = &mut head[2..6];
                        let local = u32::from_le_bytes(krate.try_into().expect("four bytes"));
                        krate.copy_from_slice(&numbers[local as usize].to_le_bytes());
                    }
                    payload.copy_from_slice(&part.payloads);
                });
            }
        });
        *out = whole;
        Ok(())
    }

    /// The nodes in the order of a desktop dictionary: by depth, definition and symbol if `sorted`,
    /// else as they are. Leaves one entry for each in `positions`, whatever it is.
    fn desktop_order(&self, sorted: bool, positions: &mut Vec<u32>, workers: usize) -> std::thread::Result<Vec<DictKey>> {
        let per = self.len().div_ceil(workers.max(1)).max(1);
        let parts = crate::pool::scope(|scope| {
            let jobs: Vec<_> = self.entries.chunks(per).enumerate().map(|(k, part)| scope.spawn(move || {
                let mut out = DictKeys { keys: Vec::with_capacity(part.len()), ..Default::default() };
                for (i, symbol) in part.iter().enumerate() {
                    let sym = symbol.sym().0;
                    let mut key = DictKey { at: (k * per + i) as u32, ends_group: sym[Digest32::LEN - 1] == 0, ..Default::default() };
                    if sorted {
                        key.def = symbol.sort_facts(&mut out.children);
                        key.sym = u64::from_be_bytes(*sym.first_chunk().expect("a digest's first bytes"));
                        out.child_ends.push(out.children.len());
                    }
                    out.keys.push(key);
                }
                out
            })).collect();
            jobs.into_iter().map(|job| job.join()).collect::<std::thread::Result<Vec<_>>>()
        })?;
        positions.clear();
        if !sorted {
            positions.resize(self.len(), 0);
            return Ok(parts.into_iter().flat_map(|part| part.keys).collect());
        }
        // A child lies before its parent. A node's position is its depth until the order is known.
        positions.reserve(self.len());
        // How many nodes of each depth there are, in all and in each part.
        let mut depths = Vec::new();
        let mut counts = Vec::with_capacity(parts.len());
        for part in &parts {
            let mut own = vec![0; depths.len()];
            let mut start = 0;
            for &end in &part.child_ends {
                let children = &part.children[start..end];
                start = end;
                let depth = children.iter().map(|c| positions[c.index()] + 1).max().unwrap_or(0);
                positions.push(depth);
                if depth as usize == own.len() { own.push(0); }
                own[depth as usize] += 1;
            }
            depths.resize(own.len(), 0);
            for (all, nodes) in depths.iter_mut().zip(&own) { *all += nodes; }
            counts.push(own);
        }
        let mut order = vec![DictKey::default(); self.len()];
        // Each part fills its own range of every depth.
        let mut ranges: Vec<Vec<&mut [DictKey]>> = parts.iter().map(|_| Vec::with_capacity(depths.len())).collect();
        let mut rest = order.as_mut_slice();
        for depth in 0..depths.len() {
            for (ranges, own) in ranges.iter_mut().zip(&counts) {
                let (range, next) = std::mem::take(&mut rest).split_at_mut(own.get(depth).copied().unwrap_or(0));
                ranges.push(range);
                rest = next;
            }
        }
        let at = &*positions;
        crate::pool::scope(|scope| {
            for (part, mut ranges) in parts.into_iter().zip(ranges) {
                scope.spawn(move || {
                    let mut next = vec![0; ranges.len()];
                    for key in part.keys {
                        let depth = at[key.at as usize] as usize;
                        ranges[depth][next[depth]] = key;
                        next[depth] += 1;
                    }
                });
            }
        });
        // One depth after another: each sort divides all the workers.
        let mut rest = order.as_mut_slice();
        for nodes in depths {
            let depth;
            (depth, rest) = rest.split_at_mut(nodes);
            super::pool_pack::sort_rows(depth, workers, |a, b| {
                (a.def, a.sym).cmp(&(b.def, b.sym)).then_with(|| self.entries[a.at as usize].sym().cmp(&self.entries[b.at as usize].sym()))
            });
        }
        Ok(order)
    }

    /// Encodes `groups`, with the child of a node by its place in `positions`.
    fn desktop_groups(&self, groups: &[&[DictKey]], positions: &[u32]) -> Result<DictGroups, WireError> {
        let remap = |child: SymRef| positions[child.index()];
        let mut out = DictGroups { heads: Vec::with_capacity(groups.iter().map(|g| g.len()).sum::<usize>() * DESKTOP_HEAD), ..Default::default() };
        let mut crates = FxHashMap::default();
        let mut raw = Vec::new();
        for &group in groups {
            raw.clear();
            for key in group {
                let e = &self.entries[key.at as usize];
                // The single child of an alias is stored in its launch head.
                e.write(&mut raw, &mut |bytes, child| {
                    if e.tag() != SymTag::Alias { put_u32(bytes, remap(child)); }
                });
                let krate = e.krate();
                put_u16(&mut out.heads, e.tag() as u16);
                put_u32(&mut out.heads, *crates.entry(krate).or_insert_with(|| {
                    out.crates.push(krate);
                    out.crates.len() as u32 - 1
                }));
                put_u32(&mut out.heads, e.alias().map_or(u32::MAX, remap));
                put_bool(&mut out.heads, e.fn_ptr_arg());
            }
            put_len(&mut out.payloads, group.len());
            put_u64(&mut out.payloads, raw.len() as u64);
            let size = out.payloads.len();
            put_u64(&mut out.payloads, 0);
            let len = relax_pool_wire::frame::lz4_encode(&raw, &[], &mut out.payloads)?;
            out.payloads[size..size + 8].copy_from_slice(&len.to_le_bytes());
        }
        Ok(out)
    }

    /// Every node once, in arena order, children by dictionary index.
    pub fn encode_dict(&self) -> Vec<u8> {
        let mut o = Vec::new();
        self.append_dict(&mut o);
        o
    }

    pub(super) fn append_dict(&self, out: &mut Vec<u8>) {
        self.append_dict_chunk(out, 0, usize::MAX, None);
    }

    /// Append complete nodes up to the chunk goal, with absolute dictionary references.
    /// Children in a previously written prefix therefore need no second encoding.
    pub(super) fn append_dict_chunk(&self, out: &mut Vec<u8>, start: usize, goal: usize, subset: Option<&DictSubset>) -> usize {
        put_u16(out, DICT_SCHEMA);
        let count = out.len();
        put_u32(out, 0);
        let mut next = start;
        let end = subset.map_or(self.len(), |s| s.keys.len());
        while next < end {
            let e = &self.entries[subset.map_or(next, |s| s.keys[next].index())];
            let before = out.len();
            put_row(out, &e.krate(), e.tag(), |o| {
                e.write(o, &mut |o, c| put_u32(o, subset.map_or(c.0, |s| s.indices[&c])));
            });
            if out.len() > goal && next != start {
                out.truncate(before);
                break;
            }
            next += 1;
            if out.len() >= goal { break; }
        }
        out[count..count + 4].copy_from_slice(&((next - start) as u32).to_le_bytes());
        next
    }

    /// None for legacy dictionaries or a crate table spanning the first block.
    pub(crate) fn desktop_heads_len(first: &[u8]) -> Option<usize> {
        let dict = DesktopDict::directory(first).ok()??;
        dict.heads.position().checked_add(dict.count.checked_mul(DESKTOP_HEAD)?)
    }

    /// The projected launch authenticates only the directory and heads.
    /// Full readers also validate every group boundary and the end of input.
    pub(crate) fn projected_heads(bytes: &[u8], root: Digest32) -> Result<Vec<DictionaryHead>, SymError> {
        let Some(dict) = DesktopDict::directory(bytes)? else { return Self::dictionary_heads(bytes, root) };
        Self::read_heads(dict, root)
    }

    fn read_heads(mut dict: DesktopDict<'_>, root: Digest32) -> Result<Vec<DictionaryHead>, SymError> {
        if dict.count > dict.heads.remaining() / DESKTOP_HEAD { return Err(SymError::NotCanonical("dictionary heads")); }
        (0..dict.count).map(|i| {
            let (krate, tag, alias, fn_ptr_arg) = DesktopDict::head(dict.crates, &mut dict.heads, i)?;
            Ok(DictionaryHead { in_root: krate == root, tag, alias, fn_ptr_arg })
        }).collect()
    }

    fn dictionary_heads(bytes: &[u8], root: Digest32) -> Result<Vec<DictionaryHead>, SymError> {
        if let Some(dict) = DesktopDict::open(bytes)? {
            return Self::read_heads(dict, root);
        }
        let (mut r, n) = dictionary_reader(bytes)?;
        let mut heads = Vec::with_capacity(n);
        for i in 0..n {
            let (tag, krate, len) = get_head(&mut r)?;
            if krate.is_zero() || len == 0 { return Err(SymError::NotCanonical("dictionary header")); }
            let body = r.take(len)?;
            let (alias, fn_ptr_arg) = match tag {
                SymTag::Alias => {
                    let node = dictionary_node(tag, body, i)?;
                    let Node::Alias { target, .. } = &node else { unreachable!() };
                    (Some(*target), node.fn_ptr_arg())
                }
                SymTag::Instance => {
                    // __realtime_root<T> borrows a pointer only when T itself
                    // is a function pointer. Each argument starts a fresh type
                    // tree, so its outer tag never needs a back-reference.
                    let mut r = WireReader::new(body);
                    get_bytes::<&[u8]>(&mut r, "definition")?;
                    (None, get_len(&mut r, 10)? == 1 && r.u8()? == 0
                        && get_bytes::<&[u8]>(&mut r, "type")?[0] == super::TY_FN_PTR)
                }
                _ => (None, false),
            };
            heads.push(DictionaryHead { in_root: krate == root, tag, alias, fn_ptr_arg });
        }
        r.finish()?;
        Ok(heads)
    }

    /// A dictionary back: each child an earlier node (a reference to the node itself or to a later
    /// one is a cycle), no node twice, nothing after the last.
    pub fn decode_dict(bytes: &[u8]) -> Result<SymArena, SymError> {
        Self::decode_with_workers(bytes, 1)
    }

    pub(super) fn decode_with_workers(bytes: &[u8], workers: usize) -> Result<SymArena, SymError> {
        if let Some(dict) = DesktopDict::open(bytes)? { return dict.expand(workers); }
        let mut a = SymArena::new();
        a.extend_dict(bytes)?;
        Ok(a)
    }

    fn reserve_dict(&mut self, n: usize) -> Result<(), SymError> {
        self.entries.try_reserve(n).map_err(|_| WireError::NoRoom { at: 0, need: n })?;
        self.by_sym.first.try_reserve(n).map_err(|_| WireError::NoRoom { at: 0, need: n })?;
        Ok(())
    }

    /// The caller discards the arena if any chunk fails validation.
    pub(super) fn extend_dict(&mut self, bytes: &[u8]) -> Result<(), SymError> {
        let (mut r, n) = dictionary_reader(bytes)?;
        self.reserve_dict(n)?;
        for _ in 0..n {
            let i = self.len();
            let (tag, krate, len) = get_head(&mut r)?;
            let node = dictionary_node(tag, r.take(len)?, i)?;
            if self.intern(krate, node)?.index() != i { return Err(SymError::NotCanonical("dictionary node twice")); }
        }
        r.finish()?;
        Ok(())
    }
}

// ------------------------------------------------------------ physical sharing

/// SPCS physical sharing (Codex §1.2): a logical symbol whose code is its exemplar's, valid while
/// the validation crates and the dependency crates hold.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Sharing {
    pub logical: Digest32,
    pub exemplar: Digest32,
    pub validation: Vec<Digest32>,
    pub deps: Vec<Digest32>,
}

/// The sharing relation with its reverse alias lists. One hop only: an exemplar is never itself
/// shared and a shared symbol is never an exemplar, so the relation holds no chain or cycle.
#[derive(Default, Debug)]
pub struct SharingTable {
    by_logical: HashMap<Digest32, Sharing>,
    aliases: HashMap<Digest32, Vec<Digest32>>,
}

impl SharingTable {
    /// Adds or replaces `s`. Both symbols must be held by `arena` and name code; crate lists are
    /// kept sorted and deduplicated.
    pub fn insert(&mut self, arena: &SymArena, mut s: Sharing) -> Result<(), SymError> {
        if s.logical == s.exemplar { return Err(SymError::Cycle); }
        for d in [&s.logical, &s.exemplar] {
            let r = arena.lookup(d).ok_or(SymError::Missing)?;
            if !arena.has_code(r) { return Err(SymError::NotCanonical("sharing of no code")); }
        }
        if self.aliases.contains_key(&s.logical) || self.by_logical.contains_key(&s.exemplar) {
            // (one hop: an existing edge would chain on this one, and may close a cycle)
            return Err(SymError::Cycle);
        }
        if arena.mode(arena.lookup(&s.logical).ok_or(SymError::Missing)?) != arena.mode(arena.lookup(&s.exemplar).ok_or(SymError::Missing)?) {
            return Err(SymError::NotCanonical("sharing across lowering modes"));
        }
        for v in [&mut s.validation, &mut s.deps] {
            v.sort_unstable();
            v.dedup();
            if v.iter().any(Digest32::is_zero) { return Err(SymError::NotCanonical("zero crate")); }
        }
        self.remove(&s.logical);
        let list = self.aliases.entry(s.exemplar).or_default();
        let at = list.binary_search(&s.logical).unwrap_or_else(|k| k);
        list.insert(at, s.logical);
        self.by_logical.insert(s.logical, s);
        Ok(())
    }

    pub fn get(&self, logical: &Digest32) -> Option<&Sharing> { self.by_logical.get(logical) }

    /// The symbols sharing `exemplar`'s code, sorted.
    pub fn logicals_of(&self, exemplar: &Digest32) -> &[Digest32] {
        self.aliases.get(exemplar).map_or(&[], |v| &v[..])
    }

    fn remove(&mut self, logical: &Digest32) -> Option<Sharing> {
        let s = self.by_logical.remove(logical)?;
        if let Some(list) = self.aliases.get_mut(&s.exemplar) {
            list.retain(|l| l != logical);
            if list.is_empty() { self.aliases.remove(&s.exemplar); }
        }
        Some(s)
    }

    /// Detaches every sharing a change of crate `krate` can break (it is one of the validation or
    /// dependency crates). Returns the detached symbols, sorted.
    pub fn invalidate_crate(&mut self, krate: &Digest32) -> Vec<Digest32> {
        let mut gone: Vec<Digest32> = self.by_logical.values()
            .filter(|s| s.validation.binary_search(krate).is_ok() || s.deps.binary_search(krate).is_ok())
            .map(|s| s.logical).collect();
        gone.sort_unstable();
        for l in &gone { self.remove(l); }
        gone
    }

    /// Detaches every symbol sharing `exemplar` (its code changed or left). Returns them, sorted.
    pub fn invalidate_exemplar(&mut self, exemplar: &Digest32) -> Vec<Digest32> {
        let gone = self.logicals_of(exemplar).to_vec();
        for l in &gone { self.remove(l); }
        gone
    }
}

// ------------------------------------------------------------ twin borrowing

/// A base slot running its Plain twin's body while it has no base build of its own (Codex §1.2).
/// The twin keeps its reach mark and ownership; a record of the running body is the twin's, never
/// the base's certificate.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TwinBorrow {
    base: SymRef,
    twin: SymRef,
}

impl TwinBorrow {
    /// `twin` must be the Plain twin of `base`.
    pub fn new(arena: &SymArena, base: SymRef, twin: SymRef) -> Result<TwinBorrow, SymError> {
        arena.child(base)?;
        match arena.child(twin)? {
            Node::Plain { base: b } if *b == base => Ok(TwinBorrow { base, twin }),
            _ => Err(SymError::NotCanonical("borrowed body is not the base's Plain twin")),
        }
    }

    pub fn base(&self) -> SymRef { self.base }

    pub fn twin(&self) -> SymRef { self.twin }

    /// The symbol a record of the running body belongs to: always the twin.
    pub fn record_owner(&self) -> SymRef { self.twin }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn crate_a() -> Digest32 { Digest32([0xa1; 32]) }
    pub(crate) fn crate_b() -> Digest32 { Digest32([0xb2; 32]) }
    pub(crate) fn def(s: &str) -> DefBytes { DefBytes(s.as_bytes().into()) }
    pub(crate) fn ty(s: &str) -> TyBytes { TyBytes(s.as_bytes().into()) }

    /// One node of every tag, nested as real keys nest: a generic instance with a typed const
    /// argument, every shim, glue, a two-level drop plan with a packed step and an enum shape, a
    /// closure in a coroutine in a detached owner, twins and an alias.
    pub(crate) fn every_kind(a: &mut SymArena) -> Vec<SymRef> {
        let k = crate_a();
        let i32_arg = Arg::Ty(ty("i32"));
        let n_arg = Arg::Const { ty: ty("usize"), value: Box::new(ValTree::Leaf { size: 8, signed: false, bits: 3 }) };
        let tuple_arg = Arg::Const { ty: ty("(i8, u16)"), value: Box::new(ValTree::Branch(vec![
            ValTree::Leaf { size: 1, signed: true, bits: 0xff }, ValTree::Leaf { size: 2, signed: false, bits: 7 }])) };
        let mut v = Vec::new();
        let inst = a.intern(k, Node::Instance { def: def("app::f"), args: vec![i32_arg.clone(), n_arg, tuple_arg] }).unwrap();
        v.push(inst);
        v.push(a.intern(k, Node::VTableShim { def: def("app::Tr::m"), args: vec![i32_arg.clone()] }).unwrap());
        for reason in [ReifyReason::Absent, ReifyReason::FnPtr, ReifyReason::Vtable] {
            v.push(a.intern(k, Node::ReifyShim { def: def("app::g"), reason, args: vec![] }).unwrap());
        }
        v.push(a.intern(k, Node::FnPtrShim { def: def("core::ops::Fn::call"), fn_ptr: Box::new(ty("fn(i32)")), args: vec![] }).unwrap());
        for track_caller in [false, true] {
            v.push(a.intern(k, Node::ClosureOnceShim { call_once: def("core::ops::FnOnce::call_once"), closure: def("app::f::{closure#0}"), track_caller, args: vec![i32_arg.clone()] }).unwrap());
        }
        v.push(a.intern(k, Node::FnPtrAsPtrShim { def: def("app::h"), fn_ptr: Box::new(ty("fn()")), args: vec![] }).unwrap());
        v.push(a.intern(k, Node::FnPtrFromPtrShim { def: def("app::h"), fn_ptr: Box::new(ty("fn()")), args: vec![] }).unwrap());
        let drop_s = a.intern(k, Node::DropGlue { ty: ty("app::S") }).unwrap();
        v.push(drop_s);
        v.push(a.intern(k, Node::CloneGlue { ty: ty("(app::S, u8)") }).unwrap());
        v.push(a.intern(k, Node::CtorGlue { variant: 2, fn_ptr: ty("fn(u8) -> app::E") }).unwrap());
        let dtor = a.intern(k, Node::Instance { def: def("<app::S as Drop>::drop"), args: vec![] }).unwrap();
        let step = |callee, off, packed_copy| DropStep { off, callee, may_unwind: true, packed_copy, count: 1, stride: 0 };
        let child = a.intern(k, Node::DropPlan(Box::new(DropPlanNode { user_drop: Some(UserDrop { key: dtor, may_unwind: false }),
            shape: DropShape::Flat(vec![step(drop_s, 0, None), DropStep { off: 8, callee: drop_s, may_unwind: false, packed_copy: Some((24, 8)), count: 4, stride: 24 }]) }))).unwrap();
        v.push(child);
        let tag = TagAt { off: 0, bytes: 1, signed: false };
        v.push(a.intern(k, Node::DropPlan(Box::new(DropPlanNode { user_drop: None, shape: DropShape::Direct { tag, variants: vec![(0, vec![step(child, 8, None)]), (2, vec![step(drop_s, 16, None)])] } }))).unwrap());
        v.push(a.intern(k, Node::DropPlan(Box::new(DropPlanNode { user_drop: None, shape: DropShape::NicheUntaggedOnly { tag: TagAt { off: 0, bytes: 8, signed: false }, start: 1, span: 0, steps: vec![step(child, 0, None)] } }))).unwrap());
        v.push(a.intern(k, Node::DropPlan(Box::new(DropPlanNode { user_drop: None, shape: DropShape::NicheGeneral { tag: TagAt { off: 4, bytes: 4, signed: true }, start: 7, span: 2, untagged: vec![step(child, 0, None)], niche: vec![(0, vec![step(drop_s, 8, None)]), (1, vec![])] } }))).unwrap());
        // a detached owner with no code (a const) nested in an instance, a coroutine in it, a closure in that
        let detached = a.intern(k, Node::Detached { def: def("app::K"), args: vec![], parent: Some(inst) }).unwrap();
        v.push(detached);
        let coro = a.intern(k, Node::Coroutine(Box::new(CoroutineNode { owner: detached, place: OwnerPlace::Ordinal { ordinal: 0, fingerprint: 0x1234 }, captures: vec![ty("&u8")], frame: CoroFrame { size: 24, align: 8, shape: Digest32([7; 32]), ty: Digest32([8; 32]) } }))).unwrap();
        v.push(coro);
        let closure = a.intern(k, Node::Closure { owner: coro, place: OwnerPlace::InFile(Box::new(InFilePlace { file: Digest32([9; 32]), expr: 41, fingerprint: 0x55 })), captures: vec![ty("u32"), ty("&mut app::S")] }).unwrap();
        v.push(closure);
        v.push(a.intern(k, Node::Plain { base: closure }).unwrap());
        v.push(a.intern(k, Node::Sandbox { base: inst, policy: Digest32([3; 32]), transforms: 0b101 }).unwrap());
        v.push(a.intern(k, Node::Ctfe { base: inst }).unwrap());
        v.push(a.intern(k, Node::Alias { kind: AliasKind::VariantCtor, def: def("app::E::B"), args: vec![], target: v[12] }).unwrap());
        v.push(a.intern(k, Node::Alias { kind: AliasKind::MonoFold, def: def("app::f"), args: vec![Arg::Ty(ty("u32"))], target: inst }).unwrap());
        v.push(a.intern(k, Node::Symbolic { kind: SymbolicKind::Runtime, name: b"relax_alloc"[..].into() }).unwrap());
        v
    }

    #[test]
    fn precompile_shares_only_symbols_without_references() {
        let (mut source, mut copy) = (SymArena::new(), SymArena::new());
        let mut shared = std::collections::BTreeSet::new();
        for r in every_kind(&mut source) {
            let (tag, before) = (source.node(r).tag(), copy.len());
            if !tag.is_leaf() {
                assert_eq!(copy.share_leaf(&source, r), Err(SymError::NotCanonical("expected leaf symbol")), "{tag:?}");
                assert_eq!(copy.len(), before);
                continue;
            }
            assert!(source.node(r).children().is_empty());
            let local = copy.share_leaf(&source, r).unwrap();
            assert!(Arc::ptr_eq(&copy.pin(local), &source.pin(r)));
            assert_eq!(copy.share_leaf(&source, r), Ok(local));
            // An encoder arrives at the same symbol.
            assert_eq!(copy.intern(source.krate(r), source.node(r).clone()), Ok(local));
            assert_eq!((copy.sym(local), copy.len()), (source.sym(r), before + 1));
            shared.insert(tag as u16);
        }
        assert_eq!(shared, (SymTag::Instance as u16..=SymTag::CtorGlue as u16).collect());
        assert_eq!(copy.share_leaf(&source, SymRef(source.len() as u32)), Err(SymError::Missing));
    }

    #[test]
    fn precompile_shares_a_closure_only_under_its_own_owner() {
        let (mut source, mut copy) = (SymArena::new(), SymArena::new());
        let owner = |a: &mut SymArena, name| a.intern(crate_a(), Node::Instance { def: def(name), args: vec![] }).unwrap();
        let closure = |owner, captures| Node::Closure { owner, place: OwnerPlace::Ordinal { ordinal: 1, fingerprint: 7 }, captures };
        let from = owner(&mut source, "app::f");
        let r = source.intern(crate_a(), closure(from, vec![])).unwrap();
        // The owners have different numbers in the two arenas.
        let other = owner(&mut copy, "app::g");
        let to = owner(&mut copy, "app::f");
        let local = copy.share_closure(&source, r, to).unwrap();
        assert_eq!((copy.sym(local), copy.node(local)), (source.sym(r), &closure(to, vec![])));
        assert_eq!(copy.intern(crate_a(), closure(to, vec![])), Ok(local));
        let captures = source.intern(crate_a(), closure(from, vec![ty("u8")])).unwrap();
        let foreign = source.intern(crate_b(), closure(from, vec![])).unwrap();
        let before = copy.len();
        for (r, owner) in [(r, other), (captures, to), (foreign, to), (from, to)] {
            assert!(matches!(copy.share_closure(&source, r, owner), Err(SymError::NotCanonical(_))));
        }
        assert_eq!(copy.len(), before);
    }

    #[test]
    fn precompile_equal_prefixes_verify_full_digests_and_rollback() {
        let mut a = SymArena::new();
        let entry = |n: u8| {
            let mut sym = Digest32([1; 32]);
            sym.0[31] = n;
            Entry { krate: crate_a(), sym, node: Node::DropGlue { ty: ty("T") } }
        };
        for i in 0..3 {
            let r = a.insert(entry(i)).unwrap();
            assert_eq!(a.insert(entry(i)).unwrap(), r);
            assert_eq!(a.lookup(&entry(i).sym), Some(r));
        }
        a.truncate(1);
        assert_eq!(a.lookup(&entry(0).sym), Some(SymRef(0)));
        assert_eq!(a.lookup(&entry(1).sym), None);
        a.truncate(0);
        assert_eq!(a.insert(entry(2)).unwrap(), SymRef(0));
        assert_eq!(a.lookup(&entry(0).sym), None);
    }

    #[test]
    fn precompile_compact_waves_preserve_pins_and_dictionary_order() {
        let mut arena = SymArena::new();
        let root = arena.intern(crate_a(), Node::Instance { def: def("f"), args: vec![Arg::Ty(ty("T")), Arg::Ty(ty("T"))] }).unwrap();
        let pinned = arena.intern(crate_a(), Node::Plain { base: root }).unwrap();
        let pin = arena.pin(pinned);
        let closure = arena.intern(crate_a(), Node::Closure { owner: root,
            place: OwnerPlace::Ordinal { ordinal: 7, fingerprint: 42 }, captures: vec![] }).unwrap();
        let next = arena.len();
        every_kind(&mut arena);
        let dictionary = |a: &SymArena| {
            let (mut bytes, mut positions) = (Vec::new(), Vec::new());
            a.append_desktop_dict(&mut bytes, 2, None, Some(&mut positions)).unwrap();
            (a.encode_dict(), bytes, positions)
        };
        let expected = dictionary(&arena);
        let heads = |a: &SymArena| (0..a.len() as u32).map(|i| {
            let r = SymRef(i);
            (a.alias(r), a.has_code(r), a.fn_ptr_arg(r))
        }).collect::<Vec<_>>();
        let expected_heads = heads(&arena);
        let expanded: Vec<_> = (0..arena.len() as u32).map(|i| arena.expanded(SymRef(i))).collect();
        let dir = std::env::temp_dir().join(format!("relax-symbols-{}", crate::pack::nonce()));
        arena.spill_wave(0, &dir).unwrap();
        assert_eq!(dictionary(&arena), expected);
        assert_eq!(heads(&arena), expected_heads);
        assert_eq!(arena.at(root.0, &arena.sym(root)), Some(root));
        assert_eq!(arena.at(root.0, &arena.sym(pinned)), None);
        assert_eq!(arena.at(u32::MAX, &arena.sym(root)), None);
        let Symbol::Packed(wave, i) = &arena.entries[root.index()] else { panic!() };
        assert!(wave.typed[*i as usize / TYPED_PAGE].get().is_none());
        assert!(std::mem::size_of::<Compact>() <= 48);
        assert!(std::mem::size_of::<Symbol>() <= 16);
        let mut scratch = Vec::new();
        for (i, bytes) in expanded.iter().enumerate() {
            let r = SymRef(i as u32);
            let row = arena.identity(arena.krate(r), r, &mut scratch);
            assert_eq!(row.payload, bytes.as_slice());
            assert_eq!(row.tag.to_le_bytes(), bytes[..2]);
        }
        let Node::Instance { args, .. } = arena.node(root) else { panic!() };
        let Arg::Ty(held) = args[0].clone() else { panic!() };
        assert!(matches!(held.0.0, TypeStorage::Mapped { .. }));
        assert!(Arc::ptr_eq(&pin, &arena.pin(pinned)));
        assert_eq!(arena.intern(crate_a(), arena.node(root).clone()).unwrap(), root);
        let alias = Node::Alias { target: closure, kind: AliasKind::MonoFold, def: def("alias"), args: vec![] };
        let r = arena.intern(crate_a(), alias).unwrap();
        arena.spill_wave(next, &dir).unwrap();
        assert_eq!(arena.resolve(r), closure);
        assert_eq!(SymArena::decode_dict(&arena.encode_dict()).unwrap().expanded(r), arena.expanded(r));
        drop(arena);
        assert_eq!(held, ty("T"));
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn sparse_snapshot_pins_shared_children_once_and_skips_unrelated_nodes() {
        let mut a = SymArena::new();
        let k = crate_a();
        let base = a.intern(k, Node::Instance { def: def("app::base"), args: vec![] }).unwrap();
        every_kind(&mut a);
        let owner = a.intern(k, Node::Detached { def: def("app::K"), args: vec![], parent: Some(base) }).unwrap();
        let closure = a.intern(k, Node::Closure { owner, place: OwnerPlace::Ordinal { ordinal: 1, fingerprint: 42 },
            captures: vec![ty("u8")] }).unwrap();
        let twin = a.intern(k, Node::Plain { base: closure }).unwrap();
        let alias = a.intern(k, Node::Alias { kind: AliasKind::MonoFold, def: def("app::alias"), args: vec![], target: base }).unwrap();
        let mut pinned = Vec::new();
        let frozen = FrozenSymbols::select(vec![alias, twin, alias], |r| {
            pinned.push(r);
            a.pin(r)
        });
        pinned.sort_unstable();
        assert_eq!(pinned, [base, owner, closure, twin, alias]);
        for r in [twin, alias] {
            let mut work = Vec::new();
            let (row, mode, sym) = frozen.binding(r, &mut work);
            assert_eq!(row.payload, a.expanded(r));
            assert_eq!((mode, sym), (a.mode(r), a.sym(r)));
        }
    }

    #[test]
    fn every_kind_round_trips_byte_identical_through_all_encodings() {
        let mut a = SymArena::new();
        let all = every_kind(&mut a);
        let len = a.len();
        let mut frozen = FrozenSymbols::with_capacity(len);
        frozen.extend_to(&a, len / 2);
        let later = a.intern(crate_b(), Node::Symbolic { kind: SymbolicKind::Site, name: b"later"[..].into() }).unwrap();
        frozen.extend_to(&a, len);
        assert_eq!(later.index(), frozen.prefix.len());
        let tags: std::collections::HashSet<u16> = all.iter().map(|r| a.node(*r).tag() as u16).collect();
        assert_eq!(tags.len(), SymTag::ALL.len(), "every tag is covered");
        // an archive's node and its children's symbols give the symbol, and the nodes the arena
        let mut archived = SymArena::new();
        for i in 0..a.len() {
            let r = SymRef(i as u32);
            let (bytes, children) = a.archive_node(r);
            assert_eq!(archived.intern_archived(&bytes, &children).unwrap(), r, "{:?}", a.node(r).tag());
            assert_eq!(archived.node(r), a.node(r));
            let children: Vec<_> = children.into_iter().map(|c| a.sym(c)).collect();
            assert_eq!(archive_sym(&bytes, &children).unwrap(), a.sym(r));
        }
        // expanded: a fresh arena rebuilds each node, equal symbol, byte-identical again
        for &r in &all {
            let bytes = a.expanded(r);
            let mut work = Vec::new();
            let (row, mode, sym) = frozen.binding(r, &mut work);
            assert_eq!((row.namespace, row.tag, mode, sym), (a.krate(r), a.node(r).tag() as u16, a.mode(r), a.sym(r)));
            assert_eq!(row.payload, bytes);
            let mut b = SymArena::new();
            let r2 = b.intern_expanded(&bytes).unwrap();
            assert_eq!(b.sym(r2), a.sym(r), "{:?}", a.node(r).tag());
            assert_eq!(b.expanded(r2), bytes);
            let mut buf = Vec::new();
            let id = a.identity(Digest32([1; 32]), r, &mut buf);
            let mut wire = Vec::new();
            id.encode(&mut wire).unwrap();
            let back = Identity::decode(&wire).unwrap();
            assert_eq!(b.intern_identity(&back).unwrap(), r2);
        }
        // dictionary: identical arena, identical bytes
        let dict = a.encode_dict();
        let d = SymArena::decode_dict(&dict).unwrap();
        let heads = SymArena::dictionary_heads(&dict, crate_a()).unwrap();
        assert_eq!(heads.len(), a.len());
        assert_eq!(d.len(), a.len());
        assert_eq!(d.encode_dict(), dict);
        let mut packed = Vec::new();
        a.append_desktop_dict(&mut packed, 3, None, None).unwrap();
        assert_eq!(SymArena::desktop_global(&packed).unwrap(), None);
        let upgraded = SymArena::decode_dict(&packed).unwrap();
        assert_eq!(upgraded.encode_dict(), dict);
        let projected = SymArena::dictionary_heads(&packed, crate_a()).unwrap();
        assert_eq!(projected, heads);
        for i in 0..a.len() {
            let r = SymRef(i as u32);
            assert_eq!((d.sym(r), d.krate(r), d.node(r)), (a.sym(r), a.krate(r), a.node(r)));
            let h = &heads[i];
            assert_eq!((h.in_root, h.tag.mode(), h.tag.has_code()), (a.krate(r) == crate_a(), a.mode(r), a.node(r).has_code()));
            assert_eq!(h.alias.unwrap_or(r), a.resolve(r));
        }
        // interning in another order gives the same symbols (no arena position in a symbol)
        let mut c = SymArena::new();
        let _pad = c.intern(crate_b(), Node::Symbolic { kind: SymbolicKind::Site, name: b"x.rs:1:1"[..].into() }).unwrap();
        for &r in all.iter().rev() {
            let r2 = c.intern_expanded(&a.expanded(r)).unwrap();
            assert_eq!(c.sym(r2), a.sym(r));
        }
        // modes: twins carry theirs, Ctfe stays its own
        assert_eq!(all.iter().filter(|r| a.mode(**r) == LoweringMode::Ctfe).count(), 1);
        assert_eq!(all.iter().filter(|r| a.mode(**r) == LoweringMode::Plain).count(), 1);
    }

    #[test]
    fn symbols_separate_every_field() {
        let mut a = SymArena::new();
        let k = crate_a();
        let base = a.intern(k, Node::Instance { def: def("f"), args: vec![Arg::Ty(ty("i32"))] }).unwrap();
        let variants = [
            a.intern(crate_b(), Node::Instance { def: def("f"), args: vec![Arg::Ty(ty("i32"))] }).unwrap(),
            a.intern(k, Node::Instance { def: def("g"), args: vec![Arg::Ty(ty("i32"))] }).unwrap(),
            a.intern(k, Node::Instance { def: def("f"), args: vec![Arg::Ty(ty("i64"))] }).unwrap(),
            a.intern(k, Node::Instance { def: def("f"), args: vec![Arg::Const { ty: ty("i32"), value: Box::new(ValTree::Leaf { size: 4, signed: true, bits: 0 }) }] }).unwrap(),
            a.intern(k, Node::Instance { def: def("f"), args: vec![Arg::Const { ty: ty("i32"), value: Box::new(ValTree::Leaf { size: 4, signed: false, bits: 0 }) }] }).unwrap(),
            a.intern(k, Node::VTableShim { def: def("f"), args: vec![Arg::Ty(ty("i32"))] }).unwrap(),
            a.intern(k, Node::Plain { base }).unwrap(),
            a.intern(k, Node::Ctfe { base }).unwrap(),
            a.intern(k, Node::Sandbox { base, policy: Digest32([1; 32]), transforms: 0 }).unwrap(),
            a.intern(k, Node::Sandbox { base, policy: Digest32([2; 32]), transforms: 0 }).unwrap(),
            a.intern(k, Node::Sandbox { base, policy: Digest32([1; 32]), transforms: 1 }).unwrap(),
        ];
        let mut syms: Vec<Digest32> = variants.iter().map(|r| a.sym(*r)).collect();
        syms.push(a.sym(base));
        let n = syms.len();
        syms.sort();
        syms.dedup();
        assert_eq!(syms.len(), n, "every field change is a new symbol");
        // an equal node interns to the same reference
        assert_eq!(a.intern(k, Node::Instance { def: def("f"), args: vec![Arg::Ty(ty("i32"))] }).unwrap(), base);
    }

    #[test]
    fn detached_and_nested_parents_survive_alone() {
        let mut a = SymArena::new();
        let k = crate_a();
        // a closure in a closure in a detached owner nested in another detached owner: no code or
        // slot exists for either owner, and the expanded identity still carries the whole chain
        let outer = a.intern(k, Node::Detached { def: def("app::CONST"), args: vec![], parent: None }).unwrap();
        let inner = a.intern(k, Node::Detached { def: def("app::CONST::{constant#0}"), args: vec![], parent: Some(outer) }).unwrap();
        let c1 = a.intern(k, Node::Closure { owner: inner, place: OwnerPlace::Ordinal { ordinal: 0, fingerprint: 1 }, captures: vec![] }).unwrap();
        let c2 = a.intern(k, Node::Closure { owner: c1, place: OwnerPlace::Ordinal { ordinal: 0, fingerprint: 2 }, captures: vec![ty("u8")] }).unwrap();
        let bytes = a.expanded(c2);
        let mut b = SymArena::new();
        let r = b.intern_expanded(&bytes).unwrap();
        assert_eq!(b.len(), 4, "every layer is rebuilt");
        let Node::Closure { owner, .. } = b.node(r) else { panic!() };
        let Node::Closure { owner: o2, .. } = b.node(*owner) else { panic!() };
        let Node::Detached { parent: Some(p), .. } = b.node(*o2) else { panic!() };
        assert!(matches!(b.node(*p), Node::Detached { parent: None, .. }));
        assert_eq!(b.sym(r), a.sym(c2));
        // another ordinal of the same owner chain is another symbol
        let other = a.intern(k, Node::Closure { owner: c1, place: OwnerPlace::Ordinal { ordinal: 1, fingerprint: 2 }, captures: vec![ty("u8")] }).unwrap();
        assert_ne!(a.sym(other), a.sym(c2));
        assert!(!a.node(inner).has_code(), "a detached owner names no code");
    }

    #[test]
    fn dictionary_heads_only_accept_a_single_outer_fn_pointer() {
        let k = crate_a();
        let mut a = SymArena::new();
        let pointer = TyBytes(vec![super::super::TY_FN_PTR].into());
        let nested = Arg::Ty(TyBytes(vec![1, super::super::TY_FN_PTR].into()));
        let arg = Arg::Ty(pointer.clone());
        let target = a.intern(k, Node::Instance { def: def("mark"), args: vec![arg.clone()] }).unwrap();
        a.intern(k, Node::Instance { def: def("mark"), args: vec![arg.clone(), nested.clone()] }).unwrap();
        a.intern(k, Node::Instance { def: def("mark"), args: vec![nested.clone()] }).unwrap();
        let value = Box::new(ValTree::Leaf { size: 8, signed: false, bits: 1 });
        a.intern(k, Node::Instance { def: def("mark"), args: vec![Arg::Const { ty: pointer, value }] }).unwrap();
        for value in [nested, arg] {
            a.intern(k, Node::Alias { kind: AliasKind::MonoFold, def: def("alias"), args: vec![value], target }).unwrap();
        }
        let heads = SymArena::dictionary_heads(&a.encode_dict(), k).unwrap();
        assert_eq!(heads.iter().map(|h| h.fn_ptr_arg).collect::<Vec<_>>(), [true, false, false, false, false, true]);
        let mut bytes = Vec::new();
        a.append_desktop_dict(&mut bytes, 2, None, None).unwrap();
        assert_eq!(SymArena::dictionary_heads(&bytes, k).unwrap(), heads);
        assert_eq!(SymArena::decode_dict(&bytes).unwrap().encode_dict(), a.encode_dict());
        bytes[10 + 2 * Digest32::LEN + DESKTOP_HEAD - 1] = 0;
        assert!(matches!(SymArena::decode_dict(&bytes), Err(SymError::NotCanonical("dictionary argument"))));
    }

    #[test]
    fn desktop_dictionary_storage_is_independent_of_discovery_order() {
        let encode = |order: [usize; 3], workers| {
            let k = crate_a();
            let mut a = SymArena::new();
            for i in order {
                let target = a.intern(k, Node::Instance { def: def(&format!("f{i}")), args: vec![] }).unwrap();
                a.intern(k, Node::Alias { kind: AliasKind::MonoFold, def: def(&format!("a{i}")), args: vec![], target }).unwrap();
                a.intern(k, Node::Plain { base: target }).unwrap();
            }
            let mut positions = Vec::new();
            let mut bytes = Vec::new();
            a.append_desktop_dict(&mut bytes, workers, None, Some(&mut positions)).unwrap();
            let decoded = SymArena::decode_with_workers(&bytes, workers).unwrap();
            for (i, mapped) in positions.into_iter().enumerate() {
                assert_eq!(a.sym(SymRef(i as u32)), decoded.sym(SymRef(mapped)));
            }
            bytes
        };
        assert_eq!(encode([1, 2, 0], 1), encode([2, 0, 1], 3));
    }

    /// Definitions and the first bytes of symbols repeat, and depths and crates mix.
    #[test]
    fn desktop_order_is_by_depth_definition_and_symbol_for_any_worker_count() {
        let mut a = SymArena::new();
        let mut depths: Vec<u32> = Vec::new();
        for i in 0..9000u32 {
            let krate = if i % 5 == 0 { crate_b() } else { crate_a() };
            let base = SymRef(i.wrapping_mul(2_654_435_761) % i.max(1));
            let (node, depth) = match i % 3 {
                0 => (Node::Instance { def: def(&format!("f{}", i % 40)), args: vec![Arg::Ty(ty(&i.to_string()))] }, 0),
                1 => (Node::Closure { owner: base, place: OwnerPlace::Ordinal { ordinal: i, fingerprint: 0 }, captures: Vec::new() }, depths[base.index()] + 1),
                _ => (Node::Alias { kind: AliasKind::MonoFold, def: def(&format!("a{}", i % 40)), args: vec![Arg::Ty(ty(&i.to_string()))], target: base }, depths[base.index()] + 1),
            };
            let mut sym = [0; Digest32::LEN];
            sym[0] = (i % 4) as u8;
            sym[8..12].copy_from_slice(&i.wrapping_mul(2_654_435_761).to_be_bytes());
            sym[31] = i as u8;
            a.insert(Entry { krate, node, sym: Digest32(sym) }).unwrap();
            depths.push(depth);
        }
        let mut order: Vec<u32> = (0..a.len() as u32).collect();
        order.sort_by_key(|&i| {
            let e = a.entries[i as usize].entry();
            (depths[i as usize], e.node.definition_hash(), e.sym)
        });
        let mut positions = vec![0; a.len()];
        for (at, &i) in order.iter().enumerate() { positions[i as usize] = at as u32; }
        let mut first = None;
        for workers in [1, 2, 3, 8, 64] {
            let (mut bytes, mut got) = (Vec::new(), vec![7; 3]);
            a.append_desktop_dict(&mut bytes, workers, None, Some(&mut got)).unwrap();
            assert!(got == positions, "{workers} workers");
            assert!(*first.get_or_insert_with(|| bytes.clone()) == bytes, "{workers} workers");
        }
        let bytes = first.unwrap();
        // The crates in the order the nodes first name them, then a head for each node.
        let krate = |i: u32| a.krate(SymRef(i));
        let crates = [krate(order[0]), if krate(order[0]) == crate_a() { crate_b() } else { crate_a() }];
        assert_eq!(bytes[38..102], [crates[0].0, crates[1].0].concat());
        for (head, &i) in bytes[106..].chunks_exact(DESKTOP_HEAD).zip(&order) {
            let e = &a.entries[i as usize];
            assert_eq!(head[..2], (e.tag() as u16).to_le_bytes());
            assert_eq!(crates[head[2] as usize], e.krate());
            assert_eq!(head[6..10], e.alias().map_or(u32::MAX, |t| positions[t.index()]).to_le_bytes());
        }
    }

    /// However many depths there are, wide or narrow, they share the workers.
    #[test]
    fn a_deep_dictionary_is_the_same_and_keeps_to_its_workers() {
        isolated_test!(a_deep_dictionary_is_the_same_and_keeps_to_its_workers);
        let mut a = SymArena::new();
        let mut last = SymRef(0);
        // Three wide depths, then a chain of narrow ones.
        for i in 0..12_200u32 {
            let node = match i {
                0..4000 => Node::Instance { def: def(&format!("f{}", i % 40)), args: vec![Arg::Ty(ty(&i.to_string()))] },
                _ => Node::Closure { owner: if i < 12_000 { SymRef(i - 4000) } else { last },
                    place: OwnerPlace::Ordinal { ordinal: i, fingerprint: 0 }, captures: Vec::new() },
            };
            let mut sym = [1; Digest32::LEN];
            sym[..4].copy_from_slice(&i.wrapping_mul(2_654_435_761).to_be_bytes());
            last = a.insert(Entry { krate: crate_a(), node, sym: Digest32(sym) }).unwrap();
        }
        assert!(4000 * std::mem::size_of::<DictKey>() > relax_pool_wire::fast::BLOCK_SIZE);
        let mut first = None;
        for workers in [1, 2, 4] {
            let (mut bytes, mut positions) = (Vec::new(), Vec::new());
            a.append_desktop_dict(&mut bytes, workers, None, Some(&mut positions)).unwrap();
            // A thread starts only when none is idle, so this is the most there were at once.
            let started = crate::pool::stats().0;
            assert!(started <= workers, "{started} threads for {workers} workers");
            assert!(*first.get_or_insert_with(|| (bytes.clone(), positions.clone())) == (bytes, positions), "{workers} workers");
        }
    }

    #[test]
    fn desktop_dictionary_has_stable_groups_and_checked_cold_payloads() {
        let mut a = SymArena::new();
        let k = crate_a();
        let target = a.intern(k, Node::Instance { def: def("first"), args: vec![] }).unwrap();
        for i in 1..DESKTOP_ROWS * 2 + 1 {
            let item = def(&format!("module::{}::entry", i));
            a.intern(k, Node::Instance { def: item, args: vec![Arg::Ty(ty("same type argument"))] }).unwrap();
        }
        let alias = a.intern(k, Node::Alias { kind: AliasKind::MonoFold, def: def("last"), args: vec![], target }).unwrap();
        let mut serial = Vec::new();
        let mut parallel = Vec::new();
        let global = Some(Digest32([42; 32]));
        a.append_desktop_dict(&mut serial, 1, global, None).unwrap();
        a.append_desktop_dict(&mut parallel, 3, global, None).unwrap();
        assert_eq!(SymArena::desktop_global(&serial).unwrap(), global);
        assert_eq!(serial, parallel);
        let old = a.encode_dict();
        assert!(serial.len() < old.len());
        let heads = SymArena::dictionary_heads(&serial, k).unwrap();
        assert_eq!(heads[alias.index()].alias, Some(target));
        assert_eq!(SymArena::dictionary_heads(&old, k).unwrap(), heads);
        assert_eq!(SymArena::decode_dict(&serial).unwrap().encode_dict(), old);
        assert_eq!(SymArena::decode_with_workers(&parallel, 3).unwrap().encode_dict(), old);
        let payload = 10 + 2 * Digest32::LEN + DESKTOP_HEAD * a.len();
        assert_eq!(SymArena::desktop_heads_len(&serial[..payload]), Some(payload));
        assert_eq!(SymArena::projected_heads(&serial[..payload], k).unwrap(), heads);
        assert!(SymArena::projected_heads(&serial[..payload - 1], k).is_err());
        for len in [0, payload - 1, payload, payload + 15, serial.len() - 1] {
            assert!(SymArena::dictionary_heads(&serial[..len], k).is_err());
            assert!(SymArena::decode_dict(&serial[..len]).is_err());
        }
        let crate_at = payload - DESKTOP_HEAD + 2;
        let mut bad_crate = serial.clone();
        bad_crate[crate_at..crate_at + 4].copy_from_slice(&1u32.to_le_bytes());
        assert!(SymArena::dictionary_heads(&bad_crate, k).is_err());
        assert!(SymArena::decode_dict(&bad_crate).is_err());
        let at = payload - 5;
        let mut broken = serial.clone();
        broken[at..at + 4].copy_from_slice(&alias.0.to_le_bytes());
        assert!(matches!(SymArena::dictionary_heads(&broken, k), Err(SymError::Cycle)));
        assert!(matches!(SymArena::decode_with_workers(&broken, 3), Err(SymError::Cycle)));
        let mut broken = serial.clone();
        broken[payload..payload + 8].fill(0xff);
        assert!(SymArena::dictionary_heads(&broken, k).is_err());
        let mut broken = serial;
        let stored = u64::from_le_bytes(broken[payload + 12..payload + 20].try_into().unwrap());
        broken[payload + 20..payload + 20 + stored as usize].fill(0);
        // The launch view never inflates a type. The authenticated page
        // protects those bytes, and the typed reader checks every block.
        assert_eq!(SymArena::dictionary_heads(&broken, k).unwrap(), heads);
        assert!(SymArena::decode_dict(&broken).is_err());
    }

    #[test]
    fn dictionary_heads_check_root_metadata_and_alias_targets() {
        let mut a = SymArena::new();
        let k = crate_a();
        let target = a.intern(k, Node::Instance { def: def("f"), args: vec![] }).unwrap();
        a.intern(k, Node::Alias { kind: AliasKind::MonoFold, def: def("g"), args: vec![], target }).unwrap();
        let dict = a.encode_dict();
        assert_eq!(SymArena::dictionary_heads(&dict, k).unwrap()[1].alias, Some(target));
        assert!(SymArena::dictionary_heads(&dict, crate_b()).unwrap().iter().all(|h| !h.in_root));
        for n in 0..dict.len() { assert!(SymArena::dictionary_heads(&dict[..n], k).is_err()); }
        let mut damaged = dict.clone();
        damaged[6..8].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(SymArena::dictionary_heads(&damaged, k).is_err());
        let mut damaged = dict.clone();
        damaged[8..40].fill(0);
        assert!(SymArena::dictionary_heads(&damaged, k).is_err());
        let mut damaged = dict.clone();
        damaged[dict.len() - 4..].copy_from_slice(&1u32.to_le_bytes());
        assert!(matches!(SymArena::dictionary_heads(&damaged, k), Err(SymError::Cycle)));
        let mut damaged = dict;
        damaged.push(0);
        assert!(SymArena::dictionary_heads(&damaged, k).is_err());
    }

    #[test]
    fn cycles_forward_references_and_unknown_tags_fail_closed() {
        let mut a = SymArena::new();
        let k = crate_a();
        let inst = a.intern(k, Node::Instance { def: def("f"), args: vec![] }).unwrap();
        let _plain = a.intern(k, Node::Plain { base: inst }).unwrap();
        let dict = a.encode_dict();
        // node 1 (Plain) references node 0: point it at itself, then at a later node
        let at = dict.len() - 4;
        for bad in [1u32, 2, 7] {
            let mut d = dict.clone();
            d[at..].copy_from_slice(&bad.to_le_bytes());
            assert_eq!(SymArena::decode_dict(&d).unwrap_err(), SymError::Cycle, "reference to {bad}");
        }
        // a reference to no node when interning
        assert_eq!(a.intern(k, Node::Plain { base: SymRef(99) }).unwrap_err(), SymError::Missing);
        // a node twice in one dictionary
        let mut twice = dict.clone();
        twice[2..6].copy_from_slice(&3u32.to_le_bytes());
        let first_len = 2 + 32 + 8 + u64::from_le_bytes(dict[40..48].try_into().unwrap()) as usize;
        twice.extend_from_slice(&dict[6..6 + first_len]);
        assert_eq!(SymArena::decode_dict(&twice).unwrap_err(), SymError::NotCanonical("dictionary node twice"));
        // unknown tags at the top and nested
        let mut exp = a.expanded(SymRef(1));
        exp[0..2].copy_from_slice(&999u16.to_le_bytes());
        assert!(matches!(SymArena::new().intern_expanded(&exp), Err(SymError::Wire(WireError::UnknownTag { field: "symbol tag", .. }))));
        let mut exp = a.expanded(SymRef(1));
        exp[42..44].copy_from_slice(&0u16.to_le_bytes());
        assert!(matches!(SymArena::new().intern_expanded(&exp), Err(SymError::Wire(WireError::UnknownTag { .. }))));
        // every truncation and one trailing byte refused, leaving the arena empty
        let exp = a.expanded(SymRef(1));
        for n in 0..exp.len() {
            let mut b = SymArena::new();
            assert!(b.intern_expanded(&exp[..n]).is_err());
            assert!(b.is_empty());
        }
        let mut long = exp.clone();
        long.push(0);
        assert!(SymArena::new().intern_expanded(&long).is_err());
        // a hostile nesting depth is refused, not followed
        let mut deep = SymArena::new();
        let mut r = deep.intern(k, Node::Detached { def: def("d"), args: vec![], parent: None }).unwrap();
        for _ in 0..MAX_DEPTH + 1 {
            r = deep.intern(k, Node::Detached { def: def("d"), args: vec![], parent: Some(r) }).unwrap();
        }
        let mut b = SymArena::new();
        assert_eq!(b.intern_expanded(&deep.expanded(r)), Err(SymError::Wire(WireError::Invalid { field: "symbol depth" })));
        assert!(b.is_empty());
    }

    #[test]
    fn structure_rules_refuse_meaningless_nodes() {
        let mut a = SymArena::new();
        let k = crate_a();
        let inst = a.intern(k, Node::Instance { def: def("f"), args: vec![] }).unwrap();
        let glue = a.intern(k, Node::DropGlue { ty: ty("S") }).unwrap();
        let plain = a.intern(k, Node::Plain { base: inst }).unwrap();
        let alias = a.intern(k, Node::Alias { kind: AliasKind::MonoFold, def: def("g"), args: vec![], target: inst }).unwrap();
        let sym = a.intern(k, Node::Symbolic { kind: SymbolicKind::Foreign, name: b"puts"[..].into() }).unwrap();
        let bad = [
            (Digest32::ZERO, Node::Instance { def: def("f"), args: vec![] }),
            (k, Node::Plain { base: plain }),
            (k, Node::Ctfe { base: sym }),
            (crate_b(), Node::Ctfe { base: inst }),
            (k, Node::Sandbox { base: inst, policy: Digest32::ZERO, transforms: 0 }),
            (k, Node::Alias { kind: AliasKind::TupleCtor, def: def("h"), args: vec![], target: alias }),
            (k, Node::Closure { owner: glue, place: OwnerPlace::Ordinal { ordinal: 0, fingerprint: 0 }, captures: vec![] }),
            (k, Node::DropPlan(Box::new(DropPlanNode { user_drop: Some(UserDrop { key: glue, may_unwind: false }), shape: DropShape::Flat(vec![]) }))),
            (k, Node::DropPlan(Box::new(DropPlanNode { user_drop: None, shape: DropShape::Flat(vec![DropStep { off: 0, callee: inst, may_unwind: false, packed_copy: None, count: 1, stride: 0 }]) }))),
            (k, Node::DropPlan(Box::new(DropPlanNode { user_drop: None, shape: DropShape::Flat(vec![DropStep { off: 0, callee: glue, may_unwind: false, packed_copy: None, count: 0, stride: 0 }]) }))),
            (k, Node::DropPlan(Box::new(DropPlanNode { user_drop: None, shape: DropShape::Direct { tag: TagAt { off: 0, bytes: 1, signed: false }, variants: vec![(2, vec![]), (1, vec![])] } }))),
            (k, Node::Instance { def: def("f"), args: vec![Arg::Const { ty: ty("u8"), value: Box::new(ValTree::Leaf { size: 1, signed: false, bits: 256 }) }] }),
            (k, Node::Instance { def: def("f"), args: vec![Arg::Const { ty: ty("u8"), value: Box::new(ValTree::Leaf { size: 3, signed: false, bits: 0 }) }] }),
        ];
        for (krate, node) in bad {
            let n = a.len();
            assert!(a.intern(krate, node.clone()).is_err(), "{node:?}");
            assert_eq!(a.len(), n);
        }
        // a non-canonical bool is refused on decode
        let once = a.intern(k, Node::ClosureOnceShim { call_once: def("c"), closure: def("d"), track_caller: true, args: vec![] }).unwrap();
        let mut exp = a.expanded(once);
        let at = exp.len() - 5;
        assert_eq!(exp[at], 1);
        exp[at] = 2;
        assert_eq!(SymArena::new().intern_expanded(&exp).unwrap_err(), SymError::NotCanonical("bool"));
    }

    #[test]
    fn short_prefixes_resolve_by_full_digest_or_fail_closed() {
        let mut s = ShortIndex::default();
        let mut d1 = Digest32([5; 32]);
        let mut d2 = d1;
        d2.0[31] = 6;
        s.insert(d1, SymRef(0));
        s.insert(d1, SymRef(0));
        assert_eq!(s.get(&ShortIndex::short(&d1)).unwrap(), Some((d1, SymRef(0))));
        s.insert(d2, SymRef(1));
        assert_eq!(s.get(&ShortIndex::short(&d1)).unwrap_err(), SymError::Ambiguous);
        d1.0[0] = 9;
        assert_eq!(s.get(&ShortIndex::short(&d1)).unwrap(), None);
        // the arena answers short and full lookups
        let mut a = SymArena::new();
        let r = a.intern(crate_a(), Node::Instance { def: def("f"), args: vec![] }).unwrap();
        assert_eq!(a.lookup_short(&ShortIndex::short(&a.sym(r))).unwrap(), Some(r));
        assert_eq!(a.lookup(&a.sym(r)), Some(r));
        let next = a.intern(crate_a(), Node::Plain { base: r }).unwrap();
        let short = ShortIndex::short(&a.sym(next));
        assert_eq!(a.lookup_short(&short).unwrap(), Some(next));
        a.truncate(1);
        assert_eq!(a.lookup_short(&short).unwrap(), None);
    }

    #[test]
    fn sharing_keeps_one_hop_reverse_lists_and_detaches_on_change() {
        let mut a = SymArena::new();
        let k = crate_a();
        let syms: Vec<Digest32> = (0..4).map(|i| { let r = a.intern(k, Node::Instance { def: def(&format!("f{i}")), args: vec![] }).unwrap(); a.sym(r) }).collect();
        let base = a.lookup(&syms[0]).unwrap();
        let ctfe = a.intern(k, Node::Ctfe { base }).unwrap();
        let mut t = SharingTable::default();
        let s = |l: usize, e: usize, v: Vec<Digest32>, d: Vec<Digest32>| Sharing { logical: syms[l], exemplar: syms[e], validation: v, deps: d };
        t.insert(&a, s(1, 0, vec![crate_b(), crate_b()], vec![k])).unwrap();
        t.insert(&a, s(2, 0, vec![], vec![])).unwrap();
        assert_eq!(t.get(&syms[1]).unwrap().validation, vec![crate_b()]);
        let mut both = vec![syms[1], syms[2]];
        both.sort();
        assert_eq!(t.logicals_of(&syms[0]), &both[..]);
        // cycles and chains: a logical as exemplar, an exemplar as logical, itself
        assert_eq!(t.insert(&a, s(0, 1, vec![], vec![])).unwrap_err(), SymError::Cycle);
        assert_eq!(t.insert(&a, s(3, 1, vec![], vec![])).unwrap_err(), SymError::Cycle);
        assert_eq!(t.insert(&a, s(3, 3, vec![], vec![])).unwrap_err(), SymError::Cycle);
        // a missing exemplar, a mode mismatch
        assert_eq!(t.insert(&a, Sharing { logical: syms[3], exemplar: Digest32([0xee; 32]), validation: vec![], deps: vec![] }).unwrap_err(), SymError::Missing);
        assert!(t.insert(&a, Sharing { logical: a.sym(ctfe), exemplar: syms[3], validation: vec![], deps: vec![] }).is_err());
        // a change of a validation or dependency crate detaches exactly its sharings
        assert_eq!(t.invalidate_crate(&crate_b()), vec![syms[1]]);
        assert!(t.get(&syms[1]).is_none());
        assert_eq!(t.logicals_of(&syms[0]), &[syms[2]][..]);
        assert_eq!(t.invalidate_exemplar(&syms[0]), vec![syms[2]]);
        assert!(t.logicals_of(&syms[0]).is_empty());
    }

    #[test]
    fn a_borrowed_twin_records_as_the_twin() {
        let mut a = SymArena::new();
        let k = crate_a();
        let base = a.intern(k, Node::Instance { def: def("f"), args: vec![] }).unwrap();
        let other = a.intern(k, Node::Instance { def: def("g"), args: vec![] }).unwrap();
        let twin = a.intern(k, Node::Plain { base }).unwrap();
        let b = TwinBorrow::new(&a, base, twin).unwrap();
        assert_eq!(b.record_owner(), twin);
        assert_ne!(b.record_owner(), base);
        assert!(TwinBorrow::new(&a, other, twin).is_err());
        assert!(TwinBorrow::new(&a, base, other).is_err());
    }

    #[test]
    fn dependency_targets_round_trip_and_unknown_never_certifies() {
        let all = [DepTarget::Code(Digest32([1; 32])), DepTarget::InlineOnly(Digest32([2; 32])), DepTarget::Symbolic(Digest32([3; 32])), DepTarget::SelfRef, DepTarget::Unknown];
        for t in all {
            let mut b = Vec::new();
            t.encode(&mut b);
            let mut r = WireReader::new(&b);
            assert_eq!(DepTarget::decode(&mut r).unwrap(), t);
            r.finish().unwrap();
            assert_eq!(t.certifies(), t != DepTarget::Unknown);
        }
        assert!(DepTarget::decode(&mut WireReader::new(&[1; 1].iter().chain(&[0u8; 32]).copied().collect::<Vec<_>>())).is_err());
        assert!(DepTarget::decode(&mut WireReader::new(&[6])).is_err());
    }
}

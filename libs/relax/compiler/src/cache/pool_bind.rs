//! The generation a code-only Unit is actually running. No store lookup occurs at join.
//! The selector lease covers cold bindings too. Only the chosen execution frontier has
//! runtime numbers, entry addresses and space for a single pre-front publication per slot.

use super::pool_cert::{self, Cert, FactEnv};
use super::pool_data::{self, DomainRehomer, ImageRefs};
use super::pool_identity::{CrateLogicalId, CrateRevId, DefPaths};
use super::pool_symbols::{Arg, DefBytes, DictionaryHead, DropPlanNode, InFilePlace, Node, OwnerPlace, SymArena, SymRef, TyBytes};
use super::{D, FnKey, IdentityDecoder, TyId, TyKind, Unit};
use crate::jit::{HydrateDemand, HydrateState};
use crate::program::{DefId, DefKind};
use relax_pool_wire::{Digest32, GenTuple, LoweringMode, PoolLease, SourceFence, TierVerdict, WireError, index::FunctionEntry, recipe::AppSeal};
use relax_types::instance::ShimKind;
use relax_types::typeck::ThinVec;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, OnceLock, RwLock, atomic::{AtomicU8, Ordering}};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    pub index: GenTuple,
    pub seal: AppSeal,
    pub source: SourceFence,
    pub root: CrateLogicalId,
    pub revision: CrateRevId,
    pub dispatch_abi: Digest32,
    pub routes_allocator: bool,
    pub ctors: Vec<Digest32>,
    pub main: Digest32,
    pub lang: Option<Digest32>,
}

/// In authenticated binding order. A prepared row consumes one runtime slot. Multiple
/// existing addresses for the same symbol must explicitly forward to the first one.
pub struct Binding<N = Arc<str>> {
    pub sym: Digest32,
    pub family: Digest32,
    pub name: N,
    pub prepared: bool,
    pub forward: Option<Digest32>,
}

pub struct Static {
    pub def: DefBytes,
    pub unbound: u32,
    pub address: u64,
    pub size: u64,
    pub initial: Option<u64>,
}

pub struct Tls {
    pub def: DefBytes,
    /// its storage order in the image (pool_data::Tls::order)
    pub order: u64,
    pub unbound: u32,
    pub value: u64,
    pub fixed: bool,
    pub init: Option<u32>,
}

pub struct Import {
    pub name: String,
    pub sym_id: u32,
    pub def: Option<DefBytes>,
}

#[derive(Default)]
pub struct Storage {
    /// Live image addresses and extents. Mapped launches transfer private
    /// initializers to Syms and release immutable staging bytes before dispatch.
    pub images: Option<DomainRehomer>,
    pub statics: Vec<Static>,
    pub tls: HashMap<Digest32, Tls>,
    pub imports: HashMap<Digest32, Import>,
    pub site_files: HashMap<u32, Digest32>,
    pub ro_addrs: Vec<u64>,
    pub const_copies: HashMap<Digest32, u64>,
}

pub struct Boot<A = SymArena, B = Vec<Binding>> {
    pub launch: Launch,
    pub lease: Arc<dyn PoolLease + Send + Sync>,
    /// Source and overlay mutations advance this under write exclusion before becoming
    /// visible. Readers never queue behind an edit.
    pub current: Arc<RwLock<SourceFence>>,
    pub arena: A,
    pub bindings: B,
    pub sharing: super::pool_symbols::SharingTable,
    pub storage: Storage,
}

/// Decoded evidence from the installed record. The linker resolves relocation symbols
/// in this unit before release. Dependency slots are in the frozen runtime namespace.
#[derive(Default)]
pub struct Links {
    pub symbols: Vec<u32>,
    pub taken: Vec<u32>,
    pub inlined: ThinVec<u32>,
    pub kept: ThinVec<u32>,
    pub nounwind: ThinVec<u32>,
    pub nocapture: ThinVec<u32>,
    pub summary_files: ThinVec<u64>,
    pub makes: Vec<u64>,
    /// Callees its hot sites reach through their body words, past their entries' reach marks.
    pub body_calls: Vec<u32>,
}

enum Selection {
    General(Box<FunctionEntry>),
    Mapped(TierVerdict),
}

pub struct Object {
    selection: Selection,
    /// Full synchronized batch in the Unit's code window, including islands.
    batch: Option<(u64, std::num::NonZeroU64)>,
    /// Only the linker can mark a synchronized body ready for admission.
    linked: bool,
    /// A slab's body whose record alone was read: `references`, `tls`, `imports`, `links.symbols` and
    /// most of `data` are unknown, not empty (`Bridge::operands`).
    pub(crate) slab_only: bool,
    /// Lazy reload fixtures publish synthetic bodies without a pool batch.
    #[cfg(test)]
    pub(crate) digest: Digest32,
    pub proof: Cert,
    pub exec_flags: u64,
    /// Full target identities are checked at relocation time. The frozen
    /// namespace gives every target one stable slot for this Unit's lifetime.
    pub references: Vec<u32>,
    pub data: ImageRefs,
    pub tls: ThinVec<Digest32>,
    pub imports: ThinVec<Digest32>,
    pub domain: u32,
    pub links: Links,
}

impl Object {
    pub(crate) fn new(entry: FunctionEntry, proof: Cert, exec_flags: u64, links: Links) -> Result<Self, WireError> {
        // Check the entire winner, including both certificate digests and the
        // payload locator, before relying on its immutable row for later edits.
        let selection = match proof.mapped_entry()? {
            Some(winner) if winner == entry => Selection::Mapped(entry.verdict),
            Some(_) => return Err(WireError::Invalid { field: "mapped entry mismatch" }),
            None => Selection::General(Box::new(entry)),
        };
        Ok(Self { selection, batch: None, linked: false, slab_only: false, #[cfg(test)] digest: Digest32::ZERO,
            proof, exec_flags, references: Vec::new(), data: ImageRefs::default(),
            tls: ThinVec::new(), imports: ThinVec::new(), domain: 0, links })
    }

    /// The caller has synchronized the batch containing this exact body and
    /// keeps the entire range immutable and pinned for the Unit's lifetime.
    pub(crate) unsafe fn linked_at(&mut self, batch: &crate::jit::PublishedPoolBatch, at: u64, len: u32) {
        self.linked = len != 0 && at.checked_sub(batch.base).and_then(|offset| offset.checked_add(u64::from(len)))
            .is_some_and(|end| end <= batch.len);
        self.batch = std::num::NonZeroU64::new(batch.len).map(|size| (batch.base, size));
        self.proof.release_reads();
    }

    /// A slab of the Unit, sealed and resident for its lifetime, holds this body.
    pub(crate) fn linked_in_slab(&mut self) {
        self.linked = true;
        self.slab_only = true;
        self.proof.release_reads();
    }

    /// What this body keeps in memory of its index entry and certificate, in bytes.
    #[cfg(test)]
    pub(crate) fn decoded_bytes(&self) -> usize {
        let entry = match &self.selection { Selection::General(_) => std::mem::size_of::<FunctionEntry>(), Selection::Mapped(_) => 0 };
        entry + self.proof.decoded_bytes()
    }

    pub(crate) fn batch_extent(&self) -> Option<(u64, u64)> {
        self.batch.map(|(base, len)| (base, len.get()))
    }

    pub fn entry(&self) -> Option<FunctionEntry> {
        match &self.selection {
            Selection::General(entry) => Some(**entry),
            Selection::Mapped(verdict) => self.proof.mapped_entry().ok()?.filter(|entry| entry.verdict == *verdict),
        }
    }

    pub fn verdict(&self) -> TierVerdict {
        match &self.selection {
            Selection::General(entry) => entry.verdict,
            Selection::Mapped(verdict) => *verdict,
        }
    }
}

pub struct Installed {
    pub epoch: u8,
    pub version: u32,
    pub code: u64,
    pub object: Arc<Object>,
}

struct Slot {
    binding: usize,
    mode: LoweringMode,
    fn_ptr_arg: bool,
    mapped_o3: bool,
    physical: u32,
    installed: OnceLock<Installed>,
}

impl Slot {
    fn alias_of(&self, id: u32) -> Option<u32> { (self.physical != id).then_some(self.physical) }
}

/// Cold slots need no mutable state until they are named or installed.
/// Group the installation cells so a cold probe can test the whole group
/// without allocating it, including during the runtime version snapshot.
enum BindingSlots {
    Dense(Vec<Slot>),
    Image {
        traits: Arc<[u8]>,
        forwards: HashMap<u32, u32>,
        groups: Box<[OnceLock<Box<[Slot]>>]>,
    },
}

impl BindingSlots {
    const GROUP: usize = relax_pool_wire::image::META_ROWS as usize;

    fn len(&self) -> usize {
        match self { Self::Dense(slots) => slots.len(), Self::Image { traits, .. } => traits.len() }
    }

    fn get(&self, i: usize) -> Option<&Slot> {
        match self {
            Self::Dense(slots) => slots.get(i),
            Self::Image { traits, forwards, groups, .. } => {
                let group = groups.get(i / Self::GROUP)?;
                let start = i / Self::GROUP * Self::GROUP;
                group.get_or_init(|| {
                    let _kept = crate::zone_alloc::kept();
                    (start..traits.len().min(start + Self::GROUP)).map(|binding| {
                        use relax_pool_wire::image::FastBootPlan;
                        let flags = traits[binding];
                        let id = binding as u32;
                        let mode = LoweringMode::from_u8(flags & FastBootPlan::MODE).expect("two-bit lowering mode");
                        Slot { binding, mode, physical: forwards.get(&id).copied().unwrap_or(id),
                            fn_ptr_arg: flags & FastBootPlan::FN_PTR != 0, mapped_o3: flags & FastBootPlan::O3 != 0,
                            installed: OnceLock::new() }
                    }).collect()
                }).get(i - start)
            }
        }
    }

    fn installed(&self, id: u32) -> Option<&Installed> {
        match self {
            Self::Dense(slots) => slots.get(slots.get(id as usize)?.physical as usize)?.installed.get(),
            Self::Image { forwards, groups, .. } => {
                let index = forwards.get(&id).copied().unwrap_or(id) as usize;
                groups.get(index / Self::GROUP)?.get()?.get(index % Self::GROUP)?.installed.get()
            }
        }
    }

    /// Every slot. A mapped image's cold groups come into being on the way: `resident` for a
    /// walk that wants installed bodies.
    fn iter(&self) -> impl Iterator<Item = &Slot> + Clone {
        (0..self.len()).map(|i| &self[i])
    }

    /// The slots that exist, with their ids. An installed slot is always one of them.
    fn resident(&self) -> impl Iterator<Item = (usize, &Slot)> + Clone {
        let (dense, groups) = match self {
            Self::Dense(slots) => (&slots[..], &[][..]),
            Self::Image { groups, .. } => (&[][..], &groups[..]),
        };
        let groups = groups.iter().enumerate().filter_map(|(g, cell)| Some((g * Self::GROUP, &cell.get()?[..])));
        std::iter::once((0, dense)).chain(groups)
            .flat_map(|(start, slots)| slots.iter().enumerate().map(move |(i, slot)| (start + i, slot)))
    }
}

impl std::ops::Index<usize> for BindingSlots {
    type Output = Slot;
    fn index(&self, i: usize) -> &Slot { self.get(i).expect("pool slot") }
}

pub(crate) enum Dictionary {
    Owned(SymArena),
    Projected(Arc<pool_cert::ProofMap>, Vec<DictionaryHead>),
}

/// Only hydration needs the structural nodes and reverse FnKey projection.
/// The mapped dispatch namespace remains usable throughout that decode.
pub struct PinnedDictionary {
    ready: OnceLock<Result<Structural, &'static str>>,
}

struct Structural {
    arena: SymArena,
    lookup: HashMap<u64, SymRef>,
    collisions: HashMap<SymRef, SymRef>,
}

/// A projected page already contains all the slot identities in dense runtime order. Its names
/// stay there too: a slot copies its own out as it first gets code (`Unit::name_pool_slots`).
pub struct FrozenBindings(BySymbol);

enum BySymbol {
    Selected { index: HashMap<Digest32, (usize, Option<u32>)>, rows: Vec<Binding> },
    Mapped { page: Arc<pool_cert::ProofMap>, count: usize },
}

impl FrozenBindings {
    fn lookup(&self, sym: &Digest32) -> Option<(usize, Option<u32>)> {
        match &self.0 {
            BySymbol::Selected { index, .. } => index.get(sym).copied(),
            BySymbol::Mapped { page, count } => {
                let id = page.slot(*count, sym)?;
                Some((id as usize, Some(id)))
            }
        }
    }

    fn len(&self) -> usize {
        match &self.0 {
            BySymbol::Selected { rows, .. } => rows.len(),
            BySymbol::Mapped { count, .. } => *count,
        }
    }

    /// A mapped name is read, and its block checked, only here.
    pub(crate) fn name(&self, i: usize) -> Option<Cow<'_, str>> {
        match &self.0 {
            BySymbol::Selected { rows, .. } => Some(Cow::Borrowed(&*rows.get(i)?.name)),
            BySymbol::Mapped { page, count } => {
                if i >= *count { return None; }
                page.name(&page.row(i as u32).ok()?).ok()
            }
        }
    }

    /// An archive names a slot's function without the rest of its row.
    fn archive(&self) -> Option<&super::pool_app::ArchiveApp> {
        if let BySymbol::Mapped { page, .. } = &self.0 { page.image()?.archive() } else { None }
    }

    /// The binding without its name.
    pub(crate) fn get(&self, i: usize) -> Option<Binding<()>> {
        match &self.0 {
            BySymbol::Selected { rows, .. } => {
                let row = rows.get(i)?;
                Some(Binding { sym: row.sym, family: row.family, name: (), prepared: row.prepared, forward: row.forward })
            }
            BySymbol::Mapped { page, count } => {
                if i >= *count { return None; }
                let row = page.row(i as u32).ok()?;
                // The rows of an archive have its launch's names.
                let sym = |slot, row: relax_pool_wire::fast::FastColdRow| match self.archive() { Some(app) => app.sym(slot).ok(), None => Some(row.sym) };
                let forward = if row.alias_target == u32::MAX { None } else { Some(sym(row.alias_target, page.row(row.alias_target).ok()?)?) };
                Some(Binding { sym: sym(i as u32, row)?, family: row.family, name: (), prepared: true, forward })
            }
        }
    }

    pub(crate) fn named(&self, i: usize) -> Option<Binding<Cow<'_, str>>> {
        let Binding { sym, family, prepared, forward, .. } = self.get(i)?;
        Some(Binding { sym, family, name: self.name(i)?, prepared, forward })
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = Binding<()>> + '_ {
        (0..self.len()).map(|i| self.get(i).expect("authenticated binding"))
    }

    pub(crate) fn matches(&self, page: &Arc<pool_cert::ProofMap>, slot: u32, row: &relax_pool_wire::fast::FastColdRow) -> bool {
        match &self.0 {
            BySymbol::Selected { index, rows } => index.get(&row.sym).is_some_and(|&(i, id)|
                id == Some(slot) && rows.get(i).is_some_and(|r| r.family == row.family)),
            BySymbol::Mapped { page: own, count } => Arc::ptr_eq(own, page)
                && if let Some(image) = page.image() {
                    image.total_syms() as usize == *count && image.slot(&row.sym) == Ok(Some(slot))
                } else { page.direct_slots.get().is_some_and(|&n| n as usize == *count && slot < n) },
        }
    }
}

const BOOT: u8 = 0;
const STAGING: u8 = 1;
const CLOSED: u8 = 2;
const SUSPENDED: u8 = 3;

/// Only a demand may request or fail hydration. A pending link belongs to a
/// child launch not yet committed: its caller records the tier on commit.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkCause { Demand, Observed, Predicted, Pending }

/// Proof of admission in one frozen namespace. Only the owner can check
/// live symbols, the source fence and dispatch versions at publication.
pub(crate) struct Admission<'a> {
    bridge: &'a Bridge,
    id: u32,
    object: Arc<Object>,
    name: Option<&'a Arc<str>>,
    names: SlotNames,
}

/// The body a slab has for a physical slot, as the pool states it.
pub(crate) struct SlabBody<'a> {
    pub row: Admission<'a>,
    pub code: u64,
    pub len: u32,
}

/// The names of a slot and its aliases, read before the owner turn that installs them. None: unnamed.
pub(crate) type SlotNames = Vec<(u32, Option<Arc<str>>)>;

/// How often a publication read a name on the owner.
#[cfg(test)]
pub(crate) static OWNER_NAME_READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl Admission<'_> {
    pub(crate) fn named(mut self, names: SlotNames) -> Self {
        self.names = names;
        self
    }
    pub(crate) fn id(&self) -> u32 { self.id }
    pub(crate) fn object(&self) -> &Arc<Object> { &self.object }
}

pub struct Bridge {
    pub boot: Boot<PinnedDictionary, FrozenBindings>,
    session: Arc<crate::Session>,
    slots: BindingSlots,
    families: OnceLock<crate::fxhash::HashMap<Digest32, u32>>,
    aliases: HashMap<u32, Vec<u32>>,
    /// Every physical slot has its final tier in this sealed generation: a
    /// verified O3 winner, or a cold O1 body a precompile's walk vouches for.
    pub(crate) complete_o3: bool,
    epoch: AtomicU8,
    rebound: RwLock<crate::fxhash::HashMap<u32, u32>>,
    /// By slot: what the code of a `slab_only` body names, once real-time code reached it.
    pub(crate) operands: std::sync::Mutex<HashMap<u32, Arc<Object>>>,
    pub(crate) sparse_storage: OnceLock<Box<SparseStorage>>,
    statics: HashMap<Arc<[u8]>, usize>,
    tls: HashMap<Arc<[u8]>, Digest32>,
    foreign: HashMap<Arc<[u8]>, u32>,
}

/// Reverse references into the pinned image. File ids and symbols belong
/// to the live Unit and remain valid across source revisions.
pub(crate) struct SparseStorage {
    pending: HashMap<Digest32, Vec<u32>>,
    lowest_pending: u32,
    pub(crate) sites: HashMap<u32, Vec<usize>>,
    pub(crate) data: crate::syms::SnapshotDataRefs,
    #[cfg(test)]
    pub(crate) visited_sites: std::sync::atomic::AtomicUsize,
}

/// Walk the topologically ordered owner chain shared by demand and reload.
/// The owner whose front lowers `key`, its substitutions, and whether the
/// backend synthesizes the body from the owner's declaration (a shim).
pub(crate) fn owner_instance(arena: &SymArena, mut key: SymRef) -> Option<(&DefBytes, &[Arg], bool)> {
    loop {
        key = match arena.node(key) {
            Node::Instance { def, args } | Node::Detached { def, args, .. } | Node::Alias { def, args, .. } => return Some((def, args, false)),
            Node::FnPtrShim { def, args, .. } | Node::FnPtrAsPtrShim { def, args, .. } | Node::FnPtrFromPtrShim { def, args, .. }
            | Node::ReifyShim { def, args, .. } | Node::VTableShim { def, args }
            | Node::ClosureOnceShim { closure: def, args, .. } => return Some((def, args, true)),
            Node::Closure { owner, .. } => *owner,
            Node::Coroutine(c) => c.owner,
            Node::Plain { base } | Node::Ctfe { base } | Node::Sandbox { base, .. } => *base,
            Node::DropGlue { .. } | Node::CloneGlue { .. } | Node::CtorGlue { .. } | Node::DropPlan(_)
            | Node::Symbolic { .. } => return None,
        };
    }
}

pub(crate) fn owner_def(arena: &SymArena, key: SymRef) -> Option<&DefBytes> {
    owner_instance(arena, key).map(|(def, ..)| def)
}

/// A copied instance need never have a runtime slot. Index all definitions
/// that can change its lowering, including generic arguments and the parts
/// of synthesized drop plans, without opening their source files.
pub(crate) fn proof_keys(arena: &SymArena, key: SymRef) -> Option<BTreeSet<Digest32>> {
    struct Keys(BTreeSet<Digest32>);
    impl super::image::TypeVisitor for Keys {
        fn definition(&mut self, d: &mut D) -> Option<()> {
            self.0.insert(super::pool_pack::digest(d.bytes()?));
            Some(())
        }
        fn file(&mut self, d: &mut D) -> Option<()> {
            self.0.insert(Digest32(d.take(32)?.try_into().ok()?));
            Some(())
        }
    }
    let mut keys = Keys(BTreeSet::new());
    super::pool_dag::visit_symbol(arena, key, &mut keys, |keys, r| {
        match arena.node(r) {
            node @ (Node::Closure { .. } | Node::Coroutine(_)) => {
                if let Some((_, OwnerPlace::InFile(p), _)) = node.closure() { keys.0.insert(p.file); }
            }
            Node::Plain { .. } | Node::Ctfe { .. } | Node::Sandbox { .. } => {}
            Node::ClosureOnceShim { call_once, closure, .. } => {
                keys.0.insert(super::pool_pack::digest(&call_once.0));
                keys.0.insert(super::pool_pack::digest(&closure.0));
            }
            _ => {
                if let Some(def) = owner_def(arena, r) { keys.0.insert(super::pool_pack::digest(&def.0)); }
            }
        }
        Some(())
    })?;
    Some(keys.0)
}

/// Whether `key` names an item of a crate outside `hidden`: its definition's, or one its
/// substitutions bring. An identity that cannot be read may name one.
pub(crate) fn names_shown(arena: &SymArena, key: SymRef, hidden: &crate::fxhash::HashSet<Digest32>) -> bool {
    struct Hidden<'a>(&'a crate::fxhash::HashSet<Digest32>);
    impl Hidden<'_> {
        fn holds(&self, def: &[u8]) -> Option<()> {
            super::pool_identity::DefPathId::namespace(def).filter(|k| self.0.contains(k)).map(|_| ())
        }
    }
    impl super::image::TypeVisitor for Hidden<'_> {
        fn definition(&mut self, d: &mut D) -> Option<()> { self.holds(d.bytes()?) }
        // (a closure's type also carries the fn that makes it)
        fn file(&mut self, d: &mut D) -> Option<()> { d.take(32).map(|_| ()) }
    }
    super::pool_dag::visit_symbol(arena, key, &mut Hidden(hidden), |hidden, r| match owner_def(arena, r) {
        Some(def) => hidden.holds(&def.0),
        None => Some(()),
    }).is_none()
}

/// The paths of the items a type names. A closure's names its fn, not its file.
struct Paths(BTreeSet<DefBytes>);

impl super::image::TypeVisitor for Paths {
    fn definition(&mut self, d: &mut D) -> Option<()> {
        self.0.insert(DefBytes(d.bytes()?.into()));
        Some(())
    }
    fn file(&mut self, d: &mut D) -> Option<()> { d.take(32).map(|_| ()) }
}

/// The logical crate of the item at `def`.
pub(crate) fn crate_of(def: &DefBytes) -> Option<Digest32> { super::pool_identity::DefPathId::namespace(&def.0) }

/// The items `key` names, as `proof_keys` finds them.
pub(crate) fn named_paths(arena: &SymArena, key: SymRef) -> Option<BTreeSet<DefBytes>> {
    let mut paths = Paths(BTreeSet::new());
    super::pool_dag::visit_symbol(arena, key, &mut paths, |paths, r| {
        if let Node::ClosureOnceShim { call_once, .. } = arena.node(r) { paths.0.insert(call_once.clone()); }
        paths.0.extend(owner_def(arena, r).cloned());
        Some(())
    })?;
    Some(paths.0)
}

/// A generic body need not see the crate supplying its substitutions. Discover
/// their paths before constructing a front, then decode the full identity there.
/// True last: a shim, which needs only its owner's declaration.
pub(crate) fn owner_paths(arena: &SymArena, key: SymRef) -> Result<Option<(&DefBytes, BTreeSet<DefBytes>, bool)>, String> {
    let Some((def, args, shim)) = owner_instance(arena, key) else { return Ok(None); };
    let mut paths = Paths(BTreeSet::new());
    super::pool_dag::visit_args(&mut paths, args).ok_or("invalid pool argument type")?;
    Ok(Some((def, paths.0, shim)))
}

/// The dictionary has a richer grammar than FnKey (aliases, closure
/// captures, and sandbox policies). Index the common structural projection
/// once, comparing complete keys on a hash hit.
fn projected(node: &Node) -> Cow<'_, Node> {
    Cow::Owned(match node {
        Node::Alias { def, args, .. } | Node::Detached { def, args, .. } =>
            Node::Instance { def: def.clone(), args: args.clone() },
        Node::Closure { owner, place, .. } => Node::Closure { owner: *owner, place: place.clone(), captures: Vec::new() },
        Node::Coroutine(c) => Node::Closure { owner: c.owner, place: c.place.clone(), captures: Vec::new() },
        Node::Sandbox { base, .. } => Node::Sandbox { base: *base, policy: Digest32::ZERO, transforms: 0 },
        _ => return Cow::Borrowed(node),
    })
}

fn node_hash(node: &Node) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    node.hash(&mut hash);
    hash.finish()
}

#[derive(Default)]
struct LookupEncoder {
    writes: Vec<super::TyTree>,
    spare: Vec<super::TyTree>,
}

impl super::IdentityEncoder for LookupEncoder {
    fn type_writes(&mut self) -> (&mut Vec<super::TyTree>, &mut Vec<super::TyTree>) { (&mut self.writes, &mut self.spare) }

    fn write_def(&mut self, u: &Unit, d: DefId, out: &mut super::E, _: &mut Vec<u32>) -> Option<()> {
        out.bytes(u.pool_path(d)?.bytes());
        Some(())
    }

    fn closure_place(&mut self, u: &Unit, owner: Option<DefId>, file: u32, expr: u32) -> Option<super::ClosurePlace> {
        // A launch ordinal can describe the same text in a different
        // source version. Reload pairs the new slot after checking captures.
        if u.prog.is_edit_version(file) { return None; }
        let item = super::closure_item(u, owner?);
        let ords = super::pool_closure_ords(u, file, crate::program::item_in_version(&u.prog, item, file)?)?;
        let ordinal = ords.iter().position(|&e| e == expr)? as u32;
        Some(super::ClosurePlace::Ordinal(ordinal, super::closure_text_only_fp(u, file, expr)?))
    }
}

impl LookupEncoder {
    fn ty(&mut self, u: &Unit, t: TyId) -> Option<TyBytes> {
        use super::IdentityEncoder;
        let mut bytes = super::E::default();
        self.enc_ty(u, t, &mut bytes, &mut Vec::new(), 0)?;
        Some(TyBytes(bytes.0.into()))
    }

    fn reference(&mut self, b: &Bridge, u: &Unit, key: &FnKey) -> Option<SymRef> {
        b.find(&self.node(b, u, key)?, false)
    }

    fn plan(&mut self, b: &Bridge, u: &Unit, id: crate::jit::DropPlanId) -> Option<Node> {
        use crate::lower::drop_plan::{self, DropCallee, DropPlan, EnumDropKind};
        use super::pool_symbols::{DropShape, DropStep, TagAt, UserDrop};
        if id.0 as usize >= u.drop_plans.len() { return None; }
        let plan = u.drop_plans.get_ref(id);
        let (DropPlan::Flat { user_drop: user, .. } | DropPlan::Enum { user_drop: user, .. }) = plan;
        let user_drop = match user {
            Some(d) => Some(UserDrop { key: self.reference(b, u, &d.key)?, may_unwind: d.may_unwind }),
            None => None,
        };
        let mut steps = |items: &[drop_plan::DropStep]| items.iter().map(|s| {
            let callee = match &s.callee {
                DropCallee::Key(key) => self.reference(b, u, key)?,
                DropCallee::Plan(child) if child.0 < id.0 => self.reference(b, u, &drop_plan::plan_key(u, *child))?,
                _ => return None,
            };
            Some(DropStep { callee, off: s.off, may_unwind: s.may_unwind, packed_copy: s.packed_copy,
                count: s.count, stride: s.stride })
        }).collect::<Option<Vec<_>>>();
        let tag = |off, bytes, signed| TagAt { off, bytes, signed };
        let shape = match plan {
            DropPlan::Flat { steps: flat, .. } => DropShape::Flat(steps(flat)?),
            DropPlan::Enum { kind, .. } => match *kind {
                EnumDropKind::Direct { tag_off, tag_bytes, tag_signed, ref variants } => DropShape::Direct {
                    tag: tag(tag_off, tag_bytes, tag_signed),
                    variants: variants.iter().map(|(v,s)| Some((*v, steps(s)?))).collect::<Option<_>>()?,
                },
                EnumDropKind::NicheUntaggedOnly { tag_off, tag_bytes, tag_signed, start, span, steps: ref s } =>
                    DropShape::NicheUntaggedOnly { tag: tag(tag_off, tag_bytes, tag_signed), start, span, steps: steps(s)? },
                EnumDropKind::NicheGeneral { tag_off, tag_bytes, tag_signed, start, span, ref untagged_steps, ref niche_variants } =>
                    DropShape::NicheGeneral { tag: tag(tag_off, tag_bytes, tag_signed), start, span,
                        untagged: steps(untagged_steps)?,
                        niche: niche_variants.iter().map(|(v,s)| Some((*v, steps(s)?))).collect::<Option<_>>()?,
                    },
            },
        };
        Some(Node::DropPlan(Box::new(DropPlanNode { user_drop, shape })))
    }

    fn node(&mut self, b: &Bridge, u: &Unit, key: &FnKey) -> Option<Node> {
        use crate::jit::{GLUE_CLONE, GLUE_CTOR, GLUE_DROP, GLUE_DROP_PLAN_BASE};
        use relax_types::instance::{ReifyReason, ShimKind};
        use super::pool_symbols::ReifyReason as Reason;
        use super::IdentityEncoder;
        let path = |d| Some(DefBytes(u.pool_path(d)?.bytes().into()));
        let mut args = |ts: &[TyId]| ts.iter().map(|&t| self.ty(u, t).map(Arg::Ty)).collect::<Option<Vec<_>>>();
        let base = |id: u32| b.ready_arena()?.lookup(&b.symbol(id)?);
        Some(match key {
            FnKey::Inst(d, ts) => Node::Instance { def: path(*d)?, args: args(ts)? },
            FnKey::Plain(id) => Node::Plain { base: base(*id)? },
            FnKey::Ctfe(id) => Node::Ctfe { base: base(*id)? },
            FnKey::Sandbox(id) => Node::Sandbox { base: base(*id)?, policy: Digest32::ZERO, transforms: 0 },
            FnKey::Closure(file, expr, id) => {
                let (_, d) = super::closure_owner(u, *id)?;
                let owner = base(*id).or_else(|| self.reference(b, u, &u.published_slot_key(*id)?))?;
                let super::ClosurePlace::Ordinal(ordinal, fingerprint) = self.closure_place(u, Some(d), *file, *expr)? else { return None };
                Node::Closure { owner, place: OwnerPlace::Ordinal { ordinal, fingerprint }, captures: vec![] }
            }
            FnKey::Glue(g, t) => match *g {
                g if crate::jit::is_drop_plan_glue(g) => self.plan(b, u, crate::jit::drop_plan_id(g))?,
                GLUE_DROP => Node::DropGlue { ty: self.ty(u, *t)? },
                GLUE_CLONE => Node::CloneGlue { ty: self.ty(u, *t)? },
                n if (GLUE_CTOR..GLUE_DROP_PLAN_BASE).contains(&n) => Node::CtorGlue { variant: n - GLUE_CTOR, fn_ptr: self.ty(u, *t)? },
                _ => return None,
            },
            FnKey::Shim(shim) => {
                let args = args(&shim.args)?;
                match shim.kind {
                    ShimKind::DropGlue(..) | ShimKind::Clone(..) => return None,
                    ShimKind::VTable(d) => Node::VTableShim { def: path(d)?, args },
                    ShimKind::Reify(d, reason) => Node::ReifyShim { def: path(d)?, args, reason: match reason {
                        None => Reason::Absent, Some(ReifyReason::FnPtr) => Reason::FnPtr, Some(ReifyReason::Vtable) => Reason::Vtable,
                    }},
                    ShimKind::FnPtr(d, t) => Node::FnPtrShim { def: path(d)?, fn_ptr: Box::new(self.ty(u, t)?), args },
                    ShimKind::FnPtrAsPtr(d, t) => Node::FnPtrAsPtrShim { def: path(d)?, fn_ptr: Box::new(self.ty(u, t)?), args },
                    ShimKind::FnPtrFromPtr(d, t) => Node::FnPtrFromPtrShim { def: path(d)?, fn_ptr: Box::new(self.ty(u, t)?), args },
                    ShimKind::ClosureOnce { call_once, closure, track_caller } => Node::ClosureOnceShim {
                        call_once: path(call_once)?, closure: path(closure)?, track_caller, args },
                }
            }
        })
    }
}

impl Structural {
    fn new(arena: SymArena, rows: &FrozenBindings, sharing: &super::pool_symbols::SharingTable) -> Result<Self, &'static str> {
        let mut lookup = HashMap::with_capacity(arena.len());
        let mut collisions = HashMap::new();
        let mut pending = Vec::new();
        let mut seen = vec![false; arena.len()];
        for i in 0..rows.len() {
            let row = rows.get(i).ok_or("missing pool binding")?;
            if !row.prepared { continue; }
            let key = arena.lookup(&row.sym).ok_or("missing prepared identity")?;
            // An archive's row names its node in the archive, and its symbol was hashed from that node.
            match &rows.0 {
                BySymbol::Mapped { page, .. } if page.image().is_none_or(|image| image.archive().is_none()) => {
                    let ordinal = page.row(i as u32).map_err(|_| "missing projected identity")?.flags;
                    if key.index() + 1 != ordinal as usize { return Err("wrong projected identity"); }
                }
                _ => {}
            }
            let node = arena.node(key);
            if let Node::Alias { target, .. } = node {
                if row.forward != Some(arena.sym(*target)) { return Err("invalid lookup alias"); }
            } else if !node.has_code() || row.family.is_zero() {
                return Err("non-executable pool slot");
            } else if row.forward != Some(row.sym) && row.forward != sharing.get(&row.sym).map(|s| s.exemplar) {
                return Err("unproved pool sharing");
            }
            pending.push(key);
            while let Some(r) = pending.pop() {
                if std::mem::replace(&mut seen[r.index()], true) { continue; }
                let row = arena.node(r);
                if let Some(old) = lookup.insert(node_hash(&projected(row)), r) { collisions.insert(r, old); }
                pending.extend(row.children());
            }
        }
        Ok(Self { arena, lookup, collisions })
    }
}

impl Bridge {
    /// Called by the single front worker before staging or resolving its
    /// demanded root. A malformed dictionary can never expose a partial index.
    pub(crate) fn arena(&self) -> Result<&SymArena, &'static str> {
        let front = self.boot.arena.ready.get_or_init(|| {
            let BySymbol::Mapped { page, .. } = &self.boot.bindings.0 else { return Err("missing pool dictionary") };
            let _kept = crate::zone_alloc::kept();
            let arena = page.arena().map_err(|_| "invalid pool dictionary")?;
            let root = arena.lookup(&self.boot.launch.main).ok_or("missing pool root")?;
            if arena.krate(root) != self.boot.launch.root.0 { return Err("wrong pool root"); }
            Structural::new(arena, &self.boot.bindings, &self.boot.sharing)
        });
        front.as_ref().map(|f| &f.arena).map_err(|e| *e)
    }

    /// Until the guard drops, a pass over all installed bodies decodes each block of the image once.
    pub(crate) fn decoded(&self) -> impl Drop + '_ {
        struct Decoded<'a>(Option<&'a super::pool_index::MappedImage>);
        impl Drop for Decoded<'_> {
            fn drop(&mut self) { if let Some(image) = self.0 { image.release_decoded(); } }
        }
        let image = if let BySymbol::Mapped { page, .. } = &self.boot.bindings.0 { page.image() } else { None };
        if let Some(image) = image { image.retain_decoded(); }
        Decoded(image)
    }

    pub(super) fn mapped_dictionary(&self) -> Option<&[u8]> {
        let BySymbol::Mapped { page, .. } = &self.boot.bindings.0 else { return None };
        page.checked_dictionary().ok()
    }

    pub(crate) fn ready_arena(&self) -> Option<&SymArena> {
        Some(&self.boot.arena.ready.get()?.as_ref().ok()?.arena)
    }

    pub(crate) fn prepared_key(&self, u: &Unit, key: &FnKey) -> Option<u32> {
        let node = LookupEncoder::default().node(self, u, key)?;
        let key = self.find(&node, true)?;
        self.slot(self.ready_arena()?.sym(key))
    }

    fn find(&self, node: &Node, prepared: bool) -> Option<SymRef> {
        let front = self.boot.arena.ready.get()?.as_ref().ok()?;
        let mut at = *front.lookup.get(&node_hash(node))?;
        loop {
            crate::jit::jit_obs().inc_dict_rows_visited(1);
            if *projected(front.arena.node(at)) == *node && (!prepared || self.slot(front.arena.sym(at)).is_some()) {
                return Some(at);
            }
            at = *front.collisions.get(&at)?;
        }
    }
}

/// Slot identities and aliases depend only on the pinned launch, before
/// the receiver reserves any addresses.
pub(crate) struct BindingPlan {
    bindings: FrozenBindings,
    slots: BindingSlots,
    aliases: HashMap<u32, Vec<u32>>,
    /// Every physical slot holds its precompile's final tier (Bridge::complete_o3).
    complete_o3: bool,
}

pub(crate) enum BindingRows {
    Raw(Vec<Binding>),
    Checked(BindingPlan),
}

impl BindingPlan {
    pub(crate) fn new(launch: &Launch, arena: &Dictionary, bindings: Vec<Binding>) -> Result<Self, String> {
        let Dictionary::Owned(arena) = arena else { return Err("missing mapped slot names".into()) };
        let mut index: HashMap<Digest32, (usize, Option<u32>)> = HashMap::with_capacity(bindings.len());
        let mut slots = Vec::with_capacity(bindings.iter().filter(|r| r.prepared).count());
        let mut forwards = Vec::new();
        for (binding, row) in bindings.iter().enumerate() {
            let slot = row.prepared.then(|| u32::try_from(slots.len()).map_err(|_| "pool slot overflow")).transpose()?;
            if let Some(&(first, _)) = index.get(&row.sym) {
                let prior = &bindings[first];
                if !row.prepared || !prior.prepared || row.forward != Some(row.sym) || prior.family != row.family {
                    return Err("conflicting pool binding".into());
                }
            } else {
                index.insert(row.sym, (binding, slot));
            }
            let Some(physical) = slot else { continue };
            let key = arena.lookup(&row.sym).ok_or("missing prepared identity")?;
            let mode = arena.mode(key);
            let fn_ptr_arg = arena.node(key).fn_ptr_arg();
            if let Some(target) = row.forward { forwards.push((physical as usize, target)); }
            slots.push(Slot { binding, mode, physical, fn_ptr_arg, mapped_o3: false, installed: OnceLock::new() });
        }
        let bindings = FrozenBindings(BySymbol::Selected { index, rows: bindings });
        Self::finish(launch, bindings, slots, forwards)
    }

    /// The fast page already owns the checked symbol, family, alias and
    /// name columns of its `count` slots.
    pub(crate) fn for_page(launch: &Launch, arena: &Dictionary, page: Arc<pool_cert::ProofMap>,
        count: usize) -> Result<Self, String> {
        let bindings = FrozenBindings(BySymbol::Mapped { page: page.clone(), count });
        if let Some(image) = page.image() {
            let boot = &image.boot;
            if count != image.total_syms() as usize { return Err("wrong image slot count".into()); }
            for root in launch.ctors.iter().chain([&launch.main]).chain(launch.lang.iter()) {
                if bindings.lookup(root).is_none() { return Err("unprepared image root".into()); }
            }
            let mut forwards = HashMap::new();
            let mut aliases: HashMap<u32, Vec<u32>> = HashMap::new();
            for a in &boot.aliases {
                let stands = if let Some(app) = image.archive() {
                    // An alias shares its target's family by how an archive states it.
                    image.check_tier(a.slot_id, None).map_err(|_| "image alias row")?;
                    app.stands_for(a.slot_id, a.target).map_err(|_| "image alias row")?
                } else {
                    let row = image.row(a.slot_id).map_err(|_| "image alias row")?;
                    let base = image.row(a.target).map_err(|_| "image alias target")?;
                    row.alias_target == a.target && base.raw_len != 0 && base.family == row.family
                        && page.slot(count, &base.sym) == Some(a.target) && page.slot(count, &row.sym) == Some(a.slot_id)
                };
                if !stands || (boot.traits[a.slot_id as usize] ^ boot.traits[a.target as usize]) & relax_pool_wire::image::FastBootPlan::MODE != 0 {
                    return Err("invalid image alias".into());
                }
                forwards.insert(a.slot_id, a.target);
                aliases.entry(a.target).or_default().push(a.slot_id);
            }
            // The image attests that each body below O3 is its walk's deliberate cold decision.
            let complete_o3 = count != 0 && image.complete_o3();
            let groups = (0..count.div_ceil(BindingSlots::GROUP)).map(|_| OnceLock::new()).collect();
            let slots = BindingSlots::Image { traits: boot.traits.clone(), forwards, groups };
            return Ok(Self { bindings, slots, aliases, complete_o3 });
        }
        let verdict = |row: &relax_pool_wire::fast::FastColdRow, mode: LoweringMode| {
            (row.raw_len != 0 && row.alias_target == u32::MAX).then(|| page.function(row).ok()).flatten()
                .map(|f| f.verdict).filter(|v| v.mode == mode)
        };
        let winner = |v: Option<TierVerdict>| v.is_some_and(|v| v.rank >= relax_pool_wire::TierRank::O3Baseline);
        // Only a settled page vouches that its O1 bodies are the walk's cold
        // decisions (desktop Candidate::is_complete_o3). They are final as well.
        let cold = page.tables().is_ok_and(|t| t.is_settled());
        let settled = |v: Option<TierVerdict>| winner(v) || cold && v.is_some_and(super::pool_stream::cold_o1);
        let Dictionary::Projected(dictionary, heads) = arena else {
            // Older pages lack a dictionary ordinal. Rebuild the ordinary
            // structural index from the same authenticated rows.
            let mut rows = Vec::with_capacity(bindings.len());
            for i in 0..bindings.len() {
                let row = bindings.named(i).ok_or("missing fast slot")?;
                rows.push(Binding { sym: row.sym, family: row.family, name: row.name.into(), prepared: true, forward: row.forward });
            }
            let mut plan = Self::new(launch, arena, rows)?;
            let BindingSlots::Dense(slots) = &mut plan.slots else { return Err("non-dense legacy bindings".into()); };
            let mut complete_o3 = !slots.is_empty();
            for slot in slots {
                if slot.physical as usize != slot.binding { continue; }
                let row = page.row(slot.physical).map_err(|_| "missing fast slot")?;
                let v = verdict(&row, slot.mode);
                slot.mapped_o3 = winner(v);
                complete_o3 &= settled(v);
            }
            plan.complete_o3 = complete_o3;
            return Ok(plan);
        };
        if !Arc::ptr_eq(dictionary, &page) || page.direct_slots.get().copied().map(|n| n as usize) != Some(bindings.len()) {
            return Err("inconsistent projected page".into());
        }
        let mut slots = Vec::with_capacity(bindings.len());
        let mut seen = vec![false; heads.len()];
        let mut forwards = Vec::new();
        let mut complete_o3 = bindings.len() != 0;
        for binding in 0..bindings.len() {
            let physical = u32::try_from(binding).map_err(|_| "pool slot overflow")?;
            let row = page.row(physical).map_err(|_| "missing projected slot")?;
            let i = row.flags.checked_sub(1).ok_or("missing dictionary ordinal")? as usize;
            let head = heads.get(i).ok_or("invalid dictionary ordinal")?;
            if std::mem::replace(&mut seen[i], true) || row.sym == launch.main && !head.in_root {
                return Err("inconsistent projected identity".into());
            }
            let mode = head.tag.mode();
            let v = verdict(&row, mode);
            if let Some(target) = head.alias {
                let base = page.row(row.alias_target).map_err(|_| "missing projected alias target")?;
                if base.flags as usize != target.index() + 1 { return Err("invalid projected alias".into()); }
                forwards.push((binding, base.sym));
            } else if !head.tag.has_code() || row.alias_target != u32::MAX {
                return Err("non-executable projected slot".into());
            } else {
                complete_o3 &= settled(v);
            }
            slots.push(Slot { binding, mode, physical, fn_ptr_arg: head.fn_ptr_arg, mapped_o3: winner(v), installed: OnceLock::new() });
        }
        Ok(Self { complete_o3, ..Self::finish(launch, bindings, slots, forwards)? })
    }

    fn finish(launch: &Launch, bindings: FrozenBindings, mut slots: Vec<Slot>, forwards: Vec<(usize, Digest32)>) -> Result<Self, String> {
        let resolve = |sym: &Digest32| bindings.lookup(sym).and_then(|r| r.1);
        for root in launch.ctors.iter().chain([&launch.main]).chain(launch.lang.iter()) {
            if resolve(root).is_none() { return Err("unprepared launch root".into()); }
        }
        let mut aliases: HashMap<u32, Vec<u32>> = HashMap::new();
        for (i, target) in forwards {
            let phys = resolve(&target).ok_or("unprepared alias target")?;
            let base = &slots[phys as usize];
            if bindings.get(base.binding).ok_or("missing alias target")?.forward.is_some() || base.mode != slots[i].mode {
                return Err("cyclic or incompatible pool forwarding".into());
            }
            slots[i].physical = phys;
            aliases.entry(phys).or_default().push(i as u32);
        }
        Ok(Self { bindings, slots: BindingSlots::Dense(slots), aliases, complete_o3: false })
    }
}

impl Bridge {
    /// Before dispatch, on the owner of the fresh code-only unit.
    pub fn freeze(u: &mut Unit, boot: Boot) -> Result<Arc<Self>, String> {
        Self::freeze_with(u, boot, &relax_pool_wire::NeverCancel)
    }

    /// `freeze`, which a launch's cancellation can stop: discard the unit then.
    pub(crate) fn freeze_with(u: &mut Unit, boot: Boot, cancel: &dyn relax_pool_wire::Cancel) -> Result<Arc<Self>, String> {
        let Boot { launch, lease, current, arena, bindings, sharing, storage } = boot;
        let boot = Boot { launch, lease, current, arena: Dictionary::Owned(arena), bindings: BindingRows::Raw(bindings), sharing, storage };
        Self::freeze_checked(u, boot, cancel)
    }

    pub(crate) fn freeze_linked(u: &mut Unit, mut boot: Boot<Dictionary, BindingRows>, cancel: &dyn relax_pool_wire::Cancel) -> Result<Arc<Self>, String> {
        // A linked image has already checked each declaration and resolved
        // it by link name. Keep the first path's process symbol and give
        // aliases their own edit bindings. The linker budgeted one symbol
        // per descriptor, including the names it interned together.
        let mut first = HashMap::new();
        for (&def, import) in &boot.storage.imports {
            first.entry(import.sym_id).and_modify(|v: &mut Digest32| *v = (*v).min(def)).or_insert(def);
        }
        if first.len() != boot.storage.imports.len() {
            for (&def, import) in &mut boot.storage.imports {
                if boot.storage.images.is_none() || import.def.as_ref().is_none_or(|d| super::pool_pack::digest(&d.0) != def) {
                    return Err("unproved pool import alias".into());
                }
                if first[&import.sym_id] != def {
                    import.sym_id = u.syms.import_alias(import.sym_id).ok_or("invalid pool import alias")?.id;
                }
            }
        }
        Self::freeze_checked(u, boot, cancel)
    }

    fn freeze_checked(u: &mut Unit, boot: Boot<Dictionary, BindingRows>, cancel: &dyn relax_pool_wire::Cancel) -> Result<Arc<Self>, String> {
        let launch = &boot.launch;
        let selector = boot.lease.selector();
        if u.hydrate.state() != HydrateState::Deferred || u.hydrate.pool.get().is_some()
            || u.fns.len() != 0 || u.routes_allocator != launch.routes_allocator
            || selector.validate().is_err() || !(selector.current == launch.index || selector.previous == Some(launch.index))
            || launch.seal.source_seal != launch.source.seal || launch.source.seal.is_zero()
            || launch.root.0.is_zero() || launch.revision.0.is_zero() || launch.dispatch_abi.is_zero()
        { return Err("invalid pool launch or generation".into()); }
        // Not held over the slots' publication: an edit must not wait for that, and the launch
        // checks its source again before anything enters it.
        if *boot.current.try_read().map_err(|_| "source edit in progress")? != launch.source {
            return Err("pool source changed before launch".into());
        }
        let BindingPlan { bindings, slots, aliases, complete_o3 } = match boot.bindings {
            BindingRows::Raw(rows) => BindingPlan::new(launch, &boot.arena, rows)?,
            BindingRows::Checked(plan) => plan,
        };
        let mut statics = HashMap::new();
        let mut tls = HashMap::new();
        let mut foreign = HashMap::new();
        for (i, s) in boot.storage.statics.iter().enumerate() {
            statics.insert(s.def.0.clone(), i);
        }
        for (&key, t) in &boot.storage.tls {
            if tls.insert(t.def.0.clone(), key).is_some() { return Err("duplicate pool TLS".into()); }
        }
        let mut imports = HashSet::new();
        for f in boot.storage.imports.values() {
            use crate::syms::SymKind;
            if !matches!(u.syms.kind_ref(f.sym_id), Some(SymKind::Foreign(n) | SymKind::Missing(n)) if *n == f.name)
                || !imports.insert(f.sym_id) { return Err("invalid pool foreign symbol".into()); }
            if let Some(d) = &f.def {
                if foreign.insert(d.0.clone(), f.sym_id).is_some() { return Err("duplicate pool import".into()); }
            }
        }
        let Boot { launch, lease, current, arena, sharing, storage, .. } = boot;
        let ready = match (arena, &bindings.0) {
            (Dictionary::Owned(a), BySymbol::Selected { .. }) => OnceLock::from(Ok(Structural::new(a, &bindings, &sharing)?)),
            (Dictionary::Projected(page, _), BySymbol::Mapped { page: frozen, .. }) if Arc::ptr_eq(&page, frozen) => OnceLock::new(),
            _ => return Err("pool binding plan changed before launch".into()),
        };
        let boot = Boot { launch, lease, current, arena: PinnedDictionary { ready }, bindings, sharing, storage };
        let b = Arc::new(Self { boot, session: u.session.clone(), slots, aliases, complete_o3, statics, tls, foreign,
            sparse_storage: OnceLock::new(), families: OnceLock::new(), epoch: AtomicU8::new(BOOT), rebound: RwLock::default(), operands: Default::default() });
        u.start_order.try_reserve(b.slots.len()).map_err(|e| e.to_string())?;
        match &b.boot.bindings.0 {
            BySymbol::Mapped { page, .. } if u.immutable_dispatch() => {
                if page.image().is_some() { u.prepare_pool_slot_code(b.slots.len(), cancel)?; }
                u.new_pool_slots_with(b.slots.len(), |_| None, true, cancel)?;
            }
            BySymbol::Mapped { .. } => return Err("mapped pool names need immutable dispatch".into()),
            BySymbol::Selected { rows, .. } => {
                let name = |i: usize| &rows[b.slots[i].binding].name;
                if u.immutable_dispatch() {
                    u.new_pool_slots_with(b.slots.len(), |i| Some(name(i)).filter(|n| !n.is_empty()).cloned(), false, cancel)?;
                } else {
                    u.new_slots_with_names(b.slots.len(), |i| name(i).as_ref());
                }
            }
        }
        u.hydrate.pool.set(b.clone()).unwrap_or_else(|_| unreachable!());
        Ok(b)
    }

    pub fn slot(&self, sym: Digest32) -> Option<u32> { self.boot.bindings.lookup(&sym)?.1 }
    pub fn binding(&self, sym: Digest32) -> Option<Binding<Cow<'_, str>>> { self.boot.bindings.named(self.boot.bindings.lookup(&sym)?.0) }
    pub(crate) fn binding_row(&self, sym: Digest32) -> Option<Binding<()>> { self.boot.bindings.get(self.boot.bindings.lookup(&sym)?.0) }
    pub(crate) fn slot_count(&self) -> usize { self.slots.len() }
    #[cfg(test)]
    pub(crate) fn mapped_o3(&self, id: u32) -> bool {
        self.slots.get(id as usize).is_some_and(|s| self.slots[s.physical as usize].mapped_o3)
    }
    pub(crate) fn fn_ptr_arg(&self, id: u32) -> bool {
        self.slots.get(id as usize).is_some_and(|s| s.fn_ptr_arg)
    }
    #[cfg(test)]
    pub(crate) fn slot_binding(&self, id: u32) -> Option<Binding<Cow<'_, str>>> {
        self.boot.bindings.named(self.slots.get(id as usize)?.binding)
    }
    /// Slot `id`'s binding without reading its name.
    pub(crate) fn slot_row(&self, id: u32) -> Option<Binding<()>> {
        self.boot.bindings.get(self.slots.get(id as usize)?.binding)
    }
    /// Borrow a diagnostic name from the pinned page without installing it.
    pub(crate) fn slot_name(&self, id: u32) -> Option<Cow<'_, str>> {
        self.boot.bindings.name(self.slots.get(id as usize)?.binding)
    }
    /// Only a prewarm worker needs the reverse mapping. Leave cold rows
    /// untouched at launch, then index each immutable physical slot once.
    pub(crate) fn family_slots<E: From<String>>(&self, ready: &dyn Fn() -> Result<(), E>)
        -> Result<&crate::fxhash::HashMap<Digest32, u32>, E> {
        if let Some(slots) = self.families.get() { return Ok(slots); }
        let _kept = crate::zone_alloc::kept();
        let mut out = crate::fxhash::HashMap::with_capacity_and_hasher(self.slots.len(), Default::default());
        for (i, slot) in self.slots.iter().enumerate() {
            if i % super::pool_record::SCAN == 0 { ready()?; }
            if slot.physical != i as u32 { continue; }
            let row = self.boot.bindings.get(slot.binding).ok_or_else(|| "missing physical pool slot".to_owned())?;
            out.entry(row.family).or_insert(slot.physical);
        }
        // A pause leaves no partial map, even if another worker races us.
        Ok(self.families.get_or_init(|| out))
    }
    pub(crate) fn mode(&self, id: u32) -> LoweringMode { self.slots[id as usize].mode }
    pub(crate) fn aliases(&self, id: u32) -> &[u32] { self.aliases.get(&id).map_or(&[], Vec::as_slice) }
    pub(crate) fn physical(&self, id: u32) -> u32 { self.slots[id as usize].physical }
    /// The symbol of slot `id`. Until a front has the identities, a startup slot of an archive that
    /// has no code yet answers with the name its row has (`ArchiveApp::launch_sym`), so that
    /// linking it hashes none.
    pub fn symbol(&self, id: u32) -> Option<Digest32> {
        match self.boot.bindings.archive() {
            Some(app) if self.ready_arena().is_none() && self.installed(id).is_none() => app.launch_sym(id).ok(),
            Some(app) => app.sym(id).ok(),
            None => Some(self.slot_row(id)?.sym),
        }
    }
    /// The names `publish_group` gives physical `id` and its aliases, `own` the first if it is
    /// known. Reads and checks name blocks: never on the owner.
    pub(crate) fn slot_names(&self, id: u32, own: Option<Arc<str>>) -> Option<SlotNames> {
        let _kept = crate::zone_alloc::kept();
        let read = |id| {
            let name = self.slot_name(id)?;
            Some((id, (!name.is_empty()).then(|| crate::zone_alloc::slots_with(|| Arc::from(name)))))
        };
        let first = match own { Some(name) => (id, (!name.is_empty()).then_some(name)), None => read(id)? };
        std::iter::once(Some(first)).chain(self.aliases(id).iter().map(|&a| read(a))).collect()
    }
    pub(crate) fn installed_aliases(&self) -> Vec<u32> {
        let mut ids = Vec::new();
        for (&phys, aliases) in &self.aliases {
            if self.installed(phys).is_some() { ids.extend_from_slice(aliases); }
        }
        ids.sort_unstable();
        ids
    }
    pub fn installed(&self, id: u32) -> Option<&Installed> {
        self.slots.installed(id)
    }
    pub fn bound_symbol(&self, old: u32) -> Option<u32> { self.rebound.read().unwrap_or_else(|e| e.into_inner()).get(&old).copied() }

    fn accepts(&self, slot: &Slot, sym: Digest32, obj: &Object, env: &dyn FactEnv) -> bool {
        let links = &obj.links;
        if obj.references.iter().chain(&links.taken).chain(&links.inlined).chain(&links.kept).chain(&links.nounwind)
            .chain(&links.nocapture).any(|&id| id as usize >= self.slots.len()) { return false; }
        let Some(entry) = obj.entry() else { return false };
        // An archive's name and family are at hand: only the flags its row was checked by are left.
        // Its rows, so its proofs, have the launch's names. `sym` may be the symbol as well.
        let stated = match (self.boot.bindings.archive(), &self.boot.bindings.0) {
            (Some(app), BySymbol::Mapped { page, .. }) => page.image()
                .filter(|image| image.check_tier(slot.physical, Some(entry.verdict)).is_ok())
                .and_then(|_| {
                    let name = app.launch_sym(slot.physical).ok()?;
                    // Most callers give the launch's name: nothing else to read then.
                    if name != sym && app.is_sym(slot.physical, &sym) != Ok(true) { return None; }
                    Some((name, app.family(slot.physical).ok()?))
                }),
            _ => self.boot.bindings.get(slot.binding).filter(|row| row.sym == sym).map(|row| (row.sym, row.family)),
        };
        let Some((stated_sym, stated_family)) = stated else { return false };
        let linked = obj.linked;
        #[cfg(test)]
        let linked = linked || obj.batch.is_none() && !obj.digest.is_zero();
        entry.fn_code_key == stated_family && entry.verdict.verified && !entry.object_id.is_zero()
            && linked && !entry.cert_digest.is_zero()
            && pool_cert::admit(slot.mode, &entry.verdict).is_ok()
            && obj.proof.proves(&entry, &stated_sym, env)
            && obj.data.valid(self.boot.storage.images.as_ref(), obj.domain)
    }

    pub(crate) fn admit(&self, id: u32, sym: Digest32, object: Arc<Object>, env: &dyn FactEnv) -> Option<Admission<'_>> {
        let slot = self.slots.get(id as usize)?;
        if slot.physical != id || !self.accepts(slot, sym, &object, env) { return None; }
        let winner = match &self.boot.bindings.0 {
            BySymbol::Mapped { page, .. } => page.image().and_then(|i| i.startup.get(id as usize)).and_then(OnceLock::get),
            BySymbol::Selected { .. } => None,
        };
        // (`accepts` compared an archive's names)
        if self.boot.bindings.archive().is_none() && winner.is_some_and(|w| w.row.sym != sym) { return None; }
        Some(Admission { bridge: self, id, object, name: winner.map(|w| &w.name), names: Vec::new() })
    }

    pub(crate) fn accepts_symbols(&self, u: &Unit, obj: &Object) -> bool {
        let links = &obj.links;
        let storage = &self.boot.storage;
        links.symbols.iter().all(|&id| u.syms.kind_ref(id).is_some())
            && links.makes.iter().all(|&addr| u.syms.is_vtable(addr))
            && obj.tls.iter().all(|t| storage.tls.get(t).is_some_and(|place|
                matches!(u.syms.kind_ref(place.unbound), Some(crate::syms::SymKind::ThreadLocal(crate::program::NO_DEF)))
                    && u.syms.value(relax_backend::rir::Sym::new(place.unbound)) == place.value))
            && obj.imports.iter().all(|i| storage.imports.get(i).is_some_and(|import|
                matches!(u.syms.kind_ref(import.sym_id), Some(crate::syms::SymKind::Foreign(n) | crate::syms::SymKind::Missing(n)) if *n == import.name)))
    }

    /// The program owner supplies the linker's final, infallible release of a validated,
    /// synchronized body and its metadata. No decode, scheduling or waits inside release.
    /// Pre-front slots install exactly once. Promotions wait for Ready.
    pub fn publish(u: &mut Unit, sym: Digest32, version: u32, object: Arc<Object>,
        env: &dyn FactEnv, release: impl FnOnce(&mut Unit, u32)) -> bool {
        let gate = u.hydrate.clone();
        let Some(b) = gate.pool_bridge() else { return false };
        let Some(id) = b.slot(sym) else { gate.request(HydrateDemand::Host); return false };
        Self::publish_at(u, id, sym, version, object, Vec::new(), env, LinkCause::Demand, release)
    }

    /// The demand linker already elected a physical slot. Verify its
    /// frozen symbol in the same row as the family and proof.
    pub(crate) fn publish_at(u: &mut Unit, id: u32, sym: Digest32, version: u32, object: Arc<Object>,
        names: SlotNames, env: &dyn FactEnv, cause: LinkCause, release: impl FnOnce(&mut Unit, u32)) -> bool {
        let gate = u.hydrate.clone();
        let Some(b) = gate.pool_bridge() else { return false };
        let Some(row) = b.admit(id, sym, object, env) else {
            if cause == LinkCause::Demand {
                gate.request(if id as usize >= b.slots.len() { HydrateDemand::Host } else { HydrateDemand::Slot(id) });
            }
            return false;
        };
        Self::publish_group(u, &[(row.named(names), version)], cause, &relax_pool_wire::NeverCancel, |_| {
            let mut release = Some(release);
            Some(move |u: &mut Unit, id| release.take().unwrap()(u, id))
        })
    }

    /// One source read guard and one publication exclusion for an ordered
    /// set of physical slots. No dispatch word changes until every candidate,
    /// alias, version and resident name has passed admission.
    pub(crate) fn publish_group<F: FnMut(&mut Unit, u32)>(u: &mut Unit, rows: &[(Admission<'_>, u32)],
        cause: LinkCause, cancel: &dyn relax_pool_wire::Cancel, register: impl FnOnce(&mut Unit) -> Option<F>) -> bool {
        let gate = u.hydrate.clone();
        let Some(b) = gate.pool_bridge() else { return false };
        let refuse = |reason| {
            if cause == LinkCause::Demand { gate.request(reason); }
            false
        };
        let miss = || refuse(rows.first().map_or(HydrateDemand::Host, |r| HydrateDemand::Slot(r.0.id())));
        let Ok(current) = b.boot.current.try_read() else { return miss(); };
        if *current != b.boot.launch.source {
            drop(current);
            if cause == LinkCause::Demand { gate.mark_failed("pool source changed, restart required".into()); }
            return false;
        }
        let mut last = None;
        // Each row's aliases: most have none, and every step below asks for them.
        let aliases: Vec<&[u32]> = rows.iter().map(|(row, _)| b.aliases(row.id())).collect();
        for ((row, _), aliases) in rows.iter().zip(&aliases) {
            let id = row.id();
            if last >= Some(id) || !std::ptr::eq(row.bridge, b.as_ref()) || !b.accepts_symbols(u, row.object()) {
                return refuse(HydrateDemand::Slot(id));
            }
            last = Some(id);
            for (slot, name) in &row.names {
                let f = &mut u.fns[*slot as usize];
                if !f.is_name_pending(Ordering::Acquire) { continue; }
                f.name = name.clone();
                f.set_name_pending(false, Ordering::Release);
            }
            // A sealed winner owns its checked name. Only unresolved names
            // and aliases need the general page lookup.
            let f = &mut u.fns[id as usize];
            if f.is_name_pending(Ordering::Acquire) {
                if let Some(name) = row.name {
                    f.name = (!name.is_empty()).then(|| name.clone());
                    f.set_name_pending(false, Ordering::Release);
                } else {
                    #[cfg(test)]
                    OWNER_NAME_READS.fetch_add(1, Ordering::Relaxed);
                    if u.name_pool_slots([id]).is_err() { return miss(); }
                }
            }
            if !aliases.is_empty() && u.name_pool_slots(aliases.iter().copied()).is_err() { return miss(); }
        }
        gate.try_publish(|| {
            let epoch = b.epoch.load(Ordering::Acquire);
            if (epoch == CLOSED) != gate.is_ready() || epoch == CLOSED && gate.runtime_missing() || u.pool_call_stopped() { return false; }
            for (&(ref row, version), aliases) in rows.iter().zip(&aliases) {
                let id = row.id();
                let f = &u.fns[id as usize];
                if b.installed(id).is_some() || f.is_compiled() || f.version != version || version == u32::MAX
                    || aliases.iter().any(|&a| {
                        let f = &u.fns[a as usize];
                        f.is_compiled() || f.alias_of().is_some() || f.version != 0
                    }) { return false; }
            }
            // Register the whole batch under the same exclusion. Once it
            // succeeds, releasing every dispatch word is infallible.
            if cancel.cancelled() { return false; }
            let Some(mut release) = register(u) else { return false };
            for (&(ref row, version), aliases) in rows.iter().zip(&aliases) {
                let (id, object) = (row.id(), row.object());
                if u.pool_loop_idle(object.verdict()) && object.links.symbols.iter().any(|&s| u.syms.tier_slot(s) == Some(id)) {
                    u.reset_pool_loop(id, true);
                }
                release(u, id);
                let record = Installed { epoch, version: version + 1, code: u.fns[id as usize].code, object: object.clone() };
                b.slots[id as usize].installed.set(record).unwrap_or_else(|_| unreachable!());
                for &alias in *aliases { u.attach_alias(alias, id); }
            }
            true
        })
    }

    /// Enters bodies that their slots run from a slab already, as `publish_group` enters those it
    /// releases. Nothing is linked and no dispatch word changes: an alias goes on by the body the
    /// slab has for it (`slab_body`), and its entry pad stays its own. A slot that got another body
    /// since its row was read keeps that one. False: another publication is under way.
    pub(crate) fn adopt_slab_group(u: &mut Unit, rows: &[SlabBody<'_>], slab_body: impl Fn(u32) -> Option<u64>) -> Result<bool, String> {
        let gate = u.hydrate.clone();
        let b = gate.pool_bridge().ok_or("missing pool namespace")?;
        let current = b.boot.current.try_read().map_err(|_| "source edit while slab bodies are adopted")?;
        if *current != b.boot.launch.source || gate.state() == HydrateState::Failed || u.pool_stopped() {
            return Err("pool source changed or app exited, restart required".into());
        }
        let stamp = Unit::first_code_timestamp();
        let mut adopted = Ok(());
        let open = gate.try_publish(|| {
            adopted = (|| {
                let epoch = b.epoch.load(Ordering::Acquire);
                if epoch > STAGING { return Err("slab bodies adopted after the front".to_string()); }
                for SlabBody { row, code, len } in rows {
                    let (id, object) = (row.id(), row.object());
                    if !std::ptr::eq(row.bridge, b.as_ref()) { return Err("slab body of another launch".into()); }
                    if b.installed(id).is_some() || !u.runs_unlogged(id, *code) { continue; }
                    if !b.accepts_symbols(u, object) { return Err(format!("slab body of slot {id} with unbound storage")); }
                    u.adopt_slab_body(id, *code, *len, object.verdict(), stamp);
                    b.slots[id as usize].installed.set(Installed { epoch, version: 1, code: *code, object: object.clone() })
                        .unwrap_or_else(|_| unreachable!());
                    for &alias in b.aliases(id) {
                        match slab_body(alias).filter(|&at| u.runs_unlogged(alias, at)) {
                            Some(at) => u.adopt_slab_alias(alias, id, at),
                            None if u.runs_unlogged(alias, u.slots.stub(alias)) => u.attach_alias(alias, id),
                            None => return Err(format!("alias {alias} of slab slot {id} runs other code")),
                        }
                    }
                }
                Ok(())
            })();
            true
        });
        adopted.map(|()| open)
    }

    pub(crate) fn check_front(&self, ids: &FrontIds, session: &Arc<crate::Session>) -> Result<(), String> {
        if self.boot.launch != ids.launch || !Arc::ptr_eq(session, &self.session) {
            return Err("front does not match pinned launch".into());
        }
        // Decode inside the fallible staging transaction so a rejected
        // dictionary takes the same gate failure path as a mismatched front.
        self.arena()?;
        Ok(())
    }

    /// Whether the launch's one hydration began staging (begin): no other front can stage after it.
    pub fn staged(&self) -> bool { self.epoch.load(Ordering::Acquire) != BOOT }

    /// Single hydrator. Its epoch starts before the first private decode.
    pub(crate) fn begin(&self) -> Result<usize, String> {
        self.epoch.try_update(Ordering::AcqRel, Ordering::Acquire, |epoch| {
            matches!(epoch, BOOT | SUSPENDED).then_some(STAGING)
        }).map_err(|_| "pool hydration already started")?;
        Ok(self.slots.len())
    }

    /// The launch proof, including all rebound storage, survives front retirement.
    /// Later installs are allowed to have superseded the original image by now.
    pub(crate) fn suspend(&self) -> bool {
        self.epoch.compare_exchange(CLOSED, SUSPENDED, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    pub(crate) fn resume(&self) -> Result<(), String> {
        self.epoch.compare_exchange(STAGING, CLOSED, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ()).map_err(|_| "pool restore was not staged".into())
    }

    /// Called only under the gate's publication exclusion. Each cell belongs to this
    /// generation, including cells filled after staging started. Never consult a winner.
    pub(crate) fn close(&self, u: &Unit) -> Result<(), String> {
        self.epoch.compare_exchange(STAGING, CLOSED, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "pool publication already closed")?;
        if !Arc::ptr_eq(&self.session, &u.session) || u.fns.len() != self.slots.len()
            || u.routes_allocator != self.boot.launch.routes_allocator || u.pool_stopped()
        { return Err("pool unit changed or shut down".into()); }
        for (i, slot) in self.slots.iter().enumerate() {
            let f = &u.fns[i];
            let alias = slot.alias_of(i as u32);
            if f.alias_of() != alias { return Err(format!("invalid live alias {i}")); }
            if let Some(phys) = alias {
                if !f.is_compiled() || f.version != 1 || self.installed(phys).is_none() {
                    return Err(format!("unpublished pool alias {i}"));
                }
            } else if let Some(hit) = slot.installed.get() {
                if hit.epoch > STAGING || !f.is_compiled() || hit.code == 0 || hit.code != f.code || hit.version != f.version
                    || u.aliased_by.get(&(i as u32)).map_or(&[][..], Vec::as_slice) != self.aliases(i as u32)
                { return Err(format!("stale installed pool object {i}")); }
            } else if f.is_compiled() || f.version != 0 {
                return Err(format!("unlogged pool install {i}"));
            }
        }
        Ok(())
    }

    pub(crate) fn bodies(&self) -> impl Iterator<Item = (u32, &Installed)> + Clone {
        self.slots.resident().filter_map(|(id, slot)| Some((id as u32, slot.installed.get()?)))
    }

    pub(crate) fn set_rebound(&self, map: crate::fxhash::HashMap<u32, u32>) {
        self.rebound.write().unwrap_or_else(|e| e.into_inner()).extend(map);
    }

    /// Once, after validating the initial sparse attach and before moving
    /// any site or replacing any placeholder. A full front skips this.
    pub(crate) fn index_sparse_storage(&self, u: &Unit, files: &HashMap<u32, u32>) {
        let storage = &self.boot.storage;
        let mut pending = HashMap::<_, Vec<_>>::new();
        let mut lowest_pending = u32::MAX;
        for (&old, &file) in &storage.site_files {
            let token = files[&old];
            if token as usize > u.prog.files.len() {
                lowest_pending = lowest_pending.min(token);
                pending.entry(file).or_default().push(token);
            }
        }
        let mut sites = HashMap::<_, Vec<_>>::new();
        if !pending.is_empty() {
            let rows = u.sites.lock().unwrap_or_else(|e| e.into_inner());
            for (i, row) in rows.iter().enumerate() {
                if let Some(&token) = files.get(&row.file) {
                    if token >= lowest_pending { sites.entry(token).or_default().push(i); }
                }
            }
        }
        let symbols = storage.statics.iter().map(|s| s.unbound).chain(storage.tls.values().map(|t| t.unbound));
        let data = u.syms.snapshot_data_refs(&storage.ro_addrs, symbols);
        self.sparse_storage.set(Box::new(SparseStorage { pending, lowest_pending, sites, data,
            #[cfg(test)]
            visited_sites: Default::default(),
        })).unwrap_or_else(|_| unreachable!());
    }
}

/// Inputs rebuilt from the pinned front. Only referenced definitions need to be indexed.
/// File keys include the file revision.
pub struct FrontIds {
    pub launch: Launch,
    pub crates: Vec<CrateLogicalId>,
    pub defs: Vec<DefId>,
    pub anchors: crate::dirs::Anchors,
    pub files: HashMap<Digest32, u32>,
}

/// A sparse front grows by appending files. Keep the validated reverse
/// directory with that Program, including paths found to be ambiguous.
pub(crate) struct SparseBindings {
    ids: FrontIds,
    paths: DefPaths,
    appended_files: Vec<Digest32>,
    definitions: usize,
    files: usize,
    source: SourceFence,
    collection: u64,
}

impl SparseBindings {
    pub(crate) fn new(ids: FrontIds, source: SourceFence) -> Box<Self> {
        Box::new(Self { ids, paths: DefPaths::default(), appended_files: Vec::new(), definitions: 0, files: 0, source, collection: 0 })
    }

    pub(crate) fn current(&self, source: SourceFence, u: &Unit) -> bool {
        self.source == source && self.collection == u.tcx.collect_epoch.load(Ordering::Acquire)
            && self.definitions <= u.prog.defs.len() && self.files <= u.prog.file_paths.len()
            && self.ids.crates.len() <= u.prog.crates.len()
    }

    pub(crate) fn extend(&mut self, prog: &crate::program::Program, runtime: &crate::codedb::DemandRuntime) -> Result<(), String> {
        let ids = &mut self.ids;
        for i in ids.crates.len()..prog.crates.len() {
            ids.crates.push(runtime.logical(i as u32).ok_or("missing projected crate")?);
        }
        ids.defs.extend((self.definitions..prog.defs.len()).map(|i| DefId(i as u32)));
        for (i, path) in prog.file_paths.iter().enumerate().skip(self.files) {
            if let Some(key) = super::pool_runtime::pool_file_id(&ids.anchors, path) {
                if i >= prog.files.len() { return Err("invalid restored file".into()); }
                ids.files.insert(key, i as u32);
                self.appended_files.push(key);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Resolved {
    pub rows: Vec<(u32, FnKey)>,
    pub statics: Vec<(usize, DefId)>,
    pub tls: Vec<(Digest32, DefId)>,
    pub foreign: Vec<(u32, DefId)>,
    pub files: HashMap<u32, u32>,
    pub alias_deps: crate::fxhash::HashMap<u32, Box<[u32]>>,
    pub frames: crate::fxhash::HashMap<u32, super::pool_symbols::CoroFrame>,
}

/// Two modules can share one source location but have distinct expression tables.
struct PrecompileFile {
    first: u32,
    unique: bool,
}

/// Every worker sees the same sealed front. Its scratch buffers and
/// failed coroutine probes stay local to the individual decode.
#[derive(Default)]
struct Receiver {
    crates: Vec<CrateLogicalId>,
    files: HashMap<Digest32, PrecompileFile>,
    paths: DefPaths,
    types: crate::conc::MemoMap<TyBytes, TyId>,
    generics: crate::conc::MemoMap<DefId, Option<u32>>,
    fingerprints: crate::conc::MemoMap<(u32, u32), u64>,
    ordinals: crate::conc::MemoMap<(DefId, u32), Arc<[u32]>>,
}

enum DecodeFrom<'a> {
    Restored(&'a FrontIds, &'a DefPaths),
    Precompile { index: Arc<Receiver>, missing_coroutine: bool, worker: bool },
}

struct Decoder<'a> {
    from: DecodeFrom<'a>,
    ords: HashMap<(DefId, u32), Arc<[u32]>>,
    read: super::TyRead,
    spare: Vec<Vec<TyId>>,
    args: Vec<TyId>,
}

// Reuse the compiler's type and const grammar, with length-prefixed DefPathIds and
// full file digests at its leaves. No legacy cache, store numbers or executable queries.
impl IdentityDecoder for Decoder<'_> {
    fn dec_def(&mut self, _: &Unit, d: &mut D) -> Option<DefId> { self.paths().resolve(d.bytes()?) }
    fn dec_file(&mut self, _: &Unit, d: &mut D) -> Option<u32> {
        self.file(Digest32(d.take(32)?.try_into().ok()?))
    }
    fn closure_fp_agrees(&mut self, u: &Unit, file: u32, expr: u32, fp: u64) -> bool {
        super::closure_text_fp(u, file, expr) == Some(fp)
    }
    fn ordinal_text_fp(&self, u: &Unit, file: u32, expr: u32) -> Option<u64> {
        let DecodeFrom::Precompile { index, .. } = &self.from else { return super::closure_text_only_fp(u, file, expr) };
        let key = (file, expr);
        if let Some(fp) = index.fingerprints.get(&key) { return Some(fp); }
        Some(index.fingerprints.insert_first(key, super::closure_text_only_fp(u, file, expr)?))
    }
    fn fn_generic_count(&mut self, u: &Unit, d: DefId) -> Option<u32> {
        let DecodeFrom::Precompile { index, .. } = &self.from else { return super::read_generic_count(u, d) };
        index.generics.get(&d).unwrap_or_else(|| index.generics.insert_first(d, super::read_generic_count(u, d)))
    }
    fn item_closures(&mut self, u: &Unit, item: DefId, file: u32) -> Option<Arc<[u32]>> {
        let read = || super::pool_closure_ords(u, file, crate::program::item_in_version(&u.prog, item, file)?);
        if let DecodeFrom::Precompile { index, worker, .. } = &self.from {
            if let Some(ords) = index.ordinals.get(&(item, file)) { return Some(ords); }
            // Only the owner may open a deferred expression table.
            if u.prog.has_lazy_files && *worker { return None; }
            return Some(index.ordinals.insert_first((item, file), read()?));
        }
        if let Some(v) = self.ords.get(&(item, file)) { return Some(v.clone()); }
        let v = read()?;
        self.ords.insert((item, file), v.clone());
        Some(v)
    }
    fn scratch(&mut self) -> (&mut super::TyRead, &mut Vec<Vec<TyId>>) { (&mut self.read, &mut self.spare) }
    fn ty_args_scratch(&mut self) -> &mut Vec<TyId> { &mut self.args }
    fn front_memo(&self) -> Option<&super::image::FrontMemo> { None }
    fn note_coroutine(&mut self, u: &Unit, file: u32, expr: u32) {
        if u.tcx.coroutines.contains(&(file, expr)) { return; }
        match &mut self.from {
            DecodeFrom::Restored(..) => { u.tcx.coroutines.insert((file, expr), ()); }
            // A sibling's frame is not evidence about the local type checker.
            DecodeFrom::Precompile { missing_coroutine, .. } => *missing_coroutine = true,
        }
    }
}

fn constant(u: &Unit, ty: TyId, value: &super::pool_symbols::ValTree) -> Option<relax_types::consts::Const> {
    use super::pool_symbols::ValTree as Tree;
    use crate::program::Prim::*;
    use relax_types::consts::{Const, ScalarInt, ValTree};
    let tys = &u.tcx.tys;
    let tree = match value {
        Tree::Leaf { size, signed, bits } => {
            let (width, sign) = match *tys.kind(ty) {
                TyKind::Bool if *bits <= 1 => (1, false),
                TyKind::Char if char::from_u32(u32::try_from(*bits).ok()?).is_some() => (4, false),
                TyKind::Int(p) => (match p {
                    I8 | U8 => 1, I16 | U16 => 2, I32 | U32 => 4, I64 | U64 => 8, I128 | U128 => 16,
                    Isize | Usize => u.ptr_bytes() as u8, _ => return None,
                }, matches!(p, I8 | I16 | I32 | I64 | I128 | Isize)),
                _ => return None,
            };
            if (*size, *signed) != (width, sign) { return None; }
            ValTree::from_scalar_int(tys, ScalarInt::try_from_uint(*bits, *size)?)
        }
        Tree::Branch(xs) => {
            let mut fields = Vec::with_capacity(xs.len());
            match *tys.kind(ty) {
                TyKind::Tuple(ts) if tys.list(ts).len() == xs.len() => {
                    for (&t, x) in tys.list(ts).iter().zip(xs) { fields.push(constant(u, t, x)?); }
                }
                TyKind::Array(t, n) if n.try_to_target_usize(tys)? == xs.len() as u64 => {
                    for x in xs { fields.push(constant(u, t, x)?); }
                }
                _ => return None,
            }
            ValTree::from_branches(tys, &fields)
        }
    };
    Some(Const::new_value(tys, tree, ty))
}

impl<'a> Decoder<'a> {
    fn new(from: DecodeFrom<'a>) -> Self {
        Self { from, ords: HashMap::new(), read: Vec::new(), spare: Vec::new(), args: Vec::new() }
    }

    fn paths(&self) -> &DefPaths {
        match &self.from {
            DecodeFrom::Restored(_, paths) => paths,
            DecodeFrom::Precompile { index, .. } => &index.paths,
        }
    }

    fn file(&self, id: Digest32) -> Option<u32> {
        match &self.from {
            DecodeFrom::Restored(ids, _) => ids.files.get(&id).copied(),
            DecodeFrom::Precompile { index, .. } => {
                let file = index.files.get(&id)?;
                file.unique.then_some(file.first)
            }
        }
    }

    fn closure(&mut self, u: &Unit, def: DefId, place: &OwnerPlace, captures: &[TyBytes]) -> Result<(u32, u32), &'static str> {
        let at = match place {
            &OwnerPlace::Ordinal { ordinal, fingerprint } => self.closure_at(u, def, ordinal, fingerprint)
                .ok_or("closure ordinal changed")?,
            OwnerPlace::InFile(p) => {
                let InFilePlace { file, expr, fingerprint } = **p;
                let file = self.file(file).ok_or("missing closure file")?;
                if !self.closure_fp_agrees(u, file, expr, fingerprint) { return Err("closure changed"); }
                (file, expr)
            }
        };
        for t in captures { self.ty(u, t).ok_or("invalid closure capture")?; }
        Ok(at)
    }

    fn ty(&mut self, u: &Unit, bytes: &TyBytes) -> Option<TyId> {
        // The offline walk has one immutable type universe. Generic
        // substitutions recur across many instances, shims and drop plans.
        if let DecodeFrom::Precompile { index, .. } = &self.from {
            if let Some(ty) = index.types.get(bytes) { return Some(ty); }
        }
        let mut d = D { b: &bytes.0, p: 0 };
        let ty = self.dec_ty(u, &mut d, 0)?;
        if d.p != d.b.len() { return None; }
        if let DecodeFrom::Precompile { index, missing_coroutine, .. } = &self.from {
            if *missing_coroutine { return None; }
            if !ty.is_scratch() { return Some(index.types.insert_first(bytes.clone(), ty)); }
        }
        Some(ty)
    }

    fn arguments(&mut self, u: &Unit, args: &[Arg]) -> Option<Vec<TyId>> {
        args.iter().map(|arg| match arg {
            Arg::Ty(t) => self.ty(u, t),
            Arg::Const { ty, value } => {
                let t = self.ty(u, ty)?;
                Some(u.tcx.tys.intern(TyKind::Const(constant(u, t, value)?)))
            }
        }).collect()
    }

    fn independent(&mut self, u: &Unit, a: &SymArena, r: SymRef, keys: &HashMap<SymRef, FnKey>) -> Option<FnKey> {
        use crate::jit::{GLUE_CLONE, GLUE_CTOR, GLUE_DROP, GLUE_DROP_PLAN_BASE, ShimInstance};
        use relax_types::instance::{ReifyReason, ShimKind};
        use super::pool_symbols::ReifyReason as Reason;
        let def_id = |d: &DefBytes| self.paths().resolve(&d.0);
        let shim = |kind, args| FnKey::Shim(ShimInstance { kind, args });
        Some(match a.node(r) {
            Node::Instance { def, args } | Node::Detached { def, args, .. } | Node::Alias { def, args, .. } => {
                let d = def_id(def)?;
                let crates = match &self.from {
                    DecodeFrom::Restored(ids, _) => &ids.crates,
                    DecodeFrom::Precompile { index, .. } => &index.crates,
                };
                if crates.get(u.prog.def(d).krate as usize)?.0 != a.krate(r)
                    || self.fn_generic_count(u, d).is_some_and(|n| n as usize != args.len()) { return None; }
                FnKey::Inst(d, self.arguments(u, args)?)
            }
            Node::VTableShim { def, args } => shim(ShimKind::VTable(def_id(def)?), self.arguments(u, args)?),
            Node::ReifyShim { def, reason, args } => shim(ShimKind::Reify(def_id(def)?, match reason {
                Reason::Absent => None, Reason::FnPtr => Some(ReifyReason::FnPtr), Reason::Vtable => Some(ReifyReason::Vtable),
            }), self.arguments(u, args)?),
            Node::FnPtrShim { def, fn_ptr, args } => shim(ShimKind::FnPtr(def_id(def)?, self.ty(u, fn_ptr)?), self.arguments(u, args)?),
            Node::FnPtrAsPtrShim { def, fn_ptr, args } => shim(ShimKind::FnPtrAsPtr(def_id(def)?, self.ty(u, fn_ptr)?), self.arguments(u, args)?),
            Node::FnPtrFromPtrShim { def, fn_ptr, args } => shim(ShimKind::FnPtrFromPtr(def_id(def)?, self.ty(u, fn_ptr)?), self.arguments(u, args)?),
            Node::ClosureOnceShim { call_once, closure, track_caller, args } => shim(ShimKind::ClosureOnce {
                call_once: def_id(call_once)?, closure: def_id(closure)?, track_caller: *track_caller,
            }, self.arguments(u, args)?),
            Node::DropGlue { ty } => FnKey::Glue(GLUE_DROP, self.ty(u, ty)?),
            Node::CloneGlue { ty } => FnKey::Glue(GLUE_CLONE, self.ty(u, ty)?),
            Node::CtorGlue { variant, fn_ptr } if *variant < GLUE_DROP_PLAN_BASE - GLUE_CTOR => {
                let t = self.ty(u, fn_ptr)?;
                if !matches!(u.tcx.tys.kind(t), TyKind::FnPtr(..)) { return None; }
                FnKey::Glue(GLUE_CTOR + variant, t)
            }
            Node::DropPlan(p) => drop_key(u, keys, p.user_drop.as_ref(), &p.shape)?,
            _ => return None,
        })
    }
}

fn drop_key(u: &Unit, keys: &HashMap<SymRef, FnKey>, user: Option<&super::pool_symbols::UserDrop>,
    shape: &super::pool_symbols::DropShape) -> Option<FnKey> {
    use super::pool_symbols::{DropShape, DropStep as Step};
    use crate::lower::drop_plan::{self, DropCallee, DropPlan, DropStep, EnumDropKind, UserDrop};
    let user_drop = match user {
        Some(ud) => Some(UserDrop { key: Box::new(keys.get(&ud.key)?.clone()), may_unwind: ud.may_unwind }),
        None => None,
    };
    let steps = |ss: &[Step]| ss.iter().map(|s| {
        let key = keys.get(&s.callee)?;
        let callee = match key {
            FnKey::Glue(g, _) if crate::jit::is_drop_plan_glue(*g) => DropCallee::Plan(crate::jit::drop_plan_id(*g)),
            _ => DropCallee::Key(Box::new(key.clone())),
        };
        Some(DropStep { callee, off: s.off, may_unwind: s.may_unwind, packed_copy: s.packed_copy, count: s.count, stride: s.stride })
    }).collect::<Option<Vec<_>>>();
    let plan = match shape {
        DropShape::Flat(s) => DropPlan::Flat { user_drop, steps: steps(s)? },
        DropShape::Direct { tag, variants } => DropPlan::Enum { user_drop, kind: EnumDropKind::Direct {
            tag_off: tag.off, tag_bytes: tag.bytes, tag_signed: tag.signed,
            variants: variants.iter().map(|(v,s)| Some((*v, steps(s)?))).collect::<Option<_>>()?,
        }},
        DropShape::NicheUntaggedOnly { tag, start, span, steps: s } => DropPlan::Enum { user_drop, kind: EnumDropKind::NicheUntaggedOnly {
            tag_off: tag.off, tag_bytes: tag.bytes, tag_signed: tag.signed, start: *start, span: *span, steps: steps(s)?,
        }},
        DropShape::NicheGeneral { tag, start, span, untagged, niche } => DropPlan::Enum { user_drop, kind: EnumDropKind::NicheGeneral {
            tag_off: tag.off, tag_bytes: tag.bytes, tag_signed: tag.signed, start: *start, span: *span, untagged_steps: steps(untagged)?,
            niche_variants: niche.iter().map(|(v,s)| Some((*v, steps(s)?))).collect::<Option<_>>()?,
        }},
    };
    Some(drop_plan::plan_key(u, u.drop_plans.intern(plan)))
}

/// All that a drop plan is made of.
fn plan_parts(arena: &SymArena, plan: SymRef) -> BTreeSet<SymRef> {
    let mut work = arena.node(plan).children();
    let mut parts = BTreeSet::new();
    while let Some(k) = work.pop() {
        if parts.insert(k) { work.extend(arena.node(k).children()); }
    }
    parts
}

// Decoding can intern owner slots before the receiving graph has
// re-encoded them. Only a successful round trip confirms a binding.
#[derive(Clone, Copy)]
enum SlotMatch {
    Missing,
    Candidate(u32),
    Confirmed(u32),
}

impl SlotMatch {
    fn slot(self) -> Option<u32> {
        match self {
            Self::Missing => None,
            Self::Candidate(id) | Self::Confirmed(id) => Some(id),
        }
    }
}

/// What a worker decodes of a symbol. The owner still checks and installs it.
pub(super) enum Prepared {
    /// As slots are keyed, but for the folding of drop glue and of core's instances.
    Key(FnKey),
    Closure(ClosureSite),
}

/// A closure with the ordinal and text its symbol names, in this program.
#[derive(Clone, Copy)]
pub(super) struct ClosureSite {
    pub item: DefId,
    /// (file, expression)
    pub at: (u32, u32),
    /// (ordinal, fingerprint)
    pub place: (u32, u64),
}

/// Reverse identities for one immutable compiler front. A sibling dictionary's
/// ordinals are local to that page. Only full symbol digests cross pages.
pub(super) struct PrecompileBindings {
    decoder: Decoder<'static>,
    slots: super::FxHashMap<Digest32, SlotMatch>,
    /// What the owner had to decode itself.
    #[cfg(test)]
    pub(super) decoded: Vec<super::pool_symbols::SymTag>,
}

impl PrecompileBindings {
    pub(super) fn new(u: &Unit, crates: &[CrateLogicalId], anchors: &crate::dirs::Anchors,
        index: &mut super::pool_identity::DefPathIndex) -> Result<Self, String> {
        if !u.cache_target_only || crates.len() != u.prog.crates.len() || crates.is_empty()
            || crates.iter().any(|id| id.0.is_zero()) || crates.iter().collect::<HashSet<_>>().len() != crates.len() {
            return Err("invalid precompile crate directory".into());
        }
        let paths = index.reverse(&u.prog, crates)?;
        let mut files = HashMap::<_, PrecompileFile>::new();
        for (i, file) in u.prog.file_paths.iter().enumerate().take(u.prog.files.len()) {
            let Some(key) = super::pool_runtime::pool_file_id(anchors, file) else { continue };
            files.entry(key).and_modify(|f| f.unique = false).or_insert(PrecompileFile { first: i as u32, unique: true });
        }
        let index = Arc::new(Receiver { crates: crates.to_vec(), files, paths, ..Default::default() });
        let from = DecodeFrom::Precompile { index, missing_coroutine: false, worker: false };
        Ok(Self { decoder: Decoder::new(from), slots: Default::default(), #[cfg(test)] decoded: Vec::new() })
    }

    pub(super) fn site_file(&self, id: Digest32) -> Option<u32> {
        let DecodeFrom::Precompile { index, .. } = &self.decoder.from else { return None };
        Some(index.files.get(&id)?.first)
    }

    /// The text of a definition another image names. One this program lacks is unknown.
    pub(super) fn text(&self, texts: &super::pool_dag::Texts, prog: &crate::program::Program, path: &[u8]) -> super::items::ItemText {
        self.decoder.paths().resolve(path).map_or(super::items::ItemText::Unknown, |d| texts.of(prog, d))
    }

    /// An interned external name can refer to a declaration in another
    /// sibling's root. Resolve the actual path and link name in this program.
    pub(super) fn import(&self, u: &Unit, path: &[u8], import: &pool_data::Import) -> bool {
        let Some(d) = self.decoder.paths().resolve(path) else { return false };
        let kind = match import.kind {
            pool_data::ImportKind::Function => DefKind::ForeignFn,
            pool_data::ImportKind::Static => DefKind::ForeignStatic,
        };
        super::pool_pack::digest(path) == import.def
            && u.pool_import(d, &import.name).is_some_and(|(k, _)| k == kind)
    }

    pub(super) fn reserve(&mut self, symbols: usize) { self.slots.reserve(symbols); }

    pub(super) fn confirm(&mut self, sym: Digest32, slot: u32) {
        self.slots.insert(sym, SlotMatch::Confirmed(slot));
    }

    /// As if the receiver had no slot for `sym`.
    #[cfg(all(test, unix))]
    pub(super) fn refuse(&mut self, sym: Digest32) { self.slots.insert(sym, SlotMatch::Missing); }

    pub(super) fn confirmed(&self, sym: &Digest32) -> Option<u32> {
        match self.slots.get(sym) {
            Some(SlotMatch::Confirmed(slot)) => Some(*slot),
            _ => None,
        }
    }

    /// Read definitions and intern generic arguments without installing
    /// slots or doing layout queries. Normalization stays on the owner.
    pub(super) fn worker(&self) -> impl FnMut(&Unit, &SymArena, SymRef) -> Option<Prepared> {
        let DecodeFrom::Precompile { index, .. } = &self.decoder.from else { unreachable!() };
        let mut decoder = Decoder::new(DecodeFrom::Precompile { index: index.clone(), missing_coroutine: false, worker: true });
        move |u, arena, r| {
            let reset = |decoder: &mut Decoder<'_>| {
                let DecodeFrom::Precompile { missing_coroutine, .. } = &mut decoder.from else { unreachable!() };
                *missing_coroutine = false;
            };
            reset(&mut decoder);
            match arena.node(r) {
                Node::Instance { .. } | Node::VTableShim { .. } | Node::ReifyShim { .. } | Node::FnPtrShim { .. }
                | Node::FnPtrAsPtrShim { .. } | Node::FnPtrFromPtrShim { .. } | Node::ClosureOnceShim { .. }
                | Node::DropGlue { .. } | Node::CloneGlue { .. } | Node::CtorGlue { .. } => {
                    let key = decoder.independent(u, arena, r, &HashMap::new())?;
                    let shared = match &key {
                        FnKey::Inst(d, args) => matches!(u.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn)
                            && args.iter().all(|t| !t.is_scratch()),
                        FnKey::Shim(s) => s.args.iter().all(|t| !t.is_scratch()) && match s.kind {
                            ShimKind::FnPtr(_, t) | ShimKind::FnPtrAsPtr(_, t) | ShimKind::FnPtrFromPtr(_, t) => !t.is_scratch(),
                            _ => true,
                        },
                        FnKey::Glue(_, t) => !t.is_scratch(),
                        _ => false,
                    };
                    shared.then(|| Prepared::Key(u.slot_key_form(key)))
                }
                // The receiver names a closure by its ordinal and lists no captures.
                Node::Closure { owner, place, captures } => {
                    let &OwnerPlace::Ordinal { ordinal, fingerprint } = place else { return None };
                    if !captures.is_empty() || arena.krate(*owner) != arena.krate(r) { return None; }
                    let def = decoder.paths().resolve(&owner_def(arena, *owner)?.0)?;
                    let at = decoder.closure_at(u, def, ordinal, fingerprint)?;
                    Some(Prepared::Closure(ClosureSite { item: super::closure_item(u, def), at, place: (ordinal, fingerprint) }))
                }
                // The owner numbers drop plans in the order it meets them. Reading the parts of
                // this one leaves their types in the shared table for it.
                Node::DropPlan(_) => {
                    for k in plan_parts(arena, r) {
                        if matches!(arena.node(k), Node::DropPlan(_)) { continue; }
                        reset(&mut decoder);
                        decoder.independent(u, arena, k, &HashMap::new())?;
                    }
                    None
                }
                _ => None,
            }
        }
    }

    /// The place in its item of a closure that a type of the pass named. None if no decoder read it.
    pub(super) fn site(&self, u: &Unit, owner: DefId, at: (u32, u32)) -> Option<ClosureSite> {
        let DecodeFrom::Precompile { index, .. } = &self.decoder.from else { return None };
        let item = super::closure_item(u, owner);
        if u.prog.def(item).file != at.0 { return None; }
        let ordinal = index.ordinals.get(&(item, at.0))?.iter().position(|&expr| expr == at.1)?;
        Some(ClosureSite { item, at, place: (ordinal as u32, index.fingerprints.get(&at)?) })
    }

    /// Match ordinary function instances without asking the Unit to install
    /// a dispatch slot. Aliases and constructor rewrites use the slot path.
    pub(super) fn proof_instance<'k>(&mut self, u: &Unit, arena: &SymArena, r: SymRef, prepared: Option<&'k FnKey>) -> Option<Cow<'k, FnKey>> {
        let Node::Instance { .. } = arena.node(r) else { return None };
        let DecodeFrom::Precompile { missing_coroutine, .. } = &mut self.decoder.from else { return None };
        *missing_coroutine = false;
        let key = match prepared {
            Some(key) => Cow::Borrowed(key),
            None => Cow::Owned(u.fn_lookup_key(self.decoder.independent(u, arena, r, &HashMap::new())?)),
        };
        let FnKey::Inst(d, _) = &*key else { return None };
        if !matches!(u.prog.def(*d).kind, DefKind::Fn | DefKind::AssocFn) { return None; }
        // A function's key leads to a slot of another key only by an alias.
        if !u.aliased_by.is_empty() {
            if let Some(slot) = u.fn_map.get(&*key) {
                if slot as usize >= u.fns.len() { return None; }
                let f = &u.fns[slot as usize];
                if f.alias_of().is_some() || f.key() != &*key { return None; }
            }
        }
        Some(key)
    }

    pub(super) fn candidate(&mut self, u: &Unit, sym: Digest32, key: FnKey) -> Option<u32> {
        self.slots.entry(sym).or_insert_with(|| SlotMatch::Candidate(u.fn_id(key))).slot()
    }

    /// Called by the owner after proving the source record. The recorder also
    /// re-encodes each chosen slot in the destination before adopting its edge.
    pub(super) fn slot(&mut self, u: &Unit, arena: &SymArena, sym: Digest32, prepared: Option<Prepared>) -> Option<u32> {
        self.slot_of(u, arena, arena.lookup(&sym)?, prepared)
    }

    pub(super) fn slot_of(&mut self, u: &Unit, arena: &SymArena, r: SymRef, prepared: Option<Prepared>) -> Option<u32> {
        let sym = arena.sym(r);
        if !arena.has_code(r) && arena.alias(r).is_none() { return None; }
        if let Some(found) = self.slots.get(&sym) { return found.slot(); }
        let DecodeFrom::Precompile { missing_coroutine, .. } = &mut self.decoder.from else { return None };
        *missing_coroutine = false;
        let id = self.resolve(u, arena, r, prepared);
        if id.is_none() { self.slots.insert(sym, SlotMatch::Missing); }
        id
    }

    /// `prepared` is what a worker decoded of `r` itself.
    fn resolve(&mut self, u: &Unit, arena: &SymArena, mut r: SymRef, mut prepared: Option<Prepared>) -> Option<u32> {
        // Check the whole owner chain before interning its first slot.
        let mut chain = Vec::new();
        let mut id = loop {
            let sym = arena.sym(r);
            if let Some(known) = self.slots.get(&sym) { break known.slot()?; }
            match arena.node(r) {
                Node::Closure { owner, place, captures } => {
                    if arena.krate(*owner) != arena.krate(r) { return None; }
                    let at = if let Some(Prepared::Closure(site)) = prepared.take() { site.at } else {
                        #[cfg(test)]
                        self.decoded.push(arena.node(r).tag());
                        let def = self.decoder.paths().resolve(&owner_def(arena, *owner)?.0)?;
                        self.decoder.closure(u, def, place, captures).ok()?
                    };
                    if u.tcx.coroutines.contains(&at) { return None; }
                    chain.push((sym, Some(at)));
                    r = *owner;
                }
                Node::Plain { base } => {
                    prepared = None;
                    chain.push((sym, None));
                    r = *base;
                }
                Node::Alias { target, .. } => {
                    // Alias installation is a live executable operation. An
                    // offline receiver can only reuse a proven existing pair.
                    let key = self.decoder.independent(u, arena, r, &HashMap::new())?;
                    let logical = u.fn_map.get(&u.slot_key_form(key))?;
                    if logical as usize >= u.fns.len() { return None; }
                    let physical = u.fns[logical as usize].alias_of()?;
                    if physical == logical || !u.aliased_by.get(&physical)?.contains(&logical)
                        || self.slot(u, arena, arena.sym(*target), None)? != physical { return None; }
                    self.slots.insert(sym, SlotMatch::Candidate(logical));
                    return Some(logical);
                }
                Node::Coroutine(_) | Node::Symbolic { .. } | Node::Sandbox { .. } | Node::Ctfe { .. } => return None,
                _ => {
                    let key = if let Some(Prepared::Key(key)) = prepared.take() { key } else {
                        #[cfg(test)]
                        self.decoded.push(arena.node(r).tag());
                        self.independent(u, arena, r)?
                    };
                    break self.candidate(u, sym, key)?;
                }
            }
        };
        for (sym, at) in chain.into_iter().rev() {
            id = u.fn_id(match at {
                Some((file, expr)) => FnKey::Closure(file, expr, id),
                None => FnKey::Plain(id),
            });
            self.slots.insert(sym, SlotMatch::Candidate(id));
        }
        Some(id)
    }

    fn independent(&mut self, u: &Unit, arena: &SymArena, r: SymRef) -> Option<FnKey> {
        let mut keys = HashMap::new();
        if let Node::DropPlan(_) = arena.node(r) {
            // A drop plan embeds structural keys. Its steps do not by
            // themselves require dispatch slots. Arena order is topological.
            for k in plan_parts(arena, r) {
                let key = self.decoder.independent(u, arena, k, &keys)?;
                keys.insert(k, u.slot_key_form(key));
            }
        }
        self.decoder.independent(u, arena, r, &keys)
    }
}

impl Bridge {
    pub(crate) fn decode(&self, u: &mut Unit, ids: &FrontIds) -> Result<Resolved, String> {
        let all: Vec<_> = (0..self.slots.len() as u32).collect();
        self.decode_roots(u, ids, &all, &mut DefPaths::default(), None)
    }

    pub(crate) fn decode_sparse(&self, u: &mut Unit, index: &mut SparseBindings, roots: &[u32]) -> Result<Resolved, String> {
        // The reverse directory, decoded slot keys and alias dependencies outlive the job.
        let out = crate::zone_alloc::compiler_with(|| {
            self.decode_roots(u, &index.ids, roots, &mut index.paths, Some((index.files, &index.appended_files)))
        })?;
        crate::jit::jit_obs().inc_sparse_defs_indexed(index.ids.defs.len() as u64);
        index.definitions = u.prog.defs.len();
        index.files = u.prog.file_paths.len();
        index.collection = u.tcx.collect_epoch.load(Ordering::Acquire);
        index.ids.defs.clear();
        index.appended_files.clear();
        Ok(out)
    }

    pub(crate) fn foreign_symbol(&self, path: &[u8]) -> Option<u32> { self.foreign.get(path).copied() }

    /// Return whether the path binds storage or an import, including a
    /// place already claimed by an earlier demand.
    pub(crate) fn storage_for(&self, u: &Unit, d: DefId, path: &[u8], out: &mut Resolved) -> Result<bool, String> {
        let mut bound = false;
        if let Some(&i) = self.statics.get(path) {
            bound = true;
            if u.prog.def(d).kind != DefKind::Static { return Err("invalid pool static".into()); }
            if !u.statics.contains_key(&d) { out.statics.push((i, d)); }
        }
        if let Some(&key) = self.tls.get(path) {
            bound = true;
            if u.prog.def(d).kind != DefKind::Static { return Err("invalid pool TLS".into()); }
            if !u.tls_places.contains_key(&d) { out.tls.push((key, d)); }
        }
        if let Some(&sym) = self.foreign.get(path) {
            if !matches!(u.prog.def(d).kind, DefKind::ForeignFn | DefKind::ForeignStatic) {
                return Err("invalid foreign definition".into());
            }
            out.foreign.push((sym, d));
            bound = true;
        }
        Ok(bound)
    }

    fn decode_roots(&self, u: &mut Unit, ids: &FrontIds, roots: &[u32], paths: &mut DefPaths,
        files: Option<(usize, &[Digest32])>) -> Result<Resolved, String> {
        let sparse = files.is_some();
        let previous_files = files.map(|(n, _)| n);
        let new_files = previous_files != Some(u.prog.file_paths.len()) || !u.hydrate.is_ready();
        if ids.crates.len() != u.prog.crates.len() || ids.crates.is_empty() {
            return Err("invalid restored crate count".into());
        }
        if !sparse && !ids.crates.contains(&ids.launch.root) {
            return Err("restored front lacks the launch crate identity".into());
        }
        if new_files {
            if ids.crates.iter().collect::<HashSet<_>>().len() != ids.crates.len() {
                return Err("duplicate restored crate identity".into());
            }
            if previous_files.unwrap_or(0) == 0 && ids.files.values().any(|&i| i as usize >= u.prog.files.len()) {
                return Err("invalid restored file index".into());
            }
        }
        if self.statics.len() != self.boot.storage.statics.len() { return Err("conflicting pool static".into()); }
        let mut out = Resolved::default();
        if !ids.defs.is_empty() {
            let def_path = super::pool_identity::DefPathId::batch_for(&u.prog, &ids.anchors, ids.defs.len());
            // Sparse paths live as long as the front, beyond this decode's scratch job.
            let mut bind = || ids.defs.iter().try_for_each(|&d| {
                if !u.prog.has_def(d) { return Err("missing restored definition".into()); }
                let path = def_path(ids.crates[u.prog.def(d).krate as usize], d)?;
                // Only storage binds eagerly. Every other ambiguous path stays
                // unresolvable and rejects the first identity that uses it.
                let storage = self.storage_for(u, d, path.bytes(), &mut out)?;
                if let Err(why) = paths.bind(path, d) {
                    if storage {
                        let file = u.prog.file_paths.get(u.prog.def(d).file as usize).map_or("<unknown>", String::as_str);
                        return Err(format!("{why} for {} in {file}", u.prog.name(d)));
                    }
                }
                Ok(())
            });
            if sparse { crate::zone_alloc::compiler_with(bind)?; } else { bind()?; }
        }
        let mut decoder = Decoder::new(DecodeFrom::Restored(ids, paths));
        let a = self.arena()?;
        let mut todo = Vec::with_capacity(roots.len());
        let mut rows = Vec::with_capacity(roots.len());
        let mut needed = HashSet::new();
        let mut slots = HashMap::new();
        for &id in roots {
            let slot = self.slots.get(id as usize).ok_or("unknown demanded pool slot")?;
            let row = self.boot.bindings.get(slot.binding).ok_or("missing pool binding")?;
            let key = a.lookup(&row.sym).ok_or("missing pool identity")?;
            rows.push((key, id));
            todo.push(key);
            if let Some(target) = slot.alias_of(id) { todo.push(a.lookup(&self.symbol(target).ok_or("missing alias")?).ok_or("missing alias identity")?); }
        }
        let mut parents = HashSet::new();
        while let Some(r) = todo.pop() {
            if !needed.insert(r) { continue; }
            if let Some(id) = self.slot(a.sym(r)) { slots.insert(r, id); }
            let children = a.node(r).children();
            if !matches!(a.node(r), Node::DropPlan(_)) { parents.extend(children.iter().copied()); }
            todo.extend(children);
        }
        crate::jit::jit_obs().inc_dict_rows_visited(needed.len() as u64);
        // Dictionary order is topological even when runtime binding order is reversed.
        let mut order: Vec<_> = needed.into_iter().collect();
        order.sort_unstable();
        let mut keys = HashMap::new();
        let mut owners = HashMap::new();
        let mut extra = Vec::new();
        for &r in &order {
            let node = a.node(r);
            let key = match node {
                Node::Plain { base } => FnKey::Plain(slots[base]),
                Node::Sandbox { base, .. } => FnKey::Sandbox(slots[base]),
                Node::Ctfe { base } => FnKey::Ctfe(slots[base]),
                Node::Closure { .. } | Node::Coroutine(_) => {
                    let (owner, place, captures) = node.closure().ok_or("missing closure")?;
                    let &def = owners.get(&owner).ok_or("missing closure parent")?;
                    let (file, expr) = decoder.closure(u, def, place, captures)?;
                    if let Node::Coroutine(_) = node {
                        decoder.note_coroutine(u, file, expr);
                    }
                    owners.insert(r, def);
                    FnKey::Closure(file, expr, slots[&owner])
                }
                _ => {
                    let key = decoder.independent(u, a, r, &keys).ok_or_else(|| format!("invalid pool identity {}", r.index()))?;
                    if let FnKey::Inst(d, _) = key { owners.insert(r, d); }
                    u.slot_key_form(key)
                }
            };
            if parents.contains(&r) && !slots.contains_key(&r) {
                let id = if let Some(id) = u.fn_map.get(&key) { id } else {
                    let id = u32::try_from(self.slots.len().max(u.fns.len()) + extra.len()).map_err(|_| "parent slot overflow")?;
                    extra.push(r);
                    id
                };
                slots.insert(r, id);
            }
            if let (Node::Coroutine(c), Some(&id)) = (node, slots.get(&r)) { out.frames.insert(id, c.frame); }
            keys.insert(r, key);
        }

        rows.extend(slots.into_iter().map(|(r, id)| (r, id)));
        rows.sort_unstable_by_key(|&(_, id)| id);
        rows.dedup();
        let mut canonical = HashMap::new();
        for &(r, id) in &rows {
            let key = keys.get(&r).ok_or("undecoded pool slot")?;
            if let Some(&first) = canonical.get(key) {
                if self.slots.get(id as usize).and_then(|s| s.alias_of(id)) != Some(first) {
                    return Err(format!("conflicting definitions for pool slots {first} and {id}"));
                }
            } else {
                canonical.insert(key, id);
            }
        }
        crate::jit::jit_obs().inc_keys_decoded(keys.len() as u64);
        let storage = &self.boot.storage;
        let mut crates = None;
        for &(r, id) in &rows {
            if let Some(alias) = self.boot.sharing.get(&a.sym(r)) {
                let crates = crates.get_or_insert_with(|| ids.crates.iter().enumerate()
                    .map(|(i, k)| (k.0, i as u32)).collect::<HashMap<_, _>>());
                let deps = alias.validation.iter().chain(&alias.deps).map(|d| crates.get(d).copied()
                    .ok_or("missing pool sharing crate")).collect::<Result<Vec<_>, _>>()?;
                out.alias_deps.insert(id, deps.into_boxed_slice());
            }
            out.rows.push((id, keys[&r].clone()));
        }
        if !sparse {
            u.reserve_pool_parents(extra.len());
            rows.sort_unstable();
            let mut decoded = Vec::with_capacity(rows.len());
            for (r, id) in rows {
                // Staging publishes keys and files only. Live slots own their names.
                let mut slot = u.predecode_slot(id, keys[&r].clone(), None);
                u.stage_predecoded(&mut slot);
                decoded.push(slot);
            }
            decoded.sort_unstable_by_key(|s| s.map_entry().0);
            u.commit_staged(&mut decoded);
            out.rows.clear();
        }
        if !sparse && (out.statics.len() != storage.statics.len() || out.tls.len() != storage.tls.len()
            || out.foreign.len() != self.foreign.len()) { return Err("unresolved pool storage".into()); }
        if !new_files { return Ok(out); }
        if let (Some((1.., added)), Some(index)) = (files, self.sparse_storage.get()) {
            if index.lowest_pending as usize <= u.prog.files.len() { return Err("pool site file overlap".into()); }
            for file in added {
                if let Some(tokens) = index.pending.get(file) {
                    for &token in tokens { out.files.insert(token, ids.files[file]); }
                }
            }
            return Ok(out);
        }
        for (&old, file) in &storage.site_files {
            // The linker's file numbers overlap the growing Program's.
            // Move unresolved sites above it on the first attach. Later
            // binds translate only those sites, never an already local id.
            let pending = (u32::MAX - 1).checked_sub(old).ok_or("invalid pool site file")?;
            if pending as usize <= u.prog.files.len() { return Err("pool site file overlap".into()); }
            if let Some(&f) = ids.files.get(file) {
                if (f as usize) < previous_files.unwrap_or(0) { continue; }
                out.files.insert(if sparse && u.hydrate.is_ready() { pending } else { old }, f);
            } else if !sparse { return Err("unresolved pool site file".into()); }
            else if !u.hydrate.is_ready() { out.files.insert(old, pending); }
        }
        Ok(out)
    }
}

#[cfg(test)]
pub(crate) fn first_closure_place(u: &Unit, d: DefId) -> OwnerPlace {
    let file = u.prog.def(d).file;
    let item = crate::program::item_in_version(&u.prog, d, file).unwrap();
    let expr = crate::program::closure_exprs_at(&u.prog, file, item)[0];
    OwnerPlace::Ordinal { ordinal: 0, fingerprint: super::closure_text_only_fp(u, file, expr).unwrap() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{pool_cert::{CertBuilder, Fact, ReadKind, Subject}, pool_identity::{self, AbiId, DefPathId}};
    use crate::{dirs::Anchors, jit::{self, PoolStage}, program::Program, tcx::Tcx};
    use relax_pool_wire::{FileId16, LoweringMode, SelectorV2, TierRank, TierVerdict};

    fn hash(n: u8) -> Digest32 { Digest32([n; 32]) }

    struct Lease(SelectorV2);
    impl PoolLease for Lease {
        fn selector(&self) -> &SelectorV2 { &self.0 }
    }

    struct Proof;
    impl FactEnv for Proof {
        fn answer(&self, _: ReadKind, _: &Subject, _: &Digest32) -> Option<Fact> { None }
        fn graph_env(&self) -> Option<Digest32> { Some(hash(4)) }
    }

    fn object(id: u8) -> Object {
        let proof = CertBuilder::new().seal(Proof.graph_env()).unwrap();
        let entry = FunctionEntry {
            fn_code_key: hash(2), cert_digest: proof.digest(), object_id: hash(id),
            verdict: TierVerdict { rank: TierRank::O1, mode: LoweringMode::Normal, verified: true,
                provisional: false, counting_eligible: true, capped: false, profile_present: false, profile_gen: 0 },
            locator: Default::default(), cert_locator: None, dep_summary_digest: proof.summary_digest(),
        };
        let mut object = Object::new(entry, proof, 3, Links::default()).unwrap();
        assert!(!object.linked);
        object.linked = true;
        object
    }

    fn frame(size: u32) -> super::super::pool_symbols::CoroFrame { super::super::pool_symbols::CoroFrame { size, align: 8, shape: hash(9), ty: hash(10) } }

    fn row(sym: Digest32) -> Binding {
        Binding { sym, family: hash(2), name: "permanent fault name".into(), prepared: true, forward: None }
    }

    struct Fixture {
        live: Box<Unit>,
        prog: Program,
        tcx: Tcx,
        boot: Boot,
        ids: FrontIds,
        value: DefId,
        main: DefId,
    }

    fn fixture() -> Fixture { fixture_with_collision(None) }

    fn fixture_with_collision(collision: Option<&str>) -> Fixture {
        fixture_with_env(collision, None)
    }

    fn fixture_with_env(collision: Option<&str>, env: Option<Arc<crate::crates::CrateEnv>>) -> Fixture {
        let mut session = crate::Session::default();
        session.options.tier1 = false;
        session.options.tyck_ahead = false;
        let session = Arc::new(session);
        let mut prog = Program::new(&session);
        let src = br#"#![no_std]
            pub static VALUE: u64 = 7; pub fn run() {} pub fn parent() { let f = || 42; }
            extern "C" {
                #[link_name = "abs"] fn first_abs(n: i32) -> i32;
                #[link_name = "abs"] fn second_abs(n: i32) -> i32;
                #[link_name = "sinf"] fn pool_sinf(x: f32) -> f32;
                #[link_name = "cosf"] fn pool_cosf(x: f32) -> f32;
                #[link_name = "sin"] fn pool_sin(x: f64) -> f64;
                #[link_name = "cos"] fn new_cos(x: f64) -> f64;
            }
        "#;
        prog.sources = Arc::new(prog.sources.overlay("src/lib.rs", Arc::from(&src[..])));
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        if let Some(env) = env { prog.set_crate_env(crate::preload::crate_key("app", "src/lib.rs", &cfg), env); }
        prog.load_crate("app", "src/lib.rs", 2021, cfg, vec![]).unwrap();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let mut defs: Vec<_> = (0..prog.defs.len() as u32).map(DefId).collect();
        if let Some(name) = collision {
            // The module binding has its own identity. Two shadowed items
            // sharing a source position have the same disambiguator.
            let d = *defs.iter().find(|&&d| prog.name(d) == name).unwrap();
            let copy = *prog.def(d);
            defs.push(prog.add_def(copy));
            defs.push(prog.add_def(copy));
        }
        let find = |name| *defs.iter().rev().find(|&&d| prog.name(d) == name).unwrap();
        let (main, value) = (find("run"), find("VALUE"));
        let anchors = Anchors::current("");
        let root = super::super::pool_runtime::crate_logical_ids(&prog, &anchors).unwrap()[0];
        let path = |d| DefBytes(DefPathId::of(&prog, root, d, &anchors).unwrap().bytes().into());
        let mut arena = SymArena::new();
        let key = arena.intern(root.0, Node::Instance { def: path(main), args: vec![] }).unwrap();
        let sym = arena.sym(key);
        let index = GenTuple { generation: 1, index_id: FileId16([1; 16]), root_len: 1, root_sha256: hash(3) };
        let revision = CrateRevId(hash(8));
        let seal = pool_identity::Launch { entry: b"run", mode: b"host", allocator: b"", host: b"", std: b"",
            codegen: b"", build_env: b"", feature_flags: 0, profile_flags: 0 }
            .seal(pool_identity::app_key("app", "host", "test"), revision, AbiId(hash(6)));
        let source = SourceFence { sequence: 10, seal: seal.source_seal };
        let launch = Launch { index, seal, source, root, revision, dispatch_abi: hash(5), routes_allocator: false,
            ctors: vec![], main: sym, lang: None };
        let mut live = Unit::new_code_only(&session, false);
        let address = live.rw_data(8, 8);
        let unbound = live.syms.snapshot_static(address, 8, 8).id;
        let tls = live.tls_alloc(9, 8) as u64;
        let mut storage = Storage::default();
        storage.statics.push(Static { def: path(value), unbound, address, size: 8, initial: None });
        storage.tls.insert(hash(11), Tls { def: path(value), order: 0, unbound: live.syms.snapshot_tls(tls).id,
            value: tls, fixed: false, init: Some(8) });
        let boot = Boot { launch: launch.clone(), lease: Arc::new(Lease(SelectorV2::new(index, None).unwrap())),
            current: Arc::new(RwLock::new(source)), arena, sharing: Default::default(), bindings: vec![row(sym)], storage };
        let ids = FrontIds { launch, crates: vec![root], defs, anchors, files: HashMap::new() };
        Fixture { live, prog, tcx, boot, ids, value, main }
    }

    fn stage(u: &Unit, prog: Program, tcx: Tcx, ids: FrontIds) -> PoolStage {
        Unit::stage_pool_front(&u.hydrate, prog, tcx, 0, vec![], ids).unwrap()
    }

    #[test]
    fn decode_roots_from_source_requires_the_target_crate_environment() {
        isolated_test!(decode_roots_from_source_requires_the_target_crate_environment);
        use crate::crates::{CrateEnv, CrateNode};
        use super::super::pool_runtime::front_ids_for_program;
        let environment = |env: &[(String, String)]| {
            let node = CrateNode { name: "app", version: "1", registry: false, root: "src/lib.rs", edition: 2021,
                proc_macro: false, bin: true, harness: false, host: false, features: &[], cfg: &[], env, deps: &[] };
            Arc::new(CrateEnv::new(&node, &[], &[]).unwrap())
        };
        let host = environment(&[("CARGO".into(), "/tools/cargo".into())]);
        let target = environment(&[]);
        assert_ne!(host.node(), target.node());
        for producer in [host, target.clone()] {
            let Fixture { mut live, prog, boot, ids, main, .. } = fixture_with_env(None, Some(producer.clone()));
            Bridge::freeze(&mut live, boot).unwrap();
            let mut rebuilt = Program::new(&live.session);
            rebuilt.sources = prog.sources.clone();
            let cfg = crate::cfg::CfgSet::host(&live.session, &[]);
            rebuilt.set_crate_env(crate::preload::crate_key("app", "src/lib.rs", &cfg), target.clone());
            rebuilt.load_crate("app", "src/lib.rs", 2021, cfg, vec![]).unwrap();
            let mut tcx = Tcx::new();
            tcx.collect(&rebuilt);
            let ids = front_ids_for_program(&live.hydrate, &rebuilt, ids.anchors).unwrap();
            let staged = Unit::stage_pool_front(&live.hydrate, rebuilt, tcx, 0, vec![], ids);
            if producer.node() == target.node() {
                assert_eq!(staged.unwrap().staged().published_slot_key(0), Some(FnKey::Inst(main, vec![])));
            } else {
                assert_eq!(staged.err().unwrap(), "restored front lacks the launch crate identity");
                assert!(live.fn_map.snapshot().is_empty());
            }
        }
    }

    #[test]
    fn pool_full_front_from_sources_matches_the_unanchored_root() {
        isolated_test!(pool_full_front_from_sources_matches_the_unanchored_root);
        use super::super::pool_runtime::front_ids_for_program;
        for path in ["./src/lib.rs", "other/lib.rs"] {
            let Fixture { mut live, mut prog, boot, ids, main, .. } = fixture();
            Bridge::freeze(&mut live, boot).unwrap();
            let mut rebuilt = Program::new(&live.session);
            let file = &prog.files[0];
            rebuilt.sources = Arc::new(rebuilt.sources.overlay(path, Arc::from(file.bytes(0, file.src_len))));
            rebuilt.load_crate("app", path, 2021, crate::cfg::CfgSet::host(&live.session, &[]), vec![]).unwrap();
            if path == "./src/lib.rs" {
                prog.load_crate_deferred("app", path, 2021, crate::cfg::CfgSet::host(&live.session, &[]), vec![]).unwrap();
                assert_eq!(front_ids_for_program(&live.hydrate, &prog, ids.anchors.clone()).err().unwrap(), "ambiguous target crate app");
            }
            let mut tcx = Tcx::new();
            tcx.collect(&rebuilt);
            let ids = front_ids_for_program(&live.hydrate, &rebuilt, ids.anchors).unwrap();
            let staged = Unit::stage_pool_front(&live.hydrate, rebuilt, tcx, 0, vec![], ids);
            if path == "./src/lib.rs" {
                assert_eq!(staged.unwrap().staged().published_slot_key(0), Some(FnKey::Inst(main, vec![])));
            } else {
                assert_eq!(staged.err().unwrap(), "restored front lacks the launch crate identity");
                assert!(live.fn_map.snapshot().is_empty());
            }
        }
    }

    fn release(u: &mut Unit, id: u32) {
        let f = &mut u.fns[id as usize];
        f.code = u.hydrate_fail_stub;
        f.set_compiled(true);
        f.version += 1;
        u.start_order.push(id);
        jit::SlotWord::of(&u.slots, id).store(f.code, Ordering::Release);
    }

    #[test]
    fn frozen_namespace_and_first_unprepared_demand() {
        isolated_test!(frozen_namespace_and_first_unprepared_demand);
        let Fixture { mut live, mut boot, .. } = fixture();
        boot.bindings.push(Binding { prepared: false, ..row(hash(9)) });
        let b = Bridge::freeze(&mut live, boot).unwrap();
        assert_eq!(live.fns.len(), 1);
        assert!(b.binding(hash(9)).is_some());
        assert_eq!(b.slot(hash(9)), None);
        let main = b.boot.launch.main;
        let mut unlinked = object(19);
        unlinked.linked = false;
        assert!(!b.accepts(&b.slots[0], main, &unlinked, &Proof));
        let stop = std::sync::atomic::AtomicBool::new(true);
        let mut registered = false;
        let row = b.admit(0, main, Arc::new(object(20)), &Proof).unwrap();
        assert!(!Bridge::publish_group(&mut live, &[(row, 0)], LinkCause::Observed,
            &stop, |_| { registered = true; Some(release) }));
        assert!(!registered && b.installed(0).is_none() && !live.fns[0].is_compiled());
        let mut bad_symbol = object(20);
        bad_symbol.links.symbols.push(u32::MAX);
        let row = b.admit(0, main, Arc::new(bad_symbol), &Proof).unwrap();
        assert!(!Bridge::publish_group(&mut live, &[(row, 0)], LinkCause::Observed,
            &relax_pool_wire::NeverCancel, |_| { registered = true; Some(release) }));
        assert!(!registered && b.installed(0).is_none() && !live.fns[0].is_compiled());
        let mut missing = object(19);
        missing.references.push(1); // the second binding has no dispatch slot
        assert!(!b.accepts(&b.slots[0], main, &missing, &Proof));
        missing.references.clear();
        let Selection::General(entry) = &mut missing.selection else { unreachable!() };
        entry.cert_digest = hash(8);
        assert!(!b.accepts(&b.slots[0], main, &missing, &Proof));
        let mut dangling = object(20);
        dangling.references.push(u32::MAX);
        assert!(!b.accepts(&b.slots[0], main, &dangling, &Proof));
        assert!(!b.accepts(&b.slots[0], hash(9), &object(20), &Proof));
        let missing = Arc::new(missing);
        for cause in [LinkCause::Observed, LinkCause::Predicted, LinkCause::Pending] {
            let try_link = |u: &mut Unit, obj| Bridge::publish_at(u, 0, main, 0, obj, Vec::new(), &Proof, cause, release);
            assert!(!try_link(&mut live, missing.clone()));
            let mut fence = b.boot.current.write().unwrap();
            assert!(!try_link(&mut live, Arc::new(object(20))));
            fence.sequence += 1;
            drop(fence);
            assert!(!try_link(&mut live, Arc::new(object(20))));
            b.boot.current.write().unwrap().sequence -= 1;
            assert!(!live.hydrate.is_urgent());
            assert_eq!(live.hydrate.state(), HydrateState::Deferred);
            assert!(b.installed(0).is_none());
        }
        assert!(Bridge::publish(&mut live, main, 0, Arc::new(object(20)), &Proof, release));
        assert_eq!(b.installed(0).unwrap().epoch, BOOT);
        assert!(!live.hydrate.is_urgent());
        assert!(!Bridge::publish(&mut live, hash(9), 0, Arc::new(object(21)), &Proof, release));
        live.hydrate.request(HydrateDemand::Slot(0));
        assert_eq!(live.hydrate.first_demand(), Some(HydrateDemand::Host));
        assert!(live.fn_map.snapshot().is_empty());
        assert_eq!(live.published_slot_key(0), None);
        assert!(matches!(*live.fns[0].key(), FnKey::Glue(jit::GLUE_UNNAMED, _)));
    }

    #[test]
    #[cfg(unix)]
    fn fast_o3_winners_survive_owned_dictionary_binding() {
        isolated_test!(fast_o3_winners_survive_owned_dictionary_binding);
        let src = r#"#![no_std]
            #[cold] #[inline(never)] pub fn slow() -> u64 { 20 }
            pub extern "C" fn main() -> u64 { slow() + 22 }
        "#;
        super::super::pool_runtime::with_precompiled_desktop(src, |out, boot| {
            let bridge = out.unit.hydrate.pool_bridge().unwrap();
            let slow = (0..bridge.slot_count() as u32).find(|&s| bridge.slot_binding(s).unwrap().name.contains("slow")).unwrap();
            assert!(bridge.mapped_o3(out.main) && !bridge.mapped_o3(slow), "the walk leaves the cold body at O1");
            assert!(boot.is_complete_o3().unwrap().is_some());
            assert!(bridge.complete_o3, "the stream's cold O1 body is final, as the precompile counts it");
            assert!(bridge.bodies().any(|(id, _)| id == out.main));
            let main = bridge.installed(out.main).unwrap();
            assert!(main.object.linked);
            let (base, len) = main.object.batch_extent().unwrap();
            assert!((base..base + len).contains(&main.code));
            let BySymbol::Mapped { page, count } = &bridge.boot.bindings.0 else { panic!("expected fast page") };
            let arena = Dictionary::Owned(SymArena::decode_dict(page.checked_dictionary().unwrap()).unwrap());
            let plan = BindingPlan::for_page(&bridge.boot.launch, &arena, page.clone(), *count).unwrap();
            assert_eq!(plan.slots.len(), bridge.slots.len());
            assert!(plan.complete_o3);
            for (slot, projected) in plan.slots.iter().zip(bridge.slots.iter()) {
                assert_eq!(slot.mapped_o3, projected.mapped_o3);
            }
        });
    }

    #[test]
    fn an_archives_aliases_bind_by_their_rows() {
        use super::super::{pool_app::tests::sample, pool_cert::{ProjectionPage, ProofMap}, pool_index::MappedImage};
        let (file, seal, syms, _) = sample();
        let launch = Launch { index: Default::default(), seal, source: SourceFence { sequence: 0, seal: seal.source_seal }, root: pool_identity::CrateLogicalId(hash(1)),
            revision: pool_identity::CrateRevId(hash(1)), dispatch_abi: hash(1), routes_allocator: false, ctors: vec![], main: syms[0], lang: None };
        let page = |change: &dyn Fn(&mut MappedImage)| {
            let mut image = MappedImage::from_archive(&file, &seal, hash(6), 1).unwrap().unwrap();
            change(&mut image);
            Arc::new(ProofMap { count: image.total_syms(), page: ProjectionPage::Image(image), inputs: hash(6), map: file.map(), index: 0..0, proofs: 0..0, cold: 0..0,
                dictionary: 0..0, pack_ids: vec![], stamps: vec![], direct_slots: OnceLock::new() })
        };
        let arena = Dictionary::Owned(SymArena::new());
        let good = page(&|_| {});
        let derived = file.derived.load(std::sync::atomic::Ordering::Relaxed);
        let plan = BindingPlan::for_page(&launch, &arena, good.clone(), syms.len()).unwrap();
        assert_eq!(file.derived.load(std::sync::atomic::Ordering::Relaxed), derived, "an alias was checked by its symbol");
        assert_eq!(plan.aliases[&1], [2]);
        // The launch links a startup function under its handle. A binding states its symbol.
        assert_ne!(good.row(1).unwrap().sym, syms[1]);
        assert_eq!(plan.bindings.get(1).unwrap().sym, syms[1]);
        assert_eq!((plan.bindings.get(2).unwrap().sym, plan.bindings.get(2).unwrap().forward), (syms[2], Some(syms[1])));
        for wrong in [0, 2, 3] {
            let page = page(&|image| image.boot.aliases[0].target = wrong);
            assert!(BindingPlan::for_page(&launch, &arena, page, syms.len()).is_err(), "slot 2 took slot {wrong}'s code");
        }
    }

    #[test]
    fn a_walk_over_installed_bodies_leaves_cold_groups_unmade() {
        const GROUP: usize = BindingSlots::GROUP;
        let count = GROUP * 3 + 5;
        let slots = BindingSlots::Image { traits: vec![0; count].into(), forwards: HashMap::new(),
            groups: (0..count.div_ceil(GROUP)).map(|_| OnceLock::new()).collect() };
        let made = || {
            let BindingSlots::Image { groups, .. } = &slots else { unreachable!() };
            groups.iter().map(|g| g.get().is_some()).collect::<Vec<_>>()
        };
        assert_eq!(slots.resident().count(), 0);
        assert_eq!(made(), [false; 4]);
        for id in [GROUP + 1, count - 1] { assert_eq!(slots[id].binding, id); }
        let ids: Vec<_> = slots.resident().map(|(id, slot)| { assert_eq!(slot.binding, id); id }).collect();
        assert_eq!(ids, (GROUP..GROUP * 2).chain(GROUP * 3..count).collect::<Vec<_>>());
        assert_eq!(made(), [false, true, false, true]);
        assert_eq!(slots.iter().count(), count);
        let BindingSlots::Image { traits, .. } = &slots else { unreachable!() };
        assert_eq!(traits.len(), slots.len());
    }

    #[test]
    fn alias_plan_uses_slot_ordinals_across_unprepared_bindings() {
        isolated_test!(alias_plan_uses_slot_ordinals_across_unprepared_bindings);
        let Fixture { boot, .. } = fixture();
        let main = boot.launch.main;
        let arena = Dictionary::Owned(boot.arena);
        let rows = vec![Binding { prepared: false, ..row(hash(9)) }, row(main),
            Binding { forward: Some(main), ..row(main) }];
        let plan = BindingPlan::new(&boot.launch, &arena, rows).unwrap();
        assert!(plan.slots.iter().all(|slot| !slot.mapped_o3));
        assert_eq!(plan.bindings.lookup(&main), Some((1, Some(0))));
        assert_eq!(plan.slots[1].binding, 2);
        assert_eq!(plan.slots[1].physical, 0);
        assert_eq!(plan.aliases[&0], [1]);
        let rows = vec![Binding { forward: Some(main), ..row(main) }];
        assert!(BindingPlan::new(&boot.launch, &arena, rows).is_err());
    }

    #[test]
    fn late_install_survives_join_and_newer_winner() {
        isolated_test!(late_install_survives_join_and_newer_winner);
        let Fixture { mut live, prog, tcx, mut boot, ids, value, main } = fixture();
        let sym = boot.launch.main;
        boot.bindings.push(Binding { forward: Some(sym), ..row(sym) });
        let b = Bridge::freeze(&mut live, boot).unwrap();
        let staged = stage(&live, prog, tcx, ids);
        let mut candidate = object(21);
        candidate.references.push(b.slot(sym).unwrap());
        candidate.links.symbols.push(b.boot.storage.statics[0].unbound);
        candidate.links.taken.push(1);
        let installed = Arc::new(candidate);
        let mut winner = installed.clone();
        let s = &b.boot.storage.statics[0];
        let tls = &b.boot.storage.tls[&hash(11)];
        // SAFETY: this fixture owns the aligned eight-byte allocation through the join.
        unsafe { (s.address as *mut u64).write(43); }
        live.fns[0].set_ran_before(true, Ordering::Release);
        live.fns[0].first_code_ns.store(123, Ordering::Release);
        let name = live.fns[0].name().as_ptr();
        let entries = [0, 1].map(|id| live.entry(id));
        let up = &mut *live as *mut Unit as usize;
        let (tx, rx) = std::sync::mpsc::channel();
        let publishing = winner.clone();
        let installer = std::thread::spawn(move || crate::owner::call(crate::owner::Class::Program, || {
            // SAFETY: both publications run on the program owner. The fixture pins the
            // unit and the calling thread only reads it again after both turns finish.
            let u = unsafe { &mut *(up as *mut Unit) };
            assert!(Bridge::publish(u, sym, 0, publishing, &Proof, |u, id| {
                release(u, id);
                tx.send(()).unwrap(); // request the join before the log entry is visible
            }));
            [0, 1].map(|id| jit::slot_word(u, id))
        }));
        rx.recv().unwrap();
        winner = Arc::new(object(22));
        let mut published = false;
        // SAFETY: owner exclusion serializes this request with the late install.
        unsafe { Unit::attach_pool_front(up as *mut Unit, staged, |u| {
            assert_eq!(u.fn_map.get(&FnKey::Inst(main, vec![])), Some(0));
            assert!(!u.hydrate.is_ready());
            published = true;
        }) }.unwrap();
        let words = installer.join().unwrap();
        assert!(published && live.hydrate.is_ready());
        let hit = b.installed(1).unwrap();
        assert_eq!(hit.epoch, STAGING);
        assert!(Arc::ptr_eq(&hit.object, &installed));
        assert_ne!(hit.object.entry().unwrap().object_id, winner.entry().unwrap().object_id);
        assert_eq!(live.fns[0].name().as_ptr(), name);
        assert_eq!(words, [0, 1].map(|id| jit::slot_word(&live, id)));
        assert_eq!(entries, [0, 1].map(|id| live.entry(id)));
        assert_ne!(entries[0], entries[1]);
        let tables = live.code.read().unwrap();
        let refs = tables.refs_at(hit.code).unwrap();
        assert_eq!(refs.slots(), [0, 1]);
        assert_eq!(refs.taken(), [1]);
        assert_eq!(refs.statics(), [value.0]);
        drop(tables);
        assert_eq!(live.resolve_alias(1), 0);
        assert_eq!(live.aliased_by[&0], [1]);
        assert_eq!(live.slots_of_defs([main]), [0, 1]);
        assert_eq!(live.start_order, [0, 1]);
        assert!(live.fns[0].is_ran_before(Ordering::Acquire));
        assert_eq!(live.fns[0].first_code_ns.load(Ordering::Acquire), 123);
        assert_eq!(live.statics[&value], s.address);
        assert_eq!(live.syms.addr(relax_backend::rir::Sym::new(b.bound_symbol(s.unbound).unwrap())), s.address);
        assert_eq!(live.syms.value(live.tls_places[&value].sym), tls.value);
        // SAFETY: the fixture still owns the same buffer.
        assert_eq!(unsafe { (s.address as *const u64).read() }, 43);
    }

    #[test]
    fn a_body_is_hidden_only_if_its_crate_and_every_argument_are() {
        let mut a = SymArena::new();
        let def = |krate| {
            let domain = b"relax-def-path-v1";
            let head = [&[0][..], &(domain.len() as u64).to_le_bytes(), domain, &[1], &32u64.to_le_bytes(), &hash(krate).0].concat();
            DefBytes(head.into())
        };
        let ty = |krate| {
            let mut ty = super::super::E::default();
            ty.u8(12); // ADT without regions or type parameters.
            ty.bytes(&def(krate).0);
            ty.u32(0);
            ty.u32(0);
            Arg::Ty(TyBytes(ty.0.into()))
        };
        let mut body = |krate, args| a.intern(hash(krate), Node::Instance { def: def(krate), args }).unwrap();
        let (own, both, brings) = (body(1, vec![]), body(1, vec![ty(1)]), body(1, vec![ty(1), ty(2)]));
        let (shown, unread) = (body(2, vec![]), body(1, vec![Arg::Ty(TyBytes(vec![12].into()))]));
        let twin = a.intern(hash(2), Node::Plain { base: shown }).unwrap();
        let hidden = crate::fxhash::HashSet::from_iter([hash(1)]);
        assert_eq!([own, both, brings, shown, unread, twin].map(|r| names_shown(&a, r, &hidden)), [false, false, true, true, true, true]);
        assert!(names_shown(&a, own, &Default::default()));
    }

    #[test]
    fn proof_keys_include_drop_plan_calls_and_substituted_types() {
        use super::super::{E, pool_pack::digest, pool_symbols::{DropShape, DropStep, UserDrop}};
        let mut a = SymArena::new();
        let def = |s: &'static [u8]| DefBytes(s.into());
        let ty = |s: &'static [u8]| {
            let mut ty = E::default();
            ty.u8(12); // ADT without regions or type parameters.
            ty.bytes(s);
            ty.u32(0);
            ty.u32(0);
            TyBytes(ty.0.into())
        };
        let owner = a.intern(hash(1), Node::Instance { def: def(b"drop"), args: vec![Arg::Ty(ty(b"wrapper"))] }).unwrap();
        let callee = a.intern(hash(1), Node::DropGlue { ty: ty(b"field") }).unwrap();
        let step = DropStep { off: 0, callee, may_unwind: false, packed_copy: None, count: 1, stride: 8 };
        let plan = a.intern(hash(1), Node::DropPlan(Box::new(DropPlanNode { user_drop: Some(UserDrop { key: owner, may_unwind: false }),
            shape: DropShape::Flat(vec![step]) }))).unwrap();
        assert_eq!(proof_keys(&a, plan).unwrap(), BTreeSet::from([digest(b"drop"), digest(b"wrapper"), digest(b"field")]));
        let broken = a.intern(hash(1), Node::DropGlue { ty: TyBytes(vec![12].into()) }).unwrap();
        assert!(proof_keys(&a, broken).is_none());
    }

    #[test]
    fn precompile_rebinds_across_dictionaries_without_lowering() {
        isolated_test!(precompile_rebinds_across_dictionaries_without_lowering);
        use super::super::pool_symbols::{DropShape, DropStep, ReifyReason};
        let Fixture { prog, tcx, mut boot, ids, main, .. } = fixture();
        let parent = *ids.defs.iter().find(|&&d| prog.name(d) == "parent").unwrap();
        let mut u = Unit::new(prog, tcx, 0);
        u.cache_target_only = true;
        let mut index = pool_identity::DefPathIndex::new(&u.prog, &ids.anchors);
        let mut bindings = PrecompileBindings::new(&u, &ids.crates, &ids.anchors, &mut index).unwrap();
        let root = ids.crates[0];
        let def = |d| DefBytes(DefPathId::of(&u.prog, root, d, &ids.anchors).unwrap().bytes().into());
        let a = &mut boot.arena;
        let owner = a.intern(root.0, Node::Instance { def: def(parent), args: vec![] }).unwrap();
        let closure = a.intern(root.0, Node::Closure { owner, place: first_closure_place(&u, parent), captures: vec![] }).unwrap();
        let twin = a.intern(root.0, Node::Plain { base: closure }).unwrap();
        let before = u.fns.len();
        let mut copied = SymArena::new();
        let Some(Prepared::Key(prepared)) = bindings.worker()(&u, a, owner) else { panic!("an instance is ready") };
        assert_eq!(prepared, FnKey::Inst(parent, vec![]));
        assert!(bindings.worker()(&u, a, twin).is_none());
        let wrong = a.intern(root.0, Node::Instance { def: def(parent), args: vec![Arg::Ty(TyBytes(vec![1].into()))] }).unwrap();
        assert!(bindings.worker()(&u, a, wrong).is_none());
        let other_crate = CrateLogicalId(hash(9));
        let changed = index.path(&u.prog, other_crate, parent).unwrap();
        assert_eq!(changed, DefPathId::of(&u.prog, other_crate, parent, &ids.anchors).unwrap());
        let wrong = a.intern(other_crate.0, Node::Instance { def: def(parent), args: vec![] }).unwrap();
        assert!(bindings.worker()(&u, a, wrong).is_none());
        for prepared in [Some(&prepared), None] {
            assert_eq!(bindings.proof_instance(&u, a, owner, prepared).as_deref(), Some(&FnKey::Inst(parent, Vec::new())));
        }
        let proof = copied.share_leaf(a, owner).unwrap();
        assert_eq!(copied.sym(proof), a.sym(owner));
        assert_eq!(proof_keys(a, twin).unwrap(), BTreeSet::from([super::super::pool_pack::digest(&def(parent).0)]));
        assert!(copied.share_leaf(a, twin).is_err());
        // A worker reads glue, shims and closures as the owner would.
        let ty = |bytes: &[u8]| TyBytes(bytes.to_vec().into());
        let fn_ptr = {
            let mut out = super::super::E::default();
            out.u8(super::super::TY_FN_PTR);
            out.u32(0);
            for b in [1, 0, 0, 0] { out.u8(b); } // `fn() -> bool`
            out.u32(0);
            ty(&out.0)
        };
        let args = || vec![Arg::Ty(ty(&[1]))];
        let nodes = [
            Node::DropGlue { ty: ty(&[1]) }, Node::CloneGlue { ty: ty(&[2]) }, Node::CtorGlue { variant: 3, fn_ptr: fn_ptr.clone() },
            Node::VTableShim { def: def(main), args: args() }, Node::ReifyShim { def: def(main), reason: ReifyReason::Vtable, args: args() },
            Node::FnPtrShim { def: def(main), fn_ptr: Box::new(fn_ptr.clone()), args: args() },
            Node::FnPtrAsPtrShim { def: def(main), fn_ptr: Box::new(fn_ptr.clone()), args: args() },
            Node::FnPtrFromPtrShim { def: def(main), fn_ptr: Box::new(fn_ptr), args: args() },
            Node::ClosureOnceShim { call_once: def(main), closure: def(parent), track_caller: true, args: args() },
        ].map(|node| a.intern(root.0, node).unwrap());
        for r in nodes {
            let Some(Prepared::Key(key)) = bindings.worker()(&u, a, r) else { panic!("{:?}", a.node(r)) };
            assert_eq!(Some(key), bindings.independent(&u, a, r));
        }
        let Some(Prepared::Closure(site)) = bindings.worker()(&u, a, closure) else { panic!("a closure is ready") };
        let Node::Closure { place: OwnerPlace::Ordinal { ordinal, fingerprint }, .. } = *a.node(closure) else { unreachable!() };
        assert_eq!((site.item, site.place), (parent, (ordinal, fingerprint)));
        let stale = a.intern(root.0, Node::Closure { owner, place: OwnerPlace::Ordinal { ordinal, fingerprint: !fingerprint }, captures: vec![] }).unwrap();
        assert!(bindings.worker()(&u, a, stale).is_none());
        assert_eq!(u.fns.len(), before, "neither proofs nor workers allocate a slot");
        let twin_id = bindings.slot(&u, a, a.sym(twin), None).unwrap();
        let child_id = bindings.slot(&u, a, a.sym(closure), None).unwrap();
        let parent_id = bindings.slot(&u, a, a.sym(owner), None).unwrap();
        assert_eq!(u.fns[twin_id as usize].key(), &FnKey::Plain(child_id));
        assert_eq!(u.fns[child_id as usize].key(), &FnKey::Closure(site.at.0, site.at.1, parent_id));
        assert_eq!(u.fns[parent_id as usize].key(), &FnKey::Inst(parent, vec![]));
        let mut other = SymArena::new();
        let again = other.intern_expanded(&a.expanded(twin)).unwrap();
        assert_ne!(again, twin);
        assert_eq!(bindings.slot(&u, &other, other.sym(again), None), Some(twin_id));
        let shim = a.intern(root.0, Node::ReifyShim { def: def(main), reason: ReifyReason::Absent, args: vec![] }).unwrap();
        let shim_id = bindings.slot(&u, a, a.sym(shim), None).unwrap();
        assert!(matches!(u.fns[shim_id as usize].key(), FnKey::Shim(_)));
        let inner = a.intern(root.0, Node::DropPlan(Box::new(DropPlanNode { user_drop: None, shape: DropShape::Flat(vec![]) }))).unwrap();
        let step = DropStep { off: 0, callee: inner, may_unwind: false, packed_copy: None, count: 1, stride: 8 };
        let plan = a.intern(root.0, Node::DropPlan(Box::new(DropPlanNode { user_drop: None, shape: DropShape::Flat(vec![step]) }))).unwrap();
        let before = u.fns.len();
        let plan_id = bindings.slot(&u, a, a.sym(plan), None).unwrap();
        assert!(matches!(u.fns[plan_id as usize].key(), FnKey::Glue(g, _) if jit::is_drop_plan_glue(*g)));
        assert_eq!(u.fns.len(), before + 1, "embedded plans do not allocate dispatch slots");
        assert!(u.fns.iter().all(|f| !f.is_compiled() && f.code_len == 0));
    }

    #[test]
    fn full_attach_preserves_declarations_for_repeated_import_lookup() {
        isolated_test!(full_attach_preserves_declarations_for_repeated_import_lookup);
        let Fixture { mut live, prog, tcx, mut boot, ids, .. } = fixture();
        let defs = ["first_abs", "second_abs"].map(|name| *ids.defs.iter().find(|&&d| prog.name(d) == name).unwrap());
        let first = live.syms.intern(crate::syms::SymKind::Foreign("abs".into()), 1);
        let symbols = [first, live.syms.import_alias(first.id).unwrap()];
        assert_ne!(symbols[0], symbols[1]);
        for (d, sym) in defs.into_iter().zip(symbols) {
            let path = DefPathId::of(&prog, ids.crates[0], d, &ids.anchors).unwrap();
            boot.storage.imports.insert(path.digest(), Import { name: "abs".into(), sym_id: sym.id,
                def: Some(DefBytes(path.shared_bytes())) });
        }
        let bridge = Bridge::freeze(&mut live, boot).unwrap();
        let staged = stage(&live, prog, tcx, ids);
        // SAFETY: this test is the only owner of the pinned live Unit.
        unsafe { Unit::attach_pool_front(&mut *live, staged, |_| {}) }.unwrap();
        for (d, sym) in defs.into_iter().zip(symbols).rev() {
            assert_eq!(live.foreign_sym(d), Some(sym));
            assert_eq!(live.foreign_sym(d), Some(sym));
            assert_eq!(live.syms.foreign_def(sym.id), Some(d));
        }
        assert_eq!(bridge.boot.storage.imports.len(), 2);
    }

    /// A live edit pairs a sin and a cos whose symbols the pool bound, also when only one is the pool's.
    #[test]
    fn pool_imports_pair_sin_and_cos() {
        isolated_test!(pool_imports_pair_sin_and_cos);
        use relax_backend::passes::SINCOS;
        if !jit::SINCOS_TARGET { return; }
        let Fixture { mut live, prog, tcx, mut boot, ids, .. } = fixture();
        let [sinf, cosf, sin, cos] = ["pool_sinf", "pool_cosf", "pool_sin", "new_cos"]
            .map(|name| *ids.defs.iter().find(|&&d| prog.name(d) == name).unwrap());
        for (d, name) in [(sinf, "sinf"), (cosf, "cosf"), (sin, "sin")] {
            // an alias, as a pool names them: no lookup by name finds it
            let first = live.syms.intern(crate::syms::SymKind::Foreign(name.into()), 1);
            let path = DefPathId::of(&prog, ids.crates[0], d, &ids.anchors).unwrap();
            boot.storage.imports.insert(path.digest(), Import { name: name.into(), sym_id: live.syms.import_alias(first.id).unwrap().id,
                def: Some(DefBytes(path.shared_bytes())) });
        }
        let _bridge = Bridge::freeze(&mut live, boot).unwrap();
        let staged = stage(&live, prog, tcx, ids);
        // SAFETY: this test is the only owner of the pinned live Unit.
        unsafe { Unit::attach_pool_front(&mut *live, staged, |_| {}) }.unwrap();
        for (wide, s, c) in [(0, sinf, cosf), (1, sin, cos)] {
            for order in [[s, c], [c, s]] {
                *SINCOS.lock().unwrap() = [None, None];
                let [a, b] = order.map(|d| live.foreign_sym(d).unwrap().id);
                let want = if order[0] == s { (a, b) } else { (b, a) };
                let (sn, cs, both) = SINCOS.lock().unwrap()[wide].unwrap();
                assert_eq!((sn, cs), want);
                assert!(matches!(live.syms.kind_ref(both.id), Some(crate::syms::SymKind::Rt(_))));
            }
        }
    }

    #[test]
    fn precompile_shares_locations_but_not_expressions_for_one_file_in_two_modules() {
        isolated_test!(precompile_shares_locations_but_not_expressions_for_one_file_in_two_modules);
        use super::super::pool_runtime::pool_file_id;
        let session = Arc::new(crate::Session::default());
        let mut prog = Program::new(&session);
        let src = br#"#![no_std]
            #[path = "common.rs"] mod first;
            #[path = "common.rs"] mod second;
        "#;
        prog.sources = Arc::new(prog.sources.overlay("/src/lib.rs", Arc::from(&src[..]))
            .overlay("/src/common.rs", Arc::from(&b"pub fn run() { let f = || 42; }"[..])));
        prog.load_crate("shared", "/src/lib.rs", 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        u.cache_target_only = true;
        let anchors = Anchors::of(&[("ws", "/src")], "/std");
        let mut index = pool_identity::DefPathIndex::new(&u.prog, &anchors);
        let bindings = PrecompileBindings::new(&u, &[CrateLogicalId(hash(1))], &anchors, &mut index).unwrap();
        let root = pool_file_id(&anchors, "/src/lib.rs").unwrap();
        let common = pool_file_id(&anchors, "/src/common.rs").unwrap();
        let first = u.prog.file_paths.iter().position(|p| pool_file_id(&anchors, p) == Some(common)).unwrap();
        assert_eq!(bindings.site_file(common), Some(first as u32));
        assert_eq!(bindings.decoder.file(common), None);
        assert_eq!(bindings.decoder.file(root), Some(0));
        assert_eq!(bindings.site_file(root), Some(0));
        assert_eq!(bindings.site_file(hash(2)), None);
    }

    #[test]
    fn precompile_imports_require_the_receivers_path_link_name_and_kind() {
        isolated_test!(precompile_imports_require_the_receivers_path_link_name_and_kind);
        use pool_data::{ImportKind, ImportPolicy};
        let session = Arc::new(crate::Session::default());
        let mut prog = Program::new(&session);
        let src = br#"#![no_std]
            extern "C" {
                #[link_name = "abs"] fn magnitude(n: i32) -> i32;
                static foreign_value: i32;
            }
        "#;
        prog.sources = Arc::new(prog.sources.overlay("src/lib.rs", Arc::from(&src[..])));
        prog.load_crate("shared", "src/lib.rs", 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        u.cache_target_only = true;
        let root = CrateLogicalId(hash(1));
        let anchors = Anchors::current("");
        let mut index = pool_identity::DefPathIndex::new(&u.prog, &anchors);
        let bindings = PrecompileBindings::new(&u, &[root], &anchors, &mut index).unwrap();
        let path = |krate, name: &str| {
            let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
            DefPathId::of(&u.prog, krate, d, &anchors).unwrap()
        };
        let function = path(root, "magnitude");
        let value = path(root, "foreign_value");
        let other = path(CrateLogicalId(hash(3)), "magnitude");
        let mut import = pool_data::Import { kind: ImportKind::Function, abi: hash(2), def: function.digest(),
            name: "abs".into(), policy: ImportPolicy::Required };
        assert!(bindings.import(&u, function.bytes(), &import));
        import.def = other.digest();
        assert!(!bindings.import(&u, function.bytes(), &import));
        assert!(!bindings.import(&u, other.bytes(), &import));
        import.def = function.digest();
        import.name = "magnitude".into();
        assert!(!bindings.import(&u, function.bytes(), &import));
        import.def = value.digest();
        import.name = "foreign_value".into();
        assert!(!bindings.import(&u, value.bytes(), &import));
        import.kind = ImportKind::Static;
        assert!(bindings.import(&u, value.bytes(), &import));

        // A forged binding cannot mix a function with a static even when
        // the loader presents the same external name and address.
        let Fixture { mut live, mut boot, .. } = fixture();
        let sym = live.syms.intern(crate::syms::SymKind::Foreign("abs".into()), 1);
        for path in [function, value] {
            boot.storage.imports.insert(path.digest(), Import { name: "abs".into(), sym_id: sym.id,
                def: Some(DefBytes(path.shared_bytes())) });
        }
        assert_eq!(Bridge::freeze(&mut live, boot).err().unwrap(), "invalid pool foreign symbol");
    }

    #[test]
    fn async_fn_body_round_trips_beside_nested_closures() {
        isolated_test!(async_fn_body_round_trips_beside_nested_closures);
        let source = "#![no_std] pub async fn read() -> u64 { let f = || 42; f() }";
        let (u, ids) = crate::jit::tests::unit_of_session("async_fn_identity", source, &["read"], crate::Session::default());
        let FnKey::Inst(d, _) = *u.fns[ids[0] as usize].key() else { unreachable!() };
        let item = u.prog.def(d);
        let file = item.file;
        let block = u.prog.fn_body(file, item.item).unwrap().unwrap();
        let body = crate::tcx::ASYNC_FN_BODY | block.0;
        let ords = super::super::pool_closure_ords(&u, file, item.item).unwrap();
        assert_eq!(&ords[..ords.len() - 1], crate::program::closure_exprs(&u.prog, d));
        assert_eq!(ords.last(), Some(&body));
        let fp = super::super::closure_text_only_fp(&u, file, body).unwrap();
        let mut decoder = Decoder::new(DecodeFrom::Precompile {
            index: Default::default(), missing_coroutine: false, worker: false,
        });
        let ord = ords.len() as u32 - 1;
        assert_eq!(decoder.closure_at(&u, d, ord, fp), Some((file, body)));
        assert!(decoder.closure_at(&u, d, ord, fp ^ 1).is_none());
    }

    #[test]
    fn precompile_binding_misses_do_not_attach_aliases_or_coroutines() {
        isolated_test!(precompile_binding_misses_do_not_attach_aliases_or_coroutines);
        let Fixture { prog, tcx, mut boot, ids, .. } = fixture_with_collision(Some("run"));
        let parent = *ids.defs.iter().find(|&&d| prog.name(d) == "parent").unwrap();
        let mut u = Unit::new(prog, tcx, 0);
        u.cache_target_only = true;
        let mut index = pool_identity::DefPathIndex::new(&u.prog, &ids.anchors);
        let mut bindings = PrecompileBindings::new(&u, &ids.crates, &ids.anchors, &mut index).unwrap();
        let root = ids.crates[0];
        let a = &mut boot.arena;
        let before = u.fns.len();
        let main = a.lookup(&boot.launch.main).unwrap();
        let def = DefBytes(DefPathId::of(&u.prog, root, parent, &ids.anchors).unwrap().bytes().into());
        let owner = a.intern(root.0, Node::Instance { def: def.clone(), args: vec![] }).unwrap();
        let alias = a.intern(root.0, Node::Alias { target: main, kind: super::super::pool_symbols::AliasKind::MonoFold,
            def: def.clone(), args: vec![] }).unwrap();
        let place = first_closure_place(&u, parent);
        let OwnerPlace::Ordinal { ordinal, fingerprint } = place else { unreachable!() };
        let changed = OwnerPlace::Ordinal { ordinal, fingerprint: fingerprint ^ 1 };
        let bad = a.intern(root.0, Node::Closure { owner, place: changed, captures: vec![] }).unwrap();
        let frame = a.intern(root.0, Node::Coroutine(Box::new(super::super::pool_symbols::CoroutineNode { owner, place: place.clone(), captures: vec![], frame: frame(24) }))).unwrap();
        // A coroutine argument requests a marker while decoding the type.
        // An offline miss cannot make the receiver interpret a closure as async.
        let mut arg = super::super::E::default();
        arg.u8(30);
        arg.u8(14);
        arg.bytes(&def.0);
        arg.u32(0);
        arg.u32(0);
        arg.u32(ordinal);
        arg.u64(fingerprint);
        let malformed = a.intern(root.0, Node::Closure { owner, place: place.clone(), captures: vec![TyBytes(arg.0.into())] }).unwrap();
        for key in [main, alias, bad, frame, malformed] {
            assert!(bindings.worker()(&u, a, key).is_none());
            assert_eq!(bindings.slot(&u, a, a.sym(key), None), None);
        }
        assert_eq!(u.fns.len(), before);
        assert!(u.aliased_by.is_empty());
        let valid = a.intern(root.0, Node::Closure { owner, place, captures: vec![] }).unwrap();
        let id = bindings.slot(&u, a, a.sym(valid), None).unwrap();
        assert_eq!(bindings.confirmed(&a.sym(valid)), None);
        bindings.confirm(a.sym(valid), id);
        assert_eq!(bindings.confirmed(&a.sym(valid)), Some(id));
        assert_eq!(bindings.confirmed(&a.sym(owner)), None);
        let FnKey::Closure(file, expr, _) = *u.fns[id as usize].key() else { unreachable!() };
        assert!(!u.tcx.coroutines.contains(&(file, expr)));
    }

    #[test]
    fn private_parent_chain_and_structural_plans() {
        isolated_test!(private_parent_chain_and_structural_plans);
        let Fixture { mut live, prog, tcx, mut boot, ids, .. } = fixture();
        let d = *ids.defs.iter().find(|&&d| prog.name(d) == "parent").unwrap();
        let file = prog.def(d).file;
        let item = crate::program::item_in_version(&prog, d, file).unwrap();
        let expr = crate::program::closure_exprs_at(&prog, file, item)[0];
        let root = ids.launch.root;
        let def = DefBytes(DefPathId::of(&prog, root, d, &ids.anchors).unwrap().bytes().into());
        let mut source = Unit::new(prog, tcx, 0);
        let fingerprint = super::super::closure_text_only_fp(&source, file, expr).unwrap();
        let prog = std::mem::replace(&mut source.prog, Program::new(&live.session));
        let tcx = std::mem::replace(&mut source.tcx, Tcx::new());
        let a = &mut boot.arena;
        let owner = a.intern(root.0, Node::Detached { def, args: vec![], parent: None }).unwrap();
        let closure = a.intern(root.0, Node::Closure { owner, place: OwnerPlace::Ordinal { ordinal: 0, fingerprint },
            captures: vec![] }).unwrap();
        let twin = a.intern(root.0, Node::Plain { base: closure }).unwrap();
        let plan = a.intern(root.0, Node::DropPlan(Box::new(DropPlanNode { user_drop: None, shape: super::super::pool_symbols::DropShape::Flat(vec![]) }))).unwrap();
        for r in [twin, closure, plan] { boot.bindings.push(row(a.sym(r))); }
        Bridge::freeze(&mut live, boot).unwrap();
        let staged = stage(&live, prog, tcx, ids);
        assert_eq!(live.fns.len(), 4);
        assert!(live.fn_map.snapshot().is_empty());
        // SAFETY: the sole owner pins this unit and its gate.
        unsafe { Unit::attach_pool_front(&mut *live, staged, |_| {}) }.unwrap();
        assert_eq!(live.fns.len(), 5);
        assert_eq!(live.published_slot_key(1), Some(FnKey::Plain(2)));
        assert_eq!(live.published_slot_key(2), Some(FnKey::Closure(file, expr, 4)));
        assert_eq!(live.published_slot_key(4), Some(FnKey::Inst(d, vec![])));
        assert_eq!(live.fns[4].code, live.slots.stub(4));
        assert_ne!(jit::slot_word(&live, 4), 0);
        let plan = live.drop_plans.intern(crate::lower::drop_plan::DropPlan::Flat { user_drop: None, steps: vec![] });
        let key = crate::lower::drop_plan::plan_key(&live, plan);
        assert_eq!(live.hydrate.pool_bridge().unwrap().prepared_key(&live, &key), Some(3));
        assert_eq!(live.published_slot_key(3), Some(key));
    }

    #[test]
    fn a_whole_front_takes_a_running_coroutines_frame_from_its_pool() {
        isolated_test!(a_whole_front_takes_a_running_coroutines_frame_from_its_pool);
        use crate::types::{ClosureArgs, FnHeader, List, RegionArgsId, TyKind};
        let Fixture { mut live, prog, tcx, mut boot, ids, .. } = fixture();
        let d = *ids.defs.iter().find(|&&d| prog.name(d) == "parent").unwrap();
        let file = prog.def(d).file;
        let expr = crate::program::closure_exprs_at(&prog, file, crate::program::item_in_version(&prog, d, file).unwrap())[0];
        let root = ids.launch.root;
        let def = DefBytes(DefPathId::of(&prog, root, d, &ids.anchors).unwrap().bytes().into());
        let mut source = Unit::new(prog, tcx, 0);
        let place = first_closure_place(&source, d);
        let prog = std::mem::replace(&mut source.prog, Program::new(&live.session));
        let tcx = std::mem::replace(&mut source.tcx, Tcx::new());
        let a = &mut boot.arena;
        let owner = a.intern(root.0, Node::Instance { def, args: vec![] }).unwrap();
        let poll = a.intern(root.0, Node::Coroutine(Box::new(super::super::pool_symbols::CoroutineNode { owner, place, captures: vec![], frame: frame(24) }))).unwrap();
        boot.bindings.push(row(a.sym(poll)));
        Bridge::freeze(&mut live, boot).unwrap();
        let staged = stage(&live, prog, tcx, ids);
        // SAFETY: the sole owner pins this unit and its gate.
        unsafe { Unit::attach_pool_front(&mut *live, staged, |_| {}) }.unwrap();
        crate::owner::call(crate::owner::Class::Program, || {
            let tys = &live.tcx.tys;
            let ty = tys.intern(TyKind::Closure(file, expr, ClosureArgs {
                parent_args: tys.intern(TyKind::FnDef(d, List::EMPTY, RegionArgsId::EMPTY)),
                closure_kind_ty: tys.prim(crate::program::Prim::I8),
                closure_sig_as_fn_ptr_ty: tys.intern(TyKind::FnPtr(List::EMPTY, tys.u32_, FnHeader::RUST, 0)),
                tupled_upvars_ty: tys.unit,
            }));
            assert_eq!(live.closure_fn_id(ty), Some(1));
            let layout = live.layout_of(ty);
            assert_eq!((layout.size, layout.align), (24, 8));
            assert!(live.tcx.coro_shapes.get(&ty).is_none(), "its body is not lowered for a layout");
        });
        // An app that replaces this one takes the front's memory.
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // SAFETY: the fixture owns the live unit.
        while let Err(why) = unsafe { jit::release_pool_front(&mut *live, "replaced") } {
            assert!(std::time::Instant::now() < end, "{why}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(live.prog.files.is_empty() && !live.hydrate.is_ready());
    }

    fn rejected_join(edit: bool) {
        let Fixture { mut live, prog, tcx, mut boot, ids, .. } = fixture();
        if !edit { boot.storage.tls.get_mut(&hash(11)).unwrap().value += 1; }
        let b = Bridge::freeze(&mut live, boot).unwrap();
        let staged = stage(&live, prog, tcx, ids);
        assert!(Bridge::publish(&mut live, b.boot.launch.main, 0, Arc::new(object(21)), &Proof, release));
        if edit { b.boot.current.write().unwrap().sequence += 1; }
        let s = &b.boot.storage.statics[0];
        // SAFETY: this fixture owns the aligned static.
        unsafe { (s.address as *mut u64).write(99); }
        live.fns[0].set_ran_before(true, Ordering::Release);
        let before = (live.syms.len(), live.fns.len(), jit::slot_word(&live, 0), live.fns[0].name().as_ptr());
        let mut published = false;
        // SAFETY: the fixture owns the live unit throughout preflight.
        let error = unsafe { Unit::attach_pool_front(&mut *live, staged, |_| published = true) }.unwrap_err();
        assert!(error.contains(if edit { "source changed" } else { "TLS" }), "{error}");
        assert_eq!(live.hydrate.failure_message(), Some(error));
        assert!(!published && live.prog.crates.is_empty() && live.fn_map.snapshot().is_empty());
        assert!(live.statics.is_empty() && live.tls_places.is_empty());
        assert_eq!(before, (live.syms.len(), live.fns.len(), jit::slot_word(&live, 0), live.fns[0].name().as_ptr()));
        assert!(live.fns[0].is_ran_before(Ordering::Acquire));
        assert!(live.published_slot_key(0).is_none());
        assert!(b.bound_symbol(s.unbound).is_none());
        // SAFETY: failed publication leaves this live allocation untouched.
        assert_eq!(unsafe { (s.address as *const u64).read() }, 99);
    }

    #[test]
    fn pool_sparse_demand_refuses_only_referenced_ambiguous_paths() {
        isolated_test!(pool_sparse_demand_refuses_only_referenced_ambiguous_paths);
        for name in ["parent", "run", "VALUE"] {
            let Fixture { mut live, prog, tcx, boot, ids, .. } = fixture_with_collision(Some(name));
            let path = |d| DefPathId::of(&prog, ids.crates[0], d, &ids.anchors).unwrap();
            let end = ids.defs.len();
            assert_eq!(path(ids.defs[end - 2]), path(ids.defs[end - 1]));
            Bridge::freeze(&mut live, boot).unwrap();
            let stage = Unit::stage_pool_front_sparse(&live.hydrate, prog, tcx, 0, vec![], ids, &[0]);
            assert_eq!(stage.is_ok(), name == "parent", "{name}");
        }
    }

    #[test]
    fn pool_full_front_refuses_only_referenced_ambiguous_paths() {
        isolated_test!(pool_full_front_refuses_only_referenced_ambiguous_paths);
        for name in ["parent", "run", "VALUE"] {
            let Fixture { mut live, prog, tcx, boot, ids, main, .. } = fixture_with_collision(Some(name));
            Bridge::freeze(&mut live, boot).unwrap();
            let stage = Unit::stage_pool_front(&live.hydrate, prog, tcx, 0, vec![], ids);
            if name == "parent" {
                let stage = stage.unwrap();
                assert_eq!(stage.staged().published_slot_key(0), Some(FnKey::Inst(main, vec![])));
            } else {
                let error = stage.err().unwrap();
                if name == "run" {
                    assert!(error.contains("invalid pool identity"), "{error}");
                } else {
                    assert!(error.contains("ambiguous definition binding") && error.contains("VALUE")
                        && error.contains("lib.rs"), "{error}");
                }
                assert!(live.statics.is_empty() && live.fn_map.snapshot().is_empty());
            }
        }
    }

    #[test]
    fn failed_preflight_is_atomic() {
        isolated_test!(failed_preflight_is_atomic);
        rejected_join(false);
    }

    #[test]
    fn source_generation_prevents_rebinding() {
        isolated_test!(source_generation_prevents_rebinding);
        rejected_join(true);

        let Fixture { mut live, boot, .. } = fixture();
        let Boot { launch, lease, current, arena, bindings, sharing, storage } = boot;
        let arena = Dictionary::Owned(arena);
        let plan = BindingPlan::new(&launch, &arena, bindings).unwrap();
        current.write().unwrap().sequence += 1;
        let boot = Boot { launch, lease, current, arena, bindings: BindingRows::Checked(plan), sharing, storage };
        let error = Bridge::freeze_linked(&mut live, boot, &relax_pool_wire::NeverCancel).err().unwrap();
        assert_eq!(error, "pool source changed before launch");
        assert!(live.hydrate.pool.get().is_none() && live.fns.len() == 0);
    }

    #[test]
    fn cancelled_stage_wakes_host_and_preserves_first_demand() {
        isolated_test!(cancelled_stage_wakes_host_and_preserves_first_demand);
        let Fixture { mut live, prog, tcx, boot, ids, .. } = fixture();
        Bridge::freeze(&mut live, boot).unwrap();
        let staged = stage(&live, prog, tcx, ids);
        let gate = live.hydrate.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        gate.set_on_urgent(Box::new(move || tx.send(()).unwrap()));
        let child = std::thread::spawn(move || gate.wait_ready_for_compile(false, || false));
        rx.recv().unwrap();
        live.hydrate.request(HydrateDemand::Slot(0));
        drop(staged);
        live.hydrate.mark_ready();
        assert_eq!(child.join().unwrap(), Err("pool hydration cancelled".into()));
        assert_eq!(live.hydrate.first_demand(), Some(HydrateDemand::Host));
        assert_eq!(live.hydrate.state(), HydrateState::Failed);
        assert_eq!(live.published_slot_key(0), None);
    }

    #[test]
    fn conflicting_definitions_fail_in_private() {
        isolated_test!(conflicting_definitions_fail_in_private);
        let Fixture { mut live, prog, tcx, mut boot, ids, .. } = fixture();
        boot.storage.statics.push(Static { def: boot.storage.statics[0].def.clone(), unbound: 0, address: 0, size: 8, initial: None });
        Bridge::freeze(&mut live, boot).unwrap();
        let err = Unit::stage_pool_front(&live.hydrate, prog, tcx, 0, vec![], ids).err().unwrap();
        assert!(err.contains("conflicting pool static"), "{err}");
        assert_eq!(live.hydrate.state(), HydrateState::Failed);
        assert!(live.fn_map.snapshot().is_empty() && live.statics.is_empty());
    }
}

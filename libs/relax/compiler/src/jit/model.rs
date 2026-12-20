//! The unit's core types: function keys and slots, runtime tables, the unit and its statistics.

use super::*;

/// A stored copy or fact need not have executable code or a slot. The top
/// lineage is reserved for context sentinels, never a table number.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Callee(u32);

impl Callee {
    pub(crate) const NO_SLOT: Self = Self(u32::MAX);
    pub(crate) const CTX_SELF: Self = Self(u32::MAX - 1);

    pub(crate) fn from_slot(slot: u32) -> Self {
        assert!(slot < 1 << 31);
        Self(slot)
    }

    pub(crate) fn try_from_ident(lineage: u32, ident: u32) -> Option<Self> {
        (lineage < 127 && ident < 1 << 24).then_some(Self(0x8000_0000 | lineage << 24 | ident))
    }

    pub(crate) fn as_slot(self) -> Option<u32> {
        (self.0 < 1 << 31).then_some(self.0)
    }

    pub(crate) fn as_ident(self) -> Option<(u8, u32)> {
        (0x8000_0000..0xff00_0000).contains(&self.0).then_some(((self.0 >> 24) as u8 & 127, self.0 & 0x00ff_ffff))
    }
}

#[test]
fn lazy_callee_packing_reserves_sentinels() {
    assert_eq!(std::mem::size_of::<Callee>(), 4);
    let last = Callee::try_from_ident(126, (1 << 24) - 1).unwrap();
    assert_eq!(last.as_ident(), Some((126, (1 << 24) - 1)));
    assert_eq!(last.as_slot(), None);
    assert_eq!(Callee::from_slot(0x7fff_ffff).as_slot(), Some(0x7fff_ffff));
    assert_eq!(Callee::try_from_ident(127, 0), None);
    assert_eq!(Callee::try_from_ident(0, 1 << 24), None);
    for marker in [Callee::NO_SLOT, Callee::CTX_SELF] {
        assert_eq!((marker.as_slot(), marker.as_ident()), (None, None));
    }
}

impl From<u32> for Callee {
    fn from(slot: u32) -> Self { Self::from_slot(slot) }
}

/// How an identity reached the slot table. Stored code needs no speculative lowering.
#[derive(Clone, Copy)]
pub(crate) enum SlotSource<'a> {
    Demand,
    Stored(Option<&'a std::sync::Arc<str>>),
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum FnKey {
    Shim(ShimInstance),
    Inst(DefId, Vec<TyId>),
    /// (file, closure expr, parent fn slot)
    Closure(u32, u32, u32),
    /// compiler-generated helper for a type: (kind, type); GLUE_DROP = drop in place. A u32, as
    /// a variant index is: a constructor's kind is GLUE_CTOR + its variant index
    Glue(u32, TyId),
    /// the sandboxed twin of a slot (sandbox.rs): the same RIR compiled with every memory
    /// access confined to the calling module's arena, calls and fn values redirected to twins
    Sandbox(u32),
    /// SPEC-V: the unverified-mode twin of a slot: the same body built as unverified code (baseline,
    /// no `noalias`, its own aliasing-prone calls going to twins too). Unverified code calls it
    /// instead of the slot when it passes `&mut` next to another pointer-holding argument, so a
    /// call that breaks the borrow rules never runs code compiled under the `noalias` assumption.
    Plain(u32),
    /// the constant-evaluation twin of a slot (ctfe_twin.rs): its body as lowered, counting
    /// rustc's const-eval steps, its calls going to twins; baseline only, never cached, inlined
    /// or tiered up
    Ctfe(u32),
}

/// Round 23: the erased nightly Instance identity survives slot interning and caching.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct ShimInstance {
    pub kind: ShimKind,
    pub args: Vec<TyId>,
}

pub const GLUE_DROP: u32 = 0;

/// A canonical drop plan's index in `Unit::drop_plans` (lower/drop_plan.rs). Process-local: never
/// written to the disk cache or the startup image (they write the plan's structure).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct DropPlanId(pub u32);

/// Bit 31 marks a canonical drop plan's glue slot: `FnKey::Glue(GLUE_DROP_PLAN_BASE | plan, ())`
/// (lower/drop_plan.rs). A constructor's kind (GLUE_CTOR + a variant index below 2^30) never has it.
pub const GLUE_DROP_PLAN_BASE: u32 = 0x8000_0000;

/// Whether glue kind `kind` is a canonical drop plan's.
#[inline]
pub const fn is_drop_plan_glue(kind: u32) -> bool {
    kind & GLUE_DROP_PLAN_BASE != 0
}

/// Whether glue kind `kind` drops in place: a type's own drop glue or a canonical drop plan's.
#[inline]
pub const fn is_drop_glue(kind: u32) -> bool {
    kind == GLUE_DROP || is_drop_plan_glue(kind)
}

/// The plan a drop plan glue kind names.
#[inline]
pub const fn drop_plan_id(kind: u32) -> DropPlanId {
    DropPlanId(kind & !GLUE_DROP_PLAN_BASE)
}

/// The glue kind of plan `id`.
#[inline]
pub const fn drop_plan_glue(id: DropPlanId) -> u32 {
    GLUE_DROP_PLAN_BASE | id.0
}

pub const GLUE_CLONE: u32 = 4;

/// `dyn Fn` entry for a callable without state (fn item, fn pointer, capture-free closure):
/// `fn(env, args..) -> R` forwarding to it

/// a #[track_caller] fn as a value: forwards with its definition site as the location

/// a tuple-struct / tuple-variant constructor used as a fn value: GLUE_CTOR + variant index,
/// for the constructor's fn pointer type `fn(fields..) -> Adt`
pub const GLUE_CTOR: u32 = 16;

/// a slot of the startup image whose identity is still encoded (cache/image.rs, `name_slot`), or
/// whose key did not decode: never built
pub const GLUE_UNNAMED: u32 = 15;

/// SPEC-V: a body's standing with the borrow checker.
pub(crate) enum Verdict {
    Clean,
    /// rejected (the checker's errors)
    Failed(Vec<crate::borrowck::event::GandalfEvent>),
    /// not checked yet
    Pending,
    /// the checker ended without a verdict (it does not cover this body): never verified
    Unverifiable(String),
}

/// Facts of the build that produced the staged bytes. At first use the
/// slot's lowering may already have been replaced or reclaimed.
#[derive(Clone)]
pub struct SpecInputs {
    pub(super) inlined: Box<[u32]>,
    pub(super) provisional: bool,
    pub(super) unverified: bool,
}

/// Fresh builds still need rows for recording. A cache hit already owns the
/// installed map, including the pin on any bytes mapped from a store.
#[derive(Clone)]
pub enum SpecMap {
    Fresh { rows: Vec<(u32, u64)>, used_features: u64, inputs: SpecInputs },
    Linked(PcMap),
}

impl SpecMap {
    pub fn own_ptr(&self) -> Option<*const u8> {
        match self {
            Self::Fresh { rows, inputs, .. } => (rows.capacity() != 0).then_some(rows.as_ptr().cast())
                .or_else(|| (!inputs.inlined.is_empty()).then_some(inputs.inlined.as_ptr().cast())),
            Self::Linked(map) => map.own_ptr(),
        }
    }

    pub fn bytes(&self) -> usize {
        match self {
            Self::Fresh { rows, inputs, .. } => rows.capacity() * std::mem::size_of::<(u32, u64)>() + std::mem::size_of_val(&*inputs.inlined),
            Self::Linked(map) => map.bytes(),
        }
    }
}

/// Uninstalled speculative code; boxed so slots without it only retain one pointer.
#[derive(Clone)]
pub struct SpecCode {
    pub code: Vec<u8>,
    pub map: SpecMap,
    pub relocs: Vec<relax_backend::rir::RelocAt>,
    /// Whether the disk cache records it: false for code that came from the cache.
    pub record: bool,
    /// The build's digests for a live session, or a cache hit's recorded digests.
    pub(crate) digest: Option<std::sync::Arc<crate::gate::CodeDigest>>,
    /// built here from baseline RIR
    pub(crate) baseline: bool,
    /// run-ahead O3's first code: its cache record, made as it was built and written only once a
    /// call installs it (code nobody ran gets no entry: a later launch would take it for code
    /// that ran)
    pub(crate) held: Option<std::sync::Arc<crate::cache::PendingRecord>>,
    /// code run-ahead O3 linked from the disk cache: what its link has yet to do
    pub(crate) deferred: Option<Box<LinkedAhead>>,
}

/// What a cache lookup says besides the code (cache.rs `last_*`), kept with code linked ahead of
/// any call until its first call installs it: that install then does what a call's own lookup
/// does. Done at the link, a slot nobody called took O3 code's part in the tiering (cached_tier1:
/// the O3 code that kept calls to it was built again as if it were hot).
#[derive(Clone)]
pub(crate) struct LinkedAhead {
    pub(super) callees: Vec<u32>,
    /// O3 code: the slots it inlined and the callees its build kept as calls
    pub(crate) tier1: Option<(Vec<Callee>, Vec<u32>)>,
    pub(super) o2: bool,
    pub(super) provisional: Option<u8>,
}

impl SpecCode {
    pub(super) fn fresh(code: &[u8], map: &[(u32, u64)], relocs: &[relax_backend::rir::RelocAt], used_features: u64, slot: &FnEntry) -> Box<Self> {
        let rir = slot.meta().rir.as_ref();
        let mut sc = Self::with_map(code, || SpecMap::Fresh {
            rows: map.to_vec(), used_features,
            inputs: SpecInputs {
                inlined: rir.map_or(&[][..], |r| r.inl_slots.as_slice()).into(),
                provisional: rir.is_some_and(|r| !r.pending.is_empty()),
                unverified: slot.is_unverified(Ordering::Acquire),
            },
        }, relocs);
        sc.baseline = rir.is_some_and(|r| r.baseline);
        if crate::gate::keeping() { sc.digest = rir.map(|r| crate::gate::of_func(r)); }
        sc
    }

    pub(super) fn linked(code: &[u8], map: PcMap, relocs: &[relax_backend::rir::RelocAt]) -> Box<Self> {
        Self::with_map(code, || SpecMap::Linked(map), relocs)
    }

    fn with_map(code: &[u8], map: impl FnOnce() -> SpecMap, relocs: &[relax_backend::rir::RelocAt]) -> Box<Self> {
        crate::zone_alloc::slots_with(|| {
            let map = map();
            Box::new(Self {
                code: code.to_vec(), record: matches!(map, SpecMap::Fresh { .. }), map, relocs: relocs.to_vec(),
                digest: None, baseline: false, held: None, deferred: None,
            })
        })
    }
}

/// Unit-lifetime state needed only by slots with replaced code or inlining callers.
#[derive(Default)]
pub struct SlotHistory {
    /// previous code versions (for rollback), newest last
    pub prev: Vec<(u64, u32, PcMap, u32)>,
    /// code replaced by O3 code, an invalidation or a restore (frames may still run in it): for
    /// pc lookups, with the patch group that made it (the landing check's `made`)
    pub retired: Vec<(u64, u32, PcMap, u32)>,
    // Mutable rows supersede both compact slices together, even after an edit
    // removes the last host. Replacing code alone leaves those slices intact.
    copies: Option<CopyLists>,
}

#[derive(Default)]
pub(super) struct CopyLists {
    inlined_into: Vec<u32>,
    copy_hosts: Vec<u32>,
}

impl CopyLists {
    pub(super) fn inlined_mut(&mut self) -> &mut Vec<u32> { &mut self.inlined_into }
    pub(super) fn guards_mut(&mut self) -> &mut Vec<u32> { &mut self.copy_hosts }
}

impl SlotHistory {
    pub(super) const EMPTY: Self = Self { prev: Vec::new(), retired: Vec::new(), copies: None };

    pub(super) fn promote(&mut self, index: &CopyIndex, id: u32) -> &mut CopyLists {
        self.copies.get_or_insert_with(|| CopyLists {
            inlined_into: index.inlined.get(id).to_vec(),
            copy_hosts: index.guarded.get(id).to_vec(),
        })
    }

    pub(crate) fn copy_storage(&self) -> [(*const u8, usize); 2] {
        let Some(lists) = &self.copies else { return [(std::ptr::null(), 0); 2] };
        [&lists.inlined_into, &lists.copy_hosts].map(|v| (v.as_ptr().cast(), v.capacity() * 4))
    }
}

/// Sorted, duplicate-free reverse edges. Offsets count edges, which can
/// outnumber the slots addressable by a u32.
#[derive(Default)]
struct Hosts {
    offsets: Vec<usize>,
    hosts: Vec<u32>,
}

impl Hosts {
    fn get(&self, id: u32) -> &[u32] {
        let i = id as usize;
        let Some(&end) = self.offsets.get(i + 1) else { return &[] };
        &self.hosts[self.offsets[i]..end]
    }

    fn extend(&mut self, edges: &[(u32, u32)]) {
        let Some(&(last, _)) = edges.last() else { return };
        let n = (last as usize + 1).max(self.offsets.len().saturating_sub(1));
        let mut offsets = Vec::with_capacity(n + 1);
        let mut hosts = Vec::with_capacity(self.hosts.len() + edges.len());
        let mut next = edges.iter().peekable();
        for i in 0..n {
            let c = i as u32;
            offsets.push(hosts.len());
            let mut old = self.get(c);
            while let Some(&(_, h)) = next.next_if(|e| e.0 == c) {
                let n = old.partition_point(|&v| v < h);
                hosts.extend_from_slice(&old[..n]);
                hosts.push(h);
                old = &old[n + usize::from(old.get(n) == Some(&h))..];
            }
            hosts.extend_from_slice(old);
        }
        offsets.push(hosts.len());
        *self = Self { offsets, hosts };
    }

    fn bytes(&self) -> usize {
        self.offsets.capacity() * std::mem::size_of::<usize>() + self.hosts.capacity() * 4
    }
}

#[derive(Default)]
pub(super) struct CopyIndex {
    inlined: Hosts,
    guarded: Hosts,
    ident_inlined: crate::fxhash::HashMap<Callee, (usize, usize)>,
    ident_hosts: Vec<u32>,
    retired: usize,
    /// An immutable query can precede the queued owner fold. Compute its
    /// marks once for the current log and slot bindings, without consuming it.
    pending_marks: std::sync::OnceLock<Vec<bool>>,
}

impl Unit {
    pub(crate) fn has_copies(&self, id: u32) -> bool {
        if self.has_copies.get(id as usize).is_some_and(|b| b.load(Ordering::Relaxed)) { return true; }
        if self.linked_copies.is_empty() { return false; }
        let marks = self.copy_index.pending_marks.get_or_init(|| {
            let _slots = crate::zone_alloc::slots();
            let mut marks = vec![false; self.fns.len()];
            for &(c, host) in &self.linked_copies {
                if let Some(slot) = self.resolve_callee(c).as_slot() {
                    if slot != host { marks[slot as usize] = true; }
                }
            }
            marks
        });
        marks.get(id as usize) == Some(&true)
    }

    pub(super) fn mark_copy(&mut self, id: u32) {
        if id as usize >= self.has_copies.len() {
            self.has_copies.resize_with(self.fns.len(), AtomicBool::default);
        }
        self.has_copies[id as usize].store(true, Ordering::Relaxed);
    }

    pub(crate) fn invalidate_copy_marks(&mut self) {
        self.copy_index.pending_marks.take();
    }

    pub(super) fn defer_copy(&mut self, callee: Callee, host: u32) {
        self.invalidate_copy_marks();
        self.linked_copies.push((callee, host));
    }

    /// The release to the view can follow a worker read, or even a complete
    /// fold. Raw edges resolve at fold time. Only an already folded row
    /// needs transferring from the identity index to the slot log.
    pub(crate) fn bind_ident_copies(&mut self, c: Callee, slot: u32) {
        self.invalidate_copy_marks();
        if !self.ident_lineages.has_copy(c) { return; }
        let Some((lo, hi)) = self.copy_index.ident_inlined.remove(&c) else { return };
        let _slots = crate::zone_alloc::slots();
        self.ident_lineages.set_copy(c, false);
        self.copy_index.retired += hi - lo;
        self.linked_copies.extend(self.copy_index.ident_hosts[lo..hi].iter()
            .filter(|&&host| host != slot).map(|&host| (Callee::from_slot(slot), host)));
    }

    pub(crate) fn ident_copy_inputs(&self) -> impl Iterator<Item = Callee> + '_ {
        self.copy_index.ident_inlined.keys().copied()
    }

    pub(crate) fn ident_copies_of(&self, c: Callee) -> &[u32] {
        let Some(&(lo, hi)) = self.copy_index.ident_inlined.get(&c) else { return &[] };
        &self.copy_index.ident_hosts[lo..hi]
    }

    fn fold_idents(&mut self, mut edges: Vec<(Callee, u32)>) -> Vec<(u32, u32)> {
        self.invalidate_copy_marks();
        for edge in &mut edges { edge.0 = self.resolve_callee(edge.0); }
        edges.sort_unstable();
        edges.dedup();
        let boundary = edges.partition_point(|e| e.0.as_slot().is_some());
        let index = &mut self.copy_index;
        for group in edges[boundary..].chunk_by(|a, b| a.0 == b.0) {
            let c = group[0].0;
            self.ident_lineages.set_copy(c, true);
            let hosts = &mut index.ident_hosts;
            let start = hosts.len();
            let (mut lo, hi) = index.ident_inlined.get(&c).copied().unwrap_or_default();
            index.retired += hi - lo;
            for &(_, h) in group {
                while lo < hi && hosts[lo] < h {
                    hosts.push(hosts[lo]);
                    lo += 1;
                }
                if lo < hi && hosts[lo] == h { lo += 1; }
                hosts.push(h);
            }
            hosts.extend_from_within(lo..hi);
            index.ident_inlined.insert(c, (start, hosts.len()));
        }
        // Amortize compaction over replaced rows in incremental link turns.
        if index.retired > index.ident_hosts.len() / 2 {
            let mut hosts = Vec::with_capacity(index.ident_hosts.len() - index.retired);
            for (lo, hi) in index.ident_inlined.values_mut() {
                let start = hosts.len();
                hosts.extend_from_slice(&index.ident_hosts[*lo..*hi]);
                (*lo, *hi) = (start, hosts.len());
            }
            index.ident_hosts = hosts;
            index.retired = 0;
        }
        edges.truncate(boundary);
        let slots: Vec<_> = edges.into_iter().map(|(c, h)| (c.0, h)).filter(|&(c, h)| c != h).collect();
        for group in slots.chunk_by(|a, b| a.0 == b.0) { self.mark_copy(group[0].0); }
        slots
    }

    pub(super) fn promote_copies(&mut self, id: u32) -> &mut CopyLists {
        self.fns[id as usize].meta_mut().history.get_or_insert_with(Default::default).promote(&self.copy_index, id)
    }

    pub(crate) fn take_copies(&mut self, id: u32) -> Vec<u32> {
        self.fold_linked_copies();
        if !self.has_copies(id) { return Vec::new(); }
        self.has_copies[id as usize].store(false, Ordering::Relaxed);
        crate::zone_alloc::slots_with(|| std::mem::take(self.promote_copies(id).inlined_mut()))
    }

    pub(crate) fn retain_copies(&mut self, id: u32, keep: impl FnMut(&u32) -> bool) {
        self.fold_linked_copies();
        if !self.has_copies(id) { return; }
        let _slots = crate::zone_alloc::slots();
        let hosts = self.promote_copies(id).inlined_mut();
        hosts.retain(keep);
        if hosts.is_empty() { self.has_copies[id as usize].store(false, Ordering::Relaxed); }
    }

    pub(crate) fn copy_index_bytes(&self) -> (usize, usize) {
        (self.copy_index.inlined.bytes() + self.copy_index.ident_hosts.capacity() * 4
            + self.copy_index.ident_inlined.capacity() * (std::mem::size_of::<(Callee, (usize, usize))>() + 1)
            + self.has_copies.capacity() + self.linked_copies.capacity() * 8
            + self.copy_index.pending_marks.get().map_or(0, Vec::capacity),
            self.copy_index.guarded.bytes() + self.linked_guards.capacity() * 8)
    }

    #[track_caller]
    pub fn copies_of(&self, id: u32) -> std::borrow::Cow<'_, [u32]> {
        let lists = self.fns[id as usize].history().copies.as_ref();
        let hosts = lists.map_or_else(|| self.copy_index.inlined.get(id), |l| l.inlined_into.as_slice());
        if self.linked_copies.is_empty() { return hosts.into(); }
        self.pending_hosts(id, hosts, false)
    }

    #[track_caller]
    pub fn copy_hosts_of(&self, id: u32) -> std::borrow::Cow<'_, [u32]> {
        let lists = self.fns[id as usize].history().copies.as_ref();
        let hosts = lists.map_or_else(|| self.copy_index.guarded.get(id), |l| l.copy_hosts.as_slice());
        if self.linked_guards.is_empty() && self.linked_copies.is_empty() { return hosts.into(); }
        self.pending_hosts(id, hosts, true)
    }

    #[cold]
    #[track_caller]
    fn pending_hosts(&self, id: u32, hosts: &[u32], guards: bool) -> std::borrow::Cow<'_, [u32]> {
        eprintln!("relax: reverse copies read before fold at {}", std::panic::Location::caller());
        let mut out = hosts.to_vec();
        let options = &self.prog.session.options;
        if !guards || options.live && !relax_backend::stats::opt_off(options, "-guard") && self.patchable(id) {
            out.extend(self.linked_copies.iter().filter_map(|&(c, h)| (h != id && self.resolve_callee(c).as_slot() == Some(id)).then_some(h)));
        }
        if guards { out.extend(self.linked_guards.iter().filter_map(|&(c, h)| (c == id).then_some(h))); }
        out.sort_unstable();
        out.dedup();
        std::borrow::Cow::Owned(out)
    }

    pub(crate) fn fold_linked_copies(&mut self) {
        if self.linked_copies.is_empty() && self.linked_guards.is_empty() && self.linked_kept.is_empty() { return; }
        let _slots = crate::zone_alloc::slots();
        let copies = std::mem::take(&mut self.linked_copies);
        let mut guards = std::mem::take(&mut self.linked_guards);
        let mut copies = self.fold_idents(copies);
        let options = &self.prog.session.options;
        if !copies.is_empty() && options.live && !relax_backend::stats::opt_off(options, "-guard") {
            let own = PrelinkCopyBatch::compute_own_files(self, true);
            for group in copies.chunk_by(|a, b| a.0 == b.0) {
                if self.patchable_with_files(group[0].0, &own) { guards.extend_from_slice(group); }
            }
        }
        guards.sort_unstable();
        guards.dedup();
        for (edges, guarded) in [(&mut copies, false), (&mut guards, true)] {
            // An eager row may already exist from a demand link or an earlier walk.
            edges.retain(|&(c, h)| {
                let Some(lists) = self.fns[c as usize].meta_mut().history.as_mut().and_then(|v| v.copies.as_mut()) else { return true };
                let v = if guarded { &mut lists.copy_hosts } else { &mut lists.inlined_into };
                if let Err(k) = v.binary_search(&h) { v.insert(k, h); }
                false
            });
        }
        self.copy_index.inlined.extend(&copies);
        self.copy_index.guarded.extend(&guards);
        let _kept = crate::zone_alloc::kept();
        let mut kept = std::mem::take(&mut self.linked_kept);
        kept.sort_unstable();
        kept.dedup();
        for group in kept.chunk_by(|a, b| a.0 == b.0) {
            let c = group[0].0;
            // Another cache hit consumed these users without retiering them.
            // A fresh build folds before setting O3. Verdict waiters stayed eager.
            if self.fns[c as usize].is_o3(Ordering::Relaxed) { continue; }
            let users = self.kept_users.entry(c).or_default();
            let merge = !users.is_empty();
            users.extend(group.iter().map(|&(_, host)| host));
            if merge { users.sort_unstable(); users.dedup(); }
        }
    }

    pub(crate) fn finish_link_walk(&mut self) {
        self.defer_link_edges = false;
        self.fold_linked_copies();
    }
}

impl FnEntry {
    /// The slots this body's RIR references (placement census).
    pub(crate) fn rir_refs(&self) -> &[u32] {
        &self.meta().rir_refs
    }
}

pub struct Rt {
    pub fmt_str: u64,
    pub fmt_int: u64,
    pub fmt_float: u64,
    pub fmt_print: u64,
    pub panic_site: u64,
    pub panic_bounds: u64,
    pub str_eq: u64,
    pub fmod: u64,
    pub fmodf: u64,
    /// `panic_impl(msg, msg_len, file, file_len, line, col) -> !` (core::panicking)
    pub panic_impl: u64,
    /// `thread_run(entry: fn(*mut u8), arg) -> u64`: runs `entry(arg)` under a recovery point
    /// on the calling thread; 0 = returned, 1 = panicked/faulted (report printed)
    pub thread_run: u64,
    /// `catch_panic(f: fn(*mut u8), data, caught: bool) -> u64` (core::intrinsics_rt::
    /// catch_panic): runs `f(data)` under a recovery point on this thread (nested in any outer
    /// one); `caught`: std's catch_unwind, whose panic the program handles (rt_catch_panic);
    /// 1 = it panicked or faulted (the stack reset to here), 0 = returned
    pub catch_panic: u64,
    /// `args() -> (argc, argv)`: the program's C argv (NUL-terminated strings, argv[argc] = null)
    pub args: u64,
    pub memcpy: u64,
    /// libc memmove / memset (intrinsics_mem::copy / write_bytes)
    pub memmove: u64,
    pub memset: u64,
    pub fmt_push: u64,
    pub fmt_pop: u64,
    /// `Term::Resume`'s target: the panic trampoline in front of rt_resume_unwind
    pub resume: u64,
    /// land(regs, fp, sp, pc) glue: continues in a frame's landing stub
    pub land: u64,
    /// `panicking() -> u64`: 1 while this thread unwinds a panic (std::thread::panicking)
    pub panicking: u64,
    /// `rethrow()`: the next panic on this thread continues one already reported (resume_unwind)
    pub rethrow: u64,
}

/// `Rt` as symbols (syms.rs): what lowering and glue put into RIR.
#[derive(Clone, Copy)]
pub struct RtSyms {
    /// the start of every thread's thread-local block (offset 0): `Inst::TlsAddr` of it is the block's address
    pub tls_base: relax_backend::rir::Sym,
    /// Per-thread mask for probes while executing compiler initializers.
    pub coverage_disabled: relax_backend::rir::Sym,
    pub fmt_str: relax_backend::rir::Sym,
    pub fmt_int: relax_backend::rir::Sym,
    pub fmt_float: relax_backend::rir::Sym,
    pub fmt_print: relax_backend::rir::Sym,
    pub panic_site: relax_backend::rir::Sym,
    pub panic_bounds: relax_backend::rir::Sym,
    pub str_eq: relax_backend::rir::Sym,
    pub fmod: relax_backend::rir::Sym,
    pub fmodf: relax_backend::rir::Sym,
    pub panic_impl: relax_backend::rir::Sym,
    pub thread_run: relax_backend::rir::Sym,
    pub catch_panic: relax_backend::rir::Sym,
    pub args: relax_backend::rir::Sym,
    pub memcpy: relax_backend::rir::Sym,
    pub memmove: relax_backend::rir::Sym,
    pub memset: relax_backend::rir::Sym,
    pub fmt_push: relax_backend::rir::Sym,
    pub fmt_pop: relax_backend::rir::Sym,
    pub resume: relax_backend::rir::Sym,
    pub land: relax_backend::rir::Sym,
    pub panicking: relax_backend::rir::Sym,
    pub rethrow: relax_backend::rir::Sym,
    /// the counted build's record of an indirect call (relax_ic_record)
    pub ic_record: relax_backend::rir::Sym,
}

pub struct Site {
    pub file: u32,
    pub pos: u32,
    pub msg: String,
    /// Leaked once per site: a caught payload can outlive the unit.
    pub(super) static_msg: std::sync::OnceLock<&'static str>,
    /// The site's file (interned once per path, never freed): a panic's Location needs no compiler state.
    pub(super) file_bytes_with_nul: &'static [u8],
    pub(super) line: u32,
    pub(super) col: u32,
}

impl Site {
    /// The site's file path (with its nul), line and column: what its panic's Location says
    /// (the digest gate names a site by these, not by this run's file version).
    pub(crate) fn location(&self) -> (&'static [u8], u32, u32) {
        (self.file_bytes_with_nul, self.line, self.col)
    }
}

pub(super) const THUNK_SIZE: usize = x64::THUNK_SIZE;

pub(super) const STUB_SIZE: usize = x64::STUB_SIZE;

/// The owner fns of the interned closure types (an async fn's coroutine is one), by the closure's
/// file version. It takes in the types interned since its last look, as the type interner only
/// appends. Owners stay listed once seen, also across a settle rebuild's new interner.
#[derive(Default)]
pub(crate) struct ClosureOwners {
    pub(super) by_file: HashMap<u32, std::collections::HashSet<DefId>>,
    pub(super) seen: usize,
}

impl ClosureOwners {
    /// The owners of the closure types of `files` that exist now.
    pub(super) fn of_files(&mut self, tcx: &Tcx, prog: &Program, files: &[u32]) -> Vec<DefId> {
        let end = tcx.tys.len();
        for i in self.seen..end {
            let TyKind::Closure(file, _, a) = tcx.tys.kind(TyId(i as u32)) else { continue };
            let TyKind::FnDef(d, ..) = tcx.tys.kind(a.parent_args) else { continue };
            // A warm start that collected the edited crate again keeps the image's types, ids and
            // all (Tcx::retain_collected_prefix): a closure of the old text of a crate that now has
            // fewer definitions names an owner past this program's. No code of this program has
            // that type (one whose owner is in range at most adds an owner the caller's file check
            // drops).
            // (a body-local closure's owner is its skeleton owner: no body is opened to find it)
            let mut d = d.skeleton();
            if d.0 as usize >= prog.defs.len() { continue; }
            while prog.def(d).kind == DefKind::Closure { d = prog.def(d).parent; }
            self.by_file.entry(*file).or_default().insert(d);
        }
        self.seen = end;
        files.iter().flat_map(|f| self.by_file.get(f).into_iter().flatten().copied()).collect()
    }

    /// The unit's type interner was replaced (settle rebuild): its types are looked at from the first.
    pub(crate) fn interner_replaced(&mut self) {
        self.seen = 0;
    }
}

/// Reverse slot identities, maintained at slot creation (including lazy/background slots).
/// Keys never change when their installed code changes; old closure versions stay indexed.
#[derive(Default)]
pub(crate) struct ReloadSlots {
    pub(super) defs: HashMap<DefId, Vec<u32>>,
    pub(super) parents: HashMap<u32, Vec<u32>>,
    pub(super) files: HashMap<u32, Vec<u32>>,
}

impl ReloadSlots {
    pub(super) fn insert(&mut self, key: &FnKey, id: u32) {
        match key {
            FnKey::Inst(d, _) => self.defs.entry(*d).or_default().push(id),
            FnKey::Closure(file, _, parent) => {
                self.parents.entry(*parent).or_default().push(id);
                self.files.entry(*file).or_default().push(id);
            }
            _ => {}
        }
    }
}

pub(crate) const OFF_OWNER_STATICS_MSG: &str =
    "relax: off-owner reader accessed Unit::statics (owner-only map)";

pub(crate) fn is_off_owner_statics_panic(p: &(dyn std::any::Any + Send)) -> bool {
    p.downcast_ref::<&str>().is_some_and(|s| *s == OFF_OWNER_STATICS_MSG)
        || p.downcast_ref::<String>().is_some_and(|s| s == OFF_OWNER_STATICS_MSG)
}

/// Owner-only storage for `Unit::statics`. Enforces under `debug_assertions` that no off-owner
/// front reader or lowering-ahead worker touches `Unit::statics` concurrently with owner
/// mutation (single-threaded tests, `makepad check`, and `makepad serve` hold no front read).
#[derive(Default)]
pub struct OwnerStatics(pub(super) crate::fxhash::HashMap<DefId, u64>);

impl OwnerStatics {
    #[inline]
    pub(super) fn check_access() {
        if cfg!(debug_assertions)
            && !owner::is_owner()
            && (front_reads_held() > 0 || LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false))
        {
            eprintln!("{OFF_OWNER_STATICS_MSG}\n{}", std::backtrace::Backtrace::force_capture());
            panic!("{OFF_OWNER_STATICS_MSG}");
        }
    }
}

impl std::ops::Deref for OwnerStatics {
    type Target = crate::fxhash::HashMap<DefId, u64>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        Self::check_access();
        &self.0
    }
}

impl std::ops::DerefMut for OwnerStatics {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        Self::check_access();
        &mut self.0
    }
}

#[derive(Default)]
pub struct Stats {
    pub inline_rules: [u32; relax_codegen::opt::RULE_NAMES.len()],
    pub compiled: u32,
    pub opt_ns: u64,
    pub rir_insts: u64,
    pub typeck_ns: u64,
    pub lower_ns: u64,
    pub codegen_ns: u64,
    pub code_bytes: u64,
    /// wall time spent inside outermost compile_slot calls (on the owner thread), and when the last one
    /// ended (ns since the unit's first compile request epoch, see COMPILE_EPOCH)
    pub compile_wall_ns: u64,
    pub last_compile_end_ns: u64,
    /// per 100 ms of wall time: (compiles ended, compile wall ns) -- the startup timeline
    pub timeline: Vec<(u32, u64)>,
    /// O3 (queued: TIER_QUEUED): functions installed, dropped (failed or outdated); cpu
    /// time the O3 thread spent on and off the unit (optimise + codegen)
    pub tier1_installed: u32,
    /// O3 rebuilds after a never-run callee ran
    pub tier1_retier: u32,
    pub tier1_dropped: u32,
    /// O3 code installed from the disk cache
    pub tier1_cached: u32,
    /// O3 drops by reason
    pub tier1_drop_why: std::collections::BTreeMap<&'static str, u32>,
    pub tier1_locked_ns: u64,
    pub tier1_free_ns: u64,
    /// O3 machine code bytes installed
    pub tier1_code_bytes: u64,
    /// constant initializers evaluated to data / compiled and run; cpu of the evaluations
    pub ctfe_data: u32,
    pub ctfe_code: u32,
    pub ctfe_ns: u64,
}

/// The code address tables (JIT_THREADS.md §2.10): which slot's code holds a pc and how its
/// frames unwind. A leaf lock: installs write it for a few instructions, panics, unwinding,
/// faults and the sampler read it on their own thread.
/// What a code body is (makepad inspect names it in every frame, probe and `versions` answer):
/// the optimisation tier it was made at and where it came from. Packed into the code tables
/// beside the body's index entry (two bytes per body).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct CodeKind {
    pub tier: u8,
    pub origin: u8,
}

impl CodeKind {
    pub const fn new(tier: u8, origin: u8) -> CodeKind {
        CodeKind { tier, origin }
    }
    pub fn tier_name(&self) -> &'static str {
        tier::NAMES.get(self.tier as usize).copied().unwrap_or("?")
    }
    pub fn origin_name(&self) -> &'static str {
        origin::NAMES.get(self.origin as usize).copied().unwrap_or("?")
    }
    pub(super) fn pack(self) -> u16 {
        self.tier as u16 | (self.origin as u16) << 8
    }
    pub(super) fn unpack(v: u16) -> CodeKind {
        CodeKind { tier: v as u8, origin: (v >> 8) as u8 }
    }
}

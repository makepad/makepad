use super::{DefId, Tcx};
use crate::CachePadded;
use crate::next_solver::{AliasTerm, ClauseKind, ClausePolarity, ParamEnv, PredicateKind};
use crate::consts::GenericArg;
use crate::types::{TypeFlags, Types, TyKind};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering::{Acquire, Relaxed, Release}};
use relax_session::sync::Mutex;

/// Tcx-local predicate identity. rustc_middle/src/ty/mod.rs:987 stores interned clauses.
/// Identity hashing follows rustc_data_structures/src/intern.rs:95, using an arena id.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ParamEnvId(u32);

impl ParamEnvId {
    pub const EMPTY: Self = Self(0);
    #[inline(always)]
    pub(crate) fn from_raw(raw: u32) -> Self { Self(raw) }
    #[inline(always)]
    pub(crate) fn raw(self) -> u32 { self.0 }
    #[inline(always)]
    pub fn is_scratch(self) -> bool { crate::types::scratch::is_scratch_raw(self.0) }
}

impl ParamEnvId {
    pub(crate) const ENV_GROUND_SAFE: u8 = 1;
    pub(crate) const ENV_HAS_REGION_CLAUSES: u8 = 2;
    pub(crate) const ENV_HAS_NEG: u8 = 4;
    pub(crate) const ENV_HAS_PROJECTIONS: u8 = 8;

    #[inline]
    pub(crate) fn bloom_bit(def: DefId) -> u64 {
        let mut h = crate::fxhash::FxHasher::default();
        def.hash(&mut h);
        1 << (h.finish() & 63)
    }
}

/// The outer projection itself is an alias. Only aliases in its inputs can
/// normalize a parameter-dependent projection into one with a ground head.
fn projection_input_flags(tys: &Types, alias: &AliasTerm) -> u32 {
    match alias {
        AliasTerm::Ty(t) => match tys.kind(*t) {
            TyKind::Alias(_, a) => tys.list(a.args).iter().fold(0, |f, &t| f | tys.flags(t).bits()),
            _ => 0,
        },
        AliasTerm::Const { args, .. } => tys.list(*args).iter().map(|arg| match *arg {
            GenericArg::Type(t) => tys.flags(t).bits(),
            GenericArg::Const(c) => tys.const_flags(c).0,
            GenericArg::Lifetime(r) => tys.region_flags(r),
        }).fold(0, |a, b| a | b),
    }
}

fn compute_env_meta(tys: &Types, env: &ParamEnv) -> (u32, u8, u64) {
    let mut flags = 0;
    let mut meta = ParamEnvId::ENV_GROUND_SAFE;
    let mut bloom = 0;
    let disqual = TypeFlags::HAS_TY_OPAQUE | TypeFlags::HAS_NON_REGION_INFER
        | TypeFlags::HAS_RE_ERASED | TypeFlags::HAS_ERROR | TypeFlags::HAS_PLACEHOLDER;
    for p in &*env.clauses {
        let f = p.flags(tys);
        flags |= f;
        let safe = match &p.kind {
            PredicateKind::Clause(ClauseKind::Trait(t)) => {
                bloom |= ParamEnvId::bloom_bit(t.trait_ref.def_id);
                if t.polarity == ClausePolarity::Negative { meta |= ParamEnvId::ENV_HAS_NEG; }
                t.polarity == ClausePolarity::Positive
                    && matches!(tys.list(t.trait_ref.args).first(), Some(GenericArg::Type(s)) if matches!(tys.kind(*s), TyKind::Param(_)))
                    && f & TypeFlags::HAS_ALIAS.bits() == 0
            }
            PredicateKind::Clause(ClauseKind::Projection(p)) => {
                meta |= ParamEnvId::ENV_HAS_PROJECTIONS;
                let bare_self = match &p.projection_term {
                    AliasTerm::Ty(t) => matches!(
                        tys.kind(*t),
                        TyKind::Alias(_, a)
                            if matches!(a.kind, crate::types::AliasTyKind::Projection { .. })
                                && tys.list(a.args).first().is_some_and(|s| matches!(tys.kind(*s), TyKind::Param(_)))
                    ),
                    AliasTerm::Const { tag, args, .. } => matches!(tag, crate::consts::AliasConstTag::Projection)
                        && matches!(tys.list(*args).first(), Some(GenericArg::Type(s)) if matches!(tys.kind(*s), TyKind::Param(_))),
                };
                bare_self && projection_input_flags(tys, &p.projection_term) & TypeFlags::HAS_ALIAS.bits() == 0
            }
            PredicateKind::Clause(ClauseKind::RegionOutlives(..) | ClauseKind::TypeOutlives(..)) => {
                meta |= ParamEnvId::ENV_HAS_REGION_CLAUSES;
                true
            }
            _ => false,
        };
        if !safe || !p.bound_vars.is_empty() || f & disqual.bits() != 0 {
            meta &= !ParamEnvId::ENV_GROUND_SAFE;
        }
    }
    (flags, meta, bloom)
}

/// rustc_type_ir/src/infer_ctxt.rs:107: Analysis carries an interned owner list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DefiningOpaquesId(u32);

#[derive(PartialEq, Eq, Hash)]
enum Data {
    Predicates(ParamEnv),
    Owners(Vec<DefId>),
}

struct Entry {
    data: Data,
    hash: u64,
    next: u32,
    flags: u32,
    meta_flags: u8,
    trait_bloom: u64,
    canonical: std::sync::OnceLock<crate::next_solver::canonical::CanonicalParamEnvCacheEntry>,
}

const CHUNK: usize = 256;
const MAX_CHUNKS: usize = 4096;
const BUCKETS: usize = 4096;
const LOCKS: usize = 32;

/// Append-only storage, with the same publication and shard-lock scheme as Types.
/// rustc_middle/src/ty/context.rs:258 interns clauses before they enter query keys.
pub(super) struct Envs {
    chunks: Box<[AtomicPtr<Entry>]>,
    len: AtomicU32,
    grow: Mutex<()>,
    buckets: Box<[AtomicU32]>,
    locks: Box<[CachePadded<Mutex<()>>]>,
}

// Entries never move; published data and flags are immutable. The canonical cell
// synchronizes its own initialization. All entries are freed only with their Tcx.
unsafe impl Send for Envs {}
unsafe impl Sync for Envs {}

impl Envs {
    pub(super) fn new() -> Self {
        let mut chunks = Vec::new();
        let mut buckets = Vec::new();
        let mut locks = Vec::new();
        for _ in 0..MAX_CHUNKS { chunks.push(AtomicPtr::new(std::ptr::null_mut())); }
        for _ in 0..BUCKETS { buckets.push(AtomicU32::new(0)); }
        for _ in 0..LOCKS { locks.push(CachePadded::new(Mutex::new(()))); }
        let envs = Self { chunks: chunks.into_boxed_slice(), len: AtomicU32::new(0), grow: Mutex::new(()), buckets: buckets.into_boxed_slice(), locks: locks.into_boxed_slice() };
        assert_eq!(envs.intern_with_flags(Data::Predicates(ParamEnv::default()), 0, ParamEnvId::ENV_GROUND_SAFE, 0), 0);
        envs
    }

    #[inline]
    fn entry(&self, id: u32) -> &Entry {
        let i = id as usize;
        assert!(i < self.len.load(Acquire) as usize);
        let chunk = self.chunks[i / CHUNK].load(Relaxed);
        // The length/bucket publication follows initialization; chunks never move.
        unsafe { &*chunk.add(i % CHUNK) }
    }

    fn find(&self, mut head: u32, hash: u64, data: &Data) -> Option<u32> {
        while head != 0 {
            let entry = self.entry(head - 1);
            if entry.hash == hash && entry.data == *data { return Some(head - 1); }
            head = entry.next;
        }
        None
    }

    fn intern_with_flags(&self, data: Data, flags: u32, meta_flags: u8, trait_bloom: u64) -> u32 {
        let mut hasher = crate::fxhash::FxHasher::default();
        data.hash(&mut hasher);
        let hash = hasher.finish();
        let bucket = (hash >> 52) as usize;
        if let Some(id) = self.find(self.buckets[bucket].load(Acquire), hash, &data) { return id; }
        let _lock = self.locks[bucket % LOCKS].lock().unwrap_or_else(|e| e.into_inner());
        let head = self.buckets[bucket].load(Acquire);
        if let Some(id) = self.find(head, hash, &data) { return id; }
        let _grow = self.grow.lock().unwrap_or_else(|e| e.into_inner());
        let i = self.len.load(Relaxed) as usize;
        assert!(i / CHUNK < MAX_CHUNKS, "relax: environment interner full");
        let mut chunk = self.chunks[i / CHUNK].load(Relaxed);
        if chunk.is_null() {
            let layout = std::alloc::Layout::array::<Entry>(CHUNK).unwrap();
            chunk = unsafe { std::alloc::alloc(layout) as *mut Entry };
            if chunk.is_null() { std::alloc::handle_alloc_error(layout); }
            self.chunks[i / CHUNK].store(chunk, Release);
        }
        unsafe { chunk.add(i % CHUNK).write(Entry { data, hash, next: head, flags, meta_flags, trait_bloom, canonical: Default::default() }); }
        self.len.store(i as u32 + 1, Release);
        self.buckets[bucket].store(i as u32 + 1, Release);
        i as u32
    }
}

impl Envs {
    /// Memory report: (entries, bytes) of the arena chunks and the entries' arrays.
    pub(super) fn mem_stats(&self) -> (usize, usize) {
        let n = self.len.load(Acquire) as usize;
        let mut b = ((n + CHUNK - 1) / CHUNK) * CHUNK * std::mem::size_of::<Entry>();
        for i in 0..n {
            b += match &self.entry(i as u32).data {
                Data::Predicates(e) => e.clauses.len() * std::mem::size_of::<crate::next_solver::Predicate>(),
                Data::Owners(o) => o.capacity() * 4,
            };
        }
        (n, b)
    }
}

impl Drop for Envs {
    fn drop(&mut self) {
        let len = *self.len.get_mut() as usize;
        for (ci, chunk) in self.chunks.iter_mut().enumerate() {
            let ptr = *chunk.get_mut();
            if ptr.is_null() { continue; }
            let live = len.saturating_sub(ci * CHUNK).min(CHUNK);
            unsafe {
                for i in 0..live { std::ptr::drop_in_place(ptr.add(i)); }
                std::alloc::dealloc(ptr as *mut u8, std::alloc::Layout::array::<Entry>(CHUNK).unwrap());
            }
        }
    }
}

impl Tcx {
    /// rustc_middle/src/ty/context.rs mk_clauses: a typing environment's clause list is
    /// interned before it enters query keys (TypingEnv); the empty list is EMPTY.
    pub fn intern_param_env(&self, env: ParamEnv) -> ParamEnvId {
        crate::solver_work::count(crate::solver_work::ENV_INTERNS);
        if env.clauses.is_empty() { return ParamEnvId::EMPTY; }
        let (flags, meta, bloom) = compute_env_meta(&self.tys, &env);
        // A clause naming a scratch list (bound variables, alias or trait arguments) belongs to
        // the frame too, whatever its type flags say.
        let names_scratch = env.clauses.iter().any(|c| c.has_scratch());
        if (names_scratch || flags & crate::types::TypeFlags::HAS_ANY_INFER.bits() != 0) && self.tys.scratch_active() {
            return crate::types::scratch::intern_env(self.tys.instance_id(), env, flags, meta, bloom);
        }
        debug_assert!(!names_scratch, "relax: scratch id in a permanent parameter environment");
        ParamEnvId(self.envs.intern_with_flags(Data::Predicates(env), flags, meta, bloom))
    }

    #[inline]
    pub fn param_env_by_id(&self, id: ParamEnvId) -> &ParamEnv {
        if id.is_scratch() {
            // SAFETY: scratch env chunks never move while the owning scope is alive.
            return unsafe { &(*crate::types::scratch::env_ptr(self.tys.instance_id(), id)).data };
        }
        match &self.envs.entry(id.0).data {
            Data::Predicates(env) => env,
            Data::Owners(_) => unreachable!(),
        }
    }

    pub(crate) fn param_env_flags(&self, id: ParamEnvId) -> u32 {
        if id.is_scratch() {
            return unsafe { (*crate::types::scratch::env_ptr(self.tys.instance_id(), id)).flags };
        }
        self.envs.entry(id.0).flags
    }

    #[inline]
    pub(crate) fn param_env_meta(&self, id: ParamEnvId) -> (u8, u64) {
        if id.is_scratch() {
            let e = unsafe { &*crate::types::scratch::env_ptr(self.tys.instance_id(), id) };
            (e.meta_flags, e.trait_bloom)
        } else {
            let e = self.envs.entry(id.0);
            (e.meta_flags, e.trait_bloom)
        }
    }

    /// One canonicalization cell per interned key; no second map or global lock.
    pub(crate) fn canonical_param_env(&self, id: ParamEnvId) -> &std::sync::OnceLock<crate::next_solver::canonical::CanonicalParamEnvCacheEntry> {
        if id.is_scratch() {
            return unsafe { &(*crate::types::scratch::env_ptr(self.tys.instance_id(), id)).canonical };
        }
        &self.envs.entry(id.0).canonical
    }

    pub fn intern_defining_opaques(&self, owners: Vec<DefId>) -> DefiningOpaquesId {
        if owners.is_empty() { return DefiningOpaquesId::default(); }
        DefiningOpaquesId(self.envs.intern_with_flags(Data::Owners(owners), 0, 0, 0))
    }

    pub fn defining_opaques(&self, id: DefiningOpaquesId) -> &[DefId] {
        if id.0 == 0 { return &[]; }
        match &self.envs.entry(id.0).data {
            Data::Owners(owners) => owners,
            Data::Predicates(_) => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infer::InferCtxt;
    use crate::mir::build::pattern::tests::{named, program};
    use crate::next_solver::{canonical::canonicalize_goal, collect::trait_predicate, Goal, Predicate, ProjectionClause, Term};
    use crate::tcx::TypingMode;
    use crate::types::AliasTyKind;

    #[test]
    fn envs_and_solver_cache_shards_are_cache_padded() {
        let envs = Envs::new();
        let solver = crate::next_solver::search_graph::SolverCache::default();
        let line = std::mem::align_of::<CachePadded<u8>>();
        assert_eq!(std::mem::align_of_val(&envs.locks[0]), line, "environment lock alignment");
        assert_eq!(solver.global_shard_alignment(), line, "global solver cache shard alignment");
    }

    #[test]
    fn param_env_ground_safe_rejects_global_and_aliased_clauses() {
        let (p, t) = program("trait Iter { type Item; } trait Mark {} trait Gate<T> {}");
        let mark = named(&p, "Mark");
        let iter = named(&p, "Iter");
        let param = t.tys.intern(TyKind::Param(0));
        let proj = |ty| t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p, "Item") }, &[GenericArg::Type(ty)]);
        let bound = |ty| trait_predicate(&t.tys, mark, &[GenericArg::Type(ty)]);
        let projection = |ty| Predicate::dummy(PredicateKind::Clause(ClauseKind::Projection(ProjectionClause {
            projection_term: AliasTerm::Ty(proj(ty)), term: Term::Ty(t.tys.u8_),
        })));
        let env = |clauses: Vec<_>| t.intern_param_env(ParamEnv { clauses: clauses.into() });
        let generic = env(vec![bound(param), projection(param)]);
        let (meta, bloom) = t.param_env_meta(generic);
        assert_eq!(meta, ParamEnvId::ENV_GROUND_SAFE | ParamEnvId::ENV_HAS_PROJECTIONS);
        assert_eq!(bloom, ParamEnvId::bloom_bit(mark));
        assert_eq!(bloom & ParamEnvId::bloom_bit(iter), 0);
        let gate = trait_predicate(&t.tys, named(&p, "Gate"), &[GenericArg::Type(t.tys.unit), GenericArg::Type(param)]);
        let tuple = t.tys.intern(TyKind::Tuple(t.tys.mk_list(&[param])));
        let unsafe_envs = [env(vec![bound(t.tys.u8_)]), env(vec![bound(proj(param))]), env(vec![projection(proj(param))]),
            env(vec![gate]), env(vec![bound(tuple)])];
        let cx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
        let canonical = |param_env, mode| canonicalize_goal(&cx, &Goal { param_env, predicate: bound(t.tys.u8_) }, &[], mode).1;
        let erased = TypingMode::ErasedNotCoherence;
        assert_eq!(canonical(generic, erased), canonical(ParamEnvId::EMPTY, erased));
        assert_ne!(canonical(generic, TypingMode::PostAnalysis), canonical(ParamEnvId::EMPTY, TypingMode::PostAnalysis));
        for id in unsafe_envs {
            assert_eq!(t.param_env_meta(id).0 & ParamEnvId::ENV_GROUND_SAFE, 0);
            assert_ne!(canonical(id, erased), canonical(ParamEnvId::EMPTY, erased));
        }
    }
}

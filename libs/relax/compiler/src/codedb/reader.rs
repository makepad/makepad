//! Queries run on workers. A generation owns one publication cell per crate.
//! Successful loads can race, and no caller holds a cell while fetching or
//! verifying bytes. A failed query never publishes a negative result.
#![forbid(unsafe_code)]

use super::{terms::logical_crate, CodeDbRoot, CrateMeta, Definition, DefPath, Dependent, Error, FileInstance, Function,
    GenericProvenance, ImplHeader, ImplKey, MacroReplay, Module, OwnerIndex, RootId, SegmentStore, Slot};
use crate::cache::pool_symbols::DefBytes;
use makepad_core_util::sha256::sha256;
use relax_base::fxhash::HashMap;
use relax_pool_wire::{recipe::AppSeal, Digest32, SourceFence};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock, atomic::{AtomicU64, Ordering::Relaxed}};

/// Counts actual work, including racing loads. Byte counts include rejected
/// buffers. Only a successful decode counts as a deserialization.
#[derive(Default)]
pub struct CodeDbObs {
    jit: bool,
    root_bytes_read: AtomicU64,
    segments_read: AtomicU64,
    segment_cache_hits: AtomicU64,
    segment_bytes_read: AtomicU64,
    queries_served: AtomicU64,
    verification_failures: AtomicU64,
    impl_segments_fetched: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CodeDbStats {
    pub root_bytes_read: u64,
    pub segments_read: u64,
    pub segment_cache_hits: u64,
    pub segment_bytes_read: u64,
    pub queries_served: u64,
    pub verification_failures: u64,
    pub impl_segments_fetched: u64,
}

impl CodeDbObs {
    pub(super) fn for_jit() -> Self { Self { jit: true, ..Self::default() } }

    pub fn snapshot(&self) -> CodeDbStats {
        CodeDbStats {
            root_bytes_read: self.root_bytes_read.load(Relaxed),
            segments_read: self.segments_read.load(Relaxed),
            segment_cache_hits: self.segment_cache_hits.load(Relaxed),
            segment_bytes_read: self.segment_bytes_read.load(Relaxed),
            queries_served: self.queries_served.load(Relaxed),
            verification_failures: self.verification_failures.load(Relaxed),
            impl_segments_fetched: self.impl_segments_fetched.load(Relaxed),
        }
    }

    fn checked<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        if result.is_err() { self.verification_failures.fetch_add(1, Relaxed); }
        result
    }
}

pub struct CodeDbReader {
    store: Arc<dyn SegmentStore>,
    root: CodeDbRoot,
    id: RootId,
    crates: BTreeMap<Digest32, u32>,
    cache: Vec<OnceLock<Arc<CrateMeta>>>,
    /// Each opened crate's definitions by path.
    by_path: Vec<OnceLock<HashMap<DefPath, u32>>>,
    /// Each asked view's visible crates, from the root's dependency lists.
    views: Vec<OnceLock<Box<[bool]>>>,
    obs: Arc<CodeDbObs>,
}

impl CodeDbReader {
    /// Share the run's counters with the opener so a rejected root is visible.
    pub fn open_generation(
        store: Arc<dyn SegmentStore>, seal: &AppSeal, fence: SourceFence, obs: Arc<CodeDbObs>,
    ) -> Result<Self, Error> {
        crate::owner::forbid_in_publish("front", u32::MAX);
        let bytes = obs.checked(store.read_root())?;
        if obs.jit {
            let run = crate::jit::jit_obs();
            run.inc_dir_reads(1);
            run.inc_codedb_phys_bytes(bytes.len() as u64);
            run.inc_codedb_logical_bytes(bytes.len() as u64);
        }
        obs.root_bytes_read.fetch_add(bytes.len() as u64, Relaxed);
        let root = obs.checked(CodeDbRoot::decode(&bytes, seal, fence))?;
        let id = RootId { generation: root.generation, digest: Digest32(sha256(&bytes)) };
        let mut crates = BTreeMap::new();
        for (i, c) in root.recipe.crates.iter().enumerate() {
            crates.insert(c.id.logical, obs.checked(u32::try_from(i).map_err(|_| Error::Overflow))?);
        }
        let cells = root.directory.len();
        let cache = (0..cells).map(|_| OnceLock::new()).collect();
        let by_path = (0..cells).map(|_| OnceLock::new()).collect();
        let views = (0..cells).map(|_| OnceLock::new()).collect();
        Ok(Self { store, root, id, crates, cache, by_path, views, obs })
    }

    pub fn root(&self) -> &CodeDbRoot { &self.root }
    pub fn id(&self) -> RootId { self.id }
    pub fn stats(&self) -> CodeDbStats { self.obs.snapshot() }

    fn query<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        let value = self.obs.checked(result)?;
        if self.obs.jit { crate::jit::jit_obs().inc_queries_materialized(1); }
        self.obs.queries_served.fetch_add(1, Relaxed);
        Ok(value)
    }

    fn load(&self, ordinal: u32, for_impls: bool) -> Result<Arc<CrateMeta>, Error> {
        let i = ordinal as usize;
        let cell = self.cache.get(i).ok_or(Error::Corrupt("crate ordinal"))?;
        if let Some(meta) = cell.get() {
            self.obs.segment_cache_hits.fetch_add(1, Relaxed);
            return Ok(meta.clone());
        }
        crate::owner::forbid_in_publish("front", u32::MAX);
        if self.obs.jit { crate::jit::jit_obs().inc_crates_visited(1); }
        let bytes = self.store.read_segment(self.root.directory[i])?;
        if self.obs.jit {
            let run = crate::jit::jit_obs();
            run.inc_frame_reads(1);
            run.inc_codedb_phys_bytes(bytes.len() as u64);
        }
        self.obs.segment_bytes_read.fetch_add(bytes.len() as u64, Relaxed);
        if for_impls { self.obs.impl_segments_fetched.fetch_add(1, Relaxed); }
        let meta = relax_base::zone_alloc::compiler_with(|| self.root.load_crate(ordinal, |_| Ok(bytes.as_slice())))?;
        if self.obs.jit {
            let run = crate::jit::jit_obs();
            run.inc_crates_deserialized(1);
            let mut logical = bytes.len();
            // The decoder has already authenticated and expanded the frame.
            if bytes[super::codec::HEADER] == 1 {
                let block = &bytes[super::codec::HEADER + 1..bytes.len() - Digest32::LEN];
                let len = relax_base::lz4::framed_len(block, isize::MAX as usize).ok_or(Error::Corrupt("LZ4 length"))?;
                run.inc_decompressed_bytes(len as u64);
                logical = logical - block.len() + len;
            }
            run.inc_codedb_logical_bytes(logical as u64);
        }
        self.obs.segments_read.fetch_add(1, Relaxed);
        let built = relax_base::zone_alloc::compiler_with(|| Arc::new(meta));
        Ok(cell.get_or_init(|| built).clone())
    }

    pub fn crate_meta(&self, ordinal: u32) -> Result<Arc<CrateMeta>, Error> {
        self.query(self.load(ordinal, false))
    }

    fn lookup<T>(
        &self, owners: &OwnerIndex, id: u32, select: impl FnOnce(&CrateMeta) -> Option<T>,
    ) -> Result<Option<T>, Error> {
        let Some(ordinal) = owners.owner(id) else { return Ok(None) };
        let meta = self.load(ordinal, false)?;
        select(&meta).map(Some).ok_or(Error::Corrupt("owner index"))
    }

    pub fn definition(&self, id: u32) -> Result<Option<Definition>, Error> {
        self.query(self.lookup(&self.root.definitions, id, |meta| meta.definitions.get(&id).cloned()))
    }

    pub fn module(&self, id: u32) -> Result<Option<Module>, Error> {
        self.query(self.lookup(&self.root.modules, id, |meta| meta.modules.get(&id).cloned()))
    }

    pub fn slot(&self, id: u32) -> Result<Option<Slot>, Error> {
        self.query(self.lookup(&self.root.slots, id, |meta| meta.slots.get(&id).cloned()))
    }

    pub fn file(&self, instance: u32) -> Result<Option<FileInstance>, Error> {
        self.query(self.lookup(&self.root.files, instance, |meta| meta.files.get(&instance).cloned()))
    }

    pub fn impl_candidates(&self, key: &ImplKey) -> Result<Vec<(u32, ImplHeader)>, Error> {
        self.visible_candidates(key, |_| true)
    }

    pub fn visible_candidates(&self, key: &ImplKey, visible: impl FnMut(u32) -> bool)
        -> Result<Vec<(u32, ImplHeader)>, Error>
    {
        self.query(self.root.collect_candidates(key, visible, |ordinal| self.load(ordinal, true)))
    }

    /// The pool symbol carries the logical crate even for a slotless instance.
    pub fn provenance(&self, function: &Function) -> Result<Option<GenericProvenance>, Error> {
        self.query(function.logical_crate().and_then(|logical| {
            let Some(&ordinal) = self.crates.get(&logical) else { return Ok(None) };
            Ok(self.load(ordinal, false)?.provenance.get(function).cloned())
        }))
    }

    /// Reverse uses are stored with the changed definition, including inline
    /// and summary-only dependencies from otherwise unopened crates.
    pub fn dependents(&self, id: u32) -> Result<Option<BTreeSet<Dependent>>, Error> {
        self.query(self.lookup(&self.root.definitions, id, |meta| {
            let def = meta.definitions.get(&id)?;
            Some(meta.dependents.get(&def.path).cloned().unwrap_or_default())
        }))
    }

    /// Bind a path as segment `ordinal` writes it. That segment numbers every
    /// foreign definition it names, so no other crate is opened.
    pub fn resolve_from(&self, ordinal: u32, path: &DefPath) -> Result<u32, Error> {
        let meta = self.load(ordinal, false)?;
        if let Some(&id) = meta.references.get(path) { return Ok(id); }
        let ids = self.by_path[ordinal as usize].get_or_init(|| relax_base::zone_alloc::compiler_with(|| {
            meta.definitions.iter().map(|(&id, row)| (row.path.clone(), id)).collect()
        }));
        ids.get(path).copied().ok_or(Error::Corrupt("unbound definition"))
    }

    /// Bind a path without a referring segment. This opens the crate it names.
    pub fn resolve(&self, path: &DefBytes) -> Result<u32, Error> {
        let logical = logical_crate(path).ok_or(Error::Corrupt("definition path"))?;
        let ordinal = *self.crates.get(&logical).ok_or(Error::Corrupt("unknown crate"))?;
        self.resolve_from(ordinal, &Arc::new(super::PathData::from_pool(path.clone())?))
    }

    /// The root answers for every definition with impls. Others read their crate.
    pub fn path_of(&self, id: u32) -> Result<Option<DefPath>, Error> {
        if let Some(path) = self.root.impl_subjects.get(&id) { return Ok(Some(path.clone())); }
        self.lookup(&self.root.definitions, id, |meta| meta.definitions.get(&id).map(|d| d.path.clone()))
    }

    /// Whether `view` names `krate` through its dependencies or the sysroot, as
    /// the Program decides it. None for a crate outside this generation.
    pub fn sees(&self, view: u32, krate: u32) -> Option<bool> {
        let crates = &self.root.recipe.crates;
        let seen = self.views.get(view as usize)?.get_or_init(|| relax_base::zone_alloc::compiler_with(|| {
            let mut seen = vec![false; crates.len()];
            let mut todo = vec![view as usize];
            todo.extend((0..crates.len()).filter(|&i| matches!(crates[i].name.as_str(), "core" | "alloc" | "std")));
            while let Some(i) = todo.pop() {
                if std::mem::replace(&mut seen[i], true) { continue; }
                todo.extend(crates[i].image_deps.iter().map(|&d| d as usize));
            }
            seen.into()
        }));
        seen.get(krate as usize).copied()
    }

    pub fn expansion(&self, id: u32) -> Result<Option<MacroReplay>, Error> {
        self.query(self.lookup(&self.root.definitions, id, |meta| {
            let def = meta.definitions.get(&id)?;
            Some(meta.expansions.get(&def.path).cloned())
        }).map(Option::flatten))
    }
}

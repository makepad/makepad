//! A generation is selected by one atomic root write. Segment addresses hash
//! the entire framed object. Their internal checksum also permits independent
//! verification before a generation has been selected.

use super::{codec, AppRecipe, CrateIdentity, Definition, DefPath, Dependent, Error, FileInstance, Function,
    GenericHeader, GenericProvenance, ImplHeader, ImplKey, MacroReplay, Module, Polarity, PreCrate, Receiver, RecordedEnv, Slot};
use relax_base::fxhash::HashSet;
use makepad_core_util::sha256::sha256;
use relax_pool_wire::{recipe::AppSeal, Digest32, SourceFence};
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const CRATE_MAGIC: &[u8; 8] = b"MKPCDBCM";
// Root schema v5 records the path components a build-script input must
// traverse without following links. Older recipes lack that observation.
// Root v7 selects segments of version 4 only, so that no root of an older
// writer boots over segments this reader refuses.
pub(super) const ROOT_MAGIC: &[u8; 8] = b"MKPCDBR7";

record! {
    CrateMeta {
        id: CrateIdentity,
        files: BTreeMap<u32, FileInstance>,
        modules: BTreeMap<u32, Module>,
        definitions: BTreeMap<u32, Definition>,
        slots: BTreeMap<u32, Slot>,
        /// Global solver ordinals, independent of definition and crate order.
        impls: BTreeMap<u64, ImplHeader>,
        provenance: BTreeMap<Function, GenericProvenance>,
        dependents: BTreeMap<DefPath, BTreeSet<Dependent>>,
        expansions: BTreeMap<DefPath, MacroReplay>,
        /// Recollected expansion output, including scopes with opaque producers.
        replay: BTreeMap<u32, Digest32>,
        /// What the crate's root attributes say.
        crate_name: String,
        recursion_limit: u64,
        headers: BTreeMap<u32, GenericHeader>,
        /// Each enum's variants in order. True has named fields, so the variant
        /// is no value.
        variants: BTreeMap<u32, Vec<(u32, bool)>>,
        /// Definitions of other crates this segment names, in this generation's
        /// numbers. Binding a row never has to open the crate it refers to.
        references: BTreeMap<DefPath, u32>,
        /// Definitions whose type or signature the writer could not state. A
        /// reader must fail these queries instead of answering "none".
        unstated: BTreeSet<u32>,
    }
}

impl CrateMeta {
    fn check_owner(&self, id: CrateIdentity) -> Result<(), Error> {
        if self.id != id { return Err(Error::Incompatible); }
        for key in self.provenance.keys() {
            if key.logical_crate()? != id.logical { return Err(Error::Corrupt("provenance owner")); }
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), Error> {
        if self.id.logical.is_zero() || self.id.revision.is_zero() {
            return Err(Error::Corrupt("crate identity"));
        }
        self.validate_identities()?;
        if self.replay.iter().any(|(f, proof)| !self.files.contains_key(f) || proof.is_zero()) {
            return Err(Error::Corrupt("expansion proof"));
        }
        let mut impls = HashSet::with_capacity_and_hasher(self.impls.len(), Default::default());
        for header in self.impls.values() {
            if !impls.insert(&header.definition) { return Err(Error::DuplicateKey); }
            if header.trait_ref.is_none() && header.polarity == Polarity::Negative {
                return Err(Error::Corrupt("negative inherent impl"));
            }
            let mut items = BTreeSet::new();
            for item in &header.items {
                if !items.insert(&item.definition) { return Err(Error::DuplicateKey); }
            }
        }
        if self.headers.keys().chain(self.variants.keys()).chain(&self.unstated)
            .chain(self.variants.values().flatten().map(|(id, _)| id)).any(|id| !self.definitions.contains_key(id)) {
            return Err(Error::Corrupt("declaration row"));
        }
        for evidence in self.provenance.values() {
            let layout = &evidence.layout;
            if layout.target.is_zero() || layout.data_layout.is_zero() || layout.pointer_bits == 0
                || layout.types.iter().any(|(_, (_, align))| !align.is_power_of_two()) {
                return Err(Error::Corrupt("target layout"));
            }
        }
        Ok(())
    }

    /// Number the trait or receiver of each impl this segment can bind itself.
    fn add_impl_subjects(&self, all: &mut BTreeMap<u32, DefPath>) {
        let subjects: HashSet<&DefPath> = self.impls.values().filter_map(|h| match (&h.trait_ref, &h.receiver) {
            (Some(tr), _) => Some(&tr.definition),
            (None, Receiver::Adt { def } | Receiver::Dyn { principal: def }) => Some(def),
            _ => None,
        }).collect();
        for path in &subjects {
            if let Some(&id) = self.references.get(*path) { all.insert(id, (*path).clone()); }
        }
        for (&id, d) in &self.definitions {
            if subjects.contains(&d.path) { all.insert(id, d.path.clone()); }
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        codec::encode(CRATE_MAGIC, self)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let meta: Self = codec::decode(CRATE_MAGIC, bytes)?;
        meta.validate()?;
        Ok(meta)
    }
}

record! {
    #[derive(Copy)]
    Segment { digest: Digest32, len: u64 }
}

impl Segment {
    pub(super) fn of(bytes: &[u8]) -> Self {
        Self { digest: Digest32(sha256(bytes)), len: bytes.len() as u64 }
    }
}

record! {
    /// Runs of adjacent IDs with the same owner. A crate can have any number
    /// of disjoint runs, and holes (including unopened bodies) stay absent.
    #[derive(Default)]
    OwnerIndex {
        /// First ID -> (inclusive last ID, recipe ordinal).
        runs: BTreeMap<u32, (u32, u32)>,
    }
}

impl OwnerIndex {
    /// One crate's runs.
    fn of<T>(ordinal: u32, rows: &BTreeMap<u32, T>) -> Self {
        let mut runs = BTreeMap::new();
        let mut keys = rows.keys().copied().peekable();
        while let Some(first) = keys.next() {
            let mut last = first;
            while let Some(next) = keys.next_if(|&n| last.checked_add(1) == Some(n)) {
                last = next;
            }
            runs.insert(first, (last, ordinal));
        }
        Self { runs }
    }

    /// Take another crate's runs. Two runs cannot start at one ID.
    fn merge(&mut self, other: OwnerIndex) -> Result<(), Error> {
        for (first, run) in other.runs {
            if self.runs.insert(first, run).is_some() { return Err(Error::DuplicateKey); }
        }
        Ok(())
    }

    fn validate(&self, count: usize) -> Result<(), Error> {
        let mut previous = None;
        for (&first, &(last, ordinal)) in &self.runs {
            if first > last || ordinal as usize >= count { return Err(Error::Corrupt("owner run")); }
            if let Some((end, owner)) = previous {
                if end >= first { return Err(Error::DuplicateKey); }
                if owner == ordinal && first - end == 1 { return Err(Error::Corrupt("split owner run")); }
            }
            previous = Some((last, ordinal));
        }
        Ok(())
    }

    pub fn owner(&self, id: u32) -> Option<u32> {
        let (_, &(last, ordinal)) = self.runs.range(..=id).next_back()?;
        (id <= last).then_some(ordinal)
    }
}

record! {
    CodeDbRoot {
        generation: u64,
        source_sequence: u64,
        seal: AppSeal,
        /// Fixed-width rows indexed directly by the recipe's crate ordinal.
        directory: Vec<Segment>,
        recipe: AppRecipe,
        /// Same crate ordinals as the recipe. None preserves the identity
        /// of a crate the producer loaded without a graph node.
        environments: Vec<Option<RecordedEnv>>,
        /// Original source selection, independent of the sparse read set.
        selections: Vec<u128>,
        definitions: OwnerIndex,
        files: OwnerIndex,
        modules: OwnerIndex,
        slots: OwnerIndex,
        /// Derived from the staged headers. A missing row is a certified miss
        /// only for this exact root and its declaration epoch.
        impl_crates: BTreeMap<ImplKey, BTreeSet<u32>>,
        /// The traits and receivers `impl_crates` names, by number, so a lookup
        /// by definition reads only the crates with matching impls.
        impl_subjects: BTreeMap<u32, DefPath>,
        /// Host units in registration order. Target crates can be empty
        /// after stripping, even when they have no recorded environment.
        macro_hosts: Vec<super::MacroHost>,
    }
}

/// Compare the complete previous root as well as its generation counter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RootId {
    pub generation: u64,
    pub digest: Digest32,
}

/// Backend transaction. Staged objects stay pinned and immutable until the
/// outcome is known. A failed stage or compare leaves the old root readable.
pub trait Publisher {
    /// The root a new generation would replace. None only when there is none:
    /// an unreadable root is an error, not a fresh store.
    fn selected(&self) -> Result<Option<RootId>, Error>;

    /// Create exclusively or verify identical contents, then make durable.
    fn stage(&mut self, segment: Segment, bytes: &[u8]) -> Result<(), Error>;

    /// `stage` for each segment. A backend can overlap their writes and name
    /// them together, as long as each one is durable before its name.
    fn stage_batch(&mut self, segments: &[(Segment, Vec<u8>)]) -> Result<(), Error> {
        for (segment, bytes) in segments { self.stage(*segment, bytes)?; }
        Ok(())
    }

    /// Under one atomic compare, recheck both the selected root and the
    /// compilation-time source fence, then replace the entire root. On an
    /// indeterminate write, refuse further writes and GC until reconciliation.
    fn select(&mut self, previous: Option<RootId>, fence: SourceFence, root: &[u8]) -> Result<(), Error>;

    /// `select` of `bytes`, which this process encoded from `root` just now. A
    /// backend can check the root it holds instead of decoding the bytes again.
    fn select_encoded(&mut self, previous: Option<RootId>, fence: SourceFence, _root: &CodeDbRoot, bytes: &[u8]) -> Result<(), Error> {
        self.select(previous, fence, bytes)
    }
}

record! {
    /// The root rows one crate's metadata yields.
    CrateRows {
        definitions: OwnerIndex,
        files: OwnerIndex,
        modules: OwnerIndex,
        slots: OwnerIndex,
        impls: Vec<(u64, ImplKey)>,
        subjects: BTreeMap<u32, DefPath>,
    }
}

impl CrateRows {
    /// Whether every run names crate `ordinal` as its owner.
    pub(super) fn owned_by(&self, ordinal: u32) -> bool {
        [&self.definitions, &self.files, &self.modules, &self.slots].iter().all(|index| index.runs.values().all(|&(_, owner)| owner == ordinal))
    }
}

/// One crate's segment and root rows, built apart from every other crate. The
/// metadata is dropped once it is encoded.
pub(super) struct StagedCrate {
    pub rows: CrateRows,
    /// No bytes for a segment that is already stored and verified. An encoding
    /// failure counts only after the rows merged, where a crate-by-crate
    /// publication reached it.
    encoded: Result<(Segment, Option<Vec<u8>>), Error>,
}

impl StagedCrate {
    pub(super) fn of(index: usize, id: CrateIdentity, meta: Result<CrateMeta, Error>) -> Result<Self, Error> {
        let index = u32::try_from(index).map_err(|_| Error::Overflow)?;
        let meta = meta?;
        meta.check_owner(id)?;
        let mut subjects = BTreeMap::new();
        meta.add_impl_subjects(&mut subjects);
        let rows = CrateRows {
            definitions: OwnerIndex::of(index, &meta.definitions), files: OwnerIndex::of(index, &meta.files),
            modules: OwnerIndex::of(index, &meta.modules), slots: OwnerIndex::of(index, &meta.slots),
            impls: meta.impls.iter().map(|(&order, header)| (order, header.key())).collect(), subjects,
        };
        Ok(Self { rows, encoded: meta.encode().map(|bytes| (Segment::of(&bytes), Some(bytes))) })
    }

    pub(super) fn stored(segment: Segment, rows: CrateRows) -> Self { Self { rows, encoded: Ok((segment, None)) } }

    pub(super) fn segment(&self) -> Option<Segment> { self.encoded.as_ref().ok().map(|&(segment, _)| segment) }
}

pub(super) fn check_seal(seal: &AppSeal, fence: SourceFence) -> Result<(), Error> {
    if seal.source_seal != fence.seal || [
        seal.key.app_id_digest, seal.key.target_triple_digest, seal.key.profile_digest,
        seal.source_seal, seal.std_digest, seal.abi, seal.codegen_id, seal.host_provided_abi,
        seal.build_env_digest,
    ].iter().any(Digest32::is_zero) {
        return Err(Error::Incompatible);
    }
    Ok(())
}

impl CodeDbRoot {
    fn validate_recipe(generation: u64, directory: &[Segment], recipe: &AppRecipe) -> Result<(), Error> {
        recipe.validate()?;
        if generation == 0 || directory.len() != recipe.crates.len() {
            return Err(Error::Corrupt("generation directory"));
        }
        let mut seen = BTreeSet::new();
        for row in directory {
            if row.len > isize::MAX as u64 { return Err(Error::Overflow); }
            if row.len < (codec::HEADER + 1 + Digest32::LEN) as u64 || row.digest.is_zero() {
                return Err(Error::Corrupt("segment reference"));
            }
            if !seen.insert(row.digest) { return Err(Error::DuplicateKey); }
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), Error> {
        Self::validate_recipe(self.generation, &self.directory, &self.recipe)?;
        if self.environments.len() != self.directory.len() || self.selections.len() != self.directory.len() {
            return Err(Error::Corrupt("generation directory"));
        }
        if !self.macro_hosts.is_empty() {
            let mut ids = BTreeSet::new();
            for host in &self.macro_hosts {
                if host.krate as usize >= self.directory.len() || self.recipe.crates[host.krate as usize].is_bin
                    || host.root.is_empty() || !ids.insert(host.krate) {
                    return Err(Error::Corrupt("macro producer"));
                }
            }
            if self.macro_hosts.iter().flat_map(|h| h.deps.iter().chain(h.target_deps.iter().flatten()))
                .any(|(d, _)| !ids.contains(d))
                || self.recipe.crates.iter().enumerate().any(|(k, c)| !c.is_bin
                    && (c.proc_macro || crate::native_macros::required(&c.name)) && !ids.contains(&(k as u32))) {
                return Err(Error::Corrupt("macro dependency"));
            }
        }
        for index in [&self.definitions, &self.files, &self.modules, &self.slots] {
            index.validate(self.directory.len())?;
        }
        for crates in self.impl_crates.values() {
            if crates.last().is_none_or(|&k| k as usize >= self.directory.len()) {
                return Err(Error::Corrupt("impl directory"));
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        check_seal(&self.seal, SourceFence { sequence: self.source_sequence, seal: self.seal.source_seal })?;
        self.validate()?;
        codec::encode(ROOT_MAGIC, self)
    }

    /// The caller supplies the pinned pool's full build identity and measured
    /// source revision. A valid checksum by itself never authorizes attachment.
    pub fn decode(bytes: &[u8], seal: &AppSeal, fence: SourceFence) -> Result<Self, Error> {
        let root = Self::decode_at_fence(bytes, fence)?;
        if root.seal != *seal { return Err(Error::Incompatible); }
        Ok(root)
    }

    /// Read only the launch prefix. The caller must bind the returned seal to
    /// the selected catalog entry before using the recipe.
    pub fn decode_recipe(bytes: &[u8], expected_sequence: u64) -> Result<(AppSeal, AppRecipe), Error> {
        use codec::Wire;
        codec::read_frame(ROOT_MAGIC, bytes, |mut r, dict| {
            let generation = r.u64()?;
            let sequence = r.u64()?;
            if sequence != expected_sequence { return Err(Error::Incompatible); }
            let seal = AppSeal::decode(&mut r)?;
            check_seal(&seal, SourceFence { sequence, seal: seal.source_seal })?;
            let directory = Vec::<Segment>::read(&mut r, dict)?;
            let recipe = AppRecipe::read(&mut r, dict)?;
            Self::validate_recipe(generation, &directory, &recipe)?;
            Ok((seal, recipe))
        })
    }

    pub(super) fn decode_at_fence(bytes: &[u8], fence: SourceFence) -> Result<Self, Error> {
        let root: Self = codec::decode(ROOT_MAGIC, bytes)?;
        check_seal(&root.seal, fence)?;
        if root.source_sequence != fence.sequence { return Err(Error::Incompatible); }
        root.validate()?;
        Ok(root)
    }

    /// Read each crate's metadata in dependency order, stopping at the first
    /// failure. A failure at any point before select can leave unreferenced
    /// objects but no partial root.
    pub fn publish(
        store: &mut impl Publisher,
        previous: Option<RootId>,
        fence: SourceFence,
        seal: AppSeal,
        recipe: AppRecipe,
        mut metadata: impl FnMut(&CrateIdentity) -> Result<CrateMeta, Error>,
    ) -> Result<RootId, Error> {
        let n = recipe.crates.len();
        Self::publish_recorded(store, previous, fence, seal, recipe, vec![None; n], vec![0; n], |crates| {
            let mut staged = Vec::with_capacity(crates.len());
            for (k, krate) in crates.iter().enumerate() {
                staged.push(StagedCrate::of(k, krate.id, metadata(&krate.id)));
                if staged[k].is_err() { break; }
            }
            staged
        })
    }

    /// `stage` makes every crate's segment, in recipe order. Its crates are
    /// independent, so it may build them at once. The rows merge in recipe
    /// order and fail where a crate-by-crate publication would have.
    pub(super) fn publish_recorded(
        store: &mut impl Publisher,
        previous: Option<RootId>,
        fence: SourceFence,
        seal: AppSeal,
        recipe: AppRecipe,
        environments: Vec<Option<RecordedEnv>>,
        selections: Vec<u128>,
        stage: impl FnOnce(&[PreCrate]) -> Vec<Result<StagedCrate, Error>>,
    ) -> Result<RootId, Error> {
        check_seal(&seal, fence)?;
        recipe.validate()?;
        let generation = previous.map_or(0, |p| p.generation).checked_add(1).ok_or(Error::Overflow)?;
        let macro_hosts = recipe.macro_hosts()?;
        let mut staged = stage(&recipe.crates).into_iter();
        let mut directory = Vec::with_capacity(recipe.crates.len());
        let mut segments = Vec::with_capacity(recipe.crates.len());
        let mut definitions = OwnerIndex::default();
        let mut files = OwnerIndex::default();
        let mut modules = OwnerIndex::default();
        let mut slots = OwnerIndex::default();
        let mut impl_crates = BTreeMap::<ImplKey, BTreeSet<u32>>::new();
        let mut impl_subjects = BTreeMap::new();
        let mut ordinals = BTreeSet::new();
        let merged = (|| {
            for i in 0..recipe.crates.len() {
                let index = u32::try_from(i).map_err(|_| Error::Overflow)?;
                let StagedCrate { rows: crate_rows, encoded } = staged.next().ok_or(Error::Corrupt("staged crate"))??;
                definitions.merge(crate_rows.definitions)?;
                files.merge(crate_rows.files)?;
                modules.merge(crate_rows.modules)?;
                slots.merge(crate_rows.slots)?;
                for (order, key) in crate_rows.impls {
                    if !ordinals.insert(order) { return Err(Error::DuplicateKey); }
                    impl_crates.entry(key).or_default().insert(index);
                }
                impl_subjects.extend(crate_rows.subjects);
                let (segment, bytes) = encoded?;
                directory.push(segment);
                if let Some(bytes) = bytes { segments.push((segment, bytes)); }
            }
            Ok(())
        })();
        // The crates before a failure are staged, as a crate-by-crate publication left them.
        store.stage_batch(&segments)?;
        merged?;
        drop(segments);
        let root = Self { generation, source_sequence: fence.sequence, seal, directory, recipe, environments, selections,
            definitions, files, modules, slots, impl_crates, impl_subjects, macro_hosts };
        let bytes = root.encode()?;
        let selected = RootId { generation, digest: Digest32(sha256(&bytes)) };
        store.select_encoded(previous, fence, &root, &bytes)?;
        Ok(selected)
    }

    pub fn load_crate<'a>(&self, index: u32, fetch: impl FnOnce(Segment) -> Result<&'a [u8], Error>)
        -> Result<CrateMeta, Error>
    {
        let i = index as usize;
        let segment = *self.directory.get(i).ok_or(Error::Corrupt("crate ordinal"))?;
        let krate = self.recipe.crates.get(i).ok_or(Error::Corrupt("crate ordinal"))?;
        let bytes = fetch(segment)?;
        if (bytes.len() as u64) < segment.len { return Err(Error::Truncated); }
        if Segment::of(bytes) != segment { return Err(Error::BadChecksum); }
        let meta = CrateMeta::decode(bytes)?;
        meta.check_owner(krate.id)?;
        Ok(meta)
    }

    /// Merge all matching segments in solver order, including negative and
    /// blanket headers. Apply the requesting crate's dependency view first.
    pub fn candidates<'a>(
        &self, key: &ImplKey, visible: impl FnMut(u32) -> bool,
        mut fetch: impl FnMut(Segment) -> Result<&'a [u8], Error>,
    ) -> Result<Vec<(u32, ImplHeader)>, Error> {
        self.collect_candidates(key, visible, |index| self.load_crate(index, &mut fetch))
    }

    pub(super) fn collect_candidates<M: Borrow<CrateMeta>>(
        &self, key: &ImplKey, mut visible: impl FnMut(u32) -> bool,
        mut load: impl FnMut(u32) -> Result<M, Error>,
    ) -> Result<Vec<(u32, ImplHeader)>, Error> {
        let mut result = BTreeMap::new();
        if let Some(crates) = self.impl_crates.get(key) {
            for &index in crates {
                if !visible(index) { continue; }
                let meta = load(index)?;
                let before = result.len();
                for (&ordinal, header) in &meta.borrow().impls {
                    if header.key() == *key && result.insert(ordinal, (index, header.clone())).is_some() {
                        return Err(Error::DuplicateKey);
                    }
                }
                if result.len() == before { return Err(Error::Corrupt("impl directory")); }
            }
        }
        Ok(result.into_values().collect())
    }
}

#[cfg(test)]
pub(crate) fn test_root(path: &str, bytes: &[u8]) -> CodeDbRoot {
    use super::{FrontOrder, Input, InputKind, PreCrate, ProvidedHost, ScriptDelta};
    let hash = Digest32(sha256(bytes));
    let input = Input { kind: InputKind::Source, name: path.into() };
    let krate = PreCrate {
        id: CrateIdentity { logical: hash, revision: hash }, name: "app".into(), root: path.into(), edition: 2021,
        cfg: BTreeSet::new(), deps: vec![], proc_macro: false, is_bin: true, harness: false,
        image_deps: vec![], image_dep_names: vec![], script: ScriptDelta::default(),
        probes: BTreeMap::from([(input, Some(hash))]), late: BTreeMap::new(),
    };
    CodeDbRoot {
        generation: 1, source_sequence: 4, seal: crate::cache::pool_pack::tests::seal(1),
        directory: vec![Segment { digest: hash, len: 256 }],
        recipe: AppRecipe { root: 0, crates: vec![krate], order: FrontOrder { set: 0, identity: 1, common: 0 },
            provided_host: Some(ProvidedHost { key: hash, entries: vec![] }), interfaces: Default::default() },
        environments: vec![None], selections: vec![1], definitions: OwnerIndex::default(), files: OwnerIndex::default(),
        modules: OwnerIndex::default(), slots: OwnerIndex::default(), impl_crates: BTreeMap::new(), impl_subjects: BTreeMap::new(), macro_hosts: Vec::new(),
    }
}

#[test]
fn decode_recipe_checks_the_whole_frame_but_stops_after_the_recipe() {
    let mut root = test_root("app/main.rs", b"fn main() {}");
    let bytes = root.encode().unwrap();
    let fence = SourceFence { sequence: root.source_sequence, seal: root.seal.source_seal };
    let full = CodeDbRoot::decode(&bytes, &root.seal, fence).unwrap();
    let prefix = |b: &[u8]| CodeDbRoot::decode_recipe(b, fence.sequence);
    assert_eq!(prefix(&bytes), Ok((full.seal, full.recipe)));
    assert_eq!(CodeDbRoot::decode_recipe(&bytes, fence.sequence + 1), Err(Error::Incompatible));
    for n in 0..bytes.len() { assert!(prefix(&bytes[..n]).is_err()); }
    for i in [0, 8, 12, codec::HEADER, bytes.len() - 41, bytes.len() - 1] {
        let mut bad = bytes.clone();
        bad[i] ^= 1;
        assert!(prefix(&bad).is_err());
    }
    // A correctly framed but invalid suffix is only interpreted by full restore.
    root.environments.clear();
    let invalid = codec::encode(ROOT_MAGIC, &root).unwrap();
    assert!(CodeDbRoot::decode(&invalid, &root.seal, fence).is_err());
    assert_eq!(prefix(&invalid), Ok((root.seal, root.recipe.clone())));
    root.generation = 0;
    assert!(prefix(&codec::encode(ROOT_MAGIC, &root).unwrap()).is_err());
}

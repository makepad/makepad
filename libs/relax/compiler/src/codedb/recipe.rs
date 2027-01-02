//! Ordered preload inputs. Paths are anchored. An absent observation is
//! evidence too, e.g. the first of two possible module files did not exist.

use super::{codec, codec::Wire, CrateIdentity, Error};
use crate::cache::pool_runtime::crate_logical_ids;
use crate::pmhost::{UNTRACKED_CALL, UNTRACKED_MARK};
use crate::sip::{late_base, late_hash, LATE_CONFIG_ENV, LATE_ENV, LATE_FILE, LATE_HOLE, LATE_ITEMS};
use crate::vfs::{self, normalize_path};
use makepad_core_util::sha256::sha256;
use relax_base::dirs::Anchors;
use relax_front::program::{CrateInfo, Program};
use relax_pool_wire::Digest32;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;

#[path = "probe.rs"]
pub mod probe;

#[path = "pool_inputs.rs"]
mod pool_inputs;
pub(crate) use pool_inputs::PoolRevision;

tagged! {
    InputKind {
        0 => Source, 1 => Module, 2 => Include, 3 => IncludeStr, 4 => IncludeBytes,
        5 => Manifest, 6 => Lockfile, 7 => BuildScript, 8 => ProcMacro,
        9 => Environment, 10 => ConfigEnvironment, 11 => OutDir, 12 => Directory,
        13 => LateSource, 14 => ScriptEnvironment, 15 => MacroProducer { node: u128, late: u128 },
        16 => ConfinedScript { directory: bool, depth: u32 },
    }
}

impl InputKind {
    fn environment(&self) -> Option<probe::EnvKind> {
        Some(match self {
            Self::Environment => probe::EnvKind::Env,
            Self::ConfigEnvironment => probe::EnvKind::ConfigEnv,
            Self::ScriptEnvironment => probe::EnvKind::ScriptEnv,
            _ => return None,
        })
    }

    pub(crate) fn is_environment(&self) -> bool {
        self.environment().is_some()
    }

    pub(crate) fn is_directory(&self) -> bool {
        matches!(self, Self::Directory | Self::ConfinedScript { directory: true, .. })
    }

    /// Number of components, counting from the leaf, that must stay link-free.
    pub(crate) fn confined_depth(&self) -> u32 {
        match self { Self::ConfinedScript { depth, .. } => *depth, _ => 0 }
    }
}

record! {
    #[derive(Ord, PartialOrd)]
    Input {
        kind: InputKind,
        name: String,
    }
}

record! {
    #[derive(Ord, PartialOrd)]
    LateInput {
        input: Input,
        // The two position bits in sip's late input kind.
        in_hole: bool,
        in_items: bool,
    }
}

record! {
    LateProof {
        content: Option<Digest32>,
        ledger_hash: u128,
        /// Including file instance and call site, so replay restores ownership.
        include_sites: BTreeSet<(u32, u32)>,
    }
}

record! {
    #[derive(Default)]
    ScriptDelta {
        cfgs: Vec<String>,
        /// The script's ordered delta only. None removes a binding.
        env: Vec<(String, Option<String>)>,
        out_dir: BTreeMap<String, Digest32>,
        link_libs: Vec<(String, (bool, bool))>,
        link_search: Vec<String>,
    }
}

record! {
    PreCrate {
        id: CrateIdentity,
        name: String,
        root: String,
        edition: u16,
        cfg: BTreeSet<String>,
        deps: Vec<(String, String)>,
        proc_macro: bool,
        is_bin: bool,
        harness: bool,
        image_deps: Vec<u32>,
        image_dep_names: Vec<(String, String)>,
        script: ScriptDelta,
        probes: BTreeMap<Input, Option<Digest32>>,
        late: BTreeMap<LateInput, LateProof>,
    }
}

record! {
    /// A recipe crate's exact graph identity. The build-script delta alone
    /// cannot recover Cargo variables, configuration or dependency edges.
    RecordedEnv {
        node: u128,
        name: String,
        digest: u128,
        env_vars: Vec<(String, String)>,
        /// Embedded build outputs live on a RAM disk. The script delta
        /// authenticates each compressed input needed across a reboot.
        generated: BTreeMap<String, Vec<u8>>,
    }
}

impl RecordedEnv {
    pub(super) fn of(c: &CrateInfo) -> Option<Self> {
        c.env().map(|e| Self { node: e.node(), name: e.name().into(), digest: e.digest(),
            env_vars: e.vars().map(|(k, v)| (k.into(), v.into())).collect(), generated: BTreeMap::new() })
    }

    pub(super) fn record_outputs(&mut self, c: &PreCrate, anchors: &Anchors) -> Result<(), Error> {
        for (path, &expected) in &c.script.out_dir {
            let name = anchors.unanchored(path).ok_or(Error::Incompatible)?;
            let bytes = vfs::read(&*name).map_err(|_| Error::Storage)?;
            if digest(&bytes) != expected { return Err(Error::Stale); }
            self.generated.insert(path.clone(), relax_base::lz4::compress_framed(&bytes));
        }
        Ok(())
    }
}

/// Generation-owned virtual reads. A refused attach releases every input
/// it staged without overwriting any files supplied by the receiver.
pub(super) struct EmbeddedOutputs(Vec<String>);

impl Drop for EmbeddedOutputs {
    fn drop(&mut self) {
        for name in &self.0 { vfs::release_read(Some(name)); }
    }
}

impl super::CodeDbRoot {
    pub(super) fn embedded_outputs(&self, build_root: &str) -> Result<EmbeddedOutputs, Error> {
        let anchors = Anchors::current(&crate::std_dir());
        let build_root = normalize_path(build_root);
        let mut held = EmbeddedOutputs(Vec::new());
        for (c, saved) in self.recipe.crates.iter().zip(&self.environments) {
            if c.script.out_dir.is_empty() { continue; }
            let saved = saved.as_ref().ok_or(Error::Incompatible)?;
            let dir = saved.env_vars.iter().find(|(k, _)| k == "OUT_DIR").ok_or(Error::Incompatible)?;
            let dir = normalize_path(&dir.1);
            if !vfs::is_under_normalized(&dir, &build_root) { return Err(Error::Incompatible); }
            for (file, &expected) in &c.script.out_dir {
                let path = normalize_path(&anchors.unanchored(file).ok_or(Error::Incompatible)?);
                if !vfs::is_under_normalized(&path, &dir) { return Err(Error::Incompatible); }
                let frame = saved.generated.get(file).ok_or(Error::Incompatible)?;
                let bytes = relax_base::lz4::decompress_framed(frame, isize::MAX as usize).ok_or(Error::BadChecksum)?;
                if digest(&bytes) != expected { return Err(Error::BadChecksum); }
                if let Some(existing) = absent(vfs::read(&path))? {
                    if existing != bytes { return Err(Error::Stale); }
                    continue;
                }
                crate::zone_alloc::kept_with(|| vfs::hold_read(&path, Some(bytes.into())));
                held.0.push(path);
            }
        }
        Ok(held)
    }
}

impl PreCrate {
    /// The revision covers every measured field and the identities of the
    /// dependencies, which are all among the `earlier` crates.
    fn revise(&mut self, earlier: &[PreCrate]) -> Result<(), Error> {
        self.id.revision = Digest32::ZERO;
        let mut content = Vec::new();
        self.put(&mut content)?;
        for &d in &self.image_deps {
            earlier.get(d as usize).ok_or(Error::Corrupt("preload dependency"))?.id.put(&mut content)?;
        }
        self.id.revision = digest(&content);
        Ok(())
    }

    pub(super) fn validate_env(&self, env: Option<&RecordedEnv>) -> Result<(), Error> {
        let mut vars = env.into_iter().flat_map(|e| &e.env_vars);
        for (input, expected) in &self.probes {
            if input.kind != InputKind::Environment { continue; }
            if let Some(expected) = expected {
                let (name, value) = vars.next().ok_or(Error::Corrupt("missing crate variable"))?;
                if *name != input.name || digest(value.as_bytes()) != *expected {
                    return Err(Error::Corrupt("crate variable"));
                }
            }
        }
        if vars.next().is_some() { return Err(Error::Corrupt("unmeasured crate variable")); }
        Ok(())
    }
}

tagged! {
    HostStatus { 0 => Matched, 1 => Absent, 2 => Changed, 3 => Invalid, 4 => Uncovered }
}

record! {
    HostEntry { name: String, status: HostStatus, detail: String }
}

record! {
    ProvidedHost { key: Digest32, entries: Vec<HostEntry> }
}

record! {
    FrontOrder { set: u128, identity: u128, common: u32 }
}

record! {
    AppRecipe {
        root: u32,
        /// Program load order. All crate ordinals in this root refer to it.
        crates: Vec<PreCrate>,
        order: FrontOrder,
        provided_host: Option<ProvidedHost>,
        /// Derived from the probed sources, so a launch without a front can name
        /// the same pool families.
        interfaces: Interfaces,
    }
}

record! {
    /// What the code of other items can take from a source file. A body is an input
    /// of just the code that reads it.
    #[derive(Default)]
    Interfaces {
        /// The crates their files' interfaces stand for.
        crates: BTreeSet<u32>,
        files: BTreeMap<String, Digest32>,
    }
}

impl AppRecipe {
    pub(super) fn validate(&self) -> Result<(), Error> {
        if self.root as usize >= self.crates.len() || self.order.common as usize > self.crates.len() {
            return Err(Error::Corrupt("front order"));
        }
        if self.interfaces.crates.last().is_some_and(|&k| k as usize >= self.crates.len())
            || self.interfaces.files.values().any(Digest32::is_zero) { return Err(Error::Corrupt("source interfaces")); }
        let mut logical = BTreeSet::new();
        for (i, c) in self.crates.iter().enumerate() {
            if !logical.insert(c.id.logical) { return Err(Error::DuplicateKey); }
            if c.id.logical.is_zero() || c.id.revision.is_zero() || c.name.is_empty() || c.root.is_empty()
                || c.image_deps.iter().any(|&d| d as usize >= i) {
                return Err(Error::Corrupt("preload dependency"));
            }
            let root = Input { kind: InputKind::Source, name: c.root.clone() };
            if !matches!(c.probes.get(&root), Some(Some(hash)) if !hash.is_zero()) {
                return Err(Error::Corrupt("unmeasured crate root"));
            }
            if c.probes.values().flatten().any(Digest32::is_zero)
                || c.late.values().filter_map(|p| p.content.as_ref()).any(Digest32::is_zero)
                || c.script.out_dir.values().any(Digest32::is_zero) {
                return Err(Error::Corrupt("unmeasured input"));
            }
            if c.probes.keys().any(|i| matches!(i.kind, InputKind::ConfinedScript { depth: 0, .. })) {
                return Err(Error::Corrupt("confined script path"));
            }
        }
        if let Some(host) = &self.provided_host {
            if host.key.is_zero() { return Err(Error::Corrupt("host memo")); }
            let mut names = BTreeSet::new();
            for entry in &host.entries {
                if !names.insert(&entry.name) { return Err(Error::DuplicateKey); }
            }
        }
        Ok(())
    }

    /// The caller reads from one source snapshot. Missing and unreadable are
    /// distinct: report read failures as errors, never as a negative probe.
    pub fn verify_inputs(
        &self,
        mut probe: impl FnMut(&CrateIdentity, &Input) -> Result<Option<Digest32>, Error>,
        mut late: impl FnMut(&CrateIdentity, &LateInput) -> Result<(Option<Digest32>, u128), Error>,
    ) -> Result<(), Error> {
        self.validate()?;
        self.check_inputs(|k, input| probe(&self.crates[k].id, input), |k, input| late(&self.crates[k].id, input))
    }

    fn check_inputs(
        &self,
        mut probe: impl FnMut(usize, &Input) -> Result<Option<Digest32>, Error>,
        mut late: impl FnMut(usize, &LateInput) -> Result<(Option<Digest32>, u128), Error>,
    ) -> Result<(), Error> {
        for (k, c) in self.crates.iter().enumerate() {
            for (input, expected) in &c.probes {
                if probe(k, input)? != *expected { return Err(Error::Stale); }
            }
            for (name, expected) in &c.script.out_dir {
                let input = Input { kind: InputKind::OutDir, name: name.clone() };
                if probe(k, &input)? != Some(*expected) { return Err(Error::Stale); }
            }
            for (input, expected) in &c.late {
                if late(k, input)? != (expected.content, expected.ledger_hash) { return Err(Error::Stale); }
            }
        }
        Ok(())
    }
}

/// What the launch knows about a loaded graph and its Program does not keep.
#[derive(Clone, Debug, Default)]
pub struct GraphFacts {
    pub root: u32,
    /// Leading crates this order shares with the graph it was derived from.
    pub common: u32,
    pub provided_host: Option<ProvidedHost>,
    /// Each build script's own delta. The contents of OUT_DIR are measured here.
    pub scripts: BTreeMap<u32, ScriptDelta>,
    /// Files, folders and variables that made the graph, by crate.
    pub inputs: BTreeSet<(u32, Input)>,
    /// External values actually consumed by the macro host before graph measurement.
    pub macro_reads: BTreeMap<Input, u128>,
    /// An incomplete walk cannot certify a partial graph.
    pub input_error: Option<Error>,
}

impl GraphFacts {
    pub(crate) fn files(&self) -> impl Iterator<Item = &(u32, Input)> {
        let mut seen = crate::fxhash::HashSet::default();
        self.inputs.iter().filter(move |&entry| !entry.1.kind.is_environment() && seen.insert(entry.1.name.as_str()))
    }
}

/// Every crate's reads outside its boot text, in ledger order. A missing file or
/// variable is a row too. `sources` are modules the file selection left out.
pub struct LateLedger {
    pub(crate) reads: Vec<Vec<(u8, String, u128)>>,
    pub(crate) sources: Vec<Vec<String>>,
}

fn digest(bytes: &[u8]) -> Digest32 { Digest32(sha256(bytes)) }

fn listing_bytes(entries: &[(String, bool)]) -> Result<Vec<u8>, Error> {
    let mut listing = Vec::new();
    for entry in entries { entry.put(&mut listing)?; }
    Ok(listing)
}

/// One measurement of the inputs. Each path is read once, through the same
/// overlays as the Program, so a certificate never mixes two contents.
struct Inputs<'a> {
    prog: &'a Program,
    nodes: std::collections::HashMap<u128, Vec<(u8, String, u128)>>,
    anchors: Anchors,
    overlaid: BTreeSet<String>,
    read: RefCell<crate::fxhash::HashMap<String, Result<Option<(Digest32, u128)>, Error>>>,
    probed: Option<&'a [probe::ProbeFile]>,
}

impl<'a> Inputs<'a> {
    fn new(prog: &'a Program) -> Self {
        Self { prog, nodes: LateLedger::node_reads(), anchors: Anchors::current(&crate::std_dir()), read: RefCell::default(), probed: None,
            overlaid: prog.sources.overridden_paths().iter().map(|p| normalize_path(p)).collect() }
    }

    fn name(&self, path: &str) -> String { self.anchors.anchored(path).unwrap_or_else(|| path.to_owned()) }

    fn path(anchors: &Anchors, name: &str) -> Result<String, Error> {
        Ok(normalize_path(&anchors.unanchored(name).ok_or(Error::Incompatible)?))
    }

    fn probed(&self, name: &str, directory: bool) -> Option<&probe::ProbeFile> {
        let files = self.probed?;
        let i = files.binary_search_by(|file| file.anchored_name.as_str().cmp(name)).ok()?;
        (files[i].directory == directory).then_some(&files[i])
    }

    fn file_digest(&self, name: &str) -> Result<Option<Digest32>, Error> {
        if let Some(file) = self.probed(name, false) { return Ok(file.content); }
        Ok(self.file(name)?.map(|(d, _)| d))
    }

    fn disk(path: &str) -> Result<Option<(Digest32, u128)>, Error> {
        Ok(absent(vfs::read(path))?.map(|bytes| (digest(&bytes), late_hash(Some(&bytes)))))
    }

    /// Bundle independent ordinary file probes. Errors stay with the
    /// corresponding name, so recipe order still decides the first failure.
    /// Confined reads must check all their parents before opening a file.
    fn prefetch<'b>(&self, modules: &[(usize, Input, bool)], extra: impl Iterator<Item = &'b Input>) {
        if self.probed.is_some() || !self.overlaid.is_empty() || vfs::recording() { return; }
        let mut names: Vec<_> = modules.iter().map(|(_, input, _)| input.name.as_str()).collect();
        for input in extra {
            if matches!(input.kind, InputKind::Source | InputKind::Module | InputKind::Manifest
                | InputKind::Lockfile | InputKind::BuildScript | InputKind::Include | InputKind::IncludeStr | InputKind::IncludeBytes) {
                names.push(input.name.as_str());
            }
        }
        let mut unique = crate::fxhash::HashSet::default();
        { let read = self.read.borrow(); names.retain(|name| !read.contains_key(*name) && unique.insert(*name)); }
        let snapshot = vfs::read_snapshot();
        let anchors = &self.anchors;
        let results = super::writer::par_map(names.len(), 8, |i| {
            let _scope = snapshot.as_ref().map(|s| s.bind());
            Self::disk(&Self::path(anchors, names[i])?)
        });
        self.read.borrow_mut().extend(names.into_iter().zip(results).map(|(name, result)| (name.to_owned(), result)));
    }

    /// The content's digest and its ledger hash.
    fn file(&self, name: &str) -> Result<Option<(Digest32, u128)>, Error> {
        if let Some(&known) = self.read.borrow().get(name) { return known; }
        let path = Self::path(&self.anchors, name)?;
        let found = if self.overlaid.contains(&path) {
            let source = self.prog.sources.get(self.prog.sources.source_id(&path)).map_err(|_| Error::Storage)?;
            Some((digest(&source.src), late_hash(Some(&source.src))))
        } else {
            Self::disk(&path)?
        };
        self.read.borrow_mut().insert(name.to_owned(), Ok(found));
        Ok(found)
    }

    fn listing(entries: Option<&[(String, bool)]>) -> Result<Option<Digest32>, Error> {
        let Some(entries) = entries else { return Ok(None) };
        Ok(Some(digest(&listing_bytes(entries)?)))
    }

    fn probe(&self, krate: usize, input: &Input) -> Result<Option<Digest32>, Error> {
        match input.kind {
            InputKind::Environment => {
                let env = self.prog.crates[krate].env();
                Ok(env.and_then(|e| e.get(&input.name)).map(|v| digest(v.as_bytes())))
            }
            InputKind::ConfigEnvironment => Ok(crate::crates::config_env_value(&input.name).map(|v| digest(v.as_bytes()))),
            InputKind::ScriptEnvironment => Ok(crate::crates::process_env_before(&input.name).map(|v| digest(v.as_bytes()))),
            InputKind::MacroProducer { node, late } => {
                let reads = self.nodes.get(&node).map_or(&[][..], Vec::as_slice);
                if crate::sip::late_digest(reads) != late { return Err(Error::Stale); }
                // This was an actual compiler input, never a negative module probe.
                Ok(Some(self.file_digest(&input.name)?.ok_or(Error::Stale)?))
            }
            InputKind::ConfinedScript { directory, depth } => {
                if let Some(file) = self.probed(&input.name, directory) {
                    if file.confined_depth < depth { return Err(Error::Stale); }
                    return Ok(file.content);
                }
                let path = Self::path(&self.anchors, &input.name)?;
                let Some(dir) = probe::confined_kind(&path, depth)? else {
                    return if directory { Err(Error::Stale) } else { Ok(None) };
                };
                if dir != directory { return Err(Error::Stale); }
                if dir { Self::listing(absent(vfs::read_dir(path))?.as_deref()) } else { self.file_digest(&input.name) }
            }
            InputKind::Directory => match self.probed(&input.name, true) {
                Some(dir) => Ok(dir.content),
                None => Self::listing(absent(vfs::read_dir(Self::path(&self.anchors, &input.name)?))?.as_deref()),
            },
            _ => self.file_digest(&input.name),
        }
    }

    fn late(&self, krate: usize, input: &Input) -> Result<(Option<Digest32>, u128), Error> {
        let info = &self.prog.crates[krate];
        let name = &input.name;
        let variable = |kind| {
            let value = crate::crates::late_value_in(info.env().map(|e| &**e), self.prog.syms.str(info.name), kind, name);
            (value.as_deref().map(digest), late_hash(value.as_deref()))
        };
        Ok(match input.kind {
            InputKind::Environment => variable(LATE_ENV),
            InputKind::ConfigEnvironment => variable(LATE_CONFIG_ENV),
            InputKind::ScriptEnvironment => {
                let value = crate::crates::process_env_before(name);
                let bytes = value.as_deref().map(str::as_bytes);
                (bytes.map(digest), late_hash(bytes))
            }
            // The call is known, but not what it read.
            InputKind::ProcMacro if name == UNTRACKED_CALL => (Some(digest(UNTRACKED_MARK)), late_hash(Some(UNTRACKED_MARK))),
            _ => match self.probed(name, false).and_then(|f| f.late_hash.map(|h| (f.content, h))) {
                Some(known) => known,
                None => self.file(name)?.map_or((None, late_hash(None)), |(d, h)| (Some(d), h)),
            },
        })
    }

    fn read_key(&self, kind: u8, name: String) -> Result<LateInput, Error> {
        let (kind, name, bits) = match late_base(kind) {
            LATE_FILE => (InputKind::Include, self.name(&name), kind),
            LATE_ENV => (InputKind::Environment, name, kind),
            LATE_CONFIG_ENV => (InputKind::ConfigEnvironment, name, kind),
            0 if name == UNTRACKED_CALL => (InputKind::ProcMacro, name, kind),
            _ => return Err(Error::Corrupt("late input kind")),
        };
        Ok(LateInput { input: Input { kind, name }, in_hole: bits & LATE_HOLE != 0, in_items: bits & LATE_ITEMS != 0 })
    }

    fn source_key(&self, path: &str) -> LateInput {
        LateInput { input: Input { kind: InputKind::LateSource, name: self.name(path) }, in_hole: false, in_items: false }
    }

    /// What each crate has read so far, as the Program holds it.
    /// The module files the front looked for: the crate of each, and whether it was there.
    fn modules(&self) -> Vec<(usize, Input, bool)> {
        let prog = self.prog;
        let mut folders = crate::fxhash::HashMap::default();
        for (k, krate) in prog.crates.iter().enumerate() {
            folders.entry(folder_of(krate)).or_insert(k);
        }
        prog.module_probes.iter().map(|(path, found)| {
            // The innermost crate folder holds it. Lower crates win a shared one.
            let owner = path.rmatch_indices(['/', '\\']).find_map(|(end, _)| folders.get(&path[..end])).copied().unwrap_or(0);
            (owner, Input { kind: InputKind::Module, name: self.name(path) }, *found)
        }).collect()
    }

    fn observed<'b>(&self, extra: impl Iterator<Item = &'b Input>) -> Result<Vec<Observed>, Error> {
        let prog = self.prog;
        let started = (self.probed.is_some() && prog.session.options.verbose).then(std::time::Instant::now);
        let ms = || started.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1e3);
        let mut all: Vec<Observed> = Vec::with_capacity(prog.crates.len());
        for c in prog.crates.iter() {
            let env = c.env().into_iter().flat_map(|e| e.vars());
            all.push((env.map(|(k, v)| (Input { kind: InputKind::Environment, name: k.into() }, Some(digest(v.as_bytes())))).collect(), BTreeMap::new()));
        }
        let env_ms = ms();
        // Only the immutable authored text is shared with the writer. Current
        // file contents, negative probes and late reads are checked afresh.
        let files = crate::front::source_digests(prog, false);
        let hashes_ms = ms();
        for (f, hash) in files {
            let source = Input { kind: InputKind::Source, name: self.name(&prog.file_paths[f]) };
            let digest = Some(Digest32(hash));
            let (probes, _) = all.get_mut(prog.file_crate[f] as usize).ok_or(Error::Corrupt("file crate"))?;
            if *probes.entry(source).or_insert(digest) != digest { return Err(Error::Stale); }
        }
        let names_ms = ms();
        let modules = self.modules();
        self.prefetch(&modules, extra);
        for (owner, input, found) in modules {
            let content = self.file_digest(&input.name)?;
            if content.is_some() != found { return Err(Error::Stale); }
            all[owner].0.insert(input, content);
        }
        let modules_ms = ms();
        let ledger = LateLedger::of(prog, &self.nodes);
        for (k, (reads, sources)) in ledger.reads.into_iter().zip(ledger.sources).enumerate() {
            let mut rows = Vec::new();
            for (kind, name, hash) in reads {
                let key = self.read_key(kind, name)?;
                rows.push((key, Some(hash)));
            }
            for path in sources {
                rows.push((self.source_key(&path), None));
            }
            for (key, hash) in rows {
                let (content, ledger_hash) = self.late(k, &key.input)?;
                if hash.is_some_and(|h| h != ledger_hash) { return Err(Error::Stale); }
                all[k].1.insert(key, LateProof { content, ledger_hash, include_sites: BTreeSet::new() });
            }
        }
        if started.is_some() {
            eprintln!("relax pool: input ms env {env_ms:.1}, authored hashes {:.1}, paths {:.1}, modules {:.1}, late ledger {:.1}",
                hashes_ms - env_ms, names_ms - hashes_ms, modules_ms - names_ms, ms() - modules_ms);
        }
        Ok(all)
    }

    /// Everything a build script left, by its path under the folder.
    fn out_dir(&self, root: &str, krate: &mut PreCrate) -> Result<(), Error> {
        let mut todo = vec![normalize_path(root)];
        while let Some(folder) = todo.pop() {
            // Certify exactly the entries traversed, including empty folders.
            let entries = absent(vfs::read_dir(&folder))?;
            let input = Input { kind: InputKind::Directory, name: self.name(&folder) };
            krate.probes.insert(input, Self::listing(entries.as_deref())?);
            for (entry, is_dir) in entries.unwrap_or_default() {
                let path = format!("{folder}/{entry}");
                if is_dir { todo.push(path); continue; }
                let name = self.name(&path);
                let (content, _) = self.file(&name)?.ok_or(Error::Stale)?;
                krate.script.out_dir.insert(name, content);
            }
        }
        Ok(())
    }
}

/// What a recipe takes from the sources alone, read beside the check of the program. The later
/// certificate reads the files again, so one that changed since ends the write.
#[derive(Clone)]
pub(crate) struct InputsAhead {
    files: Vec<std::sync::Arc<crate::parser::ParsedFile>>,
    interfaces: Interfaces,
    read: crate::fxhash::HashMap<String, Option<(Digest32, u128)>>,
}

impl InputsAhead {
    pub(super) fn read(prog: &Program) -> Self {
        let inputs = Inputs::new(prog);
        let anchors = &inputs.anchors;
        let interfaces = crate::pool::scope(|scope| {
            let interfaces = scope.spawn(|| inputs_interfaces(prog, anchors));
            inputs.prefetch(&inputs.modules(), std::iter::empty());
            interfaces.join().unwrap_or_else(|e| std::panic::resume_unwind(e))
        });
        let read = inputs.read.into_inner().into_iter().filter_map(|(name, found)| Some((name, found.ok()?))).collect();
        Self { files: prog.files.clone(), interfaces, read }
    }

    pub(super) fn is_of(&self, files: &[std::sync::Arc<crate::parser::ParsedFile>]) -> bool {
        self.files.len() == files.len() && self.files.iter().zip(files).all(|(a, b)| std::sync::Arc::ptr_eq(a, b))
    }
}

fn inputs_interfaces(prog: &Program, anchors: &Anchors) -> Interfaces {
    Interfaces::of_program(prog, |path| anchors.anchored(path).unwrap_or_else(|| path.to_owned()))
}

type Observed = (BTreeMap<Input, Option<Digest32>>, BTreeMap<LateInput, LateProof>);

/// The immutable Program's facts match the recipe. A pending launch may
/// use them only after the physical files also pass the same source fence.
#[must_use]
pub(crate) struct PendingInputs<'a> {
    probe: Option<&'a probe::ProbeIndex>,
    workspace: &'a str,
    sequence: u64,
}

impl PendingInputs<'_> {
    pub(crate) fn check(self, current: impl Fn() -> u64) -> Result<(), Error> {
        if current() != self.sequence { return Err(Error::Stale); }
        if let Some(probe) = self.probe {
            probe.recheck_stamps_parallel(self.workspace, self.sequence, current)?;
        }
        Ok(())
    }
}

fn folder_of(c: &CrateInfo) -> &str { c.root_path().rfind(['/', '\\']).map_or("", |end| &c.root_path()[..end]) }

/// Only a path that is not there is a negative probe.
fn absent<T>(read: io::Result<T>) -> Result<Option<T>, Error> {
    match read {
        Ok(found) => Ok(Some(found)),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(None),
        Err(_) => Err(Error::Storage),
    }
}

impl AppRecipe {
    /// Settle the declarations first (`settle_declarations`). Their constants can
    /// read further late inputs, which the recipe has to hold.
    pub fn of_program(prog: &Program, facts: &GraphFacts) -> Result<Self, Error> { Self::after(prog, facts, None) }

    /// `of_program` with what was read of the same program `ahead`.
    pub(super) fn after(prog: &Program, facts: &GraphFacts, ahead: Option<&InputsAhead>) -> Result<Self, Error> {
        if let Some(error) = facts.input_error { return Err(error); }
        let inputs = Inputs::new(prog);
        let ahead = ahead.filter(|_| inputs.overlaid.is_empty() && !vfs::recording());
        if let Some(ahead) = ahead {
            inputs.read.borrow_mut().extend(ahead.read.iter().map(|(name, found)| (name.clone(), Ok(*found))));
        }
        let anchors = &inputs.anchors;
        // The interfaces read the Program alone, so they are stated beside the measured inputs.
        let (crates, interfaces) = crate::pool::scope(|scope| {
            let interfaces = scope.spawn(|| ahead.map_or_else(|| inputs_interfaces(prog, anchors), |ahead| ahead.interfaces.clone()));
            let crates = Self::measured_crates(&inputs, facts);
            (crates, interfaces.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
        });
        let graph = crate::crate_image::GraphRecipe::new(&prog.load_recipe);
        let order = FrontOrder { set: graph.set, identity: graph.identity, common: facts.common };
        let recipe = Self { root: facts.root, crates: crates?, order, provided_host: facts.provided_host.clone(), interfaces };
        recipe.validate()?;
        Ok(recipe)
    }

    /// Every crate of the program with the content of each input it has read.
    fn measured_crates(inputs: &Inputs<'_>, facts: &GraphFacts) -> Result<Vec<PreCrate>, Error> {
        let prog = inputs.prog;
        let number = |k: usize| u32::try_from(k).map_err(|_| Error::Overflow);
        let ids = crate_logical_ids(prog, &inputs.anchors).map_err(|_| Error::DuplicateKey)?;
        let mut crates: Vec<PreCrate> = Vec::with_capacity(ids.len());
        let graph_inputs: Vec<_> = facts.inputs.iter().map(|(owner, raw)| {
            let mut input = raw.clone();
            if !input.kind.is_environment() { input.name = inputs.name(&normalize_path(&input.name)); }
            (*owner, raw, input)
        }).collect();
        if graph_inputs.last().is_some_and(|(k, ..)| *k as usize >= ids.len()) { return Err(Error::Corrupt("graph input crate")); }
        let observed = inputs.observed(graph_inputs.iter().map(|(_, _, input)| input))?;
        let mut graph_inputs = graph_inputs.into_iter().peekable();
        for (k, (probes, late)) in observed.into_iter().enumerate() {
            let c = &prog.crates[k];
            let named = |&(alias, d): &(_, u32)| (prog.syms.str(alias).to_owned(), prog.syms.str(prog.crates[d as usize].name).to_owned());
            let deps: Vec<_> = c.deps.iter().map(named).collect();
            let mut image_deps = Vec::new();
            for &(_, d) in &c.deps { if d as usize != k && !image_deps.contains(&d) { image_deps.push(d); } }
            let mut krate = PreCrate {
                id: CrateIdentity { logical: ids[k].0, revision: Digest32::ZERO }, name: prog.syms.str(c.name).into(),
                root: inputs.name(c.root_path()), edition: c.edition, cfg: c.cfg.set.iter().cloned().collect(),
                image_dep_names: prog.front_dep_names.get(k).filter(|d| !d.is_empty()).cloned().unwrap_or_else(|| deps.clone()),
                deps, proc_macro: c.proc_macro, is_bin: c.is_bin, harness: c.harness, image_deps,
                script: facts.scripts.get(&number(k)?).cloned().unwrap_or_default(), probes, late,
            };
            if let Some(dir) = c.env().and_then(|e| e.get("OUT_DIR")).filter(|d| !d.is_empty()) {
                inputs.out_dir(dir, &mut krate)?;
            }
            while let Some((_, raw, input)) = graph_inputs.next_if(|(owner, ..)| *owner as usize == k) {
                if input.kind == InputKind::Directory && krate.probes.contains_key(&input) { continue; }
                let observed = if let Some(&expected) = facts.macro_reads.get(raw) {
                    let (content, hash) = inputs.late(k, &input)?;
                    if hash != expected { return Err(Error::Stale); }
                    content
                } else { inputs.probe(k, &input)? };
                if krate.probes.insert(input, observed).is_some_and(|prior| prior != observed) { return Err(Error::Stale); }
            }
            krate.revise(&crates)?;
            crates.push(krate);
        }
        Ok(crates)
    }

    /// Take over what each crate's constants read when its base was written. A base stays only
    /// if each of those inputs still has its content, every read seen here is among them and the
    /// crate gets the base's identity. Returns the crates that lose theirs. One pass in crate
    /// order: a crate's dependencies are final before it.
    pub(super) fn adopt_late(&mut self, prog: &Program, base: &mut [Option<super::base::BaseCrate>]) -> Result<BTreeSet<u32>, Error> {
        if base.len() != self.crates.len() { return Err(Error::Corrupt("crate bases")); }
        let mut inputs = None;
        let mut moved = vec![false; base.len()];
        let mut lost = BTreeSet::new();
        for (k, slot) in base.iter_mut().enumerate() {
            let (earlier, rest) = self.crates.split_at_mut(k);
            let c = &mut rest[0];
            let id = c.id;
            if c.image_deps.iter().any(|&d| moved.get(d as usize) == Some(&true)) { c.revise(earlier)?; }
            if let Some(b) = slot {
                if c.late != b.late && c.late.iter().all(|(input, proof)| b.late.get(input) == Some(proof)) {
                    let inputs = inputs.get_or_insert_with(|| Inputs::new(prog));
                    let mut same = true;
                    for (input, proof) in &b.late {
                        same = inputs.late(k, &input.input)? == (proof.content, proof.ledger_hash);
                        if !same { break; }
                    }
                    if same {
                        let own = std::mem::replace(&mut c.late, b.late.clone());
                        c.revise(earlier)?;
                        if c.id != b.id { c.late = own; c.revise(earlier)?; }
                    }
                }
                if c.id != b.id || c.late != b.late {
                    *slot = None;
                    lost.insert(k as u32);
                }
            }
            moved[k] = c.id != id;
        }
        Ok(lost)
    }

    /// Whether the recipe holds every late read the Program has made by now.
    pub(crate) fn has_late_reads(&self, prog: &Program) -> Result<bool, Error> {
        let inputs = Inputs::new(prog);
        let ledger = LateLedger::of(prog, &inputs.nodes);
        if ledger.reads.len() != self.crates.len() { return Ok(false); }
        for ((c, reads), sources) in self.crates.iter().zip(ledger.reads).zip(ledger.sources) {
            for (kind, name, hash) in reads {
                if c.late.get(&inputs.read_key(kind, name)?).is_none_or(|proof| proof.ledger_hash != hash) { return Ok(false); }
            }
            for path in sources {
                if !c.late.contains_key(&inputs.source_key(&path)) { return Ok(false); }
            }
        }
        Ok(true)
    }

    /// Revalidate only reads made by the private collection. Skipped files
    /// are not reads. The file manifest separately proves each source revision.
    pub(super) fn check_demand_inputs(&self, prog: &Program, crates: &[u32]) -> Result<(), Error> {
        let inputs = Inputs::new(prog);
        for (i, reads) in LateLedger::of(prog, &inputs.nodes).reads.into_iter().enumerate() {
            let c = &self.crates[crates[i] as usize];
            for (kind, name, hash) in reads {
                let key = inputs.read_key(kind, name)?;
                let proof = c.late.get(&key).ok_or(Error::Stale)?;
                if proof.ledger_hash != hash || inputs.late(i, &key.input)? != (proof.content, hash) {
                    return Err(Error::Stale);
                }
            }
        }
        // A module probe can be owned by a different crate sharing the
        // directory. The source path is absolute or anchored in both cases.
        for (path, found) in &prog.module_probes {
            let key = Input { kind: InputKind::Module, name: inputs.name(path) };
            if !self.crates.iter().any(|c| c.probes.get(&key).is_some_and(|p| p.is_some() == *found)) {
                return Err(Error::Stale);
            }
        }
        Ok(())
    }

    /// Whether the recipe still states every input of the Program, and each one
    /// still has its recorded content. An input read since the recipe was made
    /// fails as a changed one does.
    pub fn certify(&self, prog: &Program) -> Result<(), Error> {
        self.certify_inputs(Inputs::new(prog))
    }

    /// Compare the Program and its current ledgers here. The check of
    /// the desktop recorder's own probe can run later, off the owner.
    /// An overlay needs the Program's own sources during this pass.
    pub(crate) fn prepare_inputs<'a>(&self, prog: &Program, probe: &'a probe::ProbeIndex, workspace: &'a str,
        source: relax_pool_wire::SourceFence, current: impl Fn() -> u64) -> Result<PendingInputs<'a>, Error> {
        if probe.seal.source_seal != source.seal || current() != source.sequence { return Err(Error::Stale); }
        let mut inputs = Inputs::new(prog);
        let probe = inputs.overlaid.is_empty().then_some(probe);
        inputs.probed = probe.map(|index| index.files.as_slice());
        self.certify_inputs(inputs)?;
        if current() != source.sequence { return Err(Error::Stale); }
        Ok(PendingInputs { probe, workspace, sequence: source.sequence })
    }

    fn certify_inputs(&self, inputs: Inputs<'_>) -> Result<(), Error> {
        self.validate()?;
        let prog = inputs.prog;
        let ids = crate_logical_ids(prog, &inputs.anchors).map_err(|_| Error::DuplicateKey)?;
        if ids.len() != self.crates.len() || ids.iter().zip(&self.crates).any(|(id, c)| id.0 != c.id.logical) {
            return Err(Error::Incompatible);
        }
        let observed = inputs.observed(self.crates.iter().flat_map(|c| c.probes.keys()))?;
        for ((probes, late), c) in observed.iter().zip(&self.crates) {
            if probes.iter().any(|(input, content)| c.probes.get(input) != Some(content))
                || late.iter().any(|(input, proof)| c.late.get(input) != Some(proof)) { return Err(Error::Stale); }
        }
        self.check_inputs(|k, input| inputs.probe(k, input), |k, input| inputs.late(k, &input.input))
    }
}

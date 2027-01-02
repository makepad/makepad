//! Portable pool keys. Graph slots and definition numbers are lookup handles only.
//! The front's node indexes the live resolver. The wire commits to its full inputs,
//! including the original order of extern edges, with independent SHA-256 domains.
#![forbid(unsafe_code)]

use crate::crates::{CrateEnv, CrateNode};
use crate::dirs::Anchors;
use crate::program::{DefId, DefKind, Program, NO_DEF};
use relax_pool_wire::{Digest32, recipe::{AppKey, AppSeal}};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct CrateLogicalId(pub Digest32);
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct CrateRevId(pub Digest32);
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AbiId(pub Digest32);

fn sha(bytes: &[u8]) -> Digest32 {
    super::pool_pack::digest(bytes)
}

struct Fields(Vec<u8>);

impl Fields {
    fn new(domain: &str) -> Self {
        let mut out = Self(Vec::new());
        out.put(0, domain.as_bytes());
        out
    }

    fn put(&mut self, tag: u8, value: &[u8]) {
        self.0.reserve(9 + value.len());
        self.0.push(tag);
        self.0.extend_from_slice(&(value.len() as u64).to_le_bytes());
        self.0.extend_from_slice(value);
    }

    fn set(&mut self, tag: u8, values: &[String]) {
        let mut values: Vec<_> = values.iter().map(String::as_bytes).collect();
        values.sort_unstable();
        values.dedup();
        for v in values { self.put(tag, v); }
    }

    fn finish(self) -> Digest32 { sha(&self.0) }
}

fn path_key(anchors: &Anchors, path: &str) -> String {
    let path = crate::vfs::normalize_path(path);
    if let Some(key) = anchors.anchored(&path) { return key; }
    // A source outside all known roots cannot be relocated by basename.
    if path.starts_with('/') || path.as_bytes().get(1) == Some(&b':') {
        return format!("\0external\0{:?}", sha(path.as_bytes()));
    }
    format!("\0relative\0{path}")
}

pub struct Node {
    pub logical: CrateLogicalId,
    pub env: Arc<CrateEnv>,
    deps: Vec<CrateLogicalId>,
}

impl Node {
    pub fn graph(g: &crate::unitgraph::Graph, cfgs: &[crate::cfg::CfgSet], order: &[usize]) -> Result<Vec<Self>, String> {
        let envs = g.crate_envs(cfgs, &crate::crates::config_env())?;
        Self::from_envs(g, cfgs, order, envs)
    }

    pub(crate) fn from_envs(g: &crate::unitgraph::Graph, cfgs: &[crate::cfg::CfgSet], order: &[usize],
        envs: Vec<Arc<CrateEnv>>) -> Result<Vec<Self>, String> {
        if g.root >= g.crates.len() || g.pkg.len() != g.crates.len() || cfgs.len() != g.crates.len() || g.env.len() != g.crates.len() {
            return Err("incomplete package graph".into());
        }
        let mut nodes = g.crate_nodes(cfgs);
        for (n, c) in nodes.iter_mut().zip(&g.crates) { n.host = c.host_only; }
        Self::resolve(&nodes, envs, order, &Anchors::current(""), Some(g))
    }

    pub fn from_nodes(nodes: &[CrateNode<'_>], config: &[(String, String)], order: &[usize], anchors: &Anchors) -> Result<Vec<Self>, String> {
        Self::resolve(nodes, crate::crates::crate_envs(nodes, config)?, order, anchors, None)
    }

    /// The caller supplies dependency order, independent of the graph's storage order.
    fn resolve(nodes: &[CrateNode<'_>], envs: Vec<Arc<CrateEnv>>, order: &[usize], anchors: &Anchors,
        graph: Option<&crate::unitgraph::Graph>) -> Result<Vec<Self>, String> {
        if order.len() != nodes.len() || envs.len() != nodes.len() { return Err("incomplete crate graph".into()); }
        let mut out: Vec<Option<Self>> = (0..nodes.len()).map(|_| None).collect();
        let mut runtime = HashMap::new();
        for &i in order {
            let n = nodes.get(i).ok_or("missing crate")?;
            if out[i].is_some() || n.root.is_empty() || n.name.is_empty() { return Err("duplicate or unresolved crate".into()); }
            let env = envs[i].clone();
            let mut h = Fields::new("relax-crate-node-v1");
            h.put(1, n.name.as_bytes());
            h.put(2, n.version.as_bytes());
            h.put(3, &[n.registry as u8, n.proc_macro as u8, n.bin as u8, n.harness as u8, n.host as u8]);
            h.put(4, path_key(anchors, n.root).as_bytes());
            h.put(5, &n.edition.to_le_bytes());
            h.set(6, n.features);
            h.set(7, n.cfg);
            // CrateEnv resolves first-wins and config fill-in before it sorts.
            // Values (including observable CARGO_* paths) never enter a wire record.
            for (key, value) in env.vars() {
                h.put(8, key.as_bytes());
                h.put(9, &sha(value.as_bytes()).0);
            }
            let mut aliases = HashMap::new();
            let mut deps = Vec::with_capacity(n.deps.len());
            for (d, alias) in n.deps {
                let dep = out.get(*d).and_then(Option::as_ref).ok_or("missing, cyclic or unordered crate dependency")?.logical;
                if !alias.is_empty() && aliases.insert(alias, dep).is_some_and(|old| old != dep) {
                    return Err(format!("ambiguous extern alias {alias}"));
                }
                h.put(10, alias.as_bytes());
                h.put(11, &dep.0.0);
                deps.push(dep);
            }
            if let Some(g) = graph {
                let (dir, package, version) = &g.pkg[i];
                h.put(12, package.as_bytes());
                h.put(13, version.as_bytes());
                h.put(14, path_key(anchors, dir).as_bytes());
                h.put(15, &[g.crates[i].build_script as u8]);
            }
            let logical = CrateLogicalId(h.finish());
            if runtime.insert(env.node(), logical).is_some_and(|prev| prev != logical) {
                return Err("ambiguous runtime crate node".into());
            }
            out[i] = Some(Self { logical, env, deps });
        }
        Ok(out.into_iter().flatten().collect())
    }

    pub fn revision(&self, inputs: &Inputs, front: &[u8], deps: &[(CrateLogicalId, CrateRevId)]) -> Result<CrateRevId, String> {
        if !self.deps.iter().copied().eq(deps.iter().map(|d| d.0)) { return Err("unresolved dependency revision".into()); }
        if !inputs.tracked(self.env.node()) { return Err("untracked or inconsistent input".into()); }
        let mut h = Fields::new("relax-crate-rev-v1");
        h.put(1, &self.logical.0.0);
        h.put(2, front);
        for ((kind, name), value) in &inputs.reads {
            h.put(3, &[*kind, value.is_some() as u8]);
            h.put(4, name.as_bytes());
            if let Some(digest) = value { h.put(5, &digest.0); }
        }
        for (_, rev) in deps { h.put(6, &rev.0.0); }
        Ok(CrateRevId(h.finish()))
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Input { Authored = 1, Generated, Module, Skipped, Include, Macro, Build, Overlay }

/// One immutable snapshot per subject. Missing and present-empty are distinct.
/// Macro/build subjects include their stable site or output ordinal.
#[derive(Default)]
pub struct Inputs {
    reads: BTreeMap<(u8, String), Option<Digest32>>,
    producer: Option<u128>,
    untracked: bool,
}

impl Inputs {
    pub fn file(&mut self, anchors: &Anchors, kind: Input, path: &str, bytes: Option<&[u8]>) {
        self.record(kind as u8, path_key(anchors, path), bytes);
    }

    fn record(&mut self, kind: u8, name: String, bytes: Option<&[u8]>) {
        let digest = bytes.map(sha);
        if self.reads.insert((kind, name), digest).is_some_and(|old| old != digest) { self.untracked = true; }
    }

    pub fn untracked(&mut self) { self.untracked = true; }

    /// Whether these are all the known reads of node `producer`, each as it was read.
    pub(crate) fn tracked(&self, producer: u128) -> bool {
        !self.untracked && self.producer.is_none_or(|id| id == producer)
    }

    /// Whether what `self` has of a loaded crate still holds in `now`. The crate reads more as
    /// its bodies expand on demand, so `now` may have reads that `self` does not.
    pub(crate) fn holds_in(&self, now: &Inputs) -> bool {
        self.reads.iter().all(|(subject, was)| now.reads.get(subject).is_none_or(|value| value == was))
    }

    /// Re-read in the producing context. The session hash is only a comparison
    /// against expansion, never the persisted content digest.
    pub fn late(&mut self, anchors: &Anchors, env: &CrateEnv, kind: u8, name: &str, expected: u128) {
        use crate::sip::{late_base, late_hash, LATE_FILE, LATE_ENV, LATE_CONFIG_ENV};
        if self.producer.replace(env.node()).is_some_and(|id| id != env.node()) { return self.untracked(); }
        let key = match late_base(kind) {
            LATE_FILE => path_key(anchors, name),
            LATE_ENV | LATE_CONFIG_ENV => name.to_owned(),
            _ => return self.untracked(),
        };
        let value = crate::crates::late_value_in(Some(env), env.name(), kind, name);
        if late_hash(value.as_deref()) != expected { return self.untracked(); }
        self.record(kind | 0x10, key, value.as_deref());
    }
}

impl AbiId {
    pub fn new(target: &[u8], runtime_contract: &[u8], semantic_options: &[u8]) -> Self {
        let mut h = Fields::new("relax-abi-v1");
        h.put(1, target);
        h.put(2, runtime_contract);
        h.put(3, semantic_options);
        Self(h.finish())
    }
}

pub fn app_key(binary: &str, triple: &str, profile: &str) -> AppKey {
    AppKey { app_id_digest: sha(binary.as_bytes()), target_triple_digest: sha(triple.as_bytes()), profile_digest: sha(profile.as_bytes()) }
}

pub struct Launch<'a> {
    pub entry: &'a [u8],
    pub mode: &'a [u8],
    pub allocator: &'a [u8],
    pub host: &'a [u8],
    pub std: &'a [u8],
    pub codegen: &'a [u8],
    pub build_env: &'a [u8],
    pub feature_flags: u64,
    pub profile_flags: u64,
}

impl Launch<'_> {
    /// The selected root commits transitively to the ordered dependency revisions.
    pub fn seal(&self, key: AppKey, root: CrateRevId, abi: AbiId) -> AppSeal {
        let mut h = Fields::new("relax-app-v1");
        h.put(1, &key.app_id_digest.0);
        h.put(2, self.entry);
        h.put(3, &root.0.0);
        h.put(4, &abi.0.0);
        h.put(5, self.host);
        h.put(6, self.mode);
        h.put(7, self.allocator);
        AppSeal { key, source_seal: h.finish(), std_digest: sha(self.std), abi: abi.0,
            codegen_id: sha(self.codegen), host_provided_abi: sha(self.host), feature_flags: self.feature_flags,
            profile_flags: self.profile_flags, build_env_digest: sha(self.build_env) }
    }
}

/// The dictionary stores the path itself. A digest accelerates lookups but is
/// insufficient to reverse a definition or settle ambiguous generated siblings.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct DefPathId(std::sync::Arc<[u8]>);

fn kind_tag(kind: DefKind) -> [u8; 2] {
    use DefKind::*;
    // Namespace, then kind within that namespace.
    match kind {
        Mod => [1, 1], Struct => [1, 2], Union => [1, 3], Enum => [1, 4], Trait => [1, 5],
        TypeAlias => [1, 6], AssocTy => [1, 7], ForeignTy => [1, 8], OpaqueTy => [1, 9],
        Prim(_) => [1, 10], Variant => [1, 11],
        Fn => [2, 1], Const => [2, 2], Static => [2, 3], AssocFn => [2, 4], AssocConst => [2, 5],
        ForeignFn => [2, 6], ForeignStatic => [2, 7], AnonConst => [2, 8], Closure => [2, 9],
        Field => [2, 10], MacroRules => [3, 1], Impl => [4, 1],
    }
}

/// The same collection serves both directions of offline binding. The
/// compiler can open bodies during the walk, but item order stays fixed.
pub(super) struct DefPathIndex {
    places: crate::stable::BlockPlaces,
    files: Vec<String>,
    /// The reverse directory and the recorder share the same path allocations.
    paths: Vec<Option<DefPathId>>,
    /// The reverse directory, made ahead of the binder that takes it.
    ahead: Option<DefPaths>,
}

impl DefPathIndex {
    pub(super) fn new(prog: &Program, anchors: &Anchors) -> Self {
        Self { places: crate::stable::BlockPlaces::new(prog), paths: Vec::new(), ahead: None,
            files: prog.file_paths.iter().map(|p| path_key(anchors, p)).collect() }
    }

    /// An index whose collected definitions are already reversed.
    pub(super) fn reversed(prog: &Program, anchors: &Anchors, crates: &[CrateLogicalId]) -> Result<Self, String> {
        let mut index = Self::new(prog, anchors);
        index.ahead = Some(index.reverse_collected(prog, crates)?);
        Ok(index)
    }

    pub(super) fn reverse(&mut self, prog: &Program, crates: &[CrateLogicalId]) -> Result<DefPaths, String> {
        let mut paths = match self.ahead.take() {
            Some(paths) => paths,
            None => self.reverse_collected(prog, crates)?,
        };
        // Bodies can open until the binder starts.
        for (d, _) in prog.opened_body_defs() {
            let Some(&krate) = crates.get(prog.def(d).krate as usize) else { continue };
            if let Ok(key) = self.path(prog, krate, d) { let _ = paths.bind(key, d); }
        }
        Ok(paths)
    }

    fn reverse_collected(&mut self, prog: &Program, crates: &[CrateLogicalId]) -> Result<DefPaths, String> {
        let path = |d: DefId| self.path(prog, *crates.get(prog.def(d).krate as usize)?, d).ok();
        let mut keys = vec![None; prog.defs.len()];
        let mut shards = vec![0u8; keys.len()];
        let per = keys.len().div_ceil(super::image_workers().max(1)).max(2048);
        let write = |first: usize, rows: &mut [Option<DefPathId>], shards: &mut [u8]| {
            let _slot = crate::zone_alloc::slots();
            for (i, (dst, shard)) in rows.iter_mut().zip(shards).enumerate() {
                *dst = path(DefId((first + i) as u32));
                if let Some(key) = dst { *shard = DefPaths::shard(&key.0) as u8; }
            }
        };
        let mut paths = DefPaths::default();
        crate::pool::scope(|scope| {
            let mut chunks = keys.chunks_mut(per).zip(shards.chunks_mut(per));
            let Some(first) = chunks.next() else { return Ok::<_, String>(()) };
            let write = &write;
            let jobs: Vec<_> = chunks.enumerate().map(|(i, (rows, shards))| scope.spawn(move || write((i + 1) * per, rows, shards))).collect();
            write(0, first.0, first.1);
            for job in jobs { job.join().map_err(|_| "definition path worker failed")?; }
            Ok(())
        })?;
        // A collision permanently marks just this path unresolvable.
        let bind = |of: usize, shard: &mut crate::fxhash::HashMap<_, _>| {
            let _slot = crate::zone_alloc::slots();
            shard.reserve(keys.len() / DefPaths::SHARDS);
            for (i, key) in keys.iter().enumerate().filter(|&(i, _)| usize::from(shards[i]) == of) {
                if let Some(key) = key { let _ = DefPaths::bind_in(shard, key.clone(), DefId(i as u32)); }
            }
        };
        let per = DefPaths::SHARDS.div_ceil(super::image_workers().clamp(1, DefPaths::SHARDS));
        crate::pool::scope(|scope| {
            for (i, part) in paths.0.chunks_mut(per).enumerate() {
                let bind = &bind;
                scope.spawn(move || for (j, shard) in part.iter_mut().enumerate() { bind(i * per + j, shard) });
            }
        });
        self.paths = keys;
        Ok(paths)
    }

    pub(super) fn path(&self, prog: &Program, logical: CrateLogicalId, d: DefId) -> Result<DefPathId, String> {
        if let Some(Some(key)) = self.paths.get(d.0 as usize) {
            if DefPathId::namespace(key.bytes()) == Some(logical.0) { return Ok(key.clone()); }
        }
        DefPathId::encode(prog, logical, d, |id| {
            Some((self.files.get(prog.def(id).file as usize)?, self.places.get(prog, id)))
        })
    }
}

impl DefPathId {
    /// Read the namespace of an encoded definition without resolving any local indices.
    pub(super) fn namespace(bytes: &[u8]) -> Option<Digest32> {
        let mut r = relax_pool_wire::WireReader::new(bytes);
        let domain = b"relax-def-path-v1";
        if r.u8().ok()? != 0 || r.u64().ok()? != domain.len() as u64
            || r.take(domain.len()).ok()? != domain || r.u8().ok()? != 1 || r.u64().ok()? != 32 { return None; }
        Some(Digest32(r.array().ok()?))
    }

    pub(crate) fn shared_bytes(&self) -> std::sync::Arc<[u8]> { self.0.clone() }
    pub fn bytes(&self) -> &[u8] { &self.0 }
    pub fn digest(&self) -> Digest32 { sha(&self.0) }

    pub fn of(prog: &Program, logical: CrateLogicalId, d: DefId, anchors: &Anchors) -> Result<Self, String> {
        Self::encode(prog, logical, d, |id| {
            let path = prog.file_paths.get(prog.def(id).file as usize)?;
            Some((path_key(anchors, path), crate::stable::block_place(prog, id)))
        })
    }

    /// Bulk paths share the file keys and the block order of one collection.
    pub(crate) fn batch<'p>(prog: &'p Program, anchors: &Anchors)
        -> impl Fn(CrateLogicalId, DefId) -> Result<Self, String> + 'p {
        let index = DefPathIndex::new(prog, anchors);
        move |logical, d| index.path(prog, logical, d)
    }

    /// An append indexes only files its paths visit, including earlier
    /// parents. A whole collection still gets one pass over item_defs.
    pub(crate) fn batch_for<'p>(prog: &'p Program, anchors: &'p Anchors, count: usize)
        -> impl Fn(CrateLogicalId, DefId) -> Result<Self, String> + 'p {
        let all = (count >= prog.defs.len()).then(|| Self::batch(prog, anchors));
        let mut sparse = Vec::new();
        if all.is_none() {
            sparse.resize_with(prog.files.len().min(prog.file_paths.len()), std::sync::OnceLock::new);
        }
        move |logical, d| {
            if let Some(encode) = &all { return encode(logical, d); }
            Self::encode(prog, logical, d, |id| {
                let file = prog.def(id).file;
                let (path, places) = sparse.get(file as usize)?.get_or_init(|| {
                    Box::new((path_key(anchors, &prog.file_paths[file as usize]), crate::stable::BlockPlaces::for_file(prog, file)))
                }).as_ref();
                Some((path, places.get(prog, id)))
            })
        }
    }

    fn encode<S: AsRef<str>>(prog: &Program, logical: CrateLogicalId, d: DefId,
        place: impl Fn(DefId) -> Option<(S, (Option<DefId>, u32))>) -> Result<Self, String> {
        if !prog.has_def(d) { return Err("unresolved definition".into()); }
        let krate = prog.def(d).krate;
        let mut path = Fields::new("relax-def-path-v1");
        path.put(1, &logical.0.0);
        // Each definition has at most one next owner. Brent's doubling
        // checkpoint detects cycles without a hash table per short path.
        let (mut cur, mut checkpoint, mut depth) = (d, NO_DEF, 0usize);
        while cur != NO_DEF {
            if !prog.has_def(cur) || cur == checkpoint { return Err("missing or cyclic definition owner".into()); }
            depth += 1;
            if depth.is_power_of_two() { checkpoint = cur; }
            let def = prog.def(cur);
            if def.krate != krate { return Err("definition owner in another crate".into()); }
            path.put(2, &kind_tag(def.kind));
            if def.kind != DefKind::Impl { path.put(3, prog.syms.str(def.name).as_bytes()); }
            if cur.is_body_local() {
                path.put(4, &(cur.body_ord() as u64).to_le_bytes());
                cur = cur.body_owner();
                continue;
            }
            if def.kind == DefKind::Impl {
                // Full self/trait header, including arguments, and the ordinal of
                // repeated headers in expansion order. No impl-table index.
                let f = prog.files.get(def.file as usize).ok_or("missing impl file")?;
                let (_, twin) = f.impl_head(def.item).ok_or("unresolved impl")?;
                let item = f.ast.item(def.item);
                let imp = f.ast.as_impl(&item.kind).ok_or("missing impl header")?;
                let end = f.ast.list(imp.items).first().map_or(item.hi, |&i| f.ast.item(i).lo.min(item.hi));
                // Keep token boundaries and whitespace inside literal arguments.
                path.put(5, f.bytes(item.lo, end.max(item.lo)));
                path.put(6, &twin.to_le_bytes());
            }
            if def.parent != NO_DEF && (def.kind == DefKind::Impl || crate::stable::ident_has_place(prog, cur)) {
                let (key, (owner, ord)) = place(cur).ok_or("missing definition file")?;
                path.put(7, key.as_ref().as_bytes());
                path.put(8, &ord.to_le_bytes());
                if let Some(owner) = owner {
                    path.put(9, b"block");
                    // The ordinal counts siblings under this lexical parent:
                    // a closure, or a named const when a macro repeats an
                    // entire block under two of them.
                    if !prog.has_def(def.parent) { return Err("missing definition parent".into()); }
                    cur = if def.parent != owner && prog.def(def.parent).kind != DefKind::Mod { def.parent } else { owner };
                    continue;
                }
            }
            cur = def.parent;
        }
        Ok(Self(path.0.into()))
    }
}

/// Reverse binding is local to one validated program. An ambiguous entry stays
/// ambiguous even when a third candidate arrives.
#[derive(Default)]
pub struct DefPaths([crate::fxhash::HashMap<DefPathId, Option<DefId>>; DefPaths::SHARDS]);

impl DefPaths {
    const SHARDS: usize = 16;

    fn shard(bytes: &[u8]) -> usize {
        let mut h = crate::fxhash::FxHasher::default();
        std::hash::Hasher::write(&mut h, bytes);
        // the maps index by the low bits and tag by the top ones
        (std::hash::Hasher::finish(&h) >> 32) as usize % Self::SHARDS
    }

    pub fn bind(&mut self, path: DefPathId, def: DefId) -> Result<(), String> {
        Self::bind_in(&mut self.0[Self::shard(&path.0)], path, def)
    }

    fn bind_in(shard: &mut crate::fxhash::HashMap<DefPathId, Option<DefId>>, path: DefPathId, def: DefId) -> Result<(), String> {
        let old = shard.entry(path).or_insert(Some(def));
        if def == NO_DEF || *old != Some(def) {
            *old = None;
            return Err("ambiguous definition binding".into());
        }
        Ok(())
    }

    pub(super) fn shared(&self, bytes: &[u8]) -> Option<std::sync::Arc<[u8]>> {
        Some(self.0[Self::shard(bytes)].get_key_value(bytes)?.0.shared_bytes())
    }

    pub fn resolve(&self, bytes: &[u8]) -> Option<DefId> {
        self.0[Self::shard(bytes)].get(bytes).copied().flatten()
    }
}

impl std::borrow::Borrow<[u8]> for DefPathId {
    fn borrow(&self) -> &[u8] { &self.0 }
}

/// Compare complete observations in canonical order, including multiplicity.
#[derive(PartialEq, Eq, Debug)]
pub struct Shadow {
    pub crates: Vec<(CrateLogicalId, CrateRevId)>,
    pub definitions: Vec<DefPathId>,
    pub seal: AppSeal,
}

impl Shadow {
    pub fn equivalent(mut self, mut other: Self) -> bool {
        for s in [&mut self, &mut other] {
            s.crates.sort_unstable();
            s.definitions.sort_unstable();
        }
        self == other
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crates::crate_envs;

    #[test]
    fn shared_type_paths_preserve_symbol_and_wire_bytes() {
        use super::super::pool_symbols::{Node, SymArena, TyBytes};
        let path = DefPathId(vec![7; 160].into());
        let mut paths = DefPaths::default();
        paths.bind(path.clone(), DefId(1)).unwrap();
        let mut bytes = super::super::E(Vec::new());
        bytes.u8(7);
        bytes.u32(3);
        for _ in 0..2 {
            bytes.u8(27);
            bytes.bytes(&path.0);
        }
        bytes.u8(1);
        let node = Node::DropGlue { ty: TyBytes(bytes.0.into()) };
        let mut arena = SymArena::new();
        let krate = Digest32([3; 32]);
        let r = arena.intern(krate, node.clone()).unwrap();
        let mut nested = super::super::E(Vec::new());
        nested.u8(9);
        nested.u8(27);
        nested.bytes(&path.0);
        let mut incomplete = nested.0.clone();
        incomplete.push(0);
        arena.intern(krate, Node::CloneGlue { ty: TyBytes(incomplete.into()) }).unwrap();
        let other = Node::DropGlue { ty: TyBytes(nested.0.into()) };
        let other_ref = arena.intern(krate, other.clone()).unwrap();
        let before = (arena.encode_dict(), arena.expanded(r));
        let refs = std::sync::Arc::strong_count(&path.0);
        arena.compact_types(0, &paths);
        assert_eq!(std::sync::Arc::strong_count(&path.0), refs + 3);
        assert_eq!((arena.encode_dict(), arena.expanded(r)), before);
        assert_eq!(arena.intern(krate, node).unwrap(), r);
        assert_eq!(arena.intern(krate, other).unwrap(), other_ref);
    }

    fn spec<'a>(name: &'a str, deps: &'a [(usize, String)]) -> CrateNode<'a> {
        CrateNode { name, version: "1", registry: false, root: "src/lib.rs", edition: 2021,
            proc_macro: false, bin: false, harness: false, host: false, features: &[], cfg: &[], env: &[], deps }
    }

    fn resolve(nodes: &[CrateNode<'_>], order: &[usize]) -> Result<Vec<Node>, String> {
        Node::from_nodes(nodes, &[], order, &Anchors::current(""))
    }

    fn launch() -> Launch<'static> {
        Launch { entry: b"main", mode: b"run", allocator: b"default", host: b"host", std: b"std",
            codegen: b"codegen", build_env: b"build", feature_flags: 0, profile_flags: 0 }
    }

    fn shadow(reverse: bool) -> Shadow {
        let edges = [(usize::from(reverse), "extern_name".into())];
        let mut graph = [spec("dep", &[]), spec("app", &edges)];
        let mut order = [0, 1];
        if reverse { graph.reverse(); order.reverse(); }
        let nodes = resolve(&graph, &order).unwrap();
        let dep = &nodes[order[0]];
        let root = &nodes[order[1]];
        let anchors = Anchors::current("");
        let mut inputs = Inputs::default();
        inputs.file(&anchors, Input::Authored, "src/lib.rs", Some(b"pub struct T;"));
        let dep_rev = dep.revision(&inputs, b"front", &[]).unwrap();
        let root_rev = root.revision(&inputs, b"front", &[(dep.logical, dep_rev)]).unwrap();
        let session = Arc::new(crate::Session::default());
        let mut prog = Program::new(&session);
        let mut definitions = Vec::new();
        let mut paths = DefPaths::default();
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let source = b"pub struct T; impl T { fn f() {} } impl T { fn g() {} }
            pub fn callbacks() {
                let _a = || { static ITEM: u8 = 1; &ITEM };
                let _b = || { static ITEM: u8 = 2; &ITEM };
                const A: () = { fn get() { static VAL: u8 = 1; } };
                const B: () = { fn get() { static VAL: u8 = 2; } };
            }
            pub fn other_callbacks() {
                const A: () = { fn get() { static VAL: u8 = 3; } };
                const B: () = { fn get() { static VAL: u8 = 4; } };
            }";
        prog.sources = Arc::new(prog.sources.overlay("src/lib.rs", Arc::from(&source[..])));
        for node in &nodes {
            let name = node.env.name();
            prog.set_crate_env(crate::preload::crate_key(name, "src/lib.rs", &cfg), node.env.clone());
            let start = prog.defs.len();
            prog.load_crate(name, "src/lib.rs", 2021, cfg.clone(), vec![]).unwrap();
            let batch = DefPathId::batch(&prog, &anchors);
            let mut statics = 0;
            for index in start..prog.defs.len() {
                let d = DefId(index as u32);
                let path = DefPathId::of(&prog, node.logical, d, &anchors).unwrap();
                assert_eq!(DefPathId::namespace(path.bytes()), Some(node.logical.0));
                assert_eq!(batch(node.logical, d).unwrap(), path);
                if prog.def(d).kind == DefKind::Static { statics += 1; }
                paths.bind(path.clone(), d).unwrap();
                assert_eq!(paths.resolve(path.bytes()), Some(d));
                definitions.push(path);
            }
            assert_eq!(statics, 6);
        }
        let conflict = definitions[0].clone();
        let other = paths.resolve(definitions[1].bytes()).unwrap();
        assert!(paths.bind(conflict.clone(), other).is_err());
        assert_eq!(paths.resolve(conflict.bytes()), None);
        let seal = launch().seal(app_key("app", "target", "dev"), root_rev, AbiId::new(b"target", b"contract", b"semantics"));
        let mut crates = vec![(dep.logical, dep_rev), (root.logical, root_rev)];
        if reverse { crates.reverse(); }
        Shadow { crates, definitions, seal }
    }

    #[test]
    fn permuted_graph_reverses_definitions_and_seals_identically() {
        let a = shadow(false);
        let b = shadow(true);
        let encoded = |seal: &AppSeal| { let mut bytes = vec![]; seal.encode(&mut bytes).unwrap(); bytes };
        assert_eq!(encoded(&a.seal), encoded(&b.seal));
        assert!(a.equivalent(b));
    }

    #[test]
    fn node_dimensions_precedence_and_portable_roots() {
        let id = |edition, cfg: &[String], alias: &str, env: &[(String, String)]| {
            let edges = [(0, alias.into())];
            let graph = [spec("leaf", &[]), CrateNode { edition, cfg, env, ..spec("twin", &edges) }];
            resolve(&graph, &[0, 1]).unwrap()[1].logical
        };
        let a = id(2021, &[], "leaf", &[]);
        assert_ne!(a, id(2024, &[], "leaf", &[]));
        assert_ne!(a, id(2021, &["test".into()], "leaf", &[]));
        assert_ne!(a, id(2021, &[], "other", &[]));
        let one = [("VAR".into(), "".into())];
        let two = [("VAR".into(), "x".into())];
        let b = id(2021, &[], "leaf", &one);
        let c = id(2021, &[], "leaf", &two);
        assert!(a != b && b != c && c != a);
        assert_eq!(b, id(2021, &[], "leaf", &[one[0].clone(), two[0].clone()]));
        let anchored = |ws: &str, cfg: &[String]| {
            let root = format!("{ws}/src/./lib.rs");
            let nodes = [CrateNode { root: &root, cfg, env: &one, ..spec("twin", &[]) }];
            let envs = crate_envs(&nodes, &two).unwrap();
            assert_eq!(envs[0].get("VAR"), Some(""));
            Node::resolve(&nodes, envs, &[0], &Anchors::of(&[("ws", ws)], ""), None).unwrap()[0].logical
        };
        assert_eq!(anchored("/one", &["b".into(), "a".into()]), anchored("/two", &["a".into(), "b".into(), "a".into()]));
    }

    #[test]
    fn same_root_transitive_twins_keep_separate_late_inputs() {
        isolated_test!(same_root_transitive_twins_keep_separate_late_inputs);
        let (a, b) = ([(0, "leaf".into())], [(1, "leaf".into())]);
        let (x, y) = ([(2, "mid".into())], [(3, "mid".into())]);
        let cfg = ["test".into()];
        let nodes = resolve(&[spec("leaf", &[]), CrateNode { cfg: &cfg, ..spec("leaf", &[]) },
            spec("mid", &a), spec("mid", &b), spec("twin", &x), spec("twin", &y)], &[0, 1, 2, 3, 4, 5]).unwrap();
        assert_ne!(nodes[4].logical, nodes[5].logical);
        let kind = crate::sip::LATE_ENV;
        for (i, value) in [(4, None), (5, Some(&b""[..]))] {
            crate::crates::note_late_input_in(Some(&nodes[i].env), "twin", kind, "READ", value);
        }
        for (i, value) in [(4, None), (5, Some(&b""[..]))] {
            assert_eq!(crate::sip::late_inputs_of_node(nodes[i].env.node()), [(kind, "READ".into(), crate::sip::late_hash(value))]);
        }
    }

    #[test]
    fn changes_to_individual_inputs_propagate_to_the_seal() {
        let edge = [(0, "dep".into())];
        let nodes = resolve(&[spec("dep", &[]), spec("app", &edge)], &[0, 1]).unwrap();
        let key = app_key("app", "target", "dev");
        let anchors = Anchors::current("");
        let abi = AbiId::new(b"target", b"runtime", b"options");
        let seal = |inputs: &Inputs, front: &[u8], abi, launch: Launch<'_>| {
            let dep = nodes[0].revision(inputs, front, &[]).unwrap();
            let root = nodes[1].revision(&Inputs::default(), front, &[(nodes[0].logical, dep)]).unwrap();
            launch.seal(key, root, abi)
        };
        let base = Inputs::default();
        let a = seal(&base, b"front", abi, launch());
        for kind in [Input::Authored, Input::Generated, Input::Module, Input::Skipped, Input::Include, Input::Macro, Input::Build, Input::Overlay] {
            let changed = |bytes: Option<&[u8]>| {
                let mut inputs = Inputs::default();
                inputs.file(&anchors, kind, "dir/a", bytes);
                seal(&inputs, b"front", abi, launch())
            };
            assert_ne!(a, changed(None));
            assert_ne!(changed(None), changed(Some(b"")));
            assert_ne!(changed(Some(b"")), changed(Some(b"x")));
        }
        let late = |bytes: Option<&[u8]>| {
            let mut reads = Inputs::default();
            reads.record(crate::sip::LATE_FILE | 0x10, "path".into(), bytes);
            seal(&reads, b"front", abi, launch())
        };
        assert_ne!(late(None), late(Some(b"")));
        assert_ne!(late(Some(b"first")), late(Some(b"second")));
        assert_ne!(a, seal(&base, b"changed", abi, launch()));
        assert_ne!(a, seal(&base, b"front", AbiId::new(b"other", b"runtime", b"options"), launch()));
        assert_ne!(a, seal(&base, b"front", abi, Launch { allocator: b"global", ..launch() }));
        assert_ne!(a, seal(&base, b"front", abi, Launch { host: b"other", ..launch() }));
    }

    #[test]
    fn broken_links_and_untracked_reads_are_ineligible() {
        let missing = [(2, "dep".into())];
        let cycle = [(0, "dep".into())];
        let ambiguous = [(0, "dep".into()), (1, "dep".into())];
        assert!(resolve(&[spec("app", &missing)], &[0]).is_err());
        assert!(resolve(&[spec("app", &cycle)], &[0]).is_err());
        assert!(resolve(&[spec("a", &[]), spec("b", &[]), spec("app", &ambiguous)], &[0, 1, 2]).is_err());
        let graph = [spec("dep", &[]), spec("app", &cycle)];
        for order in [&[0][..], &[0, 0], &[1, 0], &[0, 2]] { assert!(resolve(&graph, order).is_err()); }
        let nodes = resolve(&graph, &[0, 1]).unwrap();
        let mut inputs = Inputs::default();
        assert!(nodes[1].revision(&inputs, b"front", &[]).is_err());
        let anchors = Anchors::current("");
        let missing = crate::sip::late_hash(None);
        inputs.late(&anchors, &nodes[1].env, crate::sip::LATE_FILE, "missing/input", missing);
        assert!(nodes[0].revision(&inputs, b"front", &[]).is_err());
        let mut inputs = Inputs::default();
        inputs.late(&anchors, &nodes[0].env, 0, "unknown", 0);
        assert!(nodes[0].revision(&inputs, b"front", &[]).is_err());
    }
}

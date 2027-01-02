//! Portable O3 inputs from a measured CodeDB recipe. The ordered recipe
//! and its revisions still authenticate the complete application image.

use super::{codec::Wire, digest, AppRecipe, Interfaces, Error, GraphFacts, Input, InputKind, PreCrate, ScriptDelta, UNTRACKED_CALL};
use crate::cache::pool_identity::{CrateLogicalId, DefPathId};
use crate::tcx::Tcx;
use crate::unitgraph::{Graph, ScriptInput};
use crate::vfs;
use relax_base::dirs::Anchors;
use relax_front::program::{DefId, DefKind, Program};
use relax_pool_wire::Digest32;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

impl GraphFacts {
    /// What a loaded crate graph adds to its Program: each crate's build outputs
    /// and environment, the macro producers and every declared build input.
    /// `crate_of` maps the graph's crates to the program's, u32::MAX for one it lacks.
    pub fn of_graph<'a>(sess: &std::sync::Arc<crate::Session>, g: &Graph, crate_of: &[u32], root: u32,
        watched_paths: impl Iterator<Item = &'a str>) -> Self {
        let mut facts = GraphFacts { root, ..GraphFacts::default() };
        for (i, &id) in crate_of.iter().enumerate() {
            if id == u32::MAX { continue; }
            let delta = facts.scripts.entry(id).or_default();
            delta.cfgs = g.cfgs[i].clone();
            delta.env = g.env[i].iter().map(|(k, v)| (k.clone(), Some(v.clone()))).collect();
        }
        let script = facts.scripts.entry(root).or_default();
        script.link_libs = g.link_libs.iter().map(|(n, f, safe)| (n.clone(), (*f, *safe))).collect();
        script.link_search = g.link_search.clone();
        facts.input_error = facts.build_inputs(sess, g, crate_of, watched_paths).err();
        facts
    }

    fn build_inputs<'a>(&mut self, sess: &std::sync::Arc<crate::Session>, g: &Graph, crate_of: &[u32],
        watched_paths: impl Iterator<Item = &'a str>)
        -> Result<(), Error> {
        let root = self.root;
        // A manifest, script or declared read can belong to several targets.
        // Raw build dependencies have no program ordinal of their own.
        let owner = |i: usize| crate_of.get(i).copied().filter(|&k| k != u32::MAX).unwrap_or(root);
        let mut sources = BTreeMap::new();
        self.macro_inputs(sess, g, crate_of, &mut sources)?;
        let mut packages = BTreeMap::<_, BTreeSet<u32>>::new();
        for (i, (dir, _, _)) in g.pkg.iter().enumerate() { packages.entry(dir.as_str()).or_default().insert(owner(i)); }
        for unit in &g.raw { packages.entry(unit.pkg.0.as_str()).or_default(); }
        for bs in &g.build_scripts {
            let owners: Vec<_> = bs.krates().into_iter().map(owner).collect();
            for &k in &owners {
                self.inputs.insert((k, Input { name: bs.src_path.clone(), kind: InputKind::BuildScript }));
            }
            let mut seen = HashSet::new();
            let mut todo: Vec<_> = bs.build_deps.iter().map(|d| d.0).collect();
            while let Some(i) = todo.pop() {
                if !seen.insert(i) { continue; }
                let unit = &g.raw[i];
                if !unit.pkg.0.is_empty() {
                    sources.entry(unit.pkg.0.as_str()).or_default().extend(owners.iter().copied());
                }
                todo.extend(unit.deps.iter().map(|d| d.0));
            }
        }
        for (&dir, owners) in &mut packages {
            if dir.is_empty() { continue; }
            if let Some(users) = sources.get(dir) { owners.extend(users); }
            if owners.is_empty() { owners.insert(root); }
            for &k in owners.iter() {
                self.inputs.insert((k, Input { name: format!("{dir}/Cargo.toml"), kind: InputKind::Manifest }));
                self.inputs.insert((k, Input { name: format!("{dir}/build.rs"), kind: InputKind::BuildScript }));
            }
        }
        let mut declared = BTreeMap::<_, BTreeSet<u32>>::new();
        for (i, input) in &g.script_inputs {
            let package = g.pkg[*i].0.as_str();
            let owners = declared.entry((input, package)).or_default();
            owners.insert(owner(*i));
            if let Some(users) = sources.get(package) { owners.extend(users); }
        }
        for ((input, package), owners) in declared { self.declared_input(input, package, &owners)?; }
        let mut watched = HashSet::new();
        for name in watched_paths {
            let kind = if vfs::is_dir(name) { InputKind::Directory }
                else if name.ends_with("Cargo.toml") { InputKind::Manifest }
                else if name.ends_with("Cargo.lock") { InputKind::Lockfile }
                else { InputKind::Source };
            if !sources.is_empty() {
                let package = Path::new(name).ancestors().find_map(|dir| packages.get_key_value(dir.to_str()?));
                if let Some((dir, users)) = package.and_then(|(dir, _)| sources.get_key_value(*dir)) {
                    if kind == InputKind::Manifest { watched.insert(*dir); }
                    let input = if kind == InputKind::Source { InputKind::BuildScript } else { kind.clone() };
                    for &k in users { self.inputs.insert((k, Input { name: name.into(), kind: input.clone() })); }
                }
            }
            self.inputs.insert((root, Input { name: name.into(), kind }));
        }
        // The live watcher omits registry and git packages. A build or
        // hosted macro dependency can still read several files from one.
        for (dir, users) in sources {
            if watched.contains(dir) { continue; }
            for (_, path) in crate::srchash::compiled_files(Path::new(dir)) {
                for &k in &users {
                    self.inputs.insert((k, Input { name: path.display().to_string(), kind: InputKind::BuildScript }));
                }
            }
        }
        Ok(())
    }

    fn declared_input(&mut self, input: &ScriptInput, package_dir: &str, owners: &BTreeSet<u32>) -> Result<(), Error> {
        let mut add = |name: &str, kind: InputKind| {
            for &k in owners { self.inputs.insert((k, Input { name: name.into(), kind: kind.clone() })); }
        };
        match input {
            // A confined script sees Cargo's configured variables, never
            // arbitrary values from the parent process.
            ScriptInput::Environment { name, confined } => {
                add(name, if *confined { InputKind::ConfigEnvironment } else { InputKind::ScriptEnvironment });
            }
            ScriptInput::Path { path, confined } | ScriptInput::Package { path, confined } => {
                // Cargo's directory rule covers changes to existing children
                // as well as additions and removals from each directory.
                let package = matches!(input, ScriptInput::Package { .. });
                // Include every component from the package (or shared workspace
                // ancestor) through the declared path, even for an absent leaf.
                let checked = |name: &str| {
                    let base = vfs::normalize_path(package_dir);
                    let parents = Path::new(name).ancestors().position(|p| Path::new(&base).starts_with(p)).ok_or(Error::Incompatible)?;
                    let depth = u32::try_from(parents + 1).map_err(|_| Error::Overflow)?;
                    Ok::<_, Error>((super::probe::confined_kind(name, depth)? == Some(true), depth))
                };
                // A/../B means B only while A remains a real directory.
                // Guard A itself without descending into its subtree.
                if path.contains("..") {
                    for part in Path::new(path).ancestors().filter(|p| p.ends_with("..")) {
                        let prefix = part.parent().and_then(Path::to_str).ok_or(Error::Incompatible)?;
                        let prefix = vfs::normalize_path(prefix);
                        let (directory, depth) = checked(&prefix)?;
                        if !directory { return Err(Error::Incompatible); }
                        add(&prefix, InputKind::ConfinedScript { directory, depth });
                    }
                }
                let path = vfs::normalize_path(path);
                let (directory, depth) = if *confined { checked(&path)? } else { (vfs::is_dir(&path), 0) };
                if package && (!directory || Path::new(&path).file_name().is_none()) { return Err(Error::Incompatible); }
                let mut todo = vec![(path.clone(), directory, depth)];
                while let Some((name, dir, depth)) = todo.pop() {
                    let kind = if *confined { InputKind::ConfinedScript { directory: dir, depth } }
                        else if dir { InputKind::Directory } else { InputKind::BuildScript };
                    add(&name, kind);
                    if !dir { continue; }
                    let child_depth = depth.checked_add(1).ok_or(Error::Overflow)?;
                    for entry in vfs::read_dir_entries(&name).map_err(|_| Error::Storage)? {
                        if package && name == path && !crate::unitgraph::script_package_entry(&entry.name) { continue; }
                        let child = format!("{name}/{}", entry.name);
                        // A confined walk may not follow links. The startup
                        // probe has no representation for link text or cycles.
                        if entry.is_symlink {
                            if *confined || !vfs::is_file(&child) { return Err(Error::Incompatible); }
                        } else if !entry.is_dir && !entry.is_file { return Err(Error::Incompatible); }
                        todo.push((child, entry.is_dir, child_depth));
                    }
                }
            }
        }
        Ok(())
    }

    /// The program sees empty crates where proc macros run on the host. Seal
    /// the actual producer node before dropping those host-only extern edges.
    /// Its target-side callers still depend on the producer's program ordinal.
    fn macro_inputs<'a>(&mut self, sess: &std::sync::Arc<crate::Session>, g: &'a Graph, crate_of: &[u32],
        sources: &mut BTreeMap<&'a str, BTreeSet<u32>>) -> Result<(), Error> {
        if !g.crates.iter().any(|c| c.proc_macro) { return Ok(()); }
        let units = crate::macro_reg::REG.with(|cell| cell.borrow().as_ref().map(|r| r.units.clone())).ok_or(Error::Incompatible)?;
        // A desktop boot registers this graph in unit order. Don't project a
        // partial registration or confuse it with a subsequently added domain.
        if units.len() < g.crates.len() || units.iter().zip(&g.crates).any(|(u, c)|
            u.name != c.name || u.proc_macro != c.proc_macro || u.harness != c.harness) { return Err(Error::Incompatible); }
        let envs = crate::pmhost::host_envs(sess, &units).map_err(|_| Error::Incompatible)?;
        let nodes = super::LateLedger::node_reads();
        for (i, &k) in crate_of.iter().enumerate() {
            if k == u32::MAX || !units[i].proc_macro { continue; }
            let linked = crate::native_macros::required(&units[i].name);
            let mut seen = BTreeSet::new();
            let mut todo = vec![i];
            while let Some(d) = todo.pop() {
                if !seen.insert(d) { continue; }
                let unit = &units[d];
                let env = &envs[d];
                let node = env.node();
                let reads = nodes.get(&node).map_or(&[][..], Vec::as_slice);
                let kind = InputKind::MacroProducer { node, late: crate::sip::late_digest(reads) };
                self.inputs.insert((k, Input { kind, name: unit.src_path.clone() }));
                for (kind, name, hash) in reads {
                    use crate::sip::{late_base, late_hash, LATE_CONFIG_ENV, LATE_ENV, LATE_FILE};
                    let kind = match late_base(*kind) {
                        LATE_FILE => InputKind::Include,
                        LATE_CONFIG_ENV => InputKind::ConfigEnvironment,
                        LATE_ENV => {
                            // Only the fallback consults the process. The host
                            // node already binds every variable it supplies.
                            if let Some(value) = env.get(name) {
                                if late_hash(Some(value.as_bytes())) != *hash { return Err(Error::Stale); }
                                continue;
                            }
                            InputKind::ScriptEnvironment
                        }
                        _ => return Err(Error::Incompatible),
                    };
                    let input = Input { kind, name: name.clone() };
                    if self.macro_reads.insert(input.clone(), *hash).is_some_and(|prior| prior != *hash) { return Err(Error::Stale); }
                    self.inputs.insert((k, input));
                }
                // A linked macro has already validated each file of its entire
                // dependency closure against the compiler's embedded sources.
                if linked { continue; }
                if let Some((dir, _, _)) = g.pkg.get(d).filter(|p| !p.0.is_empty()) {
                    sources.entry(dir.as_str()).or_default().insert(k);
                }
                todo.extend(unit.deps.iter().map(|d| d.0));
            }
        }
        Ok(())
    }
}

/// One crate and everything it can see.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct PoolRevision {
    /// Every byte of the crate and of its dependencies.
    pub source: Digest32,
    /// Without the bodies that only their readers depend on.
    pub interface: Digest32,
    /// Whether `interface` leaves out bodies of this crate itself.
    pub bodies: bool,
}

/// Under these a caller can read a plain body no signature marks: a hidden type defined
/// through an alias or an associated type, or the methods of a const trait impl.
const BODY_READING_FEATURES: [&str; 3] = ["type_alias_impl_trait", "impl_trait_in_assoc_type", "const_trait_impl"];

impl Interfaces {
    pub(super) fn of_program(prog: &Program, name: impl Fn(&str) -> String) -> Self {
        // Published crates do not change, and their text is cheaper to state.
        let crates: BTreeSet<u32> = (0..prog.crates.len() as u32).filter(|&k| {
            let c = &prog.crates[k as usize];
            !c.proc_macro && !crate::check::std_crate(prog, k) && !crate::check::published_root(c.root_path())
                && !BODY_READING_FEATURES.iter().any(|f| c.features(prog).has(f))
        }).collect();
        let stands = |f: usize| crates.contains(&prog.file_crate[f]) && !prog.files[f].token_input
            && prog.is_current_version(f as u32) && !prog.front_macro_fragments.contains(&f);
        let want: Vec<usize> = (0..prog.files.len()).filter(|&f| stands(f)).collect();
        let digests = crate::cache::file_digests_of(prog, &want);
        let places = crate::cache::live_places(prog);
        let interfaces = super::super::writer::par_map(want.len(), 8, |i| {
            let f = want[i];
            let digest = digests[f].as_ref()?;
            Some(crate::cache::code_interface(&prog.files[f], digest, &places[prog.file_crate[f] as usize]))
        });
        let mut found = vec![None; prog.files.len()];
        for (&f, digest) in want.iter().zip(interfaces) { found[f] = digest; }
        // One path can be parsed more than once. Any parse that needs its whole
        // text leaves the raw content in every crate that probed the path.
        let mut files = BTreeMap::<String, Option<Vec<Digest32>>>::new();
        for (f, digest) in found.into_iter().enumerate() {
            let row = files.entry(name(&prog.file_paths[f])).or_insert_with(|| Some(Vec::new()));
            match digest { Some(d) => { if let Some(row) = row { row.push(d); } } None => *row = None }
        }
        let files = files.into_iter().filter_map(|(name, digests)| {
            let mut digests = digests?;
            digests.sort_unstable();
            digests.dedup();
            let digest = if digests.len() == 1 { digests[0] } else {
                digest(&digests.iter().flat_map(|d| d.0).collect::<Vec<_>>())
            };
            Some((name, digest))
        }).collect();
        Self { crates, files }
    }
}

impl AppRecipe {
    /// One Merkle root per program crate. A crate's logical id binds its
    /// target, features, effective environment and extern aliases. Replace
    /// the recipe's load indices with the corresponding dependency seals,
    /// in extern order, so even two versions of the same name stay distinct.
    pub(crate) fn pool_revisions(&self) -> Result<Vec<PoolRevision>, Error> {
        self.pool_revisions_with(&Default::default())
    }

    /// `optional`: the imports each crate declares that the app being recorded can lack.
    pub(crate) fn pool_revisions_with(&self, optional: &crate::cache::OptionalImports) -> Result<Vec<PoolRevision>, Error> {
        self.validate()?;
        let mut revisions: Vec<PoolRevision> = Vec::with_capacity(self.crates.len());
        // The loader binds the first program crate with each matched name.
        // Changes to that choice affect its users, including shared types.
        let mut provided: BTreeSet<_> = self.provided_host.iter().flat_map(|p| &p.entries)
            .filter(|entry| entry.status == super::HostStatus::Matched).map(|entry| entry.name.as_str()).collect();
        let mut bytes = Vec::new();
        for PreCrate { id, name, root, edition, cfg, deps, proc_macro, is_bin, harness,
            image_deps, image_dep_names, script, probes, late } in &self.crates {
            if *proc_macro && root.ends_with("proc_macro/empty.rs")
                && !probes.iter().any(|(p, hash)| matches!(p.kind, InputKind::MacroProducer { .. }) && hash.is_some()) {
                return Err(Error::Incompatible);
            }
            if late.keys().any(|k| k.input.kind == InputKind::ProcMacro && k.input.name == UNTRACKED_CALL) {
                return Err(Error::Incompatible);
            }
            bytes.clear();
            bytes.extend_from_slice(b"relax-crate-inputs-v1");
            id.logical.put(&mut bytes)?;
            provided.remove(name.as_str()).put(&mut bytes)?;
            name.put(&mut bytes)?;
            root.put(&mut bytes)?;
            edition.put(&mut bytes)?;
            cfg.put(&mut bytes)?;
            deps.put(&mut bytes)?;
            proc_macro.put(&mut bytes)?;
            is_bin.put(&mut bytes)?;
            harness.put(&mut bytes)?;
            image_dep_names.put(&mut bytes)?;
            let ScriptDelta { cfgs, env, out_dir, link_libs, link_search } = script;
            let mut cfgs = cfgs.clone();
            cfgs.sort_unstable();
            cfgs.dedup();
            cfgs.put(&mut bytes)?;
            // Preserve first-wins order among duplicate bindings.
            let mut env = env.clone();
            env.sort_by(|a, b| a.0.cmp(&b.0));
            env.put(&mut bytes)?;
            out_dir.put(&mut bytes)?;
            link_libs.put(&mut bytes)?;
            link_search.put(&mut bytes)?;
            let k = revisions.len() as u32;
            let optional = optional.get(&k).map(|names| names.iter().cloned().collect::<Vec<_>>());
            let head = bytes.len();
            probes.put(&mut bytes)?;
            late.put(&mut bytes)?;
            optional.put(&mut bytes)?;
            for &d in image_deps { revisions[d as usize].source.put(&mut bytes)?; }
            let source = digest(&bytes);
            // A macro runs its dependencies' bodies too.
            if *proc_macro {
                revisions.push(PoolRevision { source, interface: source, bodies: false });
                continue;
            }
            let bodies = self.interfaces.crates.contains(&k);
            bytes.truncate(head);
            bytes.extend_from_slice(b"relax-crate-interface-v1");
            bodies.put(&mut bytes)?;
            if bodies {
                let mut probes = probes.clone();
                let mut late = late.clone();
                for (input, content) in &mut probes {
                    if !matches!(input.kind, InputKind::Source | InputKind::Module) { continue; }
                    if let (Some(content), Some(&file)) = (content, self.interfaces.files.get(&input.name)) { *content = file; }
                }
                for (key, proof) in &mut late {
                    if key.input.kind != InputKind::LateSource { continue; }
                    if let (Some(content), Some(&file)) = (&mut proof.content, self.interfaces.files.get(&key.input.name)) {
                        *content = file;
                        proof.ledger_hash = 0;
                    }
                }
                probes.put(&mut bytes)?;
                late.put(&mut bytes)?;
            } else {
                probes.put(&mut bytes)?;
                late.put(&mut bytes)?;
            }
            optional.put(&mut bytes)?;
            for &d in image_deps { revisions[d as usize].interface.put(&mut bytes)?; }
            revisions.push(PoolRevision { source, interface: digest(&bytes), bodies });
        }
        Ok(revisions)
    }

    /// Global selection can change code even in a crate with no edge to
    /// the provider. Include the provider's definition and everything its
    /// interface can see. Code that copies a provider's body reads that body.
    pub(crate) fn pool_providers(&self, prog: &Program, tcx: &Tcx, revisions: &[PoolRevision])
        -> Result<(Digest32, Digest32), Error> {
        if self.crates.len() != prog.crates.len() || revisions.len() != self.crates.len() {
            return Err(Error::Incompatible);
        }
        let anchors = Anchors::current(&crate::std_dir());
        let provider = |d: DefId| {
            if !prog.has_def(d) { return Err(Error::Incompatible); }
            let k = prog.def(d).krate as usize;
            let logical = self.crates.get(k).ok_or(Error::Incompatible)?.id.logical;
            let path = DefPathId::of(prog, CrateLogicalId(logical), d, &anchors).map_err(|_| Error::Incompatible)?;
            Ok((path.digest(), revisions[k].interface))
        };
        let mut alloc = b"relax-global-allocator-v1".to_vec();
        crate::jit::global_allocator_linked_by(prog, self.root).map(provider).transpose()?.put(&mut alloc)?;
        let mut lang = b"relax-lang-providers-v1".to_vec();
        // The table is in LangItem order, including absent entries.
        for &d in &tcx.lang_items.items {
            d.map(provider).transpose()?.put(&mut lang)?;
        }
        // These attributes are separate from #[lang]. Use the active
        // definitions reachable from the selected binary, as for allocators.
        let mut panic = None;
        let mut alloc_error = None;
        for (i, def) in prog.defs.iter().enumerate() {
            if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn) { continue; }
            let Some(file) = prog.files.get(def.file as usize) else { continue };
            let ast = &file.ast;
            if !ast.has_item(def.item) { continue; }
            let attrs = ast.list(ast.item(def.item).attrs);
            if attrs.is_empty() { continue; }
            let has = |name| crate::lang_items::has_attr(prog, def.file, attrs, name);
            let handler = if panic.is_none() && has("panic_handler") { &mut panic }
                else if alloc_error.is_none() && has("alloc_error_handler") { &mut alloc_error }
                else { continue };
            let d = DefId(i as u32);
            if prog.item_defs.get(&(def.file, def.item.0)) == Some(&d) && prog.root_sees(self.root, def.krate) {
                *handler = Some(d);
            }
            if panic.is_some() && alloc_error.is_some() { break; }
        }
        panic.map(provider).transpose()?.put(&mut lang)?;
        alloc_error.map(provider).transpose()?.put(&mut lang)?;
        Ok((digest(&alloc), digest(&lang)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codedb::{LateInput, LateProof};
    use relax_front::cfg::CfgSet;
    use std::sync::Arc;

    // Name-only crates consult the process-wide late-input ledger. Run each fixture in isolation.
    fn load(crates: &[(&str, &str, &[usize])]) -> (Program, AppRecipe) {
        let mut p = Program::new(&Arc::new(crate::Session::default()));
        for &(name, source, deps) in crates {
            let path = format!("{name}/lib.rs");
            p.sources = Arc::new(p.sources.overlay(&path, source.as_bytes().into()));
            let edges = deps.iter().map(|&i| (p.crates[i].name, i as u32)).collect();
            p.load_crate(name, &path, 2021, CfgSet::host(&p.session, &[]), edges).unwrap();
        }
        p.resolve_imports();
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let facts = GraphFacts { root: p.crates.len() as u32 - 1, ..Default::default() };
        let recipe = AppRecipe::of_program(&p, &facts).unwrap();
        (p, recipe)
    }

    #[test]
    fn pool_script_directory_covers_nested_contents_and_declines_confined_links() {
        isolated_test!(pool_script_directory_covers_nested_contents_and_declines_confined_links);
        let (p, _) = load(&[("a", "", &[]), ("b", "", &[]), ("other", "", &[])]);
        let dir = std::env::temp_dir().join(format!("relax-pool-inputs-{:x}", crate::pack::nonce()));
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        let file = dir.join("nested/table");
        std::fs::write(&file, "first").unwrap();
        let mut facts = GraphFacts { root: 2, ..Default::default() };
        let owners = BTreeSet::from([0, 1]);
        let declared = ScriptInput::Path { path: dir.display().to_string(), confined: true };
        facts.declared_input(&declared, dir.to_str().unwrap(), &owners).unwrap();
        assert_eq!(facts.inputs.len(), 6);
        assert_eq!(facts.files().count(), 3);
        let recipe = AppRecipe::of_program(&p, &facts).unwrap();
        let before = recipe.pool_revisions().unwrap();
        std::fs::write(&file, "other").unwrap();
        assert_eq!(recipe.certify(&p), Err(Error::Stale));
        let after = AppRecipe::of_program(&p, &facts).unwrap().pool_revisions().unwrap();
        assert_ne!(before[0], after[0]);
        assert_ne!(before[1], after[1]);
        assert_eq!(before[2], after[2]);
        #[cfg(unix)]
        {
            let link = dir.join("link");
            let root = ScriptInput::Path { path: link.display().to_string(), confined: true };
            let twin = dir.join("twin");
            std::fs::copy(&file, &twin).unwrap();
            for target in [file, twin, dir.join("nested"), dir.join("missing")] {
                std::os::unix::fs::symlink(target, &link).unwrap();
                let mut direct = GraphFacts::default();
                assert_eq!(direct.declared_input(&root, dir.to_str().unwrap(), &owners), Err(Error::Stale));
                assert!(direct.inputs.is_empty());
                assert_eq!(facts.declared_input(&declared, dir.to_str().unwrap(), &owners), Err(Error::Incompatible));
                std::fs::remove_file(&link).unwrap();
            }
            facts.declared_input(&root, dir.to_str().unwrap(), &owners).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pool_implicit_package_input_rejects_stale_preflight() {
        let dir = std::env::temp_dir().join(format!("relax-pool-script-{:x}", crate::pack::nonce()));
        for folder in ["target", "target-other", ".hidden", "src"] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
            std::fs::write(dir.join(folder).join("schema.txt"), "first").unwrap();
        }
        let source = dir.join("lib.rs").display().to_string();
        std::fs::write(&source, "").unwrap();
        let root = crate::codedb::schema::test_root(&source, b"");
        let mut p = Program::new(&Arc::new(crate::Session::default()));
        p.load_crate("schema", &source, 2021, CfgSet::host(&p.session, &[]), vec![]).unwrap();
        p.resolve_imports();
        let mut facts = GraphFacts { provided_host: root.recipe.provided_host, ..Default::default() };
        let package = ScriptInput::Package { path: dir.display().to_string(), confined: true };
        facts.declared_input(&package, dir.to_str().unwrap(), &BTreeSet::from([0])).unwrap();
        assert_eq!(facts.files().count(), 4);
        let recipe = AppRecipe::of_program(&p, &facts).unwrap();
        let (mut probe, _) = crate::codedb::probe::ProbeIndex::from_recipe(root.seal, &recipe, 123, ".", &[], 4, || 4).unwrap();
        for folder in ["target", "target-other", ".hidden"] {
            std::fs::write(dir.join(folder).join("schema.txt"), "other").unwrap();
        }
        probe.verify_parallel(".", &[], 4, || 4).unwrap();
        std::fs::write(dir.join("src/schema.txt"), "other").unwrap();
        assert_eq!(probe.verify_parallel(".", &[], 4, || 4).unwrap_err(), Error::Stale);
        assert_ne!(recipe.pool_revisions().unwrap(), AppRecipe::of_program(&p, &facts).unwrap().pool_revisions().unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn pool_cancelled_directories_must_stay_real_at_reprobe() {
        use crate::codedb::probe::ProbeIndex;
        use std::{fs, os::unix::fs::symlink};
        let dir = std::env::temp_dir().join(format!("relax-pool-parents-{:x}", crate::pack::nonce()));
        fs::create_dir_all(dir.join("first/second")).unwrap();
        fs::create_dir_all(dir.join("other")).unwrap();
        fs::write(dir.join("first/second/unused"), "unused").unwrap();
        fs::write(dir.join("schema"), "original").unwrap();
        fs::write(dir.join("other/schema"), "redirected").unwrap();
        let source = dir.join("lib.rs").display().to_string();
        fs::write(&source, "").unwrap();
        let root = crate::codedb::schema::test_root(&source, b"");
        let mut p = Program::new(&Arc::new(crate::Session::default()));
        p.load_crate("schema", &source, 2021, CfgSet::host(&p.session, &[]), vec![]).unwrap();
        p.resolve_imports();
        let raw = dir.join("first/second/../../schema");
        let declare = |facts: &mut GraphFacts, confined| {
            let input = ScriptInput::Path { path: raw.display().to_string(), confined };
            facts.declared_input(&input, dir.to_str().unwrap(), &BTreeSet::from([0]))
        };
        assert_eq!(fs::read_to_string(&raw).unwrap(), "original");
        let mut facts = GraphFacts { provided_host: root.recipe.provided_host, ..Default::default() };
        declare(&mut facts, true).unwrap();
        assert_eq!(facts.files().count(), 3);
        let recipe = AppRecipe::of_program(&p, &facts).unwrap();
        let (mut probe, _) = ProbeIndex::from_recipe(root.seal, &recipe, 123, ".", &[], 4, || 4).unwrap();
        fs::rename(dir.join("first"), dir.join("other/subdir")).unwrap();
        symlink("other/subdir", dir.join("first")).unwrap();
        assert_eq!(fs::read_to_string(&raw).unwrap(), "redirected");
        assert_eq!(fs::read_to_string(dir.join("schema")).unwrap(), "original");
        assert_eq!(probe.verify_parallel(".", &[], 4, || 4).unwrap_err(), Error::Stale);
        assert_eq!(recipe.certify(&p), Err(Error::Stale));
        for confined in [false, true] {
            assert_eq!(declare(&mut GraphFacts::default(), confined), Err(Error::Stale));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn pool_confined_script_reprobe_refuses_links_in_any_component() {
        use crate::codedb::probe::ProbeIndex;
        use std::{fs, os::unix::fs::symlink};
        let dir = std::env::temp_dir().join(format!("relax-pool-reprobe-{:x}", crate::pack::nonce()));
        let nested = dir.join("config");
        fs::create_dir_all(&nested).unwrap();
        let source = dir.join("lib.rs").display().to_string();
        fs::write(&source, "").unwrap();
        let root = crate::codedb::schema::test_root(&source, b"");
        let mut p = Program::new(&Arc::new(crate::Session::default()));
        p.load_crate("schema", &source, 2021, CfgSet::host(&p.session, &[]), vec![]).unwrap();
        p.resolve_imports();
        let file = nested.join("table");
        let missing = dir.join("missing");
        let twin = dir.join("twin");
        fs::write(&file, "same").unwrap();
        fs::write(&twin, "same").unwrap();
        let mut facts = GraphFacts { provided_host: root.recipe.provided_host, ..Default::default() };
        // A second, unrestricted observation must not weaken the script's guard.
        facts.inputs.insert((0, Input { kind: InputKind::BuildScript, name: file.display().to_string() }));
        let declare = |facts: &mut GraphFacts, path: &Path| {
            let input = ScriptInput::Path { path: path.display().to_string(), confined: true };
            facts.declared_input(&input, dir.to_str().unwrap(), &BTreeSet::from([0]))
        };
        declare(&mut facts, &file).unwrap();
        declare(&mut facts, &missing).unwrap();
        let recipe = AppRecipe::of_program(&p, &facts).unwrap();
        let witnesses = crate::cache::pool_runtime::desktop::witnesses(&recipe).unwrap();
        assert!(witnesses.iter().all(|w| w.current()));
        let (index, _) = ProbeIndex::from_recipe(root.seal, &recipe, 123, ".", &[], 4, || 4).unwrap();
        let mut probe = ProbeIndex::decode(&index.encode().unwrap()).unwrap();
        assert_eq!(probe, index);
        let mut reject = |path: &Path| {
            assert_eq!(declare(&mut GraphFacts::default(), path), Err(Error::Stale));
            assert_eq!(recipe.certify(&p), Err(Error::Stale));
            assert_eq!(probe.verify_parallel(".", &[], 4, || 4).unwrap_err(), Error::Stale);
            assert_eq!(probe.recheck_stamps_parallel(".", 4, || 4), Err(Error::Stale));
            assert!(!witnesses.iter().find(|w| Path::new(&w.path) == path).unwrap().current());
        };
        fs::remove_file(&file).unwrap();
        symlink(&twin, &file).unwrap();
        reject(&file);
        fs::remove_file(&file).unwrap();
        fs::write(&file, "same").unwrap();
        symlink(dir.join("absent"), &missing).unwrap();
        reject(&missing);
        fs::remove_file(&missing).unwrap();
        let original = dir.join("original");
        fs::rename(&nested, &original).unwrap();
        symlink(&original, &nested).unwrap();
        reject(&file);
        fs::remove_dir_all(dir).unwrap();
    }

    fn host_fixture() -> (Graph, Vec<crate::macro_reg::UnitInfo>) {
        use crate::macro_reg::UnitInfo;
        use crate::unitgraph::{GraphUnit, Units};
        let unit = |name: &str, kind: &str| GraphUnit {
            pkg_id: format!("path+file:///fixture/{name}#{name}@1.0.0"), name: name.into(),
            src_path: format!("/fixture/{name}/lib.rs"), edition: "2021".into(), mode: "build".into(),
            kind: vec![kind.into()], ..Default::default()
        };
        let units = Units { units: vec![unit("helper", "lib"), unit("producer", "proc-macro"), unit("app", "bin")],
            roots: vec![2], ..Default::default() };
        let mut g = crate::unitgraph::load(&units, false, false).unwrap();
        let mut host: Vec<_> = g.crates.iter().map(|u| UnitInfo {
            name: u.name.clone(), src_path: u.src_path.clone(), edition: u.edition, proc_macro: u.proc_macro, harness: false,
            registry: false, features: Vec::new(), deps: Vec::new(), cfgs: Vec::new(), env: Vec::new(),
        }).collect();
        host[1].deps.push((0, "helper".into()));
        for u in &mut g.crates[..2] { u.src_path = "/fixture/proc_macro/empty.rs".into(); }
        (g, host)
    }

    #[test]
    fn pool_macro_producer_binds_the_original_host_graph() {
        isolated_test!(pool_macro_producer_binds_the_original_host_graph);
        use crate::macro_reg::{Reg, UnitInfo, REG};
        let (g, mut host) = host_fixture();
        let measure = |host: &[UnitInfo]| {
            REG.with(|cell| *cell.borrow_mut() = Some(Reg { units: host.to_vec(), ..Default::default() }));
            let mut facts = GraphFacts::default();
            let mut sources = BTreeMap::new();
            facts.macro_inputs(&Default::default(), &g, &[4, 3, 5], &mut sources).unwrap();
            assert_eq!(sources["/fixture/helper"], BTreeSet::from([3]));
            assert!(!sources.contains_key("/fixture/app"));
            facts.inputs.iter().find_map(|(k, input)| match input.kind {
                InputKind::MacroProducer { node, .. } if *k == 3 && input.name == "/fixture/producer/lib.rs" => Some(node),
                _ => None,
            }).unwrap()
        };
        let before = measure(&host);
        host[2].features.push("downstream".into());
        assert_eq!(measure(&host), before);
        host[0].features.push("host-feature".into());
        assert_ne!(measure(&host), before);
        host[0].features.clear();
        host[1].deps[0].1 = "alias".into();
        assert_ne!(measure(&host), before);
    }

    #[test]
    fn pool_host_helper_reads_are_probed_and_recertified() {
        isolated_test!(pool_host_helper_reads_are_probed_and_recertified);
        use crate::macro_reg::{Reg, REG};
        use crate::sip::{LATE_ENV, LATE_FILE};
        let (g, mut host) = host_fixture();
        let dir = std::env::temp_dir().join(format!("relax-host-reads-{:x}", crate::pack::nonce()));
        std::fs::create_dir(&dir).unwrap();
        let file = |name: &str| dir.join(name).display().to_string();
        for unit in &mut host {
            unit.src_path = file(&format!("{}.rs", unit.name));
            std::fs::write(&unit.src_path, "").unwrap();
        }
        host[0].env.push(("HOST_MODE".into(), "test".into()));
        host[0].cfgs.push("mode=\"host\"".into());
        let schema = file("schema.dat");
        std::fs::write(&schema, "old").unwrap();
        let root = crate::codedb::schema::test_root(&host[2].src_path, b"");
        let mut p = Program::new(&Arc::new(crate::Session::default()));
        p.load_crate("consumer", &host[2].src_path, 2021, CfgSet::host(&p.session, &[]), vec![]).unwrap();
        p.resolve_imports();
        let envs = crate::pmhost::host_envs(&p.session, &host).unwrap();
        REG.with(|cell| *cell.borrow_mut() = Some(Reg { units: host, ..Default::default() }));
        let helper = &envs[0];
        let read = |kind, name: &str, value: Option<&[u8]>| crate::crates::note_late_input_in(Some(helper), helper.name(), kind, name, value);
        read(LATE_FILE, &schema, Some(b"old"));
        read(LATE_ENV, "HOST_MODE", Some(b"test"));
        let key = format!("RELAX_TEST_HOST_{:x}", crate::pack::nonce());
        read(LATE_ENV, &key, None);
        let measure = || {
            let mut facts = GraphFacts { provided_host: root.recipe.provided_host.clone(), ..Default::default() };
            facts.macro_inputs(&p.session, &g, &[u32::MAX, 0, u32::MAX], &mut BTreeMap::new()).unwrap();
            assert!(facts.inputs.contains(&(0, Input { kind: InputKind::ScriptEnvironment, name: key.clone() })));
            assert!(!facts.inputs.iter().any(|(_, i)| i.name == "HOST_MODE"));
            AppRecipe::of_program(&p, &facts)
        };
        let before = measure().unwrap();
        let (mut probe, _) = crate::codedb::probe::ProbeIndex::from_recipe(root.seal, &before, 123, ".", &[], 4, || 4).unwrap();
        std::fs::write(&schema, "new").unwrap();
        assert_eq!(probe.verify_parallel(".", &[], 4, || 4).unwrap_err(), Error::Stale);
        assert_eq!(measure().unwrap_err(), Error::Stale, "the host read the old bytes");
        read(LATE_FILE, &schema, Some(b"new"));
        let after = measure().unwrap();
        assert_ne!(before.pool_revisions().unwrap(), after.pool_revisions().unwrap());
        after.certify(&p).unwrap();
        read(LATE_ENV, &format!("{key}_LATE"), None);
        assert_eq!(after.certify(&p), Err(Error::Stale));
        std::fs::remove_file(file("producer.rs")).unwrap();
        assert_eq!(measure().unwrap_err(), Error::Stale, "a helper cannot stand in for its missing producer");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pool_revisions_are_independent_of_program_order() {
        isolated_test!(pool_revisions_are_independent_of_program_order);
        let (_, mut first) = load(&[
            ("base", "pub fn f() {}", &[]), ("mid", "pub fn g() {}", &[0]),
            ("other", "pub fn h() {}", &[]), ("top", "fn main() {}", &[1, 2]),
        ]);
        let (_, mut next) = load(&[
            ("other", "pub fn h() {}", &[]), ("base", "pub fn f() {}", &[]),
            ("mid", "pub fn g() {}", &[1]), ("top", "fn main() {}", &[2, 0]),
        ]);
        assert_ne!(first.crates[3].id.revision, next.crates[3].id.revision);
        first.crates[0].script.cfgs = vec!["a".into(), "b".into()];
        next.crates[1].script.cfgs = vec!["b".into(), "a".into(), "a".into()];
        first.crates[0].script.env = vec![("A".into(), Some("1".into())), ("B".into(), None)];
        next.crates[1].script.env = first.crates[0].script.env.iter().rev().cloned().collect();
        let before = first.pool_revisions().unwrap();
        assert_eq!(next.pool_revisions().unwrap(), [before[2], before[0], before[1], before[3]]);
        next.crates[2].deps[0].0 = "alias".into();
        let after = next.pool_revisions().unwrap();
        assert_ne!(after[2], before[1]);
        assert_ne!(after[3], before[3]);
        next.crates[1].image_deps.push(2);
        assert_eq!(next.pool_revisions(), Err(Error::Corrupt("preload dependency")));
    }

    #[test]
    fn pool_revisions_propagate_inputs_only_to_dependents() {
        isolated_test!(pool_revisions_propagate_inputs_only_to_dependents);
        let (_, recipe) = load(&[
            ("base", "pub fn f() {}", &[]), ("mid", "pub fn g() {}", &[0]),
            ("top", "fn main() {}", &[1]), ("other", "pub fn h() {}", &[]),
        ]);
        let before = recipe.pool_revisions().unwrap();
        let changes: &[fn(&mut PreCrate)] = &[
            |c| { c.probes.insert(Input { kind: InputKind::Source, name: c.root.clone() }, Some(digest(b"pub fn edited() {}"))); },
            |c| { c.cfg.insert("feature=web".into()); },
            |c| { c.edition = 2024; },
            |c| { c.probes.insert(Input { kind: InputKind::Module, name: "missing.rs".into() }, None); },
            |c| { c.probes.insert(Input { kind: InputKind::BuildScript, name: "build.rs".into() }, Some(digest(b"script"))); },
            |c| { c.probes.insert(Input { kind: InputKind::ScriptEnvironment, name: "MODE".into() }, Some(digest(b"x"))); },
            |c| { c.script.out_dir.insert("generated.rs".into(), digest(b"generated")); },
            |c| {
                let input = Input { kind: InputKind::IncludeBytes, name: "table".into() };
                c.late.insert(LateInput { input, in_hole: true, in_items: false },
                    LateProof { content: Some(digest(b"data")), ledger_hash: 3, include_sites: Default::default() });
            },
        ];
        for change in changes {
            let mut edited = recipe.clone();
            change(&mut edited.crates[0]);
            let after = edited.pool_revisions().unwrap();
            for i in 0..3 { assert_ne!(before[i], after[i]); }
            assert_eq!(before[3], after[3]);
        }
    }

    #[test]
    fn pool_providers_seal_active_allocator_and_lang_item_closures() {
        isolated_test!(pool_providers_seal_active_allocator_and_lang_item_closures);
        let providers = |policy, inputs, visible| {
            let roots: &[usize] = if visible { &[1] } else { &[] };
            let (p, recipe) = load(&[("inputs", inputs, &[]), ("policy", policy, &[0]), ("user", "fn main() {}", roots)]);
            let mut tcx = Tcx::new();
            let defs: Vec<_> = (0..p.defs.len() as u32).map(DefId).collect();
            tcx.lang_items.collect(&p, &defs, &mut tcx.errors);
            assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
            recipe.pool_providers(&p, &tcx, &recipe.pool_revisions().unwrap()).unwrap()
        };
        let a = "pub const VALUE: u8 = 0;";
        let b = "pub const VALUE: u8 = 1;";
        let default = providers("", a, true);
        let allocator = "#[global_allocator] static HEAP: u8 = 0;";
        let heap = providers(allocator, a, true);
        assert_eq!(default, providers(allocator, a, false));
        assert_ne!(heap.0, default.0);
        assert_eq!(heap.1, default.1);
        assert_ne!(heap.0, providers(allocator, b, true).0);
        let handlers = ["#[panic_handler] fn fail() {}", "#[alloc_error_handler] fn oom() {}"];
        for handler in handlers { assert_eq!(providers(handler, a, false), default); }
        for policy in handlers.into_iter().chain(["#[lang = \"owned_box\"] pub struct Heap<T>(*mut T);"]) {
            let selected = providers(policy, a, true);
            assert_eq!(selected.0, default.0);
            assert_ne!(selected.1, default.1);
            assert_ne!(selected.1, providers(policy, b, true).1);
        }
    }
}

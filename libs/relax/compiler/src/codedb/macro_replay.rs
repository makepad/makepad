//! Source coordinates alone cannot identify expanded syntax. Each generated
//! scope carries its outermost-to-innermost chain, or requires recollection.

use super::{CrateIdentity, CrateMeta, DefPath, Error, Input, RecordedEnv};
use crate::{cache::pool_identity::CrateLogicalId, crates::CrateEnv, macro_reg, unitgraph};
use makepad_core_util::sha256::{sha256, Sha256};
use relax_base::dirs::Anchors;
use relax_front::parser::ParsedFile;
use relax_pool_wire::Digest32;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

record! {
    /// Only the producer closure needs a second side. Indices on its edges
    /// are recipe ordinals, independent of the publishing process's REG.
    MacroHost {
        krate: u32,
        root: String,
        features: Vec<String>,
        deps: Vec<(u32, String)>,
        /// A stripped unit can see a different producer on its target side.
        target_deps: Option<Vec<(u32, String)>>,
        registry: bool,
        cfgs: Vec<String>,
        env: Vec<(String, String)>,
    }
}

fn stripped(c: &super::PreCrate) -> bool {
    c.proc_macro || c.root.ends_with("proc_macro/empty.rs")
}

impl super::AppRecipe {
    /// register_and_strip replaces host-only roots with proc_macro/empty.rs
    /// and clears their edges. Preserve what cannot be derived from the app.
    pub(super) fn macro_hosts(&self) -> Result<Vec<MacroHost>, Error> {
        if !self.crates.iter().any(|c| c.proc_macro) { return Ok(Vec::new()); }
        let anchors = Anchors::current(&crate::std_dir());
        macro_reg::REG.with(|cell| {
            let reg = cell.borrow();
            let Some(reg) = reg.as_ref() else { return Ok(Vec::new()); };
            // A partial recipe can omit host-only dependencies. Never record
            // a partial registry. Its caller must bind the graph on open.
            match self.host_units(reg, &anchors) {
                Err(Error::Incompatible) => Ok(Vec::new()),
                result => result,
            }
        })
    }

    fn host_units(&self, reg: &macro_reg::Reg, anchors: &Anchors) -> Result<Vec<MacroHost>, Error> {
        let mut crates = BTreeMap::new();
        for (k, c) in self.crates.iter().enumerate().filter(|(_, c)| !c.is_bin) {
            let id = u32::try_from(k).map_err(|_| Error::Overflow)?;
            if crates.insert((&c.name, c.harness), id).is_some() { return Err(Error::DuplicateKey); }
        }
        let ordinal = |i: usize| {
            let u = reg.units.get(i).ok_or(Error::Incompatible)?;
            crates.get(&(&u.name, u.harness)).copied().ok_or(Error::Incompatible)
        };
        // Native validation checks the full dependency identity even for a
        // linked library which is also a target-side macro caller.
        let mut work: Vec<_> = reg.units.iter().enumerate().filter_map(|(i, u)| {
            ((u.proc_macro || crate::native_macros::required(&u.name))
                && crates.contains_key(&(&u.name, u.harness))).then_some(i)
        }).collect();
        let mut hosts = BTreeMap::new();
        let mut seen = BTreeSet::new();
        while let Some(i) = work.pop() {
            if hosts.contains_key(&i) { continue; }
            let krate = ordinal(i)?;
            if !seen.insert(krate) { return Err(Error::DuplicateKey); }
            let u = &reg.units[i];
            let c = &self.crates[krate as usize];
            if c.proc_macro != u.proc_macro || c.edition != u.edition { return Err(Error::Incompatible); }
            let mut edges = |deps: &Vec<(usize, String)>| deps.iter().map(|(d, alias)| {
                work.push(*d);
                Ok((ordinal(*d)?, alias.clone()))
            }).collect::<Result<_, Error>>();
            let deps = edges(&u.deps)?;
            let target_deps = reg.target_deps.get(&i).filter(|v| stripped(c) && **v != u.deps)
                .map(edges).transpose()?;
            hosts.insert(i, MacroHost {
                krate, root: anchors.anchored(&u.src_path).unwrap_or_else(|| u.src_path.clone()),
                features: u.features.clone(), deps, target_deps, registry: u.registry, cfgs: u.cfgs.clone(), env: u.env.clone(),
            });
        }
        if self.crates.iter().enumerate().any(|(k, c)| !c.is_bin
            && (c.proc_macro || crate::native_macros::required(&c.name)) && !seen.contains(&(k as u32))) {
            return Err(Error::Incompatible);
        }
        Ok(hosts.into_values().collect())
    }

    /// A native set supplies implementations, but only a registered caller
    /// graph can resolve a name. Replay checks output digests, not stored tokens.
    pub(super) fn embedded_macros(&self, session: &Arc<crate::Session>, envs: &[Option<RecordedEnv>],
        hosts: &[MacroHost], anchors: &Anchors, workspace: &str, package: &str) -> Result<(), String> {
        if !self.crates.iter().any(|c| c.proc_macro) { return Ok(()); }
        // Keep paths to producers, including direct dependencies and one-hop
        // wrappers, which take precedence over other transitive dependencies.
        let mut needed = Vec::with_capacity(self.crates.len());
        for c in &self.crates {
            needed.push(c.proc_macro || c.image_deps.iter().any(|&d| needed[d as usize]));
        }
        let registered = macro_reg::REG.with(|cell| {
            let reg = cell.borrow();
            let Some(reg) = reg.as_ref() else { return false; };
            if !hosts.is_empty() && !self.host_units(reg, anchors).is_ok_and(|active| active == hosts) { return false; }
            let edges = |i: usize| reg.target_deps.get(&i).unwrap_or(&reg.units[i].deps);
            let mut callers = vec![Vec::new(); reg.units.len()];
            let mut live = vec![false; reg.units.len()];
            let mut work = Vec::new();
            for (i, u) in reg.units.iter().enumerate() {
                if u.proc_macro { work.push(i); }
                for &(d, _) in edges(i) { callers[d].push(i); }
            }
            while let Some(i) = work.pop() {
                if !std::mem::replace(&mut live[i], true) { work.extend_from_slice(&callers[i]); }
            }
            let mut active = BTreeMap::new();
            for (k, c) in self.crates.iter().enumerate().filter(|(k, _)| needed[*k]) {
                let mut matches = reg.units.iter().enumerate().filter(|(i, u)| live[*i] && u.name == c.name && u.harness == c.harness);
                let Some((mut i, _)) = matches.next() else { return false; };
                if matches.next().is_some() {
                    // A binary and library can share a name and a harness.
                    let Some(path) = anchors.unanchored(&c.root) else { return false; };
                    let Some(id) = reg.units.iter().position(|u| u.name == c.name && u.harness == c.harness
                        && crate::vfs::normalize_path(&u.src_path) == path) else { return false; };
                    i = id;
                }
                let u = &reg.units[i];
                if u.proc_macro != c.proc_macro || u.edition != c.edition { return false; }
                active.insert(k, i);
                if c.proc_macro {
                    let mut entries = reg.derives.iter().chain(&reg.macros).filter(|(_, e)| e.unit == i).peekable();
                    if hosts.is_empty() && entries.peek().is_none() { return false; }
                    if !entries.all(|(_, e)| {
                        crate::native_macros::find(e).is_ok_and(|n| n.is_some() || !hosts.is_empty())
                    }) { return false; }
                }
            }
            active.iter().all(|(&k, &i)| {
                let c = &self.crates[k];
                if c.proc_macro { return true; }
                let actual = edges(i).iter().filter_map(|(d, _)| live[*d].then_some(*d)).collect::<BTreeSet<_>>();
                actual == c.image_deps.iter().filter_map(|&d| active.get(&(d as usize)).copied()).collect()
            })
        });
        if registered { return Ok(()); }
        if hosts.is_empty() {
            // No complete host graph was available when publishing.
            let flags = ["--bin".into(), package.to_string(), "--offline".into()];
            let unify = crate::provided::unify_groups(None);
            let units = unitgraph::unit_graph(session, workspace, package, &flags, false, &unify)?;
            let graph = unitgraph::load(&units, false, false)?;
            return self.register_macros(session, graph, Some(envs)).map(|_| ());
        }
        let host: BTreeMap<_, _> = hosts.iter().map(|h| (h.krate as usize, h)).collect();
        let mut order: Vec<_> = hosts.iter().map(|h| h.krate as usize).collect();
        order.extend((0..self.crates.len()).filter(|k| needed[*k] && !host.contains_key(k)));
        let index: BTreeMap<_, _> = order.iter().enumerate().map(|(i, &k)| (k, i)).collect();
        let mut units = Vec::with_capacity(order.len());
        let mut cfgs = Vec::with_capacity(order.len());
        let mut vars = Vec::with_capacity(order.len());
        for &k in &order {
            let c = &self.crates[k];
            let rebind = |(d, alias): &(u32, String)| (index[&(*d as usize)], alias.clone());
            let h = host.get(&k);
            let mut deps = Vec::new();
            if let Some(h) = h.filter(|_| stripped(c)) {
                deps.extend(h.target_deps.as_ref().unwrap_or(&h.deps).iter().map(rebind));
            } else {
                for (alias, name) in &c.deps {
                    let d = super::demand::dependency(k as u32, name, &self.crates)? as usize;
                    if d != k && needed[d] { deps.push((index[&d], alias.clone())); }
                }
            }
            let root = h.map_or(&c.root, |h| &h.root);
            let path = anchors.unanchored(root).ok_or("missing CodeDB macro root")?;
            if let Some(h) = h {
                let source = std::path::Path::new(path.as_ref());
                let allowed = match anchors.anchored(&path) {
                    Some(key) if key == *root => key.starts_with("\0ws\0") || key.starts_with("\0std\0")
                        || h.registry && key.starts_with("\0cargo\0registry/"),
                    None => crate::vfs::is_under_normalized(&path, &crate::vfs::normalize_path(workspace)),
                    _ => false,
                };
                if !allowed || !source.is_absolute() || path.contains('\0') || crate::vfs::normalize_path(&path) != path
                    || crate::native_macros::required(&c.name) && !source.ends_with("src/lib.rs") {
                    return Err(format!("invalid CodeDB macro root for {}", c.name));
                }
            }
            units.push(crate::crates::CrateUnit {
                name: c.name.clone(), src_path: path.into_owned(),
                edition: c.edition, deps, features: Vec::new(), proc_macro: c.proc_macro, bin: c.is_bin,
                harness: c.harness, build_script: false, version: String::new(), registry: h.is_some_and(|h| h.registry),
                host_only: false, host: h.map(|h| crate::crates::HostUnit {
                    features: h.features.clone(), build_outputs: None,
                    deps: h.deps.iter().map(rebind).collect(),
                }),
            });
            cfgs.push(h.map(|h| h.cfgs.clone()).unwrap_or_default());
            vars.push(h.map(|h| h.env.clone()).unwrap_or_default());
        }
        macro_reg::register_and_strip(session, &mut units, &crate::std_dir(), false)?;
        macro_reg::set_build_outputs(session, &units, &cfgs, &vars, &[]);
        Ok(())
    }

    /// The program sees empty crates for proc-macro producers. Rebuild their host
    /// graph from the manifests on first demand, before pinning the registration.
    /// The caller checks every reconstructed target node against the sealed root.
    pub(crate) fn desktop_macro_envs(&self, session: &Arc<crate::Session>, workspace: &str,
        package: &str, flags: &[String]) -> Result<BTreeMap<CrateLogicalId, Arc<CrateEnv>>, String> {
        if !self.crates.iter().any(|c| c.proc_macro) { return Ok(BTreeMap::new()); }
        let std = crate::std_dir();
        let unify = crate::run::unify_for(session, package, false);
        let units = unitgraph::unit_graph(session, workspace, package, flags, false, &unify)?;
        let units = crate::run::with_sysroot_proc_macro(units, &std);
        let graph = unitgraph::load(&units, false, session.options.allow_c)?;
        self.register_macros(session, graph, None)
    }

    pub(super) fn register_macros(&self, session: &Arc<crate::Session>, mut graph: unitgraph::Graph,
        recorded: Option<&[Option<super::RecordedEnv>]>) -> Result<BTreeMap<CrateLogicalId, Arc<CrateEnv>>, String> {
        let std = crate::std_dir();
        crate::crates::apply_substitutes(session, &mut graph.crates, &std, recorded.is_none())?;
        // A distinct host-side script has no target delta to replay.
        let host: Vec<_> = graph.build_scripts.iter().filter(|s| s.host)
            .map(|s| graph.crates[s.krate].name.as_str()).collect();
        if !host.is_empty() && macro_reg::macro_closure_reaches(&host) {
            return Err("unrecorded host build outputs for CodeDB macros".into());
        }
        let anchors = crate::dirs::Anchors::current(&std);
        let mut saved: BTreeMap<_, _> = self.crates.iter().enumerate().map(|(k, c)| ((c.name.clone(), c.root.clone()), (k, c))).collect();
        let mut ids = Vec::new();
        let mut cfgs = Vec::new();
        for (i, unit) in graph.crates.iter().enumerate() {
            let path = anchors.anchored(&unit.src_path).unwrap_or_else(|| unit.src_path.clone());
            let (k, c) = saved.remove(&(unit.name.clone(), path)).ok_or_else(|| format!("changed CodeDB crate {}", unit.name))?;
            ids.push(CrateLogicalId(c.id.logical));
            cfgs.push(crate::cfg::CfgSet { session: session.clone(), set: c.cfg.iter().cloned().collect() });
            if let Some(recorded) = recorded {
                // Embedded generations retain complete target environments.
                graph.cfgs[i] = c.cfg.iter().cloned().collect();
                graph.env[i] = recorded[k].as_ref().map(|e| e.env_vars.clone()).unwrap_or_default();
            } else {
                graph.cfgs[i] = c.script.cfgs.clone();
                graph.env[i] = c.script.env.iter().filter_map(|(k, v)| Some((k.clone(), v.clone()?))).collect();
            }
        }
        if saved.values().any(|(_, c)| c.proc_macro) { return Err("missing CodeDB macro producer".into()); }
        macro_reg::set_build_outputs(session, &graph.crates, &graph.cfgs, &graph.env, &[]);
        if recorded.is_some() { return Ok(BTreeMap::new()); }
        let envs = graph.crate_envs(&cfgs, &crate::crates::config_env())?;
        Ok(ids.into_iter().zip(envs).collect())
    }
}

tagged! {
    MacroKind {
        0 => Rules, 1 => Derive, 2 => Attribute, 3 => ProcMacro,
        4 => Include, 5 => IncludeStr, 6 => IncludeBytes, 7 => Cfg,
        8 => CfgAttr, 9 => Path, 10 => Builtin,
    }
}

tagged! {
    Producer { 0 => Declarative, 1 => Builtin, 2 => Hosted, 3 => Native }
}

tagged! {
    Transparency { 0 => Opaque, 1 => SemiTransparent, 2 => Transparent }
}

record! {
    #[derive(Ord, PartialOrd)]
    HygieneMark {
        expansion: Digest32,
        transparency: Transparency,
        dollar_crate: CrateIdentity,
    }
}

tagged! {
    Origin {
        0 => Source { krate: CrateIdentity, file: u32, start: u32, end: u32, revision: Digest32 },
        1 => Expansion { output: Digest32, ordinal: u32 },
        2 => OutDir { path: String, content: Digest32 },
        3 => External { input: Input, content: Option<Digest32> },
    }
}

record! {
    #[derive(Ord, PartialOrd)]
    Expansion {
        kind: MacroKind,
        producer: Producer,
        producer_fingerprint: Digest32,
        name: String,
        definition: Option<DefPath>,
        defining_crate: CrateIdentity,
        edition: u16,
        hygiene: Vec<HygieneMark>,
        textual_scope: DefPath,
        position: u32,
        origins: Vec<Origin>,
        input_fingerprint: Digest32,
        env: BTreeMap<String, Option<Digest32>>,
        cfg: BTreeMap<String, bool>,
        output: Digest32,
        generated_items: Vec<DefPath>,
        generated_macros: Vec<DefPath>,
    }
}

tagged! {
    ReplayFailure { 0 => MissingInput, 1 => UntrackedProducer, 2 => UnknownHygiene }
}

tagged! {
    MacroReplay { 0 => Chain { expansions: Vec<Expansion> }, 1 => Unverifiable { reason: ReplayFailure } }
}

impl MacroReplay {
    /// Any missing observation, including in an enclosing expansion, fails
    /// closed. The map key is the scope the caller must recollect.
    pub fn can_replay(&self, mut verified: impl FnMut(&Expansion) -> bool) -> bool {
        let Self::Chain { expansions } = self else { return false };
        !expansions.is_empty() && expansions.iter().all(|e| {
            !e.name.is_empty() && !e.producer_fingerprint.is_zero() && !e.input_fingerprint.is_zero()
                && !e.output.is_zero() && !e.defining_crate.logical.is_zero() && !e.defining_crate.revision.is_zero()
                && (e.producer == Producer::Builtin || e.definition.is_some())
                && !e.origins.is_empty() && e.origins.iter().all(|o| match o {
                    Origin::Source { start, end, revision, .. } => start <= end && !revision.is_zero(),
                    Origin::Expansion { output, .. } => !output.is_zero(),
                    Origin::OutDir { path, content } => !path.is_empty() && !content.is_zero(),
                    Origin::External { content, .. } => content.is_none_or(|d| !d.is_zero()),
                }) && verified(e)
        })
    }
}

/// Recollect through the ordinary parser even for an opaque producer. Its
/// output must match the one from which this generation collected its items.
/// Hash the transcribed tokens too: a proc macro need not lex its output text.
pub(super) fn output(pf: &ParsedFile) -> Result<Option<Digest32>, Error> {
    if pf.exp_map.is_empty() && !pf.token_input { return Ok(None); }
    let mut hash = Sha256::new();
    hash.update(b"relax-expansions-v1");
    hash.update(&pf.edition.to_le_bytes());
    hash.update(&[pf.token_input as u8]);
    for data in [&pf.src[pf.src_len as usize..], pf.exp_map.bytes(), pf.rules_exp.bytes(), pf.pm_editions.bytes(),
        pf.tok_origin.bytes(), pf.body_origin.bytes(), pf.meta_origin.bytes()] {
        hash.update(&(data.len() as u64).to_le_bytes());
        hash.update(data);
    }
    let first = if pf.token_input { 0 } else { pf.toks.partition_point(|t| t.lo < pf.src_len) };
    hash.update(&((pf.toks.len() - first) as u64).to_le_bytes());
    // Feed whole SHA blocks without allocating the transcribed token stream.
    let mut batch = [0u8; 64 * 9];
    let mut used = 0;
    for token in pf.toks.iter_from(first) {
        let row = &mut batch[used..used + 9];
        row[0] = token.kind as u8;
        row[1..5].copy_from_slice(&token.lo.to_le_bytes());
        row[5..].copy_from_slice(&token.hi.to_le_bytes());
        used += 9;
        if used == batch.len() {
            hash.update(&batch);
            used = 0;
        }
    }
    hash.update(&batch[..used]);
    // Source registry IDs depend on worker arrival order. Number the origins
    // by first use here and bind each new number to its immutable snapshot.
    let mut ids = BTreeMap::new();
    hash.update(&(pf.token_origins.len() as u64).to_le_bytes());
    for row in pf.token_origins.iter() {
        let source = row.source;
        let next = u32::try_from(ids.len() + 1).map_err(|_| Error::Overflow)?;
        let id = if source.file == 0 { 0 } else { *ids.entry(source.file).or_insert(next) };
        let mut bytes = [0u8; 20];
        for (field, value) in bytes.chunks_exact_mut(4).zip([row.lo, row.hi, id, source.lo, source.hi]) {
            field.copy_from_slice(&value.to_le_bytes());
        }
        hash.update(&bytes);
        if id == next {
            let file = pf.sources().ok_or(Error::Stale)?.get(source.file).map_err(|_| Error::Stale)?;
            let anchors = relax_base::dirs::Anchors::current(&crate::std_dir());
            let name = anchors.anchored(&file.path).unwrap_or_else(|| file.path.clone());
            hash.update(&(name.len() as u64).to_le_bytes());
            hash.update(name.as_bytes());
            hash.update(&sha256(&file.src));
        }
    }
    Ok(Some(Digest32(hash.finish())))
}

impl CrateMeta {
    /// Check a private reparse of an unchanged file instance before binding
    /// any of its generated definitions. Never borrow S's offsets for an edit.
    pub fn verify_replay(&self, instance: u32, parsed: &ParsedFile) -> Result<u64, Error> {
        let file = self.files.get(&instance).ok_or(Error::Corrupt("replay file"))?;
        if parsed.src.with_authored(parsed.src_len as usize, sha256) != file.source.0
            || output(parsed)? != self.replay.get(&instance).copied() {
            return Err(Error::Stale);
        }
        Ok(parsed.exp_map.len() as u64)
    }
}

#[cfg(test)]
pub(super) fn register_serde() {
    use crate::macro_reg::{Entry, Kind, Reg, UnitInfo};
    crate::pmhost::install();
    let libs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap();
    let mut reg = Reg::default();
    for (name, dir, deps) in [
        ("makepad_micro_proc_macro", "micro_proc_macro", &[][..]),
        ("makepad_micro_serde_derive_impl", "micro_serde/derive_impl", &[0usize][..]),
        ("makepad_micro_serde_derive", "micro_serde/derive", &[0, 1][..]),
        ("example", "example", &[2][..]),
    ] {
        let deps = deps.iter().map(|&i| (i, reg.units[i].name.clone())).collect();
        reg.units.push(UnitInfo { name: name.into(), src_path: libs.join(dir).join("src/lib.rs").to_string_lossy().into_owned(),
            edition: 2021, features: vec![], deps, proc_macro: dir == "micro_serde/derive", harness: false, registry: false,
            cfgs: vec![], env: vec![] });
    }
    reg.derives.push(("SerBin".into(), Entry { unit: 2, fname: "derive_ser_bin".into(), kind: Kind::Derive }));
    crate::macro_reg::REG.with(|r| *r.borrow_mut() = Some(reg));
    crate::native_macros::prepare().unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pmhost::ReplayScope;
    use std::sync::Arc;

    #[test]
    fn nested_rules_and_native_derive_replay_with_the_same_hygiene() {
        isolated_test!(nested_rules_and_native_derive_replay_with_the_same_hygiene);
        register_serde();
        let sess = Arc::new(crate::Session::default());
        let cfg = crate::cfg::CfgSet::host(&sess, &[]);
        let parse = || {
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("example", "example.rs", "example", &cfg));
            let scope = crate::macros::MacroScope::new(Arc::default());
            let input = br#"
                macro_rules! leaf { ($n:ident) => { pub fn $n() -> u32 { 42 } } }
                macro_rules! outer { () => { leaf!(generated); } }
                outer!();
                #[derive(SerBin)] pub struct Record { value: u32 }
            "#;
            crate::parser::parse_owned_ctx(&sess, input.to_vec(), None, 2021, Some(scope), "example", Some(ctx), false).unwrap().0
        };
        let eager = parse();
        assert_eq!(eager.rules_exp.len(), 2);
        assert!(!eager.pm_editions.is_empty());
        assert!(std::str::from_utf8(&eager.src[eager.src_len as usize..]).unwrap().contains("ser_bin"));
        let proof = output(&eager).unwrap().unwrap();
        let macros = ReplayScope::enter();
        let mut again = parse();
        assert_eq!(output(&again), Ok(Some(proof)));
        assert!(!crate::pmhost::world_alive());
        macros.validate().unwrap();
        again.pm_editions = Default::default();
        assert_ne!(output(&again), Ok(Some(proof)));
        crate::native_macros::prepare().unwrap();
        assert!(macros.validate().is_err());
    }
}

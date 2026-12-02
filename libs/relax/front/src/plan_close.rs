//! The planner's closing half: what discovery found is merged in crate order, the demand's
//! roots are collected, the closure selects what they reach, and the result is certified.

use super::*;
use super::plan_outline::{DiscoveredCrate, Outlined, PlanCx};

/// What discovery found across the crates, in crate order.
#[derive(Default)]
pub(super) struct Discovered {
    /// every scanned file: (crate, path, module, scan)
    pub rust: Vec<(usize, String, String, Arc<Scanned>)>,
    pub inputs: HashMap<String, u128>,
    pub probes: Vec<(String, bool)>,
    /// the module scopes loaded whole
    pub forced: BTreeSet<String>,
}

/// The scanned files' text and tokens by (crate, path, module).
pub(super) type Sources<'r> = HashMap<(usize, &'r str, &'r str), (&'r ScanBytes, &'r crate::arena::Arena<Tok>)>;

pub(super) fn sources_of(rust: &[(usize, String, String, Arc<Scanned>)]) -> Sources<'_> {
    rust.iter().map(|(ci, path, module, scan)|
        ((*ci, path.as_str(), module.as_str()), (&scan.src, &scan.toks))).collect()
}

/// Merges each crate's discovery into the names and parts, in crate order.
#[inline(never)]
pub(super) fn merge_discovered(cx: &PlanCx<'_>, discovered: Vec<DiscoveredCrate>, names: &mut Names, parts: &mut [DemandPart]) -> Discovered {
    let mut found = Discovered::default();
    for (ci, scans, _aliases, local_names) in discovered {
        use std::fmt::Write as _;
        let c = &cx.crates[ci];
        let mut trace = String::new();
        {
            let _profile = crate::load_profile::span(cx.profile, "rust-demand-merge-names", &c.name);
            names.merge(local_names);
        }
        let _profile = crate::load_profile::span(cx.profile, "rust-demand-merge-files", &c.name);
        if cx.rust_lazy { parts[ci].scans = scans.clone(); }
        for (path, module, hash, scan, _parameters, opaque) in scans {
            if let Some(hash) = hash { found.inputs.insert(path.clone(), hash); }
            let Some(scan) = scan else { found.forced.insert(module.clone()); continue; };
            found.probes.extend(scan.probes.iter().cloned());
            if cx.profile {
                for (child, _, _) in &scan.children { let _ = writeln!(trace, "context-parent: {:?} {:?}", child, path); }
                if path == c.root { let _ = writeln!(trace, "context-root: {:?} {:?}", path, c.name); }
                for (name, line) in opaque { let _ = writeln!(trace, "context-opaque: {:?} {:?} {}", path, name, line); }
            }
            found.rust.push((ci, path, module, scan));
        }
        // Preserve source order without making every formatted fragment a
        // separate stderr write on the profiled cold path.
        if !trace.is_empty() { eprint!("{trace}"); }
    }
    found
}

/// Forces whole what the outline could not index, with the references of the output it could.
#[inline(never)]
fn force_unindexed(cx: &PlanCx<'_>, names: &Names, files: &mut [FileIndex], outlined: &Outlined, sources: &Sources<'_>, forced: &mut BTreeSet<String>, demands: &mut BTreeSet<String>) {
    if cx.rust_lazy {
        // Index compiler-owned derives and supported local macro output.
        // Unknown output still retains the crate and dependencies: its
        // references need not occur in the invocation's input. Global items
        // and certified output need only their file and indexed references.
        for file in files {
            let mut outputs = Vec::new();
            let reason = if let Some(failed) = outlined.get(&(file.ci, file.path.clone(), file.module.clone())).and_then(|f| f.failed.as_ref()) {
                if *failed { Some(("unindexed item expansion", true)) }
                else { Some(("outlined expansion surface", false)).filter(|_| global_items(&sources[&(file.ci, file.path.as_str(), file.module.as_str())].0, &sources[&(file.ci, file.path.as_str(), file.module.as_str())].1)) }
            } else { match sources.get(&(file.ci, file.path.as_str(), file.module.as_str())) {
                Some((src, toks)) => rust_eager_reason(src, toks, names, file.ci, &file.module, &mut outputs, &file.path, cx.profile),
                None => Some(("unavailable or multiply mounted outline", true)),
            }};
            for (module, text, tokens) in outputs {
                demands.extend(names.references(file.ci, &module, text.as_bytes(), &tokens));
                crate::why::event("rs-output-index", &file.path, 0, &module, None);
            }
            if let Some((why, dependencies)) = reason {
                file.force = true;
                crate::why::event("rs-eager", &file.path, 0, "", Some(crate::why::Cause::new(&file.path, 1, "outline-fallback", why)));
                if cx.profile { eprintln!("rs-eager: {:?} {why}; dependencies={dependencies}", file.path); }
                if dependencies {
                    for ci in forced_crates(cx.crates, &cx.by_name, file.ci) { forced.insert(cx.crates[ci].name.clone()); }
                }
            }
        }
    }
}

/// The names the closure starts from; `forced` gains the scopes loaded whole.
#[inline(never)]
pub(super) fn demand_roots(cx: &PlanCx<'_>, names: &Names, files: &mut [FileIndex], outlined: &Outlined, sources: &Sources<'_>,
    rust: &[(usize, String, String, Arc<Scanned>)], forced: &mut BTreeSet<String>,
) -> BTreeSet<String> {
    let mut demands = BTreeSet::new();
    force_unindexed(cx, names, files, outlined, sources, forced, &mut demands);
    if cx.rust_lazy { demands.extend(names.implicit_demands()); }
    for c in cx.crates {
        // A crate built with `--test` (cfg(test): `makepad test`) is entered at its `#[test]`
        // fns, wherever they are: all of its own items are demanded, its dependencies' only
        // as they reach them.
        if c.cfg.set.iter().any(|x| x == "test") { forced.insert(c.name.clone()); }
    }
    for ci in 0..cx.crates.len() {
        // The runtime looks up main even when the root only glob-reexports
        // it. No authored identifier at that root seeds this demand.
        demands.extend(names.entry(ci, "main"));
    }
    let references_profile = crate::load_profile::span(cx.profile, "rust-demand-rust-refs", "load");
    forced.extend(opaque_module_scopes(names, rust));
    drop(references_profile);
    demands
}

/// The closure's roots: the demanded names, the scopes loaded whole and the first crate the
/// closure selects among.
pub(super) struct Roots {
    pub demands: BTreeSet<String>,
    pub forced: BTreeSet<String>,
    pub lazy_from: usize,
}

/// The planned files as the closure takes them.
#[inline(never)]
fn closure_inputs<'f>(cx: &PlanCx<'_>, names: &Names, files: &'f [FileIndex], unindexed: &[bool], parts: &[DemandPart],
    outlined: &'f Outlined, sources: &Sources<'f>, roots: &Roots,
) -> Vec<items::FileInput<'f>> {
    let Roots { forced, lazy_from, .. } = roots;
    let lazy_from = *lazy_from;
    files.iter().zip(unindexed).map(|(file, &unindexed)| {
        let surface = sources.get(&(file.ci, file.path.as_str(), file.module.as_str())).map(|(src, toks)| (&src[..], &toks[..]));
        let force = forced.iter().any(|scope| demand::within(&file.module, scope)) || surface.is_some() && unindexed;
        let items = parts[file.ci].items.get(&(file.path.clone(), file.module.clone())).cloned().unwrap_or_else(|| {
            let mut items = Vec::new();
            if let Some((src, toks)) = surface { items::split(src, toks, 0, toks.len(), &file.module, &mut items); }
            items::qualify(names, file.ci, &mut items);
            Arc::new(items)
        });
        items::FileInput { ci: file.ci, path: &file.path, module: &file.module, index: file, surface, items,
            eager_bodies: outlined.get(&(file.ci, file.path.clone(), file.module.clone())).and_then(|f| f.eager.as_ref()), force, root: file.path == cx.crates[file.ci].root || file.ci < lazy_from }
    }).collect()
}

/// The crates whose outline was rebuilt.
fn report_edited(cx: &PlanCx<'_>, parts: &[DemandPart], edited: &[usize], roots: &Roots) {
    let Roots { demands, forced, lazy_from } = roots;
    let lazy_from = *lazy_from;
    let surface = edited.iter().filter(|&&ci| cx.previous.get(ci).and_then(|p| p.as_ref()).is_none_or(|old| old.surface_id != parts[ci].surface_id)).map(|&ci| cx.crates[ci].name.as_str()).collect::<Vec<_>>();
    let transfer = edited.iter().filter(|&&ci| cx.previous.get(ci).and_then(|p| p.as_ref()).is_none_or(|old| !parts[ci].same_transfer(old))).map(|&ci| cx.crates[ci].name.as_str()).collect::<Vec<_>>();
    let roots = cx.previous.first().and_then(|p| p.as_ref()).and_then(|p| p.roots.as_ref()).map(|(s, f, p)| (s == demands, f == forced, *p == lazy_from));
    eprintln!("rust-demand-local: previous {}/{} edited {:?} surface changed {:?} transfer changed {:?} roots (seeds, forced, prefix) {:?}",
        cx.previous.iter().filter(|p| p.is_some()).count(), cx.crates.len(), edited.iter().map(|&ci| cx.crates[ci].name.as_str()).collect::<Vec<_>>(), surface, transfer, roots);
}

/// Whether the edited crates' surfaces, transfers and the closure's roots are as stored: then
/// their selection alone can be recomputed.
fn local_candidate(cx: &PlanCx<'_>, parts: &[DemandPart], edited: &[usize], roots: &Roots) -> bool {
    let Roots { demands, forced, lazy_from } = roots;
    let lazy_from = *lazy_from;
    let previous = &cx.previous;
    previous.len() == cx.crates.len() && previous.iter().all(Option::is_some)
        && !edited.is_empty() && edited.iter().all(|&ci| previous[ci].as_ref().is_some_and(|old| old.surface_id == parts[ci].surface_id && parts[ci].same_transfer(old)))
        && previous[0].as_ref().and_then(|p| p.roots.as_ref()).is_some_and(|(old_seeds, old_forced, prefix)|
            old_seeds == demands && old_forced == forced && *prefix == lazy_from)
}

/// The closure over the edited crates' files from the stored boundary: (their indexes into
/// `files`, their selection).
#[inline(never)]
fn local_selection(cx: &PlanCx<'_>, names: &mut Names, files: &[FileIndex], inputs: &[items::FileInput<'_>], parts: &mut [DemandPart],
    reused: &[bool], roots: &Roots, implicit: &BTreeSet<String>,
) -> Option<(Vec<usize>, items::Closure)> {
    let previous = &cx.previous;
    let delta = previous[0].as_ref().and_then(|p| p.closure_delta.as_deref()).and_then(demand::ClosureDelta::decoded)?;
    names.apply_closure_delta(&delta);
    let mut incoming = part::Boundary::default();
    for (_, old) in previous.iter().enumerate().filter(|&(ci, _)| reused[ci]) {
        incoming.extend(&old.as_ref().unwrap().boundary);
    }
    let selected = files.iter().enumerate().filter_map(|(f, file)| (!reused[file.ci]).then_some(f)).collect::<Vec<_>>();
    let mut local_inputs = selected.iter().map(|&f| inputs[f].clone()).collect::<Vec<_>>();
    let result = items::closure(names, &mut local_inputs, roots.demands.clone(), implicit, jobs(), cx.profile, parts, Some(&incoming));
    Some((selected, result))
}

/// The stored selection with the edited crates' files recomputed.
fn kept_closure(cx: &PlanCx<'_>, files: &[FileIndex], parts: &[DemandPart], reused: &[bool], selected: &[usize], local: items::Closure) -> items::Closure {
    let mut reached = files.iter().map(|file| reused[file.ci] && cx.previous[file.ci].as_ref().unwrap().reached.contains(&file.path)).collect::<Vec<_>>();
    let mut reasons = vec![("stored-boundary".into(), String::new()); files.len()];
    for (i, &f) in selected.iter().enumerate() { reached[f] = local.reached[i]; reasons[f] = local.reasons[i].clone(); }
    items::Closure { reached, reasons, items: parts.iter().map(|p| p.counts.0).sum(), used_items: parts.iter().map(|p| p.counts.1).sum(), parents: Vec::new() }
}

/// Adds the files the closure reached to the plan.
fn publish_reached(cx: &PlanCx<'_>, files: &[FileIndex], inputs: &[items::FileInput<'_>], result: &items::Closure, reached: &mut BTreeSet<(usize, String)>) {
    let _publish_profile = crate::load_profile::span(cx.profile, "rust-demand-closure-publish", "load");
    for (f, file) in files.iter().enumerate() {
        if !result.reached[f] { continue; }
        if cx.profile { eprintln!("context-reach: {:?} {:?} {:?} {:?}", file.path, result.reasons[f].0, result.reasons[f].1, if inputs[f].force { "forced" } else { "" }); }
        if let Some(Some((from, key))) = result.parents.get(f) {
            eprintln!("context-reach-edge: {:?} {:?} {:?}", file.path, from.map_or("<seed>", |g| files[g].path.as_str()), key);
        }
        reached.insert((file.ci, file.path.clone()));
    }
    if cx.profile { eprintln!("rs-items: items={} used={}", result.items, result.used_items); }
}

/// The item-level closure: a reached file declares its items; only used items (and their
/// impls/members) add references. Marks the reached files; returns the stored closure delta
/// when the stored selection was kept.
#[inline(never)]
pub(super) fn select_reached(cx: &PlanCx<'_>, names: &mut Names, files: &[FileIndex], unindexed: &[bool], parts: &mut [DemandPart],
    reused: &[bool], outlined: &Outlined, sources: &Sources<'_>, roots: &Roots, reached: &mut BTreeSet<(usize, String)>,
) -> Option<Arc<demand::ClosureDelta>> {
    let profile = cx.profile;
    let crates = cx.crates;
    let previous = &cx.previous;
    let inputs_profile = crate::load_profile::span(profile, "rust-demand-closure-inputs", "load");
    let mut inputs = closure_inputs(cx, names, files, unindexed, parts, outlined, sources, roots);
    let implicit = names.implicit_demands().into_iter().filter(|name| names.is_trait(name)).collect::<BTreeSet<_>>();
    drop(inputs_profile);
    let edited = (0..crates.len()).filter(|&ci| !reused[ci]).collect::<Vec<_>>();
    if profile { report_edited(cx, parts, &edited, roots); }
    let local_result = if local_candidate(cx, parts, &edited, roots) {
        let _local = crate::load_profile::span(profile, "rust-demand-local-selection", "edited crates");
        local_selection(cx, names, files, &inputs, parts, reused, roots, &implicit)
    } else { None };
    // All names are compared, even if another crate also supplied them.
    // Equal aggregate outputs alone do not prove the least fixed point:
    // old incoming demands can keep a cycle alive after its root is
    // removed. The transfer check certifies the unchanged subscriptions
    // too. Uncertified structural edits restart from current roots.
    let tried_local = local_result.is_some();
    let local_result = local_result.filter(|_| edited.iter().all(|&ci|
        parts[ci].boundary.same_outgoing(&previous[ci].as_ref().unwrap().boundary, &crates[ci].name)));
    let mut kept_delta = None;
    let result = if let Some((selected, local)) = local_result {
        // the namespaces are the stored ones plus the stored closure delta: the recording
        // keeps that delta (Recording::kept_delta) instead of rebuilding every namespace
        kept_delta = previous[0].as_ref().and_then(|p| p.closure_delta.clone());
        if profile { eprintln!("rust-demand-boundary: unchanged; edited={} retained={} closure=skipped", edited.len(), crates.len() - edited.len()); }
        kept_closure(cx, files, parts, reused, &selected, local)
    } else {
        if profile && !previous.is_empty() { eprintln!("rust-demand-boundary: changed or unavailable; full closure"); }
        let _full = crate::load_profile::span(profile, "rust-demand-closure", "load");
        if tried_local {
            *names = Names::new(crates);
            for (ci, part) in parts.iter().enumerate() { names.restore(ci, &part.namespace, false).expect("current outline namespace"); }
            names.finish_prepare();
        }
        items::closure(names, &mut inputs, roots.demands.clone(), &implicit, jobs(), profile, parts, None)
    };
    parts[0].roots = Some((roots.demands.clone(), roots.forced.clone(), roots.lazy_from));
    publish_reached(cx, files, &inputs, &result, reached);
    kept_delta
}

/// What certifies a plan: every input and probe, in a fixed order, and their fingerprint.
pub(super) struct Certificate {
    pub inputs: Vec<(String, u128)>,
    pub probes: Vec<(String, bool)>,
    pub late_inputs: Vec<(String, u8, String, u128)>,
    pub fingerprint: u128,
}

/// Lowering may discover additional include/schema inputs. Certify those too, and validate
/// them before the warm demand/image restoration path. Read each crate's dependency set once
/// for both certificates. The old consumer pass and per-part pass repeated the shared
/// host-path filtering.
#[inline(never)]
pub(super) fn certify(cx: &PlanCx<'_>, graph: u128, mut inputs: HashMap<String, u128>, mut probes: Vec<(String, bool)>, parts: &[DemandPart], reused: &[bool]) -> Certificate {
    let _inputs_profile = crate::load_profile::span(cx.profile, "rust-demand-certify-inputs", "load");
    for ci in (0..cx.crates.len()).filter(|&ci| reused[ci]) {
        inputs.extend(parts[ci].inputs.iter().cloned());
        probes.extend(parts[ci].probes.iter().cloned());
    }
    probes.sort_unstable();
    probes.dedup();
    let inputs = by_path(inputs);
    let late_inputs = crate::sip::late_inputs();
    let mut hash = crate::sip::Sip128::new();
    hash.str("source-demand-v24-impl-declarations");
    hash.u128(graph);
    for (p, h) in &inputs { hash.str(&crate::dirs::anchored(p)); hash.u128(*h); }
    for (p, exists) in &probes { hash.str(&crate::dirs::anchored(p)); hash.u8(*exists as u8); }
    for (c, kind, name, content) in &late_inputs {
        hash.str(c); hash.u8(*kind);
        if crate::sip::late_base(*kind) == crate::sip::LATE_FILE { hash.str(&crate::dirs::anchored(name)); } else { hash.str(name); }
        hash.u128(*content);
    }
    let fingerprint = hash.finish128();
    Certificate { inputs, probes, late_inputs, fingerprint }
}

/// Each part's own certificate; a part whose inputs differ from its recorded ones loses its key.
#[inline(never)]
pub(super) fn certify_parts(cx: &PlanCx<'_>, parts: &mut [DemandPart], reused: &[bool], late_inputs: &[(String, u8, String, u128)]) {
    let _profile = crate::load_profile::span(cx.profile, "rust-demand-certify-parts", "load");
    for (ci, part) in parts.iter_mut().enumerate() {
        let _profile = crate::load_profile::span(cx.profile, "rust-demand-certify-part", &cx.crates[ci].root);
        let mut own = part.scans.iter().filter_map(|(p, _, hash, ..)| hash.map(|h| (p.clone(), h))).collect::<HashMap<_, _>>();
        // the files the scanned ones `include!` are inputs too (relax issue 173)
        own.extend(part.scans.iter().filter_map(|(_, _, _, scan, ..)| scan.as_ref()).flat_map(|s| s.included.iter().cloned()));
        let mut probes = part.scans.iter().filter_map(|(_, _, _, scan, ..)| scan.as_ref())
            .flat_map(|s| s.probes.iter().cloned()).collect::<Vec<_>>();
        // Retain validated schema reads even when restored outlines did
        // not ask the Context to read them again this invocation.
        if reused[ci] {
            own.extend(part.inputs.iter().cloned());
            probes.extend(part.probes.iter().cloned());
        }
        let own = by_path(own);
        probes.sort_unstable();
        probes.dedup();
        let late = late_inputs.iter().filter(|(c, ..)| c == &cx.crates[ci].name).cloned().collect::<Vec<_>>();
        if part.inputs != own || part.probes != probes || part.late_inputs != late { part.key = 0; }
        part.inputs = own;
        part.probes = probes;
        part.late_inputs = late;
    }
}

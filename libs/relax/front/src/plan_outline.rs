//! The planner's outline half: crates are discovered on workers, their files are expanded ahead
//! on shared workers, and they are published in load order against the real macro table, which
//! leaves each crate's namespace bound, its files indexed and its part recorded.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// What every phase of one planning pass reads.
pub(super) struct PlanCx<'a> {
    pub crates: &'a [PreCrate],
    pub contexts: &'a [Arc<crate::source_context::Context>],
    /// `crate_indices_by_name`
    pub by_name: HashMap<&'a str, Vec<usize>>,
    pub early: &'a EarlyCrates,
    /// each crate's dependencies earlier in load order
    pub dependency_crates: Vec<Vec<usize>>,
    /// the stored parts of an earlier pass, and of them the ones current for this one
    pub previous: Vec<Option<Arc<DemandPart>>>,
    pub saved: Vec<Option<Arc<DemandPart>>>,
    pub predecoded: Arc<demand::Predecoded>,
    pub rust_lazy: bool,
    pub profile: bool,
    pub verify_restore: bool,
}

/// What the outline leaves for the closure.
pub(super) struct Outline {
    pub names: Names,
    pub parts: Vec<DemandPart>,
    pub files: Vec<FileIndex>,
    /// per file of `files`: it has an item the index does not see
    pub unindexed: Vec<bool>,
    /// per crate: its stored part's outline was taken
    pub reused: Vec<bool>,
    pub outlined: Outlined,
}

/// Discovers the crates on workers and, for a lazy load, outlines them in load order.
#[inline(never)]
pub(super) fn discover_and_outline(cx: &PlanCx<'_>, names: Names, parts: Vec<DemandPart>) -> (Outline, Vec<DiscoveredCrate>) {
    let crates = cx.crates;
    let mut out = Outline { names, parts, files: Vec::new(), unindexed: Vec::new(), reused: vec![false; crates.len()], outlined: Outlined::new() };
    // Crate scans share only immutable source snapshots. Publish the
    // results in crate/DFS order, preserving lexical macro precedence.
    let next_crate = AtomicUsize::new(0);
    let template = out.names.fork();
    let discovery = Discovery::new(crates.len());
    let mut discovered = (0..crates.len()).map(|_| None).collect::<Vec<_>>();
    let queue = OutlineQueue::default();
    // Workers claim crates in order; publication takes crate k as soon as its discovery is in.
    crate::pool::scope(|workers| {
        let handles = (0..jobs().min(crates.len())).map(|_| {
            let (template, next_crate, discovery) = (&template, &next_crate, &discovery);
            workers.spawn(move || discover_crates(cx, template, next_crate, discovery))
        }).collect::<Vec<_>>();
        if cx.rust_lazy {
            let _profile = crate::load_profile::span(cx.profile, "rs-outline-expand", "load");
            // (the workers end with the queue, also when publication panics)
            let finish = OutlineFinish(&queue);
            for _ in 0..jobs() {
                let queue = &queue;
                workers.spawn(move || expand_queued(cx, queue));
            }
            let mut publication = Publication { cx, queue: &queue, out: &mut out, table: Default::default(), started: (0..crates.len()).map(|_| None).collect(), identities: Vec::new() };
            for k in 0..discovered.len() {
                if discovered[k].is_none() {
                    discovered[k] = Some(discovery.wait(k, cx.profile, &crates[k].name));
                }
                publication.start_ahead(k, &mut discovered, &discovery);
                publication.publish(discovered[k].as_mut().expect("context discovery worker"));
            }
            drop(finish);
        }
        for handle in handles { handle.join().expect("context discovery worker"); }
        if !cx.rust_lazy {
            for (ci, entry) in discovered.iter_mut().enumerate() { *entry = discovery.take(ci); }
        }
    });
    let discovered = discovered.into_iter().map(|entry| entry.expect("context discovery worker")).collect();
    (out, discovered)
}

/// One discovery worker: claims crates in order and scans each one's files (a stored part's
/// scans are taken as they are).
#[inline(never)]
fn discover_crates(cx: &PlanCx<'_>, template: &Names, next_crate: &AtomicUsize, discovery: &Discovery) {
    let _discovery = DiscoveryWorker(discovery);
    let _mem = crate::memstat::tag(crate::memstat::Tag::Planner);
    loop {
        let ci = next_crate.fetch_add(1, Relaxed);
        let Some(c) = cx.crates.get(ci) else { break };
        let _profile = crate::load_profile::span(cx.profile, "rust-demand-crate", &c.name);
        if let Some(part) = cx.saved.get(ci).and_then(Option::as_ref) {
            discovery.put((ci, part.scans.clone(), part.aliases.clone(), template.fork()));
            continue;
        }
        let (scans, aliases, local_names) = discover_crate(c, ci, &cx.contexts[ci], template, cx.rust_lazy, cx.profile);
        discovery.put((ci, scans, aliases, local_names));
    }
}

/// One expansion worker: expands the queued crates' files until the queue ends.
#[inline(never)]
fn expand_queued(cx: &PlanCx<'_>, queue: &OutlineQueue) {
    let profile = cx.profile;
    let _mem = crate::memstat::tag(crate::memstat::Tag::Planner);
    while let Some((job, i)) = queue.next() {
        let c = &cx.crates[job.ci];
        let _reads = cx.contexts[job.ci].bind_source_reads();
        let (path, module, scan) = job.inputs[i].lock().unwrap().take().expect("each input is expanded once");
        let _profile = crate::load_profile::span(profile, "rust-demand-outline-worker", &path);
        let expanded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(test)]
            if failure_tests::OUTLINE_PANICS.lock().unwrap().iter().any(|p| path.ends_with(p.as_str())) {
                panic!("test: the outline expansion of {path} panics");
            }
            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new(&c.name, &path, &module, &c.cfg));
            let src = &scan.src[..];
            let mut toks = crate::parser::lazy_bodies::Toks::from(&scan.toks[..]);
            if !toks.last().is_some_and(|t| t.kind == T::Eof) {
                toks.push(Tok { kind: T::Eof, lo: src.len() as u32, hi: src.len() as u32 });
            }
            let surface = crate::parser::rs_expand::expand(src, toks, c.edition, ctx, job.base.clone());
            Some(OutlineIndexes::new(surface, &scan.src, profile, &path))
        }));
        drop(scan);
        match expanded {
            Ok(surface) => { job.ready.0.lock().unwrap_or_else(|e| e.into_inner()).surfaces.insert((path.clone(), module.clone()), surface); }
            Err(panic) => {
                job.ready.0.lock().unwrap_or_else(|e| e.into_inner()).failed.get_or_insert(path.clone());
                job.ready.1.notify_all();
                std::panic::resume_unwind(panic);
            }
        }
        job.ready.1.notify_all();
    }
}

/// A crate expanding ahead of its publication: its job, the macro definitions its scans
/// published to the job's table (per scan) and its modules.
type Started = (Arc<OutlineJob>, Vec<Vec<crate::macros::MacroRef>>, Arc<crate::macros::CrateMods>);

/// The ordered half of the outline: crate by crate in load order, against the real macro table.
/// Crates expand on shared workers once their dependencies are started or published. The
/// speculative base has their scanned names, but lacks macros and uses added by their
/// expansions. Publication replays every surface against the real table, catching those
/// differences.
struct Publication<'o, 'a> {
    cx: &'o PlanCx<'a>,
    queue: &'o OutlineQueue,
    out: &'o mut Outline,
    /// Shared like Program::macros: snapshots are Arc clones; a write copies the table only
    /// while a snapshot still shares it.
    table: Arc<crate::macros::MacroTable>,
    started: Vec<Option<Started>>,
    /// the published crates' surface identities
    identities: Vec<u128>,
}

impl Publication<'_, '_> {
    /// Starts the expansion of the crates after `k` whose dependencies are published or started.
    #[inline(never)]
    fn start_ahead(&mut self, k: usize, discovered: &mut [Option<DiscoveredCrate>], discovery: &Discovery) {
        let cx = self.cx;
        let crates = cx.crates;
        for j in k + 1..(k + 1 + OUTLINE_AHEAD).min(discovered.len()) {
            let ready = cx.dependency_crates[j].iter().all(|&d| d < k || self.started[d].is_some());
            if self.started[j].is_some() || !ready || cx.saved.get(j).and_then(Option::as_ref).is_some() { continue; }
            if discovered[j].is_none() { discovered[j] = discovery.take(j); }
            let (before, after) = discovered.split_at_mut(j);
            let Some((_, scans, _, _)) = &mut after[0] else { continue; };
            let c = &crates[j];
            let modules = Arc::new(crate_modules(c, scans));
            let mut base = self.table.clone();
            let mut defs = Vec::with_capacity(scans.len());
            {
                let t = Arc::make_mut(&mut base);
                for i in k..j {
                    let Some((_, defs, modules)) = &self.started[i] else { continue; };
                    let (_, scans, _, _) = before[i].as_ref().expect("started crate discovery");
                    let c = &crates[i];
                    for ((_, _, _, scan, _, _), own) in scans.iter().zip(defs) {
                        let Some(scan) = scan else { continue; };
                        publish_scan_names(t, &c.name, scan, own);
                    }
                    t.add_crate(c.name.clone(), modules.clone());
                }
                for (_, _, _, scan, _, _) in scans.iter_mut() {
                    let Some(scan) = scan else { defs.push(Vec::new()); continue; };
                    let scan = Arc::make_mut(scan);
                    let own: Vec<crate::macros::MacroRef> = std::mem::take(&mut scan.defs).into_iter().map(Arc::new).collect();
                    publish_scan_names(t, &c.name, scan, &own);
                    defs.push(own);
                }
                t.add_crate(c.name.clone(), modules.clone());
                if c.name == "core" { t.s2_fmt = crate::vfs::exists(format!("{}/fmt/mod.rs", crate::program::dir_of(&c.root))); }
            }
            let job = OutlineJob::new(j, base, scans);
            self.queue.push(job.clone());
            self.started[j] = Some((job, defs, modules));
        }
    }

    /// Publishes the next crate of the load order: its stored outline when that still holds,
    /// else its files' expansions; then its namespace and its part.
    #[inline(never)]
    fn publish(&mut self, entry: &mut DiscoveredCrate) {
        let cx = self.cx;
        let (ci, scans, aliases, _) = entry;
        let ci = *ci;
        let c = &cx.crates[ci];
        let _crate_profile = crate::load_profile::span(cx.profile, "rust-demand-outline-crate", &c.name);
        let dependencies = dependency_identities(&cx.dependency_crates[ci], &self.identities);
        if self.restore(ci, scans, &dependencies) { return; }
        if cx.saved.get(ci).and_then(Option::as_ref).is_some() {
            // Its own source is unchanged but an imported surface is
            // different. Expanded scans cannot serve as authored input.
            let (fresh, fresh_aliases, _) = discover_crate(c, ci, &cx.contexts[ci], &self.out.names, cx.rust_lazy, cx.profile);
            *scans = fresh; *aliases = fresh_aliases;
        }
        if let Some(previous) = (0..ci).rev().find(|&i| cx.crates[i].name == c.name) {
            let (before, after) = self.out.parts.split_at_mut(ci);
            after[0].macros.inherit_definitions(&before[previous].macros);
        }
        let files_start = self.out.files.len();
        let job = self.job(ci, scans);
        self.publish_files(ci, &job, scans);
        Arc::make_mut(&mut self.table).seal_crate(&c.name);
        let restored = self.bind_namespace(ci, scans, aliases, &dependencies);
        self.record_part(ci, aliases, dependencies, restored, files_start);
    }

    /// Takes crate `ci`'s stored outline when its source and the surfaces it imports are as
    /// recorded.
    #[inline(never)]
    fn restore(&mut self, ci: usize, scans: &mut Vec<part::Scan>, dependencies: &[u128]) -> bool {
        let cx = self.cx;
        let c = &cx.crates[ci];
        let reusable = cx.saved.get(ci).and_then(Option::as_ref)
            .filter(|part| part.dependencies == dependencies);
        if cx.profile && reusable.is_none() && cx.saved.get(ci).and_then(Option::as_ref).is_some() {
            eprintln!("rust-demand-part-invalid: {} dependency surface", c.name);
        }
        let out = &mut *self.out;
        let Some(part) = reusable.filter(|_| cx.predecoded.take(ci).and_then(|image| out.names.restore_decoded(ci, image, false)).is_some()) else { return false; };
        let profile = cx.profile;
        *scans = part.scans.clone();
        part.macros.publish(Arc::make_mut(&mut self.table), &c.name);
        Arc::make_mut(&mut self.table).seal_crate(&c.name);
        out.files.extend(part.files.iter().cloned());
        out.unindexed.extend(part.unindexed.iter().copied());
        for ((path, module), bodies) in &part.eager { out.outlined.entry((ci, path.clone(), module.clone())).or_default().eager = Some(bodies.clone()); }
        for ((path, module), failed) in &part.failures { out.outlined.entry((ci, path.clone(), module.clone())).or_default().failed = Some(*failed); }
        out.parts[ci] = (**part).clone();
        self.identities.push(part.surface_id);
        out.reused[ci] = true;
        if profile { eprintln!("rust-demand-part: {} restored outline", c.name); }
        true
    }

    /// Crate `ci`'s expansion job: the one started ahead, its names now published to the real
    /// table, or a new one.
    #[inline(never)]
    fn job(&mut self, ci: usize, scans: &mut [part::Scan]) -> Arc<OutlineJob> {
        let c = &self.cx.crates[ci];
        match self.started[ci].take() {
            // expanding since its dependencies were published: the names it published
            // to its copy of the table go to the real one now, in the same order
            Some((job, defs, modules)) => {
                for ((_, _, _, scan, _, _), own) in scans.iter().zip(&defs) {
                    let Some(scan) = scan else { continue; };
                    for def in own { self.out.parts[ci].macros.note_definition(&c.name, def); }
                    publish_scan_names(Arc::make_mut(&mut self.table), &c.name, scan, own);
                }
                Arc::make_mut(&mut self.table).add_crate(c.name.clone(), modules);
                if c.name == "core" { Arc::make_mut(&mut self.table).s2_fmt = crate::vfs::exists(format!("{}/fmt/mod.rs", crate::program::dir_of(&c.root))); }
                job
            }
            None => {
                let modules = Arc::new(crate_modules(c, scans));
                for (_, _, _, scan, _, _) in scans.iter_mut() {
                    let Some(scan) = scan else { continue; };
                    let scan = Arc::make_mut(scan);
                    let own: Vec<crate::macros::MacroRef> = std::mem::take(&mut scan.defs).into_iter().map(Arc::new).collect();
                    for def in &own { self.out.parts[ci].macros.note_definition(&c.name, def); }
                    publish_scan_names(Arc::make_mut(&mut self.table), &c.name, scan, &own);
                }
                Arc::make_mut(&mut self.table).add_crate(c.name.clone(), modules);
                if c.name == "core" { Arc::make_mut(&mut self.table).s2_fmt = crate::vfs::exists(format!("{}/fmt/mod.rs", crate::program::dir_of(&c.root))); }
                // Expand against the prescanned environment on the shared workers.
                // Publish in source order, replaying macro lookups before using
                // a speculative surface, just as the real preload parser does.
                let job = OutlineJob::new(ci, self.table.clone(), scans);
                self.queue.push(job.clone());
                job
            }
        }
    }

    /// Publishes crate `ci`'s files in source order, each file's children after it.
    #[inline(never)]
    fn publish_files(&mut self, ci: usize, job: &OutlineJob, scans: &mut Vec<part::Scan>) {
        let cx = self.cx;
        let c = &cx.crates[ci];
        let profile = cx.profile;
        let expected = scans.iter().filter(|entry| entry.3.is_some()).map(|(path, module, ..)| (path.clone(), module.clone())).collect::<BTreeSet<_>>();
        {
            // Publish in source order as soon as each file's speculative
            // surface exists, while later files of the crate still expand.
            let take = |key: (String, String)| {
                if !expected.contains(&key) { return None; }
                let _profile = crate::load_profile::span(profile, "rust-demand-outline-wait", &key.0);
                let mut map = job.ready.0.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(surface) = map.surfaces.remove(&key) { return surface; }
                    if let Some(file) = map.failed.clone() {
                        // (not under the lock: the job's other workers still hand theirs in)
                        drop(map);
                        panic!("the demand plan's outline expansion of {file} (crate {}) panicked on its worker: the plan cannot complete", c.name);
                    }
                    map = crate::pool::wait(&job.ready.1, &job.ready.0, map).unwrap_or_else(|e| e.into_inner());
                }
            };
            let mut directories = HashMap::<String, String>::default();
            directories.insert(c.root.clone(), crate::program::dir_of(&c.root).to_owned());
            for (_, _, _, scan, _, _) in scans.iter() {
                if let Some(scan) = scan { for (path, dir, _) in &scan.children { directories.insert(path.clone(), dir.clone()); } }
            }
            let mut seen = scans.iter().map(|(path, module, ..)| (path.clone(), module.clone())).collect::<BTreeSet<_>>();
            // each file with the module files it was reached through (rustc_expand: a file
            // that includes itself through `mod` items is the loader's circular-modules error)
            let mut pending = std::mem::take(scans).into_iter().map(|entry| (entry, Vec::<String>::new())).collect::<std::collections::VecDeque<_>>();
            while let Some((mut entry, mut chain)) = pending.pop_front() {
                let (path, module, _, scan, parameters, _) = &mut entry;
                let Some(scan) = scan else { scans.push(entry); continue; };
                let _file_profile = crate::load_profile::span(profile, "rust-demand-outline-publish", path);
                // the worker's surface (the worker has let go of the scan)
                let speculative = take((path.clone(), module.clone()));
                let scan = Arc::make_mut(scan);
                {
                    for def in std::mem::take(&mut scan.defs) {
                        let def = Arc::new(def);
                        self.out.parts[ci].macros.note_definition(&c.name, &def);
                        Arc::make_mut(&mut self.table).push(def);
                    }
                    // As Program::load_file: a speculative surface whose lookups
                    // replay against the current table is kept; only a miss
                    // snapshots the table to expand again.
                    let surface = speculative
                        .filter(|surface| surface.replays(&self.table, &c.name, path, profile))
                        .unwrap_or_else(|| {
                            let _profile = crate::load_profile::span(profile, "rust-demand-outline-replay", path);
                            let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new(&c.name, path, module, &c.cfg));
                            let surface = crate::parser::rs_expand::expand(&scan.src, &scan.toks[..], c.edition, ctx, self.table.clone());
                            OutlineIndexes::new(surface, &scan.src, profile, path)
                        });
                    let OutlineIndexes { surface, index, parameters: found_parameters } = surface;
                    // an expansion that added no text keeps the file's own bytes, shared
                    let expanded_src: ScanBytes = if surface.ext.is_empty() { scan.src.clone() } else { surface.text(&scan.src).into_owned().into() };
                    *parameters = found_parameters;
                    let file = self.out.outlined.entry((ci, path.clone(), module.clone())).or_default();
                    if let Some(index) = index { file.index = Some(index); }
                    cx.contexts[ci].set_outline_reuse(path, surface.reuse.clone());
                    file.eager = Some(surface.eager_bodies);
                    file.items = Some(surface.items);
                    if profile {
                        for (name, reason) in &surface.unknown { eprintln!("rs-outline-fallback: {path:?} {name:?} {reason:?}"); }
                    }
                    file.failed = Some(!surface.unknown.is_empty());
                    // An unknown expansion forces its file's crate and every crate it depends on
                    // whole (the closure's inputs, below): when that takes in the last crate, the
                    // one the closure selects among, the load takes it in full now
                    if !surface.unknown.is_empty() && cx.crates.last().is_some_and(|last| forced_crates(cx.crates, &cx.by_name, ci).iter().any(|&k| cx.crates[k].name == last.name)) {
                        cx.early.publish(cx.crates.len());
                    }
                    for def in &surface.used.local {
                        if !self.table.defs.get(&def.name).is_some_and(|defs| defs.iter().any(|d| d.def_file == def.def_file && d.def_pos == def.def_pos)) { self.out.parts[ci].macros.note_definition(&c.name, def); Arc::make_mut(&mut self.table).push(def.clone()); }
                    }
                    if !surface.used.uses.is_empty() { Arc::make_mut(&mut self.table).add_exp_uses(&c.name, surface.used.uses); }
                    let dir = directories.get(path).cloned().unwrap_or_else(|| crate::program::dir_of(path).into());
                    let _profile = crate::load_profile::span(profile, "rust-demand-outline-scan", path);
                    if let Some(expanded) = scan_tokens(path, &dir, module, &c.name, c.edition, &c.cfg, scan.src_len,
                        expanded_src, surface.toks, &cx.contexts[ci], ScanSurface::Modules, false).into_option() { *scan = expanded; }
                }
                chain.push(path.clone());
                for (child, dir, child_module) in &scan.children {
                    directories.insert(child.clone(), dir.clone());
                    if chain.contains(child) { continue; }
                    if !seen.insert((child.clone(), child_module.clone())) { continue; }
                    let source = cx.contexts[ci].read_source(child).ok();
                    let hash = source.as_ref().map(|s| crate::crate_image::file_hash(child, &s.src));
                    let child_scan = source.and_then(|s| scan_text_mode(child, dir, child_module, &c.name, c.edition, &c.cfg, (&s.src).into(), &cx.contexts[ci], true)).map(Arc::new);
                    pending.push_back(((child.clone(), child_module.clone(), hash, child_scan, BTreeSet::new(), Vec::new()), chain.clone()));
                }
                {
                    let _profile = crate::load_profile::span(profile, "rust-demand-outline-names", path);
                    self.out.names.add(ci, module, &scan.src, &scan.toks, &scan.uses, &scan.mods, &scan.inner_macro_use);
                }
                scans.push(entry);
            }
        }
    }

    /// Binds crate `ci`'s declarations and evaluates its imports (or restores the recorded
    /// namespace: the part it came from), then indexes its files.
    #[inline(never)]
    fn bind_namespace(&mut self, ci: usize, scans: &[part::Scan], aliases: &[(String, String)], dependencies: &[u128]) -> Option<Arc<DemandPart>> {
        let cx = self.cx;
        let c = &cx.crates[ci];
        let profile = cx.profile;
        let out = &mut *self.out;
        let mut namespace_restored: Option<Arc<DemandPart>> = None;
        // The crate's declarations are final: bind them and evaluate its
        // imports now, while later crates still lower and expand.
        let _profile = crate::load_profile::span(profile, "rust-demand-namespace-crate", &c.name);
        let mut raw = aliases.iter().map(|(path, module)| (ci, path.clone(), module.clone(), false, BTreeSet::new()))
            .chain(scans.iter().map(|(path, module, _, scan, parameters, _)| match scan {
                Some(_) => (ci, path.clone(), module.clone(), false, parameters.clone()),
                None => (ci, path.clone(), module.clone(), true, BTreeSet::new()),
            })).collect::<Vec<_>>();
        raw.sort_unstable();
        for entry in &raw {
            let mut file = file_index(cx.crates, cx.contexts, &out.outlined, profile, entry);
            out.names.qualify_index(&mut file);
            out.files.push(file);
        }
        // An edit that left this crate's namespace inputs as recorded (a
        // comment, a function body) changes no binding: restore the recorded
        // namespace as an unchanged crate's part does. The recorded bindings
        // are the prepare_crate result for equal tables and equal
        // dependency surfaces (see Names::snapshot).
        let stale = cx.previous.get(ci).and_then(Option::as_ref).filter(|_| !cx.saved.is_empty());
        let input_id = stale.map(|_| out.names.input_id(ci));
        let recorded = stale.filter(|old| Some(old.input_id) == input_id && old.input_id != 0
            && !old.namespace.is_empty() && old.dependencies == dependencies);
        if let Some(old) = recorded {
            if cx.verify_restore {
                out.names.prepare_crate(ci);
                let (now, _) = out.names.snapshot(ci);
                eprintln!("rust-demand-restore-check: crate={} {}", c.name, if now == old.namespace { "identical" } else { "MISMATCH" });
            } else if cx.predecoded.take(ci).and_then(|image| out.names.restore_decoded(ci, image, true)).is_some() {
                namespace_restored = Some(old.clone());
                if profile { eprintln!("rust-demand-restore: crate={} namespace inputs unchanged", c.name); }
            } else { out.names.prepare_crate(ci); }
        } else {
            out.names.prepare_crate(ci);
            if stale.is_some() && profile { eprintln!("rust-demand-restore: crate={} namespace inputs changed", c.name); }
        }
        // Its namespace is final too: qualify impl heads and check
        // for unindexed items before the closure needs them.
        let start = out.files.len() - raw.len();
        let sources = scans.iter().filter_map(|(path, module, _, scan, parameters, _)| scan.as_ref()
            .map(|scan| ((path.as_str(), module.as_str()), (&scan.src[..], &scan.toks[..], parameters)))).collect::<HashMap<_, _>>();
        let files = &mut out.files[start..];
        let chunk = files.len().div_ceil(jobs().max(1)).max(1);
        let (names, contexts, crates, files_outlined, sources) = (&out.names, cx.contexts, cx.crates, &out.outlined, &sources);
        let mut flags = crate::pool::scope(|scope| {
            let workers = files.chunks_mut(chunk).map(|files| scope.spawn(move || { let _mem = crate::memstat::tag(crate::memstat::Tag::Planner); files.iter_mut().map(|file| {
                let source = sources.get(&(file.path.as_str(), file.module.as_str())).copied();
                macro_surface(names, crates, contexts, files_outlined, profile, file, source.map(|(src, toks, _)| (src, toks)), source.map(|(_, _, parameters)| parameters))
            }).collect::<Vec<_>>() })).collect::<Vec<_>>();
            workers.into_iter().flat_map(|w| w.join().expect("context macro surface worker")).collect::<Vec<_>>()
        });
        out.unindexed.append(&mut flags);
        let range = (ci, String::new(), String::new())..(ci + 1, String::new(), String::new());
        for items in out.outlined.range_mut(range).filter_map(|(_, file)| file.items.as_mut()) { items::qualify(names, ci, items); }
        namespace_restored
    }

    /// Crate `ci`'s part as this pass records it.
    #[inline(never)]
    fn record_part(&mut self, ci: usize, aliases: &[(String, String)], dependencies: Vec<u128>, namespace_restored: Option<Arc<DemandPart>>, files_start: usize) {
        let cx = self.cx;
        let c = &cx.crates[ci];
        let profile = cx.profile;
        let out = &mut *self.out;
        let part = &mut out.parts[ci];
        part.aliases = aliases.to_vec();
        part.dependencies = dependencies;
        if !cx.saved.is_empty() {
            let _snapshot = crate::load_profile::span(profile, "rust-demand-namespace-save", &c.name);
            if let Some(old) = &namespace_restored {
                (part.namespace, part.namespace_id, part.input_id) = (old.namespace.clone(), old.namespace_id, old.input_id);
            } else {
                (part.namespace, part.input_id) = out.names.snapshot(ci);
                part.namespace_id = crate::crate_image::file_hash("", &part.namespace);
            }
        } else if cx.rust_lazy && cx.by_name[c.name.as_str()].last() != Some(&ci) {
            // A package's library and binary share a name, so the recording cannot tell
            // their tables apart in the final names: a crate whose name a later crate also
            // has takes its namespace now, its projection after its prepare. (The last one's
            // is the final names' projection, as every other crate's: the recording takes it.)
            // Its id stays 0: the recording seals it (recorded_parts).
            let _snapshot = crate::load_profile::span(profile, "rust-demand-namespace-shared", &c.name);
            (part.namespace, part.input_id) = out.names.snapshot(ci);
        }
        part.macros.finish_capture(&self.table, &c.name);
        part.files = out.files[files_start..].to_vec();
        part.unindexed = out.unindexed[files_start..].to_vec();
        let range = (ci, String::new(), String::new())..(ci + 1, String::new(), String::new());
        part.items = out.outlined.range_mut(range.clone()).filter_map(|((_, p, m), file)| file.items.as_mut().map(|v| ((p.clone(), m.clone()), Arc::new(std::mem::take(v))))).collect();
        part.eager = out.outlined.range(range.clone()).filter_map(|((_, p, m), file)| file.eager.as_ref().map(|v| ((p.clone(), m.clone()), v.clone()))).collect();
        part.outlined = out.outlined.range(range.clone()).filter(|(_, file)| file.index.is_some()).map(|((_, p, m), _)| (p.clone(), m.clone())).collect();
        part.failures = out.outlined.range(range.clone()).filter_map(|((_, p, m), file)| file.failed.map(|v| ((p.clone(), m.clone()), v))).collect();
        if !cx.saved.is_empty() { part.seal_identity(); }
        self.identities.push(part.surface_id);
        if profile { eprintln!("rust-demand-part: {} rebuilt outline", c.name); }
    }
}

pub(super) type DiscoveredCrate = (usize, Vec<part::Scan>, Vec<(String, String)>, Names);

/// Discovery hands each crate to ordered publication as soon as its scan is ready.
struct Discovery {
    entries: relax_session::sync::Mutex<(Vec<Option<DiscoveredCrate>>, bool)>,
    wake: relax_session::sync::Condvar,
}

impl Discovery {
    fn new(len: usize) -> Self {
        Self { entries: relax_session::sync::Mutex::new(((0..len).map(|_| None).collect(), false)),
            wake: relax_session::sync::Condvar::new() }
    }
    fn put(&self, entry: DiscoveredCrate) {
        let ci = entry.0;
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).0[ci] = Some(entry);
        self.wake.notify_all();
    }
    fn take(&self, ci: usize) -> Option<DiscoveredCrate> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).0[ci].take()
    }
    fn wait(&self, ci: usize, profile: bool, name: &str) -> DiscoveredCrate {
        let mut g = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = g.0[ci].take() { return entry; }
        let _profile = crate::load_profile::span(profile, "rust-demand-discovery-wait", name);
        loop {
            if g.1 { panic!("context discovery worker"); }
            g = crate::pool::wait(&self.wake, &self.entries, g).unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = g.0[ci].take() { return entry; }
        }
    }
}

/// Wake publication if a discovery worker unwinds before filling its slots.
struct DiscoveryWorker<'a>(&'a Discovery);

impl Drop for DiscoveryWorker<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.entries.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
            self.0.wake.notify_all();
        }
    }
}

/// Crates a dependency-ready crate may start expanding ahead of publication (`Plan::build`).
const OUTLINE_AHEAD: usize = 32;

/// One crate's outline expansion on the shared workers (`Plan::build`): its files expand against
/// `base`, the table as the crate's publication will most likely see it, while earlier crates
/// still publish; publication replays each surface against the real table (a miss expands again).
struct OutlineJob {
    ci: usize,
    base: Arc<crate::macros::MacroTable>,
    /// Each worker reads its scan in place and lets go of it before handing back the surface:
    /// publication then owns the scan alone (Arc::make_mut, no copy).
    inputs: Vec<relax_session::sync::Mutex<Option<(String, String, Arc<Scanned>)>>>,
    next: std::sync::atomic::AtomicUsize,
    ready: (relax_session::sync::Mutex<OutlineReady>, relax_session::sync::Condvar),
}

/// An outline job's expanded files, and the file whose expansion panicked on its worker: that
/// worker is gone with the job's inputs it would have expanded, so no surface of the job is
/// awaited any more (publication fails at once instead of waiting for work nobody owns).
#[derive(Default)]
struct OutlineReady {
    surfaces: HashMap<(String, String), Option<OutlineIndexes>>,
    failed: Option<String>,
}

impl OutlineJob {
    fn new(ci: usize, base: Arc<crate::macros::MacroTable>, scans: &[part::Scan]) -> Arc<Self> {
        let inputs = scans.iter().filter_map(|(path, module, _, scan, ..)| scan.as_ref().map(|scan|
            relax_session::sync::Mutex::new(Some((path.clone(), module.clone(), scan.clone()))))).collect();
        Arc::new(Self { ci, base, inputs, next: std::sync::atomic::AtomicUsize::new(0),
            ready: (relax_session::sync::Mutex::new(OutlineReady::default()), relax_session::sync::Condvar::new()) })
    }
}

/// The shared expansion workers' queue: the started crates' jobs (the lowest crate first: the
/// one publication waits for), and whether the load is done.
#[derive(Default)]
struct OutlineQueue {
    jobs: relax_session::sync::Mutex<(Vec<Arc<OutlineJob>>, bool)>,
    wake: relax_session::sync::Condvar,
}

impl OutlineQueue {
    fn push(&self, job: Arc<OutlineJob>) {
        {
            let jobs = &mut self.jobs.lock().unwrap().0;
            let at = jobs.partition_point(|queued| queued.ci < job.ci);
            jobs.insert(at, job);
        }
        self.wake.notify_all();
    }
    /// The next file to expand (lowest crate first); None once the load is done.
    fn next(&self) -> Option<(Arc<OutlineJob>, usize)> {
        let mut g = self.jobs.lock().unwrap();
        loop {
            while let Some(job) = g.0.first().cloned() {
                let i = job.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i < job.inputs.len() { return Some((job, i)); }
                g.0.remove(0);
            }
            if g.1 { return None; }
            g = crate::pool::wait(&self.wake, &self.jobs, g).unwrap();
        }
    }
}

/// Ends the queue when dropped.
struct OutlineFinish<'a>(&'a OutlineQueue);

impl Drop for OutlineFinish<'_> {
    fn drop(&mut self) {
        self.0.jobs.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
        self.0.wake.notify_all();
    }
}

/// A crate's modules and imports as its scans declare them (MacroTable::add_crate).
fn crate_modules(c: &PreCrate, scans: &[part::Scan]) -> crate::macros::CrateMods {
    let mut modules = crate::macros::CrateMods { root: c.name.clone(), src: c.root.clone(), ..Default::default() };
    modules.externs.extend(c.deps.iter().cloned());
    for (path, _, _, scan, _, _) in scans {
        let Some(scan) = scan else { continue; };
        if path == &c.root && scan.recursion_limit.is_some() {
            modules.recursion_limit = scan.recursion_limit;
        }
        modules.mods.extend(scan.mods.iter().cloned());
        modules.items.extend(scan.mod_items.iter().cloned());
        modules.inner_macro_use.extend(scan.inner_macro_use.iter().cloned());
        for u in &scan.uses { modules.add_use(u.clone()); }
    }
    modules
}

/// One scanned file's macro definitions (`defs`, taken from the scan), aliases and macro_use
/// crates into `table`, in the scan's order.
fn publish_scan_names(table: &mut crate::macros::MacroTable, krate: &str, scan: &Scanned, defs: &[crate::macros::MacroRef]) {
    for def in defs { table.push(def.clone()); }
    for (alias, qual, target) in &scan.aliases { table.add_alias(krate.to_string(), alias.clone(), (qual.clone(), target.clone())); }
    for name in &scan.macro_use { table.macro_use.entry(krate.to_string()).or_default().push(name.clone()); }
}

/// Pure projections of an expanded file. Build these on its expansion worker,
/// before handing the result back to ordered macro/namespace publication. A
/// failed macro replay discards both the surface and its projections together.
struct OutlineIndexes {
    surface: crate::parser::rs_expand::Surface,
    index: Option<Arc<crate::rs_index::NameIndex>>,
    parameters: BTreeSet<String>,
}

impl OutlineIndexes {
    /// `input` is the source the surface was expanded from.
    fn new(surface: crate::parser::rs_expand::Surface, input: &[u8], profile: bool, path: &str) -> Self {
        let _profile = crate::load_profile::span(profile, "rust-demand-outline-index", path);
        let text = surface.text(input);
        let index = crate::rs_outline::expanded_index(&text, &surface.toks).map(Arc::new);
        let parameters = impl_parameters(&text, &surface.toks);
        drop(text);
        Self { surface, index, parameters }
    }
    fn replays(&self, table: &Arc<crate::macros::MacroTable>, krate: &str, path: &str, profile: bool) -> bool {
        let _profile = crate::load_profile::span(profile, "rust-demand-outline-replay-check", path);
        self.surface.used.replays(table, krate, path)
    }
}

/// What the outline of one file holds until its crate's part takes it: by (crate, path, module).
pub(super) type Outlined = BTreeMap<(usize, String, String), FileOutline>;

#[derive(Default)]
pub(super) struct FileOutline {
    /// the expanded source's declaration index (None: not expanded here, or not indexable)
    pub(super) index: Option<Arc<crate::rs_index::NameIndex>>,
    /// whether an expansion stayed unknown (None: not expanded)
    pub(super) failed: Option<bool>,
    pub(super) eager: Option<BTreeSet<u32>>,
    pub(super) items: Option<Vec<items::Item>>,
}

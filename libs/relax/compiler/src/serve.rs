//! Warm, single-writer checking. Transport-independent state for `check --watch` and serve.
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::time::{Duration, Instant};
use crate::diag::Diagnostic;
use crate::jit::Unit;
use crate::program::{DefId, DefKind};
use crate::reload::Change;

/// The authenticated schema RPC already selects, flushes and re-watches
/// a package. A code request uses a reserved non-Rust path carrying its
/// nested method and parameters. Ordinary item paths keep schema semantics.
pub fn schema(session: &mut Session, path: &str) -> Result<String, String> {
    let Some(request) = path.strip_prefix("code:").filter(|request| request.starts_with('{')) else {
        return crate::editor_query::schema(session, path);
    };
    let request = crate::json::parse(request.as_bytes())?;
    let method = crate::serve_rpc::string(&request, "method")?;
    session.code_query(method, request.get("params").ok_or("missing code params")?)
}

pub struct Session {
    pub unit: Box<Unit>,
    pub root: u32,
    pub own_crates: Vec<u32>,
    pub(crate) code_view: Option<crate::code_view::CodeViewIndex>,
    bank: crate::check::ResidentBank,
    front_lines: Vec<String>,
    pub front: HashMap<String, Vec<Diagnostic>>,
    pub items: HashMap<DefId, Vec<Diagnostic>>,
    checked: Vec<Diagnostic>,
    exit_code: i32,
    deep: bool,
    lazy: bool,
    /// per path, its modules' current versions in module order (one file declared as two
    /// modules is two); the last is the path's file for lookups
    files: HashMap<String, Vec<u32>>,
    parse_errors: HashMap<String, Diagnostic>,
    failed_probes: Vec<(String, bool)>,
    sources: HashMap<String, Vec<u8>>,
    pub rechecked: usize,
    /// Bumped whenever `paths()` may have changed (a recollection, a rebuild, a new path, a
    /// native macro reload); a body-only commit keeps it, so watchers skip their path scan.
    pub paths_gen: u64,
    pub rss_before_trim_mb: f64,
    pub rss_mb: f64,
    pub ms: f64,
}

impl Session {
    /// JSON-RPC result value for a code.* request, against this session's overlays.
    pub fn code_query(&mut self, method: &str, params: &crate::json::Json) -> Result<String, String> {
        crate::code_view::answer(self, method, params)
    }

    pub fn query_ready(&self) -> bool { self.parse_errors.is_empty() }

    pub(crate) fn check_for_cache(&mut self) -> Result<(), String> {
        self.check();
        if self.exit_code == 0 && self.query_ready() { return Ok(()); }
        self.emit_diagnostics();
        Err("target program did not pass checking".into())
    }
    pub fn paths(&self) -> Vec<String> {
        let mut paths: Vec<_> = self.files.keys().cloned().collect();
        paths.extend(self.unit.prog.module_probes.iter().filter(|(p, _)| p.ends_with(".rs")).map(|(p, _)| p.clone()));
        paths.extend(self.failed_probes.iter().map(|(p, _)| p.clone()));
        if let Some(plan) = &self.unit.prog.demand_plan { paths.extend(plan.indexed_paths()); }
        paths.extend(crate::native_macros::paths());
        paths.sort_unstable(); paths.dedup(); paths
    }
    pub fn file(&self, path: &str) -> Option<u32> {
        self.files.get(path).and_then(|of| of.last()).copied().or_else(|| {
            let target = crate::vfs::canonicalize(path).ok()?;
            self.files.iter().find(|(p,_)| crate::vfs::canonicalize(p).ok().as_ref() == Some(&target)).and_then(|(_, of)| of.last().copied())
        })
    }
    /// A committed version replaces its module's previous one among the path's files.
    fn replace_file(&mut self, path: &str, old: u32, new: u32) {
        let of = self.files.entry(path.to_string()).or_default();
        match of.iter_mut().find(|f| **f == old) { Some(f) => *f = new, None => of.push(new) }
    }
    pub fn contains(&self, path: &str) -> bool {
        if self.file(path).is_some() { return true; }
        let target = Self::source_spelling(path);
        self.paths().iter().any(|p| Self::source_spelling(p) == target)
    }
    fn source_spelling(path: &str) -> String {
        let path = std::path::Path::new(path);
        path.ancestors().find_map(|parent| crate::vfs::canonicalize(parent).ok()
            .map(|root| root.join(path.strip_prefix(parent).unwrap())))
            .map(|p| crate::vfs::normalize_path(&p.to_string_lossy()))
            .unwrap_or_else(|| crate::vfs::normalize_path(&path.to_string_lossy()))
    }

    pub fn load(sess: &std::sync::Arc<crate::Session>, args: &[String]) -> Result<Self, String> { crate::run::load_check_session(sess, args) }

    /// A one-shot check for unlinked target cache rows. The caller configures
    /// the target before loading. No app runs or acquires a live edit history.
    pub fn load_for_cache(sess: &std::sync::Arc<crate::Session>, args: &[String]) -> Result<Self, String> {
        crate::run::load_check_session_for(sess, args, crate::run::CheckSession::TargetCache)
    }

    pub fn new(unit: Box<Unit>, root: u32, errors: Vec<String>) -> Self {
        let kind = if unit.cache_target_only { crate::run::CheckSession::TargetCache } else { crate::run::CheckSession::Reloadable };
        Self::from_load(unit, root, errors, kind)
    }

    pub(crate) fn from_load(mut unit: Box<Unit>, root: u32, errors: Vec<String>, kind: crate::run::CheckSession) -> Self {
        crate::borrowck::lazy::disable_gandalf();
        crate::jit::COMPILE_ERRORS_FATAL.store(false, std::sync::atomic::Ordering::Relaxed);
        crate::layout::set_root_crate(root);
        // the app scope was set from the unit graph by run::cmd_run_inner (gandalf_app_roots);
        // the root crate's own errors are reported even when the rule leaves it out
        let own_crates: Vec<_> = (0..unit.prog.crates.len() as u32)
            .filter(|k| *k == root || crate::borrowck::event::app_crate(&unit.prog, *k)).collect();
        let mut bank = crate::check::ResidentBank::new(&unit.prog, &own_crates);
        let mut files = HashMap::new();
        // Only a reloadable session needs editable copies and expansion priming.
        // Priming commits new file versions which must never enter a cache row.
        if matches!(kind, crate::run::CheckSession::Reloadable) {
            for (p, of) in unit.prog.current_source_module_files(|_| true) { files.insert(p, of); }
        }
        let mut parse_errors = HashMap::new();
        let mut front: HashMap<String, Vec<Diagnostic>> = HashMap::new();
        for e in &errors {
            let d = crate::diag::from_legacy(e, "resolve");
            if d.phase == "parse" { parse_errors.insert(d.file.clone(), d.clone()); }
            front.entry(d.file.clone()).or_default().push(d);
        }
        let sources: HashMap<String, Vec<u8>> = files.iter().filter_map(|(p, of)| Some((p, *of.last()?))).map(|(p, f)| {
            let text = if unit.prog.files[f as usize].src_len == 0 { crate::vfs::read(p).ok() } else { None };
            (p.clone(), text.unwrap_or_else(|| unit.prog.files[f as usize].src[..unit.prog.files[f as usize].src_len as usize].to_vec()))
        }).collect();
        // Startup parses are not reload parses. Prime expansion reuse before readiness:
        // otherwise the first body edit rebuilds the proc-macro world. Keep that world
        // warm for context-sensitive expansions whose spans move in subsequent edits.
        // (each module's version of a path)
        let mut hot: Vec<_> = files.iter().flat_map(|(p, of)| of.iter().map(move |&f| (p, f)))
            .filter(|(p, f)| p.ends_with(".rs") && own_crates.contains(&unit.prog.file_crate[*f as usize])).map(|(p, f)| (f, p.clone())).collect();
        hot.sort_unstable_by_key(|(f, _)| *f);
        let mut normalize = Vec::new();
        let mut primed = Vec::new();
        let mut primed_paths = HashSet::new();
        for (file, path) in hot {
            if primed_paths.insert(path.clone()) { bank.macro_uses.remove(&path); }
            if let Ok(v) = unit.prog.parse_version(file, &path, sources[&path].clone()) {
                if let Ok(plan) = crate::reload::classify(&unit.prog, file, &v.pf, &path, &Default::default()) {
                    if plan.changes.is_empty() && plan.added.is_empty() && plan.removed.is_empty() && plan.removed_uses.is_empty() && !plan.attributes_changed {
                        let digest = crate::cache::file_digest(&v.pf);
                        if let Ok(f) = unit.prog.commit_body_version(v, &plan.pairs) {
                            unit.prog.lower_body_declarations(&[], &[f]);
                            bank.edited(&unit.prog, file, f, digest);
                            primed.push(file);
                            primed.push(f);
                            if let Some(old) = files.get_mut(&path).and_then(|of| of.iter_mut().find(|v| **v == file)) { *old = f; }
                        }
                    } else { normalize.push(path); }
                } else { normalize.push(path); }
            }
        }
        // The new versions' body inputs (round-47 per-file inputs), as reload.rs publish_reload.
        if !primed.is_empty() {
            unit.tcx.queries.register_files(unit.prog.files.len());
            unit.tcx.publish_file_bodies(&primed);
        }
        relax_front::macros::uses::take_snapshot().distribute(&mut bank.macro_uses);
        let lazy = !unit.prog.session.options.source_eager;
        let mut session = Self { unit, root, own_crates, code_view: None, sources, deep: false, lazy, checked: Vec::new(), exit_code: 0, bank, front_lines: errors, front, items: HashMap::new(), files,
            parse_errors, failed_probes: Vec::new(), rechecked: 0, paths_gen: 1, rss_before_trim_mb: 0.0, rss_mb: 0.0, ms: 0.0 };
        // Late-resolved item macros initially live in separate expansion files. Normalize
        // those crates once, before readiness, so the first body edit pairs the same items.
        if !normalize.is_empty() {
            let edits = normalize.into_iter().map(|p| { let text = session.sources[&p].clone(); (p, Ok(text)) }).collect();
            session.apply_texts_inner(edits, false);
        }
        session
    }

    pub fn check(&mut self) {
        if let Err(error) = crate::native_macros::verdict() {
            self.parse_errors.insert("native-macros".into(), Diagnostic::new("macro", "", 0, 0, error));
            return;
        }
        let start = Instant::now();
        self.check_current();
        let checked_ms = start.elapsed().as_secs_f64() * 1000.0;
        self.trim();
        self.ms = start.elapsed().as_secs_f64() * 1000.0;
        if crate::reload::reload_trace() { eprintln!("relax check timing: check {:.3}, trim {:.3} ms", checked_ms, self.ms - checked_ms); }
    }

    fn check_current(&mut self) {
        self.rechecked = 0;
        if !self.parse_errors.is_empty() { self.exit_code = 1; return; }
        crate::syms::set_unit(&mut *self.unit);
        (self.exit_code, self.checked) = crate::check::check_resident(&mut self.unit, self.root,
            &self.own_crates, self.front_lines.clone(), &mut self.bank);
        self.rechecked = self.bank.bodies_checked;
        self.items = std::mem::take(&mut self.bank.item_diagnostics);
        if self.deep {
            for d in crate::check::collect_deep(&mut self.unit, self.root) {
                if !self.checked.contains(&d) { self.checked.push(d); }
            }
        }
    }

    pub(crate) fn item_count(&self) -> usize {
        self.unit.prog.defs.iter().enumerate().filter(|(i, d)| self.own_crates.contains(&d.krate)
            && matches!(d.kind, DefKind::Fn | DefKind::AssocFn) && self.unit.prog.is_live_def(DefId(*i as u32))).count()
    }

    fn refresh_front(&mut self) {
        self.front_lines = crate::macro_reg::derive_failures();
        for &k in &self.own_crates {
            self.front_lines.extend(crate::check::own_errors(&self.unit.prog, k, &self.unit.prog.errors, "resolve"));
            self.front_lines.extend(crate::check::own_errors(&self.unit.prog, k, &self.unit.tcx.errors, "typeck"));
        }
        self.front.clear();
        for e in &self.front_lines {
            let d = crate::diag::from_legacy(e, "resolve");
            self.front.entry(d.file.clone()).or_default().push(d);
        }
    }

    /// Apply disk versions. `did_change` uses exactly the same path for unsaved buffers.
    pub fn apply(&mut self, paths: &[String]) {
        let edits = paths.iter().map(|p| (p.clone(), crate::vfs::read(p))).collect();
        self.apply_texts(edits);
    }

    pub fn did_change(&mut self, path: String, text: String) {
        self.apply_texts(vec![(path, Ok(text.into_bytes()))]);
    }

    fn apply_texts(&mut self, edits: Vec<(String, std::io::Result<Vec<u8>>)>) {
        self.apply_texts_inner(edits, true);
    }

    fn apply_texts_inner(&mut self, edits: Vec<(String, std::io::Result<Vec<u8>>)>, check_bodies: bool) {
        let changes: Vec<_> = edits.iter().map(|(p, text)| (p.as_str(), text.as_ref().ok().map(|s| s.as_slice()))).collect();
        if let Err(error) = crate::native_macros::reload(&changes, self.unit.prog.session.runtime.profile) {
            self.parse_errors.insert("native-macros".into(), Diagnostic::new("macro", "", 0, 0, error));
            return;
        }
        self.parse_errors.remove("native-macros");
        let n = edits.len();
        let edits: Vec<_> = edits.into_iter().filter(|(p, _)| !crate::native_macros::owns_path(p)).collect();
        // (a native macro source's edit can change the graph's watched paths)
        if edits.len() != n { self.paths_gen += 1; }
        if edits.is_empty() { return; }
        let probes = self.unit.prog.module_probes.len();
        // A skipped/appearing file has no old DefId to invalidate. Recompute the
        // demand closure and publish a canonical program before any query runs.
        // A code view has already reached the whole package. Its body edits
        // can use the same per-owner invalidation as an eager session.
        if !self.unit.prog.load_recipe.is_empty() && ((self.lazy && self.code_view.is_none())
            || edits.iter().any(|(p, _)| self.file(p).is_none())) {
            self.rebuild_sources(edits, check_bodies, false);
            return;
        }
        relax_front::macros::uses::clear();
        self.bank.iface_changed = false;
        let start = Instant::now();
        let trace = crate::reload::reload_trace();
        if trace { crate::parse_work::begin(); }
        if crate::diag::enabled() {
            // Retained front-end errors still need their structured spans/suggestions
            // after the previous body's diagnostic registry is released.
            let retained: Vec<_> = self.unit.prog.errors.iter().chain(&self.unit.tcx.errors)
                .map(|e| (e.clone(), crate::diag::from_legacy(e, "resolve"))).collect();
            crate::diag::enable();
            for (e, d) in retained { crate::diag::record(e, d); }
        }
        self.rechecked = 0;
        let mut dirty = HashSet::new();
        let mut legacy_owners = Vec::new();
        let mut rebuild = HashSet::new();
        let mut macro_rebuild = false;
        let mut versions = Vec::new();
        let mut parsed_paths = HashSet::new();
        for (path, src) in edits {
            let path = if self.files.contains_key(&path) { path } else {
                let canonical = crate::vfs::canonicalize(&path).map(|p| p.to_string_lossy().into_owned()).unwrap_or(path);
                if self.files.contains_key(&canonical) { canonical } else {
                    self.files.keys().find(|p| crate::vfs::canonicalize(p).ok().is_some_and(|p| p.to_string_lossy() == canonical)).cloned().unwrap_or(canonical)
                }
            };
            let Some(files) = self.files.get(&path).cloned() else {
                self.parse_errors.insert(path.clone(), Diagnostic::new("parse", path, 0, 0, "file is not loaded in this package"));
                continue;
            };
            let readable = src.is_ok();
            if let Ok(text) = &src { self.sources.insert(path.clone(), text.clone()); }
            let src = src.map_err(|e| format!("{}:1:1: {}", path, e));
            // each module's version takes the edit: one file declared as two modules (`#[path]`)
            // is two versions, each parsed as its module (relax issue 135); a version that does
            // not parse keeps the path's error
            self.parse_errors.remove(&path);
            parsed_paths.insert(path.clone());
            for file in files {
                let parsed = src.clone().and_then(|s| self.unit.prog.parse_version(file, &path, s));
                let v = match parsed {
                    Ok(v) => v,
                    Err(e) => {
                        let e = e.trim_end_matches(" -- fix the syntax; the running code is unchanged");
                        self.parse_errors.insert(path.clone(), crate::diag::from_legacy(e, "parse"));
                        // A changed macro/import can make parsing against the old macro table
                        // fail. Retry with this crate's fresh prescan before declaring failure.
                        if readable { rebuild.insert(self.unit.prog.file_crate[file as usize]); }
                        continue;
                    }
                };
                let krate = self.unit.prog.file_crate[file as usize];
                let digest = crate::cache::file_digest(&v.pf);
                if self.bank.interface_changed(&self.unit.prog, file, &digest) || self.front_lines.iter()
                    .any(|e| crate::check_order::path_of(e) == Some(path.as_str())) { rebuild.insert(krate); }
                let plan = crate::reload::classify(&self.unit.prog, file, &v.pf, &path, &Default::default());
                let pairs = match plan {
                    Ok(plan) => {
                        if trace { eprintln!("relax check plan: {}: {} changes, {} added, {} removed, {} uses removed", path, plan.changes.len(), plan.added.len(), plan.removed.len(), plan.removed_uses.len()); }
                        if !plan.added.is_empty() || !plan.removed.is_empty() || !plan.removed_uses.is_empty() || plan.attributes_changed { rebuild.insert(krate); }
                        for change in plan.changes {
                            match change {
                                Change::Body(d) => {
                                    legacy_owners.push(d);
                                    dirty.insert(d);
                                    let def = self.unit.prog.def(d);
                                    let pf = &self.unit.prog.files[def.file as usize];
                                    if let crate::ast::ItemKind::Fn(sig, _, _) = pf.ast.item(def.item).kind {
                                        if pf.ast.fn_sig(sig).konst { rebuild.insert(krate); }
                                    }
                                },
                                Change::Const(d) | Change::StaticInit(d) => {
                                    // Consts also affect signatures, array lengths and CTFE. A
                                    // crate recollection is the conservative transitive invalidation.
                                    dirty.insert(d); rebuild.insert(krate);
                                }
                                Change::Layout(_) | Change::Vis(_) => { rebuild.insert(krate); }
                                Change::Macro(_) => { rebuild.insert(krate); macro_rebuild = true; }
                            }
                        }
                        plan.pairs
                    }
                    Err(why) => {
                        if trace { eprintln!("relax check rebuild: {}: {:?}", path, why); }
                        macro_rebuild |= why.iter().any(|e| e.contains("macro"));
                        rebuild.insert(krate);
                        crate::reload::pair_items(&self.unit.prog.files[file as usize], &v.pf).0
                    }
                };
                if let Some(view) = &self.code_view {
                    view.changed_sites(&self.unit.prog, file, &v.pf, &pairs, &mut dirty);
                }
                versions.push((v, pairs, digest));
            }
        }
        let mut body_files = Vec::new();
        let imports0 = self.unit.prog.imports.len();
        for path in parsed_paths { self.bank.macro_uses.remove(&path); }
        relax_front::macros::uses::take_snapshot().distribute(&mut self.bank.macro_uses);
        for (v, pairs, digest) in versions {
            let path = v.path.clone();
            let old = v.old;
            let committed = if rebuild.is_empty() { self.unit.prog.commit_body_version(v, &pairs) }
                else { self.unit.prog.commit_version(v, &pairs) };
            match committed {
                Ok(f) => { self.bank.edited(&self.unit.prog, old, f, digest); body_files.push(old); body_files.push(f); self.replace_file(&path, old, f); },
                Err(e) => { self.parse_errors.insert(path.clone(), crate::diag::from_legacy(&e, "parse")); }
            }
        }
        let parsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        if rebuild.is_empty() {
            self.unit.prog.lower_body_declarations(&legacy_owners, &body_files);
            // The edited versions' body inputs, as reload.rs publish_reload.
            self.unit.tcx.queries.register_files(self.unit.prog.files.len());
            self.unit.tcx.publish_file_bodies(&body_files);
            // the commits' new defs (closures of the edited bodies) have declaration cells
            self.unit.tcx.grow_to(&self.unit.prog);
            // the imports those items brought (a `use` in a body): resolved now, only theirs, as
            // reload's publish does (left open, the import lints took them for unresolved ones;
            // an error stays in prog.errors and the file is collected again when edited)
            if self.unit.prog.imports.len() > imports0 {
                let visible = self.unit.prog.crates_seeing_files(self.unit.prog.imports.iter().skip(imports0).map(|i| i.file));
                self.unit.prog.resolve_imports_from_in(imports0, &visible);
                // (their import simulation runs again: a nested block's imports are its too)
                self.bank.imports_added(&visible);
            }
            // items added inside an edited body (a `use` in a closure) got defs at the commit
            let body_added = self.unit.prog.take_body_added();
            self.bank.items_added |= !body_added.is_empty();
            if !body_added.is_empty() {
                self.code_view = None;
                // (its errors stay in tcx.errors, where collect_added put them)
                let _ = self.unit.tcx.collect_added(&self.unit.prog, &body_added, false);
            }
            // (the item checks stand: a file with front errors is collected again when edited)
            self.refresh_front();
        }
        if rebuild.is_empty() { self.bank.dirty_defs.extend(dirty.iter().copied()); }
        if rebuild.is_empty() { self.unit.tcx.invalidate_check_bodies(&self.unit.prog, &dirty.iter().copied().collect::<Vec<_>>()); }
        else { self.unit.tcx.invalidate_check(&[]); }
        for i in 0..self.unit.fns.len() {
            let f = &mut self.unit.fns[i];
            f.set_compiled(false); f.set_building(false);
            if let Some(m) = f.meta.as_deref_mut() { m.rir = None; m.build_err = None; }
        }
        let recollected = !rebuild.is_empty();
        if !rebuild.is_empty() {
            self.parse_errors.remove(""); // Retry any failed crate recollection.
            // Recollect only edited crates. All package functions are rechecked because new
            // items/impls can change previously failed lookups (no old edge exists for those).
            let mut crates: Vec<_> = rebuild.into_iter().collect(); crates.sort_unstable();
            let names: Vec<_> = crates.iter().map(|k| self.unit.prog.crates[*k as usize].name).collect();
            for (k, c) in self.unit.prog.crates.iter().enumerate() {
                if names.contains(&c.name) && !crates.contains(&(k as u32)) { crates.push(k as u32); }
            }
            crates.sort_unstable();
            let mut affected = crates.clone();
            loop {
                let n = affected.len();
                for (k, c) in self.unit.prog.crates.iter().enumerate() {
                    if !affected.contains(&(k as u32)) && c.deps.iter().any(|(_, d)| affected.contains(d)) { affected.push(k as u32); }
                }
                if affected.len() == n { break; }
            }
            // Consumers contain expanded syntax, so changing a macro also requires
            // reparsing dependent crates, in their original dependency/load order.
            if macro_rebuild { crates = affected.clone(); crates.sort_unstable(); }
            self.bank.before_recollect(&self.unit.prog, &affected);
            // Every affected crate leaves the tables before any is collected again: a dependent's
            // impl or signature can name a def the recollection tombstones.
            let in_affected: Vec<_> = (0..self.unit.prog.crates.len()).map(|k| affected.contains(&(k as u32))).collect();
            let old: Vec<_> = self.unit.prog.defs.iter().enumerate().filter(|(i, d)| in_affected[d.krate as usize] && self.unit.prog.is_live_def(DefId(*i as u32))).map(|(i, _)| DefId(i as u32)).collect();
            let impls: Vec<_> = old.iter().copied().filter(|d| self.unit.prog.def(*d).kind == DefKind::Impl).collect();
            self.unit.tcx.uncollect_impls(&impls);
            self.unit.tcx.invalidate_check(&old);
            let mut reparsed = HashSet::new();
            let mut prescanned = HashMap::new();
            for &krate in &crates {
                let mut texts: Vec<_> = self.files.iter().flat_map(|(p, of)| of.iter().map(move |&f| (p, f)))
                    .filter(|(_, f)| self.unit.prog.file_crate[*f as usize] == krate)
                    .filter_map(|(p, f)| self.sources.get(p).map(|t| (f, t.clone()))).collect();
                texts.sort_unstable_by_key(|(f, _)| *f);
                let paths: Vec<_> = texts.iter().map(|(f, _)| self.unit.prog.file_paths[*f as usize].clone()).collect();
                crate::macro_reg::clear_derive_failures(&paths);
                if !prescanned.contains_key(&krate) {
                    let name = self.unit.prog.crates[krate as usize].name;
                    let inputs: Vec<_> = self.files.iter().filter_map(|(p, of)| Some((p, *of.last()?)))
                        .filter(|(_, f)| self.unit.prog.crates[self.unit.prog.file_crate[*f as usize] as usize].name == name)
                        .filter_map(|(p, f)| self.sources.get(p).map(|t| (f, t.clone()))).collect();
                    prescanned.extend(crate::preload::check_macros(&mut self.unit.prog, krate, &inputs));
                }
                let reachable = &prescanned[&krate];
                texts.retain(|(f, _)| reachable.contains(&self.unit.prog.file_paths[*f as usize]));
                self.parse_errors.retain(|p, _| !self.files.get(p).and_then(|of| of.last()).is_some_and(|f| self.unit.prog.file_crate[*f as usize] == krate && !reachable.contains(p)));
                // (a path's versions: one that does not parse keeps its error)
                for (f, _) in &texts { self.parse_errors.remove(&self.unit.prog.file_paths[*f as usize]); }
                for (f, text) in texts {
                    let path = self.unit.prog.file_paths[f as usize].clone();
                    reparsed.insert(path.clone());
                    let mut snapshot = self.unit.prog.parse_snapshot(f, &path);
                    snapshot.reuse = Default::default();
                    match snapshot.parse(text) {
                        Ok(v) => {
                            let pairs = crate::reload::pair_items(&self.unit.prog.files[f as usize], &v.pf).0;
                            match self.unit.prog.commit_version(v, &pairs) {
                                Ok(n) => { self.replace_file(&path, f, n); },
                                Err(e) => { self.parse_errors.insert(path, crate::diag::from_legacy(e.trim_end_matches(" -- fix the syntax; the running code is unchanged"), "parse")); }
                            }
                        }
                        Err(e) => { self.parse_errors.insert(path, crate::diag::from_legacy(e.trim_end_matches(" -- fix the syntax; the running code is unchanged"), "parse")); }
                    }
                }
                let files = self.files.iter().map(|(p, of)| (p.clone(), of.iter().copied().filter(|f| self.unit.prog.file_crate[*f as usize] == krate).collect::<Vec<_>>()))
                    .filter(|(_, of)| !of.is_empty()).collect();
                match self.unit.prog.recollect_check_crate(krate, files) {
                    Ok(defs) => {
                        // (the other crates' impls were renumbered)
                        self.unit.tcx.renumber_impls(&self.unit.prog);
                        self.unit.tcx.errors.retain(|e| !self.files.iter().any(|(p, of)| of.iter().any(|f| self.unit.prog.file_crate[*f as usize] == krate) && e.starts_with(p)));
                        self.unit.consts.clear(); self.unit.statics.clear(); self.unit.syms.clear_static_spans(); self.unit.tls_places.clear();
                        self.unit.tcx.collect_check(&self.unit.prog, &defs);
                    }
                    Err(e) => { self.parse_errors.insert(String::new(), crate::diag::from_legacy(&e, "resolve")); }
                }
            }
            // Dependent crates keep their files and DefIds, but signatures may name the
            // replaced definitions and must be collected again (they left the tables above).
            let collected = affected.clone();
            for krate in affected.into_iter().filter(|k| !crates.contains(k)) {
                let defs: Vec<_> = self.unit.prog.defs.iter().enumerate().filter(|(i, d)| d.krate == krate && self.unit.prog.is_live_def(DefId(*i as u32))).map(|(i, _)| DefId(i as u32)).collect();
                self.unit.tcx.errors.retain(|e| !self.files.iter().any(|(p, of)| of.iter().any(|f| self.unit.prog.file_crate[*f as usize] == krate) && e.starts_with(p)));
                self.unit.tcx.collect_check(&self.unit.prog, &defs);
            }
            for (path, of) in self.unit.prog.current_source_module_files(|_| true) {
                let Some(&i) = of.last() else { continue };
                self.sources.entry(path.clone()).or_insert_with(|| self.unit.prog.files[i as usize].src[..self.unit.prog.files[i as usize].src_len as usize].to_vec());
                self.files.insert(path, of);
            }
            for path in reparsed { self.bank.macro_uses.remove(&path); }
            relax_front::macros::uses::take_snapshot().distribute(&mut self.bank.macro_uses);
            let mask: Vec<_> = (0..self.unit.prog.crates.len()).map(|k| collected.contains(&(k as u32))).collect();
            self.unit.prog.run_import_sim(&mask);
            // coherence once, after every affected crate is collected again
            self.unit.tcx.check_coherence_of(&self.unit.prog, Some(&collected));
            self.bank.recollected(&self.unit.prog, &collected);
            self.refresh_front();
        }
        if recollected || !self.query_ready() {
            self.code_view = None;
        }
        if recollected || probes != self.unit.prog.module_probes.len() { self.paths_gen += 1; }
        if !check_bodies {
            if trace {
                crate::parse_work::finish().print("check startup");
                eprintln!("relax check timing: parse/classify/commit {:.3}, invalidate/front {:.3} ms", parsed_ms, start.elapsed().as_secs_f64() * 1000.0 - parsed_ms);
            }
            return;
        }
        let invalidated_ms = start.elapsed().as_secs_f64() * 1000.0;
        self.check_current();
        if let Some(view) = &mut self.code_view {
            view.edit(&self.unit, &dirty, &body_files);
        }
        let checked_ms = start.elapsed().as_secs_f64() * 1000.0;
        self.trim();
        self.ms = start.elapsed().as_secs_f64() * 1000.0;
        if trace {
            crate::parse_work::finish().print("check");
            eprintln!("relax check timing: parse/classify/commit {:.3}, invalidate/front {:.3}, check {:.3}, trim {:.3} ms",
                parsed_ms, invalidated_ms - parsed_ms, checked_ms - invalidated_ms, self.ms - checked_ms);
        }
    }

    fn rebuild_sources(&mut self, edits: Vec<(String, std::io::Result<Vec<u8>>)>, check_bodies: bool, force_eager: bool) {
        let start = Instant::now();
        self.paths_gen += 1;
        for (path, text) in edits {
            // the program's own spelling of the file: the overlay is looked up by it. A skipped
            // file has no id: an alias (macOS /var -> /private/var) maps to the path the program
            // knows it by, else the edit would sit under a name the rebuild never reads.
            let path = match self.file(&path) {
                Some(f) => self.unit.prog.file_paths[f as usize].clone(),
                None => {
                    let spelling = Self::source_spelling(&path);
                    self.paths().into_iter().find(|p| Self::source_spelling(p) == spelling).unwrap_or_else(|| crate::vfs::normalize_path(&path))
                }
            };
            let canonical = Self::source_spelling(&path);
            // Skipped files have no file ID yet. Remove old aliases too, so an
            // earlier overlay cannot overwrite the newest edit.
            self.sources.retain(|old, _| Self::source_spelling(old) != canonical);
            match text {
                Ok(text) => { self.sources.insert(path, text); }
                Err(_) => { self.sources.remove(&path); }
            }
        }
        let mut sources = crate::source::SourceRegistry::default();
        let mut saved: Vec<_> = self.sources.iter().collect(); saved.sort_unstable_by_key(|(p, _)| *p);
        for (path, text) in saved { sources = sources.overlay(path, text.clone().into()); }
        let eager = force_eager || !self.lazy;
        let mut probes = Vec::new();
        crate::macro_reg::clear_derive_failures(&self.paths());
        relax_front::macros::uses::clear();
        let replacement = self.unit.prog.replay_watched_sources(std::sync::Arc::new(sources), eager, None, &mut probes).and_then(|mut prog| {
            // A missing module was demanded by collection, even if its new
            // outline has no used items. Check the recovered file before
            // clearing the parse error; leave unrelated modules skipped.
            let missing: HashSet<_> = self.failed_probes.iter().filter(|(_, exists)| !exists)
                .map(|(path, _)| Self::source_spelling(path)).collect();
            if !missing.is_empty() {
                let (f0, d0) = (prog.files.len() as u32, prog.defs.len());
                loop {
                    let mut modules: Vec<_> = prog.skipped_files.iter()
                        .filter(|(_, (path, ..))| missing.contains(&Self::source_spelling(path))).map(|(m, _)| *m).collect();
                    if modules.is_empty() { break; }
                    modules.sort_unstable();
                    for module in modules {
                        if let Err(error) = prog.load_deferred_module(module) {
                            probes.extend(self.failed_probes.iter().cloned());
                            probes.extend(prog.module_probes.iter().cloned());
                            return Err(error);
                        }
                    }
                }
                if prog.files.len() as u32 != f0 { prog.link_deferred_modules(f0, d0); }
            }
            Ok(prog)
        });
        let prog = match replacement {
            Ok(prog) => prog,
            Err(error) => {
                self.failed_probes = probes;
                self.parse_errors.insert(String::new(), crate::diag::from_legacy(&error, "parse"));
                self.rechecked = 0;
                self.ms = start.elapsed().as_secs_f64() * 1000.0;
                return;
            }
        };
        let mut tcx = crate::tcx::Tcx::new(); tcx.collect(&prog);
        let core = self.unit.core_crate;
        // No checking job can retain the old definition/type IDs after a graph
        // replacement. Use the existing auxiliary-unit retirement protocol.
        unsafe { crate::jit::retire_unit(&mut *self.unit); }
        self.code_view = None;
        self.unit = Unit::new(prog, tcx, core);
        self.files = self.unit.prog.current_source_module_files(|_| true).into_iter().collect();
        for (path, of) in &self.files {
            let Some(&file) = of.last() else { continue };
            self.sources.entry(path.clone()).or_insert_with(|| {
                let pf = &self.unit.prog.files[file as usize]; pf.src[..pf.src_len as usize].to_vec()
            });
        }
        self.parse_errors.clear();
        self.failed_probes.clear();
        self.checked.clear();
        self.refresh_front();
        self.bank = crate::check::ResidentBank::new(&self.unit.prog, &self.own_crates);
        if check_bodies { self.check(); }
        self.ms = start.elapsed().as_secs_f64() * 1000.0;
    }

    /// An editor query explicitly reaches a previously unlowered module. Queries
    /// run between checks, so rebuilding here cannot invalidate an active reader.
    pub fn reach_query_files(&mut self) -> Result<(), String> {
        if self.unit.prog.demand_plan.as_ref().is_some_and(|p| { let (n, total) = p.counts(); n != total }) {
            self.rebuild_sources(Vec::new(), false, true);
        }
        if self.query_ready() { Ok(()) } else { Err("fix parse errors before querying this package".into()) }
    }

    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        // A failed parse has no new semantic snapshot. As in a one-shot load, publish
        // parse failures alone until recovery; never label old semantic errors current.
        if self.parse_errors.is_empty() { return self.checked.clone(); }
        let mut out: Vec<_> = self.parse_errors.values().cloned().collect();
        out.sort_by(|a, b| (&a.file, a.line, a.col, &a.message).cmp(&(&b.file, b.line, b.col, &b.message)));
        out
    }

    pub fn emit_diagnostics(&self) {
        for d in self.diagnostics() {
            if crate::diag::enabled() { crate::diag::emit(&d); }
            else { println!("{}:{}:{}: {}", d.file, d.line, d.col, d.message); }
        }
    }

    fn emit(&self) {
        self.emit_diagnostics();
        let ds = self.diagnostics();
        let errors = ds.iter().filter(|d| d.severity == crate::diag::Severity::Error).count();
        let warnings = ds.iter().filter(|d| d.severity == crate::diag::Severity::Warning).count();
        if crate::diag::enabled() {
            println!("{{\"type\":\"summary\",\"errors\":{},\"warnings\":{warnings},\"ms\":{:.3},\"rechecked\":{},\"rss_mb\":{:.3},\"rss_before_trim_mb\":{:.3}}}", errors, self.ms, self.rechecked, self.rss_mb, self.rss_before_trim_mb);
        } else {
            println!("relax check: {} errors, {} rechecked, {:.3} ms, {:.1} MB RSS", errors, self.rechecked, self.ms, self.rss_mb);
        }
        let _ = std::io::stdout().flush();
    }

    fn trim(&mut self) {
        let sess = &self.unit.prog.session.clone();
        self.rss_before_trim_mb = crate::memstat::resident() as f64 / 1048576.0;
        // Constants may have used the JIT, and --deep certainly did. Recreate only the
        // execution shell so all code/data allocations and function slots are released;
        // the Program, interner and collected types remain warm at stable IDs.
        if self.unit.fns.len() != 0 {
            unsafe { crate::jit::retire_unit(&mut *self.unit); }
            let core = self.unit.prog.prelude_crate.unwrap_or(0);
            let prog = std::mem::replace(&mut self.unit.prog, crate::program::Program::new(sess));
            let tcx = std::mem::replace(&mut self.unit.tcx, crate::tcx::Tcx::new());
            let target_cache = self.unit.cache_target_only;
            self.unit = Unit::new(prog, tcx, core);
            self.unit.cache_target_only = target_cache;
        }
        self.unit.bodies.clear(); self.unit.old_bodies.clear();

        for m in self.unit.fns.iter_mut().filter_map(|f| f.meta.as_deref_mut()) { m.rir = None; m.spec = None; }
        self.unit.reload_specs.clear();
        // No worker can read these retired tables: this session has a single writer.
        unsafe {
            self.unit.tcx.alias_tys.reclaim();
            self.unit.prog.reclaim_caches();
        }
        if self.rss_mb == 0.0 || self.rechecked > 8 { crate::memstat::trim(); }
        self.rss_mb = crate::memstat::resident() as f64 / 1048576.0;
    }

    pub fn watch(&mut self, deep: bool) -> i32 {
        self.deep = deep;
        self.check();
        self.emit();
        let (tx, context) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                match line { Ok(line) => if tx.send(line).is_err() { break; }, Err(_) => break }
            }
        });
        let std = crate::std_dir();
        let mut watched: HashMap<String, _> = self.paths().into_iter().filter(|p| crate::vfs::relative_path(p, &std).is_none() && !p.contains("/.cargo/") && !p.contains("/rustlib/"))
            .map(|p| { let stamp = crate::reload::stamp(&p); (p, stamp) }).collect();
        let mut hot: HashSet<String> = self.files.iter().filter(|(_, of)| of.iter().any(|f| self.own_crates.contains(&self.unit.prog.file_crate[*f as usize]))).map(|(p, _)| p.clone()).collect();
        let mut tick = 0u32;
        loop {
            match context.recv_timeout(Duration::from_millis(5)) {
                Ok(line) => {
                    let request = crate::json::parse(line.as_bytes());
                    match request {
                        Ok(r) => match r.get("method").map(|m| m.str()) {
                            Some("shutdown") => return 0,
                            Some("check") => { self.check(); self.emit(); },
                            Some("didChange") => {
                                if let Some(crate::json::Json::Str(path)) = r.get("path") {
                                    match r.get("text") {
                                        Some(crate::json::Json::Str(text)) => self.did_change(path.clone(), text.clone()),
                                        _ => self.apply(&[path.clone()]),
                                    }
                                    self.emit();
                                }
                            }
                            _ => { self.protocol_error("unknown method"); }
                        },
                        Err(e) => self.protocol_error(&e),
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return 0,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
            tick = tick.wrapping_add(1);
            let mut changed = Vec::new();
            for (path, previous) in &mut watched {
                if tick % 20 != 0 && !hot.contains(path) { continue; }
                let stamp = crate::reload::stamp(path);
                if stamp != *previous { *previous = stamp; hot.insert(path.clone()); changed.push(path.clone()); }
            }
            if !changed.is_empty() { self.apply(&changed); self.emit(); }
            for p in self.paths() { if crate::vfs::relative_path(&p, &std).is_none() && !p.contains("/.cargo/") { watched.entry(p.clone()).or_insert_with(|| crate::reload::stamp(&p)); } }
        }
    }

    fn protocol_error(&mut self, message: &str) {
        let d = Diagnostic::new("run", "", 0, 0, message);
        if crate::diag::enabled() { crate::diag::emit(&d); } else { eprintln!("relax check: {}", message); }
    }
}

impl Drop for Session {
    fn drop(&mut self) { unsafe { crate::jit::retire_unit(&mut *self.unit); } }
}

#[cfg(test)]
mod resident_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) { std::fs::remove_dir_all(&self.0).unwrap(); }
    }

    fn unit(dir: &Path) -> (Box<Unit>, u32, u32) {
        relax_front::macros::uses::clear();
        relax_front::macros::uses::record(true);
        relax_front::program::set_record_import_uses(true);
        crate::borrowck::event::set_check_scope();
        let mut session = crate::Session::default();
        session.options.source_eager = true;
        let sess = std::sync::Arc::new(session);
        let mut prog = crate::program::Program::new(&sess);
        let cfg = crate::cfg::CfgSet::host(&sess, &[]);
        let dep_path = dir.join("dep.rs").to_string_lossy().into_owned();
        let app_path = dir.join("app.rs").to_string_lossy().into_owned();
        crate::borrowck::event::set_app_scope(vec![dep_path.clone(), app_path.clone()]);
        let dep = prog.load_crate("dep", &dep_path, 2021, cfg.clone(), Vec::new()).unwrap();
        let name = prog.syms.intern("dep");
        let app = prog.load_crate("app", &app_path, 2021, cfg, vec![(name, dep)]).unwrap();
        prog.resolve_imports();
        prog.own_crates = vec![true; prog.crates.len()];
        for c in &mut prog.crates { c.validate = true; }
        prog.run_import_sim(&prog.own_crates.clone());
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        (Unit::new(prog, tcx, 0), dep, app)
    }

    fn parity(s: &Session, dir: &Path, step: &str) -> Vec<Diagnostic> {
        relax_types::lint::reset_sink();
        relax_types::lint_levels::clear_expectations();
        crate::borrowck::clear_verdict_notes();
        let (mut u, dep, app) = unit(dir);
        crate::syms::set_unit(&mut *u);
        let front = u.prog.errors.iter().chain(&u.tcx.errors).cloned().collect();
        let (code, expected, _) = crate::check::check_crate_impl(&mut u, app, &[dep, app], front, false, false, None, None);
        unsafe { crate::jit::retire_unit(&mut *u); }
        assert_eq!(s.exit_code, code, "{step}: exit status, resident {:?}, one-shot {expected:?}", s.diagnostics());
        assert_eq!(s.diagnostics(), expected, "{step}: ordered diagnostics and spans");
        expected
    }

    #[test]
    fn serve_resident_parity_matches_one_shot_across_edits() {
        isolated_test!(serve_resident_parity_matches_one_shot_across_edits);
        let dir = Fixture(std::env::temp_dir().join(format!("relax-resident-{}", std::process::id())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let dep = "#![no_std]\npub const BASE: u32 = 1;\npub fn value() -> u32 { 1 }\npub fn other() -> u32 { 4 }\n";
        let app = "#![no_std]\nmod sub;\npub fn f() -> u32 { dep::value() }\n";
        let sub = "use dep::BASE;\nconst LOCAL: u32 = BASE;\npub fn helper() { let _ = LOCAL; }\n";
        // Reach the submodule's item from the beginning, so the baseline is clean.
        let app = app.replace("dep::value()", "sub::helper(); dep::value()");
        for (file, src) in [("app.rs", app.as_str()), ("dep.rs", dep), ("sub.rs", sub)] {
            std::fs::write(dir.0.join(file), src).unwrap();
        }
        let (u, dependency, root) = unit(&dir.0);
        let mut s = Session::new(u, root, Vec::new());
        s.check();
        assert!(parity(&s, &dir.0, "initial").is_empty());
        let edit = |s: &mut Session, file: &str, text: &str, step: &str| {
            let path = dir.0.join(file);
            std::fs::write(&path, text).unwrap();
            s.did_change(path.to_string_lossy().into_owned(), text.into());
            parity(s, &dir.0, step)
        };
        let has = |ds: &[Diagnostic], text: &str| ds.iter().any(|d| d.message.contains(text));
        let imported = app.replace("pub fn f", "use dep::value;\npub fn f").replace("dep::value()","value()");
        assert!(edit(&mut s, "app.rs", &app.replace("sub::helper();", "let _ = 0; sub::helper();"), "unchanged constant import").is_empty());
        assert!(edit(&mut s, "app.rs", &app, "restored body with unchanged constant import").is_empty());
        assert!(edit(&mut s, "app.rs", &imported, "used import").is_empty());
        assert!(has(&edit(&mut s, "app.rs", &imported.replace("value() }", "2 }"), "last import use removed"), "unused import"));
        let macros = "#![no_std]\nmacro_rules! priv_m { () => { 1u32 }; }\npub fn f() -> u32 { priv_m!() }\n#[macro_export]\nmacro_rules! pub_m { () => { 2u32 }; }\nfn dead() {}\n";
        assert!(has(&edit(&mut s, "app.rs", macros, "private macro in use"), "dead"));
        let ds = edit(&mut s, "app.rs", &macros.replace("priv_m!()", "\n    let x = 1u32;\n    x\n"), "private macro call removed");
        assert!(!s.bank.iface_changed, "removing the invocation is a body edit");
        let warning = ds.iter().find(|d| d.message.contains("unused macro definition: `priv_m`")).expect("private macro warning");
        assert_eq!((warning.line, warning.col), (2, 14));
        assert!(ds.iter().all(|d| d.code != "E0428"), "shifted exported macro");

        let expect = "#![no_std]\n#[expect(unused_variables)]\npub fn f() -> u32 { let x = 1; true }\n";
        assert!(edit(&mut s, "app.rs", expect, "type error before expectation").iter().any(|d| d.code == "E0308"));
        assert!(edit(&mut s, "app.rs", &expect.replace("true", "1"), "fulfilled expectation").is_empty());
        assert!(has(&edit(&mut s, "app.rs", &expect.replace("true", "x"), "unfulfilled expectation"), "unfulfilled"));
        let borrow = "#![no_std]\npub fn f(x: &mut u32) -> &mut u32 { let y = &mut *x; *x = 2; y }";
        assert!(edit(&mut s, "app.rs", borrow, "borrow conflict").iter().any(|d| d.severity == crate::diag::Severity::Error));
        assert!(edit(&mut s, "app.rs", &borrow.replace("*x = 2;", ""), "borrow fix").is_empty());
        assert!(edit(&mut s, "app.rs", &app.replace("dep::value()", "false"), "wrong return").iter().any(|d| d.code == "E0308"));
        assert!(edit(&mut s, "app.rs", &app, "return fixed").is_empty());
        assert!(edit(&mut s, "dep.rs", &dep.replace("{ 1 }", "{ 2 }"), "dependency body").is_empty());
        assert_eq!(s.bank.fresh_crates, [dependency], "downstream crate stayed cached");
        assert_eq!(s.rechecked, 1, "only the changed owner was checked");
        assert!(!s.bank.iface_changed);
        let ds = edit(&mut s, "dep.rs", &dep.replace("value() -> u32 { 1 }", "value() -> bool { true }"), "dependency interface");
        assert!(s.bank.iface_changed && s.bank.fresh_crates.contains(&root));
        assert!(ds.iter().any(|d| d.code == "E0308"));
        assert!(edit(&mut s, "dep.rs", dep, "dependency restored").is_empty());

        let linted = app.replace("mod sub;", "#![warn(non_ascii_idents)]\nmod sub;");
        assert!(edit(&mut s, "app.rs", &linted, "token lint enabled").is_empty());
        let ds = edit(&mut s, "app.rs", &linted.replace("sub::helper();", "let café = 1; let _ = café; sub::helper();"), "non-ASCII identifier");
        assert!(has(&ds, "non_ascii_idents") && !s.bank.iface_changed);
        assert!(edit(&mut s, "app.rs", &linted, "identifier removed").is_empty() && !s.bank.iface_changed);
        let array = linted.replace("sub::helper();", "let n = 4; let _ = [0u8; n]; sub::helper();");
        assert!(edit(&mut s, "app.rs", &array, "body anonymous const").iter().any(|d| d.severity == crate::diag::Severity::Error));
        assert!(edit(&mut s, "app.rs", &array.replace("let n = 4; ", "").replace("0u8; n", "0u8; 4"), "array length fixed").is_empty());
        let sub = "use dep::other;\n#[expect(dead_code)]\nfn quiet() {}\npub fn helper() {}\n";
        let ds = edit(&mut s, "sub.rs", sub, "submodule recollection");
        assert_eq!(ds.len(), 1);
        assert!(has(&ds, "unused import") && s.bank.iface_changed);
        let ds = edit(&mut s, "app.rs", &linted.replace("mod sub;", "mod sub;\nfn spare() {}"), "root recollection with submodule warnings");
        assert!(s.bank.iface_changed);
        assert_eq!(ds.len(), 2, "one unused import and one unused function");
        assert!(has(&ds, "unused import") && has(&ds, "function `spare` is never used"));
    }
    /// A fixture of `dep.rs` (a small dependency), `app.rs` and the other `files`, and a resident
    /// session on it after its first check (in parity with one-shot).
    fn start(name: &str, files: &[(&str, &str)]) -> (Fixture, Session) {
        let dir = Fixture(std::env::temp_dir().join(format!("relax-6a3-{name}-{}", std::process::id())));
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(dir.0.join("dep.rs"), "#![no_std]\npub const BASE: u32 = 1;\npub fn value() -> u32 { 1 }\n").unwrap();
        for (file, src) in files { std::fs::write(dir.0.join(file), src).unwrap(); }
        let (u, _, root) = unit(&dir.0);
        let mut s = Session::new(u, root, Vec::new());
        s.check();
        parity(&s, &dir.0, "initial");
        (dir, s)
    }

    /// Writes `text` to `file`, tells the session and checks parity: the diagnostics.
    fn step(s: &mut Session, dir: &Fixture, file: &str, text: &str, step: &str) -> Vec<Diagnostic> {
        let path = dir.0.join(file);
        std::fs::write(&path, text).unwrap();
        s.did_change(path.to_string_lossy().into_owned(), text.into());
        parity(s, &dir.0, step)
    }

    fn has(ds: &[Diagnostic], text: &str) -> bool { ds.iter().any(|d| d.message.contains(text)) }

    #[test]
    fn serve_6a3_body_edit_keeps_non_hole_and_raw_string_const_cached() {
        isolated_test!(serve_6a3_body_edit_keeps_non_hole_and_raw_string_const_cached);
        let app = "#![no_std]\npub fn f() -> u32 { let _ = GUIDE; AFTER + S(1).0 }\nconst GUIDE: &str = r#\"# heading \"quoted\"\"#;\nconst AFTER: u32 = 1;\n#[derive(Clone)]\npub struct S(pub u32);\npub fn g() -> u32 { AFTER }\n";
        let (dir, mut s) = start("const_cached", &[("app.rs", app)]);
        assert!(s.diagnostics().is_empty(), "{:?}", s.diagnostics());
        let grown = app.replace("{ let _ = GUIDE;", "{\n    let a = 2;\n    let _ = a;\n    let _ = GUIDE;");
        assert!(step(&mut s, &dir, "app.rs", &grown, "three lines into the first body").is_empty());
        assert!(!s.bank.iface_changed, "a body edit");
        assert_eq!(s.rechecked, 1, "the constants, the derive and `g` below the edit stayed cached");
        assert!(step(&mut s, &dir, "app.rs", &grown.replace("let a = 2;", "let a = 3;"), "same lines, other body").is_empty());
        assert_eq!(s.rechecked, 1, "a second body edit");
        let ds = step(&mut s, &dir, "app.rs", &grown.replace("AFTER + S(1).0", "AFTER + S(1).0 + true"), "error in the edited body");
        assert!(ds.iter().any(|d| d.severity == crate::diag::Severity::Error), "{ds:?}");
        assert!(step(&mut s, &dir, "app.rs", app, "restored").is_empty());
    }

    #[test]
    fn serve_6a3_body_edit_toggles_private_dead_code_and_field_reads() {
        isolated_test!(serve_6a3_body_edit_toggles_private_dead_code_and_field_reads);
        let app = "#![no_std]\nstruct P { x: u32, y: u32 }\nfn helper() -> u32 { 1 }\nfn unused_too() {}\npub fn f() -> u32 { let p = P { x: 1, y: 2 }; p.x }\n";
        let (dir, mut s) = start("dead_toggle", &[("app.rs", app)]);
        let ds = s.diagnostics();
        assert!(has(&ds, "`y` is never read") && has(&ds, "`helper` is never used") && has(&ds, "`unused_too` is never used"), "{ds:?}");
        let live = app.replace("p.x }", "p.x + p.y + helper() }");
        let ds = step(&mut s, &dir, "app.rs", &live, "field read and helper called");
        assert!(!has(&ds, "`y` is never read") && !has(&ds, "`helper`") && has(&ds, "`unused_too` is never used"), "{ds:?}");
        assert!(!s.bank.iface_changed);
        let ds = step(&mut s, &dir, "app.rs", &live.replace(" + helper()", ""), "helper dead again");
        assert!(!has(&ds, "`y` is never read") && has(&ds, "`helper` is never used"), "{ds:?}");
        let ds = step(&mut s, &dir, "app.rs", app, "field dead again");
        assert!(has(&ds, "`y` is never read") && has(&ds, "`helper` is never used"), "{ds:?}");
    }

    #[test]
    fn serve_6a3_body_edit_shifts_lines_of_item_and_late_iface_warnings() {
        isolated_test!(serve_6a3_body_edit_shifts_lines_of_item_and_late_iface_warnings);
        let app = "#![no_std]\npub fn f() -> u32 { 1 }\npub const lower: u32 = 1;\npub struct bad_name;\n#[allow(dead_code)]\nfn Bad() {}\npub fn g(x: (u32)) -> u32 { x }\n\
            pub struct S;\nimpl S {\n    pub fn m(&self) -> u32 { 1 }\n    pub fn n(_x: (u32)) {}\n}\npub fn after(_y: (u8)) {}\n";
        let (dir, mut s) = start("shift_lines", &[("app.rs", app)]);
        let before = s.diagnostics();
        assert!(before.len() >= 3, "{before:?}");
        let ds = step(&mut s, &dir, "app.rs", &app.replace("{ 1 }\npub const", "{\n    let a = 1;\n    a\n}\npub const"), "body grows by three lines");
        assert!(!s.bank.iface_changed);
        assert_eq!(ds.len(), before.len(), "{ds:?}");
        for (a, b) in before.iter().zip(&ds) { assert_eq!((b.message.as_str(), b.line), (a.message.as_str(), a.line + 3), "shifted warning"); }
        let ds = step(&mut s, &dir, "app.rs", &app.replace("{ 1 }\npub const", "{\n    1 }\npub const"), "body shrinks to one more line");
        for (a, b) in before.iter().zip(&ds) { assert_eq!(b.line, a.line + 1, "{}", b.message); }
        let method = app.replace("{\n    1 }\npub const", "{ 1 }\npub const").replace("-> u32 { 1 }\n    pub fn n", "-> u32 {\n        2\n    }\n    pub fn n");
        let ds = step(&mut s, &dir, "app.rs", &method, "a method body inside an impl grows");
        assert_eq!(ds.len(), before.len(), "{ds:?}");
        let ds = step(&mut s, &dir, "app.rs", app, "restored");
        for (a, b) in before.iter().zip(&ds) { assert_eq!((b.message.as_str(), b.line), (a.message.as_str(), a.line)); }
    }

    #[test]
    fn serve_6a3_non_ascii_dedup_across_files_and_dirty_file() {
        isolated_test!(serve_6a3_non_ascii_dedup_across_files_and_dirty_file);
        let app = "#![no_std]\n#![warn(non_ascii_idents)]\nmod a;\nmod b;\npub fn f() { a::g(); b::h(); }\n";
        let a = "pub fn g() { let café = 1; let _ = café; }\n";
        let b = "pub fn h() { let café = 2; let _ = café; }\n";
        let (dir, mut s) = start("non_ascii", &[("app.rs", app), ("a.rs", a), ("b.rs", b)]);
        let in_file = |ds: &[Diagnostic], f: &str| ds.iter().filter(|d| d.message.contains("non-ASCII")).map(|d| d.file.ends_with(f)).collect::<Vec<_>>();
        assert_eq!(in_file(&s.diagnostics(), "a.rs"), [true], "{:?}", s.diagnostics());
        let ds = step(&mut s, &dir, "a.rs", &a.replace("= 1", "= 3"), "first file's body edit");
        assert_eq!(in_file(&ds, "a.rs"), [true], "the edited file is still the first: {ds:?}");
        let ds = step(&mut s, &dir, "a.rs", "pub fn g() {}\n", "first file loses it");
        assert_eq!(in_file(&ds, "b.rs"), [true], "{ds:?}");
        let ds = step(&mut s, &dir, "b.rs", &format!("\n{b}"), "second file shifts");
        assert_eq!(in_file(&ds, "b.rs"), [true], "{ds:?}");
        let ds = step(&mut s, &dir, "a.rs", a, "first file has it again");
        assert_eq!(in_file(&ds, "a.rs"), [true], "{ds:?}");
    }

    #[test]
    fn serve_6a3_body_lint_levels_expect_and_forbid_conflict() {
        isolated_test!(serve_6a3_body_lint_levels_expect_and_forbid_conflict);
        let app = "#![no_std]\n#![forbid(unused_variables)]\npub fn f() { let _x = 1; }\n#[expect(unused_mut)]\npub fn g() -> u32 { let mut y = 1; y }\n";
        let (dir, mut s) = start("levels", &[("app.rs", app)]);
        assert!(s.diagnostics().is_empty(), "{:?}", s.diagnostics());
        let ds = step(&mut s, &dir, "app.rs", &app.replace("let _x = 1;", "#[allow(unused_variables)] let x = 1;"), "allow under forbid");
        assert!(ds.iter().any(|d| d.severity == crate::diag::Severity::Error), "{ds:?}");
        let ds = step(&mut s, &dir, "app.rs", &app.replace("let _x = 1;", "let x = 1;"), "forbidden unused variable");
        assert!(ds.iter().any(|d| d.severity == crate::diag::Severity::Error && d.message.contains("unused variable")), "{ds:?}");
        assert!(step(&mut s, &dir, "app.rs", app, "clean again").is_empty());
        assert_eq!(s.rechecked, 1, "the recovery from a level error checks only the edited owner");
        let stmt = app.replace("let _x = 1;", "#[expect(unused_mut)] let mut w = 1; let _ = w;");
        assert!(step(&mut s, &dir, "app.rs", &stmt, "statement expectation fulfilled").is_empty());
        assert!(has(&step(&mut s, &dir, "app.rs", &stmt.replace("let mut w", "let w"), "statement expectation unfulfilled"), "unfulfilled"));
        let ds = step(&mut s, &dir, "app.rs", &app.replace("let mut y", "let y"), "expectation unfulfilled by a body edit");
        assert!(has(&ds, "unfulfilled"), "{ds:?}");
        assert!(step(&mut s, &dir, "app.rs", app, "expectation fulfilled again").is_empty());
    }

    #[test]
    fn serve_6a3_parent_module_expect_fallback_soundness() {
        isolated_test!(serve_6a3_parent_module_expect_fallback_soundness);
        let app = "#![no_std]\n#[expect(non_snake_case, unused_variables)]\nmod sub;\npub fn f() { sub::g(); }\n";
        let sub = "pub fn g() { let Odd = 1; }\n";
        let (dir, mut s) = start("parent_expect", &[("app.rs", app), ("sub.rs", sub)]);
        assert!(s.diagnostics().is_empty(), "{:?}", s.diagnostics());
        let unfulfilled = |ds: &[Diagnostic]| ds.iter().filter(|d| d.message.contains("unfulfilled") && d.file.ends_with("app.rs")).count();
        let ds = step(&mut s, &dir, "sub.rs", &sub.replace("Odd", "_odd"), "child body edit unfulfils both");
        assert_eq!((unfulfilled(&ds), ds.len()), (2, 2), "{ds:?}");
        assert!(step(&mut s, &dir, "sub.rs", sub, "child body edit fulfils both again").is_empty());
        let ds = step(&mut s, &dir, "sub.rs", &sub.replace("let Odd = 1;", "let Odd = 1; let _ = Odd;"), "one unfulfilled");
        assert_eq!((unfulfilled(&ds), ds.len()), (1, 1), "{ds:?}");
        assert!(step(&mut s, &dir, "sub.rs", sub, "both fulfilled").is_empty());
        let ds = step(&mut s, &dir, "app.rs", &app.replace("#[expect", "pub fn above() {\n    let _ = 1;\n\n}\n#[expect"), "lines above the parent's expectation");
        assert!(ds.is_empty(), "no false unfulfilled expectation: {ds:?}");
        let ds = step(&mut s, &dir, "app.rs", &app.replace("#[expect", "pub fn above() {\n    let _ = 2;\n\n\n}\n#[expect"), "a body edit above it");
        assert!(ds.is_empty() && !s.bank.iface_changed, "{ds:?}");
    }

    #[test]
    fn serve_6a3_body_edit_feature_gate_and_local_use_in_body() {
        isolated_test!(serve_6a3_body_edit_feature_gate_and_local_use_in_body);
        let app = "#![no_std]\npub fn f() -> u32 { 2 }\npub fn g() -> u32 { 3 }\n";
        let (dir, mut s) = start("gate_use", &[("app.rs", app)]);
        assert!(s.diagnostics().is_empty(), "{:?}", s.diagnostics());
        let ds = step(&mut s, &dir, "app.rs", &app.replace("{ 2 }", "{ use dep::BASE; 2 }"), "unused local import");
        assert!(has(&ds, "unused import"), "{ds:?}");
        assert!(step(&mut s, &dir, "app.rs", &app.replace("{ 2 }", "{ use dep::BASE; BASE }"), "local import used").is_empty());
        let ds = step(&mut s, &dir, "app.rs", &app.replace("{ 2 }", "{ use dep::NOPE; 2 }"), "unresolved local import");
        assert!(ds.iter().any(|d| d.severity == crate::diag::Severity::Error), "{ds:?}");
        assert!(step(&mut s, &dir, "app.rs", &app.replace("{ 2 }", "{ use dep::BASE; BASE }"), "local import resolves again").is_empty());
        let ds = step(&mut s, &dir, "app.rs", &app.replace("{ 3 }", "{ let v: Option<u32> = try { 3 }; v.unwrap() }"), "gated expression in a body");
        assert!(ds.iter().any(|d| d.severity == crate::diag::Severity::Error), "{ds:?}");
        assert!(step(&mut s, &dir, "app.rs", app, "gate gone").is_empty());
        assert!(step(&mut s, &dir, "app.rs", &app.replace("{ 3 }", "{ 4 }"), "plain body edit after").is_empty());
    }

    #[test]
    fn serve_6a3_error_then_fix_stays_incremental() {
        isolated_test!(serve_6a3_error_then_fix_stays_incremental);
        let app = "#![no_std]\npub fn f() -> u32 { 2 }\npub fn g() -> u32 { 3 }\npub fn h() -> u32 { dep::value() }\npub const K: u32 = 4;\n";
        let (dir, mut s) = start("error_fix", &[("app.rs", app)]);
        assert!(s.diagnostics().is_empty(), "{:?}", s.diagnostics());
        let ds = step(&mut s, &dir, "app.rs", &app.replace("{ 2 }", "{ false }"), "type error");
        assert!(ds.iter().any(|d| d.code == "E0308"), "{ds:?}");
        assert_eq!(s.rechecked, 1);
        assert!(step(&mut s, &dir, "app.rs", app, "fixed").is_empty());
        assert!(!s.bank.iface_changed);
        assert_eq!(s.rechecked, 1, "the fix rechecks only the owner that had the error");
        let ds = step(&mut s, &dir, "app.rs", &app.replace("{ 2 }", "{ let x: u32 = \"s\"; x }"), "another error");
        assert!(ds.iter().any(|d| d.code == "E0308"), "{ds:?}");
        assert!(step(&mut s, &dir, "app.rs", &app.replace("{ 3 }", "{ 5 }").replace("{ 2 }", "{ 6 }"), "fix plus another body").is_empty());
        assert_eq!(s.rechecked, 2);
        // (a constant whose evaluation fails is evaluated again after a body edit: its error stays)
        let bad = app.replace("pub const K: u32 = 4;", "pub const K: u32 = dep::BASE - 2;");
        let said = |ds: &[Diagnostic]| ds.iter().map(|d| (d.code.clone(), d.message.clone())).collect::<Vec<_>>();
        let before = step(&mut s, &dir, "app.rs", &bad, "a constant whose evaluation fails");
        assert!(!before.is_empty());
        let after = step(&mut s, &dir, "app.rs", &bad.replace("{ 3 }", "{ 7 }"), "a body edit beside it");
        assert_eq!(said(&before), said(&after));
    }

    #[test]
    fn serve_6a3_paths_gen_skips_refresh_on_body_edit() {
        isolated_test!(serve_6a3_paths_gen_skips_refresh_on_body_edit);
        let app = "#![no_std]\npub fn f() -> u32 { 2 }\n";
        let (dir, mut s) = start("paths_gen", &[("app.rs", app)]);
        let paths = s.paths();
        let gen = s.paths_gen;
        assert!(step(&mut s, &dir, "app.rs", &app.replace("{ 2 }", "{ 3 }"), "body edit").is_empty());
        assert_eq!(s.paths_gen, gen, "a body edit keeps the file set");
        std::fs::write(dir.0.join("extra.rs"), "pub fn e() {}\n").unwrap();
        assert!(step(&mut s, &dir, "app.rs", &format!("{app}pub mod extra;\n"), "new module").is_empty());
        assert_ne!(s.paths_gen, gen, "a new module file bumps the generation");
        assert!(s.paths().len() > paths.len() && s.paths().iter().any(|p| p.ends_with("extra.rs")));
        let gen = s.paths_gen;
        assert!(step(&mut s, &dir, "extra.rs", "pub fn e() { let _ = 1; }\n", "body edit in the new module").is_empty());
        assert_eq!(s.paths_gen, gen);
    }

    /// An out-of-line module's `#[expect]` in its parent, met by an interface late lint in the
    /// module's file: a body edit of the parent keys the expectation anew, and the module's kept
    /// late lints meet it again (no false unfulfilled expectation).
    #[test]
    fn serve_6a3_cross_file_late_iface_expect() {
        isolated_test!(serve_6a3_cross_file_late_iface_expect);
        let app = "#![no_std]\npub fn f() -> sub::S { sub::S }\n#[expect(unnameable_types)]\nmod sub;\n";
        let sub = "pub struct S;\n";
        let (dir, mut s) = start("late_expect", &[("app.rs", app), ("sub.rs", sub)]);
        assert!(s.diagnostics().is_empty(), "{:?}", s.diagnostics());
        let grown = |app: &str| app.replace("{ sub::S }", "{\n    let a = 1;\n    let _ = a;\n    sub::S\n}");
        let ds = step(&mut s, &dir, "app.rs", &grown(app), "parent body grows by three lines");
        assert!(ds.is_empty() && !s.bank.iface_changed, "{ds:?}");
        assert!(step(&mut s, &dir, "app.rs", &grown(app).replace("let a = 1;", "let a = 2;"), "parent body edited again").is_empty());
        let root = "#![no_std]\n#![expect(unnameable_types)]\npub fn f() -> sub::S { sub::S }\nmod sub;\n";
        assert!(step(&mut s, &dir, "app.rs", root, "the expectation at the crate root").is_empty());
        let ds = step(&mut s, &dir, "app.rs", &grown(root), "root body grows by three lines");
        assert!(ds.is_empty() && !s.bank.iface_changed, "{ds:?}");
        assert!(step(&mut s, &dir, "app.rs", &grown(root).replace("let a = 1;", "let a = 2;"), "root body edited again").is_empty());
    }

    /// A body edit that removes an item inside a body (`inner`) drops its stored facts: the import
    /// only it used is reported unused.
    #[test]
    fn serve_6a3_removed_local_fn_drops_agg_import_use() {
        isolated_test!(serve_6a3_removed_local_fn_drops_agg_import_use);
        let app = "#![no_std]\nuse dep::value;\npub fn f() -> u32 { fn inner() -> u32 { value() } inner() }\npub fn g() -> u32 { 1 }\n";
        let (dir, mut s) = start("local_fn", &[("app.rs", app)]);
        assert!(s.diagnostics().is_empty(), "{:?}", s.diagnostics());
        let ds = step(&mut s, &dir, "app.rs", &app.replace("{ fn inner() -> u32 { value() } inner() }", "{ 1 }"), "local fn removed");
        assert!(!s.bank.iface_changed, "removing a local fn is a body edit");
        assert!(has(&ds, "unused import: `dep::value`"), "{ds:?}");
        let ds = step(&mut s, &dir, "app.rs", &app.replace("pub fn g() -> u32 { 1 }", "pub fn g() -> u32 { 2 }")
            .replace("{ fn inner() -> u32 { value() } inner() }", "{ 1 }"), "another body edit after");
        assert!(has(&ds, "unused import: `dep::value`"), "{ds:?}");
        assert!(step(&mut s, &dir, "app.rs", app, "local fn back").is_empty());
    }

    /// A body edit of an out-of-line module whose items pass reports in its parent (the module's
    /// name) runs the crate's item lints whole: its lint attributes and their expectations in the
    /// other files run whole with them, and stay reported on later body edits.
    #[test]
    fn serve_6a3_item_lint_again_preserves_other_files_lint_levels() {
        isolated_test!(serve_6a3_item_lint_again_preserves_other_files_lint_levels);
        let app = "#![no_std]\n#[allow(unknown_bogus_lint)]\n#[expect(unused_variables)]\nfn live() {}\npub mod BadMod;\npub fn entry() { live(); BadMod::h(); }\n";
        let bad = "pub fn h() -> u32 { 1 }\n";
        let (dir, mut s) = start("again_levels", &[("app.rs", app), ("BadMod.rs", bad)]);
        let before = s.diagnostics();
        assert!(has(&before, "snake case") && has(&before, "unknown lint") && has(&before, "unfulfilled"), "{before:?}");
        let ds = step(&mut s, &dir, "BadMod.rs", &bad.replace("1", "2"), "module body edit");
        assert!(!s.bank.iface_changed);
        assert_eq!(ds, before, "the parent's lint level reports stay");
        let ds = step(&mut s, &dir, "BadMod.rs", &bad.replace("1", "3"), "second module body edit");
        assert_eq!(ds, before, "and stay on the next edit");
    }

    /// A body edit of a block's lint attributes gives the dead code pass no base kept from before
    /// it. (The removed body-local `use` half of this case is not here: removing `use m::BASE;`
    /// from a body still leaves `m`'s re-export used, with no base kept; it waits on a ruling.)
    #[test]
    fn serve_6a3_block_allow_and_removed_local_use_invalidate_dead_base() {
        isolated_test!(serve_6a3_block_allow_and_removed_local_use_invalidate_dead_base);
        let app = "#![no_std]\npub fn f() -> u32 { #[allow(dead_code)] { fn dead_in_block() {} } 1 }\n";
        let (dir, mut s) = start("block_allow", &[("app.rs", app)]);
        assert!(s.diagnostics().is_empty(), "{:?}", s.diagnostics());
        let ds = step(&mut s, &dir, "app.rs", &app.replace("#[allow(dead_code)] ", ""), "block allow removed");
        assert!(has(&ds, "`dead_in_block` is never used") && !s.bank.iface_changed, "{ds:?}");
        let ds = step(&mut s, &dir, "app.rs", app, "block allow back");
        assert!(ds.is_empty() && !s.bank.iface_changed, "{ds:?}");
    }

    /// A body edit of the root while the submodule's owner, whose signature holds a constant, is
    /// replayed together with its crate's others: neither the signature's constant nor the body's
    /// is dead; one the body stops using is.
    #[test]
    fn serve_6a3_implicit_owner_with_sig_anon_const_joined() {
        isolated_test!(serve_6a3_implicit_owner_with_sig_anon_const_joined);
        let app = "#![no_std]\nmod sub;\npub fn f() -> usize { sub::use_both([0; 3]) }\n";
        let sub = "const SIG_N: usize = 2;\nconst BODY_N: usize = 7;\npub fn use_both(_: [u8; SIG_N + 1]) -> usize { BODY_N }\n";
        let (dir, mut s) = start("sig_anon", &[("app.rs", app), ("sub.rs", sub)]);
        assert!(s.diagnostics().is_empty(), "{:?}", s.diagnostics());
        let ds = step(&mut s, &dir, "app.rs", &app.replace("[0; 3]", "[1; 3]"), "root body edit");
        assert!(ds.is_empty() && !s.bank.iface_changed, "{ds:?}");
        let ds = step(&mut s, &dir, "app.rs", app, "root body restored");
        assert!(ds.is_empty(), "{ds:?}");
        let ds = step(&mut s, &dir, "sub.rs", &sub.replace("{ BODY_N }", "{ 0 }"), "submodule body stops using BODY_N");
        assert!(has(&ds, "`BODY_N` is never used") && !has(&ds, "SIG_N"), "{ds:?}");
        let ds = step(&mut s, &dir, "app.rs", &app.replace("[0; 3]", "[2; 3]"), "root body edit with BODY_N dead");
        assert!(has(&ds, "`BODY_N` is never used") && !has(&ds, "SIG_N"), "{ds:?}");
    }

    #[test]
    fn a_base_trait_edit_recollects_its_dependents_before_coherence() {
        // A base crate's interface edit tombstones its old trait. The dependent impl of it
        // leaves the tables before the base is collected again, and coherence runs once,
        // after every affected crate is collected (it panicked in complete_args).
        isolated_test!(a_base_trait_edit_recollects_its_dependents_before_coherence);
        let dir = Fixture(std::env::temp_dir().join(format!("relax-resident-coherence-{}", std::process::id())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let dep = "#![no_std]\npub trait Name { fn n(&self) -> u32; }\npub struct A;\nimpl Name for A { fn n(&self) -> u32 { 0 } }\n";
        let app = "#![no_std]\npub struct L;\nimpl dep::Name for L { fn n(&self) -> u32 { 1 } }\npub fn f() -> u32 { dep::Name::n(&L) }\n";
        for (file, src) in [("app.rs", app), ("dep.rs", dep)] { std::fs::write(dir.0.join(file), src).unwrap(); }
        let (u, _, root) = unit(&dir.0);
        let mut s = Session::new(u, root, Vec::new());
        s.check();
        assert!(parity(&s, &dir.0, "initial").is_empty());
        let edit = |s: &mut Session, text: &str, step: &str| {
            let path = dir.0.join("dep.rs");
            std::fs::write(&path, text).unwrap();
            s.did_change(path.to_string_lossy().into_owned(), text.into());
            parity(s, &dir.0, step)
        };
        // a defaulted method: the trait is replaced, the dependent impl stays valid
        assert!(edit(&mut s, &dep.replace("u32; }", "u32; fn m(&self) -> u32 { 0 } }"), "defaulted method added").is_empty());
        let prog = &s.unit.prog;
        let name = (0..prog.defs.len() as u32).rev().map(DefId)
            .find(|&d| prog.def(d).kind == DefKind::Trait && prog.syms.str(prog.def(d).name) == "Name" && prog.is_live_def(d)).expect("the recollected trait");
        assert_eq!(s.unit.tcx.trait_impls_of(prog, name).len(), 2, "the base's and the app's impl name the recollected trait");
    }
}

#[cfg(test)]
mod lazy_tests {
    use super::*;

    #[test]
    fn warm_indexes_queries_and_appearing_files_follow_the_current_sources() {
        isolated_test!(warm_indexes_queries_and_appearing_files_follow_the_current_sources);
        let dir = std::env::temp_dir().join(format!("relax-warm-context-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"warm_rx\"\nversion=\"0.1.0\"\nedition=\"2021\"\n[lib]\npath=\"main.rs\"\n").unwrap();
        let root = dir.join("main.rs").to_string_lossy().into_owned();
        let idle = dir.join("idle.rs").to_string_lossy().into_owned();
        let added = dir.join("added.rs").to_string_lossy().into_owned();
        let original = "mod idle; pub struct Base; pub trait Mark {}";
        std::fs::write(&root, original).unwrap();
        std::fs::write(&idle, "pub struct Unused;").unwrap();
        let mut lazy = crate::Session::default(); lazy.options.source_eager = false;
        let sess = std::sync::Arc::new(lazy);
        let mut prog = crate::program::Program::new(&sess);
        let cfg = crate::cfg::CfgSet::host(&sess, &[]);
        prog.preload(vec![crate::preload::PreCrate { is_bin: false, harness: false,  name: "warm_rx".into(), root: root.clone(), edition: 2021, cfg: cfg.clone(), deps: Vec::new(), proc_macro: false, image_deps: Vec::new(), image_dep_names: Vec::new() }]);
        let krate = prog.load_crate("warm_rx", &root, 2021, cfg, Vec::new()).unwrap();
        prog.resolve_imports();
        let mut tcx = crate::tcx::Tcx::new(); tcx.collect(&prog);
        let mut warm = Session::new(Unit::new(prog, tcx, 0), krate, Vec::new());
        assert!(warm.file(&idle).is_none());
        assert!(warm.contains(&idle));
        warm.did_change(idle.clone(), "pub struct StillUnused;".into());
        let alias = std::fs::canonicalize(&idle).unwrap().to_string_lossy().into_owned();
        assert!(warm.contains(&alias), "RPC canonical paths must find skipped files");
        warm.did_change(alias.clone(), "pub struct NewUnused;".into());
        assert!(warm.file(&idle).is_none());
        warm.reach_query_files().unwrap();
        assert!(warm.file(&idle).is_some());
        assert!(warm.unit.prog.defs.iter().any(|d| warm.unit.prog.syms.str(d.name) == "NewUnused"));
        // A changed impl index can reach a previously unused file. An alias of
        // the same authored path must not resurrect the old overlay bytes.
        warm.did_change(alias, "impl crate::Mark for crate::Base {}".into());
        assert!(warm.query_ready(), "{:?}", warm.diagnostics());
        // The plan indexes both the crate root and the newly reached sibling.
        assert_eq!(warm.unit.prog.demand_plan.as_ref().unwrap().counts(), (2, 2));
        assert_eq!(warm.unit.prog.impls.len(), 1);
        warm.did_change(root.clone(), format!("{original} mod added; pub use added::value;"));
        assert!(!warm.query_ready());
        assert!(warm.contains(&added), "failed edit lost the missing-file probe");
        let added_alias = std::fs::canonicalize(&dir).unwrap().join("added.rs").to_string_lossy().into_owned();
        assert!(warm.contains(&added_alias), "a missing file must match its canonical parent spelling");
        std::fs::write(&added, "pub fn value() {}").unwrap();
        warm.apply(&[added.clone()]);
        assert!(warm.query_ready(), "{:?}", warm.diagnostics());
        assert!(warm.file(&added).is_some());
        assert!(warm.diagnostics().is_empty(), "{:?}", warm.diagnostics());
        drop(warm);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sibling_impl_index_survives_edits_and_eager_queries() {
        isolated_test!(sibling_impl_index_survives_edits_and_eager_queries);
        let dir = std::env::temp_dir().join(format!("relax-warm-impl-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"warm_impl\"\nversion=\"0.1.0\"\nedition=\"2021\"\n[lib]\npath=\"main.rs\"\n").unwrap();
        let root = dir.join("main.rs").to_string_lossy().into_owned();
        let sibling = dir.join("sibling.rs").to_string_lossy().into_owned();
        let idle = dir.join("idle.rs").to_string_lossy().into_owned();
        // Serve checks this uncalled body too. Nothing refers to `sibling`.
        let source = "mod sibling; mod idle; pub struct Base; pub trait Mark {} fn require<T: Mark>(_: T) {} pub fn caller() { require(Base); }";
        let implementation = "impl crate::Mark for crate::Base {}";
        std::fs::write(&root, source).unwrap();
        std::fs::write(&sibling, implementation).unwrap();
        // Identical unqualified names must not demand unrelated impls.
        std::fs::write(&idle, "pub struct Base; pub trait Mark {} impl Mark for Base {}").unwrap();
        let sess = std::sync::Arc::new(crate::Session::default());
        let mut prog = crate::program::Program::new(&sess);
        let cfg = crate::cfg::CfgSet::host(&sess, &[]);
        prog.preload(vec![crate::preload::PreCrate { is_bin: false, harness: false, name: "warm_impl".into(), root: root.clone(), edition: 2021, cfg: cfg.clone(), deps: Vec::new(), proc_macro: false, image_deps: Vec::new(), image_dep_names: Vec::new() }]);
        let krate = prog.load_crate("warm_impl", &root, 2021, cfg, Vec::new()).unwrap();
        prog.resolve_imports();
        let mut tcx = crate::tcx::Tcx::new(); tcx.collect(&prog);
        let mut warm = Session::new(Unit::new(prog, tcx, 0), krate, Vec::new());
        warm.check();
        assert!(warm.diagnostics().is_empty(), "{:?}", warm.diagnostics());
        assert!(warm.file(&sibling).is_some());
        assert!(warm.file(&idle).is_none());
        assert_eq!(warm.unit.prog.demand_plan.as_ref().unwrap().counts(), (2, 3));

        warm.reach_query_files().unwrap();
        assert!(warm.file(&idle).is_some());
        assert!(warm.unit.prog.session.options.source_eager);
        assert!(warm.unit.prog.session.options.rs_lazy);
        warm.did_change(root.clone(), format!("{source}\n"));
        assert!(warm.diagnostics().is_empty(), "{:?}", warm.diagnostics());
        assert!(!warm.unit.prog.session.options.source_eager);
        assert!(warm.file(&idle).is_none());
        assert!(warm.file(&sibling).is_some());
        assert_eq!(warm.unit.prog.demand_plan.as_ref().unwrap().counts(), (2, 3));

        warm.did_change(sibling.clone(), String::new());
        assert!(warm.diagnostics().iter().any(|d| d.code == "E0277"), "{:?}", warm.diagnostics());
        assert!(warm.file(&sibling).is_none());
        assert!(warm.file(&idle).is_none());
        warm.did_change(sibling, implementation.into());
        assert!(warm.diagnostics().is_empty(), "{:?}", warm.diagnostics());
        assert_eq!(warm.unit.prog.impls.len(), 1);
        assert!(warm.file(&idle).is_none());
        assert_eq!(warm.unit.prog.demand_plan.as_ref().unwrap().counts(), (2, 3));

        let added = dir.join("added.rs").to_string_lossy().into_owned();
        warm.did_change(root, format!("{source} mod added; pub use added::value;"));
        assert!(!warm.query_ready());
        std::fs::write(&added, "pub fn value() {}").unwrap();
        warm.apply(&[added.clone()]);
        assert!(warm.query_ready(), "{:?}", warm.diagnostics());
        assert!(warm.diagnostics().is_empty(), "{:?}", warm.diagnostics());
        assert!(warm.file(&added).is_some());
        assert!(warm.file(&idle).is_none(), "recovering a missing module must stay lazy");
        drop(warm);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sibling_blanket_impl_is_reached_by_its_trait_index() {
        isolated_test!(sibling_blanket_impl_is_reached_by_its_trait_index);
        let dir = std::env::temp_dir().join(format!("relax-warm-blanket-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"warm_blanket\"\nversion=\"0.1.0\"\nedition=\"2021\"\n[lib]\npath=\"main.rs\"\n").unwrap();
        let root = dir.join("main.rs").to_string_lossy().into_owned();
        let sibling = dir.join("sibling.rs").to_string_lossy().into_owned();
        let idle = dir.join("idle.rs").to_string_lossy().into_owned();
        std::fs::write(&root, "mod sibling; mod idle; pub trait Mark {} fn require<T: Mark>(_: T) {} pub fn caller() { require(1u8); }").unwrap();
        std::fs::write(&sibling, "impl<T> crate::Mark for T {}").unwrap();
        std::fs::write(&idle, "pub trait Mark {} impl<T> Mark for T {}").unwrap();
        let sess = std::sync::Arc::new(crate::Session::default());
        let mut prog = crate::program::Program::new(&sess);
        let cfg = crate::cfg::CfgSet::host(&sess, &[]);
        prog.preload(vec![crate::preload::PreCrate { is_bin: false, harness: false, name: "warm_blanket".into(), root: root.clone(), edition: 2021, cfg: cfg.clone(), deps: Vec::new(), proc_macro: false, image_deps: Vec::new(), image_dep_names: Vec::new() }]);
        let krate = prog.load_crate("warm_blanket", &root, 2021, cfg, Vec::new()).unwrap();
        prog.resolve_imports();
        let mut tcx = crate::tcx::Tcx::new(); tcx.collect(&prog);
        let mut warm = Session::new(Unit::new(prog, tcx, 0), krate, Vec::new());
        warm.check();
        assert!(warm.diagnostics().is_empty(), "{:?}", warm.diagnostics());
        assert!(warm.file(&sibling).is_some());
        assert!(warm.file(&idle).is_none());
        assert_eq!(warm.unit.prog.impls.len(), 1);
        assert_eq!(warm.unit.prog.demand_plan.as_ref().unwrap().counts(), (2, 3));
        drop(warm);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod round45_tests {
    use super::*;

    /// One file declared as two modules (`#[path]`), each with its own `here!`: each `label`
    /// returns an opaque of a different hidden type. The check server borrow-checks the caller
    /// as the borrow check types it, where the call's destination is the callee's opaque, as
    /// its signature has it; typed as the revealed codegen instance, the destination was the
    /// hidden type (`&str`, `u32`) and the check reported a MIR bug (call dest mismatch, 11-17).
    #[test]
    fn a_call_to_an_opaque_return_of_a_module_file_borrow_checks() {
        isolated_test!(a_call_to_an_opaque_return_of_a_module_file_borrow_checks);
        let dir = std::env::temp_dir().join(format!("relax-check-rpit-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("shared")).unwrap();
        let root = dir.join("lib.rs").to_string_lossy().into_owned();
        std::fs::write(&root, "#![no_std]\npub trait Shown {}\nimpl Shown for &'static str {}\nimpl Shown for u32 {}\n\
            macro_rules! here { () => { \"one\" }; }\n#[path = \"shared/value.rs\"]\nmod first;\n\
            macro_rules! here { () => { 2u32 }; }\n#[path = \"shared/value.rs\"]\nmod second;\n\
            pub fn both() { let _ = (first::label(), second::label()); }\n").unwrap();
        std::fs::write(dir.join("shared/value.rs"), "pub fn label() -> impl crate::Shown { here!() }\n").unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let mut prog = crate::program::Program::new(&session);
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let krate = prog.load_crate("module_file", &root, 2021, cfg, vec![]).unwrap();
        prog.resolve_imports();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut warm = Session::new(Unit::new(prog, tcx, 0), krate, Vec::new());
        warm.check();
        let said: Vec<String> = warm.diagnostics().iter().map(|d| d.message.clone()).collect();
        assert!(said.is_empty(), "the caller of both opaques borrow-checks: {said:?}");
        drop(warm);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The item checks (an impl's items against its trait's) are the front's: an impl method's
    /// signature edit reports E0053 (its crate collected again), and a body edit above the impl
    /// moves the error with its item, where a one-shot check of the new text places it. Both ways
    /// an edit is taken: the sources rebuilt (a lazy session's) and the crate collected again.
    #[test]
    fn an_impl_signature_edit_reports_e0053_at_its_line_after_a_body_edit() {
        isolated_test!(an_impl_signature_edit_reports_e0053_at_its_line_after_a_body_edit);
        let dir = std::env::temp_dir().join(format!("relax-check-items-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("lib.rs").to_string_lossy().into_owned();
        let source = "#![no_std]\npub fn above() {}\npub trait Shape { fn area(&self, scale: u32) -> u32; }\n\
            pub struct Square;\nimpl Shape for Square { fn area(&self, scale: u32) -> u32 { scale } }\n";
        let signature = source.replace("fn area(&self, scale: u32) -> u32 { scale }", "fn area(&self, _: bool) -> u32 { 0 }");
        let shifted = signature.replace("pub fn above() {}", "pub fn above() {\n    let _ = 1;\n}");
        let e0053 = |warm: &Session| warm.diagnostics().iter().filter(|d| d.code == "E0053").map(|d| d.line).collect::<Vec<_>>();
        for lazy in [true, false] {
            std::fs::write(&root, source).unwrap();
            let session = std::sync::Arc::new(crate::Session::default());
            let mut prog = crate::program::Program::new(&session);
            let cfg = crate::cfg::CfgSet::host(&session, &[]);
            let krate = prog.load_crate("items", &root, 2021, cfg, vec![]).unwrap();
            prog.resolve_imports();
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            let mut warm = Session::new(Unit::new(prog, tcx, 0), krate, Vec::new());
            warm.lazy = lazy;
            warm.check();
            assert!(warm.diagnostics().is_empty(), "lazy {lazy}: {:?}", warm.diagnostics());
            warm.did_change(root.clone(), signature.clone());
            assert_eq!(e0053(&warm), vec![5], "lazy {lazy}, the signature edit: {:?}", warm.diagnostics());
            warm.did_change(root.clone(), shifted.clone());
            assert_eq!(e0053(&warm), vec![7], "lazy {lazy}, a body edit above the impl: {:?}", warm.diagnostics());
            warm.did_change(root.clone(), source.into());
            assert!(warm.diagnostics().is_empty(), "lazy {lazy}, the edits undone: {:?}", warm.diagnostics());
            drop(warm);
        }
        std::fs::remove_file(root).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn an_invalid_legacy_const_generic_argument_is_its_one_error() {
        // rustc 1.100: one error per call, at the node that creates a definition, worded as
        // rustc_ast_lowering's InvalidLegacyConstGenericArg; the call lowers to an error expression,
        // so the callee's generic arguments give no "type annotations needed" of their own. (rustc
        // rewrites calls of another crate's fn only: the callee is a dependency's.)
        isolated_test!(an_invalid_legacy_const_generic_argument_is_its_one_error);
        let dir = std::env::temp_dir().join(format!("relax-check-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dep_root = dir.join("dep.rs").to_string_lossy().into_owned();
        let root = dir.join("lib.rs").to_string_lossy().into_owned();
        std::fs::write(&dep_root, "#![no_std]\n#![feature(rustc_attrs)]\n#[rustc_legacy_const_generics(1)]\n\
            pub fn shift<const N: i32>(a: i32) -> i32 { a }\n").unwrap();
        std::fs::write(&root, "#![no_std]\npub fn calls(a: i32) {\n    let _ = dep::shift(a, (|| 2)());\n\
            \x20   let _ = dep::shift(a, const { 2 });\n}\n").unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let mut prog = crate::program::Program::new(&session);
        let dep = prog.load_crate("dep", &dep_root, 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let dep_name = prog.syms.intern("dep");
        let krate = prog.load_crate("legacy", &root, 2021, crate::cfg::CfgSet::host(&session, &[]), vec![(dep_name, dep)]).unwrap();
        prog.resolve_imports();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        // (the root's own errors, as run.rs gives the watch its load's)
        let mut pre = crate::check::own_errors(&prog, krate, &prog.errors, "resolve");
        pre.extend(crate::check::own_errors(&prog, krate, &tcx.errors, "typeck"));
        let mut warm = Session::new(Unit::new(prog, tcx, 0), krate, pre);
        warm.check();
        let found: Vec<(u32, u32, String)> = warm.diagnostics().iter().map(|d| (d.line, d.col, d.message.clone())).collect();
        let message = "invalid argument to a legacy const generic: cannot have const blocks, closures, async blocks or items";
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().all(|(_, _, m)| m.ends_with(message)), "{found:?}");
        assert_eq!(found.iter().map(|f| (f.0, f.1)).collect::<Vec<_>>(), [(3, 28), (4, 27)], "at the closure and the const block: {found:?}");
        drop(warm);
        std::fs::remove_file(root).unwrap();
        std::fs::remove_file(dep_root).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn checking_body_edits_publish_owner_legacy_results() {
        isolated_test!(checking_body_edits_publish_owner_legacy_results);
        let dir = std::env::temp_dir().join(format!("relax-check-r45-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("lib.rs").to_string_lossy().into_owned();
        let dep = dir.join("dep.rs").to_string_lossy().into_owned();
        let source = "#![no_std] pub fn a() -> i32 { dep::f(1, 2) } pub fn b() -> i32 { dep::f(3, 4) }";
        std::fs::write(&root, source).unwrap();
        std::fs::write(&dep, "#![no_std] #[rustc_legacy_const_generics(1)] pub fn f<const N: i32>(x: i32) -> i32 { x }").unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let mut prog = crate::program::Program::new(&session);
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let dependency = prog.load_crate("dep", &dep, 2021, cfg.clone(), vec![]).unwrap();
        let sym = prog.syms.intern("dep");
        let krate = prog.load_crate("edited", &root, 2021, cfg, vec![(sym, dependency)]).unwrap();
        prog.resolve_imports();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut warm = Session::new(Unit::new(prog, tcx, 0), krate, Vec::new());
        warm.check();
        assert!(warm.diagnostics().is_empty(), "{:?}", warm.diagnostics());
        let b = warm.unit.prog.defs.iter().enumerate().find(|(_, d)| warm.unit.prog.syms.str(d.name) == "b").map(|(i, _)| DefId(i as u32)).unwrap();
        let child = warm.unit.prog.legacy_const_args[&b].children[0].1;
        warm.did_change(root.clone(), source.replace("dep::f(1, 2)", "let x = 5; dep::f(x, 6)"));
        assert!(warm.diagnostics().is_empty(), "{:?}", warm.diagnostics());
        let result = &warm.unit.prog.legacy_const_args[&b];
        assert_eq!(result.file, warm.unit.prog.def(b).file);
        assert_eq!(result.children[0].1, child);
        assert_eq!(result.calls.len(), 1);
        warm.did_change(root.clone(), source.into());
        assert!(warm.diagnostics().is_empty(), "{:?}", warm.diagnostics());
        drop(warm);
        std::fs::remove_file(root).unwrap();
        std::fs::remove_file(dep).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}

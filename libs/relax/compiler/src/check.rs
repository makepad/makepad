//! `makepad check`: the app check, like `cargo check`: every function of the package's workspace
//! crates (every loaded crate whose sources are in the workspace, std excepted) is type- and
//! borrow-checked (generic ones polymorphically, as rustc checks generic bodies once); nothing
//! is compiled or run. Errors print as one line each; the exit code is 0 when there are none.
//!
//! `makepad selftest`: a test of Relax itself on a package -- the same checks, then every
//! non-generic function is compiled to machine code by the run's own per-function compile
//! (`jit::compile_slot`), and so is every instance, closure and glue those reach (rustc's
//! monomorphization collector for `build-pass`), on `RELAX_JOBS` threads. Every failure prints
//! as one line (`file:line:col: error|internal: ..`); `internal` marks a makepad run bug (a compiler
//! panic, an error without a user-facing code, or an error inside std or outside any crate).
//! `--root-only` and the watch session's deep check (`collect_deep`) cover the root
//! crate (and what it reaches) only.

macro_rules! eprintln {
    ($($arg:tt)*) => { if !crate::diag::enabled() { stderr_line!($($arg)*); } };
}

use relax_types::next_solver::{Goal, ParamEnvId};
use crate::jit::{self, FnKey, Unit};
use crate::program::{DefId, DefKind, Program};
use crate::tcx::Tcx;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Definition slices in crate order. Appending a deferred module can break that
/// order, at boot or during a check; in either case keep the original DefId order.
#[derive(Default)]
struct CrateDefRanges(Vec<std::ops::Range<usize>>);

impl CrateDefRanges {
    fn new(prog: &Program) -> Self {
        let mut end = 0;
        let mut ranges = Vec::with_capacity(prog.crates.len());
        for k in 0..prog.crates.len() {
            let start = end;
            while prog.defs.get(end).is_some_and(|d| d.krate as usize == k) { end += 1; }
            ranges.push(start..end);
        }
        if end == prog.defs.len() { Self(ranges) } else { Self::default() }
    }

    fn selected<'a>(&'a self, prog: &'a Program, include: impl Fn(usize) -> bool + Copy + 'a) -> impl Iterator<Item = DefId> + 'a {
        let ranges = self.0.last().is_some_and(|r| r.end == prog.defs.len()).then_some(&self.0);
        let selected = ranges.into_iter().flatten().enumerate().filter(move |(k, _)| include(*k)).flat_map(|(_, r)| r.clone());
        let scan = ranges.is_none().then_some(0..prog.defs.len()).into_iter().flatten().filter(move |&i| include(prog.defs[i].krate as usize));
        selected.chain(scan).map(|i| DefId(i as u32)).filter(|&d| prog.is_live_def(d))
    }
}

/// The bodies each crate of a check has left; the last one releases the crate's stored type
/// checks (`Tcx::release_checked_bodies`).
struct CrateRelease {
    left: Vec<std::sync::atomic::AtomicUsize>,
    holders: crate::fxhash::HashSet<crate::program::DefId>,
    released: std::sync::atomic::AtomicUsize,
}

impl CrateRelease {
    fn new(prog: &Program, ranges: &CrateDefRanges, owners: impl Iterator<Item = DefId>) -> CrateRelease {
        let mut left = vec![0usize; prog.crates.len()];
        for d in owners { left[prog.def(d).krate as usize] += 1; }
        let holders = Tcx::body_holders_of(prog, ranges.selected(prog, |k| left[k] > 0));
        CrateRelease { left: left.into_iter().map(Into::into).collect(), holders, released: Default::default() }
    }

    /// Body `d`'s check is over (each once).
    fn body_checked(&self, prog: &crate::program::Program, tcx: &crate::tcx::Tcx, d: crate::program::DefId) {
        use std::sync::atomic::Ordering::AcqRel;
        let krate = prog.def(d).krate;
        if self.left[krate as usize].fetch_sub(1, AcqRel) == 1 {
            self.released.fetch_add(tcx.release_checked_bodies(prog, krate, &self.holders), AcqRel);
            // (and the proof trees its bodies' diagnostics left: nothing after reads them)
            tcx.release_crate_check_memos(prog, krate);
        }
    }

    fn released(&self) -> usize { self.released.load(std::sync::atomic::Ordering::Acquire) }
}

/// Why a check stores no body verdict: the reasons of `met` that hold, in order. None: it
/// stores them.
fn bodies_refusal(met: &[(bool, &str)]) -> Option<String> {
    let why: Vec<&str> = met.iter().filter(|m| m.0).map(|m| m.1).collect();
    (!why.is_empty()).then(|| why.join(", "))
}

/// RELAX_CHECK_TIMES: one line per serial step of a check that took 50 ms or more
/// (RELAX_CHECK_TIMES=ms: every step, in milliseconds: a resident check's steps are short).
/// `kept`: the steps' milliseconds, for a check whose budget is asked for (`CheckBudget`).
struct StepTimes { on: bool, all: bool, t: std::time::Instant, label: &'static str, kept: Option<Vec<(&'static str, f64)>> }
impl StepTimes {
    fn new(label: &'static str) -> Self {
        let v = std::env::var_os("RELAX_CHECK_TIMES");
        StepTimes { all: v.as_deref() == Some("ms".as_ref()), on: v.is_some(), t: std::time::Instant::now(), label, kept: None }
    }
    fn mark(&mut self, step: &'static str) {
        let dt = self.t.elapsed();
        self.took(step, dt);
        if let Some(kept) = &mut self.kept { kept.push((step, dt.as_secs_f64() * 1e3)); }
        self.t = std::time::Instant::now();
    }
    fn took(&self, step: &str, dt: std::time::Duration) {
        if self.all { stderr_line!("relax check: step {} {} {:.3} ms", self.label, step, dt.as_secs_f64() * 1e3); }
        else if self.on && dt.as_millis() >= 50 { stderr_line!("relax check: {} {} {:.2} s", self.label, step, dt.as_secs_f64()); }
    }
}

fn check_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_CHECK_TRACE").is_some())
}

fn borrowck_unchecked() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_BORROWCK_UNCHECKED").is_some())
}

/// Errors of earlier phases (`file:line:col: ..` lines) that belong to the root crate's files.
pub fn own_errors(prog: &crate::program::Program, root: u32, errs: &[String], phase: &'static str) -> Vec<String> {
    let mut paths: Vec<&str> = Vec::new();
    for (i, p) in prog.file_paths.iter().enumerate() {
        if prog.file_crate.get(i).copied() == Some(root) {
            paths.push(p.as_str());
        }
    }
    errs.iter().filter(|e| paths.iter().any(|p| e.starts_with(p))).map(|e| {
        if crate::diag::enabled() { crate::diag::record(e.clone(),crate::diag::from_legacy(e,phase)) }
        else { e.clone() }
    }).collect()
}

/// The errors of `errs` (`file:line:col: ..` lines) in no file of the `checked` crates, counted by
/// the crate whose file they name, in the order those crates first come (`?`: a line that names
/// no file of the program).
pub fn foreign_errors<'e>(prog: &crate::program::Program, checked: &[u32], errs: impl Iterator<Item = &'e String>) -> Vec<(String, usize)> {
    let files: Vec<(&str, u32)> = prog.file_paths.iter().enumerate().filter_map(|(i, p)| prog.file_crate.get(i).map(|&c| (p.as_str(), c))).collect();
    let mut out: Vec<(String, usize)> = Vec::new();
    for e in errs {
        if files.iter().any(|(p, c)| checked.contains(c) && e.starts_with(p)) { continue; }
        let name = files.iter().find(|(p, _)| e.starts_with(p)).map_or("?", |&(_, c)| prog.syms.str(prog.crates[c as usize].name));
        match out.iter_mut().find(|(n, _)| n == name) {
            Some(x) => x.1 += 1,
            None => out.push((name.to_string(), 1)),
        }
    }
    out
}

/// Whether a crate named `name` comes from a registry (the cargo home's or the run dir's
/// `registry/`): a published crate, which builds under rustc -- its error is most likely a
/// makepad run divergence, and the check asks for a report (run.rs).
pub fn published_crate(prog: &crate::program::Program, name: &str) -> bool {
    prog.crates.iter().any(|c| prog.syms.str(c.name) == name && published_root(c.root_path()))
}

/// Whether the crate whose root file is `root` is a registry crate's.
pub(crate) fn published_root(root: &str) -> bool {
    use crate::vfs::canonical as canon;
    let root = canon(root);
    crate::dirs::registry_dirs().iter().any(|d| root.starts_with(&format!("{}/", canon(&d.to_string_lossy()).trim_end_matches('/'))))
}

/// The crates a one-shot `makepad check` covers: the root and every loaded crate whose root file
/// is in the workspace, except std (RELAX_STD may live inside it) and proc-macro crates (their
/// code runs in the macro host, never in the program).
pub fn workspace_crates(prog: &crate::program::Program, root: u32) -> Vec<u32> {
    workspace_crates_in(prog, root, 0..prog.crates.len() as u32)
}

/// A resident program can hold several revisions. Only examine this load's graph.
pub(crate) fn workspace_crates_in(prog: &Program, root: u32, graph: impl IntoIterator<Item = u32>) -> Vec<u32> {
    use crate::vfs::canonical as canon;
    let ws = format!("{}/", canon(&crate::run::workspace_dir()).trim_end_matches('/'));
    let std_dir = format!("{}/", canon(&crate::std_dir()).trim_end_matches('/'));
    graph.into_iter().filter(|&k| {
        if k == root { return true; }
        let c = &prog.crates[k as usize];
        let path = canon(c.root_path());
        path.starts_with(&ws) && !path.starts_with(&std_dir) && !c.proc_macro
            && !matches!(prog.syms.str(c.name), "core" | "alloc" | "std" | "proc_macro")
    }).collect()
}

/// The crates `makepad check` checks: the application's own -- the root and the crates of the
/// app's project tree that are not the framework (the one app-crate rule the check server and
/// Gandalf use, reload.rs gandalf_app_roots), as `cargo check` re-checks only what changed.
pub fn app_crates(prog: &crate::program::Program, root: u32) -> Vec<u32> {
    (0..prog.crates.len() as u32).filter(|&k| k == root || crate::borrowck::event::app_crate(prog, k)).collect()
}

/// The crates of Relax's std the program reads for its target (core, alloc, std and what the std
/// folder provides), proc_macro aside: the proc-macro world is this machine's.
pub fn std_crates(prog: &crate::program::Program) -> Vec<u32> {
    (0..prog.crates.len() as u32)
        .filter(|&k| std_crate(prog, k) && !prog.crates[k as usize].proc_macro && prog.syms.str(prog.crates[k as usize].name) != "proc_macro")
        .collect()
}

/// One selection for declaration validation, diagnostics and body checks.
pub fn checked_crates(prog: &crate::program::Program, root: u32, root_only: bool, workspace: bool, also: &[u32]) -> Vec<u32> {
    let mut crates = if root_only { vec![root] } else if workspace { workspace_crates(prog, root) } else { app_crates(prog, root) };
    for &k in also {
        if !crates.contains(&k) { crates.push(k); }
    }
    crates
}

/// The body owners of `crates` (fns with bodies, consts and statics with initializers), in
/// definition order.
pub(crate) fn body_owners(prog: &crate::program::Program, crates: &[u32]) -> Vec<crate::program::DefId> {
    let mut own = vec![false; prog.crates.len()];
    for &k in crates { own[k as usize] = true; }
    (0..prog.defs.len()).filter(|&i| own[prog.defs[i].krate as usize]).map(|i| crate::program::DefId(i as u32))
        .filter(|&d| prog.is_live_def(d))
        .filter_map(|d| crate::borrowck::body::CheckedBody::item(prog, d)).map(|b| b.owner).collect()
}

/// The audit compares resolved types and names across runs, using indices local to the body.
pub(crate) fn typeck_digest(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, body: &crate::typeck::Body) -> u128 {
    use crate::typeck::{ty_to_string, Res};
    let mut h = crate::sip::Sip128::new();
    for (types, typed) in [(&body.expr_ty, &body.expr_typed), (&body.pat_ty, &body.pat_typed)] {
        for (i, &ty) in types.iter().enumerate() {
            if typed.get(i) {
                h.u8(1);
                h.u64(i as u64);
                h.str(&ty_to_string(true, prog, tcx, ty));
            }
        }
        h.u8(0);
    }
    // Side tables are keyed by ExprId in the file's arena, including lazily parsed bodies.
    let index = |key| body.expr_ix(crate::ast::ExprId(key)) as u64;
    h.u64(body.res.len() as u64);
    for (&key, &res) in &body.res {
        h.u64(index(key));
        match res {
            Res::Def(d) => { h.u8(0); h.str(&prog.def_path(d)); }
            Res::Local(n) => { h.u8(1); h.u32(n); }
            Res::ConstParam(_) => h.u8(2),
            Res::Err => h.u8(3),
        }
    }
    for table in [&body.methods, &body.binops] {
        h.u64(table.len() as u64);
        for (&key, m) in table {
            h.u64(index(key));
            h.str(&prog.def_path(m.def));
            h.u32(m.derefs);
            h.u8(m.autoref);
            let args = tcx.tys.list(m.args);
            h.u64(args.len() as u64);
            for &ty in args { h.str(&ty_to_string(true, prog, tcx, ty)); }
        }
    }
    h.u64(body.errors.len() as u64);
    h.finish128()
}

/// RELAX_CHECK_AUDIT's folder, read once per run (reset_statics: a run in place reads it again).
static AUDIT_DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

pub(crate) fn audit_dir() -> Option<&'static Path> {
    AUDIT_DIR.get_or_init(|| {
        let _keep = crate::zone_alloc::kept();
        std::env::var_os("RELAX_CHECK_AUDIT").map(PathBuf::from)
    }).as_deref()
}

pub(crate) type AuditReads = relax_session::sync::Mutex<Vec<(DefId, DefId)>>;

/// One attempt at a body check. An unwind records its reads before the worker retries.
pub(crate) struct ReadBarrier<'a> {
    owner: DefId,
    reads: &'a AuditReads,
}

impl<'a> ReadBarrier<'a> {
    pub(crate) fn begin(prog: &Program, owner: DefId, reads: &'a AuditReads) -> Self {
        relax_types::type_queries::read_barrier_begin(prog.def(owner).krate);
        Self { owner, reads }
    }
}

impl Drop for ReadBarrier<'_> {
    fn drop(&mut self) {
        let reads = relax_types::type_queries::read_barrier_end();
        if !reads.is_empty() {
            self.reads.lock().unwrap_or_else(|p| p.into_inner()).extend(reads.into_iter().map(|r| (self.owner, r)));
        }
    }
}

#[derive(Default)]
struct CrateAudit {
    hit: Option<u128>,
    // Definition order breaks ties between equal printed paths, regardless of worker order.
    bodies: BTreeMap<DefId, (String, u128)>,
    holes: BTreeMap<(DefId, DefId), (String, String)>,
    incomplete: Vec<String>,
}

/// A printed impl path can name several bodies. Compare all its rows in definition order.
fn differing_body_paths<'a>(old: &'a str, current: &'a str) -> Vec<&'a str> {
    let mut paths = BTreeMap::<&str, [Vec<&str>; 2]>::new();
    for (i, snapshot) in [old, current].into_iter().enumerate() {
        for line in snapshot.lines() {
            let (path, digest) = line.rsplit_once('\t').unwrap_or((line, ""));
            paths.entry(path).or_default()[i].push(digest);
        }
    }
    paths.into_iter().filter_map(|(path, [before, now])| (before != now).then_some(path)).collect()
}

/// A checked body's audit digest and printed path, or why it has none: no `CheckAudit` needed, so
/// a background check's worker makes it and its coordinator records it (`record_digest`).
pub(crate) fn digest_body(prog: &Program, tcx: &crate::tcx::Tcx, d: DefId, body: &crate::typeck::Body) -> Result<(String, u128), String> {
    let path = prog.def_path(d);
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| typeck_digest(prog, tcx, body))) {
        Ok(digest) => Ok((path, digest)),
        Err(_) => Err(format!("could not digest {path}")),
    }
}

/// Shared by the app and background checks. Only owned strings and digests reach the file I/O.
pub(crate) struct CheckAudit {
    dir: &'static Path,
    pub(crate) reads: std::sync::Arc<AuditReads>,
    crates: HashMap<u32, CrateAudit>,
    files: HashMap<usize, crate::cache::FileDigest>,
    checked: usize,
    audited: usize,
    failed: usize,
    missing: usize,
    hole_reads: usize,
}

impl CheckAudit {
    pub(crate) fn new(dir: &'static Path) -> Self {
        Self {
            dir, reads: Default::default(), crates: HashMap::new(), files: HashMap::new(),
            checked: 0, audited: 0, failed: 0, missing: 0, hole_reads: 0,
        }
    }

    pub(crate) fn hit(&mut self, k: u32, key: u128) {
        self.crates.entry(k).or_default().hit = Some(key);
    }

    /// A body's digest made elsewhere (`digest_body`, on a background check's worker).
    pub(crate) fn record_digest(&mut self, krate: u32, d: DefId, result: Result<(String, u128), String>) {
        let entry = self.crates.entry(krate).or_default();
        match result {
            Ok((path, digest)) => { entry.bodies.insert(d, (path, digest)); }
            Err(reason) => entry.incomplete.push(reason),
        }
    }

    pub(crate) fn body(&mut self, prog: &Program, tcx: &crate::tcx::Tcx, d: DefId, body: &crate::typeck::Body) {
        self.record_digest(prog.def(d).krate, d, digest_body(prog, tcx, d, body));
    }

    pub(crate) fn incomplete(&mut self, k: u32, reason: String) {
        self.crates.entry(k).or_default().incomplete.push(reason);
    }

    pub(crate) fn collect_reads(&mut self, prog: &Program) {
        let mut reads = std::mem::take(&mut *self.reads.lock().unwrap_or_else(|p| p.into_inner()));
        reads.sort_unstable();
        reads.dedup();
        for (d, r) in reads {
            let Some(krate) = self.crates.get_mut(&prog.def(d).krate).filter(|c| c.hit.is_some()) else { continue };
            let def = prog.def(r);
            let f = def.file as usize;
            let digest = self.files.entry(f).or_insert_with(|| crate::cache::file_digest(&prog.files[f]));
            if crate::cache::owner_body_hash(&prog.files[f], digest, def.item).is_some_and(|b| !b.iface) {
                krate.holes.entry((d, r)).or_insert_with(|| (prog.def_path(d), prog.def_path(r)));
            }
        }
    }

    /// Compare the previous interface-key snapshot before replacing either key. A missing
    /// baseline seeds the next replay. Return whether the check may publish a Clean verdict.
    pub(crate) fn verdict<'a>(
        &mut self, k: u32, name: &str, keys: impl Iterator<Item = u128>, errors: impl Iterator<Item = &'a str>,
    ) -> bool {
        use std::fmt::Write;
        let krate = self.crates.remove(&k).unwrap_or_default();
        self.checked += 1;
        let mut failed = false;
        let mut fail = |what: &str| {
            stderr_line!("relax: AUDIT FAIL: crate {name}: {what}");
            failed = true;
        };
        let mut bodies: Vec<_> = krate.bodies.into_values().collect();
        bodies.sort_unstable();
        let mut text = String::new();
        for (path, digest) in bodies { writeln!(text, "{path}\t{digest:032x}").unwrap(); }
        if let Some(key) = krate.hit {
            self.audited += 1;
            for error in errors { fail(error); }
            self.hole_reads += krate.holes.len();
            for (checked, read) in krate.holes.into_values() { fail(&format!("{checked} read {read}")); }
            match std::fs::read_to_string(self.dir.join(format!("{key:032x}"))) {
                Ok(old) if krate.incomplete.is_empty() && old != text => {
                    for path in differing_body_paths(&old, &text) {
                        fail(&format!("body digest differs: {path}"));
                    }
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.missing += 1;
                    stderr_line!("relax: AUDIT: crate {name}: no digest stored for {key:032x}");
                }
                Err(e) => fail(&format!("cannot read digest {key:032x}: {e}")),
            }
        }
        if krate.incomplete.is_empty() {
            for key in keys {
                let result = std::fs::create_dir_all(self.dir)
                    .and_then(|()| crate::pack::write_atomic(self.dir, &format!("{key:032x}"), text.as_bytes()));
                if let Err(e) = result { fail(&format!("cannot write digest {key:032x}: {e}")); }
            }
        } else {
            for error in krate.incomplete { fail(&error); }
        }
        self.failed += usize::from(failed);
        !failed
    }

    pub(crate) fn summary(&self, suffix: &str) {
        stderr_line!("relax: check audit{suffix}: {} crates checked, {} by an interface key hit audited, {} failed, {} without a stored digest, {} hole reads",
            self.checked, self.audited, self.failed, self.missing, self.hole_reads);
    }
}

pub(crate) struct ItemErrors {
    errors: Vec<String>,
    /// Session diagnostics can be emitted just once, e.g. when the coherence query finds E0119.
    /// A retry of the definition can read the completed query without emitting them again.
    reported: Vec<String>,
}

impl ItemErrors {
    pub(crate) fn messages(mut self) -> Vec<String> {
        self.errors.append(&mut self.reported);
        self.errors
    }
}

fn with_item_diagnostics(prog: &Program, tcx: &Tcx, check: impl FnOnce() -> Vec<String>) -> ItemErrors {
    let cp = tcx.dcx.checkpoint();
    let errors = check();
    let relax_types::infer::diagnostics::Taken { errors: reported, warnings, drained } = tcx.dcx.take_since(cp);
    let mut reported: Vec<String> = reported.into_iter().map(|error| {
        let cause = error.cause;
        if cause.body_id == crate::program::NO_DEF { error.message }
        else { prog.record_error(prog.def(cause.body_id).file, cause.span, "typeck", error.message) }
    }).collect();
    if let (true, true, Some(d)) = (errors.is_empty(), reported.is_empty(), drained) {
        // (an error of no definition has no file: its message alone, as the errors above keep it)
        let file = if d.cause.body_id == crate::program::NO_DEF { None } else { Some(prog.def(d.cause.body_id).file) };
        reported.push(match file {
            Some(file) => prog.record_error(file, d.cause.span, "typeck", relax_types::typeck::previous_errors_summary(prog, file, &d, relax_types::infer::diagnostics::Untaken::Delivered)),
            None => format!("type checking failed due to previous errors: {} (already shown by the session)", d.message),
        });
    }
    for w in warnings { stderr_line!("warning: {}", w.message); }
    ItemErrors { errors, reported }
}

pub(crate) fn def_item_errors(prog: &Program, tcx: &Tcx, d: DefId) -> ItemErrors {
    with_item_diagnostics(prog, tcx, || {
        let mut errors = tcx.check_def_signature(prog, d);
        if prog.def(d).kind == DefKind::Impl {
            errors.extend(relax_types::unsafety::check_impl(prog, tcx, d));
            // The overlap check is a query: its E0119 went to whichever thread asked it first (a
            // build, the background coherence check). Asked again uncached, this check's own
            // diagnostics hold it, so an incoherent impl never gets a clean item verdict.
            if !tcx.impl_trait_coherent(prog, d) {
                if let Some(td) = tcx.impl_trait(prog, d) {
                    relax_types::next_solver::specialization_graph::specialization_graph(tcx, prog, prog.def(d).krate, td);
                }
            }
        }
        errors
    })
}

pub(crate) fn def_wf_errors(prog: &Program, tcx: &Tcx, d: DefId) -> ItemErrors {
    with_item_diagnostics(prog, tcx, || relax_types::wfcheck::obligations::check_def(prog, tcx, d))
}

/// The paths of the files of `crates`.
fn crate_paths<'p>(prog: &'p Program, crates: &[u32]) -> std::collections::HashSet<&'p str> {
    prog.file_paths.iter().zip(&prog.file_crate).filter(|(_, k)| crates.contains(k)).map(|(p, _)| p.as_str()).collect()
}

/// The loader's name resolution errors in files belonging to the selected crates.
pub(crate) fn crate_resolve_errors(prog: &Program, crates: &[u32]) -> Vec<String> {
    if prog.errors.is_empty() { return Vec::new(); }
    let paths = crate_paths(prog, crates);
    prog.errors.iter().filter(|e| paths.contains(error_position(e).0.as_str())).cloned().collect()
}

/// The loader's name resolution errors in no file of `crates` (a check's crates: it prints
/// their errors, crate_resolve_errors, with its own).
pub(crate) fn other_resolve_errors<'p>(prog: &'p Program, crates: &[u32]) -> Vec<&'p String> {
    let paths = crate_paths(prog, crates);
    prog.errors.iter().filter(|e| !paths.contains(error_position(e).0.as_str())).collect()
}

/// The item-level errors of `crates` for a failed build. Check well-formedness once all the
/// signatures are clean, then include resolution errors and drop follow-ons as the app check does.
pub(crate) fn item_errors(prog: &Program, tcx: &Tcx, crates: &[u32]) -> Vec<String> {
    let defs = prog.defs.iter().enumerate().filter(|(_, def)| crates.contains(&def.krate))
        .map(|(i, _)| DefId(i as u32));
    let mut errors: Vec<_> = defs.clone().flat_map(|d| def_item_errors(prog, tcx, d).messages()).collect();
    if errors.is_empty() {
        errors.extend(defs.flat_map(|d| def_wf_errors(prog, tcx, d).messages()));
    }
    errors.extend(crate_resolve_errors(prog, crates));
    errors.sort_by_cached_key(|e| error_position(e));
    errors.dedup();
    if errors.iter().any(|e| !is_follow_on(e)) { errors.retain(|e| !is_follow_on(e)); }
    errors
}

/// The files of each crate the boot's file selection skipped (paths, sorted), as the boot left
/// them -- with a crate's fingerprint, which covers the files the boot loaded, every file of it
/// (cache.rs crate_check_key). Taken before main, before the post-boot loader starts (run.rs).
pub(crate) static BOOT_SKIPPED: std::sync::OnceLock<Vec<Vec<String>>> = std::sync::OnceLock::new();

/// A restored collected image can hold, past its boot files, files the original boot skipped
/// (loaded before it was recorded); a cold boot has them all in `skipped_files`. Both kinds count,
/// as in `items::late_texts`, so a warm run's keys are the cold run's.
pub(crate) fn boot_skipped(prog: &crate::program::Program) -> Vec<Vec<String>> {
    let mut out = vec![Vec::new(); prog.crates.len()];
    let added = prog.edit_added_files();
    for f in prog.boot_files.min(prog.files.len())..prog.files.len() {
        let f32 = f as u32;
        if prog.is_edit_version(f32) || prog.front_macro_fragments.contains(&f) || added.iter().any(|x| x.0 == f32) {
            continue;
        }
        let (Some(&c), Some(path)) = (prog.file_crate.get(f), prog.file_paths.get(f)) else { continue };
        if let Some(v) = out.get_mut(c as usize) {
            v.push(path.clone());
        }
    }
    for (m, f) in &prog.skipped_files {
        if let Some(v) = prog.mods.get(*m as usize).and_then(|md| out.get_mut(md.krate as usize)) {
            v.push(f.0.clone());
        }
    }
    for v in &mut out {
        v.sort_unstable();
        v.dedup();
    }
    out
}

pub(crate) fn boot_skipped_paths(c: u32) -> &'static [String] {
    BOOT_SKIPPED.get().and_then(|v| v.get(c as usize)).map_or(&[], Vec::as_slice)
}

/// The text of crate `c`'s files the boot skipped (BOOT_SKIPPED: path and content; 0: none).
/// The selection read them already: they are in the OS's file cache.
pub(crate) fn skipped_text_hash(c: u32) -> u128 {
    skipped_text_hash_of(boot_skipped_paths(c))
}

/// `skipped_text_hash` of the paths of one crate's `boot_skipped` entry.
fn skipped_text_hash_of(paths: &[String]) -> u128 {
    if paths.is_empty() { return 0; }
    let mut h = crate::sip::Sip128::new();
    for p in paths {
        h.str(&crate::dirs::anchored(p));
        // (an unreadable file: its absence is the input, its load reports it)
        h.u128(crate::vfs::read(p).map_or(0, |src| crate::crate_image::file_hash(p, &src)));
    }
    h.finish128()
}

/// The interface keys' own text of each crate of `crates` (cache.rs dep_check_key, app_check_key): the
/// crate as rustc is invoked on it and the text of the files the boot loaded (as its fingerprint
/// hashes them, without its dependencies'; skipped_text_hash has the others).
fn own_text_hashes(prog: &crate::program::Program, crates: &[u32]) -> Vec<u128> {
    if crates.is_empty() { return Vec::new(); }
    let mut per: Vec<Option<crate::sip::Sip128>> = vec![None; prog.crates.len()];
    for &c in crates {
        let ci = &prog.crates[c as usize];
        let mut h = crate::crate_image::fingerprint_head(prog.syms.str(ci.name), ci.root_path(), ci.edition, ci.proc_macro, &ci.cfg.set);
        h.str("own-text");
        h.u128(ci.context.fingerprint());
        per[c as usize] = Some(h);
    }
    let mut inputs = Vec::new();
    let mut hashes = Vec::new();
    for f in 0..prog.boot_files.min(prog.files.len()) {
        if prog.front_macro_fragments.contains(&f) { continue; }
        let Some(&c) = prog.file_crate.get(f) else { continue };
        let c = c as usize;
        if per.get(c).and_then(Option::as_ref).is_none() { continue; }
        let pf = &prog.files[f];
        let path = prog.file_paths.get(f).map_or("", |p| p.as_str());
        inputs.push((path, &pf.src[..(pf.src_len as usize).min(pf.src.len())]));
        hashes.push((c, 0u128));
    }
    if !inputs.is_empty() {
        let threads = crate::unit_cache::frontend_workers();
        let chunk = inputs.len().div_ceil(threads);
        crate::pool::scope(|s| {
            for (out, inputs) in hashes.chunks_mut(chunk).zip(inputs.chunks(chunk)) {
                s.spawn(move || {
                    for ((_, hash), &(path, src)) in out.iter_mut().zip(inputs) {
                        *hash = crate::crate_image::file_hash(path, src);
                    }
                });
            }
        });
    }
    for (c, hash) in hashes {
        per[c].as_mut().unwrap().u128(hash);
    }
    per.into_iter().map(|h| h.map_or(0, |h| h.finish128())).collect()
}

/// The crates crate `c` depends on, directly or not (itself not).
pub(crate) fn dependency_closure(prog: &crate::program::Program, c: u32) -> Vec<u32> {
    let mut seen = vec![false; prog.crates.len()];
    let mut stack = vec![c];
    let mut out = Vec::new();
    while let Some(k) = stack.pop() {
        for &(_, d) in &prog.crates[k as usize].deps {
            if d != c && !std::mem::replace(&mut seen[d as usize], true) {
                out.push(d);
                stack.push(d);
            }
        }
    }
    out.sort_unstable();
    out
}

/// What the body and item interface keys hash beside the interfaces: own text for the body
/// lookups (by crate index), each selected crate's dependency closure, each closure crate's check extra
/// (by crate index; 0 for a crate no closure holds) and the text of the skipped files of every
/// crate named (the crates and their closures).
pub(crate) struct IfaceInputs {
    pub own: Vec<u128>,
    pub closures: Vec<Vec<u32>>,
    pub extras: Vec<u128>,
    pub skipped: std::collections::HashMap<u32, u128>,
}

impl IfaceInputs {
    /// The dependency terms of the key for the crate at position `i` in the selection.
    pub(crate) fn deps(&self, i: usize) -> impl Iterator<Item = (u32, u128, u128)> + '_ {
        self.closures[i].iter().map(move |d| (*d, self.skipped[d], self.extras[*d as usize]))
    }
}

pub(crate) fn iface_inputs(prog: &crate::program::Program, crates: &[u32]) -> IfaceInputs {
    iface_inputs_with_skipped(prog, crates, crates, &[])
}

/// Share closure inputs across both lookups, hashing whole crate text only for body misses.
/// The background check also supplies the skipped text hashes it read for its fingerprint keys.
pub(crate) fn iface_inputs_with_skipped(prog: &crate::program::Program, crates: &[u32], body_crates: &[u32], skipped_text: &[u128]) -> IfaceInputs {
    let own = own_text_hashes(prog, body_crates);
    let closures: Vec<Vec<u32>> = crates.iter().map(|&k| dependency_closure(prog, k)).collect();
    let mut want = vec![false; prog.crates.len()];
    for &d in closures.iter().flatten() { want[d as usize] = true; }
    let extras = crate::cache::crate_check_extras(prog, &want);
    let mut skipped = std::collections::HashMap::new();
    for &k in crates.iter().chain(closures.iter().flatten()) {
        skipped.entry(k).or_insert_with(|| skipped_text.get(k as usize).copied().unwrap_or_else(|| skipped_text_hash(k)));
    }
    IfaceInputs { own, closures, extras, skipped }
}

/// The two keys for a crate whose item check is pending. Only a Clean verdict skips the work.
#[derive(Default)]
pub(crate) struct ItemKeys {
    pub(crate) fp: Option<u128>,
    iface: Option<u128>,
    files_at_lookup: usize,
}

impl ItemKeys {
    pub(crate) fn missed(cache: &mut crate::cache::Cache, k: u32, skipped: u128) -> Option<Self> {
        let fp = cache.crate_check_key(k, skipped, crate::cache::ITEMS_KEY_MODE);
        let clean = matches!(fp.and_then(|key| cache.borrowck_stored(key)), Some(crate::borrowck::lazy::StoredVerdict::Clean));
        (!clean).then_some(Self { fp, ..Self::default() })
    }

    pub(crate) fn iface_hit(&mut self, cache: &mut crate::cache::Cache, u: &Unit, k: u32, inputs: &IfaceInputs, i: usize) -> bool {
        let empty = crate::fxhash::HashMap::default();
        self.iface_hit_with(cache, u, k, inputs, i, &empty)
    }

    pub(crate) fn iface_hit_with(
        &mut self,
        cache: &mut crate::cache::Cache,
        u: &Unit,
        k: u32,
        inputs: &IfaceInputs,
        i: usize,
        precomputed: &crate::fxhash::HashMap<usize, std::sync::Arc<crate::cache::FileDigest>>,
    ) -> bool {
        self.files_at_lookup = u.prog.files.len();
        self.iface = cache.own_items_with(u, k, precomputed).and_then(|own| cache.items_check_key(k, own, inputs.skipped[&k], inputs.deps(i)));
        if self.iface.is_none() { self.fp = None; }
        matches!(self.iface.and_then(|key| cache.borrowck_stored(key)), Some(crate::borrowck::lazy::StoredVerdict::Clean))
    }

    pub(crate) fn keys(self, prog: &Program, k: u32) -> impl Iterator<Item = u128> {
        // Loading a skipped module can discover a child file absent from the boot's skipped
        // list. The check saw its definitions, but neither key covered its text at lookup.
        let skipped = boot_skipped_paths(k);
        let covered = self.iface.is_some() && prog.file_crate.get(self.files_at_lookup..).is_some_and(|added| {
            added.iter().enumerate().all(|(i, &c)| c != k || prog.file_paths.get(self.files_at_lookup + i)
                .is_some_and(|path| skipped.binary_search(path).is_ok()))
        });
        self.fp.into_iter().chain(self.iface).filter(move |_| covered)
    }
}

/// Check bodies before main on RELAX_JOBS threads, keeping their types for later builds.
/// A run also checks the app's items. The target std check uses only the body pass.
pub fn run_check_crates(up: *mut Unit, crates: &[u32], check_items: bool) -> Vec<String> {
    match prepare_check(up, crates, check_items) {
        Some(p) => check_prepared(up, p, None, CheckMode::Typeck).strings(),
        None => Vec::new(),
    }
}

/// The declarations a check settled, for the desktop write after it.
pub(crate) struct Settled {
    /// The collection they belong to.
    pub epoch: u64,
    /// The stored crates that were left out.
    pub base: Option<crate::codedb::StdBase>,
}

/// The installer needs every declaration as well as the app's checks.
/// Once no module can be loaded by a retry, both can run against the same
/// collection. Return its epoch so a different front must settle again.
/// A query reports its errors once, to the thread that asked first: the
/// declarations of `crates` are settled only when their check has asked all of its own.
pub(crate) fn check_desktop(u: &mut Unit, crates: &[u32]) -> (Vec<String>, Option<Settled>) {
    // A precompile retires its entire collection even on a source retry.
    // CodeDB records the program's inputs independently of query invalidation.
    u.tcx.queries.disable_incremental();
    let up = u as *mut Unit;
    let Some(p) = prepare_check(up, crates, true) else { return (Vec::new(), None) };
    let check = || check_prepared(up, p, None, CheckMode::Typeck).strings();
    if !u.prog.skipped_files.is_empty() { return (check(), None); }
    let front = u.front.clone();
    let (errors, settled) = crate::pool::scope(|scope| {
        let settling = scope.spawn(|| {
            let read = jit::front_read("desktop declarations");
            let (prog, tcx) = read.of(&front);
            let epoch = tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
            let base = crate::codedb::settle_dependency_declarations(prog, tcx, Some(crate::codedb::StdBase::shared()), crates);
            relax_base::test_point!("dependencies-settled");
            Settled { epoch, base }
        });
        relax_base::test_point!("desktop-check");
        (check(), settling.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
    });
    // The caller ends on them, and needs no declaration.
    if !errors.is_empty() { return (errors, None); }
    let read = jit::front_read("app declarations");
    let (prog, tcx) = read.of(&front);
    crate::codedb::settle_crates(prog, tcx, settled.base.as_ref(), crates);
    (errors, Some(settled))
}

/// The uncached body and item checks, with their verdict keys. The boot thread loads the skipped
/// files of every crate selected for either check before collecting its owners.
pub struct AppCheck {
    t0: u64,
    todo: Vec<u32>,
    keys: Vec<(u32, u128)>,
    owners: Vec<crate::program::DefId>,
    audited: Vec<(u32, u128)>,
    items: HashMap<u32, ItemKeys>,
    /// The crates of the run's item check (empty without one): the crate-level checks' scope
    scope: Vec<u32>,
}

const APP_CHECK_PARTS: usize = 8;

impl AppCheck {
    /// Consecutive groups of crates, weighted by their uncached bodies and item definitions.
    fn into_parts(self, crates: &[u32], front: &jit::FrontShared) -> Vec<(usize, AppCheck)> {
        let (work, owner_crates) = {
            let read = jit::front_read("app check parts");
            let prog = read.of(front).0;
            let mut work = vec![0usize; prog.crates.len()];
            for &k in crates { work[k as usize] = 1; }
            if !self.items.is_empty() {
                for def in &prog.defs {
                    if self.items.contains_key(&def.krate) { work[def.krate as usize] += 1; }
                }
            }
            let owner_crates: Vec<_> = self.owners.iter().map(|&d| prog.def(d).krate).collect();
            for &k in &owner_crates { work[k as usize] += 1; }
            (work, owner_crates)
        };
        let target = work.iter().sum::<usize>().div_ceil(APP_CHECK_PARTS);
        let mut parts = Vec::new();
        let mut part_of = vec![0; work.len()];
        let mut weight = 0;
        for &k in crates {
            if parts.is_empty() || weight >= target {
                parts.push((0, AppCheck {
                    t0: self.t0, todo: Vec::new(), keys: Vec::new(), owners: Vec::new(),
                    audited: Vec::new(), items: HashMap::new(), scope: self.scope.clone(),
                }));
                weight = 0;
            }
            let i = parts.len() - 1;
            parts[i].0 += 1;
            part_of[k as usize] = i;
            weight += work[k as usize];
        }
        for k in self.todo { parts[part_of[k as usize]].1.todo.push(k); }
        for (k, key) in self.keys { parts[part_of[k as usize]].1.keys.push((k, key)); }
        for (d, k) in self.owners.into_iter().zip(owner_crates) { parts[part_of[k as usize]].1.owners.push(d); }
        for (k, item) in self.items { parts[part_of[k as usize]].1.items.insert(k, item); }
        parts
    }
}

/// The app check's lookups and loads (the cache is read here: before main, on the boot thread).
/// Returns None when both selections are clean. Fingerprint hits need no interface inputs
/// or file digests. On a miss both lookups share the dependency closure and skipped text.
///
/// `RELAX_CHECK_AUDIT=<folder>` rechecks Clean body interface-key hits in the app and background
/// checks. Each must still check clean, request no type check of a dependency body omitted
/// from its interface, and match the stored per-body digest of resolved types, paths and
/// methods. Snapshots live under both verdict keys in the folder. A missing snapshot seeds
/// the next comparison.
pub fn prepare_check(up: *mut Unit, crates: &[u32], check_items: bool) -> Option<AppCheck> {
    use crate::borrowck::lazy::StoredVerdict;
    use std::sync::atomic::Ordering::Relaxed;
    let u = unsafe { &*up };
    let t0 = jit::wall_ns();
    RUN_CHECK[7].store(0, Relaxed);
    let mut keys = Vec::new();
    let mut todo = Vec::new();
    let mut items = HashMap::new();
    let mut audited = Vec::new();
    let (mut iface_hits, mut iface_ns) = (0, 0);
    // Without a verdict store every crate and item needs the full check.
    // Only an explicit audit still needs the interface keys for its report.
    if let Some(c) = u.cache.as_ref().filter(|c| c.uses_check_keys() || audit_dir().is_some()) {
        let cache = unsafe { &mut *c.get() };
        let mut misses = Vec::new();
        for &k in crates {
            let skipped = skipped_text_hash(k);
            let fp_key = cache.crate_check_key(k, skipped, 0);
            let body_missed = !matches!(fp_key.and_then(|key| cache.borrowck_stored(key)), Some(StoredVerdict::Clean));
            if check_items {
                if let Some(keys) = ItemKeys::missed(cache, k, skipped) { items.insert(k, keys); }
            }
            if body_missed || items.contains_key(&k) {
                misses.push((k, fp_key, skipped, body_missed));
            }
        }
        if !misses.is_empty() {
            let t = jit::wall_ns();
            let missed_crates: Vec<u32> = misses.iter().map(|m| m.0).collect();
            let body_crates: Vec<_> = misses.iter().filter(|m| m.3).map(|m| m.0).collect();
            let inputs = iface_inputs_with_skipped(&u.prog, &missed_crates, &body_crates, &[]);
            for (i, (k, fp_key, skipped, body_missed)) in misses.into_iter().enumerate() {
                // A skipped file changed between the two reads. Check the crate without caching it.
                if inputs.skipped[&k] != skipped {
                    if body_missed { todo.push(k); }
                    if let Some(keys) = items.get_mut(&k) { *keys = ItemKeys::default(); }
                    continue;
                }
                if let Some(keys) = items.get_mut(&k) {
                    if keys.iface_hit(cache, u, k, &inputs, i) {
                        if let Some(fp) = keys.fp { cache.record_borrowck(fp, StoredVerdict::Clean); }
                        items.remove(&k);
                    }
                }
                if !body_missed { continue; }
                let iface_key = cache.app_check_key(k, inputs.own[k as usize], skipped, inputs.deps(i));
                if let Some(key) = iface_key.filter(|&key| matches!(cache.borrowck_stored(key), Some(StoredVerdict::Clean))) {
                    iface_hits += 1;
                    if audit_dir().is_none() {
                        if let Some(key) = fp_key { cache.record_borrowck(key, StoredVerdict::Clean); }
                        continue;
                    }
                    audited.push((k, key));
                }
                todo.push(k);
                keys.extend(fp_key.map(|key| (k, key)));
                keys.extend(iface_key.map(|key| (k, key)));
            }
            iface_ns = jit::wall_ns() - t;
        }
    } else {
        todo.extend_from_slice(crates);
        if check_items { items.extend(crates.iter().map(|&k| (k, ItemKeys::default()))); }
    }
    let mut load = todo.clone();
    load.extend(items.keys().filter(|k| !todo.contains(k)).copied());
    RUN_CHECK[0].store(load.len() as u64, Relaxed);
    RUN_CHECK[5].store(iface_hits, Relaxed);
    RUN_CHECK[6].store(iface_ns, Relaxed);
    let t1 = jit::wall_ns();
    RUN_CHECK[3].store(t1 - t0, Relaxed);
    if load.is_empty() {
        RUN_CHECK[2].store(t1 - t0, Relaxed);
        if let Some(dir) = audit_dir() { CheckAudit::new(dir).summary(""); }
        return None;
    }
    unsafe { jit::load_skipped_of(up, &load) };
    RUN_CHECK[4].store(jit::wall_ns() - t1, Relaxed);
    let u = unsafe { &*up };
    let owners = if todo.is_empty() { Vec::new() } else { body_owners(&u.prog, &todo) };
    RUN_CHECK[1].store(owners.len() as u64, Relaxed);
    Some(AppCheck { t0, todo, keys, owners, audited, items, scope: if check_items { crates.to_vec() } else { Vec::new() } })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckMode { Typeck, Errors }

struct PreparedErrors {
    errors: Vec<(u32, String)>,
    cpu_ns: u64,
    cut: Option<(usize, usize)>,
}
impl PreparedErrors {
    fn strings(self) -> Vec<String> { self.errors.into_iter().map(|(_, e)| e).collect() }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckKind { Body, Impl, Items, Wf }

impl CheckKind {
    fn is_item(self) -> bool { matches!(self, Self::Items | Self::Wf) }
}

/// A definition's check on a scoped thread or, beside a running program, the JIT's queue.
struct BodyCheck {
    upn: usize,
    front: std::sync::Arc<jit::FrontShared>,
    strict: bool,
    beside: bool,
    cpu: std::sync::atomic::AtomicU64,
    audit_reads: Option<std::sync::Arc<AuditReads>>,
    /// (definition, its crate, message), in the order the workers found them
    item_diagnostics: relax_session::sync::Mutex<Vec<(DefId, u32, String)>>,
}
impl BodyCheck {
    fn stopped(&self) -> bool {
        crate::run_threads::run_ending() || (!self.strict && APP_CHECK_CUT.load(std::sync::atomic::Ordering::Acquire))
    }

    /// The session diagnostics the last pass found in its items, in definition order.
    fn take_item_diagnostics(&self) -> Vec<(u32, String)> {
        let mut told = std::mem::take(&mut *self.item_diagnostics.lock().unwrap_or_else(|e| e.into_inner()));
        told.sort_by_key(|x| x.0.0);
        told.into_iter().map(|(_, k, e)| (k, e)).collect()
    }

    fn check(&self, d: crate::program::DefId, kind: CheckKind) -> Option<Vec<String>> {
        struct Cpu<'a>(&'a std::sync::atomic::AtomicU64, u64);
        impl Drop for Cpu<'_> {
            fn drop(&mut self) { self.0.fetch_add(relax_session::clock::cpu_ns() - self.1, std::sync::atomic::Ordering::Relaxed); }
        }
        let ice = |prog: &crate::program::Program, d: crate::program::DefId| -> Option<Vec<String>> {
            let def = prog.def(d);
            let pos = prog.files[def.file as usize].ast.item(def.item).lo;
            Some(vec![prog.record_error(def.file, pos, "typeck", format!("internal compiler error while checking {} -- Relax bug, report it{}", prog.def_path(d), jit::take_ice_location()))])
        };
        let retry = |p: &(dyn std::any::Any + Send)| crate::preempt::is_preempted(p) || p.is::<crate::preempt::NeedsLoad>() || p.is::<crate::preempt::OwnerBusy>();
        let (strict, beside) = (self.strict, self.beside);
        // (the app check beside main: its own counter, for the line at the first frame)
        let _cpu = if strict { Some(Cpu(&self.cpu, relax_session::clock::cpu_ns())) } else if beside { Some(Cpu(&APP_CHECK_CPU, relax_session::clock::cpu_ns())) } else { None };
        let _quiet = strict.then(crate::lint::Suppress::new);
        let uu = unsafe { &*(self.upn as *const Unit) };
        let mut tries = 0;
        loop {
            if self.stopped() { return None; }
            let r = beside.then(|| jit::front_read("app check"));
            let (prog, tcx) = r.as_ref().map_or((&uu.prog, &uu.tcx), |r| r.of(&self.front));
            if !strict && tries >= 100 {
                if kind.is_item() {
                    let path = prog.def_path(d);
                    drop(r);
                    crate::typeck_bg::report_checker_panic(&path, "checker retries exhausted");
                    return None;
                }
                return if kind == CheckKind::Impl { None } else { ice(prog, d) };
            }
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _p = beside.then(crate::preempt::Preemptible::on);
                match kind {
                    CheckKind::Impl => return crate::unsafety::impl_errors(prog, tcx, d),
                    CheckKind::Items | CheckKind::Wf => {
                        crate::preempt::point();
                        let result = if kind == CheckKind::Items { def_item_errors(prog, tcx, d) } else { def_wf_errors(prog, tcx, d) };
                        if !result.reported.is_empty() {
                            self.item_diagnostics.lock().unwrap_or_else(|e| e.into_inner())
                                .extend(result.reported.into_iter().map(|e| (d, prog.def(d).krate, e)));
                        }
                        return Some(result.errors);
                    }
                    CheckKind::Body => {}
                }
                let _reads = self.audit_reads.as_deref().map(|reads| ReadBarrier::begin(prog, d, reads));
                if !strict { return Some(tcx.typeck(prog, d).errors.to_vec()); }
                let owner = crate::borrowck::body::CheckedBody::item(prog, d).expect("prepared body owner");
                let (errors, events) = body_errors(prog, tcx, &prog.session.options, &owner, true, false, None);
                let mut errors: Vec<String> = errors.into_iter().map(|(_, e)| e).collect();
                errors.extend(events.iter().map(|ev| ev.error.render()));
                Some(errors)
            })) {
                Ok(e) => return e,
                Err(p) if strict && p.is::<crate::preempt::NeedsLoad>() => {
                    if prog.skipped_files.is_empty() { return ice(prog, d); }
                    drop(r);
                    unsafe { jit::load_all_skipped(self.upn as *mut Unit) };
                }
                Err(p) if retry(&*p) => {
                    tries += usize::from(!beside || p.is::<crate::preempt::NeedsLoad>());
                    drop(r);
                    // a constant it asked for needs a skipped module, which the owner does not
                    // load for a request made under a front read (jit::load_deferred): loaded
                    // now that the read has ended
                    if beside && p.is::<crate::preempt::NeedsLoad>() { unsafe { jit::load_wanted(self.upn as *mut Unit) }; }
                    if beside {
                        // (a queued check's CPU permit goes back while the writer runs)
                        let _wait = crate::pool::suspend();
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    } else {
                        std::thread::yield_now();
                    }
                }
                Err(p) if kind.is_item() => {
                    if let Some(fatal) = p.downcast_ref::<relax_types::infer::diagnostics::FatalError>() {
                        return Some(vec![fatal.0.clone()]);
                    }
                    let path = prog.def_path(d);
                    drop(r);
                    crate::typeck_bg::report_checker_panic(&path, &jit::payload_text(&*p));
                    return None;
                }
                Err(_) => return if kind == CheckKind::Impl && !strict { None } else { ice(prog, d) },
            }
        }
    }
}

/// Checks the prepared bodies and, for the app, its definitions. Beside a running program each
/// job holds a front read, yields to writers and retries. Test dependencies use the body error pipeline.
fn check_prepared(up: *mut Unit, p: AppCheck, beside: Option<&crate::options::RuntimeOptions>, mode: CheckMode) -> PreparedErrors {
    use std::sync::atomic::Ordering::Relaxed;
    let t0 = p.t0;
    let strict = mode == CheckMode::Errors;
    let mut audit = audit_dir().map(CheckAudit::new);
    let ctx = std::sync::Arc::new(BodyCheck {
        upn: up as usize, front: unsafe { (*up).front.clone() }, strict, beside: beside.is_some(), cpu: std::sync::atomic::AtomicU64::new(0),
        audit_reads: audit.as_ref().map(|a| a.reads.clone()),
        item_diagnostics: relax_session::sync::Mutex::new(Vec::new()),
    });
    let mut crates = p.todo.clone();
    crates.extend(p.items.keys().copied());
    crates.sort_unstable();
    crates.dedup();
    let all = crates.len();
    let parts = if beside.is_some() && !strict && audit.is_none() && all > 1 && !ctx.stopped() {
        p.into_parts(&crates, &ctx.front)
    } else { vec![(all, p)] };
    // Precompute body holders once so each completed part can incrementally release checked bodies
    // under a normal front read without waiting for a global write lock or end-of-check settle.
    // The pinned installer's workers will lower the checked bodies next.
    // Its wave checkpoint retires them along with other query values.
    let desktop = beside.is_none() && unsafe { (*up).cache_target_only };
    let holders = (audit.is_none() && !desktop).then(|| {
        let r = beside.map(|_| jit::front_read("app check body holders"));
        let prog = r.as_ref().map_or(unsafe { &(*up).prog }, |r| r.of(&ctx.front).0);
        Tcx::body_holders(prog)
    });
    let growth = jit::compile_settle_growth(crate::stack::physical_memory() as u64);
    let mut settled_rss = crate::memstat::resident();
    let mut done = 0;
    let mut result = PreparedErrors { errors: Vec::new(), cpu_ns: 0, cut: None };
    for (count, p) in parts {
        let part = if ctx.stopped() { None } else { check_part(p, &ctx, beside, &mut audit, holders.as_ref()) };
        let Some((errors, cpu_ns)) = part else {
            if !strict && APP_CHECK_CUT.load(std::sync::atomic::Ordering::Acquire) {
                result.cut = Some((done, all));
                break;
            }
            // A restart discards the errors of this run. Completed parts have already stored their keys.
            return PreparedErrors { errors: Vec::new(), cpu_ns: 0, cut: None };
        };
        result.errors.extend(errors);
        result.cpu_ns += cpu_ns;
        done += count;
        // Mid-`app check` peak guard: between parts (when no check slice is running), retire the
        // solver cache and transient query entries whenever RSS grew past `compile_settle_growth`.
        if let Some(rt) = beside.filter(|r| r.settle_drop && !strict && !ctx.stopped()) {
            let rss = crate::memstat::resident();
            if rss > 0 && (settled_rss == 0 || rss < settled_rss) {
                settled_rss = rss;
            } else if rss.saturating_sub(settled_rss) > growth {
                if crate::run::retire_app_check(up, rt.mem_trim).is_some() {
                    settled_rss = crate::memstat::resident();
                }
            }
        }
        #[cfg(test)]
        if !strict && done >= CUT_AFTER.load(Relaxed) { APP_CHECK_CUT.store(true, std::sync::atomic::Ordering::Release); }
    }
    if !strict { RUN_CHECK[2].store(jit::wall_ns() - t0, Relaxed); }
    result.errors.sort_by_cached_key(|(_, e)| error_position(e));
    result.errors.dedup();
    if result.errors.iter().any(|(_, e)| !is_follow_on(e)) { result.errors.retain(|(_, e)| !is_follow_on(e)); }
    result
}

/// A stopped part leaves its verdict keys for the next run to check.
fn check_part(p: AppCheck, ctx: &std::sync::Arc<BodyCheck>, beside: Option<&crate::options::RuntimeOptions>, audit: &mut Option<CheckAudit>, holders: Option<&crate::fxhash::HashSet<DefId>>) -> Option<(Vec<(u32, String)>, u64)> {
    let AppCheck { todo, mut keys, owners, audited, mut items, scope, .. } = p;
    let up = ctx.upn as *mut Unit;
    let front = ctx.front.clone();
    let strict = ctx.strict;
    let check_all = |defs: Vec<DefId>, kind: CheckKind| -> Vec<Option<Vec<String>>> {
        if defs.is_empty() { return Vec::new(); }
        if beside.is_some() { queued_map(ctx, defs, kind) }
        else if unsafe { (*up).cache_target_only } {
            // Adjacent definitions often need the same declarations and impls.
            crate::lint::par_each_chunked(&defs, 128, |&d| ctx.check(d, kind))
        } else { par_map(&defs, jobs(), |&d| ctx.check(d, kind)) }
    };
    let skipped_left = || {
        let r = beside.map(|_| jit::front_read("app check skipped"));
        !r.as_ref().map_or(unsafe { &(*up).prog }, |r| r.of(&front).0).skipped_files.is_empty()
    };
    // the crates of the run's item check that are checked here (by their items or their bodies)
    let checked: Vec<bool> = if scope.is_empty() { Vec::new() } else {
        let r = beside.map(|_| jit::front_read("app check crates"));
        let prog = r.as_ref().map_or(unsafe { &(*up).prog }, |r| r.of(&front).0);
        let mut checked = vec![false; prog.crates.len()];
        for &k in items.keys().chain(&todo).filter(|k| scope.contains(k)) { checked[k as usize] = true; }
        checked
    };
    let mut item_errors = Vec::new();
    let mut st = StepTimes::new("app check");
    if !strict && !items.is_empty() {
        let mut defs: Vec<(u32, DefId)> = {
            let r = beside.map(|_| jit::front_read("app check item defs"));
            let prog = r.as_ref().map_or(unsafe { &(*up).prog }, |r| r.of(&front).0);
            prog.defs.iter().enumerate().filter(|(_, def)| items.contains_key(&def.krate))
                .map(|(d, def)| (def.krate, DefId(d as u32))).collect()
        };
        RUN_CHECK[7].fetch_add(defs.len() as u64, std::sync::atomic::Ordering::Relaxed);
        for kind in [CheckKind::Items, CheckKind::Wf] {
            let mut parts = check_all(defs.iter().map(|&(_, d)| d).collect(), kind);
            if ctx.stopped() { return None; }
            let again: Vec<_> = parts.iter().enumerate().filter(|(_, p)| p.as_ref().is_some_and(|e| !e.is_empty())).map(|(i, _)| i).collect();
            if !again.is_empty() && skipped_left() {
                unsafe { jit::load_all_skipped(up) };
                let retried = check_all(again.iter().map(|&i| defs[i].1).collect(), kind);
                for (i, part) in again.into_iter().zip(retried) { parts[i] = part; }
            }
            for (&(k, _), part) in defs.iter().zip(parts) {
                match part {
                    Some(e) if e.is_empty() => {}
                    Some(e) => { items.remove(&k); item_errors.extend(e.into_iter().map(|e| (k, e))); }
                    None => { items.remove(&k); keys.retain(|(c, _)| *c != k); }
                }
            }
            for (k, e) in ctx.take_item_diagnostics() {
                items.remove(&k);
                item_errors.push((k, e));
            }
            if kind == CheckKind::Items { defs.retain(|(k, _)| items.contains_key(k)); }
            st.mark(if kind == CheckKind::Items { "signatures" } else { "well-formedness" });
        }
        if ctx.stopped() { return None; }
    }
    // Impl soundness once per crate, in parallel before its bodies. Dependencies are checked
    // regardless of the app-only scope used by the ordinary run's checker.
    let (epoch, admitted, impls) = {
        let r = beside.map(|_| jit::front_read("app check impls"));
        let u = unsafe { &*up };
        let (prog, tcx) = r.as_ref().map_or((&u.prog, &u.tcx), |r| r.of(&front));
        let epoch = tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
        let admitted: Vec<u32> = todo.iter().copied().filter(|&k| strict || crate::borrowck::event::admit(prog, k)).collect();
        let impls = if (!strict && crate::lint::enabled()) || admitted.is_empty() { Vec::new() } else { crate::unsafety::crate_impls(prog, tcx, &admitted) };
        (epoch, admitted, impls)
    };
    let mut failed = Vec::new();
    if !impls.is_empty() {
        let parts = check_all(impls.iter().map(|&(_, d)| d).collect(), CheckKind::Impl);
        for &k in &admitted {
            let mine: Vec<&Option<Vec<String>>> = impls.iter().zip(&parts).filter(|((c, _), _)| *c == k).map(|(_, p)| p).collect();
            if mine.iter().all(|p| p.is_some()) {
                crate::unsafety::store_crate_impl_errors(k, epoch, mine.into_iter().flat_map(|p| p.iter().flatten().cloned()).collect());
            }
        }
        if strict {
            failed.extend(impls.iter().zip(parts).filter_map(|(&(_, d), e)| e.filter(|e| !e.is_empty()).map(|e| (d, e))));
        }
    }
    st.mark("impls");
    let mut bodies: Vec<_> = owners.iter().zip(check_all(owners.clone(), CheckKind::Body))
        .filter_map(|(&d, e)| e.filter(|e| !e.is_empty()).map(|e| (d, e))).collect();
    if ctx.stopped() { return None; }
    if (!bodies.is_empty() || !failed.is_empty()) && skipped_left() {
        unsafe { jit::load_all_skipped(up) };
        let again: Vec<_> = bodies.iter().map(|f| f.0).collect();
        bodies = again.iter().zip(check_all(again.clone(), CheckKind::Body))
            .filter_map(|(&d, e)| e.filter(|e| !e.is_empty()).map(|e| (d, e))).collect();
        let again: Vec<_> = failed.iter().map(|f| f.0).collect();
        failed = again.iter().zip(check_all(again.clone(), CheckKind::Impl))
            .filter_map(|(&d, e)| e.filter(|e| !e.is_empty()).map(|e| (d, e))).collect();
    }
    failed.extend(bodies);
    st.mark("bodies");
    if ctx.stopped() { return None; }
    // The crate-level checks (crate_level_errors, a check's own): no def's check makes them, and
    // what they find, rustc refuses. The crates whose items or bodies are checked here: an edit
    // to a body can bring what they look for (an attribute, a nested item). After the bodies: a
    // run parses a file's skipped bodies on their first need, and the gated syntax in them is
    // known once they are parsed.
    if !strict && !checked.is_empty() {
        let mut st = StepTimes::new("app check crate level");
        let root = crate::layout::root_crate();
        let refused = {
            let r = beside.map(|_| jit::front_read("app check crate level"));
            let u = unsafe { &*up };
            let (prog, tcx) = r.as_ref().map_or((&u.prog, &u.tcx), |r| r.of(&front));
            let mut all = vec![false; prog.crates.len()];
            for &k in &scope { all[k as usize] = true; }
            let binaries: Vec<u32> = scope.iter().copied().filter(|&k| prog.crates[k as usize].is_bin).collect();
            let entry = prog.crates.get(root as usize).is_some_and(|c| c.is_bin && !c.harness && all[root as usize]);
            // the imports rustc never binds (a check's are before its signatures: check_crate_impl)
            let strict = prog.strict_import_errors(&checked).into_iter().map(|(_, e)| e);
            st.mark("strict_import_errors");
            strict.chain(crate_level_errors(prog, tcx, WholeCrates { own: &checked, all: &all, binaries: &binaries, entry: entry.then_some(root),
                ranges: &CrateDefRanges::default(), attr_masks: None }, beside.is_none(), &mut st).0.into_iter().map(|(_, e)| e)).collect::<Vec<String>>()
        };
        if !refused.is_empty() {
            // the crates' errors together: none of the crates checked here gets a clean verdict
            items.retain(|&k, _| !checked[k as usize]);
            keys.retain(|&(k, _)| !checked[k as usize]);
            item_errors.extend(refused.into_iter().map(|e| (root, e)));
        }
        if ctx.stopped() { return None; }
    }
    let mut errors: Vec<(u32, String)> = {
        let r = beside.map(|_| jit::front_read("app check verdicts"));
        let prog = r.as_ref().map_or(unsafe { &(*up).prog }, |r| r.of(&front).0);
        failed.into_iter().flat_map(|(d, e)| { let k = prog.def(d).krate; e.into_iter().map(move |e| (k, e)) }).collect()
    };
    if let Some(audit) = audit.as_mut() {
        for (k, key) in audited { audit.hit(k, key); }
        let names: Vec<String> = {
            let r = beside.map(|_| jit::front_read("app check audit"));
            let u = unsafe { &*up };
            let (prog, tcx) = r.as_ref().map_or((&u.prog, &u.tcx), |r| r.of(&front));
            for d in owners {
                let body = tcx.typeck_peek(prog, d).or_else(|| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _reads = ReadBarrier::begin(prog, d, &audit.reads);
                        tcx.typeck(prog, d)
                    })).ok()
                });
                match body {
                    Some(body) => audit.body(prog, tcx, d, &body),
                    None => audit.incomplete(prog.def(d).krate, format!("could not check {} for its digest", prog.def_path(d))),
                }
            }
            audit.collect_reads(prog);
            todo.iter().map(|&k| prog.syms.str(prog.crates[k as usize].name).to_owned()).collect()
        };
        for (&k, name) in todo.iter().zip(names) {
            let crate_keys = keys.iter().filter(|(c, _)| *c == k).map(|&(_, key)| key);
            let crate_errors = errors.iter().filter(|(c, _)| *c == k).map(|(_, e)| e.as_str());
            if !audit.verdict(k, &name, crate_keys, crate_errors) { keys.retain(|(c, _)| *c != k); }
        }
        audit.summary("");
    }
    keys.retain(|(k, _)| !errors.iter().any(|(c, _)| c == k));
    errors.extend(item_errors);
    if !items.is_empty() && crate::reload::program_edits() == 0 {
        let r = beside.map(|_| jit::front_read("app item verdicts"));
        let prog = r.as_ref().map_or(unsafe { &(*up).prog }, |r| r.of(&front).0);
        keys.extend(items.into_iter().flat_map(|(k, item)| item.keys(prog, k).map(move |key| (k, key))));
    }
    let clean = keys.into_iter().map(|(_, key)| key);
    if beside.is_some() {
        for key in clean { crate::borrowck::lazy::push_verdict_key(key, crate::borrowck::lazy::StoredVerdict::Clean); }
    } else if let Some(c) = unsafe { (*up).cache.as_ref() } {
        let c = unsafe { &mut *c.get() };
        for key in clean { c.record_borrowck(key, crate::borrowck::lazy::StoredVerdict::Clean); }
    }
    // Incrementally release checked bodies of this part's finished crates under a normal front
    // read (strong_count > 1, erroneous bodies, and bodies with deferred misses are retained).
    if let Some(holders) = holders.filter(|_| !todo.is_empty()) {
        let r = beside.map(|_| jit::front_read("app check release"));
        let u = unsafe { &*up };
        let (prog, tcx) = r.as_ref().map_or((&u.prog, &u.tcx), |r| r.of(&front));
        for &k in &todo {
            tcx.release_checked_bodies(prog, k, holders);
        }
    }
    Some((errors, ctx.cpu.swap(0, std::sync::atomic::Ordering::Relaxed)))
}

/// A batch of a check beside the running program (the app's own crates, a test's dependencies) on
/// the JIT's queue (jit_queue `Job::Check`): no threads of its own. Its jobs run last in Visible
/// during a UI app's boot check, otherwise last in Background. They yield to higher-priority
/// waiters between items. Once a test or the run's exit waits, they go
/// first in the waiter's class (`waited`). Each job takes the next item until its slice is used, then queues itself again: its
/// worker goes back to the queue's order every few milliseconds. (On threads of its own a test's
/// dependency check took every core beside a large app's cold start, first frame 27.5 s; on two of them
/// the start drew at 14.8 s, but the check ended 66 s after the tests.)
pub(crate) struct CheckBatch {
    ctx: std::sync::Arc<BodyCheck>,
    items: Vec<crate::program::DefId>,
    kind: CheckKind,
    next: std::sync::atomic::AtomicUsize,
    /// items whose result is not in `out` yet
    left: std::sync::atomic::AtomicUsize,
    /// its jobs queued or running
    jobs: std::sync::atomic::AtomicUsize,
    out: relax_session::sync::Mutex<Vec<(usize, Option<Vec<String>>)>>,
    done: (relax_session::sync::Mutex<()>, relax_session::sync::Condvar),
}

/// The boot check started for a program expected to present a frame.
static CHECK_EARLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Something waits for the check beside the program (`waited`).
static CHECK_WAITED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// CPU time (ns) of the app check's jobs for its verdict line.
static APP_CHECK_CPU: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The check jobs beside the program: running now, most at once while something waited, slices
/// the OS raised to the waiter's class, raises refused, and the slices' total queue time (ns)
/// while something waited (a slice queued before the wait began counts from the wait's start).
static CHECK_SLICES: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];
/// A job's slice: past it, the job gives its worker back to the queue after the item it is on.
const CHECK_SLICE: std::time::Duration = std::time::Duration::from_millis(20);

pub(crate) fn check_early() -> bool {
    CHECK_EARLY.load(std::sync::atomic::Ordering::Acquire) && !jit::past_startup_headless()
}

/// Something waits for the check beside the program: its jobs run first in the Interactive class.
pub(crate) fn check_waited() -> bool {
    CHECK_WAITED.load(std::sync::atomic::Ordering::Acquire)
}

/// When something began to wait for the check (wall ns; 0: nothing has).
static CHECK_WAITED_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A slice queued at `since` (wall ns) starts now: count only the time during the wait.
pub(crate) fn slice_queued(since: u64) {
    let waited_at = CHECK_WAITED_AT.load(std::sync::atomic::Ordering::Acquire);
    if waited_at == 0 { return; }
    let ns = crate::clock::wall_ns().saturating_sub(since.max(waited_at));
    CHECK_SLICES[4].fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
}

/// How many jobs a check batch runs at once: the budget's limit, and every core while something
/// waits for the check (its jobs are Interactive then, whose room is the cores).
fn check_width() -> usize {
    let width = if check_waited() { makepad_cpu_budget::cores() } else { makepad_cpu_budget::limit() };
    width.max(1) as usize
}

/// A test or the run's exit waits for the check beside the program.
fn waited() {
    if !CHECK_WAITED.swap(true, std::sync::atomic::Ordering::AcqRel) {
        CHECK_WAITED_AT.store(crate::clock::wall_ns(), std::sync::atomic::Ordering::Release);
        jit::promote_checks();
    }
}

/// An empty boot batch for the isolated queue test, with the same promotion as a verdict wait.
#[cfg(test)]
pub(crate) fn with_early_batch_for_test(front: std::sync::Arc<jit::FrontShared>, test: impl FnOnce(std::sync::Arc<CheckBatch>, fn())) {
    use std::sync::{Arc, atomic::Ordering::Relaxed};
    let batch = Arc::new(CheckBatch {
        ctx: Arc::new(BodyCheck {
            upn: 0, front, strict: false, beside: true, cpu: Default::default(),
            audit_reads: None, item_diagnostics: Default::default(),
        }),
        items: Vec::new(), kind: CheckKind::Body, next: Default::default(), left: Default::default(),
        jobs: Default::default(), out: Default::default(), done: Default::default(),
    });
    let old_early = CHECK_EARLY.swap(true, Relaxed);
    let old_waited = CHECK_WAITED.swap(false, Relaxed);
    let old_at = CHECK_WAITED_AT.load(Relaxed);
    test(batch, waited);
    CHECK_WAITED_AT.store(old_at, Relaxed);
    CHECK_WAITED.store(old_waited, Relaxed);
    CHECK_EARLY.store(old_early, Relaxed);
}

/// `items` checked by jobs of the JIT's queue, results in order.
fn queued_map(ctx: &std::sync::Arc<BodyCheck>, items: Vec<crate::program::DefId>, kind: CheckKind) -> Vec<Option<Vec<String>>> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let n = items.len();
    if n == 0 { return Vec::new(); }
    // as many jobs as the budget admits at most: its classes decide how many of them run
    let jobs = n.min(check_width());
    let batch = std::sync::Arc::new(CheckBatch {
        ctx: ctx.clone(), items, kind, next: AtomicUsize::new(0), left: AtomicUsize::new(n), jobs: AtomicUsize::new(jobs),
        out: relax_session::sync::Mutex::new(Vec::with_capacity(n)), done: (relax_session::sync::Mutex::new(()), relax_session::sync::Condvar::new()),
    });
    jit::queue_check(&batch, jobs);
    if !ctx.strict { coordinator().active(false); }
    {
        // A domain loader holds a compile job. A pause can hold back the workers
        // it waits for, so the loader must leave the active job count while idle.
        let _idle = jit::JobIdle::enter();
        let mut g = batch.done.0.lock().unwrap_or_else(|e| e.into_inner());
        while batch.left.load(Ordering::Acquire) != 0 { g = batch.done.1.wait(g).unwrap_or_else(|e| e.into_inner()); }
    }
    if !ctx.strict { coordinator().active(true); }
    let mut out = std::mem::take(&mut *batch.out.lock().unwrap_or_else(|e| e.into_inner()));
    out.sort_unstable_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, r)| r).collect()
}

/// One job of a check batch (on a worker of the JIT's queue): items until its slice is used, then
/// the job gives its place to as many as the batch's width allows now (`check_width`) while items
/// are left.
pub(crate) fn run_check_slice(batch: std::sync::Arc<CheckBatch>) {
    use std::sync::atomic::Ordering;
    let _span = crate::inspect::timeline::span(match batch.kind {
        CheckKind::Items => "check items",
        CheckKind::Wf => "check wf",
        CheckKind::Impl => "check impl",
        CheckKind::Body => "check body",
    });
    let start = std::time::Instant::now();
    struct Running;
    impl Drop for Running {
        fn drop(&mut self) { CHECK_SLICES[0].fetch_sub(1, Ordering::Relaxed); }
    }
    let now = CHECK_SLICES[0].fetch_add(1, Ordering::Relaxed) + 1;
    let _running = Running;
    // something waits for the check (a test or the run's exit): the queue admits its jobs
    // in the Interactive class (promote_checks), and the worker runs it at that class at the OS
    // too. A Linux thread without CAP_SYS_NICE that ran Background work cannot be raised: counted.
    if check_waited() {
        CHECK_SLICES[1].fetch_max(now, Ordering::Relaxed);
        let raised = makepad_cpu_budget::set_thread_class(makepad_cpu_budget::INTERACTIVE);
        CHECK_SLICES[if raised { 2 } else { 3 }].fetch_add(1, Ordering::Relaxed);
    }
    loop {
        let i = batch.next.fetch_add(1, Ordering::Relaxed);
        let Some(&d) = batch.items.get(i) else {
            batch.jobs.fetch_sub(1, Ordering::AcqRel);
            return;
        };
        // (a check's own panics are its ICE verdict; this is one outside them, its bookkeeping)
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| batch.ctx.check(d, batch.kind)))
            .unwrap_or_else(|p| {
                if crate::borrowck::fast_path::FAST_PATH_VERIFY_FAILS.load(Ordering::Relaxed) != 0 {
                    Some(vec![format!("borrowck verification failed: {}", jit::payload_text(&*p))])
                } else if batch.kind.is_item() {
                    crate::typeck_bg::report_checker_panic(&format!("definition {}", d.0), &jit::payload_text(&*p));
                    None
                } else { Some(vec!["internal compiler error in the check beside the program -- Relax bug, report it".to_string()]) }
            });
        batch.out.lock().unwrap_or_else(|e| e.into_inner()).push((i, r));
        if batch.left.fetch_sub(1, Ordering::AcqRel) == 1 {
            batch.jobs.fetch_sub(1, Ordering::AcqRel);
            let _g = batch.done.0.lock().unwrap_or_else(|e| e.into_inner());
            batch.done.1.notify_all();
            return;
        }
        if start.elapsed() >= CHECK_SLICE {
            // this job leaves, and the batch's jobs are made up to its width now: every core once
            // something waits for the check (a wait that began after the batch did), at least one
            // while items are unclaimed
            let unclaimed = batch.items.len().saturating_sub(batch.next.load(Ordering::Relaxed));
            let wanted = unclaimed.min(check_width());
            let mut add = 0;
            let _ = batch.jobs.try_update(Ordering::AcqRel, Ordering::Acquire, |jobs| {
                let others = jobs - 1;
                add = wanted.saturating_sub(others);
                Some(others + add)
            });
            if add > 0 { jit::queue_check(&batch, add); }
            return;
        }
        crate::pool::checkpoint();
    }
}

struct TestDepsResult {
    errors: Vec<(u32, String)>,
    names: Vec<(u32, String)>,
    selected: usize,
    stored: usize,
    owners: usize,
    cpu_ns: u64,
    wall_ns: u64,
}
struct TestDeps {
    worker: relax_session::sync::Mutex<Option<std::thread::JoinHandle<TestDepsResult>>>,
    errors: std::sync::OnceLock<Vec<String>>,
}
static TEST_DEPS: std::sync::OnceLock<TestDeps> = std::sync::OnceLock::new();

/// Load diagnostics followed by type, borrow and unsafety errors of this package's
/// workspace crates. Runs on the caller's worker beside the program.
pub fn check_crates_beside(package: &crate::domain::LoadedPackage) -> Vec<String> {
    let _job = jit::compile_job();
    let up = crate::run::running_unit();
    if up.is_null() || up != package.unit {
        return vec!["the loaded package no longer belongs to the running program".into()];
    }
    let _z = crate::zone_alloc::compiler_thread();
    // SAFETY: the package's crate indices belong to this live unit.
    let errors = unsafe { check_domain_crates(up, &package.crates) };
    crate::zone_alloc::kept_with(|| package.load_errors.iter().cloned().chain(errors).collect())
}

/// Check the selected bodies for a resident check or before launching a test domain.
///
/// # Safety
/// The caller holds a compile job on the live unit `up` which owns `crates`.
pub(crate) unsafe fn check_domain_crates(up: *mut Unit, crates: &[u32]) -> Vec<String> {
    // SAFETY: the session belongs to the caller's live unit.
    let session = unsafe { jit::unit_session(up) };
    let result = check_selected_beside(up, |_| crates.to_vec(), Vec::new(), &session.runtime);
    crate::zone_alloc::kept_with(|| result.errors.into_iter().map(|(_, e)| e).collect())
}

/// Shared strict pass. The CLI alone owns the test dependency worker and its reporter.
fn check_selected_beside(up: *mut Unit, select: impl FnOnce(&Program) -> Vec<u32>, mut names: Vec<(u32, String)>, runtime: &crate::options::RuntimeOptions) -> TestDepsResult {
    let (t0, cpu0) = (jit::wall_ns(), relax_session::clock::cpu_ns());
    let front = unsafe { (*up).front.clone() };
    let (crates, inputs) = {
        let r = jit::front_read("beside check crates");
        let prog = r.of(&front).0;
        let crates = select(prog);
        let inputs = iface_inputs(prog, &crates);
        (crates, inputs)
    };
    names.retain(|(k, _)| crates.contains(k));
    names.sort_unstable_by_key(|(k, _)| *k);
    names.dedup_by_key(|(k, _)| *k);
    let (todo, keys) = crate::owner::call(crate::owner::Class::Publish, || {
        let u = unsafe { &*up };
        let mut todo = Vec::new();
        let mut keys = Vec::new();
        for (i, &k) in crates.iter().enumerate() {
            let key = u.cache.as_ref().and_then(|c| {
                let cache = unsafe { &mut *c.get() };
                // own_text_hashes covers only boot files. Outside the CLI's boot snapshot,
                // fp_now covers this revision's later files and its dependencies' too.
                let skipped = match BOOT_SKIPPED.get().and_then(|v| v.get(k as usize)) {
                    Some(_) => inputs.skipped[&k],
                    None => cache.fp_now(k as usize)?,
                };
                cache.dep_check_key(k, inputs.own[k as usize], skipped, inputs.deps(i))
            });
            let stored = key.is_some_and(|key| u.cache.as_ref().is_some_and(|c| matches!(unsafe { &*c.get() }.borrowck_stored(key), Some(crate::borrowck::lazy::StoredVerdict::Clean))));
            if !stored {
                todo.push(k);
                keys.extend(key.map(|key| (k, key)));
            }
        }
        (todo, keys)
    });
    let stored = crates.len() - todo.len();
    let (count, checked) = if todo.is_empty() {
        (0, PreparedErrors { errors: Vec::new(), cpu_ns: 0, cut: None })
    } else {
        unsafe { jit::load_skipped_of(up, &todo) };
        let owners = { let r = jit::front_read("beside check owners"); body_owners(r.of(&front).0, &todo) };
        (owners.len(), check_prepared(up, AppCheck { t0, todo, keys, owners, audited: Vec::new(), items: HashMap::new(), scope: Vec::new() }, Some(runtime), CheckMode::Errors))
    };
    TestDepsResult {
        errors: crate::zone_alloc::kept_clone(&checked.errors), names,
        selected: crates.len(), stored, owners: count,
        cpu_ns: checked.cpu_ns + relax_session::clock::cpu_ns() - cpu0, wall_ns: jit::wall_ns() - t0,
    }
}

/// Selection, verdict lookup and loading all run beside the boot, on the check's thread; the
/// tests wait for its verdict (run.rs: a dependency rustc rejects runs no test, as cargo builds it).
pub fn start_test_deps(up: *mut Unit, select: impl FnOnce(&crate::program::Program) -> Vec<u32> + Send + 'static, names: Vec<(u32, String)>, runtime: &crate::options::RuntimeOptions) {
    crate::borrowck::lazy::disable_gandalf();
    let upn = up as usize;
    let runtime = crate::zone_alloc::kept_clone(runtime);
    let _k = crate::zone_alloc::kept();
    let worker = crate::run_threads::spawn_sized("test-deps-check", 256 << 20, move || {
        let _z = crate::zone_alloc::compiler_thread();
        makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        check_selected_beside(upn as *mut Unit, select, names, &runtime)
    }).expect("test dependency check thread");
    assert!(TEST_DEPS.set(TestDeps { worker: relax_session::sync::Mutex::new(Some(worker)), errors: std::sync::OnceLock::new() }).is_ok(), "test dependency check already started");
}

/// Every test exit joins the same check and reports its errors once, before the cache write.
pub fn finish_test_deps(code: i32) -> i32 {
    if test_dep_errors().is_empty() && crate::borrowck::fast_path::FAST_PATH_VERIFY_FAILS.load(std::sync::atomic::Ordering::Relaxed) == 0 { code } else { 101 }
}

pub(crate) fn test_dep_errors() -> &'static [String] {
    // An exit inside a unit call cannot wait for work that needs that owner.
    if crate::run::exit_caller_holds_owner() { return &[]; }
    let Some(check) = TEST_DEPS.get() else { return &[] };
    check.errors.get_or_init(|| {
        let t0 = jit::wall_ns();
        waited();
        let worker = check.worker.lock().unwrap_or_else(|e| e.into_inner()).take().expect("test dependency check worker");
        let result = worker.join();
        let waited = jit::wall_ns() - t0;
        let report = |e: &str| {
            if crate::run_state::observed() {
                let diagnostic = if e.lines().any(|line| line.trim().starts_with("--> ")) {
                    let (file, line, col, _) = error_position(e);
                    crate::diag::Diagnostic::new("borrowck", file, line, col, e.lines().next().unwrap_or(e))
                } else { crate::diag::from_legacy(e, "typeck") };
                crate::run_state::diagnostic(crate::run::app_domain(), diagnostic);
            }
            crate::run::report("error", e);
            eprintln!("{}", e);
        };
        let Ok(r) = result else {
            let error = "internal compiler error while checking test dependencies -- Relax bug, report it";
            report(error);
            return vec![error.into()];
        };
        for (_, e) in &r.errors { report(e); }
        for (k, name) in &r.names {
            let n = r.errors.iter().filter(|(c, _)| c == k).count();
            if n != 0 {
                eprintln!("error: could not compile `{}` (lib) due to {} previous error{} (`{tool} test` checks every path dependency as cargo builds it)", name, n, if n == 1 { "" } else { "s" }, tool = crate::tool_name());
            }
        }
        if crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
            eprintln!("relax: test dependency check: {} crates selected, {} stored clean, {} body owners, {} errors, cpu {:.0} ms, wall {:.0} ms, end waited {:.0} ms",
                r.selected, r.stored, r.owners, r.errors.len(), r.cpu_ns as f64 / 1e6, r.wall_ns as f64 / 1e6, waited as f64 / 1e6);
        }
        r.errors.into_iter().map(|(_, e)| e).collect()
    })
}

/// At process exit, cut the app check and take its verdict so far. As for test
/// dependencies, an exit inside an owner request must go on with its own code: the check
/// can need that owner to finish.
pub(crate) fn finish_app_check(code: i32) -> i32 {
    if crate::run::exit_caller_holds_owner() {
        if app_check_running() {
            eprintln!("relax: exiting with code {code} while the app check runs: the exiting thread holds the owner");
        }
        return code;
    }
    if wait_app_check() { 101 } else { code }
}

/// The app check beside the program (start_app_check): 0 none, 1 running, 2 done clean, 3 found
/// errors, 4 cut at quit with no errors found.
static BESIDE: (relax_session::sync::Mutex<u8>, relax_session::sync::Condvar) = (relax_session::sync::Mutex::new(0), relax_session::sync::Condvar::new());
static APP_CHECK_THREAD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static APP_CHECK_CUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// `*BESIDE.0 == 1`, set and cleared under that lock: `app_check_running` without the lock (the
/// background check's workers ask it before every definition).
static APP_CHECK_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
static CUT_AFTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(usize::MAX);
#[derive(Clone, Copy)]
struct Coordinator { tid: u64, final_cpu: Option<u64>, busy: u64, since: Option<u64> }
const NEW_COORDINATOR: Coordinator = Coordinator { tid: 0, final_cpu: Some(0), busy: 0, since: None };
static COORDINATOR: relax_session::sync::Mutex<Coordinator> = relax_session::sync::Mutex::new(NEW_COORDINATOR);
fn coordinator() -> relax_session::sync::MutexGuard<'static, Coordinator> { COORDINATOR.lock().unwrap_or_else(|e| e.into_inner()) }
impl Coordinator {
    fn wall(&self) -> u64 { self.busy + self.since.map_or(0, |t| jit::wall_ns() - t) }
    fn active(&mut self, on: bool) { self.busy = self.wall(); self.since = on.then(jit::wall_ns); }
    fn cpu(&self) -> Option<u64> {
        if self.tid == 0 { return self.final_cpu; }
        #[cfg(unix)]
        if self.tid == crate::inspect::threads::self_os_id() { return Some(relax_session::clock::cpu_ns()); }
        let mut ns = None;
        crate::inspect::threads::each_thread(|id, _, cpu| if id == self.tid { ns = cpu() });
        ns
    }
}
fn app_check_done(verdict: u8) {
    let clock = *coordinator();
    let cpu = clock.cpu();
    { let mut c = coordinator(); c.active(false); c.final_cpu = cpu; c.tid = 0; }
    {
        let mut state = BESIDE.0.lock().unwrap_or_else(|e| e.into_inner());
        *state = verdict;
        APP_CHECK_RUNNING.store(false, std::sync::atomic::Ordering::Release);
    }
    BESIDE.1.notify_all();
}

fn app_check_cut(done: usize, all: usize, refused: bool) {
    eprintln!("relax: the app check was cut at quit after {done} of {all} crates; it resumes next run");
    app_check_done(if refused { 3 } else { 4 });
}

/// makepad run of an app that presents frames: its app check runs beside main instead of before
/// it. Every body is still checked before it first runs (a lazy compile checks its body; a body
/// with errors is a compile error, which ends the run). The app presents as soon as it can.
/// The check reports its errors as a build does (`stop`). A live session's hosted run ends in place, as a
/// restart's end does, and its host waits with no run for the next save or relaunch
/// (run_end::check_failed); any other run exits 101 (the program's exit: os::proc::exit).
pub fn start_app_check(up: *mut Unit, p: AppCheck, runtime: crate::options::RuntimeOptions, stop: Box<dyn Fn(&[String]) + Send>) {
    {
        let mut state = BESIDE.0.lock().unwrap_or_else(|e| e.into_inner());
        *state = 1;
        APP_CHECK_RUNNING.store(true, std::sync::atomic::Ordering::Release);
    }
    let upn = up as usize;
    crate::run_threads::spawn_sized("run-app-check", 256 << 20, move || {
        use std::sync::atomic::Ordering::Relaxed;
        struct CheckThread;
        impl Drop for CheckThread {
            fn drop(&mut self) { APP_CHECK_THREAD.store(0, Relaxed); }
        }
        let _thread = CheckThread;
        {
            let _state = BESIDE.0.lock().unwrap_or_else(|e| e.into_inner());
            let mut c = coordinator();
            c.tid = crate::inspect::threads::self_os_id();
            c.active(true);
            APP_CHECK_THREAD.store(crate::waits::me(), Relaxed);
            // An exit already waiting can now name the check thread.
            BESIDE.1.notify_all();
        }
        let _z = crate::zone_alloc::compiler_thread();
        makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        let checked = {
            let _span = crate::inspect::timeline::span("app check");
            struct EarlyCheck;
            impl Drop for EarlyCheck {
                fn drop(&mut self) { CHECK_EARLY.store(false, std::sync::atomic::Ordering::Release); }
            }
            let _early = EarlyCheck;
            CHECK_EARLY.store(!jit::past_startup_headless(), std::sync::atomic::Ordering::Release);
            check_prepared(upn as *mut Unit, p, Some(&runtime), CheckMode::Typeck)
        };
        let cut = checked.cut;
        let errors = checked.strings();
        if let Some((done, all)) = cut {
            if !errors.is_empty() { stop(&errors); }
            app_check_cut(done, all, !errors.is_empty());
            return;
        }
        let n = |i: usize| RUN_CHECK[i].load(Relaxed);
        let ms = |ns: u64| ns as f64 / 1e6;
        let present = jit::FIRST_PRESENT_NS.load(std::sync::atomic::Ordering::Acquire);
        let when = if present == 0 {
            "before the first present".to_string()
        } else {
            format!("{:.0} ms after the first present", ms(jit::wall_ns().saturating_sub(present)))
        };
        let verdict = if errors.is_empty() { "clean".to_string() } else { format!("{} errors", errors.len()) };
        eprintln!("relax: app check: {} crates, {} bodies, {} item defs in {:.0} ms ({:.0} ms cpu); verdict: {verdict}, {when}",
            n(0), n(1), n(7), ms(n(2)), ms(APP_CHECK_CPU.load(Relaxed)));
        if !errors.is_empty() {
            stop(&errors);
            // a live session: the process never ends for a compile error. The run's end is the
            // restart's (the program's threads, the run's, the unit, the statics), from its own
            // thread, never from under the program's threads here.
            if crate::run::live_session() && crate::run::hosted_run() {
                // the app crates' folders: the held host watches them for the fix's save, which can
                // be in any of them, not only in the package's own folder
                let dirs = crate::run::app_dirs();
                if crate::run_end::check_failed(&errors, &dirs).is_ok() {
                    app_check_done(3);
                    return;
                }
            }
            // as the program's own exit ends (os::proc::exit): without the C library's exit
            // handlers, which a native library registered (a GPU driver's teardown, from the
            // window's load) and which run while the program's threads go on in that library
            app_check_done(3);
            crate::os::proc::exit(101);
        }
        // Immediately retire transient type-side solver/query state from the completed app check
        // and arm an early post-present settle so cold boot memory drops promptly.
        if runtime.settle_drop {
            crate::run::retire_app_check(upn as *mut Unit, runtime.mem_trim);
            crate::run::note_app_check_done();
        }
        app_check_done(2);
    }).expect("app check thread");
}

/// The app check beside main is running (start_app_check).
pub(crate) fn app_check_running() -> bool {
    APP_CHECK_RUNNING.load(std::sync::atomic::Ordering::Acquire)
}

/// Cut a running check at quit. True if it reported errors in its completed parts.
fn wait_app_check() -> bool {
    use std::sync::atomic::Ordering::{Relaxed, Release};
    let state = *BESIDE.0.lock().unwrap_or_else(|e| e.into_inner());
    if state != 1 { return state == 3; }
    APP_CHECK_CUT.store(true, Release);

    let (t0, cpu0) = (std::time::Instant::now(), APP_CHECK_CPU.load(Relaxed));
    let clock = *coordinator();
    let (coord_wall, coord_cpu) = (clock.wall(), clock.cpu());
    waited();
    let _ui = crate::preempt::UiWaits::new();
    let _held = jit::MainHeld::new();
    let mut state = BESIDE.0.lock().unwrap_or_else(|e| e.into_inner());
    while *state == 1 {
        let holder = APP_CHECK_THREAD.load(Relaxed);
        let _wait = crate::waits::begin(crate::waits::Kind::Check, 0, holder, "the run's end");
        state = BESIDE.1.wait_while(state, |s| *s == 1 && APP_CHECK_THREAD.load(Relaxed) == holder)
            .unwrap_or_else(|e| e.into_inner());
    }
    CHECK_WAITED_AT.store(0, Release);
    CHECK_WAITED.store(false, Release);
    let failed = *state == 3;
    drop(state);
    // what the exit waited and what the check got meanwhile: on a loaded Linux box a waited
    // check's slices on a worker that ran Background work cannot be raised to the waiter's class
    // (no CAP_SYS_NICE): counted here
    let ms = |ns: u64| ns as f64 / 1e6;
    let c = *coordinator();
    let cpu = c.final_cpu.zip(coord_cpu).map_or_else(|| "-".into(), |(end, start)| format!("{:.0}", ms(end.saturating_sub(start))));
    let busy = ms(c.wall().saturating_sub(coord_wall));
    eprintln!("relax: the run's end waited {:.0} ms for the app check; its checks {:.0} ms cpu meanwhile (at most {} jobs at once, \
        CPU limit {}; {} slices raised to the waiter's class at the OS, {} refused; its slices waited {:.0} ms for a worker; run-app-check {cpu} ms cpu, {busy:.0} ms busy wall)",
        t0.elapsed().as_secs_f64() * 1e3, ms(APP_CHECK_CPU.load(Relaxed).saturating_sub(cpu0)), CHECK_SLICES[1].load(Relaxed),
        makepad_cpu_budget::limit(), CHECK_SLICES[2].load(Relaxed), CHECK_SLICES[3].load(Relaxed), ms(CHECK_SLICES[4].load(Relaxed)));
    failed
}

/// The last run_check_crates: crates checked, their body owners, wall ns, of it the stored verdicts'
/// lookup and the skipped files' load, body verdicts found by their dependencies' interfaces,
/// wall ns making and looking up interface keys, and unique defs checked by the item passes.
pub static RUN_CHECK: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// A positive RELAX_JOBS can request a smaller check within the CPU and RAM budget.
fn requested_jobs(limit: usize) -> usize {
    std::env::var("RELAX_JOBS").ok().and_then(|v| v.parse::<usize>().ok()).filter(|n| *n > 0)
        .map_or(limit, |n| n.min(limit))
}

fn jobs() -> usize {
    requested_jobs(crate::unit_cache::frontend_workers())
}

fn check_jobs() -> usize {
    requested_jobs(crate::unit_cache::check_workers())
}

/// Bodies a wave of the body pass checks before its checkpoint (it ends at a crate's last body).
const CHECK_WAVE_BODIES: usize = 3_072;
/// Bodies between two returns of the allocator's free pages mid-wave.
const CHECK_TRIM_EVERY: usize = 8_192;

/// The solver cache a check keeps across waves, approximately: a sixteenth of the RAM, between
/// 256 and 512 MB (`Tcx::check_wave_checkpoint`).
pub(crate) fn check_solver_cap_bytes() -> usize {
    (crate::stack::physical_memory() / 16).clamp(256 << 20, 512 << 20)
}

/// (bodies per wave, solver cap bytes) in place of the check's own (tests).
#[cfg(test)]
static CHECK_WAVE_TEST: relax_session::sync::Mutex<Option<(usize, usize)>> = relax_session::sync::Mutex::new(None);

/// The last whole check's warnings, in the order it reports them (tests).
#[cfg(test)]
static LAST_WARNINGS: relax_session::sync::Mutex<Vec<String>> = relax_session::sync::Mutex::new(Vec::new());

/// The last body pass: its waves, the checkpoints that dropped the solver cache, the solver
/// entries those dropped, and the most solver entries a checkpoint found.
pub static CHECK_WAVES: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// The body pass in waves: `[from, to)` ranges over the `n` bodies in check order, each of
/// `wave` bodies or more, ending where the next body is another crate's (`krate` by position) and
/// past the first `first_evals` (the initializers checked first, of any crate). A crate's bodies
/// lie together, so its last body, which releases its stored checks (`CrateRelease`), is in the
/// wave that began it.
fn check_waves(n: usize, first_evals: usize, wave: usize, krate: impl Fn(usize) -> u32) -> Vec<(usize, usize)> {
    let mut waves = Vec::new();
    let mut from = 0;
    while from < n {
        let mut to = from.saturating_add(wave.max(1)).max(first_evals).min(n);
        while to < n && to > first_evals && krate(to) == krate(to - 1) {
            to += 1;
        }
        waves.push((from, to));
        from = to;
    }
    waves
}

/// How one definition's work in the whole check's item passes ended.
enum DefWork<R> {
    Done(R),
    /// The error to report: a fatal diagnostic, or an internal error saying what the panic said.
    Failed(String),
    /// A constant it evaluates needs a file the check left unloaded (`settled_defs`).
    NeedsLoad,
}

/// One definition's work on a worker of the whole check's item passes. A constant it evaluates may
/// find the compiler's owner held up (owner.rs): that work unwinds with no result and no message
/// and is no failure, so it is asked again, as the body checks do. Only a panic is an internal
/// error, and `ice` gets what it said.
fn def_work<R>(ice: impl Fn(&str) -> String, mut f: impl FnMut() -> R) -> DefWork<R> {
    loop {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut f)) {
            Ok(v) => return DefWork::Done(v),
            Err(p) if p.is::<crate::preempt::NeedsLoad>() => return DefWork::NeedsLoad,
            Err(p) if crate::preempt::is_preempted(&*p) || p.is::<crate::preempt::OwnerBusy>() => std::thread::yield_now(),
            Err(p) => {
                if let Some(fatal) = p.downcast_ref::<relax_types::infer::diagnostics::FatalError>() {
                    return DefWork::Failed(fatal.0.clone());
                }
                let said = p.downcast_ref::<String>().map(String::as_str).or_else(|| p.downcast_ref::<&str>().copied());
                return DefWork::Failed(ice(said.unwrap_or("a panic with no text")));
            }
        }
    }
}

/// A test's stand-in for preempted work: the next body checks of the fn named `.0` unwind with no
/// result, `.1` times.
#[cfg(test)]
static FORCED_BODY_UNWINDS: std::sync::Mutex<(String, u32)> = std::sync::Mutex::new((String::new(), 0));

#[cfg(test)]
pub(crate) fn force_body_unwinds(name: &str, times: u32) {
    *FORCED_BODY_UNWINDS.lock().unwrap() = (name.to_string(), times);
}

/// How many of them are still to come: a test that forced none shows nothing.
#[cfg(test)]
pub(crate) fn forced_body_unwinds_left() -> u32 {
    FORCED_BODY_UNWINDS.lock().unwrap().1
}

#[cfg(test)]
fn forced_body_unwind(prog: &crate::program::Program, d: crate::program::DefId) {
    let mut forced = FORCED_BODY_UNWINDS.lock().unwrap();
    if forced.1 > 0 && prog.def_path(d).ends_with(forced.0.as_str()) {
        forced.1 -= 1;
        drop(forced);
        std::panic::resume_unwind(Box::new(crate::preempt::Preempted));
    }
}

/// The same for evaluations alone (eval_items): the next ones of the item named `.0` unwind with
/// no result, `.1` times; with `.2` they panic instead. Its own count: the item's body check,
/// which runs first, must not take it.
#[cfg(test)]
static FORCED_EVALS: std::sync::Mutex<(String, u32, bool)> = std::sync::Mutex::new((String::new(), 0, false));

#[cfg(test)]
pub(crate) fn force_eval_unwinds(name: &str, times: u32) {
    *FORCED_EVALS.lock().unwrap() = (name.to_string(), times, false);
}

#[cfg(test)]
pub(crate) fn force_eval_panic(name: &str) {
    *FORCED_EVALS.lock().unwrap() = (name.to_string(), 1, true);
}

#[cfg(test)]
pub(crate) fn forced_evals_left() -> u32 {
    FORCED_EVALS.lock().unwrap().1
}

#[cfg(test)]
fn forced_eval(prog: &crate::program::Program, d: crate::program::DefId) {
    let mut forced = FORCED_EVALS.lock().unwrap();
    if forced.1 > 0 && prog.def_path(d).ends_with(forced.0.as_str()) {
        forced.1 -= 1;
        let panics = forced.2;
        drop(forced);
        assert!(!panics, "a forced panic");
        std::panic::resume_unwind(Box::new(crate::preempt::Preempted));
    }
}

/// An item pass's internal error, at the definition and saying what went wrong.
fn def_ice(prog: &crate::program::Program, d: crate::program::DefId, what: &str, said: &str) -> String {
    let def = prog.def(d);
    let pos = prog.files[def.file as usize].ast.item(def.item).lo;
    prog.record_error(def.file, pos, "typeck", format!("internal compiler error while checking {} of {}: {}{} -- Relax bug, report it", what, prog.def_path(d), said, jit::take_ice_location()))
}

/// What a borrowck verdict says beyond its errors: an internal error for every body a failure left
/// unchecked (never taken as checked: rustc's delayed bug), and a note on stderr for every body
/// holding a construct the MIR builder does not express (a known gap, not refused).
/// The verdict of an instance whose body has no normal form in the borrow check's typing mode
/// (typeck::borrowck_body) while it has one revealed: the check could not run, an internal error.
pub(crate) fn unnormalized_verdict(prog: &crate::program::Program, d: crate::program::DefId) -> crate::borrowck::Verdict {
    crate::borrowck::Verdict { errors: Vec::new(), unchecked: vec![format!("{}: its instance has no normal form in the borrow check's typing mode", prog.def_path(d))],
        unsupported: Vec::new(), fv_only: Vec::new(), fv_records: Vec::new(), relaxed_records: Vec::new(), bodies: 0 }
}

pub(crate) fn verdict_gaps(prog: &crate::program::Program, d: crate::program::DefId, v: &crate::borrowck::Verdict) -> Vec<String> {
    let errors = v.unchecked.iter().map(|x| def_ice(prog, d, "the borrows", x)).collect();
    for x in &v.unsupported { stderr_line!("relax check: note: not borrow-checked: {}", x); }
    errors
}

/// `f` on `defs`, on the check's workers, in `defs`' order.
fn def_round<R: Send>(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, defs: &[crate::program::DefId], what: &str, f: &(impl Fn(&crate::program::Program, &crate::tcx::Tcx, crate::program::DefId) -> R + Sync)) -> Vec<DefWork<R>> {
    par_map(defs, jobs(), |&d| def_work(|said| def_ice(prog, d, what, said), || f(prog, tcx, d)))
}

/// A pass's results once no definition waits for a file: nothing else runs here, so the check's
/// skipped files load and the definitions that wanted one are asked again, as the body checks do.
fn settled_defs<R: Send>(u: &mut Unit, defs: &[crate::program::DefId], what: &str, mut work: Vec<DefWork<R>>, f: &(impl Fn(&crate::program::Program, &crate::tcx::Tcx, crate::program::DefId) -> R + Sync)) -> Vec<Result<R, String>> {
    loop {
        let left: Vec<usize> = (0..work.len()).filter(|&i| matches!(work[i], DefWork::NeedsLoad)).collect();
        if left.is_empty() || u.prog.skipped_files.is_empty() { break; }
        unsafe { jit::load_all_skipped(u) };
        let again: Vec<crate::program::DefId> = left.iter().map(|&i| defs[i]).collect();
        for (i, w) in left.into_iter().zip(def_round(&u.prog, &u.tcx, &again, what, f)) { work[i] = w; }
    }
    work.into_iter().zip(defs).map(|(w, &d)| match w {
        DefWork::Done(r) => Ok(r),
        DefWork::Failed(e) => Err(e),
        DefWork::NeedsLoad => Err(def_ice(&u.prog, d, what, "it needs a file to be loaded and none is left")),
    }).collect()
}

/// `settled_defs` for one definition, on the check's own thread: nothing else runs here either.
fn settled_def<R>(up: *mut Unit, d: crate::program::DefId, what: &str, mut f: impl FnMut() -> R) -> Result<R, String> {
    loop {
        let u = unsafe { &*up };
        match def_work(|said| def_ice(&u.prog, d, what, said), &mut f) {
            DefWork::Done(r) => return Ok(r),
            DefWork::Failed(e) => return Err(e),
            DefWork::NeedsLoad if u.prog.skipped_files.is_empty() => return Err(def_ice(&u.prog, d, what, "it needs a file to be loaded and none is left")),
            DefWork::NeedsLoad => unsafe { jit::load_all_skipped(up) },
        }
    }
}

fn par_map<T: Sync, R: Send>(items: &[T], jobs: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let out: relax_session::sync::Mutex<Vec<(usize, R)>> = relax_session::sync::Mutex::new(Vec::with_capacity(items.len()));
    std::thread::scope(|sc| {
        for w in 0..jobs.min(items.len().max(1)) {
            let (next, out, f) = (&next, &out, &f);
            std::thread::Builder::new().name(format!("run-check-{}", w)).stack_size(256 << 20).spawn_scoped(sc, move || { let _z = crate::zone_alloc::compiler_thread();
                let mut local = Vec::new();
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(x) = items.get(i) else { break };
                    local.push((i, f(x)));
                }
                out.lock().unwrap().extend(local);
            }).expect("check worker");
        }
    });
    crate::lint::in_index_order(items.len(), out.into_inner().unwrap()).collect()
}

/// Check the selected crates; `selftest` also compiles every function (see the module doc).
/// Returns the exit code and the errors in other crates, counted by crate.
pub fn check_crate(u: &mut Unit, root: u32, crates: &[u32], errors: Vec<String>, selftest: bool) -> (i32, Vec<(String, usize)>) {
    let (code, _, foreign) = check_crate_impl(u, root, crates, errors, true, selftest, None, None);
    (code, foreign)
}

/// `check_crate` reusing the verdicts of `reuse`'s unchanged crates (check_reuse.rs): their
/// diagnostics replayed, the per-crate passes run on the other crates only; a passing check
/// stores the others' verdicts.
pub(crate) fn check_crate_reusing(u: &mut Unit, root: u32, crates: &[u32], errors: Vec<String>, reuse: &mut crate::check_reuse::Reuse) -> (i32, Vec<(String, usize)>) {
    // This unit lives for one check. The next invocation reuses stored verdicts,
    // so only resident checks need the query graph for a later revision.
    u.tcx.queries.disable_incremental();
    let (code, _, foreign) = check_crate_impl(u, root, crates, errors, true, false, Some(reuse), None);
    (code, foreign)
}

fn audit_effects() -> bool {
    std::env::args_os().any(|a| a == "--audit-effects")
}

fn audit_contracts() -> bool {
    std::env::args_os().any(|a| a == "--audit-contracts")
}

/// `--audit-contracts`: every contract of the checked crates with its proof, its digest and what
/// keeps O3 from using it: text on stderr, or with `--json` one object a contract on stdout.
fn contract_audit(u: &Unit, own: &[bool], facts: &[(DefId, relax_types::body_facts::BodyFacts)]) -> Vec<relax_types::contracts::ContractAudit> {
    let proofs: HashMap<_, _> = facts.iter().filter_map(|(d, f)| Some((*d, f.contracts.as_deref()?))).collect();
    let in_registers = |ty| crate::lower::ret_parts(u, ty).is_some();
    relax_types::contracts::audit_contracts(&u.prog, &u.tcx, own, |d| proofs.get(&d).copied(), in_registers)
}

/// Whether a check may reuse verdicts: nothing it was asked to do needs every body walked (a
/// per-body trace, the relaxed-Rust report or write-back, the field-view export, the borrow
/// checker's whole-program modes).
pub(crate) fn reuse_allowed(options: &crate::options::Options) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    !audit_effects() && !audit_contracts() && !crate::borrowck::fast_path::mode_enabled() && !crate::borrowck::fast_path::stats_enabled()
        && !check_trace() && !borrowck_unchecked() && !crate::relaxed::STRICT_REPORT.load(Relaxed) && !crate::relaxed::FIX.load(Relaxed)
        && std::env::var_os("RELAX_FV_EXPORT").is_none() && std::env::var_os("RELAX_MIR_BORROWCK_ALL").is_none()
        && std::env::var_os("RELAX_MIR_BUILD_ALL").is_none()
        && options.borrowck_all == crate::options::BorrowckAll::Default && !options.borrowck_instances
}

/// `makepad check --remarks <package>` (serve_rpc.rs `check`, `Remarks`): the package checked in
/// this process, every body anew. Diagnostics go to stderr, the remarks to stdout.
/// - With a fn filter, one `schema: 1` object (inspect/remarks.rs `json`): the O3 remarks of each
///   non-generic fn of its own crates whose path contains it, built now (`o3_remarks`), and every
///   effect-contract violation of those crates under the fn that owns it.
/// - Without one, what the check cost and what an edit costs (serve.rs `Session::budget`): text,
///   or as JSON the same object with the violations and that budget under `check`.
/// Exit 0: a clean check; 1: the check found errors (`functions` only when all of them are effect
/// violations); 2: the package did not load.
pub(crate) fn remarks(sess: &std::sync::Arc<crate::Session>, args: &[String], ask: &crate::serve_rpc::Remarks) -> i32 {
    crate::diag::enable();
    let mut a = args.to_vec();
    if !a.iter().any(|x| x == "--json") { a.insert(0, "--json".into()); }
    let t0 = std::time::Instant::now();
    let mut session = match crate::run::load_check_session_for(sess, &a, crate::run::CheckSession::Inspect) {
        Ok(s) => s,
        Err(e) => { eprintln!("relax check --remarks: {e}"); return 2; }
    };
    session.load_ms = t0.elapsed().as_secs_f64() * 1e3;
    session.measure = ask.filter.is_none();
    session.check();
    let diags = session.diagnostics();
    for d in &diags { eprintln!("{}:{}:{}: {}", d.file, d.line, d.col, d.message); }
    let errors: Vec<_> = diags.iter().filter(|d| d.severity == crate::diag::Severity::Error).collect();
    let code = i32::from(!errors.is_empty());
    let checks = session.query_ready() && errors.iter().all(|d| matches!(d.code.as_str(), "E9001" | "E9002"));
    if !session.query_ready() || (ask.filter.is_some() && !checks) {
        eprintln!("relax check --remarks: the package does not check: no remarks");
        return 1;
    }
    let budget = session.measure.then(|| session.budget(ask.top));
    match budget {
        Some(b) if !ask.json => print!("{}", crate::serve_rpc::budget_text(&b)),
        Some(b) if !checks => println!("{{\"schema\":1,\"check\":{b}}}"),
        Some(b) => {
            let doc = fn_remarks(&mut session, None);
            println!("{},\"check\":{b}}}", doc.strip_suffix('}').expect("a JSON object"));
        }
        None => println!("{}", fn_remarks(&mut session, ask.filter.as_deref())),
    }
    code
}

/// The `schema: 1` object of the checked session's effect violations and, with a filter, O3 remarks.
fn fn_remarks(session: &mut crate::serve::Session, filter: Option<&str>) -> String {
    use crate::inspect::remarks::{gather, json, FnRemarks, Kind};
    let own_crates = session.own_crates.clone();
    let up: *mut Unit = &mut *session.unit;
    crate::owner::call(crate::owner::Class::Program, || crate::zone_alloc::kept_with(|| {
        // SAFETY: the session's unit, on its owner; no code of it runs, and each borrow ends
        // before `o3_remarks` takes the unit
        let (effects, ids) = {
            let u = unsafe { &*up };
            let mut own = vec![false; u.prog.crates.len()];
            for &k in &own_crates { own[k as usize] = true; }
            let effects = relax_types::effects::verify_structured(&u.prog, &u.tcx, &own, Default::default());
            let defs = filter.map_or_else(Vec::new, |q| (0..u.prog.defs.len()).map(|i| DefId(i as u32)).filter(|&d| {
                let def = u.prog.def(d);
                own[def.krate as usize] && matches!(def.kind, DefKind::Fn | DefKind::AssocFn) && u.prog.is_live_def(d)
                    && u.tcx.fn_sig(&u.prog, d).is_some_and(|s| s.n_generics == 0)
                    && relax_types::borrowck::body::CheckedBody::item(&u.prog, d).is_some() && u.prog.def_path(d).contains(q)
            }).collect());
            (effects, defs.into_iter().map(|d| (d, u.fn_id(FnKey::Inst(d, Vec::new())))).collect::<Vec<_>>())
        };
        let mut fns: Vec<(DefId, FnRemarks)> = Vec::new();
        for (d, id) in ids {
            // SAFETY: as above
            if let Err(e) = unsafe { o3_remarks(up, id) } {
                eprintln!("relax check --remarks: {}: {e}", unsafe { &*up }.prog.def_path(d));
            }
            let mut r = gather(unsafe { &*up }, id, Kind::All, Some(effects.as_slice()));
            // (the code of this check process, never a run's)
            r.tiers.clear();
            fns.push((d, r));
        }
        let u = unsafe { &*up };
        for v in &effects {
            if fns.iter().all(|(d, _)| *d != v.owner) {
                let r = FnRemarks { name: u.prog.def_path(v.owner), effects: effects.iter().filter(|x| x.owner == v.owner).cloned().collect(), ..Default::default() };
                fns.push((v.owner, r));
            }
        }
        fns.sort_by_key(|(d, _)| d.0);
        json(&fns.into_iter().map(|(_, r)| r).collect::<Vec<_>>(), Kind::All)
    }))
}

/// Slot `id` built at O3 as `code asm --tier o3` builds it (code_view `lower`, `emit`): its O1
/// body installed, never run, then the O3 pipeline's RIR (no run's profile) and native code, its
/// remarks recorded (inspect/remarks.rs).
///
/// # Safety
/// `up` is a live unit that runs no code, and the caller is its owner thread.
unsafe fn o3_remarks(up: *mut Unit, id: u32) -> Result<(), String> {
    use crate::cache::inspect::Tier;
    // SAFETY: the caller's contract is lower's
    let f = unsafe { crate::code_view::lower(up, id, Tier::O3) }?;
    // the allocator's spills: lowering stops before code generation
    let sink = relax_backend::remark::begin();
    // SAFETY: lower's borrows of the unit have ended
    let built = crate::code_view::emit(unsafe { &*up }, &f, Tier::O3);
    crate::inspect::remarks::record_spills(id, relax_backend::remark::take(sink).spills);
    built.map(|_| ())
}

/// `makepad test`'s check of the crates under test before they run (run.rs check_test_subjects):
/// the app check of `crates`, its errors printed; the diagnostics (borrow errors included)
/// and the warnings, in order (the caller prints them). No statistics. `harness`: the root is
/// built with `--test` (libtest's generated main replaces the crate's own, rustc_builtin_macros
/// test_harness.rs), so it has no entry point to check.
pub fn check_subjects(u: &mut Unit, root: u32, crates: &[u32], errors: Vec<String>, harness: bool) -> (Vec<crate::diag::Diagnostic>, Vec<String>) {
    SUBJECTS.store(if harness { 2 } else { 1 }, std::sync::atomic::Ordering::Relaxed);
    let diagnostics = check_crate_impl(u, root, crates, errors, true, false, None, None).1;
    SUBJECTS.store(0, std::sync::atomic::Ordering::Relaxed);
    (diagnostics, std::mem::take(&mut *SUBJECT_WARNINGS.lock().unwrap_or_else(|e| e.into_inner())))
}

/// The warnings of the last check of `check_subjects`, in order
static SUBJECT_WARNINGS: relax_session::sync::Mutex<Vec<String>> = relax_session::sync::Mutex::new(Vec::new());

/// 0: a check; 1: `makepad test`'s check of a plain program; 2: of a libtest harness (check_subjects)
static SUBJECTS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
fn subjects_mode() -> u8 {
    SUBJECTS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The deep check's diagnostics without printing a second stream into a watch response.
pub fn collect_deep(u: &mut Unit, root: u32) -> Vec<crate::diag::Diagnostic> {
    check_crate_impl(u, root, &[root], Vec::new(), false, true, None, None).1
}

/// The shared body error pipeline. Dependency checks discard the body and leave lints off. Each
/// error comes with where rustc reports it (check_order.rs): library stability with the attribute
/// checks, the type check's errors, then the MIR checks' (unsafety, patterns), privacy late.
/// RELAX_CHECK_TIMES: the body checks' CPU by step, summed over the threads (BODY_STEPS).
static BODY_NS: [std::sync::atomic::AtomicU64; BODY_STEPS.len()] = [const { std::sync::atomic::AtomicU64::new(0) }; BODY_STEPS.len()];
const BODY_STEPS: [&str; 10] = ["early lints", "typeck", "stability", "body lints", "unsafety", "privacy", "patterns", "borrowck", "borrow reports", "effects"];

fn body_times_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_CHECK_TIMES").is_some())
}

/// RELAX_CHECK_BODY_TIMES=<file>: one row per checked body, its steps' CPU (ns, BODY_STEPS
/// order), its typed expressions and its path (tab-separated), written at the end of the check.
fn body_rows_path() -> Option<&'static std::path::Path> {
    static P: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    P.get_or_init(|| std::env::var_os("RELAX_CHECK_BODY_TIMES").filter(|v| !v.is_empty()).map(Into::into)).as_deref()
}
static BODY_ROWS: relax_session::sync::Mutex<Vec<String>> = relax_session::sync::Mutex::new(Vec::new());
/// RELAX_MEM_REPORT: each body's peak and kept bytes, then its owner.
static BODY_MEM_ROWS: relax_session::sync::Mutex<Vec<(i64, i64, crate::program::DefId)>> = relax_session::sync::Mutex::new(Vec::new());
thread_local! {
    static BODY_LOCAL: std::cell::Cell<[u64; BODY_STEPS.len()]> = const { std::cell::Cell::new([0; BODY_STEPS.len()]) };
    /// The body on this thread is timed for a `CheckBudget`, which reads `BODY_LOCAL` after it.
    static BODY_TIMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What a resident check cost (`makepad check --remarks`): measured only while the session asks
/// (serve.rs `Session::measure`).
#[derive(Default)]
pub(crate) struct CheckBudget {
    /// the check's serial phases, in order: wall milliseconds
    pub(crate) phases: Vec<(&'static str, f64)>,
    /// each body checked (a replayed one costs nothing), in definition order
    pub(crate) bodies: Vec<BodyCost>,
}

/// The thread CPU (ns) of one body's check. A query the body is the first to ask (an opaque type,
/// a constant another item defines) is in its cost.
pub(crate) struct BodyCost { pub(crate) def: DefId, steps: [u64; BODY_STEPS.len()], eval: u64 }

impl BodyCost {
    pub(crate) fn typeck(&self) -> u64 { self.steps[1] }
    /// the borrow check and its reports
    pub(crate) fn borrowck(&self) -> u64 { self.steps[7] + self.steps[8] }
    /// the initializer's evaluation beside the check
    pub(crate) fn eval(&self) -> u64 { self.eval }
    pub(crate) fn total(&self) -> u64 { self.steps.iter().sum::<u64>() + self.eval }
}

impl CheckBudget {
    /// The `top` bodies that took longest; of two that took as long, the one defined first.
    pub(crate) fn slowest(&self, top: usize) -> Vec<&BodyCost> {
        let mut v: Vec<&BodyCost> = self.bodies.iter().collect();
        v.sort_by_key(|b| (std::cmp::Reverse(b.total()), b.def));
        v.truncate(top);
        v
    }
    /// By crate, the dearest first: its checked bodies and their CPU (ns).
    pub(crate) fn crates(&self, prog: &Program) -> Vec<(u32, usize, u64)> {
        let mut by: std::collections::BTreeMap<u32, (usize, u64)> = Default::default();
        for b in &self.bodies {
            let c = by.entry(prog.def(b.def).krate).or_default();
            c.0 += 1;
            c.1 += b.total();
        }
        let mut v: Vec<_> = by.into_iter().map(|(k, (n, ns))| (k, n, ns)).collect();
        v.sort_by_key(|&(k, _, ns)| (std::cmp::Reverse(ns), k));
        v
    }
}

/// `f`'s thread CPU added to body step `k` (when the times are on).
fn body_step<R>(k: usize, f: impl FnOnce() -> R) -> R {
    if !body_times_on() && body_rows_path().is_none() && !BODY_TIMED.get() { return f(); }
    let t = relax_session::clock::cpu_ns();
    let r = f();
    let dt = relax_session::clock::cpu_ns() - t;
    if body_times_on() { BODY_NS[k].fetch_add(dt, std::sync::atomic::Ordering::Relaxed); }
    BODY_LOCAL.with(|c| { let mut v = c.get(); v[k] += dt; c.set(v); });
    r
}

/// The body's row (RELAX_CHECK_BODY_TIMES), its steps' CPU since the last row.
fn body_row(prog: &crate::program::Program, d: crate::program::DefId, exprs: usize) {
    if body_rows_path().is_none() { return; }
    let v = if BODY_TIMED.get() { BODY_LOCAL.get() } else { BODY_LOCAL.replace([0; BODY_STEPS.len()]) };
    let ns: Vec<String> = v.iter().map(|x| x.to_string()).collect();
    let row = format!("{}\t{}\t{}", ns.join("\t"), exprs, prog.def_path(d));
    let _k = crate::zone_alloc::kept();
    BODY_ROWS.lock().unwrap().push(row);
}

fn body_times_report() {
    if let Some(p) = body_rows_path() {
        let rows = std::mem::take(&mut *BODY_ROWS.lock().unwrap());
        let mut text = format!("{}\texprs\tpath\n", BODY_STEPS.join("\t"));
        for r in rows { text.push_str(&r); text.push('\n'); }
        if let Err(e) = std::fs::write(p, text) { stderr_line!("relax check: body times not written to {}: {}", p.display(), e); }
    }
    if !body_times_on() { return; }
    let parts: Vec<String> = BODY_STEPS.iter().enumerate().map(|(k, n)| format!("{} {:.2}", n, BODY_NS[k].load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e9)).collect();
    stderr_line!("relax check: body cpu s: {}", parts.join(", "));
}

fn body_mem_report(prog: &crate::program::Program) {
    if !crate::memstat::enabled() { return; }
    let mut rows = std::mem::take(&mut *BODY_MEM_ROWS.lock().unwrap());
    if rows.is_empty() { return; }
    let mb = |bytes: i64| bytes as f64 / 1048576.0;
    let mut sum_peak = 0;
    let mut sum_kept = 0;
    let mut buckets = [(0usize, 0i64); 4];
    for &(peak, kept, _) in &rows {
        sum_peak += peak;
        sum_kept += kept;
        let bucket = if kept < 64 * 1024 { 0 } else if kept < 1024 * 1024 { 1 } else if kept < 16 * 1024 * 1024 { 2 } else { 3 };
        buckets[bucket].0 += 1;
        buckets[bucket].1 += kept;
    }
    rows.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    stderr_line!("relax mem: bodies: {} bodies, kept sum {:.1} MB, peak sum {:.1} MB, largest peak {:.1} MB",
        rows.len(), mb(sum_kept), mb(sum_peak), mb(rows[0].0));
    for &(peak, kept, d) in rows.iter().take(12) {
        stderr_line!("relax mem: bodies: top peak: peak {:.1} MB, kept {:.1} MB, {}", mb(peak), mb(kept), prog.def_path(d));
    }
    rows.sort_unstable_by(|a, b| b.1.cmp(&a.1));
    for &(peak, kept, d) in rows.iter().take(12) {
        stderr_line!("relax mem: bodies: top kept: kept {:.1} MB, peak {:.1} MB, {}", mb(kept), mb(peak), prog.def_path(d));
    }
    stderr_line!("relax mem: bodies: kept buckets: under 64 KB: {} bodies, {:.1} MB; 64 KB-1 MB: {} bodies, {:.1} MB; 1-16 MB: {} bodies, {:.1} MB; 16 MB and over: {} bodies, {:.1} MB",
        buckets[0].0, mb(buckets[0].1), buckets[1].0, mb(buckets[1].1), buckets[2].0, mb(buckets[2].1), buckets[3].0, mb(buckets[3].1));
}

fn body_errors(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, options: &crate::options::Options, owner: &crate::borrowck::body::CheckedBody, generic: bool, lints: bool, demand: Option<&relax_types::effects::Demand>) -> (Vec<(crate::check_order::Stage, String)>, Vec<crate::borrowck::event::GandalfEvent>) {
    use crate::check_order::{Phase, Stage};
    use crate::memstat::Tag;
    let _quiet = (!lints).then(crate::lint::Suppress::new);
    let d = owner.owner;
    let typeck = Stage::of(Phase::Typeck, 0, d);
    let unsafety_stage = Stage::of(Phase::Mir, crate::check_order::MIR_UNSAFETY, d);
    let patterns = Stage::of(Phase::Mir, crate::check_order::MIR_PATTERNS, d);
    let mem = crate::memstat::enabled().then(|| (crate::memstat::thread_live(), crate::memstat::peak_start()));
    // the syntax-level lints do not wait for the types (rustc runs them before analysis)
    if lints { body_step(0, || crate::memstat::tagged(Tag::BodyLints, || relax_types::lint_early::check_def(prog, tcx, d))); }
    let body = body_step(1, || if lints { tcx.typeck(prog, d) } else { tcx.typeck_unstored(prog, d) });
    // library stability (E0658) of what the body names
    let gates = body_step(2, || crate::memstat::tagged(Tag::BodyLints, || relax_types::feature_gate::check_stability(prog, &body)));
    let inner = || -> (Vec<(Stage, String)>, Vec<crate::borrowck::event::GandalfEvent>) {
        if !body.errors.is_empty() {
            if lints { relax_types::lint_dead::note_failed_body(prog, tcx, &body); }
            return (staged(typeck, body.errors.to_vec()).collect(), Vec::new());
        }
        if lints {
            body_step(3, || crate::memstat::tagged(Tag::BodyLints, || {
                relax_types::lint::check_literals(prog, tcx, &body);
                relax_types::lint_pass::check_body(prog, tcx, &body);
            }));
        }
        let unsafety = body_step(4, || crate::memstat::tagged(Tag::BodyLints, || if lints { relax_types::unsafety::check_body(prog, tcx, &body) }
            else { relax_types::unsafety::run_body_errors(prog, tcx, &body) }));
        if !unsafety.is_empty() {
            return (staged(unsafety_stage, unsafety).collect(), Vec::new());
        }
        // rustc_privacy check_mod_privacy: the types of the body's expressions and patterns
        let privacy = body_step(5, || crate::memstat::tagged(Tag::BodyLints, || relax_types::privacy_types::check_body(prog, tcx, &body)));
        if !privacy.is_empty() {
            return (staged(Stage::new(Phase::Late, crate::check_order::LATE_PRIVACY), privacy).collect(), Vec::new());
        }
        // E0004 / E0005 and the pattern lints (rustc check_match: its errors stop the body
        // before borrowck); an internal failure of the analysis is an internal error of the body
        let pats = body_step(6, || crate::memstat::tagged(Tag::Patterns, || std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| relax_types::pattern_analysis::check_body(prog, tcx, &body)))));
        // (binding conflicts of `x @ pat` do not end the checks: borrowck runs after them)
        let at_patterns = match pats {
            Ok(r) if !r.errors.is_empty() => { let mut e = r.errors; e.extend(r.at_patterns); return (staged(patterns, e).collect(), Vec::new()) }
            Ok(r) => r.at_patterns,
            Err(p) if crate::preempt::is_cancelled(&*p) => std::panic::resume_unwind(p),
            Err(p) => {
                return (vec![(patterns, def_ice(prog, d, "the patterns", p.downcast_ref::<String>().map(String::as_str).or_else(|| p.downcast_ref::<&str>().copied()).unwrap_or("a panic")))], Vec::new());
            }
        };
        if let Some(demand) = demand.filter(|_| owner.kind == crate::borrowck::body::BodyKind::Function) {
            // The release wave can evict typeck as soon as the crate finishes.
            // Keep only relocatable facts in the owner's ordinary verdict.
            let _keep = crate::zone_alloc::kept();
            let (summary, contracts) = body_step(9, || if demand.asks(&body) {
                let (summary, mut contracts) = relax_types::effects::summarize_with_contracts(prog, tcx, &body);
                contracts.finish(prog, d);
                (summary, contracts)
            } else { (relax_types::effects::BodyEffectSummary::unasked(), Default::default()) });
            relax_types::body_facts::record(|facts| {
                if relax_front::item_hints::has_effects(prog) { facts.effects = Some(std::sync::Arc::new(summary)); }
                if relax_front::item_hints::has_contracts(prog) { facts.contracts = Some(std::sync::Arc::new(contracts)); }
            });
        }
        if lints && !crate::borrowck::enabled(options) {
            return (staged(patterns, at_patterns).collect(), Vec::new());
        }
        let v = body_step(7, || crate::memstat::tagged(Tag::Borrowck, || crate::borrowck::check_body(&crate::tcx::EvalCx::new(prog, tcx, crate::tcx::TypingEnv::fully_monomorphized(prog), &crate::tcx::EvalState::new()), prog, tcx, &body)));
        crate::borrowck::note_verdict(&v);
        // a body the borrow check could not finish is never taken as checked (rustc: a delayed bug)
        let borrowck = Stage::of(Phase::Mir, crate::check_order::MIR_BORROWCK, d);
        let mut internal: Vec<(Stage, String)> = verdict_gaps(prog, d, &v).into_iter().map(|e| (borrowck, e)).collect();
        let args: Vec<_> = if owner.kind == crate::borrowck::body::BodyKind::Function && !generic { Vec::new() } else { body.args.to_vec() };
        let origin = if lints { crate::borrowck::event::Origin::Check } else { crate::borrowck::event::Origin::DeferredCheck };
        let events = body_step(8, || crate::memstat::tagged(Tag::Borrowck, || crate::borrowck::lazy::report_checked(prog, 0, tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst), d, &args, v.errors, origin)));
        internal.extend(staged(patterns, at_patterns));
        (internal, events)
    };
    let (mut errs, events) = inner();
    errs.extend(staged(Stage::new(Phase::Attrs, 0), gates));
    if let Some((start, scope)) = mem {
        let peak = crate::memstat::peak_end(scope);
        let kept = crate::memstat::thread_live() - start;
        let _k = crate::zone_alloc::kept();
        BODY_MEM_ROWS.lock().unwrap().push((peak, kept, d));
    }
    body_row(prog, d, body.expr_ty.len());
    (errs, events)
}

/// A live save's lints in a test session (reload.rs test_edit): what the test check's pass over a
/// body (body_errors) reports of the body owners `defs` the save changed or added -- their syntax,
/// type and MIR lints, the borrow check's `unused_mut` -- in the check's order. Not the lints that
/// rest on every body of the crate (dead_code, unused imports): the next test check reports them.
/// A body with type errors reports none (the save is refused).
///
/// With them, the borrow check's errors of those bodies, by body owner (`LiveCheck::borrows`): the
/// save runs (as a lazy build does), and the test session's verdict is red while one is left
/// (harness_live `note_borrows`). Before, they were checked and dropped: a save rustc rejects went
/// green under `--live` (E0502 in a sim crate, 11-18).
pub(crate) struct LiveCheck {
    pub lints: Vec<String>,
    /// every body owner the save's bodies have (typeck roots): what `borrows` speaks for
    pub owners: Vec<u32>,
    /// (owner, rendered error): each body's borrow check errors, and the bodies it could not check
    pub borrows: Vec<(u32, String)>,
}

pub(crate) fn live_lints(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, defs: &[crate::program::DefId]) -> LiveCheck {
    use crate::check_order::{Entry, Out};
    let lints = relax_types::lint::enabled();
    let mut roots: Vec<crate::program::DefId> = defs.iter().map(|&d| relax_types::type_queries::typeck_root_def_id(prog, d)).collect();
    roots.sort_unstable_by_key(|d| d.0);
    roots.dedup();
    let mut borrows: Vec<(u32, String)> = Vec::new();
    let ((), reported) = relax_types::lint::capture(|| {
        for &d in &roots {
            if crate::borrowck::body::CheckedBody::item(prog, d).is_none() { continue; }
            // (an internal failure of a lint reports nothing, as in a check; one of the borrow
            // check leaves its body unchecked, which is no pass)
            let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if lints { relax_types::lint_early::check_def(prog, tcx, d); }
                // (typed again: the save's build typed it with no lints)
                let body = tcx.typeck_unstored(prog, d);
                if !body.errors.is_empty() { return Vec::new(); }
                if lints {
                    relax_types::lint::check_literals(prog, tcx, &body);
                    relax_types::lint_pass::check_body(prog, tcx, &body);
                    let _ = relax_types::unsafety::check_body(prog, tcx, &body);
                }
                let state = crate::tcx::EvalState::new();
                let v = crate::borrowck::check_body(&crate::tcx::EvalCx::new(prog, tcx, crate::tcx::TypingEnv::fully_monomorphized(prog), &state), prog, tcx, &body);
                let mut out: Vec<String> = v.errors.iter().map(|e| e.render()).collect();
                out.extend(v.unchecked.iter().map(|x| format!("error: internal compiler error while checking the borrows of {}: {} -- Relax bug, report it", prog.def_path(d), x)));
                out
            }));
            match checked {
                Ok(errors) => borrows.extend(errors.into_iter().map(|e| (d.0, e))),
                Err(_) => borrows.push((d.0, format!("error: internal compiler error while checking the borrows of {} -- Relax bug, report it", prog.def_path(d)))),
            }
        }
    });
    let owners: Vec<u32> = roots.iter().map(|d| d.0).collect();
    if !lints { return LiveCheck { lints: Vec::new(), owners, borrows }; }
    // (a replayed report of a closed lazily parsed body's definition: its owner's root, the body unopened)
    let root_of = |d: DefId| if d.is_body_local() && !prog.has_def(d) { d.body_owner() } else { relax_types::type_queries::typeck_root_def_id(prog, d) };
    let entries: Vec<Entry> = reported.into_iter().filter(|r| !r.lint.is_empty() && roots.contains(&root_of(r.def)))
        .map(|r| {
            // (a closed body's definition sorts with its owner: check_order reads the definitions)
            let stage = crate::check_order::stage_of_lint(r.lint, if r.def.is_body_local() && !prog.has_def(r.def) { r.def.body_owner() } else { r.def });
            // (a body's liveness lints keep the order its analysis reports them in, as the check's)
            let seq = if crate::check_order::keeps_report_order(stage, r.lint) { r.seq } else { 0 };
            Entry::new(stage, seq, if r.level >= relax_types::lint::Level::Deny { Out::Error(r.line) } else { Out::Warning(r.line) })
        })
        .collect();
    let lints = crate::check_order::sort(prog, entries).into_iter().filter_map(|e| match e.out { Out::Warning(s) | Out::Error(s) => Some(s), Out::Borrow(_) => None }).collect();
    LiveCheck { lints, owners, borrows }
}

/// What the whole-crate checks of `crate_level` need: the crates `own` judged whole, the whole
/// check's crates `all` (the checks across crates: the symbols, the global allocators, the entry
/// symbol), its `binaries`, and the root crate when it is a program's `entry`.
struct WholeCrates<'a> {
    own: &'a [bool],
    all: &'a [bool],
    binaries: &'a [u32],
    entry: Option<u32>,
    ranges: &'a CrateDefRanges,
    attr_masks: Option<&'a [u8]>,
}

/// The crate-level checks of the crates `own`: rustc's resolve, early, attribute and AST
/// validation passes, which no definition's check makes. Each error with where rustc reports it
/// (check_order.rs), and the erroneous imports (each counts as used). A check's
/// (check_crate_impl) and a run's app check (check_prepared): what rustc refuses here, a run
/// refuses too.
fn crate_level_errors(prog: &Program, tcx: &Tcx, whole: WholeCrates, parallel: bool, st: &mut StepTimes) -> (Vec<(crate::check_order::Stage, String)>, Vec<usize>) {
    crate_level(prog, tcx, relax_front::program::Judged::crates(whole.own), Some(whole), parallel, st)
}

/// The crate-level checks a live edit's new texts `files` get, as a fresh build's
/// (`crate_level_errors`) would report them in those files: a patch refuses what a fresh build
/// refuses, or the running code and its source disagree (two `static`s of one name in one body
/// ran, a lookup taking one for both). Only the run's own crates (CrateInfo::validate) are
/// judged, as the app check judges them. Their cost: the edited files' items and imports, once.
pub(crate) fn edit_crate_level_errors(prog: &Program, tcx: &Tcx, files: &[u32]) -> Vec<String> {
    let own: Vec<bool> = prog.crates.iter().map(|c| c.validate).collect();
    let mut st = StepTimes::new("live edit crate level");
    crate_level(prog, tcx, relax_front::program::Judged::files(&own, files), None, false, &mut st).0.into_iter().map(|(_, e)| e).collect()
}

/// The crate-level checks of `judged`, and with `whole` those that need the whole crate or program.
/// Judged by files as well as by crates (an edit's files hold every scope their items can go wrong
/// in): duplicate_items (E0428), super_paths, impl_trait_path_privacy, private_assoc_types,
/// gated_syntax, node_attribute_targets, param_attributes, foreign_blocks, import privacy (E0603),
/// attribute_errors, ast_validation. Whole only: duplicate_exported_macros (an exported
/// `macro_rules!` shares the crate root's macro namespace with every file of the crate, and the
/// check finds a macro's file by its path, which an edited file's running and new versions share),
/// duplicate_symbols and entry_symbol_conflict (every crate's symbols), the global allocators and
/// lang items (one per binary, across the crates it links), proc_macro_harness (the crate's type
/// and its root) and entry_point (the root crate's `main`). `parallel`: the steps on the pool's
/// workers (an app check before its program starts), else on this thread.
fn crate_level(prog: &Program, tcx: &Tcx, judged: relax_front::program::Judged, whole: Option<WholeCrates>, parallel: bool, st: &mut StepTimes) -> (Vec<(crate::check_order::Stage, String)>, Vec<usize>) {
    use crate::check_order::{Phase, Stage, LATE_PRIVATE_IN_PUBLIC};
    use crate::check_reuse::CrateFacts;
    use relax_types::item_checks as ic;
    type Step<'a> = (Stage, &'static str, Box<dyn Fn() -> Vec<String> + Sync + 'a>);
    let refused_imports = std::sync::OnceLock::new();
    let mut steps: Vec<Step> = vec![(Stage::new(Phase::Resolve, 0), "duplicate_items", Box::new(|| ic::duplicate_items(prog, judged)))];
    if let Some(w) = &whole {
        steps.push((Stage::new(Phase::Resolve, 0), "duplicate_exported_macros", Box::new(move || ic::duplicate_exported_macros(prog, w.own))));
    }
    steps.push((Stage::new(Phase::Resolve, 3), "super_paths", Box::new(|| ic::super_paths(prog, judged))));
    steps.push((Stage::new(Phase::Late, LATE_PRIVATE_IN_PUBLIC), "impl_trait_path_privacy", Box::new(|| ic::impl_trait_path_privacy(prog, tcx, judged))));
    steps.push((Stage::new(Phase::Late, LATE_PRIVATE_IN_PUBLIC), "private_assoc_types", Box::new(|| ic::private_assoc_types(prog, tcx, judged))));
    steps.push((Stage::new(Phase::Early, 1), "gated_syntax", Box::new(|| ic::gated_syntax(prog, judged))));
    steps.push((Stage::new(Phase::Attrs, 0), "node_attribute_targets", Box::new(|| ic::node_attribute_targets(prog, judged))));
    steps.push((Stage::new(Phase::Early, 0), "param_attributes", Box::new(|| ic::param_attributes(prog, judged))));
    steps.push((Stage::new(Phase::Early, 0), "foreign_blocks", Box::new(|| ic::foreign_blocks(prog, judged))));
    if let Some(w) = &whole {
        let mask = move |k: usize| w.attr_masks.map_or(u8::MAX, |m| m[k]);
        steps.push((Stage::new(Phase::Attrs, 0), "duplicate_symbols", Box::new(move || {
            let exports = w.ranges.selected(prog, |k| w.all[k] && mask(k) & CrateFacts::HAS_EXPORT_SYM != 0);
            ic::duplicate_symbols_in(prog, w.all, w.binaries, exports)
        })));
        steps.push((Stage::new(Phase::Attrs, 0), "global_allocators_and_lang_items", Box::new(move || {
            let lang_items = w.ranges.selected(prog, |k| mask(k) & CrateFacts::HAS_GLOBAL_ALLOCATOR != 0
                || (w.all[k] && mask(k) & CrateFacts::HAS_PANIC_HANDLER != 0));
            ic::global_allocators_and_lang_items_in(prog, w.all, w.binaries, lang_items)
        })));
        steps.push((Stage::new(Phase::Early, 0), "proc_macro_harness", Box::new(move || relax_types::proc_macro_harness::check(prog, tcx, w.own))));
        if let Some(root) = w.entry {
            steps.push((Stage::new(Phase::Attrs, 0), "entry_point", Box::new(move || ic::entry_point(prog, root))));
            steps.push((Stage::new(Phase::Attrs, 0), "entry_symbol_conflict", Box::new(move ||
                ic::entry_symbol_conflict_in(prog, w.all, root, w.ranges.selected(prog, |k| k == root as usize)))));
        }
    }
    steps.push((Stage::new(Phase::Resolve, 6), "import_privacy", Box::new(|| {
        let privacy = prog.import_privacy_errors(judged);
        let _ = refused_imports.set(privacy.iter().filter_map(|(_, i, _)| *i).collect());
        privacy.into_iter().map(|(_, _, e)| e).collect()
    })));
    steps.push((Stage::new(Phase::Attrs, 0), "attribute_errors", Box::new(|| prog.attribute_errors(judged))));
    steps.push((Stage::new(Phase::Early, 0), "ast_validation", Box::new(|| prog.ast_validation_errors(judged))));
    let run = |step: &Step| { let t = std::time::Instant::now(); let found = step.2(); (found, t.elapsed()) };
    // each step only reads the program: whichever ends first, the errors are in the steps' order
    let found: Vec<_> = if parallel { crate::lint::par_each(&steps, run) } else { steps.iter().map(run).collect() };
    let mut errors = Vec::new();
    for ((stage, name, _), (found, took)) in steps.iter().zip(found) {
        errors.extend(staged(*stage, found));
        st.took(name, took);
    }
    drop(steps);
    st.t = std::time::Instant::now();
    (errors, refused_imports.into_inner().unwrap_or_default())
}

/// One definition's signature checks (typeck's item errors; an impl's unsafety).
fn item_signature(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, d: crate::program::DefId) -> Vec<String> {
    let t0 = body_times_on().then(std::time::Instant::now);
    let mut e = tcx.check_def_signature(prog, d);
    let dt_sig = t0.map(|t| t.elapsed()).unwrap_or_default();
    if prog.def(d).kind == DefKind::Impl { e.extend(relax_types::unsafety::check_impl(prog, tcx, d)); }
    if let Some(dt) = t0.map(|t| t.elapsed()).filter(|dt| dt.as_millis() >= 500) {
        stderr_line!("relax check: slow sig {:.2} s (check_def_sig {:.2} s): {:?} {}", dt.as_secs_f64(), dt_sig.as_secs_f64(), prog.def(d).kind, prog.def_path(d));
    }
    e
}

/// One definition's well-formedness checks, and rustc_privacy check_mod_privacy's of the types of
/// its signature.
fn item_well_formed(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, d: crate::program::DefId) -> (Vec<String>, Vec<String>) {
    let t0 = body_times_on().then(std::time::Instant::now);
    let v = relax_types::wfcheck::obligations::check_def(prog, tcx, d);
    let dt_wf = t0.map(|t| t.elapsed()).unwrap_or_default();
    let privacy = relax_types::privacy_types::check_item(prog, tcx, d);
    if let Some(dt) = t0.map(|t| t.elapsed()).filter(|dt| dt.as_millis() >= 500) {
        stderr_line!("relax check: slow wf {:.2} s (check_def {:.2} s): {:?} {}", dt.as_secs_f64(), dt_wf.as_secs_f64(), prog.def(d).kind, prog.def_path(d));
    }
    (v, privacy)
}

/// `borrowck::body::body_anon_consts` of crate `krate` written in files `files` (their defs): the
/// anonymous constants there that are typed (body.rs `anon_consts`) and not among `signature`
/// (the crate's `signature_anon_consts`: those outside every body), with their item owner.
fn body_constants_in(prog: &Program, tcx: &Tcx, krate: u32, files: &[u32], signature: &HashSet<DefId>) -> Vec<(DefId, DefId, relax_front::ast::ExprId)> {
    let mut out = Vec::new();
    for &f in files {
        for &d in prog.defs_in_file(f) {
            let def = DefId(d);
            let Some((file, relax_front::def_collector::NodeId::AnonConst(e))) = prog.def_node(def) else { continue };
            let x = prog.def(def);
            if x.krate != krate || x.kind != DefKind::AnonConst || !prog.is_current_version(file) || signature.contains(&def) || tcx.const_ty(prog, def).is_none() { continue; }
            // (body.rs `root_owner`)
            let mut owner = x.parent;
            while matches!(prog.def(owner).kind, DefKind::Closure | DefKind::AnonConst | DefKind::OpaqueTy) { owner = prog.def(owner).parent; }
            out.push((def, owner, e));
        }
    }
    // the opened lazily parsed bodies' (body-local: body.rs `anon_consts`), whose item owner is theirs
    for (owner, b) in prog.body_defs.owners() {
        if prog.def(owner).krate != krate || !files.contains(&b.file) || !prog.is_current_version(b.file) { continue; }
        for (i, node) in b.nodes.iter().enumerate() {
            let relax_front::def_collector::NodeId::AnonConst(e) = *node else { continue };
            let def = DefId::body_local(owner, i as u16);
            if b.defs[i].kind != DefKind::AnonConst || signature.contains(&def) || tcx.const_ty(prog, def).is_none() { continue; }
            out.push((def, owner, e));
        }
    }
    out.sort_unstable_by_key(|x| x.0.0);
    out
}

/// Verdicts and parser inputs belonging to one loaded package. DefIds stay stable across body
/// edits. A recollection keeps, of the verdicts in the reverse dependency cone, those no name the
/// edit left dirty reaches (`Carry`), and discards every one when names do not tell.
pub(crate) struct ResidentBank {
    crates: Vec<ResidentCrate>,
    pub(crate) macro_uses: HashMap<String, relax_front::macros::uses::MacroUsesSnapshot>,
    pub(crate) std_clean: bool,
    pub(crate) item_diagnostics: HashMap<DefId, Vec<crate::diag::Diagnostic>>,
    pub(crate) bodies_checked: usize,
    pub(crate) fresh_crates: Vec<u32>,
    pub(crate) iface_changed: bool,
    dirty_files: Vec<u32>,
    /// the owners a body-only edit changed since the last check (serve.rs `Change::Body`): their
    /// keys never stand on text alone
    pub(crate) dirty_defs: HashSet<DefId>,
    /// An edited body defined items (serve.rs: the commit's body defs): the whole-program
    /// crate checks run (`level_clean`).
    pub(crate) items_added: bool,
    /// The last check's crate-level checks found nothing: an edit of bodies alone that adds no
    /// item cannot change what the whole-program ones (the symbols, the global allocators and
    /// lang items, the entry point, the proc macro harness, the exported macros) find.
    level_clean: bool,
    /// The effect summaries the last checks' searches made themselves: of dependencies' bodies,
    /// and of bodies no directive asks about.
    searched: Searched,
    /// a file lint was found in no file of a crate that ran: no file lints are kept this check
    lints_foreign: bool,
    /// The program's interfaces by node, for the next interface edit to be compared with.
    ifaces: crate::check_reuse::ResidentIfaces,
    /// What the collection's queries reported in the checked crates (conflicting impls): asked once,
    /// they report to no later check, so every one is given them.
    collected: Vec<relax_types::infer::diagnostics::Diagnostic>,
    /// The next check measures what it costs in here (serve.rs `check_current`).
    pub(crate) budget: Option<CheckBudget>,
}

/// What an interface edit's crates and the verdicts above them were before it is committed
/// (`ResidentBank::before_edit`). After the recollection a stored verdict stands under the rules
/// check_reuse.rs and check_bodies.rs hold a stored one to: a crate's while its text writes no
/// dirty name, a body's while none of its names (`dep_names`) is dirty and its parse expands no
/// macro, its definitions found again by their stable identities.
pub(crate) struct Carry {
    ifaces: crate::check_reuse::IfacesBefore,
    keys: crate::check_bodies::CrateKeys,
    /// each body that may stand, with its names
    names: Vec<(DefId, Vec<u64>)>,
}

/// Effect summaries a search made (effects/solve.rs), with the ranked acquisitions they were made
/// under. A summary stands while its body's file does and no declaration changes: an edit drops
/// its file's, a recollection, an added item or another rank drops all.
#[derive(Default)]
struct Searched {
    ranked: Vec<(DefId, u8)>,
    made: HashMap<DefId, std::sync::Arc<relax_types::effects::BodyEffectSummary>>,
}

#[derive(Default)]
struct ResidentCrate {
    iface: u128,
    text: u128,
    cached_entries: Option<Vec<(crate::check_order::Entry, u8)>>,
    base_import_uses: relax_front::program::ImportUses,
    item_facts: Option<relax_types::body_facts::BodyFacts>,
    bodies: HashMap<DefId, ResidentBody>,
    file_digests: HashMap<u32, ResidentFile>,
    clean_imports: bool,
    /// The crate's item lints, lint attribute checks and feature gates by file (`FileLints`):
    /// a check whose edits changed bodies only runs them on the changed files and replays the
    /// others'. Interface text alone decides them: a recollection drops them.
    lint_cache: Option<HashMap<u32, FileLints>>,
    /// What the dead code pass computed of the crate's interface (lint_dead.rs `DeadBase`): a
    /// check whose edits changed bodies only marks from it. A recollection drops it.
    dead_cache: Option<relax_types::lint_dead::DeadBase>,
    /// What the stored bodies publish together (`BodyAgg`), kept with `bodies` (None: built anew
    /// from them when the check ends).
    agg: Option<BodyAgg>,
    /// The crate's anonymous constants outside every body (`signature_anon_consts`), as the last
    /// check listed them: an edit of bodies alone that adds no item leaves them as they were.
    signature_anons: Option<Vec<DefId>>,
    /// The last evaluation of its constants and statics (`eval_items`), in a check where it was
    /// fresh, reported nothing (a recollection: false).
    eval_clean: bool,
}

/// What one file of a resident crate's item passes found (lint_pass.rs `check_items_files`, its
/// lint attributes (lint_levels.rs) and feature gates (feature_gate.rs)): the reports in it, the
/// expectations reports in it met, its identifier tokens' lint hits, and how many errors its
/// attributes and gates had (a file with errors is checked again: an error's structured form is
/// the check's own, diag.rs).
#[derive(Default)]
struct FileLints {
    item_reported: Vec<relax_types::lint::Reported>,
    item_fulfilled: Vec<relax_types::lint::AttrKey>,
    token_hits: Vec<relax_types::lint_early::TokenHit>,
    level_reported: Vec<relax_types::lint::Reported>,
    level_fulfilled: Vec<relax_types::lint::AttrKey>,
    expectations: Vec<relax_types::lint_levels::Expectation>,
    level_raised: bool,
    level_errors: usize,
    gate_errors: usize,
    /// The items pass's reports (lint_early.rs `check_item_defs`) of each definition in the file,
    /// placed relative to its item: an edit of bodies only moves those of the items it did not
    /// touch (`plan_items`). None for a definition: it runs again (a report not placed, one
    /// that met an expectation).
    early: Option<HashMap<DefId, Option<Vec<relax_types::lint::Placed>>>>,
}

/// The fresh crates of a resident check by how their file lints run: every file (`full`, its
/// cache made anew) or the files the bodies-only edits changed (`inc`, `files`: theirs).
#[derive(Default)]
struct LintJobs {
    full: Vec<u32>,
    inc: Vec<u32>,
    files: HashSet<u32>,
    /// `files`' definitions whose items pass reports are moved with their items, and the ones
    /// it runs on again (`plan_items`)
    moved: Vec<(DefId, Vec<relax_types::lint::Placed>)>,
    rerun: Vec<DefId>,
}

impl LintJobs {
    /// Crates `again` of `inc` run every file (`full`): their kept file lints were dropped.
    fn promote(&mut self, prog: &Program, again: &[u32]) {
        self.inc.retain(|k| !again.contains(k));
        self.full.extend_from_slice(again);
        self.full.sort_unstable();
        self.full.dedup();
        self.files.retain(|&f| !again.contains(&prog.file_crate[f as usize]));
        self.moved.retain(|(d, _)| !again.contains(&prog.def(*d).krate));
        self.rerun.retain(|d| !again.contains(&prog.def(*d).krate));
    }

    fn own(prog: &Program, crates: &[u32]) -> Vec<bool> {
        let mut own = vec![false; prog.crates.len()];
        for &k in crates { own[k as usize] = true; }
        own
    }
}

/// One run of the item passes over a set of crates' files (`run_item_lints`).
#[derive(Default)]
struct ItemLintRun {
    reported: Vec<relax_types::lint::Reported>,
    fulfilled: Vec<(relax_types::lint::AttrKey, u32)>,
    /// by file: its crate and its token hits
    tokens: Vec<(u32, u32, Vec<relax_types::lint_early::TokenHit>)>,
    /// the items pass's, by definition (`check_item_defs`)
    defs: Vec<(DefId, Vec<relax_types::lint::Reported>, Vec<(relax_types::lint::AttrKey, u32)>)>,
}

/// The item passes of the crates `crates` over the files `files` (None: all of theirs), what they
/// report kept (`lint::capture_scoped`).
fn run_item_lints(prog: &Program, tcx: &Tcx, crates: &[u32], files: Option<&HashSet<u32>>, rerun: Option<&[DefId]>) -> ItemLintRun {
    if crates.is_empty() { return ItemLintRun::default(); }
    let own = LintJobs::own(prog, crates);
    // (the items pass by definition, the definitions `rerun` names when given)
    let all;
    let defs = match rerun { Some(d) => d, None => { all = relax_types::lint_pass::item_defs(prog, &own, files); &all } };
    let defs = relax_types::lint_early::check_item_defs(prog, tcx, defs);
    let (_, reported, fulfilled) = relax_types::lint::capture_scoped(|| relax_types::lint_pass::check_items_files(prog, tcx, &own, files, false, false));
    let token_files: Vec<(u32, u32)> = (0..prog.files.len() as u32).filter(|&f| prog.is_current_version(f)
        && own.get(prog.file_crate[f as usize] as usize).copied().unwrap_or(false) && relax_types::lint::in_files(files, f))
        .map(|f| (f, prog.file_crate[f as usize])).collect();
    let hits = if relax_types::lint::enabled() {
        relax_types::lint::par_each(&token_files, |&(f, k)| relax_types::lint_early::token_lints_of_file(prog, f as usize, k))
    } else { vec![Vec::new(); token_files.len()] };
    ItemLintRun { reported, fulfilled, tokens: token_files.into_iter().zip(hits).map(|((f, k), h)| (f, k, h)).collect(), defs }
}

struct ResidentFile {
    digest: std::sync::Arc<crate::cache::FileDigest>,
    iface_key: u128,
    text_key: u128,
}

impl ResidentCrate {
    /// Each file contributes once to both crate keys. Its identity stays fixed
    /// through edits (two modules backed by the same path have different IDs).
    fn replace_digest(&mut self, prog: &Program, old: u32, file: u32, digest: crate::cache::FileDigest) {
        if let Some(old) = self.file_digests.remove(&old) {
            self.iface ^= old.iface_key;
            self.text ^= old.text_key;
        }
        let pf = &prog.files[file as usize];
        let key = |value| {
            let mut h = crate::sip::Sip128::new();
            h.u32(prog.first_version(file));
            h.u128(value);
            h.finish128()
        };
        let iface_key = key(digest.iface);
        let text_key = key(crate::sip::hash_bytes(&pf.src[..pf.src_len as usize]));
        self.iface ^= iface_key;
        self.text ^= text_key;
        self.file_digests.insert(file, ResidentFile { digest: digest.into(), iface_key, text_key });
    }
}

struct ResidentBody {
    file: u32,
    key: ResidentBodyKey,
    needs_body_expand: bool,
    facts: relax_types::body_facts::BodyFacts,
}

/// What a resident crate's stored bodies publish together (body_facts.rs `publish`): the
/// references of each one standing alone (lint_dead.rs `StoredRefs`), and how many of them made
/// each import use and method trait use. A check that changed bodies alone publishes these for
/// the owners of the files it did not change instead of replaying each one (`check_crate_impl`).
#[derive(Default)]
struct BodyAgg {
    refs: relax_types::lint_dead::StoredRefs,
    import: HashMap<(u32, u32, bool), u32>,
    glob: HashMap<(u32, DefId), u32>,
    ext: HashMap<(u32, u32), u32>,
    traits: HashMap<(u32, DefId), u32>,
}

impl BodyAgg {
    fn new(bodies: &HashMap<DefId, ResidentBody>) -> Self {
        let mut agg = BodyAgg::default();
        for (&d, b) in bodies { agg.add(d, Some(&b.facts)); }
        agg
    }

    /// Counts owner `d`'s stored facts in (`f`; None: it has none stored now).
    fn add(&mut self, d: DefId, f: Option<&relax_types::body_facts::BodyFacts>) {
        self.refs.set(d, f);
        let Some(f) = f else { return };
        for &x in &f.import_uses.import { *self.import.entry(x).or_default() += 1; }
        for &x in &f.import_uses.glob { *self.glob.entry(x).or_default() += 1; }
        for &x in &f.import_uses.ext { *self.ext.entry(x).or_default() += 1; }
        for &x in &f.method_traits { *self.traits.entry(x).or_default() += 1; }
    }

    /// Counts owner `d`'s stored facts `f` out.
    fn sub(&mut self, d: DefId, f: &relax_types::body_facts::BodyFacts) {
        fn down<K: std::hash::Hash + Eq>(m: &mut HashMap<K, u32>, k: K) {
            if let Some(n) = m.get_mut(&k) { *n -= 1; if *n == 0 { m.remove(&k); } }
        }
        self.refs.set(d, None);
        for &x in &f.import_uses.import { down(&mut self.import, x); }
        for &x in &f.import_uses.glob { down(&mut self.glob, x); }
        for &x in &f.import_uses.ext { down(&mut self.ext, x); }
        for &x in &f.method_traits { down(&mut self.traits, x); }
    }

    /// The import uses and method traits of every stored body but `but`'s facts: what publishing
    /// the others' would add.
    fn others<'a>(&self, but: impl Iterator<Item = &'a relax_types::body_facts::BodyFacts>) -> (relax_front::program::ImportUses, Vec<(u32, DefId)>) {
        let (mut import, mut glob, mut ext, mut traits) = (HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new());
        for f in but {
            for &x in &f.import_uses.import { *import.entry(x).or_insert(0u32) += 1; }
            for &x in &f.import_uses.glob { *glob.entry(x).or_insert(0u32) += 1; }
            for &x in &f.import_uses.ext { *ext.entry(x).or_insert(0u32) += 1; }
            for &x in &f.method_traits { *traits.entry(x).or_insert(0u32) += 1; }
        }
        fn left<K: std::hash::Hash + Eq + Copy>(all: &HashMap<K, u32>, but: &HashMap<K, u32>) -> Vec<K> {
            all.iter().filter(|(k, &n)| n > but.get(k).copied().unwrap_or(0)).map(|(k, _)| *k).collect()
        }
        (relax_front::program::ImportUses { import: left(&self.import, &import), glob: left(&self.glob, &glob), ext: left(&self.ext, &ext) },
            left(&self.traits, &traits))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResidentBodyKey {
    Text(u128),
    Initializer(u128),
    /// An item whose text is interface text (a constant, a static, a generated or derived fn):
    /// its own bytes and its expansions', wherever the item is now (`iface_stable_hash`)
    IfaceStable(u128),
    FileVersion(u32),
}

/// Item `item`'s text where it reads nothing of its place: its own bytes and the expansions its
/// macro calls left past them (transitively), hashed without their positions. None when the text
/// may read its place (`line!`, `column!`, a `caller` location) or lies outside the file's text.
/// A replay places the item's stored reports again relative to its start (body_facts.rs).
fn iface_stable_hash(pf: &crate::parser::ParsedFile, item: crate::ast::ItemId) -> Option<u128> {
    let it = pf.ast.item(item);
    let len = pf.src.len() as u32;
    if !(it.lo < it.hi && it.hi <= len) { return None; }
    let mut regions = vec![(it.lo, it.hi)];
    if !pf.exp_map.is_empty() {
        loop {
            let n = regions.len();
            for (elo, ehi, cpos) in pf.exp_map.iter() {
                if elo >= ehi || ehi > len || regions.iter().any(|&(a, b)| a <= elo && ehi <= b) { continue; }
                if regions.iter().any(|&(a, b)| a <= cpos && cpos < b) { regions.push((elo, ehi)); }
            }
            if regions.len() == n { break; }
        }
    }
    let placed = |t: &[u8]| [&b"line!"[..], b"column!", b"caller"].iter().any(|w| t.windows(w.len()).any(|x| x == *w));
    let mut h = crate::sip::Sip128::new();
    h.str("iface-stable");
    for &(a, b) in &regions {
        let t = &pf.src[a as usize..b as usize];
        if placed(t) { return None; }
        h.u32(b - a);
        h.write(t);
    }
    Some(h.finish128())
}

impl ResidentBank {
    pub(crate) fn new(prog: &Program, own: &[u32]) -> Self {
        let mut crates: Vec<_> = (0..prog.crates.len()).map(|_| ResidentCrate::default()).collect();
        for &k in own { crates[k as usize].base_import_uses = prog.snapshot_import_uses(k); }
        for (f, &k) in prog.file_crate.iter().enumerate() {
            if own.contains(&k) && prog.is_current_version(f as u32) {
                crates[k as usize].replace_digest(prog, f as u32, f as u32, crate::cache::file_digest(&prog.files[f]));
            }
        }
        let mut macro_uses = HashMap::new();
        relax_front::macros::uses::take_snapshot().distribute(&mut macro_uses);
        Self { crates, macro_uses, item_diagnostics: HashMap::new(), std_clean: false, bodies_checked: 0, fresh_crates: Vec::new(), iface_changed: false, dirty_files: Vec::new(), dirty_defs: HashSet::new(), items_added: false, level_clean: false, searched: Searched::default(), lints_foreign: false, ifaces: Default::default(), collected: Vec::new(), budget: None }
    }

    /// The queries' errors of a collection just made, its own diagnostics context's.
    pub(crate) fn keep_collected(&mut self, prog: &Program, tcx: &Tcx, own: &[u32]) {
        self.collected = tcx.dcx.drain_reported().0;
        self.collected.retain(|e| e.cause.body_id == crate::program::NO_DEF || own.contains(&prog.def(e.cause.body_id).krate));
    }

    /// The crates a collection's error is in: they are collected again with any edit (the error's
    /// place is the text's it was found in). None: one is of no definition.
    pub(crate) fn collected_in(&self, prog: &Program) -> Option<HashSet<u32>> {
        self.collected.iter().map(|e| (e.cause.body_id != crate::program::NO_DEF).then(|| prog.def(e.cause.body_id).krate)).collect()
    }

    pub(crate) fn interface_changed(&self, prog: &Program, old: u32, digest: &crate::cache::FileDigest) -> bool {
        let existing = self.crates[prog.file_crate[old as usize] as usize].file_digests.get(&old);
        existing.map_or_else(|| crate::cache::file_digest(&prog.files[old as usize]).iface, |d| d.digest.iface) != digest.iface
    }

    pub(crate) fn edited(&mut self, prog: &Program, old: u32, new: u32, digest: crate::cache::FileDigest) {
        let c = &mut self.crates[prog.file_crate[new as usize] as usize];
        // (the new version's lints are found when it is checked: a changed file of `LintJobs`; its
        // items pass reports go with it, to be moved with their items)
        if let Some(files) = c.lint_cache.as_mut() {
            let early = files.remove(&old).and_then(|l| l.early);
            if early.is_some() { files.insert(new, FileLints { early, ..Default::default() }); }
        }
        let before = (c.iface, c.text);
        c.replace_digest(prog, old, new, digest);
        self.ifaces.forget(prog.file_crate[new as usize]);
        if before != (c.iface, c.text) { c.cached_entries = None; }
        self.searched.made.retain(|&d, _| !matches!(prog.def(d).file, f if f == old || f == new));
        self.dirty_files.push(new);
    }

    /// A body edit added imports, resolved for the crates `visible` sees them in (serve.rs): their
    /// imports are simulated again at the next check, not taken as clean.
    pub(crate) fn imports_added(&mut self, visible: &[bool]) {
        for (c, _) in self.crates.iter_mut().zip(visible).filter(|(_, &v)| v) { c.clean_imports = false; }
    }

    /// Remove body-produced uses before collecting declarations again, including
    /// downstream declarations whose IDs survive but whose bindings can change.
    pub(crate) fn before_recollect(&self, prog: &Program, affected: &[u32]) {
        let mask: Vec<_> = (0..self.crates.len()).map(|k| affected.contains(&(k as u32))).collect();
        prog.reset_import_uses_for_crates(&mask, &[]);
    }

    /// Before an edit of the interfaces of `crates` is committed, whose dependents and themselves
    /// are `affected`: what decides which verdicts stand after it. `errored`: the crates whose
    /// last check found an error, which the edit may settle (none of theirs stands).
    pub(crate) fn before_edit(&mut self, prog: &Program, tcx: &Tcx, crates: &[u32], affected: &[u32], errored: &HashSet<u32>) -> Carry {
        for &k in errored {
            if let Some(c) = self.crates.get_mut(k as usize) { c.cached_entries = None; c.bodies.clear(); c.agg = None; }
        }
        let bodies = self.may_stand(prog, affected);
        let names = crate::check_bodies::body_names(prog, affected, &bodies);
        Carry {
            names: bodies.iter().map(|x| x.0).zip(names).collect(),
            keys: crate::check_bodies::CrateKeys::of(prog, tcx, crates),
            ifaces: self.ifaces.before(prog, crates),
        }
    }

    /// The stored bodies of `crates` whose verdicts can stand after an interface edit below them.
    fn may_stand(&self, prog: &Program, crates: &[u32]) -> Vec<(DefId, &relax_types::body_facts::BodyFacts)> {
        crates.iter().flat_map(|&k| &self.crates[k as usize].bodies)
            .filter(|(&d, b)| matches!(b.key, ResidentBodyKey::Text(_)) && !b.needs_body_expand && prog.is_live_def(d))
            .map(|(&d, b)| (d, &b.facts)).collect()
    }

    /// The `top` items whose interface edit checks the most bodies of `own` again, by the rules
    /// that decide it for a real edit (`ResidentIfaces::widest`).
    pub(crate) fn widest(&mut self, prog: &Program, own: &[u32], top: usize) -> Result<crate::check_reuse::Widest, String> {
        let bodies = self.may_stand(prog, own);
        let names = crate::check_bodies::body_names(prog, own, &bodies);
        let bodies: Vec<(u32, Vec<u64>)> = bodies.iter().map(|x| prog.def(x.0).krate).zip(names).collect();
        let mut always: HashMap<u32, usize> = own.iter().map(|&k| (k, 0)).collect();
        for d in body_owners(prog, own) { *always.get_mut(&prog.def(d).krate).unwrap() += 1; }
        for (k, _) in &bodies { if let Some(n) = always.get_mut(k) { *n = n.saturating_sub(1); } }
        // (as `recollected` has a crate stand whole: its check kept, and nothing but warnings)
        let whole: HashMap<u32, HashSet<u32>> = own.iter().filter_map(|&k| {
            let mut into = HashSet::new();
            for (e, _) in self.crates[k as usize].cached_entries.as_ref()? {
                let crate::check_order::Out::Warning(text) = &e.out else { return None };
                into.extend(crate::check_order::paths_named(text).iter().filter_map(|p| prog.current_file_by_path(p, None)).map(|f| prog.file_crate[f]));
            }
            Some((k, into))
        }).collect();
        self.ifaces.widest(prog, own, &bodies, &always, &whole, top)
    }

    /// `crates` were collected again (the program had `files` files before), and the declarations
    /// of the rest of `affected`: the verdicts of `affected` go, but those that stand after `carry`.
    /// The crates none of whose verdicts stand though names tell (`ResidentDirty::coarse`); Err:
    /// none stands of any, and why where the interfaces said so.
    pub(crate) fn recollected(&mut self, prog: &Program, tcx: &Tcx, own: &[u32], crates: &[u32], affected: &[u32], files: usize, carry: Option<Carry>) -> Result<Vec<u32>, Option<String>> {
        self.iface_changed = true;
        self.dirty_defs.clear();
        self.searched = Searched::default();
        self.ifaces.recollected(prog, crates, files);
        let mut old: HashMap<u32, ResidentCrate> = affected.iter().map(|&k| (k, std::mem::take(&mut self.crates[k as usize]))).collect();
        for &k in affected { self.crates[k as usize].base_import_uses = prog.snapshot_import_uses(k); }
        let trace = std::env::var_os("RELAX_CHECK_REUSE_TRACE").is_some() || crate::reload::reload_trace();
        let mut told = Err(None);
        let carry = carry.and_then(|c| match self.ifaces.dirty(prog, &c.ifaces, own, affected) {
            Ok(d) => Some((c, d)),
            Err(why) => { if trace { eprintln!("relax check: no verdict stands: {why}"); } told = Err(Some(why)); None }
        });
        if let Some((carry, dirty)) = carry {
            let coarse: HashSet<u32> = affected.iter().copied().filter(|&k| dirty.coarse(prog, k)).collect();
            // (a verdict whose diagnostics point into a crate collected again holds its places)
            let moved: HashSet<&str> = prog.file_paths.iter().zip(&prog.file_crate).filter(|(_, k)| crates.contains(k)).map(|(p, _)| p.as_str()).collect();
            let whole: Vec<u32> = affected.iter().copied().filter(|k| !coarse.contains(k) && !crates.contains(k)
                && old[k].cached_entries.as_ref().is_some_and(|rows| rows.iter().all(|(e, _)| matches!(&e.out,
                    crate::check_order::Out::Warning(text) if !crate::check_order::paths_named(text).iter().any(|p| moved.contains(p)))))).collect();
            for (&k, names) in whole.iter().zip(self.ifaces.text_names(prog, &whole)) {
                if !dirty.writes(&names) { self.crates[k as usize].cached_entries = old.get_mut(&k).and_then(|c| c.cached_entries.take()); }
            }
            let after = crate::check_bodies::CrateKeys::of(prog, tcx, crates);
            let to = crate::check_bodies::Moved::new(prog, crates, &carry.keys, &after);
            let stand: Vec<(DefId, DefId, &ResidentBody)> = carry.names.iter().filter(|(_, names)| !dirty.writes(names)).filter_map(|(d, _)| {
                let now = to.of(*d)?;
                let k = prog.def(now).krate;
                if coarse.contains(&k) { return None; }
                Some((*d, now, old[&k].bodies.get(d)?))
            }).collect();
            let bodies = relax_types::lint::par_each(&stand, |(_, now, b)| Some((*now, ResidentBody { file: b.file, key: b.key, needs_body_expand: false, facts: to.moved(&b.facts)? })));
            if trace {
                let cached = affected.iter().filter(|&&k| self.crates[k as usize].cached_entries.is_some()).count();
                eprintln!("relax check: {} of {} crates and {} of {} bodies stand", cached, affected.iter().filter(|k| own.contains(k)).count(),
                    bodies.iter().flatten().count(), carry.names.len());
            }
            for (d, b) in bodies.into_iter().flatten() { self.crates[prog.def(d).krate as usize].bodies.insert(d, b); }
            let mut coarse: Vec<u32> = coarse.into_iter().filter(|k| own.contains(k)).collect();
            coarse.sort_unstable();
            told = Ok(coarse);
        }
        // (a dependent's files are the ones it had)
        for k in affected.iter().filter(|k| !crates.contains(k)) {
            let was = old.remove(k).expect("an affected crate");
            let c = &mut self.crates[*k as usize];
            (c.iface, c.text, c.file_digests) = (was.iface, was.text, was.file_digests);
        }
        for (f, &k) in prog.file_crate.iter().enumerate() {
            if crates.contains(&k) && prog.is_current_version(f as u32) {
                self.crates[k as usize].replace_digest(prog, f as u32, f as u32, crate::cache::file_digest(&prog.files[f]));
            }
        }
        told
    }

    fn reset_check_pass_state(&mut self, u: &mut Unit, fresh: &[bool], ks: &[u32]) {
        relax_types::lint::reset_sink();
        relax_types::lint_levels::clear_expectations();
        relax_types::lint_dead::reset();
        relax_types::body_facts::close();
        drop(relax_types::body_facts::take());
        drop(relax_types::body_facts::items_end());
        relax_types::body_facts::replayed_items(Vec::new());
        relax_types::body_facts::begin(fresh);
        crate::borrowck::clear_verdict_notes();
        u.errors.clear();
        u.tcx.dcx = Default::default();
        for e in &self.collected { u.tcx.dcx.report_unowned(e.cause, e.message.clone()); }
        u.query_errors = u.tcx.dcx.clone();
        u.interp_ahead.clear();

        u.prog.reset_import_uses_for_crates(fresh, &[]);
        for &k in ks { u.prog.add_import_uses(&self.crates[k as usize].base_import_uses); }
        relax_front::macros::uses::clear();
        let mut paths: Vec<&str> = ks.iter().flat_map(|&k| self.crates[k as usize].file_digests.keys()
            .map(|&f| u.prog.file_paths[f as usize].as_str())).collect();
        paths.sort_unstable();
        paths.dedup();
        for path in paths {
            if let Some(s) = self.macro_uses.get(path) { relax_front::macros::uses::restore_snapshot(s); }
        }
        self.bodies_checked = 0;
        self.fresh_crates = ks.to_vec();
    }

    /// How the fresh crates' file lints run (`LintJobs`): from the files a bodies-only edit
    /// changed when no interface changed, the crate's other files kept, none of the changed files
    /// holds a level attribute another file's items read (an expectation keyed by its tokens), and
    /// no kept file had errors; else every file.
    fn lint_jobs(&self, prog: &Program, fresh: &[u32]) -> LintJobs {
        let mut jobs = LintJobs::default();
        for &k in fresh {
            let c = &self.crates[k as usize];
            let dirty: HashSet<u32> = self.dirty_files.iter().copied()
                .filter(|&f| prog.file_crate[f as usize] == k && prog.is_current_version(f)).collect();
            let inc = !self.iface_changed && c.lint_cache.as_ref().is_some_and(|files| {
                c.file_digests.keys().all(|f| dirty.contains(f) || files.get(f).is_some_and(|l| l.level_errors == 0 && l.gate_errors == 0))
                    && dirty.iter().all(|&f| c.file_digests.contains_key(&f) && !relax_types::lint_levels::has_module_or_root_expect(prog, f))
            });
            if inc { jobs.inc.push(k); jobs.files.extend(dirty); } else { jobs.full.push(k); }
        }
        jobs
    }

    /// The items pass of `jobs.inc`'s changed files: the definitions whose kept reports move with
    /// their items (`jobs.moved`: an item an edit of bodies only did not touch, neither an edited
    /// owner nor around or inside one), and the others, to run again (`jobs.rerun`).
    fn plan_items(&mut self, prog: &Program, jobs: &mut LintJobs) {
        if jobs.inc.is_empty() { return; }
        let own = LintJobs::own(prog, &jobs.inc);
        let defs = relax_types::lint_pass::item_defs(prog, &own, Some(&jobs.files));
        // (an edited owner with no item of its own in its file's text: every item there is touched)
        let range = |d: DefId| relax_types::lint::item_range(prog, d).map_or((0, u32::MAX), |(_, lo, hi)| (lo, hi));
        let mut edited: HashMap<u32, Vec<(u32, u32)>> = HashMap::new();
        for &d in &self.dirty_defs {
            let f = prog.def(d).file;
            if prog.is_live_def(d) && jobs.files.contains(&f) { edited.entry(f).or_default().push(range(d)); }
        }
        let mut kept: HashMap<u32, HashMap<DefId, Option<Vec<relax_types::lint::Placed>>>> = HashMap::new();
        for &f in &jobs.files {
            if let Some(m) = self.file_lints(prog, f).and_then(|l| l.early.take()) { kept.insert(f, m); }
        }
        for d in defs {
            let f = prog.def(d).file;
            let placed = if self.dirty_defs.contains(&d) { None } else { kept.get_mut(&f).and_then(|m| m.remove(&d)).flatten() };
            let touched = |(lo, hi): (u32, u32)| edited.get(&f).is_some_and(|rs| rs.iter().any(|&(a, b)| (lo <= a && b <= hi) || (a <= lo && hi <= b)));
            match placed.filter(|_| relax_types::lint::item_range(prog, d).is_some_and(|(_, lo, hi)| !touched((lo, hi)))) {
                Some(p) => jobs.moved.push((d, p)),
                None => jobs.rerun.push(d),
            }
        }
    }

    /// The kept lints of file `f` (`full`: a crate whose files all ran; its cache is made for
    /// any file a report is in). None: `f` is no file of a crate that ran (`foreign`).
    fn file_lints(&mut self, prog: &Program, f: u32) -> Option<&mut FileLints> {
        let k = *prog.file_crate.get(f as usize)?;
        Some(self.crates.get_mut(k as usize)?.lint_cache.as_mut()?.entry(f).or_default())
    }

    /// Keeps what `run_item_lints` found, by the file each report is in. A changed file's report or
    /// met expectation in another file (an out-of-line module's attributes): its crate is returned,
    /// to run whole. One in no file of a crate that ran is reported now and nothing is kept.
    fn store_item_lints(&mut self, prog: &Program, jobs: &LintJobs, full: ItemLintRun, inc: ItemLintRun) -> Vec<u32> {
        for &k in &jobs.full { self.crates[k as usize].lint_cache = Some(HashMap::new()); }
        for &f in &jobs.files {
            if let Some(l) = self.file_lints(prog, f) { l.item_reported.clear(); l.item_fulfilled.clear(); l.token_hits.clear(); l.early = None; }
        }
        let mut again = Vec::new();
        // the moved reports where their items are now (one that cannot be: its crate runs whole)
        for (d, placed) in &jobs.moved {
            let f = prog.def(*d).file;
            let now: Option<Vec<_>> = placed.iter().map(|p| relax_types::lint::relocated(prog, p)).collect();
            match (now, self.file_lints(prog, f)) {
                (Some(now), Some(l)) if now.iter().all(|r| r.at.0 == f) => {
                    l.item_reported.extend(now);
                    l.early.get_or_insert_default().insert(*d, Some(placed.clone()));
                }
                _ => again.push(prog.def(*d).krate),
            }
        }
        for (run, changed) in [(full, None), (inc, Some(&jobs.files))] {
            let outside = |f: u32| changed.is_some_and(|fs: &HashSet<u32>| !fs.contains(&f));
            let mut reported = run.reported;
            let mut fulfilled = run.fulfilled;
            for (d, rs, fs) in run.defs {
                // (kept to be moved: all its reports placed on its own item, no expectation met)
                let placed = if fs.is_empty() && rs.iter().all(|r| r.def == d) {
                    rs.iter().map(|r| relax_types::lint::place(prog, r)).collect::<Option<Vec<_>>>()
                } else { None };
                if let Some(l) = self.file_lints(prog, prog.def(d).file) { l.early.get_or_insert_default().insert(d, placed); }
                reported.extend(rs);
                fulfilled.extend(fs);
            }
            // (one outside the changed files: its crate runs whole when its files run by the
            // changed ones; in any other crate's file it is reported now and nothing is kept)
            for r in reported {
                let k = prog.file_crate[r.at.0 as usize];
                if outside(r.at.0) && jobs.inc.contains(&k) { again.push(k); continue; }
                match self.file_lints(prog, r.at.0).filter(|_| !outside(r.at.0)) {
                    Some(l) => l.item_reported.push(r),
                    None => { self.lints_foreign = true; relax_types::lint::replay_reported_and_fulfilled(std::slice::from_ref(&r), &[]); }
                }
            }
            for (key, at) in fulfilled {
                let k = prog.file_crate[at as usize];
                if outside(at) && jobs.inc.contains(&k) { again.push(k); continue; }
                match self.file_lints(prog, at).filter(|_| !outside(at)) {
                    Some(l) => l.item_fulfilled.push(key),
                    None => { self.lints_foreign = true; relax_types::lint::replay_reported_and_fulfilled(&[], &[key]); }
                }
            }
            for (f, _, hits) in run.tokens {
                if let Some(l) = self.file_lints(prog, f) { l.token_hits = hits; }
            }
        }
        again.sort_unstable();
        again.dedup();
        again
    }

    /// The kept item lints of the fresh crates, reported as `lint_pass::check_items` reports them.
    fn replay_item_lints(&self, prog: &Program, fresh: &[u32]) {
        let mut tokens = Vec::new();
        for &k in fresh {
            let Some(files) = self.crates[k as usize].lint_cache.as_ref() else { continue };
            let mut order: Vec<u32> = files.keys().copied().collect();
            order.sort_unstable();
            for f in order {
                let l = &files[&f];
                relax_types::lint::replay_reported_and_fulfilled(&l.item_reported, &l.item_fulfilled);
                if !l.token_hits.is_empty() { tokens.push((f, k, &l.token_hits[..])); }
            }
        }
        // (in the order the files were first loaded, as a one-shot check numbers them: each crate's
        // first non-ASCII identifier is the one reported)
        tokens.sort_unstable_by_key(|t| (prog.first_version(t.0), t.0));
        relax_types::lint_early::emit_token_hits(prog, tokens.into_iter());
    }

    /// `lint_levels::check` of the fresh crates: every file of `jobs.full`'s, the changed files of
    /// `jobs.inc`'s, the others' kept (`FileLints`). The errors.
    fn lint_levels(&mut self, prog: &Program, jobs: &LintJobs) -> Vec<String> {
        relax_types::lint_levels::begin();
        if !relax_types::lint::enabled() { return Vec::new(); }
        let clear = |l: &mut FileLints| { l.level_reported.clear(); l.level_fulfilled.clear(); l.expectations.clear(); l.level_raised = false; l.level_errors = 0; };
        let mut errors = Vec::new();
        for (crates, files) in [(&jobs.full, None), (&jobs.inc, Some(&jobs.files))] {
            if crates.is_empty() { continue; }
            for &k in crates.iter() {
                if let Some(cache) = self.crates[k as usize].lint_cache.as_mut() {
                    cache.iter_mut().filter(|(f, _)| relax_types::lint::in_files(files, **f)).for_each(|(_, l)| clear(l));
                }
            }
            let own = LintJobs::own(prog, crates);
            let (out, reported, fulfilled) = relax_types::lint::capture_scoped(|| relax_types::lint_levels::check_files(prog, &own, files));
            let outside = |f: u32| files.is_some_and(|fs: &HashSet<u32>| !fs.contains(&f));
            // (a changed file's attribute check said something in another file: every file again)
            if reported.iter().any(|r| outside(r.at.0)) || fulfilled.iter().any(|(_, at)| outside(*at))
                || out.expectations.iter().any(|e| outside(e.file())) || out.raised.iter().any(|&f| outside(f)) || out.errors.iter().any(|(f, _)| outside(*f)) {
                let mut all: Vec<u32> = jobs.full.iter().chain(&jobs.inc).copied().collect();
                all.sort_unstable();
                for &k in &all {
                    if let Some(cache) = self.crates[k as usize].lint_cache.as_mut() { cache.values_mut().for_each(clear); }
                }
                return self.lint_levels(prog, &LintJobs { full: all, ..Default::default() });
            }
            for r in reported {
                match self.file_lints(prog, r.at.0) { Some(l) => l.level_reported.push(r), None => { self.lints_foreign = true; relax_types::lint::replay_reported_and_fulfilled(std::slice::from_ref(&r), &[]); } }
            }
            for (key, at) in fulfilled {
                match self.file_lints(prog, at) { Some(l) => l.level_fulfilled.push(key), None => { self.lints_foreign = true; relax_types::lint::replay_reported_and_fulfilled(&[], &[key]); } }
            }
            for e in out.expectations {
                match self.file_lints(prog, e.file()) { Some(l) => l.expectations.push(e), None => { self.lints_foreign = true; relax_types::lint_levels::push_expectations(std::slice::from_ref(&e)); } }
            }
            for f in out.raised {
                match self.file_lints(prog, f) { Some(l) => l.level_raised = true, None => { self.lints_foreign = true; relax_types::lint_levels::note_raised(true); } }
            }
            for (f, e) in out.errors {
                match self.file_lints(prog, f) { Some(l) => l.level_errors += 1, None => self.lints_foreign = true }
                errors.push(e);
            }
        }
        let mut raised = false;
        let mut fresh: Vec<u32> = jobs.full.iter().chain(&jobs.inc).copied().collect();
        fresh.sort_unstable();
        for k in fresh {
            let Some(cache) = self.crates[k as usize].lint_cache.as_ref() else { continue };
            let mut order: Vec<u32> = cache.keys().copied().collect();
            order.sort_unstable();
            for f in order {
                let l = &cache[&f];
                relax_types::lint::replay_reported_and_fulfilled(&l.level_reported, &l.level_fulfilled);
                relax_types::lint_levels::push_expectations(&l.expectations);
                raised |= l.level_raised;
            }
        }
        relax_types::lint_levels::note_raised(raised);
        errors
    }

    /// The gate errors `feature_gate::check_crates_in` found for `jobs` (`full`'s and `inc`'s, by
    /// crate, each with its file), counted by file (`FileLints::gate_errors`).
    fn store_gates(&mut self, prog: &Program, jobs: &LintJobs, full: &[Vec<(u32, String)>], inc: &[Vec<(u32, String)>]) {
        for &k in &jobs.full {
            if let Some(cache) = self.crates[k as usize].lint_cache.as_mut() { cache.values_mut().for_each(|l| l.gate_errors = 0); }
        }
        for &f in &jobs.files {
            if let Some(l) = self.file_lints(prog, f) { l.gate_errors = 0; }
        }
        for (f, _) in full.iter().chain(inc).flatten() {
            match self.file_lints(prog, *f) { Some(l) => l.gate_errors += 1, None => self.lints_foreign = true }
        }
    }

    fn open_body(&self, prog: &Program, d: DefId, places: &std::cell::OnceCell<Vec<crate::check_reuse::CratePlaces>>) -> (ResidentBodyKey, bool) {
        let def = prog.def(d);
        let c = &self.crates[def.krate as usize];
        if let Some(b) = c.bodies.get(&d).filter(|b| b.file == def.file) {
            return (b.key, b.needs_body_expand);
        }
        let pf = &prog.files[def.file as usize];
        if let Some(file) = c.file_digests.get(&def.file) {
            // A location read may change through a trivia edit even when the
            // file's declarations and all the body's tokens are identical.
            if let Some(it) = pf.ast.items.get(def.item.0 as usize) {
                let p = &places.get_or_init(|| crate::cache::live_places(prog))[def.krate as usize];
                if p.item_reads(pf, &file.digest, it) {
                    return (ResidentBodyKey::FileVersion(def.file), matches!(def.kind, DefKind::Fn | DefKind::AssocFn));
                }
            }
            if let Some(key) = crate::cache::owner_body_hash(pf, &file.digest, def.item) {
                return (ResidentBodyKey::Text(key.hash), key.expand);
            }
            // An interface item is keyed by its text, not its place, so an edit above it leaves it
            // standing (a changed owner never does); a recollection dropped the crate's stored
            // bodies, so a key made right after one stands on nothing older
            if !self.dirty_defs.contains(&d) && file.digest.hole_owner(def.item) == def.item.0
                && matches!(def.kind, DefKind::Const | DefKind::AssocConst | DefKind::Static | DefKind::Fn | DefKind::AssocFn) {
                if let Some(h) = iface_stable_hash(pf, def.item) {
                    return (ResidentBodyKey::IfaceStable(h), matches!(def.kind, DefKind::Fn | DefKind::AssocFn));
                }
            }
            if matches!(def.kind, DefKind::Const | DefKind::AssocConst | DefKind::Static) && file.digest.hole_owner(def.item) == def.item.0 {
                let it = pf.ast.item(def.item);
                // Authored, unexpanded initializer at the same place. Macros
                // and attributes can read inputs outside these bytes.
                if it.lo < it.hi && it.hi <= pf.src_len {
                    let src = &pf.src[it.lo as usize..it.hi as usize];
                    if !src.contains(&b'!') && !src.contains(&b'#') {
                        let mut h = crate::sip::Sip128::new();
                        h.u32(it.lo);
                        h.write(src);
                        return (ResidentBodyKey::Initializer(h.finish128()), false);
                    }
                }
            }
        }
        // A constant initializer or generated body may have no independent text
        // hash. Its DefId and AST still identify it within this file version.
        // Recollection invalidates the bank for it and its dependents.
        (ResidentBodyKey::FileVersion(def.file), matches!(def.kind, DefKind::Fn | DefKind::AssocFn))
    }

    fn finish_entries(&mut self, prog: &Program, entries: &mut Vec<crate::check_order::Entry>, flags: &[u8], clean: bool, late: bool, wf: bool) {
        use crate::check_order::Out;
        if clean {
            let mut buckets: HashMap<u32, Vec<_>> = self.fresh_crates.iter().map(|&k| (k, Vec::new())).collect();
            let assigned = entries.iter().zip(flags).all(|(entry, &flag)| {
                let Out::Warning(line) = &entry.out else { return false };
                let k = if entry.stage.group != crate::program::NO_DEF { Some(prog.def(entry.stage.group).krate) }
                    else { crate::check_order::path_of(line).and_then(|p| prog.current_file_by_path(p, None)).map(|f| prog.file_crate[f]) };
                let Some(k) = k else { return false };
                if let Some(rows) = buckets.get_mut(&k) { rows.push((entry.clone(), flag)); }
                true
            });
            if assigned {
                for (k, rows) in buckets { self.crates[k as usize].cached_entries = Some(rows); }
            }
        }
        for (k, c) in self.crates.iter().enumerate() {
            if self.fresh_crates.contains(&(k as u32)) { continue; }
            if let Some(rows) = &c.cached_entries {
                entries.extend(rows.iter().filter(|(_, f)| (late || f & crate::check_reuse::LATE == 0)
                    && (wf || f & crate::check_reuse::WF == 0)).map(|(e, _)| e.clone()));
            }
        }
        self.dirty_files.clear();
        self.dirty_defs.clear();
        if self.items_added { self.searched = Searched::default(); }
        self.items_added = false;
        if std::mem::take(&mut self.lints_foreign) {
            for &k in &self.fresh_crates { self.crates[k as usize].lint_cache = None; }
        }
    }
}

/// Owner `h` is replayed together with its crate's others (`explicit`: its crate's published
/// owners, `h` not among them) from stored references that stand alone.
fn stands_together(prog: &Program, b: &ResidentBank, explicit: &HashMap<u32, HashSet<DefId>>, h: DefId) -> bool {
    let k = prog.def(h).krate;
    explicit.get(&k).is_some_and(|p| !p.contains(&h)) && b.crates[k as usize].agg.as_ref().is_some_and(|a| a.refs.stands(h))
}

/// The first `materialize` site: a published body's `facts` that hold references for an owner
/// replayed together (`stands_together`) join its crate's stored facts to them, published one by
/// one after all (`materialize`; the crate leaves `explicit`). `facts` end sorted by owner.
fn materialize_fact_holders(prog: &Program, b: &ResidentBank, facts: &mut Vec<(DefId, relax_types::body_facts::BodyFacts)>,
    explicit: &mut HashMap<u32, HashSet<DefId>>, materialize: &dyn Fn(&ResidentBank, u32) -> Vec<(DefId, relax_types::body_facts::BodyFacts)>) {
    let mut joined: Vec<u32> = facts.iter().flat_map(|(_, f)| relax_types::lint_dead::holders(f))
        .filter(|&h| stands_together(prog, b, explicit, h)).map(|h| prog.def(h).krate).collect();
    joined.sort_unstable();
    joined.dedup();
    for k in joined {
        facts.extend(materialize(b, k));
        explicit.remove(&k);
    }
    facts.sort_by_key(|(d, _)| *d);
}

/// The second `materialize` site: an owner replayed together that references were published for
/// since `before_bodies` (lint_dead.rs `published_holders`) has its crate's stored facts published
/// one by one after all (the crate leaves `explicit`).
fn materialize_post_body_holders(prog: &Program, b: &ResidentBank, before_bodies: &HashMap<DefId, usize>,
    explicit: &mut HashMap<u32, HashSet<DefId>>, materialize: &dyn Fn(&ResidentBank, u32) -> Vec<(DefId, relax_types::body_facts::BodyFacts)>) {
    let mut joined: Vec<u32> = relax_types::lint_dead::published_holders().into_iter()
        .filter(|&(h, n)| before_bodies.get(&h) != Some(&n) && stands_together(prog, b, explicit, h))
        .map(|(h, _)| prog.def(h).krate).collect();
    joined.sort_unstable();
    joined.dedup();
    for k in joined {
        relax_types::body_facts::publish(prog, materialize(b, k));
        explicit.remove(&k);
    }
}

pub(crate) fn check_resident(u: &mut Unit, root: u32, crates: &[u32], front: Vec<String>, bank: &mut ResidentBank) -> (i32, Vec<crate::diag::Diagnostic>) {
    let (mut code, mut diagnostics, _) = check_crate_impl(u, root, crates, front, false, false, None, Some(bank));
    if !bank.std_clean {
        let std = std_crates(&u.prog);
        let t0 = std::time::Instant::now();
        let errors = if std.is_empty() { Vec::new() } else { run_check_crates(u, &std, false) };
        if let Some(b) = &mut bank.budget { b.phases.push(("std's own bodies", t0.elapsed().as_secs_f64() * 1e3)); }
        bank.std_clean = errors.is_empty();
        if !bank.std_clean {
            code = 1;
            diagnostics.extend(errors.iter().map(|e| crate::diag::from_legacy(e, "typeck")));
        }
    }
    (code, diagnostics)
}

pub(crate) fn check_crate_impl(u: &mut Unit, root: u32, crates: &[u32], front: Vec<String>, emit: bool, compile: bool, mut reuse: Option<&mut crate::check_reuse::Reuse>, mut resident: Option<&mut ResidentBank>) -> (i32, Vec<crate::diag::Diagnostic>, Vec<(String, usize)>) {
    use crate::check_order::{Phase, Stage};
    let t_check = std::time::Instant::now();
    let mut ph = StepTimes::new("phase");
    // (`check --remarks`: this check is measured, body by body)
    let timed = resident.as_ref().is_some_and(|b| b.budget.is_some());
    if timed { ph.kept = Some(Vec::new()); }
    let mut costs: Vec<BodyCost> = Vec::new();
    // every error with where rustc reports it (check_order.rs); the front end's come first
    let mut errors: Vec<(Stage, String)> = staged(Stage::new(Phase::Resolve, 0), front).collect();
    // a constant that cannot be evaluated is one reported failure, not the end of the check
    jit::COMPILE_ERRORS_FATAL.store(false, std::sync::atomic::Ordering::Relaxed);
    // lints (rustc's deny-by-default ones are errors; warn-level ones are printed)
    relax_types::lint::enable();
    crate::layout::set_root_crate(root);
    let mut own = vec![false; u.prog.crates.len()];
    for &k in crates {
        own[k as usize] = true;
        u.prog.crates[k as usize].validate = true;
    }
    u.prog.own_crates = own.clone();
    // the crates whose verdicts are reused (check_reuse.rs) are left out of every per-crate pass:
    // `fresh` / `fresh_crates` are the others; `own` stays the whole check's (the cross-crate
    // checks, the lint scopes)
    let fresh: Vec<bool> = (0..own.len()).map(|k| own[k] && !resident.as_ref().is_some_and(|b| b.crates[k].cached_entries.is_some()) && !reuse.as_ref().is_some_and(|r| r.is_hit(k as u32))).collect();
    let fresh_crates: Vec<u32> = crates.iter().copied().filter(|&k| fresh[k as usize]).collect();
    if let Some(b) = resident.as_deref_mut() {
        b.reset_check_pass_state(u, &fresh, &fresh_crates);
        if u.prog.sim_diags.is_none() && fresh_crates.iter().all(|&k| b.crates[k as usize].clean_imports) {
            u.prog.sim_diags = Some(Vec::new());
        }
        if u.prog.sim_diags.is_none() { u.prog.run_import_sim(&fresh); }
        if let Some(diags) = &mut u.prog.sim_diags {
            diags.retain(|d| fresh[u.prog.file_crate[d.file as usize] as usize]);
            for &k in &fresh_crates {
                b.crates[k as usize].clean_imports = !diags.iter().any(|d| u.prog.file_crate[d.file as usize] == k);
            }
        }
    }
    let (own_all, own) = (own, &fresh);
    let effects = relax_front::item_hints::has_effects(&u.prog);
    let contracts = relax_front::item_hints::has_contracts(&u.prog);
    ph.mark("reset and import simulation");
    let demand = (effects || contracts).then(|| relax_types::effects::Demand::of(&u.prog));
    ph.mark("effect directives");
    let t_rsim0 = std::time::Instant::now();
    // the imports that never bind in rustc (each one's error is its report): no unused imports
    let (mut erroneous_imports, strict): (Vec<usize>, Vec<String>) = u.prog.strict_import_errors(&own).into_iter().unzip();
    errors.extend(staged(Stage::new(Phase::Resolve, 1), strict));
    errors.extend(staged(Stage::new(Phase::Resolve, 1), relax_types::lint::import_resolution_diags(&mut u.prog, &own)));
    let d_rsim = t_rsim0.elapsed();
    let t_sigs0 = std::time::Instant::now();
    // the stored verdicts (check_bodies.rs), an app check's with the store: the item verdicts that
    // stand replace their definitions' checks, the bodies' are opened while the item lints run
    let mut bodies = reuse.as_deref_mut().filter(|_| !compile).map(|r| crate::check_bodies::Bodies::load(r, &u.prog, &u.tcx, &fresh_crates));
    let items = match (bodies.as_mut(), reuse.as_deref()) {
        (Some(b), Some(r)) => crate::check_bodies::ItemPhase::begin(b, r, &u.prog),
        _ if resident.is_some() => {
            let b = resident.as_deref().unwrap();
            crate::check_bodies::ItemPhase::from_verdicts(&u.prog, fresh_crates.iter().map(|&k|
                (k, b.crates[k as usize].item_facts.as_ref(), true)), |d| b.crates[d.krate as usize].file_digests.get(&d.file)
                    .is_none_or(|dg| dg.digest.hole_owner(d.item) != d.item.0))
        }
        _ => crate::check_bodies::ItemPhase::none(&u.prog),
    };
    // a check's body owners are its own definitions', as they are (a compile's ask their
    // signatures: below)
    let ranges = CrateDefRanges::new(&u.prog);
    let plain_owners = |prog: &Program| -> Vec<_> {
        ranges.selected(prog, |k| own[k]).filter_map(|d| crate::borrowck::body::CheckedBody::item(prog, d))
            .map(|owner| (owner, true)).collect()
    };
    let defs_at_owners = u.prog.defs.len();
    let owners: Option<Vec<_>> = (!compile).then(|| plain_owners(&u.prog));
    let mut replay = Vec::new();
    // the compiled binaries: `makepad test`'s subjects are each a test binary (cargo builds every
    // target separately); a check's are its bin crates
    let binaries: Vec<u32> = crates.iter().copied().filter(|&k| subjects_mode() != 0 || u.prog.crates[k as usize].is_bin).collect();
    let entry = (u.prog.crates[root as usize].is_bin && !u.prog.crates[root as usize].harness && subjects_mode() != 2).then_some(root);
    let whole = |prog: &Program| WholeCrates { own, all: &own_all, binaries: &binaries, entry, ranges: &ranges,
        attr_masks: reuse.as_deref().and_then(|r| r.attr_masks(prog)) };
    let judged_files = resident.as_ref().filter(|b| !b.dirty_files.is_empty() && fresh_crates.iter()
        .all(|&k| b.crates[k as usize].item_facts.is_some() && b.crates[k as usize].clean_imports))
        .map(|b| b.dirty_files.clone());
    // (an edit of bodies alone, none of which holds an item, after a check whose crate-level checks
    // found nothing: the whole-program ones are not asked again)
    let skip_whole = judged_files.is_some() && resident.as_deref().is_some_and(|b| !b.iface_changed && b.level_clean && !b.items_added
        && !b.dirty_defs.is_empty() && !u.prog.block_owner.iter().any(|(_, d)| b.dirty_defs.contains(d)));
    let check_level = |prog: &Program, tcx: &Tcx, st: &mut StepTimes| match &judged_files {
        Some(files) => crate_level(prog, tcx, relax_front::program::Judged::files(own, files), (!skip_whole).then(|| whole(prog)), false, st),
        None => crate_level_errors(prog, tcx, whole(prog), false, st),
    };
    let mut crate_found = None;
    // a resident check's fresh crates: the file lints of every file, or of the files a body edit
    // changed (`LintJobs`), the others' kept
    let mut lint_jobs = resident.as_deref_mut().map(|b| { let mut j = b.lint_jobs(&u.prog, &fresh_crates); b.plan_items(&u.prog, &mut j); j });
    let mut lint_runs = None;
    // every checked definition's signature, on RELAX_JOBS threads (queries over the shared
    // context); errors in definition order
    {
        let check_times = std::env::var_os("RELAX_CHECK_TIMES").is_some();
        let defs: Vec<crate::program::DefId> = ranges.selected(&u.prog, |k| own[k]).filter(|&d| !items.skips(&u.prog, d)).collect();
        let (prog, tcx) = (&u.prog, &u.tcx);
        let signature = |prog: &crate::program::Program, tcx: &crate::tcx::Tcx, d: crate::program::DefId| items.check(prog, d, |e: &Vec<String>| e.is_empty(), || item_signature(prog, tcx, d));
        // the item lint passes meanwhile, on a thread of their own: they report lints only (no
        // error of the check's), and the lints are ordered when printed (check_order.rs)
        let first = std::thread::scope(|sc| {
            // and the crate-level checks, which read what collection made too
            let crate_checks = std::thread::Builder::new().name("run-check-crates".into()).stack_size(256 << 20).spawn_scoped(sc, || {
                let _z = crate::zone_alloc::compiler_thread();
                check_level(prog, tcx, &mut StepTimes::new("item_checks"))
            }).expect("check crates");
            let lint_jobs = &lint_jobs;
            let lints = std::thread::Builder::new().name("run-check-lints".into()).stack_size(256 << 20).spawn_scoped(sc, move || {
                let _z = crate::zone_alloc::compiler_thread();
                let t0 = std::time::Instant::now();
                let mut st = StepTimes::new("beside the signatures");
                let runs = match lint_jobs {
                    None => { relax_types::lint_pass::check_items(prog, tcx, own); None }
                    Some(j) => Some((run_item_lints(prog, tcx, &j.full, None, None), run_item_lints(prog, tcx, &j.inc, Some(&j.files), Some(&j.rerun)))),
                };
                st.mark("lint_pass::check_items");
                if check_times { stderr_line!("relax check: lint_pass::check_items {:.2} s (beside the signatures)", t0.elapsed().as_secs_f64()); }
                runs
            }).expect("check lints");
            // and the stored body verdicts opened beside both: they read what collection made, no
            // item's check
            let opened = match (bodies.as_mut(), reuse.as_deref(), owners.as_ref()) {
                (Some(b), Some(r), Some(fns)) => Some(std::thread::Builder::new().name("run-check-verdicts".into()).stack_size(256 << 20).spawn_scoped(sc, move || {
                    let _z = crate::zone_alloc::compiler_thread();
                    b.open_bodies(r, prog, tcx, fns)
                }).expect("check verdicts")),
                _ => None,
            };
            let first = def_round(prog, tcx, &defs, "the signature", &signature);
            if let Some(opened) = opened { replay = opened.join().unwrap_or_else(|p| std::panic::resume_unwind(p)); }
            lint_runs = lints.join().unwrap_or_else(|p| std::panic::resume_unwind(p));
            crate_found = Some(crate_checks.join().unwrap_or_else(|p| std::panic::resume_unwind(p)));
            first
        });
        for e in settled_defs(u, &defs, "the signature", first, &signature) {
            errors.extend(staged(Stage::new(Phase::Wf, 0), e.unwrap_or_else(|failed| vec![failed])));
        }
    }
    // (a resident check's item lints: kept by file, and reported from what is kept)
    if let (Some(b), Some(jobs), Some((full, inc))) = (resident.as_deref_mut(), lint_jobs.as_mut(), lint_runs) {
        let again = b.store_item_lints(&u.prog, jobs, full, inc);
        if !again.is_empty() {
            // (a changed file's item said something in another file: those crates whole again)
            let run = run_item_lints(&u.prog, &u.tcx, &again, None, None);
            b.store_item_lints(&u.prog, &LintJobs { full: again.clone(), ..Default::default() }, run, ItemLintRun::default());
            // (their file lints were made anew: their lint attributes and gates run whole too)
            jobs.promote(&u.prog, &again);
        }
        b.replay_item_lints(&u.prog, &fresh_crates);
    }
    let d_sigs = t_sigs0.elapsed();
    ph.mark("signatures, item lints, crate level");
    let t_items0 = std::time::Instant::now();
    let mut st = StepTimes::new("item_checks");
    // (found beside the signatures; again if a signature loaded a file that brought definitions)
    let (crate_level, refused_imports) = crate_found.filter(|_| u.prog.defs.len() == defs_at_owners)
        .unwrap_or_else(|| check_level(&u.prog, &u.tcx, &mut st));
    if let Some(b) = resident.as_deref_mut() { b.level_clean = crate_level.is_empty(); }
    errors.extend(crate_level);
    erroneous_imports.extend(refused_imports);
    let level_errors = match (resident.as_deref_mut(), lint_jobs.as_ref()) {
        (Some(b), Some(jobs)) => b.lint_levels(&u.prog, jobs),
        _ => relax_types::lint_levels::check(&u.prog, &own),
    };
    errors.extend(staged(Stage::new(Phase::Early, 2), level_errors)); st.mark("lint_levels");
    relax_types::lint_dead::reset();
    let d_items = t_items0.elapsed();
    let t_wf0 = std::time::Instant::now();
    // item well-formedness (rustc wfcheck): after the signatures, and only when they are sound -- an
    // item with an unresolved or ill-counted type has no well-formedness to speak of (the lints
    // it reports: those between `wf_reports`, check_reuse.rs WF)
    let wf_ran = errors.is_empty();
    let wf_lo = relax_types::lint::reported_len();
    if wf_ran {
        let defs: Vec<crate::program::DefId> = ranges.selected(&u.prog, |k| own[k]).filter(|&d| !items.skips(&u.prog, d)).collect();
        let (prog, tcx) = (&u.prog, &u.tcx);
        let well_formed = |prog: &crate::program::Program, tcx: &crate::tcx::Tcx, d: crate::program::DefId| items.check(prog, d, |v: &(Vec<String>, Vec<String>)| v.0.is_empty() && v.1.is_empty(), || item_well_formed(prog, tcx, d));
        let first = def_round(prog, tcx, &defs, "the well-formedness", &well_formed);
        for e in settled_defs(u, &defs, "the well-formedness", first, &well_formed) {
            let e = e.unwrap_or_else(|failed| (vec![failed], Vec::new()));
            errors.extend(staged(Stage::new(Phase::Wf, 0), e.0));
            errors.extend(staged(Stage::new(Phase::Late, crate::check_order::LATE_PRIVACY), e.1));
        }
        if errors.is_empty() && subjects_mode() != 2 {
            if let Some(main) = crate::run::find_main(&u.prog, root) {
                if relax_types::wfcheck::obligations::is_entry_main(&u.prog, main) { errors.extend(staged(Stage::new(Phase::Wf, 0), relax_types::wfcheck::obligations::check_main(&u.prog, &u.tcx, main))); }
            }
        }
    }
    let wf_reports = wf_lo..relax_types::lint::reported_len();
    // the crates with replayed item checks; each recorded crate's verdict, made or compared (one
    // that waits for the well-formedness checks that did not run makes none)
    let replayed_items: Vec<u32> = items.replayed().collect();
    let stood = items.stood();
    if let Some(b) = bodies.as_mut() {
        errors.extend(items.end(b, &u.prog, wf_ran).into_iter().map(|e| (Stage::new(Phase::Post, 0), e)));
    }
    else if let Some(b) = resident.as_deref_mut() {
        for (k, f) in items.verdicts(&u.prog, wf_ran && errors.is_empty(), &own_all) { b.crates[k].item_facts = f; }
    }
    let d_wf = t_wf0.elapsed();
    ph.mark("item checks and well-formedness");
    let options = &u.prog.session.clone().options;
    crate::borrowck::lazy::disable_gandalf();
    if options.borrowck_all != crate::options::BorrowckAll::Default {
        let n = crate::borrowck::check_all(&u.prog, &u.tcx, options.borrowck_all == crate::options::BorrowckAll::Std);
        return (if n == 0 { 0 } else { 1 }, Vec::new(), Vec::new());
    }
    // MIR borrowck pipeline harness (docs: relax_types::mir::build::driver_borrowck).
    if let Some(mode) = std::env::var_os("RELAX_MIR_BORROWCK_ALL") {
        let errors = relax_types::mir::build::driver_borrowck::borrowck_all(&u.prog, &u.tcx, mode == "std");
        return (if errors == 0 { 0 } else { 1 }, Vec::new(), Vec::new());
    }
    // MIR construction harness (docs: relax_types::mir::build::driver): build + validate every body.
    if let Some(mode) = std::env::var_os("RELAX_MIR_BUILD_ALL") {
        let failures = relax_types::mir::build::driver::build_all(&u.prog, &u.tcx, mode == "std");
        return (if failures == 0 { 0 } else { 1 }, Vec::new(), Vec::new());
    }
    // (the check's borrow errors are printed with its other diagnostics, in rustc's order)
    let borrow_events = crate::gandalf_out::Collector::start();
    let mut borrow_diagnostics = Vec::new();
    let up: *mut Unit = u;
    // the app check needs no seeds: no signature is asked here (each costs a query; a large app's
    // 9,200 took 3.4 s on one thread), the body's own args are used as they are (`owners`)
    let mut fns = match owners {
        // (a file the item checks loaded brought definitions: listed again)
        Some(_) if u.prog.defs.len() != defs_at_owners => plain_owners(&u.prog),
        listed => listed.unwrap_or_default(),
    };
    // the checked crates' definitions only (the program's other bodies are never looked at)
    for owner in compile.then(|| ranges.selected(&u.prog, |k| own[k])).into_iter().flatten().filter_map(|d| crate::borrowck::body::CheckedBody::item(&u.prog, d)) {
        let d = u.prog.def(owner.owner);
        let in_trait = u.prog.def(d.parent).kind == DefKind::Trait;
        let generic = u.tcx.fn_sig(&u.prog, owner.owner).map_or(true, |s| s.n_generics > 0);
        // a fn whose where-clauses on concrete types cannot hold (`where &'a mut (): Clone`) is
        // type-checked but never compiled (rustc: impossible predicates are not codegened)
        // (only selftest compiles: the app check needs no such filter)
        let impossible = if generic || in_trait || !compile { false } else {
            let infcx = relax_types::infer::InferCtxt::new(&u.tcx, crate::tcx::TypingMode::PostAnalysis, crate::tcx::TypingEnv::fully_monomorphized(&u.prog).limit);

            u.tcx.clauses_of(&u.prog, owner.owner).into_iter().any(|predicate| {
                !infcx.evaluate_obligation(&u.prog, Goal { param_env: ParamEnvId::EMPTY, predicate }).may_apply()
            })
        };
        // a provided crate's fns are built by rustc into the loader: JIT code reaches its listed
        // ops through their shims, and an unlisted fn is compiled from source only when a body
        // reaches it -- that body's compile covers it (#[relax_api]); compiling every unlisted fn
        // here would report what never runs on the JIT side
        let provided = u.provided.iter().any(|(k, _)| *k == d.krate);
        fns.push((owner, generic || in_trait || impossible || provided));
    }
    let n_own = fns.len();
    ph.mark("owner list");
    // (every body: `makepad test`'s check prints the subjects' warnings, and those that rest on
    // every body -- dead code, unused imports, expectations -- need each one walked; a check of
    // unchanged subjects is stored whole, run.rs check_test_subjects)
    let t_owners = t_check.elapsed();
    if std::env::var_os("RELAX_CHECK_TIMES").is_some() {
        stderr_line!("relax check: owners breakdown: rsim {:.2} s, sigs {:.2} s, item_checks {:.2} s, wfcheck {:.2} s", d_rsim.as_secs_f64(), d_sigs.as_secs_f64(), d_items.as_secs_f64(), d_wf.as_secs_f64());
    }
    // typeck-audit 1.27: anonymous constants outside bodies are body owners of their own (typed
    // and checked on RELAX_JOBS threads; their results, and the evaluations, in order)
    // (a resident check's: kept from the last, unless an interface changed or a body added items)
    let mut anons: Vec<crate::program::DefId> = Vec::new();
    for &k in &fresh_crates {
        let (prog, tcx) = (&u.prog, &u.tcx);
        let typed = |d: &DefId| prog.def_node(*d).is_some_and(|(f, n)| matches!(n, relax_front::def_collector::NodeId::AnonConst(_))
            && prog.is_current_version(f)) && tcx.const_ty(prog, *d).is_some();
        let kept = resident.as_deref().filter(|b| !b.iface_changed && !b.items_added)
            .and_then(|b| b.crates[k as usize].signature_anons.clone()).filter(|list| list.iter().all(typed));
        #[cfg(test)]
        if let Some(list) = &kept { assert_eq!(list, &crate::borrowck::body::signature_anon_consts(prog, tcx, k), "kept signature constants"); }
        let list = kept.unwrap_or_else(|| crate::borrowck::body::signature_anon_consts(prog, tcx, k));
        anons.extend_from_slice(&list);
        if let Some(b) = resident.as_deref_mut() { b.crates[k as usize].signature_anons = Some(list); }
    }
    let check_anon = |prog: &crate::program::Program, tcx: &crate::tcx::Tcx, anon: crate::program::DefId| {
        let body = tcx.typeck(prog, anon);
        let errs = body.errors.to_vec();
        let mut diags = Vec::new();
        if errs.is_empty() {
            relax_types::lint::check_literals(prog, tcx, &body);
            relax_types::lint_pass::check_body(prog, tcx, &body);
        }
        // rustc check_consts: an anonymous constant is a const context of its own
        if errs.is_empty() && crate::borrowck::enabled(options) {
            if let Some((_, relax_front::def_collector::NodeId::AnonConst(expr))) = prog.def_node(anon) {
                let state = crate::tcx::EvalState::new();
                let cx = crate::tcx::EvalCx::new(prog, tcx, crate::tcx::TypingEnv::fully_monomorphized(prog), &state);
                let errs = crate::borrowck::check_anon_const(&cx, prog, tcx, &body, expr);
                if !errs.is_empty() {
                    diags.extend(crate::borrowck::lazy::report_checked(prog, 0, tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst), anon, &body.args, errs, crate::borrowck::event::Origin::Check).iter().map(|e| e.error.to_diagnostic()));
                }
            }
        }
        (errs, diags)
    };
    let first = def_round(&u.prog, &u.tcx, &anons, "the constant", &check_anon);
    for (&anon, r) in anons.iter().zip(settled_defs(u, &anons, "the constant", first, &check_anon)) {
        match r {
            Ok((e, diags)) => {
                let e_ok = e.is_empty() && diags.is_empty();
                borrow_diagnostics.extend(diags);
                // rustc evaluates every array length / const argument written in a signature (used
                // or not): one that fails is reported there (E0080)
                if e_ok && u.tcx.generic_indices_of(&u.prog, anon).types_consts.is_empty() && !matches!(u.prog.def(u.prog.def(anon).parent).kind, DefKind::Trait | DefKind::TypeAlias) {
                    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
                    let evaluated = settled_def(up, anon, "the constant", || { let _ = u.tcx.const_eval_resolve(&u.prog, env, anon, &[]); });
                    if let Err(failed) = evaluated { errors.push((Stage::of(Phase::Typeck, 0, anon), failed)); }
                }
                errors.extend(staged(Stage::of(Phase::Typeck, 0, anon), e))
            }
            Err(failed) => errors.push((Stage::of(Phase::Typeck, 0, anon), failed)),
        }
    }
    ph.mark("signature anon consts");
    // every body owner type- and borrow-checked on RELAX_JOBS threads: typeck and the borrow
    // checker are queries over the shared program and type context (as the run's typeck-ahead
    // workers use them); results are merged in owner order
    struct Outcome { errors: Vec<(Stage, String)>, diags: Vec<crate::diag::Diagnostic>, seed: Option<crate::program::DefId>, needs_load: bool, unchecked: bool, cost: Option<Box<BodyCost>> }
    // body verdicts (check_bodies.rs): a fresh crate's body whose stored verdict stands is
    // replayed, not checked (Verify mode compares them instead): `replay`, opened above
    // (the owners replayed as the body round starts: a second round may check some after all)
    let mut replayed_set: std::collections::HashSet<crate::program::DefId> = bodies.as_ref().map_or_else(Default::default, |b| b.replayed().clone());
    // (the replayed owners whose parse can do more than build their body's tree: parsed)
    let mut expand_set: std::collections::HashSet<crate::program::DefId> = bodies.as_ref().map_or_else(Default::default, |b| b.needs_expand().clone());
    let mut resident_keys = HashMap::new();
    // (a resident check that changed bodies alone: the stored owners of the files it did not
    // change stand as they are, replayed together from their crate's `BodyAgg` -- none is opened,
    // parsed or published on its own; `implicit` by owner index, `explicit` the crates' others)
    let mut implicit = vec![false; fns.len()];
    let mut explicit: HashMap<u32, HashSet<DefId>> = HashMap::new();
    if let Some(b) = resident.as_deref_mut() {
        // (an owner an edit of bodies removed, an item inside another's body: its stored facts
        // publish nothing more, together or alone)
        for &k in &fresh_crates {
            let c = &mut b.crates[k as usize];
            let dead: Vec<DefId> = c.bodies.keys().copied().filter(|&d| !u.prog.is_live_def(d)).collect();
            for d in dead {
                if let Some(old) = c.bodies.remove(&d) {
                    if let Some(a) = c.agg.as_mut() { a.sub(d, &old.facts); }
                }
            }
        }
        if !compile && bodies.is_none() && !b.iface_changed {
            for &k in &fresh_crates {
                if b.crates[k as usize].agg.is_some() { explicit.insert(k, HashSet::new()); }
            }
        }
        let places = std::cell::OnceCell::new();
        for (i, (owner, _)) in fns.iter().enumerate() {
            let d = owner.owner;
            let def = u.prog.def(d);
            if let Some(published) = explicit.get_mut(&def.krate) {
                let c = &b.crates[def.krate as usize];
                if !b.dirty_files.contains(&def.file) && c.bodies.get(&d).is_some_and(|old| old.file == def.file)
                    && c.agg.as_ref().is_some_and(|a| a.refs.stands(d)) {
                    implicit[i] = true;
                    replayed_set.insert(d);
                    continue;
                }
                published.insert(d);
            }
            let (key, expand) = b.open_body(&u.prog, d, &places);
            resident_keys.insert(d, (key, expand));
            let c = &b.crates[u.prog.def(d).krate as usize];
            if let Some(f) = c.bodies.get(&d).filter(|old| old.key == key).and_then(|old| old.facts.clone().placed(&u.prog, d)) {
                replayed_set.insert(d);
                if expand { expand_set.insert(d); }
                replay.push((d, f));
            }
        }
        b.bodies_checked = fns.len() - replayed_set.len();
        // (RELAX_CHECK_TIMES=ms: which owners a resident check checks, and by which key)
        if std::env::var_os("RELAX_CHECK_TIMES").as_deref() == Some("ms".as_ref()) && b.bodies_checked <= 64 {
            for (owner, _) in fns.iter().filter(|(o, _)| !replayed_set.contains(&o.owner)) {
                let d = owner.owner;
                let kind = match resident_keys.get(&d).map(|k| k.0) {
                    Some(ResidentBodyKey::Text(_)) => "text", Some(ResidentBodyKey::Initializer(_)) => "initializer",
                    Some(ResidentBodyKey::IfaceStable(_)) => "iface-stable", Some(ResidentBodyKey::FileVersion(_)) => "file version", None => "none",
                };
                let stored = b.crates[u.prog.def(d).krate as usize].bodies.contains_key(&d);
                stderr_line!("relax check: resident checks {} ({kind} key, {})", u.prog.def_path(d), if stored { "stored key differs" } else { "none stored" });
            }
        }
    }
    ph.mark("anon consts and body keys");
    let demand = demand.as_ref();
    let replayed = &replayed_set;
    let expand = &expand_set;
    // by crate: has bodies replayed, whose stored uses its import reports wait on (lint_imports::Judge)
    let mut replayed_crates = vec![false; u.prog.crates.len()];
    for &d in replayed { replayed_crates[u.prog.def(d).krate as usize] = true; }
    // (a crate with replayed item checks too: its import reports rest on their stored uses)
    for &c in &replayed_items { replayed_crates[c as usize] = true; }
    let jobs = check_jobs();
    let upn = up as usize;
    // `replay`: an owner with a stored verdict standing is replayed (not in a second round)
    let check_one = move |owner: &crate::borrowck::body::CheckedBody, generic: bool, replay: bool| -> Outcome {
        let uu = unsafe { &*(upn as *const Unit) };
        let (prog, tcx) = (&uu.prog, &uu.tcx);
        let d = owner.owner;
        if check_trace() { stderr_line!("relax check: body {}", prog.def_path(d)); }
        let mut out = Outcome { errors: Vec::new(), diags: Vec::new(), seed: None, needs_load: false, unchecked: false, cost: None };
        if timed { BODY_LOCAL.set([0; BODY_STEPS.len()]); BODY_TIMED.set(true); }
        // (work that unwound with no result is asked again in there, until it has an answer)
        let r = def_work(|said| def_ice(prog, d, "the body", said), || {
            // a stored verdict stands: the body is parsed and its macros expanded as its check
            // would (the late inputs and the expansion records the crate passes read), not
            // checked; one whose text calls no macro and defines no item is not parsed either
            // (its parse would read, record and define nothing: items.rs may_expand)
            if replay && replayed.contains(&d) {
                if expand.contains(&d) {
                    relax_types::body_facts::with_owner(prog, d, || { let def = prog.def(d); let _ = prog.fn_body(def.file, def.item); });
                }
                return (Vec::new(), Vec::new());
            }
            #[cfg(test)]
            forced_body_unwind(prog, d);
            let (errors, events) = relax_types::body_facts::with_owner(prog, d, || body_errors(prog, tcx, options, owner, generic, true, demand));
            (errors, events.iter().map(|ev| ev.error.to_diagnostic()).collect())
        });
        if timed {
            BODY_TIMED.set(false);
            if !(replay && replayed.contains(&d)) { out.cost = Some(Box::new(BodyCost { def: d, steps: BODY_LOCAL.get(), eval: 0 })); }
        }
        match r {
            DefWork::Done((errs, diags)) => {
                if errs.is_empty() && owner.kind == crate::borrowck::body::BodyKind::Function && !generic {
                    out.seed = Some(d);
                }
                out.errors = errs;
                out.diags = diags;
            }
            // a module the check did not load (another crate's skipped file): no answer yet,
            // checked again once every file is loaded
            DefWork::NeedsLoad => { out.needs_load = true; out.unchecked = true; }
            DefWork::Failed(e) => out.errors.push((Stage::of(Phase::Typeck, 0, d), e)),
        }
        // an error may be a name in a file the app check left unloaded: settled with all loaded
        if !out.errors.is_empty() { out.needs_load = true; }
        out
    };
    // the cache files' pages the load touched (the front's arrays: sources, tokens, the ASTs of
    // every crate) leave the check's resident set: they are read-only file pages, and the ones a
    // body reads again come back from the page cache (a minor fault)
    let large_pass = resident.as_ref().is_none_or(|b| b.bodies_checked >= CHECK_WAVE_BODIES);
    if large_pass { crate::pack::release_resident(); }
    relax_types::body_facts::begin(&fresh);
    relax_types::body_facts::open();
    for (d, f) in replay { relax_types::body_facts::replay(&u.prog, d, f); }
    let t_par = t_check.elapsed();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut outcomes: Vec<(usize, Outcome)> = Vec::new();
    // the constants and statics eval_items will evaluate are interpreted beside the bodies, each
    // as soon as its own check is clean (eval_items evaluates only those), and checked first: one
    // initializer can take longer than all the others (a large table), and after the bodies it
    // was the check's whole wait. A check that loaded every file of the program only: what the
    // interpreter finds does not depend on what is loaded then
    let early = !compile && unsafe { (&*up).prog.skipped_files.is_empty() };
    let early_eval = |prog: &Program, owner: &crate::borrowck::body::CheckedBody| {
        let d = owner.owner;
        early && interpreted_ahead(prog, unsafe { &(&*(upn as *const Unit)).tcx }, d) && fresh[prog.def(d).krate as usize] && !stood.holds(prog, d, replayed)
    };
    let (mut order, rest): (Vec<usize>, Vec<usize>) = (0..fns.len()).filter(|&i| !implicit[i]).partition(|&i| early_eval(unsafe { &(*up).prog }, &fns[i].0));
    let first_evals = order.len();
    order.extend(rest);
    let interpreted = relax_session::sync::Mutex::new(Vec::new());
    // a crate's stored type checks go with its last body (release_checked_bodies): everything after
    // the bodies reads their facts, and a workspace check held every crate's to its end. Not where
    // something compiles or collects from them afterwards.
    let release = (resident.is_none() && !compile && subjects_mode() == 0 && !options.post_mono).then(|| CrateRelease::new(&u.prog, &ranges, fns.iter().map(|f| f.0.owner)));
    let recomputed = crate::query::RECOMPUTED_VALUES.load(std::sync::atomic::Ordering::Relaxed);
    // The bodies go in waves that end with a crate (`check_waves`) where the crates' stored checks
    // are released as they finish: between two waves no thread is inside the type context, so
    // what the finished crates left in it that only grows (the solver cache past its cap, with the
    // selections and memos derived from it) is dropped, and each wave's workers end with it,
    // handing their allocator chunks and scratch frames back. A workspace check's resident set
    // then stays level across its crates instead of growing with every one. A check that keeps
    // the bodies (a compile, subjects) is one wave.
    let (wave_bodies, solver_cap) = (CHECK_WAVE_BODIES, check_solver_cap_bytes());
    #[cfg(test)]
    let (wave_bodies, solver_cap) = CHECK_WAVE_TEST.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or((wave_bodies, solver_cap));
    let waves = if release.is_some() || (resident.is_some() && large_pass) {
        let prog = unsafe { &(*up).prog };
        check_waves(order.len(), first_evals, wave_bodies, |k| prog.def(fns[order[k]].0.owner).krate)
    } else {
        vec![(0, order.len())]
    };
    for s in &CHECK_WAVES { s.store(0, std::sync::atomic::Ordering::Relaxed); }
    CHECK_WAVES[0].store(waves.len() as u64, std::sync::atomic::Ordering::Relaxed);
    let single_wave = waves.len() == 1;
    for (wave, &(from, to)) in waves.iter().enumerate() {
        next.store(from, std::sync::atomic::Ordering::Relaxed);
        let results = relax_session::sync::Mutex::new(Vec::with_capacity(to - from));
        let (fns, next, results, check_one, release) = (&fns, &next, &results, &check_one, &release);
        let (order, interpreted) = (&order, &interpreted);
        std::thread::scope(|sc| {
            for w in 0..jobs.min(to - from).max(1) {
                std::thread::Builder::new().name(format!("run-check-ty-{}", w)).stack_size(256 << 20).spawn_scoped(sc, move || { let _z = crate::zone_alloc::compiler_thread();
                    let mut local = Vec::new();
                    loop {
                        let k = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if k >= to { break; }
                        let i = order[k];
                        let (owner, generic) = &fns[i];
                        let mut outcome = check_one(owner, *generic, true);
                        if k < first_evals && outcome.errors.is_empty() && outcome.diags.is_empty() && !outcome.needs_load {
                            let uu = unsafe { &*(upn as *const Unit) };
                            let t0 = timed.then(relax_session::clock::cpu_ns);
                            if let Some(checked) = interpret_ahead(&uu.prog, &uu.tcx, owner.owner) {
                                interpreted.lock().unwrap().push((owner.owner, checked));
                            }
                            if let (Some(t0), Some(cost)) = (t0, &mut outcome.cost) { cost.eval = relax_session::clock::cpu_ns() - t0; }
                        }
                        local.push((i, outcome));
                        if let Some(release) = release {
                            let uu = unsafe { &*(upn as *const Unit) };
                            release.body_checked(&uu.prog, &uu.tcx, owner.owner);
                        }
                        // return the allocator's free pages as the check goes (a large app held 4.6 GB);
                        // pack::release_resident() runs at quiescent barriers (and every 20,000 bodies on a single-wave run)
                        if k % CHECK_TRIM_EVERY == CHECK_TRIM_EVERY - 1 { crate::memstat::trim(); }
                        if large_pass && single_wave && k % 20_000 == 19_999 { crate::pack::release_resident(); }
                    }
                    results.lock().unwrap().extend(local);
                    // (the thread ends: its scratch frame goes, and its chunks with its guard)
                    relax_types::tcx::trim_thread_scratch();
                }).expect("check worker");
            }
        });
        outcomes.extend(results.lock().unwrap().drain(..));
        if wave + 1 < waves.len() {
            // every worker of the wave is gone: this thread alone holds the type context
            use std::sync::atomic::Ordering::Relaxed;
            let tcx = unsafe { &mut (*up).tcx };
            CHECK_WAVES[3].fetch_max(tcx.solver_load().0 as u64, Relaxed);
            let (entries, values) = tcx.check_wave_checkpoint(solver_cap);
            if entries != 0 || values != 0 {
                CHECK_WAVES[1].fetch_add(1, Relaxed);
                CHECK_WAVES[2].fetch_add(entries as u64, Relaxed);
                tcx.retire_extra_memos();
            }
            crate::memstat::trim();
            crate::pack::release_resident();
        }
    }
    // (eval_items takes them; it interprets the ones left)
    for (d, checked) in interpreted.into_inner().unwrap_or_else(|e| e.into_inner()) { unsafe { (*up).interp_ahead.insert(d, checked); } }
    if std::env::var_os("RELAX_CHECK_TIMES").is_some() {
        let w = |k: usize| CHECK_WAVES[k].load(std::sync::atomic::Ordering::Relaxed);
        stderr_line!("relax check: owners {:.2} s, anon consts {:.2} s, bodies {:.2} s ({} jobs; {} waves, {} checkpoints dropped {} solver entries, at most {} held)", t_owners.as_secs_f64(), (t_par - t_owners).as_secs_f64(), (t_check.elapsed() - t_par).as_secs_f64(), jobs, w(0), w(1), w(2), w(3));
    }
    body_times_report();
    ph.mark("bodies");
    outcomes.sort_unstable_by_key(|(i, _)| *i);
    // owners that failed or met an unloaded module: every skipped file loaded, checked again
    // (only when some other crate's file is still skipped: else the first answer stands)
    let skipped_left = unsafe { !(&*up).prog.skipped_files.is_empty() };
    if skipped_left && outcomes.iter().any(|(_, o)| o.needs_load) {
        let t_skip = std::time::Instant::now();
        unsafe { jit::load_all_skipped(up) };
        if std::env::var_os("RELAX_CHECK_TIMES").is_some() {
            stderr_line!("relax check: load_all_skipped {:.2} s", t_skip.elapsed().as_secs_f64());
        }
    }
    let retry_idxs: Vec<usize> = outcomes.iter().enumerate()
        .filter(|(_, (_, o))| skipped_left && o.needs_load)
        .map(|(idx, _)| idx)
        .collect();
    // the owners whose verdicts are not stored: a check that failed, met a skipped file or was
    // asked again
    let mut unclean: std::collections::HashSet<crate::program::DefId> = retry_idxs.iter().map(|&idx| fns[outcomes[idx].0].0.owner).collect();
    if !retry_idxs.is_empty() {
        let t_retry = std::time::Instant::now();
        let retried = par_map(&retry_idxs, jobs, |&idx| {
            let fi = outcomes[idx].0;
            let (owner, generic) = &fns[fi];
            check_one(owner, *generic, true)
        });
        for (idx, new_o) in retry_idxs.iter().copied().zip(retried) {
            outcomes[idx].1 = new_o;
        }
        if std::env::var_os("RELAX_CHECK_TIMES").is_some() {
            stderr_line!("relax check: retried {} bodies in {:.2} s", retry_idxs.len(), t_retry.elapsed().as_secs_f64());
        }
    }
    let mut seeds = Vec::new();
    if let Some(release) = release.as_ref().filter(|_| options.verbose) {
        // (checked again: a pass asked for a released body, which costs its check once more)
        eprintln!("relax check: released {} checked bodies as their crates finished, {} checked again", release.released(),
            crate::query::RECOMPUTED_VALUES.load(std::sync::atomic::Ordering::Relaxed) - recomputed);
    }
    // rustc: an item whose body failed its checks (borrowck included) is tainted: it is never evaluated
    let mut tainted: std::collections::HashSet<crate::program::DefId> = std::collections::HashSet::new();
    for (i, mut o) in outcomes {
        // a body with no answer is no clean body
        if o.unchecked {
            let d = fns[i].0.owner;
            let e = def_ice(unsafe { &(*up).prog }, d, "the body", "it needs a file to be loaded and none is left");
            o.errors.push((Stage::of(Phase::Typeck, 0, d), e));
        }
        if !o.errors.is_empty() || !o.diags.is_empty() { tainted.insert(fns[i].0.owner); }
        if o.unchecked || !o.errors.is_empty() || !o.diags.is_empty() { unclean.insert(fns[i].0.owner); }
        errors.extend(o.errors);
        borrow_diagnostics.extend(o.diags);
        costs.extend(o.cost.map(|c| *c));
        if let Some(d) = o.seed { seeds.push((i, d)); }
    }
    // (an owner replayed together is a clean replayed body: a seed as its replay would be)
    seeds.extend(implicit.iter().enumerate().filter(|&(i, &on)| on && fns[i].0.kind == crate::borrowck::body::BodyKind::Function && !fns[i].1).map(|(i, _)| (i, fns[i].0.owner)));
    seeds.sort_unstable_by_key(|&(i, _)| i);
    let seeds: Vec<crate::program::DefId> = seeds.into_iter().map(|(_, d)| d).collect();
    let checked = seeds.len();
    if let Some(b) = bodies.as_ref().filter(|_| subjects_mode() == 0) {
        eprintln!("relax check: {} of {} bodies replayed from stored verdicts", b.stats.replayed, n_own);
        eprintln!("relax check: item checks of {} crates replayed from stored verdicts, {} verdicts verified", b.stats.items_replayed, b.stats.items_verified);
    }
    let mut st = StepTimes::new("after bodies:");
    st.mark("merge");
    // the anonymous constants inside the bodies are body owners of their own (rustc
    // par_body_owners: an array length or const argument in a body is typed by its own typeck,
    // which reports its errors): their type errors, and their late lints (rustc
    // visit_nested_body: a const argument `U::<300>` is a body of its own, its literal typed as
    // the parameter). A repeat count its owner typed was linted with the owner, but its errors as
    // a constant (`[0; n]` with `n` a local) are its own
    // (of the owners `of` takes; a replayed body's constants' facts are in its stored ones)
    // (`files`: by crate, the only files whose owners `of` takes: their constants alone looked at,
    // as `body_constants_in` finds them)
    let signature_anons: HashSet<DefId> = anons.iter().copied().collect();
    let body_anons = |of: &dyn Fn(crate::program::DefId) -> bool, files: Option<&HashMap<u32, Vec<u32>>>, errors: &mut Vec<(Stage, String)>, unclean: &mut std::collections::HashSet<crate::program::DefId>| {
        for &k in &fresh_crates {
            let uu = unsafe { &*up };
            let listed = match files.and_then(|f| f.get(&k)) {
                Some(files) => {
                    let mut listed = body_constants_in(&uu.prog, &uu.tcx, k, files, &signature_anons);
                    listed.retain(|x| of(x.1));
                    #[cfg(test)]
                    assert!(crate::borrowck::body::body_anon_consts(&uu.prog, &uu.tcx, k).into_iter().filter(|x| of(x.1)).eq(listed.iter().copied()),
                        "the body constants of the checked owners' files are the crate's that they hold");
                    listed
                }
                None => crate::borrowck::body::body_anon_consts(&uu.prog, &uu.tcx, k),
            };
            for (anon, owner, e) in listed {
                if !of(owner) { continue; }
                let errs = settled_def(up, anon, "the constant", || relax_types::body_facts::with_owner(&uu.prog, owner, || {
                    let outer = uu.tcx.typeck(&uu.prog, owner);
                    let owner_typed = outer.has_expr(e) && outer.expr_typed.get(outer.expr_ix(e));
                    let body = uu.tcx.typeck(&uu.prog, anon);
                    if !owner_typed && body.errors.is_empty() && outer.errors.is_empty() {
                        relax_types::lint::check_literals(&uu.prog, &uu.tcx, &body);
                        relax_types::lint_dead::collect_body(&uu.prog, &uu.tcx, &body);
                    }
                    body.errors.to_vec()
                })).unwrap_or_else(|failed| vec![failed]);
                if !errs.is_empty() { unclean.insert(owner); }
                // (a body-local constant by its owner: the same sort group, check_order::typeck_root,
                // and a definition the stored verdicts' crate lookup can name)
                errors.extend(staged(Stage::of(Phase::Typeck, 0, if anon.is_body_local() { owner } else { anon }), errs));
            }
        }
    };
    // (a crate whose owners were replayed together: the files of the ones checked)
    let mut checked_files: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&k, published) in &explicit {
        let mut files: Vec<u32> = published.iter().filter(|d| !replayed.contains(d)).map(|&d| u.prog.def(d).file).collect();
        files.sort_unstable();
        files.dedup();
        checked_files.insert(k, files);
    }
    body_anons(&|owner| !replayed.contains(&owner), Some(&checked_files), &mut errors, &mut unclean);
    relax_types::body_facts::close();
    let mut facts = relax_types::body_facts::take();
    if audit_effects() {
        if crate::diag::enabled() {
            for note in relax_types::effects::audit_diagnostics(&u.prog, &own_all) { crate::diag::emit(&note); }
        } else {
            for line in relax_types::effects::audit(&u.prog, &own_all) { stderr_line!("{line}"); }
        }
    }
    if audit_contracts() {
        let rows = if contracts { contract_audit(u, &own_all, &facts) } else { Vec::new() };
        for row in &rows {
            if crate::diag::enabled() { println!("{}", row.to_json()); } else { stderr_line!("{}", row.text()); }
        }
        if !crate::diag::enabled() {
            let proved = rows.iter().filter(|r| r.verdict == relax_types::contracts::Verdict::Proved).count();
            stderr_line!("relax contracts: {} functions, {proved} proved, {} usable by O3", rows.len(), rows.iter().filter(|r| r.o3.is_ok()).count());
        }
    }
    let mut verified_diags = crate::fxhash::HashMap::default();
    let mut record = |text: String, diag: crate::diag::Diagnostic| {
        if crate::diag::enabled() { return crate::diag::record(text, diag); }
        verified_diags.insert(text.clone(), diag);
        text
    };
    let checks_ready = errors.is_empty() && tainted.is_empty();
    if contracts && checks_ready {
        for (d, f) in &facts {
            let Some(summary) = &f.contracts else { continue };
            for diag in &summary.diagnostics {
                unclean.insert(*d);
                let mut line = format!("{}:{}:{}: {}: {}", diag.file, diag.line, diag.col, diag.code, diag.message);
                for note in &diag.notes { line.push_str(&format!("\nnote: {note}")); }
                if let Some(help) = &diag.suggestion { line.push_str(&format!("\nhelp: {}", help.message)); }
                errors.push((Stage::of(Phase::Post, 0, *d), record(line, diag.clone())));
            }
        }
        st.mark("contracts");
    }
    if effects && checks_ready {
        let mut summaries = crate::fxhash::HashMap::default();
        if let Some(bank) = resident.as_deref() {
            for c in &bank.crates {
                for (&d, b) in &c.bodies {
                    if let Some(summary) = b.facts.placed_effects(&u.prog, d) { summaries.insert(d, summary); }
                }
            }
        }
        if let Some(r) = reuse.as_deref_mut() {
            let hits: Vec<_> = crates.iter().copied().filter(|&k| r.is_hit(k)).collect();
            if !hits.is_empty() {
                summaries.extend(crate::check_bodies::reused_effects(r, &u.prog, &u.tcx, &hits));
            }
        }
        for (d, f) in &facts {
            if let Some(summary) = &f.effects { summaries.insert(*d, summary.clone()); }
        }
        // (a file loaded since brought definitions: read again)
        let again = demand.filter(|d| !d.stands(&u.prog)).map(|_| relax_types::effects::Demand::of(&u.prog));
        let demand = again.as_ref().or(demand).expect("a program with effects has a demand");
        if let Some(b) = resident.as_deref_mut().filter(|b| b.items_added) { b.searched = Searched::default(); }
        let mut searched = resident.as_deref_mut().map(|b| std::mem::take(&mut b.searched))
            .filter(|s| s.ranked == demand.ranked()).unwrap_or_else(|| Searched { ranked: demand.ranked().to_vec(), ..Default::default() });
        let violations = relax_types::effects::verify_with(&u.prog, &u.tcx, &own_all, summaries, demand, &mut |defs, make| {
            let missing: Vec<DefId> = defs.iter().copied().filter(|d| !searched.made.contains_key(d)).collect();
            // (one a worker could not make -- it wants a file, or it fails -- is made here)
            let made = def_round(&u.prog, &u.tcx, &missing, "the effects", &|_: &Program, _: &Tcx, d| make(d)).into_iter().zip(&missing)
                .map(|(w, &d)| (d, if let DefWork::Done(s) = w { s } else { make(d) }));
            let mut made: HashMap<_, _> = made.collect();
            defs.iter().map(|d| {
                let Some(s) = made.remove(d) else { return searched.made[d].clone() };
                if !s.is_unasked() { searched.made.insert(*d, s.clone()); }
                s
            }).collect()
        });
        if let Some(b) = resident.as_deref_mut() { b.searched = searched; }
        let violations = violations.into_iter().map(|v| record(v.to_string(), v.diagnostic(&u.prog)));
        errors.extend(staged(Stage::new(Phase::Post, 0), violations));
        st.mark("effects");
    }
    // (the owners replayed together, their stored facts published one by one after all: a crate
    // where a published body holds references for one of them, whose entry then joins both)
    let (implicit, fns_at) = (&implicit, &fns);
    let materialize = move |b: &ResidentBank, k: u32| -> Vec<(DefId, relax_types::body_facts::BodyFacts)> {
        let (prog, fns) = (unsafe { &(*up).prog }, fns_at);
        (0..fns.len()).filter(|&i| implicit[i] && prog.def(fns[i].0.owner).krate == k)
            .map(|i| (fns[i].0.owner, b.crates[k as usize].bodies[&fns[i].0.owner].facts.clone())).collect()
    };
    let mut together = Vec::new();
    if let Some(b) = resident.as_deref() {
        materialize_fact_holders(&u.prog, b, &mut facts, &mut explicit, &materialize);
        // what the others publish together, from the stored facts before this check's replace them
        for (&k, published) in &explicit {
            let c = &b.crates[k as usize];
            together.push(c.agg.as_ref().expect("an aggregated crate's BodyAgg").others(published.iter().filter_map(|d| c.bodies.get(d).map(|b| &b.facts))));
        }
    }
    // (the guard at the end: no replayed body was type-checked)
    // (a replayed body that is interface text can be type-checked for its caller: an opaque
    // type's hidden type, a const fn's evaluation)
    #[cfg(test)]
    let mut replayed_guard: Vec<crate::program::DefId> = replayed.iter().copied()
        .filter(|d| bodies.as_ref().is_none_or(|b| !b.interface_bodies().contains(d))).collect();
    if let Some(b) = bodies.as_mut() {
        errors.extend(b.collect(&u.prog, &facts, &unclean).into_iter().map(|e| (Stage::new(Phase::Post, 0), e)));
        if b.verifying() && subjects_mode() == 0 {
            eprintln!("relax check: {} stored body verdicts verified, {} differ", b.stats.verified, b.stats.differ);
        }
    }
    #[cfg(test)]
    if crate::check_bodies::FACT_CODEC_CHECK.with(|f| f.get()) {
        crate::check_bodies::assert_round_trip(&u.prog, &u.tcx, &own_all, &facts);
    }
    if let Some(b) = resident.as_deref_mut() {
        // Body resolutions are still in `facts`. The program's sets are the
        // declaration uses, including item cells first demanded by a body.
        for &k in &fresh_crates { b.crates[k as usize].base_import_uses = u.prog.snapshot_import_uses(k); }
        let by_owner: HashMap<_, _> = facts.iter().map(|(d, f)| (*d, f)).collect();
        let empty = relax_types::body_facts::BodyFacts::default();
        for (d, (key, needs_body_expand)) in resident_keys {
            let def = u.prog.def(d);
            let c = &mut b.crates[def.krate as usize];
            if replayed.contains(&d) { c.bodies.get_mut(&d).unwrap().file = def.file; continue; }
            if let Some(old) = c.bodies.remove(&d) { if let Some(a) = c.agg.as_mut() { a.sub(d, &old.facts); } }
            if !unclean.contains(&d) {
                if let Some(facts) = by_owner.get(&d).copied().unwrap_or(&empty).stored_for(&u.prog, d) {
                    if let Some(a) = c.agg.as_mut() { a.add(d, Some(&facts)); }
                    c.bodies.insert(d, ResidentBody { file: def.file, key, needs_body_expand, facts });
                }
            }
        }
    }
    // (the references published so far: an owner replayed together joins its stored ones to them)
    let before_bodies = if explicit.is_empty() { HashMap::new() } else { relax_types::lint_dead::published_holders() };
    relax_types::body_facts::publish(&u.prog, facts);
    for (uses, traits) in together {
        u.prog.add_import_uses(&uses);
        relax_types::lint_imports::merge_method_traits(traits);
    }
    #[cfg(test)]
    assert_eq!(relax_types::body_facts::escaped(), 0, "BodyFacts escape guard: body-phase sink writes without an owner");
    st.mark("body anon consts");
    if let Some(b) = resident.as_deref_mut() {
        // fn_body can expand a previously lazy macro after the parser snapshot.
        // Keep those records with their source before the lint passes drain them.
        let mut current = HashMap::new();
        relax_front::macros::uses::take_snapshot().distribute(&mut current);
        for (path, mut uses) in current {
            uses.dedup();
            relax_front::macros::uses::restore_snapshot(&uses);
            b.macro_uses.insert(path, uses);
        }
    }
    relax_types::lint_early::finish(&u.prog, &own); st.mark("lint_early::finish");
    errors.extend(staged(Stage::new(Phase::Typeck, 0), static_self_access(up, &own))); st.mark("static_self_access");
    // rustc_hir_analysis check_crate: every static and every non-generic, non-associated const
    // item of the checked crates is evaluated, used or not; one that cannot be evaluated is an
    // E0080 (the unit notes it, reported below with the builds' other notes)
    // (a constant or static that stands as a passing check evaluated it is not evaluated again:
    // check_bodies.rs `Stood`)
    // (a resident check of edited bodies that hold no item, after one whose evaluations said
    // nothing: a constant or static reads constants and const fns alone, whose edits are
    // recollections, so none is evaluated again)
    let evaluations_stand = resident.as_deref().is_some_and(|b| fresh_crates.iter().all(|&k| b.crates[k as usize].eval_clean)
        && !b.iface_changed && !b.items_added && !unsafe { &(*up).prog }.block_owner.iter().any(|(_, d)| b.dirty_defs.contains(d)));
    let heard = (relax_types::lint::reported_len(), relax_types::lint::fulfilled_len());
    let unit_errors = unsafe { (*up).errors.len() };
    let standing = if evaluations_stand { unsafe { (*up).interp_ahead.clear(); } 0 }
        else { eval_items(up, &own, &tainted, &|d| !stood.holds(unsafe { &(*up).prog }, d, replayed)) };
    if let Some(b) = resident.as_deref_mut().filter(|_| !evaluations_stand) {
        let clean = heard == (relax_types::lint::reported_len(), relax_types::lint::fulfilled_len()) && unsafe { (*up).errors.len() } == unit_errors;
        for &k in &fresh_crates { b.crates[k as usize].eval_clean = clean; }
    }
    if standing > 0 && subjects_mode() == 0 { eprintln!("relax check: {standing} constants and statics stand as evaluated"); }
    // (an evaluation that said something is no part of a verdict a later check could stand on)
    if heard != (relax_types::lint::reported_len(), relax_types::lint::fulfilled_len()) {
        if let Some(b) = bodies.as_mut() { b.evaluation_said_something(unsafe { &(*up).prog }); }
        if let Some(b) = resident.as_deref_mut() {
            for &k in &fresh_crates { b.crates[k as usize].item_facts = None; }
        }
    }
    st.mark("eval_items");
    // rustc_interface passes.rs analysis: an error (lint errors excluded) of the required analyses
    // -- resolution, feature gates, type and borrow checks, constant evaluation of items -- ends the
    // compilation before misc_checking_3, so check_mod_deathness (dead_code, unnameable_types)
    // and the late lint pass never run: a body that failed its check reported nothing it uses as
    // dead, and no late lint is reported. Nor does check_expectations
    // (unfulfilled_lint_expectations). misc_checking_3's own errors (privacy) do not count.
    // beside the dead code pass's first part (what is reachable, which reads no error): the
    // feature gates (E0658 and friends: items and signatures, then the loaded bodies), whose
    // errors decide with the others whether its late lints run; and beside the whole pass the
    // body verdicts, encoded ahead of their store
    let (prog, tcx) = (unsafe { &(*up).prog }, unsafe { &(*up).tcx });
    let mut analyses_ok = false;
    let mut gate_errors = (Vec::new(), Vec::new());
    // (the fresh crates' dead code bases, lent while no interface changed: lint_dead.rs `finish_with`)
    let mut dead_bases: HashMap<u32, relax_types::lint_dead::DeadBase> = HashMap::new();
    if let Some(b) = resident.as_deref_mut() {
        for &k in &fresh_crates {
            let base = b.crates[k as usize].dead_cache.take();
            // (a dirty owner that holds a block: its items' and `use`s' attributes, or the items
            // themselves, may have changed with no interface text changing)
            let block_dirty = prog.block_owner.iter().any(|(_, d)| prog.def(*d).krate == k && b.dirty_defs.contains(d));
            if let Some(base) = base.filter(|_| !b.iface_changed && !b.items_added && !block_dirty) { dead_bases.insert(k, base); }
        }
    }
    // (the crates whose owners were replayed together: the dead code pass reads their stored
    // references after the ones published before the bodies' (lint_dead.rs `finish_with`), but
    // where one was published for one of those owners since: their facts published one by one
    // after all)
    if let Some(b) = resident.as_deref().filter(|_| !explicit.is_empty()) {
        materialize_post_body_holders(prog, b, &before_bodies, &mut explicit, &materialize);
    }
    let stored: HashMap<u32, relax_types::lint_dead::StoredView<'_>> = match resident.as_deref() {
        Some(b) => explicit.iter().map(|(&k, published)| (k, relax_types::lint_dead::StoredView {
            refs: &b.crates[k as usize].agg.as_ref().expect("an aggregated crate's BodyAgg").refs, published })).collect(),
        None => HashMap::new(),
    };
    st.mark("dead code setup");
    let (deferred, encoded) = std::thread::scope(|sc| {
        let (lint_jobs, fresh_crates) = (&lint_jobs, &fresh_crates);
        let gates = std::thread::Builder::new().name("run-check-gates".into()).stack_size(256 << 20).spawn_scoped(sc, move || {
            let _z = crate::zone_alloc::compiler_thread();
            // (a resident check's: each file's errors counted, the changed files' alone found again)
            match lint_jobs {
                None => (relax_types::feature_gate::check_crates_in(prog, tcx, fresh_crates, None), Vec::new()),
                Some(j) => (relax_types::feature_gate::check_crates_in(prog, tcx, &j.full, None),
                    if j.inc.is_empty() { Vec::new() } else { relax_types::feature_gate::check_crates_in(prog, tcx, &j.inc, Some(&j.files)) }),
            }
        }).expect("check gates");
        let encoding = match (bodies.as_ref(), reuse.as_deref()) {
            (Some(b), Some(r)) => Some(std::thread::Builder::new().name("run-check-encode".into()).stack_size(256 << 20).spawn_scoped(sc, move || {
                let _z = crate::zone_alloc::compiler_thread();
                b.encode_ahead(r, prog, tcx)
            }).expect("check encoding")),
            _ => None,
        };
        let deferred = relax_types::lint_dead::finish_with(prog, tcx, &own, root, || {
            let found = gates.join().unwrap_or_else(|p| std::panic::resume_unwind(p));
            for v in found.0.iter().chain(&found.1) {
                errors.extend(staged(Stage::new(Phase::Early, 1), v.iter().map(|(_, e)| e.clone())));
            }
            gate_errors = found;
            analyses_ok = !errors.iter().any(|(s, _)| s.required()) && borrow_diagnostics.is_empty() && !relax_types::lint::has_hard_error()
                && unsafe { (&*up).errors.iter().all(|e| e.starts_with("compile error in ")) };
            analyses_ok
        }, &erroneous_imports, &replayed_crates, resident.is_some().then_some(&mut dead_bases), &stored);
        (deferred, encoding.and_then(|e| e.join().unwrap_or_else(|p| std::panic::resume_unwind(p))))
    });
    if let Some(b) = resident.as_deref_mut() {
        for (k, base) in dead_bases { b.crates[k as usize].dead_cache = Some(base); }
    }
    if let (Some(b), Some(jobs)) = (resident.as_deref_mut(), lint_jobs.as_ref()) { b.store_gates(&u.prog, jobs, &gate_errors.0, &gate_errors.1); }
    st.mark("lint_dead::finish");
    // a crate with replayed bodies held its import reports back: one the recorded uses decide
    // would say something (lint_imports::Judge), and a stored verdict that lacks a use would make
    // it false. Its replayed bodies are checked now, in a second round, their facts published, and
    // its imports judged again on them
    if !deferred.is_empty() {
        let t_again = std::time::Instant::now();
        let krates: std::collections::HashSet<u32> = deferred.iter().map(|d| d.krate).collect();
        let again: Vec<usize> = (0..fns.len()).filter(|&i| replayed.contains(&fns[i].0.owner) && krates.contains(&u.prog.def(fns[i].0.owner).krate)).collect();
        let again_owners: Vec<crate::program::DefId> = again.iter().map(|&i| fns[i].0.owner).collect();
        if let Some(b) = resident.as_deref_mut() { b.bodies_checked += again_owners.len(); }
        let again_set: std::collections::HashSet<crate::program::DefId> = again_owners.iter().copied().collect();
        relax_types::body_facts::open();
        let mut outs = par_map(&again, jobs, |&i| check_one(&fns[i].0, fns[i].1, false));
        // (an owner that met an unloaded module: every skipped file loaded, checked again)
        if outs.iter().any(|o| o.needs_load) && unsafe { !(&*up).prog.skipped_files.is_empty() } {
            unsafe { jit::load_all_skipped(up) };
            let redo: Vec<usize> = (0..outs.len()).filter(|&j| outs[j].needs_load).collect();
            let redone = par_map(&redo, jobs, |&j| check_one(&fns[again[j]].0, fns[again[j]].1, false));
            for (j, o) in redo.into_iter().zip(redone) { outs[j] = o; }
        }
        let mut again_unclean: std::collections::HashSet<crate::program::DefId> = std::collections::HashSet::new();
        for (j, mut o) in outs.into_iter().enumerate() {
            let d = again_owners[j];
            if o.unchecked { o.errors.push((Stage::of(Phase::Typeck, 0, d), def_ice(unsafe { &(*up).prog }, d, "the body", "it needs a file to be loaded and none is left"))); }
            if o.unchecked || !o.errors.is_empty() || !o.diags.is_empty() { again_unclean.insert(d); }
            errors.extend(o.errors);
            borrow_diagnostics.extend(o.diags);
            costs.extend(o.cost.map(|c| *c));
        }
        body_anons(&|owner| again_set.contains(&owner), None, &mut errors, &mut again_unclean);
        relax_types::body_facts::close();
        // the replayed item checks of those crates run after all, their uses recorded as a check's
        let item_again: Vec<crate::program::DefId> = (0..u.prog.defs.len() as u32).map(crate::program::DefId)
            .filter(|&d| { let k = u.prog.def(d).krate; u.prog.is_live_def(d) && krates.contains(&k) && replayed_items.contains(&k) }).collect();
        if !item_again.is_empty() {
            let (prog, tcx) = (unsafe { &(*up).prog }, unsafe { &(*up).tcx });
            let first = def_round(prog, tcx, &item_again, "the signature", &item_signature);
            for e in settled_defs(unsafe { &mut *up }, &item_again, "the signature", first, &item_signature) {
                errors.extend(staged(Stage::new(Phase::Wf, 0), e.unwrap_or_else(|failed| vec![failed])));
            }
            // (the well-formedness checks only where this check ran them)
            let formed: &[crate::program::DefId] = if wf_ran { &item_again } else { &[] };
            let (prog, tcx) = (unsafe { &(*up).prog }, unsafe { &(*up).tcx });
            let first = def_round(prog, tcx, formed, "the well-formedness", &item_well_formed);
            for e in settled_defs(unsafe { &mut *up }, formed, "the well-formedness", first, &item_well_formed) {
                let e = e.unwrap_or_else(|failed| (vec![failed], Vec::new()));
                errors.extend(staged(Stage::new(Phase::Wf, 0), e.0));
                errors.extend(staged(Stage::new(Phase::Late, crate::check_order::LATE_PRIVACY), e.1));
            }
        }
        // and the evaluations that stood: an import only one of them goes through is used
        if !item_again.is_empty() {
            let mut of = vec![false; u.prog.crates.len()];
            for &k in &krates { of[k as usize] = replayed_items.contains(&k); }
            eval_items(up, &of, &tainted, &|d| stood.holds(unsafe { &(*up).prog }, d, replayed));
        }
        let facts = relax_types::body_facts::take();
        if let Some(b) = resident.as_deref_mut() {
            // These owners replayed the same body. A second check can resolve an
            // extra import, or hit a query whose original resolution we saved.
            let by_owner: HashMap<_, _> = facts.iter().map(|(d, f)| (*d, f)).collect();
            let empty = relax_types::body_facts::BodyFacts::default();
            for &d in &again_owners {
                let c = &mut b.crates[u.prog.def(d).krate as usize];
                c.agg = None;
                if let Some(mut f) = by_owner.get(&d).copied().unwrap_or(&empty).stored_for(&u.prog, d).filter(|_| !again_unclean.contains(&d)) {
                    if let Some(body) = c.bodies.get_mut(&d) {
                        f.import_uses.append(std::mem::take(&mut body.facts.import_uses));
                        f.import_uses.sort_dedup();
                        body.facts = f;
                    }
                } else { c.bodies.remove(&d); }
            }
        }
        let differ = match (bodies.as_mut(), reuse.as_deref()) {
            (Some(b), Some(r)) => b.rechecked(&u.prog, &u.tcx, r.idents(), &facts, &again_unclean, &again_owners),
            _ => Vec::new(),
        };
        let candidates: Vec<String> = deferred.iter().flat_map(|d| d.candidates.iter().cloned()).collect();
        let cleared = relax_types::lint_dead::finish_imports(&u.prog, &u.tcx, deferred, &erroneous_imports, facts);
        #[cfg(test)]
        replayed_guard.retain(|d| !again_set.contains(d));
        if subjects_mode() == 0 {
            eprintln!("relax check: unused-import candidates in {} crate(s) with replayed bodies: {} replayed bodies checked in {:.2} s", krates.len(), again.len(), t_again.elapsed().as_secs_f64());
            if !item_again.is_empty() { eprintln!("relax check: item checks run after all: {} definitions", item_again.len()); }
            for c in &candidates { eprintln!("relax check:   candidate: {c}"); }
            eprintln!("relax check: unused-import candidates cleared by a recheck: {}", cleared.len());
            for c in &cleared { eprintln!("relax check:   cleared: {c}"); }
            for w in &differ { eprintln!("relax check:   a stored verdict differs from its recheck: {w}"); }
        }
        st.mark("recheck of replayed bodies");
    }
    // item text a body computed first (body_facts.rs item_text): each is a cell of a fresh crate
    // the owners phase did not compute, so its uses could depend on which crates are fresh
    if bodies.is_some() && subjects_mode() == 0 {
        let (n, kinds) = relax_types::body_facts::items_in_bodies();
        eprintln!("relax check: items resolved in a body: {n}{}", if kinds.is_empty() { String::new() } else { format!(" ({kinds})") });
    }
    // rustc_monomorphize: a program's `main` and what it reaches, instantiated -- the constants
    // generic code evaluates there (post-monomorphization E0080) -- in the check of a build only
    // (Options::post_mono): cargo check runs no collector, its errors appear at the build
    let mono = options.post_mono && !compile && errors.is_empty() && borrow_diagnostics.is_empty() && unsafe { (&*up).errors.is_empty() };
    // what the unit records from here on is the instances' when nothing was recorded before:
    // rustc's collector runs after the analysis, its errors are none of the required analyses'
    let mono_only = mono && !unsafe { (&*up).query_errors.has_errors() };
    if mono { mono_check(up, &own_all, root); }
    let unit_stage = |e: &str| if mono_only { Stage::new(Phase::Post, 0) } else { unit_stage(e) };
    st.mark("mono_check");
    let t_front = t_check.elapsed();
    // the type/borrow check's freed memory goes back before the compile starts (a large app: 4.6 GB
    // of malloc free pages held after it)
    if compile { unsafe {
        let _job = jit::compile_job();
        let mut d = crate::owner::call(crate::owner::Class::Program, || jit::settle_drop(up));
        d.release();
    } crate::memstat::trim(); }
    if crate::memstat::enabled() {
        crate::memstat::print("check: type/borrow checked", &crate::memreport::unit_sizes(unsafe { &*up }));
        body_mem_report(unsafe { &(*up).prog });
    }
    for (_, e) in errors.iter_mut() {
        if is_internal(unsafe { &*up }, e) && !e.contains(": internal:") && !e.starts_with("internal: ") {
            *e = label_internal(e);
        }
    }
    // every seed, and every instance, closure and glue slot the compiled code reaches (generic
    // callees, drop glue, vtable methods, std), compiled to machine code by the run's per-fn
    // compile until no new slots appear
    let failures = if compile { unsafe { compile_all(up, &seeds) } } else { Vec::new() };
    let n_failed = failures.len();
    // what the builds reported besides their own failures: constants that could not be
    // evaluated (CTFE panics), recorded instead of ending the check
    for e in unsafe { (&(*up).errors).iter().filter(|e| !e.starts_with("compile error in ")).cloned().collect::<Vec<_>>() } {
        let e = if is_internal(unsafe { &*up }, &e) { label_internal(&e) } else { e };
        errors.push((unit_stage(&e), e));
    }
    let mut compile_errors = Vec::new();
    for (id, e) in failures {
        let name = unsafe { (&(*up).fns)[id as usize].name().to_string() };
        report(up, id, &name, &e, "compile", &mut compile_errors);
    }
    errors.extend(staged(Stage::new(Phase::Post, 0), compile_errors));
    // RELAX_BORROWCK_INSTANCES=1: every reached instance is borrow-checked too (the background
    // checker's view: concrete type arguments, all crates)
    if crate::borrowck::enabled(options) && options.borrowck_instances {
        let mut borrow_errors = Vec::new();
        for id in 0..unsafe { (&(*up).fns).len() } {
            let key = unsafe { (&(*up).fns)[id].key().clone() };
            let FnKey::Inst(d, args) = key else { continue };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                let uu = &mut *up;
                let state = crate::tcx::EvalState::new();
                let cx = crate::tcx::EvalCx::new(&uu.prog, &uu.tcx, crate::tcx::TypingEnv::fully_monomorphized(&uu.prog), &state);
                let body = crate::typeck::instantiate_body(&cx, &uu.prog, &uu.tcx, d, &args);
                if !body.errors.is_empty() {
                    return;
                }
                // the check reads the body as it types it (opaques kept), not the revealed instance
                let v = match crate::typeck::borrowck_body(&uu.prog, &uu.tcx, d, &args) {
                    Ok(checked) => crate::borrowck::check_body(&crate::tcx::EvalCx::new(&uu.prog, &uu.tcx, crate::tcx::TypingEnv::fully_monomorphized(&uu.prog), &crate::tcx::EvalState::new()), &uu.prog, &uu.tcx, &checked),
                    Err(_) => unnormalized_verdict(&uu.prog, d),
                };
                crate::borrowck::note_verdict(&v);
                borrow_errors.extend(verdict_gaps(&uu.prog, d, &v));
                borrow_diagnostics.extend(crate::borrowck::lazy::report_checked(&uu.prog, 0, uu.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst), d, &body.args, v.errors, crate::borrowck::event::Origin::Check).iter().map(|e| e.error.to_diagnostic()));
            }));
            let _ = r;
        }
        for e in borrow_errors { errors.push((unit_stage(&e), e)); }
    }
    // Include late body retries and concrete instances. Both have panic boundaries.
    use crate::borrowck::fast_path;
    if fast_path::stats_enabled() {
        stderr_line!("{}", fast_path::format_stats());
    } else if fast_path::mode_enabled() && std::env::var_os("RELAX_CHECK_TIMES").as_deref() == Some("1".as_ref()) {
        let [tier0, tier1a, full] = fast_path::FAST_PATH_STATS.each_ref().map(|n| n.load(std::sync::atomic::Ordering::Relaxed));
        stderr_line!("relax check: FAST_PATH_STATS tier0_hit={tier0} tier1a_hit={tier1a} full_mir={full}");
    }
    if fast_path::verify_enabled() {
        let summary = fast_path::verify_summary();
        stderr_line!("{summary}");
        if fast_path::FAST_PATH_VERIFY_FAILS.load(std::sync::atomic::Ordering::Relaxed) != 0 {
            errors.push((Stage::new(Phase::Post, 0), format!("borrowck verification failed: {summary}")));
        }
    }
    let bodies_blocked;
    unsafe {
        // a delayed bug no error explains (rustc: an ICE at session end) is one internal failure
        // of the check, never the end of it
        // rustc DiagCtxt::flush_delayed: delayed bugs are ICEs only when no error was emitted
        let explained = !errors.is_empty() || !borrow_diagnostics.is_empty() || !(*up).errors.is_empty() || (*up).query_errors.has_errors();
        let delayed = (*up).query_errors.take_delayed();
        // no body verdict is stored by a check that met a failure no body is charged with: a
        // constant's evaluation, a query's error, a delayed bug, a site accepted only in relaxed Rust
        bodies_blocked = bodies_refusal(&[
            (!delayed.is_empty(), "a delayed bug"),
            (!(*up).errors.is_empty(), "a build or constant evaluation error"),
            // (the flag is sticky: set also by an error a query built and no diagnostic shows)
            ((*up).query_errors.has_errors(), "a query reported an error"),
            (relax_types::borrowck::relaxed_pending() || crate::relaxed::pending(), "sites accepted only in relaxed Rust"),
        ]);
        for bug in delayed {
            if !explained { errors.push((Stage::new(Phase::Post, 0), format!("internal: delayed bug at the end of the check: {}", bug))); }
        }
        if !errors.is_empty() { (*up).query_errors.note_reported_error(); }
        (*up).flush_query_errors(true);
        errors.extend((*up).errors.iter().map(|e| (unit_stage(e), e.clone())));
    }
    let t_compile = t_check.elapsed() - t_front;
    if crate::memstat::enabled() {
        crate::memstat::print("check", &crate::memreport::unit_sizes(unsafe { &*up }));
    }
    let quiet = subjects_mode() != 0;
    if compile {
        eprintln!("relax check: {} crates checked, {} fns compiled from {} seeds, {} failed builds; type/borrow check {:.1} s, compile {:.1} s", crates.len(), unsafe { (&(*up).fns).len() }, seeds.len(), n_failed, t_front.as_secs_f64(), t_compile.as_secs_f64());
    } else if !quiet {
        if let Some(r) = reuse.as_deref().filter(|r| r.hits() > 0) {
            eprintln!("relax check: {} of {} crates unchanged since a passing check: their verdicts reused", r.hits(), r.crates());
        }
        eprintln!("relax check: {} crates type- and borrow-checked in {:.1} s", fresh_crates.len(), t_front.as_secs_f64());
    }
    // RELAX_SOLVER_WORK_TRACE: the solver's work counts and goal histograms of the check
    crate::solver_work::report();
    if crate::solver_work::enabled() { relax_types::next_solver::search_graph::goal_hist_report(); }
    let mut st = StepTimes::new("end:");
    if analyses_ok { relax_types::lint_levels::finish(&u.prog); }
    st.mark("lint_levels::finish");
    use crate::check_order::{Entry, Out};
    let reported = relax_types::lint::take_reported();
    let borrow_events = borrow_events.finish();
    // rustc's required analyses (lint errors aside) failed: it stops before misc_checking_3, so no
    // late lint is reported -- counted again here, with what the queries and the builds recorded
    // since the dead code pass ran
    let late_ok = analyses_ok && !errors.iter().any(|(s, _)| s.required()) && !reported.iter().any(|r| r.lint.is_empty())
        && !borrow_events.iter().any(|ev| ev.origin != crate::borrowck::event::Origin::Gate);
    let mut entries: Vec<Entry> = Vec::with_capacity(errors.len() + reported.len());
    // (check_reuse.rs: whether only a check whose analyses passed, or whose well-formedness checks
    // ran, reports each)
    let mut flags: Vec<u8> = Vec::with_capacity(reported.len());
    for (i, r) in reported.into_iter().enumerate() {
        let late = relax_types::lint::is_late(r.lint);
        if !late_ok && late { continue; }
        let stage = if r.lint.is_empty() { Stage::new(Phase::Attrs, 0) } else { crate::check_order::stage_of_lint(r.lint, r.def) };
        // (a body's liveness lints keep the order its analysis reports them in: rustc's)
        let seq = if crate::check_order::keeps_report_order(stage, r.lint) { r.seq } else { 0 };
        entries.push(Entry::new(stage, seq, if r.level >= relax_types::lint::Level::Deny { Out::Error(r.line) } else { Out::Warning(r.line) }));
        flags.push(if late { crate::check_reuse::LATE } else { 0 } | if wf_reports.contains(&i) { crate::check_reuse::WF } else { 0 });
    }
    // a follow-on failure (a body or signature that could not be checked because of an error
    // already reported) is no error of its own: rustc reports only the cause
    let causes = errors.iter().any(|(_, e)| !is_follow_on(e)) || entries.iter().any(|e| matches!(e.out, Out::Error(_)));
    entries.extend(errors.into_iter().filter(|(_, e)| !causes || !is_follow_on(e)).map(|(stage, e)| Entry::new(stage, 0, Out::Error(e))));
    entries.extend(borrow_events.into_iter().map(|ev| Entry::new(Stage::of(Phase::Mir, crate::check_order::MIR_BORROWCK, ev.error.owner), 0, Out::Borrow(Box::new(ev)))));
    // verdict reuse: a check with no error stores its crates' diagnostics; the unchanged crates'
    // stored ones join this check's, as this check would have reported them
    if let Some(r) = reuse.as_deref_mut() {
        if let Some(b) = bodies.take() {
            // never silent: a check that stores no body verdict makes every later edit check them all
            if let Some(why) = bodies_blocked.as_deref().filter(|_| options.verbose) {
                eprintln!("relax check: body verdicts not stored: {why}");
            }
            let stats = b.store(r, unsafe { &(*up).prog }, unsafe { &(*up).tcx }, bodies_blocked.is_some(), encoded);
            if std::env::var_os("RELAX_CHECK_TIMES").is_some() {
                eprintln!("relax check: body verdicts: {} owners, {} replayed, {} stored anew; keys and decoding {:.1} ms, encoding {:.1} ms",
                    stats.owners, stats.replayed, stats.stored, stats.open.as_secs_f64() * 1e3, stats.store.as_secs_f64() * 1e3);
            }
        }
        if late_ok && entries.iter().all(|e| matches!(e.out, Out::Warning(_))) { r.record(unsafe { &(*up).prog }, &entries, &flags); }
        r.flush_bodies(options.verbose);
        entries.extend(r.replayed(late_ok, wf_ran));
    }
    // (check_bodies.rs tests: the replayed bodies the check did not parse)
    #[cfg(test)]
    if std::env::var_os("RELAX_CHECK_TEST_UNPARSED").is_some() {
        let uu = unsafe { &*up };
        let mut unparsed: Vec<String> = replayed.iter().filter(|d| !expand.contains(d)).map(|&d| uu.prog.def_path(d)).collect();
        unparsed.sort();
        for p in unparsed { eprintln!("relax check: replayed body not parsed: {p}"); }
    }
    #[cfg(test)]
    for &d in replayed_guard.iter().filter(|_| resident.is_none()) {
        let uu = unsafe { &*up };
        assert!(uu.tcx.typeck_peek(&uu.prog, d).is_none(), "a body replayed from its stored verdict was type-checked: {}", uu.prog.def_path(d));
    }
    if let Some(b) = resident.as_deref_mut() {
        if bodies_blocked.is_some() || !late_ok {
            // (late lints held back: the clean owners' verdicts stand -- the unclean ones were not
            // stored -- so the fix checks only the owners it changes. A failure no body is charged
            // with (a type error sets the query error flag too): no verdict this check made stands;
            // those it replayed an earlier, clean check made, and the next check keys them as this one did)
            for &k in &fresh_crates {
                let c = &mut b.crates[k as usize];
                c.item_facts = None;
                if bodies_blocked.is_some() { c.bodies.retain(|d, _| replayed.contains(d)); c.agg = None; }
            }
            // These answers have lost their captured resolutions. A recovery
            // must run their providers again, including an unchanged constant
            // whose initializer was the only use of an import.
            let files: Vec<_> = fresh_crates.iter().flat_map(|&k| b.crates[k as usize].file_digests.keys().copied()).collect();
            u.tcx.publish_file_bodies(&files);
        }
        // (what the stored bodies publish together, counted anew where it was let go)
        for &k in &fresh_crates {
            let c = &mut b.crates[k as usize];
            if c.agg.is_none() { c.agg = Some(BodyAgg::new(&c.bodies)); }
        }
        let clean = late_ok && bodies_blocked.is_none() && entries.iter().all(|e| matches!(e.out, Out::Warning(_)));
        if std::env::var_os("RELAX_CHECK_TIMES").is_some() {
            let stored: usize = fresh_crates.iter().map(|&k| b.crates[k as usize].bodies.len()).sum();
            stderr_line!("relax check: resident {} fresh crates, {} checked bodies, {stored} stored, {} replayed; interface changed {}, verdict {}",
                fresh_crates.len(), b.bodies_checked, replayed.len(), b.iface_changed, bodies_blocked.as_deref().unwrap_or(if clean { "clean" } else { "errors" }));
        }
        b.finish_entries(&u.prog, &mut entries, &flags, clean, late_ok, wf_ran);
    }
    let entries = crate::check_order::sort(unsafe { &(*up).prog }, entries);
    crate::check_order::print(&entries, emit, !quiet, crate::diag::enabled());
    // (`makepad test`'s: run.rs prints them, and a passing check's are stored with its verdict)
    if quiet { *SUBJECT_WARNINGS.lock().unwrap_or_else(|e| e.into_inner()) = entries.iter().filter_map(|e| match &e.out { Out::Warning(s) => Some(s.clone()), _ => None }).collect(); }
    #[cfg(test)]
    { *LAST_WARNINGS.lock().unwrap_or_else(|e| e.into_inner()) = entries.iter().filter_map(|e| match &e.out { Out::Warning(s) => Some(s.clone()), _ => None }).collect(); }
    let errors: Vec<String> = entries.iter().filter_map(|e| match &e.out { Out::Error(s) => Some(s.clone()), _ => None }).collect();
    let borrow_count = entries.iter().filter(|e| matches!(e.out, Out::Borrow(_))).count();
    st.mark("diagnostics out");
    crate::borrowck::finish_check(unsafe { &(*up).prog });
    st.mark("borrowck finish");
    if !quiet {
    eprintln!("relax check: {} body owners of the checked crates, {} compiled in all, {} errors", n_own, unsafe { (*up).stats.compiled }, errors.len() + borrow_count);
    // the borrow check's fn-signature binder scopes by how they closed (binder_scope.rs)
    let [eliminated, later, test, aside] = relax_types::borrowck::type_check::scope_closes();
    if eliminated + later + test + aside > 0 {
        eprintln!("relax check: binder scopes: {eliminated} eliminated, {later} kept for a later placeholder, {test} kept for a type test; {aside} nested components set aside");
    }
    }
    if !quiet {
        let st = unsafe { &(*up).stats };
        eprintln!(
            "relax check: cpu typeck {} ms, lower {} ms, opt {} ms, codegen {} ms; {} RIR insts, {} KB code",
            st.typeck_ns / 1_000_000,
            st.lower_ns / 1_000_000,
            st.opt_ns / 1_000_000,
            st.codegen_ns / 1_000_000,
            st.rir_insts,
            st.code_bytes / 1024
        );
        let (twins, bytes, ms) = crate::ctfe_twin::census(unsafe { &*up });
        eprintln!("relax check: constant initializers: {} evaluated to data, {} compiled and run ({} constant-evaluation twins, {:.1} KB, built in {:.1} ms); evaluation cpu {:.1} ms", st.ctfe_data, st.ctfe_code, twins, bytes as f64 / 1024.0, ms, st.ctfe_ns as f64 / 1e6);
    }
    unsafe { crate::jit::backend_bench(up) };
    if std::env::var("RELAX_PASS_TIMES").is_ok() || std::env::var("RELAX_OPT_HIST").is_ok() {
        let mut passes = String::new();
        for i in 0..relax_backend::stats::PASS_NAMES.len() {
            passes.push_str(&format!("{} {:.0}  ", relax_backend::stats::PASS_NAMES[i], relax_backend::stats::PASS_NS[i].load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e6));
        }
        eprintln!("relax check: passes (cpu ms): {}", passes);
        eprintln!("relax check: opt ms by size (<16,<64,<256,<1k,<4k,more) {:?} fns {:?}", relax_codegen::opt::HIST[..6].iter().map(|x| x.load(std::sync::atomic::Ordering::Relaxed) / 1_000_000).collect::<Vec<_>>(), relax_codegen::opt::HIST[6..].iter().map(|x| x.load(std::sync::atomic::Ordering::Relaxed)).collect::<Vec<_>>());
    }
    let _ = checked;
    crate::relaxed::finish_check();
    let diagnostic = |s: &String| verified_diags.get(s).cloned().unwrap_or_else(|| crate::diag::from_legacy(s, "typeck"));
    let mut diagnostics: Vec<_> = errors.iter().map(diagnostic).collect();
    diagnostics.extend(borrow_diagnostics);
    if let Some(budget) = resident.as_deref_mut().and_then(|b| b.budget.as_mut()) {
        ph.mark("after the bodies: imports, constants, dead code, diagnostics");
        costs.sort_by_key(|c| c.def);
        *budget = CheckBudget { phases: ph.kept.take().unwrap_or_default(), bodies: costs };
    }
    if !emit && !compile {
        diagnostics = entries.iter().map(|entry| match &entry.out {
            Out::Error(s) => diagnostic(s),
            Out::Warning(s) => crate::diag::warning_from_legacy(s),
            Out::Borrow(e) => e.error.to_diagnostic(),
        }).collect();
        if let Some(b) = resident {
            b.item_diagnostics.clear();
            for (e, d) in entries.iter().zip(&diagnostics) {
                if e.stage.group != crate::program::NO_DEF {
                    b.item_diagnostics.entry(e.stage.group).or_default().push(d.clone());
                }
            }
        }
    }
    let foreign = foreign_errors(&u.prog, crates, errors.iter().filter(|e| !e.contains(": internal:") && !e.starts_with("internal: ")))
        .into_iter().filter(|(name, _)| name != "?").collect();
    (i32::from(!errors.is_empty() || borrow_count != 0), diagnostics, foreign)
}

/// Compiles every seed fn, then every slot the compiled code creates (callees, closures, glue,
/// vtable methods), each through the run's own per-fn compile (`jit::compile_slot`: front end
/// on the owner thread, optimisation and code generation off it), on RELAX_JOBS threads until
/// no slot is left. Returns every failed build: (slot, error).
unsafe fn compile_all(up: *mut Unit, seeds: &[crate::program::DefId]) -> Vec<(u32, String)> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    *jit::CHECK_FAILURES.lock().unwrap_or_else(|p| p.into_inner()) = Some(Vec::new());
    // as a run: the front end on the owner thread, optimisation and code generation off it
    // (and the run's speculative callee builds)
    jit::enable_pipelining(&(*up).prog.session.clone().options);
    // (slots made before the seeds -- the root's main, constants' readers -- are compiled too)
    crate::owner::call(crate::owner::Class::Program, || {
        for &d in seeds {
            (&mut *up).fn_id(FnKey::Inst(d, Vec::new()));
        }
    });
    // Every in-flight build holds both its front end's and its back end's state.
    let jobs = check_jobs();
    // the run's reclamation (jit::settle_drop: RIR, checked bodies, templates of compiled
    // slots) once the process grew `settle_growth` (a share of the machine's memory,
    // jit::compile_settle_growth) since the last one (looked at every 2,000
    // compiled slots), so a whole-program check keeps the working set of a run, not every body
    // it ever built (a large app went past 18 GB without it). Dropped RIR is rebuilt for inlining:
    // settling every 20,000 slots made a large app's compile 4x slower.
    let settle_growth = jit::compile_settle_growth(crate::stack::physical_memory() as u64);
    let compiled = AtomicUsize::new(0);
    let settled_at = AtomicUsize::new(0);
    let settled_rss = std::sync::atomic::AtomicU64::new(crate::memstat::resident() as u64);
    let next = AtomicUsize::new(0);
    let active = AtomicUsize::new(0);
    let panics: relax_session::sync::Mutex<Vec<(u32, String)>> = relax_session::sync::Mutex::new(Vec::new());
    let upn = up as usize;
    std::thread::scope(|sc| {
        for w in 0..jobs {
            let (next, active, panics, compiled, settled_at, settled_rss) = (&next, &active, &panics, &compiled, &settled_at, &settled_rss);
            std::thread::Builder::new().name(format!("run-check-{}", w)).stack_size(256 << 20).spawn_scoped(sc, move || { let _z = crate::zone_alloc::compiler_thread();
                let up = upn as *mut Unit;
                loop {
                    // the next slot not compiled yet; done when none is left and no worker is
                    // compiling (a compile in flight may still make new slots)
                    active.fetch_add(1, Ordering::SeqCst);
                    let pick = {
                        let _job = jit::compile_job();
                        crate::owner::call(crate::owner::Class::Program, || {
                            let n = (&(*up).fns).len();
                            let mut pick = None;
                            loop {
                                let i = next.load(Ordering::SeqCst);
                                if i >= n { break; }
                                if next.compare_exchange(i, i + 1, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                                    let f = &(&(*up).fns)[i];
                                    if !f.is_compiled() {
                                        pick = Some(i as u32);
                                        break;
                                    }
                                }
                            }
                            pick
                        })
                    };
                    let Some(id) = pick else {
                        active.fetch_sub(1, Ordering::SeqCst);
                        if active.load(Ordering::SeqCst) == 0 && next.load(Ordering::SeqCst) >= crate::owner::call(crate::owner::Class::Program, || (&(*up).fns).len()) {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    };
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| jit::compile_slot(up, id)));
                    if let Err(p) = r {
                        let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "panic".into());
                        panics.lock().unwrap().push((id, format!("internal compiler error: {}{}", msg, jit::take_ice_location())));
                    }
                    active.fetch_sub(1, Ordering::SeqCst);
                    let n = compiled.fetch_add(1, Ordering::Relaxed) + 1;
                    let at = settled_at.load(Ordering::Relaxed);
                    if n >= at + 2_000 && settled_at.compare_exchange(at, n, Ordering::AcqRel, Ordering::Relaxed).is_ok()
                        && crate::memstat::resident() as u64 > settled_rss.load(Ordering::Relaxed) + settle_growth {
                        let _job = jit::compile_job();
                        let mut d = crate::owner::call(crate::owner::Class::Program, || jit::settle_drop(up));
                        d.release();
                        crate::memstat::trim();
                        settled_rss.store(crate::memstat::resident() as u64, Ordering::Relaxed);
                    }
                }
            }).expect("check worker");
        }
    });
    let mut out = jit::CHECK_FAILURES.lock().unwrap_or_else(|p| p.into_inner()).take().unwrap_or_default();
    out.extend(panics.into_inner().unwrap());
    out
}

pub(crate) fn std_crate(prog: &crate::program::Program, k: u32) -> bool {
    use crate::vfs::canonical as canon;
    let c = &prog.crates[k as usize];
    if matches!(prog.syms.str(c.name), "core" | "alloc" | "std" | "proc_macro") { return true; }
    let std_dir = format!("{}/", canon(&crate::std_dir()).trim_end_matches('/'));
    canon(c.root_path()).starts_with(&std_dir)
}

/// Is a failure a makepad run bug rather than an error rustc would report? A compiler panic, an
/// internal error, an error without an error code, or one located in std or outside any crate.
/// An error in any other crate belongs to the program, including a dependency cargo builds.
fn is_internal(u: &Unit, e: &str) -> bool {
    let first = e.lines().next().unwrap_or("");
    if first.contains("internal compiler error") || first.contains("internal:") || first.contains("Relax bug") {
        return true;
    }
    // `path:line:col: E0123: ..`
    let Some((path, _, _, Some(rest))) = place_of(first) else { return true };
    let rest = rest.trim_start();
    // (an error rustc words without a code: Program::record_uncoded_error)
    let coded = rest.starts_with(relax_front::diagnostics::UNCODED_PREFIX) || (rest.len() > 5 && rest.starts_with('E') && rest[1..5].bytes().all(|b| b.is_ascii_digit()));
    if !coded {
        return true;
    }
    match u.prog.current_file_by_path(path, None) {
        Some(i) => u.prog.file_crate.get(i).map_or(true, |&k| std_crate(&u.prog, k)),
        None => true,
    }
}

/// The path, line, column and the text after them (None: nothing follows the column) of an
/// error whose first line starts `path:line:col`. The path ends at the first colon that a line
/// and a column follow, so a Windows drive's own colon (`C:\ws\lib.rs:1:19: E0425: ..`) is
/// the path's: split at every colon, each located error of a check on Windows was `internal`.
pub(crate) fn place_of(e: &str) -> Option<(&str, &str, &str, Option<&str>)> {
    let first = e.lines().next().unwrap_or("");
    for (i, _) in first.match_indices(':') {
        let mut it = e[i + 1..].splitn(3, ':');
        if let (Some(l), Some(c)) = (it.next(), it.next()) {
            if l.trim().parse::<u32>().is_ok() && c.trim().parse::<u32>().is_ok() {
                return Some((&e[..i], l, c, it.next()));
            }
        }
    }
    None
}

/// `path:line:col: internal: msg` for a makepad run bug (the error keeps its own text otherwise).
pub(crate) fn label_internal(e: &str) -> String {
    if let Some((p, l, c, Some(rest))) = place_of(e) {
        return format!("{}:{}:{}: internal:{}", p, l, c, rest);
    }
    format!("internal: {}", e)
}

/// One failed build as an error line: its location (the error's own, else the fn's), the
/// message's first line, the instance it failed for, and `internal` for a makepad run bug.
fn report(up: *mut Unit, id: u32, name: &str, e: &str, phase: &'static str, errors: &mut Vec<String>) {
    let u = unsafe { &*up };
    let mut first = e.lines().next().unwrap_or("").to_string();
    // an error without a location takes its fn's
    let located = place_of(&first).is_some();
    if !located {
        if let Some((file, pos)) = function_origin(u, id) {
            let path = &u.prog.file_paths[file as usize];
            let (l, c) = crate::lexer::line_col(&u.prog.files[file as usize].src, pos);
            first = format!("{}:{}:{}: {}", path, l, c, first);
        }
    }
    let internal = is_internal(u, &first);
    // the type check of the fn reported it already (a non-generic body checked before compiling)
    let shown = if internal { label_internal(&first) } else { first.clone() };
    if errors.iter().any(|x| *x == shown) {
        return;
    }
    let mut n = name.to_string();
    if let crate::jit::FnKey::Inst(_, args) = u.fns[id as usize].key() {
        if !args.is_empty() && !n.contains('<') {
            let a: Vec<String> = args.iter().map(|t| crate::typeck::ty_to_string(false, &u.prog, &u.tcx, *t)).collect();
            n = format!("{}<{}>", n, a.join(", "));
        }
    }
    let line = format!("{} [in {}]", shown, n);
    if crate::diag::enabled() {
        let mut d = crate::diag::recorded(e).or_else(|| crate::diag::recorded(&first)).unwrap_or_else(|| crate::diag::from_legacy(&first, phase));
        d.notes.push(format!("in {}", n));
        if internal { d.notes.push("internal: a Relax bug, not an error in the program".to_string()); }
        crate::diag::record(line.clone(), d);
    }
    errors.push(line);
}

fn function_origin(u: &Unit, mut id: u32) -> Option<(u32,u32)> {
    for _ in 0..64 {
        match u.fns[id as usize].key() {
            FnKey::Inst(d,_) => { let d = u.prog.def(*d); return Some((d.file,u.prog.files[d.file as usize].ast.item(d.item).lo)); }
            FnKey::Closure(f,e,_) => return Some((*f,u.prog.files[*f as usize].ast.expr(crate::ast::ExprId(*e)).lo)),
            FnKey::Sandbox(parent) | FnKey::Plain(parent) | FnKey::Ctfe(parent) => id = *parent,
            FnKey::Shim(shim) => { let d = u.prog.def(shim.kind.def_id()); return Some((d.file, u.prog.files[d.file as usize].ast.item(d.item).lo)); }
            FnKey::Glue(_,t) => {
                if let crate::types::TyKind::Adt(d,_, _) = u.tcx.tys.kind(*t) {
                    let d = u.prog.def(*d); return Some((d.file,u.prog.files[d.file as usize].ast.item(d.item).lo));
                }
                return None;
            }
        }
    }
    None
}

/// (path, line, col, text) of a legacy line or a rendered borrow error (no location: first).
pub(crate) fn error_position(e: &str) -> (String, u32, u32, String) {
    let first = e.lines().find_map(|line| line.trim().strip_prefix("--> ")).unwrap_or_else(|| e.lines().next().unwrap_or(""));
    for (i, _) in first.match_indices(':') {
        let mut it = first[i + 1..].splitn(3, ':');
        if let (Some(l), Some(c)) = (it.next(), it.next()) {
            if let (Ok(l), Ok(c)) = (l.trim().parse::<u32>(), c.trim().parse::<u32>()) {
                return (first[..i].to_string(), l, c, e.to_string());
            }
        }
    }
    (String::new(), 0, 0, e.to_string())
}

/// The check's errors with where rustc reports them: the stage of the check that found them,
/// unless the code says where rustc's resolver or privacy checks report it.
fn staged(stage: crate::check_order::Stage, errors: impl IntoIterator<Item = String>) -> impl Iterator<Item = (crate::check_order::Stage, String)> {
    errors.into_iter().map(move |e| (crate::check_order::stage_for(stage, &e), e))
}

/// Where rustc reports what the unit recorded: the queries' errors (coherence, signatures,
/// constants that could not be evaluated -- rustc_hir_analysis check_crate evaluates them with the
/// body owners' type checks) in the analysis, where their code puts them; an internal error after it.
fn unit_stage(e: &str) -> crate::check_order::Stage {
    use crate::check_order::{Phase, Stage};
    let internal = e.starts_with("internal") || e.contains(": internal:") || e.contains("internal compiler error");
    crate::check_order::stage_for(Stage::new(if internal { Phase::Post } else { Phase::Typeck }, 0), e)
}

/// typeck's summary for a check that failed only through errors reported elsewhere, in any of
/// its forms (bare, or naming the first error or the first taint site).
pub(crate) fn is_typeck_summary(e: &str) -> bool {
    e.lines().next().unwrap_or("").contains("type checking failed due to previous errors")
}

/// A check that could not run because of an error reported elsewhere (typeck's cascade notes).
pub(crate) fn is_follow_on(e: &str) -> bool {
    let first = e.lines().next().unwrap_or("");
    is_typeck_summary(e)
        || first.contains("signature has unresolved types -- fix the signature errors first")
        || first.contains("has unresolved types in its signature -- fix its signature errors first")
}

/// Whether `eval_items` would have the check-mode interpreter judge `d`'s initializer: a static
/// or non-generic const item with a body, of a validated crate.
fn interpreted_ahead(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, d: crate::program::DefId) -> bool {
    prog.session.options.const_fuel && prog.crates[prog.def(d).krate as usize].validate && match prog.def(d).kind {
        DefKind::Static => true,
        DefKind::Const => tcx.generic_indices_of(prog, d).types_consts.is_empty(),
        _ => false,
    } && relax_types::const_eval::const_body(prog, d).is_some()
}

/// The check-mode interpreter's verdict (relax_types const_eval interp: rustc's CTFE checks of an
/// initializer) of `d`, which reads only the program and the type context. None: `d` has type
/// errors, or its interpretation unwound.
fn interpret_ahead(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, d: crate::program::DefId) -> Option<relax_types::const_eval::interp::Checked> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tcx.typeck(prog, d).errors.is_empty().then(|| relax_types::const_eval::interp::check_item(prog, tcx, d)))).ok().flatten()
}

/// Evaluates the statics and non-generic const items of the crates `own` marks that `which` takes
/// (rustc evaluates every one in `cargo check`, used or not); returns how many `which` left out. A
/// body with type errors is skipped: those errors are reported.
fn eval_items(up: *mut Unit, own: &[bool], tainted: &std::collections::HashSet<crate::program::DefId>, which: &dyn Fn(crate::program::DefId) -> bool) -> usize {
    let u = unsafe { &mut *up };
    // The target cache contains independent functions, never a program verdict.
    // Type checking and lowering still evaluate every required constant. An
    // unrelated static can need native code unavailable on the producing host.
    if u.cache_target_only {
        u.interp_ahead.clear();
        return 0;
    }
    let mut left_out = 0;
    let items: Vec<(crate::program::DefId, bool)> = (0..u.prog.defs.len())
        .filter(|&i| own[u.prog.defs[i].krate as usize])
        .map(|i| crate::program::DefId(i as u32))
        .filter(|&d| u.prog.is_live_def(d))
        .filter_map(|d| match u.prog.def(d).kind {
            DefKind::Static => Some((d, true)),
            DefKind::Const if u.tcx.generic_indices_of(&u.prog, d).types_consts.is_empty() => Some((d, false)),
            _ => None,
        })
        .filter(|&(d, _)| { let taken = which(d); left_out += usize::from(!taken); taken })
        .filter(|(d, _)| relax_types::const_eval::const_body(&u.prog, *d).is_some())
        .collect();
    // the check-mode interpreter's verdicts (`interpret_ahead`) on the items not yet evaluated
    // and not interpreted beside the bodies are computed on the pool here, and the evaluations
    // below take them (check_initializer) instead of interpreting on the owner thread
    let t_ahead = std::time::Instant::now();
    let n_ahead = {
        let ahead: Vec<crate::program::DefId> = items.iter().map(|&(d, _)| d)
            .filter(|&d| interpreted_ahead(&u.prog, &u.tcx, d) && !tainted.contains(&d) && !u.interp_ahead.contains_key(&d))
            .filter(|&d| if u.prog.def(d).kind == DefKind::Static { !u.statics.contains_key(&d) } else { u.consts.get(&(d, Vec::new())).is_none() })
            .collect();
        let n = ahead.len();
        let (prog, tcx) = (&u.prog, &u.tcx);
        let outs = par_map(&ahead, jobs(), |&d| interpret_ahead(prog, tcx, d));
        for (d, o) in ahead.into_iter().zip(outs) {
            if let Some(o) = o { u.interp_ahead.insert(d, o); }
        }
        n
    };
    let t_ahead = t_ahead.elapsed();
    let _job = jit::compile_job();
    // RELAX_CHECK_TIMES: where the time goes (typeck lookups, owner-call queueing, statics, consts)
    let times = std::env::var_os("RELAX_CHECK_TIMES").is_some();
    let (mut t_tyck, mut t_queue, mut t_static, mut t_const, mut n_static, mut n_const) = (0u128, 0u128, 0u128, 0u128, 0usize, 0usize);
    let n_items = items.len();
    for (d, is_static) in items {
        let t0 = std::time::Instant::now();
        let skip = tainted.contains(&d) || !u.tcx.typeck(&u.prog, d).errors.is_empty();
        t_tyck += t0.elapsed().as_nanos();
        if skip { continue; }
        let before = unsafe { (&*up).errors.len() };
        let t1 = std::time::Instant::now();
        let inner = std::sync::atomic::AtomicU64::new(0);
        // (work cancelled on its way is asked again: const_addr's stack pops as it unwinds, and a
        // static's initializer that unwound runs again into its storage (PendingInit). A panic
        // is the check's internal error, never a clean item)
        let evaluated = settled_def(up, d, if is_static { "the static" } else { "the constant" }, || {
            #[cfg(test)]
            forced_eval(unsafe { &(*up).prog }, d);
            crate::owner::call(crate::owner::Class::Program, || unsafe {
                let t2 = std::time::Instant::now();
                let u = &mut *up;
                if is_static {
                    if !u.static_is_shared(d) { u.static_addr(d); }
                } else { u.const_addr(d, Vec::new()); }
                inner.store(t2.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            })
        });
        let inner = inner.load(std::sync::atomic::Ordering::Relaxed) as u128;
        t_queue += t1.elapsed().as_nanos().saturating_sub(inner);
        if is_static { t_static += inner; n_static += 1; } else { t_const += inner; n_const += 1; }
        // a foreign static the check does not link is not the program's error
        let u = unsafe { &mut *up };
        let mut i = before;
        while i < u.errors.len() {
            if u.errors[i].starts_with("compile error in ") && u.errors[i].contains("not found in the loaded libraries") { u.errors.remove(i); } else { i += 1; }
        }
        if let Err(failed) = evaluated { u.errors.push(failed); }
    }
    // (a verdict no evaluation took is not kept for a later check)
    unsafe { (*up).interp_ahead.clear(); }
    if times {
        stderr_line!("relax check: eval_items {} items: interpreter ahead {:.2} s ({} items), typeck lookups {:.2} s, owner calls {:.2} s, {} statics {:.2} s, {} consts {:.2} s",
            n_items, t_ahead.as_secs_f64(), n_ahead, t_tyck as f64 / 1e9, t_queue as f64 / 1e9, n_static, t_static as f64 / 1e9, n_const, t_const as f64 / 1e9);
        let ns = |k: usize| crate::jit::INIT_NS[k].load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e9;
        stderr_line!("relax check: initializers (cpu, whole check): interpreter {:.2} s, to data {:.2} s, compiled and run {:.2} s, eval_init in all {:.2} s, cache records {:.2} s",
            ns(0), ns(1), ns(2), ns(3), ns(4));
    }
    left_out
}

/// rustc's collect_and_partition_mono_items for a binary, reduced to its constants and its recursion
/// limit: every instance of the checked crates' fns reachable from `main` is lowered (not compiled),
/// which evaluates the constants it names with its type arguments; a failing one is reported
/// (E0080) as rustc's codegen reports it. An instance more than `recursion_limit` instances of the same
/// definition deep (polymorphic recursion that grows its types) is "reached the recursion limit while
/// instantiating" (rustc_monomorphize collector `check_recursion_limit`). Library code is not entered:
/// its constants are not the program's diagnostics. Only the check of a build runs it (Options::post_mono).
fn mono_check(up: *mut Unit, own: &[bool], root: u32) {
    let u = unsafe { &mut *up };
    let main = (0..u.prog.defs.len()).map(|i| crate::program::DefId(i as u32)).find(|&d| {
        let def = u.prog.def(d);
        def.kind == DefKind::Fn && def.krate == root && u.prog.name(d) == "main"
            && def.parent == u.prog.mods[u.prog.crates[root as usize].root_mod as usize].def
    });
    let limit = u.prog.crates[root as usize].recursion_limit as usize;
    let _job = jit::compile_job();
    // (instance, the instance it was reached from): the chain of a reached instance is its DFS stack
    // (collector.rs: a program starts at `main`; a library's roots are all its non-generic fns)
    let roots: Vec<crate::program::DefId> = match main { Some(m) => vec![m], None => (0..u.prog.defs.len()).map(|i| crate::program::DefId(i as u32)).filter(|&d| {
        let def = u.prog.def(d);
        def.kind == DefKind::Fn && def.krate == root && u.prog.def(def.parent).kind != DefKind::Trait
            && u.tcx.fn_sig(&u.prog, d).is_some_and(|s| s.n_generics == 0)
    }).collect() };
    let mut work: Vec<(u32, Option<u32>)> = roots.into_iter().rev().map(|d| (crate::owner::call(crate::owner::Class::Program, || unsafe { (&mut *up).fn_id(FnKey::Inst(d, Vec::new())) }), None)).collect();
    let mut parents: std::collections::HashMap<u32, Option<u32>> = std::collections::HashMap::new();
    let mut deep_seen: std::collections::HashMap<crate::program::DefId, usize> = std::collections::HashMap::new();
    while let Some((id, parent)) = work.pop() {
        if parents.contains_key(&id) { continue; }
        parents.insert(id, parent);
        let (def_of, mine) = {
            let u = unsafe { &*up };
            let def_of = |i: u32| match u.fns[i as usize].key() { FnKey::Inst(d, _) => Some(*d), _ => None };
            (def_of(id), match u.fns[id as usize].key() { FnKey::Inst(d, _) => own[u.prog.def(*d).krate as usize], _ => false })
        };
        // collector.rs check_recursion_limit: the active instances of this definition on the stack
        let mut same_def = 0usize;
        if let Some(d) = def_of {
            let u = unsafe { &*up };
            let mut at = parent;
            while let Some(a) = at {
                if matches!(u.fns[a as usize].key(), FnKey::Inst(x, _) if *x == d) { same_def += 1; }
                at = parents.get(&a).copied().flatten();
            }
            if same_def > limit {
                let def = u.prog.def(d);
                let pos = u.prog.files[def.file as usize].ast.item(def.item).lo;
                let name = u.fns[id as usize].name().to_string();
                let msg = u.prog.record_uncoded_error(def.file, pos, "mono", format!("reached the recursion limit while instantiating `{}`", name));
                unsafe { (&mut *up).errors.push(msg); }
                continue;
            }
        }
        let callees = crate::owner::call(crate::owner::Class::Program, || unsafe {
            // collector.rs: a library instance is lowered by rustc too; Relax lowers it only when a type argument
            // is too big to lay out (its body's layout query is then rustc's SizeOverflow, reported where it is
            // evaluated), and follows none of its callees
            let library_overflow = !mine && matches!((&*up).fns[id as usize].key(), FnKey::Inst(_, args) if args.iter().any(|t| {
                let uu = &*up;
                uu.tcx.tys.depth(*t) <= 6 && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| uu.size_overflows(*t))).unwrap_or(false)
            }));
            if !mine && !library_overflow { return Vec::new(); }
            // (a fn taking or returning a value of hundreds of MB is not lowered: its frame would
            // be allocated for real)
            // (instances over deeply nested types -- closures wrapped in closures -- cost more to
            // lower than a constants check is worth; one that recurses into itself is followed to the limit)
            if let FnKey::Inst(_, args) = (&*up).fns[id as usize].key() {
                // (deep instances of one definition are followed up to the recursion limit's worth, so a recursion that
                // nests its type argument deeper at every step (issue-22638) still reaches the limit)
                if args.iter().any(|t| (&*up).tcx.tys.depth(*t) > 6) {
                    let n = deep_seen.entry(def_of.unwrap()).or_insert(0usize);
                    *n += 1;
                    if *n > limit + 2 { return Vec::new(); }
                }
            }
            if let FnKey::Inst(d, _) = (&*up).fns[id as usize].key() {
                let uu = &*up;
                if uu.tcx.typeck(&uu.prog, *d).expr_ty.iter().any(|t| uu.tcx.tys.depth(*t) > 8) { return Vec::new(); }
            }
            let huge = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let FnKey::Inst(d, args) = (&*up).fns[id as usize].key() {
                    let (d, args) = (*d, args.clone());
                    let uu = &mut *up;
                    if let Some(sig) = uu.tcx.fn_sig(&uu.prog, d).cloned() {
                        let env = crate::tcx::TypingEnv::fully_monomorphized(&uu.prog);
                        for t in sig.params(&uu.tcx.tys).iter().chain(std::iter::once(&sig.ret)) {
                            let t = uu.tcx.tys.subst(*t, &args);
                            let Ok(t) = uu.tcx.try_normalize_erasing_late_bound_regions(&uu.prog, env, t) else { return true };
                            if uu.tcx.is_coroutine(t) { continue; }
                            if uu.layout_of(t).size > (1 << 28) { return true; }
                        }
                    }
                }
                false
            })).unwrap_or(true);
            if huge { return Vec::new(); }
            let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| jit::build_rir(up, id)));
            // (the lowering's own limit on how deep the type arguments of an instance may nest is the same one)
            if let Ok(Err(msg)) = &built {
                if msg.starts_with("reached the recursion limit while instantiating") {
                    let u = &mut *up;
                    if let FnKey::Inst(d, _) = u.fns[id as usize].key() {
                        let def = u.prog.def(*d);
                        let pos = u.prog.files[def.file as usize].ast.item(def.item).lo;
                        let msg = u.prog.record_uncoded_error(def.file, pos, "mono", msg.clone());
                        u.errors.push(msg);
                    }
                }
            }
            // (rustc's SizeOverflow of a type the instance lays out: lowering's error, at its use)
            if let Ok(Err(msg)) = &built {
                if msg.ends_with("are too big for the target architecture") {
                    // (a library instance's error is reported once by its lowering, with no location in the library's source)
                    if !library_overflow { (&mut *up).errors.push(msg.clone()); }
                }
            }
                if !matches!(built, Ok(Ok(()))) || library_overflow { return Vec::new(); }
            let mut out = Vec::new();
            if let Some(f) = &(&*up).fns[id as usize].meta().rir {
                for b in &f.blocks {
                    for i in b.insts {
                        match i {
                            _ if let Some(relax_backend::rir::CallRef { callee: relax_backend::rir::Callee::Fn(c) | relax_backend::rir::Callee::CFn(c, _), .. }) = f.ops.as_call(i) => out.push(c),
                            _ => {}
                        }
                    }
                }
            }
            out
        });
        work.extend(callees.into_iter().map(|c| (c, Some(id))));
    }
}

/// rustc_const_eval interpret/memory.rs: "encountered static that tried to access itself during
/// initialization" -- the initializer of a static reads the static's own value (`static A: u32 = A`).
/// Taking its address (`&A`, `&A.0`, `addr_of!`) is fine. Initializers holding closures are left
/// alone (a closure body runs later).
fn static_self_access(up: *mut Unit, own: &[bool]) -> Vec<String> {
    use crate::ast::ExprKind;
    use crate::typeck::Res;
    let u = unsafe { &*up };
    let mut out = Vec::new();
    for i in 0..u.prog.defs.len() {
        let d = crate::program::DefId(i as u32);
        let def = u.prog.def(d);
        if def.kind != DefKind::Static || !u.prog.is_live_def(d) || !own[def.krate as usize] { continue; }
        if relax_types::const_eval::const_body(&u.prog, d).is_none() { continue; }
        let Ok(body) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| u.tcx.typeck(&u.prog, d))) else { continue };
        if !body.errors.is_empty() { continue; }
        let ast = &u.prog.files[body.file as usize].ast;
        let ids: Vec<crate::ast::ExprId> = (0..body.expr_ty.len()).map(|k| crate::ast::ExprId(if k < body.expr_n1 as usize { body.expr_lo + k as u32 } else { body.expr_lo2 + k as u32 - body.expr_n1 })).collect();
        if ids.iter().any(|e| matches!(ast.expr(*e).kind(), ExprKind::Closure(..) | ExprKind::Async(..))) { continue; }
        let mut addr_only = std::collections::HashSet::new();
        for e in &ids {
            if let ExprKind::AddrOf(_, _, x) = ast.expr(*e).kind() {
                let mut x = x;
                loop {
                    addr_only.insert(x.0);
                    match ast.expr(x).kind() {
                        ExprKind::Paren(y) | ExprKind::Field(y, _) | ExprKind::TupleField(y, _) | ExprKind::Index(y, _) => x = y,
                        _ => break,
                    }
                }
            }
        }
        // a write through a place rooted in another static
        for e in &ids {
            let (ExprKind::Assign(lhs, _) | ExprKind::AssignOp(_, lhs, _)) = ast.expr(*e).kind() else { continue };
            let mut x = lhs;
            loop {
                match ast.expr(x).kind() {
                    ExprKind::Paren(y) | ExprKind::Field(y, _) | ExprKind::TupleField(y, _) | ExprKind::Index(y, _) | ExprKind::AddrOf(_, _, y) | ExprKind::Unary(crate::ast::UnOp::Deref, y) => x = y,
                    _ => break,
                }
            }
            if matches!(ast.expr(x).kind(), ExprKind::Path(_)) {
                if let Some(Res::Def(t)) = body.res.get(&x.0) {
                    if *t != d && u.prog.def(*t).kind == DefKind::Static {
                        out.push(u.prog.record_error(body.file, ast.expr(*e).lo, "typeck", "E0080: modifying a static's initial value from another static's initializer".to_string()));
                    }
                }
            }
        }
        for e in &ids {
            if matches!(ast.expr(*e).kind(), ExprKind::Path(_)) && !addr_only.contains(&e.0) && matches!(body.res.get(&e.0), Some(Res::Def(t)) if *t == d) {
                out.push(u.prog.record_error(body.file, ast.expr(*e).lo, "typeck", "E0080: encountered static that tried to access itself during initialization".to_string()));
                break;
            }
        }
    }
    out
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&BOOT_SKIPPED, std::sync::OnceLock::new());
    reset(&AUDIT_DIR, std::sync::OnceLock::new());
    reset(&CHECK_EARLY, std::sync::atomic::AtomicBool::new(false));
    reset(&CHECK_WAITED, std::sync::atomic::AtomicBool::new(false));
    reset(&CHECK_WAITED_AT, std::sync::atomic::AtomicU64::new(0));
    reset(&BESIDE, (relax_session::sync::Mutex::new(0), relax_session::sync::Condvar::new()));
    reset(&APP_CHECK_THREAD, std::sync::atomic::AtomicU64::new(0));
    reset(&APP_CHECK_CUT, std::sync::atomic::AtomicBool::new(false));
    reset(&APP_CHECK_RUNNING, std::sync::atomic::AtomicBool::new(false));
    reset(&COORDINATOR, relax_session::sync::Mutex::new(NEW_COORDINATOR));
    reset(&RUN_CHECK, [const { std::sync::atomic::AtomicU64::new(0) }; 8]);
    reset(&APP_CHECK_CPU, std::sync::atomic::AtomicU64::new(0));
    reset(&CHECK_SLICES, [const { std::sync::atomic::AtomicU64::new(0) }; 5]);
    reset(&CHECK_WAVES, [const { std::sync::atomic::AtomicU64::new(0) }; 4]);
}

#[cfg(test)]
#[path = "../tests/unit/effects.rs"]
mod effects;

#[cfg(test)]
mod tests {
    use super::*;

    /// The audit's rule for a callee against what O3 does with a call of it.
    #[test]
    fn contract_audit_agrees_with_o3() {
        isolated_test!(contract_audit_agrees_with_o3);
        crate::borrowck::lazy::disable_gandalf();
        if std::env::var_os("RELAX_STD").is_none() { std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std")); }
        let source = r#"
            const END: usize = 4;
            #[relax::requires(i < s.len())] pub fn slice(s: &[u8], i: usize) -> u8 { s[i] }
            #[relax::requires(i < 4)] pub fn literal(i: usize) -> u8 { [3, 5, 7, 9][i] }
            #[relax::requires(i < END)] pub fn named(i: usize) -> u8 { [3, 5, 7, 9][i] }
            #[relax::requires(i < s.len())] pub fn memory(s: &[u8], i: usize) -> [u64; 9] { [s[i] as u64; 9] }
            #[relax::requires(i < s.len())] pub fn signed(s: &[u8], i: usize, _x: i32) -> u8 { s[i] }
            #[relax::requires(i < s.len())] pub fn relies(s: &[u8], i: usize) -> u8 { slice(s, i) }
            #[relax::requires(i < s.len())] pub fn small(s: &[u8], i: usize) -> Option<u64> { Some(s[i] as u64) }
            pub fn call_slice(s: &[u8], i: usize) -> u8 { if i < s.len() { slice(s, i) } else { 0 } }
            pub fn call_literal(i: usize) -> u8 { if i < 4 { literal(i) } else { 0 } }
            pub fn call_named(i: usize) -> u8 { if i < 4 { named(i) } else { 0 } }
            pub fn call_memory(s: &[u8], i: usize) -> u64 { if i < s.len() { memory(s, i)[1] } else { 0 } }
            pub fn call_signed(s: &[u8], i: usize) -> u8 { if i < s.len() { signed(s, i, 1) } else { 0 } }
            pub fn call_relies(s: &[u8], i: usize) -> u8 { if i < s.len() { relies(s, i) } else { 0 } }
            pub fn call_small(s: &[u8], i: usize) -> u64 { if i < s.len() { small(s, i).unwrap_or(9) } else { 0 } }
            pub fn run() -> u64 {
                let (s, i) = (std::hint::black_box(&[1u8, 2, 3][..]), std::hint::black_box(1));
                call_small(s, i) ^ (call_slice(s, i) ^ call_literal(i) ^ call_named(i) ^ call_signed(s, i) ^ call_relies(s, i)) as u64 ^ call_memory(s, i)
            }
        "#;
        let path = std::env::temp_dir().join(format!("relax-contract-audit-{}.rs", std::process::id()));
        std::fs::write(&path, source).unwrap();
        let mut session = crate::Session::default();
        session.runtime.settle_drop = true;
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "contract_audit", false).unwrap();
        std::fs::remove_file(path).unwrap();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        // SAFETY: the test process has this one unit, alive to its end.
        unsafe { crate::jit::UNIT = &mut *u; }
        let own: Vec<bool> = (0..u.prog.crates.len()).map(|k| k == krate as usize).collect();
        let defs: Vec<DefId> = (0..u.prog.defs.len() as u32).map(DefId).filter(|&d| u.prog.def(d).krate == krate && u.prog.def(d).kind == DefKind::Fn).collect();
        let facts: Vec<_> = defs.iter().map(|&d| {
            let body = u.tcx.typeck(&u.prog, d);
            let (_, summary) = relax_types::effects::summarize_with_contracts(&u.prog, &u.tcx, &body);
            let mut facts = relax_types::body_facts::BodyFacts::default();
            facts.contracts = Some(std::sync::Arc::new(summary));
            (d, facts)
        }).collect();
        let rows = contract_audit(&u, &own, &facts);
        let slot = |u: &Unit, name: &str| {
            let d = *defs.iter().find(|&&d| u.prog.name(d) == name).unwrap();
            crate::owner::call(crate::owner::Class::Program, || u.fn_id(FnKey::Inst(d, Vec::new())))
        };
        let run = slot(&u, "run");
        let at = crate::owner::call(crate::owner::Class::Program, || u.entry(run));
        // SAFETY: the live unit owns the entry.
        unsafe { crate::jit::call_jit(&mut *u, at, 0) }.unwrap_or_else(|p| panic!("{}", p.message));
        let mut usable = Vec::new();
        for row in &rows {
            assert_eq!(row.verdict, relax_types::contracts::Verdict::Proved, "{}", row.text());
            let name = u.prog.name(row.def).to_string();
            let caller = slot(&u, &format!("call_{name}"));
            // SAFETY: the test owns the idle unit.
            let f = unsafe { crate::jit::export_o3_rir(&mut *u, caller) }.unwrap_or_else(|| panic!("no O3 of call_{name}"));
            let used = f.used_features & relax_backend::rir::IrFeature::ContractBounds.bit() != 0;
            assert_eq!(used, row.o3.is_ok(), "O3 used the contract: {used}\n{}", row.text());
            if used { usable.push(name); }
        }
        assert_eq!((rows.len(), usable), (7, vec!["slice".to_string(), "literal".to_string(), "small".to_string()]));
    }

    /// The verdict keys' skipped files are the boot's whether its skipped modules are still in
    /// `skipped_files` (a cold boot) or were loaded past `boot_files` (a run that went on, a
    /// restored collected image holding them): the same paths, so the same skipped-text hash, so
    /// a warm run finds the cold run's crate, app, item and file check keys. A macro fragment past
    /// the boot is no skipped file.
    #[test]
    fn boot_skipped_is_stable_across_cold_and_restored_collected_image() {
        let mut session = crate::Session::default();
        session.options.rs_lazy = true;
        let sess = &std::sync::Arc::new(session);
        let dir = std::env::temp_dir().join(format!("relax-boot-skipped-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"test_crate\"\nversion = \"0.1.0\"\n[lib]\npath = \"lib.rs\"\n").unwrap();
        let root = dir.join("lib.rs").to_string_lossy().into_owned();
        std::fs::write(&root, "mod late; mod later; pub fn main() {}").unwrap();
        std::fs::write(dir.join("late.rs"), "pub fn late() -> u64 { 3 }").unwrap();
        std::fs::write(dir.join("later.rs"), "pub fn later() -> u64 { 4 }").unwrap();
        let cfg = crate::cfg::CfgSet::host(sess, &[]);
        let pre = vec![crate::preload::PreCrate { is_bin: false, harness: false, name: "test_crate".into(), root, edition: 2021, cfg: cfg.clone(),
            deps: vec![], proc_macro: false, image_deps: vec![], image_dep_names: vec![] }];
        let mut prog = crate::program::Program::new(sess);
        prog.preload(pre.clone());
        prog.load_crate(&pre[0].name, &pre[0].root, 2021, cfg, vec![]).unwrap();
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        // a cold boot (run.rs): its files so far are the boot's
        prog.boot_files = prog.files.len();
        assert_eq!(prog.skipped_files.len(), 2, "both modules are deferred by the boot's selection");
        let cold = boot_skipped(&prog);
        assert_eq!(cold[0].len(), 2, "the cold boot's skipped files: {cold:?}");
        let cold_hash = skipped_text_hash_of(&cold[0]);
        assert_ne!(cold_hash, 0, "skipped files hash to their text");

        // the run loads them (a demand compile, the completion thread) and a collected image
        // records that: the boot's files stay the boot's, the loaded ones follow them
        let deferred: Vec<u32> = prog.skipped_files.keys().copied().collect();
        for m in deferred {
            prog.load_deferred_module(m).unwrap();
        }
        assert!(prog.skipped_files.is_empty() && prog.files.len() > prog.boot_files, "the deferred files are loaded past the boot's");
        let warm = boot_skipped(&prog);
        assert_eq!(warm, cold, "the loaded files are still the boot's skipped files");
        assert_eq!(skipped_text_hash_of(&warm[0]), cold_hash, "so the verdict keys' skipped-text hash is the cold run's");

        // a macro fragment past the boot (an expansion's file) is no file the boot skipped
        let fragment = (prog.boot_files..prog.files.len()).find(|&f| prog.file_paths[f].ends_with("later.rs")).unwrap();
        prog.front_macro_fragments.insert(fragment);
        let with_fragment = boot_skipped(&prog);
        assert_eq!(with_fragment[0].len(), 1, "a macro fragment's file is left out: {with_fragment:?}");
        assert!(with_fragment[0][0].ends_with("late.rs"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// One whole check (`makepad check`'s) of four library crates, each standing on the ones
    /// before it: trait impls and generic fns across them, two type mismatches, an unproven
    /// bound; `clean`: without those, and with an unused variable (a late lint, which a check
    /// with errors never reaches). Returns what the check answers and its waves' counts.
    fn check_fixture(dir: &std::path::Path, clean: bool, waves: (usize, usize)) -> ((i32, Vec<crate::diag::Diagnostic>, Vec<(String, usize)>, Vec<String>, usize), [u64; 4]) {
        let sources: [(&str, &str); 4] = if clean { [
            CRATES[0],
            ("w1", "pub struct Tri(pub u32);\nimpl w0::Shape for Tri { fn area(&self) -> u32 { self.0 / 2 } }\npub fn both() -> u32 { w0::total(&[w0::Sq(2)]) + w0::total(&[Tri(4)]) }\npub fn calm() -> u32 { let unused = 1u8; w0::total(&[w0::Sq(1)]) }\n"),
            CRATES[2],
            ("w3", "pub fn fine() -> u32 { w2::sum(&w2::Dot) + w0::first((&w0::Sq(1), &w0::Sq(2))).0 }\n"),
        ] } else { CRATES };
        const CRATES: [(&str, &str); 4] = [
            ("w0", "pub trait Shape { fn area(&self) -> u32; }\npub struct Sq(pub u32);\nimpl Shape for Sq { fn area(&self) -> u32 { self.0 * self.0 } }\npub fn total<T: Shape>(items: &[T]) -> u32 { items.iter().map(|s| s.area()).sum() }\npub type Pair<'a> = (&'a Sq, &'a Sq);\npub fn first<'a>(p: Pair<'a>) -> &'a Sq { p.0 }\n"),
            ("w1", "pub struct Tri(pub u32);\nimpl w0::Shape for Tri { fn area(&self) -> u32 { self.0 / 2 } }\npub fn both() -> u32 { w0::total(&[w0::Sq(2)]) + w0::total(&[Tri(4)]) }\npub fn wrong() -> u32 { w0::total(&[w0::Sq(1)]) == 3 }\n"),
            ("w2", "#[derive(Clone)]\npub struct Dot;\nimpl w0::Shape for Dot { fn area(&self) -> u32 { 0 } }\npub fn sum<T: w0::Shape + Clone>(x: &T) -> u32 { w0::total(&[x.clone(), x.clone()]) + w1::both() }\npub fn run() -> u32 { sum(&Dot) }\n"),
            ("w3", "pub fn bad(v: Vec<String>) -> usize { let n: usize = w2::run(); n + v.len() }\npub fn unproven() -> u32 { w2::sum(&5u8) }\npub fn fine() -> u32 { w2::sum(&w2::Dot) + w0::first((&w0::Sq(1), &w0::Sq(2))).0 }\n"),
        ];
        crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let mut sess = crate::Session::default();
        sess.options.const_fuel = true;
        let sess = std::sync::Arc::new(sess);
        relax_types::macros::uses::record(true);
        relax_front::program::set_record_import_uses(true);
        crate::borrowck::event::set_check_scope();
        let mut prog = Program::new(&sess);
        let (core, std_deps) = crate::load_std_crates(&sess, &mut prog).unwrap();
        let mut deps = std_deps;
        let mut crates = Vec::new();
        for (name, src) in sources {
            let path = dir.join(format!("{name}.rs"));
            std::fs::write(&path, src).unwrap();
            let k = prog.load_crate_deferred(name, path.to_str().unwrap(), 2021, crate::program_cfg(&sess, &[]), deps.clone()).unwrap();
            deps.push((prog.syms.intern(name), k));
            crates.push(k);
        }
        prog.prelude_crate = Some(core);
        prog.resolve_imports();
        let pre = std::mem::take(&mut prog.errors);
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, core);
        *CHECK_WAVE_TEST.lock().unwrap() = Some(waves);
        let (code, diagnostics, foreign) = check_crate_impl(&mut u, crates[3], &crates, pre, false, false, None, None);
        // (and the items whose text a body was the first to read: none may come from a checkpoint)
        let answer = (code, diagnostics, foreign, std::mem::take(&mut *LAST_WARNINGS.lock().unwrap()), relax_types::body_facts::items_in_bodies().0);
        *CHECK_WAVE_TEST.lock().unwrap() = None;
        std::mem::forget(u);
        (answer, std::array::from_fn(|k| CHECK_WAVES[k].load(std::sync::atomic::Ordering::Relaxed)))
    }

    /// A check whose body pass runs in a wave per crate, dropping the solver cache and the
    /// memos derived from it between every two, answers what the check in one wave answers: the
    /// same errors, warnings and exit code, in the same order. A crate's bodies stand on goals
    /// the crates before it proved, so each wave proves again what the checkpoint dropped.
    #[test]
    fn crate_wave_checkpoint_preserves_diagnostics_and_bounds_solver() {
        isolated_test!(crate_wave_checkpoint_preserves_diagnostics_and_bounds_solver);
        let dir = std::env::temp_dir().join(format!("relax-check-waves-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // one wave, no cap; then a wave per crate with a cap of one byte
        let (whole, one) = check_fixture(&dir, false, (usize::MAX, usize::MAX));
        let (waved, four) = check_fixture(&dir, false, (1, 1));
        let (clean_whole, _) = check_fixture(&dir, true, (usize::MAX, usize::MAX));
        let (clean_waved, clean_four) = check_fixture(&dir, true, (1, 1));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((one[0], one[1]), (1, 0), "the control is one wave with no checkpoint: {one:?}");
        assert_eq!(four[0], 4, "a wave per crate: {four:?}");
        assert_eq!(four[1], 3, "a checkpoint between every two waves dropped the solver cache: {four:?}");
        assert!(four[2] > 0 && four[3] > 0, "which held entries each time: {four:?}");
        let messages = |d: &[crate::diag::Diagnostic]| d.iter().map(|d| format!("{}:{}: {} {}", d.file.rsplit('/').next().unwrap_or(""), d.line, d.code, d.message)).collect::<Vec<_>>();
        let found = messages(&whole.1);
        assert!(found.iter().any(|m| m.starts_with("w1.rs:4:") && m.contains("E0308")), "the control finds w1's mismatch: {found:?}");
        assert!(found.iter().any(|m| m.starts_with("w3.rs:1:") && m.contains("E0308")), "and w3's: {found:?}");
        assert!(found.iter().any(|m| m.starts_with("w3.rs:2:") && m.contains("E0277")), "and the unproven bound: {found:?}");
        assert_ne!(whole.0, 0);
        assert_eq!(waved.0, whole.0, "the same exit code");
        assert_eq!(messages(&waved.1), found, "the same diagnostics in the same order");
        assert_eq!(waved.1, whole.1, "in every field");
        assert_eq!((waved.2, waved.3), (whole.2, whole.3));
        assert_eq!(waved.4, whole.4, "no body reads an item's text first because a checkpoint dropped what the owners phase computed");
        // the warnings of a check that passes
        let warned = &clean_whole.3;
        assert!(warned.iter().any(|m| m.contains("unused variable")), "the clean control warns of the unused variable: {warned:?}");
        assert_eq!((clean_four[0], clean_four[1]), (4, 3), "{clean_four:?}");
        assert_eq!((clean_whole.0, clean_waved.0), (0, 0), "both pass");
        assert_eq!(&clean_waved.3, warned, "the same warnings in the same order");
        assert_eq!((clean_waved.1, clean_waved.2, clean_waved.4), (clean_whole.1, clean_whole.2, clean_whole.4));
    }

    #[test]
    fn check_waves_end_with_a_crate_and_cover_every_body_once() {
        // crates by position: three early initializers of any crate, then 4, 1, 5 and 2 bodies
        let krate = |k: usize| [9, 7, 9, 0, 0, 0, 0, 1, 2, 2, 2, 2, 2, 3, 3][k];
        assert_eq!(check_waves(15, 3, 2, krate), [(0, 3), (3, 7), (7, 13), (13, 15)], "a wave ends where the next body is another crate's");
        assert_eq!(check_waves(15, 3, 1, krate), [(0, 3), (3, 7), (7, 8), (8, 13), (13, 15)]);
        assert_eq!(check_waves(15, 3, 100, krate), [(0, 15)], "a small check is one wave");
        assert_eq!(check_waves(15, 0, usize::MAX, krate), [(0, 15)]);
        assert!(check_waves(0, 0, 8, krate).is_empty());
    }
}

#[cfg(test)]
mod def_work_tests {
    use super::{def_work, DefWork};

    #[test]
    fn an_app_check_cut_after_two_crates_keeps_their_verdicts_and_the_next_checks_only_the_rest() {
        use super::{check_prepared, prepare_check, AppCheck, CheckMode, APP_CHECK_CUT, CUT_AFTER};
        use std::sync::atomic::Ordering::Relaxed;
        const NAME: &str = "check::def_work_tests::an_app_check_cut_after_two_crates_keeps_their_verdicts_and_the_next_checks_only_the_rest";
        if std::env::var("RELAX_TEST_CHILD").as_deref() != Ok(NAME) {
            let dir = std::env::temp_dir().join(format!("relax-app-check-cut-{}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--test-threads=1", "--nocapture"]).env("RELAX_TEST_CHILD", NAME)
                .env("RELAX_APP_CHECK_DIR", &dir).env_remove("RELAX_CHECK_AUDIT"));
            std::fs::remove_dir_all(dir).unwrap();
            assert!(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "the child must exercise the cut and both cache lookups\n{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        }

        let dir = std::path::PathBuf::from(std::env::var_os("RELAX_APP_CHECK_DIR").unwrap());
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let session = std::sync::Arc::new(crate::Session::default());
        let mut prog = crate::program::Program::new(&session);
        let (core, std_deps) = crate::load_std_crates(&session, &mut prog).unwrap();
        let mut previous = None;
        let crates = [
            ("a", "pub fn value() -> bool { true }"),
            ("b", "pub fn value() -> u32 { a::value() }"),
            ("c", "pub fn value() -> u32 { b::value() }"),
        ].map(|(name, src)| {
            let path = dir.join(format!("{name}.rs"));
            std::fs::write(&path, src).unwrap();
            let mut deps = std_deps.clone();
            deps.extend(previous);
            let k = prog.load_crate_deferred(name, path.to_str().unwrap(), 2021, crate::program_cfg(&session, &[]), deps).unwrap();
            prog.crates[k as usize].validate = true;
            previous = Some((prog.syms.intern(name), k));
            k
        });
        let [a, b, c] = crates;
        crate::layout::set_root_crate(c);
        prog.prelude_crate = Some(core);
        prog.resolve_imports();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = crate::jit::Unit::new(prog, tcx, core);
        let up = &mut *u as *mut crate::jit::Unit;
        crate::syms::set_unit(up);
        crate::owner::call(crate::owner::Class::Program, || {
            let pool = crate::cache::Cache::open_pool_for_unit(&u).unwrap();
            u.cache = Some(Box::new(crate::cache::CacheCell::new(pool)));
            let fresh = prepare_check(up, &crates, true).expect("a new pool has no check store");
            assert_eq!(fresh.todo, crates);
            assert!(crates.iter().all(|k| fresh.items.contains_key(k)));
            assert!(fresh.keys.is_empty() && fresh.items.values().all(|v| v.iface.is_none() && v.fp.is_none()));
            assert_eq!(fresh.owners, super::body_owners(&u.prog, &crates));
            let pool = u.cache.as_mut().unwrap();
            let key = pool.crate_check_key(a, super::skipped_text_hash(a), 0).unwrap();
            pool.record_borrowck(key, crate::borrowck::lazy::StoredVerdict::Clean);
            let next = prepare_check(up, &crates, true).unwrap();
            assert_eq!(next.todo, [b, c], "the pool can reuse a local verdict");
            u.cache = None;
            let mut cache = crate::cache::Cache::open_in(&u, crate::cache::Mode::ReadOnly, dir.join("store")).unwrap();
            cache.mode = crate::cache::Mode::On;
            u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        });
        // The exit records the queued keys before the next boot looks up the same crates.
        let prepare = || crate::owner::call(crate::owner::Class::Program, || {
            for (key, verdict) in crate::borrowck::lazy::take_verdict_keys() {
                unsafe { (*up).cache.as_mut().unwrap() }.record_borrowck(key, verdict);
            }
            prepare_check(up, &crates, true).expect("the erroneous crate still needs a check")
        });
        let selected = |p: &AppCheck| {
            let mut ks = p.todo.clone();
            ks.extend(p.items.keys().copied());
            ks.sort_unstable();
            ks.dedup();
            ks
        };
        let p = prepare();
        assert_eq!(selected(&p), [a, b, c], "the cold check selects all three crates");
        assert!(crates.iter().all(|k| p.keys.iter().any(|(c, _)| c == k) && p.items.get(k).is_some_and(|i| i.iface.is_some())),
            "the fixture must have both body and item verdict keys for every crate");
        CUT_AFTER.store(2, Relaxed);
        let checked = check_prepared(up, p, Some(&session.runtime), CheckMode::Typeck);
        assert_eq!(checked.cut, Some((2, 3)), "the quit cuts the check after two of three crates");
        let refused = |errors: &[(u32, String)]| errors.iter().any(|(k, e)| *k == b && e.contains("E0308"));
        assert!(refused(&checked.errors), "the cut keeps b's type mismatch: {:?}", checked.errors);

        CUT_AFTER.store(usize::MAX, Relaxed);
        APP_CHECK_CUT.store(false, Relaxed);
        let p = prepare();
        assert_eq!(selected(&p), [b, c], "the next check reuses a and selects b and c");
        let checked = check_prepared(up, p, Some(&session.runtime), CheckMode::Typeck);
        assert_eq!(checked.cut, None, "the resumed check runs to completion");
        assert!(refused(&checked.errors), "the resumed check still finds b's type mismatch: {:?}", checked.errors);
        assert_eq!(selected(&prepare()), [b], "only b remains after c finishes clean");
        std::mem::forget(u);
    }

    #[test]
    fn finish_app_check_cuts_the_check_unless_the_exit_holds_the_owner() {
        use super::{app_check_cut, app_check_done, check_waited, finish_app_check, APP_CHECK_CUT, APP_CHECK_THREAD, BESIDE};
        use std::sync::atomic::Ordering::Relaxed;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        // Isolate the run's globals and capture what the owner-held exit actually reported.
        const NAME: &str = "check::def_work_tests::finish_app_check_cuts_the_check_unless_the_exit_holds_the_owner";
        if std::env::var("RELAX_TEST_CHILD").as_deref() != Ok(NAME) {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--test-threads=1", "--nocapture"]).env("RELAX_TEST_CHILD", NAME));
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
            let exits: Vec<_> = stderr.lines().filter(|l| l.contains("the exiting thread holds the owner")).collect();
            assert_eq!(exits, ["relax: exiting with code 7 while the app check runs: the exiting thread holds the owner"]);
            let cuts: Vec<_> = stderr.lines().filter(|l| l.contains("the app check was cut at quit")).collect();
            assert_eq!(cuts, [
                "relax: the app check was cut at quit after 1 of 3 crates; it resumes next run",
                "relax: the app check was cut at quit after 2 of 3 crates; it resumes next run",
            ], "each cut reports its finished crates exactly once");
            return;
        }

        let holder = crate::waits::me();
        APP_CHECK_THREAD.store(holder, Relaxed);
        *BESIDE.0.lock().unwrap() = 1;
        super::APP_CHECK_RUNNING.store(true, std::sync::atomic::Ordering::Release);
        assert!(crate::owner::queued_note().contains("\"check\":1"));
        assert!(!check_waited(), "observing the check must not promote it");

        let (owner_tx, owner_rx) = mpsc::channel();
        let owner = std::thread::spawn(move || crate::owner::call(crate::owner::Class::Program, || {
            assert!(crate::run::exit_caller_holds_owner());
            owner_tx.send(finish_app_check(7)).unwrap();
        }));
        let own_code = owner_rx.recv_timeout(Duration::from_secs(5));

        let wait = |code| {
            let (tx, rx) = mpsc::channel();
            let waiter = std::thread::spawn(move || {
                let id = crate::waits::me();
                tx.send(id).unwrap();
                let code = finish_app_check(code);
                (code, crate::waits::of(id).is_none())
            });
            let id = rx.recv().unwrap();
            let start = Instant::now();
            let registered = loop {
                if crate::waits::of(id).is_some_and(|w| w.kind == crate::waits::Kind::Check && w.holder == holder && w.label == "the run's end")
                    && check_waited() && crate::preempt::ui_waits() {
                    break true;
                }
                if start.elapsed() >= Duration::from_millis(500) { break false; }
                std::thread::sleep(Duration::from_millis(1));
            };
            (waiter, registered)
        };
        let (waiter, registered) = wait(0);
        let width = super::check_width();
        let cut = APP_CHECK_CUT.load(Relaxed);
        app_check_cut(1, 3, true);
        let (error_code, cleared) = waiter.join().unwrap();
        owner.join().unwrap();
        assert_eq!(own_code.unwrap(), 7, "the owner-held exit keeps its code before the failing verdict");
        assert!(registered, "the parked exit must name the check thread and promote the check");
        assert!(cut, "the waiting exit must request a cut");
        assert_eq!(width, makepad_cpu_budget::cores().max(1) as usize, "a waited check's batches take every core");
        assert_eq!(error_code, 101, "the non-owner exit takes the failing verdict");
        assert!(cleared && !check_waited() && !crate::preempt::ui_waits(), "the row and promotion must clear");
        assert!(crate::owner::queued_note().contains("\"check\":0"));
        APP_CHECK_CUT.store(false, Relaxed);
        *BESIDE.0.lock().unwrap() = 1;
        super::APP_CHECK_RUNNING.store(true, std::sync::atomic::Ordering::Release);
        let (waiter, registered) = wait(6);
        let cut = APP_CHECK_CUT.load(Relaxed);
        app_check_cut(2, 3, false);
        assert_eq!(waiter.join().unwrap().0, 6, "a cut without errors preserves the waiting exit's code");
        assert!(registered && cut, "the second exit also waits and requests a cut");
        app_check_done(2);
        assert_eq!(finish_app_check(8), 8, "a clean verdict preserves the exit code");
        crate::owner::call(crate::owner::Class::Program, || assert_eq!(finish_app_check(9), 9));

        // A slice queued before the wait began counts from the wait's start.
        let counted0 = super::CHECK_SLICES[4].load(Relaxed);
        let old_at = super::CHECK_WAITED_AT.swap(crate::clock::wall_ns(), Relaxed);
        super::slice_queued(crate::clock::wall_ns().saturating_sub(5_000_000_000));
        let counted = super::CHECK_SLICES[4].load(Relaxed) - counted0;
        super::CHECK_WAITED_AT.store(old_at, Relaxed);
        assert!(counted < 1_000_000_000, "a slice's queue time before the wait began was counted: {counted} ns");
    }

    fn ice(said: &str) -> String {
        format!("ice: {said}")
    }

    /// (the signature pass reported any unwind as an internal error, these silent ones too)
    #[test]
    fn work_that_found_the_owner_busy_or_was_preempted_is_asked_again() {
        let mut tries = 0;
        let r = def_work(ice, || {
            tries += 1;
            match tries {
                1 => std::panic::resume_unwind(Box::new(crate::preempt::OwnerBusy)),
                2 => std::panic::resume_unwind(Box::new(crate::preempt::Preempted)),
                _ => tries,
            }
        });
        assert!(matches!(r, DefWork::Done(3)));
    }

    #[test]
    fn work_that_needs_a_file_says_so() {
        let r = def_work(ice, || -> u32 { std::panic::resume_unwind(Box::new(crate::preempt::NeedsLoad)) });
        assert!(matches!(r, DefWork::NeedsLoad));
    }

    #[test]
    fn a_fatal_diagnostic_is_the_definitions_error() {
        let r = def_work(ice, || -> u32 { std::panic::resume_unwind(Box::new(relax_types::infer::diagnostics::FatalError("overflow".to_string()))) });
        assert!(matches!(r, DefWork::Failed(e) if e == "overflow"));
    }

    #[test]
    fn a_panic_is_an_internal_error_and_says_what_it_said() {
        let r = def_work(ice, || -> u32 { panic!("the query's table has no {}", "entry") });
        assert!(matches!(r, DefWork::Failed(e) if e == "ice: the query's table has no entry"));
        let r = def_work(ice, || -> u32 { panic!("plain") });
        assert!(matches!(r, DefWork::Failed(e) if e == "ice: plain"));
    }
}

#[cfg(test)]
mod item_diagnostics_tests {
    use super::*;

    /// SYNTHETIC: no program is known whose only error reaches the session log inside an item
    /// check's window (a conflicting impl's E0119 comes from the overlap query during collection,
    /// before the check, and the check's own re-ask of it is deduplicated). The closure reports an
    /// error there and drains it, as a session drain would have: the item must not come out clean.
    #[test]
    fn a_drained_error_never_leaves_the_item_clean() {
        let path = std::env::temp_dir().join(format!("relax-item-diagnostics-{}.rs", std::process::id()));
        std::fs::write(&path, "#![no_std]\ntrait Tr {}\nstruct S;\nimpl Tr for S {}\n").unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let mut prog = Program::new(&session);
        prog.load_crate("item_diagnostics", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        std::fs::remove_file(&path).unwrap();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let d = (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|d| prog.def(*d).kind == DefKind::Impl).unwrap();
        assert!(def_item_errors(&prog, &tcx, d).messages().is_empty(), "the impl is clean without the injected error");
        let mut shown = Vec::new();
        let checked = with_item_diagnostics(&prog, &tcx, || {
            let errors = tcx.check_def_signature(&prog, d);
            tcx.dcx.report(relax_types::next_solver::fulfill::ObligationCause { body_id: d, span: 0 }, "injected into the item check's window".into());
            // the session's drain, between the report and the take
            shown.extend(tcx.dcx.drain_reported().0.into_iter().map(|e| e.message));
            errors
        });
        let messages = checked.messages();
        assert!(!messages.is_empty(), "a drained error must not leave the item clean (the drain showed {shown:?})");
        assert!(messages.iter().any(|m| m.contains("type checking failed due to previous errors: first error:") && m.contains("(already shown by the session)")), "{messages:?}");
    }
}

#[cfg(test)]
mod crate_level_tests {
    use super::*;

    /// A precompile runs the crate-level steps on the pool, a check on its own thread: both
    /// report the same errors in the same order.
    #[test]
    fn parallel_crate_level_steps_report_in_step_order() {
        let path = std::env::temp_dir().join(format!("relax-crate-level-{}.rs", std::process::id()));
        std::fs::write(&path, "#![no_std]\n\
            pub struct Twice;\npub struct Twice;\n\
            #[no_mangle] pub extern \"C\" fn one_symbol() {}\n\
            pub mod other { #[no_mangle] pub extern \"C\" fn one_symbol() {} }\n\
            pub fn unnamed(#[inline] x: u32) -> u32 { x }\n").unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let mut prog = Program::new(&session);
        prog.load_crate("crate_level", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        std::fs::remove_file(&path).unwrap();
        prog.resolve_imports();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let own = vec![true; prog.crates.len()];
        let found = |parallel| {
            let whole = WholeCrates { own: &own, all: &own, binaries: &[], entry: None, ranges: &CrateDefRanges::default(), attr_masks: None };
            let (errors, imports) = crate_level_errors(&prog, &tcx, whole, parallel, &mut StepTimes::new("test"));
            (errors.into_iter().map(|(stage, e)| format!("{stage:?} {e}")).collect::<Vec<_>>(), imports)
        };
        let serial = found(false);
        assert_eq!(serial.0.len(), 3, "errors of three steps: {serial:#?}");
        for _ in 0..8 { assert_eq!(found(true), serial); }
    }
}

#[cfg(test)]
mod materialize_tests {
    use super::*;

    /// Both `materialize` sites of a resident check, from a stored state: `sub::helper`'s facts
    /// stand alone in its crate's `BodyAgg`, and a published body holds references for it (what no
    /// body's check records today: lint_dead.rs `facts_held_by`). Each site publishes helper's
    /// stored facts beside them and takes the crate out of the replay together, so neither the
    /// constant its stored body reads (`SECRET`) nor the one the published references name
    /// (`EXTRA`) is dead.
    #[test]
    fn check_6a3_materialize_fallback_both_sites() {
        isolated_test!(check_6a3_materialize_fallback_both_sites);
        let dir = std::env::temp_dir().join(format!("relax-6a3-materialize-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.rs"), "#![no_std]\npub mod sub;\npub fn caller() {}\n").unwrap();
        std::fs::write(dir.join("sub.rs"), "const SECRET: u32 = 1;\nconst EXTRA: u32 = 2;\npub fn helper() -> u32 { SECRET }\n").unwrap();
        relax_front::macros::uses::clear();
        relax_front::macros::uses::record(true);
        relax_front::program::set_record_import_uses(true);
        crate::borrowck::event::set_check_scope();
        let mut session = crate::Session::default();
        session.options.source_eager = true;
        let sess = std::sync::Arc::new(session);
        let mut prog = Program::new(&sess);
        let cfg = crate::cfg::CfgSet::host(&sess, &[]);
        let app_path = dir.join("app.rs").to_string_lossy().into_owned();
        crate::borrowck::event::set_app_scope(vec![app_path.clone()]);
        let k = prog.load_crate("app", &app_path, 2021, cfg, Vec::new()).unwrap();
        prog.resolve_imports();
        prog.own_crates = vec![true; prog.crates.len()];
        for c in &mut prog.crates { c.validate = true; }
        prog.run_import_sim(&prog.own_crates.clone());
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        crate::syms::set_unit(&mut *u);
        let mut bank = ResidentBank::new(&u.prog, &[k]);
        let (code, ds) = check_resident(&mut u, k, &[k], Vec::new(), &mut bank);
        assert_eq!(code, 0, "{ds:?}");
        assert!(ds.iter().any(|d| d.message.contains("`EXTRA` is never used")) && !ds.iter().any(|d| d.message.contains("SECRET")), "{ds:?}");
        let def = |name: &str| (0..u.prog.defs.len() as u32).map(DefId)
            .find(|&d| u.prog.def(d).krate == k && u.prog.is_live_def(d) && u.prog.syms.str(u.prog.def(d).name) == name).unwrap();
        let (caller, helper, secret, extra) = (def("caller"), def("helper"), def("SECRET"), def("EXTRA"));
        assert!(bank.crates[k as usize].agg.as_ref().is_some_and(|a| a.refs.stands(helper)), "helper's stored facts stand alone");
        // (the replayed-together owners' stored facts, as the check's own `materialize` gives them)
        let materialize = |b: &ResidentBank, krate: u32| vec![(helper, b.crates[krate as usize].bodies[&helper].facts.clone())];
        let published = || HashMap::from([(k, HashSet::from([caller]))]);
        let own: Vec<bool> = (0..u.prog.crates.len()).map(|c| c == k as usize).collect();
        let replayed = vec![false; u.prog.crates.len()];
        // the constants the dead code pass reports, from what was published (no stored view)
        let dead = |u: &Unit| -> Vec<String> {
            let (_, reported, _) = relax_types::lint::capture_scoped(|| relax_types::lint_dead::finish_with(&u.prog, &u.tcx, &own, k, || true,
                &[], &replayed, None, &HashMap::new()));
            reported.into_iter().filter(|r| r.lint == "dead_code").map(|r| r.line).filter(|l| l.contains("SECRET") || l.contains("EXTRA")).collect()
        };
        relax_types::lint::enable();
        relax_types::lint::reset_sink();
        // (the control: helper's references published by no one, both constants are dead)
        relax_types::lint_dead::reset();
        relax_types::body_facts::publish(&u.prog, vec![(caller, Default::default())]);
        assert_eq!(dead(&*u).len(), 2, "without helper's facts both constants are dead");

        // site 1: the published facts hold references for helper
        let mut explicit = published();
        let mut facts = vec![(caller, relax_types::lint_dead::facts_held_by(helper, &[extra]))];
        materialize_fact_holders(&u.prog, &bank, &mut facts, &mut explicit, &materialize);
        assert!(!explicit.contains_key(&k), "site 1: the crate is no longer replayed together");
        let mut owners: Vec<DefId> = facts.iter().map(|(d, _)| *d).collect();
        assert!(owners.is_sorted(), "site 1: facts sorted by owner");
        owners.sort_unstable();
        let mut want = vec![caller, helper];
        want.sort_unstable();
        assert_eq!(owners, want, "site 1: helper's stored facts join the published ones");
        relax_types::lint_dead::reset();
        let before = relax_types::lint_dead::published_holders();
        relax_types::body_facts::publish(&u.prog, facts);
        assert!(relax_types::lint_dead::published_holders().get(&helper) > before.get(&helper), "site 1: helper's references published");
        assert_eq!(dead(&*u), Vec::<String>::new(), "site 1: neither SECRET ({secret:?}) nor EXTRA is dead");

        // site 2: references for helper published after the bodies' were
        relax_types::lint_dead::reset();
        let mut explicit = published();
        let before_bodies = relax_types::lint_dead::published_holders();
        relax_types::body_facts::publish(&u.prog, vec![(caller, relax_types::lint_dead::facts_held_by(helper, &[extra]))]);
        materialize_post_body_holders(&u.prog, &bank, &before_bodies, &mut explicit, &materialize);
        assert!(!explicit.contains_key(&k), "site 2: the crate is no longer replayed together");
        assert_eq!(dead(&*u), Vec::<String>::new(), "site 2: neither SECRET nor EXTRA is dead");

        // (an owner it publishes itself is no holder replayed together: nothing joins)
        let mut explicit = HashMap::from([(k, HashSet::from([caller, helper]))]);
        let mut facts = vec![(caller, relax_types::lint_dead::facts_held_by(helper, &[extra]))];
        materialize_fact_holders(&u.prog, &bank, &mut facts, &mut explicit, &materialize);
        assert!(explicit.contains_key(&k) && facts.len() == 1, "a published holder joins nothing");
        unsafe { crate::jit::retire_unit(&mut *u); }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod remarks_tests {
    use super::*;
    use crate::inspect::remarks::{gather, json, Kind};

    /// `check --remarks=<fn>`: a fn built at O3 in a check process (`o3_remarks`) has that
    /// build's remarks, and the schema 1 object carries them.
    #[test]
    fn o3_remarks_records_the_build_of_a_checked_fn() {
        isolated_test!(o3_remarks_records_the_build_of_a_checked_fn);
        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        session.options.live = true;
        session.options.t0_baseline = crate::options::Tier0Baseline::Off;
        let src = "#![no_std]\npub fn sum(v: &[u64], n: usize) -> u64 {\n    let mut s = 0;\n    let mut i = 0;\n    while i < n {\n        s += v[i];\n        i += 1;\n    }\n    s\n}\n";
        let (mut u, ids) = crate::jit::tests::unit_of_session("check_remarks", src, &["sum"], session);
        let up: *mut Unit = &mut *u;
        // SAFETY: an isolated unit, on its owner, running no code
        let (built, r) = crate::owner::call(crate::owner::Class::Program, || (unsafe { o3_remarks(up, ids[0]) }, gather(unsafe { &*up }, ids[0], Kind::All, Some(&[][..]))));
        built.unwrap();
        let bce: Vec<_> = r.bce.iter().map(|b| (b.0.line, b.2.reason)).collect();
        assert!(r.recorded && bce.iter().any(|b| b.0 == 6), "the check of v[i] at line 6: {bce:?}");
        let doc = json(&[r], Kind::All);
        let v = makepad_strict_json::parse(doc.as_bytes()).unwrap_or_else(|e| panic!("{e}: {doc}"));
        let f = &v.get("functions").and_then(|f| f.as_arr()).unwrap()[0];
        assert!(f.get("remarks_recorded").and_then(|x| x.as_bool()) == Some(true) && f.get("bce").and_then(|x| x.as_arr()).is_some_and(|b| !b.is_empty()), "{doc}");
        unsafe { crate::jit::retire_unit(&mut *u); }
    }
}

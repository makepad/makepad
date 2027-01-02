//! The proc-macro registry of the front end: the crate graph's proc-macro crates and the
//! macros they define (`#[proc_macro_derive]`, `#[proc_macro]`, `#[proc_macro_attribute]`,
//! found by a token scan of their files), the app graph with those crates stripped, and the
//! dispatch of a macro call to the runner. Running a macro is not the front end's: an embedder
//! installs a [`MacroRunner`] (Relax's JIT macro world, pmhost.rs); without one a call reports
//! that the macro needs a host.

use crate::crates::CrateUnit;
use crate::pm::{Span, TokenStream};
use std::cell::{Cell, RefCell};
use std::sync::Arc;

/// Runs proc macros (an embedder's macro host).
pub trait MacroRunner: Send + Sync {
    /// Whether this exact registered entry has a source-matched native implementation.
    fn native(&self, _entry: &Entry) -> bool { false }
    /// A source-matched token transform with no untracked external inputs.
    fn reusable(&self, _entry: &Entry) -> bool { false }
    /// Opt-in declaration contract for this exact source-matched entry.
    fn declaration_surface(&self, _entry: &Entry) -> bool { false }
    fn declare(&self, _sess: &std::sync::Arc<crate::Session>, _entry: &Entry,
        _attr: Option<&TokenStream>, _input: &TokenStream, _span: Span) -> Result<TokenStream, String> {
        Err("macro has no declaration surface".into())
    }
    /// The crate graph was registered (its source-matched native entries are known from now).
    fn registered(&self, _sess: &std::sync::Arc<crate::Session>) -> Result<(), String> { Ok(()) }
    /// The registered graph's load will expand macros: a runner may start building what it needs.
    fn prewarm(&self, sess: &std::sync::Arc<crate::Session>) -> Result<(), String>;
    /// Runs macro fn `entry` on `input`.
    fn call(&self, sess: &std::sync::Arc<crate::Session>, entry: &Entry, input: &TokenStream, call_span: Span) -> Result<TokenStream, String>;
    /// Runs attribute macro fn `entry` on its arguments `attr` and the item `item`.
    fn call_attr(&self, sess: &std::sync::Arc<crate::Session>, entry: &Entry, attr: &TokenStream, item: &TokenStream, call_span: Span) -> Result<TokenStream, String>;
}

thread_local! {
    static DECLARATIONS: Cell<bool> = const { Cell::new(false) };
}
pub(crate) fn declaring() -> bool { DECLARATIONS.with(Cell::get) }

static RUNNER: std::sync::OnceLock<&'static dyn MacroRunner> = std::sync::OnceLock::new();

/// Installs the macro runner (once per process; later calls are ignored).
pub fn set_runner(r: &'static dyn MacroRunner) {
    let _ = RUNNER.set(r);
}

fn no_runner(e: &Entry) -> String {
    format!("proc macro `{}` needs a macro host to run (this front end runs no code)", e.fname)
}

#[derive(Clone)]
pub struct UnitInfo {
    pub name: String,
    pub src_path: String,
    pub edition: u16,
    pub features: Vec<String>,
    pub deps: Vec<(usize, String)>,
    pub proc_macro: bool,
    pub harness: bool,
    /// a registry/git package (CrateUnit::registry): third-party, its macros confined under
    /// sandbox::Policy::Sandboxed
    pub registry: bool,
    pub cfgs: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl UnitInfo {
    /// The unit as a node of the macro world's graph (the host side), with its effective cfg set;
    /// its `deps` index the registered units (crates::crate_envs over all of them).
    pub fn host_node<'a>(&'a self, cfg: &'a [String]) -> crate::crates::CrateNode<'a> {
        crate::crates::CrateNode { name: &self.name, version: "", registry: self.registry, root: &self.src_path, edition: self.edition,
            proc_macro: self.proc_macro, bin: false, harness: self.harness, host: true, features: &self.features, cfg, env: &self.env, deps: &self.deps }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    Derive,
    Bang,
    Attr,
}

#[derive(Clone)]
pub struct Entry {
    pub unit: usize,
    pub fname: String,
    pub kind: Kind,
}

#[derive(Clone, Default)]
pub struct Reg {
    pub units: Vec<UnitInfo>,
    pub std_dir: String,
    /// derive name -> macro fn
    pub derives: Vec<(String, Entry)>,
    /// function-like and attribute macros
    pub macros: Vec<(String, Entry)>,
    /// derive name -> its helper attributes (`attributes(..)` of proc_macro_derive)
    pub helpers: Vec<(usize, String, Vec<String>)>,
    /// Application dependency edges for caller-side macro lookup. `units` keeps
    /// the distinct host graph used to compile and execute the macros themselves.
    pub target_deps: std::collections::HashMap<usize, Vec<(usize, String)>>,
    /// (crate name, host side) -> the units its unit(s) reach through their caller edges
    /// (transitively; memoised)
    pub reach: std::collections::HashMap<(String, bool), Vec<bool>>,
    /// root file of a proc-macro crate's dependency -> the `macro_rules!` definitions of its
    /// files (memoised for one scan round: every proc-macro crate asks syn's again)
    pub dep_macro_defs: std::collections::HashMap<String, std::sync::Arc<Vec<crate::macros::MacroDef>>>,
}

impl Reg {
    /// The dependency edges of `unit` as a caller there sees them: the program's (target)
    /// edges, or on the host side (a crate of the macro world) the unit's own. Cargo builds a
    /// crate a proc macro uses as a host unit with that side's features and dependencies
    /// (cargo reference features.md#feature-resolver-version-2), so a macro crate one side
    /// imports can be missing from the other.
    fn caller_deps(&self, unit: usize, host: bool) -> &[(usize, String)] {
        if host {
            return &self.units[unit].deps;
        }
        self.target_deps.get(&unit).map_or(&self.units[unit].deps, Vec::as_slice)
    }
}

/// The units in the dependency closure of the unit(s) named `krate` on one side, themselves
/// included. A name no unit has (core, alloc, std, proc_macro: never cargo units) reaches nothing.
fn reach<'a>(reg: &'a mut Reg, krate: &str, host: bool) -> &'a [bool] {
    let key = (krate.to_string(), host);
    if !reg.reach.contains_key(&key) {
        let mut seen = vec![false; reg.units.len()];
        let mut stack: Vec<usize> = (0..reg.units.len()).filter(|&i| reg.units[i].name == krate).collect();
        while let Some(i) = stack.pop() {
            if std::mem::replace(&mut seen[i], true) {
                continue;
            }
            stack.extend(reg.caller_deps(i, host).iter().map(|d| d.0));
        }
        reg.reach.insert(key.clone(), seen);
    }
    &reg.reach[&key]
}

/// Can a macro lookup from one of `krates` land on a hosted entry (one the runner has no
/// source-matched native implementation for)? True when such an entry's crate is in a crate's
/// dependency closure (`reach`, the scope `resolve_entry` falls back to). It reads the registered
/// graph only, so it is the same answer whether the load parsed those crates or restored them
/// (relax issue 223: a live session that restored its crates ran none of their hosted macros).
pub fn hosted_reachable(krates: &[&str]) -> bool {
    // (the entries are asked outside REG's lock: the runner's answer reads a graph of its own)
    let entries = REG.with(|r| r.borrow().as_ref().map(|reg| reg.derives.iter().chain(&reg.macros).map(|(_, e)| e.clone()).collect::<Vec<_>>()).unwrap_or_default());
    let runner = RUNNER.get();
    let hosted: Vec<usize> = entries.iter().filter(|e| !runner.is_some_and(|x| x.native(e))).map(|e| e.unit).collect();
    if hosted.is_empty() {
        return false;
    }
    REG.with(|r| {
        let mut b = r.borrow_mut();
        let Some(reg) = b.as_mut() else { return false };
        krates.iter().any(|k| {
            let rc = reach(reg, k, false);
            hosted.iter().any(|&u| rc.get(u).copied().unwrap_or(false))
        })
    })
}

/// Resolves proc-macro `name` of `kind` as crate `krate` sees it:
/// Tier 1: direct proc-macro dependency of `krate`
/// Tier 2: 1-hop library wrapper dependency of `krate` (`krate -> wrapper -> proc_macro`)
/// Tier 3: transitive dependency closure of `krate`
/// A crate the macro world builds (`world_builder`) is the host side of its package and sees the
/// macros of its host dependencies, those the proc macro's features turn on.
fn resolve_entry(reg: &mut Reg, krate: &str, name: &str, kind: Kind) -> Option<Entry> {
    let host = world_builder();
    let hits: Vec<Entry> = match kind {
        Kind::Derive => reg.derives.iter().filter(|(n, _)| n == name).map(|x| x.1.clone()).collect(),
        _ => reg.macros.iter().filter(|(n, e)| n == name && e.kind == kind).map(|x| x.1.clone()).collect(),
    };
    if hits.is_empty() {
        return None;
    }
    let u_idxs: Vec<usize> = if krate.is_empty() {
        Vec::new()
    } else {
        (0..reg.units.len()).filter(|&i| reg.units[i].name == krate).collect()
    };
    if u_idxs.is_empty() {
        // Only callers without a crate context use the global registry. A
        // sysroot crate absent from this graph has no proc-macro dependencies.
        return if krate.is_empty() && kind != Kind::Attr { hits.into_iter().next() } else { None };
    }
    if let Some(e) = hits.iter().find(|e| u_idxs.contains(&e.unit) || u_idxs.iter().any(|&u| reg.caller_deps(u, host).iter().any(|&(d, _)| d == e.unit))) {
        return Some(e.clone());
    }
    if let Some(e) = hits.iter().find(|e| u_idxs.iter().any(|&u| reg.caller_deps(u, host).iter().any(|&(d, _)| reg.caller_deps(d, host).iter().any(|&(dd, _)| dd == e.unit)))) {
        return Some(e.clone());
    }
    let rc = reach(reg, krate, host);
    hits.into_iter().find(|e| rc[e.unit])
}

/// Attribute macro `name` as crate `krate` sees it: an entry of a proc-macro crate in `krate`'s
/// dependency closure (rustc: the macro has to be nameable in the invoking crate). A crate
/// whose closure holds no proc-macro crate, such as std's own crates, has no attribute macros
/// at all: core's inert `#[unstable]` stays an attribute when the graph holds the
/// `instability` crate, which exports an attribute macro of that name.
pub(crate) fn attr_entry_for(krate: &str, name: &str) -> Option<Entry> {
    if in_world() { return None; }
    REG.with(|r| {
        let mut b = r.borrow_mut();
        resolve_entry(b.as_mut()?, krate, name, Kind::Attr)
    })
}

/// The names of the registered proc macros (derives, function-like and attribute macros), each
/// once: what any module can export in the macro namespace besides its `macro_rules!`.
pub(crate) fn proc_macro_names() -> Vec<String> {
    if in_world() { return Vec::new(); }
    registered_macro_names()
}

/// All names recognized by `has_macro`, including during the macro world's own load.
pub(crate) fn registered_macro_names() -> Vec<String> {
    REG.with(|r| {
        let r = r.borrow();
        let Some(r) = r.as_ref() else { return Vec::new() };
        let mut names: Vec<String> = r.derives.iter().chain(&r.macros).map(|(n, _)| n.clone()).collect();
        names.sort_unstable();
        names.dedup();
        names
    })
}

/// Every proc macro this crate itself exports, in the order `exported_proc_macro` searches them.
pub(crate) fn exported_proc_macros(krate: &str) -> Vec<(String, Entry)> {
    if in_world() { return Vec::new(); }
    REG.with(|r| {
        let r = r.borrow();
        let Some(r) = r.as_ref() else { return Vec::new() };
        r.derives.iter().chain(&r.macros).filter(|(_, e)| r.units[e.unit].name == krate).cloned().collect()
    })
}

/// A proc macro exported by this crate itself, rather than by a dependency.
pub(crate) fn exported_proc_macro(krate: &str, name: &str, kind: Kind) -> Option<Entry> {
    if in_world() { return None; }
    REG.with(|r| {
        let r = r.borrow();
        let r = r.as_ref()?;
        r.derives.iter().chain(&r.macros).find(|(n, e)| n == name && e.kind == kind && r.units[e.unit].name == krate).map(|(_, e)| e.clone())
    })
}

/// Boot cost of the host (for the measurements in builtins-lane.md).
#[derive(Default, Clone, Copy, Debug)]
pub struct HostStats {
    pub world_ns: u64,
    pub calls: u64,
    pub call_ns: u64,
    pub encode_ns: u64,
    pub out_bytes: u64,
    pub failed: u64,
    /// JIT compile of the macro crates' fns (CPU: typeck + lower + opt + codegen), compiled count
    pub compile_ns: u64,
    pub compiled: u64,
    /// output bytes -> tokens
    pub decode_ns: u64,
    /// tokens -> source text, and lex + parse of the expansions (builtins / parser)
    pub render_ns: u64,
    pub parse_ns: u64,
    pub text_bytes: u64,
    /// derive sites the parser found expanded ahead (in parallel) / expanded on the spot
    pub pre_hits: u64,
    pub pre_misses: u64,
    /// wall time of the parallel pre-expansion
    pub pre_wall_ns: u64,
}

pub fn add_pre(hit: bool) {
    STATS.with(|s| {
        let mut x = s.get();
        if hit {
            x.pre_hits += 1;
        } else {
            x.pre_misses += 1;
        }
        s.set(x);
    });
}

pub fn add_pre_wall(ns: u64) {
    STATS.with(|s| {
        let mut x = s.get();
        x.pre_wall_ns += ns;
        s.set(x);
    });
}

/// Derive expansions that failed, distinct by (file, item position, derive): a failed derive
/// leaves only a `compile_error!` at the item, so what it generates is missing from the program
/// (rustc would reject the program). Reported by `makepad run` / `--check` (run.rs).
static DERIVE_FAILED: relax_session::sync::Mutex<Option<(std::collections::HashSet<(String, u32, String)>, Vec<String>)>> = relax_session::sync::Mutex::new(None);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeriveFailure {
    pub path: String,
    pub item_lo: u32,
    pub line: u32,
    pub col: u32,
    pub name: String,
    pub msg: String,
}

thread_local! {
    static CAPTURE: RefCell<Option<Vec<DeriveFailure>>> = const { RefCell::new(None) };
}

struct CaptureGuard(Option<Vec<DeriveFailure>>);

impl CaptureGuard {
    fn replace(next: Option<Vec<DeriveFailure>>) -> Self {
        Self(CAPTURE.with(|slot| slot.replace(next)))
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) { CAPTURE.with(|slot| *slot.borrow_mut() = self.0.take()); }
}

/// Keeps a parse's failures with its result until the loader decides whether to publish it.
pub fn capture_derive_failures<R>(f: impl FnOnce() -> R) -> (R, Vec<DeriveFailure>) {
    let _restore = CaptureGuard::replace(Some(Vec::new()));
    let result = f();
    (result, CAPTURE.with(|slot| slot.take().expect("active derive failure capture")))
}

/// The loader has accepted this parse, even if the load ran inside another capture.
pub fn commit_derive_failures(failures: Vec<DeriveFailure>) {
    if failures.is_empty() { return; }
    record_global(failures);
}

pub fn derive_failed(path: &str, item_lo: u32, line: u32, col: u32, name: &str, msg: &str) {
    if declaring() { return; }
    let failure = DeriveFailure { path: path.into(), item_lo, line, col, name: name.into(), msg: msg.into() };
    CAPTURE.with(|slot| {
        if let Some(buf) = slot.borrow_mut().as_mut() {
            buf.push(failure);
            return;
        }
        record_global([failure]);
    });
}

fn record_global(failures: impl IntoIterator<Item = DeriveFailure>) {
    let mut g = DERIVE_FAILED.lock().unwrap_or_else(|e| e.into_inner());
    let (seen, msgs) = g.get_or_insert_with(Default::default);
    for f in failures {
        if seen.insert((f.path.clone(), f.item_lo, f.name.clone())) {
            let text = format!("derive({}) failed: {}", f.name, f.msg);
            msgs.push(crate::diag::record(format!("{}: {}", f.path, text),
                crate::diag::Diagnostic::new("macro", &f.path, f.line, f.col, text)));
        }
    }
}

/// Every derive failure so far (one line each).
pub fn derive_failures() -> Vec<String> {
    DERIVE_FAILED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or_else(Vec::new, |x| x.1.clone())
}

/// Forgets every derive failure and its dedup key, the registry stays: a check that loads its
/// crates again in the same process (run.rs cmd_run_inner's retry) reports that load's alone.
pub fn clear_all_derive_failures() {
    *DERIVE_FAILED.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// A warm check replaces failures belonging to reparsed files, including their dedup keys.
pub fn clear_derive_failures(paths: &[String]) {
    if let Some((seen, msgs)) = DERIVE_FAILED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        seen.retain(|(p, _, _)| !paths.contains(p));
        msgs.retain(|m| !paths.iter().any(|p| m.starts_with(&format!("{}:", p))));
    }
}

#[cfg(test)]
pub(crate) struct FailurePath(pub(crate) &'static str);

#[cfg(test)]
impl FailurePath {
    pub(crate) fn messages(&self) -> Vec<String> {
        let prefix = format!("{}:", self.0);
        derive_failures().into_iter().filter(|message| message.starts_with(&prefix)).collect()
    }
}

#[cfg(test)]
impl Drop for FailurePath {
    fn drop(&mut self) { clear_derive_failures(&[self.0.to_owned()]); }
}

#[test]
fn captured_derive_failures_stay_out_of_global_table_until_committed() {
    let path = FailurePath("derive_capture_commit.rs");
    let name = "__Slice2CommitDerive";
    let ((), failures) = capture_derive_failures(|| derive_failed(path.0, 10, 2, 1, name, "err"));
    assert!(path.messages().is_empty(), "capture published the failure");
    assert_eq!(failures, [DeriveFailure {
        path: path.0.into(), item_lo: 10, line: 2, col: 1, name: name.into(), msg: "err".into(),
    }]);
    let ((), outer) = capture_derive_failures(|| commit_derive_failures(failures));
    assert!(outer.is_empty(), "a surrounding capture intercepted the commit");
    assert_eq!(path.messages(), [format!("{}: derive({name}) failed: err", path.0)]);
}

#[test]
fn capture_derive_failures_restores_on_panic() {
    let inside = FailurePath("derive_capture_unwind.rs");
    let after = FailurePath("derive_after_unwind.rs");
    let name = "__Slice2UnwindDerive";
    let ((), outer) = capture_derive_failures(|| {
        let unwound = std::panic::catch_unwind(|| capture_derive_failures(|| {
            derive_failed(inside.0, 1, 1, 2, name, "discarded");
            panic!("unwind a speculative parse");
        }));
        assert!(unwound.is_err());
        assert!(inside.messages().is_empty(), "unwinding published the inner failure");
        derive_failed(inside.0, 2, 1, 3, name, "outer");
    });
    assert_eq!(outer.len(), 1, "unwinding did not restore the outer capture");
    assert_eq!(outer[0].msg, "outer");
    derive_failed(after.0, 0, 1, 1, name, "after");
    assert_eq!(after.messages(), [format!("{}: derive({name}) failed: after", after.0)]);
}

/// Adds to the host's stats (render/parse time is measured by builtins and the parser).
pub fn add_stats(render_ns: u64, parse_ns: u64, text_bytes: u64) {
    STATS.with(|s| {
        let mut x = s.get();
        x.render_ns += render_ns;
        x.parse_ns += parse_ns;
        x.text_bytes += text_bytes;
        s.set(x);
    });
}

thread_local! {
    /// this thread builds the world, or parses its crates (the builder's parse pool): a hosted
    /// macro met there is left alone (it would wait for the world being built)
    static IN_WORLD: Cell<bool> = const { Cell::new(false) };
    /// this thread works for the macro world's build (the builder, or a parse worker on one of
    /// the world's crates): a macro the boot world lacks must not wait for that build (pmhost)
    static WORLD_BUILDER: Cell<bool> = const { Cell::new(false) };
    /// the invoking crate during a proc-macro expansion (`run_derive_entry`, `run_attr`,
    /// `run_bang_in`): its CALL_KRATES index plus one, 0 for none. A plain number has no
    /// destructor, so it reads the same inside any other thread-local's destructor: a program's
    /// `std::env::var` asks it (pmhost `relax_pm_getenv`) wherever it runs, its thread's end too.
    static CALL_KRATE: Cell<u32> = const { Cell::new(0) };
}

/// The calling crates CALL_KRATE indexes: one entry per name and graph node (crates::CrateEnv;
/// None: a crate known by its name alone), for the process's life (an index a thread holds stays
/// valid). An entry's environment is fixed by its node, so a later run finds it as it was.
static CALL_KRATES: relax_session::sync::Mutex<Vec<(String, Option<Arc<crate::crates::CrateEnv>>)>> = relax_session::sync::Mutex::new(Vec::new());

pub struct CallKrateGuard(u32);

impl Drop for CallKrateGuard {
    fn drop(&mut self) {
        CALL_KRATE.with(|c| c.set(self.0));
    }
}

/// Makes `krate`, known by its name alone, the calling crate of the proc macros this thread runs
/// until the guard drops (with_call_node).
pub fn with_call_krate(krate: &str) -> CallKrateGuard {
    with_call_node(krate, None)
}

/// with_call_krate for a crate with its graph node: `env`, whose environment the macros read
/// (call_krate_env). Another thread that takes over the call takes both (current_call_env).
pub fn with_call_node(krate: &str, env: Option<&Arc<crate::crates::CrateEnv>>) -> CallKrateGuard {
    let index = if krate.is_empty() {
        0
    } else {
        let node = env.map(|e| e.node());
        let mut callers = CALL_KRATES.lock().unwrap_or_else(|e| e.into_inner());
        match callers.iter().position(|(n, e)| n == krate && e.as_ref().map(|e| e.node()) == node) {
            Some(i) => i as u32 + 1,
            None => {
                callers.push((krate.to_string(), env.cloned()));
                callers.len() as u32
            }
        }
    };
    CallKrateGuard(CALL_KRATE.with(|c| c.replace(index)))
}

/// The calling crate's name and, when it has one, its graph node environment.
fn current_call() -> Option<(String, Option<Arc<crate::crates::CrateEnv>>)> {
    match CALL_KRATE.with(|c| c.get()) {
        0 => None,
        i => Some(CALL_KRATES.lock().unwrap_or_else(|e| e.into_inner())[i as usize - 1].clone()),
    }
}

pub fn current_call_krate() -> String {
    current_call().map(|(krate, _)| krate).unwrap_or_default()
}

/// The calling crate's graph node environment (None: none, or a crate known by its name alone).
pub fn current_call_env() -> Option<Arc<crate::crates::CrateEnv>> {
    current_call().and_then(|(_, env)| env)
}

pub fn call_krate_env(key: &str) -> Option<String> {
    let Some((krate, env)) = current_call() else { return None };
    if krate.is_empty() {
        return None;
    }
    // a graph node's environment answers alone: its own variables and cargo's `[env]`, both part
    // of its identity (no late input to note, but for OUT_DIR, whose run dir is none of it); the
    // caller falls back to the process environment
    if let Some(env) = env {
        let value = env.get(key);
        if key == "OUT_DIR" && value.is_some() {
            crate::crates::note_late_input_in(Some(&env), &krate, crate::sip::LATE_ENV, key, value.map(str::as_bytes));
            crate::crates::note_out_dir_value(Some(&env), &krate, 0);
        }
        return value.map(str::to_string);
    }
    if let Some(v) = crate::crates::crate_env_registered(&krate, key) {
        return Some(v);
    }
    // the crate's cargo variables, then cargo's `[env]` configuration (rustc, which runs the
    // macro, has both); the caller falls back to the process environment
    let own = REG.with(|r| {
        let b = r.borrow();
        let reg = b.as_ref()?;
        let u = reg.units.iter().find(|u| u.name == krate)?;
        if let Some((_, v)) = u.env.iter().find(|(k, _)| k == key) {
            return Some(v.clone());
        }
        match key {
            "CARGO_MANIFEST_DIR" => {
                let p = std::path::Path::new(&u.src_path);
                for dir in p.ancestors().skip(1) {
                    if crate::vfs::exists(dir.join("Cargo.toml")) {
                        return Some(dir.to_string_lossy().into_owned());
                    }
                }
                p.parent().map(|d| d.to_string_lossy().into_owned())
            }
            "CARGO_CRATE_NAME" => Some(crate::crates::base_crate_name(&krate).to_string()),
            "CARGO_PKG_NAME" => Some(crate::crates::base_crate_name(&krate).replace('_', "-")),
            _ => None,
        }
    });
    own.or_else(|| {
        // cargo's `[env]`: a checkout's configuration, in no key; noted as the crate's late input
        // (present or absent: another checkout may set it), checked by its stores' ledgers
        let v = crate::crates::config_env_value(key);
        crate::sip::note_late_input(&krate, crate::sip::LATE_CONFIG_ENV, key, v.as_deref().map(|x| x.as_bytes()));
        v
    })
}

/// The registry and the stats are process-wide: files parse on worker threads too.
pub struct Shared<T> {
    cell: relax_session::sync::Mutex<RefCell<Option<T>>>,
    /// how many registrations wrote it
    generation: std::sync::atomic::AtomicU64,
}

impl<T> Shared<T> {
    const fn new() -> Self { Self { cell: relax_session::sync::Mutex::new(RefCell::new(None)), generation: std::sync::atomic::AtomicU64::new(0) } }

    /// An answer read after this holds while it returns the same number.
    pub(crate) fn generation(&self) -> u64 { self.generation.load(std::sync::atomic::Ordering::Acquire) }

    pub fn with<R>(&self, f: impl FnOnce(&RefCell<Option<T>>) -> R) -> R {
        f(&self.cell.lock().unwrap())
    }
}

pub static REG: Shared<Reg> = Shared::new();

/// Registrations run one at a time, from their clone of REG to their write. A domain started into
/// a running program registers its graph on its own load thread (the HAL host starts one per
/// domain), and two such loads at once cloned the same registry: the later write dropped the
/// other's units and entries for the rest of the process (its derives and macros not found).
/// Taken by load threads only, never the UI thread, and separate from REG's lock, which lookups
/// take briefly. The held region parses the new proc-macro crates (scan_entries: file reads,
/// lexing, cfg evaluation, macro_rules expansion, short trace and file-system locks) and waits on
/// nothing another load can hold up: no owner request, pool or compile job, domain or proc macro.
static REGISTER: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());

/// The steps of a registration a test's hook sees (IN_REGISTER).
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Debug)]
enum RegisterStep {
    /// about to take the registration lock
    Locking,
    /// the registry cloned, its write still ahead
    Cloned,
}

#[cfg(test)]
thread_local! {
    /// This thread's hook at each step of its registrations.
    static IN_REGISTER: RefCell<Option<Box<dyn FnMut(RegisterStep)>>> = RefCell::new(None);
}

#[cfg(test)]
fn register_step(step: RegisterStep) {
    IN_REGISTER.with(|h| if let Some(f) = h.borrow_mut().as_mut() { f(step) });
}

/// A registry and registration lock of a test's own (the process's REG is replaced by any other
/// test's load at any time).
#[cfg(test)]
fn test_registry() -> (Shared<Reg>, relax_session::sync::Mutex<()>) {
    (Shared::new(), relax_session::sync::Mutex::new(()))
}

static STATS_CELL: Shared<HostStats> = Shared::new();

/// `STATS.with(|s| ..)` over the shared stats (a copy in a Cell, written back).
pub struct StatsAccess;
pub static STATS: StatsAccess = StatsAccess;

impl StatsAccess {
    pub fn with<R>(&self, f: impl FnOnce(&Cell<HostStats>) -> R) -> R {
        STATS_CELL.with(|c| {
            let mut c = c.borrow_mut();
            let cell = Cell::new(c.unwrap_or_default());
            let r = f(&cell);
            *c = Some(cell.get());
            r
        })
    }
}

/// Does this thread build the world (its parse pool inherits it: preload::start)?
pub fn in_world() -> bool {
    IN_WORLD.with(|w| w.get())
}

pub fn set_in_world(v: bool) {
    IN_WORLD.with(|w| w.set(v));
}

pub fn world_builder() -> bool {
    WORLD_BUILDER.with(|w| w.get())
}

pub fn set_world_builder(v: bool) {
    WORLD_BUILDER.with(|w| w.set(v));
}

/// Index of function-like proc macro `name` of the registered graph (builtins' HOSTED ids).
pub fn bang_index(name: &str) -> Option<usize> {
    if in_world() {
        return None;
    }
    REG.with(|r| r.borrow().as_ref().and_then(|r| r.macros.iter().position(|(n, e)| n == name && e.kind == Kind::Bang)))
}

/// Index of the function-like proc macro whose entry point is `entry`.
pub fn bang_index_of(entry: &Entry) -> Option<usize> {
    if in_world() {
        return None;
    }
    REG.with(|r| r.borrow().as_ref().and_then(|r| r.macros.iter().position(|(_, e)| e.kind == Kind::Bang && e.unit == entry.unit && e.fname == entry.fname)))
}

/// Index of function-like proc macro `name` as crate `krate` sees it (`resolve_entry`).
pub fn bang_index_for(krate: &str, name: &str) -> Option<usize> {
    if in_world() {
        return None;
    }
    REG.with(|r| {
        let mut b = r.borrow_mut();
        let reg = b.as_mut()?;
        let e = resolve_entry(reg, krate, name, Kind::Bang)?;
        reg.macros.iter().position(|(n, ex)| n == name && ex.unit == e.unit && ex.fname == e.fname && ex.kind == Kind::Bang)
    })
}

/// Hosted proc macros re-run on every edited input unless their package is a
/// pure token transformation the host binary vouches for (`set_pure_crates`), or
/// the runner certifies the entry as a token transform. Their expansion is a
/// function of the item's tokens and spans, which the reuse key covers.
static PURE_CRATES: std::sync::OnceLock<&'static [&'static str]> = std::sync::OnceLock::new();

/// The proc-macro crates the host binary has audited as pure token transforms (they read no
/// filesystem, environment, clock or process state), once, before any crate graph loads
/// (relax_runner Host.pure_macro_crates). A crate never certifies itself. None (the bare
/// runner): every hosted macro re-runs on each edited input, slower, never stale.
pub fn set_pure_crates(crates: &'static [&'static str]) {
    let _ = PURE_CRATES.set(crates);
}

fn pure_crate(name: &str) -> bool {
    relax_base::host::init();
    PURE_CRATES.get().is_some_and(|c| c.contains(&name))
}

/// The runner explicitly vouches for this resolved workspace producer.
/// A matching exported derive name alone says nothing about its inputs.
pub fn pure_producer(entry: &Entry) -> bool {
    REG.with(|r| r.borrow().as_ref().and_then(|r| r.units.get(entry.unit))
        .is_some_and(|u| u.proc_macro && !u.registry && pure_crate(&u.name)))
}

pub fn reusable_bang(i: usize) -> bool {
    let entry = REG.with(|r| r.borrow().as_ref().and_then(|r| r.macros.get(i).map(|(_, e)| e.clone())));
    entry.as_ref().is_some_and(|e| RUNNER.get().is_some_and(|r| r.reusable(e)))
}
pub fn reusable_derive(name: &str) -> bool {
    let (entry, pure) = REG.with(|r| r.borrow().as_ref().and_then(|r| r.derives.iter().find(|(n, _)| n == name)
        .map(|(_, e)| (Some(e.clone()), pure_crate(&r.units[e.unit].name)))).unwrap_or((None, false)));
    pure || entry.as_ref().is_some_and(|e| RUNNER.get().is_some_and(|r| r.reusable(e)))
}

/// Is the resolved attribute a pure token transform (derive rule)?
pub fn reusable_attr(entry: &Entry) -> bool {
    let pure = REG.with(|r| r.borrow().as_ref().is_some_and(|r| pure_crate(&r.units[entry.unit].name)));
    pure || RUNNER.get().is_some_and(|r| r.reusable(entry))
}

/// Runs function-like proc macro `i` (bang_index) on `input` in crate `krate`.
/// `env`: the calling crate's graph node (with_call_node).
pub fn run_bang_in(sess: &std::sync::Arc<crate::Session>, krate: &str, env: Option<&Arc<crate::crates::CrateEnv>>, i: usize, input: TokenStream, call_span: Span) -> Result<TokenStream, String> {
    let e = REG.with(|r| r.borrow().as_ref().and_then(|r| r.macros.get(i).map(|x| x.1.clone()))).ok_or("unknown proc macro")?;
    if in_world() {
        return Err("a proc macro used while the macro world itself is being built".to_string());
    }
    let _krate = with_call_node(krate, env);
    let _outside = crate::parse_work::outside();
    let _capture = CaptureGuard::replace(None);
    match RUNNER.get() {
        Some(r) if declaring() => r.declare(sess, &e, None, &input, call_span),
        Some(r) => r.call(sess, &e, &input, call_span),
        None => Err(no_runner(&e)),
    }
}

pub fn trace() -> bool {
    crate::preload::relax_trace().map_or(false, |t| t.split(',').any(|x| x == "pmhost"))
}

pub fn stats() -> HostStats {
    STATS.with(|s| s.get())
}

/// The loader's crate graph and std dir (before loading crates).
///
/// `additive`: another program's graph joins the one registered (a domain started into a running
/// unit, domain.rs): units the registry has already (same name, source, edition, features) keep
/// their index, new ones are appended with their dependencies mapped, and only new proc-macro
/// units are scanned for entries. The index of every earlier unit and entry stays valid.
fn register(sess: &std::sync::Arc<crate::Session>, units: &[CrateUnit], std_dir: &str, additive: bool) -> Result<(), String> {
    register_in(&REG, &REGISTER, sess, units, std_dir, additive);
    if let Some(r) = RUNNER.get() {
        // a world built during the program's load takes its core/alloc/std from that load
        r.registered(sess)?;
        // (a program started into a running one has its std loaded already)
        if !additive {
            crate::program::share_std_begin();
        }
    }
    Ok(())
}

/// `register`'s update of the registry in `cell`, one registration at a time behind `one` (REG
/// and REGISTER; a test passes its own).
fn register_in(cell: &Shared<Reg>, one: &relax_session::sync::Mutex<()>, sess: &std::sync::Arc<crate::Session>, units: &[CrateUnit], std_dir: &str, additive: bool) {
    #[cfg(test)]
    register_step(RegisterStep::Locking);
    // a registration that panicked wrote nothing: the registry is as it was
    let _one = one.lock().unwrap_or_else(|e| e.into_inner());
    let mut reg = if additive { cell.with(|r| r.borrow().clone()).unwrap_or_default() } else { Reg::default() };
    #[cfg(test)]
    register_step(RegisterStep::Cloned);
    reg.std_dir = std_dir.to_string();
    // the dependency closures are computed again for the new units
    reg.reach.clear();
    // unit index of the graph -> unit index in the registry
    let mut map = vec![usize::MAX; units.len()];
    let mut fresh = Vec::new();
    for (i, u) in units.iter().enumerate() {
        let features = u.host.as_ref().map_or(&u.features, |h| &h.features);
        let same = if additive {
            reg.units.iter().position(|r| r.name == u.name && r.src_path == u.src_path && r.edition == u.edition && &r.features == features && r.proc_macro == u.proc_macro && r.harness == u.harness && r.registry == u.registry)
        } else {
            None
        };
        map[i] = same.unwrap_or_else(|| {
            reg.units.push(UnitInfo { name: String::new(), src_path: String::new(), edition: 0, features: Vec::new(), deps: Vec::new(), proc_macro: false, harness: false, registry: false, cfgs: Vec::new(), env: Vec::new() });
            fresh.push(i);
            reg.units.len() - 1
        });
    }
    for &i in &fresh {
        let u = &units[i];
        let (features, deps) = u.host.as_ref().map_or((&u.features, &u.deps), |h| (&h.features, &h.deps));
        reg.units[map[i]] = UnitInfo { name: u.name.clone(), src_path: u.src_path.clone(), edition: u.edition, features: features.clone(), deps: deps.iter().map(|(d, n)| (map[*d], n.clone())).collect(), proc_macro: u.proc_macro, harness: u.harness, registry: u.registry, cfgs: Vec::new(), env: Vec::new() };
    }
    for (i, u) in units.iter().enumerate() {
        let deps = reg.target_deps.entry(map[i]).or_default();
        for (d, name) in &u.deps {
            let edge = (map[*d], name.clone());
            if !deps.contains(&edge) { deps.push(edge); }
        }
    }
    for &i in &fresh {
        let u = reg.units[map[i]].clone();
        if u.proc_macro {
            scan_entries(sess, &mut reg, map[i], &u.src_path, u.edition);
        }
    }
    if trace() {
        for (n, e) in &reg.derives {
            eprintln!("pmhost: derive {} -> {}::{}", n, reg.units[e.unit].name, e.fname);
        }
        for (n, e) in &reg.macros {
            eprintln!("pmhost: macro {}! ({:?}) -> {}", n, e.kind, reg.units[e.unit].name);
        }
    }
    cell.with(|r| {
        *r.borrow_mut() = Some(reg);
        cell.generation.fetch_add(1, std::sync::atomic::Ordering::Release);
    });
}

#[cfg(test)]
#[test]
fn merged_host_units_keep_features_and_dependencies() {
    use crate::resolve::{GraphUnit, Units};
    let root = std::env::temp_dir().join(format!("relax-host-units-{}", std::process::id()));
    std::fs::create_dir_all(root.join("proc_macro")).unwrap();
    std::fs::write(root.join("proc_macro/empty.rs"), "").unwrap();
    let dir = root.display().to_string();
    let unit = |name: &str, kind: &str, host, features: &[&str], deps: &[(usize, &str)]| GraphUnit {
        pkg_id: format!("path+file://{dir}/{name}#0.1.0"),
        name: name.to_string(), kind: vec![kind.to_string()],
        src_path: format!("{dir}/{name}/src/lib.rs"), edition: "2021".to_string(),
        host, checks: None, mode: "build".to_string(), harness: false, sysroot: false, features: features.iter().map(|s| s.to_string()).collect(),
        deps: deps.iter().map(|(d, n)| (*d, n.to_string())).collect(),
    };
    let units = Units { units: vec![
        unit("app", "bin", false, &[], &[(1, "shared"), (2, "macros")]),
        unit("shared", "lib", false, &["target"], &[(3, "target_helper")]),
        unit("macros", "proc-macro", true, &[], &[(4, "shared")]),
        unit("target_helper", "lib", false, &[], &[]),
        unit("shared", "lib", true, &["full", "visit"], &[(5, "host_helper")]),
        unit("host_helper", "lib", true, &["walk"], &[]),
    ], roots: vec![0], workspace_root: String::new(), bins: Vec::new(), script: None, unified: Vec::new() };
    let mut g = crate::unitgraph::load(&units, false, false).unwrap();
    let sess = &std::sync::Arc::new(crate::Session::default());
    let (cell, one) = test_registry();
    register_in(&cell, &one, sess, &g.crates, &dir, false);
    strip_host_only(&mut g.crates, &dir);
    let shared = g.crates.iter().find(|u| u.name == "shared").unwrap();
    assert_eq!(shared.features, ["target"]);
    assert_eq!(shared.deps.len(), 1);
    assert_eq!(g.crates[shared.deps[0].0].name, "target_helper");
    let helper = g.crates.iter().find(|u| u.name == "host_helper").unwrap();
    assert_eq!(helper.src_path, format!("{dir}/proc_macro/empty.rs"));
    // Re-registering the original graph matches the host feature set, not the app's.
    let again = crate::unitgraph::load(&units, false, false).unwrap();
    register_in(&cell, &one, sess, &again.crates, &dir, true);
    cell.with(|r| {
        let r = r.borrow();
        let reg = r.as_ref().unwrap();
        assert_eq!(reg.units.len(), 5);
        let shared = reg.units.iter().find(|u| u.name == "shared").unwrap();
        assert_eq!(shared.features, ["full", "visit"]);
        assert_eq!(shared.deps.len(), 1);
        let helper = &reg.units[shared.deps[0].0];
        assert_eq!(helper.name, "host_helper");
        assert_eq!(helper.features, ["walk"]);
        assert_eq!(helper.src_path, format!("{dir}/host_helper/src/lib.rs"));
        let pm = reg.units.iter().find(|u| u.name == "macros").unwrap();
        assert_eq!(reg.units[pm.deps[0].0].features, shared.features);
    });
    let _ = std::fs::remove_dir_all(&root);
}

/// Two loads registering at once (two domains started at once, each on its own load thread) keep
/// both graphs: the second waits for the first's write instead of cloning the registry the first
/// is still adding to, whose write would then drop the second's units.
#[cfg(test)]
#[test]
fn two_loads_registering_at_once_keep_both_graphs() {
    use crate::resolve::{GraphUnit, Units};
    use relax_session::sync::TryLockError;
    let graph = |name: &str| {
        let lib = GraphUnit {
            pkg_id: format!("path+file:///{name}#0.1.0"), name: name.to_string(), kind: vec!["lib".to_string()],
            src_path: format!("/{name}/src/lib.rs"), edition: "2021".to_string(), host: false, checks: None,
            mode: "build".to_string(), harness: false, sysroot: false, features: Vec::new(), deps: Vec::new(),
        };
        let units = Units { units: vec![lib], roots: vec![0], workspace_root: String::new(), bins: Vec::new(), script: None, unified: Vec::new() };
        crate::unitgraph::load(&units, false, false).unwrap().crates
    };
    let sess = std::sync::Arc::new(crate::Session::default());
    let (first_units, second_units) = (graph("first"), graph("second"));
    let (inside, inside_rx) = std::sync::mpsc::channel::<()>();
    let (progress, progress_rx) = std::sync::mpsc::channel::<RegisterStep>();
    let reg = std::sync::Arc::new(test_registry());
    let first = {
        let (sess, reg) = (sess.clone(), reg.clone());
        std::thread::spawn(move || {
            // the first stops between its clone and its write until the second has made progress
            // (or ended: its hook's sender dropped)
            IN_REGISTER.with(|h| *h.borrow_mut() = Some(Box::new(move |at: RegisterStep| if at == RegisterStep::Cloned {
                inside.send(()).unwrap();
                let _ = progress_rx.recv();
            })));
            register_in(&reg.0, &reg.1, &sess, &first_units, "", true);
        })
    };
    inside_rx.recv().unwrap();
    let second = {
        let reg = reg.clone();
        std::thread::spawn(move || {
            // its progress: with the lock, it finds the lock held by the first and will block until
            // the first's write; without it, it has cloned the registry the first is adding to
            let held = reg.clone();
            IN_REGISTER.with(|h| *h.borrow_mut() = Some(Box::new(move |at: RegisterStep| match at {
                RegisterStep::Locking => if let Err(TryLockError::WouldBlock) = held.1.try_lock() {
                    let _ = progress.send(at);
                },
                RegisterStep::Cloned => {
                    let _ = progress.send(at);
                }
            })));
            register_in(&reg.0, &reg.1, &sess, &second_units, "", true);
        })
    };
    first.join().unwrap();
    second.join().unwrap();
    assert_eq!(reg.0.generation(), 2, "an answer read before either registration is stale");
    let names: Vec<String> = reg.0.with(|r| r.borrow().as_ref().map_or(Vec::new(), |reg| reg.units.iter().map(|u| u.name.clone()).collect()));
    assert!(names.iter().any(|n| n == "first"), "the first load's units are registered: {names:?}");
    assert!(names.iter().any(|n| n == "second"), "the second load's units are registered: {names:?}");
}

/// A crate a proc macro and the program both use, with different features, sees on the
/// program's side the macros of its target dependencies and in the macro world those of its host
/// dependencies (relax issue 53: the host side's derive was looked up among the target side's).
#[cfg(test)]
#[test]
fn a_macro_world_crate_resolves_macros_through_its_host_dependencies() {
    let unit = |name: &str, proc_macro, deps: &[usize]| UnitInfo {
        name: name.to_string(), src_path: format!("{name}/src/lib.rs"), edition: 2021, features: Vec::new(),
        deps: deps.iter().map(|&d| (d, String::new())).collect(), proc_macro, harness: false, registry: false,
        cfgs: Vec::new(), env: Vec::new(),
    };
    // host edges: shared -> wrapper -> inner -> the derive crate (beyond tiers 1 and 2: the
    // dependency closure); the program's shared depends on nothing
    let mut reg = Reg { units: vec![unit("shared", false, &[1]), unit("wrapper", false, &[2]), unit("inner", false, &[3]), unit("rate_derive", true, &[])], ..Default::default() };
    reg.target_deps.insert(0, Vec::new());
    reg.derives.push(("Rate".to_string(), Entry { unit: 3, fname: "derive_rate".to_string(), kind: Kind::Derive }));
    // the lookup derive_entry makes, on this registry: REG is the process's, and another test's
    // load replaces it (register_and_strip) whenever it runs, between a swap here and a lookup too
    // (a tests bucket of 11-26: the lookup ran on another test's registry)
    let program = resolve_entry(&mut reg, "shared", "Rate", Kind::Derive).map(|e| e.unit);
    set_world_builder(true);
    let world = resolve_entry(&mut reg, "shared", "Rate", Kind::Derive).map(|e| e.unit);
    set_world_builder(false);
    assert_eq!(program, None, "the program's shared has no derive crate in reach");
    assert_eq!(world, Some(3), "the macro world's shared reaches the derive through its host dependencies");
}

/// phf_codegen in a build script: the crate and what only it reaches (phf_generator) are the
/// host's, while `rand`, which the app has too, stays the app's with the app's features.
#[cfg(test)]
#[test]
fn a_crate_only_a_build_script_links_is_no_root_of_the_app() {
    use crate::resolve::{GraphUnit, Units};
    let root = std::env::temp_dir().join(format!("relax-build-dep-units-{}", std::process::id()));
    std::fs::create_dir_all(root.join("proc_macro")).unwrap();
    std::fs::write(root.join("proc_macro/empty.rs"), "").unwrap();
    let dir = root.display().to_string();
    let unit = |name: &str, kind: &str, mode: &str, file: &str, host, features: &[&str], deps: &[(usize, &str)]| GraphUnit {
        pkg_id: format!("path+file://{dir}/{name}#0.1.0"),
        name: name.to_string(), kind: vec![kind.to_string()],
        src_path: format!("{dir}/{name}/{file}"), edition: "2021".to_string(),
        host, checks: None, mode: mode.to_string(), harness: false, sysroot: false, features: features.iter().map(|s| s.to_string()).collect(),
        deps: deps.iter().map(|(d, n)| (*d, n.to_string())).collect(),
    };
    let units = Units { units: vec![
        unit("app", "bin", "build", "src/main.rs", false, &[], &[(1, "rand"), (2, "build_script_build")]),
        unit("rand", "lib", "build", "src/lib.rs", false, &["std"], &[]),
        unit("app", "custom-build", "run-custom-build", "build.rs", true, &[], &[(3, "build_script_build")]),
        unit("app", "custom-build", "build", "build.rs", true, &[], &[(4, "codegen")]),
        unit("codegen", "lib", "build", "src/lib.rs", true, &[], &[(5, "generator")]),
        unit("generator", "lib", "build", "src/lib.rs", true, &[], &[(6, "rand")]),
        unit("rand", "lib", "build", "src/lib.rs", true, &["small_rng", "std"], &[]),
    ], roots: vec![0], workspace_root: String::new(), bins: Vec::new(), script: None, unified: Vec::new() };
    let mut g = crate::unitgraph::load(&units, false, false).unwrap();
    let sess = &std::sync::Arc::new(crate::Session::default());
    let (cell, one) = test_registry();
    register_in(&cell, &one, sess, &g.crates, &dir, false);
    strip_host_only(&mut g.crates, &dir);
    let empty = format!("{dir}/proc_macro/empty.rs");
    let by_name = |n: &str| g.crates.iter().find(|u| u.name == n).unwrap();
    for name in ["codegen", "generator"] {
        let c = by_name(name);
        assert!(c.host_only, "{name}");
        assert_eq!(c.src_path, empty, "{name} is compiled for the app");
        assert!(c.deps.is_empty());
    }
    let rand = by_name("rand");
    assert!(!rand.host_only);
    assert_eq!(rand.src_path, format!("{dir}/rand/src/lib.rs"));
    assert_eq!(rand.features, ["std"]);
    let app = &g.crates[g.root];
    assert_eq!(app.src_path, format!("{dir}/app/src/main.rs"));
    assert_eq!(app.deps.iter().map(|d| g.crates[d.0].name.as_str()).collect::<Vec<_>>(), ["rand"]);
    // the script still gets its build-dependency, from the units as cargo lists them
    assert_eq!(g.build_scripts.len(), 1);
    assert_eq!(g.build_scripts[0].build_deps, [(4, "codegen".to_string())]);
    assert_eq!(g.raw[4].src_path, format!("{dir}/codegen/src/lib.rs"));
    assert_eq!(g.raw[5].deps, [(6, "rand".to_string())]);
    assert_eq!(g.raw[6].features, ["small_rng", "std"]);
    let _ = std::fs::remove_dir_all(&root);
}

/// Updates registered units with build-script `cfgs` and `env` outputs (`run.rs` after
/// `run_build_scripts`), and re-scans proc-macro units whose `cfgs` changed.
/// `host_checks`: per crate, the cfgs its profile's checks set on its host side (`makepad test`'s
/// profile, build-override and all: run.rs), for every unit of the macro world.
pub fn set_build_outputs(sess: &std::sync::Arc<crate::Session>, units: &[CrateUnit], cfgs: &[Vec<String>], env: &[Vec<(String, String)>], host_checks: &[Vec<String>]) {
    REG.with(|r| {
        let mut b = r.borrow_mut();
        let Some(reg) = b.as_mut() else { return };
        let mut rescan = Vec::new();
        for (ci, c) in units.iter().enumerate() {
            if c.bin {
                continue;
            }
            for (ui, u) in reg.units.iter_mut().enumerate() {
                if u.name == c.name && u.harness == c.harness {
                    let host_outputs = c.host.as_ref().and_then(|h| h.build_outputs.as_ref());
                    if let Some(cs) = host_outputs.map(|o| &o.0).or_else(|| cfgs.get(ci)) {
                        let mut cs = cs.clone();
                        for c in host_checks.get(ci).into_iter().flatten() {
                            if !cs.contains(c) {
                                cs.push(c.clone());
                            }
                        }
                        if u.cfgs != cs {
                            u.cfgs = cs;
                            if u.proc_macro {
                                rescan.push((ui, u.src_path.clone(), u.edition));
                            }
                        }
                    }
                    if let Some(ev) = host_outputs.map(|o| &o.1).or_else(|| env.get(ci)) {
                        u.env = ev.clone();
                    }
                }
            }
        }
        // sources changed since the last round: the dependencies' macros are read again
        reg.dep_macro_defs.clear();
        for (ui, src_path, edition) in rescan {
            reg.derives.retain(|(_, e)| e.unit != ui);
            reg.macros.retain(|(_, e)| e.unit != ui);
            scan_entries(sess, reg, ui, &src_path, edition);
        }
    });
}

/// Whether a proc-macro crate of the registered graph depends (directly or not) on a crate named
/// in `names`: the macro world built before those crates' build outputs are known would lack them.
pub fn macro_closure_reaches(names: &[&str]) -> bool {
    macro_closure_names().iter().any(|n| names.contains(&n.as_str()))
}

/// The registered graph's proc-macro crates and everything they depend on (the crates a macro
/// world loads), by name.
pub fn macro_closure_names() -> Vec<String> {
    REG.with(|r| {
        let b = r.borrow();
        let Some(reg) = b.as_ref() else { return Vec::new() };
        let mut seen = vec![false; reg.units.len()];
        let mut stack: Vec<usize> = (0..reg.units.len()).filter(|&i| reg.units[i].proc_macro).collect();
        let mut out = Vec::new();
        while let Some(i) = stack.pop() {
            if std::mem::replace(&mut seen[i], true) { continue; }
            out.push(reg.units[i].name.clone());
            stack.extend(reg.units[i].deps.iter().map(|(d, _)| *d));
        }
        out
    })
}

/// The boot driver's load will expand macros (it is not a warm restore of the whole program):
/// the runner starts building what it needs now. Without this call the world is built on the
/// first expansion (a warm start's first live edit that adds a derive).
pub fn prewarm(sess: &std::sync::Arc<crate::Session>) -> Result<(), String> {
    if let Some(r) = RUNNER.get() {
        r.prewarm(sess)?;
    }
    Ok(())
}

/// Registers the graph with the host (when std provides `proc_macro`), then makes the app
/// graph see proc-macro crates, and the crates only they depend on, as empty crates: they run in
/// the macro world, never in the app (rustc also links them into the compiler, not the app).
pub fn register_and_strip(sess: &std::sync::Arc<crate::Session>, units: &mut [CrateUnit], std_dir: &str, additive: bool) -> Result<(), String> {
    if trace() {
        eprintln!("pmhost: graph of {} units ({} proc-macro), std {}", units.len(), units.iter().filter(|u| u.proc_macro).count(), std_dir);
    }
    register(sess, units, std_dir, additive)?;
    strip_host_only(units, std_dir);
    Ok(())
}

/// The app graph's side of register_and_strip: proc-macro crates, and the crates only they depend
/// on, become empty crates (when std provides `proc_macro`).
fn strip_host_only(units: &mut [CrateUnit], std_dir: &str) {
    let empty = format!("{}/proc_macro/empty.rs", std_dir);
    if !crate::vfs::exists(&empty) {
        return;
    }
    // units reachable from a non-proc-macro unit stay; the rest is host-only
    let n = units.len();
    let mut app = vec![false; n];
    let mut stack: Vec<usize> = (0..n).filter(|&i| !units[i].proc_macro).collect();
    // roots: units no other unit depends on, plus everything they reach without passing a
    // proc-macro crate
    let mut is_dep = vec![false; n];
    for u in units.iter() {
        for (d, _) in u.deps.iter().chain(u.host.iter().flat_map(|h| &h.deps)) {
            is_dep[*d] = true;
        }
    }
    // (a host-only unit no unit depends on is a build-dependency: a build script links it, the
    // host rustc compiles it for that, and no crate of the app can name it. As a root it was
    // compiled for the app against the target side of what it shares with the app: phf_generator
    // against a `rand` without the `small_rng` feature only the host side enables.)
    stack.retain(|&i| !is_dep[i] && !units[i].host_only);
    while let Some(i) = stack.pop() {
        if app[i] || units[i].proc_macro {
            continue;
        }
        app[i] = true;
        for (d, _) in &units[i].deps {
            stack.push(*d);
        }
    }
    for i in 0..n {
        if !app[i] {
            units[i].src_path = empty.clone();
            units[i].deps.clear();
            units[i].features.clear();
            units[i].host = None;
        }
    }
}

/// Is `name` a derive or proc macro of a registered proc-macro crate?
pub fn has_macro(name: &str) -> bool {
    REG.with(|r| r.borrow().as_ref().map_or(false, |r| r.derives.iter().chain(r.macros.iter()).any(|(n, _)| n == name)))
}

/// A bare derive shared by different graph entries needs invocation-site
/// resolution; dependency distance cannot identify the imported macro.
pub(crate) fn has_derive_collision(name: &str) -> bool {
    REG.with(|r| r.borrow().as_ref().is_some_and(|r| r.derives.iter().filter(|(n, _)| n == name).take(2).count() > 1))
}

/// Is `name` an attribute macro of a registered proc-macro crate?
/// Whether `entry` is one of relax-api-macro's, whose hint attributes Relax reads itself
/// (item_hints).
pub(crate) fn relax_api_entry(entry: &Entry) -> bool {
    unit_named(entry, "relax_api_macro")
}

/// Whether `entry` is one of relax-attr's, whose contracts (`relax::no_panic`,
/// `relax::requires(..)`) Relax reads itself (item_hints): the macro never runs under Relax.
pub(crate) fn relax_attr_entry(entry: &Entry) -> bool {
    unit_named(entry, "relax_attr")
}

fn unit_named(entry: &Entry, name: &str) -> bool {
    REG.with(|r| r.borrow().as_ref().is_some_and(|r| r.units.get(entry.unit).is_some_and(|u| u.name == name)))
}

pub fn has_attr(name: &str) -> bool { has_entry(name, Kind::Attr) }

pub(crate) fn has_entry(name: &str, kind: Kind) -> bool {
    REG.with(|r| r.borrow().as_ref().is_some_and(|r| r.derives.iter().chain(&r.macros).any(|(n, e)| n == name && e.kind == kind)))
}

/// Outlining may run only source-matched linked implementations. Other hosts
/// can observe arbitrary external state and retain the conservative fallback.
pub fn outline_native(name: &str, kind: Kind) -> bool {
    let entry = REG.with(|r| r.borrow().as_ref().and_then(|r| {
        r.derives.iter().chain(&r.macros).find(|(n, e)| n == name && e.kind == kind).map(|(_, e)| e.clone())
    }));
    entry.as_ref().is_some_and(outline_native_entry)
}

pub(crate) fn outline_native_entry(entry: &Entry) -> bool {
    RUNNER.get().is_some_and(|r| if declaring() { r.declaration_surface(entry) } else { r.native(entry) })
}

/// The outline can run only source-matched native entries. A source edit can
/// revoke that certification without changing the macro's exported name; demand
/// records must then be rebuilt using the current expansion policy.
pub fn outline_identity() -> u128 {
    let (entries, helpers) = REG.with(|r| r.borrow().as_ref().map(|r| (
        r.derives.iter().chain(&r.macros).map(|(name, entry)|
            (name.clone(), entry.clone(), r.units[entry.unit].src_path.clone())).collect::<Vec<_>>(),
        r.helpers.iter().map(|(unit, name, attrs)| (r.units[*unit].src_path.clone(), name.clone(), attrs.clone())).collect::<Vec<_>>(),
    )).unwrap_or_default());
    let mut hash = crate::sip::Sip128::new();
    for (name, entry, source) in entries {
        hash.str(&name); hash.str(&crate::dirs::anchored(&source)); hash.str(&entry.fname); hash.u8(entry.kind as u8);
        hash.u8(RUNNER.get().is_some_and(|r| r.native(&entry)) as u8);
    }
    for (source, name, attributes) in helpers {
        hash.str(&crate::dirs::anchored(&source)); hash.str(&name); hash.u32(attributes.len() as u32);
        for attribute in attributes { hash.str(&attribute); }
    }
    hash.finish128()
}

/// Helpers declared by the resolved derive, including one that shadows a builtin.
/// The helper attributes of the derive `entry` names (`attributes(..)` of its
/// `#[proc_macro_derive]`); None when the registry holds no such derive, so its helpers are not known.
pub(crate) fn derive_helpers(entry: &Entry) -> Option<Vec<String>> {
    REG.with(|r| {
        let r = r.borrow();
        let r = r.as_ref()?;
        let (name, _) = r.derives.iter().find(|(_, e)| e.unit == entry.unit && e.fname == entry.fname)?;
        Some(r.helpers.iter().filter(|(unit, n, _)| *unit == entry.unit && n == name).flat_map(|(_, _, hs)| hs.iter().cloned()).collect())
    })
}

/// Is `name` a helper attribute of one of `derives` (then `#[name]` is inert there, not a macro)?
pub fn is_derive_helper(name: &str, derives: &[String]) -> bool {
    REG.with(|r| r.borrow().as_ref().map_or(false, |r| r.helpers.iter().any(|(_, d, hs)| derives.contains(d) && hs.iter().any(|h| h == name))))
}

/// Runs the resolved attribute macro, with `krate` as the calling crate, on its arguments
/// and item (any thread but the world's).
pub fn run_attr(sess: &std::sync::Arc<crate::Session>, krate: &str, env: Option<&Arc<crate::crates::CrateEnv>>, e: &Entry, attr: &TokenStream, item: &TokenStream, call_span: Span) -> Result<TokenStream, String> {
    if in_world() {
        return Err("an attribute macro used while the macro world itself is being built".to_string());
    }
    let _krate = with_call_node(krate, env);
    let _outside = crate::parse_work::outside();
    let _capture = CaptureGuard::replace(None);
    match RUNNER.get() {
        Some(r) if declaring() => r.declare(sess, e, Some(attr), item, call_span),
        Some(r) => r.call_attr(sess, e, attr, item, call_span),
        None => Err(no_runner(e)),
    }
}

/// Is `name` a derive of a registered proc-macro crate?
pub fn has_derive(name: &str) -> bool {
    REG.with(|r| r.borrow().as_ref().map_or(false, |r| r.derives.iter().any(|(n, _)| n == name)))
}

/// Collects the `macro_rules!` definitions of a crate for proc-macro entry discovery: its root
/// file and the files of its `mod x;` declarations (synstructure's `decl_derive!`, which declares
/// malloc_size_of_derive's `MallocSizeOf`, is in its `macros.rs`).
fn collect_macro_rules_defs(root: &str, krate: &str, edition: u16) -> Vec<crate::macros::MacroDef> {
    let mut defs = Vec::new();
    let mut stack = vec![root.to_string()];
    let mut seen: Vec<String> = Vec::new();
    while let Some(path) = stack.pop() {
        if seen.contains(&path) {
            continue;
        }
        let is_root = seen.is_empty();
        seen.push(path.clone());
        collect_macro_rules_defs_of_file(&path, is_root, krate, edition, &mut defs, &mut stack);
    }
    defs
}

/// [`collect_macro_rules_defs`] of one file; the files of its `mod x;` go on `stack`.
fn collect_macro_rules_defs_of_file(path: &str, is_root: bool, krate: &str, edition: u16, defs: &mut Vec<crate::macros::MacroDef>, stack: &mut Vec<String>) {
    use crate::lexer::T;
    let Ok(src) = crate::vfs::read(path) else { return };
    let mut toks = Vec::new();
    if crate::lexer::lex(&src, edition, &mut toks).is_err() {
        return;
    }
    let text = |i: usize| -> &[u8] { &src[toks[i].lo as usize..toks[i].hi as usize] };
    let dir = crate::program::dir_of(path).to_string();
    let mut i = 0;
    while i < toks.len() {
        if toks[i].kind == T::KwMod && i + 2 < toks.len() && matches!(toks[i + 1].kind, T::Ident | T::RawIdent) && toks[i + 2].kind == T::Semi {
            let name = String::from_utf8_lossy(text(i + 1)).trim_start_matches("r#").to_string();
            let base = if is_root || path.ends_with("/mod.rs") { dir.clone() } else { format!("{}/{}", dir, crate::program::stem_of(path)) };
            for c in [format!("{}/{}.rs", base, name), format!("{}/{}/mod.rs", base, name)] {
                if crate::vfs::exists(&c) {
                    stack.push(c);
                    break;
                }
            }
            i += 3;
            continue;
        }
        if toks[i].kind == T::Ident && text(i) == b"macro_rules" && i + 3 < toks.len() && toks[i + 1].kind == T::Not {
            let name = String::from_utf8_lossy(text(i + 2)).trim_start_matches("r#").to_string();
            let open = i + 3;
            let mut d = 0i32;
            let mut close = open;
            while close < toks.len() {
                match toks[close].kind {
                    T::OpenParen | T::OpenBracket | T::OpenBrace => d += 1,
                    T::CloseParen | T::CloseBracket | T::CloseBrace => {
                        d -= 1;
                        if d == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                close += 1;
            }
            if close > open {
                let mt = crate::macros::definition_tokens(&toks[open + 1..close.min(toks.len())],
                    |lo, hi| &src[lo as usize..hi as usize]);
                if let Ok(def) = crate::macros::parse_def(&name, krate, edition, &mt) {
                    defs.push(def);
                }
            }
            i = close + 1;
            continue;
        }
        i += 1;
    }
}

/// `#[proc_macro_derive(Name, ..)]` / `#[proc_macro]` / `#[proc_macro_attribute]` fns of a
/// proc-macro crate (token scan of its files, following `mod x;` and expanding top-level
/// `macro_rules!` invocations that generate proc-macro entry points).
fn scan_entries(sess: &std::sync::Arc<crate::Session>, reg: &mut Reg, unit: usize, root: &str, edition: u16) {
    crate::why::edge(root, crate::why::Cause::new(root, 1, "proc-macro-index", "scan_entries"));
    let u = &reg.units[unit];
    let mut cfg = crate::cfg::CfgSet::machine(sess, &u.features);
    cfg.set.push("relax".to_string());
    for c in &u.cfgs {
        cfg.set.push(c.replace('"', ""));
    }
    let mut local_defs = collect_macro_rules_defs(root, &u.name, edition);
    let deps: Vec<(String, String, u16)> = u.deps.iter()
        .filter_map(|(dep_idx, _)| reg.units.get(*dep_idx))
        .filter(|dep_u| !dep_u.proc_macro)
        .map(|dep_u| (dep_u.src_path.clone(), dep_u.name.clone(), dep_u.edition))
        .collect();
    for (src_path, name, dep_edition) in deps {
        let defs = match reg.dep_macro_defs.get(&src_path) {
            Some(defs) => defs.clone(),
            None => {
                let defs = std::sync::Arc::new(collect_macro_rules_defs(&src_path, &name, dep_edition));
                reg.dep_macro_defs.insert(src_path, defs.clone());
                defs
            }
        };
        local_defs.extend(defs.iter().cloned());
    }
    let mut stack = vec![root.to_string()];
    let mut seen = Vec::new();
    while let Some(path) = stack.pop() {
        if seen.contains(&path) {
            continue;
        }
        seen.push(path.clone());
        let src = match crate::vfs::read(&path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let mut toks = Vec::new();
        if crate::lexer::lex(&src, edition, &mut toks).is_err() {
            continue;
        }
        let is_root = path == root;
        scan_tokens_for_entries(sess, reg, unit, &src, &toks, edition, &cfg, &path, is_root, &local_defs, &mut stack, 0);
    }
}

fn scan_tokens_for_entries(
    sess: &std::sync::Arc<crate::Session>,
    reg: &mut Reg,
    unit: usize,
    src: &[u8],
    toks: &[crate::lexer::Tok],
    edition: u16,
    cfg: &crate::cfg::CfgSet,
    path: &str,
    is_root: bool,
    local_defs: &[crate::macros::MacroDef],
    stack: &mut Vec<String>,
    depth: u32,
) {
    use crate::lexer::T;
    let text = |i: usize| -> &[u8] { &src[toks[i].lo as usize..toks[i].hi as usize] };
    let dir = if path.is_empty() { String::new() } else { crate::program::dir_of(path).to_string() };
    let p_src = crate::cfg::Src { src, plain: toks, ext: &[], parts: None };
    let mut brace_depth = 0i32;
    let mut i = 0;
    while i < toks.len() {
        match toks[i].kind {
            T::OpenBrace => brace_depth += 1,
            T::CloseBrace => brace_depth = (brace_depth - 1).max(0),
            T::Ident if text(i) == b"macro_rules" && i + 3 < toks.len() && toks[i + 1].kind == T::Not => {
                // Skip `macro_rules!` definition body so metavariables like `$trait` inside
                // `#[proc_macro_derive($trait)]` are never mistaken for real derive names.
                let mut d = 0i32;
                let mut close = i + 3;
                while close < toks.len() {
                    match toks[close].kind {
                        T::OpenParen | T::OpenBracket | T::OpenBrace => d += 1,
                        T::CloseParen | T::CloseBracket | T::CloseBrace => {
                            d -= 1;
                            if d == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    close += 1;
                }
                i = close;
            }
            T::KwMod if !path.is_empty() && i + 2 < toks.len() && toks[i + 2].kind == T::Semi => {
                let name = String::from_utf8_lossy(text(i + 1)).into_owned();
                let base = if is_root || path.ends_with("/mod.rs") { dir.clone() } else { format!("{}/{}", dir, crate::program::stem_of(path)) };
                for c in [format!("{}/{}.rs", base, name), format!("{}/{}/mod.rs", base, name)] {
                    if crate::vfs::exists(&c) {
                        if crate::why::enabled() { crate::why::edge(&c, crate::why::Cause::new(path, crate::lexer::line_col(src, toks[i].lo).0, "proc-macro-module", &name)); }
                        stack.push(c);
                        break;
                    }
                }
            }
            T::KwFn if i + 1 < toks.len() => {
                // Entry attributes may be emitted by nested cfg_attr. Use the
                // parser's configured view before publishing names or helpers.
                let attrs = crate::cfg::attrs_before(p_src, i, cfg);
                if crate::cfg::active(p_src, &attrs, cfg) {
                    for attr in &attrs {
                        let lo = attr.toks.lo as usize;
                        let hi = attr.toks.hi as usize;
                        if lo >= hi { continue; }
                        let kind = match text(lo) {
                            b"proc_macro_derive" => Kind::Derive,
                            b"proc_macro" => Kind::Bang,
                            b"proc_macro_attribute" => Kind::Attr,
                            // proc-macro-hack 0.5 (src/lib.rs expand_export): `#[proc_macro_hack] pub fn name`
                            // becomes `#[proc_macro_derive(_proc_macro_hack_name)] pub fn
                            // _proc_macro_hack_name`, an entry point this scan of the source cannot
                            // read; the declaration crate imports it by that name
                            // (unic-langid-macros: `unic_langid_macros_impl::_proc_macro_hack_langid`).
                            b"proc_macro_hack" => {
                                let name = format!("_proc_macro_hack_{}", String::from_utf8_lossy(text(i + 1)).trim_start_matches("r#"));
                                if !reg.derives.iter().any(|(n, ex)| n == &name && ex.unit == unit) {
                                    reg.derives.push((name.clone(), Entry { unit, fname: name, kind: Kind::Derive }));
                                }
                                continue;
                            }
                            _ => continue,
                        };
                        let mut name = String::new();
                        let mut helpers = Vec::new();
                        if kind == Kind::Derive {
                            if lo + 2 >= hi || toks[lo + 1].kind != T::OpenParen || !matches!(toks[lo + 2].kind, T::Ident | T::RawIdent) { continue; }
                            name = String::from_utf8_lossy(text(lo + 2)).trim_start_matches("r#").to_string();
                            let mut k = lo + 3;
                            while k + 1 < hi {
                                if text(k) == b"attributes" && toks[k + 1].kind == T::OpenParen {
                                    k += 2;
                                    while k < hi && toks[k].kind != T::CloseParen {
                                        if matches!(toks[k].kind, T::Ident | T::RawIdent) {
                                            helpers.push(String::from_utf8_lossy(text(k)).trim_start_matches("r#").to_string());
                                        }
                                        k += 1;
                                    }
                                    break;
                                }
                                k += 1;
                            }
                        }
                        let fname = String::from_utf8_lossy(text(i + 1)).trim_start_matches("r#").to_string();
                        let e = Entry { unit, fname: fname.clone(), kind };
                        match kind {
                            Kind::Derive => {
                                if !helpers.is_empty() && !reg.helpers.iter().any(|(u, n, hs)| *u == unit && n == &name && hs == &helpers) {
                                    reg.helpers.push((unit, name.clone(), helpers));
                                }
                                if !reg.derives.iter().any(|(n, ex)| n == &name && ex.unit == unit && ex.fname == e.fname) {
                                    reg.derives.push((name, e));
                                }
                            }
                            _ => {
                                if !reg.macros.iter().any(|(n, ex)| n == &fname && ex.unit == unit && ex.kind == kind) {
                                    reg.macros.push((fname, e));
                                }
                            }
                        }
                    }
                }
            }
            T::Ident if brace_depth == 0 && depth < 8 && !local_defs.is_empty() => {
                // Top-level macro call `m!(...)` or `path::m!(...)` in a proc-macro crate
                let start = i;
                let mut k = i;
                while k + 2 < toks.len() && toks[k + 1].kind == T::PathSep && matches!(toks[k + 2].kind, T::Ident | T::RawIdent) {
                    k += 2;
                }
                if k + 2 < toks.len() && toks[k + 1].kind == T::Not && matches!(toks[k + 2].kind, T::OpenParen | T::OpenBracket | T::OpenBrace) {
                    let mname = String::from_utf8_lossy(text(k)).trim_start_matches("r#").to_string();
                    let open = k + 2;
                    let mut d = 0i32;
                    let mut close = open;
                    while close < toks.len() {
                        match toks[close].kind {
                            T::OpenParen | T::OpenBracket | T::OpenBrace => d += 1,
                            T::CloseParen | T::CloseBracket | T::CloseBrace => {
                                d -= 1;
                                if d == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        close += 1;
                    }
                    if close < toks.len() {
                        let call_attrs = crate::cfg::attrs_before(p_src, start, cfg);
                        if crate::cfg::active(p_src, &call_attrs, cfg) {
                            if let Some(def) = local_defs.iter().rev().find(|d| d.name == mname) {
                                let mut p = crate::parser::Parser::new(sess, src, toks.to_vec(), edition);
                                if let Ok((exp_text, exp_toks, ..)) = p.expand_rules(def, open + 1, close) {
                                    scan_tokens_for_entries(sess, reg, unit, exp_text.as_bytes(), &exp_toks, edition, cfg, "", false, local_defs, stack, depth + 1);
                                }
                            }
                        }
                        i = close;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
}

/// The entry derive `name` runs as crate `krate` sees it (`run_derive_entry`, any thread). `None`:
/// not a registered derive, or this thread builds the macro world (a derive inside the macro
/// crates themselves is left alone).
pub fn derive_entry(krate: &str, name: &str) -> Option<Entry> {
    if in_world() {
        return None;
    }
    REG.with(|r| {
        let mut b = r.borrow_mut();
        resolve_entry(b.as_mut()?, krate, name, Kind::Derive)
    })
}

/// The edition of the crate that defines proc macro `e` (0: not registered).
pub fn entry_edition(e: &Entry) -> u16 {
    REG.with(|r| r.borrow().as_ref().and_then(|r| r.units.get(e.unit)).map_or(0, |u| u.edition))
}

/// The edition of the crate that defines function-like proc macro `i` (bang_index).
pub fn bang_edition(i: usize) -> u16 {
    REG.with(|r| r.borrow().as_ref().and_then(|r| r.units.get(r.macros.get(i)?.1.unit)).map_or(0, |u| u.edition))
}

pub(crate) fn run_derive_entry(sess: &std::sync::Arc<crate::Session>, krate: &str, env: Option<&Arc<crate::crates::CrateEnv>>, name: &str, e: &Entry, item: &TokenStream, call_span: Span) -> Result<TokenStream, String> {
    let native = RUNNER.get().map_or(false, |r| r.native(e));
    let _profile = crate::load_profile::span(sess.runtime.profile, if native { "derive-native" } else { "derive-jit" }, name);
    let _krate = with_call_node(krate, env);
    let _outside = crate::parse_work::outside();
    let _capture = CaptureGuard::replace(None);
    match RUNNER.get() {
        Some(r) if declaring() => r.declare(sess, e, None, item, call_span),
        Some(r) => r.call(sess, e, item, call_span),
        None => Err(no_runner(e)),
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&DERIVE_FAILED, relax_session::sync::Mutex::new(None));
    reset(&REG, Shared::new());
    reset(&STATS_CELL, Shared::new());
}

#[cfg(test)]
mod call_env_tests {
    use super::*;
    use crate::crates::{CrateEnv, CrateNode};

    fn vars(v: &[(&str, &str)]) -> Vec<(String, String)> { v.iter().map(|(k, x)| (k.to_string(), x.to_string())).collect() }

    fn caller(env: &[(String, String)], host: bool) -> Arc<CrateEnv> {
        let n = CrateNode { name: "a13_caller", version: "", registry: false, root: "/g/caller/lib.rs", edition: 2021, proc_macro: false,
            bin: false, harness: false, host, features: &[], cfg: &[], env, deps: &[] };
        Arc::new(CrateEnv::new(&n, &[], &[]).unwrap())
    }

    /// A proc macro reads the calling crate's node environment (unset and empty apart), nested
    /// callers restore the outer one, and a caller with no node reads the name-keyed table.
    #[test]
    fn a_proc_macro_reads_its_calling_nodes_environment() {
        let (a, b) = (caller(&vars(&[("A13_PM", "")]), false), caller(&vars(&[("A13_PM", "set")]), false));
        crate::crates::set_crate_env("a13_caller", vars(&[("A13_PM", "legacy")]));
        {
            let _a = with_call_node("a13_caller", Some(&a));
            assert_eq!((call_krate_env("A13_PM").as_deref(), call_krate_env("A1_3_PM_UNSET")), (Some(""), None));
            assert_eq!(current_call_env().map(|e| e.node()), Some(a.node()));
            {
                let _b = with_call_node("a13_caller", Some(&b));
                assert_eq!(call_krate_env("A13_PM").as_deref(), Some("set"));
            }
            assert_eq!(call_krate_env("A13_PM").as_deref(), Some(""), "the inner caller's guard restores the outer one");
        }
        // the run dir is no part of the node: a macro's read of OUT_DIR is a late input, and of its value
        let c = caller(&vars(&[("OUT_DIR", "/g/out")]), false);
        assert_eq!({ let _c = with_call_node("a13_caller", Some(&c)); call_krate_env("OUT_DIR") }.as_deref(), Some("/g/out"));
        let hash = crate::sip::late_hash;
        assert_eq!(crate::sip::late_inputs_of_node(c.node()), [(crate::sip::LATE_ENV, "OUT_DIR".into(), hash(Some(b"/g/out"))),
            (crate::sip::LATE_ENV, crate::crates::OUT_DIR_VALUE.into(), hash(None))]);
        let _legacy = with_call_krate("a13_caller");
        assert_eq!((call_krate_env("A13_PM").as_deref(), current_call_krate().as_str()), (Some("legacy"), "a13_caller"));
        assert!(current_call_env().is_none());
        // the macro world's copy of a crate is another node than the program's
        let unit = UnitInfo { name: "a13_caller".into(), src_path: "/g/caller/lib.rs".into(), edition: 2021, features: Vec::new(), deps: Vec::new(),
            proc_macro: false, harness: false, registry: false, cfgs: Vec::new(), env: vars(&[("A13_PM", "")]) };
        let host = CrateEnv::new(&unit.host_node(&[]), &[], &[]).unwrap();
        assert_eq!(host.node(), caller(&unit.env, true).node());
        assert_ne!(host.node(), a.node());
    }
}

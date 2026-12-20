//! Structured borrow errors and the application's diagnostic scope.
use crate::program::{DefId, Program};
use crate::types::TyId;
use relax_session::sync::Mutex;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Label {
    pub line: u32, pub col: u32, pub end_line: u32, pub end_col: u32,
    pub text: String, pub primary: bool, pub source: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BorrowError {
    pub fn_path: String, pub owner: DefId, pub krate: u32,
    pub code: &'static str, pub message: String,
    pub file: String, pub line: u32, pub col: u32, pub end_line: u32, pub end_col: u32,
    pub labels: Vec<Label>, pub notes: Vec<String>, pub helps: Vec<String>, pub fv_only: bool,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Origin { Background, Gate, Check, Serve, Run, DeferredCheck }
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GandalfEvent {
    pub seq: u64, pub origin: Origin, pub src: usize, pub epoch: u64,
    pub args: Vec<TyId>, pub error: BorrowError,
}

impl BorrowError {
    pub fn render(&self) -> String {
        let mut out = String::new();
        let head = if self.code.is_empty() { "error".to_string() } else { format!("error[{}]", self.code) };
        out.push_str(&format!("{}: {}\n", head, self.message));
        out.push_str(&format!("  --> {}:{}:{}\n", self.file, self.line, self.col));
        let mut labs: Vec<_> = self.labels.iter().collect();
        labs.sort_by_key(|x| (x.line, x.col));
        let gutter = labs.iter().map(|x| x.line).max().unwrap_or(self.line).to_string().len();
        let pad = " ".repeat(gutter);
        out.push_str(&format!("{} |\n", pad));
        let mut last_line = 0u32;
        for l in labs {
            if l.line != last_line {
                if last_line != 0 && l.line > last_line + 1 { out.push_str("...\n"); }
                out.push_str(&format!("{:>g$} | {}\n", l.line, l.source, g = gutter));
                last_line = l.line;
            }
            let width = if l.end_line == l.line { l.end_col.saturating_sub(l.col).max(1) } else { 1 };
            let mark = if l.primary { "^" } else { "-" };
            out.push_str(&format!("{} | {}{} {}\n", pad, " ".repeat(l.col.saturating_sub(1) as usize), mark.repeat(width as usize), l.text));
        }
        out.push_str(&format!("{} |\n", pad));
        for n in &self.notes { out.push_str(&format!("{} = note: {}\n", pad, n)); }
        for h in &self.helps { out.push_str(&format!("{} = help: {}\n", pad, h)); }
        out
    }
    pub fn one_line(&self) -> String {
        let code = if self.code.is_empty() { String::new() } else { format!("[{}]", self.code) };
        format!("{}:{}:{}: error{}: {}", self.file, self.line, self.col, code, self.message)
    }
    pub fn to_diagnostic(&self) -> crate::diag::Diagnostic {
        let mut d = crate::diag::Diagnostic::new("borrowck", &self.file, self.line, self.col, &self.message);
        d.code = if self.code.is_empty() { "RB0001" } else { self.code }.into();
        d.end_line = self.end_line; d.end_col = self.end_col;
        d.notes.extend(self.notes.clone());
        d.notes.extend(self.labels.iter().map(|l| l.text.clone()));
        if !self.helps.is_empty() { d.suggestion = Some(crate::diag::Suggestion { message: self.helps.join("\n"), replacement: None }); }
        d.item = Some(self.fn_path.clone());
        d
    }
    pub fn mentions(&self, name: &str) -> bool {
        let needle = format!("`{}`", name);
        self.message.contains(&needle) || self.labels.iter().any(|l| l.text.contains(&needle)) || self.notes.iter().any(|n| n.contains(&needle))
    }
}

/// Compiled default: only the application's crates refuse live edits and publish events.
pub const APP_CRATES_ONLY: bool = true;
struct AppScope {
    roots: Vec<String>,
    // The proc-macro world numbers its crates independently. Check the original
    // spelling on a hit so that its crate N cannot decide the app's crate N.
    by_crate: Vec<Option<(Box<str>, bool)>>,
}
static APP_SCOPE: Mutex<AppScope> = Mutex::new(AppScope { roots: Vec::new(), by_crate: Vec::new() });

/// The application's crates, as their normalized root source paths. The compiler computes
/// them with `reload::gandalf_app_roots` from the unit graph (or the root crate alone when
/// there is none); this is the one app-crate rule.
pub fn set_app_scope(roots: Vec<String>) {
    let _k = crate::zone_alloc::kept();
    let roots = roots.iter().map(|r| crate::vfs::normalize_path(r)).collect();
    *APP_SCOPE.lock().unwrap_or_else(|e| e.into_inner()) = AppScope { roots, by_crate: Vec::new() };
    rescope_user_types();
}

/// `makepad check`: every crate of the graph is borrow-checked, so every crate keeps its
/// user-written types. Called before any type checking (run.rs, where the app scope is set).
pub fn set_check_scope() {
    CHECK_ALL.store(true, std::sync::atomic::Ordering::SeqCst);
    rescope_user_types();
}

static CHECK_ALL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Per crate, by its root source path as its program spells it: whether it keeps user types.
/// Reset when the scope changes. Not by crate number: the proc-macro world's program numbers its
/// crates on its own, and its "no" for its crate N became the application's answer for the
/// application's crate N (an app crate checked after serde's derive ran: typeck left out the
/// mutable place fix-ups, and the borrow check refused `&mut self.values[i]`, E0596).
static USER_TYPES: Mutex<Option<crate::fxhash::HashMap<String, bool>>> = Mutex::new(None);
#[cfg(test)]
thread_local! { pub(crate) static FORCE_USER_TYPES: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) }; }
static USER_TYPES_STALE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The one predicate for "this crate's bodies will be borrow-checked" as far as typeck's
/// `user_provided_types` / `user_provided_sigs` go (they are read only by the MIR borrowck).
/// Decided once per crate, before any body of it is checked; the same rule `admit` applies to
/// Gandalf's queue and its published errors, plus `makepad check`'s scope.
pub fn user_types_wanted(prog: &Program, krate: u32) -> bool {
    #[cfg(test)]
    if let Some(forced) = FORCE_USER_TYPES.with(|f| f.get()) { return forced; }
    let root = prog.crates[krate as usize].root_path();
    let mut cache = USER_TYPES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&wanted) = cache.as_ref().and_then(|c| c.get(root)) {
        return wanted;
    }
    let wanted = CHECK_ALL.load(std::sync::atomic::Ordering::SeqCst) || admit(prog, krate);
    // the decisions are process state: kept heap
    let _k = crate::zone_alloc::kept();
    cache.get_or_insert_with(Default::default).insert(root.to_string(), wanted);
    wanted
}

/// The scope changed: decisions are redone. A crate that was decided "no" and now is "yes" has
/// bodies already type-checked without annotations (see `user_types_stale`); in production the
/// scope is set once, before the first body is checked.
fn rescope_user_types() {
    let mut cache = USER_TYPES.lock().unwrap_or_else(|e| e.into_inner());
    if cache.as_ref().is_some_and(|c| c.values().any(|&wanted| !wanted)) { USER_TYPES_STALE.store(true, std::sync::atomic::Ordering::SeqCst); }
    *cache = None;
}

/// Whether the scope grew after some crate had been type-checked without annotations. The
/// caller must not borrow-check such bodies from the typeck results it already holds.
pub fn user_types_stale() -> bool { USER_TYPES_STALE.load(std::sync::atomic::Ordering::SeqCst) }

pub fn app_crate(prog: &Program, krate: u32) -> bool {
    let i = krate as usize;
    let root = prog.crates[i].root_path();
    let mut scope = APP_SCOPE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(Some((path, admitted))) = scope.by_crate.get(i) {
        if path.as_ref() == root { return *admitted; }
    }
    let _k = crate::zone_alloc::kept();
    let admitted = scope.roots.contains(&crate::vfs::normalize_path(root));
    if i >= scope.by_crate.len() { scope.by_crate.resize_with(i + 1, || None); }
    scope.by_crate[i] = Some((root.into(), admitted));
    admitted
}

/// RELAX_GANDALF_ALL as read once this run (all_crates): 0 not read yet, 1 off, 2 on
static ALL_CRATES: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// The one all-crates switch: the compiled APP_CRATES_ONLY, with RELAX_GANDALF_ALL=1 on top. The
/// variable is read once a run: every body's verdict asks (a preparation's `verdict_state`), and
/// the environment lookup was a lock and a scan of the environment each time.
pub fn all_crates() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    if !APP_CRATES_ONLY {
        return true;
    }
    match ALL_CRATES.load(Relaxed) {
        0 => {
            let on = std::env::var("RELAX_GANDALF_ALL").as_deref() == Ok("1");
            ALL_CRATES.store(if on { 2 } else { 1 }, Relaxed);
            on
        }
        v => v == 2,
    }
}

/// Whether a crate's borrow errors are reported (and refuse live edits).
pub fn admit(prog: &Program, krate: u32) -> bool { all_crates() || app_crate(prog, krate) }

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&APP_SCOPE, Mutex::new(AppScope { roots: Vec::new(), by_crate: Vec::new() }));
    reset(&USER_TYPES, Mutex::new(None));
    reset(&USER_TYPES_STALE, std::sync::atomic::AtomicBool::new(false));
    reset(&ALL_CRATES, std::sync::atomic::AtomicU8::new(0));
}

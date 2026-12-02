//! Reload tracing: transaction stage times and counters, and Gandalf's app roots.

use super::*;

// Transaction-local measurements: no clocks, counters or formatting when disabled.
// Stage milliseconds are exclusive wall times; worker CPU is measured by the harness.
#[derive(Default)]
pub(super) struct ReloadTrace {
    pub(super) started: Option<Instant>,
    pub(super) last: Option<Instant>,
    pub(super) cpu_last: u64,
    pub(super) cpu: std::collections::BTreeMap<&'static str, f64>,
    pub(super) stages: std::collections::BTreeMap<&'static str, f64>,
    // sub-stage wall times inside a stage (RELAX_RELOAD_TRACE: printed as sub.<name>_ms)
    pub(super) sub_last: Option<Instant>,
    pub(super) subs: std::collections::BTreeMap<&'static str, f64>,
    pub(super) counts: std::collections::BTreeMap<&'static str, usize>,
    // the names of the bodies the patch replaced (printed on the patch line)
    pub(super) bodies: Vec<String>,
}

// The transaction runs on the watcher thread and on the owner thread (unit calls): one process-wide trace.
pub(super) static TRACE_CELL: relax_session::sync::Mutex<ReloadTrace> = relax_session::sync::Mutex::new(ReloadTrace::new());

pub(super) struct TraceCell;

impl TraceCell {
    pub(super) fn with<R>(&self, f: impl FnOnce(&mut ReloadTrace) -> R) -> R {
        f(&mut TRACE_CELL.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

pub(super) static TRACE: TraceCell = TraceCell;

thread_local! {
    pub(super) static TRACE_INPUT: std::cell::Cell<(f64, f64, f64, usize)> = const { std::cell::Cell::new((0.0, 0.0, 0.0, 0)) };
}

pub(crate) fn reload_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_RELOAD_TRACE").is_some())
}

pub(super) fn stream_timing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_STREAM_TIMING").is_some())
}

pub(crate) fn live_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_LIVE_TRACE").is_some())
}

/// The watcher's part of an edit: `watch_ms` from the save to the read, `look_ms` of it from the
/// change seen to the read (the settle looks), `read_ms` reading the files.
pub(crate) fn trace_input(watch_ms: f64, look_ms: f64, read_ms: f64, scanned: usize) {
    if reload_trace() {
        TRACE_INPUT.with(|s| s.set((watch_ms, look_ms, read_ms, scanned)));
    }
}

pub(super) fn trace_stage(name: &'static str) {
    TRACE.with(|s| {
        if let Some(last) = s.last {
            let now = Instant::now();
            *s.stages.entry(name).or_default() += (now - last).as_secs_f64() * 1000.;
            s.last = Some(now);
            s.sub_last = Some(now);
            let cpu = relax_session::clock::cpu_ns();
            let elapsed = cpu.saturating_sub(s.cpu_last) as f64 / 1e6;
            *s.cpu.entry(name).or_default() += elapsed;
            s.cpu_last = cpu;
        }
    });
}

/// A finer split of the running stage: wall time since the stage began or the previous sub mark.
pub(crate) fn trace_sub(name: &'static str) {
    TRACE.with(|s| {
        if let Some(prev) = s.sub_last.or(s.last) {
            let now = Instant::now();
            *s.subs.entry(name).or_default() += (now - prev).as_secs_f64() * 1000.;
            s.sub_last = Some(now);
        }
    });
}

/// A unit call for the reload transaction; RELAX_RELOAD_TRACE reports a wait over 5 ms with
/// the holder seen when the wait began (whose hold delayed the edit).
pub(super) fn call_traced<R>(at: &'static str, f: impl FnOnce() -> R) -> R {
    let traced = TRACE.with(|s| s.started.is_some());
    let holder = if traced { Some(crate::owner::serving_note()) } else { None };
    let t = Instant::now();
    crate::owner::call(crate::owner::Class::Program, || {
        let waited = t.elapsed().as_secs_f64() * 1e3;
        if let Some(h) = holder.filter(|_| waited > 5.0) {
            eprintln!("reload-trace: unit call wait {waited:.1} ms before {at}: the owner was serving {h}");
        }
        f()
    })
}

pub(super) fn trace_bodies(prog: &Program, bodies: &[DefId]) {
    TRACE.with(|s| {
        if s.started.is_some() { s.bodies = bodies.iter().map(|&d| def_name(prog, d)).collect(); }
    });
}

pub(crate) fn trace_count(name: &'static str, n: usize) {
    TRACE.with(|s| {
        if s.started.is_some() { *s.counts.entry(name).or_default() += n; }
    });
}

pub(super) struct TraceTransaction;

impl ReloadTrace {
    pub(super) const fn new() -> Self {
        Self { started: None, last: None, cpu_last: 0, cpu: std::collections::BTreeMap::new(), stages: std::collections::BTreeMap::new(),
            sub_last: None, subs: std::collections::BTreeMap::new(), counts: std::collections::BTreeMap::new(), bodies: Vec::new() }
    }
}

impl TraceTransaction {
    pub(super) fn begin(files: usize) -> Self {
        if reload_trace() {
            let now = Instant::now();
            let (watch, look, read, scanned) = TRACE_INPUT.with(|s| s.replace((0.0, 0.0, 0.0, 0)));
            let mut state = ReloadTrace { started: Some(now), last: Some(now), cpu_last: relax_session::clock::cpu_ns(), ..Default::default() };
            state.stages.insert("watch", watch);
            state.subs.insert("look", look);
            state.stages.insert("read", read);
            state.counts.insert("watch_files", scanned);
            state.counts.insert("edit_files", files);
            TRACE.with(|s| *s = state);
            crate::parse_work::begin();
        }
        Self
    }
    pub(super) fn finish(&self, out: &Outcome) {
        trace_stage("other");
        TRACE.with(|s| {
            if let Some(start) = s.started {
                let stages = s.stages.iter().map(|(k,v)| format!("{k}_ms={v:.3}")).collect::<Vec<_>>().join(" ");
                let cpu = s.cpu.iter().map(|(k,v)| format!("{k}_cpu_ms={v:.3}")).collect::<Vec<_>>().join(" ");
                let mut counts = s.counts.iter().map(|(k,v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ");
                for (k, v) in &s.subs { counts.push_str(&format!(" sub.{k}_ms={v:.3}")); }
                let parse = crate::parse_work::finish();
                let bodies = if out.rung == Rung::Patch { format!(" (bodies {:?})", s.bodies) } else { String::new() };
                eprintln!("reload-trace: rung={}{} total_ms={:.3} {} {} {} changed={} installed={} ahead={} parse_detail_ms={:?} style_reapply=unobserved",
                    out.rung.name(), bodies, ms(start) + s.stages["watch"] + s.stages["read"], stages, cpu, counts,
                    out.changed, out.names.len(), out.work[1], parse.0);
            }
        });
    }
}

impl Drop for TraceTransaction {
    fn drop(&mut self) { TRACE.with(|s| *s = ReloadTrace::default()); }
}

/// The application's crates for Gandalf (borrowck::event's app scope, the one app-crate
/// rule): their root source paths. Target kind (lib/bin) is not ownership, and the loaded
/// Graph's pkg directory no longer distinguishes vendored registry crates from paths.
/// Use the original unit graph's path+file package IDs and source paths instead.
/// The project tree is the launched package's resolver workspace (or its own manifest
/// directory for a standalone package). Path dependencies need not be workspace members.
/// Framework exclusions are rooted at that tree, never a substring of an app's path.
pub(crate) fn gandalf_app_roots(units: &crate::unitgraph::Units, launched_dir: &str) -> Vec<String> {
    let tree = crate::resolve::find_root(launched_dir).unwrap_or_else(|_| launched_dir.to_string());
    // Canonical paths prevent a path dependency's symlink from escaping the project. Virtual
    // (git/VFS) workspaces have no filesystem path; lexical normalization works there.
    let tree = crate::vfs::canonical(&tree);
    units.units.iter().filter_map(|unit| {
        if !unit.pkg_id.starts_with("path+file://") { return None; }
        if matches!(unit.name.as_str(), "std" | "core" | "alloc" | "proc_macro") { return None; }
        let source = unit.src_path.as_str();
        let path = crate::vfs::canonical(source);
        let rel = std::path::Path::new(&path).strip_prefix(&tree).ok()?;
        // tools/: the framework's runtime crates apps link (relax, ...)
        if ["platform", "draw", "widgets", "libs", "tools", "engine", "relax",
            "apps/commercial/engine", "apps/apps/engine"].iter().any(|p| rel.starts_with(p)) {
            return None;
        }
        Some(crate::vfs::normalize_path(source))
    }).collect()
}

/// A live edit refused by the gate: one strictly technical console line, the event's
/// diagnostic on the JSON stream, and the live log line. The only console print of a
/// gate event (gandalf_out's Console leaves Origin::Gate to this).
pub(super) fn report_gandalf_refusal(ev: &crate::borrowck::event::GandalfEvent) {
    let e = &ev.error;
    eprintln!("borrow check failed: {} at {}:{}:{}: {} (live edit refused)", e.fn_path, e.file, e.line, e.col, e.message);
    let mut d = e.to_diagnostic();
    d.notes.push(format!("live edit refused in {}", e.fn_path));
    if crate::run_state::observed() { crate::run_state::diagnostic(crate::run::app_domain(), d.clone()); }
    if crate::diag::enabled() {
        crate::diag::emit(&d);
        // Pipes used by agents/serve must receive each line before the next check.
        use std::io::Write;
        let _ = std::io::stdout().flush();
    }
    live_log(&format!("{{\"event\":\"gandalf\",\"origin\":\"LiveEdit\",\"fn_path\":{},\"rendered\":{},\"diagnostic\":{}}}",
        json_str(&e.fn_path), json_str(&e.render()), d.to_json()));
}

//! The live session log (scoreboard).

use super::*;

// ------------------------------------------------------------ the live session log (scoreboard)

/// What a refused edit reports after its re-check: the first attempt's reasons, then the
/// retry's new ones. The retry's type check finds the first attempt's errors already reported
/// and adds only the summary (in any of its forms), which goes when a real error is listed.
pub(super) fn refusal_lines(first: Vec<String>, retry: Vec<String>) -> Vec<String> {
    let mut out = first;
    for l in retry {
        if !out.contains(&l) {
            out.push(l);
        }
    }
    if out.iter().any(|l| !crate::check::is_typeck_summary(l)) {
        out.retain(|l| !crate::check::is_typeck_summary(l));
    }
    out
}

/// The session log: one JSON line per edit (rung, reasons, phase latencies) and per restart
/// outcome (the program's kept/lost report, through std::relax::live_log), appended across the
/// restarts of one session (the path travels in RELAX_LIVE_LOG; default: the temp dir).
pub(super) fn live_log_path() -> String {
    let p = live_log_file();
    if std::env::var_os("RELAX_LIVE_LOG").is_none_or(|v| v.is_empty()) {
        // restarts inherit it: one session, one log
        std::env::set_var("RELAX_LIVE_LOG", &p);
    }
    p
}

/// Where this run's session log is (or will be once it writes one): its discovery file says so,
/// since the log's name is the first run's pid and a restart as a new process has another.
pub(crate) fn live_log_file() -> String {
    match std::env::var("RELAX_LIVE_LOG") {
        Ok(p) if !p.is_empty() => p,
        _ => std::env::temp_dir().join(format!("relax-live-{}.jsonl", std::process::id())).to_string_lossy().into_owned(),
    }
}

pub(crate) fn live_log(line: &str) {
    use std::io::Write;
    static LOCK: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(live_log_path()) {
        let _ = writeln!(f, "{}", line);
    }
}

pub(super) fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

pub(super) fn unix_ms(t: std::time::SystemTime) -> f64 {
    t.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1e3)
}

/// This process's edits: (rung name, ms from the save to the rung applied).
pub(super) static SESSION: relax_session::sync::Mutex<Vec<(&'static str, f64)>> = relax_session::sync::Mutex::new(Vec::new());

/// One edit's record. `saved`: the newest edited file's modification time (the save). `paths`:
/// the edited files as the watch names them (`files` keeps their base names). `items`: each
/// changed body owner with where it is and when it first had code before this edit
/// (`first_code_ms`, Unix ms, Outcome::first_code: no call can come earlier) and how
/// (`linked`: "call", installed by its first call, so that is the first call's time; "ahead",
/// installed before any call, which came at or after it or never; null with no code).
pub(super) fn log_edit(up: *mut Unit, what: &str, paths: &[String], o: &Outcome, saved: Option<std::time::SystemTime>, seen: std::time::Instant) {
    if crate::run_state::observed() {
        // an edit waiting for a restart is no failure: the app runs on, the restart is offered
        let applied = o.failure.is_none() && (o.rung == Rung::Restart || o.rung == Rung::Patch && !o.pending
            && !o.lines.iter().any(|l| l.starts_with("incomplete:")));
        let records = if applied { Vec::new() } else {
            o.lines.iter().map(|line| crate::diag::from_legacy(line, "typeck")).collect()
        };
        crate::run_state::emit(crate::run_state::Event::Patch {
            domain: crate::run::app_domain(), applied, records: records.into(),
        });
    }
    let now = std::time::SystemTime::now();
    let detect = saved.map_or(0.0, |t| unix_ms(now) - unix_ms(t) - seen.elapsed().as_secs_f64() * 1e3).max(0.0);
    let work: f64 = o.ms.iter().sum();
    let total = detect + seen.elapsed().as_secs_f64() * 1e3;
    let rung = match o.rung {
        _ if o.failure.is_some() => "refuse",
        _ if o.lines.iter().any(|l| l == "incomplete: no item applied") => "incomplete",
        Rung::Patch if o.lines.iter().any(|l| l.starts_with("incomplete:")) => "partial",
        Rung::Patch if o.changed == 0 => "unchanged",
        Rung::Patch => "patch",
        Rung::Restart => "restart",
        Rung::Refuse => "refuse",
    };
    SESSION.lock().unwrap_or_else(|e| e.into_inner()).push((rung, total));
    // engine requests: a program waiting on an engine change hears that code changed under it
    if matches!(rung, "patch" | "partial" | "restart") {
        let restart = rung == "restart" || !held_items(o).is_empty();
        crate::inspect::engine_req::code_update(if restart { "restart" } else { "patched" }, what, o.changed as u64);
    }
    let reasons: Vec<String> = o.lines.iter().take(8).map(|l| json_str(l)).collect();
    let paths: Vec<String> = paths.iter().map(|p| json_str(p)).collect();
    let items: Vec<String> = if o.first_code.is_empty() { Vec::new() } else {
        crate::owner::call(crate::owner::Class::Program, || {
            let prog = unsafe { &(*up).prog };
            o.first_code.iter().map(|&(d, first)| {
                let def = prog.def(d);
                let pos = prog.files[def.file as usize].ast.item(def.item).name.lo;
                let loc = prog.source_location(def.file, pos);
                let line = loc.source.line_col(loc.span.lo).0;
                let (time, linked) = match first {
                    Some((ms, by_call)) => (ms.to_string(), json_str(if by_call { "call" } else { "ahead" })),
                    None => ("null".to_string(), "null".to_string()),
                };
                format!("{{\"path\":{},\"file\":{},\"line\":{},\"first_code_ms\":{},\"linked\":{}}}",
                    json_str(&prog.def_path(d)), json_str(loc.source.path()), line, time, linked)
            }).collect()
        })
    };
    live_log(&format!(
        "{{\"event\":\"edit\",\"t\":{:.0},\"pid\":{},\"files\":{},\"paths\":[{}],\"items\":[{}],\"rung\":\"{}\",\"changed\":{},\"fns\":{},\"rebuilt\":{},\"ahead\":{},\"ahead_cached\":{},\"field_named\":{},\"field_deps\":{},\"ms\":{{\"detect\":{:.1},\"parse\":{:.1},\"check\":{:.1},\"compile\":{:.1},\"install\":{:.1},\"work\":{:.1},\"total\":{:.1}}},\"reasons\":[{}]}}",
        unix_ms(now),
        std::process::id(),
        json_str(what),
        paths.join(","),
        items.join(","),
        rung,
        o.changed,
        o.names.len(),
        o.work[0],
        o.work[1],
        o.work[2],
        o.work[3],
        o.work[4],
        detect,
        o.ms[0],
        o.ms[1],
        o.ms[2],
        o.ms[3],
        work,
        total,
        reasons.join(",")
    ));
}

/// The session's edits so far in this process, summarised (None without edits): printed at the
/// end of a live run.
pub(crate) fn session_summary() -> Option<String> {
    let v = SESSION.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if v.is_empty() {
        return None;
    }
    let n = v.len();
    let count = |r: &str| v.iter().filter(|x| x.0 == r).count();
    let mut inplace: Vec<f64> = v.iter().filter(|x| x.0 == "patch" || x.0 == "unchanged" || x.0 == "partial").map(|x| x.1).collect();
    inplace.sort_unstable_by(f64::total_cmp);
    let pct = |p: f64| -> f64 {
        if inplace.is_empty() {
            return 0.0;
        }
        inplace[((inplace.len() as f64 - 1.0) * p).round() as usize]
    };
    Some(format!(
        "relax live: session: {} edit(s): {} in place ({:.0}%), {} restart, {} refused; in-place save->applied p50 {:.0} ms, p95 {:.0} ms; log {}",
        n,
        count("patch") + count("unchanged") + count("partial"),
        100.0 * (count("patch") + count("unchanged") + count("partial")) as f64 / n as f64,
        count("restart"),
        count("refuse"),
        pct(0.5),
        pct(0.95),
        live_log_path()
    ))
}

/// std::relax::live_log: the program adds a record to the session log (the restart's kept/lost).
pub extern "C" fn __relax_live_log(p: *const u8, n: usize) {
    crate::jit::host_boundary("__relax_live_log", move || {
        if p.is_null() {
            return;
        }
        let s = unsafe { std::slice::from_raw_parts(p, n) };
        live_log(&String::from_utf8_lossy(s));
    })
}

//! Installed patches awaiting a verdict, and the program's live-edit entry points.

use super::*;

/// What installed patches changed, for the program (std::relax::patched): what it built from code
/// at run time (makepad's `script_mod!` designs, evaluated from their fns once) it builds again
/// when that code changed. A loaded domain starts with none.
pub(super) struct Patched {
    /// patches installed
    pub(super) count: u64,
    /// each source file a patch changed, with the count when one last did
    pub(super) files: Vec<(u64, String)>,
    /// each item whose body a patch changed (its name), with the count when one last did
    pub(super) items: Vec<(u64, String)>,
    /// per kind of change besides bodies ([`Beyond::kinds`]: values, layouts, items,
    /// declarations), the count of the last patch that made one
    pub(super) beyond: [u64; 4],
    /// each file the program read that a save changed (a resource: no compiled input), with the
    /// count it was told at and the program's read tick then ([`ProgramReads`]): whether it read
    /// the file again since ([`told_resources`])
    pub(super) resources: Vec<(u64, String, u64)>,
    /// the resources a settled round found changed while its save's code patch had not landed:
    /// told with that patch ([`Self::land`]), so a resource that needs the save's new code is
    /// never taken in by the old (or alone, [`Self::land_resources`], once no patch of the tree
    /// is in the way)
    pub(super) waiting: Vec<String>,
}

impl Patched {
    pub(super) const fn new() -> Self {
        Self { count: 0, files: Vec::new(), items: Vec::new(), beyond: [0; 4], resources: Vec::new(), waiting: Vec::new() }
    }

    /// A patch of `paths` that changed the bodies of `items` and what `beyond` says besides, and
    /// the resources waiting for it.
    pub(super) fn land(&mut self, paths: impl Iterator<Item = String>, items: Vec<String>, beyond: Beyond) {
        self.count += 1;
        let n = self.count;
        self.tell(n);
        for path in paths {
            self.files.retain(|(_, q)| *q != path);
            self.files.push((n, path));
        }
        for item in items {
            self.items.retain(|(_, q)| *q != item);
            self.items.push((n, item));
        }
        for (at, changed) in self.beyond.iter_mut().zip(beyond.kinds()) {
            if changed { *at = n; }
        }
    }

    /// The waiting resources told alone (no code patch: the settled rounds since they were found
    /// changed no compiled input, and none is refused): a count of its own, the one the program,
    /// a grab's `patch` and devhub's wait read, which installs no code. False: none waited.
    pub(super) fn land_resources(&mut self) -> bool {
        if self.waiting.is_empty() {
            return false;
        }
        self.count += 1;
        self.tell(self.count);
        true
    }

    /// The waiting resources, told at count `n`.
    pub(super) fn tell(&mut self, n: u64) {
        if self.waiting.is_empty() {
            return;
        }
        let tick = PROGRAM_READS.lock().unwrap().as_ref().map_or(0, |r| r.tick);
        for path in std::mem::take(&mut self.waiting) {
            self.resources.retain(|(_, q, _)| *q != path);
            self.resources.push((n, path, tick));
        }
    }

    /// What changed after count `since`: "<count> <kinds>\n" (`v` values, `l` layouts, `i`
    /// items, `d` declarations changed besides bodies, `-` none), a path per line, then a tab and
    /// an item name per line, then a record separator (0x1e) and a resource's path per line.
    pub(super) fn since(&self, since: u64) -> String {
        let kinds: String = self.beyond.iter().zip(['v', 'l', 'i', 'd']).filter(|(n, _)| **n > since).map(|(_, k)| k).collect();
        let mut s = format!("{} {}\n", self.count, if kinds.is_empty() { "-" } else { &kinds });
        for (n, path) in &self.files {
            if *n > since { s.push_str(path); s.push('\n'); }
        }
        for (n, item) in &self.items {
            if *n > since { s.push('\t'); s.push_str(item); s.push('\n'); }
        }
        for (n, path, _) in &self.resources {
            if *n > since { s.push('\u{1e}'); s.push_str(path); s.push('\n'); }
        }
        s
    }
}

pub(super) static PATCHED: relax_session::sync::Mutex<Patched> = relax_session::sync::Mutex::new(Patched::new());

/// SPEC-V: the slots patch `group` installed without a clean verdict (owner thread); their checks
/// were queued at the install, first in the borrow checker's queue (`RANK_EDIT`).
pub(super) unsafe fn unverified_patch(up: *mut Unit, group: u32) -> Vec<u32> {
    let u = &*up;
    let mut ids: Vec<u32> = u.patch_log.iter().filter(|&&(id, of)| of == group && u.fns[id as usize].patch_gen() == group && u.fns[id as usize].is_unverified(Ordering::Relaxed)).map(|&(id, _)| id).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// What an installed patch changed: the names of the items whose bodies it changed, and what it
/// changed besides.
pub(super) unsafe fn changed_items(up: *mut Unit, o: &Outcome) -> (Vec<String>, Beyond) {
    (o.bodies.iter().map(|&d| def_name(&(*up).prog, d)).collect(), o.beyond)
}

/// A patch of `paths` is installed: noted for the program, which is woken.
pub(super) fn patch_landed(paths: impl Iterator<Item = String>, (bodies, beyond): (Vec<String>, Beyond)) {
    PATCHED.lock().unwrap_or_else(|e| e.into_inner()).land(paths, bodies, beyond);
    wake_program();
}

/// Files the program read that a settled round found changed ([`Resources`]): they wait for the
/// round's patch ([`Patched::waiting`]).
pub(super) fn resources_found(paths: Vec<String>) {
    let mut p = PATCHED.lock().unwrap_or_else(|e| e.into_inner());
    for path in paths {
        if !p.waiting.contains(&path) { p.waiting.push(path); }
    }
}

/// The resources waiting told alone, no code installed ([`Patched::land_resources`]), the program
/// woken; said in the session's log as resources, never as a patch.
pub(super) fn resources_alone() {
    let (told, n) = {
        let mut p = PATCHED.lock().unwrap_or_else(|e| e.into_inner());
        if p.waiting.is_empty() { return; }
        let names: Vec<String> = p.waiting.iter().take(3).map(|q| q.rsplit('/').take(2).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("/")).collect();
        let more = p.waiting.len().saturating_sub(3);
        let told = p.land_resources().then(|| format!("{}{}", names.join(", "), if more > 0 { format!(" and {more} more") } else { String::new() }));
        (told, p.count)
    };
    if let Some(names) = told {
        eprintln!("relax live: {names}: read by the program and changed (no compiled input): told it (resources {n}, no code)");
        wake_program();
    }
}

/// Of `asked` (workspace-relative paths, `read_by_program`'s), those the program was told changed
/// ([`Patched::resources`]): (path, the count it was told at, whether it read the file again
/// since).
pub(crate) fn told_resources<'a>(asked: impl Iterator<Item = &'a str>, at: &dyn Fn(&str, &str) -> bool) -> Vec<(&'a str, u64, bool)> {
    let p = PATCHED.lock().unwrap_or_else(|e| e.into_inner());
    let r = PROGRAM_READS.lock().unwrap();
    asked.filter_map(|a| {
        let rel = a.trim_start_matches("../");
        let (n, path, tick) = p.resources.iter().rev().find(|(_, q, _)| at(q, rel))?;
        let again = r.as_ref().and_then(|r| r.paths.get(path)).is_some_and(|t| t > tick);
        Some((a, *n, again))
    }).collect()
}

/// How many patches are installed (std::relax::patched's count): a grab's `patch` that is lower
/// shows a frame drawn before the newest one.
pub fn patches_installed() -> u64 {
    PATCHED.lock().unwrap_or_else(|e| e.into_inner()).count
}

/// What patches changed after count `since` ([`Patched::since`]).
pub extern "C" fn __relax_patched_files(since: u64, buf: *mut u8, cap: usize) -> usize {
    crate::jit::host_boundary("__relax_patched_files", move || {
        copy_out(&PATCHED.lock().unwrap_or_else(|e| e.into_inner()).since(since), buf, cap)
    })
}

/// Whether the program restarts with its state when asked (std::relax::restart_supported).
pub fn restart_keeps_state() -> bool {
    RESTART_SUPPORTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Asks the program to restart with its state at its safe point (the paused view's "Restart app
/// (keep state)" for a panic parked on another thread than the UI's). Err when it cannot.
pub fn restart_with_state(why: String) -> Result<(), String> {
    if !restart_keeps_state() {
        return Err("the app does not restart with its state (std::relax::restart_supported)".into());
    }
    if let Some(blocked) = handover_blocked() {
        return Err(format!("the app cannot hand its state over: {blocked}"));
    }
    restart_in_place(why).map(|_| ())
}

pub extern "C" fn __relax_restart_supported() {
    crate::jit::host_boundary("__relax_restart_supported", move || {
        RESTART_SUPPORTED.store(true, std::sync::atomic::Ordering::SeqCst);
    })
}

/// 0: no restart is due; 1: one is, the app's to allow (`can_restart`); 2: one is, asked for
/// without asking the app ([`RESTART_ANYWAY`]: std::relax::restart_anyway).
pub extern "C" fn __relax_restart_requested() -> u32 {
    crate::jit::host_boundary("__relax_restart_requested", move || {
        let requested = RESTART_REQUESTED.load(std::sync::atomic::Ordering::Relaxed) as u32;
        requested + (requested == 1 && RESTART_ANYWAY.load(std::sync::atomic::Ordering::Relaxed)) as u32
    })
}

pub(super) fn copy_out(s: &str, buf: *mut u8, cap: usize) -> usize {
    let n = s.len().min(cap);
    if !buf.is_null() && n > 0 {
        unsafe { std::ptr::copy_nonoverlapping(s.as_ptr(), buf, n) };
    }
    s.len()
}

pub extern "C" fn __relax_restart_reason(buf: *mut u8, cap: usize) -> usize {
    crate::jit::host_boundary("__relax_restart_reason", move || {
        let r = RESTART_REASON.lock().unwrap_or_else(|e| e.into_inner()).clone();
        copy_out(&r, buf, cap)
    })
}

/// The state the previous run left for this one (RELAX_RESTORE), read once.
pub extern "C" fn __relax_restored_state(buf: *mut u8, cap: usize) -> usize {
    crate::jit::host_boundary("__relax_restored_state", move || {
        if crate::domain::current_app_domain().is_some() && crate::domain::current_app_domain() == crate::run::app_domain() {
            let state = DOMAIN_RESTORED.lock().unwrap_or_else(|e| e.into_inner());
            return state.as_ref().map_or(usize::MAX, |s| copy_out(s, buf, cap));
        }
        let up = jit::current_unit();
        if up.is_null() { return usize::MAX; }
        let session = unsafe { crate::jit::unit_session(up) };
        let runtime = &session.runtime;
        let s = RESTORED_STATE.get_or_init(|| {
            let p = runtime.restore.clone()?;
            let t = std::fs::read_to_string(&p).ok();
            let _ = std::fs::remove_file(&p);
            t
        });
        match s {
            Some(t) => copy_out(t, buf, cap),
            None => usize::MAX,
        }
    })
}

/// When the edit whose restart started this run was saved (unix ms; 0 for a run no restart started):
/// RELAX_RESTART_T0 as this run has it (run_end::run_input), for save -> back on screen.
pub extern "C" fn __relax_restart_saved_ms() -> f64 {
    crate::jit::host_boundary("__relax_restart_saved_ms", || {
        crate::run_end::run_input("RELAX_RESTART_T0").and_then(|v| v.into_string().ok()).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0)
    })
}

/// The program found that part of a live edit did not reach it (std::relax::hot_load_failed: a
/// value it built from the old code cannot take the new one). A failed hot load like a stale
/// patch: recorded, and the restart with the app's state applies it.
pub extern "C" fn __relax_hot_load_failed(why: *const u8, len: usize) {
    crate::jit::host_boundary("__relax_hot_load_failed", move || {
        let why = unsafe { if why.is_null() { String::new() } else { String::from_utf8_lossy(std::slice::from_raw_parts(why, len)).into_owned() } };
        eprintln!("relax live:   {why}");
        recover_hot_failure(makepad_remote::hot::Outcome::StaleFrame, &[why], None);
    })
}

/// The app's restart with its state: the next run starts with it (RELAX_RESTORE). Returns only
/// when the restart could not start.
pub extern "C" fn __relax_restart_now(state: *const u8, len: usize) {
    crate::jit::host_boundary("__relax_restart_now", move || {
        let st = unsafe { if state.is_null() { &[][..] } else { std::slice::from_raw_parts(state, len) } };
        // (the app reached its restart point: a later request is the app's to allow again)
        RESTART_ANYWAY.store(false, std::sync::atomic::Ordering::SeqCst);
        // a rebuilt makepad waits: the process restarts into it (or this returns, said why)
        if host::restart_now(st) { return; }
        RESTART_REQUESTED.store(false, std::sync::atomic::Ordering::SeqCst);
        let why = RESTART_REASON.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match next_run(&why, Some(st)) {
            Ok(()) => crate::run_end::leave(),
            Err(e) => {
                crate::hot_failure::restart_failed(&e);
                eprintln!("relax live: {e}");
            }
        }
    })
}

/// makepad inspect: an edit that did not reach the running program is an agent's event (refused:
/// errors; restart: the change needs one).
/// SPEC-V: patch groups that are installed and run while their borrow-check verdict is still out.
/// Observations made meanwhile (inspect answers, events) say `verified:false`.
pub(crate) static UNVERIFIED_PATCHES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// What the oldest patch group awaiting its verdict waits on (`live`'s `unverified_why`): its edit,
/// how long it has run unverified, and where its first pending slot's check stands
/// (Unit::pending_why). settle_verdicts refreshes it at most once a second and clears it when a
/// group settles; empty when no group waits. Before, only RELAX_SPECV_TRACE said it: an edit
/// installed in 3.6 s whose verdict had not come 60 s later, with the checker idle, said nothing
/// about it (W11955, 11-17).
pub(super) static UNVERIFIED_WHY: std::sync::Mutex<(Option<Instant>, String)> = std::sync::Mutex::new((None, String::new()));

/// [`UNVERIFIED_WHY`] now ("" when no patch group waits for its verdict).
pub(crate) fn unverified_why() -> String {
    if UNVERIFIED_PATCHES.load(Ordering::Acquire) == 0 { return String::new(); }
    UNVERIFIED_WHY.lock().unwrap_or_else(|e| e.into_inner()).1.clone()
}

/// Whether the code the program runs now all has its clean verdict (no patch group awaits one).
pub fn observations_verified() -> bool {
    UNVERIFIED_PATCHES.load(Ordering::Acquire) == 0
}

/// A patch group whose verdict has not arrived: the slots it installed, and where the event stream
/// stood when it was installed (the events after it were made with its code).
pub(crate) struct PendingPatch {
    pub(crate) group: u32,
    pub(crate) what: String,
    pub(crate) ids: Vec<u32>,
    pub(crate) event_seq: u64,
    /// when it was installed (its verdict reports how long the program ran it unverified)
    pub(crate) installed: Instant,
    /// the (owner slot, collect epoch) pairs whose checks the settle asked for (Unit::ask_verdict)
    pub(crate) asked: Vec<(u32, u64)>,
    /// what the save kept at its running code until a restart (held_items): its verdict says it
    pub(crate) held: Vec<String>,
}

/// RELAX_SPECV_TRACE: the slots a patch group's verdict waits on, printed when they change
/// (the queue position aside: it moves on every poll).
pub(super) fn trace_patch_wait(group: u32, waits: &[String]) {
    static LAST: relax_session::sync::Mutex<Vec<(u32, String)>> = relax_session::sync::Mutex::new(Vec::new());
    let stable: String = waits.iter().map(|w| w.split(" queued Some((").next().unwrap_or(w)).collect::<Vec<_>>().join("; ");
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.iter().any(|(g, s)| *g == group && *s == stable) { return; }
    last.retain(|(g, _)| *g != group);
    last.push((group, stable));
    eprintln!("specv @{:.3} patch group {group} waits on {}", crate::jit::wall_ns() as f64 / 1e9, waits.join("; "));
}

/// SPEC-V: settles the patch groups awaiting verdicts. A group whose every slot is clean is verified
/// (an inspect event says which observations that makes verified). A group with a failed verdict is
/// rolled back -- newer groups first, they were made on top of it -- the slots return to their
/// previous code, and the error is reported with the observations it invalidates. Returns the
/// (running file before, after) pairs of the rolled-back groups.
pub(crate) fn settle_verdicts(up: *mut Unit, pending: &mut Vec<PendingPatch>, undos: &mut Vec<Undo>) -> Vec<(u32, u32)> {
    use crate::jit::Verdict;
    let mut back = Vec::new();
    let mut i = 0;
    while i < pending.len() {
        let p = &pending[i];
        // Some(None): verified, Some(Some(events)): rejected, None: not yet
        let mut unchecked: Vec<String> = Vec::new();
        // the oldest waiting group says what it waits on (UNVERIFIED_WHY), once a second at most
        let say_why = i == 0 && UNVERIFIED_WHY.lock().unwrap_or_else(|e| e.into_inner()).0.is_none_or(|at| at.elapsed().as_secs() >= 1);
        // the checks the settle asks for (owner slot, epoch), and what the checker had for them
        let mut asked: Vec<(u32, u64)> = Vec::new();
        let mut repairs: Vec<String> = Vec::new();
        let state: Option<Option<Vec<crate::borrowck::event::GandalfEvent>>> = unsafe {
            crate::owner::call(crate::owner::Class::Program, || {
                let u = &*up;
                let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
                let mut failed = Vec::new();
                let mut waiting = false;
                let mut waits: Vec<String> = Vec::new();
                for &id in &p.ids {
                    // an unverified-mode twin is its base's body, never promoted: the base's verdict
                    // is the one to wait for and report (it said "did not check" of every twin)
                    let of = match *u.fns[id as usize].key() { FnKey::Plain(b) | FnKey::Ctfe(b) => b, _ => id };
                    match u.verdict_state(of) {
                        Verdict::Clean => {}
                        Verdict::Failed(events) => failed.extend(events),
                        // never verified, never reported: the slots stay unverified (baseline)
                        Verdict::Unverifiable(why) => unchecked.push(format!("{}: {}", u.fns[id as usize].name(), why)),
                        Verdict::Pending => {
                            // the settle asks for the check itself, once per owner and epoch: the
                            // install's request may have gone nowhere, and nothing else asks again
                            if let Some(o) = u.borrowck_owner_slot(of).filter(|o| !p.asked.contains(&(*o, epoch)) && !asked.contains(&(*o, epoch))) {
                                asked.push((o, epoch));
                                repairs.extend(u.ask_verdict(o, p.group));
                            }
                            if say_why && !waiting {
                                let why = format!("{}: patch group {} has run unverified {:.0} s; its check: {}", p.what, p.group, p.installed.elapsed().as_secs_f64(), u.pending_why(of));
                                *UNVERIFIED_WHY.lock().unwrap_or_else(|e| e.into_inner()) = (Some(Instant::now()), why);
                            }
                            waiting = true;
                            if crate::jit::specv_trace() { waits.push(format!("#{id} {}", u.pending_why(of))); }
                        }
                    }
                }
                if !waits.is_empty() { trace_patch_wait(p.group, &waits); }
                if !failed.is_empty() { Some(Some(failed)) }
                else if waiting { None }
                else {
                    for &id in &p.ids { u.refresh_verified(id); }
                    Some(None)
                }
            })
        };
        for w in &repairs {
            eprintln!("relax live: {}: patch group {} waited for a check nobody had queued; {w}", pending[i].what, pending[i].group);
        }
        pending[i].asked.extend(asked);
        if state.is_some() {
            // a group settles: the next waiting one says its own
            *UNVERIFIED_WHY.lock().unwrap_or_else(|e| e.into_inner()) = (None, String::new());
        }
        match state {
            None => { i += 1; }
            Some(None) => {
                let p = pending.remove(i);
                // the checker stops queueing the group's checks again at each epoch move
                crate::borrowck::lazy::unwant(unsafe { (&*up).front.checker_id }, p.group);
                for why in &unchecked {
                    eprintln!("relax live: {}: the borrow checker did not check {} (it stays unverified baseline code)", p.what, why);
                }
                UNVERIFIED_PATCHES.fetch_sub(1, Ordering::AcqRel);
                let seqs = crate::inspect::events::unverified_seqs_since(p.event_seq);
                let seqs: Vec<String> = seqs.iter().map(|s| s.to_string()).collect();
                let ms = p.installed.elapsed().as_secs_f64() * 1e3;
                eprintln!("relax live: {}: verified: the borrow checker passed its {} fn(s), {:.1} s after the install{}", p.what, p.ids.len().saturating_sub(unchecked.len()), ms / 1e3,
                    if unchecked.is_empty() { String::new() } else { format!(" ({} not checked)", unchecked.len()) });
                live_log(&format!("{{\"event\":\"patch_verified\",\"edit\":{},\"group\":{},\"fns\":{},\"unchecked\":{},\"ms\":{:.1}}}", json_str(&p.what), p.group, p.ids.len(), unchecked.len(), ms));
                patch_verified_event(&p.what, p.group, &seqs, &p.held);
            }
            Some(Some(events)) => {
                let group = pending[i].group;
                // newest first, down to the failed group
                let mut reverted = Vec::new();
                let mut names: Vec<String> = Vec::new();
                let mut ok = false;
                let mut restart = None;
                while let Some(undo) = undos.pop() {
                    let g = undo.group;
                    let versions = undo.versions.clone();
                    match unsafe { rollback(up, undo, "the borrow checker rejected it after it ran (SPEC-V)") } {
                        Ok(rolled) => names.extend(rolled),
                        Err(r) => {
                            restart = Some(r.why);
                            undos.push(r.undo);
                            break;
                        }
                    }
                    back.extend(versions);
                    reverted.push(g);
                    if g == group { ok = true; break; }
                }
                let mut invalidated: Vec<String> = Vec::new();
                let mut first_seq = u64::MAX;
                let what = pending[i].what.clone();
                let checker = unsafe { (&*up).front.checker_id };
                pending.retain(|q| {
                    if reverted.contains(&q.group) || (!ok && q.group == group) {
                        crate::borrowck::lazy::unwant(checker, q.group);
                        first_seq = first_seq.min(q.event_seq);
                        UNVERIFIED_PATCHES.fetch_sub(1, Ordering::AcqRel);
                        false
                    } else { true }
                });
                if first_seq != u64::MAX {
                    invalidated = crate::inspect::events::unverified_seqs_since(first_seq).iter().map(|s| s.to_string()).collect();
                }
                let mut rendered: Vec<String> = Vec::new();
                for ev in &events {
                    let r = ev.error.render();
                    if !rendered.contains(&r) { rendered.push(r); }
                }
                let e = &events[0].error;
                eprintln!(
                    "relax live: {}: REVERTED -- the borrow checker rejected it after it ran: {} at {}:{}:{}: {}; {} fn(s) run their previous code again{}",
                    what, e.fn_path, e.file, e.line, e.col, e.message, names.len(),
                    match (&restart, ok) {
                        (_, true) => String::new(),
                        (Some(r), _) => format!(" (not reverted: {r})"),
                        (None, _) => " (its undo record was already dropped: not reverted)".to_string(),
                    }
                );
                for r in &rendered { eprintln!("{}", r); }
                let d = e.to_diagnostic();
                live_log(&format!("{{\"event\":\"patch_reverted\",\"edit\":{},\"groups\":{:?},\"fns\":[{}],\"invalidated_events\":[{}],\"diagnostic\":{}}}",
                    json_str(&what), reverted, names.iter().map(|n| json_str(n)).collect::<Vec<_>>().join(","), invalidated.join(","), d.to_json()));
                crate::inspect::events::emit(
                    "patchreverted",
                    &format!("{}|{}", what, group),
                    &format!(
                        "\"edit\":{},\"reverted\":{},\"groups\":{:?},\"fns\":[{}],\"error\":{},\"invalidates\":{{\"events\":[{}]}}",
                        json_str(&what), ok, reverted, names.iter().map(|n| json_str(n)).collect::<Vec<_>>().join(","),
                        json_str(&e.one_line()), invalidated.join(",")
                    ),
                );
                if crate::run::reporting() { crate::run::report("borrowck", &d.to_json()); }
                // the edit's own borrow error (rustc rejects it too): the previous code runs again
                // and the error shows; no restart could run the edit
                i = 0;
            }
        }
    }
    back
}

/// This module's part of reload::reset_statics.
pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&PATCHED, relax_session::sync::Mutex::new(Patched::new()));
    reset(&UNVERIFIED_PATCHES, std::sync::atomic::AtomicUsize::new(0));
    reset(&UNVERIFIED_WHY, std::sync::Mutex::new((None, String::new())));
}

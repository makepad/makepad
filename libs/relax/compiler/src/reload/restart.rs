//! State-preserving restart (M9): offering one, handing over and relaunching.

use super::*;

/// An edit the patcher cannot absorb waits for the person: a running app never restarts by itself.
/// The first reason is the offer's headline, so a layout blocked by a frame names that holder first.
/// The wait is the edit's files' (`paths`, those its lines name: `held_files`): a later patch that
/// finds them back at the text that runs ends it (`reverted_waits`).
pub(super) fn restart_for_edit(what: &str, lines: &[String], paths: &[String]) {
    SOURCES_WAIT.store(true, Ordering::Release);
    offer_restart_in(&format!("{}: {}", what, lines.first().cloned().unwrap_or_default()), held_files(lines, paths));
}

/// The files of an edit (`paths`) that its restart lines (`lines`) hold back: those a line names
/// (`path:line:col: ..`, as the restart reasons and the held items' lines give it), or all of them
/// when a line names none (a stored closure's captures, a frame that has not left the old code).
pub(super) fn held_files(lines: &[String], paths: &[String]) -> Vec<String> {
    if lines.is_empty() {
        return Vec::new();
    }
    let named = |l: &String| paths.iter().find(|p| l.strip_prefix(p.as_str()).is_some_and(|r| r.starts_with(':')));
    if lines.iter().any(|l| named(l).is_none()) {
        return paths.to_vec();
    }
    let mut files: Vec<String> = lines.iter().filter_map(named).cloned().collect();
    files.sort_unstable();
    files.dedup();
    files
}

/// What an edit of `paths` (`what` their names) leaves waiting for a restart, by its outcome `o`:
/// a restart's reasons, or a patch's held items ([`HELD`]: hold_back, a stored closure). A patch
/// also ends the earlier waits of the files it reached and holds nothing back in
/// (`reverted_waits`): an edit that waited for a restart and was reverted, or redone without
/// what needed it, waits no more.
pub(super) fn edit_waits(what: &str, paths: &[String], o: &Outcome) {
    match o.rung {
        Rung::Restart => restart_for_edit(what, &o.lines, paths),
        Rung::Patch => {
            let held: Vec<String> = o.lines.iter().filter_map(|l| l.strip_prefix(HELD)).map(str::to_string).collect();
            reverted_waits(what, paths, &held_files(&held, paths));
            if !held.is_empty() {
                restart_for_edit(what, &held, paths);
            }
        }
        Rung::Refuse => {}
    }
}

/// A patch of the files `paths` that held back items of only `kept` among them: an earlier edit's
/// wait for a restart is over for each of its files this patch reached with nothing held back
/// (they are back at the text that runs), and goes once none of its files waits. A wait that names
/// no file (a failed edit, the crashed run's sources, makepad's own rebuild) stays.
pub(super) fn reverted_waits(what: &str, paths: &[String], kept: &[String]) {
    let mut gone = Vec::new();
    {
        let mut p = RESTART_PENDING.lock().unwrap_or_else(|e| e.into_inner());
        p.retain_mut(|(why, _, files)| {
            if files.is_empty() {
                return true;
            }
            files.retain(|f| !paths.contains(f) || kept.contains(f));
            if files.is_empty() {
                gone.push(std::mem::take(why));
                return false;
            }
            true
        });
    }
    for why in gone {
        eprintln!("relax live: {what}: no restart waits for it any more ({why}): its files are back at the text that runs");
    }
}

/// Source edits wait for a restart: the running program has not taken them (a mod added, a type
/// changed). A later edit is checked against the running program, so what it uses of them is not
/// there: its errors are no errors of the sources (rustc accepts them), and a restart applies it
/// with them. Cleared when a run loads the sources again (`domain_loaded`, a relaunch).
pub(super) static SOURCES_WAIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The newest patch group that changed a struct's layout (0: none yet).
pub(super) static LAYOUT_GROUP: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// How long a patch's old code may stay on a program thread's stack before the edit counts as
/// not landed there (a call made before the patch that does not return: a loop).
pub(super) const LANDING: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether a frame still in old code asks for a restart. After an ordinary body edit it may run
/// to its end: the watcher only names it, as a loop that never returns never runs the edit.
/// A layout change promises more.
pub(crate) fn needs_landing_check(gen: u32) -> bool {
    gen != 0 && gen <= LAYOUT_GROUP.load(Ordering::Relaxed)
}

/// The landing check of patch group `gen`: the fn with a frame on a program thread in code made
/// before the patch, if any. A call that started before the patch finishes in its old code; one
/// still there a while later never picks the edit up (a loop in it, or in a caller that inlined
/// the edited code).
///
/// Code from before a type's layout changed reads the old one, so after such an edit a walk
/// that ended short (a thread blocked in a libc call whose caller its CFI does not give) is not
/// enough: the rest of that thread's stack is read for return addresses into the old code. A
/// stale word there costs a restart; a frame missed would draw wrong data with no word said.
///
/// Err: the stacks could not be read, so whether the patch landed is not known.
pub(crate) fn running_old_code(u: &Unit, gen: u32) -> Result<Option<String>, String> {
    let slots: std::collections::HashSet<u32> = u.patch_log.iter().filter(|(_, g)| *g == gen).map(|(id, _)| *id).collect();
    if slots.is_empty() {
        return Ok(None);
    }
    let layout = gen <= LAYOUT_GROUP.load(std::sync::atomic::Ordering::Relaxed);
    let caps = match crate::inspect::capture_all(&crate::inspect::instrument::program_thread) {
        Ok(caps) => caps,
        Err(e) => {
            if layout {
                eprintln!("relax live: the landing check after a field's change could not read the stacks ({e}): a frame still running code from before the edit reads the old layout -- restart the app if it misbehaves");
            }
            return Err(e.to_string());
        }
    };
    let code = u.code.read().unwrap_or_else(|e| e.into_inner());
    // the fn whose code from before the patch holds `a`
    let old = |a: u64| -> Option<String> {
        let (start, _, slot) = code.entry_at(a)?;
        if !slots.contains(&slot) || crate::stale::lookup(a).is_some() {
            return None;
        }
        let f = &u.fns[slot as usize];
        // the patch group that made this code: a replaced version keeps it in the history, one a
        // tier-up, an invalidation or a restore replaced too (a loop entered before its O3 code
        // stays in the code it entered). Code found in neither is old: a stale word costs a
        // restart, a missed frame a loop that never runs the edit
        let h = f.history();
        let made = if start == f.code { Some(f.patch_gen()) } else { h.prev.iter().find(|p| p.0 == start).map(|p| p.3).or_else(|| h.retired.iter().find(|r| r.0 == start).map(|r| r.3)) };
        made.is_none_or(|m| m < gen).then(|| f.name().to_string())
    };
    Ok(caps.iter().find_map(|c| old_frame(c, layout, &old)))
}

/// What `old` says of the first place it knows that `c` runs or returns to, a frameless leaf's
/// caller included. After a `layout` change, also of the stack past a walk that ended short.
fn old_frame(c: &crate::inspect::Captured, layout: bool, old: &dyn Fn(u64) -> Option<String>) -> Option<String> {
    crate::invalid::code_addresses(c).into_iter().find_map(|(_, a)| old(a))
        .or_else(|| if layout && c.stop.is_some() && c.sp != 0 { return_address_above(c.sp, old) } else { None })
}

/// What `old` says of the first word of the stack above `sp` it knows as a return address. A
/// stack ends where its mapping does (or at a size no thread here has).
pub(super) fn return_address_above(sp: u64, old: &dyn Fn(u64) -> Option<String>) -> Option<String> {
    const PAGE: u64 = 4096;
    const MOST: u64 = 64 << 20;
    let mut at = sp & !7;
    while at - sp < MOST {
        let len = PAGE - at % PAGE;
        for word in crate::inspect::threads::read_mem(at, len as usize)?.chunks_exact(8) {
            if let Some(name) = old(u64::from_le_bytes(word.try_into().unwrap()).wrapping_sub(1)) {
                return Some(name);
            }
        }
        at += len;
    }
    None
}

/// `__relax_restored_state`: the state the restart left, read once.
pub(super) static RESTORED_STATE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Restarts the program to apply `why`, in this process and its window: a program that restarts
/// with its state (std::relax::restart_supported) is asked to at its next safe point and its next
/// run starts with the state; any other program's run ends and the next starts right away, as does
/// one that cannot reach that point ([`handover_blocked`]). The program's sources are compiled by
/// the new run; the loader itself is current (a change of its own inputs goes through
/// host::request), so nothing is rebuilt. Returns how, or why it cannot.
pub(super) fn restart_in_place(why: String) -> Result<&'static str, String> {
    if crate::harness::live::enabled() {
        return restart_run(&why).map(|_| "test restart");
    }
    *RESTART_REASON.lock().unwrap_or_else(|e| e.into_inner()) = why.clone();
    RESTART_CONFIRMED.store(true, std::sync::atomic::Ordering::SeqCst);
    if RESTART_SUPPORTED.load(std::sync::atomic::Ordering::SeqCst) {
        let Some(blocked) = handover_blocked() else {
            RESTART_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
            wake_program();
            return Ok("restart with the program's state");
        };
        eprintln!("relax live: the restart does not wait for the app's state: {blocked}; the next run starts without it");
        return next_run(&why, None).map(|_| "restart without the program's state");
    }
    match start_state() {
        Some(state) => next_run(&why, Some(state.as_bytes())).map(|_| "restart with the state the run was started with"),
        None => next_run(&why, None).map(|_| "restart"),
    }
}

/// The state this run was started with, while its program has not said that it restarts with its
/// own: an app says so at its first event (std::relax::restart_supported), and until then that
/// state is all of the app's state. A relaunch between a restart's boot and the app's first event
/// took the app for a program with no state and dropped it (restart_in_place.py, 11-08). None:
/// the run was started with none, or the program said (it hands its own).
pub(super) fn start_state() -> Option<String> {
    if RESTART_SUPPORTED.load(std::sync::atomic::Ordering::SeqCst) {
        return None;
    }
    DOMAIN_RESTORED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Why the program cannot hand its state over to a restart now (None: it can): a thread of it is
/// parked at a stale access (stale.rs) and the program is paused for that report, so it never
/// reaches the safe point that would. Its restart is the next run without the state, as `resume
/// P<n> restart` is. (A thread held for good at a layout patch does not stop the rest: the app
/// hands its state over, and the run's end lets that thread go.)
pub(super) fn handover_blocked() -> Option<String> {
    let stuck = crate::stale::stuck_threads();
    (stuck > 0).then(|| format!("{stuck} thread(s) of it are parked at a stale access and the app is paused for the report (`{tool} inspect {} stale`)", std::process::id(), tool = crate::tool_name()))
}

/// The next run starts now, without the app's state (the app is not asked: a test run of `makepad
/// test --live`, an app stopped at a parked panic or at an internal compiler error in a call).
pub fn restart_run(why: &str) -> Result<(), String> {
    if crate::harness::live::another_waits() { return Err("held: the next save restarts the tests".into()); }
    *RESTART_REASON.lock().unwrap_or_else(|e| e.into_inner()) = why.to_string();
    next_run(why, None)
}

/// The next run starts, with `state` as the app left it. An app's run ends in this process, which
/// keeps its window (`run_end`); this returns and the run's end comes to the thread. A run with no
/// app domain, whose memory is the process's (a terminal program, a test harness), is its process:
/// that starts again, and this returns only when it could not.
pub(super) fn next_run(why: &str, state: Option<&[u8]>) -> Result<(), String> {
    if crate::run::hosted_run() {
        return crate::run_end::restart(why.to_string(), state);
    }
    exec_restart(state)
}

/// A live edit failed (an internal compiler error applying it, the watcher's own panic, a value
/// built by the old code that the edit cannot reach): recorded, and the restart that applies it is
/// offered -- the app runs on with the code it has, and the watcher stands still, until the
/// person takes the offer (the ring's Update ready, the WM's toast, `session relaunch`); its next
/// run completes the recovery. It never restarts the app on its own: a landing reaches a running
/// app this way, and the app may hold unsaved work, music, a print. A live test session restarts
/// its tests at once (their verdict is the restarted run's).
pub fn recover_hot_failure(kind: makepad_remote::hot::Outcome, lines: &[String], group: Option<u32>) {
    if !crate::hot_failure::failed(kind, lines, group) { return; }
    let why = lines.join("; ");
    if !crate::harness::live::enabled() {
        offer_restart(&why);
        return;
    }
    note_restart_pending(&why);
    if let Err(e) = restart_in_place(why) {
        crate::hot_failure::restart_failed(&e);
        crate::hot_failure::pump();
        if crate::harness::live::enabled() && crate::hot_failure::has_error() {
            std::process::exit(crate::hot_failure::verdict(101).code());
        }
    }
}

/// An internal compiler error at a program thread's call after live edits, in an app the person
/// runs (no live test session): the live update failed in that call. A failed hot load like any
/// other -- recorded, the unit suspect (no edit applies to it again), the restart offered -- and
/// the call parks for the person (jit.rs ice_at_call): the app is never restarted by itself.
/// False: a live test session (recover_compile_ice), or no live edit ran in this process.
pub(crate) fn update_failed_at_call(message: &str) -> bool {
    if crate::harness::live::enabled() || !crate::hot_failure::edit_ran() && unit_suspect(jit::current_unit()).is_none() { return false; }
    crate::hot_failure::failed(makepad_remote::hot::Outcome::Panic, &[message.to_string()], None);
    mark_unit_suspect(jit::current_unit(), message);
    offer_restart(message);
    true
}

/// An internal compiler error at a program thread's call in a live test session (jit.rs
/// compile_ice): after live edits it is a failed hot load like any other -- recorded, the unit
/// suspect, the tests' next run asked for at once (`on_main`: not asked; that thread is in the
/// call, the caller restarts the run itself). False: no recovery started (no edit ran in this
/// process, or a recovery runs already) or asking for the restart failed.
pub(crate) fn recover_compile_ice(message: &str, on_main: bool) -> bool {
    if !crate::hot_failure::edit_ran() || !crate::hot_failure::failed(makepad_remote::hot::Outcome::Panic, &[message.to_string()], None) { return false; }
    mark_unit_suspect(jit::current_unit(), message);
    note_restart_pending(message);
    if on_main { return true; }
    match restart_in_place(message.to_string()) {
        Ok(_) => true,
        Err(e) => {
            crate::hot_failure::restart_failed(&e);
            crate::hot_failure::pump();
            false
        }
    }
}

/// What the host keeps across an exec of this process (the HAL's WM connection: the new image
/// resumes on it, so the WM keeps the app's window): `prepare`, right before exec, readies what
/// it hands over (no CLOEXEC) and returns the environment that names it to the new image;
/// `undo`, when the exec failed, takes it back so this process goes on with it.
pub(super) type Handover = (fn() -> Vec<(String, String)>, fn());

pub(super) static BEFORE_EXEC: std::sync::Mutex<Option<Handover>> = std::sync::Mutex::new(None);

/// What the host does when the restart itself begins, on the thread that restarts: the window goes
/// from the app to the start screen (hal_run), before the run's end takes its time.
pub(super) static RESTART_BEGINS: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Set once by the runner.
pub fn set_restart_begins(begins: fn()) {
    let _ = RESTART_BEGINS.set(begins);
}

pub(crate) fn restart_begins() {
    if let Some(begins) = RESTART_BEGINS.get() {
        begins();
    }
}

/// The host's handover at an exec ([`BEFORE_EXEC`]); set once by the runner.
pub fn set_before_exec(prepare: fn() -> Vec<(String, String)>, undo: fn()) {
    *BEFORE_EXEC.lock().unwrap_or_else(|e| e.into_inner()) = Some((prepare, undo));
}

/// Readies the host's handover for `cmd`, which execs next (its environment is added).
#[cfg(unix)]
pub(crate) fn hand_over(cmd: &mut std::process::Command) {
    let f = *BEFORE_EXEC.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((prepare, _)) = f {
        for (k, v) in prepare() {
            cmd.env(k, v);
        }
    }
}

/// The exec after [`hand_over`] failed: the host takes its handover back.
#[cfg(unix)]
pub(crate) fn hand_back() {
    let f = *BEFORE_EXEC.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, undo)) = f {
        undo();
    }
}

/// The native builds a run takes from the run that prepared it (run.rs: a run of the program again,
/// a test's package binary). A restart drops them: it compiles the edited inputs and builds its
/// native packages again, or finds them cached under their key, by exec into this loader or a
/// rebuilt one, or in place. Taken, a live relaunch after an edit to a native package's build
/// script ran the old library.
pub(crate) const NATIVE_RECEIPTS: [&str; 2] = ["RELAX_RUN_NATIVE", crate::unitgraph::BIN_NATIVE_RECEIPT];

/// What the next run reads (run_end::run_input; a value, or none): the recovery on its way, `state`
/// as the app left it, when the edit behind this was saved, and none of this run's native builds
/// (`NATIVE_RECEIPTS`). A process started for the next run finds it in its environment, a run
/// started in place in the restart's hand-over.
pub(crate) fn next_run_env(state: Option<&[u8]>) -> Result<Vec<(&'static str, Option<std::ffi::OsString>)>, String> {
    let recovery = crate::hot_failure::hand_over()?.map(|path| path.into_os_string());
    let restore = match state {
        Some(st) => Some(restart_state_file(st)?.into_os_string()),
        None => None,
    };
    let saved = RESTART_SAVED_MS.load(std::sync::atomic::Ordering::Relaxed).to_string();
    let mut next = vec![("RELAX_JIT_RECOVERY", recovery), ("RELAX_RESTORE", restore), ("RELAX_RESTART_T0", Some(saved.into()))];
    next.extend(NATIVE_RECEIPTS.map(|name| (name, None)));
    next.push(crate::harness::test_package_env());
    Ok(next)
}

/// A restart that waited out the run's boot (run_end::restart) and hands no state of its own: the
/// next run gets the state this run was started with, which its program barely began with (a
/// relaunch 3 s after a restart with the app's state dropped it). Read already by the domain's
/// load ([`domain_loaded`]), it goes in a file of its own again; else its file is still there.
pub(crate) fn carry_restore(next: &mut [(&'static str, Option<std::ffi::OsString>)]) {
    let Some(slot) = next.iter_mut().find(|(k, v)| *k == "RELAX_RESTORE" && v.is_none()) else { return };
    let loaded = DOMAIN_RESTORED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    slot.1 = match loaded {
        Some(text) => restart_state_file(text.as_bytes()).map_err(|e| eprintln!("relax live: the state this run was started with is lost: {e}")).ok().map(|p| p.into_os_string()),
        None => crate::run_end::run_input("RELAX_RESTORE").filter(|p| std::path::Path::new(p).exists()),
    };
    if slot.1.is_some() {
        eprintln!("relax live: the state this run was started with goes to the next run");
    }
}

/// The app's state for the next run (RELAX_RESTORE), in a file of its own, which that run
/// removes when it reads it: made new in this user's own directory (makepad_remote's socket dir),
/// so no other user can read it, put it there first or point it elsewhere.
pub(crate) fn restart_state_file(st: &[u8]) -> Result<std::path::PathBuf, String> {
    #[cfg(unix)]
    let dir = makepad_remote::carrier::unix::own_socket_dir().map_err(|e| format!("cannot write the state: {e}"))?;
    #[cfg(not(unix))]
    let dir = makepad_remote::carrier::unix::socket_dir();
    let path = dir.join(format!("relax-restart-state-{}-{}", std::process::id(), crate::clock::wall_ns()));
    write_new_private(&path, st).map_err(|e| format!("cannot write the state {}: {e}", path.display()))?;
    Ok(path)
}

/// `bytes` in a file made at `path` (0600 on Unix), never one that is there already, nor a link's
/// target: another file or link at `path` is an error.
pub(crate) fn write_new_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)?.write_all(bytes)
}

/// A run with no app domain starts again as a process: the loader binary with the same command
/// line, started by the run's parent process (Windows, macOS: restart_parent.rs), else by an exec
/// in place. Returns only on failure.
pub(super) fn exec_restart(state: Option<&[u8]>) -> Result<(), String> {
    #[cfg(any(unix, windows))]
    {
        let exe = host::loader().ok_or_else(|| format!("the {tool} binary's path is unknown", tool = crate::tool_name()))?;
        // by the run's launch link: the process keeps its program's name (selfexe.rs)
        let mut cmd = std::process::Command::new(crate::selfexe::restart_exe(exe));
        cmd.args(crate::harness::live::restart_args(std::env::args_os().skip(1).collect()));
        // the process as this run was started: what it set for its program (its target's cargo
        // variables, a test's folder) goes back, and the next run sets it again
        let (before, dir) = crate::crates::program_process_before();
        for (name, value) in before {
            match value {
                Some(value) => { cmd.env(name, value); }
                None => { cmd.env_remove(name); }
            }
        }
        if let Some(dir) = dir { cmd.current_dir(dir); }
        for (name, value) in next_run_env(state)? {
            match value {
                Some(value) => { cmd.env(name, value); }
                None => { cmd.env_remove(name); }
            }
        }
        // the run's end as at exit: compiles stop and this run's code goes into the disk cache,
        // so the restarted run links it instead of compiling it again (neither an exec nor the
        // parent's request runs the exit handlers)
        crate::run::summary("restart");
        // a restart is a clean end of this process (its transcript is not kept)
        crate::tui::exit_code(0);
        crate::tui::finish(false);
        eprintln!("relax live: restarting ({})", RESTART_REASON.lock().unwrap_or_else(|e| e.into_inner()));
        let e = crate::restart_parent::replace(&mut cmd);
        Err(format!("restart failed: {e}"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = state;
        Err("this platform cannot start the process again in place".into())
    }
}

/// A restart is ready: noted for `session relaunch` (the JIT ring's Update ready notice, a click
/// on it asks for it), and in the live log for the WM's toast (devhub follows it).
pub(crate) fn offer_restart(why: &str) {
    offer_restart_in(why, Vec::new());
}

/// offer_restart for an edit of `files` (restart_for_edit): their revert ends the wait.
pub(super) fn offer_restart_in(why: &str, files: Vec<String>) {
    note_restart_pending_in(why, files);
    eprintln!("relax live: {why}: a restart applies it; offered (Update ready on the JIT ring, the WM's toast, or `{tool} inspect <app> session relaunch`); the app keeps running meanwhile", tool = crate::tool_name());
    live_log(&format!("{{\"event\":\"restart_offered\",\"pid\":{},\"why\":{}}}", std::process::id(), json_str(why)));
}

/// What a change of the sources after the app crashed waits for (offer_restart_after_crash).
pub const CRASHED_SOURCES_CHANGED: &str = "the sources changed since the app crashed";

/// The sources changed after the app crashed (the run window shows its failure): the next run,
/// which runs them, is offered as a failed edit's restart is -- the window's Restart, the WM's
/// toast, `session relaunch` -- and never started on its own: a landing changes the sources as
/// the person's save does. Offered once until a run loads them (every save says it again).
pub fn offer_restart_after_crash() {
    let why = CRASHED_SOURCES_CHANGED;
    if RESTART_PENDING.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|p| p.0 == why) { return; }
    note_restart_pending(why);
    eprintln!("relax live: {why}: Restart runs them; offered (the run window's Restart, the WM's toast, or `{tool} inspect <app> session relaunch`)", tool = crate::tool_name());
    live_log(&format!("{{\"event\":\"restart_offered\",\"pid\":{},\"why\":{}}}", std::process::id(), json_str(why)));
}

/// A restart the person asked for (`session relaunch`, a restart toast's click): a dock app's
/// waiting rebuilt makepad may take it (`host::restart_now`).
pub(crate) static RESTART_CONFIRMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Edits waiting for a relaunch (`session` in inspect lists them), each with when it began to
/// wait (unix ms) and the edited files whose text it waits on (restart_for_edit; none: no revert
/// ends it).
pub(super) static RESTART_PENDING: std::sync::Mutex<Vec<(String, u64, Vec<String>)>> = std::sync::Mutex::new(Vec::new());

/// A run that failed its app check ended in place (run_end::check_failed): the sources wait for a
/// run that passes it, as an edit waits for a restart (`session` lists it), until a run loads them.
pub(crate) fn check_failed_pending(why: &str) {
    // (a relaunch then says "restarting (the last run ended in place: ...)", not the check's
    // errors as if they were its reason)
    note_restart_pending(&format!("the last run ended in place: {why}"));
}

pub(super) fn note_restart_pending(why: &str) {
    note_restart_pending_in(why, Vec::new());
}

pub(super) fn note_restart_pending_in(why: &str, files: Vec<String>) {
    let mut p = RESTART_PENDING.lock().unwrap_or_else(|e| e.into_inner());
    match p.iter_mut().find(|x| x.0 == why) {
        // (a wait no file's revert ends stays so)
        Some(x) if x.2.is_empty() => {}
        Some(x) => {
            for f in files {
                if !x.2.contains(&f) {
                    x.2.push(f);
                }
            }
        }
        None => p.push((why.to_string(), unix_ms(std::time::SystemTime::now()) as u64, files)),
    }
}

/// `session relaunch`: applies the edits waiting for a restart (restart_in_place). Returns how.
/// `who` asked, said in the log with every request: a click in the run window, or the inspect
/// client's process ([`inspect_asker`]). A restart nobody could name read as the person's own
/// click (three apps restarted for a landing, 11-06). `anyway` (`anyway=1`): the app is not asked
/// whether it can restart now ([`RESTART_ANYWAY`]); without it a blocker the app names postpones it.
pub fn relaunch_pending(who: &str, anyway: bool) -> Result<String, String> {
    if crate::harness::live::another_waits() { return Err("held: the next save restarts the tests".into()); }
    RELAUNCH_ASKED.store(true, Ordering::SeqCst);
    RESTART_ANYWAY.store(anyway, Ordering::SeqCst);
    let why = restart_pending().join("; ");
    eprintln!("{}", relaunch_line(who, &why, host::restart_asked(), anyway));
    if let Some(result) = host::relaunch() { return result; }
    restart_in_place(if why.is_empty() { "session relaunch".into() } else { why }).map(str::to_string)
}

/// `session relaunch process=1`, asked by `who`: the run starts again on the loader binary it
/// runs, nothing rebuilt (host::relaunch_process), with the edits that wait; `anyway` as for
/// [`relaunch_pending`].
pub fn relaunch_process(who: &str, anyway: bool) -> Result<String, String> {
    if crate::harness::live::another_waits() { return Err("held: the next save restarts the tests".into()); }
    RELAUNCH_ASKED.store(true, Ordering::SeqCst);
    RESTART_ANYWAY.store(anyway, Ordering::SeqCst);
    let why = restart_pending().join("; ");
    eprintln!("{} (process=1: on the same binary, nothing rebuilt)", relaunch_line(who, &why, host::restart_asked(), anyway));
    host::relaunch_process()
}

/// The log's line of a `session relaunch` that `who` asked for, `why` the edits it applies (a
/// repeat while the restart is on its way changes nothing, and says so); `anyway`: the app's
/// blockers do not postpone it.
pub(super) fn relaunch_line(who: &str, why: &str, again: bool, anyway: bool) -> String {
    let what = if why.is_empty() { "nothing waits" } else { why };
    let anyway = if anyway { "; anyway: the app is not asked whether it can restart now" } else { "" };
    if again {
        format!("relax live: session relaunch, asked by {who} again: the restart is on its way ({what}){anyway}")
    } else {
        format!("relax live: session relaunch, asked by {who}: {what}{anyway}")
    }
}

/// Who sent the `session relaunch` an inspect command answers: the agent its client says it is,
/// and its process and parents from its socket's credentials ([`makepad_remote::cmd::asked_by`]).
pub fn inspect_asker() -> String {
    match makepad_remote::cmd::asked_by() {
        Some(who) => format!("an inspect client, {who}"),
        None => "an inspect client whose process its connection does not name".into(),
    }
}

/// `session relaunch` (a click on the ring's dot) asked for this restart: the window shows it
/// happening. An edit's restart keeps the app's last frame instead.
pub(super) static RELAUNCH_ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn relaunch_asked() -> bool {
    RELAUNCH_ASKED.load(Ordering::SeqCst)
}

/// The edits that wait for a relaunch, oldest first (cleared once a run loads the sources).
pub fn restart_pending() -> Vec<String> {
    RESTART_PENDING.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|p| p.0.clone()).collect()
}

/// The oldest edit that waits for a relaunch: since when (unix ms), and why.
pub fn restart_pending_since() -> Option<(u64, String)> {
    RESTART_PENDING.lock().unwrap_or_else(|e| e.into_inner()).first().map(|p| (p.1, p.0.clone()))
}

/// One reason no longer waits for a restart (a rebuild of makepad that changed nothing).
pub(super) fn drop_restart_pending(why: &str) {
    RESTART_PENDING.lock().unwrap_or_else(|e| e.into_inner()).retain(|p| p.0 != why);
}

/// The checkouts' commits the run's sources were read at (its start or its last restart): each
/// repository's worktree with its HEAD commit, the workspace's own first, and when (unix ms).
/// `inspect live` says them (loaded_sha), beside the edits that wait for a restart: an app's show
/// listed a checkout's tip while the app ran code nine hours older (11-07).
pub(super) static LOADED_HEADS: std::sync::Mutex<Option<(Vec<(String, String)>, u64)>> = std::sync::Mutex::new(None);

pub fn loaded_heads() -> Option<(Vec<(String, String)>, u64)> {
    LOADED_HEADS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// A run loaded the sources as they are (`domain_loaded`): no edit waits for a restart any more.
pub(super) fn clear_restart_pending() {
    let old = std::mem::take(&mut *RESTART_PENDING.lock().unwrap_or_else(|e| e.into_inner()));
    drop(old);
}

/// A key of its own per verdict: events with one key within 30 s are one event, and every edit has
/// its verdict (a save that gets the same answer again too).
pub(super) fn verdict_key(what: &str) -> String {
    static VERDICT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!("{}.{}", what, VERDICT.fetch_add(1, Ordering::Relaxed))
}

/// An applied edit's one verdict: every patch reports it, also one with nothing left to check.
/// `held`: what the save kept at its running code until a restart (held_items), said with it: a
/// verdict without it read as "patched" while the program ran the old code of the edited fns.
pub(crate) fn patch_verified_event(what: &str, group: u32, seqs: &[String], held: &[String]) {
    crate::hot_failure::verified(group);
    let held = if held.is_empty() { String::new() } else { format!(",\"held\":[{}]", held.iter().map(|l| json_str(l)).collect::<Vec<_>>().join(",")) };
    crate::inspect::events::emit(
        "patchverified",
        &verdict_key(&group.to_string()),
        &format!("\"edit\":{},\"group\":{},\"verified_events\":[{}]{held}", json_str(what), group, seqs.join(",")),
    );
}

pub(crate) fn patch_refused_event(what: &str, refused: bool, lines: &[String]) {
    let reasons: Vec<String> = lines.iter().map(|l| crate::inspect::json_str(l)).collect();
    crate::inspect::events::emit(
        "patchrefused",
        &verdict_key(&format!("{}|{}", what, lines.first().cloned().unwrap_or_default())),
        &format!("\"edit\":{},\"outcome\":\"{}\",\"reasons\":[{}]", crate::inspect::json_str(what), if refused { "refused" } else { "restart" }, reasons.join(",")),
    );
    // Reporting does not restart. The watcher retries the whole settled batch
    // before deciding whether a refusal is a failure of makepad itself.
}

/// This module's part of reload::reset_statics.
pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&LAYOUT_GROUP, std::sync::atomic::AtomicU32::new(0));
    reset(&RESTORED_STATE, std::sync::OnceLock::new());
    reset(&SOURCES_WAIT, std::sync::atomic::AtomicBool::new(false));
    reset(&RESTART_CONFIRMED, std::sync::atomic::AtomicBool::new(false));
    reset(&RESTART_PENDING, std::sync::Mutex::new(Vec::new()));
    reset(&LOADED_HEADS, std::sync::Mutex::new(None));
    reset(&RELAUNCH_ASKED, std::sync::atomic::AtomicBool::new(false));
}

#[cfg(test)]
mod tests {
    use super::old_frame;
    use crate::inspect::{threads, Captured};

    /// A leaf with no frame record was called by old code: its walk (its own pc, then the caller's
    /// caller) leaves that code out, and a body edit reads no more of the stack.
    #[test]
    fn a_frameless_leaf_does_not_hide_its_old_caller() {
        let t = threads::list().into_iter().next().expect("this thread at least");
        let old = |a: u64| (0x5000..0x5100).contains(&a).then(|| "caller".to_string());
        let mut c = Captured { t, frames: vec![0x100, 0x200], lr: 0, sp: 0, err: None, stop: None, stop_at: 0 };
        assert_eq!(old_frame(&c, false, &old), None);
        // (a call that ends the caller returns to the byte after it)
        c.lr = 0x5100;
        assert_eq!(old_frame(&c, false, &old).as_deref(), Some("caller"), "arm64: the link register");
        c.err = Some("gone");
        assert_eq!(old_frame(&c, false, &old), None, "a failed capture's registers say nothing");
        c.err = None;
        #[cfg(target_arch = "x86_64")]
        {
            // push rbp; mov rbp, rsp
            let code = [0x55u8, 0x48, 0x89, 0xe5];
            let stack = [0x5100u64, 0x300, 0x5100];
            c.lr = 0;
            c.sp = stack.as_ptr() as u64;
            assert_eq!(old_frame(&c, false, &old).as_deref(), Some("caller"), "x86-64: the word at sp");
            c.sp += 8;
            assert_eq!(old_frame(&c, false, &old), None, "the word above it is a local");
            c.frames[0] = code.as_ptr() as u64 + 1;
            assert_eq!(old_frame(&c, false, &old).as_deref(), Some("caller"), "but not right after push rbp");
        }
    }
}

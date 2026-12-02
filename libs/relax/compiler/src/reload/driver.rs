//! The live driver in apps: starting the watcher and what a program reads.

use super::*;

pub fn start_watcher(up: *mut Unit, inputs: Inputs) {
    crate::hot_failure::enable();
    crate::hot_failure::restore();
    struct P(*mut Unit);
    unsafe impl Send for P {}
    let p = P(up);
    let spawned = crate::run_threads::spawn("run-live", move || { let _z = crate::zone_alloc::compiler_thread();
            let p = p;
            makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
            // a panic here (the ICE hook is silent on the compiler's owner thread) would end
            // live editing without a word: say so
            loop {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { watch(p.0, inputs.clone()) }));
                if let Err(e) = r {
                    let why = e.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| e.downcast_ref::<String>().cloned()).unwrap_or_default();
                    let why = format!("the live watcher panicked: {why}{}", jit::take_ice_location());
                    eprintln!("relax live: {why}");
                    recover_hot_failure(makepad_remote::hot::Outcome::Panic, &[why], None);
                    if !await_recovery() || crate::hot_failure::has_error() { break; }
                } else {
                    break;
                }
            }
            watch_gone();
        });
    if spawned.is_err() {
        watch_gone();
    }
}

/// After a watcher panic: the recovery it asked for is reported from here while the restart it
/// offered waits for the person (the same worker owns the reporting). False: the run ends
/// meanwhile -- the restart in place -- and the thread leaves with it; the next run's watcher
/// reports the recovery. (It waited
/// on, out of the run's reach: the run's end left it behind ("threads that did not end may read
/// it: [\"run-live\"]"), and it watched the ended run's unit again once the next run's restore
/// completed the recovery: a fault outside JIT code, not contained.)
pub(super) fn await_recovery() -> bool {
    while crate::hot_failure::recovering() {
        crate::hot_failure::pump();
        if !crate::run_threads::sleep(std::time::Duration::from_millis(100)) {
            return false;
        }
    }
    !crate::run_threads::ending()
}

/// The files of `removed` (gone from disk) that are running modules whose declaring file is not
/// among `edited`: the program still declares them, each one's refusal line. A file the program
/// does not run (its module unbound by an earlier edit) or a crate root is no such module.
pub(super) fn undeclared_removals(prog: &crate::program::Program, removed: &[&str], edited: &std::collections::HashSet<&str>) -> Vec<String> {
    let loaded = prog.current_source_files(|p| removed.contains(&p));
    removed.iter().filter_map(|&path| {
        let &file = loaded.get(path)?;
        let module = prog.mods.iter().find(|m| m.file == file)?;
        let declares = prog.file_paths.get(prog.mods[module.parent_mod? as usize].file as usize)?;
        (!edited.contains(declares.as_str())).then(|| removed_module_line(path, declares))
    }).collect()
}

/// The refusal of a module whose file `path` was removed while `declares` still declares it:
/// rustc's E0583 for the module's name (its folder's for a `mod.rs`).
pub(super) fn removed_module_line(path: &str, declares: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    let name = match file {
        "mod.rs" => path.rsplit('/').nth(1).unwrap_or(file),
        _ => file.strip_suffix(".rs").unwrap_or(file),
    };
    format!("error[E0583]: file not found for module `{name}`: {path} was removed and {declares} still declares it")
}

/// Whether the live watcher watches one of these absolute paths or its parent folder.
/// Returns `None` when there is no watcher.
pub fn watches(paths: &[String]) -> Option<bool> {
    let inputs = {
        let view = WATCH_INPUTS.lock().unwrap_or_else(|e| e.into_inner());
        if WATCH_GONE.load(Ordering::Acquire) { return None; }
        view.as_ref()?.inputs.clone()
    };
    Some(paths.iter().any(|path| {
        let path = crate::vfs::normalize_path(path);
        inputs.paths.contains_key(&path) || std::path::Path::new(&path).parent()
            .and_then(|p| p.to_str()).is_some_and(|p| inputs.paths.contains_key(p))
    }))
}

/// Inspect takes the loaded paths on the owner: tests can load more files while the watcher
/// waits for their verdict. No inputs lock survives that request or the path formatting.
/// The run's inputs `keep` takes (an absolute path; `inspect inputs` answers relative ones).
pub(crate) fn input_paths(keep: &dyn Fn(&str) -> bool) -> Result<Vec<String>, String> {
    // a live session's request that comes before its watcher started (a patch sent right after
    // the launch) waits for it: it was refused "not started" (11-03). The run's own flag: this
    // answers from before the program is laid out (the layout's flag), and a save that came then
    // read "watches no sources" and ended the session (12 min of native build lost, 11-04)
    // A host that waits for a fix has no run, and no watcher starts before the next save or
    // relaunch starts one: it says so at once, as it starts to wait (`inputs_wake`). It read
    // "watches no sources" in the end of a run that failed its app check, devhub took the session
    // for over, and a session started on a broken tree ended at the save that fixed it (11-21).
    let mut g = WATCH_INPUTS.lock().unwrap_or_else(|e| e.into_inner());
    while g.is_none() && crate::run::live_session() && !WATCH_GONE.load(std::sync::atomic::Ordering::Acquire) && !crate::run::host_held() {
        g = WATCH_READY.wait(g).unwrap_or_else(|e| e.into_inner());
    }
    if crate::harness::live::held() || g.is_none() && crate::run::host_held() {
        return Err(HELD_NO_RUN.into());
    }
    let (inputs, loaded) = g.as_ref().map(|v| (v.inputs.clone(), v.loaded.clone())).ok_or("this run watches no sources (not a live session, or its watcher ended)")?;
    drop(g);
    // (and what its code included: the watcher patches those files' includers, so a save of one
    // is an edit the process reads)
    let std_dir = std::env::var("RELAX_STD").unwrap_or_default();
    let included = included_files(&std_dir).into_iter().filter(|p| keep(p));
    Ok(inputs.source_paths(loaded.iter().filter(|p| keep(p)).cloned().chain(included), keep))
}

/// Of `asked` (workspace-relative paths), those in no package of the app's graph.
pub(crate) fn outside_packages<'a>(asked: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let g = WATCH_INPUTS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(v) = g.as_ref() else { return Vec::new() };
    let std_dir = std::env::var("RELAX_STD").unwrap_or_default();
    asked.filter(|p| v.inputs.outside_packages(p, &std_dir)).collect()
}

/// What a live session's program looked at (std's fs_vfs `note`), on the disk or in a virtual
/// folder, absolute and normalized: the files it opened for reading or probed, and the folders it
/// listed, each with the tick of its last look (a count of the program's looks: whether it read a
/// file again after it was told the file changed, [`told_resources`]).
#[derive(Default)]
pub(super) struct ProgramReads {
    pub(super) paths: std::collections::HashMap<String, u64>,
    pub(super) dirs: std::collections::HashMap<String, u64>,
    pub(super) tick: u64,
    /// the paths looked at for the first time since the watcher last took them ([`Resources`]),
    /// a folder's with `true`: the watcher maps each to its place in the edits folder outside the
    /// lock, so a program thread never waits on the watcher's work here
    pub(super) fresh: Vec<(bool, String)>,
}

pub(super) static PROGRAM_READS: relax_session::sync::Mutex<Option<ProgramReads>> = relax_session::sync::Mutex::new(None);

/// std's fs_vfs `note`: `kind` b'f' a file opened for reading, b'p' a path probed, b'd' a folder
/// listed; the path as the program gave it (a relative one is its current folder's). Only a live
/// session keeps it, once per path: a data file its tests read is part of their verdict wherever it
/// lies (`read_by_program`). One relaxed load otherwise.
pub(crate) extern "C" fn relax_vfs_note(p: *const u8, n: usize, kind: u32) {
    if !crate::layout::LIVE_SESSION.load(Ordering::Relaxed) || p.is_null() {
        return;
    }
    // process state: built in the kept heap
    let _k = crate::zone_alloc::kept();
    let given = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(p, n) });
    let abs = if std::path::Path::new(&*given).is_absolute() {
        given.into_owned()
    } else {
        let Ok(cwd) = std::env::current_dir() else { return };
        cwd.join(&*given).to_string_lossy().into_owned()
    };
    let path = crate::vfs::normalize_path(&abs);
    let mut g = PROGRAM_READS.lock().unwrap();
    let r = g.get_or_insert_with(ProgramReads::default);
    r.tick += 1;
    let (tick, dir) = (r.tick, kind == b'd' as u32);
    let looked = if dir { &mut r.dirs } else { &mut r.paths };
    match looked.get_mut(&path) {
        Some(t) => *t = tick,
        None => {
            looked.insert(path.clone(), tick);
            r.fresh.push((dir, path));
        }
    }
}

/// Of `asked` (workspace-relative paths), those the program opened or probed, or whose folder it
/// listed (a fixture added to a folder it reads): `at(absolute, relative)` says whether the one is
/// the other. A file in no package of the graph that is one of them still changes what its tests see.
pub(crate) fn read_by_program<'a>(asked: impl Iterator<Item = &'a str>, at: &dyn Fn(&str, &str) -> bool) -> Vec<&'a str> {
    let g = PROGRAM_READS.lock().unwrap();
    let Some(r) = g.as_ref() else { return Vec::new() };
    asked.filter(|a| {
        let rel = a.trim_start_matches("../");
        r.paths.keys().any(|p| at(p, rel)) || rel.rsplit_once('/').is_some_and(|(dir, _)| r.dirs.keys().any(|p| at(p, dir)))
    }).collect()
}

pub(super) static STD: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// A source file a live session watches and patches (`own_source`).
pub(crate) fn own_source_file(prog: &crate::program::Program, file: u32) -> bool {
    let std_dir = STD.get_or_init(|| std::env::var("RELAX_STD").unwrap_or_default());
    prog.file_paths.get(file as usize).is_some_and(|p| own_source(p, std_dir))
}

/// The watcher's own source rule for the location of a call's code. An unknown location can park.
pub(crate) fn live_edit_reaches(location: &str) -> bool {
    let mut parts = location.rsplitn(3, ':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(col), Some(line), Some(path)) if !path.is_empty() && line.parse::<u32>().is_ok() && col.parse::<u32>().is_ok() => {
            let std_dir = STD.get_or_init(|| std::env::var("RELAX_STD").unwrap_or_default());
            own_source(path, std_dir)
        }
        _ => true,
    }
}

pub(super) fn own_source(path: &str, std_dir: &str) -> bool {
    !(path.is_empty() || (!std_dir.is_empty() && crate::vfs::relative_path(path, std_dir).is_some()) || path.contains("/.cargo/registry/") || path.contains("/.cargo/git/") || path.contains("/rustlib/"))
}

/// This module's part of reload::reset_statics.
pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&PROGRAM_READS, relax_session::sync::Mutex::new(None));
    reset(&STD, std::sync::OnceLock::new());
}

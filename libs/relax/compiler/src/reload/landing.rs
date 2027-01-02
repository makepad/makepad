//! Pinning and landing holds: saves that wait before they are applied.

use super::*;

// ------------------------------------------------------------------ state-preserving restart (M9)

/// The program announced it can restart with its state (std::relax::restart_supported).
pub(super) static RESTART_SUPPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The units (by address) that cannot be trusted, and why: a compiler panic inside an edit's
/// transaction, or an internal compiler error at a call after edits. No edit applies to one again:
/// the recovery is a next run (run_end::restart: the same sources, the warm cache, the app's state
/// when it left one).
pub(super) static UNIT_SUSPECT: relax_session::sync::Mutex<Vec<(usize, String)>> = relax_session::sync::Mutex::new(Vec::new());

pub(crate) fn mark_unit_suspect(up: *const Unit, why: &str) {
    let _k = crate::zone_alloc::kept();
    let mut s = UNIT_SUSPECT.lock().unwrap_or_else(|e| e.into_inner());
    if s.iter().all(|(u, _)| *u != up as usize) { s.push((up as usize, why.lines().next().unwrap_or("").to_string())); }
}

pub(crate) fn unit_suspect(up: *const Unit) -> Option<String> {
    UNIT_SUSPECT.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(u, _)| *u == up as usize).map(|(_, why)| why.clone())
}

/// `up` goes: another unit may take its address.
pub(crate) fn forget_suspect(up: *const Unit) {
    UNIT_SUSPECT.lock().unwrap_or_else(|e| e.into_inner()).retain(|(u, _)| *u != up as usize);
}

/// A restart is due (an edit needs one); the program polls this at its safe point.
pub(super) static RESTART_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The due restart is not the app's to postpone (`session relaunch anyway=1`): the app skips its
/// `can_restart` and unsaved-work check, as for the window caption's restart. A relaunch without
/// `anyway` clears it, and so do the app's restart point (`__relax_restart_now`) and the run's end.
pub(super) static RESTART_ANYWAY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The app is pinned: the live watch stands still and a rebuilt makepad waits.
pub(super) static PINNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Unpinned: the watch's next round looks at every file.
pub(super) static CATCH_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The last armed real-time root was disarmed: the watch retries the edits it held now.
pub(super) static RETRY_NOW: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// std::relax::Realtime::arm's last guard went: edits refused as frozen apply now.
pub(crate) fn realtime_disarmed() {
    RETRY_NOW.store(true, std::sync::atomic::Ordering::Release);
    watch_events::kick();
}

/// `inspect pin on|off`: while on, no edit or landing reaches the running app and it does not
/// restart; off, it catches up (patches, or the rebuilt makepad that waited). Returns the state.
pub(crate) fn set_pinned(on: bool) -> bool {
    let was = PINNED.swap(on, std::sync::atomic::Ordering::AcqRel);
    if was && !on {
        CATCH_UP.store(true, std::sync::atomic::Ordering::Release);
        host::unpinned();
        watch_events::kick();
    }
    on
}

pub(crate) fn pinned() -> bool {
    PINNED.load(std::sync::atomic::Ordering::Acquire)
}

/// A landing the train holds back (`inspect hold`: devhub's show of the app, until the landed tip
/// is proven for it): each of its files (absolute) -> the git blob id the landing wrote there (None:
/// it removed the file), and whether the watch said it waits. A change that leaves a file saying
/// just that waits; any other content of it, and every other file, is the person's own save and
/// applies at once (the file is the person's from then on). Meanwhile a read of a held file (a
/// module loaded late, an include a save reads again) gives its text from before the landing
/// (`vfs::hold_read`): a held app never runs the landed code. `hold take` moves what a held file
/// reads to a proven tip's text, which the next round applies (the third field, until then).
/// `hold off` lets the landing in (one whole scan). A run's end in place drops it: the restarted
/// run reads every file as it is.
pub(super) static LANDING_HOLD: relax_session::sync::Mutex<std::collections::BTreeMap<String, (Option<[u8; 20]>, bool, bool)>> = relax_session::sync::Mutex::new(std::collections::BTreeMap::new());

/// Files a take or a release of a held landing names: the watch's next round looks at each, whatever
/// its stamp says (a taken file's text applied under the stamp the landing left on disk).
pub(super) static LANDING_FORCED: relax_session::sync::Mutex<Vec<String>> = relax_session::sync::Mutex::new(Vec::new());

/// `inspect hold files=...`: holds back these files of a landing (workspace-relative, each with
/// the blob id it lands at, None when it removes the file), with those it holds already. It comes
/// before the landing moves the checkout (devhub's fast-forward waits for it), so a file held now
/// says on disk what the app was built from: its reads give that until the release. A file held
/// already keeps the text it held (a later landing of it changes only what it lands at). Returns
/// how many it holds.
pub(crate) fn hold_landing(files: &[(String, Option<[u8; 20]>)]) -> Result<usize, String> {
    let workspace = WATCH_INPUTS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|v| v.inputs.workspace())
        .ok_or("this run watches no sources (not a live session, or its watcher ended)")?;
    let mut held = LANDING_HOLD.lock().unwrap_or_else(|e| e.into_inner());
    for (rel, oid) in files {
        let path = crate::vfs::normalize_path(&format!("{workspace}/{rel}"));
        if !held.contains_key(&path) {
            let before = match crate::vfs::read_unheld(&path) {
                Ok(text) => Some(std::sync::Arc::<[u8]>::from(text)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(format!("{rel}: {e}")),
            };
            crate::vfs::hold_read(&path, before);
        }
        let take = held.get(&path).is_some_and(|h| h.2);
        held.insert(path, (*oid, false, take));
    }
    eprintln!("relax live: a landing is held back: {} file(s) wait while they say what it wrote; other saves apply", held.len());
    Ok(held.len())
}

/// `inspect hold take dir=... files=...`: the held landing moves to a proven tip P (devhub's show,
/// while newer landings wait): each file (workspace-relative) with its blob id at P (None: P has
/// no such file), P's text at `<dir>/<file>`, read here. A file the landing writes as P has it is
/// held no more (its disk text applies); any other reads P's text (or is gone), which the next
/// round applies, and stays held at what it lands at: `hold off` brings the rest in. A file not
/// held is the person's and skipped; a file not listed keeps its text. Returns (held, taken).
pub(crate) fn take_landing(dir: &str, files: &[(String, Option<[u8; 20]>)]) -> Result<(usize, usize), String> {
    let workspace = WATCH_INPUTS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|v| v.inputs.workspace())
        .ok_or("this run watches no sources (not a live session, or its watcher ended)")?;
    // every text read and checked first: an error takes nothing
    let mut texts = Vec::new();
    for (rel, oid) in files {
        let text = match oid {
            None => None,
            Some(id) => {
                let data = std::fs::read(format!("{dir}/{rel}")).map_err(|e| format!("{rel}: {e}"))?;
                if crate::vfs::blob_oid(&data) != *id { return Err(format!("{rel}: its text in {dir} is not the blob id given")); }
                Some(std::sync::Arc::<[u8]>::from(data))
            }
        };
        texts.push((crate::vfs::normalize_path(&format!("{workspace}/{rel}")), *oid, text));
    }
    let mut held = LANDING_HOLD.lock().unwrap_or_else(|e| e.into_inner());
    let mut taken = Vec::new();
    for (path, oid, text) in texts {
        let Some(h) = held.get_mut(&path) else { continue };
        if h.0 == oid {
            held.remove(&path);
            crate::vfs::release_read(Some(&path));
        } else {
            crate::vfs::hold_read(&path, text);
            h.2 = true;
        }
        taken.push(path);
    }
    let n = held.len();
    drop(held);
    eprintln!("relax live: the held landing takes {} file(s) at a proven tip; {n} still held", taken.len());
    let t = taken.len();
    if t > 0 {
        LANDING_FORCED.lock().unwrap_or_else(|e| e.into_inner()).extend(taken);
        watch_events::kick();
    }
    Ok((n, t))
}

/// `inspect hold off`: the held landing goes in (one whole scan). Returns how many files it held.
pub(crate) fn release_landing() -> usize {
    let held = std::mem::take(&mut *LANDING_HOLD.lock().unwrap_or_else(|e| e.into_inner()));
    crate::vfs::release_read(None);
    let n = held.len();
    if n > 0 {
        eprintln!("relax live: the held landing goes in ({n} file(s))");
        LANDING_FORCED.lock().unwrap_or_else(|e| e.into_inner()).extend(held.into_keys());
        CATCH_UP.store(true, std::sync::atomic::Ordering::Release);
        watch_events::kick();
    }
    n
}

/// A taken file's text goes into this round (`hold take`): whether `path` had one waiting.
pub(super) fn untake(path: &str) -> bool {
    LANDING_HOLD.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&crate::vfs::normalize_path(path)).is_some_and(|h| std::mem::take(&mut h.2))
}

pub(crate) fn landing_held() -> usize {
    LANDING_HOLD.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// Whether the change of `path` waits: it says what a held landing wrote there. Its stamp stays,
/// so the scan after `hold off` sees it changed. Once `settled` (the save's quiet window is over)
/// on other text, the file is the person's: it is held no more.
pub(crate) fn held_back(path: &str, settled: bool) -> bool {
    let key = crate::vfs::normalize_path(path);
    let Some((landed, _, take)) = LANDING_HOLD.lock().unwrap_or_else(|e| e.into_inner()).get(&key).copied() else { return false };
    if crate::vfs::read_unheld(path).ok().map(|data| crate::vfs::blob_oid(&data)) != landed {
        if settled {
            LANDING_HOLD.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
            crate::vfs::release_read(Some(&key));
            eprintln!("relax live: {path}: the person's save of a held landing's file applies; it is held no more");
        }
        return false;
    }
    // its reads moved to a proven tip's text (`hold take`): that applies, the landing still waits
    if take { return false; }
    let mut held = LANDING_HOLD.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, said, _)) = held.get_mut(&key).filter(|h| !h.1) {
        *said = true;
        eprintln!("relax live: {path} waits: it says what the held landing wrote (`inspect hold off` lets it in)");
    }
    true
}

/// This module's part of reload::reset_statics.
pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&RESTART_SUPPORTED, std::sync::atomic::AtomicBool::new(false));
    reset(&UNIT_SUSPECT, relax_session::sync::Mutex::new(Vec::new()));
    reset(&RESTART_REQUESTED, std::sync::atomic::AtomicBool::new(false));
    reset(&RESTART_ANYWAY, std::sync::atomic::AtomicBool::new(false));
    reset(&PINNED, std::sync::atomic::AtomicBool::new(false));
    reset(&CATCH_UP, std::sync::atomic::AtomicBool::new(false));
    reset(&LANDING_HOLD, relax_session::sync::Mutex::new(std::collections::BTreeMap::new()));
    reset(&LANDING_FORCED, relax_session::sync::Mutex::new(Vec::new()));
    reset(&RETRY_NOW, std::sync::atomic::AtomicBool::new(false));
}

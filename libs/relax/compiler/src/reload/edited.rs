//! Which crates the live edits touched, and what Gandalf's checks carry across one.

use super::*;

/// The crates whose text differs from the text the run booted from: the files of a transaction
/// in flight, and a kept edit's (a current version of other text, an included file read anew).
/// Their code must never come from the disk cache, whose keys predate the edits, and the run's
/// front records wait for them (run::front_recordable). A refused edit leaves no crate edited,
/// nor does one that puts the boot text back (settle_edited_crates).
pub(super) static EDITED_CRATES: relax_session::sync::Mutex<Vec<u32>> = relax_session::sync::Mutex::new(Vec::new());

/// The crates a kept edit read an included file of anew: a version's text does not show what
/// its includes held, so they stay edited.
pub(super) static INCLUDES_EDITED: relax_session::sync::Mutex<Vec<u32>> = relax_session::sync::Mutex::new(Vec::new());

/// Live edit transactions that changed the program's tables (committed a file version, kept or
/// not). From the first one on the tables are not the boot's, with every edit refused or undone
/// too (the versions and definitions stay loaded): what a check began before one, or found
/// after one, does not describe the boot.
pub(super) static PROGRAM_EDITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn edited_crates() -> Vec<u32> {
    EDITED_CRATES.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Live watcher rounds that saw a change and have not ended (SaveSeen).
pub(super) static SAVES_SEEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// A live watcher round from the change it saw to its end, however it ends: the edit applied,
/// refused, failed to compile or undone, nothing to do after all, the watcher's end or a panic.
/// Meanwhile the files on disk may not be the program's (a save held while its tree settles, a
/// git lock, the edit's read and check), and a settle rebuild's restore, which checks the
/// crates against them, would take only the crates before the saved one: it waits
/// (settle_rebuild::not_now). The count goes down to 0 at most (a round that outlives a
/// reset_statics).
pub(super) struct SaveSeen;

impl SaveSeen {
    pub(super) fn new() -> SaveSeen {
        SAVES_SEEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        SaveSeen
    }
}

impl Drop for SaveSeen {
    fn drop(&mut self) {
        let _ = SAVES_SEEN.try_update(std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst, |n| n.checked_sub(1));
    }
}

/// Whether a live watcher round has seen a change it has not applied or dropped yet (SaveSeen).
pub(crate) fn save_seen() -> bool {
    SAVES_SEEN.load(std::sync::atomic::Ordering::SeqCst) > 0
}

/// PROGRAM_EDITS.
pub(crate) fn program_edits() -> u64 {
    PROGRAM_EDITS.load(std::sync::atomic::Ordering::SeqCst)
}

pub(super) fn note_edited_crates(u: &Unit, files: &[u32]) {
    let mut g = EDITED_CRATES.lock().unwrap_or_else(|e| e.into_inner());
    for &f in files {
        if let Some(&c) = u.prog.file_crate.get(f as usize) {
            if !g.contains(&c) {
                g.push(c);
            }
        }
    }
}

/// A transaction ended, or a patch was rolled back: a crate stays edited while a file of it has
/// a current version whose text is not its boot version's, or a kept edit read its includes
/// anew. Before a crate stops being edited the keys follow the text back if a const edit moved
/// them (its walk covers the crate while it still is edited): an interface its item edit had
/// would stay in them. On the owner thread.
pub(super) unsafe fn settle_edited_crates(up: *mut Unit) {
    let prog = &(*up).prog;
    let mut differ = INCLUDES_EDITED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for (&boot, &now) in prog.current_versions() {
        let path = &prog.file_paths[boot as usize];
        if prog.files[now as usize].source_hash(path) != prog.files[boot as usize].source_hash(path) {
            differ.push(prog.file_crate[boot as usize]);
        }
    }
    let clean: Vec<u32> = edited_crates().into_iter().filter(|c| !differ.contains(c)).collect();
    if clean.is_empty() { return; }
    crate::cache::rekey_if_moved(up);
    EDITED_CRATES.lock().unwrap_or_else(|e| e.into_inner()).retain(|c| !clean.contains(c));
    if live_trace() {
        let prog = &(*up).prog;
        let names = |cs: &[u32]| cs.iter().map(|&c| prog.syms.str(prog.crates[c as usize].name).to_string()).collect::<Vec<String>>().join(", ");
        eprintln!("relax live: not edited (the text the run booted from): {}; edited: [{}]", names(&clean), names(&edited_crates()));
    }
}

/// Source bodies can see an edit only in its crate and its transitive dependents.
/// Walk reverse edges once for the whole transaction, including companion files.
pub(crate) fn crates_seeing_edit(prog: &crate::program::Program, files: impl Iterator<Item = u32>) -> Vec<bool> {
    prog.crates_seeing_files(files)
}

/// A scope-preserving edit moved the program from collect epoch `from` to `from + 1`: Gandalf
/// keeps the verdicts (and queued checks) of owners in crates that cannot see the edited files
/// instead of re-checking the whole program (borrowck::lazy::carry_epoch). `files`: a body-only
/// edit's versions (None: one of declarations, seen by the `visible` crates). Of the owners that
/// can see it, those whose text it did not change (`changed`: its bodies, consts and statics; a
/// removed item's def stays in a version no longer current) keep their queued checks: nothing
/// queues an unchanged fn again (it does not compile again). Under the key they were queued with
/// after a body-only edit (the same text reads the same declarations), under none after another.
/// Front-end write lock held (on the owner thread).
pub(super) fn carry_gandalf(u: &Unit, from: u64, visible: &[bool], files: Option<&[u32]>, changed: &[DefId]) {
    use crate::borrowck::lazy::Carry;
    let src = u.front.checker_id;
    let prog = &u.prog;
    crate::borrowck::lazy::carry_epoch(src, from, u.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst), &|d: DefId| {
        // (a body-local owner, a constant of a lazily parsed body, goes with its skeleton owner:
        // its file and text are the owner's, and its own id may name no definition now)
        let s = d.skeleton();
        if (s.0 as usize) >= prog.defs.len() { return Carry::Drop; }
        let kept = match files {
            Some(files) => !files.contains(&prog.def(s).file),
            None => gandalf_keeps(prog, visible, s),
        };
        if kept { Carry::Keep }
        else if changed.contains(&d) || changed.contains(&s) || !prog.is_current_version(prog.def(s).file) { Carry::Drop }
        else { Carry::Again { keyed: files.is_some() } }
    });
}

/// Whether an edit keeps what every owner outside the edited crates reads: bodies, const
/// values and static initializers only -- no item or `use` came or went (a changed signature
/// is a removed and an added fn), no field list (layout) and no macro changed. Otherwise the
/// background borrow checker drops all its verdicts, as on any other collect epoch.
pub(crate) fn gandalf_carries<'a>(changes: &[Change], _plans: impl Iterator<Item = &'a Plan>) -> bool {
    // Lead decision 52 (R1): items or `use`s that came or went are seen only by the crates
    // crates_seeing_edit returns, as with a body edit; owners of every other crate keep theirs.
    !changes.iter().any(|c| matches!(c, Change::Layout(_) | Change::Macro(_)))
}

/// An owner keeps its verdict over a carried edit when its crate cannot see the edited files
/// (`visible`: crates_seeing_edit); owners of the edited crates and of every crate depending
/// on them are checked again.
pub(crate) fn gandalf_keeps(prog: &Program, visible: &[bool], d: DefId) -> bool {
    let d = d.skeleton();
    (d.0 as usize) < prog.defs.len() && !visible.get(prog.def(d).krate as usize).copied().unwrap_or(true)
}

/// This module's part of reload::reset_statics.
pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&EDITED_CRATES, relax_session::sync::Mutex::new(Vec::new()));
    reset(&INCLUDES_EDITED, relax_session::sync::Mutex::new(Vec::new()));
    reset(&PROGRAM_EDITS, std::sync::atomic::AtomicU64::new(0));
    reset(&SAVES_SEEN, std::sync::atomic::AtomicU32::new(0));
}

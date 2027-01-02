//! The watch loop: settling saves and applying them.

use super::*;
use crate::codedb::probe::FileRole;

pub(crate) fn stamp(path: &str) -> Option<(std::time::SystemTime, u64)> {
    // a file of a mounted store changes only by an edit (its file in the edits folder: a device's
    // devhub push); the store under a run never changes, and is not read to stat it. A folder
    // mount's file (vfs.rs SHARE) is a disk file under another name.
    if crate::vfs::in_store(path) {
        return Some(match crate::vfs::edited_disk_path(path).and_then(|p| std::fs::metadata(p).ok()) {
            Some(m) => (m.modified().ok()?, m.len()),
            None => (std::time::UNIX_EPOCH, 0),
        });
    }
    let m = std::fs::metadata(&*crate::vfs::on_disk(path)).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// The watcher's rounds while live tracing: its wakeups, the rounds that looked at files and why,
/// printed once a minute with more than one wakeup (at rest a native watch wakes for nothing).
pub(super) struct WatchCost { pub(super) since: Instant, pub(super) wakes: u32, pub(super) rounds: u32, pub(super) stats: usize, pub(super) why: [u32; 5] }

impl WatchCost {
    pub(super) const WHY: [&'static str; 5] = ["poll (no native watch)", "events lost", "retry", "rescan", "events"];

    pub(super) fn new() -> WatchCost {
        WatchCost { since: Instant::now(), wakes: 0, rounds: 0, stats: 0, why: [0; 5] }
    }

    /// A round that stats `n` files; `why`: its first reason of WHY.
    pub(super) fn round(&mut self, n: usize, why: usize) {
        self.wakes += 1;
        if n > 0 {
            self.rounds += 1;
            self.stats += n;
            self.why[why] += 1;
        }
        if self.since.elapsed() >= std::time::Duration::from_secs(60) {
            if self.wakes > 1 {
                let why: Vec<String> = self.why.iter().zip(Self::WHY).filter(|(n, _)| **n > 0).map(|(n, w)| format!("{w} {n}")).collect();
                eprintln!("relax live: watch cost: {} wakeup(s), {} round(s) looked at {} file(s) in {:.0} s ({})", self.wakes, self.rounds, self.stats, self.since.elapsed().as_secs_f64(), why.join(", "));
            }
            *self = WatchCost::new();
        }
    }
}

/// Which watched files are a mounted store's, and where an edit of each would sit in the edits
/// folder: asked once per watch set (each answer normalizes the path and walks the mounts).
#[derive(Default)]
pub(super) struct Virtual {
    pub(super) is: Vec<bool>,
    pub(super) rels: std::collections::HashMap<String, usize>,
}

impl Virtual {
    pub(super) fn of(files: &[(String, u32, Option<(std::time::SystemTime, u64)>)]) -> Virtual {
        let is: Vec<bool> = files.iter().map(|f| crate::vfs::in_store(&f.0)).collect();
        let rels = files.iter().enumerate().filter(|&(k, _)| is[k]).filter_map(|(k, f)| Some((crate::vfs::edit_rel(&f.0)?, k))).collect();
        Virtual { is, rels }
    }
}

/// One round's look at the watched files, as `stamp` gives them: a disk file's from its stat; the
/// virtual files' from one walk of the edits folder at the round's first virtual file, matched to
/// them by their place there. A round over thousands of virtual files costs the few edits, not a
/// path lookup and a failing stat each (two looks on every edit took 11-29 ms on a large app's 5,500).
pub(super) struct Look {
    pub(super) edits: std::cell::OnceCell<Option<crate::vfs::EditsLook>>,
    pub(super) watched: std::cell::OnceCell<std::collections::HashMap<usize, (std::time::SystemTime, u64)>>,
}

impl Look {
    pub(super) fn new() -> Look {
        Look { edits: std::cell::OnceCell::new(), watched: std::cell::OnceCell::new() }
    }

    /// The edits folder as this look walked it (once), None without one: the watched files'
    /// stamps and the read resources' ([`Resources::changed`]) come from the one walk.
    pub(super) fn edits(&self) -> Option<&crate::vfs::EditsLook> {
        self.edits.get_or_init(crate::vfs::EditsLook::now).as_ref()
    }

    /// Watched file `k` (`path`); one added since `virt` was taken is stat'ed on its own.
    pub(super) fn stamp(&self, virt: &Virtual, k: usize, path: &str) -> Option<(std::time::SystemTime, u64)> {
        if !virt.is.get(k).copied().unwrap_or(false) {
            return stamp(path);
        }
        let edits = self.watched.get_or_init(|| {
            self.edits().map(|l| l.entries().filter_map(|(rel, s)| Some((*virt.rels.get(rel)?, s))).collect()).unwrap_or_default()
        });
        Some(edits.get(&k).copied().unwrap_or((std::time::UNIX_EPOCH, 0)))
    }

    /// Every watched file's stamp, in their order. The disk files' stats, thousands on each pass
    /// over a checkout, are spread over the pool.
    pub(super) fn stamps(&self, virt: &Virtual, files: &[(String, u32, Option<(std::time::SystemTime, u64)>)]) -> Vec<Option<(std::time::SystemTime, u64)>> {
        let disk = |k: usize| !virt.is.get(k).copied().unwrap_or(false);
        let mut stamps = vec![None; files.len()];
        for (k, f) in files.iter().enumerate() {
            if !disk(k) { stamps[k] = self.stamp(virt, k, &f.0); }
        }
        let on_disk: Vec<_> = (0..files.len()).filter(|&k| disk(k)).collect();
        let runs: Vec<_> = on_disk.chunks(256).collect();
        let stats = crate::lint::par_each(&runs, |run| run.iter().map(|&k| stamp(&files[k].0)).collect::<Vec<_>>());
        for (&k, s) in on_disk.iter().zip(stats.into_iter().flatten()) { stamps[k] = s; }
        stamps
    }
}

/// The files of a mounted store the program read that are no compiled input (a kit, a level, a
/// shader file it loads at run time: resources), watched through the edits folder: a round that
/// sees the ledger move compares the folder's entries, from the round's one walk of it, with the
/// last such round's, and the changed ones the program read, probed or whose folder it listed are
/// the save's resources ([`Patched::waiting`]). The read paths are mapped to their place in the
/// edits folder once each, as they come ([`ProgramReads::fresh`]); a round costs the folder's
/// entries, whatever the program read. Its content is never read and it never reaches a compile
/// or a cache key: the program is told, and decides. Disk files (a checkout's) are not watched
/// here.
#[derive(Default)]
pub(super) struct Resources {
    /// read files by their place in the edits folder: their path as the program read it
    pub(super) files: std::collections::HashMap<String, String>,
    /// listed folders by their place in the edits folder: their path
    pub(super) dirs: std::collections::HashMap<String, String>,
    /// the edits folder's entries as the last round that looked saw them, and the whiteouts
    pub(super) stamps: std::collections::HashMap<String, (std::time::SystemTime, u64)>,
    pub(super) deleted: std::collections::BTreeSet<String>,
}

impl Resources {
    /// The edits folder and whiteouts as they are at the watcher's start: what the program reads
    /// from now on is what they hold.
    pub(super) fn now(look: &Look) -> Resources {
        let mut r = Resources::default();
        r.stamps = look.edits().map(|l| l.entries().map(|(rel, s)| (rel.to_string(), s)).collect()).unwrap_or_default();
        r.deleted = crate::vfs::edits_deleted();
        r
    }

    /// The paths the program looked at first since the last call, mapped to the edits folder.
    pub(super) fn take_reads(&mut self) {
        let fresh = match PROGRAM_READS.lock().unwrap().as_mut() {
            Some(r) => std::mem::take(&mut r.fresh),
            None => return,
        };
        for (dir, path) in fresh {
            if !crate::vfs::in_store(&path) { continue; }
            let Some(rel) = crate::vfs::edit_rel(&path) else { continue };
            if dir { self.dirs.insert(rel, path); } else { self.files.insert(rel, path); }
        }
    }

    /// The read files (and listed folders) that changed since the last call, by `look`'s walk of
    /// the edits folder: an edit added, rewritten or taken back, a whiteout added or dropped, a
    /// file added to or removed from a listed folder (its path and the folder's); none the
    /// program wrote, removed or made itself ([`crate::vfs::program_edited`]).
    pub(super) fn changed(&mut self, look: &Look) -> Vec<String> {
        self.take_reads();
        let now: std::collections::HashMap<String, (std::time::SystemTime, u64)> =
            look.edits().map(|l| l.entries().map(|(rel, s)| (rel.to_string(), s)).collect()).unwrap_or_default();
        let deleted = crate::vfs::edits_deleted();
        let mut moved: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        moved.extend(now.iter().filter(|(rel, s)| self.stamps.get(*rel) != Some(*s)).map(|(rel, _)| rel.as_str()));
        moved.extend(self.stamps.keys().filter(|rel| !now.contains_key(*rel)).map(String::as_str));
        moved.extend(deleted.symmetric_difference(&self.deleted).map(String::as_str));
        // (the program's own writes, removals and folders: no save's change)
        moved.retain(|rel| !crate::vfs::program_edited(rel));
        let mut out = std::collections::BTreeSet::new();
        for rel in moved {
            if let Some(path) = self.files.get(rel) { out.insert(path.clone()); }
            if let Some((dir, name)) = rel.rsplit_once('/') {
                if let Some(path) = self.dirs.get(dir) {
                    out.insert(path.clone());
                    out.insert(format!("{path}/{name}"));
                }
            }
        }
        self.stamps = now;
        self.deleted = deleted;
        out.into_iter().collect()
    }
}

/// Whether every changed path is an edit of a mounted store that the edits ledger committed:
/// devhub's ship-done (`relaxgit::finish`) renames each file into the edits folder and the ledger
/// last, so an edit whose file was in place when the ledger was renamed is whole, and a save after
/// it is not settled by it (its file came later). Told by the files' and the ledger's change times,
/// set by this machine's clock at each rename (a modified time is the saver's, set to its save).
/// An edit taken back has no file, and ship-done removes it before the ship's other files are in:
/// whole once the ledger no longer names it (or a whiteout does). Taken as whole at its removal,
/// a two-file ship patched as two groups, the tests ran the first alone, and that verdict was
/// taken for the ship's (11-17).
pub(super) fn committed_by_ledger<'a>(mut paths: impl Iterator<Item = &'a str>) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let changed_at = |m: &std::fs::Metadata| (m.ctime(), m.ctime_nsec());
        let Some(ledger) = crate::vfs::edits_record().and_then(|p| std::fs::metadata(p).ok()) else { return false };
        let mut any = false;
        let whole = paths.all(|p| {
            any = true;
            crate::vfs::in_store(p) && match crate::vfs::edited_disk_path(p) {
                Some(d) => std::fs::metadata(d).is_ok_and(|m| changed_at(&m) <= changed_at(&ledger)),
                None => !crate::vfs::take_back_pending(p),
            }
        });
        any && whole
    }
    #[cfg(not(unix))]
    {
        let _ = paths.next();
        false
    }
}

/// Whether a save of `paths` is whole only at the edits ledger, however still its files are:
/// each a mounted store's file the program never wrote. Such a file changes only through the
/// edits folder, and devhub's ship-done renames a ship's files in, then the ledger last
/// ([`committed_by_ledger`]). The program's own write puts its ledger record before its content,
/// so it and a disk save settle at the quiet window; so does an edits folder without a ledger.
pub(super) fn awaits_ledger<'a>(paths: impl Iterator<Item = &'a str>) -> bool {
    #[cfg(unix)]
    {
        if !crate::vfs::edits_record().is_some_and(|p| p.is_file()) { return false; }
        let mut any = false;
        let all = { paths }.all(|p| {
            any = true;
            crate::vfs::in_store(p) && crate::vfs::edit_rel(p).is_some_and(|rel| !crate::vfs::program_edited(&rel))
        });
        any && all
    }
    #[cfg(not(unix))]
    {
        let _ = paths;
        false
    }
}

/// What a save's settle ([`settle_save`]) ended with: every watched file's stamp then, the git
/// identities then, whether anything moved while it waited, how many stamps it read, and whether
/// it waited on the live watch.
pub(super) struct Settled {
    pub(super) stamps: Vec<Option<(std::time::SystemTime, u64)>>,
    pub(super) git: git::Snapshot,
    pub(super) moved: bool,
    pub(super) scanned: usize,
    pub(super) waited: bool,
}

/// Lets a save settle across the whole watch set. A native notification is a wakeup, not proof
/// that a checkout has finished: index.lock must be gone and HEAD, its ref and every changed file
/// must stay still for a full quiet window. Never give up waiting on a slow writer: a save of a
/// mounted store's files ends at its ledger, however long the writer takes between two of them
/// ([`awaits_ledger`]). `changed` takes every file that moved meanwhile, and `files` the sources
/// new in a changed source folder.
/// The window is `quiet`: [`LIVE_QUIET`], or [`BODY_QUIET`] for a save that may be one body's.
#[allow(clippy::too_many_arguments)]
pub(super) fn settle_save(files: &mut Vec<(String, u32, Option<(std::time::SystemTime, u64)>)>, virt: &Virtual, changed: &mut Vec<usize>, events: &mut Option<LiveWatch>,
    inputs: &mut Inputs, repositories: &mut git::Repositories, settled_git: &git::Snapshot, wait: &mut SettleWait, quiet: std::time::Duration) -> Settled {
    let look = Look::new();
    let mut last: Vec<_> = look.stamps(virt, files);
    let mut git_state = repositories.snapshot();
    let mut still_since = Instant::now();
    let (mut any_moved, mut scanned) = (false, 0);
    // an overlay edit its ledger committed is whole: one look, no quiet window (100 ms of
    // every overlay edit's save -> frame)
    let mut committed = committed_by_ledger(changed.iter().map(|&k| files[k].0.as_str()));
    let mut waited = false;
    loop {
        if !committed {
            // the rest of the quiet window, or for an overlay edit until the watch hears a file
            // or the ledger: one seen between its file's rename and ship-done's last write, the
            // ledger's, goes on at that rename (a third of overlay edits waited out the whole
            // window, 11-03). Every file is looked at below, so an event is only a wakeup; a
            // disk save waits out the window without a look per event (a checkout's files).
            let left = quiet.saturating_sub(still_since.elapsed());
            // (past the window, a save that waits for its ledger looks again a window at a time)
            let left = if left.is_zero() && awaits_ledger(changed.iter().map(|&k| files[k].0.as_str())) { LIVE_QUIET } else { left };
            let overlay = cfg!(unix) && !changed.is_empty() && changed.iter().all(|&k| crate::vfs::in_store(&files[k].0));
            let rewatch = match events.as_mut().filter(|_| overlay) {
                Some(w) => {
                    waited = true;
                    // whole milliseconds, rounded up: a wait that ends short of the window
                    // would look again at once
                    w.wait(Some(std::time::Duration::from_millis(left.as_micros().div_ceil(1000) as u64)));
                    w.changed().is_none()
                }
                None => {
                    std::thread::sleep(left);
                    false
                }
            };
            // events lost, or a new edit recorded (it may have made a folder): watched anew
            if rewatch { *events = LiveWatch::new(files.iter().map(|f| f.0.as_str())); }
            committed = committed_by_ledger(changed.iter().map(|&k| files[k].0.as_str()));
        }
        let additions = inputs.discover_sources(files.iter().map(|f| f.0.as_str()));
        if !additions.is_empty() {
            let known: std::collections::HashSet<_> = files.iter().map(|f| f.0.clone()).collect();
            for path in additions {
                if !known.contains(&path) { files.push((path, u32::MAX, None)); }
            }
            repositories.include(files.iter().map(|f| f.0.as_str()));
            *events = LiveWatch::new(files.iter().map(|f| f.0.as_str()));
        }
        let look = Look::new();
        let now: Vec<_> = look.stamps(virt, files);
        scanned += files.len();
        for (k, f) in files.iter().enumerate() {
            if now[k] != f.2 { changed.push(k); }
        }
        changed.sort_unstable();
        changed.dedup();
        let next_git = repositories.snapshot();
        let moved = moved_file(files, &now, &last)
            .or_else(|| next_git.moved_from(&git_state).map(|p| format!("{} moved", p.display())))
            .or_else(|| next_git.holding(wait.save, settled_git).map(|p| format!("{} is there", p.display())));
        last = now;
        git_state = next_git;
        if let Some(what) = moved {
            wait.moved(&what, || wait_name(&changed[..], &files[..]));
            any_moved = true;
            still_since = Instant::now();
        } else if committed {
            break;
        } else if still_since.elapsed() >= quiet {
            if !awaits_ledger(changed.iter().map(|&k| files[k].0.as_str())) { break; }
            // still, and its ledger not in: its writer is between two of its files. A busy box
            // spaced one ship's two files 300 ms apart; the window took the first alone, and a
            // struct's new field the second added was refused E0560 on the first's patch (11-24).
            wait.moved("its edits ledger", || wait_name(&changed[..], &files[..]));
        }
        committed = false;
    }
    Settled { stamps: last, git: git_state, moved: any_moved, scanned, waited }
}

/// Whether a changed watched path that no running file has is one a round answers for (a live
/// test session reruns its tests: a data file they may read): a file, never a folder. A folder is
/// a directory identity: its stamp moves whenever an entry in it is made, renamed or removed, a
/// shipped file on its way in among them, and it is no edit of its own. Asked of the vfs: a
/// mounted store's folders are on no disk, so the disk's answer took every one for a file. A
/// round that saw a ship's folder before the file in it answered the ship with a rerun of the
/// code from before it, and a red written against a shader passed (11-17).
pub(super) fn answers_unloaded(path: &str) -> bool {
    !crate::vfs::is_dir(path)
}

pub(super) fn gate_note(g: u8) {
    static LAST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(255);
    if LAST.swap(g, Ordering::Relaxed) != g && live_trace() {
        eprintln!("relax live: watcher gate {} at t={:.0} ms", ["open", "domain loading", "no first present", "restart required"][g as usize], crate::clock::ms_since_start());
    }
}

/// The native file watch of the live set. A virtual file (a store run with an edits folder) is
/// watched where its edit lives, when that folder exists; the edits record, which every new edit
/// replaces, stands for the rest: its event is a whole scan and a new watch (new folders).
/// Without this a store run fell back to polling every file (5% of a core idle on an app).
pub(super) struct LiveWatch {
    pub(super) watch: watch_events::Watch,
    /// watch index -> watched file index (usize::MAX: the edits record)
    pub(super) files: Vec<usize>,
}

impl LiveWatch {
    pub(super) fn new<'a>(paths: impl Iterator<Item = &'a str>) -> Option<Self> {
        let mut watched: Vec<String> = Vec::new();
        let mut files = Vec::new();
        let mut any_virtual = false;
        for (i, p) in paths.enumerate() {
            if crate::vfs::in_store(p) {
                any_virtual = true;
                let Some(at) = crate::vfs::edit_location(p) else { continue };
                if !at.parent().is_some_and(|d| d.is_dir()) { continue; }
                watched.push(at.to_string_lossy().into_owned());
            } else {
                // (a folder mount's file is watched where it is on disk)
                watched.push(crate::vfs::on_disk(p).into_owned());
            }
            files.push(i);
        }
        if any_virtual {
            watched.push(crate::vfs::edits_record()?.to_string_lossy().into_owned());
            files.push(usize::MAX);
        }
        Some(Self { watch: watch_events::Watch::new(watched.iter().map(String::as_str))?, files })
    }
    pub(super) fn wait(&mut self, timeout: Option<std::time::Duration>) { self.watch.wait(timeout) }
    /// None: events may have been lost, or a new edit was recorded: stat every file, watch again.
    pub(super) fn changed(&mut self) -> Option<Vec<usize>> {
        let ids = self.watch.changed()?;
        let files: Vec<usize> = ids.into_iter().map(|k| self.files[k]).collect();
        if files.contains(&usize::MAX) { return None; }
        Some(files)
    }
}

/// The edits ledger (`.makepad-run-edits`) as the watcher last looked at the virtual files. A
/// mounted store's file changes only through the edits folder, and every edit rewrites the ledger
/// (a devhub ship writes it last, after its files): while it stands still the virtual files are
/// as they were, and their stamps (an edits-folder lookup and a failing stat each; 2,700 files
/// every 100 ms took a third of a core on a phone) are not read. A round that sees it move looks
/// at every virtual file, whatever woke it, and only that round takes the new stamp. (A backstop
/// round that took it without looking lost overlay edits for good, 11-03: the stamp moved between
/// a ship's ledger write and its file event, whose round then found the ledger quiet.)
pub(super) struct Ledger(pub(super) Option<(std::time::SystemTime, u64)>);

impl Ledger {
    pub(super) fn now() -> Ledger {
        Ledger(crate::vfs::edits_ledger_stamp())
    }

    /// The watched files a round stats, given the ledger's stamp now: every disk file (`full`), or
    /// those the native watch named (none: the polled hot set's disk files); and every virtual
    /// file when the ledger moved.
    pub(super) fn round(&mut self, now: Option<(std::time::SystemTime, u64)>, full: bool, named: Option<Vec<usize>>, hot: &[usize], virt: &[bool]) -> Vec<usize> {
        let disk = |k: &usize| !virt[*k];
        let mut ids: Vec<usize> = if full { (0..virt.len()).filter(disk).collect() } else { named.unwrap_or_else(|| hot.iter().copied().filter(disk).collect()) };
        if now != self.0 {
            self.0 = now;
            ids.extend((0..virt.len()).filter(|&k| virt[k]));
            ids.sort_unstable();
            ids.dedup();
        }
        ids
    }
}

/// Stillness, not an overall deadline: a busy checkout can take as long as it needs. Also the
/// stat poll of a watch without native file events.
pub(super) const LIVE_QUIET: std::time::Duration = std::time::Duration::from_millis(100);

/// The quiet window of a save of one loaded source file whose text differs from the running one
/// inside a single fn body: a file still being written lacks its end, so it differs past every
/// body, and a checkout's other files make edits of their own. Such an edit takes the rest of
/// [`LIVE_QUIET`] only when it does not apply (the file it needs may follow).
pub(super) const BODY_QUIET: std::time::Duration = std::time::Duration::from_millis(10);

/// A save that empties its file and then writes it is two changes, the first of which wakes the
/// watch: the first look waits this long, so that both are in it.
const BODY_WRITTEN: std::time::Duration = std::time::Duration::from_millis(2);

/// The one loaded Rust file on disk among `changed`, beside folders whose entries it moved.
pub(super) fn single_source(files: &[WatchFile], changed: &[usize]) -> Option<usize> {
    let mut sources = changed.iter().copied().filter(|&k| !crate::vfs::is_dir(&files[k].0));
    let k = sources.next().filter(|_| sources.next().is_none())?;
    (files[k].1 != u32::MAX && files[k].0.ends_with(".rs") && !crate::vfs::in_store(&files[k].0)).then_some(k)
}

/// Whether `new` differs from the running text `old` inside one fn's body alone.
pub(super) fn within_one_body(old: &crate::parser::ParsedFile, new: &[u8]) -> bool {
    let was = &old.src[..old.src_len as usize];
    let lead = was.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = was[lead..].iter().rev().zip(new[lead..].iter().rev()).take_while(|(a, b)| a == b).count();
    let (lo, hi) = (lead, was.len() - tail);
    old.ast.items.iter().any(|item| fn_body_span(old, &item.kind).is_some_and(|(a, b)| (a as usize) < lo && hi < b as usize && b <= old.src_len))
}

/// A save's wait for the tree to settle (its quiet window, and the rounds an `again` adds): said
/// once it is a second long, naming what moved then, and again when it ends. It has no end of
/// its own (a slow writer is waited for); silent, a save held back by a lock or by a watched
/// folder something keeps writing in looked like one the session ignored (relax#33).
pub(super) struct SettleWait {
    pub(super) since: Instant,
    /// the first change seen: a lock made since can be this save's writer's (git::Snapshot::holding)
    pub(super) save: std::time::SystemTime,
    /// the saved file(s), for the lines
    pub(super) file: String,
    pub(super) said: bool,
}

impl SettleWait {
    pub(super) fn new(file: String) -> SettleWait {
        SettleWait { since: Instant::now(), save: std::time::SystemTime::now(), file, said: false }
    }

    /// `what` moved (or holds the tree): said once the wait is a second long, naming the saved
    /// files as they are then (`file`, None: as at the start)
    pub(super) fn moved(&mut self, what: &str, file: impl FnOnce() -> Option<String>) {
        if !self.said && self.since.elapsed() >= std::time::Duration::from_secs(1) {
            self.said = true;
            if let Some(file) = file() { self.file = file; }
            eprintln!("relax live: {}: waits for the tree to settle ({what})", self.file);
        }
    }
}

/// What a settle wait's lines name: the program's files among `changed`, else what changed. A
/// source folder's stamp moves with its files, and before them when a writer first makes a
/// temporary file there, so a wait that began with the folder names the file once it is saved.
pub(super) fn wait_name(changed: &[usize], files: &[(String, u32, Option<(std::time::SystemTime, u64)>)]) -> Option<String> {
    let loaded: Vec<usize> = changed.iter().copied().filter(|&k| files[k].1 != u32::MAX).collect();
    let named: &[usize] = if loaded.is_empty() { changed } else { &loaded };
    let first = files.get(*named.first()?)?.0.as_str();
    Some(if named.len() > 1 { format!("{first} (and {} more)", named.len() - 1) } else { first.to_string() })
}

impl Drop for SettleWait {
    fn drop(&mut self) {
        if self.said { eprintln!("relax live: {}: the tree settled after {:.1} s", self.file, self.since.elapsed().as_secs_f64()); }
    }
}

/// The first watched file whose stamp differs between two looks ("<path> moved"); one the watch
/// added since names the last file
pub(super) fn moved_file(files: &[(String, u32, Option<(std::time::SystemTime, u64)>)], now: &[Option<(std::time::SystemTime, u64)>], before: &[Option<(std::time::SystemTime, u64)>]) -> Option<String> {
    if now == before { return None; }
    let k = now.iter().zip(before).position(|(a, b)| a != b).unwrap_or(now.len().saturating_sub(1));
    files.get(k).map(|f| format!("{} moved", f.0))
}

/// How often a watcher whose startup scan waits for the first frames to pass looks again.
pub(super) const STARTUP_SCAN_LOOK: std::time::Duration = std::time::Duration::from_millis(50);

/// The harness is parked: verify this group, run its tests, then undo faulting code before another edit.
pub(super) unsafe fn test_edit(up: *mut Unit, paths: Vec<String>, o: &mut Outcome, undos: &mut Vec<Undo>) -> Vec<(u32, u32)> {
    use crate::harness::live;
    let what = paths.join(", ");
    let mut edit = live::Edit { paths, group: o.group, compile_ms: Some(o.ms[2]), restarted: false, changed: o.test_changes.clone(), patch: Some((o.changed, o.names.len())), reverted: Vec::new() };
    for line in &o.lines { eprintln!("relax live:   {line}"); }
    if o.rung != Rung::Patch {
        patch_refused_event(&what, o.rung == Rung::Refuse, &o.lines);
        if o.rung == Rung::Restart {
            if edit.group == 0 { edit.group = crate::owner::call(crate::owner::Class::Program, || (*up).begin_patch()); }
            live::restart(edit, &what);
        }
        return Vec::new();
    }
    eprintln!("relax live: {what}: patched ({} item(s) changed, {} fn(s) installed) in {:.1} ms", o.changed, o.names.len(), o.ms.iter().sum::<f64>());
    // the warnings of the bodies it changed or added, as the test check reports them (those that
    // rest on every body -- dead code, unused imports -- wait for the next test check)
    let mut bodies = o.bodies.clone();
    if let Some(u) = &o.undo { bodies.extend(u.added.iter().copied()); }
    let check = crate::owner::call(crate::owner::Class::Program, || crate::check::live_lints(&(*up).prog, &(*up).tcx, &bodies));
    for l in check.lints.iter().chain(check.borrows.iter().map(|(_, e)| e)) {
        eprintln!("relax live:   {l}");
    }
    live::note_borrows(&check.owners, check.borrows);
    patch_landed(edit.paths.iter().cloned(), changed_items(up, o));
    let mut pending = Vec::new();
    if let Some(undo) = o.undo.take() {
        let ids = crate::owner::call(crate::owner::Class::Program, || unverified_patch(up, o.group));
        if !ids.is_empty() {
            UNVERIFIED_PATCHES.fetch_add(1, Ordering::AcqRel);
            pending.push(PendingPatch { group: o.group, what: what.clone(), ids, event_seq: crate::inspect::events::last_seq(), installed: Instant::now(), asked: Vec::new(), held: Vec::new() });
        }
        undos.push(undo);
    }
    if pending.is_empty() { patch_verified_event(&what, o.group, &[], &[]); }
    while !pending.is_empty() {
        let back = settle_verdicts(up, &mut pending, undos);
        if !back.is_empty() { return back; }
        if !pending.is_empty() { std::thread::sleep(std::time::Duration::from_millis(5)); }
    }
    let mut back = Vec::new();
    loop {
        // each run starts from the program's initial statics, as a fresh run does; when they
        // cannot go back in this process, the tests restart into a fresh one (a failed restart
        // runs them here, and the verdict says the statics were carried)
        if let Err(why) = live::fresh_statics(up) {
            live::restart(edit.clone(), &why);
        }
        let faults = live::rerun(&edit);
        // A later group may depend on the faulting one: unwind newest first, as SPEC-V does.
        let Some(first) = undos.iter().position(|u| faults.contains(&u.group)) else { break };
        let mut groups = Vec::new();
        let mut names = Vec::new();
        let mut tail = undos.split_off(first);
        let mut restart = None;
        while let Some(undo) = tail.pop() {
            let (g, versions) = (undo.group, undo.versions.clone());
            match rollback(up, undo, "a fault in live test code") {
                Ok(n) => {
                    groups.push(g);
                    back.extend_from_slice(&versions);
                    names.extend(n);
                }
                Err(r) => {
                    restart = Some(r.why);
                    tail.push(r.undo);
                    break;
                }
            }
        }
        undos.extend(tail);
        // (newest first, the only refusal is a later layout group with no undo record here)
        if let Some(r) = &restart {
            eprintln!("relax live: {what}: a faulting patch group is not rolled back: {r}");
        }
        if groups.is_empty() {
            break;
        }
        crate::inspect::events::emit("patchreverted", &verdict_key(&what), &format!(
            "\"edit\":[{}],\"reverted\":true,\"groups\":{:?},\"fns\":[{}],\"error\":\"a fault in live test code\"",
            edit.paths.iter().map(|p| json_str(p)).collect::<Vec<_>>().join(","), groups, names.iter().map(|n| json_str(n)).collect::<Vec<_>>().join(",")));
        eprintln!("relax live: {what}: reverted patch groups {groups:?}; rerunning tests on the code from before them (their verdict is none on the saved source)");
        edit.compile_ms = None;
        edit.changed = None;
        edit.patch = None;
        edit.reverted.extend(groups);
        if restart.is_some() {
            break;
        }
    }
    back
}

pub(super) const DEFERRED_MTIME_SLOP: std::time::Duration = std::time::Duration::from_secs(2);
/// Never matches a disk stamp, a deletion, or an unedited mounted-store file.
pub(super) const DEFERRED_INVALID_STAMP: inputs::Stamp = Some((std::time::UNIX_EPOCH, u64::MAX));

pub(super) fn initial_ledger(inputs: &Inputs, files: &[WatchFile]) -> Ledger {
    if files.iter().any(|f| f.2 == DEFERRED_INVALID_STAMP && crate::vfs::in_store(&f.0)) {
        Ledger(DEFERRED_INVALID_STAMP)
    } else if let Some(stamp) = inputs.edits_ledger {
        Ledger(stamp)
    } else {
        Ledger::now()
    }
}

fn is_std_source(path: &str, std_dir: &str) -> bool {
    !std_dir.is_empty() && crate::vfs::relative_path(path, std_dir).is_some()
}

struct LoadedSources {
    ledger_moved: bool,
    own: std::collections::HashMap<String, u32>,
    std_loaded: Vec<(String, u32)>,
    hashes: std::collections::HashMap<String, u128>,
}

fn snapshot_loaded_sources(
    prog: &crate::program::Program,
    inputs: &Inputs,
    std_dir: &str,
) -> LoadedSources {
    let cutoff = inputs
        .deferred_since
        .map(|t| t.checked_sub(DEFERRED_MTIME_SLOP).unwrap_or(std::time::UNIX_EPOCH));
    let deferred = cutoff.is_some();
    let ledger_moved = deferred
        && inputs.edits_ledger.is_some_and(|l0| crate::vfs::edits_ledger_stamp() != l0);
    let all = prog.current_source_files(|p| own_source(p, std_dir) || (deferred && is_std_source(p, std_dir)));
    let mut own = std::collections::HashMap::with_capacity(all.len());
    let mut std_loaded = Vec::new();
    let mut hashes = std::collections::HashMap::new();
    for (path, file) in all {
        let is_std = is_std_source(&path, std_dir);
        if let Some(cutoff) = cutoff {
            let needs_hash = match inputs.paths.get(&path) {
                Some((st, inputs::Kind::Source | inputs::Kind::Std)) => {
                    st.is_none_or(|(mt, _)| mt >= cutoff) || (ledger_moved && crate::vfs::in_store(&path))
                }
                None => !is_std && std::path::Path::new(&path).is_absolute(),
                _ => false,
            };
            if needs_hash {
                if let Some(pf) = prog.files.get(file as usize) {
                    hashes.insert(path.clone(), pf.source_hash(&path));
                }
            }
        }
        if is_std {
            std_loaded.push((path, file));
        } else {
            own.insert(path, file);
        }
    }
    LoadedSources { own, std_loaded, hashes, ledger_moved }
}

fn reconcile_deferred_with_hashes(
    inputs: &Inputs,
    files: &mut [WatchFile],
    loaded_hashes: &std::collections::HashMap<String, u128>,
    cutoff: std::time::SystemTime,
    ledger_moved: bool,
) {
    let mut recent_provided = Vec::new();
    for (idx, f) in files.iter_mut().enumerate() {
        if f.2 == DEFERRED_INVALID_STAMP {
            continue;
        }
        let kind = inputs.paths.get(&f.0).map(|(_, k)| k);
        if matches!(kind, Some(inputs::Kind::Source | inputs::Kind::Std))
            || (kind.is_none() && f.1 != u32::MAX)
        {
            if !f.2.is_none_or(|(mt, _)| mt >= cutoff) && !(ledger_moved && crate::vfs::in_store(&f.0)) {
                continue;
            }
            if let Some(&loaded_hash) = loaded_hashes.get(&f.0) {
                let diverged = match crate::vfs::read(&f.0) {
                    Ok(bytes) => crate::crate_image::file_hash(&f.0, &bytes) != loaded_hash,
                    Err(_) => true,
                };
                if diverged {
                    f.2 = DEFERRED_INVALID_STAMP;
                }
            }
        } else if matches!(kind, Some(inputs::Kind::Provided))
            && (f.2.is_none_or(|(mt, _)| mt >= cutoff) || (ledger_moved && crate::vfs::in_store(&f.0)))
        {
            recent_provided.push(idx);
        }
    }
    if !recent_provided.is_empty() {
        if let Some((pkgs, only)) = inputs.provided_check.as_ref() {
            if matches!(
                crate::provided::check_sources(pkgs, *only),
                Err(crate::provided::SourceCheckError::Changed(_))
            ) {
                for idx in recent_provided {
                    files[idx].2 = DEFERRED_INVALID_STAMP;
                }
            }
        }
    }
}

fn finish_watch_files(
    loaded: LoadedSources,
    inputs: &mut Inputs,
    std_dir: &str,
) -> Vec<WatchFile> {
    let cutoff = inputs
        .deferred_since
        .map(|t| t.checked_sub(DEFERRED_MTIME_SLOP).unwrap_or(std::time::UNIX_EPOCH));
    let deferred = cutoff.is_some();
    let mut files: Vec<WatchFile> = inputs
        .paths
        .iter()
        .map(|(p, (st, _))| (p.clone(), loaded.own.get(p).copied().unwrap_or(u32::MAX), *st))
        .collect();
    for (p, file) in loaded.own {
        if inputs.paths.contains_key(&p) {
            continue;
        }
        if crate::vfs::is_file(&p) {
            match stamp(&p) {
                Some(s) => files.push((p, file, Some(s))),
                None if deferred && std::path::Path::new(&p).is_absolute() => {
                    let kind = inputs.missing_loaded_kind(&p, std_dir);
                    inputs.paths.insert(p.clone(), (DEFERRED_INVALID_STAMP, kind));
                    files.push((p, file, DEFERRED_INVALID_STAMP));
                }
                None => files.push((p, file, None)),
            }
        } else if deferred && std::path::Path::new(&p).is_absolute() {
            let kind = inputs.missing_loaded_kind(&p, std_dir);
            inputs.paths.insert(p.clone(), (DEFERRED_INVALID_STAMP, kind));
            files.push((p, file, DEFERRED_INVALID_STAMP));
        }
    }
    if deferred {
        for (p, file) in loaded.std_loaded {
            if inputs.paths.contains_key(&p) {
                continue;
            }
            if !crate::vfs::is_file(&p) && std::path::Path::new(&p).is_absolute() {
                inputs.paths.insert(p.clone(), (DEFERRED_INVALID_STAMP, inputs::Kind::Std));
                files.push((p, file, DEFERRED_INVALID_STAMP));
            }
        }
    }
    if let Some(cutoff) = cutoff {
        reconcile_deferred_with_hashes(inputs, &mut files, &loaded.hashes, cutoff, loaded.ledger_moved);
    }
    files
}

#[cfg(test)]
pub(super) fn build_watch_files_from_prog(
    prog: &crate::program::Program,
    inputs: &mut Inputs,
    std_dir: &str,
) -> Vec<WatchFile> {
    let loaded = snapshot_loaded_sources(prog, inputs, std_dir);
    finish_watch_files(loaded, inputs, std_dir)
}

pub(super) unsafe fn build_watch_files(
    up: *mut Unit,
    inputs: &mut Inputs,
    std_dir: &str,
) -> Vec<WatchFile> {
    let loaded = crate::owner::call(crate::owner::Class::Program, || {
        snapshot_loaded_sources(&(*up).prog, inputs, std_dir)
    });
    finish_watch_files(loaded, inputs, std_dir)
}

/// `--verbose`: a save of the program's sources is patched from here on.
pub(crate) fn note_watching(files: usize) {
    eprintln!("relax live: watching {files} source files; session log {}", live_log_path());
}

pub(super) unsafe fn watch(up: *mut Unit, inputs: Inputs) {
    watch_inner(up, inputs, None, None)
}

pub(super) unsafe fn watch_inner(up: *mut Unit, mut inputs: Inputs,
    pool: Option<&[crate::cache::pool_runtime::desktop::Witness]>, synced_dock: Option<DockGate>) {
    if live_trace() {
        eprintln!("relax live: watcher up at t={:.0} ms (recovering {}, replacement {})", crate::clock::ms_since_start(), crate::hot_failure::recovering(), crate::hot_failure::replacement_running());
    }
    // (hot_fail.py's late-watcher case: a restart's replacement whose watcher comes up after the
    // next save, as one on a loaded box did, 11-19; the save is this run's to patch, from the
    // stamps its resolve took)
    if crate::hot_failure::replacement() {
        if let Some(ms) = std::env::var("RELAX_TEST_LATE_WATCHER").ok().and_then(|v| v.parse::<u64>().ok()) {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }
    // a body that includes a file for the first time: the watcher watches it from now on
    crate::sip::on_late_new(watch_events::kick);
    // The probe is ordered by anchored name. Its paths can have a different
    // order in this checkout, so index them once at the live handoff.
    let pool = pool.map(|files| files.iter().map(|w| (w.path.as_str(), w)).collect::<crate::fxhash::HashMap<_, _>>());
    inputs.add_runner();
    *LOADED_HEADS.lock().unwrap_or_else(|e| e.into_inner()) = inputs.heads.clone();
    let std_dir = std::env::var("RELAX_STD").unwrap_or_default();
    // (path, running file index, last stamp)
    // the program's own source files (not std, registry or git dependencies), loaded so far
    let own_files = |u: &Unit| -> Vec<(String, u32)> {
        u.prog.current_source_files(|p| own_source(p, &std_dir)).into_iter().filter(|(p, _)| crate::vfs::is_file(p)).collect()
    };
    // Install native watches from resolve's original stamps immediately. The boot and its
    // incoming app domain need only one owner snapshot once normal live edits can run.
    let ready_file = std::env::var_os("RELAX_LIVE_READY");
    let mut deferred_snapshot = crate::run::hosted_run() && ready_file.is_none()
        && !crate::harness::live::enabled() && !jit::live_edits_open();
    let mut files: Vec<WatchFile> = if deferred_snapshot {
        inputs.paths.iter().map(|(p, (s, _))| (p.clone(), u32::MAX, *s)).collect()
    } else {
        build_watch_files(up, &mut inputs, &std_dir)
    };
    // Proc-macro source crates are stripped from the app graph. Their inputs and
    // directories still participate in the existing watcher's changed-path batch.
    for path in crate::native_macros::paths() {
        if !files.iter().any(|f| f.0 == path) { let s = stamp(&path); files.push((path, u32::MAX, s)); }
    }
    set_watch_inputs(&inputs, &files);
    // the files the program's own code includes (include_str!/include_bytes!): a save of one is
    // an edit of the files that include it (`include_edits`). Bodies read more as they compile:
    // each is watched from its read (late_count moves).
    let add_included = |files: &mut Vec<WatchFile>| -> bool {
        let mut added = false;
        for path in included_files(&std_dir) {
            if !files.iter().any(|f| f.0 == path) { let s = stamp(&path); files.push((path, u32::MAX, s)); added = true; }
        }
        added
    };
    let mut late_seen = crate::sip::late_count();
    add_included(&mut files);
    // the post-boot loader adds files after boot; each is watched from its load (an
    // edit made before it is simply what the load read)
    let mut loads_seen = jit::DEFERRED_LOADS.load(std::sync::atomic::Ordering::Relaxed);
    let mut events = LiveWatch::new(files.iter().map(|f| f.0.as_str()));
    let mut repositories = git::Repositories::default();
    repositories.include(files.iter().map(|f| f.0.as_str()));
    // the git identities as the tree last settled: a lock older than a save holds it only while
    // its repository moved since (git::Snapshot::holding)
    let mut settled_git = repositories.snapshot();
    // a save's wait for the tree that an `again` re-queued: the next round goes on with it
    let mut settle_wait: Option<SettleWait> = None;
    let mut again_wait = false;
    // (a precompiled run said so once it held its sources: PoolWatch)
    if pool.is_none() && crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) { note_watching(files.len()); }
    // the readiness signal for tools and tests, whatever the log verbosity: RELAX_LIVE_READY=<file>
    // gets the watched file count once the watcher runs (edits saved from now on are seen)
    if let Some(ready) = ready_file { let _ = std::fs::write(ready, format!("{}\n", files.len())); }
    if live_trace() {
        eprintln!("relax live: watching {} files at t={:.0} ms (recovering {})", files.len(), crate::clock::ms_since_start(), crate::hot_failure::recovering());
    }
    let mut undos: Vec<Undo> = Vec::new();
    // SPEC-V: patches that ran before their verdict
    let mut pending: Vec<PendingPatch> = Vec::new();
    // with native file events a round runs only on an event or a kick: a watcher at rest makes no
    // system call. Without them a save is seen within 100 ms; one round is a stat per watched file
    // (RELAX_LIVE_TRACE=1 prints its cost once)
    let mut traced = !live_trace();
    // the hot set (no native events): the program's own package (its root crate's directory) and
    // every file saved this session, polled every 5 ms (a few stats); every file every 100 ms
    let mut hot: Vec<usize> = {
        let dir = crate::owner::call(crate::owner::Class::Program, || {
            let u = &*up;
            let root = crate::layout::root_crate() as usize;
            u.prog.crates.get(root).and_then(|c| u.prog.mods.get(c.root_mod as usize)).and_then(|m| u.prog.file_paths.get(m.file as usize)).and_then(|p| std::path::Path::new(p).parent().map(|d| d.to_string_lossy().into_owned()))
        });
        match dir {
            Some(d) => files.iter().enumerate().filter(|(_, f)| crate::vfs::relative_path(&f.0, &d).is_some()).map(|(k, _)| k).take(64).collect(),
            None => Vec::new(),
        }
    };
    // Refused texts stay pending until a batch containing them applies, or they
    // return to their running text. Every tree change retries the entire set, and
    // nothing else does: a batch's inputs are its files, so an unchanged tree
    // compiles the same verdict (no timer; at rest the watch makes no wakeup).
    let mut stalled: std::collections::HashMap<usize, (Vec<u8>, Vec<String>)> = std::collections::HashMap::new();
    // one more round at once, whatever the events say: a write resumed while the batch was read,
    // or files moved outside a dock app's sync
    let mut again = false;
    // installed patches whose landing is checked once LANDING has passed: (when, patch group, the
    // edit, paths, whether old code still running restarts the app: needs_landing_check)
    let mut landing: Vec<(Instant, u32, String, Vec<String>, bool)> = Vec::new();
    let mut last_scan = Instant::now();
    // a WM dock app: only a devhub sync of landed work may change its code (`DockGate`)
    let mut first_sync = synced_dock.is_some();
    let mut dock = synced_dock.or_else(DockGate::from_env);
    // the edits ledger as the last round that looked at the virtual files saw it (`Ledger`), and
    // which files are a mounted store's (asked once per watch set: the lookup normalizes the path
    // and walks the mounts)
    let mut ledger = initial_ledger(&inputs, &files);
    // the files the program read that are no compiled input, as the edits folder holds them now
    let mut resources = Resources::now(&Look::new());
    let mut cost = WatchCost::new();
    let mut virt = Virtual::default();
    let mut startup_scan = true;
    let mut restart_required = false;
    let mut restart_message = String::new();
    // a failed edit's recovery held the watch: the round after it looks at every file. The saves
    // said held meanwhile, by their stamp then (each save one line)
    let mut recovered = false;
    let mut held_saves: std::collections::HashMap<usize, Option<(std::time::SystemTime, u64)>> = std::collections::HashMap::new();
    // the files of the edit a rebuild of makepad is for (a live test session's restart names them)
    let mut host_edit: Vec<String> = Vec::new();
    let mut revision = 0;
    // the last two path parts say which crate and file
    let short = |p: &str| -> String { let v: Vec<&str> = p.rsplit('/').take(2).collect(); v.into_iter().rev().collect::<Vec<_>>().join("/") };
    crate::harness::live::wait_initial();
    crate::run_threads::on_end(watch_events::kick);
    // (from a run's first step of its end no edit goes into it: what the edit queues would keep its
    // end waiting, and the next run reads the sources anyway)
    while !crate::run_threads::ending() && !crate::run_threads::run_ending() {
        crate::hot_failure::pump();
        if crate::hot_failure::recovering() {
            // A failed edit's recovery (the restart it offered, which may wait for the person)
            // holds every edit until it ends. Each save meanwhile says so: held in silence, it
            // looked like an edit the session ignored (relax#33). The notifications taken here
            // named them; the round after the recovery looks at every file.
            let named: Vec<usize> = match events.as_mut().map(|w| w.changed()) {
                Some(Some(named)) => named,
                // (events lost: every file once, and a new watch)
                Some(None) => {
                    events = LiveWatch::new(files.iter().map(|f| f.0.as_str()));
                    (0..files.len()).collect()
                }
                // (no native watch: the polled hot set)
                None => hot.clone(),
            };
            if !named.is_empty() {
                if virt.is.len() != files.len() { virt = Virtual::of(&files); }
                let look = Look::new();
                for k in named.into_iter().filter(|&k| k < files.len()) {
                    let now = look.stamp(&virt, k, &files[k].0);
                    if now != files[k].2 && held_saves.get(&k) != Some(&now) {
                        held_saves.insert(k, now);
                        eprintln!("relax live: {}: held: a failed edit's recovery (its restart) is under way; this edit applies once it ends", short(&files[k].0));
                    }
                }
            }
            recovered = true;
            std::thread::sleep(std::time::Duration::from_millis(100));
            continue;
        }
        // pinned (`inspect pin on`, an operation runs on this app): no edit or landing reaches it
        // and it does not restart; on unpin one whole scan catches up
        if PINNED.load(std::sync::atomic::Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(100));
            continue;
        }
        // native file events: sleep on them while nothing else is in flight (startup, a domain
        // loading, verdicts pending, an open stream); else the 5 ms poll. Every other input wakes
        // it (watch_events::kick: a streamed edit, a domain's inputs, the post-boot loader's files,
        // a late include, the startup's end, an unpin, a recovery, a disarmed real-time root); a
        // timeout only for what is due (a landing check, the startup scan). At rest it makes no
        // system call.
        let quiet = (crate::harness::live::enabled() || jit::live_edits_open()) && !DOMAIN_LOADING.load(std::sync::atomic::Ordering::Acquire)
            && pending.is_empty() && !streams_busy(up);
        let t_wait = Instant::now();
        match events.as_mut() {
            Some(w) if quiet => {
                let next = again.then_some(std::time::Duration::ZERO)
                    .into_iter().chain(landing.iter().map(|l| l.0.saturating_duration_since(Instant::now())))
                    // (a restored front is watched for the save that asked for it)
                    .chain(startup_scan.then_some(if pool.is_some() { std::time::Duration::ZERO } else { STARTUP_SCAN_LOOK })).min();
                w.wait(next.map(|t| t.max(std::time::Duration::from_millis(5))));
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(5)),
        }
        let woke = Instant::now();
        // a kept closure's first trait object, made after its patch (by an old frame, or kept
        // code): held for a restart from now
        for (path, l) in unsafe { late_held(up) } {
            let what = short(&path).to_string();
            eprintln!("relax live: {what}: {l}");
            let held: Vec<String> = l.strip_prefix(HELD).map(str::to_string).into_iter().collect();
            restart_for_edit(&what, &held, &[path]);
        }
        if DOMAIN_LOADING.load(std::sync::atomic::Ordering::Acquire) { gate_note(1); continue; }
        let latest = DOMAIN_REVISION.load(std::sync::atomic::Ordering::Acquire);
        if deferred_snapshot && !jit::live_edits_open() { gate_note(2); continue; }
        let first_snapshot = std::mem::take(&mut deferred_snapshot);
        if first_snapshot || latest != revision {
            revision = latest;
            // Includes and macro inputs acquired watches before the owner snapshot. Preserve
            // their original stamps across the rewatch so a save during startup is observed.
            let extra_stamps = first_snapshot.then(|| files.iter().filter(|f| !inputs.paths.contains_key(&f.0))
                .map(|f| (f.0.clone(), f.2)).collect::<std::collections::HashMap<_, _>>());
            let mut fresh_inputs = false;
            if let Some(next) = DOMAIN_INPUTS.lock().unwrap_or_else(|e| e.into_inner()).take() {
                inputs = next;
                inputs.add_runner();
                *LOADED_HEADS.lock().unwrap_or_else(|e| e.into_inner()) = inputs.heads.clone();
                fresh_inputs = true;
            }
            files = build_watch_files(up, &mut inputs, &std_dir);
            if let Some(mut extra) = extra_stamps {
                for (p, _, st) in &mut files {
                    if let Some(old) = extra.remove(p) {
                        if !inputs.paths.contains_key(p) && *st != DEFERRED_INVALID_STAMP { *st = old; }
                    }
                }
                files.extend(extra.into_iter().map(|(p, st)| (p, u32::MAX, st)));
            }
            if fresh_inputs || files.iter().any(|f| f.2 == DEFERRED_INVALID_STAMP && crate::vfs::in_store(&f.0)) {
                ledger = initial_ledger(&inputs, &files);
            }
            set_watch_inputs(&inputs, &files);
            late_seen = crate::sip::late_count();
            add_included(&mut files);
            events = LiveWatch::new(files.iter().map(|f| f.0.as_str()));
            repositories = git::Repositories::default();
            repositories.include(files.iter().map(|f| f.0.as_str()));
            settled_git = repositories.snapshot();
            hot.clear();
            stalled.clear();
            again = false;
            undos.clear();
            restart_required = false;
            restart_message.clear();
            landing.clear();
            startup_scan = true;
        }
        // Keep the original stamps and queued OS notifications intact until startup
        // finishes (jit::live_edits_open). In particular, do not acquire Reloading or drain
        // streamed edits: either can compete with the cold compiler before the first frame.
        if !crate::harness::live::enabled() && !jit::live_edits_open() { gate_note(2); continue; }
        // a live test session's rebuilt makepad: the tests restart into it now, between runs
        if let Some(why) = host::take_harness_restart() {
            let group = crate::owner::call(crate::owner::Class::Program, || (*up).begin_patch());
            crate::harness::live::restart(crate::harness::live::Edit {
                paths: std::mem::take(&mut host_edit), group, compile_ms: None, restarted: true, changed: None, patch: None, reverted: Vec::new(),
            }, &why);
        }
        // A patch's verdict settles ahead of the gates below: they hold the watch's own work (the
        // startup scan for the UI thread's first frames, a pending restart), never the verdict
        // the person waits for. A patch sets the startup scan again when the tree holds files
        // the program has not loaded (an app: always), so the first edit after a cold start had its
        // verdict held until the first-frames window closed, 10 s after the present (11-04).
        if !pending.is_empty() {
            for (o, n) in settle_verdicts(up, &mut pending, &mut undos) {
                for f in files.iter_mut() {
                    if f.1 == n { f.1 = o; }
                }
            }
        }
        // Once the tree no longer matches this session, later saves must not patch a
        // mixture of revisions into the old process. A fresh run restores live editing.
        if restart_required {
            gate_note(3);
            let notifications = events.as_mut().and_then(|w| w.changed());
            let lost = events.is_some() && notifications.is_none();
            if lost { events = LiveWatch::new(files.iter().map(|f| f.0.as_str())); }
            let full = lost || (events.is_none() && last_scan.elapsed() >= LIVE_QUIET);
            if full { last_scan = Instant::now(); }
            if virt.is.len() != files.len() { virt = Virtual::of(&files); }
            let ids = ledger.round(crate::vfs::edits_ledger_stamp(), full, notifications, &hot, &virt.is);
            let look = Look::new();
            let changed: Vec<_> = ids.into_iter().filter_map(|k| {
                let f = &files[k];
                let current = look.stamp(&virt, k, &f.0);
                (current != f.2).then_some((k, current))
            }).collect();
            if !changed.is_empty() {
                let names: Vec<String> = changed.iter().take(3).map(|&(k, _)| short(&files[k].0)).collect();
                let message = format!("{}{}: restart pending ({restart_message}); this edit applies with it", names.join(", "), if changed.len() > 3 { ", ..." } else { "" });
                // said where the session's output is read too: the event alone left a save without a
                // line (relax#33)
                eprintln!("relax live: {message}");
                // (a live test session's restart would not apply it either: refused there)
                patch_refused_event(&message, crate::harness::live::enabled(), std::slice::from_ref(&message));
                for (k, current) in changed { files[k].2 = current; }
            }
            continue;
        }
        // the startup's file scan (own_files: an owner request of 10-15 ms on an app) waits until
        // the UI thread's first frames after the present are done: run right at the present, the
        // UI thread's first lazy links queued behind it (36 ms of a first post-present episode).
        // A save ends the wait: the person waits for that edit, not for the first frames (a large app's
        // first edit right after its window showed waited 7.6 s here, 11-04). The scan's round
        // looks at every file, those the taken notifications named among them.
        if startup_scan && pool.is_none() && !first_snapshot && crate::postframe::in_first_frames() {
            let named = events.as_mut().map(|w| w.changed());
            // (events lost: the watch starts over)
            if matches!(named, Some(None)) { events = LiveWatch::new(files.iter().map(|f| f.0.as_str())); }
            if !named.is_some_and(|n| n.is_none_or(|c| !c.is_empty())) && crate::vfs::edits_ledger_stamp() == ledger.0 { continue; }
        }
        gate_note(0);
        let loads = jit::DEFERRED_LOADS.load(std::sync::atomic::Ordering::Relaxed);
        // a new watch set drops the events the old one had not delivered yet (a save made
        // while the post-boot loader loads was never seen): stat every file once instead
        let mut rewatched = std::mem::take(&mut startup_scan);
        let late = crate::sip::late_count();
        if loads != loads_seen || rewatched || late != late_seen {
            loads_seen = loads;
            late_seen = late;
            let t_own = Instant::now();
            let loaded = crate::owner::call(crate::owner::Class::Program, || own_files(&*up));
            if live_trace() { eprintln!("relax live: rewatch (loads {loads}, startup scan {rewatched}): own files in {:.1} ms at t={:.0} ms", t_own.elapsed().as_secs_f64() * 1e3, crate::clock::ms_since_start()); }
            let known: std::collections::HashMap<_, _> = files.iter().enumerate().map(|(i, f)| (f.0.clone(), i)).collect();
            let mut added = Vec::new();
            for (path, file) in loaded {
                if let Some(&i) = known.get(&path) { files[i].1 = file; }
                else { added.push((path, file)); }
            }
            let loaded_more = !added.is_empty();
            if loaded_more {
                if jit::deferred_trace() { eprintln!("relax live: watching {} more file(s) the post-boot loader loaded", added.len()); }
                for (p, i) in added { let st = stamp(&p); files.push((p, i, st)); }
            }
            set_watch_loaded(&files);
            if add_included(&mut files) || loaded_more {
                repositories.include(files.iter().map(|f| f.0.as_str()));
                events = LiveWatch::new(files.iter().map(|f| f.0.as_str()));
                rewatched = true;
            }
        }
        let t_dr = Instant::now();
        drain_streams(up);
        if live_trace() && t_dr.elapsed().as_millis() > 20 { eprintln!("relax live: drain_streams took {:.1} ms at t={:.0} ms", t_dr.elapsed().as_secs_f64() * 1e3, crate::clock::ms_since_start()); }
        if crate::hot_failure::recovering() { continue; }
        // The landing check: a patch whose old code is still running a while after the install
        // has not reached that call (a loop that never returns). The edit restarts the app when
        // it must not run on, else the log names the call.
        let now = Instant::now();
        if landing.iter().any(|l| l.0 <= now) {
            let due: Vec<(u32, String, Vec<String>, bool)> = landing.iter().filter(|l| l.0 <= now).map(|l| (l.1, l.2.clone(), l.3.clone(), l.4)).collect();
            landing.retain(|l| l.0 > now);
            for (gen, what, paths, restarts) in due {
                let t_land = Instant::now();
                let w0 = crate::jit::wall_ns();
                let old = crate::owner::call(crate::owner::Class::Program, || { let held = t_land.elapsed(); (running_old_code(&*up, gen), held) });
                if live_trace() {
                    // a long wait names what the owner served meanwhile
                    let behind = if old.1.as_millis() >= 20 { format!("; behind {}", crate::owner::served_during(w0, w0 + old.1.as_nanos() as u64)) } else { String::new() };
                    eprintln!("relax live: landing check of patch group {gen} at t={:.0} ms: {:.1} ms ({:.1} ms waiting for the owner{behind})", crate::clock::ms_since_start(), t_land.elapsed().as_secs_f64() * 1e3, old.1.as_secs_f64() * 1e3);
                }
                if let (Ok(Some(name)), false) = (&old.0, restarts) {
                    eprintln!("relax live: {what}: `{name}` still runs the code from before the edit: a call made before the patch has not returned; its next call runs the edit (a loop that never returns needs a restart)");
                    continue;
                }
                if let Ok(Some(name)) = old.0 {
                    let lines = vec![format!("`{name}` still runs the code from before the edit: a call made before the patch has not returned (a loop) -- restart the app")];
                    log_edit(up, &what, &paths, &Outcome { failure: None, kept: 0, pending: false, rung: Rung::Restart, files: Vec::new(), lines: lines.clone(), names: Vec::new(), changed: 0, test_changes: None, beyond: Beyond::ALL, bodies: Vec::new(), first_code: Vec::new(), group: gen, ms: [0.0; 4], undo: None, work: [0; 5], deferred: Vec::new() }, None, Instant::now());
                    restart_for_edit(&what, &lines, &paths);
                    for l in &lines { eprintln!("relax live:   {}", l); }
                    patch_refused_event(&what, false, &lines);
                    landing.clear();
                    break;
                }
            }
        }
        let t_ev = Instant::now();
        let notifications = events.as_mut().and_then(|w| w.changed());
        if t_ev.elapsed().as_millis() > 20 && live_trace() { eprintln!("relax live: events drain took {:.1} ms", t_ev.elapsed().as_secs_f64() * 1e3); }
        let lost = events.is_some() && notifications.is_none();
        let t_rewatch = Instant::now();
        if lost { events = LiveWatch::new(files.iter().map(|f| f.0.as_str())); }
        let rewatch_ms = t_rewatch.elapsed().as_secs_f64() * 1e3;
        // a sync moved the dock app's checkout: every file is compared with what runs
        let synced = dock.as_mut().is_some_and(DockGate::synced) | std::mem::take(&mut first_sync);
        let caught_up = CATCH_UP.swap(false, std::sync::atomic::Ordering::AcqRel);
        let retry_due = std::mem::take(&mut again) | RETRY_NOW.swap(false, std::sync::atomic::Ordering::AcqRel);
        // (the saves a recovery held: their notifications were taken meanwhile)
        let after_recovery = std::mem::take(&mut recovered);
        if after_recovery { held_saves.clear(); }
        let all = lost || rewatched || synced || caught_up || retry_due || after_recovery
            || (events.is_none() && last_scan.elapsed() >= LIVE_QUIET);
        if rewatched || synced || virt.is.len() != files.len() { virt = Virtual::of(&files); }
        let t_round = std::time::Instant::now();
        if all { last_scan = Instant::now(); }
        // a sync moved the checkout: every file, the virtual ones too
        let named = notifications.as_ref().map(Vec::len);
        let ledger_was = ledger.0;
        let ids = if synced { (0..files.len()).collect() } else { ledger.round(crate::vfs::edits_ledger_stamp(), all, notifications, &hot, &virt.is) };
        let mut scanned = ids.len();
        if live_trace() {
            let why = [events.is_none(), lost, retry_due, rewatched || synced || caught_up].iter().position(|&w| w).unwrap_or(4);
            cost.round(scanned, why);
        }
        let look = Look::new();
        let mut changed: Vec<usize> = if ids.len() == files.len() {
            look.stamps(&virt, &files).into_iter().enumerate().filter(|(k, now)| *now != files[*k].2).map(|(k, _)| k).collect()
        } else { ids.into_iter().filter(|&k| look.stamp(&virt, k, &files[k].0) != files[k].2).collect() };
        // the files the program read that the save changed and are no compiled input: told with
        // the save's patch, or alone once no patch is in the way (`resources_alone`). Only a
        // round that saw the ledger move can find one: a ship and the program's writes move it.
        if ledger.0 != ledger_was {
            let found = resources.changed(&look);
            if !found.is_empty() { resources_found(found); }
        }
        // what a held landing's take or release names, whatever its stamp says
        let forced = std::mem::take(&mut *LANDING_FORCED.lock().unwrap_or_else(|e| e.into_inner()));
        if !forced.is_empty() {
            let forced: std::collections::HashSet<String> = forced.into_iter().collect();
            changed.extend((0..files.len()).filter(|&k| forced.contains(&crate::vfs::normalize_path(&files[k].0))));
            changed.sort_unstable();
            changed.dedup();
        }
        // a round that looked at something: when it woke, what woke it and what it found (the
        // 5 ms polls while a verdict is pending look at nothing and print nothing)
        if live_trace() && scanned > 0 {
            eprintln!("relax live: watch round at t={:.0} ms: woke after {:.1} ms, round {:.1} ms after the wake; {}named {:?}, ledger {}, looked {scanned}, changed {}",
                crate::clock::ms_since_start(), woke.duration_since(t_wait).as_secs_f64() * 1e3, woke.elapsed().as_secs_f64() * 1e3,
                if lost { format!("events lost (rewatched in {rewatch_ms:.1} ms), ") } else { String::new() }, named, if ledger.0 != ledger_was { "moved" } else { "still" }, changed.len());
        }
        if !traced && all {
            traced = true;
            eprintln!("relax live: one watch round: {} files in {:.2} ms; hot set {} files", files.len(), t_round.elapsed().as_secs_f64() * 1e3, hot.len());
        }
        // a held landing's files wait (`hold_landing`); the person's saves go on
        changed.retain(|&k| !held_back(&files[k].0, false));
        let mut quiet_retry = changed.is_empty() && retry_due;
        if changed.is_empty() && !quiet_retry {
            // no compiled input changed: the resources go alone, unless a refused text of the
            // tree waits (they go with its patch, or once it returned to the running text)
            if stalled.is_empty() { resources_alone(); }
            continue;
        }
        changed.extend(stalled.keys().copied());
        changed.sort_unstable();
        changed.dedup();
        if let Some(gate) = dock.as_mut().filter(|_| !synced) {
            // changed by something other than the sync (a lane's build or checkout in this tree,
            // a hand edit): held, the app keeps running the synced code; the next sync applies
            // whatever the files say then
            // (its revision moved meanwhile: the next round is the sync's, at once)
            if gate.held(changed.iter().map(|&k| files[k].0.as_str())) { again = true; }
            continue;
        }
        let seen = std::time::Instant::now();
        // from here to the round's end the files on disk may not be the program's (SaveSeen)
        let _save_seen = SaveSeen::new();
        let mut wait = match settle_wait.take() {
            Some(w) if std::mem::take(&mut again_wait) => w,
            _ => {
                again_wait = false;
                SettleWait::new(wait_name(&changed, &files).unwrap_or_default())
            }
        };
        if live_trace() { eprintln!("relax live: a change seen at t={:.0} ms ({} file(s))", crate::clock::ms_since_start(), changed.len()); }
        // from the save on, the post-boot loader keeps off the unit (the read below
        // compares with the running text on it)
        for &k in &changed {
            if !hot.contains(&k) {
                hot.push(k);
            }
        }
        // (a landing or a sync moves files together, and a live test session answers a whole save)
        let mut quick = !quiet_retry && !synced && dock.is_none() && stalled.is_empty() && !crate::harness::live::enabled() && single_source(&files, &changed).is_some();
        if quick { std::thread::sleep(BODY_WRITTEN); }
        let mut settled = settle_save(&mut files, &virt, &mut changed, &mut events, &mut inputs, &mut repositories, &settled_git, &mut wait, if quick { BODY_QUIET } else { LIVE_QUIET });
        if quick {
            quick = single_source(&files, &changed).is_some_and(|k| crate::vfs::read(&files[k].0).is_ok_and(|text| {
                crate::owner::call(crate::owner::Class::Program, || (&*up).prog.files.get(files[k].1 as usize).is_some_and(|pf| within_one_body(pf, &text)))
            }));
            if !quick {
                let first = settled;
                settled = settle_save(&mut files, &virt, &mut changed, &mut events, &mut inputs, &mut repositories, &settled_git, &mut wait, LIVE_QUIET);
                settled.moved |= first.moved;
                settled.waited |= first.waited;
                settled.scanned += first.scanned;
            }
        }
        scanned += settled.scanned;
        if settled.moved { quiet_retry = false; }
        settled_git = settled.git;
        // a wait in it may have taken a wakeup meant for the loop's own (a streamed edit, a
        // retry, a domain's inputs): one more round sees what it was for
        if settled.waited { watch_events::kick(); }
        let settled_stamps = settled.stamps;
        // (what settled may be a held landing's: it waits, the rest applies)
        changed.retain(|&k| !held_back(&files[k].0, true));
        // The lockfile as the run's own native build left it is no edit (cargo brought it up to
        // date, or made it in a tree without one: native.rs OWN_LOCKS): taken as it is. While that
        // cargo still runs, a later round looks at it again.
        changed.retain(|&k| match inputs.is_manifest(&files[k].0).then(|| crate::native::own_lock(&files[k].0)).flatten() {
            Some(crate::native::OwnLockState::Building) => false,
            Some(crate::native::OwnLockState::Left(left)) if left == settled_stamps[k] => {
                files[k].2 = left;
                false
            }
            _ => true,
        });
        if changed.is_empty() && !quiet_retry {
            continue;
        }
        if let Some(pool) = &pool {
            // An atomic save can touch a directory stamp without changing
            // the directory probe. Only the original witnessed content counts.
            let mut build_change = None;
            changed.retain(|&k| {
                let path = &files[k].0;
                if dock.as_ref().is_some_and(|gate| gate.revision == std::path::Path::new(path)) {
                    files[k].2 = settled_stamps[k];
                    return false;
                }
                let Some(w) = pool.get(path.as_str()) else { return true };
                match w.role {
                    FileRole::Source | FileRole::Include => return true,
                    // (offered below as any input of the process, the rest of the save patches)
                    FileRole::Script if !w.current() => return true,
                    FileRole::Build if !w.current() => build_change = Some(path.clone()),
                    FileRole::Script | FileRole::Build => {}
                }
                files[k].2 = settled_stamps[k];
                false
            });
            if let Some(path) = build_change {
                advance_pool_source(&(*up).hydrate);
                restart_message = format!("build input changed: {path}");
                offer_restart(&restart_message);
                restart_required = true;
                continue;
            }
            if changed.is_empty() && !quiet_retry { continue; }
        }
        // A moved lockfile or manifest (any landing moves the checkout's) is this app's only when
        // its own resolved graph moved; else there is nothing to rebuild or restart.
        let manifests: Vec<usize> = changed.iter().copied().filter(|&k| inputs.is_manifest(&files[k].0)).collect();
        if !manifests.is_empty() && !inputs.graph_moved(&(*up).prog.session) {
            eprintln!("relax live: {} manifest(s) changed, this app's Cargo graph did not", manifests.len());
            for &k in &manifests { files[k].2 = settled_stamps[k]; }
            changed.retain(|k| !manifests.contains(k));
            if changed.is_empty() {
                // nothing to do is the edit's verdict: the app already runs what it means
                if crate::harness::live::enabled() {
                    let mut o = idle_outcome(None, "Cargo graph unchanged");
                    let back = test_edit(up, manifests.iter().map(|&k| files[k].0.clone()).collect(), &mut o, &mut undos);
                    for (old, new) in back { for f in &mut files { if f.1 == new { f.1 = old; } } }
                } else { patch_verified_event(&format!("{} manifest(s)", manifests.len()), 0, &[], &[]); }
                continue;
            }
        }
        // included files are no sources of their own: their includers take the edit (below)
        let mut included = included_files(&std_dir);
        if let Some(pool) = &pool { included.extend(pool.values().filter(|w| w.role == FileRole::Include).map(|w| w.path.clone())); }
        if synced {
            // A devhub sync of landed work: one whole tree, so no part of it is a half-done
            // checkout. What makepad itself is built from (provided crates, std, the Cargo graph,
            // build scripts) is offered, as a landing is anywhere else: the sync builds the
            // checkout's makepad itself right after it moved the files (devhub's prebuild, on the
            // cores its room was granted), so the restart, or the app's next launch, finds it
            // built. The app never builds it beside that build: every dock app on a box ran its
            // own cargo of the same target after each deploy, leased by nobody (11-13). Sources of
            // crates the program has not loaded are read when it loads them; the program's own
            // sources patch as any save does.
            let (host_side, rest): (Vec<usize>, Vec<usize>) = changed.iter().partition(|&&k| inputs.process_input(&files[k].0));
            if !host_side.is_empty() {
                let short = |p: &str| -> String { let v: Vec<&str> = p.rsplit('/').take(2).collect(); v.into_iter().rev().collect::<Vec<_>>().join("/") };
                let names: Vec<String> = host_side.iter().take(3).map(|&k| short(&files[k].0)).collect();
                let why = format!("{} {tool} input(s) changed ({}{}): {}", host_side.len(), names.join(", "), if host_side.len() > 3 { ", ..." } else { "" },
                    inputs.restart_reason(host_side.iter().map(|&k| files[k].0.as_str())).unwrap_or("its sources changed"), tool = crate::tool_name());
                let paths = inputs.process_paths(&|_| true);
                if let Err(e) = if crate::harness::live::enabled() { host::request(why.clone(), paths) } else { host::offer(why.clone(), paths) } {
                    let message = format!("{why}; cannot rebuild {tool} here ({e}); the app goes on with the {tool} it runs", tool = crate::tool_name());
                    eprintln!("relax live: {message}");
                    live_log(&format!("{{\"event\":\"host_rebuild\",\"ok\":false,\"message\":{}}}", json_str(&message)));
                }
                for &k in &host_side { files[k].2 = settled_stamps[k]; }
            }
            let (unloaded, rest): (Vec<usize>, Vec<usize>) = rest.into_iter().partition(|&k| files[k].1 == u32::MAX && !files[k].0.ends_with(".rs") && !crate::native_macros::owns_path(&files[k].0) && !included.contains(&files[k].0));
            for &k in &unloaded { files[k].2 = settled_stamps[k]; }
            changed = rest;
            if changed.is_empty() {
                continue;
            }
        }
        // Directory identities only trigger collection. Unloaded Rust sources
        // accompany the batch so new module declarations read its exact texts.
        if !synced {
            let (unloaded, rest): (Vec<usize>, Vec<usize>) = changed.iter().partition(|&&k| files[k].1 == u32::MAX && !files[k].0.ends_with(".rs") && !inputs.process_input(&files[k].0) && !inputs.is_manifest(&files[k].0) && !crate::native_macros::owns_path(&files[k].0) && !included.contains(&files[k].0));
            for &k in &unloaded { files[k].2 = settled_stamps[k]; }
            changed = rest;
            if changed.is_empty() {
                let unloaded: Vec<_> = unloaded.into_iter().filter(|&k| answers_unloaded(&files[k].0)).collect();
                if !unloaded.is_empty() {
                    let names: Vec<String> = unloaded.iter().take(3).map(|&k| short(&files[k].0)).collect();
                    let what = format!("{}{}: not loaded by the app (nothing to patch)", names.join(", "), if unloaded.len() > 3 { ", ..." } else { "" });
                    // a live test session's verdict is its tests' run: they run again as they are
                    if crate::harness::live::enabled() {
                        let mut o = idle_outcome(None, &what);
                        let back = test_edit(up, unloaded.iter().map(|&k| files[k].0.clone()).collect(), &mut o, &mut undos);
                        for (old, new) in back { for f in &mut files { if f.1 == new { f.1 = old; } } }
                    } else { patch_verified_event(&what, 0, &[], &[]); }
                }
                continue;
            }
        }
        let reason = if synced { None } else { inputs.restart_reason(changed.iter().map(|&k| files[k].0.as_str())) };
        if let Some(reason) = reason {
            // nothing of makepad's own moved (a bulk change of the program's sources): no rebuild
            if !changed.iter().any(|&k| inputs.process_input(&files[k].0)) {
                let why = format!("{} files changed: {reason}", changed.len());
                patch_refused_event(&why, false, std::slice::from_ref(&why));
                if crate::harness::live::enabled() {
                    let group = crate::owner::call(crate::owner::Class::Program, || (*up).begin_patch());
                    crate::harness::live::restart(crate::harness::live::Edit {
                        paths: changed.iter().map(|&k| files[k].0.clone()).collect(), group, compile_ms: None, restarted: true, changed: None, patch: None, reverted: Vec::new(),
                    }, &why);
                } else { offer_restart(&why); }
                for &k in &changed { files[k].2 = settled_stamps[k]; stalled.remove(&k); }
                continue;
            }
            // a change the running process cannot take: offered, and the person's restart builds
            // makepad in the background and restarts into it; the app keeps running (and
            // patching) meanwhile. A live test session builds now: its verdict is the restarted run,
            // which takes the whole batch. Offered, only makepad's inputs wait for the restart: the
            // program's own sources of the batch patch now, as a dock app's synced batch's do. (They
            // went with the offer, marked seen and never patched: a landing moves makepad's inputs
            // and an app's sources at once, so a later edit of their users read them half-new, and
            // an app refused E0425 on a const a swallowed file added, 11-07.)
            let harness = crate::harness::live::enabled();
            let (host_side, rest): (Vec<usize>, Vec<usize>) = if harness { (changed.clone(), Vec::new()) } else {
                changed.iter().partition(|&&k| inputs.process_input(&files[k].0))
            };
            let what = if host_side.iter().any(|&k| crate::vfs::is_dir(&files[k].0)) { "source inputs" } else { "files" };
            let names: Vec<String> = host_side.iter().take(3).map(|&k| short(&files[k].0)).collect();
            let why = format!("{} {what} changed ({}{}): {reason}", host_side.len(), names.join(", "), if host_side.len() > 3 { ", ..." } else { "" });
            let paths = inputs.process_paths(&|_| true);
            let offered = match if harness { host::request(why.clone(), paths) } else { host::offer(why.clone(), paths) } {
                Ok(()) => {
                    // answered at once (a restart follows the build); the build's end answers
                    // again: refused with its errors, no change, or the restart into it
                    patch_refused_event(&why, false, std::slice::from_ref(&why));
                    host_edit = host_side.iter().map(|&k| files[k].0.clone()).collect();
                    for &k in &host_side { files[k].2 = settled_stamps[k]; }
                    true
                }
                Err(e) => { eprintln!("relax live: cannot rebuild and restart {tool} here: {e}", tool = crate::tool_name()); false }
            };
            if offered {
                if rest.is_empty() { continue; }
                changed = rest;
            } else {
                let package = std::env::var("RELAX_PACKAGE").unwrap_or_else(|_| "<pkg>".into());
                let what = if changed.iter().any(|&k| crate::vfs::is_dir(&files[k].0)) { "source inputs" } else { "files" };
                // provided crates and std are built into this binary: cargo rebuilds it on the way
                let restart = if inputs.host_restart_required(changed.iter().map(|&k| files[k].0.as_str())) {
                    host::note_cannot_build();
                    format!("needs a JIT rebuild: restart it through cargo (which rebuilds {tool}): {}", crate::srchash::rebuild_command(&crate::srchash::args_lossy()), tool = crate::tool_name())
                } else {
                    format!("restart `{tool} run {package}`", tool = crate::tool_name())
                };
                let message = format!("{} {what} changed: {reason}; {restart} (or `{tool} inspect <app> session relaunch`) to pick them up; keeping the running code", changed.len(), tool = crate::tool_name());
                note_restart_pending(&message);
                eprintln!("relax live: {message}");
                live_log(&format!("{{\"restart_required\":true,\"message\":{}}}", json_str(&message)));
                // The edit's one verdict, at once. A live test session cannot restart into it (the
                // restarted tests would run this binary again): there it is refused.
                patch_refused_event(&message, crate::harness::live::enabled(), std::slice::from_ref(&message));
                for &k in &changed { files[k].2 = settled_stamps[k]; }
                restart_message = message;
                restart_required = true;
                continue;
            }
        }
        let _reloading = jit::Reloading::begin();
        if let Some(pool) = &pool {
            // A previous miss may have attached a completely different crate.
            // Recover this file's running revision before pairing the new text.
            // A file no crate compiles stays an unloaded source of the batch.
            // So must the files that read a saved include, as their text names it.
            let role = |k: usize| pool.get(files[k].0.as_str()).map(|w| w.role);
            let saved: Vec<_> = changed.iter().filter(|&&k| role(k) == Some(FileRole::Include))
                .filter_map(|&k| files[k].0.rsplit('/').next()).collect();
            let missing: Vec<_> = (0..files.len()).filter(|&k| {
                files[k].1 == u32::MAX && role(k) == Some(FileRole::Source) && (changed.binary_search(&k).is_ok()
                    || !saved.is_empty() && crate::vfs::read(&files[k].0).is_ok_and(|text| names_include(&text)
                        && saved.iter().any(|name| text.windows(name.len()).any(|w| w == name.as_bytes()))))
            }).collect();
            if !missing.is_empty() {
                let ready = missing.into_iter().try_for_each(|k| {
                    let f = &mut files[k];
                    // SAFETY: the watcher pins the live unit through the owner commit.
                    if let Some(id) = jit::Unit::materialize_pool_file(up, &f.0)? { f.1 = id; }
                    Ok::<_, String>(())
                });
                if let Err(why) = ready {
                    offer_restart(&why);
                    restart_required = true;
                    restart_message = why;
                    continue;
                }
                set_watch_loaded(&files);
            }
        }
        let macro_changes: Vec<_> = changed.iter().map(|&k| (files[k].0.as_str(), None)).collect();
        if let Err(error) = crate::native_macros::reload(&macro_changes, (&(*up).prog.session).runtime.profile) {
            eprintln!("relax live: {error}");
            live_log(&error);
            if !synced && !crate::harness::live::enabled() {
                patch_refused_event(&error, true, std::slice::from_ref(&error));
                for &k in &changed { files[k].2 = settled_stamps[k]; }
            }
            continue;
        }
        // (a store's file whose edit was taken back stamps UNIX_EPOCH: it has no save time, and
        // watch_ms printed the epoch's age)
        let saved = changed.iter().filter_map(|&k| stamp(&files[k].0).map(|s| s.0)).filter(|t| *t != std::time::UNIX_EPOCH).max();
        let read_started = Instant::now();
        let watch_ms = saved.and_then(|s| s.elapsed().ok()).map_or_else(|| ms(seen), |d| d.as_secs_f64() * 1000.);
        let mut edits = Vec::new();
        let mut which = Vec::new();
        let mut read_failed = false;
        // the files gone from disk (a module's file removed, or a store's edit taken back)
        let mut removed = Vec::new();
        // the included files saved
        let mut moved = Vec::new();
        for &k in &changed {
            let f = &mut files[k];
            let current = settled_stamps[k];
            // a taken file reads its proven tip's text now, never a stalled read of before
            if untake(&f.0) { stalled.remove(&k); }
            if crate::native_macros::owns_path(&f.0) { f.2 = current; continue; }
            if f.1 == u32::MAX && included.contains(&f.0) {
                f.2 = current;
                stalled.remove(&k);
                moved.push(k);
                // a Rust file include! read goes with the batch too, as a source of its own
                // (apply_update): the includer's parse registers its text, and the load's snapshot
                // of it is the old one ("source snapshot changed during load", a restart)
                if !f.0.ends_with(".rs") { continue; }
            }
            let src = match stalled.get(&k).filter(|_| current == f.2).map(|(src, _)| Ok(src.clone())).unwrap_or_else(|| crate::vfs::read(&f.0)) {
                Ok(s) => s,
                Err(e) => {
                    // A removed module can be unbound by its parent's edit: a file gone from disk,
                    // or a mounted store's file whose edit was taken back and that the store
                    // lacks (its stamp is the store's, its read finds nothing). A file that still
                    // exists but cannot be read must never turn a multi-file batch into a partial
                    // transaction: the batch waits for that file's next change (its stamp kept).
                    if current.is_none() || e.kind() == std::io::ErrorKind::NotFound {
                        f.2 = current;
                        removed.push(k);
                    } else {
                        read_failed = true;
                    }
                    continue;
                }
            };
            f.2 = current;
            // unchanged text (touched, or saved back to the running version)
            let same = f.1 != u32::MAX && {
                crate::owner::call(crate::owner::Class::Program, || {
                    let u = &*up;
                    let pf = &u.prog.files[f.1 as usize];
                    pf.src[..pf.src_len as usize] == src[..]
                })
            };
            if !same {
                let first = stalled.get(&k).filter(|(before, _)| *before == src).map(|(_, lines)| lines.clone()).unwrap_or_default();
                stalled.insert(k, (src.clone(), first));
                edits.push(Edit { file: f.1, path: f.0.clone(), src });
                which.push(k);
            } else {
                stalled.remove(&k);
            }
        }
        if read_failed {
            continue;
        }
        // A running module's file removed while the file that declares it is not in this batch:
        // the program still declares the module and has no file for it (rustc E0583). Nothing of
        // the batch is installed and the app keeps the module's previous code; the batch's edits
        // wait for the next change (the file's return, or the declaring file's edit).
        let undeclared = if removed.is_empty() { Vec::new() } else {
            let edited: std::collections::HashSet<&str> = edits.iter().map(|e| e.path.as_str()).chain(moved.iter().map(|&k| files[k].0.as_str())).collect();
            let gone: Vec<&str> = removed.iter().map(|&k| files[k].0.as_str()).collect();
            crate::owner::call(crate::owner::Class::Program, || undeclared_removals(&(*up).prog, &gone, &edited))
        };
        if !undeclared.is_empty() {
            for (&k, e) in which.iter().zip(&edits) {
                stalled.insert(k, (e.src.clone(), undeclared.clone()));
            }
            for &k in &moved { stalled.insert(k, (Vec::new(), undeclared.clone())); }
            let what: Vec<String> = removed.iter().chain(&which).map(|&k| files[k].0.rsplit('/').next().unwrap_or("").to_string()).collect();
            let paths: Vec<String> = removed.iter().chain(&which).map(|&k| files[k].0.clone()).collect();
            let what = what.join(", ");
            let o = Outcome { failure: None, kept: 0, pending: false, rung: Rung::Refuse, files: Vec::new(), lines: undeclared.clone(), names: Vec::new(), changed: 0, test_changes: None, beyond: Beyond::ALL, bodies: Vec::new(), first_code: Vec::new(), group: 0, ms: [0.0; 4], undo: None, work: [0; 5], deferred: Vec::new() };
            log_edit(up, &what, &paths, &o, saved, seen);
            eprintln!("relax live: {}: NOT applied (errors below); the app runs the previous code", what);
            for l in &undeclared { eprintln!("relax live:   {}", l); }
            patch_refused_event(&what, true, &undeclared);
            continue;
        }
        if !moved.is_empty() {
            // each own file whose code includes a saved file: its running text again, whose items
            // that include it `classify` finds changed
            let paths: Vec<String> = moved.iter().map(|&k| files[k].0.clone()).collect();
            let skip: Vec<String> = edits.iter().map(|e| e.path.clone()).collect();
            for e in crate::owner::call(crate::owner::Class::Program, || include_edits(&(*up).prog, &paths, &skip)) {
                if let Some(k) = files.iter().position(|f| f.0 == e.path) {
                    edits.push(e);
                    which.push(k);
                }
            }
            // one no code's text names: never "patched" while the program keeps what it read
            let unmatched = crate::owner::call(crate::owner::Class::Program, || include_unmatched(&(*up).prog, &paths));
            if !unmatched.is_empty() {
                let names: Vec<&str> = unmatched.iter().map(|p| p.rsplit('/').next().unwrap_or("")).collect();
                offer_restart(&format!("{}: changed, and the code that includes it makes its path from other tokens (no item's text or expansion names it): which code read it is not known", names.join(", ")));
                if edits.is_empty() {
                    continue;
                }
            }
        }
        if edits.is_empty() {
            // saved back to the running text (e.g. the fix after a refused edit): the program
            // already runs it -- an edit applied in place for the scoreboard
            let mut o = Outcome { failure: None, kept: 0, pending: false, rung: Rung::Patch, files: Vec::new(), lines: Vec::new(), names: Vec::new(), changed: 0, test_changes: None, beyond: Beyond::ALL, bodies: Vec::new(), first_code: Vec::new(), group: 0, ms: [0.0; 4], undo: None, work: [0; 5], deferred: Vec::new() };
            let what: Vec<String> = changed.iter().map(|&k| files[k].0.rsplit('/').next().unwrap_or("").to_string()).collect();
            let paths: Vec<String> = changed.iter().map(|&k| files[k].0.clone()).collect();
            log_edit(up, &what.join(", "), &paths, &o, saved, seen);
            if crate::harness::live::enabled() {
                drop(_reloading);
                let back = test_edit(up, changed.iter().map(|&k| files[k].0.clone()).collect(), &mut o, &mut undos);
                for (old, new) in back { for f in &mut files { if f.1 == new { f.1 = old; } } }
                continue;
            }
            eprintln!("relax live: {}: patched (0 item(s) changed, 0 fn(s) installed) in 0.0 ms", what.join(", "));
            patch_verified_event(&what.join(", "), 0, &[], &[]);
            continue;
        }
        let names: Vec<String> = edits.iter().map(|e| e.path.rsplit('/').next().unwrap_or("").to_string()).collect();
        let paths: Vec<String> = edits.iter().map(|e| e.path.clone()).collect();
        let originals: Vec<_> = edits.iter().map(|e| e.src.clone()).collect();
        // A writer may have resumed while we read. Keep these texts pending and
        // collect its next batch before compiling or requesting a recovery.
        let look = Look::new();
        let now: Vec<_> = look.stamps(&virt, &files);
        let next_git = repositories.snapshot();
        if let Some(what) = moved_file(&files, &now, &settled_stamps).or_else(|| next_git.moved_from(&settled_git).map(|p| format!("{} moved", p.display()))) {
            wait.moved(&what, || wait_name(&changed, &files));
            settle_wait = Some(wait);
            again = true;
            again_wait = true;
            continue;
        }
        trace_input(watch_ms, (read_started - seen).as_secs_f64() * 1000., ms(read_started), scanned);
        let mut o = apply_update(up, edits);
        // One body's edit that does not apply may need a file still on its way: its verdict is
        // the settled tree's.
        if quick && o.rung != Rung::Patch && o.failure.is_none() {
            let mut more = Vec::new();
            let rest = settle_save(&mut files, &virt, &mut more, &mut events, &mut inputs, &mut repositories, &settled_git, &mut wait, LIVE_QUIET);
            if rest.waited { watch_events::kick(); }
            if rest.moved || rest.stamps != settled_stamps || rest.git != settled_git {
                settle_wait = Some(wait);
                again = true;
                again_wait = true;
                continue;
            }
        }
        drop(wait);
        #[cfg(test)]
        if let Some(sent) = watch_events::SAVED.get() {
            let _ = sent.send((o.rung, o.lines.clone()));
        }
        let only_previous_errors = !o.lines.is_empty() && o.lines.iter().all(|l| crate::check::is_typeck_summary(l));
        let mut failure = o.failure.or_else(|| (o.rung == Rung::Refuse && internal_failure(&o.lines)).then_some(makepad_remote::hot::Outcome::Refused));
        let what = names.join(", ");
        if o.rung == Rung::Refuse || o.failure.is_some() {
            // Only an unchanged-tree retry can reuse earlier diagnostics. A
            // new batch must not inherit an ICE from an older tree and mistake
            // its own source error for a reason to restart.
            if quiet_retry {
                for (&k, src) in which.iter().zip(&originals) {
                    if let Some((_, first)) = stalled.get(&k).filter(|(before, _)| before == src) {
                        o.lines = refusal_lines(first.clone(), std::mem::take(&mut o.lines));
                    }
                }
            }
            for (&k, src) in which.iter().zip(originals) {
                stalled.insert(k, (src, o.lines.clone()));
            }
            for &k in &moved { stalled.insert(k, (Vec::new(), o.lines.clone())); }
            if quiet_retry && only_previous_errors && internal_failure(&o.lines) {
                failure = Some(makepad_remote::hot::Outcome::Refused);
            }
            log_edit(up, &what, &paths, &o, saved, seen);
            eprintln!("relax live: {}: NOT applied (errors below); the app runs the previous code", what);
            for l in &o.lines { eprintln!("relax live:   {}", l); }
            patch_refused_event(&what, true, &o.lines);
            // An unchanged tree compiles the same verdict again: a failure of makepad itself
            // recovers now, the edit's own errors wait for the tree's next change. A tree that
            // moved while this compiled has that move's events queued: their round retries it.
            let look = Look::new();
            let unchanged = look.stamps(&virt, &files) == settled_stamps && repositories.snapshot() == settled_git;
            if unchanged {
                if let Some(failure) = failure {
                    drop(_reloading);
                    if crate::harness::live::enabled() {
                        if crate::hot_failure::failed(failure, &o.lines, None) {
                            let group = crate::owner::call(crate::owner::Class::Program, || (*up).begin_patch());
                            crate::harness::live::restart(crate::harness::live::Edit {
                                paths: which.iter().map(|&k| files[k].0.clone()).collect(), group,
                                compile_ms: Some(o.ms[2]), restarted: true, changed: None, patch: None, reverted: Vec::new(),
                            }, &o.lines.join("; "));
                        }
                    } else { recover_hot_failure(failure, &o.lines, None); }
                }
            }
            continue;
        }
        let restarts = if o.rung == Rung::Patch {
            let (loaded, restarts) = crate::owner::call(crate::owner::Class::Program, || {
                ((*up).prog.current_source_files(|p| own_source(p, &std_dir)), needs_landing_check(o.group))
            });
            for &k in &which {
                if loaded.contains_key(&files[k].0) {
                    stalled.remove(&k);
                }
            }
            // every path: a patch also gives files it did not edit new versions (a rebuilt fn's
            // closures and async blocks are new: apply_locked)
            for f in files.iter_mut() {
                if let Some(&file) = loaded.get(&f.0) {
                    f.1 = file;
                }
            }
            set_watch_loaded(&files);
            // Module additions can load files without a post-boot loader turn: a loaded file
            // the watcher does not know yet is taken in by a rescan before the next save reaches
            // it (the known ones took their indices above). Asked when any watched file was not
            // loaded, it rescanned after every app patch (an owner request) and held the watch
            // round for the first frames again.
            let known: std::collections::HashSet<&str> = files.iter().map(|f| f.0.as_str()).collect();
            if loaded.keys().any(|p| !known.contains(p.as_str()) && crate::vfs::is_file(p)) {
                startup_scan = true;
            }
            restarts
        } else { false };
        // the save a restart applies: the restart rung's, or a patch's that held items back for the
        // restart it offers (hold_back); the restarted run logs save -> back on screen from it
        if o.rung == Rung::Restart || (o.rung == Rung::Patch && o.lines.iter().any(|l| l.starts_with(HELD))) {
            RESTART_SAVED_MS.store(saved.map_or(0.0, unix_ms) as u64, std::sync::atomic::Ordering::Relaxed);
        }
        log_edit(up, &what, &paths, &o, saved, seen);
        if crate::harness::live::enabled() {
            drop(_reloading);
            // the verdict names what was saved: an included file (a fixture's data an item reads
            // with include_str!) as well as the code that includes it, whose items the patch
            // changed; naming the includer alone, the round read as one that took none of the
            // saved files (organ8.blocks.splash, W14539, 11-19)
            let mut tested: Vec<String> = which.iter().map(|&k| files[k].0.clone()).collect();
            for &k in &moved {
                if !tested.contains(&files[k].0) { tested.push(files[k].0.clone()); }
            }
            let back = test_edit(up, tested, &mut o, &mut undos);
            for (old, new) in back { for f in &mut files { if f.1 == new { f.1 = old; } } }
            continue;
        }
        // a save that kept items at their running code (hold_back, a stored closure) is patched in
        // part, said first: those wait for a restart
        let held = held_items(&o);
        match o.rung {
            Rung::Patch if !held.is_empty() => eprintln!(
                "relax live: {}: patched in part ({} item(s) changed, {} fn(s) installed) in {:.1} ms: what is held below runs its old code until a restart",
                what,
                o.changed,
                o.names.len(),
                o.ms.iter().sum::<f64>()
            ),
            Rung::Patch => eprintln!(
                "relax live: {}: patched ({} item(s) changed, {} fn(s) installed) in {:.1} ms",
                what,
                o.changed,
                o.names.len(),
                o.ms.iter().sum::<f64>()
            ),
            Rung::Refuse => eprintln!("relax live: {}: NOT applied (errors below); the app runs the previous code", what),
            // an edit the patcher cannot absorb: makepad restarts for real (the app is asked at its
            // next safe point and keeps its state); it runs the previous code until then
            Rung::Restart => {}
        }
        // what of it waits for the restart (a restart's reasons, a patch's held items: hold_back),
        // and the earlier waits a patch that holds nothing back of their files ends
        edit_waits(&what, &paths, &o);
        for l in &o.lines {
            eprintln!("relax live:   {}", l);
        }
        if o.rung != Rung::Patch {
            patch_refused_event(&what, o.rung == Rung::Refuse, &o.lines);
        }
        crate::tui::flush();
        if o.rung == Rung::Patch {
            patch_landed(which.iter().map(|&k| files[k].0.clone()), changed_items(up, &o));
            if o.group != 0 { landing.push((Instant::now() + LANDING, o.group, what.clone(), paths.clone(), restarts)); }
        }
        // what is left unverified reports when the borrow checker answers; else the verdict is now
        let patched = o.rung == Rung::Patch;
        let group = o.group;
        let mut awaits_check = false;
        if let Some(u) = o.undo {
            // SPEC-V: the slots this group installed without a clean verdict (all of them, unless
            // --check-first refused what failed before the install)
            let group = u.group;
            let ids: Vec<u32> = crate::owner::call(crate::owner::Class::Program, || unverified_patch(up, group));
            if !ids.is_empty() {
                UNVERIFIED_PATCHES.fetch_add(1, Ordering::AcqRel);
                pending.push(PendingPatch { group, what: what.clone(), ids, event_seq: crate::inspect::events::last_seq(), installed: Instant::now(), asked: Vec::new(), held: held.clone() });
                awaits_check = true;
            }
            undos.push(u);
            // rollback by patch group arrives with the runtime panic boundaries (M7)
            if undos.len() > 64 {
                undos.remove(0);
            }
        }
        if patched && !awaits_check {
            patch_verified_event(&what, group, &[], &held);
        }
        // a round that installed nothing and left no refused text: what it found the program read
        // goes alone (a restart re-reads everything)
        if !patched && stalled.is_empty() && !restart_required { resources_alone(); }
    }
}

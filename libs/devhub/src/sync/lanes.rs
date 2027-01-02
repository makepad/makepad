//! The master keeps every open lane branch merged with the tip it lands on: when work (makepad) or
//! main (commercial) moves, each `rc-*` branch checked out in a worktree under the lanes root
//! (`lanes_root` in autosync.conf, default `~/wt.noindex`) that is not yet in the tip gets the tip
//! merged into it, in the lane's own worktree. Both repos' halves of a lane are handled the same
//! way, each against its own tip (makepad against work, commercial against main, each other nested
//! repository the checkout follows against the branch its checkout is on: a lane's `--with` half),
//! and as ONE UNIT: a lane's makepad half and the halves nested in it merge in one step or not at
//! all (a makepad half newer than its commercial code may not build). If any half is held,
//! conflicts or fails, none merges and the others say why (`waiting`).
//! - No merge while a job or live job of the lane runs at its worktree, or while a timed lease of
//!   the lane is queued, live, or ended in the last 5 minutes (a timed or bench series pins a
//!   binary built from the tree). A series with longer gaps uses `devhub hold`.
//!
//! - Only a clean lane is touched (no uncommitted tracked changes, no merge/rebase/cherry-pick
//!   in progress, in either half): a lane's edits are never disturbed; a dirty one is retried every
//!   round.
//! - `lanes merge` asks for one lane now, even while busy or dirty: git keeps uncommitted files
//!   and refuses a move that would overwrite them. Holds and operations in progress still stop it.
//! - The merge is computed with plumbing first (`merge-tree --write-tree`, nothing checked out):
//!   a conflict touches nothing in the worktree, it is recorded (branch, files, both tips) and
//!   published as a warning event at once; it is not retried until the branch or the tip moves.
//! - A clean merge becomes the commit "Merge work (<sha>) into <branch>" (`commit-tree`, both
//!   parents), which the worktree then fast-forwards to (`merge --ff-only`): it either moves
//!   whole or not at all, so a worktree is never left half merged; when the second half of a pair
//!   refuses, the first takes back only the bot's own merge, with its ref locked and checked.
//! - Held branches (`devhub hold <branch>`) are skipped.
//! - Never a push, a force, a rebase, or a reset but of its own merge. A merge gives the branch a new sha, which
//!   lands only by the lane's next hand-in: the train merges the commits a hand-in pinned ([`crate::land::Entry::ms`]).
//!
//! State (the master's one state document, `state.json`): its `merges` section (per lane half:
//! the last result) and `held` (branch, why). `devhub lanes` lists it; every change of
//! a lane's result is an event (`kind: lanes`) on the master's stream.

use crate::proto::{self, hub_record, Sev};
use makepad_git::{ObjectId, Reach, Repository};
use makepad_remote::json_str;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub use crate::local::Publish;

/// What the bot last did with (or found in) one lane half.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// the branch already holds the tip
    UpToDate,
    /// the branch is in the tip (landed): nothing to merge
    Landed,
    /// the bot merged the tip in: the merge commit
    Merged(String),
    /// the tip does not merge cleanly: the conflicting files (nothing was touched)
    Conflict(Vec<String>),
    /// the worktree has uncommitted tracked changes or an operation in progress
    Dirty(String),
    /// `devhub hold`: why
    Held(String),
    /// git failed (a lock, the branch moved under it): retried next round
    Failed(String),
    /// not merged this round for its lane's sake: the other half is held, conflicts or failed,
    /// or a job or live job of the lane runs; retried every round
    Waiting(String),
    /// no commits, leases or jobs in [`DORMANT_MS`]: no merge attempts (said once); its commits not
    /// in the tip
    Dormant(u32),
}

/// A lane with no commits, leases or jobs for this long is dormant: the bot leaves it alone.
pub const DORMANT_MS: u64 = 24 * 3_600_000;

impl Outcome {
    pub fn word(&self) -> &'static str {
        match self {
            Outcome::UpToDate => "up-to-date",
            Outcome::Landed => "landed",
            Outcome::Merged(_) => "merged",
            Outcome::Conflict(_) => "conflict",
            Outcome::Dirty(_) => "dirty",
            Outcome::Held(_) => "held",
            Outcome::Failed(_) => "failed",
            Outcome::Waiting(_) => "waiting",
            Outcome::Dormant(_) => "dormant",
        }
    }
}

/// One lane half: a branch of one repo in one worktree.
#[derive(Clone, Debug, PartialEq)]
pub struct Lane {
    /// makepad | commercial | another nested repository's name
    pub repo: String,
    /// the branch it merges and lands onto (work, main, a nested repository's own)
    pub onto: String,
    pub branch: String,
    pub worktree: PathBuf,
    /// the branch's commit when last looked at (after a merge: the merge)
    pub tip: String,
    /// the tip it was compared with (work or main)
    pub base: String,
    pub outcome: Outcome,
    pub at_ms: u64,
    /// the lane's last commit (its own, not the bot's merges), lease or job: what dormancy counts from
    pub active_ms: u64,
}

impl Lane {
    pub fn to_json(&self) -> String {
        let (merge, files, why) = match &self.outcome {
            Outcome::Merged(c) => (json_str(c), String::new(), String::new()),
            Outcome::Conflict(f) => ("null".into(), f.iter().map(|f| json_str(f)).collect::<Vec<_>>().join(","), String::new()),
            Outcome::Dirty(w) | Outcome::Held(w) | Outcome::Failed(w) | Outcome::Waiting(w) => ("null".into(), String::new(), w.clone()),
            _ => ("null".into(), String::new(), String::new()),
        };
        format!(
            "{{\"branch\":{},\"repo\":{},\"onto\":{},\"worktree\":{},\"tip\":{},\"base\":{},\"result\":\"{}\",\"merge\":{merge},\"files\":[{files}],\"why\":{},\"at_ms\":{},\"active_ms\":{},\"ahead\":{}}}",
            json_str(&self.branch),
            json_str(&self.repo),
            json_str(&self.onto),
            json_str(&self.worktree.display().to_string()),
            json_str(&self.tip),
            json_str(&self.base),
            self.outcome.word(),
            json_str(&why),
            self.at_ms,
            self.active_ms,
            if let Outcome::Dormant(n) = self.outcome { n } else { 0 }
        )
    }

    pub fn parse(line: &str) -> Option<Lane> {
        let v = makepad_strict_json::parse(line.as_bytes()).ok()?;
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let why = s("why");
        let outcome = match s("result").as_str() {
            "up-to-date" => Outcome::UpToDate,
            "landed" => Outcome::Landed,
            "merged" => Outcome::Merged(s("merge")),
            "conflict" => Outcome::Conflict(v.get("files").and_then(|f| f.as_arr()).map(|f| f.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()),
            "dirty" => Outcome::Dirty(why),
            "held" => Outcome::Held(why),
            "failed" => Outcome::Failed(why),
            "waiting" => Outcome::Waiting(why),
            "dormant" => Outcome::Dormant(v.get("ahead").and_then(|x| x.as_u64()).unwrap_or(0) as u32),
            _ => return None,
        };
        let onto = match s("onto") { o if !o.is_empty() => o, _ if s("repo") == "makepad" => "work".into(), _ => "main".into() };
        Some(Lane { repo: s("repo"), onto, branch: s("branch"), worktree: PathBuf::from(s("worktree")), tip: s("tip"), base: s("base"), outcome, at_ms: v.get("at_ms").and_then(|x| x.as_u64()).unwrap_or(0), active_ms: v.get("active_ms").and_then(|x| x.as_u64()).unwrap_or(0) })
    }

    /// The one-line event text for this result.
    fn event(&self) -> (Sev, String) {
        let tip_name = &self.onto;
        let b = &self.base[..self.base.len().min(10)];
        match &self.outcome {
            Outcome::Merged(c) => (Sev::Info, format!("lanes: merged {tip_name} ({b}) into {} ({}): now {}", self.branch, self.repo, &c[..c.len().min(10)])),
            Outcome::Conflict(f) => (
                Sev::Warn,
                format!("lanes: {} ({}) conflicts with {tip_name} {b} at {}: {} (nothing was merged; merge {tip_name} into it by hand)", self.branch, self.repo, &self.tip[..self.tip.len().min(10)], f.join(", ")),
            ),
            Outcome::Dirty(w) => (Sev::Info, format!("lanes: {} ({}) not merged with {tip_name} {b}: {w}; retried when clean", self.branch, self.repo)),
            Outcome::Held(w) => (Sev::Info, format!("lanes: {} held ({w}): not merged", self.branch)),
            Outcome::Failed(w) => (Sev::Warn, format!("lanes: {} ({}) merge of {tip_name} {b} failed: {w}; retried next round", self.branch, self.repo)),
            Outcome::Waiting(w) => (Sev::Info, format!("lanes: {} ({}) not merged with {tip_name} {b}: {w}; retried next round", self.branch, self.repo)),
            Outcome::Landed if self.tip == self.base => (Sev::Info, format!("lanes: {} ({}) is in {tip_name}, at its tip {b}", self.branch, self.repo)),
            Outcome::Landed => (Sev::Info, format!("lanes: {} ({}) is in {tip_name}", self.branch, self.repo)),
            Outcome::UpToDate => (Sev::Info, format!("lanes: {} ({}) holds {tip_name} {b}", self.branch, self.repo)),
            Outcome::Dormant(n) => (Sev::Info, format!("lanes: {} ({}) dormant: no commits, leases or jobs in {} h; {n} commit(s) not in {tip_name}: no merges until it is used again (`devhub lane dormant`)", self.branch, self.repo, DORMANT_MS / 3_600_000)),
        }
    }
}

/// The repositories whose lane halves the bot keeps merged: makepad (onto work), the paired nested
/// one (onto main) and each other nested one the checkout follows (onto the branch its checkout is
/// on, [`crate::nested::branches`]): (name, its checkout, its tip's branch).
fn repos(w: &Where) -> Vec<(String, PathBuf, String)> {
    std::iter::once(("makepad".to_string(), w.repo.clone(), "work".to_string()))
        .chain(crate::nested::branches(&w.repo).into_iter().map(|(n, b)| { let d = w.repo.join(crate::nested::dir(&n)); (n, d, b) }))
        .filter(|(n, d, _)| n == "makepad" || n == crate::state::PAIRED || crate::nested::public(n) || has_lanes(d, &w.root))
        .collect()
}

/// Whether the repository at `dir` has a lane half: a worktree of it on an rc- branch under the
/// lanes' `root`. The bot follows a private nested repository other than the paired one only then;
/// one no lane changes keeps its own hooks, maintenance and history as they were (Source Library,
/// 11-22). A public one it always follows: its private check's hooks hold a commit made in its
/// checkout too, with no lane (apps' first root and its cut-over, 11-22; crate::nested::PUBLIC).
/// Per round: one directory read and two small files per worktree of it.
fn has_lanes(dir: &Path, root: &Path) -> bool {
    let Some(p) = crate::gitread::paths(dir) else { return false };
    std::fs::read_dir(p.common_dir.join("worktrees")).into_iter().flatten().flatten().any(|e| {
        let at = e.path();
        std::fs::read_to_string(at.join("HEAD")).is_ok_and(|h| h.trim().starts_with("ref: refs/heads/rc-"))
            && std::fs::read_to_string(at.join("gitdir")).is_ok_and(|g| Path::new(g.trim()).starts_with(root))
    })
}

/// Where the lanes are: the repo (its `apps/commercial` is the commercial repo) and the root
/// lane worktrees live under.
#[derive(Clone, Debug)]
pub struct Where {
    pub repo: PathBuf,
    pub root: PathBuf,
}

/// git in `dir`: (success, stdout, stderr). Hooks off, never a prompt, the hub's env never steers it.
/// Only a merge runs it; a round's reads go through makepad-git.
#[track_caller]
fn git(dir: &Path, env: &[(String, String)], args: &[&str]) -> (bool, String, String) {
    let mut cmd = crate::git_exec::command();
    cmd.arg("-c").arg("core.hooksPath=/dev/null").args(args).current_dir(dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // git reads the repository `dir` is in, as the in-process reader does: no inherited variable
    // points it at another one (a gate's or a hook's object store)
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    for var in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE"] { cmd.env_remove(var); }
    for (k, v) in env {
        cmd.env(k, v);
    }
    match cmd.output() {
        Ok(o) => (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned()),
        Err(e) => (false, String::new(), format!("git: {e}")),
    }
}

/// A git lock another git process holds (the lane's own commit, an editor): normal for a moment.
fn git_lock(err: &str) -> bool {
    err.contains(".lock") && (err.contains("File exists") || err.contains("cannot lock ref"))
}

/// The first round a lane half's worktree is locked waits (said as info); a second in a row
/// fails, with a warning. A lane's own `git commit` held its index.lock as a round fast-forwarded,
/// and the warning stood alone though the next round merged 31 s later (11-06).
const LOCKED: &str = "its git is locked (retried next round): ";

fn first_err(err: &str) -> String {
    let l: Vec<&str> = err.lines().map(str::trim).filter(|l| !l.is_empty()).take(3).collect();
    proto::clean(&l.join(" | "), 300)
}

/// One lane half as found this round.
struct Half {
    repo: String,
    /// the repo's main checkout (plumbing runs there)
    dir: PathBuf,
    /// its repo's [`Graph`] this round
    graph: usize,
    wt: PathBuf,
    branch: String,
    head: String,
    head_id: ObjectId,
    /// the tip's commit (work or main)
    base: String,
    tip_branch: String,
}

/// (with the shared reader of the half's store and the store on a second look,
/// [`crate::gitread::store_state`]: a lane's commits read as a bare IO error now and then, 11-07)
fn unread_why(h: &Half, e: &makepad_git::GitError) -> String {
    let at = makepad_git::repository_paths(&h.dir).ok().flatten().map_or_else(String::new, |p| crate::gitread::store_state(&p.common_dir, &h.head_id));
    format!("its own commits do not read ({} at {}): {e}{at}", h.branch, &h.head[..h.head.len().min(10)])
}

/// A pair with a half whose last use did not read: that half failed, the other waits for it.
fn unread(unit: &[Half], active: &[Result<u64, String>]) -> Vec<Outcome> {
    let failed = unit.iter().zip(active).find(|(_, a)| a.is_err()).map(|(h, _)| format!("its {} half failed ({}): the pair merges together", h.repo, h.branch)).unwrap_or_default();
    active.iter().map(|a| match a {
        Err(why) => Outcome::Failed(why.clone()),
        Ok(_) => Outcome::Waiting(failed.clone()),
    }).collect()
}

/// A lane head's own commits: those its tip (work or main) does not reach.
#[derive(Clone, Debug)]
struct Own {
    /// (merge, committer time s, subject)
    commits: Vec<(ObjectId, bool, i64, String)>,
    /// the head holds the tip
    holds_tip: bool,
}

/// One repo's history across rounds: what its tip reaches, and each lane head's own commits
/// beyond it. A tip that moves forward costs only its new commits; heads keep theirs.
#[derive(Default)]
struct History {
    reach: Reach,
    /// the retired chains (`<tip>-old-*`, kept when the tip moved onto a squashed commit): what
    /// they reach landed before; a lane's own commits stop there too
    retired: Vec<(String, Reach)>,
    owns: HashMap<ObjectId, Own>,
}

impl History {
    /// The retired chains as the refs name them now (each read once: they never move).
    fn retire(&mut self, repo: &mut Repository, refs: Vec<(String, ObjectId)>) -> Result<(), makepad_git::GitError> {
        if refs.len() == self.retired.len() && refs.iter().all(|(n, t)| self.retired.iter().any(|(m, r)| m == n && r.tip() == Some(*t))) {
            return Ok(());
        }
        let mut retired = Vec::new();
        for (name, tip) in refs {
            let mut r = Reach::new();
            r.advance(repo, tip)?;
            retired.push((name, r));
        }
        self.retired = retired;
        self.owns.clear();
        Ok(())
    }

    fn retired_holds(&self, oid: &ObjectId) -> bool {
        self.retired.iter().any(|(_, r)| r.contains(oid))
    }

    fn advance(&mut self, repo: &mut Repository, tip: ObjectId) -> Result<(), makepad_git::GitError> {
        let old = self.reach.tip();
        if old == Some(tip) {
            return Ok(());
        }
        self.reach.advance(repo, tip)?;
        if old.is_some_and(|o| self.reach.contains(&o)) {
            // forward: a head holds the new tip iff the tip was among its own commits, and loses
            // the commits the tip now reaches
            for own in self.owns.values_mut() {
                own.holds_tip = own.commits.iter().any(|c| c.0 == tip);
                own.commits.retain(|c| !self.reach.contains(&c.0));
            }
        } else {
            self.owns.clear();
        }
        Ok(())
    }

    fn own(&mut self, repo: &mut Repository, head: ObjectId) -> Result<&Own, makepad_git::GitError> {
        if !self.owns.contains_key(&head) {
            let reaches: Vec<&Reach> = std::iter::once(&self.reach).chain(self.retired.iter().map(|(_, r)| r)).collect();
            let range = Reach::range_beyond(&reaches, repo, head)?;
            let tip = self.reach.tip();
            let own = Own {
                holds_tip: tip.is_some_and(|t| range.boundary.contains(&t)),
                commits: range.commits.into_iter().map(|(o, c)| (o, c.parents.len() > 1, c.committer.timestamp, c.message.lines().next().unwrap_or("").to_string())).collect(),
            };
            self.owns.insert(head, own);
        }
        Ok(&self.owns[&head])
    }
}

/// One repo this round: its plumbing reads and its [`History`] (taken from the bot for the round).
struct Graph {
    name: String,
    /// the repo's shared reader ([`crate::gitread`]), locked per question
    repo: std::sync::Arc<Mutex<Repository>>,
    hist: History,
}

impl Graph {
    fn repo(&self) -> std::sync::MutexGuard<'_, Repository> {
        self.repo.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Half {
    fn key(&self) -> (String, String) {
        (self.repo.to_string(), self.branch.clone())
    }
}

/// What keeps a lane from being merged now (a job or live job running at its worktree), if anything.
pub type Busy = Box<dyn Fn(&Path) -> Option<String> + Send + Sync>;

/// The file monitor that says when a worktree's last read still stands (none: every check reads it).
pub type Watch = Box<dyn Fn() -> Option<Arc<crate::monitor::Monitor>> + Send + Sync>;

/// The master's lane monitor.
fn master_watch() -> Option<Arc<crate::monitor::Monitor>> {
    #[cfg(feature = "checkout")]
    if let Some(ctx) = crate::orch::ctx() { return Some(ctx.monitor.clone()); }
    None
}

/// A worktree's last uncommitted-changes read: it stands while HEAD and the index stay and no
/// file event came in the tree since (`mark`, taken before the read).
struct Checked {
    head: String,
    index: Option<(u64, Option<std::time::SystemTime>)>,
    mark: u64,
    dirty: Option<String>,
}

// Slot takes, a lane's removal and the bot's paired merge share one write turn (11-15), each
// held with what writes.
static WRITING: std::sync::LazyLock<(Mutex<HashMap<PathBuf, &'static str>>, Condvar)> = std::sync::LazyLock::new(|| (Mutex::new(HashMap::new()), Condvar::new()));

struct LaneWrite(PathBuf);

impl Drop for LaneWrite {
    fn drop(&mut self) {
        WRITING.0.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
        WRITING.1.notify_all();
    }
}

fn write_path(wt: &Path) -> PathBuf {
    std::fs::canonicalize(wt).unwrap_or_else(|_| wt.to_path_buf())
}

#[cfg(feature = "checkout")]
pub(crate) fn lane_write<T>(wt: &Path, f: impl FnOnce() -> T) -> T {
    lane_write_as(wt, "a slot take", f)
}

/// `f` with the worktree's write turn, `what` writing it (`a slot take`): it waits for the turn,
/// and the merge bot moves nothing in the tree while it holds it.
#[cfg(feature = "checkout")]
pub(crate) fn lane_write_as<T>(wt: &Path, what: &'static str, f: impl FnOnce() -> T) -> T {
    let path = write_path(wt);
    let mut held = WRITING.0.lock().unwrap_or_else(|e| e.into_inner());
    while held.contains_key(&path) {
        held = WRITING.1.wait(held).unwrap_or_else(|e| e.into_inner());
    }
    held.insert(path.clone(), what);
    drop(held);
    let _guard = LaneWrite(path);
    f()
}

/// The worktree's write turn for the merge bot, or what holds it.
fn try_lane_write(wt: &Path) -> Result<LaneWrite, &'static str> {
    let path = write_path(wt);
    let mut held = WRITING.0.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(what) = held.get(&path) { return Err(what); }
    held.insert(path.clone(), "the merge bot");
    Ok(LaneWrite(path))
}

/// The master's jobs and live jobs at that worktree (none outside a master).
fn lane_busy(wt: &Path) -> Option<String> {
    let path = write_path(wt);
    if let Some(what) = WRITING.0.lock().unwrap_or_else(|e| e.into_inner()).get(&path) {
        return Some(format!("{what} writes this worktree"));
    }
    #[cfg(feature = "checkout")]
    if let Some(ctx) = crate::orch::ctx() {
        let p = wt.to_string_lossy();
        if let Some(why) = ctx.leases.merge_held(&p) { return Some(why); }
        // a job or live job from this worktree or a tree within it (the exact path alone missed
        // one started from a folder of it)
        let at = |dir: &str| !dir.is_empty() && Path::new(dir).starts_with(wt);
        return ctx.store.read(|d| {
            if let Some(j) = d.jobs.iter().find(|j| !j.done() && at(&j.repo_dir)) {
                return Some(format!("job {} runs at this worktree", j.id));
            }
            d.lives.iter().find(|x| x.active() && at(&x.tree)).map(|x| format!("live job {} runs from this worktree", x.id))
        });
    }
    let _ = wt;
    None
}

/// When a lease or job of the lane (by name or worktree) was last asked or ended (0: none known).
pub type Seen = Box<dyn Fn(&str, &Path) -> u64 + Send + Sync>;

/// The master's leases (queued, live and recently ended) and jobs of the lane (0 outside a master).
fn lane_seen(name: &str, wt: &Path) -> u64 {
    #[cfg(feature = "checkout")]
    if let Some(ctx) = crate::orch::ctx() {
        let now = proto::wall_ms();
        let at = |dir: &str| !dir.is_empty() && Path::new(dir).starts_with(wt);
        let jobs = ctx.store.read(|d| d.jobs.iter().filter(|j| j.lane == name || at(&j.repo_dir)).map(|j| if j.done() { j.ended_ms.max(j.submitted_ms) } else { now }).max().unwrap_or(0));
        return ctx.leases.lane_seen_ms(name, wt).max(jobs);
    }
    let _ = (name, wt);
    0
}

/// The lane branches of the last round that are not in their tip yet, per repo; None before a
/// round finished.
static OPEN: Mutex<Option<BTreeMap<String, HashSet<String>>>> = Mutex::new(None);

/// The open lane branches of `repo` (makepad | commercial) as the last round saw them: the ones a
/// node's store keeps a pushed ref for. None until this process finished a round.
pub fn open_branches(repo: &str) -> Option<HashSet<String>> {
    OPEN.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|o| o.get(repo).cloned().unwrap_or_default())
}

pub struct Lanes {
    machine: String,
    home: PathBuf,
    publish: Publish,
    /// extra git env (tests: an identity)
    env: Vec<(String, String)>,
    state: Mutex<BTreeMap<(String, String), Lane>>,
    store: Arc<crate::state::Store>,
    /// One whole round at a time, whether the bot or the lane asked for it.
    round: Mutex<()>,
    wake: (Mutex<bool>, Condvar),
    busy: Busy,
    seen: Seen,
    /// per repo (makepad | commercial)
    histories: Mutex<BTreeMap<String, History>>,
    /// worktrees whose merge driver this process checked: once per worktree, never per round
    installed: Mutex<HashSet<PathBuf>>,
    watch: Watch,
    /// per worktree: its last uncommitted-changes read
    checked: Mutex<HashMap<PathBuf, Checked>>,
    /// per worktree: a landed lane's fast-forward its uncommitted files refused, with the tip it
    /// was refused for: not tried again (a git process reading the whole tree) while neither its
    /// head, the tip, its index nor a file under it moved
    refused: Mutex<HashMap<PathBuf, (String, Checked)>>,
    /// worktree reads (a status of every tracked file) and reads a quiet tree spared: a dirty or
    /// waiting lane read its whole worktree every 30 s round (the master's lanes thread sat in
    /// lstat most of the time)
    reads: std::sync::atomic::AtomicU64,
    spared: std::sync::atomic::AtomicU64,
}

impl Lanes {
    pub fn new(machine: &str, home: PathBuf, publish: Publish) -> Arc<Lanes> {
        let store = crate::state::Store::open_quiet(&home, machine).expect("workflow state must open before services start");
        let merges = store.read(|d| d.merges.clone());
        let mut state = BTreeMap::new();
        for l in merges.iter().filter_map(|v| Lane::parse(&v.to_json())) {
            state.insert((l.repo.clone(), l.branch.clone()), l);
        }
        Arc::new(Lanes { machine: machine.into(), home, publish, env: Vec::new(), state: Mutex::new(state), store, round: Mutex::new(()), wake: (Mutex::new(false), Condvar::new()), busy: Box::new(lane_busy), seen: Box::new(lane_seen), histories: Mutex::new(BTreeMap::new()), installed: Mutex::new(HashSet::new()), watch: Box::new(master_watch), checked: Mutex::new(HashMap::new()), refused: Mutex::new(HashMap::new()), reads: Default::default(), spared: Default::default() })
    }

    #[cfg(test)]
    fn with_env(machine: &str, home: PathBuf, publish: Publish, env: Vec<(String, String)>) -> Arc<Lanes> {
        let l = Lanes::new(machine, home, publish);
        let mut l = Arc::try_unwrap(l).ok().unwrap();
        l.env = env;
        Arc::new(l)
    }

    #[cfg(test)]
    fn with_watch(l: Arc<Lanes>, watch: Watch) -> Arc<Lanes> {
        let mut l = Arc::try_unwrap(l).ok().unwrap();
        l.watch = watch;
        Arc::new(l)
    }

    #[cfg(test)]
    fn with_busy(l: Arc<Lanes>, busy: Busy) -> Arc<Lanes> {
        let mut l = Arc::try_unwrap(l).ok().unwrap();
        l.busy = busy;
        Arc::new(l)
    }

    fn save(&self) {
        let mut state = self.state.lock().unwrap();
        let vals: Vec<makepad_strict_json::Value> = state.values().filter_map(|l| makepad_strict_json::parse_depth(l.to_json().as_bytes(), 16).ok()).collect();
        if let Err(e) = self.store.update(|d| d.merges = vals.into()) { eprintln!("devhub merge state: {e}"); return; }
        *state = self.store.read(|d| d.merges.iter().filter_map(|v| Lane::parse(&v.to_json())).map(|l| ((l.repo.clone(), l.branch.clone()), l)).collect());
    }

    pub fn list(&self) -> Vec<Lane> {
        self.state.lock().unwrap().values().cloned().collect()
    }

    pub fn held(&self) -> Vec<(String, String)> {
        self.store.read(|d| d.held.clone())
    }

    pub fn hold(&self, branch: &str, why: &str) -> Result<(), String> {
        let why = hold_in(&self.store, branch, why)?;
        (self.publish)(hub_record(&self.machine, "", 0, "lanes", Sev::Info, format!("lanes: {branch} held ({why}): the master merges nothing into it"), String::new()));
        Ok(())
    }

    pub fn unhold(&self, branch: &str) -> Result<(), String> {
        if !unhold_in(&self.store, branch)? {
            return Err(format!("{branch} is not held"));
        }
        (self.publish)(hub_record(&self.machine, "", 0, "lanes", Sev::Info, format!("lanes: {branch} no longer held"), String::new()));
        self.poke();
        Ok(())
    }

    /// Wakes the loop for a round now.
    pub fn poke(&self) {
        *self.wake.0.lock().unwrap() = true;
        self.wake.1.notify_all();
    }

    fn sleep(&self, d: Duration) {
        let g = self.wake.0.lock().unwrap();
        let (mut g, _) = self.wake.1.wait_timeout_while(g, d, |w| !*w).unwrap();
        *g = false;
    }

    /// One round over the lanes; returns the lane halves whose result changed. A lane is a pair:
    /// its makepad worktree and the commercial worktree nested in it (`<worktree>/apps/commercial`
    /// on a branch); a commercial lane worktree with no makepad lane around it is one alone.
    pub fn pass(&self, w: &Where) -> Result<Vec<Lane>, String> {
        let _round = self.round.lock().unwrap();
        self.run_round(w, None, false)
    }

    /// Merge the unit with a half on `branch` now; return every half's result, even if unchanged.
    pub fn merge_now(&self, w: &Where, branch: &str) -> Result<Vec<Lane>, String> {
        let _round = self.round.lock().unwrap();
        self.run_round(w, Some(branch), true)
    }

    fn run_round(&self, w: &Where, only: Option<&str>, asked: bool) -> Result<Vec<Lane>, String> {
        let mut graphs: Vec<Graph> = Vec::new();
        let r = self.pass_in(w, &mut graphs, only, asked);
        if r.is_ok() {
            let mut open: BTreeMap<String, HashSet<String>> = BTreeMap::new();
            for l in self.state.lock().unwrap().values().filter(|l| l.outcome != Outcome::Landed) {
                open.entry(l.repo.clone()).or_default().insert(l.branch.clone());
            }
            *OPEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(open);
        }
        // the histories outlive the round (the next costs only what moved)
        let mut hs = self.histories.lock().unwrap();
        for g in graphs {
            hs.insert(g.name, g.hist);
        }
        r
    }

    /// Its merge driver, checked once per worktree by this process.
    fn install_once(&self, wt: &Path, root: &Path) -> Result<(), String> {
        if self.installed.lock().unwrap().contains(wt) {
            return Ok(());
        }
        crate::ci_merge::install_merge_driver(wt, root)?;
        self.installed.lock().unwrap().insert(wt.to_path_buf());
        Ok(())
    }

    /// work's and commercial main's tips (None: no such repository), read back to back holding the
    /// land queue's fast-forward lock. A two-repo landing moves work, then main, under that lock, so
    /// a round sees it whole or not at all. Read apart, a round between the two moves merges work
    /// with the landing into a lane's makepad half and main without it into its commercial half:
    /// a pair that never landed together, which every run of the lane is then refused.
    fn capture_tips(&self, w: &Where, repos: &[(String, PathBuf, String)], pass: &mut crate::gitread::Pass) -> Result<Vec<Option<String>>, String> {
        let held = match makepad_git::repository_paths(&w.repo) {
            Ok(Some(p)) => Some(FfLock::take(&p.common_dir.join("land-ff.lock"), || {
                (self.publish)(hub_record(&self.machine, "", 0, "lanes", Sev::Warn, "lanes: waiting 30 s for land-ff.lock: a landing moving work and main holds it (a master restart clears one a stopped landing left)".into(), String::new()));
            })?),
            Ok(None) => None,
            Err(e) => return Err(format!("makepad: {e}")),
        };
        let mut tips = vec![None; repos.len()];
        for (tip, (repo, dir, branch)) in tips.iter_mut().zip(repos) {
            match makepad_git::repository_paths(dir) {
                Ok(Some(_)) => {}
                Ok(None) => continue,
                Err(e) => return Err(format!("{repo}: {e}")),
            }
            let name = format!("refs/heads/{branch}");
            *tip = Some(pass.rev(dir, &name).ok_or_else(|| format!("{repo}: cannot capture {branch}: {}", pass.why_not(dir, &name)))?);
        }
        drop(held);
        Ok(tips)
    }

    fn pass_in(&self, w: &Where, graphs: &mut Vec<Graph>, only: Option<&str>, asked: bool) -> Result<Vec<Lane>, String> {
        let mut pass = crate::gitread::Pass::default();
        let mut halves: Vec<Half> = Vec::new();
        let mut listed: HashSet<PathBuf> = HashSet::new();
        let repos = repos(w);
        let tips = self.capture_tips(w, &repos, &mut pass)?;
        for ((repo, dir, tip_branch), base) in repos.into_iter().zip(tips) {
            let paths = match makepad_git::repository_paths(&dir) {
                Ok(Some(p)) => p,
                Ok(None) => continue,
                Err(e) => return Err(format!("{repo}: {e}")),
            };
            if !self.installed.lock().unwrap().contains(&dir) {
                // the repository's commit-msg hook (all its lane worktrees share it), with the
                // main checkout's scanner: a lane's own is gone with the lane
                crate::private_check::install_message_check(&dir, &crate::private_check::scan_in(&w.repo))?;
                // and a public one's staged diffs and pushes (said, never a stop: the other
                // repositories' lanes go on)
                let checked = if crate::nested::public(&repo) { crate::private_check::install_checks(&dir, &crate::private_check::scan_in(&w.repo)) } else { Vec::new() };
                for said in checked {
                    (self.publish)(hub_record(&self.machine, "", 0, "lanes", Sev::Warn, format!("lanes: {repo}: {said}"), String::new()));
                }
                // and its maintenance is devhub's: a lane's commit never packs other lanes' branches
                crate::gitlock::own_maintenance(&dir)?;
            }
            self.install_once(&dir, &w.repo)?;
            listed.insert(dir.clone());
            let tip_ref = format!("refs/heads/{tip_branch}");
            let base = base.ok_or_else(|| format!("{repo}: {tip_branch} was not captured"))?;
            let base_id = ObjectId::from_hex(&base).map_err(|e| e.to_string())?;
            let shared = crate::gitread::handle(&paths.common_dir).ok_or_else(|| format!("{repo}: cannot read {}", paths.common_dir.display()))?;
            let mut g = Graph { name: repo.clone(), repo: shared, hist: self.histories.lock().unwrap().remove(&repo).unwrap_or_default() };
            g.hist.advance(&mut g.repo.lock().unwrap_or_else(|e| e.into_inner()), base_id).map_err(|e| format!("{repo}: {tip_branch}'s history: {e}"))?;
            let old = format!("refs/heads/{tip_branch}-old-");
            let retired = match pass.direct_refs(&dir, &old) { Some(r) => r, None => return Err(format!("{repo}: cannot capture retired refs: {}", pass.why_not(&dir, &tip_ref))) };
            g.hist.retire(&mut g.repo.lock().unwrap_or_else(|e| e.into_inner()), retired).map_err(|e| format!("{repo}: retired chains: {e}"))?;
            let list = g.repo().worktree_list().map_err(|e| format!("{repo}: worktree list: {e}"))?;
            let graph = graphs.len();
            graphs.push(g);
            for wt in list {
                let (Some(branch), Some(head_id)) = (wt.branch, wt.head) else { continue };
                let path = wt.path;
                if !wt.main && branch.starts_with("rc-") && path.starts_with(&w.root) && path.is_dir() {
                    let root = if repo == "makepad" { &path }
                        else if path.ends_with(crate::nested::dir(&repo)) { path.parent().and_then(Path::parent).unwrap_or(&w.repo) }
                        else { &w.repo };
                    self.install_once(&path, root)?;
                    listed.insert(path.clone());
                    halves.push(Half { repo: repo.clone(), dir: dir.clone(), graph, wt: path, branch, head: head_id.to_hex(), head_id, base: base.clone(), tip_branch: tip_branch.clone() });
                }
            }
        }
        self.installed.lock().unwrap().retain(|p| listed.contains(p));
        self.checked.lock().unwrap().retain(|p, _| listed.contains(p));
        self.refused.lock().unwrap().retain(|p, _| listed.contains(p));
        let heads: HashSet<(usize, ObjectId)> = halves.iter().map(|h| (h.graph, h.head_id)).collect();
        for (i, g) in graphs.iter_mut().enumerate() {
            g.hist.owns.retain(|o, _| heads.contains(&(i, *o)));
        }
        // the units: each nested half goes with the makepad lane it is nested in (commercial first)
        let mut units: Vec<Vec<Half>> = Vec::new();
        let (mk, nested): (Vec<Half>, Vec<Half>) = halves.into_iter().partition(|h| h.repo == "makepad");
        let mut nested: Vec<Option<Half>> = nested.into_iter().map(Some).collect();
        for m in mk {
            let mut unit = vec![m];
            for c in nested.iter_mut() {
                if c.as_ref().is_some_and(|c| c.wt == unit[0].wt.join(crate::nested::dir(&c.repo))) {
                    unit.push(c.take().unwrap());
                }
            }
            units.push(unit);
        }
        units.extend(nested.into_iter().flatten().map(|c| vec![c]));

        // Keep records of the other units when only one lane asked for a round.
        let seen: HashSet<_> = units.iter().flatten().map(Half::key).collect();
        if let Some(branch) = only {
            let i = units.iter().position(|unit| unit.iter().any(|h| h.branch == branch))
                .ok_or_else(|| format!("no lane worktree is on {branch}"))?;
            let unit = units.swap_remove(i);
            units = vec![unit];
        }
        let mut changed = Vec::new();
        let mut results = Vec::new();
        let mut active_moved = false;
        let now = proto::wall_ms();
        for mut unit in units {
            let prevs: Vec<Option<Lane>> = unit.iter().map(|h| self.state.lock().unwrap().get(&h.key()).cloned()).collect();
            // the lane's last use: its own newest commit (looked up when its head moved), a lease or
            // a job of it; a pair is as active as its busier half. A half whose commits do not read
            // has no last use this round: it fails (said, retried next round) and is never called
            // dormant for it (a lane listed dormant is one the user may drop). A failed half's last
            // use is read again, not taken from its record: a read that failed kept 0 there (11-07:
            // a lane's commits read as an IO error once; the next round, its head unmoved, took that
            // 0 and called the lane dormant)
            let active: Vec<Result<u64, String>> = unit.iter().zip(&prevs).map(|(h, p)| {
                let name = h.branch.strip_prefix("rc-").unwrap_or(&h.branch);
                let own = match p.as_ref().filter(|p| p.tip == h.head && !matches!(p.outcome, Outcome::Failed(_))) {
                    Some(p) => p.active_ms,
                    None => self.own_commit_ms(graphs, h)?,
                };
                Ok(own.max(p.as_ref().map_or(0, |p| p.active_ms)).max((self.seen)(name, &h.wt)))
            }).collect();
            let outcomes = if active.iter().any(Result::is_err) {
                unread(&unit, &active)
            } else {
                let dormant = active.iter().flatten().max().is_some_and(|a| now.saturating_sub(*a) > DORMANT_MS);
                self.pair(&mut unit, &prevs, dormant, graphs, &mut pass, only, asked)
            };
            let active: Vec<u64> = active.into_iter().zip(&prevs).map(|(a, p)| a.unwrap_or_else(|_| p.as_ref().map_or(0, |p| p.active_ms))).collect();
            for (((h, prev), outcome), active_ms) in unit.into_iter().zip(prevs).zip(outcomes).zip(active) {
                let key = h.key();
                let tip = match &outcome {
                    Outcome::Merged(c) => c.clone(),
                    _ => h.head.clone(),
                };
                let lane = Lane { repo: h.repo, onto: h.tip_branch, branch: h.branch, worktree: h.wt, tip, base: h.base, outcome, at_ms: now, active_ms };
                if asked {
                    results.push(lane.clone());
                }
                // the same conflict against a newer tip, or a dormant lane, is said once
                let same = prev.as_ref().is_some_and(|p| p.outcome == lane.outcome && (p.tip == lane.tip || matches!(lane.outcome, Outcome::Merged(_))) && (p.base == lane.base || matches!(lane.outcome, Outcome::Landed | Outcome::Held(_) | Outcome::Conflict(_) | Outcome::Dormant(_))));
                if !same {
                    let (sev, line) = lane.event();
                    // a lane that just caught up after the bot's own merge says nothing new
                    let quiet = matches!(lane.outcome, Outcome::UpToDate) && prev.as_ref().is_some_and(|p| matches!(p.outcome, Outcome::Merged(_)));
                    if !quiet {
                        (self.publish)(hub_record(&self.machine, "", 0, "lanes", sev, line, lane.to_json()));
                    }
                    changed.push(lane.clone());
                    self.state.lock().unwrap().insert(key, lane);
                } else if let Some(p) = self.state.lock().unwrap().get_mut(&key) {
                    p.tip = lane.tip;
                    p.base = lane.base;
                    // saved when it moved by an hour (it only needs to outlive a master restart)
                    active_moved |= lane.active_ms > p.active_ms + 3_600_000;
                    p.active_ms = lane.active_ms;
                }
            }
        }
        // lanes whose worktree went away
        let before = self.state.lock().unwrap().len();
        self.state.lock().unwrap().retain(|k, _| seen.contains(k));
        if !changed.is_empty() || active_moved || before != self.state.lock().unwrap().len() {
            self.save();
        }
        Ok(if asked { results } else { changed })
    }

    /// The newest commit of the half's own (not in its tip, not a merge) as wall ms; 0: it has
    /// none. Its commits not reading is an error, never a time.
    fn own_commit_ms(&self, graphs: &mut [Graph], h: &Half) -> Result<u64, String> {
        let g = &mut graphs[h.graph];
        let own = g.hist.own(&mut g.repo.lock().unwrap_or_else(|e| e.into_inner()), h.head_id).map_err(|e| unread_why(h, &e))?;
        Ok(own.commits.iter().filter(|c| !c.1).map(|c| c.2.max(0) as u64 * 1000).max().unwrap_or(0))
    }

    /// Its commits not in the tip (merges left out).
    fn ahead(&self, graphs: &mut [Graph], h: &Half) -> Result<u32, String> {
        let g = &mut graphs[h.graph];
        let own = g.hist.own(&mut g.repo.lock().unwrap_or_else(|e| e.into_inner()), h.head_id).map_err(|e| unread_why(h, &e))?;
        Ok(own.commits.iter().filter(|c| !c.1).count() as u32)
    }

    /// One lane's halves, merged in one step or not at all: work into the makepad half and main
    /// into the commercial half together (a makepad half newer than its commercial code may not
    /// build). The bot waits for clean, idle worktrees; an asked merge lets git preserve edits or
    /// refuse overlaps. An operation in progress, a held half, a conflict or a failure still stops
    /// the pair: the half that would have merged says why.
    fn pair(&self, unit: &mut [Half], prevs: &[Option<Lane>], dormant: bool, graphs: &mut [Graph], pass: &mut crate::gitread::Pass, only: Option<&str>, asked: bool) -> Vec<Outcome> {
        debug_assert!(only.is_none_or(|branch| unit.iter().any(|h| h.branch == branch)));
        // the bot leaves a dormant lane alone (landed or held halves say so): no merge attempt, its count
        // kept while its head stays; nothing is read again while neither its head nor its tip moves
        if dormant && !asked {
            return unit.iter().zip(prevs).map(|(h, p)| {
                if let Some(p) = p.as_ref().filter(|p| p.tip == h.head && p.base == h.base && matches!(p.outcome, Outcome::Dormant(_))) {
                    if !self.store.read(|d| d.held.iter().any(|(b, _)| b == &h.branch)) {
                        return p.outcome.clone();
                    }
                }
                match (self.settled(graphs, h, p.as_ref()), p) {
                    (Some(o @ (Outcome::Landed | Outcome::Held(_) | Outcome::Failed(_))), _) => o,
                    (_, Some(Lane { outcome: Outcome::Dormant(n), tip, .. })) if *tip == h.head => Outcome::Dormant(*n),
                    _ => self.ahead(graphs, h).map_or_else(Outcome::Failed, Outcome::Dormant),
                }
            }).collect();
        }
        let mut out: Vec<Option<Outcome>> = unit.iter().zip(prevs).map(|(h, p)| self.settled(graphs, h, p.as_ref())).collect();
        // a half with nothing of its own (in its tip) follows the tip. While its other half holds
        // unlanded work the pair stays one build (stagedmx: its makepad half was called landed and
        // never got work again). A lane landed whole fast-forwards to the tip, every half in it: no
        // merge commit, so it never looks pending, and its next runs build the fixes landed after
        // it (a landed lane sat 5 h on a base whose no-checkout build work had fixed, and a job of
        // it failed on that: J13391, 11-13). One with only the bot's merges of its own holds
        // nothing the tip lacks: it moves to the tip the careful way a carried lane does, no merge
        // commit. Left where it was, a lane whose work landed from side branches sat behind both
        // tips, and an asked merge answered "landed" for both halves and moved neither (11-21).
        let whole = out.iter().all(|o| matches!(o, Some(Outcome::Landed)));
        let behind: Vec<usize> = (0..unit.len()).filter(|&i| matches!(out[i], Some(Outcome::Landed)) && unit[i].head != unit[i].base).collect();
        let mut bot_only: Vec<usize> = Vec::new();
        for &i in &behind {
            if !graphs[unit[i].graph].hist.reach.contains(&unit[i].head_id) && self.only_bot(graphs, &unit[i]) { bot_only.push(i); }
        }
        let in_tip = |i: &usize| graphs[unit[*i].graph].hist.reach.contains(&unit[*i].head_id) || bot_only.contains(i);
        let mut follow: Vec<usize> = Vec::new();
        if unit.len() > 1 && !whole || whole && !behind.is_empty() && behind.iter().all(in_tip) {
            for i in behind {
                out[i] = None;
                follow.push(i);
            }
        }
        // only fast-forwards to the tip: uncommitted files stay, and a file the tip changes stops it
        // (`merge --ff-only`)
        let ff_only = whole && !follow.is_empty();
        if out.iter().all(Option::is_some) {
            return out.into_iter().flatten().collect();
        }
        let wait = |out: &mut Vec<Option<Outcome>>, why: String| out.iter_mut().filter(|o| o.is_none()).for_each(|o| *o = Some(Outcome::Waiting(why.clone())));
        // the other half blocks it
        if let Some((h, o)) = unit.iter().zip(&out).find(|(_, o)| matches!(o, Some(Outcome::Held(_) | Outcome::Conflict(_) | Outcome::Failed(_)))) {
            let why = format!("its {} half {} ({}): the pair merges together", h.repo, o.as_ref().unwrap().word(), h.branch);
            wait(&mut out, why);
            return out.into_iter().flatten().collect();
        }
        // the bot checks for a running job first, with no read of the worktrees; an asked merge
        // may move the lane just as its owner could by hand
        if !asked {
            if let Some(why) = (self.busy)(&unit[0].wt) {
                wait(&mut out, why);
                return out.into_iter().flatten().collect();
            }
        }
        let _write = match try_lane_write(&unit[0].wt) {
            Ok(w) => w,
            Err(what) => {
                wait(&mut out, format!("{what} writes this worktree"));
                return out.into_iter().flatten().collect();
            }
        };
        // the lane's own work in progress is never touched, in either half; a fast-forward leaves
        // it as it is, and only an operation in progress stops it
        let half_why = |h: &Half, why: String| if unit.len() > 1 { format!("{} half: {why}", h.repo) } else { why };
        for h in unit.iter() {
            if let Some(why) = if asked { self.in_operation(h) } else if ff_only { self.still_refused(h).or_else(|| self.in_operation(h)) } else { self.dirty(h) } {
                let why = half_why(h, why);
                out.iter_mut().filter(|o| o.is_none()).for_each(|o| *o = Some(Outcome::Dirty(why.clone())));
                return out.into_iter().flatten().collect();
            }
        }
        // every merge computed first, nothing touched
        // (half, the commit it moves to, carried over from a retired chain)
        let mut merges: Vec<(usize, (String, bool))> = Vec::new();
        for (i, h) in unit.iter().enumerate() {
            if out[i].is_some() {
                continue;
            }
            // a half in its tip moves to the tip itself (a fast-forward, no merge commit), and so
            // does one of a lane landed whole that holds only the bot's merges (moved as carried)
            let ff = follow.contains(&i) && graphs[h.graph].hist.reach.contains(&h.head_id);
            let moved = ff_only && follow.contains(&i) && bot_only.contains(&i);
            match if ff || moved { Ok((h.base.clone(), moved)) } else { self.merge_commit(h, pass) } {
                Ok(c) => merges.push((i, c)),
                Err(o) => {
                    out[i] = Some(o.clone());
                    let why = format!("its {} half {} ({}): the pair merges together", h.repo, o.word(), h.branch);
                    wait(&mut out, why);
                    return out.into_iter().flatten().collect();
                }
            }
        }
        // then the worktrees move, whole or not at all: each fast-forwards to its merge (it
        // refuses if the lane committed or touched a file meanwhile); a half that refuses takes the
        // halves already moved back only while they still name the bot's merge. A concurrent
        // agent commit stays put and the next pass reconciles the half-moved pair.
        let mut moved: Vec<usize> = Vec::new();
        for (i, (c, carried)) in &merges {
            let h = &unit[*i];
            // (taken before git reads the tree: a change while it runs is heard)
            let mark = if ff_only { self.tree_mark(h) } else { None };
            // (the move's file events are the bot's, not the lane's activity: `Monitor::own_write`)
            let watch = (self.watch)();
            let before = watch.as_ref().map(|m| {
                let _ = m.settle(&h.wt);
                m.last_event_ms(&h.wt)
            });
            // A lane carried over from a retired work chain isn't a fast-forward: its tree moves
            // the same careful way (refusing over a change), then its branch. Git itself moves the
            // checkout (`merge --ff-only`, `move_checked`'s `read-tree -m -u`): a two-way move of
            // worktree and index that refuses over the user's uncommitted files is git's, and
            // makepad-git has none (its checkout writes every file). One exec per lane the bot
            // moves onto a merge it made, never per pass.
            let (ok, _, err) = if !carried {
                git(&h.wt, &self.env, &["merge", "--ff-only", "-q", c])
            } else {
                move_checked(&h.wt, &self.env, &h.head, c)
            };
            if !ok {
                // the lane committed while the merge was computed: the next round merges its new head
                let raced = git(&h.wt, &self.env, &["rev-parse", "HEAD"]).1.trim() != h.head;
                let overlap = overwritten(&err);
                let why = if raced { "the lane committed meanwhile".to_string() } else { format!("fast-forward to the merge: {}", first_err(&err)) };
                let locked_before = prevs[*i].as_ref().is_some_and(|p| matches!(&p.outcome, Outcome::Waiting(w) if w.starts_with(LOCKED)));
                for j in &moved {
                    let b = &unit[*j];
                    let merge = &merges.iter().find(|(i, _)| i == j).unwrap().1.0;
                    let (ok, _, e) = move_checked(&b.wt, &self.env, merge, &b.head);
                    if !ok {
                        out[*j] = Some(Outcome::Failed(format!("half-moved pair kept for reconciliation after the {} half refused: {}", h.repo, first_err(&e))));
                    }
                }
                out[*i] = Some(if raced { Outcome::Waiting(why) } else if !overlap.is_empty() {
                    let n = overlap.len();
                    let why = format!("{n} uncommitted file{} the tip changes ({}): not fast-forwarded", if n == 1 { "" } else { "s" }, overlap.iter().take(4).cloned().collect::<Vec<_>>().join(", "));
                    if let Some((index, mark)) = mark {
                        self.refused.lock().unwrap().insert(h.wt.clone(), (h.base.clone(), Checked { head: h.head.clone(), index, mark, dirty: Some(why.clone()) }));
                    }
                    Outcome::Dirty(half_why(h, why))
                } else if git_lock(&err) && !locked_before { Outcome::Waiting(format!("{LOCKED}{why}")) } else { Outcome::Failed(why) });
                for (j, _) in &merges {
                    if out[*j].is_none() {
                        out[*j] = Some(Outcome::Waiting(format!("its {} half could not move: the pair merges together", h.repo)));
                    }
                }
                return out.into_iter().flatten().collect();
            }
            if let (Some(m), Some(before)) = (&watch, before) {
                m.own_write(&h.wt, before);
            }
            moved.push(*i);
        }
        for (i, (c, _)) in merges {
            // a landed lane fast-forwarded is landed still, its record at its new head
            out[i] = Some(if ff_only {
                unit[i].head = c;
                Outcome::Landed
            } else {
                Outcome::Merged(c)
            });
        }
        out.into_iter().flatten().collect()
    }

    /// Whether every commit of a half beyond its tip is the bot's merge of the tip ([`only_bot_merges`]).
    fn only_bot(&self, graphs: &mut [Graph], h: &Half) -> bool {
        let g = &mut graphs[h.graph];
        g.hist.own(&mut g.repo.lock().unwrap_or_else(|e| e.into_inner()), h.head_id).is_ok_and(|own| only_bot_merges(own.commits.iter().map(|c| c.3.as_str()), &h.tip_branch, &h.branch))
    }

    /// A half's result when it has nothing to merge (or is held): None when it needs the tip.
    fn settled(&self, graphs: &mut [Graph], h: &Half, prev: Option<&Lane>) -> Option<Outcome> {
        if let Some(why) = self.store.read(|d| d.held.iter().find(|(b, _)| b == &h.branch).map(|(_, why)| why.clone())) {
            return Some(Outcome::Held(why.clone()));
        }
        // results that only a move of the branch or the tip changes: nothing read at all
        if let Some(p) = prev.filter(|p| p.tip == h.head && p.base == h.base) {
            if matches!(p.outcome, Outcome::UpToDate | Outcome::Landed | Outcome::Conflict(_) | Outcome::Merged(_)) {
                return Some(p.outcome.clone());
            }
        }
        let g = &mut graphs[h.graph];
        // in the tip, or landed on a retired chain of it (its content went into the squashed tip)
        if g.hist.reach.contains(&h.head_id) || g.hist.retired_holds(&h.head_id) {
            return Some(Outcome::Landed);
        }
        let own = match g.hist.own(&mut g.repo.lock().unwrap_or_else(|e| e.into_inner()), h.head_id) {
            Ok(own) => own,
            Err(e) => return Some(Outcome::Failed(format!("reading its history: {e}"))),
        };
        // landed but for the bot's own merges of the tip: merging the tip in again would only add
        // another merge (and make the lane look pending) for ever
        if only_bot_merges(own.commits.iter().map(|c| c.3.as_str()), &h.tip_branch, &h.branch) {
            return Some(Outcome::Landed);
        }
        if own.holds_tip {
            // the bot's own merge, seen again: keep saying what it did
            if let Some(Outcome::Merged(c)) = prev.map(|p| &p.outcome) {
                if *c == h.head {
                    return Some(Outcome::Merged(c.clone()));
                }
            }
            return Some(Outcome::UpToDate);
        }
        None
    }

    /// The index's size and time, and a monitor mark of the tree: what a later read is compared
    /// with (None: no monitor watches it). The mark comes after every write made before it was
    /// heard ([`crate::monitor::Monitor::settle`]): an event that came late counted as a move after
    /// the refusal, and the refused fast-forward ran git again with nothing moved (the tests
    /// bucket, its watcher behind a loaded box's suite, 11-13). One settle per attempt: a
    /// fast-forward is tried only when the tip moved.
    fn tree_mark(&self, h: &Half) -> Option<(Option<(u64, Option<std::time::SystemTime>)>, u64)> {
        let paths = makepad_git::repository_paths(&h.wt).ok()??;
        let monitor = (self.watch)()?;
        // (a cookie it could not write: the mark as it is, a late event a retry at worst)
        let _ = monitor.settle(&h.wt);
        let index = std::fs::metadata(paths.git_dir.join("index")).ok().map(|m| (m.len(), m.modified().ok()));
        Some((index, monitor.mark(&h.wt)?))
    }

    /// Why the half's fast-forward was refused, while nothing it was refused for moved.
    fn still_refused(&self, h: &Half) -> Option<String> {
        let refused = self.refused.lock().unwrap();
        let (base, c) = refused.get(&h.wt)?;
        let paths = makepad_git::repository_paths(&h.wt).ok()??;
        let index = std::fs::metadata(paths.git_dir.join("index")).ok().map(|m| (m.len(), m.modified().ok()));
        let quiet = *base == h.base && c.head == h.head && c.index == index && (self.watch)()?.quiet_since(&h.wt, c.mark);
        quiet.then(|| {
            self.spared.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            c.dirty.clone().unwrap_or_default()
        })
    }

    /// An operation in progress in the half's worktree (a merge, rebase, cherry-pick, revert).
    fn in_operation(&self, h: &Half) -> Option<String> {
        let paths = match makepad_git::repository_paths(&h.wt) {
            Ok(Some(p)) => p,
            Ok(None) => return Some("status: no .git".into()),
            Err(e) => return Some(format!("status: {e}")),
        };
        // the operations' state lives in the worktree's own git dir (`git rev-parse --git-path`)
        ["MERGE_HEAD", "rebase-merge", "rebase-apply", "CHERRY_PICK_HEAD", "REVERT_HEAD"].iter().find(|op| paths.git_dir.join(op).exists())
            .map(|op| format!("a {} is in progress", op.to_lowercase().replace('_', " ")))
    }

    /// Uncommitted tracked changes or an operation in progress in the half's worktree.
    fn dirty(&self, h: &Half) -> Option<String> {
        if let Some(why) = self.in_operation(h) { return Some(why); }
        let paths = match makepad_git::repository_paths(&h.wt) {
            Ok(Some(p)) => p,
            Ok(None) => return Some("status: no .git".into()),
            Err(e) => return Some(format!("status: {e}")),
        };
        // the last read stands while nothing moved: HEAD, the index (outside the watched tree)
        // and every file under it (the monitor's events)
        let index = std::fs::metadata(paths.git_dir.join("index")).ok().map(|m| (m.len(), m.modified().ok()));
        let monitor = (self.watch)();
        if let (Some(m), Some(c)) = (monitor.as_ref(), self.checked.lock().unwrap().get(&h.wt)) {
            if c.head == h.head && c.index == index && m.quiet_since(&h.wt, c.mark) {
                self.spared.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return c.dirty.clone();
            }
        }
        let mark = monitor.as_ref().and_then(|m| m.mark(&h.wt));
        self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let status = crate::gitread::worktree(paths)
            .and_then(|mut r| r.status_with_options(makepad_git::StatusOptions { skip_untracked: true, ..Default::default() }));
        let status = match status {
            Ok(s) => s,
            Err(e) => return Some(format!("status: {e}")),
        };
        let mut dirty: Vec<&str> = status.entries.iter().map(|e| e.path.as_str()).collect();
        dirty.dedup();
        let dirty = (!dirty.is_empty()).then(|| format!("{} uncommitted file{} ({})", dirty.len(), if dirty.len() == 1 { "" } else { "s" }, dirty.iter().take(4).copied().collect::<Vec<_>>().join(", ")));
        let mut checked = self.checked.lock().unwrap();
        match mark {
            Some(mark) => { checked.insert(h.wt.clone(), Checked { head: h.head.clone(), index, mark, dirty: dirty.clone() }); }
            None => { checked.remove(&h.wt); }
        }
        dirty
    }

    /// The merge of the tip into the half as a commit ("Merge work (<sha>) into <branch>", both
    /// parents), computed with plumbing only (`merge-tree --write-tree`, `commit-tree`): no
    /// worktree is touched. A conflict names its files.
    fn merge_commit(&self, h: &Half, pass: &mut crate::gitread::Pass) -> Result<(String, bool), Outcome> {
        let retired = pass.retired_base(&h.dir, &h.head, &h.base);
        let mut args = vec!["merge-tree", "--write-tree", "--name-only", "--no-messages"];
        if let Some(mb) = &retired {
            args.extend(["--merge-base", mb]);
        }
        args.extend(if retired.is_some() { [h.base.as_str(), h.head.as_str()] } else { [h.head.as_str(), h.base.as_str()] });
        let (ok, out, err) = git(&h.dir, &self.env, &args);
        let mut lines = out.lines();
        let tree = lines.next().unwrap_or("").trim().to_string();
        if !ok {
            let files: Vec<String> = lines.map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
            if files.is_empty() || !crate::sync::git::valid_sha(&tree) {
                return Err(Outcome::Failed(format!("merge-tree: {}", first_err(&err))));
            }
            return Err(Outcome::Conflict(files));
        }
        match crate::gitread::broken_manifests(&h.dir, &h.head, &h.base, &tree) {
            Ok(bad) if !bad.is_empty() => return Err(Outcome::Conflict(bad)),
            Ok(_) => {}
            Err(e) => return Err(Outcome::Failed(format!("merged manifests: {e}"))),
        }
        let msg = if retired.is_some() {
            format!("{}: carried over onto {} ({})", h.branch, h.tip_branch, &h.base[..h.base.len().min(10)])
        } else {
            format!("Merge {} ({}) into {}", h.tip_branch, &h.base[..h.base.len().min(10)], h.branch)
        };
        let (ok, commit, err) = if retired.is_some() {
            git(&h.dir, &self.env, &["commit-tree", &tree, "-p", &h.base, "-m", &msg])
        } else {
            git(&h.dir, &self.env, &["commit-tree", &tree, "-p", &h.head, "-p", &h.base, "-m", &msg])
        };
        let commit = commit.trim().to_string();
        if !ok || !crate::sync::git::valid_sha(&commit) {
            return Err(Outcome::Failed(format!("commit-tree: {}", first_err(&err))));
        }
        // the commit is the clean merge of the parents it names, read back from the commit itself
        // before the branch moves to it: the tree merge-tree wrote for this head and this tip, on
        // exactly those parents (a tree merged against one tip never goes in on another)
        if retired.is_none() {
            let named = (tree.clone(), vec![h.head.clone(), h.base.clone()]);
            match crate::gitread::commit_parts(&h.dir, &commit) {
                Some(read) if read == named => {}
                Some((t, p)) => return Err(Outcome::Failed(format!("refused {commit:.10}: tree {t:.10} on {} is not the merge of {:.10} and {:.10} ({tree:.10})", p.iter().map(|p| format!("{p:.10}")).collect::<Vec<_>>().join(" "), h.head, h.base))),
                None => return Err(Outcome::Failed(format!("the merge {commit:.10} did not read back"))),
            }
        }
        Ok((commit, retired.is_some()))
    }

    /// The `lanes` control service: `list`, `merge <branch>`, `held`, `hold <branch> [why]`, `unhold <branch>`, `now`.
    pub fn serve(&self, line: &str, out: &mut Vec<String>) {
        let line = line.strip_prefix("lanes").map_or(line, str::trim_start);
        let mut w = line.splitn(3, ' ');
        let err = |e: &str| format!("{{\"err\":{}}}", json_str(e));
        match (w.next().unwrap_or(""), w.next(), w.next()) {
            ("" | "list", None, None) => {
                let held: BTreeMap<_, _> = self.held().into_iter().collect();
                out.extend(self.list().iter().map(|l| l.to_json()));
                // held branches with no worktree (yet) are listed too
                for (b, why) in held {
                    if !self.state.lock().unwrap().keys().any(|(_, x)| *x == b) {
                        out.push(format!("{{\"branch\":{},\"result\":\"held\",\"why\":{}}}", json_str(&b), json_str(&why)));
                    }
                }
            }
            ("dormant", None, None) => out.extend(self.list().iter().filter(|l| matches!(l.outcome, Outcome::Dormant(_))).map(|l| l.to_json())),
            ("held", None, None) => out.extend(self.held().iter().map(|(b, w)| format!("{{\"held\":{},\"why\":{}}}", json_str(b), json_str(w)))),
            ("hold", Some(b), why) => match self.hold(b, why.unwrap_or("")) {
                Ok(()) => out.push(format!("{{\"held\":{}}}", json_str(b))),
                Err(e) => out.push(err(&e)),
            },
            ("unhold", Some(b), None) => match self.unhold(b) {
                Ok(()) => out.push(format!("{{\"unheld\":{}}}", json_str(b))),
                Err(e) => out.push(err(&e)),
            },
            ("merge", Some(b), None) => {
                let (w, _) = self.configured();
                match self.merge_now(&w, b) {
                    Ok(lanes) => out.extend(lanes.iter().map(Lane::to_json)),
                    Err(e) => out.push(err(&e)),
                }
            }
            ("now", None, None) => {
                self.poke();
                out.push("{\"poked\":true}".into());
            }
            ("reads", None, None) => {
                let n = |c: &std::sync::atomic::AtomicU64| c.load(std::sync::atomic::Ordering::Relaxed);
                out.push(format!("{{\"reads\":{},\"spared\":{}}}", n(&self.reads), n(&self.spared)));
            }
            _ => out.push(err("lanes [list] | lanes merge [<branch>] | dormant | held | hold <branch> [why] | unhold <branch> | now | reads")),
        }
    }

    /// The repositories and lane root used by both the loop and an explicit merge.
    fn configured(&self) -> (Where, super::autosync::AutoConf) {
        let text = std::fs::read_to_string(self.home.join("autosync.conf")).unwrap_or_default();
        let conf = super::autosync::AutoConf::parse(&text, &makepad_app_registry::repo_root().unwrap_or_default());
        let w = Where { repo: conf.repo.clone(), root: conf.lanes_root.clone() };
        (w, conf)
    }

    /// The master's loop: one round per interval (autosync.conf's), or at once when poked.
    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        let spawned = std::thread::Builder::new().name("devhub-lanes".into()).spawn(move || {
            let mut last_err = String::new();
            loop {
                let (w, conf) = me.configured();
                if conf.lanes && !conf.repo.as_os_str().is_empty() {
                    match me.pass(&w) {
                        Ok(_) => last_err.clear(),
                        Err(e) if e != last_err => {
                            (me.publish)(hub_record(&me.machine, "", 0, "lanes", Sev::Warn, format!("lanes: {e}"), String::new()));
                            last_err = e;
                        }
                        Err(_) => {}
                    }
                }
                me.sleep(Duration::from_secs(conf.interval_s));
            }
        });
        if let Err(e) = spawned {
            eprintln!("devhub lanes: cannot start: {e}");
        }
    }
}

/// The land queue's fast-forward lock (`land-ff.lock`, a directory in the makepad repo's common
/// dir), held: the queue's `land_one` makes it, moves work and then main, and removes it. Taken
/// after any landing that holds it; dropped, it is removed only while it is still the one this
/// took (a master restart removes a stale lock and a landing may have made its own since).
struct FfLock {
    path: PathBuf,
    #[cfg(unix)]
    ino: u64,
}

impl FfLock {
    fn take(path: &Path, waiting: impl FnOnce()) -> Result<FfLock, String> {
        let (t, mut waiting) = (std::time::Instant::now(), Some(waiting));
        loop {
            match std::fs::create_dir(path) {
                Ok(()) => {
                    return Ok(FfLock {
                        path: path.to_path_buf(),
                        #[cfg(unix)]
                        ino: std::os::unix::fs::MetadataExt::ino(&std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?),
                    })
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if t.elapsed() >= Duration::from_secs(30) {
                        if let Some(say) = waiting.take() { say(); }
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(format!("cannot take {}: {e}", path.display())),
            }
        }
    }
}

impl Drop for FfLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            if std::fs::symlink_metadata(&self.path).map(|m| std::os::unix::fs::MetadataExt::ino(&m)).ok() != Some(self.ino) {
                return;
            }
        }
        let _ = std::fs::remove_dir(&self.path);
    }
}

/// Whether every commit `head` has beyond `base` is this bot's merge of the tip into `branch`
/// ("Merge <tip branch> (<sha>) into <branch>"), and there is at least one: the lane's own work
/// is all in the tip.
fn only_bot_merges<'a>(mut subjects: impl Iterator<Item = &'a str>, tip_branch: &str, branch: &str) -> bool {
    let (pre, post) = (format!("Merge {tip_branch} ("), format!(") into {branch}"));
    let bot = |s: &str| s.starts_with(&pre) && s.ends_with(&post);
    subjects.next().is_some_and(bot) && subjects.all(bot)
}

/// Puts `branch` on the master's held list (the bot merges nothing into it): its why as kept.
pub fn hold_in(store: &crate::state::Store, branch: &str, why: &str) -> Result<String, String> {
    if !crate::sync::git::valid_branch(branch) {
        return Err(format!("`{branch}` is not a branch name"));
    }
    let why = if why.trim().is_empty() { "held".to_string() } else { proto::clean(why.trim(), 200) };
    store.update(|d| {
        if let Some((_, held_why)) = d.held.iter_mut().find(|(b, _)| b == branch) {
            *held_why = why.clone();
        } else {
            d.held.push((branch.to_string(), why.clone()));
            d.held.sort_by(|a, b| a.0.cmp(&b.0));
        }
    })?;
    Ok(why)
}

/// Takes `branch` off the held list: false when it was not on it.
pub fn unhold_in(store: &crate::state::Store, branch: &str) -> Result<bool, String> {
    store.update(|d| {
        let len = d.held.len();
        d.held.retain(|(b, _)| b != branch);
        len != d.held.len()
    })
}

/// One lane half as (sev word, its line) for the panel and the CLI.
pub fn row(lane: &Lane) -> (&'static str, String) {
    let tip_name = &lane.onto;
    let base = &lane.base[..lane.base.len().min(10)];
    let (sev, detail) = match &lane.outcome {
        Outcome::Merged(_) => ("info", format!("merged {tip_name} {base}")),
        Outcome::Conflict(f) => ("err", format!("CONFLICT with {tip_name} {base}: {}", f.join(" "))),
        Outcome::Dirty(w) | Outcome::Waiting(w) => ("warn", format!("not merged: {w}")),
        Outcome::Held(w) => ("warn", format!("held: {w}")),
        Outcome::Failed(w) => ("err", format!("failed: {w}")),
        Outcome::Landed => ("info", format!("in {tip_name}")),
        Outcome::UpToDate => ("info", format!("holds {tip_name} {base}")),
        Outcome::Dormant(n) => ("info", format!("dormant: {n} commit(s) not in {tip_name}, untouched {} d", proto::wall_ms().saturating_sub(lane.active_ms) / 86_400_000)),
    };
    let ago = proto::wall_ms().saturating_sub(lane.at_ms) / 60_000;
    (sev, format!("{:<28} {:<10} {}  {:<10} {detail}  ({ago} min ago)", lane.branch, lane.repo, &lane.tip[..lane.tip.len().min(10)], lane.outcome.word()))
}

/// The `lanes list` answer as rows (held branches with no worktree included).
pub fn rows(lines: &[String]) -> Vec<(&'static str, String, String)> {
    let home = crate::os::home_dir();
    let mut out = Vec::new();
    for l in lines {
        match Lane::parse(l) {
            Some(lane) => {
                let wt = lane.worktree.strip_prefix(&home).map_or(lane.worktree.display().to_string(), |p| format!("~/{}", p.display()));
                let (sev, line) = row(&lane);
                out.push((sev, line, wt));
            }
            None => {
                let Ok(v) = makepad_strict_json::parse(l.as_bytes()) else { continue };
                if let (Some(b), Some(w)) = (v.get("branch").and_then(|x| x.as_str()), v.get("why").and_then(|x| x.as_str())) {
                    out.push(("warn", format!("{b:<28} held ({w}), no worktree"), String::new()));
                }
            }
        }
    }
    out
}

/// `devhub lanes` as text: one line per lane half, its worktree under it.
pub fn render(lines: &[String]) -> String {
    let mut out = String::new();
    for (_, line, wt) in rows(lines) {
        out.push_str(&line);
        out.push('\n');
        if !wt.is_empty() {
            out.push_str(&format!("      {wt}\n"));
        }
    }
    if out.is_empty() {
        out.push_str("no open lane branches\n");
    }
    out
}

/// `devhub gitexecs`: the git processes the master started (all, the last minute) and its
/// busiest call sites.
fn gitexecs_cli() -> i32 {
    let lines = match crate::cli::control().and_then(|c| super::cli::ask_local(&c, "gitexecs", "gitexecs")) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("makepad devhub gitexecs: {e}");
            return 2;
        }
    };
    let Some(v) = lines.first().and_then(|l| makepad_strict_json::parse(l.as_bytes()).ok()) else {
        eprintln!("makepad devhub gitexecs: no answer (a master from before gitexecs)");
        return 2;
    };
    let n = |v: &makepad_strict_json::Value, k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
    println!("git processes: {} since the master started, {} in the last minute", n(&v, "total"), n(&v, "last_minute"));
    for s in v.get("sites").and_then(|x| x.as_arr()).into_iter().flatten() {
        println!("  {:>8}  {}", n(s, "n"), s.get("site").and_then(|x| x.as_str()).unwrap_or(""));
    }
    0
}

/// `devhub prewarm`: the master's last pre-warm record per node.
fn prewarm_cli() -> i32 {
    let lines = match crate::cli::control().and_then(|c| super::cli::ask_local(&c, "prewarm", "prewarm")) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("makepad devhub prewarm: {e}");
            return 2;
        }
    };
    let rows = super::prewarm::rows(&lines);
    if rows.is_empty() {
        println!("no pre-warm yet (it runs on idle dev-on nodes after a landing)");
    }
    for (_, line) in rows {
        println!("{line}");
    }
    0
}

/// `lanes [--json]`, `lanes merge [<branch>]`, `hold <branch> [why...]`, `unhold <branch>`: None for other words.
pub fn cli(args: &[&str]) -> Option<i32> {
    let line = match args {
        ["lanes", rest @ ..] if rest.iter().all(|a| *a == "--json") => "list".to_string(),
        ["lanes", "now"] => "now".to_string(),
        ["lanes", "merge", b] => format!("merge {b}"),
        ["lanes", "merge"] => {
            let branch = std::env::current_dir().ok()
                .and_then(|dir| makepad_app_registry::checkout_at_or_above(&dir))
                .and_then(|dir| crate::gitread::branch(&dir));
            let Some(branch) = branch else {
                eprintln!("makepad devhub lanes merge: the current directory has no makepad worktree branch; name a branch");
                return Some(1);
            };
            format!("merge {branch}")
        }
        ["hold", b, why @ ..] => format!("hold {b} {}", why.join(" ")),
        ["unhold", b] => format!("unhold {b}"),
        ["held"] => "held".to_string(),
        ["prewarm"] => return Some(prewarm_cli()),
        ["gitexecs"] => return Some(gitexecs_cli()),
        ["prewarm", "run", rest @ ..] => {
            let cancel_after = match rest {
                [] => None,
                ["--cancel-after", s] => match s.parse() {
                    Ok(s) => Some(s),
                    Err(_) => return Some(2),
                },
                _ => {
                    eprintln!("makepad devhub prewarm run [--cancel-after <s>]");
                    return Some(2);
                }
            };
            let root = std::env::current_dir().unwrap_or_default();
            if !root.join("Cargo.toml").is_file() {
                eprintln!("makepad devhub prewarm run: run it at a tree's root (its Cargo.toml)");
                return Some(2);
            }
            return Some(super::prewarm::foreground(root, cancel_after));
        }
        ["lanes" | "hold" | "unhold" | "held", ..] => {
            eprintln!("makepad devhub lanes [--json] | lanes merge [<branch>] | lanes now | hold <branch> [why...] | unhold <branch> | held");
            return Some(2);
        }
        _ => return None,
    };
    let c = match crate::cli::control() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("makepad devhub: {e}");
            return Some(2);
        }
    };
    let lines = match super::cli::ask_local(&c, "lanes", line.trim()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("makepad devhub lanes: {e} (the master runs the merge bot)");
            return Some(2);
        }
    };
    if let Some(e) = lines.iter().find_map(|l| makepad_strict_json::parse(l.as_bytes()).ok().and_then(|v| v.get("err").and_then(|e| e.as_str()).map(str::to_string))) {
        eprintln!("makepad devhub: {e}");
        return Some(1);
    }
    match args {
        ["lanes", "merge", ..] => {
            let mut ok = !lines.is_empty();
            for line in &lines {
                let Some(lane) = Lane::parse(line) else {
                    eprintln!("makepad devhub lanes merge: invalid half result: {line}");
                    ok = false;
                    continue;
                };
                let detail = match &lane.outcome {
                    Outcome::Merged(c) => c.clone(),
                    Outcome::Conflict(files) => files.join(", "),
                    Outcome::Dirty(why) | Outcome::Held(why) | Outcome::Failed(why) | Outcome::Waiting(why) => why.clone(),
                    Outcome::Dormant(n) => format!("{n} commit(s) not in the tip"),
                    Outcome::UpToDate | Outcome::Landed => String::new(),
                };
                println!("{} half ({}): {}{}", lane.repo, lane.branch, lane.outcome.word(), if detail.is_empty() { String::new() } else { format!(" {detail}") });
                ok &= matches!(lane.outcome, Outcome::Merged(_) | Outcome::UpToDate | Outcome::Landed);
            }
            return Some(if ok { 0 } else { 1 });
        }
        ["lanes", "--json", ..] => lines.iter().for_each(|l| println!("{l}")),
        ["lanes", ..] => print!("{}", render(&lines)),
        ["held"] if lines.is_empty() => println!("no held branches"),
        ["held"] => {
            for l in &lines {
                if let Ok(v) = makepad_strict_json::parse(l.as_bytes()) {
                    println!("{}  {}", v.get("held").and_then(|x| x.as_str()).unwrap_or(""), v.get("why").and_then(|x| x.as_str()).unwrap_or(""));
                }
            }
        }
        ["hold", b, ..] => println!("{b} held: the master merges nothing into it until `makepad devhub unhold {b}`"),
        ["unhold", b] => println!("{b} unheld: merged with the tip on the next round"),
        _ => {}
    }
    Some(0)
}

/// Hold the conditional HEAD update prepared while read-tree changes the index/worktree.
/// A concurrent commit makes prepare fail before any files move. This also closes the carry
/// path's old read-tree/update-ref gap. Git releases the ref locks on abort or pipe close.
/// The files a refused `merge --ff-only` names as ones it would overwrite: uncommitted changes, or
/// untracked files, in the way of the incoming change.
fn overwritten(err: &str) -> Vec<String> {
    let mut files = Vec::new();
    let mut listing = false;
    for line in err.lines() {
        if line.contains("would be overwritten by merge") {
            listing = true;
        } else if listing && line.starts_with('\t') {
            files.push(line.trim().to_string());
        } else {
            listing = false;
        }
    }
    files
}

fn move_checked(wt: &Path, env: &[(String, String)], before: &str, after: &str) -> (bool, String, String) {
    use std::io::{BufRead, Write};
    let result = (|| -> Result<(), String> {
        let mut child = crate::git_exec::command().arg("-C").arg(wt)
            .args(["update-ref", "--stdin"]).envs(env.iter().cloned())
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().map_err(|e| e.to_string())?;
        let mut input = child.stdin.take().unwrap();
        let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
        let operation = (|| -> Result<(), String> {
            writeln!(input, "start\nupdate HEAD {after} {before}\nprepare").map_err(|e| e.to_string())?;
            for expected in ["start: ok", "prepare: ok"] {
                let mut line = String::new();
                output.read_line(&mut line).map_err(|e| e.to_string())?;
                if line.trim() != expected { return Err("HEAD changed or its ref could not be locked; files kept".into()); }
            }
            let (ok, _, e) = git(wt, env, &["read-tree", "-m", "-u", before, after]);
            if !ok { return Err(first_err(&e)); }
            writeln!(input, "commit").map_err(|e| e.to_string())?;
            let mut line = String::new();
            output.read_line(&mut line).map_err(|e| e.to_string())?;
            if line.trim() != "commit: ok" { return Err("ref commit failed after tree move; half-moved pair needs reconciliation".into()); }
            Ok(())
        })();
        drop(input);
        let status = child.wait().map_err(|e| e.to_string())?;
        operation?;
        if !status.success() { return Err("conditional ref update failed".into()); }
        Ok(())
    })();
    match result { Ok(()) => (true, String::new(), String::new()), Err(e) => (false, String::new(), e) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Fix {
        dir: PathBuf,
        repo: PathBuf,
        root: PathBuf,
        env: Vec<(String, String)>,
        events: Arc<Mutex<Vec<(Sev, String)>>>,
    }

    fn env() -> Vec<(String, String)> {
        [("GIT_AUTHOR_NAME", "t"), ("GIT_AUTHOR_EMAIL", "t@t"), ("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@t"), ("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_GLOBAL", "/dev/null")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    impl Fix {
        fn new(name: &str) -> Fix {
            static N: AtomicU64 = AtomicU64::new(0);
            // a directory of its own, made here and never taken over: one left by an earlier
            // process of the same pid stays its own (a fixture that removed what it found could
            // remove another's repository under its reads)
            let dir = loop {
                let dir = std::env::temp_dir().join(format!("devhub-lanes-{name}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
                match std::fs::create_dir(&dir) {
                    Ok(()) => break dir,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("{}: {e}", dir.display()),
                }
            };
            let repo = dir.join("makepad");
            let root = dir.join("wt");
            std::fs::create_dir_all(&repo).unwrap();
            std::fs::create_dir_all(&root).unwrap();
            let f = Fix { dir, repo, root, env: env(), events: Arc::new(Mutex::new(Vec::new())) };
            f.g(&f.repo, &["init", "-q", "-b", "work"]);
            f.write(&f.repo, "a.txt", "one\ntwo\nthree\n");
            f.commit(&f.repo, "base");
            f
        }
        fn g(&self, dir: &Path, args: &[&str]) -> String {
            let (ok, out, err) = git(dir, &self.env, args);
            assert!(ok, "git {args:?}: {err}");
            out.trim().to_string()
        }
        fn write(&self, dir: &Path, f: &str, text: &str) {
            std::fs::write(dir.join(f), text).unwrap();
        }
        fn commit(&self, dir: &Path, msg: &str) -> String {
            self.g(dir, &["add", "-A"]);
            self.g(dir, &["commit", "-q", "-m", msg]);
            self.g(dir, &["rev-parse", "HEAD"])
        }
        fn lane(&self, name: &str) -> PathBuf {
            let wt = self.root.join(name);
            self.g(&self.repo, &["worktree", "add", "-q", "-b", &format!("rc-{name}"), wt.to_str().unwrap(), "work"]);
            wt
        }
        fn bot(&self) -> Arc<Lanes> {
            let ev = self.events.clone();
            Lanes::with_env("mac", self.dir.join("home"), Arc::new(move |r: crate::proto::Record| ev.lock().unwrap().push((r.sev, r.line))), self.env.clone())
        }
        fn w(&self) -> Where {
            Where { repo: self.repo.clone(), root: self.root.clone() }
        }
        fn result(&self, bot: &Lanes, branch: &str) -> Outcome {
            bot.list().into_iter().find(|l| l.branch == branch).map(|l| l.outcome).unwrap()
        }
    }

    impl Drop for Fix {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn safety_conditional_moves_keep_intervening_commits_and_index() {
        let f = Fix::new("conditional");
        let before = f.g(&f.repo, &["rev-parse", "HEAD"]);
        f.write(&f.repo, "a.txt", "bot\n");
        let bot = f.commit(&f.repo, "bot");
        f.write(&f.repo, "a.txt", "agent\n");
        let agent = f.commit(&f.repo, "agent");
        // Rollback and carry both refuse a changed HEAD without touching its tree or index.
        assert!(!move_checked(&f.repo, &f.env, &bot, &before).0);
        assert!(!move_checked(&f.repo, &f.env, &before, &bot).0);
        assert_eq!(f.g(&f.repo, &["rev-parse", "HEAD"]), agent);
        assert_eq!(std::fs::read_to_string(f.repo.join("a.txt")).unwrap(), "agent\n");
        assert!(f.g(&f.repo, &["status", "--porcelain"]).is_empty());
        assert!(move_checked(&f.repo, &f.env, &agent, &bot).0);
        assert!(f.g(&f.repo, &["status", "--porcelain"]).is_empty());
    }

    /// The merge bot's rounds over landed, dormant, dirty and up-to-date lanes read refs,
    /// worktrees, config and history in process: no round spawns git unless it merges.
    #[test]
    fn rounds_spawn_no_git() {
        let f = Fix::new("execs");
        let mut dated = f.env.clone();
        let old = format!("@{} +0000", proto::wall_ms() / 1000 - 3 * 86_400);
        dated.extend([("GIT_AUTHOR_DATE".to_string(), old.clone()), ("GIT_COMMITTER_DATE".to_string(), old)]);
        for i in 0..8 {
            let wt = f.lane(&format!("landed{i}"));
            f.write(&wt, &format!("l{i}.txt"), "landed\n");
            f.commit(&wt, "lane work");
            f.g(&f.repo, &["merge", "-q", "--no-ff", "-m", "land", &format!("rc-landed{i}")]);
        }
        for i in 0..8 {
            let wt = f.lane(&format!("dormant{i}"));
            f.write(&wt, &format!("d{i}.txt"), "old\n");
            f.g(&wt, &["add", "-A"]);
            let (ok, _, err) = git(&wt, &dated, &["commit", "-q", "-m", "old work"]);
            assert!(ok, "{err}");
        }
        for i in 0..2 {
            let wt = f.lane(&format!("dirty{i}"));
            f.write(&wt, &format!("w{i}.txt"), "mine\n");
            f.commit(&wt, "lane work");
            f.write(&wt, "a.txt", "edited\n");
        }
        f.write(&f.repo, "b.txt", "moved\n");
        f.commit(&f.repo, "work moves");
        for i in 0..2 {
            let wt = f.lane(&format!("fresh{i}"));
            f.write(&wt, &format!("f{i}.txt"), "new\n");
            f.commit(&wt, "lane work");
        }
        let bot = f.bot();
        let execs = |bot: &Lanes| {
            let before = crate::git_exec::on_this_thread();
            bot.pass(&f.w()).unwrap();
            crate::git_exec::on_this_thread() - before
        };
        let (first, idle) = (execs(&bot), execs(&bot));
        eprintln!("git execs: first round {first}, idle round {idle} (20 lanes)");
        let lanes: Vec<(String, Outcome, u64)> = bot.list().into_iter().map(|l| (l.branch, l.outcome, l.active_ms)).collect();
        for (word, n) in [("landed", 8), ("dormant", 8), ("dirty", 2), ("up-to-date", 2)] {
            assert_eq!(lanes.iter().filter(|l| l.1.word() == word).count(), n, "{lanes:?}");
        }
        assert_eq!((first, idle), (0, 0));
        // the driver git itself reads, installed without it
        let wt = f.root.join("fresh0");
        assert_eq!(f.g(&wt, &["config", "--worktree", "--get", "merge.ci-proof.name"]), "ci.toml proofs");
        // work moves: only the lanes that take it spawn git (the merge), the rest read nothing new
        f.write(&f.repo, "c.txt", "again\n");
        f.commit(&f.repo, "work moves again");
        let moved = execs(&bot);
        assert!(matches!(f.result(&bot, "rc-fresh0"), Outcome::Merged(_)) && matches!(f.result(&bot, "rc-landed0"), Outcome::Landed));
        assert_eq!((execs(&bot), f.result(&bot, "rc-dirty0").word()), (0, "dirty"), "after {moved} for two merges");
    }

    #[test]
    fn a_lane_whose_commits_did_not_read_is_read_again_not_called_dormant() {
        let f = Fix::new("unread");
        let wt = f.lane("a");
        f.write(&wt, "a1.txt", "new\n");
        let head = f.commit(&wt, "lane work");
        // its commit's loose file away for one round: its own commits do not read
        let loose = f.repo.join(".git").join("objects").join(&head[..2]).join(&head[2..]);
        let aside = loose.with_extension("aside");
        std::fs::rename(&loose, &aside).unwrap();
        let bot = f.bot();
        bot.pass(&f.w()).unwrap();
        assert!(matches!(f.result(&bot, "rc-a"), Outcome::Failed(_)), "{:?}", bot.list());
        std::fs::rename(&aside, &loose).unwrap();
        bot.pass(&f.w()).unwrap();
        assert_eq!(f.result(&bot, "rc-a"), Outcome::UpToDate, "{:?}", bot.list());
    }

    #[test]
    fn a_lane_off_a_retired_chain_is_carried_over_without_its_history() {
        let f = Fix::new("retired");
        f.write(&f.repo, "old.txt", "old chain\n");
        let old_tip = f.commit(&f.repo, "on the old chain");
        let wt = f.lane("a");
        f.write(&wt, "lane.txt", "lane\n");
        let lane_tip = f.commit(&wt, "lane work");
        // work moves onto a squashed tip with the same tree, and the old chain is kept aside
        let tree = f.g(&f.repo, &["rev-parse", "HEAD^{tree}"]);
        let squashed = f.g(&f.repo, &["commit-tree", &tree, "-m", "squashed"]);
        f.g(&f.repo, &["update-ref", "refs/heads/work-old-1", &old_tip]);
        f.g(&f.repo, &["update-ref", "refs/heads/work", &squashed]);
        let bot = f.bot();
        bot.pass(&f.w()).unwrap();
        let Outcome::Merged(carried) = f.result(&bot, "rc-a") else { panic!("{:?}", bot.list()) };
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), carried);
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD^"]), squashed);
        assert!(wt.join("lane.txt").exists() && wt.join("old.txt").exists());
        assert_eq!(f.g(&wt, &["status", "--porcelain"]), "");
        let (is_old, _, _) = git(&wt, &[], &["merge-base", "--is-ancestor", &lane_tip, "HEAD"]);
        assert!(!is_old);
    }

    #[test]
    fn a_locked_worktree_waits_a_round_before_it_warns() {
        let f = Fix::new("locked");
        let wt = f.lane("a");
        f.write(&wt, "lane.txt", "lane\n");
        f.commit(&wt, "lane work");
        f.write(&f.repo, "b.txt", "landed\n");
        f.commit(&f.repo, "landed");
        let lock = PathBuf::from(f.g(&wt, &["rev-parse", "--absolute-git-dir"])).join("index.lock");
        std::fs::write(&lock, "").unwrap();
        let bot = f.bot();
        let warns = || f.events.lock().unwrap().iter().filter(|(sev, _)| *sev == Sev::Warn).count();
        bot.pass(&f.w()).unwrap();
        assert!(matches!(f.result(&bot, "rc-a"), Outcome::Waiting(w) if w.starts_with(LOCKED)), "{:?}", bot.list());
        assert_eq!(warns(), 0, "one round under a lane's own git is no warning");
        bot.pass(&f.w()).unwrap();
        assert!(matches!(f.result(&bot, "rc-a"), Outcome::Failed(w) if w.contains("index.lock")), "{:?}", bot.list());
        assert_eq!(warns(), 1, "a second round locked warns");
        bot.pass(&f.w()).unwrap();
        assert_eq!(warns(), 1, "and says it once");
        std::fs::remove_file(&lock).unwrap();
        bot.pass(&f.w()).unwrap();
        assert!(matches!(f.result(&bot, "rc-a"), Outcome::Merged(_)), "{:?}", bot.list());
    }

    #[test]
    fn a_clean_lane_gets_the_tip_merged_in() {
        let f = Fix::new("clean");
        let wt = f.lane("a");
        f.write(&wt, "lane.txt", "lane\n");
        let lane_tip = f.commit(&wt, "lane work");
        // work moves (an unrelated file)
        f.write(&f.repo, "b.txt", "landed\n");
        let work = f.commit(&f.repo, "landed");
        let bot = f.bot();
        let changed = bot.pass(&f.w()).unwrap();
        assert_eq!(changed.len(), 1);
        let Outcome::Merged(m) = f.result(&bot, "rc-a") else { panic!("{:?}", bot.list()) };
        // the worktree is at the merge, with both parents and the message
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), m);
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD^1"]), lane_tip);
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD^2"]), work);
        assert_eq!(f.g(&wt, &["log", "-1", "--format=%s"]), format!("Merge work ({}) into rc-a", &work[..10]));
        assert!(wt.join("b.txt").is_file());
        assert_eq!(f.g(&wt, &["status", "--porcelain"]), "");
        // the next round has nothing to do and says nothing
        let n = f.events.lock().unwrap().len();
        assert!(bot.pass(&f.w()).unwrap().is_empty());
        assert_eq!(f.events.lock().unwrap().len(), n);
        // state survives a master restart
        let again = f.bot();
        assert_eq!(f.result(&again, "rc-a"), Outcome::Merged(m));
    }

    /// Both sides add one dependency in places a line merge keeps apart: the merged manifest has
    /// the key twice, so the merge is a conflict naming file, line and key, and nothing is merged.
    #[test]
    fn a_merge_whose_manifest_does_not_parse_is_a_conflict() {
        let f = Fix::new("manifest");
        let base = "[package]\nname = \"x\"\n\n[dev-dependencies]\na = \"1\"\nb = \"1\"\nc = \"1\"\nd = \"1\"\ne = \"1\"\n";
        f.write(&f.repo, "Cargo.toml", base);
        f.commit(&f.repo, "manifest");
        let wt = f.lane("m");
        f.write(&wt, "Cargo.toml", &base.replace("a = \"1\"\n", "a = \"1\"\ndup = \"1\"\n"));
        let lane_tip = f.commit(&wt, "lane adds dup");
        f.write(&f.repo, "Cargo.toml", &format!("{base}dup = \"1\"\n"));
        f.commit(&f.repo, "work adds dup");
        let bot = f.bot();
        bot.pass(&f.w()).unwrap();
        let got = f.result(&bot, "rc-m");
        assert!(matches!(&got, Outcome::Conflict(files) if files.len() == 1 && files[0].starts_with("Cargo.toml:11: duplicate key `dup`")), "{got:?}");
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), lane_tip, "nothing was merged");
        let ev = f.events.lock().unwrap().clone();
        assert!(ev.iter().any(|(s, l)| *s == Sev::Warn && l.contains("rc-m") && l.contains("Cargo.toml:11")), "{ev:?}");
    }

    #[test]
    fn a_conflict_touches_nothing_and_notifies() {
        let f = Fix::new("conflict");
        let wt = f.lane("c");
        f.write(&wt, "a.txt", "one\nLANE\nthree\n");
        let lane_tip = f.commit(&wt, "lane edit");
        f.write(&f.repo, "a.txt", "one\nWORK\nthree\n");
        f.commit(&f.repo, "work edit");
        let bot = f.bot();
        bot.pass(&f.w()).unwrap();
        assert_eq!(f.result(&bot, "rc-c"), Outcome::Conflict(vec!["a.txt".into()]));
        // the worktree is exactly as it was: same commit, clean, no merge in progress
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), lane_tip);
        assert_eq!(f.g(&wt, &["status", "--porcelain"]), "");
        let mh = f.g(&wt, &["rev-parse", "--git-path", "MERGE_HEAD"]);
        assert!(!wt.join(mh).exists());
        let ev = f.events.lock().unwrap().clone();
        assert!(ev.iter().any(|(s, l)| *s == Sev::Warn && l.contains("rc-c") && l.contains("a.txt") && l.contains(&lane_tip[..10])), "{ev:?}");
        // not retried (nor re-announced) until the branch or the tip moves
        assert!(bot.pass(&f.w()).unwrap().is_empty());
        assert_eq!(f.events.lock().unwrap().len(), ev.len());
        // the same conflict against a newer tip is not said again
        f.write(&f.repo, "b.txt", "landed\n");
        f.commit(&f.repo, "unrelated landing");
        bot.pass(&f.w()).unwrap();
        assert_eq!(f.result(&bot, "rc-c"), Outcome::Conflict(vec!["a.txt".into()]));
        assert_eq!(f.events.lock().unwrap().len(), ev.len());
        // the lane resolves by hand: its merge holds work, the bot sees it up to date
        f.g(&wt, &["merge", "-q", "work", "-X", "ours", "-m", "resolve"]);
        bot.pass(&f.w()).unwrap();
        assert_eq!(f.result(&bot, "rc-c"), Outcome::UpToDate);
    }

    /// A lane whose own commits do not read fails the round, said as a warning, and is never called
    /// dormant for it: a lane listed dormant is one the user may drop (a read error taken for "no
    /// commit of its own" once listed fresh lanes as dormant).
    #[test]
    fn a_lane_whose_commits_do_not_read_fails_and_is_never_dormant() {
        let f = Fix::new("unread");
        let wt = f.lane("x");
        f.write(&wt, "x1.txt", "one\n");
        let first = f.commit(&wt, "lane work");
        f.write(&wt, "x2.txt", "two\n");
        f.commit(&wt, "more lane work");
        std::fs::remove_file(f.repo.join(".git/objects").join(&first[..2]).join(&first[2..])).unwrap();
        let bot = f.bot();
        bot.pass(&f.w()).unwrap();
        match f.result(&bot, "rc-x") {
            Outcome::Failed(why) => assert!(why.contains("its own commits do not read (rc-x at "), "{why}"),
            o => panic!("a lane that does not read: {o:?}"),
        }
        let ev = f.events.lock().unwrap().clone();
        assert!(ev.iter().any(|(s, l)| *s == Sev::Warn && l.contains("rc-x") && l.contains("do not read")), "{ev:?}");
    }

    #[test]
    fn a_dormant_lane_is_left_alone_until_used_again() {
        let f = Fix::new("dormant");
        let wt = f.lane("z");
        f.write(&wt, "lane.txt", "lane\n");
        let old = (proto::wall_ms() / 1000 - 3 * 86_400).to_string();
        let mut aged = f.env.clone();
        aged.extend([("GIT_COMMITTER_DATE".to_string(), format!("@{old} +0000")), ("GIT_AUTHOR_DATE".to_string(), format!("@{old} +0000"))]);
        git(&wt, &aged, &["add", "-A"]);
        git(&wt, &aged, &["commit", "-q", "-m", "old lane work"]);
        let head = f.g(&wt, &["rev-parse", "HEAD"]);
        f.write(&f.repo, "b.txt", "landed\n");
        f.commit(&f.repo, "landed");
        let bot = f.bot();
        bot.pass(&f.w()).unwrap();
        assert_eq!(f.result(&bot, "rc-z"), Outcome::Dormant(1));
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), head, "no merge into a dormant lane");
        let n = f.events.lock().unwrap().len();
        f.write(&f.repo, "c.txt", "again\n");
        f.commit(&f.repo, "another landing");
        bot.pass(&f.w()).unwrap();
        assert_eq!(f.events.lock().unwrap().len(), n, "said once");
        // a fresh commit wakes it: merged at once
        f.write(&wt, "lane2.txt", "back\n");
        f.commit(&wt, "back at it");
        bot.pass(&f.w()).unwrap();
        assert!(matches!(f.result(&bot, "rc-z"), Outcome::Merged(_)), "{:?}", bot.list());
    }

    #[test]
    fn a_dirty_worktree_is_skipped_until_clean() {
        let f = Fix::new("dirty");
        let wt = f.lane("d");
        f.write(&wt, "lane.txt", "lane\n");
        f.commit(&wt, "lane work");
        f.write(&f.repo, "b.txt", "landed\n");
        f.commit(&f.repo, "landed");
        // the lane is editing a tracked file
        f.write(&wt, "a.txt", "one\ntwo\nthree\nediting\n");
        let head = f.g(&wt, &["rev-parse", "HEAD"]);
        let bot = f.bot();
        bot.pass(&f.w()).unwrap();
        assert!(matches!(f.result(&bot, "rc-d"), Outcome::Dirty(w) if w.contains("a.txt")));
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), head);
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "one\ntwo\nthree\nediting\n");
        // untracked files alone do not count as dirty: after the lane commits, the next round merges
        f.commit(&wt, "lane commit");
        f.write(&wt, "scratch.log", "x\n");
        bot.pass(&f.w()).unwrap();
        assert!(matches!(f.result(&bot, "rc-d"), Outcome::Merged(_)), "{:?}", bot.list());
        assert!(wt.join("scratch.log").is_file());
    }

    #[test]
    fn a_quiet_dirty_lane_is_not_read_again() {
        let f = Fix::new("quiet");
        let wt = f.lane("q");
        f.write(&wt, "lane.txt", "lane\n");
        f.commit(&wt, "lane work");
        f.write(&f.repo, "b.txt", "landed\n");
        f.commit(&f.repo, "landed");
        f.write(&wt, "a.txt", "editing\n");
        let m = crate::monitor::Monitor::start(&[f.root.clone()]);
        assert!(m.watching(), "{:?}", m.error);
        let m2 = m.clone();
        let bot = Lanes::with_watch(f.bot(), Box::new(move || Some(m2.clone())));
        let reads = |b: &Lanes| (b.reads.load(Ordering::Relaxed), b.spared.load(Ordering::Relaxed));
        bot.pass(&f.w()).unwrap();
        assert!(matches!(f.result(&bot, "rc-q"), Outcome::Dirty(w) if w.contains("a.txt")));
        let first = reads(&bot);
        // nothing moved: the round keeps its answer without reading the worktree
        bot.pass(&f.w()).unwrap();
        assert!(matches!(f.result(&bot, "rc-q"), Outcome::Dirty(_)));
        assert_eq!(reads(&bot), (first.0, first.1 + 1));
        // the edit undone is heard: the next round reads it again and merges
        f.write(&wt, "a.txt", "one\ntwo\nthree\n");
        for _ in 0..50 {
            bot.pass(&f.w()).unwrap();
            if matches!(f.result(&bot, "rc-q"), Outcome::Merged(_)) { break; }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(matches!(f.result(&bot, "rc-q"), Outcome::Merged(_)), "{:?}", bot.list());
        assert!(reads(&bot).0 > first.0);
    }

    #[test]
    fn held_branches_and_landed_ones_are_skipped() {
        let f = Fix::new("held");
        let wt = f.lane("h");
        f.write(&wt, "lane.txt", "lane\n");
        let lane_tip = f.commit(&wt, "lane work");
        let landed = f.lane("l");
        f.write(&f.repo, "b.txt", "landed\n");
        f.commit(&f.repo, "landed");
        // a worktree outside the lanes root and a non-rc branch are not lanes
        let other = f.dir.join("elsewhere");
        f.g(&f.repo, &["worktree", "add", "-q", "-b", "rc-out", other.to_str().unwrap(), "work~1"]);
        f.g(&f.repo, &["worktree", "add", "-q", "-b", "feature", f.root.join("feature").to_str().unwrap(), "work~1"]);
        let bot = f.bot();
        bot.hold("rc-h", "needs a viewer rebuild").unwrap();
        bot.pass(&f.w()).unwrap();
        assert_eq!(f.result(&bot, "rc-h"), Outcome::Held("needs a viewer rebuild".into()));
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), lane_tip);
        assert_eq!(f.result(&bot, "rc-l"), Outcome::Landed);
        let _ = landed;
        let names: Vec<String> = bot.list().into_iter().map(|l| l.branch).collect();
        assert_eq!(names, vec!["rc-h".to_string(), "rc-l".to_string()]);
        // held survives a restart; unhold merges at once
        let bot = f.bot();
        assert_eq!(bot.held(), vec![("rc-h".to_string(), "needs a viewer rebuild".to_string())]);
        bot.unhold("rc-h").unwrap();
        bot.pass(&f.w()).unwrap();
        assert!(matches!(f.result(&bot, "rc-h"), Outcome::Merged(_)));
        let mut out = Vec::new();
        bot.serve("lanes list", &mut out);
        assert!(out.iter().any(|l| l.contains("\"branch\":\"rc-h\"") && l.contains("\"result\":\"merged\"")), "{out:?}");
        assert!(Lane::parse(&out[0]).is_some());
    }

    /// A landed lane follows the tip by fast-forwards: no merge commit (it never looks pending),
    /// its uncommitted files kept. One the tip changes stops it, said in its result, and no git
    /// tries it again while nothing moved; undone, it moves on.
    #[test]
    fn a_landed_lane_fast_forwards_to_the_tip_around_its_uncommitted_files() {
        let f = Fix::new("follow");
        let wt = f.lane("l");
        let m = crate::monitor::Monitor::start(&[f.root.clone()]);
        assert!(m.watching(), "{:?}", m.error);
        let m2 = m.clone();
        let bot = Lanes::with_watch(f.bot(), Box::new(move || Some(m2.clone())));
        // the lane worked (the bot saw its commit) and landed; work moved on
        f.write(&wt, "lane.txt", "lane\n");
        f.commit(&wt, "lane work");
        bot.pass(&f.w()).unwrap();
        f.g(&f.repo, &["merge", "-q", "--no-ff", "-m", "land", "rc-l"]);
        f.write(&f.repo, "b.txt", "after\n");
        let tip = f.commit(&f.repo, "work moves");
        // an edit the tip does not touch, and an untracked file
        f.write(&wt, "lane.txt", "more\n");
        f.write(&wt, "scratch.log", "x\n");
        bot.pass(&f.w()).unwrap();
        assert_eq!(f.result(&bot, "rc-l"), Outcome::Landed, "{:?}", bot.list());
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), tip, "fast-forwarded, no merge commit");
        assert_eq!(std::fs::read_to_string(wt.join("lane.txt")).unwrap(), "more\n", "its edit kept");
        assert!(wt.join("scratch.log").is_file() && wt.join("b.txt").is_file());
        // the tip changes a file the lane edits: it stays, and says which
        f.write(&f.repo, "a.txt", "tip\n");
        let next = f.commit(&f.repo, "work changes a.txt");
        f.write(&wt, "a.txt", "editing\n");
        bot.pass(&f.w()).unwrap();
        assert!(matches!(f.result(&bot, "rc-l"), Outcome::Dirty(w) if w.contains("a.txt") && w.contains("not fast-forwarded")), "{:?}", bot.list());
        assert_eq!((f.g(&wt, &["rev-parse", "HEAD"]), std::fs::read_to_string(wt.join("a.txt")).unwrap()), (tip.clone(), "editing\n".to_string()), "refused untouched");
        let execs = crate::git_exec::on_this_thread();
        bot.pass(&f.w()).unwrap();
        assert_eq!(crate::git_exec::on_this_thread(), execs, "a refused fast-forward is not tried again while nothing moved");
        assert!(matches!(f.result(&bot, "rc-l"), Outcome::Dirty(_)));
        // the edit undone is heard: the next round moves it
        f.write(&wt, "a.txt", "one\ntwo\nthree\n");
        for _ in 0..50 {
            bot.pass(&f.w()).unwrap();
            if f.g(&wt, &["rev-parse", "HEAD"]) == next { break; }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!((f.g(&wt, &["rev-parse", "HEAD"]), f.result(&bot, "rc-l")), (next.clone(), Outcome::Landed), "{:?}", bot.list());
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "tip\n");
        // its new work lands from a side branch after the bot merged the tip into the lane: the
        // lane holds only that merge beyond the tip, and moves to the tip as it moves on, no merge
        // commit (both halves of a lane said "landed" behind their tips and stayed, 11-21)
        f.write(&wt, "side.txt", "side\n");
        let side = f.commit(&wt, "lane work landed from a side branch");
        f.write(&f.repo, "c.txt", "c\n");
        f.commit(&f.repo, "work moves again");
        bot.pass(&f.w()).unwrap();
        assert!(matches!(f.result(&bot, "rc-l"), Outcome::Merged(_)), "{:?}", bot.list());
        f.g(&f.repo, &["merge", "-q", "--no-ff", "-m", "land side", &side]);
        f.write(&f.repo, "d.txt", "d\n");
        let tip = f.commit(&f.repo, "work moves on");
        bot.pass(&f.w()).unwrap();
        assert_eq!((f.g(&wt, &["rev-parse", "HEAD"]), f.result(&bot, "rc-l")), (tip, Outcome::Landed), "{:?}", bot.list());
        assert!(wt.join("d.txt").is_file() && wt.join("side.txt").is_file() && wt.join("scratch.log").is_file());
    }

    #[test]
    fn the_commercial_half_merges_main() {
        let f = Fix::new("comm");
        let c = f.repo.join("apps").join("commercial");
        std::fs::create_dir_all(&c).unwrap();
        f.g(&c, &["init", "-q", "-b", "main"]);
        f.write(&c, "s.txt", "stage\n");
        f.commit(&c, "c base");
        let cw = f.root.join("x").join("apps").join("commercial");
        f.g(&c, &["worktree", "add", "-q", "-b", "rc-x", cw.to_str().unwrap(), "main"]);
        f.write(&cw, "lane.txt", "x\n");
        f.commit(&cw, "lane");
        f.write(&c, "t.txt", "main moved\n");
        let main = f.commit(&c, "main moved");
        let bot = f.bot();
        bot.pass(&f.w()).unwrap();
        let l = bot.list().into_iter().find(|l| l.repo == "commercial").unwrap();
        assert!(matches!(l.outcome, Outcome::Merged(_)));
        assert_eq!(f.g(&cw, &["log", "-1", "--format=%s"]), format!("Merge main ({}) into rc-x", &main[..10]));
    }

    /// A lane with its nested commercial half (`<lane>/apps/commercial` on rc-<name> from main).
    fn paired(f: &Fix, name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let c = f.repo.join("apps").join("commercial");
        if !c.join(".git").exists() {
            std::fs::create_dir_all(&c).unwrap();
            f.g(&c, &["init", "-q", "-b", "main"]);
            f.write(&c, "s.txt", "one\ntwo\n");
            f.commit(&c, "c base");
            f.write(&f.repo, ".gitignore", "apps/commercial/\n");
            f.commit(&f.repo, "ignore the nested repo");
        }
        let wt = f.lane(name);
        let cw = wt.join("apps").join("commercial");
        f.g(&c, &["worktree", "add", "-q", "-b", &format!("rc-{name}"), cw.to_str().unwrap(), "main"]);
        (c, wt, cw)
    }

    fn half(bot: &Lanes, repo: &str, branch: &str) -> Outcome {
        bot.list().into_iter().find(|l| l.repo == repo && l.branch == branch).map(|l| l.outcome).unwrap()
    }

    #[test]
    fn a_pair_merges_both_halves_or_neither() {
        let f = Fix::new("pair");
        let (c, wt, cw) = paired(&f, "p");
        // and a third half (`lane new --with`, Fab's makepad/apps, 11-22): a nested repository the
        // checkout follows on its own branch, one unit with the other two
        let x = f.repo.join("apps").join("extra");
        f.write(&f.repo, ".gitignore", "apps/commercial/\napps/extra/\napps/idle/\napps/apps/\n");
        f.commit(&f.repo, "ignore the other nested repos");
        // and one no lane changes: not followed, its hooks and maintenance as they were; a public
        // one (apps) with no lane is, its private check's hooks in place
        let public = f.repo.join("apps").join("apps");
        std::fs::create_dir_all(&public).unwrap();
        f.g(&public, &["init", "-q", "-b", "main"]);
        f.write(&public, "p.txt", "p\n");
        f.commit(&public, "public base");
        let idle = f.repo.join("apps").join("idle");
        std::fs::create_dir_all(&idle).unwrap();
        f.g(&idle, &["init", "-q", "-b", "main"]);
        f.write(&idle, "i.txt", "i\n");
        f.commit(&idle, "idle base");
        std::fs::create_dir_all(&x).unwrap();
        f.g(&x, &["init", "-q", "-b", "side"]);
        f.write(&x, "x.txt", "x\n");
        f.commit(&x, "x base");
        let xw = wt.join("apps").join("extra");
        f.g(&x, &["worktree", "add", "-q", "-b", "rc-p", xw.to_str().unwrap(), "side"]);
        f.write(&xw, "lane.txt", "lane\n");
        let x_tip = f.commit(&xw, "lane extra work");
        f.write(&x, "y.txt", "side moves\n");
        f.commit(&x, "side moves");
        f.write(&wt, "lane.txt", "lane\n");
        let mk_tip = f.commit(&wt, "lane work");
        f.write(&cw, "s.txt", "one\nLANE\n");
        let c_tip = f.commit(&cw, "lane commercial edit");
        // work moves cleanly, main conflicts with the lane's commercial half
        f.write(&f.repo, "b.txt", "landed\n");
        f.commit(&f.repo, "landed");
        f.write(&c, "s.txt", "one\nMAIN\n");
        f.commit(&c, "main edit");
        let bot = f.bot();
        bot.pass(&f.w()).unwrap();
        assert!(matches!(half(&bot, "commercial", "rc-p"), Outcome::Conflict(_)), "{:?}", bot.list());
        assert!(matches!(half(&bot, "makepad", "rc-p"), Outcome::Waiting(w) if w.contains("commercial half conflict")), "{:?}", bot.list());
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), mk_tip, "the makepad half must not move alone");
        assert_eq!(f.g(&cw, &["rev-parse", "HEAD"]), c_tip);
        assert!(matches!(half(&bot, "extra", "rc-p"), Outcome::Waiting(w) if w.contains("commercial half conflict")), "{:?}", bot.list());
        assert_eq!(f.g(&xw, &["rev-parse", "HEAD"]), x_tip, "nor the third");
        assert!(!idle.join(".git/hooks/commit-msg").exists() && !std::fs::read_to_string(idle.join(".git/config")).unwrap().contains("maintenance"), "a nested repository no lane changes is not followed");
        let hook = |h: &str| std::fs::read_to_string(public.join(".git/hooks").join(h)).unwrap_or_default();
        assert!(hook("pre-commit").contains("installed by devhub") && hook("pre-push").contains("installed by devhub") && !hook("commit-msg").is_empty(), "a public one with no lane is followed, its hooks in place");
        // the lane resolves its commercial half: both merge in the next round
        f.g(&cw, &["merge", "-q", "main", "-X", "ours", "-m", "resolve"]);
        f.write(&c, "t.txt", "main again\n");
        f.commit(&c, "main moves again");
        bot.pass(&f.w()).unwrap();
        assert!(matches!(half(&bot, "makepad", "rc-p"), Outcome::Merged(_)), "{:?}", bot.list());
        assert!(matches!(half(&bot, "commercial", "rc-p"), Outcome::Merged(_)), "{:?}", bot.list());
        assert!(matches!(half(&bot, "extra", "rc-p"), Outcome::Merged(_)), "{:?}", bot.list());
        assert!(wt.join("b.txt").is_file() && cw.join("t.txt").is_file() && xw.join("y.txt").is_file(), "each half took its own tip");
        let extra = bot.list().into_iter().find(|l| l.repo == "extra").unwrap();
        assert_eq!(extra.onto, "side");
        assert!(x.join(".git/hooks/commit-msg").is_file() && !x.join(".git/hooks/pre-commit").exists() && !x.join(".git/hooks/pre-push").exists(), "a private repository keeps the message check alone");
        assert_eq!(Lane::parse(&extra.to_json()), Some(extra.clone()), "its record reads back");
        assert!(f.events.lock().unwrap().iter().any(|(_, l)| l.starts_with("lanes: merged side (") && l.contains("into rc-p (extra)")), "{:?}", f.events.lock().unwrap());
        assert_eq!(Lane::parse(r#"{"branch":"rc-o","repo":"commercial","worktree":"/w","tip":"a","base":"b","result":"up-to-date"}"#).map(|l| l.onto).as_deref(), Some("main"), "an older record's commercial half merges main");
    }

    #[test]
    fn a_round_merges_work_and_main_as_one_landed_pair() {
        let f = Fix::new("tips");
        let (c, wt, cw) = paired(&f, "t");
        f.write(&wt, "lane.txt", "lane\n");
        f.commit(&wt, "lane work");
        f.write(&cw, "lane.txt", "commercial lane\n");
        f.commit(&cw, "commercial lane work");
        // a two-repo landing under the land queue's lock: work has moved, main moves next
        let lock = f.repo.join(".git").join("land-ff.lock");
        std::fs::create_dir(&lock).unwrap();
        f.write(&f.repo, "b.txt", "landed\n");
        let work = f.commit(&f.repo, "the landing's makepad half");
        let landing = std::thread::spawn({
            let (c, lock, env) = (c.clone(), lock.clone(), f.env.clone());
            move || {
                std::thread::sleep(Duration::from_millis(150));
                std::fs::write(c.join("t.txt"), "landed\n").unwrap();
                for args in [&["add", "-A"][..], &["commit", "-q", "-m", "the landing's commercial half"]] {
                    assert!(git(&c, &env, args).0, "git {args:?}");
                }
                let main = git(&c, &env, &["rev-parse", "HEAD"]).1.trim().to_string();
                std::fs::remove_dir(&lock).unwrap();
                main
            }
        });
        let bot = f.bot();
        bot.pass(&f.w()).unwrap();
        let main = landing.join().unwrap();
        assert!(!lock.exists(), "the round releases the lock it took");
        for (repo, dir, tip) in [("makepad", &wt, &work), ("commercial", &cw, &main)] {
            assert!(matches!(half(&bot, repo, "rc-t"), Outcome::Merged(_)), "{:?}", bot.list());
            assert!(git(dir, &f.env, &["merge-base", "--is-ancestor", tip, "HEAD"]).0, "the {repo} half holds the landing: both halves merged the pair the landing left, neither one from before it");
        }
    }

    #[test]
    fn an_asked_merge_moves_both_halves_of_a_busy_lane_or_neither() {
        let f = Fix::new("asked-pair");
        let (c, wt, cw) = paired(&f, "asked");
        f.write(&wt, "lane.txt", "lane\n");
        let mk_tip = f.commit(&wt, "lane work");
        f.write(&cw, "lane.txt", "commercial lane\n");
        let c_tip = f.commit(&cw, "commercial lane work");
        let other = f.lane("other");
        f.write(&other, "other.txt", "other lane\n");
        let other_tip = f.commit(&other, "other lane work");
        f.write(&wt, "lane.txt", "uncommitted lane work\n");
        f.write(&f.repo, "b.txt", "work moved\n");
        let work = f.commit(&f.repo, "work moves");
        f.write(&c, "t.txt", "main moved\n");
        let main = f.commit(&c, "main moves");
        let bot = Lanes::with_busy(f.bot(), Box::new(|_| Some("job J7 runs at this worktree".into())));
        bot.pass(&f.w()).unwrap();
        assert!(matches!(half(&bot, "makepad", "rc-asked"), Outcome::Waiting(w) if w.contains("J7")), "the bot must wait for the busy makepad half");
        assert!(matches!(half(&bot, "commercial", "rc-asked"), Outcome::Waiting(w) if w.contains("J7")), "the bot must wait for the busy commercial half");
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), mk_tip, "the bot must not move the busy makepad half");
        assert_eq!(f.g(&cw, &["rev-parse", "HEAD"]), c_tip, "the bot must not move the busy commercial half");
        let other_record = bot.list().into_iter().find(|l| l.branch == "rc-other").unwrap();
        let events_before = f.events.lock().unwrap().len();

        let merged = bot.merge_now(&f.w(), "rc-asked").unwrap();
        assert_eq!(merged.len(), 2, "an asked merge must return both halves");
        assert!(merged.iter().all(|l| l.branch == "rc-asked" && matches!(l.outcome, Outcome::Merged(_))), "both requested halves must merge despite the busy veto: {merged:?}");
        assert_eq!(f.g(&wt, &["merge-base", &work, "HEAD"]), work, "the makepad half must hold work's tip");
        assert_eq!(f.g(&cw, &["merge-base", &main, "HEAD"]), main, "the commercial half must hold main's tip");
        assert_eq!(std::fs::read_to_string(wt.join("lane.txt")).unwrap(), "uncommitted lane work\n", "an unrelated uncommitted edit must survive the merges");
        assert_eq!(f.g(&other, &["rev-parse", "HEAD"]), other_tip, "an asked merge must not move another lane");
        assert_eq!(bot.list().into_iter().find(|l| l.branch == "rc-other"), Some(other_record), "a restricted round must keep the other lane's record");
        assert_eq!(f.events.lock().unwrap().len(), events_before + 2, "the asked merge must publish each half's changed outcome");
        assert!(merged.iter().all(|l| half(&bot, &l.repo, &l.branch) == l.outcome), "the bot's state must record the asked merge's outcomes");
        let again = bot.merge_now(&f.w(), "rc-asked").unwrap();
        assert_eq!(again.len(), 2, "an unchanged result must still return both halves");
        assert!(again.iter().zip(&merged).all(|(a, b)| a.tip == b.tip && a.outcome == b.outcome), "a repeated asked merge must report the settled pair");

        // A refused second move must roll back the first, keeping all uncommitted work.
        let mk_head = f.g(&wt, &["rev-parse", "HEAD"]);
        let c_head = f.g(&cw, &["rev-parse", "HEAD"]);
        f.write(&f.repo, "b.txt", "work moved again\n");
        f.commit(&f.repo, "work moves again");
        f.write(&c, "t.txt", "main moved again\n");
        f.commit(&c, "main moves again");
        f.write(&cw, "t.txt", "uncommitted overlap\n");
        bot.merge_now(&f.w(), "rc-asked").unwrap();
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), mk_head, "a refused commercial move must roll back the makepad half");
        assert_eq!(f.g(&cw, &["rev-parse", "HEAD"]), c_head, "a refused commercial move must keep its HEAD");
        assert!(matches!(half(&bot, "commercial", "rc-asked"), Outcome::Dirty(w) if w.contains("t.txt")), "the refusal must name the uncommitted file it would overwrite");
        assert_eq!(std::fs::read_to_string(cw.join("t.txt")).unwrap(), "uncommitted overlap\n", "a refused move must keep the overlapping edit");
        assert_eq!(std::fs::read_to_string(wt.join("lane.txt")).unwrap(), "uncommitted lane work\n", "rollback must keep the unrelated edit in the first half");

        // A conflict in the computed commercial merge must stop both moves before either starts.
        f.write(&cw, "t.txt", "main moved\n");
        f.write(&cw, "s.txt", "one\nLANE\n");
        let c_head = f.commit(&cw, "lane commercial edit");
        f.write(&c, "s.txt", "one\nMAIN\n");
        f.commit(&c, "conflicting main edit");
        let conflicted = bot.merge_now(&f.w(), "rc-asked").unwrap();
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), mk_head, "a commercial conflict must not move the makepad half");
        assert_eq!(f.g(&cw, &["rev-parse", "HEAD"]), c_head, "a commercial conflict must not move the commercial half");
        assert!(conflicted.iter().any(|l| l.repo == "commercial" && matches!(&l.outcome, Outcome::Conflict(files) if files.iter().any(|f| f == "s.txt"))), "the commercial outcome must name the conflicting file: {conflicted:?}");
        assert!(matches!(half(&bot, "makepad", "rc-asked"), Outcome::Waiting(w) if w.contains("commercial half conflict")), "the bot must record why the makepad half waited");
        assert_eq!(bot.merge_now(&f.w(), "rc-unknown").unwrap_err(), "no lane worktree is on rc-unknown", "an unknown branch must return the missing-worktree error");
    }

    #[test]
    fn a_dirty_half_or_a_running_job_keeps_the_whole_pair() {
        let f = Fix::new("pairdirty");
        let (c, wt, cw) = paired(&f, "q");
        f.write(&wt, "lane.txt", "lane\n");
        let mk_tip = f.commit(&wt, "lane work");
        f.write(&f.repo, "b.txt", "landed\n");
        f.commit(&f.repo, "landed");
        f.write(&c, "t.txt", "main moved\n");
        f.commit(&c, "main moved");
        // the commercial half is being edited: the makepad half waits too
        f.write(&cw, "s.txt", "one\ntwo\nediting\n");
        let bot = f.bot();
        bot.pass(&f.w()).unwrap();
        assert!(matches!(half(&bot, "makepad", "rc-q"), Outcome::Dirty(w) if w.contains("commercial half")), "{:?}", bot.list());
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), mk_tip);
        f.commit(&cw, "commercial commit");
        // a job of the lane runs at its worktree: nothing moves under it
        let at = wt.clone();
        let bot = Lanes::with_busy(f.bot(), Box::new(move |p: &Path| (p == at).then(|| "job J7 runs at this worktree".to_string())));
        bot.pass(&f.w()).unwrap();
        assert!(matches!(half(&bot, "makepad", "rc-q"), Outcome::Waiting(w) if w.contains("J7")), "{:?}", bot.list());
        assert!(matches!(half(&bot, "commercial", "rc-q"), Outcome::Waiting(_)));
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), mk_tip);
        // the job ended: both merge
        let bot = f.bot();
        bot.pass(&f.w()).unwrap();
        assert!(matches!(half(&bot, "makepad", "rc-q"), Outcome::Merged(_)) && matches!(half(&bot, "commercial", "rc-q"), Outcome::Merged(_)), "{:?}", bot.list());
    }

    #[test]
    fn a_half_with_nothing_of_its_own_follows_the_tip_while_the_other_holds_work() {
        let f = Fix::new("follow");
        let (c, wt, cw) = paired(&f, "s");
        // the makepad half has no commits of its own; the commercial half has unlanded work
        f.write(&cw, "dmx.txt", "wip\n");
        let c_tip = f.commit(&cw, "Lights: DMX indexing (WIP 1)");
        f.write(&f.repo, "b.txt", "landed\n");
        let work = f.commit(&f.repo, "landed");
        let bot = f.bot();
        bot.pass(&f.w()).unwrap();
        // not "landed": it gets work (a fast-forward) and its commercial half stays as it was
        assert_eq!(half(&bot, "makepad", "rc-s"), Outcome::Merged(work.clone()), "{:?}", bot.list());
        assert_eq!(f.g(&wt, &["rev-parse", "HEAD"]), work);
        assert_eq!(half(&bot, "commercial", "rc-s"), Outcome::UpToDate);
        assert_eq!(f.g(&cw, &["rev-parse", "HEAD"]), c_tip);
        let _ = c;
    }
}

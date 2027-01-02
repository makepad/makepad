//! devhub's workflow state: what `devhub land`, `lanes`, `verify`, `jitlegs`, `after`, `allapps` and `push`
//! know, in one master-owned document (`~/.makepad/devhub/state.json`, a checkpoint, and the
//! `state.journal` of its edits since: [`journal`]). Large output and completed records live in
//! append-only files referenced by byte slices; unchanged updates write nothing. Every change is also a record on the master's event stream (its kind
//! is the section's name), so an agent blocks on `devhub watch <kinds>` instead of polling.
//!
//! The sections are typed. A command that keeps state adds its struct here, a field on [`Doc`] and
//! its lines in [`Doc::to_value`] / [`Doc::from_value`]; it changes state only through
//! [`Store::update`] and says so with [`Store::event`].

use crate::proto::{hub_record, Record, Sev};
use makepad_compact_str::CompactStr;
use makepad_strict_json::{obj, Value};
use std::path::{Path, PathBuf};
use std::io::{Read, Seek, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub(crate) mod journal;

/// A copy-on-write part of the document: taking a transaction snapshot shares it, and only a
/// mutation of that part clones it, so an update costs the parts it changes.
#[derive(Clone, Debug, Default)]
pub struct Shared<T>(Arc<T>);
pub type SharedVec<T> = Shared<Vec<T>>;
impl<T> Shared<T> {
    /// The two are one snapshot's: equal without a look at them.
    fn same(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
}
impl<T: PartialEq> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool { self.same(other) || *self.0 == *other.0 }
}
impl<T: PartialEq> PartialEq<Vec<T>> for SharedVec<T> {
    fn eq(&self, other: &Vec<T>) -> bool { *self.0 == *other }
}
impl<T> std::ops::Deref for Shared<T> {
    type Target = T;
    fn deref(&self) -> &T { &self.0 }
}
impl<T: Clone> std::ops::DerefMut for Shared<T> {
    fn deref_mut(&mut self) -> &mut T { Arc::make_mut(&mut self.0) }
}
impl<T> From<Vec<T>> for SharedVec<T> {
    fn from(v: Vec<T>) -> Self { Self(Arc::new(v)) }
}
impl<A, T: FromIterator<A>> FromIterator<A> for Shared<T> {
    fn from_iter<I: IntoIterator<Item = A>>(iter: I) -> Self { Self(Arc::new(T::from_iter(iter))) }
}
impl<T: Clone + IntoIterator> IntoIterator for Shared<T> {
    type Item = T::Item;
    type IntoIter = T::IntoIter;
    fn into_iter(self) -> Self::IntoIter { Arc::unwrap_or_clone(self.0).into_iter() }
}
impl<'a, T> IntoIterator for &'a Shared<T> where &'a T: IntoIterator {
    type Item = <&'a T as IntoIterator>::Item;
    type IntoIter = <&'a T as IntoIterator>::IntoIter;
    fn into_iter(self) -> Self::IntoIter { (&*self.0).into_iter() }
}
impl<'a, T: Clone> IntoIterator for &'a mut Shared<T> where &'a mut T: IntoIterator {
    type Item = <&'a mut T as IntoIterator>::Item;
    type IntoIter = <&'a mut T as IntoIterator>::IntoIter;
    fn into_iter(self) -> Self::IntoIter { (&mut **self).into_iter() }
}

pub type Publish = Arc<dyn Fn(Record) -> u64 + Send + Sync>;

/// How many finished entries a list keeps (verified tips, failures, waiters, pushes).
pub const KEEP: usize = 200;
/// How many finished jobs it keeps.
pub const JOBS_KEEP: usize = 500;

/// The nested repository ([`crate::nested`]) a [`Pair`] holds beside makepad: its `main`.
pub const PAIRED: &str = "commercial";

/// A makepad `work` commit and the commercial `main` commit landed with it: what verify, allapps
/// and push name.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Default)]
pub struct Pair {
    pub work: String,
    pub main: String,
}

impl Pair {
    pub fn new(work: &str, main: &str) -> Pair {
        Pair { work: work.to_string(), main: main.to_string() }
    }

    /// `<work 10>,<main 10>`.
    pub fn short(&self) -> String {
        format!("{},{}", short(&self.work), short(&self.main))
    }

    /// The lease `--rev` of the pair: `work@<sha>,commercial=main@<sha>`.
    pub fn rev(&self) -> String {
        if self.main.is_empty() { format!("work@{}", self.work) } else { format!("work@{},{PAIRED}=main@{}", self.work, self.main) }
    }

    /// The pair as a pin's key ([`crate::lease::Pin::key`]): `<work>[,commercial=<main>]`, the form
    /// of a node's caps (`deploy`, `tree`), the roll's tips and a timed ask's deployment pin.
    pub fn pin_key(&self) -> String {
        if self.main.is_empty() { self.work.clone() } else { format!("{},{PAIRED}={}", self.work, self.main) }
    }

    /// The pair a pin's key names ([`Pair::pin_key`]).
    pub fn of_pin_key(key: &str) -> Option<Pair> {
        crate::lease::Pin::parse(key).map(|p| p.pair())
    }

    pub fn valid(&self) -> bool {
        hex40(&self.work) && hex40(&self.main)
    }

    fn to_value(&self) -> Value {
        obj(vec![("work", s(&self.work)), ("main", s(&self.main))])
    }

    fn from_value(v: Option<&Value>) -> Pair {
        Pair { work: text(v, "work"), main: text(v, "main") }
    }
}

pub fn short(sha: &str) -> &str {
    &sha[..sha.len().min(10)]
}

pub fn hex40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

// ---- verify ----

/// The rolling verifier (`devhub verify`).
#[derive(Clone, Debug, PartialEq)]
pub struct Verify {
    /// the master verifies new tips (`devhub verify on|off`)
    pub on: bool,
    /// verified pairs, oldest first
    pub verified: SharedVec<Tip>,
    /// pairs that failed, oldest first (a failed pair is not tried again; newer tips are)
    pub failures: SharedVec<Failure>,
    /// the run in progress
    pub run: Option<Run>,
    /// when a full sweep was last attempted (also updated on success)
    pub last_full_ms: u64,
    /// runs asked for on the CLI, first first
    pub asked: Vec<Asked>,
    /// a pair that failed while its bisect goes (a master restart goes on from here)
    pub failing: Option<Failing>,
}

/// A failed pair being bisected.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Failing {
    pub pair: Pair,
    /// the legs that failed it
    pub legs: Vec<Leg>,
    /// the pairs its bisect gated, and their verdict word
    pub gated: Vec<(Pair, String)>,
    /// what failed on the newest verified pair too, once that run said (None: not yet)
    pub old: Option<Vec<String>>,
}

impl Default for Verify {
    fn default() -> Verify {
        Verify { on: true, verified: Default::default(), failures: Default::default(), run: None, last_full_ms: 0, asked: Vec::new(), failing: None }
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Tip {
    pub pair: Pair,
    pub at_ms: u64,
    /// `affected` or `all`: what the diff leg covered
    pub diff: String,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Failure {
    pub pair: Pair,
    pub at_ms: u64,
    /// the first bad landed commit, when the bisect found one
    pub blame: Option<Blame>,
    /// why there is no blame (empty with one)
    pub unresolved: String,
    /// the failing run's legs
    pub legs: Vec<Leg>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Blame {
    /// `work` or `commercial`
    pub repo: CompactStr,
    pub sha: CompactStr,
    pub subject: String,
    pub good: Pair,
    pub bad: Pair,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Run {
    pub id: CompactStr,
    pub pair: Pair,
    pub started_ms: u64,
    pub diff: String,
    /// a CLI pair run: no ledger is written
    pub dry: bool,
    /// `tip`, `baseline` or `bisect k/n`
    pub purpose: String,
    pub legs: Vec<Leg>,
    /// started for the first run asked on the CLI
    pub asked: bool,
    /// the times it ended incomplete and goes on (what passed stands)
    pub tries: u32,
}

/// The state of a leg its run ended without: it never ran, so it passed nothing and failed nothing.
pub const NOT_RUN: &str = "not run";
/// The shard ran to completion and reported that it had nothing to judge.
pub const NO_VERDICT: &str = "no verdict";

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Leg {
    pub name: CompactStr,
    /// `wait` (queued), `run`, `ok`, `fail`, `incomplete`, [`NOT_RUN`], [`NO_VERDICT`]
    pub state: CompactStr,
    pub lease: CompactStr,
    pub node: CompactStr,
    /// the leg's verdict line (or why there is none)
    pub summary: String,
    /// the first error lines of its log
    pub errors: Vec<String>,
    /// its log on the master
    pub log: CompactStr,
    /// the run on its lease: a restarted master follows it from there
    pub run_n: u64,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Asked {
    /// None: the newest landed pair now
    pub pair: Option<Pair>,
    pub dry: bool,
    /// diff every program
    pub full: bool,
}

// ---- jitlegs ----

#[derive(Clone, Debug, PartialEq, Default)]
pub struct JitLegs {
    /// oldest first, including the run in progress
    pub runs: SharedVec<JitLegsRun>,
    /// `devhub jitlegs run`: run the newest landed pair even if its inputs are unchanged
    pub asked: bool,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct JitLegsRun {
    pub pair: Pair,
    pub started_ms: u64,
    /// zero while running
    pub ended_ms: u64,
    pub legs: Vec<Leg>,
}

// ---- allapps ----

/// `makepad check` of every app, example and WM package (`devhub allapps`).
#[derive(Clone, Debug, PartialEq)]
pub struct Allapps {
    pub on: bool,
    pub last: Option<AllappsRun>,
    pub running: Option<AllappsRun>,
    /// `devhub allapps kick`: run now, idle or not
    pub asked: bool,
}

impl Default for Allapps {
    fn default() -> Allapps {
        Allapps { on: true, last: None, running: None, asked: false }
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct AllappsRun {
    pub pair: Pair,
    pub at_ms: u64,
    pub secs: u64,
    /// `running`, `ok`, `errors`, `build-failed`, `incomplete`
    pub verdict: CompactStr,
    pub errors: Vec<PkgErrors>,
    pub lease: CompactStr,
    pub node: CompactStr,
    pub log: CompactStr,
    /// the run on its lease: a restarted master follows it from there
    pub run_n: u64,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct PkgErrors {
    pub pkg: CompactStr,
    /// 0: the check printed no summary line
    pub errors: u32,
    pub first: Vec<String>,
}

// ---- upstream ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step { Fetch, Pack, Lane, Box, Guards, Gates, Commit, Land, Clean, Parked, Done }

impl Step {
    pub(crate) fn word(self) -> &'static str {
        match self {
            Self::Fetch => "fetch", Self::Pack => "pack", Self::Lane => "lane",
            Self::Box => "box", Self::Guards => "guards", Self::Gates => "gates",
            Self::Commit => "commit", Self::Land => "land", Self::Clean => "clean",
            Self::Parked => "parked", Self::Done => "done",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        [Self::Fetch, Self::Pack, Self::Lane, Self::Box, Self::Guards, Self::Gates,
         Self::Commit, Self::Land, Self::Clean, Self::Parked, Self::Done]
            .into_iter().find(|step| step.word() == word)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamRun {
    pub name: String,
    pub recipe: String,
    pub old: String,
    pub new: String,
    pub lane: String,
    pub step: Step,
    pub round: u32,
    pub stop: Option<(String, String)>,
    pub accepted: Vec<String>,
    pub review_items: Vec<String>,
    /// The step that must be retried if the run stopped before the lane existed.
    pub stopped_at: Option<Step>,
    pub trailers: Vec<String>,
    pub jobs: Vec<String>,
    pub landing: Option<String>,
    pub at_ms: u64,
    pub log: String,
    pub driver_pid: Option<u32>,
    pub pack_only: bool,
    pub no_land: bool,
    /// First parent of the gated commit. Also identifies a commit in progress on replay.
    pub commit_parent: String,
    pub gated_tree: String,
    pub sync_commit: String,
    /// HEAD that requested a same-pin round. Kept across stops until its gates and commit finish.
    pub same_pin_base: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upstream {
    pub recipe: String,
    pub on: bool,
    pub every_h: u32,
    pub handin_auto: bool,
    pub last_pin: String,
    pub last_at_ms: u64,
    pub running: Option<UpstreamRun>,
}

impl Default for Upstream {
    fn default() -> Self {
        Self { recipe: String::new(), on: false, every_h: 24, handin_auto: false,
            last_pin: String::new(), last_at_ms: 0, running: None }
    }
}

// ---- after ----

/// `devhub after <cond> -- <cmd>`: a command the master runs once a condition holds.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Waiter {
    pub id: CompactStr,
    pub cond: Cond,
    /// devhub words (`launch mac makepad-foo`, `verify kick`, ...)
    pub cmd: Vec<String>,
    /// the agent or lane that asked
    pub by: CompactStr,
    pub added_ms: u64,
    /// `waiting`, `running`, `done`, `failed`, `cancelled`
    pub state: CompactStr,
    pub fired_ms: u64,
    pub exit: Option<i32>,
    /// what met the condition, or why it failed
    pub note: String,
    pub log: CompactStr,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub enum Cond {
    /// the branch (of `repo`: makepad or commercial) is in work / main; `sha`: its last seen tip
    Landed { branch: String, repo: String, sha: String },
    /// the node is up, on for dev and holds and waits for no lease
    Free { node: String },
    /// a verify passed after the waiter was added (`contains`: one whose pair has this commit)
    Verified { contains: Option<String> },
    /// a show of the app on the device runs, started after the waiter was added
    Shown { app: String, device: String },
    #[default]
    None,
}

impl Cond {
    pub fn describe(&self) -> String {
        match self {
            Cond::Landed { branch, sha, .. } if sha.is_empty() => format!("landed {branch}"),
            Cond::Landed { branch, sha, .. } => format!("landed {branch}@{}", short(sha)),
            Cond::Free { node } => format!("free {node}"),
            Cond::Verified { contains: Some(c) } => format!("verified {}", short(c)),
            Cond::Verified { contains: None } => "verified".into(),
            Cond::Shown { app, device } => format!("shown {app} on {device}"),
            Cond::None => "-".into(),
        }
    }

    fn to_value(&self) -> Value {
        match self {
            Cond::Landed { branch, repo, sha } => obj(vec![("on", s("landed")), ("branch", s(branch)), ("repo", s(repo)), ("sha", s(sha))]),
            Cond::Free { node } => obj(vec![("on", s("free")), ("node", s(node))]),
            Cond::Verified { contains } => obj(vec![("on", s("verified")), ("contains", contains.as_deref().map_or(Value::Null, s))]),
            Cond::Shown { app, device } => obj(vec![("on", s("shown")), ("app", s(app)), ("device", s(device))]),
            Cond::None => Value::Null,
        }
    }

    pub fn from_value(v: Option<&Value>) -> Cond {
        match text::<String>(v, "on").as_str() {
            "landed" => Cond::Landed { branch: text(v, "branch"), repo: text(v, "repo"), sha: text(v, "sha") },
            "free" => Cond::Free { node: text(v, "node") },
            "shown" => Cond::Shown { app: text(v, "app"), device: text(v, "device") },
            "verified" => Cond::Verified { contains: v.and_then(|v| v.get("contains")).and_then(|c| c.as_str()).map(str::to_string) },
            _ => Cond::None,
        }
    }
}

// ---- push ----

/// One push of a selected tip to origin/work (`devhub push`). A record of what was sent: nothing
/// decides from it, origin's own ref says where origin is.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Pushed {
    pub pair: Pair,
    /// the last pushed commit (the set stands on `origin_was`)
    pub commit: String,
    pub origin_was: String,
    pub at_ms: u64,
    pub files: u32,
}

// ---- ci ----

/// The CI shards of verify (`devhub ci`, [`crate::orch::ci`]): what each shard took last (for
/// balancing the boxes), the gate and sweep in progress and the finished runs.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Ci {
    /// seconds per shard id (a moving average of its finished runs), for balancing
    pub timings: SharedVec<(String, f64)>,
    pub run: Option<CiRun>,
    /// the background sweep, independent of the gate
    pub sweep_run: Option<CiRun>,
    /// finished runs, oldest first
    pub runs: SharedVec<CiRun>,
    /// runs started: rotates which OS each app's smoke script runs on
    pub rotation: u64,
}

impl Ci {
    pub fn slot(&self, sweep: bool) -> &Option<CiRun> {
        if sweep { &self.sweep_run } else { &self.run }
    }

    pub fn slot_mut(&mut self, sweep: bool) -> &mut Option<CiRun> {
        if sweep { &mut self.sweep_run } else { &mut self.run }
    }

    pub fn timing(&self, id: &str) -> Option<f64> {
        self.timings.iter().find(|(k, _)| k == id).map(|(_, s)| *s)
    }

    /// A mark kept beside the timings (`failing:<package>`: its tests failed when they last ran).
    pub fn set_mark(&mut self, key: &str, on: bool) {
        self.timings.retain(|(k, _)| k != key);
        if on {
            self.timings.push((key.to_string(), 1.0));
        }
    }

    /// Folds a measured time into the shard's average (new runs weigh half).
    pub fn measured(&mut self, id: &str, secs: f64) {
        match self.timings.iter_mut().find(|(k, _)| k == id) {
            Some((_, s)) => *s = (*s + secs) / 2.0,
            None => self.timings.push((id.to_string(), secs)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct CiRun {
    /// The lock of an in-flight run, for restart identity only.
    pub lock_digest: CompactStr,
    /// A calling checkout; empty for the rolling verifier.
    pub checkout: CompactStr,
    pub id: CompactStr,
    pub pair: Pair,
    /// a CLI run: no verify ledger is written
    pub dry: bool,
    pub started_ms: u64,
    pub ended_ms: u64,
    /// `running`, `ok`, `fail`, `incomplete`
    pub verdict: CompactStr,
    pub shards: SharedVec<CiShard>,
    /// the box that finished last and its shards in order: the run's critical path
    pub critical: String,
    /// where the wall went: time on the boxes, queued for a lease, nothing running at all
    pub fleet: String,
    /// per box: `<node> <busy s> s, <n> shards`
    pub boxes: Vec<String>,
    /// the slowest shards and what their time went to
    pub slow: Vec<String>,
    /// the plan's rotation (a run that goes on keeps its plan)
    pub rotation: u64,
    /// the timings and marks its plan was made with (a run that goes on keeps its batches)
    pub plan_timings: SharedVec<(String, f64)>,
    /// the sweep (every crate's tests, `devhub ci sweep`), not the gate's app checks
    pub sweep: bool,
    /// in the sweep's slot, the tests of the crates whose own files changed only: what goes after
    /// each regression run ([`crate::orch::ci`])
    pub own_tests: bool,
    /// `ci stop` was asked: a master restart resumes it only to finish its running shards
    pub stopping: bool,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct CiShard {
    /// `check:<target>`, `jit:<group>`, `test:<pkg>:<target>`, `slice:<app>`, `smoke:<script dir>`
    pub id: CompactStr,
    /// `wait`, `run`, `ok`, `fail`, `incomplete`, [`NOT_RUN`], [`NO_VERDICT`]
    pub state: CompactStr,
    pub node: CompactStr,
    pub lease: CompactStr,
    pub secs: f64,
    /// what decided it (its failing step and why, or the steps' count)
    pub summary: String,
    /// its first error lines
    pub errors: Vec<String>,
    /// its log on the master
    pub log: CompactStr,
    /// what it runs (a hash of its steps): a result stands only for the same steps
    pub sig: CompactStr,
    /// the step it is at, and that step's run on its lease
    pub step: u64,
    pub run_n: u64,
    /// steps that passed on any attempt of this shard
    pub steps_ok: Vec<u64>,
    /// why the steps before failed
    pub failed: Vec<String>,
    /// the pair a kept result is from
    pub kept: CompactStr,
    /// the box it failed on and that box's OS: a second box of that OS decides. A pass there is a
    /// pass, with this box, its summary and `errors` kept and reported.
    pub failed_on: CompactStr,
    pub failed_os: CompactStr,
    pub failed_why: String,
    /// the attempt in progress: when its lease was asked for and granted (ms)
    pub asked_ms: u64,
    pub granted_ms: u64,
    /// the pair its attempt ran: its run's, or for a sweep leg the newest rolling run's (empty:
    /// none ran, a kept result)
    pub at: Pair,
    /// every attempt of this run on a box: what the run's critical path and fleet time are read from
    pub spans: Vec<CiSpan>,
    /// the boxes it came back incomplete from, and how often (twice there: it goes elsewhere)
    pub lost: Vec<(String, u32)>,
}

/// One attempt of a shard on a box: asked for a lease, granted (0: never, it went back to the pool),
/// ended, all in wall ms.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct CiSpan {
    pub node: CompactStr,
    pub asked_ms: u64,
    pub granted_ms: u64,
    pub ended_ms: u64,
}

impl CiShard {
    /// The shard as a verify leg (the legs a failure keeps).
    pub fn leg(&self) -> Leg {
        Leg { name: self.id.clone(), state: self.state.clone(), lease: self.lease.clone(), node: self.node.clone(), summary: self.summary.clone(), errors: self.errors.clone(), log: self.log.clone(), run_n: 0 }
    }
}

fn ci_shard_value(c: &CiShard) -> Value {
    obj(vec![
        ("id", s(&c.id)),
        ("state", s(&c.state)),
        ("node", s(&c.node)),
        ("lease", s(&c.lease)),
        ("secs", Value::F64(c.secs)),
        ("summary", s(&c.summary)),
        ("errors", strs(&c.errors)),
        ("log", s(&c.log)),
        ("sig", s(&c.sig)),
        ("step", int(c.step)),
        ("run_n", int(c.run_n)),
        ("steps_ok", Value::Arr(c.steps_ok.iter().map(|&k| int(k)).collect())),
        ("failed", strs(&c.failed)),
        ("kept", s(&c.kept)),
        ("failed_on", s(&c.failed_on)),
        ("failed_os", s(&c.failed_os)),
        ("failed_why", s(&c.failed_why)),
        ("asked_ms", int(c.asked_ms)),
        ("granted_ms", int(c.granted_ms)),
        ("at", c.at.to_value()),
        ("spans", Value::Arr(c.spans.iter().map(|x| obj(vec![("node", s(&x.node)), ("asked_ms", int(x.asked_ms)), ("granted_ms", int(x.granted_ms)), ("ended_ms", int(x.ended_ms))])).collect())),
        ("lost", Value::Obj(c.lost.iter().map(|(n, k)| (n.clone(), int(*k as u64))).collect())),
    ])
}

fn ci_shard_from(v: &Value) -> CiShard {
    let o = Some(v);
    CiShard {
        id: text(o, "id"),
        state: text(o, "state"),
        node: text(o, "node"),
        lease: text(o, "lease"),
        secs: v.get("secs").and_then(f64_of).unwrap_or(0.0),
        summary: text(o, "summary"),
        errors: strs_from(o, "errors"),
        log: text(o, "log"),
        sig: text(o, "sig"),
        step: uint(o, "step"),
        run_n: uint(o, "run_n"),
        steps_ok: arr(o, "steps_ok").iter().filter_map(Value::as_u64).collect(),
        failed: strs_from(o, "failed"),
        kept: text(o, "kept"),
        failed_on: text(o, "failed_on"),
        failed_os: text(o, "failed_os"),
        failed_why: text(o, "failed_why"),
        asked_ms: uint(o, "asked_ms"),
        granted_ms: uint(o, "granted_ms"),
        at: Pair::from_value(v.get("at")),
        spans: arr(o, "spans")
            .iter()
            .map(|x| {
                let o = Some(x);
                CiSpan { node: text(o, "node"), asked_ms: uint(o, "asked_ms"), granted_ms: uint(o, "granted_ms"), ended_ms: uint(o, "ended_ms") }
            })
            .collect(),
        lost: match v.get("lost") {
            Some(Value::Obj(f)) => f.iter().filter_map(|(k, x)| x.as_u64().map(|n| (k.clone(), n as u32))).collect(),
            _ => Vec::new(),
        },
    }
}

pub(crate) fn ci_run_value(r: &CiRun) -> Value { ci_run_value_of(r, &r.shards, &r.boxes, &r.plan_timings) }

fn timings_value(timings: &[(String, f64)]) -> Value {
    Value::Obj(timings.iter().map(|(k, v)| (k.clone(), Value::F64(*v))).collect())
}

fn ci_run_value_of(r: &CiRun, shards: &[CiShard], boxes: &[String], plan_timings: &[(String, f64)]) -> Value {
    obj(vec![
        ("checkout", s(&r.checkout)),
        ("lock_digest", s(&r.lock_digest)),
        ("id", s(&r.id)),
        ("pair", r.pair.to_value()),
        ("dry", Value::Bool(r.dry)),
        ("started_ms", int(r.started_ms)),
        ("ended_ms", int(r.ended_ms)),
        ("verdict", s(&r.verdict)),
        ("shards", Value::Arr(shards.iter().map(ci_shard_value).collect())),
        ("critical", s(&r.critical)),
        ("fleet", s(&r.fleet)),
        ("boxes", strs(boxes)),
        ("slow", strs(&r.slow)),
        ("rotation", int(r.rotation)),
        ("plan_timings", timings_value(plan_timings)),
        ("sweep", Value::Bool(r.sweep)),
        ("own_tests", Value::Bool(r.own_tests)),
        ("stopping", Value::Bool(r.stopping)),
    ])
}

fn ci_run_from(v: &Value) -> CiRun {
    let o = Some(v);
    CiRun {
        checkout: text(o, "checkout"),
        lock_digest: text(o, "lock_digest"),
        id: text(o, "id"),
        pair: Pair::from_value(v.get("pair")),
        dry: flag(o, "dry", false),
        started_ms: uint(o, "started_ms"),
        ended_ms: uint(o, "ended_ms"),
        verdict: text(o, "verdict"),
        shards: arr(o, "shards").iter().map(ci_shard_from).collect(),
        critical: text(o, "critical"),
        fleet: text(o, "fleet"),
        boxes: strs_from(o, "boxes"),
        slow: strs_from(o, "slow"),
        rotation: uint(o, "rotation"),
        sweep: flag(o, "sweep", false),
        own_tests: flag(o, "own_tests", false),
        stopping: flag(o, "stopping", false),
        plan_timings: match v.get("plan_timings") {
            Some(Value::Obj(f)) => f.iter().filter_map(|(k, x)| f64_of(x).map(|s| (k.clone(), s))).collect(),
            _ => Default::default(),
        },
    }
}

fn ci_from(v: Option<&Value>) -> Ci {
    let timings = match v.and_then(|v| v.get("timings")) {
        Some(Value::Obj(f)) => f.iter().filter_map(|(k, x)| f64_of(x).map(|s| (k.clone(), s))).collect(),
        _ => Default::default(),
    };
    Ci {
        timings,
        run: v.and_then(|x| x.get("run")).filter(|r| !r.is_null()).map(ci_run_from),
        sweep_run: v.and_then(|x| x.get("sweep_run")).filter(|r| !r.is_null()).map(ci_run_from),
        runs: arr(v, "runs").iter().map(ci_run_from).collect(),
        rotation: uint(v, "rotation"),
    }
}

fn f64_of(v: &Value) -> Option<f64> {
    match v {
        Value::F64(f) => Some(*f),
        Value::Int(i) => Some(*i as f64),
        _ => None,
    }
}

// ---- lanes ----

/// A lane worktree the master controls (`devhub lane new`, or adopted).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct LaneRec {
    pub name: CompactStr,
    pub path: CompactStr,
    /// `rc-<name>`
    pub branch: CompactStr,
    /// the nested commercial worktree's branch (empty: none, or detached)
    pub cbranch: CompactStr,
    pub created_ms: u64,
    /// registered from an existing worktree
    pub adopted: bool,
    /// `live`, `removed` (landed and cleaned up), `dropped`, `retired` (its worktree went, its
    /// branches stay)
    pub state: CompactStr,
    /// when cleanup first saw both halves landed, advanced by later landings (11-15)
    pub landed_ms: u64,
    /// newest file activity heard in either half, kept across master restarts (11-15)
    pub active_ms: u64,
    /// when the cleanup emptied the landed lane's node dirs; its worktree and branches wait for
    /// its agents to be idle (11-16)
    pub dirs_ms: u64,
    /// newest devhub call of the lane's agents the cleanup heard, or the end of its newest run,
    /// kept across master restarts (11-16)
    pub agent_ms: u64,
    /// `devhub lane keep`: never cleaned up automatically
    pub keep: bool,
    /// `devhub lane live <name> on`: the user waits for this lane (the manager's mark): its
    /// landings take the fast path (merge + check; the boot at `devhub show`, the tests after)
    pub waited: bool,
    /// `devhub lane first <name>.. on`: the user's priority now: the lane's leases go first,
    /// ahead of every other lane's and of the land queue's, at interactive priority
    /// (`Sched::first_lanes`)
    pub first: bool,
    /// `devhub lane park <name> [why]`: why it waits (empty: not parked); its branches are held
    pub parked: String,
    pub ended_ms: u64,
    /// what the cleanup did, a drop's bundles, or why a landed lane is still kept
    pub note: String,
}

// ---- shows ----

/// An app shown to the user on a display device (`devhub show`): one per app per device.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Show {
    /// `V<n>`
    pub id: CompactStr,
    /// the package (`makepad-foo`)
    pub app: CompactStr,
    /// `mac`, a WM node, or `quest`
    pub device: CompactStr,
    /// `waiting` (its --after), `starting`, `running`, `paused` (a parked panic), then `closed`
    /// (the user closed it), `crashed`, `stopped`, `failed`, `replaced`, `cancelled`
    pub state: CompactStr,
    /// waiting for this
    pub cond: Cond,
    pub pid: u32,
    /// the landed commit it runs (work at launch; a landing while it runs patches it live)
    pub sha: String,
    /// and the commercial `main` with it
    pub main: String,
    /// a Mac show takes only proven tips: while the checkout's tip is not proven for its app,
    /// why it stays at its pair (`held at <sha>: tip <sha2> <reason>`); empty: not held
    pub held: String,
    /// the fast bucket's red units (`check <pkg>`) when it took its pair: one of them red at a
    /// later tip is no new break of the app
    pub took_red: Vec<String>,
    pub added_ms: u64,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub exit: Option<i32>,
    pub panic: Option<JobPanic>,
    pub by: CompactStr,
    pub log: CompactStr,
    pub note: String,
    /// `devhub show pin`: an operation runs on it: no landing or edit reaches it, it does not restart
    pub pinned: bool,
    /// landed edits its JIT could not apply live, waiting for the person's restart (never
    /// devhub's): `restart pending since <sha>: N landed edit(s) not running (first: <why>)`, its
    /// `sha` then no longer what it wholly runs; empty: none wait
    pub restart: String,
    /// the sha it wholly ran when the first of them was seen (`ran_before`: the listing moved
    /// before the JIT took the move's edits), kept while any waits
    pub restart_since: String,
    /// the sha it was listed at before its listing last moved: what it wholly runs while that
    /// move's edits wait for a restart
    pub ran_before: String,
    /// when its launch began (its --after met)
    pub launch_ms: u64,
    /// what the launch took, stage by stage (`box 3 s, jit reused, first frame 6 s, settle 8 s`)
    pub stages: String,
    /// `devhub show <app> -- <args>`: the app's own arguments, kept for every start of this show
    pub args: Vec<String>,
    /// how far its Mac launch's log was read for failures, the kinds of failure line it said (as
    /// hashes) and the app records it said (`<pid>.<seq>.<its run's clock>`): kept here, not in the
    /// process, for each landing re-execs the master (a morning's panic was said again at about 20
    /// shows after, 11-06)
    pub log_read: u64,
    pub log_said: Vec<String>,
    pub events_said: Vec<String>,
}

impl Show {
    pub fn active(&self) -> bool {
        matches!(self.state.as_str(), "waiting" | "starting" | "running" | "paused")
    }
}

// ---- live jobs ----

/// A live session's run silent this long says how long, in its status and its caller's (a hung
/// one is seen as one: W11754 read "still running: tests" 52 min with no line since its 4th test).
pub const QUIET_SAID_MS: u64 = 60_000;
/// What a session's measured time is given past it before it is called stuck: a client's phase
/// notice and a run that read no startup line wait the same.
pub const STARTUP_MARGIN_MS: u64 = 120_000;

/// `N min` (or `N s` under a minute).
pub fn ago(ms: u64) -> String {
    if ms >= 60_000 { format!("{} min", ms / 60_000) } else { format!("{} s", ms / 1000) }
}

/// A long-running app on a box that edits patch into (`devhub live`).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Live {
    /// `W<n>`
    pub id: CompactStr,
    pub app: CompactStr,
    pub test: bool,
    pub offline: bool,
    /// target selection and libtest arguments, including `--`
    pub test_args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// paths the run names in `DEVHUB_ALSO`: they ship with every patch, `local/` included
    pub also: Vec<String>,
    /// `--home`: a folder (or a file) on the master's machine whose files seed the app's own home on its
    /// box; `box` (`orch::live::BOX_HOME`): the box user's home; empty: a fresh home for an app
    /// session, the harness's own for a test session
    pub home: CompactStr,
    /// that home on its box, once placed: the app's `MAKEPAD_TEST_HOME`
    pub home_dir: CompactStr,
    /// its lease's work dir on its box (where its app runs), and the box's home there (`HOME`), once
    /// placed: a helper's look at a session's files cost it a lease's queue for each probe (11-26)
    pub work_dir: CompactStr,
    pub box_home: CompactStr,
    pub lane: CompactStr,
    pub src: CompactStr,
    pub cost: CompactStr,
    pub est_min: Option<f64>,
    /// `--cores`: what its run sees, charged its class's measure
    pub cores: Option<f64>,
    /// `--ram-gb`: what it asks, past its class's measure
    pub ram_gb: Option<f64>,
    pub class: CompactStr,
    pub priority: CompactStr,
    pub loader: CompactStr,
    pub agent: CompactStr,
    /// the worktree whose edits stream in
    pub tree: CompactStr,
    pub rev: CompactStr,
    pub needs: CompactStr,
    /// `--node`: the box it runs on, or waits for (empty: any that fits); with `joins`, that
    /// session's box
    pub pin: CompactStr,
    /// `--avoid`: the boxes it never takes, comma-separated (empty: none)
    pub avoid: CompactStr,
    /// `--series` and `--pin-why`: why it names its box (`pin`), as a lease's
    pub series: CompactStr,
    pub pin_why: CompactStr,
    /// `--joins W<n>`: the session of its lane whose app this one's app joins (a hidden test WM a
    /// visible app joins through `MAKEPAD_WM_SOCKET`): it runs on that session's box, and that
    /// session is never parked or ended idle while this one is active
    pub joins: CompactStr,
    /// `--set <name>/<n>`: the lane's n sessions placed and parked together, or empty for none.
    pub set: CompactStr,
    pub visible: bool,
    /// `--timed`: its lease is a timed one ([`crate::orch::live::lease_kind`]): a drained box,
    /// held while it lives
    pub timed: bool,
    pub lease: CompactStr,
    pub node: CompactStr,
    /// the app's JIT on the box: its newest announce's pid, which a process restart behind a
    /// restart parent changes
    pub pid: u32,
    /// the run's own process, when the app runs behind a restart parent (its announce's `run`):
    /// the pid that stays while the app's process restarts; 0 when its announce named none
    pub run_pid: u32,
    /// the run in its lease (a new master follows it from there)
    pub run_n: u64,
    pub run_log_start: u64,
    /// A live test session on an outdated JIT must keep its old key and why across a master's
    /// restart, until the replacement's verdict (11-15).
    pub jit_restart: Option<(String, String)>,
    /// the name of the run it asked for last: a new master that finds no run of it asks again
    /// under it (`Held::run_asked` in orch::leg)
    pub ask: CompactStr,
    /// The run `ask` comes after: `run_n` when it was asked. A new master whose `run_n` is still
    /// this one follows the next run or asks again under `ask` (a relaunch's new run asked, not
    /// yet noted: it followed the old run and started a second ask beside the first, 11-17).
    pub ask_after: u64,
    /// Content last shipped, including whiteouts (`-`).
    pub sources: std::collections::BTreeMap<String, String>,
    /// `starting`, `running`, `paused` (a parked panic), then `ended`, `failed`
    pub state: CompactStr,
    pub started_ms: u64,
    /// the last edit or action (the idle timeout counts from it)
    pub touched_ms: u64,
    /// what its lane last did with it (`live act W1 activity`, a look, a wait, a sync, a routed
    /// inspect, its lane's wait on another session) and when: the work a park interrupts, said by
    /// a park for timed work while it is in use ([`crate::orch::live::park`])
    pub last_act: CompactStr,
    pub last_act_ms: u64,
    /// when the client of its last call went before that call's answer (0: its last call's client
    /// stayed): its starter has gone, and the session ends after [`crate::orch::live::LEFT_MS`]
    /// with no call or save
    pub left_ms: u64,
    /// what its app's builds built when they last kept it past its idle end, and when
    /// (`orch::live::kept_by_build`): `live list` says "kept by a build" while no call came since
    pub kept_by: CompactStr,
    pub kept_ms: u64,
    pub ended_ms: u64,
    /// The timed lease it was parked for while in use: once that lease ends it starts again by
    /// itself, under its id ([`crate::lease::sched::Sched::park_live`]); empty: none.
    pub resume_after: CompactStr,
    /// The timed lease an idle park waits for on its next relevant save; empty otherwise.
    pub resume_on_save: CompactStr,
    /// First compile diagnostic of the current refusal confirmed by cargo.
    pub held: String,
    /// the last edit: files, when saved, shipped, patched (or refused), the first frame after
    pub patch: Option<LivePatch>,
    /// when a save first waited for a restart (0: none waits), how many have since and why the
    /// last: the app runs the code before them until a relaunch. A lane that kept saving into such a session
    /// measured code that was not running, 20 min and five saves of it (11-06)
    pub restart_since_ms: u64,
    pub restart_saves: u64,
    pub restart_why: String,
    pub panic: Option<JobPanic>,
    pub log: CompactStr,
    pub note: String,
}

impl Live {
    pub(crate) fn refusal_key(&self) -> Option<String> {
        let p = self.patch.as_ref()?;
        (self.test && self.state == "running" && self.pid != 0 && p.tests.is_none()
            && matches!(p.outcome.as_str(), "compile_error" | "refused" | "jit_error" | "failed"))
            .then(|| format!("{}:{}:{}", self.run_n, self.pid, p.edit_ms))
    }

    /// On a loaded record, the diagnostics that warrant a cargo cross-check.
    pub(crate) fn compile_errors(&self) -> Vec<String> {
        let Some(p) = self.patch.as_ref() else { return Vec::new() };
        if self.state == "paused" || p.tests.is_some() || !matches!(p.outcome.as_str(), "compile_error" | "refused" | "jit_error" | "failed")
            || makepad_remote::hot::Verdict::from_output(makepad_remote::hot::JIT_ERROR_EXIT, &p.reason).is_some() { return Vec::new(); }
        crate::jit_misses::compile_errors(&format!("{}\n{}", p.reason, p.output))
    }

    pub fn test_code(&self) -> i32 {
        if !self.held.is_empty() { return 1; }
        let x = self;
        match &x.patch {
            Some(p) if p.outcome == "jit_error" => 3,
            Some(p) if matches!(p.outcome.as_str(), "none" | "failed") => 2,
            // (a run with none to rerun after this edit passes; one that has no test to run does
            // not; a session no longer running has no answer on what the caller has now)
            Some(p) if (x.state == "running" || p.outcome == "recovered") && p.tests.as_ref().is_some_and(|t| t.failed == 0 && (t.ran > 0 || t.skipped > 0)) => 0,
            _ => 1,
        }
    }

    pub fn test_result(&self, seconds: f64) -> String {
        let mut loaded = self.clone();
        if let Err(e) = loaded.load_text() { return format!("live log: {e}\n"); }
        let x = &loaded;
        let Some(p) = &x.patch else { return format!("devhub test: {} {}: {}\n", x.app, x.state, x.note) };
        if p.outcome == "jit_error" { return jit_error_verdict(p); }
        let Some(t) = &p.tests else { return format!("{}{}\n{}", p.jit_notice, if p.reason.is_empty() { &x.note } else { &p.reason }, p.output) };
        if x.state != "running" && p.outcome != "recovered" { return format!("devhub test: {} {}: {}; no verdict on this source state\n", x.app, x.state, x.note); }
        let queued = if p.queued_ms > 0 { format!("queued {} ms behind {}, ", p.queued_ms, p.behind) } else { String::new() };
        let mut out = format!("{}devhub test: {} {}/{} ran ({} skipped, selected {}) in {seconds:.3} s ({queued}ship {} ms, patch {:.0} ms, tests {:.0} ms) on {} [live {}]\n", p.jit_notice, x.app, t.fresh_passed(), t.ran, t.skipped, if t.selected == "affected" { "affected" } else { "all" }, p.shipped_ms.saturating_sub(p.edit_ms.max(p.called_ms) + p.queued_ms), t.compile_ms, t.ms, x.node, x.id);
        if x.state != "running" && !p.reason.is_empty() { out.push_str(&format!("{}\n", p.reason)); }
        // an edit that reached no compiled code: a pass says little about it
        if let Some((items, 0)) = t.patch.filter(|p| p.0 > 0) {
            out.push_str(&format!("Relax took {items} changed item(s) and replaced no code: nothing compiled so far used them\n"));
        }
        for name in t.fresh_failures() { out.push_str(&format!("  {name}\n")); }
        if !t.stale.is_empty() { out.push_str(&format!("  {} earlier failure(s), not rerun for this edit (its changes reach none of them): {}\n", t.stale.len(), t.stale.join(", "))); }
        if !t.warnings.is_empty() {
            let mine = t.warnings.iter().filter(|(_, mine)| *mine).count();
            out.push_str(&format!("relax: {} warning(s), {mine} in files this lane changed\n", t.warnings.len()));
            for (line, _) in t.warnings.iter().filter(|(_, mine)| *mine) { out.push_str(&format!("  [this lane] {line}\n")); }
            let others: Vec<&String> = t.warnings.iter().filter(|(_, mine)| !*mine).map(|(line, _)| line).collect();
            for line in others.iter().take(OTHER_WARNINGS_SHOWN) { out.push_str(&format!("  {line}\n")); }
            if others.len() > OTHER_WARNINGS_SHOWN { out.push_str(&format!("  and {} more in the session's log {}\n", others.len() - OTHER_WARNINGS_SHOWN, x.log)); }
        }
        if t.ran == 0 && t.skipped == 0 {
            out.push_str("no test ran");
            if let Some(hint) = crate::testlog::bin_hint(&x.app, &x.test_args) { out.push_str(&format!(": {hint}")); }
            out.push_str(&crate::testlog::elsewhere_hint(Path::new(x.tree.as_str()), &x.rev, &x.app, &x.test_args));
            out.push('\n');
        }
        out.push_str(&p.output);
        out
    }

    pub fn active(&self) -> bool {
        matches!(self.state.as_str(), "starting" | "running" | "paused")
    }
}

/// How many of a live round's warnings in files the lane did not change its verdict lists (each
/// of the lane's own it lists all); the session's log has the rest.
const OTHER_WARNINGS_SHOWN: usize = 10;

/// A live patch that ended in a JIT error: the typed verdict line, else the raw error.
pub fn jit_error_verdict(p: &LivePatch) -> String {
    if let Some(verdict) = makepad_remote::hot::Verdict::from_output(makepad_remote::hot::JIT_ERROR_EXIT, &p.reason) { return format!("{}{}\n", p.jit_notice, verdict.line()); }
    // what the JIT failed at, when the notice above does not say it already
    let why = if p.reason.is_empty() || p.jit_notice.contains(p.reason.as_str()) { p.jit_error.to_string() } else { format!("{} (event {})", p.reason, p.jit_error) };
    format!("{}Relax error, not your change: {why}\n", p.jit_notice)
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct LivePatch {
    pub files: Vec<String>,
    /// the JIT's display text for the patch awaiting tests
    pub edit: CompactStr,
    /// the shared identity of patchverified and its testverdict
    pub group: Option<u64>,
    /// last event; an exec can reuse its sequence number with different contents
    pub seq: u64,
    pub cursor: CompactStr,
    pub edit_ms: u64,
    /// when the call that shipped it came (a test session ships on its call: a save the agent
    /// made minutes before it is no ship time)
    pub called_ms: u64,
    /// How long the call waited for the session's previous call, whose tests ran: the JIT applies
    /// an edit only after the running tests end, so the call ships when their verdict comes
    /// (a live session: save → shipped 63 s, 60 s of it behind the previous edit's tests, 11-04).
    pub queued_ms: u64,
    /// what it waited behind (`queued_ms`): the previous edit, by when it was saved and its group
    pub behind: String,
    pub shipped_ms: u64,
    /// When a call's reply carried this round's verdict to a caller still there (0: none has):
    /// only then is a later call's same verdict cached ([`crate::orch::live`]'s `cached_reply`).
    /// A call whose link was cut asked again and read its own round's verdict as cached (11-26).
    pub answered_ms: u64,
    /// The JIT's installed patch count just before the ship (its `live` answer's `patches`): one
    /// more after it is this edit installed, whether or not its verdict event came.
    pub patches_at_ship: Option<u64>,
    /// Patch state, including `recovering` and terminal `jit_error`.
    pub outcome: CompactStr,
    pub outcome_ms: u64,
    pub frame_ms: u64,
    pub tests: Option<LiveTests>,
    pub verdict_ms: u64,
    pub log_start: u64,
    pub log_end: u64,
    pub output: String,
    pub output_ref: TextRef,
    pub reason_ref: TextRef,
    pub retried: bool,
    pub jit_error: u64,
    /// The first verdict after a live test session on an outdated JIT says what replaced it,
    /// even after the pending restart is cleared; includes its newline (11-15).
    pub jit_notice: String,
    /// The pending outcome a run's missing startup line failed ([`crate::orch::live`]'s
    /// `no_startup_said`): the line read late brings it back, and its run's verdict with it.
    pub startup_outcome: Option<CompactStr>,
    /// why a restart or a refusal
    pub reason: String,
}

/// A master-owned append-only log slice, never embedded in the state document.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct TextRef {
    pub path: CompactStr,
    pub offset: u64,
    pub len: u64,
}
impl TextRef {
    fn to_value(&self) -> Value { obj(vec![("path", s(&self.path)), ("offset", int(self.offset)), ("len", int(self.len))]) }
    fn from_value(v: Option<&Value>) -> Self { Self { path: text(v, "path"), offset: uint(v, "offset"), len: uint(v, "len") } }
    pub fn read(&self) -> Result<String, String> {
        if self.len == 0 { return Ok(String::new()); }
        let mut file = std::fs::File::open(self.path.as_str()).map_err(|e| e.to_string())?;
        file.seek(std::io::SeekFrom::Start(self.offset)).map_err(|e| e.to_string())?;
        let mut text = String::new();
        file.take(self.len).read_to_string(&mut text).map_err(|e| e.to_string())?;
        if text.len() as u64 != self.len { return Err("truncated live log slice".into()); }
        Ok(text)
    }
    fn spill(&mut self, path: &Path, text: &mut String) -> Result<(), String> {
        if text.is_empty() { return Ok(()); }
        if self.len == text.len() as u64 && self.read()? == *text { text.clear(); return Ok(()); }
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| e.to_string())?;
        let offset = file.metadata().map_err(|e| e.to_string())?.len();
        file.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        #[cfg(unix)]
        std::fs::File::open(path.parent().unwrap()).and_then(|dir| dir.sync_all()).map_err(|e| e.to_string())?;
        *self = Self { path: path.to_string_lossy().into_owned().into(), offset, len: text.len() as u64 };
        text.clear();
        Ok(())
    }
}
impl Live {
    pub fn load_text(&mut self) -> Result<(), String> {
        if let Some(p) = &mut self.patch {
            if p.output.is_empty() { p.output = p.output_ref.read()?; }
            if p.reason.is_empty() { p.reason = p.reason_ref.read()?; }
        }
        Ok(())
    }
}
impl Doc {
    fn spill(&mut self, home: &Path) -> Result<(), String> {
        let full = |live: &Live| live.patch.as_ref().is_some_and(|p| !p.output.is_empty() || !p.reason.is_empty());
        if !self.lives.iter().any(full) { return Ok(()); }
        for live in &mut self.lives {
            if let Some(patch) = &mut live.patch {
                // IDs are generated by the master; encode before using one as a file name.
                let id: String = live.id.bytes().map(|b| format!("{b:02x}")).collect();
                let path = home.join("live-logs").join(format!("{id}.log"));
                patch.output_ref.spill(&path, &mut patch.output)?;
                patch.reason_ref.spill(&path, &mut patch.reason)?;
            }
        }
        Ok(())
    }
}
// Finished records retain their existing in-memory representation for callers. Their durable
// representation is an immutable file slice, so a job event never serializes CI history or
// another job's output. This is the document's storage layout, not a second mutable cache.

/// A finished record's place in `records.jsonl`, by its key (`jobs/J12`).
#[derive(Debug, PartialEq)]
struct Filed {
    key: String,
    slice: TextRef,
}
/// The document's finished records in its order.
type Records = SharedVec<Arc<Filed>>;

fn filed_value(r: &Arc<Filed>) -> Value {
    obj(vec![("key", s(&r.key)), ("slice", r.slice.to_value())])
}

/// The first of `items` that `hit`s, looked for from `at` on and then from the start: lists that
/// kept their order are matched in one pass. `at` goes past it.
fn near<T>(items: &[T], at: &mut usize, hit: impl Fn(&T) -> bool) -> Option<usize> {
    let from = (*at).min(items.len());
    let i = items[from..].iter().position(&hit).map(|i| from + i).or_else(|| items[..from].iter().position(&hit))?;
    *at = i + 1;
    Some(i)
}

/// Files the finished records of a commit: one that stands as it was filed keeps its slice.
struct Filing<'a> {
    home: &'a Path,
    previous: &'a [Arc<Filed>],
    at: usize,
    key: String,
    records: Vec<Arc<Filed>>,
}
impl Filing<'_> {
    /// The finished records of one section, keyed by their id, or by their place in it with none.
    fn list<T: PartialEq>(&mut self, section: &str, old: &SharedVec<T>, new: &SharedVec<T>, finished: fn(&T) -> bool, id: Option<fn(&T) -> &str>, value: fn(&T) -> Value) -> Result<(), String> {
        use std::fmt::Write;
        let mut was = 0;
        for (i, item) in new.iter().enumerate().filter(|(_, item)| finished(item)) {
            self.key.clear();
            let _ = match id { Some(id) => write!(self.key, "{section}/{}", id(item)), None => write!(self.key, "{section}/{i}") };
            let unchanged = old.same(new) || match id {
                Some(id) => near(old, &mut was, |o| id(o) == id(item)).is_some_and(|k| old[k] == *item),
                None => old.get(i) == Some(item),
            };
            let filed = if unchanged { near(self.previous, &mut self.at, |r| r.key == self.key) } else { None };
            self.records.push(match filed {
                Some(k) => self.previous[k].clone(),
                None => {
                    let mut text = value(item).to_json();
                    let _ = writeln!(text);
                    let mut slice = TextRef::default();
                    slice.spill(&self.home.join("records.jsonl"), &mut text)?;
                    Arc::new(Filed { key: self.key.clone(), slice })
                }
            });
        }
        Ok(())
    }
}

/// One field of the document as JSON: the one table [`Doc::to_value`], the state file and the
/// journal's edits are made from, in the document's order.
struct Field {
    /// its section, and its name there (empty: the section itself)
    path: (&'static str, &'static str),
    value: fn(&Doc) -> Value,
    /// as `state.json` holds it: a finished record's payload is in its file slice
    disk: fn(&Doc) -> Value,
    /// the journal's edits of its disk value from one document to the next
    edits: fn(&Field, &Doc, &Doc, &Value, &mut Vec<journal::Op>),
}

impl Field {
    fn op_path(&self) -> Vec<String> {
        [self.path.0, self.path.1].into_iter().filter(|p| !p.is_empty()).map(str::to_string).collect()
    }

    /// Its value in the document's `at`.
    fn of<'a>(&self, at: &'a Value) -> &'a Value {
        let section = at.get(self.path.0).unwrap_or(&Value::Null);
        if self.path.1.is_empty() { section } else { section.get(self.path.1).unwrap_or(&Value::Null) }
    }

    fn whole(&self, new: &Doc, disk: &Value, ops: &mut Vec<journal::Op>) {
        for op in journal::diff(disk, &(self.disk)(new)) {
            let under = |path: Vec<String>| { let mut at = self.op_path(); at.extend(path); at };
            ops.push(match op {
                journal::Op::Set(path, v) => journal::Op::Set(under(path), v),
                journal::Op::Splice(path, start, remove, v) => journal::Op::Splice(under(path), start, remove, v),
            });
        }
    }
}

/// The edits of a list whose `disk` value holds `old`'s items: only a changed item is rendered.
/// [`journal::diff`] finds them between the items' numbers, one number for items that read the
/// same on disk, so the edits are those between the whole values.
fn list_edits<T: PartialEq>(path: Vec<String>, disk: &Value, old: &[T], new: &[T], same: fn(&T, &T) -> bool, value: fn(&T) -> Value, ops: &mut Vec<journal::Op>) {
    let items = disk.as_arr().unwrap_or(&[]);
    let mut fresh = std::collections::BTreeMap::new();
    let mut at = 0;
    let numbers = new.iter().enumerate().map(|(j, item)| {
        let was = near(old, &mut at, |o| same(o, item));
        if let Some(i) = was.filter(|i| old[*i] == *item) { return Value::Int(i as i64); }
        let v = value(item);
        if let Some(i) = was.filter(|i| items.get(*i) == Some(&v)) { return Value::Int(i as i64); }
        fresh.insert(old.len() + j, v);
        Value::Int((old.len() + j) as i64)
    }).collect();
    let was = Value::Arr((0..old.len()).map(|i| Value::Int(i as i64)).collect());
    let mut read = |numbers: Vec<Value>| -> Vec<Value> {
        numbers.iter().filter_map(Value::as_u64).map(|n| n as usize).map(|n| fresh.remove(&n).or_else(|| items.get(n).cloned()).unwrap_or_else(|| value(&old[n]))).collect()
    };
    for op in journal::diff(&was, &Value::Arr(numbers)) {
        ops.push(match op {
            journal::Op::Splice(_, start, remove, numbers) => journal::Op::Splice(path.clone(), start, remove, read(numbers)),
            journal::Op::Set(_, Value::Arr(numbers)) => journal::Op::Set(path.clone(), Value::Arr(read(numbers))),
            journal::Op::Set(_, v) => journal::Op::Set(path.clone(), v),
        });
    }
}

/// A [`Field`] whose value is rendered whole when it changed.
macro_rules! whole {
    ($section:literal $name:literal, |$d:ident| $field:expr, |$x:ident| $value:expr) => { whole!($section $name, |$d| $field, |$x| $value, |$x| $value) };
    ($section:literal $name:literal, |$d:ident| $field:expr, |$x:ident| $value:expr, |$y:ident| $disk:expr) => {
        Field {
            path: ($section, $name),
            value: |$d| { let $x = &$field; $value },
            disk: |$d| { let $y = &$field; $disk },
            edits: |f, old, new, disk, ops| {
                let same = { let was = { let $d = old; &$field }; let is = { let $d = new; &$field }; was == is };
                if !same { f.whole(new, f.of(disk), ops); }
            },
        }
    };
}
/// A [`Field`] that is a list, edited item by item; `same` finds an item's earlier version.
macro_rules! list {
    ($section:literal $name:literal, |$d:ident| $field:expr, $value:expr) => { list!($section $name, |$d| $field, $value, $value, |a, b| a == b) };
    ($section:literal $name:literal, |$d:ident| $field:expr, $value:expr, $disk:expr, $same:expr) => {
        Field {
            path: ($section, $name),
            value: |$d| Value::Arr($field.iter().map($value).collect()),
            disk: |$d| Value::Arr($field.iter().map($disk).collect()),
            edits: |f, old, new, disk, ops| {
                let (was, is) = ({ let $d = old; &$field }, { let $d = new; &$field });
                if !was.same(is) { list_edits(f.op_path(), f.of(disk), was, is, $same, $disk, ops); }
            },
        }
    };
}

static FIELDS: &[Field] = &[
    whole!("DEVHUB_SHADOW" "", |d| d.devhub_shadow, |x| Value::Bool(*x)),
    whole!("verify" "on", |d| d.verify.on, |x| Value::Bool(*x)),
    list!("verify" "verified", |d| d.verify.verified, tip_value),
    list!("verify" "failures", |d| d.verify.failures, failure_value, |f| failure_value_of(f, &[]), |a, b| a.pair == b.pair && a.at_ms == b.at_ms),
    whole!("verify" "run", |d| d.verify.run, |x| x.as_ref().map_or(Value::Null, run_value)),
    whole!("verify" "last_full_ms", |d| d.verify.last_full_ms, |x| int(*x)),
    whole!("verify" "asked", |d| d.verify.asked, |x| Value::Arr(x.iter().map(|q| obj(vec![("pair", q.pair.as_ref().map_or(Value::Null, Pair::to_value)), ("dry", Value::Bool(q.dry)), ("full", Value::Bool(q.full))])).collect())),
    whole!("verify" "failing", |d| d.verify.failing, |x| x.as_ref().map_or(Value::Null, failing_value)),
    list!("jitlegs" "runs", |d| d.jitlegs.runs, jitlegs_run_value, |r| jitlegs_run_value_of(r, if r.ended_ms > 0 { &[] } else { &r.legs }), |a, b| a.pair == b.pair && a.started_ms == b.started_ms),
    whole!("jitlegs" "asked", |d| d.jitlegs.asked, |x| Value::Bool(*x)),
    whole!("upstream" "", |d| d.upstream, |x| Value::Obj(x.iter().map(|(name, u)| (name.clone(), upstream_value(u))).collect())),
    whole!("allapps" "on", |d| d.allapps.on, |x| Value::Bool(*x)),
    whole!("allapps" "last", |d| d.allapps.last, |x| x.as_ref().map_or(Value::Null, allapps_value)),
    whole!("allapps" "running", |d| d.allapps.running, |x| x.as_ref().map_or(Value::Null, allapps_value)),
    whole!("allapps" "asked", |d| d.allapps.asked, |x| Value::Bool(*x)),
    list!("after" "", |d| d.after, waiter_value),
    whole!("after_next" "", |d| d.after_next, |x| int(*x)),
    list!("pushes" "", |d| d.pushes, pushed_value),
    whole!("ci" "timings", |d| d.ci.timings, |x| timings_value(x)),
    whole!("ci" "run", |d| d.ci.run, |x| x.as_ref().map_or(Value::Null, ci_run_value)),
    whole!("ci" "sweep_run", |d| d.ci.sweep_run, |x| x.as_ref().map_or(Value::Null, ci_run_value)),
    list!("ci" "runs", |d| d.ci.runs, ci_run_value, |r| ci_run_value_of(r, &[], &[], &[]), |a, b| a.id == b.id),
    whole!("ci" "rotation", |d| d.ci.rotation, |x| int(*x)),
    list!("lanes" "", |d| d.lanes, lane_value),
    list!("shows" "", |d| d.shows, show_value),
    whole!("shows_next" "", |d| d.shows_next, |x| int(*x)),
    list!("lives" "", |d| d.lives, live_state_value, live_disk_value, |a, b| a.id == b.id),
    whole!("lives_next" "", |d| d.lives_next, |x| int(*x)),
    whole!("land_next" "", |d| d.land_next, |x| int(*x)),
    list!("jobs" "", |d| d.jobs, job_value, job_disk_value, |a, b| a.id == b.id),
    whole!("submissions" "", |d| d.submissions, |x| Value::Arr(x.iter().map(|(id, result)| obj(vec![("id", s(id)), ("result", s(result))])).collect())),
    whole!("jobs_next" "", |d| d.jobs_next, |x| int(*x)),
    whole!("batches_next" "", |d| d.batches_next, |x| int(*x)),
    whole!("snaps_next" "", |d| d.snaps_next, |x| int(*x)),
    list!("land" "", |d| d.land, Value::clone),
    whole!("land_paused" "", |d| d.land_paused, |x| s(x)),
    whole!("land_rule_off" "", |d| d.land_rule_off, |x| s(x)),
    whole!("land_witness" "", |d| d.land_witness, |x| s(x)),
    list!("merges" "", |d| d.merges, Value::clone),
    whole!("held" "", |d| d.held, |x| Value::Arr(x.iter().map(|(b, w)| obj(vec![("branch", s(b)), ("why", s(w))])).collect())),
    list!("prewarm" "", |d| d.prewarm, Value::clone),
    list!("dockbuild" "", |d| d.dockbuild, Value::clone),
    whole!("warm" "", |d| d.warm, |x| x.clone().unwrap_or(Value::Null)),
];

/// The object of `fields`' values, a section's fields under its name.
fn object(fields: impl Iterator<Item = &'static Field>, value: impl Fn(&Field) -> Value) -> Value {
    let mut out: Vec<(String, Value)> = Vec::new();
    for field in fields {
        let (section, name) = field.path;
        let v = value(field);
        if name.is_empty() { out.push((section.to_string(), v)); continue; }
        match out.last_mut() {
            Some((key, Value::Obj(inside))) if key == section => inside.push((name.to_string(), v)),
            _ => out.push((section.to_string(), Value::Obj(vec![(name.to_string(), v)]))),
        }
    }
    Value::Obj(out)
}

fn job_disk_value(j: &Job) -> Value {
    if !j.done() { return job_value(j); }
    obj(vec![("id", s(&j.id)), ("state", s(&j.state)), ("lane", s(&j.lane)), ("submitted_ms", int(j.submitted_ms)), ("ended_ms", int(j.ended_ms))])
}

fn live_disk_value(x: &Live) -> Value {
    if x.active() { return live_state_value(x); }
    obj(vec![("id", s(&x.id)), ("state", s(&x.state)), ("app", s(&x.app)), ("lane", s(&x.lane)), ("started_ms", int(x.started_ms))])
}

impl Doc {
    /// No section that files records changed since `old`.
    fn same_records(&self, old: &Doc) -> bool {
        self.ci.runs.same(&old.ci.runs) && self.jobs.same(&old.jobs) && self.lives.same(&old.lives)
            && self.verify.failures.same(&old.verify.failures) && self.jitlegs.runs.same(&old.jitlegs.runs)
    }

    /// This document's finished records, filing those that `old` had not in `previous`.
    fn file_records(&self, old: &Doc, previous: &[Arc<Filed>], home: &Path) -> Result<Records, String> {
        let mut filing = Filing { home, previous, at: 0, key: String::new(), records: Vec::with_capacity(previous.len() + 1) };
        filing.list("ci", &old.ci.runs, &self.ci.runs, |_| true, Some(|r| &r.id), ci_run_value)?;
        filing.list("jobs", &old.jobs, &self.jobs, Job::done, Some(|j| &j.id), job_value)?;
        filing.list("lives", &old.lives, &self.lives, |x| !x.active(), Some(|x| &x.id), live_state_value)?;
        filing.list("failures", &old.verify.failures, &self.verify.failures, |_| true, None, failure_value)?;
        filing.list("jitlegs", &old.jitlegs.runs, &self.jitlegs.runs, |r| r.ended_ms > 0, None, jitlegs_run_value)?;
        Ok(filing.records.into())
    }

    /// The document as `state.json` holds it.
    fn disk_value(&self, records: &Records) -> Value {
        let mut value = object(FIELDS.iter(), |f| (f.disk)(self));
        if let Value::Obj(fields) = &mut value { fields.push(("records".into(), Value::Arr(records.iter().map(filed_value).collect()))); }
        value
    }

    /// The journal's edits from `old`, whose disk value is `disk`, to this document: what
    /// [`journal::diff`] finds between the two whole disk values, with only what changed rendered.
    fn disk_edits(&self, old: &Doc, disk: &Value, was: &Records, records: &Records) -> Vec<journal::Op> {
        let mut ops = Vec::new();
        for field in FIELDS { (field.edits)(field, old, self, disk, &mut ops); }
        if !was.same(records) {
            list_edits(vec!["records".into()], disk.get("records").unwrap_or(&Value::Null), was, records, |a, b| a.key == b.key, filed_value, &mut ops);
        }
        ops
    }

    fn from_disk(mut value: Value, records: &mut Vec<Arc<Filed>>) -> Result<Doc, String> {
        // Metadata keeps the same schema. Embedded diagnostic/history payload fields
        // are not read; file slices supply them. No old payload is migrated or imported.
        fn remove(v: &mut Value, key: &str) {
            if let Value::Obj(fields) = v { fields.retain(|(k, _)| k != key); }
        }
        fn list_mut(v: &mut Value, key: &str, f: impl Fn(&mut Value)) {
            if let Value::Obj(fields) = v {
                if let Some((_, Value::Arr(items))) = fields.iter_mut().find(|(k, _)| k == key) {
                    for item in items { f(item); }
                }
            }
        }
        if let Value::Obj(fields) = &mut value {
            for (key, v) in fields {
                match key.as_str() {
                    "ci" => list_mut(v, "runs", |run| { remove(run, "shards"); remove(run, "boxes"); remove(run, "plan_timings"); }),
                    "jitlegs" => list_mut(v, "runs", |run| if uint(Some(run), "ended_ms") > 0 { remove(run, "legs"); }),
                    "verify" => list_mut(v, "failures", |failure| remove(failure, "legs")),
                    "jobs" => if let Value::Arr(jobs) = v { for job in jobs { remove(job, "errors"); remove(job, "tail"); } },
                    _ => {}
                }
            }
        }
        if let Some(Value::Obj(entries)) = value.get("upstream") {
            for (name, cfg) in entries {
                if let Some(run) = cfg.get("running").filter(|r| !r.is_null()) {
                    let step: String = text(Some(run), "step");
                    if Step::parse(&step).is_none() {
                        return Err(format!("upstream {name}: invalid saved step {step:?}; state kept"));
                    }
                }
            }
        }
        let mut doc = Doc::from_value(&value);
        for record in arr(Some(&value), "records") {
            let key: String = text(Some(record), "key");
            let reference = TextRef::from_value(record.get("slice"));
            let text = reference.read().map_err(|e| format!("read workflow record {key}: {e}; state kept"))?;
            let v = makepad_strict_json::parse_depth(text.as_bytes(), 16).map_err(|e| format!("invalid workflow record {key}: {e:?}; state kept"))?;
            match key.split('/').next().unwrap_or("") {
                "ci" => { let run = ci_run_from(&v); if let Some(old) = doc.ci.runs.iter_mut().find(|r| r.id == run.id) { *old = run; } else { doc.ci.runs.push(run); } },
                "jobs" => { let job = job_from(&v); if let Some(old) = doc.jobs.iter_mut().find(|j| j.id == job.id) { *old = job; } else { doc.jobs.push(job); } },
                "lives" => { let live = live_state_from(&v); if let Some(old) = doc.lives.iter_mut().find(|x| x.id == live.id) { *old = live; } else { doc.lives.push(live); } },
                "failures" => { let failure = failure_from(&v); if let Some(old) = doc.verify.failures.iter_mut().find(|x| x.pair == failure.pair && x.at_ms == failure.at_ms) { *old = failure; } else { doc.verify.failures.push(failure); } },
                "jitlegs" => { let run = jitlegs_run_from(&v); if let Some(old) = doc.jitlegs.runs.iter_mut().find(|x| x.pair == run.pair && x.started_ms == run.started_ms) { *old = run; } else { doc.jitlegs.runs.push(run); } },
                _ => return Err(format!("unknown workflow record {key}; state kept")),
            }
            records.push(Arc::new(Filed { key, slice: reference }));
        }
        doc.jobs.sort_by_key(|j| j.id.strip_prefix('J').and_then(|id| id.parse::<u64>().ok()).unwrap_or(0));
        doc.lives.sort_by_key(|x| x.id.strip_prefix('W').and_then(|id| id.parse::<u64>().ok()).unwrap_or(0));
        Ok(doc)
    }
}

fn archive_history(doc: &mut Doc) -> Vec<(&'static str, Value)> {
    fn cut<T: Clone>(
        entries: &mut SharedVec<T>, keep: usize, eligible: impl Fn(&T) -> bool, section: &'static str,
        value: impl Fn(&T) -> Value, archive: &mut Vec<(&'static str, Value)>,
    ) {
        if entries.len() <= keep { return; }
        let mut excess = entries.iter().filter(|entry| eligible(entry)).count().saturating_sub(keep);
        if excess == 0 { return; }
        entries.retain(|entry| {
            if excess > 0 && eligible(entry) {
                archive.push((section, value(entry)));
                excess -= 1;
                return false;
            }
            true
        });
    }

    let mut archive = Vec::new();
    for (section, entries, field, terminal) in [("land", &mut doc.land, "state", "landed"), ("merges", &mut doc.merges, "result", "landed")] {
        cut(entries, KEEP, |v| v.get(field).and_then(Value::as_str) == Some(terminal), section, Value::clone, &mut archive);
    }
    cut(&mut doc.verify.verified, KEEP, |_| true, "verified", tip_value, &mut archive);
    cut(&mut doc.verify.failures, KEEP, |_| true, "failures", failure_value, &mut archive);
    cut(&mut doc.pushes, KEEP, |_| true, "pushes", pushed_value, &mut archive);
    cut(&mut doc.lanes, KEEP, |l| l.state != "live", "lanes", lane_value, &mut archive);
    cut(&mut doc.shows, KEEP, |x| !x.active(), "shows", show_value, &mut archive);
    cut(&mut doc.jitlegs.runs, 20, |_| true, "jitlegs", jitlegs_run_value, &mut archive);
    archive
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct LiveTests {
    pub edit: CompactStr,
    pub group: u64,
    pub ran: u64,
    pub passed: u64,
    pub failed: u64,
    pub ignored: u64,
    pub skipped: u64,
    pub selected: String,
    pub failures: Vec<String>,
    /// the failures carried from an earlier round, not rerun for this edit
    pub stale: Vec<String>,
    pub ms: f64,
    pub compile_ms: f64,
    pub restarted: bool,
    /// the patch these tests ran on: the items it changed and the fns it installed
    pub patch: Option<(u64, u64)>,
    /// the round's relax warnings as its log said them (the file as the tree names it), once
    /// each, and whether the lane changed that file
    pub warnings: Vec<(String, bool)>,
}

impl LiveTests {
    pub fn fresh_failures(&self) -> Vec<&String> {
        self.failures.iter().filter(|name| !self.stale.contains(name)).collect()
    }

    pub fn fresh_passed(&self) -> u64 {
        self.ran.saturating_sub(self.fresh_failures().len() as u64)
    }
}

// ---- job ----

/// One self-contained command run (`devhub job submit`): the master places it on a free box the
/// moment one fits and releases the box when the command ends; no box waits for an agent.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Job {
    /// `J<n>`
    pub id: CompactStr,
    /// its run on its lease: a restarted master follows it from there
    pub run_n: u64,
    /// its log's bytes before that run's output (the node's waits it noted: `L1 node-a: selecting`),
    /// so a restarted master follows the run from where the log stands
    pub log_base: u64,
    /// the batch it came in (`B<n>`), or empty
    pub batch: CompactStr,
    pub lane: CompactStr,
    pub src: CompactStr,
    pub cost: CompactStr,
    pub est_min: Option<f64>,
    pub cores: Option<f64>,
    pub ram_gb: Option<f64>,
    pub whole: bool,
    /// a hand-in's gate run ([`crate::lease::sched::Req::hand_in`])
    pub hand_in: bool,
    /// a Windows box runs it ([`crate::lease::sched::Req::windows`])
    pub windows: bool,
    pub class: CompactStr,
    pub priority: CompactStr,
    pub loader: CompactStr,
    pub agent: CompactStr,
    /// the lease kind (`test`, `build`, `gpu`, ...)
    pub kind: CompactStr,
    /// `arch=x64,os=linux`, or empty
    pub needs: CompactStr,
    /// the node it runs on (`--node`; it waits for it), or empty
    pub node_pref: CompactStr,
    /// `--series`: why it names that node, a series compared on that one box, or empty
    /// ([`crate::lease::sched::Req::series`])
    pub series: CompactStr,
    pub prio: i32,
    /// the pinned `--rev` (`branch@sha[,branch@sha]`): the snapshot's base commits
    pub rev: CompactStr,
    pub repo_dir: CompactStr,
    /// the snapshot of the worktree's uncommitted files (`S<n>`, its files and manifest in
    /// `~/.makepad/devhub/jobs/snap/S<n>`), shipped on top of `rev`; empty: the commits alone
    pub snap: CompactStr,
    /// files shipped and deleted on top of `rev`
    pub snap_files: u32,
    /// which source its box took (`lease::ship::source_id`): what it ran
    pub source: CompactStr,
    /// placements so far (a box lost under it places it again)
    pub attempts: u32,
    /// wall ms before which a placed-again job stays queued (`orch::job::again_after`); 0: none
    pub again_ms: u64,
    /// taken over from its client's lease (`job adopt`): never placed again, as it would run
    /// without that client's tree
    pub adopted: bool,
    /// the boxes lost under it, oldest first: its next placement shuns them (`Req::lost_on`)
    pub lost_on: Vec<String>,
    pub cmd: Vec<String>,
    pub cwd: CompactStr,
    pub holder: Option<u32>,
    /// A JIT test's opposite-source shadow pair; retained until its evidence reaches shadow.jsonl.
    pub shadow: bool,
    pub shadow_job: CompactStr,
    pub shadow_of: CompactStr,
    pub shadow_recorded: bool,
    /// a sampled live verdict this native run checks (JSON: live id, group, counts, failures)
    pub live_sample: String,
    pub jit_error: String,
    /// jobs that must end ok first
    pub after: Vec<String>,
    /// `queued` (deps), `leasing` (waiting for a box), `running`, `paused` (a parked panic; the box
    /// stays held), then `ok`, `failed`, `panicked`, `cancelled`, `skipped` (a dep did not end ok),
    /// `lost` (the master restarted under it)
    pub state: CompactStr,
    pub submitted_ms: u64,
    /// when it first asked for a box (its place in the queue)
    pub asked_ms: u64,
    /// the box granted, the snapshot shipped, the first output byte seen (latency of a job)
    pub granted_ms: u64,
    pub shipped_ms: u64,
    pub first_out_ms: u64,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub lease: CompactStr,
    pub node: CompactStr,
    pub exit: Option<i32>,
    pub log: CompactStr,
    /// the first error lines of its output
    pub errors: Vec<String>,
    /// its output's last lines
    pub tail: Vec<String>,
    pub panic: Option<JobPanic>,
    /// when an agent last acted on it while paused (inspect, resume): the idle timeout counts from it
    pub touched_ms: u64,
    /// its box is being released while it is paused: it ends `panicked`
    pub released: bool,
    /// when a `job wait` first asked for it while it ran (an agent is blocked on it); 0 once its
    /// wait went to the agent-wait ledger
    pub waited_ms: u64,
    /// the lease whose idle verdict a `job wait` told its owner: told once a lease
    pub idle_told: CompactStr,
    /// a timed run's box was not quiet: its box and why ([`crate::lease::master::unquiet`])
    pub unquiet: String,
    pub note: String,
}

impl Job {
    pub fn done(&self) -> bool {
        matches!(self.state.as_str(), "ok" | "failed" | "panicked" | "cancelled" | "skipped" | "lost" | "jit-error")
    }
}

/// The panic a job's program parked on.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct JobPanic {
    /// the JIT's panic id (`P1`), for `resume`
    pub id: CompactStr,
    pub pid: u32,
    pub message: String,
    pub thread: CompactStr,
    pub location: CompactStr,
    pub at_ms: u64,
}

// ---- the document ----

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Doc {
    pub devhub_shadow: bool,
    pub verify: Verify,
    pub jitlegs: JitLegs,
    pub allapps: Allapps,
    pub upstream: std::collections::BTreeMap<String, Upstream>,
    pub after: SharedVec<Waiter>,
    /// the id number of the next waiter (`A<n>`)
    pub after_next: u64,
    pub pushes: SharedVec<Pushed>,
    pub ci: Ci,
    pub lanes: SharedVec<LaneRec>,
    pub shows: SharedVec<Show>,
    pub shows_next: u64,
    pub lives: SharedVec<Live>,
    pub lives_next: u64,
    /// the next landing queue number: never reused, even after landed entries are trimmed
    pub land_next: u64,
    pub jobs: SharedVec<Job>,
    /// Durable submission receipts, independent of trimmed job display history.
    pub submissions: Shared<std::collections::BTreeMap<String, String>>,
    /// the id numbers of the next job (`J<n>`) and batch (`B<n>`)
    pub jobs_next: u64,
    pub batches_next: u64,
    /// the id number of the next job snapshot (`S<n>`)
    pub snaps_next: u64,
    /// the landing train's hand-ins (`land.rs`'s entries, as their JSON), oldest first
    pub land: SharedVec<Value>,
    /// why the landing train is paused (empty: it runs)
    pub land_paused: String,
    /// why the land rule is switched off (empty: it runs; `devhub land rule on|off`): off, no
    /// landing runs it and the master neither builds nor ticks its binary ([`crate::gate`])
    pub land_rule_off: String,
    /// the land rule's ledger witness as the last landing left it ([`crate::gate::witness_of`];
    /// empty: none yet), handed to its next run; the user's `land rule off` drops it, so the first
    /// landing after `on` starts a fresh one
    pub land_witness: String,
    /// the merge bot's last result per lane half (`sync/lanes.rs`'s lanes, as their JSON)
    pub merges: SharedVec<Value>,
    /// the branches the merge bot keeps off (`devhub hold`): (branch, why)
    pub held: Vec<(String, String)>,
    /// the last pre-warm record per node (`sync/prewarm.rs`)
    pub prewarm: SharedVec<Value>,
    /// each Mac node's dock build: on or off, asked, its last run (`orch/dockbuild.rs`'s JSON)
    pub dockbuild: SharedVec<Value>,
    /// the JIT warm plan, spares and running legs (`orch/warm.rs`'s, as its JSON): a master
    /// restart takes each leg back on its lease
    pub warm: Option<Value>,
}

impl Doc {
    pub fn to_value(&self) -> Value { object(FIELDS.iter(), |f| (f.value)(self)) }

    pub fn from_value(v: &Value) -> Doc {
        let ve = v.get("verify");
        let al = v.get("allapps");
        Doc {
            devhub_shadow: flag(Some(v), "DEVHUB_SHADOW", false),
            verify: Verify {
                on: flag(ve, "on", true),
                verified: arr(ve, "verified").iter().map(|t| Tip { pair: Pair::from_value(t.get("pair")), at_ms: uint(Some(t), "at_ms"), diff: text(Some(t), "diff") }).collect(),
                failures: arr(ve, "failures").iter().map(failure_from).collect(),
                run: ve.and_then(|x| x.get("run")).filter(|r| !r.is_null()).map(run_from),
                last_full_ms: uint(ve, "last_full_ms"),
                asked: arr(ve, "asked").iter().map(|q| Asked { pair: q.get("pair").filter(|p| !p.is_null()).map(|p| Pair::from_value(Some(p))), dry: flag(Some(q), "dry", false), full: flag(Some(q), "full", false) }).collect(),
                failing: ve.and_then(|x| x.get("failing")).filter(|f| !f.is_null()).map(failing_from),
            },
            jitlegs: jitlegs_from(v.get("jitlegs")),
            upstream: match v.get("upstream") {
                Some(Value::Obj(entries)) => entries.iter().map(|(name, u)| (name.clone(), upstream_from(u))).collect(),
                _ => Default::default(),
            },
            allapps: Allapps {
                on: flag(al, "on", true),
                last: al.and_then(|x| x.get("last")).filter(|r| !r.is_null()).map(allapps_from),
                running: al.and_then(|x| x.get("running")).filter(|r| !r.is_null()).map(allapps_from),
                asked: flag(al, "asked", false),
            },
            after: arr(Some(v), "after").iter().map(waiter_from).collect(),
            after_next: uint(Some(v), "after_next"),
            pushes: arr(Some(v), "pushes").iter().map(|p| Pushed { pair: Pair::from_value(p.get("pair")), commit: text(Some(p), "commit"), origin_was: text(Some(p), "origin_was"), at_ms: uint(Some(p), "at_ms"), files: uint(Some(p), "files") as u32 }).collect(),
            ci: ci_from(v.get("ci")),
            lanes: arr(Some(v), "lanes").iter().map(|l| {
                let o = Some(l);
                LaneRec { name: text(o, "name"), path: text(o, "path"), branch: text(o, "branch"), cbranch: text(o, "cbranch"), created_ms: uint(o, "created_ms"), adopted: flag(o, "adopted", false), state: text(o, "state"), landed_ms: uint(o, "landed_ms"), active_ms: uint(o, "active_ms"), dirs_ms: uint(o, "dirs_ms"), agent_ms: uint(o, "agent_ms"), keep: flag(o, "keep", false), waited: flag(o, "waited", false), first: flag(o, "first", false), parked: text(o, "parked"), ended_ms: uint(o, "ended_ms"), note: text(o, "note") }
            }).collect(),
            shows: arr(Some(v), "shows").iter().map(show_from).collect(),
            shows_next: uint(Some(v), "shows_next"),
            lives: arr(Some(v), "lives").iter().map(live_state_from).collect(),
            lives_next: uint(Some(v), "lives_next"),
            land_next: uint(Some(v), "land_next"),
            jobs: arr(Some(v), "jobs").iter().map(job_from).collect(),
            submissions: arr(Some(v), "submissions").iter().map(|r| (text(Some(r), "id"), text(Some(r), "result"))).collect(),
            jobs_next: uint(Some(v), "jobs_next"),
            batches_next: uint(Some(v), "batches_next"),
            snaps_next: uint(Some(v), "snaps_next"),
            land: arr(Some(v), "land").to_vec().into(),
            land_paused: text(Some(v), "land_paused"),
            land_rule_off: text(Some(v), "land_rule_off"),
            land_witness: text(Some(v), "land_witness"),
            merges: arr(Some(v), "merges").to_vec().into(),
            held: arr(Some(v), "held").iter().map(|h| (text(Some(h), "branch"), text(Some(h), "why"))).filter(|(b, _): &(String, String)| !b.is_empty()).collect(),
            prewarm: arr(Some(v), "prewarm").to_vec().into(),
            dockbuild: arr(Some(v), "dockbuild").to_vec().into(),
            warm: v.get("warm").filter(|w| !matches!(w, Value::Null)).cloned(),
        }
    }

    pub fn parse(text: &str) -> Option<Doc> {
        makepad_strict_json::parse_depth(text.as_bytes(), 16).ok().filter(|v| matches!(v, Value::Obj(_))).map(|v| Doc::from_value(&v))
    }

    /// One section's JSON (`verify`, `jitlegs`, `allapps`, `after`, `pushes`, `lanes`, `shows`, `lives`, `jobs`), or the whole document.
    pub fn section(&self, name: Option<&str>) -> Option<String> {
        let Some(name) = name else { return Some(self.to_value().to_json()) };
        object(FIELDS.iter().filter(|f| f.path.0 == name), |f| (f.value)(self)).get(name).map(|v| v.to_json())
    }

    /// Keeps the lists bounded (finished entries go first).
    fn trim(&mut self, durable_live: impl Fn(&Live) -> bool) {
        // a retry comes within minutes: the newest receipts answer it (ids start with their time)
        while self.submissions.len() > JOBS_KEEP {
            self.submissions.pop_first();
        }
        if self.ci.runs.len() > KEEP {
            let excess = self.ci.runs.len() - KEEP;
            self.ci.runs.drain(..excess);
        }
        // Prefer to keep a parked hold's cold-start note. Both groups are oldest first.
        // Keep unarchived versions until disk_value writes them, even if that leaves more than KEEP.
        let history = |x: &Live| !x.active() && x.resume_after.is_empty() && x.resume_on_save.is_empty();
        let mut excess = self.lives.iter().filter(|x| history(x)).count().saturating_sub(KEEP);
        for plain in [true, false] {
            if excess == 0 { break; }
            self.lives.retain(|x| {
                if excess > 0 && history(x) && x.held.is_empty() == plain && durable_live(x) {
                    excess -= 1;
                    return false;
                }
                true
            });
        }
        let jobs_done = self.jobs.iter().filter(|j| j.done()).count();
        if jobs_done > JOBS_KEEP {
            let mut drop = jobs_done - JOBS_KEEP;
            let pending: std::collections::HashSet<CompactStr> = self.jobs.iter().filter(|j| (j.shadow || !j.live_sample.is_empty()) && !j.shadow_recorded).flat_map(|j| [j.id.clone(), j.shadow_job.clone()]).collect();
            self.jobs.retain(|j| {
                let old = drop > 0 && j.done() && !pending.contains(j.id.as_str());
                if old {
                    drop -= 1;
                }
                !old
            });
        }
        let done = self.after.iter().filter(|w| !matches!(w.state.as_str(), "waiting" | "running")).count();
        if done > KEEP {
            let mut drop = done - KEEP;
            self.after.retain(|w| {
                let old = drop > 0 && !matches!(w.state.as_str(), "waiting" | "running");
                if old {
                    drop -= 1;
                }
                !old
            });
        }
    }
}

fn int(n: u64) -> Value {
    Value::Int(n.min(i64::MAX as u64) as i64)
}

fn s(v: impl AsRef<str>) -> Value {
    Value::Str(v.as_ref().into())
}

/// The text at `k` (empty: none), as the field that takes it holds it.
fn text<T: for<'a> From<&'a str>>(v: Option<&Value>, k: &str) -> T {
    v.and_then(|v| v.get(k)).and_then(|x| x.as_str()).unwrap_or("").into()
}

fn uint(v: Option<&Value>, k: &str) -> u64 {
    v.and_then(|v| v.get(k)).and_then(|x| x.as_u64()).unwrap_or(0)
}

fn flag(v: Option<&Value>, k: &str, default: bool) -> bool {
    v.and_then(|v| v.get(k)).and_then(|x| x.as_bool()).unwrap_or(default)
}

fn arr<'a>(v: Option<&'a Value>, k: &str) -> &'a [Value] {
    v.and_then(|v| v.get(k)).and_then(|x| x.as_arr()).unwrap_or(&[])
}

fn strs(v: &[String]) -> Value {
    Value::Arr(v.iter().map(s).collect())
}

fn strs_from(v: Option<&Value>, k: &str) -> Vec<String> {
    arr(v, k).iter().filter_map(|x| x.as_str().map(str::to_string)).collect()
}

fn tip_value(t: &Tip) -> Value {
    obj(vec![("pair", t.pair.to_value()), ("at_ms", int(t.at_ms)), ("diff", s(&t.diff))])
}

fn leg_value(l: &Leg) -> Value {
    obj(vec![("name", s(&l.name)), ("state", s(&l.state)), ("lease", s(&l.lease)), ("node", s(&l.node)), ("summary", s(&l.summary)), ("errors", strs(&l.errors)), ("log", s(&l.log)), ("run_n", int(l.run_n))])
}

fn leg_from(v: &Value) -> Leg {
    let v = Some(v);
    Leg { name: text(v, "name"), state: text(v, "state"), lease: text(v, "lease"), node: text(v, "node"), summary: text(v, "summary"), errors: strs_from(v, "errors"), log: text(v, "log"), run_n: uint(v, "run_n") }
}

fn failure_value(f: &Failure) -> Value { failure_value_of(f, &f.legs) }

fn failure_value_of(f: &Failure, legs: &[Leg]) -> Value {
    let blame = f.blame.as_ref().map_or(Value::Null, |b| obj(vec![("repo", s(&b.repo)), ("sha", s(&b.sha)), ("subject", s(&b.subject)), ("good", b.good.to_value()), ("bad", b.bad.to_value())]));
    obj(vec![("pair", f.pair.to_value()), ("at_ms", int(f.at_ms)), ("blame", blame), ("unresolved", s(&f.unresolved)), ("legs", Value::Arr(legs.iter().map(leg_value).collect()))])
}

fn failure_from(v: &Value) -> Failure {
    let b = v.get("blame").filter(|b| !b.is_null());
    Failure {
        pair: Pair::from_value(v.get("pair")),
        at_ms: uint(Some(v), "at_ms"),
        blame: b.map(|b| Blame { repo: text(Some(b), "repo"), sha: text(Some(b), "sha"), subject: text(Some(b), "subject"), good: Pair::from_value(b.get("good")), bad: Pair::from_value(b.get("bad")) }),
        unresolved: text(Some(v), "unresolved"),
        legs: arr(Some(v), "legs").iter().map(leg_from).collect(),
    }
}

fn failing_value(f: &Failing) -> Value {
    obj(vec![
        ("pair", f.pair.to_value()),
        ("legs", Value::Arr(f.legs.iter().map(leg_value).collect())),
        ("gated", Value::Arr(f.gated.iter().map(|(p, v)| obj(vec![("pair", p.to_value()), ("verdict", s(v))])).collect())),
        ("old", f.old.as_ref().map_or(Value::Null, |o| strs(o))),
    ])
}

fn failing_from(v: &Value) -> Failing {
    let o = Some(v);
    Failing { pair: Pair::from_value(v.get("pair")), legs: arr(o, "legs").iter().map(leg_from).collect(), gated: arr(o, "gated").iter().map(|g| (Pair::from_value(g.get("pair")), text(Some(g), "verdict"))).collect(), old: v.get("old").filter(|x| !x.is_null()).map(|_| strs_from(o, "old")) }
}

fn run_value(r: &Run) -> Value {
    obj(vec![
        ("id", s(&r.id)),
        ("pair", r.pair.to_value()),
        ("started_ms", int(r.started_ms)),
        ("diff", s(&r.diff)),
        ("dry", Value::Bool(r.dry)),
        ("purpose", s(&r.purpose)),
        ("legs", Value::Arr(r.legs.iter().map(leg_value).collect())),
        ("asked", Value::Bool(r.asked)),
        ("tries", int(r.tries as u64)),
    ])
}

fn run_from(v: &Value) -> Run {
    let o = Some(v);
    Run { id: text(o, "id"), pair: Pair::from_value(v.get("pair")), started_ms: uint(o, "started_ms"), diff: text(o, "diff"), dry: flag(o, "dry", false), purpose: text(o, "purpose"), legs: arr(o, "legs").iter().map(leg_from).collect(), asked: flag(o, "asked", false), tries: uint(o, "tries") as u32 }
}

pub(crate) fn jitlegs_run_value(r: &JitLegsRun) -> Value { jitlegs_run_value_of(r, &r.legs) }

fn jitlegs_run_value_of(r: &JitLegsRun, legs: &[Leg]) -> Value {
    obj(vec![("pair", r.pair.to_value()), ("started_ms", int(r.started_ms)), ("ended_ms", int(r.ended_ms)), ("legs", Value::Arr(legs.iter().map(leg_value).collect()))])
}

fn jitlegs_run_from(v: &Value) -> JitLegsRun {
    let o = Some(v);
    JitLegsRun { pair: Pair::from_value(v.get("pair")), started_ms: uint(o, "started_ms"), ended_ms: uint(o, "ended_ms"), legs: arr(o, "legs").iter().map(leg_from).collect() }
}

fn jitlegs_from(v: Option<&Value>) -> JitLegs {
    JitLegs { runs: arr(v, "runs").iter().map(jitlegs_run_from).collect(), asked: flag(v, "asked", false) }
}

fn allapps_value(r: &AllappsRun) -> Value {
    obj(vec![
        ("pair", r.pair.to_value()),
        ("at_ms", int(r.at_ms)),
        ("secs", int(r.secs)),
        ("verdict", s(&r.verdict)),
        ("errors", Value::Arr(r.errors.iter().map(|e| obj(vec![("pkg", s(&e.pkg)), ("errors", int(e.errors as u64)), ("first", strs(&e.first))])).collect())),
        ("lease", s(&r.lease)),
        ("node", s(&r.node)),
        ("log", s(&r.log)),
        ("run_n", int(r.run_n)),
    ])
}

fn allapps_from(v: &Value) -> AllappsRun {
    let o = Some(v);
    AllappsRun {
        pair: Pair::from_value(v.get("pair")),
        at_ms: uint(o, "at_ms"),
        secs: uint(o, "secs"),
        verdict: text(o, "verdict"),
        errors: arr(o, "errors").iter().map(|e| PkgErrors { pkg: text(Some(e), "pkg"), errors: uint(Some(e), "errors") as u32, first: strs_from(Some(e), "first") }).collect(),
        lease: text(o, "lease"),
        node: text(o, "node"),
        log: text(o, "log"),
        run_n: uint(o, "run_n"),
    }
}

pub(crate) fn upstream_value(u: &Upstream) -> Value {
    let running = u.running.as_ref().map(|r| obj(vec![
        ("name", s(&r.name)), ("recipe", s(&r.recipe)), ("old", s(&r.old)), ("new", s(&r.new)),
        ("lane", s(&r.lane)), ("step", s(r.step.word())), ("round", int(r.round.into())),
        ("stop", r.stop.as_ref().map_or(Value::Null, |(class, report)| obj(vec![("class", s(class)), ("report", s(report))]))),
        ("accepted", strs(&r.accepted)), ("review_items", strs(&r.review_items)), ("stopped_at", r.stopped_at.map_or(Value::Null, |step| s(step.word()))), ("trailers", strs(&r.trailers)), ("jobs", strs(&r.jobs)),
        ("landing", r.landing.as_ref().map_or(Value::Null, s)), ("at_ms", int(r.at_ms)), ("log", s(&r.log)),
        ("pack_only", Value::Bool(r.pack_only)), ("no_land", Value::Bool(r.no_land)), ("commit_parent", s(&r.commit_parent)), ("gated_tree", s(&r.gated_tree)),
        ("sync_commit", s(&r.sync_commit)), ("same_pin_base", s(&r.same_pin_base)),
        ("driver_pid", r.driver_pid.map_or(Value::Null, |pid| int(pid.into()))),
    ]));
    obj(vec![("recipe", s(&u.recipe)), ("on", Value::Bool(u.on)), ("every_h", int(u.every_h.into())),
        ("handin_auto", Value::Bool(u.handin_auto)), ("last_pin", s(&u.last_pin)),
        ("last_at_ms", int(u.last_at_ms)), ("running", running.unwrap_or(Value::Null))])
}

pub(crate) fn upstream_from(v: &Value) -> Upstream {
    let running = v.get("running").filter(|r| !r.is_null()).map(|r| {
        let word: String = text(Some(r), "step");
        // Store::open rejects an unknown step. A read-only view of damaged state stays parked.
        let step = Step::parse(&word).unwrap_or(Step::Parked);
        UpstreamRun {
            name: text(Some(r), "name"), recipe: text(Some(r), "recipe"), old: text(Some(r), "old"),
            new: text(Some(r), "new"), lane: text(Some(r), "lane"), step, round: uint(Some(r), "round") as u32,
            stop: r.get("stop").filter(|s| !s.is_null()).map(|s| (text(Some(s), "class"), text(Some(s), "report"))),
            accepted: strs_from(Some(r), "accepted"), review_items: strs_from(Some(r), "review_items"), stopped_at: r.get("stopped_at").and_then(Value::as_str).and_then(Step::parse), trailers: strs_from(Some(r), "trailers"), jobs: strs_from(Some(r), "jobs"),
            landing: r.get("landing").and_then(Value::as_str).map(str::to_string),
            at_ms: uint(Some(r), "at_ms"), log: text(Some(r), "log"),
            pack_only: flag(Some(r), "pack_only", false), no_land: flag(Some(r), "no_land", false), commit_parent: text(Some(r), "commit_parent"), gated_tree: text(Some(r), "gated_tree"),
            sync_commit: text(Some(r), "sync_commit"), same_pin_base: text(Some(r), "same_pin_base"),
            driver_pid: r.get("driver_pid").and_then(Value::as_u64).and_then(|pid| u32::try_from(pid).ok()),
        }
    });
    Upstream { recipe: text(Some(v), "recipe"), on: flag(Some(v), "on", false),
        every_h: uint(Some(v), "every_h") as u32, handin_auto: flag(Some(v), "handin_auto", false),
        last_pin: text(Some(v), "last_pin"), last_at_ms: uint(Some(v), "last_at_ms"), running }
}

fn waiter_value(w: &Waiter) -> Value {
    obj(vec![
        ("id", s(&w.id)),
        ("cond", w.cond.to_value()),
        ("cmd", strs(&w.cmd)),
        ("by", s(&w.by)),
        ("added_ms", int(w.added_ms)),
        ("state", s(&w.state)),
        ("fired_ms", int(w.fired_ms)),
        ("exit", w.exit.map_or(Value::Null, |e| Value::Int(e as i64))),
        ("note", s(&w.note)),
        ("log", s(&w.log)),
    ])
}

fn waiter_from(v: &Value) -> Waiter {
    let o = Some(v);
    Waiter {
        id: text(o, "id"),
        cond: Cond::from_value(v.get("cond")),
        cmd: strs_from(o, "cmd"),
        by: text(o, "by"),
        added_ms: uint(o, "added_ms"),
        state: text(o, "state"),
        fired_ms: uint(o, "fired_ms"),
        exit: v.get("exit").and_then(|e| e.as_i64()).map(|e| e as i32),
        note: text(o, "note"),
        log: text(o, "log"),
    }
}

pub fn lane_value(l: &LaneRec) -> Value {
    obj(vec![
        ("name", s(&l.name)),
        ("path", s(&l.path)),
        ("branch", s(&l.branch)),
        ("cbranch", s(&l.cbranch)),
        ("created_ms", int(l.created_ms)),
        ("adopted", Value::Bool(l.adopted)),
        ("state", s(&l.state)),
        ("landed_ms", int(l.landed_ms)),
        ("active_ms", int(l.active_ms)),
        ("dirs_ms", int(l.dirs_ms)),
        ("agent_ms", int(l.agent_ms)),
        ("keep", Value::Bool(l.keep)),
        ("waited", Value::Bool(l.waited)),
        ("first", Value::Bool(l.first)),
        ("parked", s(&l.parked)),
        ("ended_ms", int(l.ended_ms)),
        ("note", s(&l.note)),
    ])
}

fn panic_value(p: &Option<JobPanic>) -> Value {
    p.as_ref().map_or(Value::Null, |p| obj(vec![("id", s(&p.id)), ("pid", int(p.pid as u64)), ("message", s(&p.message)), ("thread", s(&p.thread)), ("location", s(&p.location)), ("at_ms", int(p.at_ms))]))
}

fn panic_from(v: Option<&Value>) -> Option<JobPanic> {
    let p = v.filter(|p| !p.is_null())?;
    Some(JobPanic { id: text(Some(p), "id"), pid: uint(Some(p), "pid") as u32, message: text(Some(p), "message"), thread: text(Some(p), "thread"), location: text(Some(p), "location"), at_ms: uint(Some(p), "at_ms") })
}

fn live_tests_value(t: &LiveTests) -> Value {
    obj(vec![("edit", s(&t.edit)), ("group", int(t.group)), ("ran", int(t.ran)), ("passed", int(t.passed)), ("failed", int(t.failed)), ("ignored", int(t.ignored)), ("skipped", int(t.skipped)), ("selected", s(&t.selected)), ("failures", strs(&t.failures)), ("stale", strs(&t.stale)), ("ms", Value::F64(t.ms)), ("compile_ms", Value::F64(t.compile_ms)), ("restarted", Value::Bool(t.restarted)), ("items_changed", t.patch.map_or(Value::Null, |p| int(p.0))), ("fns_installed", t.patch.map_or(Value::Null, |p| int(p.1))), ("warnings", Value::Arr(t.warnings.iter().map(|(line, mine)| Value::Arr(vec![s(line), Value::Bool(*mine)])).collect()))])
}

pub fn live_tests_from(v: &Value) -> Option<LiveTests> {
    let edit = v.get("edit").map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_json())).unwrap_or_default();
    // Initial runs and some restarts have no patch compile time.
    let compile_ms = match v.get("compile_ms") { None | Some(Value::Null) => 0.0, Some(v) => f64_of(v)? };
    Some(LiveTests { edit: edit.into(), group: v.get("group")?.as_u64()?, ran: v.get("ran")?.as_u64()?, passed: v.get("passed")?.as_u64()?, failed: v.get("failed")?.as_u64()?, ignored: uint(Some(v), "ignored"), skipped: uint(Some(v), "skipped"), selected: text(Some(v), "selected"), failures: strs_from(Some(v), "failures"), stale: strs_from(Some(v), "stale"), ms: v.get("ms").and_then(f64_of)?, compile_ms, restarted: flag(Some(v), "restarted", false), patch: v.get("items_changed").and_then(Value::as_u64).zip(v.get("fns_installed").and_then(Value::as_u64)), warnings: v.get("warnings").and_then(Value::as_arr).unwrap_or(&[]).iter().filter_map(|w| match w.as_arr()? { [line, mine] => Some((line.as_str()?.to_string(), mine.as_bool()?)), _ => None }).collect() })
}

pub fn live_value(x: &Live) -> Value {
    let mut value = live_state_value(x);
    if let Some(patch) = &x.patch {
        if let Value::Obj(fields) = &mut value {
            if let Some((_, Value::Obj(fields))) = fields.iter_mut().find(|(k, _)| k == "patch") {
                fields.push(("output".into(), s(if patch.output.is_empty() { patch.output_ref.read().unwrap_or_else(|e| format!("live log: {e}")) } else { patch.output.clone() })));
                fields.push(("reason".into(), s(if patch.reason.is_empty() { patch.reason_ref.read().unwrap_or_else(|e| format!("live log: {e}")) } else { patch.reason.clone() })));
            }
        }
    }
    value
}

fn live_state_value(x: &Live) -> Value {
    let patch = x.patch.as_ref().map_or(Value::Null, |p| {
        obj(vec![("files", strs(&p.files)), ("edit", s(&p.edit)), ("group", p.group.map_or(Value::Null, int)), ("seq", int(p.seq)), ("cursor", s(&p.cursor)), ("edit_ms", int(p.edit_ms)), ("called_ms", int(p.called_ms)), ("answered_ms", int(p.answered_ms)), ("queued_ms", int(p.queued_ms)), ("behind", s(&p.behind)), ("shipped_ms", int(p.shipped_ms)), ("patches_at_ship", p.patches_at_ship.map_or(Value::Null, int)), ("outcome", s(&p.outcome)), ("outcome_ms", int(p.outcome_ms)), ("frame_ms", int(p.frame_ms)), ("tests", p.tests.as_ref().map_or(Value::Null, live_tests_value)), ("verdict_ms", int(p.verdict_ms)),  ("log_start", int(p.log_start)), ("log_end", int(p.log_end)), ("output_ref", p.output_ref.to_value()), ("reason_ref", p.reason_ref.to_value()), ("retried", Value::Bool(p.retried)), ("jit_error", int(p.jit_error)), ("jit_notice", s(&p.jit_notice)), ("startup_outcome", p.startup_outcome.as_ref().map_or(Value::Null, |o| s(o)))])
    });
    obj(vec![
        ("id", s(&x.id)),
        ("run_n", int(x.run_n)),
        ("run_log_start", int(x.run_log_start)),
        ("jit_restart", x.jit_restart.as_ref().map_or(Value::Null, |(key, why)| obj(vec![("key", s(key)), ("why", s(why))]))),
        ("ask", s(&x.ask)),
        ("ask_after", int(x.ask_after)),
        ("sources", Value::Obj(x.sources.iter().map(|(k, v)| (k.clone(), s(v))).collect())),
        ("app", s(&x.app)),
        ("test", Value::Bool(x.test)),
        ("offline", Value::Bool(x.offline)),
        ("test_args", strs(&x.test_args)),
        ("env", Value::Arr(x.env.iter().map(|(k, v)| Value::Arr(vec![s(k), s(v)])).collect())),
        ("also", strs(&x.also)),
        ("home", s(&x.home)),
        ("home_dir", s(&x.home_dir)),
        ("work_dir", s(&x.work_dir)),
        ("box_home", s(&x.box_home)),
        ("lane", s(&x.lane)),
        ("src", s(&x.src)),
        ("cost", s(&x.cost)),
        ("est_min", x.est_min.map_or(Value::Null, Value::F64)),
        ("cores", x.cores.map_or(Value::Null, Value::F64)),
        ("ram_gb", x.ram_gb.map_or(Value::Null, Value::F64)),
        ("class", s(&x.class)),
        ("priority", s(&x.priority)),
        ("loader", s(&x.loader)),
        ("agent", s(&x.agent)),
        ("tree", s(&x.tree)),
        ("rev", s(&x.rev)),
        ("needs", s(&x.needs)),
        ("pin", s(&x.pin)),
        ("avoid", s(&x.avoid)),
        ("series", s(&x.series)),
        ("pin_why", s(&x.pin_why)),
        ("joins", s(&x.joins)),
        ("set", s(&x.set)),
        ("resume_after", s(&x.resume_after)),
        ("resume_on_save", s(&x.resume_on_save)),
        ("visible", Value::Bool(x.visible)),
        ("timed", Value::Bool(x.timed)),
        ("lease", s(&x.lease)),
        ("node", s(&x.node)),
        ("pid", int(x.pid as u64)),
        ("run_pid", int(x.run_pid as u64)),
        ("state", s(&x.state)),
        ("started_ms", int(x.started_ms)),
        ("touched_ms", int(x.touched_ms)),
        ("last_act", s(&x.last_act)),
        ("last_act_ms", int(x.last_act_ms)),
        ("left_ms", int(x.left_ms)),
        ("held", s(&x.held)),
        ("kept_by", s(&x.kept_by)),
        ("kept_ms", int(x.kept_ms)),
        ("ended_ms", int(x.ended_ms)),
        ("patch", patch),
        ("restart_since_ms", int(x.restart_since_ms)),
        ("restart_saves", int(x.restart_saves)),
        ("restart_why", s(&x.restart_why)),
        ("panic", panic_value(&x.panic)),
        ("log", s(&x.log)),
        ("note", s(&x.note)),
    ])
}

pub fn live_from(v: &Value) -> Live {
    let mut live = live_state_from(v);
    if let Some(p) = &mut live.patch {
        p.output = text(v.get("patch"), "output");
        p.reason = text(v.get("patch"), "reason");
    }
    live
}

fn live_state_from(v: &Value) -> Live {
    let o = Some(v);
    let p = v.get("patch").filter(|p| !p.is_null());
    Live {
        id: text(o, "id"),
        run_n: uint(o, "run_n"),
        run_log_start: uint(o, "run_log_start"),
        jit_restart: v.get("jit_restart").filter(|r| !r.is_null()).map(|r| (text(Some(r), "key"), text(Some(r), "why"))),
        ask: text(o, "ask"),
        ask_after: uint(o, "ask_after"),
        sources: match v.get("sources") { Some(Value::Obj(fields)) => fields.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string()))).collect(), _ => Default::default() },
        app: text(o, "app"),
        test: flag(o, "test", false),
        offline: flag(o, "offline", false),
        test_args: strs_from(o, "test_args"),
        env: arr(o, "env").iter().filter_map(|pair| {
            let [k, v] = pair.as_arr()? else { return None };
            Some((k.as_str()?.to_string(), v.as_str()?.to_string()))
        }).collect(),
        also: strs_from(o, "also"),
        home: text(o, "home"),
        home_dir: text(o, "home_dir"),
        work_dir: text(o, "work_dir"),
        box_home: text(o, "box_home"),
        lane: text(o, "lane"),
        src: text(o, "src"),
        cost: text(o, "cost"),
        est_min: v.get("est_min").and_then(crate::lease::num),
        cores: v.get("cores").and_then(crate::lease::num),
        ram_gb: v.get("ram_gb").and_then(crate::lease::num),
        class: text(o, "class"),
        priority: text(o, "priority"),
        loader: text(o, "loader"),
        agent: text(o, "agent"),
        tree: text(o, "tree"),
        rev: text(o, "rev"),
        needs: text(o, "needs"),
        pin: text(o, "pin"),
        avoid: text(o, "avoid"),
        series: text(o, "series"),
        pin_why: text(o, "pin_why"),
        joins: text(o, "joins"),
        set: text(o, "set"),
        resume_after: text(o, "resume_after"),
        resume_on_save: text(o, "resume_on_save"),
        visible: flag(o, "visible", false),
        timed: flag(o, "timed", false),
        lease: text(o, "lease"),
        node: text(o, "node"),
        pid: uint(o, "pid") as u32,
        run_pid: uint(o, "run_pid") as u32,
        state: text(o, "state"),
        started_ms: uint(o, "started_ms"),
        touched_ms: uint(o, "touched_ms"),
        last_act: text(o, "last_act"),
        last_act_ms: uint(o, "last_act_ms"),
        left_ms: uint(o, "left_ms"),
        held: text(o, "held"),
        kept_by: text(o, "kept_by"),
        kept_ms: uint(o, "kept_ms"),
        ended_ms: uint(o, "ended_ms"),
        patch: p.map(|p| LivePatch { files: strs_from(Some(p), "files"), edit: text(Some(p), "edit"), group: p.get("group").and_then(Value::as_u64), seq: uint(Some(p), "seq"), cursor: text(Some(p), "cursor"), edit_ms: uint(Some(p), "edit_ms"), called_ms: uint(Some(p), "called_ms"), answered_ms: uint(Some(p), "answered_ms"), queued_ms: uint(Some(p), "queued_ms"), behind: text(Some(p), "behind"), shipped_ms: uint(Some(p), "shipped_ms"), patches_at_ship: p.get("patches_at_ship").and_then(Value::as_u64), outcome: text(Some(p), "outcome"), outcome_ms: uint(Some(p), "outcome_ms"), frame_ms: uint(Some(p), "frame_ms"), tests: p.get("tests").and_then(live_tests_from), verdict_ms: uint(Some(p), "verdict_ms"), log_start: uint(Some(p), "log_start"), log_end: uint(Some(p), "log_end"), output: String::new(), output_ref: TextRef::from_value(p.get("output_ref")), reason_ref: TextRef::from_value(p.get("reason_ref")), retried: flag(Some(p), "retried", false), jit_error: uint(Some(p), "jit_error"), jit_notice: text(Some(p), "jit_notice"), startup_outcome: p.get("startup_outcome").and_then(Value::as_str).map(Into::into), reason: String::new() }),
        restart_since_ms: uint(o, "restart_since_ms"),
        restart_saves: uint(o, "restart_saves"),
        restart_why: text(o, "restart_why"),
        panic: panic_from(v.get("panic")),
        log: text(o, "log"),
        note: text(o, "note"),
    }
}

pub fn show_value(x: &Show) -> Value {
    obj(vec![
        ("id", s(&x.id)),
        ("pinned", Value::Bool(x.pinned)),
        ("launch_ms", int(x.launch_ms)),
        ("stages", s(&x.stages)),
        ("args", strs(&x.args)),
        ("app", s(&x.app)),
        ("device", s(&x.device)),
        ("state", s(&x.state)),
        ("cond", x.cond.to_value()),
        ("pid", int(x.pid as u64)),
        ("sha", s(&x.sha)),
        ("main", s(&x.main)),
        ("held", s(&x.held)),
        ("restart", s(&x.restart)),
        ("restart_since", s(&x.restart_since)),
        ("ran_before", s(&x.ran_before)),
        ("took_red", strs(&x.took_red)),
        ("added_ms", int(x.added_ms)),
        ("started_ms", int(x.started_ms)),
        ("ended_ms", int(x.ended_ms)),
        ("exit", x.exit.map_or(Value::Null, |e| Value::Int(e as i64))),
        ("panic", panic_value(&x.panic)),
        ("by", s(&x.by)),
        ("log", s(&x.log)),
        ("note", s(&x.note)),
        ("log_read", int(x.log_read)),
        ("log_said", strs(&x.log_said)),
        ("events_said", strs(&x.events_said)),
    ])
}

pub fn show_from(v: &Value) -> Show {
    let o = Some(v);
    Show {
        id: text(o, "id"),
        pinned: flag(o, "pinned", false),
        launch_ms: uint(o, "launch_ms"),
        stages: text(o, "stages"),
        args: strs_from(o, "args"),
        app: text(o, "app"),
        device: text(o, "device"),
        state: text(o, "state"),
        cond: Cond::from_value(v.get("cond")),
        pid: uint(o, "pid") as u32,
        sha: text(o, "sha"),
        main: text(o, "main"),
        held: text(o, "held"),
        restart: text(o, "restart"),
        restart_since: text(o, "restart_since"),
        ran_before: text(o, "ran_before"),
        took_red: strs_from(o, "took_red"),
        added_ms: uint(o, "added_ms"),
        started_ms: uint(o, "started_ms"),
        ended_ms: uint(o, "ended_ms"),
        exit: v.get("exit").and_then(|e| e.as_i64()).map(|e| e as i32),
        panic: panic_from(v.get("panic")),
        by: text(o, "by"),
        log: text(o, "log"),
        note: text(o, "note"),
        log_read: uint(o, "log_read"),
        log_said: strs_from(o, "log_said"),
        events_said: strs_from(o, "events_said"),
    }
}

pub fn job_value(j: &Job) -> Value {
    let panic = j.panic.as_ref().map_or(Value::Null, |p| obj(vec![("id", s(&p.id)), ("pid", int(p.pid as u64)), ("message", s(&p.message)), ("thread", s(&p.thread)), ("location", s(&p.location)), ("at_ms", int(p.at_ms))]));
    obj(vec![
        ("id", s(&j.id)),
        ("batch", s(&j.batch)),
        ("lane", s(&j.lane)),
        ("src", s(&j.src)),
        ("cost", s(&j.cost)),
        ("est_min", j.est_min.map_or(Value::Null, Value::F64)),
        ("cores", j.cores.map_or(Value::Null, Value::F64)),
        ("ram_gb", j.ram_gb.map_or(Value::Null, Value::F64)),
        ("whole", Value::Bool(j.whole)),
        ("hand_in", Value::Bool(j.hand_in)),
        ("windows", Value::Bool(j.windows)),
        ("class", s(&j.class)),
        ("priority", s(&j.priority)),
        ("loader", s(&j.loader)),
        ("agent", s(&j.agent)),
        ("kind", s(&j.kind)),
        ("needs", s(&j.needs)),
        ("node_pref", s(&j.node_pref)),
        ("series", s(&j.series)),
        ("prio", Value::Int(j.prio as i64)),
        ("rev", s(&j.rev)),
        ("repo_dir", s(&j.repo_dir)),
        ("snap", s(&j.snap)),
        ("snap_files", int(j.snap_files as u64)),
        ("source", s(&j.source)),
        ("run_n", int(j.run_n)),
        ("log_base", int(j.log_base)),
        ("attempts", int(j.attempts as u64)),
        ("again_ms", int(j.again_ms)),
        ("adopted", Value::Bool(j.adopted)),
        ("lost_on", strs(&j.lost_on)),
        ("granted_ms", int(j.granted_ms)),
        ("shipped_ms", int(j.shipped_ms)),
        ("first_out_ms", int(j.first_out_ms)),
        ("cmd", strs(&j.cmd)),
        ("cwd", s(&j.cwd)),
        ("holder", j.holder.map_or(Value::Null, |p| int(p as u64))),
        ("shadow", Value::Bool(j.shadow)),
        ("shadow_job", s(&j.shadow_job)),
        ("shadow_of", s(&j.shadow_of)),
        ("shadow_recorded", Value::Bool(j.shadow_recorded)),
        ("live_sample", s(&j.live_sample)),
        ("jit_error", s(&j.jit_error)),
        ("after", strs(&j.after)),
        ("state", s(&j.state)),
        ("submitted_ms", int(j.submitted_ms)),
        ("asked_ms", int(j.asked_ms)),
        ("started_ms", int(j.started_ms)),
        ("ended_ms", int(j.ended_ms)),
        ("lease", s(&j.lease)),
        ("node", s(&j.node)),
        ("exit", j.exit.map_or(Value::Null, |e| Value::Int(e as i64))),
        ("log", s(&j.log)),
        ("errors", strs(&j.errors)),
        ("tail", strs(&j.tail)),
        ("panic", panic),
        ("touched_ms", int(j.touched_ms)),
        ("released", Value::Bool(j.released)),
        ("waited_ms", int(j.waited_ms)),
        ("idle_told", s(&j.idle_told)),
        ("unquiet", s(&j.unquiet)),
        ("note", s(&j.note)),
    ])
}

pub fn job_from(v: &Value) -> Job {
    let o = Some(v);
    let p = v.get("panic").filter(|p| !p.is_null());
    Job {
        id: text(o, "id"),
        batch: text(o, "batch"),
        lane: text(o, "lane"),
        src: text(o, "src"),
        cost: text(o, "cost"),
        est_min: v.get("est_min").and_then(crate::lease::num),
        cores: v.get("cores").and_then(crate::lease::num),
        ram_gb: v.get("ram_gb").and_then(crate::lease::num),
        whole: flag(o, "whole", false),
        hand_in: flag(o, "hand_in", false),
        windows: flag(o, "windows", false),
        class: text(o, "class"),
        priority: text(o, "priority"),
        loader: text(o, "loader"),
        agent: text(o, "agent"),
        kind: text(o, "kind"),
        needs: text(o, "needs"),
        node_pref: text(o, "node_pref"),
        series: text(o, "series"),
        prio: v.get("prio").and_then(|x| x.as_i64()).unwrap_or(5) as i32,
        rev: text(o, "rev"),
        repo_dir: text(o, "repo_dir"),
        snap: text(o, "snap"),
        snap_files: uint(o, "snap_files") as u32,
        source: text(o, "source"),
        run_n: uint(o, "run_n"),
        log_base: uint(o, "log_base"),
        attempts: uint(o, "attempts") as u32,
        again_ms: uint(o, "again_ms"),
        adopted: flag(o, "adopted", false),
        lost_on: strs_from(o, "lost_on"),
        granted_ms: uint(o, "granted_ms"),
        shipped_ms: uint(o, "shipped_ms"),
        first_out_ms: uint(o, "first_out_ms"),
        cmd: strs_from(o, "cmd"),
        cwd: text(o, "cwd"),
        holder: v.get("holder").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()),
        shadow: flag(o, "shadow", false),
        shadow_job: text(o, "shadow_job"),
        shadow_of: text(o, "shadow_of"),
        shadow_recorded: flag(o, "shadow_recorded", false),
        live_sample: text(o, "live_sample"),
        jit_error: text(o, "jit_error"),
        after: strs_from(o, "after"),
        state: text(o, "state"),
        submitted_ms: uint(o, "submitted_ms"),
        asked_ms: uint(o, "asked_ms"),
        started_ms: uint(o, "started_ms"),
        ended_ms: uint(o, "ended_ms"),
        lease: text(o, "lease"),
        node: text(o, "node"),
        exit: v.get("exit").and_then(|e| e.as_i64()).map(|e| e as i32),
        log: text(o, "log"),
        errors: strs_from(o, "errors"),
        tail: strs_from(o, "tail"),
        panic: p.map(|p| JobPanic { id: text(Some(p), "id"), pid: uint(Some(p), "pid") as u32, message: text(Some(p), "message"), thread: text(Some(p), "thread"), location: text(Some(p), "location"), at_ms: uint(Some(p), "at_ms") }),
        touched_ms: uint(o, "touched_ms"),
        released: flag(o, "released", false),
        waited_ms: uint(o, "waited_ms"),
        idle_told: text(o, "idle_told"),
        unquiet: text(o, "unquiet"),
        note: text(o, "note"),
    }
}

fn pushed_value(p: &Pushed) -> Value {
    obj(vec![("pair", p.pair.to_value()), ("commit", s(&p.commit)), ("origin_was", s(&p.origin_was)), ("at_ms", int(p.at_ms)), ("files", int(p.files as u64))])
}

/// The master's workflow state. Writers serialize commits and readers share the last committed document.
pub struct Store {
    path: PathBuf,
    /// the machine its events name (the first open that knows it: the pre-warm board opens first
    /// and does not)
    machine: Mutex<String>,
    doc: Mutex<Versioned>,
    published: Mutex<Arc<Doc>>,
    #[cfg(test)]
    before_persist: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    signals: Mutex<std::collections::HashMap<String, Vec<std::sync::Weak<Signal>>>>,
    /// where [`Store::event`] goes: the master's stream (set by the first [`Store::open`]; a
    /// [`Store::open_quiet`] module that writes its section publishes its own records)
    publish: Mutex<Option<Publish>>,
    /// woken on every change and every [`Store::kick`]
    changed: Condvar,
    generation: Mutex<u64>,
}

struct Versioned {
    /// the committed document, the readers' too
    doc: Arc<Doc>,
    revision: u64,
    records: Records,
    history_len: u64,
    /// the committed document as written (without `revision` and `history_len`): what the next
    /// journal line is the edit of; Null before the first checkpoint
    disk: Value,
    /// `disk` is `doc` as this build renders it, not a file's text an earlier one may have written
    rendered: bool,
    /// the journal's committed bytes
    journal_len: u64,
}

/// The committed document at `home` as written (`state.json` replayed through its journal), for
/// a reader beside the master (`lane audit`, tests): a checkpoint between its two reads is read
/// again. None: no state yet.
pub fn committed(home: &Path) -> Result<Option<Value>, String> {
    let path = home.join("state.json");
    let mut tries = 0;
    loop {
        match journal::load(&path) {
            Ok(v) => return Ok(v.map(|(value, ..)| value)),
            Err(_) if tries < 3 => tries += 1,
            Err(e) => return Err(e),
        }
    }
}

/// A subscription belongs only to the requested job/session ids (or `jitlegs:runs`, the jitlegs
/// runs). Subscribe before reading.
#[derive(Default)]
pub struct Signal {
    generation: Mutex<u64>,
    changed: Condvar,
}
impl Signal {
    pub fn generation(&self) -> u64 { *self.generation.lock().unwrap() }
    pub fn wait(&self, seen: u64, duration: Duration) {
        let g = self.generation.lock().unwrap();
        let _ = self.changed.wait_timeout_while(g, duration, |g| *g == seen);
    }
    fn notify(&self) {
        *self.generation.lock().unwrap() += 1;
        self.changed.notify_all();
    }
}

/// Replace a durable file. Callers serialize snapshot creation and this write with one lock.
pub(crate) fn durable_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        let parent = path.parent().ok_or_else(|| std::io::Error::other("state path has no parent"))?;
        std::fs::create_dir_all(parent)?;
        let tmp = path.with_extension("new");
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(tmp, path)?;
        #[cfg(unix)]
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    };
    write().map_err(|e| format!("persist {}: {e}", path.display()))
}

/// The state files of before the one document; [`Store::open`] moves them in once, then deletes them.
pub const OLD_FILES: [&str; 5] = ["land.jsonl", "land.paused", "lanes.state", "lanes.held", "prewarm.state"];

impl Store {
    /// `<home>/state.json`: only a missing file starts empty; corrupt or unreadable state fails. ONE store per
    /// home in the process: the jobs, the landing train, the merge bot and the pre-warm board all
    /// write their sections into the same document (two stores on one file would undo each
    /// other's writes). The first open moves the old per-module files in ([`OLD_FILES`]) and
    /// deletes them.
    pub fn open(home: &Path, machine: &str, publish: Publish) -> Result<Arc<Store>, String> {
        Self::open_with(home, machine, Some(publish))
    }

    /// The same store for a module that only keeps its section (the landing train, the merge
    /// bot, the pre-warm board): the stream stays the one the master's open gave.
    pub fn open_quiet(home: &Path, machine: &str) -> Result<Arc<Store>, String> {
        Self::open_with(home, machine, None)
    }

    fn open_with(home: &Path, machine: &str, publish: Option<Publish>) -> Result<Arc<Store>, String> {
        static OPEN: Mutex<Vec<(PathBuf, std::sync::Weak<Store>)>> = Mutex::new(Vec::new());
        let path = home.join("state.json");
        let mut open = OPEN.lock().unwrap();
        open.retain(|(_, w)| w.strong_count() > 0);
        if let Some(s) = open.iter().find(|(p, _)| *p == path).and_then(|(_, w)| w.upgrade()) {
            if !machine.is_empty() {
                let mut m = s.machine.lock().unwrap();
                if m.is_empty() {
                    *m = machine.to_string();
                }
            }
            if let Some(p) = publish {
                let mut mine = s.publish.lock().unwrap();
                if mine.is_none() {
                    *mine = Some(p);
                }
            }
            return Ok(s);
        }
        let mut records = Vec::new();
        let (doc, disk, revision, history_len, journal_len) = match journal::load(&path)? {
            Some((value, revision, history_len, journal_len)) => (Doc::from_disk(value.clone(), &mut records)?, value, revision, history_len, journal_len),
            None => (Doc::default(), Value::Null, 0, 0, 0),
        };
        if history_len > 0 {
            let len = std::fs::metadata(home.join("history.jsonl")).map_err(|e| format!("workflow history: {e}; state kept"))?.len();
            if len < history_len { return Err("truncated workflow history; state kept".into()); }
        }
        let doc = Arc::new(doc);
        let store = Arc::new(Store {
            path: path.clone(),
            machine: Mutex::new(machine.to_string()),
            published: Mutex::new(doc.clone()),
            doc: Mutex::new(Versioned { doc, revision, records: records.into(), history_len, disk, rendered: false, journal_len }),
            #[cfg(test)]
            before_persist: Mutex::new(None),
            signals: Mutex::new(Default::default()),
            publish: Mutex::new(publish),
            changed: Condvar::new(),
            generation: Mutex::new(0),
        });
        store.migrate(home)?;
        open.push((path, Arc::downgrade(&store)));
        Ok(store)
    }

    /// The one-time move of the old state files into the document; each goes once it is in.
    fn migrate(&self, home: &Path) -> Result<(), String> {
        let read = |f: &str| std::fs::read_to_string(home.join(f)).ok();
        let lines = |t: &str| -> Vec<Value> { t.lines().filter_map(|l| makepad_strict_json::parse_depth(l.as_bytes(), 16).ok()).collect() };
        let (land, paused, merges, held, prewarm) = (read(OLD_FILES[0]), read(OLD_FILES[1]), read(OLD_FILES[2]), read(OLD_FILES[3]), read(OLD_FILES[4]));
        if land.is_none() && paused.is_none() && merges.is_none() && held.is_none() && prewarm.is_none() {
            return Ok(());
        }
        self.update(|d| {
            if let Some(t) = &land {
                if d.land.is_empty() {
                    d.land = lines(t).into();
                }
            }
            if let Some(t) = &paused {
                if d.land_paused.is_empty() {
                    d.land_paused = t.trim().to_string();
                }
            }
            if let Some(t) = &merges {
                if d.merges.is_empty() {
                    d.merges = lines(t).into();
                }
            }
            if let Some(t) = &held {
                if d.held.is_empty() {
                    d.held = t.lines().filter_map(|l| {
                        let mut w = l.splitn(2, ' ');
                        let b = w.next().filter(|b| !b.is_empty())?;
                        Some((b.to_string(), w.next().unwrap_or("").trim().to_string()))
                    }).collect();
                }
            }
            if let Some(t) = &prewarm {
                if d.prewarm.is_empty() {
                    d.prewarm = lines(t).into();
                }
            }
        })?;
        // in the document (saved by the update): the old files go
        if self.path.exists() {
            for f in OLD_FILES {
                let _ = std::fs::remove_file(home.join(f));
                let _ = std::fs::remove_file(home.join(format!("{f}.new")));
            }
        }
        Ok(())
    }

    pub fn read<T>(&self, f: impl FnOnce(&Doc) -> T) -> T {
        let doc = Arc::clone(&*self.published.lock().unwrap());
        f(&doc)
    }

    /// `f` of the committed document, unless it is the one `seen` last read.
    #[cfg(feature = "checkout")]
    pub(crate) fn read_new<T>(&self, seen: &mut std::sync::Weak<Doc>, f: impl FnOnce(&Doc) -> T) -> Option<T> {
        let doc = Arc::clone(&*self.published.lock().unwrap());
        if std::ptr::eq(seen.as_ptr(), Arc::as_ptr(&doc)) { return None; }
        *seen = Arc::downgrade(&doc);
        Some(f(&doc))
    }

    /// The candidate is published only after persistence succeeds. Equality detects actual
    /// mutations without JSON serialization; only committed mutations advance the revision.
    pub fn update<T>(&self, f: impl FnOnce(&mut Doc) -> T) -> Result<T, String> {
        self.try_update(|d| Ok(f(d)))
    }

    pub fn try_update<T>(&self, f: impl FnOnce(&mut Doc) -> Result<T, String>) -> Result<T, String> {
        let mut state = self.doc.lock().unwrap();
        // (shares every part `f` leaves alone)
        let mut next = Doc::clone(&state.doc);
        let out = f(&mut next)?;
        if next == *state.doc { return Ok(out); }
        next.spill(self.path.parent().unwrap())?;
        if next == *state.doc { return Ok(out); }
        next.trim(|live| {
            state.records.iter().any(|r| r.key.strip_prefix("lives/") == Some(live.id.as_str()))
                && state.doc.lives.iter().find(|old| old.id == live.id) == Some(live)
        });
        let revision = state.revision + 1;
        let archived = archive_history(&mut next);
        let mut history_len = state.history_len;
        if !archived.is_empty() {
            std::fs::create_dir_all(self.path.parent().unwrap()).map_err(|e| e.to_string())?;
            // (not opened to append: on Windows such a handle cannot set its length)
            let mut file = std::fs::OpenOptions::new().create(true).truncate(false).write(true)
                .open(self.path.with_file_name("history.jsonl")).map_err(|e| e.to_string())?;
            // Discard only an uncommitted tail from an interrupted attempt. Committed
            // history is append-only; state.json records its durable byte boundary.
            file.set_len(history_len).map_err(|e| e.to_string())?;
            file.seek(std::io::SeekFrom::End(0)).map_err(|e| e.to_string())?;
            for (section, value) in archived {
                writeln!(file, "{}", obj(vec![("revision", int(revision)), ("section", s(section)), ("record", value)]).to_json()).map_err(|e| e.to_string())?;
            }
            file.sync_all().map_err(|e| e.to_string())?;
            history_len = file.metadata().map_err(|e| e.to_string())?.len();
        }
        let records = if state.rendered && next.same_records(&state.doc) { state.records.clone() } else { next.file_records(&state.doc, &state.records, self.path.parent().unwrap())? };
        // the edit as one journal line; the whole document only as a checkpoint: the first
        // write, and once the journal would pass its bound
        let whole = (!state.rendered).then(|| next.disk_value(&records));
        let edits = match &whole {
            Some(value) => (state.disk != Value::Null).then(|| journal::diff(&state.disk, value)),
            None => Some(next.disk_edits(&state.doc, &state.disk, &state.records, &records)),
        };
        let line = edits.as_ref().map(|ops| journal::line(revision, history_len, ops));
        #[cfg(test)]
        {
            let hook = self.before_persist.lock().unwrap().clone();
            if let Some(hook) = hook { hook(); }
        }
        // The kept disk value takes the edits before their line is written: one it rejects leaves
        // no line, and this commit is a checkpoint of the document itself.
        let applied = match whole {
            Some(value) => { state.disk = value; Ok(()) }
            None => edits.iter().flatten().try_for_each(|op| journal::apply(&mut state.disk, op)),
        };
        let line = line.filter(|line| applied.is_ok() && state.journal_len + line.len() as u64 <= journal::CHECKPOINT_BYTES);
        if let Err(e) = applied {
            eprintln!("devhub: revision {revision} is written whole: {e}");
            state.disk = next.disk_value(&records);
        }
        let written = match line {
            Some(line) => journal::append(&self.path, state.journal_len, &line).map(|()| state.journal_len + line.len() as u64),
            None => {
                if let Value::Obj(fields) = &mut state.disk { fields.push(("revision".into(), int(revision))); fields.push(("history_len".into(), int(history_len))); }
                let full = state.disk.to_json();
                if let Value::Obj(fields) = &mut state.disk { fields.truncate(fields.len() - 2); }
                // the checkpoint holds every line: a journal not emptied keeps only lines at or
                // below its revision, which a load skips
                durable_write(&self.path, full.as_bytes()).map(|()| match journal::clear(&self.path) {
                    Ok(()) => 0,
                    Err(_) => std::fs::metadata(self.path.with_extension("journal")).map_or(0, |m| m.len()),
                })
            }
        };
        let journal_len = match written {
            Ok(len) => len,
            Err(e) => {
                // not committed: the next update writes a checkpoint
                (state.disk, state.rendered) = (Value::Null, false);
                return Err(e);
            }
        };
        // A waiter woken below must be able to read this commit.
        let next = Arc::new(next);
        *self.published.lock().unwrap() = next.clone();
        let mut signals = self.signals.lock().unwrap();
        signals.retain(|_, subscribers| { subscribers.retain(|w| w.strong_count() > 0); !subscribers.is_empty() });
        for (key, subscribers) in signals.iter() {
            let changed = if let Some(id) = key.strip_prefix("job:") {
                state.doc.jobs.iter().find(|j| j.id == id) != next.jobs.iter().find(|j| j.id == id)
            } else if let Some(id) = key.strip_prefix("live:") {
                state.doc.lives.iter().find(|j| j.id == id) != next.lives.iter().find(|j| j.id == id)
            } else if key.starts_with("jitlegs:") {
                // only the newest run goes on; an older one has ended
                state.doc.jitlegs.runs.last() != next.jitlegs.runs.last()
            } else { false };
            if changed { for signal in subscribers.iter().filter_map(std::sync::Weak::upgrade) { signal.notify(); } }
        }
        state.doc = next;
        state.revision = revision;
        state.records = records;
        state.history_len = history_len;
        state.rendered = true;
        state.journal_len = journal_len;
        drop(signals);
        drop(state);
        self.kick();
        Ok(out)
    }

    /// Historical lookups stream archived records only when requested, outside the document lock.
    pub fn history(&self, section: &str) -> Result<Vec<Value>, String> {
        use std::io::BufRead;
        let (history_len, current) = {
            let state = self.doc.lock().unwrap();
            (state.history_len, if section == "land" { state.doc.land.clone() } else { state.doc.merges.clone() })
        };
        let mut entries = std::collections::BTreeMap::new();
        let key = |v: &Value| if section == "land" { uint(Some(v), "id").to_string() } else { format!("{}/{}", text::<String>(Some(v), "repo"), text::<String>(Some(v), "branch")) };
        // a line names its section before its record ([`Self::update`]): only the section's lines
        // are parsed (the land queue's 2.6k of 232k lines, 1.3 of 82 MB: parsing every line took
        // 1.1 s of the master's CPU at each bucket verdict, 11-06)
        let named = format!(",\"section\":{}", s(section).to_json());
        match std::fs::File::open(self.path.with_file_name("history.jsonl")) {
            Ok(file) => for line in std::io::BufReader::new(file.take(history_len)).lines() {
                let line = line.map_err(|e| e.to_string())?;
                let Some((head, _)) = line.split_once(",\"record\":") else { return Err(format!("invalid workflow history: no record in {}", line.chars().take(80).collect::<String>())) };
                if !head.ends_with(&named) { continue; }
                let v = makepad_strict_json::parse_depth(line.as_bytes(), 16).map_err(|e| format!("invalid workflow history: {e:?}"))?;
                if v.get("section").and_then(Value::as_str) == Some(section) {
                    if let Some(record) = v.get("record") { entries.insert(key(record), record.clone()); }
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && history_len == 0 => {},
            Err(e) => return Err(e.to_string()),
        }
        for v in &current { entries.insert(key(v), v.clone()); }
        let mut values: Vec<Value> = entries.into_values().collect();
        values.sort_by_key(|v| uint(Some(v), if section == "land" { "id" } else { "at_ms" }));
        Ok(values)
    }

    /// A session's process-local admission/ship state changed without a document mutation.
    pub fn notify(&self, kind: &str, id: &str) {
        if let Some(subscribers) = self.signals.lock().unwrap().get(&format!("{kind}:{id}")) {
            for signal in subscribers.iter().filter_map(std::sync::Weak::upgrade) { signal.notify(); }
        }
    }

    pub fn subscribe(&self, kind: &str, ids: &[&str]) -> Arc<Signal> {
        let signal = Arc::new(Signal::default());
        let mut signals = self.signals.lock().unwrap();
        signals.retain(|_, subscribers| { subscribers.retain(|w| w.strong_count() > 0); !subscribers.is_empty() });
        for id in ids { signals.entry(format!("{kind}:{id}")).or_default().push(Arc::downgrade(&signal)); }
        signal
    }

    /// A state change on the event stream: `kind` is the section (`verify`, `after`, ...), `line`
    /// the answer-first text, `detail` the changed entry.
    pub fn event(&self, kind: &str, sev: Sev, line: String, detail: Option<String>) {
        self.event_seq(kind, sev, line, detail);
    }

    /// Publishes an event and returns its stream sequence.
    pub fn event_seq(&self, kind: &str, sev: Sev, line: String, detail: Option<String>) -> u64 {
        self.event_on("", kind, sev, line, detail)
    }

    /// [`Self::event`] about a box other than this hub's (a live session's on its box; empty:
    /// this hub's). Its id stays this hub's, which filed it, and unique among its records.
    pub fn event_on(&self, machine: &str, kind: &str, sev: Sev, line: String, detail: Option<String>) -> u64 {
        let p = self.publish.lock().unwrap().clone();
        p.map_or(0, |p| {
            let mut r = hub_record(&self.machine.lock().unwrap().clone(), "", 0, kind, sev, line, detail.unwrap_or_default());
            if !machine.is_empty() { r.machine = machine.to_string(); }
            p(r)
        })
    }

    /// A record made elsewhere (a hot-ledger record, with its node, app and pid) on the stream.
    pub fn publish_record(&self, r: Record) -> u64 {
        let p = self.publish.lock().unwrap().clone();
        p.map_or(0, |p| p(r))
    }

    /// Wakes every waiter (a CLI asked for something).
    pub fn kick(&self) {
        *self.generation.lock().unwrap() += 1;
        self.changed.notify_all();
    }

    /// Sleeps up to `d`, or until the next change or kick.
    pub fn wait(&self, d: Duration) {
        let g = self.generation.lock().unwrap();
        let start = *g;
        let _ = self.changed.wait_timeout_while(g, d, |n| *n == start);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("devhub-store-{label}-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn store(&self) -> Arc<Store> { Store::open_quiet(&self.0, "").unwrap() }
    }
    impl Drop for Scratch {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    /// A record about a session on another box names that box; its id stays the filing hub's.
    /// Two Fab edits on pool boxes read as the user's Fab on the Mac (11-16).
    #[test]
    fn a_record_about_another_box_names_it_and_keeps_its_hubs_id() {
        let dir = Scratch::new("event-on");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let into = seen.clone();
        let store = Store::open(&dir.0, "master", Arc::new(move |r: Record| { into.lock().unwrap().push(r); 1 })).unwrap();
        store.event_on("node-b", "live", Sev::Info, "live W1: 1 file(s) patched".into(), None);
        store.event("verify", Sev::Info, "verify: ok".into(), None);
        let seen = seen.lock().unwrap();
        let live = seen.iter().find(|r| r.kind == "live").expect("the live record");
        assert_eq!(live.machine, "node-b", "names the session's box");
        assert!(live.id.starts_with("master.hub."), "its id is the filing hub's: {}", live.id);
        assert_eq!(seen.iter().find(|r| r.kind == "verify").map(|r| r.machine.as_str()), Some("master"), "the hub's own stays its own");
    }

    #[test]
    fn no_op_update_writes_nothing() {
        let dir = Scratch::new("noop");
        let store = dir.store();
        store.update(|_| ()).unwrap();
        assert!(!dir.0.join("state.json").exists(), "fresh read/no-op creates no state file");
        store.update(|d| d.jobs_next = 1).unwrap();
        let old = std::fs::metadata(dir.0.join("state.json")).unwrap().modified().unwrap();
        store.update(|d| d.jobs_next = 1).unwrap();
        assert_eq!(store.doc.lock().unwrap().revision, 1, "equal assignment is not a revision");
        assert_eq!(old, std::fs::metadata(dir.0.join("state.json")).unwrap().modified().unwrap(), "no rewrite");
        assert!(!dir.0.join("state.new").exists(), "no temporary write");
    }

    #[test]
    fn store_read_does_not_block_while_update_persists() {
        let dir = Scratch::new("read-while-persisting");
        let store = dir.store();
        store.update(|d| d.jobs_next = 1).unwrap();

        let (paused, wait_for_writer) = std::sync::mpsc::channel();
        let (release, wait_for_reader) = std::sync::mpsc::channel();
        let wait_for_reader = Mutex::new(wait_for_reader);
        *store.before_persist.lock().unwrap() = Some(Arc::new(move || {
            paused.send(()).unwrap();
            wait_for_reader.lock().unwrap().recv().unwrap();
        }));
        let writer_store = Arc::clone(&store);
        let writer = std::thread::spawn(move || writer_store.update(|d| d.jobs_next = 2));

        wait_for_writer.recv().unwrap();
        assert_eq!(store.read(|d| d.jobs_next), 1, "reader sees the previous commit while the writer is paused");
        release.send(()).unwrap();
        writer.join().unwrap().unwrap();
        assert_eq!(store.read(|d| d.jobs_next), 2, "reader sees the new commit after persistence");
    }

    #[test]
    fn failed_write_is_reported_without_publishing_the_mutation() {
        let dir = Scratch::new("failed");
        let store = dir.store();
        std::fs::create_dir(dir.0.join("state.new")).unwrap();
        let signal = store.subscribe("job", &["J1"]);
        let error = store.update(|d| d.jobs.push(Job { id: "J1".into(), ..Default::default() })).unwrap_err();
        assert!(error.contains("persist"));
        assert!(store.read(|d| d.jobs.is_empty()), "failed work is not accepted in memory");
        assert_eq!(signal.generation(), 0, "failed writes never wake waiters");
        assert_eq!(store.doc.lock().unwrap().revision, 0);
    }

    #[test]
    fn corrupt_or_unreadable_state_refuses_open_and_is_preserved() {
        let dir = Scratch::new("corrupt");
        let path = dir.0.join("state.json");
        for text in ["{broken", "[]", "null"] {
            std::fs::write(&path, text).unwrap();
            assert!(Store::open_quiet(&dir.0, "").is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "corrupt file kept");
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(Store::open_quiet(&dir.0, "").is_err(), "unreadable existing file is not a fresh install");
        assert!(path.is_dir());
    }

    /// What a call tells its lane: a session no longer running has no answer on the caller's
    /// source state, whatever its last run said.
    #[test]
    fn only_a_running_session_passes() {
        let tests = LiveTests { ran: 1, passed: 1, ..Default::default() };
        let mut x = Live { app: "a".into(), state: "running".into(), note: "released".into(), patch: Some(LivePatch { tests: Some(tests), ..Default::default() }), ..Default::default() };
        assert_eq!(x.test_code(), 0);
        assert!(x.test_result(1.0).starts_with("devhub test: a 1/1 ran"), "{}", x.test_result(1.0));
        // an edit that reached no compiled code says so beside the pass
        x.patch.as_mut().unwrap().tests.as_mut().unwrap().patch = Some((1, 0));
        assert!(x.test_result(1.0).contains("Relax took 1 changed item(s) and replaced no code"), "{}", x.test_result(1.0));
        x.patch.as_mut().unwrap().tests.as_mut().unwrap().patch = Some((1, 2));
        assert!(!x.test_result(1.0).contains("replaced no code"), "{}", x.test_result(1.0));
        x.state = "ended".into();
        assert_eq!(x.test_code(), 1);
        assert_eq!(x.test_result(1.0), "devhub test: a ended: released; no verdict on this source state\n");
        x.state = "running".into();
        let failures = ["a", "b", "c", "d"].map(String::from).to_vec();
        let tests = LiveTests { ran: 4, passed: 196, failed: 4, failures: failures.clone(), stale: failures, ..Default::default() };
        assert_eq!(live_tests_from(&live_tests_value(&tests)), Some(tests.clone()), "carried failures survive persistence");
        x.patch.as_mut().unwrap().tests = Some(tests);
        let out = x.test_result(1.0);
        assert!(out.starts_with("devhub test: a 4/4 ran"), "{out}");
        assert!(out.contains("  4 earlier failure(s), not rerun for this edit (its changes reach none of them): a, b, c, d\n"), "{out}");
        for name in ["a", "b", "c", "d"] { assert!(!out.contains(&format!("\n  {name}\n")), "an earlier failure is not fresh: {out}"); }
        assert_eq!(x.test_code(), 1, "earlier failures still keep the target red");
        x.patch.as_mut().unwrap().tests = Some(LiveTests { ran: 200, passed: 199, failed: 1, failures: vec!["a".into()], ..Default::default() });
        let out = x.test_result(1.0);
        assert!(out.starts_with("devhub test: a 199/200 ran") && out.contains("\n  a\n"), "{out}");
        assert!(!out.contains("earlier failure(s)"), "{out}");
        // its round's relax warnings: the lane's own all, marked, then up to 10 of the rest
        let warn = |n: usize| format!("libs/p/src/f{n}.rs:7:38: warning: unused import: `X` [unused_imports]");
        let mut warnings = vec![(warn(0), true)];
        warnings.extend((1..=12).map(|n| (warn(n), false)));
        let tests = LiveTests { ran: 2, passed: 2, warnings, ..Default::default() };
        assert_eq!(live_tests_from(&live_tests_value(&tests)), Some(tests.clone()), "warnings survive persistence");
        x.log = "/h/live-logs/W1.log".into();
        x.patch.as_mut().unwrap().tests = Some(tests);
        let out = x.test_result(1.0);
        assert!(out.contains(&format!("relax: 13 warning(s), 1 in files this lane changed\n  [this lane] {}\n  {}\n", warn(0), warn(1))), "{out}");
        assert!(out.contains(&format!("  {}\n  and 2 more in the session's log /h/live-logs/W1.log\n", warn(10))) && !out.contains(&warn(11)), "{out}");
        assert_eq!(x.test_code(), 0, "a warning is no failure");
    }

    #[test]
    fn large_live_output_and_finished_records_are_file_slices() {
        let dir = Scratch::new("output");
        let store = dir.store();
        let output = "failure output\n".repeat(100_000);
        store.update(|d| {
            d.lives.push(Live { id: "W1".into(), state: "running".into(), patch: Some(LivePatch { output: output.clone(), reason: "compile failed".into(), ..Default::default() }), ..Default::default() });
            d.jobs.push(Job { id: "J1".into(), state: "failed".into(), tail: vec![output.clone()], ..Default::default() });
            d.ci.runs.push(CiRun { id: "C1".into(), shards: vec![CiShard { errors: vec![output.clone()], ..Default::default() }].into(), ..Default::default() });
        }).unwrap();
        let text = std::fs::read_to_string(dir.0.join("state.json")).unwrap();
        assert!(text.len() < 10_000, "large diagnostics never enter state.json: {}", text.len());
        assert!(!text.contains("failure output"));
        let live = store.read(|d| d.lives[0].clone());
        let patch = live.patch.as_ref().unwrap();
        assert!(patch.output.is_empty() && patch.reason.is_empty());
        assert_eq!(patch.output_ref.read().unwrap(), output);
        assert_eq!(patch.reason_ref.read().unwrap(), "compile failed");
        assert!(Path::new(patch.output_ref.path.as_str()).starts_with(dir.0.join("live-logs")));
        assert!(live_value(&live).to_json().contains("failure output"), "wire response retains output");
        drop(store);
        let reopened = dir.store();
        assert_eq!(reopened.read(|d| d.jobs[0].tail[0].clone()), output);
        assert_eq!(reopened.read(|d| d.ci.runs[0].shards[0].errors[0].clone()), output);
        assert_eq!(reopened.read(|d| d.lives[0].patch.as_ref().unwrap().output_ref.clone()).read().unwrap(), output);
    }

    #[test]
    fn concurrent_persists_cannot_regress_the_file() {
        let dir = Scratch::new("ordered");
        let store = dir.store();
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let handles: Vec<_> = (0..2).map(|_| {
            let (store, barrier) = (store.clone(), barrier.clone());
            std::thread::spawn(move || { barrier.wait(); store.update(|d| d.jobs_next += 1).unwrap(); })
        }).collect();
        barrier.wait();
        for h in handles { h.join().unwrap(); }
        let (value, revision, ..) = journal::load(&dir.0.join("state.json")).unwrap().unwrap();
        assert_eq!(value.get("jobs_next").and_then(Value::as_u64), Some(2));
        assert_eq!(revision, 2);
    }

    /// A job's step appends its edit to the journal (the size of that job, not of the document)
    /// and leaves state.json alone; a reopen replays it. A journal at its bound is folded into a
    /// new state.json and emptied.
    #[test]
    fn a_step_is_a_journal_line_and_reopens_the_same() {
        let dir = Scratch::new("journal");
        let store = dir.store();
        store.update(|d| for i in 0..600 { d.jobs.push(Job { id: format!("J{i}").into(), state: "queued".into(), lane: "lane".into(), cmd: vec!["cargo".into(), "test".into()], ..Default::default() }); }).unwrap();
        let checkpoint = std::fs::read(dir.0.join("state.json")).unwrap();
        assert!(checkpoint.len() > 50_000, "{}", checkpoint.len());
        store.update(|d| { d.jobs[300].state = "running".into(); d.jobs[300].run_n = 1; }).unwrap();
        store.update(|d| { d.jobs.remove(0); d.jobs.push(Job { id: "J600".into(), state: "queued".into(), ..Default::default() }); d.jobs_next = 601; }).unwrap();
        let journal = std::fs::metadata(dir.0.join("state.journal")).unwrap().len();
        assert!(journal < 2_000, "two steps wrote {journal} bytes");
        assert_eq!(std::fs::read(dir.0.join("state.json")).unwrap(), checkpoint, "state.json is not rewritten");
        let doc = store.read(|d| d.clone());
        drop(store);
        let store = dir.store();
        assert_eq!(store.read(|d| d.clone()), doc);
        assert_eq!(store.doc.lock().unwrap().revision, 3);
        store.doc.lock().unwrap().journal_len = journal::CHECKPOINT_BYTES;
        store.update(|d| d.jobs_next = 602).unwrap();
        assert_eq!(std::fs::metadata(dir.0.join("state.journal")).unwrap().len(), 0, "a checkpoint empties the journal");
        let (value, revision, ..) = journal::load(&dir.0.join("state.json")).unwrap().unwrap();
        assert_eq!((value.get("jobs_next").and_then(Value::as_u64), revision), (Some(602), 4));
        let doc = store.read(|d| d.clone());
        drop(store);
        assert_eq!(dir.store().read(|d| d.clone()), doc);
    }

    #[test]
    fn waiter_only_wakes_for_its_jobs_or_session() {
        let dir = Scratch::new("wait");
        let store = dir.store();
        let jobs = store.subscribe("job", &["J1", "J2"]);
        let session = store.subscribe("live", &["W1"]);
        let unrelated = store.subscribe("job", &["J3"]);
        store.update(|d| d.jobs.push(Job { id: "J3".into(), ..Default::default() })).unwrap();
        assert_eq!(jobs.generation(), 0, "unrelated job does not signal waiter");
        assert_eq!(session.generation(), 0, "job never signals live waiter");
        assert_eq!(unrelated.generation(), 1);
        store.update(|d| d.jobs.push(Job { id: "J2".into(), ..Default::default() })).unwrap();
        assert_eq!(jobs.generation(), 1, "any subscribed job signals waiter");
        jobs.wait(0, Duration::from_secs(10)); // already signalled: no lost wake before wait
        store.update(|d| d.lives.push(Live { id: "W1".into(), ..Default::default() })).unwrap();
        assert_eq!(session.generation(), 1);
        assert_eq!(jobs.generation(), 1);
    }

    #[test]
    fn archived_history_retains_attribution() {
        let dir = Scratch::new("history");
        let store = dir.store();
        store.update(|d| {
            for id in 1..=KEEP + 2 {
                d.land.push(obj(vec![("id", int(id as u64)), ("state", s("landed")), ("pre", s("parent")), ("landed", s("child"))]));
                d.merges.push(obj(vec![("branch", s(format!("lane-{id}"))), ("result", s("landed"))]));
            }
        }).unwrap();
        assert_eq!(store.read(|d| (d.land.len(), d.merges.len())), (KEEP, KEEP));
        assert_eq!(store.history("land").unwrap().len(), KEEP + 2);
        assert_eq!(store.history("merges").unwrap().len(), KEEP + 2);
        assert_eq!(store.history("land").unwrap()[0].get("pre").and_then(Value::as_str), Some("parent"));
        std::fs::remove_file(dir.0.join("history.jsonl")).unwrap();
        assert!(store.history("land").is_err(), "missing committed history is reported");
    }

    /// The document as the state file held it when each commit rendered all of it: the full
    /// value with the finished records' payloads out, and their slices.
    fn whole_disk(d: &Doc, records: &Records) -> Value {
        fn clear(v: &mut Value, keys: &[&str]) {
            let Value::Obj(fields) = v else { panic!("an object") };
            for (key, v) in fields {
                if keys.contains(&key.as_str()) { *v = if matches!(v, Value::Obj(_)) { Value::Obj(Vec::new()) } else { Value::Arr(Vec::new()) }; }
            }
        }
        fn keep(v: &mut Value, keys: &[&str]) {
            let Value::Obj(fields) = v else { panic!("an object") };
            *fields = keys.iter().map(|k| fields.iter().find(|(key, _)| key == k).unwrap().clone()).collect();
        }
        let mut c = d.clone();
        for f in &mut c.verify.failures { f.legs.clear(); }
        for r in c.jitlegs.runs.iter_mut().filter(|r| r.ended_ms > 0) { r.legs.clear(); }
        let mut value = c.to_value();
        let Value::Obj(fields) = &mut value else { panic!("an object") };
        for (key, v) in fields.iter_mut() {
            match (key.as_str(), v) {
                ("ci", Value::Obj(ci)) => for (_, runs) in ci.iter_mut().filter(|(k, _)| k == "runs") {
                    let Value::Arr(runs) = runs else { panic!("a list") };
                    for run in runs { clear(run, &["shards", "boxes", "plan_timings"]); }
                },
                ("jobs", Value::Arr(jobs)) => for (v, j) in jobs.iter_mut().zip(&d.jobs) { if j.done() { keep(v, &["id", "state", "lane", "submitted_ms", "ended_ms"]); } },
                ("lives", Value::Arr(lives)) => for (v, x) in lives.iter_mut().zip(&d.lives) { if !x.active() { keep(v, &["id", "state", "app", "lane", "started_ms"]); } },
                _ => {}
            }
        }
        fields.push(("records".into(), Value::Arr(records.iter().map(|r| obj(vec![("key", s(&r.key)), ("slice", r.slice.to_value())])).collect())));
        value
    }

    fn test_job(n: u64, state: &str) -> Job {
        Job { id: format!("J{n}").into(), lane: "a-lane-with-a-long-enough-name".into(), state: state.into(), cmd: vec!["cargo".into(), "test".into()], class: "test:makepad-devhub?some_filter".into(), errors: vec!["error: one".into()], tail: vec!["line".into(); 8], submitted_ms: n, ..Default::default() }
    }

    fn test_run(n: u64) -> CiRun {
        CiRun { id: format!("ci{n}").into(), pair: pair('a'), verdict: "ok".into(), shards: vec![CiShard { id: "check:linux".into(), ..Default::default() }; 3].into(), boxes: vec!["node-a 5 s".into()], plan_timings: vec![("a".into(), 1.5)].into(), ..Default::default() }
    }

    /// Every commit's journal line is, byte for byte, the edit between the two whole documents,
    /// the kept disk value is the whole one, and the state reopens as it was: over random
    /// changes of every kind of list.
    #[test]
    fn edits_are_those_between_the_whole_documents() {
        let dir = Scratch::new("edits");
        let store = dir.store();
        let mut seed = 0x9e3779b97f4a7c15u64;
        let mut rand = move |n: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % n };
        store.update(|d| for n in 0..JOBS_KEEP as u64 + 3 { d.jobs.push(test_job(n, "ok")); }).unwrap();
        let states = ["queued", "running", "ok", "failed"];
        let (mut lines, mut n) = (0, 1_000u64);
        for _ in 0..60 {
            let (was, was_len) = { let v = store.doc.lock().unwrap(); (v.disk.clone(), v.journal_len) };
            store.update(|d| for _ in 0..rand(3) + 1 {
                n += 1;
                let at = |len: usize, r: u64| (r as usize) % len.max(1);
                match rand(13) {
                    0 => d.jobs.push(test_job(n, "queued")),
                    1 | 2 => { let i = at(d.jobs.len(), rand(9_999)); d.jobs[i].state = states[rand(4) as usize].into(); }
                    3 => { let i = at(d.jobs.len(), rand(9_999)); d.jobs[i].note = format!("n{n}"); }
                    4 => { d.lives.push(Live { id: format!("W{n}").into(), app: "fab".into(), state: "running".into(), ..Default::default() }); }
                    5 => if let Some(x) = d.lives.last_mut() { x.state = "ended".into(); x.note = format!("r{n}").into(); }
                    6 => d.verify.failures.push(Failure { pair: pair('b'), at_ms: n, blame: None, unresolved: "".into(), legs: vec![Leg { name: "l".into(), ..Default::default() }] }),
                    7 => { d.verify.on = !d.verify.on; d.held.push((format!("b{n}"), "why".into())); }
                    8 => d.ci.runs.push(test_run(n)),
                    9 => { d.ci.measured(&format!("t{}", rand(5)), n as f64); d.submissions.insert(format!("s{n}"), "J1".into()); }
                    10 => { d.jitlegs.runs.push(JitLegsRun { pair: pair('c'), started_ms: n, ended_ms: rand(2) * n, legs: vec![Leg { name: "l".into(), ..Default::default() }] }); }
                    11 => { d.land = (0..rand(80)).map(|i| obj(vec![("id", int(i + n)), ("state", s("queued"))])).collect(); }
                    _ => { d.lanes.push(LaneRec { name: format!("l{n}").into(), state: "live".into(), ..Default::default() }); d.jobs.reverse(); }
                }
            }).unwrap();
            let v = store.doc.lock().unwrap();
            let whole = whole_disk(&v.doc, &v.records);
            assert_eq!(v.disk, whole, "revision {}", v.revision);
            assert_eq!(v.doc.disk_value(&v.records), whole);
            if v.journal_len > was_len {
                let journal = std::fs::read(dir.0.join("state.journal")).unwrap();
                let line = journal::line(v.revision, v.history_len, &journal::diff(&was, &whole));
                assert_eq!(std::str::from_utf8(&journal[was_len as usize..]).unwrap(), line);
                lines += 1;
            }
        }
        assert!(lines > 40, "{lines} journal lines");
        store.update(|d| d.jobs.sort_by_key(|j| j.id[1..].parse::<u64>().unwrap())).unwrap();
        let (doc, committed_disk) = { let v = store.doc.lock().unwrap(); (v.doc.clone(), v.disk.clone()) };
        drop(store);
        assert_eq!(committed(&dir.0).unwrap().unwrap(), committed_disk);
        dir.store().read(|d| {
            // (a load takes a job's errors and tail from its finished record alone)
            let mut jobs = doc.jobs.clone();
            for j in jobs.iter_mut().filter(|j| !j.done()) { j.errors.clear(); j.tail.clear(); }
            assert_eq!(d.jobs, jobs);
            assert_eq!((&d.verify, &d.ci, &d.jitlegs, &d.land, &d.submissions, &d.held), (&doc.verify, &doc.ci, &doc.jitlegs, &doc.land, &doc.submissions, &doc.held));
        });
    }

    /// An edit the kept disk value rejects leaves no journal line: its commit is a checkpoint, and
    /// the next is a line again.
    #[test]
    fn a_rejected_edit_is_written_whole() {
        let dir = Scratch::new("rejected");
        let store = dir.store();
        store.update(|d| d.jobs = (0..3).map(|n| test_job(n, "running")).collect()).unwrap();
        store.update(|d| d.jobs_next = 3).unwrap();
        let journal = || std::fs::metadata(dir.0.join("state.journal")).map_or(0, |m| m.len());
        assert!(journal() > 0);
        if let Value::Obj(fields) = &mut store.doc.lock().unwrap().disk { fields.retain(|(k, _)| k != "jobs"); }
        store.update(|d| d.jobs[1].note = "stepped".into()).unwrap();
        assert_eq!(journal(), 0);
        let same = || {
            let v = store.doc.lock().unwrap();
            assert_eq!(v.disk, v.doc.disk_value(&v.records));
            assert_eq!(committed(&dir.0).unwrap().unwrap(), v.disk);
        };
        same();
        store.update(|d| d.jobs[2].note = "stepped too".into()).unwrap();
        assert!(journal() > 0);
        same();
    }

    /// One job's step costs a copy of the jobs alone, not three copies of the document and a
    /// render of it: under a fifth of those allocations, and of their peak.
    #[test]
    fn a_jobs_step_allocates_for_the_jobs_alone() {
        use crate::heap::tests::measured;
        let dir = Scratch::new("allocations");
        let store = dir.store();
        store.update(|d| {
            d.jobs = (0..JOBS_KEEP as u64 / 4).map(|n| test_job(n, "ok")).collect();
            d.jobs.push(test_job(900, "running"));
            d.lives = (0..KEEP as u64 / 4).map(|n| Live { id: format!("W{n}").into(), app: "fab".into(), state: "ended".into(), sources: [("src/main.rs".into(), "fn main() {}".repeat(20))].into(), ..Default::default() }).collect();
            d.ci.runs = (0..15).map(test_run).collect();
            d.ci.timings = (0..225).map(|n| (format!("test:makepad-package-{n}:lib"), n as f64)).collect();
            d.land = (0..KEEP as u64 / 4).map(|n| obj(vec![("id", int(n)), ("branch", s("rc-a-lane")), ("state", s("landed"))])).collect();
            for n in 0..JOBS_KEEP / 4 { d.submissions.insert(format!("{n:020}"), "J1".into()); }
        }).unwrap();
        // what a commit did before its parts were shared: the candidate, the compact copy and the
        // published one, each deep but for the CI runs (shared already; the compact copy made
        // each anew without its payload), and the whole disk value (it rendered part of it twice)
        let ((), before) = measured(|| {
            let v = store.doc.lock().unwrap();
            let deep = |d: &Doc| {
                let mut c = d.clone();
                c.jobs.reserve(0); c.lives.reserve(0); c.ci.timings.reserve(0); c.land.reserve(0);
                let _ = c.submissions.first_entry();
                c
            };
            let mut copies = [deep(&v.doc), deep(&v.doc), deep(&v.doc)];
            copies[1].ci.runs = v.doc.ci.runs.iter().map(|r| CiRun {
                id: r.id.clone(), pair: r.pair.clone(), dry: r.dry, checkout: r.checkout.clone(), lock_digest: r.lock_digest.clone(),
                started_ms: r.started_ms, ended_ms: r.ended_ms, verdict: r.verdict.clone(), critical: r.critical.clone(), fleet: r.fleet.clone(), slow: r.slow.clone(),
                rotation: r.rotation, sweep: r.sweep, own_tests: r.own_tests, stopping: r.stopping, ..Default::default()
            }).collect();
            drop((v.doc.disk_value(&v.records), copies));
        });
        let ((), step) = measured(|| store.update(|d| d.jobs.last_mut().unwrap().state = "ok".into()).unwrap());
        let ((), other) = measured(|| store.update(|d| d.jobs_next += 1).unwrap());
        println!("store commit: {before:?} before, a job's end {step:?}, a counter {other:?}");
        assert!(step.allocs * 5 <= before.allocs, "{step:?} against {before:?}");
        assert!(step.peak * 5 <= before.peak, "{step:?} against {before:?}");
        assert!(other.allocs <= 64, "{other:?}");
    }

    fn pair(c: char) -> Pair {
        Pair { work: c.to_string().repeat(40), main: "c".repeat(40) }
    }

    fn check_cut_history<T: Clone + PartialEq>(
        section: &str, bound: usize, list: fn(&mut Doc) -> &mut Vec<T>,
        entry: impl Fn(u64) -> T, active: Option<T>, value: fn(&T) -> Value,
    ) {
        let dir = Scratch::new(section);
        let store = dir.store();
        store.update(|d| list(d).push(entry(0))).unwrap();
        store.update(|d| {
            let entries = list(d);
            entries[0] = entry(1);
            entries.extend(active.clone());
            entries.extend((2..=bound as u64 + 2).map(&entry));
        }).unwrap();
        drop(store);

        // Reopen and write another revision to check both the retained order and a single append.
        let store = dir.store();
        store.update(|d| {
            let retained = active.into_iter().chain((3..=bound as u64 + 2).map(&entry));
            assert!(list(d).iter().cloned().eq(retained), "{section} should keep its active and newest entries");
            d.after_next += 1;
        }).unwrap();
        let history = std::fs::read_to_string(dir.0.join("history.jsonl")).expect("the cutting update writes workflow history");
        let archived: Vec<Value> = history.lines().map(|line| {
            let row = makepad_strict_json::parse(line.as_bytes()).unwrap();
            assert_eq!(row.get("section").and_then(Value::as_str), Some(section));
            row.get("record").unwrap().clone()
        }).collect();
        assert_eq!(archived, [value(&entry(1)), value(&entry(2))], "archive the amended and newly inserted entries exactly once");
    }

    #[test]
    fn cut_history_verified() {
        check_cut_history("verified", KEEP, |d| &mut d.verify.verified,
            |i| Tip { pair: pair('a'), at_ms: i, diff: "all".into() }, None, tip_value);
    }

    #[test]
    fn cut_history_failures() {
        check_cut_history("failures", KEEP, |d| &mut d.verify.failures,
            |i| Failure { pair: pair('b'), at_ms: i, blame: Some(Blame { good: pair('a'), bad: pair('b'), ..Default::default() }),
                legs: vec![Leg { errors: vec![format!("failure {i}")], ..Default::default() }], ..Default::default() },
            None, failure_value);
    }

    #[test]
    fn cut_history_pushes() {
        check_cut_history("pushes", KEEP, |d| &mut d.pushes,
            |i| Pushed { pair: pair('b'), at_ms: i, commit: "c".repeat(40), origin_was: "a".repeat(40), files: 5 },
            None, pushed_value);
    }

    #[test]
    fn cut_history_lanes() {
        check_cut_history("lanes", KEEP, |d| &mut d.lanes,
            |i| LaneRec { name: format!("lane-{i}").into(), state: "retired".into(), ended_ms: i, note: "branch kept".into(), ..Default::default() },
            Some(LaneRec { name: "working".into(), state: "live".into(), ..Default::default() }), lane_value);
    }

    #[test]
    fn cut_history_shows() {
        check_cut_history("shows", KEEP, |d| &mut d.shows,
            |i| Show { id: format!("V{i}").into(), state: "replaced".into(), args: vec!["example".into()], exit: Some(0), ..Default::default() },
            Some(Show { id: "V999".into(), state: "paused".into(), ..Default::default() }), show_value);
    }

    #[test]
    fn cut_history_jitlegs() {
        check_cut_history("jitlegs", 20, |d| &mut d.jitlegs.runs,
            |i| JitLegsRun { pair: pair('c'), started_ms: i, ended_ms: i + 1,
                legs: vec![Leg { summary: format!("run {i}"), ..Default::default() }] }, None, jitlegs_run_value);
    }

    #[test]
    fn doc_round_trip() {
        let leg = Leg { name: "full-a".into(), state: "fail".into(), lease: "L9".into(), node: "node-c".into(), summary: "NODEGATE-FAIL: fuzz".into(), errors: vec!["fuzz: seed 7 disagrees".into()], log: "/x/full-a.log".into(), run_n: 4 };
        let doc = Doc {
            devhub_shadow: false,
            ci: Default::default(),
            jitlegs: JitLegs { runs: vec![JitLegsRun { pair: pair('b'), started_ms: 3, ended_ms: 6, legs: vec![leg.clone()] }].into(), asked: true },
            verify: Verify {
                on: false,
                verified: vec![Tip { pair: pair('a'), at_ms: 5, diff: "all".into() }].into(),
                failures: vec![
                    Failure { pair: pair('b'), at_ms: 6, blame: Some(Blame { repo: "work".into(), sha: "d".repeat(40).into(), subject: "x \"y\"".into(), good: pair('a'), bad: pair('b') }), unresolved: String::new(), legs: vec![leg.clone()] },
                    Failure { pair: pair('e'), at_ms: 7, blame: None, unresolved: "no-verified-first-parent-baseline".into(), legs: vec![] },
                ].into(),
                run: Some(Run { id: "V3".into(), pair: pair('f'), started_ms: 8, diff: "affected".into(), dry: true, purpose: "bisect 1/3".into(), legs: vec![leg], asked: true, tries: 1 }),
                last_full_ms: 9,
                asked: vec![Asked { pair: None, dry: false, full: true }, Asked { pair: Some(pair('a')), dry: true, full: false }],
                failing: Some(Failing { pair: pair('b'), legs: Vec::new(), gated: vec![(pair('a'), "ok".into())], old: Some(vec!["jit:01".into()]) }),
            },
            allapps: Allapps {
                on: true,
                last: Some(AllappsRun { pair: pair('a'), at_ms: 1, secs: 600, verdict: "errors".into(), errors: vec![PkgErrors { pkg: "makepad-app-x".into(), errors: 2, first: vec!["E0425 a".into()] }], lease: "L1".into(), node: "node-a".into(), log: "l".into(), run_n: 1 }),
                running: None,
                asked: true,
            },
            upstream: Default::default(),
            after: vec![
                Waiter { id: "A1".into(), cond: Cond::Landed { branch: "rc-foo".into(), repo: "makepad".into(), sha: "a".repeat(40) }, cmd: vec!["launch".into(), "mac".into(), "makepad-foo".into()], by: "lane".into(), added_ms: 3, state: "waiting".into(), fired_ms: 0, exit: None, note: String::new(), log: CompactStr::new() },
                Waiter { id: "A2".into(), cond: Cond::Verified { contains: Some("abc".into()) }, cmd: vec!["verify".into()], by: CompactStr::new(), added_ms: 3, state: "done".into(), fired_ms: 4, exit: Some(0), note: "n".into(), log: "l".into() },
                Waiter { id: "A3".into(), cond: Cond::Free { node: "node-c".into() }, cmd: vec![], by: CompactStr::new(), added_ms: 0, state: "cancelled".into(), fired_ms: 0, exit: Some(-1), note: String::new(), log: CompactStr::new() },
                Waiter { id: "A4".into(), cond: Cond::Verified { contains: None }, ..Default::default() },
            ].into(),
            after_next: 5,
            pushes: vec![Pushed { pair: pair('a'), commit: "1".repeat(40), origin_was: "2".repeat(40), at_ms: 4, files: 12 }].into(),
            jobs: vec![
                Job { id: "J1".into(), batch: "B1".into(), lane: "l".into(), kind: "test".into(), prio: 5, cmd: vec!["cargo".into(), "test".into()], after: vec!["J0".into()], state: "paused".into(), snap: "S2".into(), snap_files: 3, attempts: 1, granted_ms: 5, shipped_ms: 6, first_out_ms: 7, exit: None, panic: Some(JobPanic { id: "P1".into(), pid: 9, message: "index".into(), thread: "main".into(), location: "a.rs:1".into(), at_ms: 3 }), ..Default::default() },
                Job { id: "J2".into(), state: "failed".into(), exit: Some(101), errors: vec!["error[E1]".into()], tail: vec!["x".into()], prio: 9, again_ms: 7, adopted: true, lost_on: vec!["box-a".into(), "box-b".into()], ..Default::default() },
            ].into(),
            lanes: vec![LaneRec { name: "x".into(), path: "/w/x".into(), branch: "rc-x".into(), cbranch: "rc-x".into(), created_ms: 1, adopted: true, state: "live".into(), landed_ms: 4, active_ms: 6, dirs_ms: 7, agent_ms: 8, keep: true, waited: true, first: true, parked: "waits".into(), ended_ms: 0, note: "n".into() }].into(),
            shows: vec![Show { id: "V1".into(), app: "makepad-foo".into(), args: vec!["--plate".into(), "a b.foo".into()], device: "mac".into(), state: "paused".into(), cond: Cond::Landed { branch: "rc-x".into(), repo: "makepad".into(), sha: String::new() }, pid: 4, sha: "s".into(), main: "m".into(), held: "held at s: tip t waits".into(), restart: "restart pending since s: 1 landed edit not running".into(), restart_since: "s".into(), ran_before: "r".into(), took_red: vec!["check a".into()], exit: Some(0), panic: Some(JobPanic { id: "P2".into(), ..Default::default() }), ..Default::default() }].into(),
            shows_next: 1,
            lives: vec![Live { id: "W1".into(), app: "makepad-app-calculator".into(), state: "running".into(), visible: true, pid: 7, ask: "18a-7-1".into(), patch: Some(LivePatch { files: vec!["a.rs".into()], edit_ms: 1, shipped_ms: 2, outcome: "patched".into(), outcome_ms: 3, frame_ms: 4, reason: String::new(), ..Default::default() }), ..Default::default() }].into(),
            lives_next: 1,
            land_next: 1,
            submissions: [("request-one".into(), "{\"jobs\":[\"J1\"]}".into())].into_iter().collect(),
            jobs_next: 2,
            batches_next: 1,
            snaps_next: 3,
            land: vec![makepad_strict_json::parse(br#"{"id":4,"branch":"rc-x","state":"queued"}"#).unwrap()].into(),
            land_paused: "user review".into(),
            land_rule_off: "user review".into(),
            land_witness: "ports.jsonl=1:aa".into(),
            merges: vec![makepad_strict_json::parse(br#"{"branch":"rc-x","repo":"makepad","result":"merged"}"#).unwrap()].into(),
            held: vec![("rc-h".into(), "a viewer rebuild".into())],
            prewarm: vec![makepad_strict_json::parse(br#"{"node":"node-a","sev":"info","line":"prewarm: done","at_ms":5}"#).unwrap()].into(),
            dockbuild: vec![makepad_strict_json::parse(br#"{"node":"node-m","on":true,"apps":[{"app":"clock","build":"current"}]}"#).unwrap()].into(),
            warm: Some(makepad_strict_json::parse(br#"{"plan":null,"spares":{"generation":2},"legs":[]}"#).unwrap()),
        };
        let text = doc.to_value().to_json();
        assert_eq!(Doc::parse(&text), Some(doc.clone()));
        assert!(doc.section(Some("verify")).unwrap().starts_with("{\"on\":false"));
        assert_eq!(makepad_strict_json::parse(doc.section(Some("jitlegs")).unwrap().as_bytes()).unwrap(), *doc.to_value().get("jitlegs").unwrap());
        assert_eq!(Doc::parse("{}"), Some(Doc::default()));
        assert!(Doc::default().verify.on && Doc::default().allapps.on);
    }

    #[test]
    fn upstream_record_survives_reopening_the_store() {
        let dir = Scratch::new("upstream");
        let store = Store::open_quiet(&dir.0, "").unwrap();
        let mut source = Upstream { recipe: "sync.toml".into(), ..Default::default() };
        assert!(!source.on && !source.handin_auto);
        assert_eq!(source.every_h, 24);
        source.running = Some(UpstreamRun {
            name: "sample".into(), recipe: source.recipe.clone(), old: "a".repeat(40), new: "b".repeat(40),
            lane: "sync-sample".into(), step: Step::Gates, round: 2, stop: None,
            accepted: vec!["patch@digest".into()], review_items: Vec::new(), stopped_at: Some(Step::Box), trailers: vec!["Reviewed-by: Test".into()],
            jobs: vec!["L7".into()], landing: None, at_ms: 2, log: "run.log".into(), driver_pid: Some(42),
            pack_only: false, no_land: true, commit_parent: String::new(), gated_tree: String::new(),
            sync_commit: "c".repeat(40), same_pin_base: "d".repeat(40),
        });
        store.update(|d| d.upstream.insert("sample".into(), source.clone())).unwrap();
        drop(store);
        let reopened = Store::open_quiet(&dir.0, "").unwrap();
        assert_eq!(reopened.read(|d| d.upstream["sample"].clone()), source);
        let run = source.running.as_mut().unwrap();
        run.driver_pid = None;
        run.step = Step::Parked;
        run.stop = Some(("land".into(), "report.md".into()));
        run.landing = Some("17".into());
        reopened.update(|d| d.upstream.insert("sample".into(), source.clone())).unwrap();
        drop(reopened);
        let parked = Store::open_quiet(&dir.0, "").unwrap();
        assert_eq!(parked.read(|d| d.upstream["sample"].clone()), source);
    }

    #[test]
    fn ci_round_trip_and_timings_average() {
        let shard = CiShard { id: "smoke:apps/calc".into(), state: "fail".into(), node: "node-b".into(), lease: "L2".into(), secs: 12.5, summary: "exit 1".into(), errors: vec!["error: x".into()], log: "/l".into(), sig: "ab".into(), step: 1, run_n: 2, steps_ok: vec![0], failed: vec!["x".into()], kept: "k".into(), failed_on: "node-a".into(), failed_os: "linux".into(), failed_why: "exit 1".into(), asked_ms: 5, granted_ms: 6, at: pair('b'), spans: vec![CiSpan { node: "node-b".into(), asked_ms: 1, granted_ms: 2, ended_ms: 3 }], lost: vec![("node-d".into(), 1)] };
        let run = CiRun { own_tests: true, lock_digest: "lock".into(), checkout: CompactStr::new(), id: "R1".into(), pair: pair('a'), dry: true, started_ms: 1, ended_ms: 2, verdict: "fail".into(), shards: vec![shard].into(), critical: "node-b ends at 12 s".into(), fleet: "wall 12 s".into(), boxes: vec!["node-b 12 s busy, 1 shards".into()], slow: vec!["test:x 12 s on node-b: no step times in its log".into()], rotation: 2, plan_timings: vec![("test:x".into(), 7.0)].into(), sweep: true, stopping: true };
        let mut ci = Ci { timings: vec![("jit:01".into(), 40.0)].into(), run: None, sweep_run: Some(run.clone()), runs: vec![run].into(), rotation: 3 };
        ci.measured("jit:01", 20.0);
        ci.measured("test:x:lib", 5.0);
        assert_eq!((ci.timing("jit:01"), ci.timing("test:x:lib"), ci.timing("nope")), (Some(30.0), Some(5.0), None));
        let doc = Doc { ci, ..Default::default() };
        assert_eq!(Doc::parse(&doc.to_value().to_json()), Some(doc));
    }

    /// A session keeps what it asked through a master's restart, and `live again` reads it there:
    /// its cores and RAM, its home (the archive, and where its box holds the app's copy), whether
    /// it is timed; and when its starter left, which ends it after a restart too. A verdict its
    /// missing startup line failed keeps what it was pending as, for the line read late.
    #[test]
    fn a_live_session_keeps_its_asks_and_its_home() {
        let x = Live { id: "W1".into(), cores: Some(4.0), ram_gb: Some(12.5), home: "/a/scan.tar".into(), home_dir: "/w/tmp/L1/app-home".into(), work_dir: "/w/run".into(), box_home: "/home/someone".into(), left_ms: 1_794_836_017_627, held: "error: missing item".into(), timed: true, ..Default::default() };
        let back = live_from(&live_value(&x));
        assert_eq!(back.held, x.held, "the session view keeps the confirmed diagnostic");
        assert_eq!(live_state_from(&live_state_value(&x)).held, x.held, "the persisted session keeps it across restart");
        let failed = Live { patch: Some(LivePatch { outcome: "failed".into(), startup_outcome: Some("initial".into()), ..Default::default() }), ..x.clone() };
        assert_eq!(live_state_from(&live_state_value(&failed)).patch.and_then(|p| p.startup_outcome).as_deref(), Some("initial"), "the outcome a missing startup line failed");
        assert_eq!(live_state_from(&live_state_value(&x)).patch.and_then(|p| p.startup_outcome), None);
        assert!(live_from(&obj(vec![])).held.is_empty(), "older records default to unheld");
        assert!(back.timed && !live_from(&live_value(&Live::default())).timed, "a timed session stays timed (`live again` asks it so)");
        assert_eq!(back.left_ms, 1_794_836_017_627, "when its starter left");
        assert_eq!((back.cores, back.ram_gb), (Some(4.0), Some(12.5)));
        assert_eq!((back.home.as_str(), back.home_dir.as_str()), ("/a/scan.tar", "/w/tmp/L1/app-home"));
        assert_eq!((live_state_from(&live_state_value(&x)).work_dir.as_str(), back.box_home.as_str()), ("/w/run", "/home/someone"), "where it runs on its box, across a restart");
        assert_eq!(live_from(&live_value(&Live::default())).ram_gb, None);
    }

    #[test]
    fn live_history_trims_only_archived_versions() {
        let dir = Scratch::new("live-history");
        let mut doc = Doc::default();
        doc.lives.push(Live { id: "W1".into(), state: "running".into(), ..Default::default() });
        for id in 2..=KEEP + 1 {
            doc.lives.push(Live { id: format!("W{id}").into(), state: "ended".into(), ..Default::default() });
        }
        // An inline checkpoint has the newer sessions' ended records but no archive references.
        std::fs::write(dir.0.join("state.json"), doc.to_value().to_json()).unwrap();
        let store = dir.store();
        let mut oldest = Live {
            state: "ended".into(), note: "last call".into(),
            patch: Some(LivePatch { outcome: "passed".into(), ..Default::default() }),
            ..doc.lives[0].clone()
        };
        store.update(|d| d.lives[0] = oldest.clone()).unwrap();
        let records = std::fs::read_to_string(dir.0.join("records.jsonl")).unwrap();
        let archived = |live: &Live| {
            let line = live_state_value(live).to_json();
            records.lines().any(|r| r == line)
        };
        assert!(archived(&oldest), "the long-lived session's final note and patch reach the archive");
        assert_eq!(store.read(|d| d.lives.len()), KEEP + 1, "each inline record survives until its first archive write");
        assert!(archived(&doc.lives[1]), "the next eviction already has an archive copy");

        oldest.note = "amended last call".into();
        store.update(|d| d.lives[0] = oldest.clone()).unwrap();
        store.read(|d| {
            assert_eq!(d.lives.len(), KEEP, "the next update restores the bound");
            assert_eq!(d.lives[0], oldest, "the archive reference for an earlier version cannot evict the amendment");
            assert!(!d.lives.iter().any(|x| x.id == doc.lives[1].id), "the oldest unchanged archived record was evicted");
        });
        let amended = live_state_value(&oldest).to_json();
        assert!(std::fs::read_to_string(dir.0.join("records.jsonl")).unwrap().lines().any(|r| r == amended), "the amendment reaches the archive");
    }

    #[test]
    fn store_saves_and_lists_stay_bounded() {
        let dir = Scratch::new("bounded");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s2 = seen.clone();
        let store = Store::open(&dir.0, "mac", Arc::new(move |r: Record| { s2.lock().unwrap().push(r.kind.clone()); 0 })).expect("workflow state must open before services start");
        store.update(|d| {
            for i in 0..KEEP + 5 {
                d.verify.verified.push(Tip { pair: pair('a'), at_ms: i as u64, diff: "affected".into() });
            }
        }).unwrap();
        store.event("verify", Sev::Info, "verify OK".into(), None);
        let again = Store::open(&dir.0, "mac", Arc::new(|_| 0)).expect("workflow state must open before services start");
        assert_eq!(again.read(|d| (d.verify.verified.len(), d.verify.verified[0].at_ms)), (KEEP, 5));
        assert_eq!(*seen.lock().unwrap(), vec!["verify".to_string()]);
    }

    /// The old per-module files move into the one document once, then go.
    #[test]
    fn old_state_files_move_in_once() {
        let home = std::env::temp_dir().join(format!("devhub-state-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("land.jsonl"), "{\"id\":1,\"branch\":\"rc-a\",\"state\":\"landed\"}\n{\"id\":2,\"branch\":\"rc-b\",\"state\":\"queued\"}\n").unwrap();
        std::fs::write(home.join("land.paused"), "user review\n").unwrap();
        std::fs::write(home.join("lanes.state"), "{\"branch\":\"rc-b\",\"repo\":\"makepad\",\"result\":\"landed\"}\n").unwrap();
        std::fs::write(home.join("lanes.held"), "rc-h needs a rebuild\n").unwrap();
        std::fs::write(home.join("prewarm.state"), "{\"node\":\"node-a\",\"sev\":\"info\",\"line\":\"prewarm: done\",\"at_ms\":5}\n").unwrap();
        {
            let st = Store::open_quiet(&home, "mac").expect("workflow state must open before services start");
            let (land, paused, merges, held, prewarm) = st.read(|d| (d.land.len(), d.land_paused.clone(), d.merges.len(), d.held.clone(), d.prewarm.len()));
            assert_eq!((land, paused.as_str(), merges, prewarm), (2, "user review", 1, 1));
            assert_eq!(held, vec![("rc-h".to_string(), "needs a rebuild".to_string())]);
            // one store per home: a second open is the same document
            let again = Store::open(&home, "mac", Arc::new(|_| 0)).expect("workflow state must open before services start");
            assert!(Arc::ptr_eq(&st, &again));
        }
        for f in OLD_FILES {
            assert!(!home.join(f).exists(), "{f} is still there");
        }
        // a later start reads it from the document alone
        let st = Store::open_quiet(&home, "mac").expect("workflow state must open before services start");
        assert_eq!(st.read(|d| d.land.len()), 2);
        drop(st);
        let _ = std::fs::remove_dir_all(&home);
    }
}

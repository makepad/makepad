//! The master's lease services (control socket): `lease`, `beat`, `release`, `leases`, `nodes`,
//! `node-dev`, `linspect`. It runs the [`Sched`], sets leases up and tears them down on the nodes
//! (`lease-start`, `lease-end`), beats the nodes' live leases (`lease-beat`), refreshes their
//! `caps`, pushes the dev switch (`policy`), keeps the ledger (`~/.makepad/devhub/leases.jsonl`)
//! and publishes every decision as a `lease` record.
//!
//! Nodes are reached only through [`Ask`] (production: `hub::ask` on the control socket's router).

use super::costs::{self, FileAnchor, COSTS_SNAP_FILE, NEXT_ID_SNAP_FILE};
use super::sched::{Action, Lease, NodeView, Req, Sched, State};
use super::{Caps, CostClass, Kind};
use crate::proto::{self, hub_record, Record, Sev};
use makepad_remote::json_str;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The lanes whose timed series keep their JIT stores ([`Sched::series_lanes`]), as the last pump
/// saw them: a deployment's order to a node is preceded by them ([`series_keep`]).
static SERIES_KEEP: Mutex<Vec<String>> = Mutex::new(Vec::new());

#[cfg(feature = "checkout")]
const STOPPED_LEASES: &str = "stopped-leases";

#[cfg(feature = "checkout")]
fn is_valid_lease_id(id: &str) -> bool {
    id.len() > 1 && id.starts_with('L') && id[1..].bytes().all(|b| b.is_ascii_digit())
}

#[cfg(feature = "checkout")]
fn stopped_lease_path(home: &Path, id: &str) -> Option<PathBuf> {
    is_valid_lease_id(id).then(|| home.join(STOPPED_LEASES).join(id))
}

#[cfg(feature = "checkout")]
pub(crate) fn write_stopped_lease(home: &Path, id: &str, desc: &str) -> Result<(), String> {
    let path = stopped_lease_path(home, id).ok_or_else(|| format!("invalid lease id `{}`", proto::clean(id, 64)))?;
    if !desc.starts_with(crate::bucket::STOPPED_BY) { return Err(format!("{id}: invalid manual stop reason")); }
    crate::state::durable_write(&path, format!("{desc}\n").as_bytes())
}

#[cfg(feature = "checkout")]
pub(crate) fn stopped_lease_reason(home: &Path, id: &str) -> Result<Option<String>, String> {
    if id.is_empty() { return Ok(None); }
    let path = stopped_lease_path(home, id).ok_or_else(|| format!("invalid lease id `{}`", proto::clean(id, 64)))?;
    match std::fs::read_to_string(&path) {
        Ok(text) if text.trim().starts_with(crate::bucket::STOPPED_BY) => Ok(Some(text.trim().to_string())),
        Ok(_) => Err(format!("{}: corrupt stop record (missing `{}` prefix)", path.display(), crate::bucket::STOPPED_BY)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

#[cfg(feature = "checkout")]
fn clear_stopped_lease(home: &Path, id: &str) {
    let Some(path) = stopped_lease_path(home, id) else { return };
    match std::fs::remove_file(&path) {
        Ok(()) => {
            #[cfg(unix)]
            if let Some(dir) = path.parent() { let _ = std::fs::File::open(dir).and_then(|f| f.sync_all()); }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => eprintln!("devhub lease: remove stop record {}: {e}", path.display()),
    }
}

/// The lanes whose timed series keep their last build's JIT stores through a deployment's retire.
pub fn series_keep() -> Vec<String> {
    SERIES_KEEP.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Recent runs decide the route, and cargo-routed classes keep measuring the JIT: fab-shell's
/// lib tests went to cargo at 136 s while the JIT ran them in 40 s, its JIT measure frozen at
/// the decision (11-15).
const ROUTE_WINDOW: usize = 5;
const ROUTE_PROBE_EVERY: usize = 5;

/// Cost samples parsed without I/O. Applying a batch preserves the master's learning order.
#[derive(Default)]
pub(super) struct CostRecords {
    jit_peaks: Vec<(Option<String>, f64)>,
    calls: Vec<(String, String, bool, f64)>,
    memory: Vec<(String, String, String, Option<String>, Option<f64>)>,
    records: Vec<(String, String, String, String, Option<String>, u64, Option<f64>, Option<f64>, Option<u64>, Option<super::prof::Build>, Option<CostClass>)>,
    jit_builds: Vec<(String, f64)>,
    /// (class, kind, peak cores) of each released run its box measured ([`Sched::record_peak_cores`])
    cpu_peaks: Vec<(String, String, f64)>,
    native_builds: Vec<(String, String, String, super::prof::Build)>,
    /// A work tree's runs: (tree lane, box, rev, class, kind) ([`Sched::note_tree_run`])
    trees: Vec<(String, String, String, String, String)>,
    /// (class, kind, box, warm, GB) its directories grew ([`Sched::record_disk`])
    disks: Vec<(String, String, String, bool, bool, f64)>,
    /// (class, kind, lane, OS family, warm, peak) of each run that said how it started on its box
    /// ([`Sched::record_state_peak`])
    states: Vec<(String, String, String, String, bool, Option<f64>)>,
    /// (class, kind, cores told, cores used) of each released run told its width ([`Sched::record_told`])
    told: Vec<(String, String, f64, f64)>,
}

/// A lease measures its JIT build's cores when that build was at least this long, and
/// [`JIT_BUILD_SHARE`] of its wall: its CPU over its wall is then the build's.
const JIT_BUILD_MIN_MS: f64 = 30_000.0;
const JIT_BUILD_SHARE: f64 = 0.7;
/// Below this many cores a long `jit` phase waited on another lease's build of that JIT (the
/// box's hub builds each once): about half of them, at under a core (11-12).
const JIT_BUILD_MIN_CORES: f64 = 2.0;

impl CostRecords {
    fn apply_line(v: &makepad_strict_json::Value, sched: &mut Sched) {
        let mut records = Self::default();
        records.push(v);
        records.apply(sched);
    }

    pub(super) fn push(&mut self, v: &makepad_strict_json::Value) {
        // (records from before 11-06 say no OS family: they weigh every box's peaks only)
        let os = |v: &makepad_strict_json::Value| v.get("os").and_then(|o| o.as_str()).filter(|o| !o.is_empty()).map(str::to_string);
        let lane = |v: &makepad_strict_json::Value| v.get("lane").and_then(|o| o.as_str()).unwrap_or("").to_string();
        // what a lease's JIT build held, however the lease ended ([`Sched::jit_build_ram`])
        if let Some(peak) = v.get("jit_peak_gb").and_then(super::num) { self.jit_peaks.push((os(&v), peak)); }
        // whether it started warm on its box, for its RAM: as it said, and a JIT built in its lease
        // (its `jit` phase that long) is a cold start, its code compiled anew ([`Sched::ram_warm_on`])
        let warm = |v: &makepad_strict_json::Value| v.get("warm").and_then(|w| w.as_bool()).map(|w| w && v.get("jit_ms").and_then(super::num).unwrap_or(0.0) < JIT_BUILD_MIN_MS);
        // A memory end measures only RAM: its wall, CPU and run time were cut short. Not a
        // script's (`bash x.sh @lane`, the land queue's `land_gate.sh` too): its class is a
        // script's name, and what ran away in it one of the things it runs, not what its next run
        // needs. A lane's script that ran away to 49.9 GB had every later run of it charged a pool
        // box's whole RAM budget, 1.7 GB of it held, and the box's drain head waited behind that
        // (L921313, L926707); a tests bucket's runaway test at 45 GB weighed every later shard at
        // 54 GB, a whole box each (L924561, 11-13). Nor a live session's (class `live:...`): an
        // open session runs edit after edit, and the one that ran away grew in that session; a
        // fresh session starts as its class's sessions that ended do. A lane's CAD test sessions
        // peaked at 0.7 GB, three of them were ended for memory at 40-45 GB after many hot
        // patches, and the next fresh one asked 47.8 GB, every Linux box's whole budget: it headed
        // the queue 10 min draining a box, CI and a box's deployment build waiting behind it
        // (L1796587, 11-26).
        if v.get("how").and_then(|h| h.as_str()) == Some("memory") {
            if let Some(class) = v.get("class").and_then(|v| v.as_str()).filter(|c| !super::script_class(c) && !c.starts_with("live:")) {
                let kind = v.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                self.memory.push((class.to_string(), kind.to_string(), lane(&v), os(&v), v.get("peak_ram_gb").and_then(super::num)));
                if let (Some(os), Some(warm)) = (os(&v), warm(&v)) { self.states.push((class.to_string(), kind.to_string(), lane(&v), os, warm, v.get("peak_ram_gb").and_then(super::num))); }
            }
        }
        // a live call's sample ([`LeaseMaster::ledger_call`]): no wall of its lease's
        if v.get("how").and_then(|h| h.as_str()) == Some("call") {
            if let (Some(class), Some(peak)) = (v.get("class").and_then(|v| v.as_str()), v.get("peak_cores").and_then(super::num)) {
                self.calls.push((class.to_string(), v.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string(), v.get("launch").and_then(|v| v.as_bool()).unwrap_or(false), peak));
            }
            return;
        }
        // a work tree's run, however it ended: the rev its tree's JIT is at on its box
        if let (Some(lane), Some(rev)) = (v.get("tree_lane").and_then(|x| x.as_str()), v.get("tree_rev").and_then(|x| x.as_str())) {
            let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            self.trees.push((lane.to_string(), s("node"), rev.to_string(), s("class"), s("kind")));
        }
        // only a run its holder released measures its class: a cancelled one's wall is how
        // long it was let hang (a story test cancelled after 51 min became its class's
        // measure on its box, and the next hang's limit twice that, 11-04). JIT build
        // records and the ones from before then say no `how`. Nor does a released one that
        // hung or failed (its last run did not end by itself: a crash, a kill, no verdict;
        // or it stopped a unit as hung): it measures neither time, cores nor RAM.
        if v.get("how").and_then(|h| h.as_str()).is_some_and(|h| h != "released") { return; }
        if v.get("unmeasured").and_then(|a| a.as_str()).is_some() { return; }
        // what it grew its box's disk, warm or cold there (a record before 11-18 says neither)
        if let (Some(class), Some(gb), Some(warm)) = (v.get("class").and_then(|v| v.as_str()), v.get("disk_grew_gb").and_then(super::num), v.get("warm").and_then(|w| w.as_bool())) {
            let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            // (its tree: a tree lease's at a rev, [`super::sched::Lease::cost_line`])
            let tree = v.get("tree_lane").is_some_and(|t| t.as_str().is_some());
            self.disks.push((class.to_string(), s("kind"), s("node"), tree, warm, gb));
        }
        if let (Some(class), Some(wall)) = (v.get("class").and_then(|v| v.as_str()), v.get("wall_ms").and_then(super::num)) {
            if wall.is_finite() && wall > 0.0 {
                let kind = v.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                let peak = v.get("peak_ram_gb").and_then(super::num);
                let cores = v.get("cpu_seconds").and_then(super::num).map(|cpu| cpu * 1000.0 / wall);
                // An overlay's box builds its JIT in the lease first (its `jit` phase) when it does
                // not hold it: a cost of that box at that pin, which placement adds where it applies
                // ([`Sched::build_ms`]), not of the command. In the class's wall it was counted
                // twice there, and held every run of the class to it: a 4-10 s hand-in check was
                // measured 2m12s, its JIT builds of 37-180 s in a third of its runs (11-16). Not a
                // `+jit-build` run's, whose class is that build ([`super::JIT_BUILD_RUN`]).
                let jit = v.get("jit_ms").and_then(super::num).unwrap_or(0.0);
                // one whose wall was its JIT build: its CPU is the build's, measured below as such
                let built = jit >= JIT_BUILD_MIN_MS && jit >= JIT_BUILD_SHARE * wall && cores.is_some_and(|c| c >= JIT_BUILD_MIN_CORES);
                let own_build = class.ends_with(super::JIT_BUILD_RUN);
                let wall = if own_build { wall } else { (wall - jit).max(1.0) };
                let run = v.get("run_ms").and_then(super::num).filter(|ms| ms.is_finite() && *ms > 0.0).map(|ms| ms as u64);
                let build = class.starts_with("native:").then(|| super::prof::Build::parse(v)).flatten();
                if build.is_some() {
                    let phases = super::prof::Phases::parse(v.get("phases"));
                    let samples: Vec<_> = phases.0.into_iter().filter(|s| s.phase == "run").filter_map(|s| s.build).collect();
                    // Each run retains its package and start's warmth, even if a lease ran
                    // several packages or warmed one between runs (11-15).
                    for b in if samples.is_empty() { build.clone().into_iter().collect() } else { samples } {
                        self.native_builds.push((class.to_string(), kind.to_string(), v.get("node").and_then(|v| v.as_str()).unwrap_or("").to_string(), b));
                    }
                }
                // a lease whose wall was its own JIT build measures that build's cores on its OS family
                // ([`Sched::record_jit_build_cores`]), and not its class's: a hand-in check's 2-3
                // cores asked 4-9, its JIT builds' (11-16)
                if let (Some(os), Some(cores)) = (os(&v), cores) {
                    // (a build told its jobs, admitted on fewer cores than the measure, is no measure of it)
                    let told = v.get("jit_jobs").and_then(super::num).is_some();
                    if !told && built { self.jit_builds.push((os, cores)); }
                }
                let cores = cores.filter(|_| !built || own_build);
                if let (Some(told), Some(used)) = (v.get("told_cores").and_then(super::num), cores) {
                    self.told.push((class.to_string(), kind.to_string(), told, used));
                }
                if let Some(p) = v.get("peak_cores").and_then(super::num).filter(|p| p.is_finite() && *p >= 0.0 && (!built || own_build)) { self.cpu_peaks.push((class.to_string(), kind.to_string(), p)); }
                let cost = v.get("cost").and_then(|c| c.as_str()).and_then(CostClass::parse);
                self.records.push((class.to_string(), kind.to_string(), v.get("node").and_then(|v| v.as_str()).unwrap_or("").to_string(), lane(&v), os(&v), wall as u64, peak, cores, run, build, cost));
                if let (Some(os), Some(warm)) = (os(&v), warm(&v)) { self.states.push((class.to_string(), kind.to_string(), lane(&v), os, warm, peak)); }
            }
        }
    }

    pub(super) fn apply(self, sched: &mut Sched) {
        for (os, peak) in self.jit_peaks {
            sched.record_resources("jit-build", "", Some(peak), None);
            if let Some(os) = os { sched.record_family_peak(&os, "jit-build", "", Some(peak)); }
        }
        for (class, kind, launch, peak) in self.calls {
            sched.record_call(&class, &kind, launch, peak);
        }
        for (class, kind, peak) in self.cpu_peaks {
            sched.record_peak_cores(&class, &kind, Some(peak));
        }
        for (class, kind, told, used) in self.told {
            sched.record_told(&class, &kind, told, used);
        }
        for (class, kind, lane, os, peak) in self.memory {
            sched.record_resources(&class, &kind, peak, None);
            if let Some(os) = os {
                sched.record_family_peak(&os, &class, &kind, peak);
                sched.record_lane_peak(&os, &lane, &class, &kind, peak);
            }
        }
        for (class, kind, node, lane, os, wall, peak, cores, run, build, cost) in self.records {
            let test = run.zip(build.as_ref()).map(|(run, b)| run.saturating_sub(b.ms));
            sched.record_node_cost(&class, &kind, &node, test.unwrap_or(wall));
            sched.record_lane_run(&lane, &kind, test.unwrap_or(wall));
            if let Some(cost) = cost { sched.record_kind_run(&kind, cost, test.unwrap_or(wall)); }
            sched.record_resources(&class, &kind, peak, cores);
            if let Some(os) = os {
                sched.record_family_peak(&os, &class, &kind, peak);
                sched.record_lane_peak(&os, &lane, &class, &kind, peak);
            }
            if let Some(run) = run { sched.record_run(&class, &kind, test.unwrap_or(run)); }
        }
        for (class, kind, node, build) in self.native_builds {
            sched.record_native_build(&class, &kind, &node, &build);
        }
        for (class, kind, lane, os, warm, peak) in self.states {
            sched.record_state_peak(&os, &lane, &class, &kind, warm, peak);
        }
        for (os, cores) in self.jit_builds {
            sched.record_jit_build_cores(&os, cores);
        }
        // (after its walls: a warm run's class is a JIT run's when its `+jit-build` was measured)
        for (lane, node, rev, class, kind) in self.trees {
            sched.note_tree_run(&lane, &node, &rev, &class, &kind);
        }
        for (class, kind, node, tree, warm, gb) in self.disks {
            sched.record_disk(&class, &kind, &node, tree, warm, gb);
        }
    }
}

/// `(node, service, line)` -> the answer lines (without the end line).
pub type Ask = Arc<dyn Fn(&str, &str, &str) -> Result<Vec<String>, String> + Send + Sync>;
pub type Publish = Arc<dyn Fn(Record) + Send + Sync>;
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;
/// `(node, repo, repo dir, branch, fresh)` -> that commit, present in the node's store; `fresh`:
/// asks the node again even when this master sent it the commit a moment ago.
/// Where a lease's nested repository `name` ships from: the lane's own checkout of it, else the
/// user's checkout's ([`crate::nested::checkout`]). A lane's pin names each followed one it lacks
/// at its landed tip, and every start of one was refused while it shipped from the lane's absent
/// `apps/<name>` ("not a git checkout", #7434, 11-19).
fn nested_source(repo_dir: &Path, name: &str) -> PathBuf {
    crate::nested::checkout(repo_dir, name).unwrap_or_else(|| repo_dir.join(crate::nested::dir(name)))
}

pub type EnsureRev = Arc<dyn Fn(&str, &str, &Path, &super::RevPin, bool) -> Result<String, String> + Send + Sync>;
/// Sends `node` objects of a repository (by name, at a dir) its store lacks ([`super::NO_OBJECTS`]).
pub type FillObjects = Arc<dyn Fn(&str, &str, &Path, &[String]) -> Result<(), String> + Send + Sync>;
/// The nodes the master dials: (name, address).
pub type Hosts = Arc<dyn Fn() -> Vec<(String, String)> + Send + Sync>;
/// ` keep <lane>,..` of a reclaim ask: the lanes whose own JIT trees it keeps (their queued
/// overlay asks, [`Sched::queued_overlay_lanes`]); nothing when none.
fn keep_said(keep: &[String]) -> String {
    if keep.is_empty() { String::new() } else { format!(" keep {}", keep.join(",")) }
}

/// The worktree the lane registry holds for a live lane (`devhub lane new|adopt`), by name.
pub type LaneTrees = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The `estimate <kind> <class>` answer: the class's wall by its measure, and its RAM charge
/// (`ram_gb`, null while it has none: [`Sched::class_ram`]), what the tests bucket sizes its pool by.
pub(crate) fn estimate_answer(s: &Sched, line: &str) -> String {
    let Some((kind, class)) = line.trim().split_once(' ') else { return err("estimate <kind> <class>") };
    let ram = s.class_ram(class.trim(), kind).map_or("null".to_string(), |gb| format!("{gb:.1}"));
    match s.estimate(class.trim(), kind) {
        Some(how) => format!("{{\"ms\":{},\"how\":{},\"ram_gb\":{ram}}}", how.ms(), json_str(&how.label())),
        None => format!("{{\"ms\":null,\"ram_gb\":{ram}}}"),
    }
}

pub const SERVICES: [&str; 23] = ["lease", "agent-seen", "retarget", "beat", "release", "cancel", "leases", "why-queued", "disk-need", "estimate", "nodes", "node-dev", "linspect", "evict", "stop", "unblock", "override", "blocked", "jit", "stats", "prof", "native", super::panel::SERVICE];
/// How long a commit sent to a node's store counts as there without asking again.
#[cfg(feature = "checkout")]
const ENSURED_FOR: std::time::Duration = std::time::Duration::from_secs(600);

/// How often the master beats its leases on the nodes and asks the nodes' caps. A node ends a
/// lease the master, there, has not beaten for its no-beat limit ([`super::exec::Opts::no_beat`]).
#[derive(Clone, Copy, Debug)]
pub struct Pace {
    pub beat: Duration,
    pub caps: Duration,
}

impl Pace {
    /// The fleet's: beats every 5 s, caps every 10 s, to nodes that end a lease after 60 s.
    pub const FLEET: Pace = Pace { beat: Duration::from_secs(5), caps: Duration::from_secs(10) };
}

/// What an inspect lease left on a JIT (undone on the node at `lease-end`).
#[derive(Clone, Debug, Default)]
struct Marks {
    pid: u32,
    breaks: Vec<String>,
    probes: Vec<String>,
    paused: bool,
}

/// The command sent to a hub after its revisions are available there.
/// `cores`: what its runs are told ([`super::sched::Sched::start_cores`]); `pool`: what a live test
/// session's long-lived pools size from ([`super::sched::Sched::pool_cores`]).
/// `kept`: the lanes `devhub lane keep` keeps, to a hub with `kept-native` ([`kept_lanes`]).
#[allow(clippy::too_many_arguments)]
pub(super) fn lease_start_line(l: &Lease, rev: &str, cores: f64, weighed: f64, peak: Option<f64>, threads: Option<u32>, pool: Option<u32>, kept: Option<&[String]>, call_cores: Option<f64>) -> String {
    let needs: Vec<String> = l.req.needs.iter().map(|(k, v)| format!("{}:{}", json_str(k), json_str(v))).collect();
    let warms = l.req.warms.as_deref().map_or(String::new(), |lane| format!(",\"warms\":{}", json_str(lane)));
    let warms = match l.req.cpu_target.as_deref() { Some(t) => format!("{warms},\"cpu_target\":{}", json_str(t)), None => warms };
    let peak = peak.map_or("null".to_string(), |g| g.to_string());
    // (only a hub with `gpu-quiet` takes a GPU timing, [`super::sched::Req::required`])
    let warms = if l.req.gpu { format!("{warms},\"gpu\":true") } else { warms };
    // past its wait for a quiet box, what it starts beside ([`super::sched::Sched::starts_unquiet`]):
    // its node's look holds it no longer (a hub without it holds it, and the master asks again)
    let warms = match &l.unquiet { Some(beside) => format!("{warms},\"unquiet\":{}", json_str(beside)), None => warms };
    // its hub never takes these lanes' native trees for room nor sweeps them ([`super::disk::kept_natives`])
    let warms = match kept { Some(k) => format!("{warms},\"kept\":[{}]", k.iter().map(|l| json_str(l)).collect::<Vec<_>>().join(",")), None => warms };
    // (only to a hub with `jit-jobs`: [`super::sched::Sched::jit_jobs`])
    let peak = match l.jit_jobs { Some(jobs) => format!("{peak},\"jit_jobs\":{jobs}"), None => peak };
    // (only to a hub with `live-threads`: [`super::sched::Sched::live_threads`])
    let peak = match threads { Some(n) => format!("{peak},\"threads\":{n}"), None => peak };
    // (only to a hub with `pool-cores`: [`super::sched::Sched::pool_cores`])
    let peak = match pool { Some(n) => format!("{peak},\"pool_cores\":{n}"), None => peak };
    let peak = match call_cores { Some(n) => format!("{peak},\"call_cores\":{n}"), None => peak };
    format!("lease-start {{\"id\":{},\"lane\":{}{warms},\"kind\":\"{}\",\"src\":\"{}\",\"priority\":\"{}\",\"loader\":{},\"cost\":{{\"cores\":{},\"ram_gb\":{},\"ram_max_gb\":{},\"weighed_gb\":{weighed},\"peak_gb\":{peak}}},\"live\":{},\"needs\":{{{}}},\"rev\":{rev},\"env\":{{}}}}", json_str(&l.id), json_str(&l.req.lane), l.req.kind.as_str(), l.req.src.as_str(), l.priority.as_str(), l.req.loader.as_deref().map_or("null".to_string(), json_str), cores, l.cost.ram_gb, l.req.ram_gb.map_or("null".to_string(), |g| g.to_string()), l.req.live, needs.join(","))
}

/// The lanes `devhub lane keep` keeps, named in each lease start to a hub that reports
/// `kept-native`: it never takes their native trees for room nor sweeps them. A lane kept for its
/// 47-min build lost its tree and target to two other lanes' starts, unsaid (11-24).
#[cfg(feature = "checkout")]
fn kept_lanes() -> Vec<String> {
    crate::orch::ctx().map(|ctx| ctx.store.read(|d| d.lanes.iter().filter(|l| l.keep).map(|l| l.name.to_ascii_lowercase()).collect())).unwrap_or_default()
}
#[cfg(not(feature = "checkout"))]
fn kept_lanes() -> Vec<String> { Vec::new() }

/// `leases.live` as written last, and the live set it was written from.
#[derive(Default)]
struct SavedLive {
    text: String,
    /// None: the live set moved on since, or was not looked at
    stamp: Option<super::sched::LiveStamp>,
}

impl SavedLive {
    /// `s`'s live set, when its text may differ from the file's.
    fn changed(&self, s: &Sched) -> Option<SavedLive> {
        if self.stamp.as_ref().is_some_and(|t| s.unchanged_since(t)) { return None; }
        Some(SavedLive { text: s.live_text(), stamp: Some(s.live_stamp()) })
    }

    /// Takes `next` once the file holds its text.
    fn write(&mut self, home: &Path, next: SavedLive) -> Result<(), String> {
        if self.text != next.text { crate::state::durable_write(&home.join("leases.live"), next.text.as_bytes())?; }
        *self = next;
        Ok(())
    }
}

/// What the scheduler reads of the workflow state, taken anew only when a commit replaced the
/// document it was read from.
#[cfg(feature = "checkout")]
#[derive(Default)]
struct Pumped {
    doc: std::sync::Weak<crate::state::Doc>,
    /// each active session's lease, its last touch, and its box when it is visible
    used: Vec<(String, u64, Option<String>)>,
}

#[cfg(feature = "checkout")]
impl Pumped {
    /// Hands `s` the sessions, lanes and held branches of `store` (none without one).
    fn refresh(&mut self, store: Option<&crate::state::Store>, s: &mut Sched) {
        let mut read = |d: &crate::state::Doc| {
            (s.interactive_lanes, s.first_lanes) = priority_lanes(d);
            let active = || d.lives.iter().filter(|x| x.active() && !x.lease.is_empty());
            s.live_session_ids = active().map(|x| (x.lease.to_string(), x.id.to_string())).collect();
            s.live_jobs = s.live_session_ids.keys().cloned().collect();
            // the branches the merge bot holds: a held series keeps its bench box unlent
            s.held_branches = d.held.iter().map(|(b, _)| b.clone()).collect();
            s.live_used.clear();
            self.used = active().map(|x| (x.lease.to_string(), x.touched_ms, x.visible.then(|| x.node.to_string()))).collect();
        };
        match store {
            Some(store) => { store.read_new(&mut self.doc, read); }
            None => { self.doc = Default::default(); read(&Default::default()); }
        }
        // when the live subsystem last saw each session used (its touch, and a visible one's box's
        // input): a use counts as a call does, so a session kept alive is never parked for RAM
        // (WORKBOARD's walk, 11-26)
        for (lease, touched, visible) in &self.used {
            let used = (*touched).max(visible.as_deref().and_then(|node| s.user_input_ms(node)).unwrap_or(0));
            match s.live_used.get_mut(lease) {
                Some(at) => *at = used,
                None => { s.live_used.insert(lease.clone(), used); }
            }
        }
    }
}

/// The lanes the scheduler ranks as interactive (live lanes that waited) and first (live lanes the
/// user put first), each with its active live test sessions' own lease lanes (`live-<id>`): a test
/// session leases under a lane of its own ([`super::sched::Req::for_lane`]), and read by name alone
/// a waited lane's sessions ranked as background work (11-28).
#[cfg(feature = "checkout")]
fn priority_lanes(d: &crate::state::Doc) -> (HashSet<String>, HashSet<String>) {
    fn with_live_tests(mut lanes: HashSet<String>, lives: &[crate::state::Live]) -> HashSet<String> {
        // Match against the original lane names before adding the sessions' lease lanes.
        let tests: Vec<_> = lives.iter().filter(|x| x.active() && x.test && lanes.contains(x.lane.as_str()))
            .map(|x| format!("live-{}", x.id)).collect();
        lanes.extend(tests);
        lanes
    }

    let live = d.lanes.iter().filter(|l| l.state == "live");
    let waited = live.clone().filter(|l| l.waited).map(|l| l.name.to_string()).collect();
    let first = live.filter(|l| l.first).map(|l| l.name.to_string()).collect();
    (with_live_tests(waited, &d.lives), with_live_tests(first, &d.lives))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeepOutcome {
    Done(String),
    Deferred { dst: String, why: String },
    Failed { dst: String, why: String },
}

impl KeepOutcome {
    pub fn summary_line(&self, id: &str) -> String {
        match self {
            Self::Done(line) => line.clone(),
            Self::Deferred { dst, why } => format!("{id}: $DEVHUB_KEEP copy to {dst} deferred: {why}"),
            Self::Failed { dst, why } => format!("{id}: $DEVHUB_KEEP copy to {dst} failed: {why}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeepWait {
    None,
    Outcome(KeepOutcome),
    StillLanding { dst: String, waited_ms: u64 },
}

impl KeepWait {
    fn json(&self, id: &str) -> String {
        let (state, keep, details) = match self {
            Self::None => ("none", "null".into(), String::new()),
            Self::Outcome(o) => {
                let (state, dst) = match o {
                    KeepOutcome::Done(_) => ("done", None),
                    KeepOutcome::Deferred { dst, .. } => ("deferred", Some(dst)),
                    KeepOutcome::Failed { dst, .. } => ("failed", Some(dst)),
                };
                (state, json_str(&o.summary_line(id)), dst.map_or(String::new(), |d| format!(",\"keep_dir\":{}", json_str(d))))
            }
            Self::StillLanding { dst, waited_ms } => (
                "landing", json_str(&format!("{id}: $DEVHUB_KEEP still landing in {dst} after {waited_ms} ms")),
                format!(",\"keep_dir\":{},\"waited_ms\":{waited_ms}", json_str(dst)),
            ),
        };
        format!("{{\"id\":{},\"keep\":{keep},\"keep_state\":\"{state}\"{details}}}", json_str(id))
    }
}

#[derive(Clone)]
struct DeferredEnd {
    node: String,
    id: String,
    lane: String,
    end_line: String,
    keep_dir: Option<PathBuf>,
}

struct KeepGuard<'a> {
    master: &'a LeaseMaster,
    id: &'a str,
    outcome: Option<KeepOutcome>,
}

impl Drop for KeepGuard<'_> {
    fn drop(&mut self) { self.master.finish_keep(self.id, self.outcome.take()); }
}

struct CleanupGuard<'a> {
    master: &'a LeaseMaster,
    id: &'a str,
    done: bool,
}

impl Drop for CleanupGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.master.cleaned_up(self.id, r#"{"cleanup":"teardown panicked"}"#.into());
        }
    }
}

/// A `per_node` call's in-flight mark: cleared however the call ends (return, unwind, or a task that never ran).
struct Calling {
    master: Arc<LeaseMaster>,
    key: (String, &'static str),
}

impl Drop for Calling {
    fn drop(&mut self) {
        self.master.calling.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
    }
}

#[derive(Default)]
struct CostsCursor {
    offset: u64,
    snap_offset: u64,
    loaded: bool,
    ino: u64,
}

/// Keeps a lease alive while its RPC or in-process holder is using it.
pub struct LocalHold {
    master: Arc<LeaseMaster>,
    id: String,
}

impl Drop for LocalHold {
    fn drop(&mut self) {
        let now = self.master.now();
        self.master.sched.lock().unwrap_or_else(|e| e.into_inner()).unhold_local(&self.id, now);
    }
}

pub struct LeaseMaster {
    machine: String,
    /// when this build of the master started (its exec into it), said with its commit
    /// (`devhub nodes`): the check-in showed each hub's version but not the master's, and a
    /// landing's scheduler fix read as running 15 min before the master took it (11-07)
    up_ms: u64,
    /// What keeps this machine's own network from reaching its hubs ([`Self::note_network`]),
    /// said on the master's line of `devhub nodes`
    network: Mutex<Option<String>>,
    /// The lease loop's last look at both clocks (monotonic, wall ms), from its start on
    /// ([`Self::start`]): where the wall ran past the monotonic one, the machine slept
    /// ([`Self::note_sleep`]). None in tests: their clock is the test's.
    awake: Mutex<Option<(std::time::Instant, u64)>>,
    sched: Mutex<Sched>,
    /// Take keep_done before sched whenever both are needed. Release both before publishing
    /// events or doing keep I/O. The condition variable releases keep_done while waiting.
    keep_done: (Mutex<HashMap<String, KeepOutcome>>, std::sync::Condvar),
    keep_wait: Duration,
    /// (class, kind) -> cargo-routed asks since the last probe; gate checks never advance it.
    route_asks: Mutex<HashMap<(String, String), usize>>,
    ask: Ask,
    publish: Publish,
    clock: Clock,
    ensure_rev: Option<EnsureRev>,
    /// how a node's store gets objects it lacks (the master's checkout; None in tests)
    fill_objects: Option<FillObjects>,
    home: PathBuf,
    // Serializes ledger readers and appenders. Always take this before sched.
    costs: Mutex<CostsCursor>,
    costs_checkpoint_delta: u64,
    profile_writer: Mutex<u64>,
    /// tests: node calls run on the caller's thread
    inline: bool,
    marks: Mutex<HashMap<String, Arc<Mutex<Marks>>>>,
    /// per lane: inspect input calls in the current minute, the minute, when it was last told
    input_calls: Mutex<HashMap<String, (u32, u64, u64)>>,
    /// (node, canonical app pid) -> the lease that holds its inspect effects
    holders: Mutex<HashMap<(String, u32), String>>,
    /// the dev switch each node was last told (a role change on the node moves its default)
    pushed: Mutex<HashMap<String, bool>>,
    /// the boxes this master set `serve = on` on, from their `serial=on` in nodes.conf
    serial_on: Mutex<HashSet<String>>,
    /// why setting it failed on a box, as last said: a box is asked again at every sync, and told
    /// of once a reason
    serial_failed: Mutex<HashMap<String, String>>,
    /// per node: the lifetime JIT builds and build seconds its store reported last (the ledger gets the deltas)
    jit_seen: Mutex<HashMap<String, (u64, f64)>>,
    /// per node: the end of the last hub build its restart answer said (the ledger gets each new one)
    hub_seen: Mutex<HashMap<String, u64>>,
    /// how each ended lease's cleanup went (`release` waits for it and says so)
    cleanups: Mutex<HashMap<String, String>>,
    cleaned: std::sync::Condvar,
    /// bumped on every change of the live leases (a grant, a start, an end): an in-process waiter
    /// for its grant wakes on it instead of polling
    changes: (Mutex<u64>, std::sync::Condvar),
    /// the last text written to `leases.live` ([`Self::persist`])
    saved: Mutex<SavedLive>,
    /// what [`Self::pump`] read of the workflow state last
    #[cfg(feature = "checkout")]
    pumped: Mutex<Pumped>,
    /// (node, call) of the beat and caps calls in flight: a hub that stops answering holds only
    /// its own call (a node out of memory on 2026-11-02 held one loop over all nodes, and every
    /// node ended its leases after 60 s without a beat)
    calling: Mutex<std::collections::HashSet<(String, &'static str)>>,
    /// lease-ends a node could not take while its hub restarted: (node, line), sent with the
    /// node's next beats until it answers (its new hub took the lease back from its ledger)
    ends_later: Mutex<Vec<DeferredEnd>>,
    /// the master's own leases a previous master granted ([`Self::end_unfollowed`])
    restored_own: Mutex<Vec<String>>,
    /// per node: the stalls its last caps answer named, and the ones said already ([`Self::say_stalls`])
    stalls: Mutex<HashMap<String, (Vec<String>, Vec<String>)>>,
    /// per node: when its caps last answered, that answer, and whether it is on disk ([`HEARD`]):
    /// a box down since before this master started still says what it was ([`Self::heard`])
    heard: Mutex<HashMap<String, (u64, String, bool)>>,
    /// the boxes whose spell unheard was said this master ([`Self::say_unheard`])
    unheard_told: Mutex<HashSet<String>>,
    /// the lane registry's worktrees ([`from_the_lanes_worktree`]); none: no lane is checked
    lane_trees: Mutex<Option<LaneTrees>>,
    /// per live session: the turn its box's word on its weight is sent in ([`Self::weigh_live`])
    weighing: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// per agent (`DEVHUB_AGENT`): when it last made a devhub call ([`Self::silent_overdue`])
    agents_seen: Mutex<HashMap<String, u64>>,
    /// Detached agents already said, and the last activity each warning followed.
    detached_said: Mutex<HashMap<String, u64>>,
    /// per (box, JIT id): the turn of its copy there ([`Self::copy_jit`]); the next finds it there
    copying: Mutex<HashMap<(String, String), Arc<Mutex<()>>>>,
    /// every node's load samples, forever (`samples/`, [`super::history`])
    history: Mutex<super::history::History>,
    /// the lease ledger's time index (`leases.idx`): the panel's bars of any range
    past: super::panel::PastIndex,
}

/// A lease's `--jit` copied to its box at its grant ([`LeaseMaster::copy_jit`]).
struct JitCopy {
    id: String,
    from: String,
    bytes: u64,
    ms: u64,
}

/// [`LeaseMaster::silent_overdue`]: a lease this many times over its measure...
const OVERDUE_TIMES: u64 = 5;
/// ...whose agent made no devhub call for this long.
pub const AGENT_SILENT_MS: u64 = 15 * 60_000;
/// A running lease's agent with no call of its own for this long will not wake on it.
pub const DETACHED_MS: u64 = 5 * 60_000;

/// How long a lease's start waits for its box's hub to come back (a restart for its update takes
/// seconds) before the lease goes back to the queue.
const START_GRACE: Duration = Duration::from_secs(45);

/// Less than this between the wall clock's advance and the monotonic clock's is no sleep: a
/// look's own lag, the wall clock's slew.
pub const SLEPT_MIN_MS: u64 = 2_000;

/// What the machine slept between two looks at both clocks: how far the wall clock ran past the
/// monotonic one, which stops while the machine sleeps (macOS and Linux alike) and runs on
/// through a stall of the process; 0 under [`SLEPT_MIN_MS`]. A wall clock set forward reads so
/// too: no silence either.
pub fn slept_ms(wall: u64, mono: Duration) -> u64 {
    let slept = wall.saturating_sub(mono.as_millis() as u64);
    if slept >= SLEPT_MIN_MS { slept } else { 0 }
}

/// A node call that failed because the node's hub could not be reached (not a refusal).
pub fn unreachable(e: &str) -> bool {
    // (a hub that exits for its self-update closes its links mid-call: "connection closed" for a
    // call reading its answer, "channel closed" for a ship writing a chunk; the TERM that stops it
    // reaches the git it runs, in its process group: "signal: 15" while it still answers).
    // A dial host reports "host `<name>` is not connected". Keep the end of its quoted name in
    // the match: git also reports commits "not connected to the repository's history".
    ["link lost", "cannot reach", "Connection refused", "` is not connected", "no route to", "connection closed", "channel closed", "Connection reset", "Broken pipe", "signal: 15"].iter().any(|w| e.contains(w))
}

/// A node call's error that says its host is off the network (powered down, its link gone): no
/// host answers the connect, or its TCP stopped answering. A hub restarting for its self-update
/// leaves its host up: the connect is refused, or the call ends "restarting: " (a pool box went with
/// "Host is down", 11-07).
pub fn host_gone(e: &str) -> bool {
    // in any case: std's connect_timeout says its own expiry as "connection timed out", and a box
    // down 26 min never counted as gone (11-14)
    let e = e.to_ascii_lowercase();
    ["host is down", "no route to host", "network is unreachable", "operation timed out", "connection timed out"].iter().any(|w| e.contains(w))
}

/// Why a node's `caps` call brought no caps: its error, its hub's refusal, or what it said instead.
fn caps_miss(asked: &Result<Vec<String>, String>) -> String {
    match asked {
        Err(e) => e.clone(),
        Ok(lines) => match lines.first() {
            None => "no answer".to_string(),
            Some(l) => makepad_strict_json::parse(l.as_bytes()).ok().and_then(|v| v.get("err").and_then(|e| e.as_str()).map(str::to_string)).unwrap_or_else(|| format!("a bad answer: {l}")),
        },
    }
}

/// A lease's pinned pair holds both halves of each two-repo landing or neither
/// ([`crate::orch::job::whole_pair`]): a direct `devhub run`/`test` pins its lane's pair here, past
/// the jobs' and live runs' own check. Unchecked where no workflows run (a test master, a build
/// without the checkout: Scope's agents build this crate so, and #4070 broke them).
#[cfg(feature = "checkout")]
fn whole_pair(req: &Req) -> Result<(), String> {
    match (req.rev.as_deref(), crate::orch::ctx()) {
        (Some(rev), Some(ctx)) => crate::orch::job::whole_pair(ctx, rev),
        _ => Ok(()),
    }
}

#[cfg(not(feature = "checkout"))]
fn whole_pair(_: &Req) -> Result<(), String> {
    Ok(())
}

/// A lease's pin with each followed nested repository its worktree lacks, or the pin does not name,
/// where it stood beside the pin's own halves ([`crate::orch::job::beside_absent`]), and a line for
/// each it moved back: every run, job, live start and the master's own legs ask here. Unchanged where no workflows run, as [`whole_pair`].
#[cfg(feature = "checkout")]
fn beside(mut req: Req) -> (Req, Vec<String>) {
    let moved = match (req.rev.as_deref(), req.repo_dir.as_deref(), crate::orch::ctx()) {
        (Some(rev), Some(dir), Some(ctx)) => crate::orch::job::beside_absent(ctx, rev, Path::new(dir)),
        _ => None,
    };
    match moved {
        Some((rev, said)) => {
            req.rev = Some(rev);
            (req, said)
        }
        None => (req, Vec::new()),
    }
}

#[cfg(not(feature = "checkout"))]
fn beside(req: Req) -> (Req, Vec<String>) {
    (req, Vec::new())
}

/// A registered lane's lease comes from the lane's own worktree, the one the lane registry holds
/// for it (not by its name: a lane and its folder may be named apart): asked from another checkout
/// under the lane's name it ships that checkout's tree as the lane's, a wrong-tree run (`devhub run
/// dhf19 ...` from a shell in the main checkout did, 11-05). A lane the registry has no worktree
/// for (the master's own, CI's) and one whose worktree is gone are not checked.
fn from_the_lanes_worktree(registered: Option<&str>, req: &Req) -> Result<(), String> {
    let (Some(dir), Some(lane_dir), false) = (&req.repo_dir, registered, req.kind == super::Kind::Inspect) else { return Ok(()) };
    let canon = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
    if !Path::new(lane_dir).is_dir() || canon(dir) == canon(lane_dir) {
        return Ok(());
    }
    Err(format!("lane {}'s worktree is {lane_dir}, and this was asked from {dir}: run it from {lane_dir} (from here it would ship this checkout's tree as lane {})", req.lane, req.lane))
}

/// A lane's node dirs (`lane/<lane>/src`, its target) hold the tree of ONE Mac worktree: a lease
/// without a revision ships into them. `~/.makepad/devhub/lanes.conf` (`<lane> <worktree>` lines)
/// binds a lane to the worktree that first shipped under its name; a lease for the same lane from
/// another worktree is refused (two worktrees alternating in one node dir left it stale and gates
/// ran old files). A binding whose worktree is gone (removed after landing) passes to the next.
fn bind_lane(home: &Path, req: &Req) -> Result<(), String> {
    let (None, Some(dir), false) = (&req.rev, &req.repo_dir, req.kind == super::Kind::Inspect) else { return Ok(()) };
    // one at a time: leases asked at once renamed the one tmp file away from each other
    static BINDING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = BINDING.lock().unwrap_or_else(|e| e.into_inner());
    let path = home.join("lanes.conf");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<(String, String)> = text.lines().filter_map(|l| l.split_once(' ').map(|(a, b)| (a.to_string(), b.trim().to_string()))).collect();
    match lines.iter_mut().find(|(lane, _)| req.lane == *lane) {
        Some((_, bound)) if bound == dir => return Ok(()),
        Some((_, bound)) if Path::new(bound.as_str()).exists() => {
            return Err(format!(
                "lane {} already ships from {bound}; this worktree ({dir}) needs its own lane name (two worktrees in one node lane dir leave it stale), or remove the other worktree first",
                req.lane
            ));
        }
        Some((_, bound)) => *bound = dir.clone(),
        None => lines.push((req.lane.to_string(), dir.clone())),
    }
    let out: String = lines.iter().map(|(l, d)| format!("{l} {d}\n")).collect();
    let tmp = home.join("lanes.conf.new");
    std::fs::create_dir_all(home).and_then(|_| std::fs::write(&tmp, out)).and_then(|_| std::fs::rename(&tmp, &path)).map_err(|e| format!("{}: {e}", path.display()))
}

/// The node's receipt for lease `id` with no survivor: the only answer that frees its capacity. A
/// lease the node holds no record of counts once the node swept its marked processes (`unknown`).
fn cleanup_confirmed(v: &makepad_strict_json::Value, id: &str) -> bool {
    v.get("ended").and_then(|v| v.as_str()) == Some(id)
        && v.get("err").is_none()
        && v.get("pending").is_none()
        && v.get("leak").and_then(|v| v.as_arr()).is_some_and(|v| v.is_empty())
}

/// An error answer names the build this master runs (`master_rev`): a client of another build
/// says which side lags instead of only the refusal ([`super::client`]'s `one`). The CLI of a
/// landing asked a master that had not taken it yet for `stats route` and printed only the old
/// master's usage line for 8 min (11-15).
fn err(e: &str) -> String {
    format!("{{\"err\":{},\"master_rev\":{}}}", json_str(e), json_str(super::caps::hub_rev()))
}

/// The dev switches in `nodes.conf` (`<node> ... dev=on|off`).
fn read_dev(path: &Path) -> HashMap<String, bool> {
    let mut out = HashMap::new();
    for line in std::fs::read_to_string(path).unwrap_or_default().lines() {
        let line = line.split('#').next().unwrap_or("");
        let mut w = line.split_whitespace();
        let Some(name) = w.next() else { continue };
        if let Some(d) = w.find_map(|kv| kv.strip_prefix("dev=")) {
            out.insert(name.to_string(), d == "on");
        }
    }
    out
}

/// The boxes whose `nodes.conf` line says `serial=on` (no word: off).
fn read_serial(path: &Path) -> HashSet<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut w = line.split('#').next().unwrap_or("").split_whitespace();
            let name = w.next()?;
            w.any(|kv| kv == "serial=on").then(|| name.to_string())
        })
        .collect()
}

/// Sets `dev=` on the node's line of `nodes.conf` (appends a line for a node it lacks).
fn write_dev(path: &Path, node: &str, on: bool) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut found = false;
    let mut lines: Vec<String> = text
        .lines()
        .map(|l| {
            let body = l.split('#').next().unwrap_or("");
            if body.split_whitespace().next() != Some(node) {
                return l.to_string();
            }
            found = true;
            let mut w: Vec<String> = body.split_whitespace().filter(|kv| !kv.starts_with("dev=")).map(str::to_string).collect();
            w.push(format!("dev={}", if on { "on" } else { "off" }));
            let comment = l.find('#').map(|i| format!(" {}", &l[i..])).unwrap_or_default();
            format!("{}{comment}", w.join(" "))
        })
        .collect();
    if !found {
        lines.push(format!("{node} dev={}", if on { "on" } else { "off" }));
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("conf.new");
    std::fs::write(&tmp, format!("{}\n", lines.join("\n")))?;
    std::fs::rename(&tmp, path)
}

/// The user's block list (`blocked`: one lane or agent per line).
/// `~/.makepad/devhub/desk-links`: the Desk Link endpoints the nodes report in their caps (JIT
/// hosts that serve their own render), one `<node> <ip>:<port>` line each, for the viewer
/// (apps/apps/desklink lists them as desktops). Rewritten when it changes; empty when none listens.
pub fn desk_links_path(home: &Path) -> PathBuf {
    home.join("desk-links")
}

pub fn desk_links(nodes: &[NodeView]) -> String {
    let mut text = String::new();
    for n in nodes.iter().filter(|n| n.up) {
        let Some(d) = n.caps.as_ref().and_then(|c| c.desk_link.as_ref()).filter(|d| d.on && d.port > 0) else { continue };
        let ip = n.addr.rsplit_once(':').map_or(n.addr.as_str(), |(h, _)| h);
        if !ip.is_empty() {
            text.push_str(&format!("{} {ip}:{}\n", n.name, d.port));
        }
    }
    text
}

fn write_desk_links(home: &Path, nodes: &[NodeView]) {
    let path = desk_links_path(home);
    let text = desk_links(nodes);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        let tmp = path.with_extension("new");
        let _ = std::fs::write(&tmp, &text).and_then(|_| std::fs::rename(&tmp, &path));
    }
}

/// `<home>/heard/<node>`: when a box that stopped answering last answered (ms) and its caps line.
/// A box off since before the master's restart still counts as what it was: a CI shard only it
/// takes says "box down: <node> (since ..)", not "none is set up" (one went off 11-07 and every
/// nightly run after said the second, 11-10). A box no master has heard has its first miss and
/// [`NEVER_HEARD`] for a line. Either way a new master counts its time down from then
/// ([`Sched::seed_unheard`]).
const HEARD: &str = "heard";
/// The caps line kept for a box no master heard: it parses as no caps ([`LeaseMaster::heard`]).
const NEVER_HEARD: &str = "-";

/// The suffix of the file beside a box's [`HEARD`] file that says its spell unheard was said
/// ([`LeaseMaster::say_unheard`]).
const TOLD: &str = ".told";

/// How long a box goes unheard before that is said ([`LeaseMaster::say_unheard`]): a hub's restart
/// for its update takes 10-20 s, a box's reboot a few minutes.
const UNHEARD_SAY_MS: u64 = 5 * 60_000;

fn read_heard(dir: &Path) -> HashMap<String, (u64, String, bool)> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        let text = std::fs::read_to_string(e.path()).ok()?;
        let (ms, line) = text.trim_end().split_once('\n')?;
        makepad_devhub_conf::valid_name(&name).then_some(())?;
        Some((name, (ms.parse().ok()?, line.to_string(), true)))
    }).collect()
}

/// The spells of older code main was told of ([`super::sched::Sched::stale_told_text`]), kept
/// for the next master's start.
const STALE_TOLD: &str = "stale-told";

/// Each box's lease-free minutes ([`super::sched::Action::Resting`]), appended as they close and
/// cut to the last day at each start: a box's resting load is a day's ([`super::sched::Sched::restore_resting`]).
const RESTING: &str = "resting";

fn read_blocked(home: &Path) -> Vec<String> {
    std::fs::read_to_string(home.join("blocked")).unwrap_or_default().lines().map(str::trim).filter(|l| makepad_devhub_conf::valid_name(l)).map(str::to_string).collect()
}

fn write_blocked(home: &Path, list: &[String]) {
    let _ = std::fs::create_dir_all(home);
    let tmp = home.join("blocked.new");
    if std::fs::write(&tmp, list.iter().map(|l| format!("{l}\n")).collect::<String>()).is_ok() {
        let _ = std::fs::rename(&tmp, home.join("blocked"));
    }
}

/// How much of a record file's end [`write_cut`] reads for a line already written: one the
/// previous master appended in the moment before its live set said so. Read whole, the 420 MB
/// ledger would be read twice at a master's start; a line past this bound is written again, once.
const CUT_TAIL: u64 = 1 << 20;

/// The lines of ended leases a restart cut before the previous master wrote them, to the ledger
/// ([`Sched::take_unledgered`]) or to `costs.jsonl` ([`Sched::take_uncosted`]): each as its end
/// left it, marked `"cut":"restart"` (its teardown and report were not measured, nor its box's end
/// report). One already in the file's end, whose `key` names its lease, is not written again.
fn write_cut(path: &Path, key: &str, lines: Vec<(String, String)>) {
    use std::io::Read;
    if lines.is_empty() { return; }
    let mut tail = Vec::new();
    if let Ok(mut f) = std::fs::File::open(path) {
        let len = f.metadata().map_or(0, |m| m.len());
        if f.seek(std::io::SeekFrom::Start(len.saturating_sub(CUT_TAIL))).is_ok() { let _ = f.read_to_end(&mut tail); }
    }
    let tail = String::from_utf8_lossy(&tail);
    let text: String = lines.iter()
        .filter(|(id, _)| !tail.contains(&format!("\"{key}\":{}", json_str(id))))
        .filter_map(|(_, line)| Some(format!("{},\"cut\":\"restart\"}}\n", line.strip_suffix('}')?)))
        .collect();
    if text.is_empty() { return; }
    let name = path.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")));
    match std::fs::OpenOptions::new().create(true).append(true).open(path).and_then(|mut f| f.write_all(text.as_bytes())) {
        Ok(()) => eprintln!("devhub lease: {name}: {} line(s) whose end the restart cut written, marked cut", text.lines().count()),
        Err(e) => eprintln!("devhub lease: {name}: the lines whose end the restart cut: {e}"),
    }
}

/// Consume only newline-terminated ledger records. A writer can finish the last line later.
fn complete_lines(file: &mut File, start: u64, mut visit: impl FnMut(&str)) -> io::Result<u64> {
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::with_capacity(64 << 10, file);
    let mut offset = start;
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(n) if line.ends_with('\n') => {
                visit(&line);
                offset += n as u64;
            }
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                // read_line consumed the invalid record. Skip it only if it was complete.
                let last = reader.seek(SeekFrom::Current(-1))?;
                if reader.fill_buf()?.first() != Some(&b'\n') { break; }
                reader.consume(1);
                offset = last + 1;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(offset)
}

/// The next lease number after the ledger's highest.
fn next_id(home: &Path) -> u64 {
    let mut file = match File::open(home.join("leases.jsonl")) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return 1,
        Err(e) => panic!("cannot establish next lease ID: {e}"),
    };
    let path = home.join(NEXT_ID_SNAP_FILE);
    let (start, mut max_id) = match costs::load_next_id_snap(&path, &mut file) {
        Ok(Some((anchor, max))) => (anchor.offset, max),
        Ok(None) => (0, 0),
        Err(e) => {
            eprintln!("devhub lease: rebuilding {NEXT_ID_SNAP_FILE}: {e}");
            (0, 0)
        }
    };
    let end = complete_lines(&mut file, start, |line| {
        if let Some(id) = line.split_once("\"id\":\"L").and_then(|(_, s)| s.split_once('"')).and_then(|(n, _)| n.parse::<u64>().ok()) {
            max_id = max_id.max(id);
        }
    }).expect("cannot establish next lease ID from ledger");
    if end > start {
        if let Err(e) = FileAnchor::compute(&mut file, end).and_then(|a| costs::write_next_id_snap(&path, a, max_id)) {
            eprintln!("devhub lease: writing {NEXT_ID_SNAP_FILE}: {e}");
        }
    }
    if max_id == 0 { 1 } else { max_id + 1 }
}

/// Standard base64 (the node's `lease-log` / `recover-get` data).
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let b: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=').collect();
    let mut out = Vec::with_capacity(b.len() * 3 / 4);
    for ch in b.chunks(4) {
        let mut n = 0u32;
        for (i, c) in ch.iter().enumerate() {
            n |= val(*c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if ch.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if ch.len() > 3 {
            out.push(n as u8);
        }
        if ch.len() == 1 {
            return None;
        }
    }
    Some(out)
}

/// Where a lease's test artifacts are kept on the master ([`LeaseMaster::keep_artifacts`]).
pub(crate) fn artifacts_dir(home: &Path, id: &str) -> PathBuf {
    home.join("lease-logs").join(format!("{id}.artifacts"))
}

pub fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A timed run whose box spent this much CPU (% of one core, mean) outside it was not quiet.
pub const NOISY_CPU_PCT: f64 = 50.0;
/// A GPU timing (a Mac's gpu work, [`super::sched::Req::gpu`]) starts once its box's GPU is busy
/// less than this (% of the device) outside its leases: the GPU is what it measures. The CPU a
/// Mac's own services take beside it is not: Spotlight, XProtect and an app's helper kept 0.5-1.2
/// cores busy on a 16-core Mac at all times, and a gpu lease first in line on it never started
/// (11-10).
pub const NOISY_GPU_PCT: f64 = 10.0;
/// Why a timed run's box was not quiet ([`box_line`]'s `box`), if it was not: what ran outside it
/// took [`NOISY_CPU_PCT`] on average. Its timings are not clean, and its release line says so: a
/// timed gate on a Mac a person's desktop shared ran single runs at 56-280 s against 7.6 s, its
/// numbers handed back as any other's (11-10). Its load is no verdict here: under the run it
/// counts the run's own threads (a timed build's rustc frontends took a box past its cores).
///
/// A GPU timing's (`gpu`) is judged by what it measures: the GPU busy outside it,
/// [`NOISY_GPU_PCT`] or more on average; the CPU outside it is a figure in its [`box_line`]. One
/// whose GPU told no use outside it is not judged.
pub fn unquiet(b: &makepad_strict_json::Value) -> Option<String> {
    if b.get("gpu").and_then(|g| g.as_bool()) == Some(true) {
        let outside = b.get("outside_gpu_pct").and_then(super::num)?;
        return (outside >= NOISY_GPU_PCT).then(|| format!("its GPU was {outside:.0}% busy outside it on average"));
    }
    let outside = b.get("outside_cpu_pct").and_then(super::num)?;
    (outside >= NOISY_CPU_PCT).then(|| format!("{outside:.0}% of a core ran outside it on average"))
}

/// A timed lease's `box` (what shared its box, the node's looks every 10 s) in a line: `load1 max
/// 2.3; outside it 30% of a core (max 45%): makepad-app-aihub (under makepad-app-wm) 17% (13% in
/// its child processes), makepad-app-wm 5%; its hub 1%; no process showed 6% (interrupts 4%)`.
/// What no process showed is Linux's; a box from an older hub has neither it nor the hub's.
pub fn box_line(b: &makepad_strict_json::Value) -> String {
    let n = |k: &str| b.get(k).and_then(super::num).unwrap_or(0.0);
    let busiest = |key: &str| {
        let by: Vec<String> = b.get(key).and_then(|a| a.as_arr()).unwrap_or(&[]).iter().filter_map(|p| {
            let p = p.as_arr()?;
            let kids = p.get(2).and_then(super::num).filter(|k| *k >= 1.0).map_or(String::new(), |k| format!(" ({k:.0}% in its child processes)"));
            Some(format!("{} {:.0}%{kids}", p.first()?.as_str()?, p.get(1).and_then(super::num)?))
        }).collect();
        if by.is_empty() { String::new() } else { format!(": {}", by.join(", ")) }
    };
    let hub = b.get("hub_cpu_pct").and_then(super::num).map_or(String::new(), |h| format!("; its hub {h:.0}%"));
    let unseen = b.get("unseen_cpu_pct").and_then(super::num).map_or(String::new(), |u| format!("; no process showed {u:.0}% (interrupts {:.0}%)", n("irq_cpu_pct")));
    let gpu = if b.get("outside_gpu_pct").is_some() { format!("; its GPU busy outside it {:.0}% (max {:.0}%){}", n("outside_gpu_pct"), n("outside_gpu_pct_max"), busiest("gpu_busiest")) } else { String::new() };
    format!("load1 max {:.1}; outside it {:.0}% of a core (max {:.0}%){}{hub}{unseen}{gpu}", n("load1_max"), n("outside_cpu_pct"), n("outside_cpu_pct_max"), busiest("busiest"))
}

/// The tests a libtest output names under its last `failures:`, at most 20.
pub(crate) fn failed_names(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let Some(at) = lines.iter().rposition(|l| *l == "failures:") else { return Vec::new() };
    lines[at + 1..].iter().map(|l| l.trim()).skip_while(|l| l.is_empty()).take_while(|l| !l.is_empty()).take(20).map(str::to_string).collect()
}

pub(super) fn strs(v: Option<&makepad_strict_json::Value>) -> Vec<String> {
    v.and_then(|a| a.as_arr()).map(|a| a.iter().map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| super::num(x).map(|n| (n as i64).to_string()).unwrap_or_default())).collect()).unwrap_or_default()
}

/// `devhub stats calls`: the last day's live calls as their boxes metered them
/// ([`Master::ledger_call`]), per class and kind, launches apart from calls: how many, their
/// peak cores (the busiest [`super::exec::CALL_WINDOW`]) at p50, p90 and most, their mean cores and
/// their median wall. What a live session's call charge would be sized from.
fn call_stats(path: &Path, now: u64) -> Result<String, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let since = now.saturating_sub(86_400_000);
    let mut by: BTreeMap<(String, String, bool), Vec<(f64, f64, f64)>> = BTreeMap::new();
    for v in text.lines().filter_map(|l| makepad_strict_json::parse(l.as_bytes()).ok()) {
        if v.get("how").and_then(|h| h.as_str()) != Some("call") { continue; }
        let n = |k| v.get(k).and_then(super::num).filter(|n| n.is_finite());
        let (Some(class), Some(peak), Some(mean), Some(ms)) = (v.get("class").and_then(|c| c.as_str()), n("peak_cores"), n("mean_cores"), n("call_ms")) else { continue };
        if n("ended_ms").is_none_or(|t| (t as u64) < since) { continue; }
        let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("").to_string();
        by.entry((class.to_string(), kind, v.get("launch").and_then(|l| l.as_bool()).unwrap_or(false))).or_default().push((peak, mean, ms));
    }
    if by.is_empty() { return Ok("no live calls metered in the last day\n".into()); }
    let at = |sorted: &[f64], tenths: usize| sorted[(sorted.len() * tenths).div_ceil(10).max(1) - 1];
    let mut out = format!("live calls in the last day: peak cores (the busiest {} s) p50/p90/max, mean cores, median wall\n", super::exec::CALL_WINDOW.as_secs());
    for ((class, kind, launch), samples) in &by {
        let sorted = |f: fn(&(f64, f64, f64)) -> f64| { let mut v: Vec<f64> = samples.iter().map(f).collect(); v.sort_by(f64::total_cmp); v };
        let (peaks, walls) = (sorted(|s| s.0), sorted(|s| s.2));
        let mean = samples.iter().map(|s| s.1).sum::<f64>() / samples.len() as f64;
        out.push_str(&format!("  {class} ({kind}) {}: {} sample(s), peak {:.1}/{:.1}/{:.1}, mean {mean:.1}, wall {:.1} s\n", if *launch { "launch" } else { "call" }, samples.len(), at(&peaks, 5), at(&peaks, 9), peaks[peaks.len() - 1], at(&walls, 5) / 1000.0));
    }
    Ok(out)
}

/// A lane's grant ends, including predecessors outside the reporting hour.
#[derive(Default)]
struct QueueGrantEnds {
    ends: Vec<(u64, u64, Box<str>)>, // (chain's asked_ms, ended_ms, lease id)
    sorted: bool,
}

impl QueueGrantEnds {
    fn predecessor(&mut self, id: &str, asked: u64, queued: u64) -> Option<u64> {
        if !self.sorted {
            self.ends.sort_unstable_by_key(|(a, e, _)| (*a, *e));
            self.sorted = true;
        }
        let after = self.ends.partition_point(|(a, e, _)| (*a, *e) <= (asked, queued));
        self.ends[..after].iter().rev().take_while(|(a, _, _)| *a == asked)
            .find(|(_, _, other)| other.as_ref() != id).map(|(_, end, _)| *end)
    }
}

/// The request fields used by sched::owed_ci are recorded even in rows whose other
/// request fields the current Req parser cannot read.
fn queue_ledger_owed_ci(row: &makepad_strict_json::Value) -> bool {
    let Some(req) = row.get("req") else { return false };
    let field = |k| req.get(k).or_else(|| row.get(k)).and_then(|v| v.as_str());
    field("agent") == Some("devhub-ci")
        && req.get("prio").and_then(|p| p.as_u64()) == Some((super::sched::DEFAULT_PRIO - 1) as u64)
        && (field("kind") == Some(Kind::Ci.as_str()) || field("lane") == Some(super::sched::CI_LANE))
}

/// Waits completed by grants in the last hour; live grants supplement the ended ledger.
fn queue_stats(home: &Path, index: &Mutex<super::history::TimeIndex>, leases: &[Lease], now: u64) -> Result<String, String> {
    #[derive(Default)]
    struct Counts { granted: usize, queued: usize, waits: usize, sum: u128, max: u64 }
    impl Counts {
        fn line(&self, class: &str) -> String {
            let (avg, max) = if self.waits == 0 { ("-".into(), "-".into()) } else {
                (format!("{:.1}s", self.sum as f64 / self.waits as f64 / 1000.0), format!("{:.1}s", self.max as f64 / 1000.0))
            };
            format!("{class:<8} {:>11} {:>10} {avg:>10} {max:>10} {:>7}\n", self.granted, self.queued, self.waits)
        }
    }
    let since = now.saturating_sub(3_600_000);
    let mut waits = HashMap::new();
    let mut by_lane = HashMap::<String, QueueGrantEnds>::new();
    let mut record_end = |lane: &str, id: &str, asked: u64, granted: u64, ended: u64| {
        if asked <= granted && granted <= ended && asked < ended && ended <= now {
            by_lane.entry(lane.to_owned()).or_default().ends.push((asked, ended, id.into()));
        }
    };
    let path = home.join("leases.jsonl");
    let read = |ranges: io::Result<Vec<(u64, u64)>>| {
        let lines = ranges.and_then(|r| super::history::read_lines(&path, &r)).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok::<_, String>(lines.into_iter().filter_map(|line| makepad_strict_json::parse(&line).ok()))
    };
    let from = super::prof::agent_lookback(since);
    let recent = index.lock().unwrap().lines(&path, from, now);
    let rows: Vec<_> = read(recent)?.collect();
    for v in &rows {
        let n = |k| v.get(k).and_then(|v| v.as_u64());
        let (Some(id), Some(asked), Some(granted)) = (v.get("id").and_then(|v| v.as_str()), n("asked_ms"), n("granted_ms")) else { continue };
        let lane = v.get("lane").and_then(|v| v.as_str());
        if let (Some(lane), Some(ended)) = (lane, n("ended_ms")) {
            record_end(lane, id, asked, granted, ended);
        }
        if granted < since || granted > now || asked > granted { continue; }
        let req = v.get("req").and_then(|r| Req::parse(&r.to_json()).ok());
        let class = v.get("cost").and_then(|v| v.as_str()).and_then(CostClass::parse)
            .or_else(|| req.as_ref().map(|r| r.asked_cost()))
            .or_else(|| v.get("kind").and_then(|v| v.as_str()).and_then(Kind::parse).map(CostClass::default_for));
        let Some(class) = class else { continue };
        let runs_place = req.as_ref().is_some_and(super::sched::runs_place);
        let wait = if runs_place { n("queued_ms").unwrap_or(granted - asked) } else { granted - asked };
        let chain = if runs_place || queue_ledger_owed_ci(v) { None } else {
            let queued = v.get("phases").and_then(|p| p.as_arr()).and_then(|p| p.iter()
                .find(|s| s.get("phase").and_then(|s| s.as_str()) == Some("queued")))
                .and_then(|s| s.get("start_ms")).and_then(|t| t.as_u64());
            lane.zip(queued.filter(|q| asked < *q && *q <= granted)).map(|(lane, q)| (lane.to_owned(), asked, q))
        };
        waits.insert(id.to_owned(), (class, wait, chain));
    }
    let mut counts: BTreeMap<_, Counts> = [CostClass::Small, CostClass::Medium, CostClass::Large].into_iter().map(|c| (c, Counts::default())).collect();
    for l in leases {
        let c = counts.get_mut(&l.cost_class).unwrap();
        match l.state {
            State::Starting | State::Granted => c.granted += 1,
            State::Queued => c.queued += 1,
            State::Ended(_) => {}
        }
        if let (Some(granted), Some(ended)) = (l.granted_ms, l.ended_ms) {
            record_end(&l.req.lane, &l.id, l.asked_ms, granted, ended);
        }
        if let Some(granted) = l.granted_ms.filter(|g| *g >= since && *g <= now && l.asked_ms <= *g) {
            let chain = if super::sched::runs_place(&l.req) || super::sched::owed_ci(l) { None } else {
                l.phases.0.iter().find(|s| s.phase == "queued").map(|s| s.start)
                    .filter(|q| l.asked_ms < *q && *q <= granted).map(|q| (l.req.lane.to_string(), l.asked_ms, q))
            };
            let wait = if super::sched::owed_ci(l) { granted - l.asked_ms } else { l.waited_ms(granted) };
            waits.insert(l.id.clone(), (l.cost_class, wait, chain));
        }
    }
    // A chain can predate the report. Fetch only earlier steps sharing the original
    // request time, including those of a grant still held by the scheduler.
    let earlier: HashSet<_> = waits.values().filter_map(|(_, _, chain)| chain.as_ref().map(|(_, start, _)| *start)).filter(|&t| t < from).collect();
    if let Some(&first) = earlier.iter().min() {
        let prior = index.lock().unwrap().matching(&path, first, from, |start, end| end < from && earlier.contains(&start));
        for v in read(prior)? {
            let n = |k| v.get(k).and_then(|v| v.as_u64());
            let name = |k| v.get(k).and_then(|v| v.as_str());
            if let (Some(lane), Some(id), Some(asked), Some(granted), Some(ended)) = (name("lane"), name("id"), n("asked_ms"), n("granted_ms"), n("ended_ms")) {
                record_end(lane, id, asked, granted, ended);
            }
        }
    }
    for (id, (class, mut wait, chain)) in waits {
        if let Some((lane, asked, queued)) = chain {
            if let Some(end) = by_lane.get_mut(&lane).and_then(|ends| ends.predecessor(&id, asked, queued)) {
                wait -= end - asked;
            }
        }
        let c = counts.get_mut(&class).unwrap();
        c.waits += 1;
        c.sum += wait as u128;
        c.max = c.max.max(wait);
    }
    let mut text = "queue now; waits for grants in the last hour (request to grant)\n".to_string();
    text += &format!("{:<8} {:>11} {:>10} {:>10} {:>10} {:>7}\n", "class", "granted now", "queued now", "avg wait", "max wait", "samples");
    let mut total = Counts::default();
    for (class, c) in counts {
        text += &c.line(class.as_str());
        total.granted += c.granted;
        total.queued += c.queued;
        total.waits += c.waits;
        total.sum += c.sum;
        total.max = total.max.max(c.max);
    }
    text += &total.line("total");
    let records = rows.into_iter().filter_map(|v| Some((v.get("id")?.as_str()?.to_owned(), v))).collect();
    Ok(super::prof::agent_waits(home, leases, 1, None, now, false, records)? + &text)
}

fn abs_keep(p: &Path) -> PathBuf {
    if p.is_absolute() {
        super::client::abs_keep_path(p, Path::new("/"))
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        super::client::abs_keep_path(p, &cwd)
    }
}

fn normalized_keep_str(k: &str) -> Result<String, String> {
    let real = super::client::abs_keep_path(Path::new(k), Path::new("/"));
    real.to_str()
        .filter(|p| !p.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or_else(|| "--keep: needs a UTF-8 path without control characters".to_string())
}

fn same_keep(l: &Lease, dst: &Path) -> bool {
    l.req.keep_dir.as_deref().is_some_and(|p| Path::new(p) == dst)
}

impl LeaseMaster {
    /// The master that sends a node's store the objects it lacks this way ([`FillObjects`]).
    #[cfg(feature = "checkout")]
    pub(crate) fn with_fill_objects(mut self, fill: FillObjects) -> LeaseMaster {
        self.fill_objects = Some(fill);
        self
    }

    pub fn new(machine: &str, home: PathBuf, ask: Ask, publish: Publish, clock: Clock, ensure_rev: Option<EnsureRev>, inline: bool) -> LeaseMaster {
        // ids a previous master gave out and no file names yet (a grant in flight at its exec) stay
        // unused: a holder of one would take a new lease's place (a lane's run once kept the id a new lease was given)
        let next = next_id(&home);
        let next = if next > 1 { next + 1000 } else { next };
        let heard = read_heard(&home.join(HEARD));
        // the leases a previous master granted and did not end: their holders and nodes still
        // run them (a restart of the master must not cost them their work)
        let mut sched = Sched::new(machine, next);
        let now = clock();
        sched.nodes_settle_ms = now + super::sched::RESTORE_GRACE_MS;
        sched.ended_from_ms = now;
        if !inline {
            sched.hold_beat_expiry();
        }
        let mut restored_own = Vec::new();
        // a cleanup the previous master did not see confirmed: its end goes to the node again
        // (its answer is the cleanup's receipt, or that it still runs)
        let mut ends_later = Vec::new();
        let mut restored_ids = Vec::new();
        let restored_text = std::fs::read_to_string(home.join("leases.live")).unwrap_or_default();
        for line in restored_text.lines() {
            if let Some(id) = sched.restore(line, now) {
                restored_ids.push(id);
            }
        }
        sched.normalize_keep_dirs(|k| normalized_keep_str(k).unwrap_or_else(|_| k.to_owned()));
        for id in restored_ids {
            #[cfg(feature = "checkout")]
            if sched.get(&id).is_some_and(|l| l.state == State::Granted) { clear_stopped_lease(&home, &id); }
            if sched.get(&id).is_some_and(|l| l.req.master && matches!(l.state, State::Granted | State::Starting)) { restored_own.push(id.clone()); }
            if let Some((node, req)) = sched.cleaning_req(&id) {
                if let Some(dst) = &req.keep_dir { sched.keep_pending.insert(id.clone(), dst.clone()); }
                ends_later.push(DeferredEnd { node, lane: req.lane.into(), keep_dir: req.keep_dir.map(PathBuf::from), end_line: format!("lease-end {id} released"), id });
            }
        }
        // ended leases whose ledger and costs lines the previous master did not write: written now
        write_cut(&home.join("leases.jsonl"), "id", sched.take_unledgered());
        write_cut(&home.join("costs.jsonl"), "lease", sched.take_uncosted());
        sched.blocked = read_blocked(&home);
        // the spells of older code main was told of stay told ([`Action::StaleTold`])
        sched.restore_stale_told(&std::fs::read_to_string(home.join(STALE_TOLD)).unwrap_or_default());
        // each box's lease-free minutes of the last day, the file cut to them
        let kept = sched.restore_resting(&std::fs::read_to_string(home.join(RESTING)).unwrap_or_default(), now);
        let tmp = home.join(format!("{RESTING}.new"));
        if let Err(e) = std::fs::write(&tmp, kept).and_then(|_| std::fs::rename(&tmp, home.join(RESTING))) {
            eprintln!("devhub master: the boxes' lease-free minutes: {e}");
        }
        // the samples of the panel's window come back from the history: a restart shows no gap
        let mut history = super::history::History::new(home.join("samples"), super::panel::FIELDS.len());
        for (node, samples) in super::panel::recent(&mut history, now, super::panel::PRESSURE_KEEP_MS) {
            sched.restore_pressure(&node, samples);
        }
        let past = super::panel::PastIndex::new(&home);
        // A restart closes the last sampled interval at its last tick, not at startup.
        let profile_live = home.join("profile.live");
        if let Ok(live) = std::fs::read_to_string(&profile_live) {
            match std::fs::OpenOptions::new().create(true).append(true).open(home.join("profile.jsonl")).and_then(|mut f| f.write_all(live.as_bytes())) {
                Ok(()) => { let _ = std::fs::remove_file(&profile_live); }
                Err(e) => eprintln!("devhub: profile recovery: {e}"),
            }
        }
        LeaseMaster {
            machine: machine.to_string(),
            up_ms: crate::proto::wall_ms(),
            network: Mutex::new(None),
            awake: Mutex::new(None),
            sched: Mutex::new(sched),
            keep_done: Default::default(),
            keep_wait: Duration::from_secs(30),
            route_asks: Mutex::new(HashMap::new()),
            ask,
            publish,
            clock,
            ensure_rev,
            fill_objects: None,
            home,
            costs: Mutex::new(CostsCursor::default()),
            costs_checkpoint_delta: costs::CHECKPOINT_DELTA_BYTES,
            profile_writer: Mutex::new(0),
            inline,
            marks: Mutex::new(HashMap::new()),
            input_calls: Mutex::new(HashMap::new()),
            holders: Mutex::new(HashMap::new()),
            pushed: Mutex::new(HashMap::new()),
            serial_on: Mutex::new(HashSet::new()),
            serial_failed: Mutex::new(HashMap::new()),
            jit_seen: Mutex::new(HashMap::new()),
            hub_seen: Mutex::new(HashMap::new()),
            cleanups: Mutex::new(HashMap::new()),
            cleaned: std::sync::Condvar::new(),
            changes: (Mutex::new(0), std::sync::Condvar::new()),
            saved: Mutex::new(SavedLive { text: restored_text, stamp: None }),
            #[cfg(feature = "checkout")]
            pumped: Mutex::default(),
            calling: Mutex::new(Default::default()),
            ends_later: Mutex::new(ends_later),
            weighing: Mutex::default(),
            copying: Mutex::default(),
            history: Mutex::new(history),
            past,
            restored_own: Mutex::new(restored_own),
            agents_seen: Mutex::new(HashMap::new()),
            detached_said: Mutex::new(HashMap::new()),
            stalls: Mutex::new(HashMap::new()),
            heard: Mutex::new(heard),
            unheard_told: Mutex::new(HashSet::new()),
            lane_trees: Mutex::new(None),
        }
    }

    /// Where the lane registry says each live lane's worktree is: a lease of such a lane comes
    /// from there or is refused ([`from_the_lanes_worktree`]).
    pub fn set_lane_trees(&self, trees: LaneTrees) {
        *self.lane_trees.lock().unwrap() = Some(trees);
    }

    fn from_its_worktree(&self, req: &Req) -> Result<(), String> {
        let trees = self.lane_trees.lock().unwrap().clone();
        from_the_lanes_worktree(trees.and_then(|t| t(&req.lane)).as_deref(), req)
    }

    /// The master's own leases a previous master granted that no record of this master's work
    /// `named`: their askers died with it, and nothing follows a run but from its record (a job, a
    /// live run, a leg, a CI step), so each ends now instead of holding its box through the restore
    /// grace (a run of every app, a live run granted before it was noted, 11-03).
    /// Called once, after the workflows read their records back. The leases ended.
    pub fn end_unfollowed(self: &Arc<Self>, named: &dyn Fn(&str) -> bool) -> Vec<String> {
        let ids = std::mem::take(&mut *self.restored_own.lock().unwrap());
        let now = self.now();
        let ended: Vec<String> = {
            let mut s = self.sched.lock().unwrap();
            ids.into_iter().filter(|id| !named(id) && s.end_unfollowed(id, now)).collect()
        };
        if !ended.is_empty() {
            self.pump();
        }
        ended
    }

    pub fn wait_keep(&self, id: &str, wait: Duration) -> KeepWait {
        self.wait_keep_inner(id, Some(wait))
    }

    #[cfg(test)]
    pub(crate) fn wait_keep_done(&self, id: &str) -> KeepWait {
        self.wait_keep_inner(id, None)
    }

    fn wait_keep_inner(&self, id: &str, wait: Option<Duration>) -> KeepWait {
        let start = std::time::Instant::now();
        let mut done = self.keep_done.0.lock().unwrap();
        loop {
            let dst = {
                let s = self.sched.lock().unwrap();
                let Some(dst) = s.keep_pending.get(id) else {
                    return done.get(id).cloned().map_or(KeepWait::None, KeepWait::Outcome);
                };
                #[cfg(test)]
                if wait.is_none() && s.has_queued_end(id) {
                    return KeepWait::Outcome(KeepOutcome::Failed {
                        dst: dst.clone(), why: "lease teardown was not dispatched (persist failed)".into(),
                    });
                }
                dst.clone()
            };
            let Some(wait) = wait else {
                done = self.keep_done.1.wait(done).unwrap();
                continue;
            };
            let left = wait.saturating_sub(start.elapsed());
            if left.is_zero() {
                drop(done);
                self.event(Sev::Warn, format!("{id}: keep wait hit {} s bound; files still landing in {dst}", wait.as_secs()));
                return KeepWait::StillLanding { dst, waited_ms: start.elapsed().as_millis() as u64 };
            }
            done = self.keep_done.1.wait_timeout(done, left).unwrap().0;
        }
    }

    fn finish_keep(&self, id: &str, outcome: Option<KeepOutcome>) {
        let mut done = self.keep_done.0.lock().unwrap();
        let retry = matches!(outcome, Some(KeepOutcome::Deferred { .. }));
        let pending = self.sched.lock().unwrap().finish_keep(id, retry);
        let interrupted = outcome.is_none() && pending.is_some();
        let outcome = outcome.or_else(|| pending.map(|dst| KeepOutcome::Failed {
            dst, why: "lease teardown ended before keep completed".into(),
        }));
        if let Some(outcome) = outcome {
            let evicted = if done.len() >= 256 && !done.contains_key(id) {
                done.keys().min_by_key(|k| k.trim_start_matches('L').parse::<u64>().unwrap_or(0)).cloned()
            } else { None };
            if let Some(old) = &evicted { done.remove(old); }
            let failure = interrupted.then(|| outcome.summary_line(id));
            done.insert(id.into(), outcome);
            drop(done);
            self.keep_done.1.notify_all();
            if let Some(line) = failure { self.event(Sev::Warn, line); }
            if let Some(old) = evicted { self.event(Sev::Info, format!("{old}: expired its cached keep result at the 256-result bound")); }
        }
    }

    pub fn lease_of_holder(&self, pid: u32, keep_dir: Option<&Path>) -> Option<String> {
        let dst = keep_dir.map(abs_keep);
        let s = self.sched.lock().unwrap();
        match dst.as_deref() {
            Some(dst) => s.live_by_holder(pid, |l| l.node.is_some() && same_keep(l, dst))
                .map(|(id, _)| id)
                .or_else(|| s.ended_by_holder(pid, |l| same_keep(l, dst))),
            None => s.live_by_holder(pid, |l| l.node.is_some()).map(|(id, _)| id),
        }
    }

    /// Records that the local holder `pid` for `keep_dir` has been reaped, ending any matching
    /// live or queued lease as `holder-dead` immediately so `keep_pending` is set and teardown
    /// starts before the caller waits on [`Self::wait_keep`]. Returns the lease id if it ran on
    /// a node (whether ended just now or earlier).
    pub fn end_dead_holder(self: &Arc<Self>, pid: u32, keep_dir: &Path) -> Option<String> {
        let dst = abs_keep(keep_dir);
        let now = self.now();
        let (ended, id) = {
            let mut s = self.sched.lock().unwrap();
            if let Some((id, had_node)) = s.live_by_holder(pid, |l| same_keep(l, &dst)) {
                let released = s.release(&id, "holder-dead", now);
                (released, had_node.then_some(id))
            } else {
                (false, s.ended_by_holder(pid, |l| same_keep(l, &dst)))
            }
        };
        if ended {
            self.save_live();
            self.pump();
        }
        id
    }

    fn cleaned_up(&self, id: &str, summary: String) {
        let mut c = self.cleanups.lock().unwrap();
        if c.len() > 256 {
            c.clear();
        }
        c.insert(id.to_string(), summary);
        self.cleaned.notify_all();
    }

    /// The cleanup summary of lease `id`, waiting up to `wait` for it.
    pub fn cleanup_of(&self, id: &str, wait: Duration) -> Option<String> {
        let end = std::time::Instant::now() + wait;
        let mut c = self.cleanups.lock().unwrap();
        loop {
            if let Some(s) = c.get(id) {
                return Some(s.clone());
            }
            let left = end.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            c = self.cleaned.wait_timeout(c, left).unwrap().0;
        }
    }

    #[cfg(test)]
    pub(crate) fn cleanup_of_done(&self, id: &str) -> Result<String, String> {
        // Lock order: cleanups -> sched.
        let mut c = self.cleanups.lock().unwrap();
        loop {
            if let Some(s) = c.get(id) {
                if s.contains("teardown panicked") { return Err(format!("{id}: {s}")); }
                return Ok(s.clone());
            }
            {
                let s = self.sched.lock().unwrap();
                if s.has_queued_end(id) {
                    return Err(format!("{id}: teardown was not dispatched (persist failed)"));
                }
                match s.get(id) {
                    Some(l) if !matches!(l.state, State::Ended(_)) => {
                        return Err(format!("{id} is still {}, not ended", l.state.as_str()));
                    }
                    None if s.cleaning(id).is_none() => {
                        return Err(format!("no lease {id} in scheduler or cleanup"));
                    }
                    _ => {}
                }
            }
            c = self.cleaned.wait(c).unwrap();
        }
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    pub fn hold_local(self: &Arc<Self>, id: &str) -> LocalHold {
        self.local_hold_locked(&mut self.sched.lock().unwrap(), id)
    }

    pub(super) fn local_hold_locked(self: &Arc<Self>, s: &mut Sched, id: &str) -> LocalHold {
        s.hold_local(id);
        LocalHold { master: self.clone(), id: id.to_string() }
    }

    /// The time the machine slept since the lease loop last looked, said to the scheduler before
    /// it judges anything on time ([`Sched::master_slept`]): its tick, a box's unanswered caps.
    /// Whichever looks first after a wake takes it, under the scheduler's lock.
    fn note_sleep(&self, s: &mut Sched) {
        let mut awake = self.awake.lock().unwrap();
        let Some((mono, wall)) = *awake else { return };
        let (mono_now, wall_now) = (std::time::Instant::now(), self.now());
        *awake = Some((mono_now, wall_now));
        let slept = slept_ms(wall_now.saturating_sub(wall), mono_now.saturating_duration_since(mono));
        if slept > 0 { s.master_slept(slept, wall_now); }
    }

    /// `leases.live`: the granted leases, rewritten whole on every grant and end.
    /// The live leases' change count (see [`Self::wait_change`]).
    pub fn generation(&self) -> u64 {
        *self.changes.0.lock().unwrap()
    }

    /// Waits up to `t` for a change of the live leases after `seen` (a [`Self::generation`]).
    pub fn wait_change(&self, seen: u64, t: Duration) {
        let g = self.changes.0.lock().unwrap();
        let _ = self.changes.1.wait_timeout_while(g, t, |n| *n == seen);
    }

    #[cfg(test)]
    pub(crate) fn wait_granted(&self, id: &str) -> Result<(), String> {
        loop {
            let seen = self.generation();
            let state = {
                let s = self.sched.lock().unwrap();
                s.get(id).map(|l| (l.state.clone(), l.reason.clone()))
            };
            match state {
                Some((State::Granted, _)) => return Ok(()),
                Some((State::Ended(how), why)) => return Err(format!("{id} ended ({how}) before grant: {why}")),
                None => return Err(format!("no lease {id}")),
                Some((State::Queued | State::Starting, _)) => {
                    let g = self.changes.0.lock().unwrap();
                    drop(self.changes.1.wait_while(g, |n| *n == seen).unwrap());
                }
            }
        }
    }

    fn save_live(&self) {
        if let Err(e) = self.persist() { self.event(Sev::Err, e); return; }
        *self.changes.0.lock().unwrap() += 1;
        self.changes.1.notify_all();
    }

    /// Whether queued `id` starts on `node` once `gone` have ended ([`Sched::starts_without`]).
    pub fn starts_without(&self, id: &str, node: &str, gone: &[String]) -> bool {
        self.sched.lock().unwrap().starts_without(id, node, gone, proto::wall_ms())
    }

    /// Whether running lease `id` was told to yield ([`Sched::told_to_yield`]): a warm leg ends
    /// after its current step (`orch::warm`).
    pub fn told_to_yield(&self, id: &str) -> bool {
        self.sched.lock().unwrap().told_to_yield(id)
    }

    /// The boxes other than its named one that could start lane `lane`'s queued lease now
    /// ([`Sched::starts_elsewhere`]).
    pub fn starts_elsewhere(&self, lane: &str) -> Vec<String> {
        self.sched.lock().unwrap().starts_elsewhere(lane, proto::wall_ms())
    }

    /// A JIT build on `node` by its measure ([`Sched::jit_build_ms`]).
    pub fn jit_build_ms(&self, node: &str) -> u64 {
        self.sched.lock().unwrap().jit_build_ms(node)
    }

    /// Writes `leases.live` when its text changed: every state change reaches the file at once
    /// (not after a node's teardown), so a restart in between neither loses a lease nor brings an
    /// ended one back.
    fn persist(&self) -> Result<(), String> {
        // Acquire the writer before taking the scheduler snapshot: a waiting writer can
        // never overwrite a newer snapshot with one captured earlier.
        let mut saved = self.saved.lock().unwrap();
        let Some(next) = saved.changed(&self.sched.lock().unwrap()) else { return Ok(()) };
        saved.write(&self.home, next)
    }

    /// See [`Sched::timed_series`].
    pub fn lane_seen_ms(&self, name: &str, dir: &std::path::Path) -> u64 {
        self.sched.lock().unwrap().lane_seen_ms(name, dir)
    }

    /// A route through this master to an app (`<node>:<spec>`, opening `service`): someone looks
    /// at it or drives it ([`Sched::app_touched`]).
    pub fn app_touched(&self, node: &str, spec: &str, service: &str) {
        let now = self.now();
        self.sched.lock().unwrap().app_touched(node, spec, service, now);
    }

    /// See [`Sched::note_progress`].
    pub fn note_progress(&self, id: &str, line: &str) {
        let now = self.now();
        self.sched.lock().unwrap().note_progress(id, line, now);
    }

    /// No other lease of this lane is queued, live, or recently ended.
    pub fn lane_quiet(&self, lane: &str, own: &[&str], now: u64, idle_ms: u64) -> bool {
        let s = self.sched.lock().unwrap();
        // Missing end history cannot prove quiet (including just after a master restart).
        now.saturating_sub(s.ended_from_ms) >= idle_ms &&
            !s.view().iter().chain(s.recent_ended(usize::MAX).iter()).any(|l|
                l.req.lane == lane && !own.contains(&l.id.as_str()) &&
                l.ended_ms.is_none_or(|end| now.saturating_sub(end) < idle_ms))
    }

    /// Copy from the node directly while the caller still holds its live session's call.
    pub fn fetch(&self, node: &str, lane: &str, lease: &str, rel: &str, dst: &Path) -> Result<Vec<(PathBuf, u64)>, String> {
        let files = super::client::fetch_from(&|service, line| (self.ask)(node, service, line), node, lane, lease, rel, dst, false)?;
        if files.is_empty() { return Err(format!("{node}: nothing under {rel} for lane {lane}")); }
        Ok(files)
    }

    // (its one caller, the orch tests, builds with the checkout only)
    #[cfg(all(test, feature = "checkout"))]
    pub(crate) fn test_sched(&self, f: impl FnOnce(&mut Sched)) {
        f(&mut self.sched.lock().unwrap());
    }

    /// The node a granted lease runs on; None: no such lease, or not granted (queued, ended).
    pub fn node_of(&self, id: &str) -> Option<String> {
        self.sched.lock().unwrap().get(id).filter(|l| l.state == State::Granted).and_then(|l| l.node.clone())
    }

    /// Tells granted lease `id`'s run a line (its node's `lease-tell`: the run's `$DEVHUB_TOLD`
    /// file), as a tests run's dealer does: the node it runs on, or why not.
    pub fn tell(&self, id: &str, line: &str) -> Result<String, String> {
        let node = self.node_of(id).ok_or_else(|| format!("{id} is no granted lease"))?;
        self.ask1(&node, "lease-tell", &format!("lease-tell {id} {line}"))?;
        Ok(node)
    }

    #[cfg(feature = "checkout")]
    fn capture_for_stop(&self, id: &str, node: &str, desc: &str) {
        let mut log = format!("== {node}: {desc}\n");
        match self.ask1(node, "lease-why", &format!("lease-why {id}")) {
            Ok(v) => {
                if let Some(step) = v.get("step").and_then(|s| s.as_str()) {
                    log.push_str(&format!("{step}\n"));
                }
                log.push_str(v.get("text").and_then(|s| s.as_str()).unwrap_or(""));
                log.push('\n');
            }
            Err(e) => log.push_str(&format!("could not read lease processes: {e}\n")),
        }
        if let Err(e) = self.keep_log(id, &log) {
            self.event(Sev::Warn, format!("{id} on {node}: could not keep stop capture: {e}"));
        }
        let jits = match self.ask1(node, "lease-jits", &format!("lease-jits {id}")) {
            Ok(v) => v,
            Err(e) => {
                self.event(Sev::Warn, format!("{id} on {node}: could not read Relax apps for stop capture: {e}"));
                return;
            }
        };
        let cmd = format!("{{\"cmd\":\"capture\",\"why\":{}}}", makepad_remote::json_str(&format!("bucket stop: {desc}")));
        if let Some(pids) = jits.get("pids").and_then(|p| p.as_arr()) {
            for pid in pids.iter().filter_map(super::num).map(|n| n as u64) {
                let path = (self.ask)(&format!("{node}:{pid}"), "cmd", &cmd).ok().and_then(|lines| {
                    lines.iter().find_map(|line| makepad_strict_json::parse(line.as_bytes()).ok()?
                        .get("path")?.as_str().map(str::to_string))
                });
                self.keep_stacks(id, node, pid, desc, path.as_deref().unwrap_or("none"));
            }
        }
    }

    #[cfg(feature = "checkout")]
    pub fn stop_lease(self: &Arc<Self>, id: &str, by: &str, why: &str) -> Result<String, String> {
        let no_grant = || format!("{id} is no granted lease");
        let node = self.node_of(id).ok_or_else(no_grant)?;
        let desc = format!("{}{by}{}", crate::bucket::STOPPED_BY, if why.is_empty() { String::new() } else { format!(": {why}") });
        self.capture_for_stop(id, &node, &desc);
        // A restored grant rolls back its record. Once the grant is gone from leases.live,
        // CI can recover the stop even if its worker never heard the verdict.
        let commit = (|| {
            let mut saved = self.saved.lock().unwrap();
            let mut s = self.sched.lock().unwrap();
            if s.get(id).is_none_or(|l| l.state != State::Granted) { return Err((false, no_grant())); }
            if let Err(e) = write_stopped_lease(&self.home, id, &desc) {
                clear_stopped_lease(&self.home, id);
                return Err((true, e));
            }
            let ended_node = s.stop_by(id, &desc, self.now()).unwrap_or(node);
            if let Some(next) = saved.changed(&s) { saved.write(&self.home, next).map_err(|e| (true, e))?; }
            Ok(ended_node)
        })();
        let node = commit.map_err(|(log_err, e)| {
            if log_err { self.event(Sev::Err, format!("{id}: could not commit manual stop: {e}")); }
            e
        })?;
        self.pump();
        Ok(node)
    }

    /// Whether `pid`, a process of `lease`, still runs on `node` (`lease-pid`): its start (the same
    /// process as `start` when given), None once it is gone. Err: no answer (the box away, an
    /// older hub): nothing is known.
    pub fn lease_pid(&self, node: &str, lease: &str, pid: u32, start: Option<u64>) -> Result<Option<u64>, String> {
        let v = self.ask1(node, "lease-pid", &format!("lease-pid {lease} {pid}{}", start.map_or(String::new(), |s| format!(" {s}"))))?;
        let alive = v.get("alive").and_then(|a| a.as_bool()).ok_or_else(|| format!("{node} lease-pid: no alive in its answer"))?;
        Ok(alive.then(|| v.get("start").and_then(super::num).map_or(0, |s| s as u64)))
    }

    pub fn merge_held(&self, dir: &str) -> Option<String> {
        let now = self.now();
        self.sched.lock().unwrap().merge_held(dir, now)
    }

    /// Asks the nodes again to start the leases a previous master left `starting`.
    pub fn resume_starts(self: &Arc<Self>) {
        let list = std::mem::take(&mut self.sched.lock().unwrap().resume);
        for (id, node) in list {
            self.spawn(move |m| m.grant(&id, &node));
        }
    }

    fn event(&self, sev: Sev, line: String) {
        (self.publish)(hub_record(&self.machine, "", 0, "lease", sev, line, String::new()));
    }

    fn ask1(&self, node: &str, service: &str, line: &str) -> Result<makepad_strict_json::Value, String> {
        let lines = (self.ask)(node, service, line)?;
        let first = lines.first().ok_or_else(|| format!("{node} {service}: no answer"))?;
        let v = makepad_strict_json::parse(first.as_bytes()).map_err(|_| format!("{node} {service}: bad answer"))?;
        if let Some(e) = v.get("err").and_then(|e| e.as_str()) {
            return Err(format!("{node} {service}: {e}"));
        }
        Ok(v)
    }

    /// Runs a node call off the caller's thread (inline in tests).
    fn spawn(self: &Arc<Self>, f: impl FnOnce(&Arc<Self>) + Send + 'static) {
        if self.inline {
            return f(self);
        }
        let me = self.clone();
        let task = Arc::new(Mutex::new(Some(f)));
        let worker_task = task.clone();
        let spawn = || {
            #[cfg(test)]
            if tests::FAIL_SPAWN.with(|f| f.get()) {
                return Err(std::io::Error::other("forced by a test"));
            }
            std::thread::Builder::new().name("devhub-lease".into()).spawn(move || {
                let f = worker_task.lock().unwrap().take().unwrap();
                f(&me);
            })
        };
        if let Err(e) = spawn() {
            self.event(Sev::Warn, format!("no thread for a node call ({e}): ran it on the caller's thread"));
            let f = task.lock().unwrap().take().unwrap();
            f(self);
        }
    }

    /// Tail complete cost records, including per-id JIT builds appended between lease ends.
    fn refresh_costs(&self) {
        let result = self.refresh_costs_locked(&mut self.costs.lock().unwrap());
        if let Err(e) = result { self.event(Sev::Warn, format!("refreshing lease costs: {e}")); }
    }

    fn refresh_costs_locked(&self, cursor: &mut CostsCursor) -> io::Result<()> {
        let mut file = match File::open(self.home.join("costs.jsonl")) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let meta = file.metadata()?;
        #[cfg(unix)]
        let ino = std::os::unix::fs::MetadataExt::ino(&meta);
        #[cfg(not(unix))]
        let ino = 0;
        let replaced = cursor.loaded && (meta.len() < cursor.offset || (ino != 0 && cursor.ino != 0 && ino != cursor.ino));
        if cursor.loaded && !replaced && meta.len() == cursor.offset { return Ok(()); }

        let path = self.home.join(COSTS_SNAP_FILE);
        let checkpoint = if !cursor.loaded {
            match costs::load_costs_snap(&path, &mut file) {
                Ok(hit) => hit,
                Err(why) => {
                    self.event(Sev::Warn, format!("rebuilding {COSTS_SNAP_FILE}: {why}"));
                    None
                }
            }
        } else { None };
        let cold = checkpoint.is_none() && (!cursor.loaded || replaced);
        let start = checkpoint.as_ref().map_or(if cold { 0 } else { cursor.offset }, |(a, _)| a.offset);
        let snap_offset = if cold { 0 } else if cursor.loaded { cursor.snap_offset } else { start };
        let should_write = |end: u64| end > 0 && (cold || end - snap_offset >= self.costs_checkpoint_delta);
        let seeded = cold && !cursor.loaded && self.sched.lock().unwrap().has_any_costs();

        let (end, body) = if replaced && meta.len() == 0 {
            self.sched.lock().unwrap().clear_costs();
            (0, None)
        } else if !seeded && (!cursor.loaded || replaced) {
            let mut scratch = Sched::new("", 1);
            if let Some((_, snap)) = checkpoint { scratch.install_cost_snap(snap); }
            let end = complete_lines(&mut file, start, |line| {
                if let Ok(v) = makepad_strict_json::parse(line.as_bytes()) { CostRecords::apply_line(&v, &mut scratch); }
            })?;
            let body = should_write(end).then(|| scratch.encode_costs_body());
            self.sched.lock().unwrap().swap_costs_from(&mut scratch);
            (end, body)
        } else {
            // New records (or a pre-seeded scheduler): parse off-lock and publish the complete batch.
            let mut rows = Vec::new();
            let end = complete_lines(&mut file, start, |line| {
                if let Ok(v) = makepad_strict_json::parse(line.as_bytes()) { rows.push(v); }
            })?;
            let mut sched = self.sched.lock().unwrap();
            for row in &rows { CostRecords::apply_line(row, &mut sched); }
            (end, should_write(end).then(|| sched.encode_costs_body()))
        };
        // An unsuccessful checkpoint must neither replay samples in memory nor claim persistence.
        *cursor = CostsCursor { offset: end, snap_offset, loaded: true, ino };
        if let Some(body) = body {
            let anchor = FileAnchor::compute(&mut file, end)?;
            costs::write_costs_snap(&path, anchor, &body)?;
            cursor.snap_offset = end;
        } else if end == 0 && cold {
            match std::fs::remove_file(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }

    /// Places what fits and carries out the scheduler's actions.
    pub fn pump(self: &Arc<Self>) {
        self.refresh_costs();
        let now = self.now();
        #[cfg(feature = "checkout")]
        let mut pumped = self.pumped.lock().unwrap();
        let acts = {
            let mut s = self.sched.lock().unwrap();
            #[cfg(feature = "checkout")]
            pumped.refresh(crate::orch::ctx().as_ref().map(|ctx| &*ctx.store), &mut s);
            *SERIES_KEEP.lock().unwrap_or_else(|e| e.into_inner()) = s.series_lanes(now);
            self.note_sleep(&mut s);
            for id in s.holders_gone(&|pid| crate::procinfo::alive(pid)) {
                s.release(&id, "holder-dead", now);
            }
            s.tick(now)
        };
        #[cfg(feature = "checkout")]
        drop(pumped);
        if let Err(e) = self.persist() {
            self.sched.lock().unwrap().retry_actions(acts);
            self.event(Sev::Err, e);
            return;
        }
        self.act(acts);
    }

    fn act(self: &Arc<Self>, acts: Vec<Action>) {
        for a in &acts {
            if let Action::Profile { closed, live, seq } = a {
                let mut writer = self.profile_writer.lock().unwrap();
                let written = (|| -> std::io::Result<()> {
                    std::fs::create_dir_all(&self.home)?;
                    if !closed.is_empty() { std::fs::OpenOptions::new().create(true).append(true).open(self.home.join("profile.jsonl"))?.write_all(closed.as_bytes())?; }
                    if *seq > *writer {
                        let tmp = self.home.join("profile.live.new");
                        std::fs::write(&tmp, live)?;
                        std::fs::rename(&tmp, self.home.join("profile.live"))?;
                        *writer = *seq;
                    }
                    Ok(())
                })();
                if let Err(e) = written { self.event(Sev::Warn, format!("workflow profile: {e}")); }
            }
        }
        for a in acts {
            match a {
                Action::Profile { .. } => {}
                Action::Event(r) => (self.publish)(r),
                Action::Note { agent, line } => match crate::notes::leave(&self.home, &agent, &line) {
                    Ok(()) => {
                        if self.sched.lock().unwrap().wm_note_written(&agent, &line) { self.save_live(); }
                    }
                    Err(e) => {
                        eprintln!("devhub sched: a note for {agent}: {e}");
                        self.sched.lock().unwrap().wm_note_failed(&agent, &line);
                    }
                },
                Action::Log(line) => eprintln!("devhub sched: {line}"),
                Action::Resting(line) => {
                    let written = std::fs::OpenOptions::new().create(true).append(true).open(self.home.join(RESTING)).and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
                    if let Err(e) = written { self.event(Sev::Warn, format!("devhub sched: a box's lease-free minute: {e}")); }
                }
                Action::StaleTold(text) => {
                    let tmp = self.home.join(format!("{STALE_TOLD}.new"));
                    if let Err(e) = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, self.home.join(STALE_TOLD))) {
                        self.event(Sev::Warn, format!("devhub sched: the spells of older code told: {e}"));
                    }
                }
                Action::Grant { id, node } => {
                    let inspect = self.sched.lock().unwrap().get(&id).is_some_and(|l| !l.req.set_up_on_node());
                    if inspect {
                        // nothing to set up: an inspect lease is the right to talk to a JIT, a
                        // hub build's the room its box's hub builds itself in
                        self.sched.lock().unwrap().started(&id, "{}");
                        self.save_live();
                    } else {
                        self.spawn(move |m| m.grant(&id, &node));
                    }
                }
                Action::End { id, node, how } => self.spawn(move |m| m.end(&id, node.as_deref(), &how)),
                Action::ParkLive { leases, note, resume_after, on_save } => {
                    #[cfg(feature = "checkout")]
                    if let Some(ctx) = crate::orch::ctx() { crate::orch::live::park(&ctx, &leases, &note, resume_after.as_deref(), on_save.as_deref()); }
                    #[cfg(not(feature = "checkout"))]
                    let _ = (leases, note, resume_after, on_save);
                }
                Action::Capture { id, node, why } => self.spawn(move |m| m.capture(&id, &node, &why)),
                Action::MemRecord { id, node, why } => self.spawn(move |m| m.record_memory(&id, &node, &why)),
                Action::HoldGrant { id, node, .. } => {
                    // (a restarted master knows what its boxes hold)
                    self.save_live();
                    self.hold_grant(&id, &node);
                }
                Action::Yield { id, node, why } => self.spawn(move |m| {
                    if let Err(e) = m.ask1(&node, "lease-yield", &format!("lease-yield {id} {why}")) {
                        m.event(Sev::Warn, format!("{id} on {node}: its $DEVHUB_YIELD file was not made: {e}"));
                    }
                }),
                // what the reclaim freed and kept is said: a reclaim that freed nothing left its
                // head waiting 35 min with no word (L1377857, 11-18)
                Action::Reclaim { node, need_gb, keep } => self.spawn(move |m| {
                    match m.ask1(&node, "disk", &format!("disk need {need_gb:.0}{}", keep_said(&keep))) {
                        Ok(v) => {
                            let gb = |k: &str| v.get(k).and_then(super::num).unwrap_or(0.0);
                            let reaches = v.get("reaches_floor").and_then(|r| r.as_bool()).unwrap_or(false);
                            // (short of it, the node's own disk_short warns, saying what it kept); in
                            // the master's log too, which keeps no info records
                            let line = format!("node {node}: its reclaim for {need_gb:.0} GB over its {:.0} GB floor freed {:.1} GB at {:.1} GB free, kept {:.1} GB: {}", gb("floor_gb"), gb("reclaim_gb"), gb("free_gb"), gb("kept_gb"),
                                if reaches { "it reaches the need" } else { "short of the need (its disk_short says what it kept)" });
                            eprintln!("devhub disk: {line}");
                            m.event(Sev::Info, line);
                            // the head it reaches is granted at the next tick, not at the box's next caps round
                            m.sched.lock().unwrap().reclaimed(&node, need_gb, gb("free_gb"), gb("reclaim_gb"), reaches);
                        }
                        Err(e) => m.event(Sev::Warn, format!("node {node}: disk reclaim failed: {e}")),
                    }
                }),
            }
        }
    }

    /// A stalled lease says where it is. Its node's look at its processes and last lines
    /// (`lease-why`) goes to its kept log (`devhub job result <id>`): a leg with no JIT under it
    /// had nothing kept, and its hang in a fixture's stub was read by hand (L634083, 11-08). Its
    /// JITs each capture their state (stacks with tier, compile queue, waits, flight recording)
    /// into one report on its box, and its likely cause and `<node>:<path>` go to the inbox as an
    /// ERR; a run with no JIT under it says so (silence read as a capture that never ran, 11-04).
    /// Then the scheduler holds what was found ([`Sched::captured`]): where it waits, its last
    /// step, where its capture is, which a leg devhub runs names as it ends hung
    /// ([`Sched::end_hung_legs`]); one whose JIT it finds parked ends at once ([`Sched::end_parked`]).
    fn capture(self: &Arc<Self>, id: &str, node: &str, why: &str) {
        let (mut note, mut detail, ended) = self.capture_on(id, node, why);
        if !ended {
            let log = self.lease_log(id);
            if log.exists() {
                note.push(format!("its capture: devhub job result {id} ({})", log.display()));
                detail.push(format!("stacks and processes: `devhub job result {id}` ({})", log.display()));
            }
            let mut s = self.sched.lock().unwrap();
            s.captured(id, &note.join("; "));
            s.wm_captured(id, &detail.join("; "), self.now());
        }
        // (its end, now or by a parked JIT, goes out and is kept at once)
        self.pump();
    }

    /// [`Self::capture`]'s work on the node: what it found, for the hung end's line, and whether
    /// a parked JIT ended the lease.
    fn capture_on(self: &Arc<Self>, id: &str, node: &str, why: &str) -> (Vec<String>, Vec<String>, bool) {
        let mut note = Vec::new();
        match self.ask1(node, "lease-why", &format!("lease-why {id}")) {
            Ok(v) => {
                if let Some(s) = v.get("stuck").filter(|s| !s.is_null()) {
                    let chain = s.get("chain").and_then(|c| c.as_str()).unwrap_or("");
                    let ran = s.get("s").and_then(super::num).map_or(String::new(), |s| format!(", for {}", super::sched::dur(s as u64 * 1000)));
                    note.push(format!("it waits in `{chain}` (pid {}{ran})", s.get("pid").and_then(super::num).unwrap_or(0.0) as u64));
                }
                if let Some(step) = v.get("step").and_then(|s| s.as_str()) { note.push(format!("its last step line `{step}`")); }
                let text = v.get("text").and_then(|t| t.as_str()).unwrap_or("");
                // the tests its runs said have run for over a minute with no result since (exec.rs
                // `got_to`): what runs, for a whole target's run its class does not name
                if let Some(tests) = text.lines().find_map(|l| l.strip_prefix("running for over a minute: ")) {
                    note.push(format!("its tests running for over a minute: {tests}"));
                }
                if let Err(e) = self.keep_log(id, &format!("== {node}: its processes and last lines when it stalled ({why})\n{text}\n")) {
                    note.push(format!("its processes are not kept: {e}"));
                }
            }
            Err(e) => note.push(format!("its processes were not read: {e}")),
        }
        let mut detail = note.clone();
        let pids: Vec<u64> = match self.ask1(node, "lease-jits", &format!("lease-jits {id}")) {
            Ok(v) => v.get("pids").and_then(|p| p.as_arr()).map(|a| a.iter().filter_map(super::num).map(|n| n as u64).collect()).unwrap_or_default(),
            // an older hub without the verb, or the lease gone meanwhile
            Err(e) => {
                self.event(Sev::Info, format!("{id} on {node} stalled: no Relax capture ({e})"));
                detail.push(format!("no Relax capture ({e})"));
                return (note, detail, false);
            }
        };
        if pids.is_empty() {
            self.event(Sev::Info, format!("{id} on {node} stalled ({why}): no Relax app runs under it, nothing to capture"));
            detail.push("no Relax app runs under it".into());
            return (note, detail, false);
        }
        let ask = format!("{{\"cmd\":\"capture\",\"why\":{}}}", makepad_remote::json_str(&format!("devhub: {why}")));
        for pid in pids {
            let answer = (self.ask)(&format!("{node}:{pid}"), "cmd", &ask).and_then(|lines| {
                let v = lines.iter().find_map(|l| makepad_strict_json::parse(l.as_bytes()).ok().filter(|v| v.get("cause").is_some() || v.get("err").is_some())).ok_or("no answer")?;
                if let Some(e) = v.get("err").and_then(|e| e.as_str()) { return Err(e.to_string()); }
                Ok((v.get("cause").and_then(|c| c.as_str()).unwrap_or("").to_string(), v.get("path").and_then(|c| c.as_str()).unwrap_or("").to_string()))
            });
            let stacks = self.keep_stacks(id, node, pid, why, answer.as_ref().map_or("none", |(_, path)| path.as_str()));
            match answer {
                Ok((cause, path)) => {
                    self.event(Sev::Err, format!("{id} on {node} stalled ({why}): Relax app {pid}: {cause} ({node}:{path}{stacks})"));
                    note.push(format!("Relax app {pid}'s capture {node}:{path}"));
                    let flight = path.strip_suffix(".txt").map_or(String::new(), |p| format!(", flight {node}:{p}.mkpf"));
                    detail.push(format!("Relax app {pid}: {cause} (capture {node}:{path}{flight})"));
                    if (cause.starts_with("compile error: ") || cause.starts_with("parked panic: ")) && self.sched.lock().unwrap().end_parked(id, &cause, self.now()) {
                        return (note, detail, true);
                    }
                }
                Err(e) if e.contains("unknown command") => {
                    detail.push(format!("Relax app {pid}: older Relax build without capture"));
                    self.event(Sev::Info, format!("{id} on {node} stalled: Relax app {pid} has no capture yet (an older Relax build{stacks})"));
                }
                // its hub just answered for the lease (its JITs above): a timeout is the JIT's
                // own silence, though the ask says "link lost" (read as the LAN's, 11-17)
                Err(e) if e.contains("timed out") => {
                    detail.push(format!("Relax app {pid}: did not answer capture ({e})"));
                    self.event(Sev::Warn, format!("{id} on {node} stalled: Relax app {pid} did not answer its capture ({e}); {node}'s hub answered for the lease, so Relax, not the network{stacks}"));
                }
                Err(e) => {
                    detail.push(format!("Relax app {pid}: capture failed ({e})"));
                    self.event(Sev::Warn, format!("{id} on {node} stalled: Relax app {pid}'s capture failed: {e}{stacks}"));
                }
            }
        }
        (note, detail, false)
    }

    /// [`Action::MemRecord`]: each JIT of a live session far past its class's measured peak
    /// answers `mem timeline` and `memory` while it lives, kept in `lease-logs/<id>.memory.log`
    /// beside its lease's log; the warning names it ([`super::sched::Sched::memory_recorded`]).
    fn record_memory(self: &Arc<Self>, id: &str, node: &str, why: &str) {
        let kept = self.record_memory_on(id, node, why);
        self.sched.lock().unwrap().memory_recorded(id, why, &kept);
        self.pump();
    }

    /// [`Self::record_memory`]'s work on the node: where its record is, or why there is none.
    fn record_memory_on(&self, id: &str, node: &str, why: &str) -> String {
        let pids: Vec<u64> = match self.ask1(node, "lease-jits", &format!("lease-jits {id}")) {
            Ok(v) => v.get("pids").and_then(|p| p.as_arr()).map(|a| a.iter().filter_map(super::num).map(|n| n as u64).collect()).unwrap_or_default(),
            Err(e) => return format!("its memory was not recorded: its Relax apps were not read ({e})"),
        };
        if pids.is_empty() {
            return "its memory was not recorded: no Relax app runs under it".to_string();
        }
        let mut text = String::new();
        for pid in pids {
            for (what, cmd) in [("its memory over time (mem timeline)", r#"{"cmd":"mem timeline"}"#), ("where its memory is (memory)", r#"{"cmd":"memory"}"#)] {
                let got = (self.ask)(&format!("{node}:{pid}"), "cmd", cmd).map(|lines| lines.join("\n")).unwrap_or_else(|e| format!("(it did not come: {e})"));
                text.push_str(&format!("== Relax app {pid} on {node}: {what}, when it {why}\n{got}\n"));
            }
        }
        let path = self.home.join("lease-logs").join(format!("{id}.memory.log"));
        match std::fs::create_dir_all(path.parent().unwrap()).and_then(|_| std::fs::write(&path, text)) {
            Ok(()) => format!("its Relax apps' memory over time and where it is, recorded while it lives: {}", path.display()),
            Err(e) => format!("its memory was not recorded: {e}"),
        }
    }

    /// A stalled JIT's every thread's stack, once per lease and JIT, in the lease's kept log
    /// (`devhub job result <id>`), where its last lines go at its end: the capture's report stays
    /// on its box and only its newest 40 do, and a CI lease hung for 43 min kept only its test
    /// output (L487376, 11-06). Its note for the stall's line: where they are, or why not.
    fn keep_stacks(&self, id: &str, node: &str, pid: u64, why: &str, capture: &str) -> String {
        let head = format!("== Relax app {pid} on {node}: every thread's stack");
        // (an older hub's log heads them "JIT")
        let old = format!("== JIT {pid} on {node}: every thread's stack");
        if std::fs::read_to_string(self.lease_log(id)).is_ok_and(|t| t.contains(&head) || t.contains(&old)) {
            return String::new();
        }
        let ask = |cmd: &str| (self.ask)(&format!("{node}:{pid}"), "cmd", cmd);
        let stacks = ask(r#"{"cmd":"stacks","thread":"all","depth":"48"}"#);
        let mut text = format!("{head} when it stalled ({why}); its capture {node}:{capture}\n");
        match stacks {
            Ok(lines) if lines.iter().any(|l| crate::cli::unknown_thread_command("stacks", l)) => {
                let view = (self.ask)(node, "procview", &format!("procview {pid}"));
                let lines = crate::cli::native_thread_view(&pid.to_string(), "stacks", view);
                text.push_str(&format!("{}\n", lines.join("\n")));
            }
            Ok(lines) => {
                text.push_str(&format!("{}\n", lines.join("\n")));
                for (what, cmd) in [("where it waits (why-hung)", r#"{"cmd":"why-hung"}"#), ("its threads", r#"{"cmd":"threads"}"#), ("its tier log (why-tier stuck)", r#"{"cmd":"why-tier stuck","n":"20"}"#)] {
                    let got = ask(cmd).map(|lines| lines.join("\n")).unwrap_or_else(|e| format!("(it did not come: {e})"));
                    text.push_str(&format!("== Relax app {pid} on {node}: {what}\n{got}\n"));
                }
            }
            Err(e) => text.push_str(&format!("(its stacks did not come: {e})\n")),
        }
        match self.keep_log(id, &text) {
            Ok(_) => format!("; every thread's stack: devhub job result {id}"),
            Err(e) => format!("; its stacks are not kept: {e}"),
        }
    }

    /// The lease's kept log: its stalls' stacks, and its last lines when it ends abnormally.
    fn lease_log(&self, id: &str) -> PathBuf {
        self.home.join("lease-logs").join(format!("{id}.log"))
    }

    /// What a lease's tests kept (`MAKEPAD_TEST_ARTIFACTS`: its own folder in its target, a failed
    /// test's grabs), copied into `lease-logs/<id>.artifacts` before its end removes them on its
    /// box, with a line in its kept log that says where (`devhub job result <id>`; a job's result
    /// names the folder). Nodes hold no state: kept on the box, 700 folders of ended leases
    /// (1.2 GB) stood in one box's target (11-26). A lease that kept nothing costs one listing;
    /// a box that does not answer keeps its copy until that lease's end there takes it.
    fn keep_artifacts(&self, id: &str, node: &str, lane: &str) {
        let dst = artifacts_dir(&self.home, id);
        let rel = format!("target/makepad_test/{id}");
        match super::client::fetch_from(&|service, line| (self.ask)(node, service, line), node, lane, id, &rel, &dst, true) {
            Ok(files) if files.is_empty() => {}
            Ok(files) => {
                let mb = files.iter().map(|(_, n)| n).sum::<u64>() as f64 / 1048576.0;
                let line = format!("== its test artifacts from {node}: {} ({mb:.1} MB) in {}\n", plural(files.len(), "file", "files"), dst.display());
                if let Err(e) = self.keep_log(id, &line) { self.event(Sev::Warn, format!("{id}: {}: {e}", line.trim_end())); }
            }
            // (one with no folder to list kept none: a hub before the folder, or a lease set up elsewhere)
            Err(_) if !dst.exists() => {}
            Err(e) => self.event(Sev::Warn, format!("{id}: its test artifacts came back cut ({e}): what came is in {}", dst.display())),
        }
    }

    fn keep_dir(&self, id: &str, node: &str, lane: &str, dst: &Path) -> Result<(String, usize), String> {
        let result = match super::client::kept_into_checkout(dst, Path::new("/"), lane) {
            Some(why) => Err(format!("--keep: {why}")),
            None => super::client::fetch_keep_from(&|service, line| (self.ask)(node, service, line), node, lane, id, dst),
        };
        match result {
            Ok(files) => {
                let count = files.len();
                let line = super::client::keep_said(id, dst, &Ok(files));
                if count != 0 { self.event(Sev::Info, line.clone()); }
                Ok((line, count))
            }
            Err(e) => {
                let gone_on_retry = e.contains("no live lease") && self.ends_later.lock().unwrap().iter().any(|d| d.id == id);
                if !gone_on_retry {
                    let partial = if dst.exists() { "; previously copied files remain there" } else { "" };
                    self.event(Sev::Warn, format!("{id}: $DEVHUB_KEEP copy from {node} to {}: {e}{partial}", dst.display()));
                }
                Err(e)
            }
        }
    }

    /// Adds `text` to the lease's kept log, after what it holds.
    fn keep_log(&self, id: &str, text: &str) -> std::io::Result<PathBuf> {
        self.keep_bytes(id, text.as_bytes())
    }

    fn keep_bytes(&self, id: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
        use std::io::Write;
        let path = self.lease_log(id);
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::OpenOptions::new().create(true).append(true).open(&path)?.write_all(bytes)?;
        Ok(path)
    }

    /// The lease's failed runs (`lease-failed`), each whole in its kept log (`devhub job result
    /// <id>`), read from its box in the hub's log chunks (`lease-log`) before the lease's end
    /// takes them. Its release answer had only a failed run's last 64 KB: a 26-min makepad-fab run
    /// kept a tail with its start cut that named none of its failing targets, and its lane ran it
    /// again to find them (L1473985, 11-20). False: none kept (none failed, or a hub from before
    /// `lease-failed`, whose release answer's tail is kept as before).
    fn keep_failed_runs(&self, id: &str, node: &str) -> bool {
        let Ok(v) = self.ask1(node, "lease-failed", &format!("lease-failed {id}")) else { return false };
        let runs = v.get("runs").and_then(|r| r.as_arr()).map(|a| a.to_vec()).unwrap_or_default();
        let mut kept = false;
        for run in &runs {
            let num = |k: &str| run.get(k).and_then(super::num).unwrap_or(0.0) as i64;
            let n = num("n");
            if let Err(e) = self.keep_log(id, &format!("== run {n} on {node}: its whole output ({} bytes, exit {})\n", num("bytes"), num("exit"))) {
                self.event(Sev::Warn, format!("{id}: its failed run {n}'s output is not kept: {e}"));
                return kept;
            }
            let mut off = 0u64;
            loop {
                let chunk = self.ask1(node, "lease-log", &format!("lease-log {id} {n} {off}"))
                    .and_then(|v| Ok((b64_decode(v.get("data").and_then(|d| d.as_str()).unwrap_or("")).ok_or("bad data")?, v.get("off").and_then(super::num).map(|o| o as u64))));
                let (data, next) = match chunk {
                    Ok(c) => c,
                    Err(e) => {
                        // said where it stopped: a cut log is never read as a whole one
                        let _ = self.keep_log(id, &format!("\n== run {n}'s output stops here, at byte {off}: {e}\n"));
                        break;
                    }
                };
                if data.is_empty() { break; }
                if let Err(e) = self.keep_bytes(id, &data) {
                    self.event(Sev::Warn, format!("{id}: its failed run {n}'s output is cut at byte {off}: {e}"));
                    return kept;
                }
                off = next.unwrap_or(off + data.len() as u64);
            }
            let _ = self.keep_log(id, "\n");
            kept = true;
        }
        kept
    }

    /// A caller or relevant ship finished at `at`, even if another operation is still running.
    pub fn live_use(&self, id: &str, at: u64) {
        self.sched.lock().unwrap().live_use(id, at);
    }

    /// A live session's call ended and none runs: its box is charged its resident share
    /// ([`Sched::live_room`]); the freed cores go to what waits.
    pub fn live_idle(self: &Arc<Self>, id: &str) {
        let mut s = self.sched.lock().unwrap();
        s.live_called.insert(id.to_string());
        s.live_charge_returned(id);
        if s.live_idle.insert(id.to_string()) {
            drop(s);
            self.weigh_live(id);
            self.pump();
        }
    }

    /// A live session's call starts: its full charge again, if its box has room (`Err`: why
    /// not). An interactive call whose full charge does not fit starts at once with the cores
    /// free there, charged those, and runs slower beside the work ([`Sched::live_room`]); a
    /// background one waits. A call that waits keeps its room on its box from every other ask
    /// until it runs or [`Self::live_unwait`].
    pub fn live_admit(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let mut s = self.sched.lock().unwrap();
        if !s.live_idle.contains(id) {
            return Ok(());
        }
        if let Err(why) = s.live_room(id) {
            s.live_waiting.insert(id.to_string());
            return Err(why);
        }
        let short = s.call_start_cores(id);
        if let Some((free, _, _)) = short {
            s.live_call_charged(id, free);
        }
        s.live_idle.remove(id);
        s.live_waiting.remove(id);
        s.live_call_began(id, self.now());
        // (the work past its grant beside the call is held to it now, not at the next tick)
        let held = s.sync_grant_caps();
        let past = s.past_budget_said(id);
        let past = match short {
            Some((free, full, in_use)) => {
                let node = s.get(id).and_then(|l| l.node.clone()).unwrap_or_default();
                format!(" at once with the {free:.0} cores free on {node} of its {full:.0} ({in_use:.0} in use beside it): slower beside that work, not waiting for it{past}")
            }
            None => past,
        };
        drop(s);
        if !past.is_empty() { self.event(Sev::Info, format!("{id}: its call runs{past}")); }
        self.weigh_live(id);
        self.act(held);
        Ok(())
    }

    /// A live session's box weighs its runs as interactive work while a call or its verdict
    /// runs, as background work between calls, or at the idle CPU class for a test session
    /// (`lease-weight <id> call|idle|rest`, [`super::Priority::cpu_weight`]). An older node that
    /// refuses `rest` gets `idle` once instead.
    /// Off the caller's thread, in the session's turn, each send says the session's state as it
    /// is then: the last one says the newest.
    fn weigh_live(self: &Arc<Self>, id: &str) {
        let turn = self.weighing.lock().unwrap().entry(id.to_string()).or_default().clone();
        let id = id.to_string();
        self.spawn(move |m| {
            let _turn = turn.lock().unwrap();
            let now = {
                let s = m.sched.lock().unwrap();
                s.get(&id).filter(|l| l.state == State::Granted).and_then(|l| l.node.clone().map(|node| (node, s.live_idle.contains(&id), s.rests(l), s.call_confined(l))))
            };
            let Some((node, idle, rest, cores)) = now else {
                m.weighing.lock().unwrap().remove(&id);
                return;
            };
            // (a call that started short of its charge runs on its cores, [`Sched::call_confined`])
            let call = cores.map_or("call".to_string(), |c| format!("call {c}"));
            let answer = m.ask1(&node, "lease-weight", &format!("lease-weight {id} {}", if rest { "rest" } else if idle { "idle" } else { &call }));
            let answer = match answer {
                Err(e) if rest && e.contains("call|idle") => m.ask1(&node, "lease-weight", &format!("lease-weight {id} idle")),
                answer => answer,
            };
            match answer {
                Ok(v) => if let Some(call) = v.get("call") { m.ledger_call(&id, &node, call); },
                Err(e) => m.event(Sev::Info, format!("{id}: its box did not take its weight: {e}")),
            }
        });
    }

    /// Its box holds a lease past its grant to it, or lets it go, as the scheduler holds it now
    /// ([`Sched::sync_grant_caps`]): `lease-weight <id> grant [<cores>]`, in the lease's turn as
    /// [`Self::weigh_live`] is, so the last word sent is the newest. A box that did not take it
    /// is asked again at the next tick while the hold is still wanted.
    fn hold_grant(self: &Arc<Self>, id: &str, node: &str) {
        let turn = self.weighing.lock().unwrap().entry(id.to_string()).or_default().clone();
        let (id, node) = (id.to_string(), node.to_string());
        self.spawn(move |m| {
            let _turn = turn.lock().unwrap();
            let cores = {
                let s = m.sched.lock().unwrap();
                if !s.get(&id).is_some_and(|l| l.state == State::Granted) {
                    m.weighing.lock().unwrap().remove(&id);
                    return;
                }
                s.grant_held_cores(&id)
            };
            let word = cores.map_or("grant".to_string(), |c| format!("grant {c}"));
            if let Err(e) = m.ask1(&node, "lease-weight", &format!("lease-weight {id} {word}")) {
                // (asked again at the next tick: a hold while still wanted, a let-go while not)
                let mut s = m.sched.lock().unwrap();
                if cores.is_some() { s.clear_grant_held(&id); } else { s.restore_grant_held(&id); }
                drop(s);
                m.save_live();
                m.event(Sev::Info, format!("{id} on {node}: its box did not take `{word}`: {e}"));
            }
        });
    }

    /// A live call stopped waiting for room without running (its session parked or ended, its
    /// client went): its box lets other asks into that room again.
    pub fn live_unwait(self: &Arc<Self>, id: &str) {
        if self.sched.lock().unwrap().live_waiting.remove(id) {
            self.pump();
        }
    }

    /// A live job's lease ends: by its session's own release or end, or once a parked one copied
    /// its last answer (a release by its id refuses an active session's lease). Teardown runs off
    /// the caller's thread. Whether it was still open.
    /// A test session released while its call runs past its class's measure first keeps what its
    /// processes and JITs do in its kept log ([`Self::capture_on`]: its last lines, every thread's
    /// stack, where it waits, its threads and tier log; `devhub job result <id>`), off the
    /// caller's thread, then ends: a release was the end of a hang's only evidence (W15726, 11-21:
    /// its log ended at "running 1 test", no stacks, the process gone).
    #[cfg(feature = "checkout")]
    pub fn release_live(self: &Arc<Self>, id: &str) -> bool {
        let over = self.sched.lock().unwrap().live_call_over(id, self.now());
        let Some((node, why)) = over else { return self.release_now(id) };
        let id = id.to_string();
        self.spawn(move |m| {
            if !m.capture_on(&id, &node, &why).2 { m.release_now(&id); }
        });
        true
    }

    #[cfg(feature = "checkout")]
    fn release_now(self: &Arc<Self>, id: &str) -> bool {
        let ended = self.sched.lock().unwrap().release(id, "released", self.now());
        if ended {
            self.save_live();
            self.pump();
        }
        ended
    }

    /// `lease-start` on the node (after making its revisions present there).
    fn grant(self: &Arc<Self>, id: &str, node: &str) {
        // The lease may have ended or moved before this worker starts.
        let Some(l) = self.sched.lock().unwrap().get(id)
            .filter(|l| l.state == State::Starting && l.node.as_deref() == Some(node)).cloned() else { return };
        let t0 = std::time::Instant::now();
        let mut ship = 0u64;
        let mut copied = None;
        // A lost lease-start reply can mean the node already started it. Every retry on this
        // placement sends the same quota, including a full launch with none.
        let launch = std::cell::OnceCell::new();
        // its `--jit` there first when the box lacks it; a failure at the box it comes from
        // (Some(that box)) is no failure of this one
        let set_up = |ship: &mut u64, copied: &mut Option<JitCopy>| -> Result<String, (Option<String>, String)> {
            // (a retry finds it there: the copy before it stays the one said)
            if let Some(c) = self.copy_jit(&l, node).map_err(|(at, e)| ((at != node).then_some(at), e))? { *copied = Some(c); }
            self.start_on(&l, node, ship, &launch).map_err(|e| (None, e))
        };
        // a hub restarting for its update is back in seconds (it built its new self first): the
        // lease waits it out on its box instead of going elsewhere or failing
        let mut r = set_up(&mut ship, &mut copied);
        // (inline: tests, whose node calls answer at once)
        let grace = if self.inline { Duration::ZERO } else { START_GRACE };
        while r.as_ref().is_err_and(|(from, e)| from.is_none() && (unreachable(e) || e.contains("restarting: "))) && t0.elapsed() < grace {
            std::thread::sleep(Duration::from_secs(2));
            if self.sched.lock().unwrap().get(id).is_none_or(|x| x.node.as_deref() != Some(node) || x.state != State::Starting) {
                break;
            }
            r = set_up(&mut ship, &mut copied);
        }
        let setup = t0.elapsed().as_millis() as u64;
        let now = self.now();
        self.sched.lock().unwrap().phase(id, "sync", l.granted_ms.unwrap_or(now.saturating_sub(setup)), now);
        let r = match r {
            // the box its JIT was to come from went (down until its hub reports in), or evicted it
            // (a new look there): placed again
            Err((Some(from), e)) => {
                self.sched.lock().unwrap().tree_busy(id, &format!("its Relax copy from {from} failed ({e})"));
                if unreachable(&e) { self.sched.lock().unwrap().set_down(&from); } else { self.refresh_node(&from); }
                self.save_live();
                self.pump();
                return;
            }
            r => r.map_err(|(_, e)| e),
        };
        if let Some(c) = &copied { self.ledger_jit_copy(node, c); }
        match r {
            Ok(answer) => {
                let mut s = self.sched.lock().unwrap();
                if !s.started(id, &answer) {
                    drop(s);
                    // (it would hold the box's tree against every lease after it)
                    if let Err(e) = self.ask1(node, "lease-end", &format!("lease-end {id} released")) {
                        self.event(Sev::Warn, format!("{} ended while it started on {node}, and its end there failed: {e}", l.tag()));
                    }
                    self.pump();
                    return;
                }
                s.set_up(id, setup, ship);
                let wait = s.get(id).and_then(|l| l.wait_ms);
                drop(s);
                if let Some((free, full, in_use)) = launch.get().copied().flatten() {
                    self.event(Sev::Info, format!("{id}: its launch runs at once with the {free:.0} cores free on {node} of its {full:.0} ({in_use:.0} in use beside it, floors of the background tests there included)"));
                }
                let secs = |ms: u64| format!("{:.1} s", ms as f64 / 1000.0);
                let copy = copied.as_ref().map_or(String::new(), |c| format!(", Relax build {} copied from {} ({:.1} MB in {})", c.id, c.from, c.bytes as f64 / 1e6, secs(c.ms)));
                self.event(Sev::Info, format!("lease_latency: {} of {} on {node}: {}setup {} (ship {}{copy})", l.tag(), l.req.lane, wait.map_or(String::new(), |w| format!("release->grant {}, ", secs(w))), secs(setup), secs(ship)));
            }
            // the box's hub is not there (restarting for its update): placed again, not failed
            Err(e) if unreachable(&e) => self.sched.lock().unwrap().unreachable(id, &e),
            // the box's hub is between its runs, restarting for its self-update: placed again (the
            // lease queues, never fails for a roll)
            Err(e) if e.contains("restarting: ") => self.sched.lock().unwrap().tree_busy(id, &e),
            // the box's previous lease is still leaving its tree: placed again, not failed
            Err(e) if e.contains("the tree is at ") || e.contains("overlay lane ") || e.contains("native trees busy:") => self.sched.lock().unwrap().tree_busy(id, &e),
            // something builds on the box that the last look there did not see: placed again on a
            // new look, which holds timed work back until it is over
            // its display went since the last look: placed again, elsewhere if it can (a hot
            // bucket read this box's refusal as "no verdict" and named a landing for it, 11-04)
            // (and a screen lease's, its WM down or restarting: [`super::exec::NO_LIVE_WM`])
            Err(e) if e.contains(" refused: lease-start ") && (e.contains(": gui=1: ") || e.contains(super::exec::NO_LIVE_WM)) => {
                let mut s = self.sched.lock().unwrap();
                s.no_display(node);
                s.tree_busy(id, &e);
            }
            Err(e) if e.contains(super::TIMED_AFTER) => {
                self.sched.lock().unwrap().tree_busy(id, &e);
                self.refresh_node(node);
            }
            // no room there this moment (its free RAM, its VM pool)
            Err(e) if e.contains(&format!("lease-start {id}: {}", super::runner::BUSY)) => self.sched.lock().unwrap().start_busy(id, &e),
            // any other refusal: the lease never ran there, so it is placed again on another box
            // and ends denied naming the refusals once none is left; ended `failed`, a lock a
            // killed hub left in one box's tree read as a red check of the crates (11-13)
            Err(e) => self.sched.lock().unwrap().refused_start(id, &e),
        }
        self.save_live();
        self.pump();
    }

    /// The lease's `--jit` copied to `node` when that box lacks it, from a box of its platform that
    /// holds it ([`super::sched::Sched::jit_source`]), a chunk at a time through this master: a
    /// lane's JIT ran only on the box that built it and drove the lane's tests onto a bench box
    /// (11-07). One copy of an id to a box at a time; at its first chunk a box that holds it by
    /// then takes nothing (the key names the same binary). Err: the box it failed at, and why.
    fn copy_jit(&self, l: &Lease, node: &str) -> Result<Option<JitCopy>, (String, String)> {
        let Some(from) = self.sched.lock().unwrap().jit_source(node, l).cloned() else { return Ok(None) };
        let id = l.req.loader.clone().unwrap_or_default();
        let turn = self.copying.lock().unwrap().entry((node.to_string(), id.to_string())).or_default().clone();
        let _turn = turn.lock().unwrap();
        let t = std::time::Instant::now();
        let mut off = 0u64;
        loop {
            let chunk = self.ask1(&from, "jit-read", &format!("jit-read {id} {off}")).map_err(|e| (from.clone(), e))?;
            let n = |k: &str| chunk.get(k).and_then(super::num).map_or(0, |n| n as u64);
            let (end, size) = (n("off"), n("size"));
            if end <= off { return Err((from.clone(), format!("{from} jit-read: Relax build {id} ends at {off} of its {size} bytes"))); }
            let data = chunk.get("data").and_then(|d| d.as_str()).unwrap_or("");
            let put = self.ask1(node, "jit-put", &format!("jit-put {id} {off} {size} {data}")).map_err(|e| (node.to_string(), e))?;
            if put.get("held").is_some() { return Ok(None); }
            if put.get("kept").is_some() { return Ok(Some(JitCopy { id: id.into(), from, bytes: size, ms: t.elapsed().as_millis() as u64 })); }
            off = end;
        }
    }

    /// A copy's wall to its box goes to the master's ledger: the placement's measure of the next
    /// one there ([`super::sched::JIT_COPY`]).
    fn ledger_jit_copy(&self, node: &str, c: &JitCopy) {
        let line = format!("{{\"class\":\"{}\",\"kind\":\"\",\"node\":{},\"from\":{},\"jit\":{},\"bytes\":{},\"wall_ms\":{},\"ended_ms\":{}}}\n", super::sched::JIT_COPY, json_str(node), json_str(&c.from), json_str(&c.id), c.bytes, c.ms.max(1), self.now());
        let cursor = self.costs.lock().unwrap();
        let written = std::fs::OpenOptions::new().create(true).append(true).open(self.home.join("costs.jsonl")).and_then(|mut f| f.write_all(line.as_bytes()));
        drop(cursor);
        if let Err(e) = written { self.event(Sev::Warn, format!("costs.jsonl: {e}")); }
    }

    /// Starts the lease on `node`. A node whose store lacks a pinned commit the master counted
    /// as sent (`NO_COMMIT`) gets it pushed once more, asked afresh, and the lease starts again;
    /// one that lacks objects of the commit's tree (`NO_OBJECTS`) is sent them, and starts again.
    fn start_on(&self, l: &Lease, node: &str, ship_ms: &mut u64, launch: &std::cell::OnceCell<Option<(f64, f64, f64)>>) -> Result<String, String> {
        match self.start_once(l, node, ship_ms, false, launch) {
            Err(e) if l.req.rev.is_some() && e.contains(super::NO_COMMIT) => {
                self.event(Sev::Warn, format!("{} {node}: {e}; pushing the pin once more", l.id));
                self.start_once(l, node, ship_ms, true, launch).map_err(|again| format!("{again} (after pushing the pin once more)"))
            }
            Err(e) if l.req.rev.is_some() && super::lacking_objects(&e).is_some() => {
                let (repo, ids) = super::lacking_objects(&e).unwrap();
                self.event(Sev::Warn, format!("{} {node}: its store lacks {} object(s) of {repo}'s pin: sending them", l.id, ids.len()));
                let f = self.fill_objects.as_ref().ok_or("this master cannot send objects (built without checkout)")?;
                let base = PathBuf::from(l.req.repo_dir.clone().unwrap_or_else(|| ".".into()));
                let dir = if repo == "makepad" { base } else { nested_source(&base, &repo) };
                f(node, &repo, &dir, &ids).map_err(|why| format!("{e} (sending its {} object(s): {why})", ids.len()))?;
                self.start_once(l, node, ship_ms, false, launch).map_err(|again| format!("{again} (after sending the {} object(s) its store lacked)", ids.len()))
            }
            r => r,
        }
    }

    fn start_once(&self, l: &Lease, node: &str, ship_ms: &mut u64, fresh: bool, launch: &std::cell::OnceCell<Option<(f64, f64, f64)>>) -> Result<String, String> {
        let rev = match &l.req.rev {
            None => "null".to_string(),
            Some(spec) => {
                // the commits the CLI pinned at order time, never what the branches name now
                let (mk, nested) = super::parse_pinned(spec)?;
                let dir = PathBuf::from(l.req.repo_dir.clone().unwrap_or_else(|| ".".into()));
                let f = self.ensure_rev.as_ref().ok_or("this master cannot ship revisions (built without checkout)")?;
                let t = std::time::Instant::now();
                let error = |repo: &str, sha: &str, e: String| if l.req.src == super::Src::Overlay { format!("overlay: {repo} {sha} bare transfer layer: {}", e.replace(['\n', '\r'], " | ")) } else { e };
                // each repository's commit by name: makepad's, then each nested one's
                let mut sides = vec![format!("\"makepad\":{}", json_str(&f(node, "makepad", &dir, &mk, fresh).map_err(|e| error("makepad", &mk.sha, e))?))];
                for (name, side) in &nested {
                    let sha = f(node, name, &nested_source(&dir, name), side, fresh).map_err(|e| error(name, &side.sha, e))?;
                    sides.push(format!("{}:{}", json_str(name), json_str(&sha)));
                }
                *ship_ms = t.elapsed().as_millis() as u64;
                format!("{{{}}}", sides.join(","))
            }
        };
        let ((weighed, peak), threads, pool, cores, kept, short) = {
            let mut s = self.sched.lock().unwrap();
            let short = *launch.get_or_init(|| {
                if !s.is_live_job(l) || s.os_of(node) != Some("linux") || !s.reports(node, "launch-cores") { return None; }
                let short = s.launch_quota(&l.id)?;
                s.live_call_charged(&l.id, short.0);
                Some(short)
            });
            (s.ram_weighed(l), s.live_threads(l), s.pool_cores(l), s.start_cores(l), s.reports(node, "kept-native"), short)
        };
        let kept = kept.then(kept_lanes);
        let line = lease_start_line(l, &rev, cores, weighed, peak, threads, pool, kept.as_deref(), short.map(|(cores, ..)| cores));
        let lines = (self.ask)(node, "lease-start", &line)?;
        let first = lines.into_iter().next().ok_or("lease-start: no answer")?;
        let v = makepad_strict_json::parse(first.as_bytes()).map_err(|_| "lease-start: bad answer".to_string())?;
        if let Some(e) = v.get("err").and_then(|e| e.as_str()) {
            return Err(format!("{node} refused: {e}"));
        }
        Ok(first)
    }

    /// A ledger record's `os`: its box's OS family, which weighs that family's next asks
    /// ([`super::sched::Sched::record_family_peak`]); null for a box not heard.
    fn os_field(&self, node: &str) -> String {
        self.sched.lock().unwrap().os_of(node).map_or("null".to_string(), json_str)
    }

    /// Record costs before freeing the node, so its next placement sees this wall. Written, the
    /// live set keeps the line its end left no more ([`super::sched::Sched::costed`]).
    fn ended_cost(&self, l: &Lease, how: &str, run_class: &str, usage: Option<&makepad_strict_json::Value>) {
        let (os, told) = { let s = self.sched.lock().unwrap(); (l.node.as_deref().and_then(|n| s.os_of(n)).map(str::to_string), (!l.req.live).then(|| s.start_cores(l))) };
        let line = format!("{}\n", l.cost_line(how, run_class, usage, os.as_deref(), told, self.now()));
        let _ = std::fs::create_dir_all(&self.home);
        // File appends and the rolling window have the same order, including concurrent ends.
        let cursor = self.costs.lock().unwrap();
        let written = std::fs::OpenOptions::new().create(true).append(true).open(self.home.join("costs.jsonl")).and_then(|mut f| f.write_all(line.as_bytes()));
        drop(cursor);
        if written.is_ok() { self.sched.lock().unwrap().costed(&l.id); }
        self.refresh_costs();
        if let Err(e) = written { self.event(Sev::Warn, format!("costs.jsonl: {e}")); }
    }

    /// `lease-end` on the node, the inspect marks undone, recovered work fetched, the ledger line.
    fn end(self: &Arc<Self>, id: &str, node: Option<&str>, how: &str) {
        let mut cleanup_guard = CleanupGuard { master: self, id, done: false };
        let mut keep_guard = KeepGuard { master: self, id, outcome: None };
        let fetch_keep = self.sched.lock().unwrap().keep_pending.get(id).cloned();
        let mut deferred = None;
        // (its box's weight and grant words end with it, [`Self::weigh_live`], [`Self::hold_grant`])
        self.weighing.lock().unwrap().remove(id);
        let l = self.sched.lock().unwrap().get(id).cloned();
        let report_start = l.as_ref().and_then(|l| l.ended_ms).unwrap_or_else(|| self.now());
        let mut node_phases = l.as_ref().map(|l| l.node_phases.clone()).unwrap_or_default();
        for phase in ["sync", "jit", "run"] { node_phases.close(phase, report_start); }
        let mut run_class = String::new();
        let mut cost_recorded = false;
        let marks = self.marks.lock().unwrap().get(id).cloned();
        // Wait for the accepted command and its marks before sending cleanup.
        let marks = marks.as_ref().map(|m| m.lock().unwrap());
        let mut summary = "{\"cleanup\":\"nothing to clean\"}".to_string();
        // what shared a timed run's box, as its node measured it: its ledger row keeps it
        let mut noise_box: Option<String> = None;
        let (mut teardown, mut cleanup_ok, mut freed_early) = (0u64, true, false);
        if let (Some(node), Some(l)) = (node, l.as_ref()) {
            // an inspect lease that changed nothing has nothing to undo
            if l.req.set_up_on_node() || marks.as_ref().is_some_and(|m| m.paused || !m.breaks.is_empty() || !m.probes.is_empty()) {
                let wire_how = match how {
                    "released" | "expired" | "holder-dead" | "denied" => how,
                    "lost" => "expired",
                    _ => "released",
                };
                let mut parts = Vec::new();
                // pid 0: a refused inspect call made this mark and changed nothing in any app
                if let Some(m) = marks.as_ref().filter(|m| m.pid != 0) {
                    let list = |v: &[String]| v.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(",");
                    parts.push(format!("\"inspect\":{{\"pid\":{},\"breaks\":[{}],\"probes\":[{}],\"paused\":{}}}", m.pid, list(&m.breaks), list(&m.probes), m.paused));
                }
                // a lease something else ended (a cancel, the hung check, the disk guard; `released`
                // on the wire): its node gives how far its last run got
                if how != "released" { parts.push("\"tail\":true".to_string()); }
                let payload = if parts.is_empty() { String::new() } else { format!(" {{{}}}", parts.join(",")) };
                let t0 = std::time::Instant::now();
                // a client's failed runs, each whole, before the end takes their logs (a job's are
                // whole in its own log)
                let whole = !l.req.master && self.keep_failed_runs(id, node);
                // and what its tests kept, a job's too (a land queue's gate keeps its units' in its
                // own keep), before the end removes it on its box
                if !super::sched::land_queue_lane(&l.req.lane) { self.keep_artifacts(id, node, &l.req.lane); }
                let end_line = format!("lease-end {id} {wire_how}{payload}");
                keep_guard.outcome = fetch_keep.map(|dst| match self.keep_dir(id, node, &l.req.lane, Path::new(&dst)) {
                    Ok((line, _)) => KeepOutcome::Done(line),
                    Err(why) if unreachable(&why) || why.contains("restarting: ") => KeepOutcome::Deferred { dst, why },
                    Err(why) => KeepOutcome::Failed { dst, why },
                });
                // A reconnect between a failed copy and lease-end must not delete the only copy.
                let answer = match &keep_guard.outcome {
                    Some(KeepOutcome::Deferred { why, .. }) => Err(why.clone()),
                    _ => self.ask1(node, "lease-end", &end_line),
                };
                teardown = t0.elapsed().as_millis() as u64;
                // the node's memory watch ended its run: a memory end, also when its holder's
                // release came before the node's beat said so (that release measured a cut run)
                let memory = answer.as_ref().ok().and_then(|v| v.get("memory")).and_then(|m| m.as_str()).map(str::to_string);
                if let Some(why) = &memory { self.sched.lock().unwrap().end_for_memory(id, why, self.now()); }
                let how = if memory.is_some() { "memory" } else { how };
                // the box's load after the teardown places what waits there now (its last caps
                // round still counted this lease's work)
                if let Some(load) = answer.as_ref().ok().and_then(|v| v.get("load")) {
                    if let (Some(cpu), Some(avail)) = (load.get("cpu_pct").and_then(super::num), load.get("ram_avail_gb").and_then(super::num)) {
                        self.sched.lock().unwrap().fresh_load(node, cpu, avail);
                    }
                }
                let class = answer.as_ref().ok().and_then(|v| v.get("class")).and_then(|v| v.as_str()).unwrap_or("");
                run_class = class.to_string();
                if let Some(v) = answer.as_ref().ok().filter(|v| v.get("phases").is_some()) {
                    node_phases = super::prof::Phases::parse(v.get("phases"));
                }
                let mut measured = l.clone();
                measured.node_phases = node_phases.clone();
                self.ended_cost(&measured, how, class, answer.as_ref().ok());
                cost_recorded = true;
                cleanup_ok = answer.as_ref().is_ok_and(|v| cleanup_confirmed(v, id));
                if cleanup_ok {
                    self.sched.lock().unwrap().cleaned(node, id, teardown);
                    freed_early = true;
                    self.pump();
                } else {
                    self.sched.lock().unwrap().cleanup_failed(node, id);
                    deferred = Some(DeferredEnd {
                        node: node.into(), id: id.into(), lane: l.req.lane.to_string(), end_line,
                        keep_dir: match &keep_guard.outcome { Some(KeepOutcome::Deferred { dst, .. }) => Some(dst.into()), _ => None },
                    });
                }
                match answer {
                    Ok(v) => {
                        let leak = strs(v.get("leak"));
                        let killed = strs(v.get("killed"));
                        let freed = v.get("freed_mb").and_then(super::num).unwrap_or(0.0);
                        if !leak.is_empty() {
                            self.event(Sev::Err, format!("lease_leak: {} of {}: {} processes left after cleanup on {node} (pids {})", l.tag(), l.req.lane, leak.len(), leak.join(" ")));
                        }
                        self.event(Sev::Info, format!("{} of {}: cleaned up on {node}: {} stopped, {freed:.0} MB freed{}", l.tag(), l.req.lane, plural(killed.len(), "process", "processes"), if leak.is_empty() { String::new() } else { format!(", {} LEFT", leak.len()) }));
                        // a run that ended without its normal end: how, in the lane's output (the
                        // release answer) and the inbox, and its last lines kept under the lease id
                        let ended = v.get("abnormal").filter(|_| !matches!(how, "cancelled" | "hung" | "disk" | "memory")).and_then(|a| Some((a.get("line")?.as_str()?.to_string(), a.get("serious").and_then(|s| s.as_bool()).unwrap_or(false), a.get("tail").and_then(|t| t.as_str()).unwrap_or("").to_string())));
                        let keep = |text: &str| self.keep_log(id, text);
                        if let Some((line, serious, tail)) = &ended {
                            let at = keep(&format!("{line}\n{tail}\n")).map_or(String::new(), |path| format!("; its last lines: {}", path.display()));
                            (self.publish)(hub_record(&self.machine, "", 0, "lease", if *serious { Sev::Warn } else { Sev::Info }, format!("{line} ({} of {} on {node}{at})", l.tag(), l.req.lane), tail.clone()));
                        }
                        // a failed test run: its output outlives the lease under the lease's id, its
                        // names in the release answer
                        // a lease something else ended: how far its last run got, under the same id
                        let cut = v.get("tail").and_then(|t| t.as_str()).filter(|_| ended.is_none());
                        let kept_tail = cut.is_some_and(|text| match keep(text) {
                            Ok(_) => true,
                            Err(e) => { self.event(Sev::Warn, format!("{} of {}: its last lines are not kept: {e}", l.tag(), l.req.lane)); false }
                        });
                        let failed: Vec<String> = v.get("failed_tests").and_then(|t| t.as_str()).map_or(Vec::new(), |text| {
                            // (its last 64 KB: kept only when its whole run was not)
                            if let Err(e) = if whole { Ok(PathBuf::new()) } else { keep(text) } {
                                self.event(Sev::Warn, format!("{} of {}: its failed tests' output is not kept: {e}", l.tag(), l.req.lane));
                            }
                            failed_names(text)
                        });
                        // a timed run's box: in the release answer, its verdict too, and the inbox when it
                        // was not quiet
                        let noise = v.get("box").filter(|_| l.req.kind == Kind::Timed);
                        noise_box = noise.map(|b| b.to_json());
                        let unquiet = noise.and_then(unquiet);
                        if let (Some(b), Some(why)) = (noise, &unquiet) {
                            self.event(Sev::Warn, format!("{} of {} on {node} was not quiet ({why}): {}", l.tag(), l.req.lane, box_line(b)));
                        }
                        // it wrote under the overlay's virtual root on its box's disk: its work fails, and it is named
                        let wrote_root = v.get("virtual_root").and_then(|w| w.as_str());
                        if let Some(why) = wrote_root {
                            self.event(Sev::Err, format!("{} of {} (agent {}) {why}", l.tag(), l.req.lane, l.req.agent.as_deref().unwrap_or("?")));
                        }
                        // the toolchain changed under it (a rustup update beside it): its run has no
                        // verdict, the holder runs it again ([`super::exec`]'s `toolchain`)
                        let toolchain = v.get("toolchain").and_then(|t| t.as_str());
                        if let Some(t) = toolchain {
                            self.event(Sev::Warn, format!("{} of {} on {node}: the toolchain changed under it ({t}): its run has no verdict", l.tag(), l.req.lane));
                        }
                        summary = format!("{{\"cleanup\":{},\"node\":{},\"stopped\":{},\"freed_mb\":{freed:.0},\"leak\":{},\"ended\":{},\"kept_tail\":{kept_tail},\"box\":{},\"unquiet\":{},\"failed_tests\":[{}],\"virtual_root\":{},\"toolchain\":{}}}", json_str(if cleanup_ok { "ok" } else { "unconfirmed: capacity unknown" }), json_str(node), killed.len(), leak.len(), ended.as_ref().map_or("null".to_string(), |e| json_str(&e.0)), noise.map_or("null".to_string(), |b| b.to_json()), unquiet.as_deref().map_or("null".to_string(), json_str), failed.iter().map(|n| json_str(n)).collect::<Vec<_>>().join(","), wrote_root.map_or("null".to_string(), json_str), toolchain.map_or("null".to_string(), json_str));
                        if let Some(path) = v.get("recovered").and_then(|r| r.as_str()) {
                            self.fetch_recovered(node, path, l);
                        }
                    }
                    // its hub restarts: the new one takes the lease back from its ledger, and
                    // the end goes to it with the node's next beats
                    Err(e) if unreachable(&e) || e.contains("restarting: ") => {
                        self.event(Sev::Info, format!("{} of {}: cleanup on {node} waits for its hub to answer again ({e})", l.tag(), l.req.lane));
                        summary = format!("{{\"cleanup\":{}}}", json_str(&format!("deferred on {node}: its hub restarts")));
                    }
                    Err(e) => {
                        self.event(Sev::Warn, format!("{} of {}: cleanup on {node} failed: {e}", l.tag(), l.req.lane));
                        summary = format!("{{\"cleanup\":{}}}", json_str(&format!("failed on {node}: {e}")));
                    }
                }
            }
        }
        // a lease with nothing to tear down: its node is free now
        if cleanup_ok {
            if let (Some(node), false) = (node, freed_early) { self.sched.lock().unwrap().cleaned(node, id, teardown); }
            self.holders.lock().unwrap().retain(|_, v| v != id);
            self.marks.lock().unwrap().remove(id);
        }
        let reported = self.now();
        self.sched.lock().unwrap().reported(id, node_phases.clone(), reported);
        // the ledger line carries the latencies the scheduler recorded
        let l = self.sched.lock().unwrap().get(id).cloned().or(l);
        let mut written = true;
        if let Some(mut l) = l {
            l.node_phases = node_phases;
            if noise_box.is_some() { l.noise = noise_box; }
            l.phases.push("report", report_start, reported);
            l.reported_ms = Some(reported);
            if l.req.class.is_empty() { l.req.class = run_class.into(); }
            // (a hub build's measure is its hub's, from its restart answer: [`Self::ledger_hub_build`])
            if !cost_recorded && !l.req.hub_build() { self.ended_cost(&l, how, "", None); }
            let path = self.home.join("leases.jsonl");
            let _ = std::fs::create_dir_all(&self.home);
            let line = format!("{}\n", l.ledger_line());
            if let Err(e) = std::fs::OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| f.write_all(line.as_bytes())) { self.event(Sev::Warn, format!("leases.jsonl: {e}")); written = false; }
        }
        // written: the live set keeps its line no more (one not written stays there, and the next
        // master writes it: [`Sched::unledgered`])
        if written { self.sched.lock().unwrap().ledgered(id); }
        if let Some(body) = summary.strip_suffix('}') {
            let kept = keep_guard.outcome.as_ref().map_or("null".into(), |o| json_str(&o.summary_line(id)));
            summary = format!("{body},\"kept\":{kept}}}");
        }
        drop(keep_guard);
        self.save_live();
        self.cleaned_up(id, summary);
        cleanup_guard.done = true;
        // Publish the initial outcome before a retry can replace it.
        if let Some(d) = deferred { self.ends_later.lock().unwrap().push(d); }
        self.pump();
    }

    /// Copies a recovery bundle off the node and fetches it into the lane's repo as
    /// `devhub/recovered/<lane>-<id>`.
    fn fetch_recovered(&self, node: &str, path: &str, l: &Lease) {
        let name = format!("{}-{}", l.req.lane, l.id);
        let dst = self.home.join("recovered").join(format!("{name}.bundle"));
        let r = (|| -> Result<(), String> {
            std::fs::create_dir_all(dst.parent().unwrap()).map_err(|e| e.to_string())?;
            let mut f = std::fs::File::create(&dst).map_err(|e| e.to_string())?;
            let mut off = 0u64;
            loop {
                let v = self.ask1(node, "recover-get", &format!("recover-get {path} {off}"))?;
                let data = b64_decode(v.get("data").and_then(|d| d.as_str()).unwrap_or("")).ok_or("recover-get: bad data")?;
                f.write_all(&data).map_err(|e| e.to_string())?;
                let next = v.get("off").and_then(super::num).map_or(off + data.len() as u64, |n| n as u64);
                if v.get("eof").and_then(|e| e.as_bool()).unwrap_or(true) {
                    return Ok(());
                }
                if next <= off {
                    return Err("recover-get made no progress".into());
                }
                off = next;
            }
        })();
        if let Err(e) = r {
            return self.event(Sev::Err, format!("{} of {}: recovered work stays on {node} ({path}): {e}", l.tag(), l.req.lane));
        }
        let Some(dir) = &l.req.repo_dir else {
            return self.event(Sev::Warn, format!("{} of {}: recovered work saved as {}", l.tag(), l.req.lane, dst.display()));
        };
        let ok = crate::git_exec::command()
            .arg("-C")
            .arg(dir)
            .arg("fetch")
            .arg("--quiet")
            .arg(&dst)
            .arg(format!("HEAD:refs/heads/devhub/recovered/{name}"))
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            if let Err(e) = self.ask1(node, "recover-del", &format!("recover-del {path}")) {
                self.event(Sev::Warn, format!("{} of {}: recovered, but the node copy {path} stays: {e}", l.tag(), l.req.lane));
            }
            self.event(Sev::Warn, format!("{} of {}: unlanded work recovered into branch devhub/recovered/{name} in {dir}", l.tag(), l.req.lane));
        } else {
            self.event(Sev::Err, format!("{} of {}: git fetch of the recovered work failed; bundle kept at {}", l.tag(), l.req.lane, dst.display()));
        }
    }

    /// The hosts into the scheduler (with their nodes.conf switches).
    /// A box unheard since before this master started counts its time down from then (its kept
    /// [`HEARD`] line), not from this master's start: masters restart within minutes of each
    /// landing, and a box down 18 h read "not heard for 3m05s" and never reached the check-in's
    /// list of boxes down over an hour (11-16).
    fn sync_hosts(&self, hosts: &[(String, String)]) {
        let dev = read_dev(&self.home.join("nodes.conf"));
        let kept: HashMap<String, u64> = self.heard.lock().unwrap().iter().filter(|(_, h)| h.2).map(|(name, h)| (name.clone(), h.0)).collect();
        let mut s = self.sched.lock().unwrap();
        for (name, addr) in hosts {
            let ip = addr.rsplit_once(':').map_or(addr.as_str(), |(h, _)| h);
            s.add_node(name, ip, dev.get(name).copied());
            if let Some(since) = kept.get(name) { s.seed_unheard(name, *since); }
        }
    }

    /// `serve = on` in the box's serial.conf, once a run, when its nodes.conf line says
    /// `serial=on` (the user's rule: off by default, on for our boxes). The node writes that one
    /// line; the person's device lines stay as they are.
    fn push_serial(&self, node: &str) {
        if self.serial_on.lock().unwrap().contains(node) || !read_serial(&self.home.join("nodes.conf")).contains(node) {
            return;
        }
        match self.ask1(node, crate::serial::SERVICE, "serve on") {
            Ok(_) => {
                self.serial_on.lock().unwrap().insert(node.to_string());
                self.serial_failed.lock().unwrap().remove(node);
            }
            // asked again at every sync; said once a reason, not at every ask
            Err(e) => {
                if self.serial_failed.lock().unwrap().insert(node.to_string(), e.clone()).as_ref() != Some(&e) {
                    self.event(Sev::Warn, format!("node {node}: serial.conf's serve = on not set: {e}"));
                }
            }
        }
    }

    fn push_policy(&self, node: &str, on: bool) {
        match self.ask1(node, "policy", &format!("policy dev={}", if on { "on" } else { "off" })) {
            Ok(_) => {
                self.pushed.lock().unwrap().insert(node.to_string(), on);
            }
            Err(e) => {
                self.pushed.lock().unwrap().remove(node);
                self.event(Sev::Info, format!("node {node}: policy not pushed: {e}"));
            }
        }
    }

    /// The node's JIT builds since its last report go to the master's ledger (the nodes hold no
    /// ledger of their own): one record per report that saw new builds, with the mean wall per
    /// build, so `jit stats` and the placement medians see them.
    fn ledger_jit_builds(&self, node: &str, caps: &Caps, now: u64) {
        let Some(store) = caps.jit_store.as_ref() else { return };
        let total = (store.per_id.iter().map(|s| s.builds).sum::<u64>(), store.per_id.iter().map(|s| s.build_seconds).sum::<f64>());
        let Some(prev) = self.jit_seen.lock().unwrap().insert(node.to_string(), total) else { return };
        if total.0 <= prev.0 { return; }
        let (n, secs) = (total.0 - prev.0, (total.1 - prev.1).max(0.0));
        let wall = ((secs * 1000.0) / n as f64) as u64;
        let line = format!("{{\"class\":\"jit-build\",\"kind\":\"\",\"node\":{},\"arch\":{},\"builds\":{n},\"wall_ms\":{wall},\"ended_ms\":{now}}}\n", json_str(node), json_str(&caps.arch));
        let cursor = self.costs.lock().unwrap();
        let written = std::fs::OpenOptions::new().create(true).append(true).open(self.home.join("costs.jsonl")).and_then(|mut f| f.write_all(line.as_bytes()));
        drop(cursor);
        if let Err(e) = written { self.event(Sev::Warn, format!("costs.jsonl: {e}")); }
    }

    /// A hub build that finished on `node` (its restart answer said it) goes to the master's
    /// ledger as its class's measure ([`super::sched::HUB_BUILD`]): what its next lease asks.
    pub fn ledger_hub_build(&self, node: &str, b: &super::HubMeasure) {
        // (one build, one record: a restart asked again answers the same build)
        if self.hub_seen.lock().unwrap().insert(node.to_string(), b.end_ms) == Some(b.end_ms) { return; }
        let n = |x: Option<f64>| x.map_or("null".to_string(), |x| format!("{x:.3}"));
        let line = format!("{{\"class\":\"{}\",\"kind\":\"build\",\"node\":{},\"os\":{},\"wall_ms\":{},\"peak_ram_gb\":{},\"cpu_seconds\":{},\"ended_ms\":{},\"how\":\"released\"}}\n", super::sched::HUB_BUILD, json_str(node), self.os_field(node), b.wall_ms, n(b.peak_gb), n(b.cpu_s), b.end_ms);
        let cursor = self.costs.lock().unwrap();
        let written = std::fs::OpenOptions::new().create(true).append(true).open(self.home.join("costs.jsonl")).and_then(|mut f| f.write_all(line.as_bytes()));
        drop(cursor);
        if let Err(e) = written { self.event(Sev::Warn, format!("costs.jsonl: {e}")); }
    }

    /// A live session's call that ended, as its box metered it (`lease-weight <id> idle`'s
    /// `call`): a sample of its class's call charge in the master's ledger (`"how":"call"`),
    /// which `devhub stats calls` and the session's why read, and its class's calls are charged
    /// by (the scheduler's `call_cores`).
    fn ledger_call(&self, id: &str, node: &str, call: &makepad_strict_json::Value) {
        let Some(req) = self.sched.lock().unwrap().get(id).map(|l| l.req.clone()) else { return };
        let n = |k| call.get(k).and_then(super::num).filter(|n| n.is_finite() && *n >= 0.0);
        let (Some(peak), Some(mean), Some(ms)) = (n("peak"), n("mean"), n("ms")) else { return };
        let launch = call.get("launch").and_then(|v| v.as_bool()).unwrap_or(false);
        let line = format!("{{\"class\":{},\"kind\":\"{}\",\"how\":\"call\",\"launch\":{launch},\"call_ms\":{},\"peak_cores\":{peak:.2},\"mean_cores\":{mean:.2},\"node\":{},\"os\":{},\"lane\":{},\"lease\":{},\"ended_ms\":{}}}\n", json_str(req.class()), req.kind.as_str(), ms as u64, json_str(node), self.os_field(node), json_str(&req.lane), json_str(id), self.now());
        let cursor = self.costs.lock().unwrap();
        let written = std::fs::OpenOptions::new().create(true).append(true).open(self.home.join("costs.jsonl")).and_then(|mut f| f.write_all(line.as_bytes()));
        drop(cursor);
        if let Err(e) = written { self.event(Sev::Warn, format!("costs.jsonl: {e}")); }
    }

    /// Asks every node for its caps (a node that answers again gets its policy).
    pub fn refresh(self: &Arc<Self>, hosts: &[(String, String)]) {
        self.sync_hosts(hosts);
        for (name, _) in hosts {
            let node = name.clone();
            self.per_node(name, "caps", move |m| m.refresh_node(&node));
        }
        write_desk_links(&self.home, &self.nodes());
        self.pump();
    }

    #[cfg(all(test, unix, feature = "checkout"))]
    pub(crate) fn refresh_sync(self: &Arc<Self>, hosts: &[(String, String)]) {
        self.sync_hosts(hosts);
        for (name, _) in hosts { self.refresh_node(name); }
        self.pump();
    }

    /// Runs one node's call on its own thread unless the same call to it is still in flight.
    fn per_node(self: &Arc<Self>, node: &str, call: &'static str, f: impl FnOnce(&Arc<Self>) + Send + 'static) {
        let key = (node.to_string(), call);
        if !self.calling.lock().unwrap().insert(key.clone()) { return; }
        let calling = Calling { master: self.clone(), key };
        self.spawn(move |m| {
            let _calling = calling;
            f(m);
        });
    }

    fn refresh_node(self: &Arc<Self>, name: &str) {
        let asked = (self.ask)(name, "caps", "caps");
        let line = asked.as_ref().ok().and_then(|l| l.first()).filter(|l| !l.starts_with("{\"err\":"));
        let caps = line.and_then(|l| Caps::parse(l));
        let now = self.now();
        match caps {
            Some(c) => {
                if let Some(line) = line { self.note_heard(name, now, line); }
                self.ledger_jit_builds(name, &c, now);
                self.say_stalls(name, &c.stalls);
                // the hub's outage its WM recorded (in this one answer): the box was down, and why
                if !c.trouble.is_empty() {
                    self.event(Sev::Warn, c.trouble.clone());
                }
                let asked = c.dev_req;
                let serves = c.has(crate::serial::FEATURE);
                let (up, sample) = {
                    let mut s = self.sched.lock().unwrap();
                    let up = s.set_caps(name, c, now);
                    (up, s.last_sample(name))
                };
                if up {
                    *self.changes.0.lock().unwrap() += 1;
                    self.changes.1.notify_all();
                }
                // into the history, outside the scheduler's lock
                if let Some(say) = sample.and_then(|x| self.history.lock().unwrap().append(name, x.t_ms, &x.vals())) {
                    self.event(Sev::Warn, say);
                }
                // a flip made on the node itself: the master takes it (saved, pushed; the push clears it there)
                if let Some(want) = asked {
                    if self.sched.lock().unwrap().dev(name) != want {
                        let _ = self.set_dev(name, want);
                    } else {
                        self.pushed.lock().unwrap().remove(name);
                    }
                }
                let on = self.sched.lock().unwrap().dev(name);
                if up || self.pushed.lock().unwrap().get(name) != Some(&on) {
                    self.push_policy(name, on);
                }
                if serves {
                    self.push_serial(name);
                }
            }
            None => {
                self.note_unheard(name, now);
                self.say_unheard(name, now, &caps_miss(&asked));
                // a box off the network for a minute: its leases end as lost, their holders ask again
                let lost = {
                    let mut s = self.sched.lock().unwrap();
                    self.note_sleep(&mut s);
                    s.caps_missed(name, &caps_miss(&asked), now)
                };
                if !lost.is_empty() { self.pump(); }
            }
        }
    }

    /// Its caps answered: what it says now is no longer kept on disk.
    fn note_heard(&self, name: &str, now: u64, line: &str) {
        let mut heard = self.heard.lock().unwrap();
        let kept = heard.get(name).is_some_and(|h| h.2);
        heard.insert(name.to_string(), (now, line.to_string(), false));
        drop(heard);
        if kept {
            let _ = std::fs::remove_file(self.home.join(HEARD).join(name));
            let _ = std::fs::remove_file(self.home.join(HEARD).join(format!("{name}{TOLD}")));
            self.unheard_told.lock().unwrap().remove(name);
        }
    }

    /// A box unheard for [`UNHEARD_SAY_MS`] since its last answer is said, once a spell (over
    /// master restarts too: its `<name>.told` beside its [`HEARD`] file): its hub does not answer
    /// while its host does (it does not run, or hangs as it starts), or its host is off the
    /// network. A Mac's hub restarted for its update and hung 28 min in its first exec, under the
    /// OS's check of the new binary, and nothing said so: the roll that waited for it ended with
    /// the master's own restart 2 min later, and the next masters saw a box down (11-26).
    fn say_unheard(&self, name: &str, now: u64, why: &str) {
        let Some(since) = self.heard.lock().unwrap().get(name).map(|h| h.0) else { return };
        if now.saturating_sub(since) < UNHEARD_SAY_MS || !self.unheard_told.lock().unwrap().insert(name.to_string()) { return; }
        let told = self.home.join(HEARD).join(format!("{name}{TOLD}"));
        if told.exists() { return; }
        let what = if host_gone(why) { "its host is off the network".to_string() } else { format!("its host answers and its hub does not: it does not run, or hangs as it starts (its log on {name} says why)") };
        self.event(Sev::Warn, format!("{name} has not answered for {}: {what}; last: {why}", super::sched::dur(now - since)));
        let _ = std::fs::write(&told, "");
    }

    /// Its caps did not answer: its last answer goes to disk, once, for a master that starts
    /// while the box is still away; for a box this master never heard, the time of this first
    /// miss, unless a master before it kept one.
    fn note_unheard(&self, name: &str, now: u64) {
        let mut heard = self.heard.lock().unwrap();
        let (ms, line, kept) = heard.entry(name.to_string()).or_insert_with(|| (now, NEVER_HEARD.to_string(), false));
        if *kept { return; }
        *kept = true;
        let text = format!("{ms}\n{line}\n");
        drop(heard);
        let dir = self.home.join(HEARD);
        if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join(name), text)) {
            self.event(Sev::Warn, format!("{}: {e}", dir.join(name).display()));
        }
    }

    /// When `name`'s caps last answered and what they said, from before this master started too.
    pub fn heard(&self, name: &str) -> Option<(u64, Caps)> {
        let heard = self.heard.lock().unwrap();
        let (ms, line, _) = heard.get(name)?;
        Some((*ms, Caps::parse(line)?))
    }

    /// A wait in a node's hub that two caps answers in a row name is said once, as a warning (a
    /// deadlock as an error): what the box waits on, from its state, while it waits.
    fn say_stalls(&self, name: &str, now: &[String]) {
        let keys: Vec<String> = now.iter().map(|l| crate::held::stall_key(l).to_string()).collect();
        let mut all = self.stalls.lock().unwrap();
        let (before, said) = all.entry(name.to_string()).or_default();
        said.retain(|k| keys.contains(k));
        for (line, key) in now.iter().zip(&keys) {
            if before.contains(key) && !said.contains(key) {
                let sev = if line.contains("a deadlock") { Sev::Err } else { Sev::Warn };
                self.event(sev, format!("{name}'s hub waits: {line}"));
                said.push(key.clone());
            }
        }
        *before = keys;
    }

    /// `lease-beat` to every node up or holding its leases, each on its own thread, naming the
    /// leases it holds there (none: an empty beat); the ones the node does not know are lost.
    pub fn beat_nodes(self: &Arc<Self>) {
        let nodes = self.sched.lock().unwrap().beat_targets();
        for node in nodes {
            let n = node.clone();
            self.per_node(&node, "lease-beat", move |m| m.beat_node(&n));
        }
        let later: std::collections::BTreeSet<String> = self.ends_later.lock().unwrap().iter().map(|d| d.node.clone()).collect();
        for node in later {
            let n = node.clone();
            self.per_node(&node, "lease-end-later", move |m| m.end_later(&n));
        }
        self.pump();
    }

    /// The deferred lease-ends of a node whose hub restarted, once it answers again.
    fn end_later(self: &Arc<Self>, node: &str) {
        let deferred: Vec<_> = self.ends_later.lock().unwrap().iter().filter(|d| d.node == node).cloned().collect();
        for d in deferred {
            let id = d.id.as_str();
            if let Some(dst) = &d.keep_dir {
                let outcome = match self.keep_dir(id, node, &d.lane, dst) {
                    Ok((line, count)) => {
                        if count > 0 {
                            if let Err(e) = self.keep_log(id, &format!("== KEEP-DIR {line} (deferred)\n")) {
                                self.event(Sev::Warn, format!("{id}: recording its deferred keep: {e}"));
                            }
                        }
                        KeepOutcome::Done(line)
                    }
                    Err(why) if unreachable(&why) || why.contains("restarting: ") => {
                        self.finish_keep(id, Some(KeepOutcome::Deferred { dst: dst.display().to_string(), why }));
                        self.sched.lock().unwrap().cleanup_failed(node, id);
                        continue;
                    }
                    Err(why) => KeepOutcome::Failed { dst: dst.display().to_string(), why },
                };
                self.finish_keep(id, Some(outcome));
                if let Some(stored) = self.ends_later.lock().unwrap().iter_mut().find(|e| e.id == id) { stored.keep_dir = None; }
                self.save_live();
            }
            match self.ask1(node, "lease-end", &d.end_line) {
                Ok(v) if cleanup_confirmed(&v, id) => {
                    self.sched.lock().unwrap().cleaned(node, id, 0);
                    self.holders.lock().unwrap().retain(|_, owner| owner != id);
                    self.marks.lock().unwrap().remove(id);
                    let mut receipt = v.to_json();
                    if let Some(outcome) = self.keep_done.0.lock().unwrap().get(id) {
                        if let Some(body) = receipt.strip_suffix('}') {
                            receipt = format!("{body},\"kept\":{}}}", json_str(&outcome.summary_line(id)));
                        }
                    }
                    self.cleaned_up(id, receipt);
                    self.event(Sev::Info, format!("{id}: cleanup confirmed on {node}"));
                    self.ends_later.lock().unwrap().retain(|e| e.id != id);
                    self.pump();
                }
                _ => self.sched.lock().unwrap().cleanup_failed(node, id),
            }
        }
    }

    fn beat_node(self: &Arc<Self>, node: &str) {
        // the beat names every lease the master holds there: one being set up too (a node back
        // from the master's absence ends one its beat does not name); only a granted one the
        // node does not know is lost
        let (ids, starting, copying) = {
            let s = self.sched.lock().unwrap();
            (s.live_on(node), s.starting_on(node), s.keeping_on(node))
        };
        let claim: Vec<&str> = ids.iter().chain(&starting).chain(&copying).map(String::as_str).collect();
        let Ok(v) = self.ask1(node, "lease-beat", &format!("lease-beat {}", claim.join(" "))) else { return };
        let now = self.now();
        if let Some(makepad_strict_json::Value::Obj(info)) = v.get("info") {
            let mut s = self.sched.lock().unwrap();
            for (id, i) in info {
                s.set_info(id, &i.to_json(), now);
            }
        }
        for id in strs(v.get("unknown")) {
            if ids.contains(&id) {
                self.sched.lock().unwrap().release(&id, "lost", now);
            }
        }
        // the node's memory watch ended these leases' runs (only a lease it beat there)
        for e in v.get("memory").and_then(|m| m.as_arr()).unwrap_or(&[]) {
            let id = e.get("id").and_then(|x| x.as_str()).unwrap_or("");
            if ids.iter().chain(&starting).any(|s| s == id) {
                let why = e.get("why").and_then(|x| x.as_str()).unwrap_or("");
                self.sched.lock().unwrap().end_for_memory(id, why, now);
            }
        }
        // the node's look: this lease took its disk
        if let Some(e) = v.get("end") {
            let text = |k: &str| e.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            let id = text("id");
            if ids.contains(&id) {
                self.sched.lock().unwrap().end_for_disk(&id, &text("why"), now);
            }
        }
    }

    /// Defers heartbeat expiry until [`Self::mark_serving`] is called.
    pub fn hold_beat_expiry(&self) {
        self.sched.lock().unwrap().hold_beat_expiry();
    }

    /// Marks the master as serving heartbeats from `self.now()`.
    pub fn mark_serving(&self) {
        let now = self.now();
        self.sched.lock().unwrap().mark_serving(now);
    }

    /// The lease loop: places every second, beats the nodes and asks their caps at `pace`. Each
    /// node's beat and caps call runs on its own thread: a slow, down or silent box (a just-started
    /// master's links coming up, a hub out of memory) must not starve the other boxes' beats, or
    /// the nodes end their leases after 60 s without one (a master restart ended a lease on a pool box,
    /// 2026-10-30; one node's silent hub ended leases fleet-wide on 2026-11-02).
    pub fn start(self: &Arc<Self>, hosts: Hosts, pace: Pace) {
        self.resume_starts();
        self.refresh_costs();
        self.mark_serving();
        *self.awake.lock().unwrap() = Some((std::time::Instant::now(), self.now()));
        // A restarted master heard no one yet: its start counts as each working agent's call, so
        // a silence is judged from it. Its clients call again within a minute (`agent-seen`, a
        // `job wait` asked again); judged from their asks, every agent with work older than
        // [`DETACHED_MS`] was said detached a second after each restart (11-13).
        let (now, agents) = (self.now(), self.view().into_iter().filter_map(|l| l.req.agent).collect::<Vec<_>>());
        let mut seen = self.agents_seen.lock().unwrap();
        for agent in agents { seen.entry(agent.into()).or_insert(now); }
        drop(seen);
        let m = self.clone();
        let _ = std::thread::Builder::new().name("devhub-lease-sched".into()).spawn(move || loop {
            m.pump();
            m.say_detached(m.now());
            std::thread::sleep(Duration::from_secs(1));
        });
        let m = self.clone();
        let _ = std::thread::Builder::new().name("devhub-lease-beat".into()).spawn(move || loop {
            m.beat_nodes();
            std::thread::sleep(pace.beat);
        });
        let m = self.clone();
        let _ = std::thread::Builder::new().name("devhub-lease-nodes".into()).spawn(move || loop {
            let hosts = hosts();
            m.refresh(&hosts);
            m.note_network(crate::trust::network_problem(hosts.iter().filter(|(name, _)| *name != m.machine).map(|(_, addr)| addr.as_str())));
            std::thread::sleep(pace.caps);
        });
    }

    /// What keeps this machine's own network from reaching its hubs ([`crate::trust::network_problem`]):
    /// its boxes would read as down one by one and each for its own reason, when the one thing to
    /// fix is here (an address change stopped every box for 15+ min, 11-09). Said once per change.
    pub fn note_network(&self, problem: Option<String>) {
        self.sched.lock().unwrap().own_network(problem.clone());
        let mut said = self.network.lock().unwrap();
        if *said == problem { return; }
        match &problem {
            Some(p) => self.event(Sev::Warn, p.clone()),
            None => self.event(Sev::Info, "this machine's network reaches its hubs again".to_string()),
        }
        *said = problem;
    }

    /// Informational self-update progress in `nodes`; placement continues unchanged, except
    /// `drain`: an older hub (protocol < 6) with its update ready takes no new lease until it
    /// restarts. Ending the progress ends the drain.
    /// The roll asked `node`'s hub to restart for its update, or that restart is over
    /// ([`super::sched::Sched::hub_restarting`]).
    pub fn hub_restarting(&self, node: &str, on: bool) {
        let now = self.now();
        self.sched.lock().unwrap().hub_restarting(node, on, now);
    }

    pub fn set_updating(self: &Arc<Self>, node: &str, why: Option<&str>, drain: bool) {
        let mut s = self.sched.lock().unwrap();
        match why {
            Some(w) => s.updating.insert(node.to_string(), w.to_string()),
            None => s.updating.remove(node),
        };
        if drain && why.is_some() { s.update_drain.insert(node.to_string()); } else { s.update_drain.remove(node); }
        drop(s);
        if !drain { self.pump(); }
    }

    /// The tips the updates move to (pin keys, [`crate::lease::Pin::key`]) and the recent landings, oldest first
    /// (the deployment each left and when), read by the master's roll: how far behind a box is
    /// and where it catches up to ([`Sched::pin_updates`]).
    pub fn set_tips(&self, tips: &str, landed: Vec<(String, u64)>) {
        let mut s = self.sched.lock().unwrap();
        s.tips = tips.to_string();
        s.landed = landed;
    }

    /// See [`Sched::update_pin`].
    pub fn update_pin(&self, node: &str) -> Option<(String, String)> {
        self.sched.lock().unwrap().update_pin(node)
    }

    /// `node` refused to move from deployment `at` ([`Sched::refuse_deploy`]): its timed work
    /// waits for no catch-up there until its deployment changes.
    pub fn refuse_deploy(self: &Arc<Self>, node: &str, at: &str) {
        if self.sched.lock().unwrap().refuse_deploy(node, at) {
            eprintln!("devhub lease: {node} refused to move from its deployment {}: timed work there runs on it until it changes", crate::lease::Pin::parse(at).map_or_else(|| at.to_string(), |p| p.short()));
            self.pump();
        }
    }

    /// An update a running timed lease made wait on `node` (`what`: its deployment, its hub's
    /// restart) and why, said by its asker; None once it moved or its asker stopped asking. The
    /// next timed lease there starts on what the box has, unless the box catches up.
    pub fn update_waits(self: &Arc<Self>, node: &str, what: &'static str, why: Option<String>) {
        let mut s = self.sched.lock().unwrap();
        let had = s.update_waits.get(node).and_then(|w| w.get(what)).cloned();
        if had == why {
            return;
        }
        match &why {
            Some(w) => {
                s.update_waits.entry(node.to_string()).or_default().insert(what, w.clone());
            }
            None => {
                if let Some(w) = s.update_waits.get_mut(node) {
                    w.remove(what);
                    if w.is_empty() {
                        s.update_waits.remove(node);
                    }
                }
            }
        }
        drop(s);
        match why {
            Some(w) => eprintln!("devhub lease: {node}'s {what} waits for its timed run ({w})"),
            None => {
                eprintln!("devhub lease: {node}'s {what} waits no more");
                self.pump();
            }
        }
    }

    pub fn view(&self) -> Vec<Lease> {
        self.sched.lock().unwrap().view()
    }

    /// The jobs a granted hub build builds with ([`super::sched::Sched::hub_build_jobs`]).
    pub fn hub_build_jobs(&self, id: &str) -> Option<u32> {
        self.sched.lock().unwrap().hub_build_jobs(id)
    }

    /// What a queued lease of the lane waits behind, if it hangs ([`super::sched::Sched::behind_hung`]).
    pub fn behind_hung(&self, lane: &str) -> Option<(String, String)> {
        self.sched.lock().unwrap().behind_hung(lane)
    }

    /// What a queued lease of the lane comes down to, if that is the lane's own session
    /// ([`super::sched::Sched::behind_own`]).
    pub fn behind_own(&self, lane: &str) -> Option<(String, String)> {
        self.sched.lock().unwrap().behind_own(lane)
    }

    /// What a running lease's owner is to hear: its idle verdict or its yield
    /// ([`super::sched::Sched::owner_word`]).
    pub fn owner_word(&self, id: &str) -> Option<String> {
        self.sched.lock().unwrap().owner_word(id)
    }

    /// Its holder `pid` hands running lease `id` to the master's own work ([`Sched::adopt`]),
    /// kept in `leases.live` at once; its box and when it was granted.
    pub fn adopt(&self, id: &str, pid: u32, job: &str) -> Result<(String, u64), String> {
        let held = self.sched.lock().unwrap().adopt(id, pid, job)?;
        self.save_live();
        Ok(held)
    }

    /// When a lane's ask last queued a minute or more ([`Sched::queue_busy_ms`]).
    pub fn queue_busy_ms(&self) -> u64 {
        self.sched.lock().unwrap().queue_busy_ms
    }

    pub fn never_places(&self, req: &Req) -> Option<String> {
        self.sched.lock().unwrap().never_places(req)
    }

    /// [`super::sched::Sched::narrow_places`].
    pub fn narrow_places(&self, req: &Req) -> Option<String> {
        self.sched.lock().unwrap().narrow_places(req)
    }

    /// The `--rev` lease `id` runs at, as the master pinned it ([`beside`]): what its box's tree is.
    pub fn rev_of(&self, id: &str) -> Option<String> {
        self.sched.lock().unwrap().get(id).and_then(|l| l.req.rev.clone())
    }

    /// When lease `id`'s compilers were last seen at work, and what they built
    /// ([`super::sched::Sched::built`]).
    pub fn built(&self, id: &str) -> Option<(u64, String)> {
        self.sched.lock().unwrap().built(id)
    }

    /// When a person last gave input at the node ([`super::sched::Sched::user_input_ms`]).
    pub fn user_input_ms(&self, node: &str) -> Option<u64> {
        self.sched.lock().unwrap().user_input_ms(node)
    }

    /// Whether this master has had the node's first caps answer or miss ([`super::sched::Sched::caps_asked`]).
    pub fn caps_asked(&self, node: &str) -> bool {
        self.sched.lock().unwrap().caps_asked(node)
    }

    #[cfg(feature = "checkout")]
    pub(crate) fn reports(&self, node: &str, feature: &str) -> bool {
        self.sched.lock().unwrap().reports(node, feature)
    }

    /// Why `node` takes no screen lease now ([`Sched::screen_refusal`]), if it does not.
    pub fn screen_refusal(&self, node: &str) -> Option<String> {
        self.sched.lock().unwrap().screen_refusal(node)
    }

    /// In how many ms queued ask `id` can start on the box it names at the soonest
    /// ([`Sched::soonest_start`]); None: no bound known.
    pub fn soonest_start(&self, id: &str) -> Option<u64> {
        let now = self.now();
        self.sched.lock().unwrap().soonest_start(id, now)
    }

    pub fn nodes(&self) -> Vec<NodeView> {
        let now = self.now();
        self.sched.lock().unwrap().node_view(now)
    }

    /// The master's restore grace runs and a box is not heard yet ([`super::sched::Sched::settling`]).
    #[cfg(feature = "checkout")]
    pub(crate) fn settling(&self) -> bool {
        let now = self.now();
        self.sched.lock().unwrap().settling(now)
    }

    /// Routing for the master's JIT-first gate: `class` is the JIT class, without `native:`.
    /// Compares run-phase medians (the command's own time, its build included; not the dev JIT build).
    /// A cargo run of `native:<class>` is routing's own pick when this answers false. This check
    /// never probes or counts an ask: checking a cargo run must not turn it into a probe (11-15).
    pub fn test_route(&self, kind: &str, class: &str, own: bool) -> (bool, String) {
        let (jit, cargo) = self.test_route_medians(kind, class);
        super::client::test_route(own, jit, cargo)
    }

    fn test_route_medians(&self, kind: &str, class: &str) -> (Option<u64>, Option<u64>) {
        // every run on disk first: a restarted master reads its runs back on its first pump
        // (seconds of costs.jsonl), and a route asked before then was judged from no measure, so
        // an in-flight run's gate check refused the cargo route the master before had granted it
        // (11-25). A refresh waits for that read instead, and is a seek to the end otherwise.
        self.refresh_costs();
        let s = self.sched.lock().unwrap();
        (s.class_run_median_last(class, kind, ROUTE_WINDOW), s.class_run_median_last(&format!("native:{class}"), kind, ROUTE_WINDOW))
    }

    /// One one-shot ask, counted here once, before the native gate's pure check. A probe keeps
    /// a cargo-routed class's JIT measure current instead of freezing it at the decision (11-15).
    fn test_route_for_run(&self, kind: &str, class: &str, own: bool) -> (bool, String) {
        let (jit, cargo) = self.test_route_medians(kind, class);
        let route = super::client::test_route(own, jit, cargo);
        if let (false, Some(jit), Some(cargo)) = (route.0, jit, cargo) {
            let probe = {
                let mut asks = self.route_asks.lock().unwrap();
                let count = asks.entry((class.to_string(), kind.to_string())).or_default();
                *count = (*count + 1) % ROUTE_PROBE_EVERY;
                *count == 0
            };
            if probe {
                let jit = super::sched::dur(jit).replace(' ', "");
                let cargo = super::sched::dur(cargo).replace(' ', "");
                return (true, format!("Relax (a probe: every {ROUTE_PROBE_EVERY}th run of a cargo-routed class runs on Relax to keep its measure current; cargo {cargo}, Relax {jit})"));
            }
        }
        route
    }

    pub(crate) fn jit_compilers(&self) -> Vec<String> {
        self.sched.lock().unwrap().jit_compilers()
    }

    #[cfg(feature = "checkout")]
    pub(crate) fn note_warm(&self, lane: &str, node: &str) {
        self.sched.lock().unwrap().note_warm(lane, node);
    }

    #[cfg(feature = "checkout")]
    pub(crate) fn forget_warm(&self, lane: &str, node: &str) {
        self.sched.lock().unwrap().forget_warm(lane, node);
    }

    /// The manager's bump of a queued lease (by id, or the first queued one `pick` matches):
    /// the front of its queue class. Its id.
    pub fn bump(self: &Arc<Self>, id: Option<&str>, pick: &dyn Fn(&super::sched::Req) -> bool) -> Result<String, String> {
        let r = {
            let mut sched = self.sched.lock().unwrap();
            let id = match id {
                Some(id) => id.to_string(),
                None => sched.view().into_iter().find(|l| l.state == super::sched::State::Queued && pick(&l.req)).map(|l| l.id).ok_or("no queued lease")?,
            };
            sched.bump(&id).map(|_| id)
        };
        if r.is_ok() { self.persist()?; self.pump(); }
        r
    }

    /// The user's switch: saved in nodes.conf, pushed to the node, the scheduler told.
    pub fn set_dev(self: &Arc<Self>, node: &str, on: bool) -> Result<(), String> {
        let now = self.now();
        self.sched.lock().unwrap().set_dev(node, on, now)?;
        write_dev(&self.home.join("nodes.conf"), node, on).map_err(|e| format!("nodes.conf: {e}"))?;
        let n = node.to_string();
        self.spawn(move |m| m.push_policy(&n, on));
        self.pump();
        Ok(())
    }

    fn state_line(&self, id: &str) -> Option<String> {
        let s = self.sched.lock().unwrap();
        let l = s.get(id)?;
        Some(l.state_line(self.now(), &l.node.as_deref().map(|n| s.addr(n)).unwrap_or_default()))
    }

    fn durable_state_line(&self, id: &str) -> Result<Option<String>, String> {
        let mut saved = self.saved.lock().unwrap();
        let s = self.sched.lock().unwrap();
        if let Some(next) = saved.changed(&s) { saved.write(&self.home, next)?; }
        Ok(s.get(id).map(|l| l.state_line(self.now(), &l.node.as_deref().map(|n| s.addr(n)).unwrap_or_default())))
    }

    /// An overlay request that names no JIT: the ids its pin's JIT has, which placement prefers.
    /// A tree request gets the same keys for the build its run may need on its box.
    fn with_hint(&self, req: Req) -> Req {
        #[cfg(feature = "checkout")]
        {
            let mut req = req;
            if req.src == super::Src::Overlay && req.on_node() && req.hint.is_empty() {
                if let (Some(pin), Some(repo_dir)) = (req.rev.as_deref().and_then(super::Pin::of_rev), req.repo_dir.as_deref()) {
                    let compilers = self.sched.lock().unwrap().jit_compilers();
                    match super::loaders::commit_ids(Path::new(repo_dir), &pin.makepad, &compilers) {
                        Ok(ids) => req.hint = ids,
                        Err(e) => self.event(Sev::Info, format!("lane {}: Relax placement hint: {e}", req.lane)),
                    }
                }
            }
            if req.src == super::Src::Tree && req.on_node() && req.tree_jit.is_empty() {
                if let (Some(pin), Some(repo_dir)) = (req.rev.as_deref().and_then(super::Pin::of_rev), req.repo_dir.as_deref()) {
                    let compilers = self.sched.lock().unwrap().jit_compilers();
                    match super::loaders::commit_ids(Path::new(repo_dir), &pin.makepad, &compilers) {
                        Ok(ids) => req.tree_jit = ids,
                        Err(e) => self.event(Sev::Info, format!("lane {}: tree Relax keys: {e}", req.lane)),
                    }
                }
            }
            req
        }
        #[cfg(not(feature = "checkout"))]
        req
    }

    /// The running leases over [`OVERDUE_TIMES`] their measure whose agent made no devhub call for
    /// [`AGENT_SILENT_MS`], as `lane quiet` lists them: an agent ended its turn "waiting for the
    /// verdict" while its lease ran 41 min against a measured 2m17s, and its box's two "stalled?"
    /// warnings reached no one (L519423, 11-06). A lease's own ask counts as its agent's call (a
    /// restarted master heard none since). The newest first.
    pub fn silent_overdue(&self, now: u64) -> Vec<String> {
        let mut over = self.sched.lock().unwrap().overdue(now, OVERDUE_TIMES);
        over.sort_by_key(|(l, ..)| std::cmp::Reverse(l.granted_ms));
        let seen = self.agents_seen.lock().unwrap();
        over.into_iter().filter_map(|(l, ran, measure, against)| {
            let agent = l.req.agent.as_deref()?;
            let silent = now.saturating_sub(seen.get(agent).copied().unwrap_or(0).max(l.asked_ms));
            (silent > AGENT_SILENT_MS).then(|| format!("{}: {} {}@{} running {} against {against} ({}x), its agent {agent} made no devhub call for {} min: `devhub cancel {}` frees the box", l.req.lane, l.id, l.req.kind.as_str(), l.node.as_deref().unwrap_or("?"), super::sched::dur(ran), ran / measure.max(1), silent / 60_000, l.id))
        }).collect()
    }

    #[cfg(feature = "checkout")]
    pub fn wm_waits(&self, now: u64) -> Vec<String> {
        self.sched.lock().unwrap().wm_wait_rows(now)
    }

    /// The boxes that run older code than their checkout ([`super::sched::Sched::stale_rows`]).
    pub fn stale_boxes(&self, now: u64) -> Vec<String> {
        self.sched.lock().unwrap().stale_rows(now)
    }

    /// devhub's own legs past their measure kept because their processes work
    /// ([`super::sched::Sched::legs_at_work_rows`]).
    pub fn legs_at_work(&self, now: u64) -> Vec<String> {
        self.sched.lock().unwrap().legs_at_work_rows(now)
    }

    /// The running leases whose output grew none for [`super::sched::OUTPUT_SILENT_MS`] or more
    /// ([`super::sched::Sched::output_silent_rows`]).
    pub fn output_silent(&self, now: u64) -> Vec<String> {
        self.sched.lock().unwrap().output_silent_rows(now)
    }

    /// Agents with granted work and nothing of their own talking to devhub, newest silence last.
    pub fn detached(&self, now: u64) -> Vec<String> {
        self.detached_agents(now).into_iter().map(|(_, _, row)| row).collect()
    }

    fn detached_agents(&self, now: u64) -> Vec<(String, u64, String)> {
        let leases = self.view();
        // a client of its own that holds one of its leases, alive (a `devhub test`, `run` or `lease`
        // waiting on its lease, queued or running), is the agent waiting: it wakes when that ends.
        // A lane's `devhub test` streaming its run's log read as "nothing talked for 30 min" (11-13).
        let waiting: std::collections::HashSet<&str> = leases.iter().filter(|l| l.req.holder.is_some_and(crate::procinfo::alive)).filter_map(|l| l.req.agent.as_deref()).collect();
        let seen = self.agents_seen.lock().unwrap();
        let mut agents: BTreeMap<&str, (u64, Vec<&Lease>)> = BTreeMap::new();
        for l in &leases {
            if l.req.agent.as_deref().is_some_and(|a| waiting.contains(a)) { continue; }
            if l.state != State::Granted || l.req.kind == Kind::Gate || l.req.upkeep() || l.req.hub_build() { continue; }
            let Some(agent) = l.req.agent.as_deref().filter(|a| makepad_devhub_conf::valid_name(a) && !a.starts_with("devhub-")) else { continue };
            let entry = agents.entry(agent).or_insert_with(|| (seen.get(agent).copied().unwrap_or(0), Vec::new()));
            entry.0 = entry.0.max(l.asked_ms);
            entry.1.push(l);
        }
        drop(seen);
        let mut rows: Vec<_> = agents.into_iter().filter_map(|(agent, (heard, leases))| {
            let silent = now.saturating_sub(heard);
            if silent < DETACHED_MS { return None; }
            let running: Vec<_> = leases.iter().map(|l| format!("{} {}@{} running {}", l.id, l.req.kind.as_str(), l.node.as_deref().unwrap_or("?"), super::sched::dur(now.saturating_sub(l.granted_ms.unwrap_or(l.asked_ms))))).collect();
            Some((agent.to_string(), heard, format!("{agent}: {}; nothing of {agent}'s has talked to devhub for {} min (no job wait, lease client or live call): it will not wake on them, resume it", running.join(", "), silent / 60_000)))
        }).collect();
        rows.sort_by_key(|(_, heard, _)| *heard);
        rows
    }

    /// Once per spell of silence; forget agents when their granted work or silence ends.
    fn say_detached(&self, now: u64) {
        let rows = self.detached_agents(now);
        let mut said = self.detached_said.lock().unwrap();
        let current: HashMap<_, _> = rows.iter().map(|(agent, heard, _)| (agent.clone(), *heard)).collect();
        said.retain(|agent, _| current.contains_key(agent));
        let warnings: Vec<_> = rows.into_iter().filter_map(|(agent, heard, row)| {
            (said.insert(agent, heard) != Some(heard)).then_some(row)
        }).collect();
        drop(said);
        for row in warnings { self.event(Sev::Warn, row); }
    }

    /// `agent` talks to devhub now: an open wait on its jobs ([`crate::orch::job`]) is its, whatever
    /// the environment of the process that waits (one started without `DEVHUB_AGENT` says no
    /// `agent-seen`), and it asks again after a master restart. A lane's background `job wait`
    /// read as "nothing talked for 62 min" (11-13).
    pub fn agent_heard(&self, agent: &str) {
        if makepad_devhub_conf::valid_name(agent) { self.agents_seen.lock().unwrap().insert(agent.to_string(), self.now()); }
    }

    /// When `agent` last made a devhub call (0: not since this master started).
    pub fn agent_seen_ms(&self, agent: &str) -> u64 {
        self.agents_seen.lock().unwrap().get(agent).copied().unwrap_or(0)
    }

    /// One control service request (the line may repeat the service word, like `ps`).
    pub fn serve(self: &Arc<Self>, service: &str, line: &str, out: &mut Vec<String>) {
        let now = self.now();
        let line = line.strip_prefix(service).filter(|r| r.is_empty() || r.starts_with(' ')).map_or(line, str::trim_start);
        match service {
            // a devhub call of this agent's (its CLI says it at most once a minute)
            "agent-seen" => match line.trim() {
                agent if makepad_devhub_conf::valid_name(agent) => {
                    self.agents_seen.lock().unwrap().insert(agent.to_string(), now);
                    // what devhub learned for it since (a bucket red naming its landing), said once;
                    // a red a later run passed in the meantime is not (the ledger is read only for one)
                    let wall = proto::wall_ms();
                    #[cfg(feature = "checkout")]
                    let rows = std::cell::OnceCell::new();
                    #[cfg(feature = "checkout")]
                    let passed = |after: u64, keys: &[String]| crate::bucket::reds_passed_since(rows.get_or_init(|| crate::bucket::recent_rows(&self.home)), after, keys);
                    #[cfg(not(feature = "checkout"))]
                    let passed = |_: u64, _: &[String]| false;
                    out.extend(crate::notes::take_open(&self.home, agent, &passed).into_iter().map(|(ms, line)| crate::notes::said(agent, wall.saturating_sub(ms), &line)));
                    out.push("{}".into());
                }
                agent => out.push(err(&format!("agent-seen: {agent:?} is no agent name"))),
            },
            "lease" => match Req::parse(line).and_then(|mut req| {
                if let Some(k) = req.keep_dir.as_deref() {
                    if let Some(why) = super::client::kept_into_checkout(Path::new(k), Path::new("/"), &req.lane) {
                        return Err(format!("--keep: {why}"));
                    }
                    req.keep_dir = Some(normalized_keep_str(k)?);
                }
                Ok(req)
            }).and_then(|req| match self.from_its_worktree(&req).and_then(|_| bind_lane(&self.home, &req)).and_then(|_| whole_pair(&req)) {
                Ok(()) => Ok(req),
                Err(e) => {
                    // a refused ask leaves no lease: this line is its one trace (a lane's gate was
                    // refused a split pair, and the run's own log, which said why, was overwritten
                    // by its rerun, 11-15)
                    let agent = req.agent.as_deref().map(|a| format!(", agent {a}")).unwrap_or_default();
                    self.event(Sev::Warn, format!("lease ask refused (lane {}{agent}, rev {}): {e}", req.lane, req.rev.as_deref().unwrap_or("-")));
                    Err(e)
                }
            }) {
                Ok(req) => {
                    if let Some(agent) = &req.agent { self.agents_seen.lock().unwrap().insert(agent.to_string(), now); }
                    let (req, moved) = beside(req);
                    for l in moved { self.event(Sev::Info, format!("lease ask (lane {}): {l}", req.lane)); }
                    let req = self.with_hint(req);
                    let accepted = {
                        let mut saved = self.saved.lock().unwrap();
                        let mut s = self.sched.lock().unwrap();
                        let res = s.request_durable(req, self.now(), |lines| {
                            let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
                            crate::state::durable_write(&self.home.join("leases.live"), text.as_bytes())?;
                            *saved = SavedLive { text, stamp: None };
                            Ok(())
                        });
                        res.map(|id| {
                            s.beat(&id, self.now());
                            let hold = self.local_hold_locked(&mut s, &id);
                            (id, hold)
                        })
                    };
                    let (id, _rpc_hold) = match accepted { Ok(pair) => pair, Err(e) => { out.push(err(&e)); return; } };
                    self.pump();
                    match self.durable_state_line(&id) { Ok(Some(line)) => out.push(line), Ok(None) => {}, Err(e) => out.push(err(&e)) }

                }
                Err(e) => out.push(err(&e)),
            },
            // `retarget <id> <request>`: a queued request's newer target, in place
            "retarget" => {
                let (id, json) = line.split_once(' ').unwrap_or((line, ""));
                let moved = Req::parse(json).map(|req| self.with_hint(req)).and_then(|req| {
                    let mut s = self.sched.lock().unwrap();
                    s.retarget(id, req)?;
                    Ok(self.local_hold_locked(&mut s, id))
                });
                let _rpc_hold = match moved { Ok(hold) => hold, Err(e) => { out.push(err(&e)); return; } };
                if let Err(e) = self.persist() { out.push(err(&e)); return; }
                self.pump();
                match self.durable_state_line(id) { Ok(Some(line)) => out.push(line), Ok(None) => {}, Err(e) => out.push(err(&e)) }
            }
            "beat" => {
                let mut words = line.split_whitespace();
                let id = words.next().unwrap_or("");
                if words.next() == Some("wait-keep") {
                    out.push(self.wait_keep(id, self.keep_wait).json(id));
                    return;
                }
                let beaten = {
                    let mut s = self.sched.lock().unwrap();
                    s.beat(line.trim(), self.now())
                };
                if let Some(at_beat) = beaten {
                    match self.durable_state_line(line.trim()) {
                        // its holder hears the idle verdict or its yield too, not the inbox alone (`Beat`);
                        // `hung`: the idle verdict, on which a run's client hands its run to a job;
                        // `yield`: told to yield, on which a run in rounds hands its box over after
                        // its round (`devhub run --rounds`)
                        Ok(Some(state)) => out.push(match self.owner_word(line.trim()) {
                            Some(word) => {
                                let s = self.sched.lock().unwrap();
                                let hung = if s.hung_word(line.trim()).is_some() { ",\"hung\":true" } else { "" };
                                let told = if s.told_to_yield(line.trim()) { ",\"yield\":true" } else { "" };
                                format!("{},\"idle\":{}{hung}{told}}}", state.strip_suffix('}').unwrap_or(&state), json_str(&word))
                            }
                            None => state,
                        }),
                        // an empty answer, said with the lease as its beat found it (a live test's
                        // session failed on "beat: no answer", unexplained: W4322, 11-08)
                        Ok(None) => eprintln!("devhub lease: beat {}: answered with nothing: the lease left the scheduler after its beat; at its beat: {}", line.trim(), crate::proto::clean(&at_beat, 600)),
                        Err(e) => out.push(err(&e)),
                    }
                } else { out.push(err(&format!("no lease {}", line.trim()))); }
            },
            "release" | "cancel" => {
                let mut w = line.split_whitespace();
                let id = w.next().unwrap_or("");
                // a release frees what it names, and an active live session's lease ends with its
                // session only ([`crate::orch::live::owned_lease`])
                #[cfg(feature = "checkout")]
                if let Some(e) = crate::orch::ctx().and_then(|ctx| ctx.store.read(|d| crate::orch::live::owned_lease(&d.lives, id))) {
                    out.push(err(&e));
                    return;
                }
                // `cancel`: the user's end of one lease, or a lane's or agent's (`by=`): only the
                // user's keeps the lane off that node for a while. Read as a release's `how`, the
                // `by=` left every agent's cancel the user's (a coordinator's cancel of a hung
                // tests shard kept the bucket off its box 30 min, 11-08).
                let rest: Vec<&str> = w.collect();
                let by = rest.iter().find_map(|x| x.strip_prefix("by=")).unwrap_or("user").to_string();
                let holder_kept = service == "release" && rest.contains(&"kept=1");
                let how = rest.first().copied().filter(|h| !h.starts_with("exit=") && !h.starts_with("by=") && !h.starts_with("kept=")).unwrap_or("released");
                let ended = if service == "cancel" { self.sched.lock().unwrap().cancel_by(id, &by, now) } else { self.sched.lock().unwrap().release_kept(id, how, holder_kept, now) };
                if ended {
                    if let Err(e) = self.persist() { out.push(err(&e)); return; }
                    self.pump();
                    // the answer says how the node cleaned up (it waits for the node, not forever)
                    let cleanup = self.cleanup_of(id, Duration::from_secs(30)).unwrap_or_else(|| "{\"cleanup\":\"still running\"}".into());
                    let state = self.state_line(id).unwrap_or_else(|| format!("{{\"id\":{},\"state\":\"ended\"}}", json_str(id)));
                    out.push(format!("{},\"cleanup\":{cleanup}}}", state.strip_suffix('}').unwrap_or(&state)));
                } else {
                    let ended = self.sched.lock().unwrap().get(id).map(|l| l.state.as_str().to_string());
                    out.push(err(&match ended {
                        Some(_) => format!("{id} has already ended (`devhub leases --all`)"),
                        None => format!("no lease {id}"),
                    }));
                }
            }
            // `estimate <kind> <class>`: what a run of the class takes by the measures
            "estimate" => out.push(estimate_answer(&self.sched.lock().unwrap(), line)),
            "why-queued" => match self.sched.lock().unwrap().why_queued(line.trim(), now) {
                Ok(lines) => out.extend(lines),
                Err(e) => out.push(err(&e)),
            },
            // `disk-need <node>`: the queued need a reclaim there by hand aims for (`devhub disk`)
            "disk-need" => {
                let node = line.split_whitespace().nth(1).unwrap_or("");
                let (need, keep) = { let s = self.sched.lock().unwrap(); (s.disk_need(node), s.queued_overlay_lanes()) };
                out.push(format!("{{\"node\":{},\"need_gb\":{:.0},\"for\":{},\"keep\":{}}}", json_str(node), need.as_ref().map_or(0.0, |n| n.1), json_str(need.as_ref().map_or("", |n| n.0.as_str())), json_str(&keep.join(","))));
            }
            "leases" => {
                let s = self.sched.lock().unwrap();
                for l in s.view() {
                    out.push(s.lease_view_line(&l, now));
                }
                if line.split_whitespace().any(|w| w == "all") {
                    for l in s.recent_ended(30) {
                        out.push(l.state_line(now, ""));
                    }
                }
                if line.split_whitespace().any(|w| w == "ring") {
                    if let Some(line) = &s.wait_ring_line {
                        out.push(format!("{{\"wait_ring\":{}}}", json_str(line)));
                    }
                }
            }
            "jit" => match line.split_whitespace().collect::<Vec<_>>().as_slice() {
                ["misses", ..] => match crate::jit_misses::serve(&self.home, line, now, &|action, value| {
                    let id = value.get("id").and_then(makepad_strict_json::Value::as_str).unwrap_or("");
                    let line = if action == "closed" { format!("Relax miss {id} closed; the next devhub test tries Relax again") } else if action == "retried" { format!("Relax miss {id} retried: Relax changed since it last failed there; the next devhub test runs Relax") } else { crate::jit_misses::notice(value) };
                    (self.publish)(hub_record(&self.machine, "", 0, "jit_miss", if matches!(action, "closed" | "retried") { Sev::Info } else { Sev::Warn }, line, value.to_json()));
                }) {
                    Ok(v) => out.push(v),
                    Err(e) => out.push(err(&e)),
                },
                ["stats"] | ["stats", "--day"] => match super::jit::stats(&self.home.join("costs.jsonl"), &self.nodes(), line.contains("--day"), now) {
                    Ok(text) => out.push(format!("{{\"text\":{}}}", json_str(&text))),
                    Err(e) => out.push(err(&e)),
                },
                // the compilers the nodes' JIT stores report, the order of a lease's JIT ids
                // (`hint`, `own_jit`): its client reads its own off what it ships
                ["compilers"] => out.push(format!("{{\"compilers\":[{}]}}", self.jit_compilers().iter().map(|c| json_str(c)).collect::<Vec<_>>().join(","))),
                _ => out.push(err("jit stats [--day] | misses [--all] | misses close <id> | compilers")),
            },
            #[cfg(feature = "checkout")]
            "native" => match super::native::serve(&self.home, line, now, &self.nodes(), &|class| { let (jit, why) = self.test_route("test", class, false); (!jit).then_some(why) }) {
                Ok(v) => out.push(v),
                Err(e) => out.push(err(&e)),
            },
            "stats" => match line.split_whitespace().collect::<Vec<_>>().as_slice() {
                ["route", kind, _, ..] => {
                    // the last word is own; a custom class can hold spaces, as in stats class
                    match line.splitn(3, ' ').nth(2).and_then(|s| s.rsplit_once(' ')) {
                        Some((class, own)) if !class.trim().is_empty() && matches!(own, "true" | "false") => {
                            let (jit, why) = self.test_route_for_run(kind, class, own == "true");
                            out.push(format!("{{\"jit\":{jit},\"why\":{}}}", json_str(&why)));
                        }
                        _ => out.push(err("stats route <kind> <class> <own:true|false>")),
                    }
                }
                ["class", kind, _, ..] => {
                    // tab separated: a class can hold spaces
                    let classes: Vec<&str> = line.splitn(3, ' ').nth(2).unwrap_or("").split('\t').collect();
                    let s = self.sched.lock().unwrap();
                    let runs = classes.iter().map(|class| format!("{}:{}", json_str(class), s.class_run_median(class, kind).map_or("null".into(), |ms| ms.to_string()))).collect::<Vec<_>>().join(",");
                    out.push(format!("{{\"runs\":{{{runs}}}}}"));
                }
                ["queue"] | ["queue", "--hour"] => {
                    let leases = {
                        let s = self.sched.lock().unwrap();
                        let mut leases = s.view();
                        leases.extend(s.recent_ended(usize::MAX));
                        leases
                    };
                    match queue_stats(&self.home, &self.past.leases, &leases, now) {
                        Ok(text) => out.push(format!("{{\"text\":{}}}", json_str(&text))),
                        Err(e) => out.push(err(&e)),
                    }
                }
                ["cores"] => {
                    let text = self.sched.lock().unwrap().cores_over(now);
                    out.push(format!("{{\"text\":{}}}", json_str(&text)));
                }
                ["calls"] => match call_stats(&self.home.join("costs.jsonl"), now) {
                    Ok(text) => out.push(format!("{{\"text\":{}}}", json_str(&text))),
                    Err(e) => out.push(err(&e)),
                },
                _ => out.push(err("stats queue [--hour] | cores | calls | class <kind> <class>... | route <kind> <class> <own:true|false>")),
            },
            "prof" => {
                let summary = line == "--summary";
                let args: Vec<_> = if summary { Vec::new() } else { line.split_whitespace().collect() };
                let result = super::prof::Query::parse(&args).and_then(|q| {
                    self.pump();
                    let leases = {
                        let s = self.sched.lock().unwrap();
                        let mut leases = s.view();
                        leases.extend(s.recent_ended(usize::MAX));
                        leases
                    };
                    super::prof::report(&self.home, &leases, &q, self.now(), summary)
                });
                match result {
                    Ok(text) => out.push(format!("{{\"text\":{}}}", json_str(&text))),
                    Err(e) => out.push(err(&e)),
                }
            }
            "nodes" => {
                // (`nodes master`: the master's own build first, for `devhub nodes`)
                if line.split_whitespace().any(|w| w == "master") {
                    let network = self.network.lock().unwrap().clone().unwrap_or_default();
                    let unsupervised = crate::master::unsupervised().unwrap_or_default();
                    out.push(format!("{{\"master\":{},\"hub\":{},\"up_ms\":{},\"network\":{},\"unsupervised\":{}}}", json_str(&self.machine), json_str(super::caps::hub_rev()), self.up_ms, json_str(&network), json_str(&unsupervised)));
                }
                out.extend(self.nodes().iter().map(|n| n.to_json()));
            }
            super::panel::SERVICE => match line.split_whitespace().next() {
                Some("history" | "exact") => super::panel::serve_history(&self.history, line, out),
                Some("rows" | "buckets" | "landings") => super::panel::serve_past(&self.past, &self.home, &live_land, line, out),
                _ => super::panel::serve(&self.sched, &self.home.join("leases.jsonl"), line, now, out),
            },
            "node-dev" => {
                let w: Vec<&str> = line.split_whitespace().collect();
                match w.as_slice() {
                    [node, v @ ("on" | "off")] => match self.set_dev(node, *v == "on") {
                        Ok(()) => out.extend(self.nodes().iter().filter(|n| n.name == *node).map(|n| n.to_json())),
                        Err(e) => out.push(err(&e)),
                    },
                    _ => out.push(err("node-dev <node> on|off")),
                }
            }
            "linspect" => self.linspect(line, out),
            "evict" => {
                let who = line.trim();
                if !makepad_devhub_conf::valid_name(who) {
                    return out.push(err("evict <lane|agent>"));
                }
                let ids = self.sched.lock().unwrap().evict(who, now);
                write_blocked(&self.home, &self.sched.lock().unwrap().blocked);
                self.pump();
                let cleaned: Vec<String> = ids.iter().map(|id| format!("{}:{}", json_str(id), self.cleanup_of(id, Duration::from_secs(30)).unwrap_or_else(|| "{\"cleanup\":\"still running\"}".into()))).collect();
                out.push(format!("{{\"evicted\":{},\"ended\":{{{}}},\"blocked\":true}}", json_str(who), cleaned.join(",")));
            }
            "stop" => {
                let lane = makepad_devhub_conf::lane_name(line.trim());
                if !makepad_devhub_conf::valid_name(&lane) {
                    return out.push(err("stop <lane>"));
                }
                let ids = self.sched.lock().unwrap().stop(&lane, now);
                self.pump();
                let cleaned: Vec<String> = ids.iter().map(|id| format!("{}:{}", json_str(id), self.cleanup_of(id, Duration::from_secs(30)).unwrap_or_else(|| "{\"cleanup\":\"still running\"}".into()))).collect();
                out.push(format!("{{\"stopped\":{},\"ended\":{{{}}}}}", json_str(&lane), cleaned.join(",")));
            }
            "unblock" => {
                let who = line.trim();
                let had = self.sched.lock().unwrap().unblock(who);
                write_blocked(&self.home, &self.sched.lock().unwrap().blocked);
                self.pump();
                out.push(if had { format!("{{\"unblocked\":{}}}", json_str(who)) } else { err(&format!("{who} is not blocked")) });
            }
            "blocked" => {
                for b in self.sched.lock().unwrap().blocked.iter() {
                    out.push(format!("{{\"blocked\":{}}}", json_str(b)));
                }
            }
            "override" => {
                let w: Vec<&str> = line.split_whitespace().collect();
                let (node, to) = match w.as_slice() {
                    [n] => (*n, None),
                    [n, "--to", t] | [n, t] => (*n, Some(*t)),
                    _ => return out.push(err("override <node> [--to <lane>]")),
                };
                let r = self.sched.lock().unwrap().override_node(node, to, now);
                match r {
                    Ok(ids) => {
                        if to.is_none() {
                            // the node is the user's now: no new leases until the user switches it back
                            if let Err(e) = self.set_dev(node, false) {
                                return out.push(err(&e));
                            }
                        }
                        self.pump();
                        let cleaned: Vec<String> = ids.iter().map(|id| format!("{}:{}", json_str(id), self.cleanup_of(id, Duration::from_secs(30)).unwrap_or_else(|| "{\"cleanup\":\"still running\"}".into()))).collect();
                        out.push(format!("{{\"overridden\":{},\"to\":{},\"ended\":{{{}}}}}", json_str(node), to.map_or("\"user\"".into(), json_str), cleaned.join(",")));
                    }
                    Err(e) => out.push(err(&e)),
                }
            }
            _ => out.push(err("unknown lease service")),
        }
    }

    /// A lane driving an app by many input calls (1533 in an hour, a lease each, about 7 moves/s
    /// at best, 11-04) is told once in a while what plays them at frame rate on one call.
    fn input_hint(&self, lane: &str) -> Option<String> {
        let now = self.now();
        let mut calls = self.input_calls.lock().unwrap();
        let (n, minute, told) = calls.entry(lane.to_string()).or_default();
        if *minute != now / 60_000 {
            (*n, *minute) = (0, now / 60_000);
        }
        *n += 1;
        if *n < INPUT_HINT_CALLS || (*told > 0 && now.saturating_sub(*told) < INPUT_HINT_EVERY_MS) { return None; }
        *told = now;
        Some(format!("{{\"hint\":{}}}", json_str(&format!("{n} input calls this minute, a lease each: `input replay path=<file on the box> sync=frame` plays a file of them at frame rate on one call (lines `<ms> <frame> <command>`, platform/src/remote_input_rec.rs; `input record path=<file>` writes one)"))))
    }

    /// `linspect <lease> <node> <pid|app> <cmd...>`: checks the inspect lease, records the
    /// command, forwards it to the JIT, and remembers what it left (breaks, probes, pause).
    fn linspect(self: &Arc<Self>, line: &str, out: &mut Vec<String>) {
        let mut w = line.splitn(4, ' ');
        let (id, node, jit, cmd) = (w.next().unwrap_or(""), w.next().unwrap_or(""), w.next().unwrap_or(""), w.next().unwrap_or("").trim());
        if cmd.is_empty() {
            return out.push(err("linspect <lease> <node> <pid|app> <cmd...>"));
        }
        let state = self.marks.lock().unwrap().entry(id.to_string()).or_default().clone();
        let mut m = state.lock().unwrap();
        let (lane, user) = {
            let s = self.sched.lock().unwrap();
            let Some(l) = s.get(id) else { return out.push(err(&format!("no lease {id}"))) };
            if l.state != State::Granted || l.req.on_node() || l.node.as_deref() != Some(node) || l.req.jit.as_deref() != Some(jit) {
                return out.push(err(&format!("{id} is not a live inspect lease on {node}/{jit}")));
            }
            let view = s.node_view(self.now());
            let n = view.iter().find(|n| n.name == node);
            let user = n.is_some_and(|n| n.role().users());
            // input and windows are writes: off while the node's dev switch is off (§10.11)
            let verb = cmd.split_whitespace().next().unwrap_or("");
            if INPUT_VERBS.contains(&verb) && !n.is_some_and(|n| n.dev) {
                return out.push(err(&format!("{node} is not available for dev: `{verb}` (input/windows) needs its dev switch on")));
            }
            (l.req.lane.clone(), user)
        };
        let verb = cmd.split_whitespace().next().unwrap_or("");
        let stops = matches!(verb, "break" | "pause") && !cmd.starts_with("break clear") && !cmd.starts_with("break list");
        let effects = matches!(verb, "break" | "pause" | "continue" | "resume" | "probe")
            && !matches!((verb, cmd.split_whitespace().nth(1)), ("break" | "probe", Some("list")));
        if m.pid == 0 {
            let lines = match (self.ask)(node, "ps", "ps") { Ok(v) => v, Err(e) => return out.push(err(&e)) };
            let pids: Vec<_> = lines.iter().filter_map(|l| makepad_strict_json::parse(l.as_bytes()).ok()).filter(|v| {
                v.get("app").and_then(|v| v.as_str()) == Some(jit) || v.get("pid").and_then(|v| v.as_u64()).is_some_and(|p| p.to_string() == jit)
            }).filter_map(|v| v.get("pid").and_then(|v| v.as_u64()).and_then(|pid| u32::try_from(pid).ok()).filter(|pid| *pid > 0)).collect();
            if pids.len() != 1 { return out.push(err("inspect: select one live app instance by pid")); }
            m.pid = pids[0];
        }
        let key = (node.to_string(), m.pid);
        if effects {
            let mut holders = self.holders.lock().unwrap();
            if let Some(h) = holders.get(&key).filter(|h| *h != id) {
                return out.push(err(&format!("{node}/{jit}: breakpoints are held by {h}")));
            }
            // Reserve before forwarding; failed/uncertain commands retain ownership until cleanup.
            holders.insert(key, id.to_string());
        }
        if verb == "pause" { m.paused = true; }
        if user || matches!(verb, "break" | "pause" | "continue" | "resume" | "probe") {
            let sev = if stops { Sev::Warn } else { Sev::Info };
            self.event(sev, format!("inspect {node}/{jit} by lane {lane}: {}", proto::clean(cmd, 200)));
        }
        if INPUT_VERBS.contains(&verb) {
            if let Some(hint) = self.input_hint(&lane) { out.push(hint); }
        }
        let answer = match (self.ask)(&format!("{node}:{}", m.pid), "cmd", cmd) {
            Ok(l) => l,
            Err(e) => return out.push(err(&e)),
        };
        if answer.iter().any(|l| crate::cli::unknown_thread_command(verb, l)) {
            let view = (self.ask)(node, "procview", &format!("procview {}", m.pid));
            return out.extend(crate::cli::native_thread_view(jit, verb, view));
        }
        if effects && !answer.iter().any(|a| makepad_strict_json::parse(a.as_bytes()).ok().is_some_and(|v| v.get("err").is_some())) {
            let ids: Vec<String> = answer.iter().filter_map(|a| makepad_strict_json::parse(a.as_bytes()).ok()).filter_map(|v| ["id", "probe", "break"].iter().find_map(|k| v.get(k)).and_then(|i| i.as_str().map(str::to_string).or_else(|| super::num(i).map(|n| (n as i64).to_string())))).collect();
            let arg = cmd.split_whitespace().nth(2).unwrap_or("").to_string();
            match (verb, cmd.split_whitespace().nth(1)) {
                ("break", Some("clear")) => m.breaks.retain(|b| *b != arg),
                ("probe", Some("off")) => m.probes.retain(|b| *b != arg),
                ("break", _) => m.breaks.extend(ids),
                ("probe", _) => m.probes.extend(ids),
                ("pause", _) => m.paused = true,
                ("continue" | "resume", _) => m.paused = false,
                _ => {}
            }
        }
        out.extend(answer);
    }
}

/// So many inspect input calls of a lane in one minute bring [`LeaseMaster::input_hint`]'s word...
const INPUT_HINT_CALLS: u32 = 20;
/// ...this seldom.
const INPUT_HINT_EVERY_MS: u64 = 600_000;

/// Inspect words that inject input or move windows: writes, refused on a node with dev off.
pub const INPUT_VERBS: &[&str] = &["key", "keys", "click", "type", "text", "scroll", "drag", "mouse", "touch", "tap", "resize", "move", "window", "focus", "input", "gesture"];

/// The production lease master: nodes through this master's router, revisions through sync.
pub fn register(ep: &makepad_remote::Endpoint, machine: &str, publish: Publish) -> Arc<LeaseMaster> {
    // An inspect of the master's own app asks on its control socket.
    crate::node::register_procview(ep, |name| makepad_remote::discovery::apps().into_iter().filter(|a| a.app == name).max_by_key(|a| a.started_ms).map(|a| a.pid));
    // one link to this master's own router for every call (a link per call left its connection
    // and service threads behind on both ends: 680 threads and the fd limit within minutes)
    let ctl = makepad_remote::link::Client::new(makepad_remote::link::Target::Unix(proto::control_socket()), "devhub-lease");
    let client = move || ctl.clone();
    let c1 = client.clone();
    let ask: Ask = Arc::new(move |node: &str, service: &str, line: &str| {
        let mut out = Vec::new();
        makepad_remote::hub::ask(&c1(), node, service, "", line, &mut |l| {
            out.push(l.to_string());
            true
        })?;
        Ok(out)
    });
    #[cfg(feature = "checkout")]
    // a commit a node's store got from this master is not sent again for a while (a lease's
    // bundle round trip is most of its setup on a warm box)
    #[cfg(feature = "checkout")]
    let ensured: Arc<Mutex<HashMap<(String, String, String), std::time::Instant>>> = Arc::new(Mutex::new(HashMap::new()));
    #[cfg(feature = "checkout")]
    let fill_client = client.clone();
    #[cfg(feature = "checkout")]
    let rev: Option<EnsureRev> = Some(Arc::new(move |node: &str, repo: &str, dir: &Path, pin: &super::RevPin, fresh: bool| {
        // by repo too: a commit sent as the commercial pin is not in the node's makepad store
        let key = (node.to_string(), repo.to_string(), pin.sha.clone());
        if !fresh && ensured.lock().unwrap().get(&key).is_some_and(|t| t.elapsed() < ENSURED_FOR) {
            return Ok(pin.sha.clone());
        }
        let r = crate::sync::ensure_rev(&client(), node, repo, dir, &pin.branch, &pin.sha);
        if r.is_ok() {
            let mut e = ensured.lock().unwrap();
            e.retain(|_, t| t.elapsed() < ENSURED_FOR);
            e.insert(key, std::time::Instant::now());
        }
        r
    }));
    #[cfg(not(feature = "checkout"))]
    let rev: Option<EnsureRev> = None;
    let lm = LeaseMaster::new(machine, proto::home(), ask, publish, Arc::new(proto::wall_ms), rev, false);
    #[cfg(feature = "checkout")]
    let lm = lm.with_fill_objects(Arc::new(move |node: &str, repo: &str, dir: &Path, ids: &[String]| crate::sync::fill_objects(&fill_client(), node, repo, dir, ids)));
    let lm = Arc::new(lm);
    for svc in SERVICES {
        let l = lm.clone();
        ep.register(svc, 1, makepad_remote::lines::service(svc, Arc::new(move |line, out| l.serve(svc, line, out))));
    }
    lm
}

/// The landing train's live view, which its history holds only as entries leave it (none
/// without the orchestrator).
fn live_land() -> Vec<crate::land::Entry> {
    #[cfg(feature = "checkout")]
    return crate::orch::ctx().map(|c| c.store.read(|d| d.land.iter().filter_map(|v| crate::land::Entry::parse(&v.to_json())).collect())).unwrap_or_default();
    #[cfg(not(feature = "checkout"))]
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lease::Kind;
    use std::sync::atomic::{AtomicU64, Ordering};

    thread_local! {
        pub(super) static FAIL_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[test]
    fn queue_stats_keep_late_reports_and_predecessors_outside_the_index_window() {
        let home = std::env::temp_dir().join(format!("devhub-queue-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let log = home.join("leases.jsonl");
        let index = super::super::panel::PastIndex::new(&home);
        let now = 15_000_000;
        let stats = || queue_stats(&home, &index.leases, &[], now).unwrap();
        assert!(stats().starts_with("agent wait (1h): none"), "a fresh hub has no ledger yet");
        std::fs::write(&log, concat!(
            r#"{"id":"a","lane":"chain","cost":"small","asked_ms":1000,"granted_ms":2000,"ended_ms":3000000}"#, "\n",
            r#"{"id":"b","lane":"chain","cost":"medium","asked_ms":1000,"granted_ms":12000000,"ended_ms":12400000,"phases":[{"phase":"queued","start_ms":3000000,"end_ms":12000000}]}"#, "\n",
        )).unwrap();
        let before = stats();
        assert_eq!(before.lines().find(|l| l.starts_with("medium")).unwrap().split_whitespace().collect::<Vec<_>>(),
            ["medium", "0", "0", "9000.0s", "9000.0s", "1"], "subtract the predecessor, even before the agent wait lookback");
        let late = r#"{"id":"c","lane":"late","kind":"test","req":{"holder":"client"},"asked_ms":10000,"granted_ms":20000,"ended_ms":30000,"reported_ms":14000000,"phases":[{"phase":"run","start_ms":20000,"end_ms":30000}]}"#;
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        writeln!(file, "{late}").unwrap();
        let warm = stats();
        assert!(warm.starts_with("agent wait (1h): 1 waits"), "{warm}");
        assert!(warm.starts_with(&super::super::prof::agent(&home, &[], 1, None, now, false).unwrap()), "same headline as the full ledger");
        assert_eq!(warm, queue_stats(&home, &super::super::panel::PastIndex::new(&home).leases, &[], now).unwrap(), "a reopened index");
        drop(file);
        drop(index);
        std::fs::remove_file(home.join("leases.idx")).unwrap();
        assert_eq!(warm, queue_stats(&home, &super::super::panel::PastIndex::new(&home).leases, &[], now).unwrap(), "a rebuilt index");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn queue_stats_counts_each_chain_steps_own_wait() {
        let dir = std::env::temp_dir().join(format!("devhub-queue-stats-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("leases.jsonl");
        let now = 7_200_000;
        let asked = now - 1_200_000;
        let mut sched = Sched::new("", 1);
        let mut step = |lane, class, queued, grant: Option<u64>, end: u64| {
            let mut req = Req::new(lane, Kind::Test);
            req.since_ms = Some(asked);
            let id = sched.request(req, asked + queued);
            let mut lease = sched.get(&id).unwrap().clone();
            lease.cost_class = class;
            lease.granted_ms = grant.map(|ms| asked + ms);
            lease.ended_ms = Some(asked + end);
            lease.state = State::Ended(if grant.is_some() { "released" } else { "stopped" }.into());
            lease.phases.push("queued", asked + queued, asked + grant.unwrap_or(end));
            lease
        };
        let small = CostClass::Small;
        let medium = CostClass::Medium;
        let mut ledger = vec![
            step("prebuild", small, 1_000, None, 46_000),
            step("prebuild", small, 46_000, None, 683_000),
            step("prebuild", small, 1_109_000, Some(1_116_000), 1_136_900),
            step("prebuild", small, 684_000, Some(922_000), 1_109_000),
            step("batch", medium, 0, Some(1_000), 31_000),
            step("batch", medium, 0, Some(400_000), 401_000),
            step("prebuild", small, 1_136_900, Some(1_137_600), 1_162_000),
        ];
        let stats = |ledger: &[Lease], live: &[Lease]| {
            let lines: Vec<_> = ledger.iter().map(Lease::ledger_line).collect();
            std::fs::write(&path, lines.join("\n") + "\n").unwrap();
            let _ = std::fs::remove_file(dir.join("leases.idx"));
            queue_stats(&dir, &super::super::panel::PastIndex::new(&dir).leases, live, now).unwrap()
        };
        fn row<'a>(text: &'a str, class: &str) -> Vec<&'a str> {
            text.lines().map(|l| l.split_whitespace().collect::<Vec<_>>()).find(|r| r.first() == Some(&class)).unwrap()
        }
        let text = stats(&ledger, &[]);
        assert_eq!(row(&text, "small")[4], "922.0s", "the first grant waited through both restarts");
        assert_eq!(row(&text, "small"), ["small", "0", "0", "309.9s", "922.0s", "3"], "waits of 922, 7 and 0.7 seconds");
        assert_eq!(row(&text, "medium")[4], "400.0s", "the batch sibling was already queued when the first lease ended");
        let later = queue_stats(&dir, &super::super::panel::PastIndex::new(&dir).leases, &[], asked + 1_137_000 + 3_600_000).unwrap();
        assert_eq!(row(&later, "small")[4], "0.7s", "the predecessor ended before the reporting hour");

        let mut live = ledger.pop().unwrap();
        live.ended_ms = None;
        live.state = State::Granted;
        live.cost_class = CostClass::Large;
        live.phases.0[0].start += 100; // the gap before re-queue also counts
        assert_eq!(row(&stats(&ledger, &[live]), "large"), ["large", "1", "0", "0.7s", "0.7s", "1"], "live grant after a ledger predecessor");

        let mut ci = step("ci-shards", CostClass::Large, 1_140_000, Some(1_150_000), 1_170_000);
        ci.req.kind = Kind::Ci;
        ci.req.agent = Some("devhub-ci".into());
        ci.req.prio = super::super::sched::DEFAULT_PRIO - 1;
        ledger.push(step("ci-shards", small, 0, Some(1_000), 30_000));
        ledger.push(ci.clone());
        assert_eq!(row(&stats(&ledger, &[]), "large")[4], "1150.0s", "an owed CI shard in the ledger counts from its run's place");
        ci.state = State::Granted;
        ci.ended_ms = None;
        assert_eq!(row(&stats(&ledger, &[ci]), "large"), ["large", "1", "0", "1150.0s", "1150.0s", "1"], "the live owed shard counts from its run's place, just like its ledger row");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `lane quiet` lists a lease past 5x its measure whose agent made no devhub call for 15 min
    /// ([`LeaseMaster::silent_overdue`]): its own ask counts as a call, an `agent-seen` (any devhub
    /// call of its agent's) quiets it, a lease that names no agent has none to be silent.
    #[test]
    fn a_lease_far_over_its_measure_whose_agent_went_silent_is_listed() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-silent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, _node, clock, _recs) = master(&dir);
        m.refresh(&[("box-a".to_string(), "192.0.2.89:8797".to_string()), ("box-b".to_string(), "192.0.2.90:8797".to_string())]);
        let ask = |lane: &str, agent: Option<&str>| {
            let mut r = Req::new(lane, Kind::Test);
            (r.est_min, r.agent, r.node) = (Some(2.0), agent.map(Into::into), Some(if agent.is_some() { "box-a" } else { "box-b" }.to_string()));
            serve(&m, "lease", &r.to_json())
        };
        assert!(ask("waits", Some("AGENT-W")).contains("\"state\":\"granted\""));
        assert!(ask("anon", None).contains("\"state\":\"granted\""));
        let at = |ms: u64| { clock.store(1_000 + ms, Ordering::SeqCst); m.silent_overdue(1_000 + ms) };
        assert_eq!(at(15 * 60_000), Vec::<String>::new(), "past 5x its 2 min, its ask 15 min ago, no more");
        assert_eq!(at(16 * 60_000), ["waits: L1 test@box-a running 16m00s against its declared 2m00s (8x), its agent AGENT-W made no devhub call for 16 min: `devhub cancel L1` frees the box"]);
        // a bucket red left for it since is said in the answer, once (crate::notes)
        crate::notes::leave(&dir, "AGENT-W", "bucket fast FAILED check p").unwrap();
        let said = serve(&m, "agent-seen", "AGENT-W");
        assert!(said.starts_with("{\"say\":\"devhub, for AGENT-W (just now): bucket fast FAILED check p\",\"waiting\":false}\n{}"), "{said}");
        assert_eq!(serve(&m, "agent-seen", "AGENT-W"), "{}");
        assert_eq!(at(30 * 60_000), Vec::<String>::new(), "its agent called at 16 min");
        assert_eq!(at(32 * 60_000).len(), 1);
        assert!(serve(&m, "agent-seen", "no agent").contains("\"err\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agent_whose_running_leases_nothing_of_its_own_waits_on_is_said_once() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-detached-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (mut m, _node, clock, recs) = master(&dir);
        Arc::get_mut(&mut m).unwrap().ensure_rev = Some(Arc::new(|_, _, _, pin, _| Ok(pin.sha.clone())));
        m.refresh(&[("box-a".to_string(), "box-a:8797".to_string()), ("box-b".to_string(), "box-b:8797".to_string())]);
        for (lane, agent, node, kind) in [
            ("wait-a", "AGENT-A", "box-a", Kind::Test),
            ("live-a", "AGENT-A", "box-a", Kind::Long),
            ("wait-b", "AGENT-B", "box-b", Kind::Test),
            ("held-c", "AGENT-C", "box-b", Kind::Test),
            ("own", "devhub-x", "box-b", Kind::Test),
            ("gate", "AGENT-G", "box-b", Kind::Gate),
            ("prebuild-box-a", "AGENT-U", "box-a", Kind::Build),
            ("hub-build-box-b", "AGENT-H", "box-b", Kind::Build),
        ] {
            let mut req = Req::new(lane, kind);
            req.src = super::super::Src::Overlay;
            req.rev = Some(format!("work@{}", "a".repeat(40)));
            req.agent = Some(agent.into());
            req.node = Some(node.to_string());
            req.cores = Some(1.0);
            req.ram_gb = Some(1.0);
            req.est_min = Some(30.0);
            req.live = lane == "live-a";
            // its client holds it, alive (this test): the agent waits on it
            if agent == "AGENT-C" { req.holder = Some(std::process::id()); }
            if agent == "AGENT-H" { req.master = true; req.class = super::super::sched::HUB_BUILD.into(); }
            let answer = serve(&m, "lease", &req.to_json());
            assert!(answer.contains("\"state\":\"granted\""), "{lane}: {answer}");
        }
        let at = |ms: u64| {
            clock.store(1_000 + ms, Ordering::SeqCst);
            m.say_detached(1_000 + ms);
            m.detached(1_000 + ms)
        };
        let warnings = |agent: &str| recs.lock().unwrap().iter().filter(|r| r.sev == Sev::Warn && r.line.starts_with(&format!("{agent}:"))).map(|r| r.line.clone()).collect::<Vec<_>>();
        assert!(at(4 * 60_000 + 59_000).is_empty(), "not yet detached");
        assert!(warnings("AGENT-A").is_empty() && warnings("AGENT-B").is_empty());
        let rows = at(5 * 60_000 + 1_000);
        assert_eq!(rows, [
            "AGENT-A: L1 test@box-a running 5m01s, L2 long@box-a running 5m01s; nothing of AGENT-A's has talked to devhub for 5 min (no job wait, lease client or live call): it will not wake on them, resume it",
            "AGENT-B: L3 test@box-b running 5m01s; nothing of AGENT-B's has talked to devhub for 5 min (no job wait, lease client or live call): it will not wake on them, resume it",
        ]);
        assert_eq!(warnings("AGENT-A"), rows[..1]);
        assert_eq!(warnings("AGENT-B"), rows[1..]);
        assert_eq!(m.detached_said.lock().unwrap().len(), 2, "no warning for excluded leases");
        at(6 * 60_000);
        assert_eq!(serve(&m, "agent-seen", "agent-seen AGENT-A"), "{}");
        let rows = at(7 * 60_000);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].starts_with("AGENT-B: L3 "));
        assert_eq!((warnings("AGENT-A").len(), warnings("AGENT-B").len()), (1, 1));
        let rows = at(11 * 60_000 + 1_000);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].starts_with("AGENT-B:") && rows[1].starts_with("AGENT-A:"), "newest silence last: {rows:?}");
        assert_eq!((warnings("AGENT-A").len(), warnings("AGENT-B").len()), (2, 1));
        at(12 * 60_000);
        assert_eq!((warnings("AGENT-A").len(), warnings("AGENT-B").len()), (2, 1), "said once per silence");
        for id in ["L1", "L2", "L3"] { m.sched.lock().unwrap().release(id, "done", m.now()); }
        assert!(at(13 * 60_000).is_empty());
        assert!(m.detached_said.lock().unwrap().is_empty(), "ended leases leave no warning state");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The master says what is wrong with its own network once, and says it on its line of `devhub
    /// nodes` for as long as it is so. A box's line says what its caps call said.
    #[test]
    fn the_masters_own_network_is_said_once_and_on_its_line() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-network-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, _node, _clock, recs) = master(&dir);
        let warned = |recs: &Mutex<Vec<Record>>| recs.lock().unwrap().iter().filter(|r| r.sev == Sev::Warn && r.line.contains("bound address")).count();
        let line = |m: &Arc<LeaseMaster>| serve(m, "nodes", "nodes master").lines().next().unwrap().to_string();
        m.note_network(None);
        assert!(line(&m).contains("\"network\":\"\"") && warned(&recs) == 0, "nothing to say: {}", line(&m));
        let off = "this Mac's address is not the credential's bound address";
        for _ in 0..3 { m.note_network(Some(off.to_string())); }
        assert_eq!(warned(&recs), 1, "one event, not one per look");
        assert!(line(&m).contains(off), "{}", line(&m));
        m.note_network(None);
        assert!(line(&m).contains("\"network\":\"\""), "{}", line(&m));
        assert_eq!(warned(&recs), 1, "being back asks nothing of anybody");
        assert!(recs.lock().unwrap().last().is_some_and(|r| r.sev == Sev::Info));
        m.note_network(Some(off.to_string()));
        assert_eq!(warned(&recs), 2, "off again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_caps_miss_says_its_error_or_its_hubs_refusal() {
        assert_eq!(caps_miss(&Err("link lost: Host is down".to_string())), "link lost: Host is down");
        assert_eq!(caps_miss(&Ok(vec![r#"{"err":"credential `fleet-mac` has no rights on this hub"}"#.to_string()])), "credential `fleet-mac` has no rights on this hub");
        assert_eq!(caps_miss(&Ok(Vec::new())), "no answer");
        assert_eq!(caps_miss(&Ok(vec!["not json".to_string()])), "a bad answer: not json");
    }

    #[test]
    fn a_lease_that_took_the_disk_ends_with_that_reason() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, _clock, _recs) = master(&dir);
        m.refresh(&[("node-a".to_string(), "192.0.2.89:8797".to_string())]);
        assert!(serve(&m, "lease", &Req::new("big", Kind::Build).to_json()).contains("\"state\":\"granted\""));
        // the node names only what it was beaten for: another lease's id ends nothing
        *node.beat_end.lock().unwrap() = ",\"end\":{\"id\":\"L77\",\"why\":\"x\"}".to_string();
        m.beat_nodes();
        assert!(serve(&m, "beat", "L1").contains("\"state\":\"granted\""));
        *node.beat_end.lock().unwrap() = ",\"end\":{\"id\":\"L1\",\"why\":\"it took the box's disk\"}".to_string();
        m.beat_nodes();
        let end = serve(&m, "beat", "L1");
        assert!(end.contains("\"how\":\"disk\"") && end.contains("it took the box's disk"), "{end}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_memory_end_is_a_verdict_and_measures_only_its_peak() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, _clock, _recs) = master(&dir);
        m.refresh(&[("box-a".to_string(), "192.0.2.89:8797".to_string())]);
        let ask = |class: &str| {
            let mut r = Req::new("big", Kind::Test);
            r.class = class.into();
            serve(&m, "lease", &r.to_json())
        };
        // the node's lease-end answer for a run its memory watch ended: what it held, and why
        let ended = |id: &str| Some(format!("{{\"ended\":\"{id}\",\"killed\":[],\"freed_mb\":0,\"recovered\":null,\"leak\":[],\"peak_ram_gb\":7.5,\"cpu_seconds\":8,\"memory\":\"it outgrew its memory weight\"}}"));
        assert!(ask("memory-run").contains("\"state\":\"granted\""), "the lease is granted");
        // its beats showed it holding more than its end report says: the record keeps the most
        m.sched.lock().unwrap().set_info("L1", r#"{"held_mb":10240}"#, 0);
        *node.end_answer.lock().unwrap() = ended("L1");
        *node.beat_end.lock().unwrap() = ",\"memory\":[{\"id\":\"L77\",\"why\":\"another lease\"}]".to_string();
        m.beat_nodes();
        assert!(serve(&m, "beat", "L1").contains("\"state\":\"granted\""), "an id not beaten here ends nothing");
        *node.beat_end.lock().unwrap() = ",\"memory\":[{\"id\":\"L1\",\"why\":\"it outgrew its memory weight\"}]".to_string();
        m.beat_nodes();
        let end = serve(&m, "beat", "L1");
        assert!(end.contains("\"how\":\"memory\"") && end.contains("it outgrew its memory weight"), "the node's beat ends the lease for memory, with its why: {end}");
        // its holder heard the verdict in the run's log and released before the node's beat came
        node.beat_end.lock().unwrap().clear();
        assert!(ask("raced-run").contains("\"state\":\"granted\""), "the second lease is granted");
        *node.end_answer.lock().unwrap() = ended("L2");
        serve(&m, "release", "L2 released exit=137");
        let end = serve(&m, "beat", "L2");
        assert!(end.contains("\"how\":\"memory\"") && end.contains("it outgrew its memory weight"), "a release before the node's beat is a memory end too: {end}");
        // a run said stalled and then released (by hand, or by its holder) measures nothing of
        // its class: a hung CI shard released by hand took its class from 10 to 64 min (11-21)
        *node.end_answer.lock().unwrap() = None;
        assert!(ask("stalled-run").contains("\"state\":\"granted\""), "the third lease is granted");
        m.sched.lock().unwrap().set_info("L3", r#"{"idle_s":600}"#, 0);
        let now = m.now();
        m.sched.lock().unwrap().tick(now);
        assert!(m.sched.lock().unwrap().is_stalled("L3"), "every process idle 10 min: said stalled");
        serve(&m, "release", "L3 released");
        let costs = std::fs::read_to_string(dir.join("costs.jsonl")).unwrap();
        assert!(costs.lines().any(|l| l.contains("\"lease\":\"L3\"") && l.contains("\"unmeasured\":\"it ended while said stalled\"")), "{costs}");
        assert_eq!(costs.lines().filter(|l| l.contains("\"how\":\"memory\"")).count(), 2, "both ends are recorded as memory ends: {costs}");
        assert!(costs.lines().all(|l| l.contains("\"os\":\"linux\"")), "each record says its box's OS family: {costs}");
        let peak = |id: &str| costs.lines().find(|l| l.contains(&format!("\"lease\":\"{id}\""))).and_then(|l| l.split("\"peak_ram_gb\":").nth(1)).and_then(|r| r.split(',').next()).unwrap_or("").to_string();
        assert_eq!((peak("L1"), peak("L2")), ("10".to_string(), "7.5".to_string()), "the most its beats or its end report held: {costs}");
        // a cancelled run beside them still measures nothing; a box's family weighs on its own
        // peaks once it has any, every box's (a record from before, saying no family) until then
        let mut file = std::fs::OpenOptions::new().append(true).open(dir.join("costs.jsonl")).unwrap();
        std::io::Write::write_all(&mut file, b"{\"class\":\"cancelled-run\",\"kind\":\"test\",\"node\":\"box-a\",\"wall_ms\":1000,\"run_ms\":900,\"cpu_seconds\":8,\"peak_ram_gb\":7.5,\"how\":\"cancelled\"}\n").unwrap();
        // a script's memory end measures nothing (a lane's, a tests bucket's): its class is a
        // script's name, what ran away in it one of the things it runs
        std::io::Write::write_all(&mut file, b"{\"class\":\"test bash run.sh @lane\",\"kind\":\"test\",\"node\":\"box-a\",\"os\":\"linux\",\"lane\":\"lane\",\"wall_ms\":1000,\"peak_ram_gb\":49.9,\"how\":\"memory\"}\n").unwrap();
        std::io::Write::write_all(&mut file, b"{\"class\":\"test bash land_gate.sh testrun @landq-tests\",\"kind\":\"test\",\"node\":\"box-a\",\"os\":\"linux\",\"lane\":\"landq-tests\",\"wall_ms\":1000,\"peak_ram_gb\":45.0,\"how\":\"memory\"}\n").unwrap();
        std::io::Write::write_all(&mut file, b"{\"class\":\"test bash land_gate.sh testrun @landq-bisect\",\"kind\":\"test\",\"node\":\"box-a\",\"os\":\"linux\",\"lane\":\"landq-bisect\",\"wall_ms\":1000,\"peak_ram_gb\":18.7,\"how\":\"memory\"}\n").unwrap();
        std::io::Write::write_all(&mut file, b"{\"class\":\"gate bash land_gate.sh fast\",\"kind\":\"gate\",\"node\":\"box-a\",\"os\":\"linux\",\"lane\":\"landq-fast\",\"wall_ms\":1000,\"peak_ram_gb\":45.0,\"how\":\"memory\"}\n").unwrap();
        // nor a live session's: it ran away in that session, after its edits; a fresh session is
        // weighed as its class's sessions that ended were
        std::io::Write::write_all(&mut file, b"{\"class\":\"live:test:cad:lib?a_case\",\"kind\":\"test\",\"node\":\"box-a\",\"os\":\"linux\",\"lane\":\"cad\",\"wall_ms\":600000,\"peak_ram_gb\":1.0,\"how\":\"released\"}\n").unwrap();
        std::io::Write::write_all(&mut file, b"{\"class\":\"live:test:cad:lib?a_case\",\"kind\":\"test\",\"node\":\"box-a\",\"os\":\"linux\",\"lane\":\"cad\",\"wall_ms\":1325529,\"peak_ram_gb\":44.6,\"how\":\"memory\"}\n").unwrap();
        // and a released run whose last run did not end by itself measures nothing either
        std::io::Write::write_all(&mut file, b"{\"class\":\"crashed-run\",\"kind\":\"test\",\"node\":\"box-a\",\"wall_ms\":1000,\"run_ms\":900,\"cpu_seconds\":8,\"peak_ram_gb\":7.5,\"how\":\"released\",\"unmeasured\":\"L9 run 1 ended without its summary: killed by signal 9 (SIGKILL)\"}\n").unwrap();
        std::io::Write::write_all(&mut file, b"{\"class\":\"family-run\",\"kind\":\"test\",\"node\":\"box-b\",\"wall_ms\":1000,\"peak_ram_gb\":7.5,\"how\":\"released\"}\n").unwrap();
        let mut req = Req::new("big", Kind::Test);
        req.class = "family-run".into();
        m.refresh_costs();
        assert_eq!(m.sched.lock().unwrap().measured_ram(&req, Some("box-a"), None), Some(9.0), "no Linux peaks yet: every box's");
        std::io::Write::write_all(&mut file, b"{\"class\":\"family-run\",\"kind\":\"test\",\"node\":\"box-c\",\"os\":\"linux\",\"wall_ms\":1000,\"peak_ram_gb\":2.0,\"how\":\"released\"}\n").unwrap();
        m.refresh_costs();
        assert_eq!(m.sched.lock().unwrap().measured_ram(&req, Some("box-a"), None), Some(2.4), "Linux boxes' own peak and a fifth");
        assert_eq!(m.sched.lock().unwrap().measured_ram(&req, None, None), Some(9.0), "no box: every box's");
        // a live session weighs its own lane's runs of the class
        std::io::Write::write_all(&mut file, b"{\"class\":\"family-run\",\"kind\":\"test\",\"node\":\"box-c\",\"os\":\"linux\",\"lane\":\"wow\",\"wall_ms\":1000,\"peak_ram_gb\":1.0,\"how\":\"released\"}\n").unwrap();
        m.refresh_costs();
        let mut live = Req::new("wow", Kind::Test);
        (live.class, live.live) = ("family-run".into(), true);
        assert_eq!(m.sched.lock().unwrap().measured_ram(&live, Some("box-a"), None), Some(1.2), "its lane's own peak and a fifth");
        assert_eq!(m.sched.lock().unwrap().measured_ram(&req, Some("box-a"), None), Some(2.4), "a run of another lane: the family's");
        // a run weighs the runs that started as it starts there, warm or cold (a JIT built in its
        // lease is a cold start), and all of them where it is not known; a lane's overlay run its
        // own lane's first, as a live session does
        for rec in [
            r#""lane":"wow","warm":true,"wall_ms":1000,"peak_ram_gb":0.5"#,
            r#""lane":"other","warm":true,"wall_ms":1000,"peak_ram_gb":2.0"#,
            r#""lane":"other","warm":false,"wall_ms":1000,"peak_ram_gb":4.0"#,
            r#""lane":"other","warm":true,"wall_ms":90000,"jit_ms":60000,"peak_ram_gb":8.0"#,
            r#""lane":"other","wall_ms":1000,"peak_ram_gb":16.0"#,
        ] {
            std::io::Write::write_all(&mut file, format!("{{\"class\":\"family-run\",\"kind\":\"test\",\"node\":\"box-c\",\"os\":\"linux\",{rec},\"how\":\"released\"}}\n").as_bytes()).unwrap();
        }
        m.refresh_costs();
        let overlay = |lane: &str| { let mut r = Req::new(lane, Kind::Test); (r.class, r.src) = ("family-run".into(), crate::lease::Src::Overlay); r };
        let (wow, new) = (overlay("wow"), overlay("new"));
        let s = m.sched.lock().unwrap();
        assert_eq!(s.measured_ram(&req, Some("box-a"), Some(true)), Some(2.4), "a warm start: its family's warm runs");
        assert_eq!(s.measured_ram(&req, Some("box-a"), Some(false)), Some(9.6), "a cold start: its family's cold runs, the one whose lease built its JIT among them");
        assert_eq!(s.measured_ram(&req, Some("box-a"), None), Some(19.2), "a start not known: all its family's runs");
        assert_eq!(s.measured_ram(&wow, Some("box-a"), Some(true)), Some(0.6), "a lane's overlay run: its own lane's warm runs");
        assert_eq!(s.measured_ram(&wow, Some("box-a"), Some(false)), Some(9.6), "its lane has no cold run: its family's");
        assert_eq!(s.measured_ram(&new, Some("box-a"), Some(true)), Some(2.4), "a lane with no run: its family's");
        drop(s);
        // a lease's JIT build measures such builds' RAM, however its lease ended
        std::io::Write::write_all(&mut file, b"{\"class\":\"built-run\",\"kind\":\"test\",\"node\":\"box-c\",\"os\":\"linux\",\"wall_ms\":1000,\"jit_peak_gb\":5.0,\"peak_ram_gb\":6.0,\"how\":\"cancelled\"}\n").unwrap();
        m.refresh_costs();
        assert_eq!(m.sched.lock().unwrap().jit_build_ram("box-a"), Some(6.0), "its peak and a fifth");
        m.refresh_costs();
        let s = m.sched.lock().unwrap();
        // (memory-run's beats showed 10 GB held: its next run is weighed from that)
        for (class, gb) in [("memory-run", 12.0), ("raced-run", 9.0)] {
            let mut req = Req::new("big", Kind::Test);
            req.class = class.into();
            assert_eq!(s.measured_ram(&req, None, None), Some(gb), "{class}: a memory end measures its class's peak (and a fifth)");
            assert_eq!(s.class_median(class, "test"), None, "{class}: its cut wall is no measure");
            assert_eq!(s.class_run_median(class, "test"), None, "{class}: its cut run is no measure");
        }
        let mut req = Req::new("big", Kind::Test);
        req.class = "cancelled-run".into();
        assert_eq!(s.measured_ram(&req, None, None), None, "a cancelled run still gives no peak");
        req.class = "crashed-run".into();
        assert_eq!(s.measured_ram(&req, None, None), None, "a crashed run gives no peak");
        for (class, lane, kind) in [
            ("test bash run.sh @lane", "big", Kind::Test),
            ("test bash land_gate.sh testrun @landq-tests", "big", Kind::Test),
            ("test bash land_gate.sh testrun @landq-bisect", "landq-bisect", Kind::Test),
            ("gate bash land_gate.sh fast", "landq-fast", Kind::Gate),
        ] {
            let mut req = Req::new(lane, kind);
            req.class = class.into();
            assert_eq!(s.measured_ram(&req, Some("box-a"), None), None, "{class}: a script's memory end gives no peak");
        }
        let mut session = Req::new("cad", Kind::Test);
        (session.class, session.live) = ("live:test:cad:lib?a_case".into(), true);
        assert_eq!(s.measured_ram(&session, Some("box-a"), None), Some(1.2), "a live session's memory end gives no peak: its ended session's 1.0 GB and a fifth");
        assert_eq!(s.class_median("crashed-run", "test"), None, "a crashed run's wall is no measure");
        assert_eq!(s.measured_cores(&req), None, "a crashed run's cores are no measure");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn desk_links_list_the_listening_endpoints() {
        let view = |name: &str, addr: &str, up: bool, desk: Option<(bool, u16)>| NodeView {
            name: name.into(),
            addr: addr.into(),
            up,
            dev: false,
            dev_set: false,
            caps: Some(Caps { desk_link: desk.map(|(on, port)| crate::embed::DeskLinkState { on, port, note: String::new() }), ..Default::default() }),
            unheard: None,
            leases: 0,
            waiting: 0,
            draining: false,
            unheard_yet: false,
            hold: None,
            updating: None,
            update_waits: None,
            update_pin: None,
            timed: None,
            latency: String::new(),
            live_over: None,
            whole: None,
            past_grant: None,
            settling: None,
            link: None,
            resting: None,
        };
        let nodes = [view("headset", "192.0.2.85:8788", true, Some((true, 8790))), view("phone", "192.0.2.50", true, Some((true, 0))), view("off", "192.0.2.51", true, Some((false, 8790))), view("gone", "192.0.2.52", false, Some((true, 8790))), view("node-a", "192.0.2.89", true, None)];
        assert_eq!(desk_links(&nodes), "headset 192.0.2.85:8790\n");
    }

    /// A node that answers the node services and remembers what it was asked.
    #[derive(Default)]
    struct FakeNode {
        calls: Mutex<Vec<(String, String, String)>>,
        known: Mutex<Vec<String>>,
            /// its hub is gone (restarting): every call fails as a lost link
        gone: std::sync::atomic::AtomicBool,
        paused: std::sync::atomic::AtomicBool,
        breaks: Mutex<Vec<String>>,
        end_answer: Mutex<Option<String>>,
        inspect_gate: Mutex<Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>>,
        why_gates: Mutex<std::collections::VecDeque<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>>,
        /// the outage its WM recorded: in its next caps answer only
        trouble: Mutex<String>,
        /// its CPU use in its caps answers (None: not measured)
        cpu: Mutex<Option<f64>>,
        /// this box refuses a gui lease's start: its display went
        no_gui: Mutex<String>,
        /// this box has no room for a start this moment
        full: Mutex<String>,
        /// an apply runs there: its caps say so (`seen`), and a timed start is refused
        apply: std::sync::atomic::AtomicBool,
        apply_seen: std::sync::atomic::AtomicBool,
        /// its load measured after a lease's teardown, in its lease-end answers
        end_load: Mutex<Option<(f64, f64)>>,
        /// what its lease-beat answers add (`,"end":{..}`: its look found a lease to end)
        beat_end: Mutex<String>,
        /// the JIT pids its lease-jits names
        jits: Mutex<Vec<u64>>,
        /// what its `lease-weight <id> idle` answers add (`,"call":{..}`: the call it metered)
        call_answer: Mutex<String>,
        /// a lease's failed run 1, its log: `lease-failed` names it and `lease-log` reads it in
        /// the hub's chunks; None: a hub from before `lease-failed`
        failed_run: Mutex<Option<Vec<u8>>>,
        /// the files a lease's tests kept in its artifacts folder (`get-ls`/`get-read` of
        /// `target/makepad_test/<id>`): its name there and its bytes
        artifacts: Mutex<Vec<(String, Vec<u8>)>>,
        kept: Mutex<Vec<(String, Vec<u8>)>>,
        read_error: Mutex<Option<(String, String)>>,
        read_gate: Mutex<Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>>,
        /// the cause its JITs' captures find (empty: a main thread that waits)
        capture_cause: Mutex<String>,
        wm_drain: Mutex<String>,
}

    struct ClearGate<'a> {
        node: &'a FakeNode,
        m: &'a LeaseMaster,
        id: &'a str,
    }

    impl Drop for ClearGate<'_> {
        fn drop(&mut self) {
            let undispatched = self.m.sched.lock().map_or(true, |s| s.has_queued_end(self.id));
            // A timed-out cancel can still have a worker on its way to get-read.
            if std::thread::panicking() || undispatched {
                let _ = self.node.read_gate.lock().unwrap_or_else(|e| e.into_inner()).take();
            }
        }
    }

    impl FakeNode {
        fn answer(&self, node: &str, service: &str, line: &str) -> Result<Vec<String>, String> {
            self.calls.lock().unwrap().push((node.to_string(), service.to_string(), line.to_string()));
            if self.gone.load(Ordering::SeqCst) {
                return Err(format!("link lost: cannot reach fleet hub `{node}` at 192.0.2.89:8797: Connection refused (os error 111)"));
            }
            if let Some(rest) = line.strip_prefix("get-ls ").filter(|_| service == "get-ls") {
                let id = rest.split_whitespace().nth(1).unwrap();
                let rel = rest.split_whitespace().nth(2).unwrap();
                let (base, files) = if rel == "tmp/keep" {
                    ("keep", self.kept.lock().unwrap())
                } else {
                    assert_eq!(rel, format!("target/makepad_test/{id}"));
                    (id, self.artifacts.lock().unwrap())
                };
                return Ok(files.iter().map(|(p, b)| format!("{{\"p\":{},\"n\":{},\"r\":{}}}", json_str(&format!("{base}/{p}")), b.len(), json_str(&format!("{rel}/{p}")))).collect());
            }
            if service == "get-read" {
                let mut words = line.splitn(5, ' ').skip(3);
                let off = words.next().unwrap().parse::<usize>().unwrap();
                let r = words.next().unwrap();
                if let Some((enter, go)) = self.read_gate.lock().unwrap().take() {
                    enter.send(()).unwrap();
                    go.recv().unwrap();
                }
                if let Some((_, e)) = self.read_error.lock().unwrap().as_ref().filter(|(p, _)| p == r) {
                    return Ok(vec![e.clone()]);
                }
                let (files, name) = match r.strip_prefix("tmp/keep/") {
                    Some(p) => (self.kept.lock().unwrap(), p),
                    None => (self.artifacts.lock().unwrap(), r.splitn(4, '/').nth(3).unwrap()),
                };
                let bytes = &files.iter().find(|(p, _)| p == name).unwrap().1;
                let end = (off + (256 << 10)).min(bytes.len());
                return Ok(vec![format!("{{\"data\":\"{}\",\"eof\":{}}}", makepad_network::digest::base64_encode(&bytes[off..end]), end == bytes.len())]);
            }
            let caps = super::super::Caps { features: super::super::FEATURES.iter().map(|&f| f.into()).collect(), node: node.into(), arch: "x86_64".into(), os: "linux".into(), cores: 16, ram_gb: 64.0, ram_avail_gb: 50.0, disk_free_gb: 300.0, disk_total_gb: 1000.0, disk_floor_gb: 25.0, timed: true, display: Some("wm:makepad-wm-0".into()), ..Default::default() };
            Ok(vec![match service {
                "caps" => {
                    let applying = self.apply.load(Ordering::SeqCst);
                    self.apply_seen.store(applying, Ordering::SeqCst);
                    super::super::Caps { wm_drain: self.wm_drain.lock().unwrap().clone(), trouble: std::mem::take(&mut *self.trouble.lock().unwrap()), cpu_pct: *self.cpu.lock().unwrap(), applying, ..caps }.to_json()
                }
                "ps" => return Ok(vec![r#"{"pid":42,"app":"foo"}"#.into(), r#"{"pid":43,"app":"native"}"#.into()]),
                "lease-weight" if line.ends_with(" idle") => format!("{{\"weight\":1,\"scopes\":1{}}}", self.call_answer.lock().unwrap()),
                "lease-weight" => "{\"weight\":1,\"scopes\":1}".into(),
                "lease-failed" => match self.failed_run.lock().unwrap().as_ref() {
                    Some(log) => format!("{{\"runs\":[{{\"n\":1,\"exit\":101,\"bytes\":{}}}]}}", log.len()),
                    None => return Err(format!("no service {service}")),
                },
                "lease-log" => {
                    let log = self.failed_run.lock().unwrap().clone().unwrap_or_default();
                    let off: usize = line.split_whitespace().nth(3).unwrap().parse().unwrap();
                    let chunk = &log[off.min(log.len())..(off + super::super::exec::LOG_CHUNK).min(log.len())];
                    format!("{{\"data\":\"{}\",\"off\":{},\"exit\":101}}", makepad_network::digest::base64_encode(chunk), off + chunk.len())
                }
                "policy" => "{\"dev\":\"on\"}".into(),
                "lease-start" if *self.no_gui.lock().unwrap() == node => "{\"err\":\"lease-start L1: gui=1: caps has no live WM display\"}".to_string(),
                "lease-start" if *self.full.lock().unwrap() == node => format!("{{\"err\":\"lease-start L1: {}less than 984 MiB available\"}}", super::super::runner::BUSY),
                "lease-start" if self.apply.load(Ordering::SeqCst) && line.contains("\"kind\":\"timed\"") => {
                    format!("{{\"err\":\"the deployment of {node} moves and builds: {}\"}}", super::super::TIMED_AFTER)
                }
                "lease-start" => {
                    let id = line.split("\"id\":\"").nth(1).unwrap().split('"').next().unwrap().to_string();
                    self.known.lock().unwrap().push(id.clone());
                    format!("{{\"ok\":1,\"work\":\"/home/me/devhub/lane/x/src\",\"target\":\"/t\",\"tmp\":\"/tmp/{id}\",\"env\":{{\"CARGO_INCREMENTAL\":\"0\"}}}}")
                }
                "lease-beat" => {
                    let known = self.known.lock().unwrap();
                    let (k, u): (Vec<&str>, Vec<&str>) = line.split_whitespace().skip(1).partition(|i| known.iter().any(|x| x == i));
                    format!("{{\"live\":[{}],\"unknown\":[{}]{}}}", k.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(","), u.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(","), self.beat_end.lock().unwrap().as_str())
                }
                "lease-end" => {
                    let _ = self.read_gate.lock().unwrap().take();
                    if let Some(answer) = self.end_answer.lock().unwrap().clone() { return Ok(vec![answer]); }
                    let id = line.split_whitespace().nth(1).unwrap();
                    if let Some(extra) = line.splitn(4, ' ').nth(3) {
                        let v = makepad_strict_json::parse(extra.as_bytes()).unwrap();
                        let none = makepad_strict_json::parse(b"{\"pid\":42}").unwrap();
                        let i = v.get("inspect").unwrap_or(&none);
                        assert_eq!(i.get("pid").and_then(|p| p.as_u64()), Some(42));
                        for cmd in super::super::exec::inspect_commands(&strs(i.get("breaks")), &strs(i.get("probes")), i.get("paused").and_then(|p| p.as_bool()).unwrap_or(false)) {
                            if cmd == "resume" { self.paused.store(false, Ordering::SeqCst); }
                            if let Some(id) = cmd.strip_prefix("rm ") { self.breaks.lock().unwrap().retain(|b| b != id); }
                        }
                    }
                    self.known.lock().unwrap().retain(|k| k != id);
                    let load = self.end_load.lock().unwrap().map_or(String::new(), |(cpu, avail)| format!(",\"load\":{{\"cpu_pct\":{cpu},\"ram_avail_gb\":{avail}}}"));
                    format!("{{\"ended\":{},\"killed\":[],\"freed_mb\":0,\"recovered\":null,\"leak\":[]{load}}}", json_str(id))
                }
                "lease-jits" => format!("{{\"pids\":{:?}}}", self.jits.lock().unwrap()),
                "lease-why" => {
                    let gate = self.why_gates.lock().unwrap().pop_front();
                    if let Some((entered, resume)) = gate {
                        entered.send(()).unwrap();
                        resume.recv().unwrap();
                    }
                    r#"{"text":"pid 7: sleep 3600\n  1x sleep S hrtimer_nanosleep\nrun 3: still running\nrunning for over a minute: b::slow\ncheck_targets: ok\n","stuck":{"chain":"sh > bash land_gate.sh full-a > sleep 3600","pid":7,"s":590},"step":"STEP fuzz 47 s [1-2]"}"#.into()
                }
                "procview" if line == "procview 43" => return Ok(vec!["pid 43".into(), "  1x worker S futex_wait".into()]),
                "cmd" if node.ends_with(":43") => {
                    let cmd = makepad_strict_json::parse(line.as_bytes()).ok();
                    let verb = cmd.as_ref().and_then(|v| v.get("cmd")).and_then(|s| s.as_str()).unwrap_or(line);
                    err(&format!("unknown command `{verb}`: the commands are help, quit"))
                }
                "cmd" if line.starts_with("{\"cmd\":\"capture\"") => {
                    let cause = self.capture_cause.lock().unwrap().clone();
                    format!("{{\"cause\":{},\"path\":\"/c/a.txt\"}}", json_str(if cause.is_empty() { "blocked: main waits" } else { &cause }))
                }
                "cmd" if line.starts_with("{\"cmd\":\"stacks\"") => "{\"threads\":[\"main (T1)\"],\"state\":\"S\",\"frames\":[{\"fn\":\"std::sys::os::futex_wait\"}]}".into(),
                "cmd" => {
                    assert!(node.ends_with(":42"), "command must use the resolved instance");
                    if let Some((entered, resume)) = self.inspect_gate.lock().unwrap().take() {
                        entered.send(()).unwrap();
                        resume.recv().unwrap();
                    }
                    if line == "pause" { self.paused.store(true, Ordering::SeqCst); }
                    if line.starts_with("break set") { self.breaks.lock().unwrap().push("G1".into()); }
                    "{\"id\":\"G1\",\"ok\":true}".into()
                },
                _ => return Err(format!("no service {service}")),
            }])
        }
    }

    fn master(dir: &Path) -> (Arc<LeaseMaster>, Arc<FakeNode>, Arc<AtomicU64>, Arc<Mutex<Vec<Record>>>) {
        master_at(dir, 1_000)
    }

    impl LeaseMaster {
        #[cfg(all(unix, feature = "checkout"))]
        pub(crate) fn with_test_node_and_clock(dir: &Path) -> (Arc<Self>, Arc<AtomicU64>) {
            let (m, _, clock, _) = master(dir);
            m.refresh(&[("node-a".into(), "192.0.2.1".into())]);
            (m, clock)
        }

        pub(crate) fn is_locally_held(&self, id: &str) -> bool {
            self.sched.lock().unwrap().is_locally_held(id)
        }
    }

    /// A master whose clock starts at `start`.
    fn master_at(dir: &Path, start: u64) -> (Arc<LeaseMaster>, Arc<FakeNode>, Arc<AtomicU64>, Arc<Mutex<Vec<Record>>>) {
        let node = Arc::new(FakeNode::default());
        let clock = Arc::new(AtomicU64::new(start));
        let recs = Arc::new(Mutex::new(Vec::new()));
        let (n, c, r) = (node.clone(), clock.clone(), recs.clone());
        let m = Arc::new(LeaseMaster::new(
            "mac",
            dir.to_path_buf(),
            Arc::new(move |a: &str, b: &str, l: &str| n.answer(a, b, l)),
            Arc::new(move |rec| r.lock().unwrap().push(rec)),
            Arc::new(move || c.load(Ordering::SeqCst)),
            None,
            true,
        ));
        (m, node, clock, recs)
    }

    fn serve(m: &Arc<LeaseMaster>, svc: &str, line: &str) -> String {
        let mut out = Vec::new();
        m.serve(svc, line, &mut out);
        out.join("\n")
    }

    struct CheckpointHome(PathBuf);

    impl CheckpointHome {
        fn new(case: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("devhub-checkpoint-{case}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn append(&self, file: &str, bytes: &[u8]) {
            std::fs::OpenOptions::new().create(true).append(true).open(self.0.join(file)).unwrap().write_all(bytes).unwrap();
        }

        fn checkpoint(&self) -> (FileAnchor, costs::CostSnap) {
            costs::load_costs_snap(&self.0.join(COSTS_SNAP_FILE), &mut File::open(self.0.join("costs.jsonl")).unwrap()).unwrap().unwrap()
        }
    }

    impl Drop for CheckpointHome {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    const COST_ROW: &[u8] = b"{\"class\":\"sample\",\"kind\":\"test\",\"wall_ms\":50}\n";

    #[test]
    fn costs_snap_round_trip_matches_cold_parse_across_all_24_maps() {
        let home = CheckpointHome::new("maps");
        let rows = [
            r#"{"class":"check:pkg +2","kind":"build","lane":"lane","node":"a","cost":"small","wall_ms":90,"run_ms":80,"cpu_seconds":2,"peak_ram_gb":2.5,"peak_cores":5.25,"told_cores":1,"warm":true,"os":"linux","disk_grew_gb":1.5}"#,
            r#"{"class":"native:pkg","kind":"test","lane":"lane","node":"a","cost":"medium","wall_ms":90,"run_ms":80,"build_ms":20,"build_pkg":"pkg","build_warm":false}"#,
            r#"{"class":"pkg +jit-build","kind":"build","lane":"lane","node":"a","cost":"large","os":"linux","jit_ms":90000,"wall_ms":100000,"cpu_seconds":400,"tree_lane":"lane","tree_rev":"rev","warm":false,"peak_ram_gb":1.25}"#,
            r#"{"class":"sample","kind":"screen","how":"call","peak_cores":1.75,"launch":true}"#,
        ];
        let mut expected = Sched::new("", 1);
        let mut records = CostRecords::default();
        for row in rows {
            records.push(&makepad_strict_json::parse(row.as_bytes()).unwrap());
        }
        records.apply(&mut expected);
        let expected = expected.clone_costs();
        macro_rules! check_populated {
            ($($field:ident: $key:ty => $val:ty, $read:ident($($arg:expr),*);)*) => {
                $(assert!(!expected.$field.is_empty(), "fixture must exercise {}", stringify!($field));)*
            };
        }
        costs::cost_sections!(check_populated);
        let history = rows.join("\n") + "\n";
        home.append("costs.jsonl", history.as_bytes());
        let cold = master(&home.0).0;
        cold.refresh_costs();
        assert_eq!(cold.sched.lock().unwrap().clone_costs(), expected, "streamed ledger");
        let (anchor, snap) = home.checkpoint();
        assert_eq!(anchor.offset, history.len() as u64);
        assert_eq!(snap, expected, "on-disk representation");
        let warm = master(&home.0).0;
        warm.refresh_costs();
        assert_eq!(warm.sched.lock().unwrap().clone_costs(), expected, "restart");
    }

    #[test]
    fn costs_snap_crash_between_append_and_checkpoint_tails_missing_lines() {
        let home = CheckpointHome::new("crash");
        home.append("costs.jsonl", COST_ROW);
        let first = master(&home.0).0;
        // A sample supplied before first refresh distinguishes restoration from a full ledger scan.
        first.sched.lock().unwrap().record_run("seed", "test", 17);
        first.refresh_costs();
        let (anchor, mut expected) = home.checkpoint();
        home.append("costs.jsonl", COST_ROW);
        let restarted = master(&home.0).0;
        restarted.refresh_costs();
        restarted.refresh_costs();
        let mut s = Sched::new("", 1);
        s.install_cost_snap(expected);
        CostRecords::apply_line(&makepad_strict_json::parse(COST_ROW).unwrap(), &mut s);
        expected = s.clone_costs();
        assert_eq!(restarted.sched.lock().unwrap().clone_costs(), expected, "replays tail exactly once");
        assert_eq!(home.checkpoint().0, anchor, "small tail leaves checkpoint in place");
    }

    #[test]
    fn costs_snap_corrupt_truncated_and_wrong_version_rebuild_cleanly() {
        let home = CheckpointHome::new("corrupt");
        home.append("costs.jsonl", COST_ROW);
        master(&home.0).0.refresh_costs();
        let (anchor, expected) = home.checkpoint();
        let path = home.0.join(COSTS_SNAP_FILE);
        let original = std::fs::read(&path).unwrap();
        let mut hash = original.clone();
        *hash.last_mut().unwrap() ^= 1;
        let mut version = original.clone();
        version[8] = 2;
        let mut trailing = original[120..].to_vec();
        trailing.push(0);
        for (body_only, bad) in [
            (false, hash), (false, version), (false, original[..119].to_vec()), (false, vec![]),
            (true, trailing), (true, u32::MAX.to_le_bytes().to_vec()),
        ] {
            if body_only {
                // Correct checksum, invalid body: exercise decoding independently of the hash.
                costs::write_costs_snap(&path, anchor, &bad).unwrap();
            } else {
                std::fs::write(&path, bad).unwrap();
            }
            let (m, _, _, events) = master(&home.0);
            m.refresh_costs();
            assert_eq!(m.sched.lock().unwrap().clone_costs(), expected);
            assert_eq!(home.checkpoint(), (anchor, m.sched.lock().unwrap().clone_costs()));
            assert!(events.lock().unwrap().iter().any(|r| r.sev == Sev::Warn && r.line.contains(COSTS_SNAP_FILE)));
        }
    }

    #[test]
    fn costs_snap_rebuilds_when_ledger_shrank_or_changed_under_it() {
        let home = CheckpointHome::new("replacement");
        let path = home.0.join("costs.jsonl");
        home.append("costs.jsonl", COST_ROW);
        let m = master(&home.0).0;
        m.refresh_costs();
        let changed = br#"{"class":"other1","kind":"test","wall_ms":80}
"#;
        assert_eq!(changed.len(), COST_ROW.len());
        std::fs::write(home.0.join("replacement"), changed).unwrap();
        std::fs::rename(home.0.join("replacement"), &path).unwrap();
        // A fresh process detects replacement by content, even at the same ledger length.
        let restarted = master(&home.0).0;
        restarted.refresh_costs();
        let expected = restarted.sched.lock().unwrap().clone_costs();
        assert_eq!(expected.walls.len(), 1);
        assert_eq!(expected.walls[&("other1".into(), "test".into())][0], 80);
        #[cfg(unix)]
        {
            m.refresh_costs();
            assert_eq!(m.sched.lock().unwrap().clone_costs(), expected, "running reader notices inode change");
        }
        std::fs::write(&path, b"").unwrap();
        restarted.refresh_costs();
        assert!(!restarted.sched.lock().unwrap().has_any_costs());
        assert!(!home.0.join(COSTS_SNAP_FILE).exists());
        home.append("costs.jsonl", COST_ROW);
        restarted.refresh_costs();
        assert_eq!(restarted.sched.lock().unwrap().clone_costs().walls.len(), 1);
    }

    #[test]
    fn costs_snap_partial_trailing_line_is_not_committed_until_newline() {
        let home = CheckpointHome::new("partial");
        home.append("costs.jsonl", COST_ROW);
        home.append("costs.jsonl", &COST_ROW[..COST_ROW.len() - 1]);
        let m = master(&home.0).0;
        m.refresh_costs();
        assert_eq!(home.checkpoint().0.offset, COST_ROW.len() as u64);
        let m = master(&home.0).0;
        m.refresh_costs();
        assert_eq!(m.costs.lock().unwrap().offset, COST_ROW.len() as u64);
        home.append("costs.jsonl", b"\n");
        m.refresh_costs();
        assert_eq!(m.costs.lock().unwrap().offset, 2 * COST_ROW.len() as u64);
        assert_eq!(m.sched.lock().unwrap().clone_costs().walls[&("sample".into(), "test".into())].len(), 2);
    }

    #[test]
    fn costs_snap_periodic_recheckpoint_advances_offset_at_threshold() {
        let home = CheckpointHome::new("threshold");
        home.append("costs.jsonl", COST_ROW);
        let mut m = master(&home.0).0;
        let row = COST_ROW.len() as u64;
        Arc::get_mut(&mut m).unwrap().costs_checkpoint_delta = 2 * row;
        m.refresh_costs();
        for expected in [row, 3 * row] {
            home.append("costs.jsonl", COST_ROW);
            m.refresh_costs();
            assert_eq!(home.checkpoint().0.offset, expected);
            assert_eq!(m.costs.lock().unwrap().snap_offset, expected);
        }
        assert_eq!(home.checkpoint().1, m.sched.lock().unwrap().clone_costs());
    }

    #[test]
    fn next_id_uses_checkpoint_tails_delta_and_recovers_on_corrupt_or_shrink() {
        let home = CheckpointHome::new("ids");
        let path = home.0.join(NEXT_ID_SNAP_FILE);
        let ledger = home.0.join("leases.jsonl");
        let first = b"{\"id\":\"L9\"}\n{\"id\":\"L2\"}\n";
        assert_eq!(next_id(&home.0), 1);
        home.append("leases.jsonl", first);
        home.append("leases.jsonl", b"{\"id\":\"L31\"}");
        assert_eq!(next_id(&home.0), 10);
        let read = || costs::load_next_id_snap(&path, &mut File::open(&ledger).unwrap()).unwrap().unwrap();
        let (anchor, max) = read();
        assert_eq!((anchor.offset, max), (first.len() as u64, 9));
        costs::write_next_id_snap(&path, anchor, 15).unwrap();
        assert_eq!(next_id(&home.0), 16, "hit uses the checkpoint maximum");
        home.append("leases.jsonl", b"\n");
        assert_eq!(next_id(&home.0), 32);
        assert_eq!(read().0.offset, std::fs::metadata(&ledger).unwrap().len());
        assert_eq!(read().1, 31);
        std::fs::write(&path, b"broken").unwrap();
        assert_eq!(next_id(&home.0), 32, "bad checkpoint rescans history");
        assert_eq!(read().1, 31);
        std::fs::write(&ledger, b"{\"id\":\"L7\"}\n").unwrap();
        assert_eq!(next_id(&home.0), 8);
        std::fs::write(&ledger, b"{\"id\":\"L3\"}\n").unwrap();
        assert_eq!(next_id(&home.0), 4, "equal-length replacement invalidates anchor hashes");
        assert_eq!(read().1, 3);
    }

    fn keep_master(case: &str) -> (PathBuf, Arc<LeaseMaster>, Arc<FakeNode>, Arc<Mutex<Vec<Record>>>) {
        let dir = std::env::temp_dir().join(format!("devhub-keep-{case}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let (m, node, _, records) = master(&dir);
        m.refresh(&[("box-a".into(), "192.0.2.1".into())]);
        (dir, m, node, records)
    }

    #[test]
    fn a_node_call_that_unwinds_or_finds_no_thread_leaves_the_next_call_free() {
        use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};

        let (dir, mut m, _node, records) = keep_master("pernode");
        Arc::get_mut(&mut m).unwrap().inline = false;
        FAIL_SPAWN.with(|f| f.set(true));
        let unwound = catch_unwind(AssertUnwindSafe(|| {
            m.per_node("box-a", "probe", |_| resume_unwind(Box::new("node call unwinds")));
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        m.per_node("box-a", "probe", move |_| tx.send(()).unwrap());
        let probe = rx.try_recv();
        let warned = records.lock().unwrap().iter().any(|r| r.sev == Sev::Warn && r.line.contains("no thread for a node call"));
        FAIL_SPAWN.with(|f| f.set(false));
        let _ = std::fs::remove_dir_all(&dir);

        assert!(unwound.is_err(), "the inline node call should propagate its unwind");
        assert_eq!((probe, warned), (Ok(()), true),
            "Disconnected means a later probe for box-a was suppressed by a leaked key. Expected a warning for the failed spawn.");
        assert!(m.calling.lock().unwrap().is_empty(), "the completed probe left its key set");
    }

    fn keep_lease(m: &Arc<LeaseMaster>, dst: &Path) -> String {
        let mut req = Req::new("keep", Kind::Test);
        req.holder = Some(std::process::id());
        req.keep_dir = Some(dst.to_str().unwrap().into());
        let answer = serve(m, "lease", &req.to_json());
        let v = makepad_strict_json::parse(answer.as_bytes()).unwrap();
        assert_eq!(v.get("state").and_then(|s| s.as_str()), Some("granted"), "{answer}");
        v.get("id").unwrap().as_str().unwrap().into()
    }

    #[cfg(feature = "checkout")]
    fn grant_for_stop(m: &Arc<LeaseMaster>) -> String {
        let answer = serve(m, "lease", &Req::new("stop-test", Kind::Test).to_json());
        let v = makepad_strict_json::parse(answer.as_bytes()).unwrap();
        assert_eq!(v.get("state").and_then(|s| s.as_str()), Some("granted"), "{answer}");
        v.get("id").unwrap().as_str().unwrap().into()
    }

    #[cfg(feature = "checkout")]
    #[test]
    fn stop_lease_persists_per_lease_stop_record_across_restart_and_rolls_back_uncommitted_stop() {
        let (dir, m, _, _) = keep_master("stop-commit");
        let hosts = [("box-a".into(), "192.0.2.1".into())];
        let reason = |id: &str| stopped_lease_reason(&dir, id).unwrap();
        let id1 = grant_for_stop(&m);
        assert_eq!(m.stop_lease(&id1, "user", "wedged").as_deref(), Ok("box-a"));
        assert_eq!(reason(&id1).as_deref(), Some("stopped by user: wedged"));
        let (m, _, _, _) = master(&dir);
        assert!(m.node_of(&id1).is_none());
        assert_eq!(reason(&id1).as_deref(), Some("stopped by user: wedged"));

        m.refresh(&hosts);
        let id2 = grant_for_stop(&m);
        write_stopped_lease(&dir, &id2, "stopped by main: crash before persist").unwrap();
        let (m, node, _, records) = master(&dir);
        assert_eq!(m.node_of(&id2).as_deref(), Some("box-a"));
        assert_eq!(reason(&id2), None);
        m.refresh(&hosts);
        serve(&m, "release", &id2);

        let id3 = grant_for_stop(&m);
        let blocked = dir.join("leases.new");
        std::fs::create_dir(&blocked).unwrap();
        let e = m.stop_lease(&id3, "user", "persist failed").unwrap_err();
        assert!(e.contains("persist") && e.contains("leases.live"), "{e}");
        assert!(records.lock().unwrap().iter().any(|r| r.sev == Sev::Err && r.line.contains(&id3)));
        assert!(!node.calls.lock().unwrap().iter().any(|(_, svc, line)| svc == "lease-end" && line.split_whitespace().nth(1) == Some(&id3)));
        assert_eq!(reason(&id3).as_deref(), Some("stopped by user: persist failed"));
        std::fs::remove_dir(&blocked).unwrap();
        let (m, _, _, _) = master(&dir);
        assert_eq!(m.node_of(&id3).as_deref(), Some("box-a"));
        assert_eq!(reason(&id3), None);
        m.refresh(&hosts);
        std::fs::create_dir(&blocked).unwrap();
        assert!(m.stop_lease(&id3, "user", "transient persist fail").unwrap_err().contains("leases.live"));
        std::fs::remove_dir(blocked).unwrap();
        m.pump();
        let (m, node, _, records) = master(&dir);
        assert!(m.node_of(&id3).is_none());
        assert_eq!(reason(&id3).as_deref(), Some("stopped by user: transient persist fail"));

        m.refresh(&hosts);
        let id4 = grant_for_stop(&m);
        let blocked = dir.join(STOPPED_LEASES).join(&id4).with_extension("new");
        std::fs::create_dir(&blocked).unwrap();
        let e = m.stop_lease(&id4, "user", "record write failed").unwrap_err();
        assert!(e.contains("persist") && e.contains(&id4), "{e}");
        assert!(records.lock().unwrap().iter().any(|r| r.sev == Sev::Err && r.line.contains(&id4)));
        assert_eq!(m.node_of(&id4).as_deref(), Some("box-a"));
        assert!(!node.calls.lock().unwrap().iter().any(|(_, svc, _)| svc == "lease-end"));
        assert_eq!(reason(&id4), None);
        std::fs::remove_dir(blocked).unwrap();
        assert_eq!(m.stop_lease(&id4, "user", "retry ok").as_deref(), Ok("box-a"));
        assert!(m.node_of(&id4).is_none());
        assert_eq!(reason(&id4).as_deref(), Some("stopped by user: retry ok"));
        assert_eq!(reason(""), None);
        assert_eq!(reason("L999"), None);
        assert!(stopped_lease_reason(&dir, "../evil").is_err());
        std::fs::write(dir.join(STOPPED_LEASES).join("L998"), "garbage\n").unwrap();
        assert!(stopped_lease_reason(&dir, "L998").unwrap_err().contains("corrupt stop record"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "checkout")]
    #[test]
    fn stop_lease_serializes_concurrent_stoppers_and_racing_release() {
        use std::sync::mpsc::sync_channel;
        let (dir, m, node, _) = keep_master("stop-race");
        let paused = |m: &Arc<LeaseMaster>, node: &FakeNode, id: &str, by: &'static str, why: &'static str| {
            let (enter, entered) = sync_channel(0);
            let (resume, go) = sync_channel(1);
            node.why_gates.lock().unwrap().push_back((enter, go));
            let (m, id) = (m.clone(), id.to_string());
            let thread = std::thread::spawn(move || m.stop_lease(&id, by, why));
            entered.recv().unwrap();
            (resume, thread)
        };
        let reason = |id: &str| stopped_lease_reason(&dir, id).unwrap();
        let id1 = grant_for_stop(&m);
        let (go_a, a) = paused(&m, &node, &id1, "user", "first");
        let (go_b, b) = paused(&m, &node, &id1, "main", "second");
        go_a.send(()).unwrap();
        assert_eq!(a.join().unwrap().as_deref(), Ok("box-a"));
        assert_eq!(reason(&id1).as_deref(), Some("stopped by user: first"));
        go_b.send(()).unwrap();
        assert!(b.join().unwrap().unwrap_err().contains("is no granted lease"));
        assert_eq!(reason(&id1).as_deref(), Some("stopped by user: first"));
        let (m, node, _, _) = master(&dir);
        assert_eq!(reason(&id1).as_deref(), Some("stopped by user: first"));
        m.refresh(&[("box-a".into(), "192.0.2.1".into())]);

        let id2 = grant_for_stop(&m);
        let (go_a, a) = paused(&m, &node, &id2, "user", "alpha");
        let (go_b, b) = paused(&m, &node, &id2, "main", "beta");
        go_a.send(()).unwrap();
        go_b.send(()).unwrap();
        let (a, b) = (a.join().unwrap(), b.join().unwrap());
        let (winner, losing_error) = match (a.as_deref(), b.as_deref()) {
            (Ok("box-a"), Err(e)) => ("stopped by user: alpha", e),
            (Err(e), Ok("box-a")) => ("stopped by main: beta", e),
            _ => panic!("expected one winner, got {a:?} and {b:?}"),
        };
        assert!(losing_error.contains("is no granted lease"));
        assert_eq!(reason(&id2).as_deref(), Some(winner));
        assert_eq!(m.sched.lock().unwrap().get(&id2).unwrap().reason, winner);

        let id3 = grant_for_stop(&m);
        let (go, stopper) = paused(&m, &node, &id3, "main", "late stop");
        assert!(!serve(&m, "release", &id3).contains("\"err\""));
        assert!(m.node_of(&id3).is_none());
        go.send(()).unwrap();
        assert!(stopper.join().unwrap().unwrap_err().contains("is no granted lease"));
        assert!(!dir.join(STOPPED_LEASES).join(&id3).exists());
        assert_eq!(reason(&id3), None);

        let id4 = grant_for_stop(&m);
        assert_eq!(m.stop_lease(&id4, "user", "stopped first").as_deref(), Ok("box-a"));
        assert!(serve(&m, "release", &id4).contains("has already ended"));
        assert_eq!(reason(&id4).as_deref(), Some("stopped by user: stopped first"));
        let (m, _, _, _) = master(&dir);
        assert!(m.node_of(&id3).is_none() && m.node_of(&id4).is_none());
        assert_eq!(reason(&id3), None);
        assert_eq!(reason(&id4).as_deref(), Some("stopped by user: stopped first"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn abnormal_ends_fetch_keep_dir_before_lease_end_and_normal_release_skips_duplicate() {
        let (dir, m, node, records) = keep_master("ends");
        let checkout = dir.join("checkout");
        std::fs::create_dir_all(checkout.join(".git")).unwrap();
        let mut req = Req::new("keep", Kind::Test);
        assert!(!req.to_json().contains("\"keep_dir\""));
        for bad in ["", "relative", dir.join("../escape").to_str().unwrap(), dir.join("bad\nname").to_str().unwrap()] {
            req.keep_dir = Some(bad.into());
            assert!(Req::parse(&req.to_json()).unwrap_err().contains("keep_dir"));
        }
        req.keep_dir = Some(checkout.join("output").display().to_string());
        assert!(serve(&m, "lease", &req.to_json()).contains("--keep:"));
        let pid = std::process::id();
        let past = dir.join("cancelled");
        let mut first = String::new();
        for how in ["cancelled", "hung", "disk", "memory", "overridden", "evicted", "stopped", "expired", "holder-dead", "panicked", "idle", "unasked", "memory-release"] {
            let dst = dir.join(how);
            let id = keep_lease(&m, &dst);
            assert_eq!(m.lease_of_holder(pid, None).as_ref(), Some(&id));
            *node.kept.lock().unwrap() = vec![("run/unit.busy".into(), how.as_bytes().to_vec())];
            node.calls.lock().unwrap().clear();
            match how {
                "cancelled" => {
                    first = id.clone();
                    // A cancel's trailing kept flag cannot suppress evidence collection.
                    serve(&m, "cancel", &format!("{id} by=agent kept=1"));
                }
                "disk" | "memory" => {
                    let row = format!(r#"{{"id":"{id}","why":"{how}"}}"#);
                    *node.beat_end.lock().unwrap() = if how == "disk" { format!(",\"end\":{row}") } else { format!(",\"memory\":[{row}]") };
                    m.beat_nodes();
                    node.beat_end.lock().unwrap().clear();
                }
                "memory-release" => {
                    *node.end_answer.lock().unwrap() = Some(format!(r#"{{"ended":"{id}","leak":[],"memory":"memory limit"}}"#));
                    let answer = serve(&m, "release", &id);
                    assert!(answer.contains("\"how\":\"memory\"") && answer.contains("\"kept\":\""), "{answer}");
                    *node.end_answer.lock().unwrap() = None;
                }
                _ => {
                    assert!(m.sched.lock().unwrap().release(&id, how, m.now()));
                    m.pump();
                }
            }
            assert_eq!(std::fs::read(dst.join("run/unit.busy")).unwrap(), how.as_bytes());
            assert!(matches!(m.wait_keep(&id, Duration::ZERO), KeepWait::Outcome(KeepOutcome::Done(_))));
            assert_eq!(m.lease_of_holder(pid, Some(&past)).as_ref(), Some(&first), "reused pid resolves by destination");
            assert_eq!(m.lease_of_holder(pid, Some(&dir.join("other"))), None);
            let calls = node.calls.lock().unwrap();
            let at = |service: &str, suffix: &str| calls.iter().position(|(_, s, line)| s == service && line.ends_with(suffix)).unwrap();
            assert!(at("get-ls", "tmp/keep") < at("get-read", "tmp/keep/run/unit.busy"));
            assert!(at("get-read", "tmp/keep/run/unit.busy") < at("lease-end", ""), "{how}: copy precedes cleanup");
        }

        let dst = dir.join("empty");
        let normal = keep_lease(&m, &dst);
        node.calls.lock().unwrap().clear();
        serve(&m, "release", &format!("{normal} released exit=0 kept=1"));
        assert_eq!(m.wait_keep(&normal, Duration::ZERO), KeepWait::None);
        assert!(!node.calls.lock().unwrap().iter().any(|(_, _, line)| line.contains("tmp/keep")), "holder already copied");
        let empty = keep_lease(&m, &dst);
        node.kept.lock().unwrap().clear();
        let answer = serve(&m, "release", &empty);
        assert!(answer.contains("kept nothing") && !dst.exists(), "bare holder's cleanup: {answer}");

        let dst = dir.join("partial");
        let id = keep_lease(&m, &dst);
        *node.kept.lock().unwrap() = vec![
            ("large".into(), vec![0; 40]), ("run/unit.busy".into(), vec![1; 3]),
            ("gate-run.1".into(), vec![2; 10]), ("run/gate-manifest.jsonl".into(), vec![3; 15]),
            ("vanished.tmp".into(), vec![]),
        ];
        *node.read_error.lock().unwrap() = Some(("tmp/keep/vanished.tmp".into(), r#"{"err":"gone","missing":true}"#.into()));
        let answer = serve(&m, "release", &id);
        assert!(answer.contains("kept 4 files") && !dst.join("vanished.tmp").exists());
        let reads: Vec<String> = node.calls.lock().unwrap().iter().filter(|(_, svc, line)| svc == "get-read" && line.contains(&format!(" {id} ")))
            .map(|(_, _, line)| line.rsplit_once("tmp/keep/").unwrap().1.into()).collect();
        assert_eq!(reads, ["gate-run.1", "run/gate-manifest.jsonl", "vanished.tmp", "run/unit.busy", "large"]);
        let dst = dir.join("failure");
        let id = keep_lease(&m, &dst);
        *node.read_error.lock().unwrap() = Some(("tmp/keep/large".into(), r#"{"err":"read failed"}"#.into()));
        serve(&m, "release", &id);
        assert!(matches!(m.wait_keep(&id, Duration::ZERO), KeepWait::Outcome(KeepOutcome::Failed { why, .. }) if why.contains("read failed")));
        assert!(dst.join("run/gate-manifest.jsonl").exists() && dst.join("run/unit.busy").exists() && !dst.join("large").exists());
        assert!(records.lock().unwrap().iter().any(|r| r.sev == Sev::Warn && r.line.contains(&id) && r.line.contains("read failed")));

        let dst = dir.join("retry");
        let id = keep_lease(&m, &dst);
        *node.kept.lock().unwrap() = vec![("sample".into(), b"saved".to_vec())];
        *node.read_error.lock().unwrap() = Some(("tmp/keep/sample".into(), r#"{"err":"restarting: hub update"}"#.into()));
        serve(&m, "cancel", &id);
        assert!(matches!(m.wait_keep(&id, Duration::ZERO), KeepWait::Outcome(KeepOutcome::Deferred { .. })));
        m.beat_nodes();
        let end_call = format!("lease-end {id} ");
        assert!(!node.calls.lock().unwrap().iter().any(|(_, _, l)| l.starts_with(&end_call)), "retryable keep errors retain node scratch");
        assert!(node.calls.lock().unwrap().iter().any(|(_, svc, l)| svc == "lease-beat" && l.split_whitespace().any(|w| w == id)), "a deferred copy still claims the lease");
        let (restarted, returned, _, _) = master(&dir);
        *returned.kept.lock().unwrap() = node.kept.lock().unwrap().clone();
        assert!(matches!(restarted.wait_keep(&id, Duration::ZERO), KeepWait::StillLanding { .. }), "restart recovers the pending destination");
        returned.gone.store(true, Ordering::SeqCst);
        restarted.end_later("box-a");
        assert!(matches!(restarted.wait_keep(&id, Duration::ZERO), KeepWait::Outcome(KeepOutcome::Deferred { .. })));
        returned.gone.store(false, Ordering::SeqCst);
        restarted.end_later("box-a");
        assert!(matches!(restarted.wait_keep(&id, Duration::ZERO), KeepWait::Outcome(KeepOutcome::Done(_))));
        assert_eq!(std::fs::read(dst.join("sample")).unwrap(), b"saved");
        assert!(std::fs::read_to_string(restarted.lease_log(&id)).unwrap().lines().any(|l| l.starts_with("== KEEP-DIR ") && l.ends_with("(deferred)")));
        assert!(returned.calls.lock().unwrap().iter().any(|(_, _, l)| l.starts_with(&end_call)));
        assert!(restarted.cleanup_of(&id, Duration::ZERO).unwrap().contains("kept 1 file"), "a late cleanup receipt includes its keep result");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wait_keep_done_and_cleanup_of_done_fail_fast_when_condition_cannot_come() {
        let (dir, mut m, node, _) = keep_master("wait-fail-fast");
        let dst = dir.join("out");
        let id = keep_lease(&m, &dst);
        assert_eq!(m.wait_keep_done(&id), KeepWait::None);
        assert_eq!(m.cleanup_of_done(&id).unwrap_err(), format!("{id} is still granted, not ended"));
        assert_eq!(m.cleanup_of_done("unknown").unwrap_err(), "no lease unknown in scheduler or cleanup");
        assert_eq!(m.wait_granted("unknown").unwrap_err(), "no lease unknown");

        // Leave the end queued as it would be after a failed persist.
        assert!(m.sched.lock().unwrap().cancel(&id, m.now()));
        assert_eq!(m.wait_keep_done(&id), KeepWait::Outcome(KeepOutcome::Failed {
            dst: dst.to_str().unwrap().into(), why: "lease teardown was not dispatched (persist failed)".into(),
        }));
        assert_eq!(m.cleanup_of_done(&id).unwrap_err(), format!("{id}: teardown was not dispatched (persist failed)"));
        assert!(m.wait_granted(&id).unwrap_err().contains("ended (cancelled) before grant"));

        // Dispatch that end and unwind in the fake node before it can return a receipt.
        Arc::get_mut(&mut m).unwrap().ask = Arc::new(move |name, service, line| {
            if service == "lease-end" { std::panic::resume_unwind(Box::new("test lease-end panic")); }
            node.answer(name, service, line)
        });
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| m.pump())).is_err());
        let receipt = m.cleanup_of(&id, Duration::ZERO).expect("teardown unwind published a receipt");
        assert_eq!(receipt, r#"{"cleanup":"teardown panicked"}"#);
        assert_eq!(m.cleanup_of_done(&id).unwrap_err(), format!("{id}: {receipt}"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wait_keep_synchronizes_concurrent_holder_with_in_flight_end() {
        use std::sync::mpsc::sync_channel;
        let (dir, mut m, node, records) = keep_master("wait");
        let dst = dir.join("out");
        let id = keep_lease(&m, &dst);
        let setup = Arc::get_mut(&mut m).unwrap();
        setup.inline = false;
        setup.keep_wait = Duration::ZERO;
        *node.kept.lock().unwrap() = vec![("unit.busy".into(), b"stack".to_vec())];
        let (enter, entered) = sync_channel(0);
        let (release, go) = sync_channel(0);
        *node.read_gate.lock().unwrap() = Some((enter, go));
        let cancel = std::thread::spawn({
            let (m, id, node) = (m.clone(), id.clone(), node.clone());
            move || {
                let _clear = ClearGate { node: &node, m: &m, id: &id };
                serve(&m, "cancel", &id)
            }
        });
        entered.recv().expect("teardown reached get-read before ending");
        assert!(m.view().is_empty(), "the scheduler is available during get-read");
        assert!(matches!(m.wait_keep(&id, Duration::ZERO), KeepWait::StillLanding { dst: d, .. } if Path::new(&d) == dst));
        // Exercise the wire service with an expired bound while the read is held.
        let beat = format!("{id} wait-keep");
        let landing = serve(&m, "beat", &beat);
        assert!(landing.contains("\"keep_state\":\"landing\"") && landing.contains("\"waited_ms\":") && landing.contains("\"keep_dir\":"));
        assert!(records.lock().unwrap().iter().any(|r| r.sev == Sev::Warn && r.line.contains("keep wait hit") && r.line.contains(dst.to_str().unwrap())));
        let (ready, started) = sync_channel(0);
        let waiter = std::thread::spawn({
            let (m, id, dst) = (m.clone(), id.clone(), dst.clone());
            move || {
                ready.send(()).unwrap();
                assert!(matches!(m.wait_keep_done(&id), KeepWait::Outcome(KeepOutcome::Done(_))));
                assert_eq!(std::fs::read(dst.join("unit.busy")).unwrap(), b"stack");
            }
        });
        started.recv().unwrap();
        assert!(!dst.join("unit.busy").exists());
        release.send(()).unwrap();
        waiter.join().unwrap();
        assert!(cancel.join().unwrap().contains("kept 1 file"));
        assert!(serve(&m, "beat", &beat).contains("\"keep_state\":\"done\""));
        // The cancel answers at the end's `cleaned_up`; the end's thread then runs its last pump,
        // which can write `leases.live` into `dir`. That thread holds the only other reference to
        // the master (`get_mut` above proved the test held the sole one), so its exit is the drop.
        while Arc::strong_count(&m) > 1 { std::thread::yield_now(); }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn end_dead_holder_sets_keep_pending_before_wait_keep_and_ignores_unrelated_live_leases() {
        use std::sync::mpsc::sync_channel;
        let (dir, mut m, node, _) = keep_master("reaped");
        let pid = std::process::id();
        let dst1 = dir.join("first");
        assert_eq!(keep_lease(&m, &dst1), "L1");
        let setup = Arc::get_mut(&mut m).unwrap();
        setup.inline = false;
        setup.keep_wait = Duration::ZERO;
        let hold_copy = || {
            let (enter, entered) = sync_channel(0);
            let (release, go) = sync_channel(0);
            *node.read_gate.lock().unwrap() = Some((enter, go));
            (entered, release)
        };
        let state = |id: &str| m.sched.lock().unwrap().get(id).unwrap().state.clone();
        let ask = |lane: &str, dst: &Path| {
            let mut req = Req::new(lane, Kind::Test);
            req.holder = Some(pid);
            req.keep_dir = Some(dst.to_str().unwrap().to_owned());
            let answer = serve(&m, "lease", &req.to_json());
            let v = makepad_strict_json::parse(answer.as_bytes()).unwrap();
            v.get("id").and_then(|id| id.as_str()).unwrap_or_else(|| panic!("{answer}")).to_owned()
        };
        let grant_async = |lane: &str, dst: &Path| {
            let id = ask(lane, dst);
            m.wait_granted(&id).unwrap();
            id
        };

        *node.kept.lock().unwrap() = vec![("run/unit.busy".into(), b"REAPED-FIRST".to_vec())];
        let (entered, release) = hold_copy();
        assert_eq!(m.end_dead_holder(pid, &dst1).as_deref(), Some("L1"));
        assert!(!m.sched.lock().unwrap().has_queued_end("L1"), "L1: teardown was not dispatched (persist failed)");
        entered.recv().expect("teardown reached get-read before ending");
        assert_eq!(state("L1"), State::Ended("holder-dead".into()));
        let (ready, started) = sync_channel(0);
        let waiter = std::thread::spawn({
            let m = m.clone();
            move || {
                assert!(matches!(m.wait_keep("L1", Duration::ZERO), KeepWait::StillLanding { .. }));
                ready.send(()).unwrap();
                m.wait_keep_done("L1")
            }
        });
        started.recv().unwrap();
        assert!(!waiter.is_finished() && !dst1.join("run/unit.busy").exists());
        release.send(()).unwrap();
        assert!(matches!(waiter.join().unwrap(), KeepWait::Outcome(KeepOutcome::Done(_))));
        assert_eq!(std::fs::read(dst1.join("run/unit.busy")).unwrap(), b"REAPED-FIRST");
        m.cleanup_of_done("L1").unwrap();

        let l2 = grant_async("keep", &dir.join("second"));
        let other = dir.join("other");
        assert_eq!(m.lease_of_holder(pid, Some(&dst1)).as_deref(), Some("L1"));
        assert_eq!(m.lease_of_holder(pid, Some(&other)), None);
        assert_eq!(m.end_dead_holder(pid, &dst1).as_deref(), Some("L1"));
        assert_eq!(state(&l2), State::Granted);
        assert_eq!(m.end_dead_holder(pid, &other), None);
        assert_eq!(state(&l2), State::Granted);
        serve(&m, "release", &format!("{l2} released exit=0 kept=1"));
        m.cleanup_of_done(&l2).unwrap();

        let dst3 = dir.join("overflow");
        let l3 = grant_async("keep", &dst3);
        let (entered, release) = hold_copy();
        let cancel = std::thread::spawn({
            let (m, id, node) = (m.clone(), l3.clone(), node.clone());
            move || {
                let _clear = ClearGate { node: &node, m: &m, id: &id };
                serve(&m, "cancel", &id)
            }
        });
        entered.recv().expect("teardown reached get-read before ending");
        {
            let mut s = m.sched.lock().unwrap();
            for _ in 0..crate::lease::sched::KEEP_ENDED {
                let q = s.request(Req::new("queued", Kind::Test), m.now());
                assert!(s.release(&q, "unasked", m.now()));
            }
            let _ = s.tick(m.now());
        }
        assert_eq!(m.lease_of_holder(pid, Some(&dst3)).as_ref(), Some(&l3));
        assert_eq!(m.end_dead_holder(pid, &dst3).as_ref(), Some(&l3));
        release.send(()).unwrap();
        cancel.join().unwrap();
        assert!(matches!(m.wait_keep_done(&l3), KeepWait::Outcome(KeepOutcome::Done(_))));
        m.cleanup_of_done(&l3).unwrap();
        let ledger = std::fs::read_to_string(dir.join("leases.jsonl")).unwrap();
        let row = ledger.lines().map(|line| makepad_strict_json::parse(line.as_bytes()).unwrap())
            .find(|row| row.get("id").and_then(|id| id.as_str()) == Some(l3.as_str())).unwrap();
        for field in ["teardown_ms", "reported_ms"] {
            assert!(row.get(field).and_then(|v| v.as_u64()).is_some(), "{l3} lost {field}");
        }

        let blocker = grant_async("blocker", &dir.join("blocker"));
        let real4 = dir.join("real4");
        let dst4 = real4.join("keep");
        #[cfg(unix)]
        let alias = {
            std::fs::create_dir(&real4).unwrap();
            let link = dir.join("link4");
            std::os::unix::fs::symlink(&real4, &link).unwrap();
            link
        };
        #[cfg(not(unix))]
        let alias = real4.clone();
        let l4 = ask("queued", &alias.join("keep"));
        {
            let s = m.sched.lock().unwrap();
            let lease = s.get(&l4).unwrap();
            assert_eq!(lease.state, State::Queued);
            assert_eq!(lease.req.keep_dir.as_deref(), dst4.to_str());
        }
        assert_eq!(m.end_dead_holder(pid, &dst4), None);
        assert_eq!(state(&l4), State::Ended("holder-dead".into()));
        m.cleanup_of_done(&l4).unwrap();
        serve(&m, "release", &format!("{blocker} released exit=0 kept=1"));
        m.cleanup_of_done(&blocker).unwrap();

        #[cfg(unix)]
        {
            let mut req = Req::new("restored", Kind::Test);
            req.holder = Some(pid);
            req.keep_dir = Some(alias.join("restored").to_str().unwrap().to_owned());
            let line = format!(r#"{{"id":"L999","state":"granted","node":"box-a","req":{}}}"#, req.to_json());
            std::fs::write(dir.join("leases.live"), line).unwrap();
            let (restarted, _, _, _) = master(&dir);
            assert_eq!(restarted.lease_of_holder(pid, Some(&real4.join("restored"))).as_deref(), Some("L999"));
        }
        // (each end's thread runs its last pump after `cleaned_up`, which can write into `dir`)
        while Arc::strong_count(&m) > 1 { std::thread::yield_now(); }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Every caps round's sample goes to the master's history: a restarted master's panel window
    /// holds the samples it had (no gap after a restart), and `history` and `exact` answer any
    /// range of them, reduced to columns (min, max and mean) and as taken.
    #[test]
    fn a_restarted_master_keeps_its_nodes_samples() {
        use super::super::panel::{Answer, Hist};
        let dir = std::env::temp_dir().join(format!("devhub-lease-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t0 = 1_800_000_000_000u64 - 1_800_000_000_000 % 120_000;
        let boxes = [("node-a".to_string(), "192.0.2.89:8797".to_string())];
        let cpu = |i: u64| (i % 10) as f64 * 10.0;
        {
            let (m, node, clock, _) = master_at(&dir, t0);
            for i in 0..60 {
                clock.store(t0 + i * 10_000, Ordering::SeqCst);
                *node.cpu.lock().unwrap() = Some(cpu(i));
                m.refresh(&boxes);
            }
        }
        // the spells of older code main was told of come back with it: every master restart told
        // each Linux box's AI hub to main again (11-23)
        std::fs::write(dir.join(STALE_TOLD), "node-a 5\n").unwrap();
        // and the box's lease-free minutes, a day of them (a resting level is a day's, and the
        // master restarts with each landing): the first master kept its own as they closed
        assert!(std::fs::read_to_string(dir.join(RESTING)).unwrap().lines().count() >= 5, "the first master kept its lease-free minutes");
        let start = t0 + 600_000;
        let mut kept = format!("node-a {} 9.000\nnode-a x y\n", start - 25 * 3_600_000);
        for i in 0..121u64 { kept.push_str(&format!("node-a {} {}\n", start - (121 - i) * 60_000, if i < 10 { "9.000" } else { "2.000" })); }
        std::fs::write(dir.join(RESTING), &kept).unwrap();
        let (m, node, clock, _) = master_at(&dir, start);
        assert_eq!(m.sched.lock().unwrap().stale_told_text(), "node-a 5\n", "the told spells taken back");
        let resting = std::fs::read_to_string(dir.join(RESTING)).unwrap();
        assert_eq!((resting.lines().count(), resting.contains(" x y"), resting.contains(&format!("{} ", start - 25 * 3_600_000))), (121, false, false), "the file cut to the last day's minutes that read");
        *node.cpu.lock().unwrap() = Some(cpu(60));
        m.refresh(&boxes);
        let view = m.sched.lock().unwrap().node_view(start).into_iter().find(|n| n.name == "node-a").unwrap();
        assert!(view.resting.as_deref().is_some_and(|r| r.starts_with("resting 2.0 cores (the median of ")), "the box's level comes back with them: {:?}", view.resting);
        let lines = |l: &str| serve(&m, "panel", l).lines().map(String::from).collect::<Vec<_>>();
        let a = Answer::parse(&lines(&t0.to_string())).unwrap();
        let ring: Vec<(u64, f32)> = a.pressure.iter().find(|(n, _)| n == "node-a").unwrap().1.iter().map(|s| (s.t_ms, s.cpu_pct)).collect();
        assert_eq!(ring, (0..61).map(|i| (t0 + i * 10_000, cpu(i) as f32)).collect::<Vec<_>>(), "the restarted master's window: the samples it had, then its own");
        assert!(a.pressure[0].1[0].disk_free_gb > 0.0, "the disk's free space is a sample's field");

        let h = Hist::parse(&lines(&format!("history {t0} 120000 5 cpu_pct"))).unwrap();
        assert_eq!((h.from_ms, h.per_ms, h.n, h.level, h.first_ms), (t0, 120_000, 5, 1, Some(t0)), "the head");
        let cols = h.field("node-a", "cpu_pct").expect("node-a's cpu columns");
        for c in 0..5u64 {
            let vals: Vec<f32> = (c * 12..c * 12 + 12).map(|i| cpu(i) as f32).collect();
            let mean = vals.iter().sum::<f32>() / 12.0;
            let want = (vals.iter().cloned().fold(f32::MAX, f32::min), vals.iter().cloned().fold(0.0, f32::max));
            assert_eq!((cols.min[c as usize], cols.max[c as usize]), (Some(want.0), Some(want.1)), "column {c}'s min and max");
            assert!((cols.mean[c as usize].unwrap() - mean).abs() < 0.01, "column {c}'s mean: {:?} vs {mean}", cols.mean[c as usize]);
        }
        assert!(h.field("node-a", "ram_used_gb").is_none(), "only the fields asked");
        assert!(serve(&m, "panel", &format!("history {t0} 120000 5 nope")).contains("no field `nope`"));

        let e = Hist::parse(&lines(&format!("exact {} {}", t0 + 100_000, t0 + 600_001))).unwrap();
        let got: Vec<(u64, f32)> = e.exact[0].1.iter().map(|s| (s.t_ms, s.cpu_pct)).collect();
        assert_eq!(got, (10..61).map(|i| (t0 + i * 10_000, cpu(i) as f32)).collect::<Vec<_>>(), "every sample of the range, as taken");
        // past its restore grace, its box answers without the told spell: it goes, for the next
        // master too
        clock.store(t0 + 600_000 + super::super::sched::RESTORE_GRACE_MS + 10_000, Ordering::SeqCst);
        m.refresh(&boxes);
        m.pump();
        assert_eq!(std::fs::read_to_string(dir.join(STALE_TOLD)).unwrap(), "", "a spell its box no longer has goes from the kept file");
        drop(clock);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lane's lease names each followed nested repository its worktree lacks at its landed tip
    /// (Source Library, [`crate::nested::absent`]): its start ships that one from the user's
    /// checkout, the lane's own tree from the lane. #7434 shipped it from the lane's absent
    /// `apps/<name>`, and every lane's overlay start was refused, box after box (11-19).
    #[test]
    fn a_lane_lease_ships_a_nested_repository_it_lacks_from_the_users_checkout() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-nested-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (home, hub, lane) = (dir.join("home"), dir.join("hub"), dir.join("lane"));
        let nested = hub.join(crate::nested::dir("extra"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        let git = |at: &Path, args: &[&str]| {
            let o = std::process::Command::new("git").arg("-C").arg(at).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        for (at, branch) in [(&hub, "work"), (&nested, "main")] {
            git(at, &["init", "-q", "-b", branch]);
            git(at, &["commit", "-q", "--allow-empty", "-m", branch]);
        }
        git(&hub, &["worktree", "add", "-q", "-b", "rc-lane", &lane.to_string_lossy()]);
        let (mut m, _, _, _) = master(&home);
        let shipped = Arc::new(Mutex::new(Vec::new()));
        let s = shipped.clone();
        Arc::get_mut(&mut m).unwrap().ensure_rev = Some(Arc::new(move |_, repo, from, pin, _| {
            s.lock().unwrap().push((repo.to_string(), from.canonicalize().unwrap_or_else(|_| from.to_path_buf())));
            Ok(pin.sha.clone())
        }));
        m.refresh(&[("box-a".to_string(), "box-a:8797".to_string())]);
        let mut req = Req::new("lane", Kind::Test);
        req.src = super::super::Src::Overlay;
        req.rev = Some(format!("rc-lane@{},extra=main@{}", git(&lane, &["rev-parse", "HEAD"]), git(&nested, &["rev-parse", "main"])));
        req.repo_dir = Some(lane.to_string_lossy().into_owned());
        req.node = Some("box-a".into());
        req.cores = Some(1.0);
        req.ram_gb = Some(1.0);
        let answer = serve(&m, "lease", &req.to_json());
        assert!(answer.contains("\"state\":\"granted\""), "{answer}");
        let canon = |p: &Path| p.canonicalize().unwrap();
        assert_eq!(*shipped.lock().unwrap(), [("makepad".to_string(), canon(&lane)), ("extra".to_string(), canon(&nested))], "the lane's tree, and the nested repository from the user's checkout");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A registered lane's lease from another checkout is refused with the lane's worktree, before
    /// anything is queued or bound; from the lane's worktree, and for a lane the registry does not
    /// hold, it goes in.
    #[test]
    fn a_lane_lease_from_another_checkout_is_refused_with_the_lanes_worktree() {
        let dir = std::env::temp_dir().join(format!("devhub-lane-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // the lane's folder is named apart from the lane: the registry's path decides
        let (home, lane_wt, other) = (dir.join("home"), dir.join("wt/another-name"), dir.join("checkout"));
        for d in [&home, &lane_wt, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        let (master, _, _, recs) = master(&home);
        let registered = lane_wt.to_string_lossy().into_owned();
        master.set_lane_trees(Arc::new(move |lane: &str| (lane == "dhf19").then(|| registered.clone())));
        let ask = |lane: &str, from: &Path| {
            let mut r = Req::new(lane, Kind::Build);
            r.repo_dir = Some(from.to_string_lossy().into_owned());
            serve(&master, "lease", &r.to_json())
        };
        let refused = ask("dhf19", &other);
        // read from the JSON: a Windows path's backslashes are escaped in its text
        let err = makepad_strict_json::parse(refused.as_bytes()).ok().and_then(|v| v.get("err").and_then(|e| e.as_str()).map(str::to_string));
        assert!(err.is_some_and(|e| e.contains(&format!("worktree is {}", lane_wt.display()))), "{refused}");
        assert!(master.sched.lock().unwrap().view().is_empty(), "nothing queued");
        assert!(!std::fs::read_to_string(home.join("lanes.conf")).unwrap_or_default().contains("dhf19"), "nothing bound");
        assert!(recs.lock().unwrap().iter().any(|r| r.sev == Sev::Warn && r.line.starts_with("lease ask refused (lane dhf19, rev -): ") && r.line.contains("worktree is")), "the refusal is said on the feed, with its lane, rev and why: {:?}", recs.lock().unwrap().iter().map(|r| &r.line).collect::<Vec<_>>());
        assert!(!ask("dhf19", &lane_wt).contains("\"err\""));
        assert!(!ask("ci-sweep", &other).contains("\"err\""), "a lane the registry does not hold");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persistence_failure_never_acknowledges_or_queues_a_lease() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-write-error-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (master, ..) = master(&dir);
        std::fs::create_dir(dir.join("leases.new")).unwrap();
        let reply = serve(&master, "lease", &Req::new("write-test", Kind::Build).to_json());
        assert!(reply.contains("\"err\"") && reply.contains("persist"), "{reply}");
        assert!(master.sched.lock().unwrap().view().is_empty(), "unacknowledged request cannot run later");
        assert!(!dir.join("leases.live").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_lease_persists_keep_the_latest_scheduler_snapshot() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-write-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (master, ..) = master(&dir);
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let threads: Vec<_> = ["first", "second"].into_iter().map(|lane| {
            let (master, barrier) = (master.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                master.sched.lock().unwrap().request(Req::new(lane, Kind::Build), 1_000);
                master.persist().unwrap();
            })
        }).collect();
        barrier.wait();
        for thread in threads { thread.join().unwrap(); }
        let expected: String = master.sched.lock().unwrap().live_lines().iter().map(|line| format!("{line}\n")).collect();
        assert_eq!(std::fs::read_to_string(dir.join("leases.live")).unwrap(), expected);
        assert_eq!(master.sched.lock().unwrap().view().len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A persist renders the live set only when a part of it was written or a line's time ran
    /// out, and the file then always holds what a full render says.
    #[test]
    fn an_unchanged_live_set_is_not_rendered_again() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-unchanged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, ..) = master(&dir);
        let ids: Vec<String> = (0..40).map(|i| m.sched.lock().unwrap().request(Req::new(&format!("lane-{i}"), Kind::Build), 1_000)).collect();
        m.persist().unwrap();
        let file = || std::fs::read_to_string(dir.join("leases.live")).unwrap();
        let full = || m.sched.lock().unwrap().live_text();
        assert_eq!(file(), full());
        m.sched.lock().unwrap().beat(&ids[3], 2_000);
        let ((), used) = crate::heap::tests::measured(|| m.persist().unwrap());
        assert_eq!(used.allocs, 0, "a beat is no change of the live set");
        assert_eq!(file(), full());
        m.sched.lock().unwrap().bump(&ids[3]).unwrap();
        m.persist().unwrap();
        assert_eq!(file(), full(), "a bump is one");
        m.sched.lock().unwrap().release(&ids[4], "released", 3_000);
        m.persist().unwrap();
        assert_eq!(file(), full(), "and so is an end");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Lines no lease is restored from leave the file at the first persist, an empty live set's too.
    #[test]
    fn a_restart_that_restores_nothing_empties_the_file() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-stale-lines-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("leases.live"), "no lease\n").unwrap();
        let (m, ..) = master(&dir);
        m.persist().unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("leases.live")).unwrap(), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn routing_cost_excludes_the_dev_jit_build() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-run-cost-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, ..) = master(&dir);
        std::fs::write(dir.join("costs.jsonl"), "{\"class\":\"test:pkg\",\"kind\":\"test\",\"wall_ms\":500000,\"jit_ms\":480000,\"run_ms\":20000}\n{\"class\":\"test:pkg\",\"kind\":\"test\",\"wall_ms\":500000}\n{\"class\":\"test:pkg\",\"kind\":\"test\",\"wall_ms\":500000,\"run_ms\":0}\n").unwrap();
        m.refresh_costs();
        assert_eq!(m.sched.lock().unwrap().class_run_median("test:pkg", "test"), Some(20000), "only a positive run phase contributes");
        assert_eq!(m.sched.lock().unwrap().class_median("test:pkg", "test"), Some(500000), "scheduling still uses the wall");
        assert_eq!(serve(&m, "stats", "class test test:pkg\tnative:test:pkg"), "{\"runs\":{\"test:pkg\":20000,\"native:test:pkg\":null}}", "routing stats expose run medians");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// fab-shell's lib tests went to cargo at 136 s while the JIT ran them in 40 s, its JIT
    /// measure frozen at the decision: use recent runs and keep probing only on asks (11-15).
    #[test]
    fn test_routes_follow_recent_runs_and_probe_without_counting_gate_checks() {
        let dir = std::env::temp_dir().join(format!("devhub-test-routes-{}", std::process::id()));
        let (m, ..) = master(&dir);
        {
            let mut s = m.sched.lock().unwrap();
            for _ in 0..4 {
                s.record_run("test:recent:lib", "test", 400_000);
                s.record_run("native:test:recent:lib", "test", 5_000);
            }
            for ms in [20_000, 30_000, 40_000, 200_000, 200_000] { s.record_run("test:recent:lib", "test", ms); }
            for ms in [120_000, 130_000, 136_000, 140_000, 150_000] { s.record_run("native:test:recent:lib", "test", ms); }
            assert!(!super::super::client::test_route(false, s.class_run_median("test:recent:lib", "test"), s.class_run_median("native:test:recent:lib", "test")).0, "the retained old runs would still pick cargo");
            assert_eq!(s.class_run_median_last("test:recent:lib", "test", 0), None, "an empty window has no measure");
            assert_eq!(s.class_run_median_last("native:test:recent:lib", "test", 2), Some(145_000), "an even recent window averages its middle pair");
            for class in ["test:probe:lib", "test another lib"] {
                s.record_run(class, "test", 200_000);
                s.record_run(&format!("native:{class}"), "test", 100_000);
            }
            s.record_run("test:own:lib", "test", 80_000);
            s.record_run("native:test:own:lib", "test", 100_000);
            s.record_run("test:own-unmeasured:lib", "test", 80_000);
        }
        let ask = |class: &str, own: bool| {
            let answer = serve(&m, "stats", &format!("stats route test {class} {own}"));
            let v = makepad_strict_json::parse_depth(answer.as_bytes(), 8).expect("stats route answers JSON");
            (v.get("jit").and_then(|v| v.as_bool()).expect("stats route names its choice"), v.get("why").and_then(|v| v.as_str()).expect("stats route explains its choice").to_string())
        };
        let (jit, why) = ask("test:recent:lib", false);
        assert!(jit && why.contains("Relax 40s") && why.contains("cargo 2m16s"), "the last five runs of each side restore Relax and name both medians: {why}");
        for asked in 1..=2 * ROUTE_PROBE_EVERY {
            for class in ["test:probe:lib", "test another lib"] {
                for _ in 0..=ROUTE_PROBE_EVERY {
                    let (jit, why) = m.test_route("test", class, false);
                    assert!(!jit && !why.contains("probe"), "gate checks always allow the measured cargo route, even on a probe's turn: {class}, ask {asked}: {why}");
                }
                let (jit, why) = ask(class, false);
                let probe = asked % ROUTE_PROBE_EVERY == 0;
                assert_eq!(jit, probe, "only every fifth ask probes; gate checks and other classes never advance its count: {class}, ask {asked}: {why}");
                assert_eq!(why.contains("a probe: every 5th run"), probe, "a probe explains why it uses Relax: {class}, ask {asked}: {why}");
                assert!(why.contains("cargo 1m40s") && why.contains("Relax 3m20s"), "both normal and probe routes name both medians: {why}");
            }
        }
        assert!(ask("test:own:lib", false).0, "a 20% cargo gain leaves an ordinary class on Relax");
        assert!(!ask("test:own:lib", true).0, "the master's route honors the own-crate default");
        for _ in 0..=ROUTE_PROBE_EVERY {
            let (jit, why) = ask("test:own-unmeasured:lib", true);
            assert!(!jit && why.contains("no cargo measurement yet"), "an own crate with no cargo measure keeps measuring cargo, without probes: {why}");
            let (jit, why) = ask("test:no-measure:lib", true);
            assert!(jit && why.contains("no Relax measurement yet"), "an own crate with no Relax measure still measures Relax first: {why}");
        }
        assert!(!dir.join("native.jsonl").exists(), "asking for a route, including a Relax probe, writes no native verdict");
        // A restart in the middle of a run keeps its route (11-25): the master restarted between a
        // lane's route ask and its gate check, and the new one, its runs not yet read back from
        // costs.jsonl, judged the cargo route the old one had granted from no measure and refused
        // the run. A route judges every run on disk, the first one after a restart included.
        std::fs::create_dir_all(&dir).unwrap();
        let rec = |class: &str, ms: u64| format!("{{\"class\":\"{class}\",\"kind\":\"test\",\"node\":\"a\",\"wall_ms\":{ms},\"run_ms\":{ms},\"how\":\"released\"}}\n");
        std::fs::write(dir.join("costs.jsonl"), (0..5).flat_map(|_| [rec("test:restarted:lib", 160_000), rec("native:test:restarted:lib", 61_000)]).collect::<String>()).unwrap();
        let (jit, granted) = ask("test:restarted:lib", false);
        assert!(!jit && granted.contains("cargo 1m01s") && granted.contains("Relax 2m40s"), "a route asked before any pump judges the runs on disk: {granted}");
        let (restarted, ..) = master(&dir);
        assert_eq!(restarted.test_route("test", "test:restarted:lib", false), (false, granted), "the restarted master's gate check, before its first pump, judges the runs the route it checks was granted by");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancelled_run_is_not_its_class_measure() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-cancelled-cost-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, ..) = master(&dir);
        let rec = |wall: u64, how: &str| format!("{{\"class\":\"test:hang\",\"kind\":\"test\",\"node\":\"a\",\"wall_ms\":{wall},\"run_ms\":{wall},\"how\":\"{how}\"}}\n");
        std::fs::write(dir.join("costs.jsonl"), [rec(3_065_000, "cancelled"), rec(3_000_000, "expired"), rec(375_000, "released")].concat()).unwrap();
        m.refresh_costs();
        let s = m.sched.lock().unwrap();
        assert_eq!(s.class_median("test:hang", "test"), Some(375_000), "a hang let run till cancelled says nothing of how long the class runs");
        assert_eq!(s.class_run_median("test:hang", "test"), Some(375_000));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A hub build its restart answer measured is its class's measure, once per build.
    #[test]
    fn a_measured_hub_build_is_its_class_measure_once() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-hub-build-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, ..) = master(&dir);
        let b = super::super::HubMeasure { end_ms: 5_000, wall_ms: 150_000, cpu_s: Some(900.0), peak_gb: Some(3.0) };
        m.ledger_hub_build("n1", &b);
        m.ledger_hub_build("n1", &b);
        let text = std::fs::read_to_string(dir.join("costs.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        m.refresh_costs();
        let mut r = Req::new("devhub", Kind::Build);
        r.class = super::super::sched::HUB_BUILD.into();
        assert!(m.sched.lock().unwrap().measured_ram(&r, None, None).is_some_and(|gb| (gb - 3.6).abs() < 1e-9), "its peak and a fifth");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A box's hub build lease is room there and nothing on the node: its grant sends no
    /// `lease-start`, the box's beat does not name it, its end sends no `lease-end` and leaves no
    /// cost row (its class's measure is its hub's restart answer).
    #[test]
    fn a_hub_build_lease_is_room_on_its_box_and_nothing_on_the_node() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-hub-room-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, _clock, _recs) = master(&dir);
        m.refresh(&[("node-a".to_string(), "192.0.2.89:8797".to_string())]);
        let mut r = Req::new(&format!("{}-node-a", super::super::sched::HUB_BUILD), Kind::Build);
        r.class = super::super::sched::HUB_BUILD.into();
        r.master = true;
        r.node = Some("node-a".into());
        let l = serve(&m, "lease", &r.to_json());
        assert!(l.contains("\"state\":\"granted\""), "{l}");
        let id = l.split("\"id\":\"").nth(1).unwrap().split('"').next().unwrap().to_string();
        m.beat_node("node-a");
        assert!(serve(&m, "release", &id).contains(&id));
        let calls = node.calls.lock().unwrap().clone();
        assert!(!calls.iter().any(|c| matches!(c.1.as_str(), "lease-start" | "lease-end") || (c.1 == "lease-beat" && c.2.contains(&id))), "{calls:?}");
        let costs = std::fs::read_to_string(dir.join("costs.jsonl")).unwrap_or_default();
        assert!(!costs.contains(super::super::sched::HUB_BUILD), "{costs}");
        assert!(std::fs::read_to_string(dir.join("leases.jsonl")).unwrap().contains(&format!("\"id\":\"{id}\"")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lane's JIT built on one box runs a test lease granted on another (a lane's JIT only on the
    /// box that built it put its tests on a bench box, and another lane's timed run waited 22 min
    /// behind them, 11-07): the master copies it there at the grant from the box that built it, the
    /// run finds it at `$MAKEPAD_LOADER`, and the box keeps it by its key: its next lease copies
    /// nothing.
    #[cfg(unix)]
    #[test]
    fn a_lane_jit_built_on_one_box_runs_a_test_lease_granted_on_another() {
        use super::super::exec::{BoxLook, Exec, Opts};
        use super::super::jitstore::{Snapshot, Store};
        let dir = std::env::temp_dir().join(format!("devhub-lease-jit-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        let hub = |name: &str| {
            let conf = super::super::caps::LeaseConf::parse(&format!("work = {}\n", dir.join(name).join("work").display()), &dir.join(name));
            Exec::new(name, conf, dir.join(name).join("leases"), Opts { scopes: Some(false), watch_memory: false, watch_wm: false, box_look: Some(BoxLook::quiet()), ..Opts::default() }, Arc::new(|_| {}))
        };
        let (built_on, granted_on) = (hub("box-a"), hub("box-b"));
        // the lane's JIT, built on box-a: a script past two copy chunks
        let id = "0123456789abcdef01234567";
        let mut text = "#!/bin/sh\necho \"the lane's Relax: $*\"\nexit 0\n".to_string();
        text.push_str(&"#".repeat(super::super::jitstore::COPY_CHUNK * 2));
        std::fs::write(dir.join("jit"), text).unwrap();
        Store::new(&built_on.conf().work).keep(id, &dir.join("jit")).unwrap();
        let reads = Arc::new(AtomicU64::new(0));
        let (a, b, r) = (built_on.clone(), granted_on.clone(), reads.clone());
        let ask: Ask = Arc::new(move |node: &str, service: &str, line: &str| {
            let x = if node == "box-a" { &a } else { &b };
            if service == "jit-read" { r.fetch_add(1, Ordering::SeqCst); }
            Ok(match service {
                // box-a is a bench box: it keeps its quiet window for timed work
                "caps" => vec![super::super::Caps {
                    features: super::super::FEATURES.iter().map(|&f| f.into()).collect(), node: node.into(), arch: "x86_64".into(), os: "linux".into(), cores: 16, ram_gb: 64.0, ram_avail_gb: 50.0, disk_free_gb: 300.0, disk_total_gb: 1000.0, disk_floor_gb: 25.0, timed: true,
                    role: Some(if node == "box-a" { super::super::Role::Bench } else { super::super::Role::Pool }),
                    jit_store: Some(Arc::new(Snapshot { compiler: "rustc-1".into(), ..Store::new(&x.conf().work).snapshot() })),
                    ..Default::default()
                }.to_json()],
                _ => x.handle(service, line),
            })
        });
        let m = Arc::new(LeaseMaster::new("mac", dir.join("home"), ask, Arc::new(|_| {}), Arc::new(|| 1_000), None, true));
        let boxes = [("box-a".to_string(), "192.0.2.89:8797".to_string()), ("box-b".to_string(), "192.0.2.90:8797".to_string())];
        m.refresh(&boxes);
        let test_lease = || {
            let mut r = Req::new("lanex", Kind::Test);
            r.loader = Some(id.into());
            let l = serve(&m, "lease", &r.to_json());
            assert!(l.contains("\"state\":\"granted\"") && l.contains("\"box-b\""), "{l}");
            l.split("\"id\":\"").nth(1).unwrap().split('"').next().unwrap().to_string()
        };
        let lease = test_lease();
        assert!(Store::new(&granted_on.conf().work).snapshot().ids.iter().any(|held| held == id), "box-b keeps it by its key");
        assert_eq!(reads.load(Ordering::SeqCst), 3, "its three chunks");
        let argv = ["sh", "-c", "\"$MAKEPAD_LOADER\" ran on box-b"].join("\0");
        let run = granted_on.handle("lease-run", &format!("{lease} . {}", makepad_network::digest::base64_encode(argv.as_bytes())));
        let n = makepad_strict_json::parse(run[0].as_bytes()).ok().and_then(|v| v.get("n").and_then(super::super::num)).unwrap_or_else(|| panic!("{run:?}")) as u32;
        let (mut out, mut off, mut exit) = (Vec::new(), 0u64, None);
        for _ in 0..300 {
            let a = granted_on.handle("lease-log", &format!("{lease} {n} {off}"));
            let v = makepad_strict_json::parse(a[0].as_bytes()).unwrap();
            out.extend(super::super::exec::b64_decode(v.get("data").and_then(|d| d.as_str()).unwrap()).unwrap());
            off = v.get("off").and_then(super::super::num).unwrap() as u64;
            exit = v.get("exit").and_then(super::super::num);
            if exit.is_some() { break; }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!((String::from_utf8_lossy(&out).trim(), exit), ("the lane's Relax: ran on box-b", Some(0.0)));
        let costs = std::fs::read_to_string(dir.join("home/costs.jsonl")).unwrap();
        assert!(costs.contains("{\"class\":\"jit-copy\",\"kind\":\"\",\"node\":\"box-b\",\"from\":\"box-a\""), "{costs}");
        assert!(serve(&m, "release", &lease).contains(&lease));
        m.refresh(&boxes);
        let next = test_lease();
        assert_eq!(reads.load(Ordering::SeqCst), 3, "its next lease there copies nothing");
        serve(&m, "release", &next);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wm_drain_capture_delivers_jit_cause_flight_path_and_keeps_end_parked_for_own_legs() {
        let dir = std::env::temp_dir().join(format!("devhub-wm-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hosts = [("node-a".to_string(), "192.0.2.1:8797".to_string())];
        let blocked = dir.join("agent-notes.jsonl");
        let saved = || std::fs::read_to_string(dir.join("leases.live")).unwrap();
        let drain = "test lease L1 of lane-a (its windows)";
        let late = 121_001;
        let (m, node, clock, _) = master(&dir);
        m.refresh(&hosts);
        let mut r = Req::new("lane-a", Kind::Test);
        r.agent = Some("agent-a".into());
        r.est_min = Some(1.0);
        assert!(serve(&m, "lease", &r.to_json()).contains("\"state\":\"granted\""));
        std::fs::create_dir(&blocked).unwrap();
        *node.jits.lock().unwrap() = vec![42];
        *node.wm_drain.lock().unwrap() = drain.into();
        *node.capture_cause.lock().unwrap() = "compile error: fixture".into();
        clock.store(late, Ordering::SeqCst);
        m.sched.lock().unwrap().beat("L1", late);
        m.refresh(&hosts);
        assert!(m.owner_word("L1").unwrap().contains("compile error: fixture"), "a lane can edit its parked Relax");
        assert_eq!(m.sched.lock().unwrap().get("L1").unwrap().state, State::Granted);
        assert!(!saved().contains("\"wm_wait\""), "failed note writes must leave delivery outstanding");
        drop(m);
        std::fs::remove_dir(&blocked).unwrap();

        let restart = || {
            let (m, node, clock, _) = master_at(&dir, late);
            node.known.lock().unwrap().push("L1".into());
            *node.jits.lock().unwrap() = vec![42];
            *node.wm_drain.lock().unwrap() = drain.into();
            m.refresh(&hosts);
            m.pump();
            (m, node, clock)
        };
        let count_captures = |n: &FakeNode| n.calls.lock().unwrap().iter().filter(|(_, svc, line)| svc == "cmd" && line.starts_with(r#"{"cmd":"capture""#)).count();
        let (m2, node2, _) = restart();
        assert_eq!(count_captures(&node2), 1);
        let word = m2.owner_word("L1").unwrap();
        for expected in ["node-a's WM update waits on you", "Relax app 42: blocked: main waits", "capture node-a:/c/a.txt",
            "flight node-a:/c/a.mkpf", "it waits in", "stacks and processes: `devhub job result L1`",
            "end your lease with `devhub release L1`; that frees node-a"] {
            assert!(word.contains(expected), "{word}");
        }
        assert!(!word.contains("devhub cancel") && !word.contains("devhub lease release"), "{word}");
        for agent in ["agent-a", "main"] {
            let notes = crate::notes::take(&dir, agent);
            assert_eq!(notes.iter().map(|(_, line)| line.as_str()).collect::<Vec<_>>(), [word.as_str()], "{agent}");
        }
        let log = std::fs::read_to_string(dir.join("lease-logs/L1.log")).unwrap();
        assert!(log.contains("pid 7:") && log.contains("std::sys::os::futex_wait"), "{log}");
        assert!(saved().contains("\"wm_wait\""));
        drop(m2);

        let (m3, node3, clock3) = restart();
        assert_eq!(count_captures(&node3), 0);
        assert_eq!(m3.owner_word("L1").as_ref(), Some(&word));
        assert_eq!(m3.sched.lock().unwrap().get("L1").unwrap().state, State::Granted);
        for agent in ["agent-a", "main"] { assert!(crate::notes::take(&dir, agent).is_empty(), "{agent}"); }

        // The mock holder finishes its lease before the unattended leg takes the same box.
        assert!(serve(&m3, "release", "L1").contains("L1"));
        let mut leg = Req::new("lane-b", Kind::Test);
        leg.est_min = Some(1.0);
        leg.agent = Some("devhub-jitlegs".into());
        let reply = serve(&m3, "lease", &leg.to_json());
        assert!(reply.contains("\"id\":\"L2\"") && reply.contains("\"state\":\"granted\""), "{reply}");
        *node3.capture_cause.lock().unwrap() = "compile error: fixture".into();
        *node3.wm_drain.lock().unwrap() = "test lease L2 of lane-b (its windows)".into();
        clock3.store(late + 120_001, Ordering::SeqCst);
        m3.sched.lock().unwrap().beat("L2", late + 120_001);
        m3.refresh(&hosts);
        assert_eq!(m3.sched.lock().unwrap().get("L2").unwrap().state, State::Ended("hung".into()));
        for agent in ["devhub-jitlegs", "main"] {
            assert!(!crate::notes::take(&dir, agent).iter().any(|(_, l)| l.contains("waits on you")), "{agent}: a parked leg already ended");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A stalled leg devhub runs whose JIT's capture finds it parked at code that did not compile
    /// ends as hung with that cause; a lane's lease parked the same stays for its lane to edit,
    /// and a leg whose JIT only waits stays too.
    #[test]
    fn a_stalled_own_leg_parked_at_a_compile_error_ends() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-parked-leg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, _clock, _recs) = master(&dir);
        m.refresh(&[("node-a".to_string(), "192.0.2.89:8797".to_string())]);
        let mut leg = Req::new("jitlegs-nocodegen", Kind::Test);
        leg.agent = Some("devhub-jitlegs".into());
        serve(&m, "lease", &leg.to_json());
        *node.jits.lock().unwrap() = vec![42];
        let state = |id: &str| m.sched.lock().unwrap().get(id).map(|l| (match &l.state { State::Ended(how) => format!("ended {how}"), x => x.as_str().to_string() }, l.reason.clone())).unwrap();
        m.capture("L1", "node-a", "L1 running 9m against its measured 3m46s");
        assert_eq!(state("L1").0, "granted", "a Relax Compiler that only waits may go on");
        *node.capture_cause.lock().unwrap() = "compile error: a.rs:1:2: E0308: mismatched types".into();
        m.capture("L1", "node-a", "L1 running 9m against its measured 3m46s");
        assert_eq!(state("L1"), ("ended hung".to_string(), "its Relax Compiler parked (compile error: a.rs:1:2: E0308: mismatched types): no one edits or resumes a leg devhub runs".to_string()));
        serve(&m, "lease", &Req::new("lane", Kind::Test).to_json());
        assert_eq!(state("L2").0, "granted", "{:?}", state("L2"));
        m.capture("L2", "node-a", "L2 running 9m against its measured 3m46s");
        assert_eq!(state("L2").0, "granted", "a lane edits its own code");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stalled leg devhub runs keeps its node's look at its processes in its kept log, and ends
    /// hung once that capture is in, naming where it waited, its last step and its capture: a
    /// jitlegs leg's hung fixture stub was read by hand (L634083, 11-08).
    #[test]
    fn a_hung_leg_ends_naming_where_it_waited_and_its_capture() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-hung-leg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, ..) = master(&dir);
        m.refresh(&[("node-a".to_string(), "192.0.2.89:8797".to_string())]);
        let mut leg = Req::new("jitlegs-full-a", Kind::Test);
        leg.agent = Some("devhub-jitlegs".into());
        serve(&m, "lease", &leg.to_json());
        m.sched.lock().unwrap().set_info("L1", r#"{"idle_s":600}"#, 1_000);
        m.pump();
        let log = dir.join("lease-logs/L1.log");
        let (how, why) = m.sched.lock().unwrap().get("L1").map(|l| (format!("{:?}", l.state), l.reason.clone())).unwrap();
        assert_eq!(how, format!("{:?}", State::Ended("hung".into())), "{why}");
        assert_eq!(why, format!("every process idle (under 5% of a core, no I/O) for 10m00s; it waits in `sh > bash land_gate.sh full-a > sleep 3600` (pid 7, for 9m50s); its last step line `STEP fuzz 47 s [1-2]`; its tests running for over a minute: b::slow; its capture: devhub job result L1 ({})", log.display()));
        let kept = std::fs::read_to_string(&log).unwrap();
        assert!(kept.contains("== node-a: its processes and last lines when it stalled (") && kept.contains("pid 7: sleep 3600\n"), "{kept}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stalled lease's JIT leaves every thread's stack in the lease's kept log, once however
    /// often the stall is said, and the lease's last lines go after them at its end.
    #[test]
    fn a_stall_keeps_every_threads_stack_once_before_the_last_lines() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-stall-stacks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, _clock, recs) = master(&dir);
        m.refresh(&[("node-a".to_string(), "192.0.2.89:8797".to_string())]);
        serve(&m, "lease", &Req::new("gapx", Kind::Build).to_json());
        *node.jits.lock().unwrap() = vec![42, 43];
        m.capture("L1", "node-a", "L1 running 20m against its kind's 5m");
        m.capture("L1", "node-a", "the same stall said again after a master restart");
        let log = std::fs::read_to_string(dir.join("lease-logs/L1.log")).unwrap();
        assert_eq!(log.matches("== Relax app 42 on node-a: every thread's stack").count(), 1, "{log}");
        assert!(log.contains("its capture node-a:/c/a.txt") && log.contains("futex_wait"), "{log}");
        assert_eq!(node.calls.lock().unwrap().iter().filter(|(n, s, l)| n == "node-a:42" && s == "cmd" && l.contains("\"stacks\"")).count(), 1);
        for (head, cmd) in [("where it waits (why-hung)", "\"why-hung\""), ("its threads", "\"threads\""), ("its tier log (why-tier stuck)", "\"why-tier stuck\"")] {
            assert_eq!(log.matches(&format!("== Relax app 42 on node-a: {head}\n")).count(), 1, "{head} kept once: {log}");
            assert_eq!(node.calls.lock().unwrap().iter().filter(|(n, s, l)| n == "node-a:42" && s == "cmd" && l.contains(cmd)).count(), 1, "{cmd} asked once");
        }
        assert!(recs.lock().unwrap().iter().any(|r| r.sev == Sev::Err && r.line.contains("Relax app 42: blocked: main waits (node-a:/c/a.txt; every thread's stack: devhub job result L1)")));
        let (_, native) = log.split_once("== Relax app 43 on node-a: every thread's stack").expect("native process heading");
        assert!(native.contains("its threads as the OS sees them)\npid 43\n  1x worker S futex_wait\n"), "{native}");
        {
            let calls = node.calls.lock().unwrap();
            assert_eq!(calls.iter().filter(|(n, s, l)| n == "node-a" && s == "procview" && l == "procview 43").count(), 1);
            let cmds: Vec<_> = calls.iter().filter(|(n, s, _)| n == "node-a:43" && s == "cmd")
                .map(|(_, _, l)| makepad_strict_json::parse(l.as_bytes()).unwrap().get("cmd").unwrap().as_str().unwrap().to_string()).collect();
            assert_eq!(cmds, ["capture", "stacks", "capture"], "the native process gets no follow-up Relax commands");
        }
        // stacks an older hub kept are not taken again
        std::fs::write(dir.join("lease-logs/L9.log"), "== JIT 42 on node-a: every thread's stack when it stalled (x); its capture node-a:/c/a.txt\n").unwrap();
        assert_eq!(m.keep_stacks("L9", "node-a", 42, "stalled", "/c/a.txt"), "");
        assert_eq!(node.calls.lock().unwrap().iter().filter(|(n, s, l)| n == "node-a:42" && s == "cmd" && l.contains("\"stacks\"")).count(), 1);
        *node.jits.lock().unwrap() = vec![42];
        // a live session far past its class's peak: its JITs' memory over time and where it is,
        // kept beside its lease's log while it lives, the warning naming it (W18087, 11-24)
        let why = "holds 20.0 GB, 3.1 times its class's measured peak of 6.5 GB";
        m.record_memory("L1", "node-a", why);
        let kept = dir.join("lease-logs/L1.memory.log");
        let rec = std::fs::read_to_string(&kept).unwrap();
        for (head, cmd) in [("its memory over time (mem timeline)", r#"{"cmd":"mem timeline"}"#), ("where its memory is (memory)", r#"{"cmd":"memory"}"#)] {
            assert!(rec.contains(&format!("== Relax app 42 on node-a: {head}, when it {why}\n{{\"id\":\"G1\",\"ok\":true}}\n")), "{rec}");
            assert_eq!(node.calls.lock().unwrap().iter().filter(|(n, s, l)| n == "node-a:42" && s == "cmd" && l == cmd).count(), 1, "{cmd} asked once");
        }
        let said = format!("L1 build@node-a of gapx: {why}; its Relax apps' memory over time and where it is, recorded while it lives: {}", kept.display());
        assert!(recs.lock().unwrap().iter().any(|r| r.sev == Sev::Warn && r.line == said), "the warning names it: {said}");
        *node.end_answer.lock().unwrap() = Some("{\"ended\":\"L1\",\"killed\":[],\"freed_mb\":0,\"recovered\":null,\"leak\":[],\"tail\":\"run 1: still running\\nrunning for over a minute: a::hung\\n\"}".into());
        assert!(serve(&m, "cancel", "L1 by=test").contains("\"kept_tail\":true"));
        let log = std::fs::read_to_string(dir.join("lease-logs/L1.log")).unwrap();
        assert!(log.find("futex_wait").unwrap() < log.find("a::hung").unwrap(), "{log}");
        // a test session released while its call runs past its measure keeps all that first; one
        // released between calls, or inside its measure, keeps nothing (a hub that runs checkouts
        // runs live sessions)
        #[cfg(feature = "checkout")]
        {
            *node.end_answer.lock().unwrap() = None;
            for _ in 0..3 { m.sched.lock().unwrap().record_node_cost("test", "test", "node-a", 60_000); }
            let mut r = Req::new("live-w1", Kind::Test);
            r.live = true;
            m.refresh(&["node-a", "node-b", "node-c"].map(|n| (n.to_string(), "192.0.2.89:8797".to_string())));
            let ids: Vec<String> = (0..3).map(|_| { let a = serve(&m, "lease", &r.to_json()); assert!(a.contains("\"state\":\"granted\""), "{a}"); makepad_strict_json::parse(a.as_bytes()).unwrap().get("id").and_then(|i| i.as_str()).unwrap().to_string() }).collect();
            for t in [30_000, 60_001] {
                _clock.store(1_000 + t, Ordering::SeqCst);
                for id in &ids { assert!(serve(&m, "beat", id).contains("\"state\":\"granted\""), "{id} beats"); }
            }
            m.live_idle(&ids[1]);
            m.sched.lock().unwrap().live_call_began(&ids[2], 1_000 + 30_000);
            let whys = || node.calls.lock().unwrap().iter().filter(|(_, s, _)| s == "lease-why").count();
            let before = whys();
            for id in &ids { assert!(m.release_live(id), "{id} was open"); }
            assert_eq!(whys(), before + 1, "only the call past its measure is looked at");
            let kept = std::fs::read_to_string(dir.join(format!("lease-logs/{}.log", ids[0]))).unwrap();
            let on = m.sched.lock().unwrap().get(&ids[0]).and_then(|l| l.node.clone()).unwrap();
            assert!(kept.contains(&format!("== {on}: its processes and last lines when it stalled ({} test@{on} of live-w1 released while its live call ran 1m00s against its class's measured 1m00s)", ids[0])) && kept.contains(&format!("== Relax app 42 on {on}: where it waits (why-hung)\n")), "{kept}");
            for id in &ids { assert!(matches!(m.sched.lock().unwrap().get(id).map(|l| l.state.clone()), Some(State::Ended(_))), "{id} ended"); }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cancel's end asks its node how far the last run got and keeps that under the lease's id;
    /// the node hears `released` either way. A plain release asks for nothing.
    #[test]
    fn a_cancel_keeps_how_far_the_run_got() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-cancel-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, _, recs) = master(&dir);
        m.refresh(&[("node-a".to_string(), "192.0.2.89:8797".to_string())]);
        serve(&m, "lease", &Req::new("gapx", Kind::Build).to_json());
        *node.end_answer.lock().unwrap() = Some("{\"ended\":\"L1\",\"killed\":[],\"freed_mb\":0,\"recovered\":null,\"leak\":[],\"tail\":\"run 1: still running\\nrunning for over a minute: a::hung\\n\"}".into());
        let answer = serve(&m, "cancel", "L1 by=test");
        assert!(answer.contains("\"kept_tail\":true"), "{answer}");
        // whoever said `by=` cancelled it, not the user (whose cancel keeps the lane off the node)
        let said: Vec<String> = recs.lock().unwrap().iter().filter(|r| r.line.contains("L1") && r.line.contains("cancelled by")).map(|r| r.line.clone()).collect();
        assert!(!said.is_empty() && said.iter().all(|l| l.contains("cancelled by test")), "{said:?}");
        assert!(std::fs::read_to_string(dir.join("lease-logs/L1.log")).unwrap().contains("a::hung"));
        let ends = |id: &str| node.calls.lock().unwrap().iter().filter(|(_, s, l)| s == "lease-end" && l.contains(id)).map(|(_, _, l)| l.clone()).collect::<Vec<_>>();
        assert_eq!(ends("L1"), [r#"lease-end L1 released {"tail":true}"#]);
        *node.end_answer.lock().unwrap() = None;
        serve(&m, "lease", &Req::new("gapy", Kind::Build).to_json());
        let answer = serve(&m, "release", "L2");
        assert!(answer.contains("\"kept_tail\":false"), "{answer}");
        assert_eq!(ends("L2"), ["lease-end L2 released"]);
        assert!(!dir.join("lease-logs/L2.log").exists());
        // a failed run's whole output is kept, read in the hub's chunks before the lease's end:
        // its release answer's last 64 KB cut a 26-min run's start, and with it the failing
        // targets (L1473985, 11-20); a run that failed early in 200 KB of output is kept whole
        let mut log = b"     Running tests/early.rs\nthread 'early_failure' panicked at tests/early.rs:3:5:\nEARLY-FAILURE-MARK\n".to_vec();
        while log.len() < 200_000 { log.extend_from_slice(b"test a_passing_test_with_a_long_name ... ok\n"); }
        log.extend_from_slice(b"test result: ok. 4000 passed; 0 failed\n");
        *node.failed_run.lock().unwrap() = Some(log.clone());
        *node.end_answer.lock().unwrap() = Some("{\"ended\":\"L3\",\"killed\":[],\"freed_mb\":0,\"recovered\":null,\"leak\":[],\"failed_tests\":\"its last 64 KB\\n\"}".into());
        serve(&m, "lease", &Req::new("gapz", Kind::Test).to_json());
        serve(&m, "release", "L3");
        let kept = std::fs::read(dir.join("lease-logs/L3.log")).unwrap();
        let head = b"== run 1 on node-a: its whole output (";
        assert!(kept.starts_with(head) && kept.windows(log.len()).any(|w| w == log.as_slice()), "the whole run, its early failure first: {} bytes kept", kept.len());
        assert!(!String::from_utf8_lossy(&kept).contains("its last 64 KB"), "the release answer's tail is not kept beside the whole run");
        let calls = node.calls.lock().unwrap().iter().filter(|(_, _, l)| l.contains("L3")).map(|(_, s, _)| s.clone()).collect::<Vec<_>>();
        assert!(calls.iter().rposition(|s| s == "lease-log") < calls.iter().position(|s| s == "lease-end"), "read before its end: {calls:?}");
        assert_eq!(calls.iter().filter(|s| *s == "lease-log").count(), log.len().div_ceil(super::super::exec::LOG_CHUNK) + 1, "in the hub's chunks, to the empty one");
        // what its tests kept comes back with its result, read before its end removes it on its
        // box (nodes hold no state: 700 such folders stood in one box's target, 11-26), and its
        // kept log says where; a lease that kept nothing keeps nothing here
        assert!(!dir.join("lease-logs/L2.artifacts").exists() && !dir.join("lease-logs/L3.artifacts").exists());
        *node.failed_run.lock().unwrap() = None;
        *node.end_answer.lock().unwrap() = None;
        *node.artifacts.lock().unwrap() = vec![("grab.png".into(), b"PNG".to_vec()), ("sub/diff.txt".into(), b"diff".to_vec())];
        serve(&m, "lease", &Req::new("gapw", Kind::Test).to_json());
        serve(&m, "release", "L4");
        let kept = dir.join("lease-logs/L4.artifacts");
        assert_eq!((std::fs::read(kept.join("grab.png")).unwrap(), std::fs::read(kept.join("sub/diff.txt")).unwrap()), (b"PNG".to_vec(), b"diff".to_vec()), "its files, under the folder's own name");
        let said = std::fs::read_to_string(dir.join("lease-logs/L4.log")).unwrap();
        assert!(said.contains(&format!("== its test artifacts from node-a: 2 files (0.0 MB) in {}", kept.display())), "{said}");
        let calls = node.calls.lock().unwrap().iter().filter(|(_, _, l)| l.contains("L4")).map(|(_, s, _)| s.clone()).collect::<Vec<_>>();
        assert!(calls.iter().rposition(|s| s == "get-read") < calls.iter().position(|s| s == "lease-end"), "read before its end: {calls:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The idle verdict reaches whoever holds the lease through its beat, not the inbox alone,
    /// with where its stacks are; and its holder may hand the running lease to the master's own
    /// work (a job that follows the run), after which the holder's end no longer ends it.
    #[test]
    fn an_idle_leases_beat_says_so_and_its_holder_may_hand_it_over() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-idle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, ..) = master(&dir);
        m.refresh(&[("node-a".to_string(), "192.0.2.89:8797".to_string())]);
        let mut r = Req::new("gapx", Kind::Build);
        r.holder = Some(std::process::id());
        serve(&m, "lease", &r.to_json());
        assert!(!serve(&m, "beat", "L1").contains("\"idle\""));
        m.sched.lock().unwrap().set_info("L1", r#"{"idle_s":600}"#, 1_000);
        let beat = serve(&m, "beat", "L1");
        assert!(beat.contains("\"state\":\"granted\"") && beat.contains("\"idle\":\"") && beat.contains("every process idle"), "{beat}");
        assert!(beat.contains("\"hung\":true") && beat.contains("its stacks: `devhub job result L1`"), "the idle verdict, its client's cue: {beat}");
        let other = std::process::id() + 1;
        assert!(m.adopt("L1", other, "J1").unwrap_err().contains("not held by"), "only its holder hands it over");
        assert_eq!(m.adopt("L1", std::process::id(), "J2").map(|(node, _)| node), Ok("node-a".to_string()));
        assert!(m.sched.lock().unwrap().holders_gone(&|_| false).is_empty(), "its holder's end no longer ends it");
        assert!(std::fs::read_to_string(dir.join("leases.live")).unwrap().contains("\"master\":true"), "a restarted master's job takes it back");
        assert!(m.adopt("L1", std::process::id(), "J2").is_err(), "handed over once");
        m.sched.lock().unwrap().set_info("L1", r#"{"idle_s":0}"#, 1_000);
        assert!(!serve(&m, "beat", "L1").contains("\"idle\""), "it works again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "checkout")]
    #[test]
    fn priority_lanes_include_their_active_live_tests() {
        use crate::state::{Doc, LaneRec, Live};

        let session = |id: &str, lane: &str, state: &str, test| Live {
            id: id.into(), lane: lane.into(), state: state.into(), test, ..Default::default()
        };
        let mut d = Doc {
            lanes: vec![
                LaneRec { name: "alpha".into(), state: "live".into(), waited: true, ..Default::default() },
                LaneRec { name: "beta".into(), state: "live".into(), ..Default::default() },
            ].into(),
            lives: vec![
                session("W7", "alpha", "running", true),
                session("W8", "beta", "running", true),
                session("W9", "alpha", "running", false),
                session("W10", "alpha", "ended", true),
            ].into(),
            ..Default::default()
        };
        let expected = HashSet::from([String::from("alpha"), String::from("live-W7")]);
        let (interactive, first) = priority_lanes(&d);
        assert_eq!(interactive, expected, "a waited lane and its active live test");
        assert!(first.is_empty(), "waiting does not put the lane first");
        d.lanes[0].first = true;
        assert_eq!(priority_lanes(&d).1, expected, "a lane put first and its active live test");
    }

    /// A live session's box hears each change of its state: a call weighs its runs as interactive
    /// work, the end of its last call as background work (an idle session that spins slows no
    /// gate beside it, 11-06). A call already running says nothing again.
    #[test]
    fn a_live_sessions_box_weighs_it_by_its_calls() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-weigh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, ..) = master(&dir);
        m.refresh(&[("node-a".to_string(), "192.0.2.89:8797".to_string())]);
        let mut r = Req::new("livex", Kind::Test);
        r.live = true;
        assert!(serve(&m, "lease", &r.to_json()).contains("\"state\":\"granted\""));
        let weighs = || node.calls.lock().unwrap().iter().filter(|c| c.1 == "lease-weight").map(|c| c.2.clone()).collect::<Vec<_>>();
        m.live_idle("L1");
        m.live_idle("L1");
        assert_eq!(m.live_admit("L1"), Ok(()));
        assert_eq!(m.live_admit("L1"), Ok(()));
        m.live_idle("L1");
        assert_eq!(weighs(), ["lease-weight L1 idle", "lease-weight L1 call", "lease-weight L1 idle"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lease past its grant is held to it on its box while interactive work wants the box, and
    /// let go once none does (`lease-weight <id> grant [<cores>]`), each said once: a fast gate
    /// measured 9.8 cores on a grant of 8 beside a person's session (11-27).
    #[test]
    fn an_overrun_lease_receives_grant_weight_calls_while_interactive_work_runs() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-grant-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (mut m, node, ..) = master(&dir);
        Arc::get_mut(&mut m).unwrap().ensure_rev = Some(Arc::new(|_, _, _, pin, _| Ok(pin.sha.clone())));
        m.refresh(&[("node-a".to_string(), "192.0.2.89:8797".to_string())]);
        let mut gate = Req::new("landq-fast", Kind::Test);
        (gate.cores, gate.priority) = (Some(8.0), super::super::Priority::Interactive);
        let answer = serve(&m, "lease", &gate.to_json());
        assert!(answer.contains("\"state\":\"granted\""), "{answer}");
        let caps = super::super::Caps { features: super::super::FEATURES.iter().map(|&f| f.into()).collect(), node: "node-a".into(), arch: "x86_64".into(), os: "linux".into(), cores: 16, ram_gb: 64.0, ram_avail_gb: 50.0, disk_free_gb: 300.0, disk_total_gb: 1000.0, disk_floor_gb: 25.0, timed: true, cpu_pct: Some(100.0), busy_leases: vec![("L1".into(), 9.8)], ..Default::default() };
        for t in [2_000, 3_000] { m.sched.lock().unwrap().set_caps("node-a", caps.clone(), t); }
        let grants = || node.calls.lock().unwrap().iter().filter(|c| c.1 == "lease-weight" && c.2.contains(" grant")).map(|c| c.2.clone()).collect::<Vec<_>>();
        m.pump();
        assert!(grants().is_empty(), "no interactive work wants its cores: it borrows them: {:?}", grants());
        // an interactive ask that waits on the box
        let mut ask = Req::new("asker", Kind::Test);
        (ask.cores, ask.priority, ask.node) = (Some(2.0), super::super::Priority::Interactive, Some("node-a".into()));
        assert!(serve(&m, "lease", &ask.to_json()).contains("\"state\":\"queued\""));
        m.pump();
        assert_eq!(grants(), ["lease-weight L1 grant 8"], "held while it waits");
        m.pump();
        assert_eq!(grants().len(), 1, "said once");
        serve(&m, "release", "L2 released");
        m.pump();
        assert_eq!(grants(), ["lease-weight L1 grant 8", "lease-weight L1 grant"], "let go once none waits");
        // a live session beside it (an overlay at a pin: it shares no tree with the gate): its
        // launch and each call hold it, its idle spells let it go
        let mut live = Req::new("livex", Kind::Test);
        (live.live, live.cores, live.priority, live.src) = (true, Some(2.0), super::super::Priority::Interactive, super::super::Src::Overlay);
        live.rev = Some(format!("work@{}", "a".repeat(40)));
        // the box's other load has eased (10 of 16 busy, the gate's 9.8 of them): it fits
        let eased = super::super::Caps { cpu_pct: Some(62.5), ..caps.clone() };
        for t in [4_000, 5_000] { m.sched.lock().unwrap().set_caps("node-a", eased.clone(), t); }
        let answer = serve(&m, "lease", &live.to_json());
        assert!(answer.contains("\"state\":\"granted\""), "{answer}");
        assert_eq!(grants().len(), 3, "its launch holds it: {:?}", grants());
        m.live_idle("L3");
        m.pump();
        assert_eq!(grants().len(), 4, "an idle headless session holds nothing: {:?}", grants());
        assert_eq!(m.live_admit("L3"), Ok(()));
        assert_eq!(grants().len(), 5, "held as its call is admitted: {:?}", grants());
        m.live_idle("L3");
        m.pump();
        assert_eq!(grants()[2..], ["lease-weight L1 grant 8", "lease-weight L1 grant", "lease-weight L1 grant 8", "lease-weight L1 grant"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_visible_short_launch_sends_call_cores_at_lease_start() {
        let dir = std::env::temp_dir().join(format!("devhub-visible-launch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (mut m, node, ..) = master(&dir);
        Arc::get_mut(&mut m).unwrap().ensure_rev = Some(Arc::new(|_, _, _, pin, _| Ok(pin.sha.clone())));
        *node.cpu.lock().unwrap() = Some(0.0);
        m.refresh(&[("node-a".into(), "192.0.2.89:8797".into()), ("node-b".into(), "192.0.2.90:8797".into())]);
        let overlay = |lane: &str, kind: Kind, cores: f64, host: &str| {
            let mut r = Req::new(lane, kind);
            r.priority = super::super::Priority::Interactive;
            r.src = super::super::Src::Overlay;
            r.rev = Some(format!("work@{}", "a".repeat(40)));
            r.node = Some(host.into());
            r.cores = Some(cores);
            r.ram_gb = Some(2.0);
            r.live = kind == Kind::Screen;
            r
        };
        for (lane, kind, cores) in [("landq-fast", Kind::Gate, 8.0), ("peer", Kind::Test, 8.0), ("workdemo", Kind::Screen, 3.0)] {
            let r = overlay(lane, kind, cores, "node-a");
            let answer = serve(&m, "lease", &r.to_json());
            assert!(answer.contains("\"state\":\"granted\""), "{lane}: {answer}");
        }

        // The set queues its root until its joiner asks. One pump places both on the
        // empty box before sending either start, so a recomputed root quota would be 8.
        let mut root = overlay("pair", Kind::Test, 10.0, "node-b");
        root.live = true;
        root.set = Some("pair/2".into());
        let answer = serve(&m, "lease", &root.to_json());
        let queued = makepad_strict_json::parse(answer.as_bytes()).unwrap();
        assert_eq!(queued.get("state").and_then(|v| v.as_str()), Some("queued"), "{answer}");
        let id = queued.get("id").unwrap().as_str().unwrap();
        let joiner = Req { kind: Kind::Screen, joins: Some(id.into()), ..root };
        let answer = serve(&m, "lease", &joiner.to_json());
        assert!(answer.contains("\"state\":\"granted\""), "{answer}");

        let calls = node.calls.lock().unwrap();
        for (host, kind, quota) in [("node-a", Kind::Screen, Some(1.0)), ("node-b", Kind::Test, None), ("node-b", Kind::Screen, Some(8.0))] {
            let start = calls.iter().filter(|(n, svc, _)| n == host && svc == "lease-start")
                .map(|(_, _, line)| makepad_strict_json::parse(line.strip_prefix("lease-start ").unwrap().as_bytes()).unwrap())
                .find(|start| start.get("kind").and_then(|v| v.as_str()) == Some(kind.as_str()))
                .unwrap_or_else(|| panic!("missing {kind:?} lease-start on {host}"));
            let field = start.get("cost").unwrap().get("call_cores");
            assert_eq!(field.map(|v| super::super::num(v).unwrap()), quota, "{host} {kind:?}: {start:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A live call's peak cores as its box metered it go to the ledger as a sample of its class:
    /// `devhub stats calls` says them per class, its launches apart, and the scheduler reads
    /// them back: its class's next calls are charged by them, a granted session's cost stands.
    #[test]
    fn a_live_calls_metered_cores_are_kept_and_said() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-calls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, ..) = master(&dir);
        m.refresh(&[("node-a".to_string(), "192.0.2.89:8797".to_string())]);
        let mut r = Req::new("livex", Kind::Test);
        (r.live, r.class) = (true, "live calc".into());
        assert!(serve(&m, "lease", &r.to_json()).contains("\"state\":\"granted\""));
        let cores = m.sched.lock().unwrap().get("L1").unwrap().cost.cores;
        assert_eq!(serve(&m, "stats", "calls"), "{\"text\":\"no live calls metered in the last day\\n\"}");
        *node.call_answer.lock().unwrap() = r#","call":{"launch":true,"ms":12000,"peak":7.5,"mean":3.1}"#.into();
        m.live_idle("L1");
        for (ms, peak) in [(900, 1.2), (950, 4.0)] {
            assert_eq!(m.live_admit("L1"), Ok(()));
            *node.call_answer.lock().unwrap() = format!(r#","call":{{"launch":false,"ms":{ms},"peak":{peak},"mean":0.5}}"#);
            m.live_idle("L1");
        }
        let stats = serve(&m, "stats", "calls");
        assert!(stats.contains("live calc (test) launch: 1 sample(s), peak 7.5/7.5/7.5, mean 3.1, wall 12.0 s"), "{stats}");
        assert!(stats.contains("live calc (test) call: 2 sample(s), peak 1.2/4.0/4.0, mean 0.5, wall 0.9 s"), "{stats}");
        m.refresh_costs();
        let s = m.sched.lock().unwrap();
        let l = s.get("L1").unwrap();
        assert_eq!((s.call_p90(&l.req, true), s.call_p90(&l.req, false)), (Some((7.5, 1)), Some((4.0, 2))));
        assert_eq!(l.cost.cores, cores, "its grant's cost stands");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the machine slept between two looks at both clocks: the wall's advance past the
    /// monotonic clock's, from 2 s on.
    #[test]
    fn a_wall_clock_past_the_monotonic_one_is_a_sleep() {
        assert_eq!(slept_ms(929_000, Duration::from_millis(400)), 928_600);
        assert_eq!(slept_ms(2_900, Duration::from_millis(1_000)), 0, "a look's lag");
        assert_eq!(slept_ms(1_000, Duration::from_secs(30)), 0, "a stall of the process ran both clocks");
    }

    /// The master's machine asleep (the Mac's lid closed, 11-08): the lease loop's look at both
    /// clocks says how long, and nothing of it counts against a lease. A live session beaten just
    /// before a 15 min sleep is still granted at the wake, and the node's beat names it, so its
    /// hub keeps it too. The same wall jump without the look (a test's clock) expires it.
    #[test]
    fn a_live_session_outlives_the_masters_sleep() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-sleep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, clock, _) = master(&dir);
        m.refresh(&[("node-a".to_string(), "192.0.2.89:8797".to_string())]);
        let mut r = Req::new("live-W1", Kind::Test);
        (r.live, r.class) = (true, "live calc".into());
        assert!(serve(&m, "lease", &r.to_json()).contains("\"state\":\"granted\""));
        node.known.lock().unwrap().push("L1".into());
        clock.store(20_000, Ordering::SeqCst);
        assert!(serve(&m, "beat", "L1").contains("\"state\":\"granted\""));
        *m.awake.lock().unwrap() = Some((std::time::Instant::now(), clock.load(Ordering::SeqCst)));
        m.pump();
        clock.store(20_000 + 900_000, Ordering::SeqCst);
        m.pump();
        assert!(serve(&m, "beat", "L1").contains("\"state\":\"granted\""), "it outlived the sleep");
        m.beat_nodes();
        assert_eq!(node.calls.lock().unwrap().iter().filter(|c| c.1 == "lease-beat").last().map(|c| c.2.clone()).as_deref(), Some("lease-beat L1"), "its hub is told the master holds it");
        *m.awake.lock().unwrap() = None;
        clock.store(20_000 + 1_800_000, Ordering::SeqCst);
        m.pump();
        assert!(serve(&m, "beat", "L1").contains("\"how\":\"expired\""), "a wall jump nothing says is sleep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn grant_start_beat_release_end() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, clock, recs) = master(&dir);
        let hosts = vec![("node-a".to_string(), "192.0.2.89:8797".to_string())];
        m.refresh(&hosts);
        assert!(node.calls.lock().unwrap().iter().any(|c| c.1 == "policy" && c.2 == "policy dev=on"));
        let a = serve(&m, "lease", &Req::new("gapx", Kind::Build).to_json());
        assert!(a.contains("\"id\":\"L1\"") && a.contains("\"state\":\"granted\"") && a.contains("\"addr\":\"192.0.2.89\"") && a.contains("CARGO_INCREMENTAL"), "{a}");
        clock.store(20_000, Ordering::SeqCst);
        assert!(serve(&m, "beat", "L1").contains("\"state\":\"granted\""));
        m.beat_nodes();
        assert!(node.calls.lock().unwrap().iter().any(|c| c.1 == "lease-beat" && c.2 == "lease-beat L1"));
        assert!(serve(&m, "leases", "").contains("\"id\":\"L1\""));
        m.sched.lock().unwrap().wait_ring_line = Some(r#"asks "L2" and "L3" wait on each other"#.into());
        let with_ring = serve(&m, "leases", "leases ring");
        assert_eq!(with_ring.lines().last(), Some(r#"{"wait_ring":"asks \"L2\" and \"L3\" wait on each other"}"#), "leases ring appends the escaped ring row");
        assert!(!serve(&m, "leases", "leases").contains("\"wait_ring\""), "plain leases omits the active ring");
        m.sched.lock().unwrap().wait_ring_line = None;
        assert!(!serve(&m, "leases", "leases ring").contains("\"wait_ring\""), "a cleared ring adds no row");
        assert!(serve(&m, "nodes", "").contains("\"leases\":1"));
        assert!(!serve(&m, "nodes", "").contains("\"master\":"), "the nodes alone for every other reader");
        assert!(serve(&m, "nodes", "master").contains(&format!("\"master\":\"{}\",\"hub\":", m.machine)), "the master's own build first: {}", serve(&m, "nodes", "master"));
        let r = serve(&m, "release", "L1 released exit=0");
        assert!(r.contains("\"state\":\"ended\"") && r.contains("\"how\":\"released\""), "{r}");
        assert!(node.calls.lock().unwrap().iter().any(|c| c.1 == "lease-end" && c.2 == "lease-end L1 released"));
        let ledger = std::fs::read_to_string(dir.join("leases.jsonl")).unwrap();
        assert!(ledger.contains("\"id\":\"L1\"") && ledger.contains("\"how\":\"released\""));
        assert!(recs.lock().unwrap().iter().any(|r| r.kind == "lease" && r.line.starts_with("L1 build@node-a granted to gapx")));
        // a master restart mid-lease: the new master takes the granted lease back from
        // leases.live, its holder re-attaches by id, the node keeps running it, and the gate's
        // verdict is released as usual
        let mid = serve(&m, "lease", &Req::new("gate", Kind::Gate).to_json());
        assert!(mid.contains("\"state\":\"granted\""), "{mid}");
        let gid = mid.split("\"id\":\"").nth(1).unwrap().split('"').next().unwrap().to_string();
        drop(m);
        let (m1, node1, ..) = master(&dir);
        node1.known.lock().unwrap().push(gid.clone());
        m1.refresh(&hosts);
        assert!(serve(&m1, "beat", &gid).contains("\"state\":\"granted\""), "the lease outlived the restart");
        m1.beat_nodes();
        assert!(serve(&m1, "beat", &gid).contains("\"state\":\"granted\""), "the node still runs it");
        let r = serve(&m1, "release", &format!("{gid} released exit=0"));
        assert!(r.contains("\"how\":\"released\""), "{r}");
        drop(m1);
        // a new master continues the numbering, past what the last one may have given out unrecorded
        let (m2, node2, ..) = master(&dir);
        m2.refresh(&hosts);
        assert!(serve(&m2, "lease", &Req::new("gapx", Kind::Test).to_json()).contains("\"id\":\"L1003\""));
        // the node forgot a lease (restarted): lost, warn
        node2.known.lock().unwrap().clear();
        m2.beat_nodes();
        assert!(serve(&m2, "beat", "L1003").contains("\"how\":\"lost\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// After a restart the master's own leases that no record of its work names end at once (their
    /// runs died with the previous master), as an info line; a named one and a lane's stay.
    #[test]
    fn a_restart_ends_the_masters_own_leases_that_nothing_follows_and_its_work_keeps_its_place() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-unfollowed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, ..) = master(&dir);
        let hosts: Vec<(String, String)> = (1..=5).map(|i| (format!("node-{i}"), format!("192.0.2.{i}:8797"))).collect();
        m.refresh(&hosts);
        let id = |line: &str| makepad_strict_json::parse(line.as_bytes()).unwrap().get("id").unwrap().as_str().unwrap().to_string();
        let own = |lane: &str| {
            let mut r = Req::new(lane, Kind::Test);
            r.master = true;
            let l = serve(&m, "lease", &r.to_json());
            assert!(l.contains("\"state\":\"granted\""), "{l}");
            id(&l)
        };
        let (gone, followed) = (own("allapps"), own("verify"));
        let lane = serve(&m, "lease", &Req::new("lane", Kind::Test).to_json());
        assert!(lane.contains("\"state\":\"granted\""), "{lane}");
        let lane = id(&lane);
        // The old master placed both leases but did not dispatch their grant actions.
        let [(starting_gone, _), (starting_followed, original_node)] = {
            let mut s = m.sched.lock().unwrap();
            let ids = ["unfollowed-start", "followed-start"].map(|lane|
                s.request(Req { master: true, ..Req::new(lane, Kind::Test) }, m.now()));
            let _ = s.tick(m.now());
            ids.map(|id| {
                let l = s.get(&id).unwrap();
                assert_eq!(l.state, State::Starting, "{id}");
                let node = l.node.clone().expect("a starting lease has a placement");
                (id, node)
            })
        };
        m.persist().unwrap();
        drop(m);
        let (m1, node1, clock, recs) = master(&dir);
        node1.known.lock().unwrap().extend([gone.clone(), followed.clone(), lane.clone()]);
        m1.refresh(&hosts);
        let ended = m1.end_unfollowed(&|x| x == followed || x == starting_followed);
        assert_eq!(ended, [gone.clone(), starting_gone.clone()]);
        m1.resume_starts();
        let started_on = |lease: &str| node1.calls.lock().unwrap().iter()
            .filter(|(_, service, line)| service == "lease-start" && id(line.strip_prefix("lease-start ").unwrap()) == lease)
            .map(|(node, _, _)| node.clone()).collect::<Vec<_>>();
        assert_eq!(started_on(&starting_gone), Vec::<String>::new(), "the restarted master started ended lease {starting_gone}");
        assert_eq!(started_on(&starting_followed), [original_node], "the named lease resumes once on its original node");
        assert_eq!(m1.sched.lock().unwrap().get(&starting_followed).unwrap().state, State::Granted);
        assert!(serve(&m1, "beat", &gone).contains("\"how\":\"holder-dead\""));
        assert!(node1.calls.lock().unwrap().iter().any(|c| c.1 == "lease-end" && c.2 == format!("lease-end {gone} holder-dead {{\"tail\":true}}")), "its box cleans up now");
        assert!(recs.lock().unwrap().iter().any(|r| r.kind == "lease" && r.sev == Sev::Info && r.line.contains(&format!("{gone} ")) && r.line.contains("released: its run ended with the previous master")));
        assert!(serve(&m1, "beat", &followed).contains("\"state\":\"granted\""), "a record names it: its run is followed");
        assert!(serve(&m1, "beat", &lane).contains("\"state\":\"granted\""), "a lane's holder re-attaches itself");
        assert!(m1.end_unfollowed(&|_| false).is_empty(), "only right after the restart");
        // its work asks again: at the place and age of its first ask, not the restart's
        clock.store(61_000, Ordering::SeqCst);
        let mut again = Req::new("allapps", Kind::Test);
        again.master = true;
        let l = serve(&m1, "lease", &again.to_json());
        assert!(l.contains("\"wait_s\":60,"), "{l}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn granted_master_lease(m: &Arc<LeaseMaster>, lane: &str) -> String {
        let req = Req { master: true, ..Req::new(lane, Kind::Build) };
        let line = serve(m, "lease", &req.to_json());
        let answer = makepad_strict_json::parse(line.as_bytes()).unwrap();
        assert_eq!(answer.get("state").and_then(|v| v.as_str()), Some("granted"), "{line}");
        answer.get("id").unwrap().as_str().unwrap().to_string()
    }

    #[test]
    fn locally_held_master_lease_does_not_expire_past_beat_expiry_and_expires_after_drop() {
        use super::super::sched::BEAT_EXPIRY_MS;
        let dir = makepad_git::test_support::tempdir().unwrap();
        let (m, _, clock, _) = master(dir.path());
        m.refresh(&[("node-a".into(), "192.0.2.1".into())]);
        let id = granted_master_lease(&m, "held");
        let hold = m.hold_local(&id);
        let other = m.hold_local(&id);
        drop(other);
        clock.fetch_add(3 * BEAT_EXPIRY_MS, Ordering::SeqCst);
        m.pump();
        assert!(m.is_locally_held(&id));
        assert_eq!(m.sched.lock().unwrap().get(&id).unwrap().state, State::Granted);

        drop(hold);
        assert!(!m.is_locally_held(&id));
        clock.fetch_add(BEAT_EXPIRY_MS, Ordering::SeqCst);
        m.pump();
        assert_eq!(m.sched.lock().unwrap().get(&id).unwrap().state, State::Granted, "a full beat interval for the handoff");
        clock.fetch_add(1, Ordering::SeqCst);
        m.pump();
        assert_eq!(m.sched.lock().unwrap().get(&id).unwrap().state, State::Ended("expired".into()));
    }

    #[test]
    fn restored_unattached_master_lease_still_expires_after_restart() {
        use super::super::sched::{BEAT_EXPIRY_MS, RESTORE_GRACE_MS};
        let dir = makepad_git::test_support::tempdir().unwrap();
        let hosts = [("node-a".into(), "192.0.2.1".into()), ("node-b".into(), "192.0.2.2".into())];
        let (unfollowed, silent) = {
            let (m, ..) = master(dir.path());
            m.refresh(&hosts);
            let unfollowed = granted_master_lease(&m, "unfollowed");
            let _hold = m.hold_local(&unfollowed);
            let silent = granted_master_lease(&m, "silent");
            let _silent_hold = m.hold_local(&silent);
            m.persist().unwrap();
            (unfollowed, silent)
        };
        let (m, node, clock, _) = master_at(dir.path(), 100_000);
        node.known.lock().unwrap().extend([unfollowed.clone(), silent.clone()]);
        m.refresh(&hosts);
        for id in [&unfollowed, &silent] {
            assert!(!m.is_locally_held(id), "the old master's hold on {id} ended with it");
            assert_eq!(m.sched.lock().unwrap().get(id).unwrap().state, State::Granted);
        }
        assert_eq!(m.end_unfollowed(&|id| id == silent), vec![unfollowed.clone()]);
        assert_eq!(m.sched.lock().unwrap().get(&unfollowed).unwrap().state, State::Ended("holder-dead".into()));
        clock.fetch_add(RESTORE_GRACE_MS + BEAT_EXPIRY_MS + 1, Ordering::SeqCst);
        m.pump();
        assert_eq!(m.sched.lock().unwrap().get(&silent).unwrap().state, State::Ended("expired".into()), "a named lease still needs a holder after restore grace");
    }

    #[test]
    fn a_slow_startup_and_stale_lease_rpc_do_not_expire_queued_leases() {
        use super::super::sched::BEAT_EXPIRY_MS;
        use std::sync::atomic::AtomicBool;

        let dir = makepad_git::test_support::tempdir().unwrap();
        let hosts = [("node-a".to_string(), "192.0.2.1".to_string())];
        let own = |lane| Req { master: true, node: Some("node-a".into()), ..Req::new(lane, Kind::Build) };
        let ask = |m: &Arc<LeaseMaster>, req: Req, state: &str| {
            let line = serve(m, "lease", &req.to_json());
            let answer = makepad_strict_json::parse(line.as_bytes()).unwrap();
            assert_eq!(answer.get("state").and_then(|v| v.as_str()), Some(state), "{line}");
            answer.get("id").unwrap().as_str().unwrap().to_string()
        };
        let (m, ..) = master_at(dir.path(), 1_000);
        m.refresh(&hosts);
        let gone = ask(&m, own("gone"), "granted");
        let kept = ask(&m, own("kept"), "queued");
        drop(m);

        let (m1, node, clock, _) = master_at(dir.path(), 100_000);
        m1.hold_beat_expiry();
        node.known.lock().unwrap().push(gone.clone());
        m1.refresh(&hosts);
        clock.store(101_000, Ordering::SeqCst);
        assert_eq!(ask(&m1, own("kept"), "queued"), kept, "the re-ask keeps its lease");
        clock.store(102_000, Ordering::SeqCst);
        let fresh = ask(&m1, own("fresh"), "queued");
        let serving = 102_000 + BEAT_EXPIRY_MS + 5_000;
        clock.store(serving, Ordering::SeqCst);
        assert_eq!(m1.end_unfollowed(&|_| false), vec![gone.clone()]);
        assert!(serve(&m1, "beat", &gone).contains(r#""how":"holder-dead""#));
        {
            let s = m1.sched.lock().unwrap();
            for id in [&kept, &fresh] {
                assert!(matches!(s.get(id).unwrap().state, State::Granted | State::Starting | State::Queued), "{id} survives the startup pump");
            }
        }
        let silent = ask(&m1, own("silent"), "queued");
        m1.mark_serving();
        clock.store(serving + BEAT_EXPIRY_MS, Ordering::SeqCst);
        m1.pump();
        assert_eq!(m1.sched.lock().unwrap().get(&silent).unwrap().state, State::Queued);
        clock.store(serving + BEAT_EXPIRY_MS + 1, Ordering::SeqCst);
        m1.pump();
        assert!(serve(&m1, "beat", &silent).contains(r#""how":"expired""#));

        // The first clock read in the RPC returns its entry time. All later reads see the delay.
        let rpc_dir = makepad_git::test_support::tempdir().unwrap();
        let clock = Arc::new(AtomicU64::new(200_000));
        let jump = Arc::new(AtomicBool::new(false));
        let rpc_clock = {
            let (clock, jump) = (clock.clone(), jump.clone());
            Arc::new(move || {
                let cur = clock.load(Ordering::SeqCst);
                if jump.swap(false, Ordering::SeqCst) {
                    clock.store(cur + BEAT_EXPIRY_MS + 5_000, Ordering::SeqCst);
                }
                cur
            })
        };
        let m2 = Arc::new(LeaseMaster::new("mac", rpc_dir.path().to_path_buf(), m1.ask.clone(), Arc::new(|_| {}), rpc_clock, None, true));
        m2.refresh(&hosts);
        // A PID-watched blocker stays on the box through the clock jump.
        ask(&m2, Req { holder: Some(std::process::id()), ..Req::new("blocker", Kind::Build) }, "granted");
        jump.store(true, Ordering::SeqCst);
        let queued = serve(&m2, "lease", &own("queued").to_json());
        assert!(queued.contains(r#""state":"queued""#) && !queued.contains(r#""how":"expired""#), "{queued}");
    }

    /// A master restart loses nothing: the queue keeps its ids and places, a lease the node was
    /// still setting up is started again, a lease released an instant before the exec does not
    /// come back, and the file is written at the change, not after the node's teardown.
    #[test]
    fn a_restart_keeps_the_queue_and_the_leases_in_setup() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, _node, _clock, _recs) = master(&dir);
        let hosts = vec![("node-a".to_string(), "192.0.2.89:8797".to_string())];
        m.refresh(&hosts);
        let a = serve(&m, "lease", &Req::new("a", Kind::Build).to_json());
        assert!(a.contains("\"state\":\"granted\""), "{a}");
        let b = serve(&m, "lease", &Req::new("b", Kind::Test).to_json());
        assert!(b.contains("\"state\":\"queued\""), "one lease per box: {b}");
        let c = serve(&m, "lease", &Req::new("c", Kind::Test).to_json());
        assert!(c.contains("\"state\":\"queued\""), "{c}");
        // a lease released right before the exec: the file already forgot it
        let id = |l: &str| l.split("\"id\":\"").nth(1).unwrap().split('"').next().unwrap().to_string();
        let (ia, ib, ic) = (id(&a), id(&b), id(&c));
        let text = std::fs::read_to_string(dir.join("leases.live")).unwrap();
        assert!(text.contains(&format!("\"id\":\"{ib}\"")) && text.contains(&format!("\"id\":\"{ic}\"")), "the queue is persisted: {text}");
        serve(&m, "cancel", &format!("{ic} by=test"));
        let text = std::fs::read_to_string(dir.join("leases.live")).unwrap();
        assert!(!text.contains(&format!("\"id\":\"{ic}\"")), "an ended lease leaves the file at once: {text}");
        drop(m);
        let (m1, node1, ..) = master(&dir);
        node1.known.lock().unwrap().push(ia.clone());
        m1.refresh(&hosts);
        assert!(serve(&m1, "beat", &ia).contains("\"state\":\"granted\""));
        assert!(serve(&m1, "beat", &ib).contains("\"state\":\"queued\""), "the queued request kept its id and place");
        assert!(serve(&m1, "beat", &ic).contains("no lease"), "the cancelled one stays gone");
        let r = serve(&m1, "release", &format!("{ia} released exit=0"));
        assert!(r.contains("\"how\":\"released\""), "{r}");
        assert!(serve(&m1, "beat", &ib).contains("\"state\":\"granted\""), "the restored queue is served after the release");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lease waiting for the box gets it the moment the running one's lease-end answers: the
    /// tree stays at its pin; the box's latency line and ledger carry release -> grant, setup
    /// and teardown.
    #[test]
    fn a_waiting_lease_gets_the_box_straight_from_the_release() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-handoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, clock, recs) = master(&dir);
        m.refresh(&[("pool-a".to_string(), "192.0.2.89".to_string())]);
        assert!(serve(&m, "lease", &Req::new("a", Kind::Build).to_json()).contains("\"state\":\"granted\""));
        let b = serve(&m, "lease", &Req::new("b", Kind::Test).to_json());
        assert!(b.contains("\"state\":\"queued\""), "one lease per box: {b}");
        clock.store(5_000, Ordering::SeqCst);
        serve(&m, "release", "L1 released exit=0");
        assert!(node.calls.lock().unwrap().iter().any(|c| c.1 == "lease-end" && c.2 == "lease-end L1 released"), "{:?}", node.calls.lock().unwrap());
        assert!(serve(&m, "beat", "L2").contains("\"state\":\"granted\""), "granted in the same step as the release");
        // the last lease uses the same release; its work tree stays at the pin
        serve(&m, "release", "L2 released exit=0");
        assert!(node.calls.lock().unwrap().iter().any(|c| c.2 == "lease-end L2 released"));
        let nodes = serve(&m, "nodes", "");
        assert!(nodes.contains("handoff 0.0 s") && nodes.contains("setup ") && nodes.contains("teardown "), "{nodes}");
        let ledger = std::fs::read_to_string(dir.join("leases.jsonl")).unwrap();
        assert!(ledger.contains("\"id\":\"L2\"") && ledger.contains("\"wait_ms\":0") && ledger.contains("\"setup_ms\":"), "{ledger}");
        assert!(recs.lock().unwrap().iter().any(|r| r.line.contains("lease_latency: L2 test@pool-a of b on pool-a: release->grant 0.0 s")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A medium lease waiting for a box a small test pegged starts at its release: the lease-end
    /// answers the box's load after the teardown, the master's measure until the next caps round
    /// (its caps were a 10 s average that still counted the tests: the lease waited one or two
    /// caps rounds, 23 s on a pool box, 11-04).
    #[test]
    fn a_box_a_small_test_pegged_takes_the_waiting_medium_lease_at_its_release() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-fresh-load-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, clock, _) = master(&dir);
        *node.cpu.lock().unwrap() = Some(99.0);
        m.refresh(&[("pool-a".to_string(), "192.0.2.89".to_string())]);
        let small = |lane: &str| {
            let mut r = Req::new(lane, Kind::Test);
            r.cost = CostClass::Small;
            r.cost_asked = true;
            r.to_json()
        };
        assert!(serve(&m, "lease", &small("a")).contains("\"state\":\"granted\""));
        let mut medium = Req::new("c", Kind::Build);
        medium.cost = CostClass::Medium;
        medium.cost_asked = true;
        let c = serve(&m, "lease", &medium.to_json());
        assert!(c.contains("\"state\":\"queued\""), "{c}");
        assert!(serve(&m, "beat", "L2").contains("\"reason\":\"held by L1 (test of a)\""), "it waits while the test runs: {}", serve(&m, "beat", "L2"));
        *node.end_load.lock().unwrap() = Some((4.0, 50.0));
        clock.store(5_000, Ordering::SeqCst);
        serve(&m, "release", "L1 released exit=0");
        assert!(serve(&m, "beat", "L2").contains("\"state\":\"granted\""), "granted at the release, before any caps round: {}", serve(&m, "beat", "L2"));
        let nodes = serve(&m, "nodes", "");
        assert!(nodes.contains("handoff 0.0 s (median of 1)") && nodes.contains("teardown "), "{nodes}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A box whose hub is gone at the lease's start (restarting for its update) is down until its
    /// hub reports in; the lease waits in the queue and gets the box then, it does not fail.
    #[test]
    fn a_lease_whose_box_is_unreachable_waits_instead_of_failing() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, _clock, recs) = master(&dir);
        let hosts = vec![("node-a".to_string(), "192.0.2.89".to_string())];
        m.refresh(&hosts);
        node.gone.store(true, Ordering::SeqCst);
        let a = serve(&m, "lease", &Req::new("a", Kind::Test).to_json());
        assert!(a.contains("\"state\":\"queued\""), "{a}");
        assert!(serve(&m, "beat", "L1").contains("\"state\":\"queued\""), "still waiting while the box is down");
        assert!(recs.lock().unwrap().iter().any(|r| r.line.contains("node-a unreachable at its start")));
        // its caps go unanswered: what it said last stays on disk, for a master that starts while
        // it is away (a CI shard only it takes says the box is down, not that none is set up)
        m.refresh(&hosts);
        let (again, again_node, again_clock, again_recs) = master(&dir);
        assert!(again.heard("node-a").is_some_and(|(_, c)| c.display.as_deref() == Some("wm:makepad-wm-0")), "a new master knows what the box was");
        // and counts its time down from its last answer, not from its own start; a box no master
        // heard, from its first miss
        let never = vec![("node-b".to_string(), "192.0.2.90".to_string())];
        m.refresh(&never);
        let (third, third_node, third_clock, third_recs) = master(&dir);
        assert!(third.heard("node-b").is_none(), "a box never heard has no caps to say");
        for (n, c, mm) in [(&again_node, &again_clock, &again), (&third_node, &third_clock, &third)] {
            n.gone.store(true, Ordering::SeqCst);
            c.store(2 * 3_600_000, Ordering::SeqCst);
            mm.refresh(&hosts);
            mm.refresh(&never);
        }
        let unheard = |mm: &Arc<LeaseMaster>, name: &str| mm.sched.lock().unwrap().node_view(2 * 3_600_000).into_iter().find(|n| n.name == name).and_then(|n| n.unheard).map(|u| u.0);
        assert!(unheard(&again, "node-a").is_some_and(|ms| ms >= 3_600_000), "{:?}", unheard(&again, "node-a"));
        assert!(unheard(&third, "node-b").is_some_and(|ms| ms >= 3_600_000), "{:?}", unheard(&third, "node-b"));
        // a box unheard that long is said, once a spell, over master restarts too: its host
        // refuses its hub's port, so its hub does not run or hangs as it starts (a Mac's hub hung
        // in its first exec after its update, and no master said so, 11-26)
        again.refresh(&hosts);
        let told = |recs: &Mutex<Vec<Record>>, name: &str| recs.lock().unwrap().iter().filter(|r| r.sev == Sev::Warn && r.line.starts_with(&format!("{name} has not answered for "))).map(|r| r.line.clone()).collect::<Vec<_>>();
        let a_told = told(&again_recs, "node-a");
        assert_eq!(a_told.len(), 1, "said once: {a_told:?}");
        assert!(a_told[0].contains("its host answers and its hub does not") && a_told[0].contains("Connection refused"), "{}", a_told[0]);
        assert!(told(&third_recs, "node-a").is_empty(), "another master said it already");
        assert_eq!(told(&third_recs, "node-b").len(), 1, "a box never heard, from the first miss a master kept");
        assert!(told(&again_recs, "node-b").is_empty(), "this master's own first miss is too recent");
        // the hub is back: its caps answer, the box is up, the lease gets it
        node.gone.store(false, Ordering::SeqCst);
        *node.trouble.lock().unwrap() = "devhub on node-a could not run for 9 s (1 try): could not start: the user's service manager is down".into();
        m.refresh(&hosts);
        assert!(serve(&m, "beat", "L1").contains("\"state\":\"granted\""));
        assert!(!dir.join(HEARD).join("node-a").exists() && !dir.join(HEARD).join(format!("node-a{TOLD}")).exists(), "a box that answers again keeps nothing on disk");
        // and why it was down, from its WM's record, is said once as a warning
        m.refresh(&hosts);
        let said: Vec<_> = recs.lock().unwrap().iter().filter(|r| r.line.contains("could not run for 9 s")).map(|r| r.sev).collect();
        assert_eq!(said, [Sev::Warn]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A box whose display went since the last look refuses a gui lease: it goes to another box,
    /// and does not fail (a bucket's gate took that as its verdict).
    #[test]
    fn a_gui_start_a_box_refuses_goes_to_another_box() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-gui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, _clock, _recs) = master(&dir);
        let hosts = vec![("a".to_string(), "192.0.2.1".to_string()), ("b".to_string(), "192.0.2.2".to_string())];
        m.refresh(&hosts);
        let mut r = Req::new("g", Kind::Test);
        r.needs.push(("gui".to_string(), "1".to_string()));
        // whichever box it picks first refuses
        *node.no_gui.lock().unwrap() = "a".into();
        let first = serve(&m, "lease", &r.to_json());
        let picked = |m: &Arc<LeaseMaster>, id: &str| m.view().iter().find(|l| l.id == id).and_then(|l| l.node.clone());
        if picked(&m, "L1").as_deref() != Some("b") {
            assert!(first.contains("\"state\":\"queued\""), "{first}");
            m.pump();
        }
        assert_eq!(picked(&m, "L1").as_deref(), Some("b"), "{}", serve(&m, "beat", "L1"));
        assert!(serve(&m, "beat", "L1").contains("\"state\":\"granted\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A box without room for a start this moment stays the lease's box: it starts there after the
    /// next look, where any other refusal bars the box for that lease.
    #[test]
    fn a_start_a_full_box_refuses_waits_for_its_next_caps() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, _clock, _recs) = master(&dir);
        let hosts = vec![("a".to_string(), "192.0.2.1".to_string())];
        m.refresh(&hosts);
        *node.full.lock().unwrap() = "a".into();
        serve(&m, "lease", &Req::new("g", Kind::Test).to_json());
        m.pump();
        let waits = serve(&m, "beat", "L1");
        assert!(waits.contains("\"state\":\"queued\"") && waits.contains("984 MiB"), "{waits}");
        node.full.lock().unwrap().clear();
        m.refresh(&hosts);
        m.pump();
        assert!(serve(&m, "beat", "L1").contains("\"state\":\"granted\""), "{}", serve(&m, "beat", "L1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The master's look at a box is seconds old, and an apply started since. The box refuses the
    /// timed start: the lease is not failed, it waits on a new look, and starts when the build is over.
    #[test]
    fn a_timed_start_that_meets_a_build_waits_for_it() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-timed-build-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (m, node, _clock, _recs) = master(&dir);
        let hosts = vec![("node-a".to_string(), "192.0.2.89".to_string())];
        m.refresh(&hosts);
        node.apply.store(true, Ordering::SeqCst);
        let a = serve(&m, "lease", &Req::new("a", Kind::Timed).to_json());
        assert!(a.contains("\"state\":\"queued\""), "{a}");
        assert!(node.apply_seen.load(Ordering::SeqCst), "it looked at the box again");
        let starts = |node: &FakeNode| node.calls.lock().unwrap().iter().filter(|c| c.1 == "lease-start").count();
        assert_eq!(starts(&node), 1, "the new look holds it back: no second try against the build");
        assert!(serve(&m, "beat", "L1").contains("its deployment applies"), "{}", serve(&m, "beat", "L1"));
        node.apply.store(false, Ordering::SeqCst);
        m.refresh(&hosts);
        assert!(serve(&m, "beat", "L1").contains("\"state\":\"granted\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What a node call says when the hub holding its link exits for its self-update depends on
    /// where the call stood. Either way the node is away, not refusing.
    #[test]
    fn a_hub_leaving_mid_call_is_unreachable_wherever_the_call_stood() {
        assert!(unreachable("shipping S1: node ship-put: channel closed"));
        assert!(unreachable("link lost: connection closed by the peer"));
        assert!(unreachable("node refused: lease-start L1: git worktree: signal: 15 (SIGTERM)"));
        assert!(!unreachable("shipping S1: node ship-put: no room on the disk"));
        assert!(unreachable("host `boxa` is not connected: it dials in (run `makepad remote-relay --dial ...` there)"));
        assert!(unreachable("link lost: host `boxa` is not connected"));
        assert!(!unreachable(r#"overlay: commercial 05fbea355b bare transfer layer: {"err":"git bundle: error: some prerequisite commits exist in the object store, but are not connected to the repository's history"}"#));
        assert!(!unreachable("some prerequisite commits exist in the object store, but are not connected to the repository's history"));
    }

    #[test]
    fn a_bundle_not_connected_error_refuses_start_without_marking_the_box_down() {
        let dir = makepad_git::test_support::tempdir().unwrap();
        let (mut m, _, _, recs) = master(dir.path());
        Arc::get_mut(&mut m).unwrap().ensure_rev = Some(Arc::new(|node, _, _, pin, _| {
            if node == "node-a" {
                return Err(r#"{"err":"git bundle: error: some prerequisite commits exist in the object store, but are not connected to the repository's history"}"#.into());
            }
            Ok(pin.sha.clone())
        }));
        m.refresh(&[("node-a".into(), "192.0.2.89:8797".into()), ("node-b".into(), "192.0.2.90:8797".into())]);
        let sha = "a".repeat(40);
        let mut req = Req::new("a", Kind::Test);
        req.src = super::super::Src::Overlay;
        req.rev = Some(format!("work@{sha},commercial=main@{sha}"));
        let up = || m.sched.lock().unwrap().node_view(m.now()).into_iter().find(|n| n.name == "node-a").unwrap().up;
        let granted = serve(&m, "lease", &req.to_json());
        assert!(granted.contains(r#""state":"granted""#) && granted.contains(r#""node":"node-b""#), "{granted}");
        assert!(up(), "the box stayed up after refusing the unpinned lease");
        assert!(recs.lock().unwrap().iter().any(|r| r.line.contains("refused on node-a at its start")), "the first box refused the unpinned lease");

        req.node = Some("node-a".into());
        let denied = serve(&m, "lease", &req.to_json());
        assert!(denied.contains(r#""how":"denied""#) && denied.contains("refused on node-a") && denied.contains("not connected to the repository's history"), "{denied}");
        assert!(up(), "the box stayed up after refusing the pinned lease");
        assert!(!recs.lock().unwrap().iter().any(|r| r.line.contains("node-a unreachable at its start")));
    }

    /// A host off the network is told from its hub restarting: no host answers the connect, where
    /// a restarting hub's host refuses it or its call ends "restarting: " (11-07).
    #[test]
    fn a_host_off_the_network_is_no_hub_restart() {
        let at = "link lost: cannot reach fleet hub `node-a` at 192.0.2.1:8797";
        // (the last: std's connect_timeout's own expiry, a box down 26 min never counted as gone, 11-14)
        for gone in ["Host is down (os error 64)", "No route to host (os error 113)", "Network is unreachable (os error 101)", "Connection timed out (os error 110)", "Operation timed out (os error 60)", "connection timed out"] {
            let e = format!("{at}: {gone}");
            assert!(host_gone(&e) && unreachable(&e), "{e}");
        }
        let refused = format!("{at}: Connection refused (os error 111)");
        assert!(!host_gone(&refused) && unreachable(&refused));
        assert!(!host_gone("restarting: node-a's hub restarts for its self-update; try again"));
    }

    /// An inspect call refused for a lease that is not an inspect lease left a mark with no pid,
    /// and its node refused the end that carried it: the lease stayed there, unbeaten, for 60 s.
    #[test]
    fn a_refused_inspect_call_does_not_spoil_the_leases_end() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-refused-inspect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("nodes.conf"), "pool-a addr=192.0.2.89 # pool\n").unwrap();
        let (m, node, _clock, _recs) = master(&dir);
        m.refresh(&[("pool-a".to_string(), "192.0.2.89".to_string())]);
        assert!(serve(&m, "lease", &Req::new("x", Kind::Test).to_json()).contains("\"state\":\"granted\""));
        assert!(serve(&m, "linspect", "L1 pool-a foo eval 1").contains("not a live inspect lease"));
        serve(&m, "release", "L1");
        assert!(node.calls.lock().unwrap().iter().any(|c| c.1 == "lease-end" && c.2 == "lease-end L1 released"), "{:?}", node.calls.lock().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn safety_dev_switch_and_inspect_holders() {
        let dir = std::env::temp_dir().join(format!("devhub-lease-test2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("nodes.conf"), "pool-a addr=192.0.2.89 # pool\n").unwrap();
        let (m, node, _clock, recs) = master(&dir);
        m.refresh(&[("pool-a".to_string(), "192.0.2.89".to_string())]);
        assert!(serve(&m, "node-dev", "pool-a off").contains("\"dev\":false"));
        assert_eq!(std::fs::read_to_string(dir.join("nodes.conf")).unwrap(), "pool-a addr=192.0.2.89 dev=off # pool\n");
        assert!(node.calls.lock().unwrap().iter().any(|c| c.2 == "policy dev=off"));
        assert!(serve(&m, "lease", &Req::new("x", Kind::Build).to_json()).contains("\"reason\":\"dev off\""));
        let ins = |lane: &str| {
            let mut r = Req::new(lane, Kind::Inspect);
            r.node = Some("pool-a".into());
            r.jit = Some("foo".into());
            r.to_json()
        };
        assert!(serve(&m, "lease", &ins("a")).contains("\"state\":\"granted\""));
        assert!(serve(&m, "lease", &ins("b")).contains("\"state\":\"granted\""));
        let id_a = "L2";
        let id_b = "L3";
        assert!(serve(&m, "linspect", &format!("{id_b} pool-a other eval 1")).contains("not a live inspect lease"));
        // Hold a pause in the transport: a competing inspect cannot acquire ownership and
        // release must wait until the accepted command has applied and its marks are recorded.
        let (entered, wait) = std::sync::mpsc::sync_channel(0);
        let (resume, continued) = std::sync::mpsc::sync_channel(0);
        *node.inspect_gate.lock().unwrap() = Some((entered, continued));
        std::thread::scope(|scope| {
            let command = scope.spawn(|| serve(&m, "linspect", &format!("{id_a} pool-a foo pause")));
            wait.recv().unwrap();
            assert!(serve(&m, "linspect", &format!("{id_b} pool-a foo pause")).contains("held by L2"));
            let release = scope.spawn(|| serve(&m, "release", id_a));
            // Release state changes before its cleanup waits for the in-flight command.
            while m.sched.lock().unwrap().get(id_a).unwrap().state == State::Granted { std::thread::yield_now(); }
            assert!(!node.calls.lock().unwrap().iter().any(|c| c.1 == "lease-end"));
            resume.send(()).unwrap();
            assert!(!command.join().unwrap().contains("err"));
            assert!(release.join().unwrap().contains("cleanup"));
        });
        assert!(!node.paused.load(Ordering::SeqCst), "release must resume the named app");
        assert!(serve(&m, "linspect", &format!("{id_b} pool-a foo break set game/ai.rs:88")).contains("G1"));
        assert!(recs.lock().unwrap().iter().any(|r| r.sev == Sev::Warn && r.line == "inspect pool-a/foo by lane b: break set game/ai.rs:88"));
        assert!(!serve(&m, "linspect", &format!("{id_b} pool-a foo pause")).contains("err"));
        serve(&m, "release", id_b);
        assert!(!node.paused.load(Ordering::SeqCst));
        assert!(node.breaks.lock().unwrap().is_empty(), "release removes its breakpoints");
        let mut native = Req::new("c", Kind::Inspect);
        native.node = Some("pool-a".into());
        native.jit = Some("native".into());
        let lease = serve(&m, "lease", &native.to_json());
        let lease = makepad_strict_json::parse(lease.as_bytes()).unwrap();
        let id = lease.get("id").unwrap().as_str().unwrap();
        assert_eq!(serve(&m, "linspect", &format!("{id} pool-a native stacks")),
            "(native answers no stacks: a native build, not a Relax app; its threads as the OS sees them)\npid 43\n  1x worker S futex_wait");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn safety_failed_cleanup_keeps_capacity_until_a_confirmed_receipt() {
        let dir = std::env::temp_dir().join(format!("devhub-cleanup-retry-{}", std::process::id()));
        let (m, node, _, _) = master(&dir);
        let hosts = [("pool-a".into(), "192.0.2.1".into())];
        m.refresh(&hosts);
        let mut first = Req::new("a", Kind::Build);
        first.whole = true;
        assert!(serve(&m, "lease", &first.to_json()).contains("granted"));
        assert!(serve(&m, "lease", &Req::new("b", Kind::Test).to_json()).contains("queued"));
        *node.end_answer.lock().unwrap() = Some("{\"err\":\"cleanup failed\"}".into());
        serve(&m, "release", "L1");
        for reply in ["{\"pending\":\"cleanup in progress\"}", "{\"ended\":\"L1\",\"leak\":[42]}", "{\"ended\":\"L9\",\"leak\":[]}"] {
            *node.end_answer.lock().unwrap() = Some(reply.into());
            m.end_later("pool-a");
            m.refresh(&hosts);
            assert!(serve(&m, "beat", "L2").contains("queued"), "{reply} must not free capacity");
            assert_eq!(m.sched.lock().unwrap().cleaning("L1"), Some("pool-a"), "reservation survives failed cleanup");
        }
        *node.end_answer.lock().unwrap() = None;
        m.end_later("pool-a");
        assert!(serve(&m, "beat", "L2").contains("granted"));
        serve(&m, "release", "L2");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn base64_decodes() {
        let s = makepad_network::digest::base64_encode(b"devhub lease\0x");
        assert_eq!(b64_decode(&s).unwrap(), b"devhub lease\0x");
    }
}

#[cfg(test)]
mod cost_record_tests {
    use super::*;

    /// A released run's disk growth, warm or cold on its box, is a sample of its class's disk need,
    /// and of its kind's with a work tree or without (the need of a class not measured yet); a
    /// cancelled run's, or a record that says no warmth (before 11-18), is none.
    #[test]
    fn a_released_runs_disk_growth_measures_its_class_on_its_box() {
        let mut c = CostRecords::default();
        for row in [
            r#"{"class":"prebuild","kind":"build","how":"released","wall_ms":160000,"node":"a","disk_grew_gb":1.25,"warm":false,"tree_lane":null}"#,
            r#"{"class":"prebuild","kind":"build","how":"cancelled","wall_ms":160000,"node":"a","disk_grew_gb":7.0,"warm":false}"#,
            r#"{"class":"prebuild","kind":"build","how":"released","wall_ms":160000,"node":"a","disk_grew_gb":9.0}"#,
            r#"{"class":"native x","kind":"build","how":"released","wall_ms":1000,"node":"a","disk_grew_gb":3.0,"warm":true,"tree_lane":"x","tree_rev":"r"}"#,
        ] {
            c.push(&makepad_strict_json::parse(row.as_bytes()).unwrap());
        }
        let row = |class: &str, tree: bool, warm: bool, gb: f64| (class.to_string(), "build".to_string(), "a".to_string(), tree, warm, gb);
        assert_eq!(c.disks, vec![row("prebuild", false, false, 1.25), row("native x", true, true, 3.0)], "a tree lease's record says its tree");
    }

    /// A lease whose wall was its own JIT build measures that build's cores on its OS family; a
    /// short build, a lease mostly run, a waiter on another lease's build (under 2 cores), one
    /// not released or of no OS family do not. Its class's wall leaves its `jit` phase out, and
    /// its class's cores the CPU of a build: a `+jit-build` run's class is that build.
    #[test]
    fn a_lease_that_was_its_jit_build_measures_the_build_cores() {
        let mut c = CostRecords::default();
        let line = |extra: &str| format!(r#"{{"class":"test makepad-foo","kind":"test","how":"released","wall_ms":100000,"os":"linux",{extra}}}"#);
        for extra in [
            r#""jit_ms":90000,"cpu_seconds":960"#,
            r#""jit_ms":20000,"cpu_seconds":960"#,
            r#""jit_ms":50000,"cpu_seconds":960"#,
            r#""jit_ms":90000,"cpu_seconds":50"#,
        ] {
            c.push(&makepad_strict_json::parse(line(extra).as_bytes()).unwrap());
        }
        for other in [
            r#"{"class":"test makepad-foo","kind":"test","how":"cancelled","wall_ms":100000,"os":"linux","jit_ms":90000,"cpu_seconds":960}"#,
            r#"{"class":"test makepad-foo","kind":"test","how":"released","wall_ms":100000,"jit_ms":90000,"cpu_seconds":960}"#,
        ] {
            c.push(&makepad_strict_json::parse(other.as_bytes()).unwrap());
        }
        assert_eq!(c.jit_builds, vec![("linux".to_string(), 9.6)]);
        let built = format!(r#"{{"class":"test makepad-foo{}","kind":"test","how":"released","wall_ms":100000,"os":"linux","jit_ms":90000,"cpu_seconds":960}}"#, super::super::JIT_BUILD_RUN);
        c.push(&makepad_strict_json::parse(built.as_bytes()).unwrap());
        let class: Vec<(u64, Option<f64>)> = c.records.iter().map(|r| (r.5, r.7)).collect();
        assert_eq!(class, vec![(10_000, None), (80_000, Some(9.6)), (50_000, Some(9.6)), (10_000, Some(0.5)), (10_000, None), (100_000, Some(9.6))], "the class's wall and cores (a build's CPU none of its)");
    }
}

#[cfg(test)]
mod lane_binding_tests {
    use super::*;

    /// A lane ships from one worktree: a second worktree under the same name is refused with a
    /// clear error, the first may go on, and a removed worktree's name passes to the next.
    #[test]
    fn a_second_worktree_under_one_lane_name_is_refused() {
        let base = std::env::temp_dir().join(format!("devhub-lanes-{}", std::process::id()));
        let (home, a, b) = (base.join("home"), base.join("wt-a"), base.join("wt-b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let req = |dir: &Path| {
            let mut r = Req::new("fablang", super::super::Kind::Gate);
            r.repo_dir = Some(dir.to_string_lossy().into_owned());
            r
        };
        assert!(bind_lane(&home, &req(&a)).is_ok());
        assert!(bind_lane(&home, &req(&a)).is_ok(), "the bound worktree goes on");
        let e = bind_lane(&home, &req(&b)).unwrap_err();
        assert!(e.contains("already ships from") && e.contains("own lane name"), "{e}");
        // a lease with a revision ships nothing into the lane dir: never refused
        let mut rev = req(&b);
        rev.rev = Some("rc-x,commercial=main".into());
        assert!(bind_lane(&home, &rev).is_ok());
        // the first worktree is removed (landed): the name passes on
        std::fs::remove_dir_all(&a).unwrap();
        assert!(bind_lane(&home, &req(&b)).is_ok());
        assert!(std::fs::read_to_string(home.join("lanes.conf")).unwrap().contains(&b.to_string_lossy().into_owned()));
        let _ = std::fs::remove_dir_all(&base);
    }
}

//! The master's orchestration jobs, in the master itself (no shell waiters, no .txt ledgers):
//! - [`lane`]: the lane worktree lifecycle (new, adopt, cleanup after landing, drop);
//! - [`job`]: async jobs: one command run each at a worktree snapshot, placed on a free box, the
//!   box released when it ends;
//! - [`verify`]: the rolling CI verifier of the newest landed work + main pair;
//! - [`jitlegs`]: long JIT correctness legs after input changes, outside every gate;
//! - [`warm`]: warm dev JITs and test code caches on active lane boxes and one spare per lane;
//! - [`allapps`]: `makepad check` of every app, example and WM package, hourly when idle;
//! - [`push`]: a requested commit or the newest landed tip to origin/work, one commit per area ([`group`]);
//! - [`live`]: a long-running app on a box that the worktree's edits hot-patch into;
//! - [`roll`]: the self-update of the hubs, the WM-supervised services and the master itself;
//! - [`show`]: the latest landed build of an app on one of the user's display devices, tracked;
//! - [`after`]: `devhub after <condition> -- <cmd>`, run once the condition holds;
//!
//! Their state is [`crate::state`] (shared with `devhub land` and `lanes`); every change is an
//! event on the master's stream (`devhub watch <kinds>`). On the user's Mac the master runs only
//! git and leases: every build and test goes to a node.

pub mod after;
pub mod allapps;
pub mod upstream;
mod upstream_drive;
pub mod dockbuild;
pub mod arm;
pub mod ci;
pub mod ci_status;
mod checkout;
pub mod cli;
pub mod fuzz;
pub mod group;
pub mod jitlegs;
pub mod warm;
pub mod job;
pub mod lane;
pub mod slot;
pub mod live;
pub mod live_shadow;
pub mod promote;
pub mod push;
pub mod roll;
pub mod show;
pub mod leg;
pub mod verify;
// The fake pool advertises this host; the gate requires Linux app boots.
#[cfg(all(test, target_os = "linux"))]
mod restart_tests;

use crate::lease::master::LeaseMaster;
use crate::state::{Pair, Store};
pub use crate::state::short;
use makepad_remote::json_str;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The control services of the jobs (`cli` talks to them).
pub const SERVICES: [&str; 17] = ["checkout", "overlay-shadow", "lane", "job", "live", "show", "verify", "jitlegs", "warm", "after", "allapps", "upstream", "dockbuild", "push", "state", "ci", "master"];

/// What every job has: the state, the leases, the checkout the master serves.
pub struct Ctx {
    pub store: Arc<Store>,
    pub leases: Arc<LeaseMaster>,
    /// the master's machine name (`after … -- launch <it>` launches here)
    pub machine: String,
    /// the user checkout (makepad `work`; commercial `main` in its `apps/commercial`)
    pub repo: PathBuf,
    /// where the jobs keep their state files and logs (`~/.makepad/devhub`)
    pub home: PathBuf,
    /// the lane worktrees' dirty sets (the OS file monitor on the lanes root)
    pub monitor: Arc<crate::monitor::Monitor>,
}

impl Ctx {
    pub fn commercial(&self) -> PathBuf {
        self.repo.join("apps/commercial")
    }

    /// Where the jobs keep their logs (`~/.makepad/devhub/<job>`).
    pub fn logs(&self, job: &str) -> PathBuf {
        self.home.join(job)
    }
}

/// The checkout this master was built from: the one it serves.
pub fn repo() -> PathBuf {
    #[cfg(test)]
    if let Some(r) = std::env::var_os("DEVHUB_TEST_REPO") {
        return r.into();
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap_or_else(|_| Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

/// Registers the services and starts the jobs (the master only).
pub fn start(ep: &makepad_remote::Endpoint, machine: &str, leases: Arc<LeaseMaster>, publish: crate::state::Publish) {
    let store = crate::state::Store::open(&crate::proto::home(), machine, publish).expect("workflow state must open before services start");
    let repo = repo();
    for dir in [repo.clone(), repo.join("apps/commercial")] {
        if dir.join(".git").exists() {
            if let Err(e) = crate::ci_merge::install_merge_driver(&dir, &repo) {
                store.event("ci", crate::proto::Sev::Err, format!("ci merge driver: {e}"), None);
            }
        }
    }
    let monitor = crate::monitor::Monitor::start(&[crate::lease::wt::root_of(&repo)]);
    if let Some(e) = &monitor.error {
        store.event("lane", crate::proto::Sev::Warn, format!("lane: the file monitor did not start ({e}); dirty sets come from git status"), None);
    }
    if let Err(e) = roll::keep_started_binary(&repo) {
        store.event("update", crate::proto::Sev::Warn, format!("{e}: a rollback goes back to the file a restart finds"), None);
    }
    // a lane's lease comes from the worktree the lane registry holds for it
    let lanes = store.clone();
    leases.set_lane_trees(Arc::new(move |lane: &str| lanes.read(|d| d.lanes.iter().rev().find(|l| l.name == lane && l.state == "live").map(|l| l.path.to_string()))));
    let ctx = Arc::new(Ctx { store, leases, machine: machine.to_string(), repo, home: crate::proto::home(), monitor });
    // a build a self-update exec'd into rolls back by itself should it panic in its first minutes
    roll::guard_fresh_build(&ctx);
    for svc in SERVICES {
        let c = ctx.clone();
        ep.register(svc, 1, makepad_remote::lines::service(svc, Arc::new(move |line, out| serve(&c, svc, line, out))));
    }
    let _ = CTX.set(ctx);
}

/// Starts the workflow threads, once the control socket listens: they ask for leases on it, and a
/// job that asked before it was there failed for good (five jobs, 2026-10-31).
pub fn go() {
    let Some(ctx) = ctx().cloned() else { return };
    let c = ctx.clone();
    let _ = std::thread::Builder::new().name("devhub-preempt".into()).spawn(move || {
        let mut last = 0;
        loop {
            preempt(&c, &mut last);
            std::thread::sleep(std::time::Duration::from_secs(5));
        }
    });
    live::start(ctx.clone());
    lane::start(ctx.clone());
    job::start(ctx.clone());
    show::start(ctx.clone());
    // the commit this master runs, read at its start (the checkout moves on)
    let _ = crate::lease::caps::hub_rev();
    roll::start(ctx.clone());
    ci::start(&ctx);
    verify::start(ctx.clone());
    jitlegs::start(ctx.clone());
    warm::start(ctx.clone());
    ci_status::start(ctx.clone());
    after::start(ctx.clone());
    allapps::start(ctx.clone());
    upstream::start(ctx.clone());
    dockbuild::start(ctx.clone());
    // the workflows read their records back above: a lease of the master's own work that no
    // record names has nothing that follows it, and frees its box now
    let named = ctx.store.read(|d| {
        let mut ids = std::collections::HashSet::new();
        strings_of(&d.to_value(), &mut ids);
        ids
    });
    ctx.leases.end_unfollowed(&|id| named.contains(id) || roll::follows_room(id));
}

/// Every string in `v` (a record names a lease by its id, wherever it sits).
fn strings_of(v: &makepad_strict_json::Value, out: &mut std::collections::HashSet<String>) {
    use makepad_strict_json::Value;
    match v {
        Value::Str(s) => { out.insert(s.clone()); }
        Value::Arr(a) => a.iter().for_each(|x| strings_of(x, out)),
        Value::Obj(o) => o.iter().for_each(|(_, x)| strings_of(x, out)),
        _ => {}
    }
}

static CTX: std::sync::OnceLock<Arc<Ctx>> = std::sync::OnceLock::new();

/// The jobs' context once the master started them (the menu bar reads the verify state from it).
pub fn ctx() -> Option<&'static Arc<Ctx>> {
    CTX.get()
}

/// The master's lease scheduler (None outside a master).
pub fn leases() -> Option<Arc<LeaseMaster>> {
    CTX.get().map(|c| c.leases.clone())
}

/// The rustc the boxes of `os` run, when most of them agree (verify and CI take only those: a box
/// on another toolchain makes the agree fixtures disagree). On a tie among `os`'s boxes the
/// fleet-wide majority decides when it is one of the tied versions; None only when it is not
/// (nothing is held back then, said once). Every box off the fleet's own version is said once, as
/// an error.
pub fn fleet_rustc(ctx: &Ctx, os: &str) -> Option<String> {
    let nodes = ctx.leases.nodes();
    let versions: Vec<(String, String, String)> = nodes.iter().filter(|n| n.up).filter_map(|n| n.caps.as_ref().map(|c| (n.name.clone(), c.os.to_ascii_lowercase(), c.rustc.to_string()))).filter(|(_, _, v)| !v.is_empty()).collect();
    static SAID: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap();
    let mut say_once = |key: (String, String), sev: crate::proto::Sev, line: String| {
        if !said.contains(&key) {
            said.push(key);
            ctx.store.event("toolchain", sev, line, None);
        }
    };
    if let Some(fleet) = top_version(versions.iter().map(|(_, _, v)| v)).one() {
        for (node, _, v) in versions.iter().filter(|(_, _, v)| *v != fleet) {
            say_once((node.clone(), v.clone()), crate::proto::Sev::Err, format!("toolchain: {node} runs rustc {v}, most of the fleet {fleet} (verify and CI hold back a box that is off its own OS's majority; the box's owner updates it)"));
        }
    }
    let os = os.to_ascii_lowercase();
    let pick = os_rustc(versions.iter().map(|(_, o, v)| (o.as_str(), v.as_str())), &os);
    if let Err(tied) = &pick {
        if !tied.is_empty() {
            say_once((format!("tie:{os}"), tied.join(" ")), crate::proto::Sev::Warn, format!("toolchain: the {os} boxes split evenly between rustc {} and the fleet's majority is none of them; verify and CI do not pin rustc for {os} legs until one side is updated", tied.join(" and ")));
        }
    }
    pick.ok()
}

/// The versions that occur most often (one: a majority; several: a tie; none: no versions).
struct Top(Vec<String>);

impl Top {
    fn one(&self) -> Option<String> {
        (self.0.len() == 1).then(|| self.0[0].clone())
    }
}

fn top_version<'a>(of: impl Iterator<Item = &'a String>) -> Top {
    let mut count: std::collections::BTreeMap<&String, usize> = std::collections::BTreeMap::new();
    for v in of {
        *count.entry(v).or_default() += 1;
    }
    let best = count.values().copied().max().unwrap_or(0);
    Top(count.into_iter().filter(|(_, n)| *n == best && best > 0).map(|(v, _)| v.clone()).collect())
}

/// `os`'s rustc from the up boxes' (os, rustc) pairs: its own majority, or on a tie the
/// fleet-wide majority when that is one of the tied versions. Err holds the tied versions when
/// neither decides (empty: `os` has no boxes).
fn os_rustc<'a>(boxes: impl Iterator<Item = (&'a str, &'a str)> + Clone, os: &str) -> Result<String, Vec<String>> {
    let own: Vec<String> = boxes.clone().filter(|(o, _)| *o == os).map(|(_, v)| v.to_string()).collect();
    let top = top_version(own.iter());
    if let Some(v) = top.one() {
        return Ok(v);
    }
    let all: Vec<String> = boxes.map(|(_, v)| v.to_string()).collect();
    match top_version(all.iter()).one() {
        Some(fleet) if top.0.contains(&fleet) => Ok(fleet),
        _ => Err(top.0),
    }
}

/// Lane work that waited this long takes a box from background work.
pub const PREEMPT_AFTER_MS: u64 = 30_000;

/// The arch and os a lease's needs ask for, in caps' words (`x64` is `x86_64`).
pub(crate) fn fits(needs: &[(String, String)], caps: Option<&crate::lease::Caps>) -> bool {
    let Some(c) = caps else { return false };
    needs.iter().all(|(k, v)| match k.as_str() {
        "arch" => {
            let want = match v.as_str() {
                "x64" | "x86_64" | "amd64" => "x86_64",
                "arm64" | "aarch64" => "aarch64",
                other => other,
            };
            want.eq_ignore_ascii_case("any") || c.arch == want
        }
        // (a MakepadOS box runs Linux work in its guest)
        "os" => c.os == *v || v == "linux" && c.os == "makepados" && crate::lease::sched::linux_vm(c),
        _ => true,
    })
}

/// Preempts background work for lane work that waited [`PREEMPT_AFTER_MS`]: the youngest running
/// background lease on a box the waiting lease then starts on ends cleanly; its leg asks again.
/// Ending one for anything less loses its work and gains nothing: a timed lease waiting for
/// another box, and screen leases behind another lane's, ended CI leases every 30 s, so one 47 s
/// shard took 171 attempts and three hours (11-04).
pub fn preempt(ctx: &Ctx, last: &mut u64) {
    use crate::lease::sched::State;
    let now = crate::proto::wall_ms();
    let view: Vec<_> = ctx.leases.view().into_iter().filter(|l| l.priority != crate::lease::Priority::Interactive).collect();
    if now.saturating_sub(*last) < PREEMPT_AFTER_MS { return; }
    // Interactive work drains successors in the scheduler; only background work uses this path.
    let mut cands: Vec<_> = view.iter().filter(|l| l.state == State::Queued && crate::lease::sched::owed_leg(l)).collect();
    // (a box's prebuild ends nothing: nobody waits on it)
    cands.extend(view.iter().filter(|l| l.state == State::Queued && !leg::is_background(l) && !l.req.upkeep() && now.saturating_sub(l.asked_ms) > PREEMPT_AFTER_MS));
    cands.sort_by_key(|l| (!crate::lease::sched::owed_leg(l), l.asked_ms));
    // what may end, by box (owed background work asked at OWED_PRIO: it keeps its box)
    let mut boxes: std::collections::BTreeMap<&str, Vec<&crate::lease::sched::Lease>> = Default::default();
    for l in view.iter().filter(|l| matches!(l.state, State::Granted | State::Starting) && l.req.prio >= leg::BACKGROUND_PRIO) {
        if let (false, Some(node)) = (matches!(l.req.kind, crate::lease::Kind::Long | crate::lease::Kind::Test | crate::lease::Kind::Screen | crate::lease::Kind::Timed), l.node.as_deref()) {
            boxes.entry(node).or_default().push(l);
        }
    }
    let victim_for = |starved: &crate::lease::sched::Lease| {
        boxes.iter()
            .filter(|(node, here)| ctx.leases.starts_without(&starved.id, node, &here.iter().map(|l| l.id.clone()).collect::<Vec<_>>()))
            .flat_map(|(_, here)| here.iter().copied())
            .max_by_key(|l| l.granted_ms.unwrap_or(0))
    };
    let Some((starved, victim)) = cands.into_iter().find_map(|c| victim_for(c).map(|v| (c, Some(v)))) else { return };
    let Some(v) = victim else { return };
    *last = now;
    leg::mark_preempted(&v.id);
    let mut out = Vec::new();
    ctx.leases.serve("release", &v.id, &mut out);
    ctx.store.event(
        "lease",
        crate::proto::Sev::Info,
        format!("preempt: background {} ({}) on {} ends for {} of {}, waiting {} s; it asks again later", v.id, v.req.lane, v.node.as_deref().unwrap_or("?"), starved.id, starved.req.lane, now.saturating_sub(starved.asked_ms) / 1000),
        None,
    );
}

/// Every record on the master's stream (a parked panic pauses its job).
pub fn on_record(r: &crate::proto::Record) {
    // JIT ownership is independent of the app/lane that happened to expose it.
    if matches!(r.kind.as_str(), "patch_failed" | "jit_error" | "jit_hot") { return; }
    roll::on_record(r);
    if let Some(ctx) = CTX.get() {
        job::on_record(ctx, r);
        show::on_record(ctx, r);
        live::on_record(ctx, r);
    }
}

fn serve(ctx: &Arc<Ctx>, svc: &str, line: &str, out: &mut Vec<String>) {
    let r = match svc {
        "checkout" => checkout::serve(ctx, line),
        "overlay-shadow" => crate::lease::shadow::serve(ctx, line),
        "lane" => lane::serve(ctx, line),
        "job" => job::serve(ctx, line),
        "show" => show::serve(ctx, line),
        "live" => live::serve(ctx, line),
        "verify" => verify::serve(ctx, line),
        "jitlegs" => jitlegs::serve(ctx, line),
        "warm" => warm::serve(line),
        "after" => after::serve(ctx, line),
        "allapps" => allapps::serve(ctx, line),
        "upstream" => upstream::serve(ctx, line),
        "dockbuild" => dockbuild::serve(ctx, line),
        "push" => push::serve(ctx, line),
        "ci" => ci::serve(ctx, line),
        // builds work's tip and answers how that went: the exec follows the answer, a failed
        // build keeps this master running (and is in the inbox too). On the tip already (its
        // self-update came first) it says so: an exec onto the same build only drops what runs
        // through it (a job's JIT build twice in 2 min, 11-02); unless that build is known bad (it
        // panicked), when a fresh start of it is what is left. `hub_rev` is the build it runs, a
        // rolled-back one's too (`roll::rollback_master`).
        "master" if line.trim() == "master restart" => git(&ctx.repo, &["rev-parse", "refs/heads/work"])
            .and_then(|work| if work == crate::lease::caps::hub_rev() && roll::bad_build(&ctx.home, &work).is_none() { Ok(format!("the master already runs work's tip {}: nothing to restart", short(&work))) } else { roll::restart_master(ctx, &work, "`devhub master restart`", true) })
            .map(|done| format!("{{\"restart\":{}}}", json_str(&done))),
        "master" if line.trim() == "master rollback" => roll::rollback_master(ctx, "`devhub master rollback`").map(|done| format!("{{\"restart\":{}}}", json_str(&done))),
        "state" => {
            let name = line.split_whitespace().nth(1);
            ctx.store.read(|d| d.section(name)).ok_or_else(|| format!("no state section `{}` (verify jitlegs allapps after pushes lanes jobs)", name.unwrap_or("")))
        }
        _ => Err(format!("no service {svc}")),
    };
    out.push(r.unwrap_or_else(|e| err(&e)));
}

pub fn err(e: &str) -> String {
    format!("{{\"err\":{}}}", json_str(e))
}

/// `git -C <dir> <args>`: its stdout (trimmed), or why it failed.
#[track_caller]
pub fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let o = crate::git_exec::command()
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !o.status.success() {
        let e = String::from_utf8_lossy(&o.stderr);
        return Err(format!("git {}: {}", args.first().unwrap_or(&""), crate::proto::clean(e.trim(), 300)));
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// `git merge-base --is-ancestor a b`, in-process ([`crate::gitread`]).
pub fn is_ancestor(dir: &Path, a: &str, b: &str) -> bool {
    crate::gitread::is_ancestor(dir, a, b)
}

/// The newest landed pair: work and commercial main, read twice, never while a landing moves them
/// (`land-ff.lock` in the makepad repo's common dir). No ref is written and no git process starts:
/// the refs are read as files (a few stats and small reads), so pollers may call it every second.
pub fn snapshot(repo: &Path) -> Option<Pair> {
    let mk = makepad_git::repository_paths(repo).ok()??;
    let com = makepad_git::repository_paths(&repo.join("apps/commercial")).ok()??;
    let lock = mk.common_dir.join("land-ff.lock");
    if lock.exists() {
        return None;
    }
    let sha = |p: &makepad_git::RepositoryPaths, name: &str| makepad_git::refs::resolve_ref_in(&p.git_dir, &p.common_dir, name).ok().map(|o| o.to_hex());
    let read = || Some(Pair { work: sha(&mk, "refs/heads/work")?, main: sha(&com, "refs/heads/main")? });
    let (a, b) = (read()?, read()?);
    (a == b && a.valid() && !lock.exists()).then_some(a)
}

/// The landed tips of every followed repository ([`crate::nested::branches`]): [`snapshot`]'s pair,
/// and each other nested repository's branch tip.
pub fn snapshot_pin(repo: &Path) -> Option<crate::lease::Pin> {
    let pair = snapshot(repo)?;
    let mut pin = crate::lease::Pin::at(&pair.work).with(crate::state::PAIRED, &pair.main);
    for (name, branch) in crate::nested::branches(repo).into_iter().filter(|(n, _)| n != crate::state::PAIRED) {
        pin.nested.insert(name.clone(), crate::gitread::rev(&repo.join(crate::nested::dir(&name)), &format!("refs/heads/{branch}"))?);
    }
    Some(pin)
}

/// `5s`, `3m`, `2h`, `4d` ago.
pub fn age(ms: u64) -> String {
    if ms == 0 {
        return "-".into();
    }
    let s = crate::proto::wall_ms().saturating_sub(ms) / 1000;
    match s {
        0..=119 => format!("{s}s"),
        120..=7199 => format!("{}m", s / 60),
        7200..=172_799 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

/// A run id from the wall clock: `20261030T110641Z` (UTC).
pub fn stamp(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // civil from days (Howard Hinnant's algorithm)
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", rest / 3600, (rest / 60) % 60, rest % 60)
}

/// Removes the oldest run dirs/logs of a job beyond `keep` (names are stamps, so they sort by age).
pub fn prune(dir: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut names: Vec<String> = rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.len() >= 16 && n.as_bytes()[8] == b'T').collect();
    names.sort();
    for n in names.iter().take(names.len().saturating_sub(keep)) {
        let p = dir.join(n);
        if p.is_dir() {
            let _ = std::fs::remove_dir_all(&p);
        } else {
            let _ = std::fs::remove_file(&p);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stamps_are_utc_and_sort() {
        assert_eq!(super::stamp(0), "19700101T000000Z");
        assert_eq!(super::stamp(1_793_358_401_000), "20261030T110641Z");
        assert!(super::stamp(1_793_358_401_000) < super::stamp(1_793_358_402_000));
    }
}

#[cfg(test)]
mod preempt_tests {
    #[test]
    fn needs_fit_a_box_by_arch_and_os() {
        let caps = crate::lease::Caps { arch: "x86_64".into(), os: "linux".into(), ..Default::default() };
        let n = |s: &str| crate::lease::sched::parse_needs(s);
        assert!(super::fits(&n("arch=x64,os=linux,role=pool"), Some(&caps)));
        assert!(!super::fits(&n("arch=arm64,os=macos"), Some(&caps)));
        assert!(super::fits(&n(""), Some(&caps)));
        assert!(!super::fits(&n(""), None));
        let guest = crate::lease::Caps { arch: "aarch64".into(), os: "makepados".into(), vm: vec!["linux-arm64".into()], ..Default::default() };
        for needs in ["os=linux,arch=any", "os=linux,arch=arm64", "os=makepados"] { assert!(super::fits(&n(needs), Some(&guest)), "{needs}"); }
        assert!(super::fits(&n("os=linux,arch=any"), Some(&caps)));
        assert!(!super::fits(&n("os=linux,arch=x64"), Some(&guest)));
        assert!(!super::fits(&n("os=linux"), Some(&crate::lease::Caps { vm: vec![], ..guest })));
    }

    #[test]
    fn a_tie_on_one_os_takes_the_fleets_majority() {
        let fleet = [("macos", "1.99.1"), ("macos", "1.100.0"), ("linux", "1.100.0"), ("linux", "1.100.0"), ("windows", "1.100.0")];
        let pick = |boxes: &[(&'static str, &'static str)], os: &str| super::os_rustc(boxes.iter().copied(), os);
        // one Mac per toolchain: the fleet's 1.100.0 decides, so the older Mac is held back
        assert_eq!(pick(&fleet, "macos"), Ok("1.100.0".to_string()), "a per-OS tie falls back to the fleet's majority");
        assert_eq!(pick(&fleet, "linux"), Ok("1.100.0".to_string()), "an OS with its own majority keeps it");
        // a majority of its own wins over the fleet's
        let own = [("macos", "1.99.1"), ("macos", "1.99.1"), ("macos", "1.100.0"), ("linux", "1.100.0"), ("linux", "1.100.0"), ("linux", "1.100.0")];
        assert_eq!(pick(&own, "macos"), Ok("1.99.1".to_string()), "an OS's own majority is not overruled by the fleet");
        // the fleet's majority is not among the tied versions: nothing to pin
        let split = [("macos", "1.98.0"), ("macos", "1.99.1"), ("linux", "1.100.0"), ("linux", "1.100.0")];
        assert_eq!(pick(&split, "macos"), Err(vec!["1.98.0".to_string(), "1.99.1".to_string()]), "a tie the fleet cannot decide names its versions");
        // the fleet itself tied: no fallback either
        let even = [("macos", "1.99.1"), ("macos", "1.100.0")];
        assert_eq!(pick(&even, "macos"), Err(vec!["1.100.0".to_string(), "1.99.1".to_string()]), "a fleet-wide tie decides nothing");
        assert_eq!(pick(&fleet, "freebsd"), Err(vec![]), "an OS without boxes has no rustc");
    }
}

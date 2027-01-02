//! A command under a lease, run by the master itself (verify legs, allapps): the lease is asked on
//! the master's own control socket like any CLI's, this process holds it and beats it, the node
//! runs the command in the lease's tree at the pinned commits, and its output streams into a log
//! file here. The run lives on the node, which keeps its output and exit code: a restarted master
//! takes the lease back ([`lease_held`]) and follows the run from where its log stands
//! ([`Held::attach`], [`Held::follow`]).

use crate::cli::ask;
use crate::lease::master::{LeaseMaster, LocalHold};
use crate::lease::sched::{parse_needs, Req};
use crate::lease::Kind;
use makepad_remote::link::{Client, Target};
use makepad_strict_json::Value;
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BEAT: Duration = Duration::from_secs(2);
/// How long node calls may fail in a row (a link coming back) before the run counts as lost. A
/// box off the network ([`crate::lease::master::host_gone`]) counts no time here: the master's
/// outage rule ([`crate::lease::sched::Sched::caps_missed`]) ends the lease or keeps it, and the
/// lease's beat says which. A 90 s clock of its own ended runs the master kept through a bench
/// Mac's sleep, its runs going on there (11-26).
const NODE_GRACE: Duration = Duration::from_secs(90);
/// How long a run's start waits out its node's hub restarting for the self-update (a `cargo run`).
const HUB_RESTART_FOR: Duration = Duration::from_secs(900);
/// The exit a node reports for a run whose end it did not see (its hub restarted under it).
const EXIT_UNKNOWN: i32 = -1;
/// Ends what a run's holder hears when its box's hub did not see the run end ([`EXIT_UNKNOWN`]).
const NO_END_SEEN: &str = "'s hub did not see the run end";
/// Ends the error of an ask the master or a box answered with nothing ([`first`]).
const NO_ANSWER: &str = ": no answer";

/// Starts the error of a run the node refused (its argv, its overlay): the same ask on another
/// box is refused again, so it is the run's result, not a lost box.
pub const REFUSED: &str = "refused: ";

pub struct Spec {
    pub lane: String,
    pub agent: String,
    pub kind: Kind,
    /// `arch=x64,os=linux,role=pool`
    pub needs: String,
    pub prio: i32,
    /// the pair's `--rev` (pinned here); empty: none, a lease nothing runs under (a hub build's room)
    pub rev: String,
    pub repo_dir: String,
    /// the node it runs on (it waits for it)
    pub node: Option<String>,
    /// when the work first asked for a box (None: now): its place in the queue
    pub since_ms: Option<u64>,
}

/// Background work (verify legs, allapps) asks at this priority or lower; it never runs ahead of
/// lanes and landings: it asks no lease while one of theirs waits, withdraws a queued request
/// when one starts waiting, holds at most N-2 of the N dev boxes, and a running background lease
/// is preempted when lane work has waited ~30 s ([`super::preempt`]).
pub const BACKGROUND_PRIO: i32 = 9;

/// The fair share: a background run going this long is owed boxes. Its work stops stepping back for
/// waiting lane work and asks at [`OWED_PRIO`], so it takes the next free box ahead of new lane
/// leases (landing gates still go first); running lane leases are never ended for it, and as it is
/// no longer background it is not preempted. Verify first and past the N-2 cap too, then jitlegs,
/// allapps later. A CI gate run's shards age the same way ([`owes`]); a sweep's never do.
/// Counted from the run's start in the state: no master restart, preemption or re-ask starts it over.
fn owed_after(agent: &str) -> Duration {
    match agent {
        "devhub-verify" => Duration::from_secs(20 * 60),
        "devhub-jitlegs" => Duration::from_secs(30 * 60),
        _ => Duration::from_secs(40 * 60),
    }
}

/// When the run an agent's lease is for started.
fn run_started_ms(agent: &str) -> Option<u64> {
    super::ctx()?.store.read(|d| match agent {
        "devhub-verify" => d.verify.run.as_ref().map(|r| r.started_ms),
        "devhub-allapps" => d.allapps.running.as_ref().map(|r| r.at_ms),
        "devhub-jitlegs" => d.jitlegs.runs.last().filter(|r| r.ended_ms == 0).map(|r| r.started_ms),
        // (the gate run's: a sweep's run start is not counted, and it never ages)
        "devhub-ci" => d.ci.run.as_ref().map(|r| r.started_ms),
        _ => None,
    })
}

/// Whether work asked `waited` into its run is owed boxes ([`owed_after`]): background work at
/// the background priority (`background`: what steps back for waiting lane work), and a CI gate
/// run's ci-kind shards, which the scheduler alone queues behind lane work
/// ([`crate::lease::sched::owed_ci`]). Owed, it asks at [`OWED_PRIO`]: ahead of new lane leases,
/// still after landing gates and interactive work, within the background cap (a ci-kind shard
/// within its box's CI slot). A gate run waited hours behind landings, 30 of its 117 shards
/// unplaced, and found its reds hours late (11-24).
pub(crate) fn owes(background: bool, kind: Kind, priority: crate::lease::Priority, prio: i32, agent: &str, waited: Duration) -> bool {
    prio == BACKGROUND_PRIO && (background || kind == Kind::Ci && priority == crate::lease::Priority::Background) && waited > owed_after(agent)
}

/// The priority of owed background work: just ahead of a lane's default.
pub const OWED_PRIO: i32 = crate::lease::sched::DEFAULT_PRIO - 1;

/// The agents whose leases are background work (also once owed: they count to the N-2 cap).
const BACKGROUND_AGENTS: [&str; 4] = crate::lease::sched::OWN_LEG_AGENTS;

/// Background leases the master ended for waiting lane work: their legs ask again.
static PREEMPTED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// A queued or starting ask's wait line, as [`Held::acquire_following`] tells its waiter: its id,
/// state and reason, and a queued exclusive ask's expected start as its asker reads it in `devhub
/// lease` (minutes, in 5-minute steps past 10, so it changes the line at most once a step). A
/// live session's timed start said only what held its box: one waited 26 min on a box with no
/// word of how long (11-23).
fn wait_line(id: &str, v: &Value) -> String {
    let eta = if s(v, "state") == "queued" { crate::lease::client::eta_of(v) } else { String::new() };
    format!("{} {} {}{eta}", id, s(v, "state"), s(v, "reason"))
}

/// The ask a wait line of [`Held::acquire_following`] names: its answers' lines start with the
/// ask's id (`L12 queued <reason>`, `L12 granted`). None for a line before the ask (held back,
/// owed a box).
pub fn asked_lease(line: &str) -> Option<&str> {
    let w = line.split(' ').next()?;
    (w.len() > 1 && w.starts_with('L') && w[1..].bytes().all(|b| b.is_ascii_digit())).then_some(w)
}

pub fn mark_preempted(id: &str) {
    let mut p = PREEMPTED.lock().unwrap();
    if p.len() > 64 {
        p.clear();
    }
    p.push(id.to_string());
}

/// Whether the master preempted lease `id` (and forgets it).
pub fn was_preempted(id: &str) -> bool {
    let mut p = PREEMPTED.lock().unwrap();
    match p.iter().position(|x| x == id) {
        Some(i) => {
            p.remove(i);
            true
        }
        None => false,
    }
}

/// Why background work must not ask (or keep asking) for a box now; `mine`: its queued request.
pub fn background_block(lm: &crate::lease::master::LeaseMaster, mine: Option<&str>, needs: &[(String, String)], pin: Option<&str>) -> Option<String> {
    use crate::lease::sched::State;
    let view = lm.view();
    let nodes = lm.nodes();
    let other = |id: &str| mine != Some(id);
    // lane work holds background work back only on boxes both could use, including the asking request's --node pin
    let usable = |want: &[(String, String)], pin: Option<&str>, n: &crate::lease::sched::NodeView| n.up && n.dev && !n.role().users() && pin.is_none_or(|p| p == n.name) && super::fits(want, n.caps.as_ref());
    let shared = |l: &crate::lease::sched::Lease| nodes.iter().any(|n| usable(needs, pin, n) && usable(&l.req.needs, l.req.node.as_deref(), n));
    // lane work goes first, and a box beyond what it waits for is not taken from it
    let waiting: Vec<_> = view.iter().filter(|l| l.state == State::Queued && l.req.kind != Kind::Ci && !l.lane_capped() && l.req.prio < BACKGROUND_PRIO && !is_background(l) && other(&l.id) && shared(l)).collect();
    if let Some(l) = waiting.first() {
        let free = nodes.iter().filter(|n| usable(needs, pin, n) && !n.draining && !view.iter().any(|l| matches!(l.state, State::Granted | State::Starting) && l.node.as_deref() == Some(n.name.as_str()) && !matches!(l.req.kind, Kind::Ci | Kind::Inspect))).count();
        if free <= waiting.len() {
            return Some(format!("lane work waits for a box this could take ({} of {}; {} waiting, {free} free)", l.id, l.req.lane, waiting.len()));
        }
    }
    background_cap(lm, mine)
}

pub fn is_background(l: &crate::lease::sched::Lease) -> bool {
    l.priority == crate::lease::Priority::Background && (l.req.prio >= BACKGROUND_PRIO || l.req.agent.as_deref().is_some_and(|a| BACKGROUND_AGENTS.contains(&a)))
}

/// Background work (owed included) holds at most N-2 of the N dev boxes.
fn background_cap(lm: &crate::lease::master::LeaseMaster, mine: Option<&str>) -> Option<String> {
    use crate::lease::sched::State;
    let view = lm.view();
    let n = lm.nodes().iter().filter(|n| n.up && n.dev && !n.role().users()).count();
    let running = view.iter().filter(|l| matches!(l.state, State::Granted | State::Starting) && l.req.kind != Kind::Ci && is_background(l) && mine != Some(l.id.as_str())).count();
    (running + 1 > n.saturating_sub(2)).then(|| format!("background holds {running} of {n} boxes (at most N-2)"))
}

/// Whether a granted lease is live here: one a previous master held comes back through
/// `leases.live`, or it ended with no holder.
pub fn lease_held(ctx: &super::Ctx, id: &str) -> bool {
    !id.is_empty() && ctx.leases.view().iter().any(|l| l.id == id && l.state == crate::lease::sched::State::Granted)
}

/// What a run's holder hears of a lease that ended under it. Disk: why too, it is the job's result.
/// Hung too: how long it sat idle and how starved its box was, for whoever reads the red.
fn ended_error(id: &str, st: &Value) -> String {
    let how = s(st, "how");
    // (a lease devhub ended for its app's parked panic says the panic: a job's result carries it)
    if matches!(how.as_str(), "disk" | "memory" | "panicked" | "hung" | "stopped") { format!("{id} ended ({how}): {}", s(st, "reason")) } else { format!("{id} ended ({how})") }
}

/// [`ended_error`] of a granted lease that ended `how` for `reason`, as a run hears it.
#[cfg(test)]
pub(crate) fn ended_error_for_test(id: &str, how: &str, reason: &str) -> String {
    ended_error(id, &json(&format!("{{\"how\":{},\"reason\":{}}}", makepad_remote::json_str(how), makepad_remote::json_str(reason))).unwrap())
}

/// What an asker hears of its lease that ended before its grant.
fn ask_ended(id: &str, st: &Value) -> String {
    format!("{id} ended ({}): {}", s(st, "how"), s(st, "reason"))
}

/// Whether an error says its lease ended by someone's hand (a `devhub cancel` or `devhub release`
/// of it, the user's evict or stop), granted or still asked: what it held ends with it, and is
/// never placed again.
pub fn ended_by_hand(e: &str) -> bool {
    e.split_once(" ended (").and_then(|(_, rest)| rest.split_once(')')).is_some_and(|(how, _)| matches!(how, "cancelled" | "released" | "evicted" | "stopped"))
}

/// Whether a run's error says only that its exit was lost, not how it ran: its lease ended under
/// it by no one's hand (beats the master did not hear, a holder it lost), its box's link stayed
/// down past [`NODE_GRACE`] (off the network: the master's outage rule ended it), its box's hub did not see it end, or the master or the box answered
/// an ask about it with nothing. The run may well have passed, or never started, and it is placed
/// again: a verify or jitlegs leg ([`super::verify::run_leg`]), a job ([`super::job`]), a live
/// session that has no box yet ([`super::live`]). The Mac asleep 13 min, the master took its
/// jitlegs warm leg's lease at its wake, the run long done on its box: "warm incomplete: no
/// verdict (exit lost)" (L671261, 11-08). A live test's session still queued for its box failed
/// on "beat: no answer", its test never run, and its lane asked again by hand (W4322, 11-08).
pub fn exit_lost(e: &str) -> bool {
    match e.split_once(" ended (").and_then(|(_, rest)| rest.split_once(')')) {
        Some((how, _)) => matches!(how, "expired" | "lost"),
        None => !e.starts_with(REFUSED) && (e.ends_with(NO_END_SEEN) || e.ends_with(NO_ANSWER) || crate::lease::master::unreachable(e)),
    }
}

/// A granted lease this process holds; released on drop.
pub struct Held {
    pub id: String,
    pub node: String,
    /// the `--rev` it was granted for: its spec's, or the one its queued request followed to
    pub rev: String,
    /// its work dir on its box, and the box's home there, from its start's answer (empty: taken
    /// back after a master restart, or an older hub's answer without a home)
    pub work: String,
    pub home: String,
    ctl: Client,
    released: bool,
    kept: AtomicBool,
    /// its own thread beats the lease: a slow node call must not cost it
    _beats: Beats,
    _local_hold: Option<LocalHold>,
}

/// Beats a lease until dropped.
struct Beats(Arc<AtomicBool>, std::thread::Thread);

impl Beats {
    fn start(id: &str) -> Beats {
        Self::start_on(crate::proto::control_socket(), id)
    }

    fn start_on(sock: PathBuf, id: &str) -> Beats {
        let stop = Arc::new(AtomicBool::new(false));
        let (stopped, id) = (stop.clone(), id.to_string());
        let beater = std::thread::Builder::new().name("devhub-lease-beat".into()).spawn(move || {
            let ctl = Client::new(Target::Unix(sock), "devhub-orch");
            while !stopped.load(Ordering::Acquire) {
                std::thread::park_timeout(BEAT);
                if !stopped.load(Ordering::Acquire) {
                    let _ = ask(&ctl, None, "beat", &id);
                }
            }
        });
        Beats(stop, beater.map_or_else(|_| std::thread::current(), |b| b.thread().clone()))
    }
}

impl Drop for Beats {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
        self.1.unpark();
    }
}

fn json(l: &str) -> Option<Value> {
    makepad_strict_json::parse(l.as_bytes()).ok()
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

/// The master's answer to a beat of lease `id`. An answer with no JSON first line (empty, or half
/// a line) is said in master.log: the lease, what it last said (`last`: its lane, which is
/// `live-<id>` for a live session, its state, its box, why) and what came back. A live test's
/// session queued 9 min for its box failed on "beat: no answer", unexplained (W4322, 11-08).
fn beat(ctl: &Client, id: &str, last: &str) -> Result<Value, String> {
    let lines = ask(ctl, None, "beat", id)?;
    if let Some(what) = silent(&lines) {
        eprintln!("devhub lease: {id}: the master's beat answer was {what}; it last said {last}; came back: {}", crate::proto::clean(&format!("{lines:?}"), 600));
    }
    first(Ok(lines), "beat")
}

/// What an answer is when it has no JSON first line ([`first`] says "no answer"); None: it has one.
fn silent(lines: &[String]) -> Option<&'static str> {
    match lines.first() {
        None => Some("empty"),
        Some(l) if json(l).is_none() => Some("no JSON line"),
        Some(_) => None,
    }
}

/// What a lease's state line says of it for a log: its lane, its state, its box (granted) or the
/// box its queued ask waits for, and why.
fn said(v: &Value) -> String {
    let node = [s(v, "node"), s(v, "eta_box")].into_iter().find(|n| !n.is_empty()).unwrap_or_else(|| "no box".into());
    format!("lane {} {} on {node}: {}", s(v, "lane"), s(v, "state"), crate::proto::clean(&s(v, "reason"), 300))
}

fn first(lines: Result<Vec<String>, String>, what: &str) -> Result<Value, String> {
    let lines = lines?;
    let v = lines.first().and_then(|l| json(l)).ok_or_else(|| format!("{what}{NO_ANSWER}"))?;
    match v.get("err").and_then(|e| e.as_str()) {
        Some(e) => Err(e.to_string()),
        None => Ok(v),
    }
}

impl Held {
    /// Asks for the lease and waits for its grant; `on_wait` hears each queue state line, and
    /// `stop` (asked every beat) gives the request up. A leg's lane is its class: asked with none,
    /// its runs were measured under their first command (`git rev-parse HEAD`, every leg's) and
    /// its asks looked under the bare kind, so a leg never got its measured RAM (a jitlegs leg
    /// asked 6 GB for a 4.3 GB peak, 11-03).
    pub fn acquire(spec: &Spec, on_wait: &mut dyn FnMut(&str), stop: &dyn Fn() -> bool) -> Result<Held, String> {
        Self::acquire_with(spec, &|r| r.class = format!("leg:{}", spec.lane).into(), on_wait, stop)
    }

    /// Applies run-specific source and cost wishes before the request enters the queue.
    pub fn acquire_with(spec: &Spec, configure: &dyn Fn(&mut Req), on_wait: &mut dyn FnMut(&str), stop: &dyn Fn() -> bool) -> Result<Held, String> {
        Self::acquire_following(spec, configure, on_wait, stop, &mut || None)
    }

    /// [`Self::acquire_with`] for work whose target moves while it waits (a box's prebuild or
    /// prewarm, which each landing supersedes): `follow` (asked every beat) names the newer
    /// `--rev`, and the queued request takes it in place, keeping its id, its place in the queue
    /// and its age ([`crate::lease::sched::Sched::retarget`]). Granted meanwhile, it keeps the
    /// grant; [`Held::rev`] says which target that was.
    pub fn acquire_following(spec: &Spec, configure: &dyn Fn(&mut Req), on_wait: &mut dyn FnMut(&str), stop: &dyn Fn() -> bool, follow: &mut dyn FnMut() -> Option<String>) -> Result<Held, String> {
        Self::acquire_following_with(crate::proto::control_socket(), super::leases(), spec, configure, on_wait, stop, follow)
    }

    fn acquire_following_with(sock: PathBuf, lm: Option<Arc<LeaseMaster>>, spec: &Spec, configure: &dyn Fn(&mut Req), on_wait: &mut dyn FnMut(&str), stop: &dyn Fn() -> bool, follow: &mut dyn FnMut() -> Option<String>) -> Result<Held, String> {
        let mut rev = spec.rev.clone();
        let ctl = Client::new(Target::Unix(sock.clone()), "devhub-orch");
        let mut req = Req::new(&spec.lane, spec.kind);
        req.needs = parse_needs(&spec.needs);
        req.prio = spec.prio;
        req.node = spec.node.clone();
        req.repo_dir = Some(spec.repo_dir.clone());
        req.rev = if spec.rev.is_empty() { None } else { Some(crate::lease::pin_revs(std::path::Path::new(&spec.repo_dir), &spec.rev)?) };
        // the master's own ask (no holder pid): a restart keeps it once granted, and asks again
        // for it while queued (Sched::restore drops the dead ask)
        req.master = true;
        req.agent = Some(spec.agent.as_str().into());
        req.since_ms = Some(spec.since_ms.unwrap_or_else(crate::proto::wall_ms));
        if spec.agent == "devhub-show" { req.priority = crate::lease::Priority::Interactive; }
        configure(&mut req);
        // CI's separate tree and slot are queued behind lane work by the scheduler.
        let background = req.priority == crate::lease::Priority::Background && spec.kind != Kind::Ci && spec.prio >= BACKGROUND_PRIO;
        let mut last = String::new();
        let mut class_notified = false;
        let since = run_started_ms(&spec.agent);
        let waited = || Duration::from_millis(since.map_or(0, |t| crate::proto::wall_ms().saturating_sub(t)));
        // a sweep stays at background priority even after a long wait (its run start is not counted)
        let ages = (spec.kind, req.priority);
        let owed = || owes(background, ages.0, ages.1, spec.prio, &spec.agent, waited());
        'ask: loop {
            // background work asks only while no lane work waits and it holds under N-2 boxes;
            // owed, only the cap holds it back, and it asks ahead of new lane leases
            if let (true, Some(lm)) = (background, &lm) {
                while let Some(why) = if owed() { (spec.agent != "devhub-verify").then(|| background_cap(lm, None)).flatten() } else { background_block(lm, None, &req.needs, req.node.as_deref()) } {
                    let line = format!("held back: {why}");
                    if line != last {
                        on_wait(&line);
                        last = line;
                    }
                    if stop() {
                        return Err("given up".into());
                    }
                    std::thread::sleep(BEAT);
                }
            }
            if owed() && req.prio != OWED_PRIO {
                req.prio = OWED_PRIO;
                // Re-asks keep their place from when the run became owed and age with lane work: a
                // place given to the ask (`place_ms`), apart from its first ask (`since_ms`), so a
                // timed ask that waited before it keeps the box it drains (Sched::drains_for)
                if let Some(t) = since {
                    let owed_ms = t + owed_after(&spec.agent).as_millis() as u64;
                    req.place_ms = Some(req.place_ms.map_or(owed_ms, |p| p.min(owed_ms)));
                }
                on_wait(&format!("owed a box: its run is {} min old; asks ahead of new lane leases", waited().as_secs() / 60));
            }
            let mut gen = lm.as_ref().map_or(0, |m| m.generation());
            let mut v = first(ask(&ctl, None, "lease", &req.to_json()), "lease")?;
            let id = s(&v, "id");
            let local_hold = (!id.is_empty()).then(|| lm.as_ref().map(|m| m.hold_local(&id))).flatten();
            // fast at first (a free box grants at once), then at the beat; in the master the
            // scheduler's change wakes it at once (no poll between the grant and its start)
            let mut wait = Duration::from_millis(25);
            loop {
                let note = s(&v, "class_note");
                let note = if class_notified || note.is_empty() { String::new() } else { format!("; {note}") };
                match s(&v, "state").as_str() {
                    "granted" => {
                        if !note.is_empty() { on_wait(&format!("{id} granted{note}")); }
                        let beats = Beats::start_on(sock, &id);
                        let start = |k: &str| v.get("start").map_or(String::new(), |x| s(x, k));
                        return Ok(Held { id, node: s(&v, "node"), rev, work: start("work"), home: start("home"), ctl, released: false, kept: AtomicBool::new(false), _beats: beats, _local_hold: local_hold });
                    }
                    "queued" | "starting" => {
                        let line = wait_line(&id, &v);
                        if line != last || !note.is_empty() {
                            on_wait(&format!("{line}{note}"));
                            last = line;
                            class_notified |= !note.is_empty();
                        }
                    }
                    _ => return Err(ask_ended(&id, &v)),
                }
                match &lm {
                    Some(m) => {
                        m.wait_change(gen, wait);
                        gen = m.generation();
                    }
                    None => std::thread::sleep(wait),
                }
                wait = (wait * 2).min(BEAT);
                if stop() {
                    let _ = ask(&ctl, None, "release", &id);
                    return Err(format!("{id}: given up"));
                }
                if s(&v, "state") == "queued" {
                    if let Some(newer) = follow() {
                        let mut moved = req.clone();
                        let asked = crate::lease::pin_revs(std::path::Path::new(&spec.repo_dir), &newer).and_then(|pin| {
                            (moved.rev, moved.hint) = (Some(pin), Vec::new());
                            first(ask(&ctl, None, "retarget", &format!("{id} {}", moved.to_json())), "retarget")
                        });
                        match asked {
                            Ok(x) => {
                                on_wait(&format!("{id} follows {newer} in its place"));
                                (req, v, rev) = (moved, x, newer);
                                continue;
                            }
                            // granted meanwhile: the grant (for `rev`) is the answer, and the
                            // caller sees it is not the newest
                            Err(e) => on_wait(&format!("{id} keeps {rev}: {e}")),
                        }
                    }
                }
                // lane work started waiting: a queued background request steps back
                // owed now: asked again at the owed priority
                if owed() && req.prio != OWED_PRIO && s(&v, "state") == "queued" {
                    let _ = ask(&ctl, None, "release", &id);
                    continue 'ask;
                }
                if let (true, false, Some(lm), "queued") = (background, owed(), &lm, s(&v, "state").as_str()) {
                    if background_block(lm, Some(&id), &req.needs, req.node.as_deref()).is_some() {
                        let _ = ask(&ctl, None, "release", &id);
                        continue 'ask;
                    }
                }
                // an answer it can't read gives its ask up with its place, for the ask that follows
                // ([`crate::lease::sched::Sched::keep_dropped_ask`]). Left to expire, that ask
                // started at the back while this one held its box, and the place went to a later ask.
                v = match beat(&ctl, &id, &said(&v)) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = ask(&ctl, None, "release", &id);
                        return Err(e);
                    }
                };
            }
        }
    }

    /// [`beat`] of this granted lease.
    fn beat(&self) -> Result<Value, String> {
        beat(&self.ctl, &self.id, &format!("granted on {}", self.node))
    }

    fn node_call(&self, service: &str, line: &str) -> Result<Value, String> {
        first(ask(&self.ctl, Some(&self.node), service, line), service).map_err(|e| format!("{}: {e}", self.node))
    }

    /// Use the pinned sources without any lane edits.
    pub fn ship_nothing(&self) -> Result<(), String> {
        let b64 = makepad_network::digest::base64_encode(br#"{"shipped":[],"deleted":[],"bases":{}}"#);
        self.node_call("ship-done", &format!("ship-done {} {b64}", self.id)).map(|_| ())
    }

    /// A lease this process took before its exec (the same pid holds it): held again.
    pub fn attach(id: &str, node: &str) -> Held {
        let local_hold = (!id.is_empty()).then(|| super::leases().map(|m| m.hold_local(id))).flatten();
        Held { id: id.to_string(), node: node.to_string(), rev: String::new(), work: String::new(), home: String::new(), ctl: Client::new(Target::Unix(crate::proto::control_socket()), "devhub-orch"), released: false, kept: AtomicBool::new(false), _beats: Beats::start(id), _local_hold: local_hold }
    }

    /// Runs `argv` in the lease's tree; its output goes to `log`; its exit code.
    pub fn run(&self, argv: &[String], log: &mut dyn Write) -> Result<i32, String> {
        self.run_noted(argv, log, &mut |_| {})
    }

    /// As [`Self::run`], telling `started` the run's number.
    pub fn run_noted(&self, argv: &[String], log: &mut dyn Write, started: &mut dyn FnMut(u64)) -> Result<i32, String> {
        self.run_asked(&crate::proto::request_id(), ".", argv, log, started)
    }

    /// A live job holds its run until the JIT ends; a hub restart may lose the exit status.
    /// `named` as in [`Self::run_asked`].
    pub fn run_live(&self, named: &str, argv: &[String], offline: bool, log: &mut dyn Write, started: &mut dyn FnMut(u64)) -> Result<i32, String> {
        self.run_at_live(named, ".", argv, true, offline, log, started)
    }

    /// As [`Self::run_noted`] in `cwd`, asked under `named`: the run's name among its lease's asks. A
    /// master that took the lease back from a previous one, and finds no run of it, asks again
    /// under the same name: the node answers from the run, or the JIT resolution, the first ask
    /// started, never a second one beside it (a fresh name was refused as "resolving another
    /// cwd or argv" while the lane's dev JIT built, and the job or live start failed, 11-03).
    pub fn run_asked(&self, named: &str, cwd: &str, argv: &[String], log: &mut dyn Write, started: &mut dyn FnMut(u64)) -> Result<i32, String> {
        self.run_at_live(named, cwd, argv, false, false, log, started)
    }

    fn run_at_live(&self, named: &str, cwd: &str, argv: &[String], live: bool, offline: bool, log: &mut dyn Write, started: &mut dyn FnMut(u64)) -> Result<i32, String> {
        let b64 = makepad_network::digest::base64_encode(argv.join("\0").as_bytes());
        // Old hubs reject this key: an offline run never reaches one networked (11-15).
        let sandbox = if offline { ",\"offline\":true" } else { "" };
        let extra = format!(" {{\"live\":{live},\"request_id\":{}{sandbox}}}", makepad_remote::json_str(named));
        // the node's hub restarting for its self-update (at a run boundary: this one) takes the
        // lease back from its ledger: the run starts on the new hub
        let (mut failing, mut last, mut beat) = (None::<Instant>, String::new(), Instant::now());
        let mut wait = Duration::ZERO;
        let v = loop {
            match self.node_call("lease-run", &format!("lease-run {} {cwd} {b64}{extra}", self.id)) {
                Ok(v) => {
                    failing = None;
                    let Some(pending) = v.get("pending").and_then(Value::as_str) else { break v };
                    if pending != last {
                        let _ = writeln!(log, "{} {}: {pending}", self.id, self.node);
                        let _ = log.flush();
                        last = pending.to_string();
                        wait = Duration::ZERO;
                    }
                    if beat.elapsed() >= BEAT {
                        beat = Instant::now();
                        let st = self.beat()?;
                        if s(&st, "state") == "ended" { return Err(ended_error(&self.id, &st)); }
                    }
                    wait = crate::lease::pending_poll_delay(wait);
                    std::thread::sleep(wait);
                }
                Err(e) if crate::lease::master::host_gone(&e) => {
                    // its box is off the network: the master's outage rule decides ([`NODE_GRACE`])
                    failing = None;
                    if beat.elapsed() >= BEAT {
                        beat = Instant::now();
                        let st = self.beat()?;
                        if s(&st, "state") == "ended" { return Err(ended_error(&self.id, &st)); }
                    }
                    std::thread::sleep(Duration::from_secs(2));
                }
                Err(e) if e.contains("restarting: ") || crate::lease::master::unreachable(&e) => {
                    if failing.get_or_insert_with(Instant::now).elapsed() >= HUB_RESTART_FOR { return Err(e); }
                    std::thread::sleep(Duration::from_secs(2));
                }
                // (a node that lost the lease lost the box's run, not refused it)
                Err(e) if e.contains(&format!("no lease {} ", self.id)) => return Err(e),
                Err(e) => return Err(format!("{REFUSED}{e}")),
            }
        };
        let n = v.get("n").and_then(crate::lease::num).map_or(1, |x| x as u64);
        started(n);
        self.follow(n, 0, log)
    }

    /// Whether the node has run `n` of the lease: a run it started that the master that asked for
    /// it did not live to note (it then goes on, it is not started again).
    pub fn has_run(&self, n: u64) -> Result<bool, String> {
        match self.node_call("lease-log", &format!("lease-log {} {n} 0", self.id)) {
            Ok(_) => Ok(true),
            Err(e) if e.contains(&format!("has no run {n}")) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Follows run `n` of the lease from byte `off` of its output, to `log`; its exit code.
    pub fn follow(&self, n: u64, off: u64, log: &mut dyn Write) -> Result<i32, String> {
        let (mut off, mut beat, mut failing) = (off, Instant::now(), None::<Instant>);
        // the log is asked for fast while it is quiet at first, then every 0.5 s; while the run
        // writes, every [`crate::lease::client::FOLLOW_PACE`] (on one channel)
        let mut quiet = Duration::from_millis(20);
        let mut logs = crate::cli::NodeAsks::new(&self.node, "lease-log");
        loop {
            let asked = logs.ask(&self.ctl, &format!("lease-log {} {n} {off}", self.id));
            match first(asked, "lease-log").map_err(|e| format!("{}: {e}", self.node)) {
                Ok(v) => {
                    failing = None;
                    let data = crate::lease::master::b64_decode(&s(&v, "data")).ok_or("lease-log: bad data")?;
                    let _ = log.write_all(&data);
                    if !data.is_empty() {
                        quiet = Duration::from_millis(20);
                        if data.len() < crate::lease::exec::LOG_CHUNK {
                            std::thread::sleep(crate::lease::client::FOLLOW_PACE);
                        }
                    }
                    off = v.get("off").and_then(crate::lease::num).map_or(off + data.len() as u64, |x| x as u64);
                    if data.is_empty() {
                        if let Some(code) = v.get("exit").filter(|e| !e.is_null()).and_then(crate::lease::num) {
                            let _ = log.flush();
                            // the node ended it for memory: its why, before the master's next
                            // beat hears it (a release first would measure the cut run)
                            if let Some(why) = v.get("memory").and_then(|v| v.as_str()) {
                                return Err(format!("{} ended (memory): {why}", self.id));
                            }
                            return self.verdict(code as i32);
                        }
                        std::thread::sleep(quiet);
                        quiet = (quiet * 2).min(Duration::from_millis(500));
                    }
                }
                // its box off the network: the master's outage rule decides, its beat below says
                Err(e) if crate::lease::master::host_gone(&e) => {
                    failing = None;
                    std::thread::sleep(Duration::from_secs(2));
                }
                Err(e) => {
                    let t = *failing.get_or_insert_with(Instant::now);
                    if t.elapsed() > NODE_GRACE {
                        return Err(e);
                    }
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
            if beat.elapsed() >= BEAT {
                beat = Instant::now();
                let st = self.beat()?;
                if s(&st, "state") == "ended" {
                    return Err(ended_error(&self.id, &st));
                }
            }
        }
    }

    /// A run's exit as evidence: none when the node did not see its end, or when it was killed
    /// with its lease (a lease ended by the user, by preemption or for lost beats).
    fn verdict(&self, code: i32) -> Result<i32, String> {
        if code == EXIT_UNKNOWN {
            return Err(format!("{}: {}{NO_END_SEEN}", self.id, self.node));
        }
        if code != 0 {
            let st = self.beat()?;
            if s(&st, "state") == "ended" {
                return Err(ended_error(&self.id, &st));
            }
        }
        Ok(code)
    }

    /// Runs `argv` and returns what it printed (short commands: `git rev-parse`).
    /// KILLs one process of this lease's runs (`lease-kill`: an overlay lease runs no `kill`).
    pub fn kill(&self, pid: u32) -> Result<(), String> {
        self.node_call("lease-kill", &format!("lease-kill {} {pid}", self.id)).map(|_| ())
    }

    pub fn output(&self, argv: &[&str]) -> Result<(i32, String), String> {
        let mut buf = Vec::new();
        let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
        let code = self.run(&argv, &mut buf)?;
        Ok((code, String::from_utf8_lossy(&buf).trim().to_string()))
    }

    /// Copies a file or directory while this lease is live, through the node's get services.
    /// Like `devhub get`, the last component of `rel` is kept under `dst`. Chunks stream to
    /// disk; a short or malformed transfer fails instead of leaving usable partial evidence.
    pub fn get(&self, lane: &str, rel: &str, dst: &Path) -> Result<BTreeSet<PathBuf>, String> {
        let inside = |p: &str| !p.is_empty() && !p.contains(['\r', '\n', '\0', '\\']) && Path::new(p).components().all(|c| matches!(c, Component::Normal(_)));
        if !makepad_devhub_conf::valid_name(lane) || !inside(rel) {
            return Err(format!("get: invalid lane or path {rel}"));
        }
        let lines = ask(&self.ctl, Some(&self.node), "get-ls", &format!("get-ls {lane} {} {rel}", self.id)).map_err(|e| format!("{}: {e}", self.node))?;
        let mut copied = BTreeSet::new();
        for line in lines {
            let v = first(Ok(vec![line]), "get-ls")?;
            let (p, r) = (s(&v, "p"), s(&v, "r"));
            if !inside(&p) || !inside(&r) || (r != rel && !r.starts_with(&format!("{rel}/"))) {
                return Err(format!("{}: get-ls: bad path {p} ({r})", self.node));
            }
            let size = v.get("n").and_then(Value::as_u64).ok_or("get-ls: missing size")?;
            let out = dst.join(&p);
            if !copied.insert(out.clone()) {
                return Err(format!("get-ls: duplicate path {p}"));
            }
            if let Some(dir) = out.parent() {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            let mut f = std::fs::File::create(&out).map_err(|e| format!("{}: {e}", out.display()))?;
            let mut off = 0;
            loop {
                let v = self.node_call("get-read", &format!("get-read {lane} {} {off} {r}", self.id))?;
                let data = v.get("data").and_then(Value::as_str).and_then(crate::lease::master::b64_decode).ok_or("get-read: bad data")?;
                let next = v.get("off").and_then(Value::as_u64).ok_or("get-read: missing offset")?;
                let eof = v.get("eof").and_then(Value::as_bool).ok_or("get-read: missing eof")?;
                if next != off + data.len() as u64 || next > size || (data.is_empty() && !eof) || (eof && next != size) {
                    return Err(format!("{}: get-read: incomplete or inconsistent file {r}", self.node));
                }
                f.write_all(&data).map_err(|e| format!("{}: {e}", out.display()))?;
                off = next;
                if eof {
                    break;
                }
            }
        }
        if copied.is_empty() {
            return Err(format!("{}: nothing under {rel}", self.node));
        }
        Ok(copied)
    }

    /// The master's control client this lease is held through (node calls go through it).
    pub fn client(&self) -> &Client {
        &self.ctl
    }

    /// Lets go of the lease here without ending it (another holder follows its run).
    pub fn keep(mut self) {
        self.released = true;
    }

    /// What the lease's runs put in its keep dir (a failed step's logs, [`crate::lease::KEEP_DIR`])
    /// copied into `dst` before the lease ends and the node's scratch goes, said in `log`.
    pub fn save_kept(&self, lane: &str, dst: &Path, log: &mut dyn Write) {
        let r = crate::lease::client::kept(&self.ctl, &self.node, lane, &self.id, dst);
        if r.is_ok() { self.kept.store(true, Ordering::Release); }
        if let Some(line) = crate::lease::client::kept_line(&self.id, dst, &r) {
            let _ = writeln!(log, "{line}");
        }
    }

    /// Lets the lease go. Some: what its box's cleanup found it did that fails its work (it wrote
    /// under the overlay's virtual root on the box's disk).
    pub fn release(mut self, exit: Option<i32>) -> Option<String> {
        self.end(exit).0
    }

    /// [`Self::release`], and whether the toolchain changed under the lease (`rustc A -> B`): its
    /// run then has no verdict ([`crate::lease::exec`]'s `toolchain`).
    pub fn release_seeing_toolchain(mut self, exit: Option<i32>) -> (Option<String>, Option<String>) {
        self.end(exit)
    }

    fn end(&mut self, exit: Option<i32>) -> (Option<String>, Option<String>) {
        if self.released {
            return (None, None);
        }
        self.released = true;
        let kept = self.kept.load(Ordering::Acquire);
        let mut line = format!("{} released", self.id);
        if kept { line.push_str(" kept=1"); }
        if let Some(c) = exit { line.push_str(&format!(" exit={c}")); }
        let Ok(answer) = ask(&self.ctl, None, "release", &line) else { return (None, None) };
        let answers: Vec<Value> = answer.iter().filter_map(|l| json(l)).collect();
        if !kept && answers.iter().filter_map(|v| v.get("err")?.as_str()).any(|e| e.contains("has already ended")) {
            let _ = ask(&self.ctl, None, "beat", &format!("{} wait-keep", self.id));
        }
        let fault = answers.iter().find_map(|v| cleanup_fault(&self.id, v));
        let toolchain = answers.iter().find_map(|v| v.get("cleanup")?.get("toolchain")?.as_str().map(str::to_string));
        (fault, toolchain)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.end(None);
    }
}

/// What a release's answer says the box's cleanup found the lease did that fails its work.
fn cleanup_fault(id: &str, answer: &Value) -> Option<String> {
    answer.get("cleanup")?.get("virtual_root")?.as_str().map(|why| format!("{id} {why}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn acquire_with_slow_on_wait_past_beat_expiry_does_not_expire_in_process_lease() {
        use crate::lease::sched::{State, BEAT_EXPIRY_MS};
        use makepad_remote::{carrier::unix, lines, Endpoint};

        struct SocketPath(PathBuf);
        impl Drop for SocketPath {
            fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); }
        }

        let dir = makepad_git::test_support::tempdir().unwrap();
        let (m, clock) = LeaseMaster::with_test_node_and_clock(dir.path());
        let path = dir.path().join("control.sock");
        let path = SocketPath(if path.as_os_str().as_encoded_bytes().len() <= 100 {
            path
        } else {
            Path::new("/tmp").join(format!("dhh-{}.sock", crate::proto::request_id()))
        });
        let ep = Endpoint::new("local-hold-test");
        for service in ["lease", "retarget", "beat", "release"] {
            let master = Arc::downgrade(&m);
            ep.register(service, 1, lines::service(service, Arc::new(move |line, out| {
                if let Some(m) = master.upgrade() { m.serve(service, line, out); }
            })));
        }
        unix::listen_at(&ep, &path.0).unwrap();
        let ctl = Client::new(Target::Unix(path.0.clone()), "blocker");
        let blocker = Req { holder: Some(std::process::id()), ..Req::new("blocker", Kind::Build) };
        let answer = first(ask(&ctl, None, "lease", &blocker.to_json()), "lease").unwrap();
        assert_eq!(s(&answer, "state"), "granted");
        let blocker = s(&answer, "id");

        let spec = Spec {
            lane: "waiting".into(), agent: "test".into(), kind: Kind::Build, needs: String::new(), prio: 0,
            rev: String::new(), repo_dir: dir.path().display().to_string(), node: Some("node-a".into()), since_ms: None,
        };
        let mut first_id = String::new();
        let mut on_wait = |line: &str| {
            let id = asked_lease(line).expect("a wait on the queued ask");
            assert!(first_id.is_empty(), "the first wait releases the blocker: {line}");
            first_id = id.to_string();
            for _ in 0..3 {
                clock.fetch_add(BEAT_EXPIRY_MS, Ordering::SeqCst);
                m.pump();
                assert!(m.view().iter().any(|l| l.id == id && l.state == State::Queued), "{id} stays queued during on_wait");
            }
            let end = first(ask(&ctl, None, "release", &blocker), "release").unwrap();
            assert_eq!(s(&end, "how"), "released");
            m.pump();
            assert!(m.view().iter().any(|l| l.id == id && l.state == State::Granted), "freeing the box grants the original ask");
        };
        let held = Held::acquire_following_with(path.0.clone(), Some(m.clone()), &spec, &|_| {}, &mut on_wait, &|| false, &mut || None).unwrap();
        assert_eq!(held.id, first_id);
        assert!(m.is_locally_held(&first_id), "the grant hands the hold to Held");
        drop(held);
        assert!(!m.is_locally_held(&first_id));
    }

    /// A lease someone ended (granted or still asked) ends what it held; a lost box, an expiry,
    /// an override or the node's disk or memory guard do not say so.
    #[test]
    fn a_lease_ended_by_hand_says_so() {
        let st = |how: &str| json(&format!("{{\"how\":\"{how}\",\"reason\":\"cancelled by user\"}}")).unwrap();
        for how in ["cancelled", "released", "evicted", "stopped"] {
            assert!(ended_by_hand(&ended_error("L1", &st(how))) && ended_by_hand(&ask_ended("L2", &st(how))), "{how}");
            assert!(ended_by_hand(&format!("box-a: {}", ended_error("L1", &st(how)))), "{how}");
        }
        for how in ["expired", "holder-dead", "overridden", "hung", "denied", "disk", "memory", "lost"] {
            assert!(!ended_by_hand(&ended_error("L1", &st(how))) && !ended_by_hand(&ask_ended("L2", &st(how))), "{how}");
        }
        assert!(!ended_by_hand("box-a: link lost: no answer to OPEN"));
    }

    /// A run's exit is lost when its lease ended under it by no one's hand, its box's link stayed
    /// down, its box's hub did not see it end, or an ask about it had no answer; never when someone
    /// ended it, or its box ended it for its disk, memory or a hang (those are how it ran), the box
    /// refused it or the master refused its ask.
    #[test]
    fn a_runs_exit_is_lost_only_when_nothing_said_how_it_ran() {
        let st = |how: &str| json(&format!("{{\"how\":\"{how}\",\"reason\":\"its link went\"}}")).unwrap();
        for how in ["expired", "lost"] {
            assert!(exit_lost(&ended_error("L1", &st(how))), "{how}");
        }
        for how in ["cancelled", "released", "evicted", "stopped", "hung", "disk", "memory", "overridden", "holder-dead"] {
            assert!(!exit_lost(&ended_error("L1", &st(how))), "{how}");
        }
        assert!(exit_lost("box-a: link lost: no answer to OPEN"));
        assert!(exit_lost(&format!("L1: box-a{NO_END_SEEN}")));
        // the master or the box answered the lease's ask with nothing ([`first`])
        let silent = |what: &str| first(Ok(Vec::new()), what).unwrap_err();
        assert!(exit_lost(&silent("beat")) && exit_lost(&silent("lease")) && exit_lost(&format!("box-a: {}", silent("ship-done"))));
        assert!(exit_lost(&first(Ok(vec!["{\"id\":".into()]), "beat").unwrap_err()), "half a line is no answer either");
        assert!(!exit_lost(&first(Ok(vec!["{\"err\":\"lease: lane `x` is not bound to this worktree\"}".into()]), "lease").unwrap_err()));
        assert!(!exit_lost(&format!("{REFUSED}the lease's tree has no apps/x")));
    }

    /// A beat answer with no JSON first line is said in master.log, with the lease's lane, state,
    /// box and why as it last said them; an answer the master gave is not.
    #[test]
    fn a_silent_beat_answer_is_named_with_what_its_lease_last_said() {
        assert_eq!(silent(&[]), Some("empty"));
        assert_eq!(silent(&["{\"id\":\"L1\",".into()]), Some("no JSON line"));
        assert_eq!(silent(&["{\"id\":\"L1\",\"state\":\"queued\"}".into()]), None);
        assert_eq!(silent(&["{\"err\":\"no lease L1\"}".into()]), None);
        let queued = json(r#"{"id":"L1","lane":"live-w1","state":"queued","node":null,"eta_box":"box-b","reason":"waits there on budget cores 16"}"#).unwrap();
        assert_eq!(said(&queued), "lane live-w1 queued on box-b: waits there on budget cores 16");
        let fresh = json(r#"{"id":"L1","lane":"lane-a","state":"queued","node":null,"eta_box":null,"reason":""}"#).unwrap();
        assert_eq!(said(&fresh), "lane lane-a queued on no box: ");
        // its waiter's line: a queued timed ask's expected start, or why none is known
        let timed = json(r#"{"id":"L2","state":"queued","reason":"held by gpu L7","eta_box":"box-b","eta_ms":1500000}"#).unwrap();
        assert_eq!(wait_line("L2", &timed), "L2 queued held by gpu L7; expected start in ~25 min", "a timed start says how long it waits");
        let late = json(r#"{"id":"L2","state":"queued","reason":"held by test L8","eta_late":true,"eta_late_by":"L8 runs past its measure"}"#).unwrap();
        assert_eq!(wait_line("L2", &late), "L2 queued held by test L8; no expected start: L8 runs past its measure");
        assert_eq!(wait_line("L3", &fresh), "L3 queued ", "no estimate: none said");
        let starting = json(r#"{"id":"L2","state":"starting","reason":"","eta_ms":1500000}"#).unwrap();
        assert_eq!(wait_line("L2", &starting), "L2 starting ", "a start under way waits on no queue");
        assert_eq!(asked_lease(&wait_line("L2", &timed)), Some("L2"), "a live start reads its ask off the line");
    }

    /// A release whose box found the lease wrote under the overlay's virtual root fails its work.
    #[test]
    fn a_cleanup_that_found_a_virtual_root_write_fails_the_work() {
        let answer = |cleanup: &str| json(&format!("{{\"id\":\"L1\",\"state\":\"ended\",\"cleanup\":{cleanup}}}")).unwrap();
        assert_eq!(cleanup_fault("L1", &answer(r#"{"ended":"L1","virtual_root":"wrote under the overlay's virtual root /w/dev/src"}"#)).as_deref(), Some("L1 wrote under the overlay's virtual root /w/dev/src"));
        assert_eq!(cleanup_fault("L1", &answer(r#"{"ended":"L1","virtual_root":null}"#)), None);
        assert_eq!(cleanup_fault("L1", &answer(r#"{"cleanup":"still running"}"#)), None);
    }
}

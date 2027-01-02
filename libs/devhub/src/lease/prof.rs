//! Workflow wall time, clipped to the requested window. Lease phases are intervals so live
//! work and leases crossing the window count too; node samples count boxes, never leases.

use super::sched::Lease;
use makepad_remote::json_str;
use makepad_strict_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::BufRead;
use std::path::Path;

pub const USAGE: &str = "prof [--hour|--day] [--agent] [--lane L] [--kind K]";

fn n(v: &Value, key: &str) -> u64 { v.get(key).and_then(Value::as_u64).unwrap_or(0) }
fn s<'a>(v: &'a Value, key: &str) -> &'a str { v.get(key).and_then(Value::as_str).unwrap_or("") }

#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub phase: String,
    pub blocker: String,
    pub boxes: Vec<String>,
    /// A queued span's other boxes, each with what kept it off there, until its grant files the
    /// span under the box it got ([`Phases::ran_on`]).
    pub on: Vec<(String, String)>,
    pub start: u64,
    /// Zero means this phase is still open.
    pub end: u64,
    pub build: Option<Build>,
}

/// Cargo's build inside a run, not an exclusive phase: the cold build of a native test
/// must not become that test's measure (835 s before the test, 11-15).
#[derive(Clone, Debug, PartialEq)]
pub struct Build {
    pub ms: u64,
    pub pkg: Option<String>,
    pub warm: Option<bool>,
}

impl Build {
    pub fn parse(v: &Value) -> Option<Self> {
        Some(Self { ms: v.get("build_ms")?.as_u64()?, pkg: v.get("build_pkg").and_then(Value::as_str).map(str::to_string), warm: v.get("build_warm").and_then(Value::as_bool) })
    }

    /// Its fields after a comma, or nothing for a run that built nothing measured: every phase of
    /// every lease is written in the cost log, and few of them are native builds.
    pub fn fields(build: Option<&Self>) -> String {
        build.map_or_else(String::new, |b| format!(",\"build_ms\":{},\"build_pkg\":{},\"build_warm\":{}", b.ms, b.pkg.as_deref().map_or("null".into(), json_str), b.warm.map_or("null".into(), |w| w.to_string())))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Phases(pub Vec<Span>);

impl Phases {
    pub fn push(&mut self, phase: &str, start: u64, end: u64) {
        self.sample(phase, "", &[], start, end);
    }

    pub fn sample(&mut self, phase: &str, blocker: &str, boxes: &[String], start: u64, end: u64) {
        self.sample_on(phase, blocker, boxes, &[], start, end);
    }

    /// [`Self::sample`], with what kept it off each of its `on` boxes (theirs differs from `blocker`).
    pub fn sample_on(&mut self, phase: &str, blocker: &str, boxes: &[String], on: &[(String, String)], start: u64, end: u64) {
        if end != 0 && end <= start { return; }
        if let Some(last) = self.0.last_mut().filter(|s| s.build.is_none() && s.phase == phase && s.blocker == blocker && s.boxes == boxes && s.on == on && s.end >= start && s.start <= start && s.end != 0) {
            last.end = if end == 0 { 0 } else { last.end.max(end) };
        } else {
            self.0.push(Span { phase: phase.into(), blocker: blocker.into(), boxes: boxes.to_vec(), on: on.to_vec(), start, end, build: None });
        }
    }

    /// Granted on `node`: each queued span's wait goes under what kept it off `node` then, not off
    /// the box its queue line named (its hold, its sticky box or the first); a span `node` was no
    /// box of keeps its line's. A queue line names one box, "(+3 nodes)" the rest: filed under
    /// that box's reason, tests that ran on one pool box read "held for landing gate" 12-19 min
    /// while the gate held another, and the blocker ranking pointed at the gate (11-16).
    pub fn ran_on(&mut self, node: &str) {
        for s in self.0.iter_mut().filter(|s| s.phase == "queued") {
            if let Some(key) = s.on.iter().find(|(b, _)| b == node).map(|(_, k)| k.clone()) {
                s.boxes = s.on.iter().filter(|(_, k)| *k == key).map(|(b, _)| b.clone()).collect();
                s.blocker = key;
            }
            s.on.clear();
        }
        // spans that now read alike, end to start, are one
        let mut merged: Vec<Span> = Vec::with_capacity(self.0.len());
        for s in self.0.drain(..) {
            match merged.last_mut() {
                Some(last) if last.phase == "queued" && s.phase == "queued" && last.blocker == s.blocker && last.boxes == s.boxes && last.end != 0 && last.end == s.start => last.end = s.end,
                _ => merged.push(s),
            }
        }
        self.0 = merged;
    }

    pub fn begin(&mut self, phase: &str, now: u64) {
        if !self.0.iter().any(|s| s.phase == phase && s.end == 0) { self.push(phase, now, 0); }
    }

    pub fn close(&mut self, phase: &str, now: u64) {
        for s in self.0.iter_mut().filter(|s| s.phase == phase && s.end == 0) { s.end = now.max(s.start); }
    }

    pub fn parse(v: Option<&Value>) -> Self {
        Self(v.and_then(Value::as_arr).unwrap_or(&[]).iter().filter_map(|v| {
            let phase = s(v, "phase");
            if phase.is_empty() { return None; }
            let on = v.get("on").and_then(Value::as_arr).unwrap_or(&[]).iter().filter_map(|p| {
                let p = p.as_arr()?;
                Some((p.first()?.as_str()?.to_string(), blocker_key(p.get(1)?.as_str()?).to_string()))
            }).collect();
            Some(Span { phase: phase.into(), blocker: blocker_key(s(v, "blocker")).into(), boxes: v.get("boxes").and_then(Value::as_arr).unwrap_or(&[]).iter().filter_map(Value::as_str).map(str::to_string).collect(), on, start: n(v, "start_ms"), end: n(v, "end_ms"), build: Build::parse(v) })
        }).collect())
    }

    pub fn json(&self) -> String {
        let on = |s: &Span| if s.on.is_empty() { String::new() } else { format!(",\"on\":[{}]", s.on.iter().map(|(b, k)| format!("[{},{}]", json_str(b), json_str(k))).collect::<Vec<_>>().join(",")) };
        format!("[{}]", self.0.iter().map(|s| format!("{{\"phase\":{},\"blocker\":{},\"boxes\":[{}]{},\"start_ms\":{},\"end_ms\":{}{}}}", json_str(&s.phase), json_str(&s.blocker), s.boxes.iter().map(|b| json_str(b)).collect::<Vec<_>>().join(","), on(s), s.start, s.end, Build::fields(s.build.as_ref()))).collect::<Vec<_>>().join(","))
    }

    pub fn build(&self) -> Option<Build> {
        let mut builds = self.0.iter().filter(|s| s.phase == "run").filter_map(|s| s.build.as_ref());
        let mut total = builds.next()?.clone();
        for b in builds {
            total.ms = total.ms.saturating_add(b.ms);
            if total.pkg != b.pkg { total.pkg = None; }
            if total.warm != b.warm { total.warm = None; }
        }
        Some(total)
    }

    /// Exclusive wall time, like a CPU profile: resolution/transfer wins over a concurrent
    /// run, and running wins over fetching another run's result. Never count a millisecond
    /// of one lease twice, including multiple concurrent runs.
    fn totals(&self, since: u64, now: u64) -> BTreeMap<String, u64> {
        let names = ["queued", "jit", "sync", "run", "report", "unattributed"];
        let mut events = Vec::new();
        for s in &self.0 {
            let end = if s.end == 0 { now } else { s.end.min(now) };
            let start = s.start.max(since);
            if let Some(p) = names.iter().position(|p| *p == s.phase) {
                if end > start { events.extend([(start, p, 1i32), (end, p, -1)]); }
            }
        }
        events.sort_unstable();
        let mut active = [0i32; 6];
        let mut totals = BTreeMap::new();
        let mut last = since;
        for (at, p, delta) in events {
            if at > last {
                if let Some(p) = active.iter().position(|n| *n > 0) { *totals.entry(names[p].into()).or_default() += at - last; }
            }
            active[p] += delta;
            last = at;
        }
        totals
    }

    pub fn fields(&self, now: u64) -> String {
        let totals = self.totals(0, now);
        let mut blocked = BTreeMap::<&str, u64>::new();
        for s in self.0.iter().filter(|s| s.phase == "queued") {
            *blocked.entry(&s.blocker).or_default() += (if s.end == 0 { now } else { s.end.min(now) }).saturating_sub(s.start);
        }
        let phases = ["queued", "sync", "jit", "run", "report"].map(|p| format!("\"{p}_ms\":{}", totals.get(p).copied().unwrap_or(0))).join(",");
        format!("{phases}{},\"blocked\":{{{}}},\"phases\":{}", Build::fields(self.build().as_ref()), blocked.iter().map(|(k, v)| format!("{}:{v}", json_str(k))).collect::<Vec<_>>().join(","), self.json())
    }
}

/// A stored blocker's key as it is named now, so an older hub's rows rank with today's.
fn blocker_key(key: &str) -> &str {
    if key == super::sched::OLD_JIT_WAIT { super::sched::JIT_WAIT } else { key }
}

/// Normalize the scheduler's reasons, not the rendered lease tag or its eventual node.
pub fn blocker(reason: &str) -> String {
    let r = reason.split_once(": ").filter(|(prefix, _)| !prefix.contains(' ') && !matches!(*prefix, "budget" | "self-update" | "class")).map_or(reason, |(_, r)| r);
    if r.starts_with("in a gap of ") { return "timed gap".into(); }
    if r.starts_with("yields to ") { return "yields to a head".into(); }
    if r.starts_with("shaky link") { return "shaky link".into(); }
    if r.starts_with("settling after drops") { return "settling after drops".into(); }
    if r.starts_with("waits for ") && r.contains(" to come back, away ") { return "node down".into(); }
    if let Some(held) = r.strip_prefix("held by ") {
        let kind = held.split_once('(').map_or(held, |(_, k)| k).split_whitespace().next().unwrap_or("lease");
        return format!("held by {kind}");
    }
    if let Some(b) = r.strip_prefix("budget:").or_else(|| r.strip_prefix("budget ")) { return format!("budget {}", b.split_whitespace().next().unwrap_or("resources")); }
    for key in ["self-update", "behind a catch-up", "hold for timed", "hold for whole", "behind timed", "behind whole", "held for timed", "held for whole", "held for interactive", "node off", "dev off", "node down", "node busy", super::sched::JIT_WAIT, "lane cap", "class", "disk floor"] {
        if r.starts_with(key) { return key.into(); }
    }
    if r.starts_with(super::sched::OLD_JIT_WAIT) { return super::sched::JIT_WAIT.into(); }
    if r.starts_with("scrubbing") { return "teardown".into(); }
    if r.contains("catches up first") { return "box catches up".into(); }
    if r.contains("estimated finish") { return "class".into(); }
    if r.contains("protocol") { return "self-update".into(); }
    if r.contains("unreachable") || r.starts_with("node ") && r.ends_with(" down") { return "node down".into(); }
    if r.contains("not heard") || r == "no node heard yet" || r == "no fitting node up" { return "node unknown".into(); }
    if r.starts_with("every node is one you cancelled") { return "cancel exclusion".into(); }
    if r.contains("without input") { return "user present".into(); }
    if r.contains("toolchain cannot link") { return "toolchain".into(); }
    if r.contains("git fails on its stores") { return "git".into(); }
    if r.is_empty() { return "unobserved".into(); }
    // Future reasons still group without lease ids, numbers or a lane suffix.
    r.split(" of ").next().unwrap_or(r).split_whitespace().filter(|w| !w.chars().any(|c| c.is_ascii_digit())).collect::<Vec<_>>().join(" ")
}

pub struct Query {
    hours: u64,
    lane: Option<String>,
    kind: Option<String>,
    /// `--agent`: the agent-wait view only
    agent: bool,
}

impl Query {
    pub fn parse(args: &[&str]) -> Result<Self, String> {
        let mut q = Self { hours: 1, lane: None, kind: None, agent: false };
        let mut window = false;
        let mut i = 0;
        while i < args.len() {
            match args[i] {
                "--hour" | "--day" if !window => { q.hours = if args[i] == "--day" { 24 } else { 1 }; window = true; }
                "--agent" => q.agent = true,
                "--lane" | "--kind" => {
                    let key = args[i];
                    i += 1;
                    let value = *args.get(i).filter(|v| !v.starts_with('-')).ok_or(USAGE)?;
                    if key == "--lane" { q.lane = Some(value.into()); }
                    else if super::Kind::parse(value).is_some() { q.kind = Some(value.into()); }
                    else { return Err(USAGE.into()); }
                }
                _ => return Err(USAGE.into()),
            }
            i += 1;
        }
        Ok(q)
    }

    fn matches(&self, v: &Value) -> bool {
        self.lane.as_deref().is_none_or(|l| s(v, "lane") == l) && self.kind.as_deref().is_none_or(|k| s(v, "kind") == k)
    }
}

/// Appends one agent wait the lease ledger cannot see (a waited job, a live save -> verdict) to
/// `waits.jsonl`.
pub fn log_wait(home: &Path, line: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(home.join("waits.jsonl")) {
        let _ = writeln!(f, "{line}");
    }
}

fn read(path: &Path, mut take: impl FnMut(Value)) -> Result<(), String> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    for line in std::io::BufReader::new(file).lines() {
        let line = line.map_err(|e| format!("{}: {e}", path.display()))?;
        if let Ok(v) = makepad_strict_json::parse(line.as_bytes()) { take(v); }
    }
    Ok(())
}

#[derive(Default)]
struct Block {
    ms: u64,
    count: usize,
    max: u64,
    boxes: BTreeSet<String>,
}

#[derive(Default)]
struct BoxTime { observed: u64, busy: u64, idle: u64 }

pub fn report(home: &Path, leases: &[Lease], q: &Query, now: u64, summary: bool) -> Result<String, String> {
    if q.agent { return agent(home, leases, q.hours, q.lane.as_deref(), now, true); }
    let headline = if summary { String::new() } else { agent(home, leases, q.hours, q.lane.as_deref(), now, false)? };
    let since = now.saturating_sub(q.hours * 3_600_000);
    let mut records = HashMap::new();
    read(&home.join("leases.jsonl"), |v| {
        let end = n(&v, "reported_ms").max(n(&v, "ended_ms").saturating_add(n(&v, "teardown_ms")));
        if end >= since && q.matches(&v) { records.insert(s(&v, "id").to_string(), v); }
    })?;
    for l in leases {
        // The final ledger includes result fetch; an older in-memory end must not replace it.
        if records.contains_key(&l.id) { continue; }
        if let Ok(v) = makepad_strict_json::parse(l.ledger_line().as_bytes()) {
            if q.matches(&v) { records.insert(l.id.clone(), v); }
        }
    }
    // Costs are written before the box is freed. If cleanup or the master died before the
    // final ledger append, retain that measured work; a JIT-build cost without a lease is
    // already inside its lease's JIT interval and must never be added again.
    read(&home.join("costs.jsonl"), |v| {
        let id = s(&v, "lease");
        if id.is_empty() || n(&v, "ended_ms") < since || !q.matches(&v) { return; }
        if let Some(old) = records.get_mut(id) {
            if let Value::Obj(fields) = old {
                if !fields.iter().any(|(k, _)| k == "class") { fields.push(("class".into(), Value::Str(s(&v, "class").into()))); }
                if let Some(peak) = v.get("peak_ram_gb") {
                    if !fields.iter().any(|(k, _)| k == "peak_ram_gb") { fields.push(("peak_ram_gb".into(), peak.clone())); }
                }
            }
        } else if v.get("phases").is_some() {
            records.insert(id.to_string(), v);
        }
    })?;
    let mut totals = BTreeMap::<String, u64>::new();
    let mut blocks = BTreeMap::<String, Block>::new();
    let mut classes = BTreeMap::<String, (u64, usize, Option<f64>)>::new();
    let mut legacy = 0;
    let mut count = 0;
    for v in records.values() {
        let mut phases = Phases::parse(v.get("phases"));
        if v.get("phases").is_none() {
            // Old ledgers know queue/setup/teardown, but cannot identify run or JIT time.
            let end = n(v, "ended_ms");
            let grant = v.get("granted_ms").and_then(Value::as_u64).unwrap_or(end);
            phases.sample("queued", "unobserved", &[], n(v, "asked_ms"), grant);
            let setup = grant.saturating_add(n(v, "setup_ms")).min(end);
            phases.push("sync", grant, setup);
            phases.push("unattributed", setup, end);
            phases.push("report", end, end.saturating_add(n(v, "teardown_ms")));
            legacy += 1;
        }
        let times = phases.totals(since, now);
        if times.is_empty() { continue; }
        count += 1;
        for (p, ms) in &times { *totals.entry(p.clone()).or_default() += ms; }
        if let Some(ms) = times.get("run") {
            let class = v.get("req").map(|r| s(r, "class")).filter(|c| !c.is_empty()).unwrap_or_else(|| s(v, "class"));
            let class = if class.is_empty() { s(v, "kind") } else { class };
            let c = classes.entry(super::class_command(class).into()).or_default();
            c.0 += ms;
            c.1 += 1;
            if let Some(peak) = v.get("peak_ram_gb").and_then(super::num).filter(|n| n.is_finite() && *n >= 0.0) { c.2 = Some(c.2.unwrap_or(0.0).max(peak)); }
        }
        let mut waits = BTreeMap::<String, (u64, BTreeSet<String>)>::new();
        // devhub's prebuilds go before timed work and wait behind a running timed lease by design:
        // their own rows, so `held by timed` is the work that waits for a timed run
        let prebuild = s(v, "lane").starts_with(super::PREBUILD_LANE_PREFIX);
        for span in phases.0.iter().filter(|s| s.phase == "queued") {
            let ms = (if span.end == 0 { now } else { span.end.min(now) }).saturating_sub(span.start.max(since));
            if ms == 0 { continue; }
            let w = waits.entry(if prebuild { format!("prebuild {}", span.blocker) } else { span.blocker.clone() }).or_default();
            w.0 += ms;
            w.1.extend(span.boxes.iter().cloned());
        }
        for (key, (ms, boxes)) in waits {
            let b = blocks.entry(key).or_default();
            b.ms += ms;
            b.count += 1;
            b.max = b.max.max(ms);
            b.boxes.extend(boxes);
        }
    }
    let mut samples = HashMap::new();
    let mut sample = |v: Value| {
        if n(&v, "end_ms") <= since { return; }
        let key = (s(&v, "node").to_string(), n(&v, "start_ms"));
        // Appending a completed interval and replacing profile.live may be interrupted by
        // a restart. The longer copy owns that interval, never both copies.
        let old = samples.entry(key).or_insert_with(|| v.clone());
        if n(&v, "end_ms") > n(old, "end_ms") { *old = v; }
    };
    read(&home.join("profile.jsonl"), &mut sample)?;
    read(&home.join("profile.live"), &mut sample)?;
    let mut boxes = BTreeMap::<String, BoxTime>::new();
    for v in samples.values() {
        let ms = n(v, "end_ms").min(now).saturating_sub(n(v, "start_ms").max(since));
        if ms == 0 { continue; }
        let b = boxes.entry(s(v, "node").into()).or_default();
        b.observed += ms;
        let any = |key| v.get(key).and_then(Value::as_arr).unwrap_or(&[]).iter().any(|l| q.matches(l));
        if any("busy") { b.busy += ms; }
        if any("idle-while-queued") { b.idle += ms; }
    }
    let mut blockers: Vec<_> = blocks.iter().collect();
    blockers.sort_by(|a, b| b.1.ms.cmp(&a.1.ms).then_with(|| a.0.cmp(b.0)));
    let mut jobs: Vec<_> = classes.iter().collect();
    jobs.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(b.0)));
    let min = |ms: u64| ms as f64 / 60_000.0;
    let time = |p: &str| min(totals.get(p).copied().unwrap_or(0));
    let idle = min(boxes.values().map(|b| b.idle).sum());
    let top = blockers.first().map_or("none 0.0 min".into(), |(key, b)| format!("{key} {:.1} min", min(b.ms)));
    if summary { return Ok(format!("last hour: {:.1} min queued (top blocker: {top}), {:.1} min running, {idle:.1} box-min idle while queued\n", time("queued"), time("run"))); }
    let filter = format!("{}{}", q.lane.as_ref().map_or(String::new(), |l| format!(" lane={l}")), q.kind.as_ref().map_or(String::new(), |k| format!(" kind={k}")));
    let mut out = headline + &format!("last {}h{filter}: {:.1} lease-min — queued {:.1}, sync {:.1}, jit {:.1}, run {:.1}, report {:.1} ({count} leases)\n", q.hours, min(totals.values().sum()), time("queued"), time("sync"), time("jit"), time("run"), time("report"));
    out += "blockers (min; n / mean / max min; boxes):\n";
    for (key, b) in blockers.iter().take(5) {
        out += &format!("  {key}: {:.1}; {} / {:.1} / {:.1}; {}\n", min(b.ms), b.count, min(b.ms) / b.count as f64, min(b.max), if b.boxes.is_empty() { "-".into() } else { b.boxes.iter().cloned().collect::<Vec<_>>().join(",") });
    }
    if blockers.is_empty() { out += "  none\n"; }
    if blockers.len() > 5 { out += &format!("  +{} blockers: {:.1} min\n", blockers.len() - 5, min(blockers.iter().skip(5).map(|(_, b)| b.ms).sum())); }
    out += "run classes (min; leases; measured peak RAM):\n";
    for (class, (ms, n, peak)) in &jobs { out += &format!("  {class}: {:.1}; {n}; {}\n", min(*ms), peak.map_or("unknown".into(), |n| format!("{n:.1} GB"))); }
    if jobs.is_empty() { out += "  none\n"; }
    out += "boxes (busy % of observed up time; idle-while-queued min; observed min):\n";
    for (node, b) in &boxes { out += &format!("  {node}: {:.0}%; {:.1}; {:.1}\n", 100.0 * b.busy as f64 / b.observed as f64, min(b.idle), min(b.observed)); }
    if boxes.is_empty() { out += "  no samples\n"; }
    if legacy > 0 { out += &format!("legacy: {legacy} leases lack phase detail ({:.1} min unattributed)\n", time("unattributed")); }
    out += &format!("focus: {top} queued; {idle:.1} box-min idle while queued\n");
    out += &jit_first(home, since, q.lane.as_deref())?;
    Ok(out)
}

#[derive(Default)]
struct LaneNative {
    verdicts: BTreeMap<String, usize>,
    pkgs: BTreeSet<String>,
    reasons: Vec<String>,
    /// its choices that say nothing of passing the JIT by, per why (`not_over`, lease/native.rs)
    not_over: BTreeMap<String, usize>,
    saves: usize,
}

/// Per lane since `since`: native builds the JIT-first gate saw (`native.jsonl`, lease/native.rs)
/// vs saves the JIT patched in live sessions (`waits.jsonl`). OVER: a lane that chose native (a
/// refused try or `--native`) at least twice and more often than it saved into a live session,
/// leaving out what the JIT cannot stand in for: crates of its own binary and baselines against it
/// (JIT lanes were OVER for those alone, their one way to work, 11-04).
fn jit_first(home: &Path, since: u64, lane: Option<&str>) -> Result<String, String> {
    let mut lanes = BTreeMap::<String, LaneNative>::new();
    let ours = |v: &Value| n(v, "ms").max(n(v, "end_ms")) >= since && lane.is_none_or(|l| s(v, "lane") == l);
    read(&home.join("native.jsonl"), |v| {
        if !ours(&v) { return; }
        let l = lanes.entry(s(&v, "lane").into()).or_default();
        *l.verdicts.entry(s(&v, "verdict").into()).or_default() += 1;
        let pkgs: Vec<&str> = v.get("pkgs").and_then(Value::as_arr).unwrap_or(&[]).iter().filter_map(Value::as_str).collect();
        l.pkgs.extend(pkgs.iter().map(|p| p.to_string()));
        let not_over = s(&v, "not_over");
        if matches!(s(&v, "verdict"), "reason" | "refused") && !not_over.is_empty() { *l.not_over.entry(not_over.into()).or_default() += 1; }
        else if s(&v, "verdict") == "reason" { l.reasons.push(format!("--native \"{}\" ({})", s(&v, "reason"), pkgs.join(","))); }
    })?;
    read(&home.join("waits.jsonl"), |v| {
        if s(&v, "kind") == "live" && ours(&v) { lanes.entry(s(&v, "lane").into()).or_default().saves += 1; }
    })?;
    let mut out = "Relax first (lane: native builds the gate let run, by why; refused ones; saves patched live; OVER = 2+ refused or --native, more than live, not counting Relax crates and baselines):\n".to_string();
    let count = |l: &LaneNative, k: &str| l.verdicts.get(k).copied().unwrap_or(0);
    // what the lane chose: --native or a refused try (misses, measured routing and no-JIT platforms are devhub's call)
    let chose = |l: &LaneNative| (count(l, "reason") + count(l, "refused")).saturating_sub(l.not_over.values().sum());
    let mut rows: Vec<_> = lanes.iter().collect();
    rows.sort_by(|a, b| chose(b.1).cmp(&chose(a.1)).then_with(|| b.1.saves.cmp(&a.1.saves)).then_with(|| a.0.cmp(b.0)));
    for (name, l) in &rows {
        let ran = l.verdicts.values().sum::<usize>() - count(l, "refused");
        let pkgs = if l.pkgs.is_empty() { String::new() } else { format!("; {}", l.pkgs.iter().cloned().collect::<Vec<_>>().join(",")) };
        let not_over = l.not_over.iter().map(|(why, n)| format!("; {why} {n}")).collect::<String>();
        out += &format!("  {name}: native {ran} (--native {}, measured {}, no Relax platform {}, Relax miss {}{pkgs}), refused {}{not_over}; live saves {}{}\n",
            count(l, "reason"), count(l, "measured"), count(l, "platform"), count(l, "miss"), count(l, "refused"), l.saves, if chose(l) >= 2 && chose(l) > l.saves { "; OVER" } else { "" });
        for r in &l.reasons { out += &format!("    {r}\n"); }
    }
    if rows.is_empty() { out += "  none\n"; }
    Ok(out)
}

/// One request an agent sat blocked on, request to answer: queue, sync, JIT build and run.
struct AgentWait {
    lane: String,
    ms: u64,
    parts: [u64; 4],
    blocked: BTreeMap<String, u64>,
}

const PARTS: [&str; 4] = ["queue", "sync", "jit", "run"];

/// devhub's own work and work no agent waits on: CI, the post-land buckets, JIT legs and
/// prebuilds, show prewarms, live sessions (their save -> verdict counts instead), timed series.
fn not_agent(v: &Value) -> bool {
    let lane = s(v, "lane");
    let agent = v.get("req").map_or("", |r| s(r, "agent"));
    lane == "ci" || ["landq", "jitlegs", super::WARM_LANE_PREFIX, super::PREBUILD_LANE_PREFIX, "show-", "live-"].iter().any(|p| lane.starts_with(p)) || agent.starts_with("devhub-") || matches!(s(v, "kind"), "ci" | "timed")
}

/// A lease's phases between `start` and `end` as (queue, sync, jit, run) and its queue blockers.
fn split(phases: &Phases, start: u64, end: u64) -> ([u64; 4], BTreeMap<String, u64>) {
    let t = phases.totals(start, end);
    let get = |p: &str| t.get(p).copied().unwrap_or(0);
    let mut blocked = BTreeMap::new();
    for span in phases.0.iter().filter(|s| s.phase == "queued") {
        let ms = (if span.end == 0 { end } else { span.end.min(end) }).saturating_sub(span.start.max(start));
        if ms > 0 { *blocked.entry(span.blocker.clone()).or_default() += ms; }
    }
    ([get("queued"), get("sync"), get("jit"), get("run") + get("report") + get("unattributed")], blocked)
}

/// One `job wait` from `start`: each job's end and its lease (asked, phases). The wait lasts to
/// its last job's end and counts its critical path: the job that ended last, then, before its
/// lease was asked, the job asked earlier that ended latest (the one it ran `--after`), and so on
/// back to the start, each lease's phases as `split` counts them. What no lease on the path
/// covers (dispatch, a snapshot, the hop to the next job) is the queue before its lease; jobs
/// beside the path count nothing. One wait on 14 chained jobs had counted as 14 waits from its
/// start, each one's wait for the jobs before it as queue before its lease: 132 agent-min in an
/// hour of 21 wall-min (11-06).
fn wait_path(start: u64, jobs: Vec<(u64, Option<(u64, Phases)>)>) -> (u64, [u64; 4], BTreeMap<String, u64>) {
    let end = jobs.iter().map(|j| j.0).max().unwrap_or(start);
    let mut leases: Vec<(u64, u64, Phases)> = jobs.into_iter().filter_map(|(end, l)| l.map(|(asked, p)| (asked, end, p))).collect();
    let (mut parts, mut blocked) = ([0u64; 4], BTreeMap::<String, u64>::new());
    let mut t = end;
    while t > start {
        let Some(i) = (0..leases.len()).filter(|&i| leases[i].0 < t).max_by_key(|&i| leases[i].1) else { break };
        let (asked, _, phases) = leases.swap_remove(i);
        let from = asked.max(start);
        let (p, b) = split(&phases, from, t);
        for (sum, p) in parts.iter_mut().zip(p) { *sum += p; }
        for (b, ms) in b { *blocked.entry(b).or_default() += ms; }
        t = from;
    }
    parts[0] += (end - start).saturating_sub(parts.iter().sum());
    (end - start, parts, blocked)
}

fn ago(ms: u64) -> String {
    if ms < 90_000 { format!("{} s", ms.div_ceil(1000)) } else { format!("{:.1} min", ms as f64 / 60_000.0) }
}

fn quantile(sorted: &[u64], q: f64) -> u64 {
    if sorted.is_empty() { return 0; }
    sorted[((sorted.len() - 1) as f64 * q).round() as usize]
}

/// A job's lease may end a while before its waiter's answer.
pub(super) fn agent_lookback(since: u64) -> u64 { since.saturating_sub(3_600_000) }

/// How long agents sat blocked on devhub (`devhub run/test/lease` from a lane, `job wait`, a live
/// save -> verdict), request to answer, in the last `hours`: the headline line, or the whole
/// view (per lane, top causes).
pub fn agent(home: &Path, leases: &[Lease], hours: u64, lane: Option<&str>, now: u64, full: bool) -> Result<String, String> {
    let from = agent_lookback(now.saturating_sub(hours * 3_600_000));
    let mut records = HashMap::new();
    read(&home.join("leases.jsonl"), |v| {
        if n(&v, "reported_ms").max(n(&v, "ended_ms")) >= from {
            records.insert(s(&v, "id").to_string(), v);
        }
    })?;
    agent_waits(home, leases, hours, lane, now, full, records)
}

pub(super) fn agent_waits(home: &Path, leases: &[Lease], hours: u64, lane: Option<&str>, now: u64, full: bool, mut records: HashMap<String, Value>) -> Result<String, String> {
    let since = now.saturating_sub(hours * 3_600_000);
    for l in leases {
        if records.contains_key(&l.id) { continue; }
        if let Ok(v) = makepad_strict_json::parse(l.ledger_line().as_bytes()) { records.insert(l.id.clone(), v); }
    }
    let mut waits = Vec::new();
    for v in records.values() {
        let held = v.get("req").and_then(|r| r.get("holder")).is_some_and(|h| !matches!(h, Value::Null));
        if !held || not_agent(v) || v.get("phases").is_none() || lane.is_some_and(|l| s(v, "lane") != l) { continue; }
        let asked = n(v, "asked_ms");
        let end = match n(v, "reported_ms").max(n(v, "ended_ms")) { 0 => now, e => e };
        if end < since || end < asked { continue; }
        let (parts, blocked) = split(&Phases::parse(v.get("phases")), asked, end);
        waits.push(AgentWait { lane: s(v, "lane").into(), ms: end - asked, parts, blocked });
    }
    // a `job wait` stamps every job it names with its start: one wait, however many jobs
    let mut jobs = BTreeMap::<(String, u64), Vec<(u64, Option<(u64, Phases)>)>>::new();
    read(&home.join("waits.jsonl"), |v| {
        let (start, end) = (n(&v, "start_ms"), n(&v, "end_ms"));
        if end < since || end < start || lane.is_some_and(|l| s(&v, "lane") != l) { return; }
        if s(&v, "kind") == "live" {
            waits.push(AgentWait { lane: s(&v, "lane").into(), ms: end - start, parts: [0, n(&v, "sync_ms"), n(&v, "jit_ms"), n(&v, "run_ms")], blocked: BTreeMap::new() });
            return;
        }
        let lease = records.get(s(&v, "lease")).map(|l| (n(l, "asked_ms"), Phases::parse(l.get("phases"))));
        jobs.entry((s(&v, "lane").into(), start)).or_default().push((end, lease));
    })?;
    for ((lane, start), jobs) in jobs {
        let (ms, parts, blocked) = wait_path(start, jobs);
        waits.push(AgentWait { lane, ms, parts, blocked });
    }
    let stats = |w: &[&AgentWait]| {
        let mut ms: Vec<u64> = w.iter().map(|w| w.ms).collect();
        ms.sort_unstable();
        (quantile(&ms, 0.5), quantile(&ms, 0.9), ms.last().copied().unwrap_or(0))
    };
    let causes = |w: &[&AgentWait]| {
        let mut c = BTreeMap::<String, u64>::new();
        for w in w {
            for (i, p) in PARTS.iter().enumerate().skip(1) { *c.entry((*p).into()).or_default() += w.parts[i]; }
            let queued: u64 = w.blocked.values().sum();
            for (b, ms) in &w.blocked { *c.entry(format!("queue: {b}")).or_default() += ms; }
            // a job wait's time on no lease of its path
            if w.parts[0] > queued { *c.entry("queue: before its lease".into()).or_default() += w.parts[0] - queued; }
        }
        let mut c: Vec<_> = c.into_iter().filter(|(_, ms)| *ms > 0).collect();
        c.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        c
    };
    let all: Vec<&AgentWait> = waits.iter().collect();
    let window = if hours == 24 { "day".to_string() } else { format!("{hours}h") };
    if all.is_empty() { return Ok(format!("agent wait ({window}): none\n")); }
    let (med, p90, max) = stats(&all);
    let top = causes(&all).iter().take(3).map(|(c, ms)| format!("{c} {:.1} min", *ms as f64 / 60_000.0)).collect::<Vec<_>>().join(", ");
    let mut out = format!("agent wait ({window}): {} waits; median {}, p90 {}, max {}; top: {top}\n", all.len(), ago(med), ago(p90), ago(max));
    if !full { return Ok(out); }
    let total: u64 = all.iter().map(|w| w.ms).sum::<u64>().max(1);
    out += &format!("  split: {}\n", PARTS.iter().enumerate().map(|(i, p)| format!("{p} {:.0}%", 100.0 * all.iter().map(|w| w.parts[i]).sum::<u64>() as f64 / total as f64)).collect::<Vec<_>>().join(", "));
    out += "  causes (agent-min):\n";
    for (c, ms) in causes(&all).iter().take(8) { out += &format!("    {c}: {:.1}\n", *ms as f64 / 60_000.0); }
    out += "  lanes (waits; median / p90 / max; top cause):\n";
    let mut lanes = BTreeMap::<&str, Vec<&AgentWait>>::new();
    for w in &waits { lanes.entry(w.lane.as_str()).or_default().push(w); }
    let mut lanes: Vec<_> = lanes.into_iter().collect();
    lanes.sort_by_key(|(_, w)| std::cmp::Reverse(w.iter().map(|w| w.ms).sum::<u64>()));
    for (l, w) in lanes {
        let (med, p90, max) = stats(&w);
        let top = causes(&w).first().map_or("-".into(), |(c, ms)| format!("{c} {:.1} min", *ms as f64 / 60_000.0));
        out += &format!("    {l}: {}; {} / {} / {}; {top}\n", w.len(), ago(med), ago(p90), ago(max));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn jit_first_counts_native_builds_against_live_saves() {
        let home = std::env::temp_dir().join(format!("devhub-prof-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let native = |lane: &str, verdict: &str, reason: &str| format!("{{\"ms\":2000,\"lane\":\"{lane}\",\"pkgs\":[\"app\"],\"verdict\":\"{verdict}\",\"reason\":\"{reason}\"}}\n");
        let spared = |lane: &str, verdict: &str, why: &str| native(lane, verdict, "fixture").replace("\"reason\":", &format!("\"not_over\":\"{why}\",\"reason\":"));
        std::fs::write(home.join("native.jsonl"), [native("a", "refused", ""), native("a", "refused", ""), native("a", "reason", "perf"), native("b", "miss", ""), native("b", "platform", ""), native("old", "refused", ""),
            spared("jit", "reason", "jit crate"), spared("jit", "reason", "jit crate"), spared("jit", "refused", "jit crate"), spared("jit", "reason", "baseline"), native("jit", "reason", "one of its own")].concat().replace("\"ms\":2000,\"lane\":\"old\"", "\"ms\":10,\"lane\":\"old\"")).unwrap();
        std::fs::write(home.join("waits.jsonl"), "{\"kind\":\"live\",\"lane\":\"b\",\"start_ms\":1500,\"end_ms\":2500}\n{\"kind\":\"job\",\"lane\":\"a\",\"start_ms\":1500,\"end_ms\":2500}\n").unwrap();
        let out = super::jit_first(&home, 1000, None).unwrap();
        assert!(out.contains("  a: native 1 (--native 1, measured 0, no Relax platform 0, Relax miss 0; app), refused 2; live saves 0; OVER\n    --native \"perf\" (app)\n"), "{out}");
        assert!(out.contains("  b: native 2 (--native 0, measured 0, no Relax platform 1, Relax miss 1; app), refused 0; live saves 1\n"), "{out}");
        assert!(out.contains("  jit: native 4 (--native 4, measured 0, no Relax platform 0, Relax miss 0; app), refused 1; baseline 1; jit crate 3; live saves 0\n    --native \"one of its own\" (app)\n"), "Relax's own work is no OVER, and only the rest is listed: {out}");
        assert!(!out.contains("old"), "{out}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// One `job wait` on three chained jobs is one wait, its time on each lease's phases along
    /// its path and only the dispatch and the hops between jobs before a lease; of two jobs run
    /// side by side, the one that ended last is the wait.
    #[test]
    fn a_job_wait_on_chained_jobs_is_one_wait_along_its_path() {
        let home = std::env::temp_dir().join(format!("devhub-prof-path-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let span = |phase: &str, blocker: &str, a: u64, b: u64| format!("{{\"phase\":\"{phase}\",\"blocker\":\"{blocker}\",\"start_ms\":{a},\"end_ms\":{b}}}");
        let lease = |id: &str, lane: &str, asked: u64, phases: &[String]| format!("{{\"id\":\"{id}\",\"lane\":\"{lane}\",\"kind\":\"test\",\"asked_ms\":{asked},\"phases\":[{}]}}\n", phases.join(","));
        let wait = |lane: &str, lease: &str, start: u64, end: u64| format!("{{\"kind\":\"job\",\"lane\":\"{lane}\",\"lease\":\"{lease}\",\"start_ms\":{start},\"end_ms\":{end}}}\n");
        std::fs::write(home.join("leases.jsonl"), [
            lease("L1", "a", 1_010_000, &[span("queued", "held by timed", 1_010_000, 1_070_000), span("run", "", 1_070_000, 1_370_000)]),
            lease("L2", "a", 1_372_000, &[span("queued", "held by test", 1_372_000, 1_402_000), span("run", "", 1_402_000, 1_702_000)]),
            lease("L3", "a", 1_702_000, &[span("run", "", 1_702_000, 2_002_000)]),
            lease("L4", "b", 3_000_000, &[span("run", "", 3_000_000, 3_600_000)]),
            lease("L5", "b", 3_000_000, &[span("queued", "node busy", 3_000_000, 3_300_000), span("run", "", 3_300_000, 3_500_000)]),
        ].concat()).unwrap();
        std::fs::write(home.join("waits.jsonl"), [wait("a", "L1", 1_000_000, 1_372_000), wait("a", "L2", 1_000_000, 1_702_000), wait("a", "L3", 1_000_000, 2_002_000), wait("b", "L4", 3_000_000, 3_600_000), wait("b", "L5", 3_000_000, 3_500_000)].concat()).unwrap();
        let out = super::agent(&home, &[], 1, None, 4_000_000, true).unwrap();
        assert!(out.starts_with("agent wait (1h): 2 waits;"), "{out}");
        assert!(out.contains("  causes (agent-min):\n    run: 25.0\n    queue: held by timed: 1.0\n    queue: held by test: 0.5\n    queue: before its lease: 0.2\n  lanes"), "{out}");
        assert!(out.contains("    a: 1; 16.7 min / 16.7 min / 16.7 min; run 15.0 min\n    b: 1; 10.0 min / 10.0 min / 10.0 min; run 10.0 min\n"), "{out}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn prebuilds_behind_timed_work_get_their_own_blocker_row() {
        let home = std::env::temp_dir().join(format!("devhub-prof-prebuild-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let lease = |id: &str, lane: &str, kind: &str, ms: u64| format!("{{\"id\":\"{id}\",\"lane\":\"{lane}\",\"kind\":\"{kind}\",\"asked_ms\":1000,\"ended_ms\":{e},\"reported_ms\":{e},\"phases\":[{{\"phase\":\"queued\",\"blocker\":\"held by timed\",\"boxes\":[\"b\"],\"start_ms\":1000,\"end_ms\":{e}}}]}}\n", e = 1000 + ms);
        std::fs::write(home.join("leases.jsonl"), [lease("L1", "prebuild-b", "build", 120_000), lease("L2", "lane", "test", 60_000)].concat()).unwrap();
        let out = super::report(&home, &[], &super::Query::parse(&[]).unwrap(), 200_000, false).unwrap();
        assert!(out.contains("  prebuild held by timed: 2.0; 1 / 2.0 / 2.0; b\n") && out.contains("  held by timed: 1.0; 1 / 1.0 / 1.0; b\n"), "{out}");
        std::fs::remove_dir_all(&home).unwrap();
    }
}

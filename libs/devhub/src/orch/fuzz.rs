//! The fuzz rounds: what each package declares (`[package.metadata.makepad.fuzz]`), a round's
//! jobs (`tools/fuzz/round.sh`, one per unit, and the differential corpus `diff_full.sh`), what their logs say, and the round kept under the
//! master's home (`fuzz/`), never under the repository. `devhub fuzz round` runs one by hand; the
//! `fuzz` bucket ([`crate::bucket::fuzz`]) at midnight on a night after a landing. All of it is
//! pure but [`keep`] and [`finish`] (they write and read files) and [`submit`] and [`wait`] (they
//! ask the job service).

use super::ci::{manifests, package_dirs_of, FuzzTargets, Tree};
use crate::state::Job;
use makepad_remote::json_str;
use makepad_strict_json::{obj, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// A round's jobs' reason to run natively, for people: the review never sees a round's build
/// (`round.sh` runs `build.sh`, which runs cargo).
pub const REASON: &str = "fuzz campaign: sanitizer and coverage instrumentation, not available under Relax";
/// A round's jobs' class.
pub const CLASS: &str = "fuzz round";
/// A round's jobs' lane: a name no lane takes ([`super::lane`] refuses it). Under a registered
/// lane's name, the lease master refuses work asked from another checkout than the lane's, and the
/// first round's every job failed so (`--lane fuzz`, 11-30); a post-land bucket's `landq-*` lane
/// would make a 53-core round land-queue work that a lane's timed or whole-box ask waits behind.
pub const LANE: &str = "fuzz-round";

/// The Relax-vs-rustc differential corpus and replay, a unit of the nightly round beside the fuzz
/// targets: too long for a gate (about 10 min and a JIT build), and as they are, background work
/// that yields its box. Its reds are programs, not inputs.
const DIFF_FULL: &str = "tools/run/fixture/diff_full.sh";
const DIFF_PACKAGE: &str = "relax-compiler";
const DIFF_TARGET: &str = "diff_full";
const DIFF_REASON: &str = "the differential corpus runs every program under rustc and under Relax";
/// Its cores, each a program at a time, and its RAM: most programs hold under 0.5 GB and the largest 1.4 GB,
/// the rest is room for the JIT's own build before them.
const DIFF_CORES: u32 = 8;
const DIFF_RAM_GB: u32 = 16;

/// A package's declared Cargo test target on one architecture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    pub package: String,
    pub test: String,
    pub targets: Vec<String>,
    pub minutes: u32,
    pub ram_gb: Option<u32>,
    pub arch: Option<String>,
    /// Index of the first declared target in the full inventory, before selection.
    pub place: usize,
}

impl Unit {
    fn is_diff(&self) -> bool {
        self.test == DIFF_FULL
    }

    /// Its `round.sh` argument: `<package>:<test or --lib>:<t1,t2,..>`.
    pub fn spec(&self) -> String {
        if self.is_diff() { return DIFF_FULL.into(); }
        format!("{}:{}:{}", self.package, self.test.strip_prefix("test:").unwrap_or("--lib"), self.targets.join(","))
    }
}

/// Inventory in package, test and architecture order. Preserve declaration order within a unit.
/// A key that names no test target (`lib`, `test:<name>`) is skipped, as `windows-tests` skips a
/// malformed entry.
pub fn units(tree: &Tree, only: &[String]) -> Vec<Unit> {
    let docs = manifests(tree);
    let mut inventory = Vec::new();
    let mut place = 0;
    for (package, dir) in package_dirs_of(&docs) {
        for (test, decl) in FuzzTargets::declarations(&docs[dir.as_str()]) {
            if test != "lib" && test.strip_prefix("test:").is_none_or(str::is_empty) { continue; }
            let selected: Vec<_> = decl.targets.iter().filter(|target| {
                only.is_empty() || only.iter().any(|name| {
                    name == *target || name.split_once('.').is_some_and(|(p, t)| p == package && t == target.as_str())
                })
            }).cloned().collect();
            let mut arches: Vec<_> = decl.arches.into_iter().map(Some).collect();
            arches.sort();
            arches.dedup();
            if arches.is_empty() { arches.push(None); }
            for arch in arches {
                if !selected.is_empty() {
                    inventory.push(Unit {
                        package: package.clone(), test: test.clone(), targets: selected.clone(),
                        minutes: decl.minutes, ram_gb: decl.ram_gb, arch, place,
                    });
                }
                place += decl.targets.len();
            }
        }
    }
    // (last, so no fuzz target's seed moves)
    let label = format!("{DIFF_PACKAGE}.{DIFF_TARGET}");
    if tree.has(DIFF_FULL) && (only.is_empty() || only.iter().any(|name| name == DIFF_TARGET || *name == label)) {
        inventory.push(Unit {
            package: DIFF_PACKAGE.into(), test: DIFF_FULL.into(), targets: vec![DIFF_TARGET.into()],
            minutes: 10, ram_gb: Some(DIFF_RAM_GB), arch: Some("x86_64".into()), place,
        });
    }
    inventory
}

/// A unit's first seed: the day (days since the epoch, local) times 1000, plus the place of its
/// first declared target in the day's full list. `round.sh` numbers the unit's targets from
/// there, so a full round gives every target its own seed, a new one each day.
pub fn first_seed(day: u64, place: usize) -> u64 {
    day * 1000 + place as u64
}

/// The local day of `ms` (days since the epoch on the local clock): its round's seeds' day.
pub fn day_of(ms: u64) -> u64 {
    let secs = (ms / 1000) as i64;
    (secs + i64::from(makepad_civil_time::local_or_utc(secs).offset)).div_euclid(86_400).max(0) as u64
}

/// The round as `job submit --batch` lines, one per unit: `minutes` (Some) in place of each unit's
/// own, `--cores` its target count, `--est-min` its minutes and 20 for the build, `--ram-gb` what it
/// declares.
pub fn batch(units: &[Unit], day: u64, minutes: Option<u32>) -> Vec<String> {
    units.iter().map(|u| {
        if u.is_diff() {
            // (its programs decide its time, not --minutes)
            return format!("--native \"{DIFF_REASON}\" --lane {LANE} --class \"{CLASS} {DIFF_TARGET}\" --priority background --est-min {} --cores {DIFF_CORES} --ram-gb {DIFF_RAM_GB} --needs os=linux,arch=x86_64 -- {DIFF_FULL}", u.minutes + 20);
        }
        let minutes = minutes.unwrap_or(u.minutes);
        let needs = u.arch.as_ref().map_or(String::new(), |a| format!(" --needs arch={a}"));
        let ram = u.ram_gb.map_or(String::new(), |n| format!(" --ram-gb {n}"));
        format!("--native \"{REASON}\" --lane {LANE} --class \"{CLASS}\" --priority background --est-min {} --cores {}{ram}{needs} -- tools/fuzz/round.sh {} {} {}",
            minutes + 20, u.targets.len(), minutes * 60, first_seed(day, u.place), u.spec())
    }).collect()
}

/// The job service's request for a round: its batch lines' jobs at `rev` (those commits alone),
/// from the checkout `repo`, under `request` (one request asked twice is one submission).
pub fn request(repo: &Path, rev: &str, request: &str, lines: &[String]) -> Result<String, String> {
    let jobs = lines.iter().map(|l| super::cli::job_req(&super::cli::words_of(l), &[])).collect::<Result<Vec<_>, _>>()?;
    Ok(format!("job submit {{\"request_id\":{},\"tree\":{},\"rev\":{},\"batch\":true,\"with_uncommitted\":false,\"jobs\":[{}]}}",
        json_str(request), json_str(&repo.to_string_lossy()), json_str(rev), jobs.join(",")))
}

/// A job service request and its answer: the CLI's to the master, the bucket's in process.
pub type Call<'a> = &'a dyn Fn(&str) -> Result<Value, String>;

/// Submits a round's [`request`]: its jobs' ids, one per unit in the units' order.
pub fn submit(call: Call, request: &str, units: usize) -> Result<Vec<String>, String> {
    let v = call(request)?;
    let ids: Vec<String> = v.get("jobs").and_then(Value::as_arr).unwrap_or(&[]).iter().filter_map(|x| x.as_str().map(str::to_string)).collect();
    if ids.len() != units { return Err(format!("the job service queued {} job(s) for {units} unit(s)", ids.len())); }
    Ok(ids)
}

/// Waits until every job of `ids` has ended, through the job service's own wait (it answers when
/// they end, or after 30 s), and gives them in the order of `ids`.
pub fn wait(call: Call, ids: &[String]) -> Result<Vec<Job>, String> {
    let list = ids.join(" ");
    call(&format!("job waiting {list}"))?;
    loop {
        let v = call(&format!("job wait {list}"))?;
        let jobs: Vec<Job> = v.as_arr().unwrap_or(&[]).iter().map(crate::state::job_from).collect();
        if let Some(gone) = jobs.iter().find(|j| j.state == "unknown") { return Err(format!("the job service has no job {}", gone.id)); }
        if jobs.len() == ids.len() && jobs.iter().all(Job::done) { return Ok(jobs); }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Finding {
    pub target: String,
    pub class: String,
    pub signature: String,
    pub flaky: bool,
    /// the whole `FUZZ-FINDING` line: its `seed=`, `commit=`, `arch=` and `hex=` (the input)
    /// reproduce it
    pub line: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TargetResult {
    pub label: String,
    pub exit: String,
    pub execs: Option<u64>,
    pub edges: Option<u64>,
    pub findings: Vec<Finding>,
}

fn record_stats(result: &mut TargetResult, fields: &str) {
    let mut execs = None;
    let mut edges = None;
    for word in fields.split_ascii_whitespace() {
        if let Some(n) = word.strip_prefix("execs=") { execs = n.parse().ok(); }
        if let Some(n) = word.strip_prefix("edges=") { edges = n.parse().ok(); }
    }
    if let (Some(execs), Some(edges)) = (execs, edges) {
        result.execs = Some(execs);
        result.edges = Some(edges);
    }
}

/// Read labelled heartbeats and summary sections in log order. A lost summary leaves an unknown exit.
pub fn read_log(unit: &Unit, log: &str) -> Vec<TargetResult> {
    let mut results: Vec<_> = unit.targets.iter().map(|target| TargetResult {
        label: format!("{}.{}", unit.package, target), exit: "none".into(),
        execs: None, edges: None, findings: Vec::new(),
    }).collect();
    if unit.is_diff() {
        read_diff(&mut results[0], log);
        return results;
    }
    let labels: BTreeMap<_, _> = results.iter().enumerate().map(|(i, r)| (r.label.clone(), i)).collect();
    let mut current = None;
    for line in log.lines() {
        if let Some(header) = line.strip_prefix("== ") {
            current = None;
            if let Some((label, rest)) = header.split_once(" exit=") {
                if let (Some(&i), Some(exit)) = (labels.get(label), rest.split_ascii_whitespace().next()) {
                    current = Some(i);
                    results[i].exit = exit.to_owned();
                }
            }
        } else if let Some((label, stats)) = line.strip_prefix('[').and_then(|l| l.split_once("] FUZZ-STATS ")) {
            if let Some(&i) = labels.get(label) { record_stats(&mut results[i], stats); }
        } else if let Some(i) = current {
            if let Some(stats) = line.strip_prefix("FUZZ-STATS ") {
                record_stats(&mut results[i], stats);
            } else if let Some(fields) = line.strip_prefix("FUZZ-FINDING ") {
                let Some((head, _)) = fields.split_once(" len=") else { continue };
                let Some((target, rest)) = head.split_once(' ') else { continue };
                let Some((class, signature)) = rest.split_once(' ') else { continue };
                if target != unit.targets[i] || class.is_empty() { continue; }
                let stable = signature.strip_suffix(" flaky");
                results[i].findings.push(Finding {
                    target: target.into(), class: class.into(),
                    signature: stable.unwrap_or(signature).into(), flaky: stable.is_some(), line: line.into(),
                });
            }
        }
    }
    results
}

/// What diff_full.sh said: a finding per program that differs, its exit once its verdict line came.
fn read_diff(result: &mut TargetResult, log: &str) {
    for line in log.lines() {
        if let Some(what) = line.strip_prefix("DIFF-FULL differs ") {
            result.findings.push(Finding { target: DIFF_TARGET.into(), class: "differs".into(), signature: what.split(' ').next().unwrap_or(what).into(), flaky: false, line: line.into() });
        } else if line.starts_with("full: corpus ") {
            result.exit = if result.findings.is_empty() { "0" } else { "3" }.into();
        }
    }
}

pub fn status_line(result: &TargetResult) -> String {
    use std::fmt::Write;
    let count = |n: Option<u64>| n.map_or_else(|| "-".into(), |n| n.to_string());
    let mut line = format!("{}  {}  execs={}  edges={}", result.label, result.exit, count(result.execs), count(result.edges));
    for finding in &result.findings {
        write!(line, "  {} {}", finding.class, finding.signature).unwrap();
        if finding.flaky { line.push_str(" flaky"); }
    }
    line
}

/// A round's red units: each finding (`fuzz <package>.<target> <class> <signature>`); each target
/// that failed otherwise (`fuzz <package>.<target> exit=<exit>`: a target its test lacks, or a
/// failure with no finding); and each unit whose job built nothing or ended before its summary
/// (`fuzz <package> build`), so a round that ran nothing cannot look green. A cancelled job's
/// targets, and those of a job that failed before it ran, say nothing ([`ran`]).
pub fn reds(round: &[(Unit, String, Vec<TargetResult>)]) -> Vec<String> {
    let mut out = Vec::new();
    for (unit, _, results) in round {
        for r in results {
            out.extend(r.findings.iter().map(|f| format!("fuzz {} {} {}", r.label, f.class, f.signature)));
            match r.exit.as_str() {
                "0" | "cancelled" | "not-run" => {}
                "build" | "none" => out.push(format!("fuzz {} build", unit.package)),
                _ if !r.findings.is_empty() => {}
                exit => out.push(format!("fuzz {} exit={exit}", r.label)),
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// A finding's file under `fuzz/findings/`: `<target>.<class>.<signature>.txt`, each character
/// but letters, digits, `.`, `-` and `_` written as `_`.
fn finding_file(f: &Finding) -> String {
    format!("{}.{}.{}", f.target, f.class, f.signature).chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect::<String>() + ".txt"
}

/// Keeps a round under `home` (the master's): a line per target appended to `fuzz/rounds.jsonl`
/// (day, commit, unit, seed, job, exit, execs, edges, signatures), and each finding's whole line in
/// [`finding_file`] when that file is not there yet: the first line seen for a name is kept.
pub fn keep(home: &Path, day: u64, commit: &str, round: &[(Unit, String, Vec<TargetResult>)]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = home.join("fuzz");
    let findings = dir.join("findings");
    std::fs::create_dir_all(&findings)?;
    let s = |t: &str| Value::Str(t.to_string());
    let n = |x: Option<u64>| x.map_or(Value::Null, |n| Value::Int(n as i64));
    let mut rows = String::new();
    for (unit, job, results) in round {
        for r in results {
            let target = r.label.strip_prefix(&format!("{}.", unit.package)).unwrap_or(&r.label);
            let seed = unit.targets.iter().position(|t| t == target).map(|k| first_seed(day, unit.place) + k as u64);
            let signatures = r.findings.iter().map(|f| s(&format!("{} {}{}", f.class, f.signature, if f.flaky { " flaky" } else { "" }))).collect();
            rows += &obj(vec![
                ("day", n(Some(day))), ("commit", s(commit)), ("package", s(&unit.package)), ("test", s(&unit.test)),
                ("arch", unit.arch.as_deref().map_or(Value::Null, s)), ("target", s(target)), ("seed", n(seed)), ("job", s(job)),
                ("exit", s(&r.exit)), ("execs", n(r.execs)), ("edges", n(r.edges)), ("signatures", Value::Arr(signatures)),
            ]).to_json();
            rows.push('\n');
            for f in &r.findings {
                match std::fs::OpenOptions::new().write(true).create_new(true).open(findings.join(finding_file(f))) {
                    Ok(mut file) => file.write_all(format!("{}\n", f.line).as_bytes())?,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }
    std::fs::OpenOptions::new().create(true).append(true).open(dir.join("rounds.jsonl"))?.write_all(rows.as_bytes())
}

/// A job's targets as it ended: what its log said, except that a cancelled job's targets with no
/// summary say `cancelled`, and a job that failed before it ran (no box, never started: the
/// job service refused it) says `not-run` for each. Neither is a verdict on its packages.
pub fn ran(job: &Job, mut results: Vec<TargetResult>) -> Vec<TargetResult> {
    let said = match job.state.as_str() {
        "cancelled" => "cancelled",
        "ok" => return results,
        _ if job.started_ms == 0 => "not-run",
        _ => return results,
    };
    for r in results.iter_mut().filter(|r| r.exit == "none") { r.exit = said.into(); }
    results
}

/// What a round said once its jobs ended ([`finish`]).
pub struct Said {
    /// a status line per target, each job's cost and the round's (with a job's note, a refusal's
    /// reason), and a keeping error if any
    pub text: String,
    pub reds: Vec<String>,
    pub findings: usize,
    /// its jobs that were cancelled or failed before they ran: when it is all of them, the round
    /// is no verdict
    pub unrun: usize,
    /// the first such job's note
    pub why: String,
}

/// A round whose jobs ended: each job's log read ([`read_log`], [`ran`]), the round kept under
/// `home` ([`keep`]), its status lines, its cost (each job's minutes on its box times its cores)
/// and its red units ([`reds`]).
pub fn finish(home: &Path, day: u64, commit: &str, units: &[Unit], jobs: &[Job]) -> Said {
    let mut round = Vec::new();
    let mut text = String::new();
    let mut core_minutes = 0.0;
    for (unit, job) in units.iter().zip(jobs) {
        let results = ran(job, read_log(unit, &std::fs::read_to_string(job.log.as_str()).unwrap_or_default()));
        let arch = unit.arch.as_deref().map_or(String::new(), |a| format!(" {a}"));
        for r in &results { text += &format!("{}{arch}  {}\n", job.id, status_line(r)); }
        let minutes = if job.started_ms > 0 { job.ended_ms.saturating_sub(job.started_ms) as f64 / 60_000.0 } else { 0.0 };
        let cores = job.cores.unwrap_or(1.0);
        core_minutes += minutes * cores;
        let note = if job.note.is_empty() { String::new() } else { format!(": {}", job.note) };
        text += &format!("{}{arch}  {} on {}: {} after {minutes:.1} min, {cores} core(s){note}\n", job.id, unit.spec(), if job.node.is_empty() { "no box" } else { &job.node }, job.state);
        round.push((unit.clone(), job.id.to_string(), results));
    }
    text += &format!("the round: {} job(s), {core_minutes:.0} core-minutes\n", jobs.len());
    if let Err(e) = keep(home, day, commit, &round) {
        text += &format!("the round was not kept under {}: {e}\n", home.join("fuzz").display());
    }
    let findings = round.iter().flat_map(|(_, _, rs)| rs).map(|r| r.findings.len()).sum();
    let unrun: Vec<&Job> = jobs.iter().filter(|j| j.state == "cancelled" || (j.state != "ok" && j.started_ms == 0)).collect();
    let why = unrun.first().map_or(String::new(), |j| if j.note.is_empty() { j.state.to_string() } else { j.note.clone() });
    Said { text, reds: reds(&round), findings, unrun: unrun.len(), why }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_round_is_one_job_per_unit() {
        let pictures = r#"[package]
name = "pictures"
[package.metadata.makepad.fuzz]
"test:frames" = { targets = ["first", "middle", "last"], arches = ["x86_64", "aarch64"] }
"bin:tool" = { targets = ["never"] }
"#;
        let audio = r#"[package]
name = "audio"
[package.metadata.makepad.fuzz]
lib = { targets = ["first"], minutes = 5, ram-gb = 12 }
"#;
        let wire = r#"[package]
name = "wire"
[package.metadata.makepad.fuzz]
lib = { targets = ["last"] }
"#;
        let tree = Tree::mem(vec![("a/Cargo.toml", wire), ("b/Cargo.toml", pictures), ("c/Cargo.toml", audio)]);
        let all = units(&tree, &[]);
        assert_eq!(all.iter().map(|u| u.package.as_str()).collect::<Vec<_>>(), ["audio", "pictures", "pictures", "wire"], "one unit per package, test and arch; a key naming no test target is skipped");
        assert_eq!(all.iter().map(|u| u.arch.as_deref()).collect::<Vec<_>>(), [None, Some("aarch64"), Some("x86_64"), None]);
        assert_eq!(all.iter().map(|u| u.place).collect::<Vec<_>>(), [0, 1, 4, 7], "each unit's place is its first target's in the full list");
        assert_eq!((all[0].minutes, all[1].minutes), (5, 30));
        let lines = batch(&all, 3, None);
        let reason = format!("--native \"{REASON}\" --lane fuzz-round --class \"fuzz round\" --priority background");
        assert_eq!(lines, [
            format!("{reason} --est-min 25 --cores 1 --ram-gb 12 -- tools/fuzz/round.sh 300 3000 audio:--lib:first"),
            format!("{reason} --est-min 50 --cores 3 --needs arch=aarch64 -- tools/fuzz/round.sh 1800 3001 pictures:frames:first,middle,last"),
            format!("{reason} --est-min 50 --cores 3 --needs arch=x86_64 -- tools/fuzz/round.sh 1800 3004 pictures:frames:first,middle,last"),
            format!("{reason} --est-min 50 --cores 1 -- tools/fuzz/round.sh 1800 3007 wire:--lib:last"),
        ], "--cores is the targets, --est-min the minutes and 20, --ram-gb the declared, the command round.sh's seconds, seed and spec");
        let job = makepad_strict_json::parse(super::super::cli::job_req(&super::super::cli::words_of(&lines[1]), &[]).unwrap().as_bytes()).unwrap();
        let field = |k: &str| job.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        assert_eq!((field("native"), field("class"), field("lane"), field("priority"), field("needs")), (REASON.into(), CLASS.into(), LANE.into(), "background".into(), "arch=aarch64".into()), "a batch line is one job the CLI's parser takes");
        assert_eq!(job.get("cmd").and_then(Value::as_arr).map(|c| c.len()), Some(4), "the command is round.sh and its three words");
        assert!(batch(&all, 3, Some(2)).iter().all(|l| l.contains("--est-min 22 ") && l.contains("tools/fuzz/round.sh 120 ")), "--minutes overrides every unit");
        let kept = units(&tree, &["last".into(), "pictures.first".into()]);
        assert_eq!(kept.iter().map(|u| u.targets.clone()).collect::<Vec<_>>(), [vec!["first", "last"], vec!["first", "last"], vec!["last"]], "--targets keeps the named, as target or package.target, in declaration order");
        let seeds: Vec<u64> = kept.iter().map(|u| first_seed(3, u.place)).collect();
        assert_eq!(seeds, [3001, 3004, 3007], "a kept unit starts from its own first seed; round.sh numbers its targets on from there");
        assert!(seeds.windows(2).all(|w| w[1] - w[0] >= 3), "two targets of one day never share a seed");
    }

    #[test]
    fn a_round_runs_the_differential_corpus_beside_the_fuzz_targets() {
        let audio = "[package]\nname = \"audio\"\n[package.metadata.makepad.fuzz]\nlib = { targets = [\"first\"] }\n";
        let tree = Tree::mem(vec![("a/Cargo.toml", audio), (DIFF_FULL, "#!/bin/sh\n")]);
        let all = units(&tree, &[]);
        assert_eq!(all.iter().map(|u| u.place).collect::<Vec<_>>(), [0, 1], "it comes last: the fuzz targets keep their seeds");
        let line = &batch(&all, 3, Some(2))[1];
        let job = makepad_strict_json::parse(super::super::cli::job_req(&super::super::cli::words_of(line), &[]).unwrap().as_bytes()).unwrap();
        let field = |k: &str| job.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        assert_eq!((field("lane"), field("class"), field("priority"), field("needs")), (LANE.into(), "fuzz round diff_full".into(), "background".into(), "os=linux,arch=x86_64".into()));
        assert!(DIFF_RAM_GB <= 32 && line.contains(" --est-min 30 --cores 8 --ram-gb 16 ") && line.ends_with(" -- tools/run/fixture/diff_full.sh"), "--minutes is the campaigns': {line}");
        assert_eq!(units(&tree, &["diff_full".into()]).len(), 1, "--targets names it alone");
        assert_eq!(units(&tree, &["first".into()]).len(), 1, "and leaves it out");

        let unit = &all[1];
        let red = "DIFF-FULL differs closures base,o3\nDIFF-FULL differs replay\n\nclosures at tier base:\n1c1\nfull: corpus 511/512 equal (7 allowed, 3 skipped), replay DIFFERS\n";
        let round = |log: &str| reds(&[(unit.clone(), "J1".to_string(), read_log(unit, log))]);
        assert_eq!(round(red), ["fuzz relax-compiler.diff_full differs closures", "fuzz relax-compiler.diff_full differs replay"]);
        assert!(round("full: corpus 512/512 equal (7 allowed, 3 skipped), replay equal\n").is_empty());
        assert_eq!(round("error: could not compile `relax-compiler`\n"), ["fuzz relax-compiler build"], "a run with no verdict is no pass");
        assert_eq!(status_line(&read_log(unit, red)[0]), "relax-compiler.diff_full  3  execs=-  edges=-  differs closures  differs replay");
    }

    #[test]
    fn a_round_log_says_what_each_target_did() {
        let unit = |package: &str, targets: &[&str]| Unit {
            package: package.into(), test: "test:fuzz".into(), targets: targets.iter().map(|t| (*t).into()).collect(),
            minutes: 30, ram_gb: None, arch: None, place: 0,
        };
        // The clean summary, with a labelled heartbeat and a final minimisation update added.
        let clean = "\
[makepad-image-decode.jpeg] FUZZ-STATS fuzz_jpeg t=1680s execs=1300000 corpus=2600 edges=5020 regions=1 dropped=0
== makepad-image-decode.jpeg exit=0 dir=/box/native/fuzz/target/fuzz/round/makepad-image-decode.jpeg
FUZZ-STATS fuzz_jpeg t=1740s execs=1456707 corpus=2662 edges=5024 regions=1 dropped=0
FUZZ-STATS fuzz_jpeg t=1800s minimising size=12 tried=40
== makepad-image-decode.png exit=0 dir=/box/native/fuzz/target/fuzz/round/makepad-image-decode.png
FUZZ-STATS fuzz_png t=1740s execs=19653620 corpus=3306 edges=5386 regions=1 dropped=0";
        let pictures = unit("makepad-image-decode", &["jpeg", "png"]);
        let rows = read_log(&pictures, clean);
        assert_eq!(status_line(&rows[0]), "makepad-image-decode.jpeg  0  execs=1456707  edges=5024");
        assert_eq!(status_line(&rows[1]), "makepad-image-decode.png  0  execs=19653620  edges=5386");
        let truncated = read_log(&pictures, clean.lines().next().unwrap());
        assert_eq!(status_line(&truncated[0]), "makepad-image-decode.jpeg  none  execs=1300000  edges=5020");
        assert_eq!(status_line(&truncated[1]), "makepad-image-decode.png  none  execs=-  edges=-");

        let findings = "\
== makepad-script.splash_parse exit=3 dir=/box/native/fuzz/target/fuzz/round/makepad-script.splash_parse
FUZZ-STATS fuzz_splash_parse t=1742s execs=162587 corpus=6034 edges=16494 regions=1 dropped=0
FUZZ-FINDING splash_parse panic platform/script/tests/fuzz.rs:128 len=4 seed=0xde45e3fba9bedb52 exec=15386 commit=6d470bf6bc rustc=1.100.0 arch=x86_64 hex=00
== makepad-script.script_natives exit=3 dir=/box/native/fuzz/target/fuzz/round/makepad-script.script_natives
FUZZ-STATS fuzz_script_natives t=1796s execs=242799 corpus=4912 edges=9694 regions=1 dropped=0
FUZZ-FINDING script_natives hang hang len=51 seed=0x78802cd5fa120d8d exec=171868 commit=6d470bf6bc rustc=1.100.0 arch=x86_64 hex=00
FUZZ-FINDING script_natives oom allocation-size-too-big len=12 seed=0x78802cd5fa120d8d exec=182815 commit=6d470bf6bc rustc=1.100.0 arch=x86_64 hex=00";
        // Written in finding_line's format to exercise its optional fields.
        let optional = "\
FUZZ-FINDING script_natives panic two words flaky len=1 seed=0x1 exec=3 commit=abc rustc=test arch=x86_64 hex=00
FUZZ-FINDING script_natives hang hang len=1 seed=0x2 exec=4 stage=minimise:3 stage_ms=1200 commit=abc rustc=test arch=x86_64 hex=00";
        let script = unit("makepad-script", &["splash_parse", "script_natives"]);
        let rows = read_log(&script, &format!("{findings}\n{optional}"));
        assert_eq!(status_line(&rows[0]), "makepad-script.splash_parse  3  execs=162587  edges=16494  panic platform/script/tests/fuzz.rs:128");
        assert_eq!(status_line(&rows[1]), "makepad-script.script_natives  3  execs=242799  edges=9694  hang hang  oom allocation-size-too-big  panic two words flaky  hang hang");
        assert_eq!(rows[1].findings[2].signature, "two words");
        assert_eq!(rows[0].findings[0].line, findings.lines().nth(2).unwrap(), "a finding keeps its whole line, the input with it");
        assert!(rows[1].findings[2].flaky);
        assert!(!rows[1].findings[3].flaky);

        let build = "\
== makepad-no-such-package.x exit=build dir=/box/native/fuzz/target/fuzz/round/makepad-no-such-package.x
== makepad-fast-inflate.inflate exit=0 dir=/box/native/fuzz/target/fuzz/round/makepad-fast-inflate.inflate
FUZZ-STATS fuzz_inflate t=0s execs=75 corpus=75 edges=928 regions=1 dropped=0
== makepad-fast-inflate.no_such_target exit=missing dir=/box/native/fuzz/target/fuzz/round/makepad-fast-inflate.no_such_target
round-exit=1";
        let missing = read_log(&unit("makepad-no-such-package", &["x"]), build);
        assert_eq!(status_line(&missing[0]), "makepad-no-such-package.x  build  execs=-  edges=-");
        let rows = read_log(&unit("makepad-fast-inflate", &["inflate", "no_such_target"]), build);
        assert_eq!(status_line(&rows[0]), "makepad-fast-inflate.inflate  0  execs=75  edges=928");
        assert_eq!(status_line(&rows[1]), "makepad-fast-inflate.no_such_target  missing  execs=-  edges=-");

        // the red units: the findings, a target its test lacks, a package that did not build, and
        // a job that died before its summary; a clean target, a cancelled job and one the job
        // service refused before it ran say nothing
        let job = |state: &str, started_ms: u64| Job { state: state.into(), started_ms, ended_ms: started_ms + 1, ..Default::default() };
        let cancelled = ran(&job("cancelled", 0), read_log(&pictures, ""));
        let refused = ran(&job("failed", 0), read_log(&script, ""));
        let died = ran(&job("failed", 5), read_log(&pictures, ""));
        assert_eq!([&cancelled[0].exit, &refused[0].exit, &died[0].exit], ["cancelled", "not-run", "none"], "a job that never ran says so; one that ran and died keeps `none`, its package's build red");
        assert_eq!(ran(&job("cancelled", 5), read_log(&pictures, clean))[0].exit, "0", "a cancelled job's finished targets keep their summary");
        let round = [
            (script.clone(), "J1".to_string(), read_log(&script, findings)),
            (unit("makepad-fast-inflate", &["inflate", "no_such_target"]), "J2".into(), rows),
            (unit("makepad-no-such-package", &["x"]), "J3".into(), missing),
            (pictures.clone(), "J4".into(), truncated),
            (pictures.clone(), "J5".into(), cancelled),
            (script.clone(), "J6".into(), refused),
            (pictures.clone(), "J7".into(), died),
        ];
        assert_eq!(reds(&round), [
            "fuzz makepad-fast-inflate.no_such_target exit=missing",
            "fuzz makepad-image-decode build",
            "fuzz makepad-no-such-package build",
            "fuzz makepad-script.script_natives hang hang",
            "fuzz makepad-script.script_natives oom allocation-size-too-big",
            "fuzz makepad-script.splash_parse panic platform/script/tests/fuzz.rs:128",
        ]);
    }

    #[test]
    fn a_round_is_kept_outside_the_repository() {
        let home = std::env::temp_dir().join(format!("devhub-fuzz-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let unit = Unit {
            package: "makepad-script".into(), test: "test:fuzz".into(), targets: vec!["splash_parse".into(), "script_natives".into()],
            minutes: 30, ram_gb: None, arch: Some("x86_64".into()), place: 4,
        };
        let log = "\
== makepad-script.splash_parse exit=3 dir=/box/native/fuzz/target/fuzz/round/makepad-script.splash_parse
FUZZ-STATS fuzz_splash_parse t=1742s execs=162587 corpus=6034 edges=16494 regions=1 dropped=0
FUZZ-FINDING splash_parse panic platform/script/tests/fuzz.rs:128 len=4 seed=0x1 exec=15386 commit=6d470bf6bc rustc=1.100.0 arch=x86_64 hex=00
== makepad-script.script_natives exit=0 dir=/box/native/fuzz/target/fuzz/round/makepad-script.script_natives
FUZZ-STATS fuzz_script_natives t=1796s execs=242799 corpus=4912 edges=9694 regions=1 dropped=0";
        // the next night finds the same signature from another input
        let again = log.replace("seed=0x1", "seed=0x2");
        keep(&home, 20422, "abc", &[(unit.clone(), "J1".into(), read_log(&unit, log))]).unwrap();
        keep(&home, 20423, "abd", &[(unit.clone(), "J2".into(), read_log(&unit, &again))]).unwrap();
        let names = |dir: &Path| {
            let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            v.sort();
            v
        };
        assert_eq!(names(&home), ["fuzz"], "nothing but fuzz/ is written under the home");
        assert_eq!(names(&home.join("fuzz")), ["findings", "rounds.jsonl"]);
        let file = "splash_parse.panic.platform_script_tests_fuzz.rs_128.txt";
        assert_eq!(names(&home.join("fuzz/findings")), [file], "one file per signature, its name made safe");
        let kept = std::fs::read_to_string(home.join("fuzz/findings").join(file)).unwrap();
        assert!(kept.contains(" seed=0x1 ") && kept.ends_with(" hex=00\n") && kept.lines().count() == 1, "the first line seen for a name is the one kept: {kept}");
        let rows: Vec<String> = std::fs::read_to_string(home.join("fuzz/rounds.jsonl")).unwrap().lines().map(|l| {
            let v = makepad_strict_json::parse(l.as_bytes()).unwrap();
            ["day", "commit", "arch", "target", "seed", "job", "exit", "execs", "edges", "signatures"].map(|k| v.get(k).map(Value::to_json).unwrap_or_default()).join(" ")
        }).collect();
        assert_eq!(rows, [
            r#"20422 "abc" "x86_64" "splash_parse" 20422004 "J1" "3" 162587 16494 ["panic platform/script/tests/fuzz.rs:128"]"#,
            r#"20422 "abc" "x86_64" "script_natives" 20422005 "J1" "0" 242799 9694 []"#,
            r#"20423 "abd" "x86_64" "splash_parse" 20423004 "J2" "3" 162587 16494 ["panic platform/script/tests/fuzz.rs:128"]"#,
            r#"20423 "abd" "x86_64" "script_natives" 20423005 "J2" "0" 242799 9694 []"#,
        ], "a row per target per round, each target with its own seed");
        let _ = std::fs::remove_dir_all(&home);
    }
}

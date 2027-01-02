//! `devhub ci`: independent regression and sweep runs, each planned from its pair's tree. One worker
//! per CI box (every box but a user's, unless its lease.conf says `slots.ci = 0`) pulls shards
//! longest first, behind lane work.
//! Smoke boots use the separate CI tree;
//! sweep shards use their own lease kinds at background priority, with the background cap and
//! preemption. A sweep never holds the gate's run slot or takes priority over lane work.
//! After each regression run the sweep's slot takes the tests of the crates whose own files changed
//! ([`own_tests_after`]): a sweep's terms, on the Linux CI box, never gating a push.
//!
//! The shards (everything under the JIT, `makepad check|test|run`, except where it cannot be yet):
//! - `jit:<n>`: `makepad check` of the workspace members, in groups (Linux); `mjit:<n>` the apps'
//!   macOS check (a Mac), `wjit:<n>` their Windows check (the Windows CI box);
//! - `test:<pkg>:<target>`: one test binary of the platform, draw and widgets crates (`makepad test
//!   <pkg> --lib|--test <t>`);
//! - `wtest:<pkg>:<target>`: a rotating third of them natively on Windows (the Windows CI box);
//! - `check:<target>`: cargo's `check --release --target` of every app the scripts check there:
//!   the cross targets the JIT does not build (Apple-SDK targets on a Mac, the rest on Linux);
//! - `slice:<app>`: a licensed commercial slice, cut, linted and checked (`ci-leg slice`);
//! - `smoke:<dir>`: one app's `ci.splash` (launch hidden, drive it, grab, the vision judge on the AI
//!   fleet: `ci-leg smoke`) on any box that shows windows; a rotating third of them on a Mac, a third on Windows.
//!
//! What is checked where comes from the tree: the apps (`apps/<x>/Cargo.toml`), their
//! `ci.splash` (`ci.check_targets({packages, targets})`), the workspace members, the commercial
//! `slices.json`. The run's state is [`crate::state::Ci`]; [`ci`] runs it for the CI bucket.
//!
//! A master restart resumes both slots: each follows its steps on the leases that came back,
//! from the logs of its own run. Later pairs read passes from each crate's committed `ci.toml`;
//! the master holds only run state.
//!
//! A shard that fails asks a second box of that OS before it counts as failed: one bad box (its
//! toolchain, its cache) must not fail every shard it pulls. A pass there is a pass, reported loudly
//! with the first box and its error, and a box that [`BOX_OUT`] shards passed elsewhere after
//! failing on it pulls nothing more in this run.

use super::leg::{Held, Spec};
use super::verify::Verdict;
use super::{stamp, Ctx};
use crate::lease::Kind;
use crate::proto::{wall_ms, Sev};
use crate::state::{Ci, CiRun, CiShard, CiSpan, Pair, Store, NO_VERDICT};
use makepad_strict_json::{obj, s, Value};
use makepad_toml_parser::{parse_toml, Toml};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Verify's priority: the lowest; landings and lanes go first (and background work holds back
/// while lane work waits).
pub const PRIO: i32 = super::verify::PRIO;
/// The lane and agent the shards' leases are under.
const LANE: &str = crate::lease::sched::CI_LANE;
const AGENT: &str = "devhub-ci";
/// Sweeps stay background work.
const SWEEP_AGENT: &str = "devhub-ci-sweep";
/// A shard whose lease is not granted within this goes back to the pool (another box takes it). Long
/// enough to keep its place in a busy box's queue: lanes come and go in minutes.
const QUEUE_WAIT: Duration = Duration::from_secs(300);
/// A step's exit code for "this box cannot run me" (EX_TEMPFAIL): the shard goes to another box.
pub const UNFIT: i32 = 75;
/// A shard lost this often on one box goes to another (or ends incomplete).
const LOST_TRIES: u32 = 2;
/// A box that failed this many shards which passed on another box is out of the run.
const BOX_OUT: usize = 3;
/// A waiting shard's summary while its lease is asked for.
const QUEUED: &str = "queued on ";
/// A box that did not grant a lease waits this long before asking again.
const BACKOFF: Duration = Duration::from_secs(15);
/// After a master starts, this long for its nodes to be heard: until then no box is known to be gone.
const HEAR: Duration = Duration::from_secs(120);
/// A shard with no box of its kind here waits this long for one to come back, once nothing else is
/// left to run (a box updating or restarting is back in minutes).
const NO_BOX_WAIT: Duration = Duration::from_secs(15 * 60);
/// A run with no shard progress this long reports what its asks wait for.
const STALLED: Duration = Duration::from_secs(30 * 60);

/// The summary of a shard given the overdue verdict while its step still runs ([`overdue_secs`]):
/// its real end replaces it.
const OVERDUE: &str = "overdue: ";

/// Whether shard `s` still runs past its overdue verdict (its lease holds its box).
fn runs_overdue(s: &CiShard) -> bool {
    s.state == "fail" && s.summary.starts_with(OVERDUE) && !s.lease.is_empty()
}

#[cfg(test)]
pub(crate) fn active_shards_for_stop(store: &Store, live: &dyn Fn(&str) -> Option<String>) -> Vec<crate::bucket::CiActiveShard> {
    let candidates = store.read(|d| {
        let mut seen = BTreeSet::new();
        let mut candidates = Vec::new();
        let current = d.ci.slot(false).iter().map(|r| (r, true));
        for (run, current) in current.chain(d.ci.runs.iter().rev().take(8).map(|r| (r, false))) {
            for s in &run.shards {
                let overdue = runs_overdue(s);
                if (overdue || (current && s.state == "run")) && seen.insert((&s.id, &s.lease)) {
                    candidates.push((s.id.clone(), s.lease.clone(), overdue));
                }
            }
        }
        candidates
    });
    candidates.into_iter().filter_map(|(id, lease, overdue)| {
        let node = live(&lease)?;
        Some(crate::bucket::CiActiveShard { id: id.into(), lease: lease.into(), node, overdue })
    }).collect()
}

/// A run no shard of which ended for [`STALLED`]: what runs (an overdue one too: it holds its box)
/// and what the waiting ones wait for.
fn stall_line(pair: &str, state: &[CiShard], ended: usize) -> String {
    let running: Vec<String> = state.iter().filter(|s| s.state == "run" || runs_overdue(s)).map(|s| {
        let past = if runs_overdue(s) { ", past its overdue verdict" } else { "" };
        format!("{} on {} ({}{past})", s.id, s.node, s.lease)
    }).take(4).collect();
    let mut why: Vec<&str> = state.iter().filter(|s| s.state == "wait" && !s.summary.is_empty()).map(|s| s.summary.as_str()).collect();
    why.sort_unstable();
    why.dedup();
    let waiting = state.iter().filter(|s| s.state == "wait").count();
    format!("ci {pair}: no shard ended in {} min ({ended} of {} ended): running {}; {waiting} waiting: {}", STALLED.as_secs() / 60, state.len(), running.join(", "), why[..why.len().min(3)].join("; "))
}

/// For the check-in (`lane quiet`) and `devhub bucket`: the CI shards still running past their
/// overdue verdict while their lease lives (`live`), each with its lease, box and time. The run
/// goes on without such a shard, but it holds its box: a Windows smoke's `powershell` step,
/// measured 255 s, ran 7 h on the one Windows box while five Windows shards waited behind it, and
/// the run's stall lines said "running" with nothing named (L1460002, 11-20).
pub fn overdue_running(ci: &crate::state::Ci, now_ms: u64, live: &dyn Fn(&str) -> bool) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let runs = ci.run.iter().chain(ci.sweep_run.iter()).chain(ci.runs.iter().rev().take(8));
    let mut out = Vec::new();
    for r in runs {
        for s in r.shards.iter().filter(|s| runs_overdue(s) && live(&s.lease)) {
            if !seen.insert((r.id.clone(), s.id.clone())) { continue; }
            let waiting = r.shards.iter().filter(|w| w.state == "wait").count();
            let busy = now_ms.saturating_sub(s.granted_ms) / 60_000;
            out.push(format!("ci run {} `{}` ({} on {}): busy {busy} min, {}; the run went on without it, {waiting} of its shards still wait; nothing stops it: main or its owner decides (`devhub cancel {}`)",
                r.pair.short(), s.id, s.lease, s.node, &s.summary[OVERDUE.len()..], s.lease));
        }
    }
    out
}

/// A test binary that takes longer than this on Linux stays off the one Windows box.
const WINDOWS_TEST_MAX: f64 = 300.0;

/// The apps the CI box skipped (its ci.toml `skip_apps`): not apps, or not launchable alone.
pub const SKIP_APPS: &[&str] = &["source-library", "mixer", "mail", "wm-all", "wm-dyn", "asset-server", "flow-server", "ai-hub"];
/// The platform's own crates: their tests run in every CI run.
pub const TEST_DIRS: &[&str] = &["platform", "draw", "widgets", "tools/ci_leg", "libs/remote", "libs/devhub", "libs/ai/services"];
/// The default smoke script of an app without its own.
pub const DEFAULT_SCRIPT: &str = "tools/ci_leg/default.ci.splash";
pub const COMMERCIAL: &str = "apps/commercial";

/// How a target is checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Build {
    Bin,
    /// the lib only (`--lib`): web and Android build an app as a library
    Lib,
    /// tier 3: nightly with `-Z build-std=std`
    Std,
}

/// The target matrix (mirrored from cargo_makepad): target, how it is checked, its platform (the
/// word a package's `[package.metadata.makepad] platforms` uses).
pub const TARGETS: [(&str, Build, &str); 15] = [
    ("aarch64-apple-darwin", Build::Bin, "desktop"),
    ("x86_64-pc-windows-msvc", Build::Bin, "desktop"),
    ("x86_64-unknown-linux-gnu", Build::Bin, "desktop"),
    ("wasm32-unknown-unknown", Build::Lib, "web"),
    ("aarch64-linux-android", Build::Lib, "mobile"),
    ("aarch64-apple-ios", Build::Bin, "mobile"),
    ("x86_64-linux-android", Build::Lib, "mobile"),
    ("aarch64-apple-tvos", Build::Std, "mobile"),
    ("aarch64-apple-tvos-sim", Build::Std, "mobile"),
    ("i686-linux-android", Build::Lib, "mobile"),
    ("aarch64-apple-ios-sim", Build::Bin, "mobile"),
    ("x86_64-apple-ios", Build::Bin, "mobile"),
    ("x86_64-apple-tvos", Build::Std, "mobile"),
    ("x86_64-apple-darwin", Build::Bin, "desktop"),
    ("x86_64-pc-windows-gnu", Build::Bin, "desktop"),
];

/// The targets the JIT checks natively on a box of that OS (`makepad check` there) instead of
/// cargo: (target, os).
pub const JIT_TARGETS: [(&str, Os); 3] = [("x86_64-unknown-linux-gnu", Os::Linux), ("aarch64-apple-darwin", Os::Macos), ("x86_64-pc-windows-msvc", Os::Windows)];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Os {
    Any,
    Linux,
    Macos,
    Windows,
}

impl Os {
    pub fn as_str(self) -> &'static str {
        match self {
            Os::Any => "any",
            Os::Linux => "linux",
            Os::Macos => "macos",
            Os::Windows => "windows",
        }
    }

    pub fn of(caps_os: &str) -> Os {
        match caps_os.to_ascii_lowercase().as_str() {
            "linux" => Os::Linux,
            "macos" | "darwin" => Os::Macos,
            "windows" => Os::Windows,
            _ => Os::Any,
        }
    }

    /// The OS whose shards a box takes: a MakepadOS box runs them in its Linux guest, whose
    /// toolchain is compared with the Linux boxes'.
    fn runner(c: &crate::lease::Caps) -> Os {
        if c.os.eq_ignore_ascii_case("makepados") && crate::lease::sched::linux_vm(c) {
            Os::Linux
        } else { Os::of(&c.os) }
    }
}

// ---------------------------------------------------------------- the tree of a pair

/// The files of a pair's tree (makepad `work` with commercial `main` at `apps/commercial`), read
/// from git objects: no checkout moves.
pub struct Tree {
    /// the pair the tree is (`<work>,<main>`; empty for an in-memory tree): digests of a pair's
    /// tree never change, so they are kept by it for the process's life
    id: String,
    pub files: Vec<String>,
    blobs: BTreeMap<String, String>,
    read: Box<dyn Fn(&str) -> Option<String> + Send + Sync>,
    cache: Mutex<BTreeMap<String, Option<String>>>,
}

impl Tree {
    pub fn blob(&self, path: &str) -> Option<&str> {
        self.blobs.get(path).map(String::as_str)
    }

    pub fn read(&self, path: &str) -> Option<String> {
        if let Some(text) = self.cache.lock().unwrap().get(path) { return text.clone(); }
        let text = (self.read)(path);
        self.cache.lock().unwrap().insert(path.into(), text.clone());
        text
    }

    pub fn has(&self, path: &str) -> bool {
        self.files.binary_search_by(|f| f.as_str().cmp(path)).is_ok()
    }

    /// An in-memory tree (tests).
    pub fn mem(files: Vec<(&str, &str)>) -> Tree {
        let map: BTreeMap<String, String> = files.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect();
        let names: Vec<String> = map.keys().cloned().collect();
        Tree { id: String::new(), cache: Mutex::new(BTreeMap::new()), blobs: map.iter().map(|(p, t)| (p.clone(), hex_digest(t.as_bytes()))).collect(), files: names, read: Box::new(move |p| map.get(p).cloned()) }
    }

    /// The tree of `pair` in `repo` (and `repo/apps/commercial`), read in process (gitread).
    pub fn at(repo: &Path, pair: &Pair) -> Result<Tree, String> {
        let pin = crate::lease::Pin::at(&pair.work);
        let own = |name: &str| Some(repo.join(crate::nested::dir(name))).filter(|d| d.join(".git").exists());
        Tree::read_at(repo, &if pair.main.is_empty() { pin } else { pin.with(crate::state::PAIRED, &pair.main) }, &own)
    }

    /// The tree of `pin` in `repo`: makepad's, and each nested repository's it names, read where
    /// it is checked out ([`crate::nested::checkout`]: a lane's worktree lacks Source Library, the
    /// user's checkout holds it). One checked out nowhere is left out.
    pub fn at_pin(repo: &Path, pin: &crate::lease::Pin) -> Result<Tree, String> {
        Tree::read_at(repo, pin, &|name| crate::nested::checkout(repo, name))
    }

    /// The tree of `pin`, each nested repository's read in `dir_of(name)` (None: left out).
    fn read_at(repo: &Path, pin: &crate::lease::Pin, dir_of: &dyn Fn(&str) -> Option<PathBuf>) -> Result<Tree, String> {
        let mut blobs = crate::gitread::files_at(repo, &pin.makepad)?;
        let mut readers = Vec::new();
        for (name, sha) in &pin.nested {
            let Some(dir) = dir_of(name) else { continue };
            let prefix = crate::nested::prefix(name);
            blobs.extend(crate::gitread::files_at(&dir, sha)?.into_iter().map(|(p, h)| (format!("{prefix}{p}"), h)));
            readers.push((prefix, crate::gitread::blob_reader(&dir)));
        }
        let files = blobs.keys().cloned().collect();
        let oids = blobs.clone();
        let main_blobs = crate::gitread::blob_reader(repo);
        // the pair's id as before; the other nested repositories after it
        let paired = pin.nested.get(crate::state::PAIRED).map_or("", String::as_str);
        let id = pin.nested.iter().filter(|(n, _)| *n != crate::state::PAIRED).fold(format!("{},{paired}", pin.makepad), |id, (n, sha)| format!("{id},{n}={sha}"));
        Ok(Tree {
            id,
            cache: Mutex::new(BTreeMap::new()),
            files,
            blobs,
            read: Box::new(move |p| {
                let read = match readers.iter().find(|(prefix, _)| p.starts_with(prefix.as_str())) {
                    Some((_, read)) => read.as_ref(),
                    None => main_blobs.as_ref(),
                }?;
                read(oids.get(p)?).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
            }),
        })
    }
}

// ---------------------------------------------------------------- discovery

/// A crate of the tree: its package, binaries and whether it has a lib.
#[derive(Clone, Debug, PartialEq)]
pub struct Krate {
    pub package: String,
    pub dir: String,
    pub bins: Vec<String>,
    pub lib: bool,
    /// integration tests: `tests/*.rs` and `[[test]]` names
    pub tests: Vec<String>,
    /// the features a `[[bin]]` or `[[test]]` target requires (`required-features`), by
    /// `bin:<name>` / `test:<name>`: selecting it without them is an error, not a skip
    pub required: BTreeMap<String, Vec<String>>,
    /// why its tests run in the lane's tree, never a JIT overlay: its
    /// `[package.metadata.makepad] test-tree` (an overlay's root is one only the JIT reads)
    pub test_tree: Option<String>,
    /// the test targets that run under cargo, never the JIT, each with why: its
    /// `[package.metadata.makepad.native-tests]` (`lib`, `bin:<name>`, `test:<name>`); the tests
    /// bucket gives each a unit of its own and `devhub test` routes a run of one to cargo
    pub native_tests: BTreeMap<String, String>,
    /// the test targets that play to the audio output device, each with why: its
    /// `[package.metadata.makepad.audio-tests]` (`lib`, `bin:<name>`, `test:<name>`); `devhub
    /// test` runs one on a box whose audio output runs (`audio=1`)
    pub audio_tests: BTreeMap<String, String>,
    /// the platforms it was checked on, each with the targets that do not build or pass there and
    /// why: its `[package.metadata.makepad.platform-gaps]` (`windows = { "test:modules" = ".." }`;
    /// `build` for the whole package, `{}` for none). Only plain cargo work of a package checked
    /// on Windows, selecting none of its gaps, goes to a Windows box ([`crate::lease::native::on_windows`]).
    pub platform_gaps: BTreeMap<String, BTreeMap<String, String>>,
    /// its lib target's crate name (`[lib] name`, else the package's with `_` for `-`): what its
    /// unit tests' binary is called
    pub lib_name: String,
    /// the test targets a Windows box runs after the landings that reach them (the windows-tests
    /// bucket): its `[package.metadata.makepad.windows-tests]`, by target (`lib`, `test:<name>`)
    pub windows_tests: BTreeMap<String, WindowsTests>,
    /// Campaigns in `[package.metadata.makepad.fuzz]`, keyed by Cargo test target.
    pub fuzz: BTreeMap<String, FuzzTargets>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FuzzTargets {
    pub targets: Vec<String>,
    pub minutes: u32,
    /// `ram-gb`: what its sanitizer build takes, where that is more than a job's default
    pub ram_gb: Option<u32>,
    pub arches: Vec<String>,
}

impl Default for FuzzTargets {
    fn default() -> Self {
        Self { targets: Vec::new(), minutes: 30, ram_gb: None, arches: Vec::new() }
    }
}

impl FuzzTargets {
    pub(super) fn declarations(doc: &makepad_toml_parser::TomlDocument) -> BTreeMap<String, Self> {
        doc.get_path(&["package", "metadata", "makepad", "fuzz"]).and_then(Toml::as_table)
            .into_iter().flatten()
            .filter_map(|(key, decl)| Some((key.clone(), Self::parse(decl)?))).collect()
    }

    fn parse(decl: &Toml) -> Option<Self> {
        let table = decl.as_table()?;
        let strings = |key: &str| -> Vec<String> {
            table.get(key).and_then(Toml::as_array).unwrap_or_default().iter()
                .filter_map(Toml::as_str).filter(|s| !s.is_empty()).map(str::to_owned).collect()
        };
        let targets = strings("targets");
        let count = |value: &Toml| {
            value.as_num().filter(|n| n.fract() == 0.0 && (1.0..=f64::from(u32::MAX)).contains(n)).map(|n| n as u32)
        };
        let minutes = match table.get("minutes") {
            None => Self::default().minutes,
            Some(value) => count(value)?,
        };
        let ram_gb = match table.get("ram-gb") {
            None => None,
            Some(value) => Some(count(value)?),
        };
        if targets.is_empty() { return None; }
        Some(Self { targets, minutes, ram_gb, arches: strings("arches") })
    }
}

/// A test target the windows-tests bucket runs: `"lib" = "<why>"`, or `"lib" = { why = "..",
/// known = "<the queue item that fixes them>", skip = ["<test>", ..] }` for one with known reds
/// there, which it leaves out by their exact names until that item lands their fixes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowsTests {
    pub why: String,
    pub known: String,
    pub skip: Vec<String>,
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

fn join(dir: &str, rel: &str) -> String {
    if dir.is_empty() {
        rel.to_string()
    } else {
        format!("{dir}/{rel}")
    }
}

/// The crate a `Cargo.toml` declares (None: no `[package]`, or one with a workspace of its own).
pub fn krate(tree: &Tree, manifest: &str) -> Option<Krate> {
    let doc = parse_toml(&tree.read(manifest)?).ok()?;
    let package = doc.get_path(&["package", "name"])?.as_str()?.to_string();
    let dir = dir_of(manifest).to_string();
    let mut bins: Vec<String> = doc
        .root
        .get("bin")
        .and_then(Toml::as_array_of_tables)
        .unwrap_or(&[])
        .iter()
        .map(|t| t.get("name").and_then(Toml::as_str).unwrap_or(&package).to_string())
        .collect();
    if bins.is_empty() && tree.has(&join(&dir, "src/main.rs")) {
        bins.push(package.clone());
    }
    let lib = doc.root.get("lib").is_some() || tree.has(&join(&dir, "src/lib.rs"));
    let mut tests: BTreeSet<String> = doc
        .root
        .get("test")
        .and_then(Toml::as_array_of_tables)
        .unwrap_or(&[])
        .iter()
        .filter_map(|t| t.get("name").and_then(Toml::as_str).map(str::to_string))
        .collect();
    let prefix = join(&dir, "tests/");
    for f in &tree.files {
        if let Some(name) = f.strip_prefix(&prefix).and_then(|r| r.strip_suffix(".rs")) {
            if !name.contains('/') {
                tests.insert(name.to_string());
            }
        }
    }
    let mut required = BTreeMap::new();
    for (kind, default) in [("bin", Some(package.as_str())), ("test", None)] {
        for t in doc.root.get(kind).and_then(Toml::as_array_of_tables).unwrap_or(&[]) {
            let Some(name) = t.get("name").and_then(Toml::as_str).or(default) else { continue };
            let features: Vec<String> = t.get("required-features").and_then(Toml::as_array).unwrap_or(&[]).iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
            if !features.is_empty() {
                required.insert(format!("{kind}:{name}"), features);
            }
        }
    }
    let test_tree = test_tree_reason(&doc);
    let native_tests = doc.get_path(&["package", "metadata", "makepad", "native-tests"]).and_then(Toml::as_table)
        .map(|t| t.iter().filter_map(|(target, why)| Some((target.clone(), why.as_str()?.to_string()))).collect()).unwrap_or_default();
    let audio_tests = doc.get_path(&["package", "metadata", "makepad", "audio-tests"]).and_then(Toml::as_table)
        .map(|t| t.iter().filter_map(|(target, why)| Some((target.clone(), why.as_str()?.to_string()))).collect()).unwrap_or_default();
    let platform_gaps = doc.get_path(&["package", "metadata", "makepad", "platform-gaps"]).and_then(Toml::as_table)
        .map(|t| t.iter().filter_map(|(os, gaps)| Some((os.clone(), gaps.as_table()?.iter().filter_map(|(target, why)| Some((target.clone(), why.as_str()?.to_string()))).collect()))).collect()).unwrap_or_default();
    let lib_name = doc.get_path(&["lib", "name"]).and_then(Toml::as_str).map_or_else(|| package.replace('-', "_"), str::to_string);
    let windows_tests = doc.get_path(&["package", "metadata", "makepad", "windows-tests"]).and_then(Toml::as_table)
        .map(|t| t.iter().filter_map(|(target, decl)| {
            let tests = match decl.as_table() {
                Some(d) => WindowsTests {
                    why: d.get("why").and_then(Toml::as_str).unwrap_or_default().to_string(),
                    known: d.get("known").and_then(Toml::as_str).unwrap_or_default().to_string(),
                    skip: d.get("skip").and_then(Toml::as_array).unwrap_or(&[]).iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
                },
                None => WindowsTests { why: decl.as_str()?.to_string(), ..Default::default() },
            };
            Some((target.clone(), tests))
        }).collect()).unwrap_or_default();
    let fuzz = FuzzTargets::declarations(&doc);
    Some(Krate { package, dir, bins, lib, tests: tests.into_iter().collect(), required, test_tree, native_tests, audio_tests, platform_gaps, lib_name, windows_tests, fuzz })
}

fn skipped(package: &str, dir: &str) -> bool {
    let short = dir.rsplit('/').next().unwrap_or(dir);
    SKIP_APPS.iter().any(|s| *s == package || *s == short || Some(*s) == package.strip_prefix("makepad-") || *s == dir)
}

/// Every package in the tree; a duplicate name keeps the shorter directory.
pub fn package_dirs(tree: &Tree) -> BTreeMap<String, String> {
    package_dirs_of(&manifests(tree))
}

fn test_tree_reason(doc: &makepad_toml_parser::TomlDocument) -> Option<String> {
    doc.get_path(&["package", "metadata", "makepad", "test-tree"]).and_then(Toml::as_str).map(str::to_string)
}

/// Read placement metadata once per pin, using the same package as `krate`
/// without walking every tracked file for each package's targets.
pub(crate) fn test_tree_reasons(tree: &Tree) -> BTreeMap<String, String> {
    let docs = manifests(tree);
    package_dirs_of(&docs).into_iter().filter_map(|(name, dir)| {
        Some((name, test_tree_reason(docs.get(dir.as_str())?)?))
    }).collect()
}

pub(super) fn manifests(tree: &Tree) -> BTreeMap<&str, makepad_toml_parser::TomlDocument> {
    tree.files.iter().filter(|p| p.as_str() == "Cargo.toml" || p.ends_with("/Cargo.toml"))
        .filter_map(|path| Some((dir_of(path), parse_toml(&tree.read(path)?).ok()?))).collect()
}

pub(super) fn package_dirs_of(docs: &BTreeMap<&str, makepad_toml_parser::TomlDocument>) -> BTreeMap<String, String> {
    let mut dirs = BTreeMap::<String, String>::new();
    for (dir, doc) in docs {
        // (the name alone: `krate` walks every file of the tree per manifest)
        let Some(name) = doc.get_path(&["package", "name"]).and_then(Toml::as_str) else { continue };
        let d = (*dir).to_string();
        let dir = dirs.entry(name.to_string()).or_insert_with(|| d.clone());
        if d.len() < dir.len() { *dir = d; }
    }
    dirs
}

/// The workspace members (root `Cargo.toml` `workspace.members`, globs with `*` segments, minus
/// `workspace.exclude`) that are packages in the tree.
pub fn members(tree: &Tree) -> Vec<Krate> {
    let Some(doc) = tree.read("Cargo.toml").and_then(|t| parse_toml(&t).ok()) else { return Vec::new() };
    member_dirs(tree, &doc).into_iter().filter_map(|d| krate(tree, &join(&d, "Cargo.toml"))).collect()
}

fn member_dirs(tree: &Tree, doc: &makepad_toml_parser::TomlDocument) -> BTreeSet<String> {
    let list = |k: &str| -> Vec<String> {
        doc.get_path(&["workspace", k]).and_then(Toml::as_array).unwrap_or(&[]).iter().filter_map(|v| v.as_str().map(str::to_string)).collect()
    };
    let (patterns, exclude) = (list("members"), list("exclude"));
    let manifests: Vec<&String> = tree.files.iter().filter(|f| f.ends_with("/Cargo.toml")).collect();
    let mut dirs = BTreeSet::new();
    for p in patterns.iter().filter(|p| !p.contains("..")) {
        let segs: Vec<&str> = p.trim_end_matches('/').split('/').collect();
        for m in &manifests {
            let d = dir_of(m);
            let ds: Vec<&str> = d.split('/').collect();
            if ds.len() == segs.len() && ds.iter().zip(&segs).all(|(a, b)| *b == "*" || a == b) {
                dirs.insert(d.to_string());
            }
        }
    }
    dirs.into_iter()
        .filter(|d| !exclude.iter().any(|e| d == e || d.starts_with(&format!("{e}/"))))
        .collect()
}

/// The names of [`workspace_crates`]: what cargo builds in the root workspace, the commercial
/// crates its members reach by path included.
fn workspace_packages(tree: &Tree, docs: &BTreeMap<&str, makepad_toml_parser::TomlDocument>) -> BTreeSet<String> {
    workspace_dirs(tree).into_iter()
        .filter_map(|dir| docs.get(dir.as_str())?.get_path(&["package", "name"])?.as_str().map(str::to_string)).collect()
}

/// The names of [`workspace_crates`], each manifest read once.
pub fn workspace_names(tree: &Tree) -> BTreeSet<String> {
    workspace_packages(tree, &manifests(tree))
}

/// Every crate cargo builds in the workspace: the members and, as cargo takes them, the path
/// dependencies they reach (the commercial apps come in so, through `apps/commercial`'s
/// `cfg(any())` dependencies), minus `workspace.exclude` and crates with a workspace of their own.
pub fn workspace_crates(tree: &Tree) -> Vec<Krate> {
    let mut out: Vec<Krate> = workspace_dirs(tree).iter().filter_map(|d| krate(tree, &join(d, "Cargo.toml"))).collect();
    out.sort_by(|a, b| a.package.cmp(&b.package));
    out.dedup_by(|a, b| a.package == b.package);
    out
}

/// The dirs of [`workspace_crates`], without reading each crate's files.
fn workspace_dirs(tree: &Tree) -> Vec<String> {
    let Some(doc) = tree.read("Cargo.toml").and_then(|t| parse_toml(&t).ok()) else { return Vec::new() };
    let exclude: Vec<String> = doc.get_path(&["workspace", "exclude"]).and_then(Toml::as_array).unwrap_or(&[]).iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
    let excluded = |d: &str| exclude.iter().any(|e| d == e || d.starts_with(&format!("{e}/")));
    let mut todo: Vec<String> = member_dirs(tree, &doc).into_iter().collect();
    // `apps/*/src/..`: the dirs of the matches' parents
    for p in doc.get_path(&["workspace", "members"]).and_then(Toml::as_array).unwrap_or(&[]).iter().filter_map(|v| v.as_str()).filter(|p| p.ends_with("/src/..")) {
        let segs: Vec<&str> = p.trim_end_matches("/src/..").split('/').collect();
        for m in tree.files.iter().filter(|f| f.ends_with("/Cargo.toml")) {
            let d = dir_of(m);
            let ds: Vec<&str> = d.split('/').collect();
            if ds.len() == segs.len() && ds.iter().zip(&segs).all(|(a, b)| *b == "*" || a == b) && tree.files.iter().any(|f| f.starts_with(&format!("{d}/src/"))) {
                todo.push(d.to_string());
            }
        }
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    while let Some(dir) = todo.pop() {
        if !seen.insert(dir.clone()) || excluded(&dir) {
            continue;
        }
        let manifest = join(&dir, "Cargo.toml");
        let Some(doc) = tree.read(&manifest).and_then(|t| parse_toml(&t).ok()) else { continue };
        if dir != "" && doc.root.get("workspace").is_some() {
            continue;
        }
        todo.extend(path_deps_of(tree, &dir, &doc));
        if doc.get_path(&["package", "name"]).is_some() {
            out.push(dir);
        }
    }
    out
}

/// The script that checks one cross target under cargo.
const XCHECK: &str = "tools/run/fixture/ci_xcheck.sh";

/// The dirs of a crate's path dependencies (every kind, every target) that are crates of the tree.
pub(crate) fn path_deps(tree: &Tree, dir: &str) -> Vec<String> {
    tree.read(&join(dir, "Cargo.toml")).and_then(|t| parse_toml(&t).ok()).map_or(Vec::new(), |doc| path_deps_of(tree, dir, &doc))
}

const DEP_KINDS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

/// What a source file names when its check may differ between 64-bit Linux hosts: its arch, C's
/// types (`c_char` is signed on x86-64 alone), or source that is no module.
const HOST_WORDS: [&str; 14] = ["target_arch", "target_feature", "target_pointer_width", "target_has_atomic", "target_abi", "asm!", "arch::",
    "simd", "c_char", "ffi::", "CStr", "os::raw", "libc", "include!"];

/// Whether the source file `path` names nothing of its host, nor does a file its `#[path]` modules
/// take from anywhere in the tree (one the tree lacks at that path is a no).
fn neutral_source(tree: &Tree, path: &str, seen: &mut BTreeSet<String>) -> bool {
    if !seen.insert(path.to_string()) { return true; }
    let Some(text) = tree.read(path) else { return false };
    let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
    !HOST_WORDS.iter().any(|w| text.contains(w)) && text.split("#[path").skip(1).all(|rest| {
        rest.split(']').next().and_then(|attr| attr.split('"').nth(1)).is_some_and(|at| neutral_source(tree, &normalize(&join(dir, at)), seen))
    })
}

/// Whether a `cargo check` of `packages` says the same on any 64-bit Linux host. It reads the
/// packages and every path dependency (dev and build ones too), and a doubt is a no: a build script,
/// a `[target]` table, a dependency from outside the tree, a file of C or assembly, or a word of
/// [`HOST_WORDS`], even in a comment.
pub(crate) fn host_neutral(tree: &Tree, packages: &[String]) -> bool {
    let dirs = package_dirs(tree);
    let Some(mut todo) = packages.iter().map(|p| dirs.get(p).filter(|d| !d.is_empty()).cloned()).collect::<Option<Vec<_>>>() else { return false };
    let (mut seen, mut sources) = (BTreeSet::new(), BTreeSet::new());
    while let Some(dir) = todo.pop() {
        if !seen.insert(dir.clone()) { continue; }
        let Some(doc) = tree.read(&join(&dir, "Cargo.toml")).and_then(|t| parse_toml(&t).ok()) else { return false };
        let named: usize = DEP_KINDS.iter().filter_map(|k| doc.root.get(*k)?.as_table()).map(|t| t.len()).sum();
        let deps = path_deps_of(tree, &dir, &doc);
        if doc.root.contains_key("target") || doc.get_path(&["package", "build"]).is_some() || deps.len() != named { return false; }
        let prefix = format!("{dir}/");
        for f in tree.files.iter().filter(|f| f.starts_with(&prefix)) {
            if f[prefix.len()..] == *"build.rs" || [".c", ".h", ".cc", ".cpp", ".s", ".S", ".asm"].iter().any(|e| f.ends_with(e)) { return false; }
            if f.ends_with(".rs") && !neutral_source(tree, f, &mut sources) { return false; }
        }
        todo.extend(deps);
    }
    !seen.is_empty()
}

fn path_deps_of(tree: &Tree, dir: &str, doc: &makepad_toml_parser::TomlDocument) -> Vec<String> {
    let kinds = DEP_KINDS;
    let mut tables: Vec<&Toml> = kinds.iter().filter_map(|k| doc.root.get(*k)).collect();
    if let Some(targets) = doc.root.get("target").and_then(Toml::as_table) {
        for t in targets.values().filter_map(Toml::as_table) {
            tables.extend(kinds.iter().filter_map(|k| t.get(*k)));
        }
    }
    let mut out = Vec::new();
    for deps in tables.into_iter().filter_map(Toml::as_table) {
        for dep in deps.values().filter_map(Toml::as_table) {
            if let Some(path) = dep.get("path").and_then(Toml::as_str) {
                let d = normalize(&join(dir, path));
                if tree.has(&join(&d, "Cargo.toml")) {
                    out.push(d);
                }
            }
        }
    }
    out
}

fn normalize(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out.join("/")
}

/// A smoke script: its file, the folder it is named after, and the app it launches by default.
#[derive(Clone, Debug, PartialEq)]
pub struct Script {
    pub path: String,
    pub dir: String,
    /// `package:binary:cwd` for the default script
    pub target: Option<String>,
}

/// The apps (a binary under `apps/<x>` or `apps/apps/<x>`) and the scripts: every `ci.splash` outside
/// hidden, `target` and `local` folders and outside skipped apps, then the default script for each
/// app without one.
pub fn discover(tree: &Tree) -> (Vec<Krate>, Vec<Script>) {
    let hidden = |p: &str| p.split('/').any(|s| s.starts_with('.') || s == "target" || s == "local" || s.starts_with("target-"));
    let mut apps = Vec::new();
    let mut skipped_dirs: Vec<String> = Vec::new();
    // Only the members package's direct app folders, never a separate workspace
    // beside them (for example the DSO boot image) or a nested tool like Code's CLI.
    let open: BTreeSet<_> = path_deps(tree, "apps/apps").into_iter().collect();
    for m in tree.files.iter().filter(|f| f.starts_with("apps/") && f.ends_with("/Cargo.toml")) {
        let dir = dir_of(m);
        let depth = dir.matches('/').count();
        if depth != 1 && !(depth == 2 && open.contains(dir)) {
            continue;
        }
        let Some(k) = krate(tree, m) else { continue };
        if skipped(&k.package, &k.dir) {
            skipped_dirs.push(k.dir.clone());
            continue;
        }
        if !k.bins.is_empty() {
            apps.push(k);
        }
    }
    let under_skipped = |p: &str| skipped_dirs.iter().any(|d| p.starts_with(&format!("{d}/")));
    let mut scripts = Vec::new();
    let mut covered = BTreeSet::new();
    for f in tree.files.iter().filter(|f| (f.ends_with("/ci.splash") || f.as_str() == "ci.splash") && !hidden(f) && !under_skipped(f)) {
        let dir = dir_of(f).to_string();
        covered.insert(dir.clone());
        scripts.push(Script { path: f.clone(), dir: if dir.is_empty() { ".".into() } else { dir }, target: None });
    }
    for a in &apps {
        // (a tree from before the script moved, a bisect's baseline, has no default to ask)
        if covered.contains(&a.dir) || !tree.has(DEFAULT_SCRIPT) {
            continue;
        }
        let bin = a.bins.iter().find(|b| !SKIP_APPS.iter().any(|s| s == b || Some(*s) == b.strip_prefix("makepad-"))).unwrap_or(&a.bins[0]);
        scripts.push(Script { path: DEFAULT_SCRIPT.into(), dir: a.dir.clone(), target: Some(format!("{}:{bin}:.", a.package)) });
    }
    scripts.sort_by(|a, b| a.dir.cmp(&b.dir));
    (apps, scripts)
}

/// The `ci.check_targets({packages: [...] targets: ci.host.targets | [...]})` calls of a script:
/// (packages, targets; None = every target). `ci.target.package` is `default_package`.
pub fn check_specs(text: &str, default_package: Option<&str>) -> Vec<(Vec<String>, Option<Vec<String>>)> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("ci.check_targets(") {
        rest = &rest[at + "ci.check_targets(".len()..];
        let call = &rest[..rest.find(')').unwrap_or(rest.len())];
        let list = |key: &str| -> Option<&str> {
            let at = call.find(key)? + key.len();
            let v = call[at..].trim_start();
            if v.starts_with('[') {
                Some(&v[1..v.find(']').unwrap_or(v.len())])
            } else {
                Some("")
            }
        };
        let strings = |body: &str| -> Vec<String> { body.split('"').skip(1).step_by(2).map(str::to_string).collect() };
        let packages: Vec<String> = match list("packages:") {
            Some(body) if body.contains("ci.target.package") => default_package.map(|p| vec![p.to_string()]).unwrap_or_default(),
            Some(body) => strings(body),
            None => Vec::new(),
        };
        let targets = match list("targets:") {
            Some(body) if !body.is_empty() => Some(strings(body)),
            _ => None,
        };
        if !packages.is_empty() {
            out.push((packages, targets));
        }
    }
    out
}

/// What packages say they are built for: `[package.metadata.makepad] platforms`. A package not
/// here is built for all of them, as is one whose list has a word that names no platform (a typo
/// must not drop its checks).
fn declared_platforms(tree: &Tree) -> BTreeMap<String, Vec<String>> {
    let declared = |manifest: &String| {
        let doc = parse_toml(&tree.read(manifest)?).ok()?;
        let list: Vec<String> = doc.get_path(&["package", "metadata", "makepad", "platforms"])?.as_array()?.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
        let known = list.iter().all(|word| TARGETS.iter().any(|(_, _, platform)| platform == word));
        known.then_some((doc.get_path(&["package", "name"])?.as_str()?.to_string(), list))
    };
    tree.files.iter().filter(|f| f.ends_with("/Cargo.toml")).filter_map(declared).collect()
}

/// target -> the packages checked there (from every script's `check_targets`), but for a package
/// not built for that target's platform.
pub fn matrix(tree: &Tree, scripts: &[Script]) -> BTreeMap<String, BTreeSet<String>> {
    let declared = declared_platforms(tree);
    let mut m: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for sc in scripts {
        let Some(text) = tree.read(&sc.path) else { continue };
        let default = sc.target.as_deref().and_then(|t| t.split(':').next());
        for (packages, targets) in check_specs(&text, default) {
            for (t, _, platform) in TARGETS {
                if targets.as_ref().is_none_or(|ts| ts.iter().any(|x| x == t)) {
                    let built = |p: &&String| declared.get(*p).is_none_or(|list| list.iter().any(|word| word == platform));
                    m.entry(t.to_string()).or_default().extend(packages.iter().filter(built).cloned());
                }
            }
        }
    }
    m
}

/// The licensed slices of the commercial repository (`slices.json`): (app, roots).
pub fn slices(tree: &Tree) -> Vec<(String, Vec<String>)> {
    let Some(text) = tree.read("apps/commercial/slices.json") else { return Vec::new() };
    let Ok(Value::Obj(apps)) = makepad_strict_json::parse(text.as_bytes()) else { return Vec::new() };
    apps.into_iter()
        .map(|(app, roots)| (app, roots.as_arr().unwrap_or(&[]).iter().filter_map(|r| r.as_str().map(str::to_string)).collect::<Vec<_>>()))
        .filter(|(_, r)| !r.is_empty())
        .collect()
}

// ---- dependents' feature sets

/// A dependent's requested features; `features` is sorted and deduplicated.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FeatureSet {
    pub default: bool,
    pub features: Vec<String>,
}

impl FeatureSet {
    pub fn flags(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.default { out.push("--no-default-features".into()); }
        if !self.features.is_empty() { out.extend(["--features".into(), self.features.join(",")]); }
        out
    }

    pub fn said(&self) -> String {
        let flags = self.flags();
        if flags.is_empty() { "default".into() } else { flags.join(" ") }
    }
}

/// Non-plain feature sets, each with its first dependent by package name (11-15). One read of
/// every manifest of the tree (measured on a Linux node: 0.27 s for the whole workspace, beside
/// 0.53 s for the tree itself); its one caller, a hand-in, reads it once per process, so nothing
/// keeps it.
pub fn dependent_feature_sets(tree: &Tree) -> BTreeMap<String, BTreeMap<FeatureSet, String>> {
    let docs = manifests(tree);
    let default = |dep: &makepad_toml_parser::TomlTable| dep.get("default-features").or_else(|| dep.get("default_features")).and_then(Toml::as_bool);
    let mut out = BTreeMap::<String, BTreeMap<FeatureSet, String>>::new();
    walk_dependencies(&docs, |dep| {
        if dep.dev { return; }
        let mut features: Vec<String> = [dep.base, dep.local].into_iter().flat_map(|d| d.get("features").and_then(Toml::as_array).unwrap_or(&[])).filter_map(|f| f.as_str().map(str::to_string)).collect();
        features.sort();
        features.dedup();
        // Inherited defaults can be enabled locally, but not disabled there.
        let set = FeatureSet { default: !dep.has_default || default(dep.base).unwrap_or(true) || default(dep.local) == Some(true), features };
        if set.default && set.features.is_empty() { return; }
        let first = out.entry(dep.package.to_string()).or_default().entry(set).or_insert_with(|| dep.dependent.to_string());
        if dep.dependent < first.as_str() { *first = dep.dependent.to_string(); }
    });
    out
}

struct ManifestDep<'a> {
    dependent: &'a str,
    package: &'a str,
    has_default: bool,
    dev: bool,
    /// under `[target.'cfg(any())']`, which never holds: the dependency makes its crate a member
    /// of the workspace and is never built, linked or feature-resolved through `dependent`
    never: bool,
    base: &'a makepad_toml_parser::TomlTable,
    local: &'a makepad_toml_parser::TomlTable,
}

/// Path edges of every kind and target, with nearest-workspace inheritance (11-15).
fn walk_dependencies(docs: &BTreeMap<&str, makepad_toml_parser::TomlDocument>, mut visit: impl FnMut(ManifestDep<'_>)) {
    let packages: BTreeMap<&str, (&str, bool)> = docs.iter().filter_map(|(dir, doc)| Some((*dir, (doc.get_path(&["package", "name"])?.as_str()?, doc.get_path(&["features", "default"]).is_some())))).collect();
    for (dir, doc) in docs {
        let Some((dependent, _)) = packages.get(dir) else { continue };
        let mut ancestor = *dir;
        let workspace = loop {
            if let Some(ws) = docs.get(ancestor).and_then(|d| d.root.get("workspace")).and_then(Toml::as_table) { break Some((ancestor, ws)); }
            if ancestor.is_empty() { break None; }
            ancestor = dir_of(ancestor);
        };
        let kinds = ["dependencies", "build-dependencies", "dev-dependencies"];
        let mut tables: Vec<(&str, &Toml, bool)> = kinds.iter().filter_map(|k| Some((*k, doc.root.get(*k)?, false))).collect();
        if let Some(targets) = doc.root.get("target").and_then(Toml::as_table) {
            for (spec, target) in targets.iter().filter_map(|(spec, t)| Some((spec, t.as_table()?))) {
                let never = spec.split_whitespace().collect::<String>() == "cfg(any())";
                tables.extend(kinds.iter().filter_map(|k| Some((*k, target.get(*k)?, never))));
            }
        }
        for (kind, deps, never) in tables.into_iter().filter_map(|(kind, table, never)| Some((kind, table.as_table()?, never))) {
            for (name, entry) in deps {
                let Some(dep) = entry.as_table() else { continue };
                let (base_dir, base) = if dep.get("path").and_then(Toml::as_str).is_some() {
                    (*dir, dep)
                } else if dep.get("workspace").and_then(Toml::as_bool) == Some(true) {
                    let Some((ws_dir, ws)) = workspace else { continue };
                    let Some(base) = ws.get("dependencies").and_then(Toml::as_table).and_then(|deps| deps.get(name)).and_then(Toml::as_table) else { continue };
                    (ws_dir, base)
                } else {
                    continue;
                };
                let Some(path) = base.get("path").and_then(Toml::as_str).and_then(|p| feature_dep_dir(base_dir, p)) else { continue };
                let Some((package, has_default)) = packages.get(path.as_str()) else { continue };
                if package == dependent { continue; }
                visit(ManifestDep { dependent, package, has_default: *has_default, dev: kind == "dev-dependencies", never, base, local: dep });
            }
        }
    }
}

/// Resolve within the tree; walking above its root must not alias a package inside it.
fn feature_dep_dir(dir: &str, path: &str) -> Option<String> {
    if path.starts_with('/') { return None; }
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => { parts.pop()?; }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

// ---- the crates a change reaches
// In(X) is touched crates plus the reverse closure of wide crates (11-15); for now wide = touched.

/// Root workspace crates holding changed text, including their tests, benches and examples (11-15).
pub fn touched_crates(tree: &Tree, paths: &[String]) -> BTreeSet<String> {
    let docs = manifests(tree);
    let dirs = package_dirs_of(&docs);
    let root = workspace_packages(tree, &docs);
    let mut out = BTreeSet::new();
    for path in paths.iter().filter(|p| !makepad_ci_merge::doc_file(p)) {
        let holds = |d: &&String| d.is_empty() || path.strip_prefix(d.as_str()).is_some_and(|r| r.starts_with('/'));
        let Some((name, _)) = dirs.iter().filter(|(_, d)| holds(d)).max_by_key(|(_, d)| d.len()) else { continue };
        if root.contains(name) { out.insert(name.clone()); }
    }
    out
}

/// Of the `touched` crates, those whose change a crate depending on them can see: what a
/// hand-in's dependents are reached from. A crate whose changed paths all lie in its `tests/`,
/// `benches/`, `examples/` or `docs/` (documents aside) is not one, unless its shipping build
/// reads one of them: an `include!`, `include_str!`, `include_bytes!` or `#[path]` of a source
/// outside those directories (followed on from what it names), a build script that names the
/// directory, or a library or build script the manifest puts there. An edit of relax-compiler's
/// test fixtures re-checked it and six dependents, 112 s (11-30).
#[cfg(feature = "checkout")]
pub fn wide_crates(tree: &Tree, paths: &[String], touched: &BTreeSet<String>) -> BTreeSet<String> {
    const UNSHIPPED: [&str; 4] = ["tests", "benches", "examples", "docs"];
    let unshipped = |inside: &str| inside.split_once('/').is_some_and(|(top, _)| UNSHIPPED.contains(&top));
    let docs = manifests(tree);
    let dirs = package_dirs_of(&docs);
    // each path in the crate whose directory holds it most closely, as [`touched_crates`]
    let mut changed = BTreeMap::<&str, Vec<&str>>::new();
    let mut wide = BTreeSet::new();
    for path in paths.iter().filter(|p| !makepad_ci_merge::doc_file(p)) {
        let holds = |d: &&String| d.is_empty() || path.strip_prefix(d.as_str()).is_some_and(|r| r.starts_with('/'));
        let Some((name, dir)) = dirs.iter().filter(|(_, d)| holds(d)).max_by_key(|(_, d)| d.len()) else { continue };
        if !touched.contains(name) { continue; }
        let inside = if dir.is_empty() { path.as_str() } else { &path[dir.len() + 1..] };
        if unshipped(inside) { changed.entry(name).or_default().push(path); } else { wide.insert(name.clone()); }
    }
    for (name, edited) in changed {
        if wide.contains(name) { continue; }
        let Some(dir) = dirs.get(name) else { continue };
        let prefix = if dir.is_empty() { String::new() } else { format!("{dir}/") };
        let Some(doc) = docs.get(dir.as_str()) else { continue };
        let named = [doc.get_path(&["lib", "path"]), doc.get_path(&["package", "build"])];
        let build = named[1].and_then(Toml::as_str).unwrap_or("build.rs");
        let build = tree.read(&join(dir, build)).unwrap_or_default();
        // (a build script reads files by paths it makes: any mention of the directory counts)
        let built_from = edited.iter().any(|p| p[prefix.len()..].split_once('/').is_some_and(|(top, _)| build.contains(&format!("\"{top}")) || build.contains(&format!("/{top}"))));
        let mut reads = built_from || named.iter().flatten().filter_map(|v| v.as_str()).any(|p| unshipped(p.trim_start_matches("./")));
        let start = tree.files.partition_point(|f| f.as_str() < prefix.as_str());
        let mut pending: Vec<String> = tree.files[start..].iter().take_while(|f| f.starts_with(&prefix))
            .filter(|f| f.ends_with(".rs") && !unshipped(&f[prefix.len()..]))
            // (a nested package's sources are its own)
            .filter(|f| dirs.values().all(|d| d.len() <= dir.len() || !f.strip_prefix(d.as_str()).is_some_and(|r| r.starts_with('/'))))
            .cloned().collect();
        let mut seen = BTreeSet::new();
        while let Some(file) = pending.pop() {
            if reads { break; }
            if !seen.insert(file.clone()) { continue; }
            let Some(text) = tree.read(&file) else { continue };
            let included = relax_base::srchash::includes(&text).into_iter().map(|(target, _)| (target, false));
            // `#[path = ".."] mod m;`: its directory's files may be modules of it
            let modules = text.split("#[path").skip(1).filter_map(|rest| rest.split(']').next()?.split('"').nth(1)).map(|target| (target.to_string(), true));
            for (target, module) in included.chain(modules) {
                let Some(target) = feature_dep_dir(dir_of(&file), &target) else { continue };
                let under = format!("{}/", dir_of(&target));
                reads |= edited.iter().any(|p| *p == target || (module && unshipped(target.strip_prefix(&prefix).unwrap_or("")) && p.starts_with(&under)));
                pending.push(target);
            }
        }
        if reads { wide.insert(name.to_string()); }
    }
    wide
}

/// The forward path edges and package directories from one read of the worktree manifests.
pub(super) struct PackageGraph {
    dirs: BTreeMap<String, String>,
    owners: BTreeSet<String>,
    deps: BTreeMap<String, Vec<(String, bool)>>,
}

impl PackageGraph {
    pub(super) fn from_tree(tree: &Tree) -> Self {
        let docs = manifests(tree);
        let dirs = package_dirs_of(&docs);
        let owners = docs.iter().filter(|(_, doc)| doc.get_path(&["package", "name"]).and_then(Toml::as_str).is_some()).map(|(dir, _)| dir.to_string()).collect();
        let mut deps = BTreeMap::<String, Vec<(String, bool)>>::new();
        walk_dependencies(&docs, |dep| {
            if !dep.never {
                deps.entry(dep.dependent.into()).or_default().push((dep.package.into(), dep.dev));
            }
        });
        Self { dirs, owners, deps }
    }

    pub(super) fn closure(&self, root: &str, test: bool) -> PackageClosure {
        let mut dirs = BTreeSet::new();
        let mut todo = vec![root];
        while let Some(name) = todo.pop() {
            let Some(dir) = self.dirs.get(name) else { continue };
            if !dirs.insert(dir.clone()) { continue; }
            for (dep, dev) in self.deps.get(name).into_iter().flatten() {
                // Cargo builds the test root's dev dependencies, then their normal/build edges.
                if !dev || (test && name == root) { todo.push(dep); }
            }
        }
        // Keep just the prefixes at which membership changes. An unrelated nested crate cuts
        // a hole in its parent's directory, and a relevant package inside it can include itself.
        let mut prefixes = Vec::new();
        for dir in &self.owners {
            let included = dirs.contains(dir);
            let mut parent = dir.as_str();
            let inherited = loop {
                if parent.is_empty() { break false; }
                parent = dir_of(parent);
                if self.owners.contains(parent) { break dirs.contains(parent); }
            };
            if inherited != included { prefixes.push((dir.clone(), included)); }
        }
        prefixes.sort_by_key(|(dir, _)| std::cmp::Reverse(dir.len()));
        PackageClosure(prefixes)
    }
}

#[derive(Default)]
pub(super) struct PackageClosure(Vec<(String, bool)>);

impl PackageClosure {
    pub(super) fn contains(&self, path: &str) -> bool {
        self.0.iter().find(|(dir, _)| dir.is_empty() || path.strip_prefix(dir.as_str()).is_some_and(|rest| rest.starts_with('/')))
            .is_some_and(|(_, included)| *included)
    }
}

/// Root workspace crates reached backwards through normal/build edges, then one terminal dev edge (11-15).
pub fn reverse_closure(tree: &Tree, wide: &BTreeSet<String>) -> BTreeSet<String> {
    let docs = manifests(tree);
    let root = workspace_packages(tree, &docs);
    let mut normal = BTreeMap::<String, BTreeSet<String>>::new();
    let mut dev = BTreeMap::<String, BTreeSet<String>>::new();
    // (a `cfg(any())` edge builds nothing: the commercial root's members package, reached by every
    // commercial crate through one, put each commercial hand-in in every other's re-check, 11-15)
    walk_dependencies(&docs, |dep| {
        if dep.never { return; }
        let edges = if dep.dev { &mut dev } else { &mut normal };
        edges.entry(dep.package.to_string()).or_default().insert(dep.dependent.to_string());
    });
    let mut reached = wide.clone();
    let mut todo: Vec<String> = wide.iter().cloned().collect();
    while let Some(package) = todo.pop() {
        for dependent in normal.get(&package).into_iter().flatten() {
            if reached.insert(dependent.clone()) { todo.push(dependent.clone()); }
        }
    }
    let terminal: BTreeSet<String> = reached.iter().filter_map(|p| dev.get(p)).flatten().cloned().collect();
    reached.extend(terminal);
    reached.retain(|p| root.contains(p));
    reached
}

/// The workspace's members packages: every path dependency of theirs is under `cfg(any())`, which
/// never holds, so they only bring crates into the workspace (the commercial root's) and build
/// none of them.
pub fn members_packages(tree: &Tree) -> BTreeSet<String> {
    let docs = manifests(tree);
    let (mut never, mut built) = (BTreeSet::new(), BTreeSet::new());
    walk_dependencies(&docs, |dep| { if dep.never { never.insert(dep.dependent.to_string()); } else { built.insert(dep.dependent.to_string()); } });
    never.difference(&built).cloned().collect()
}

/// Touched crates together with the crates reached by changed interfaces (11-15).
pub fn in_set(tree: &Tree, touched: &BTreeSet<String>, wide: &BTreeSet<String>) -> BTreeSet<String> {
    let mut out = reverse_closure(tree, wide);
    out.extend(touched.iter().cloned());
    out
}

// ---------------------------------------------------------------- the plan

/// How a step's output is judged beyond its exit code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Judge {
    /// the exit code
    Exit,
    /// a test binary: its exit code, and it ran at least one test (a target that runs none on its
    /// box tested nothing, which is no pass; the plan leaves out what has no test there)
    Tests,
    /// cargo `--message-format short`: a compiler warning fails it too (0 warnings)
    Cargo,
    /// `makepad check`: its `N errors` line too, and a warning fails it (0 warnings: two dead-code
    /// warnings of the JIT build stood from 10-31 while only errors counted)
    Check,
    /// a measurement: its `pass rate` line is the result and a miss (exit 3) does not fail the run;
    /// any other exit does (it could not measure)
    Report,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Shard {
    pub id: String,
    pub kind: Kind,
    pub os: Os,
    /// needs a display (smoke)
    pub gui: bool,
    /// needs a GPU (tests of crates that reach the HAL or a GPU runtime)
    pub gpu: bool,
    /// the commands, run one after the other in the lease's tree
    pub steps: Vec<Vec<String>>,
    pub judge: Judge,
    /// seconds it is expected to take (its measured average, else the kind's guess)
    pub est: f64,
    /// the crates it reads, by their dirs (and through them their path dependencies); None: it
    /// reads more than crates, so its result holds for its own pair only
    pub dirs: Option<Vec<String>>,
    /// the box alone ([`CiConf::whole`])
    pub whole: bool,
    /// its cores ([`CiConf::cores`]): the lease's cost
    pub cores: Option<f64>,
}

impl Shard {
    /// What it runs: a result stands only for the same steps.
    pub fn sig(&self) -> String {
        let text = self.steps.iter().map(|s| s.join("\0")).collect::<Vec<_>>().join("\n");
        makepad_network::digest::sha256_hash(text.as_bytes())[..8].iter().map(|b| format!("{b:02x}")).collect()
    }
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| w.to_string()).collect()
}

/// The JIT through cargo, as every fixture runs it: the node's one loader, a no-op when warm.
pub fn jit(args: &[&str]) -> Vec<String> {
    let mut v = argv(&["cargo", "run", "--profile", "host", "-q", "-p", "makepad-run", "--bin", "makepad", "--"]);
    v.extend(args.iter().map(|a| a.to_string()));
    v
}

/// `ci-leg` (tools/ci_leg) under the JIT.
pub fn ci_leg(args: &[&str]) -> Vec<String> {
    let mut v = jit(&["run", "makepad-ci-leg", "--"]);
    v.extend(args.iter().map(|a| a.to_string()));
    v
}

/// The OS a smoke script is pinned to: its line `// ci os: <os>`.
pub(crate) fn pinned_os(text: &str) -> Option<Os> {
    text.lines().find_map(|l| l.strip_prefix("// ci os:")).filter(|os| os.trim() != "").map(|os| Os::of(os.trim())).filter(|os| *os != Os::Any || text.lines().any(|l| l.trim_end() == "// ci os: any"))
}

/// Groups of `packages` whose summed estimates stay near `per` seconds.
fn groups(items: Vec<(String, f64)>, per: f64) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut acc = per;
    for (p, est) in items {
        if acc + est > per || out.is_empty() {
            out.push(Vec::new());
            acc = 0.0;
        }
        out.last_mut().unwrap().push(p);
        acc += est;
    }
    out
}

/// About how long a batch of crate tests runs (by the crates' measured times).
const GROUP_SECS: f64 = 240.0;
/// A crate's tests with no measured time yet.
const GUESS_CRATE_SECS: f64 = 20.0;
/// A named check's first guess (an export matrix runs for minutes).
const GUESS_CHECK_SECS: f64 = 600.0;

/// The dirs of the crates whose path dependencies reach the HAL or a GPU runtime (their tests may
/// draw or compute on a GPU).
fn gpu_reaching(tree: &Tree, all: &[Krate]) -> BTreeSet<String> {
    const GPU: [&str; 4] = ["platform/hal", "libs/vulkan", "libs/cuda", "libs/ai/vulkan"];
    let deps: BTreeMap<String, Vec<String>> = all.iter().map(|k| (k.dir.clone(), path_deps(tree, &k.dir))).collect();
    let mut out = BTreeSet::new();
    for k in all {
        let (mut todo, mut seen) = (vec![k.dir.clone()], BTreeSet::new());
        while let Some(d) = todo.pop() {
            if GPU.iter().any(|g| d == *g || d.starts_with(&format!("{g}/"))) {
                out.insert(k.dir.clone());
                break;
            }
            if seen.insert(d.clone()) {
                todo.extend(deps.get(&d).cloned().unwrap_or_else(|| path_deps(tree, &d)));
            }
        }
    }
    out
}

/// How often a run commits the proofs of the units that passed since the last batch.
const PROOF_BATCH: Duration = Duration::from_secs(600);

/// A shard running this many times its measured time gets the overdue verdict ...
const OVERDUE_TIMES: f64 = 10.0;
/// ... and at least this long ...
const OVERDUE_MIN_SECS: f64 = 1800.0;
/// ... and at most this long (a measured time can come from a run that hung, then was ended),
/// or twice its estimate when that is longer ([`overdue_secs`])
const OVERDUE_MAX_SECS: f64 = 7200.0;

/// When a shard estimated at `est` seconds is overdue. A shard whose estimate is the size of its
/// work ([`declares_est`]) can be estimated past the cap: the live replay's 40 Fab landings at 3 min
/// each would be overdue at its own estimate.
fn overdue_secs(est: f64) -> f64 {
    (est * OVERDUE_TIMES).clamp(OVERDUE_MIN_SECS, OVERDUE_MAX_SECS.max(est * 2.0))
}

/// The landings a live replay takes ([`live_replays`]).
const REPLAY_COUNT: u32 = 40;

/// A replayed landing's seconds before its app has a measure: a Fab one's on a Linux box (25 in
/// 73 min on 11-15, 28 in 84 min on 11-19; a Storybook one's took 75 s, an Amp one's 248 s).
const REPLAY_LANDING_GUESS: f64 = 180.0;

/// The CI timing of the live replay's seconds per landing of `app`: its estimate is that times the
/// landings it takes. Its whole run, measured under its id as every shard's is, was its guess
/// once: a 40-landing replay on its 3 min landings read as stalled against 30 min (L1402816, 11-19).
fn replay_key(app: &str) -> String {
    format!("replay-landing:{app}")
}

/// A shard whose estimate is the size of its work, not one measure of its id: its lease declares
/// it (`est_min`), so the master's stall and overdue checks hold the run to it. Without it every
/// live shard was held to their one class's measure (`screen cargo build --profile @ci`, the build
/// step they share), 7m43s against the replay's 84 min of landings (L1402816, 11-19).
fn declares_est(shard: &Shard) -> bool {
    shard.id == REPLAY
}

/// The live replay's shard id.
const REPLAY: &str = "live:replay";

/// Land records shipped into the replay's lease tree.
const REPLAY_LANDINGS: &str = "target/live_replay/landings.jsonl";
/// Recent non-empty lands to ship, about 390 KB for a 40-landing replay.
const REPLAY_LANDINGS_LIMIT: usize = 2000;

fn parse_land_pair(text: &str) -> Option<(String, String)> {
    match text.split_whitespace().collect::<Vec<_>>()[..] {
        ["work", w, "main", m] => Some((w.to_string(), m.to_string())),
        ["work", w, "main"] => Some((w.to_string(), String::new())),
        _ => None,
    }
}

/// The rows a replay window left out: `older` before it and `newer` after it, of `total`
/// non-empty landed rows; `oldest_kept` is the first shipped row's land id.
#[derive(Debug, PartialEq, Eq)]
struct ReplayTrim {
    older: usize,
    newer: usize,
    total: usize,
    oldest_kept: u64,
}

/// Compact JSONL in landing order. An older bisect gets the history up to its pair and the
/// following 64 lands, so the driver can bound nested repositories that did not move at the pair.
fn replay_landings_jsonl(entries: &[crate::land::Entry], pair: &Pair, limit: usize) -> (String, Option<ReplayTrim>) {
    let mut landed: Vec<_> = entries.iter().filter(|e| e.state == crate::land::St::Landed).collect();
    landed.sort_unstable_by_key(|e| (e.changed_ms, e.id));
    let mut last_nested: BTreeMap<&str, &str> = BTreeMap::new();
    let mut rows = Vec::new();
    for e in landed {
        let pre = parse_land_pair(&e.pre);
        let (work, main) = parse_land_pair(&e.landed).unwrap_or_default();
        let mut commits = Vec::new();
        if !work.is_empty() && pre.as_ref().map_or(e.branch != "-", |(w, _)| w != &work) {
            commits.push(("makepad".into(), s(work.as_str())));
        }
        if !main.is_empty() && pre.as_ref().is_none_or(|(_, m)| m != &main) {
            commits.push(("apps/commercial".into(), s(main.as_str())));
        }
        for side in &e.nested {
            if !side.landed.is_empty() && last_nested.insert(&side.name, &side.landed) != Some(side.landed.as_str()) {
                commits.push((format!("apps/{}", side.name), s(side.landed.as_str())));
            }
        }
        if !commits.is_empty() {
            rows.push((e, work, main, pre, commits));
        }
    }

    let len = rows.len();
    let at = rows.iter().rposition(|(_, w, m, _, _)| w == &pair.work && (pair.main.is_empty() || m == &pair.main));
    let window = if len <= limit {
        0..len
    } else if let Some(k) = at.filter(|k| k + 64 < len) {
        (k + 1).saturating_sub(limit)..(k + 65).min(len)
    } else {
        len - limit..len
    };
    let sides = |work: &str, main: &str| {
        let mut fields = Vec::new();
        if !work.is_empty() { fields.push(("makepad", s(work))); }
        if !main.is_empty() { fields.push(("apps/commercial", s(main))); }
        obj(fields)
    };
    let mut jsonl = String::new();
    let (older, newer) = (window.start, len - window.end);
    let mut trim = None;
    for (i, (e, work, main, pre, commits)) in rows.drain(window).enumerate() {
        let (w, m) = pre.unwrap_or_default();
        let mut fields = vec![
            ("id", Value::Int(e.id as i64)), ("t", Value::Int((e.changed_ms / 1000) as i64)),
            ("commits", Value::Obj(commits)), ("pre", sides(&w, &m)), ("post", sides(&work, &main)),
        ];
        if i == 0 && (older > 0 || newer > 0) {
            trim = Some(ReplayTrim { older, newer, total: len, oldest_kept: e.id });
            fields.push(("trimmed", obj(vec![
                ("window", Value::Int(limit as i64)), ("older", Value::Int(older as i64)),
                ("newer", Value::Int(newer as i64)), ("total", Value::Int(len as i64)),
            ])));
        }
        obj(fields).write_into(&mut jsonl);
        jsonl.push('\n');
    }
    (jsonl, trim)
}

/// What a finished replay's log measures: its app's timing key and its seconds per landing (the
/// run's `secs` over the landings it judged, each a line that starts with the landing's short
/// hash and its result). None for another shard or a replay that judged none.
fn replay_measure(shard: &Shard, state: &str, log: &str, secs: f64) -> Option<(String, f64)> {
    if matches!(state, "incomplete" | NO_VERDICT) { return None; }
    let app = replay_app(shard)?;
    let judged = log.lines().filter(|l| {
        let mut w = l.split_whitespace();
        w.next().is_some_and(|sha| sha.len() == 10 && sha.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
            && w.next().is_some_and(|r| matches!(r, "pass" | "fail" | "silent" | "skip" | "unreached"))
    }).count();
    (judged > 0).then(|| (replay_key(app), secs / judged as f64))
}

#[derive(Debug, PartialEq, Eq)]
struct ReplayRow {
    result: String,
    kind: String,
    sha: String,
}

impl ReplayRow {
    fn checked(id: &str, result: &str, kind: &str, sha: &str) -> Result<Self, &'static str> {
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) { return Err("invalid marker id"); }
        if !crate::state::hex40(sha) { return Err("invalid marker sha"); }
        if kind.is_empty() || kind.chars().any(char::is_control) { return Err("invalid marker kind"); }
        if !matches!(result, "pass" | "fail" | "silent" | "skip" | "unreached") { return Err("invalid marker result"); }
        Ok(Self { result: result.into(), kind: kind.into(), sha: sha.into() })
    }
}

type ReplayWindow = BTreeMap<String, ReplayRow>;

fn replay_app(shard: &Shard) -> Option<&str> {
    if shard.id != REPLAY { return None; }
    shard.steps.last()?.windows(2).find(|a| a[0] == "--app").map(|a| a[1].as_str())
}

fn replay_rate<'a>(app: &str, text: &'a str) -> Option<&'a str> {
    let (line, reported) = text.lines().rev().find_map(|line| {
        let (reported, _) = line.strip_prefix("live_replay: ")?.split_once(" pass rate ")?;
        Some((line, reported))
    })?;
    (reported == app).then_some(line)
}

fn parse_replay_window(app: &str, text: &str) -> Result<Option<ReplayWindow>, &'static str> {
    let mut rows = ReplayWindow::new();
    let mut rungs = BTreeMap::new();
    for raw in text.lines().filter_map(|line| line.strip_prefix("CI-REPLAY-STEP ")) {
        let v = makepad_strict_json::parse(raw.as_bytes()).map_err(|_| "invalid marker JSON")?;
        let field = |key| v.get(key).and_then(Value::as_str);
        if field("app").ok_or("invalid marker app")? != app { continue; }
        if v.get("v").and_then(Value::as_u64).ok_or("invalid marker version")? != 1 { continue; }
        let id = field("id").ok_or("invalid marker id")?;
        let row = ReplayRow::checked(id, field("result").unwrap_or(""), field("kind").unwrap_or(""), field("sha").unwrap_or(""))?;
        let rung = field("rung").filter(|r| !r.is_empty() && !r.chars().any(char::is_control)).ok_or("invalid marker rung")?;
        if let Some(old) = rows.get(id) {
            if old != &row || rungs.get(id).map(String::as_str) != Some(rung) { return Err("conflicting duplicate id"); }
        } else {
            rungs.insert(id.to_string(), rung.to_string());
            rows.insert(id.to_string(), row);
        }
    }
    if rows.is_empty() { return Ok(None); }
    let rate = replay_rate(app, text).ok_or("missing app pass rate")?;
    let count = |result: &str| rows.values().filter(|r| r.result == result).count();
    let (pass, fail, silent) = (count("pass"), count("fail"), count("silent"));
    let judged = pass + fail + silent;
    let (percent, tally) = rate.strip_suffix(')').and_then(|r| r.split_once(" (")).ok_or("invalid pass rate line")?;
    let percent = percent.rsplit_once(" pass rate ").ok_or("invalid pass rate line")?.1;
    if judged == 0 {
        if percent != "n/a" { return Err("rate mismatch"); }
    } else {
        // The driver's rate is printed to one decimal place (older lines may omit ".0").
        let expected = format!("{:.1}", 100.0 * pass as f64 / judged as f64);
        let shown = percent.strip_suffix('%').ok_or("rate mismatch")?;
        if shown != expected && Some(shown) != expected.strip_suffix(".0") { return Err("rate mismatch"); }
    }
    let expected = format!("{pass}/{judged} judged; {fail} fail, {silent} silent, {} skip, {} unreached;", count("skip"), count("unreached"));
    if !tally.starts_with(&expected) { return Err("tally mismatch"); }
    Ok(Some(rows))
}

#[derive(Clone)]
struct Regression {
    id: String,
    kind: String,
    sha: String,
}

impl Regression {
    fn key(&self, app: &str) -> String { format!("replay:{app}:{}", &self.id[..12]) }

    fn line(&self, app: &str) -> String {
        format!("CI-FAILED {}: pass -> fail ({}) at {}", self.key(app), self.kind, &self.sha[..10])
    }
}

// Keep the final reds independently of the published window: the second box can omit a
// first-box red. Both the original fingerprint and full landing SHA travel with that red.
fn write_replay_reds(log: &Path, app: &str, pair: &Pair, run_red: bool, reds: &[Regression]) -> Result<(), String> {
    let rows = Value::Arr(reds.iter().map(|r| Value::Arr(vec![s(&r.id), s("fail"), s(&r.kind), s(&r.sha)])).collect());
    let evidence = obj(vec![("app", s(app)), ("at", s(pair.pin_key())), ("run_red", Value::Bool(run_red)), ("reds", rows)]);
    crate::state::durable_write(&log.with_extension("replay.json"), evidence.to_json().as_bytes())
}

struct ReplayReds { app: String, at: Pair, run_red: bool, reds: Vec<Regression> }

fn read_replay_reds(path: &Path) -> Result<Option<ReplayReds>, String> {
    let Some(v) = read_replay_json(path)? else { return Ok(None) };
    let app = v.get("app").and_then(Value::as_str).filter(|app| REPLAY_APPS.contains(app)).ok_or("invalid replay app")?;
    let at = v.get("at").and_then(Value::as_str).and_then(Pair::of_pin_key).ok_or("invalid replay tip")?;
    let run_red = v.get("run_red").and_then(Value::as_bool).ok_or("invalid replay run verdict")?;
    let rows = v.get("reds").and_then(decode_replay_rows).ok_or("invalid replay red rows")?;
    let reds = rows.into_iter().map(|(id, row)| Regression { id, kind: row.kind, sha: row.sha }).collect();
    Ok(Some(ReplayReds { app: app.into(), at, run_red, reds }))
}

// "Same pair: (c). A sweep's second box at a newer tip: its pass stands, nothing goes to
// intermittent, and the first box's red line reads 'passed at a newer tip <short>: not a
// same-tip flip'. A fail or no result keeps the red. Don't pin the sweep."
fn settle_replay_retry(home: &Path, first: ReplayReds, attempt: &mut CiShard, window: Option<&ReplayWindow>,
    reds: &mut Vec<Regression>, errors: &mut String, warn: impl Fn(String)) {
    let first_log = format!("{}.{}", attempt.log, attempt.failed_on);
    let mut flips = Vec::new();
    let mut annotated = BTreeMap::new();
    for red in first.reds {
        let line = red.line(&first.app);
        let result = window.and_then(|rows| rows.get(&red.id)).map_or("absent", |row| row.result.as_str());
        match result {
            "pass" if first.at == attempt.at => flips.push(red.key(&first.app)),
            "pass" => {
                annotated.insert(line.clone(), format!("{line}; passed at a newer tip {}: not a same-tip flip", attempt.at.short()));
            }
            _ if reds.iter().any(|r| r.id == red.id) => {} // already red against the pinned predecessor
            _ => {
                errors.push_str(&line);
                if result != "fail" { errors.push_str(&format!("; the second box gave no result for it ({result}): fix the replay, not the app")); }
                errors.push('\n');
                reds.push(red);
            }
        }
    }
    if let Err(e) = crate::bucket::record_replay_flips(home, &flips, attempt, &first_log) { warn(format!("recording intermittent steps: {e}")); }
    if !annotated.is_empty() {
        for error in &mut attempt.errors {
            if let Some(line) = annotated.get(error) { error.clone_from(line); }
        }
        // Only our trailing comparison lines belong to the judge. The command output and its
        // byte count stay intact, including when a resumed attempt annotates this log again.
        let path = Path::new(&first_log);
        let result = std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|log| {
            let mut body = log.as_str();
            while !body.is_empty() {
                let end = body.strip_suffix('\n').unwrap_or(body);
                let start = end.rfind('\n').map_or(0, |n| n + 1);
                if !end[start..].starts_with("CI-FAILED replay:") { break; }
                body = &body[..start];
            }
            let tail = &log[body.len()..];
            let mut kept = body.to_string();
            for line in tail.lines() {
                kept.push_str(annotated.get(line).map_or(line, String::as_str));
                kept.push('\n');
            }
            if kept == log { Ok(()) } else { crate::state::durable_write(path, kept.as_bytes()) }
        });
        if let Err(e) = result { warn(format!("annotating {first_log}: {e}")); }
    }
}

fn regressions(previous: &ReplayWindow, current: &ReplayWindow) -> Vec<Regression> {
    // "the per-step comparison never newly reddens a silent, unreached, skipped or new step."
    current.iter().filter(|(id, row)| row.result == "fail" && previous.get(*id).is_some_and(|r| r.result == "pass"))
        .map(|(id, row)| Regression { id: id.clone(), kind: row.kind.clone(), sha: row.sha.clone() }).collect()
}

fn replay_rows(window: &ReplayWindow) -> Value {
    Value::Arr(window.iter().map(|(id, row)| Value::Arr(vec![s(id), s(&row.result), s(&row.kind), s(&row.sha)])).collect())
}

fn decode_replay_rows(v: &Value) -> Option<ReplayWindow> {
    let mut result = ReplayWindow::new();
    for row in v.as_arr()? {
        let [id, outcome, kind, sha] = row.as_arr()? else { return None };
        let id = id.as_str()?;
        if result.insert(id.into(), ReplayRow::checked(id, outcome.as_str()?, kind.as_str()?, sha.as_str()?).ok()?).is_some() { return None; }
    }
    Some(result)
}

fn read_replay_json(path: &Path) -> Result<Option<Value>, String> {
    match std::fs::read(path) {
        Ok(bytes) => makepad_strict_json::parse(&bytes).map(Some).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

// Use the same start time as newest_rolling, breaking ties by run id. A detached overdue
// worker can finish alongside a newer run. Serialize the check and the atomic replacement.
static REPLAY_FILES: Mutex<()> = Mutex::new(());

fn replay_snapshot(home: &Path, app: &str) -> PathBuf {
    home.join("replay-verdicts").join(format!("{app}.json"))
}

fn snapshot_order<'a>(v: &'a Value, app: &str) -> Result<(u64, &'a str), String> {
    if v.get("v").and_then(Value::as_u64) == Some(1) && v.get("app").and_then(Value::as_str) == Some(app) {
        if let (Some(ms), Some(id)) = (v.get("started_ms").and_then(Value::as_u64), v.get("run").and_then(Value::as_str)) {
            return Ok((ms, id));
        }
    }
    Err(format!("invalid replay snapshot for {app}"))
}

fn finished_replay_app(run: &CiRun) -> Option<&'static str> {
    if !rolling(run) || run.own_tests || run.id.ends_with(PROBE_RUN) || run.ended_ms == 0 || run.critical == ENDED_WITH_MASTER { return None; }
    let st = run.shards.iter().find(|st| st.id == REPLAY)?;
    if !st.kept.is_empty() || runs_overdue(st) || !matches!(st.state.as_str(), "ok" | "fail" | "incomplete" | NO_VERDICT) { return None; }
    Some(REPLAY_APPS[run.rotation as usize % REPLAY_APPS.len()])
}

fn newer_replay(ci: &Ci, app: &str, order: (u64, &str)) -> bool {
    ci.runs.iter().any(|r| (r.started_ms, r.id.as_str()) > order && finished_replay_app(r) == Some(app))
}

// The pin and last valid attempt live with this run's logs, which prune_runs removes together.
// An empty pin is durable too: a retry of a seed run must still have no predecessor.
fn replay_predecessor(home: &Path, ci: &Ci, id: &str, app: &str) -> Result<ReplayWindow, String> {
    let _lock = REPLAY_FILES.lock().unwrap_or_else(|e| e.into_inner());
    let pin = home.join("ci").join(id).join(format!("replay-predecessor-{app}.json"));
    if let Some(v) = read_replay_json(&pin)? {
        return decode_replay_rows(&v).ok_or_else(|| format!("invalid replay predecessor for {id}"));
    }
    let mut previous = ReplayWindow::new();
    if let Some(v) = read_replay_json(&replay_snapshot(home, app))? {
        let order = snapshot_order(&v, app)?;
        // A sweep may have waited since before the rolling snapshot's run even started.
        // Read what stands now; a second attempt reads the pin above.
        if order.1 != id && !newer_replay(ci, app, order) {
            previous = v.get("rows").and_then(decode_replay_rows).ok_or_else(|| format!("invalid replay snapshot rows for {app}"))?;
        }
    }
    crate::state::durable_write(&pin, replay_rows(&previous).to_json().as_bytes())?;
    Ok(previous)
}

fn remember_replay(home: &Path, id: &str, app: &str, window: Option<&ReplayWindow>) -> Result<(), String> {
    // "the completed run publishes the window its verdict stands on, which is the last attempt
    // that gave a valid window." A neutral, lost or aborted retry leaves the first box's rows.
    if let Some(rows) = window {
        crate::state::durable_write(&home.join("ci").join(id).join(format!("replay-window-{app}.json")), replay_rows(rows).to_json().as_bytes())?;
    }
    Ok(())
}

fn advance_replay(home: &Path, ci: &Ci, run: &CiRun) -> Result<bool, String> {
    let Some(app) = finished_replay_app(run) else { return Ok(false) };
    let _lock = REPLAY_FILES.lock().unwrap_or_else(|e| e.into_inner());
    let order = (run.started_ms, run.id.as_str());
    let path = replay_snapshot(home, app);
    if newer_replay(ci, app, order) { return Ok(false); }
    if let Some(v) = read_replay_json(&path)? {
        let saved = snapshot_order(&v, app)?;
        if run.id == saved.1 || saved >= order { return Ok(false); }
    }
    let rows = read_replay_json(&home.join("ci").join(run.id.as_str()).join(format!("replay-window-{app}.json")))?.unwrap_or_else(|| Value::Arr(Vec::new()));
    let v = obj(vec![("v", Value::Int(1)), ("app", s(app)), ("run", s(run.id.as_str())), ("started_ms", Value::Int(run.started_ms as i64)),
        ("pair", obj(vec![("work", s(&run.pair.work)), ("main", s(&run.pair.main))])), ("rows", rows)]);
    crate::state::durable_write(&path, v.to_json().as_bytes())?;
    Ok(true)
}

fn finish_replay(ctx: &Ctx, id: &str) {
    let result = ctx.store.read(|d| match d.ci.runs.iter().rev().find(|r| r.id == id) {
        Some(run) => advance_replay(&ctx.home, &d.ci, run),
        None => Ok(false), // the gate is still running
    });
    if let Err(e) = result { ctx.store.event("ci", Sev::Err, format!("CI replay {id}: {e}"), None); }
}

// run_steps checkpoints the final command after writing its byte count and exit. Following a
// lease after restart can omit the command header, so never infer its boundary from "$ python3".
fn replay_command_output(log: &str) -> Option<&str> {
    let mut tail = log.trim_end_matches('\n');
    loop {
        let (body, line) = tail.rsplit_once('\n')?;
        if line.starts_with("CI-FAILED replay:") { tail = body; continue; }
        let code = line.strip_prefix("== exit ")?.split(':').next()?;
        if !matches!(code, "0" | "1" | "3") { return None; }
        let (before, size) = body.rsplit_once("\n== replay-output ")?;
        return before.get(before.len().checked_sub(size.parse().ok()?)?..);
    }
}

struct ReplayJudgment<'a> {
    state: &'static str,
    rate: &'a str,
    errors: String,
    reds: Vec<Regression>,
}

fn judge_replay<'a>(app: &str, text: &'a str, state: &'static str, previous: &ReplayWindow, window: Option<&ReplayWindow>) -> Option<ReplayJudgment<'a>> {
    if !matches!(state, "ok" | "fail") { return None; }
    let rate = replay_rate(app, text)?;
    let reds = window.map(|w| regressions(previous, w)).unwrap_or_default();
    let errors = reds.iter().map(|r| format!("{}\n", r.line(app))).collect::<String>();
    // "The existing run-level reds stay: a broken build, a failed control, exit 1 when
    // nothing was judged without a tree skip." "A step is intermittent only when it flips
    // at the same tip." This comparison supplies the shard verdict and its evidence.
    Some(ReplayJudgment { state: if errors.is_empty() { state } else { "fail" }, rate, errors, reds })
}

/// The apps the live replay takes in turn, one per CI run.
const REPLAY_APPS: [&str; 5] = ["makepad-app-storybook", "makepad-fab", "makepad-stage", "makepad-app-synth", "makepad-app-amp"];

/// The gate's candidates on `tree`: every end app booted under the JIT with its smoke script
/// (hidden window, its grabs judged), one shard per platform it ships on (`// ci os: <os>` names
/// one, `any` Linux and Mac, none all three); [`select`] keeps one platform of each app whose
/// inputs changed. No crate tests, no cargo builds: those are the sweep's ([`sweep_plan`]).
pub fn plan(tree: &Tree, timing: &dyn Fn(&str) -> Option<f64>, _rotation: u64) -> Vec<Shard> {
    // what runs through ci-leg: a tree from before it (a bisect's baseline) has none to ask
    if !tree.has("tools/ci_leg/Cargo.toml") {
        return Vec::new();
    }
    let (_apps, scripts) = discover(tree);
    let mut shards = Vec::new();
    for sc in scripts.iter().filter(|sc| sc.dir != ".") {
        let oses: Vec<Os> = match tree.read(&sc.path).and_then(|text| pinned_os(&text)) {
            Some(Os::Any) => vec![Os::Linux, Os::Macos],
            Some(os) => vec![os],
            None => vec![Os::Linux, Os::Macos, Os::Windows],
        };
        for os in oses {
            // the boot only grabs: run_shard copies the grabs back before release and judges here
            let mut step = ci_leg(&["smoke", &sc.path, "--dir", &sc.dir]);
            if let Some(t) = &sc.target {
                step.extend(["--target".to_string(), t.clone()]);
            }
            let id = format!("smoke:{}:{}", os.as_str(), sc.dir);
            let est = timing(&id).unwrap_or(30.0);
            let conf = conf_at(tree, &sc.dir);
            shards.push(Shard { id, kind: Kind::Ci, os, gui: true, gpu: false, steps: vec![step], judge: Judge::Exit, est, dirs: Some(vec![sc.dir.clone()]), whole: conf.whole, cores: conf.cores });
        }
    }
    shards
}

/// The app a gate shard boots (`app:<dir>`), from its id `smoke:<os>:<dir>`.
pub fn unit_of(id: &str) -> Option<String> {
    let rest = id.strip_prefix("smoke:")?;
    let (os, dir) = rest.split_once(':')?;
    (Os::of(os) != Os::Any).then(|| format!("app:{dir}"))
}

/// The OS a path is for, when it is OS-specific code (a path segment names it).
fn os_of_path(path: &str) -> Option<Os> {
    path.split('/').find_map(|seg| match seg.trim_end_matches(".rs") {
        "windows" | "win32" | "d3d11" | "d3d12" => Some(Os::Windows),
        "macos" | "apple" | "metal" | "cocoa" => Some(Os::Macos),
        "linux" | "wayland" | "x11" => Some(Os::Linux),
        _ => None,
    })
}

/// A proof belongs to the crate it exercises.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Unit {
    pub dir: String,
    pub section: String,
}

impl Unit {
    fn app(dir: &str) -> Unit {
        Unit { dir: dir.into(), section: "app".into() }
    }

    fn file(&self) -> String {
        join(&self.dir, "ci.toml")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proof {
    pub digest: String,
    pub pair: Pair,
    pub capture: String,
    pub date: String,
}

pub type Proofs = BTreeMap<(String, Os), Proof>;
pub const PROOF_HEADER: &str = "# CI (devhub ci): [ci] is hand-written settings; the other sections are proofs devhub writes.\n";

/// A crate's hand-written CI settings (the `[ci]` section of its ci.toml; strings, so the merge
/// driver reads them like proofs). They are not inputs: ci.toml is out of every digest.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CiConf {
    /// `box = "whole"`: its gate boot takes the box alone (no lease but inspect beside it)
    pub whole: bool,
    /// `cores = "<n>"`: what its gate boot uses (the lease's cost)
    pub cores: Option<f64>,
    /// `test_features = "a,b"`: the features the sweep tests the crate with
    pub test_features: Vec<String>,
    /// `os = "linux,windows"`: the OSes its tests run on (empty: every OS)
    pub os: Vec<Os>,
    /// `checks = "a::b,c::d"`: ignored lib tests the sweep runs on every pass, each its own shard
    /// (too heavy for the crate's tests, such as a whole export matrix)
    pub checks: Vec<String>,
    /// `runs = "<args>;<args>"`: runs of the crate's own program under the JIT the sweep makes on
    /// every pass, each with its arguments and its own Linux shard, judged by its exit status (a whole
    /// export, too heavy for the crate's tests, as a command rather than an ignored test)
    pub runs: Vec<String>,
}

impl CiConf {
    fn is_empty(&self) -> bool {
        *self == CiConf::default()
    }

    fn fields(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if self.whole {
            out.push(("box", "whole".to_string()));
        }
        if let Some(c) = self.cores {
            out.push(("cores", format!("{c}")));
        }
        if !self.test_features.is_empty() {
            out.push(("test_features", self.test_features.join(",")));
        }
        if !self.os.is_empty() {
            out.push(("os", self.os.iter().map(|os| os.as_str()).collect::<Vec<_>>().join(",")));
        }
        if !self.checks.is_empty() {
            out.push(("checks", self.checks.join(",")));
        }
        if !self.runs.is_empty() {
            out.push(("runs", self.runs.join(";")));
        }
        out
    }
}

pub fn read_conf(text: &str) -> Result<CiConf, String> {
    let doc = parse_toml(text).map_err(|e| format!("ci.toml: {e:?}"))?;
    let Some(t) = doc.root.get("ci").and_then(Toml::as_table) else { return Ok(CiConf::default()) };
    let mut c = CiConf::default();
    for (k, v) in t {
        let v = v.as_str().ok_or_else(|| format!("ci.toml: [ci] {k} is a string"))?;
        match k.as_str() {
            "box" if v == "whole" => c.whole = true,
            "cores" => c.cores = Some(v.parse::<f64>().ok().filter(|n| *n > 0.0).ok_or_else(|| format!("ci.toml: [ci] cores = {v:?}: a positive number"))?),
            "test_features" => c.test_features = v.split(',').map(str::trim).filter(|f| !f.is_empty()).map(str::to_string).collect(),
            "checks" => c.checks = v.split(',').map(str::trim).filter(|t| !t.is_empty()).map(str::to_string).collect(),
            "runs" => c.runs = v.split(';').map(str::trim).filter(|r| !r.is_empty()).map(str::to_string).collect(),
            "os" => {
                c.os = v.split(',').map(str::trim).filter(|os| !os.is_empty()).map(Os::of).collect();
                if c.os.contains(&Os::Any) {
                    return Err(format!("ci.toml: [ci] os = {v:?}: linux, macos or windows"));
                }
            }
            _ => return Err(format!("ci.toml: [ci] {k} = {v:?}: unknown (box = \"whole\", cores, test_features, os, checks, runs)")),
        }
    }
    Ok(c)
}

/// A crate's settings at this tree (none: defaults).
pub fn conf_at(tree: &Tree, dir: &str) -> CiConf {
    tree.read(&join(dir, "ci.toml")).and_then(|t| read_conf(&t).ok()).unwrap_or_default()
}

fn runs_on(conf: &CiConf, os: Os) -> bool {
    conf.os.is_empty() || conf.os.contains(&os)
}

fn crate_runs_on(tree: &Tree, dir: &str, os: Os) -> bool {
    runs_on(&conf_at(tree, dir), os)
}

/// The features a crate's tests run with: its defaults plus its `test_features`, and the
/// `--features` words that turn the latter on.
fn test_features(tree: &Tree, dir: &str, mut feats: BTreeSet<String>) -> (BTreeSet<String>, Vec<String>) {
    let extra = conf_at(tree, dir).test_features;
    let with = if extra.is_empty() { Vec::new() } else { vec!["--features".to_string(), extra.join(",")] };
    feats.extend(extra);
    (feats, with)
}

pub fn proof_path(path: &str) -> bool {
    path.rsplit('/').next() == Some("ci.toml")
}

pub fn read_proofs(text: &str) -> Result<Proofs, String> {
    let doc = parse_toml(text).map_err(|e| format!("ci.toml: {e:?}"))?;
    let mut out = Proofs::new();
    let mut sections = vec!["app".to_string(), "tests".to_string()];
    if let Some(jobs) = doc.root.get("job").and_then(Toml::as_table) {
        sections.extend(jobs.keys().map(|name| format!("job.{name}")));
    }
    for section in sections {
        for os in [Os::Linux, Os::Macos, Os::Windows] {
            let mut path: Vec<&str> = section.split('.').collect();
            path.push(os.as_str());
            let Some(table) = doc.get_path(&path).and_then(Toml::as_table) else { continue };
            let get = |key: &str| table.get(key).and_then(Toml::as_str).unwrap_or("").to_string();
            let proof = Proof { digest: get("digest"), pair: Pair::new(&get("work"), &get("main")), capture: get("capture"), date: get("date") };
            if proof.digest.len() != 64 || !proof.digest.bytes().all(|b| b.is_ascii_hexdigit()) || !crate::state::hex40(&proof.pair.work)
                || (!proof.pair.main.is_empty() && !crate::state::hex40(&proof.pair.main))
                || proof.date.len() != 10 || !proof.date.bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() }) {
                return Err(format!("ci.toml: invalid [{section}.{}]", os.as_str()));
            }
            out.insert((section.clone(), os), proof);
        }
    }
    Ok(out)
}

/// The file as the merge driver writes it too: sections by name, keys by name.
pub fn write_proofs(conf: &CiConf, proofs: &Proofs) -> String {
    let mut sections: BTreeMap<String, BTreeMap<&str, String>> = BTreeMap::new();
    if !conf.is_empty() {
        sections.insert("ci".into(), conf.fields().into_iter().collect());
    }
    for ((section, os), p) in proofs {
        let mut f = BTreeMap::from([("digest", p.digest.clone()), ("work", p.pair.work.clone()), ("main", p.pair.main.clone()), ("date", p.date.clone())]);
        if section == "app" {
            f.insert("capture", p.capture.clone());
        }
        sections.insert(format!("{section}.{}", os.as_str()), f);
    }
    let mut out = PROOF_HEADER.to_string();
    for (name, f) in sections {
        out.push_str(&format!("\n[{name}]\n"));
        for (k, v) in f {
            out.push_str(&format!("{k} = {v:?}\n"));
        }
    }
    out
}

fn proofs_at(tree: &Tree, unit: &Unit) -> Result<Proofs, String> {
    tree.read(&unit.file()).map_or_else(|| Ok(Proofs::new()), |t| read_proofs(&t))
}

fn hex_digest(bytes: &[u8]) -> String {
    makepad_network::digest::sha256_hash(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// `ls-tree -r` rows, already scoped to a unit; proof blobs never enter the hash.
pub fn digest_lines(lines: &str, external: &[String], os: Os) -> String {
    digest_platform(&digest_input(lines, external), os)
}

fn digest_input(lines: &str, external: &[String]) -> String {
    makepad_ci_merge::digest_input(lines, external)
}

fn digest_platform(input: &str, os: Os) -> String {
    makepad_ci_merge::digest_platform(input, os.as_str())
}

struct Locked {
    name: String,
    version: String,
    source: String,
    checksum: String,
    deps: Vec<String>,
}

struct Lock {
    text: String,
    packages: Vec<Locked>,
    names: BTreeMap<String, Vec<usize>>,
}

impl Lock {
    fn parse(text: String) -> Result<Lock, String> {
        let doc = parse_toml(&text).map_err(|e| format!("Cargo.lock: {e:?}"))?;
        let mut packages = Vec::new();
        let mut names: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for t in doc.root.get("package").and_then(Toml::as_array_of_tables).ok_or("Cargo.lock: no packages")? {
            let get = |k: &str| t.get(k).and_then(Toml::as_str).unwrap_or("").to_string();
            let name = get("name");
            names.entry(name.clone()).or_default().push(packages.len());
            packages.push(Locked { name, version: get("version"), source: get("source"), checksum: get("checksum"), deps: t.get("dependencies").and_then(Toml::as_array).unwrap_or(&[]).iter().filter_map(|v| v.as_str().map(str::to_string)).collect() });
        }
        Ok(Lock { text, packages, names })
    }

    fn external(&self, roots: &BTreeSet<String>) -> Result<Vec<String>, String> {
        let mut todo = Vec::new();
        for name in roots {
            let local: Vec<usize> = self.names.get(name).into_iter().flatten().copied().filter(|&i| self.packages[i].source.is_empty()).collect();
            // (a crate outside the workspace's lock, e.g. an excluded or patched one: its files are in
            // the digest, what it pulls from a registry is not known here)
            todo.extend(local);
        }
        let mut seen = BTreeSet::new();
        let mut out = BTreeSet::new();
        while let Some(i) = todo.pop() {
            if !seen.insert(i) {
                continue;
            }
            let p = &self.packages[i];
            if !p.source.is_empty() {
                out.insert(format!("{}@{} {}", p.name, p.version, if p.checksum.is_empty() { &p.source } else { &p.checksum }));
            }
            for dep in &p.deps {
                let mut words = dep.split_whitespace();
                let name = words.next().ok_or("Cargo.lock: empty dependency")?;
                let version = words.next();
                let source = words.next().map(|s| s.trim_matches(['(', ')']));
                let ids: Vec<usize> = self.names.get(name).into_iter().flatten().copied().filter(|&j| {
                    let q = &self.packages[j];
                    version.is_none_or(|v| q.version == v) && source.is_none_or(|s| q.source == s)
                }).collect();
                // (an entry the lock does not resolve uniquely: what each candidate pulls counts)
                todo.extend(ids);
            }
        }
        Ok(out.into_iter().collect())
    }
}

/// A unit's digests (Linux, macOS, Windows) and its closure, by (pair, lock, dir, [`digest_kind`]).
type DigestKey = (String, String, String, &'static str);
static DIGESTS: LazyLock<Mutex<HashMap<DigestKey, ([String; 3], BTreeSet<String>)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// Entries kept before the cache starts over (about a hundred pairs of every unit).
const DIGESTS_KEPT: usize = 100_000;
/// Whether a Rust source (by object id) names a file (by name), for [`Digests`]' left-out
/// documents ([`makepad_ci_merge::inert`]); an object's text never changes.
static NAMES: LazyLock<Mutex<HashMap<(String, String), bool>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
const NAMES_KEPT: usize = 500_000;

/// The sections whose units hash the same files: an app's (with the JIT), its tests' (no
/// `ci.splash`), and its jobs'.
fn digest_kind(section: &str) -> &'static str {
    match section { "app" => "app", "tests" => "tests", _ => "job" }
}

/// Of `files`, documents of the crate at `krate` ([`makepad_ci_merge::inert`]), the ones a Rust
/// source of `tree` under it names ([`makepad_ci_merge::names`]). Each source is read once for
/// all of them: read for each document before, every source of a crate was read as many times as
/// the crate had documents, half the master's gate-proof time after a restart (11-06).
fn named_in(tree: &Tree, krate: &str, files: &[&str]) -> BTreeSet<String> {
    let prefix = if krate.is_empty() { String::new() } else { format!("{krate}/") };
    let mut left: Vec<(&str, String)> = files.iter().map(|f| (*f, f.rsplit('/').next().unwrap_or(f).to_string())).collect();
    let mut named = BTreeSet::new();
    for (path, oid) in tree.blobs.range(prefix.clone()..).take_while(|(p, _)| p.starts_with(&prefix)).filter(|(p, _)| p.ends_with(".rs")) {
        if left.is_empty() {
            break;
        }
        let known: Vec<Option<bool>> = {
            let kept = NAMES.lock().unwrap();
            left.iter().map(|(_, name)| kept.get(&(oid.clone(), name.clone())).copied()).collect()
        };
        let text = if known.iter().any(Option::is_none) { (tree.read)(path) } else { None };
        let mut kept = NAMES.lock().unwrap();
        if kept.len() >= NAMES_KEPT { kept.clear(); }
        let mut known = known.into_iter();
        left.retain(|(file, name)| {
            let hit = known.next().flatten().unwrap_or_else(|| {
                let hit = text.as_deref().is_some_and(|t| makepad_ci_merge::names(t, file));
                kept.insert((oid.clone(), name.clone()), hit);
                hit
            });
            if hit { named.insert(file.to_string()); }
            !hit
        });
    }
    named
}

/// One tree walk per repo, shared by discovery and every unit; no per-app git processes.
pub struct Digests {
    pub(crate) lock: String,
    hashes: BTreeMap<(Unit, Os), String>,
    closures: BTreeMap<Unit, BTreeSet<String>>,
}

impl Digests {
    pub fn at(repo: &Path, tree: &Tree, units: &[Unit]) -> Result<Digests, String> {
        let lock = if units.is_empty() { String::new() } else { std::fs::read_to_string(repo.join("Cargo.lock")).map_err(|e| format!("Cargo.lock: {e}"))? };
        Self::with_lock(tree, units, lock)
    }

    pub(crate) fn with_lock(tree: &Tree, units: &[Unit], text: String) -> Result<Digests, String> {
        Self::with_lock_by(tree, units, text, &named_in, &|input| makepad_ci_merge::digest_platforms(input, [Os::Linux, Os::Macos, Os::Windows].map(Os::as_str)), true)
    }

    /// [`Self::with_lock`], the documents a crate's sources name found by `named` ([`named_in`]),
    /// a unit's input hashed for Linux, macOS and Windows by `hash`, and the digests a pair's
    /// tree had kept by it when `kept`.
    fn with_lock_by(tree: &Tree, units: &[Unit], text: String, named: &dyn Fn(&Tree, &str, &[&str]) -> BTreeSet<String>, hash: &dyn Fn(&str) -> [String; 3], kept: bool) -> Result<Digests, String> {
        if units.is_empty() { return Ok(Digests { lock: text, hashes: BTreeMap::new(), closures: BTreeMap::new() }); }
        let lock_id = if tree.id.is_empty() { String::new() } else { hex_digest(text.as_bytes()) };
        let lock = Lock::parse(text)?;
        let manifests: BTreeMap<String, String> = tree.files.iter().filter(|p| p.ends_with("Cargo.toml")).filter_map(|p| tree.read(p).map(|t| (p.clone(), t))).collect();
        let package_names: BTreeMap<String, Result<Option<String>, String>> = manifests.iter().map(|(path, text)| {
            (dir_of(path).to_string(), parse_toml(text).map(|doc| doc.get_path(&["package", "name"]).and_then(Toml::as_str).map(str::to_string)).map_err(|e| format!("{path}: {e:?}")))
        }).collect();
        let read = |p: &str| manifests.get(p).cloned();
        let jit: BTreeSet<String> = super::roll::crate_dirs_from(JIT_DIR, &read).into_iter().filter(|d| !NOT_JIT.iter().any(|n| under(d, n))).collect();
        let mut hashes: BTreeMap<(Unit, Os), String> = BTreeMap::new();
        let mut closures: BTreeMap<Unit, BTreeSet<String>> = BTreeMap::new();
        let mut computed: BTreeMap<(String, &'static str), Unit> = BTreeMap::new();
        for unit in units.iter().collect::<BTreeSet<_>>() {
            let key = (unit.dir.clone(), digest_kind(&unit.section));
            let kept_key = (tree.id.clone(), lock_id.clone(), unit.dir.clone(), digest_kind(&unit.section));
            if kept && !tree.id.is_empty() {
                if let Some((h, dirs)) = DIGESTS.lock().unwrap().get(&kept_key) {
                    for (os, hash) in [Os::Linux, Os::Macos, Os::Windows].into_iter().zip(h) {
                        hashes.insert((unit.clone(), os), hash.clone());
                    }
                    closures.insert(unit.clone(), dirs.clone());
                    continue;
                }
            }
            if let Some(old) = computed.get(&key) {
                for os in [Os::Linux, Os::Macos, Os::Windows] {
                    let hash = hashes[&(old.clone(), os)].clone();
                    hashes.insert((unit.clone(), os), hash);
                }
                closures.insert(unit.clone(), closures[old].clone());
                continue;
            }
            let mut dirs = super::roll::crate_dirs_from(&unit.dir, &read);
            if unit.section == "app" {
                dirs.extend(jit.iter().cloned());
            }
            let mut names = BTreeSet::new();
            for dir in &dirs {
                match package_names.get(dir).ok_or_else(|| format!("no Cargo.toml for {dir}"))? {
                    Ok(Some(name)) => { names.insert(name.clone()); }
                    Ok(None) => {}
                    Err(e) => return Err(e.clone()),
                }
            }
            let external = lock.external(&names)?;
            let mut files = BTreeMap::new();
            for dir in &dirs {
                let prefix = format!("{}/", dir.trim_end_matches('/'));
                // a package nested in this one's directory is an input only when it is in the closure
                let nested: Vec<&str> = package_names.range(prefix.clone()..).take_while(|(d, _)| d.starts_with(&prefix)).filter(|(d, name)| matches!(name, Ok(Some(_))) && !dirs.contains(*d)).map(|(d, _)| d.as_str()).collect();
                for (path, hash) in tree.blobs.range(prefix.clone()..).take_while(|(p, _)| p.starts_with(&prefix)) {
                    if !proof_path(path) && !nested.iter().any(|n| under(path, n)) {
                        files.insert(path, hash);
                    }
                }
            }
            // a document (and a test's ci.splash) is no input unless a source of its crate names it
            let crates: BTreeSet<String> = dirs.iter().map(|d| d.trim_end_matches('/').to_string()).collect();
            for (krate, inert) in makepad_ci_merge::inert_by_crate(files.keys().map(|p| p.as_str()), &crates, unit.section == "tests") {
                let inert: Vec<String> = inert.into_iter().map(str::to_string).collect();
                let named = named(tree, &krate, &inert.iter().map(String::as_str).collect::<Vec<_>>());
                for file in inert.iter().filter(|f| !named.contains(*f)) {
                    files.remove(file);
                }
            }
            let lines = files.iter().map(|(p, h)| format!("100644 blob {h}\t{p}\n")).collect::<String>();
            let input = digest_input(&lines, &external);
            let h = hash(&input);
            for (os, hash) in [Os::Linux, Os::Macos, Os::Windows].into_iter().zip(&h) {
                hashes.insert((unit.clone(), os), hash.clone());
            }
            if kept && !tree.id.is_empty() {
                let mut kept = DIGESTS.lock().unwrap();
                if kept.len() >= DIGESTS_KEPT { kept.clear(); }
                kept.insert(kept_key, (h, dirs.clone()));
            }
            closures.insert(unit.clone(), dirs);
            computed.insert(key, unit.clone());
        }
        Ok(Digests { lock: lock.text, hashes, closures })
    }

    pub fn of(&self, unit: &Unit, os: Os) -> &str {
        self.hashes.get(&(unit.clone(), os)).map_or("", String::as_str)
    }
}

fn units_of(shard: &Shard) -> Vec<Unit> {
    let section = if shard.id.starts_with("smoke:") { "app".to_string() }
        else if shard.id.starts_with("test:") || shard.id.starts_with("wtest:") { "tests".to_string() }
        else { format!("job.{}", safe(&shard.id).replace('.', "_")) };
    if shard.id.starts_with("live:") {
        // the JIT, and the crates the leg names (it runs when either changes)
        let named = shard.dirs.iter().flatten().map(|d| Unit { dir: d.clone(), section: section.clone() }).collect::<Vec<_>>();
        return std::iter::once(Unit { dir: JIT_DIR.into(), section }).chain(named).collect();
    }
    shard.dirs.iter().flatten().map(|d| Unit { dir: d.clone(), section: section.clone() }).collect()
}

fn newest<'a>(proofs: &'a Proofs, section: &str) -> Option<&'a Proof> {
    proofs.iter().filter(|((s, _), _)| s == section).map(|(_, p)| p).max_by_key(|p| &p.date)
}

type Changes = BTreeMap<(String, String), Option<Inputs>>;

fn changed_paths(repo: &Path, pair: &Pair, last: Option<&Proof>, dirs: Option<&BTreeSet<String>>, cache: &mut Changes) -> Vec<String> {
    let (Some(proof), Some(dirs)) = (last, dirs) else { return Vec::new() };
    let input = cache.entry((proof.pair.work.clone(), proof.pair.main.clone())).or_insert_with(|| Inputs::between(repo, &proof.pair, pair));
    input.as_ref().map(|x| x.changed.iter().filter(|p| dirs.iter().any(|d| under(p, d))).cloned().collect()).unwrap_or_default()
}

/// How soon a shard no proof keeps runs: its own crates' files changed since their proof first,
/// then units with no proof, then those whose dependencies alone changed; the longest first
/// within each ([`Pool::next_for`]). Nearly every unit depends on something that changed since its
/// proof (a shared lib), so "changed since the proof" alone orders nothing: the 11-03 compute
/// change waited behind the whole sweep, its tests untried 21 h later.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Urgency {
    #[default]
    Deps,
    New,
    Own,
}

/// What changed in a unit since `proof`: the first of its own crate's paths that changed (a
/// package nested in its directory is not its own), else the first changed path it reads, else
/// `Cargo.lock`. A document is the cause only when no code changed: most are no input
/// ([`makepad_ci_merge::inert`]), and one beside code that did made its crate's tests look like its
/// own change (11-05: a CREDITS.md edit named as the cause of 9 units stale by a dependency).
fn stale_path(repo: &Path, pair: &Pair, unit: &Unit, proof: &Proof, closure: Option<&BTreeSet<String>>, cache: &mut Changes) -> (bool, String) {
    let paths = changed_paths(repo, pair, Some(proof), closure, cache);
    let nested: Vec<&String> = closure.into_iter().flatten().filter(|d| **d != unit.dir && under(d, &unit.dir)).collect();
    let own = |p: &String| under(p, &unit.dir) && !nested.iter().any(|n| under(p, n));
    for docs in [false, true] {
        if let Some(p) = paths.iter().find(|p| makepad_ci_merge::doc_file(p) == docs && own(p)) {
            return (true, p.clone());
        }
        if let Some(p) = paths.iter().find(|p| makepad_ci_merge::doc_file(p) == docs) {
            return (false, p.clone());
        }
    }
    (false, "Cargo.lock".into())
}

/// Why a shard no proof keeps runs, and its [`Urgency`].
fn runs_why(repo: &Path, pair: &Pair, tree: &Tree, dg: &Digests, sh: &Shard, cache: &mut Changes) -> Result<(String, Urgency), String> {
    let oses = if sh.os == Os::Any { vec![Os::Linux, Os::Macos] } else { vec![sh.os] };
    let units = units_of(sh);
    if units.is_empty() {
        return Ok(("runs: on every pass".into(), Urgency::Deps));
    }
    let (mut own, mut deps, mut new) = (None, None, false);
    for unit in units {
        let proofs = proofs_at(tree, &unit)?;
        let mine: Vec<(Os, &Proof)> = oses.iter().filter_map(|&os| proofs.get(&(unit.section.clone(), os)).map(|p| (os, p))).collect();
        if mine.iter().any(|(os, p)| p.digest == dg.of(&unit, *os)) {
            continue;
        }
        let Some((_, proof)) = mine.into_iter().max_by(|a, b| a.1.date.cmp(&b.1.date)) else {
            new = true;
            continue;
        };
        let (is_own, path) = stale_path(repo, pair, &unit, proof, dg.closures.get(&unit), cache);
        let line = format!("runs: proof {} stale: {path} changed", proof.date);
        if is_own && own.is_none() {
            own = Some(line);
        } else if deps.is_none() {
            deps = Some(line);
        }
    }
    Ok(match (own, new, deps) {
        (Some(line), _, _) => (line, Urgency::Own),
        (None, true, _) => ("runs: no proof".into(), Urgency::New),
        (None, false, Some(line)) => (line, Urgency::Deps),
        (None, false, None) => ("runs: no proof".into(), Urgency::New),
    })
}

/// An app runs on one OS only; a matching proof on any shipped OS keeps it. All available
/// platforms, including Macs, rotate by oldest proof date, then load per box. The picks, why each
/// runs or is kept, and how soon each that runs goes. A smoke shard red in its last run (`red`,
/// [`red_smokes`]) runs there again while that OS has a box, a proof elsewhere or not: its red is
/// answered where it was seen. Rotated to another OS, Linux reds of the pdf viewer and Fab stayed
/// STILL FAILING a day after both apps passed on macOS and Windows (11-18).
pub fn select(repo: &Path, pair: &Pair, tree: &Tree, digests: &Digests, candidates: Vec<Shard>, boxes_of: &dyn Fn(Os) -> usize, going: &BTreeSet<String>, red: &BTreeSet<String>) -> Result<(Vec<Shard>, Vec<(String, String)>, BTreeMap<String, Urgency>), String> {
    let mut changes = Changes::new();
    let mut urgency = BTreeMap::new();
    let mut by_unit: BTreeMap<Unit, Vec<Shard>> = BTreeMap::new();
    for shard in candidates {
        if let Some(unit) = units_of(&shard).into_iter().next() {
            by_unit.entry(unit).or_default().push(shard);
        }
    }
    let mut assigned: BTreeMap<Os, usize> = BTreeMap::new();
    let (mut out, mut lines) = (Vec::new(), Vec::new());
    for (unit, options) in by_unit {
        let proofs = proofs_at(tree, &unit)?;
        let red_here = options.iter().find(|s| red.contains(&s.id) && boxes_of(s.os) > 0).cloned();
        if let Some((sh, proof)) = options.iter().filter(|_| red_here.is_none()).find_map(|sh| proofs.get(&(unit.section.clone(), sh.os)).filter(|p| p.digest == digests.of(&unit, sh.os)).map(|p| (sh, p))) {
            lines.push((sh.id.clone(), format!("kept: proof on {} from {} {}", sh.os.as_str(), proof.pair.short(), proof.date)));
            out.push(sh.clone());
            continue;
        }
        let changed = changed_paths(repo, pair, newest(&proofs, &unit.section), digests.closures.get(&unit), &mut changes);
        let only_os = changed.iter().map(|p| os_of_path(p)).collect::<Option<BTreeSet<Os>>>().filter(|s| s.len() == 1).and_then(|s| s.into_iter().next());
        let pick = match options.iter().find(|s| going.contains(&s.id)).or(red_here.as_ref()).or_else(|| only_os.and_then(|os| options.iter().find(|s| s.os == os))) {
            Some(s) => s.clone(),
            None => {
                let load = |os: Os| *assigned.get(&os).unwrap_or(&0) as f64 / boxes_of(os).max(1) as f64;
                let date = |os: Os| proofs.get(&(unit.section.clone(), os)).map_or("", |p| p.date.as_str());
                let usable: Vec<&Shard> = options.iter().filter(|s| boxes_of(s.os) > 0).collect();
                let from = if usable.is_empty() { options.iter().collect() } else { usable };
                (*from.iter().min_by(|a, b| (date(a.os), load(a.os)).partial_cmp(&(date(b.os), load(b.os))).unwrap_or(std::cmp::Ordering::Equal)).unwrap()).clone()
            }
        };
        *assigned.entry(pick.os).or_default() += 1;
        let (why, soon) = match newest(&proofs, &unit.section) {
            Some(proof) => {
                let (own, path) = stale_path(repo, pair, &unit, proof, digests.closures.get(&unit), &mut changes);
                (format!("runs on {}: proof {} stale: {path} changed", pick.os.as_str(), proof.date), if own { Urgency::Own } else { Urgency::Deps })
            }
            None => (format!("runs on {}: no proof", pick.os.as_str()), Urgency::New),
        };
        let why = if red_here.as_ref().is_some_and(|r| r.id == pick.id) { format!("{why}; red there in its last run") } else { why };
        urgency.insert(pick.id.clone(), soon);
        lines.push((pick.id.clone(), why));
        out.push(pick);
    }
    Ok((out, lines, urgency))
}

/// The smoke shards (`smoke:<os>:<dir>`) whose last verdict, in the rolling verifier's finished
/// runs (`runs`, oldest first; a calling checkout's or a CLI run's are other code), was a fail:
/// each runs on its OS again ([`select`]).
pub fn red_smokes(runs: &[crate::state::CiRun]) -> BTreeSet<String> {
    let (mut seen, mut red) = (BTreeSet::new(), BTreeSet::new());
    for run in runs.iter().rev().filter(|r| r.checkout.is_empty() && !r.dry) {
        for sh in run.shards.iter().filter(|s| s.id.starts_with("smoke:") && (s.state == "ok" || s.state == "fail")) {
            if seen.insert(sh.id.as_str()) && sh.state == "fail" { red.insert(sh.id.to_string()); }
        }
    }
    red
}

/// The live replays: fixtures run through `makepad run`, `makepad test` and the check server (in
/// tools/run/fixture and the compiler's tests), each judged by its exit, on Linux and Windows. The
/// CI run takes them besides the sweep ([`gate_held`]): no sweep starts on its own, and in the
/// sweep alone most of them never ran (by 11-14 only the kinds, restart, replay and rebuild ones
/// had ever logged, and four `--allow-c` ones that failed read as nothing wrong). Like every live
/// shard they read the JIT's crates ([`units_of`]), so a run takes them again when those move.
/// `rotation` picks the app of the replay and the rebuild. A shard's guess is its time in one run
/// on a Linux box on 11-14 (the CI's own timing replaces it after its first run); the Windows ones
/// and the `--allow-c` ones did not run then and keep a guess. The replay's estimate is its app's
/// measured time per landing times the landings it takes ([`replay_key`]).
fn live_replays(tree: &Tree, timing: &dyn Fn(&str) -> Option<f64>, rotation: u64) -> Vec<Shard> {
    let app = REPLAY_APPS[rotation as usize % REPLAY_APPS.len()];
    let count = REPLAY_COUNT.to_string();
    let replay_est = timing(&replay_key(app)).unwrap_or(REPLAY_LANDING_GUESS) * REPLAY_COUNT as f64;
    let mut replay_cmd = vec!["python3", "tools/run/fixture/live_replay.py", "--app", app, "--count", count.as_str()];
    if tree.read("tools/run/fixture/live_replay.py").is_some_and(|s| s.contains("--landings")) {
        replay_cmd.extend(["--landings", REPLAY_LANDINGS]);
    }
    let mut rebuild = vec!["python3", "tools/run/fixture/live_replay.py", "--host", "--app", app];
    if rotation % 2 == 0 {
        rebuild.push("--wm");
    }
    let ps = |file| vec!["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", file];
    let (build, screen, linux, windows, exit) = (Kind::Build, Kind::Screen, Os::Linux, Os::Windows, Judge::Exit);
    // (id, kind, os, gui, judge, step, seconds): the step's first path is the file it runs
    let rows: Vec<(&str, Kind, Os, bool, Judge, Vec<&str>, f64)> = vec![
        // nothing breaks a running app: every edit kind, and the real landings replayed as live edits
        ("live:kinds", screen, linux, true, exit, vec!["python3", "tools/run/fixture/live_kinds.py", "--jobs", "6"], 134.0),
        // a restart keeps the process and the window: a restart-rung edit, a panic, a repeated
        // relaunch; the state kept, no leftovers
        ("live:restart", screen, linux, true, exit, vec!["python3", "tools/run/fixture/restart_in_place.py"], 495.0),
        // a live edit that is refused, or puts the boot text back, leaves no crate edited, and the
        // next start restores what the run recorded
        ("live:edit-undone", screen, linux, false, exit, vec!["python3", "tools/run/fixture/edit_undone_warm.py"], 83.0),
        // a patch reaches the O1 code a warm start placed from the startup image: the code holding
        // an unguarded copy of the patched body is built again
        ("live:warm-image-patch", screen, linux, false, exit, vec!["python3", "tools/run/fixture/warm_image_patch.py"], 3.0),
        // starts that alternate between two startup sets converge on one startup manifest and
        // image, and then write neither again (each rewrote both for its own start); after a
        // struct's layout changes, the slots the union carries get code for the new layout (they
        // kept the old layout's key under the new sources' stamp)
        ("live:warm-image-union", screen, linux, false, exit, vec!["python3", "tools/run/fixture/warm_image_union.py"], 40.0),
        // the same carry across two crates: a dependency's generic closures that move the app's
        // struct by value, and app code the first start on the new source built fresh, meet no
        // code of the struct's old layout (11-17: a strand's schedule closures over an app's struct)
        ("live:warm-manifest-layout", screen, linux, false, exit, vec!["python3", "tools/run/fixture/warm_manifest_layout.py"], 30.0),
        // a landing devhub holds back in a show's JIT waits, and the person's own saves apply live
        // meanwhile
        ("live:landing-hold", screen, linux, false, exit, vec!["python3", "tools/run/fixture/landing_hold.py"], 9.0),
        // the window manager at rest draws nothing: a sticky toast, a window waiting to be hidden,
        // the closed AI pane's client and the bar's thermometer each kept every node's WM drawing
        // (11-07)
        ("live:wm-rest", screen, linux, false, exit, vec!["python3", "tools/run/fixture/wm_rest.py"], 66.0),
        // a boot that panics after its unit is published ends with the panic's code and message,
        // cold and warm, and the run's exit work never walks a freed program
        ("live:boot-panic", build, linux, false, exit, vec!["sh", "tools/run/fixture/boot_panic.sh"], 160.0),
        // a build script's run and its package's test (a load that records lint uses) on one cache
        // share the std code they have in common: no miss, no failed link, no internal compiler error
        ("live:shared-std", build, linux, false, exit, vec!["python3", "tools/run/fixture/shared_std.py"], 117.0),
        // a landing that moves one of makepad's inputs and the program's sources at once: the
        // sources patch, the input waits for the offered restart
        ("live:landing-whole", build, linux, false, exit, vec!["python3", "tools/run/fixture/landing_whole.py"], 3.0),
        // an edit's restart-only items wait alone, the rest patches; `inspect live` says what waits
        // and which commit the run loaded
        ("live:hold-back", build, linux, false, exit, vec!["python3", "tools/run/fixture/hold_back.py"], 4.0),
        // `makepad test` prints the warnings `cargo test` does, and no import it reads (through a
        // fn's `use X as Y`, through a test's macro call) as unused
        ("live:test-warnings", build, linux, false, exit, vec!["python3", "libs/relax/compiler/tests/test_warnings/run.py"], 94.0),
        // a live test session answers each test's outcome and whether it ran for the edit, and
        // refuses another edit's group
        ("live:test-results", build, linux, false, exit, vec!["python3", "libs/relax/compiler/tests/live_test_results/run.py"], 67.0),
        // a live test session reruns the test that reaches an edited fn only through an O3 body-word call
        // (the O3 install's note, and a second session's warm link from the cache)
        ("live:reach", build, linux, false, exit, vec!["python3", "libs/relax/compiler/tests/live_reach/run.py"], 10.0),
        // a live test session in a workspace of several crates applies each save: a member's, the
        // package's and the test file's, in a checkout a crashed git left a lock in (relax issue 33)
        ("live:test-workspace", build, linux, false, exit, vec!["python3", "libs/relax/compiler/tests/live_workspace/run.py"], 5.0),
        // the live driver of a bare relax run: a body edit patches, a type error is refused, a
        // layout edit restarts in place with the program's state, edits wait for a first present,
        // the terminal status keeps ticking, and the transcript outlives an abnormal exit
        ("live:relax-app", build, linux, false, exit, vec!["python3", "libs/relax/compiler/tests/live_app/run_all.py"], 15.0),
        // Relax's built-in smallvec and arrayvec (libs/relax/compiler/std) behave as the real
        // crates do under rustc: their differential tests, a rustc build of its own (not under the
        // JIT, whose `smallvec` is the built-in one)
        ("rustc:check-ext", build, linux, false, exit, vec!["cargo", "test", "--release", "-q", "--manifest-path", "tools/run/tests/check_ext/Cargo.toml"], 1.0),
        // the code that replaced inline assembly (libm's sqrt and fma, f16 conversions) gives the
        // instructions' results bit for bit (the instructions this box has). Linux x86_64 only: its
        // aarch64 half (fma, rint, sqrt, the half conversions, f16 arithmetic, fcvtl) runs on no CI box
        ("rustc:asm-identity", build, linux, false, exit, vec!["cargo", "run", "--release", "-q", "--manifest-path", "tools/run/tests/asm_identity/Cargo.toml"], 1.0),
        // the check server's edits of one file declared as two modules: the import stays in scope
        // in both, and a file that includes itself ends the module walk
        ("live:two-module-file", build, linux, false, exit, vec!["python3", "libs/relax/compiler/tests/two_module_file/run.py"], 4.0),
        // the check server: protocol, CLI and one-shot parity, and a server of another compiler
        // (what an upgrade leaves running) stopped by its recorded pid, the check run in-process
        ("live:check-server", build, linux, false, exit, vec!["python3", "libs/relax/compiler/tests/serve/run.py"], 6.0),
        // a test's and a program's process have cargo's run-time environment (their package's
        // variables, its build script's rustc-env, `[env]`; a test in its package's folder), for a
        // member of a virtual workspace run from the workspace root too
        ("live:run-env", build, linux, false, exit, vec!["bash", "tools/run/fixture/run_env.sh"], 2.0),
        // `makepad run --allow-c` (the allow_c*/verify.py scripts): cargo and the system C compiler
        // build a fixture's C, and the run must do what the cargo-built binary does. A path crate
        // whose build script compiles C with the system cc runs as under cargo; its native build is
        // keyed and reused, and a bad native library is refused with the symbol and crate named
        ("live:allow-c", build, linux, false, exit, vec!["python3", "libs/relax/compiler/tests/allow_c/verify.py"], 120.0),
        // a check without --allow-c reads the build script outputs a cached --allow-c build left
        // (relax#41), and names the missing OUT_DIR when there is none
        ("live:allow-c-cached", build, linux, false, exit, vec!["python3", "libs/relax/compiler/tests/allow_c_cached_check/verify.py"], 120.0),
        // a build script that calls into a C crate it build-depends on: its own child run compiles
        // that crate from the run's native build, a warm run does not run the script again
        // (relax#76), and a check runs it only with --allow-c
        ("live:allow-c-script-native", build, linux, false, exit, vec!["python3", "libs/relax/compiler/tests/allow_c_script_native/verify.py"], 120.0),
        // a shared library the build script names in a search folder outside the loader's path: the
        // program's link arguments (an rpath) reach the native library, one that fails to load is
        // linked again on the next run (relax#54), and a warm run builds no native code
        ("live:allow-c-dylib", build, linux, false, exit, vec!["python3", "libs/relax/compiler/tests/allow_c_dylib/verify.py"], 120.0),
        // a save the live session holds, or one that changes nothing the program runs, says so in a
        // line naming the file: a deferred module's file, a save while a restart is pending (relax#33)
        ("live:gates", build, linux, false, exit, vec!["bash", "tools/run/fixture/live_gates.sh"], 6.0),
        // a panic the program catches gets no report after std's message (as under rustc); one
        // that ends a thread or a test is reported, and a failed unit's summary lists those
        ("live:caught-report", build, linux, false, exit, vec!["python3", "tools/run/fixture/caught_report.py"], 1.0),
        // `makepad check`'s diagnostics of its fixtures are rustc's, at rustc's positions: errors,
        // lints and their spans (dead code, unused, unsafe, ...)
        ("live:check-rustc", build, linux, false, exit, vec!["bash", "libs/relax/compiler/tests/check_rustc/run.sh"], 4.0),
        // the test dependency check keys a crate's verdict by its own text and its dependencies'
        // interfaces: a body edit checks that crate again, not the one above it
        ("live:test-dep-keys", build, linux, false, exit, vec!["bash", "libs/relax/compiler/tests/test_dep_keys/run.sh"], 1.0),
        // a dependency's body Relax cannot compile (the fixture's own registry crate): its error is
        // printed once, each test that calls it fails with its one-line message, the run's end names it
        ("live:test-dep-gaps", build, linux, false, exit, vec!["bash", "libs/relax/compiler/tests/test_dep_gaps/run.sh"], 2.0),
        // a failed hot load is a warm restart and a ledger report, never a parked panic
        ("live:hot-fail", screen, linux, false, exit, vec!["python3", "tools/run/fixture/hot_fail.py"], 365.0),
        // the same on Windows, where a restart is another process under one parent
        ("live:hot-fail-windows", screen, windows, false, exit, ps("tools/run/fixture/hot_fail.ps1"), 180.0),
        // the apps in turn: the newest landings as live edits, measured (old landings' bugs are no
        // new landing's to clear, so a miss reports and does not fail the run), and a landing into
        // what makepad is built from (offer, click, back), under a WM every other run, which gates
        (REPLAY, screen, linux, true, Judge::Report, replay_cmd, replay_est),
        ("live:rebuild", screen, linux, true, exit, rebuild, 336.0),
    ];
    // a live shard on Linux builds the JIT its script runs first, in its own step: on a box whose
    // build was cold (every run after the JIT moved), the build ran inside the script's first
    // `cargo run`, past its wait for the program to start, and failed it (live:kinds,
    // live:edit-undone, 11-14). A step naming makepad-run also has the box build it before its
    // first shard ([`tool_first`]); this step is then a no-op
    let shard = |id: &str, kind, os, gui, judge, step: &[&str], secs: f64, dirs| {
        let build = (os == Os::Linux && id.starts_with("live:")).then(|| argv(&["cargo", "build", "--profile", "host", "-q", "-p", "makepad-run", "--bin", "makepad"]));
        Shard { id: id.to_string(), kind, os, gui, gpu: false, steps: build.into_iter().chain([argv(step)]).collect(), judge, est: if id == REPLAY { secs } else { timing(id).unwrap_or(secs) }, dirs, whole: false, cores: None }
    };
    // a tree without a row's file (a bisect's baseline) has no shard for it
    let mut out: Vec<Shard> = rows.into_iter().filter(|r| r.5.iter().find(|a| a.contains('/')).is_some_and(|f| tree.has(f))).map(|(id, kind, os, gui, judge, step, secs)| shard(id, kind, os, gui, judge, &step, secs, None)).collect();
    // Runner on Windows: its list, a live run and Stop, in real windows (a tree with the commercial apps)
    if tree.has("tools/run/fixture/runner_windows.ps1") && tree.has("apps/commercial/runner/Cargo.toml") {
        out.push(shard("live:runner-windows", screen, windows, true, exit, &ps("tools/run/fixture/runner_windows.ps1"), 240.0, Some(vec!["apps/commercial/runner".to_string()])));
    }
    out
}

/// Every shard of the sweep on `tree` (`devhub ci sweep`: background work alongside the gate,
/// never a gate): the JIT checks of every crate, the cross targets, every crate's tests, the
/// slices, the smoke scripts and the live replays. Its report lists the failures by crate.
/// `timing` gives a shard's measured seconds; `rotation` picks which smoke scripts must run on a
/// Mac this time (every third, shifting by one each run).
pub fn sweep_plan(tree: &Tree, timing: &dyn Fn(&str) -> Option<f64>, rotation: u64) -> Vec<Shard> {
    let (_apps, scripts) = discover(tree);
    let m = matrix(tree, &scripts);
    let own = jit_own_dirs(tree);
    // `test <package> <args>`: the JIT's own crates under cargo, release; every other crate under
    // the JIT, release with the checks, as `devhub test` runs it ([`crate::lease::JIT_TEST_PROFILE`])
    let test_step = |dir: &str, args: &[&str]| {
        let mut step = if own.contains(dir) { argv(&["cargo", "test", "--release", "-p", args[1]]) } else { jit(&[&["test", args[1]][..], &crate::lease::JIT_TEST_PROFILE[..]].concat()) };
        step.extend(args[2..].iter().map(|a| a.to_string()));
        step
    };
    let mut shards = Vec::new();
    let est = |id: &str, guess: f64| timing(id).unwrap_or(guess);
    // a package's dir (a package not found keeps its shard to its own pair)
    let dirs_of: BTreeMap<String, String> = tree.files.iter().filter(|f| f.ends_with("/Cargo.toml")).filter_map(|f| krate(tree, f)).map(|k| (k.package, k.dir)).collect();
    let dirs = |pkgs: &mut dyn Iterator<Item = &String>| -> Option<Vec<String>> { pkgs.map(|p| dirs_of.get(p).cloned()).collect() };
    let mut push = |id: String, kind: Kind, os: Os, gui: bool, steps: Vec<Vec<String>>, judge: Judge, guess: f64, dirs: Option<Vec<String>>| {
        let e = est(&id, guess);
        shards.push(Shard { id, kind, os, gui, gpu: kind == Kind::Test, steps, judge, est: e, dirs, whole: false, cores: None });
    };
    // JIT checks: every workspace member on Linux, in groups of about a minute
    let mut ms = members(tree);
    ms.sort_by(|a, b| a.package.cmp(&b.package));
    for (i, g) in groups(ms.iter().map(|k| (k.package.clone(), 4.0)).collect(), 60.0).into_iter().enumerate() {
        let steps = g.iter().map(|p| jit(&["check", p])).collect();
        push(format!("jit:{:02}", i + 1), Kind::Build, Os::Linux, false, steps, Judge::Check, 60.0, dirs(&mut g.iter()));
    }
    // the apps' own OS checks under the JIT on that OS (a Mac, Windows)
    for (target, os) in JIT_TARGETS.iter().filter(|(_, os)| *os != Os::Linux) {
        let Some(pkgs) = m.get(*target) else { continue };
        let tag = if *os == Os::Macos { "mjit" } else { "wjit" };
        for (i, g) in groups(pkgs.iter().map(|p| (p.clone(), 6.0)).collect(), 60.0).into_iter().enumerate() {
            let steps = g.iter().map(|p| jit(&["check", p])).collect();
            push(format!("{tag}:{:02}", i + 1), Kind::Build, *os, false, steps, Judge::Check, 60.0, dirs(&mut g.iter()));
        }
    }
    // the cross targets under cargo: one shard per target
    for (target, build, _) in TARGETS {
        if JIT_TARGETS.iter().any(|(t, _)| *t == target) {
            continue;
        }
        let Some(pkgs) = m.get(target) else { continue };
        let mut pkgs: Vec<&String> = pkgs.iter().collect();
        if build == Build::Lib {
            // web and Android check an app's lib: a package without one is not asked
            let libs: BTreeSet<String> = tree.files.iter().filter(|f| f.ends_with("/Cargo.toml")).filter_map(|f| krate(tree, f)).filter(|k| k.lib).map(|k| k.package).collect();
            pkgs.retain(|p| libs.contains(*p));
        }
        if pkgs.is_empty() {
            continue;
        }
        let mode = match build {
            Build::Bin => "bin",
            Build::Lib => "lib",
            Build::Std => "std",
        };
        let mut step = argv(&["bash", XCHECK, target, mode]);
        let read = dirs(&mut pkgs.iter().copied());
        step.extend(pkgs.into_iter().cloned());
        let os = if target.contains("-apple-") { Os::Macos } else { Os::Linux };
        push(format!("check:{target}"), Kind::Build, os, false, vec![step], Judge::Cargo, 60.0, read);
    }
    // the platform's own tests: one shard per test binary on Linux, a rotating third on Windows
    // (one box: the whole set would be most of a run's wall)
    let mut tests = 0u64;
    for k in members(tree).into_iter().filter(|k| TEST_DIRS.iter().any(|d| k.dir == *d || k.dir.starts_with(&format!("{d}/")))) {
        let lib = k.lib.then(|| ("lib".to_string(), vec!["--lib".to_string()]));
        let (feats, with) = test_features(tree, &k.dir, default_features(tree, &k));
        for (target, select) in lib.into_iter().chain(k.tests.iter().map(|t| (t.clone(), vec!["--test".to_string(), t.clone()]))) {
            let mut args = vec!["test", k.package.as_str()];
            args.extend(with.iter().map(String::as_str));
            args.extend(select.iter().map(String::as_str));
            let id = format!("test:{}:{target}", k.package);
            let long = timing(&id).is_some_and(|secs| secs > WINDOWS_TEST_MAX);
            // a target with no test that runs on an OS gets no shard there (it would pass on nothing)
            let files = test_files(tree, &k, &target);
            if crate_runs_on(tree, &k.dir, Os::Linux) && has_tests(tree, files.as_deref(), Os::Linux, &feats) {
                push(id, Kind::Test, Os::Linux, false, vec![test_step(&k.dir, &args)], Judge::Tests, 20.0, Some(vec![k.dir.clone()]));
            }
            if (tests + rotation) % 3 == 0 && !long && crate_runs_on(tree, &k.dir, Os::Windows) && has_tests(tree, files.as_deref(), Os::Windows, &feats) {
                push(format!("wtest:{}:{target}", k.package), Kind::Test, Os::Windows, false, vec![test_step(&k.dir, &args)], Judge::Tests, 60.0, Some(vec![k.dir.clone()]));
            }
            tests += 1;
        }
    }
    // every other crate of the workspace with tests (the commercial apps, libs, tools): its
    // `makepad test` (cargo for JIT-own crates), one step per crate, batched into shards of about
    // [`GROUP_SECS`] by their measured times; a GPU box only for crates that reach the HAL or a
    // GPU runtime; a rotating third of the batches on Windows too
    let mut extra: Vec<Shard> = Vec::new();
    let all = workspace_crates(tree);
    let gpu_dirs = gpu_reaching(tree, &all);
    let (mut on_gpu, mut plain) = (Vec::new(), Vec::new());
    let mut with_of: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for k in all.iter().filter(|k| !TEST_DIRS.iter().any(|d| k.dir == *d || k.dir.starts_with(&format!("{d}/")))) {
        let (feats, with) = test_features(tree, &k.dir, default_features(tree, k));
        let args: Vec<String> = [vec!["test".to_string(), k.package.clone()], with.clone()].concat();
        with_of.insert(k.package.clone(), with);
        let targets: Vec<String> = k.lib.then(|| "lib".to_string()).into_iter().chain(k.tests.iter().cloned()).collect();
        let files: Vec<Option<Vec<String>>> = targets.iter().map(|t| test_files(tree, k, t)).collect();
        let on = |os: Os| crate_runs_on(tree, &k.dir, os) && files.iter().any(|f| has_tests(tree, f.as_deref(), os, &feats));
        let item = (k.package.clone(), k.dir.clone(), timing(&format!("test:{}", k.package)).unwrap_or(GUESS_CRATE_SECS), on(Os::Linux), on(Os::Windows));
        let gpu = gpu_dirs.contains(&k.dir);
        if timing(&format!("failing:{}", k.package)).is_some() {
            // alone, under its own name
            let step = vec![test_step(&k.dir, &args.iter().map(String::as_str).collect::<Vec<_>>())];
            if item.3 {
                extra.push(Shard { id: format!("test:{}", k.package), kind: Kind::Test, os: Os::Linux, gui: false, gpu, steps: step.clone(), judge: Judge::Tests, est: item.2, dirs: Some(vec![k.dir.clone()]), whole: false, cores: None });
            }
            continue;
        }
        if gpu { on_gpu.push(item) } else { plain.push(item) }
    }
    for (tag, gpu, list) in [("gpu", true, on_gpu), ("cpu", false, plain)] {
        for (os, pre, keep) in [(Os::Linux, "test", 3usize), (Os::Windows, "wtest", 4)] {
            let items: Vec<(String, String, f64)> = list.iter().filter(|it| if keep == 3 { it.3 } else { it.4 }).map(|it| (it.0.clone(), it.1.clone(), it.2)).collect();
            let est: BTreeMap<String, (String, f64)> = items.iter().map(|(p, d, e)| (p.clone(), (d.clone(), *e))).collect();
            for (i, g) in groups(items.iter().map(|(p, _, e)| (p.clone(), *e)).collect(), GROUP_SECS).into_iter().enumerate() {
                if os == Os::Windows && (i as u64 + rotation) % 3 != 0 {
                    continue;
                }
                let steps = g.iter().map(|p| {
                    let args: Vec<String> = [vec!["test".to_string(), p.clone()], with_of[p].clone()].concat();
                    test_step(&est[p].0, &args.iter().map(String::as_str).collect::<Vec<_>>())
                }).collect();
                let secs: f64 = g.iter().map(|p| est[p].1).sum();
                let dirs = g.iter().map(|p| est[p].0.clone()).collect();
                extra.push(Shard { id: format!("{pre}:{tag}:{:02}", i + 1), kind: Kind::Test, os, gui: false, gpu, steps, judge: Judge::Tests, est: secs, dirs: Some(dirs), whole: false, cores: None });
            }
        }
    }
    // the checks a crate's ci.toml names: ignored lib tests, too heavy for its tests above, each
    // its own shard on Linux on every pass (`--ignored --exact`: a check that is gone fails)
    for k in all.iter().filter(|k| crate_runs_on(tree, &k.dir, Os::Linux)) {
        for name in conf_at(tree, &k.dir).checks {
            let id = format!("checks:{}:{}", k.package, name.rsplit("::").next().unwrap_or(&name));
            let with = test_features(tree, &k.dir, default_features(tree, k)).1;
            let mut args: Vec<&str> = vec!["test", &k.package];
            args.extend(with.iter().map(String::as_str));
            args.extend(["--lib", "--", "--ignored", "--exact", &name]);
            let est = timing(&id).unwrap_or(GUESS_CHECK_SECS);
            extra.push(Shard { id, kind: Kind::Test, os: Os::Linux, gui: false, gpu: gpu_dirs.contains(&k.dir), steps: vec![test_step(&k.dir, &args)], judge: Judge::Tests, est, dirs: Some(vec![k.dir.clone()]), whole: false, cores: None });
        }
    }
    // the runs a crate's ci.toml names: its program with those arguments, each its own shard on Linux on every pass, judged by its exit
    for k in all.iter().filter(|k| crate_runs_on(tree, &k.dir, Os::Linux)) {
        for line in conf_at(tree, &k.dir).runs {
            let id = format!("runs:{}:{}", k.package, line);
            let est = timing(&id).unwrap_or(GUESS_CHECK_SECS);
            let mut args: Vec<&str> = vec!["run", &k.package, "--"];
            args.extend(line.split_whitespace());
            let step = jit(&args);
            extra.push(Shard { id, kind: Kind::Test, os: Os::Linux, gui: false, gpu: gpu_dirs.contains(&k.dir), steps: vec![step], judge: Judge::Exit, est, dirs: Some(vec![k.dir.clone()]), whole: false, cores: None });
        }
    }
    // what runs through ci-leg: a tree from before it (a bisect's baseline) has none to ask
    if !tree.has("tools/ci_leg/Cargo.toml") {
        shards.extend(extra);
        return shards;
    }
    // the licensed slices
    for (app, roots) in slices(tree) {
        let read = dirs(&mut roots.iter());
        let roots = roots.join(",");
        push(format!("slice:{app}"), Kind::Build, Os::Linux, false, vec![ci_leg(&["slice", &app, &roots])], Judge::Exit, 40.0, read);
    }
    // the smoke scripts: any box with a display; every third (rotating) on a Mac
    for (i, sc) in scripts.iter().enumerate() {
        if sc.dir == "." {
            continue; // the workspace script: its checks and tests are the shards above
        }
        // a script may name its one OS (`// ci os: linux`); otherwise a rotating third on a Mac,
        // a third on Windows, the rest on any Linux or Mac box
        let pinned = tree.read(&sc.path).and_then(|text| pinned_os(&text));
        let os = pinned.unwrap_or(match (i as u64 + rotation) % 3 {
            0 => Os::Macos,
            1 => Os::Windows,
            _ => Os::Any,
        });
        let mut step = ci_leg(&["smoke", &sc.path, "--dir", &sc.dir]);
        if let Some(t) = &sc.target {
            step.extend(["--target".to_string(), t.clone()]);
        }
        push(format!("smoke:{}", sc.dir), Kind::Screen, os, true, vec![step], Judge::Exit, 30.0, Some(vec![sc.dir.clone()]));
    }
    // the live replays are [`live_replays`], which the CI run takes too. Only the sweep runs the
    // macOS one: `makepad run --allow-c` on a Mac, where dyld also binds a dependency to a loaded
    // image of its install name: the callback lookup's copy of the library must not answer the
    // native library's @rpath
    if tree.has("libs/relax/compiler/tests/allow_c_dylib/verify.py") {
        push("live:allow-c-dylib-macos".to_string(), Kind::Build, Os::Macos, false, vec![argv(&["python3", "libs/relax/compiler/tests/allow_c_dylib/verify.py"])], Judge::Exit, 120.0, None);
    }
    shards.extend(extra);
    shards.extend(live_replays(tree, timing, rotation));
    shards
}

// ---------------------------------------------------------------- which targets test anything

/// The source files of a crate's test target: the lib's `src` (its binaries' files left out), or
/// `tests/<name>.rs` with its `tests/<name>/` modules. None: not known (a `[[test]]` path elsewhere).
fn test_files(tree: &Tree, k: &Krate, target: &str) -> Option<Vec<String>> {
    let rs = |f: &&String| f.ends_with(".rs");
    if target == "lib" {
        let src = join(&k.dir, "src/");
        let (main, bins) = (join(&k.dir, "src/main.rs"), join(&k.dir, "src/bin/"));
        return Some(tree.files.iter().filter(|f| f.starts_with(&src) && **f != main && !f.starts_with(&bins)).filter(rs).cloned().collect());
    }
    let root = join(&k.dir, &format!("tests/{target}.rs"));
    if !tree.has(&root) {
        return None;
    }
    let sub = join(&k.dir, &format!("tests/{target}/"));
    Some(std::iter::once(root).chain(tree.files.iter().filter(|f| f.starts_with(&sub)).filter(rs).cloned()).collect())
}

/// The source files of `package`'s test target `test` (an integration target's own file first), or
/// with None every `.rs` file of its `src` (a lib's or a binary's unit tests). None: no such
/// package in the tree, or its target's files are not known.
pub(crate) fn target_files(tree: &Tree, package: &str, test: Option<&str>) -> Option<Vec<String>> {
    let k = workspace_crates(tree).into_iter().find(|k| k.package == package)?;
    match test {
        Some(t) => test_files(tree, &k, t),
        None => {
            let src = join(&k.dir, "src/");
            Some(tree.files.iter().filter(|f| f.starts_with(&src) && f.ends_with(".rs")).cloned().collect())
        }
    }
}

/// The features a plain build of the crate has: `default` and what it turns on.
fn default_features(tree: &Tree, k: &Krate) -> BTreeSet<String> {
    let doc = tree.read(&join(&k.dir, "Cargo.toml")).and_then(|t| parse_toml(&t).ok());
    let list = |name: &str| -> Vec<String> {
        doc.as_ref().and_then(|d| d.get_path(&["features", name])).and_then(Toml::as_array).unwrap_or(&[]).iter().filter_map(|v| v.as_str().map(str::to_string)).collect()
    };
    let (mut on, mut todo) = (BTreeSet::new(), list("default"));
    while let Some(f) = todo.pop() {
        // (`dep:x` and `x/y` turn on dependencies, not features of this crate)
        if f.contains(':') || f.contains('/') || !on.insert(f.clone()) {
            continue;
        }
        todo.extend(list(&f));
    }
    on
}

/// Whether a test target may run a test on `os`: a `#[test]` without `#[ignore]` whose `#[cfg]`s
/// and whose file's `#![cfg]` can hold there. False only when sure (no files known: true): a
/// target this misses runs none, which fails its shard ([`Judge::Tests`]).
fn has_tests(tree: &Tree, files: Option<&[String]>, os: Os, feats: &BTreeSet<String>) -> bool {
    let Some(files) = files else { return true };
    files.iter().any(|f| tree.read(f).is_some_and(|text| file_tests_on(&text, os, feats)))
}

fn file_tests_on(text: &str, os: Os, feats: &BTreeSet<String>) -> bool {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    // the file's own `#![cfg(..)]` (inner attributes come first, after comments)
    for l in lines.iter().filter(|l| !l.is_empty() && !l.starts_with("//")).take_while(|l| l.starts_with("#![")) {
        if let Some(p) = l.strip_prefix("#![cfg(").and_then(|r| r.strip_suffix(")]")) {
            if cfg_holds(p, os, feats) == Some(false) {
                return false;
            }
        }
    }
    let attr = |l: &str| l.starts_with("#[") || l.starts_with("//");
    (0..lines.len()).filter(|&i| lines[i] == "#[test]").any(|i| {
        // the test's attributes: the lines of attributes and comments around it
        let up = lines[..i].iter().rev().take_while(|l| attr(l));
        let down = lines[i + 1..].iter().take_while(|l| attr(l));
        let mut around = up.chain(down);
        !around.any(|l| l.starts_with("#[ignore") || l.strip_prefix("#[cfg(").and_then(|r| r.strip_suffix(")]")).is_some_and(|p| cfg_holds(p, os, feats) == Some(false)))
    })
}

/// A `cfg` predicate on a box of `os` with the crate's default features `feats`: None when it
/// depends on more than these.
fn cfg_holds(pred: &str, os: Os, feats: &BTreeSet<String>) -> Option<bool> {
    let pred = pred.trim();
    let args = |inner: &str| -> Vec<Option<bool>> {
        let (mut depth, mut start, mut out) = (0i32, 0usize, Vec::new());
        for (i, c) in inner.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                ',' if depth == 0 => {
                    out.push(cfg_holds(&inner[start..i], os, feats));
                    start = i + 1;
                }
                _ => {}
            }
        }
        if !inner[start..].trim().is_empty() {
            out.push(cfg_holds(&inner[start..], os, feats));
        }
        out
    };
    let call = |name: &str| pred.strip_prefix(name).map(str::trim_start).and_then(|r| r.strip_prefix('(')).and_then(|r| r.strip_suffix(')'));
    if let Some(inner) = call("not") {
        return cfg_holds(inner, os, feats).map(|b| !b);
    }
    if let Some(inner) = call("any") {
        let v = args(inner);
        return if v.contains(&Some(true)) { Some(true) } else if v.iter().all(|b| *b == Some(false)) { Some(false) } else { None };
    }
    if let Some(inner) = call("all") {
        let v = args(inner);
        return if v.contains(&Some(false)) { Some(false) } else if v.iter().all(|b| *b == Some(true)) { Some(true) } else { None };
    }
    let (key, value) = match pred.split_once('=') {
        Some((k, v)) => (k.trim(), Some(v.trim().trim_matches('"'))),
        None => (pred, None),
    };
    // (a test shard runs with the crate's default features: a test behind another never runs)
    if let ("feature", Some(f)) = (key, value) {
        return Some(feats.contains(f));
    }
    if os == Os::Any {
        return None;
    }
    let unix = os != Os::Windows;
    match (key, value) {
        ("unix", None) => Some(unix),
        ("windows", None) => Some(!unix),
        ("test", None) => Some(true),
        ("target_os", Some(v)) => Some(v == os.as_str()),
        ("target_family", Some(v)) => Some(v == if unix { "unix" } else { "windows" }),
        ("target_vendor", Some(v)) => Some(v == match os {
            Os::Macos => "apple",
            Os::Windows => "pc",
            _ => "unknown",
        }),
        // (the fleet's Linux and Windows boxes are x86_64, its Macs arm64)
        ("target_arch", Some(v)) => Some(v == if os == Os::Macos { "aarch64" } else { "x86_64" }),
        _ => None,
    }
}

// ---------------------------------------------------------------- judging a step

/// Compiler warnings in cargo's short format (`path:line:col: warning: ...`).
pub fn cargo_warnings(log: &str) -> Vec<String> {
    log.lines()
        .filter(|l| {
            let Some((head, _)) = l.split_once(": warning: ") else { return false };
            let mut parts = head.rsplitn(3, ':');
            let (col, line) = (parts.next(), parts.next());
            col.is_some_and(|c| c.bytes().all(|b| b.is_ascii_digit())) && line.is_some_and(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(|l| crate::proto::clean(l, 300))
        .collect()
}

/// `makepad check`'s errors count (`..., N errors`), when it printed one.
pub fn check_errors(log: &str) -> Option<u64> {
    log.lines().rev().find_map(|l| l.trim_end().strip_suffix(" errors").and_then(|h| h.rsplit([' ', ',']).next()).and_then(|n| n.parse().ok()))
}

/// The rows a fixture named failed, one `CI-FAILED <row id>: <why>` line each ([`judge`] names
/// them in a failed step's summary, ci_status.rs `error_lines` takes them as its errors): live_kinds
/// said only "exit 1", and the rustc errors its refused edits print by design stood as the leg's
/// errors, while the row that failed (`const_assoc`) was a line in a fixture's tail (11-18).
pub fn failed_rows(log: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in log.lines().filter_map(|l| l.trim_start().strip_prefix("CI-FAILED ")).map(|r| r.split_once(": ").map_or(r, |(id, _)| id).trim()) {
        if !id.is_empty() && !out.iter().any(|o| o == id) { out.push(id.to_string()); }
    }
    out
}

/// A step's verdict and summary from its exit code and output.
pub fn judge(judge: Judge, step: &str, exit: i32, log: &str) -> (bool, String) {
    if judge == Judge::Report && exit == 3 {
        return (true, log.lines().rev().find(|l| l.contains("pass rate")).unwrap_or(step).to_string());
    }
    if exit != 0 {
        let mut names = if judge == Judge::Tests { crate::lease::master::failed_names(log) } else { Vec::new() };
        names.extend(failed_rows(log));
        return (false, if names.is_empty() { format!("{step}: exit {exit}") } else { format!("{step}: exit {exit}: {}", names.join(", ")) });
    }
    match judge {
        Judge::Exit => (true, String::new()),
        Judge::Tests => match tests_passed(log) {
            0 => (false, format!("{step}: ran no tests")),
            _ => (true, String::new()),
        },
        Judge::Report => (true, log.lines().rev().find(|l| l.contains("pass rate")).unwrap_or("").to_string()),
        Judge::Cargo => {
            let w = cargo_warnings(log);
            if w.is_empty() {
                (true, String::new())
            } else {
                (false, format!("{step}: {} warning{}", w.len(), if w.len() == 1 { "" } else { "s" }))
            }
        }
        Judge::Check => match (check_errors(log), cargo_warnings(log).len()) {
            (Some(n), _) if n > 0 => (false, format!("{step}: {n} errors")),
            (_, 0) => (true, String::new()),
            (_, w) => (false, format!("{step}: {w} warning{}", if w == 1 { "" } else { "s" })),
        },
    }
}

/// The tests a test binary's run passed, from its `test result: ok. N passed; ...` lines.
pub fn tests_passed(log: &str) -> u64 {
    log.lines().filter_map(|l| l.trim().strip_prefix("test result: ")).filter_map(|r| r.split_once(". ")?.1.split_whitespace().next()?.parse::<u64>().ok()).sum()
}

/// A short name of a step for summaries: `check makepad-app-x`, `xcheck aarch64-apple-ios`.
fn step_name(step: &[String]) -> String {
    let words: Vec<&str> = step.iter().map(String::as_str).collect();
    match words.iter().position(|w| *w == "--") {
        Some(i) => words[i + 1..].iter().take(4).copied().collect::<Vec<_>>().join(" "),
        None if words.get(1) == Some(&XCHECK) => format!("xcheck {}", words.get(2).unwrap_or(&"")),
        None => words.iter().take(4).copied().collect::<Vec<_>>().join(" "),
    }
}

// ---------------------------------------------------------------- the run

/// The work a CI box lends to a run, in addition to its OS and capabilities.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BoxWork {
    All,
    /// Bench boxes reserve their quiet windows for timed work, lending only cross-target checks.
    ChecksOnly,
    /// A Linux guest checks the web and Android libs from a source snapshot, on either arch.
    VmChecks,
    /// Hot boxes lend only their OS's smoke and GUI shards.
    DisplayOnly,
}

/// A box the run can use: its OS, arch, display, GPU and the work its role lends.
#[derive(Clone, Debug, PartialEq)]
pub struct BoxInfo {
    pub node: String,
    pub os: Os,
    pub arch: String,
    pub gui: bool,
    /// it has a GPU (test shards need one: apps' GPU tests run on a real one)
    pub gpu: bool,
    /// it takes a lease on the separate CI tree
    pub ci: bool,
    /// All work, cross-target checks on a bench box, or display shards on a hot box.
    pub work: BoxWork,
    /// The targets its toolchain holds a std for ([`BoxWork::VmChecks`] takes no other's check).
    pub rust_targets: Vec<String>,
}

impl BoxInfo {
    /// This box as it takes shards now (`shows`: the scheduler would take a screen lease there,
    /// [`ci_shows`]): its display counts only while it shows one. Its capability (`gui`, a WM of
    /// ours there) stays as the run planned it: a dark display ends none of the run's screen
    /// shards, which wait for a box that shows one. A box whose WM had no output connected took
    /// the run's screen shards one after another, each ask 5 min in "no display": 31
    /// box-minutes of one run, and the WM smoke asked 9 times ungranted (11-27).
    fn shown(&self, shows: bool) -> BoxInfo {
        BoxInfo { gui: self.gui && shows, ..self.clone() }
    }

    fn needs_gui(s: &Shard) -> bool {
        s.gui || s.id.starts_with("smoke:")
    }

    pub fn fits(&self, s: &Shard) -> bool {
        let lends = match self.work {
            BoxWork::All => true,
            BoxWork::ChecksOnly => s.id.starts_with("check:"),
            BoxWork::VmChecks => s.id.strip_prefix("check:").is_some_and(|t| self.rust_targets.iter().any(|h| h == t)) && s.kind == Kind::Build && !s.steps.is_empty() && s.steps.iter().all(|step| matches!(step.as_slice(), [_, script, _, mode, ..] if script == XCHECK && mode == "lib")),
            BoxWork::DisplayOnly => Self::needs_gui(s),
        };
        lends && (s.kind != Kind::Ci || self.ci) && (s.os == Os::Any || s.os == self.os) && (!Self::needs_gui(s) || self.gui) && (s.os != Os::Any || self.os != Os::Windows) && (!s.gpu || self.gpu)
    }

    fn needs(&self, s: &Shard) -> String {
        let mut n = format!("os={},arch={}", self.os.as_str(), self.arch);
        if Self::needs_gui(s) {
            n.push_str(",gui=1");
        }
        if s.gpu {
            // (any GPU: the name contains "")
            n.push_str(",gpu=");
        }
        n
    }
}

/// A CI box: any but a user's, unless its lease.conf opts out (`slots.ci = 0`).
/// The allowed CI boxes that are up, dev on, with capabilities.
pub fn boxes(ctx: &Ctx) -> Vec<BoxInfo> {
    ci_boxes(ctx, BoxAvailability::Ready)
}

/// CI boxes that can return soon: down (caps as last heard), or awaiting the fleet toolchain.
/// A shard only they can take waits for them ([`no_box`]).
fn down_boxes(ctx: &Ctx) -> Vec<BoxInfo> {
    ci_boxes(ctx, BoxAvailability::Soon)
}

/// Whether `node` is up for CI work now: a worker asks nothing of a box that is down (its asks
/// sat "node down" in the queue and kept the run from ending, 11-04).
fn box_up(ctx: &Ctx, node: &str) -> bool {
    ctx.leases.nodes().iter().any(|n| n.name == node && n.up && n.dev)
}

/// `Remembered`: down since before this master started, as its last caps said ([`crate::lease::master::LeaseMaster::heard`]).
enum BoxAvailability { Ready, Soon, DevOff, Remembered }

fn ci_boxes(ctx: &Ctx, availability: BoxAvailability) -> Vec<BoxInfo> {
    let remembered = matches!(availability, BoxAvailability::Remembered);
    ctx.leases
        .nodes()
        .into_iter()
        .filter_map(|n| {
            let c = match n.caps.clone() {
                Some(c) if !remembered => c,
                None if remembered && !n.up => ctx.leases.heard(&n.name)?.1,
                _ => return None,
            };
            if crate::lease::sched::slots(&c, Kind::Ci) == 0 || c.role().users() {
                return None;
            }
            let os = Os::runner(&c);
            if os == Os::Any { return None; }
            let guest = c.os.eq_ignore_ascii_case("makepados");
            // (a guest that reports no toolchain has none to compare with the fleet's)
            if guest && (c.role() != crate::lease::Role::Pool || c.rustc.is_empty() || crate::lease::sched::slots(&c, Kind::Build) == 0) { return None; }
            // A box updating its toolchain counts as future capacity, just like a down box.
            let ready = n.up && !super::fleet_rustc(ctx, os.as_str()).is_some_and(|f| !c.rustc.is_empty() && c.rustc != f);
            let include = match availability {
                BoxAvailability::Ready => n.dev && ready,
                BoxAvailability::Soon => n.dev && !ready,
                BoxAvailability::DevOff => !n.dev,
                BoxAvailability::Remembered => n.dev,
            };
            if !include { return None; }
            if guest {
                return Some(BoxInfo { node: n.name, os, arch: c.arch.to_string(), gui: false, gpu: false, ci: false, work: BoxWork::VmChecks, rust_targets: c.rust_targets });
            }
            let work = match c.role() {
                crate::lease::Role::Bench => BoxWork::ChecksOnly,
                crate::lease::Role::Hot => BoxWork::DisplayOnly,
                _ => BoxWork::All,
            };
            // Reject older nodes' generic Wayland capability too: Linux boots belong to the
            // real WM session, even while the fleet is updating its capability probe.
            let gui = c.display.as_deref().is_some_and(|d| os != Os::Linux || d.strip_prefix("wm:makepad-wm-").is_some_and(|n| n.parse::<u32>().is_ok()));
            Some(BoxInfo { node: n.name, os, arch: c.arch.to_string(), gui, gpu: !c.gpus.is_empty(), ci: true, work, rust_targets: Vec::new() })
        })
        .collect()
}

struct Pool {
    proofs_collected: bool,
    shards: Vec<Shard>,
    state: Vec<CiShard>,
    /// a shard's lease is being asked for on that box
    reserved: Vec<Option<String>>,
    /// the boxes whose worker would take a shard but holds back while lane work is queued there
    /// (a sweep goes behind lanes): the run waits its turn there
    waits_turn: Vec<String>,
    stopped: bool,
    /// the lease priority of the run's shards
    prio: i32,
    /// how soon each shard goes ([`Urgency`])
    urgency: Vec<Urgency>,
    /// shards given the overdue verdict while their step still runs ([`OVERDUE_TIMES`])
    overdue: Vec<bool>,
    /// the run's id: a step that ends after its run did updates that run's record only
    run_id: String,
    sweep: bool,
    /// a sweep's newest leg tree ([`sweep_leg`])
    leg: Option<Arc<LegTree>>,
    /// per box, what its JIT build before its shards did ([`tool_first`])
    tools: Vec<(String, String)>,
    /// per box and lease kind, until when (wall ms) its worker asks for no shard of that kind
    /// ([`Self::past_wait`])
    rests: Vec<(String, Kind, u64)>,
}

impl Pool {
    fn finished(&self, i: usize) -> bool {
        matches!(self.state[i].state.as_str(), "ok" | "fail" | "incomplete" | crate::state::NOT_RUN | NO_VERDICT)
    }

    fn all_done(&self) -> bool {
        (0..self.state.len()).all(|i| self.finished(i))
    }

    /// A neutral shard leaves the others' verdict standing. A run of only neutral shards proves nothing.
    fn verdict(&self) -> Verdict {
        let neutral = |s: &CiShard| matches!(s.state.as_str(), crate::state::NOT_RUN | NO_VERDICT);
        if self.state.iter().any(|s| s.state == "fail") {
            Verdict::Fail
        } else if self.stopped || self.state.iter().any(|s| s.state != "ok" && !neutral(s)) || (!self.state.is_empty() && self.state.iter().all(neutral)) {
            Verdict::Incomplete
        } else {
            Verdict::Ok
        }
    }

    /// Whether shard `i` may go to this box: it fits, was not lost there too often, the box is still
    /// in the run, and after a failure it is another box of that OS.
    fn can(&self, b: &BoxInfo, i: usize) -> bool {
        let s = &self.state[i];
        b.fits(&self.shards[i]) && lost_on(s, &b.node) < LOST_TRIES && !self.out(&b.node) && (s.failed_on.is_empty() || (s.failed_on != b.node && s.failed_os == b.os.as_str()))
    }

    /// The shards of this run that failed on `node` and passed on another box.
    fn failed_only_on(&self, node: &str) -> usize {
        self.state.iter().filter(|s| s.state == "ok" && s.failed_on == node && s.kept.is_empty()).count()
    }

    /// Whether the run gets on: a shard runs, a worker asks a box for one (queued there, held back
    /// behind lane work included), or a worker that would take one waits its turn behind lane work
    /// ([`Pool::waits_turn`]). A run waits its turn for as long as that takes and is never ended
    /// for queueing: it ends as stalled only when nothing ran, asked or waited for [`STALLED`].
    /// With one Linux box, every leg waited 14 min behind lane asks there (11-18), and a longer
    /// queue would have ended the run.
    fn getting_on(&self) -> bool {
        !self.waits_turn.is_empty() || (0..self.shards.len()).any(|i| self.reserved[i].is_some() || self.state[i].state == "run")
    }

    /// Whether `node` is out of the run.
    fn out(&self, node: &str) -> bool {
        self.failed_only_on(node) >= BOX_OUT
    }

    /// Shard `i` failed on `node`. With no failure before and another box of that OS in the run it
    /// waits for that box (true); otherwise the failure stands.
    /// What shard `i`, ended `state` on `node`, comes to when devhub ended it (hung, its disk) and
    /// no second box asks for it ([`Self::second_box`]): devhub's verdict, not the code's. Its first
    /// such end has no verdict (no box of its OS could run it again), never a red; ended so on the
    /// second box too, it is a red, with both boxes' lines, for its owner to read (a deadlock reads
    /// the same), saying when both boxes were past their cores then. Four legs devhub ended hung on
    /// the one Linux CI box read as a red run and went to bisects (11-22). None: not devhub's end,
    /// or a failure of its own came first (that red stands).
    fn ended_by_devhub(&self, i: usize, node: &str, state: &'static str, summary: &str) -> Option<(&'static str, String)> {
        if state != "fail" || !summary.starts_with(ENDED_BY_DEVHUB) {
            return None;
        }
        let s = &self.state[i];
        if s.failed_on.is_empty() {
            return Some(("incomplete", format!("{summary}; no second box of its OS could run it: no verdict")));
        }
        if !s.failed_why.starts_with(ENDED_BY_DEVHUB) {
            return None;
        }
        let past = crate::lease::sched::PAST_CORES;
        let starved = if summary.contains(past) && s.failed_why.contains(past) { "; both boxes were past their cores then: a starved build, maybe no deadlock" } else { "" };
        let strip = |w: &str| w.strip_prefix(ENDED_BY_DEVHUB).unwrap_or(w).trim_start_matches(':').trim_start().to_string();
        Some(("fail", format!("{ENDED_BY_DEVHUB} on {} and on {node}{starved}: {}; on {}: {}", s.failed_on, strip(summary), s.failed_on, strip(&s.failed_why))))
    }

    fn second_box(&mut self, i: usize, node: &str, boxes: &[BoxInfo], why: &str, errors: Vec<String>) -> bool {
        if why.starts_with(crate::bucket::STOPPED_BY) { return false; }
        let Some(os) = boxes.iter().find(|b| b.node == node).map(|b| b.os.as_str()) else { return false };
        if !self.state[i].failed_on.is_empty() {
            return false;
        }
        let s = &mut self.state[i];
        s.failed_on = node.into();
        s.failed_os = os.into();
        if !boxes.iter().any(|b| self.can(b, i)) {
            let s = &mut self.state[i];
            s.failed_on.clear();
            s.failed_os.clear();
            return false;
        }
        let s = &mut self.state[i];
        s.state = "wait".into();
        s.failed_why = why.to_string();
        s.errors = errors;
        s.summary = format!("failed on {node}; asks a second box: {why}");
        true
    }

    /// The pending shard this box runs next: the most urgent ([`Urgency`]), then the longest. None
    /// while the box holds one of the run's shards (running there, or asked for there): one shard
    /// per box, and a shard queued on a busy box holds no other box. (A count of the run's shards
    /// across its boxes, boxes less two for a sweep, ran a sweep one shard at a time on the two CI
    /// boxes: the Linux box idled while a Windows shard waited in its queue, 11-03.)
    /// `held_back`: lane work holds this box's background asks back now ([`super::leg::background_block`]),
    /// as it does a test or screen shard's at the run's priority: a shard of the CI kind, which
    /// runs on the box's own CI slot beside lane work, goes first. (Each of four Linux boxes spent
    /// its turns on `live:` shards that sat 300 s each behind lane work and gave up, one after
    /// another, while 35 smoke shards never asked, 11-22.)
    fn next_for(&self, b: &BoxInfo, held_back: bool) -> Option<usize> {
        if (0..self.shards.len()).any(|i| self.reserved[i].as_deref() == Some(b.node.as_str()) || (self.state[i].state == "run" && self.state[i].node == b.node)) {
            return None;
        }
        // an ask that gave up here goes behind the rest: a whole-box shard on a busy box kept the
        // 31 shards that fit beside lane work waiting for 97 min (11-04)
        let gave_up = |i: usize| self.state[i].spans.iter().filter(|x| x.node == b.node && x.granted_ms == 0).count();
        let beside = |i: usize| held_back && self.shards[i].kind == Kind::Ci;
        let now = wall_ms();
        let rests = |i: usize| self.rests.iter().any(|(n, k, until)| *n == b.node && *k == self.shards[i].kind && *until > now);
        (0..self.shards.len())
            .filter(|&i| self.state[i].state == "wait" && self.reserved[i].is_none() && self.can(b, i) && !rests(i))
            .max_by(|&a, &c| beside(a).cmp(&beside(c)).then_with(|| gave_up(c).cmp(&gave_up(a))).then_with(|| (self.urgency[a], self.shards[a].est).partial_cmp(&(self.urgency[c], self.shards[c].est)).unwrap_or(std::cmp::Ordering::Equal)))
    }

    /// Shard `i`'s lease ask on `node` (asked at `asked_ms`) left the queue ungranted at `now_ms`: the
    /// shard goes back to the pool, and its summary says it waits for its turn
    /// ([`Self::refresh_waits`] names the boxes), or that its box went down; never the queue's reason
    /// for that ask, which no lease holds any more. One read as a live block after its lease had
    /// gone: "queued on <box>: L1905832 queued leaves its tree to L1905826 (gate of landq-fast, queued)" (11-27).
    fn ask_ended(&mut self, i: usize, node: &str, asked_ms: u64, now_ms: u64, down: bool) {
        self.reserved[i] = None;
        self.state[i].spans.push(CiSpan { node: node.into(), asked_ms, granted_ms: 0, ended_ms: now_ms });
        // its box went down: the ask goes, and the box is asked nothing until it is back
        self.state[i].summary = if down {
            format!("box down: {node}")
        } else {
            format!("waits for a box's turn (its ask on {node} left the queue after {} s)", now_ms.saturating_sub(asked_ms) / 1000)
        };
    }

    /// Shard `i`'s ask on `node` went back at once (after [`Self::ask_ended`]): what holds it there
    /// ends in `ms` at the soonest ([`crate::lease::sched::Sched::soonest_start`]; `u64::MAX`: no
    /// end of its own), past what is left of its [`QUEUE_WAIT`]. Another box takes it; this one
    /// asks for no shard of its kind until then, at most that wait (an estimate that ends sooner
    /// costs no more than the wait did), and takes one of another kind meanwhile. Shards sat
    /// their 5 min behind a box's live session or a gate's whole run and gave up 142 times in a
    /// day (11-27).
    fn past_wait(&mut self, i: usize, node: &str, ms: u64, now_ms: u64) {
        let kind = self.shards[i].kind;
        let wait = QUEUE_WAIT.as_millis() as u64;
        self.rests.retain(|(n, k, _)| !(n == node && *k == kind));
        self.rests.push((node.to_string(), kind, now_ms.saturating_add(ms.min(wait))));
        let ends = if ms == u64::MAX { "has no end of its own".to_string() } else { format!("ends in ~{} s by measure", ms.div_ceil(1000)) };
        self.state[i].summary = format!("waits for a box's turn (its ask on {node} went back at once: what holds it there {ends}, past its {} s wait)", QUEUE_WAIT.as_secs());
    }

    /// A waiting shard a box of `bs` can take now says it waits for its turn there, not what it
    /// said while none could: "waits for a box of linux (0 s)", written as a master restart had
    /// heard no node yet, stood for 80 min over shards four Linux boxes could take (11-22).
    fn refresh_waits(&mut self, bs: &[BoxInfo]) {
        for i in 0..self.shards.len() {
            if self.state[i].state != "wait" || self.reserved[i].is_some() || !self.state[i].summary.starts_with("waits for ") {
                continue;
            }
            let on: Vec<&str> = bs.iter().filter(|b| self.can(b, i)).map(|b| b.node.as_str()).collect();
            if !on.is_empty() {
                self.state[i].summary = format!("waits for a box's turn on {}: each runs or asks for one shard of the run at a time", on.join(", "));
            }
        }
    }
}

fn lost_on(s: &CiShard, node: &str) -> u32 {
    s.lost.iter().find(|(n, _)| n == node).map_or(0, |(_, k)| *k)
}

/// Lane work is queued for `node`: a lease that is no CI's names the box (`--node`), or holds it
/// reserved (`hold`). A sweep starts no shard there until that went: a shard holds its box through
/// all its steps (one of 12 steps kept a whole-box drain and an interactive screen lease waiting on
/// the Windows box, 11-04).
fn lane_queued_for(leases: &[crate::lease::sched::Lease], hold: Option<&str>, node: &str) -> bool {
    leases.iter().any(|l| l.state == crate::lease::sched::State::Queued && !l.req.ci() && (l.req.node.as_deref() == Some(node) || hold == Some(l.id.as_str())))
}

/// A shard the run ended without (it waited, or no box could finish it) says so at the end of its
/// log: every shard of a run has its output or a line saying why there is none. A shard still
/// running (a stopped run, an overdue step) writes its own end.
fn did_not_run(st: &CiShard, stopped: bool) -> Result<(), String> {
    let line = match st.state.as_str() {
        "ok" | "fail" | "run" | NO_VERDICT => return Ok(()),
        "wait" if stopped => format!("did not run: the run stopped while it waited ({})", st.summary),
        _ if !st.spans.iter().any(|s| s.granted_ms > 0) => format!("did not run: {}", st.summary),
        _ => format!("did not finish: {}", st.summary),
    };
    let mut f = std::fs::OpenOptions::new().append(true).create(true).open(st.log.as_str()).map_err(|e| format!("{}: {e}", st.log))?;
    writeln!(f, "{line}").map_err(|e| format!("{}: {e}", st.log))
}

/// The attempt in progress on `node` ends now.
fn close_span(s: &mut CiShard, node: &str) {
    // (a run a state from before these fields left on a box has no times: nothing to count)
    if s.granted_ms > 0 {
        let asked_ms = if s.asked_ms > 0 { s.asked_ms } else { s.granted_ms };
        s.spans.push(CiSpan { node: node.into(), asked_ms, granted_ms: s.granted_ms, ended_ms: wall_ms() });
    }
    s.asked_ms = 0;
    s.granted_ms = 0;
}

/// The boxes a shard has, besides those in the run ([`no_box`]): `down` (down or updating, each
/// with since when), `off` (dev off), `remembered` (down since before this master started, each
/// with since when: it does not wait for them).
struct Away<'a> {
    down: &'a [String],
    off: &'a [&'a str],
    remembered: &'a [String],
}

/// What becomes of a shard no box can take: a state and a summary, or None while it waits. `here`:
/// the boxes of its kind in the run now, `away` the others. `waited`: how long nothing else has
/// been running, `heard`: whether this master has heard its nodes, `gone`: a box that fits it is
/// away now (it may be the one that can).
fn no_box(shard: &Shard, s: &CiShard, here: &[&BoxInfo], away: &Away, out: &[String], waited: Duration, heard: bool, gone: bool) -> Option<(&'static str, String)> {
    let Away { down, off, remembered } = away;
    let kind = format!("{}{}", shard.os.as_str(), if BoxInfo::needs_gui(shard) { " with a display" } else { "" });
    if !heard {
        return None;
    }
    // its second box went away: the failure it has stands
    if !s.failed_on.is_empty() {
        return Some(("fail", s.failed_why.clone()));
    }
    if !here.is_empty() {
        let names = here.iter().map(|b| b.node.as_str()).collect::<Vec<_>>().join(", ");
        if here.iter().all(|b| out.contains(&b.node)) {
            return Some(("incomplete", format!("every box of {kind} is out of this run ({names}): their failures passed elsewhere")));
        }
        // every box here said it cannot run it: none ever will
        if s.summary.starts_with("unfit:") {
            if gone && waited < NO_BOX_WAIT {
                return None;
            }
            return Some(("fail", format!("no box can run it ({names}): {}", s.summary)));
        }
        let lost = s.lost.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ");
        return Some(("incomplete", format!("lost on {lost} ({})", s.summary)));
    }
    // the boxes that could take it are down: it does not run this round (its log says so)
    if !down.is_empty() {
        return (waited >= NO_BOX_WAIT).then(|| ("incomplete", format!("box down: {}, not back in {} min", down.join(", "), NO_BOX_WAIT.as_secs() / 60)));
    }
    let mut why = Vec::new();
    if !off.is_empty() { why.push(format!("{} dev off", off.join(", "))); }
    if !remembered.is_empty() { why.push(format!("box down: {}", remembered.join(", "))); }
    if why.is_empty() { why.push("none is set up".to_string()); }
    Some((crate::state::NOT_RUN, format!("no CI box takes {kind}: {}", why.join("; "))))
}

/// The box an earlier run ran this shard on, when it is down and no master since heard its caps
/// (down since before the caps were kept: the one Linux display box, down from 11-07, read "none
/// is set up" on 11-08 to 11-10): `node (it ran this shard last 11-07 01:00Z)`.
fn last_ran_down(ctx: &Ctx, shard: &str) -> Option<String> {
    let (node, at) = ctx.store.read(|d| d.ci.runs.iter().rev().find_map(|r| r.shards.iter().find(|s| s.id == shard && !s.node.is_empty()).map(|s| (s.node.clone(), r.started_ms))))?;
    let n = ctx.leases.nodes().into_iter().find(|n| node == n.name)?;
    if n.up || !n.dev || n.caps.is_some() || ctx.leases.heard(&node).is_some() { return None; }
    let t = makepad_civil_time::utc((at / 1000) as i64);
    Some(format!("{node} (it ran this shard last {:02}-{:02} {}Z)", t.month, t.day, t.hm()))
}

/// `node (since 11-07 16:27Z)`: since its caps last answered, when this master knows.
fn down_since(ctx: &Ctx, node: &str) -> String {
    match ctx.leases.heard(node) {
        Some((ms, _)) => {
            let t = makepad_civil_time::utc((ms / 1000) as i64);
            format!("{node} (since {:02}-{:02} {}Z)", t.month, t.day, t.hm())
        }
        None => node.to_string(),
    }
}

/// A run's shard states for the state document.
fn publish(ci: &mut Ci, pool: &Pool) {
    let run = if ci.slot(pool.sweep).as_ref().is_some_and(|r| r.id == pool.run_id) {
        ci.slot_mut(pool.sweep).as_mut()
    } else {
        ci.runs.iter_mut().rev().find(|r| r.id == pool.run_id && r.sweep == pool.sweep)
    };
    if let Some(r) = run {
        r.shards = pool.state.clone().into();
    }
}

fn publish_changed(ctx: &Ctx, pool: &Pool) {
    let changed = ctx.store.read(|d| {
        d.ci.slot(pool.sweep).as_ref().filter(|r| r.id == pool.run_id)
            .or_else(|| d.ci.runs.iter().rev().find(|r| r.id == pool.run_id && r.sweep == pool.sweep))
            .is_some_and(|r| r.shards != pool.state)
    });
    if changed {
        if let Err(e) = ctx.store.update(|d| publish(&mut d.ci, pool)) { eprintln!("devhub CI state: {e}"); }
    }
}

/// The run's critical path (the box that finished last, its shards in order), per-box load, and
/// where the wall went, all from the attempts the shards keep (a master restart loses none of them).
pub fn critical(state: &[CiShard], started_ms: u64, ended_ms: u64) -> (String, Vec<String>, String) {
    let secs = |ms: u64| ms as f64 / 1000.0;
    let mut per: BTreeMap<&str, Vec<(&str, &CiSpan)>> = BTreeMap::new();
    for s in state {
        for x in &s.spans {
            per.entry(x.node.as_str()).or_default().push((s.id.as_str(), x));
        }
    }
    let mut on_box: Vec<&CiSpan> = Vec::new();
    let mut queued = 0;
    let mut boxes = Vec::new();
    let mut last: Option<(&str, u64)> = None;
    for (node, v) in per.iter_mut() {
        v.sort_by_key(|(_, x)| x.granted_ms);
        let held: Vec<&CiSpan> = v.iter().map(|(_, x)| *x).filter(|x| x.granted_ms > 0).collect();
        let busy: u64 = held.iter().map(|x| x.ended_ms.saturating_sub(x.granted_ms)).sum();
        let waited: u64 = v.iter().map(|(_, x)| if x.granted_ms > 0 { x.granted_ms } else { x.ended_ms }.saturating_sub(x.asked_ms)).sum();
        queued += waited;
        boxes.push(format!("{node} {:.0} s busy, {} shards, {:.0} s queued", secs(busy), held.len(), secs(waited)));
        if let Some(end) = held.iter().map(|x| x.ended_ms).max() {
            if last.is_none_or(|(_, e)| end > e) {
                last = Some((node, end));
            }
        }
        on_box.extend(held);
    }
    let crit = last.map_or(String::new(), |(node, end)| {
        let shards = per[node].iter().filter(|(_, x)| x.granted_ms > 0).map(|(id, x)| format!("{id} {:.0} s", secs(x.ended_ms.saturating_sub(x.granted_ms)))).collect::<Vec<_>>();
        format!("{node} ends at {:.0} s: {}", secs(end.saturating_sub(started_ms)), shards.join(", "))
    });
    // the wall with no shard on any box
    on_box.sort_by_key(|x| x.granted_ms);
    let (mut covered, mut upto) = (0, started_ms);
    for x in &on_box {
        let (from, to) = (x.granted_ms.max(upto), x.ended_ms.max(upto));
        covered += to - from;
        upto = to;
    }
    let wall = ended_ms.saturating_sub(started_ms);
    let busy: u64 = on_box.iter().map(|x| x.ended_ms.saturating_sub(x.granted_ms)).sum();
    let fleet = format!("wall {:.0} s: {:.0} s on {} boxes ({:.1} at once), {:.0} s queued for leases, {:.0} s with nothing on any box", secs(wall), secs(busy), per.len(), if covered > 0 { busy as f64 / covered as f64 } else { 0.0 }, secs(queued), secs(wall.saturating_sub(covered)));
    (crit, boxes, fleet)
}

const ENDED_WITH_MASTER: &str = "ended with the master";

/// What every shard reads, whatever its crates: a change here is the JIT's too.
const SHARED_PATHS: [&str; 4] = ["Cargo.lock", "Cargo.toml", "tools/ci_leg", "tools/run"];
/// The crate whose closure the JIT is.
const JIT_DIR: &str = "tools/run";
/// Not read by any shard through the JIT.
const NOT_JIT: [&str; 2] = ["libs/devhub", "apps/devhub"];

/// The crates the JIT binary is built from: a change to one changes the JIT itself.
pub fn jit_binary_dirs(tree: &Tree) -> BTreeSet<String> {
    let mut dirs = super::roll::crate_dirs_from(JIT_DIR, &|p| tree.read(p));
    dirs.retain(|d| !NOT_JIT.iter().any(|n| under(d, n)));
    dirs
}

/// Crates compiled only into the JIT binary: closure(JIT_DIR) minus the union of the
/// closures of workspace members outside it that do not embed the JIT. Shared dependencies still test under the JIT.
pub fn jit_own_dirs(tree: &Tree) -> BTreeSet<String> {
    let read = |p: &str| tree.read(p);
    let jit = super::roll::crate_dirs_from(JIT_DIR, &read);
    let mut shared = BTreeSet::new();
    for k in workspace_crates(tree) {
        // Closures are transitive: a member already reached adds nothing.
        if !jit.contains(&k.dir) && !shared.contains(&k.dir) {
            let closure = super::roll::crate_dirs_from(&k.dir, &read);
            if closure.contains(JIT_DIR) { continue; }
            shared.extend(closure);
        }
    }
    jit.difference(&shared).cloned().collect()
}

/// Which shards' inputs a range of landings left alone.
pub(crate) struct Inputs {
    changed: Vec<String>,
    /// a changed path the JIT reads (its own crates, or what every shard reads)
    pub(crate) jit_changed: bool,
}

fn under(path: &str, dir: &str) -> bool {
    path == dir || (path.starts_with(dir) && path.as_bytes().get(dir.len()) == Some(&b'/'))
}

impl Inputs {
    /// None when the range cannot be read.
    pub(crate) fn between(repo: &Path, from: &Pair, to: &Pair) -> Option<Inputs> {
        let mut changed: Vec<String> = super::git(repo, &["diff", "--name-only", &from.work, &to.work]).ok()?.lines().map(str::to_string).collect();
        if from.main != to.main {
            let args = if from.main.is_empty() { vec!["ls-tree", "-r", "--name-only", &to.main] }
                else if to.main.is_empty() { vec!["ls-tree", "-r", "--name-only", &from.main] }
                else { vec!["diff", "--name-only", &from.main, &to.main] };
            changed.extend(super::git(&repo.join(COMMERCIAL), &args).ok()?.lines().map(|p| format!("{COMMERCIAL}/{p}")));
        }
        changed.retain(|p| !proof_path(p));
        changed.sort();
        changed.dedup();
        let jit = super::roll::crate_dirs(repo, JIT_DIR);
        let read_by_jit = |p: &String| jit.iter().any(|d| under(p, d)) && !NOT_JIT.iter().any(|d| under(p, d));
        // a document is no JIT input unless a source of its crate names it, as for proofs
        // ([`makepad_ci_merge::inert`]); the tree is read only when one changed
        let doc = |p: &String| makepad_ci_merge::doc_file(p);
        let code = changed.iter().any(|p| (read_by_jit(p) || SHARED_PATHS.iter().any(|d| under(p, d))) && !doc(p));
        let jit_changed = code || {
            let docs: Vec<&String> = changed.iter().filter(|p| read_by_jit(p) && doc(p)).collect();
            !docs.is_empty() && Tree::at(repo, to).map_or(true, |tree| {
                let crates: BTreeSet<String> = jit.iter().map(|d| d.trim_end_matches('/').to_string()).collect();
                makepad_ci_merge::inert_by_crate(docs.iter().map(|p| p.as_str()), &crates, false).iter().any(|(krate, files)| !named_in(&tree, krate, files).is_empty())
            })
        };
        Some(Inputs { changed, jit_changed })
    }
}

/// Both the executable plan and `ci plan` use the same pair-wide Mac decision. Full verification
/// is the weekly escape hatch; ordinary sweeps retain their rotations only for relevant changes.
fn arm_decision(ctx: &Ctx, pair: &Pair) -> super::arm::Decision {
    let (base, full) = ctx.store.read(|d| (
        d.verify.verified.iter().rev().find(|t| t.pair != *pair).map(|t| t.pair.clone()),
        d.verify.run.as_ref().is_some_and(|r| r.pair == *pair && r.diff == "all"),
    ));
    super::arm::classify(&ctx.repo, base.as_ref(), pair, full)
}

/// Leave classified Mac shards as explicit passes, outside the runnable candidates. Rotating
/// smoke scripts still run on x64; a script pinned to macOS cannot be moved to Linux. The Apple
/// cross-target checks go by their proofs: a bench Mac lends its quiet time to them only (the
/// user's call, 11-05).
fn arm_plan(tree: &Tree, shards: &mut Vec<Shard>, arm: &super::arm::Decision) -> Vec<Shard> {
    if arm.required { return Vec::new(); }
    let (_, scripts) = discover(tree);
    let mut skipped = Vec::new();
    shards.retain_mut(|s| {
        if s.os == Os::Any { s.os = Os::Linux; }
        if s.os != Os::Macos || s.id.starts_with("check:") { return true; }
        if let Some(dir) = s.id.strip_prefix("smoke:").filter(|d| !d.starts_with("macos:")) {
            let pinned = scripts.iter().find(|sc| sc.dir == dir).and_then(|sc| tree.read(&sc.path)).as_deref().and_then(pinned_os);
            if pinned != Some(Os::Macos) { s.os = Os::Linux; return true; }
        }
        skipped.push(s.clone());
        false
    });
    skipped
}

/// Resume all existing runs in their own slots before accepting requests.
pub fn start(ctx: &Arc<Ctx>) {
    // (a leg's probe goes on when its bucket's bisect thread asks it again: [`leg_probe`])
    let runs = ctx.store.read(|d| d.ci.run.iter().chain(d.ci.sweep_run.iter()).filter(|r| !r.id.ends_with(PROBE_RUN)).cloned().collect::<Vec<_>>());
    let mut slots = Vec::new();
    for run in runs {
        let (held, slot) = std::sync::mpsc::channel();
        let c = if run.checkout.is_empty() { ctx.clone() } else { calling_ctx(ctx, run.checkout.as_str().into()) };
        let _ = std::thread::Builder::new().name("devhub-ci".into()).spawn(move || {
            let one = run_slot(run.sweep).lock().unwrap_or_else(|e| e.into_inner());
            // a run stopped before the restart only finishes what runs (nothing new starts)
            run_stop(run.sweep).store(run.stopping, std::sync::atomic::Ordering::SeqCst);
            let _ = held.send(());
            let _ = gate_held(one, &c, &run.pair, run.dry, run.sweep, !run.checkout.is_empty(), run.own_tests, None);
        });
        slots.push(slot);
    }
    for slot in slots { let _ = slot.recv(); }
    RESUMED.store(true, std::sync::atomic::Ordering::Release);
}

/// Set once [`start`] has the runs of a previous master in their slots: a bucket run waits for it,
/// or it would take the slot of the run it adopts.
static RESUMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The rolling runs: neither the sweep nor a calling checkout's run.
fn rolling(r: &CiRun) -> bool {
    !r.sweep && !r.dry && r.checkout.is_empty()
}

/// The newest rolling run's start and pair: the CI bucket's last run when its ledger has none
/// newer (the bucket that asked for it ended with a master; the run went on).
pub fn last_rolling(d: &crate::state::Doc) -> Option<(u64, Pair)> {
    newest_rolling(d).map(|r| (r.started_ms, r.pair.clone()))
}

fn newest_rolling(d: &crate::state::Doc) -> Option<&CiRun> {
    d.ci.run.iter().chain(&d.ci.runs).filter(|r| rolling(r)).max_by_key(|r| r.started_ms)
}

/// A sweep leg's tree when it is not the sweep's own ([`sweep_leg`]).
struct LegTree {
    pair: Pair,
    /// holds the Cargo.lock the leg ships: the one its rolling run shipped
    dir: PathBuf,
    tree: Tree,
}

/// Where a sweep leg runs: the newest rolling run's pair when the sweep's own is older (on both
/// repos an ancestor of it) and that tree still has every crate the leg tests, with the
/// Cargo.lock that run shipped. A box that ran that run has its tree built, so the leg builds
/// nothing new there, and it tests code as new as the rolling runs do. Sweep 140's legs started
/// a median 41 landings (4.6 h) behind work: a Windows leg re-found a hang fixed 73 min before,
/// and each switch of a box's CI tree between the two pairs rebuilt for ~10 min. None: its own.
fn sweep_leg(ctx: &Ctx, own: &Pair, dir: &Path, shard: &Shard, pool: &Mutex<Pool>) -> Option<Arc<LegTree>> {
    let (pair, run_id) = ctx.store.read(|d| newest_rolling(d).map(|r| (r.pair.clone(), r.id.clone())))?;
    if pair == *own {
        return None;
    }
    let known = pool.lock().unwrap().leg.clone().filter(|l| l.pair == pair);
    let leg = match known {
        Some(leg) => leg,
        None => {
            let leg = Arc::new(leg_tree(ctx, own, dir, &pair, &ctx.logs("ci").join(run_id.as_str()).join("Cargo.lock"))?);
            pool.lock().unwrap().leg = Some(leg.clone());
            leg
        }
    };
    units_of(shard).iter().all(|u| leg.tree.has(&format!("{}/Cargo.toml", u.dir))).then_some(leg)
}

/// The leg tree of `pair` for a sweep at `own` whose logs are `dir`, with `lock` (its rolling
/// run's) kept beside them; None when `pair` does not descend from `own` or the lock is gone.
fn leg_tree(ctx: &Ctx, own: &Pair, dir: &Path, pair: &Pair, lock: &Path) -> Option<LegTree> {
    let descends = crate::gitread::is_ancestor(&ctx.repo, &own.work, &pair.work)
        && (own.main == pair.main || crate::gitread::is_ancestor(&ctx.commercial(), &own.main, &pair.main));
    if !descends {
        return None;
    }
    let at = leg_dir(dir, pair);
    if !at.join("Cargo.lock").exists() {
        std::fs::create_dir_all(&at).ok()?;
        std::fs::copy(lock, at.join("Cargo.lock")).ok()?;
    }
    Some(LegTree { pair: pair.clone(), dir: at, tree: Tree::at(&ctx.repo, pair).ok()? })
}

/// Where a sweep keeps the Cargo.lock of a leg pair.
fn leg_dir(dir: &Path, pair: &Pair) -> PathBuf {
    dir.join(format!("at-{}", pair.short().replace(',', "-")))
}

/// Input digests by leg pair ([`Pair::rev`]); None: they could not be read (its legs prove nothing).
type LegDigests = BTreeMap<String, Option<Digests>>;

/// The input digests of `units` at each pair a leg of `state` ran other than the run's: what a
/// leg's proof names.
fn leg_digests(ctx: &Ctx, run: &Pair, dir: &Path, units: &[Unit], state: &[CiShard], have: &mut LegDigests) {
    for at in state.iter().map(|s| &s.at).filter(|at| !at.work.is_empty() && *at != run) {
        if have.contains_key(&at.rev()) {
            continue;
        }
        let read = Tree::at(&ctx.repo, at).and_then(|tree| {
            let lock = std::fs::read_to_string(leg_dir(dir, at).join("Cargo.lock")).map_err(|e| format!("its Cargo.lock: {e}"))?;
            let here: Vec<Unit> = units.iter().filter(|u| tree.has(&format!("{}/Cargo.toml", u.dir))).cloned().collect();
            Digests::with_lock(&tree, &here, lock)
        });
        if let Err(e) = &read {
            ctx.store.event("ci", Sev::Warn, format!("ci {}: the inputs at {}: {e}; its legs there prove nothing", run.short(), at.short()), None);
        }
        have.insert(at.rev(), read.ok());
    }
}

/// A finished rolling run of `tip` started at or after `since`, unless its master ended it.
fn judged<'a>(ci: &'a Ci, tip: &Pair, since: u64) -> Option<&'a CiRun> {
    ci.runs.iter().rev().find(|r| rolling(r) && r.pair == *tip && r.started_ms >= since && r.ended_ms > 0 && r.critical != ENDED_WITH_MASTER && matches!(r.verdict.as_str(), "ok" | "fail" | "incomplete"))
}

/// One full CI run on the bucket's tip, waiting for any manual or resumed run first. A bucket run
/// a previous master started (adopted from its `.log.run`) answers from that run's verdict: the
/// run itself outlived the master and went on in its slot.
pub fn ci(repo: PathBuf) -> crate::bucket::Run {
    Arc::new(move |base_pin, tip_pin, log| {
        // CI runs work and main
        let tip = &tip_pin.pair();
        let Some(ctx) = super::ctx() else {
            return crate::bucket::Outcome { tip: None, ok: false, failing: Vec::new(), log: String::new(), summary: "CI incomplete: master not started".into(), no_verdict: Some("the master has not started".into()) };
        };
        let ctx = calling_ctx(ctx, repo.clone());
        while !RESUMED.load(std::sync::atomic::Ordering::Acquire) { std::thread::sleep(Duration::from_millis(200)); }
        // the bucket's start, its log's name (none: a run asked outside a bucket)
        let since = crate::bucket::log_started(log);
        if let (Some(since), Some(base)) = (since, base_pin) {
            if let Err(e) = crate::bucket::save_run(log, std::process::id(), since, base, tip_pin) {
                ctx.store.event("ci", Sev::Warn, format!("ci bucket {}: noting its run: {e}", tip.short()), None);
            }
        }
        // The shared slot stays locked through the verdict and proof publication.
        let (verdict, legs) = {
            let one = run_slot(false).lock().unwrap_or_else(|e| e.into_inner());
            match since.and_then(|since| ctx.store.read(|d| judged(&d.ci, tip, since).map(|r| (match r.verdict.as_str() { "ok" => Verdict::Ok, "fail" => Verdict::Fail, _ => Verdict::Incomplete }, r.shards.iter().map(CiShard::leg).collect::<Vec<_>>())))) {
                Some(judged) => judged,
                None => {
                    run_stop(false).store(false, std::sync::atomic::Ordering::SeqCst);
                    gate_held(one, &ctx, tip, false, false, false, false, None)
                }
            }
        };
        bucket_log(tip, verdict, &legs, log)
    })
}

/// The CI bucket's run (or a leg's probe) as its log says it: the verdict, then each leg's line, its
/// first error lines and its verdict as the bucket reads a unit's (GATEUNIT): a row's passed legs
/// close their reds, and a failed one's errors are its own lines (their files name who touched them).
/// A leg the arm64 classification skipped did not run, and passes nothing. A failed leg's log is
/// kept beside the bucket's ([`keep_leg_log`], `GATEKEPT <leg> :: <file>`).
fn bucket_log(tip: &Pair, verdict: Verdict, legs: &[crate::state::Leg], log: &Path) -> crate::bucket::Outcome {
    let replay_leg = legs.iter().find(|l| l.name == REPLAY && matches!(l.state.as_str(), "ok" | "fail") && !l.log.is_empty());
    let replay = replay_leg.map(|l| read_replay_reds(&Path::new(l.log.as_str()).with_extension("replay.json"))).transpose();
    let trouble = replay.as_ref().err().cloned();
    let replay = replay.ok().flatten().flatten();
    let mut outcome = bucket_outcome(verdict, legs, log, replay.as_ref());
    let summary = &mut outcome.summary;
    let mut text = format!("CI {}: {summary}\n", tip.short());
    if let Some(e) = trouble { text.push_str(&format!("CI replay bucket evidence: {e}\n")); }
    let mut kept_units = BTreeMap::new();
    for leg in legs {
        text.push_str(&format!("{} {}: {} ({})\n", leg.state, leg.name, leg.summary, leg.log));
        for error in &leg.errors { text.push_str(&format!("{error}\n")); }
        let replay = replay.as_ref().filter(|_| leg.name == REPLAY);
        let mut kept_path = None;
        if leg.state == "fail" && !leg.log.is_empty() {
            match keep_leg_log(log, Path::new(leg.log.as_str())) {
                Ok(kept) => {
                    kept_path = Some(kept.display().to_string());
                    if replay.is_none_or(|r| r.run_red || r.reds.is_empty()) {
                        kept_units.insert(leg.name.to_string(), kept.display().to_string());
                        text.push_str(&format!("GATEKEPT {} :: {}\n", leg.name, kept.display()));
                    }
                }
                Err(e) => text.push_str(&format!("its log is not kept: {e}\n")),
            }
        }
        if let Some(r) = replay {
            let app = &r.app;
            let mut failing = BTreeSet::new();
            if leg.state == "fail" {
                if r.run_red || r.reds.is_empty() { text.push_str(&format!("GATEUNIT fail {REPLAY}\n")); }
                for red in &r.reds {
                    let key = red.key(app);
                    if let Some(kept) = &kept_path {
                        kept_units.insert(key.clone(), kept.clone());
                        text.push_str(&format!("GATEKEPT {key} :: {kept}\n"));
                    }
                    text.push_str(&format!("GATEREPLAY {key} {} {}\nGATEUNIT fail {key}\n", red.id, red.sha));
                    failing.insert(key);
                }
            } else {
                text.push_str(&format!("GATEUNIT ok {REPLAY}\n"));
            }
            if let Some(dir) = Path::new(leg.log.as_str()).parent() {
                match read_replay_json(&dir.join(format!("replay-window-{app}.json"))) {
                    Ok(Some(v)) => if let Some(rows) = decode_replay_rows(&v) {
                        for (id, row) in rows {
                            let key = format!("replay:{app}:{}", &id[..12]);
                            if row.result == "pass" && !failing.contains(&key) { text.push_str(&format!("GATEUNIT ok {key}\n")); }
                        }
                    },
                    Err(e) => text.push_str(&format!("CI replay window: {e}\n")),
                    Ok(None) => {}
                }
            }
            continue;
        }
        let ran = leg.state == "fail" || (leg.state == "ok" && !leg.summary.starts_with(ARM_SKIPPED));
        if ran { text.push_str(&format!("GATEUNIT {} {}\n", leg.state, leg.name)); }
    }
    if let Err(e) = crate::bucket::write_unit_kept_index(log, kept_units).and_then(|_| std::fs::write(log, text)) {
        summary.push_str(&format!("; log: {e}"));
    }
    outcome
}

/// A failed leg's log, kept whole beside the bucket's log (`<log>.keep/<its file>`) for as long as
/// that is: the run's own log directory goes with the runs past the last 40 ([`prune_runs`]), and
/// a bisect's leg probes made 40 in six minutes. A `live:replay` red stood 21 h with "origin
/// unknown", its log gone before anyone read why it exited 1 (11-24). A leg's log ran to 1 MB.
fn keep_leg_log(log: &Path, leg_log: &Path) -> std::io::Result<PathBuf> {
    let name = leg_log.file_name().ok_or_else(|| std::io::Error::other(format!("{}: no file name", leg_log.display())))?;
    let dir = log.with_extension("keep");
    std::fs::create_dir_all(&dir)?;
    let kept = dir.join(name);
    std::fs::copy(leg_log, &kept)?;
    Ok(kept)
}

/// What a leg the arm64 classification skipped says ([`arm_plan`]).
const ARM_SKIPPED: &str = "arm64: skipped (";

/// The suffix of a leg probe's run id ([`leg_probe`]).
const PROBE_RUN: &str = "-probe";

/// Why a probe's leg runs, in its log.
const PROBE_WHY: &str = "probe: once more at the tip it failed at";

// GATEREPLAY in the original bucket log carries the provenance even after CI prunes its run.
struct ReplayTarget<'a> {
    key: &'a str,
    id: &'a str,
    sha: &'a str,
    rotation: u64,
}

impl<'a> ReplayTarget<'a> {
    fn read(spec: &'a str) -> Option<Self> {
        let mut words = spec.split_whitespace();
        let (key, id, sha) = (words.next()?, words.next()?, words.next()?);
        let (app, prefix) = key.strip_prefix("replay:")?.split_once(':')?;
        let rotation = REPLAY_APPS.iter().position(|a| *a == app)? as u64;
        (words.next().is_none() && prefix.len() == 12 && id.starts_with(prefix) && id.len() == 64
            && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) && crate::state::hex40(sha))
            .then_some(Self { key, id, sha, rotation })
    }

    fn result(&self, legs: &[crate::state::Leg]) -> Result<String, String> {
        let leg = legs.iter().find(|l| l.name == REPLAY && matches!(l.state.as_str(), "ok" | "fail" | NO_VERDICT)).ok_or("replay did not complete")?;
        let app = REPLAY_APPS[self.rotation as usize];
        let dir = Path::new(leg.log.as_str()).parent().ok_or("missing replay run directory")?;
        let rows = read_replay_json(&dir.join(format!("replay-window-{app}.json")))?.and_then(|v| decode_replay_rows(&v))
            .ok_or("no valid window from the probe (absent or old driver)")?;
        self.observed(&rows).map(str::to_string).ok_or_else(|| "original step absent from the probe".into())
    }

    fn observed<'w>(&self, rows: &'w ReplayWindow) -> Option<&'w str> {
        rows.get(self.id).filter(|row| row.sha == self.sha).map(|row| row.result.as_str())
    }
}

/// The CI bucket's probe of one red leg at its red tip: the leg alone, in the rolling slot as a dry
/// run (no inbox line of its own, and never the bucket's verdict: [`rolling`]), with the rotation
/// of the run it failed in, whatever proof or classification would keep it. A leg no plan at the
/// tip has gets no verdict. The bucket asks it once per new red: a red the leg does not repeat goes
/// to its owner as flaky, never to a landing (the smoke reds went to nobody, 11-17).
pub fn leg_probe(repo: PathBuf) -> crate::bucket::Probe {
    Arc::new(move |leg, _base, tip_pin, log, _needed| {
        let tip = tip_pin.pair();
        let Some(ctx) = super::ctx() else {
            return crate::bucket::Outcome { tip: None, ok: false, failing: Vec::new(), log: log.display().to_string(), summary: "CI incomplete: master not started".into(), no_verdict: Some("the master has not started".into()) };
        };
        let target = ReplayTarget::read(leg);
        if leg.starts_with("replay:") && target.is_none() {
            let why = format!("no full landing SHA and fingerprint from the original red evidence for {leg}");
            let _ = std::fs::write(log, &why);
            return crate::bucket::Outcome { tip: None, ok: false, failing: Vec::new(), log: log.display().to_string(), summary: why.clone(), no_verdict: Some(why) };
        }
        let ctx = calling_ctx(ctx, repo.clone());
        while !RESUMED.load(std::sync::atomic::Ordering::Acquire) { std::thread::sleep(Duration::from_millis(200)); }
        let (verdict, legs) = {
            let one = run_slot(false).lock().unwrap_or_else(|e| e.into_inner());
            run_stop(false).store(false, std::sync::atomic::Ordering::SeqCst);
            gate_held(one, &ctx, &tip, true, false, false, false, Some(leg))
        };
        let mut outcome = bucket_log(&tip, verdict, &legs, log);
        if let Some(target) = target {
            let observed = target.result(&legs).and_then(|result| {
                std::fs::OpenOptions::new().append(true).open(log).and_then(|mut f| writeln!(f, "GATEREPLAY-RESULT {} {result}", target.key))
                    .map_err(|e| format!("record probe evidence: {e}"))?;
                Ok(result)
            });
            match observed.as_deref() {
                Ok("pass" | "fail") => {
                    outcome.ok = observed.as_deref() == Ok("pass");
                    outcome.failing = if outcome.ok { Vec::new() } else { vec![target.key.into()] };
                    outcome.no_verdict = None;
                }
                Ok(result) => outcome.no_verdict = Some(format!("{} was {result} on the probe", target.key)),
                Err(why) => outcome.no_verdict = Some(why.clone()),
            }
        }
        outcome
    })
}

/// The shard of leg `id` in every plan of `tree` (a run's, its live replays, a sweep's and its
/// tests'), at `rotation` (which replay app, which Windows tests).
pub(crate) fn leg_shard(tree: &Tree, id: &str, timing: &dyn Fn(&str) -> Option<f64>, rotation: u64) -> Option<Shard> {
    plan(tree, timing, rotation).into_iter().chain(live_replays(tree, timing, rotation)).find(|s| s.id == id)
        .or_else(|| sweep_plan(tree, timing, rotation).into_iter().chain(test_shards(tree, timing)).find(|s| s.id == id))
}

/// How far the CI bucket's run is, on its board line ([`crate::bucket::progress`]): its log is
/// written as the run ends, so the line says its shards' count by state and where their logs are
/// (a daily run read as wedged for hours, its named log not there yet, 11-22). None: no run going.
pub fn bucket_progress() -> Option<String> {
    let ctx = super::ctx()?;
    let run = ctx.store.read(|d| d.ci.slot(false).clone())?;
    if run.ended_ms != 0 {
        return None;
    }
    let count = |st: &str| run.shards.iter().filter(|s| s.state == st).count();
    let ended = run.shards.len() - count("run") - count("wait");
    Some(format!("its log is written as it ends; {ended} of {} shards ended ({} ok, {} failed, {} no verdict), {} running, {} waiting; their logs in {}",
        run.shards.len(), count("ok"), count("fail"), count(NO_VERDICT), count("run"), count("wait"), ctx.logs("ci").join(run.id.as_str()).display()))
}

/// The CI bucket's run: [`ci`], then the tests of the crates that changed ([`own_tests_after`]),
/// unless someone stopped it.
pub fn regression(repo: PathBuf) -> crate::bucket::Run {
    let run = ci(repo.clone());
    Arc::new(move |base, tip, log| {
        let outcome = run(base, tip, log);
        if let (Some(ctx), false) = (super::ctx(), run_stop(false).load(std::sync::atomic::Ordering::SeqCst)) {
            own_tests_after(&calling_ctx(ctx, repo.clone()), &tip.pair());
        }
        outcome
    })
}

/// A run's verdict and legs as a bucket's: only a leg that failed is a failure. Legs that did not
/// run say so with their reason, and a run with nothing else against it has no verdict (stopped
/// CI runs read FAILED with their unrun legs as the failures: a regression hunt for nothing, 11-04).
fn bucket_outcome(verdict: Verdict, legs: &[crate::state::Leg], log: &Path, replay: Option<&ReplayReds>) -> crate::bucket::Outcome {
    let count = |st: &str| legs.iter().filter(|l| l.state == st).count();
    let (ok, fail, not_run, neutral) = (count("ok"), count("fail"), count(crate::state::NOT_RUN), count(NO_VERDICT));
    let word = match verdict { Verdict::Ok => "ok", Verdict::Fail => "fail", Verdict::Incomplete => "incomplete" };
    let summary = format!("{} shards: {ok} ok, {fail} fail, {} incomplete, {not_run} not run, {neutral} no verdict; {word}", legs.len(), legs.len() - ok - fail - not_run - neutral);
    let mut failing = Vec::new();
    for leg in legs.iter().filter(|l| l.state == "fail") {
        if let Some(r) = replay.filter(|_| leg.name == REPLAY) {
            // "The existing run-level reds stay: a broken build, a failed control, exit 1 when nothing was judged without a tree skip."
            if r.run_red || r.reds.is_empty() { failing.push(leg.name.to_string()); }
            failing.extend(r.reds.iter().map(|red| red.key(&r.app)));
        } else {
            failing.push(leg.name.to_string());
        }
    }
    let no_verdict = (verdict != Verdict::Ok && failing.is_empty()).then(|| match legs.iter().find(|l| l.state != "ok" && l.state != NO_VERDICT)
        .or_else(|| legs.iter().find(|l| l.state == NO_VERDICT)) {
        Some(l) => format!("{} of {} shards have no verdict, {}: {}", legs.len() - ok, legs.len(), l.name, l.summary),
        None => "the run ended before its shards: see ci events".to_string(),
    });
    crate::bucket::Outcome { tip: None, ok: verdict == Verdict::Ok, failing, log: log.display().to_string(), summary, no_verdict }
}

fn gate_for(ctx: &Arc<Ctx>, pair: &Pair, dry: bool, sweep: bool, calling: bool) -> (Verdict, Vec<crate::state::Leg>) {
    let one = run_slot(sweep).lock().unwrap_or_else(|e| e.into_inner());
    run_stop(sweep).store(false, std::sync::atomic::Ordering::SeqCst);
    gate_held(one, ctx, pair, dry, sweep, calling, false, None)
}

/// What the own-units run goes for next, and whether its thread is up.
struct OwnTests {
    tip: Option<Pair>,
    going: bool,
}
static OWN_TESTS: Mutex<OwnTests> = Mutex::new(OwnTests { tip: None, going: false });

/// A regression run ended at `tip`: the crates whose own files changed get their tests, in the
/// sweep's slot. Crate tests ran only in sweeps, so a landing that broke one went unseen until the
/// next sweep (none of regression runs 141 to 147 tested a crate). One at a time: the newest tip
/// wins, and the tips a run did not get to are skipped, so runs never pile up; a sweep goes first
/// (it runs these first anyway).
fn own_tests_after(ctx: &Arc<Ctx>, tip: &Pair) {
    let mut own = OWN_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    own.tip = Some(tip.clone());
    if std::mem::replace(&mut own.going, true) {
        return;
    }
    drop(own);
    let ctx = ctx.clone();
    let spawned = std::thread::Builder::new().name("devhub-ci-own".into()).spawn(move || loop {
        let one = run_slot(true).lock().unwrap_or_else(|e| e.into_inner());
        let tip = {
            let mut own = OWN_TESTS.lock().unwrap_or_else(|e| e.into_inner());
            let tip = own.tip.take();
            own.going = tip.is_some();
            tip
        };
        let Some(tip) = tip else { return };
        run_stop(true).store(false, std::sync::atomic::Ordering::SeqCst);
        let _ = gate_held(one, &ctx, &tip, true, true, false, true, None);
    });
    if spawned.is_err() {
        OWN_TESTS.lock().unwrap_or_else(|e| e.into_inner()).going = false;
    }
}

/// The units a run of [`own_tests_after`] takes, of what the plan's digests left to run: its own
/// crate's files changed since its proof ([`Urgency::Own`]) or it has no proof at all
/// ([`Urgency::New`]: a new crate, or one whose proof a merge lost, which no later change names), a
/// box of the run can take it, and the same inputs did not fail already (they would fail again
/// every run, until their crate changes).
fn own_tests_picked(shards: Vec<Shard>, urgency: &BTreeMap<String, Urgency>, fits: &dyn Fn(&Shard) -> bool, failed_as_is: &dyn Fn(&Shard) -> bool) -> Vec<Shard> {
    shards.into_iter().filter(|s| matches!(urgency.get(&s.id), Some(Urgency::Own | Urgency::New)) && fits(s) && !failed_as_is(s)).collect()
}

/// The inputs a unit of [`own_tests_after`] last failed with. A master that starts over reports
/// such a failure once more.
static OWN_FAILED: LazyLock<Mutex<BTreeMap<Unit, String>>> = LazyLock::new(Default::default);

/// Keep a matching run in its slot while planning; archive only that slot's superseded run.
fn resume_run(ci: &mut Ci, pair: &Pair, dry: bool, sweep: bool, own: bool, lock_digest: &str, checkout: &str) -> Option<CiRun> {
    if let Some(r) = ci.slot(sweep).as_ref().filter(|r| r.lock_digest == lock_digest && r.pair == *pair && r.dry == dry && r.sweep == sweep && r.own_tests == own && Path::new(r.checkout.as_str()) == Path::new(checkout)) {
        return Some(r.clone());
    }
    if let Some(mut r) = ci.slot_mut(sweep).take() {
        r.verdict = "incomplete".into();
        r.ended_ms = wall_ms();
        r.critical = ENDED_WITH_MASTER.into();
        ci.runs.push(r);
    }
    None
}

/// Prune finished runs only; the other slot and overdue workers still need their logs and lock.
fn prune_runs(ctx: &Ctx) {
    let old = ctx.store.read(|d| d.ci.runs.iter().rev().skip(40).filter(|r| !r.shards.iter().any(|s| s.state == "fail" && s.summary.contains("overdue:"))).map(|r| r.id.clone()).collect::<Vec<_>>());
    for id in old {
        let _ = std::fs::remove_dir_all(ctx.logs("ci").join(id.as_str()));
    }
}

const STOP_RECORD_ERR: &str = "could not read stop record for ";

#[derive(Debug, PartialEq, Eq)]
enum ShardRecovery { Done, Attach, StopRecordError(String) }

fn stop_error(desc: &str, lease: &str) -> String {
    if lease.is_empty() { format!("HUNG: {desc}") }
    else { format!("HUNG: {desc}; its stacks: devhub job result {lease}") }
}

fn first_error(errors: &mut Vec<String>, line: &str) {
    if errors.first().is_some_and(|e| e == line) { return; }
    errors.retain(|e| e != line);
    errors.insert(0, line.to_string());
}

fn append_recovery(log: &str, marker: &str, lines: &str) {
    if log.is_empty() || std::fs::read_to_string(log).is_ok_and(|s| s.lines().any(|l| l == marker)) { return; }
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(log) { let _ = writeln!(f, "{lines}"); }
}

fn recover_going_shard(s: &mut CiShard, p: &CiShard, held: bool, stopped_in_store: &dyn Fn(&str) -> Result<Option<String>, String>) -> ShardRecovery {
    if matches!(p.state.as_str(), "ok" | "fail" | NO_VERDICT) {
        *s = p.clone();
        return ShardRecovery::Done;
    }
    if p.state == "run" && held {
        *s = p.clone();
        return ShardRecovery::Attach;
    }
    let log = std::mem::take(&mut s.log);
    *s = p.clone();
    s.log = log;
    if s.state == "run" {
        let node = s.node.clone();
        close_span(s, &node);
    }
    if !held && (p.state == "run" || (p.state == "incomplete" && p.summary.starts_with(STOP_RECORD_ERR))) {
        let stopped = p.failed.iter().rev().find(|f| f.starts_with(crate::bucket::STOPPED_BY))
            .map_or_else(|| stopped_in_store(&p.lease), |desc| Ok(Some(desc.clone())));
        if !matches!(stopped, Ok(None)) && s.secs == 0.0 {
            if let Some(x) = s.spans.last().filter(|x| x.granted_ms > 0) {
                s.secs = x.ended_ms.saturating_sub(x.granted_ms) as f64 / 1000.0;
            }
        }
        match stopped {
            Ok(Some(desc)) => {
                s.state = "fail".into();
                s.run_n = 0;
                s.summary = if s.failed_on.is_empty() { desc.clone() } else { format!("failed on {} and on {}: {desc}", s.failed_on, s.node) };
                let hung = stop_error(&desc, &s.lease);
                first_error(&mut s.errors, &hung);
                append_recovery(&s.log, &hung, &format!("== stopped: {} ended (stopped): {desc}\n{hung}", s.lease));
                return ShardRecovery::Done;
            }
            Err(e) => {
                s.state = "incomplete".into();
                s.run_n = 0;
                s.summary = format!("{STOP_RECORD_ERR}{}: {e}; shard not requeued (fix or remove the record, or stop/rerun the shard)", s.lease);
                let line = format!("== stop record unreadable: {}", s.summary);
                append_recovery(&s.log, &line, &line);
                return ShardRecovery::StopRecordError(format!("ci shard {} ({}): {}", s.id, s.lease, s.summary));
            }
            Ok(None) => {}
        }
    }
    s.state = "wait".into();
    s.lease.clear();
    s.step = 0;
    s.run_n = 0;
    s.failed.clear();
    ShardRecovery::Done
}

/// Runs the shards of `pair` with its slot held through proof publication.
/// `only`: a leg's probe ([`leg_probe`]): that leg alone, run whatever would keep it.
fn gate_held(_one: std::sync::MutexGuard<'static, ()>, ctx: &Arc<Ctx>, pair: &Pair, dry: bool, sweep: bool, calling: bool, own: bool, only: Option<&str>) -> (Verdict, Vec<crate::state::Leg>) {
    let checkout = if calling { ctx.repo.to_string_lossy().into_owned() } else { String::new() };
    let prior_lock = ctx.store.read(|d| d.ci.slot(sweep).as_ref().filter(|r| r.pair == *pair && r.dry == dry && r.sweep == sweep && r.own_tests == own && Path::new(r.checkout.as_str()) == Path::new(&checkout)).map(|r| ctx.logs("ci").join(r.id.as_str()).join("Cargo.lock")));
    let lock = prior_lock.and_then(|p| std::fs::read_to_string(p).ok()).or_else(|| std::fs::read_to_string(ctx.repo.join("Cargo.lock")).ok());
    let Some(lock) = lock else {
        ctx.store.event("ci", Sev::Err, "Cargo.lock is missing; no CI proof can be computed".into(), None);
        return (Verdict::Incomplete, Vec::new());
    };
    let lock_digest = hex_digest(lock.as_bytes());
    let going = ctx.store.read(|d| d.ci.slot(sweep).as_ref().filter(|r| r.lock_digest == lock_digest && r.pair == *pair && r.dry == dry && r.sweep == sweep && r.own_tests == own && Path::new(r.checkout.as_str()) == Path::new(&checkout)).cloned());
    if going.is_none() {
        if let Err(e) = ctx.store.update(|d| resume_run(&mut d.ci, pair, dry, sweep, own, &lock_digest, &checkout)) {
            ctx.store.event("ci", Sev::Err, e, None);
            return (Verdict::Incomplete, Vec::new());
        }
    }
    let replay_target = only.and_then(ReplayTarget::read);
    let rotation = match &going {
        _ if replay_target.is_some() => replay_target.as_ref().unwrap().rotation,
        Some(r) => r.rotation,
        // (the rotation is the smoke scripts': an own-units run has none, and leaves it where it is)
        None if own => ctx.store.read(|d| d.ci.rotation),
        // (a probe's: the run's that failed at its pair)
        None if only.is_some() => ctx.store.read(|d| d.ci.runs.iter().rev().find(|r| rolling(r) && r.pair == *pair).map_or(d.ci.rotation, |r| r.rotation)),
        None => match ctx.store.update(|d| { d.ci.rotation += 1; d.ci.rotation }) {
            Ok(rotation) => rotation,
            Err(e) => { ctx.store.event("ci", Sev::Err, e, None); return (Verdict::Incomplete, Vec::new()); }
        },
    };
    let id = going.as_ref().map_or_else(|| format!("{}-{rotation}{}", stamp(wall_ms()), if own { "-own" } else if only.is_some() { PROBE_RUN } else { "" }), |r| r.id.to_string());
    let dir = ctx.logs("ci").join(&id);
    let _ = std::fs::create_dir_all(&dir);
    prune_runs(ctx);
    let tree = match Tree::at(&ctx.repo, pair) {
        Ok(t) => t,
        Err(e) => {
            ctx.store.event("ci", Sev::Warn, format!("ci {}: the tree: {e}", pair.short()), None);
            return (Verdict::Incomplete, Vec::new());
        }
    };
    // a run that goes on plans with the timings it began with: its batches stay as they were
    // (planned again with newer timings, they changed and what had passed started over)
    let timings = ctx.store.read(|d| going.as_ref().map(|r| r.plan_timings.clone()).unwrap_or_else(|| d.ci.timings.clone()));
    let timing_of = |id: &str| timings.iter().find(|(k, _)| k == id).map(|(_, s)| *s);
    let arm = going.as_ref().and_then(|_| super::arm::Decision::read(&dir.join("arm64.log"))).unwrap_or_else(|| arm_decision(ctx, pair));
    let mut shards = if own { Vec::new() } else if sweep { sweep_plan(&tree, &timing_of, rotation) } else { plan(&tree, &timing_of, rotation) };
    if !sweep && arm.full {
        shards.extend(sweep_plan(&tree, &timing_of, rotation).into_iter().filter(|s| s.id.starts_with("mjit:")));
    }
    // a run of the CI bucket takes the live replays too: in the sweep alone they never ran
    if !sweep && !calling && !own {
        shards.extend(live_replays(&tree, &timing_of, rotation));
    }
    if sweep || calling {
        // Whole crate proofs need every test target, independently of sweep rotation.
        shards.retain(|s| !s.id.starts_with("test:") && !s.id.starts_with("wtest:"));
        shards.extend(test_shards(&tree, &timing_of));
    }
    if own {
        shards.retain(|s| s.id.starts_with("test:") && matches!(s.os, Os::Linux | Os::Any));
    }
    if let Some(leg) = only {
        let physical = if replay_target.is_some() { REPLAY } else { leg };
        shards = leg_shard(&tree, physical, &timing_of, rotation).into_iter().collect();
        if let (Some(target), Some(command)) = (&replay_target, shards.first_mut().and_then(|s| s.steps.last_mut())) {
            command.extend(argv(&["--only", target.sha]));
        }
        if shards.is_empty() {
            let _ = std::fs::remove_dir_all(&dir);
            let why = format!("no plan at {} has it", pair.short());
            return (Verdict::Incomplete, vec![crate::state::Leg { name: leg.into(), state: crate::state::NOT_RUN.into(), summary: why, ..Default::default() }]);
        }
    }
    let units: Vec<Unit> = shards.iter().flat_map(units_of).collect();
    let digests = match Digests::with_lock(&tree, &units, lock) {
        Ok(d) => d,
        Err(e) => {
            ctx.store.event("ci", Sev::Err, format!("ci {}: {e}", pair.short()), None);
            return (Verdict::Incomplete, Vec::new());
        }
    };
    if !digests.lock.is_empty() {
        if hex_digest(digests.lock.as_bytes()) != lock_digest {
            ctx.store.event("ci", Sev::Err, "Cargo.lock changed while planning CI".into(), None);
            return (Verdict::Incomplete, Vec::new());
        }
        if let Err(e) = std::fs::write(dir.join("Cargo.lock"), &digests.lock) {
            ctx.store.event("ci", Sev::Err, format!("CI lock snapshot: {e}"), None);
            return (Verdict::Incomplete, Vec::new());
        }
    }
    let mut why_lines = Vec::new();
    let mut urgency: BTreeMap<String, Urgency> = BTreeMap::new();
    let classified = if only.is_some() { Vec::new() } else { arm_plan(&tree, &mut shards, &arm) };
    ctx.store.event("ci", Sev::Info, format!("ci {}: {}", pair.short(), arm.summary), None);
    let _ = std::fs::write(dir.join("arm64.log"), format!("{}\n", arm.summary));
    if let Some(leg) = only {
        why_lines.push((if replay_target.is_some() { REPLAY } else { leg }.to_string(), PROBE_WHY.into()));
    } else if !sweep {
        let bs = boxes(ctx);
        let was: BTreeSet<String> = going.as_ref().map(|r| r.shards.iter().map(|s| s.id.to_string()).collect()).unwrap_or_default();
        let (apps, others): (Vec<Shard>, Vec<Shard>) = shards.into_iter().partition(|s| s.id.starts_with("smoke:"));
        let (macs, apps): (Vec<Shard>, Vec<Shard>) = apps.into_iter().partition(|s| arm.full && s.os == Os::Macos);
        let red = ctx.store.read(|d| red_smokes(&d.ci.runs));
        match select(&ctx.repo, pair, &tree, &digests, apps, &|os| bs.iter().filter(|b| b.ci && b.os == os).count(), &was, &red) {
            Ok((picked, lines, soon)) => { shards = picked; why_lines = lines; urgency = soon; }
            Err(e) => {
                ctx.store.event("ci", Sev::Err, e, None);
                return (Verdict::Incomplete, Vec::new());
            }
        }
        shards.extend(others);
        shards.extend(macs);
    }
    shards.extend(classified.iter().cloned());
    for sh in &shards {
        if classified.iter().any(|s| s.id == sh.id) {
            why_lines.push((sh.id.clone(), arm.summary.clone()));
            continue;
        }
        // The weekly Mac sweep must execute even when its inputs have a stored proof.
        if sh.os == Os::Macos && arm.full { continue; }
        if why_lines.iter().any(|(id, _)| id == &sh.id) { continue; }
        match kept_shard(&tree, &digests, sh) {
            Ok(Some(why)) => why_lines.push((sh.id.clone(), why)),
            Ok(None) => {}
            Err(e) => {
                ctx.store.event("ci", Sev::Err, e, None);
                return (Verdict::Incomplete, Vec::new());
            }
        }
    }
    // why the rest run, and how soon ([`Urgency`])
    let mut changes = Changes::new();
    for sh in &shards {
        if why_lines.iter().any(|(id, _)| id == &sh.id) { continue; }
        match runs_why(&ctx.repo, pair, &tree, &digests, sh, &mut changes) {
            Ok((why, soon)) => {
                why_lines.push((sh.id.clone(), why));
                urgency.insert(sh.id.clone(), soon);
            }
            Err(e) => {
                ctx.store.event("ci", Sev::Err, e, None);
                return (Verdict::Incomplete, Vec::new());
            }
        }
    }
    // what an own-units run picked stays in its plan's marks: a run that goes on keeps its batches
    let mut own_marks = Vec::new();
    if own {
        if going.is_some() {
            shards.retain(|s| timing_of(&format!("own:{}", s.id)).is_some());
        } else {
            let bs = boxes(ctx);
            let failed = OWN_FAILED.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let failed_as_is = |s: &Shard| { let units = units_of(s); !units.is_empty() && units.iter().all(|u| failed.get(u).is_some_and(|d| d == digests.of(u, Os::Linux))) };
            shards = own_tests_picked(shards, &urgency, &|s| bs.iter().any(|b| b.fits(s)), &failed_as_is);
            own_marks = shards.iter().map(|s| (format!("own:{}", s.id), 0.0)).collect();
            let names: Vec<&str> = shards.iter().take(8).filter_map(|s| s.id.strip_prefix("test:")).collect();
            ctx.store.event("ci", Sev::Info, format!("own tests {}: {} of {} units{}{}", pair.short(), shards.len(), units.len(), if names.is_empty() { "" } else { ": " }, names.join(" ")), None);
            if shards.is_empty() {
                let _ = std::fs::remove_dir_all(&dir);
                return (Verdict::Ok, Vec::new());
            }
        }
    }
    if sweep || calling {
        shards = batch_tests(shards, &mut why_lines, &mut urgency, &timing_of);
    }
    let state: Vec<CiShard> = shards
        .iter()
        .map(|s| CiShard { id: s.id.as_str().into(), state: "wait".into(), log: dir.join(format!("{}.log", safe(&s.id))).to_string_lossy().into_owned().into(), sig: s.sig().into(), ..Default::default() })
        .collect();
    let mut state = state;
    // why each app runs, or where it passed with these inputs (then it does not run)
    for (id, line) in &why_lines {
        if let Some(st) = state.iter_mut().find(|st| st.id == *id) {
            st.summary = line.clone();
            if line.starts_with("kept:") {
                st.state = "ok".into();
                st.kept = line.as_str().into();
            }
            if line.starts_with("arm64: skipped (") {
                st.state = "ok".into();
                st.kept = line.as_str().into(); // classification is not a new platform proof
                let _ = std::fs::write(st.log.as_str(), format!("{line}\n"));
            }
        }
    }
    // where the going run was: its results and the steps on their boxes (a plan that changed under
    // a shard starts it over); its shards' leases come back with the master
    let mut back: Vec<usize> = Vec::new();
    let mut stray: Vec<String> = Vec::new();
    if let Some(r) = &going {
        for (i, s) in state.iter_mut().enumerate() {
            if s.kept.starts_with("arm64: skipped (") { continue; }
            if let Some(p) = r.shards.iter().find(|p| p.id == s.id && p.sig == s.sig) {
                let held = p.state == "run" && super::leg::lease_held(ctx, &p.lease);
                match recover_going_shard(s, p, held, &|id| crate::lease::master::stopped_lease_reason(&ctx.home, id)) {
                    ShardRecovery::Done => {}
                    ShardRecovery::Attach => back.push(i),
                    ShardRecovery::StopRecordError(line) => { ctx.store.event("ci", Sev::Err, format!("ci {}: {line}", pair.short()), None); }
                }
            }
        }
        stray = r.shards.iter().filter(|p| super::leg::lease_held(ctx, &p.lease) && !back.iter().any(|&i| state[i].lease == p.lease)).map(|p| p.lease.to_string()).collect();
    }
    let kept = state.iter().filter(|s| !s.kept.is_empty()).count();
    for st in state.iter_mut().filter(|s| s.state == "wait" && s.summary.is_empty()) {
        st.summary = "runs: no proof".into();
    }
    // every shard's log says from the plan on why it runs or is kept (its run's output replaces
    // the line); a run that ends without running it adds why ([`did_not_run`])
    let unwritten: Vec<String> = state.iter().filter(|st| !Path::new(st.log.as_str()).exists()).filter_map(|st| {
        let line = if st.kept.is_empty() { format!("waits: {}", st.summary) } else { st.kept.to_string() };
        std::fs::write(st.log.as_str(), format!("{line}\n")).err().map(|e| format!("{}: {e}", st.log))
    }).collect();
    if let Some(e) = unwritten.first() {
        ctx.store.event("ci", Sev::Warn, format!("ci {}: {} shard logs could not be written ({e})", pair.short(), unwritten.len()), None);
    }
    let n = shards.len();
    let started = going.as_ref().map_or_else(wall_ms, |r| r.started_ms);
    ctx.store.update(|d| *d.ci.slot_mut(sweep) = Some(CiRun { lock_digest: lock_digest.into(), checkout: checkout.into(), id: id.as_str().into(), pair: pair.clone(), dry, started_ms: started, verdict: "running".into(), shards: state.clone().into(), rotation, plan_timings: timings.iter().cloned().chain(own_marks).collect(), sweep, own_tests: own, stopping: going.as_ref().is_some_and(|r| r.stopping), ..Default::default() })).unwrap_or_else(|e| { eprintln!("devhub state: {e}"); Default::default() });
    for l in stray {
        let _ = crate::cli::ask(&makepad_remote::link::Client::new(makepad_remote::link::Target::Unix(crate::proto::control_socket()), "devhub-ci"), None, "release", &l);
    }
    let word = if going.is_some() { "goes on" } else { "started" };
    ctx.store.event("ci", Sev::Info, format!("ci {} {word}: {n} shards, {kept} kept, {} on their boxes (run {id})", pair.short(), back.len()), None);
    let urgency = shards.iter().map(|s| urgency.get(&s.id).copied().unwrap_or_default()).collect();
    let pool = Arc::new((Mutex::new(Pool { rests: Vec::new(), tools: Vec::new(), proofs_collected: false, reserved: vec![None; n], shards, state, waits_turn: Vec::new(), stopped: false, prio: PRIO, urgency, overdue: vec![false; n], run_id: id.clone(), sweep, leg: None }), Condvar::new()));
    let master_t0 = Instant::now();
    let mut nothing_left: Option<Instant> = None;
    let mut last_ran = Instant::now();
    // why the run ended with shards left (none asked for or none here: it ended by itself)
    let mut stop_why = String::new();
    // the alert of a run that goes nowhere: no shard ended for this long, whatever still "runs"
    let (mut ended, mut last_end) = (0usize, Instant::now());
    // passes are committed as proofs while the run goes (a failure elsewhere, a stop or a master
    // restart never throws them away); the run's end commits the rest
    let (mut published, mut last_batch): (BTreeSet<(Unit, Os)>, Instant) = (BTreeSet::new(), Instant::now());
    let mut leg_dg = LegDigests::new();
    let mut workers = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut box_failures = BTreeMap::new();
    let event = |sev, line| ctx.store.event("ci", sev, line, None);
    // the steps a previous master left on their boxes go on
    let mut back_pending = {
        let mut g = pool.0.lock().unwrap();
        back.into_iter().map(|i| PendingFollower::reserve(&mut g, i)).collect()
    };
    let spawn_follower = |i: usize| {
        let (ctx, pool) = (ctx.clone(), pool.clone());
        std::thread::Builder::new().name("devhub-ci-back".into()).spawn(move || {
            let (lease, node) = {
                let g = pool.0.lock().unwrap();
                (g.state[i].lease.clone(), g.state[i].node.clone())
            };
            let _ = run_shard(&ctx, &pool, i, Held::attach(&lease, &node));
        })
    };
    launch_followers(&mut back_pending, &mut workers, spawn_follower, event);
    // boxes join while the run goes (a box that comes up or gets free takes shards too)
    loop {
        let mut failed = Vec::new();
        let waited = {
            let (p, cv) = &*pool;
            let mut g = p.lock().unwrap();
            if run_stop(sweep).load(std::sync::atomic::Ordering::SeqCst) {
                stop_why = "the run was stopped".into();
                g.stopped = true;
            }
            if g.all_done() || g.stopped {
                cv.notify_all();
                break;
            }
            // After hearing its nodes, finish impossible shards; recoverable capacity waits
            // until other work finishes, then gets time to come back.
            let bs = boxes(ctx);
            let now_ended = (0..g.state.len()).filter(|&i| g.finished(i)).count();
            if now_ended != ended {
                (ended, last_end) = (now_ended, Instant::now());
            } else if last_end.elapsed() >= STALLED {
                last_end = Instant::now();
                ctx.store.event("ci", Sev::Err, stall_line(&pair.short(), &g.state, ended), None);
            }
            // a step far past its measured time: the shard's verdict is overdue (a failure) and the
            // run can conclude; nothing is stopped, its result and time count when it ends
            for i in 0..g.shards.len() {
                let s = &g.state[i];
                if s.state != "run" || s.granted_ms == 0 || g.overdue[i] {
                    continue;
                }
                let ran = wall_ms().saturating_sub(s.granted_ms) / 1000;
                if ran as f64 >= overdue_secs(g.shards[i].est) {
                    let step = g.shards[i].steps.get(s.step as usize).map(|st| step_name(st)).unwrap_or_default();
                    let line = format!("{OVERDUE}running {} min (measured {:.0} s), at {step} on {}", ran / 60, g.shards[i].est, s.node);
                    ctx.store.event("ci", Sev::Err, format!("ci {}: {} {line}; the run goes on without it (it is not stopped)", pair.short(), s.id), None);
                    g.overdue[i] = true;
                    g.state[i].state = "fail".into();
                    g.state[i].summary = line;
                }
            }
            let busy = g.getting_on();
            if busy {
                last_ran = Instant::now();
            } else if last_ran.elapsed() >= STALLED {
                let asks: Vec<String> = g.state.iter().filter(|s| s.summary.starts_with(QUEUED)).map(|s| format!("{}: {}", s.id, s.summary)).take(4).collect();
                let stall = format!("stalled, no shard ran or asked for a box in {} min", STALLED.as_secs() / 60);
                ctx.store.event("ci", Sev::Err, format!("ci {}: {stall}: {}", pair.short(), asks.join("; ")), None);
                stop_why = format!("the run {stall}");
                g.stopped = true;
                cv.notify_all();
                break;
            }
            // (a waiting shard's turn names the boxes that would take it now: [`BoxInfo::shown`])
            let shown: Vec<BoxInfo> = bs.iter().map(|b| b.shown(ci_shows(ctx, &b.node))).collect();
            g.refresh_waits(&shown);
            let takeable = |g: &Pool, i: usize| bs.iter().any(|b| g.can(b, i));
            let stuck: Vec<usize> = (0..g.shards.len()).filter(|&i| g.state[i].state == "wait" && g.reserved[i].is_none() && !takeable(&g, i)).collect();
            let others = (0..g.shards.len()).any(|i| g.state[i].state == "wait" && takeable(&g, i));
            let idle = !busy && !others;
            if !idle || stuck.is_empty() { nothing_left = None; }
            if !stuck.is_empty() {
                let waited = if idle { nothing_left.get_or_insert_with(Instant::now).elapsed() } else { Duration::ZERO };
                let out: Vec<String> = bs.iter().filter(|b| g.out(&b.node)).map(|b| b.node.clone()).collect();
                let downs = down_boxes(ctx);
                let offs = ci_boxes(ctx, BoxAvailability::DevOff);
                let remembers = ci_boxes(ctx, BoxAvailability::Remembered);
                for i in stuck {
                    let here: Vec<&BoxInfo> = bs.iter().filter(|b| b.fits(&g.shards[i])).collect();
                    let down: Vec<String> = downs.iter().filter(|b| b.fits(&g.shards[i])).map(|b| down_since(ctx, &b.node)).collect();
                    let off: Vec<&str> = offs.iter().filter(|b| b.fits(&g.shards[i])).map(|b| b.node.as_str()).collect();
                    let mut remembered: Vec<String> = remembers.iter().filter(|b| b.fits(&g.shards[i])).map(|b| down_since(ctx, &b.node)).collect();
                    if remembered.is_empty() && here.is_empty() && down.is_empty() {
                        remembered.extend(last_ran_down(ctx, &g.state[i].id));
                    }
                    // Impossible shards end as soon as the nodes are heard, even while others run.
                    // Recoverable capacity and attempted shards keep the existing idle wait.
                    if !idle && (!here.is_empty() || !down.is_empty() || !g.state[i].failed_on.is_empty()) { continue; }
                    let away = Away { down: &down, off: &off, remembered: &remembered };
                    match no_box(&g.shards[i], &g.state[i], &here, &away, &out, waited, master_t0.elapsed() >= HEAR, !down.is_empty()) {
                        Some((state, summary)) => {
                            g.state[i].state = state.into();
                            g.state[i].summary = summary;
                        }
                        None if here.is_empty() && !down.is_empty() => g.state[i].summary = format!("waits for {} to come back (box down or updating, {} s)", down.join(", "), waited.as_secs()),
                        None if here.is_empty() => g.state[i].summary = format!("waits for a box of {} ({} s)", g.shards[i].os.as_str(), waited.as_secs()),
                        None => {}
                    }
                }
            }
            let launch_workers = || {
                failed = launch_box_workers(bs, &mut seen, &mut workers, |b| {
                    let (ctx, pool, pair, dir) = (ctx.clone(), pool.clone(), pair.clone(), dir.clone());
                    std::thread::Builder::new().name(format!("devhub-ci-{}", b.node)).spawn(move || worker(&ctx, &pool, &pair, &dir, b))
                });
            };
            launch_workers_and_wait(cv, g, launch_workers, #[cfg(test)] || {})
        };
        report_box_launches(failed, &seen, &mut box_failures, event);
        launch_followers(&mut back_pending, &mut workers, spawn_follower, event);
        if waited.is_none() {
            continue;
        }
        let g = pool.0.lock().unwrap();
        publish_changed(ctx, &g);
        if last_batch.elapsed() >= PROOF_BATCH {
            last_batch = Instant::now();
            let (shards, state) = (g.shards.clone(), g.state.clone());
            drop(g);
            leg_digests(ctx, pair, &dir, &units, &state, &mut leg_dg);
            let fresh: Updates = passed_units(ctx, pair, &digests, &leg_dg, &shards, &state, wall_ms()).into_iter().filter(|(k, _)| !published.contains(k)).collect();
            if !fresh.is_empty() {
                match publish_proofs(ctx, pair, &fresh, calling) {
                    Ok(_) => published.extend(fresh.into_keys()),
                    Err(e) => ctx.store.event("ci", Sev::Warn, format!("ci proofs (batch of {}): {e}", fresh.len()), None),
                }
            }
        }
    }
    // (a worker whose shard is overdue is not waited for: it records its result when it ends)
    for w in workers {
        loop {
            if w.is_finished() {
                let _ = w.join();
                break;
            }
            let g = pool.0.lock().unwrap();
            if (0..g.shards.len()).all(|i| g.state[i].state != "run" || g.overdue[i]) && (0..g.shards.len()).any(|i| g.overdue[i] && g.state[i].state == "fail") && !w.is_finished() {
                // the box's worker runs an overdue step: detached
                break;
            }
            // a stopped run ends now: what still runs records its result when it ends, and the
            // passes so far become proofs at once (a hung shard held a stopped run for hours)
            if g.stopped {
                break;
            }
            drop(g);
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    let mut g = pool.0.lock().unwrap();
    // a failure goes to the inbox for the lane that fixes it, with its first error lines: a gate's,
    // and a sweep's (its shards run nowhere else, and a failure nobody hears of read as nothing
    // wrong: none of its live replays had logged a failure, 11-14)
    if !dry {
        let run = if sweep { "sweep" } else { "gate" };
        for st in g.state.iter().filter(|s| s.state == "fail") {
            let errors: Vec<&str> = st.errors.iter().map(String::as_str).take(3).collect();
            ctx.store.event("ci", Sev::Err, format!("ci {run} {} FAILED at {} on {} ({}): {}{}", st.id, pair.short(), st.node, st.log, st.summary, if errors.is_empty() { String::new() } else { format!(" | {}", errors.join(" | ")) }), None);
        }
    }
    // an own-units failure goes to the inbox with its crate and its tests (the step's name and
    // [`judge`]'s line); its inputs do not run again until they change
    if own {
        for st in g.state.iter().filter(|s| s.state == "fail") {
            ctx.store.event("ci", Sev::Err, format!("own tests FAILED at {} on {} ({}): {}", if st.at.work.is_empty() { pair } else { &st.at }.short(), st.node, st.log, st.summary), None);
        }
        let mut failed = OWN_FAILED.lock().unwrap_or_else(|e| e.into_inner());
        for (sh, st) in g.shards.iter().zip(&g.state) {
            for (k, unit) in units_of(sh).into_iter().enumerate() {
                if unit_passed(sh, st, k) {
                    failed.remove(&unit);
                } else if st.state == "fail" {
                    let digest = digests.of(&unit, Os::Linux).to_string();
                    failed.insert(unit, digest);
                }
            }
        }
    }
    let mut verdict = g.verdict();
    // Report impossible shards before still-waiting shards are converted to NOT_RUN.
    let mut gaps: BTreeMap<&str, usize> = BTreeMap::new();
    for st in g.state.iter().filter(|s| s.state == crate::state::NOT_RUN) {
        *gaps.entry(&st.summary).or_default() += 1;
    }
    for (summary, n) in gaps {
        ctx.store.event("ci", Sev::Warn, format!("ci {}: {n} shards did not run: {summary}", pair.short()), None);
    }
    let ended = wall_ms();
    let (crit, mut boxes, fleet) = critical(&g.state, started, ended);
    for (node, line) in &g.tools {
        match boxes.iter_mut().find(|b| b.split(' ').next() == Some(node.as_str())) {
            Some(b) => *b = format!("{b}; {line}"),
            None => boxes.push(format!("{node} 0 shards; {line}")),
        }
    }
    let slow = slowest(&g.state, 5);
    let failed: Vec<String> = g.state.iter().filter(|s| s.state == "fail").map(|s| s.id.to_string()).collect();
    let mut state = g.state.clone();
    let unwritten: Vec<String> = state.iter().filter_map(|st| did_not_run(st, g.stopped).err()).collect();
    if let Some(e) = unwritten.first() {
        ctx.store.event("ci", Sev::Warn, format!("ci {}: {} shard logs could not say why they did not run ({e})", pair.short(), unwritten.len()), None);
    }
    for (id, why) in &why_lines {
        // (one that waited has it as its summary since the start)
        if let Some(st) = state.iter_mut().find(|st| &st.id == id && st.state != NO_VERDICT && !(st.id == REPLAY && (st.summary.starts_with("live_replay: ") || runs_overdue(st) || st.state == "run")) && st.kept.is_empty() && !st.summary.starts_with(why.as_str())) {
            st.summary = format!("{why}; {}", st.summary);
        }
    }
    // what the run ended without: neither passed nor failed, with why
    for st in state.iter_mut().filter(|s| s.state == "wait") {
        st.state = crate::state::NOT_RUN.into();
        if !stop_why.is_empty() { st.summary = format!("{stop_why}; {}", st.summary); }
    }
    let not_run = state.iter().filter(|s| s.state == crate::state::NOT_RUN).count();
    let no_verdict = state.iter().filter(|s| s.state == NO_VERDICT).count();
    let one_box = one_box_failures(&state);
    let legs = state.iter().map(CiShard::leg).collect();
    // a sweep's legs follow the rolling runs ([`sweep_leg`]): the newest pair one ran
    let upto = state.iter().filter(|s| !s.at.work.is_empty() && s.at != *pair).max_by_key(|s| s.granted_ms).map(|s| format!(" (legs up to {})", s.at.short())).unwrap_or_default();
    leg_digests(ctx, pair, &dir, &units, &state, &mut leg_dg);
    let updates: Updates = passed_units(ctx, pair, &digests, &leg_dg, &g.shards, &state, ended).into_iter().filter(|(k, _)| !published.contains(k)).collect();
    g.proofs_collected = true;
    drop(g);
    let published = publish_proofs(ctx, pair, &updates, calling);
    if let Err(e) = published {
        ctx.store.event("ci", Sev::Err, format!("ci proofs: {e}"), None);
        if verdict == Verdict::Ok { verdict = Verdict::Incomplete; }
    }
    let word = match verdict {
        Verdict::Ok => "ok",
        Verdict::Fail => "fail",
        Verdict::Incomplete => "incomplete",
    };
    ctx.store.update(|d| {
        let slot = d.ci.slot_mut(sweep);
        if let Some(mut r) = slot.take_if(|r| r.id == id) {
            // A detached replay can finish while the gate publishes its proofs above.
            if let Some(st) = state.iter_mut().find(|st| st.id == REPLAY && (runs_overdue(st) || st.state == "run")) {
                if let Some(done) = r.shards.iter().find(|s| s.id == REPLAY && !runs_overdue(s) && matches!(s.state.as_str(), "ok" | "fail" | "incomplete" | NO_VERDICT)) {
                    *st = done.clone();
                }
            }
            r.shards = state.into();
            r.lock_digest.clear();
            r.verdict = word.into();
            r.ended_ms = ended;
            r.critical = crit.clone();
            r.fleet = fleet.clone();
            r.boxes = boxes.clone();
            r.slow = slow.clone();
            d.ci.runs.push(r);
        }
    }).unwrap_or_else(|e| { eprintln!("devhub state: {e}"); Default::default() });
    // Archive first. If the master exits in between, the same stale-history check as a
    // rollback seeds again; adopting a run cannot promote an old master's partial evidence.
    if !dry && !sweep && !calling && !own && only.is_none() { finish_replay(ctx, &id); }
    let line = format!(
        "ci {}{}{upto} {word}: {n} shards, {fleet}{}{}{}{}; critical path {crit}; slowest {}; {}",
        if only.is_some() { "probe " } else { "" },
        pair.short(),
        if failed.is_empty() { String::new() } else { format!("; failed {}", failed.join(" ")) },
        if not_run == 0 { String::new() } else { format!("; {not_run} did not run") },
        if no_verdict == 0 { String::new() } else { format!("; {no_verdict} no verdict") },
        if one_box.is_empty() { String::new() } else { format!("; FAILED ON ONE BOX ONLY: {}", one_box.join("; ")) },
        slow.iter().map(|l| l.split(':').next().unwrap_or(l)).collect::<Vec<_>>().join(", "),
        arm.summary
    );
    // (an own-units run's failures have their lines above)
    ctx.store.event("ci", if (verdict == Verdict::Fail && !own) || !one_box.is_empty() { Sev::Err } else { Sev::Info }, line, None);
    (verdict, legs)
}

/// The shards that failed on one box and passed on another: `<id> on <box>: <why>`.
fn one_box_failures(state: &[CiShard]) -> Vec<String> {
    state.iter().filter(|s| s.state == "ok" && !s.failed_on.is_empty() && s.kept.is_empty()).map(|s| format!("{} on {}: {}", s.id, s.failed_on, s.errors.first().unwrap_or(&s.failed_why))).collect()
}

fn safe(id: &str) -> String {
    id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect()
}

/// Whether box `node` shows a display for the run's screen shards now: the scheduler's own rule
/// for a screen lease ([`crate::lease::sched::Sched::screen_refusal`]), read at each pick, as an
/// output lights and darkens while a run goes.
fn ci_shows(ctx: &Ctx, node: &str) -> bool {
    ctx.leases.screen_refusal(node).is_none()
}

fn launch_box_workers<W>(
    bs: Vec<BoxInfo>, seen: &mut BTreeSet<String>, workers: &mut Vec<W>,
    mut spawn: impl FnMut(BoxInfo) -> io::Result<W>,
) -> Vec<(String, io::Error)> {
    let mut failed = Vec::new();
    for b in bs {
        if seen.contains(&b.node) { continue; }
        let node = b.node.clone();
        match spawn(b) {
            Ok(w) => {
                seen.insert(node);
                workers.push(w);
            }
            Err(e) => failed.push((node, e)),
        }
    }
    failed
}

fn report_box_launches(
    failed: Vec<(String, io::Error)>, seen: &BTreeSet<String>, failures: &mut BTreeMap<String, u32>,
    mut event: impl FnMut(Sev, String),
) {
    for (node, e) in failed {
        let n = failures.entry(node.clone()).or_default();
        if *n == 0 {
            event(Sev::Warn, format!("ci: no worker thread for {node} ({e}); tries again on the next pass"));
        }
        *n = n.saturating_add(1);
    }
    failures.retain(|node, n| {
        if seen.contains(node) {
            event(Sev::Info, format!("ci: {node}'s worker started after {n} failed tries"));
            return false;
        }
        true
    });
}

struct PendingFollower {
    i: usize,
    id: String,
    node: String,
    failures: u32,
}

impl PendingFollower {
    fn reserve(g: &mut Pool, i: usize) -> Self {
        let s = &g.state[i];
        // Its leased step may still be running, even while no thread can follow it.
        g.reserved[i] = Some(s.node.to_string());
        Self { i, id: s.id.to_string(), node: s.node.to_string(), failures: 0 }
    }
}

fn launch_followers<W>(
    pending: &mut Vec<PendingFollower>, workers: &mut Vec<W>,
    mut spawn: impl FnMut(usize) -> io::Result<W>, mut event: impl FnMut(Sev, String),
) {
    pending.retain_mut(|f| {
        match spawn(f.i) {
            Ok(w) => {
                workers.push(w);
                if f.failures > 0 {
                    event(Sev::Info, format!("ci: following {} on {} after {} failed tries", f.id, f.node, f.failures));
                }
                false
            }
            Err(e) => {
                if f.failures == 0 {
                    event(Sev::Err, format!("ci: no thread to follow {} on {} ({e}); tries again on the next pass", f.id, f.node));
                }
                f.failures = f.failures.saturating_add(1);
                true
            }
        }
    });
}

/// The coordinator may have just finished the last shard. Otherwise keep its guard until the
/// wait releases it, so a worker finishing a shard cannot notify between the check and the wait.
fn launch_workers_and_wait(
    cv: &Condvar,
    g: std::sync::MutexGuard<'_, Pool>,
    launch_workers: impl FnOnce(),
    #[cfg(test)] before_wait: impl FnOnce(),
) -> Option<std::sync::WaitTimeoutResult> {
    if g.all_done() {
        return None;
    }
    launch_workers();
    #[cfg(test)]
    before_wait();
    Some(cv.wait_timeout(g, Duration::from_secs(5)).unwrap().1)
}

/// One box: pull the longest shard it can run, take a lease on it, run its steps, again.
fn worker(ctx: &Arc<Ctx>, pool: &Arc<(Mutex<Pool>, Condvar)>, pair: &Pair, dir: &Path, b: BoxInfo) {
    let (p, cv) = &**pool;
    let mut idle_until: Option<Instant> = None;
    let sweep = p.lock().unwrap().sweep;
    tool_first(ctx, pool, pair, dir, &b);
    loop {
        let i = loop {
            // lane work goes first between a sweep's shards
            let lanes_first = sweep && lane_queued_for(&ctx.leases.view(), ctx.leases.nodes().iter().find(|n| n.name == b.node).and_then(|n| n.hold.as_deref()), &b.node);
            // what holds a background ask of this box back now holds the run's test and screen shards
            let held_back = super::leg::background_block(&ctx.leases, None, &crate::lease::sched::parse_needs(&format!("os={},arch={}", b.os.as_str(), b.arch)), Some(&b.node)).is_some();
            // (a screen shard only while its display shows: [`BoxInfo::shown`])
            let shown_now = b.shown(ci_shows(ctx, &b.node));
            let mut g = p.lock().unwrap();
            if g.all_done() || g.stopped {
                return;
            }
            let waits = lanes_first && box_up(ctx, &b.node) && g.next_for(&shown_now, held_back).is_some();
            g.waits_turn.retain(|node| *node != b.node);
            if waits {
                g.waits_turn.push(b.node.clone());
            }
            if !lanes_first && idle_until.is_none_or(|t| Instant::now() >= t) && box_up(ctx, &b.node) {
                if let Some(i) = g.next_for(&shown_now, held_back) {
                    g.reserved[i] = Some(b.node.clone());
                    break i;
                }
            }
            drop(cv.wait_timeout(g, Duration::from_secs(5)).unwrap());
        };
        let (shard, prio, sweep) = {
            let g = p.lock().unwrap();
            (g.shards[i].clone(), g.prio, g.sweep)
        };
        let leg = if sweep { sweep_leg(ctx, pair, dir, &shard, p) } else { None };
        let (at, lock_dir) = leg.as_ref().map_or_else(|| (pair.clone(), dir.to_path_buf()), |l| (l.pair.clone(), l.dir.clone()));
        let spec = Spec {
            since_ms: None,
            // each box asks for itself
            lane: LANE.into(),
            agent: if sweep { SWEEP_AGENT } else { AGENT }.into(),
            kind: shard.kind,
            needs: b.needs(&shard),
            prio,
            rev: at.rev(),
            repo_dir: ctx.repo.to_string_lossy().into_owned(),
            node: Some(b.node.clone()),
        };
        let asked = Instant::now();
        let asked_ms = wall_ms();
        let down = std::cell::Cell::new(false);
        // the ask's id, from its first answer, and the soonest its box can start it there once
        // that is past what is left of its wait: it goes back at once ([`Pool::past_wait`])
        let ask = std::cell::RefCell::new(String::new());
        let past = std::cell::Cell::new(None::<u64>);
        let stop = || {
            down.set(!box_up(ctx, &b.node));
            let left = QUEUE_WAIT.saturating_sub(asked.elapsed()).as_millis() as u64;
            past.set(Some(ask.borrow().clone()).filter(|id| !id.is_empty()).and_then(|id| ctx.leases.soonest_start(&id)).filter(|ms| *ms > left));
            asked.elapsed() > QUEUE_WAIT || down.get() || past.get().is_some() || p.lock().map(|g| g.stopped).unwrap_or(true)
        };
        let mut queued = |line: &str| {
            if let Some(id) = super::leg::asked_lease(line) { *ask.borrow_mut() = id.to_string(); }
            if let Ok(mut g) = p.lock() {
                g.state[i].summary = format!("{QUEUED}{}: {line}", b.node);
            }
        };
        let (whole, cores) = (shard.whole, shard.cores);
        let est_min = declares_est(&shard).then(|| shard.est / 60.0);
        // Seal the guest's pinned snapshot together with the run's Cargo.lock.
        let overlay = b.work == BoxWork::VmChecks;
        let held = match Held::acquire_with(&spec, &|r| {
            if overlay { r.src = crate::lease::Src::Overlay; }
            r.whole = whole;
            r.cores = cores;
            r.est_min = est_min;
        }, &mut queued, &stop) {
            Ok(h) => h,
            Err(e) => {
                // busy or held: the shard goes back, this box rests a while; a request that only
                // waited its turn asks again at once (resting, its box went to the next lane
                // lease in the queue while verify's work was owed it, 11-01)
                let mut g = p.lock().unwrap();
                g.ask_ended(i, &b.node, asked_ms, wall_ms(), down.get());
                if let (Some(ms), false) = (past.get(), down.get()) { g.past_wait(i, &b.node, ms, wall_ms()); }
                idle_until = (!e.ends_with("given up")).then(|| Instant::now() + BACKOFF);
                cv.notify_all();
                continue;
            }
        };
        let shipped = ship_lock(&held, &lock_dir, overlay).map_err(|e| format!("lock shipment failed: {e}")).and_then(|_| {
            if shard.id == REPLAY && shard.steps.last().is_some_and(|s| s.iter().any(|w| w == "--landings")) {
                ship_replay_landings(ctx, &held, &lock_dir, &at).map_err(|e| format!("land records shipment failed: {e}"))?;
            }
            Ok(())
        });
        if let Err(e) = shipped {
            held.release(None);
            let mut g = p.lock().unwrap();
            g.reserved[i] = None;
            g.state[i].summary = format!("{e}; retries");
            ctx.store.event("ci", Sev::Warn, g.state[i].summary.clone(), None);
            idle_until = Some(Instant::now() + BACKOFF);
            cv.notify_all();
            continue;
        }
        {
            let mut g = p.lock().unwrap();
            let s = &mut g.state[i];
            s.state = "run".into();
            s.node = held.node.as_str().into();
            s.lease = held.id.as_str().into();
            s.asked_ms = asked_ms;
            s.granted_ms = wall_ms();
            s.at = at;
            s.step = 0;
            s.run_n = 0;
            s.failed.clear();
            publish_changed(ctx, &g);
        }
        if run_shard(ctx, pool, i, held) {
            idle_until = Some(Instant::now() + BACKOFF);
        }
    }
}

/// Whether box `b` builds its JIT before its first shard ([`tool_first`]): some unfinished shard
/// it fits, still in "wait", runs `makepad-run`. A reserved one counts: another box's lease ask
/// may give up, and the shard moves here. A shard a restarted master follows is "run" on its own
/// lease and asks none: each box built a JIT nobody waited for after every restart (11-28).
fn preflight_wanted(g: &Pool, b: &BoxInfo) -> bool {
    (0..g.shards.len()).any(|i| {
        !g.finished(i) && g.state[i].state == "wait" && g.can(b, i)
            && g.shards[i].steps.iter().flatten().any(|w| w == "makepad-run")
    })
}

fn configure_preflight(req: &mut crate::lease::sched::Req, command: &[String]) {
    req.class = crate::lease::run_class(&req.lane, req.kind, command).into();
}

/// Builds the JIT the box's shards run through (`cargo run` of makepad-run at the run's pair, kept
/// by content on the box) before its first shard, a stage of its own: a box's first shard paid
/// for that build and was blamed for it (run 153's route smoke on Windows: 800 s, 31 s of it the
/// smoke). A box that keeps that binary already answers in a second or two.
fn tool_first(ctx: &Arc<Ctx>, pool: &Arc<(Mutex<Pool>, Condvar)>, pair: &Pair, dir: &Path, b: &BoxInfo) {
    let (p, _) = &**pool;
    let (prio, sweep) = {
        let g = p.lock().unwrap();
        if !preflight_wanted(&g, b) {
            return;
        }
        (g.prio, g.sweep)
    };
    let spec = Spec {
        since_ms: None,
        lane: LANE.into(),
        agent: if sweep { SWEEP_AGENT } else { AGENT }.into(),
        kind: Kind::Ci,
        needs: format!("os={},arch={}", b.os.as_str(), b.arch),
        prio,
        rev: pair.rev(),
        repo_dir: ctx.repo.to_string_lossy().into_owned(),
        node: Some(b.node.clone()),
    };
    let asked = Instant::now();
    let stop = || asked.elapsed() > QUEUE_WAIT || !box_up(ctx, &b.node) || p.lock().map(|g| g.stopped).unwrap_or(true);
    let command = jit(&["--version"]);
    let line = match Held::acquire_with(&spec, &|r| configure_preflight(r, &command), &mut |_| {}, &stop) {
        Err(e) => format!("its Relax Compiler before its shards: no lease ({e}); its first shard builds it"),
        Ok(held) => {
            let started = Instant::now();
            let mut out = Vec::new();
            let r = ship_lock(&held, dir, false).and_then(|_| held.run_asked("jit", ".", &command, &mut out, &mut |_| {}));
            held.release(Some(if matches!(r, Ok(0)) { 0 } else { 1 }));
            let _ = std::fs::write(dir.join(format!("jit_{}.log", safe(&b.node))), &out);
            let how = match r {
                Ok(0) => tool_how(&String::from_utf8_lossy(&out)),
                Ok(code) => format!("failed (exit {code}): its first shard builds it"),
                Err(e) => format!("failed ({e}): its first shard builds it"),
            };
            format!("its Relax Compiler before its shards: {how} in {:.0} s", started.elapsed().as_secs_f64())
        }
    };
    p.lock().unwrap().tools.push((b.node.clone(), line));
}

/// A lease's line that it kept the binary it built (nodes say "JIT", either word is read).
fn jit_kept(line: &str) -> bool {
    line.starts_with("devhub: kept the Relax binary") || line.starts_with("devhub: kept the JIT binary")
}

/// Why a lease did not keep the binary it built (nodes say "JIT", either word is read).
fn jit_not_kept(line: &str) -> Option<&str> {
    line.strip_prefix("devhub: this Relax binary is not kept: ").or_else(|| line.strip_prefix("devhub: this JIT binary is not kept: "))
}

/// What a JIT run's log says the lease did for its binary ([`tool_first`]).
fn tool_how(log: &str) -> String {
    if log.lines().any(jit_kept) {
        return "built".into();
    }
    match log.lines().find_map(jit_not_kept) {
        Some(why) => format!("built, not kept ({why})"),
        None => "the box had it".into(),
    }
}

/// The run's `n` slowest shards on their boxes and what their time went to ([`time_went`]).
fn slowest(state: &[CiShard], n: usize) -> Vec<String> {
    let held = |s: &CiShard| s.spans.iter().filter(|x| x.granted_ms > 0).map(|x| x.ended_ms.saturating_sub(x.granted_ms)).sum::<u64>() as f64 / 1000.0;
    let mut by: Vec<(f64, &CiShard)> = state.iter().map(|s| (held(s), s)).filter(|(t, _)| *t > 0.0).collect();
    by.sort_by(|a, b| b.0.total_cmp(&a.0));
    by.into_iter().take(n).map(|(t, s)| format!("{} {t:.0} s on {}: {}", s.id, s.node, time_went(&std::fs::read_to_string(s.log.as_str()).unwrap_or_default(), t))).collect()
}

/// What a shard's log says its time went to: its steps (ci-leg's `STEP` lines, each test binary's
/// `finished in`), the longest of them, and the rest, outside them (the lease, compiling, a JIT
/// build, which it names).
fn time_went(log: &str, held: f64) -> String {
    let mut steps: Vec<(String, f64)> = Vec::new();
    let (mut package, mut binary) = ("", "");
    for line in log.lines() {
        if let Some(cmd) = line.strip_prefix("$ ") {
            let mut words = cmd.split_whitespace().skip_while(|w| *w != "test");
            package = words.nth(1).unwrap_or("");
        } else if let Some(b) = line.trim_start().strip_prefix("Running ") {
            binary = b.split(" (").next().unwrap_or(b);
        } else if let Some(rest) = line.strip_prefix("STEP ").and_then(|r| r.split_once(' ')).filter(|(state, _)| *state != "running").map(|(_, r)| r) {
            if let Some((name, secs)) = rest.strip_suffix(" s)").and_then(|r| r.rsplit_once(" (")) {
                if let Ok(secs) = secs.parse::<f64>() {
                    steps.push((name.to_string(), secs));
                }
            }
        } else if let Some(secs) = line.strip_prefix("test result: ").and_then(|r| r.rsplit_once("finished in ")).and_then(|(_, t)| t.trim().trim_end_matches('s').parse::<f64>().ok()) {
            steps.push((format!("{package} {binary}"), secs));
        }
    }
    let inside: f64 = steps.iter().map(|(_, s)| s).sum();
    let built = log.lines().any(|l| jit_kept(l) || jit_not_kept(l).is_some());
    let built = if built { " (it built Relax)" } else { "" };
    match steps.iter().max_by(|a, b| a.1.total_cmp(&b.1)) {
        Some((name, secs)) => format!("{inside:.0} s in {} steps (longest {name} {secs:.1} s), {:.0} s outside them{built}", steps.len(), (held - inside).max(0.0)),
        None => format!("no step times in its log{built}"),
    }
}

/// A shard on its lease, from the step its state names, to its result; whether lane work took the
/// box back (the box rests a while: the shard waits again).
pub(crate) fn ship_lock(held: &Held, dir: &Path, overlay: bool) -> Result<(), String> {
    let mut entries = Vec::new();
    crate::lease::ship::entries(dir, "Cargo.lock", &mut entries)?;
    crate::lease::ship::send(held.client(), &held.node, &held.id, dir, &entries, false)?;
    if overlay {
        let body = br#"{"shipped":["Cargo.lock"],"deleted":[],"bases":{"Cargo.lock":"new"}}"#;
        let a = crate::cli::ask(held.client(), Some(&held.node), "ship-done", &format!("ship-done {} {}", held.id, makepad_network::digest::base64_encode(body)))?;
        if let Some(e) = a.iter().find(|e| e.starts_with("{\"err\":")) { return Err(e.clone()); }
    }
    Ok(())
}

fn ship_replay_landings(ctx: &Ctx, held: &Held, dir: &Path, pair: &Pair) -> Result<(), String> {
    let entries: Vec<_> = ctx.store.history("land")?.iter().filter_map(|v| crate::land::Entry::parse(&v.to_json())).collect();
    let (jsonl, trim) = replay_landings_jsonl(&entries, pair, REPLAY_LANDINGS_LIMIT);
    let dst = dir.join(REPLAY_LANDINGS);
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let tmp = dst.with_extension("jsonl.new");
    std::fs::write(&tmp, jsonl.as_bytes()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &dst).map_err(|e| format!("{}: {e}", dst.display()))?;
    let mut manifest = Vec::new();
    crate::lease::ship::entries(dir, REPLAY_LANDINGS, &mut manifest)?;
    crate::lease::ship::send(held.client(), &held.node, &held.id, dir, &manifest, false)?;
    if let Some(ReplayTrim { older, newer, total, oldest_kept }) = trim {
        let kept = total - older - newer;
        ctx.store.event("ci", Sev::Info, format!("live replay land records: shipped {kept} of {total}; the {REPLAY_LANDINGS_LIMIT}-row window left out {older} older and {newer} newer; the oldest kept is #{oldest_kept}"), None);
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum PostReleaseStop {
    None,
    Stopped(String),
    Corrupt(String),
}

fn reconcile_post_release_stop(
    state: &mut &'static str,
    summary: &mut String,
    drop_grabs: &mut bool,
    lease: &str,
    log_path: &str,
    overdue: bool,
    stopped_in_store: &dyn Fn(&str) -> Result<Option<String>, String>,
) -> PostReleaseStop {
    if *state == "fail" && summary.starts_with(crate::bucket::STOPPED_BY) {
        return PostReleaseStop::Stopped(summary.clone());
    }
    match stopped_in_store(lease) {
        Ok(None) => PostReleaseStop::None,
        Ok(Some(desc)) => {
            *drop_grabs = true;
            *state = "fail";
            *summary = desc.clone();
            let hung = stop_error(&desc, lease);
            append_recovery(log_path, &hung, &format!("== stopped: {lease} ended (stopped): {desc}\n{hung}"));
            PostReleaseStop::Stopped(desc)
        }
        Err(e) => {
            *drop_grabs = true;
            let tail = if overdue {
                "keeping overdue fail (fix or remove the record to recover stop attribution)"
            } else {
                "shard not requeued (fix or remove the record, or stop/rerun the shard)"
            };
            let msg = format!("{STOP_RECORD_ERR}{lease}: {e}; {tail}");
            let line = format!("== stop record unreadable: {msg}");
            append_recovery(log_path, &line, &line);
            if !overdue {
                *state = "incomplete";
                *summary = msg.clone();
            }
            PostReleaseStop::Corrupt(msg)
        }
    }
}

fn run_shard(ctx: &Ctx, pool: &(Mutex<Pool>, Condvar), i: usize, held: Held) -> bool {
    let (p, cv) = pool;
    let (shard, log_path, node, run_id) = {
        let g = p.lock().unwrap();
        (g.shards[i].clone(), g.state[i].log.clone(), g.state[i].node.clone(), g.run_id.clone())
    };
    let mut at = p.lock().unwrap().state[i].clone();
    let replay = replay_app(&shard).map(|app| {
        // A targeted probe reads only this attempt's raw step. The rolling snapshot now
        // contains the original fail and is no longer its pass evidence.
        if run_id.ends_with(PROBE_RUN) { return (app, ReplayWindow::new()); }
        let previous = ctx.store.read(|d| replay_predecessor(&ctx.home, &d.ci, &run_id, app)).unwrap_or_else(|e| {
            ctx.store.event("ci", Sev::Err, format!("CI replay predecessor {run_id}: {e}"), None);
            ReplayWindow::new()
        });
        (app, previous)
    });
    let mut took = Vec::new();
    let (mut state, mut summary) = run_steps(&held, &shard, Path::new(log_path.as_str()), &at, &mut |step, run_n, failed, took| {
        let mut g = p.lock().unwrap();
        let s = &mut g.state[i];
        s.step = step as u64;
        s.run_n = run_n;
        s.failed = failed.to_vec();
        // Publish each pass before the next step: a restart or retry keeps it.
        if let Some(&(k, _, true)) = took.last() {
            if !s.steps_ok.contains(&(k as u64)) { s.steps_ok.push(k as u64); }
        }
        publish_changed(ctx, &g);
    }, &mut took);
    // a crate's own time, for the batches of the next plan
    // and whether it failed: a failing crate runs in a batch of its own (its old failure must not
    // hide a new one in its batch)
    for &(k, secs, ok) in &took {
        if secs == 0.0 { continue; } // followed steps have a verdict but no whole time
        if let [.., t, pkg] = shard.steps[k].as_slice() {
            if t == "test" && shard.steps[k].iter().rev().nth(2).is_some_and(|w| w == "--") {
                ctx.store.update(|d| {
                    d.ci.measured(&format!("test:{pkg}"), secs);
                    d.ci.set_mark(&format!("failing:{pkg}"), !ok);
                }).unwrap_or_else(|e| { eprintln!("devhub state: {e}"); Default::default() });
            }
        }
    }
    // Copy while the lease still resolves its target. Nothing on the node uses the LAN;
    // the master does all model work after release, on this box's worker without the pool lock.
    let mut grabs = if state == "ok" && saves_grabs(&shard) {
        let dst = ctx.logs("ci").join(&run_id).join(safe(&shard.id));
        match copy_deferred(&held, Path::new(log_path.as_str()), &dst) {
            Ok(grabs) => grabs,
            Err(e) => {
                state = "fail";
                summary = format!("vision judge on the master: {e}");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let lease = held.id.clone();
    held.release(Some(if matches!(state, "ok" | NO_VERDICT) { 0 } else { 1 }));
    let (mut secs, is_overdue) = {
        let mut g = p.lock().unwrap();
        let s = &mut g.state[i];
        // a run a previous master left on the box may have been granted before this state knew
        if s.granted_ms == 0 {
            s.granted_ms = wall_ms();
        }
        let secs = wall_ms().saturating_sub(s.granted_ms) as f64 / 1000.0;
        close_span(s, &node);
        (secs, g.overdue[i])
    };
    let was_stopped_in_steps = state == "fail" && summary.starts_with(crate::bucket::STOPPED_BY);
    let mut drop_grabs = false;
    let post_stop = reconcile_post_release_stop(&mut state, &mut summary, &mut drop_grabs, &lease, &log_path, is_overdue,
        &|id| crate::lease::master::stopped_lease_reason(&ctx.home, id));
    if drop_grabs { grabs.clear(); }
    if let PostReleaseStop::Corrupt(msg) = &post_stop {
        Store::event(&ctx.store, "ci", Sev::Err, format!("ci shard {} ({lease}): {msg}", shard.id), None);
    }
    if post_stop != PostReleaseStop::None && !was_stopped_in_steps {
        if let Some(&(k, _, true)) = took.last() {
            p.lock().unwrap().state[i].steps_ok.retain(|&x| x != k as u64);
        }
    }
    if !grabs.is_empty() {
        {
            let mut g = p.lock().unwrap();
            g.state[i].lease.clear();
            g.state[i].summary = format!("vision judge on the master: judging {} grabs", grabs.len());
            publish_changed(ctx, &g);
            cv.notify_all();
        }
        let started = Instant::now();
        match judge_deferred(&ctx.repo, &grabs, Path::new(log_path.as_str())) {
            Judged::Pass(n) => summary.push_str(&format!("; judged on the master: {n} grabs")),
            Judged::Miss(e) => {
                state = "fail";
                summary = format!("vision judge on the master: {e}");
            }
            Judged::NoVerdict(e) => {
                state = "incomplete";
                summary = format!("{JUDGE_FAULT}: {e}");
            }
        }
        secs += started.elapsed().as_secs_f64();
    }
    let judge_fault = summary.starts_with(JUDGE_FAULT);
    if (state == "fail" && summary.starts_with("vision judge on the master:")) || judge_fault {
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(log_path.as_str()) {
            let tag = if judge_fault { "CI-NO-VERDICT" } else { "CIERR" };
            for line in summary.lines().filter(|l| !l.trim().is_empty()) {
                let _ = writeln!(f, "{tag} {line}");
            }
        }
    }
    // lane work took the box back (the master preempts background work): the shard waits again
    if post_stop == PostReleaseStop::None && state == "incomplete" && super::leg::was_preempted(&lease) {
        let mut g = p.lock().unwrap();
        g.reserved[i] = None;
        g.state[i].state = "wait".into();
        g.state[i].summary = format!("preempted on {node} by lane work; asks again");
        publish_changed(ctx, &g);
        cv.notify_all();
        return true;
    }
    let mut log = if replay.is_some() {
        std::fs::read(log_path.as_str()).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default()
    } else {
        std::fs::read_to_string(log_path.as_str()).unwrap_or_default()
    };
    let mut replay_summary = None;
    if let Some((app, previous)) = &replay {
        let path = Path::new(log_path.as_str());
        let warn = |e| ctx.store.event("ci", Sev::Warn, format!("CI replay {run_id} {app}: {e}"), None);
        let text = replay_command_output(&log).filter(|_| post_stop == PostReleaseStop::None);
        let window = text.and_then(|text| parse_replay_window(app, text).unwrap_or_else(|reason| { warn(reason.to_string()); None }));
        let judgment = text.and_then(|text| judge_replay(app, text, state, previous, window.as_ref()));
        let mut run_red = state == "fail";
        let mut reds = Vec::new();
        let mut lines = String::new();
        if let Some(judgment) = judgment {
            state = judgment.state;
            summary = judgment.rate.to_string();
            replay_summary = Some(summary.clone());
            reds = judgment.reds;
            lines = judgment.errors;
        }
        // The rolling snapshot keeps the last valid judged window. A probe publishes no
        // snapshot and must answer from its own final attempt even if that attempt was silent.
        let empty = ReplayWindow::new();
        let observed = if run_id.ends_with(PROBE_RUN) { Some(window.as_ref().unwrap_or(&empty)) }
            else { replay_summary.as_ref().and(window.as_ref()) };
        if let Err(e) = remember_replay(&ctx.home, &run_id, app, observed) {
            ctx.store.event("ci", Sev::Err, format!("CI replay evidence {run_id}: {e}"), None);
        }
        if !at.failed_on.is_empty() {
            let first = read_replay_reds(&path.with_extension("replay-first.json")).unwrap_or_else(|e| { warn(e); None });
            if let Some(first) = first {
                if state == NO_VERDICT && first.run_red { run_red = true; }
                settle_replay_retry(&ctx.home, first, &mut at, window.as_ref(), &mut reds, &mut lines, warn);
            }
        }
        if !reds.is_empty() { state = "fail"; }
        if let Err(e) = write_replay_reds(path, app, &at.at, run_red, &reds) {
            ctx.store.event("ci", Sev::Err, format!("CI replay bucket evidence {run_id}: {e}"), None);
        }
        if !lines.is_empty() && !log.ends_with(&lines) {
            if let Err(e) = std::fs::OpenOptions::new().append(true).open(path).and_then(|mut f| f.write_all(lines.as_bytes())) {
                ctx.store.event("ci", Sev::Err, format!("CI replay log {run_id}: {e}"), None);
            }
            log.push_str(&lines);
        }
    }
    if let Some((key, per)) = (post_stop == PostReleaseStop::None).then(|| replay_measure(&shard, state, &log, secs)).flatten() {
        ctx.store.update(|d| d.ci.measured(&key, per)).unwrap_or_else(|e| { eprintln!("devhub state: {e}"); Default::default() });
    }
    let mut errors = if state == "fail" { super::ci_status::error_lines(&log) } else { Vec::new() };
    if state == "fail" && summary.starts_with(crate::bucket::STOPPED_BY) {
        first_error(&mut errors, &stop_error(&summary, &lease));
    }
    let bs = boxes(ctx);
    let mut g = p.lock().unwrap();
    g.reserved[i] = None;
    if shard.id == REPLAY && !at.failed_on.is_empty() { g.state[i].errors = at.errors; }
    // Resolve the two attempts before storing either a normal or an overdue completion.
    let second_no_verdict = state == NO_VERDICT && !g.state[i].failed_on.is_empty();
    if second_no_verdict {
        (state, summary, errors) = no_verdict_on_second_box(&g.state[i], &node, &summary);
    }
    // overdue: its real end, as it came (the run went on without it)
    if g.overdue[i] {
        g.state[i].secs = secs;
        if matches!(post_stop, PostReleaseStop::Corrupt(_)) {
            publish_changed(ctx, &g);
            cv.notify_all();
            return false;
        }
        let was = std::mem::take(&mut g.state[i].summary);
        g.state[i].state = state.into();
        g.state[i].summary = format!("{summary} (after {:.0} s; {was})", secs);
        g.state[i].errors = errors;
        let id = g.state[i].id.clone();
        if state != "incomplete" && post_stop == PostReleaseStop::None {
            ctx.store.update(|d| d.ci.measured(&id, secs)).unwrap_or_else(|e| { eprintln!("devhub state: {e}"); Default::default() });
        }
        publish_changed(ctx, &g);
        cv.notify_all();
        let late = post_stop == PostReleaseStop::None && g.proofs_collected && units_of(&shard).iter().enumerate().any(|(k, _)| unit_passed(&shard, &g.state[i], k));
        let (shards, states, run_id, sweep) = (g.shards.clone(), g.state.clone(), g.run_id.clone(), g.sweep);
        drop(g);
        if shard.id == REPLAY { finish_replay(ctx, &run_id); }
        if late {
            let run = ctx.store.read(|d| d.ci.slot(sweep).iter().chain(d.ci.runs.iter()).find(|r| r.id == run_id && r.sweep == sweep).cloned());
            if let Some(run) = run {
                let wanted = units_of(&shard);
                let dir = ctx.logs("ci").join(&run_id);
                let mut legs = LegDigests::new();
                leg_digests(ctx, &run.pair, &dir, &wanted, &states, &mut legs);
                let result = Tree::at(&ctx.repo, &run.pair).and_then(|tree| Digests::at(&dir, &tree, &wanted)).and_then(|dg| {
                    let mut updates = passed_units(ctx, &run.pair, &dg, &legs, &shards, &states, wall_ms());
                    updates.retain(|(u, _), _| wanted.contains(u));
                    publish_proofs(ctx, &run.pair, &updates, !run.checkout.is_empty())
                });
                if let Err(e) = result { ctx.store.event("ci", Sev::Err, format!("late CI proof: {e}"), None); }
            }
        }
        return false;
    }
    // a first failure asks a second box of that OS; its log stays beside the next one's
    if state == "fail" && g.second_box(i, &node, &bs, &summary, errors.clone()) {
        if shard.id == REPLAY {
            let path = Path::new(log_path.as_str());
            if let Err(e) = std::fs::copy(path.with_extension("replay.json"), path.with_extension("replay-first.json")) {
                ctx.store.event("ci", Sev::Err, format!("CI replay first attempt {run_id}: {e}"), None);
            }
        }
        let _ = std::fs::rename(log_path.as_str(), format!("{log_path}.{node}"));
        let evidence = ctx.logs("ci").join(&run_id).join(safe(&shard.id));
        if evidence.exists() {
            let _ = std::fs::rename(&evidence, evidence.with_file_name(format!("{}.{}", safe(&shard.id), safe(&node))));
        }
        publish_changed(ctx, &g);
        cv.notify_all();
        return false;
    }
    let devhub = g.ended_by_devhub(i, &node, state, &summary);
    let by_devhub = devhub.is_some();
    let (state, summary) = devhub.unwrap_or((state, summary));
    if state == "incomplete" && !matches!(post_stop, PostReleaseStop::Corrupt(_)) && !judge_fault && !by_devhub && g.state[i].lost.iter().map(|(_, k)| *k).sum::<u32>() < 2 * LOST_TRIES {
        // a lost lease: the shard is asked again (twice on one box, then elsewhere)
        // an unfit box is not asked again; a lost lease is, once
        let n = if summary.starts_with("unfit:") { LOST_TRIES } else { 1 };
        let s = &mut g.state[i];
        match s.lost.iter_mut().find(|(b, _)| node == *b) {
            Some((_, k)) => *k += n,
            None => s.lost.push((node.into(), n)),
        }
        g.state[i].state = "wait".into();
        g.state[i].summary = summary;
    } else {
        let first = g.state[i].failed_on.clone();
        g.state[i].state = state.into();
        g.state[i].secs = secs;
        if first.is_empty() || second_no_verdict {
            g.state[i].summary = summary;
            g.state[i].errors = errors;
        } else if state == "ok" {
            // the pass stands; what the first box said stays, loudly
            let how = if g.state[i].failed_why.starts_with(ENDED_BY_DEVHUB) { "was ended by devhub" } else { "FAILED" };
            let line = format!("ci: {} {how} on {first} and passed on {node}: {}", g.state[i].id, g.state[i].errors.first().unwrap_or(&g.state[i].failed_why));
            ctx.store.event("ci", Sev::Err, line, None);
            g.state[i].summary = format!("passed on {node}; {summary}; FAILED on {first}: {}", g.state[i].failed_why);
            let n = g.failed_only_on(&first);
            if n == BOX_OUT {
                ctx.store.event("ci", Sev::Err, format!("ci: {first} is out of this run: {n} shards failed there and passed elsewhere (its toolchain or cache?)"), None);
            }
        } else if by_devhub {
            g.state[i].summary = summary;
            g.state[i].errors = errors;
        } else {
            g.state[i].summary = format!("failed on {first} and on {node}: {summary}");
            g.state[i].errors = errors;
        }
        if let Some(rate) = replay_summary { g.state[i].summary = rate; }
        if state != "incomplete" && post_stop == PostReleaseStop::None {
            let id = g.state[i].id.clone();
            ctx.store.update(|d| d.ci.measured(&id, secs)).unwrap_or_else(|e| { eprintln!("devhub state: {e}"); Default::default() });
        }
    }
    publish_changed(ctx, &g);
    cv.notify_all();
    let detached_replay = shard.id == REPLAY && g.proofs_collected && g.finished(i);
    drop(g);
    if detached_replay { finish_replay(ctx, &run_id); }
    false
}

fn no_verdict_on_second_box(first: &CiShard, node: &str, why: &str) -> (&'static str, String, Vec<String>) {
    let on = &first.failed_on;
    let reason = &first.failed_why;
    if reason.starts_with(ENDED_BY_DEVHUB) {
        (NO_VERDICT, format!("{why}; on {on}: {reason}"), Vec::new())
    } else {
        ("fail", format!("failed on {on}: {reason}; on {node}: no verdict: {why}"), first.errors.clone())
    }
}

/// A smoke's zero exit covers its script's flow; the acceptances it saved still need the judge, in
/// the gate's shards and the sweep's alike.
fn saves_grabs(shard: &Shard) -> bool {
    shard.steps.iter().any(|step| step.iter().any(|word| word == "smoke"))
}

struct DeferredGrab {
    step: String,
    image: PathBuf,
    prompt_path: PathBuf,
}

/// A gate has one smoke run. Its numbered accepts are the manifest: require every file the
/// log promised to have arrived in this transfer, so an old or partial copy cannot pass it.
fn copy_deferred(held: &Held, log: &Path, dst: &Path) -> Result<Vec<DeferredGrab>, String> {
    let text = std::fs::read_to_string(log).map_err(|e| format!("{}: {e}", log.display()))?;
    let mut dir = None;
    let mut accepts = Vec::new();
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("CI-DEFER-DIR ") {
            if dir.is_some_and(|old| old != path) || !path.starts_with("target/ci-leg/") || !path.ends_with("/deferred") || Path::new(path).components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
                return Err(format!("invalid or conflicting CI-DEFER-DIR: {path}"));
            }
            dir = Some(path);
        } else if let Some(rest) = line.strip_prefix("CI-DEFER ") {
            let (n, step) = rest.split_once(' ').ok_or_else(|| format!("invalid CI-DEFER: {rest}"))?;
            // A restart can follow the same completed lease run again if it died between
            // writing the output and noting the next step. Those log lines are not new accepts.
            if n.parse::<usize>().ok().and_then(|n| n.checked_sub(1)).and_then(|i| accepts.get(i)) == Some(&(n, step)) {
                continue;
            }
            if dir.is_none() || n != format!("{:02}", accepts.len() + 1) || step.trim().is_empty() {
                return Err(format!("invalid or out-of-order CI-DEFER: {rest}"));
            }
            accepts.push((n, step));
        }
    }
    if accepts.is_empty() {
        return Ok(Vec::new());
    }
    let dir = dir.ok_or("CI-DEFER without CI-DEFER-DIR")?;
    let copied = held.get(LANE, dir, dst)?;
    if copied.len() != accepts.len() * 3 {
        return Err("deferred files do not match the logged acceptances".into());
    }
    let mut grabs = Vec::new();
    for (n, logged_step) in accepts {
        let base = dst.join("deferred").join(n);
        let image = base.with_extension("png");
        let prompt_path = base.with_extension("txt");
        let step_path = base.with_extension("step");
        for path in [&image, &prompt_path, &step_path] {
            if !copied.contains(path) {
                return Err(format!("{logged_step}: missing {}", path.display()));
            }
        }
        let step = std::fs::read_to_string(&step_path).map_err(|e| format!("{logged_step}: {}: {e}", step_path.display()))?;
        if step.replace(['\r', '\n'], " ") != logged_step {
            return Err(format!("{logged_step}: deferred step differs from its log"));
        }
        grabs.push(DeferredGrab { step, image, prompt_path });
    }
    Ok(grabs)
}

/// One response from the judge process; keep its original JSON for the evidence file.
#[derive(Debug)]
struct JudgeLine {
    image: PathBuf,
    yes: bool,
    raw: String,
    secs: f64,
    hub: String,
    parse_error: bool,
    why: String,
    err: Option<String>,
    json: String,
}

fn parse_judge_line(line: &str) -> Result<JudgeLine, String> {
    let v = makepad_strict_json::parse(line.as_bytes()).map_err(|e| format!("vision judge JSON: {e}"))?;
    let string = |key| v.get(key).and_then(Value::as_str).map(str::to_string).ok_or_else(|| format!("vision judge: missing or invalid {key}"));
    if v.get("unreachable").is_some() {
        return Err(string("unreachable")?);
    }
    let image = PathBuf::from(string("image")?);
    if v.get("err").is_some() {
        return Ok(JudgeLine { image, yes: false, raw: String::new(), secs: 0.0, hub: String::new(), parse_error: false, why: String::new(), err: Some(string("err")?), json: line.into() });
    }
    let boolean = |key| v.get(key).and_then(Value::as_bool).ok_or_else(|| format!("vision judge: missing or invalid {key}"));
    let secs = match v.get("seconds") {
        Some(Value::F64(n)) => *n,
        Some(Value::Int(n)) => *n as f64,
        _ => return Err("vision judge: missing or invalid seconds".into()),
    };
    Ok(JudgeLine { image, yes: boolean("yes")?, raw: string("raw")?, secs, hub: string("hub")?, parse_error: boolean("parse_error")?, why: string("why")?, err: None, json: line.into() })
}

/// The master judges the whole batch in one child, outside devhub's linked crate closure.
fn run_judge(repo: &Path, pairs: &[(PathBuf, PathBuf)]) -> Result<Vec<JudgeLine>, String> {
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    let mut cmd = std::process::Command::new(super::roll::cargo_bin());
    cmd.args(["run", "--profile", "host", "-q", "--manifest-path"]).arg(repo.join("Cargo.toml"))
        .args(["-p", "makepad-ci-judge", "--bin", "makepad-ci-judge", "--"])
        .stdin(std::process::Stdio::null());
    for (image, prompt) in pairs {
        cmd.arg(image).arg(prompt);
    }
    let out = cmd.output().map_err(|e| format!("vision judge: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    // An unreachable response carries the useful reason even though the child exits with 2.
    for line in stdout.lines() {
        if let Ok(v) = makepad_strict_json::parse(line.as_bytes()) {
            if let Some(why) = v.get("unreachable").and_then(Value::as_str) {
                return Err(why.to_string());
            }
        }
    }
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let mut tail: Vec<_> = stderr.lines().rev().take(20).collect();
        tail.reverse();
        return Err(format!("vision judge: {}\n{}", out.status, tail.join("\n")));
    }
    let lines = stdout.lines().map(parse_judge_line).collect::<Result<Vec<_>, _>>()?;
    if lines.len() != pairs.len() {
        return Err(format!("vision judge: expected {} responses, got {}", pairs.len(), lines.len()));
    }
    for (line, (image, _)) in lines.iter().zip(pairs) {
        if line.image != *image {
            return Err(format!("vision judge: expected {}, got {}", image.display(), line.image.display()));
        }
    }
    Ok(lines)
}

/// Why a judged grab is no pass: the questions answered otherwise than expected; a reply that
/// cannot be read, with the reply.
fn failure(v: &JudgeLine) -> String {
    match (v.parse_error, v.why.is_empty()) {
        (true, _) => format!("vision parse failed: {}; the reply:\n{}", v.why, v.raw),
        (false, true) => v.raw.clone(),
        (false, false) => v.why.clone(),
    }
}

/// `ci judge <dir>...`: each saved grab `NN.png` of the dirs judged again against its `NN.txt`
/// (a CI run's `deferred` dir, or a copy with the acceptance texts rewritten); nothing is written.
fn judge_saved(repo: &Path, dirs: &[&str]) -> Result<String, String> {
    if dirs.is_empty() {
        return Err("ci judge <dir>...: judges each NN.png there against its NN.txt".into());
    }
    let mut pairs = Vec::new();
    for dir in dirs {
        let mut grabs: Vec<PathBuf> = std::fs::read_dir(dir).map_err(|e| format!("{dir}: {e}"))?.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|x| x == "png")).collect();
        grabs.sort();
        pairs.extend(grabs.into_iter().map(|image| { let prompt = image.with_extension("txt"); (image, prompt) }));
    }
    let mut rows = Vec::new();
    for v in run_judge(repo, &pairs)? {
        let grab = s(v.image.display().to_string());
        rows.push(match &v.err {
            None => obj(vec![("grab", grab), ("yes", Value::Bool(v.yes)), ("why", s(if v.yes { String::new() } else { failure(&v) })), ("raw", s(&v.raw)), ("hub", s(&v.hub))]),
            Some(e) => obj(vec![("grab", grab), ("err", s(e))]),
        });
    }
    Ok(obj(vec![("judged", Value::Arr(rows))]).to_json())
}

/// Runs only on a shard worker, with its lease released and no pool lock held.
/// What a shard's judged grabs say: all passed (how many), a question answered otherwise than
/// expected (the app's failure), or no verdict: the judge's fault, not the app's (a reply it
/// cannot read, a grab it could not judge, the judge itself out of reach).
enum Judged { Pass(usize), Miss(String), NoVerdict(String) }

/// A shard's summary when its judge gave no verdict ([`Judged::NoVerdict`]): no failure of its
/// app, and it is not asked again.
const JUDGE_FAULT: &str = "no verdict, the vision judge's fault (not the app's)";

/// How a shard's line starts when devhub ended its lease (hung, its disk): devhub's verdict, run
/// again on a second box, and a red only when it ends so there too ([`Pool::ended_by_devhub`]).
pub(crate) const ENDED_BY_DEVHUB: &str = "ended by devhub";

fn judge_deferred(repo: &Path, grabs: &[DeferredGrab], log: &Path) -> Judged {
    let pairs: Vec<_> = grabs.iter().map(|g| (g.image.clone(), g.prompt_path.clone())).collect();
    match run_judge(repo, &pairs) {
        Ok(verdicts) => grabs_judged(grabs, verdicts, log),
        Err(why) => Judged::NoVerdict(format!("{}: {why}", grabs[0].step)),
    }
}

/// The verdicts of a shard's grabs, said in its log ([`judge_deferred`]). A reply that leaves a
/// question unanswered is no verdict: one that listed dozens of a window's labels for its second
/// question ran out of tokens before its third, and failed an app that came up (apps/finance, 11-16).
fn grabs_judged(grabs: &[DeferredGrab], verdicts: Vec<JudgeLine>, log: &Path) -> Judged {
    let mut f = match std::fs::OpenOptions::new().append(true).open(log) {
        Ok(f) => f,
        Err(e) => return Judged::NoVerdict(format!("{}: {e}", log.display())),
    };
    let (mut missed, mut faults) = (Vec::new(), Vec::new());
    for (grab, verdict) in grabs.iter().zip(verdicts) {
        match &verdict.err {
            None => {
                let _ = writeln!(f, "CI-JUDGE {} on {} in {:.1} s", grab.step, verdict.hub, verdict.secs);
                for line in verdict.raw.lines() {
                    let _ = writeln!(f, "  {line}");
                }
                let evidence = grab.image.with_extension("verdict.json");
                if let Err(e) = std::fs::write(&evidence, &verdict.json) {
                    faults.push(format!("{}: {}: {e}", grab.step, evidence.display()));
                }
                if verdict.parse_error {
                    faults.push(format!("{}: {}", grab.step, failure(&verdict)));
                } else if !verdict.yes {
                    missed.push(format!("{}: {}", grab.step, failure(&verdict)));
                }
            }
            Some(e) => faults.push(format!("{}: {e}", grab.step)),
        }
    }
    if !missed.is_empty() {
        Judged::Miss(missed.join("\n"))
    } else if !faults.is_empty() {
        Judged::NoVerdict(faults.join("\n"))
    } else {
        let _ = writeln!(f, "judged on the master: {} grabs", grabs.len());
        Judged::Pass(grabs.len())
    }
}

/// Judge one completed step. A final neutral report ends the shard without a pass checkpoint.
fn step_exit(shard: &Shard, k: usize, code: i32, text: &str, failed: &[String]) -> (&'static str, String) {
    if code == 0 && k + 1 == shard.steps.len() && failed.is_empty() {
        if let Some(why) = text.lines().rev().filter_map(|l| l.strip_prefix("CI-NO-VERDICT ")).map(str::trim).find(|s| !s.is_empty()) {
            return (NO_VERDICT, why.to_string());
        }
    }
    let (ok, why) = judge(shard.judge, &step_name(&shard.steps[k]), code, text);
    (if ok { "ok" } else { "fail" }, why)
}

fn finished_steps(count: usize, failed: &[String]) -> (&'static str, String) {
    if failed.is_empty() {
        ("ok", format!("{count} step{} ok", if count == 1 { "" } else { "s" }))
    } else {
        ("fail", failed.join("; "))
    }
}

/// The steps of a shard in its lease, from the one `at` names (a run in flight there is followed
/// from the start of its output: a step's output reaches the log when it ends), their output
/// appended to its log: (state, summary). `note` hears the step, its run and the results so far.
fn run_steps(held: &Held, shard: &Shard, log: &Path, at: &CiShard, note: &mut dyn FnMut(usize, u64, &[String], &[(usize, f64, bool)]), took: &mut Vec<(usize, f64, bool)>) -> (&'static str, String) {
    let first = at.step as usize;
    let file = if first == 0 && at.run_n == 0 { std::fs::File::create(log) } else { std::fs::OpenOptions::new().append(true).create(true).open(log) };
    let Ok(mut f) = file else { return ("incomplete", "cannot write its log".into()) };
    let mut failed = at.failed.clone();
    for (k, step) in shard.steps.iter().enumerate().skip(first) {
        let mut out: Vec<u8> = Vec::new();
        // a shard's steps are its lease's runs in order (a lease starts it at its first step): a
        // step whose run the node has though no master noted it is followed, not run again
        let started = match (k == first, at.run_n) {
            (true, 0) => match held.has_run(k as u64 + 1) {
                Ok(true) => Some(k as u64 + 1),
                Ok(false) => None,
                Err(e) => {
                    let _ = writeln!(f, "== lost: {e}");
                    return ("incomplete", format!("{}: {e}", step_name(step)));
                }
            },
            (true, n) => Some(n),
            _ => None,
        };
        let t0 = Instant::now();
        let r = if let Some(n) = started {
            note(k, n, &failed, took);
            held.follow(n, 0, &mut out)
        } else {
            let _ = writeln!(f, "$ {}", step.join(" "));
            held.run_asked(&format!("step-{k}"), ".", step, &mut out, &mut |n| note(k, n, &failed, took))
        };
        let _ = f.write_all(&out);
        let text = String::from_utf8_lossy(&out);
        match r {
            Ok(makepad_remote::hot::JIT_ERROR_EXIT) => {
                let verdict = makepad_remote::hot::Verdict::from_output(makepad_remote::hot::JIT_ERROR_EXIT, &text)
                    .map(|v| v.line()).unwrap_or_else(|| "Relax infrastructure error; its verdict record was not received".into());
                return ("incomplete", verdict);
            }
            // the step says this box cannot do it (ci_xcheck.sh: no std for the target)
            Ok(UNFIT) => {
                let _ = writeln!(f, "== exit {UNFIT}: this box cannot run it");
                let why = text.lines().rev().find(|l| crate::run_names::after(l, "").is_none()).unwrap_or("");
                return ("incomplete", format!("unfit: {}: {why}", step_name(step)));
            }
            Ok(code) => {
                let (state, why) = step_exit(shard, k, code, &text, &failed);
                if shard.id == REPLAY && k + 1 == shard.steps.len() {
                    let _ = writeln!(f, "\n== replay-output {}", text.len());
                }
                if state == NO_VERDICT {
                    let _ = writeln!(f, "== exit {code}");
                    return (state, why);
                }
                let ok = state == "ok";
                let _ = writeln!(f, "== exit {code}{}", if ok { String::new() } else { format!(": {why}") });
                // (a run followed from its middle has no whole time)
                took.push((k, if started.is_none() { t0.elapsed().as_secs_f64() } else { 0.0 }, ok));
                if !ok {
                    failed.push(why);
                }
                note(k + 1, 0, &failed, took);
            }
            Err(e) if e.split_once(" ended (stopped): ").is_some_and(|(_, d)| d.starts_with(crate::bucket::STOPPED_BY)) => {
                let (before, desc) = e.split_once(" ended (stopped): ").unwrap();
                let lease = before.split_whitespace().next().unwrap_or(&held.id);
                let _ = writeln!(f, "== stopped: {e}\n{}", stop_error(desc, lease));
                took.push((k, 0.0, false));
                failed.push(desc.to_string());
                note(k + 1, 0, &failed, took);
                return ("fail", desc.to_string());
            }
            // devhub's verdict, not the code's: a second box runs it ([`Pool::ended_by_devhub`])
            Err(e) if e.contains(" ended (hung)") => {
                let lease = e.split(' ').next().unwrap_or("");
                let idle = e.split_once(" ended (hung): ").map_or("every process idle", |(_, why)| why);
                let why = format!("{ENDED_BY_DEVHUB}: {}: hung, {idle} (the hub's inbox has its stacks: `{lease} stalled`)", step_name(step));
                let _ = writeln!(f, "== hung: {e}");
                took.push((k, 0.0, false));
                failed.push(why);
                note(k + 1, 0, &failed, took);
                return ("fail", failed.join("; "));
            }
            // a result too: it took its box's disk, and would take the next one's
            Err(e) if e.contains(" ended (disk): ") => {
                let _ = writeln!(f, "== ended: {e}");
                took.push((k, 0.0, false));
                failed.push(format!("{ENDED_BY_DEVHUB}: {}: {e}", step_name(step)));
                note(k + 1, 0, &failed, took);
                return ("fail", failed.join("; "));
            }
            Err(e) => {
                let _ = writeln!(f, "== lost: {e}");
                return ("incomplete", format!("{}: {e}", step_name(step)));
            }
        }
    }
    finished_steps(shard.steps.len(), &failed)
}

// ---------------------------------------------------------------- proof publication

pub type Updates = BTreeMap<(Unit, Os), Proof>;

pub(crate) fn date(ms: u64) -> String {
    let t = stamp(ms);
    format!("{}-{}-{}", &t[..4], &t[4..6], &t[6..8])
}

fn unit_passed(sh: &Shard, st: &CiShard, k: usize) -> bool {
    if (sh.id.starts_with("test:") || sh.id.starts_with("wtest:")) && sh.dirs.as_ref().is_some_and(|d| d.len() > 1 && d.len() == sh.steps.len()) {
        st.steps_ok.contains(&(k as u64))
    } else {
        st.state == "ok"
    }
}

/// A crate's tests pass only when every planned target of it passed on that OS, all with the same
/// inputs: a proof names the pair its legs ran (a sweep leg's own, [`sweep_leg`]); targets that
/// ran at different inputs prove none of them.
fn passed_units(ctx: &Ctx, pair: &Pair, dg: &Digests, legs: &LegDigests, shards: &[Shard], state: &[CiShard], at_ms: u64) -> Updates {
    let oses: BTreeMap<String, Os> = ctx.leases.nodes().into_iter().filter_map(|n| n.caps.map(|c| (n.name, Os::of(&c.os)))).collect();
    let mut groups: BTreeMap<(Unit, Os), Vec<(&CiShard, bool)>> = BTreeMap::new();
    for (sh, st) in shards.iter().zip(state) {
        let os = if sh.os == Os::Any { oses.get(st.node.as_str()).copied().unwrap_or(Os::Any) } else { sh.os };
        if os == Os::Any {
            continue;
        }
        for (k, unit) in units_of(sh).into_iter().enumerate() {
            groups.entry((unit, os)).or_default().push((st, unit_passed(sh, st, k)));
        }
    }
    groups.into_iter().filter_map(|((unit, os), states)| {
        if states.iter().any(|(_, ok)| !ok) || states.iter().all(|(s, _)| !s.kept.is_empty()) {
            return None;
        }
        // each target's inputs: at its run's pair (a kept result too) or its leg's
        let mut ran: Vec<(u64, &Pair, &str)> = Vec::new();
        for (s, _) in &states {
            let at = if s.at.work.is_empty() { pair } else { &s.at };
            let digests = if at == pair { Some(dg) } else { legs.get(&at.rev()).and_then(Option::as_ref) };
            ran.push((s.granted_ms, at, digests.map(|d| d.of(&unit, os)).filter(|d| !d.is_empty())?));
        }
        if ran.iter().any(|(_, _, d)| *d != ran[0].2) {
            return None;
        }
        let (_, at, digest) = ran.into_iter().max_by_key(|(granted, _, _)| *granted)?;
        Some(((unit.clone(), os), Proof { digest: digest.to_string(), pair: at.clone(), capture: String::new(), date: date(at_ms) }))
    }).collect()
}

/// Read, merge and write under one proof lock so concurrent runs preserve each other's sections.
fn write_updates(repo: &Path, updates: &Updates) -> Result<Vec<String>, String> {
    static PROOFS: Mutex<()> = Mutex::new(());
    let _proofs = PROOFS.lock().unwrap_or_else(|e| e.into_inner());
    let mut files: BTreeMap<String, (CiConf, Proofs)> = BTreeMap::new();
    for ((unit, os), proof) in updates {
        let file = unit.file();
        if !files.contains_key(&file) {
            let both = match std::fs::read_to_string(repo.join(&file)) {
                Ok(text) => (read_conf(&text)?, read_proofs(&text)?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (CiConf::default(), Proofs::new()),
                Err(e) => return Err(format!("{file}: {e}")),
            };
            files.insert(file.clone(), both);
        }
        files.get_mut(&file).unwrap().1.insert((unit.section.clone(), *os), proof.clone());
    }
    let mut changed = Vec::new();
    for (file, (conf, proofs)) in files {
        let text = write_proofs(&conf, &proofs);
        let path = repo.join(&file);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(&text) {
            std::fs::write(&path, text).map_err(|e| format!("{file}: {e}"))?;
            changed.push(file);
        }
    }
    Ok(changed)
}

fn publish_proofs(ctx: &Ctx, pair: &Pair, updates: &Updates, calling: bool) -> Result<String, String> {
    if calling && !on_work(&ctx.repo) {
        write_updates(&ctx.repo, updates).map(|files| format!("{} proof files written", files.len()))
    } else {
        commit_proofs(ctx, pair, updates)
    }
}

/// Detached, owned worktrees; even a failed publication removes its checkouts.
struct ProofCheckout {
    trees: Vec<(std::path::PathBuf, std::path::PathBuf)>,
}

impl ProofCheckout {
    fn add(&mut self, repo: &Path, dir: &Path, rev: &str) -> Result<(), String> {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        super::git(repo, &["worktree", "add", "--detach", &dir.to_string_lossy(), rev])?;
        self.trees.push((repo.to_path_buf(), dir.to_path_buf()));
        let root = if dir.ends_with(COMMERCIAL) { dir.parent().and_then(Path::parent).unwrap_or(dir) } else { dir };
        crate::ci_merge::install_merge_driver(dir, root)
    }

    fn remove(&mut self) -> Result<(), String> {
        while let Some((repo, dir)) = self.trees.last() {
            super::git(repo, &["worktree", "remove", "--force", &dir.to_string_lossy()])?;
            self.trees.pop();
        }
        Ok(())
    }
}

impl Drop for ProofCheckout {
    fn drop(&mut self) {
        if let Err(e) = self.remove() {
            eprintln!("ci proof cleanup: {e}");
        }
    }
}

static MERGE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// One paired hand-in, with only proof files staged and the master's author identity.
pub fn commit_proofs(ctx: &Ctx, pair: &Pair, updates: &Updates) -> Result<String, String> {
    if updates.is_empty() {
        return Ok("no new proofs".into());
    }
    let name = format!("ci-proof-{}-{}-{}", stamp(wall_ms()), std::process::id(), MERGE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let root = ctx.home.join("ci-proof").join(&name);
    let mut scratch = ProofCheckout { trees: Vec::new() };
    scratch.add(&ctx.repo, &root, &pair.work)?;
    let commercial = updates.keys().any(|(u, _)| u.dir.starts_with("apps/commercial/"));
    if commercial {
        scratch.add(&ctx.commercial(), &root.join(COMMERCIAL), &pair.main)?;
    }
    let files = write_updates(&root, updates)?;
    // the identity git itself would commit with (a checkout with no user.name gets the system's)
    let ident = super::git(&ctx.repo, &["var", "GIT_AUTHOR_IDENT"])?;
    let (who, email) = ident.split_once(" <").and_then(|(n, r)| r.split_once('>').map(|(e, _)| (n.trim().to_string(), e.to_string()))).ok_or_else(|| format!("git var GIT_AUTHOR_IDENT: {ident}"))?;
    // (a sweep's legs ran on the pairs of the rolling runs: each one its proofs name)
    let pairs: BTreeSet<String> = updates.values().map(|p| p.pair.short()).collect();
    let message = format!("ci proofs: {} units at {}", updates.len(), pairs.into_iter().collect::<Vec<_>>().join(" "));
    let mut branches = ["-".to_string(), String::new()];
    for (i, prefix) in ["", "apps/commercial/"].iter().enumerate() {
        let changed: Vec<&str> = files.iter().filter(|f| f.starts_with("apps/commercial/") == (i == 1)).map(|f| f.strip_prefix(*prefix).unwrap_or(f)).collect();
        if changed.is_empty() {
            continue;
        }
        let repo = if i == 0 { root.clone() } else { root.join(COMMERCIAL) };
        let mut args = vec!["add", "--"];
        args.extend(changed.iter().copied());
        super::git(&repo, &args)?;
        let staged = super::git(&repo, &["diff", "--cached", "--name-only"])?;
        if staged.lines().any(|p| !changed.contains(&p) || !proof_path(p)) {
            return Err("ci proof commit contains other files".into());
        }
        super::git(&repo, &["-c", &format!("user.name={who}"), "-c", &format!("user.email={email}"), "-c", "commit.gpgsign=false", "commit", "--author", &format!("{who} <{email}>"), "-m", &message])?;
        super::git(&repo, &["branch", &name, "HEAD"])?;
        branches[i] = name.clone();
    }
    scratch.remove()?;
    if branches[0] == "-" && branches[1].is_empty() {
        return Ok("no changed proofs".into());
    }
    let com = ctx.commercial().to_string_lossy().into_owned();
    let line = if branches[1].is_empty() { format!("land add {} proof", branches[0]) } else { format!("land add {} {} {} proof", branches[0], com, branches[1]) };
    let c = makepad_remote::link::Client::new(makepad_remote::link::Target::Unix(crate::proto::control_socket()), "devhub-ci");
    let answer = crate::cli::ask(&c, None, "land", &line)?;
    let reply = answer.first().ok_or("ci proofs: no landing answer")?;
    let v = makepad_strict_json::parse(reply.as_bytes()).map_err(|_| "ci proofs: bad landing answer")?;
    if let Some(e) = v.get("err").and_then(Value::as_str) {
        return Err(format!("{name}: {e}"));
    }
    Ok(format!("{name}: {reply}"))
}

fn on_work(repo: &Path) -> bool {
    super::git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"]).is_ok_and(|b| b == "work")
}

/// The commits a checkout has out: makepad's HEAD and its nested commercial checkout's.
pub(crate) fn head_pair(repo: &Path) -> Result<Pair, String> {
    let work = super::git(repo, &["rev-parse", "HEAD"])?;
    let main = if repo.join(COMMERCIAL).join(".git").exists() { super::git(&repo.join(COMMERCIAL), &["rev-parse", "HEAD"])? } else { String::new() };
    Ok(Pair::new(&work, &main))
}

fn calling_ctx(ctx: &Ctx, repo: std::path::PathBuf) -> Arc<Ctx> {
    Arc::new(Ctx { repo, store: ctx.store.clone(), leases: ctx.leases.clone(), machine: ctx.machine.clone(), home: ctx.home.clone(), monitor: ctx.monitor.clone() })
}

fn sweep_tests(tree: &Tree, timing: &dyn Fn(&str) -> Option<f64>) -> Vec<Shard> {
    // All rotations: a tests section covers all the crate's targets on its platform.
    let mut shards = BTreeMap::new();
    for rotation in 0..3 {
        for sh in sweep_plan(tree, timing, rotation).into_iter().filter(|s| s.id.starts_with("test:") || s.id.starts_with("wtest:")) {
            shards.entry(sh.id.clone()).or_insert(sh);
        }
    }
    shards.into_values().collect()
}

fn test_batch(id: &str) -> bool {
    ["test:cpu:", "test:gpu:", "wtest:cpu:", "wtest:gpu:"].iter().any(|p| id.starts_with(*p))
}

fn test_shards(tree: &Tree, timing: &dyn Fn(&str) -> Option<f64>) -> Vec<Shard> {
    let mut out = Vec::new();
    for mut sh in sweep_tests(tree, &|_| None) {
        if !test_batch(&sh.id) { sh.est = timing(&sh.id).unwrap_or(sh.est); out.push(sh); continue; }
        for (step, dir) in sh.steps.iter().zip(sh.dirs.iter().flatten()) {
            let mut one = sh.clone();
            let prefix = if sh.os == Os::Windows { "wtest" } else { "test" };
            let pkg = step.last().unwrap();
            one.id = format!("{prefix}:{pkg}");
            one.steps = vec![step.clone()];
            one.dirs = Some(vec![dir.clone()]);
            one.est = timing(&one.id).unwrap_or(sh.est / sh.steps.len() as f64);
            out.push(one);
        }
    }
    out
}

/// The crates' test shards that run, batched by OS and GPU into shards of about [`GROUP_SECS`]; a
/// batch is as urgent as its most urgent crate.
fn batch_tests(shards: Vec<Shard>, lines: &mut Vec<(String, String)>, urgency: &mut BTreeMap<String, Urgency>, timing: &dyn Fn(&str) -> Option<f64>) -> Vec<Shard> {
    let why: BTreeMap<String, String> = lines.iter().cloned().collect();
    let mut pending: BTreeMap<(Os, bool), Vec<Shard>> = BTreeMap::new();
    let mut out = Vec::new();
    for sh in shards {
        let pkg = sh.id.strip_prefix("test:").or_else(|| sh.id.strip_prefix("wtest:")).filter(|p| !p.contains(':'));
        let batch = pkg.is_some_and(|p| timing(&format!("failing:{p}")).is_none())
            && matches!(sh.os, Os::Linux | Os::Windows) && sh.steps.len() == 1 && sh.dirs.as_ref().is_some_and(|d| d.len() == 1)
            && !why.get(&sh.id).is_some_and(|w| w.starts_with("kept:"));
        if batch { pending.entry((sh.os, sh.gpu)).or_default().push(sh); } else { out.push(sh); }
    }
    // Proofs stay per crate; only the dirty crates share a lease.
    for ((os, gpu), list) in pending {
        let by_id: BTreeMap<&str, &Shard> = list.iter().map(|sh| (sh.id.as_str(), sh)).collect();
        lines.retain(|(id, _)| !by_id.contains_key(id.as_str()));
        for (i, ids) in groups(list.iter().map(|sh| (sh.id.clone(), sh.est)).collect(), GROUP_SECS).into_iter().enumerate() {
            let members: Vec<&Shard> = ids.iter().map(|id| by_id[id.as_str()]).collect();
            let mut sh = (*members[0]).clone();
            let prefix = if os == Os::Windows { "wtest" } else { "test" };
            let tag = if gpu { "gpu" } else { "cpu" };
            sh.id = format!("{prefix}:{tag}:{:02}", i + 1);
            sh.steps = members.iter().flat_map(|s| s.steps.iter().cloned()).collect();
            sh.dirs = Some(members.iter().flat_map(|s| s.dirs.iter().flatten().cloned()).collect());
            sh.est = members.iter().map(|s| s.est).sum();
            let reasons: Vec<String> = members.iter().map(|s| format!("{}: {}", s.id.split_once(':').unwrap().1, why.get(&s.id).map_or("no proof", |w| w.strip_prefix("runs: ").unwrap_or(w)))).collect();
            lines.push((sh.id.clone(), format!("runs: {}", reasons.join("; "))));
            let soon = members.iter().filter_map(|s| urgency.get(&s.id).copied()).max().unwrap_or_default();
            urgency.insert(sh.id.clone(), soon);
            out.push(sh);
        }
    }
    out
}

/// The committed proofs at `tree` of each CI leg of `legs`, by the leg's units: each unit's proofs
/// on the leg's OS (a Linux and a macOS one for a leg of any OS), as [`kept_shard`] reads them. A
/// proof is written only by a run that passed the leg at its inputs, so one from a run at a tip
/// after a red says the leg passed since (the CI bucket's reds, bucket.rs `ci_reds`). A leg no plan
/// at `tree` has is left out.
pub fn leg_proofs(tree: &Tree, legs: &[&str]) -> BTreeMap<String, Vec<Vec<Proof>>> {
    let mut shards: Vec<Shard> = plan(tree, &|_| None, 0).into_iter().chain(live_replays(tree, &|_| None, 0)).collect();
    if legs.iter().any(|leg| !shards.iter().any(|s| s.id == *leg)) {
        shards.extend(sweep_plan(tree, &|_| None, 0).into_iter().chain(test_shards(tree, &|_| None)));
    }
    let mut out = BTreeMap::new();
    for leg in legs {
        let Some(sh) = shards.iter().find(|s| s.id == *leg) else { continue };
        let oses = if sh.os == Os::Any { vec![Os::Linux, Os::Macos] } else { vec![sh.os] };
        let units: Vec<Vec<Proof>> = units_of(sh).iter().map(|unit| {
            let proofs = proofs_at(tree, unit).unwrap_or_default();
            oses.iter().filter_map(|os| proofs.get(&(unit.section.clone(), *os)).cloned()).collect()
        }).collect();
        if !units.is_empty() { out.insert(leg.to_string(), units); }
    }
    out
}

fn kept_shard(tree: &Tree, dg: &Digests, sh: &Shard) -> Result<Option<String>, String> {
    let units = units_of(sh);
    if units.is_empty() {
        return Ok(None);
    }
    let mut kept = None;
    for unit in units {
        let proofs = proofs_at(tree, &unit)?;
        let oses = if sh.os == Os::Any { vec![Os::Linux, Os::Macos] } else { vec![sh.os] };
        let Some((os, p)) = oses.iter().find_map(|&os| proofs.get(&(unit.section.clone(), os)).filter(|p| p.digest == dg.of(&unit, os)).map(|p| (os, p))) else { return Ok(None) };
        kept = Some(format!("kept: proof on {} from {} {}", os.as_str(), p.pair.short(), p.date));
    }
    Ok(kept)
}

/// The calling checkout's committed units that need work. No hub, leases or state store.
pub fn status(repo: &Path) -> Result<Value, String> {
    let pair = head_pair(repo)?;
    let tree = Tree::at(repo, &pair)?;
    let apps = plan(&tree, &|_| None, 0);
    let tests = test_shards(&tree, &|_| None);
    // only a unit with a proof is hashed: one without needs work whatever its digest
    let mut units: Vec<Unit> = Vec::new();
    for unit in apps.iter().chain(&tests).flat_map(units_of) {
        if proofs_at(&tree, &unit)?.keys().any(|(section, _)| *section == unit.section) { units.push(unit); }
    }
    let dg = Digests::at(repo, &tree, &units)?;
    let (picked, lines, _) = select(repo, &pair, &tree, &dg, apps, &|_| 1, &BTreeSet::new(), &BTreeSet::new())?;
    let mut dirty = BTreeMap::new();
    let mut changes = Changes::new();
    for sh in picked.iter().chain(&tests) {
        if sh.id.starts_with("smoke:") && lines.iter().any(|(id, why)| id == &sh.id && why.starts_with("kept:")) {
            continue;
        }
        for unit in units_of(sh) {
            let proofs = proofs_at(&tree, &unit)?;
            if proofs.get(&(unit.section.clone(), sh.os)).is_some_and(|p| p.digest == dg.of(&unit, sh.os)) {
                continue;
            }
            // its own OS's proof says what changed since: another's is newer (a Windows unit read
            // "Cargo.lock changed" since the Linux proof of its crate, 11-05)
            let why = match proofs.get(&(unit.section.clone(), sh.os)).or_else(|| newest(&proofs, &unit.section)) {
                Some(proof) => format!("proof {} stale: {} changed", proof.date, stale_path(repo, &pair, &unit, proof, dg.closures.get(&unit), &mut changes).1),
                None => "no proof".to_string(),
            };
            dirty.insert((unit, sh.os), why);
        }
    }
    let rows = dirty.into_iter().map(|((u, os), why)| obj(vec![("dir", s(&u.dir)), ("unit", s(&u.section)), ("os", s(os.as_str())), ("why", s(why))])).collect();
    Ok(obj(vec![("pair", s(pair.short())), ("dirty", Value::Arr(rows))]))
}

/// Imports only the newest actual passes whose inputs still match today's work.
pub fn seed(ctx: &Ctx) -> Result<String, String> {
    let pair = super::snapshot(&ctx.repo).ok_or("no stable work tip")?;
    let tree = Tree::at(&ctx.repo, &pair)?;
    let oses: BTreeMap<String, Os> = ctx.leases.nodes().into_iter().filter_map(|n| n.caps.map(|c| (n.name, Os::of(&c.os)))).collect();
    let mut runs = ctx.store.read(|d| d.ci.runs.clone());
    runs.sort_by_key(|r| std::cmp::Reverse(r.ended_ms.max(r.started_ms)));
    let mut seen = BTreeSet::new();
    let mut updates = Updates::new();
    for run in runs {
        let old = Tree::at(&ctx.repo, &run.pair)?;
        let timings = |id: &str| run.plan_timings.iter().find(|(k, _)| k == id).map(|(_, t)| *t);
        let planned = sweep_tests(&old, &timings);
        let mut kept: Vec<(String, String)> = run.shards.iter().filter(|s| !s.kept.is_empty()).map(|s| (s.id.to_string(), s.kept.to_string())).collect();
        let batched = batch_tests(test_shards(&old, &timings), &mut kept, &mut BTreeMap::new(), &timings);
        let packages: BTreeMap<String, String> = workspace_crates(&old).into_iter().map(|k| (k.package, k.dir)).collect();
        let mut rows: BTreeMap<(Unit, Os), Vec<(&CiShard, bool)>> = BTreeMap::new();
        for st in run.shards.iter().filter(|s| s.kept.is_empty()) {
            let (units, os) = if let Some(rest) = st.id.strip_prefix("smoke:") {
                let (os, dir) = rest.split_once(':').filter(|(os, _)| Os::of(os) != Os::Any).map_or((oses.get(st.node.as_str()).copied().unwrap_or(Os::Any), rest), |(os, dir)| (Os::of(os), dir));
                (vec![(Unit::app(dir), st.state == "ok")], os)
            } else if st.id.starts_with("test:") || st.id.starts_with("wtest:") {
                let units = if test_batch(&st.id) {
                    // Kept crates changed the batches; the recorded steps must still match.
                    let Some(sh) = batched.iter().chain(&planned).find(|sh| st.id == sh.id && st.sig == sh.sig()) else { continue };
                    sh.steps.iter().enumerate().filter_map(|(k, step)| {
                        let dir = packages.get(step.last()?)?;
                        Some((Unit { dir: dir.clone(), section: "tests".into() }, unit_passed(sh, st, k)))
                    }).collect()
                } else {
                    planned.iter().find(|s| st.id == s.id).map(units_of).unwrap_or_else(|| {
                        st.id.split(':').nth(1).and_then(|p| packages.get(p)).map(|d| vec![Unit { dir: d.clone(), section: "tests".into() }]).unwrap_or_default()
                    }).into_iter().map(|u| (u, st.state == "ok")).collect()
                };
                (units, if st.id.starts_with("wtest:") { Os::Windows } else { oses.get(st.node.as_str()).copied().unwrap_or(Os::Linux) })
            } else { continue };
            if os == Os::Any { continue; }
            for (unit, ok) in units {
                rows.entry((unit, os)).or_default().push((st, ok));
            }
        }
        let units: Vec<Unit> = rows.keys().filter(|(u, _)| tree.has(&join(&u.dir, "Cargo.toml"))).map(|(u, _)| u.clone()).collect();
        if units.is_empty() { continue; }
        let before = match std::fs::read_to_string(ctx.logs("ci").join(run.id.as_str()).join("Cargo.lock")) {
            Ok(lock) => Digests::with_lock(&old, &units, lock)?,
            Err(_) => Digests::at(&ctx.repo, &old, &units)?,
        };
        let now = Digests::at(&ctx.repo, &tree, &units)?;
        for ((unit, os), states) in rows {
            if !units.contains(&unit) || states.iter().any(|(_, ok)| !ok) { continue; }
            let whole_crate = states.iter().any(|(st, _)| test_batch(&st.id)) || packages.iter().find(|(_, dir)| *dir == &unit.dir).is_some_and(|(pkg, _)| states.iter().any(|(st, _)| st.id == format!("test:{pkg}") || st.id == format!("wtest:{pkg}")));
            if unit.section == "tests" && !whole_crate && planned.iter().filter(|s| s.os == os && units_of(s).contains(&unit)).any(|s| !states.iter().any(|(st, _)| st.id == s.id)) { continue; }
            if !seen.insert((unit.clone(), os)) { continue; }
            if before.of(&unit, os) == now.of(&unit, os) {
                updates.insert((unit.clone(), os), Proof { digest: now.of(&unit, os).into(), pair: run.pair.clone(), capture: String::new(), date: date(run.ended_ms.max(run.started_ms)) });
            }
        }
    }
    commit_proofs(ctx, &pair, &updates)
}

// ---------------------------------------------------------------- service and CLI

pub const HELP: &str = "makepad ci:
  status [--json]                        checkout proofs, gate run, then the active sweep
  run                                   run this checkout's dirty units over the master's pool
  seed                                  seed committed proofs from the master's passing runs
  sweep [<work> <main>]                  start a background sweep alongside the gate
  plan [<work> <main>] [--sweep]         show shards, boxes and estimates
  stop [--sweep]                         stop the gate (or sweep); running shards finish
  judge <dir>...                         judge each saved grab NN.png there again against its NN.txt";

static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SWEEP_STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Gate runs share a slot; the background sweep owns an independent slot.
static GATE: Mutex<()> = Mutex::new(());
static SWEEP: Mutex<()> = Mutex::new(());

fn run_slot(sweep: bool) -> &'static Mutex<()> {
    if sweep { &SWEEP } else { &GATE }
}

fn run_stop(sweep: bool) -> &'static std::sync::atomic::AtomicBool {
    if sweep { &SWEEP_STOP } else { &STOP }
}

fn run_status(ci: &Ci, work: Option<&str>) -> Value {
    let matches = |r: &&CiRun| work.is_none_or(|w| r.pair.work == w);
    let gate = ci.run.iter().chain(ci.runs.iter().rev().filter(|r| !r.sweep)).find(matches);
    let mut fields = match gate.map(crate::state::ci_run_value) {
        Some(Value::Obj(fields)) => fields,
        _ => vec![("note".into(), s("no CI run yet"))],
    };
    if let Some(run) = ci.sweep_run.as_ref().filter(matches) {
        fields.push(("sweep_run".into(), crate::state::ci_run_value(run)));
    }
    Value::Obj(fields)
}

fn pair_of(ctx: &Ctx, w: &[&str]) -> Result<Pair, String> {
    match w {
        [work, main, ..] if !work.starts_with('-') => {
            let p = Pair::new(&super::git(&ctx.repo, &["rev-parse", work])?, &super::git(&ctx.commercial(), &["rev-parse", main])?);
            p.valid().then_some(p).ok_or_else(|| "not a commit pair".to_string())
        }
        _ => super::snapshot(&ctx.repo).ok_or_else(|| "no landed pair now (a landing moves the tips)".to_string()),
    }
}

pub fn serve(ctx: &Arc<Ctx>, line: &str) -> Result<String, String> {
    if let Some(json) = line.strip_prefix("ci run ").filter(|s| s.trim_start().starts_with('{')) {
        let v = makepad_strict_json::parse(json.as_bytes()).map_err(|_| "ci run: bad request")?;
        let get = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("");
        let root = std::path::PathBuf::from(get("root"));
        if !root.is_absolute() || !root.join(".git").exists() { return Err("ci run: no calling checkout".into()); }
        let pair = Pair::new(get("work"), get("main"));
        if head_pair(&root)? != pair { return Err("ci run: the calling checkout moved".into()); }
        // Validate locally before accepting; a missing lock is incomplete evidence.
        status(&root)?;
        let c = calling_ctx(ctx, root);
        // The service owns this request until the gate ends, including proof write-back.
        let (verdict, legs) = gate_for(&c, &pair, true, false, true);
        let word = match verdict { Verdict::Ok => "ok", Verdict::Fail => "fail", Verdict::Incomplete => "incomplete" };
        return Ok(obj(vec![("verdict", s(word)), ("pair", s(pair.short())), ("shards", Value::Int(legs.len() as i64))]).to_json());
    }
    let w: Vec<&str> = line.split_whitespace().skip(1).collect();
    match w.first().copied() {
        None | Some("status") => Ok(ctx.store.read(|d| run_status(&d.ci, w.get(1).copied()).to_json())),
        Some("seed") => seed(ctx).map(|message| obj(vec![("seed", s(message))]).to_json()),
        Some("plan") => {
            let sweep = w.contains(&"--sweep");
            let rest: Vec<&str> = w[1..].iter().copied().filter(|x| *x != "--sweep").collect();
            let pair = pair_of(ctx, &rest)?;
            let tree = Tree::at(&ctx.repo, &pair)?;
            let rotation = ctx.store.read(|d| d.ci.rotation + 1);
            let arm = arm_decision(ctx, &pair);
            let mut shards = ctx.store.read(|d| {
                let mut shards = if sweep { sweep_plan(&tree, &|s| d.ci.timing(s), rotation) } else { plan(&tree, &|s| d.ci.timing(s), rotation) };
                if !sweep && arm.full {
                    shards.extend(sweep_plan(&tree, &|s| d.ci.timing(s), rotation).into_iter().filter(|s| s.id.starts_with("mjit:")));
                }
                if !sweep {
                    shards.extend(live_replays(&tree, &|s| d.ci.timing(s), rotation));
                }
                shards
            });
            let skipped = arm_plan(&tree, &mut shards, &arm);
            let bs = boxes(ctx);
            let rows: Vec<Value> = shards
                .iter()
                .map(|sh| {
                    let fits: Vec<Value> = bs.iter().filter(|b| b.fits(sh)).map(|b| s(&b.node)).collect();
                    obj(vec![("id", s(&sh.id)), ("os", s(sh.os.as_str())), ("gui", Value::Bool(sh.gui)), ("est", Value::F64(sh.est)), ("steps", Value::Int(sh.steps.len() as i64)), ("boxes", Value::Arr(fits))])
                })
                .collect();
            Ok(obj(vec![("pair", s(pair.short())), ("arm64", s(&arm.summary)), ("classified", Value::Arr(skipped.iter().map(|sh| s(&sh.id)).collect())), ("shards", Value::Arr(rows))]).to_json())
        }
        Some("run") => Err("ci run needs the calling checkout (use makepad ci run)".into()),
        Some("judge") => judge_saved(&ctx.repo, &w[1..]),
        Some("sweep") => {
            let rest: Vec<&str> = w[1..].iter().copied().filter(|x| *x != "--dry").collect();
            let pair = pair_of(ctx, &rest)?;
            let c = ctx.clone();
            let p = pair.clone();
            let (held, slot) = std::sync::mpsc::channel();
            let _ = std::thread::Builder::new().name("devhub-ci-sweep".into()).spawn(move || {
                // a sweep goes before own-units tests: they stop (what runs finishes) and it starts
                let own_going = c.store.read(|d| d.ci.sweep_run.as_ref().is_some_and(|r| r.own_tests));
                let one = if own_going {
                    OWN_TESTS.lock().unwrap_or_else(|e| e.into_inner()).tip = None;
                    SWEEP_STOP.store(true, std::sync::atomic::Ordering::SeqCst);
                    SWEEP.lock().unwrap_or_else(|e| e.into_inner())
                } else {
                    match SWEEP.try_lock() {
                        Ok(one) => one,
                        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                        Err(std::sync::TryLockError::WouldBlock) => { let _ = held.send(false); return; }
                    }
                };
                SWEEP_STOP.store(false, std::sync::atomic::Ordering::SeqCst);
                let _ = held.send(true);
                let _ = gate_held(one, &c, &p, true, true, false, false, None);
            }).map_err(|e| format!("sweep: {e}"))?;
            if !slot.recv().map_err(|e| format!("sweep: {e}"))? {
                return Err("a sweep is going (makepad ci stop --sweep)".into());
            }
            Ok(obj(vec![("started", s(pair.short())), ("dry", Value::Bool(true)), ("sweep", Value::Bool(true))]).to_json())
        }
        Some("stop") => {
            if w[1..].iter().any(|w| *w != "--sweep") { return Err("ci stop [--sweep]".into()); }
            let sweep = w.contains(&"--sweep");
            run_stop(sweep).store(true, std::sync::atomic::Ordering::SeqCst);
            ctx.store.update(|d| if let Some(r) = d.ci.slot_mut(sweep) { r.stopping = true; })?;
            Ok(obj(vec![("stopping", Value::Bool(run_slot(sweep).try_lock().is_err()))]).to_json())
        }
        Some(x) => Err(format!("ci: unknown word {x} (ci status | run | seed | sweep | plan | stop | judge)")),
    }
}

/// The run as lines: verdict, wall, critical path, boxes, then the shards not ok.
pub fn render(v: &Value) -> String {
    let t = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let sweep = v.get("sweep_run").map(render).unwrap_or_default();
    if let Some(n) = v.get("note").and_then(|x| x.as_str()) {
        return format!("{n}\n{sweep}");
    }
    let num = |x: &Value, k: &str| x.get(k).and_then(|y| y.as_u64()).unwrap_or(0);
    let shards = v.get("shards").and_then(|x| x.as_arr()).unwrap_or(&[]);
    let count = |st: &str| shards.iter().filter(|x| x.get("state").and_then(|y| y.as_str()) == Some(st)).count();
    let (start, end) = (num(v, "started_ms"), num(v, "ended_ms"));
    let wall = if end > 0 { format!("{:.0} s", (end - start) as f64 / 1000.0) } else { format!("{} running", super::age(start)) };
    let pair_of = |p: &Value| crate::state::Pair::new(p.get("work").and_then(|x| x.as_str()).unwrap_or(""), p.get("main").and_then(|x| x.as_str()).unwrap_or(""));
    let run_pair = v.get("pair").map(pair_of).unwrap_or_default();
    let mut pair = run_pair.short();
    // a sweep's legs follow the rolling runs ([`sweep_leg`]): the newest pair one ran
    let legs = shards.iter().filter_map(|x| Some((num(x, "granted_ms"), pair_of(x.get("at")?)))).filter(|(_, at)| !at.work.is_empty() && *at != run_pair).max_by_key(|(granted, _)| *granted);
    if let Some((_, at)) = legs {
        pair = format!("{pair} (legs up to {})", at.short());
    }
    // (only a run that ended has any)
    let not_run = match count(crate::state::NOT_RUN) { 0 => String::new(), n => format!(", {n} not run") };
    let no_verdict = match count(NO_VERDICT) { 0 => String::new(), n => format!(", {n} no verdict") };
    let mut out = if v.get("sweep").and_then(Value::as_bool) == Some(true) {
        let word = if v.get("own_tests").and_then(Value::as_bool) == Some(true) { "own tests" } else { "sweep" };
        format!("{word} {} {pair}: {} of {} shards ok, {} fail, {} running, {} waiting, {} incomplete{not_run}{no_verdict}, wall {wall}\n", t("id"), count("ok"), shards.len(), count("fail"), count("run"), count("wait"), count("incomplete"))
    } else {
        format!(
            "ci {} {pair}: {} ({} shards: {} ok, {} fail, {} running, {} waiting, {} incomplete{not_run}{no_verdict}), wall {wall}\n",
            t("id"),
            t("verdict"),
            shards.len(),
            count("ok"),
            count("fail"),
            count("run"),
            count("wait"),
            count("incomplete")
        )
    };
    // what waits, by kind (`test`, `wtest`, `smoke`, ...): the list below leaves those out
    let mut waits: BTreeMap<&str, usize> = BTreeMap::new();
    for x in shards.iter().filter(|x| x.get("state").and_then(|y| y.as_str()) == Some("wait")) {
        *waits.entry(x.get("id").and_then(|y| y.as_str()).unwrap_or("").split(':').next().unwrap_or("")).or_default() += 1;
    }
    if !waits.is_empty() {
        let mut by: Vec<(&str, usize)> = waits.into_iter().collect();
        by.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        out.push_str(&format!("  waiting: {}\n", by.iter().map(|(k, n)| format!("{n} {k}")).collect::<Vec<_>>().join(", ")));
    }
    if !t("critical").is_empty() {
        out.push_str(&format!("critical path: {}\n", t("critical")));
    }
    if !t("fleet").is_empty() {
        out.push_str(&format!("fleet: {}\n", t("fleet")));
    }
    for b in v.get("boxes").and_then(|x| x.as_arr()).unwrap_or(&[]) {
        out.push_str(&format!("  box {}\n", b.as_str().unwrap_or("")));
    }
    for (i, l) in v.get("slow").and_then(|x| x.as_arr()).unwrap_or(&[]).iter().enumerate() {
        out.push_str(&format!("{} {}\n", if i == 0 { "slowest:" } else { "        " }, l.as_str().unwrap_or("")));
    }
    let waits_for_a_box = |x: &Value| x.get("summary").and_then(|y| y.as_str()).is_some_and(|y| y.starts_with("waits for a box") || y.starts_with(QUEUED));
    let one_box = |x: &Value| x.get("state").and_then(|y| y.as_str()) == Some("ok") && x.get("failed_on").and_then(|y| y.as_str()).is_some_and(|y| !y.is_empty()) && x.get("kept").and_then(|y| y.as_str()).is_some_and(str::is_empty);
    for sh in shards.iter().filter(|x| one_box(x) || waits_for_a_box(x) || !matches!(x.get("state").and_then(|y| y.as_str()), Some("ok") | Some("wait"))) {
        let g = |k: &str| sh.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        out.push_str(&format!("  {:10} {:40} {:8} {}\n", g("state"), g("id"), g("node"), g("summary")));
        for e in sh.get("errors").and_then(|x| x.as_arr()).unwrap_or(&[]).iter().take(6) {
            out.push_str(&format!("      {}\n", e.as_str().unwrap_or("")));
        }
    }
    out.push_str(&sweep);
    out
}

/// Decode the master's reply for run commands and the live part of local status.
fn ask_ci(c: &makepad_remote::link::Client, line: &str) -> Result<Value, String> {
    let lines = crate::cli::ask(c, None, "ci", line)?;
    let first = lines.first().ok_or("ci: no answer")?;
    let v = makepad_strict_json::parse_depth(first.as_bytes(), 16).map_err(|_| "ci: bad answer".to_string())?;
    match v.get("err").and_then(Value::as_str) {
        Some(e) => Err(e.to_string()),
        None => Ok(v),
    }
}

/// `makepad ci ...` (the binary receives `ci` as its first word).
pub fn cli(args: &[&str]) -> Option<i32> {
    if args.first() != Some(&"ci") {
        return None;
    }
    let rest: Vec<&str> = args[1..].to_vec();
    let json = rest.contains(&"--json");
    let words: Vec<&str> = rest.into_iter().filter(|a| *a != "--json").collect();
    let checkout = || -> Result<std::path::PathBuf, String> {
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let root = cwd.ancestors().find(|p| p.join("libs/devhub/Cargo.toml").is_file()).ok_or("no Makepad checkout here")?;
        root.canonicalize().map_err(|e| e.to_string())
    };
    if words.is_empty() || words.as_slice() == ["status"] {
        return Some(match checkout().and_then(|root| status(&root)) {
            Ok(mut v) => {
                if let Ok(c) = crate::cli::control() {
                    if crate::cli::has(&c, "ci") {
                        match ask_ci(&c, "ci status") {
                            Ok(runs) => if let Value::Obj(fields) = &mut v { fields.push(("ci".into(), runs)); },
                            Err(e) => { eprintln!("makepad ci: {e}"); return Some(1); }
                        }
                    }
                }
                if json { println!("{}", v.to_json()); } else {
                    let rows = v.get("dirty").and_then(Value::as_arr).unwrap_or(&[]);
                    for row in rows {
                        let get = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
                        println!("{} {}.{}: {}", get("dir"), get("unit"), get("os"), get("why"));
                    }
                    if rows.is_empty() { println!("CI proofs match this checkout"); }
                    if let Some(runs) = v.get("ci") { print!("{}", render(runs)); }
                }
                0
            }
            Err(e) => { eprintln!("makepad ci: {e}"); 1 }
        });
    }
    let c = match crate::cli::control() {
        Ok(c) if crate::cli::has(&c, "ci") => c,
        _ => {
            eprintln!("makepad ci: no reachable devhub master with ci");
            return Some(2);
        }
    };
    let line = if words.first() == Some(&"run") {
        if words.len() != 1 { eprintln!("use makepad ci run in the checkout to test"); return Some(2); }
        match checkout().and_then(|root| head_pair(&root).map(|pair| (root, pair))) {
            Ok((root, pair)) => format!("ci run {}", obj(vec![("root", s(root.to_string_lossy())), ("work", s(pair.work)), ("main", s(pair.main))]).to_json()),
            Err(e) => { eprintln!("makepad ci: {e}"); return Some(1); }
        }
    } else { format!("ci {}", words.join(" ")) };
    Some(match ask_ci(&c, &line) {
        Ok(v) => {
            if json || words.first().is_some_and(|w| *w != "status") {
                println!("{}", v.to_json());
            } else {
                print!("{}", render(&v));
            }
            if v.get("verdict").and_then(Value::as_str).is_some_and(|s| s != "ok") { 1 } else { 0 }
        }
        Err(e) => {
            eprintln!("makepad ci: {e}");
            1
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_package_declares_its_campaigns() {
        let manifest = r#"[package]
name = "demo"
[package.metadata.makepad.fuzz]
"test:images" = { targets = ["jpeg", "png"], arches = ["aarch64", "x86_64"] }
lib = { targets = ["tlv", "route"], minutes = 5, ram-gb = 12 }
"test:empty" = { minutes = 7 }
"test:zero" = { targets = ["unused"], minutes = 0 }
"test:none" = { targets = ["unused"], ram-gb = 0 }
"test:malformed" = false
"#;
        let tree = Tree::mem(vec![("Cargo.toml", manifest)]);
        let fuzz = krate(&tree, "Cargo.toml").unwrap().fuzz;
        assert_eq!(fuzz.len(), 2, "only declarations with targets and valid minutes and memory survive");
        let pictures = &fuzz["test:images"];
        assert_eq!(pictures.targets, ["jpeg", "png"]);
        assert_eq!(pictures.arches, ["aarch64", "x86_64"]);
        assert_eq!(pictures.minutes, 30, "omitting minutes selects the default");
        assert_eq!(fuzz["lib"].targets, ["tlv", "route"]);
        assert_eq!(fuzz["lib"].minutes, 5);
        assert_eq!((pictures.ram_gb, fuzz["lib"].ram_gb), (None, Some(12)));
        assert!(fuzz["lib"].arches.is_empty(), "an unrestricted declaration has no architecture list");
    }

    #[test]
    fn the_preflight_asks_under_the_class_its_receipt_records() {
        let command = jit(&["--version"]);
        let mut req = crate::lease::sched::Req::new(LANE, Kind::Ci);
        configure_preflight(&mut req, &command);
        assert_eq!(req.class, crate::lease::run_class(LANE, Kind::Ci, &command), "the preflight names its run's class before it queues");
    }

    /// A reply that leaves a question unanswered, or a grab the judge could not judge, is no
    /// verdict: the judge's fault, never the app's. A question answered otherwise than expected
    /// fails the app, whatever else the judge missed.
    #[test]
    fn a_judge_reply_that_leaves_a_question_unanswered_is_no_verdict() {
        let dir = std::env::temp_dir().join(format!("devhub-ci-judged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("shard.log");
        std::fs::write(&log, "").unwrap();
        let grab = |n: u32| DeferredGrab { step: format!("apps/x / grab {n}"), image: dir.join(format!("{n}.png")), prompt_path: dir.join(format!("{n}.txt")) };
        let line = |n: u32, yes: bool, parse_error: bool, why: &str| parse_judge_line(&format!(r#"{{"image":"{}","yes":{yes},"raw":"1: NO - grey","seconds":1,"hub":"box-a","parse_error":{parse_error},"why":"{why}"}}"#, dir.join(format!("{n}.png")).display())).unwrap();
        let unanswered = || line(1, false, true, "question 3 unanswered (YES or NO)");
        match grabs_judged(&[grab(1)], vec![unanswered()], &log) {
            Judged::NoVerdict(why) => assert!(why.starts_with("apps/x / grab 1: vision parse failed: question 3 unanswered"), "{why}"),
            _ => panic!("an unanswered question is no verdict"),
        }
        let unjudged = parse_judge_line(&format!(r#"{{"image":"{}","err":"the hub dropped the call"}}"#, dir.join("2.png").display())).unwrap();
        assert!(matches!(grabs_judged(&[grab(2)], vec![unjudged], &log), Judged::NoVerdict(why) if why == "apps/x / grab 2: the hub dropped the call"));
        match grabs_judged(&[grab(1), grab(2)], vec![unanswered(), line(2, false, false, "toolbar missing")], &log) {
            Judged::Miss(why) => assert_eq!(why, "apps/x / grab 2: toolbar missing"),
            _ => panic!("a miss fails the app"),
        }
        assert!(matches!(grabs_judged(&[grab(1), grab(2)], vec![line(1, true, false, ""), line(2, true, false, "")], &log), Judged::Pass(2)));
        let said = std::fs::read_to_string(&log).unwrap();
        assert!(said.contains("CI-JUDGE apps/x / grab 1 on box-a in 1.0 s") && said.ends_with("judged on the master: 2 grabs\n"), "{said}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn judge_lines_keep_verdicts_and_report_errors() {
        let pass = r#"{"image":"01.png","yes":true,"raw":"1: YES - a toolbar","seconds":1.5,"hub":"box-a","parse_error":false,"why":""}"#;
        let v = parse_judge_line(pass).unwrap();
        assert_eq!(v.image, Path::new("01.png"));
        assert!(v.yes && !v.parse_error && v.err.is_none());
        assert_eq!((v.raw.as_str(), v.secs, v.hub.as_str(), v.why.as_str()), ("1: YES - a toolbar", 1.5, "box-a", ""));
        assert_eq!(v.json, pass, "evidence keeps the complete printed line");
        let fail = r#"{"image":"02.png","yes":false,"raw":"1: NO - blank","seconds":2,"hub":"box-a","parse_error":false,"why":"toolbar missing"}"#;
        let v = parse_judge_line(fail).unwrap();
        assert!(!v.yes && !v.parse_error && v.err.is_none());
        assert_eq!(v.secs, 2.0);
        assert_eq!(failure(&v), "toolbar missing");
        let v = parse_judge_line(&fail.replace("toolbar missing", "unanswered").replace("\"parse_error\":false", "\"parse_error\":true")).unwrap();
        assert_eq!(failure(&v), "vision parse failed: unanswered; the reply:\n1: NO - blank");
        let v = parse_judge_line(r#"{"image":"03.png","err":"prompt unreadable"}"#).unwrap();
        assert_eq!(v.image, Path::new("03.png"));
        assert_eq!(v.err.as_deref(), Some("prompt unreadable"));
        assert_eq!(parse_judge_line(r#"{"unreachable":"no AI fleet"}"#).unwrap_err(), "no AI fleet");
        assert!(parse_judge_line(r#"{"image":"01.png","yes":true}"#).is_err(), "incomplete verdicts cannot pass");
        assert!(parse_judge_line("not JSON").is_err());
    }

    /// A unit's digests on this checkout's last three tips are what they were before each source
    /// was read once for all of its crate's documents, from repositories found once, and its
    /// input hashed once for every OS: each document's sources read again from the repository
    /// found again for each blob, the input and its OS line hashed whole by another SHA-256 (the
    /// network crate's). A digest that changed would prove a unit on sources it never ran (11-06).
    /// Unix only: a tree with no lock gets one in a farm of symlinks, and one run hashes every
    /// OS's digest, so a Windows host would only repeat it.
    #[cfg(unix)]
    #[test]
    fn digests_of_real_tips_are_as_before() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
        let com = repo.join(COMMERCIAL);
        let main = if com.join(".git").exists() { crate::gitread::rev(&com, "HEAD").unwrap() } else { String::new() };
        let tips = crate::gitread::with(&repo, |p, r| {
            let mut tip = crate::gitread::resolve(p, r, "HEAD").unwrap();
            let mut tips = vec![tip];
            while tips.len() < 3 {
                tip = r.read_commit(&tip).unwrap().first_parent().unwrap();
                tips.push(tip);
            }
            tips.into_iter().map(|t| t.to_hex()).collect::<Vec<_>>()
        }).unwrap();
        // the checkout's lock, as CI's `Digests::at` reads it: untracked, written by cargo, so a
        // tree no cargo ran in yet has none (a JIT run's in the lane's tree, 11-07). One there is
        // read as it is; with none, cargo writes the one any build here would in a temp dir that
        // links the checkout's top-level entries: the checkout is never written (the test rewrote
        // the checkout's lock under its builds, and wrote one into a tree that had none). Another
        // test's cargo may write the checkout's lock meanwhile (the roll's `cargo tree` in
        // `devhub_rolls_for_its_own_graph_and_not_its_panels`): the farm never links it, and the
        // proof is the farm's own lock, not the checkout's state (that race failed this, 11-22)
        let lock = match std::fs::read_to_string(repo.join("Cargo.lock")) {
            Ok(lock) => lock,
            Err(_) => {
                let copy = std::env::temp_dir().join(format!("devhub-digests-lock-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&copy);
                std::fs::create_dir_all(&copy).unwrap();
                for name in std::fs::read_dir(&repo).unwrap().map(|e| e.unwrap().file_name()).filter(|n| n != ".git" && n != "target" && n != "Cargo.lock") {
                    std::os::unix::fs::symlink(repo.join(&name), copy.join(&name)).unwrap();
                }
                let made = std::process::Command::new(crate::orch::roll::cargo_bin()).current_dir(&copy).args(["metadata", "--offline", "--format-version", "1"]).stdout(std::process::Stdio::null()).output().unwrap();
                let said = String::from_utf8_lossy(&made.stderr);
                assert!(made.status.success(), "cargo metadata: {said}");
                let own = std::fs::symlink_metadata(copy.join("Cargo.lock")).is_ok_and(|m| m.file_type().is_file());
                assert!(own, "cargo wrote no lock of its own in the farm (the checkout's, through a link?); cargo said: {said}");
                let lock = std::fs::read_to_string(copy.join("Cargo.lock")).unwrap();
                // (the links go, never what they link to)
                std::fs::remove_dir_all(&copy).unwrap();
                lock
            }
        };
        let oses = [Os::Linux, Os::Macos, Os::Windows];
        let texts: Mutex<HashMap<String, Option<String>>> = Mutex::new(HashMap::new());
        let read_per_blob = |tree: &Tree, krate: &str, files: &[&str]| -> BTreeSet<String> {
            let prefix = if krate.is_empty() { String::new() } else { format!("{krate}/") };
            files.iter().filter(|file| tree.blobs.range(prefix.clone()..).take_while(|(p, _)| p.starts_with(&prefix)).filter(|(p, _)| p.ends_with(".rs")).any(|(path, oid)| {
                let dir = if path.starts_with(&format!("{COMMERCIAL}/")) { &com } else { &repo };
                let text = texts.lock().unwrap().entry(oid.clone()).or_insert_with(|| crate::gitread::blob(dir, oid).ok().map(|b| String::from_utf8_lossy(&b).into_owned())).clone();
                text.is_some_and(|t| makepad_ci_merge::names(&t, file))
            })).map(|f| f.to_string()).collect()
        };
        let hashed_whole = |input: &str| oses.map(|os| hex_digest(format!("{input}platform={}\n", os.as_str()).as_bytes()));
        for tip in &tips {
            let tree = Tree::at(&repo, &Pair::new(tip, &main)).unwrap();
            // devhub's tests, two examples, one commercial app: the apps with the JIT's crates
            let crates = |under: &str| tree.files.iter().filter_map(|f| f.strip_prefix(under)?.strip_suffix("/Cargo.toml").filter(|d| !d.contains('/')).map(|d| format!("{under}{d}"))).collect::<Vec<_>>();
            let mut units = vec![Unit { dir: "libs/devhub".into(), section: "tests".into() }];
            units.extend(crates("examples/").into_iter().take(2).chain(crates(&format!("{COMMERCIAL}/")).into_iter().take(1)).map(|dir| Unit { dir, section: "app".into() }));
            assert!(units.len() >= 3, "{tip}: {units:?}");
            let now = Digests::with_lock(&tree, &units, lock.clone()).unwrap();
            let before = Digests::with_lock_by(&tree, &units, lock.clone(), &read_per_blob, &hashed_whole, false).unwrap();
            for unit in &units {
                for os in oses {
                    assert!(!now.of(unit, os).is_empty(), "{tip} {unit:?} {os:?}");
                    assert_eq!(now.of(unit, os), before.of(unit, os), "{tip} {unit:?} {os:?}");
                }
            }
        }
    }

    /// A smoke shard red in the verifier's last run of it runs there again ([`select`]); a pass
    /// there since answers it, another OS's pass does not, and a lane's or a CLI run's are other
    /// code. Linux reds of two apps stayed STILL FAILING once their next runs rotated to macOS and
    /// Windows and passed there (11-18).
    #[test]
    fn a_smoke_red_on_an_os_runs_there_again_until_it_passes_there() {
        let run = |shards: &[(&str, &str)], checkout: &str, dry: bool| CiRun {
            checkout: checkout.into(), dry,
            shards: shards.iter().map(|(id, state)| CiShard { id: (*id).into(), state: (*state).into(), ..Default::default() }).collect(),
            ..Default::default()
        };
        let runs = vec![
            run(&[("smoke:linux:apps/pdf", "fail"), ("smoke:linux:apps/fab", "fail"), ("smoke:linux:apps/wm", "fail"), ("live:kinds", "fail")], "", false),
            run(&[("smoke:macos:apps/pdf", "ok"), ("smoke:linux:apps/fab", "ok"), ("smoke:linux:apps/wm", "incomplete")], "", false),
            run(&[("smoke:linux:apps/pdf", "ok"), ("smoke:windows:apps/term", "fail")], "", true),
            run(&[("smoke:linux:apps/pdf", "ok")], "/a/lane", false),
        ];
        let want: BTreeSet<String> = ["smoke:linux:apps/pdf", "smoke:linux:apps/wm"].into_iter().map(String::from).collect();
        assert_eq!(red_smokes(&runs), want, "a pass on macOS, a CLI run's or a lane's answers no Linux red; an incomplete run is no verdict");
    }

    #[test]
    fn gate_and_sweep_publish_and_resume_independently() {
        let run = |id: &str, sweep| CiRun {
            id: id.into(), pair: Pair::new(&"a".repeat(40), ""), dry: true, sweep,
            lock_digest: format!("lock-{id}").into(), rotation: if sweep { 2 } else { 1 },
            plan_timings: vec![(id.into(), if sweep { 90.0 } else { 10.0 })].into(),
            shards: vec![CiShard { id: id.into(), state: "run".into(), lease: format!("lease-{id}").into(), step: 2, run_n: 3, steps_ok: vec![0], ..Default::default() }].into(),
            ..Default::default()
        };
        let doc = crate::state::Doc { ci: Ci { run: Some(run("gate", false)), sweep_run: Some(run("sweep", true)), ..Default::default() }, ..Default::default() };
        let mut ci = crate::state::Doc::parse(&doc.to_value().to_json()).unwrap().ci;
        assert_eq!(ci, doc.ci);
        for sweep in [false, true] {
            let r = doc.ci.slot(sweep).as_ref().unwrap();
            let going = resume_run(&mut ci, &r.pair, r.dry, sweep, false, &r.lock_digest, &r.checkout);
            assert_eq!(going.as_ref(), Some(r));
            assert_eq!(ci, doc.ci);
        }
        let mut pool = Pool {
            rests: Vec::new(),
            tools: Vec::new(), proofs_collected: false, shards: Vec::new(), state: vec![CiShard { id: "gate".into(), state: "ok".into(), ..Default::default() }],
            reserved: Vec::new(), waits_turn: Vec::new(), stopped: false, prio: PRIO, urgency: Vec::new(), overdue: Vec::new(), run_id: "gate".into(), sweep: false, leg: None,
        };
        let sweep = ci.sweep_run.clone();
        publish(&mut ci, &pool);
        assert_eq!(ci.run.as_ref().unwrap().shards, pool.state);
        assert_eq!(ci.sweep_run, sweep);
        let gate = ci.run.clone();
        pool.sweep = true;
        pool.run_id = "sweep".into();
        pool.state = vec![CiShard { id: "tests".into(), state: "fail".into(), summary: "exit 1".into(), errors: vec!["tests failed".into()], ..Default::default() }];
        publish(&mut ci, &pool);
        assert_eq!(ci.sweep_run.as_ref().unwrap().shards, pool.state);
        assert_eq!(ci.run, gate);

        let shown = render(&run_status(&ci, None));
        assert!(shown.starts_with("ci gate "), "{shown}");
        assert!(shown.contains(&format!("sweep sweep {}: 0 of 1 shards ok, 1 fail", ci.sweep_run.as_ref().unwrap().pair.short())), "{shown}");
        assert!(shown.contains("tests failed"), "{shown}");

        let sweep = ci.sweep_run.as_ref().unwrap().clone();
        assert!(resume_run(&mut ci, &sweep.pair, sweep.dry, true, false, "new lock", "").is_none());
        assert_eq!(ci.run, gate);
        assert!(ci.sweep_run.is_none());
        assert_eq!(ci.runs.last().unwrap().id, "sweep");
        assert!(ci.runs.last().unwrap().sweep);
        ci.sweep_run = Some(run("next-sweep", true));
        let next = ci.sweep_run.clone();
        pool.state[0].state = "ok".into();
        publish(&mut ci, &pool);
        assert_eq!(ci.runs.last().unwrap().shards, pool.state);
        assert_eq!(ci.sweep_run, next);
        assert_eq!(ci.run, gate);
        pool.run_id = "gate".into();
        publish(&mut ci, &pool);
        assert_eq!(ci.run, gate);
        assert_eq!(ci.sweep_run, next);
    }

    #[test]
    fn gate_and_sweep_have_separate_slots_and_stops() {
        let gate = run_slot(false).try_lock().unwrap();
        let sweep = run_slot(true).try_lock().unwrap();
        assert!(run_slot(false).try_lock().is_err());
        assert!(run_slot(true).try_lock().is_err());
        run_stop(false).store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!run_stop(true).load(std::sync::atomic::Ordering::SeqCst));
        run_stop(false).store(false, std::sync::atomic::Ordering::SeqCst);
        run_stop(true).store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!run_stop(false).load(std::sync::atomic::Ordering::SeqCst));
        run_stop(true).store(false, std::sync::atomic::Ordering::SeqCst);
        drop(gate);
        assert!(run_slot(false).try_lock().is_ok());
        assert!(run_slot(true).try_lock().is_err());
        drop(sweep);
    }

    /// Land checks include dependent builds and terminal tests, within the root workspace (11-15).
    #[test]
    fn changes_reach_member_builds_and_terminal_tests() {
        let t = Tree::mem(vec![
            ("Cargo.toml", r#"
[workspace]
members = ["crates/*", "crates/shared/inner", "apps/commercial/*"]
exclude = ["crates/excluded"]
[workspace.dependencies]
shared = { package = "makepad-shared", path = "crates/./shared/" }
"#),
            ("crates/leaf/Cargo.toml", "[package]\nname = \"leaf\"\n"),
            ("crates/shared/Cargo.toml", "[package]\nname = \"makepad-shared\"\n"),
            ("crates/shared/inner/Cargo.toml", "[package]\nname = \"inner\"\n"),
            ("crates/normal/Cargo.toml", "[package]\nname = \"normal\"\n[dependencies]\nshared = { workspace = true }\n"),
            ("crates/renamed/Cargo.toml", "[package]\nname = \"renamed\"\n[dependencies.alias]\npackage = \"makepad-shared\"\npath = \"../shared\"\n"),
            ("crates/build-user/Cargo.toml", "[package]\nname = \"build-user\"\n[build-dependencies]\nshared = { package = \"makepad-shared\", path = \"../shared\" }\n"),
            ("crates/transitive/Cargo.toml", "[package]\nname = \"transitive\"\n[dependencies]\nnormal = { path = \"../normal\" }\n[build-dependencies]\nrenamed = { path = \"../renamed\" }\n"),
            ("crates/build-transitive/Cargo.toml", "[package]\nname = \"build-transitive\"\n[dependencies]\nbuild-user = { path = \"../build-user\" }\n"),
            ("crates/dev-user/Cargo.toml", "[package]\nname = \"dev-user\"\n[dev-dependencies]\nshared = { package = \"makepad-shared\", path = \"../shared\" }\n"),
            ("crates/dev-client/Cargo.toml", "[package]\nname = \"dev-client\"\n[dependencies]\ndev-user = { path = \"../dev-user\" }\n"),
            ("crates/dev-chain/Cargo.toml", "[package]\nname = \"dev-chain\"\n[dev-dependencies]\ndev-user = { path = \"../dev-user\" }\n"),
            ("crates/transitive-dev/Cargo.toml", "[package]\nname = \"transitive-dev\"\n[dev-dependencies]\ntransitive = { path = \"../transitive\" }\n"),
            ("crates/target-user/Cargo.toml", "[package]\nname = \"target-user\"\n[target.'cfg(windows)'.dependencies]\nshared = { workspace = true, optional = true }\n"),
            ("crates/target-build/Cargo.toml", "[package]\nname = \"target-build\"\n[target.'cfg(unix)'.build-dependencies.shared]\nworkspace = true\n"),
            ("crates/target-dev/Cargo.toml", "[package]\nname = \"target-dev\"\n[target.'cfg(unix)'.dev-dependencies]\nshared = { workspace = true }\n"),
            ("apps/commercial/client/Cargo.toml", "[package]\nname = \"commercial-client\"\n[dependencies]\nshared = { workspace = true }\n"),
            ("crates/shared/nonmember/Cargo.toml", "[package]\nname = \"nonmember\"\n[dependencies]\nshared = { workspace = true }\n"),
            ("crates/excluded/Cargo.toml", "[package]\nname = \"excluded\"\n[dependencies]\nshared = { workspace = true }\n"),
            ("crates/reacher/Cargo.toml", "[package]\nname = \"reacher\"\n[target.'cfg(any())'.dependencies]\nreached = { path = \"../../libs/reached\" }\n"),
            ("libs/reached/Cargo.toml", "[package]\nname = \"reached\"\n[dependencies]\nshared = { workspace = true }\n"),
        ]);
        let set = |names: &[&str]| -> BTreeSet<String> { names.iter().map(|s| s.to_string()).collect() };
        let touched = |paths: &[&str]| touched_crates(&t, &paths.iter().map(|p| p.to_string()).collect::<Vec<_>>());
        assert_eq!(reverse_closure(&t, &set(&["leaf"])), set(&["leaf"]), "a leaf with no dependents reaches only itself");
        let shared = reverse_closure(&t, &set(&["makepad-shared"]));
        assert_eq!(shared, set(&["makepad-shared", "normal", "renamed", "build-user", "transitive", "build-transitive", "dev-user", "transitive-dev", "target-user", "target-build", "target-dev", "commercial-client", "reached"]),
            "normal, build, renamed, inherited and target edges are transitive; dev users of that closure are terminal; only root members appear");
        // a `cfg(any())` edge never builds: its dependent, a members package (the commercial
        // root's), is reached by none of its crates' changes, and is the one members package
        assert!(!shared.contains("reacher"), "a cfg(any()) edge reaches nothing (11-15)");
        assert_eq!(members_packages(&t), set(&["reacher"]), "a package whose every path dependency is under cfg(any())");
        assert!(!shared.contains("dev-client") && !shared.contains("dev-chain"), "neither normal nor dev dependents of terminal dev users are expanded");
        assert!(shared.contains("commercial-client"), "a commercial member inherits makepad paths from the root workspace");
        assert!(shared.contains("reached"), "a crate cargo takes in through a member's path dependency (as the commercial crates come in) is in the workspace");
        assert_eq!(reverse_closure(&t, &set(&["nonmember", "excluded"])), BTreeSet::new(), "even wide seeds must be root members to appear in the result");
        assert_eq!(reverse_closure(&t, &BTreeSet::new()), BTreeSet::new(), "no wide crates reaches no crates");
        assert_eq!(touched(&["crates/shared/tests/own.rs"]), set(&["makepad-shared"]), "a test file touches its package");
        assert_eq!(touched(&["libs/reached/src/lib.rs"]), set(&["reached"]), "a path-reached workspace crate is touched by its text");
        assert_eq!(touched(&["crates/leaf/src/lib.rs", "crates/normal/benches/run.rs", "crates/renamed/examples/demo.rs"]), set(&["leaf", "normal", "renamed"]), "source, benches and examples touch their packages");
        assert_eq!(touched(&["crates/shared/src/lib.rs", "crates/shared/inner/src/lib.rs", "crates/shared/Cargo.toml"]), set(&["makepad-shared", "inner"]), "the closest package wins and repeated touches deduplicate");
        assert_eq!(touched(&["crates/shared/README.md", "crates/shared/nonmember/src/lib.rs", "crates/excluded/src/lib.rs", "crates/shared-extra/src/lib.rs", "docs/code.rs"]), BTreeSet::new(), "documents, non-members and paths outside a package touch nothing");
        let text = set(&["leaf", "dev-user"]);
        assert_eq!(in_set(&t, &text, &set(&["makepad-shared"])), shared.union(&text).cloned().collect::<BTreeSet<_>>(), "touched crates are unioned without expanding their own dependents");
        assert_eq!(in_set(&t, &text, &BTreeSet::new()), text, "text-only changes keep exactly their touched crates");
    }

    /// A module gated by a default feature broke a featureless dependent (11-15).
    #[test]
    fn dependents_keep_their_distinct_feature_sets() {
        let t = Tree::mem(vec![
            ("Cargo.toml", r#"
[workspace]
[workspace.dependencies]
shared = { package = "core", path = "crates/./core/", default_features = false, features = ["workspace", "shared"] }
enabled = { package = "core", path = "crates/core", default-features = false, features = ["enabled"] }
"#),
            ("crates/core/Cargo.toml", "[package]\nname = \"core\"\n[features]\ndefault = []\na = []\nb = []\nshared = []\nworkspace = []\nlocal = []\nenabled = []\nbuild = []\ntarget = []\ntarget-build = []\nsandbox = []\nmember = []\ndev-only = []\ntarget-dev = []\nversion-only = []\noutside = []\nboundary = []\nvirtual = []\n"),
            ("crates/bare/Cargo.toml", "[package]\nname = \"bare\"\n[features]\nextra = []\n"),
            ("apps/a/Cargo.toml", r#"
[package]
name = "z-last"
[dependencies]
core = { path = "../../crates/./core/", default-features = false }
extra = { package = "core", path = "../../crates/core", features = ["b", "a", "a"] }
plain = { package = "core", path = "../../crates/core" }
bare = { path = "../../crates/bare", default_features = false }
bare-extra = { package = "bare", path = "../../crates/bare", default-features = false, features = ["extra"], optional = true }
"#),
            ("apps/z/Cargo.toml", r#"
[package]
name = "a-first"
[dependencies]
renamed = { package = "core", path = "../../crates/core", default-features = false }
extra = { package = "core", path = "../../crates/core", features = ["a", "b"] }
"#),
            ("apps/inherit/Cargo.toml", r#"
[package]
name = "inherit"
[dependencies]
shared = { workspace = true, features = ["local", "workspace"] }
enabled = { workspace = true, default-features = true }
[build-dependencies]
core = { path = "../../crates/core", features = ["build"] }
[target.'cfg(unix)'.dependencies]
core = { path = "../../crates/core", default_features = false, features = ["target"] }
[target.'cfg(any())'.build-dependencies]
shared = { workspace = true, features = ["target-build"] }
[dev-dependencies]
core = { path = "../../crates/core", features = ["dev-only"] }
[target.'cfg(unix)'.dev-dependencies]
core = { path = "../../crates/core", features = ["target-dev"] }
"#),
            ("apps/ignored/Cargo.toml", r#"
[package]
name = "ignored"
[dependencies]
core = "1"
by-version = { package = "core", version = "1", default-features = false, features = ["version-only"] }
missing = { path = "../../missing", default-features = false }
outside = { package = "core", path = "../../../crates/core", features = ["outside"] }
virtual = { path = "../../virtual", default-features = false }
"#),
            ("virtual/Cargo.toml", "[dependencies]\ncore = { path = \"../crates/core\", features = [\"virtual\"] }\n"),
            ("apps/commercial/sandbox/Cargo.toml", r#"
[package]
name = "sandbox"
[workspace]
[workspace.dependencies]
shared = { package = "core", path = "../../../crates/core", default-features = false, features = ["sandbox"] }
[dependencies]
shared = { workspace = true }
"#),
            ("apps/commercial/sandbox/member/Cargo.toml", "[package]\nname = \"sandbox-member\"\n[dependencies]\nshared = { workspace = true, features = [\"member\"] }\n"),
            ("apps/isolated/Cargo.toml", "[package]\nname = \"isolated\"\n[workspace]\n[dependencies]\nshared = { workspace = true, features = [\"boundary\"] }\n"),
        ]);
        let sets = dependent_feature_sets(&t);
        let set = |default, features: &[&str]| FeatureSet { default, features: features.iter().map(|s| s.to_string()).collect() };
        let from = |package: &str, default, features: &[&str]| sets.get(package).and_then(|s| s.get(&set(default, features))).map(String::as_str);
        assert_eq!(from("core", false, &[]), Some("a-first"), "a featureless path dependency survives, with its first dependent by name, not directory");
        assert_eq!(from("core", true, &["a", "b"]), Some("a-first"), "explicit features keep defaults on and sort/deduplicate their names");
        assert_eq!(sets["core"].len(), 9, "two dependents with the same set share one entry; only non-plain build sets remain");
        assert_eq!(from("core", false, &["local", "shared", "workspace"]), Some("inherit"), "workspace paths and defaults are inherited and both feature lists are unioned");
        assert_eq!(from("core", true, &["enabled"]), Some("inherit"), "a dependent can enable inherited defaults");
        assert_eq!(from("core", true, &["build"]), Some("inherit"), "build dependencies contribute their feature sets");
        assert_eq!(from("core", false, &["target"]), Some("inherit"), "target dependencies and the default_features spelling are included");
        assert_eq!(from("core", false, &["shared", "target-build", "workspace"]), Some("inherit"), "every target's build dependencies inherit workspace features");
        assert_eq!(from("core", false, &["sandbox"]), Some("sandbox"), "a package with its own workspace is included and resolves its own paths");
        assert_eq!(from("core", false, &["member", "sandbox"]), Some("sandbox-member"), "the nearest ancestor workspace wins");
        assert_eq!(from("core", false, &["boundary", "shared", "workspace"]), None, "a workspace without the entry does not fall through to its parent workspace");
        assert_eq!(from("core", true, &["dev-only"]), None, "dev-dependencies are ignored");
        assert_eq!(from("core", true, &["target-dev"]), None, "target dev-dependencies are ignored");
        assert_eq!(from("core", false, &["version-only"]), None, "version tables without paths or workspace inheritance are ignored");
        assert!(!sets.values().flat_map(|s| s.values()).any(|p| p == "ignored"), "version strings and dependencies outside the package map are ignored");
        assert_eq!(from("core", true, &["virtual"]), None, "a manifest without a package name is not a dependent");
        assert_eq!(from("core", true, &[]), None, "the plain set is omitted even when a default entry exists but is empty");
        assert_eq!(from("bare", false, &[]), None, "without a default entry, disabling defaults is normalised away");
        assert_eq!(from("bare", true, &[]), None, "normalising defaults does not retain a plain set");
        assert_eq!(from("bare", true, &["extra"]), Some("z-last"), "normalising defaults keeps explicit features, including optional dependencies");
        assert_eq!(sets["bare"].len(), 1, "normalisation leaves only the bare package's explicit feature set");
        assert_eq!(sets.len(), 2, "only packages depended on with non-plain sets are returned");
        assert!(set(true, &[]).flags().is_empty(), "the plain set has no cargo flags");
        assert_eq!(set(true, &[]).said(), "default", "the plain set is said as default");
        assert_eq!(set(false, &[]).flags(), ["--no-default-features"], "disabling defaults is one cargo word");
        assert_eq!(set(false, &[]).said(), "--no-default-features", "a featureless build says its flag");
        assert_eq!(set(true, &["a", "b"]).flags(), ["--features", "a,b"], "feature names form one comma-separated cargo word");
        assert_eq!(set(true, &["a", "b"]).said(), "--features a,b", "explicit features with defaults say both cargo words");
        assert_eq!(set(false, &["a", "b"]).flags(), ["--no-default-features", "--features", "a,b"], "the no-default flag precedes explicit features");
        assert_eq!(set(false, &["a", "b"]).said(), "--no-default-features --features a,b", "said joins cargo words with spaces");
    }

    fn tree() -> Tree {
        Tree::mem(vec![
            ("Cargo.toml", "[workspace]\nmembers = [\"platform\", \"widgets\", \"apps/*\", \"tools/ci_leg\"]\nexclude = [\"apps/gone\"]\n"),
            ("platform/Cargo.toml", "[package]\nname = \"makepad-platform\"\n"),
            ("platform/src/lib.rs", "#[cfg(test)]\nmod tests {\n    #[test]\n    fn a() {}\n}\n"),
            ("platform/tests/remote.rs", "#[test]\n#[cfg(windows)]\nfn w() {}\n#[test]\nfn a() {}\n"),
            ("platform/tests/mac.rs", "//! Mac only\n#![cfg(target_os = \"macos\")]\n#[test]\nfn a() {}\n"),
            ("platform/tests/win.rs", "#[cfg(not(any(unix, target_os = \"linux\")))]\n#[test]\nfn a() {}\n#[test]\n#[ignore]\nfn b() {}\n"),
            ("widgets/Cargo.toml", "[package]\nname = \"makepad-widgets\"\n[[test]]\nname = \"ui\"\npath = \"t/ui.rs\"\n"),
            ("widgets/src/lib.rs", ""),
            ("tools/ci_leg/Cargo.toml", "[package]\nname = \"makepad-ci-leg\"\n[[bin]]\nname = \"ci-leg\"\npath = \"src/main.rs\"\n"),
            ("tools/ci_leg/src/main.rs", ""),
            ("apps/calc/Cargo.toml", "[package]\nname = \"makepad-app-calc\"\n"),
            ("apps/calc/src/main.rs", ""),
            ("apps/calc/src/lib.rs", ""),
            ("apps/calc/ci.splash", "ci.step(\"x\", fn(){\n    ci.check_targets({packages: [\"makepad-app-calc\"] targets: ci.host.targets})\n})\n"),
            ("apps/tool/Cargo.toml", "[package]\nname = \"makepad-app-tool\"\n"),
            ("apps/tool/src/main.rs", ""),
            ("apps/hub/Cargo.toml", "[package]\nname = \"makepad-app-hub\"\n"),
            ("apps/hub/src/main.rs", ""),
            ("apps/hub/ci.splash", "ci.check_targets({packages: [\"makepad-app-hub\"] targets: [\"aarch64-apple-darwin\", \"x86_64-unknown-linux-gnu\"]})\n"),
            ("apps/mail/Cargo.toml", "[package]\nname = \"makepad-app-mail\"\n"),
            ("apps/mail/src/main.rs", ""),
            ("apps/mail/ci.splash", "nil\n"),
            ("apps/gone/Cargo.toml", "[package]\nname = \"gone\"\n"),
            ("ci.splash", "ci.check_targets({\n    packages: [\"makepad-platform\", \"makepad-widgets\"]\n    targets: ci.host.targets\n})\n"),
            (DEFAULT_SCRIPT, "ci.check_targets({packages: [ci.target.package] targets: ci.host.targets})\n"),
            ("apps/commercial/slices.json", "{\"foo\": [\"makepad-foo\"]}"),
            (".claude/x/ci.splash", "nil"),
        ])
    }

    #[test]
    fn every_live_shard_runs_in_the_ci_run_but_the_macos_one() {
        let t = Tree::mem(vec![
            ("Cargo.toml", "[workspace]\nmembers = [\"tools/ci_leg\"]\n"),
            ("tools/ci_leg/Cargo.toml", "[package]\nname = \"makepad-ci-leg\"\n"),
            ("tools/ci_leg/src/main.rs", ""),
            ("tools/run/fixture/live_kinds.py", ""),
            ("tools/run/fixture/hot_fail.ps1", ""),
            ("tools/run/fixture/live_replay.py", ""),
            ("tools/run/tests/check_ext/Cargo.toml", ""),
            ("libs/relax/compiler/tests/allow_c_dylib/verify.py", ""),
        ]);
        // the sweep alone ran almost none of them (11-14): each is the CI run's too, but the Mac's
        let ci = live_replays(&t, &|_| None, 0);
        let sweep = sweep_plan(&t, &|_| None, 0);
        let only_sweep: Vec<&str> = sweep.iter().map(|s| s.id.as_str()).filter(|id| (id.starts_with("live:") || id.starts_with("rustc:")) && !ci.iter().any(|c| c.id == *id)).collect();
        assert_eq!(only_sweep, ["live:allow-c-dylib-macos"], "a live shard only the sweep runs");
        let ids: Vec<&str> = ci.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["live:kinds", "rustc:check-ext", "live:allow-c-dylib", "live:hot-fail-windows", "live:replay", "live:rebuild"], "a shard for each script the tree has");
        // a Linux live shard builds its JIT in a step of its own: in its script's first `cargo run`
        // a cold build ran past the wait for the program to start
        for s in &ci {
            let builds = s.steps.len() == 2 && s.steps[0].join(" ") == "cargo build --profile host -q -p makepad-run --bin makepad";
            assert_eq!(builds, s.os == Os::Linux && s.id.starts_with("live:"), "{}: {:?}", s.id, s.steps);
        }
    }

    #[test]
    fn replay_landings_jsonl_orders_by_changed_ms_and_handles_multi_repo_and_noops() {
        use crate::land::{Entry, Side, St};
        let entry = |id, changed_ms, state, pre: &str, landed: &str, apps: &str| Entry {
            id, changed_ms, state, pre: pre.into(), landed: landed.into(),
            nested: vec![Side { name: "apps".into(), branch: "lane".into(), sha: "branch-tip".into(), landed: apps.into() }],
            ..Entry::parse(r#"{"branch":"lane"}"#).unwrap()
        };
        let mut entries = vec![
            entry(10, 3000, St::Landed, "work w1 main c1", "work w2 main c1", "a2"),
            entry(11, 2000, St::Landed, "work w0 main c0", "work w1 main c1", "a1"),
            entry(12, 2500, St::Failed, "work w1 main c1", "work w2 main c2", "a2"),
            entry(13, 3500, St::Landed, "work w2 main c1", "work w2 main c1", "a2"),
        ];
        let rows = |jsonl: String| -> Vec<Value> {
            jsonl.lines().map(|line| makepad_strict_json::parse(line.as_bytes()).expect("each line must be a JSON object")).collect()
        };
        let at = Pair::new("w1", "c1");
        let (jsonl, trim) = replay_landings_jsonl(&entries, &at, 2000);
        let output = rows(jsonl);
        assert_eq!(trim, None, "a full window must report no omitted rows");
        assert!(output.iter().all(|row| row.get("trimmed").is_none()), "full exports must carry no trim marker");
        assert_eq!(output.len(), 2, "a failed entry and an unchanged nested tip must emit no rows");
        let fields = |row: &Value, field: &str, expected: &[(&str, &str)]| {
            let Some(Value::Obj(pairs)) = row.get(field) else { panic!("missing map {field}") };
            assert_eq!(pairs.len(), expected.len(), "extra or missing repository in {field}");
            for &(repo, sha) in expected {
                assert_eq!(row.get(field).unwrap().get(repo).and_then(Value::as_str), Some(sha), "wrong {field} for {repo}");
            }
        };
        for (row, id, t) in [(&output[0], 11, 2), (&output[1], 10, 3)] {
            assert_eq!(row.get("id").and_then(Value::as_u64), Some(id), "the earlier landing must come first");
            assert_eq!(row.get("t").and_then(Value::as_u64), Some(t), "landing time must be in seconds");
        }
        fields(&output[0], "commits", &[("makepad", "w1"), ("apps/commercial", "c1"), ("apps/apps", "a1")]);
        fields(&output[0], "pre", &[("makepad", "w0"), ("apps/commercial", "c0")]);
        fields(&output[0], "post", &[("makepad", "w1"), ("apps/commercial", "c1")]);
        fields(&output[1], "commits", &[("makepad", "w2"), ("apps/apps", "a2")]);
        fields(&output[1], "pre", &[("makepad", "w1"), ("apps/commercial", "c1")]);
        fields(&output[1], "post", &[("makepad", "w2"), ("apps/commercial", "c1")]);

        // Put the bisect pair before the entire 64-row tail, with more recent nested-only lands.
        for id in 14..78 {
            entries.push(entry(id, 4000 + id, St::Landed, "work w2 main c1", "work w2 main c1", &format!("a{id}")));
        }
        let (jsonl, trim) = replay_landings_jsonl(&entries, &at, 1);
        let window = rows(jsonl);
        assert_eq!(trim, Some(ReplayTrim { older: 0, newer: 1, total: 66, oldest_kept: 11 }), "bisect must report the row after its tail");
        assert_eq!(window.len(), 65, "a one-row bisect window must retain the 64 following lands");
        for field in ["id", "t", "commits", "pre", "post"] {
            assert_eq!(window[0].get(field), output[0].get(field), "the bisect window must preserve the requested pair's {field}");
        }
        assert_eq!(window.last().unwrap().get("id").and_then(Value::as_u64), Some(76), "the tail must stop after 64 later lands");
        let check_marker = |rows: &[Value], limit, older, newer| {
            let marker = rows[0].get("trimmed").expect("the first kept row must carry the trim marker");
            assert!(matches!(marker, Value::Obj(pairs) if pairs.len() == 4), "the marker must carry exactly four counts");
            for (key, count) in [("window", limit), ("older", older), ("newer", newer), ("total", 66)] {
                assert_eq!(marker.get(key).and_then(Value::as_u64), Some(count), "wrong trim marker count for {key}");
            }
            assert!(rows[1..].iter().all(|row| row.get("trimmed").is_none()), "only the first row may carry the trim marker");
        };
        check_marker(&window, 1, 0, 1);
        let (jsonl, trim) = replay_landings_jsonl(&entries, &Pair::new("w9", "c9"), 2);
        let newest = rows(jsonl);
        assert_eq!(newest.len(), 2, "the newest window must keep the last two lands");
        assert_eq!(newest[0].get("id").and_then(Value::as_u64), Some(76), "the newest window must start at land 76");
        assert_eq!(trim, Some(ReplayTrim { older: 64, newer: 0, total: 66, oldest_kept: 76 }), "the newest window must report older omitted rows");
        check_marker(&newest, 2, 64, 0);
    }

    #[test]
    fn live_replays_passes_landings_only_when_script_supports_it() {
        let base = argv(&["python3", "tools/run/fixture/live_replay.py", "--app", "makepad-app-storybook", "--count", "40"]);
        for script in ["", "--landings"] {
            let tree = Tree::mem(vec![("tools/run/fixture/live_replay.py", script)]);
            let replay = live_replays(&tree, &|_| None, 0).into_iter().find(|s| s.id == REPLAY).unwrap();
            let mut expected = base.clone();
            if !script.is_empty() { expected.extend(argv(&["--landings", "target/live_replay/landings.jsonl"])); }
            assert_eq!(replay.steps.last(), Some(&expected), "the replay command must match the script at the leased revision");
        }
    }

    /// The live replay is estimated at its app's measured time per landing times the landings it
    /// takes, and its lease declares that, so a 40-landing replay of 3 min landings is not stalled
    /// at 15 min against the live shards' shared class measure (L1402816, 11-19); its finished log
    /// measures the time per landing it judged; its CI overdue line is past twice its estimate.
    #[test]
    fn the_live_replay_is_estimated_per_landing_and_declares_it() {
        let t = Tree::mem(vec![("tools/run/fixture/live_replay.py", ""), ("tools/run/fixture/live_kinds.py", "")]);
        let replay = |timing: &dyn Fn(&str) -> Option<f64>| live_replays(&t, timing, 0).into_iter().find(|s| s.id == REPLAY).unwrap();
        let app = REPLAY_APPS[0];
        let guessed = replay(&|_| None);
        assert_eq!(guessed.est, REPLAY_LANDING_GUESS * 40.0, "no measure: the guess per landing times 40");
        assert!(guessed.steps.last().unwrap().join(" ").ends_with(&format!("--app {app} --count 40")), "{:?}", guessed.steps);
        let key = replay_key(app);
        let measured = replay(&|id| if id == key { Some(75.0) } else if id == REPLAY { Some(1793.0) } else { None });
        assert_eq!(measured.est, 3000.0, "its app's 75 s per landing times 40, not its whole run's measure");
        let kinds = live_replays(&t, &|_| None, 0).into_iter().find(|s| s.id == "live:kinds").unwrap();
        assert!(declares_est(&measured) && !declares_est(&kinds), "only the replay's lease declares its estimate");
        let log = "live_replay: makepad-app-storybook, 40 landings, kept at this tree: libs/relax\n\
                   1a2b3c4d5e pass      applied   edit       {'boot': 3.1, 'total': 41.0}\n\
                   1a2b3c4d5e quit hangs: 12 s\n\
                   0f9e8d7c6b fail      restart   panic      {} app: panicked\n\
                   \x20 the relaunch with no edit moved (skipped as state): x\n\
                   live_replay: makepad-app-storybook pass rate 50% (1/2 judged; 1 fail)\n";
        assert_eq!(replay_measure(&measured, "ok", log, 300.0), Some((key.clone(), 150.0)), "300 s over the 2 landings it judged");
        assert_eq!(replay_measure(&measured, "fail", "live_replay: makepad-app-storybook, 40 landings\nerror: no build\n", 300.0), None, "a replay that judged none measures nothing");
        assert_eq!(replay_measure(&measured, NO_VERDICT, "0123456789 skip - tree\n", 300.0), None, "a neutral replay cannot change its app's estimate");
        assert_eq!(replay_measure(&kinds, "ok", log, 300.0), None, "another shard's log is no replay's");
        assert_eq!([120.0, 400.0, 1000.0, 7200.0].map(overdue_secs), [1800.0, 4000.0, 7200.0, 14400.0], "overdue: 10x within 30 min to 2 h, or twice an estimate past that");
    }

    #[test]
    fn discovery_finds_scripts_defaults_and_skips_like_the_ci_box() {
        let t = tree();
        let (apps, scripts) = discover(&t);
        assert_eq!(apps.iter().map(|a| a.package.as_str()).collect::<Vec<_>>(), ["makepad-app-calc", "makepad-app-hub", "makepad-app-tool"]);
        let dirs: Vec<&str> = scripts.iter().map(|s| s.dir.as_str()).collect();
        assert_eq!(dirs, [".", "apps/calc", "apps/hub", "apps/tool"]);
        assert_eq!(scripts[3].target.as_deref(), Some("makepad-app-tool:makepad-app-tool:."));
        assert_eq!(members(&t).iter().map(|k| k.package.as_str()).collect::<Vec<_>>(), ["makepad-app-calc", "makepad-app-hub", "makepad-app-mail", "makepad-app-tool", "makepad-platform", "makepad-ci-leg", "makepad-widgets"]);
    }

    #[test]
    fn open_apps_get_the_same_defaults_and_skips_as_core_apps() {
        let t = Tree::mem(vec![
            ("apps/apps/Cargo.toml", r#"[package]
name = "open-members"
[target.'cfg(any())'.dependencies]
makepad-app-tool = { path = "tool", optional = true }
makepad-app-mail = { path = "mail" }
tool-cli = { path = "tool/cli" }
"#),
            ("apps/apps/image_os/Cargo.toml", "[workspace]\n[package]\nname = \"image-os\"\n"),
            ("apps/apps/image_os/src/main.rs", ""),
            ("apps/apps/tool/cli/Cargo.toml", "[package]\nname = \"tool-cli\"\n"),
            ("apps/apps/tool/cli/src/main.rs", ""),
            ("apps/apps/tool/Cargo.toml", "[package]\nname = \"makepad-app-tool\"\n"),
            ("apps/apps/tool/src/main.rs", ""),
            ("apps/apps/mail/Cargo.toml", "[package]\nname = \"makepad-app-mail\"\n"),
            ("apps/apps/mail/src/main.rs", ""),
            ("apps/apps/mail/ci.splash", "nil\n"),
            (DEFAULT_SCRIPT, "nil\n"),
        ]);
        let (apps, scripts) = discover(&t);
        assert_eq!(apps.len(), 1);
        assert_eq!(scripts.len(), 1);
        assert_eq!(scripts[0].dir, "apps/apps/tool");
        assert_eq!(scripts[0].target.as_deref(), Some("makepad-app-tool:makepad-app-tool:."));
    }

    #[test]
    fn the_matrix_follows_each_scripts_targets() {
        let t = tree();
        let (_, scripts) = discover(&t);
        let m = matrix(&t, &scripts);
        assert!(m["wasm32-unknown-unknown"].contains("makepad-app-tool"));
        assert!(m["wasm32-unknown-unknown"].contains("makepad-platform"));
        assert!(!m["wasm32-unknown-unknown"].contains("makepad-app-hub"));
        assert!(m["aarch64-apple-darwin"].contains("makepad-app-hub"));
        assert_eq!(check_specs("ci.check_targets({packages: [ci.target.package] targets: ci.host.targets})", Some("p")), vec![(vec!["p".to_string()], None)]);
    }

    fn jit_tree() -> Tree {
        Tree::mem(vec![
            ("Cargo.toml", "[workspace]\nmembers = [\"tools/run\", \"tools/run/android_host\", \"libs/relax/*\", \"libs/devhub\"]\n"),
            ("tools/run/Cargo.toml", "[package]\nname = \"makepad-run\"\n[dependencies]\nrelax-compiler = { path = \"../../libs/relax/compiler\" }\n"),
            ("tools/run/src/lib.rs", "#[test]\nfn a() {}\n"),
            ("tools/run/android_host/Cargo.toml", "[package]\nname = \"makepad-android-host\"\n[dependencies]\nmakepad-run = { path = \"..\" }\n"),
            ("tools/run/android_host/src/lib.rs", "#[test]\nfn a() {}\n"),
            ("libs/relax/compiler/Cargo.toml", "[package]\nname = \"relax-compiler\"\n[dependencies]\nrelax-base = { path = \"../base\" }\n[features]\nchecks = []\n"),
            ("libs/relax/compiler/ci.toml", "[ci]\ntest_features = \"checks\"\n"),
            ("libs/relax/compiler/src/lib.rs", "#[cfg(feature = \"checks\")]\n#[test]\nfn a() {}\n"),
            ("libs/relax/base/Cargo.toml", "[package]\nname = \"relax-base\"\n"),
            ("libs/relax/base/src/lib.rs", "#[test]\nfn a() {}\n"),
            ("libs/devhub/Cargo.toml", "[package]\nname = \"makepad-devhub\"\n[dependencies]\nrelax-base = { path = \"../relax/base\" }\n"),
            ("libs/devhub/src/lib.rs", "#[test]\nfn a() {}\n"),
        ])
    }

    #[test]
    fn jit_own_dirs_exclude_shared_crates() {
        let own = jit_own_dirs(&jit_tree());
        assert_eq!(own, ["tools/run", "libs/relax/compiler"].into_iter().map(str::to_string).collect());
        assert!(!own.contains("tools/run/android_host"));
    }

    #[test]
    fn jit_own_tests_use_cargo() {
        let t = jit_tree();
        for failing in [false, true] {
            let p = sweep_plan(&t, &|id| (failing && id == "failing:relax-compiler").then_some(1.0), 0);
            let compiler = argv(&["cargo", "test", "--release", "-p", "relax-compiler", "--features", "checks"]);
            for os in [Os::Linux, Os::Windows] {
                let steps: Vec<_> = p.iter().filter(|s| s.kind == Kind::Test && s.os == os).flat_map(|s| &s.steps).collect();
                assert!(steps.contains(&&argv(&["cargo", "test", "--release", "-p", "makepad-run"])), "loader on {os:?}");
                assert!(steps.contains(&&jit(&["test", "relax-base", "--profile", "release-checks"])), "shared dependency on {os:?}");
                assert!(steps.contains(&&jit(&["test", "makepad-devhub", "--profile", "release-checks", "--lib"])), "other member on {os:?}");
                assert_eq!(steps.contains(&&compiler), !failing || os == Os::Linux, "compiler on {os:?}, failing={failing}");
            }
            if failing {
                assert_eq!(p.iter().find(|s| s.id == "test:relax-compiler").unwrap().steps, vec![compiler]);
            }
        }
    }

    #[test]
    fn a_named_check_or_run_is_its_own_linux_shard_and_its_settings_round_trip() {
        let t = Tree::mem(vec![
            ("Cargo.toml", "[workspace]\nmembers = [\"apps/story\"]\n"),
            ("apps/story/Cargo.toml", "[package]\nname = \"story\"\n"),
            ("apps/story/ci.toml", "[ci]\nchecks = \"export::tests::every_profile\"\nruns = \"--export-web talks/a.deck.splash\"\n"),
            ("apps/story/src/lib.rs", "#[test]\nfn one_profile() {}\n#[test]\n#[ignore]\nfn every_profile() {}\n"),
        ]);
        let p = sweep_plan(&t, &|_| None, 0);
        let check = p.iter().find(|s| s.id == "checks:story:every_profile").unwrap_or_else(|| panic!("the named check has its own shard: {:?}", p.iter().map(|s| &s.id).collect::<Vec<_>>()));
        assert_eq!((check.os, check.kind, check.est), (Os::Linux, Kind::Test, GUESS_CHECK_SECS), "the named check's OS, kind and default estimate");
        assert_eq!(check.steps, vec![jit(&["test", "story", "--profile", "release-checks", "--lib", "--", "--ignored", "--exact", "export::tests::every_profile"])], "the named check's exact JIT test command");
        let run = p.iter().find(|s| s.id == "runs:story:--export-web talks/a.deck.splash").unwrap_or_else(|| panic!("the named run has its own shard: {:?}", p.iter().map(|s| &s.id).collect::<Vec<_>>()));
        assert_eq!((run.os, run.kind, run.est), (Os::Linux, Kind::Test, GUESS_CHECK_SECS), "the named run's OS, kind and default estimate");
        assert!(matches!(run.judge, Judge::Exit), "the named run is judged by its exit status");
        assert_eq!(run.steps, vec![jit(&["run", "story", "--", "--export-web", "talks/a.deck.splash"])], "the named run's JIT command and arguments");
        // its own proof: the crate's tests are another unit, so a pass runs both
        assert_eq!(units_of(check)[0].section, "job.checks_story_every_profile", "the named check has its own proof");
        assert!(p.iter().any(|s| s.id.starts_with("test:") && s.steps.contains(&jit(&["test", "story", "--profile", "release-checks"]))), "the crate's tests still have a separate shard");
        let conf = read_conf("[ci]\nchecks = \"a::b, c\"\nruns = \"--x 1; --y\"\n").unwrap();
        assert_eq!(conf.checks, ["a::b", "c"], "the named checks are split and trimmed");
        assert_eq!(conf.runs, ["--x 1", "--y"], "the named runs are split and trimmed");
        assert_eq!(read_conf(&write_proofs(&conf, &Proofs::new())).unwrap(), conf, "the named checks and runs round-trip through proof writing");
    }

    #[test]
    fn the_sweep_has_every_kind_of_shard_on_the_right_os() {
        let t = tree();
        let p = sweep_plan(&t, &|_| None, 0);
        assert!(p.iter().all(|s| s.kind != Kind::Ci));
        let ids: Vec<&str> = p.iter().map(|s| s.id.as_str()).collect();
        for want in ["jit:01", "mjit:01", "wjit:01", "check:wasm32-unknown-unknown", "check:aarch64-apple-tvos", "test:makepad-platform:lib", "test:makepad-platform:remote", "test:makepad-widgets:ui", "slice:foo", "smoke:apps/calc", "smoke:apps/tool"] {
            assert!(ids.contains(&want), "{want} in {ids:?}");
        }
        assert!(!ids.iter().any(|i| i.starts_with("check:x86_64-unknown-linux-gnu") || i.starts_with("check:aarch64-apple-darwin") || *i == "smoke:."));
        // no shard where a target has no test to run: a lib without tests, a Mac-only file, tests
        // that hold on Windows alone or are ignored
        for none in ["test:makepad-widgets:lib", "test:makepad-platform:mac", "test:makepad-platform:win"] {
            assert!(!ids.contains(&none), "{none} in {ids:?}");
        }
        assert!(ids.contains(&"wtest:makepad-platform:win"), "{ids:?}");
        let get = |id: &str| p.iter().find(|s| s.id == id).unwrap();
        assert_eq!(get("check:aarch64-apple-ios").os, Os::Macos);
        assert_eq!(get("check:x86_64-pc-windows-gnu").os, Os::Linux);
        assert_eq!(get("check:aarch64-apple-tvos").steps[0][3], "std");
        // wasm checks libs only: the tool app has no lib
        let wasm = &get("check:wasm32-unknown-unknown").steps[0];
        assert!(wasm.contains(&"makepad-app-calc".to_string()) && !wasm.contains(&"makepad-app-tool".to_string()));
        assert_eq!(get("wjit:01").os, Os::Windows);
        assert!(get("smoke:apps/calc").gui);
        // a third of the smoke scripts on a Mac, rotating
        let macs = |r: u64| sweep_plan(&t, &|_| None, r).into_iter().filter(|s| s.id.starts_with("smoke:") && s.os == Os::Macos).map(|s| s.id).collect::<Vec<_>>();
        assert_ne!(macs(0), macs(1));
    }

    #[test]
    fn the_gate_boots_the_apps_only() {
        let t = tree();
        let p = plan(&t, &|_| None, 0);
        assert!(!p.is_empty() && p.iter().all(|s| s.id.starts_with("smoke:") && s.gui && s.kind == Kind::Ci), "{:?}", p.iter().map(|s| &s.id).collect::<Vec<_>>());
        // each app offered on every platform it ships on (select keeps one)
        for os in ["linux", "macos", "windows"] {
            assert!(p.iter().any(|s| s.id == format!("smoke:{os}:apps/calc")), "{os}");
        }
        assert_eq!(unit_of("smoke:windows:apps/calc").as_deref(), Some("app:apps/calc"));
        assert_eq!((os_of_path("platform/src/os/windows/win32_app.rs"), os_of_path("platform/hal/src/backend/apple/metal/x.rs"), os_of_path("widgets/src/button.rs")), (Some(Os::Windows), Some(Os::Macos), None));
    }

    #[test]
    fn proof_files_do_not_change_a_digest() {
        let a = "100644 blob aaa\tapps/calc/src/main.rs\n100644 blob old\tapps/calc/ci.toml\n";
        let b = "100644 blob aaa\tapps/calc/src/main.rs\n100644 blob new\tapps/calc/ci.toml\n100644 blob xyz\tlibs/core/ci.toml\n";
        assert_eq!(digest_lines(a, &[], Os::Linux), digest_lines(b, &[], Os::Linux));
        assert_ne!(digest_lines(a, &[], Os::Linux), digest_lines(&b.replace("blob aaa", "blob bbb"), &[], Os::Linux));
        assert_ne!(digest_lines(a, &[], Os::Linux), digest_lines(a, &[], Os::Macos));
        assert_ne!(digest_lines(a, &[], Os::Linux), digest_lines(a, &["external@1 checksum".into()], Os::Linux));
    }

    #[test]
    fn a_box_whose_worker_thread_fails_to_start_gets_one_on_the_next_pass() {
        let mut seen = BTreeSet::new();
        let mut failures = BTreeMap::new();
        let mut workers = Vec::new();
        let mut events = Vec::new();
        let mut pass = |nodes: &[&str], a_fails: bool| {
            let bs = nodes.iter().map(|&node| BoxInfo {
                node: node.into(), os: Os::Linux, arch: "x86_64".into(), gui: false, gpu: true, ci: true, work: BoxWork::All, rust_targets: Vec::new(),
            }).collect();
            let mut attempts = Vec::new();
            let failed = launch_box_workers(bs, &mut seen, &mut workers, |b| {
                attempts.push(b.node.clone());
                if b.node == "A" && a_fails { return Err(io::Error::other("no threads")); }
                Ok(b.node)
            });
            report_box_launches(failed, &seen, &mut failures, |sev, line| events.push((sev, line)));
            attempts
        };
        assert_eq!(pass(&["A", "B"], true), ["A", "B"]);
        assert_eq!(pass(&["A", "B"], true), ["A"]);
        assert!(pass(&["B"], true).is_empty(), "A is absent and B already has a worker");
        assert_eq!(pass(&["A", "B"], false), ["A"]);
        assert_eq!(workers, ["B", "A"]);
        assert_eq!(events, [
            (Sev::Warn, "ci: no worker thread for A (no threads); tries again on the next pass".into()),
            (Sev::Info, "ci: A's worker started after 2 failed tries".into()),
        ]);
    }

    /// A sweep on the two CI boxes (one Linux, one Windows): a Windows shard waiting in its box's
    /// queue holds no slot of the Linux box, a box takes one shard at a time (an ask counts), and a
    /// crate whose own files changed goes before longer ones whose dependencies alone changed.
    #[test]
    fn each_box_pulls_its_own_shard_and_changed_crates_go_first() {
        let bx = |n: &str, os: Os| BoxInfo { node: n.into(), os, arch: "x86_64".into(), gui: false, gpu: true, ci: true, work: BoxWork::All, rust_targets: Vec::new() };
        let (lin, win) = (bx("l", Os::Linux), bx("w", Os::Windows));
        let shard = |id: &str, os: Os, est: f64| Shard { id: id.into(), kind: Kind::Test, os, gui: false, gpu: false, steps: Vec::new(), judge: Judge::Tests, est, dirs: None, whole: false, cores: None };
        let shards = vec![shard("wtest:a", Os::Windows, 60.0), shard("test:deps", Os::Linux, 300.0), shard("test:own", Os::Linux, 20.0), shard("test:new", Os::Linux, 10.0)];
        let n = shards.len();
        let state = shards.iter().map(|s| CiShard { id: s.id.as_str().into(), state: "wait".into(), ..Default::default() }).collect();
        let mut p = Pool { rests: Vec::new(), tools: Vec::new(), proofs_collected: false, shards, state, reserved: vec![None; n], waits_turn: Vec::new(), stopped: false, prio: 0, urgency: vec![Urgency::Deps, Urgency::Deps, Urgency::Own, Urgency::New], overdue: vec![false; n], run_id: "S".into(), sweep: true, leg: None };
        assert!(!p.getting_on(), "nothing runs or asks yet");
        p.shards[0].steps.push(argv(&["cargo", "check"]));
        assert!(!preflight_wanted(&p, &win), "a cargo check needs no JIT preflight");
        p.shards[0].steps.push(jit(&["test", "a"]));
        assert!(preflight_wanted(&p, &win), "the waiting Windows shard uses Relax");
        assert!(!preflight_wanted(&p, &lin), "the only JIT shard needs Windows");
        // the Windows shard is stuck in its box's queue
        assert_eq!(p.next_for(&win, false), Some(0));
        p.reserved[0] = Some("w".into());
        assert!(preflight_wanted(&p, &bx("w2", Os::Windows)), "another box can take the shard if the pending lease ask ends");
        p.state[0].summary = format!("{QUEUED}w: held back: lane work waits for a box this could take");
        assert!(p.getting_on(), "a shard queued behind lane work waits its turn: no stall");
        p.reserved[0] = None;
        p.waits_turn.push("w".into());
        assert!(p.getting_on(), "a sweep's box that holds back for lane work waits its turn: no stall");
        p.waits_turn.clear();
        p.state[0].state = "run".into();
        p.state[0].node = "w".into();
        p.state[0].summary = format!("{QUEUED}w: L1 queued");
        let mut pending = vec![PendingFollower::reserve(&mut p, 0)];
        assert!(!preflight_wanted(&p, &win), "the resumed shard already runs on its lease");
        let mut followers = Vec::new();
        let mut events = Vec::new();
        let mut event = |sev, line| events.push((sev, line));
        for _ in 0..2 {
            launch_followers(&mut pending, &mut followers, |i| {
                assert_eq!(i, 0);
                Err(io::Error::other("no threads"))
            }, &mut event);
            assert_eq!(p.reserved[0].as_deref(), Some("w"), "a failed spawn keeps the running shard reserved");
        }
        launch_followers(&mut pending, &mut followers, Ok, &mut event);
        assert!(pending.is_empty(), "the running follower needs no further launch");
        assert_eq!(followers, [0]);
        assert_eq!(events, [
            (Sev::Err, "ci: no thread to follow wtest:a on w (no threads); tries again on the next pass".into()),
            (Sev::Info, "ci: following wtest:a on w after 2 failed tries".into()),
        ]);
        assert_eq!(p.next_for(&win, false), None, "one shard per box");
        assert_eq!(p.next_for(&lin, false), Some(2), "the Linux box works on, the crate whose own files changed first");
        p.reserved[2] = Some("l".into());
        assert_eq!(p.next_for(&lin, false), None, "its ask holds the box: no second shard races past it");
        p.reserved[2] = None;
        p.state[2].state = "ok".into();
        assert_eq!(p.next_for(&lin, false), Some(3), "then a crate with no proof");
        p.state[3].state = "ok".into();
        assert_eq!(p.next_for(&lin, false), Some(1));
        assert!(!p.all_done());
        assert_eq!(p.verdict(), Verdict::Incomplete, "waiting shards still prevent a verdict");
        p.state[0].state = crate::state::NOT_RUN.into();
        assert!(!preflight_wanted(&p, &win), "the finished JIT shard needs no preflight");
        // A worker tries to finish the last shard just before the coordinator waits.
        #[derive(Debug, PartialEq, Eq)]
        enum Ack { CompletedBeforeWait, Blocked }
        let pool = (Mutex::new(p), Condvar::new());
        let (start, started) = std::sync::mpsc::channel();
        let (report, reported) = std::sync::mpsc::channel();
        let mut ack = None;
        let timed_out = std::thread::scope(|scope| {
            let (p, cv) = &pool;
            let launch_worker = || {
                scope.spawn(move || {
                    started.recv().unwrap();
                    let (mut g, before_wait) = match p.try_lock() {
                        Ok(g) => (g, true),
                        Err(std::sync::TryLockError::WouldBlock) => {
                            report.send(Ack::Blocked).unwrap();
                            (p.lock().unwrap(), false)
                        }
                        Err(std::sync::TryLockError::Poisoned(e)) => panic!("{e}"),
                    };
                    g.state[1].state = "ok".into();
                    cv.notify_all();
                    drop(g);
                    if before_wait {
                        report.send(Ack::CompletedBeforeWait).unwrap();
                    }
                });
            };
            launch_workers_and_wait(cv, p.lock().unwrap(), launch_worker, || {
                start.send(()).unwrap();
                ack = Some(reported.recv().unwrap());
            }).map(|result| result.timed_out())
        });
        assert_eq!(ack, Some(Ack::Blocked), "worker must find the pool locked before the wait (timed_out = {timed_out:?})");
        assert!(timed_out.is_some(), "an unfinished shard needs a wait");
        let g = pool.0.lock().unwrap();
        let timed_out = launch_workers_and_wait(&pool.1, g, || {}, || {}).map(|result| result.timed_out());
        assert_eq!(timed_out, None, "a coordinator that finished the last shard skips the wait");
        let mut p = pool.0.into_inner().unwrap();
        assert!(p.all_done(), "an impossible shard is finished");
        assert_eq!(p.verdict(), Verdict::Ok, "impossible shards do not void passing work");
        p.state[0].state = NO_VERDICT.into();
        assert!(p.all_done(), "a completed shard with nothing to judge is terminal");
        assert_eq!(p.verdict(), Verdict::Ok, "a neutral replay leaves the passing verdict");
        p.state[0].state = crate::state::NOT_RUN.into();
        let none: Vec<CiShard> = p.state.iter().map(|s| CiShard { state: crate::state::NOT_RUN.into(), ..s.clone() }).collect();
        let ran = std::mem::replace(&mut p.state, none);
        assert_eq!(p.verdict(), Verdict::Incomplete, "a run none of whose shards ran proves nothing");
        p.state[0].state = NO_VERDICT.into();
        assert_eq!(p.verdict(), Verdict::Incomplete, "a mixture of neutral states proves nothing");
        for s in &mut p.state { s.state = NO_VERDICT.into(); }
        assert_eq!(p.verdict(), Verdict::Incomplete, "a run in which every shard judged nothing");
        p.state[1].state = "fail".into();
        assert_eq!(p.verdict(), Verdict::Fail, "a failure beside a neutral replay stays red");
        p.state.clear();
        assert_eq!(p.verdict(), Verdict::Ok, "a run with nothing left to prove passes");
        p.state = ran;
        p.stopped = true;
        assert_eq!(p.verdict(), Verdict::Incomplete, "a stopped run stays incomplete");
        p.state[1].state = "fail".into();
        assert_eq!(p.verdict(), Verdict::Fail, "a failure wins over stopped and impossible shards");
    }

    /// Run 146: one leg failed and 18 never ran, all 19 read as failed; only the one is.
    #[test]
    fn a_leg_that_did_not_run_is_no_failure() {
        let leg = |name: &str, state: &str, summary: &str| crate::state::Leg { name: name.into(), state: state.into(), summary: summary.into(), ..Default::default() };
        let log = Path::new("x.log");
        let unrun = leg("smoke:a", crate::state::NOT_RUN, "the run stalled, no shard got a box in 30 min; runs: proof stale");
        let replay = leg(REPLAY, NO_VERDICT, "nothing replayable");
        let mixed = bucket_outcome(Verdict::Fail, &[leg("t", "ok", ""), leg("smoke:b", "fail", "exit 1"), unrun.clone(), replay.clone()], log, None);
        assert_eq!(mixed.failing, vec!["smoke:b".to_string()]);
        assert!(!mixed.ok && mixed.no_verdict.is_none(), "a real failure stands");
        assert_eq!(mixed.summary, "4 shards: 1 ok, 1 fail, 0 incomplete, 1 not run, 1 no verdict; fail");
        let stopped = bucket_outcome(Verdict::Incomplete, &[replay.clone(), leg("t", "ok", ""), unrun], log, None);
        assert!(stopped.failing.is_empty() && !stopped.ok);
        let why = stopped.no_verdict.expect("nothing failed: no verdict");
        assert!(why.starts_with("2 of 3 shards have no verdict, smoke:a: the run stalled"), "{why}");
        let incomplete = bucket_outcome(Verdict::Incomplete, &[replay.clone(), leg("build", "incomplete", "lost lease")], log, None);
        assert_eq!(incomplete.no_verdict.as_deref(), Some("2 of 2 shards have no verdict, build: lost lease"));
        let alone = bucket_outcome(Verdict::Incomplete, &[replay], log, None);
        assert_eq!(alone.no_verdict.as_deref(), Some("1 of 1 shards have no verdict, live:replay: nothing replayable"));
        assert!(bucket_outcome(Verdict::Ok, &[leg("t", "ok", "")], log, None).no_verdict.is_none());
        assert!(bucket_outcome(Verdict::Incomplete, &[], log, None).no_verdict.is_some(), "no legs at all");
        // a failed leg's log is kept beside the bucket's: the run's own directory goes with the
        // runs past the last 40, and a live:replay red's went before anyone read it (11-24)
        let dir = std::env::temp_dir().join(format!("devhub-ci-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("run")).unwrap();
        let with_log = |name: &str, state: &str| crate::state::Leg { log: dir.join("run").join(format!("{name}.log")).display().to_string().into(), ..leg(name, state, "exit 1") };
        std::fs::write(dir.join("run/smoke_b.log"), "error: two packages named `x`\n== exit 1\n").unwrap();
        let bucket = dir.join("ci-7.log");
        bucket_log(&Pair::new(&"a".repeat(40), ""), Verdict::Fail, &[with_log("t", "ok"), with_log("smoke_b", "fail")], &bucket);
        let text = std::fs::read_to_string(&bucket).unwrap();
        let kept = dir.join("ci-7.keep/smoke_b.log");
        assert!(text.contains(&format!("GATEKEPT smoke_b :: {}\nGATEUNIT fail smoke_b\n", kept.display())), "the failed leg names its kept log: {text}");
        assert!(!text.contains("GATEKEPT t ::"), "a passed leg's is not kept: {text}");
        let _ = std::fs::remove_dir_all(dir.join("run"));
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "error: two packages named `x`\n== exit 1\n", "whole, and still there once the run's directory is gone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_shard_that_could_not_get_its_box_goes_behind_the_rest() {
        let lin = BoxInfo { node: "l".into(), os: Os::Linux, arch: "x86_64".into(), gui: true, gpu: true, ci: true, work: BoxWork::All, rust_targets: Vec::new() };
        let shard = |id: &str, est: f64| Shard { id: id.into(), kind: Kind::Test, os: Os::Linux, gui: false, gpu: false, steps: Vec::new(), judge: Judge::Tests, est, dirs: None, whole: false, cores: None };
        let smoke = Shard { kind: Kind::Ci, gui: true, judge: Judge::Exit, ..shard("smoke:linux:apps/a", 10.0) };
        let shards = vec![shard("whole", 300.0), shard("small", 20.0), smoke];
        let state = shards.iter().map(|s| CiShard { id: s.id.as_str().into(), state: "wait".into(), ..Default::default() }).collect();
        let mut p = Pool { rests: Vec::new(), tools: Vec::new(), proofs_collected: false, shards, state, reserved: vec![None; 3], waits_turn: Vec::new(), stopped: false, prio: 0, urgency: vec![Urgency::Deps; 3], overdue: vec![false; 3], run_id: "r".into(), sweep: false, leg: None };
        assert_eq!(p.next_for(&lin, false), Some(0), "the longest first");
        assert_eq!(p.next_for(&lin, true), Some(2), "while lane work holds the box's background asks back, a shard on its own CI slot goes first");
        // a box whose display shows nothing now takes no screen shard, and its turn names no
        // such box; showing one again, it takes them (a Linux box's WM had no output connected, 11-27)
        let dark = lin.shown(false);
        assert_eq!(p.next_for(&dark, true), Some(0), "dark, it takes the longest other shard, not the smoke");
        assert!(p.can(&lin, 2) && !p.can(&dark, 2) && p.can(&lin.shown(true), 2), "the run's box keeps its display; only its pick reads it dark");
        // a line from when no box could take it gives way to its turn
        p.state[2].summary = "waits for a box of linux (0 s)".into();
        p.refresh_waits(std::slice::from_ref(&lin));
        assert_eq!(p.state[2].summary, "waits for a box's turn on l: each runs or asks for one shard of the run at a time");
        p.refresh_waits(&[]);
        assert!(p.state[2].summary.starts_with("waits for a box's turn on l"), "no box now: the line stays until the run says why");
        // an ask that left the queue ungranted leaves no queue reason behind: the shard waits for its turn
        p.state[2].summary = format!("{QUEUED}l: L9 queued leaves its tree to L8 (gate of landq-fast, queued)");
        p.reserved[2] = Some("l".into());
        p.ask_ended(2, "l", 1_000, 301_000, false);
        assert_eq!((p.reserved[2].as_deref(), p.state[2].summary.as_str()), (None, "waits for a box's turn (its ask on l left the queue after 300 s)"), "back in the pool, no stale reason");
        p.refresh_waits(std::slice::from_ref(&lin));
        assert!(p.state[2].summary.starts_with("waits for a box's turn on l"), "and its turn names the boxes: {}", p.state[2].summary);
        p.ask_ended(2, "l", 1_000, 2_000, true);
        assert_eq!(p.state[2].summary, "box down: l");
        p.state[2].spans.clear();
        p.state[2].state = "ok".into();
        p.state[0].spans.push(CiSpan { node: "l".into(), asked_ms: 1, granted_ms: 0, ended_ms: 2 });
        assert_eq!(p.next_for(&lin, false), Some(1), "its ask gave up: the other goes");
        p.state[1].state = "ok".into();
        assert_eq!(p.next_for(&lin, false), Some(0), "and it asks again when nothing else can run");
        // an ask that went back at once, its box held past its wait (Sched::soonest_start): another
        // box takes the shard, and its own takes one of another kind meanwhile, none of its kind
        // until what holds it ends, at most its wait (shards sat their 5 min behind a box's live
        // session or a gate's whole run, 142 times in a day, 11-27)
        (p.state[1].state, p.state[2].state) = ("wait".into(), "wait".into());
        p.state[0].spans.clear();
        let now = wall_ms();
        p.reserved[0] = Some("l".into());
        p.ask_ended(0, "l", now, now, false);
        p.past_wait(0, "l", 20 * 60_000, now);
        assert!(p.state[0].summary.contains("its ask on l went back at once: what holds it there ends in ~1200 s by measure, past its 300 s wait"), "{}", p.state[0].summary);
        assert_eq!(p.rests, vec![("l".to_string(), Kind::Test, now + QUEUE_WAIT.as_millis() as u64)], "it rests at most its wait");
        assert_eq!(p.next_for(&lin, false), Some(2), "its box takes a shard of another kind");
        let m = BoxInfo { node: "m".into(), ..lin.clone() };
        assert_eq!(p.next_for(&m, false), Some(0), "another box takes it");
        p.state[2].state = "ok".into();
        assert_eq!(p.next_for(&lin, false), None, "none of its kind on its box meanwhile");
        p.past_wait(1, "l", u64::MAX, now);
        assert!(p.state[1].summary.contains("what holds it there has no end of its own"), "{}", p.state[1].summary);
        assert_eq!(p.rests.len(), 1, "one rest per box and kind");
        p.rests[0].2 = now;
        assert_eq!(p.next_for(&lin, false), Some(1), "once it ends, its kind again (the one that went back there last)");
    }

    #[test]
    fn own_tests_take_the_changed_and_unproven_crates_a_box_can_run_that_did_not_fail_as_they_are() {
        let shard = |id: &str| Shard { id: id.into(), kind: Kind::Test, os: Os::Linux, gui: false, gpu: false, steps: Vec::new(), judge: Judge::Tests, est: 1.0, dirs: None, whole: false, cores: None };
        let urgency: BTreeMap<String, Urgency> = [("test:own", Urgency::Own), ("test:gpu", Urgency::Own), ("test:broken", Urgency::Own), ("test:deps", Urgency::Deps), ("test:new", Urgency::New)].map(|(k, v)| (k.to_string(), v)).into();
        let all = ["test:own", "test:gpu", "test:broken", "test:deps", "test:new", "test:kept"].map(shard).to_vec();
        let picked = own_tests_picked(all, &urgency, &|s| s.id != "test:gpu", &|s| s.id == "test:broken");
        assert_eq!(picked.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["test:own", "test:new"]);
    }

    #[test]
    fn a_failed_test_step_names_its_tests() {
        let log = "test a::b ... FAILED\n\nfailures:\n\n---- a::b stdout ----\npanicked\n\nfailures:\n    a::b\n    c::d\n\ntest result: FAILED. 1 passed; 2 failed\n";
        assert_eq!(judge(Judge::Tests, "test makepad-x --lib", 101, log), (false, "test makepad-x --lib: exit 101: a::b, c::d".to_string()));
        assert_eq!(judge(Judge::Tests, "test makepad-x --lib", 1, "error: could not compile `x`\n"), (false, "test makepad-x --lib: exit 1".to_string()));
    }

    #[test]
    fn a_stale_proof_names_the_crates_own_change_first() {
        let proof = Proof { digest: "d".into(), pair: Pair::new("a", "b"), capture: String::new(), date: "2026-11-02".into() };
        let unit = Unit { dir: "platform/script/compute".into(), section: "tests".into() };
        let closure: BTreeSet<String> = ["platform/script/compute", "platform/script/compute/shim", "libs/error_log"].map(String::from).into();
        let stale = |changed: &[&str]| {
            let mut cache = Changes::new();
            cache.insert(("a".into(), "b".into()), Some(Inputs { changed: changed.iter().map(|p| p.to_string()).collect(), jit_changed: false }));
            stale_path(Path::new("."), &Pair::new("c", "d"), &unit, &proof, Some(&closure), &mut cache)
        };
        let (dep, nested, own) = ("libs/error_log/src/lib.rs", "platform/script/compute/shim/src/lib.rs", "platform/script/compute/src/kernel.rs");
        assert_eq!(stale(&[dep, nested, own]), (true, own.to_string()));
        assert_eq!(stale(&[dep, nested]), (false, dep.to_string()), "a package nested in its directory is not its own");
        assert_eq!(stale(&["apps/x/src/main.rs"]), (false, "Cargo.lock".to_string()), "nothing it reads changed: its locked dependencies did");
        let doc = "platform/script/compute/CREDITS.md";
        assert_eq!(stale(&[dep, doc]), (false, dep.to_string()), "its own document beside a dependency's code is no own change");
        assert_eq!(stale(&[doc]), (true, doc.to_string()), "only a document changed: one its sources name");
    }

    #[test]
    fn a_shard_the_run_ended_without_says_why_in_its_log() {
        let dir = std::env::temp_dir().join(format!("devhub-ci-did-not-run-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let at = |id: &str, state: &str, summary: &str| CiShard { id: id.into(), state: state.into(), summary: summary.into(), log: dir.join(format!("{id}.log")).to_string_lossy().into_owned().into(), ..Default::default() };
        let (waits, lost, ok) = (at("w", "wait", "runs: no proof"), at("i", "incomplete", "lost twice"), at("o", "ok", "1 step ok"));
        std::fs::write(waits.log.as_str(), "waits: runs: no proof\n").unwrap();
        let mut lost = lost;
        lost.spans.push(CiSpan { node: "l".into(), asked_ms: 1, granted_ms: 2, ended_ms: 3 });
        let neutral = at("neutral", NO_VERDICT, "nothing replayable");
        std::fs::write(neutral.log.as_str(), "== exit 0\n").unwrap();
        for st in [&waits, &lost, &ok, &neutral] {
            did_not_run(st, true).unwrap();
        }
        assert_eq!(std::fs::read_to_string(waits.log.as_str()).unwrap(), "waits: runs: no proof\ndid not run: the run stopped while it waited (runs: no proof)\n");
        assert_eq!(std::fs::read_to_string(lost.log.as_str()).unwrap(), "did not finish: lost twice\n");
        assert!(!Path::new(ok.log.as_str()).exists());
        assert_eq!(std::fs::read_to_string(neutral.log.as_str()).unwrap(), "== exit 0\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_sweep_starts_no_shard_where_lane_work_is_queued() {
        use crate::lease::sched::{Req, Sched};
        let mut s = Sched::new("m", 1);
        s.add_node("w", "w", Some(true));
        let mut lane = Req::new("foo", Kind::Screen);
        lane.node = Some("w".into());
        let id = s.request(lane, 0);
        let mut ci = Req::new(LANE, Kind::Test);
        ci.node = Some("l".into());
        s.request(ci, 0);
        let v = s.view();
        assert!(lane_queued_for(&v, None, "w"), "a lane lease names the box");
        assert!(!lane_queued_for(&v, None, "l"), "CI's own asks do not hold a sweep back");
        assert!(!lane_queued_for(&v, None, "x"));
        assert!(lane_queued_for(&v, Some(&id), "x"), "a lane lease holding the box reserved");
    }

    #[test]
    fn post_release_stop_gate_prevents_pass_or_lease_clear_when_stop_won_release() {
        use crate::lease::master::{stopped_lease_reason, write_stopped_lease};
        let home = std::env::temp_dir().join(format!("devhub-ci-post-release-{}", std::process::id()));
        write_stopped_lease(&home, "L30", "stopped by main: late").unwrap();
        std::fs::write(home.join("stopped-leases/L31"), "bad").unwrap();
        for (lease, overdue) in [("L30", false), ("L31", false), ("L31", true), ("L32", false)] {
            let log = home.join(format!("{lease}-{overdue}.log"));
            let mut state = if overdue { "fail" } else { "ok" };
            let mut summary = if overdue { "overdue: smoke" } else { "1 step ok" }.to_string();
            let mut drop_grabs = false;
            for _ in 0..2 {
                let result = reconcile_post_release_stop(&mut state, &mut summary, &mut drop_grabs, lease, log.to_str().unwrap(), overdue, &|id| stopped_lease_reason(&home, id));
                match lease {
                    "L30" => {
                        assert_eq!(result, PostReleaseStop::Stopped("stopped by main: late".into()));
                        assert!(drop_grabs && state == "fail" && summary == "stopped by main: late");
                    }
                    "L31" => {
                        assert!(matches!(result, PostReleaseStop::Corrupt(_)) && drop_grabs);
                        if overdue { assert!(state == "fail" && summary == "overdue: smoke"); }
                        else { assert!(state == "incomplete" && summary.starts_with(STOP_RECORD_ERR)); }
                    }
                    _ => assert!(result == PostReleaseStop::None && !drop_grabs && state == "ok" && summary == "1 step ok"),
                }
            }
            let log = std::fs::read_to_string(log).unwrap_or_default();
            if lease == "L30" {
                assert_eq!(log.matches("== stopped:").count(), 1);
                assert_eq!(log.matches("HUNG: stopped by main: late; its stacks: devhub job result L30").count(), 1);
            }
            if lease == "L31" { assert_eq!(log.matches("== stop record unreadable:").count(), 1); }
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn ci_shard_stopped_by_hand_fails_red_without_second_box_retry() {
        let dir = std::env::temp_dir().join(format!("devhub-ci-stop-red-{}", std::process::id()));
        let store = Store::open_quiet(&dir, "").unwrap();
        let id = "smoke:linux:apps/a";
        let desc = "stopped by main: hung smoke";
        let hung = "HUNG: stopped by main: hung smoke; its stacks: devhub job result L7";
        let shard = Shard { id: id.into(), os: Os::Linux, kind: Kind::Test, gui: false, gpu: false, steps: Vec::new(), judge: Judge::Exit, est: 1.0, dirs: None, whole: false, cores: None };
        let bx = |n: &str| BoxInfo { node: n.into(), os: Os::Linux, arch: "x86_64".into(), gui: true, gpu: true, ci: true, work: BoxWork::All, rust_targets: Vec::new() };
        let boxes = [bx("box-a"), bx("box-b")];
        let running = CiShard { id: id.into(), state: "run".into(), lease: "L7".into(), ..Default::default() };
        let late = CiShard { state: "fail".into(), id: "prior".into(), lease: "L8".into(), summary: format!("{OVERDUE}busy"), ..Default::default() };
        store.update(|d| {
            let dead = CiShard { id: "ended".into(), lease: "L9".into(), ..late.clone() };
            d.ci.run = Some(CiRun { shards: vec![running.clone(), dead.clone()].into(), ..Default::default() });
            d.ci.runs.push(CiRun { shards: vec![late.clone(), dead, late].into(), ..Default::default() });
        }).unwrap();
        let active = active_shards_for_stop(&store, &|l| (l == "L7" || l == "L8").then(|| "box-a".into()));
        assert_eq!(active.iter().map(|a| (a.id.as_str(), a.lease.as_str(), a.node.as_str(), a.overdue)).collect::<Vec<_>>(),
                   [(id, "L7", "box-a", false), ("prior", "L8", "box-a", true)]);

        let mut pool = Pool { shards: vec![shard], state: vec![running], reserved: vec![None], waits_turn: Vec::new(),
            stopped: false, prio: 0, urgency: vec![Urgency::Own], overdue: vec![false], run_id: "run".into(), sweep: false,
            leg: None, tools: Vec::new(), proofs_collected: false, rests: Vec::new() };
        assert!(!pool.second_box(0, "box-a", &boxes, desc, vec![]));
        assert!(pool.state[0].failed_on.is_empty());
        assert_eq!(pool.ended_by_devhub(0, "box-a", "fail", desc), None);
        let s = &mut pool.state[0];
        s.state = "fail".into();
        s.summary = desc.into();
        first_error(&mut s.errors, &stop_error(desc, &s.lease));
        assert_eq!(s.errors, [hung]);
        let log = dir.join("bucket.log");
        bucket_log(&Pair::default(), Verdict::Fail, &[s.leg()], &log);
        assert!(std::fs::read_to_string(log).unwrap().contains(&format!("{hung}\nGATEUNIT fail {id}\n")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ci_shard_stopped_by_hand_stays_fail_across_master_restart() {
        use crate::lease::master::{stopped_lease_reason, write_stopped_lease};
        let home = std::env::temp_dir().join(format!("devhub-ci-stop-restart-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let record = |id: &str| stopped_lease_reason(&home, id);
        let prior = |lease: &str| CiShard { id: "smoke:linux:apps/a".into(), lease: lease.into(), node: "box-a".into(),
            state: "run".into(), granted_ms: 1_000, run_n: 1, ..Default::default() };
        let mut s = CiShard { log: home.join("shard.log").display().to_string().into(), ..Default::default() };
        let hung = "HUNG: stopped by main: hung smoke; its stacks: devhub job result L7";
        std::fs::write(s.log.as_str(), format!("{hung}\n")).unwrap();
        let mut p = prior("L7");
        p.failed = vec!["step0: exit 1".into(), "stopped by main: hung smoke".into()];
        assert_eq!(recover_going_shard(&mut s, &p, false, &|_| Ok(None)), ShardRecovery::Done);
        assert_eq!((s.state.as_str(), s.lease.as_str(), s.spans.len(), s.errors[0].as_str()), ("fail", "L7", 1, hung));
        assert_eq!(std::fs::read_to_string(s.log.as_str()).unwrap().matches(hung).count(), 1);
        let bucket = home.join("bucket.log");
        bucket_log(&Pair::default(), Verdict::Fail, &[s.leg()], &bucket);
        let out = std::fs::read_to_string(bucket).unwrap();
        assert!(out.find(hung).unwrap() < out.find("GATEUNIT fail smoke:linux:apps/a").unwrap());

        write_stopped_lease(&home, "L8", "stopped by user: wedged").unwrap();
        assert!(!home.join("leases.jsonl").exists());
        std::fs::write(s.log.as_str(), "$ ci-leg\n").unwrap();
        assert_eq!(recover_going_shard(&mut s, &prior("L8"), false, &record), ShardRecovery::Done);
        assert_eq!((s.state.as_str(), s.lease.as_str(), s.summary.as_str(), s.spans.len()), ("fail", "L8", "stopped by user: wedged", 1));
        let hung = "HUNG: stopped by user: wedged; its stacks: devhub job result L8";
        assert_eq!(s.errors, [hung]);
        assert!(std::fs::read_to_string(s.log.as_str()).unwrap().contains(&format!("== stopped: L8 ended (stopped): stopped by user: wedged\n{hung}\n")));

        std::fs::write(home.join("stopped-leases/L11"), "not-a-stop\n").unwrap();
        std::fs::write(s.log.as_str(), "$ ci-leg\n").unwrap();
        let mut p = prior("L11");
        for _ in 0..2 {
            let ShardRecovery::StopRecordError(line) = recover_going_shard(&mut s, &p, false, &record) else { panic!("corrupt record requeued") };
            assert!(line.contains("could not read stop record for L11") && line.contains("shard not requeued"), "{line}");
            assert_eq!((s.state.as_str(), s.lease.as_str(), s.spans.len()), ("incomplete", "L11", 1));
            p = s.clone();
        }
        assert_eq!(std::fs::read_to_string(s.log.as_str()).unwrap().matches("== stop record unreadable:").count(), 1);
        write_stopped_lease(&home, "L11", "stopped by main: fixed").unwrap();
        assert_eq!(recover_going_shard(&mut s, &p, false, &record), ShardRecovery::Done);
        assert_eq!(s.state, "fail");
        for id in ["L9", "L10"] {
            let mut p = prior(id);
            if id == "L10" { p.failed.push("ended by devhub: hung".into()); }
            assert_eq!(recover_going_shard(&mut s, &p, false, &record), ShardRecovery::Done);
            assert!(s.state == "wait" && s.lease.is_empty() && s.failed.is_empty());
        }
        let neutral = CiShard { state: NO_VERDICT.into(), summary: "nothing replayable".into(), log: "replay.log".into(), ..prior("L12") };
        assert_eq!(recover_going_shard(&mut s, &neutral, false, &record), ShardRecovery::Done);
        assert_eq!((s.state.as_str(), s.summary.as_str(), s.log.as_str()), (NO_VERDICT, "nothing replayable", "replay.log"));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_failure_asks_a_second_box_and_a_box_failing_several_is_out() {
        let bx = |n: &str, os: Os| BoxInfo { node: n.into(), os, arch: "x86_64".into(), gui: true, gpu: true, ci: true, work: BoxWork::All, rust_targets: Vec::new() };
        let boxes = [bx("a", Os::Linux), bx("b", Os::Linux), bx("m", Os::Macos)];
        let shard = |id: &str| Shard { id: id.into(), kind: Kind::Test, os: Os::Any, gui: false, gpu: false, steps: Vec::new(), judge: Judge::Exit, est: 1.0, dirs: None, whole: false, cores: None };
        let n = BOX_OUT + 1;
        let mut p = Pool { rests: Vec::new(), tools: Vec::new(), proofs_collected: false, shards: (0..n).map(|i| shard(&format!("s{i}"))).collect(), state: (0..n).map(|i| CiShard { id: format!("s{i}").into(), state: "wait".into(), ..Default::default() }).collect(), reserved: vec![None; n], waits_turn: Vec::new(), stopped: false, prio: 0, urgency: vec![Urgency::Deps; n], overdue: vec![false; n], run_id: String::new(), sweep: false, leg: None };
        // the same OS only, never the box that failed it (an `Any` shard failing on Linux says
        // nothing about a Mac)
        assert!(p.second_box(0, "a", &boxes, "exit 1", vec!["error: x".into()]));
        assert_eq!(p.state[0].state, "wait");
        assert!(!p.can(&boxes[0], 0) && p.can(&boxes[1], 0) && !p.can(&boxes[2], 0));
        // a second failure stands
        assert!(!p.second_box(0, "b", &boxes, "exit 1", Vec::new()));
        let (state, why, errors) = no_verdict_on_second_box(&p.state[0], "b", "nothing replayable");
        assert_eq!((state, why.as_str()), ("fail", "failed on a: exit 1; on b: no verdict: nothing replayable"));
        assert_eq!(errors, ["error: x"]);
        // with no second box of that OS the first failure stands, and nothing was changed
        assert!(!p.second_box(1, "m", &boxes, "exit 1", Vec::new()));
        assert!(p.state[1].failed_on.is_empty() && p.state[1].state == "wait");
        // passes elsewhere are reported, and enough of them take the box out
        for i in 0..BOX_OUT {
            p.state[i].failed_on = "a".into();
            p.state[i].failed_os = "linux".into();
            p.state[i].errors = vec!["error: x".into()];
            assert!(!p.out("a"));
            p.state[i].state = "ok".into();
        }
        assert!(p.out("a") && !p.out("b"));
        assert!(!p.can(&boxes[0], BOX_OUT) && p.can(&boxes[1], BOX_OUT));
        assert_eq!(one_box_failures(&p.state)[0], "s0 on a: error: x");
        // a pass kept from an earlier run counts for that run, not this one
        for s in &mut p.state {
            s.kept = "w,m".into();
        }
        assert!(!p.out("a") && one_box_failures(&p.state).is_empty());
        // devhub ending a shard is its verdict, not the code's (11-22): a first end no second box
        // takes has no verdict; ended so on the second box too, a red for its owner with both
        // boxes' lines, saying when both were past their cores; a failure of its own stands
        let past = crate::lease::sched::PAST_CORES;
        let hung = format!("{ENDED_BY_DEVHUB}: build: hung, every process idle for 8m37s; {past}: cpu 100% + 18 waiting on 16 cores");
        let i = BOX_OUT;
        p.state[i].failed_on.clear();
        assert_eq!(p.ended_by_devhub(i, "b", "fail", "exit 1"), None, "the code's own failure");
        assert_eq!(p.ended_by_devhub(i, "b", "ok", "3 steps ok"), None);
        let (state, line) = p.ended_by_devhub(i, "b", "fail", &hung).unwrap();
        assert!(state == "incomplete" && line.contains("no second box of its OS could run it: no verdict"), "{state}: {line}");
        (p.state[i].failed_on, p.state[i].failed_why) = ("a".into(), hung.clone());
        let (state, why, _) = no_verdict_on_second_box(&p.state[i], "b", "nothing replayable");
        assert_eq!(state, NO_VERDICT);
        assert_eq!(why, format!("nothing replayable; on a: {hung}"));
        let (state, line) = p.ended_by_devhub(i, "b", "fail", &hung).unwrap();
        assert!(state == "fail" && line.starts_with("ended by devhub on a and on b; both boxes were past their cores then") && line.contains("; on a: build: hung"), "{state}: {line}");
        let within = format!("{ENDED_BY_DEVHUB}: build: hung, every process idle for 8m37s");
        assert!(!p.ended_by_devhub(i, "b", "fail", &within).unwrap().1.contains("past their cores then:"), "one box within its cores: no starved note");
        p.state[i].failed_why = "exit 1".into();
        assert_eq!(p.ended_by_devhub(i, "b", "fail", &hung), None, "a failure of its own came first: that red stands");
    }

    /// A licence, a readme or a test's `ci.splash` re-proved every crate holding one (11-05: 26
    /// stale units from two CREDITS.md and 12 tests units from a comment in a ci.splash).
    #[test]
    fn a_document_no_source_names_and_a_tests_ci_splash_are_no_proof_input() {
        let base = [
            ("tools/run/Cargo.toml", "[package]\nname = \"makepad-run\"\n"),
            ("tools/run/src/main.rs", "fn main() {}\n"),
            ("apps/x/Cargo.toml", "[package]\nname = \"x\"\n"),
            ("apps/x/src/main.rs", "const CREDITS: &str = include_str!(\"../CREDITS.md\");\n"),
            ("apps/x/README.md", "old\n"),
            ("apps/x/LICENSE-MIT", "old\n"),
            ("apps/x/CREDITS.md", "old\n"),
            ("apps/x/resources/help.md", "old\n"),
            ("apps/x/ci.splash", "old\n"),
        ];
        let units: Vec<Unit> = ["app", "tests", "job.check"].iter().map(|s| Unit { dir: "apps/x".into(), section: s.to_string() }).collect();
        let digests = |changed: &str| {
            let tree = Tree::mem(base.iter().map(|(p, t)| (*p, if *p == changed { "new\n" } else { *t })).collect());
            let lock = "[[package]]\nname = \"x\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"makepad-run\"\nversion = \"0.1.0\"\n";
            let dg = Digests::with_lock(&tree, &units, lock.to_string()).unwrap();
            units.iter().map(|u| dg.of(u, Os::Linux).to_string()).collect::<Vec<_>>()
        };
        let before = digests("");
        assert!(before.iter().all(|d| !d.is_empty()));
        for doc in ["apps/x/README.md", "apps/x/LICENSE-MIT"] {
            assert_eq!(digests(doc), before, "{doc}: no unit's input");
        }
        // a document a source includes, an app's resources, a source: every unit's
        for input in ["apps/x/CREDITS.md", "apps/x/resources/help.md", "apps/x/src/main.rs"] {
            assert!(digests(input).iter().zip(&before).all(|(a, b)| a != b), "{input}");
        }
        // the smoke script: the app's and its jobs', not its tests'
        let script = digests("apps/x/ci.splash");
        assert!(script[0] != before[0] && script[1] == before[1] && script[2] != before[2]);
    }

    /// Run 153's route smoke on Windows: 800 s, 770 s of it building the JIT before its first
    /// step; the summary names where a slow shard's time went.
    #[test]
    fn a_shards_log_says_where_its_time_went_and_what_its_jit_did() {
        let smoke = "STEP running apps/x / launch\n  owned x\nSTEP passed apps/x / launch (12.5 s)\nSTEP passed apps/x / comes up (3.0 s)\nSTEP failed apps/x / judge (1.5 s)\n";
        assert_eq!(time_went(smoke, 31.0), "17 s in 3 steps (longest apps/x / launch 12.5 s), 14 s outside them");
        let tests = "$ cargo run --profile host -q -p makepad-run --bin makepad -- test demo-model --features x\ndevhub: kept the Relax binary k\n     Running unittests src/lib.rs\ntest result: ok. 7 passed; 0 failed; finished in 4.29s\n     Running tests/plates.rs\ntest result: ok. 8 passed; 0 failed; finished in 10.30s\n== exit 0\n";
        assert_eq!(time_went(tests, 800.0), "15 s in 2 steps (longest demo-model tests/plates.rs 10.3 s), 785 s outside them (it built Relax)");
        assert_eq!(time_went("== exit 0\n", 5.0), "no step times in its log");
        assert_eq!(tool_how("devhub: Relax is this box's binary k, no cargo\nmakepad 0.1\n"), "the box had it");
        assert_eq!(tool_how("devhub: kept the Relax binary k\nmakepad 0.1\n"), "built");
        assert_eq!(tool_how("devhub: this Relax binary is not kept: makepad.d names only 2 tracked files\n"), "built, not kept (makepad.d names only 2 tracked files)");
        assert_eq!(tool_how("devhub: kept the JIT binary k\n"), "built", "the word nodes say");
        assert_eq!(tool_how("devhub: this JIT binary is not kept: no cargo\n"), "built, not kept (no cargo)");
        let shard = |id: &str, granted: u64, ended: u64| CiShard { id: id.into(), node: "n".into(), log: "/nonexistent/x.log".into(), spans: vec![CiSpan { granted_ms: granted, ended_ms: ended, ..Default::default() }], ..Default::default() };
        let slow = slowest(&[shard("a", 1000, 2000), shard("b", 1000, 61_000), shard("never", 0, 5000)], 5);
        assert_eq!(slow, vec!["b 60 s on n: no step times in its log".to_string(), "a 1 s on n: no step times in its log".to_string()]);
    }

    /// A check moves between Linux hosts only while nothing it compiles names one.
    #[test]
    fn host_neutral_reads_the_whole_closure_and_doubts() {
        let neutral = |extra: &[(&str, &str)]| {
            let mut files = vec![
                ("Cargo.toml", "[workspace]\nmembers = [\"libs/a\", \"libs/b\"]\n"),
                ("libs/a/Cargo.toml", "[package]\nname = \"a\"\n[dev-dependencies]\nb = { path = \"../b\" }\n"),
                ("libs/a/src/lib.rs", "pub fn a() -> u64 { 1 }\n"),
                ("libs/b/Cargo.toml", "[package]\nname = \"b\"\n"),
                ("libs/b/src/lib.rs", ""),
            ];
            files.retain(|(p, _)| !extra.iter().any(|(e, _)| e == p));
            files.extend_from_slice(extra);
            host_neutral(&Tree::mem(files), &["a".to_string()])
        };
        assert!(neutral(&[]));
        let shared = ("libs/a/src/lib.rs", "#[path = \"../../../shared/t.rs\"]\nmod t;\n");
        assert!(neutral(&[shared, ("shared/t.rs", "")]));
        assert!(!neutral(&[shared, ("shared/t.rs", "use std::arch::x86_64::*;\n")]) && !neutral(&[shared]));
        for extra in [
            ("libs/b/src/lib.rs", "#[cfg(target_arch = \"x86_64\")]\nfn f() {}\n"),
            ("libs/a/src/lib.rs", "fn f(p: *const std::ffi::c_char) {}\n"),
            ("libs/b/build.rs", "fn main() {}\n"),
            ("libs/b/Cargo.toml", "[package]\nname = \"b\"\n[dependencies]\nx = \"1\"\n"),
            ("libs/b/Cargo.toml", "[package]\nname = \"b\"\n[target.x86_64-unknown-linux-gnu.dependencies]\n"),
        ] { assert!(!neutral(&[extra]), "{extra:?}"); }
        let tree = Tree::mem(vec![("Cargo.toml", "[workspace]\n")]);
        assert!(!host_neutral(&tree, &["gone".to_string()]) && !host_neutral(&tree, &[]));
    }

    /// Only the desktop has a display CI can use. The guest on a pool node
    /// can run the web and Android checks even when no Mac work is due.
    #[test]
    fn ci_boxes_separate_desktop_displays_from_linux_guest_checks() {
        use crate::lease::{exec::BoxLook, Caps, Role};
        let home = std::env::temp_dir().join(format!("devhub-ci-quiet-display-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        // Exercise the Linux WM-name gate on every host OS.
        let quiet = Caps {
            node: "c1".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            role: Some(Role::Pool),
            cores: 2,
            ram_gb: 4.0,
            ram_avail_gb: 4.0,
            display: (BoxLook::quiet().display)().flatten(),
            ..Default::default()
        };
        let bogus = Caps { node: "c2".into(), display: Some("wm:test".into()), ..quiet.clone() };
        let guest = Caps {
            node: "c3".into(), os: "makepados".into(), arch: "aarch64".into(), vm: vec!["linux-arm64".into()],
            features: vec!["vm-linux".into(), "git-blobs".into()], rustc: "1.100.0".into(),
            rust_targets: vec!["wasm32-unknown-unknown".into(), "aarch64-linux-android".into()], ..quiet.clone()
        };
        let unknown = Caps { node: "c5".into(), rustc: "".into(), ..guest.clone() };
        let bare = Caps { node: "c4".into(), vm: vec![], ..guest.clone() };
        let (c1_json, c2_json, c3_json, c4_json, c5_json) = (quiet.to_json(), bogus.to_json(), guest.to_json(), bare.to_json(), unknown.to_json());
        let ask: crate::lease::master::Ask = Arc::new(move |node: &str, service: &str, _: &str| match (node, service) {
            ("c1", "caps") => Ok(vec![c1_json.clone()]),
            ("c2", "caps") => Ok(vec![c2_json.clone()]),
            ("c3", "caps") => Ok(vec![c3_json.clone()]),
            ("c4", "caps") => Ok(vec![c4_json.clone()]),
            ("c5", "caps") => Ok(vec![c5_json.clone()]),
            (_, "policy") => Ok(vec!["{}".into()]),
            _ => Err(format!("unexpected {node} {service}")),
        });
        let leases = Arc::new(crate::lease::master::LeaseMaster::new(
            "mac", home.clone(), ask, Arc::new(|_| {}), Arc::new(|| 1), None, true,
        ));
        let ctx = Ctx {
            store: crate::state::Store::open(&home, "mac", Arc::new(|_| 0)).unwrap(),
            leases,
            machine: "mac".into(),
            monitor: crate::monitor::Monitor::start(&[]),
            repo: home.clone(),
            home: home.clone(),
        };
        ctx.leases.refresh(&[("c1".into(), "192.0.2.1:8797".into()), ("c2".into(), "192.0.2.2:8797".into()),
            ("c3".into(), "192.0.2.3:8797".into()), ("c4".into(), "192.0.2.4:8797".into()), ("c5".into(), "192.0.2.5:8797".into())]);
        let bs = boxes(&ctx);
        let c1 = bs.iter().find(|b| b.node == "c1").expect("quiet box in CI boxes");
        let c2 = bs.iter().find(|b| b.node == "c2").expect("control box in CI boxes");
        let smoke = Shard {
            id: "smoke:linux:apps/a".into(),
            kind: Kind::Ci,
            os: Os::Linux,
            gui: true,
            gpu: false,
            steps: Vec::new(),
            judge: Judge::Exit,
            est: 1.0,
            dirs: None,
            whole: false,
            cores: None,
        };
        assert!(
            c1.gui && ci_shows(&ctx, "c1") && c1.shown(ci_shows(&ctx, "c1")).fits(&smoke),
            "quiet box must take Linux smoke shards: {c1:?}, display={:?}",
            quiet.display,
        );
        assert!(
            !c2.gui && !c2.shown(ci_shows(&ctx, "c2")).fits(&smoke),
            "a non-makepad-wm Linux display must not count as gui: {c2:?}",
        );
        assert!(!bs.iter().any(|b| b.node == "c4" || b.node == "c5"), "no guest, or one of an unknown toolchain");
        let vm = bs.iter().find(|b| b.node == "c3").expect("Linux guest");
        assert!(!vm.fits(&smoke) && !vm.gui && !vm.gpu && !vm.ci);
        let t = tree();
        let mut shards = sweep_plan(&t, &|_| None, 0);
        arm_plan(&t, &mut shards, &super::super::arm::Decision { required: false, full: false, summary: String::new() });
        for id in ["check:wasm32-unknown-unknown", "check:aarch64-linux-android"] {
            let check = shards.iter().find(|s| s.id == id).unwrap();
            assert!(vm.fits(check) && c1.fits(check));
            assert_eq!(vm.needs(check), "os=linux,arch=aarch64");
            assert!(!BoxInfo { os: Os::Macos, ..c1.clone() }.fits(check), "a Mac's time is for what only it checks");
        }
        let taken = |b: &BoxInfo| shards.iter().filter(|s| b.fits(s)).map(|s| s.id.clone()).collect::<BTreeSet<_>>();
        assert_eq!(taken(vm), ["check:aarch64-linux-android", "check:wasm32-unknown-unknown"].map(String::from).into(), "only the targets its toolchain holds");
        assert!(taken(&BoxInfo { rust_targets: vec!["x86_64-pc-windows-gnu".into()], ..vm.clone() }).is_empty(), "a std alone makes no lib check of a target's");
        assert!(taken(&BoxInfo { rust_targets: Vec::new(), ..vm.clone() }).is_empty(), "a guest that names no target");
        drop(ctx);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A bench box takes only cross-target checks, its OS's shards no pool box can;
    /// those stay in a run with no arm64-relevant change (their proofs say whether they run).
    #[test]
    fn a_bench_box_takes_only_the_cross_target_checks() {
        let mac = |id: &str| Shard { id: id.into(), kind: Kind::Build, os: Os::Macos, gui: false, gpu: false, steps: Vec::new(), judge: Judge::Cargo, est: 1.0, dirs: None, whole: false, cores: None };
        let mut shards = vec![mac("check:aarch64-apple-ios"), mac("mjit"), Shard { os: Os::Linux, ..mac("test:a:lib") }];
        let skipped = arm_plan(&Tree::mem(Vec::new()), &mut shards, &super::super::arm::Decision { required: false, full: false, summary: String::new() });
        assert_eq!(skipped.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["mjit"]);
        assert_eq!(shards.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["check:aarch64-apple-ios", "test:a:lib"]);
        let bench = BoxInfo { node: "m".into(), os: Os::Macos, arch: "aarch64".into(), gui: true, gpu: true, ci: true, work: BoxWork::ChecksOnly, rust_targets: Vec::new() };
        let sh = |id: &str, kind: Kind| Shard { id: id.into(), kind, os: Os::Macos, gui: false, gpu: false, steps: Vec::new(), judge: Judge::Cargo, est: 1.0, dirs: None, whole: false, cores: None };
        assert!(bench.fits(&sh("check:aarch64-apple-ios", Kind::Build)));
        for other in ["smoke:macos:apps/x", "test:a:lib", "mjit"] {
            assert!(!bench.fits(&sh(other, Kind::Test)), "{other}");
        }
        assert!(BoxInfo { work: BoxWork::All, ..bench.clone() }.fits(&sh("test:a:lib", Kind::Test)));
        let hot = BoxInfo { work: BoxWork::DisplayOnly, ..bench };
        assert!(hot.fits(&sh("smoke:macos:apps/x", Kind::Test)));
        assert!(hot.fits(&Shard { gui: true, ..sh("gui:a", Kind::Test) }));
        assert!(!hot.fits(&Shard { os: Os::Linux, gui: true, ..sh("gui:a", Kind::Test) }));
        for other in ["check:aarch64-apple-ios", "mjit", "test:a:lib"] {
            assert!(!hot.fits(&sh(other, Kind::Build)), "{other}");
        }
    }

    fn replay_text(results: &[(usize, &str)]) -> String {
        let app = REPLAY_APPS[0];
        let mut text = String::new();
        for &(i, result) in results {
            text.push_str(&format!(r#"CI-REPLAY-STEP {{"v":1,"app":"{app}","id":"{i:064x}","result":"{result}","kind":"layout","rung":"applied","sha":"{i:040x}"}}"#));
            text.push('\n');
        }
        let count = |r| results.iter().filter(|(_, outcome)| *outcome == r).count();
        let (pass, fail, silent) = (count("pass"), count("fail"), count("silent"));
        let judged = pass + fail + silent;
        let pct = if judged == 0 { "n/a".into() } else { format!("{:.1}%", 100.0 * pass as f64 / judged as f64) };
        format!("{text}live_replay: {app} pass rate {pct} ({pass}/{judged} judged; {fail} fail, {silent} silent, {} skip, {} unreached; rungs {{}})", count("skip"), count("unreached"))
    }

    #[test]
    fn replay_only_previous_pass_to_fail_is_red() {
        let app = REPLAY_APPS[0];
        let outcomes = ["pass", "fail", "silent", "skip", "unreached"];
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for (i, prev) in outcomes.iter().enumerate() {
            for (j, next) in outcomes.iter().enumerate() {
                before.push((i * 5 + j, *prev));
                after.push((i * 5 + j, *next));
            }
        }
        before.push((30, "pass"));
        after.push((31, "fail"));
        let parse = |rows: &[(usize, &str)]| parse_replay_window(app, &replay_text(rows)).unwrap().unwrap();
        let (previous, current) = (parse(&before), parse(&after));
        let red = regressions(&previous, &current);
        assert_eq!(red.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), [format!("{:064x}", 1)], "only the overlapping pass to fail is red");
        let skipped = parse(&[(1, "skip")]);
        assert!(regressions(&previous, &skipped).is_empty() && regressions(&skipped, &current).is_empty());
        let text = replay_text(&after);
        let rate = text.lines().last().unwrap();
        assert_eq!(parse_replay_window(app, rate), Ok(None), "a rate alone is an old driver");
        let marker = text.lines().next().unwrap();
        for (input, reason) in [
            (format!("CI-REPLAY-STEP {{\n{text}"), "invalid marker JSON"),
            (text.replacen(r#""v":1"#, r#""v":"1""#, 1), "invalid marker version"),
            (text.replacen(r#""app":"#, r#""other":"#, 1), "invalid marker app"),
            (text.replacen(r#""id":"#, r#""other":"#, 1), "invalid marker id"),
            (text.replacen(r#""result":"pass""#, r#""result":"unknown""#, 1), "invalid marker result"),
            (text.replacen(r#""kind":"layout""#, r#""kind":"" "#, 1), "invalid marker kind"),
            (text.replacen(r#""rung":"#, r#""other":"#, 1), "invalid marker rung"),
            (text.replacen(r#""sha":""#, r#""sha":"g"#, 1), "invalid marker sha"),
            (format!("{}\n{text}", marker.replace("layout", "other")), "conflicting duplicate id"),
            (text.replace("6 fail,", "5 fail,"), "tally mismatch"),
            (text.replace(" pass rate ", " other rate "), "missing app pass rate"),
            (text.replace(')', ""), "invalid pass rate line"),
            (format!("{}\n{text}", marker.replace("applied", "other")), "conflicting duplicate id"),
            (text.replace('%', "0%"), "rate mismatch"),
            (replay_text(&[(1, "skip")]).replace("n/a", "0%"), "rate mismatch"),
        ] {
            assert_eq!(parse_replay_window(app, &input), Err(reason), "{reason}");
        }
        let foreign = marker.replace(&format!("{:064x}", 0), &format!("{:064x}", 99));
        let mixed = format!("{marker}\n{}\n{}\n{text}", foreign.replace(app, "other"), foreign.replace(r#""v":1"#, r#""v":2"#));
        assert_eq!(parse_replay_window(app, &mixed), Ok(Some(current)), "duplicate markers, other apps and other versions add no rows");
        assert_eq!(parse_replay_window(app, &text.replace(app, "other")), Ok(None), "other apps are quiet");
    }

    #[test]
    fn replay_bucket_lists_regressions_and_passes() {
        let app = REPLAY_APPS[0];
        let tip = Pair::new(&"a".repeat(40), &"b".repeat(40));
        let dir = std::env::temp_dir().join(format!("devhub-replay-bucket-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("live-replay.log");
        let bucket = dir.join("ci.log");
        let rows = |results: &[(usize, &str)]| -> ReplayWindow {
            parse_replay_window(app, &replay_text(results)).unwrap().unwrap().into_iter()
                .map(|(id, row)| (id.chars().rev().collect(), row)).collect()
        };
        let previous = rows(&[(1, "pass"), (2, "pass"), (3, "fail")]);
        let window = rows(&[(1, "fail"), (2, "pass"), (3, "fail"), (4, "fail")]);
        let reds = regressions(&previous, &window);
        let red = format!("replay:{app}:100000000000");
        let green = format!("replay:{app}:200000000000");
        let line = format!("CI-FAILED {red}: pass -> fail (layout) at 0000000000");
        std::fs::write(&log, &line).unwrap();
        std::fs::write(dir.join(format!("replay-window-{app}.json")), replay_rows(&window).to_json()).unwrap();
        let leg = crate::state::Leg { name: REPLAY.into(), state: "fail".into(), log: log.display().to_string().into(),
            errors: vec![line], ..Default::default() };
        for run_red in [false, true] {
            write_replay_reds(&log, app, &tip, run_red, &reds).unwrap();
            let outcome = bucket_log(&tip, Verdict::Fail, std::slice::from_ref(&leg), &bucket);
            let expected = if run_red { vec![REPLAY.to_string(), red.clone()] } else { vec![red.clone()] };
            assert_eq!(outcome.failing, expected);
            let text = std::fs::read_to_string(&bucket).unwrap();
            assert_eq!(text.lines().filter_map(|l| l.strip_prefix("GATEUNIT fail ")).collect::<Vec<_>>(), expected);
            assert_eq!(text.lines().filter_map(|l| l.strip_prefix("GATEUNIT ok ")).collect::<Vec<_>>(), [green.as_str()]);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replay_flip_clears_only_its_step() {
        let dir = std::env::temp_dir().join(format!("devhub-replay-flip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let app = REPLAY_APPS[0];
        let tip = Pair::new(&"a".repeat(40), &"b".repeat(40));
        let newer = Pair::new(&tip.work, &"c".repeat(40));
        let red = |hex: &str| Regression { id: hex.repeat(64), kind: "layout".into(), sha: hex.repeat(40) };
        let (x, y) = (red("1"), red("2"));
        let log = dir.join("replay.log");
        let kept = dir.join("replay.log.first");
        let check = |pair: &Pair, outcome: &str, first: &[Regression]| {
            let lines: Vec<_> = first.iter().map(|r| r.line(app)).collect();
            std::fs::write(&kept, format!("{}\n", lines.join("\n"))).unwrap();
            let mut attempt = CiShard { at: pair.clone(), log: log.display().to_string().into(), failed_on: "first".into(), errors: lines, granted_ms: 1, ..Default::default() };
            let mut window = ReplayWindow::new();
            let mut reds = Vec::new();
            for r in first {
                if outcome != "absent" {
                    window.insert(r.id.clone(), ReplayRow::checked(&r.id, outcome, &r.kind, &r.sha).unwrap());
                    if outcome == "fail" { reds.push(r.clone()); }
                }
            }
            let mut errors = reds.iter().map(|r| format!("{}\n", r.line(app))).collect();
            settle_replay_retry(&dir, ReplayReds { app: app.into(), at: tip.clone(), run_red: false, reds: first.to_vec() }, &mut attempt,
                Some(&window), &mut reds, &mut errors, |e| panic!("{e}"));
            (reds.len(), errors, attempt.errors)
        };
        for pair in [&tip, &newer] {
            for result in ["absent", "silent", "skip", "unreached", "fail"] {
                let (n, errors, _) = check(pair, result, std::slice::from_ref(&x));
                assert_eq!(n, 1, "{result} keeps the red");
                assert!(errors.contains(&x.line(app)), "{errors}");
                if result != "fail" { assert!(errors.contains(&format!("the second box gave no result for it ({result}): fix the replay, not the app")), "{errors}"); }
            }
        }
        let (n, _, kept_errors) = check(&newer, "pass", std::slice::from_ref(&x));
        assert_eq!(n, 0, "the newer-tip pass stands");
        let line = format!("{}; passed at a newer tip {}: not a same-tip flip", x.line(app), newer.short());
        assert_eq!(kept_errors, [line.as_str()]);
        assert!(std::fs::read_to_string(&kept).unwrap().lines().any(|l| l == line));
        assert!(!dir.join("intermittent.jsonl").exists(), "no result and newer-tip passes create no intermittent");
        let (n, _, _) = check(&tip, "pass", &[x.clone(), y.clone()]);
        assert_eq!(n, 0, "same-tip passes stand");
        let clear = |r: &Regression| crate::bucket::clear_intermittent(&dir, &r.key(app));
        assert!(clear(&x).contains("cleared "), "X is open after its same-tip flip");
        assert!(clear(&x).contains("no open"), "clear closes X");
        assert!(clear(&y).contains("cleared "), "clearing X leaves Y open");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replay_retry_and_resume_use_original_predecessor() {
        let app = REPLAY_APPS[0];
        let home = std::env::temp_dir().join(format!("devhub-replay-compare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let run = |n: u64| CiRun { id: format!("run-{n}").into(), rotation: 0, pair: Pair::new("work", "main"), started_ms: n, ended_ms: n + 1,
            verdict: "ok".into(), shards: vec![CiShard { id: REPLAY.into(), state: "ok".into(), ..Default::default() }].into(), ..Default::default() };
        let parse = |rows: &[(usize, &str)]| parse_replay_window(app, &replay_text(rows)).unwrap().unwrap();
        let first = parse(&[(1, "pass"), (2, "skip")]);
        let failed = parse(&[(1, "fail"), (2, "pass")]);
        let next = parse(&[(2, "fail")]);
        let mut ci = Ci::default();
        let advance = |ci: &Ci, r: &CiRun| advance_replay(&home, ci, r).unwrap();
        let pin = |ci: &Ci, r: &CiRun| replay_predecessor(&home, ci, &r.id, app).unwrap();
        let remember = |r: &CiRun, window: Option<&ReplayWindow>| remember_replay(&home, &r.id, app, window).unwrap();
        let (seed, retried, other, rollback, after) = (run(1), run(2), run(3), run(4), run(5));
        remember(&seed, Some(&first));
        assert!(advance(&ci, &seed));
        ci.runs.push(seed.clone());
        let original = pin(&ci, &retried);
        assert_eq!(regressions(&original, &failed).len(), 1, "first box sees the regression");
        remember(&retried, Some(&failed));
        assert_eq!(pin(&ci, &other), first, "an attempt alone cannot advance the rolling snapshot");
        assert_eq!(pin(&ci, &CiRun { sweep: true, id: "earlier-sweep".into(), ..run(0) }), first, "pin at shard start, even in a sweep that began before the snapshot");
        assert_eq!(regressions(&pin(&ci, &retried), &failed).len(), 1, "a second box sees the same red");
        let marked = format!("{}\nCI-NO-VERDICT nothing replayable", replay_text(&[(2, "skip")]));
        let tree = Tree::mem(vec![("tools/run/fixture/live_replay.py", "")]);
        let replay = live_replays(&tree, &|_| None, 0).into_iter().find(|s| s.id == REPLAY).unwrap();
        let (neutral, why) = step_exit(&replay, replay.steps.len() - 1, 0, &marked, &[]);
        assert_eq!(neutral, NO_VERDICT);
        let rows = parse_replay_window(app, &marked).unwrap();
        let retry = judge_replay(app, &marked, neutral, &original, rows.as_ref());
        remember(&retried, retry.and(rows.as_ref()));
        let failed_on_first = CiShard { failed_on: "first".into(), failed_why: "regression".into(), ..Default::default() };
        let mut retried = retried;
        retried.shards[0].state = no_verdict_on_second_box(&failed_on_first, "second", &why).0.into();
        assert_eq!(retried.shards[0].state, "fail", "the first failure stands");
        assert!(advance(&ci, &retried));
        ci.runs.push(retried.clone());
        assert_eq!(pin(&ci, &retried), original, "a restarted master reads the original pin");
        assert!(!advance(&ci, &retried), "re-finishing a run is idempotent");
        assert!(!advance(&ci, &seed), "a late older completion cannot overwrite the snapshot");
        assert_eq!(regressions(&pin(&ci, &rollback), &next).len(), 1, "the pass on the first box stands after the second box gave no verdict");
        ci.runs.push(rollback.clone()); // the previous master did not write a snapshot
        assert!(pin(&ci, &after).is_empty(), "a newer judged run makes the snapshot stale");
        remember(&after, Some(&failed));
        remember(&after, Some(&next));
        assert!(advance(&ci, &after));
        assert_eq!(pin(&ci, &run(6)), next, "the last valid attempt supplies the whole window");
        for excluded in [CiRun { sweep: true, ..run(7) }, CiRun { dry: true, ..run(7) }, CiRun { id: "run-7-probe".into(), ..run(7) },
            CiRun { ended_ms: 0, ..run(7) }, CiRun { critical: ENDED_WITH_MASTER.into(), ..run(7) }] {
            assert!(!advance(&ci, &excluded), "only a completed rolling run advances the snapshot");
        }
        assert!(advance(&ci, &run(7)), "a completed old driver resets its app");
        assert!(pin(&ci, &run(8)).is_empty(), "the next valid run seeds");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn steps_are_judged_by_exit_warnings_and_error_counts() {
        assert_eq!(judge(Judge::Exit, "x", 1, "").0, false);
        // a fixture's failed rows, by its CI-FAILED lines: their ids, once each, in its summary
        let kinds = "type_error  refused  yes  w4/pkg/src/kinds.rs:178:26: E0308: mismatched types\nCI-FAILED cache_warm_const_edit/const_assoc: RESTART, MUST LAND 308 ms\nCI-FAILED live_closure_owner_app: exit 1: boom\nCI-FAILED cache_warm_const_edit/const_assoc: again\n";
        assert_eq!(failed_rows(kinds), ["cache_warm_const_edit/const_assoc", "live_closure_owner_app"]);
        assert_eq!(judge(Judge::Exit, "python3 live_kinds.py", 1, kinds), (false, "python3 live_kinds.py: exit 1: cache_warm_const_edit/const_assoc, live_closure_owner_app".to_string()));
        assert_eq!(super::super::ci_status::error_lines(kinds), ["CI-FAILED cache_warm_const_edit/const_assoc: RESTART, MUST LAND 308 ms", "CI-FAILED live_closure_owner_app: exit 1: boom", "CI-FAILED cache_warm_const_edit/const_assoc: again"], "a refused edit's rustc error, there by design, is none of the leg's errors");
        assert!(!judge(Judge::Tests, "x", 0, "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 1 ignored; 0 measured\n").0);
        assert!(judge(Judge::Tests, "x", 0, "test result: ok. 0 passed; 0 failed\ntest result: ok. 3 passed; 0 failed\n").0);
        assert!(!judge(Judge::Tests, "cargo test --release -p x", 101, "test result: ok. 3 passed; 0 failed\nerror: could not compile `x`\n").0);
        assert_eq!(judge(Judge::Report, "x", 3, "a\nlive_replay: app pass rate 90.0%\n"), (true, "live_replay: app pass rate 90.0%".to_string()));
        assert_eq!(judge(Judge::Report, "x", 1, "").0, false);
        let tree = Tree::mem(vec![("tools/run/fixture/live_replay.py", "")]);
        let replay = live_replays(&tree, &|_| None, 0).into_iter().find(|s| s.id == REPLAY).unwrap();
        let build = replay_text(&[(2, "fail")]);
        let command = replay_text(&[(1, "fail")]);
        let log = format!("{build}\n== exit 0\n{command}\n== replay-output {}\n== exit 3\n", command.len());
        assert_eq!(replay_command_output(&log), Some(command.as_str()), "a followed command has no header; build output stays outside the window");
        let previous = parse_replay_window(REPLAY_APPS[0], &replay_text(&[(1, "pass")])).unwrap().unwrap();
        let output = replay_command_output(&log).unwrap();
        let report = judge_replay(REPLAY_APPS[0], output, "ok", &previous, parse_replay_window(REPLAY_APPS[0], output).unwrap().as_ref()).unwrap();
        assert_eq!(report.state, "fail");
        assert_eq!(super::super::ci_status::error_lines(&report.errors), ["CI-FAILED replay:makepad-app-storybook:000000000000: pass -> fail (layout) at 0000000000"]);
        assert_eq!(replay_command_output(&format!("{log}{}", report.errors)), Some(command.as_str()), "re-finishing preserves the final command boundary");
        assert!(replay_command_output(&log.replace("== exit 3", "== exit 130")).is_none(), "an aborted command contributes no window");
        let marked = "CI-NO-VERDICT earlier reason\nCI-NO-VERDICT nothing replayable\nCI-NO-VERDICT   \n";
        let final_step = |code, text: &str, failed: &[String]| {
            let result = step_exit(&replay, 1, code, text, failed);
            let end = if result.0 == "ok" { finished_steps(replay.steps.len(), failed) } else { result };
            judge_replay(REPLAY_APPS[0], text, end.0, &ReplayWindow::new(), parse_replay_window(REPLAY_APPS[0], text).unwrap().as_ref()).map_or(end, |j| (j.state, j.rate.into()))
        };
        assert_eq!(final_step(0, marked, &[]), (NO_VERDICT, "nothing replayable".into()));
        let text = replay_text(&[(1, "fail")]);
        let rate = text.lines().last().unwrap();
        assert_eq!(final_step(3, &text, &[]), ("ok", rate.into()), "a completed replay keeps its pass rate");
        assert_eq!(final_step(0, rate, &[]), ("ok", rate.into()), "old output keeps its rate too");
        assert_eq!(final_step(1, rate, &[]).0, "fail", "a rate cannot turn exit 1 green");
        let (state, build_error) = step_exit(&replay, 0, 1, "", &[]);
        assert_eq!(state, "fail");
        assert_eq!(final_step(0, marked, std::slice::from_ref(&build_error)), ("fail", build_error));
        assert_eq!(step_exit(&replay, 0, 0, marked, &[]).0, "ok", "only the last step may declare no verdict");
        for (code, text) in [(0, ""), (0, "CI-NO-VERDICT   "), (3, marked)] {
            assert_eq!(final_step(code, text, &[]), ("ok", "2 steps ok".into()));
        }
        assert!(judge(Judge::Cargo, "x", 0, "warning: unused manifest key\n    Finished").0);
        assert!(!judge(Judge::Cargo, "x", 0, "src/a.rs:3:9: warning: unused variable: `x`\n").0);
        assert!(!judge(Judge::Check, "x", 0, "relax check: 1193 body owners of the checked crates, 9 compiled in all, 2 errors\n").0);
        assert!(judge(Judge::Check, "x", 0, "relax check: 1193 body owners, 9 compiled in all, 0 errors\n").0);
        let warned = "/t/platform/src/remote_core.rs:92:8: warning: function `end_fields` is never used [dead_code]\nrelax check: 6435 body owners of the checked crates, 204 compiled in all, 0 errors\n";
        assert_eq!(judge(Judge::Check, "check makepad-platform", 0, warned), (false, "check makepad-platform: 1 warning".to_string()));
    }

    #[test]
    fn boxes_take_what_fits_and_the_critical_path_is_the_last_box() {
        let lin = BoxInfo { node: "node-a".into(), os: Os::Linux, arch: "x86_64".into(), gui: false, gpu: true, ci: true, work: BoxWork::All, rust_targets: Vec::new() };
        let win = BoxInfo { node: "node-b".into(), os: Os::Windows, arch: "x86_64".into(), gui: true, gpu: true, ci: true, work: BoxWork::All, rust_targets: Vec::new() };
        let sh = |os, gui| Shard { id: "s".into(), kind: Kind::Build, os, gui, gpu: false, steps: Vec::new(), judge: Judge::Exit, est: 1.0, dirs: None, whole: false, cores: None };
        assert!(lin.fits(&sh(Os::Linux, false)) && !lin.fits(&sh(Os::Any, true)) && !win.fits(&sh(Os::Any, true)) && win.fits(&sh(Os::Windows, false)));
        let shard = |id: &str, spans: Vec<(&str, u64, u64, u64)>| CiShard { id: id.into(), spans: spans.into_iter().map(|(n, a, g, e)| CiSpan { node: n.into(), asked_ms: a, granted_ms: g, ended_ms: e }).collect(), ..Default::default() };
        let state = vec![
            shard("s0", vec![("node-a", 1000, 1000, 31_000)]),
            // asked on one box, never granted: it went to another
            shard("s1", vec![("node-a", 31_000, 0, 41_000), ("node-a", 41_000, 41_000, 61_000)]),
            shard("s2", vec![("node-c", 0, 0, 5000), ("node-c", 5000, 11_000, 71_000)]),
            shard("kept", Vec::new()),
        ];
        let (crit, boxes, fleet) = critical(&state, 1000, 81_000);
        assert_eq!(crit, "node-c ends at 70 s: s2 60 s");
        assert_eq!(boxes, vec!["node-a 50 s busy, 2 shards, 10 s queued", "node-c 60 s busy, 1 shards, 11 s queued"]);
        assert_eq!(fleet, "wall 80 s: 110 s on 2 boxes (1.6 at once), 21 s queued for leases, 10 s with nothing on any box");
        assert_eq!(groups(vec![("a".into(), 30.0), ("b".into(), 30.0), ("c".into(), 30.0)], 60.0), vec![vec!["a".to_string(), "b".into()], vec!["c".into()]]);
    }

    /// A shard whose box went down before any master kept its caps names that box, from the run
    /// that last ran the shard there: "box down: <box>", not "none is set up" (11-08 to 11-10).
    #[test]
    fn a_shard_names_the_down_box_it_last_ran_on() {
        let home = std::env::temp_dir().join(format!("devhub-ci-last-ran-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let leases = Arc::new(crate::lease::master::LeaseMaster::new("mac", home.clone(), Arc::new(|_: &str, _: &str, _: &str| Err("no nodes".to_string())), Arc::new(|_| {}), Arc::new(|| 1), None, true));
        let ctx = Ctx { store: crate::state::Store::open(&home, "mac", Arc::new(|_| 0)).unwrap(), leases, machine: "mac".into(), monitor: crate::monitor::Monitor::start(&[]), repo: home.clone(), home: home.clone() };
        ctx.leases.refresh(&[("node-d".to_string(), "192.0.2.4".to_string())]);
        let ran = |id: &str, node: &str| CiShard { id: id.into(), state: "fail".into(), node: node.into(), ..Default::default() };
        ctx.store.update(|d| {
            d.ci.runs.push(CiRun { id: "A".into(), started_ms: 1_794_013_200_000, shards: vec![ran("smoke:linux:apps/wm", "node-d"), ran("smoke:linux:apps/x", "node-gone")].into(), ..Default::default() });
            d.ci.runs.push(CiRun { id: "B".into(), started_ms: 1_794_099_600_000, shards: vec![ran("smoke:linux:apps/wm", "")].into(), ..Default::default() });
        }).unwrap();
        assert_eq!(last_ran_down(&ctx, "smoke:linux:apps/wm").as_deref(), Some("node-d (it ran this shard last 11-07 01:00Z)"), "the newest run that gave it a box");
        assert_eq!(last_ran_down(&ctx, "smoke:linux:apps/x"), None, "a box no longer in the fleet");
        assert_eq!(last_ran_down(&ctx, "smoke:linux:apps/new"), None, "a shard that never ran");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_shard_no_box_can_take_waits_or_says_why() {
        let sh = Shard { id: "s".into(), kind: Kind::Build, os: Os::Macos, gui: false, gpu: false, steps: Vec::new(), judge: Judge::Exit, est: 1.0, dirs: None, whole: false, cores: None };
        let mac = BoxInfo { node: "node-d".into(), os: Os::Macos, arch: "aarch64".into(), gui: true, gpu: true, ci: true, work: BoxWork::All, rust_targets: Vec::new() };
        let wait = CiShard::default();
        const NONE: Away<'static> = Away { down: &[], off: &[], remembered: &[] };
        let down = ["node-d (since 11-07 16:27Z)".to_string()];
        // a master that just started has not heard its boxes: no box is gone
        assert_eq!(no_box(&sh, &wait, &[], &NONE, &[], Duration::from_secs(3600), false, false), None);
        // Heard, no fitting capacity now or soon: no wait, and the gap is explicit.
        let (state, why) = no_box(&sh, &wait, &[], &NONE, &[], Duration::ZERO, true, false).unwrap();
        assert_eq!((state, why.as_str()), (crate::state::NOT_RUN, "no CI box takes macos: none is set up"));
        let display = Shard { id: "smoke:macos:apps/x".into(), ..sh.clone() };
        let (state, why) = no_box(&display, &wait, &[], &Away { off: &["node-d", "node-e"], ..NONE }, &[], Duration::ZERO, true, false).unwrap();
        assert_eq!((state, why.as_str()), (crate::state::NOT_RUN, "no CI box takes macos with a display: node-d, node-e dev off"));
        // its box went down before this master started: it does not wait for it, and says which
        let (state, why) = no_box(&display, &wait, &[], &Away { remembered: &down, ..NONE }, &[], Duration::ZERO, true, false).unwrap();
        assert_eq!((state, why.as_str()), (crate::state::NOT_RUN, "no CI box takes macos with a display: box down: node-d (since 11-07 16:27Z)"));
        // every box of its kind said it cannot run it: a failure that names them
        let unfit = CiShard { summary: "unfit: xcheck x: no nightly".into(), lost: vec![("node-d".into(), LOST_TRIES)], ..Default::default() };
        let (state, why) = no_box(&sh, &unfit, &[&mac], &NONE, &[], Duration::ZERO, true, false).unwrap();
        assert_eq!((state, why.as_str()), ("fail", "no box can run it (node-d): unfit: xcheck x: no nightly"));
        // ... unless a box that may be able to is away: it gets its time
        assert_eq!(no_box(&sh, &unfit, &[&mac], &NONE, &[], Duration::ZERO, true, true), None);
        assert_eq!(no_box(&sh, &unfit, &[&mac], &NONE, &[], NO_BOX_WAIT, true, true).unwrap().0, "fail");
        // the box is out of the run, or the shard's first failure has no second box
        assert_eq!(no_box(&sh, &wait, &[&mac], &NONE, &["node-d".to_string()], Duration::ZERO, true, false).unwrap().0, "incomplete");
        let failed = CiShard { failed_on: "node-d".into(), failed_why: "exit 1".into(), ..Default::default() };
        assert_eq!(no_box(&sh, &failed, &[], &NONE, &[], Duration::ZERO, true, false), Some(("fail", "exit 1".to_string())));
        // the box of its kind is down: it waits for it a while, then does not run this round
        assert_eq!(no_box(&sh, &wait, &[], &Away { down: &down, ..NONE }, &[], Duration::from_secs(60), true, true), None);
        let (state, why) = no_box(&sh, &wait, &[], &Away { down: &down, ..NONE }, &[], NO_BOX_WAIT, true, true).unwrap();
        assert_eq!((state, why.as_str()), ("incomplete", "box down: node-d (since 11-07 16:27Z), not back in 15 min"));
        let dir = std::env::temp_dir().join(format!("devhub-ci-box-down-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // only ever asked for there (its asks withdrawn as the box went down): it did not run
        let asked = CiShard { state: state.into(), summary: why, log: dir.join("s.log").to_string_lossy().into_owned().into(), spans: vec![CiSpan { node: "node-d".into(), asked_ms: 1, granted_ms: 0, ended_ms: 2 }], ..Default::default() };
        did_not_run(&asked, false).unwrap();
        assert_eq!(std::fs::read_to_string(asked.log.as_str()).unwrap(), "did not run: box down: node-d (since 11-07 16:27Z), not back in 15 min\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_script_can_pin_its_os() {
        assert_eq!(pinned_os("// a comment\n// ci os: linux\nnil\n"), Some(Os::Linux));
        assert_eq!(pinned_os("nil\n"), None);
    }

    #[test]
    fn the_target_matrix_matches_cargo_makepad() {
        let source = include_str!("../../../../tools/cargo_makepad/src/check/mod.rs");
        let table = source.split_once("const TOOLCHAINS:").unwrap().1.split_once("= [").unwrap().1.split_once("];").unwrap().0;
        let table = table.lines().map(|line| line.split("//").next().unwrap()).collect::<Vec<_>>().join("\n");
        let rows: Vec<(String, String, String)> = table.split('(').skip(1).map(|tuple| {
            let fields: Vec<&str> = tuple.split_once(')').unwrap().0.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
            assert_eq!(fields.len(), 3);
            (fields[0].trim_matches('"').to_string(), fields[1].strip_prefix("BuildTy::").unwrap().to_string(), fields[2].strip_prefix("Platform::").unwrap().to_lowercase())
        }).collect();
        let mirror: Vec<(String, String, String)> = TARGETS.iter().map(|(target, build, platform)| {
            let build = match build {
                Build::Bin => "Binary",
                Build::Lib => "Lib",
                Build::Std => "BinaryBuildStd",
            };
            (target.to_string(), build.to_string(), platform.to_string())
        }).collect();
        assert_eq!(rows, mirror, "update the target matrix with cargo_makepad");
    }

    #[test]
    fn a_package_is_checked_only_on_the_platforms_it_declares() {
        let script = |package: &str| format!("ci.check_targets({{packages: [\"{package}\"] targets: ci.host.targets}})\n");
        let (wm, flow, calc, typo) = (script("wm"), script("flow"), script("calc"), script("typo"));
        let t = Tree::mem(vec![
            ("apps/wm/Cargo.toml", "[package]\nname = \"wm\"\n[package.metadata.makepad]\nplatforms = [\"desktop\"]\n"),
            ("apps/wm/ci.splash", wm.as_str()),
            ("apps/flow/Cargo.toml", "[package]\nname = \"flow\"\n[package.metadata.makepad]\nplatforms = [\"desktop\", \"mobile\"]\n"),
            ("apps/flow/ci.splash", flow.as_str()),
            ("apps/calc/Cargo.toml", "[package]\nname = \"calc\"\n"),
            ("apps/calc/ci.splash", calc.as_str()),
            ("apps/typo/Cargo.toml", "[package]\nname = \"typo\"\n[package.metadata.makepad]\nplatforms = [\"browser\"]\n"),
            ("apps/typo/ci.splash", typo.as_str()),
        ]);
        let (_, scripts) = discover(&t);
        let m = matrix(&t, &scripts);
        let at = |target: &str| m[target].iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(at("x86_64-pc-windows-gnu"), ["calc", "flow", "typo", "wm"]);
        assert_eq!(at("aarch64-linux-android"), ["calc", "flow", "typo"]);
        assert_eq!(at("wasm32-unknown-unknown"), ["calc", "typo"]);
    }

    #[test]
    fn every_smoke_gets_judged_in_the_gate_and_the_sweep() {
        let t = tree();
        for shards in [plan(&t, &|_| None, 0), sweep_plan(&t, &|_| None, 0)] {
            let (smokes, others): (Vec<&Shard>, Vec<&Shard>) = shards.iter().partition(|s| s.id.starts_with("smoke:"));
            assert!(!smokes.is_empty());
            assert!(smokes.iter().all(|s| saves_grabs(s)));
            assert!(!others.iter().any(|s| saves_grabs(s)));
        }
    }

    #[test]
    fn a_tree_from_before_ci_leg_plans_no_smokes() {
        let t = Tree::mem(vec![("Cargo.toml", "[workspace]\nmembers = [\"apps/*\"]\n"), ("apps/calc/Cargo.toml", "[package]\nname = \"makepad-app-calc\"\n"), ("apps/calc/src/main.rs", ""), ("apps/calc/ci.splash", "nil\n")]);
        assert!(plan(&t, &|_| None, 0).iter().all(|s| !s.gui));
        assert!(plan(&tree(), &|_| None, 0).iter().any(|s| s.gui));
    }

    #[test]
    fn the_ci_buckets_last_run_and_an_adopted_verdict_come_from_its_rolling_runs() {
        let pair = |c: &str| Pair::new(&c.repeat(40), &"c".repeat(40));
        let run = |id: &str, p: &Pair, started_ms: u64, verdict: &str| CiRun { id: id.into(), pair: p.clone(), started_ms, ended_ms: started_ms + 10, verdict: verdict.into(), ..Default::default() };
        let mut d = crate::state::Doc::default();
        assert_eq!(last_rolling(&d), None);
        d.ci.runs.push(run("128", &pair("a"), 100, "ok"));
        // a calling checkout's run and the sweep are not the bucket's
        d.ci.runs.push(CiRun { dry: true, checkout: "/co".into(), ..run("dry", &pair("b"), 200, "fail") });
        d.ci.runs.push(CiRun { sweep: true, ..run("sweep", &pair("b"), 300, "ok") });
        assert_eq!(last_rolling(&d), Some((100, pair("a"))));
        // one in flight (resumed after a master restart) is the newest
        d.ci.run = Some(run("129", &pair("d"), 400, "running"));
        assert_eq!(last_rolling(&d), Some((400, pair("d"))));
        // adopted: the run of the tip that started since the bucket asked, once it has a verdict
        assert!(judged(&d.ci, &pair("d"), 390).is_none(), "still running");
        let mut done = d.ci.run.take().unwrap();
        done.verdict = "fail".into();
        d.ci.runs.push(done);
        assert_eq!(judged(&d.ci, &pair("d"), 390).map(|r| r.id.as_str()), Some("129"));
        assert!(judged(&d.ci, &pair("d"), 401).is_none(), "a run before the bucket's ask is not its");
        assert!(judged(&d.ci, &pair("a"), 0).is_some() && judged(&d.ci, &pair("b"), 0).is_none());
        d.ci.runs.push(run("130", &pair("e"), 500, "incomplete"));
        assert_eq!(judged(&d.ci, &pair("e"), 0).map(|r| r.id.as_str()), Some("130"), "incomplete finishes the adopted attempt");
        d.ci.runs.push(CiRun { critical: ENDED_WITH_MASTER.into(), ..run("131", &pair("f"), 600, "incomplete") });
        assert!(judged(&d.ci, &pair("f"), 0).is_none(), "a run ended with its master runs again");
    }

    /// The JIT legs and a lane's JIT pin skip a pair whose JIT inputs did not change: a document no
    /// source of its crate names is none, as for proofs.
    #[test]
    fn a_document_no_source_names_leaves_the_jit_unchanged() {
        let repo = std::env::temp_dir().join(format!("devhub-ci-jit-docs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(repo.join("tools/run/src")).unwrap();
        let git = |args: &[&str]| {
            let o = std::process::Command::new("git").current_dir(&repo).args(args).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let commit = |what: &str| {
            git(&["add", "-A"]);
            git(&["commit", "-q", "-m", what]);
            Pair::new(&git(&["rev-parse", "HEAD"]), "")
        };
        let write = |p: &str, t: &str| std::fs::write(repo.join(p), t).unwrap();
        write("tools/run/Cargo.toml", "[package]\nname = \"makepad-run\"\n");
        write("tools/run/src/main.rs", "const CREDITS: &str = include_str!(\"../CREDITS.md\");\n");
        write("tools/run/README.md", "old\n");
        write("tools/run/CREDITS.md", "old\n");
        git(&["init", "-q", "-b", "work"]);
        git(&["config", "user.name", "CI Test"]);
        git(&["config", "user.email", "ci@example.invalid"]);
        let mut at = commit("old");
        let mut changed = |p: &str| {
            write(p, &format!("{}\n", std::fs::read_to_string(repo.join(p)).unwrap()));
            let next = commit(p);
            let jit = Inputs::between(&repo, &at, &next).unwrap().jit_changed;
            at = next;
            jit
        };
        assert!(!changed("tools/run/README.md"), "a readme nothing includes");
        assert!(changed("tools/run/CREDITS.md"), "a document its source includes");
        assert!(changed("tools/run/src/main.rs"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A sweep started behind a newer rolling run runs its legs on that run's pair with that
    /// run's Cargo.lock: a box that ran that run has that tree built and builds nothing new. A leg
    /// whose crate is gone there keeps the sweep's pair, as does a sweep the rolling run is not
    /// newer than. A proof names the pair its legs ran; targets that ran at different inputs
    /// prove nothing.
    #[test]
    fn a_sweep_leg_takes_the_newest_rolling_runs_pair_and_lock() {
        let home = std::env::temp_dir().join(format!("devhub-ci-sweep-leg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let repo = home.join("tree");
        std::fs::create_dir_all(repo.join("libs/a/src")).unwrap();
        std::fs::create_dir_all(repo.join("libs/gone")).unwrap();
        let git = |args: &[&str]| {
            let o = std::process::Command::new("git").current_dir(&repo).args(args).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let commit = |what: &str| {
            git(&["add", "-A"]);
            git(&["commit", "-q", "-m", what]);
            Pair::new(&git(&["rev-parse", "HEAD"]), "")
        };
        std::fs::write(repo.join("libs/a/Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        std::fs::write(repo.join("libs/a/src/lib.rs"), "// old\n").unwrap();
        std::fs::write(repo.join("libs/gone/Cargo.toml"), "[package]\nname = \"gone\"\n").unwrap();
        git(&["init", "-q", "-b", "work"]);
        git(&["config", "user.name", "CI Test"]);
        git(&["config", "user.email", "ci@example.invalid"]);
        let old = commit("old");
        std::fs::write(repo.join("libs/a/src/lib.rs"), "// new\n").unwrap();
        std::fs::remove_dir_all(repo.join("libs/gone")).unwrap();
        let new = commit("new");
        std::fs::write(repo.join("libs/a/src/lib.rs"), "// newer\n").unwrap();
        let newer = commit("newer");
        let leases = Arc::new(crate::lease::master::LeaseMaster::new("mac", home.clone(), Arc::new(|_: &str, _: &str, _: &str| Err("no nodes".to_string())), Arc::new(|_| {}), Arc::new(|| 1), None, true));
        let ctx = Ctx { store: crate::state::Store::open(&home, "mac", Arc::new(|_| 0)).unwrap(), leases, machine: "mac".into(), monitor: crate::monitor::Monitor::start(&[]), repo: repo.clone(), home: home.clone() };
        // the rolling run of `new`, with the Cargo.lock it shipped
        let lock = "[[package]]\nname = \"a\"\nversion = \"0.1.0\"\n";
        std::fs::create_dir_all(ctx.logs("ci").join("R")).unwrap();
        std::fs::write(ctx.logs("ci").join("R/Cargo.lock"), lock).unwrap();
        ctx.store.update(|d| d.ci.runs.push(CiRun { id: "R".into(), pair: new.clone(), started_ms: 10, ended_ms: 20, verdict: "ok".into(), ..Default::default() })).unwrap();
        let dir = ctx.logs("ci").join("S");
        let shard = |id: &str, dir: &str| Shard { id: id.into(), kind: Kind::Test, os: Os::Linux, gui: false, gpu: false, steps: Vec::new(), judge: Judge::Tests, est: 1.0, dirs: Some(vec![dir.into()]), whole: false, cores: None };
        let (a, gone) = (shard("wtest:a", "libs/a"), shard("wtest:gone", "libs/gone"));
        // (a sweep's pool: its legs share the leg tree it found)
        let sweep = || Mutex::new(Pool { rests: Vec::new(), tools: Vec::new(), proofs_collected: false, shards: Vec::new(), state: Vec::new(), reserved: Vec::new(), waits_turn: Vec::new(), stopped: false, prio: 0, urgency: Vec::new(), overdue: Vec::new(), run_id: "S".into(), sweep: true, leg: None });
        let pool = sweep();
        let leg = sweep_leg(&ctx, &old, &dir, &a, &pool).expect("a leg of a sweep behind the rolling run takes its pair");
        assert_eq!(leg.pair, new);
        assert_eq!(std::fs::read_to_string(leg.dir.join("Cargo.lock")).unwrap(), lock, "and ships the Cargo.lock that run shipped");
        assert!(Arc::ptr_eq(&leg, &sweep_leg(&ctx, &old, &dir, &a, &pool).unwrap()), "the next leg reads no tree again");
        assert!(sweep_leg(&ctx, &old, &dir, &gone, &pool).is_none(), "a crate gone at the newer tree keeps the sweep's pair");
        assert!(sweep_leg(&ctx, &new, &dir, &a, &sweep()).is_none(), "a sweep at the rolling run's pair runs its own");
        assert!(sweep_leg(&ctx, &newer, &dir, &a, &sweep()).is_none(), "a sweep newer than the rolling run runs its own");

        // the proof of a leg at `new`: its inputs there, not the sweep's
        let units = units_of(&a);
        let dg = Digests::with_lock(&Tree::at(&repo, &old).unwrap(), &units, lock.to_string()).unwrap();
        let at_new = Digests::with_lock(&Tree::at(&repo, &new).unwrap(), &units, lock.to_string()).unwrap();
        let ran = |at: &Pair, granted_ms: u64| CiShard { id: "wtest:a".into(), state: "ok".into(), at: at.clone(), granted_ms, ..Default::default() };
        let state = vec![ran(&new, 5)];
        let mut legs = LegDigests::new();
        leg_digests(&ctx, &old, &dir, &units, &state, &mut legs);
        let proofs = passed_units(&ctx, &old, &dg, &legs, std::slice::from_ref(&a), &state, 7);
        let proof = &proofs[&(units[0].clone(), Os::Linux)];
        assert_eq!((&proof.pair, proof.digest.as_str()), (&new, at_new.of(&units[0], Os::Linux)));
        assert_ne!(proof.digest, dg.of(&units[0], Os::Linux));
        // two targets of the crate, one at each pair: neither inputs passed whole
        let two = [a.clone(), Shard { id: "wtest:a:2".into(), ..a.clone() }];
        let state = vec![ran(&new, 5), ran(&old, 6)];
        leg_digests(&ctx, &old, &dir, &units, &state, &mut legs);
        assert!(passed_units(&ctx, &old, &dg, &legs, &two, &state, 7).is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }
}

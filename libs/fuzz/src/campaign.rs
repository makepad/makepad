//! Campaigns (mode b). The parent re-runs this test binary as a child that loops over mutated
//! inputs, journaling each one before it runs. A panic is caught and minimised in the child, which
//! carries on. When the child dies (a signal, a stack overflow, an abort, an ASan report) or stops
//! moving (a hang), the parent takes the journaled input, replays it in a fresh process three
//! times, minimises it there, and restarts the child after that input.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::FileExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::mutate::Mutator;
use crate::rng::{self, Rng};
use crate::{catch, cov, env, env_u64, fnv1a64, hex, minimise_with, parse_hex, stage, Class, Finding, MinimiseProgress, Origin, StageReport, Target, MINIMISE_TESTS};

/// The child's ASan settings: stop at the first report, no leak checks, and huge allocations or
/// runaway memory end as a clean, classifiable report instead of taking the box down.
/// ASan's options for the child and the replays. Reports are not symbolized: on macOS that takes
/// seconds a report, and the minimiser replays up to `MINIMISE_TESTS` times. A frame is then
/// `<module>+<offset>`, the same in every run of one binary; one symbolized replay names the
/// function for the finding line (`describe`).
pub const ASAN_OPTIONS: &str = "abort_on_error=1:detect_leaks=0:max_allocation_size_mb=1024:allocator_may_return_null=0:hard_rss_limit_mb=4096:symbolize=0";

/// How much of a child's stderr the parent keeps to classify its death.
const STDERR_TAIL: usize = 64 << 10;
/// A hang is at least this long without the journal moving.
pub const HANG_FLOOR: Duration = Duration::from_secs(20);
/// Or this many median execs, when that is longer.
const HANG_EXECS: f64 = 1000.0;
/// How many recent poll windows the median exec time is taken over.
const RATE_WINDOWS: usize = 64;
const POLL: Duration = Duration::from_millis(20);
const STAGE_POLL: Duration = Duration::from_millis(100);
const REPLAYS: usize = 3;
const CHILD_LINE: &str = "FUZZ-CHILD-FINDING";
/// The child's coverage line, about once a minute; the parent prints it with the campaign's time.
const STATS_LINE: &str = "FUZZ-STATS";
const STATS_EVERY: Duration = Duration::from_secs(60);
/// How many of the newest corpus entries half of the picks come from.
const NEWEST: usize = 16;

/// The progress line of a minimisation, in the stats line's form.
fn minimising_line(test: &str, elapsed: Duration, p: MinimiseProgress) -> String {
    format!("{STATS_LINE} {test} t={}s minimising size={} tried={}", elapsed.as_secs(), p.size, p.tried)
}

/// One campaign.
pub struct CampaignConfig {
    /// The campaign's length: an explicit bench budget, not a product cap.
    pub seconds: f64,
    /// The campaign seed (from the environment: `fnv1a64(name) ^ MAKEPAD_FUZZ_SEED`).
    pub seed: u64,
    /// Scratch for the journal and replay inputs.
    pub dir: PathBuf,
    /// The exact libtest name of the test that calls `run` for this target.
    pub test_name: String,
    /// End once this many distinct signatures are found.
    pub stop_after_findings: Option<usize>,
    /// At least this long without the journal moving is a hang.
    pub hang_floor: Duration,
}

pub(crate) fn parent_from_env(target: &Target, regress: &[(&str, &[u8])], test_name: String) {
    let seconds: f64 = env("MAKEPAD_FUZZ_SECONDS")
        .and_then(|text| text.parse().ok())
        .expect("role campaign needs MAKEPAD_FUZZ_SECONDS, the campaign's length in seconds");
    let dir = env("MAKEPAD_FUZZ_DIR").expect("role campaign needs MAKEPAD_FUZZ_DIR, a scratch directory");
    let seed = fnv1a64(target.name.as_bytes()) ^ env_u64("MAKEPAD_FUZZ_SEED").unwrap_or(0);
    let config = CampaignConfig { seconds, seed, dir: PathBuf::from(dir), test_name, stop_after_findings: None, hang_floor: HANG_FLOOR };
    let findings = parent(target, regress, &config);
    let commit = env("MAKEPAD_FUZZ_COMMIT").unwrap_or_else(|| String::from("unknown"));
    let rustc = env("MAKEPAD_FUZZ_RUSTC").unwrap_or_else(|| String::from("unknown"));
    for finding in &findings {
        println!("{}", finding_line(target.name, finding, &commit, &rustc));
    }
    if !findings.is_empty() {
        std::process::exit(3);
    }
}

/// `FUZZ-FINDING <target> <class> <signature after its first ':'> [flaky] len=.. seed=.. exec=..
/// [stage=<name>:<n> stage_ms=..] commit=.. rustc=.. arch=.. hex=..`
pub fn finding_line(target: &str, finding: &Finding, commit: &str, rustc: &str) -> String {
    let rest = finding.signature.split_once(':').map_or(finding.signature.as_str(), |(_, rest)| rest);
    let flaky = if finding.flaky { " flaky" } else { "" };
    let stage = finding.stage.as_ref().map_or_else(String::new, |s| format!(" stage={}:{} stage_ms={}", s.name, s.n, s.for_ms));
    format!(
        "FUZZ-FINDING {target} {} {rest}{flaky} len={} seed={:#x} exec={}{stage} commit={commit} rustc={rustc} arch={} hex={}",
        finding.class.name(),
        finding.input.len(),
        finding.seed,
        finding.exec,
        std::env::consts::ARCH,
        hex(&finding.input)
    )
}

/// Runs a campaign and returns one finding per distinct signature.
pub fn parent(target: &Target, regress: &[(&str, &[u8])], config: &CampaignConfig) -> Vec<Finding> {
    let _ = regress; // the child builds its pool from the same table
    fs::create_dir_all(&config.dir).unwrap_or_else(|error| panic!("create {}: {error}", config.dir.display()));
    let journal = config.dir.join("journal");
    let stage_path = config.dir.join("stage");
    let deadline = Instant::now() + Duration::from_secs_f64(config.seconds.max(0.0));
    let enough = |found: &BTreeMap<String, Finding>| config.stop_after_findings.is_some_and(|n| found.len() >= n);
    let mut found: BTreeMap<String, Finding> = BTreeMap::new();
    let mut start = 0u64;
    let mut median = Median::default();
    let began = Instant::now();
    // Inputs that ended a child: a corpus entry among them would end every child after it at once.
    let mut skip = BTreeSet::new();
    while Instant::now() < deadline && !enough(&found) {
        let _ = fs::remove_file(&journal);
        let _ = fs::remove_file(&stage_path);
        let mut child = Running::spawn(config, start, began, &skip);
        let end = child.watch(deadline, &journal, &mut median, config.hang_floor, &mut found, &enough);
        let stderr = child.finish();
        match end {
            End::Deadline | End::Enough => break,
            End::Hung => {
                let (exec, input) = read_journal(&journal).expect("a hung child journaled its input");
                skip.insert(fnv1a64(&input));
                found.entry(String::from("hang")).or_insert_with(|| {
                    let mut finding = campaign_finding(Class::Hang, "hang", "no progress", input, config.seed, exec, false);
                    if let Some((name, n, entered_ms)) = read_stage(&stage_path, exec) {
                        if name == "-" {
                            finding.message.push_str(", no stage reached in this exec");
                        } else {
                            let for_ms = epoch_ms().saturating_sub(entered_ms);
                            let _ = write!(finding.message, " in stage {name} {n} for {:.1} s", for_ms as f64 / 1000.0);
                            finding.stage = Some(StageReport { name, n, for_ms });
                        }
                    }
                    finding
                });
                start = exec + 1;
            }
            End::Died(status) => {
                let Some((exec, input)) = read_journal(&journal) else {
                    panic!(
                        "the campaign child of {} ended ({status}) before its first input; is `{}` the exact test name?\n{}",
                        target.name,
                        config.test_name,
                        String::from_utf8_lossy(&stderr)
                    );
                };
                start = exec + 1;
                skip.insert(fnv1a64(&input));
                if status.success() {
                    panic!("the campaign child of {} exited cleanly at input {exec}; it should only stop by dying", target.name);
                }
                let (class, signature) = classify_death(status.code(), status.signal(), &String::from_utf8_lossy(&stderr));
                if found.contains_key(&signature) {
                    continue;
                }
                let limit = median.hang_limit(config.hang_floor);
                let same = |candidate: &[u8]| replay(config, candidate, limit).is_some_and(|(_, other)| other == signature);
                let again = (0..REPLAYS).filter(|_| same(&input)).count();
                let finding = if again == 0 {
                    campaign_finding(class, &signature, "did not happen again on replay", input, config.seed, exec, true)
                } else {
                    let mut next = Instant::now() + STATS_EVERY;
                    let small = minimise_with(&input, same, MINIMISE_TESTS, |p| {
                        if Instant::now() >= next {
                            println!("{}", minimising_line(&config.test_name, began.elapsed(), p));
                            next += STATS_EVERY;
                        }
                    });
                    let shown = match describe(config, &small, limit) {
                        Some((again, named)) if again == class => named,
                        _ => signature.clone(),
                    };
                    let mut finding = campaign_finding(class, &shown, "the child died", small, config.seed, exec, false);
                    finding.original = input;
                    finding
                };
                found.insert(signature, finding);
            }
        }
    }
    found.into_values().collect()
}

fn campaign_finding(class: Class, signature: &str, message: &str, input: Vec<u8>, seed: u64, exec: u64, flaky: bool) -> Finding {
    Finding { class, signature: signature.to_string(), message: message.to_string(), input, original: Vec::new(), origin: Origin::Campaign, seed, exec, stage: None, flaky }
}

enum End {
    Deadline,
    Enough,
    Hung,
    Died(ExitStatus),
}

/// The median time of one exec, over the last poll windows in which the journal moved.
#[derive(Default)]
struct Median {
    windows: Vec<f64>,
}

impl Median {
    fn push(&mut self, seconds_per_exec: f64) {
        if self.windows.len() == RATE_WINDOWS {
            self.windows.remove(0);
        }
        self.windows.push(seconds_per_exec);
    }

    fn hang_limit(&self, floor: Duration) -> Duration {
        if self.windows.is_empty() {
            return floor;
        }
        let mut sorted = self.windows.clone();
        sorted.sort_by(f64::total_cmp);
        floor.max(Duration::from_secs_f64(sorted[sorted.len() / 2] * HANG_EXECS))
    }
}

/// A running child and the threads that read its pipes.
struct Running {
    child: Child,
    findings: Receiver<Finding>,
    stdout: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<()>>,
    tail: Arc<Mutex<Vec<u8>>>,
}

impl Running {
    fn spawn(config: &CampaignConfig, start: u64, began: Instant, skip: &BTreeSet<u64>) -> Running {
        let exe = std::env::current_exe().expect("the path of this test binary");
        let mut child = test_command(&exe, &config.test_name)
            .env("MAKEPAD_FUZZ_ROLE", "child")
            .env("MAKEPAD_FUZZ_CHILD_SEED", format!("{:#x}", config.seed))
            .env("MAKEPAD_FUZZ_START", start.to_string())
            .env("MAKEPAD_FUZZ_DIR", &config.dir)
            .env("MAKEPAD_FUZZ_SKIP", skip.iter().map(|hash| format!("{hash:x}")).collect::<Vec<_>>().join(","))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the campaign child");
        let (send, findings) = mpsc::channel();
        let stdout = child.stdout.take().expect("the child's stdout");
        let seed = config.seed;
        let test = config.test_name.clone();
        let stdout = thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(finding) = parse_child_line(&line, seed) {
                    let _ = send.send(finding);
                } else if let Some(stats) = after_marker(&line, STATS_LINE) {
                    println!("{STATS_LINE} {test} t={}s{stats}", began.elapsed().as_secs());
                }
            }
        });
        let tail = Arc::new(Mutex::new(Vec::new()));
        let stderr = child.stderr.take().expect("the child's stderr");
        let stderr = {
            let tail = tail.clone();
            thread::spawn(move || keep_tail(stderr, &tail))
        };
        Running { child, findings, stdout: Some(stdout), stderr: Some(stderr), tail }
    }

    fn watch(&mut self, deadline: Instant, journal: &Path, median: &mut Median, hang_floor: Duration, found: &mut BTreeMap<String, Finding>, enough: &dyn Fn(&BTreeMap<String, Finding>) -> bool) -> End {
        let mut last_exec = None;
        let mut last_move = Instant::now();
        loop {
            while let Ok(finding) = self.findings.try_recv() {
                found.entry(finding.signature.clone()).or_insert(finding);
            }
            if enough(found) {
                return End::Enough;
            }
            if let Some(status) = self.child.try_wait().expect("wait for the campaign child") {
                self.join_readers();
                while let Ok(finding) = self.findings.try_recv() {
                    found.entry(finding.signature.clone()).or_insert(finding);
                }
                return End::Died(status);
            }
            let now = Instant::now();
            if now >= deadline {
                return End::Deadline;
            }
            let exec = read_journal_exec(journal);
            if exec != last_exec {
                if let (Some(before), Some(after)) = (last_exec, exec) {
                    if after > before {
                        median.push(now.duration_since(last_move).as_secs_f64() / (after - before) as f64);
                    }
                }
                last_exec = exec;
                last_move = now;
            } else if now.duration_since(last_move) > median.hang_limit(hang_floor) {
                return End::Hung;
            }
            thread::sleep(POLL);
        }
    }

    fn join_readers(&mut self) {
        if let Some(reader) = self.stdout.take() {
            let _ = reader.join();
        }
        if let Some(reader) = self.stderr.take() {
            let _ = reader.join();
        }
    }

    /// Stops the child if it still runs, and returns the tail of its stderr.
    fn finish(mut self) -> Vec<u8> {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        self.join_readers();
        let tail = self.tail.lock().map(|tail| tail.clone()).unwrap_or_default();
        tail
    }
}

fn test_command(exe: &Path, test_name: &str) -> Command {
    let mut command = Command::new(exe);
    command.args(["--exact", test_name, "--nocapture", "--test-threads=1"]).env("ASAN_OPTIONS", ASAN_OPTIONS).env("RUST_BACKTRACE", "0");
    command
}

/// The signature a symbolized replay of `input` gives: the finding line's name for an ASan death.
fn describe(config: &CampaignConfig, input: &[u8], limit: Duration) -> Option<(Class, String)> {
    replay_with(config, input, limit, &ASAN_OPTIONS.replace("symbolize=0", "symbolize=1"))
}

fn keep_tail(mut from: ChildStderr, tail: &Mutex<Vec<u8>>) {
    let mut buffer = [0u8; 8192];
    loop {
        match from.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                let Ok(mut tail) = tail.lock() else { return };
                tail.extend_from_slice(&buffer[..n]);
                if tail.len() > STDERR_TAIL {
                    let excess = tail.len() - STDERR_TAIL;
                    tail.drain(..excess);
                }
            }
        }
    }
}

/// `FUZZ-CHILD-FINDING <class> <signature> <exec> <hex> <message>`
/// What follows `marker` in a line of the child's stdout. The child is a libtest process, which
/// writes `test <name> ... ` without a newline first, so its first line of ours comes after that.
fn after_marker<'a>(line: &'a str, marker: &str) -> Option<&'a str> {
    line.find(marker).map(|at| &line[at + marker.len()..])
}

fn parse_child_line(line: &str, seed: u64) -> Option<Finding> {
    let rest = after_marker(line, CHILD_LINE)?.strip_prefix(' ')?;
    let mut fields = rest.splitn(5, ' ');
    let class = Class::parse(fields.next()?)?;
    let signature = fields.next()?.to_string();
    let exec = fields.next()?.parse().ok()?;
    let input = parse_hex(fields.next()?)?;
    let message = fields.next().unwrap_or("").replace("\\n", "\n");
    Some(Finding { class, signature, message, input, original: Vec::new(), origin: Origin::Campaign, seed, exec, stage: None, flaky: false })
}

/// The journal: `[exec u64 LE][len u32 LE][bytes]`, rewritten at offset 0 before every exec.
fn read_journal(path: &Path) -> Option<(u64, Vec<u8>)> {
    let bytes = fs::read(path).ok()?;
    let exec = u64::from_le_bytes(bytes.get(0..8)?.try_into().ok()?);
    let len = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?) as usize;
    Some((exec, bytes.get(12..12 + len)?.to_vec()))
}

fn read_journal_exec(path: &Path) -> Option<u64> {
    let mut head = [0u8; 8];
    File::open(path).ok()?.read_exact_at(&mut head, 0).ok()?;
    Some(u64::from_le_bytes(head))
}

/// Reads the name, number and entry time from a complete record for the journaled exec.
fn read_stage(path: &Path, exec: u64) -> Option<(String, u64, u64)> {
    let record = fs::read_to_string(path).ok()?;
    let mut fields = record.strip_suffix('\n')?.split(' ');
    if fields.next()?.parse::<u64>().ok()? != exec {
        return None;
    }
    let entered_ms = fields.next()?.parse().ok()?;
    let n = fields.next()?.parse().ok()?;
    let name = fields.next()?;
    if name.is_empty() || name.contains(char::is_whitespace) || fields.next().is_some() {
        return None;
    }
    Some((name.to_string(), n, entered_ms))
}

/// Runs `input` once in a fresh process (role `one`). `None` when it passed; a run longer than
/// `limit` is stopped and counts as a hang.
fn replay(config: &CampaignConfig, input: &[u8], limit: Duration) -> Option<(Class, String)> {
    replay_with(config, input, limit, ASAN_OPTIONS)
}

fn replay_with(config: &CampaignConfig, input: &[u8], limit: Duration, asan_options: &str) -> Option<(Class, String)> {
    let path = config.dir.join("replay");
    fs::write(&path, input).unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
    let exe = std::env::current_exe().expect("the path of this test binary");
    let mut child = test_command(&exe, &config.test_name)
        .env("ASAN_OPTIONS", asan_options)
        .env("MAKEPAD_FUZZ_ROLE", "one")
        .env("MAKEPAD_FUZZ_INPUT", &path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn a replay");
    let tail = Arc::new(Mutex::new(Vec::new()));
    let stderr = child.stderr.take().expect("the replay's stderr");
    let reader = {
        let tail = tail.clone();
        thread::spawn(move || keep_tail(stderr, &tail))
    };
    let started = Instant::now();
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for a replay") {
            break Some(status);
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(pause);
        pause = (pause * 2).min(POLL);
    };
    let _ = reader.join();
    let tail = tail.lock().map(|tail| tail.clone()).unwrap_or_default();
    match status {
        None => Some((Class::Hang, String::from("hang"))),
        Some(status) if status.success() => None,
        Some(status) => Some(classify_death(status.code(), status.signal(), &String::from_utf8_lossy(&tail))),
    }
}

/// How a process died, from its exit code or signal and the tail of its stderr.
pub fn classify_death(code: Option<i32>, signal: Option<i32>, stderr: &str) -> (Class, String) {
    if stderr.contains("rss limit") {
        return (Class::Oom, String::from("oom:rss-limit"));
    }
    if let Some(kind) = asan_kind(stderr) {
        return match kind {
            "stack-overflow" => (Class::StackOverflow, String::from("stack-overflow")),
            "allocation-size-too-big" | "out-of-memory" | "rss-limit-exceeded" => (Class::Oom, format!("oom:{kind}")),
            _ => (Class::Asan, format!("asan:{kind}:{}", asan_frame(stderr))),
        };
    }
    if stderr.contains("has overflowed its stack") {
        return (Class::StackOverflow, String::from("stack-overflow"));
    }
    if stderr.contains("memory allocation of ") && stderr.contains(" failed") {
        return (Class::Oom, String::from("oom:allocation"));
    }
    if signal.is_none() {
        if let Some((file, line, message)) = last_panic(stderr) {
            let failure = catch::Failure::panic(&file, line, message);
            return (failure.class, failure.signature);
        }
    }
    match signal {
        Some(signal) => (Class::Abort, format!("abort:{}", signal_name(signal))),
        None => (Class::Abort, format!("abort:exit-{}", code.unwrap_or(-1))),
    }
}

/// The kind of the first ASan report: the `SUMMARY:` line's, else the `ERROR:` line's.
fn asan_kind(stderr: &str) -> Option<&str> {
    for marker in ["SUMMARY: AddressSanitizer: ", "ERROR: AddressSanitizer: "] {
        if let Some(at) = stderr.find(marker) {
            let kind = stderr[at + marker.len()..].split_whitespace().next()?;
            return Some(kind);
        }
    }
    None
}

/// The first frame of the report's first stack that is ours: not the sanitizer runtime, std,
/// core or alloc. Its last path segment, without the symbol hash or offset.
fn asan_frame(stderr: &str) -> String {
    const NOT_OURS: [&str; 15] =
        ["__asan", "__interceptor", "__sanitizer", "_asan", "asan_", "wrap_", "core::", "std::", "alloc::", "<core::", "<alloc::", "<std::", "__rust", "rust_", "_rust"];
    let report = stderr.find("ERROR: AddressSanitizer").map_or(stderr, |at| &stderr[at..]);
    let mut in_stack = false;
    for line in report.lines() {
        let line = line.trim();
        let Some(frame) = line.strip_prefix('#') else {
            if in_stack {
                break;
            }
            continue;
        };
        in_stack = true;
        let Some((_, after)) = frame.split_once(" in ") else {
            match unsymbolized_frame(frame) {
                Some(ours) => return ours,
                None => continue,
            }
        };
        let function = after.split_whitespace().next().unwrap_or("");
        if function.is_empty() || NOT_OURS.iter().any(|prefix| function.starts_with(prefix)) || after.contains("/rustc/") || after.contains("/library/") {
            continue;
        }
        let function = function.split('+').next().unwrap_or(function);
        let function = match function.rsplit_once("::h") {
            Some((head, hash)) if hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) => head,
            _ => function,
        };
        return v0_last_name(function).unwrap_or_else(|| function.rsplit("::").next().unwrap_or(function)).to_string();
    }
    String::from("unknown")
}

/// An unsymbolized frame's `<module>+<offset>` (`#0 0x55d0a3b2 (/x/fuzz-0c18+0xa3b2)`), unless
/// the module is the sanitizer runtime or a system library.
fn unsymbolized_frame(frame: &str) -> Option<String> {
    const NOT_OURS: [&str; 8] = ["asan", "clang_rt", "libsystem", "libc.", "libc-", "libdyld", "ld-linux", "libpthread"];
    // The `(<path>+0x<offset>)` group; Linux adds a `(BuildId: ..)` after it.
    let (path, offset) = frame.split('(').skip(1).filter_map(|group| group.split(')').next()?.rsplit_once('+')).find(|(_, offset)| offset.starts_with("0x"))?;
    let module = path.rsplit('/').next()?;
    if module.is_empty() || NOT_OURS.iter().any(|name| module.contains(name)) {
        return None;
    }
    Some(format!("{module}+{offset}"))
}

/// The last name of a Rust v0 symbol (`_RNvNtCs<hash>_17makepad_zune_jpeg6neon6417ycbcr_to_rgb_neon`),
/// which the macOS symbolizer leaves mangled: its length-prefixed identifiers read from the left
/// (an identifier may end in digits, so the next prefix cannot be found from the right), skipping
/// the crate's `Cs<hash>_` disambiguator.
fn v0_last_name(symbol: &str) -> Option<&str> {
    let bytes = symbol.as_bytes();
    if !symbol.starts_with("_R") {
        return None;
    }
    let mut at = 2;
    let mut last = None;
    while at < bytes.len() {
        if bytes[at] == b'C' && bytes.get(at + 1) == Some(&b's') {
            at += bytes[at..].iter().position(|&byte| byte == b'_')? + 1;
        } else if bytes[at].is_ascii_digit() {
            let digits = bytes[at..].iter().take_while(|byte| byte.is_ascii_digit()).count();
            let len: usize = symbol[at..at + digits].parse().ok()?;
            let name = symbol.get(at + digits..at + digits + len)?;
            last = Some(name);
            at += digits + len;
        } else {
            at += 1;
        }
    }
    last
}

/// The last `panicked at <file>:<line>:<col>:` in `stderr`, and the message line after it.
fn last_panic(stderr: &str) -> Option<(String, u32, String)> {
    const MARKER: &str = "panicked at ";
    let at = stderr.rfind(MARKER)?;
    let rest = &stderr[at + MARKER.len()..];
    let (location, after) = rest.split_once('\n').unwrap_or((rest, ""));
    let location = location.trim_end().trim_end_matches(':');
    let mut parts = location.rsplitn(3, ':');
    let _column = parts.next()?;
    let line = parts.next()?.parse().ok()?;
    let file = parts.next()?;
    Some((file.to_string(), line, after.lines().next().unwrap_or("").to_string()))
}

fn signal_name(signal: i32) -> String {
    #[cfg(target_os = "linux")]
    const SIGBUS: i32 = 7;
    #[cfg(not(target_os = "linux"))]
    const SIGBUS: i32 = 10;
    match signal {
        4 => String::from("SIGILL"),
        5 => String::from("SIGTRAP"),
        6 => String::from("SIGABRT"),
        8 => String::from("SIGFPE"),
        9 => String::from("SIGKILL"),
        11 => String::from("SIGSEGV"),
        SIGBUS => String::from("SIGBUS"),
        other => format!("signal-{other}"),
    }
}

pub(crate) fn child_from_env(target: &Target, regress: &[(&str, &[u8])]) {
    let seed = env_u64("MAKEPAD_FUZZ_CHILD_SEED").expect("role child needs MAKEPAD_FUZZ_CHILD_SEED");
    let start = env_u64("MAKEPAD_FUZZ_START").unwrap_or(0);
    let dir = PathBuf::from(env("MAKEPAD_FUZZ_DIR").expect("role child needs MAKEPAD_FUZZ_DIR"));
    // A child never outlives its parent: stdin is the parent's pipe, and its end ends the child.
    thread::spawn(|| {
        let mut stdin = std::io::stdin();
        let mut sink = [0u8; 64];
        loop {
            match stdin.read(&mut sink) {
                Ok(0) | Err(_) => std::process::exit(0),
                Ok(_) => {}
            }
        }
    });
    let stage_dir = dir.clone();
    thread::Builder::new().name(String::from("fuzz-stage")).spawn(move || poll_stage(&stage_dir)).expect("spawn the campaign stage sampler");
    let journal = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("journal")).expect("open the journal");
    catch::install_hook();
    crate::on_thread(target.stack_bytes, true, || child_loop(target, regress, seed, start, &journal, &dir));
}

fn epoch_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

/// Replaces the stage record on a change. The timestamp is when the sampler first saw it.
fn poll_stage(dir: &Path) {
    let tmp = dir.join("stage.tmp");
    let path = dir.join("stage");
    let mut last = None;
    let mut line = String::new();
    loop {
        let (exec, at, n) = stage::sample();
        let sample = (exec, at.map(std::ptr::from_ref), n);
        if last != Some(sample) {
            let entered_ms = epoch_ms();
            last = Some(sample);
            line.clear();
            let _ = write!(line, "{exec} {entered_ms} {n} ");
            let name = at.map_or("-", |stage| stage.0);
            line.extend(name.chars().map(|c| if c.is_whitespace() || c == ':' { '_' } else { c }));
            line.push('\n');
            let _ = fs::write(&tmp, &line).and_then(|()| fs::rename(&tmp, &path));
        }
        thread::sleep(STAGE_POLL);
    }
}

/// A corpus entry: kept for the rest of the child's life, which ends with the campaign.
fn keep(bytes: &[u8]) -> &'static [u8] {
    Box::leak(bytes.to_vec().into_boxed_slice())
}

/// Journals `input` as exec `k`, so a death during its run is pinned on it.
fn journal_input(journal: &File, record: &mut Vec<u8>, k: u64, input: &[u8]) {
    record.clear();
    record.extend_from_slice(&k.to_le_bytes());
    record.extend_from_slice(&(input.len() as u32).to_le_bytes());
    record.extend_from_slice(input);
    journal.write_all_at(record, 0).expect("write the journal");
}

/// The mutate-run loop. The corpus starts as the `REGRESS` table, the seeds and what an earlier
/// child of this campaign added (`<dir>/corpus`); an input whose counters set a bucket bit the
/// campaign had not seen joins it. A base is picked uniformly over the corpus, or, half the time,
/// from its newest entries. In a build without coverage nothing joins and this is the blind loop.
fn child_loop(target: &Target, regress: &[(&str, &[u8])], seed: u64, start: u64, journal: &File, dir: &Path) {
    let mut seeds = Vec::new();
    (target.seeds)(&mut seeds);
    let saved = dir.join("corpus");
    fs::create_dir_all(&saved).unwrap_or_else(|error| panic!("create {}: {error}", saved.display()));
    let mut names: Vec<PathBuf> = fs::read_dir(&saved).expect("list the corpus").filter_map(|entry| entry.ok().map(|entry| entry.path())).collect();
    names.sort();
    let skip: BTreeSet<u64> = env("MAKEPAD_FUZZ_SKIP").unwrap_or_default().split(',').filter_map(|hash| u64::from_str_radix(hash, 16).ok()).collect();
    let mut corpus: Vec<&'static [u8]> = regress.iter().map(|(_, input)| keep(input)).chain(seeds.iter().map(|seed| keep(seed))).collect();
    corpus.extend(names.iter().filter_map(|name| fs::read(name).ok()).map(|bytes| keep(&bytes)));
    corpus.retain(|entry| !skip.contains(&fnv1a64(entry)));
    let mut saved_count = names.len();
    let mut virgin = Vec::new();
    let mut record = Vec::new();
    // Each entry runs once first, so the map starts from what the corpus already reaches. These
    // runs take the first exec numbers, so the parent sees them move like any other.
    for (index, &entry) in corpus.iter().enumerate() {
        let exec = start + index as u64;
        journal_input(journal, &mut record, exec, entry);
        cov::reset();
        stage::begin(exec);
        let _ = catch::call(target.run, entry);
        cov::merge_new(&mut virgin);
    }
    let began = Instant::now();
    let mut next_stats = began;
    let mut mutator = Mutator::new();
    let mut input = Vec::new();
    let mut reported = BTreeSet::new();
    let mut k = start + corpus.len() as u64;
    loop {
        if Instant::now() >= next_stats {
            let mut stdout = std::io::stdout().lock();
            let _ = writeln!(stdout, "{STATS_LINE} execs={} corpus={} edges={} regions={} dropped={}", k, corpus.len(), cov::edges(&virgin), cov::regions(), cov::dropped());
            let _ = stdout.flush();
            next_stats += STATS_EVERY;
        }
        let mut rng = Rng::new(rng::input_seed(seed, k));
        let base: &[u8] = match corpus.len() {
            0 => &[],
            len if rng.one_in(2) => corpus[len - 1 - rng.below(NEWEST.min(len))],
            len => corpus[rng.below(len)],
        };
        mutator.mutate_base(&mut rng, base, &corpus, target.dict, target.max_len, target.generate, &mut input);
        if let Some(fixup) = target.fixup {
            fixup(&mut input);
        }
        journal_input(journal, &mut record, k, &input);
        cov::reset();
        stage::begin(k);
        let failure = catch::call(target.run, &input);
        let new = cov::merge_new(&mut virgin);
        match failure {
            Some(failure) => {
                if reported.insert(failure.signature.clone()) {
                    let mut next = Instant::now() + STATS_EVERY;
                    let small = minimise_with(
                        &input,
                        |candidate| catch::call(target.run, candidate).is_some_and(|other| other.signature == failure.signature),
                        MINIMISE_TESTS,
                        |p| {
                            if Instant::now() >= next {
                                let mut stdout = std::io::stdout().lock();
                                let _ = writeln!(stdout, "{STATS_LINE} minimising size={} tried={}", p.size, p.tried);
                                let _ = stdout.flush();
                                next += STATS_EVERY;
                            }
                        },
                    );
                    let mut stdout = std::io::stdout().lock();
                    let message = failure.message.replace('\n', "\\n");
                    let _ = writeln!(stdout, "{CHILD_LINE} {} {} {k} {} {message}", failure.class.name(), failure.signature, hex(&small));
                    let _ = stdout.flush();
                }
            }
            None if new => {
                let name = saved.join(format!("{saved_count:08}"));
                fs::write(&name, &input).unwrap_or_else(|error| panic!("write {}: {error}", name.display()));
                saved_count += 1;
                corpus.push(keep(&input));
            }
            None => {}
        }
        k = k.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finding_line_names_the_hung_stage() {
        let mut finding = campaign_finding(Class::Hang, "hang", "no progress", vec![0xab], 1, 3, false);
        finding.stage = Some(crate::StageReport { name: String::from("wait"), n: 7, for_ms: 812 });
        assert_eq!(
            finding_line("toy", &finding, "abc", "test"),
            format!("FUZZ-FINDING toy hang hang len=1 seed=0x1 exec=3 stage=wait:7 stage_ms=812 commit=abc rustc=test arch={} hex=ab", std::env::consts::ARCH),
            "the stage fields follow the exec in the finding line",
        );
    }

    #[test]
    fn a_minimising_line_reads_as_a_stats_line() {
        let line = minimising_line("fuzz_x", Duration::from_secs(61), MinimiseProgress { size: 12, tried: 40 });
        assert_eq!(line, "FUZZ-STATS fuzz_x t=61s minimising size=12 tried=40");
        assert_eq!(after_marker(&line, STATS_LINE), Some(" fuzz_x t=61s minimising size=12 tried=40"));
        assert_eq!(after_marker("FUZZ-STATS minimising size=12 tried=40", STATS_LINE), Some(" minimising size=12 tried=40"));
    }

    #[test]
    fn a_child_line_is_read_after_libtests_own_text() {
        let line = format!("test fuzz_toy ... {CHILD_LINE} panic panic:libs/x/src/lib.rs:3 7 6869 boom");
        let finding = parse_child_line(&line, 1).expect("a finding glued to libtest's `test .. ...`");
        assert_eq!((finding.class, finding.signature.as_str(), finding.input.as_slice()), (Class::Panic, "panic:libs/x/src/lib.rs:3", &b"hi"[..]));
        assert!(parse_child_line(&line[18..], 1).is_some(), "and on a line of its own");
        assert_eq!(after_marker(&format!("test fuzz_toy ... {STATS_LINE} execs=3"), STATS_LINE), Some(" execs=3"), "a stats line too");
    }
}

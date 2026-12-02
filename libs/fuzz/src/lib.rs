//! makepad-fuzz: a small std-only fuzz-testing engine.
//!
//! A target is one `#[test] fn` that calls [`run`]:
//!
//! ```text
//! static JPEG: Target = Target { name: "jpeg", run: |bytes| { let _ = decode(bytes); }, ..Target::BASE };
//! const JPEG_REGRESS: &[(&str, &[u8])] = &[];
//! #[test] fn fuzz_jpeg() { makepad_fuzz::run(&JPEG, JPEG_REGRESS) }
//! ```
//!
//! `MAKEPAD_FUZZ_ROLE` picks what that one function does:
//! - unset: **smoke**, the in-test pass. It runs every regress input, every seed, every prefix of
//!   each seed up to 64 bytes, then `smoke_execs` mutated inputs, all in-process, and fails the
//!   test with a report on the first panic. Inputs depend only on the target's name (or
//!   `MAKEPAD_FUZZ_SEED`) and their index, never on a clock, so a run is the same on every box.
//!   `MAKEPAD_FUZZ_AT=k` rebuilds mutated input `k` alone.
//! - `campaign`: the parent of a campaign (unix only). It re-runs this test binary as its child,
//!   classifies how the child dies, replays and minimises the input, restarts the child, and after
//!   `MAKEPAD_FUZZ_SECONDS` prints one `FUZZ-FINDING` line per distinct signature (exit 3 if any).
//! - `child`: a campaign's mutate-run loop, journaling each input before it runs.
//! - `one`: runs the single input at `MAKEPAD_FUZZ_INPUT` once, uncaught.
//!
//! A target can call [`stage()`] with a static [`Stage`] and a number. A campaign hang reports
//! the last stage sampled for that input and how long ago the engine first saw it.

mod catch;
pub mod cov;
mod minimise;
pub mod gen;
pub mod mutate;
pub mod rng;
mod stage;
#[cfg(unix)]
pub mod campaign;

pub use catch::Failure;
pub use minimise::{minimise, minimise_with, MinimiseProgress, MINIMISE_TESTS};
pub use rng::{fnv1a64, Rng};
pub use stage::{stage, Stage, StageReport};

use mutate::Mutator;

/// A structure-aware generator: appends one input to the buffer.
pub type Generate = fn(&mut Rng, &mut Vec<u8>);

/// The longest input smoke builds, whatever the target's `max_len`.
pub const SMOKE_MAX_LEN: usize = 2048;

/// The longest proper prefix of a seed that smoke runs on its own ("cut to n").
const SMOKE_PREFIX_LEN: usize = 64;

/// One fuzz target.
pub struct Target {
    /// Unique in the repository; the smoke seed is `fnv1a64(name)`.
    pub name: &'static str,
    /// Must return on every input. An `Err` inside is fine; a panic is a finding.
    pub run: fn(&[u8]),
    /// Seeds, built in code: a few dozen small inputs.
    pub seeds: fn(&mut Vec<Vec<u8>>),
    /// Markers, tags and keywords for M9.
    pub dict: &'static [&'static [u8]],
    /// The structure-aware generator for M12.
    pub generate: Option<Generate>,
    /// Runs after mutation: re-sign, recompute a length.
    pub fixup: Option<fn(&mut Vec<u8>)>,
    /// The campaign input cap; smoke uses `min(max_len, SMOKE_MAX_LEN)`.
    pub max_len: usize,
    /// The stack `run` gets.
    pub stack_bytes: usize,
    /// The number of mutated inputs smoke runs.
    pub smoke_execs: u32,
}

impl Target {
    /// The defaults a target overrides: `Target { name: "x", run: .., ..Target::BASE }`.
    pub const BASE: Target = Target {
        name: "",
        run: |_| {},
        seeds: |_| {},
        dict: &[],
        generate: None,
        fixup: None,
        max_len: 4096,
        stack_bytes: 8 << 20,
        smoke_execs: 1000,
    };
}

/// How an input failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Class {
    Panic,
    Overflow,
    StackOverflow,
    Abort,
    Asan,
    Hang,
    Oom,
}

impl Class {
    pub fn name(self) -> &'static str {
        match self {
            Class::Panic => "panic",
            Class::Overflow => "overflow",
            Class::StackOverflow => "stack-overflow",
            Class::Abort => "abort",
            Class::Asan => "asan",
            Class::Hang => "hang",
            Class::Oom => "oom",
        }
    }

    pub fn parse(name: &str) -> Option<Class> {
        [Class::Panic, Class::Overflow, Class::StackOverflow, Class::Abort, Class::Asan, Class::Hang, Class::Oom].into_iter().find(|class| class.name() == name)
    }
}

/// Where a finding's input came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    Regress(String),
    Seed(usize),
    Prefix { seed: usize, len: usize },
    Mutated(u64),
    Campaign,
}

/// One failure and the input that causes it.
#[derive(Clone, Debug)]
pub struct Finding {
    pub class: Class,
    pub signature: String,
    pub message: String,
    /// The minimised input.
    pub input: Vec<u8>,
    /// The input as it was found, before minimisation (empty when it was not kept).
    pub original: Vec<u8>,
    pub origin: Origin,
    pub seed: u64,
    pub exec: u64,
    /// The last named stage sampled for this exec, when it hung.
    pub stage: Option<StageReport>,
    /// A campaign death that did not happen again on replay.
    pub flaky: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Smoke,
    Campaign,
    Child,
    One,
}

fn role() -> Role {
    match env("MAKEPAD_FUZZ_ROLE").as_deref() {
        None | Some("smoke") => Role::Smoke,
        Some("campaign") => Role::Campaign,
        Some("child") => Role::Child,
        Some("one") => Role::One,
        Some(other) => panic!("MAKEPAD_FUZZ_ROLE={other}: expected campaign, child or one, or unset for smoke"),
    }
}

pub(crate) fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// A u64 written in decimal or as `0x` hex.
pub(crate) fn parse_u64(text: &str) -> Option<u64> {
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

pub(crate) fn env_u64(name: &str) -> Option<u64> {
    env(name).map(|text| parse_u64(&text).unwrap_or_else(|| panic!("{name}={text}: expected a decimal or 0x hex number")))
}

/// Lowercase hex.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn hex_head(bytes: &[u8], max: usize) -> String {
    if bytes.len() <= max {
        hex(bytes)
    } else {
        format!("{}..", hex(&bytes[..max]))
    }
}

/// The bytes of a hex string, or `None` when it is not hex.
pub fn parse_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    (0..text.len()).step_by(2).map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok()).collect()
}

/// The name of the test this thread runs (libtest names each test's thread after its full path),
/// or `fuzz_<name>`.
fn test_name(target: &Target) -> String {
    env("MAKEPAD_FUZZ_TEST")
        .or_else(|| std::thread::current().name().filter(|name| *name != "main").map(str::to_string))
        .unwrap_or_else(|| format!("fuzz_{}", target.name))
}

/// The one call a fuzz test makes; see the crate docs for the roles.
pub fn run(target: &Target, regress: &[(&str, &[u8])]) {
    let test = test_name(target);
    match role() {
        Role::Smoke => {
            if let Some(finding) = smoke(target, regress) {
                panic!("{}", smoke_report(target, &finding, &test));
            }
        }
        Role::One => run_one_from_env(target),
        #[cfg(unix)]
        Role::Campaign => campaign::parent_from_env(target, regress, test),
        #[cfg(unix)]
        Role::Child => campaign::child_from_env(target, regress),
        #[cfg(not(unix))]
        Role::Campaign | Role::Child => panic!("fuzz campaigns run on unix only"),
    }
}

/// The smoke pass: the first failure, minimised, or `None`.
pub fn smoke(target: &Target, regress: &[(&str, &[u8])]) -> Option<Finding> {
    let seed = env_u64("MAKEPAD_FUZZ_SEED").unwrap_or_else(|| fnv1a64(target.name.as_bytes()));
    let at = env_u64("MAKEPAD_FUZZ_AT");
    catch::install_hook();
    on_thread(target.stack_bytes, true, || smoke_here(target, regress, seed, at))
}

fn smoke_here(target: &Target, regress: &[(&str, &[u8])], seed: u64, at: Option<u64>) -> Option<Finding> {
    let mut seeds = Vec::new();
    (target.seeds)(&mut seeds);
    let found = |failure: Failure, input: &[u8], origin: Origin, exec: u64| Some(finish(target, failure, input, origin, seed, exec));
    if at.is_none() {
        for (name, input) in regress {
            if let Some(failure) = catch::call(target.run, input) {
                return found(failure, input, Origin::Regress(name.to_string()), 0);
            }
        }
        for (index, input) in seeds.iter().enumerate() {
            if let Some(failure) = catch::call(target.run, input) {
                return found(failure, input, Origin::Seed(index), 0);
            }
        }
        if let Some(failure) = catch::call(target.run, &[]) {
            return found(failure, &[], Origin::Prefix { seed: 0, len: 0 }, 0);
        }
        for (index, input) in seeds.iter().enumerate() {
            for len in 1..=input.len().saturating_sub(1).min(SMOKE_PREFIX_LEN) {
                if let Some(failure) = catch::call(target.run, &input[..len]) {
                    return found(failure, &input[..len], Origin::Prefix { seed: index, len }, 0);
                }
            }
        }
    }
    let pool: Vec<&[u8]> = regress.iter().map(|(_, input)| *input).chain(seeds.iter().map(Vec::as_slice)).collect();
    let max_len = target.max_len.min(SMOKE_MAX_LEN);
    let mut mutator = Mutator::new();
    let mut input = Vec::new();
    let range = match at {
        Some(k) => k..k + 1,
        None => 0..target.smoke_execs as u64,
    };
    for k in range {
        build_input(target, &mut mutator, &pool, seed, k, max_len, &mut input);
        if let Some(failure) = catch::call(target.run, &input) {
            return found(failure, &input, Origin::Mutated(k), k);
        }
    }
    None
}

/// Builds mutated input `k` of `seed` into `out`. It depends on nothing else.
pub(crate) fn build_input(target: &Target, mutator: &mut Mutator, pool: &[&[u8]], seed: u64, k: u64, max_len: usize, out: &mut Vec<u8>) {
    let mut rng = Rng::new(rng::input_seed(seed, k));
    mutator.mutate(&mut rng, pool, target.dict, max_len, target.generate, out);
    if let Some(fixup) = target.fixup {
        fixup(out);
    }
}

/// Minimises an in-process failure into a finding.
fn finish(target: &Target, failure: Failure, input: &[u8], origin: Origin, seed: u64, exec: u64) -> Finding {
    let small = minimise(input, |candidate| catch::call(target.run, candidate).is_some_and(|other| other.signature == failure.signature), MINIMISE_TESTS);
    Finding { class: failure.class, signature: failure.signature, message: failure.message, input: small, original: input.to_vec(), origin, seed, exec, stage: None, flaky: false }
}

/// Runs `body` on a thread with `stack_bytes` of stack; `mark` makes it a fuzz thread. A panic
/// that escapes `body` goes on in the caller.
pub(crate) fn on_thread<R: Send>(stack_bytes: usize, mark: bool, body: impl FnOnce() -> R + Send) -> R {
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new()
            .name(String::from("fuzz"))
            .stack_size(stack_bytes)
            .spawn_scoped(scope, move || {
                if mark {
                    catch::mark_fuzz_thread();
                }
                body()
            })
            .expect("spawn the fuzz thread");
        match thread.join() {
            Ok(result) => result,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    })
}

fn run_one_from_env(target: &Target) {
    let path = env("MAKEPAD_FUZZ_INPUT").expect("role one needs MAKEPAD_FUZZ_INPUT, the path of the input");
    let input = std::fs::read(&path).unwrap_or_else(|error| panic!("read {path}: {error}"));
    on_thread(target.stack_bytes, false, || (target.run)(&input));
}

/// The failure report of a smoke run.
pub fn smoke_report(target: &Target, finding: &Finding, test: &str) -> String {
    let at = finding.signature.strip_prefix("panic:").unwrap_or(&finding.signature);
    let package = env("CARGO_PKG_NAME").unwrap_or_else(|| String::from("<pkg>"));
    let mut report = format!("fuzz target {}: {} at {} ({})\n", target.name, finding.class.name(), at, finding.message);
    let original = &finding.original;
    match &finding.origin {
        Origin::Regress(name) => report.push_str(&format!("  regress input {name:?}, {} bytes: {}\n", original.len(), hex_head(original, 64))),
        Origin::Seed(index) => report.push_str(&format!("  seed {index}, {} bytes: {}\n", original.len(), hex_head(original, 64))),
        Origin::Prefix { seed, len } => report.push_str(&format!("  seed {seed} cut to {len} bytes: {}\n", hex_head(original, 64))),
        Origin::Mutated(k) => report.push_str(&format!("  input {k} of {}, {} bytes, seed {:#x}: {}\n", target.smoke_execs, original.len(), finding.seed, hex_head(original, 64))),
        Origin::Campaign => {}
    }
    report.push_str(&format!("  minimised to {} bytes: {}\n", finding.input.len(), hex(&finding.input)));
    let rerun = match finding.origin {
        Origin::Mutated(k) => format!("MAKEPAD_FUZZ_SEED={:#x} MAKEPAD_FUZZ_AT={k} ", finding.seed),
        _ => String::new(),
    };
    report.push_str(&format!("  rerun: {rerun}devhub test <lane> {package} <--lib|--test T> -- {test}"));
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLANTED_LINE: u32 = line!() + 3;
    fn planted(input: &[u8]) {
        if input.starts_with(b"BUG!") {
            panic!("the planted bug");
        }
    }

    fn seeds(out: &mut Vec<Vec<u8>>) {
        out.push(b"hello".to_vec());
        out.push(b"a longer seed with some words in it".to_vec());
    }

    static PLANTED: Target = Target { name: "planted", run: planted, seeds, dict: &[b"BUG!"], max_len: 64, smoke_execs: 4000, ..Target::BASE };

    #[test]
    fn smoke_finds_and_minimises_a_planted_panic() {
        let finding = smoke(&PLANTED, &[]).expect("smoke finds the planted panic");
        assert_eq!(finding.class, Class::Panic);
        assert_eq!(finding.message, "the planted bug");
        assert_eq!(finding.signature, format!("panic:{}:{PLANTED_LINE}", file!()), "the signature names the planted panic's line");
        assert_eq!(finding.input, b"BUG!", "minimised to the marker alone");
        assert!(matches!(finding.origin, Origin::Mutated(_)), "found by mutation: {:?}", finding.origin);

        let report = smoke_report(&PLANTED, &finding, "fuzz_planted");
        assert!(report.starts_with("fuzz target planted: panic at "), "{report}");
        assert!(report.contains("minimised to 4 bytes: 42554721"), "{report}");
        assert!(report.contains("MAKEPAD_FUZZ_AT="), "{report}");

        assert!(smoke(&PLANTED, &[("starts with the marker", b"BUG! regress")]).is_some_and(|f| f.origin == Origin::Regress(String::from("starts with the marker"))), "a regress input runs first");
    }

    /// An arithmetic check: add overflow where overflow checks are on (the JIT's
    /// `release-checks`), and division by zero, which Rust checks in every profile.
    fn overflow(input: &[u8]) {
        use std::hint::black_box;
        if let [first, second, ..] = input {
            let _ = black_box(black_box(*first) + black_box(*second));
            let _ = black_box(black_box(*first) / black_box(*second));
        }
    }

    static OVERFLOW: Target = Target { name: "overflow", run: overflow, seeds: |out| out.push(vec![1, 2, 3]), smoke_execs: 2000, max_len: 16, ..Target::BASE };

    #[test]
    fn an_overflow_panic_is_its_own_class() {
        let finding = smoke(&OVERFLOW, &[]).expect("smoke finds the overflow");
        assert_eq!(finding.class, Class::Overflow, "{finding:?}");
        assert!(finding.message.starts_with("attempt to"), "{}", finding.message);
        assert_eq!(finding.input.len(), 2, "two bytes are enough to overflow: {:?}", finding.input);
    }
}

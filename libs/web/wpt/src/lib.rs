#![forbid(unsafe_code)]

//! A WPT-compatible CSS conformance runner for the MakepadOS web browser.
//!
//! It runs the four kinds of CSS tests the Web Platform Tests use:
//! reftests (`<link rel=match|mismatch>`, rendered by the software
//! rasterizer and compared pixel by pixel within `<meta name=fuzzy>`),
//! crashtests, `check-layout-th.js` layout assertions and `testharness.js` tests. Pages
//! load through [`WptLoopbackServer`] from a built-in corpus, a WPT checkout on
//! disk (`MAKEPAD_WPT_ROOT`) or both. A pool of
//! worker threads each reuses one script-free and one scripted
//! `PageSession`, so a run costs no thread or realm per test.
//!
//! [`WptReport`] scores a run per module and per test kind, as JSON and
//! Markdown, and [`compare_reports`] diffs two runs (fixed and regressed).
//! Next to test files it counts subtests as wpt.fyi does
//! ([`WptCaseResult::subtest_score`]).
//!
//! The `cts-web` runner (`cts_web_core`, enabled via `--features cts-3d`) runs external suites
//! headless, on a loopback `http://localhost` origin: any directory of a WPT checkout
//! (`cts_wpt`), and the WebGL 1/2 (Khronos) and WebGPU CTS.

mod corpus_core;
mod corpus_hard;
mod corpus_modern;
mod corpus_real_pages;
mod corpus_wave3;
mod corpus_wave4;
mod corpus_wave5;
#[cfg(feature = "cts-3d")]
pub mod cts_web_core;
#[cfg(feature = "cts-3d")]
mod cts_web_devices;
#[cfg(feature = "cts-3d")]
pub mod cts_web_report;
#[cfg(feature = "cts-3d")]
pub mod cts_web_server;
#[cfg(feature = "cts-3d")]
mod cts_wpt_handlers;
#[cfg(feature = "cts-3d")]
pub mod cts_webaudio;
#[cfg(feature = "cts-3d")]
pub mod cts_webgl;
#[cfg(feature = "cts-3d")]
pub mod cts_webgpu;
#[cfg(feature = "cts-3d")]
pub mod cts_wpt;
mod discovery;
mod http_pipes;
mod http_server;
mod http_sub;
#[cfg(test)]
mod http_tests;
mod runner;
mod script_tests;
mod shims;
mod testdriver;
mod xhtml;

pub use discovery::{case_for, discover_wpt_dir, module_key, parse_metadata, wpt_root_from_env, PageMetadata};
pub use http_server::{LoopbackPorts, WptLoopbackServer, WptLoopbackTransport};
pub use runner::{run_wpt_cases, WptFsTransport};

use makepad_web_paint::{FuzzySpec, PixelDiff};
use makepad_web_types::Size;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WptTestKind {
    Reftest,
    Crashtest,
    CheckLayout,
    Testharness,
}

impl WptTestKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Crashtest => "crashtest",
            Self::Reftest => "reftest",
            Self::CheckLayout => "check_layout",
            Self::Testharness => "testharness",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefRelation {
    Match,
    Mismatch,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReftestLink {
    pub relation: RefRelation,
    /// Path under the served root (`css/CSS2/box/ref.html`, `corpus/...`).
    pub ref_path: String,
    pub fuzzy: FuzzySpec,
}

#[derive(Clone, Debug)]
pub struct WptCase {
    /// `CSS2/box/border-box-001`.
    pub id: String,
    /// `CSS2/box`, `css-flexbox`.
    pub module: String,
    /// Served at `http://wpt.test/<rel_path>`.
    pub rel_path: String,
    /// Query/fragment variants share this case's ID and score.
    pub variants: Vec<String>,
    pub kind: WptTestKind,
    /// The references of a reftest.
    pub refs: Vec<ReftestLink>,
    /// False lets a reftest load without a JavaScript realm.
    pub has_script: bool,
    pub skip_reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WptOutcome {
    Pass,
    Fail,
    Skip,
    Timeout,
    Error,
}

impl WptOutcome {
    pub fn name(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
            Self::Timeout => "TIMEOUT",
            Self::Error => "ERROR",
        }
    }

    fn from_name(s: &str) -> Option<Self> {
        [Self::Pass, Self::Fail, Self::Skip, Self::Timeout, Self::Error].into_iter().find(|o| o.name() == s)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WptSubtestResult {
    pub name: String,
    pub passed: bool,
    pub message: Option<String>,
}

#[derive(Clone, Debug)]
pub struct WptCaseResult {
    pub id: String,
    pub module: String,
    pub kind: WptTestKind,
    pub outcome: WptOutcome,
    pub elapsed_us: u64,
    pub detail: String,
    pub diff: Option<PixelDiff>,
    /// A harness page's subtests (those that finished before a timeout,
    /// and the rest as failed). A case with variants holds every variant's,
    /// one entry standing for a variant that reported none (a reftest's).
    pub subtests: Vec<WptSubtestResult>,
}

impl WptCaseResult {
    /// `(passed, total)` subtests as wpt.fyi counts them: the reported
    /// subtests, else one for the page's own outcome (a reftest, or a
    /// harness page that timed out or failed before reporting any); a skip
    /// counts none.
    pub fn subtest_score(&self) -> (usize, usize) {
        match self.outcome {
            WptOutcome::Skip => (0, 0),
            _ if self.subtests.is_empty() => (usize::from(self.outcome == WptOutcome::Pass), 1),
            _ => (self.subtests.iter().filter(|t| t.passed).count(), self.subtests.len()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct WptRunConfig {
    /// 800 x 600, as WPT renders.
    pub viewport: Size,
    pub wpt_root: Option<PathBuf>,
    pub threads: usize,
    /// Wall-clock bound on one page load and one harness run.
    pub per_test_timeout: Duration,
    /// Serve the built-in `testharness.js` family instead of the checkout's.
    pub use_fast_shims: bool,
    /// Off by default, and off for every published score: the fast harness also runs a
    /// `<body onload>` attribute the engine did not make the window's load handler.
    pub body_onload_stand_in: bool,
    /// Also paint each screen snapshot as a culled scene and require exact
    /// agreement with the reference display list before WPT fuzzy matching.
    pub verify_scenes: bool,
    /// Keeps cases whose module starts with this.
    pub module_filter: Option<String>,
    /// Keeps cases whose id contains this.
    pub name_filter: Option<String>,
    /// Writes `test`, `ref` and `diff` PPMs of failing reftests here.
    pub dump_diff_dir: Option<PathBuf>,
    pub max_tests: Option<usize>,
}

impl Default for WptRunConfig {
    fn default() -> Self {
        Self {
            viewport: Size::new(800.0, 600.0),
            wpt_root: None,
            threads: std::thread::available_parallelism().map_or(4, |n| n.get()).min(8),
            per_test_timeout: Duration::from_secs(5),
            use_fast_shims: true,
            body_onload_stand_in: false,
            verify_scenes: false,
            module_filter: None,
            name_filter: None,
            dump_diff_dir: None,
            max_tests: None,
        }
    }
}

impl WptRunConfig {
    /// The cases this configuration's filters keep, in order.
    pub fn select<'a>(&self, cases: &'a [WptCase]) -> Vec<&'a WptCase> {
        let keep = |c: &&WptCase| {
            self.module_filter.as_ref().is_none_or(|m| c.module.starts_with(m.as_str()))
                && self.name_filter.as_ref().is_none_or(|n| c.id.contains(n.as_str()))
        };
        cases.iter().filter(keep).take(self.max_tests.unwrap_or(usize::MAX)).collect()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModuleScore {
    pub module: String,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub timeout: usize,
    pub errors: usize,
    pub crashtest_pass: usize,
    pub crashtest_total: usize,
    pub reftest_pass: usize,
    pub reftest_total: usize,
    pub check_layout_pass: usize,
    pub check_layout_total: usize,
    pub testharness_pass: usize,
    pub testharness_total: usize,
    /// wpt.fyi's subtests ([`WptCaseResult::subtest_score`]) of every kind.
    pub subtests_passed: usize,
    pub subtests_total: usize,
    /// The part of those from check-layout and testharness pages.
    pub harness_subtests_passed: usize,
    pub harness_subtests_total: usize,
}

impl ModuleScore {
    pub fn total(&self) -> usize {
        self.passed + self.failed + self.skipped + self.timeout + self.errors
    }

    pub fn pass_rate_pct(&self) -> f64 {
        pct(self.passed, self.total() - self.skipped)
    }

    pub fn subtest_pass_rate_pct(&self) -> f64 {
        pct(self.subtests_passed, self.subtests_total)
    }
}

fn pct(n: usize, d: usize) -> f64 {
    if d == 0 { 0.0 } else { n as f64 * 100.0 / d as f64 }
}

#[derive(Clone, Debug, Default)]
pub struct WptReport {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub timeout: usize,
    pub errors: usize,
    /// As [`ModuleScore`]'s, over every module.
    pub subtests_passed: usize,
    pub subtests_total: usize,
    pub harness_subtests_passed: usize,
    pub harness_subtests_total: usize,
    pub elapsed_ms: u64,
    /// Sorted by module.
    pub modules: Vec<ModuleScore>,
    pub results: Vec<WptCaseResult>,
}

pub(crate) fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl WptReport {
    /// Scores `results` (kept in the given order).
    pub fn from_results(results: Vec<WptCaseResult>, elapsed_ms: u64) -> Self {
        let mut modules: HashMap<String, ModuleScore> = HashMap::new();
        let mut r = WptReport { elapsed_ms, ..Self::default() };
        for c in &results {
            let m = modules.entry(c.module.clone()).or_insert_with(|| ModuleScore { module: c.module.clone(), ..Default::default() });
            let pass = c.outcome == WptOutcome::Pass;
            let (count, total) = match c.outcome {
                WptOutcome::Pass => (&mut r.passed, &mut m.passed),
                WptOutcome::Fail => (&mut r.failed, &mut m.failed),
                WptOutcome::Skip => (&mut r.skipped, &mut m.skipped),
                WptOutcome::Timeout => (&mut r.timeout, &mut m.timeout),
                WptOutcome::Error => (&mut r.errors, &mut m.errors),
            };
            *count += 1;
            *total += 1;
            if c.outcome != WptOutcome::Skip {
                let (p, t) = match c.kind {
                    WptTestKind::Crashtest => (&mut m.crashtest_pass, &mut m.crashtest_total),
                    WptTestKind::Reftest => (&mut m.reftest_pass, &mut m.reftest_total),
                    WptTestKind::CheckLayout => (&mut m.check_layout_pass, &mut m.check_layout_total),
                    WptTestKind::Testharness => (&mut m.testharness_pass, &mut m.testharness_total),
                };
                *t += 1;
                *p += usize::from(pass);
            }
            let (sp, st) = c.subtest_score();
            m.subtests_passed += sp;
            m.subtests_total += st;
            if matches!(c.kind, WptTestKind::CheckLayout | WptTestKind::Testharness) {
                m.harness_subtests_passed += sp;
                m.harness_subtests_total += st;
            }
        }
        for m in modules.values() {
            r.subtests_passed += m.subtests_passed;
            r.subtests_total += m.subtests_total;
            r.harness_subtests_passed += m.harness_subtests_passed;
            r.harness_subtests_total += m.harness_subtests_total;
        }
        r.total = results.len();
        r.modules = modules.into_values().collect();
        r.modules.sort_by(|a, b| a.module.cmp(&b.module));
        r.results = results;
        r
    }

    /// Passed over the tests that ran (skips left out).
    pub fn pass_rate_pct(&self) -> f64 {
        pct(self.passed, self.total - self.skipped)
    }

    /// Passed subtests over all of them, as wpt.fyi scores a run.
    pub fn subtest_pass_rate_pct(&self) -> f64 {
        pct(self.subtests_passed, self.subtests_total)
    }

    pub fn tests_per_sec(&self) -> f64 {
        if self.elapsed_ms == 0 { 0.0 } else { self.total as f64 * 1000.0 / self.elapsed_ms as f64 }
    }

    pub fn to_json(&self) -> String {
        let mut s = format!(
            "{{\"total\":{},\"passed\":{},\"failed\":{},\"skipped\":{},\"timeout\":{},\"errors\":{},\"elapsed_ms\":{},\"pass_rate_pct\":{:.2},\
             \"subtests_passed\":{},\"subtests_total\":{},\"subtest_pass_rate_pct\":{:.2},\"harness_subtests_passed\":{},\"harness_subtests_total\":{},\"modules\":[",
            self.total, self.passed, self.failed, self.skipped, self.timeout, self.errors, self.elapsed_ms, self.pass_rate_pct(),
            self.subtests_passed, self.subtests_total, self.subtest_pass_rate_pct(), self.harness_subtests_passed, self.harness_subtests_total
        );
        for (i, m) in self.modules.iter().enumerate() {
            s.push_str(&format!(
                "{}{{\"module\":{},\"passed\":{},\"failed\":{},\"skipped\":{},\"timeout\":{},\"errors\":{},\"total\":{},\"pass_rate_pct\":{:.2},\"crashtest\":[{},{}],\"reftest\":[{},{}],\"check_layout\":[{},{}],\"testharness\":[{},{}],\
                 \"subtests_passed\":{},\"subtests_total\":{},\"subtest_pass_rate_pct\":{:.2},\"harness_subtests_passed\":{},\"harness_subtests_total\":{}}}",
                if i > 0 { "," } else { "" }, json_str(&m.module), m.passed, m.failed, m.skipped, m.timeout, m.errors, m.total(),
                m.pass_rate_pct(), m.crashtest_pass, m.crashtest_total, m.reftest_pass, m.reftest_total, m.check_layout_pass, m.check_layout_total,
                m.testharness_pass, m.testharness_total,
                m.subtests_passed, m.subtests_total, m.subtest_pass_rate_pct(), m.harness_subtests_passed, m.harness_subtests_total
            ));
        }
        s.push_str("],\"results\":[");
        for (i, c) in self.results.iter().enumerate() {
            s.push_str(&format!(
                "{}{{\"id\":{},\"module\":{},\"kind\":\"{}\",\"outcome\":\"{}\",\"elapsed_us\":{},\"detail\":{}",
                if i > 0 { "," } else { "" }, json_str(&c.id), json_str(&c.module), c.kind.name(), c.outcome.name(),
                c.elapsed_us, json_str(&c.detail)
            ));
            if let Some(d) = c.diff {
                s.push_str(&format!(",\"diff_pixels\":{},\"max_channel_delta\":{}", d.diff_pixels, d.max_channel_delta));
            }
            let subtests: Vec<String> = c.subtests.iter().map(|t| format!(
                "{{\"name\":{},\"passed\":{},\"message\":{}}}",
                json_str(&t.name), t.passed, t.message.as_deref().map_or_else(|| "null".into(), json_str)
            )).collect();
            s.push_str(&format!(",\"subtests\":[{}]}}", subtests.join(",")));
        }
        s.push_str("]}");
        s
    }

    /// Reads back the cases of [`to_json`](Self::to_json): ids, modules,
    /// kinds, outcomes, details and subtests, enough for [`compare_reports`]
    /// and the same scores.
    pub fn from_json(json: &str) -> Option<Self> {
        let v = runner::parse_json(json)?;
        let mut results = Vec::new();
        for c in v.get("results")?.as_arr()? {
            let kind = match c.get("kind")?.as_str()? {
                "crashtest" => WptTestKind::Crashtest,
                "reftest" => WptTestKind::Reftest,
                "check_layout" => WptTestKind::CheckLayout,
                _ => WptTestKind::Testharness,
            };
            results.push(WptCaseResult {
                id: c.get("id")?.as_str()?.to_owned(),
                module: c.get("module")?.as_str()?.to_owned(),
                kind,
                outcome: WptOutcome::from_name(c.get("outcome")?.as_str()?)?,
                elapsed_us: c.get("elapsed_us").and_then(|v| v.as_f64()).unwrap_or(0.0) as u64,
                detail: c.get("detail").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                diff: None,
                subtests: c.get("subtests").and_then(|v| v.as_arr()).map_or_else(Vec::new, |list| {
                    list.iter().map(|t| WptSubtestResult {
                        name: t.get("name").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                        passed: t.get("passed") == Some(&runner::Json::Bool(true)),
                        message: t.get("message").and_then(|v| v.as_str()).map(str::to_owned),
                    }).collect()
                }),
            });
        }
        let elapsed = v.get("elapsed_ms").and_then(|v| v.as_f64()).unwrap_or(0.0) as u64;
        Some(Self::from_results(results, elapsed))
    }

    pub fn to_markdown(&self) -> String {
        let mut s = String::from(
            "| Module | Pass | Fail | Skip | Timeout | Error | Total | Pass % | Reftest | check-layout | testharness | Subtests | Subtest % |\n\
             |---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n",
        );
        for m in &self.modules {
            s.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} | {:.1} | {}/{} | {}/{} | {}/{} | {}/{} | {:.1} |\n",
                m.module, m.passed, m.failed, m.skipped, m.timeout, m.errors, m.total(), m.pass_rate_pct(),
                m.reftest_pass, m.reftest_total, m.check_layout_pass, m.check_layout_total, m.testharness_pass, m.testharness_total,
                m.subtests_passed, m.subtests_total, m.subtest_pass_rate_pct()
            ));
        }
        let crashes: usize = self.modules.iter().map(|m| m.crashtest_total).sum();
        let survived: usize = self.modules.iter().map(|m| m.crashtest_pass).sum();
        let reftest_passed = self.subtests_passed - self.harness_subtests_passed - survived;
        let reftest_total = self.subtests_total - self.harness_subtests_total - crashes;
        s.push_str(&format!(
            "| **All** | **{}** | **{}** | **{}** | **{}** | **{}** | **{}** | **{:.1}** | | | | **{}/{}** | **{:.1}** |\n\n\
             {} tests in {} ms ({:.0} tests/s)\n\n\
             Subtests (as wpt.fyi counts them): {}/{} ({:.1}%): reftest {}/{}, check-layout and testharness {}/{}\n",
            self.passed, self.failed, self.skipped, self.timeout, self.errors, self.total, self.pass_rate_pct(),
            self.subtests_passed, self.subtests_total, self.subtest_pass_rate_pct(),
            self.total, self.elapsed_ms, self.tests_per_sec(),
            self.subtests_passed, self.subtests_total, self.subtest_pass_rate_pct(),
            reftest_passed, reftest_total, self.harness_subtests_passed, self.harness_subtests_total
        ));
        if crashes > 0 {
            s.push_str(&format!("Crashtests: {survived}/{crashes}\n"));
        }
        s
    }
}

/// What changed between two runs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReportDiff {
    pub before_passed: usize,
    pub after_passed: usize,
    /// wpt.fyi's subtests ([`WptReport::subtests_passed`]) of either run.
    pub before_subtests_passed: usize,
    pub after_subtests_passed: usize,
    pub before_subtests_total: usize,
    pub after_subtests_total: usize,
    /// `(module, before %, after %)` for every module in either run.
    pub module_deltas: Vec<(String, f64, f64)>,
    /// Ids that did not pass before (failed, timed out, skipped) and pass now.
    pub fixed: Vec<String>,
    /// Ids that passed before and do not now (or are gone).
    pub regressions: Vec<String>,
}

impl ReportDiff {
    pub fn to_markdown(&self) -> String {
        let mut s = format!(
            "Passed {} -> {} ({:+})\nSubtests passed {}/{} -> {}/{} ({:+} passed, {:+} total)\n\n\
             | Module | Before % | After % | Delta |\n|---|---:|---:|---:|\n",
            self.before_passed, self.after_passed, self.after_passed as i64 - self.before_passed as i64,
            self.before_subtests_passed, self.before_subtests_total, self.after_subtests_passed, self.after_subtests_total,
            self.after_subtests_passed as i64 - self.before_subtests_passed as i64,
            self.after_subtests_total as i64 - self.before_subtests_total as i64
        );
        for (m, b, a) in &self.module_deltas {
            s.push_str(&format!("| {m} | {b:.1} | {a:.1} | {:+.1} |\n", a - b));
        }
        for (title, list) in [("Fixed", &self.fixed), ("Regressions", &self.regressions)] {
            if !list.is_empty() {
                s.push_str(&format!("\n{title} ({}):\n", list.len()));
                for id in list {
                    s.push_str(&format!("- {id}\n"));
                }
            }
        }
        s
    }
}

pub fn compare_reports(before: &WptReport, after: &WptReport) -> ReportDiff {
    let outcome = |r: &WptReport| r.results.iter().map(|c| (c.id.clone(), c.outcome)).collect::<HashMap<_, _>>();
    let (b, a) = (outcome(before), outcome(after));
    let mut d = ReportDiff {
        before_passed: before.passed,
        after_passed: after.passed,
        before_subtests_passed: before.subtests_passed,
        after_subtests_passed: after.subtests_passed,
        before_subtests_total: before.subtests_total,
        after_subtests_total: after.subtests_total,
        ..Default::default()
    };
    let mut modules: Vec<String> = before.modules.iter().chain(&after.modules).map(|m| m.module.clone()).collect();
    modules.sort();
    modules.dedup();
    let rate = |r: &WptReport, m: &str| r.modules.iter().find(|s| s.module == m).map_or(0.0, ModuleScore::pass_rate_pct);
    d.module_deltas = modules.into_iter().map(|m| (m.clone(), rate(before, &m), rate(after, &m))).collect();
    for c in &after.results {
        if c.outcome == WptOutcome::Pass && b.get(&c.id).is_some_and(|o| *o != WptOutcome::Pass) {
            d.fixed.push(c.id.clone());
        }
    }
    for c in &before.results {
        if c.outcome == WptOutcome::Pass && a.get(&c.id) != Some(&WptOutcome::Pass) {
            d.regressions.push(c.id.clone());
        }
    }
    d
}

/// The built-in corpus: its cases and the files it serves.
pub struct BuiltinCorpus {
    pub cases: Vec<WptCase>,
    /// Path under `http://wpt.test/` to its bytes and content type.
    pub files: HashMap<String, (Vec<u8>, &'static str)>,
}

pub fn builtin_corpus() -> BuiltinCorpus {
    let mut b = corpus_core::Builder::default();
    corpus_core::add(&mut b);
    corpus_modern::add(&mut b);
    corpus_hard::add(&mut b);
    corpus_wave3::add(&mut b);
    corpus_wave4::add(&mut b);
    corpus_wave5::add(&mut b);
    corpus_real_pages::add(&mut b);
    BuiltinCorpus { cases: b.cases, files: b.files }
}

pub fn run_builtin_corpus(config: &WptRunConfig) -> WptReport {
    let corpus = builtin_corpus();
    run_wpt_cases(&corpus.cases, Arc::new(corpus.files), config)
}

const USAGE: &str = "usage: wpt-css [--builtin] [--wpt-root DIR] [--subdir css] [--module PREFIX] [--filter TEXT] \
[--threads N] [--timeout-ms N] [--max N] [--viewport WxH] [--real-testharness] [--body-onload-stand-in] [--verify-scenes] [--dump-diff DIR] [--json FILE] [--markdown] [--baseline FILE]\n\
A corpus cut down to css/ also needs the helper scripts that CSS tests load from other directories \
(for example html/resources/common.js, wai-aria/scripts/aria-utils.js, web-animations/testcommon.js, \
html/semantics/popovers/resources/popover-utils.js); a script the tree lacks is named on stderr.";

/// The `wpt-css` command line returns 1 for baseline regressions or errors
/// during scene verification, 2 for usage or I/O errors, and 0 otherwise.
pub fn cli_main(args: &[String]) -> i32 {
    let mut config = WptRunConfig { wpt_root: wpt_root_from_env(), ..WptRunConfig::default() };
    let (mut builtin, mut subdir, mut json, mut markdown, mut baseline) = (false, None, None, false, None);
    let mut crash_page = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().ok_or(());
        let ok = match arg.as_str() {
            "--builtin" => { builtin = true; Ok(()) }
            "--markdown" => { markdown = true; Ok(()) }
            "--real-testharness" => { config.use_fast_shims = false; Ok(()) }
            "--body-onload-stand-in" => { config.body_onload_stand_in = true; Ok(()) }
            "--verify-scenes" => { config.verify_scenes = true; Ok(()) }
            "--crash-page" => value().map(|v| crash_page = Some(v)),
            "--wpt-root" => value().map(|v| config.wpt_root = Some(v.into())),
            "--subdir" => value().map(|v| subdir = Some(v)),
            "--module" => value().map(|v| config.module_filter = Some(v)),
            "--filter" => value().map(|v| config.name_filter = Some(v)),
            "--dump-diff" => value().map(|v| config.dump_diff_dir = Some(v.into())),
            "--json" => value().map(|v| json = Some(v)),
            "--baseline" => value().map(|v| baseline = Some(v)),
            "--threads" => value().and_then(|v| v.parse().map(|n: usize| config.threads = n.max(1)).map_err(|_| ())),
            "--max" => value().and_then(|v| v.parse().map(|n| config.max_tests = Some(n)).map_err(|_| ())),
            "--viewport" => value().and_then(|v| {
                let (w, h) = v.split_once('x').ok_or(())?;
                let side = |s: &str| s.parse::<f32>().ok().filter(|n| n.is_finite() && *n >= 1.0).ok_or(());
                config.viewport = Size::new(side(w)?, side(h)?);
                Ok(())
            }),
            "--timeout-ms" => value().and_then(|v| v.parse().map(|n| config.per_test_timeout = Duration::from_millis(n)).map_err(|_| ())),
            "--help" | "-h" => { println!("{USAGE}"); return 0; }
            _ => Err(()),
        };
        if ok.is_err() {
            eprintln!("wpt-css: bad argument {arg}\n{USAGE}");
            return 2;
        }
    }
    if let Some(path) = crash_page {
        // Internal native worker. No directory walk or output files in a child.
        let base = path.split(['?', '#']).next().unwrap_or(&path);
        let Some(mut case) = case_for(base, &PageMetadata::default()) else { return 2 };
        if config.wpt_root.is_none() || case.kind != WptTestKind::Crashtest { return 2 }
        case.rel_path = path;
        let timeout = config.per_test_timeout;
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(run_wpt_cases(&[case], Arc::default(), &config));
        });
        return match receive.recv_timeout(timeout) {
            Ok(report) => {
                println!("{}", report.to_json());
                0
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => 124,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => 1,
        };
    }
    let report = if builtin || config.wpt_root.is_none() {
        run_builtin_corpus(&config)
    } else {
        let root = config.wpt_root.clone().expect("checked");
        match discover_wpt_dir(&root, Some(subdir.as_deref().unwrap_or("css"))) {
            Ok(cases) => {
                // In the JIT the executable is the host, not this CLI.
                let exe = std::env::current_exe().ok().filter(|p| p.file_stem().is_some_and(|s| s == "wpt-css"));
                runner::run_cases(&cases, Arc::default(), &config, exe.as_deref())
            }
            Err(e) => {
                eprintln!("wpt-css: cannot read {}: {e}", root.display());
                return 2;
            }
        }
    };
    if markdown {
        print!("{}", report.to_markdown());
    } else {
        println!(
            "{}/{} tests passed ({:.1}%) | {}/{} subtests passed ({:.1}%) in {} ms",
            report.passed, report.total, report.pass_rate_pct(),
            report.subtests_passed, report.subtests_total, report.subtest_pass_rate_pct(), report.elapsed_ms
        );
    }
    if let Some(path) = json {
        if let Err(e) = std::fs::write(&path, report.to_json()) {
            eprintln!("wpt-css: cannot write {path}: {e}");
            return 2;
        }
    }
    if let Some(path) = baseline {
        let Some(before) = std::fs::read_to_string(&path).ok().and_then(|s| WptReport::from_json(&s)) else {
            eprintln!("wpt-css: cannot read baseline {path}");
            return 2;
        };
        let diff = compare_reports(&before, &report);
        print!("\n{}", diff.to_markdown());
        if !diff.regressions.is_empty() {
            return 1;
        }
    }
    if config.verify_scenes {
        let mut failed = false;
        for result in report.results.iter().filter(|r| r.outcome == WptOutcome::Error) {
            eprintln!("{} {}", result.id, result.detail);
            failed = true;
        }
        if failed { return 1; }
    }
    0
}

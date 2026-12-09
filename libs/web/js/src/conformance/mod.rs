//! A Test262-compatible conformance runner: the built-in Test262-format
//! corpus, or an official TC39 Test262 checkout (`MAKEPAD_TEST262_ROOT`),
//! run in fresh realms and scored per category as JSON or Markdown.

use crate::EvalPhase;
use std::collections::HashMap;
use std::path::PathBuf;

mod corpus_builtins;
mod corpus_lang;
mod corpus_w3_core;
mod corpus_w3_data;
mod corpus_w4_modern;
mod corpus_w4_runtime;
mod corpus_w5_data;
mod corpus_w5_lang;
pub(crate) mod agent;
pub mod frontmatter;
pub mod harness;
pub mod loader;
pub mod runner;

pub use frontmatter::{category_for_path, discover_test262_dir, parse_frontmatter, test262_root_from_env, UNSUPPORTED_NON_CORE_FEATURES};
pub use harness::{install_test262_host, Test262Host};
pub use runner::{run_builtin_corpus, run_test262_cases};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Test262Flag {
    OnlyStrict,
    NoStrict,
    Module,
    Raw,
    Async,
    CanBlockIsFalse,
    CanBlockIsTrue,
    Generated,
    NonDeterministic,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Test262Negative {
    pub phase: EvalPhase,
    pub error_type: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Test262Metadata {
    pub description: String,
    pub esid: Option<String>,
    pub flags: Vec<Test262Flag>,
    pub includes: Vec<String>,
    pub features: Vec<String>,
    pub negative: Option<Test262Negative>,
}

impl Test262Metadata {
    pub fn has_flag(&self, flag: Test262Flag) -> bool {
        self.flags.contains(&flag)
    }
}

#[derive(Clone, Debug)]
pub struct Test262Case {
    /// Path relative to the test root, e.g. `language/expressions/this/sloppy-box.js`.
    pub id: String,
    /// Scoreboard category, e.g. `language/expressions`, `built-ins/Math`.
    pub category: String,
    /// The test source, frontmatter included.
    pub source: String,
    pub meta: Test262Metadata,
    /// The file on disk, for an official checkout; `None` in the built-in corpus.
    pub disk_path: Option<PathBuf>,
    pub skip_reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Test262Outcome {
    Pass,
    Fail,
    Skip,
    Timeout,
    Error,
}

impl Test262Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Test262Outcome::Pass => "pass",
            Test262Outcome::Fail => "fail",
            Test262Outcome::Skip => "skip",
            Test262Outcome::Timeout => "timeout",
            Test262Outcome::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Pass, Self::Fail, Self::Skip, Self::Timeout, Self::Error].into_iter().find(|o| o.as_str() == s)
    }
}

#[derive(Clone, Debug)]
pub struct Test262CaseResult {
    pub id: String,
    pub category: String,
    pub outcome: Test262Outcome,
    pub elapsed_us: u64,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct Test262RunConfig {
    pub jit_backend: Option<std::sync::Arc<dyn crate::jit::JsJitBackend>>,
    /// An official TC39 Test262 checkout (`MAKEPAD_TEST262_ROOT`).
    pub test262_root: Option<PathBuf>,
    /// Worker threads (`1` in unit tests; up to 8 in the CLI).
    pub threads: usize,
    /// Safepoint fuel per entry into each test realm.
    pub ops_budget: u64,
    pub max_heap_bytes: usize,
    pub max_call_depth: usize,
    /// RegExp backtracking steps per match.
    pub max_regex_steps: u64,
    /// Microtasks drained per test and mode.
    pub max_microtasks: usize,
    /// Skip tests naming non-ECMA-262 / Stage 3 / Intl402 features.
    pub skip_unsupported_features: bool,
    /// Keep only categories starting with this prefix.
    pub category_filter: Option<String>,
    /// Keep only ids containing this text.
    pub name_filter: Option<String>,
    pub max_tests: Option<usize>,
}

impl Default for Test262RunConfig {
    fn default() -> Self {
        Test262RunConfig {
            jit_backend: None,
            test262_root: None,
            threads: 1,
            ops_budget: 250_000,
            max_heap_bytes: 32 * 1024 * 1024,
            max_call_depth: 256,
            max_regex_steps: 250_000,
            max_microtasks: 10_000,
            skip_unsupported_features: true,
            category_filter: None,
            name_filter: None,
            max_tests: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CategoryScore {
    pub category: String,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub timeout: usize,
    pub error: usize,
}

impl CategoryScore {
    pub fn executed(&self) -> usize {
        self.passed + self.failed + self.timeout + self.error
    }

    pub fn total(&self) -> usize {
        self.executed() + self.skipped
    }

    pub fn pass_rate_pct(&self) -> f64 {
        pct(self.passed, self.executed())
    }

    fn add(&mut self, outcome: Test262Outcome) {
        match outcome {
            Test262Outcome::Pass => self.passed += 1,
            Test262Outcome::Fail => self.failed += 1,
            Test262Outcome::Skip => self.skipped += 1,
            Test262Outcome::Timeout => self.timeout += 1,
            Test262Outcome::Error => self.error += 1,
        }
    }
}

fn pct(n: usize, d: usize) -> f64 {
    if d == 0 { 0.0 } else { 100.0 * n as f64 / d as f64 }
}

#[derive(Clone, Debug)]
pub struct Test262Report {
    pub total: usize,
    pub executed: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub timeout: usize,
    pub error: usize,
    pub elapsed_ms: u64,
    /// Sorted by category name.
    pub categories: Vec<CategoryScore>,
    pub results: Vec<Test262CaseResult>,
}

fn json_str(s: &str) -> String {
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

impl Test262Report {
    /// Totals and per-category scores of `results`.
    pub fn from_results(results: Vec<Test262CaseResult>, elapsed_ms: u64) -> Self {
        let mut all = CategoryScore::default();
        let mut cats: HashMap<String, CategoryScore> = HashMap::new();
        for r in &results {
            all.add(r.outcome);
            let c = cats.entry(r.category.clone()).or_insert_with(|| CategoryScore { category: r.category.clone(), ..Default::default() });
            c.add(r.outcome);
        }
        let mut categories: Vec<CategoryScore> = cats.into_values().collect();
        categories.sort_by(|a, b| a.category.cmp(&b.category));
        Test262Report {
            total: all.total(),
            executed: all.executed(),
            passed: all.passed,
            failed: all.failed,
            skipped: all.skipped,
            timeout: all.timeout,
            error: all.error,
            elapsed_ms,
            categories,
            results,
        }
    }

    pub fn pass_rate_pct(&self) -> f64 {
        pct(self.passed, self.executed)
    }

    pub fn to_json(&self) -> String {
        let mut o = String::new();
        o.push_str(&format!(
            "{{\n  \"total\": {}, \"executed\": {}, \"passed\": {}, \"failed\": {}, \"skipped\": {}, \"timeout\": {}, \"error\": {}, \"elapsed_ms\": {}, \"pass_rate_pct\": {:.2},\n",
            self.total, self.executed, self.passed, self.failed, self.skipped, self.timeout, self.error, self.elapsed_ms, self.pass_rate_pct()
        ));
        o.push_str("  \"categories\": [\n");
        for (i, c) in self.categories.iter().enumerate() {
            o.push_str(&format!(
                "    {{\"category\": {}, \"passed\": {}, \"failed\": {}, \"skipped\": {}, \"timeout\": {}, \"error\": {}}}{}\n",
                json_str(&c.category), c.passed, c.failed, c.skipped, c.timeout, c.error,
                if i + 1 < self.categories.len() { "," } else { "" }
            ));
        }
        o.push_str("  ],\n  \"results\": [\n");
        for (i, r) in self.results.iter().enumerate() {
            o.push_str(&format!(
                "    {{\"id\": {}, \"category\": {}, \"outcome\": \"{}\", \"elapsed_us\": {}, \"detail\": {}}}{}\n",
                json_str(&r.id), json_str(&r.category), r.outcome.as_str(), r.elapsed_us, json_str(&r.detail),
                if i + 1 < self.results.len() { "," } else { "" }
            ));
        }
        o.push_str("  ]\n}\n");
        o
    }

    /// Reads a report written by `to_json` (the baseline of a regression check).
    pub fn from_json(text: &str) -> Option<Self> {
        let v = json::parse(text)?;
        let results = v.get("results")?.as_array()?.iter().map(|r| {
            Some(Test262CaseResult {
                id: r.get("id")?.as_str()?.to_string(),
                category: r.get("category")?.as_str()?.to_string(),
                outcome: Test262Outcome::parse(r.get("outcome")?.as_str()?)?,
                elapsed_us: r.get("elapsed_us").and_then(|e| e.as_f64()).unwrap_or(0.0) as u64,
                detail: r.get("detail").and_then(|d| d.as_str()).unwrap_or("").to_string(),
            })
        });
        let results = results.collect::<Option<Vec<_>>>()?;
        let elapsed = v.get("elapsed_ms").and_then(|e| e.as_f64()).unwrap_or(0.0) as u64;
        Some(Test262Report::from_results(results, elapsed))
    }

    pub fn to_markdown(&self) -> String {
        let mut o = String::new();
        o.push_str("# makepad-js Test262 scoreboard\n\n");
        o.push_str(&format!(
            "**{} / {} passed ({:.1}%)** of {} executed; {} failed, {} timeout, {} error, {} skipped; {} ms.\n\n",
            self.passed, self.executed, self.pass_rate_pct(), self.executed, self.failed, self.timeout, self.error, self.skipped, self.elapsed_ms
        ));
        o.push_str("| Category | Passed | Failed | Timeout | Error | Skipped | Pass % |\n|---|---:|---:|---:|---:|---:|---:|\n");
        for c in &self.categories {
            o.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {:.1} |\n",
                c.category, c.passed, c.failed, c.timeout, c.error, c.skipped, c.pass_rate_pct()
            ));
        }
        let open: Vec<&Test262CaseResult> =
            self.results.iter().filter(|r| !matches!(r.outcome, Test262Outcome::Pass | Test262Outcome::Skip)).collect();
        if !open.is_empty() {
            o.push_str("\n## Not passing\n\n| Test | Outcome | Detail |\n|---|---|---|\n");
            for r in open {
                let detail: String = r.detail.replace('|', "\\|").replace('\n', " ").chars().take(200).collect();
                o.push_str(&format!("| `{}` | {} | {} |\n", r.id, r.outcome.as_str(), detail));
            }
        }
        o
    }
}

#[derive(Clone, Debug, Default)]
pub struct ReportDiff {
    /// Ids that pass now and did not before.
    pub fixed: Vec<String>,
    /// Ids that passed before and do not now.
    pub regressed: Vec<String>,
    pub before_passed: usize,
    pub after_passed: usize,
    pub before_executed: usize,
    pub after_executed: usize,
}

/// The ids whose pass status changed from `before` to `after`. An id
/// missing from `after` is not counted: filters may differ between runs.
pub fn compare_reports(before: &Test262Report, after: &Test262Report) -> ReportDiff {
    let old: HashMap<&str, Test262Outcome> = before.results.iter().map(|r| (r.id.as_str(), r.outcome)).collect();
    let mut diff = ReportDiff {
        before_passed: before.passed,
        after_passed: after.passed,
        before_executed: before.executed,
        after_executed: after.executed,
        ..Default::default()
    };
    for r in &after.results {
        match (old.get(r.id.as_str()), r.outcome) {
            (Some(o), Test262Outcome::Pass) if *o != Test262Outcome::Pass => diff.fixed.push(r.id.clone()),
            (Some(Test262Outcome::Pass), o) if o != Test262Outcome::Pass && o != Test262Outcome::Skip => diff.regressed.push(r.id.clone()),
            _ => {}
        }
    }
    diff
}

/// The built-in Test262-format corpus and its virtual module fixtures.
pub struct BuiltinCorpus {
    pub cases: Vec<Test262Case>,
    /// Module fixtures keyed by resolved id (`<case folder>/<file>`).
    pub fixtures: HashMap<String, String>,
}

/// Builds the corpus: each entry is `(id, YAML frontmatter, body)`.
pub fn builtin_corpus() -> BuiltinCorpus {
    let mut cases = Vec::new();
    let waves = corpus_w3_core::CASES.iter().chain(corpus_w3_data::CASES).chain(corpus_w4_modern::CASES).chain(corpus_w4_runtime::CASES);
    let waves = waves.chain(corpus_w5_lang::CASES).chain(corpus_w5_data::CASES);
    for &(id, yaml, body) in corpus_lang::CASES.iter().chain(corpus_builtins::CASES).chain(waves) {
        // A hashbang must stay the first line of the source.
        let source = match body.strip_prefix("#!").and_then(|_| body.split_once('\n')) {
            Some((first, rest)) => format!("{first}\n/*---\n{yaml}\n---*/\n{rest}\n"),
            None => format!("/*---\n{yaml}\n---*/\n{body}\n"),
        };
        let meta = parse_frontmatter(&source);
        cases.push(Test262Case { id: id.to_string(), category: category_for_path(id), source, meta, disk_path: None, skip_reason: None });
    }
    let fixtures = corpus_lang::FIXTURES.iter().map(|&(k, v)| (k.to_string(), v.to_string())).collect();
    BuiltinCorpus { cases, fixtures }
}

const CLI_USAGE: &str = "usage: test262 [--builtin | --root <dir>] [--subdir <path>] [--category <name>]
               [--filter <text>] [--max-tests <n>] [--threads <n>] [--ops-budget <n>]
               [--regex-steps <n>] [--heap-mb <n>]
               [--include-all-features] [--json <file>] [--markdown <file>]
               [--fail-on-regress <baseline.json>] [--help]
exit codes: 0 ok, 1 regression against the baseline, 2 usage or I/O error";

/// The `test262` command line. Returns the process exit code: 0, 1 when
/// `--fail-on-regress` finds a regression, 2 on a usage or I/O error.
pub fn cli_main(args: &[String]) -> i32 {
    let mut config = Test262RunConfig {
        threads: std::thread::available_parallelism().map_or(1, |n| n.get()).min(8),
        test262_root: test262_root_from_env(),
        ..Default::default()
    };
    let (mut subdir, mut json, mut markdown, mut baseline) = (None, None, None, None);
    let mut help = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().cloned().ok_or_else(|| format!("{name} needs a value"));
        let parsed: Result<(), String> = (|| {
            match a.as_str() {
                "--help" | "-h" => help = true,
                "--builtin" => config.test262_root = None,
                "--root" => config.test262_root = Some(PathBuf::from(value(a)?)),
                "--subdir" => subdir = Some(value(a)?),
                "--category" => config.category_filter = Some(value(a)?),
                "--filter" => config.name_filter = Some(value(a)?),
                "--max-tests" => config.max_tests = Some(value(a)?.parse().map_err(|_| "bad --max-tests")?),
                "--threads" => config.threads = value(a)?.parse().map_err(|_| "bad --threads")?,
                "--ops-budget" => config.ops_budget = value(a)?.parse().map_err(|_| "bad --ops-budget")?,
                "--regex-steps" => config.max_regex_steps = value(a)?.parse().map_err(|_| "bad --regex-steps")?,
                "--heap-mb" => config.max_heap_bytes = value(a)?.parse::<usize>().map_err(|_| "bad --heap-mb")? << 20,
                "--include-all-features" => config.skip_unsupported_features = false,
                "--json" => json = Some(value(a)?),
                "--markdown" => markdown = Some(value(a)?),
                "--fail-on-regress" => baseline = Some(value(a)?),
                other => return Err(format!("unknown argument {other}")),
            }
            Ok(())
        })();
        if let Err(e) = parsed {
            eprintln!("test262: {e}");
            return 2;
        }
    }
    if help {
        println!("{CLI_USAGE}");
        return 0;
    }
    if config.test262_root.is_some() {
        // The official suite sizes its tests for an engine without budgets
        // (a regular expression over every code point, a million-step
        // loop): a budget left at the corpus default gets room for them.
        let corpus = Test262RunConfig::default();
        if config.ops_budget == corpus.ops_budget {
            config.ops_budget = 50_000_000;
        }
        if config.max_regex_steps == corpus.max_regex_steps {
            config.max_regex_steps = 50_000_000;
        }
        if config.max_heap_bytes == corpus.max_heap_bytes {
            config.max_heap_bytes = 256 << 20;
        }
    }
    let report = match config.test262_root.clone() {
        Some(root) => match runner::discover(&root, subdir.as_deref(), &config) {
            Ok(cases) => run_test262_cases(&cases, Default::default(), &config),
            Err(e) => {
                eprintln!("test262: cannot read {}: {e}", root.display());
                return 2;
            }
        },
        None => run_builtin_corpus(&config),
    };
    println!(
        "test262: {} / {} passed ({:.1}%), {} failed, {} timeout, {} error, {} skipped in {} ms",
        report.passed, report.executed, report.pass_rate_pct(), report.failed, report.timeout, report.error, report.skipped, report.elapsed_ms
    );
    for (path, text) in [(json, report.to_json()), (markdown, report.to_markdown())] {
        if let Some(p) = path {
            if let Err(e) = std::fs::write(&p, text) {
                eprintln!("test262: cannot write {p}: {e}");
                return 2;
            }
        }
    }
    if let Some(b) = baseline {
        let Some(before) = std::fs::read_to_string(&b).ok().and_then(|t| Test262Report::from_json(&t)) else {
            eprintln!("test262: cannot read baseline {b}");
            return 2;
        };
        let diff = compare_reports(&before, &report);
        println!("test262: {} fixed, {} regressed against {b}", diff.fixed.len(), diff.regressed.len());
        for id in &diff.regressed {
            println!("  regressed: {id}");
        }
        if !diff.regressed.is_empty() {
            return 1;
        }
    }
    0
}

/// The JSON subset `to_json` writes, read back for baselines.
mod json {
    pub enum Value {
        Null,
        /// A boolean; its value is not needed by any reader.
        Bool,
        Num(f64),
        Str(String),
        Arr(Vec<Value>),
        Obj(Vec<(String, Value)>),
    }

    impl Value {
        pub fn get(&self, key: &str) -> Option<&Value> {
            match self {
                Value::Obj(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
                _ => None,
            }
        }
        pub fn as_str(&self) -> Option<&str> {
            if let Value::Str(s) = self { Some(s) } else { None }
        }
        pub fn as_f64(&self) -> Option<f64> {
            if let Value::Num(n) = self { Some(*n) } else { None }
        }
        pub fn as_array(&self) -> Option<&[Value]> {
            if let Value::Arr(a) = self { Some(a) } else { None }
        }
    }

    pub fn parse(text: &str) -> Option<Value> {
        let mut p = Parser { s: text.as_bytes(), i: 0 };
        let v = p.value()?;
        p.ws();
        (p.i == p.s.len()).then_some(v)
    }

    struct Parser<'a> {
        s: &'a [u8],
        i: usize,
    }

    impl Parser<'_> {
        fn ws(&mut self) {
            while self.s.get(self.i).is_some_and(|c| c.is_ascii_whitespace()) {
                self.i += 1;
            }
        }
        fn eat(&mut self, c: u8) -> Option<()> {
            self.ws();
            (self.s.get(self.i) == Some(&c)).then(|| self.i += 1)
        }
        fn value(&mut self) -> Option<Value> {
            self.ws();
            match *self.s.get(self.i)? {
                b'{' => {
                    self.i += 1;
                    let mut m = Vec::new();
                    if self.eat(b'}').is_some() {
                        return Some(Value::Obj(m));
                    }
                    loop {
                        self.ws();
                        let Value::Str(k) = self.string()? else { return None };
                        self.eat(b':')?;
                        m.push((k, self.value()?));
                        if self.eat(b',').is_none() {
                            self.eat(b'}')?;
                            return Some(Value::Obj(m));
                        }
                    }
                }
                b'[' => {
                    self.i += 1;
                    let mut a = Vec::new();
                    if self.eat(b']').is_some() {
                        return Some(Value::Arr(a));
                    }
                    loop {
                        a.push(self.value()?);
                        if self.eat(b',').is_none() {
                            self.eat(b']')?;
                            return Some(Value::Arr(a));
                        }
                    }
                }
                b'"' => self.string(),
                b't' | b'f' | b'n' => {
                    for (word, v) in [("true", Value::Bool), ("false", Value::Bool), ("null", Value::Null)] {
                        if self.s[self.i..].starts_with(word.as_bytes()) {
                            self.i += word.len();
                            return Some(v);
                        }
                    }
                    None
                }
                _ => {
                    let start = self.i;
                    while self.s.get(self.i).is_some_and(|c| b"+-.eE0123456789".contains(c)) {
                        self.i += 1;
                    }
                    std::str::from_utf8(&self.s[start..self.i]).ok()?.parse().ok().map(Value::Num)
                }
            }
        }
        fn string(&mut self) -> Option<Value> {
            if self.s.get(self.i) != Some(&b'"') {
                return None;
            }
            self.i += 1;
            let mut out = Vec::new();
            loop {
                let c = *self.s.get(self.i)?;
                self.i += 1;
                match c {
                    b'"' => return String::from_utf8(out).ok().map(Value::Str),
                    b'\\' => {
                        let e = *self.s.get(self.i)?;
                        self.i += 1;
                        let ch = match e {
                            b'n' => '\n',
                            b'r' => '\r',
                            b't' => '\t',
                            b'u' => {
                                let hex = std::str::from_utf8(self.s.get(self.i..self.i + 4)?).ok()?;
                                self.i += 4;
                                char::from_u32(u32::from_str_radix(hex, 16).ok()?)?
                            }
                            other => other as char,
                        };
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                    c => out.push(c),
                }
            }
        }
    }
}

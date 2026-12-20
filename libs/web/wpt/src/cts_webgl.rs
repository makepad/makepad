#![forbid(unsafe_code)]

//! `cts-web --suite webgl1|webgl2`: the Khronos WebGL conformance tests.
//!
//! The test list is the official root, `sdk/tests/00_test_list.txt` (which also takes in
//! `conformance/more`, dEQP and the shared tests), read for version 1.0.4 (WebGL 1) or 2.0.1
//! (WebGL 2); a checkout without it falls back to `conformance/00_test_list.txt` or
//! `conformance2/00_test_list.txt`. Lists are read recursively with the filtering rules of the
//! Khronos harness (`js/webgl-test-harness.js`): `--min-version`, `--max-version` and `--slow` per
//! line, inherited by nested lists, and the harness's own `version`, `minVersion`, `maxVersion`
//! and `fast` options. Like the harness, each test URL gets `webglVersion=<major>`, so a page
//! shared by both versions runs as the one asked for. `sdk/tests` is served as
//! `http://localhost:<port>/`.
//!
//! Each test page normally runs inside the Khronos harness page, and `js-test-pre.js` reports to
//! `window.parent.webglTestHarness`. Here the page is the top-level document, so the server puts
//! [`BRIDGE_JS`] first in its `<head>`: a `webglTestHarness` with the same
//! `reportResults(url, success, msg, skipped)` / `notifyFinished(url)` calls, counting into
//! `window.__ctsWebgl` and logging [`FINISHED_PREFIX`] + JSON when the page finishes.
//!
//! A page passes only when its own document (the case's URL, checked against the bridge's
//! `href`) called `notifyFinished` before the deadline, reported at least one passing result, no
//! failed one (a failed result flagged skipped still fails, as in the Khronos harness) and no
//! uncaught error, and the runtime neither crashed nor stopped one of its scripts. A page whose
//! every result was skipped is `Skip`; one that never finishes is `Timeout`, whatever state its
//! bridge was left in.

use crate::cts_web_core::{dir_of, run_suite, CtsCase, CtsOptions, CtsOutcome, CtsReport, CtsRunConfig, CtsSession, CtsSubtest, CtsVerdict, DriveEnd};
use crate::cts_web_server::{confined_file, read_confined_text, CtsServeConfig, VirtualFiles};
use crate::runner::{parse_json, Json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const FINISHED_PREFIX: &str = "__CTS_WEBGL_FINISHED__:";

/// Put first in every served page's `<head>`. Only the top-level document gets a harness; a
/// nested frame's `js-test-pre.js` reaches it through `window.parent`, and its reports (for
/// another path) are counted apart, as the Khronos harness would not see them either.
pub const BRIDGE_JS: &str = r#"<script>(function () {
  if (window.parent !== window || window.webglTestHarness) return;
  var top = window.location.pathname;
  var s = window.__ctsWebgl = { href: String(window.location.href), pass: 0, fail: 0, skip: 0, foreign: 0, finished: 0,
    failures: [], skips: [], errors: [] };
  window.webglTestHarness = {
    reportResults: function (url, success, msg, skipped) {
      if (url !== top) { s.foreign++; return; }
      if (!success) { s.fail++; if (s.failures.length < 50) s.failures.push(String(msg)); }
      else if (skipped) { s.skip++; if (s.skips.length < 20) s.skips.push(String(msg)); }
      else s.pass++;
    },
    notifyFinished: function (url) {
      if (url !== top) { s.foreign++; return; }
      s.finished++;
      console.log("__CTS_WEBGL_FINISHED__:" + JSON.stringify(s));
    }
  };
  window.addEventListener("error", function (e) {
    s.errors.push(String((e && (e.message || (e.error && e.error.message))) || "uncaught error"));
  });
  window.addEventListener("unhandledrejection", function (e) {
    var r = e && e.reason;
    s.errors.push("unhandled rejection: " + String((r && r.message) || r));
  });
})();</script>"#;

/// The Khronos harness options a list is read with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebglListOptions {
    /// The conformance version being run (`1.0.4`, `2.0.1`).
    pub version: String,
    /// Keep only tests whose min-version is at least this.
    pub min_version: Option<String>,
    /// Drop tests whose max-version is above this (tests without one filter by `version`).
    pub max_version: Option<String>,
    /// Leave out tests marked `--slow`.
    pub fast: bool,
}

impl WebglListOptions {
    pub fn new(version: &str) -> Self {
        Self { version: version.to_owned(), min_version: None, max_version: None, fast: false }
    }
}

/// One test page from a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebglTest {
    /// Path under `sdk/tests` (`conformance/attribs/gl-vertex-attrib.html`).
    pub path: String,
    pub min_version: String,
    pub max_version: Option<String>,
    pub slow: bool,
}

/// `have >= want`, compared as dotted versions the way the Khronos harness does (a missing part
/// counts as 0; anything after a space is ignored).
pub fn version_ge(have: &str, want: &str) -> bool {
    let parts = |v: &str| -> Vec<i64> {
        v.split(' ').next().unwrap_or("").split('.').map(|p| {
            let digits: String = p.trim().chars().take_while(|c| c.is_ascii_digit() || *c == '-').collect();
            digits.parse().unwrap_or(0)
        }).collect()
    };
    let (have, want) = (parts(have), parts(want));
    for (i, w) in want.iter().enumerate() {
        let h = have.get(i).copied().unwrap_or(0);
        if h != *w {
            return h > *w;
        }
    }
    true
}

#[derive(Clone)]
struct Inherited {
    min_version: String,
    max_version: Option<String>,
    slow: bool,
}

/// The tests `list` (a path under the served root) names, nested lists read through `read`, in
/// list order. Fails on a list it cannot read and on an option the Khronos harness rejects.
pub fn parse_test_list(read: &dyn Fn(&str) -> Option<String>, list: &str, opts: &WebglListOptions) -> Result<Vec<WebglTest>, String> {
    let mut out = Vec::new();
    let top = Inherited { min_version: "1.0".into(), max_version: None, slow: false };
    read_list(read, list, &top, opts, &mut out, 0)?;
    Ok(out)
}

fn read_list(read: &dyn Fn(&str) -> Option<String>, list: &str, inherited: &Inherited, opts: &WebglListOptions,
    out: &mut Vec<WebglTest>, depth: usize) -> Result<(), String> {
    if depth > 32 {
        return Err(format!("{list}: lists nest more than 32 deep"));
    }
    let text = read(list).ok_or_else(|| format!("cannot read test list {list}"))?;
    let prefix = list.rfind('/').map_or("", |i| &list[..=i]);
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.len() <= 4 || line.starts_with('#') || line.starts_with(';') || line.starts_with("//") {
            continue;
        }
        let (mut min, mut max, mut slow, mut names) = (None, None, false, Vec::new());
        let mut args = line.split_whitespace();
        while let Some(arg) = args.next() {
            match arg.strip_prefix("--") {
                Some("slow") => slow = true,
                Some("min-version") => min = args.next().map(str::to_owned),
                Some("max-version") => max = args.next().map(str::to_owned),
                Some(other) => return Err(format!("{list}:{}: unknown option --{other}", n + 1)),
                None if arg.starts_with('-') => return Err(format!("{list}:{}: bad option {arg}", n + 1)),
                None => names.push(arg),
            }
        }
        let url = format!("{prefix}{}", names.join(" "));
        if url.ends_with(".txt") {
            let nested = Inherited {
                min_version: min.unwrap_or_else(|| inherited.min_version.clone()),
                max_version: max.or_else(|| inherited.max_version.clone()),
                slow: slow || inherited.slow,
            };
            read_list(read, &url, &nested, opts, out, depth + 1)?;
            continue;
        }
        let test = WebglTest {
            path: url,
            min_version: min.unwrap_or_else(|| inherited.min_version.clone()),
            max_version: max.or_else(|| inherited.max_version.clone()),
            slow: slow || inherited.slow,
        };
        let keep = if opts.fast && test.slow {
            false
        } else if let Some(min) = &opts.min_version {
            version_ge(&test.min_version, min)
        } else if let (Some(max), Some(test_max)) = (&opts.max_version, &test.max_version) {
            version_ge(max, test_max)
        } else {
            version_ge(&opts.version, &test.min_version) && test.max_version.as_deref().is_none_or(|m| version_ge(m, &opts.version))
        };
        if keep {
            out.push(test);
        }
    }
    Ok(())
}

/// The counts a finished (or abandoned) page left in `window.__ctsWebgl`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BridgeState {
    /// The `location.href` of the document the bridge ran in.
    pub href: String,
    pub pass: usize,
    pub fail: usize,
    pub skip: usize,
    pub foreign: usize,
    pub finished: usize,
    pub failures: Vec<String>,
    pub skips: Vec<String>,
    pub errors: Vec<String>,
}

impl BridgeState {
    /// The state in `json`: an object with numeric `pass`, `fail` and `finished` at least. `None`
    /// for anything else (`null` from a page the bridge never ran in, a mistyped counter).
    pub fn parse(json: &str) -> Option<Self> {
        let v = parse_json(json)?;
        let n = |k: &str| v.get(k).and_then(Json::as_f64).filter(|n| *n >= 0.0 && n.fract() == 0.0).map(|n| n as usize);
        let list = |k: &str| v.get(k).and_then(Json::as_arr).map_or_else(Vec::new, |a| a.iter().filter_map(Json::as_str).map(str::to_owned).collect());
        Some(Self {
            href: v.get("href").and_then(Json::as_str).unwrap_or("").to_owned(),
            pass: n("pass")?, fail: n("fail")?, finished: n("finished")?,
            skip: n("skip").unwrap_or(0), foreign: n("foreign").unwrap_or(0),
            failures: list("failures"), skips: list("skips"), errors: list("errors"),
        })
    }

    /// The verdict on this state, for a run that ended with `end`. Only a `Done` run can pass: a
    /// state read after a timeout or stall is a diagnosis, never a result.
    pub fn verdict(&self, end: DriveEnd) -> CtsVerdict {
        let counts = format!("{} passed, {} failed, {} skipped", self.pass, self.fail, self.skip);
        let first = |l: &[String]| l.first().cloned().unwrap_or_default();
        let mut v = if end != DriveEnd::Done {
            let why = match end {
                DriveEnd::Deadline => "no notifyFinished before the wall-clock timeout",
                _ => "stalled: no notifyFinished and nothing left to run",
            };
            let failure = if self.fail > 0 { format!("; first failure: {}", first(&self.failures)) } else { String::new() };
            CtsVerdict::new(CtsOutcome::Timeout, format!("{why} ({counts}){failure}"))
        } else if self.fail > 0 {
            CtsVerdict::new(CtsOutcome::Fail, format!("{}; first failure: {}", counts, first(&self.failures)))
        } else if !self.errors.is_empty() {
            CtsVerdict::new(CtsOutcome::Fail, format!("uncaught error: {} ({counts})", first(&self.errors)))
        } else if self.finished == 0 {
            CtsVerdict::new(CtsOutcome::Error, format!("the run ended without notifyFinished ({counts})"))
        } else if self.pass == 0 && self.skip > 0 {
            CtsVerdict::new(CtsOutcome::Skip, format!("all {} results skipped; {}", self.skip, first(&self.skips)))
        } else if self.pass == 0 {
            CtsVerdict::new(CtsOutcome::Error, "finished without reporting a result")
        } else {
            CtsVerdict::new(CtsOutcome::Pass, counts)
        };
        v.subtests = self.failures.iter().map(|m| CtsSubtest { name: m.clone(), status: "FAIL".into(), message: None })
            .chain(self.errors.iter().map(|m| CtsSubtest { name: "uncaught error".into(), status: "ERROR".into(), message: Some(m.clone()) }))
            .collect();
        v
    }
}

/// Runs one page in `s` and judges it. Only bridge state from the case's own document counts: a
/// navigation that never committed leaves the previous page's state in place.
pub fn run_case(s: &mut CtsSession, case: &CtsCase, deadline: Instant, idle_grace: Duration) -> CtsVerdict {
    s.navigate(&case.url_path);
    let mut seen = 0;
    let ours = |s: &CtsSession, st: &BridgeState| s.is_document(&st.href, &case.url_path);
    let end = s.drive(deadline, idle_grace, &mut |s| {
        s.scan_new(&mut seen, |l| l.strip_prefix(FINISHED_PREFIX).and_then(BridgeState::parse).is_some_and(|st| ours(s, &st)))
    });
    if let Some(why) = s.crashed() {
        return CtsVerdict::new(CtsOutcome::Error, format!("page crashed: {why}"));
    }
    if let Some(why) = s.script_aborted() {
        return CtsVerdict::new(CtsOutcome::Error, format!("the runtime stopped a script: {why}"));
    }
    // The live state also holds what came after notifyFinished (a duplicate notify's testFailed).
    let live = s.eval("JSON.stringify(window.__ctsWebgl || null)").and_then(|j| BridgeState::parse(&j)).filter(|st| ours(s, st));
    if end != DriveEnd::Done {
        let mut v = match live {
            Some(state) => state.verdict(end),
            None => CtsVerdict::new(CtsOutcome::Timeout, format!("{end:?}: the test document never committed or its bridge never ran")),
        };
        let errors = s.console_errors(3);
        if !errors.is_empty() {
            v.detail = format!("{}; console: {}", v.detail, errors.join(" | "));
        }
        v.detail = format!("{}; pending: {}", v.detail, s.pending_at_end);
        return v;
    }
    let logged = s.markers(FINISHED_PREFIX).filter_map(BridgeState::parse).filter(|st| ours(s, st)).last();
    match live.or(logged) {
        Some(state) => state.verdict(end),
        None => {
            let errors = s.console_errors(3).join(" | ");
            CtsVerdict::new(CtsOutcome::Error, format!("the harness bridge never ran; console: {errors}"))
        }
    }
}

/// `sdk/tests` under `root` (a CTS checkout or its `sdk/tests` itself).
pub fn tests_dir(root: &Path) -> PathBuf {
    let nested = root.join("sdk/tests");
    if nested.join(ROOT_LIST).is_file() || nested.join("conformance").is_dir() { nested } else { root.to_owned() }
}

/// The official list every WebGL version starts from.
pub const ROOT_LIST: &str = "00_test_list.txt";

/// The fallback list and the version a suite name runs.
pub fn suite_list(suite: &str) -> Option<(&'static str, &'static str)> {
    match suite {
        "webgl1" => Some(("conformance/00_test_list.txt", "1.0.4")),
        "webgl2" => Some(("conformance2/00_test_list.txt", "2.0.1")),
        _ => None,
    }
}

/// The list to read under `tests` (canonical) for `suite`: the root list when the checkout has
/// it, else the suite's own; and its version.
pub fn list_for(tests: &Path, suite: &str) -> Option<(&'static str, &'static str)> {
    let (fallback, version) = suite_list(suite)?;
    Some((if confined_file(tests, ROOT_LIST).is_some() { ROOT_LIST } else { fallback }, version))
}

/// The major version (`2` for `2.0.1`) the harness passes as `webglVersion`.
pub fn major_version(version: &str) -> u32 {
    version.split(['.', ' ']).next().and_then(|m| m.trim().parse().ok()).unwrap_or(1)
}

/// `url` with `param` (`name=value`) added to its query; a fragment stays last.
pub fn with_query_param(url: &str, param: &str) -> String {
    let (base, fragment) = url.split_at(url.find('#').unwrap_or(url.len()));
    let sep = match base.find('?') {
        None => "?",
        Some(_) if base.ends_with(['?', '&']) => "",
        Some(_) => "&",
    };
    format!("{base}{sep}{param}{fragment}")
}

/// One case per listed test, its URL carrying `webglVersion=<major>`.
pub fn cases(tests: &[WebglTest], major: u32) -> Vec<CtsCase> {
    let param = format!("webglVersion={major}");
    tests.iter().map(|t| CtsCase { id: t.path.clone(), dir: dir_of(&t.path), url_path: with_query_param(&t.path, &param), skip: None }).collect()
}

/// Live WebGL contexts one origin may hold during a CTS run before the oldest is evicted.
pub const DEFAULT_WEBGL_CONTEXTS_PER_ORIGIN: u32 = 32;

/// The JS op budget WebGL CTS pages get unless `--ops-budget` names one. Pages such as
/// `uninitialized-test-2` and `multisample-corruption` compare whole readbacks pixel by pixel in
/// page JavaScript; the wall-clock `--timeout-ms` still bounds every page.
pub const DEFAULT_WEBGL_JS_OPS_BUDGET: u64 = 10_000_000_000;

/// The wall-clock bound a WebGL CTS page gets unless `--timeout-ms` names one: the pages that
/// compare readbacks in page JavaScript run for minutes. A page with nothing left to run still
/// ends at once.
pub const DEFAULT_WEBGL_TIMEOUT: Duration = Duration::from_secs(300);

/// `config` with the WebGL suite's JS op budget and per-origin context cap unless the caller set
/// them, and with `<video>` decoding on.
pub fn webgl_run_config(config: &CtsRunConfig) -> CtsRunConfig {
    let contexts = DEFAULT_WEBGL_CONTEXTS_PER_ORIGIN.saturating_mul(config.threads.max(1) as u32);
    CtsRunConfig {
        js_ops_budget: Some(config.js_ops_budget.unwrap_or(DEFAULT_WEBGL_JS_OPS_BUDGET)),
        gpu_contexts_per_origin: Some(config.gpu_contexts_per_origin.unwrap_or(contexts)),
        decode_media: true,
        ..config.clone()
    }
}

/// Runs `cases` on a server for `tests_root` plus `files` and scores them.
pub fn run_cases(suite: &str, cases: &[CtsCase], tests_root: Option<PathBuf>, files: VirtualFiles, config: &CtsRunConfig) -> Result<CtsReport, String> {
    let serve = CtsServeConfig { root: tests_root, files, html_prelude: Some(BRIDGE_JS.into()), wptserve: false };
    let cfg = webgl_run_config(config);
    let grace = cfg.idle_grace;
    run_suite(suite, cases, serve, &cfg, &|s, case, deadline| run_case(s, case, deadline, grace))
}

/// `--suite webgl1|webgl2 --root <webgl cts checkout>`.
pub fn run(suite: &str, opts: &CtsOptions, config: &CtsRunConfig) -> Result<CtsReport, String> {
    let root = tests_dir(&opts.root);
    let root = root.canonicalize().map_err(|e| format!("cannot open {}: {e}", root.display()))?;
    let (list, version) = list_for(&root, suite).ok_or_else(|| format!("unknown WebGL suite {suite}"))?;
    let list_opts = WebglListOptions {
        version: opts.version.clone().unwrap_or_else(|| version.to_owned()),
        min_version: opts.min_version.clone(),
        max_version: opts.max_version.clone(),
        fast: opts.fast,
    };
    let read = |p: &str| read_confined_text(&root, p);
    let tests = parse_test_list(&read, list, &list_opts)?;
    let major = major_version(&list_opts.version);
    run_cases(suite, &opts.select(cases(&tests, major)), Some(root), VirtualFiles::new(), config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cts_web_server::content_type;
    use std::collections::HashMap;

    #[test]
    fn test_lists_nest_and_filter_like_the_khronos_harness() {
        let files: HashMap<&str, &str> = [
            ("conformance/00_test_list.txt", "// comment\n# comment\nattribs/00_test_list.txt\n--min-version 1.0.3 more/00_test_list.txt\n--max-version 1.9.9 old.html\n--slow --min-version 1.0.2 big.html\n\n;x\n"),
            ("conformance/attribs/00_test_list.txt", "a.html\n--min-version 1.0.4 b.html\n--min-version 2.0.0 c.html\n"),
            ("conformance/more/00_test_list.txt", "d.html\n--min-version 1.0.4 e.html\n"),
        ].into_iter().collect();
        let read = |p: &str| files.get(p).map(|s| s.to_string());
        let names = |o: &WebglListOptions| parse_test_list(&read, "conformance/00_test_list.txt", o).unwrap().into_iter().map(|t| t.path).collect::<Vec<_>>();
        let v1 = WebglListOptions::new("1.0.4");
        assert_eq!(names(&v1), ["conformance/attribs/a.html", "conformance/attribs/b.html", "conformance/more/d.html",
            "conformance/more/e.html", "conformance/old.html", "conformance/big.html"]);
        assert_eq!(names(&WebglListOptions::new("1.0.3")), ["conformance/attribs/a.html", "conformance/more/d.html",
            "conformance/old.html", "conformance/big.html"], "min-version filters, and nested lists inherit theirs");
        assert_eq!(names(&WebglListOptions::new("2.0.1")), ["conformance/attribs/a.html", "conformance/attribs/b.html",
            "conformance/attribs/c.html", "conformance/more/d.html", "conformance/more/e.html", "conformance/big.html"], "max-version drops old.html");
        assert_eq!(names(&WebglListOptions { min_version: Some("1.0.4".into()), ..v1.clone() }), ["conformance/attribs/b.html",
            "conformance/attribs/c.html", "conformance/more/e.html"], "--min-version keeps only tests at or above it");
        assert_eq!(names(&WebglListOptions { max_version: Some("1.0.0".into()), ..v1.clone() }), ["conformance/attribs/a.html",
            "conformance/attribs/b.html", "conformance/more/d.html", "conformance/more/e.html", "conformance/big.html"],
            "--max-version drops tests whose max-version is above it; the rest filter by version, as the harness code does");
        assert_eq!(names(&WebglListOptions { fast: true, ..v1.clone() }).len(), 5, "--fast drops slow tests");
        assert!(version_ge("1.0.4", "1.0") && version_ge("2.0.0", "1.9.9") && !version_ge("1.0.3", "1.0.4") && version_ge("1.1", "1.0.9"));
        let bad: HashMap<&str, &str> = [("l.txt", "--bogus x.html")].into_iter().collect();
        assert!(parse_test_list(&|p| bad.get(p).map(|s| s.to_string()), "l.txt", &v1).is_err(), "unknown options are rejected");
        assert!(parse_test_list(&|_| None, "missing.txt", &v1).is_err());
        // The official root takes in more than conformance/, and conformance2/ only from 2.0.0.
        let mut files = files.clone();
        files.insert("00_test_list.txt", "conformance/00_test_list.txt\ndeqp/00_test_list.txt\n--min-version 2.0.0 conformance2/00_test_list.txt\n");
        files.insert("deqp/00_test_list.txt", "--min-version 2.0.0 functional/gles3/x.html?filter=a\nshared.html\n");
        files.insert("conformance2/00_test_list.txt", "only2.html\n");
        let read = |p: &str| files.get(p).map(|s| s.to_string());
        let root = |v: &str| parse_test_list(&read, ROOT_LIST, &WebglListOptions::new(v)).unwrap().into_iter().map(|t| t.path).collect::<Vec<_>>();
        assert_eq!(root("1.0.4")[6..], ["deqp/shared.html"]);
        assert_eq!(root("2.0.1")[6..], ["deqp/functional/gles3/x.html?filter=a", "deqp/shared.html", "conformance2/only2.html"]);
        let tests: Vec<WebglTest> = root("2.0.1").into_iter().map(|path| WebglTest { path, min_version: "1.0".into(), max_version: None, slow: false }).collect();
        let urls: Vec<String> = cases(&tests, major_version("2.0.1")).into_iter().skip(6).map(|c| c.url_path).collect();
        assert_eq!(urls, ["deqp/functional/gles3/x.html?filter=a&webglVersion=2", "deqp/shared.html?webglVersion=2", "conformance2/only2.html?webglVersion=2"],
            "each URL carries webglVersion, after any query it had");
        assert_eq!(with_query_param("a.html#f", "webglVersion=1"), "a.html?webglVersion=1#f");
        assert_eq!(major_version("1.0.4"), 1);
        // The root list wins when the checkout has it.
        let dir = std::env::temp_dir().join(format!("cts-webgl-lists-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("conformance")).unwrap();
        let dir = dir.canonicalize().unwrap();
        std::fs::write(dir.join("conformance/00_test_list.txt"), "a.html\n").unwrap();
        assert_eq!(list_for(&dir, "webgl1"), Some(("conformance/00_test_list.txt", "1.0.4")));
        std::fs::write(dir.join(ROOT_LIST), "conformance/00_test_list.txt\n").unwrap();
        assert_eq!(list_for(&dir, "webgl2"), Some((ROOT_LIST, "2.0.1")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bridge_state_needs_typed_counters_and_a_finished_run() {
        assert_eq!(BridgeState::parse("null"), None, "a page without the bridge is no state");
        assert_eq!(BridgeState::parse(r#"{"pass":1,"finished":1}"#), None, "a missing failure counter is not zero");
        assert_eq!(BridgeState::parse(r#"{"pass":1,"fail":"0","finished":1}"#), None);
        let done = BridgeState::parse(r#"{"href":"http://localhost:1/a.html","pass":2,"fail":0,"finished":1}"#).unwrap();
        assert_eq!(done.verdict(DriveEnd::Done).outcome, CtsOutcome::Pass);
        assert_eq!(done.verdict(DriveEnd::Deadline).outcome, CtsOutcome::Timeout, "state read after a timeout never passes");
        assert_eq!(done.verdict(DriveEnd::Stalled).outcome, CtsOutcome::Timeout);
    }

    #[test]
    fn harness_bridge_judges_pages_end_to_end() {
        // The reporting half of `js/js-test-pre.js` and `js/js-test-post.js`, as the CTS has it.
        const PRE: &str = "const webglTestHarness = window.parent.webglTestHarness; const locationPathname = window.location.pathname;\
            function testPassed(m) { webglTestHarness.reportResults(locationPathname, true, m); }\
            function testFailed(m) { webglTestHarness.reportResults(locationPathname, false, m); }\
            function testSkipped(m) { webglTestHarness.reportResults(locationPathname, true, m, true); }\
            function testSkippedFail(m) { webglTestHarness.reportResults(locationPathname, false, m, true); }\
            function notifyFinishedToHarness() { webglTestHarness.notifyFinished(locationPathname); }";
        let page = |body: &str| format!("<!DOCTYPE html>\n<html><head><meta charset=utf-8><script src=\"../js/js-test-pre.js\"></script></head><body><script>{body}</script></body></html>");
        let mut files = VirtualFiles::new();
        let mut add = |p: &str, c: String| { files.insert(p.into(), (c.into_bytes(), content_type(p).to_owned())); };
        add("js/js-test-pre.js", PRE.into());
        add("conformance/pass.html", page("testPassed('a'); setTimeout(function () { testPassed('b'); notifyFinishedToHarness(); }, 200);"));
        add("conformance/fail.html", page("testPassed('a'); testFailed('getError was INVALID_ENUM'); notifyFinishedToHarness();"));
        add("conformance/skip.html", page("testSkipped('no OES_texture_float'); notifyFinishedToHarness();"));
        add("conformance/nofinish.html", page("testPassed('a');"));
        add("conformance/uncaught.html", page("testPassed('a'); setTimeout(function () { notifyFinishedToHarness(); }, 5); null.boom;"));
        add("conformance/late.html", page("testPassed('a'); notifyFinishedToHarness(); testFailed('Duplicate notifyFinishedToHarness()');"));
        add("conformance/frame.html", page("testPassed('a'); var f = document.createElement('iframe'); f.src = 'inner.html'; document.body.appendChild(f);\
            setTimeout(function () { notifyFinishedToHarness(); }, 100);"));
        add("conformance/inner.html", page("testFailed('reported for another path');"));
        add("conformance/empty.html", page("notifyFinishedToHarness();"));
        add("conformance/skipfail.html", page("testPassed('a'); testSkippedFail('failed while skipping'); notifyFinishedToHarness();"));
        add("conformance/version.html", page("if (/[?&]webglVersion=1(&|$)/.test(location.search)) testPassed('v'); else testFailed('no webglVersion');\
            notifyFinishedToHarness();"));
        // A navigation the runtime turns into a download keeps the previous document, finished state and all.
        files.insert("conformance/stale.bin".into(), (b"bytes".to_vec(), content_type("x.bin").to_owned()));
        let test = |n: &str| WebglTest { path: format!("conformance/{n}"), min_version: "1.0".into(), max_version: None, slow: false };
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_secs(15), idle_grace: Duration::from_millis(200), ..Default::default() };
        let stale = run_cases("webgl1", &cases(&[test("pass.html"), test("stale.bin")], 1), None, files.clone(), &config).unwrap();
        assert_eq!(stale.results.iter().map(|r| r.outcome).collect::<Vec<_>>(), [CtsOutcome::Pass, CtsOutcome::Timeout],
            "the previous page's finished state never passes a case whose document did not commit: {stale:#?}");
        assert!(stale.results[1].detail.contains("never committed"), "{}", stale.results[1].detail);
        let tests: Vec<WebglTest> = ["pass", "fail", "skip", "nofinish", "uncaught", "late", "frame", "empty", "skipfail", "version"].iter()
            .map(|n| test(&format!("{n}.html"))).collect();
        let config = CtsRunConfig { threads: 2, ..config };
        let report = run_cases("webgl1", &cases(&tests, 1), None, files, &config).unwrap();
        let got: Vec<(&str, CtsOutcome)> = report.results.iter().map(|r| (r.id.as_str(), r.outcome)).collect();
        assert_eq!(got, [
            ("conformance/pass.html", CtsOutcome::Pass),
            ("conformance/fail.html", CtsOutcome::Fail),
            ("conformance/skip.html", CtsOutcome::Skip),
            ("conformance/nofinish.html", CtsOutcome::Timeout),
            ("conformance/uncaught.html", CtsOutcome::Fail),
            ("conformance/late.html", CtsOutcome::Fail),
            ("conformance/frame.html", CtsOutcome::Pass),
            ("conformance/empty.html", CtsOutcome::Error),
            ("conformance/skipfail.html", CtsOutcome::Fail),
            ("conformance/version.html", CtsOutcome::Pass),
        ], "{report:#?}");
        assert_eq!(report.results[0].detail, "2 passed, 0 failed, 0 skipped");
        assert!(report.results[1].detail.contains("INVALID_ENUM"), "{}", report.results[1].detail);
        assert_eq!(report.results[1].subtests[0].status, "FAIL");
        assert!(report.results[5].detail.contains("Duplicate"), "a failure after notifyFinished still counts: {}", report.results[5].detail);
    }
}

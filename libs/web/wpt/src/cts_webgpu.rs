#![forbid(unsafe_code)]

//! `cts-web --suite webgpu`: the prebuilt WebGPU CTS (`out/`).
//!
//! The spec files come from `out/<suite>/listing.js` (its entries without a `readme`), one case
//! per file query (`webgpu:api,operation,adapter,info:*`); `--query` narrows that to a subtree or
//! runs one finer query as given. The CTS checkout is served as `http://localhost:<port>/` and
//! each case loads [`harness_html`], which does what `out/common/runtime/wpt.js` does without
//! `testharness.js`: it imports the CTS's own `file_loader.js`, `parseQuery.js` and `logger.js`,
//! points the CTS's resource base at the served build's `resources/` (the page itself lives in
//! `/__cts_web/`), loads the query's cases and runs each against `navigator.gpu`, logging every
//! case's status (`pass`, `fail`, `skip`, `warn`, or `exception` when `run` itself threw) and
//! logs as it ends, then a done line with the count it ran and its own `href`. A timed-out page
//! keeps the cases it finished.
//!
//! A file passes only when its own page finished before the deadline, the done line's count
//! matches the distinct, well-formed case records, at least one case passed (or warned), no case
//! failed or threw, no uncaught error reached the window and the runtime neither crashed nor
//! stopped a script. All-skipped is `Skip`; an incomplete or malformed record stream is `Error`.

use crate::cts_web_core::{run_suite, CtsCase, CtsOptions, CtsOutcome, CtsReport, CtsRunConfig, CtsSession, CtsSubtest, CtsVerdict, DriveEnd};
use crate::cts_web_server::{confined_file, content_type, percent_encode_query, read_confined_text, CtsServeConfig, VirtualFiles};
use std::collections::HashSet;
use crate::runner::{parse_json, Json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const CASE_PREFIX: &str = "__CTS_WEBGPU_CASE__:";
pub const DONE_PREFIX: &str = "__CTS_WEBGPU_DONE__:";
pub const ERROR_PREFIX: &str = "__CTS_WEBGPU_ERROR__:";
/// Where the harness page is served.
pub const HARNESS_PATH: &str = "__cts_web/webgpu.html";
/// The JS op budget WebGPU CTS pages get unless `--ops-budget` names one. The CTS parameterizes
/// and checks its cases in page JavaScript (case caches, expectation tables, readback compares),
/// far past what a web page needs; the wall-clock `--timeout-ms` (whose watchdog interrupts a
/// runaway script) still bounds every page.
pub const DEFAULT_WEBGPU_JS_OPS_BUDGET: u64 = 10_000_000_000;
/// The microtasks one checkpoint of a WebGPU CTS page may run. The harness awaits every case and
/// each of its subcases in one promise chain, so a file whose GPU work settles at once (most
/// validation files) runs all of it in a single checkpoint: the runtime's default (4096) stops
/// those files before their first case is recorded. The op budget and the wall-clock watchdog
/// still bound the chain.
pub const DEFAULT_WEBGPU_MICROTASKS_PER_TURN: usize = 1 << 24;
/// The live GPU contexts one WebGPU CTS page may hold. Limit and lifetime cases request a device per
/// subcase and destroy them only when the case ends, while the device pool keeps its shared device:
/// under the browser's per-origin cap (4) the oldest live device, the pool's, is lost mid-case.
pub const DEFAULT_WEBGPU_CONTEXTS_PER_ORIGIN: u32 = 64;
/// The longest failure log a subcase keeps in the report (the rest is cut).
const MAX_SUBTEST_MESSAGE_BYTES: usize = 16 << 10;

/// `config` with the WebGPU suite's JS op budget, microtask cap and per-origin context cap, unless
/// it already names them. Every worker's pages share the GPU service and the server origin, so
/// the context cap grows with the worker count: one worker's devices never evict another's.
pub fn webgpu_run_config(config: &CtsRunConfig) -> CtsRunConfig {
    let contexts = DEFAULT_WEBGPU_CONTEXTS_PER_ORIGIN.saturating_mul(config.threads.max(1) as u32);
    CtsRunConfig {
        js_ops_budget: Some(config.js_ops_budget.unwrap_or(DEFAULT_WEBGPU_JS_OPS_BUDGET)),
        js_microtasks_per_turn: Some(config.js_microtasks_per_turn.unwrap_or(DEFAULT_WEBGPU_MICROTASKS_PER_TURN)),
        gpu_contexts_per_origin: Some(config.gpu_contexts_per_origin.unwrap_or(contexts)),
        ..config.clone()
    }
}

/// The harness page for a CTS whose `out/` directory is served at `base` (`/out`).
pub fn harness_html(base: &str) -> String {
    const PAGE: &str = r#"<!doctype html>
<meta charset=utf-8>
<title>cts-web WebGPU</title>
<script type=module>
const CASE = "__CTS_WEBGPU_CASE__:", DONE = "__CTS_WEBGPU_DONE__:", ERR = "__CTS_WEBGPU_ERROR__:";
const emit = (prefix, o) => console.log(prefix + JSON.stringify(o));
const text = (e) => (e && typeof e === "object") ? String(e.name || "Error") + ": " + String(e.message) + (e.stack ? "\n" + String(e.stack) : "") : String(e);
self.addEventListener("error", (e) => emit(ERR, { kind: "uncaught", message: String((e && (e.message || (e.error && e.error.message))) || "uncaught error") }));
self.addEventListener("unhandledrejection", (e) => emit(ERR, { kind: "rejection", message: text(e && e.reason) }));
(async () => {
  const { DefaultTestFileLoader } = await import("@BASE@/common/internal/file_loader.js");
  const { parseQuery } = await import("@BASE@/common/internal/query/parseQuery.js");
  const { Logger } = await import("@BASE@/common/internal/logging/logger.js");
  const { setBaseResourcePath } = await import("@BASE@/common/framework/resources.js");
  setBaseResourcePath("@BASE@/resources");
  const q = new URLSearchParams(location.search).get("q");
  const loader = new DefaultTestFileLoader();
  const log = new Logger();
  let count = 0;
  for (const testcase of await loader.loadCases(parseQuery(q))) {
    const name = testcase.query.toString();
    const [rec, res] = log.record(name);
    let status, logs;
    try {
      await testcase.run(rec, []);
      status = String(res.status);
      logs = status === "pass" ? [] : (res.logs || []).map((l) => (l && typeof l.toJSON === "function") ? l.toJSON() : String(l));
    } catch (e) {
      status = "exception";
      logs = [text(e)];
    }
    emit(CASE, { name, status, timems: res.timems, logs });
    count++;
  }
  emit(DONE, { count, href: String(location.href) });
})().catch((e) => emit(ERR, { kind: "fatal", message: text(e) }));
</script>
"#;
    PAGE.replace("@BASE@", base.trim_end_matches('/'))
}

/// The spec files `listing.js` names, as file queries (`<suite>:a,b,c:*`), in listing order.
pub fn parse_listing(js: &str, suite: &str) -> Result<Vec<String>, String> {
    let body = js.find("listing").map_or(js, |at| &js[at..]);
    let (start, end) = (body.find('['), body.rfind(']'));
    let (Some(start), Some(end)) = (start, end) else { return Err("listing.js holds no array".into()) };
    let json = parse_json(&body[start..=end]).ok_or("listing.js is not the JSON array a CTS build writes")?;
    let entries = json.as_arr().ok_or("listing.js holds no array")?;
    let mut out = Vec::new();
    for e in entries {
        if e.get("readme").is_some() {
            continue;
        }
        let parts: Vec<&str> = e.get("file").and_then(Json::as_arr).map_or_else(Vec::new, |a| a.iter().filter_map(Json::as_str).collect());
        if !parts.is_empty() {
            out.push(format!("{suite}:{}:*", parts.join(",")));
        }
    }
    Ok(out)
}

/// The queries a `--query` runs: the listed files under a multi-file query (`webgpu:api,*`,
/// `webgpu:*`) or the one file a file query names, and any finer query as it is.
pub fn expand_query(files: &[String], query: &str) -> Vec<String> {
    let (suite, rest) = query.split_once(':').unwrap_or((query, "*"));
    let (file, below) = match rest.split_once(':') {
        Some((f, b)) => (f, Some(b)),
        None => (rest, None),
    };
    let file_of = |q: &str| q.split(':').nth(1).unwrap_or("").to_owned();
    let in_suite = |q: &&String| q.split(':').next() == Some(suite);
    match below {
        Some("*") | None => {
            let wanted: Vec<&str> = file.split(',').filter(|p| !p.is_empty()).collect();
            let (prefix, wild) = match wanted.last() {
                Some(&"*") => (&wanted[..wanted.len() - 1], true),
                _ => (&wanted[..], below.is_none() && wanted.is_empty()),
            };
            files.iter().filter(in_suite).filter(|q| {
                let f = file_of(q);
                let have: Vec<&str> = f.split(',').collect();
                if wild { have.starts_with(prefix) } else { have == prefix }
            }).cloned().collect()
        }
        Some(_) => vec![query.to_owned()],
    }
}

/// The group a query is summarized under: its file's parent (`webgpu:api,operation,adapter`).
pub fn query_dir(query: &str) -> String {
    let mut parts = query.splitn(3, ':');
    let suite = parts.next().unwrap_or("");
    let file = parts.next().unwrap_or("");
    match file.rsplit_once(',') {
        Some((parent, _)) => format!("{suite}:{parent}"),
        None => suite.to_owned(),
    }
}

/// One case per query.
pub fn cases(queries: &[String]) -> Vec<CtsCase> {
    queries.iter().map(|q| CtsCase {
        id: q.clone(),
        dir: query_dir(q),
        url_path: format!("{HARNESS_PATH}?q={}", percent_encode_query(q)),
        skip: None,
    }).collect()
}

/// The `href` a done line ([`DONE_PREFIX`] taken off) names, when it is well formed.
fn done_href(json: &str) -> Option<String> {
    parse_json(json)?.get("href")?.as_str().map(str::to_owned)
}

/// The verdict on what the harness page logged; `end` is how its run ended. Only a `Done` run with
/// one well-formed done line whose count matches its distinct, well-formed case records passes.
pub fn verdict(lines: &[&str], end: DriveEnd) -> CtsVerdict {
    let mut subtests = Vec::new();
    let (mut done, mut errors, mut fatal) = (Vec::new(), Vec::new(), None);
    let (mut malformed, mut names, mut duplicate) = (Vec::new(), HashSet::new(), None);
    for line in lines {
        if let Some(rest) = line.strip_prefix(CASE_PREFIX) {
            let j = parse_json(rest);
            let field = |k: &str| j.as_ref().and_then(|j| j.get(k)).and_then(Json::as_str).map(str::to_owned);
            let (Some(name), Some(status)) = (field("name"), field("status")) else { malformed.push(*line); continue };
            let logs: Vec<&str> = j.as_ref().and_then(|j| j.get("logs")).and_then(Json::as_arr).map_or_else(Vec::new, |a| a.iter().filter_map(Json::as_str).collect());
            if !names.insert(name.clone()) && duplicate.is_none() {
                duplicate = Some(name.clone());
            }
            let message = (!logs.is_empty()).then(|| {
                let mut m = logs.join("\n");
                m.truncate((0..=MAX_SUBTEST_MESSAGE_BYTES.min(m.len())).rev().find(|&i| m.is_char_boundary(i)).unwrap_or(0));
                m
            });
            subtests.push(CtsSubtest { name, status, message });
        } else if let Some(rest) = line.strip_prefix(DONE_PREFIX) {
            match parse_json(rest).and_then(|j| j.get("count").and_then(Json::as_f64)).filter(|n| *n >= 0.0 && n.fract() == 0.0) {
                Some(n) => done.push(n as usize),
                None => malformed.push(*line),
            }
        } else if let Some(rest) = line.strip_prefix(ERROR_PREFIX) {
            let j = parse_json(rest);
            let field = |k: &str| j.as_ref().and_then(|j| j.get(k)).and_then(Json::as_str).map(str::to_owned);
            match (field("kind"), field("message")) {
                (Some(kind), Some(message)) if kind == "fatal" => fatal = Some(message),
                (Some(_), Some(message)) => errors.push(message),
                _ => malformed.push(*line),
            }
        }
    }
    let count = |s: &str| subtests.iter().filter(|t| t.status == s).count();
    let (pass, warn, skip) = (count("pass"), count("warn"), count("skip"));
    let failed: Vec<&CtsSubtest> = subtests.iter().filter(|t| !matches!(t.status.as_str(), "pass" | "warn" | "skip")).collect();
    let counts = format!("{pass} pass, {warn} warn, {skip} skip, {} fail of {}", failed.len(), subtests.len());
    let first_failure = || failed.first().map(|t| format!("{} {}: {}", t.status, t.name, t.message.as_deref().unwrap_or("").lines().next().unwrap_or(""))).unwrap_or_default();
    let mut v = if let Some(message) = fatal {
        CtsVerdict::new(CtsOutcome::Error, format!("harness failed: {}", message.lines().next().unwrap_or("")))
    } else if end != DriveEnd::Done || (done.is_empty() && malformed.is_empty()) {
        let why = match end {
            DriveEnd::Deadline => "not finished before the wall-clock timeout",
            DriveEnd::Stalled => "stalled before finishing",
            DriveEnd::Done => "finished without a done line",
        };
        let extra = if failed.is_empty() { String::new() } else { format!("; {}", first_failure()) };
        CtsVerdict::new(CtsOutcome::Timeout, format!("{why} ({counts}){extra}"))
    } else if let Some(line) = malformed.first() {
        CtsVerdict::new(CtsOutcome::Error, format!("{} malformed harness record(s), first: {}", malformed.len(), crate::cts_web_report::first_line(line, 120)))
    } else if done.len() > 1 {
        CtsVerdict::new(CtsOutcome::Error, format!("{} done lines for one query", done.len()))
    } else if let Some(name) = duplicate {
        CtsVerdict::new(CtsOutcome::Error, format!("case {name} recorded more than once ({counts})"))
    } else if done[0] != subtests.len() {
        CtsVerdict::new(CtsOutcome::Error, format!("the harness ran {} cases but {} were recorded ({counts})", done[0], subtests.len()))
    } else if !failed.is_empty() {
        CtsVerdict::new(CtsOutcome::Fail, format!("{counts}; {}", first_failure()))
    } else if !errors.is_empty() {
        CtsVerdict::new(CtsOutcome::Fail, format!("uncaught error: {} ({counts})", errors[0]))
    } else if subtests.is_empty() {
        CtsVerdict::new(CtsOutcome::Error, "the query matched no cases")
    } else if pass + warn == 0 {
        CtsVerdict::new(CtsOutcome::Skip, format!("all {skip} cases skipped"))
    } else {
        CtsVerdict::new(CtsOutcome::Pass, counts)
    };
    v.subtests = subtests;
    v
}

/// Runs one query in `s` and judges it: the done line must come from the case's own page.
pub fn run_case(s: &mut CtsSession, case: &CtsCase, deadline: Instant, idle_grace: Duration) -> CtsVerdict {
    s.navigate(&case.url_path);
    let mut seen = 0;
    let end = s.drive(deadline, idle_grace, &mut |s| {
        s.scan_new(&mut seen, |l| {
            l.strip_prefix(DONE_PREFIX).and_then(done_href).is_some_and(|h| s.is_document(&h, &case.url_path))
                || l.strip_prefix(ERROR_PREFIX).is_some_and(|j| j.contains("\"kind\":\"fatal\""))
        })
    });
    // The watchdog stops a script that runs past the deadline through the same path as a spent
    // budget: that is the deadline (a timeout with the cases recorded so far), not an error.
    let interrupted = s.interrupted();
    let lines: Vec<&str> = s.console.iter().map(|(_, l)| l.as_str()).collect();
    let mut v = verdict(&lines, if interrupted { DriveEnd::Deadline } else { end });
    // A crash or a script the runtime stopped is an error; the cases recorded before it stay.
    let stopped = s.crashed().map(|why| format!("page crashed: {why}"))
        .or_else(|| s.script_aborted().filter(|_| !interrupted).map(|why| format!("the runtime stopped a script: {why}")));
    if let Some(why) = stopped {
        v.outcome = CtsOutcome::Error;
        v.detail = why;
    } else if v.outcome == CtsOutcome::Timeout {
        let errors = s.console_errors(3);
        let console = if errors.is_empty() { String::new() } else { format!("; console: {}", errors.join(" | ")) };
        v.detail = format!("{}{console}; pending: {}", v.detail, s.pending_at_end);
    }
    v
}

/// Runs `queries` on a server for `root` (with the harness page) and scores them.
pub fn run_queries(queries: &[String], root: Option<PathBuf>, base: &str, mut files: VirtualFiles, config: &CtsRunConfig) -> Result<CtsReport, String> {
    files.insert(HARNESS_PATH.into(), (harness_html(base).into_bytes(), content_type(HARNESS_PATH).to_owned()));
    let serve = CtsServeConfig { root, files, html_prelude: None, wptserve: false };
    let config = webgpu_run_config(config);
    let grace = config.idle_grace;
    run_suite("webgpu", &cases(queries), serve, &config, &|s, case, deadline| run_case(s, case, deadline, grace))
}

/// Where the CTS build under `root` (canonical) keeps `<suite>/listing.js`, as `(served path,
/// url base)`. `suite` is a bare name (`webgpu`, `unittests`), never a path.
fn locate_out(root: &Path, suite: &str) -> Option<(PathBuf, &'static str)> {
    if suite.is_empty() || !suite.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return None;
    }
    if confined_file(root, &format!("out/{suite}/listing.js")).is_some() {
        Some((root.join("out"), "/out"))
    } else if confined_file(root, &format!("{suite}/listing.js")).is_some() {
        Some((root.to_owned(), ""))
    } else {
        None
    }
}

/// `--suite webgpu --root <webgpu cts checkout>`. A selection that names no spec file is an error.
pub fn run(opts: &CtsOptions, config: &CtsRunConfig) -> Result<CtsReport, String> {
    let root = opts.root.canonicalize().map_err(|e| format!("cannot open {}: {e}", opts.root.display()))?;
    let suite = opts.query.as_deref().and_then(|q| q.split(':').next()).filter(|s| !s.is_empty()).unwrap_or("webgpu");
    let (out, base) = locate_out(&root, suite)
        .ok_or_else(|| format!("no out/{suite}/listing.js under {} (a prebuilt CTS)", root.display()))?;
    let listing = read_confined_text(&out, &format!("{suite}/listing.js")).ok_or("cannot read listing.js")?;
    let files = parse_listing(&listing, suite)?;
    let queries = match &opts.query {
        Some(q) => expand_query(&files, q),
        None => files,
    };
    let queries: Vec<String> = queries.into_iter()
        .filter(|q| opts.filter.as_deref().is_none_or(|f| q.contains(f)))
        .take(opts.limit.unwrap_or(usize::MAX))
        .collect();
    if queries.is_empty() {
        return Err(format!("--query {} --filter {} selects no spec file", opts.query.as_deref().unwrap_or("(all)"),
            opts.filter.as_deref().unwrap_or("(none)")));
    }
    let served = if base.is_empty() { out } else { root };
    run_queries(&queries, Some(served), base, VirtualFiles::new(), config)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTING: &str = r#"// AUTO-GENERATED
export const listing = [
  { "file": [], "readme": "WebGPU conformance test suite." },
  { "file": ["api"], "readme": "API.\nTests." },
  { "file": ["api", "good"] },
  { "file": ["api", "bad"] },
  { "file": ["api", "deep", "throws"] },
  { "file": ["api", "asset"] },
  { "file": ["shader", "skipped"] }
];
"#;

    #[test]
    fn listing_and_queries() {
        let files = parse_listing(LISTING, "webgpu").unwrap();
        assert_eq!(files, ["webgpu:api,good:*", "webgpu:api,bad:*", "webgpu:api,deep,throws:*", "webgpu:api,asset:*", "webgpu:shader,skipped:*"]);
        assert_eq!(expand_query(&files, "webgpu:api,*"), ["webgpu:api,good:*", "webgpu:api,bad:*", "webgpu:api,deep,throws:*", "webgpu:api,asset:*"]);
        assert_eq!(expand_query(&files, "webgpu:*").len(), 5);
        assert!(expand_query(&files, "webgpu:nothing,here,*").is_empty(), "an unmatched subtree selects nothing (run() rejects it)");
        assert!(locate_out(Path::new("/"), "../etc").is_none(), "the suite component is a bare name");
        assert!(harness_html("/out").contains("setBaseResourcePath(\"/out/resources\")"), "CTS assets resolve under the served build");
        assert_eq!(expand_query(&files, "webgpu"), files, "a bare suite name runs it all");
        assert_eq!(expand_query(&files, "webgpu:api,bad:*"), ["webgpu:api,bad:*"]);
        assert_eq!(expand_query(&files, "webgpu:api,bad"), ["webgpu:api,bad:*"]);
        assert_eq!(expand_query(&files, "webgpu:api,good:one:x=1"), ["webgpu:api,good:one:x=1"], "a finer query runs as given");
        assert!(expand_query(&files, "unittests:*").is_empty());
        assert_eq!(query_dir("webgpu:api,deep,throws:*"), "webgpu:api,deep");
        assert_eq!(cases(&files)[0].url_path, "__cts_web/webgpu.html?q=webgpu:api,good:*");
        assert!(parse_listing("export const listing = 5;", "webgpu").is_err());
    }

    /// A CTS-shaped `out/` tree: the three modules the harness imports, with spec "files" whose
    /// cases pass, warn, skip, fail or throw by name.
    fn fake_cts() -> VirtualFiles {
        let mut f = VirtualFiles::new();
        let mut add = |p: &str, c: &str| { f.insert(p.into(), (c.as_bytes().to_vec(), content_type(p).to_owned())); };
        add("out/common/internal/query/parseQuery.js", "export function parseQuery(s) { if (!s.startsWith('webgpu:')) throw new Error('bad query ' + s); return { s, toString() { return s; } }; }");
        add("out/common/internal/logging/logger.js", "export class Logger { record(name) { const res = { status: 'running', timems: -1 }; return [{ res }, res]; } }");
        add("out/common/framework/resources.js", "let base = './resources'; export function setBaseResourcePath(p) { base = p; }\
            export function getResourcePath(p) { return base + '/' + p; }");
        add("out/resources/webgpu.png", "not really a png");
        add("out/common/internal/file_loader.js", r#"
import { getResourcePath } from './../framework/resources.js';
const plans = { 'api,good': ['pass', 'warn', 'skip'], 'api,bad': ['pass', 'fail'], 'api,deep,throws': ['pass', 'throw'],
  'api,asset': ['asset'], 'shader,skipped': ['skip', 'skip'] };
export class DefaultTestFileLoader {
  async loadCases(q) {
    const file = q.s.split(':')[1];
    return (plans[file] || []).map((status, i) => ({
      query: { toString: () => q.s.replace('*', 'case' + i) },
      async run(rec) {
        await new Promise((r) => setTimeout(r, 5));
        if (status === 'throw') throw new Error('run threw');
        if (status === 'asset') {
          const r = await fetch(getResourcePath('webgpu.png'));
          status = r.ok ? 'pass' : 'fail';
        }
        rec.res.status = status;
        rec.res.timems = 5;
        rec.res.logs = status === 'pass' ? [] : [{ toJSON: () => 'EXPECTATION FAILED: ' + status + ' details' }];
      },
    }));
  }
}"#);
        f
    }

    #[test]
    fn query_runner_reports_every_case_end_to_end() {
        let files = parse_listing(LISTING, "webgpu").unwrap();
        let config = CtsRunConfig { threads: 2, timeout: Duration::from_secs(15), idle_grace: Duration::from_millis(300), ..Default::default() };
        let mut queries = files.clone();
        queries.push("other:api,good:*".into());
        let report = run_queries(&queries, None, "/out", fake_cts(), &config).unwrap();
        let got: Vec<(&str, CtsOutcome)> = report.results.iter().map(|r| (r.id.as_str(), r.outcome)).collect();
        assert_eq!(got, [
            ("webgpu:api,good:*", CtsOutcome::Pass),
            ("webgpu:api,bad:*", CtsOutcome::Fail),
            ("webgpu:api,deep,throws:*", CtsOutcome::Fail),
            ("webgpu:api,asset:*", CtsOutcome::Pass),
            ("webgpu:shader,skipped:*", CtsOutcome::Skip),
            ("other:api,good:*", CtsOutcome::Error),
        ], "{report:#?}");
        let statuses = |i: usize| report.results[i].subtests.iter().map(|t| t.status.as_str()).collect::<Vec<_>>();
        assert_eq!(statuses(0), ["pass", "warn", "skip"]);
        assert_eq!(statuses(1), ["pass", "fail"]);
        assert_eq!(statuses(2), ["pass", "exception"]);
        assert_eq!(report.results[0].subtests[0].name, "webgpu:api,good:case0");
        assert!(report.results[1].detail.contains("EXPECTATION FAILED: fail details"), "{}", report.results[1].detail);
        assert!(report.results[2].subtests[1].message.as_deref().unwrap_or("").contains("run threw"));
        assert!(report.results[5].detail.contains("bad query"), "{}", report.results[5].detail);
        assert!(run_queries(&[], None, "/out", fake_cts(), &config).is_err(), "an empty selection is an error, not a clean run");
        assert_eq!(report.dirs.iter().map(|d| d.dir.as_str()).collect::<Vec<_>>(), ["other:api", "webgpu:api", "webgpu:api,deep", "webgpu:shader"]);
    }

    #[test]
    fn webgpu_raises_the_js_budgets_and_other_suites_keep_theirs() {
        use crate::cts_web_core::{headless_runtime_config, SilentAudioSink};
        let base = CtsRunConfig { threads: 1, ..Default::default() };
        assert_eq!((base.js_ops_budget, base.js_microtasks_per_turn, base.js_jit), (None, None, false));
        let webgpu = webgpu_run_config(&base);
        assert_eq!(webgpu.js_ops_budget, Some(DEFAULT_WEBGPU_JS_OPS_BUDGET));
        assert_eq!(webgpu.js_microtasks_per_turn, Some(DEFAULT_WEBGPU_MICROTASKS_PER_TURN));
        assert_eq!((base.gpu_contexts_per_origin, webgpu.gpu_contexts_per_origin), (None, Some(DEFAULT_WEBGPU_CONTEXTS_PER_ORIGIN)));
        let four = webgpu_run_config(&CtsRunConfig { threads: 4, ..Default::default() });
        assert_eq!(four.gpu_contexts_per_origin, Some(4 * DEFAULT_WEBGPU_CONTEXTS_PER_ORIGIN), "workers share the origin's cap");
        let explicit = CtsRunConfig { js_ops_budget: Some(7), ..Default::default() };
        assert_eq!(webgpu_run_config(&explicit).js_ops_budget, Some(7), "--ops-budget wins over the suite default");
        let audio = SilentAudioSink::default();
        let rt = |run: &CtsRunConfig| {
            let c = headless_runtime_config(None, None, &audio, run);
            (c.script_ops_budget, c.turn_ops_budget, c.max_microtasks_per_turn)
        };
        let runtime_cap = makepad_web_runtime::RuntimeConfig::default().max_microtasks_per_turn;
        assert_eq!(rt(&base), (500_000_000, 500_000_000, runtime_cap), "WebAudio and WebGL keep the runtime's caps");
        assert_eq!(rt(&webgpu), (10_000_000_000, 10_000_000_000, 1 << 24));
        let jit = |js_jit: bool| headless_runtime_config(None, None, &audio, &CtsRunConfig { js_jit, ..base.clone() }).jit_enabled;
        assert_eq!((jit(false), jit(true)), (false, true), "--jit turns on the runtime's JIT");
    }

    /// A case whose subcases settle without a macrotask turn (a validation file) runs its whole
    /// await chain in one microtask checkpoint: the WebGPU suite's cap lets it finish, a small
    /// cap stops it as an exhausted budget.
    #[test]
    fn long_await_chains_finish_under_the_webgpu_caps() {
        let mut files = fake_cts();
        files.insert("out/common/internal/file_loader.js".into(), (r#"
export class DefaultTestFileLoader {
  async loadCases(q) {
    return [{ query: { toString: () => q.s.replace('*', 'deep') }, async run(rec) {
      for (let i = 0; i < 20000; i++) await null;
      rec.res.status = 'pass';
    } }];
  }
}"#.as_bytes().to_vec(), content_type("x.js").to_owned()));
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_secs(15), idle_grace: Duration::from_millis(300), ..Default::default() };
        let queries = ["webgpu:api,deep:*".to_owned()];
        let report = run_queries(&queries, None, "/out", files.clone(), &config).unwrap();
        assert_eq!(report.results[0].outcome, CtsOutcome::Pass, "{report:#?}");
        files.insert(HARNESS_PATH.into(), (harness_html("/out").into_bytes(), content_type(HARNESS_PATH).to_owned()));
        let serve = CtsServeConfig { root: None, files, html_prelude: None, wptserve: false };
        let grace = config.idle_grace;
        let config = CtsRunConfig { js_microtasks_per_turn: Some(4_096), ..config };
        let capped = run_suite("webgpu", &cases(&queries), serve, &config, &|s, case, deadline| run_case(s, case, deadline, grace)).unwrap();
        assert_eq!(capped.results[0].outcome, CtsOutcome::Error, "{capped:#?}");
        assert!(capped.results[0].detail.contains("microtasks in one checkpoint"), "{}", capped.results[0].detail);
    }

    #[test]
    fn a_script_the_watchdog_stops_is_a_timeout() {
        let mut files = fake_cts();
        files.insert("out/common/internal/file_loader.js".into(), (r#"
export class DefaultTestFileLoader {
  async loadCases(q) {
    return [{ query: { toString: () => q.s.replace('*', 'spin') }, async run(rec) { for (;;) {} } }];
  }
}"#.as_bytes().to_vec(), content_type("x.js").to_owned()));
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_millis(400), idle_grace: Duration::from_millis(300), ..Default::default() };
        let report = run_queries(&["webgpu:api,spin:*".to_owned()], None, "/out", files, &config).unwrap();
        let r = &report.results[0];
        assert_eq!(r.outcome, CtsOutcome::Timeout, "{report:#?}");
        assert!(!r.detail.contains("budget"), "a deadline stop is no budget error: {}", r.detail);
    }

    #[test]
    fn unfinished_pages_keep_their_cases() {
        let lines = [r#"__CTS_WEBGPU_CASE__:{"name":"webgpu:a:x","status":"fail","timems":1,"logs":["boom"]}"#];
        let v = verdict(&lines, DriveEnd::Deadline);
        assert_eq!(v.outcome, CtsOutcome::Timeout);
        assert_eq!(v.subtests.len(), 1);
        assert!(v.detail.contains("boom"), "{}", v.detail);
        let err = [r#"__CTS_WEBGPU_CASE__:{"name":"a","status":"pass","logs":[]}"#, r#"__CTS_WEBGPU_ERROR__:{"kind":"uncaught","message":"late"}"#, "__CTS_WEBGPU_DONE__:{\"count\":1}"];
        assert_eq!(verdict(&err, DriveEnd::Done).outcome, CtsOutcome::Fail, "an uncaught error fails a finished file");
    }

    #[test]
    fn incomplete_or_malformed_streams_never_pass() {
        let case = |n: &str| format!(r#"__CTS_WEBGPU_CASE__:{{"name":"{n}","status":"pass","logs":[]}}"#);
        let done = |n: usize| format!("__CTS_WEBGPU_DONE__:{{\"count\":{n}}}");
        let judge = |lines: &[String], end: DriveEnd| {
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            let v = verdict(&lines, end);
            (v.outcome, v.detail)
        };
        assert_eq!(judge(&[case("a"), case("b"), done(2)], DriveEnd::Done).0, CtsOutcome::Pass);
        let (outcome, detail) = judge(&[case("a"), done(2)], DriveEnd::Done);
        assert_eq!(outcome, CtsOutcome::Error, "a missing case record: {detail}");
        assert!(detail.contains("ran 2 cases but 1"), "{detail}");
        assert_eq!(judge(&[case("a"), case("a"), done(2)], DriveEnd::Done).0, CtsOutcome::Error, "a duplicate case record");
        assert_eq!(judge(&[case("a"), "__CTS_WEBGPU_CASE__:{\"name\":".into(), done(2)], DriveEnd::Done).0, CtsOutcome::Error, "an unparseable record");
        assert_eq!(judge(&[case("a"), "__CTS_WEBGPU_DONE__:{}".into()], DriveEnd::Done).0, CtsOutcome::Error, "a done line without its count");
        assert_eq!(judge(&[case("a"), done(1), done(1)], DriveEnd::Done).0, CtsOutcome::Error, "two done lines");
        assert_eq!(judge(&[case("a"), done(1)], DriveEnd::Deadline).0, CtsOutcome::Timeout, "a done line seen after the deadline");
    }
}

#![forbid(unsafe_code)]

//! `cts-web --suite webaudio`: the WPT `webaudio/` directory under `testharness.js`.
//!
//! The WPT checkout is served as `http://localhost:<port>/`, with `{{hosts[alt][]}}` and the
//! subdomain templates on the cross-origin `http://127.0.0.1:<port>/`. `testharness.js` is the
//! checkout's own (the built-in compatible one when it has none); `testharnessreport.js` is
//! replaced by [`REPORT_JS`], which (in the top-level document only) turns off the harness's DOM
//! output, records uncaught errors under the `allow_uncaught_exception` policy in force when each
//! happened, and posts the completion with the document's `href` as one console line,
//! [`REPORT_PREFIX`] + JSON. `*.window.js` and `*.any.js` tests run in the window wrapper the WPT
//! server would generate for them.
//!
//! A page passes only when its own document's harness completed with status OK before the
//! deadline, at least one subtest ran, every subtest passed, no disallowed uncaught error was seen
//! and the runtime neither crashed nor stopped a script. Crash tests (`*-crash.html`,
//! `crashtests/`) pass when the requested document committed (not the runtime's load-error page),
//! has a document element, finished loading and dropped `test-wait`.

use crate::cts_web_core::{dir_of, run_suite, CtsCase, CtsOptions, CtsOutcome, CtsReport, CtsRunConfig, CtsSession, CtsSubtest, CtsVerdict, DriveEnd};
use crate::cts_web_server::{confined_file, content_type, read_confined, CtsServeConfig, VirtualFiles};
use crate::runner::{parse_json, Json};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub const REPORT_PREFIX: &str = "__CTS_WPT_REPORT__:";

/// Served as `/resources/testharnessreport.js`.
/// A frame's harness reports nothing: only the top-level document can finish a case.
pub const REPORT_JS: &str = r#"(function () {
  if (self.parent !== self) return;
  var P = "__CTS_WPT_REPORT__:", uncaught = [], allowed = 0, allowUncaught = false, sent = false;
  function note(m) { if (allowUncaught) allowed++; else uncaught.push(String(m)); }
  self.addEventListener("error", function (e) {
    note((e && (e.message || (e.error && e.error.message))) || "uncaught error");
  });
  self.addEventListener("unhandledrejection", function (e) {
    var r = e && e.reason;
    note("unhandled rejection: " + ((r && r.message) || r));
  });
  // As upstream: each setup (and each promise_setup, when it runs) sets the policy it names.
  function policy(p) {
    if (p && typeof p === "object" && Object.prototype.hasOwnProperty.call(p, "allow_uncaught_exception"))
      allowUncaught = !!p.allow_uncaught_exception;
  }
  if (typeof setup === "function") {
    var realSetup = setup;
    self.setup = function (a, b) {
      policy(typeof a === "function" ? b : a);
      return realSetup.apply(this, arguments);
    };
    try { realSetup({ output: false }); } catch (e) {}
  }
  if (typeof promise_setup === "function") {
    var realPromiseSetup = promise_setup;
    self.promise_setup = function (func, properties) {
      return realPromiseSetup.call(this, function () { policy(properties); return func.apply(this, arguments); }, properties);
    };
  }
  add_completion_callback(function (tests, status) {
    if (sent) return;
    sent = true;
    var out = { href: String(location.href), status: status.status, message: status.message == null ? null : String(status.message),
                allow_uncaught: allowUncaught, allowed_uncaught: allowed, uncaught: uncaught, tests: [] };
    for (var i = 0; i < tests.length; i++) {
      var t = tests[i];
      out.tests.push({ name: String(t.name), status: t.status, message: t.message == null ? null : String(t.message) });
    }
    console.log(P + JSON.stringify(out));
  });
})();
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WptPageKind {
    Testharness,
    Crashtest,
}

/// A test page: a file on disk, or the generated wrapper of a `*.window.js` / `*.any.js` test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WptPage {
    /// Path under the served root (`webaudio/the-audio-api/x/y.html`).
    pub path: String,
    pub kind: WptPageKind,
    /// `?…` / `#…` variants from `<meta name=variant>` or `// META: variant=`; each runs as its own case.
    pub variants: Vec<String>,
}

const SKIP_DIRS: &[&str] = &["resources", "support", "tools", "META"];

fn is_crash_path(path: &str) -> bool {
    path.split('/').any(|p| p == "crashtests") || path.rsplit('/').next().is_some_and(|n| n.contains("-crash."))
}

/// The `content` of every `<meta name=variant content=…>` in `html`.
fn meta_variants(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = lower[from..].find("<meta").map(|i| i + from) {
        let end = lower[at..].find('>').map_or(lower.len(), |i| at + i);
        let tag = &html[at..end];
        if attr(tag, "name").is_some_and(|n| n.eq_ignore_ascii_case("variant")) {
            if let Some(v) = attr(tag, "content").filter(|v| v.starts_with(['?', '#'])) {
                out.push(v);
            }
        }
        from = end;
    }
    out
}

/// The value of attribute `name` in one start tag.
fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(at) = lower[from..].find(name).map(|i| i + from) {
        let before_ok = at > 0 && lower.as_bytes()[at - 1].is_ascii_whitespace();
        let rest = lower[at + name.len()..].trim_start();
        if before_ok && rest.starts_with('=') {
            let raw = tag[tag.len() - rest.len() + 1..].trim_start();
            return Some(match raw.chars().next() {
                Some(q @ ('"' | '\'')) => raw[1..].split(q).next().unwrap_or("").to_owned(),
                _ => raw.split(|c: char| c.is_ascii_whitespace() || c == '>').next().unwrap_or("").trim_end_matches('/').to_owned(),
            });
        }
        from = at + name.len();
    }
    None
}

/// The window wrapper the WPT server generates for a `*.window.js` / `*.any.js` test, and its variants.
pub fn script_wrapper(js_path: &str, source: &str) -> (String, Vec<String>) {
    let (mut title, mut scripts, mut variants, mut long) = (None, Vec::new(), Vec::new(), false);
    for line in source.lines().map(str::trim).take_while(|l| l.is_empty() || l.starts_with("//")) {
        let Some((key, value)) = line.trim_start_matches('/').trim().strip_prefix("META:").and_then(|m| m.trim().split_once('=')) else { continue };
        match key.trim() {
            "title" => title = Some(value.trim().to_owned()),
            "script" => scripts.push(value.trim().to_owned()),
            "timeout" => long = value.trim() == "long",
            "variant" => variants.push(value.trim().to_owned()),
            _ => {}
        }
    }
    let name = js_path.rsplit('/').next().unwrap_or(js_path);
    let esc = |s: &str| s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;");
    let mut html = String::from("<!doctype html>\n<meta charset=utf-8>\n");
    if long {
        html.push_str("<meta name=timeout content=long>\n");
    }
    html.push_str(&format!("<title>{}</title>\n", esc(title.as_deref().unwrap_or(name))));
    html.push_str("<script>self.GLOBAL = { isWindow: function () { return true; }, isWorker: function () { return false; }, isShadowRealm: function () { return false; } };</script>\n");
    html.push_str("<script src=\"/resources/testharness.js\"></script>\n<script src=\"/resources/testharnessreport.js\"></script>\n");
    for s in &scripts {
        html.push_str(&format!("<script src=\"{}\"></script>\n", esc(s)));
    }
    html.push_str(&format!("<div id=log></div>\n<script src=\"{}\"></script>\n", esc(name)));
    (html, variants)
}

/// The test pages among `(path, contents)` entries of a checkout (paths under the served root),
/// and the wrappers to serve for its script tests. Helper pages (no `testharness.js`, not a
/// crash test) and everything under `resources/`, `support/` and `tools/` are left out.
pub fn discover_from(entries: &[(String, String)]) -> (Vec<WptPage>, VirtualFiles) {
    let mut pages = Vec::new();
    let mut wrappers = VirtualFiles::new();
    for (path, contents) in entries {
        if path.split('/').any(|p| SKIP_DIRS.contains(&p) || p.starts_with('.')) {
            continue;
        }
        let name = path.rsplit('/').next().unwrap_or(path);
        if name.ends_with(".html") || name.ends_with(".htm") || name.ends_with(".xhtml") {
            let kind = if is_crash_path(path) {
                WptPageKind::Crashtest
            } else if contents.contains("/resources/testharness.js") {
                WptPageKind::Testharness
            } else {
                continue;
            };
            pages.push(WptPage { path: path.clone(), kind, variants: meta_variants(contents) });
        } else if let Some(stem) = name.strip_suffix(".window.js").or_else(|| name.strip_suffix(".any.js")) {
            let suffix = if name.ends_with(".window.js") { "window" } else { "any" };
            let page = format!("{}{stem}.{suffix}.html", &path[..path.len() - name.len()]);
            let (html, variants) = script_wrapper(path, contents);
            wrappers.insert(page.clone(), (html.into_bytes(), content_type(&page).to_owned()));
            pages.push(WptPage { path: page, kind: WptPageKind::Testharness, variants });
        }
    }
    pages.sort_by(|a, b| a.path.cmp(&b.path));
    (pages, wrappers)
}

/// Every `.html`, `.htm`, `.xhtml` and `.js` file under `<root>/<subdir>`, as `(path, contents)`.
pub fn read_checkout(root: &Path, subdir: &str) -> std::io::Result<Vec<(String, String)>> {
    fn walk(root: &Path, dir: &Path, rel: &str, out: &mut Vec<(String, String)>) -> std::io::Result<()> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            let rel = format!("{rel}/{name}");
            // `file_type` does not follow symlinks: a link (to a file or a directory) is skipped.
            let ty = e.file_type()?;
            if ty.is_dir() {
                if !SKIP_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                    walk(root, &e.path(), &rel, out)?;
                }
            } else if ty.is_file() && [".html", ".htm", ".xhtml", ".js"].iter().any(|x| name.ends_with(x)) {
                if let Some(bytes) = read_confined(root, &rel) {
                    out.push((rel, String::from_utf8_lossy(&bytes).into_owned()));
                }
            }
        }
        Ok(())
    }
    let root = root.canonicalize()?;
    let mut out = Vec::new();
    let subdir = subdir.trim_matches('/');
    if subdir.split('/').any(|p| p == "..") {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "subdir leaves the root"));
    }
    walk(&root, &root.join(subdir), subdir, &mut out)?;
    Ok(out)
}

/// The server for a WPT checkout at `root` (or only `files`): the report hook, and the built-in
/// `testharness.js` when the checkout has none.
pub fn serve_config(root: Option<PathBuf>, mut files: VirtualFiles) -> CtsServeConfig {
    let root = root.map(|r| r.canonicalize().unwrap_or(r));
    let js = |s: &str| (s.as_bytes().to_vec(), content_type("x.js").to_owned());
    files.insert("resources/testharnessreport.js".into(), js(REPORT_JS));
    let on_disk = |p: &str| root.as_ref().is_some_and(|r| confined_file(r, p).is_some());
    if !on_disk("resources/testharness.js") {
        if let Some((shim, _)) = crate::shims::fast("resources/testharness.js") {
            files.insert("resources/testharness.js".into(), js(shim));
        }
    }
    // The WPT server's alias for the WebIDL parser idlharness.js tests load.
    if !on_disk("resources/WebIDLParser.js") {
        if let Some(bytes) = root.as_ref().and_then(|r| read_confined(r, "resources/webidl2/lib/webidl2.js")) {
            files.insert("resources/WebIDLParser.js".into(), (bytes, content_type("x.js").to_owned()));
        }
    }
    CtsServeConfig { root, files, html_prelude: None, substitute: true }
}

/// One case per page and variant.
pub fn cases(pages: &[WptPage]) -> Vec<CtsCase> {
    let mut out = Vec::new();
    for p in pages {
        let variants: Vec<&str> = if p.variants.is_empty() { vec![""] } else { p.variants.iter().map(String::as_str).collect() };
        for v in variants {
            let id = format!("{}{v}", p.path);
            out.push(CtsCase { dir: dir_of(&p.path), url_path: id.clone(), id, skip: None });
        }
    }
    out
}

const SUBTEST_STATUS: [&str; 5] = ["PASS", "FAIL", "TIMEOUT", "NOTRUN", "PRECONDITION_FAILED"];

/// The verdict on a completion report ([`REPORT_PREFIX`] taken off).
pub fn verdict_from_report(report: &str) -> CtsVerdict {
    let Some(json) = parse_json(report) else { return CtsVerdict::new(CtsOutcome::Error, "unreadable completion report") };
    let num = |v: Option<&Json>| v.and_then(Json::as_f64).map_or(-1, |n| n as i64);
    let subtests: Vec<(i64, CtsSubtest)> = json.get("tests").and_then(Json::as_arr).map_or_else(Vec::new, |tests| {
        tests.iter().map(|t| {
            let status = num(t.get("status"));
            let name = SUBTEST_STATUS.get(status as usize).copied().unwrap_or("UNKNOWN");
            (status, CtsSubtest {
                name: t.get("name").and_then(Json::as_str).unwrap_or("").to_owned(),
                status: name.to_owned(),
                message: t.get("message").and_then(Json::as_str).map(str::to_owned),
            })
        }).collect()
    });
    let harness = num(json.get("status"));
    let message = json.get("message").and_then(Json::as_str).unwrap_or("");
    // The hook lists only the errors the page's policy did not allow when they happened.
    let uncaught: Vec<&str> = json.get("uncaught").and_then(Json::as_arr).map_or_else(Vec::new, |a| a.iter().filter_map(Json::as_str).collect());
    let failing: Vec<&CtsSubtest> = subtests.iter().filter(|(s, _)| *s != 0 && *s != 4).map(|(_, t)| t).collect();
    let passed = subtests.iter().filter(|(s, _)| *s == 0).count();
    let precondition = subtests.iter().filter(|(s, _)| *s == 4).count();
    let mut v = match harness {
        0 if !uncaught.is_empty() => CtsVerdict::new(CtsOutcome::Fail, format!("uncaught error: {}", uncaught[0])),
        0 if subtests.is_empty() => CtsVerdict::new(CtsOutcome::Error, "harness completed with no subtests"),
        0 if !failing.is_empty() => {
            let first = failing[0];
            CtsVerdict::new(CtsOutcome::Fail, format!("{}/{} subtests failed; {} {}: {}", failing.len(), subtests.len(),
                first.status, first.name, first.message.as_deref().unwrap_or("")))
        }
        0 if passed == 0 => CtsVerdict::new(CtsOutcome::Skip, format!("all {precondition} subtests failed a precondition")),
        0 if precondition > 0 => CtsVerdict::new(CtsOutcome::Pass, format!("{passed} subtests passed, {precondition} failed a precondition")),
        0 => CtsVerdict::new(CtsOutcome::Pass, format!("{passed} subtests passed")),
        1 => CtsVerdict::new(CtsOutcome::Error, format!("harness error: {message}")),
        2 => CtsVerdict::new(CtsOutcome::Timeout, format!("harness timeout: {message}")),
        3 => CtsVerdict::new(CtsOutcome::Skip, format!("harness precondition failed: {message}")),
        s => CtsVerdict::new(CtsOutcome::Error, format!("unknown harness status {s}: {message}")),
    };
    v.subtests = subtests.into_iter().map(|(_, t)| t).collect();
    v
}

fn no_report(s: &CtsSession, end: DriveEnd, what: &str) -> CtsVerdict {
    let why = match end {
        DriveEnd::Deadline => format!("no {what} before the wall-clock timeout"),
        DriveEnd::Done => format!("no {what} from the test's own document"),
        DriveEnd::Stalled => format!("stalled: no {what} and nothing left to run"),
    };
    let errors = s.console_errors(3);
    CtsVerdict::new(CtsOutcome::Timeout, if errors.is_empty() { why } else { format!("{why}; console: {}", errors.join(" | ")) })
}

/// The `href` a completion report ([`REPORT_PREFIX`] taken off) names.
fn report_href(report: &str) -> Option<String> {
    parse_json(report)?.get("href")?.as_str().map(str::to_owned)
}

/// The title of the page the runtime shows in place of a document it could not load
/// (`PageSession::show_error`); a crash test that shows it never ran.
const LOAD_ERROR_TITLE: &str = "Could not load page";

/// What a crash test's document looks like: `(href, has a document element, is the runtime's
/// load-error page, still has test-wait)`.
fn crash_state(s: &mut CtsSession) -> Option<(String, bool, bool, bool)> {
    let probe = format!("JSON.stringify({{ href: String(location.href), root: !!document.documentElement, \
        error: document.title === {LOAD_ERROR_TITLE:?}, \
        wait: !!(document.documentElement && document.documentElement.classList.contains('test-wait')) }})");
    let j = parse_json(&s.eval(&probe)?)?;
    let flag = |k: &str| matches!(j.get(k), Some(Json::Bool(true)));
    Some((j.get("href")?.as_str()?.to_owned(), flag("root"), flag("error"), flag("wait")))
}

fn run_crashtest(s: &mut CtsSession, case: &CtsCase, deadline: Instant, idle_grace: std::time::Duration) -> CtsVerdict {
    let mut last = None;
    let end = s.drive(deadline, idle_grace, &mut |s| {
        if s.is_loading() {
            return false;
        }
        last = crash_state(s);
        // Finished: the load-error page (whatever its URL), or the requested document without
        // test-wait (or without a document element, which fails below).
        last.as_ref().is_some_and(|(href, root, error, wait)| *error || (s.is_document(href, &case.url_path) && (!root || !wait)))
    });
    if let Some(why) = s.crashed() {
        return CtsVerdict::new(CtsOutcome::Fail, format!("crashed: {why}"));
    }
    if let Some(why) = s.script_aborted() {
        return CtsVerdict::new(CtsOutcome::Error, format!("the runtime stopped a script: {why}"));
    }
    match (end, last) {
        (DriveEnd::Done, Some((_, _, true, _))) => CtsVerdict::new(CtsOutcome::Error, "the test document did not load (the runtime's load-error page)"),
        (DriveEnd::Done, Some((_, false, _, _))) => CtsVerdict::new(CtsOutcome::Error, "the test document has no document element"),
        (DriveEnd::Done, Some(_)) => CtsVerdict::new(CtsOutcome::Pass, "loaded without crashing"),
        (end, Some((href, ..))) if !s.is_document(&href, &case.url_path) => {
            CtsVerdict::new(CtsOutcome::Timeout, format!("{end:?}: the test document never committed (showing {href})"))
        }
        (end, _) => no_report(s, end, "load with test-wait removed"),
    }
}

/// Runs one page in `s` and judges it. Only the completion report of the case's own top-level
/// document counts, and a crash or a script the runtime stopped outranks it.
pub fn run_case(s: &mut CtsSession, case: &CtsCase, deadline: Instant, idle_grace: std::time::Duration) -> CtsVerdict {
    s.navigate(&case.url_path);
    if is_crash_path(&case.id) {
        return run_crashtest(s, case, deadline, idle_grace);
    }
    let mut seen = 0;
    let ours = |s: &CtsSession, report: &str| report_href(report).is_some_and(|h| s.is_document(&h, &case.url_path));
    let end = s.drive(deadline, idle_grace, &mut |s| s.scan_new(&mut seen, |l| l.strip_prefix(REPORT_PREFIX).is_some_and(|r| ours(s, r))));
    if let Some(why) = s.crashed() {
        return CtsVerdict::new(CtsOutcome::Error, format!("page crashed: {why}"));
    }
    if let Some(why) = s.script_aborted() {
        return CtsVerdict::new(CtsOutcome::Error, format!("the runtime stopped a script: {why}"));
    }
    if end != DriveEnd::Done {
        return no_report(s, end, "completion report");
    }
    match s.markers(REPORT_PREFIX).find(|r| ours(s, r)) {
        Some(report) => verdict_from_report(report),
        None => no_report(s, end, "completion report"),
    }
}

/// Runs `pages` on a server for `root` plus `files` and scores them.
pub fn run_pages(pages: &[WptPage], root: Option<PathBuf>, files: VirtualFiles, opts: &CtsOptions, config: &CtsRunConfig) -> Result<CtsReport, String> {
    let selected = opts.select(cases(pages));
    let grace = config.idle_grace;
    run_suite("webaudio", &selected, serve_config(root, files), config, &|s, case, deadline| run_case(s, case, deadline, grace))
}

/// `--suite webaudio --root <wpt checkout>`.
pub fn run(opts: &CtsOptions, config: &CtsRunConfig) -> Result<CtsReport, String> {
    let entries = read_checkout(&opts.root, "webaudio").map_err(|e| format!("cannot read {}/webaudio: {e}", opts.root.display()))?;
    let (pages, wrappers) = discover_from(&entries);
    run_pages(&pages, Some(opts.root.clone()), wrappers, opts, config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const HEAD: &str = "<!doctype html><script src=/resources/testharness.js></script><script src=/resources/testharnessreport.js></script>";

    #[test]
    fn discovery_wraps_scripts_and_skips_helpers() {
        let e = |p: &str, c: &str| (p.to_owned(), c.to_owned());
        let entries = [
            e("webaudio/a/gain.html", HEAD),
            e("webaudio/a/helper.html", "<p>no harness"),
            e("webaudio/a/resources/frame.html", HEAD),
            e("webaudio/a/v.sub.html", &format!("{HEAD}<meta name=\"variant\" content=\"?x=1\"><meta name=variant content='?x=2'>")),
            e("webaudio/a/x-crash.html", "<p>"),
            e("webaudio/crashtests/y.html", "<p>"),
            e("webaudio/b/p.window.js", "// META: title=Panner\n// META: script=../resources/util.js\n// META: timeout=long\ntest(() => {});"),
            e("webaudio/b/helpers.js", "function x() {}"),
        ];
        let (pages, wrappers) = discover_from(&entries);
        let got: Vec<(&str, WptPageKind, usize)> = pages.iter().map(|p| (p.path.as_str(), p.kind, p.variants.len())).collect();
        assert_eq!(got, [
            ("webaudio/a/gain.html", WptPageKind::Testharness, 0),
            ("webaudio/a/v.sub.html", WptPageKind::Testharness, 2),
            ("webaudio/a/x-crash.html", WptPageKind::Crashtest, 0),
            ("webaudio/b/p.window.html", WptPageKind::Testharness, 0),
            ("webaudio/crashtests/y.html", WptPageKind::Crashtest, 0),
        ]);
        let wrapper = String::from_utf8(wrappers["webaudio/b/p.window.html"].0.clone()).unwrap();
        for needle in ["<title>Panner</title>", "content=long", "src=\"../resources/util.js\"", "src=\"p.window.js\"", "testharnessreport.js"] {
            assert!(wrapper.contains(needle), "wrapper lacks {needle}: {wrapper}");
        }
        assert_eq!(cases(&pages).iter().filter(|c| c.id.contains("v.sub.html?x=")).count(), 2, "each variant is its own case");
    }

    #[test]
    fn report_verdicts_are_truthful() {
        let v = |r: &str| verdict_from_report(r).outcome;
        let t = |s: u8| format!("{{\"name\":\"t{s}\",\"status\":{s},\"message\":null}}");
        let rep = |hs: u8, tests: &[String], extra: &str| format!("{{\"status\":{hs},\"message\":null,\"uncaught\":[{extra}],\"tests\":[{}]}}", tests.join(","));
        assert_eq!(v(&rep(0, &[t(0), t(0)], "")), CtsOutcome::Pass);
        assert_eq!(v(&rep(0, &[t(0), t(1)], "")), CtsOutcome::Fail);
        assert_eq!(v(&rep(0, &[t(0), t(3)], "")), CtsOutcome::Fail, "NOTRUN is not a pass");
        assert_eq!(v(&rep(0, &[], "")), CtsOutcome::Error, "no subtests is never a pass");
        assert_eq!(v(&rep(0, &[t(0)], "\"boom\"")), CtsOutcome::Fail, "uncaught errors fail");
        assert_eq!(v(&rep(0, &[t(0)], "\"boom\"").replace("\"uncaught\"", "\"allow_uncaught\":true,\"uncaught\"")), CtsOutcome::Fail,
            "an error the policy did not allow when it happened fails, whatever the final policy");
        assert_eq!(v(&rep(0, &[t(0)], "").replace("\"uncaught\"", "\"allowed_uncaught\":1,\"uncaught\"")), CtsOutcome::Pass);
        assert_eq!(v(&rep(1, &[t(0)], "")), CtsOutcome::Error);
        assert_eq!(v(&rep(2, &[t(0)], "")), CtsOutcome::Timeout);
        assert_eq!(v(&rep(0, &[t(4)], "")), CtsOutcome::Skip);
        assert_eq!(v("{"), CtsOutcome::Error);
        assert_eq!(verdict_from_report(&rep(0, &[t(0), t(1)], "")).subtests[1].status, "FAIL");
    }

    #[test]
    fn testharness_bridge_runs_pages_end_to_end() {
        let page = |body: &str| format!("{HEAD}<body><script>{body}</script>");
        let e = |p: &str, c: String| (p.to_owned(), c);
        let entries = [
            e("webaudio/pass.html", page("test(() => assert_equals(new OfflineAudioContext(1, 128, 8000).length, 128), 'length');\
                promise_test(async () => { const c = new OfflineAudioContext(1, 256, 8000); const s = new ConstantSourceNode(c, {offset: 0.5});\
                s.connect(c.destination); s.start(); const b = await c.startRendering(); assert_equals(b.getChannelData(0)[200], 0.5); }, 'render');")),
            e("webaudio/fail.html", page("test(() => assert_true(false, 'expected failure'), 'fails');")),
            e("webaudio/zero.html", page("setup({explicit_done: true}); setTimeout(done, 10);")),
            e("webaudio/uncaught.html", page("test(() => {}, 'ok'); throw new Error('top-level boom');")),
            e("webaudio/never.html", page("setup({explicit_done: true});")),
            e("webaudio/crashtests/wait.html", "<html class=test-wait><script>setTimeout(() => document.documentElement.classList.remove('test-wait'), 50)</script>".into()),
            e("webaudio/t.window.js", "test(() => assert_true(window.isSecureContext && typeof AudioContext === 'function'), 'secure audio');".into()),
            e("webaudio/allowed.html", page("setup({allow_uncaught_exception: true, explicit_done: true}); test(() => {}, 'ok');\
                setTimeout(() => { throw new Error('allowed'); }, 0); setTimeout(done, 20);")),
            e("webaudio/toggled.html", page("setup({allow_uncaught_exception: true}); setup({allow_uncaught_exception: false}); test(() => {}, 'ok');\
                throw new Error('counted');")),
            e("webaudio/psetup.html", page("promise_setup(async () => {}, {allow_uncaught_exception: true});\
                promise_test(async () => { setTimeout(() => { throw new Error('allowed in promise_setup'); }, 0); await new Promise(r => setTimeout(r, 20)); }, 'p');")),
            e("webaudio/parent.html", page("setup({explicit_done: true}); test(() => {}, 'parent'); const f = document.createElement('iframe');\
                f.src = 'child.html'; document.body.appendChild(f);")),
            e("webaudio/child.html", page("test(() => {}, 'child');")),
        ];
        let entries: Vec<(String, String)> = entries.into_iter().collect();
        let (pages, wrappers) = discover_from(&entries);
        let mut files = wrappers;
        for (p, c) in &entries {
            files.insert(p.clone(), (c.clone().into_bytes(), content_type(p).to_owned()));
        }
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_secs(15), idle_grace: Duration::from_millis(200), ..Default::default() };
        // A crash test whose document is missing shows the runtime's load-error page: no pass.
        let mut pages = pages;
        pages.push(WptPage { path: "webaudio/crashtests/missing.html".into(), kind: WptPageKind::Crashtest, variants: Vec::new() });
        pages.sort_by(|a, b| a.path.cmp(&b.path));
        let report = run_pages(&pages, None, files, &CtsOptions::default(), &config).unwrap();
        let got: Vec<(&str, CtsOutcome)> = report.results.iter().map(|r| (r.id.as_str(), r.outcome)).collect();
        assert_eq!(got, [
            ("webaudio/allowed.html", CtsOutcome::Pass),
            ("webaudio/child.html", CtsOutcome::Pass),
            ("webaudio/crashtests/missing.html", CtsOutcome::Error),
            ("webaudio/crashtests/wait.html", CtsOutcome::Pass),
            ("webaudio/fail.html", CtsOutcome::Fail),
            ("webaudio/never.html", CtsOutcome::Timeout),
            ("webaudio/parent.html", CtsOutcome::Timeout),
            ("webaudio/pass.html", CtsOutcome::Pass),
            ("webaudio/psetup.html", CtsOutcome::Pass),
            ("webaudio/t.window.html", CtsOutcome::Pass),
            ("webaudio/toggled.html", CtsOutcome::Fail),
            ("webaudio/uncaught.html", CtsOutcome::Fail),
            ("webaudio/zero.html", CtsOutcome::Error),
        ], "a frame's report never finishes its parent, and the uncaught policy is the one in force at each error: {report:#?}");
        let by_id = |id: &str| report.results.iter().find(|r| r.id == id).unwrap();
        let pass = by_id("webaudio/pass.html");
        assert_eq!(pass.subtests.iter().map(|t| t.status.as_str()).collect::<Vec<_>>(), ["PASS", "PASS"], "{pass:?}");
        assert!(by_id("webaudio/fail.html").detail.contains("expected failure"));
        assert!(by_id("webaudio/uncaught.html").detail.contains("top-level boom"));
        assert!(by_id("webaudio/crashtests/missing.html").detail.contains("load-error"), "{}", by_id("webaudio/crashtests/missing.html").detail);
    }

    #[test]
    fn alt_host_templates_name_a_second_origin() {
        let mut files = VirtualFiles::new();
        files.insert("webaudio/x.sub.html".into(), (b"<p>{{hosts[alt][]}} {{domains[www1]}} {{hosts[][]}} {{location[host]}}".to_vec(), content_type("x.html").into()));
        let server = crate::cts_web_server::CtsServer::start(serve_config(None, files)).unwrap();
        let port = server.port();
        let body = String::from_utf8(server.resolve("webaudio/x.sub.html").unwrap().0).unwrap();
        assert_eq!(body, format!("<p>127.0.0.1 127.0.0.1 localhost localhost:{port}"));
        assert_eq!(server.alt_origin(), format!("http://127.0.0.1:{port}"));
    }
}

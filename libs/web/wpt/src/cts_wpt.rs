#![forbid(unsafe_code)]

//! `cts-web --suite wpt --subdir <dir>`: any directory of an official WPT checkout, headless
//! (`--suite webaudio` is the same runner on `webaudio/`).
//!
//! The WPT checkout uses web-platform.test and its alternate site over a loopback-only
//! transport. Secure pages use the same HTTPS origin as the templates. `testharness.js` is the
//! checkout's own (the built-in compatible one when it has none); `testharnessreport.js` is
//! replaced by [`REPORT_JS`], which (in the top-level document only) turns off the harness's DOM
//! output, records uncaught errors under the `allow_uncaught_exception` policy in force when each
//! happened, and posts the completion with the document's `href` as JSON on the console: the
//! last part behind [`REPORT_PREFIX`], any parts before it behind [`REPORT_PART_PREFIX`].
//! Script tests run in generated window or dedicated worker wrappers. `testdriver-vendor.js` is replaced too: clicks, keys and
//! `test_driver.Actions` sequences reach the page as input (pointer, wheel and key; a touch pointer
//! arrives as a mouse).
//!
//! Discovery follows the WPT file names: `*.html` (and `*.xhtml`, `*.xht`) pages that load `testharness.js`,
//! `*.window.js`, `*.worker.js`, `*.any.js` and crash tests. Manual, visual and reference pages, reftests and
//! everything under `resources/`, `support/` and `tools/` are not testharness tests and are left
//! out. For `*.any.js` this runner selects one global, preferring a window, then a classic
//! dedicated worker. A script without either global, or an `*.https.*` test outside a secure-context
//! directory ([`SECURE_DIRS`]) without `--include-https`, is listed as skipped with the reason.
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
/// A part of a report too large for one console line (a session cuts those past 1 MiB).
pub const REPORT_PART_PREFIX: &str = "__CTS_WPT_PART__:";

/// Served as `/resources/testharnessreport.js`.
/// A frame's harness reports nothing: only the top-level document can finish a case.
pub const REPORT_JS: &str = r#"(function () {
  if (self.parent !== self) return;
  // The test's own address: `pushState` and fragment navigations change `location` later.
  var HREF = String(location.href);
  var P = "__CTS_WPT_REPORT__:", PART = "__CTS_WPT_PART__:", LINE = 262144, uncaught = [], allowed = 0, allowUncaught = false, sent = false;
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
    var out = { href: HREF, status: status.status, message: status.message == null ? null : String(status.message),
                allow_uncaught: allowUncaught, allowed_uncaught: allowed, uncaught: uncaught, tests: [] };
    for (var i = 0; i < tests.length; i++) {
      var t = tests[i];
      out.tests.push({ name: String(t.name), status: t.status, message: t.message == null ? null : String(t.message) });
    }
    var json = JSON.stringify(out), at = 0;
    while (json.length - at > LINE) {
      // Not between the halves of a surrogate pair.
      var end = at + LINE, last = json.charCodeAt(end - 1);
      if (last >= 0xd800 && last < 0xdc00) end--;
      console.log(PART + json.slice(at, end));
      at = end;
    }
    console.log(P + json.slice(at));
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
    /// Why this runner does not run it.
    pub skip: Option<String>,
}

/// Which parts of a checkout one `--suite wpt` run takes.
#[derive(Clone, Debug, Default)]
pub struct WptSelection {
    /// Directories under the checkout root (`dom`, `html/semantics`); empty: the first directory
    /// [`CtsOptions::query`] names.
    pub subdirs: Vec<String>,
    /// Run `*.https.*` tests on the virtual HTTPS origin in every directory.
    pub include_https: bool,
}

/// Directories that exercise secure contexts or transitions between origins by default.
pub const SECURE_DIRS: &[&str] = &[
    "WebCryptoAPI", "clipboard-apis", "cookies", "html/browsers", "mediacapture-streams",
    "permissions", "service-workers", "webaudio", "webcodecs", "webgpu", "xhr",
];

const SKIP_DIRS: &[&str] = &["resources", "support", "tools", "META"];

fn is_crash_path(path: &str) -> bool {
    path.split('/').any(|p| p == "crashtests") || path.rsplit('/').next().is_some_and(|n| n.contains("-crash."))
}

/// Every `<tag …` start tag of `html` (`tag` in lower case), as written, without the `>`.
fn start_tags<'a>(html: &'a str, tag: &str) -> Vec<&'a str> {
    let lower = html.to_ascii_lowercase();
    let open = format!("<{tag}");
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = lower[from..].find(&open).map(|i| i + from) {
        let end = lower[at..].find('>').map_or(lower.len(), |i| at + i);
        out.push(&html[at..end]);
        from = end;
    }
    out
}

/// The `content` of every `<meta name=variant content=…>` in `html` (empty: the bare URL).
fn meta_variants(html: &str) -> Vec<String> {
    start_tags(html, "meta").into_iter()
        .filter(|tag| attr(tag, "name").is_some_and(|n| n.eq_ignore_ascii_case("variant")))
        .filter_map(|tag| attr(tag, "content"))
        .filter(|v| v.is_empty() || v.starts_with(['?', '#']))
        .collect()
}

/// Whether `html` is a reftest: it has a `<link rel=match>` or `<link rel=mismatch>`.
fn is_reftest(html: &str) -> bool {
    start_tags(html, "link").into_iter()
        .any(|tag| attr(tag, "rel").is_some_and(|r| r.eq_ignore_ascii_case("match") || r.eq_ignore_ascii_case("mismatch")))
}

/// Whether the file name marks a page a person judges, or a reftest's reference.
fn is_manual_or_reference(name: &str) -> bool {
    name.contains("-manual.") || name.contains("-visual.") || name.split('.').next().is_some_and(|stem| stem.ends_with("-ref"))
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

/// The `// META: key=value` lines at the head of a script test.
fn meta_lines(source: &str) -> impl Iterator<Item = (&str, &str)> {
    source.trim_start_matches('\u{feff}').lines().map(str::trim).take_while(|l| l.is_empty() || l.starts_with("//")).filter_map(|line| {
        let (key, value) = line.trim_start_matches('/').trim().strip_prefix("META:")?.trim().split_once('=')?;
        Some((key.trim(), value.trim()))
    })
}

enum ScriptGlobal {
    Window,
    DedicatedWorker,
    Unsupported(String),
}

fn any_global(source: &str) -> ScriptGlobal {
    let Some((_, globals)) = meta_lines(source).filter(|(k, _)| *k == "global").last() else { return ScriptGlobal::Window };
    let items: Vec<_> = globals.split(',').map(str::trim).filter(|g| !g.is_empty()).collect();
    if !items.contains(&"!window") && (items.contains(&"window") || items.iter().all(|g| g.starts_with('!'))) {
        ScriptGlobal::Window
    } else if items.contains(&"dedicatedworker") || items.contains(&"worker") {
        ScriptGlobal::DedicatedWorker
    } else {
        ScriptGlobal::Unsupported(format!("no supported global (META: global={globals})"))
    }
}

/// Generate the page that owns the report. A standalone worker imports its own harness,
/// whereas an any-script needs a separate worker entry point to load its dependencies.
pub fn script_wrapper(js_path: &str, source: &str) -> (String, Vec<String>) {
    let (mut title, mut scripts, mut variants, mut long) = (None, Vec::new(), Vec::new(), false);
    for (key, value) in meta_lines(source) {
        match key {
            "title" => title = Some(value.to_owned()),
            "script" => scripts.push(value.to_owned()),
            "timeout" => long = value == "long",
            "variant" => variants.push(value.to_owned()),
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
    let worker = name.ends_with(".worker.js");
    if !worker {
        html.push_str("<script>self.GLOBAL = { isWindow: function () { return true; }, isWorker: function () { return false; }, isShadowRealm: function () { return false; } };</script>\n");
    }
    html.push_str("<script src=\"/resources/testharness.js\"></script>\n<script src=\"/resources/testharnessreport.js\"></script>\n");
    if worker {
        let url = crate::json_str(name).replace('<', "\\u003c");
        html.push_str(&format!("<div id=log></div><script>fetch_tests_from_worker(new Worker({url} + location.search));</script>\n"));
    } else {
        for s in &scripts {
            html.push_str(&format!("<script src=\"{}\"></script>\n", esc(s)));
        }
        html.push_str(&format!("<div id=log></div>\n<script src=\"{}\"></script>\n", esc(name)));
    }
    (html, variants)
}

fn any_worker(name: &str, source: &str) -> Vec<u8> {
    let mut js = String::from("self.GLOBAL = { isWindow: () => false, isWorker: () => true, isShadowRealm: () => false };\n\
        importScripts('/resources/testharness.js');\n");
    for (key, value) in meta_lines(source) {
        match key {
            "script" => js.push_str(&format!("importScripts({});\n", crate::json_str(value))),
            "title" => js.push_str(&format!("self.META_TITLE = {};\n", crate::json_str(value))),
            _ => {}
        }
    }
    js.push_str(&format!("importScripts({});\ndone();\n", crate::json_str(name)));
    js.into_bytes()
}

/// The test pages among `(path, contents)` entries of a checkout (paths under the served root),
/// and the wrappers to serve for its script tests. Helper pages (no `testharness.js`, not a
/// crash test), manual and reference pages, reftests and everything under `resources/`,
/// `support/` and `tools/` are left out.
pub fn discover_from(entries: &[(String, String)], include_https: bool) -> (Vec<WptPage>, VirtualFiles) {
    let mut pages = Vec::new();
    let mut wrappers = VirtualFiles::new();
    for (path, contents) in entries {
        if path.split('/').any(|p| SKIP_DIRS.contains(&p) || p.starts_with('.')) {
            continue;
        }
        let name = path.rsplit('/').next().unwrap_or(path);
        if is_manual_or_reference(name) {
            continue;
        }
        let secure = include_https || SECURE_DIRS.iter().any(|dir| Path::new(path).starts_with(dir));
        let https = (!secure && name.contains(".https.")).then(|| "an .https test: pass --include-https".to_owned());
        if name.ends_with(".html") || name.ends_with(".htm") || name.ends_with(".xhtml") || name.ends_with(".xht") {
            let kind = if is_crash_path(path) {
                WptPageKind::Crashtest
            } else if contents.contains("/resources/testharness.js") && !is_reftest(contents) {
                WptPageKind::Testharness
            } else {
                continue;
            };
            pages.push(WptPage { path: path.clone(), kind, variants: meta_variants(contents), skip: https });
        } else if name.ends_with(".window.js") || name.ends_with(".worker.js") || name.ends_with(".any.js") {
            let mut entry = path.clone();
            let mut skip = https;
            if name.ends_with(".any.js") {
                match any_global(contents) {
                    ScriptGlobal::Window => {}
                    ScriptGlobal::DedicatedWorker => {
                        entry = format!("{}.worker.js", path.trim_end_matches(".js"));
                        wrappers.insert(entry.clone(), (any_worker(name, contents), content_type(&entry).to_owned()));
                    }
                    ScriptGlobal::Unsupported(reason) => skip = Some(reason),
                }
            }
            let page = format!("{}.html", entry.trim_end_matches(".js"));
            let (html, variants) = script_wrapper(&entry, contents);
            wrappers.insert(page.clone(), (html.into_bytes(), content_type(&page).to_owned()));
            pages.push(WptPage { path: page, kind: WptPageKind::Testharness, variants, skip });
        }
    }
    pages.sort_by(|a, b| a.path.cmp(&b.path));
    (pages, wrappers)
}

/// Every `.html`, `.htm`, `.xhtml`, `.xht` and `.js` file under `<root>/<subdir>`, as `(path, contents)`.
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
            } else if ty.is_file() && [".html", ".htm", ".xhtml", ".xht", ".js"].iter().any(|x| name.ends_with(x)) {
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

/// The server for a WPT checkout at `root` (or only `files`): the report and `testdriver` hooks,
/// and the built-in `testharness.js` and `html/resources/common.js` when the checkout has none.
pub fn serve_config(root: Option<PathBuf>, mut files: VirtualFiles) -> CtsServeConfig {
    let root = root.map(|r| r.canonicalize().unwrap_or(r));
    let js = |s: &str| (s.as_bytes().to_vec(), content_type("x.js").to_owned());
    files.insert("resources/testharnessreport.js".into(), js(REPORT_JS));
    // The checkout's own vendor file only refuses every action.
    files.insert("resources/testdriver-vendor.js".into(), js(crate::testdriver::VENDOR));
    let on_disk = |p: &str| root.as_ref().is_some_and(|r| confined_file(r, p).is_some());
    if !on_disk("resources/testharness.js") {
        if let Some((shim, _)) = crate::shims::fast("resources/testharness.js") {
            files.insert("resources/testharness.js".into(), js(shim));
        }
    }
    if !on_disk("html/resources/common.js") {
        if let Some((shim, _)) = crate::shims::missing_fallback("html/resources/common.js") {
            files.insert("html/resources/common.js".into(), js(shim));
        }
    }
    use crate::shims::{WEBIDL_BUNDLE, WEBIDL_PARSER};
    if !files.contains_key(WEBIDL_PARSER) && !on_disk(WEBIDL_PARSER) {
        let bundle = files.get(WEBIDL_BUNDLE).map(|(bytes, _)| bytes.clone())
            .or_else(|| root.as_ref().and_then(|r| read_confined(r, WEBIDL_BUNDLE)));
        if let Some(bytes) = bundle {
            files.insert(WEBIDL_PARSER.into(), (bytes, content_type("x.js").to_owned()));
        }
    }
    CtsServeConfig { root, files, html_prelude: None, wptserve: true }
}

/// One case per page and variant.
pub fn cases(pages: &[WptPage]) -> Vec<CtsCase> {
    let mut out = Vec::new();
    for p in pages {
        let variants: Vec<&str> = if p.variants.is_empty() { vec![""] } else { p.variants.iter().map(String::as_str).collect() };
        for v in variants {
            let id = format!("{}{v}", p.path);
            out.push(CtsCase { dir: dir_of(&p.path), url_path: id.clone(), id, skip: p.skip.clone() });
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
    s.clear_cookies();
    s.navigate(&case.url_path);
    if is_crash_path(case.id.split(['?', '#']).next().unwrap_or("")) {
        return run_crashtest(s, case, deadline, idle_grace);
    }
    let (mut seen, mut parts, mut report) = (0, String::new(), None);
    let end = s.drive(deadline, idle_grace, &mut |s| s.scan_new(&mut seen, |line| {
        if let Some(part) = line.strip_prefix(REPORT_PART_PREFIX) {
            parts.push_str(part);
            return false;
        }
        let Some(last) = line.strip_prefix(REPORT_PREFIX) else { return false };
        let whole = std::mem::take(&mut parts) + last;
        let ours = report_href(&whole).is_some_and(|h| s.is_document(&h, &case.url_path));
        if ours {
            report = Some(whole);
        }
        ours
    }));
    if let Some(why) = s.crashed() {
        return CtsVerdict::new(CtsOutcome::Error, format!("page crashed: {why}"));
    }
    if let Some(why) = s.script_aborted() {
        return CtsVerdict::new(CtsOutcome::Error, format!("the runtime stopped a script: {why}"));
    }
    if end != DriveEnd::Done {
        return no_report(s, end, "completion report");
    }
    match report {
        Some(report) => verdict_from_report(&report),
        None => no_report(s, end, "completion report"),
    }
}

/// Runs `pages` on a server for `root` plus `files` and scores them as `suite`.
pub fn run_pages(suite: &str, pages: &[WptPage], root: Option<PathBuf>, files: VirtualFiles, opts: &CtsOptions, config: &CtsRunConfig) -> Result<CtsReport, String> {
    let selected = opts.select(cases(pages));
    let grace = config.idle_grace;
    run_suite(suite, &selected, serve_config(root, files), config, &|s, case, deadline| run_case(s, case, deadline, grace))
}

/// `subdir` without a trailing `/`, when it is a plain relative path: no `..`, `.`, hidden or
/// empty component, not absolute.
pub fn safe_subdir(subdir: &str) -> Result<String, String> {
    let dir = subdir.trim().trim_end_matches('/');
    let plain = !dir.contains(['\\', '\0']) && dir.split('/').all(|p| !p.is_empty() && !p.starts_with('.'));
    plain.then(|| dir.to_owned()).ok_or_else(|| format!("--subdir {subdir:?} is not a plain relative path under the root"))
}

/// The directories a `--suite wpt` run walks: the `--subdir`s, else the top-level directory the
/// query names. Never the whole checkout.
pub fn selected_subdirs(sel: &WptSelection, opts: &CtsOptions) -> Result<Vec<String>, String> {
    let mut out = sel.subdirs.iter().map(|d| safe_subdir(d)).collect::<Result<Vec<_>, _>>()?;
    if out.is_empty() {
        let top = opts.query.as_deref().and_then(|q| q.trim_start_matches('/').split(['/', '?', '#']).next())
            .and_then(|top| safe_subdir(top).ok()).filter(|top| opts.root.join(top).is_dir());
        out.push(top.ok_or("wpt: name a --subdir, or a --query that starts with a top-level directory of the root")?);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn run_dirs(suite: &str, subdirs: &[String], include_https: bool, opts: &CtsOptions, config: &CtsRunConfig) -> Result<CtsReport, String> {
    let mut entries = Vec::new();
    for dir in subdirs {
        entries.extend(read_checkout(&opts.root, dir).map_err(|e| format!("cannot read {}/{dir}: {e}", opts.root.display()))?);
    }
    // Nested selections (`dom` and `dom/nodes`) name the same files once.
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries.dedup_by(|a, b| a.0 == b.0);
    let (pages, wrappers) = discover_from(&entries, include_https);
    run_pages(suite, &pages, Some(opts.root.clone()), wrappers, opts, config)
}

/// One directory of the checkout at `opts.root`, scored as a suite of its name (`--suite webaudio`).
pub fn run_subdir(subdir: &str, opts: &CtsOptions, config: &CtsRunConfig) -> Result<CtsReport, String> {
    let dir = safe_subdir(subdir)?;
    run_dirs(&dir, std::slice::from_ref(&dir), false, opts, config)
}

/// `--suite wpt --root <wpt checkout> --subdir <dir>…`.
pub fn run(sel: &WptSelection, opts: &CtsOptions, config: &CtsRunConfig) -> Result<CtsReport, String> {
    run_dirs("wpt", &selected_subdirs(sel, opts)?, sel.include_https, opts, config)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::Duration;

    /// A synthetic checkout on disk, removed when dropped. It has no `testharness.js` unless given
    /// one, so pages get the built-in one.
    pub(crate) struct TempTree(PathBuf);

    impl TempTree {
        pub(crate) fn new(name: &str, files: &[(&str, &str)]) -> Self {
            let root = std::env::temp_dir().join(format!("cts-wpt-{}-{name}", std::process::id()));
            for (path, contents) in files {
                let full = root.join(path);
                std::fs::create_dir_all(full.parent().unwrap()).unwrap();
                std::fs::write(full, contents).unwrap();
            }
            Self(root)
        }

        pub(crate) fn options(&self) -> CtsOptions {
            CtsOptions { root: self.0.clone(), ..Default::default() }
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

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
        let (pages, wrappers) = discover_from(&entries, false);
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
    fn discovery_follows_wpt_names_globals_and_https() {
        let e = |p: &str, c: &str| (p.to_owned(), c.to_owned());
        let linked = |rel: &str| format!("{HEAD}<link rel={rel} href=a-ref.html>");
        let entries = [
            e("WebIDL/a.html", HEAD),
            e("WebIDL/a-manual.html", HEAD),
            e("WebIDL/a-manual.https.html", HEAD),
            e("WebIDL/a-visual.html", HEAD),
            e("WebIDL/a-ref.html", HEAD),
            e("WebIDL/match.html", &linked("match")),
            e("WebIDL/mismatch.html", &linked("\"mismatch\"")),
            e("WebIDL/sheet.html", &linked("stylesheet")),
            e("WebIDL/s.https.html", HEAD),
            e("WebIDL/v.html", &format!("{HEAD}<meta name=variant content=\"\"><meta name=variant content=?b>")),
            e("WebIDL/w.window.js", "// META: global=worker\n"),
            e("WebIDL/any.any.js", "// META: script=/resources/WebIDLParser.js\n// META: variant=?1\n// META: variant=?2\n"),
            e("WebIDL/both.any.js", "// META: global=window,worker\n"),
            e("WebIDL/not.any.js", "// META: global=!window\n"),
            e("WebIDL/worker.any.js", "// META: global=dedicatedworker,serviceworker\n// META: script=util.js\n// META: variant=?v\n"),
            e("WebIDL/x.worker.js", ""),
            e("WebIDL/support/h.html", HEAD),
            e("WebCryptoAPI/k.https.any.js", ""),
            e("html/browsers/origin/origin-keyed-agent-clusters/a.sub.https.html", HEAD),
            e("permissions/a.https.window.js", ""),
        ];
        let (pages, wrappers) = discover_from(&entries, false);
        let got: Vec<(&str, usize, bool)> = pages.iter().map(|p| (p.path.as_str(), p.variants.len(), p.skip.is_some())).collect();
        assert_eq!(got, [
            ("WebCryptoAPI/k.https.any.html", 0, false),
            ("WebIDL/a.html", 0, false),
            ("WebIDL/any.any.html", 2, false),
            ("WebIDL/both.any.html", 0, false),
            ("WebIDL/not.any.html", 0, true),
            ("WebIDL/s.https.html", 0, true),
            ("WebIDL/sheet.html", 0, false),
            ("WebIDL/v.html", 2, false),
            ("WebIDL/w.window.html", 0, false),
            ("WebIDL/worker.any.worker.html", 1, false),
            ("WebIDL/x.worker.html", 0, false),
            ("html/browsers/origin/origin-keyed-agent-clusters/a.sub.https.html", 0, false),
            ("permissions/a.https.window.html", 0, false),
        ]);
        let wrapper = String::from_utf8(wrappers["WebIDL/any.any.html"].0.clone()).unwrap();
        assert!(wrapper.contains("<script src=\"/resources/WebIDLParser.js\">"), "{wrapper}");
        let entry = std::str::from_utf8(&wrappers["WebIDL/worker.any.worker.js"].0).unwrap();
        assert!(entry.contains(r#"importScripts("util.js");"#));
        assert!(entry.ends_with("importScripts(\"worker.any.js\");\ndone();\n"));
        let page = std::str::from_utf8(&wrappers["WebIDL/x.worker.html"].0).unwrap();
        assert!(page.contains(r#"fetch_tests_from_worker(new Worker("x.worker.js" + location.search))"#));
        assert!(!wrappers.contains_key("WebIDL/x.worker.js"));
        let (https, _) = discover_from(&entries, true);
        assert!(https.iter().all(|p| p.path != "WebIDL/s.https.html" || p.skip.is_none()));
    }

    #[test]
    fn selection_needs_a_directory_inside_the_root() {
        let tree = TempTree::new("select", &[("dom/nodes/a.html", HEAD), ("streams/b.html", HEAD)]);
        let sel = |dirs: &[&str]| WptSelection { subdirs: dirs.iter().map(|d| (*d).to_owned()).collect(), include_https: false };
        let pick = |dirs: &[&str], query: Option<&str>| selected_subdirs(&sel(dirs), &CtsOptions { query: query.map(str::to_owned), ..tree.options() });
        assert_eq!(pick(&["streams/", "dom/nodes", "streams"], None).unwrap(), ["dom/nodes", "streams"]);
        assert_eq!(pick(&[], Some("/dom/nodes/a")).unwrap(), ["dom"]);
        for bad in ["..", "dom/../..", "../dom", "/etc", "./dom", "dom//nodes", "", ".git", "dom\\nodes"] {
            assert!(pick(&[bad], None).is_err(), "{bad:?} is refused");
        }
        for query in [None, Some("do"), Some("../x"), Some("")] {
            assert!(pick(&[], query).is_err(), "{query:?} names no directory: the whole checkout never runs");
        }
        let missing = run(&sel(&["nothing"]), &tree.options(), &CtsRunConfig::default());
        assert!(missing.unwrap_err().contains("cannot read"));
    }

    #[test]
    fn wpt_suite_scores_pages_subtests_and_clusters() {
        let script = |body: &str| format!("{HEAD}<body><script>{body}</script>");
        let idl = "// META: script=/resources/WebIDLParser.js\n// META: script=/resources/idlharness.js\n\
            test(() => assert_true(idlMissing('Alpha'), 'own property \"Alpha\"'), 'Alpha');\n\
            test(() => assert_true(idlMissing('Beta'), 'own property \"Beta\"'), 'Beta');\n\
            test(() => assert_equals(typeof WebIDL2, 'object'), 'parser');";
        let two = script("test(() => assert_true(false, 'own property \"Gamma\"'), 'Gamma'); test(() => {}, 'ok');");
        let pass = script("test(() => {}, 'ok');");
        let tree = TempTree::new("score", &[
            ("resources/idlharness.js", "self.idlMissing = () => false;"),
            ("resources/webidl2/lib/webidl2.js", "self.WebIDL2 = {};"),
            ("WebIDL/idl.any.js", idl),
            ("WebIDL/two.html", &two),
            ("WebIDL/crashtests/ok.html", "<p>"),
            ("WebIDL/w.any.js", "// META: global=sharedworker\n"),
            ("dom/pass.sub.html", &format!("{pass}<script>test(() => assert_equals('{{{{ports[http][0]}}}}', location.port), 'port');</script>")),
            ("other/never.html", &pass),
        ]);
        let sel = WptSelection { subdirs: vec!["WebIDL".into(), "dom".into()], include_https: false };
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_secs(15), idle_grace: Duration::from_millis(200), ..Default::default() };
        let report = run(&sel, &tree.options(), &config).unwrap();
        let got: Vec<(&str, CtsOutcome)> = report.results.iter().map(|r| (r.id.as_str(), r.outcome)).collect();
        assert_eq!(got, [
            ("WebIDL/crashtests/ok.html", CtsOutcome::Pass),
            ("WebIDL/idl.any.html", CtsOutcome::Fail),
            ("WebIDL/two.html", CtsOutcome::Fail),
            ("WebIDL/w.any.html", CtsOutcome::Skip),
            ("dom/pass.sub.html", CtsOutcome::Pass),
        ], "{report:#?}");
        let clusters = report.subtest_clusters(5);
        assert_eq!((clusters.len(), clusters[0].count), (1, 3), "one cause across two pages is one cluster: {clusters:?}");
        assert_eq!(clusters[0].examples, ["WebIDL/idl.any.html", "WebIDL/two.html"]);
        let text = report.wpt_summary_text(&["WebIDL".into(), "dom".into()], 5);
        for needle in ["5 pages: 2 passed (50.0% of run), 2 failed", "subtests: 4/7 passed", "Top 1 failing-subtest clusters", "WebIDL/crashtests"] {
            assert!(text.contains(needle), "scoreboard lacks {needle}: {text}");
        }
        let json = parse_json(&report.to_json()).expect("valid JSON");
        let num = |key: &str| json.get(key).and_then(Json::as_f64);
        assert_eq!((num("subtests_total"), num("subtests_passed"), num("skipped")), (Some(7.0), Some(4.0), Some(1.0)));
        assert_eq!(json.get("subtest_clusters").and_then(Json::as_arr).map(Vec::len), Some(1));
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
    fn a_report_past_one_console_line_arrives_whole_with_dom_output_off() {
        assert!(REPORT_JS.contains("realSetup({ output: false })"), "no results table: thousands of rows outlast the watchdog");
        // 1.2 million UTF-16 units, mostly surrogate pairs, so parts would split one if they could.
        let page = format!("{HEAD}<meta charset=utf-8><script>for (let i = 0; i < 40; i++) test(() => {{}}, i + 'x'.repeat(i % 2) + '\\u{{1F600}}'.repeat(15000));</script>");
        let entries = vec![("webaudio/big.html".to_owned(), page.clone())];
        let (pages, mut files) = discover_from(&entries, false);
        files.insert("webaudio/big.html".into(), (page.into_bytes(), content_type("big.html").to_owned()));
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_secs(15), ..Default::default() };
        let report = run_pages("webaudio", &pages, None, files, &CtsOptions::default(), &config).unwrap();
        let result = &report.results[0];
        assert_eq!((result.outcome, result.subtests.len()), (CtsOutcome::Pass, 40), "{}", result.detail);
        assert!(result.subtests.iter().all(|t| !t.name.contains('\u{fffd}') && t.name.ends_with('\u{1F600}')));
    }

    #[test]
    fn testharness_bridge_runs_pages_end_to_end() {
        let page = |body: &str| format!("{HEAD}<body><script>{body}</script>");
        let e = |p: &str, c: String| (p.to_owned(), c);
        let entries = [
            e("webaudio/pass.html", page("test(() => assert_equals(new OfflineAudioContext(1, 128, 8000).length, 128), 'length');\
                promise_test(async () => { const c = new OfflineAudioContext(1, 256, 8000); const s = new ConstantSourceNode(c, {offset: 0.5});\
                s.connect(c.destination); s.start(); const b = await c.startRendering(); assert_equals(b.getChannelData(0)[200], 0.5); }, 'render');\
                promise_test(async t => assert_equals(t.properties.format, 'woff'), 'properties', {format: 'woff'});")),
            // A self-closed element is empty only when the XML parser read the top-level page.
            e("webaudio/empty.xht", format!("<html xmlns=\"http://www.w3.org/1999/xhtml\"><head>{}</head><body><div id=\"d\"/><p/>\
                <script>test(() => assert_equals(document.getElementById('d').childNodes.length, 0), 'empty');</script></body></html>",
                // XML wants the attribute values quoted.
                HEAD.trim_start_matches("<!doctype html>").replace("src=", "src='").replace(".js>", ".js'>"))),
            e("webaudio/fail.html", page("test(() => assert_true(false, 'expected failure'), 'fails');")),
            e("webaudio/zero.html", page("setup({explicit_done: true}); setTimeout(done, 10);")),
            e("webaudio/uncaught.html", page("test(() => {}, 'ok'); throw new Error('top-level boom');")),
            e("webaudio/never.html", page("setup({explicit_done: true});")),
            e("webaudio/crashtests/wait.html", "<html class=test-wait><script>setTimeout(() => document.documentElement.classList.remove('test-wait'), 50)</script>".into()),
            e("webaudio/t.window.js", "test(() => assert_true(!window.isSecureContext && typeof AudioContext === 'function'), 'plain http audio');".into()),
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
        let (pages, wrappers) = discover_from(&entries, false);
        let mut files = wrappers;
        for (p, c) in &entries {
            files.insert(p.clone(), (c.clone().into_bytes(), content_type(p).to_owned()));
        }
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_secs(15), idle_grace: Duration::from_millis(200), ..Default::default() };
        // A crash test whose document is missing shows the runtime's load-error page: no pass.
        let mut pages = pages;
        pages.push(WptPage { path: "webaudio/crashtests/missing.html".into(), kind: WptPageKind::Crashtest, variants: Vec::new(), skip: None });
        pages.sort_by(|a, b| a.path.cmp(&b.path));
        let report = run_pages("webaudio", &pages, None, files, &CtsOptions::default(), &config).unwrap();
        let got: Vec<(&str, CtsOutcome)> = report.results.iter().map(|r| (r.id.as_str(), r.outcome)).collect();
        assert_eq!(got, [
            ("webaudio/allowed.html", CtsOutcome::Pass),
            ("webaudio/child.html", CtsOutcome::Pass),
            ("webaudio/crashtests/missing.html", CtsOutcome::Error),
            ("webaudio/crashtests/wait.html", CtsOutcome::Pass),
            ("webaudio/empty.xht", CtsOutcome::Pass),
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
        assert_eq!(pass.subtests.iter().map(|t| t.status.as_str()).collect::<Vec<_>>(), ["PASS", "PASS", "PASS"], "{pass:?}");
        assert!(by_id("webaudio/fail.html").detail.contains("expected failure"));
        assert!(by_id("webaudio/uncaught.html").detail.contains("top-level boom"));
        assert!(by_id("webaudio/crashtests/missing.html").detail.contains("load-error"), "{}", by_id("webaudio/crashtests/missing.html").detail);
    }

    #[test]
    fn harness_hooks_and_stand_ins_serve_an_older_checkout() {
        let page = format!("{HEAD}{}", r#"<body style="height:2000px"><script>window.test_driver_internal = {};</script>
<script src=/resources/testdriver-vendor.js></script><script src=/html/resources/common.js></script><script>
promise_test(async () => {
  let cancelable = null;
  window.addEventListener("wheel", e => { cancelable = e.cancelable; }, {passive: true});
  await test_driver_internal.action_sequence([{type: "wheel", id: "w", actions: [{type: "scroll", x: 5, y: 5, deltaX: 0, deltaY: 40}]}]);
  assert_equals(cancelable, false);
}, "a wheel action reaches a passive listener");
promise_test(async () => {
  const response = await fetch("data.txt?pipe=gzip");
  assert_equals(await response.text(), "plain text");
}, "a gzip pipe is decoded");
testInIFrame("data.txt", context => {
  assert_equals(context.iframes[0].contentDocument.body.textContent, "plain text");
  assert_equals(newHTMLDocument().body.childNodes.length, 0);
  assert_true(isVoidElement("br") && newXHTMLDocument().body !== null);
}, "common.js helpers");
</script>"#);
        let tree = TempTree::new("hooks", &[
            ("resources/testdriver-vendor.js", "throw new Error('the stub of the checkout');"),
            ("dom/hooks.html", &page),
            ("dom/data.txt", "plain text"),
        ]);
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_secs(15), ..Default::default() };
        let sel = WptSelection { subdirs: vec!["dom".into()], include_https: false };
        let report = run(&sel, &tree.options(), &config).unwrap();
        let result = &report.results[0];
        assert_eq!((result.outcome, result.subtests.len()), (CtsOutcome::Pass, 3), "{result:#?}");
    }

    #[test]
    fn secure_window_uses_testdriver_activation_for_clipboard_access() {
        let page = format!("{HEAD}{}", r#"<body><button id=target style="position:absolute;left:0;top:0">Go</button>
<script>window.test_driver_internal = {};</script>
<script src=/resources/testdriver-vendor.js></script><script>
promise_test(async t => {
  assert_equals(location.protocol, "https:");
  assert_true(isSecureContext);
  const driver = test_driver_internal;
  await driver.set_permission({descriptor: {name: "clipboard-read"}, state: "granted"});
  await promise_rejects_dom(t, "NotAllowedError", navigator.clipboard.writeText("before"));
  await driver.click(document.getElementById("target"), {x: 5, y: 5});
  await navigator.clipboard.writeText("after");
  assert_equals(await navigator.clipboard.readText(), "after");
}, "clipboard needs a trusted gesture");
</script>"#);
        let tree = TempTree::new("clipboard", &[("clipboard-apis/input.https.html", &page)]);
        let report = run_subdir("clipboard-apis", &tree.options(), &CtsRunConfig::default()).unwrap();
        assert_eq!(report.passed, 1, "{report:#?}");
    }

    #[test]
    fn xhtml_pages_encoding_labels_and_filter_realms() {
        let xhtml = r##"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE html PUBLIC "-//W3C//DTD XHTML 1.0 Strict//EN" "x.dtd" [
<!ENTITY tree "<span id='inner'>unknown.</span>">
]>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:x="urn:x">
<head><script src="/resources/testharness.js"></script><script src="/resources/testharnessreport.js"></script></head>
<body onload="window.loaded = true"><div id="log"/><style>#p { color: rgb(1, 2, 3) }</style><p id="p">is &tree;&nbsp;&amp;</p><x:y id="y"/>
<script src="late.js"/>
<script id="early"><![CDATA[
const records = [];
const observer = new MutationObserver(list => records.push(...list));
observer.observe(document, {childList: true, subtree: true});
assert_equals(document.getElementById("after"), null, "not parsed yet");
function framed() { window.framed = true; }
]]></script><p id="after"><b/></p><iframe src="empty.html" onload="framed()"/>
<div id="gone"><script>document.getElementById("gone").remove();</script><i/></div>
<script><![CDATA[
records.push(...observer.takeRecords());
observer.disconnect();
test(() => {
  assert_array_equals(records.slice(0, 3).map(r => r.addedNodes[0].nodeName), ["p", "b", "iframe"]);
  assert_equals(document.querySelector("i"), null);
}, "parser insertions are observed one at a time");
test(() => {
  assert_equals(document.contentType, "application/xhtml+xml");
  assert_equals(document.body.localName, "body");
  assert_equals(document.getElementById("p").firstElementChild.id, "inner");
  assert_equals(document.getElementById("p").textContent, "is unknown.\u00a0&");
  const y = document.getElementById("y");
  assert_array_equals([y.prefix, y.namespaceURI, y.tagName], ["x", "urn:x", "x:y"]);
  assert_equals(document.createElement("DIV").tagName, "DIV");
  assert_true(window.late, "an external script runs before the next one");
  assert_equals(document.readyState, "loading");
  assert_throws_dom("InvalidStateError", () => document.write("x"));
}, "parsed as XML");
async_test(t => addEventListener("load", t.step_func_done(() => {
  assert_true(window.loaded, "body onload");
  assert_true(window.framed, "iframe onload");
  assert_equals(getComputedStyle(document.getElementById("p")).color, "rgb(1, 2, 3)");
})), "load");
]]></script></body></html>"##;
        let labels = r#"<!doctype html><meta charset=utf-8><script src="/resources/testharness.js"></script><script src="/resources/testharnessreport.js"></script><body><script>
for (const [label, name] of [["utf-16be", "UTF-8"], ["l2", "ISO-8859-2"], ["iso_8859-3:1988", "ISO-8859-3"], ["x-user-defined", "windows-1252"], ["logical", "ISO-8859-8-I"]]) {
  promise_test(async () => {
    const frame = document.createElement("iframe");
    frame.src = "encoding.py?label=" + label;
    await new Promise(done => { frame.onload = done; document.body.appendChild(frame); });
    const d = frame.contentDocument;
    assert_array_equals([d.characterSet, d.charset, d.inputEncoding], [name, name, name]);
  }, label);
}
</script>"#;
        let realms = r#"<!doctype html><meta charset=utf-8><script src="/resources/testharness.js"></script><script src="/resources/testharnessreport.js"></script><body><iframe name=other src=empty.html></iframe><div id=root><div></div></div><script>
async_test(t => addEventListener("load", t.step_func_done(() => {
  const revoked = Proxy.revocable(() => {}, {});
  revoked.revoke();
  for (const acceptNode of [undefined, {}, revoked.proxy]) {
    const filter = new other.Object;
    filter.acceptNode = acceptNode;
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT, filter);
    assert_throws_js(other.TypeError, () => walker.firstChild());
  }
  assert_throws_js(TypeError, () => document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT, {}).firstChild());
  assert_equals(document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT, new other.Function("return 1")).firstChild(), root.firstChild);
})), "the filter's realm");
</script>"#;
        // The page's own markup and what it writes give processing instructions too.
        let instructions = r#"<!doctype html><meta charset=utf-8><script src="/resources/testharness.js"></script><script src="/resources/testharnessreport.js"></script><body><?own a="1"?><script>
document.write('<div id=w><?written b="2"?></div>');
</script><script>
test(() => {
  const own = document.body.firstChild;
  assert_array_equals([own.nodeType, own.target, own.getAttribute("a")], [7, "own", "1"]);
  const written = document.getElementById("w").firstChild;
  assert_array_equals([written.nodeType, written.target], [7, "written"]);
  const other = document.implementation.createHTMLDocument("");
  other.open();
  other.write('<p><?opened c?></p>');
  other.close();
  assert_equals(other.querySelector("p").firstChild.target, "opened");
}, "processing instructions from the page parsers");
</script>"#;
        let tree = TempTree::new("xhtml", &[
            ("dom/nodes/pi.html", instructions),
            ("dom/nodes/page.xhtml", xhtml),
            ("dom/nodes/late.js", "window.late = true;"),
            ("dom/nodes/labels.html", labels),
            ("dom/nodes/encoding.py", "def main(request, response): pass"),
            ("dom/nodes/realms.html", realms),
            ("dom/nodes/empty.html", "<!doctype html>"),
        ]);
        let config = CtsRunConfig { threads: 1, timeout: Duration::from_secs(15), ..Default::default() };
        let sel = WptSelection { subdirs: vec!["dom".into()], include_https: false };
        let report = run(&sel, &tree.options(), &config).unwrap();
        let got: Vec<_> = report.results.iter().map(|r| (r.id.as_str(), r.outcome, r.subtests.len())).collect();
        assert_eq!(got, [
            ("dom/nodes/labels.html", CtsOutcome::Pass, 5),
            ("dom/nodes/page.xhtml", CtsOutcome::Pass, 3),
            ("dom/nodes/pi.html", CtsOutcome::Pass, 1),
            ("dom/nodes/realms.html", CtsOutcome::Pass, 1),
        ], "{report:#?}");
    }

    #[test]
    fn alt_host_templates_name_a_second_origin() {
        let mut files = VirtualFiles::new();
        files.insert("webaudio/x.sub.html".into(), (b"<p>{{hosts[alt][]}} {{domains[www1]}} {{hosts[][]}} {{location[host]}}".to_vec(), content_type("x.html").into()));
        let server = crate::cts_web_server::CtsServer::start(serve_config(None, files)).unwrap();
        let port = server.port();
        let body = String::from_utf8(server.resolve("webaudio/x.sub.html").unwrap().0).unwrap();
        assert_eq!(body, format!("<p>127.0.0.1 www1.localhost localhost localhost:{port}"));
        assert_eq!(server.alt_origin(), format!("http://127.0.0.1:{port}"));
    }
}

//! Run with WPT_ROOT set to a local checkout. Optional arguments are suite
//! directories or individual files relative to WPT_ROOT. Output is TSV:
//! FILE path status detail / TEST path status name detail / SKIP path reason.
//! Set WPT_HARNESS=bridge to reproduce bridge results even with upstream resources.
//! WPT_JOBS controls the number of isolated document processes.
use makepad_web_dom::HtmlParser;
use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const SUITES: [&str; 4] = ["dom", "html/semantics/scripting-1", "xhr", "fetch"];
const HARNESS: &str = "/resources/testharness.js";
const WATCHDOG: Duration = Duration::from_secs(60);

fn clean(s: &str) -> String {
    s.replace(['\n', '\r', '\t'], " ")
}
fn meta<'a>(js: &'a str, key: &'a str) -> impl Iterator<Item = &'a str> {
    js.lines()
        .filter_map(|line| line.trim().strip_prefix("// META:")?.trim().split_once('='))
        .filter_map(move |(k, v)| (k.trim() == key).then(|| v.trim()))
}
fn script(url: &str) -> String {
    format!(
        "<script src=\"{}\"></script>",
        url.replace('&', "&amp;").replace('"', "&quot;")
    )
}
fn html(path: &str, source: &str) -> String {
    if !path.ends_with(".js") {
        return source.to_owned();
    }
    // Matches WPT's WindowHtmlHandler / AnyHtmlHandler boilerplate: `<div id=log></div>`
    // opens `<body>` before META scripts and the test script run so `document.body` is live.
    let mut html = format!(
        "<!doctype html><meta charset=utf-8>{}{}<div id=log></div>",
        script(HARNESS),
        script("/resources/testharnessreport.js"),
    );
    for url in meta(source, "script") {
        html.push_str(&script(url));
    }
    html.push_str(&script(&format!("/{path}")));
    html
}

fn discover(root: &Path, path: &str, cases: &mut Vec<(String, String)>) -> io::Result<()> {
    let full = root.join(path);
    if full.is_dir() {
        for entry in fs::read_dir(full)? {
            let item = entry?;
            let name = item.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || item.file_type()?.is_symlink() {
                continue;
            }
            discover(root, &format!("{path}/{name}"), cases)?;
        }
        return Ok(());
    }
    let js = path.ends_with(".window.js") || path.ends_with(".any.js");
    if !js && !path.ends_with(".html") && !path.ends_with(".htm") {
        return Ok(());
    }
    let skip = |reason| println!("SKIP\t{path}\t{reason}");
    if path.split('/').any(|p| {
        matches!(
            p,
            "resources" | "support" | "crashtests" | "reference" | "tentative-crashtests"
        )
    }) || ["-manual.", "-crash.", "-visual."]
        .iter()
        .any(|s| path.contains(s))
    {
        skip("support, manual, visual or crash file");
        return Ok(());
    }
    let source = fs::read(full)?;
    let source = String::from_utf8_lossy(&source);
    let mut variants = Vec::new();
    if js {
        if path.ends_with(".any.js")
            && meta(&source, "global").any(|s| !s.split(',').any(|s| s.trim() == "window"))
        {
            skip("no Window global");
            return Ok(());
        }
        variants.extend(meta(&source, "variant").map(str::to_string));
    } else {
        if !source.contains("testharness.js") {
            skip("no harness script");
            return Ok(());
        }
        let (dom, doc) = HtmlParser::parse_document(&source);
        let mut harness = false;
        for n in dom.descendants(doc) {
            let Some(el) = dom.element_data(n) else {
                continue;
            };
            if el.is_html("script") {
                harness |= dom
                    .get_attr(n, "src")
                    .is_some_and(|s| s == HARNESS || s.ends_with(HARNESS));
            } else if el.is_html("meta") && dom.get_attr(n, "name") == Some("variant") {
                if let Some(v) = dom.get_attr(n, "content") {
                    variants.push(v.to_string());
                }
            }
        }
        if !harness {
            skip("no harness script");
            return Ok(());
        }
    }
    if variants.is_empty() {
        variants.push(String::new());
    }
    cases.extend(variants.into_iter().map(|v| (path.to_owned(), v)));
    Ok(())
}

#[derive(Clone)]
struct Fixtures {
    root: PathBuf,
    issues: Arc<Mutex<BTreeSet<String>>>,
}
impl Fixtures {
    fn missing(&self, detail: String) -> Result<RawHttpResponse, NetError> {
        self.issues.lock().unwrap().insert(detail);
        Err(NetError::NoMockRoute)
    }
}
impl NetTransport for Fixtures {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let path = req.url.path();
        if req.url.host().map(|h| h.to_string()).as_deref() != Some("web-platform.test") {
            return self.missing(format!("unserved origin {}", req.url));
        }
        let file = self.root.join(path.trim_start_matches('/'));
        let ext = file.extension().and_then(|s| s.to_str()).unwrap_or("");
        let mime = match ext {
            "js" | "mjs" => "text/javascript",
            "html" | "htm" => "text/html",
            "css" => "text/css",
            "json" => "application/json",
            "xml" => "application/xml",
            "svg" => "image/svg+xml",
            "png" => "image/png",
            "jpg" => "image/jpeg",
            "gif" => "image/gif",
            "bmp" => "image/bmp",
            "txt" => "text/plain",
            _ => "application/octet-stream",
        };
        let body = if path == HARNESS {
            if file.is_file() && env::var_os("WPT_HARNESS").as_deref() != Some(std::ffi::OsStr::new("bridge")) {
                let mut source = fs::read(file)?;
                source.extend_from_slice(include_bytes!("official_reporter.js"));
                source
            } else {
                include_bytes!("harness.js").to_vec()
            }
        } else if path == "/resources/testharnessreport.js" {
            Vec::new() // Results go to the CLI.
        } else {
            if !matches!(req.method.as_str(), "GET" | "HEAD")
                || matches!(ext, "py" | "asis")
                || req.url.query().is_some_and(|q| q.contains("pipe="))
                || file.with_extension(format!("{ext}.headers")).exists()
            {
                return self.missing(format!("requires WPT server: {path}"));
            }
            let Ok(file) = file.canonicalize() else {
                return self.missing(format!("missing fixture: {path}"));
            };
            if !file.starts_with(&self.root)
                || !file.is_file()
                || path.split('/').any(|s| s.starts_with('.'))
            {
                return self.missing(format!("unserved fixture: {path}"));
            }
            let body = fs::read(file)?;
            if path.contains(".sub.") && body.windows(2).any(|s| s == b"{{") {
                return self.missing(format!("requires WPT substitution: {path}"));
            }
            body
        };
        let mut res = RawHttpResponse::new(
            200,
            if req.method == "HEAD" {
                Vec::new()
            } else {
                body
            },
        );
        res.headers.push(("Content-Type".into(), mime.into()));
        Ok(res)
    }
}

struct Row {
    name: String,
    status: String,
    detail: String,
}
#[derive(Default)]
struct Results {
    rows: BTreeMap<usize, Row>,
    errors: BTreeSet<String>,
    js_errors: BTreeSet<String>,
    ready: bool,
    explicit: bool,
    allow_errors: bool,
}
impl Results {
    fn accept(&mut self, events: Vec<RuntimeEvent>) {
        for event in events {
            let RuntimeEvent::Page(PageEvent::Console { level, message }) = event else {
                continue;
            };
            let Some(msg) = message.strip_prefix("WPT\t") else {
                if level >= 3 {
                    self.js_errors.insert(clean(&message));
                }
                continue;
            };
            let mut fields = msg.split('\t');
            let op = fields.next().unwrap();
            match op {
                "READY" => self.ready = true,
                "ALLOW_ERRORS" => self.allow_errors = true,
                "WAIT" => self.explicit = true,
                "DONE" => self.explicit = false,
                "HARNESS_ERROR" => {
                    self.errors.insert(fields.collect::<Vec<_>>().join(" "));
                }
                "BEGIN" | "RESULT" | "START" => {
                    let Some(id) = fields.next().and_then(|n| n.parse().ok()) else {
                        continue;
                    };
                    if op == "BEGIN" {
                        let name = fields.next().unwrap_or("").to_string();
                        let status = if fields.next() == Some("promise") {
                            "NOTRUN"
                        } else {
                            "TIMEOUT"
                        };
                        self.rows.entry(id).or_insert(Row {
                            name,
                            status: status.into(),
                            detail: String::new(),
                        });
                    } else if let Some(row) = self.rows.get_mut(&id) {
                        row.status = if op == "START" {
                            "TIMEOUT"
                        } else {
                            fields.next().unwrap_or("ERROR")
                        }
                        .into();
                        row.detail = fields.collect::<Vec<_>>().join(" ");
                    }
                }
                _ => {}
            }
        }
    }
    fn pending(&self) -> bool {
        self.explicit
            || self
                .rows
                .values()
                .any(|r| matches!(r.status.as_str(), "TIMEOUT" | "NOTRUN") && r.detail.is_empty())
    }
}
fn run(root: PathBuf, path: &str, variant: &str) -> io::Result<()> {
    // A fatal VM error or a wedged script affects only this URL.
    thread::spawn(|| {
        thread::sleep(WATCHDOG);
        process::exit(124);
    });
    let bytes = fs::read(root.join(path))?;
    let source = String::from_utf8_lossy(&bytes);
    let mut r = Results::default();
    let fixtures = Fixtures {
        root,
        issues: Default::default(),
    };
    let issues = fixtures.issues.clone();
    if path.contains(".sub.") && source.contains("{{") {
        issues
            .lock()
            .unwrap()
            .insert(format!("requires WPT substitution: /{path}"));
    }
    let long = meta(&source, "timeout").any(|v| v == "long")
        || (source.contains("timeout") && source.contains("long") && !path.ends_with(".js"));
    let budget = Duration::from_secs(if long { 60 } else { 10 });
    let (wake, wakes) = mpsc::channel();
    let config = RuntimeConfig {
        fetch_workers: 1,
        max_websockets: 0,
        wake: Some(Arc::new(move || {
            let _ = wake.send(());
        })),
        ..RuntimeConfig::default()
    };
    let mut page = PageSession::with_transport(Size::new(800., 600.), config, fixtures);
    let url = path
        .strip_suffix(".js")
        .map(|s| format!("{s}.html"))
        .unwrap_or_else(|| path.into());
    let scheme = if path.contains(".https.") {
        "https"
    } else {
        "http"
    };
    r.accept(page.handle_command(
        PageCommand::LoadHtml {
            base_url: format!("{scheme}://web-platform.test/{url}{variant}"),
            html: html(path, &source),
        },
        &mut FixedTextMeasurer,
    ));
    // A worker wake does not advance virtual time. A busy wake channel or
    // many short timers must still report the assertions already received.
    let deadline = Instant::now() + budget;
    let mut elapsed = Duration::ZERO;
    loop {
        r.accept(page.poll(&mut FixedTextMeasurer));
        if !page.is_loading() && !r.pending() && !r.rows.is_empty() {
            break;
        }
        if elapsed >= budget || Instant::now() >= deadline {
            break;
        }
        // Give in-memory fetch workers a chance to deliver before advancing
        // the document clock to its next timer, frame, or harness deadline.
        if wakes.recv_timeout(Duration::from_millis(5)).is_ok() {
            continue;
        }
        let delay = if page.has_pending_raf() {
            Duration::from_millis(16)
        } else {
            page.next_wakeup().unwrap_or(budget)
        }
        .max(Duration::from_millis(1))
        .min(budget - elapsed);
        elapsed += delay;
        r.accept(page.advance_time(delay, true, &mut FixedTextMeasurer));
    }
    let issues = issues.lock().unwrap();
    let fixture_error = issues.iter().cloned().collect::<Vec<_>>().join(" | ");
    if !r.allow_errors {
        r.errors.append(&mut r.js_errors);
    }
    if !fixture_error.is_empty() {
        r.errors.insert(fixture_error.clone());
    }
    if !r.ready {
        r.errors.insert("harness did not initialize".into());
    }
    if r.rows.is_empty() {
        r.errors.insert("no subtest registered".into());
    }
    let file_status = if !r.errors.is_empty() {
        "ERROR"
    } else if r.pending() || page.is_loading() {
        "TIMEOUT"
    } else {
        "OK"
    };
    println!(
        "FILE\t{path}{variant}\t{file_status}\t{}",
        r.errors.into_iter().collect::<Vec<_>>().join(" | ")
    );
    for row in r.rows.into_values() {
        let (status, detail) = if !fixture_error.is_empty() {
            ("ERROR", fixture_error.as_str())
        } else if row.status == "NOTRUN" {
            ("ERROR", "registered promise test never started")
        } else {
            (row.status.as_str(), row.detail.as_str())
        };
        println!("TEST\t{path}{variant}\t{status}\t{}\t{detail}", row.name);
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let root = PathBuf::from(
        env::var_os("WPT_ROOT")
            .ok_or_else(|| io::Error::other("set WPT_ROOT to the WPT checkout"))?,
    )
    .canonicalize()?;
    let args: Vec<_> = env::args().skip(1).collect();
    if let [op, path, variant] = args.as_slice() {
        if op == "--document" {
            return run(root, path, variant);
        }
    }
    let mut cases = Vec::new();
    let paths = if args.is_empty() {
        SUITES.map(String::from).to_vec()
    } else {
        args
    };
    for path in paths {
        discover(&root, &path, &mut cases)?;
    }
    cases.sort();
    cases.dedup();
    let cases = Mutex::new(cases.into_iter());
    let exe = env::current_exe()?;
    let jobs = env::var("WPT_JOBS")
        .map_or(Ok(4), |s| s.parse::<usize>())
        .map_err(io::Error::other)?;
    if jobs == 0 {
        return Err(io::Error::other("WPT_JOBS must be positive"));
    }
    thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..jobs {
            workers.push(scope.spawn(|| -> io::Result<()> {
                loop {
                    let Some((path, variant)) = cases.lock().unwrap().next() else {
                        return Ok(());
                    };
                    let output = Command::new(&exe)
                        .args(["--document", &path, &variant])
                        .output()?;
                    let mut out = io::stdout().lock();
                    if output.status.success() {
                        out.write_all(&output.stdout)?;
                    } else {
                        let status = if output.status.code() == Some(124) {
                            "TIMEOUT"
                        } else {
                            "ERROR"
                        };
                        writeln!(
                            out,
                            "FILE\t{path}{variant}\t{status}\tworker {} {}",
                            output.status,
                            clean(&String::from_utf8_lossy(&output.stderr))
                        )?;
                    }
                }
            }));
        }
        for worker in workers {
            worker.join().expect("document coordinator")?;
        }
        Ok(())
    })
}

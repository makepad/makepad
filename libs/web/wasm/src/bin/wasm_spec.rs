#![forbid(unsafe_code)]
//! `wasm-spec`: runs the WebAssembly spec `.wast` suite against makepad-web-wasm and prints a
//! census: per-file results, totals by directory and assertion kind, and grouped failures.
//!
//! Usage: wasm-spec [--root <dir>] [--filter <substr>] [--json <path>] [--markdown <path>] [--allow-failures] [--verbose]
//!
//! The default root is relative to the repository checkout. Exit status: 0 when every file
//! passes (or `--allow-failures` is given), 1 when a file fails, 2 on a usage or I/O error,
//! including a directory under the root that cannot be read.

use makepad_web_wasm::wast::{run_script, Check, Status};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

const DEFAULT_ROOT: &str = "local/conformance/wasm-spec/test/core";
const KINDS: &[&str] = &["module", "action", "assert_return", "assert_trap", "assert_exhaustion", "assert_invalid",
    "assert_malformed", "assert_malformed_text", "assert_unlinkable", "assert_uninstantiable", "assert_exception", "directive"];

struct Options {
    root: PathBuf, filter: Option<String>, json: Option<PathBuf>, markdown: Option<PathBuf>, verbose: bool, allow_failures: bool,
}

#[derive(Default, Clone, Copy)]
struct Counts { pass: u64, fail: u64, unsupported: u64 }
impl Counts {
    fn add(&mut self, s: Status) {
        match s { Status::Pass => self.pass += 1, Status::Fail => self.fail += 1, Status::Unsupported => self.unsupported += 1 }
    }
    fn total(&self) -> u64 { self.pass + self.fail + self.unsupported }
    fn merge(&mut self, o: &Counts) { self.pass += o.pass; self.fail += o.fail; self.unsupported += o.unsupported; }
    fn pct(&self) -> f64 { if self.total() == 0 { 0.0 } else { 100.0 * self.pass as f64 / self.total() as f64 } }
}

struct FileResult {
    rel: String,
    dir: String,
    counts: Counts,
    kinds: BTreeMap<&'static str, Counts>,
    checks: Vec<Check>,
    fatal: Option<String>,
    ms: u128,
}

impl FileResult {
    fn verdict(&self) -> &'static str {
        if self.fatal.is_some() || self.counts.fail > 0 { "FAIL" }
        else if self.counts.unsupported > 0 { "PARTIAL" } else { "PASS" }
    }
}

#[derive(Default)]
struct Group { count: u64, files: BTreeSet<String>, example: String }

fn parse_args() -> Result<Options, String> {
    let mut o = Options { root: DEFAULT_ROOT.into(), filter: None, json: None, markdown: None, verbose: false, allow_failures: false };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "--root" => o.root = value("--root")?.into(),
            "--filter" => o.filter = Some(value("--filter")?),
            "--json" => o.json = Some(value("--json")?.into()),
            "--markdown" => o.markdown = Some(value("--markdown")?.into()),
            "--verbose" | "-v" => o.verbose = true,
            "--allow-failures" => o.allow_failures = true,
            "--help" | "-h" => return Err(String::new()),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(o)
}

/// Every `.wast` file under `dir`, sorted. A directory or entry that cannot be read is an error:
/// a census that silently skipped files would overstate conformance.
fn discover(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let context = |e: std::io::Error| format!("cannot read {}: {e}", dir.display());
    let mut paths = std::fs::read_dir(dir).map_err(context)?.map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<Vec<PathBuf>>>().map_err(context)?;
    paths.sort();
    for p in paths {
        if p.is_dir() { discover(&p, out)?; }
        else if p.extension().is_some_and(|e| e == "wast") { out.push(p); }
    }
    Ok(())
}

fn run_file(root: &Path, path: &Path) -> FileResult {
    let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/");
    let dir = match rel.split_once('/') { Some((d, _)) => d.to_string(), None => "core".to_string() };
    let start = Instant::now();
    let (checks, fatal) = match std::fs::read(path) {
        Err(e) => (vec![], Some(format!("read error: {e}"))),
        Ok(src) => {
            // Each file runs on its own thread with a large stack; a panic that escapes the
            // per-directive guard is reported as a fatal file error.
            let handle = std::thread::Builder::new().stack_size(256 << 20).spawn(move || run_script(&src));
            match handle.map(|h| h.join()) {
                Ok(Ok(outcome)) => (outcome.checks, outcome.fatal),
                Ok(Err(_)) => (vec![], Some("runner thread panicked".into())),
                Err(e) => (vec![], Some(format!("thread spawn failed: {e}"))),
            }
        }
    };
    let mut counts = Counts::default();
    let mut kinds: BTreeMap<&'static str, Counts> = BTreeMap::new();
    for c in &checks { counts.add(c.status); kinds.entry(c.kind).or_default().add(c.status); }
    FileResult { rel, dir, counts, kinds, checks, fatal, ms: start.elapsed().as_millis() }
}

fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""), '\\' => out.push_str("\\\\"), '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"), '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => { let _ = write!(out, "\\u{:04x}", c as u32); }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_counts(c: &Counts) -> String {
    format!("{{\"pass\":{},\"fail\":{},\"unsupported\":{},\"total\":{}}}", c.pass, c.fail, c.unsupported, c.total())
}

fn groups<'a>(files: impl Iterator<Item = &'a FileResult>, status: Status) -> Vec<(String, Group)> {
    let mut map: BTreeMap<String, Group> = BTreeMap::new();
    for f in files {
        for c in f.checks.iter().filter(|c| c.status == status) {
            let key = format!("{} | {}", c.kind, if c.reason.is_empty() { "(no reason)" } else { &c.reason });
            let g = map.entry(key).or_default();
            g.count += 1;
            g.files.insert(f.rel.clone());
            if g.example.is_empty() {
                let detail: String = c.detail.chars().take(160).collect();
                g.example = format!("{}:{} {}", f.rel, c.line, detail);
            }
        }
    }
    let mut v: Vec<(String, Group)> = map.into_iter().collect();
    v.sort_by(|a, b| b.1.count.cmp(&a.1.count).then(a.0.cmp(&b.0)));
    v
}

fn dir_order(d: &str) -> usize {
    ["core", "simd", "bulk-memory", "multi-memory", "memory64", "exceptions", "relaxed-simd", "gc"]
        .iter().position(|x| *x == d).unwrap_or(99)
}

struct Census<'a> { files: &'a [FileResult], dirs: Vec<(String, Counts, [u64; 3], u64)>, total: Counts, kinds: BTreeMap<&'static str, Counts> }

fn census(files: &[FileResult]) -> Census<'_> {
    let mut dirs: BTreeMap<String, (Counts, [u64; 3], u64)> = BTreeMap::new();
    let mut total = Counts::default();
    let mut kinds: BTreeMap<&'static str, Counts> = BTreeMap::new();
    for f in files {
        let e = dirs.entry(f.dir.clone()).or_default();
        e.0.merge(&f.counts);
        e.1[match f.verdict() { "PASS" => 0, "FAIL" => 1, _ => 2 }] += 1;
        e.2 += vacuous(f);
        total.merge(&f.counts);
        for (k, c) in &f.kinds { kinds.entry(k).or_default().merge(c); }
    }
    let mut dirs: Vec<_> = dirs.into_iter().map(|(d, (c, v, x))| (d, c, v, x)).collect();
    dirs.sort_by_key(|d| (dir_order(&d.0), d.0.clone()));
    Census { files, dirs, total, kinds }
}

/// Passing assert_invalid/assert_malformed checks whose module uses post-2.0 features the
/// engine may reject wholesale: these passes may not exercise the intended validation rule.
fn vacuous(f: &FileResult) -> u64 {
    f.checks.iter().filter(|c| c.status == Status::Pass && c.kind == "assert_invalid" && !c.features.is_empty()).count() as u64
}

fn write_json(c: &Census, path: &Path) -> std::io::Result<()> {
    let mut s = String::from("{\n");
    let file_verdicts = |v: &str| c.files.iter().filter(|f| f.verdict() == v).count();
    let _ = writeln!(s, "\"files\":{{\"total\":{},\"pass\":{},\"fail\":{},\"partial\":{}}},", c.files.len(),
        file_verdicts("PASS"), file_verdicts("FAIL"), file_verdicts("PARTIAL"));
    let _ = writeln!(s, "\"checks\":{},", json_counts(&c.total));
    s.push_str("\"by_kind\":{");
    let kinds: Vec<String> = c.kinds.iter().map(|(k, v)| format!("{}:{}", json_str(k), json_counts(v))).collect();
    s.push_str(&kinds.join(","));
    s.push_str("},\n\"by_directory\":{");
    let dirs: Vec<String> = c.dirs.iter().map(|(d, counts, v, x)| format!(
        "{}:{{\"checks\":{},\"files\":{{\"pass\":{},\"fail\":{},\"partial\":{}}},\"assert_invalid_passes_using_post_2_0_features\":{}}}",
        json_str(d), json_counts(counts), v[0], v[1], v[2], x)).collect();
    s.push_str(&dirs.join(",\n"));
    s.push_str("},\n\"failure_groups\":[\n");
    let fails: Vec<String> = groups(c.files.iter(), Status::Fail).iter().take(200).map(|(k, g)| format!(
        "{{\"key\":{},\"count\":{},\"files\":{},\"example\":{}}}", json_str(k), g.count, g.files.len(), json_str(&g.example))).collect();
    s.push_str(&fails.join(",\n"));
    s.push_str("],\n\"unsupported_groups\":[\n");
    let unsup: Vec<String> = groups(c.files.iter(), Status::Unsupported).iter().take(100).map(|(k, g)| format!(
        "{{\"key\":{},\"count\":{},\"files\":{},\"example\":{}}}", json_str(k), g.count, g.files.len(), json_str(&g.example))).collect();
    s.push_str(&unsup.join(",\n"));
    s.push_str("],\n\"per_file\":[\n");
    let per_file: Vec<String> = c.files.iter().map(|f| {
        let top: Vec<String> = groups(std::iter::once(f), Status::Fail).iter().take(5)
            .map(|(k, g)| format!("{{\"key\":{},\"count\":{}}}", json_str(k), g.count)).collect();
        format!("{{\"file\":{},\"dir\":{},\"verdict\":{},\"checks\":{},\"ms\":{},\"fatal\":{},\"top_failures\":[{}]}}",
            json_str(&f.rel), json_str(&f.dir), json_str(f.verdict()), json_counts(&f.counts), f.ms,
            f.fatal.as_deref().map_or("null".into(), json_str), top.join(","))
    }).collect();
    s.push_str(&per_file.join(",\n"));
    s.push_str("]\n}\n");
    std::fs::write(path, s)
}

fn write_markdown(c: &Census, path: &Path, root: &Path) -> std::io::Result<()> {
    let mut s = String::new();
    let file_verdicts = |v: &str| c.files.iter().filter(|f| f.verdict() == v).count();
    let _ = writeln!(s, "# makepad-web-wasm spec-test baseline\n");
    let _ = writeln!(s, "Generated by `wasm-spec` over `{}` ({} `.wast` files).\n", root.display(), c.files.len());
    let _ = writeln!(s, "A file is PASS when every check passes, FAIL when any check fails (or the script cannot be read),");
    let _ = writeln!(s, "PARTIAL when nothing fails but some checks are unsupported. Every directive is one check.\n");
    let _ = writeln!(s, "## Totals\n");
    let _ = writeln!(s, "| | count |\n|---|---|");
    let _ = writeln!(s, "| files | {} |\n| files PASS | {} |\n| files FAIL | {} |\n| files PARTIAL | {} |",
        c.files.len(), file_verdicts("PASS"), file_verdicts("FAIL"), file_verdicts("PARTIAL"));
    let _ = writeln!(s, "| checks | {} |\n| pass | {} ({:.1}%) |\n| fail | {} |\n| unsupported | {} |\n",
        c.total.total(), c.total.pass, c.total.pct(), c.total.fail, c.total.unsupported);
    let _ = writeln!(s, "## By assertion kind\n\n| kind | pass | fail | unsupported | total | pass % |\n|---|---|---|---|---|---|");
    for k in KINDS {
        if let Some(v) = c.kinds.get(k) {
            let _ = writeln!(s, "| {k} | {} | {} | {} | {} | {:.1} |", v.pass, v.fail, v.unsupported, v.total(), v.pct());
        }
    }
    let _ = writeln!(s, "\n## By directory\n\n| directory | files PASS/FAIL/PARTIAL | pass | fail | unsupported | total | pass % | assert_invalid passes on post-2.0 modules |\n|---|---|---|---|---|---|---|---|");
    for (d, counts, v, x) in &c.dirs {
        let _ = writeln!(s, "| {d} | {}/{}/{} | {} | {} | {} | {} | {:.1} | {x} |", v[0], v[1], v[2], counts.pass, counts.fail,
            counts.unsupported, counts.total(), counts.pct());
    }
    let _ = writeln!(s, "\n## Top failure groups (kind | reason)\n\n| count | files | group | first example |\n|---|---|---|---|");
    for (k, g) in groups(c.files.iter(), Status::Fail).iter().take(60) {
        let _ = writeln!(s, "| {} | {} | {} | {} |", g.count, g.files.len(), k.replace('|', "\\|"), g.example.replace('|', "\\|"));
    }
    for (d, ..) in &c.dirs {
        let _ = writeln!(s, "\n### Failures in {d}\n\n| count | files | group |\n|---|---|---|");
        for (k, g) in groups(c.files.iter().filter(|f| &f.dir == d), Status::Fail).iter().take(12) {
            let _ = writeln!(s, "| {} | {} | {} |", g.count, g.files.len(), k.replace('|', "\\|"));
        }
    }
    let _ = writeln!(s, "\n## Unsupported groups\n\n| count | files | group | first example |\n|---|---|---|---|");
    for (k, g) in groups(c.files.iter(), Status::Unsupported).iter().take(40) {
        let _ = writeln!(s, "| {} | {} | {} | {} |", g.count, g.files.len(), k.replace('|', "\\|"), g.example.replace('|', "\\|"));
    }
    let _ = writeln!(s, "\n## Per file\n\n| file | verdict | pass | fail | unsupported | ms |\n|---|---|---|---|---|---|");
    for f in c.files {
        let _ = writeln!(s, "| {} | {} | {} | {} | {} | {} |", f.rel, f.verdict(), f.counts.pass, f.counts.fail, f.counts.unsupported, f.ms);
    }
    std::fs::write(path, s)
}

fn main() {
    let options = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            if !e.is_empty() { eprintln!("{e}"); }
            eprintln!("usage: wasm-spec [--root <dir>] [--filter <substr>] [--json <path>] [--markdown <path>] [--allow-failures] [--verbose]");
            std::process::exit(2);
        }
    };
    // Panics are caught and reported per directive; keep the default hook from printing them.
    std::panic::set_hook(Box::new(|_| {}));
    let mut paths = vec![];
    if let Err(e) = discover(&options.root, &mut paths) {
        eprintln!("{e}");
        std::process::exit(2);
    }
    if let Some(f) = &options.filter {
        paths.retain(|p| p.strip_prefix(&options.root).unwrap_or(p).to_string_lossy().contains(f.as_str()));
    }
    if paths.is_empty() {
        eprintln!("no .wast files under {}", options.root.display());
        std::process::exit(2);
    }
    let started = Instant::now();
    let mut files = vec![];
    for p in &paths {
        let r = run_file(&options.root, p);
        println!("{:<7} {:<48} pass {:>6} fail {:>6} unsup {:>5} {:>6} ms{}", r.verdict(), r.rel, r.counts.pass,
            r.counts.fail, r.counts.unsupported, r.ms, r.fatal.as_deref().map_or(String::new(), |f| format!("  [{f}]")));
        if options.verbose {
            for c in r.checks.iter().filter(|c| c.status != Status::Pass) {
                println!("    {}:{} {} {} {} {}", r.rel, c.line, c.status.name(), c.kind, c.reason, c.detail);
            }
        }
        files.push(r);
    }
    let c = census(&files);
    println!("\n== totals: {} files ({} PASS, {} FAIL, {} PARTIAL); checks pass {} fail {} unsupported {} ({:.1}% pass) in {:.1} s",
        files.len(), files.iter().filter(|f| f.verdict() == "PASS").count(), files.iter().filter(|f| f.verdict() == "FAIL").count(),
        files.iter().filter(|f| f.verdict() == "PARTIAL").count(), c.total.pass, c.total.fail, c.total.unsupported, c.total.pct(),
        started.elapsed().as_secs_f64());
    println!("\n== by directory");
    for (d, counts, v, _) in &c.dirs {
        println!("  {d:<14} files {:>3}/{:>3}/{:>3} (pass/fail/partial)  pass {:>6} fail {:>6} unsup {:>5} ({:.1}%)",
            v[0], v[1], v[2], counts.pass, counts.fail, counts.unsupported, counts.pct());
    }
    println!("\n== by kind");
    for (k, v) in &c.kinds {
        println!("  {k:<22} pass {:>6} fail {:>6} unsup {:>5} ({:.1}%)", v.pass, v.fail, v.unsupported, v.pct());
    }
    println!("\n== top failure groups");
    for (k, g) in groups(files.iter(), Status::Fail).iter().take(30) {
        println!("  {:>6} in {:>3} files  {k}\n         e.g. {}", g.count, g.files.len(), g.example);
    }
    println!("\n== top unsupported groups");
    for (k, g) in groups(files.iter(), Status::Unsupported).iter().take(15) {
        println!("  {:>6} in {:>3} files  {k}", g.count, g.files.len());
    }
    let mut io_error = false;
    if let Some(p) = &options.json {
        if let Err(e) = write_json(&c, p) { eprintln!("cannot write {}: {e}", p.display()); io_error = true; }
    }
    if let Some(p) = &options.markdown {
        if let Err(e) = write_markdown(&c, p, &options.root) { eprintln!("cannot write {}: {e}", p.display()); io_error = true; }
    }
    let failed = files.iter().filter(|f| f.verdict() == "FAIL").count();
    if io_error { std::process::exit(2); }
    if failed > 0 && !options.allow_failures {
        eprintln!("{failed} file(s) failed; pass --allow-failures to exit 0 anyway");
        std::process::exit(1);
    }
}

//! One persistent thread asks the semantic index. The UI never waits: it
//! keeps at most one pending request per slot (a newer one replaces it),
//! hands them over a bounded channel without blocking, and drains replies
//! when the UI signal wakes it.
//!
//! The index is reached through `makepad code … --json`, which answers from
//! the resident check server (`makepad check <pkg> --serve`) when one runs.

use crate::model::{self, Card, ItemKind, Row, Tree};
use makepad_widgets::{
    log,
    makepad_platform::thread::{SignalToUI, ThreadOptions, ThreadSpawner},
};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{
        mpsc::{sync_channel, Receiver, SyncSender, TrySendError},
        Arc,
    },
    time::Instant,
};

/// Where answers come from.
pub trait CodeSource: Send + 'static {
    /// The workspace's packages, by name.
    fn packages(&mut self) -> Vec<String>;
    /// Get the package's index ready.
    fn open(&mut self, package: &str);
    /// One `code` query, answered as JSON (or compact text with `json` off).
    fn query(&mut self, package: &str, words: &[&str], budget: usize, json: bool) -> Result<String, String>;
}

/// The `makepad` command line in a workspace.
pub struct Cli {
    pub binary: PathBuf,
    pub root: PathBuf,
}

fn workspace_above(start: &Path) -> Option<PathBuf> {
    start.ancestors().find(|dir| {
        std::fs::read_to_string(dir.join("Cargo.toml")).is_ok_and(|s| s.lines().any(|l| l.trim() == "[workspace]"))
    }).map(Path::to_path_buf)
}

impl Cli {
    /// `MAKEPAD_CODEDB_ROOT` / `MAKEPAD_CODEDB_CLI`, else the workspace
    /// around the current folder and its own host binary.
    pub fn locate() -> Self {
        let root = std::env::var_os("MAKEPAD_CODEDB_ROOT")
            .map(PathBuf::from)
            .or_else(|| workspace_above(&std::env::current_dir().ok()?))
            .or_else(|| workspace_above(Path::new(env!("CARGO_MANIFEST_DIR"))))
            .unwrap_or_else(|| PathBuf::from("."));
        let exe = if cfg!(windows) { "makepad.exe" } else { "makepad" };
        let host = root.join("target/host").join(exe);
        let binary = std::env::var_os("MAKEPAD_CODEDB_CLI")
            .map(PathBuf::from)
            .unwrap_or_else(|| if host.is_file() { host } else { PathBuf::from(exe) });
        Self { binary, root }
    }

    fn run(&self, args: &[&str]) -> Result<String, String> {
        let out = Command::new(&self.binary)
            .args(args)
            .current_dir(&self.root)
            .output()
            .map_err(|e| format!("cannot run {}: {e}", self.binary.display()))?;
        if out.status.success() {
            return String::from_utf8(out.stdout).map_err(|e| e.to_string());
        }
        let err = String::from_utf8_lossy(&out.stderr);
        Err(err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("the query failed").trim().to_string())
    }
}

/// The `name = "…"` of a manifest's `[package]`.
pub fn package_name(manifest: &str) -> Option<&str> {
    let body = &manifest[manifest.find("[package]")? + "[package]".len()..];
    body.lines()
        .take_while(|l| !l.starts_with('['))
        .find_map(|l| l.strip_prefix("name")?.trim_start().strip_prefix('=')?.trim().strip_prefix('"')?.split('"').next())
}

/// The member folders of a workspace manifest, globs left as written.
pub fn members(manifest: &str) -> Vec<&str> {
    let Some(start) = manifest.find("\nmembers") else { return Vec::new() };
    let body = &manifest[start..];
    let body = body.split_once('[').map_or("", |b| b.1);
    let mut out = Vec::new();
    for line in body.lines() {
        let code = line.split('#').next().unwrap_or("");
        out.extend(code.split('"').skip(1).step_by(2));
        if code.contains(']') {
            break;
        }
    }
    out
}

impl CodeSource for Cli {
    fn packages(&mut self) -> Vec<String> {
        let Ok(manifest) = std::fs::read_to_string(self.root.join("Cargo.toml")) else { return Vec::new() };
        let mut dirs = Vec::new();
        for member in members(&manifest) {
            match member.strip_suffix("/*") {
                Some(parent) => dirs.extend(
                    std::fs::read_dir(self.root.join(parent)).into_iter().flatten().flatten().map(|e| e.path()),
                ),
                None => dirs.push(self.root.join(member)),
            }
        }
        let mut names: Vec<String> = dirs
            .iter()
            .filter_map(|dir| {
                let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
                package_name(&manifest).map(String::from)
            })
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    fn open(&mut self, package: &str) {
        // Without a server every query still answers, one check each.
        if let Err(error) = self.run(&["check", package, "--serve"]) {
            log!("codedb: no resident check server: {error}");
        }
    }

    fn query(&mut self, package: &str, words: &[&str], budget: usize, json: bool) -> Result<String, String> {
        let budget = budget.to_string();
        let Some((op, rest)) = words.split_first() else { return Err("empty query".into()) };
        let mut args = vec!["code", op, package];
        args.extend(rest);
        args.extend(["--budget", budget.as_str()]);
        if *op == "tree" {
            args.extend(["--depth", "64"]);
        }
        if json {
            args.push("--json");
        }
        self.run(&args)
    }
}

/// The byte budget of a browsing query: everything, in practice.
const ALL: usize = 1 << 26;
const LIST: usize = 1 << 20;

#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    Packages,
    Load { package: String },
    Detail { package: String, key: String, scope: bool },
    Tests { package: String, key: String },
    Graph { package: String, key: String, depth: usize },
    Slice { package: String, key: String, budget: usize, json: bool },
    Audit { package: String, tab: Audit },
    Path { package: String, from: String, to: String },
    File { package: String, key: String },
}

/// The dashboard tables that are queries (splash and tests come from the tree).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Audit {
    #[default]
    Unsafe,
    Locks,
    Hot,
    Invariants,
    /// Test functions: they exist only in a `--tests` check.
    Tests,
}

impl Request {
    /// A newer request in the same slot replaces an unsent older one.
    fn slot(&self) -> u8 {
        match self {
            Request::Packages => 0,
            Request::Load { .. } => 1,
            Request::Detail { .. } => 2,
            Request::Graph { .. } => 3,
            Request::Slice { .. } => 4,
            Request::Audit { .. } => 5,
            Request::Path { .. } => 6,
            Request::Tests { .. } => 7,
            Request::File { .. } => 8,
        }
    }
}

#[derive(Debug, Default)]
pub struct Detail {
    pub card: Card,
    /// A crate or module shows its folded outline instead of its source.
    pub outline: Option<String>,
    pub callers: Vec<Row>,
    pub callees: Vec<Row>,
    pub writers: Vec<Row>,
    pub readers: Vec<Row>,
    pub impls: Vec<Row>,
    pub matchers: Vec<Row>,
    pub constructors: Vec<Row>,
    pub splash: Vec<Row>,
}

#[derive(Debug, Default)]
pub struct Relations {
    pub callers: Vec<Row>,
    pub callees: Vec<Row>,
    pub writers: Vec<Row>,
    pub readers: Vec<Row>,
    pub locks: Vec<Row>,
    pub impact: Vec<Row>,
}

pub enum Reply {
    Packages(Vec<String>),
    Progress(String),
    Loaded { package: String, tree: Tree, ms: f64 },
    Detail { key: String, detail: Detail, ms: f64 },
    Tests { key: String, rows: Vec<Row> },
    Graph { key: String, depth: usize, relations: Relations, ms: f64 },
    Slice { key: String, budget: usize, json: bool, text: String, ms: f64 },
    Audit { tab: Audit, rows: Vec<Row> },
    Path { rows: Vec<Row> },
    File { key: String, file: model::FileText },
    Failed { what: &'static str, error: String },
}

pub struct Worker {
    requests: SyncSender<Request>,
    replies: Receiver<Arc<Reply>>,
    pending: Vec<Request>,
}

impl Worker {
    pub fn spawn(spawner: &ThreadSpawner, source: impl CodeSource) -> Option<Self> {
        let (requests, inbox) = sync_channel(8);
        let (outbox, replies) = sync_channel(64);
        let options = ThreadOptions { name: Some("codedb-index".into()), ..Default::default() };
        match spawner.spawn_worker(options, move || run(source, inbox, outbox)) {
            Ok(worker) => worker.detach(),
            Err(error) => {
                log!("codedb: index worker unavailable: {error:?}");
                return None;
            }
        }
        Some(Self { requests, replies, pending: Vec::new() })
    }

    pub fn submit(&mut self, request: Request) {
        replace(&mut self.pending, request);
        self.flush();
    }

    fn flush(&mut self) {
        while !self.pending.is_empty() {
            let request = self.pending.remove(0);
            if let Err(TrySendError::Full(request) | TrySendError::Disconnected(request)) = self.requests.try_send(request) {
                self.pending.insert(0, request);
                break;
            }
        }
    }

    pub fn poll(&mut self) -> Option<Arc<Reply>> {
        let reply = self.replies.try_recv().ok();
        self.flush();
        reply
    }
}

fn replace(queue: &mut Vec<Request>, request: Request) {
    queue.retain(|r| r.slot() != request.slot());
    // A new package makes everything asked about the old one moot.
    if matches!(request, Request::Load { .. }) {
        queue.retain(|r| matches!(r, Request::Packages));
    }
    queue.push(request);
}

fn run(mut source: impl CodeSource, inbox: Receiver<Request>, outbox: SyncSender<Arc<Reply>>) {
    let send = |reply: Reply| {
        let ok = outbox.send(Arc::new(reply)).is_ok();
        SignalToUI::set_ui_signal();
        ok
    };
    let mut queue = Vec::new();
    loop {
        if queue.is_empty() {
            match inbox.recv() {
                Ok(request) => queue.push(request),
                Err(_) => return,
            }
        }
        while let Ok(request) = inbox.try_recv() {
            replace(&mut queue, request);
        }
        // Covering tests take a check of their own: they go last.
        let next = queue.iter().position(|r| !matches!(r, Request::Tests { .. })).unwrap_or(0);
        let request = queue.remove(next);
        if !send(answer(&mut source, request, &send)) {
            return;
        }
    }
}

fn answer(source: &mut impl CodeSource, request: Request, send: &impl Fn(Reply) -> bool) -> Reply {
    let start = Instant::now();
    let ms = || start.elapsed().as_secs_f64() * 1000.0;
    match request {
        Request::Packages => Reply::Packages(source.packages()),
        Request::Load { package } => {
            send(Reply::Progress(format!("Checking {package}…")));
            source.open(&package);
            send(Reply::Progress(format!("Reading {package}…")));
            let tree = source.query(&package, &["tree", "workspace"], ALL, true).and_then(|s| Tree::parse(&s));
            let mut tree = match tree {
                Ok(tree) => tree,
                Err(error) => return Reply::Failed { what: "index", error },
            };
            send(Reply::Progress("Auditing…".into()));
            for op in ["unsafe-surface", "locks", "hot-check"] {
                match source.query(&package, &[op, "crate"], ALL, true) {
                    Ok(rows) => tree.mark_hazards(&rows, |h| match op {
                        "unsafe-surface" => h.unsafety = true,
                        "locks" => h.lock = true,
                        _ => h.hot = true,
                    }),
                    Err(error) => log!("codedb: {op}: {error}"),
                }
            }
            Reply::Loaded { package, tree, ms: ms() }
        }
        Request::Detail { package, key, scope } => {
            let mut ask = |op: &str, budget| source.query(&package, &[op, &key], budget, true);
            let card = match ask("item", ALL).and_then(|s| Card::parse(&s)) {
                Ok(card) => card,
                Err(error) => return Reply::Failed { what: "item", error },
            };
            let outline = if scope { ask("outline", ALL).and_then(|s| model::outline_lines(&s)).ok() } else { None };
            let mut list = |op: &str| ask(op, LIST).and_then(|s| model::rows(&s)).unwrap_or_default();
            let detail = Detail {
                outline,
                callers: list("callers"),
                callees: list("callees"),
                writers: list("writers"),
                readers: list("readers"),
                impls: list("impls"),
                matchers: list("matchers"),
                constructors: list("constructors"),
                splash: list("splash").into_iter().filter(|r| r.kind == "splash").collect(),
                card,
            };
            Reply::Detail { key, detail, ms: ms() }
        }
        Request::Tests { package, key } => {
            match source.query(&package, &["tests", &key], LIST, true).and_then(|s| model::rows(&s)) {
                Ok(rows) => Reply::Tests { key, rows },
                Err(error) => Reply::Failed { what: "tests", error },
            }
        }
        Request::Graph { package, key, depth } => {
            let depth_text = depth.to_string();
            let mut list = |words: &[&str]| source.query(&package, words, LIST, true).and_then(|s| model::rows(&s));
            let callers = match list(&["callers", &key, "--depth", &depth_text]) {
                Ok(rows) => rows,
                Err(error) => return Reply::Failed { what: "graph", error },
            };
            let mut rows = |words: &[&str]| list(words).unwrap_or_default();
            let relations = Relations {
                callers,
                callees: rows(&["callees", &key, "--depth", &depth_text]),
                writers: rows(&["writers", &key]),
                readers: rows(&["readers", &key]),
                locks: rows(&["locks", &key]),
                impact: rows(&["impact", &key]),
            };
            Reply::Graph { key, depth, relations, ms: ms() }
        }
        Request::Slice { package, key, budget, json } => match source.query(&package, &["slice", &key], budget, json) {
            Ok(text) => Reply::Slice { key, budget, json, text, ms: ms() },
            Err(error) => Reply::Failed { what: "slice", error },
        },
        Request::Audit { package, tab: tab @ Audit::Tests } => {
            match source.query(&package, &["tree", "workspace", "--tests"], ALL, true).and_then(|s| Tree::parse(&s)) {
                Ok(tree) => Reply::Audit { tab, rows: test_rows(&tree) },
                Err(error) => Reply::Failed { what: "tests", error },
            }
        }
        Request::Audit { package, tab } => {
            let words: &[&str] = match tab {
                Audit::Unsafe => &["unsafe-surface", "crate"],
                Audit::Locks => &["locks", "crate"],
                Audit::Hot => &["hot-check", "crate"],
                Audit::Invariants => &["invariants", "workspace"],
                Audit::Tests => unreachable!("answered above"),
            };
            match source.query(&package, words, LIST, true).and_then(|s| model::rows(&s)) {
                Ok(rows) => Reply::Audit { tab, rows },
                Err(error) => Reply::Failed { what: "audit", error },
            }
        }
        Request::File { package, key } => {
            match source.query(&package, &["file", &key], ALL, true).and_then(|s| model::FileText::parse(&s)) {
                Ok(file) => Reply::File { key, file },
                Err(error) => Reply::Failed { what: "file", error },
            }
        }
        Request::Path { package, from, to } => {
            match source.query(&package, &["path", &from, &to], LIST, true).and_then(|s| model::rows(&s)) {
                Ok(rows) => Reply::Path { rows },
                Err(error) => Reply::Failed { what: "path", error },
            }
        }
    }
}

fn test_rows(tree: &Tree) -> Vec<Row> {
    tree.items
        .iter()
        .filter(|i| i.kind == ItemKind::Fn && i.attrs.iter().any(|a| a == "test"))
        .map(|i| Row { kind: "test".into(), path: i.path.clone(), ..Default::default() })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An index of the fixture tree whose slice grows with its budget.
    pub struct Fixture;

    impl CodeSource for Fixture {
        fn packages(&mut self) -> Vec<String> {
            vec!["trash".into()]
        }
        fn open(&mut self, _package: &str) {}
        fn query(&mut self, _package: &str, words: &[&str], budget: usize, _json: bool) -> Result<String, String> {
            Ok(match words[0] {
                "tree" if words.contains(&"--tests") => r#"[{"path":"trash::t","key":"07","signature":"fn t ()","badges":["test"],"depth":0}]"#.into(),
                "tree" => model::fixture::TREE.into(),
                "slice" => "x".repeat(budget.min(4000)),
                "item" => r#"[{"path":"trash::model::TrashStore::restore","key":"00000000000000000000000000000005","location":"src/model.rs:9:1","signature":"pub fn restore ( & self ) -> bool","source":"pub fn restore(&self) -> bool { true }"}]"#.into(),
                "callers" => r#"[{"kind":"static","path":"trash::model","detail":"","depth":1}]"#.into(),
                "hot-check" => r#"[{"kind":"alloc","path":"trash::model::TrashStore::restore","detail":"Vec::new","location":"a.rs:1:1"}]"#.into(),
                _ => "[]".into(),
            })
        }
    }

    fn ask(request: Request) -> Reply {
        answer(&mut Fixture, request, &|_| true)
    }

    #[test]
    fn a_load_answers_a_tree_with_badges_and_a_slice_follows_its_budget() {
        let Reply::Loaded { tree, .. } = ask(Request::Load { package: "trash".into() }) else { panic!("no tree") };
        assert_eq!(tree.badges(4), ["hot"]);
        let size = |budget| {
            let Reply::Slice { text, .. } = ask(Request::Slice { package: "trash".into(), key: "k".into(), budget, json: false })
            else { panic!("no slice") };
            text.len()
        };
        assert!(size(250) < size(2000));
        let Reply::Audit { rows, .. } = ask(Request::Audit { package: "trash".into(), tab: Audit::Tests }) else { panic!("no tests") };
        assert_eq!((rows.len(), rows[0].path.as_str()), (1, "trash::t"));
    }

    #[test]
    fn newer_requests_replace_older_ones_and_a_load_drops_the_old_package() {
        let slice = |budget| Request::Slice { package: "a".into(), key: "k".into(), budget, json: false };
        let mut queue = Vec::new();
        replace(&mut queue, slice(250));
        replace(&mut queue, Request::Packages);
        replace(&mut queue, slice(500));
        assert_eq!(queue, [Request::Packages, slice(500)]);
        replace(&mut queue, Request::Load { package: "b".into() });
        assert_eq!(queue, [Request::Packages, Request::Load { package: "b".into() }]);
    }

    #[test]
    fn workspace_manifests_give_members_and_names() {
        let manifest = "[workspace]\nmembers = [\n  \"libs/a\", # first\n  \"apps/*\",\n]\nexclude = [\"x\"]\n";
        assert_eq!(members(manifest), ["libs/a", "apps/*"]);
        assert_eq!(package_name("[package]\nname = \"makepad-a\"\n[lib]\nname = \"b\"\n"), Some("makepad-a"));
    }
}

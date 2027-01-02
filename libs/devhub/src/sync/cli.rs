//! The master's sync words (`makepad devhub …`). They talk to the local master hub's control
//! socket and reach node hubs through its `route`; orders are signed here, with this machine's
//! own fleet key (the master's admin credential), and git runs read-only in the user's repo
//! (rev-parse, bundle create): nothing builds on the master.

use super::git::{valid_branch, valid_sha};
use super::sign;
use crate::proto;
use makepad_remote::hub;
use makepad_remote::link::{Client, Target};
use makepad_git::{ObjectId, Repository};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

pub const HELP: &str = "  sync words (the master; nodes by hub name, `all` = every node):
  sync status [node...]                         each node's synced checkout, store refs, last apply
  autosync holds    active deployment holds and the reason for each
  autosync status   what the master's auto-sync last did per node (~/.makepad/devhub/autosync.state)
  sync now          a landing happened: auto-sync reaches every node now (the user's WM node first),
                    not at its next tick; the landing scripts' hook. Returns at once
  sync push <node,...|all> [--makepad <branch>] [--commercial <branch>|--no-commercial]
            [--repo <dir>] [--build on|off] [--restart none|auto|wm|apps] [--prewarm]
            [--session <node>/<pid>[:<arg>],... --tick '<inspect cmd, {} = arg>' [--lead <ticks>]]
                                                push branches (default work + commercial main, and each
                                                other followed nested repository's branch) as signed
                                                bundles, fast-forward the node's checkout, prebuild,
                                                restart; --session: every listed Relax app patches at one tick
  lanes [--json]                                the open lane branches the master keeps merged with work/main:
                                                branch, worktree, tip, last merge result, conflicts
  hold <branch> [why...] | unhold <branch>      keep the master's merge bot off a lane branch (held)
  gitexecs                                      git processes the master started (since start, last minute)
                                                and its busiest call sites: a loop must start none
  prewarm                                       per node, the last pre-warm after a landing (Relax built, cache
                                                warm for the smoke apps; a lease preempts it)
  prewarm run [--cancel-after <s>]              the pre-warm of this tree, here, in the foreground (a dry run;
                                                --cancel-after: preempted then, the way a lease does)
  rebuild <node,...|all> [wm|apps]              push work + commercial main, prebuild, restart the WM (wm), our
                                                launches (apps) or what the build replaced (default)
  wm-restart <node>                             restart the node's WM (and AI Hub) through its service
  launch <node> --lease <id> [--visible|--hidden] [--lan] [--release] [K=V...] <app> [args...]
                                                start <app> (registry name or package) under makepad run on the
                                                node; prints its Relax id (--lease defaults to $DEVHUB_LEASE)
                                                (a lane's TEST instance: badged, not the dock's app, LAN off
                                                unless --lan, muted unless MAKEPAD_MUTE=0, also --visible;
                                                --release: standalone with the Runner's
                                                features, what a Mac's Dock entries run and so warm)
  show <node> <app>                             open the node's WM dock app <app> (launch-or-focus: the user's
                                                one instance, the latest synced tree under Relax); how a lane
                                                shows the user what it landed; on a Mac its Runner entry, as a
                                                click in the Dock opens it
  dock <node>                                   a Mac's dock: the Runner's entries, each with the tree and
                                                arguments its launch record runs, and whether the Dock keeps it
  dock <node> add [app ...]                     put the Runner's entries (all, or those apps) in the Mac's Dock
  dock <node> remove <app|entry> ...            take those apps' Runner entries (or one entry, by its path)
                                                out of the Mac's Dock (the entries stay; the Runner's Pin is
                                                what makes or removes them)
  dock <node> own                               the Runner's own entry runs the synced tree's Runner
  put <node> <local path> <dest> [--replace]    copy a local folder (or file) into the node checkout's
                                                local/<dest> (an app's state: its library, its home), the
                                                counterpart of `get`: by default file by file into what it
                                                holds; --replace: the copy in place of the folder, which is
                                                kept beside it as <dest>.before-put-<ms>
  open <app>                                    on a WM machine's shell: open this machine's dock app <app>
                                                (what clicking it in the dock does)
  restart <node>/<pid>                          stop a launch and start it again (same lease, env, args)
  stop <node>/<pid>                             stop a launch by its Relax id (also <node>/<app>#<pid>)
  launched <node>                               the node's running launches (present_ms: their first frame
                                                after the start)
  launch-log <node>/<pid|app> [n]               the tail of a launch's log (an app's: its latest launch,
                                                ended ones too)";

fn control() -> Result<Client, String> {
    let c = Client::new(Target::Unix(proto::control_socket()), "devhub-sync");
    c.conn().map_err(|e| format!("no devhub master at {} (connect: {e}); `makepad devhub master start` starts one", proto::control_socket().display()))?;
    Ok(c)
}

fn ask(c: &Client, node: &str, service: &str, line: &str) -> Result<Vec<String>, String> {
    let mut got = Vec::new();
    hub::ask(c, node, service, "", line, &mut |l| {
        got.push(l.to_string());
        true
    })?;
    Ok(got)
}

fn is_err(l: &str) -> bool {
    l.starts_with("{\"err\":")
}

fn print_lines(node: &str, lines: &[String]) -> i32 {
    let mut code = 0;
    for l in lines {
        code |= is_err(l) as i32;
        println!("{node} {l}");
    }
    code
}

/// `all`, or a comma list.
fn nodes(c: &Client, spec: &str) -> Result<Vec<String>, String> {
    if spec != "all" {
        return Ok(spec.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect());
    }
    fleet_nodes(c)
}

pub(crate) fn fleet_nodes(c: &Client) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for h in ask_local(c, "hosts", "hosts")? {
        let Ok(v) = makepad_strict_json::parse(h.as_bytes()) else { continue };
        if v.get("via").and_then(|x| x.as_str()) == Some("fleet") {
            if let Some(n) = v.get("host").and_then(|x| x.as_str()) {
                out.push(n.to_string());
            }
        }
    }
    Ok(out)
}

pub(super) fn ask_local(c: &Client, service: &str, line: &str) -> Result<Vec<String>, String> {
    let ch = c.open(service, "").map_err(|e| e.to_string())?;
    ch.send(line.as_bytes().to_vec()).map_err(|e| e.to_string())?;
    let mut got = Vec::new();
    loop {
        match ch.recv() {
            Some(makepad_remote::Event::Data(d)) => {
                for l in String::from_utf8_lossy(&d).lines().filter(|l| !l.is_empty()) {
                    if l.starts_with("{\"end\":") {
                        return Ok(got);
                    }
                    got.push(l.to_string());
                }
            }
            Some(makepad_remote::Event::Opened(_)) => {}
            Some(makepad_remote::Event::Closed(_, why)) => return Err(why),
            None => return Err("the hub connection ended".into()),
        }
    }
}

// ---------------------------------------------------------------- git, read-only, in the user's repo

#[track_caller]
fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = crate::git_exec::command().arg("-C").arg(repo).args(args).stdin(Stdio::null()).output().map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(format!("git {}: {}", args.first().unwrap_or(&""), proto::clean(String::from_utf8_lossy(&out.stderr).trim(), 300)))
    }
}

/// What a failed `rev-parse` of a branch means: `git: <spawn error>` is git not starting, anything else
/// is git saying the branch is not there.
pub(super) fn branch_sha(repo: &Path, branch: &str) -> Result<String, String> {
    if !valid_branch(branch) {
        return Err(format!("`{branch}` is not a branch name"));
    }
    // read from the refs (makepad-git, no git process): only a ref that is not there means "no such
    // branch"; a repository that cannot be read (EMFILE: too many open files) is reported as that
    let p = makepad_git::repository_paths(repo).map_err(|e| format!("{}: {e}", repo.display()))?.ok_or_else(|| format!("{}: not a git checkout", repo.display()))?;
    match makepad_git::refs::resolve_ref_in(&p.git_dir, &p.common_dir, &format!("refs/heads/{branch}")) {
        Ok(oid) => Ok(oid.to_hex()),
        Err(makepad_git::GitError::RefNotFound(_)) => Err(format!("{}: no branch {branch}", repo.display())),
        Err(e) => Err(format!("{}: {e}", repo.display())),
    }
}

/// One repo to push: where it is, the branch, its commit.
#[derive(Clone)]
struct Push {
    repo: String,
    dir: PathBuf,
    branch: String,
    sha: String,
}

/// Commits named by the node's store refs for `repo`, sorted and deduped.
fn node_refs(status: &str, repo: &str) -> Vec<String> {
    let Ok(v) = makepad_strict_json::parse(status.as_bytes()) else { return Vec::new() };
    let Some(r) = v.get("repos").and_then(|r| r.get(repo)) else { return Vec::new() };
    let mut out: Vec<String> = r.get("refs").and_then(|a| a.as_arr()).map(|a| a.iter().filter_map(|x| x.get("sha")?.as_str().map(str::to_string)).collect()).unwrap_or_default();
    out.retain(|s| valid_sha(s));
    out.sort();
    out.dedup();
    out
}

/// What a node's store holds of `repo` (its refs and its checkout).
fn node_has(status: &str, repo: &str) -> Vec<String> {
    let mut out = node_refs(status, repo);
    let Ok(v) = makepad_strict_json::parse(status.as_bytes()) else { return out };
    let Some(r) = v.get("repos").and_then(|r| r.get(repo)) else { return out };
    if let Some(c) = r.get("checkout").and_then(|c| c.as_str()).filter(|_| r.get("held").and_then(|h| h.as_bool()) != Some(false)) {
        if valid_sha(c) {
            out.push(c.to_string());
            out.sort();
            out.dedup();
        }
    }
    out
}

/// What the user's repos say about the commits nodes report, answered in-process (makepad-git, no
/// git process) and remembered per repo: whether a commit is here and when it was made never
/// change, nor whether one fixed commit reaches another. Every node reports its store's refs on
/// every push, the same few hundred again and again: after the first push they cost lookups.
#[derive(Default)]
struct Known {
    /// commit -> its committer time (None: no commit here)
    commits: HashMap<ObjectId, Option<i64>>,
    /// the last commits pushed, each with the bases that do or do not reach it
    reaches: std::collections::VecDeque<(ObjectId, HashMap<ObjectId, bool>)>,
}

impl Known {
    /// Runs `f` with the memo of the repo at `dir` and its shared repository ([`crate::gitread`]).
    fn with<T>(dir: &Path, f: impl FnOnce(&mut Known, &mut Repository) -> T) -> Result<T, String> {
        static KNOWN: Mutex<BTreeMap<PathBuf, Known>> = Mutex::new(BTreeMap::new());
        crate::gitread::with(dir, |paths, repo| {
            let mut all = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
            let known = all.entry(paths.common_dir.clone()).or_default();
            if known.commits.len() > 50_000 {
                // refs nodes stopped reporting: forget them all at once, the live ones come back
                known.commits.clear();
            }
            f(known, repo)
        })
        .ok_or_else(|| format!("{}: not a git checkout", dir.display()))
    }

    /// When `oid` was committed, if it is a commit here. Only a definite answer is remembered.
    fn time(&mut self, repo: &mut Repository, oid: &ObjectId) -> Option<i64> {
        if let Some(t) = self.commits.get(oid) {
            return *t;
        }
        let t = match repo.read_commit(oid) {
            Ok(c) => Some(c.committer.timestamp),
            Err(makepad_git::GitError::ObjectNotFound(_) | makepad_git::GitError::InvalidObject(_)) => None,
            // a read that failed for another reason (a pack repacked away meanwhile) says nothing
            Err(_) => return None,
        };
        self.commits.insert(*oid, t);
        t
    }

    /// Whether `base` reaches `sha` (made at `at`). The walk goes down `base`'s history to
    /// commits made an hour before `sha` only: a commit made later than its parents' clock says
    /// (an hour off) reads as "not there", which costs a bundle and never skips one.
    fn reaches(&mut self, repo: &mut Repository, base: ObjectId, sha: ObjectId, at: i64) -> bool {
        let slot = match self.reaches.iter().position(|(s, _)| *s == sha) {
            Some(i) => i,
            None => {
                if self.reaches.len() == 16 {
                    self.reaches.pop_front();
                }
                self.reaches.push_back((sha, HashMap::new()));
                self.reaches.len() - 1
            }
        };
        if let Some(r) = self.reaches[slot].1.get(&base) {
            return *r;
        }
        let floor = at - 3600;
        let mut seen = std::collections::HashSet::new();
        let mut stack = vec![base];
        let mut found = false;
        while let Some(oid) = stack.pop() {
            if oid == sha {
                found = true;
                break;
            }
            if !seen.insert(oid) {
                continue;
            }
            // a commit this repo cannot read (a shallow end) ends that line
            let Ok(c) = repo.read_commit(&oid) else { continue };
            if c.committer.timestamp >= floor {
                stack.extend(c.parents);
            }
        }
        self.reaches[slot].1.insert(base, found);
        found
    }
}

/// Of the commits a node holds (`has`), those this repo has too (the bases a bundle for `p` can
/// leave out), and whether one of them holds `p`'s commit already. No git process.
fn bases_for(p: &Push, has: &[String]) -> Result<(Vec<String>, bool), String> {
    let sha = ObjectId::from_hex(&p.sha).map_err(|e| format!("{}: {e}", p.sha))?;
    Known::with(&p.dir, |k, repo| {
        let at = k.time(repo, &sha);
        let mut bases = Vec::new();
        let mut there = false;
        for b in has {
            let Ok(oid) = ObjectId::from_hex(b) else { continue };
            if k.time(repo, &oid).is_none() {
                continue;
            }
            there = there || oid == sha || at.is_some_and(|at| k.reaches(repo, oid, sha, at));
            bases.push(b.clone());
        }
        (bases, there)
    })
}

/// Bundles made for this run, by repo and base set (nodes with the same history share one).
#[derive(Default)]
struct Bundles(Mutex<HashMap<String, Arc<Mutex<Option<Result<(PathBuf, String, u64), String>>>>>>);

impl Bundles {
    fn get(&self, p: &Push, bases: &[String]) -> Result<(PathBuf, String, u64), String> {
        let key = format!("{} {} {}", p.repo, p.sha, bases.join(","));
        let slot = self.0.lock().unwrap().entry(key).or_default().clone();
        let mut slot = slot.lock().unwrap();
        if slot.is_none() {
            *slot = Some(make_bundle(p, bases));
        }
        slot.clone().unwrap()
    }

    fn remove_all(&self) {
        for slot in self.0.lock().unwrap().values() {
            if let Some(Ok((path, _, _))) = slot.lock().unwrap().as_ref() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// Sends `node`'s store of `repo` the objects `ids` (trees and blobs this repo at `dir` has) its
/// store lacks: a store holding a commit can lack objects of its tree, and every bundle of a pin
/// leaves out what the store's refs reach. One commit of a tree that names each of them, bundled
/// with no bases: the objects and all they hold. It lands on the node's `devhub-fill` ref.
pub fn fill_objects(control: &Client, node: &str, repo: &str, dir: &Path, ids: &[String]) -> Result<(), String> {
    if !super::git::valid_repo(repo) {
        return Err(format!("no repo `{repo}`"));
    }
    if ids.is_empty() || !ids.iter().all(|id| valid_sha(id)) {
        return Err("no object ids".into());
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("devhub-fill-{}-{n}-{repo}.bundle", std::process::id()));
    let scratch = path.with_extension("git");
    let made = (|| -> Result<String, String> {
        let common = crate::gitread::paths(dir).ok_or_else(|| format!("{}: no repository", dir.display()))?.common_dir.to_string_lossy().into_owned();
        git(dir, &["init", "-q", "--bare", &scratch.to_string_lossy()])?;
        std::fs::write(scratch.join("objects/info/alternates"), format!("{common}/objects\n")).map_err(|e| format!("{}: {e}", scratch.display()))?;
        // (a tree entry per object, named by its id: what git's tree format takes for each kind)
        let mut entries = String::new();
        for id in ids {
            match git(&scratch, &["cat-file", "-t", id])?.as_str() {
                "blob" => entries.push_str(&format!("100644 blob {id}\t{id}\n")),
                "tree" => entries.push_str(&format!("040000 tree {id}\t{id}\n")),
                other => return Err(format!("{id} is a {other}, not a tree or blob")),
            }
        }
        let tree = git_in(&scratch, &["mktree"], entries.as_bytes())?;
        let commit = git_in(&scratch, &["-c", "user.name=devhub", "-c", "user.email=devhub@localhost", "commit-tree", &tree, "-m", "devhub fill"], &[])?;
        git(&scratch, &["update-ref", "refs/heads/devhub-fill", &commit])?;
        git(&scratch, &["bundle", "create", "-q", &path.to_string_lossy(), "refs/heads/devhub-fill"])?;
        Ok(commit)
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    let sent = made.and_then(|commit| {
        let (hash, size) = digest(&path)?;
        let p = Push { repo: repo.to_string(), dir: dir.to_path_buf(), branch: "devhub-fill".into(), sha: commit };
        send_bundle(control, node, &p, &path, &hash, size).map(|_| ())
    });
    let _ = std::fs::remove_file(&path);
    sent
}

/// [`git`] with `input` on its stdin.
fn git_in(repo: &Path, args: &[&str], input: &[u8]) -> Result<String, String> {
    use std::io::Write;
    let mut child = crate::git_exec::command().arg("-C").arg(repo).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("git: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("git: no stdin")?;
    let written = stdin.write_all(input);
    drop(stdin);
    let out = child.wait_with_output().map_err(|e| format!("git: {e}"))?;
    written.map_err(|e| format!("git {}: {e}", args.first().unwrap_or(&"")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(format!("git {}: {}", args.first().unwrap_or(&""), proto::clean(String::from_utf8_lossy(&out.stderr).trim(), 300)))
    }
}

/// A bundle file's sha256 (as its signed order names it) and size.
fn digest(path: &Path) -> Result<(String, u64), String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut h = makepad_network::digest::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        size += n as u64;
    }
    Ok((sign::hex(&h.finalise()), size))
}

fn make_bundle(p: &Push, bases: &[String]) -> Result<(PathBuf, String, u64), String> {
    // unique per call: parallel node pushes with different bases make bundles of one commit at once
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("devhub-push-{}-{n}-{}-{}.bundle", std::process::id(), p.repo, &p.sha[..12]));
    // the bundle names `refs/heads/<branch>` at exactly `p.sha`, even when the branch has moved
    // since (another landing): it is made in a scratch bare repo that borrows the user repo's
    // objects (alternates), so nothing is written to the user's repo and no ref is read twice.
    // Git writes it (`init --bare`, `update-ref`, `bundle create`): makepad-git reads packs but
    // writes none. Three execs per node push of a landing.
    let scratch = path.with_extension("git");
    let made = (|| {
        let common = crate::gitread::paths(&p.dir).ok_or_else(|| format!("{}: no repository", p.dir.display()))?.common_dir.to_string_lossy().into_owned();
        git(&p.dir, &["init", "-q", "--bare", &scratch.to_string_lossy()])?;
        std::fs::write(scratch.join("objects/info/alternates"), format!("{common}/objects\n")).map_err(|e| format!("{}: {e}", scratch.display()))?;
        git(&scratch, &["update-ref", &format!("refs/heads/{}", p.branch), &p.sha])?;
        let mut args: Vec<String> = vec!["bundle".into(), "create".into(), "-q".into(), path.to_string_lossy().into_owned(), format!("refs/heads/{}", p.branch)];
        args.extend(bases.iter().map(|b| format!("^{b}")));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        git(&scratch, &refs).map(|_| ())
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    made?;
    let (hash, size) = digest(&path)?;
    Ok((path, hash, size))
}

/// Sends one bundle down `node`'s `sync-push`.
fn send_bundle(c: &Client, node: &str, p: &Push, path: &Path, hash: &str, size: u64) -> Result<String, String> {
    let order = sign::sign(&format!("push {} {} {} {hash} {size}", p.repo, p.branch, p.sha))?;
    let ch = c.open("route", &format!("{node} sync-push")).map_err(|e| e.to_string())?;
    ch.send(order.into_bytes()).map_err(|e| e.to_string())?;
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 256 << 10];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        ch.send(buf[..n].to_vec()).map_err(|e| e.to_string())?;
    }
    let mut answer = String::new();
    loop {
        match ch.recv() {
            Some(makepad_remote::Event::Data(d)) => {
                for l in String::from_utf8_lossy(&d).lines().filter(|l| !l.is_empty()) {
                    if l.starts_with("{\"end\":") {
                        return if is_err(&answer) { Err(answer) } else { Ok(answer) };
                    }
                    answer = l.to_string();
                }
            }
            Some(makepad_remote::Event::Opened(_)) => {}
            Some(makepad_remote::Event::Closed(_, why)) => return Err(if answer.is_empty() { why } else { answer }),
            None => return Err("the hub connection ended".into()),
        }
    }
}

/// Git's bundle verification errors that a different set of prerequisites can resolve.
fn bundle_prereq_err(e: &str) -> bool {
    e.contains("not connected to the repository's history") || e.contains("lacks these prerequisite commits")
}

/// The node's error message for a plain-text retry log.
fn err_text(e: &str) -> String {
    makepad_strict_json::parse(e.as_bytes()).ok()
        .and_then(|v| v.get("err").and_then(|x| x.as_str()).map(str::to_string))
        .unwrap_or_else(|| e.to_string())
}

fn push_one(
    node: &str,
    status: &str,
    p: &Push,
    bundles: &Bundles,
    fresh_status: &mut dyn FnMut() -> Result<String, String>,
    send: &mut dyn FnMut(&Path, &str, u64) -> Result<String, String>,
    out: &mut dyn FnMut(&str, &str),
) -> Result<(), String> {
    let (bases, there) = bases_for(p, &node_has(status, &p.repo))?;
    let pin = format!("{} {} {}", p.repo, p.branch, &p.sha[..10]);
    if there {
        out(node, &format!("{pin}: already there"));
        return Ok(());
    }
    let mut transmit = |(path, hash, size): (PathBuf, String, u64), label: &str| -> Result<String, String> {
        let t = std::time::Instant::now();
        let reply = send(&path, &hash, size)?;
        Ok(format!("{pin}: pushed {:.1} MB in {:.1} s{label} {reply}", size as f64 / 1048576.0, t.elapsed().as_secs_f64()))
    };
    let mut last_err = match transmit(bundles.get(p, &bases)?, "") {
        Ok(line) => return Ok(out(node, &line)),
        Err(e) if !bases.is_empty() && bundle_prereq_err(&e) => e,
        Err(e) => return Err(e),
    };

    let fresh = fresh_status()?;
    if is_err(&fresh) {
        return Err(fresh);
    }
    let (ref_bases, there) = bases_for(p, &node_refs(&fresh, &p.repo))?;
    if there {
        out(node, &format!("{pin}: already there"));
        return Ok(());
    }
    if !ref_bases.is_empty() && ref_bases != bases {
        out(node, &format!("{pin}: prerequisite refused ({}), retrying from store refs alone", proto::clean(&err_text(&last_err), 160)));
        match transmit(bundles.get(p, &ref_bases)?, " (refs alone)") {
            Ok(line) => return Ok(out(node, &line)),
            Err(e) if bundle_prereq_err(&e) => last_err = e,
            Err(e) => return Err(e),
        }
    }
    // With no prerequisites even an older hub can verify the bundle beside a broken ref.
    out(node, &format!("{pin}: prerequisite refused ({}), retrying as a complete bundle", proto::clean(&err_text(&last_err), 160)));
    let line = transmit(bundles.get(p, &[])?, " (complete bundle)")?;
    out(node, &line);
    Ok(())
}

/// Makes sure `node` holds every push's commit; reports what moved. `Ok(true)`: a device's store
/// took the files and its JIT patched already (no apply step follows).
fn push_to(c: &Client, node: &str, pushes: &[Push], bundles: &Bundles, refused: Option<&Refusals>, out: &mut dyn FnMut(&str, &str)) -> Result<bool, String> {
    let status = ask(c, node, "sync", "status")?.into_iter().next().ok_or("no status")?;
    if is_err(&status) {
        return Err(status);
    }
    if status.contains("\"apply\":\"store\"") {
        for p in pushes {
            push_files(c, node, &status, p, out)?;
        }
        return Ok(true);
    }
    if let Some(why) = refused.and_then(|r| r.check(node, pushes, &status)) {
        return Err(why);
    }
    prune_stale(c, node, &status, pushes, out);
    for p in pushes {
        let mut fresh = || ask(c, node, "sync", "status")?.into_iter().next().ok_or_else(|| "no status".to_string());
        let mut send = |path: &Path, hash: &str, size: u64| send_bundle(c, node, p, path, hash, size);
        push_one(node, &status, p, bundles, &mut fresh, &mut send, out)?;
    }
    Ok(false)
}

/// The branches whose `refs/devhub/pushed/<branch>` a node keeps no longer: every pushed ref of
/// `repo` but work, main, the branches pushed now and the open lanes (`open`: the lanes round's).
fn stale_pushed(status: &str, repo: &str, open: &HashSet<String>, pushes: &[Push]) -> Vec<String> {
    let Ok(v) = makepad_strict_json::parse(status.as_bytes()) else { return Vec::new() };
    let Some(refs) = v.get("repos").and_then(|r| r.get(repo)).and_then(|r| r.get("refs")).and_then(|a| a.as_arr()) else { return Vec::new() };
    refs.iter()
        .filter_map(|r| r.get("ref")?.as_str()?.strip_prefix(super::git::PUSHED).map(str::to_string))
        .filter(|b| valid_branch(b) && b != "work" && b != "main" && !open.contains(b) && !pushes.iter().any(|p| p.repo == repo && p.branch == *b))
        .collect()
}

/// Has `node` drop the pushed refs of lanes that landed or went away (once the lanes round of this
/// process knows which are open): a store's ref list is read on every push and holds no state of
/// its own. A node that does not know the word yet keeps its refs until it is synced.
fn prune_stale(c: &Client, node: &str, status: &str, pushes: &[Push], out: &mut dyn FnMut(&str, &str)) {
    for repo in ["makepad", "commercial"] {
        let Some(open) = super::lanes::open_branches(repo) else { return };
        let stale = stale_pushed(status, repo, &open, pushes);
        // orders stay short lines
        for chunk in stale.chunks(64) {
            let r = sign::sign(&format!("prune {repo} {}", chunk.join(" "))).and_then(|o| ask(c, node, "sync", &format!("prune {o}")));
            match r.map(|l| l.into_iter().find(|l| is_err(l))) {
                Ok(None) => out(node, &format!("{repo}: dropped {} pushed ref(s) of landed or gone lanes", chunk.len())),
                Ok(Some(e)) | Err(e) => {
                    out(node, &format!("{repo}: pushed refs kept: {e}"));
                    return;
                }
            }
        }
    }
}

/// A device's store: the files that differ from its rev (all files under its prefixes on a first
/// push), read from git here, sent as a file tree over `sync-files`.
fn push_files(c: &Client, node: &str, status: &str, p: &Push, out: &mut dyn FnMut(&str, &str)) -> Result<(), String> {
    let v = makepad_strict_json::parse(status.as_bytes()).map_err(|_| "a bad status")?;
    let r = v.get("repos").and_then(|r| r.get(&p.repo));
    let from = r.and_then(|r| r.get("checkout")).and_then(|c| c.as_str()).map(str::to_string);
    let prefixes: Vec<String> = r.and_then(|r| r.get("prefixes")).and_then(|a| a.as_arr()).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
    if from.as_deref() == Some(p.sha.as_str()) {
        out(node, &format!("{} {} {}: already there", p.repo, p.branch, &p.sha[..10]));
        return Ok(());
    }
    let changes = tree_changes(&p.dir, from.as_deref(), &p.sha, &prefixes)?;
    let payload = super::files::encode(&changes)?;
    let mut h = makepad_network::digest::Sha256::new();
    h.update(&payload);
    let order = sign::sign(&format!("files {} {} {} {} {}", p.repo, from.as_deref().unwrap_or("-"), p.sha, sign::hex(&h.finalise()), payload.len()))?;
    let ch = c.open("route", &format!("{node} sync-files")).map_err(|e| e.to_string())?;
    ch.send(order.into_bytes()).map_err(|e| e.to_string())?;
    for chunk in payload.chunks(256 << 10) {
        ch.send(chunk.to_vec()).map_err(|e| e.to_string())?;
    }
    loop {
        match ch.recv() {
            Some(makepad_remote::Event::Data(d)) => {
                let text = String::from_utf8_lossy(&d).into_owned();
                if let Some(l) = text.lines().find(|l| !l.starts_with("{\"end\":") && !l.is_empty()) {
                    out(node, &format!("{} {} {}: {} files -> store {l}", p.repo, p.branch, &p.sha[..10], changes.len()));
                    return if is_err(l) { Err(l.to_string()) } else { Ok(()) };
                }
            }
            Some(makepad_remote::Event::Opened(_)) => {}
            Some(makepad_remote::Event::Closed(_, why)) => return Err(why),
            None => return Err("the hub connection ended".into()),
        }
    }
}

/// The changes from `from` (None: nothing) to `to` under `prefixes` (empty: everything).
pub(super) fn tree_changes(repo: &Path, from: Option<&str>, to: &str, prefixes: &[String]) -> Result<Vec<super::files::Change>, String> {
    let mut args: Vec<String> = match from {
        Some(f) => {
            if git(repo, &["merge-base", "--is-ancestor", f, to]).is_err() {
                return Err(format!("the device holds {}, which is not an ancestor of {}", &f[..f.len().min(10)], &to[..10]));
            }
            vec!["diff".into(), "--name-status".into(), "--no-renames".into(), "-z".into(), f.into(), to.into()]
        }
        None => vec!["ls-tree".into(), "-r".into(), "-z".into(), "--name-only".into(), to.into()],
    };
    args.push("--".into());
    args.extend(prefixes.iter().cloned());
    let out = crate::git_exec::command().arg("-C").arg(repo).args(&args).stdin(Stdio::null()).output().map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!("git {}: {}", args[0], proto::clean(String::from_utf8_lossy(&out.stderr).trim(), 300)));
    }
    let fields: Vec<String> = out.stdout.split(|b| *b == 0).filter(|f| !f.is_empty()).map(|f| String::from_utf8_lossy(f).into_owned()).collect();
    let mut wanted: Vec<(String, bool)> = Vec::new();
    if from.is_some() {
        for pair in fields.chunks(2) {
            if let [st, path] = pair {
                wanted.push((path.clone(), st.starts_with('D')));
            }
        }
    } else {
        wanted.extend(fields.into_iter().map(|p| (p, false)));
    }
    // the contents of every written file through one `cat-file --batch`
    let mut child = crate::git_exec::command().arg("-C").arg(repo).args(["cat-file", "--batch"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| format!("git: {e}"))?;
    let mut input = String::new();
    for (path, deleted) in &wanted {
        if !deleted {
            input.push_str(&format!("{to}:{path}\n"));
        }
    }
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        use std::io::Write;
        let _ = stdin.write_all(input.as_bytes());
    });
    let mut stdout = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut stdout).map_err(|e| e.to_string())?;
    let _ = writer.join();
    let _ = child.wait();
    let mut rest = &stdout[..];
    let mut changes = Vec::new();
    for (path, deleted) in wanted {
        if deleted {
            changes.push((path, None));
            continue;
        }
        let nl = rest.iter().position(|b| *b == b'\n').ok_or("cat-file: short output")?;
        let head = String::from_utf8_lossy(&rest[..nl]).into_owned();
        rest = &rest[nl + 1..];
        let mut w = head.split(' ');
        let (kind, size) = (w.nth(1).unwrap_or(""), w.next().and_then(|s| s.parse::<usize>().ok()));
        let Some(size) = size.filter(|_| kind == "blob") else {
            // a submodule or a symlink-free tree entry that is not a blob: skipped
            continue;
        };
        changes.push((path, Some(rest[..size].to_vec())));
        rest = &rest[size + 1..];
    }
    Ok(changes)
}

/// For leases (DESIGN §11): makes sure `node`'s store holds commit `sha` (pinned from `branch`
/// when the lease was ordered) of the repo at `dir` (`repo`: makepad, or a nested repository's
/// name), pushing a signed bundle when it does not; moves no checkout. Returns the commit. The
/// lease then makes its worktree from the node's store ([`super::store_dir`]).
pub fn ensure_rev(control: &Client, node: &str, repo: &str, dir: &Path, branch: &str, sha: &str) -> Result<String, String> {
    if !super::git::valid_repo(repo) {
        return Err(format!("no repo `{repo}`"));
    }
    if !valid_branch(branch) || !valid_sha(sha) {
        return Err(format!("`{branch}@{sha}` is not branch@sha"));
    }
    let oid = ObjectId::from_hex(sha).map_err(|e| format!("{sha}: {e}"))?;
    if Known::with(dir, |k, repo| k.time(repo, &oid))?.is_none() {
        return Err(format!("{}: no commit {sha}", dir.display()));
    }
    let p = Push { repo: repo.to_string(), dir: dir.to_path_buf(), branch: branch.to_string(), sha: sha.to_string() };
    let bundles = Bundles::default();
    let r = push_to(control, node, std::slice::from_ref(&p), &bundles, None, &mut |n, l| println!("{n} {l}"));
    bundles.remove_all();
    r.map(|_| p.sha)
}

fn flag<'a>(args: &'a [&'a str], name: &str) -> Option<&'a str> {
    args.iter().position(|a| *a == name).and_then(|i| args.get(i + 1).copied())
}

/// A negative answer from the worker applies only to these two commits of this
/// repository. An unrelated landing changes the rest of the deployment pin.
#[derive(Clone, Debug, PartialEq)]
struct RefusedMove {
    repo: String,
    from: String,
    to: String,
}

fn synced_base(status: &str, name: &str, shown: Option<&str>) -> Option<String> {
    let status = makepad_strict_json::parse(status.as_bytes()).ok()?;
    let store = status.get("repos")?.get(name)?;
    let checkout = store.get("checkout").and_then(|v| v.as_str());
    let refs = store.get("refs")?.as_arr()?;
    let mut synced = refs.iter().filter(|r| r.get("ref").and_then(|v| v.as_str()) == Some(super::git::SYNCED_REF));
    let base = match synced.next() {
        Some(r) => r.get("sha")?.as_str()?,
        None => checkout?,
    };
    if synced.next().is_some() || !valid_sha(base) { return None; }
    if let Some(shown) = shown {
        if shown != base && shown != &base[..10] { return None; }
        // A refusal abbreviates its commits. Never infer one from an ambiguous prefix.
        let mut known = refs.iter().filter_map(|r| r.get("sha")?.as_str()).chain(checkout);
        if known.any(|sha| sha != base && valid_sha(sha) && sha.starts_with(shown)) { return None; }
    }
    Some(base.to_string())
}

impl RefusedMove {
    fn read<'a>(line: &str, target: impl FnOnce(&str) -> Option<&'a str>, status: impl FnOnce() -> Option<String>) -> Option<Self> {
        let response = makepad_strict_json::parse(line.as_bytes()).ok()?;
        let error = response.get("err")?.as_str()?;
        let pair = error.strip_prefix("sync: apply refused: ")?.strip_suffix(" is not a fast-forward")?;
        let (repo, pair) = pair.split_once(' ')?;
        let (from, to) = pair.split_once(" -> ")?;
        let full = target(repo)?;
        if !valid_sha(full) || (to != full && to != &full[..10]) || !matches!(from.len(), 10 | 40) || !from.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let from = synced_base(&status()?, repo, Some(from))?;
        Some(Self { repo: repo.into(), from, to: full.into() })
    }

    fn reason(&self) -> String {
        format!("deployment refused for {} {} -> {} (not a fast-forward). Check sync status and reconcile the histories. Lease work remains available", self.repo, &self.from[..10], &self.to[..10])
    }
}

/// One refusal per worker. Only automatic builds consult it. A manual push
/// always reaches the authoritative check, as do the leases' own bundles.
#[derive(Default)]
pub(super) struct Refusals(Mutex<BTreeMap<String, RefusedMove>>);

impl Refusals {
    fn remember(&self, node: &str, refused: RefusedMove) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).insert(node.into(), refused);
    }

    fn check(&self, node: &str, pushes: &[Push], status: &str) -> Option<String> {
        let refused = self.0.lock().unwrap_or_else(|e| e.into_inner()).get(node).cloned()?;
        // Use the live store reply already fetched for this push, never a
        // possibly stale scheduler snapshot. Parse it outside the lock.
        if let Some(p) = pushes.iter().find(|p| p.repo == refused.repo && p.sha == refused.to) {
            if synced_base(status, &p.repo, None).as_ref() == Some(&refused.from)
                && !(p.repo == "makepad" && crate::gitread::Pass::default().retired_holds(&p.dir, &refused.from) == Some(true))
            {
                return Some(refused.reason());
            }
        }
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if entries.get(node) == Some(&refused) { entries.remove(node); }
        None
    }

    pub(super) fn contains(&self, node: &str) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).contains_key(node)
    }

    pub(super) fn holds(&self, behind: &[String], todo: &[String], deploys: &BTreeMap<String, String>, holding: &mut BTreeMap<String, String>) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).retain(|n, r| {
            if !behind.contains(n) || !deploys.contains_key(n) { return false; }
            // A timed pin or an unproven tip takes precedence for this round only.
            if todo.contains(n) { holding.insert(n.clone(), r.reason()); }
            true
        });
    }
}

/// Only a verified retired chain in the main repository may be repointed.
fn retired_refusal(repo: &Path, line: &str, target: &str, status: impl FnOnce() -> Option<String>) -> Option<&'static str> {
    let r = RefusedMove::read(line, |name| (name == "makepad").then_some(target), status)?;
    (crate::gitread::Pass::default().retired_holds(repo, &r.from) == Some(true)).then_some("makepad")
}

/// What a building apply does about its box's deployment-build room.
pub(super) enum RoomNow {
    /// it builds under this room, released once its node answers
    Built(crate::orch::roll::DeployRoom),
    /// it builds under a room its caller holds, on these jobs
    Held(Option<u32>),
    /// its tree moves alone: its room waits in line, and the box builds once it is granted
    Tree,
    /// a bench box whose room waits in line: its tree moves with its build, once it is granted
    InLine,
    /// timed work on the box goes first: it waits for the gap after
    Waits,
}

/// How a building apply gets its box's room: (node, its wait lines' sink).
pub(super) type RoomFor<'a> = dyn Fn(&str, &mut dyn FnMut(&str)) -> Result<RoomNow, String> + Sync + 'a;

pub(super) struct AutoBuild<'a> {
    pub room: &'a RoomFor<'a>,
    pub refused: &'a Refusals,
}

/// `follow`: the repositories to move, each with its branch (makepad first, [`super::followed`]);
/// `at`: the commits to move to (a timed ask's pin, [`crate::lease::Pin::key`]) in place of the
/// branches' tips; the branches name them on the node. `auto`: how a building apply gets its
/// box's room (None: it waits in line for it, [`crate::orch::roll::deploy_build_room`]).
pub(super) fn push_and_apply(c: &Client, repo: &Path, follow: &[(String, String)], at: Option<&str>, nodes: &[String], build: &str, restart: &str, prewarm: bool, extra: &str, auto: Option<&AutoBuild>, out: &mut dyn FnMut(&str, &str)) -> i32 {
    let mut pushes = Vec::new();
    let pinned = at.map(|a| crate::lease::Pin::parse(a).ok_or_else(|| format!("`{a}` is no pin (`<makepad sha>[,<name>=<sha>]...`)")));
    for (name, branch) in follow {
        let dir = if name == "makepad" { repo.to_path_buf() } else { repo.join(crate::nested::dir(name)) };
        // a pin that names none of a nested repository other than the paired one leaves it where
        // it is (a timed ask's pin names the repositories its run reads)
        if pinned.as_ref().is_some_and(|p| p.as_ref().is_ok_and(|p| name != "makepad" && name != crate::state::PAIRED && !p.nested.contains_key(name))) {
            continue;
        }
        let pin = pinned.as_ref().map(|p| {
            let p = p.as_ref().map_err(String::clone)?;
            let sha = if name == "makepad" { Some(p.makepad.clone()) } else { p.nested.get(name).cloned() };
            sha.ok_or_else(|| format!("`{}` names no {name} commit", at.unwrap_or("")))
        });
        match pin.unwrap_or_else(|| branch_sha(&dir, branch)) {
            Ok(sha) => pushes.push(Push { repo: name.clone(), dir, branch: branch.clone(), sha }),
            Err(e) => {
                for n in nodes {
                    out(n, &format!("{{\"err\":{}}}", makepad_remote::json_str(&e)));
                }
                return 2;
            }
        }
    }
    let revs: String = pushes.iter().map(|p| format!(" {}={}", p.repo, p.sha)).collect();
    for p in &pushes {
        out("", &format!("pushing {} {} {}", p.repo, p.branch, &p.sha[..10]));
    }
    let bundles = Bundles::default();
    // 1. bundles to every node, in parallel (the watcher passes just one node)
    let results = std::thread::scope(|s| {
        let (tx, rx) = std::sync::mpsc::channel();
        let hs: Vec<_> = nodes.iter().map(|n| {
            let (pushes, bundles) = (&pushes, &bundles);
            let tx = tx.clone();
            (n, s.spawn(move || push_to(c, n, pushes, bundles, auto.map(|a| a.refused), &mut |n, l| { let _ = tx.send((n.to_string(), l.to_string())); })))
        }).collect();
        drop(tx);
        for (n, l) in rx {
            out(&n, &l);
        }
        hs.into_iter().map(|(n, h)| (n, h.join().unwrap_or_else(|_| Err("panicked".into())))).collect::<Vec<_>>()
    });
    bundles.remove_all();
    let mut code = 0;
    let mut ready = Vec::new();
    for (n, r) in results {
        match r {
            Ok(false) => ready.push(n),
            Ok(true) => {}
            Err(e) => {
                out(n, &format!("{{\"err\":{}}}", makepad_remote::json_str(&e)));
                code = 1;
            }
        }
    }
    // 2. apply, keeping the node's fast-forward check and restart policy. One that builds holds its
    // box's deployment-build room until its node answers: the prebuild is charged and queues like
    // any build ([`crate::orch::roll::deploy_build_room`]), on the jobs of its grant
    let words = |build: &str| format!("apply{revs} build={build} restart={restart}{}{extra}", if prewarm { " prewarm=on" } else { "" });
    let makepad_target = pushes.iter().find(|p| p.repo == "makepad").map(|p| p.sha.as_str());
    let answers = std::thread::scope(|s| {
        let (tx, rx) = std::sync::mpsc::channel::<(String, String)>();
        let hs: Vec<_> = ready.into_iter().map(|n| {
            let (words, tx, pushes) = (&words, tx.clone(), &pushes);
            (n, s.spawn(move || -> Result<Vec<String>, String> {
                let mut waits = |l: &str| { let _ = tx.send((String::new(), format!("{n}: {l}"))); };
                let room = match build {
                    "on" => match auto {
                        Some(a) => (a.room)(n, &mut waits)?,
                        None => crate::orch::roll::deploy_build_room(repo, n, &mut waits, &|| false)?.map_or(RoomNow::Waits, RoomNow::Built),
                    },
                    _ => RoomNow::Tree,
                };
                let (words, _room) = match room {
                    RoomNow::Waits => return Ok(vec![format!("{{\"err\":\"waits: timed work runs or waits at {n}: its deployment builds in the gap after it\"}}")]),
                    RoomNow::InLine => return Ok(vec![format!("{{\"err\":\"waits: {n} is a bench box: its tree moves with its build, once its deployment-build room waiting in line is granted\"}}")]),
                    RoomNow::Tree => (words("off"), None),
                    RoomNow::Held(jobs) => (with_jobs(words("on"), jobs), None),
                    RoomNow::Built(room) => (with_jobs(words("on"), room.jobs()), Some(room)),
                };
                // the lanes whose timed series keep their last build through the retire the move
                // starts there (a hub before it reads this as a disk look: it frees nothing above its floor)
                let keep = crate::lease::master::series_keep();
                let _ = ask(c, n, "disk", &format!("series-keep {}", if keep.is_empty() { "-".to_string() } else { keep.join(",") }));
                let order = sign::sign(&words)?;
                let answer = ask(c, n, "sync", &format!("apply {order}"))?;
                let repoint = makepad_target.and_then(|target| answer.iter().find_map(|l| {
                    retired_refusal(repo, l, target, || ask(c, n, "sync", "status").ok()?.into_iter().next())
                }));
                let answer = if let Some(repoint) = repoint {
                    let order = sign::sign(&format!("{words} repoint={repoint}"))?;
                    ask(c, n, "sync", &format!("apply {order}"))?
                } else { answer };
                if let Some(a) = auto {
                    let target = |name: &str| pushes.iter().find(|p| p.repo == name).map(|p| p.sha.as_str());
                    if let Some(r) = answer.iter().find_map(|l| RefusedMove::read(l, target, || ask(c, n, "sync", "status").ok()?.into_iter().next())) {
                        a.refused.remember(n, r);
                    }
                }
                Ok(answer)
            }))
        }).collect();
        drop(tx);
        for (n, l) in rx {
            out(&n, &l);
        }
        hs.into_iter().map(|(n, h)| (n, h.join().unwrap_or_else(|_| Err("panicked".into())))).collect::<Vec<_>>()
    });
    for (n, r) in answers {
        match r {
            Ok(lines) => for l in lines {
                code |= is_err(&l) as i32;
                out(n, &l);
            },
            Err(e) => {
                out(n, &format!("{{\"err\":{}}}", makepad_remote::json_str(&e)));
                code = 1;
            }
        }
    }
    code
}

/// An apply order's words with the jobs of its room's grant (`deploy-jobs`).
fn with_jobs(words: String, jobs: Option<u32>) -> String {
    match jobs {
        Some(j) => format!("{words} jobs={j}"),
        None => words,
    }
}

fn sync_push(c: &Client, args: &[&str]) -> i32 {
    let Some(spec) = args.first() else {
        eprintln!("{HELP}");
        return 2;
    };
    let repo = match flag(args, "--repo") {
        Some(r) => PathBuf::from(r),
        None => match git(&std::env::current_dir().unwrap_or_default(), &["rev-parse", "--show-toplevel"]) {
            Ok(t) => PathBuf::from(t),
            Err(e) => {
                eprintln!("makepad devhub sync: {e} (run it in the makepad checkout, or --repo <dir>)");
                return 2;
            }
        },
    };
    let mut pushes = Vec::new();
    let mut add = |repo_name: &str, dir: PathBuf, branch: &str| match branch_sha(&dir, branch) {
        Ok(sha) => {
            pushes.push(Push { repo: repo_name.to_string(), dir, branch: branch.to_string(), sha });
            Ok(())
        }
        Err(e) => Err(e),
    };
    if let Err(e) = add("makepad", repo.clone(), flag(args, "--makepad").unwrap_or("work")) {
        eprintln!("makepad devhub sync: {e}");
        return 2;
    }
    if !args.contains(&"--no-commercial") {
        if let Err(e) = add("commercial", repo.join("apps").join("commercial"), flag(args, "--commercial").unwrap_or("main")) {
            eprintln!("makepad devhub sync: {e} (or --no-commercial)");
            return 2;
        }
    }
    // each other followed nested repository at the branch its checkout is on, as the auto-sync
    // moves them: commercial read Fab in a makepad/apps a push left behind (11-22)
    for (name, branch) in crate::nested::branches(&repo).into_iter().filter(|(n, _)| n != crate::state::PAIRED) {
        if let Err(e) = add(&name, repo.join(crate::nested::dir(&name)), &branch) {
            eprintln!("makepad devhub sync: {e}");
            return 2;
        }
    }
    let nodes = match nodes(c, spec) {
        Ok(n) if !n.is_empty() => n,
        Ok(_) => {
            eprintln!("makepad devhub sync: no nodes");
            return 2;
        }
        Err(e) => {
            eprintln!("makepad devhub sync: {e}");
            return 2;
        }
    };
    let build = flag(args, "--build").unwrap_or("on");
    let restart = flag(args, "--restart").unwrap_or("none");
    if !matches!(restart, "none" | "auto" | "wm" | "apps") || !matches!(build, "on" | "off") {
        eprintln!("{HELP}");
        return 2;
    }
    let mut out = |n: &str, l: &str| {
        if n.is_empty() { println!("{l}"); } else { println!("{n} {l}"); }
    };
    let Some(session) = flag(args, "--session") else {
        let follow: Vec<(String, String)> = pushes.iter().map(|p| (p.repo.clone(), p.branch.clone())).collect();
        return push_and_apply(c, &repo, &follow, None, &nodes, build, restart, args.contains(&"--prewarm"), "", None, &mut out);
    };
    let revs: String = pushes.iter().map(|p| format!(" {}={}", p.repo, p.sha)).collect();
    for p in &pushes {
        out("", &format!("pushing {} {} {}", p.repo, p.branch, &p.sha[..10]));
    }
    let bundles = Arc::new(Bundles::default());
    let pushes = Arc::new(pushes);
    // 1. bundles to every node, in parallel
    let results: Vec<(String, Result<bool, String>)> = std::thread::scope(|s| {
        let hs: Vec<_> = nodes.iter().map(|n| {
            let (pushes, bundles, n2) = (pushes.clone(), bundles.clone(), n.clone());
            let c = c.clone();
            (n.clone(), s.spawn(move || push_to(&c, &n2, &pushes, &bundles, None, &mut |n, l| out(n, l))))
        }).collect();
        hs.into_iter().map(|(n, h)| (n, h.join().unwrap_or_else(|_| Err("panicked".into())))).collect()
    });
    bundles.remove_all();
    let mut code = 0;
    let ready: Vec<String> = results
        .into_iter()
        .filter_map(|(n, r)| match r {
            Ok(false) => Some(n),
            Ok(true) => None,
            Err(e) => {
                out(&n, &format!("{{\"err\":{}}}", makepad_remote::json_str(&e)));
                code = 1;
                None
            }
        })
        .collect();
    // 2. apply at one session tick
    // `<node>/<pid>[:<arg>]`: `{}` in the tick command is the JIT's own arg (its probe id)
    let jits: Vec<_> = session.split(',').filter_map(|j| {
        let (j, arg) = j.split_once(':').map_or((j, ""), |(a, b)| (a, b));
        let (n, p) = j.split_once('/')?;
        Some((n.to_string(), p.split('#').last()?.parse::<u32>().ok()?, arg.to_string()))
    }).collect();
    let Some(tick_cmd) = flag(args, "--tick") else {
        eprintln!("makepad devhub sync: --session needs --tick '<inspect command that answers the tick>'");
        return 2;
    };
    let lead: u64 = flag(args, "--lead").and_then(|l| l.parse().ok()).unwrap_or(180);
    let hexcmd = |arg: &str| sign::hex(tick_cmd.replace("{}", arg).as_bytes());
    let mut ticks = Vec::new();
    for (n, pid, arg) in &jits {
        match ask(c, n, "sync", &format!("tick {pid} {}", hexcmd(arg))).map(|l| l.into_iter().next().unwrap_or_default()) {
            Ok(l) if !is_err(&l) => match super::jits::tick_of(&l) {
                Some(t) => ticks.push(t),
                None => {
                    out(n, &l);
                    return 1;
                }
            },
            Ok(l) => {
                out(n, &l);
                return 1;
            }
            Err(e) => {
                out(n, &format!("{{\"err\":{}}}", makepad_remote::json_str(&e)));
                return 1;
            }
        }
    }
    let at = ticks.iter().max().copied().unwrap_or(0) + lead;
    let id = format!("s{}", proto::wall_ms() % 1_000_000_000);
    out("", &format!("session {id}: ticks {ticks:?}: every Relax app patches at tick {at}"));
    let orders: Vec<(String, String)> = jits.iter().filter(|(n, _, _)| ready.contains(n)).map(|(n, pid, arg)| (n.clone(), format!("apply{revs} build={build} restart={restart} session={id} at={at} jit={pid} tickcmd={}", hexcmd(arg)))).collect();
    let answers: Vec<(String, Result<Vec<String>, String>)> = std::thread::scope(|s| {
        let hs: Vec<_> = orders.iter().map(|(n, words)| {
            let c = c.clone();
            (n.clone(), s.spawn(move || -> Result<Vec<String>, String> {
                let order = sign::sign(words)?;
                ask(&c, n, "sync", &format!("apply {order}"))
            }))
        }).collect();
        hs.into_iter().map(|(n, h)| (n, h.join().unwrap_or_else(|_| Err("panicked".into())))).collect()
    });
    for (n, r) in answers {
        match r {
            Ok(lines) => for l in lines {
                code |= is_err(&l) as i32;
                out(&n, &l);
            },
            Err(e) => {
                out(&n, &format!("{{\"err\":{}}}", makepad_remote::json_str(&e)));
                code = 1;
            }
        }
    }
    code
}

/// `launch` arguments as the node's `launch` line: (node, words). Flags go anywhere before the
/// app: `--lease L3`, `--lease=L3` and `lease=L3` are one flag; without one, `DEVHUB_LEASE`
/// (what `devhub lease` prints to export) is used.
fn launch_words(args: &[&str]) -> Result<(String, String), String> {
    let mut node = None;
    let mut lease = None;
    let mut words = vec!["launch".to_string()];
    let mut i = 0;
    let mut app = false;
    while i < args.len() {
        let w = args[i];
        if app {
            words.push(w.to_string());
        } else {
            match w {
                "--visible" => words.push("visible".into()),
                "--hidden" => words.push("hidden".into()),
                "--lan" => words.push("lan".into()),
                "--release" => words.push("release".into()),
                "--lease" => {
                    i += 1;
                    lease = Some(args.get(i).ok_or("--lease needs a lease id")?.to_string());
                }
                "--" => {}
                w if w.starts_with("--lease=") => lease = Some(w["--lease=".len()..].to_string()),
                w if w.starts_with("lease=") => lease = Some(w["lease=".len()..].to_string()),
                w if w.starts_with("--") => return Err(format!("unknown flag `{w}`")),
                w if node.is_none() => node = Some(w.to_string()),
                // K=V env words, then the app and its args
                w => {
                    app = !(w.contains('=') && w.split('=').next().is_some_and(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')));
                    words.push(w.to_string());
                }
            }
        }
        i += 1;
    }
    let node = node.ok_or("which node?")?;
    if !app {
        return Err("which app?".into());
    }
    let lease = lease.or_else(|| std::env::var("DEVHUB_LEASE").ok().filter(|l| !l.is_empty())).ok_or("needs a write lease: --lease <id> (take one with `makepad devhub lease screen --node <node>`)")?;
    words.insert(1, format!("lease={lease}"));
    Ok((node, words.join(" ")))
}

/// `<node>/<pid>` or `<node>/<app>#<pid>`.
fn jit_id(s: &str) -> Option<(String, u32)> {
    let (n, rest) = s.split_once('/')?;
    Some((n.to_string(), rest.rsplit('#').next()?.parse().ok()?))
}

pub fn main(args: &[&str]) -> Option<i32> {
    let verb = *args.first()?;
    if let Some(code) = super::lanes::cli(args) {
        return Some(code);
    }
    if !matches!(verb, "sync" | "autosync" | "launch" | "show" | "dock" | "open" | "stop" | "launched" | "launch-log" | "wm-restart" | "rebuild" | "restart" | "put") {
        return None;
    }
    // only `show <node> <app>` is a launcher's: `show <app>` is the master's, `show <event id>` the inbox's
    if verb == "show" && args.len() != 3 {
        return None;
    }
    if args.len() < 2 {
        println!("{HELP}");
        return Some(2);
    }
    // Last successful applies remain readable when the master is stopped.
    if let ("autosync", ["status"]) = (verb, &args[1..]) {
        return Some(match std::fs::read_to_string(proto::home().join("autosync.state")) {
            Ok(text) => { print!("{text}"); 0 }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => { println!("no auto-sync state yet"); 0 }
            Err(e) => { eprintln!("makepad devhub autosync: {e}"); 1 }
        });
    }
    // the dock's app on this machine, from its own shell: no hub, no master
    if let ("open", [app]) = (verb, &args[1..]) {
        return Some(match super::launch::show(app, false) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("makepad devhub open: {e}");
                1
            }
        });
    }
    let c = match control() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("makepad devhub: {e}");
            return Some(2);
        }
    };
    let out = |node: &str, r: Result<Vec<String>, String>| match r {
        Ok(l) => print_lines(node, &l),
        Err(e) => {
            eprintln!("makepad devhub: {node}: {e}");
            2
        }
    };
    Some(match (verb, &args[1..]) {
        ("autosync", ["holds"]) => out("master", ask_local(&c, "autosync", "holds")),
        ("sync", ["status", rest @ ..]) => {
            let ns = if rest.is_empty() { nodes(&c, "all") } else { Ok(rest.iter().map(|s| s.to_string()).collect()) };
            match ns {
                Ok(ns) => ns.iter().map(|n| out(n, ask(&c, n, "sync", "status"))).fold(0, |a, b| a | b),
                Err(e) => {
                    eprintln!("makepad devhub: {e}");
                    2
                }
            }
        }
        ("sync", ["push", rest @ ..]) => sync_push(&c, rest),
        ("sync", ["now"]) => match ask_local(&c, "autosync", &format!("now {}", proto::wall_ms())) {
            Ok(lines) => print_lines("master", &lines),
            Err(e) => {
                eprintln!("makepad devhub sync now: {e}");
                2
            }
        },
        ("wm-restart", [node]) => match sign::sign("wm-restart") {
            Ok(order) => out(node, ask(&c, node, "sync", &format!("wm-restart {order}"))),
            Err(e) => {
                eprintln!("makepad devhub: {e}");
                2
            }
        },
        ("launch", rest) => match launch_words(rest) {
            Ok((node, words)) => out(&node, ask(&c, &node, "launch", &words)),
            Err(e) => {
                eprintln!("makepad devhub launch: {e}\n{HELP}");
                2
            }
        },
        ("restart", [id]) => match jit_id(id) {
            Some((n, pid)) => out(&n, ask(&c, &n, "launch", &format!("relaunch {pid}"))),
            None => {
                eprintln!("makepad devhub restart <node>/<pid>");
                2
            }
        },
        ("rebuild", [node, what @ ..]) => {
            let restart = match what {
                [] => "auto",
                ["wm"] => "wm",
                ["apps"] => "apps",
                _ => {
                    eprintln!("makepad devhub rebuild <node,...|all> [wm|apps]");
                    return Some(2);
                }
            };
            sync_push(&c, &[node, "--build", "on", "--restart", restart])
        }
        ("stop", [id]) => match jit_id(id) {
            Some((n, pid)) => out(&n, ask(&c, &n, "launch", &format!("stop {pid}"))),
            None => {
                eprintln!("makepad devhub stop <node>/<pid>");
                2
            }
        },
        ("launched", [node]) => out(node, ask(&c, node, "launch", "list")),
        ("show", [node, app]) => out(node, ask(&c, node, "launch", &format!("show {app}"))),
        ("dock", [node]) => out(node, ask(&c, node, "launch", "dock")),
        ("dock", [node, own]) if *own == "own" => out(node, ask(&c, node, "launch", "dock own")),
        ("dock", [node, add, apps @ ..]) if *add == "add" => out(node, ask(&c, node, "launch", &format!("dock add {}", apps.join(" ")))),
        // an entry's path goes as `b64:<path>`: the line's words split at spaces, which a title has
        ("dock", [node, remove, apps @ ..]) if *remove == "remove" && !apps.is_empty() => {
            let words: Vec<String> = apps.iter().map(|a| if a.contains('/') { format!("b64:{}", makepad_network::digest::base64_encode(a.as_bytes())) } else { a.to_string() }).collect();
            out(node, ask(&c, node, "launch", &format!("dock remove {}", words.join(" "))))
        }
        ("put", [node, src, dest, rest @ ..]) if matches!(rest, [] | ["--replace"]) => match super::put::put(&c, node, Path::new(src), dest, !rest.is_empty()) {
            Ok((files, bytes, kept)) => {
                println!("{node} put {files} files ({:.1} MB) into local/{dest}{}", bytes as f64 / 1048576.0, kept.map_or(String::new(), |k| format!("; what it held is kept as {k}")));
                0
            }
            Err(e) => {
                eprintln!("makepad devhub put: {node}: {e}");
                2
            }
        },
        ("launch-log", [id, rest @ ..]) => match jit_id(id).map(|(n, pid)| (n, pid.to_string())).or_else(|| id.split_once('/').map(|(n, app)| (n.to_string(), app.to_string()))) {
            Some((n, which)) => out(&n, ask(&c, &n, "launch", &format!("log {which} {}", rest.first().unwrap_or(&"40")))),
            None => {
                eprintln!("makepad devhub launch-log <node>/<pid|app> [n]");
                2
            }
        },
        _ => {
            eprintln!("{HELP}");
            2
        }
    })
}

#[cfg(test)]
mod tests {
    /// The master's side of a device push, from a real git repo: a first push is the tree under
    /// the prefixes, the next one the diff (writes and deletes).
    #[test]
    fn tree_changes_from_git() {
        let d = std::env::temp_dir().join(format!("devhub-sync-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("apps/game")).unwrap();
        std::fs::create_dir_all(d.join("other")).unwrap();
        let g = |args: &[&str]| super::git(&d, &[&["-c", "user.name=t", "-c", "user.email=t@t"], args].concat()).unwrap();
        g(&["init", "-q", "-b", "work"]);
        std::fs::write(d.join("apps/game/a.rs"), "a1").unwrap();
        std::fs::write(d.join("apps/game/b.rs"), "b1").unwrap();
        std::fs::write(d.join("other/x.rs"), "x").unwrap();
        g(&["add", "."]);
        g(&["commit", "-q", "-m", "1"]);
        let one = g(&["rev-parse", "HEAD"]);
        std::fs::write(d.join("apps/game/a.rs"), "a2").unwrap();
        std::fs::remove_file(d.join("apps/game/b.rs")).unwrap();
        std::fs::write(d.join("other/x.rs"), "y").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", "2"]);
        let two = g(&["rev-parse", "HEAD"]);
        let pre = vec!["apps/game".to_string()];
        let first = super::tree_changes(&d, None, &one, &pre).unwrap();
        assert_eq!(first, vec![("apps/game/a.rs".to_string(), Some(b"a1".to_vec())), ("apps/game/b.rs".to_string(), Some(b"b1".to_vec()))]);
        let next = super::tree_changes(&d, Some(&one), &two, &pre).unwrap();
        assert_eq!(next, vec![("apps/game/a.rs".to_string(), Some(b"a2".to_vec())), ("apps/game/b.rs".to_string(), None)]);
        assert!(super::tree_changes(&d, Some(&two), &one, &pre).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The gate race: a lease pins `rc-x@<sha>` at order time, then another landing moves `rc-x`
    /// before the master bundles it. The bundle still holds exactly the pinned commit (the node's
    /// check "the bundle's rc-x is .., the order names .." passes), on the user repo nothing is
    /// written, and the pin itself comes from the CLI's rev parsing.
    #[test]
    fn a_moved_branch_ships_the_pinned_commit() {
        let d = std::env::temp_dir().join(format!("devhub-sync-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("apps/commercial")).unwrap();
        let g = |dir: &std::path::Path, args: &[&str]| super::git(dir, &[&["-c", "user.name=t", "-c", "user.email=t@t"], args].concat()).unwrap();
        let c = d.join("apps/commercial");
        for r in [&d, &c] {
            g(r, &["init", "-q", "-b", "main"]);
            std::fs::write(r.join("f"), "1").unwrap();
            g(r, &["add", "f"]);
            g(r, &["commit", "-q", "-m", "1"]);
        }
        g(&d, &["branch", "rc-x"]);
        let spec = crate::lease::pin_revs(&d, "rc-x,commercial=main").unwrap();
        let (mk, nested) = crate::lease::parse_pinned(&spec).unwrap();
        assert_eq!((mk.branch.as_str(), mk.sha.as_str()), ("rc-x", g(&d, &["rev-parse", "rc-x"]).as_str()));
        assert_eq!((nested[0].0.as_str(), nested[0].1.sha.clone()), ("commercial", g(&c, &["rev-parse", "main"])));
        assert!(crate::lease::pin_revs(&d, "rc-x,main").unwrap_err().contains("as in `work,commercial=main`"), "the old form is refused");
        // an explicit short pin expands; a bare name is not accepted past the CLI
        assert_eq!(crate::lease::pin_revs(&d, &format!("rc-x@{}", &mk.sha[..10])).unwrap(), format!("rc-x@{}", mk.sha));
        assert!(crate::lease::parse_pinned("rc-x,main").is_err() && crate::lease::parse_pinned(&format!("rc-x@{},main@{}", mk.sha, mk.sha)).is_err());
        assert!(crate::lease::pin_revs(&d, "no-such").is_err());
        // another landing moves rc-x
        g(&d, &["checkout", "-q", "rc-x"]);
        std::fs::write(d.join("f"), "2").unwrap();
        g(&d, &["commit", "-q", "-am", "2"]);
        let moved = g(&d, &["rev-parse", "rc-x"]);
        assert_ne!(moved, mk.sha);
        let refs_before = g(&d, &["for-each-ref"]);
        let p = super::Push { repo: "makepad".into(), dir: d.clone(), branch: "rc-x".into(), sha: mk.sha.clone() };
        let (bundle, _, _) = super::make_bundle(&p, &[]).unwrap();
        let heads = g(&d, &["bundle", "list-heads", &bundle.to_string_lossy()]);
        assert_eq!(heads, format!("{} refs/heads/rc-x", mk.sha));
        assert_eq!(g(&d, &["for-each-ref"]), refs_before);
        // an incremental bundle against a base the node has
        let p2 = super::Push { sha: moved.clone(), ..p };
        let (inc, _, _) = super::make_bundle(&p2, std::slice::from_ref(&mk.sha)).unwrap();
        assert_eq!(g(&d, &["bundle", "list-heads", &inc.to_string_lossy()]), format!("{moved} refs/heads/rc-x"));
        // two gate leases ordered at once for this commit bundle it at the same moment (FABIO: they
        // collided on git's `<bundle>.lock`, one never started): every call gets its own path
        let made: Vec<_> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..8).map(|_| s.spawn(|| super::make_bundle(&super::Push { repo: "makepad".into(), dir: d.clone(), branch: "rc-x".into(), sha: mk.sha.clone() }, &[]))).collect();
            hs.into_iter().map(|h| h.join().unwrap().unwrap()).collect()
        });
        let mut paths: Vec<_> = made.iter().map(|(p, _, _)| p.clone()).collect();
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 8);
        for p in &paths {
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_file(&bundle);
        let _ = std::fs::remove_file(&inc);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn unchanged_refusals_do_not_request_another_automatic_build() {
        let (from, to) = ("a".repeat(40), "b".repeat(40));
        let status = |base: &str| format!(r#"{{"repos":{{"tools":{{"checkout":"{base}","refs":[]}}}}}}"#);
        let line = format!(r#"{{"err":"sync: apply refused: tools {} -> {} is not a fast-forward"}}"#, &from[..10], &to[..10]);
        let read = |s: &str| super::RefusedMove::read(s, |r| (r == "tools").then_some(to.as_str()), || Some(status(&from)));
        for other in [r#"{"err":"waits: timed work"}"#, r#"{"err":"an apply is running on this node"}"#, "no status", &line.replace("tools", "other")] {
            assert!(read(other).is_none());
        }
        let push = |repo: &str, sha: &str| super::Push { repo: repo.into(), sha: sha.into(), branch: "main".into(), dir: Default::default() };
        let mut tips = [push("makepad", &"c".repeat(40)), push("tools", &to)];
        let refused = super::Refusals::default();
        assert_eq!(refused.check("worker", &tips, &status(&from)), None);
        refused.remember("worker", read(&line).unwrap());
        for tip in ['d', 'e'] {
            tips[0].sha = tip.to_string().repeat(40);
            assert!(refused.check("worker", &tips, &status(&from)).unwrap().contains("tools"));
            assert_eq!(refused.check("other", &tips, &status(&from)), None);
        }
        let mut holds = std::collections::BTreeMap::new();
        let deployed = std::collections::BTreeMap::from([("worker".to_string(), from.clone())]);
        let behind = ["worker".into()];
        refused.holds(&behind, &[], &deployed, &mut holds);
        assert!(holds.is_empty(), "a pin takes precedence");
        assert!(refused.contains("worker"), "a pin does not repair the refused history");
        let room = crate::orch::roll::deploy_build_room(std::path::Path::new("."), "worker",
            &mut |_| panic!("no reservation for a refused tree"), &|| refused.contains("worker"));
        assert!(room.unwrap().is_none());
        refused.holds(&behind, &behind, &deployed, &mut holds);
        assert!(holds["worker"].contains("Lease work remains available"));
        let moved = format!("{}{}", &from[..10], "f".repeat(30));
        assert_eq!(refused.check("worker", &tips, &status(&moved)), None, "repair, even with a shared prefix");
        refused.remember("worker", read(&line).unwrap());
        tips[1].sha = format!("{}{}", &to[..10], "f".repeat(30));
        assert_eq!(refused.check("worker", &tips, &status(&from)), None, "new target");
        tips[1].sha = to.clone();
        refused.remember("worker", read(&line).unwrap());
        refused.holds(&[], &[], &deployed, &mut holds);
        assert!(!refused.contains("worker"), "caught up or no longer followed");
        refused.remember("worker", read(&line).unwrap());
        refused.holds(&behind, &behind, &Default::default(), &mut holds);
        assert_eq!(refused.check("worker", &tips, &status(&from)), None, "reconnected");
    }

    /// The bases a node reports are checked in-process: which ones this repo has, and whether one
    /// holds the pushed commit; asking again (the next node, the next push) reads nothing.
    #[test]
    fn node_bases_and_retired_refusals_are_checked_without_git() {
        let d = std::env::temp_dir().join(format!("devhub-sync-bases-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let g = |args: &[&str]| super::git(&d, &[&["-c", "user.name=t", "-c", "user.email=t@t"], args].concat()).unwrap();
        g(&["init", "-q", "-b", "work"]);
        g(&["commit", "-q", "--allow-empty", "-m", "1"]);
        let one = g(&["rev-parse", "HEAD"]);
        g(&["commit", "-q", "--allow-empty", "-m", "2"]);
        let two = g(&["rev-parse", "HEAD"]);
        g(&["commit", "-q", "--allow-empty", "-m", "3"]);
        let three = g(&["rev-parse", "HEAD"]);
        g(&["checkout", "-q", "-b", "side", &one]);
        g(&["commit", "-q", "--allow-empty", "-m", "s"]);
        let side = g(&["rev-parse", "HEAD"]);
        g(&["branch", "work-old-test", &side]);
        let missing = "ab".repeat(20);
        let p = super::Push { repo: "makepad".into(), dir: d.clone(), branch: "work".into(), sha: two.clone() };
        let before = crate::git_exec::on_this_thread();
        for _ in 0..2 {
            assert_eq!(super::bases_for(&p, &[three.clone(), side.clone(), missing.clone()]).unwrap(), (vec![three.clone(), side.clone()], true));
            assert_eq!(super::bases_for(&p, &[side.clone(), one.clone(), missing.clone()]).unwrap(), (vec![side.clone(), one.clone()], false));
            assert_eq!(super::bases_for(&p, std::slice::from_ref(&two)).unwrap(), (vec![two.clone()], true));
        }
        let refused = |from: &str, to: &str| format!(r#"{{"err":"sync: apply refused: makepad {from} -> {to} is not a fast-forward"}}"#);
        let status = |checkout: &str, synced: Option<&str>| {
            let refs = synced.map(|s| format!(r#"{{"ref":"refs/devhub/synced","sha":"{s}"}}"#)).unwrap_or_default();
            format!(r#"{{"repos":{{"makepad":{{"checkout":"{checkout}","refs":[{refs}]}}}}}}"#)
        };
        let retry = |line: &str, checkout: &str, synced: Option<&str>| {
            super::retired_refusal(&d, line, &three, || Some(status(checkout, synced)))
        };
        let retired = refused(&side[..10], &three[..10]);
        assert_eq!(retry(&retired, &two, Some(&side)), Some("makepad"), "the node checks its synced base before its checkout");
        assert_eq!(retry(&retired, &side, None), Some("makepad"), "no synced ref: the initial checkout");
        assert_eq!(retry(&refused(&one, &three), &one, None), Some("makepad"), "full ids and a retired ancestor");
        assert_eq!(retry(&retired, &side, Some(&two)), None, "the synced base changed");
        assert_eq!(retry(&refused(&two[..10], &three[..10]), &two, None), None, "a genuine non-retired refusal");
        let collision = format!("{}{}", &side[..10], "f".repeat(30));
        assert_eq!(retry(&retired, &collision, Some(&side)), None, "two bases share the displayed id");
        assert_eq!(retry(&refused(&side[..10], &two[..10]), &side, None), None, "a different target");
        assert_eq!(retry(&retired.replace("makepad", "commercial"), &side, None), None, "a different repository");
        assert_eq!(super::retired_refusal(&d, &retired, &three, || None), None, "unavailable node status");
        assert_eq!(crate::git_exec::on_this_thread(), before, "a node's bases spawned git");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bundle_prereq_err_matches_only_git_prerequisite_failures() {
        for e in [
            r#"{"err":"git bundle: error: some prerequisite commits exist in the object store, but are not connected to the repository's history (exit status: 1)"}"#,
            r#"{"err":"git bundle: error: Repository lacks these prerequisite commits: | error: deadbeef... (exit status: 1)"}"#,
            "git bundle: error: Repository lacks these prerequisite commits (after dropping refs/devhub/pushed/x, which it could not read: git bundle: error)",
        ] {
            assert!(super::bundle_prereq_err(e), "{e}");
        }
        for e in [
            "link lost: host `ipad` is not connected: it dials in (run `makepad remote-relay --dial ...` there)",
            "host `ipad` is not connected",
            r#"{"err":"the bundle's hash is not the one the master signed"}"#,
            "link lost: connection closed by the peer",
        ] {
            assert!(!super::bundle_prereq_err(e), "{e}");
        }
    }

    #[test]
    fn push_one_retries_with_refs_alone_then_complete_bundle() {
        use std::io::{BufRead, BufReader};
        let d = makepad_git::test_support::tempdir().unwrap();
        let g = |args: &[&str]| super::git(d.path(), &[&["-c", "user.name=t", "-c", "user.email=t@t"], args].concat()).unwrap();
        g(&["init", "-q", "-b", "work"]);
        let commit = |name: &str| {
            g(&["commit", "-q", "--allow-empty", "-m", name]);
            g(&["rev-parse", "HEAD"])
        };
        let (one, two, three) = (commit("one"), commit("two"), commit("three"));
        let p = super::Push { repo: "makepad".into(), dir: d.path().to_path_buf(), branch: "work".into(), sha: three.clone() };
        let bundles = super::Bundles::default();
        let status = |checkout: Option<&str>, refs: &[(&str, &str)]| {
            let checkout = checkout.map_or("null".to_string(), makepad_remote::json_str);
            let refs = refs.iter().map(|(name, sha)| format!(r#"{{"ref":"refs/devhub/{name}","sha":"{sha}"}}"#)).collect::<Vec<_>>().join(",");
            format!(r#"{{"repos":{{"makepad":{{"checkout":{checkout},"held":true,"refs":[{refs}]}}}}}}"#)
        };
        let mirrored = status(Some(&two), &[("checkout", &two)]);
        let dangling = status(Some(&two), &[("pushed/work", &one)]);
        let before_drop = status(None, &[("pushed/work", &one), ("pushed/bad", &two)]);
        let after_drop = status(None, &[("pushed/work", &one)]);
        let empty = status(None, &[]);
        let connected = r#"{"err":"git bundle: error: some prerequisite commits exist in the object store, but are not connected to the repository's history"}"#;
        let lacks = r#"{"err":"git bundle: error: Repository lacks these prerequisite commits"}"#;
        let lost = "link lost: host `ipad` is not connected";

        // Each send checks the actual bundle header before answering as the node.
        let run = |initial: &str, fresh: Option<Result<&str, &str>>, sends: &[(Option<&str>, Option<&str>)]| {
            let mut refreshes = 0;
            let mut sent = 0;
            let mut logs = Vec::new();
            let result = super::push_one("node-a", initial, &p, &bundles, &mut || {
                refreshes += 1;
                fresh.expect("unexpected status request").map(str::to_owned).map_err(str::to_owned)
            }, &mut |path, _, _| {
                let (base, error) = sends[sent];
                sent += 1;
                let header = BufReader::new(std::fs::File::open(path).unwrap()).lines().map(Result::unwrap).take_while(|l| !l.is_empty());
                let prerequisites: Vec<_> = header.filter_map(|l| l.strip_prefix('-')?.split_whitespace().next().map(str::to_string)).collect();
                assert_eq!(prerequisites, base.into_iter().collect::<Vec<_>>(), "send {sent}");
                match error {
                    Some(e) => Err(e.into()),
                    None => Ok("stored".into()),
                }
            }, &mut |_, line| logs.push(line.to_string()));
            assert_eq!(sent, sends.len(), "number of sends");
            assert_eq!(refreshes, usize::from(fresh.is_some()), "number of status requests");
            assert!(logs.iter().all(|l| !l.contains(r#"{"err":"#)), "{logs:?}");
            (result, logs.join("\n"))
        };
        let (base_one, base_two) = (Some(one.as_str()), Some(two.as_str()));
        let complete = (None, None);
        let (result, logs) = run(&mirrored, Some(Ok(&mirrored)), &[(base_two, Some(connected)), complete]);
        result.unwrap();
        assert!(logs.contains("retrying as a complete bundle") && logs.contains("(complete bundle) stored"), "{logs}");
        let (result, logs) = run(&dangling, Some(Ok(&dangling)), &[(base_two, Some(connected)), (base_one, None)]);
        result.unwrap();
        assert!(logs.contains("retrying from store refs alone") && logs.contains("(refs alone) stored"), "{logs}");
        run(&dangling, Some(Ok(&dangling)), &[(base_two, Some(lacks)), (base_one, Some(lacks)), complete]).0.unwrap();
        run(&before_drop, Some(Ok(&after_drop)), &[(base_two, Some(lacks)), (base_one, None)]).0.unwrap();
        assert_eq!(run(&empty, None, &[(None, Some(connected))]).0.unwrap_err(), connected);
        assert_eq!(run(&mirrored, None, &[(base_two, Some(lost))]).0.unwrap_err(), lost);
        let closed = "link lost: connection closed";
        assert_eq!(run(&mirrored, Some(Err(closed)), &[(base_two, Some(connected))]).0.unwrap_err(), closed);
        bundles.remove_all();
    }

    #[test]
    fn stale_pushed_refs_are_the_landed_and_gone_lanes() {
        let st = r#"{"repos":{"makepad":{"checkout":null,"refs":[{"ref":"refs/devhub/checkout","sha":"x"},{"ref":"refs/devhub/pushed/work","sha":"x"},{"ref":"refs/devhub/pushed/rc-open","sha":"x"},{"ref":"refs/devhub/pushed/rc-landed","sha":"x"},{"ref":"refs/devhub/pushed/rc-now","sha":"x"},{"ref":"refs/devhub/pushed/rc-gone","sha":"x"}]}}}"#;
        let open: std::collections::HashSet<String> = ["rc-open".to_string()].into();
        let now = super::Push { repo: "makepad".into(), dir: std::path::PathBuf::new(), branch: "rc-now".into(), sha: String::new() };
        assert_eq!(super::stale_pushed(st, "makepad", &open, &[now]), vec!["rc-landed".to_string(), "rc-gone".to_string()]);
        assert!(super::stale_pushed(st, "commercial", &open, &[]).is_empty());
    }

    #[test]
    fn node_store_listing() {
        let st = r#"{"machine":"node-a","repos":{"makepad":{"checkout":"d8cb46d6c1a69041cd12c5822fc2f89a46fedc81","refs":[{"ref":"refs/devhub/pushed/work","sha":"374efe9d7f0000000000000000000000000000aa"}]},"commercial":{"checkout":null,"refs":[]}}}"#;
        assert_eq!(super::node_has(st, "makepad").len(), 2);
        assert!(super::node_has(st, "commercial").is_empty());
        let shipped = r#"{"repos":{"makepad":{"checkout":"d8cb46d6c1a69041cd12c5822fc2f89a46fedc81","held":false,"refs":[]}}}"#;
        assert!(super::node_has(shipped, "makepad").is_empty());
        assert_eq!(super::jit_id("node-a/foo#4412"), Some(("node-a".to_string(), 4412)));
        assert_eq!(super::jit_id("node-b/981"), Some(("node-b".to_string(), 981)));
    }

    #[test]
    fn a_missing_branch_is_said_as_one() {
        // a repo without the branch says so; one that is no checkout says that
        assert!(super::branch_sha(std::path::Path::new("/nonexistent-devhub-repo"), "work").unwrap_err().ends_with("not a git checkout"));
        let d = std::env::temp_dir().join(format!("devhub-branch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert!(std::process::Command::new("git").arg("-C").arg(&d).args(["init", "-q"]).status().unwrap().success());
        let e = super::branch_sha(&d, "nope").unwrap_err();
        assert!(e.ends_with("no branch nope"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn the_fd_limit_is_raised_to_the_hard_limit() {
        let now = crate::os::raise_fd_limit();
        assert!(now >= 256, "soft limit {now}");
    }
}

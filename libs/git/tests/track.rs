//! A Makepad OS node following its remote: depth-one fetches answered by `git upload-pack` itself,
//! and the boot slots those commits are bound to.
use makepad_git::http_sync::ImportPhase;
use makepad_git::test_support::{commit_files as commit, init_repo, tempdir};
use makepad_git::track::ACTIVE_REF;
use makepad_git::{
    advance_active, boot_slot, fetch_tracked, stage_slot, Commit, GitHttpMethod, GitHttpRequest, GitHttpResponse,
    HttpSyncHooks, NoopHttpSyncHooks, ObjectId, Repository, Slot, Slots, TrackedRef, UpdateBoundary, UpdateKind,
};
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn git(dir: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
    let mut child = Command::new("git").current_dir(dir).args(args).env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("run git");
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

/// The loopback remote: Smart HTTP requests handed to git's own server side.
struct Remote {
    root: PathBuf,
    /// The last pack request, and the size of its answer.
    asked: String,
    sent: usize,
}

impl Remote {
    fn new(repo: &Repository) -> Self {
        Self { root: repo.workdir.clone(), asked: String::new(), sent: 0 }
    }

    fn answer(&mut self, req: &GitHttpRequest) -> Result<GitHttpResponse, String> {
        let body = match req.method {
            GitHttpMethod::Get => {
                let refs = git(&self.root, &["upload-pack", "--stateless-rpc", "--advertise-refs", "."], b"");
                [b"001e# service=git-upload-pack\n0000".as_slice(), &refs].concat()
            }
            GitHttpMethod::Post => {
                self.asked = String::from_utf8(req.body.clone()).unwrap();
                let body = git(&self.root, &["upload-pack", "--stateless-rpc", "."], &req.body);
                self.sent = body.len();
                body
            }
        };
        Ok(GitHttpResponse { status_code: 200, headers: vec![], body })
    }

    fn fetch(&mut self, node: &mut Repository) -> makepad_git::follow::Fetched {
        fetch_tracked(node, &tracked(), &mut |req| self.answer(req), &mut NoopHttpSyncHooks).unwrap()
    }
}

fn tracked() -> TrackedRef {
    TrackedRef { remote_url: "http://localhost/project".into(), branch: "main".into(), allow_insecure_lan: false }
}

/// Replace `main`'s tip by the same tree with other parents.
fn reparent(repo: &mut Repository, tip: ObjectId, parents: Vec<ObjectId>) -> ObjectId {
    let commit = Commit { parents, ..repo.read_commit(&tip).unwrap() };
    let oid = repo.write_commit(&commit).unwrap();
    repo.create_branch("main", &oid).unwrap();
    oid
}

/// Every file of `commit` reads from the store, and holds what the remote's does.
fn assert_whole(node: &mut Repository, remote: &mut Repository, commit: ObjectId) {
    let tree = node.read_commit(&commit).unwrap().tree;
    let files = node.flatten_tree_with_mode(&tree).unwrap();
    assert_eq!(files, remote.flatten_tree_with_mode(&tree).unwrap());
    for (path, (oid, _)) in files {
        assert_eq!(node.read_blob(&oid).unwrap(), remote.read_blob(&oid).unwrap(), "{path}");
    }
}

fn shallow(oids: &[ObjectId]) -> HashSet<ObjectId> {
    oids.iter().copied().collect()
}

#[test]
fn a_node_follows_appends_merges_and_rewrites_at_depth_one() {
    let tmp = tempdir().unwrap();
    let mut source = init_repo(&tmp.path().join("remote"));
    // incompressible, so a transfer that repeats it shows in the byte count
    let mut seed = 1u64;
    let noise: String = (0..60_000).map(|_| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        char::from(b'0' + (seed >> 33) as u8 % 64)
    }).collect();
    let mut history = vec![commit(&mut source, "0", &[("app/log", Some("0")), ("assets/noise", Some(&noise))])];
    for i in 1..12 {
        let text = i.to_string();
        history.push(commit(&mut source, &text, &[("app/log", Some(&text))]));
    }
    let h = history[11];
    let mut remote = Remote::new(&source);
    let root = tmp.path().join("node");
    let mut node = init_repo(&root);

    let first = remote.fetch(&mut node);
    assert_eq!((first.old, first.tip), (None, h));
    assert!(remote.sent > noise.len() / 2, "the first fetch brings the snapshot");
    assert_whole(&mut node, &mut source, h);
    assert!(node.read_commit(&history[10]).is_err(), "no history behind the tip");
    assert_eq!(node.shallow_boundary().unwrap(), shallow(&[h]));
    let packs = fs::read_dir(root.join(".git/objects/pack")).unwrap().count();
    assert_eq!(packs, 2, "a whole snapshot stays one pack and its index");
    assert_eq!(stage_slot(&mut node, &h).unwrap(), Slot::A);
    boot_slot(&mut node, Slot::A).unwrap();

    // A branch that forked long before the node's commit comes in, and a file goes back to content
    // only the older history has: neither may bring that history along, nor leave the content out.
    let fork = source.read_commit(&history[2]).unwrap();
    let lane = source.write_commit(&Commit { parents: vec![history[2]], message: "lane".into(), ..fork }).unwrap();
    let tip = commit(&mut source, "merge", &[("app/log", Some("3")), ("lane/new", Some("lane"))]);
    let merged = reparent(&mut source, tip, vec![h, lane]);
    let second = remote.fetch(&mut node);
    assert_eq!((second.old, second.tip), (Some(h), merged));
    assert!(remote.asked.contains(&format!("shallow {h}\n")) && remote.asked.contains("deepen 1\n"));
    assert!(remote.sent < 1024, "a delta against the pinned commit, not {} bytes", remote.sent);
    assert_whole(&mut node, &mut source, merged);
    for absent in [lane, history[2], history[10]] { assert!(node.read_commit(&absent).is_err()); }
    assert_eq!(node.shallow_boundary().unwrap(), shallow(&[h, merged]));
    assert_eq!(Slots::read(&node).unwrap(), Slots { a: Some(h), b: None, active: Some(Slot::A) }, "a fetch moves no slot");

    // The published branch is collapsed into one new root commit.
    let tip = commit(&mut source, "collapsed", &[("app/log", Some("collapsed"))]);
    let collapsed = reparent(&mut source, tip, vec![]);
    let third = remote.fetch(&mut node);
    assert_eq!((third.old, third.tip), (Some(merged), collapsed));
    assert!(remote.sent < 1024, "a rewrite is still a delta, not {} bytes", remote.sent);
    assert_whole(&mut node, &mut source, collapsed);
    assert_eq!(node.resolve_ref("refs/remotes/origin/main").unwrap(), collapsed);

    // A remote that never had the node's commits has nothing to send a delta against.
    let mut other = init_repo(&tmp.path().join("other"));
    let reseeded = commit(&mut other, "reseeded", &[("app/log", Some("other")), ("assets/noise", Some(&noise))]);
    let fourth = Remote::new(&other).fetch(&mut node);
    assert_eq!((fourth.old, fourth.tip), (Some(collapsed), reseeded));
    assert_whole(&mut node, &mut other, reseeded);

    // Git reads the result as a sound shallow repository, the pinned commit included.
    assert_whole(&mut node, &mut source, h);
    git(&root, &["fsck", "--strict"], b"");
}

#[test]
fn a_local_remote_gives_its_tip_alone() {
    let tmp = tempdir().unwrap();
    let mut source = init_repo(&tmp.path().join("remote"));
    let c1 = commit(&mut source, "one", &[("a/kept", Some("kept")), ("b", Some("one"))]);
    let c2 = commit(&mut source, "two", &[("b", Some("two"))]);
    let mut node = init_repo(&tmp.path().join("node"));
    let local = TrackedRef { remote_url: source.workdir.to_str().unwrap().into(), ..tracked() };
    let fetched = fetch_tracked(&mut node, &local, &mut |_| panic!("no HTTP for a path"), &mut NoopHttpSyncHooks).unwrap();
    assert_eq!((fetched.old, fetched.tip), (None, c2));
    assert_whole(&mut node, &mut source, c2);
    assert!(node.read_commit(&c1).is_err());
    assert_eq!(node.shallow_boundary().unwrap(), shallow(&[c2]));
}

/// An import stopped at any moment must not leave a commit whose files are missing: the next fetch
/// would take that commit for fetched.
#[test]
fn the_tip_commit_is_written_after_its_files() {
    struct Watch { commit: PathBuf, seen: usize }
    impl HttpSyncHooks for Watch {
        fn on_import_progress(&mut self, phase: ImportPhase, done: usize, total: usize) {
            if !matches!(phase, ImportPhase::Write) { return; }
            assert_eq!(self.commit.exists(), done == total, "after {done} of {total} objects");
            self.seen = done;
        }
    }
    let tmp = tempdir().unwrap();
    let mut source = init_repo(&tmp.path().join("remote"));
    commit(&mut source, "one", &[("a/x", Some("one")), ("b/y", Some("one"))]);
    let mut remote = Remote::new(&source);
    let mut node = init_repo(&tmp.path().join("node"));
    remote.fetch(&mut node);
    let tip = commit(&mut source, "two", &[("a/x", Some("two")), ("b/y", Some("two too"))]);
    let (dir, file) = tip.loose_path_components();
    let mut watch = Watch { commit: node.git_dir.join("objects").join(dir).join(file), seen: 0 };
    fetch_tracked(&mut node, &tracked(), &mut |req| remote.answer(req), &mut watch).unwrap();
    assert_eq!(watch.seen, 6, "two blobs, three trees and the commit");
}

#[test]
fn slots_and_their_commits_move_together() {
    let tmp = tempdir().unwrap();
    let mut node = init_repo(&tmp.path().join("node"));
    let boundary = UpdateBoundary { paths: vec!["os/kernel".into()], std_path: "std".into() };
    let c1 = commit(&mut node, "seed", &[("app", Some("1")), ("os/kernel/main", Some("1")), ("std/lib", Some("1"))]);
    assert_eq!(Slots::read(&node).unwrap(), Slots::default());
    assert!(advance_active(&mut node, &c1, &boundary).is_err(), "nothing runs yet");
    assert!(boot_slot(&mut node, Slot::A).is_err(), "an unbound slot cannot have booted");
    assert_eq!(stage_slot(&mut node, &c1).unwrap(), Slot::A);
    assert_eq!(boot_slot(&mut node, Slot::A).unwrap(), c1);

    let c2 = commit(&mut node, "app", &[("app", Some("2"))]);
    assert_eq!(advance_active(&mut node, &c2, &boundary).unwrap().kind, UpdateKind::LiveHotReload);
    assert_eq!(Slots::read(&node).unwrap(), Slots { a: Some(c2), b: None, active: Some(Slot::A) });

    // a kernel change moves nothing until the other slot is built and has booted
    let c3 = commit(&mut node, "kernel", &[("os/kernel/main", Some("3"))]);
    assert_eq!(advance_active(&mut node, &c3, &boundary).unwrap().kind, UpdateKind::SlotBRebuildRequired);
    assert_eq!(Slots::read(&node).unwrap().a, Some(c2));
    assert_eq!(stage_slot(&mut node, &c3).unwrap(), Slot::B);
    assert_eq!(node.resolve_ref(ACTIVE_REF).unwrap(), c2, "staging leaves the running commit");
    assert_eq!(boot_slot(&mut node, Slot::B).unwrap(), c3);
    assert_eq!(node.resolve_ref(ACTIVE_REF).unwrap(), c3, "slot and commit flip as one");

    // the watchdog falls back: the old slot returns with the commit it was built from
    assert_eq!(boot_slot(&mut node, Slot::A).unwrap(), c2);
    assert_eq!(Slots::read(&node).unwrap(), Slots { a: Some(c2), b: Some(c3), active: Some(Slot::A) });

    // power fails while the next slot is being bound
    let lock = node.common_dir.join(format!("{}.lock", Slot::B.ref_name()));
    fs::write(&lock, "").unwrap();
    let c4 = commit(&mut node, "std", &[("std/lib", Some("4"))]);
    assert!(stage_slot(&mut node, &c4).is_err(), "a held ref lock refuses the update");
    assert_eq!(boot_slot(&mut node, Slot::A).unwrap(), c2);
    assert_eq!(stage_slot(&mut node, &c4).unwrap(), Slot::B);

    assert!(stage_slot(&mut node, &ObjectId::ZERO).is_err(), "only a commit the store has");
    assert_eq!(Slots::read(&node).unwrap().b, Some(c4));
    fs::write(node.common_dir.join(ACTIVE_REF), format!("{c4}\n")).unwrap();
    assert!(Slots::read(&node).is_err(), "an active commit without a slot is refused");
}

#[test]
fn the_tracked_branch_is_the_origin_remote() {
    let tmp = tempdir().unwrap();
    let node = init_repo(&tmp.path().join("node"));
    assert_eq!(TrackedRef::load(&node).unwrap(), None);
    let release = TrackedRef { remote_url: "https://example.org/project".into(), branch: "release".into(), allow_insecure_lan: false };
    release.save(&node).unwrap();
    assert_eq!(TrackedRef::load(&node).unwrap().as_ref(), Some(&release));
    let config = fs::read_to_string(node.git_dir.join("config")).unwrap();
    assert!(config.contains("fetch = +refs/heads/release:refs/remotes/origin/release\n"), "{config}");
    makepad_git::config::set_in_file(&node.git_dir.join("config"), "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*").unwrap();
    assert_eq!(TrackedRef::load(&node).unwrap(), None, "a clone of every branch follows none");
    assert!(TrackedRef { branch: "../config".into(), ..release.clone() }.save(&node).is_err());

    let save = |url: &str, allow_insecure_lan| {
        TrackedRef { remote_url: url.into(), branch: "work".into(), allow_insecure_lan }.save(&node)
    };
    for url in ["http://buildbox:8080/p", "http://node.local/p", "http://10.77.0.1/p", "http://169.254.7.7/p", "http://[fd00::1]:80/p"] {
        assert!(save(url, false).is_err(), "{url} needs the opt-in");
        save(url, true).unwrap_or_else(|e| panic!("{url}: {e}"));
        assert!(TrackedRef::load(&node).unwrap().unwrap().allow_insecure_lan);
    }
    for url in ["http://example.org/p", "http://203.0.113.9/p", "http://134744072/p", "http://[2001:db8::1]/p", "http://node.local.example.org/p"] {
        assert!(save(url, true).is_err(), "{url} is not on the local network");
    }
}
